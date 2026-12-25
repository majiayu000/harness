use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

mod agent_contract;
mod agent_contract_schemas;
mod budget;
mod candidates;
mod defaults;
mod intake_binding;
mod reserved_keys;
mod runtime_completion;
mod shared;
mod storage;
pub use agent_contract::{
    AgentContractMutationPolicy, AgentContractToolPolicy, AgentContractWorkspacePolicy,
    WorkflowAgentContract, AGENT_CONTRACT_MAX_CORRECTIONS_CEILING,
    AGENT_CONTRACT_MAX_PRIMARY_ATTEMPTS_CEILING, SUPPORTED_AGENT_CONTRACT_INPUT_SCHEMAS,
    SUPPORTED_AGENT_CONTRACT_OUTPUT_SCHEMAS,
};
pub use agent_contract_schemas::{
    agent_contract_input_schema_document, agent_contract_output_schema_document,
    validate_agent_contract_input, validate_agent_contract_output,
};
pub use budget::{RuntimeBudgetEnforcement, RuntimeBudgetPolicy};
pub use candidates::WorkflowCandidatesPolicy;
use defaults::*;
pub use intake_binding::{IntakeFilterPolicy, WorkflowDefinitionIntakePolicy};
pub use runtime_completion::RuntimeCompletionPolicy;
pub use storage::WorkflowStoragePolicy;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WorkflowDocument {
    #[serde(default)]
    pub config: WorkflowConfig,
    #[serde(default)]
    pub prompt_template: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_path: Option<String>,
    /// Ordered configured sources (central base first, repository override
    /// second) observed while loading this document. Observation-only runtime
    /// evidence: never serialized with the document.
    #[serde(skip)]
    pub sources: Vec<WorkflowSourceObservation>,
}

/// Which configured `WORKFLOW.md` file contributed to the effective document.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkflowSourceRole {
    /// The central base `WORKFLOW.md` registered next to the server config.
    CentralBase,
    /// The repository `{project_root}/WORKFLOW.md` override.
    RepositoryOverride,
    /// Reusable workflow selected by the project's workflow.file setting.
    SelectedWorkflow,
}

/// Observation-only fact about one configured workflow source file that was
/// actually read while loading the effective document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkflowSourceObservation {
    pub role: WorkflowSourceRole,
    /// Path of the file read, canonicalized when resolvable.
    pub path: PathBuf,
    /// Lowercase hex SHA-256 of the exact bytes read from the file.
    pub content_sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkflowIdentityPolicy {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default = "default_workflow_version")]
    pub version: u32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WorkflowSourcePolicy {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    #[serde(default)]
    pub active_labels: Vec<String>,
    #[serde(default)]
    pub ignore_labels: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowBasePolicy {
    #[serde(default = "default_base_remote")]
    pub remote: String,
    #[serde(default = "default_base_branch")]
    pub branch: String,
    #[serde(default = "default_true")]
    pub require_remote_head: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowWorkspacePolicy {
    #[serde(default = "default_workspace_strategy")]
    pub strategy: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root: Option<String>,
    #[serde(default = "default_workspace_branch_prefix")]
    pub branch_prefix: String,
    #[serde(default)]
    pub reuse_existing_workspace: bool,
    #[serde(default = "default_workspace_cleanup")]
    pub cleanup: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowHooksPolicy {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_create: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_run: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_run: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_remove: Option<String>,
    #[serde(default = "default_hook_timeout_secs")]
    pub timeout_secs: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WorkflowActivityPolicy {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(default)]
    pub validation: Vec<String>,
    /// Generic agent execution contract (semantic classification and other
    /// bounded no-tool judgments). Validated when a declarative definition
    /// references the activity; the resolved contract participates in the
    /// pinned definition identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_contract: Option<WorkflowAgentContract>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DeclaredProgressMode {
    CommandDriven,
    ExternalWait,
    OperatorGate,
    ParentHandoff,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct DeclaredState {
    pub activity: Option<String>,
    pub progress: Option<DeclaredProgressMode>,
    pub on_success: Option<String>,
    pub on_failure: Option<String>,
    pub on_blocked: Option<String>,
    pub on_signal: BTreeMap<String, String>,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkflowDefinitionPolicy {
    pub id: String,
    pub initial: String,
    #[serde(default)]
    pub states: BTreeMap<String, DeclaredState>,
    #[serde(default)]
    pub terminal: BTreeMap<String, String>,
    #[serde(default)]
    pub evidence_required: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    pub recovery_targets: Vec<String>,
    /// Optional intake binding (GH-1656). Absent for definitions fed only via
    /// the submission API; existing WORKFLOW.md files parse unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub intake: Option<WorkflowDefinitionIntakePolicy>,
}
impl WorkflowDefinitionPolicy {
    fn validate_identifiers(&self) -> anyhow::Result<()> {
        if let Some(intake) = &self.intake {
            intake.validate(&self.id)?;
        }
        if self.id.trim().is_empty() {
            anyhow::bail!("definition id must not be empty");
        }
        if self.initial.trim().is_empty() {
            anyhow::bail!("definition initial state must not be empty");
        }
        for (name, state) in &self.states {
            if name.trim().is_empty() {
                anyhow::bail!("definition state name must not be empty");
            }
            if state
                .activity
                .as_deref()
                .is_some_and(|value| value.trim().is_empty())
            {
                anyhow::bail!("definition state `{name}` activity must not be empty");
            }
            for signal_type in state.on_signal.keys() {
                if signal_type.trim().is_empty() {
                    anyhow::bail!("definition state `{name}` signal type must not be empty");
                }
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IssueWorkflowPolicy {
    #[serde(default = "default_force_execute_label")]
    pub force_execute_label: String,
    #[serde(default = "default_true")]
    pub auto_replan_on_plan_issue: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PrFeedbackPolicy {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_feedback_sweep_interval_secs")]
    pub sweep_interval_secs: u64,
    #[serde(default = "default_feedback_claim_stale_after_secs")]
    pub claim_stale_after_secs: u64,
    #[serde(default = "default_true")]
    pub hygiene_enabled: bool,
    #[serde(default = "default_pr_hygiene_interval_secs")]
    pub hygiene_interval_secs: u64,
    #[serde(default = "default_pr_hygiene_dirty_age_to_repair_secs")]
    pub dirty_age_to_repair_secs: u64,
    #[serde(default = "default_pr_hygiene_dirty_age_to_comment_secs")]
    pub dirty_age_to_comment_secs: u64,
    #[serde(default = "default_pr_hygiene_rebase_needed_label")]
    pub rebase_needed_label: String,
    #[serde(default = "default_pr_hygiene_batch_limit")]
    pub hygiene_batch_limit: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimeDispatchPolicy {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_runtime_dispatch_interval_secs")]
    pub interval_secs: u64,
    #[serde(default = "default_runtime_dispatch_batch_limit")]
    pub batch_limit: u32,
    #[serde(default = "default_runtime_dispatch_defer_backoff_secs")]
    pub defer_backoff_secs: u64,
    #[serde(default = "default_runtime_dispatch_defer_backoff_max_secs")]
    pub defer_backoff_max_secs: u64,
    #[serde(default)]
    pub runtime_kind: Option<String>,
    #[serde(default)]
    pub runtime_profile: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub reasoning_effort: Option<String>,
    #[serde(default)]
    pub sandbox: Option<String>,
    #[serde(default)]
    pub approval_policy: Option<String>,
    #[serde(default)]
    pub max_turns: Option<u32>,
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    #[serde(default)]
    pub workflow_profiles: BTreeMap<String, RuntimeDispatchProfileOverride>,
    #[serde(default = "default_runtime_dispatch_activity_profiles")]
    pub activity_profiles: BTreeMap<String, RuntimeDispatchProfileOverride>,
    #[serde(default)]
    pub workflow_activity_profiles:
        BTreeMap<String, BTreeMap<String, RuntimeDispatchProfileOverride>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RuntimeDispatchProfileOverride {
    #[serde(default)]
    pub runtime_kind: Option<String>,
    #[serde(default)]
    pub runtime_profile: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub reasoning_effort: Option<String>,
    #[serde(default)]
    pub sandbox: Option<String>,
    #[serde(default)]
    pub approval_policy: Option<String>,
    #[serde(default)]
    pub max_turns: Option<u32>,
    #[serde(default)]
    pub timeout_secs: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeWorkerPolicy {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_runtime_worker_interval_secs")]
    pub interval_secs: u64,
    #[serde(default = "default_runtime_worker_concurrency")]
    pub concurrency: u32,
    #[serde(default = "default_runtime_worker_lease_ttl_secs")]
    pub lease_ttl_secs: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RuntimeRetryPolicy {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_failed_activity_retries: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_delay_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_retry_delay_secs: Option<u64>,
    #[serde(default)]
    pub activity_retries: BTreeMap<String, RuntimeActivityRetryPolicy>,
}

impl RuntimeRetryPolicy {
    pub fn is_empty(&self) -> bool {
        self.max_failed_activity_retries.is_none()
            && self.retry_delay_secs.is_none()
            && self.max_retry_delay_secs.is_none()
            && self.activity_retries.is_empty()
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RuntimeActivityRetryPolicy {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_failed_activity_retries: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_delay_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_retry_delay_secs: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WorkflowMemoryPolicy {
    #[serde(default)]
    pub enabled: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WorkflowConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub definition: Option<WorkflowDefinitionPolicy>,
    #[serde(default)]
    pub workflow: WorkflowIdentityPolicy,
    #[serde(default)]
    pub source: WorkflowSourcePolicy,
    #[serde(default)]
    pub base: WorkflowBasePolicy,
    #[serde(default)]
    pub workspace: WorkflowWorkspacePolicy,
    #[serde(default)]
    pub hooks: WorkflowHooksPolicy,
    #[serde(default)]
    pub issue_workflow: IssueWorkflowPolicy,
    #[serde(default)]
    pub pr_feedback: PrFeedbackPolicy,
    #[serde(default)]
    pub runtime_dispatch: RuntimeDispatchPolicy,
    #[serde(default)]
    pub runtime_worker: RuntimeWorkerPolicy,
    #[serde(default)]
    pub runtime_completion: RuntimeCompletionPolicy,
    #[serde(default)]
    pub runtime_retry_policy: RuntimeRetryPolicy,
    #[serde(default)]
    pub runtime_budget_policy: RuntimeBudgetPolicy,
    #[serde(default)]
    pub memory: WorkflowMemoryPolicy,
    #[serde(default)]
    pub candidates: WorkflowCandidatesPolicy,
    #[serde(default)]
    pub storage: WorkflowStoragePolicy,
    #[serde(default)]
    pub activities: BTreeMap<String, WorkflowActivityPolicy>,
}

impl Default for IssueWorkflowPolicy {
    fn default() -> Self {
        Self {
            force_execute_label: default_force_execute_label(),
            auto_replan_on_plan_issue: default_true(),
        }
    }
}

impl Default for PrFeedbackPolicy {
    fn default() -> Self {
        Self {
            enabled: default_true(),
            sweep_interval_secs: default_feedback_sweep_interval_secs(),
            claim_stale_after_secs: default_feedback_claim_stale_after_secs(),
            hygiene_enabled: default_true(),
            hygiene_interval_secs: default_pr_hygiene_interval_secs(),
            dirty_age_to_repair_secs: default_pr_hygiene_dirty_age_to_repair_secs(),
            dirty_age_to_comment_secs: default_pr_hygiene_dirty_age_to_comment_secs(),
            rebase_needed_label: default_pr_hygiene_rebase_needed_label(),
            hygiene_batch_limit: default_pr_hygiene_batch_limit(),
        }
    }
}

impl Default for RuntimeDispatchPolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            interval_secs: default_runtime_dispatch_interval_secs(),
            batch_limit: default_runtime_dispatch_batch_limit(),
            defer_backoff_secs: default_runtime_dispatch_defer_backoff_secs(),
            defer_backoff_max_secs: default_runtime_dispatch_defer_backoff_max_secs(),
            runtime_kind: None,
            runtime_profile: None,
            model: None,
            reasoning_effort: None,
            sandbox: None,
            approval_policy: None,
            max_turns: None,
            timeout_secs: None,
            workflow_profiles: BTreeMap::new(),
            activity_profiles: default_runtime_dispatch_activity_profiles(),
            workflow_activity_profiles: BTreeMap::new(),
        }
    }
}

impl RuntimeDispatchPolicy {
    fn apply_default_activity_profiles(&mut self) {
        for (activity, default_profile) in default_runtime_dispatch_activity_profiles() {
            self.activity_profiles
                .entry(activity)
                .and_modify(|profile| profile.apply_defaults_from(&default_profile))
                .or_insert(default_profile);
        }
    }
}

impl RuntimeDispatchProfileOverride {
    fn apply_defaults_from(&mut self, default: &Self) {
        if self.runtime_kind.is_none() {
            self.runtime_kind = default.runtime_kind.clone();
        }
        if self.runtime_profile.is_none() {
            self.runtime_profile = default.runtime_profile.clone();
        }
        if self.model.is_none() {
            self.model = default.model.clone();
        }
        if self.reasoning_effort.is_none() {
            self.reasoning_effort = default.reasoning_effort.clone();
        }
        if self.sandbox.is_none() {
            self.sandbox = default.sandbox.clone();
        }
        if self.approval_policy.is_none() {
            self.approval_policy = default.approval_policy.clone();
        }
        if self.max_turns.is_none() {
            self.max_turns = default.max_turns;
        }
        if self.timeout_secs.is_none() {
            self.timeout_secs = default.timeout_secs;
        }
    }
}

impl Default for RuntimeWorkerPolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            interval_secs: default_runtime_worker_interval_secs(),
            concurrency: default_runtime_worker_concurrency(),
            lease_ttl_secs: default_runtime_worker_lease_ttl_secs(),
        }
    }
}

impl Default for WorkflowIdentityPolicy {
    fn default() -> Self {
        Self {
            file: None,
            id: None,
            version: default_workflow_version(),
        }
    }
}

impl Default for WorkflowBasePolicy {
    fn default() -> Self {
        Self {
            remote: default_base_remote(),
            branch: default_base_branch(),
            require_remote_head: true,
        }
    }
}

impl Default for WorkflowWorkspacePolicy {
    fn default() -> Self {
        Self {
            strategy: default_workspace_strategy(),
            root: None,
            branch_prefix: default_workspace_branch_prefix(),
            reuse_existing_workspace: false,
            cleanup: default_workspace_cleanup(),
        }
    }
}

impl Default for WorkflowHooksPolicy {
    fn default() -> Self {
        Self {
            after_create: None,
            before_run: None,
            after_run: None,
            before_remove: None,
            timeout_secs: default_hook_timeout_secs(),
        }
    }
}

/// Load workflow policy from `{project_root}/WORKFLOW.md`.
///
/// Only the YAML front matter is parsed. Missing files or missing front matter
/// fall back to defaults.
pub fn load_workflow_config(project_root: &Path) -> anyhow::Result<WorkflowConfig> {
    load_workflow_document(project_root).map(|document| document.config)
}

/// Central base `WORKFLOW.md` path (the file that lives next to the loaded
/// server config, e.g. `config/WORKFLOW.md`). Registered once at server startup.
static WORKFLOW_BASE_PATH: OnceLock<PathBuf> = OnceLock::new();

/// Register the central base `WORKFLOW.md` (sibling of the loaded config file).
///
/// This is the single source of default workflow policy. Per-repo
/// `{project_root}/WORKFLOW.md` files are deep-merged on top of this base
/// field-by-field, so a managed repository only needs a WORKFLOW.md when it
/// wants to override specific fields; a repo with no WORKFLOW.md inherits the
/// base entirely. Set once at startup; subsequent calls are ignored.
pub fn set_workflow_base_path(path: PathBuf) {
    let _ = WORKFLOW_BASE_PATH.set(path);
}

fn workflow_base_path() -> Option<&'static Path> {
    WORKFLOW_BASE_PATH.get().map(PathBuf::as_path)
}

/// One parsed `WORKFLOW.md` file plus the digest of the exact bytes read.
struct LoadedWorkflowFile {
    front_matter: serde_yaml::Value,
    body: String,
    content_sha256: String,
}

/// Parse a single `WORKFLOW.md` into its front-matter YAML value and prompt body.
/// Returns `Ok(None)` when the file does not exist.
fn read_workflow_file(path: &Path) -> anyhow::Result<Option<LoadedWorkflowFile>> {
    let contents = match std::fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let content_sha256 = crate::stack::Sha256Digest::from_bytes(contents.as_bytes())
        .as_str()
        .to_owned();
    let (front_matter, body) = split_front_matter_and_body(&contents)
        .map_err(|e| anyhow::anyhow!("invalid workflow file {}: {e}", path.display()))?;
    let value = match front_matter {
        None => serde_yaml::Value::Null,
        Some(front_matter) if front_matter.trim().is_empty() => serde_yaml::Value::Null,
        Some(front_matter) => serde_yaml::from_str(front_matter).map_err(|e| {
            anyhow::anyhow!(
                "failed to parse workflow front matter at {}: {e}",
                path.display()
            )
        })?,
    };
    reserved_keys::reject_misplaced_completion_evidence_fields(
        &value,
        &path.display().to_string(),
    )?;
    Ok(Some(LoadedWorkflowFile {
        front_matter: value,
        body: body.trim().to_string(),
        content_sha256,
    }))
}

/// Recursively merge `over` onto `base`, except for an atomic root-level
/// `definition`. A YAML `null` keeps the base; other non-mappings replace it.
fn deep_merge_yaml(base: serde_yaml::Value, over: serde_yaml::Value) -> serde_yaml::Value {
    deep_merge_yaml_at(base, over, true)
}

fn deep_merge_yaml_at(
    base: serde_yaml::Value,
    over: serde_yaml::Value,
    root: bool,
) -> serde_yaml::Value {
    use serde_yaml::Value;
    match (base, over) {
        (Value::Mapping(mut base_map), Value::Mapping(over_map)) => {
            for (key, over_value) in over_map {
                let atomic = root && key.as_str() == Some("definition") && !over_value.is_null();
                let merged = match (atomic, base_map.remove(&key)) {
                    (true, _) => over_value,
                    (false, Some(base_value)) => deep_merge_yaml_at(base_value, over_value, false),
                    (false, None) => over_value,
                };
                base_map.insert(key, merged);
            }
            Value::Mapping(base_map)
        }
        // An explicit null override means "not set" — preserve the base value.
        (base, Value::Null) => base,
        // Scalars and sequences: the override wins outright.
        (_, over) => over,
    }
}

/// Load the workflow policy and prompt template for `project_root`.
///
/// Resolution: the central base `WORKFLOW.md` (registered via
/// [`set_workflow_base_path`], normally `config/WORKFLOW.md` next to the server
/// config) supplies defaults, and `{project_root}/WORKFLOW.md` — when present —
/// is deep-merged on top with field-level override. Either file may be absent:
/// if both are missing, defaults are returned with an empty prompt template.
/// The repo body overrides the base body only when the repo provides one.
pub fn load_workflow_document(project_root: &Path) -> anyhow::Result<WorkflowDocument> {
    load_workflow_document_with_base(project_root, workflow_base_path())
}

/// Core resolution with an explicit base path (kept separate from the global
/// registration so it can be unit-tested without touching process state).
pub(super) fn load_workflow_document_with_base(
    project_root: &Path,
    base_path: Option<&Path>,
) -> anyhow::Result<WorkflowDocument> {
    let repo_path = project_root.join("WORKFLOW.md");
    let repo = read_workflow_file(&repo_path)?;
    let project_policy = repo
        .as_ref()
        .map(|file| file.front_matter.clone())
        .unwrap_or_default();

    // The base only applies when it is a distinct file from the repo's own
    // WORKFLOW.md (otherwise a repo that *is* the config dir would merge with
    // itself).
    let base = match base_path {
        Some(base_path) if workflow_paths_are_distinct(base_path, &repo_path) => {
            read_workflow_file(base_path)?.map(|loaded| (base_path, loaded))
        }
        _ => None,
    };

    let mut sources = Vec::new();
    if let Some((base_path, base_file)) = &base {
        sources.push(WorkflowSourceObservation {
            role: WorkflowSourceRole::CentralBase,
            path: workflow_path_identity(base_path),
            content_sha256: base_file.content_sha256.clone(),
        });
    }
    if let Some(repo_file) = &repo {
        sources.push(WorkflowSourceObservation {
            role: WorkflowSourceRole::RepositoryOverride,
            path: workflow_path_identity(&repo_path),
            content_sha256: repo_file.content_sha256.clone(),
        });
    }

    let (mut merged_value, mut prompt_template, source_path) = match (base, repo) {
        (None, None) => return Ok(WorkflowDocument::default()),
        (Some((base_path, base_file)), None) => (
            base_file.front_matter,
            base_file.body,
            base_path.display().to_string(),
        ),
        (None, Some(repo_file)) => (
            repo_file.front_matter,
            repo_file.body,
            repo_path.display().to_string(),
        ),
        (Some((base_path, base_file)), Some(repo_file)) => {
            let merged = deep_merge_yaml(base_file.front_matter, repo_file.front_matter);
            let body = if repo_file.body.is_empty() {
                base_file.body
            } else {
                repo_file.body
            };
            let source = format!("{} + {}", base_path.display(), repo_path.display());
            (merged, body, source)
        }
    };

    shared::resolve(
        project_root,
        &project_policy,
        &mut merged_value,
        &mut prompt_template,
        &mut sources,
    )?;
    let mut config: WorkflowConfig = match merged_value {
        serde_yaml::Value::Null => WorkflowConfig::default(),
        value => serde_yaml::from_value(value).map_err(|e| {
            anyhow::anyhow!("failed to parse merged workflow front matter ({source_path}): {e}")
        })?,
    };
    if let Some(definition) = &config.definition {
        definition.validate_identifiers()?;
    }
    config.runtime_dispatch.apply_default_activity_profiles();
    config.runtime_budget_policy.validate()?;
    let defer_floor = config.runtime_dispatch.defer_backoff_secs;
    let defer_ceiling = config.runtime_dispatch.defer_backoff_max_secs;
    let chrono_seconds = |seconds: u64| {
        i64::try_from(seconds)
            .ok()
            .and_then(chrono::Duration::try_seconds)
            .is_some()
    };
    if defer_floor == 0
        || config.runtime_dispatch.defer_backoff_max_secs
            < config.runtime_dispatch.defer_backoff_secs
        || !chrono_seconds(defer_floor)
        || !chrono_seconds(defer_ceiling)
    {
        anyhow::bail!(
            "runtime_dispatch defer backoff requires positive Chrono-compatible seconds and max >= floor"
        );
    }

    Ok(WorkflowDocument {
        config,
        prompt_template,
        source_path: Some(source_path),
        sources,
    })
}

fn workflow_paths_are_distinct(left: &Path, right: &Path) -> bool {
    workflow_path_identity(left) != workflow_path_identity(right)
}

fn workflow_path_identity(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn split_front_matter_and_body(contents: &str) -> anyhow::Result<(Option<&str>, &str)> {
    let rest = contents
        .strip_prefix("---\r\n")
        .or_else(|| contents.strip_prefix("---\n"));
    let Some(rest) = rest else {
        return Ok((None, contents));
    };

    let mut search_start = 0;
    while let Some(relative_idx) = rest[search_start..].find("---") {
        let idx = search_start + relative_idx;
        let at_line_start = idx == 0 || rest.as_bytes().get(idx - 1) == Some(&b'\n');
        let after = &rest[idx + 3..];
        let delimiter_ends_line =
            after.starts_with("\r\n") || after.starts_with('\n') || after.is_empty();
        if at_line_start && delimiter_ends_line {
            let front_matter = &rest[..idx];
            let front_matter = front_matter
                .strip_suffix("\r\n")
                .or_else(|| front_matter.strip_suffix('\n'))
                .unwrap_or(front_matter);
            let body = after
                .strip_prefix("\r\n")
                .or_else(|| after.strip_prefix('\n'))
                .unwrap_or(after);
            return Ok((Some(front_matter), body));
        }
        search_start = idx + 3;
    }
    // Reading the whole file as prompt text would silently drop its policy.
    anyhow::bail!("front matter opened with `---` on the first line is not closed by a `---` line")
}

#[cfg(test)]
#[path = "workflow_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "workflow_agent_contract_tests.rs"]
mod agent_contract_tests;

#[cfg(test)]
#[path = "workflow_intake_binding_tests.rs"]
mod intake_binding_tests;
