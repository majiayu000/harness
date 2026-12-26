use super::{
    declarative::DeclarativeWorkflowDefinition,
    model::WorkflowInstance,
    pr_feedback::PR_FEEDBACK_DEFINITION_ID,
    prompt_task::PROMPT_TASK_DEFINITION_ID,
    quality_gate::QUALITY_GATE_DEFINITION_ID,
    reducer::GITHUB_ISSUE_PR_DEFINITION_ID,
    validator::{DecisionValidator, TransitionAllowlist},
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, PoisonError, RwLock};

mod builtins;
mod evidence_policy;
mod versioning;

use self::builtins::{builtin_definitions, builtin_registered_definitions};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeclarativeDefinitionPinError {
    MissingVersion,
    MissingHash,
    InvalidHash,
    HashMismatch,
}

#[derive(Debug, Clone)]
pub enum DeclarativeDefinitionResolution {
    NotDeclarative,
    Resolved(Arc<DeclarativeWorkflowDefinition>),
    PinError(DeclarativeDefinitionPinError),
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WorkflowTerminalState {
    Succeeded,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum WorkflowProgressMode {
    CommandDriven,
    ExternalWait,
    OperatorGate,
    ParentHandoff,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct WorkflowStateKey {
    pub definition_id: Arc<str>,
    pub state: Arc<str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkflowStateDefinition {
    pub key: WorkflowStateKey,
    pub progress_mode: Option<WorkflowProgressMode>,
    pub terminal_state: Option<WorkflowTerminalState>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct WorkflowTerminalStateSelector {
    pub definition_version: Option<u32>,
    pub definition_hash: Option<String>,
    pub state: String,
    pub terminal_state: WorkflowTerminalState,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct WorkflowProgressStateSelector {
    pub definition_version: Option<u32>,
    pub definition_hash: Option<String>,
    pub state: String,
}

impl WorkflowStateDefinition {
    pub fn active(
        definition_id: impl Into<Arc<str>>,
        state: impl Into<Arc<str>>,
        progress_mode: WorkflowProgressMode,
    ) -> Self {
        Self {
            key: WorkflowStateKey {
                definition_id: definition_id.into(),
                state: state.into(),
            },
            progress_mode: Some(progress_mode),
            terminal_state: None,
        }
    }

    pub fn terminal(
        definition_id: impl Into<Arc<str>>,
        state: impl Into<Arc<str>>,
        terminal_state: WorkflowTerminalState,
    ) -> Self {
        Self {
            key: WorkflowStateKey {
                definition_id: definition_id.into(),
                state: state.into(),
            },
            progress_mode: None,
            terminal_state: Some(terminal_state),
        }
    }

    fn has_complete_progress_contract(&self) -> bool {
        self.progress_mode.is_some() != self.terminal_state.is_some()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegisteredWorkflowDefinition {
    pub id: String,
    pub states: Vec<WorkflowStateDefinition>,
    pub allowlist: TransitionAllowlist,
}

impl RegisteredWorkflowDefinition {
    pub fn new(
        id: impl Into<String>,
        states: Vec<WorkflowStateDefinition>,
        allowlist: TransitionAllowlist,
    ) -> Self {
        Self {
            id: id.into(),
            states,
            allowlist,
        }
    }
}

/// One complete, internally consistent view of the registered definitions.
#[derive(Debug, Clone, Default)]
struct RegistryState {
    definitions: HashMap<String, Arc<RegisteredWorkflowDefinition>>,
    declarative_versions: HashMap<(String, u32), Arc<DeclarativeWorkflowDefinition>>,
    current_declarative_versions: HashMap<String, u32>,
    definition_ids: Vec<String>,
    /// All managed roots, even those that had no declaration at startup.
    workflow_project_roots: BTreeSet<PathBuf>,
    /// Project roots known to declare each definition id. A changed
    /// declaration is checked against them, so an edit cannot be accepted that
    /// the next startup would reject as conflicting.
    declaring_projects: HashMap<String, BTreeSet<PathBuf>>,
}

/// Workflow definitions known to one runtime.
///
/// Startup builds and freezes the registry. After that the only change is
/// [`Self::adopt_declarative_current`], which publishes a whole new state:
/// readers see the registry before or after an adoption, never in between, and
/// a version that was registered once stays resolvable for instances pinned to
/// it.
#[derive(Debug, Default)]
pub struct WorkflowDefinitionRegistry {
    state: RwLock<Arc<RegistryState>>,
    frozen: bool,
}

impl Clone for WorkflowDefinitionRegistry {
    fn clone(&self) -> Self {
        Self {
            state: RwLock::new(self.state()),
            frozen: self.frozen,
        }
    }
}

impl WorkflowDefinitionRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// The current state. The lock is held only to copy the pointer. A
    /// poisoned lock is still usable because writers replace the pointer whole.
    fn state(&self) -> Arc<RegistryState> {
        Arc::clone(&self.state.read().unwrap_or_else(PoisonError::into_inner))
    }

    fn state_mut(&mut self) -> &mut RegistryState {
        Arc::make_mut(self.state.get_mut().unwrap_or_else(PoisonError::into_inner))
    }

    pub fn with_builtins() -> Self {
        let mut registry = Self::new();
        if let Err(error) = registry.register_declarative_current_batch(builtin_definitions()) {
            panic!("built-in workflow definitions must be unique and valid: {error}");
        }
        registry
    }

    #[cfg(test)]
    pub fn new_for_tests() -> Self {
        Self::new()
    }

    pub fn register(&mut self, definition: RegisteredWorkflowDefinition) -> anyhow::Result<()> {
        self.ensure_mutable(&definition.id)?;
        let state = self.state_mut();
        if state.definitions.contains_key(&definition.id) {
            anyhow::bail!(
                "workflow definition '{}' is already registered",
                definition.id
            );
        }
        if state
            .declarative_versions
            .keys()
            .any(|(definition_id, _)| definition_id == &definition.id)
        {
            anyhow::bail!(
                "workflow definition '{}' has registered declarative history",
                definition.id
            );
        }
        Self::validate_registered_definition(&definition)?;
        state.definition_ids.push(definition.id.clone());
        state
            .definitions
            .insert(definition.id.clone(), Arc::new(definition));
        Ok(())
    }

    pub fn register_batch(
        &mut self,
        definitions: impl IntoIterator<Item = RegisteredWorkflowDefinition>,
    ) -> anyhow::Result<()> {
        let mut staged = self.clone();
        for definition in definitions {
            staged.register(definition)?;
        }
        *self = staged;
        Ok(())
    }

    fn ensure_mutable(&self, definition_id: &str) -> anyhow::Result<()> {
        if self.frozen {
            anyhow::bail!(
                "workflow definition registry is frozen; cannot register '{}'",
                definition_id
            );
        }
        Ok(())
    }

    fn validate_registered_definition(
        definition: &RegisteredWorkflowDefinition,
    ) -> anyhow::Result<()> {
        if let Some(state) = definition
            .states
            .iter()
            .find(|state| !state.has_complete_progress_contract())
        {
            anyhow::bail!(
                "workflow definition '{}' state '{}' must declare exactly one of progress_mode or terminal_state",
                definition.id,
                state.key.state
            );
        }
        Ok(())
    }

    pub fn freeze(&mut self) {
        self.frozen = true;
    }

    pub fn is_frozen(&self) -> bool {
        self.frozen
    }

    /// Freeze this registry and return the handle shared by a workflow
    /// runtime. Runtime lookups hold a lock only while copying a pointer.
    pub fn into_shared(mut self) -> Arc<Self> {
        self.freeze();
        Arc::new(self)
    }

    pub fn definition(&self, definition_id: &str) -> Option<Arc<RegisteredWorkflowDefinition>> {
        self.state().definitions.get(definition_id).cloned()
    }

    pub fn decision_validator_for_definition(
        &self,
        definition_id: &str,
    ) -> Option<DecisionValidator> {
        self.definition(definition_id).map(|definition| {
            DecisionValidator::for_definition(
                definition_id,
                definition.allowlist.clone(),
                definition.states.clone(),
            )
        })
    }

    pub fn decision_validator_for_instance(
        &self,
        instance: &WorkflowInstance,
    ) -> Result<Option<DecisionValidator>, DeclarativeDefinitionPinError> {
        if is_builtin_definition_id(&instance.definition_id) {
            return Ok(self.decision_validator_for_definition(&instance.definition_id));
        }
        match self.resolve_declarative_definition(instance) {
            // Carry the exact version and content hash the pin resolved to, so
            // the store can re-verify at commit that this validator still
            // governs the row it loaded (GH-1864).
            DeclarativeDefinitionResolution::Resolved(definition) => {
                Ok(Some(DecisionValidator::for_declarative_definition(
                    &instance.definition_id,
                    definition.definition_version(),
                    definition.definition_hash(),
                    definition.registered().allowlist.clone(),
                    definition.registered().states.clone(),
                )))
            }
            DeclarativeDefinitionResolution::PinError(error) => Err(error),
            DeclarativeDefinitionResolution::NotDeclarative => {
                Ok(self.decision_validator_for_definition(&instance.definition_id))
            }
        }
    }

    pub fn known_definition_ids(&self) -> Vec<String> {
        self.state().definition_ids.clone()
    }

    pub fn declarative_definition_for_instance(
        &self,
        instance: &WorkflowInstance,
    ) -> Option<Arc<DeclarativeWorkflowDefinition>> {
        match self.resolve_declarative_definition(instance) {
            DeclarativeDefinitionResolution::Resolved(definition) => Some(definition),
            DeclarativeDefinitionResolution::NotDeclarative
            | DeclarativeDefinitionResolution::PinError(_) => None,
        }
    }

    pub fn instance_is_declarative(&self, instance: &WorkflowInstance) -> bool {
        !matches!(
            self.resolve_declarative_definition(instance),
            DeclarativeDefinitionResolution::NotDeclarative
        )
    }

    pub fn states_for_definition(&self, definition_id: &str) -> Vec<WorkflowStateDefinition> {
        self.definition(definition_id)
            .map(|definition| definition.states.clone())
            .unwrap_or_default()
    }

    pub fn terminal_state_names_for_definition(&self, definition_id: &str) -> Vec<String> {
        self.definition(definition_id)
            .map(|definition| {
                definition
                    .states
                    .iter()
                    .filter(|state| state.terminal_state.is_some())
                    .map(|state| state.key.state.to_string())
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn state_definition(
        &self,
        definition_id: &str,
        state: &str,
    ) -> Option<WorkflowStateDefinition> {
        self.definition(definition_id).and_then(|definition| {
            definition
                .states
                .iter()
                .find(|definition| definition.key.state.as_ref() == state)
                .cloned()
        })
    }

    pub fn state_exists(&self, definition_id: &str, state: &str) -> bool {
        self.state_definition(definition_id, state).is_some()
    }

    pub fn state_terminal_state(
        &self,
        definition_id: &str,
        state: &str,
    ) -> Option<WorkflowTerminalState> {
        self.state_definition(definition_id, state)?.terminal_state
    }

    pub fn state_progress_mode(
        &self,
        definition_id: &str,
        state: &str,
    ) -> Option<WorkflowProgressMode> {
        self.state_definition(definition_id, state)?.progress_mode
    }

    pub fn state_progress_mode_for_version(
        &self,
        definition_id: &str,
        definition_version: u32,
        state: &str,
    ) -> Option<WorkflowProgressMode> {
        self.state_definition_for_version(definition_id, definition_version, state)?
            .progress_mode
    }

    pub fn state_terminal_state_for_version(
        &self,
        definition_id: &str,
        definition_version: u32,
        state: &str,
    ) -> Option<WorkflowTerminalState> {
        self.state_definition_for_version(definition_id, definition_version, state)?
            .terminal_state
    }

    pub fn terminal_state_for_instance(
        &self,
        instance: &WorkflowInstance,
    ) -> Option<WorkflowTerminalState> {
        self.state_definition_for_instance(instance, &instance.state)?
            .terminal_state
    }

    pub fn instance_is_terminal(&self, instance: &WorkflowInstance) -> bool {
        self.terminal_state_for_instance(instance).is_some()
    }

    pub(super) fn terminal_state_selectors(
        &self,
        definition_id: &str,
    ) -> Vec<WorkflowTerminalStateSelector> {
        if is_builtin_definition_id(definition_id) {
            if let Some(definition) = self.definition(definition_id) {
                return definition
                    .states
                    .iter()
                    .filter_map(|state| {
                        Some(WorkflowTerminalStateSelector {
                            definition_version: None,
                            definition_hash: None,
                            state: state.key.state.to_string(),
                            terminal_state: state.terminal_state?,
                        })
                    })
                    .collect();
            }
        }
        let mut selectors = self
            .state()
            .declarative_versions
            .iter()
            .filter(|((registered_id, _), _)| registered_id == definition_id)
            .flat_map(|((_, definition_version), definition)| {
                definition.registered().states.iter().filter_map(|state| {
                    Some(WorkflowTerminalStateSelector {
                        definition_version: Some(*definition_version),
                        definition_hash: Some(definition.definition_hash().to_string()),
                        state: state.key.state.to_string(),
                        terminal_state: state.terminal_state?,
                    })
                })
            })
            .collect::<Vec<_>>();
        if selectors.is_empty() {
            if let Some(definition) = self.definition(definition_id) {
                selectors.extend(definition.states.iter().filter_map(|state| {
                    Some(WorkflowTerminalStateSelector {
                        definition_version: None,
                        definition_hash: None,
                        state: state.key.state.to_string(),
                        terminal_state: state.terminal_state?,
                    })
                }));
            }
        }
        selectors.sort_by(|left, right| {
            left.definition_version
                .cmp(&right.definition_version)
                .then_with(|| left.state.cmp(&right.state))
        });
        selectors
    }

    pub(super) fn progress_state_selectors(
        &self,
        definition_id: &str,
        progress_mode: WorkflowProgressMode,
    ) -> Vec<WorkflowProgressStateSelector> {
        if is_builtin_definition_id(definition_id) {
            if let Some(definition) = self.definition(definition_id) {
                return definition
                    .states
                    .iter()
                    .filter(|state| state.progress_mode == Some(progress_mode))
                    .map(|state| WorkflowProgressStateSelector {
                        definition_version: None,
                        definition_hash: None,
                        state: state.key.state.to_string(),
                    })
                    .collect();
            }
        }
        let mut selectors = self
            .state()
            .declarative_versions
            .iter()
            .filter(|((registered_id, _), _)| registered_id == definition_id)
            .flat_map(|((_, definition_version), definition)| {
                definition
                    .registered()
                    .states
                    .iter()
                    .filter(|state| state.progress_mode == Some(progress_mode))
                    .map(|state| WorkflowProgressStateSelector {
                        definition_version: Some(*definition_version),
                        definition_hash: Some(definition.definition_hash().to_string()),
                        state: state.key.state.to_string(),
                    })
            })
            .collect::<Vec<_>>();
        if selectors.is_empty() {
            if let Some(definition) = self.definition(definition_id) {
                selectors.extend(
                    definition
                        .states
                        .iter()
                        .filter(|state| state.progress_mode == Some(progress_mode))
                        .map(|state| WorkflowProgressStateSelector {
                            definition_version: None,
                            definition_hash: None,
                            state: state.key.state.to_string(),
                        }),
                );
            }
        }
        selectors.sort_by(|left, right| {
            left.definition_version
                .cmp(&right.definition_version)
                .then_with(|| left.state.cmp(&right.state))
        });
        selectors
    }
}

fn is_builtin_definition_id(definition_id: &str) -> bool {
    [
        GITHUB_ISSUE_PR_DEFINITION_ID,
        PROMPT_TASK_DEFINITION_ID,
        QUALITY_GATE_DEFINITION_ID,
        PR_FEEDBACK_DEFINITION_ID,
    ]
    .contains(&definition_id)
}
