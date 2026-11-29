use super::*;
use crate::domain::{
    AcceptanceBinding, ExecutionSourceBasis, NamedRootBindingKind, SourceRootState,
    VerificationRequirement, VerificationResult, WorkObligationResolution,
};
use crate::storage::test_support::open_work_host;

mod characterization;
mod deciding;
mod read;
mod sealed_source;
pub(crate) use sealed_source::{SealedSourceTransportFixture, sealed_source_transport_fixture};
mod state;

fn source(workspace: &str, generation: i64) -> ExecutionSourceBasis {
    ExecutionSourceBasis {
        git_tree: None,
        workspace_id: workspace.into(),
        source_revision: "revision-B".into(),
        source_root_generation: Some(generation),
        source_root_state: Some(SourceRootState::Named),
    }
}

/// A check's source before the claim named any root: no generation.
fn unnamed(workspace: &str) -> ExecutionSourceBasis {
    ExecutionSourceBasis {
        git_tree: None,
        workspace_id: workspace.into(),
        source_revision: "revision-B".into(),
        source_root_generation: None,
        source_root_state: None,
    }
}

fn name_root(
    store: &mut SqliteStore,
    work: &WorkItem,
    claim: &WorkClaim,
    host: &crate::storage::test_support::TestWorkHost,
    generation: i64,
    second: i64,
) {
    store
        .bind_named_root(
            &work.project_id,
            &host.session_id,
            &host.connection_token,
            crate::storage::HostSessionAuthority::Work,
            claim.claim_id,
            claim.fence,
            "workspace-B",
            generation,
            at(second),
            NamedRootBindingKind::Bound,
            None,
            &mut actor("runner"),
            &format!("name-B-{generation}"),
            at(second),
        )
        .expect("host names B");
}

fn evaluate_check(
    store: &mut SqliteStore,
    work: &WorkItem,
    evidence: &ObjectId,
    key: &str,
    second: i64,
) -> Result<AcceptanceEvaluationReceipt, StoreError> {
    let mut input = request(
        work,
        cut(store, work),
        "runner",
        Mode::SameSession,
        vec![verdict(
            1,
            AcceptanceVerdict::Pass,
            AcceptanceBasis::Observed,
            std::slice::from_ref(evidence),
        )],
        second,
    );
    input.source_basis = Some(AcceptanceSourceBasis::legacy(
        Some("workspace-B".into()),
        "revision-B".into(),
    ));
    input.attempt_key = Some(key.into());
    record(store, &input)
}

#[test]
fn a_bound_evaluation_accepts_only_a_check_after_the_current_named_binding() {
    let mut fixture = fixture("project-a");
    let claim = fixture.claim.clone();
    let work = revise(
        &mut fixture.store,
        &fixture.work,
        &claim,
        WorkRevisionPatch {
            acceptance: Some(vec!["run tests".into()]),
            acceptance_bindings: Some(vec![AcceptanceBinding {
                criterion: 1,
                requirement: VerificationRequirement {
                    check_kind: VerificationKind::Test,
                    check_fingerprint: None,
                },
            }]),
            ..empty_patch()
        },
        "bind-test",
        5,
    )
    .expect("bind criterion");
    enable(
        &mut fixture.store,
        &[Mode::SameSession],
        MechanicalBasis::Observed,
        false,
        "enable-evaluation",
        6,
    );
    // The same workspace and revision before the claim named any root, and
    // under an earlier name of it, are both older than the current name.
    let before = host_verification_from_basis(
        &mut fixture.store,
        &work,
        &claim,
        "runner",
        "test-before-binding",
        VerificationKind::Test,
        VerificationResult::Passed,
        7,
        unnamed("workspace-B"),
    );
    let host = open_work_host(&mut fixture.store, "runner", at(8));
    name_root(&mut fixture.store, &work, &claim, &host, 8, 8);
    let old_generation = host_verification_from_basis(
        &mut fixture.store,
        &work,
        &claim,
        "runner",
        "test-old-generation",
        VerificationKind::Test,
        VerificationResult::Passed,
        9,
        source("workspace-B", 8),
    );
    name_root(&mut fixture.store, &work, &claim, &host, 9, 10);
    // The current name's own check is the root's newest sighting, at the
    // same revision the older checks carry.
    let current = host_verification_from_basis(
        &mut fixture.store,
        &work,
        &claim,
        "runner",
        "test-current",
        VerificationKind::Test,
        VerificationResult::Passed,
        11,
        source("workspace-B", 9),
    );
    let foreign = host_verification_from_basis(
        &mut fixture.store,
        &work,
        &claim,
        "runner",
        "test-foreign",
        VerificationKind::Test,
        VerificationResult::Passed,
        12,
        source("workspace-A", 9),
    );
    // Each refusal names the difference that makes it: the state, the
    // generation or the workspace, never one value against itself.
    for (check, key, names) in [
        (
            &before,
            "before-binding",
            "it ran outside a named root, not under the current root naming generation 9",
        ),
        (
            &old_generation,
            "old-generation",
            "it ran under root naming generation 8, not the current naming generation 9",
        ),
        (
            &foreign,
            "foreign",
            "ran in workspace workspace-A, not the workspace workspace-B",
        ),
    ] {
        let refused = refusal(evaluate_check(&mut fixture.store, &work, check, key, 13));
        assert!(
            refused.contains("criterion 1") && refused.contains(names),
            "{key}: {refused}"
        );
        assert!(
            !refused.contains("workspace workspace-B, not the workspace workspace-B"),
            "{key}: {refused}"
        );
    }
    evaluate_check(&mut fixture.store, &work, &current, "current", 14)
        .expect("current B check records");
    let report = fixture.store.verify_all().expect("doctor");
    assert!(report.is_healthy(), "{report:?}");
}

/// A source basis stating `generation` and `state` in workspace B.
fn stated(generation: Option<i64>, state: Option<SourceRootState>) -> ExecutionSourceBasis {
    ExecutionSourceBasis {
        git_tree: None,
        workspace_id: "workspace-B".into(),
        source_revision: "revision-B".into(),
        source_root_generation: generation,
        source_root_state: state,
    }
}

/// The host's session names or ends a root at `generation` for `claim`.
#[allow(
    clippy::too_many_arguments,
    reason = "the test mirrors the host binding request"
)]
fn host_binds(
    store: &mut SqliteStore,
    host: &HostSession,
    claim: &WorkClaim,
    workspace: &str,
    generation: i64,
    kind: NamedRootBindingKind,
    named_second: i64,
    key: &str,
    second: i64,
) -> Result<crate::domain::NamedRootBindingReceipt, StoreError> {
    let bound = store.bind_named_root(
        &host.project_id,
        &host.session_id,
        &host.connection_token,
        crate::storage::HostSessionAuthority::Work,
        claim.claim_id,
        claim.fence,
        workspace,
        generation,
        at(named_second),
        kind,
        (kind == NamedRootBindingKind::Ended)
            .then_some(crate::domain::NamedRootEndReason::ExplicitClear),
        &mut actor(&host.session_id.0),
        key,
        at(second),
    );
    if let Ok(receipt) = &bound {
        crate::host::id_contract::assert_host_ids(receipt);
    }
    bound
}

/// A focus move captures the target's live claim and its bound named root in
/// the focus transaction: the workspace and generation the host bound. After
/// the host ends the root, a move captures the claim alone.
#[test]
fn a_focus_move_captures_the_claims_named_root() {
    let mut fixture = fixture("project-focus-named-root");
    let (work, claim) = (fixture.work.clone(), fixture.claim.clone());
    let store = &mut fixture.store;
    let host = HostSession::bind(store, &work, &claim, 6);
    host_binds(
        store,
        &host,
        &claim,
        "workspace-B",
        9,
        NamedRootBindingKind::Bound,
        20,
        "name-B",
        20,
    )
    .expect("host names B");
    let other = store
        .create_work(
            &root_request("project-focus-named-root", "focus-other", 30),
            &DevelopmentNoopRedactor,
        )
        .expect("another item");
    let move_back = |store: &mut SqliteStore, second: i64| {
        store
            .focus_work_session(&work.project_id, &claim.holder, other.work_id, at(second))
            .expect("focus the other item");
        let journal = crate::storage::FocusJournal::begin(&work.project_id, &claim.holder);
        store
            .focus_work_session(
                &work.project_id,
                &claim.holder,
                work.work_id,
                at(second + 1),
            )
            .expect("focus the claimed item");
        journal.finish().expect("a move")
    };
    let change = move_back(store, 31);
    assert_eq!(change.from.as_deref(), Some(other.short_ref.as_str()));
    assert_eq!(change.to.as_deref(), Some(work.short_ref.as_str()));
    let binding = change.binding.expect("the live claim");
    assert_eq!(
        (binding.claim_id, binding.claim_fence),
        (claim.claim_id, claim.fence)
    );
    assert_eq!(binding.workspace_id.as_deref(), Some("workspace-B"));
    assert_eq!(binding.generation, Some(9));

    host_binds(
        store,
        &host,
        &claim,
        "workspace-B",
        9,
        NamedRootBindingKind::Ended,
        20,
        "end-B",
        40,
    )
    .expect("host ends B");
    let binding = move_back(store, 41).binding.expect("the live claim");
    assert_eq!((binding.workspace_id, binding.generation), (None, None));
}

/// One host turn whose only observation states `basis`, a source change or
/// a quiet sighting, with the checkpoint's own answer.
fn observe_basis(
    host: &mut HostSession,
    store: &mut SqliteStore,
    basis: impl Into<crate::domain::VerificationSourceBasis>,
    source_changed: bool,
    second: i64,
) -> Result<crate::domain::ExecutionObservationReceipt, StoreError> {
    use crate::domain::{
        ExecutionObserveInput, MeasuredSighting, ObservationCausality, ObservationPolicyBasis,
        ObservationRootBasis, ObservedInterval, ObservedOccurrence, ObservedSourceChange,
    };
    let basis = basis.into();
    let shared = basis.source_id().is_some();
    host.captures += 1;
    let root = store.read_named_root(
        &host.project_id,
        &host.session_id,
        &host.connection_token,
        crate::storage::HostSessionAuthority::Work,
        host.binding.run_id,
        host.binding.claim_id,
    )?;
    let policy = SqliteStore::load_active_control_policy(&store.connection)?;
    let sighting = MeasuredSighting {
        source_basis: basis,
        observed_at: at(second + 1),
    };
    let occurrence = if source_changed {
        ObservedOccurrence::InterTurnChange {
            source_change: ObservedSourceChange::AssumedMissingBaseline {
                workspace_id: sighting.source_basis.workspace_id.clone(),
                sighting,
            },
        }
    } else {
        ObservedOccurrence::SourceSighting {
            source_basis: sighting.source_basis,
            observed_at: sighting.observed_at,
        }
    };
    let mut observer = actor(&host.session_id.0);
    observer.run_id = Some(host.binding.run_id.0.to_string());
    let record = if shared {
        SqliteStore::record_unadmitted_execution_observation
    } else {
        SqliteStore::seed_historical_execution_observation
    };
    record(
        store,
        &host.project_id,
        &host.session_id,
        &host.connection_token,
        crate::storage::HostSessionAuthority::Work,
        &observer,
        ExecutionObserveInput {
            idempotency_key: host.key("source-capture"),
            binding: host.binding.clone(),
            root_basis: ObservationRootBasis {
                capture_run_cut: root.read_cut.position,
                latest_event: root.latest_event.map(|event| event.event),
                state: root.named_root,
            },
            observed_interval: ObservedInterval {
                from: at(second),
                through: at(second + 1),
            },
            occurrence,
            causality: ObservationCausality::Unknown {},
            policy_basis: ObservationPolicyBasis::AccountIfEligible {
                project_policy_epoch: policy.epoch,
                policy: policy.policy_id,
                obligation_rule_set: policy.obligation_rule_set,
            },
        },
        at(second + 2),
    )
}

fn release_runner(fixture: &mut Fixture, work: &WorkItem, claim: &WorkClaim, second: i64) {
    let current = fixture.store.get_work_item(work.work_id).expect("item");
    fixture
        .store
        .release_work(
            &crate::domain::ReleaseWorkRequest {
                work_id: current.work_id,
                run_id: claim.run_id,
                expected_work_revision: current.revision,
                holder: claim.holder.clone(),
                claim_id: claim.claim_id,
                claim_fence: claim.fence,
                reason: "stepping away".into(),
                waiver_reason: None,
                actor: actor("runner"),
                idempotency_key: "release-runner".into(),
                released_at: at(second),
            },
            &DevelopmentNoopRedactor,
        )
        .expect("release");
}

/// The host checkpoint admits a sighting's generation and state only as a
/// pair naming an event the claim recorded. The bound generation as `named`
/// is admitted. A generation without its state, a state without its
/// generation and a zero generation are malformed; a generation never bound
/// and an end never recorded name no event. Each is refused before anything
/// is stored.
#[test]
fn a_source_capture_may_state_only_a_generation_the_claim_recorded() {
    #[derive(Debug, PartialEq)]
    enum Answer {
        Admitted,
        Malformed,
        Unrecorded,
    }
    for (case, basis, expected) in [
        (
            "the bound generation",
            stated(Some(9), Some(SourceRootState::Named)),
            Answer::Admitted,
        ),
        (
            "a generation never bound",
            stated(Some(12), Some(SourceRootState::Named)),
            Answer::Unrecorded,
        ),
        (
            "a generation without its state",
            stated(Some(9), None),
            Answer::Malformed,
        ),
        (
            "a state without its generation",
            stated(None, Some(SourceRootState::Named)),
            Answer::Malformed,
        ),
        (
            "a zero generation",
            stated(Some(0), Some(SourceRootState::Named)),
            Answer::Malformed,
        ),
        (
            "an end never recorded",
            stated(Some(9), Some(SourceRootState::Ended)),
            Answer::Unrecorded,
        ),
    ] {
        let mut fixture = fixture("project-a");
        let (work, claim) = (fixture.work.clone(), fixture.claim.clone());
        let mut host = HostSession::bind(&mut fixture.store, &work, &claim, 5);
        host_binds(
            &mut fixture.store,
            &host,
            &claim,
            "workspace-B",
            9,
            NamedRootBindingKind::Bound,
            9,
            "name-B",
            9,
        )
        .expect("host names B");
        let answer = observe_basis(&mut host, &mut fixture.store, basis, true, 10);
        let got = match &answer {
            Ok(_) => Answer::Admitted,
            Err(StoreError::ExecutionObservationInvalid(reason))
                if reason.contains("generation and state must occur together") =>
            {
                Answer::Malformed
            }
            Err(StoreError::ExecutionObservationBasisMismatch(_)) => Answer::Unrecorded,
            other => panic!("{case}: {other:?}"),
        };
        assert_eq!(got, expected, "{case}: {answer:?}");
        let report = fixture.store.verify_all().expect("doctor");
        assert!(report.is_healthy(), "{case}: {report:?}");
    }
}

/// A host that missed a release goes on stating the old generation after
/// the claim is taken again. A new capture refuses that ended generation,
/// leaves no evidence behind, and the doctor finds the store healthy.
#[test]
fn a_new_capture_cannot_reuse_the_root_generation_ended_by_release() {
    let mut fixture = fixture("project-a");
    let (work, claim) = (fixture.work.clone(), fixture.claim.clone());
    let host = HostSession::bind(&mut fixture.store, &work, &claim, 5);
    host_binds(
        &mut fixture.store,
        &host,
        &claim,
        "workspace-B",
        9,
        NamedRootBindingKind::Bound,
        9,
        "name-B",
        9,
    )
    .expect("host names B");
    release_runner(&mut fixture, &work, &claim, 10);
    let current = fixture.store.get_work_item(work.work_id).expect("item");
    let reclaimed = super::claim(&mut fixture.store, &current, "second", "reclaim", 11, 3_600);
    assert_eq!(reclaimed.claim_id, claim.claim_id);
    let mut second = HostSession::bind(&mut fixture.store, &current, &reclaimed, 12);
    let answer = observe_basis(
        &mut second,
        &mut fixture.store,
        stated(Some(9), Some(SourceRootState::Named)),
        true,
        20,
    );
    assert!(
        matches!(
            answer,
            Err(StoreError::ExecutionObservationBasisMismatch(_))
        ),
        "{answer:?}"
    );
    let report = fixture.store.verify_all().expect("doctor");
    assert!(report.is_healthy(), "{report:?}");
}

/// The host binding refuses what does not fit the claim's history: a key
/// reused for other content, an end that does not repeat the bound event's
/// `named_at`, and a name for a claim that is no longer active.
#[test]
fn a_named_root_binding_refuses_what_does_not_fit_its_claim() {
    let mut fixture = fixture("project-a");
    let (work, claim) = (fixture.work.clone(), fixture.claim.clone());
    let host = HostSession::bind(&mut fixture.store, &work, &claim, 5);
    host_binds(
        &mut fixture.store,
        &host,
        &claim,
        "workspace-B",
        9,
        NamedRootBindingKind::Bound,
        9,
        "name-B",
        9,
    )
    .expect("host names B");
    let conflict = host_binds(
        &mut fixture.store,
        &host,
        &claim,
        "workspace-C",
        9,
        NamedRootBindingKind::Bound,
        9,
        "name-B",
        10,
    );
    assert!(
        matches!(
            conflict,
            Err(StoreError::ControlOperationIdempotencyConflict { .. })
        ),
        "{conflict:?}"
    );
    let moved = host_binds(
        &mut fixture.store,
        &host,
        &claim,
        "workspace-B",
        9,
        NamedRootBindingKind::Ended,
        10,
        "end-B-at-another-time",
        11,
    );
    assert!(
        matches!(&moved, Err(StoreError::NamedRootBindingRefused(reason)) if reason.contains("named_at")),
        "{moved:?}"
    );
    host_binds(
        &mut fixture.store,
        &host,
        &claim,
        "workspace-B",
        9,
        NamedRootBindingKind::Ended,
        9,
        "end-B",
        12,
    )
    .expect("an end that repeats the naming time");
    release_runner(&mut fixture, &work, &claim, 13);
    let inactive = host_binds(
        &mut fixture.store,
        &host,
        &claim,
        "workspace-B",
        10,
        NamedRootBindingKind::Bound,
        14,
        "name-B-after-release",
        14,
    );
    assert!(
        matches!(&inactive, Err(StoreError::NamedRootBindingRefused(reason)) if reason.contains("not active")),
        "{inactive:?}"
    );
    let report = fixture.store.verify_all().expect("doctor");
    assert!(report.is_healthy(), "{report:?}");
}

fn workspace(workspace: &str, revision: &str, generation: Option<i64>) -> ExecutionSourceBasis {
    ExecutionSourceBasis {
        git_tree: None,
        workspace_id: workspace.into(),
        source_revision: revision.into(),
        source_root_generation: generation,
        source_root_state: generation.map(|_| SourceRootState::Named),
    }
}

/// The observed sequence, through the host checkpoint. Workspace A, the
/// shared main checkout, records a source change at `R_a` and then quiet
/// sightings of `R_a`. The named root B is bound and sighted at `R_b`; a delayed
/// checkpoint then reports another change in A, captured before the name.
/// A passing test runs in B and satisfies the bound criterion, and `done`
/// seals, displacing and disclosing both A changes. A later source change
/// in B instead leaves that check stale, and `done` refuses.
#[test]
fn ordinary_source_captures_preserve_the_observed_sequence() {
    for later_change_in_b in [false, true] {
        let mut fixture = fixture("project-a");
        let claim = fixture.claim.clone();
        let work = revise(
            &mut fixture.store,
            &fixture.work,
            &claim,
            WorkRevisionPatch {
                acceptance: Some(vec!["run tests".into()]),
                acceptance_bindings: Some(vec![AcceptanceBinding {
                    criterion: 1,
                    requirement: VerificationRequirement {
                        check_kind: VerificationKind::Test,
                        check_fingerprint: None,
                    },
                }]),
                ..empty_patch()
            },
            "bind-test",
            5,
        )
        .expect("bind criterion");
        let store = &mut fixture.store;
        // The holder's revision renewed the claim at the new work revision.
        let claim =
            crate::storage::work::query::load_work_claim_optional(&store.connection, claim.run_id)
                .expect("claim read")
                .expect("the claim is held");
        let mut host = HostSession::bind(store, &work, &claim, 6);
        host.basis = workspace("workspace-A", "R_a", None);
        host.install_checks(store, true, None, 10);
        host.install_source_records(store, &[(false, Some("R_a")), (false, Some("R_a"))], 20);
        host_binds(
            store,
            &host,
            &claim,
            "workspace-B",
            9,
            NamedRootBindingKind::Bound,
            30,
            "name-B",
            30,
        )
        .expect("host names B");
        observe_basis(
            &mut host,
            store,
            workspace("workspace-B", "R_b", Some(9)),
            false,
            40,
        )
        .expect("the host observation records");
        host.basis = workspace("workspace-A", "R_a2", None);
        host.install_checks(store, true, None, 50);
        host.basis = workspace("workspace-B", "R_b", Some(9));
        let check = host.install_checks(
            store,
            false,
            Some((VerificationKind::Test, ExecutionOutcome::Succeeded)),
            60,
        )[0]
        .clone();
        let obligations = store
            .work_run_obligations(claim.run_id)
            .expect("obligations");
        let criterion = obligations
            .iter()
            .find(|record| {
                crate::control::acceptance_binding_criterion(&record.obligation.rule).is_some()
            })
            .expect("the bound criterion's obligation");
        assert!(matches!(
            criterion.resolution.as_ref().map(|event| &event.resolution),
            Some(WorkObligationResolution::Satisfied { evidence, .. }) if evidence == &check
        ));
        if later_change_in_b {
            host.basis = workspace("workspace-B", "R_b2", Some(9));
            host.install_checks(store, true, None, 70);
        }
        let completed = checkpoint_then_complete(
            store,
            &work,
            &claim,
            "runner",
            std::slice::from_ref(&check),
            true,
            None,
            "complete",
            80,
        );
        if later_change_in_b {
            assert!(
                matches!(
                    &completed,
                    Err(StoreError::WorkBoundVerificationRefused { reason, cause, .. })
                        if reason.contains("latest source change")
                            && cause.verification == check
                            && cause.mismatch == crate::domain::VerificationEvidenceMismatch::StaleSourceRevision
                            && cause.remedy == crate::domain::BoundVerificationRemedy::RunCurrentCheck
                ),
                "{completed:?}"
            );
            continue;
        }
        let seal = completed.expect("the B check completes the work");
        let records = store
            .work_run_obligations(claim.run_id)
            .expect("obligations");
        let displaced = records
            .iter()
            .filter(|record| {
                matches!(
                    record.resolution.as_ref().map(|event| &event.resolution),
                    Some(WorkObligationResolution::Displaced { trigger_workspace_id, .. })
                        if trigger_workspace_id == "workspace-A"
                )
            })
            .map(|record| record.obligation.triggering_observation.clone())
            .collect::<Vec<_>>();
        assert_eq!(displaced.len(), 2, "both A changes are displaced");
        assert_eq!(seal.foreign_workspace_changes, displaced);
        let report = store.verify_all().expect("doctor");
        assert!(report.is_healthy(), "{report:?}");
    }
}

/// A bound, evaluated work item whose claim named root B at generation 9,
/// with a passing check in B at `revision-B` and the naming host.
struct NamedEvaluation {
    fixture: Fixture,
    work: WorkItem,
    claim: WorkClaim,
    host: crate::storage::test_support::TestWorkHost,
    current: ObjectId,
}

fn named_evaluation() -> NamedEvaluation {
    let mut fixture = fixture("project-a");
    let claim = fixture.claim.clone();
    let work = revise(
        &mut fixture.store,
        &fixture.work,
        &claim,
        WorkRevisionPatch {
            acceptance: Some(vec!["run tests".into()]),
            acceptance_bindings: Some(vec![AcceptanceBinding {
                criterion: 1,
                requirement: VerificationRequirement {
                    check_kind: VerificationKind::Test,
                    check_fingerprint: None,
                },
            }]),
            ..empty_patch()
        },
        "bind-test",
        5,
    )
    .expect("bind criterion");
    enable(
        &mut fixture.store,
        &[Mode::SameSession],
        MechanicalBasis::Observed,
        false,
        "enable-evaluation",
        6,
    );
    let host = open_work_host(&mut fixture.store, "runner", at(8));
    name_root(&mut fixture.store, &work, &claim, &host, 9, 8);
    let current = host_verification_from_basis(
        &mut fixture.store,
        &work,
        &claim,
        "runner",
        "test-current",
        VerificationKind::Test,
        VerificationResult::Passed,
        9,
        source("workspace-B", 9),
    );
    NamedEvaluation {
        fixture,
        work,
        claim,
        host,
        current,
    }
}

/// An evaluation of `evidence` that declares `workspace` and `revision` as
/// the source it judged, cut at `cut`.
fn evaluate_declared(
    named: &mut NamedEvaluation,
    cut: i64,
    workspace: &str,
    revision: &str,
    key: &str,
    second: i64,
) -> Result<AcceptanceEvaluationReceipt, StoreError> {
    let mut input = request(
        &named.work,
        cut,
        "runner",
        Mode::SameSession,
        vec![verdict(
            1,
            AcceptanceVerdict::Pass,
            AcceptanceBasis::Observed,
            std::slice::from_ref(&named.current),
        )],
        second,
    );
    input.source_basis = Some(AcceptanceSourceBasis::legacy(
        Some(workspace.into()),
        revision.into(),
    ));
    input.attempt_key = Some(key.into());
    record(&mut named.fixture.store, &input)
}

/// An evaluation records the named root active at its cut, and it goes
/// stale when that root ends, when the claim is released, or when the claim
/// names a later generation.
#[test]
fn an_evaluation_goes_stale_when_its_named_root_ends_is_released_or_renamed() {
    for change in ["end", "release", "rename"] {
        let mut named = named_evaluation();
        let current = named.current.clone();
        evaluate_check(
            &mut named.fixture.store,
            &named.work,
            &current,
            "current",
            10,
        )
        .expect("the current B check records");
        let status = |named: &NamedEvaluation| {
            named
                .fixture
                .store
                .acceptance_evaluation_status(named.work.work_id)
                .expect("status read")
                .expect("the evaluation is visible")
                .stale
        };
        assert_eq!(status(&named), None, "{change}: fresh before the change");
        match change {
            "end" => {
                named
                    .fixture
                    .store
                    .bind_named_root(
                        &named.work.project_id,
                        &named.host.session_id,
                        &named.host.connection_token,
                        crate::storage::HostSessionAuthority::Work,
                        named.claim.claim_id,
                        named.claim.fence,
                        "workspace-B",
                        9,
                        at(8),
                        NamedRootBindingKind::Ended,
                        Some(crate::domain::NamedRootEndReason::ExplicitClear),
                        &mut actor("runner"),
                        "end-B-9",
                        at(11),
                    )
                    .expect("the naming session ends B");
            }
            "release" => {
                let item = named
                    .fixture
                    .store
                    .get_work_item(named.work.work_id)
                    .expect("item");
                named
                    .fixture
                    .store
                    .release_work(
                        &crate::domain::ReleaseWorkRequest {
                            work_id: item.work_id,
                            run_id: named.claim.run_id,
                            expected_work_revision: item.revision,
                            holder: named.claim.holder.clone(),
                            claim_id: named.claim.claim_id,
                            claim_fence: named.claim.fence,
                            reason: "stepping away".into(),
                            waiver_reason: None,
                            actor: actor("runner"),
                            idempotency_key: "release-runner".into(),
                            released_at: at(11),
                        },
                        &DevelopmentNoopRedactor,
                    )
                    .expect("release");
            }
            _ => {
                let (work, claim) = (named.work.clone(), named.claim.clone());
                name_root(&mut named.fixture.store, &work, &claim, &named.host, 10, 11);
            }
        }
        assert_eq!(
            status(&named),
            Some(AcceptanceStaleReason::Mutation),
            "{change}"
        );
    }
}

/// Under a named root an evaluation cannot judge another workspace. A
/// declared revision other than the root's newest sighting may still be the
/// one the host is about to report, but a bound pass must cite a check that
/// ran on the revision it declared, so declaring an older one refuses.
#[test]
fn an_evaluation_under_a_named_root_judges_only_that_root_as_it_stands() {
    let mut named = named_evaluation();
    let cut_now = |named: &NamedEvaluation| cut(&named.fixture.store, &named.work);
    let cut_a = cut_now(&named);
    let snapshot = test_database_shape_snapshot(&named.fixture.store.connection).unwrap();
    let foreign = typed_cause(
        evaluate_declared(
            &mut named,
            cut_a,
            "workspace-A",
            "revision-B",
            "declares-A",
            10,
        ),
        Typed::Root(
            EvaluationRootMismatch::DeclaredWorkspaceMismatch,
            Remedy::EvaluateNamedRoot,
        ),
    );
    assert_eq!(
        test_database_shape_snapshot(&named.fixture.store.connection).unwrap(),
        snapshot
    );
    assert!(
        foreign.contains("declares a workspace other than the claim's named source root"),
        "{foreign}"
    );
    let cut_b = cut_now(&named);
    let behind = refusal(evaluate_declared(
        &mut named,
        cut_b,
        "workspace-B",
        "revision-older",
        "older-revision",
        11,
    ));
    assert!(
        behind.contains("ran on source revision revision-B, not the revision revision-older"),
        "{behind}"
    );
}

/// An evaluation cut under one named root cannot be recorded once the claim
/// has named another: its basis moved.
#[test]
fn an_evaluation_cut_before_a_rename_is_refused_as_moved() {
    let mut named = named_evaluation();
    let cut_before = cut(&named.fixture.store, &named.work);
    let (work, claim) = (named.work.clone(), named.claim.clone());
    name_root(&mut named.fixture.store, &work, &claim, &named.host, 10, 10);
    let moved = evaluate_declared(
        &mut named,
        cut_before,
        "workspace-B",
        "revision-B",
        "cut-before-rename",
        11,
    );
    assert!(
        matches!(
            &moved,
            Err(StoreError::AcceptanceEvaluationBasisMoved { reason, .. })
                if reason.contains("named source root changed after the evaluated cut")
        ),
        "{moved:?}"
    );
}

/// A work item with criterion 1 bound to a test, its claim as the binding
/// left it, and a host session bound to that claim.
fn bound_host() -> (Fixture, WorkItem, WorkClaim, HostSession) {
    let mut fixture = fixture("project-a");
    let claim = fixture.claim.clone();
    let work = revise(
        &mut fixture.store,
        &fixture.work,
        &claim,
        WorkRevisionPatch {
            acceptance: Some(vec!["run tests".into()]),
            acceptance_bindings: Some(vec![AcceptanceBinding {
                criterion: 1,
                requirement: VerificationRequirement {
                    check_kind: VerificationKind::Test,
                    check_fingerprint: None,
                },
            }]),
            ..empty_patch()
        },
        "bind-test",
        5,
    )
    .expect("bind criterion");
    let claim = crate::storage::work::query::load_work_claim_optional(
        &fixture.store.connection,
        claim.run_id,
    )
    .expect("claim read")
    .expect("the claim is held");
    let host = HostSession::bind(&mut fixture.store, &work, &claim, 6);
    (fixture, work, claim, host)
}

/// A quiet move inside the root after its newest change: the host reports a
/// change in B at R1, then a quiet sighting of B at R2. The root's newest
/// sighting decides what a check must carry, so a check at R2 satisfies the
/// change's obligation and the bound criterion, and the work completes.
#[test]
fn a_check_after_a_quiet_move_inside_the_root_satisfies_and_completes() {
    let (mut fixture, work, claim, mut host) = bound_host();
    let store = &mut fixture.store;
    host_binds(
        store,
        &host,
        &claim,
        "workspace-B",
        9,
        NamedRootBindingKind::Bound,
        30,
        "name-B",
        30,
    )
    .expect("host names B");
    host.basis = workspace("workspace-B", "R1", Some(9));
    host.install_checks(store, true, None, 40);
    observe_basis(
        &mut host,
        store,
        workspace("workspace-B", "R2", Some(9)),
        false,
        50,
    )
    .expect("the host observation records");
    host.basis = workspace("workspace-B", "R2", Some(9));
    let check = host.install_checks(
        store,
        false,
        Some((VerificationKind::Test, ExecutionOutcome::Succeeded)),
        60,
    )[0]
    .clone();
    let records = store
        .work_run_obligations(claim.run_id)
        .expect("obligations");
    assert_eq!(records.len(), 2, "the bound criterion and the R1 change");
    for record in &records {
        assert!(
            matches!(
                record.resolution.as_ref().map(|event| &event.resolution),
                Some(WorkObligationResolution::Satisfied { evidence, .. }) if evidence == &check
            ),
            "{record:?}"
        );
    }
    checkpoint_then_complete(
        store,
        &work,
        &claim,
        "runner",
        std::slice::from_ref(&check),
        true,
        None,
        "complete",
        70,
    )
    .expect("the R2 check completes the work");
    let report = store.verify_all().expect("doctor");
    assert!(report.is_healthy(), "{report:?}");
}

/// Under a named root a report is compared within its own workspace. A host
/// that re-reports workspace A's unchanged revision as a change after the
/// binding, as a restarted host with no baseline would, is read as a repeat:
/// it opens no post-binding obligation, and the work still completes with
/// the earlier A change displaced.
#[test]
fn a_repeated_foreign_report_under_a_named_root_is_no_change() {
    let (mut fixture, work, claim, mut host) = bound_host();
    let store = &mut fixture.store;
    host.basis = workspace("workspace-A", "A1", None);
    host.install_checks(store, true, None, 10);
    host_binds(
        store,
        &host,
        &claim,
        "workspace-B",
        9,
        NamedRootBindingKind::Bound,
        20,
        "name-B",
        20,
    )
    .expect("host names B");
    observe_basis(
        &mut host,
        store,
        workspace("workspace-A", "A1", Some(9)),
        true,
        30,
    )
    .expect("the host observation records");
    assert_eq!(
        store
            .work_run_obligations(claim.run_id)
            .expect("obligations")
            .len(),
        2,
        "the bound criterion and the first A change only"
    );
    host.basis = workspace("workspace-B", "R_b", Some(9));
    let check = host.install_checks(
        store,
        false,
        Some((VerificationKind::Test, ExecutionOutcome::Succeeded)),
        40,
    )[0]
    .clone();
    let seal = checkpoint_then_complete(
        store,
        &work,
        &claim,
        "runner",
        std::slice::from_ref(&check),
        true,
        None,
        "complete",
        50,
    )
    .expect("the repeat does not block completion");
    assert_eq!(seal.foreign_workspace_changes.len(), 1);
}

/// A root the host has named but not yet sighted anchors no evaluation: its
/// first sighting could show any source. Once the host has sighted the root,
/// an evaluation that declares no source judges that sighting.
#[test]
fn an_evaluation_waits_for_the_named_root_first_sighting() {
    let mut fixture = fixture("project-a");
    enable(
        &mut fixture.store,
        &[Mode::SameSession],
        MechanicalBasis::Asserted,
        false,
        "enable-evaluation",
        5,
    );
    let (work, claim, note) = (
        fixture.work.clone(),
        fixture.claim.clone(),
        fixture.evidence.clone(),
    );
    let host = open_work_host(&mut fixture.store, "runner", at(8));
    name_root(&mut fixture.store, &work, &claim, &host, 9, 8);
    let judge = |store: &SqliteStore, key: &str, second: i64| {
        let mut input = request(
            &work,
            cut(store, &work),
            "runner",
            Mode::SameSession,
            vec![verdict(
                1,
                AcceptanceVerdict::Pass,
                AcceptanceBasis::Judgment,
                std::slice::from_ref(&note),
            )],
            second,
        );
        input.attempt_key = Some(key.into());
        input
    };
    // B71: a declaration does not supply the initial host sighting.
    for declaration in [
        None,
        Some(AcceptanceSourceBasis::legacy(
            Some("workspace-B".into()),
            "revision-B".into(),
        )),
    ] {
        let mut before = judge(&fixture.store, "before-sighting", 10);
        before.source_basis = declaration.clone();
        let snapshot = test_database_shape_snapshot(&fixture.store.connection).expect("snapshot");
        let (unsighted, cause) = admission::typed_refusal(record(&mut fixture.store, &before));
        assert_eq!(
            unsighted,
            "the named root has no sighting yet; capture that root, then evaluate it"
        );
        let AcceptanceEvaluationAdmissionCause::SourceRoot(cause) = cause else {
            panic!("root family");
        };
        assert_eq!(cause.mismatch, EvaluationRootMismatch::NoInitialSighting);
        assert_eq!(cause.workspace_id, "workspace-B");
        assert_eq!(cause.evaluated_cut, before.evaluated_through);
        assert_eq!(
            cause.declared_revision,
            declaration.and_then(|basis| basis.legacy_fingerprint().map(str::to_owned))
        );
        assert!(cause.reported_revision.is_none());
        assert_eq!(
            cause.remedy,
            crate::domain::EvaluationAdmissionRemedy::CaptureRootAndEvaluate
        );
        assert_eq!(
            test_database_shape_snapshot(&fixture.store.connection).expect("snapshot"),
            snapshot
        );
    }
    host_verification_from_basis(
        &mut fixture.store,
        &work,
        &claim,
        "runner",
        "sighting-B",
        VerificationKind::Test,
        VerificationResult::Passed,
        11,
        source("workspace-B", 9),
    );
    let after = judge(&fixture.store, "after-sighting", 12);
    record(&mut fixture.store, &after).expect("the sighted root anchors the evaluation");
    let report = fixture.store.verify_all().expect("doctor");
    assert!(report.is_healthy(), "{report:?}");
}

/// Under a named root a cited check must have been produced in the root too:
/// a verification recorded in B whose producing observation ran in workspace
/// A does not carry a bound criterion, though a consistent check in B does.
#[test]
fn a_citation_whose_producer_ran_outside_the_root_is_refused() {
    let mut named = named_evaluation();
    let (work, claim) = (named.work.clone(), named.claim.clone());
    let transaction = named
        .fixture
        .store
        .connection
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .expect("checkpoint transaction");
    let producer = host_check_producer(
        &transaction,
        &work,
        &claim,
        "runner",
        "producer-in-A",
        10,
        source("workspace-A", 9),
    );
    let contradicted = host_verification_of_producer(
        &transaction,
        &work,
        &claim,
        "runner",
        "producer-in-A",
        10,
        10,
        source("workspace-B", 9),
        producer,
    );
    transaction.commit().expect("commit the contradicted check");
    let refused = refusal(evaluate_check(
        &mut named.fixture.store,
        &work,
        &contradicted,
        "contradicted",
        11,
    ));
    let candidates = refused
        .strip_prefix("Citable verification records: ")
        .expect("discovery preserves the source refusal")
        .split(';')
        .next()
        .expect("candidate prefix");
    assert!(!candidates.contains(contradicted.as_str()), "{refused}");
    assert!(candidates.contains(named.current.as_str()), "{refused}");
    assert!(
        refused.contains(
            "its producer observation ran in workspace workspace-A, not in the named root's workspace workspace-B"
        ),
        "{refused}"
    );
    let current = named.current.clone();
    evaluate_check(&mut named.fixture.store, &work, &current, "consistent", 12)
        .expect("the consistent B check records");
}

/// The claim named B under generation 9 and a check ran there. The claim was
/// then released, taken again and B named again under generation 10. Citing
/// the earlier check is refused naming both generations, though its
/// workspace and revision are those the evaluation judged.
#[test]
fn a_check_from_an_earlier_naming_is_refused_naming_both_generations() {
    let mut named = named_evaluation();
    let (work, claim) = (named.work.clone(), named.claim.clone());
    let earlier = named.current.clone();
    release_runner(&mut named.fixture, &work, &claim, 10);
    let item = named
        .fixture
        .store
        .get_work_item(work.work_id)
        .expect("item");
    let reclaimed = super::claim(
        &mut named.fixture.store,
        &item,
        "runner",
        "reclaim",
        11,
        3_600,
    );
    name_root(
        &mut named.fixture.store,
        &item,
        &reclaimed,
        &named.host,
        10,
        12,
    );
    // The renamed root's own check is its newest sighting, at the revision
    // the earlier check carries.
    host_verification_from_basis(
        &mut named.fixture.store,
        &item,
        &reclaimed,
        "runner",
        "test-renamed",
        VerificationKind::Test,
        VerificationResult::Passed,
        13,
        source("workspace-B", 10),
    );
    let (refused, cause) = super::admission::typed_refusal(evaluate_check(
        &mut named.fixture.store,
        &item,
        &earlier,
        "earlier-naming",
        14,
    ));
    assert!(
        refused.contains(
            "ran on the judged revision revision-B, but it ran under root naming generation 9, not the current naming generation 10"
        ),
        "{refused}"
    );
    assert!(!refused.contains("not the workspace"), "{refused}");
    // A host reads the same typed cause as for any other source mismatch.
    let AcceptanceEvaluationAdmissionCause::Citation(cause) = cause else {
        panic!("citation family: {cause:?}");
    };
    assert_eq!(cause.mismatch, EvaluationCitationMismatch::WrongSource);
    assert_eq!(cause.criterion, 1);
    assert_eq!(cause.citation, earlier.as_str());
    assert_eq!(cause.checked_revision.as_deref(), Some("revision-B"));
    assert_eq!(cause.judged_revision.as_deref(), Some("revision-B"));
    assert_eq!(
        cause.remedy,
        crate::domain::EvaluationAdmissionRemedy::RunCurrentCheckAndEvaluate
    );
}

/// Under the current naming's generation and workspace, a check, or the
/// observation that produced it, recorded before the naming does not follow
/// it: the refusal names both run positions.
#[test]
fn a_check_or_producer_recorded_before_the_naming_names_both_positions() {
    let mut named = named_evaluation();
    let (work, claim) = (named.work.clone(), named.claim.clone());
    release_runner(&mut named.fixture, &work, &claim, 10);
    let item = named
        .fixture
        .store
        .get_work_item(work.work_id)
        .expect("item");
    let reclaimed = super::claim(
        &mut named.fixture.store,
        &item,
        "runner",
        "reclaim",
        11,
        3_600,
    );
    // Both carry generation 10 before the claim names it.
    let early_check = host_verification_from_basis(
        &mut named.fixture.store,
        &item,
        &reclaimed,
        "runner",
        "test-early",
        VerificationKind::Test,
        VerificationResult::Passed,
        12,
        source("workspace-B", 10),
    );
    let transaction = named
        .fixture
        .store
        .connection
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .expect("producer transaction");
    let early_producer = host_check_producer(
        &transaction,
        &item,
        &reclaimed,
        "runner",
        "early-producer",
        12,
        source("workspace-B", 10),
    );
    transaction.commit().expect("commit the early producer");
    name_root(
        &mut named.fixture.store,
        &item,
        &reclaimed,
        &named.host,
        10,
        13,
    );
    let transaction = named
        .fixture
        .store
        .connection
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .expect("verification transaction");
    let late_check = host_verification_of_producer(
        &transaction,
        &item,
        &reclaimed,
        "runner",
        "early-producer",
        14,
        14,
        source("workspace-B", 10),
        early_producer.clone(),
    );
    transaction.commit().expect("commit the late check");
    // The positions the refusal must name, read from the run feed as the
    // refusal reads them.
    let connection = &named.fixture.store.connection;
    let position = |id: &ObjectId| {
        super::super::citation_position(connection, reclaimed.run_id, id)
            .expect("position")
            .expect("on the run")
    };
    let naming = super::super::source::named_root_at_on(connection, reclaimed.run_id, i64::MAX)
        .expect("root")
        .expect("named")
        .position;
    let (check_at, producer_at) = (position(&early_check), position(&early_producer));
    assert!(check_at < naming && producer_at < naming);
    for (check, key, names) in [
        (
            &early_check,
            "early-check",
            format!(
                "it was recorded at run position {check_at}, before the current root naming at run position {naming}"
            ),
        ),
        (
            &late_check,
            "early-producer",
            format!(
                "its producer observation was recorded at run position {producer_at}, before the current root naming at run position {naming}"
            ),
        ),
    ] {
        let refused = refusal(evaluate_check(
            &mut named.fixture.store,
            &item,
            check,
            key,
            20,
        ));
        let candidates = refused
            .strip_prefix("Citable verification records: ")
            .expect("discovery preserves the naming refusal")
            .split(';')
            .next()
            .expect("candidate prefix");
        assert!(!candidates.contains(check.as_str()), "{refused}");
        assert!(refused.contains(&names), "{key}: {refused}");
        assert!(!refused.contains("not the workspace"), "{key}: {refused}");
    }
}

/// B68: under a named root, a failing evaluation stands through a report of
/// a change in another workspace, which cannot claim the named source moved;
/// a change inside the root is new evidence.
#[test]
fn a_foreign_report_under_a_named_root_does_not_unlock_a_failure() {
    let mut fixture = fixture("project-reroll-root");
    let (work, claim) = (fixture.work.clone(), fixture.claim.clone());
    let store = &mut fixture.store;
    // The policy first: a later policy change would end the host's turn.
    enable(
        store,
        &[Mode::SameSession],
        MechanicalBasis::Asserted,
        false,
        "enable-reroll",
        5,
    );
    let mut host = HostSession::bind(store, &work, &claim, 6);
    host_binds(
        store,
        &host,
        &claim,
        "workspace-B",
        9,
        NamedRootBindingKind::Bound,
        20,
        "name-B",
        20,
    )
    .expect("host names B");
    host.basis = workspace("workspace-B", "R1", Some(9));
    host.install_checks(store, true, None, 30);
    let fail = |store: &mut SqliteStore, key: &str, second: i64| {
        let mut input = request(
            &work,
            cut(store, &work),
            "runner",
            Mode::SameSession,
            vec![verdict(
                1,
                AcceptanceVerdict::Fail,
                AcceptanceBasis::Judgment,
                &[],
            )],
            second,
        );
        input.attempt_key = Some(key.into());
        record(store, &input)
    };
    fail(store, "fail", 40).expect("the failing evaluation");
    // Workspace A has no earlier change, so the report keeps its change flag.
    observe_basis(
        &mut host,
        store,
        workspace("workspace-A", "A1", None),
        true,
        50,
    )
    .expect("a foreign report");
    let refused = fail(store, "after-foreign", 60);
    assert!(
        matches!(
            &refused,
            Err(StoreError::AcceptanceEvaluationAdmissionRefused { reason, cause, .. })
                if reason.contains("nothing that could change it was recorded")
                    && matches!(**cause, AcceptanceEvaluationAdmissionCause::Reroll(_))
        ),
        "{refused:?}"
    );
    host.basis = workspace("workspace-B", "R2", Some(9));
    host.install_checks(store, true, None, 70);
    fail(store, "after-change", 80).expect("a change inside the named root is new evidence");
}

/// A named-root claim whose root was last sighted, changed and tested, at
/// `R1`, with an evaluated same-session policy and obligation rules on.
fn sighted_root(name: &str) -> (Fixture<()>, WorkItem, WorkClaim, HostSession) {
    let mut fixture = in_memory_fixture(name);
    let (work, claim) = (fixture.work.clone(), fixture.claim.clone());
    let store = &mut fixture.store;
    enable(
        store,
        &[Mode::SameSession],
        MechanicalBasis::Asserted,
        false,
        "enable",
        5,
    );
    let mut host = HostSession::bind(store, &work, &claim, 6);
    host_binds(
        store,
        &host,
        &claim,
        "workspace-B",
        9,
        NamedRootBindingKind::Bound,
        20,
        "name-B",
        20,
    )
    .expect("host names B");
    host.basis = workspace("workspace-B", "R1", Some(9));
    host.install_checks(
        store,
        true,
        Some((VerificationKind::Test, ExecutionOutcome::Succeeded)),
        30,
    );
    (fixture, work, claim, host)
}

fn declared_pass(
    work: &WorkItem,
    note: &ObjectId,
    through: i64,
    revision: &str,
    key: &str,
    second: i64,
) -> RecordAcceptanceEvaluationRequest {
    let mut input = request(
        work,
        through,
        "runner",
        Mode::SameSession,
        vec![verdict(
            1,
            AcceptanceVerdict::Pass,
            AcceptanceBasis::Judgment,
            std::slice::from_ref(note),
        )],
        second,
    );
    input.source_basis = Some(AcceptanceSourceBasis::legacy(None, revision.into()));
    input.attempt_key = Some(key.into());
    input
}

fn stale_reason(store: &SqliteStore, work: &WorkItem) -> Option<AcceptanceStaleReason> {
    store
        .acceptance_evaluation_status(work.work_id)
        .expect("status read")
        .expect("an evaluation")
        .stale
}

/// B77: under a named root sighted at R1, the requesting turn changes the
/// source to R2 and asks. The evaluator declares R2 before the host reports
/// it: the evaluation records but completion waits (stale source) until the
/// host sights the root at R2, then seals. A declaration the root's newest
/// sighting after the cut contradicts still refuses.
#[test]
fn a_declared_revision_the_root_is_about_to_report_records_and_seals_once_sighted() {
    let (mut fixture, work, claim, mut host) = sighted_root("project-root-ahead");
    let note = fixture.evidence.clone();
    let store = &mut fixture.store;
    let started_at = cut(store, &work);
    let recorded = record(
        store,
        &declared_pass(&work, &note, started_at, "R2", "ahead", 40),
    )
    .expect("a declaration the host has not reported yet records");
    assert_eq!(
        stale_reason(store, &work),
        Some(AcceptanceStaleReason::Source)
    );
    let shown = store
        .acceptance_evaluation_status(work.work_id)
        .unwrap()
        .unwrap();
    let source = shown.source_recovery.unwrap();
    assert_eq!(source.evaluation, recorded.evaluation);
    assert_eq!(
        source.mismatch,
        crate::AcceptanceSourceMismatch::UnconfirmedDeclaration
    );
    assert_eq!(
        source.remedy,
        crate::AcceptanceSourceRemedy::EndTurnReadAndRetry
    );
    assert_eq!(source.declared_revision.as_deref(), Some("R2"));
    assert_eq!(source.reported_revision.as_deref(), Some("R1"));
    let blocked = complete_evaluated(
        store,
        &work,
        &claim,
        "runner",
        &note,
        None,
        "await-report",
        45,
    );
    let error = blocked.expect_err("the snapshot does not confirm the declaration");
    assert_eq!(
        error.to_string(),
        format!(
            "completion for work {:?} requires recovery: AcceptanceEvaluationStale {{ reason: Source }}",
            work.work_id
        )
    );
    let StoreError::WorkCompletionRecoveryRequired { context, .. } = &error else {
        panic!("{error:?}")
    };
    assert_eq!(context.source.as_deref(), Some(source.as_ref()));
    let raw = crate::store_error_value(&error);
    assert_eq!(
        raw["error"]["details"]["cause"],
        serde_json::json!({"kind":"acceptance_evaluation_stale", "reason":"source"})
    );
    assert_eq!(
        raw["error"]["details"]["source"]["mismatch"],
        "unconfirmed_declaration"
    );
    // The requesting turn's report: the change to R2 and its passed test.
    host.basis = workspace("workspace-B", "R2", Some(9));
    host.install_checks(
        store,
        true,
        Some((VerificationKind::Test, ExecutionOutcome::Succeeded)),
        50,
    );
    assert_eq!(stale_reason(store, &work), None);
    // Now the root's newest sighting after the cut is R2: another
    // declaration on that cut is contradicted, and the reported change to
    // R2 voids it first.
    let contradicted = refusal(record(
        store,
        &declared_pass(&work, &note, started_at, "R3", "contradicted", 55),
    ));
    assert!(
        contradicted.contains("the evaluation is void"),
        "{contradicted}"
    );
    let seal = complete_evaluated(store, &work, &claim, "runner", &note, None, "complete", 60)
        .expect("done seals once the host sighted the declared revision");
    assert_eq!(seal.acceptance_evaluation, Some(recorded.evaluation));
    let report = store.verify_all().expect("doctor");
    assert!(report.is_healthy(), "{report:?}");
}

/// B78: a declared revision the host never sights blocks completion; a later
/// evaluation of the revision the host reports replaces it and seals.
#[test]
fn a_declared_revision_the_root_never_reports_blocks_until_evaluated_again() {
    let (mut fixture, work, claim, _host) = sighted_root("project-root-never");
    let note = fixture.evidence.clone();
    let store = &mut fixture.store;
    let started_at = cut(store, &work);
    record(
        store,
        &declared_pass(&work, &note, started_at, "R9", "never", 40),
    )
    .expect("the declaration records");
    assert_eq!(
        stale_reason(store, &work),
        Some(AcceptanceStaleReason::Source)
    );
    let source = store
        .acceptance_evaluation_status(work.work_id)
        .unwrap()
        .unwrap()
        .source_recovery
        .unwrap();
    assert_eq!(
        source.mismatch,
        crate::AcceptanceSourceMismatch::UnconfirmedDeclaration
    );
    assert_eq!(
        source.remedy,
        crate::AcceptanceSourceRemedy::EndTurnReadAndRetry
    );
    assert_eq!(source.declared_revision.as_deref(), Some("R9"));
    assert_eq!(source.reported_revision.as_deref(), Some("R1"));
    let blocked = complete_evaluated(store, &work, &claim, "runner", &note, None, "blocked", 45);
    assert!(
        matches!(
            recovery_cause(blocked),
            WorkCompletionRecoveryCause::AcceptanceEvaluationStale {
                reason: AcceptanceStaleReason::Source
            }
        ),
        "completion waits for the host to sight the declared revision"
    );
    let replaced = record(
        store,
        &declared_pass(&work, &note, cut(store, &work), "R1", "reported", 50),
    )
    .expect("an evaluation of the reported revision replaces it");
    let seal = complete_evaluated(store, &work, &claim, "runner", &note, None, "complete", 55)
        .expect("done seals on the replacement");
    assert_eq!(seal.acceptance_evaluation, Some(replaced.evaluation));
}

/// B79: under a named root the evaluator submits after the requesting turn's
/// report sighted the root at the declared revision, on its earlier cut: it
/// records, is fresh and seals. A passed check on that revision reported
/// from another workspace, outside the root, still leaves an evaluation
/// stale.
#[test]
fn a_late_declaration_under_a_named_root_records_and_an_off_root_check_still_counts() {
    let (mut fixture, work, claim, mut host) = sighted_root("project-root-late");
    let note = fixture.evidence.clone();
    let store = &mut fixture.store;
    let started_at = cut(store, &work);
    host.basis = workspace("workspace-B", "R2", Some(9));
    host.install_checks(
        store,
        true,
        Some((VerificationKind::Test, ExecutionOutcome::Succeeded)),
        40,
    );
    let recorded = record(
        store,
        &declared_pass(&work, &note, started_at, "R2", "late", 50),
    )
    .expect("a late declaration the root's report confirms records");
    assert_eq!(stale_reason(store, &work), None);
    let seal = complete_evaluated(store, &work, &claim, "runner", &note, None, "complete", 60)
        .expect("done seals");
    assert_eq!(seal.acceptance_evaluation, Some(recorded.evaluation));

    // Off the root: the same revision, checked in another workspace.
    let (mut fixture, work, _claim, mut host) = sighted_root("project-root-off");
    let note = fixture.evidence.clone();
    let store = &mut fixture.store;
    record(
        store,
        &declared_pass(&work, &note, cut(store, &work), "R1", "on-root", 40),
    )
    .expect("the evaluation of the root's revision records");
    host.basis = workspace("workspace-A", "R1", None);
    host.install_checks(
        store,
        false,
        Some((VerificationKind::Test, ExecutionOutcome::Succeeded)),
        50,
    );
    assert_eq!(
        stale_reason(store, &work),
        Some(AcceptanceStaleReason::Mutation)
    );
}

/// A judged source the named root does not confirm selects the same remedy
/// as a declared foreign workspace. Admission refuses a sighting after the
/// cut as a moved basis first, so no recorded history reaches this refusal;
/// its mapping is pinned on the root the claim named.
#[test]
fn a_judged_source_mismatch_selects_the_named_root_remedy() {
    let named = named_evaluation();
    let store = &named.fixture.store;
    let through = cut(store, &named.work);
    let root = super::super::named_root_at_on(&store.connection, named.claim.run_id, through)
        .expect("read the named root")
        .expect("the claim names a root");
    let refusal = super::super::admission::root_refusal(
        named.work.work_id,
        &root,
        through,
        EvaluationRootMismatch::JudgedSourceMismatch,
        None,
        Some("revision-B".into()),
        "the evaluated source does not match the named root's newest sighting",
    );
    typed_cause(
        Err(refusal),
        Typed::Root(
            EvaluationRootMismatch::JudgedSourceMismatch,
            Remedy::EvaluateNamedRoot,
        ),
    );
}

/// Under a named root an evaluation that declares only a revision still
/// judges the root's workspace, so a check of that revision in another
/// workspace is refused as another source, naming both workspaces.
#[test]
fn a_check_outside_the_root_s_workspace_names_both_workspaces() {
    let mut named = named_evaluation();
    let (work, claim) = (named.work.clone(), named.claim.clone());
    let foreign = host_verification_from_basis(
        &mut named.fixture.store,
        &work,
        &claim,
        "runner",
        "test-foreign",
        VerificationKind::Test,
        VerificationResult::Passed,
        10,
        source("workspace-A", 9),
    );
    let mut input = request(
        &work,
        cut(&named.fixture.store, &work),
        "runner",
        Mode::SameSession,
        vec![verdict(
            1,
            AcceptanceVerdict::Pass,
            AcceptanceBasis::Observed,
            std::slice::from_ref(&foreign),
        )],
        11,
    );
    input.source_basis = Some(AcceptanceSourceBasis::legacy(None, "revision-B".into()));
    input.attempt_key = Some("revision-only".into());
    let refused = refusal(record(&mut named.fixture.store, &input));
    assert!(
        refused.contains("ran in workspace workspace-A, not the workspace workspace-B"),
        "{refused}"
    );
}

/// A check whose producer observation carries no source basis cannot be
/// placed under the current naming, and the refusal says so.
#[test]
fn a_check_whose_producer_has_no_source_basis_says_so() {
    use crate::domain::{ControlWorkBinding, EffectClass, ExecutionObservation, ExecutionOutcome};
    let mut named = named_evaluation();
    let (work, claim) = (named.work.clone(), named.claim.clone());
    let transaction = named
        .fixture
        .store
        .connection
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .expect("checkpoint transaction");
    let run = crate::storage::work::load_work_run(&transaction, claim.run_id).expect("run");
    let mut run_actor = actor("runner");
    run_actor.run_id = Some(run.run_id.0.to_string());
    let producer = crate::storage::work::completion::append_control_execution_observation_on(
        &transaction,
        &ExecutionObservation {
            schema_version: crate::domain::SCHEMA_VERSION,
            project_id: work.project_id.clone(),
            binding: ControlWorkBinding {
                root_execution_id: run.root_execution_id,
                work_id: work.work_id,
                run_id: run.run_id,
                work_revision: claim.accepted_work_revision,
                claim_id: claim.claim_id,
                claim_fence: claim.fence,
            },
            session_id: crate::domain::SessionId("runner".into()),
            grant_id: "grant-unsourced".into(),
            observation_id: "check-unsourced".into(),
            action_fingerprint: check_fingerprint("unsourced"),
            effect: EffectClass::Observe,
            outcome: ExecutionOutcome::Succeeded,
            source_changed: false,
            reported_source_change: None,
            obligation_rule_set: active_rule_set_id(&transaction),
            source_basis: None,
            observed_at: Some(at(10)),
            actor: run_actor,
            recorded_at: at(10),
        },
    )
    .expect("an unsourced producer");
    let check = host_verification_of_producer(
        &transaction,
        &work,
        &claim,
        "runner",
        "unsourced",
        10,
        10,
        source("workspace-B", 9),
        producer,
    );
    transaction.commit().expect("commit the check");
    let refused = refusal(evaluate_check(
        &mut named.fixture.store,
        &work,
        &check,
        "unsourced",
        11,
    ));
    let candidates = refused
        .strip_prefix("Citable verification records: ")
        .expect("discovery preserves the unsourced-producer refusal")
        .split(';')
        .next()
        .expect("candidate prefix");
    assert!(!candidates.contains(check.as_str()), "{refused}");
    assert!(candidates.contains(named.current.as_str()), "{refused}");
    assert!(
        refused.contains(
            "its producer observation carries no source basis to place under the current root naming"
        ),
        "{refused}"
    );
}
