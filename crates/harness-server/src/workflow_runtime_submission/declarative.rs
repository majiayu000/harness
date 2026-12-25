use super::{
    insert_author_trust_class, merge_last_decision, prompt_memory::prompt_ref_for_submission,
    submission_field_provenance, TaskId, WorkflowSubmissionRuntimeRecord,
    EXECUTION_PATH_WORKFLOW_RUNTIME,
};
use harness_core::config::isolation::IsolationTrustClass;
use harness_workflow::runtime::{
    build_declarative_submission_decision, persisted_declarative_definition, DataProvenance,
    DeclarativeDefinitionResolution, DeclarativeWorkflowDefinition, ValidationContext,
    WorkflowCommandStatus, WorkflowInstance, WorkflowRuntimeStore, WorkflowSubject,
    WorkflowSubmissionDecisionTransition, WorkflowSubmissionPromptPayload,
    DECLARATIVE_SUBMISSION_DECISION,
};
use serde_json::json;
use std::path::Path;
use std::sync::Arc;

pub(crate) struct DeclarativeSubmissionRuntimeContext<'a> {
    pub project_root: &'a Path,
    pub definition_id: &'a str,
    pub task_id: &'a TaskId,
    pub prompt: &'a str,
    pub depends_on: &'a [TaskId],
    pub serialization_depends_on: &'a [TaskId],
    pub source: Option<&'a str>,
    pub external_id: Option<&'a str>,
    pub subject_key: Option<&'a str>,
    pub repo: Option<&'a str>,
    pub author_trust_class: Option<IsolationTrustClass>,
    pub classification_input_provenance: DataProvenance,
}

pub(crate) async fn record_declarative_submission(
    store: &WorkflowRuntimeStore,
    ctx: DeclarativeSubmissionRuntimeContext<'_>,
) -> anyhow::Result<WorkflowSubmissionRuntimeRecord> {
    if !ctx.depends_on.is_empty() || !ctx.serialization_depends_on.is_empty() {
        anyhow::bail!(
            "declarative workflow '{}' does not support dependencies",
            ctx.definition_id
        );
    }
    let definition = resolve_declarative_definition_for_project(
        store.definition_registry(),
        ctx.project_root,
        ctx.definition_id,
    )?;

    let project_id = ctx.project_root.to_string_lossy().into_owned();
    let workflow_id = declarative_workflow_id(
        &project_id,
        ctx.definition_id,
        submission_subject_key(&ctx),
        ctx.task_id,
    );
    persist_definition_metadata(store, ctx.project_root, &definition).await?;
    if let Some(instance) = store.get_instance(&workflow_id).await? {
        return existing_submission(store, instance, &definition).await;
    }

    persist_new_submission(store, &ctx, &project_id, workflow_id, &definition).await
}

/// Resolve the definition a new submission runs under, from the project's
/// WORKFLOW.md as it is on disk now.
///
/// An edited declaration becomes the current version here, so it applies to the
/// next submission without a restart. Instances already created keep the version
/// they are pinned to. A declaration that does not load, does not compile, or
/// conflicts with another project is an error: the submission is rejected and
/// the registry keeps what it had, rather than running new work on a definition
/// that is no longer the one on disk.
pub(crate) fn resolve_declarative_definition_for_project(
    registry: &harness_workflow::runtime::WorkflowDefinitionRegistry,
    project_root: &Path,
    definition_id: &str,
) -> anyhow::Result<Arc<DeclarativeWorkflowDefinition>> {
    let document = harness_core::config::workflow::load_workflow_document(project_root)?;
    let policy = document.config.definition.as_ref().ok_or_else(|| {
        anyhow::anyhow!(
            "project '{}' does not declare workflow definition '{}'",
            project_root.display(),
            definition_id
        )
    })?;
    if policy.id != definition_id {
        anyhow::bail!(
            "project '{}' declares workflow definition '{}', not '{}'",
            project_root.display(),
            policy.id,
            definition_id
        );
    }
    let project_definition = harness_workflow::runtime::build_declarative_definition(
        policy,
        &document.config.activities,
    )?;
    let current = registry.current_declarative_definition(definition_id);
    if let Some(current) = &current {
        // A project not seen before goes through adoption even if nothing
        // changed, so later edits elsewhere are checked against it.
        if current.definition_hash() == project_definition.definition_hash()
            && registry
                .declaring_projects(definition_id)
                .iter()
                .any(|root| root == project_root)
        {
            return Ok(Arc::clone(current));
        }
    }
    reject_conflicting_declarations(registry, project_root, &project_definition)?;
    let adopted = registry.adopt_declarative_current(project_definition, project_root)?;
    let previous_version = current.map(|definition| definition.definition_version());
    if previous_version != Some(adopted.definition_version()) {
        tracing::info!(
            definition_id,
            project = %project_root.display(),
            previous_version,
            version = adopted.definition_version(),
            "workflow definition updated from WORKFLOW.md"
        );
    }
    Ok(adopted)
}

/// Definition ids are shared by all projects, and startup refuses two projects
/// that declare one id differently. Apply the same rule to an edit, against the
/// other projects' files as they are now, so a running server never accepts a
/// declaration it could not start with.
fn reject_conflicting_declarations(
    registry: &harness_workflow::runtime::WorkflowDefinitionRegistry,
    project_root: &Path,
    definition: &DeclarativeWorkflowDefinition,
) -> anyhow::Result<()> {
    let definition_id = &definition.policy().id;
    for other_root in registry.declaring_projects(definition_id) {
        if other_root == project_root {
            continue;
        }
        let other = match load_project_definition(&other_root) {
            Ok(other) => other,
            Err(error) => {
                tracing::warn!(
                    definition_id,
                    project = %other_root.display(),
                    "skipping project in workflow definition conflict check: {error}"
                );
                continue;
            }
        };
        if other.is_some_and(|other| {
            other.policy().id == *definition_id
                && other.definition_hash() != definition.definition_hash()
        }) {
            anyhow::bail!(
                "workflow '{}' has conflicting definitions in projects '{}' and '{}'; make both declarations match, or give them different ids",
                definition_id,
                project_root.display(),
                other_root.display()
            );
        }
    }
    Ok(())
}

fn load_project_definition(
    project_root: &Path,
) -> anyhow::Result<Option<DeclarativeWorkflowDefinition>> {
    let document = harness_core::config::workflow::load_workflow_document(project_root)?;
    document
        .config
        .definition
        .as_ref()
        .map(|policy| {
            harness_workflow::runtime::build_declarative_definition(
                policy,
                &document.config.activities,
            )
        })
        .transpose()
}

pub(crate) fn declarative_workflow_id(
    project_id: &str,
    definition_id: &str,
    external_id: Option<&str>,
    task_id: &TaskId,
) -> String {
    format!(
        "{project_id}::declarative:{definition_id}:{}",
        subject_key(external_id, task_id)
    )
}

async fn persist_new_submission(
    store: &WorkflowRuntimeStore,
    ctx: &DeclarativeSubmissionRuntimeContext<'_>,
    project_id: &str,
    workflow_id: String,
    definition: &DeclarativeWorkflowDefinition,
) -> anyhow::Result<WorkflowSubmissionRuntimeRecord> {
    let prompt_ref = prompt_ref_for_submission(
        project_id,
        submission_subject_key(ctx),
        ctx.task_id,
        ctx.prompt,
    );
    let instance = submission_instance(ctx, project_id, &workflow_id, &prompt_ref, definition);
    let decision = build_declarative_submission_decision(definition, &instance)?;
    let validator = store
        .definition_registry()
        .decision_validator_for_instance(&instance)
        .map_err(|error| {
            anyhow::anyhow!(
                "declarative workflow '{}@{}' has an invalid definition pin: {error:?}",
                definition.policy().id,
                definition.definition_version()
            )
        })?
        .ok_or_else(|| {
            anyhow::anyhow!(
                "declarative workflow '{}@{}' has no registered decision validator",
                definition.policy().id,
                definition.definition_version()
            )
        })?;
    validator
        .validate(
            &instance,
            &decision,
            &ValidationContext::new("workflow-policy", chrono::Utc::now()),
        )
        .map_err(|error| anyhow::anyhow!(error.to_string()))?;

    let mut final_instance = instance.clone();
    final_instance.state = decision.next_state.clone();
    final_instance.version = final_instance.version.saturating_add(1);
    let data = merge_last_decision(std::mem::take(&mut final_instance.data), &decision.decision);
    classify_declarative_submission_data(
        &mut final_instance,
        data,
        ctx.classification_input_provenance,
    )?;
    let event_id = uuid::Uuid::new_v4().to_string();
    let Some(outcome) = store
        .commit_submission_decision_transition(WorkflowSubmissionDecisionTransition {
            workflow_id: &workflow_id,
            expected_state: &instance.state,
            expected_version: instance.version,
            create_if_missing: Some(&instance),
            event_id: None,
            new_event_id: Some(&event_id),
            event_type: "DeclarativeWorkflowSubmitted",
            source: "workflow_runtime_submission",
            payload: submission_event_payload(ctx),
            decision: &decision,
            existing_record: None,
            rejection_reason: None,
            final_instance: Some(&final_instance),
            command_status: WorkflowCommandStatus::Pending,
            prompt_payload: Some(WorkflowSubmissionPromptPayload {
                prompt_ref: &prompt_ref,
                prompt: ctx.prompt,
                previous_prompt_ref: None,
            }),
        })
        .await?
    else {
        let instance = store.get_instance(&workflow_id).await?.ok_or_else(|| {
            anyhow::anyhow!(
                "declarative workflow submission '{}' disappeared during decision commit",
                workflow_id
            )
        })?;
        return existing_submission(store, instance, definition).await;
    };
    if !outcome.record.accepted {
        anyhow::bail!(
            "declarative workflow submission '{}' was rejected during atomic commit: {}",
            workflow_id,
            outcome
                .record
                .rejection_reason
                .as_deref()
                .unwrap_or("decision rejected")
        );
    }
    super::prompt_memory::cache_prompt_submission_prompt(&prompt_ref, ctx.prompt);
    Ok(WorkflowSubmissionRuntimeRecord {
        workflow_id,
        accepted: true,
        decision_id: outcome.record.id,
        command_ids: outcome.command_ids,
        rejection_reason: None,
    })
}

pub(super) fn submission_instance(
    ctx: &DeclarativeSubmissionRuntimeContext<'_>,
    project_id: &str,
    workflow_id: &str,
    prompt_ref: &str,
    definition: &DeclarativeWorkflowDefinition,
) -> WorkflowInstance {
    let mut data = json!({
        "project_id": project_id,
        "definition_hash": definition.definition_hash(),
        "submission_id": ctx.task_id.as_str(),
        "task_id": ctx.task_id.as_str(),
        "task_ids": [ctx.task_id.as_str()],
        "prompt_summary": "declarative workflow task",
        "prompt_chars": ctx.prompt.chars().count(),
        "prompt_ref": prompt_ref,
        "source": ctx.source,
        "external_id": ctx.external_id,
        "repo": ctx.repo,
        "depends_on": [],
        "last_decision": DECLARATIVE_SUBMISSION_DECISION,
        "execution_path": EXECUTION_PATH_WORKFLOW_RUNTIME,
    });
    if !definition.activity_contracts().is_empty() {
        data["classification_input"] = json!(ctx.prompt);
    }
    insert_author_trust_class(&mut data, ctx.author_trust_class);
    let data = crate::workflow_runtime_policy::merge_runtime_retry_policy(ctx.project_root, data);
    WorkflowInstance::new(
        definition.policy().id.as_str(),
        definition.definition_version(),
        definition.policy().initial.as_str(),
        WorkflowSubject::new(
            "declarative",
            subject_key(submission_subject_key(ctx), ctx.task_id),
        ),
    )
    .with_id(workflow_id)
    .with_data_field_provenance(data, |field| {
        declarative_submission_field_provenance(field, ctx.classification_input_provenance)
    })
}

pub(super) fn classify_declarative_submission_data(
    instance: &mut WorkflowInstance,
    data: serde_json::Value,
    classification_input_provenance: DataProvenance,
) -> anyhow::Result<()> {
    instance.replace_data_with_field_provenance(data, |field| {
        declarative_submission_field_provenance(field, classification_input_provenance)
    })
}

fn declarative_submission_field_provenance(
    field: &str,
    classification_input_provenance: DataProvenance,
) -> DataProvenance {
    match field {
        "classification_input" => classification_input_provenance,
        _ => submission_field_provenance(field),
    }
}

async fn persist_definition_metadata(
    store: &WorkflowRuntimeStore,
    project_root: &Path,
    definition: &DeclarativeWorkflowDefinition,
) -> anyhow::Result<()> {
    let document = harness_core::config::workflow::load_workflow_document(project_root)?;
    let persisted = persisted_declarative_definition(definition, document.source_path.as_deref());
    store.persist_definition_version(&persisted).await
}

async fn existing_submission(
    store: &WorkflowRuntimeStore,
    instance: WorkflowInstance,
    definition: &DeclarativeWorkflowDefinition,
) -> anyhow::Result<WorkflowSubmissionRuntimeRecord> {
    // The declaration may have changed since this instance was created. A
    // repeated submission still returns it, as long as its own pin resolves.
    if instance.definition_id != definition.policy().id
        || !matches!(
            store
                .definition_registry()
                .resolve_declarative_definition(&instance),
            DeclarativeDefinitionResolution::Resolved(_)
        )
    {
        anyhow::bail!(
            "existing declarative workflow submission '{}' does not match a registered pinned definition",
            instance.id
        );
    }
    let record = store
        .decisions_for(&instance.id)
        .await?
        .into_iter()
        .find(|record| {
            record.accepted && record.decision.decision == DECLARATIVE_SUBMISSION_DECISION
        })
        .ok_or_else(|| {
            anyhow::anyhow!(
                "existing declarative workflow submission '{}' has no accepted submission decision",
                instance.id
            )
        })?;
    let command_ids = store
        .commands_for(&instance.id)
        .await?
        .into_iter()
        .filter(|command| command.decision_id.as_deref() == Some(record.id.as_str()))
        .map(|command| command.id)
        .collect();
    Ok(WorkflowSubmissionRuntimeRecord {
        workflow_id: instance.id,
        accepted: true,
        decision_id: record.id,
        command_ids,
        rejection_reason: None,
    })
}

fn subject_key(external_id: Option<&str>, task_id: &TaskId) -> String {
    external_id
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| task_id.as_str())
        .to_string()
}

fn submission_subject_key<'a>(ctx: &'a DeclarativeSubmissionRuntimeContext<'a>) -> Option<&'a str> {
    ctx.subject_key.or(ctx.external_id)
}

fn submission_event_payload(ctx: &DeclarativeSubmissionRuntimeContext<'_>) -> serde_json::Value {
    json!({
        "task_id": ctx.task_id.as_str(),
        "definition_id": ctx.definition_id,
        "prompt_chars": ctx.prompt.chars().count(),
        "source": ctx.source,
        "external_id": ctx.external_id,
        "subject_key": ctx.subject_key,
        "repo": ctx.repo,
        "author_trust_class": ctx.author_trust_class,
        "execution_path": EXECUTION_PATH_WORKFLOW_RUNTIME,
    })
}

/// Submissions around a WORKFLOW.md edit on a running store: new work follows
/// the edited steps, existing work keeps the steps it started with.
#[cfg(test)]
mod live_edit_tests {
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
                .with_definition_registry(
                    WorkflowDefinitionRegistry::with_builtins().into_shared(),
                ),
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
}
