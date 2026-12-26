use super::*;
use crate::runtime::declarative::build_declarative_definition;
use crate::runtime::model::{WorkflowInstance, WorkflowSubject};
use harness_core::config::workflow::{
    DeclaredProgressMode, DeclaredState, WorkflowActivityPolicy, WorkflowDefinitionPolicy,
};
use serde_json::json;
use std::collections::BTreeMap;

fn definition() -> DeclarativeWorkflowDefinition {
    let policy = WorkflowDefinitionPolicy {
        id: "pin_test".to_string(),
        initial: "running".to_string(),
        states: BTreeMap::from([
            (
                "blocked".to_string(),
                DeclaredState {
                    progress: Some(DeclaredProgressMode::OperatorGate),
                    ..DeclaredState::default()
                },
            ),
            (
                "running".to_string(),
                DeclaredState {
                    activity: Some("run".to_string()),
                    on_success: Some("done".to_string()),
                    on_failure: Some("failed".to_string()),
                    on_signal: BTreeMap::from([("cancel".to_string(), "cancelled".to_string())]),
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
        recovery_targets: vec!["running".to_string()],
        intake: None,
    };
    build_declarative_definition(
        &policy,
        &BTreeMap::from([("run".to_string(), WorkflowActivityPolicy::default())]),
    )
    .expect("fixture definition should compile")
}

fn instance(definition: &DeclarativeWorkflowDefinition) -> WorkflowInstance {
    WorkflowInstance::new(
        "pin_test",
        definition.definition_version(),
        "running",
        WorkflowSubject::new("test", "one"),
    )
}

#[test]
fn strict_resolution_distinguishes_all_pin_errors() {
    let definition = definition();
    let mut registry = WorkflowDefinitionRegistry::new_for_tests();
    registry
        .register_declarative_current(definition.clone())
        .expect("fixture should register");

    assert!(matches!(
        registry.resolve_declarative_definition(&instance(&definition)),
        DeclarativeDefinitionResolution::PinError(DeclarativeDefinitionPinError::MissingHash)
    ));
    let invalid =
        instance(&definition).with_server_data(json!({ "definition_hash": "SHA256:bad" }));
    assert!(matches!(
        registry.resolve_declarative_definition(&invalid),
        DeclarativeDefinitionResolution::PinError(DeclarativeDefinitionPinError::InvalidHash)
    ));
    let mut other_hash = definition.definition_hash().to_string();
    other_hash.replace_range(other_hash.len() - 1.., "0");
    if other_hash == definition.definition_hash() {
        other_hash.replace_range(other_hash.len() - 1.., "1");
    }
    let mismatch = instance(&definition).with_server_data(json!({ "definition_hash": other_hash }));
    assert!(matches!(
        registry.resolve_declarative_definition(&mismatch),
        DeclarativeDefinitionResolution::PinError(DeclarativeDefinitionPinError::HashMismatch)
    ));
    let missing_version = WorkflowInstance::new(
        "pin_test",
        definition.definition_version() ^ 1,
        "running",
        WorkflowSubject::new("test", "missing"),
    )
    .with_server_data(json!({ "definition_hash": definition.definition_hash() }));
    assert!(matches!(
        registry.resolve_declarative_definition(&missing_version),
        DeclarativeDefinitionResolution::PinError(DeclarativeDefinitionPinError::MissingVersion)
    ));
}

#[test]
fn strict_resolution_and_validator_use_exact_pinned_definition() {
    let definition = definition();
    let mut registry = WorkflowDefinitionRegistry::new_for_tests();
    registry
        .register_declarative_current(definition.clone())
        .expect("fixture should register");
    let pinned = instance(&definition)
        .with_server_data(json!({ "definition_hash": definition.definition_hash() }));
    assert!(matches!(
        registry.resolve_declarative_definition(&pinned),
        DeclarativeDefinitionResolution::Resolved(resolved)
            if resolved.definition_hash() == definition.definition_hash()
    ));
    assert!(registry
        .decision_validator_for_instance(&pinned)
        .expect("pin should resolve")
        .is_some());
}

#[test]
fn historical_only_declarative_definition_is_enumerated() {
    let definition = definition();
    let mut registry = WorkflowDefinitionRegistry::new_for_tests();
    registry
        .register_declarative_historical(definition)
        .expect("historical fixture should register");

    assert_eq!(registry.known_definition_ids(), vec!["pin_test"]);
}

#[test]
fn builtins_resolve_without_requiring_declarative_pin_markers() {
    let registry = WorkflowDefinitionRegistry::with_builtins();
    let builtin = WorkflowInstance::new(
        GITHUB_ISSUE_PR_DEFINITION_ID,
        1,
        "discovered",
        WorkflowSubject::new("issue", "one"),
    )
    .with_server_data(json!({
        "definition_hash": "sha256:0000000000000000000000000000000000000000000000000000000000000000"
    }));
    let resolved = registry.resolve_declarative_definition(&builtin);
    assert!(matches!(
        resolved,
        DeclarativeDefinitionResolution::Resolved(_)
    ));
}

fn edited_definition() -> DeclarativeWorkflowDefinition {
    let mut policy = definition().policy().clone();
    policy
        .states
        .get_mut("running")
        .expect("fixture declares running")
        .on_failure = Some("blocked".to_string());
    build_declarative_definition(
        &policy,
        &BTreeMap::from([("run".to_string(), WorkflowActivityPolicy::default())]),
    )
    .expect("edited fixture should compile")
}

#[test]
fn adopting_an_edit_on_a_frozen_registry_keeps_pinned_instances_resolvable() {
    let original = definition();
    let edited = edited_definition();
    let mut registry = WorkflowDefinitionRegistry::new_for_tests();
    registry
        .register_declarative_current(original.clone())
        .expect("fixture should register");
    let registry = registry.into_shared();
    let pinned = instance(&original)
        .with_server_data(json!({ "definition_hash": original.definition_hash() }));

    registry
        .adopt_declarative_current(edited.clone(), Path::new("/project"), &[])
        .expect("a frozen registry should adopt an edited declaration");

    assert_eq!(
        registry
            .current_declarative_definition("pin_test")
            .expect("edited definition should be current")
            .definition_hash(),
        edited.definition_hash()
    );
    assert!(matches!(
        registry.resolve_declarative_definition(&pinned),
        DeclarativeDefinitionResolution::Resolved(resolved)
            if resolved.definition_hash() == original.definition_hash()
    ));
    assert_eq!(registry.known_definition_ids(), vec!["pin_test"]);
    assert_eq!(
        registry.declaring_projects("pin_test"),
        vec![PathBuf::from("/project")]
    );

    // Reverting the file goes back to the version already known.
    registry
        .adopt_declarative_current(
            original.clone(),
            Path::new("/project"),
            &registry.declaring_projects("pin_test"),
        )
        .expect("a reverted declaration should become current again");
    assert_eq!(
        registry
            .current_declarative_definition("pin_test")
            .expect("reverted definition should be current")
            .definition_hash(),
        original.definition_hash()
    );
}

#[test]
fn concurrent_adoptions_of_one_edit_register_it_once() {
    let mut registry = WorkflowDefinitionRegistry::new_for_tests();
    registry
        .register_declarative_current(definition())
        .expect("fixture should register");
    let registry = registry.into_shared();
    let edited = edited_definition();

    std::thread::scope(|scope| {
        for root in ["/first", "/second"].into_iter().cycle().take(8) {
            let registry = &registry;
            let edited = &edited;
            scope.spawn(move || {
                registry
                    .adopt_declarative_current(edited.clone(), Path::new(root), &[])
                    .expect("the same edit should be adoptable from every submission");
            });
        }
    });

    assert_eq!(registry.known_definition_ids(), vec!["pin_test"]);
    assert_eq!(
        registry.declaring_projects("pin_test"),
        [PathBuf::from("/first"), PathBuf::from("/second")]
    );
    assert_eq!(
        registry
            .current_declarative_definition("pin_test")
            .expect("edited definition should be current")
            .definition_hash(),
        edited.definition_hash()
    );
}

#[test]
fn conflicting_first_adoptions_cannot_both_publish() {
    let registry = WorkflowDefinitionRegistry::new_for_tests().into_shared();
    let checked = std::sync::Barrier::new(2);
    let submit = |root: &str, declaration: DeclarativeWorkflowDefinition| {
        let projects = registry.declaring_projects("pin_test");
        assert!(projects.is_empty());
        // Both projects completed conflict checks before either acquired the write lock.
        checked.wait();
        registry.adopt_declarative_current(declaration, Path::new(root), &projects)
    };
    let (first, second) = std::thread::scope(|scope| {
        let first = scope.spawn(|| submit("/first", definition()));
        let second = submit("/second", edited_definition());
        (first.join().unwrap(), second)
    });
    let (winner, project, error) = match (first, second) {
        (Ok(first), Err(error)) => (first, "/first", error),
        (Err(error), Ok(second)) => (second, "/second", error),
        (Ok(_), Ok(_)) => panic!("both projects registered conflicting definitions"),
        (Err(first), Err(second)) => panic!("neither project registered: {first}, {second}"),
    };
    assert!(error.to_string().contains("conflicting definitions"));
    assert_eq!(
        registry.declaring_projects("pin_test"),
        [PathBuf::from(project)]
    );
    assert_eq!(
        registry.current_declarative_definition("pin_test").unwrap(),
        winner
    );
}

#[test]
fn first_adoption_from_the_same_project_does_not_conflict_with_its_edit() {
    let registry = WorkflowDefinitionRegistry::new_for_tests().into_shared();
    let project = Path::new("/first");
    // The edit finished its conflict check before the first request published.
    let checked = registry.declaring_projects("pin_test");
    registry
        .adopt_declarative_current(definition(), project, &checked)
        .unwrap();
    let edited = edited_definition();
    registry
        .adopt_declarative_current(edited.clone(), project, &checked)
        .unwrap();
    assert_eq!(
        registry
            .current_declarative_definition("pin_test")
            .unwrap()
            .definition_hash(),
        edited.definition_hash()
    );
}
