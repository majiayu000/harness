//! Submissions around a WORKFLOW.md edit on a running store: new work follows
//! the edited steps, existing work keeps the steps it started with.

use super::*;
use chrono::{Duration, Utc};
use harness_core::db::resolve_database_url;
use harness_workflow::runtime::{
    store::RuntimeJobEnqueueOutcome, ActivityResult, DataProvenance, RuntimeKind,
    WorkflowDefinitionRegistry,
};
use std::path::Path;

const DEFINITION_ID: &str = "live_edit_flow";

const ONE_STEP: &str = "  initial: drafting
  states:
    drafting: { activity: draft, on_success: done }
    blocked: { progress: operator_gate }";
const TWO_STEPS: &str = "  initial: drafting
  states:
    drafting: { activity: draft, on_success: reviewing }
    reviewing: { activity: review, on_success: done }
    blocked: { progress: operator_gate }";

fn flow(states: &str) -> String {
    format!(
        "---
definition:
  id: {DEFINITION_ID}
{states}
  terminal: {{ done: succeeded, failed: failed, cancelled: cancelled }}
activities:
  draft: {{ prompt: Draft it. }}
  review: {{ prompt: Review it. }}
---
Live edit fixture.
"
    )
}

async fn open_store(dir: &Path) -> anyhow::Result<WorkflowRuntimeStore> {
    let database_url = resolve_database_url(None)?;
    Ok(
        WorkflowRuntimeStore::open_with_database_url(dir, Some(&database_url))
            .await?
            .with_definition_registry(WorkflowDefinitionRegistry::with_builtins().into_shared()),
    )
}

async fn submit(
    store: &WorkflowRuntimeStore,
    project_root: &Path,
    external_id: &str,
) -> anyhow::Result<WorkflowSubmissionRuntimeRecord> {
    record_declarative_submission(
        store,
        DeclarativeSubmissionRuntimeContext {
            project_root,
            definition_id: DEFINITION_ID,
            task_id: &TaskId::new(),
            prompt: "do the work",
            depends_on: &[],
            serialization_depends_on: &[],
            source: Some("test"),
            external_id: Some(external_id),
            subject_key: None,
            repo: None,
            author_trust_class: None,
            classification_input_provenance: DataProvenance::Server,
        },
    )
    .await
}

/// Complete the pending activity of `workflow_id` and return the next state.
async fn complete_pending_activity(
    store: &WorkflowRuntimeStore,
    workflow_id: &str,
    activity: &str,
) -> anyhow::Result<String> {
    let commands = store.commands_for(workflow_id).await?;
    let command = commands
        .iter()
        .find(|command| {
            command.status == harness_workflow::runtime::WorkflowCommandStatus::Pending
                && command.command.activity_name() == Some(activity)
        })
        .ok_or_else(|| anyhow::anyhow!("no pending `{activity}` activity for {workflow_id}"))?;
    let outcome = store
        .enqueue_runtime_job_for_pending_command(
            &command.id,
            RuntimeKind::CodexJsonrpc,
            "live-edit",
            json!({ "activity": activity }),
            None,
        )
        .await?;
    anyhow::ensure!(
        matches!(outcome, RuntimeJobEnqueueOutcome::Enqueued(_)),
        "activity was not dispatchable: {outcome:?}"
    );
    let job = store
        .claim_next_runtime_job("live-edit", Utc::now() + Duration::minutes(5))
        .await?
        .ok_or_else(|| anyhow::anyhow!("no claimable job"))?;
    let lease = job
        .lease
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("claimed job has no lease"))?;
    store
        .commit_runtime_activity_completion_if_owned(
            &job.id,
            "live-edit",
            lease.expires_at,
            &ActivityResult::succeeded(activity, "finished"),
        )
        .await?
        .and_then(|completion| completion.decision)
        .map(|record| record.decision.next_state)
        .ok_or_else(|| anyhow::anyhow!("completion produced no decision"))
}

#[tokio::test]
async fn edit_applies_to_new_submissions_and_not_to_running_ones() -> anyhow::Result<()> {
    if !crate::test_helpers::db_tests_enabled().await {
        return Ok(());
    }
    let dir = tempfile::tempdir()?;
    let store = open_store(dir.path()).await?;
    let project = tempfile::tempdir()?;
    let workflow_md = project.path().join("WORKFLOW.md");

    std::fs::write(&workflow_md, flow(ONE_STEP))?;
    let before = submit(&store, project.path(), "before-edit").await?;
    std::fs::write(&workflow_md, flow(TWO_STEPS))?;

    // The same subject submitted again returns the workflow it already has.
    let repeated = submit(&store, project.path(), "before-edit").await?;
    assert_eq!(repeated.workflow_id, before.workflow_id);
    assert_eq!(repeated.decision_id, before.decision_id);

    // The running workflow finishes on the one step it started with.
    assert_eq!(
        complete_pending_activity(&store, &before.workflow_id, "draft").await?,
        "done"
    );

    // A new submission goes through the added step, with no new store.
    let after = submit(&store, project.path(), "after-edit").await?;
    assert_eq!(
        complete_pending_activity(&store, &after.workflow_id, "draft").await?,
        "reviewing"
    );
    assert_eq!(
        complete_pending_activity(&store, &after.workflow_id, "review").await?,
        "done"
    );

    // Both versions are stored, so a restart can resolve either.
    let stored = store.list_persisted_declarative_definitions().await?;
    assert_eq!(stored.len(), 2);
    Ok(())
}

#[tokio::test]
async fn projects_sharing_one_workflow_file_both_follow_an_edit() -> anyhow::Result<()> {
    if !crate::test_helpers::db_tests_enabled().await {
        return Ok(());
    }
    let dir = tempfile::tempdir()?;
    let store = open_store(dir.path()).await?;
    let root = tempfile::tempdir()?;
    for name in ["first", "second"] {
        std::fs::create_dir(root.path().join(name))?;
        std::fs::write(
            root.path().join(name).join("WORKFLOW.md"),
            "---\nworkflow: { file: ../flow.md }\n---\n",
        )?;
    }

    for (states, next_state) in [(ONE_STEP, "done"), (TWO_STEPS, "reviewing")] {
        std::fs::write(root.path().join("flow.md"), flow(states))?;
        for name in ["first", "second"] {
            let submitted = submit(&store, &root.path().join(name), next_state).await?;
            assert_eq!(
                complete_pending_activity(&store, &submitted.workflow_id, "draft").await?,
                next_state,
                "project {name}"
            );
        }
    }
    Ok(())
}
