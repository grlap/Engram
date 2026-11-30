//! Imported contracts exist before the first native event, including bindings.
use super::*;
use crate::{
    AgentVerbs, ClaimInput, DoneInput, EvaluateInput, UpdateInput, WorkCriterionVerdictInput,
};

struct Imported {
    store: SqliteStore,
    words: AgentVerbs,
    reviewer: AgentVerbs,
    work: WorkItem,
    source: Fixture,
}

fn imported(name: &str) -> Imported {
    let source = fixture(name);
    let mut tree = source
        .store
        .export_task_tree(&source.work.project_id)
        .unwrap();
    tree.tasks[0].acceptance_bindings = vec![crate::domain::AcceptanceBinding {
        criterion: 1,
        requirement: crate::domain::VerificationRequirement {
            check_kind: VerificationKind::Test,
            check_fingerprint: None,
        },
    }];
    let database = source.directory.path().join("imported.sqlite3");
    let mut store = SqliteStore::open(&database).unwrap();
    store
        .import_task_tree(
            &tree.project.project_id,
            &actor("importer"),
            &tree,
            false,
            at(5),
        )
        .unwrap();
    let work = store.get_work_item(source.work.work_id).unwrap();
    let words = |session: &str| {
        AgentVerbs::new(
            database.clone(),
            work.project_id.clone(),
            session.into(),
            SessionId(session.into()),
            None,
        )
    };
    Imported {
        words: words("runner"),
        reviewer: words("reviewer"),
        store,
        work,
        source,
    }
}

fn update(words: &AgentVerbs, reference: &str, action: serde_json::Value, second: i64) {
    words
        .update(
            UpdateInput {
                work_ref: Some(reference.into()),
                action: serde_json::from_value(action).unwrap(),
            },
            at(second),
        )
        .unwrap();
}

#[test]
#[allow(
    clippy::too_many_lines,
    reason = "one public-word walk covers imported baseline, evaluation, metadata and completion"
)]
fn acceptance_basis_imported_bindings_survive_unclaimed_metadata_and_evaluated_done() {
    let mut fixture = imported("imported-bound-basis");
    let reference = fixture.work.short_ref.clone();
    assert_eq!(
        fixture.words.show(&reference, at(6)).unwrap().value["acceptance_basis"],
        1
    );
    assert!(fixture.work.active_run_id.is_none());
    // First native event is revision two, not a claim at revision one.
    update(
        &fixture.words,
        &reference,
        serde_json::json!({"action":"revise", "labels":["queued"]}),
        7,
    );
    assert_eq!(
        fixture.words.show(&reference, at(8)).unwrap().value["acceptance_basis"],
        1
    );
    enable(
        &mut fixture.store,
        &[Mode::IndependentSession],
        MechanicalBasis::Asserted,
        false,
        "enable-imported",
        9,
    );
    fixture
        .words
        .claim(
            ClaimInput {
                work_ref: reference.clone(),
                ttl_seconds: Some(3600),
                recover: None,
            },
            at(10),
        )
        .unwrap();
    let work = fixture.store.get_work_item(fixture.work.work_id).unwrap();
    let held = fixture
        .store
        .work_claims_held_in_project(&work.project_id, &SessionId("runner".into()), at(11))
        .unwrap()[0]
        .0
        .clone();
    let (host, source_id) = admission::shared_host(
        &mut fixture.store,
        &work,
        &held,
        &fixture.source.directory.path().join("imported-source"),
        11,
    );
    let check = admission::shared_check(&mut fixture.store, &host, &source_id, "imported-test", 14);
    let evaluated = fixture
        .reviewer
        .evaluate(
            EvaluateInput {
                work_ref: Some(reference.clone()),
                mode: "independent_session".into(),
                acceptance_basis: 1,
                evidence_basis: cut(&fixture.store, &work),
                verdicts: vec![WorkCriterionVerdictInput {
                    criterion: 1,
                    verdict: "pass".into(),
                    basis: "observed".into(),
                    rationale: "the bound test passed".into(),
                    evidence: vec![check.to_string()],
                }],
                supersedes: None,
                attempt: None,
                source_id: Some(source_id.clone()),
                model: None,
                execution_identity: None,
                parent_session: None,
            },
            at(17),
        )
        .unwrap();
    let original = fixture
        .store
        .acceptance_evaluation_status(work.work_id)
        .unwrap()
        .unwrap();
    update(
        &fixture.words,
        &reference,
        serde_json::json!({"action":"revise", "labels":["ready-to-land"]}),
        18,
    );
    assert_eq!(
        fixture.words.show(&reference, at(19)).unwrap().value["acceptance_basis"],
        1
    );
    let current = fixture
        .store
        .acceptance_evaluation_status(work.work_id)
        .unwrap()
        .unwrap();
    assert_eq!(current.evaluation, original.evaluation);
    assert_eq!(current.record, original.record);
    assert_eq!(current.stale, None);
    let completed = fixture
        .words
        .done(
            DoneInput {
                work_ref: Some(reference),
                summary: Some("delivered imported task".into()),
                source_id: Some(source_id),
                landing: None,
                links: Vec::new(),
                link_basis: None,
                note: None,
            },
            at(20),
        )
        .unwrap();
    assert!(!completed.owed, "{}", completed.text());
    assert_eq!(
        completed.value["acceptance"]["evaluation"],
        evaluated.value["evaluation"]["evaluation"]
    );
}

#[test]
fn acceptance_basis_imported_first_binding_change_and_revert_advance_the_basis() {
    let fixture = imported("imported-first-binding-edit");
    let reference = &fixture.work.short_ref;
    update(
        &fixture.words,
        reference,
        serde_json::json!({"action":"revise", "bindings":[]}),
        6,
    );
    assert_eq!(
        fixture.words.show(reference, at(7)).unwrap().value["acceptance_basis"],
        2
    );
    update(
        &fixture.words,
        reference,
        serde_json::json!({"action":"revise", "bindings":["1=test"]}),
        8,
    );
    assert_eq!(
        fixture.words.show(reference, at(9)).unwrap().value["acceptance_basis"],
        3
    );
}

#[test]
fn acceptance_basis_judged_snapshot_mismatch_is_stale_instead_of_an_integrity_error() {
    let mut fixture = fixture("judged-snapshot-mismatch");
    enable(
        &mut fixture.store,
        &[Mode::SameSession],
        MechanicalBasis::Asserted,
        false,
        "enable",
        5,
    );
    let work = fixture.store.get_work_item(fixture.work.work_id).unwrap();
    let pass = request(
        &work,
        cut(&fixture.store, &work),
        "runner",
        Mode::SameSession,
        vec![verdict(
            1,
            AcceptanceVerdict::Pass,
            AcceptanceBasis::Judgment,
            std::slice::from_ref(&fixture.evidence),
        )],
        6,
    );
    record(&mut fixture.store, &pass).unwrap();
    let saved = fixture
        .store
        .acceptance_evaluation_status(work.work_id)
        .unwrap()
        .unwrap();
    let mut mismatched = saved.record.clone();
    mismatched.work_revision_hash = CanonicalObject::freeze(&"a different judged snapshot")
        .unwrap()
        .key()
        .clone();
    assert!(
        !super::super::contract::judgment_is_current(
            &fixture.store.connection,
            &work,
            fixture.claim.run_id,
            &saved.evaluation,
            &mismatched
        )
        .unwrap()
    );
    // No stored evaluation was rewritten to simulate an older serialization.
    assert_eq!(
        fixture
            .store
            .acceptance_evaluation_status(work.work_id)
            .unwrap()
            .unwrap()
            .record,
        saved.record
    );
}
