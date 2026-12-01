//! A host records execution it observed without admission: the record is
//! history under the host's attribution, never a grant, a begin, a turn
//! result, a claim renewal or credit.

use super::super::test_support::*;
use super::super::*;
use super::UNADMITTED_OBSERVATION_KIND;
use crate::domain::{
    ExecutionObservationDecision, ExecutionObservationReceipt, ExecutionObserveInput,
    ExecutionSourceBasis, MeasuredBaseline, MeasuredSighting, NamedRootState,
    ObservationAccounting, ObservationAdmission, ObservationAuditReason, ObservationCausality,
    ObservationPolicyBasis, ObservationRootBasis, ObservedCheck, ObservedCheckCredit,
    ObservedInterval, ObservedOccurrence, ObservedSourceChange, ProjectPolicyEpoch,
    RecordedOccurrence, UnadmittedExecutionObservation, VerificationKind, VerificationResult,
    WorkClaim,
};
use crate::storage::test_support::{TestWorkHost, open_work_host};

mod accounting;
mod doctor;
mod git_tree;
mod matching;
mod readers;
mod refusals;
mod request_budget;
mod shared_source;
mod work_session;

#[test]
fn work_session_turn_wire_is_provider_neutral_and_keeps_observed_checks_uncredited() {
    // All six host harnesses use the same flattened occurrence protocol.
    // This checks consumer context/shape, not each provider's live capture.
    for provider in ["Claude", "Codex", "Cursor", "Gemini", "OpenCode", "Kimi"] {
        let mut f = fixture();
        let session = SessionId(format!("ordinary-{provider}"));
        let token = f.store.resume_work_connection(&session, at(3)).unwrap();
        let mut input = shared_source::change(
            &f,
            "ordinary-turn",
            shared_source::source('c'),
            shared_source::source('d'),
        );
        let ObservedOccurrence::InterTurnChange { source_change } = input.occurrence else {
            unreachable!()
        };
        input.occurrence = ObservedOccurrence::UnadmittedTurn {
            outcome: None,
            host_turn_ref: format!("runtime-turn-{}", uuid::Uuid::new_v4()),
            source_change: Some(source_change),
            observed_checks: vec![passed_check("native-check")],
        };
        let mut wire = serde_json::to_value(input).unwrap();
        wire["operation"] = serde_json::json!("execution_observe");
        assert!(wire.get("observation").is_none());
        assert!(wire.get("routing_token").is_none());
        let mut server = crate::HostControlServer::from_test_store(
            f.store,
            f.work.project_id,
            session.clone(),
            token,
        )
        .with_actor_context(Some(format!("agent={provider}")));
        let first = server
            .handle(serde_json::from_value(wire.clone()).unwrap())
            .unwrap();
        let receipt: ExecutionObservationReceipt = serde_json::from_value(first.clone()).unwrap();
        assert_eq!(receipt.observing_session, session);
        assert_eq!(receipt.observed_checks.len(), 1);
        assert_eq!(
            receipt.observed_checks[0].credit,
            ObservedCheckCredit::Uncredited
        );
        assert_eq!(
            server
                .handle(serde_json::from_value(wire).unwrap())
                .unwrap(),
            first
        );
    }
}

#[test]
fn work_session_records_observations_without_a_control_binding_or_turn() {
    let mut f = fixture();
    let session = SessionId("ordinary-observer".into());
    let token = f.store.resume_work_connection(&session, at(3)).unwrap();
    let input = shared_source::change(
        &f,
        "ordinary-change",
        shared_source::source('c'),
        shared_source::source('d'),
    );
    let mut observer = actor(&session.0);
    observer.run_id = Some(f.binding.run_id.0.to_string());
    let before = footprint(&f.store);
    let first = f
        .store
        .record_unadmitted_execution_observation(
            &f.work.project_id,
            &session,
            &token,
            crate::storage::HostSessionAuthority::Work,
            &observer,
            input.clone(),
            at(7),
        )
        .unwrap();
    let after = footprint(&f.store);
    assert_eq!(after[3], before[3], "observing never issues a grant");
    assert_eq!(
        f.store
            .record_unadmitted_execution_observation(
                &f.work.project_id,
                &session,
                &token,
                crate::storage::HostSessionAuthority::Work,
                &observer,
                input,
                at(8),
            )
            .unwrap(),
        first
    );
    assert_eq!(
        footprint(&f.store),
        after,
        "exact retry creates no duplicate facts"
    );
    assert_eq!(
        count(
            &f.store,
            "SELECT COUNT(*) FROM sqlite_schema WHERE type = 'table' AND name = 'control_sessions'"
        ),
        0
    );
}

pub(super) struct Fixture {
    pub(super) store: SqliteStore,
    pub(super) work: WorkItem,
    pub(super) claim: WorkClaim,
    pub(super) host: TestWorkHost,
    pub(super) binding: ControlWorkBinding,
}

/// A claimed item, and a host control session of another session that
/// observes it: the observer never holds the claim.
pub(super) fn fixture() -> Fixture {
    fixture_on(SqliteStore::open_in_memory().expect("store"))
}

pub(super) fn fixture_on(store: SqliteStore) -> Fixture {
    fixture_of(store, &root_request("project-a", "observed-work", 1))
}

/// [`fixture_on`] for the item `request` creates.
pub(super) fn fixture_of(mut store: SqliteStore, request: &CreateWorkRequest) -> Fixture {
    let work = store
        .create_work(request, &DevelopmentNoopRedactor)
        .expect("work");
    let claim = claim(&mut store, &work, "runner", "observed-claim", 2, 300);
    let host = open_work_host(&mut store, "observer", at(3));
    let run = load_work_run(&store.connection, claim.run_id).expect("run");
    let binding = ControlWorkBinding {
        root_execution_id: run.root_execution_id,
        work_id: work.work_id,
        run_id: run.run_id,
        work_revision: claim.accepted_work_revision,
        claim_id: claim.claim_id,
        claim_fence: claim.fence,
    };
    Fixture {
        store,
        work,
        claim,
        host,
        binding,
    }
}

pub(super) fn run_head(fixture: &Fixture) -> i64 {
    fixture
        .store
        .work_feed_head(&FeedId::RunExecution(fixture.claim.run_id))
        .expect("run feed head")
}

pub(super) fn content_change(from: &str, to: &str) -> ObservedSourceChange {
    ObservedSourceChange::ContentComparison {
        workspace_id: "workspace-A".into(),
        baseline: MeasuredBaseline {
            workspace_id: "workspace-A".into(),
            identity: crate::domain::VerificationSourceIdentity::Legacy {
                source_revision: from.into(),
                git_tree: None,
            },
            observed_at: at(4),
        },
        sighting: MeasuredSighting {
            source_basis: (ExecutionSourceBasis {
                git_tree: None,
                workspace_id: "workspace-A".into(),
                source_revision: to.into(),
                source_root_generation: None,
                source_root_state: None,
            })
            .into(),
            observed_at: at(5),
        },
    }
}

pub(super) fn passed_check(id: &str) -> ObservedCheck {
    ObservedCheck {
        host_check_id: id.into(),
        check_kind: VerificationKind::Test,
        observed_result: VerificationResult::Passed,
        started_at: Some(at(4)),
        finished_at: Some(at(5)),
        observed_at: at(5),
        source_basis: None,
        host_evidence_ref: Some("termal://check-log/1".into()),
    }
}

/// An inter-turn change between `from` and `to`, at the run's current head,
/// kept for audit with its cause unknown.
pub(super) fn inter_turn_change(fixture: &Fixture, key: &str) -> ExecutionObserveInput {
    ExecutionObserveInput {
        idempotency_key: key.into(),
        binding: fixture.binding.clone(),
        root_basis: ObservationRootBasis {
            capture_run_cut: run_head(fixture),
            latest_event: None,
            state: NamedRootState::NoRoot,
        },
        observed_interval: ObservedInterval {
            from: at(4),
            through: at(6),
        },
        occurrence: ObservedOccurrence::InterTurnChange {
            source_change: content_change("rev-a", "rev-b"),
        },
        causality: ObservationCausality::Unknown {},
        policy_basis: ObservationPolicyBasis::AuditOnly {},
    }
}

/// Seeds pre-cutoff observations for tests of retained legacy accounting,
/// readers and completion. Current ingress is tested with `observe_current`.
pub(super) fn observe(
    fixture: &mut Fixture,
    input: ExecutionObserveInput,
    second: i64,
) -> Result<ExecutionObservationReceipt, StoreError> {
    observe_with(fixture, input, second, true)
}

/// Current ingress, distinct from the pre-cutoff history used by older tests.
pub(super) fn observe_current(
    fixture: &mut Fixture,
    input: ExecutionObserveInput,
    second: i64,
) -> Result<ExecutionObservationReceipt, StoreError> {
    observe_with(fixture, input, second, false)
}

fn observe_with(
    fixture: &mut Fixture,
    input: ExecutionObserveInput,
    second: i64,
    historical: bool,
) -> Result<ExecutionObservationReceipt, StoreError> {
    let mut observer = actor("observer");
    // The host-control channel records an observation as the kind the agent
    // words record as, so the observing session reads it as its own.
    observer.actor_kind = crate::work_service::WORD_ACTOR_KIND.into();
    observer.run_id = Some(fixture.binding.run_id.0.to_string());
    let host = &fixture.host;
    let record = if historical {
        SqliteStore::seed_historical_execution_observation
    } else {
        SqliteStore::record_unadmitted_execution_observation
    };
    let recorded = record(
        &mut fixture.store,
        &fixture.work.project_id,
        &host.session_id,
        &host.connection_token,
        crate::storage::HostSessionAuthority::Work,
        &observer,
        input,
        at(second),
    );
    if let Ok(receipt) = &recorded {
        crate::host::id_contract::assert_host_ids(receipt);
    }
    recorded
}

pub(super) fn count(store: &SqliteStore, sql: &str) -> i64 {
    store
        .connection
        .query_row(sql, [], |row| row.get(0))
        .expect("count")
}

/// Every table an observation could touch, counted.
pub(super) fn footprint(store: &SqliteStore) -> [i64; 5] {
    [
        count(store, "SELECT COUNT(*) FROM objects"),
        count(store, "SELECT COUNT(*) FROM work_feed_entries"),
        count(store, "SELECT COUNT(*) FROM work_operation_results"),
        count(
            store,
            "SELECT COUNT(*) FROM sqlite_schema WHERE type = 'table' AND name IN ('control_sessions', 'control_turn_results', 'control_turn_grants', 'control_turn_grant_supersessions')",
        ),
        count(store, "SELECT COUNT(*) FROM work_run_obligations"),
    ]
}

pub(super) fn stored(store: &SqliteStore, id: &crate::ObjectId) -> UnadmittedExecutionObservation {
    let (kind, bytes): (String, Vec<u8>) = store
        .connection
        .query_row(
            "SELECT object_kind, canonical_json FROM objects WHERE object_id = ?1",
            [id.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("stored observation");
    assert_eq!(kind, UNADMITTED_OBSERVATION_KIND);
    CanonicalObject::stored(id, bytes)
        .expect("canonical bytes")
        .decode()
        .expect("decode")
}

#[test]
fn an_inter_turn_change_is_recorded_as_an_unadmitted_fact_with_no_authority() {
    let mut fixture = fixture();
    let head = run_head(&fixture);
    let input = inter_turn_change(&fixture, "change-1");
    let receipt = observe(&mut fixture, input.clone(), 7).expect("recorded");

    assert_eq!(receipt.decision, ExecutionObservationDecision::Recorded);
    assert_eq!(receipt.admission, ObservationAdmission::Unadmitted);
    assert_eq!(
        receipt.accounting,
        ObservationAccounting::AuditOnly {
            reason: ObservationAuditReason::ExplicitAudit
        }
    );
    assert!(
        receipt.opened_obligations.is_empty(),
        "{:?}",
        receipt.opened_obligations
    );
    assert!(
        receipt.observed_checks.is_empty(),
        "{:?}",
        receipt.observed_checks
    );
    assert_eq!(receipt.causality, ObservationCausality::Unknown {});
    assert_eq!(receipt.binding, fixture.binding);
    // The observer is named separately from the claim's holder.
    assert_eq!(receipt.observing_session.0, "observer");
    assert_ne!(receipt.observing_session, fixture.claim.holder);
    assert_eq!(
        receipt.position,
        FeedPosition {
            feed: FeedId::RunExecution(fixture.claim.run_id),
            position: head + 1,
        }
    );

    let observation = stored(&fixture.store, &receipt.observation);
    assert_eq!(observation.admission, ObservationAdmission::Unadmitted);
    assert_eq!(observation.observing_session.0, "observer");
    assert_eq!(
        observation
            .observer
            .session_id
            .as_ref()
            .map(|s| s.0.as_str()),
        Some("observer")
    );
    assert_eq!(observation.occurrence.reported(), input.occurrence);
    assert_eq!(observation.root_basis, input.root_basis);
    assert_eq!(observation.observed_interval, input.observed_interval);
    assert_eq!(observation.recorded_at, at(7));
    // It sits on the project, root and run feeds, and nowhere else.
    let feeds: Vec<String> = fixture
        .store
        .connection
        .prepare("SELECT feed_kind FROM work_feed_entries WHERE object_id = ?1 ORDER BY feed_kind")
        .expect("prepare")
        .query_map([receipt.observation.as_str()], |row| row.get(0))
        .expect("query")
        .collect::<Result<_, _>>()
        .expect("feeds");
    assert_eq!(feeds, ["project", "root_work", "run_execution"]);

    // No grant, no begin, no obligation, and the
    // claim is neither renewed nor changed.
    assert_eq!(
        count(
            &fixture.store,
            "SELECT COUNT(*) FROM sqlite_schema WHERE type = 'table' AND name IN ('control_sessions', 'control_turn_results', 'control_turn_grants', 'control_turn_grant_supersessions')"
        ),
        0
    );
    assert_eq!(
        count(&fixture.store, "SELECT COUNT(*) FROM work_run_obligations"),
        0
    );
    let claim_after = load_work_claim_optional(&fixture.store.connection, fixture.claim.run_id)
        .expect("claim")
        .expect("a claim");
    assert_eq!(claim_after.expires_at, fixture.claim.expires_at);
    assert_eq!(claim_after.fence, fixture.claim.fence);
    assert_eq!(claim_after.revision, fixture.claim.revision);
    // It can never be a verification producer.
    assert!(
        load_control_execution_observation_on(&fixture.store.connection, &receipt.observation)
            .expect("lookup")
            .is_none()
    );
}

#[test]
fn an_identical_retry_returns_the_original_receipt_even_after_reconnecting() {
    let mut fixture = fixture();
    let input = inter_turn_change(&fixture, "change-retry");
    let first = observe(&mut fixture, input.clone(), 7).expect("recorded");
    let before = footprint(&fixture.store);
    let again = observe(&mut fixture, input.clone(), 30).expect("replayed");
    assert_eq!(again, first);
    assert_eq!(
        crate::canonical::canonical_bytes(&again).expect("bytes"),
        crate::canonical::canonical_bytes(&first).expect("bytes")
    );
    assert_eq!(footprint(&fixture.store), before);

    // A new connection for the same observing session replays too.
    fixture.host.connection_token = fixture
        .store
        .resume_work_connection(&fixture.host.session_id.clone(), at(31))
        .expect("reconnect");
    let rotated = observe(&mut fixture, input.clone(), 32).expect("replayed after reconnect");
    assert_eq!(rotated, first);

    // The same key with any changed fact is a conflict, never a second fact.
    let mut changed = input;
    changed.observed_interval.from = at(5);
    assert!(matches!(
        observe(&mut fixture, changed, 33),
        Err(StoreError::ControlOperationIdempotencyConflict { operation, key })
            if operation == "execution_observe" && key == "change-retry"
    ));
    assert_eq!(footprint(&fixture.store), before);
}

#[test]
fn an_unadmitted_turn_keeps_every_check_uncredited_and_its_asserted_cause_apart() {
    let mut fixture = fixture();
    let mut claimed_actor = actor("runner");
    claimed_actor.reason = "the host saw the runner's terminal".into();
    let mut input = inter_turn_change(&fixture, "turn-1");
    input.occurrence = ObservedOccurrence::UnadmittedTurn {
        outcome: None,
        host_turn_ref: "termal-turn-17".into(),
        source_change: None,
        observed_checks: vec![passed_check("cargo-test"), {
            let mut check = passed_check("clippy");
            check.check_kind = VerificationKind::Lint;
            check.observed_result = VerificationResult::Indeterminate;
            check.finished_at = None;
            check
        }],
    };
    input.causality = ObservationCausality::HostAssertion {
        claimed_actor: Box::new(claimed_actor.clone()),
        basis: "terminal ownership".into(),
    };
    let receipt = observe(&mut fixture, input, 7).expect("recorded");
    let ids: Vec<(&str, ObservedCheckCredit)> = receipt
        .observed_checks
        .iter()
        .map(|summary| (summary.host_check_id.as_str(), summary.credit))
        .collect();
    assert_eq!(
        ids,
        [
            ("cargo-test", ObservedCheckCredit::Uncredited),
            ("clippy", ObservedCheckCredit::Uncredited)
        ]
    );
    let observation = stored(&fixture.store, &receipt.observation);
    let RecordedOccurrence::UnadmittedTurn {
        observed_checks, ..
    } = &observation.occurrence
    else {
        panic!("an unadmitted turn");
    };
    assert!(
        observed_checks
            .iter()
            .all(|check| check.credit == ObservedCheckCredit::Uncredited)
    );
    // The asserted cause stays an assertion, apart from the observer.
    assert_eq!(
        observation.causality,
        ObservationCausality::HostAssertion {
            claimed_actor: Box::new(claimed_actor),
            basis: "terminal ownership".into(),
        }
    );
    assert_eq!(observation.observing_session.0, "observer");
    // A passed observed check mints no verification evidence and no gate.
    assert_eq!(
        count(
            &fixture.store,
            "SELECT COUNT(*) FROM objects WHERE object_kind IN ('verification_evidence', 'work_evidence')"
        ),
        0
    );
}

/// Host keys, refs and asserted text keep whatever form the host gives them,
/// even one shaped like an identifier, and the receipt still holds to the
/// host identifier contract (`observe` checks it).
#[test]
fn host_keys_and_refs_shaped_like_identifiers_hold_the_contract() {
    let mut fixture = fixture();
    let shaped = crate::domain::WorkId::new().0.to_string();
    let mut claimed_actor = actor("runner");
    claimed_actor.run_id = Some("f".repeat(32));
    let mut input = inter_turn_change(&fixture, &shaped);
    input.occurrence = ObservedOccurrence::UnadmittedTurn {
        outcome: None,
        host_turn_ref: shaped.clone(),
        source_change: None,
        observed_checks: vec![passed_check(&shaped)],
    };
    input.causality = ObservationCausality::HostAssertion {
        claimed_actor: Box::new(claimed_actor),
        basis: "terminal ownership".into(),
    };
    let receipt = observe(&mut fixture, input, 7).expect("recorded");
    assert_eq!(receipt.observed_checks[0].host_check_id, shaped);
}

// Even a passed check reported with its source and an artifact reference
// is no evidence: neither an evaluation citation nor a completion link can
// name the record, and nothing verification-shaped is minted from it.
#[test]
fn an_observation_is_never_citable_evidence() {
    let mut fixture = fixture();
    let mut input = inter_turn_change(&fixture, "uncitable");
    let mut check = passed_check("cargo-test");
    check.source_basis = Some(
        ExecutionSourceBasis {
            git_tree: None,
            workspace_id: "workspace-A".into(),
            source_revision: "rev-b".into(),
            source_root_generation: None,
            source_root_state: None,
        }
        .into(),
    );
    input.occurrence = ObservedOccurrence::UnadmittedTurn {
        outcome: None,
        host_turn_ref: "turn-3".into(),
        source_change: None,
        observed_checks: vec![check],
    };
    let receipt = observe(&mut fixture, input, 7).expect("recorded");
    let (project, work_id, run_id) = (
        fixture.work.project_id.clone(),
        fixture.work.work_id,
        fixture.claim.run_id,
    );
    assert!(
        !fixture
            .store
            .host_minted_run_evidence(run_id, &receipt.observation)
            .expect("lookup"),
        "an evaluation must not cite it as host-minted evidence"
    );
    let index = fixture
        .store
        .work_record_index(
            &project,
            work_id,
            crate::storage::WorkRecordKind::NotesWithGates,
        )
        .expect("record index");
    let resolved = fixture
        .store
        .resolve_criterion_evidence_classified(
            &project,
            work_id,
            run_id,
            receipt.observation.as_str(),
            &index,
        )
        .expect("resolution");
    assert!(resolved.is_err(), "a completion link must not name it");
    assert_eq!(
        count(
            &fixture.store,
            "SELECT COUNT(*) FROM objects WHERE object_kind IN ('verification_evidence', 'work_evidence')"
        ),
        0
    );
}

#[test]
fn a_report_after_the_claim_expired_is_history_and_renews_nothing() {
    let mut fixture = fixture();
    let input = inter_turn_change(&fixture, "late-report");
    // The claim lapsed long ago; the report still describes what was seen.
    let receipt = observe(&mut fixture, input, 5_000).expect("recorded after expiry");
    assert_eq!(receipt.binding, fixture.binding);
    let claim_after = load_work_claim_optional(&fixture.store.connection, fixture.claim.run_id)
        .expect("claim")
        .expect("a claim");
    assert_eq!(claim_after.expires_at, fixture.claim.expires_at);
    assert_eq!(claim_after.fence, fixture.claim.fence);
}

#[test]
fn linear_unadmitted_audit_matches_per_record_checker_on_valid_and_tampered_runs() {
    let mut f = fixture();
    let run_id_str = f.claim.run_id.0.to_string();

    // Record a source change, a repeat of the same state, a second change, and an audit-only record.
    let first_input = shared_source::change(
        &f,
        "obs-1",
        shared_source::source('a'),
        shared_source::source('b'),
    );
    let first = observe(&mut f, first_input, 10).expect("first source change");
    let repeat_input = shared_source::change(
        &f,
        "obs-2",
        shared_source::source('a'),
        shared_source::source('b'),
    );
    let repeat = observe(&mut f, repeat_input, 20).expect("repeat observation");
    let second_input = shared_source::change(
        &f,
        "obs-3",
        shared_source::source('b'),
        shared_source::source('c'),
    );
    let second = observe(&mut f, second_input, 30).expect("second source change");
    let audit_input = inter_turn_change(&f, "obs-4");
    let audit_only = observe(&mut f, audit_input, 40).expect("audit only");

    let ids = [
        first.observation.clone(),
        repeat.observation.clone(),
        second.observation.clone(),
        audit_only.observation.clone(),
    ];
    let imported = std::collections::HashSet::new();
    let batch = super::verify_unadmitted_observations_for_runs(
        &f.store.connection,
        std::slice::from_ref(&run_id_str),
        &imported,
    )
    .expect("linear batch audit");
    for id in &ids {
        let record = stored(&f.store, id);
        let single =
            super::unadmitted_observation_is_consistent_on(&f.store.connection, &record, id)
                .expect("single-record audit");
        assert!(single, "expected valid observation {id}");
        assert_eq!(
            batch.get(id),
            Some(&single),
            "batch/single mismatch for {id}"
        );
    }

    // Tamper the repeat observation's accounting so it falsely claims to be an audit-only record.
    let mut tampered = stored(&f.store, &repeat.observation);
    tampered.accounting = ObservationAccounting::AuditOnly {
        reason: ObservationAuditReason::ExplicitAudit,
    };
    let tampered_bytes = serde_json::to_vec(&tampered).expect("encode tampered observation");
    f.store
        .connection
        .execute(
            "UPDATE objects SET canonical_json = ?1 WHERE object_id = ?2",
            rusqlite::params![tampered_bytes, repeat.observation.as_str()],
        )
        .expect("overwrite observation bytes");

    let batch_after = super::verify_unadmitted_observations_for_runs(
        &f.store.connection,
        std::slice::from_ref(&run_id_str),
        &imported,
    )
    .expect("linear batch audit after tamper");
    for id in &ids {
        let record = stored(&f.store, id);
        let single =
            super::unadmitted_observation_is_consistent_on(&f.store.connection, &record, id)
                .expect("single-record audit after tamper");
        assert_eq!(
            batch_after.get(id),
            Some(&single),
            "tampered batch/single mismatch for {id}"
        );
    }
    assert_eq!(
        batch_after.get(&repeat.observation),
        Some(&false),
        "tampered repeat observation must be rejected by linear audit"
    );
    assert!(
        !f.store
            .verify_all()
            .expect("verify_all on tampered store")
            .is_healthy(),
        "doctor verify_all must report tampered unadmitted observation"
    );
}

#[test]
fn linear_unadmitted_audit_matches_per_record_checker_on_workspace_movement_and_non_canonical_wire()
{
    let mut f = fixture();
    let run_id_str = f.claim.run_id.0.to_string();

    // Exercise WorkspaceTopTwo A -> B -> A -> C transitions plus mixed Legacy/SourceId.
    let in1 = shared_source::change(
        &f,
        "move-1",
        shared_source::source('a'),
        shared_source::source('b'),
    );
    let obs1 = observe(&mut f, in1, 10).expect("A -> B");
    let in2 = shared_source::change(
        &f,
        "move-2",
        shared_source::source('b'),
        shared_source::source('a'),
    );
    let obs2 = observe(&mut f, in2, 20).expect("B -> A");
    let in3 = shared_source::change(
        &f,
        "move-3",
        shared_source::source('a'),
        shared_source::source('b'),
    );
    let obs3 = observe(&mut f, in3, 30).expect("A -> B again after moving away");
    let in4 = shared_source::change(
        &f,
        "move-4",
        shared_source::source('a'),
        shared_source::source('b'),
    );
    let obs4 = observe(&mut f, in4, 40).expect("repeat of B");
    let in5 = inter_turn_change(&f, "move-5-legacy");
    let obs5 = observe(&mut f, in5, 50).expect("legacy");

    let ids = [
        obs1.observation.clone(),
        obs2.observation.clone(),
        obs3.observation.clone(),
        obs4.observation.clone(),
        obs5.observation.clone(),
    ];
    let imported = std::collections::HashSet::new();
    let batch = super::verify_unadmitted_observations_for_runs(
        &f.store.connection,
        std::slice::from_ref(&run_id_str),
        &imported,
    )
    .expect("linear audit on movement sequence");
    for id in &ids {
        let record = stored(&f.store, id);
        let single =
            super::unadmitted_observation_is_consistent_on(&f.store.connection, &record, id)
                .expect("single audit");
        assert!(single, "expected consistent {id}");
        assert_eq!(batch.get(id), Some(&single), "parity mismatch on {id}");
    }

    // Rewrite obs2's claim_id in canonical_json to uppercase (non-canonical wire UUID).
    // The linear pass must detect the non-canonical wire format and stop caching from obs2 onward
    // so doctor falls back to exact SQL without disagreement.
    let claim_lower = f.claim.claim_id.0.to_string();
    let claim_upper = claim_lower.to_ascii_uppercase();
    let raw_obs2: Vec<u8> = f
        .store
        .connection
        .query_row(
            "SELECT canonical_json FROM objects WHERE object_id = ?1",
            [obs2.observation.as_str()],
            |row| row.get(0),
        )
        .expect("read obs2 bytes");
    let rewritten = String::from_utf8(raw_obs2)
        .expect("utf8 obs2")
        .replace(&claim_lower, &claim_upper);
    f.store
        .connection
        .execute(
            "UPDATE objects SET canonical_json = ?1 WHERE object_id = ?2",
            rusqlite::params![rewritten.as_bytes(), obs2.observation.as_str()],
        )
        .expect("rewrite obs2 claim_id uppercase");

    let batch_non_canon = super::verify_unadmitted_observations_for_runs(
        &f.store.connection,
        std::slice::from_ref(&run_id_str),
        &imported,
    )
    .expect("linear audit with non-canonical wire");
    assert_eq!(
        batch_non_canon.get(&obs1.observation),
        Some(&true),
        "observations prior to non-canonical wire remain cached"
    );
    assert!(
        !batch_non_canon.contains_key(&obs2.observation),
        "non-canonical wire observation must fall back to SQL checker"
    );
    assert!(
        !batch_non_canon.contains_key(&obs3.observation),
        "later observations must also fall back after non-canonical wire"
    );
}

#[test]
fn linear_unadmitted_audit_keeps_windows_paths_with_escaped_backslash_u_on_fast_path() {
    let mut f = fixture();
    let run_id_str = f.claim.run_id.0.to_string();
    let mut input = shared_source::change(
        &f,
        "win-path-backslash-u",
        shared_source::source('a'),
        shared_source::source('b'),
    );
    input.occurrence = ObservedOccurrence::SourceSighting {
        source_basis: crate::domain::VerificationSourceBasis {
            workspace_id: r"\\?\C:\Users\dev\.worktrees\unlinked-criteria".into(),
            identity: crate::domain::VerificationSourceIdentity::SourceId {
                source_id: shared_source::source('b'),
            },
            source_root_generation: None,
            source_root_state: None,
        },
        observed_at: at(5),
    };
    let receipt = observe(&mut f, input, 10).expect("record Windows path observation");
    let imported = std::collections::HashSet::new();
    let batch = super::verify_unadmitted_observations_for_runs(
        &f.store.connection,
        std::slice::from_ref(&run_id_str),
        &imported,
    )
    .expect("linear audit on Windows path");
    assert_eq!(
        batch.get(&receipt.observation),
        Some(&true),
        "Windows paths with \\\\u must not trigger the \\u unicode-escape fallback"
    );
}

#[test]
fn linear_unadmitted_audit_falls_back_when_only_one_claim_id_copy_is_non_canonical() {
    let mut f = fixture();
    let run_id_str = f.claim.run_id.0.to_string();
    let in1 = shared_source::change(
        &f,
        "partial-rewrite-obs",
        shared_source::source('a'),
        shared_source::source('b'),
    );
    let obs = observe(&mut f, in1, 10).expect("record observation");

    // Rewrite ONLY $.claim.claim_id on the Claimed work_event to uppercase,
    // leaving $.transition.claim.claim_id (or other copies) lowercase.
    let claim_lower = f.claim.claim_id.0.to_string();
    let claim_upper = claim_lower.to_ascii_uppercase();
    let claim_event_id: String = f
        .store
        .connection
        .query_row(
            "SELECT entry.object_id
             FROM work_feed_entries entry
             JOIN objects obj ON obj.object_id = entry.object_id
             WHERE entry.feed_kind = 'run_execution'
               AND entry.feed_id = ?1
               AND entry.object_kind = 'work_event'
               AND json_extract(obj.canonical_json, '$.claim.claim_id') = ?2
             ORDER BY entry.position
             LIMIT 1",
            rusqlite::params![run_id_str, claim_lower],
            |row| row.get(0),
        )
        .expect("find claim work_event");
    let raw_event: Vec<u8> = f
        .store
        .connection
        .query_row(
            "SELECT canonical_json FROM objects WHERE object_id = ?1",
            [claim_event_id.as_str()],
            |row| row.get(0),
        )
        .expect("read claim work_event");
    let text = String::from_utf8(raw_event).expect("utf8 event");
    // Replace only the first occurrence ($.claim.claim_id precedes $.transition.claim.claim_id in RFC 8785 key order).
    let rewritten = text.replacen(&claim_lower, &claim_upper, 1);
    assert!(
        rewritten.contains(&claim_lower) && rewritten.contains(&claim_upper),
        "test fixture must keep one lowercase and one uppercase copy of claim_id"
    );
    f.store
        .connection
        .execute(
            "UPDATE objects SET canonical_json = ?1 WHERE object_id = ?2",
            rusqlite::params![rewritten.as_bytes(), claim_event_id.as_str()],
        )
        .expect("rewrite only $.claim.claim_id");

    let imported = std::collections::HashSet::new();
    let batch = super::verify_unadmitted_observations_for_runs(
        &f.store.connection,
        std::slice::from_ref(&run_id_str),
        &imported,
    )
    .expect("linear audit with partial claim_id rewrite");
    assert!(
        !batch.contains_key(&obs.observation),
        "partial non-canonical $.claim.claim_id must trigger SQL fallback even when another copy stays lowercase"
    );
    let record = stored(&f.store, &obs.observation);
    assert!(
        !super::unadmitted_observation_is_consistent_on(
            &f.store.connection,
            &record,
            &obs.observation,
        )
        .expect("single SQL check"),
        "SQL checker must reject capture citing non-canonical $.claim.claim_id"
    );
    assert!(
        !f.store
            .verify_all()
            .expect("verify_all after partial claim_id rewrite")
            .is_healthy(),
        "doctor verify_all must reject partial non-canonical $.claim.claim_id"
    );
}

#[test]
fn linear_unadmitted_audit_falls_back_on_escaped_transition_kind_truncation() {
    let mut f = fixture();
    let run_id_str = f.claim.run_id.0.to_string();
    // Bind a named root so a SQLite-visible "disposed" transition flips root_basis from Bound to NoRoot.
    let bound = refusals::name_root(&mut f, 1, crate::domain::NamedRootBindingKind::Bound, 4, 4);
    let holder = f.claim.holder.0.clone();
    let cp_evidence = evidence(&mut f.store, &f.work, &f.claim, &holder, "cp-ev", 5);
    checkpoint(
        &mut f.store,
        &f.work,
        &f.claim,
        &holder,
        "cp-1",
        6,
        std::slice::from_ref(&cp_evidence),
    );
    let mut input = refusals::sighting_under(
        &f,
        "post-cp-obs",
        NamedRootState::Bound {
            workspace_id: "workspace-A".into(),
            generation: 1,
            named_at: at(4),
        },
        bound.event,
        (1, crate::domain::SourceRootState::Named),
    );
    input.policy_basis = accounting::account(&f);
    let obs = observe(&mut f, input, 10).expect("record accounted observation after checkpoint");

    // Inject `"kind\u0000suffix":"disposed"` before `"kind":"checkpointed"` in the checkpoint work_event.
    // SQLite's $.transition.kind truncates at \u0000 and sees "disposed" while serde sees "checkpointed".
    let cp_event_id: String = f
        .store
        .connection
        .query_row(
            "SELECT entry.object_id
             FROM work_feed_entries entry
             JOIN objects obj ON obj.object_id = entry.object_id
             WHERE entry.feed_kind = 'run_execution'
               AND entry.feed_id = ?1
               AND entry.object_kind = 'work_event'
               AND json_extract(obj.canonical_json, '$.transition.kind') = 'checkpointed'
             ORDER BY entry.position
             LIMIT 1",
            [run_id_str.as_str()],
            |row| row.get(0),
        )
        .expect("find checkpoint work_event");
    let raw_event: Vec<u8> = f
        .store
        .connection
        .query_row(
            "SELECT canonical_json FROM objects WHERE object_id = ?1",
            [cp_event_id.as_str()],
            |row| row.get(0),
        )
        .expect("read checkpoint work_event");
    let text = String::from_utf8(raw_event).expect("utf8 event");
    let rewritten = text.replacen(
        r#""kind":"checkpointed""#,
        r#""kind\u0000suffix":"disposed","kind":"checkpointed""#,
        1,
    );
    assert!(rewritten.contains(r#""kind\u0000suffix":"disposed""#));
    f.store
        .connection
        .execute(
            "UPDATE objects SET canonical_json = ?1 WHERE object_id = ?2",
            rusqlite::params![rewritten.as_bytes(), cp_event_id.as_str()],
        )
        .expect("inject NUL-truncated transition kind");

    let sql_kind: String = f
        .store
        .connection
        .query_row(
            "SELECT json_extract(canonical_json, '$.transition.kind') FROM objects WHERE object_id = ?1",
            [cp_event_id.as_str()],
            |row| row.get(0),
        )
        .expect("read SQLite transition.kind");
    assert_eq!(sql_kind, "disposed");

    let record = stored(&f.store, &obs.observation);
    assert!(
        !super::unadmitted_observation_is_consistent_on(
            &f.store.connection,
            &record,
            &obs.observation,
        )
        .expect("per-record SQL check"),
        "per-record SQL checker must reject observation whose Bound root basis was ended by disposed transition"
    );

    let imported = std::collections::HashSet::new();
    let batch = super::verify_unadmitted_observations_for_runs(
        &f.store.connection,
        std::slice::from_ref(&run_id_str),
        &imported,
    )
    .expect("linear audit with NUL-truncated transition kind");
    assert!(
        !batch.contains_key(&obs.observation),
        "NUL-truncated transition.kind must trigger SQL fallback before indexing run_end_positions"
    );
    let obs_pos: i64 = f
        .store
        .connection
        .query_row(
            "SELECT position FROM work_feed_entries
             WHERE feed_kind = 'run_execution' AND feed_id = ?1 AND object_id = ?2",
            rusqlite::params![run_id_str, obs.observation.as_str()],
            |row| row.get(0),
        )
        .expect("read tampered observation run-feed position");
    let expected_finding =
        format!("work_feed:run_execution:{run_id_str}:{obs_pos}:unsupported_or_unbound_object");
    let mut all_findings = f
        .store
        .verify_all()
        .expect("verify_all after transition.kind tamper")
        .invalid_work_records;
    // Standalone verifier shares the linear pass; per-record SQL parity is pinned above.
    let mut no_inventory_findings = f
        .store
        .verify_work_projections()
        .expect("verify_work_projections after transition.kind tamper")
        .1;
    all_findings.sort();
    no_inventory_findings.sort();
    assert!(
        all_findings.contains(&expected_finding),
        "verify_all must report the tampered observation at {expected_finding}, got {all_findings:?}"
    );
    assert_eq!(all_findings, no_inventory_findings);
}

#[test]
fn linear_unadmitted_audit_falls_back_on_quiet_admitted_observation_with_nul_truncated_source_basis()
 {
    let mut f = fixture();
    let run_id_str = f.claim.run_id.0.to_string();
    let holder = f.claim.holder.0.clone();

    // 1. Accounted anchor source change rev-a -> rev-b in workspace-A.
    let anchor = accounting::observe_accounted(&mut f, "anchor-change", "rev-a", "rev-b", 10)
        .expect("record anchor change");
    assert!(accounting::self_anchored(&anchor));

    // 2. Quiet admitted execution_observation with NO typed source_basis.
    let mut quiet_admitted = source_mutation_observation(
        &f.store.connection,
        &f.work,
        &f.claim,
        &holder,
        "quiet",
        12,
        None,
        None,
    );
    quiet_admitted.source_changed = false;
    let tx = f
        .store
        .connection
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .expect("begin quiet admitted tx");
    let quiet_id = append_source_mutation_on(&tx, &quiet_admitted);
    tx.commit().expect("commit quiet admitted");

    // 3. Accounted Repeat of rev-b in workspace-A (healthy while quiet_admitted has no source_basis).
    let repeat = accounting::observe_accounted(&mut f, "repeat-change", "rev-a", "rev-b", 14)
        .expect("record repeat");
    assert!(matches!(
        repeat.accounting,
        ObservationAccounting::Repeat { .. }
    ));

    // 4. Tamper quiet_admitted to inject `"source_basis\u0000suffix"` with a different revision
    //    in workspace-A; serde ignores the unknown key while SQLite sees workspace movement.
    let raw_quiet: Vec<u8> = f
        .store
        .connection
        .query_row(
            "SELECT canonical_json FROM objects WHERE object_id = ?1",
            [quiet_id.as_str()],
            |row| row.get(0),
        )
        .expect("read quiet admitted bytes");
    let text = String::from_utf8(raw_quiet).expect("utf8 quiet");
    let injected = text.replacen(
        '{',
        r#"{"source_basis\u0000suffix":{"source_revision":"rev-moved","workspace_id":"workspace-A"},"#,
        1,
    );
    assert!(injected.contains(r#""source_basis\u0000suffix""#));
    f.store
        .connection
        .execute(
            "UPDATE objects SET canonical_json = ?1 WHERE object_id = ?2",
            rusqlite::params![injected.as_bytes(), quiet_id.as_str()],
        )
        .expect("inject NUL-truncated source_basis on quiet admitted observation");

    let repeat_record = stored(&f.store, &repeat.observation);
    assert!(
        !super::unadmitted_observation_is_consistent_on(
            &f.store.connection,
            &repeat_record,
            &repeat.observation,
        )
        .expect("per-record SQL check on repeat"),
        "SQL checker must detect workspace movement via NUL-truncated source_basis and reject Repeat"
    );

    let imported = std::collections::HashSet::new();
    let batch = super::verify_unadmitted_observations_for_runs(
        &f.store.connection,
        std::slice::from_ref(&run_id_str),
        &imported,
    )
    .expect("linear audit with NUL-truncated quiet source_basis");
    assert!(
        !batch.contains_key(&repeat.observation),
        "quiet admitted observation with ambiguous escape must trigger SQL fallback"
    );
    let repeat_pos: i64 = f
        .store
        .connection
        .query_row(
            "SELECT position FROM work_feed_entries
             WHERE feed_kind = 'run_execution' AND feed_id = ?1 AND object_id = ?2",
            rusqlite::params![run_id_str, repeat.observation.as_str()],
            |row| row.get(0),
        )
        .expect("read tampered repeat run-feed position");
    let expected_finding =
        format!("work_feed:run_execution:{run_id_str}:{repeat_pos}:unsupported_or_unbound_object");
    let mut all_findings = f
        .store
        .verify_all()
        .expect("verify_all after quiet source_basis tamper")
        .invalid_work_records;
    // Standalone verifier shares the linear pass; per-record SQL parity is pinned above.
    let mut no_inventory_findings = f
        .store
        .verify_work_projections()
        .expect("verify_work_projections after quiet source_basis tamper")
        .1;
    all_findings.sort();
    no_inventory_findings.sort();
    assert!(
        all_findings.contains(&expected_finding),
        "doctor verify_all must report the tampered repeat at {expected_finding}, got {all_findings:?}"
    );
    assert_eq!(all_findings, no_inventory_findings);
}

#[test]
fn linear_unadmitted_audit_falls_back_on_positional_work_array_in_claim_epoch_event() {
    let mut f = fixture();
    let run_id_str = f.claim.run_id.0.to_string();

    // 1. Record a valid unadmitted observation citing the run's claim-epoch work_event.
    let obs = accounting::observe_accounted(&mut f, "positional-work-obs", "rev-a", "rev-b", 10)
        .expect("record unadmitted observation");
    let obs_record = stored(&f.store, &obs.observation);
    assert!(
        super::unadmitted_observation_is_consistent_on(
            &f.store.connection,
            &obs_record,
            &obs.observation,
        )
        .expect("per-record check before tamper")
    );

    // 2. Re-encode ONLY the nested `work` field of the claim-epoch work_event as a
    //    positional JSON array in WorkItem field declaration order, keeping `claim`
    //    and `transition` objects intact. Serde still decodes WorkEvent, while SQLite's
    //    `$.work.revision` extracts NULL and excludes the event from historical_claim_epoch_on.
    let epoch_id = obs_record.claim_epoch_event.clone();
    let raw_event: Vec<u8> = f
        .store
        .connection
        .query_row(
            "SELECT canonical_json FROM objects WHERE object_id = ?1",
            [epoch_id.as_str()],
            |row| row.get(0),
        )
        .expect("read claim-epoch work_event bytes");
    let mut value: serde_json::Value = serde_json::from_slice(&raw_event).expect("parse event");
    let work_obj = value
        .get("work")
        .and_then(serde_json::Value::as_object)
        .expect("work_event.work object");
    let work_array = serde_json::Value::Array(
        [
            "external_ref",
            "schema_version",
            "project_id",
            "work_id",
            "short_ref",
            "root_id",
            "parent_id",
            "child_requirement",
            "title",
            "outcome",
            "acceptance",
            "kind",
            "priority",
            "labels",
            "assigned_to",
            "deferred_until",
            "origin",
            "source_snapshot_id",
            "lifecycle",
            "revision",
            "active_run_id",
            "restored",
            "superseded_by",
            "evaluation_mode",
            "acceptance_bindings",
            "created_by",
            "created_at",
            "updated_at",
        ]
        .into_iter()
        .map(|field| {
            work_obj.get(field).cloned().unwrap_or_else(|| {
                if field == "acceptance_bindings" {
                    serde_json::Value::Array(Vec::new())
                } else {
                    serde_json::Value::Null
                }
            })
        })
        .collect(),
    );
    value
        .as_object_mut()
        .expect("event root object")
        .insert("work".into(), work_array);
    let tampered_bytes = serde_json::to_vec(&value).expect("serialize tampered work_event");
    // Confirm serde still decodes the tampered bytes as a valid WorkEvent.
    let decoded: crate::domain::WorkEvent =
        serde_json::from_slice(&tampered_bytes).expect("serde accepts positional WorkItem array");
    assert_eq!(decoded.work.revision, obs_record.binding.work_revision);

    f.store
        .connection
        .execute(
            "UPDATE objects SET canonical_json = ?1 WHERE object_id = ?2",
            rusqlite::params![tampered_bytes, epoch_id.as_str()],
        )
        .expect("tamper claim-epoch work_event with positional work array");

    let sql_rev: Option<i64> = f
        .store
        .connection
        .query_row(
            "SELECT json_extract(canonical_json, '$.work.revision') FROM objects WHERE object_id = ?1",
            [epoch_id.as_str()],
            |row| row.get(0),
        )
        .expect("query SQLite $.work.revision");
    assert_eq!(sql_rev, None);

    assert!(
        !super::unadmitted_observation_is_consistent_on(
            &f.store.connection,
            &obs_record,
            &obs.observation,
        )
        .expect("per-record SQL check after positional work array tamper"),
        "historical_claim_epoch_on must reject claim-epoch event whose $.work.revision is NULL"
    );

    let imported = std::collections::HashSet::new();
    let batch = super::verify_unadmitted_observations_for_runs(
        &f.store.connection,
        std::slice::from_ref(&run_id_str),
        &imported,
    )
    .expect("linear audit with positional work array");
    assert!(
        !batch.contains_key(&obs.observation),
        "positional work array must trigger SQL fallback instead of caching true"
    );

    let obs_pos: i64 = f
        .store
        .connection
        .query_row(
            "SELECT position FROM work_feed_entries
             WHERE feed_kind = 'run_execution' AND feed_id = ?1 AND object_id = ?2",
            rusqlite::params![run_id_str, obs.observation.as_str()],
            |row| row.get(0),
        )
        .expect("read tampered observation run-feed position");
    let expected_finding =
        format!("work_feed:run_execution:{run_id_str}:{obs_pos}:unsupported_or_unbound_object");
    let mut all_findings = f
        .store
        .verify_all()
        .expect("verify_all after positional work array tamper")
        .invalid_work_records;
    // Standalone verifier shares the linear pass; per-record SQL parity is pinned above.
    let mut no_inventory_findings = f
        .store
        .verify_work_projections()
        .expect("verify_work_projections after positional work array tamper")
        .1;
    all_findings.sort();
    no_inventory_findings.sort();
    assert!(
        all_findings.contains(&expected_finding),
        "verify_all must report the observation citing positional-work claim epoch at {expected_finding}, got {all_findings:?}"
    );
    assert_eq!(all_findings, no_inventory_findings);
}

#[test]
fn linear_unadmitted_audit_stays_linear_on_valid_escaped_work_title() {
    // Normal work creation accepts embedded U+001B, which canonical JSON escapes as `\u001b`.
    // That valid escape in `work.title` must NOT abort the forward audit for subsequent
    // unadmitted observations on the run.
    let mut request = root_request("project-a", "escaped-title", 1);
    request.title = "Observed\u{1b}work".into();
    let mut f = fixture_of(SqliteStore::open_in_memory().expect("store"), &request);
    let run_id_str = f.claim.run_id.0.to_string();

    // Confirm the stored claim-epoch work_event actually contains the `\u001b` wire escape.
    let claim_event_bytes: Vec<u8> = f
        .store
        .connection
        .query_row(
            "SELECT obj.canonical_json
             FROM work_feed_entries entry
             JOIN objects obj ON obj.object_id = entry.object_id
             WHERE entry.feed_kind = 'run_execution'
               AND entry.feed_id = ?1
               AND entry.object_kind = 'work_event'
             ORDER BY entry.position DESC LIMIT 1",
            [run_id_str.as_str()],
            |row| row.get(0),
        )
        .expect("read claim-epoch work_event");
    assert!(
        String::from_utf8_lossy(&claim_event_bytes).contains(r"\u001b"),
        "expected canonical JSON work_event to contain \\u001b escape"
    );

    let mut obs_ids = Vec::new();
    for step in 0..5_i64 {
        let obs = accounting::observe_accounted(
            &mut f,
            &format!("escaped-title-obs-{step}"),
            &format!("rev-{step}"),
            &format!("rev-{}", step + 1),
            10 + step * 2,
        )
        .expect("record unadmitted observation");
        obs_ids.push(obs.observation);
    }

    let imported = std::collections::HashSet::new();
    let batch = super::verify_unadmitted_observations_for_runs(
        &f.store.connection,
        std::slice::from_ref(&run_id_str),
        &imported,
    )
    .expect("linear audit with escaped work title");
    for obs_id in &obs_ids {
        assert_eq!(
            batch.get(obs_id),
            Some(&true),
            "linear audit must cache consistent observation {obs_id} despite \\u001b in work.title"
        );
    }
    let report = f.store.verify_all().expect("verify_all healthy");
    assert!(
        report.is_healthy(),
        "expected healthy store, got {:?}",
        report.invalid_work_records
    );
}
