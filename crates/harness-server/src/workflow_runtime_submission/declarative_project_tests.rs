use super::*;
use harness_core::config::workflow::{
    DeclaredProgressMode, DeclaredState, WorkflowActivityPolicy, WorkflowDefinitionPolicy,
};
use harness_workflow::runtime::WorkflowDefinitionRegistry;
use std::collections::BTreeMap;

const PROJECT_DEFINITION_ID: &str = "project_binding_test_declarative";

fn project_binding_policy() -> WorkflowDefinitionPolicy {
    WorkflowDefinitionPolicy {
        id: PROJECT_DEFINITION_ID.to_string(),
        initial: "working".to_string(),
        states: BTreeMap::from([
            (
                "working".to_string(),
                DeclaredState {
                    activity: Some("perform_work".to_string()),
                    on_success: Some("done".to_string()),
                    ..DeclaredState::default()
                },
            ),
            (
                "blocked".to_string(),
                DeclaredState {
                    progress: Some(DeclaredProgressMode::OperatorGate),
                    ..DeclaredState::default()
                },
            ),
        ]),
        terminal: BTreeMap::from([
            ("done".to_string(), "succeeded".to_string()),
            ("failed".to_string(), "failed".to_string()),
            ("cancelled".to_string(), "cancelled".to_string()),
        ]),
        evidence_required: BTreeMap::new(),
        recovery_targets: vec!["working".to_string()],
        intake: None,
    }
}

fn project_registry() -> WorkflowDefinitionRegistry {
    let definition = harness_workflow::runtime::build_declarative_definition(
        &project_binding_policy(),
        &BTreeMap::from([(
            "perform_work".to_string(),
            WorkflowActivityPolicy::default(),
        )]),
    )
    .unwrap();
    let mut registry = WorkflowDefinitionRegistry::with_builtins();
    registry.register_declarative_current(definition).unwrap();
    registry
}

fn write_workflow(project_root: &std::path::Path, extra_route: &str) -> anyhow::Result<()> {
    std::fs::write(
        project_root.join("WORKFLOW.md"),
        format!(
            r#"---
definition:
  id: {PROJECT_DEFINITION_ID}
  initial: working
  states:
    working:
      activity: perform_work
      on_success: done
{extra_route}
    blocked:
      progress: operator_gate
  terminal:
    done: succeeded
    failed: failed
    cancelled: cancelled
  recovery_targets: [working]
runtime_retry_policy:
  max_failed_activity_retries: 2
  retry_delay_secs: 5
activities:
  perform_work:
    prompt: Perform the work.
---
Project workflow.
"#,
        ),
    )?;
    Ok(())
}

#[test]
fn declarative_submission_instance_persists_runtime_retry_policy() -> anyhow::Result<()> {
    let registry = project_registry();
    let project = tempfile::tempdir()?;
    write_workflow(project.path(), "")?;
    let definition = resolve_declarative_definition_for_project(
        &registry,
        project.path(),
        PROJECT_DEFINITION_ID,
    )?;
    let task_id = TaskId::from_str("project-retry-policy");
    let ctx = DeclarativeSubmissionRuntimeContext {
        project_root: project.path(),
        definition_id: PROJECT_DEFINITION_ID,
        task_id: &task_id,
        prompt: "perform the declared work",
        depends_on: &[],
        serialization_depends_on: &[],
        source: Some("test"),
        external_id: None,
        subject_key: None,
        repo: None,
        author_trust_class: None,
        classification_input_provenance: harness_workflow::runtime::DataProvenance::Server,
    };

    let instance = super::declarative::submission_instance(
        &ctx,
        &project.path().to_string_lossy(),
        "project-retry-workflow",
        "project-retry-prompt",
        &definition,
    );

    assert_eq!(
        instance.data["runtime_retry_policy"]["max_failed_activity_retries"],
        2
    );
    assert_eq!(instance.data["runtime_retry_policy"]["retry_delay_secs"], 5);
    Ok(())
}

fn current_hash(registry: &WorkflowDefinitionRegistry) -> String {
    registry
        .current_declarative_definition(PROJECT_DEFINITION_ID)
        .expect("project definition should be current")
        .definition_hash()
        .to_string()
}

#[test]
fn edited_declaration_becomes_current_for_the_next_submission() -> anyhow::Result<()> {
    let registry = project_registry().into_shared();
    let project = tempfile::tempdir()?;
    write_workflow(project.path(), "")?;
    let before = resolve_declarative_definition_for_project(
        &registry,
        project.path(),
        PROJECT_DEFINITION_ID,
    )?;

    write_workflow(project.path(), "      on_failure: failed")?;
    let after = resolve_declarative_definition_for_project(
        &registry,
        project.path(),
        PROJECT_DEFINITION_ID,
    )?;

    assert_ne!(before.definition_hash(), after.definition_hash());
    assert_eq!(current_hash(&registry), after.definition_hash());
    assert_eq!(
        after.policy().states["working"].on_failure.as_deref(),
        Some("failed")
    );
    assert!(registry
        .declarative_definition(PROJECT_DEFINITION_ID, before.definition_version())
        .is_some());
    Ok(())
}

#[test]
fn declaration_added_after_startup_is_registered_on_first_submission() -> anyhow::Result<()> {
    let registry = WorkflowDefinitionRegistry::with_builtins().into_shared();
    let project = tempfile::tempdir()?;
    write_workflow(project.path(), "")?;

    let resolved = resolve_declarative_definition_for_project(
        &registry,
        project.path(),
        PROJECT_DEFINITION_ID,
    )?;

    assert_eq!(current_hash(&registry), resolved.definition_hash());
    Ok(())
}

#[test]
fn invalid_declaration_is_rejected_and_leaves_the_registry_unchanged() -> anyhow::Result<()> {
    let registry = project_registry().into_shared();
    let before = current_hash(&registry);
    let project = tempfile::tempdir()?;
    let reject = |expected: &str| {
        let error = resolve_declarative_definition_for_project(
            &registry,
            project.path(),
            PROJECT_DEFINITION_ID,
        )
        .expect_err("an invalid declaration must be rejected")
        .to_string();
        assert!(error.contains(expected), "unexpected error: {error}");
        assert_eq!(current_hash(&registry), before);
    };

    reject("does not declare workflow definition");
    write_workflow(project.path(), "      on_failure: nowhere")?;
    reject("nowhere");
    std::fs::write(
        project.path().join("WORKFLOW.md"),
        "---\ndefinition: [\n---\n",
    )?;
    reject("failed to parse workflow front matter");

    write_workflow(project.path(), "      on_failure: failed")?;
    let fixed = resolve_declarative_definition_for_project(
        &registry,
        project.path(),
        PROJECT_DEFINITION_ID,
    )?;
    assert_eq!(current_hash(&registry), fixed.definition_hash());
    Ok(())
}

#[test]
fn edit_that_conflicts_with_another_project_is_rejected() -> anyhow::Result<()> {
    let first = tempfile::tempdir()?;
    let second = tempfile::tempdir()?;
    write_workflow(first.path(), "")?;
    write_workflow(second.path(), "")?;
    let registry = project_registry().into_shared();
    // An unchanged declaration is remembered too, not only an edited one.
    for project in [&first, &second] {
        resolve_declarative_definition_for_project(
            &registry,
            project.path(),
            PROJECT_DEFINITION_ID,
        )?;
    }
    let before = current_hash(&registry);

    write_workflow(first.path(), "      on_failure: failed")?;
    let error =
        resolve_declarative_definition_for_project(&registry, first.path(), PROJECT_DEFINITION_ID)
            .expect_err("startup would refuse these two declarations");
    assert!(error.to_string().contains("conflicting definitions"));
    assert_eq!(current_hash(&registry), before);

    write_workflow(second.path(), "      on_failure: failed")?;
    for project in [&first, &second] {
        resolve_declarative_definition_for_project(
            &registry,
            project.path(),
            PROJECT_DEFINITION_ID,
        )?;
    }
    assert_ne!(current_hash(&registry), before);
    Ok(())
}
