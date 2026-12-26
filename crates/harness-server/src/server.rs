use crate::thread_manager::ThreadManager;
use harness_agents::registry::AgentRegistry;
use harness_core::config::workflow::load_workflow_document;
use harness_core::config::{HarnessConfig, ProjectEntry};
use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Narrow compatibility surface for integration tests that exercise server internals.
///
/// These exports are not a stable application API. Keeping them here avoids exposing
/// the implementation modules themselves while the tests are migrated incrementally.
#[doc(hidden)]
pub mod test_support {
    pub use crate::event_replay::{TaskEvent, TaskEventLog};
    pub use crate::handlers::gc::{gc_adopt, gc_run};
    pub use crate::hook_enforcer::HookEnforcer;
    pub use crate::http::{build_app_state, AppState};
    pub use crate::task_db::{migrate_legacy_task_db_if_needed, TaskDb, TASK_DB_SCHEMA};
    pub use crate::task_runner::{
        SchedulerAuthorityState, TaskKind, TaskPhase, TaskSchedulerState, TaskState, TaskStatus,
        TaskStore,
    };
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuntimeLogState {
    Disabled,
    Enabled,
    Degraded,
}

impl RuntimeLogState {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::Enabled => "enabled",
            Self::Degraded => "degraded",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeLogMetadata {
    pub state: RuntimeLogState,
    pub active_path: Option<PathBuf>,
    pub path_hint: Option<String>,
    pub retention_days: u32,
    pub retention_max_files: usize,
}

impl RuntimeLogMetadata {
    pub fn disabled(retention_days: u32, retention_max_files: usize) -> Self {
        Self {
            state: RuntimeLogState::Disabled,
            active_path: None,
            path_hint: None,
            retention_days,
            retention_max_files,
        }
    }

    pub fn enabled(active_path: PathBuf, retention_days: u32, retention_max_files: usize) -> Self {
        Self {
            state: RuntimeLogState::Enabled,
            path_hint: Some(Self::public_path_hint(&active_path)),
            active_path: Some(active_path),
            retention_days,
            retention_max_files,
        }
    }

    pub fn degraded(
        path_hint: Option<String>,
        retention_days: u32,
        retention_max_files: usize,
    ) -> Self {
        Self {
            state: RuntimeLogState::Degraded,
            active_path: None,
            path_hint,
            retention_days,
            retention_max_files,
        }
    }

    pub fn public_path_hint(path: &Path) -> String {
        path.to_string_lossy().into_owned()
    }
}

pub struct HarnessServer {
    pub config: HarnessConfig,
    pub thread_manager: ThreadManager,
    pub agent_registry: Arc<AgentRegistry>,
    pub runtime_logs: RuntimeLogMetadata,
    /// Projects to register in the project registry at startup.
    pub startup_projects: Vec<ProjectEntry>,
    /// The startup project selected as the effective default project root.
    pub startup_default_project: Option<ProjectEntry>,
}

impl HarnessServer {
    pub fn new(
        mut config: HarnessConfig,
        thread_manager: ThreadManager,
        agent_registry: AgentRegistry,
    ) -> Self {
        config.apply_derived_defaults();
        #[cfg(test)]
        crate::test_helpers::configure_test_pg_pool_defaults();
        let retention_days = config.observe.log_retention_days;
        let retention_max_files = config.observe.log_retention_max_files;
        Self {
            config,
            thread_manager,
            agent_registry: Arc::new(agent_registry),
            runtime_logs: RuntimeLogMetadata::disabled(retention_days, retention_max_files),
            startup_projects: Vec::new(),
            startup_default_project: None,
        }
    }

    /// Start in stdio mode (JSON-RPC over stdin/stdout).
    pub async fn serve_stdio(self) -> anyhow::Result<()> {
        let state = crate::http::build_app_state(Arc::new(self)).await?;
        crate::stdio::serve(state).await
    }

    /// Start in HTTP + WebSocket mode.
    pub async fn serve_http(self: Arc<Self>, addr: SocketAddr) -> anyhow::Result<()> {
        crate::http::serve(self, addr).await
    }

    pub(crate) fn configure_workflow_definition_registry(
        &self,
    ) -> anyhow::Result<harness_workflow::runtime::WorkflowDefinitionRegistry> {
        let mut registry = harness_workflow::runtime::WorkflowDefinitionRegistry::with_builtins();
        let enforced = self.completion_evidence_enforced();
        if !enforced {
            tracing::warn!(
                "deployment-wide workflow completion-evidence enforcement is disabled; terminal transitions accept agent-claimed results without server-verified evidence"
            );
        }
        registry.apply_builtin_evidence_enforcement(enforced)?;
        let (project_roots, declared) = self.load_declarative_workflow_definitions()?;
        registry.set_startup_project_roots(project_roots);
        registry.register_declarative_current_batch(
            declared.iter().map(|declared| declared.definition.clone()),
        )?;
        for declared in &declared {
            for project_root in &declared.project_roots {
                registry.record_declaring_project(&declared.definition.policy().id, project_root);
            }
        }
        Ok(registry)
    }

    fn completion_evidence_enforced(&self) -> bool {
        self.config.workflow.completion_evidence_enforced
    }

    fn load_declarative_workflow_definitions(
        &self,
    ) -> anyhow::Result<(BTreeSet<PathBuf>, Vec<DeclaredWorkflowDefinition>)> {
        let mut project_roots = BTreeSet::new();
        project_roots.insert(project_root_identity(&self.config.server.project_root));
        for project in self
            .startup_projects
            .iter()
            .chain(self.startup_default_project.iter())
        {
            project_roots.insert(project_root_identity(&project.root));
        }

        let mut definitions: Vec<DeclaredWorkflowDefinition> = Vec::new();
        for project_root in &project_roots {
            let document = load_workflow_document(project_root).map_err(|error| {
                anyhow::anyhow!(
                    "failed to load workflow definition for project '{}': {error}",
                    project_root.display()
                )
            })?;
            let Some(policy) = document.config.definition.as_ref() else {
                continue;
            };
            let definition = harness_workflow::runtime::build_declarative_definition(
                policy,
                &document.config.activities,
            )
            .map_err(|error| {
                anyhow::anyhow!(
                    "invalid workflow definition '{}' for project '{}': {error}",
                    policy.id,
                    project_root.display()
                )
            })?;
            if let Some(existing) = definitions
                .iter_mut()
                .find(|existing| existing.definition.policy().id == definition.policy().id)
            {
                if existing.definition.definition_hash() != definition.definition_hash() {
                    anyhow::bail!(
                        "workflow '{}' has conflicting definitions across projects",
                        definition.policy().id
                    );
                }
                existing.project_roots.push(project_root.clone());
            } else {
                definitions.push(DeclaredWorkflowDefinition {
                    definition,
                    project_roots: vec![project_root.clone()],
                });
            }
        }
        Ok((project_roots, definitions))
    }

    /// Build the project-scoped intake binding registry (GH-1656, T002).
    ///
    /// Enumerates the same startup projects as declarative definition
    /// registration, extracts each definition's optional `intake` block, and
    /// validates the source fail-closed against the deployment's enabled intake
    /// sources. Invalid bindings abort startup with an actionable error.
    pub fn build_intake_binding_registry(
        &self,
        routed_sources: &std::collections::HashSet<String>,
    ) -> anyhow::Result<crate::intake::binding::IntakeBindingRegistry> {
        let mut project_roots = BTreeSet::new();
        project_roots.insert(project_root_identity(&self.config.server.project_root));
        for project in self
            .startup_projects
            .iter()
            .chain(self.startup_default_project.iter())
        {
            project_roots.insert(project_root_identity(&project.root));
        }

        let mut bindings = Vec::new();
        for project_root in project_roots {
            let document = load_workflow_document(&project_root).map_err(|error| {
                anyhow::anyhow!(
                    "failed to load workflow definition for project '{}': {error}",
                    project_root.display()
                )
            })?;
            let Some(policy) = document.config.definition.as_ref() else {
                continue;
            };
            let Some(intake) = policy.intake.as_ref() else {
                continue;
            };
            let binding = crate::intake::binding::IntakeBinding::from_policy(
                &policy.id,
                intake,
                routed_sources,
            )
            .map_err(|error| {
                anyhow::anyhow!(
                    "invalid intake binding for project '{}': {error}",
                    project_root.display()
                )
            })?;
            bindings.push((
                crate::intake::binding::binding_project_key(&project_root),
                binding,
            ));
        }
        Ok(crate::intake::binding::IntakeBindingRegistry::from_bindings(bindings))
    }
}

/// A compiled definition and the startup projects that declare it.
#[derive(Debug)]
struct DeclaredWorkflowDefinition {
    definition: harness_workflow::runtime::DeclarativeWorkflowDefinition,
    project_roots: Vec<PathBuf>,
}

fn project_root_identity(root: &Path) -> PathBuf {
    std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enabled_runtime_log_metadata_uses_active_path_as_hint() {
        let active_path = PathBuf::from(
            "/tmp/harness-codex-runtime/logs/harness-serve-20260430T120000Z-pid1.log",
        );
        let metadata = RuntimeLogMetadata::enabled(active_path.clone(), 30, 30);

        assert_eq!(metadata.active_path.as_deref(), Some(active_path.as_path()));
        assert_eq!(
            metadata.path_hint.as_deref(),
            Some(active_path.to_string_lossy().as_ref())
        );
        assert_eq!(metadata.retention_max_files, 30);
    }

    #[test]
    fn startup_policy_reads_the_deployment_global_harness_config() {
        let mut config = HarnessConfig::default();
        config.workflow.completion_evidence_enforced = false;
        let server = HarnessServer::new(config, ThreadManager::new(), AgentRegistry::new("test"));

        assert!(!server.completion_evidence_enforced());
    }

    #[test]
    fn declarative_definitions_compile_as_an_atomic_startup_batch() -> anyhow::Result<()> {
        let project = tempfile::tempdir()?;
        std::fs::write(
            project.path().join("WORKFLOW.md"),
            r#"---
definition:
  id: startup_docs_review
  initial: review
  states:
    review:
      activity: review_docs
      on_success: done
      on_failure: failed
      on_blocked: blocked
      on_signal: { cancel: cancelled }
    blocked: { progress: operator_gate }
  terminal: { done: succeeded, failed: failed, cancelled: cancelled }
activities:
  review_docs: { prompt: review }
---
Review documentation.
"#,
        )?;
        let mut config = HarnessConfig::default();
        config.server.project_root = project.path().to_path_buf();
        let server = HarnessServer::new(config, ThreadManager::new(), AgentRegistry::new("test"));

        let (_, definitions) = server.load_declarative_workflow_definitions()?;
        assert_eq!(definitions.len(), 1);
        assert_eq!(definitions[0].definition.policy().id, "startup_docs_review");

        let mut registry = server.configure_workflow_definition_registry()?;
        registry.freeze();
        assert!(registry.is_frozen());
        Ok(())
    }

    #[test]
    fn rejected_new_declaration_still_blocks_conflicting_edits() -> anyhow::Result<()> {
        use crate::workflow_runtime_submission::resolve_declarative_definition_for_project as resolve;

        let flow = include_str!("../../../config/workflows/review.md");
        let id = "repository_review";
        for initial in ["".to_owned(), flow.replace(id, "other_review")] {
            let root = tempfile::tempdir()?;
            let first = root.path().canonicalize()?.join("first");
            let second = first.with_file_name("second");
            std::fs::create_dir(&first)?;
            std::fs::create_dir(&second)?;
            std::fs::write(first.join("WORKFLOW.md"), flow)?;
            std::fs::write(second.join("WORKFLOW.md"), initial)?;
            let mut config = HarnessConfig::default();
            config.server.project_root = first.clone();
            let mut server =
                HarnessServer::new(config, ThreadManager::new(), AgentRegistry::new("test"));
            server.startup_projects.push(ProjectEntry {
                name: "second".into(),
                root: second.clone(),
                default: false,
                default_agent: None,
                max_concurrent: None,
            });
            let registry = server
                .configure_workflow_definition_registry()?
                .into_shared();
            let original = resolve(&registry, &first, id)?;
            std::fs::write(
                second.join("WORKFLOW.md"),
                flow.replace("reviewing", "second_review"),
            )?;
            let conflict = |project: &Path| {
                let error =
                    resolve(&registry, project, id).expect_err("conflict must block adoption");
                assert!(
                    error.to_string().contains("conflicting definitions"),
                    "{error}"
                );
            };
            conflict(&second);
            assert_eq!(
                registry.declaring_projects(id),
                std::slice::from_ref(&first)
            );

            let edited = flow.replace("reviewing", "first_review");
            std::fs::write(first.join("WORKFLOW.md"), &edited)?;
            assert!(server.configure_workflow_definition_registry().is_err());
            conflict(&first);
            assert_eq!(
                registry.current_declarative_definition(id).unwrap(),
                original
            );

            std::fs::write(second.join("WORKFLOW.md"), edited)?;
            assert_ne!(resolve(&registry, &first, id)?, original);
        }
        Ok(())
    }

    #[test]
    fn shared_workflow_registers_once_and_resolves_each_project() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let flow = include_str!("../../../config/workflows/review.md");
        std::fs::write(root.path().join("review.md"), flow)?;
        std::fs::write(
            root.path().join("other.md"),
            flow.replace("repository_review", "other_review"),
        )?;
        let mut config = HarnessConfig::default();
        config.server.project_root = root.path().join("rust");
        let mut server =
            HarnessServer::new(config, ThreadManager::new(), AgentRegistry::new("test"));
        for (name, file, validation) in [
            ("rust", "review.md", "cargo check"),
            ("web", "review.md", "bun test"),
            ("other", "other.md", "npm test"),
        ] {
            let project = root.path().join(name);
            std::fs::create_dir(&project)?;
            std::fs::write(project.join("WORKFLOW.md"), format!("---\nworkflow: {{file: ../{file}}}\nactivities:\n  inspect_repository:\n    validation: [{validation}]\n---\n"))?;
            server.startup_projects.push(ProjectEntry {
                name: name.into(),
                root: project,
                default: false,
                default_agent: None,
                max_concurrent: None,
            });
        }
        let (_, definitions) = server.load_declarative_workflow_definitions()?;
        assert_eq!(definitions.len(), 2);
        let mut registry = server.configure_workflow_definition_registry()?;
        registry.freeze();
        for (name, id) in [
            ("rust", "repository_review"),
            ("web", "repository_review"),
            ("other", "other_review"),
        ] {
            crate::workflow_runtime_submission::resolve_declarative_definition_for_project(
                &registry,
                &root.path().join(name),
                id,
            )?;
        }
        assert!(
            crate::workflow_runtime_submission::resolve_declarative_definition_for_project(
                &registry,
                &root.path().join("rust"),
                "other_review"
            )
            .is_err()
        );
        std::fs::write(
            root.path().join("other.md"),
            flow.replace("reviewing", "inspecting"),
        )?;
        assert!(server
            .load_declarative_workflow_definitions()
            .unwrap_err()
            .to_string()
            .contains("conflicting definitions"));
        Ok(())
    }
}
