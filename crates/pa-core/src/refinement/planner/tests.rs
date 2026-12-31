use super::super::empty_harness_state;
use super::*;

fn create_memory_edit(id: &str, title: &str, content: &str) -> RefinementEdit {
    RefinementEdit {
        action: Some(RefinementAction::Create),
        kind: Some(RefinementKind::Memory),
        id: Some(id.to_string()),
        title: Some(title.to_string()),
        content: Some(content.to_string()),
        ..Default::default()
    }
}

#[test]
fn json_extraction_diagnoses_truncation() {
    let parsed = parse_proposal(r#"{"summary":"ok","edits":[]}"#).unwrap();
    assert_eq!(parsed.summary, "ok");
    let fenced = parse_proposal("```json\n{\"summary\":\"fenced\"}\n```").unwrap();
    assert_eq!(fenced.summary, "fenced");
    let prose = parse_proposal("Here you go:\n{\"summary\":\"sliced\"}\nAll set.").unwrap();
    assert_eq!(prose.summary, "sliced");
    // Truncated JSON reports the output-budget cause.
    let error = parse_proposal(r#"{"summary":"cut","edits":[{"action":"cre"#).unwrap_err();
    assert_eq!(error, TRUNCATED_JSON_ERROR);
    // Non-JSON text reports missing JSON.
    assert_eq!(
        parse_proposal("no json here").unwrap_err(),
        "Refiner did not return a JSON object"
    );
}

#[test]
fn json_extraction_escapes_control_chars_inside_strings() {
    // A complete reply whose JSON string carries a raw LF byte (the model
    // emitted a literal newline instead of \n) was dropped instead of parsed.
    let reply = "{\"summary\":\"line one\nline two\",\"edits\":[]}";
    let parsed = parse_proposal(reply).unwrap();
    assert_eq!(parsed.summary, "line one\nline two");
    assert!(parsed.edits.is_empty());

    // The retry covers every string field, not only the summary.
    let with_edit = "{\"summary\":\"ok\",\"edits\":[{\"action\":\"create\",\"kind\":\"memory\",\"id\":\"m\",\"title\":\"T\",\"content\":\"first\nsecond\tthird\"}]}";
    let parsed = parse_proposal(with_edit).unwrap();
    assert_eq!(parsed.edits.len(), 1);
    assert_eq!(
        parsed.edits[0].content.as_deref(),
        Some("first\nsecond\tthird")
    );

    // A prose-wrapped reply gets the same retry through the brace slice.
    let prose = "Here you go:\n{\"summary\":\"wrapped\nline\",\"edits\":[]}\nAll set.";
    assert_eq!(parse_proposal(prose).unwrap().summary, "wrapped\nline");
}

#[test]
fn validation_rules() {
    let mut edit = create_memory_edit("m", "t", "c");
    edit.action = None;
    assert!(validate_edit(&edit, None).is_some());
    // base_system_prompt is not editable.
    let mut prompt_edit = RefinementEdit {
        action: Some(RefinementAction::Update),
        kind: Some(RefinementKind::Prompt),
        id: Some("base_system_prompt".to_string()),
        title: Some("t".into()),
        content: Some("c".into()),
        ..Default::default()
    };
    assert_eq!(
        validate_edit(&prompt_edit, None),
        Some("base system prompt is not editable".to_string())
    );
    // Skill edits require python reference + arguments + callable.
    let mut skill_edit = RefinementEdit {
        action: Some(RefinementAction::Create),
        kind: Some(RefinementKind::Skill),
        title: Some("Skill".into()),
        content: Some("Does things".into()),
        ..Default::default()
    };
    assert!(validate_edit(&skill_edit, None)
        .unwrap()
        .contains("skill requires arguments"));
    skill_edit.arguments = Some(serde_json::Map::default());
    assert!(validate_edit(&skill_edit, None)
        .unwrap()
        .contains("skill requires python reference"));
    skill_edit.reference = Some(
        serde_json::from_value(
            serde_json::json!({ "type": "python", "import": "pkg.mod", "callable": "run" }),
        )
        .unwrap(),
    );
    assert_eq!(validate_edit(&skill_edit, None), None);
    skill_edit.reference = Some(
        serde_json::from_value(
            serde_json::json!({ "type": "shell", "import": "pkg.mod", "callable": "run" }),
        )
        .unwrap(),
    );
    assert!(validate_edit(&skill_edit, None)
        .unwrap()
        .contains("reference.type must be python"));
    prompt_edit.id = Some("x".to_string());
}

#[test]
fn factory_edits_accept_exactly_one_spec_form() {
    // Structural check only (TS shape): the kernel validator enforces
    // the full machine semantics at write time.
    let machine = serde_json::json!({
        "states": [{ "id": "collect", "entry": true, "subagent": "worker" }],
        "transitions": []
    });
    let dag = serde_json::json!({ "nodes": [{ "id": "collect", "subagent": "worker" }] });
    let mut edit = RefinementEdit {
        action: Some(RefinementAction::Create),
        kind: Some(RefinementKind::Factory),
        id: Some("sweep".to_string()),
        title: Some("Factory".into()),
        content: Some("Sweep review across changed files.".into()),
        ..Default::default()
    };
    // A dag object passes.
    edit.arguments = Some(serde_json::from_value(serde_json::json!({ "dag": dag })).unwrap());
    assert_eq!(validate_edit(&edit, None), None);
    // A machine object passes.
    edit.arguments =
        Some(serde_json::from_value(serde_json::json!({ "machine": machine })).unwrap());
    assert_eq!(validate_edit(&edit, None), None);
    // Both forms at once are rejected with the kernel wording.
    edit.arguments = Some(
        serde_json::from_value(serde_json::json!({ "dag": dag, "machine": machine })).unwrap(),
    );
    assert_eq!(
        validate_edit(&edit, None),
        Some("pass either dag or machine form, not both".to_string())
    );
    // Neither form (or a non-object spec) is rejected.
    edit.arguments = Some(serde_json::Map::default());
    assert_eq!(
        validate_edit(&edit, None),
        Some("factory entry requires a dag or machine object in arguments".to_string())
    );
    edit.arguments =
        Some(serde_json::from_value(serde_json::json!({ "machine": "not an object" })).unwrap());
    assert_eq!(
        validate_edit(&edit, None),
        Some("factory entry requires a dag or machine object in arguments".to_string())
    );
    edit.arguments = None;
    assert!(validate_edit(&edit, None)
        .unwrap()
        .contains("requires a dag or machine object"));
    // Delete edits carry no spec requirement.
    edit.action = Some(RefinementAction::Delete);
    assert_eq!(validate_edit(&edit, None), None);
    // An update that omits `arguments` keeps the stored spec (apply
    // preserves `before.arguments`), exactly like update_factory.
    edit.action = Some(RefinementAction::Update);
    edit.arguments = None;
    assert_eq!(validate_edit(&edit, None), None);
    // An update that does supply arguments gets the same shape checks.
    edit.arguments =
        Some(serde_json::from_value(serde_json::json!({ "machine": machine })).unwrap());
    assert_eq!(validate_edit(&edit, None), None);
    // JSON null is absent, exactly like the kernel's Python writers: a
    // valid dag with "machine": null is a dag-form edit, not both forms.
    edit.arguments =
        Some(serde_json::from_value(serde_json::json!({ "dag": dag, "machine": null })).unwrap());
    assert_eq!(validate_edit(&edit, None), None);
    edit.arguments = Some(
        serde_json::from_value(serde_json::json!({ "dag": dag, "machine": machine })).unwrap(),
    );
    assert_eq!(
        validate_edit(&edit, None),
        Some("pass either dag or machine form, not both".to_string())
    );
}

#[test]
fn apply_create_update_delete() {
    let mut state = empty_harness_state();
    let proposal = RefinementProposal {
        summary: "add a memory".to_string(),
        rationale: "used twice".to_string(),
        expected_outcome: "faster".to_string(),
        edits: vec![create_memory_edit("m1", "Fact", "builds are green")],
    };
    let result = apply_refinement_proposal(
        &mut state,
        &proposal,
        ApplyOptions {
            id: "r1".to_string(),
            rollback_of: None,
            scope: Some(HarnessScope::Local),
            baseline_state: None,
            factory_enabled: false,
        },
    );
    assert_eq!(result.applied_edits.len(), 1);
    assert!(result.applied_edits[0].applied);
    let entry = &state.entries[&RefinementKind::Memory]["m1"];
    assert_eq!(entry.content, "builds are green");
    assert_eq!(entry.version, 1);
    assert_eq!(entry.scope, Some(HarnessScope::Local));
    let duplicate = apply_refinement_proposal(
        &mut state,
        &RefinementProposal {
            summary: "again".to_string(),
            rationale: String::new(),
            expected_outcome: String::new(),
            edits: vec![create_memory_edit("m1", "Fact", "again")],
        },
        ApplyOptions {
            id: "r2".to_string(),
            rollback_of: None,
            scope: None,
            baseline_state: None,
            factory_enabled: false,
        },
    );
    assert!(!duplicate.applied_edits[0].applied);
    assert_eq!(
        duplicate.applied_edits[0].error.as_deref(),
        Some("entry already exists")
    );
    let mut update_edit = create_memory_edit("m1", "Fact", "updated fact");
    update_edit.action = Some(RefinementAction::Update);
    apply_refinement_proposal(
        &mut state,
        &RefinementProposal {
            summary: "update".to_string(),
            rationale: String::new(),
            expected_outcome: String::new(),
            edits: vec![update_edit],
        },
        ApplyOptions {
            id: "r3".to_string(),
            rollback_of: None,
            scope: None,
            baseline_state: None,
            factory_enabled: false,
        },
    );
    assert_eq!(state.entries[&RefinementKind::Memory]["m1"].version, 2);
    let rollback = rollback_proposal(&result);
    let rolled = apply_refinement_proposal(
        &mut state,
        &rollback,
        ApplyOptions {
            id: "r4".to_string(),
            rollback_of: Some("r1".to_string()),
            scope: None,
            baseline_state: None,
            factory_enabled: false,
        },
    );
    assert!(rolled.applied_edits[0].applied);
    // r1 created m1 with no before snapshot, so the rollback deletes it.
    assert!(!state.entries[&RefinementKind::Memory].contains_key("m1"));
}

#[test]
fn factory_edits_refuse_while_the_opt_in_is_disabled() {
    // The opt-in gate on the apply path: while `factory.enabled` is
    // off, a refinement cannot author or re-author factory entries —
    // the same refusal, byte for byte, the kernel-side factory
    // writers raise (`rlm.factory.require_factory_enabled`).
    let machine = serde_json::json!({
        "states": [{ "id": "collect", "entry": true, "subagent": "worker" }],
        "transitions": []
    });
    let factory_edit = |action: RefinementAction, id: &str| RefinementEdit {
        action: Some(action),
        kind: Some(RefinementKind::Factory),
        id: Some(id.to_string()),
        title: Some("Factory".into()),
        content: Some("Sweep review across changed files.".into()),
        arguments: Some(serde_json::from_value(serde_json::json!({ "machine": machine })).unwrap()),
        ..Default::default()
    };
    let mut state = empty_harness_state();
    let proposal = |edits: Vec<RefinementEdit>| RefinementProposal {
        summary: "sweep".to_string(),
        rationale: String::new(),
        expected_outcome: String::new(),
        edits,
    };
    let disabled = apply_refinement_proposal(
        &mut state,
        &proposal(vec![factory_edit(RefinementAction::Create, "sweep")]),
        ApplyOptions {
            id: "r1".to_string(),
            rollback_of: None,
            scope: Some(HarnessScope::Local),
            baseline_state: None,
            factory_enabled: false,
        },
    );
    assert!(!disabled.applied_edits[0].applied);
    assert_eq!(
        disabled.applied_edits[0].error.as_deref(),
        Some(super::super::FACTORY_DISABLED_MESSAGE)
    );
    assert!(state.entries[&RefinementKind::Factory].is_empty());
    // An update of a stored entry refuses too: cleanup is not
    // authoring, but re-authoring while disabled is.
    state
        .entries
        .get_mut(&RefinementKind::Factory)
        .unwrap()
        .insert(
            "sweep".to_string(),
            HarnessEntry {
                id: "sweep".to_string(),
                kind: RefinementKind::Factory,
                title: "Factory".to_string(),
                content: "Sweep.".to_string(),
                path: "general".to_string(),
                scope: Some(HarnessScope::Local),
                reference: serde_json::Map::default(),
                arguments: serde_json::Map::default(),
                metadata: serde_json::Map::default(),
                source: "refine".to_string(),
                created_at: String::new(),
                updated_at: String::new(),
                version: 1,
            },
        );
    let refused_update = apply_refinement_proposal(
        &mut state,
        &proposal(vec![factory_edit(RefinementAction::Update, "sweep")]),
        ApplyOptions {
            id: "r2".to_string(),
            rollback_of: None,
            scope: None,
            baseline_state: None,
            factory_enabled: false,
        },
    );
    assert!(!refused_update.applied_edits[0].applied);
    assert_eq!(
        refused_update.applied_edits[0].error.as_deref(),
        Some(super::super::FACTORY_DISABLED_MESSAGE)
    );
    // A delete is not authoring: cleanup stays available while
    // disabled (the gate's documented split).
    let cleanup = apply_refinement_proposal(
        &mut state,
        &proposal(vec![{
            let mut edit = factory_edit(RefinementAction::Delete, "sweep");
            edit.arguments = None;
            edit
        }]),
        ApplyOptions {
            id: "r3".to_string(),
            rollback_of: None,
            scope: None,
            baseline_state: None,
            factory_enabled: false,
        },
    );
    assert!(cleanup.applied_edits[0].applied);
    assert!(state.entries[&RefinementKind::Factory].is_empty());
}

#[test]
fn factory_edits_apply_when_the_opt_in_is_enabled() {
    let machine = serde_json::json!({
        "states": [{ "id": "collect", "entry": true, "subagent": "worker" }],
        "transitions": []
    });
    let mut state = empty_harness_state();
    let result = apply_refinement_proposal(
        &mut state,
        &RefinementProposal {
            summary: "sweep".to_string(),
            rationale: String::new(),
            expected_outcome: String::new(),
            edits: vec![RefinementEdit {
                action: Some(RefinementAction::Create),
                kind: Some(RefinementKind::Factory),
                id: Some("sweep".to_string()),
                title: Some("Factory".into()),
                content: Some("Sweep review across changed files.".into()),
                arguments: Some(
                    serde_json::from_value(serde_json::json!({ "machine": machine })).unwrap(),
                ),
                ..Default::default()
            }],
        },
        ApplyOptions {
            id: "r1".to_string(),
            rollback_of: None,
            scope: Some(HarnessScope::Local),
            baseline_state: None,
            factory_enabled: true,
        },
    );
    assert!(result.applied_edits[0].applied);
    assert!(result.applied_edits[0].error.is_none());
    assert!(state.entries[&RefinementKind::Factory].contains_key("sweep"));
}
