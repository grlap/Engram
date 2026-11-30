use super::*;

struct Fixture {
    holder: AgentVerbs,
    reviewer: AgentVerbs,
    database: std::path::PathBuf,
    item: Item,
    _directory: crate::test_support::TempHome,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let directory = crate::test_support::temp_home().expect("temp directory");
        let database = directory.path().join("work.sqlite3");
        let project = ProjectId(format!("acceptance-basis-{name}"));
        enable(
            &database,
            &[AcceptanceEvaluationMode::IndependentSession],
            0,
        );
        let words = |session: &str| {
            AgentVerbs::new(
                database.clone(),
                project.clone(),
                session.into(),
                SessionId(session.into()),
                None,
            )
        };
        let holder = words("holder");
        let reviewer = words("reviewer");
        let item = prepare(&holder, &database, &project, "Verified outcome", 1);
        Self {
            holder,
            reviewer,
            database,
            item,
            _directory: directory,
        }
    }

    fn submission(&self) -> EvaluateInput {
        EvaluateInput {
            mode: "independent_session".into(),
            acceptance_basis:
                self.holder.show(&self.item.work_ref, at(4)).unwrap().value["acceptance_basis"]
                    .as_i64()
                    .expect("printed acceptance basis"),
            ..evaluate_input(
                &self.item.work_ref,
                basis(&self.database, &self.item),
                vec![verdict(
                    1,
                    "pass",
                    "judgment",
                    &gate_hashes(&self.database, &self.item),
                )],
            )
        }
    }

    fn label(&self, remove: bool, second: i64) {
        self.holder
            .update(
                UpdateInput {
                    work_ref: Some(self.item.work_ref.clone()),
                    action: UpdateAction::Revise {
                        external: None,
                        clear_external: false,
                        title: None,
                        outcome: None,
                        acceptance: None,
                        bindings: None,
                        assignee: None,
                        priority: None,
                        defer: None,
                        kind: None,
                        labels: if remove {
                            Vec::new()
                        } else {
                            vec!["ready-to-land".into()]
                        },
                        unlabels: if remove {
                            vec!["ready-to-land".into()]
                        } else {
                            Vec::new()
                        },
                    },
                },
                at(second),
            )
            .expect("edit a label through update");
    }
}

#[test]
fn acceptance_basis_label_edits_preserve_the_original_evaluation_through_done() {
    let fixture = Fixture::new("label-edits");
    let submission = fixture.submission();
    let acceptance_basis = submission.acceptance_basis;
    let evaluated = fixture
        .reviewer
        .evaluate(submission, at(4))
        .expect("independent pass");
    let evaluation = evaluated.value["evaluation"]["evaluation"].clone();
    let original = SqliteStore::open(&fixture.database)
        .unwrap()
        .acceptance_evaluation_status(fixture.item.work_id)
        .unwrap()
        .expect("recorded evaluation");
    assert_eq!(original.stale, None);

    for (remove, second) in [(false, 5), (true, 6)] {
        fixture.label(remove, second);
        let shown = fixture
            .holder
            .show(&fixture.item.work_ref, at(second))
            .expect("show");
        assert_eq!(shown.value["acceptance_basis"], acceptance_basis);
        assert_eq!(
            shown.value["acceptance_evaluation"]["evaluation"],
            evaluation
        );
        let current = SqliteStore::open(&fixture.database)
            .unwrap()
            .acceptance_evaluation_status(fixture.item.work_id)
            .unwrap()
            .expect("the same evaluation");
        assert_eq!(current.evaluation, original.evaluation);
        assert_eq!(
            current.record, original.record,
            "metadata edits never rewrite a judgment"
        );
        assert_eq!(current.stale, None);
    }

    let completed = fixture
        .holder
        .done(done_input(&fixture.item.work_ref), at(7))
        .expect("done still consumes the original independent evaluation");
    assert!(!completed.owed);
    assert_eq!(completed.value["acceptance"]["evaluation"], evaluation);
}

#[test]
fn acceptance_basis_label_edit_during_evaluation_keeps_the_submission_current() {
    let fixture = Fixture::new("in-flight");
    let mut submission = fixture.submission();
    fixture.label(false, 5);
    let shown = fixture.holder.show(&fixture.item.work_ref, at(5)).unwrap();
    let printed_basis = shown
        .text()
        .lines()
        .find_map(|line| line.trim_start().strip_prefix("acceptance basis: "))
        .and_then(|basis| basis.split_whitespace().next())
        .and_then(|basis| basis.parse().ok())
        .expect("a basis from the public text receipt");
    assert_eq!(submission.acceptance_basis, printed_basis);
    submission.acceptance_basis = printed_basis;
    let evaluated = fixture
        .reviewer
        .evaluate(submission, at(6))
        .expect("a label edit does not invalidate the evaluator's read basis");
    let completed = fixture
        .holder
        .done(done_input(&fixture.item.work_ref), at(7))
        .expect("done consumes the admitted evaluation");
    assert!(!completed.owed);
    assert_eq!(
        completed.value["acceptance"]["evaluation"],
        evaluated.value["evaluation"]["evaluation"]
    );
}

#[test]
fn acceptance_basis_nonpositive_submission_reports_the_shape_error_after_metadata_edits() {
    let fixture = Fixture::new("nonpositive");
    fixture.label(false, 5);
    let submission = EvaluateInput {
        acceptance_basis: 0,
        ..fixture.submission()
    };
    let refused = fixture.reviewer.evaluate(submission, at(6)).unwrap_err();
    assert!(
        matches!(&refused.error, StoreError::AcceptanceEvaluationRefused { reason, .. }
        if reason.contains("basis 0") && reason.contains("positive") && reason.contains("show"))
    );
    assert!(
        SqliteStore::open(&fixture.database)
            .unwrap()
            .acceptance_evaluation_status(fixture.item.work_id)
            .unwrap()
            .is_none()
    );
    assert_eq!(
        fixture
            .holder
            .show(&fixture.item.work_ref, at(7))
            .unwrap()
            .value["acceptance_basis"],
        1
    );
}

fn contract_change_and_revert(name: &str, change: Value, revert: Value) {
    let fixture = Fixture::new(name);
    let original_submission = fixture.submission();
    let original_basis = original_submission.acceptance_basis;
    fixture
        .reviewer
        .evaluate(original_submission.clone(), at(4))
        .unwrap();
    fixture.label(false, 5);
    let mut previous_basis = original_basis;
    for (action, second) in [(change, 6), (revert, 7)] {
        fixture
            .holder
            .update(
                UpdateInput {
                    work_ref: Some(fixture.item.work_ref.clone()),
                    action: serde_json::from_value(action).expect("public update action"),
                },
                at(second),
            )
            .unwrap();
        let shown = fixture
            .holder
            .show(&fixture.item.work_ref, at(second))
            .unwrap();
        let current_basis = shown.value["acceptance_basis"].as_i64().unwrap();
        assert!(
            current_basis > previous_basis,
            "every actual contract change advances the basis"
        );
        previous_basis = current_basis;
        let current = SqliteStore::open(&fixture.database)
            .unwrap()
            .acceptance_evaluation_status(fixture.item.work_id)
            .unwrap()
            .unwrap();
        assert_eq!(
            current.stale,
            Some(crate::domain::AcceptanceStaleReason::Revision)
        );
        let stale_submission = EvaluateInput {
            attempt: Some(format!("stale-submission-{second}")),
            ..original_submission.clone()
        };
        let refusal = fixture
            .reviewer
            .evaluate(stale_submission, at(second))
            .unwrap_err();
        assert!(matches!(
            refusal.error,
            StoreError::AcceptanceBasisConflict { expected, current, .. }
                if expected == original_basis && current == current_basis
        ));
        let error = crate::verbs::store_error_value(&refusal.error);
        assert_eq!(error["error"]["code"], "acceptance_basis_conflict");
        let details = &error["error"]["details"];
        assert_eq!(details["expected_acceptance_basis"], original_basis);
        assert_eq!(details["current_acceptance_basis"], current_basis);
        assert!(details.get("current_revision").is_none());
        let recovery = fixture
            .holder
            .done(done_input(&fixture.item.work_ref), at(second))
            .expect("done returns the public recovery receipt");
        assert!(recovery.owed, "{}", recovery.text());
        assert_eq!(recovery.value["code"], "acceptance_evaluation_stale");
        assert!(recovery.text().contains("revision"), "{}", recovery.text());
    }
}

#[test]
fn acceptance_basis_criteria_changes_and_reverts_retire_old_evaluations() {
    contract_change_and_revert(
        "criteria",
        json!({"action":"revise", "acceptance":["A different verified outcome"]}),
        json!({"action":"revise", "acceptance":["the change is verified"]}),
    );
}

#[test]
fn acceptance_basis_outcome_changes_and_reverts_retire_old_evaluations() {
    contract_change_and_revert(
        "outcome",
        json!({"action":"revise", "outcome":"Different outcome"}),
        json!({"action":"revise", "outcome":"Verified outcome"}),
    );
}

#[test]
fn acceptance_basis_binding_changes_and_reverts_retire_old_evaluations() {
    contract_change_and_revert(
        "bindings",
        json!({"action":"revise", "bindings":["1=test"]}),
        json!({"action":"revise", "bindings":[]}),
    );
}

#[test]
fn acceptance_basis_mode_changes_and_reverts_retire_old_evaluations() {
    contract_change_and_revert(
        "mode",
        json!({"action":"evaluation_mode", "mode":"independent_session"}),
        json!({"action":"evaluation_mode", "mode":null}),
    );
}
