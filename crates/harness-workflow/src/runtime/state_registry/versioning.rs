use super::{
    DeclarativeDefinitionPinError, DeclarativeDefinitionResolution, DeclarativeWorkflowDefinition,
    RegisteredWorkflowDefinition, RegistryState, WorkflowDefinitionRegistry,
    WorkflowStateDefinition, GITHUB_ISSUE_PR_DEFINITION_ID, PROMPT_TASK_DEFINITION_ID,
    PR_FEEDBACK_DEFINITION_ID, QUALITY_GATE_DEFINITION_ID,
};
use crate::runtime::declarative_pinning::declarative_definition_identity;
use crate::runtime::model::WorkflowInstance;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, PoisonError};

impl RegistryState {
    /// Add `definition` to the known versions and make it the version new
    /// instances of its id are created under.
    fn set_declarative_current(
        &mut self,
        definition: DeclarativeWorkflowDefinition,
    ) -> anyhow::Result<Arc<DeclarativeWorkflowDefinition>> {
        let definition = self.insert_declarative_version(definition)?;
        let id = &definition.policy().id;
        self.definitions
            .insert(id.clone(), Arc::new(definition.registered().clone()));
        self.current_declarative_versions
            .insert(id.clone(), definition.definition_version());
        Ok(definition)
    }

    fn insert_declarative_version(
        &mut self,
        definition: DeclarativeWorkflowDefinition,
    ) -> anyhow::Result<Arc<DeclarativeWorkflowDefinition>> {
        let version_key = (
            definition.policy().id.clone(),
            definition.definition_version(),
        );
        let versioned = self.checked_version_entry(&version_key, definition)?;
        validate_declarative_definition(&versioned)?;
        if !self.definition_ids.contains(&version_key.0) {
            self.definition_ids.push(version_key.0.clone());
        }
        self.declarative_versions
            .insert(version_key, versioned.clone());
        Ok(versioned)
    }

    fn checked_version_entry(
        &self,
        version_key: &(String, u32),
        definition: DeclarativeWorkflowDefinition,
    ) -> anyhow::Result<Arc<DeclarativeWorkflowDefinition>> {
        let Some(existing) = self.declarative_versions.get(version_key) else {
            return Ok(Arc::new(definition));
        };
        if existing.definition_hash() != definition.definition_hash() {
            anyhow::bail!(
                "declarative workflow definition '{}@{}' version collision between hashes '{}' and '{}'",
                version_key.0,
                version_key.1,
                existing.definition_hash(),
                definition.definition_hash()
            );
        }
        if existing.as_ref() != &definition {
            anyhow::bail!(
                "declarative workflow definition '{}@{}' full hash collision for '{}'",
                version_key.0,
                version_key.1,
                definition.definition_hash()
            );
        }
        Ok(existing.clone())
    }
}

impl WorkflowDefinitionRegistry {
    pub fn register_declarative_current(
        &mut self,
        definition: DeclarativeWorkflowDefinition,
    ) -> anyhow::Result<()> {
        self.ensure_mutable(&definition.policy().id)?;
        if self.definition(&definition.policy().id).is_some() {
            anyhow::bail!(
                "workflow definition '{}' is already registered as current",
                definition.policy().id
            );
        }
        self.state_mut().set_declarative_current(definition)?;
        Ok(())
    }

    /// Make an edited declaration current on a running registry.
    ///
    /// Versions already registered stay, so instances pinned to them keep
    /// resolving. On error the registry is unchanged. `project_root` is
    /// remembered as declaring this definition id. Pass the declaring projects
    /// snapshot used to check the other projects' files for conflicts.
    pub fn adopt_declarative_current(
        &self,
        definition: DeclarativeWorkflowDefinition,
        project_root: &Path,
        checked_projects: &[PathBuf],
    ) -> anyhow::Result<Arc<DeclarativeWorkflowDefinition>> {
        let id = definition.policy().id.clone();
        let mut current = self.state.write().unwrap_or_else(PoisonError::into_inner);
        if is_builtin_definition_id(&id)
            || (current.definitions.contains_key(&id)
                && !current.current_declarative_versions.contains_key(&id))
        {
            anyhow::bail!(
                "workflow definition '{id}' is not declarative and cannot be replaced from WORKFLOW.md"
            );
        }
        // Another project can claim this id while the caller checks files
        // outside the lock. Only an identical version can join it unchecked.
        if current.current_declarative_versions.get(&id) != Some(&definition.definition_version())
            && current
                .declaring_projects
                .get(&id)
                .into_iter()
                .flatten()
                .any(|root| root != project_root && checked_projects.binary_search(root).is_err())
        {
            anyhow::bail!(
                "workflow '{id}' has conflicting definitions across projects registered concurrently"
            );
        }
        let mut next = RegistryState::clone(&current);
        let adopted = next.set_declarative_current(definition)?;
        next.workflow_project_roots
            .insert(project_root.to_path_buf());
        next.declaring_projects
            .entry(id)
            .or_default()
            .insert(project_root.to_path_buf());
        *current = Arc::new(next);
        Ok(adopted)
    }

    /// Include projects without a definition: any of them can add one while running.
    pub fn set_startup_project_roots(&mut self, roots: BTreeSet<PathBuf>) {
        self.state_mut().workflow_project_roots = roots;
    }

    /// Projects to inspect when a declaration is added or changed.
    pub fn workflow_project_roots(&self) -> Vec<PathBuf> {
        self.state()
            .workflow_project_roots
            .iter()
            .cloned()
            .collect()
    }

    /// Remember that `project_root` declares `definition_id`.
    pub fn record_declaring_project(&mut self, definition_id: &str, project_root: &Path) {
        self.state_mut()
            .declaring_projects
            .entry(definition_id.to_string())
            .or_default()
            .insert(project_root.to_path_buf());
    }

    /// Project roots known to declare `definition_id`, in path order.
    pub fn declaring_projects(&self, definition_id: &str) -> Vec<PathBuf> {
        self.state()
            .declaring_projects
            .get(definition_id)
            .into_iter()
            .flatten()
            .cloned()
            .collect()
    }

    pub fn register_declarative_current_batch(
        &mut self,
        definitions: impl IntoIterator<Item = DeclarativeWorkflowDefinition>,
    ) -> anyhow::Result<()> {
        let mut staged = self.clone();
        for definition in definitions {
            staged.register_declarative_current(definition)?;
        }
        *self = staged;
        Ok(())
    }

    pub fn register_declarative_historical(
        &mut self,
        definition: DeclarativeWorkflowDefinition,
    ) -> anyhow::Result<()> {
        self.ensure_mutable(&definition.policy().id)?;
        let state = self.state_mut();
        if state.definitions.contains_key(&definition.policy().id)
            && !state
                .current_declarative_versions
                .contains_key(&definition.policy().id)
        {
            anyhow::bail!(
                "historical declarative definition '{}' collides with a non-declarative current definition",
                definition.policy().id
            );
        }
        state.insert_declarative_version(definition)?;
        Ok(())
    }

    pub fn register_declarative_historical_batch(
        &mut self,
        definitions: impl IntoIterator<Item = DeclarativeWorkflowDefinition>,
    ) -> anyhow::Result<()> {
        let mut staged = self.clone();
        for definition in definitions {
            staged.register_declarative_historical(definition)?;
        }
        *self = staged;
        Ok(())
    }

    pub fn current_declarative_definition(
        &self,
        definition_id: &str,
    ) -> Option<Arc<DeclarativeWorkflowDefinition>> {
        let state = self.state();
        let version = *state.current_declarative_versions.get(definition_id)?;
        state
            .declarative_versions
            .get(&(definition_id.to_string(), version))
            .cloned()
    }

    pub fn declarative_definition(
        &self,
        definition_id: &str,
        definition_version: u32,
    ) -> Option<Arc<DeclarativeWorkflowDefinition>> {
        self.state()
            .declarative_versions
            .get(&(definition_id.to_string(), definition_version))
            .cloned()
    }

    pub fn definition_for_version(
        &self,
        definition_id: &str,
        definition_version: u32,
    ) -> Option<Arc<RegisteredWorkflowDefinition>> {
        if let Some(definition) = self.declarative_definition(definition_id, definition_version) {
            return Some(Arc::new(definition.registered().clone()));
        }
        is_builtin_definition_id(definition_id).then(|| self.definition(definition_id))?
    }

    pub fn definition_for_instance(
        &self,
        instance: &WorkflowInstance,
    ) -> Option<Arc<RegisteredWorkflowDefinition>> {
        if is_builtin_definition_id(&instance.definition_id) {
            return self.definition(&instance.definition_id);
        }
        match self.resolve_declarative_definition(instance) {
            DeclarativeDefinitionResolution::Resolved(definition) => {
                Some(Arc::new(definition.registered().clone()))
            }
            DeclarativeDefinitionResolution::PinError(_) => None,
            DeclarativeDefinitionResolution::NotDeclarative => {
                self.definition(&instance.definition_id)
            }
        }
    }

    pub fn resolve_declarative_definition(
        &self,
        instance: &WorkflowInstance,
    ) -> DeclarativeDefinitionResolution {
        let state = self.state();
        if state.definitions.contains_key(&instance.definition_id)
            && !state
                .current_declarative_versions
                .contains_key(&instance.definition_id)
        {
            return DeclarativeDefinitionResolution::NotDeclarative;
        }
        let definition = state
            .declarative_versions
            .get(&(instance.definition_id.clone(), instance.definition_version))
            .cloned();
        let is_declarative = definition.is_some()
            || state
                .declarative_versions
                .keys()
                .any(|(definition_id, _)| definition_id == &instance.definition_id);
        if !is_declarative {
            if is_builtin_definition_id(&instance.definition_id) {
                return DeclarativeDefinitionResolution::NotDeclarative;
            }
            if instance.data.get("definition_hash").is_some() {
                return DeclarativeDefinitionResolution::PinError(
                    DeclarativeDefinitionPinError::MissingVersion,
                );
            }
            return DeclarativeDefinitionResolution::NotDeclarative;
        }
        let Some(definition) = definition else {
            return DeclarativeDefinitionResolution::PinError(
                DeclarativeDefinitionPinError::MissingVersion,
            );
        };
        if is_builtin_definition_id(&instance.definition_id) {
            return DeclarativeDefinitionResolution::Resolved(definition);
        }
        let Some(expected_hash) = instance.data.get("definition_hash") else {
            return DeclarativeDefinitionResolution::PinError(
                DeclarativeDefinitionPinError::MissingHash,
            );
        };
        let Some(expected_hash) = expected_hash.as_str() else {
            return DeclarativeDefinitionResolution::PinError(
                DeclarativeDefinitionPinError::InvalidHash,
            );
        };
        if !is_canonical_definition_hash(expected_hash) {
            return DeclarativeDefinitionResolution::PinError(
                DeclarativeDefinitionPinError::InvalidHash,
            );
        }
        if definition.definition_hash() != expected_hash {
            return DeclarativeDefinitionResolution::PinError(
                DeclarativeDefinitionPinError::HashMismatch,
            );
        }
        DeclarativeDefinitionResolution::Resolved(definition)
    }

    pub fn state_definition_for_version(
        &self,
        definition_id: &str,
        definition_version: u32,
        state: &str,
    ) -> Option<WorkflowStateDefinition> {
        state_definition(
            self.definition_for_version(definition_id, definition_version)?,
            state,
        )
    }

    pub fn state_definition_for_instance(
        &self,
        instance: &WorkflowInstance,
        state: &str,
    ) -> Option<WorkflowStateDefinition> {
        state_definition(self.definition_for_instance(instance)?, state)
    }
}

fn validate_declarative_definition(
    definition: &DeclarativeWorkflowDefinition,
) -> anyhow::Result<()> {
    WorkflowDefinitionRegistry::validate_registered_definition(definition.registered())?;
    if definition.registered().id != definition.policy().id {
        anyhow::bail!(
            "declarative workflow registry definition id '{}' does not match policy id '{}'",
            definition.registered().id,
            definition.policy().id
        );
    }
    if !is_builtin_definition_id(&definition.policy().id) {
        let (expected_version, expected_hash) =
            declarative_definition_identity(definition.policy(), definition.activity_contracts())?;
        if definition.definition_version() != expected_version
            || definition.definition_hash() != expected_hash
        {
            anyhow::bail!(
                "declarative workflow definition '{}' identity does not match its canonical policy",
                definition.policy().id
            );
        }
    }
    Ok(())
}

fn is_canonical_definition_hash(value: &str) -> bool {
    value.strip_prefix("sha256:").is_some_and(|digest| {
        digest.len() == 64
            && digest
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    })
}

fn state_definition(
    definition: Arc<RegisteredWorkflowDefinition>,
    state: &str,
) -> Option<WorkflowStateDefinition> {
    definition
        .states
        .iter()
        .find(|definition| definition.key.state.as_ref() == state)
        .cloned()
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

#[cfg(test)]
#[path = "versioning_tests.rs"]
mod tests;
