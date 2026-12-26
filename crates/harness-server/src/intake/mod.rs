use async_trait::async_trait;
use chrono::{DateTime, Utc};
use harness_core::config::isolation::IsolationTrustClass;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use crate::http::AppState;
use crate::services::execution::QueueDomain;
use crate::workflow_runtime_submission::{
    runtime_models::{TaskFailureKind, TaskId, TaskStatus},
    CreateTaskRequest, MAX_TASK_PRIORITY,
};

pub mod binding;
mod declarative_routing;
mod direct_dispatch;
pub mod feishu;
mod github_coverage_gate;
mod github_coverage_recovery;
mod github_issue_links;
pub mod github_issues;

/// Normalized issue from any intake source.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IncomingIssue {
    /// Source identifier: "github", "feishu", "dashboard".
    pub source: String,
    /// Source-specific unique ID (e.g. GitHub issue number, feishu message_id).
    pub external_id: String,
    /// Human-readable identifier (e.g. "#42", "feishu-msg-xxx").
    pub identifier: String,
    pub title: String,
    pub description: Option<String>,
    /// Repository slug "owner/repo" for GitHub sources.
    pub repo: Option<String>,
    pub url: Option<String>,
    pub priority: Option<i32>,
    pub labels: Vec<String>,
    pub created_at: Option<DateTime<Utc>>,
    /// Trust class derived from source metadata. Non-GitHub/internal sources default to trusted.
    #[serde(default)]
    pub author_trust_class: IsolationTrustClass,
    /// Project root override for this issue's repo.
    #[serde(default)]
    pub project_root: Option<std::path::PathBuf>,
}

/// Result passed to `IntakeSource::on_task_complete`.
pub struct TaskCompletionResult {
    pub status: TaskStatus,
    pub failure_kind: Option<TaskFailureKind>,
    pub pr_url: Option<String>,
    pub error: Option<String>,
    pub summary: String,
}

/// Trait for intake channels. Each channel polls or listens and produces `IncomingIssue`s.
#[allow(
    clippy::double_must_use,
    reason = "async_trait generates must_use on boxed Future (rust-clippy#17529)"
)]
#[async_trait]
pub trait IntakeSource: Send + Sync {
    fn name(&self) -> &str;

    /// Fetch new issues that haven't been dispatched yet.
    async fn poll(&self) -> anyhow::Result<Vec<IncomingIssue>>;

    /// Mark an issue as dispatched so it won't be returned by future polls.
    async fn mark_dispatched(&self, external_id: &str, task_id: &TaskId) -> anyhow::Result<()>;

    /// Remove an issue from the dispatched set (e.g. on enqueue failure).
    async fn unmark_dispatched(&self, external_id: &str);

    /// Called when a task spawned from this source reaches a terminal state.
    async fn on_task_complete(
        &self,
        external_id: &str,
        result: &TaskCompletionResult,
    ) -> anyhow::Result<()>;
}

#[derive(Clone)]
pub struct IntakeSourceRegistration {
    pub source: Arc<dyn IntakeSource>,
    pub repo_hint: Option<String>,
}

impl IntakeSourceRegistration {
    pub fn new(source: Arc<dyn IntakeSource>, repo_hint: Option<String>) -> Self {
        Self { source, repo_hint }
    }
}

/// Orchestrates all registered intake sources with direct workflow-runtime dispatch.
///
/// GitHub issues pass through a server-owned coverage gate and are submitted
/// directly into the `github_issue_pr` runtime workflow when uncovered.
pub struct IntakeOrchestrator {
    sources: Vec<IntakeSourceRegistration>,
    poll_interval: Duration,
    /// Last readable binding state. A missing key means no issues have been
    /// polled for this repo yet, so the startup declaration still applies.
    bound_repos: Mutex<HashMap<(String, PathBuf), bool>>,
}

impl IntakeOrchestrator {
    pub fn new(
        sources: Vec<IntakeSourceRegistration>,
        poll_interval: Duration,
        _planner_agent: Option<String>,
        _sprint_timeout: Duration,
        _retry_backoff_base: Duration,
        _retry_backoff_max: Duration,
    ) -> Self {
        Self {
            sources,
            poll_interval,
            bound_repos: Mutex::default(),
        }
    }

    /// Whether a repo that had a binding when it last had issues has lost it.
    /// An editor or a git checkout can leave the file empty or absent for a
    /// moment, so the caller waits one tick before it treats the binding as
    /// removed.
    fn binding_just_disappeared(
        &self,
        repo: &str,
        project_root: &Path,
        has_binding: bool,
        registry: Option<&harness_workflow::runtime::WorkflowDefinitionRegistry>,
    ) -> bool {
        let previous = self
            .bound_repos
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert((repo.to_string(), project_root.to_path_buf()), has_binding);
        !has_binding
            && previous.unwrap_or_else(|| {
                registry.is_some_and(|registry| {
                    registry.known_definition_ids().iter().any(|id| {
                        registry
                            .declaring_projects(id)
                            .iter()
                            .any(|root| root == project_root)
                            && registry
                                .current_declarative_definition(id)
                                .is_some_and(|flow| flow.policy().intake.is_some())
                    })
                })
            })
    }

    /// Spawn the poll loop as a background task. No-op if there are no sources.
    pub fn start(self, state: Arc<AppState>) {
        if self.sources.is_empty() {
            tracing::debug!("intake: no sources configured, poller not started");
            return;
        }
        tracing::info!(
            source_count = self.sources.len(),
            poll_interval_secs = self.poll_interval.as_secs(),
            "intake orchestrator started"
        );
        tokio::spawn(async move {
            let mw = &state.core.server.config.maintenance_window;
            let mut was_in_window = state
                .core
                .maintenance_active
                .load(std::sync::atomic::Ordering::Relaxed);
            loop {
                tokio::time::sleep(self.poll_interval).await;
                let in_window = mw.in_quiet_window(chrono::Utc::now());
                if in_window != was_in_window {
                    state
                        .core
                        .maintenance_active
                        .store(in_window, std::sync::atomic::Ordering::Relaxed);
                    tracing::info!(in_window, "maintenance window state changed");
                    was_in_window = in_window;
                }
                if in_window {
                    tracing::debug!("intake: quiet window active, skipping tick");
                    continue;
                }
                self.poll_tick(&state).await;
            }
        });
    }

    async fn poll_tick(&self, state: &Arc<AppState>) {
        // 1. Collect all new issues from all sources, grouped by repo.
        type RepoIssues = Vec<(Arc<dyn IntakeSource>, IncomingIssue)>;
        let mut by_repo: std::collections::HashMap<String, RepoIssues> =
            std::collections::HashMap::new();

        for registration in &self.sources {
            let source = &registration.source;
            if source.name() == "github" {
                if let Some(repo) = registration.repo_hint.as_deref() {
                    state.intake.record_github_token_dispatch(
                        repo,
                        crate::http::GitHubTokenDispatchMetric::ServerGithubPoll,
                    );
                }
            }
            let issues = match source.poll().await {
                Ok(issues) => issues,
                Err(e) => {
                    tracing::error!(source = source.name(), "intake poll failed: {e}");
                    continue;
                }
            };
            for issue in issues {
                let repo_key = intake_repo_key(source.name(), issue.repo.as_deref());
                by_repo
                    .entry(repo_key)
                    .or_default()
                    .push((Arc::clone(source), issue));
            }
        }

        if by_repo.is_empty() {
            return;
        }

        // The sources an intake binding may name, as validated at startup.
        let routed_sources = state
            .intake
            .github_pollers
            .iter()
            .map(|source| source.name().to_string())
            .collect();

        // 2. Dispatch uncovered issues for each repo in parallel.
        let mut handles = Vec::new();
        for (repo, issues) in by_repo {
            let project_root = issues
                .first()
                .and_then(|(_, i)| i.project_root.clone())
                .unwrap_or_else(|| state.core.project_root.clone());
            let project_id = tokio::fs::canonicalize(&project_root)
                .await
                .unwrap_or_else(|_| state.core.project_root.clone())
                .to_string_lossy()
                .into_owned();
            if let Some(workflows) = state.core.project_workflow_store.as_ref() {
                if let Err(e) = workflows
                    .record_poll_started(&project_id, Some(&repo))
                    .await
                {
                    tracing::warn!(
                        repo,
                        "intake: failed to mark project workflow poll state: {e}"
                    );
                }
            }
            // Read the binding from the project's current WORKFLOW.md, so an edit
            // applies from the next tick. If it cannot be read, leave the issues
            // for a later tick: dispatching them now could send one that belongs
            // to the declarative definition down the default path.
            let registry = state
                .core
                .workflow_runtime_store
                .as_deref()
                .map(|store| store.definition_registry());
            let binding = match binding::load_intake_binding(
                &project_root,
                &routed_sources,
                registry,
            ) {
                Ok(binding) => binding,
                Err(error) => {
                    tracing::error!(
                        repo,
                        project = %project_root.display(),
                        skipped_issues = issues.len(),
                        "intake: invalid WORKFLOW.md, skipping this project's issues until it is fixed: {error}"
                    );
                    record_intake_idle(state, &project_id, Some(&repo), 0).await;
                    continue;
                }
            };
            if self.binding_just_disappeared(
                &repo,
                Path::new(&project_id),
                binding.is_some(),
                registry,
            ) {
                tracing::warn!(
                    repo,
                    project = %project_root.display(),
                    skipped_issues = issues.len(),
                    "intake: WORKFLOW.md no longer declares an intake binding; its issues use the default path from the next tick"
                );
                record_intake_idle(state, &project_id, Some(&repo), 0).await;
                continue;
            }
            let live_subjects = match declarative_routing::live_declarative_subjects(
                state,
                issues.iter().map(|(_, issue)| issue),
            )
            .await
            {
                Ok(live_subjects) => live_subjects,
                Err(error) => {
                    tracing::warn!(
                        repo,
                        "intake: failed to look up live declarative workflows, skipping this tick: {error}"
                    );
                    record_intake_idle(state, &project_id, Some(&repo), 0).await;
                    continue;
                }
            };
            let mut uncovered_issues = Vec::new();
            for (source, issue) in issues {
                // GH-1656: declarative intake routing runs first and is
                // exclusive: a routed issue never reaches the github path. An
                // issue that either path has taken stays there, whatever the
                // edited labels say now.
                let live_definition = declarative_routing::declarative_intake_subject_key(&issue)
                    .ok()
                    .and_then(|subject_key| live_subjects.get(&subject_key));
                let matched = binding.as_ref().filter(|binding| binding.matches(&issue));
                if let Some(binding) = matched {
                    let taken_by_issue_workflow = match declarative_routing::has_issue_workflow(
                        state,
                        &project_root,
                        &project_id,
                        &issue,
                    )
                    .await
                    {
                        Ok(taken) => taken,
                        Err(error) => {
                            tracing::warn!(
                                repo,
                                external_id = issue.external_id,
                                "intake: failed to look up the issue workflow, skipping this tick: {error}"
                            );
                            continue;
                        }
                    };
                    if live_definition.is_some() || !taken_by_issue_workflow {
                        declarative_routing::route_declarative_intake(
                            state,
                            &project_root,
                            &source,
                            &issue,
                            binding,
                            live_definition.is_some(),
                        )
                        .await;
                        continue;
                    }
                } else if let Some(definition_id) = live_definition {
                    declarative_routing::audit(
                        state,
                        &issue,
                        source.name(),
                        definition_id,
                        "suppressed_live",
                        None,
                    )
                    .await;
                    continue;
                }
                let Some(issue_number) = github_direct_issue_number(source.name(), &issue) else {
                    enqueue_fallback_intake_issue(
                        state,
                        Arc::clone(&source),
                        issue,
                        project_root.clone(),
                    )
                    .await;
                    continue;
                };
                let fact_hash = match github_coverage_gate::record_issue_remote_fact_snapshot(
                    state.core.workflow_runtime_store.as_deref(),
                    &repo,
                    issue_number,
                    &issue,
                )
                .await
                {
                    Ok(fact_hash) => fact_hash,
                    Err(error) => {
                        tracing::warn!(
                            repo,
                            issue = issue_number,
                            "intake: failed to record GitHub issue remote fact, skipping this tick: {error}"
                        );
                        continue;
                    }
                };
                match github_coverage_gate::check_github_issue_coverage(
                    state.core.issue_workflow_store.as_deref(),
                    state.core.workflow_runtime_store.as_deref(),
                    &project_root,
                    &project_id,
                    &repo,
                    issue_number,
                    issue.author_trust_class,
                    state.core.server.config.server.github_token.as_deref(),
                )
                .await
                {
                    Ok(github_coverage_gate::GitHubIssueCoverage::Covered {
                        source: coverage_source,
                        state: workflow_state,
                    }) => {
                        state.intake.record_github_token_dispatch(
                            &repo,
                            crate::http::GitHubTokenDispatchMetric::AgentSkippedCoveredIssue,
                        );
                        tracing::info!(
                            repo,
                            issue = issue_number,
                            coverage_source,
                            workflow_state = %workflow_state,
                            "intake: skipping covered GitHub issue before runtime dispatch"
                        );
                    }
                    Ok(github_coverage_gate::GitHubIssueCoverage::Uncovered) => {
                        uncovered_issues.push(direct_dispatch::DirectDispatchIssue {
                            source,
                            issue,
                            fact_hash,
                        });
                    }
                    Err(error) => {
                        tracing::warn!(
                            repo,
                            issue = issue_number,
                            "intake: failed to check GitHub issue coverage, skipping this tick: {error}"
                        );
                    }
                }
            }
            if uncovered_issues.is_empty() {
                tracing::debug!(
                    repo,
                    "intake: all GitHub issues covered before runtime dispatch"
                );
                record_intake_idle(state, &project_id, Some(&repo), 0).await;
                continue;
            }
            let state = Arc::clone(state);
            handles.push(tokio::spawn(async move {
                direct_dispatch::run_direct_issue_dispatch(
                    &state,
                    &repo,
                    uncovered_issues,
                    project_root,
                    project_id,
                )
                .await;
            }));
        }

        // Wait for all repo dispatch tasks to finish.
        for handle in handles {
            if let Err(e) = handle.await {
                tracing::error!("intake: repo dispatch task panicked: {e}");
            }
        }
    }
}

fn intake_repo_key(source_name: &str, repo: Option<&str>) -> String {
    let repo = repo.unwrap_or("default");
    if source_name == "github" {
        repo.to_ascii_lowercase()
    } else {
        repo.to_string()
    }
}

async fn record_intake_idle(
    state: &Arc<AppState>,
    project_id: &str,
    repo: Option<&str>,
    dispatched: usize,
) {
    if let Some(workflows) = state.core.project_workflow_store.as_ref() {
        if let Err(error) = workflows.record_idle(project_id, repo).await {
            tracing::warn!(
                repo = repo.unwrap_or("<none>"),
                dispatched,
                "intake: failed to mark project workflow idle after poll tick: {error}"
            );
        }
    }
}

fn github_direct_issue_number(source_name: &str, issue: &IncomingIssue) -> Option<u64> {
    (source_name == "github")
        .then(|| issue.external_id.parse::<u64>().ok())
        .flatten()
}

async fn enqueue_fallback_intake_issue(
    state: &Arc<AppState>,
    source: Arc<dyn IntakeSource>,
    issue: IncomingIssue,
    default_project_root: std::path::PathBuf,
) {
    let external_id = issue.external_id.clone();
    let req = fallback_intake_task_request(&issue, source.name(), default_project_root);
    match state
        .execution_svc
        .enqueue_in_domain(req, QueueDomain::Primary)
        .await
    {
        Ok(task_id) => {
            if let Err(error) = source.mark_dispatched(&external_id, &task_id).await {
                tracing::warn!(
                    source = source.name(),
                    external_id,
                    task_id = %task_id,
                    "intake: fallback task was enqueued but mark_dispatched failed: {error}"
                );
            }
        }
        Err(error) => {
            source.unmark_dispatched(&external_id).await;
            tracing::error!(
                source = source.name(),
                external_id,
                "intake: fallback task enqueue failed: {error}"
            );
        }
    }
}

fn fallback_intake_task_request(
    issue: &IncomingIssue,
    source_name: &str,
    default_project_root: std::path::PathBuf,
) -> CreateTaskRequest {
    let priority = issue
        .priority
        .and_then(|priority| u8::try_from(priority).ok())
        .filter(|priority| *priority <= MAX_TASK_PRIORITY)
        .unwrap_or_default();
    CreateTaskRequest {
        pr: (source_name == "github")
            .then(|| issue.external_id.strip_prefix("pr:")?.parse::<u64>().ok())
            .flatten(),
        prompt: Some(build_prompt_from_issue(issue)),
        project: Some(issue.project_root.clone().unwrap_or(default_project_root)),
        source: Some(source_name.to_string()),
        external_id: Some(issue.external_id.clone()),
        repo: issue.repo.clone(),
        labels: issue.labels.clone(),
        priority,
        ..Default::default()
    }
}

/// Build an `IntakeOrchestrator` from config, registering all enabled sources.
///
/// `github_sources` must be the same `Arc<dyn IntakeSource>` instances used by
/// the completion callback so that `on_task_complete` (e.g. removing a failed
/// issue from the `dispatched` map) operates on the live poller's in-memory
/// state rather than a detached clone.
pub fn build_orchestrator(
    config: &harness_core::config::intake::IntakeConfig,
    feishu_intake: Option<Arc<feishu::FeishuIntake>>,
    github_sources: Vec<IntakeSourceRegistration>,
) -> IntakeOrchestrator {
    let mut sources: Vec<IntakeSourceRegistration> = Vec::new();
    let mut poll_interval = Duration::from_secs(30);
    let mut planner_agent = None;
    let mut sprint_timeout = Duration::from_secs(3 * 60 * 60);
    let mut retry_backoff_base = Duration::from_secs(15);
    let mut retry_backoff_max = Duration::from_secs(120);

    if let Some(gh_config) = &config.github {
        if gh_config.enabled && gh_config.mode.poller_enabled() {
            poll_interval = Duration::from_secs(gh_config.poll_interval_secs);
            planner_agent = gh_config.planner_agent.clone();
            sprint_timeout = Duration::from_secs(gh_config.sprint_timeout_secs);
            retry_backoff_base = Duration::from_secs(gh_config.retry_backoff_base_secs);
            retry_backoff_max = Duration::from_secs(
                gh_config
                    .retry_backoff_max_secs
                    .max(gh_config.retry_backoff_base_secs),
            );
            if github_sources.is_empty() {
                tracing::info!("intake: no GitHub issue pollers registered");
            }
            sources.extend(github_sources);
        }
    }

    if let Some(feishu_config) = &config.feishu {
        if feishu_config.enabled {
            if !feishu::has_verification_token(feishu_config) {
                tracing::error!(
                    "intake: Feishu enabled but verification_token is missing; orchestrator skipped registration"
                );
            } else {
                let intake = feishu_intake
                    .unwrap_or_else(|| Arc::new(feishu::FeishuIntake::new(feishu_config.clone())));
                sources.push(IntakeSourceRegistration::new(intake, None));
                tracing::info!(
                    trigger_keyword = %feishu_config.trigger_keyword,
                    "intake: Feishu bot registered in orchestrator"
                );
            }
        }
    }

    IntakeOrchestrator::new(
        sources,
        poll_interval,
        planner_agent,
        sprint_timeout,
        retry_backoff_base,
        retry_backoff_max,
    )
}

pub(crate) fn build_prompt_from_issue(issue: &IncomingIssue) -> String {
    harness_core::prompts::intake::from_incoming_issue(
        &harness_core::prompts::intake::IncomingIssueView {
            source: &issue.source,
            identifier: &issue.identifier,
            title: &issue.title,
            url: issue.url.as_deref(),
            description: issue.description.as_deref(),
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn incoming_issue(source: &str, external_id: &str) -> IncomingIssue {
        IncomingIssue {
            source: source.to_string(),
            external_id: external_id.to_string(),
            identifier: external_id.to_string(),
            title: "Investigate intake fallback".to_string(),
            description: Some("Handle the incoming item.".to_string()),
            repo: Some("owner/repo".to_string()),
            url: None,
            priority: Some(2),
            labels: vec!["inbox".to_string()],
            created_at: None,
            author_trust_class: harness_core::config::isolation::IsolationTrustClass::Trusted,
            project_root: None,
        }
    }

    #[test]
    fn github_poll_pull_request_uses_native_pr_intake() {
        let issue = incoming_issue("github", "pr:42");
        let req = fallback_intake_task_request(&issue, "github", "/tmp/project".into());
        assert_eq!(req.pr, Some(42));
        assert_eq!(req.issue, None);
        assert_eq!(github_direct_issue_number("github", &issue), None);
        let other = fallback_intake_task_request(&issue, "feishu", "/tmp/project".into());
        assert_eq!(other.pr, None);
    }

    #[test]
    fn github_direct_issue_number_only_accepts_numeric_github_issues() {
        assert_eq!(
            github_direct_issue_number("github", &incoming_issue("github", "42")),
            Some(42)
        );
        assert_eq!(
            github_direct_issue_number("github", &incoming_issue("github", "msg-42")),
            None
        );
        assert_eq!(
            github_direct_issue_number("feishu", &incoming_issue("feishu", "42")),
            None
        );
    }

    #[test]
    fn fallback_intake_task_request_preserves_source_identity() {
        let project_root = std::path::PathBuf::from("/tmp/project");
        let issue = incoming_issue("feishu", "msg-42");

        let req = fallback_intake_task_request(&issue, "feishu", project_root.clone());

        assert!(req
            .prompt
            .as_deref()
            .is_some_and(|prompt| prompt.contains("feishu")));
        assert_eq!(req.project, Some(project_root));
        assert_eq!(req.source.as_deref(), Some("feishu"));
        assert_eq!(req.external_id.as_deref(), Some("msg-42"));
        assert_eq!(req.repo.as_deref(), Some("owner/repo"));
        assert_eq!(req.labels, vec!["inbox"]);
        assert_eq!(req.priority, 2);
        assert_eq!(req.issue, None);
    }

    #[test]
    fn github_intake_repo_key_is_canonical_for_the_entire_poll_tick() {
        assert_eq!(
            intake_repo_key("github", Some("Owner/Repo")),
            intake_repo_key("github", Some("owner/repo"))
        );
        assert_eq!(
            intake_repo_key("feishu", Some("Team/Channel")),
            "Team/Channel"
        );
    }
}

/// Poll ticks around a WORKFLOW.md edit: the next tick routes by the edited
/// binding, and an unreadable file never sends work down the default path.
#[cfg(test)]
mod live_binding_tests {
    use super::*;

    const DEFINITION_ID: &str = "live_intake_flow";

    /// Hands out the issues of the current tick and records which were dispatched.
    struct FakeSource {
        name: &'static str,
        issues: Mutex<Vec<IncomingIssue>>,
        handled: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl IntakeSource for FakeSource {
        fn name(&self) -> &str {
            self.name
        }

        async fn poll(&self) -> anyhow::Result<Vec<IncomingIssue>> {
            Ok(std::mem::take(
                &mut *self.issues.lock().expect("issues lock"),
            ))
        }

        async fn mark_dispatched(&self, external_id: &str, _: &TaskId) -> anyhow::Result<()> {
            self.record(external_id);
            Ok(())
        }

        async fn unmark_dispatched(&self, external_id: &str) {
            self.record(external_id);
        }

        async fn on_task_complete(&self, _: &str, _: &TaskCompletionResult) -> anyhow::Result<()> {
            Ok(())
        }
    }

    impl FakeSource {
        fn record(&self, external_id: &str) {
            self.handled
                .lock()
                .expect("handled lock")
                .push(external_id.to_string());
        }
    }

    fn issue(external_id: &str, label: &str) -> IncomingIssue {
        IncomingIssue {
            source: "fake".to_string(),
            external_id: external_id.to_string(),
            identifier: external_id.to_string(),
            title: "fixture".to_string(),
            description: None,
            repo: None,
            url: None,
            priority: None,
            labels: vec![label.to_string()],
            created_at: None,
            author_trust_class: IsolationTrustClass::Trusted,
            project_root: None,
        }
    }

    fn write_workflow(project_root: &Path, source: &str, label: &str) -> anyhow::Result<()> {
        std::fs::write(
            project_root.join("WORKFLOW.md"),
            format!(
                "---
definition:
  id: {DEFINITION_ID}
  initial: checking
  states:
    checking: {{ activity: check, on_success: done }}
    blocked: {{ progress: operator_gate }}
  terminal: {{ done: succeeded, failed: failed, cancelled: cancelled }}
  intake:
    source: {source}
    filter: {{ labels: [{label}] }}
    max_active_instances: 8
activities:
  check: {{ prompt: Check it. }}
---
Live intake fixture.
"
            ),
        )?;
        Ok(())
    }

    struct Fixture {
        state: Arc<AppState>,
        source: Arc<FakeSource>,
        orchestrator: IntakeOrchestrator,
    }

    impl Fixture {
        async fn new(project_root: &Path, name: &'static str) -> anyhow::Result<Self> {
            let source = Arc::new(FakeSource {
                name,
                issues: Mutex::default(),
                handled: Mutex::default(),
            });
            let mut state = crate::test_helpers::make_test_state_with_registry(
                project_root,
                harness_agents::registry::AgentRegistry::new("test"),
            )
            .await?;
            state.intake.github_pollers = vec![source.clone()];
            let orchestrator = IntakeOrchestrator::new(
                vec![IntakeSourceRegistration::new(source.clone(), None)],
                Duration::ZERO,
                None,
                Duration::ZERO,
                Duration::ZERO,
                Duration::ZERO,
            );
            Ok(Self {
                state: Arc::new(state),
                source,
                orchestrator,
            })
        }

        fn register(&self, root: &Path) -> anyhow::Result<()> {
            let store = self
                .state
                .core
                .workflow_runtime_store
                .as_ref()
                .expect("test store");
            crate::workflow_runtime_submission::resolve_declarative_definition_for_project(
                store.definition_registry(),
                &root.canonicalize()?,
                DEFINITION_ID,
            )?;
            Ok(())
        }

        /// Run one poll tick that finds `issue`. Returns whether any path took it,
        /// and whether it runs under the declarative definition.
        async fn tick(&self, issue: IncomingIssue) -> anyhow::Result<(bool, bool)> {
            let external_id = issue.external_id.clone();
            *self.source.issues.lock().expect("issues lock") = vec![issue];
            self.orchestrator.poll_tick(&self.state).await;
            let taken = std::mem::take(&mut *self.source.handled.lock().expect("handled lock"));
            let store = self
                .state
                .core
                .workflow_runtime_store
                .as_ref()
                .expect("test state has a runtime store");
            let routed = store
                .list_nonterminal_instances_by_definition(DEFINITION_ID, None, None)
                .await?
                .iter()
                .any(|instance| {
                    instance
                        .subject
                        .subject_key
                        .ends_with(&format!(":{external_id}"))
                });
            Ok((taken == [external_id], routed))
        }
    }

    const ROUTED: (bool, bool) = (true, true);
    const DEFAULT_PATH: (bool, bool) = (true, false);
    const LEFT_FOR_LATER: (bool, bool) = (false, false);

    #[tokio::test]
    async fn a_broken_flow_cannot_send_old_labels_down_the_default_path() -> anyhow::Result<()> {
        if !crate::test_helpers::db_tests_enabled().await {
            return Ok(());
        }
        let project = tempfile::tempdir()?;
        let fixture = Fixture::new(project.path(), "fake").await?;
        write_workflow(project.path(), "fake", "docs")?;
        assert_eq!(fixture.tick(issue("A-1", "docs")).await?, ROUTED);

        write_workflow(project.path(), "fake", "review")?;
        let path = project.path().join("WORKFLOW.md");
        let valid = std::fs::read_to_string(&path)?;
        std::fs::write(
            &path,
            valid.replace("on_success: done", "on_success: missing"),
        )?;
        assert_eq!(fixture.tick(issue("A-2", "docs")).await?, LEFT_FOR_LATER);
        std::fs::write(&path, valid)?;
        assert_eq!(fixture.tick(issue("A-2", "docs")).await?, DEFAULT_PATH);
        Ok(())
    }

    #[tokio::test]
    async fn conflicting_intake_edits_pause_even_unmatched_issues() -> anyhow::Result<()> {
        if !crate::test_helpers::db_tests_enabled().await {
            return Ok(());
        }
        let project = tempfile::tempdir()?;
        let other = tempfile::tempdir()?;
        let fixture = Fixture::new(project.path(), "fake").await?;
        for root in [project.path(), other.path()] {
            write_workflow(root, "fake", "docs")?;
            fixture.register(root)?;
        }
        write_workflow(project.path(), "fake", "review")?;
        assert_eq!(fixture.tick(issue("A-1", "docs")).await?, LEFT_FOR_LATER);
        write_workflow(other.path(), "fake", "review")?;
        assert_eq!(fixture.tick(issue("A-1", "docs")).await?, DEFAULT_PATH);
        Ok(())
    }

    #[tokio::test]
    async fn first_issue_observes_the_startup_binding_during_a_save() -> anyhow::Result<()> {
        if !crate::test_helpers::db_tests_enabled().await {
            return Ok(());
        }
        let project = tempfile::tempdir()?;
        let fixture = Fixture::new(project.path(), "fake").await?;
        write_workflow(project.path(), "fake", "docs")?;
        fixture.register(project.path())?;
        std::fs::write(project.path().join("WORKFLOW.md"), "")?;
        assert_eq!(fixture.tick(issue("A-1", "docs")).await?, LEFT_FOR_LATER);
        assert_eq!(fixture.tick(issue("A-1", "docs")).await?, DEFAULT_PATH);

        let unbound = tempfile::tempdir()?;
        let fixture = Fixture::new(unbound.path(), "fake").await?;
        assert_eq!(fixture.tick(issue("A-2", "docs")).await?, DEFAULT_PATH);
        Ok(())
    }

    #[tokio::test]
    async fn edited_labels_apply_on_the_next_tick() -> anyhow::Result<()> {
        if !crate::test_helpers::db_tests_enabled().await {
            return Ok(());
        }
        let project = tempfile::tempdir()?;
        let fixture = Fixture::new(project.path(), "fake").await?;

        write_workflow(project.path(), "fake", "docs")?;
        assert_eq!(fixture.tick(issue("A-1", "docs")).await?, ROUTED);
        assert_eq!(fixture.tick(issue("A-2", "review")).await?, DEFAULT_PATH);

        write_workflow(project.path(), "fake", "review")?;
        assert_eq!(fixture.tick(issue("A-3", "review")).await?, ROUTED);
        assert_eq!(fixture.tick(issue("A-4", "docs")).await?, DEFAULT_PATH);
        Ok(())
    }

    #[tokio::test]
    async fn invalid_workflow_file_leaves_issues_for_a_later_tick() -> anyhow::Result<()> {
        if !crate::test_helpers::db_tests_enabled().await {
            return Ok(());
        }
        let project = tempfile::tempdir()?;
        let fixture = Fixture::new(project.path(), "fake").await?;

        std::fs::write(
            project.path().join("WORKFLOW.md"),
            "---\ndefinition: [\n---\n",
        )?;
        assert_eq!(fixture.tick(issue("A-1", "docs")).await?, LEFT_FOR_LATER);

        write_workflow(project.path(), "unknown_source", "docs")?;
        assert_eq!(fixture.tick(issue("A-1", "docs")).await?, LEFT_FOR_LATER);

        write_workflow(project.path(), "fake", "docs")?;
        assert_eq!(fixture.tick(issue("A-1", "docs")).await?, ROUTED);

        // Empty for a moment while it is being saved, then really empty.
        std::fs::write(project.path().join("WORKFLOW.md"), "")?;
        assert_eq!(fixture.tick(issue("A-2", "docs")).await?, LEFT_FOR_LATER);
        assert_eq!(fixture.tick(issue("A-2", "docs")).await?, DEFAULT_PATH);
        Ok(())
    }

    #[tokio::test]
    async fn issue_stays_with_the_workflow_that_took_it() -> anyhow::Result<()> {
        if !crate::test_helpers::db_tests_enabled().await {
            return Ok(());
        }
        let project = tempfile::tempdir()?;
        let fixture = Fixture::new(project.path(), "github").await?;
        let github_issue = |number: &str| IncomingIssue {
            source: "github".to_string(),
            repo: Some("owner/repo".to_string()),
            ..issue(number, "docs")
        };
        let active = harness_workflow::runtime::WorkflowInstance::new(
            harness_workflow::runtime::GITHUB_ISSUE_PR_DEFINITION_ID,
            1,
            "discovered",
            harness_workflow::runtime::WorkflowSubject::new("issue", "issue:42"),
        )
        .with_id("live-intake-active-issue")
        .with_server_data(serde_json::json!({
            "project_id": project.path().canonicalize()?,
            "repo": "owner/repo",
            "issue_number": 42,
        }));
        fixture
            .state
            .core
            .workflow_runtime_store
            .as_ref()
            .expect("test state has a runtime store")
            .upsert_instance(&active)
            .await?;

        write_workflow(project.path(), "github", "docs")?;
        assert_eq!(fixture.tick(github_issue("42")).await?, LEFT_FOR_LATER);
        assert_eq!(fixture.tick(github_issue("43")).await?, ROUTED);

        // The fake source returns 43 again although it was dispatched, as a
        // poller does after a restart. No other path may take it.
        write_workflow(project.path(), "github", "review")?;
        assert_eq!(fixture.tick(github_issue("43")).await?, (false, true));
        Ok(())
    }
}
