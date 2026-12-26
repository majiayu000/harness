//! Declarative intake routing (GH-1656, T004/T005/T006).
//!
//! Routes an incoming issue to a declarative workflow definition when a
//! project-scoped intake binding matches. Routing is EXCLUSIVE: a matched issue
//! is handled here and never falls through to the default `github_issue_pr`
//! path (B-006). Every non-routed outcome (live-dedupe suppression, cap skip,
//! failure) is audited — nothing is silently dropped (B-009).

use super::{
    binding::IntakeBinding, build_prompt_from_issue, github_direct_issue_number, IncomingIssue,
    IntakeSource,
};
use crate::http::AppState;
use harness_core::types::TaskId;
use harness_core::types::{Decision, Event, SessionId};
use harness_workflow::runtime::{WorkflowRuntimeStore, GITHUB_ISSUE_PR_DEFINITION_ID};
use serde_json::json;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

const INTAKE_ROUTING_HOOK: &str = "intake_routing";

/// Route an issue that matched `binding` to its declarative definition.
///
/// The issue is handled here whatever the outcome (routed, suppressed as a live
/// duplicate, skipped at cap, or failed), so the caller MUST NOT dispatch it to
/// the default github path.
pub(super) async fn route_declarative_intake(
    state: &Arc<AppState>,
    project_root: &Path,
    source: &Arc<dyn IntakeSource>,
    issue: &IncomingIssue,
    binding: &IntakeBinding,
    already_live: bool,
) {
    let definition_id = binding.definition_id.clone();
    let cap = binding.max_active_instances;
    let subject_key = match declarative_intake_subject_key(issue) {
        Ok(subject_key) => subject_key,
        Err(error) => {
            audit(
                state,
                issue,
                source.name(),
                &definition_id,
                "failed",
                Some(&format!("invalid intake identity: {error}")),
            )
            .await;
            return;
        }
    };

    let Some(store) = state.core.workflow_runtime_store.as_deref() else {
        audit(
            state,
            issue,
            source.name(),
            &definition_id,
            "failed",
            Some("workflow runtime store unavailable"),
        )
        .await;
        return;
    };

    // Dedupe (B-007): a live (nonterminal) instance keyed by the same external id
    // suppresses. `mark_dispatched` is deliberately NOT called, so once that
    // instance reaches a terminal state the issue becomes eligible again.
    if already_live {
        audit(
            state,
            issue,
            source.name(),
            &definition_id,
            "suppressed_live",
            None,
        )
        .await;
        return;
    }

    let nonterminal = match store
        .list_nonterminal_instances_by_definition(&definition_id, None, None)
        .await
    {
        Ok(instances) => instances,
        Err(error) => {
            audit(
                state,
                issue,
                source.name(),
                &definition_id,
                "failed",
                Some(&format!("cap query failed: {error}")),
            )
            .await;
            // Matched but could not verify: skip this tick without marking
            // dispatched, so the issue is retried next tick.
            return;
        }
    };

    // Cap (B-008): at the per-binding ceiling, skip without marking dispatched so
    // the issue is naturally retried on a later tick once the count drains.
    if nonterminal.len() as u32 >= cap {
        audit(
            state,
            issue,
            source.name(),
            &definition_id,
            "skipped_at_cap",
            Some(&format!("{} active >= cap {cap}", nonterminal.len())),
        )
        .await;
        return;
    }

    // Dispatch (B-005, B-011): reuse the operator declarative submission path.
    match dispatch(
        store,
        project_root,
        &definition_id,
        &subject_key,
        source,
        issue,
    )
    .await
    {
        Ok(task_id) => {
            if let Err(error) = source.mark_dispatched(&issue.external_id, &task_id).await {
                tracing::warn!(
                    source = source.name(),
                    external_id = issue.external_id,
                    definition_id,
                    "intake: declarative instance created but mark_dispatched failed: {error}"
                );
            }
            audit(state, issue, source.name(), &definition_id, "routed", None).await;
        }
        Err(error) => {
            source.unmark_dispatched(&issue.external_id).await;
            audit(
                state,
                issue,
                source.name(),
                &definition_id,
                "failed",
                Some(&error.to_string()),
            )
            .await;
        }
    }
}

/// Subject keys of `issues` that a declarative workflow is still working on,
/// with its definition id. An edited binding may no longer match such an issue.
pub(super) async fn live_declarative_subjects(
    state: &AppState,
    issues: impl Iterator<Item = &IncomingIssue>,
) -> anyhow::Result<HashMap<String, String>> {
    let Some(store) = state.core.workflow_runtime_store.as_deref() else {
        return Ok(HashMap::new());
    };
    let subject_keys: Vec<String> = issues
        .filter_map(|issue| declarative_intake_subject_key(issue).ok())
        .collect();
    Ok(store
        .list_nonterminal_instances_by_subject_keys("declarative", &subject_keys)
        .await?
        .into_iter()
        .map(|instance| (instance.subject.subject_key, instance.definition_id))
        .collect())
}

/// Whether `github_issue_pr` has taken this issue, in any state. Finished,
/// failed and cancelled workflows count too, as in the default path's coverage
/// gate: auto-recovery can resume one, and a cancel must stay a cancel.
pub(super) async fn has_issue_workflow(
    state: &AppState,
    project_root: &Path,
    project_id: &str,
    issue: &IncomingIssue,
) -> anyhow::Result<bool> {
    let Some(store) = state.core.workflow_runtime_store.as_deref() else {
        return Ok(false);
    };
    let Some(issue_number) = github_direct_issue_number(&issue.source, issue) else {
        return Ok(false);
    };
    // Direct dispatch records the project root as configured, which may be a
    // symlink to the canonical path.
    let configured = project_root.to_string_lossy();
    for project in [project_id, configured.as_ref()] {
        if store
            .get_instance_by_issue(
                GITHUB_ISSUE_PR_DEFINITION_ID,
                project,
                issue.repo.as_deref(),
                issue_number,
            )
            .await?
            .is_some()
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Create the declarative instance via the same submission function operators
/// use (B-011). Returns the synthetic task id on success.
async fn dispatch(
    store: &WorkflowRuntimeStore,
    project_root: &Path,
    definition_id: &str,
    subject_key: &str,
    source: &Arc<dyn IntakeSource>,
    issue: &IncomingIssue,
) -> anyhow::Result<TaskId> {
    let task_id = TaskId::new();
    let prompt = build_prompt_from_issue(issue);
    let record = crate::workflow_runtime_submission::record_declarative_submission(
        store,
        crate::workflow_runtime_submission::DeclarativeSubmissionRuntimeContext {
            project_root,
            definition_id,
            task_id: &task_id,
            prompt: &prompt,
            depends_on: &[],
            serialization_depends_on: &[],
            source: Some(source.name()),
            external_id: Some(&issue.external_id),
            subject_key: Some(subject_key),
            repo: issue.repo.as_deref(),
            author_trust_class: Some(issue.author_trust_class),
            classification_input_provenance: harness_workflow::runtime::DataProvenance::External,
        },
    )
    .await?;
    if !record.accepted {
        anyhow::bail!(
            "workflow runtime rejected declarative intake submission for '{}': {}",
            definition_id,
            record.rejection_reason.as_deref().unwrap_or("rejected")
        );
    }
    Ok(task_id)
}

pub(super) fn declarative_intake_subject_key(issue: &IncomingIssue) -> anyhow::Result<String> {
    let external_id = issue.external_id.trim();
    if external_id.is_empty() {
        anyhow::bail!("external_id is empty");
    }
    if issue.source == "github" {
        let repo = issue
            .repo
            .as_deref()
            .map(str::trim)
            .filter(|repo| !repo.is_empty())
            .ok_or_else(|| anyhow::anyhow!("GitHub issue is missing repository identity"))?;
        return Ok(format!("github:{repo}:issue:{external_id}"));
    }
    Ok(format!("{}:{external_id}", issue.source))
}

/// Record an intake routing outcome to the observe event store (B-009). Every
/// matched-but-not-routed outcome is audited so operators can see diverted,
/// suppressed, and capped issues.
#[allow(clippy::too_many_arguments)]
pub(super) async fn audit(
    state: &Arc<AppState>,
    issue: &IncomingIssue,
    source: &str,
    definition_id: &str,
    outcome: &str,
    detail: Option<&str>,
) {
    tracing::info!(
        source,
        external_id = issue.external_id,
        identifier = issue.identifier,
        definition_id,
        outcome,
        "intake: declarative routing outcome"
    );
    let mut event = Event::new(
        SessionId::new(),
        INTAKE_ROUTING_HOOK,
        source,
        Decision::Pass,
    );
    event.reason = Some(outcome.to_string());
    event.detail = Some(
        json!({
            "issue": issue.identifier,
            "external_id": issue.external_id,
            "source": source,
            "definition_id": definition_id,
            "outcome": outcome,
            "detail": detail,
        })
        .to_string(),
    );
    if let Err(error) = state.observability.events.log(&event).await {
        tracing::warn!(
            definition_id,
            outcome,
            "intake: failed to record intake_routing audit event: {error}"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness_core::config::isolation::IsolationTrustClass;

    fn issue(source: &str, external_id: &str, repo: Option<&str>) -> IncomingIssue {
        IncomingIssue {
            source: source.to_string(),
            external_id: external_id.to_string(),
            identifier: format!("#{external_id}"),
            title: "fixture".to_string(),
            description: None,
            repo: repo.map(ToOwned::to_owned),
            url: None,
            priority: None,
            labels: Vec::new(),
            created_at: None,
            author_trust_class: IsolationTrustClass::Trusted,
            project_root: None,
        }
    }

    #[test]
    fn github_subject_keys_are_namespaced_by_repository() {
        let first = declarative_intake_subject_key(&issue("github", "42", Some("org/one")))
            .expect("first repository identity should be valid");
        let second = declarative_intake_subject_key(&issue("github", "42", Some("org/two")))
            .expect("second repository identity should be valid");

        assert_eq!(first, "github:org/one:issue:42");
        assert_eq!(second, "github:org/two:issue:42");
        assert_ne!(first, second);
    }

    #[test]
    fn github_subject_key_requires_repository_identity() {
        let error = declarative_intake_subject_key(&issue("github", "42", None))
            .expect_err("a bare GitHub issue number is not globally unique");

        assert!(error.to_string().contains("missing repository identity"));
    }

    #[test]
    fn non_github_subject_keys_remain_source_agnostic() {
        assert_eq!(
            declarative_intake_subject_key(&issue("linear", "ENG-42", None))
                .expect("normalized non-GitHub identity should be valid"),
            "linear:ENG-42"
        );
    }
}
