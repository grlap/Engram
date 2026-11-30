use super::*;
use crate::storage::test_database_shape_snapshot;
use crate::storage::work::task_sync::evidence::test_support::{
    capture_feeds_roundtrip, capture_roundtrip, dependency_refusals,
};
use crate::task_sync::evidence::{EvidenceError, inventory};

fn original<'a>(packs: &'a [EvidencePack], id: &ObjectId) -> &'a RecordEnvelope {
    packs
        .iter()
        .flat_map(EvidencePack::records)
        .find(|record| record.object_id() == id)
        .unwrap()
}

fn retain_original_context(data: &mut Selected) {
    retain_context(&data.origin, &mut data.target, &data.verification.origin);
}

pub(super) fn retain_context(producer: &Fixture, target: &mut Fixture, origin: &ObjectId) {
    // The selected-use fixture packs feed witnesses, but not every transitive
    // context object. Onward native capture requires that complete inventory.
    let mut pending = target
        .store
        .connection
        .prepare(
            "SELECT DISTINCT member.object_id
             FROM work_task_sync_evidence_members member
             JOIN work_task_sync_evidence_packs pack ON pack.pack_id=member.pack_id
             WHERE pack.project_id=?1 AND member.origin_id=?2",
        )
        .unwrap()
        .query_map([project().0.as_str(), origin.as_str()], |row| {
            row.get::<_, String>(0)
        })
        .unwrap()
        .map(|row| ObjectId::from_stored(row.unwrap()).unwrap())
        .collect::<Vec<_>>();
    let mut records = std::collections::BTreeMap::new();
    while let Some(id) = pending.pop() {
        if records.contains_key(&id) {
            continue;
        }
        let (kind, bytes) = object_on(&target.store.connection, &id)
            .unwrap()
            .or_else(|| object_on(&producer.store.connection, &id).unwrap())
            .unwrap_or_else(|| panic!("original producer context is missing: {id}"));
        let record =
            RecordEnvelope::from_canonical(origin.clone(), id.clone(), &kind, bytes).unwrap();
        pending.extend(
            inventory::dependencies(&record)
                .unwrap()
                .into_iter()
                .map(|dependency| dependency.object_id),
        );
        records.insert(id, record);
    }
    let complete = pack(origin, records.into_values().collect());
    inventory::plan_batch(std::slice::from_ref(&complete), |_| Ok(None)).unwrap();
    retain(&mut target.store, &complete);
}

fn kind_refusal(
    packs: &[EvidencePack],
    changed: &RecordEnvelope,
    body: &impl serde::Serialize,
    dependency: &ObjectId,
) {
    let replacement = RecordEnvelope::from_canonical(
        changed.origin().clone(),
        changed.object_id().clone(),
        changed.kind().as_str(),
        serde_json_canonicalizer::to_vec(body).unwrap(),
    )
    .unwrap();
    let altered = packs
        .iter()
        .map(|pack| {
            EvidencePack::prepare(
                ObjectId::mint(),
                pack.project_id().clone(),
                pack.publishing_origin().clone(),
                pack.records()
                    .iter()
                    .map(|record| {
                        if record.object_id() == changed.object_id() {
                            replacement.clone()
                        } else {
                            record.clone()
                        }
                    })
                    .collect(),
            )
            .unwrap()
        })
        .collect::<Vec<_>>();
    let mut destination = SqliteStore::open_in_memory().unwrap();
    let before = test_database_shape_snapshot(&destination.connection).unwrap();
    // Incoming publication plans the complete typed inventory before retention.
    let result = inventory::plan_batch(&altered, |_| Ok(None)).and_then(|_| {
        let admissions = altered.iter().map(|_| ObjectId::mint()).collect::<Vec<_>>();
        destination
            .retain_evidence_batch(
                &project(),
                &altered.iter().zip(&admissions).collect::<Vec<_>>(),
            )
            .map_err(|_| EvidenceError::InvalidPack("unexpected retention failure"))
    });
    assert!(
        matches!(result, Err(EvidenceError::Dependency { ref object, problem: "required original kind differs" }) if object == dependency),
        "{result:?}"
    );
    assert_eq!(
        test_database_shape_snapshot(&destination.connection).unwrap(),
        before
    );
}

fn rule_context_refusals(
    packs: &[EvidencePack],
    binding: &crate::storage::WorkObligationRecord,
    resolution: &WorkObligationResolutionEvent,
    consumed: &ConsumptionRequest,
    source: &crate::source::SourceId,
) {
    let stock = packs
        .iter()
        .flat_map(EvidencePack::records)
        .filter(|record| record.kind() == RecordKind::WorkObligation)
        .find_map(|record| {
            let obligation: WorkObligation =
                serde_json::from_slice(record.canonical_bytes()).unwrap();
            crate::control::acceptance_binding_criterion(&obligation.rule)
                .is_none()
                .then_some((record, obligation))
        })
        .unwrap();
    let record = original(packs, &binding.definition_id);
    let mut wrong = binding.obligation.clone();
    wrong.rule = stock.1.rule.clone();
    kind_refusal(packs, record, &wrong, &wrong.triggering_observation);
    let mut wrong = stock.1;
    wrong.rule = binding.obligation.rule.clone();
    kind_refusal(packs, stock.0, &wrong, &wrong.triggering_observation);

    let consumption: crate::task_sync::evidence::consumption::ImportedEvidenceConsumption =
        serde_json::from_slice(original(packs, &consumed.consumption).canonical_bytes()).unwrap();
    let verification = packs
        .iter()
        .flat_map(EvidencePack::records)
        .find(|record| record.kind() == RecordKind::VerificationEvidence)
        .unwrap();
    let mut wrong = resolution.clone();
    wrong.registered_input_decision = Some(RegisteredInputDecision {
        verification: verification.object_id().clone(),
        named_root_binding: consumption.named_root,
        source: RegisteredDecisionSource::SourceId {
            source_id: source.clone(),
        },
        measured_at: at(23),
    });
    kind_refusal(
        packs,
        original(packs, binding.resolution_id.as_ref().unwrap()),
        &wrong,
        &consumed.consumption,
    );
}

#[test]
fn native_obligation_dependencies_preserve_binding_events_and_consumed_proofs() {
    for acceptance in [false, true] {
        let mut data = selected(false);
        retain_original_context(&mut data);
        let decision = if acceptance {
            data.acceptance.decision.clone()
        } else {
            data.verification.decision.clone()
        };
        let consumed = consume(&mut data.target, &decision, acceptance);
        let obligations = data
            .target
            .store
            .work_run_obligations(data.target.binding.run_id)
            .unwrap();
        let binding = obligations
            .iter()
            .find(|record| {
                crate::control::acceptance_binding_criterion(&record.obligation.rule).is_some()
            })
            .unwrap();
        assert_eq!(binding.state, WorkObligationState::Satisfied);
        let resolution = binding.resolution.as_ref().unwrap();
        assert!(resolution.registered_input_decision.is_none());
        assert!(
            matches!(&resolution.resolution, WorkObligationResolution::Satisfied { evidence, .. } if evidence == &consumed.consumption)
        );

        let home = crate::test_support::temp_home().unwrap();
        let database = crate::project_database_path(home.path(), &project());
        std::fs::create_dir_all(database.parent().unwrap()).unwrap();
        data.target
            .store
            .connection
            .execute("VACUUM INTO ?1", [database.to_str().unwrap()])
            .unwrap();
        let mut store = SqliteStore::open(&database).unwrap();
        let packs = capture_roundtrip(
            &mut store,
            &project(),
            data.target.binding.run_id,
            vec![binding.resolution_id.clone().unwrap()],
        );
        assert_eq!(
            original(&packs, &binding.obligation.triggering_observation).kind(),
            RecordKind::WorkEvent
        );
        assert_eq!(
            original(&packs, &consumed.consumption).kind(),
            RecordKind::ImportedConsumption
        );
        assert_eq!(
            original(&packs, &data.verification.original).origin(),
            &data.verification.origin
        );
        assert_ne!(
            original(&packs, &consumed.consumption).origin(),
            &data.verification.origin
        );
        dependency_refusals(&packs, &binding.obligation.triggering_observation);
        dependency_refusals(&packs, &consumed.consumption);
        rule_context_refusals(
            &packs,
            binding,
            resolution,
            &consumed,
            &source(data.root.path()),
        );
        healthy(&data.origin.store);
        healthy(&data.target.store);
    }
}

fn capture_completed_source_change(target: &Fixture, seal: &ObjectId) -> Vec<EvidencePack> {
    // Native capture preserves the original verification's separate origin and
    // the complete dependency closure of its immutable consumption.
    let home = crate::test_support::temp_home().unwrap();
    let database = crate::project_database_path(home.path(), &project());
    std::fs::create_dir_all(database.parent().unwrap()).unwrap();
    target
        .store
        .connection
        .execute("VACUUM INTO ?1", [database.to_str().unwrap()])
        .unwrap();
    let mut store = SqliteStore::open(&database).unwrap();
    let run = target.binding.run_id;
    let root = store.get_work_item(target.binding.work_id).unwrap().root_id;
    // A seal is a linked object. Its Completed event is the native feed member
    // that seeds capture; both run and root history qualify the onward proof.
    let completed: String = store.connection.query_row(
        "SELECT object_id FROM work_feed_entries WHERE feed_kind='run_execution' AND feed_id=?1 ORDER BY position DESC LIMIT 1",
        [run.0.to_string()], |row| row.get(0),
    ).unwrap();
    let packs = capture_feeds_roundtrip(
        &mut store,
        &project(),
        vec![FeedId::RunExecution(run), FeedId::RootWork(root)],
        vec![ObjectId::from_stored(completed).unwrap()],
    );
    assert_eq!(original(&packs, seal).kind(), RecordKind::CompletionSeal);
    packs
}

fn evaluated_seal_context(
    packs: &[EvidencePack],
    seal: &ObjectId,
    evaluation: &ObjectId,
) -> (ObjectId, Vec<ObjectId>, ObjectId) {
    let origin = original(packs, seal).origin().clone();
    let mut witness = None;
    let mut cuts = vec![];
    for record in packs
        .iter()
        .flat_map(EvidencePack::records)
        .filter(|r| r.origin() == &origin)
    {
        match record.kind() {
            RecordKind::OriginFeedCut => cuts.push(record.object_id().clone()),
            RecordKind::GoverningSnapshotWitness => {
                let value: GoverningSnapshotWitness =
                    serde_json::from_slice(record.canonical_bytes()).unwrap();
                if value.basis.evaluation == *evaluation {
                    witness = Some(record.object_id().clone());
                }
            }
            _ => {}
        }
    }
    (
        origin,
        cuts,
        witness.expect("captured evaluated seal has its governing witness"),
    )
}

fn retain_late_conflict(data: &mut Selected, onward: &mut Fixture) {
    retain_producer_conflict(&mut data.origin, &data.verification.origin, onward);
}

fn retain_producer_conflict(producer: &mut Fixture, origin: &ObjectId, onward: &mut Fixture) {
    producer.request.operation_key = "late-onward-source-terminal".into();
    producer.request.completion.result.verdict = RemoteRunVerdict::Fail;
    let conflicting = producer.record(42);
    retain(
        &mut onward.store,
        &pack(
            origin,
            vec![envelope(&producer.store, origin, &conflicting.operation)],
        ),
    );
}

// The evaluation chooses its own registered source witness, independently of
// the verification carrying the criterion at completion.
fn record_evaluation_source_witness(data: &mut Selected) -> ObjectId {
    let target = &mut data.target;
    target.token = target
        .store
        .resume_work_connection(&session(), at(26))
        .unwrap();
    target.binding.work_revision = target
        .store
        .get_work_item(target.binding.work_id)
        .unwrap()
        .revision;
    super::super::super::movement::record_later_check_with_fingerprint(
        target,
        data.root.path(),
        false,
        VerificationKind::Lint,
        ObjectId::from_canonical_bytes(b"cargo clippy"),
    )
    .verifications[0]
        .record_id
        .clone()
}

fn retain_closed_run_conflict(
    producer: &mut Fixture,
    receiver: &mut Fixture,
    origin: &ObjectId,
    check: &ObjectId,
) {
    let receipt = retirement::conflicting_receipt(producer, check, 42);
    assert_eq!(
        receipt.qualification.reason,
        Some(RemoteVerificationReason::AssociationStale)
    );
    retain(
        &mut receiver.store,
        &pack(
            origin,
            vec![envelope(&producer.store, origin, &receipt.operation)],
        ),
    );
    let connection = &receiver.store.connection;
    let (_, _, execution) =
        applicability::candidate_facts_on(connection, &project(), origin, check).unwrap();
    assert!(
        union_on(connection, &execution.unwrap())
            .unwrap()
            .conflicted
    );
}

fn second_citation(data: &mut Selected, observed: bool) -> ObjectId {
    if observed {
        return retirement::fresh_native(data, "runner", 26);
    }
    let item = data
        .target
        .store
        .get_work_item(data.target.binding.work_id)
        .unwrap();
    let claim = data.target.store.claim_fixture(item.work_id);
    data.target
        .store
        .record_work_note(
            &RecordWorkNoteRequest {
                status: false,
                work_id: item.work_id,
                run_id: claim.run_id,
                expected_work_revision: item.revision,
                holder: claim.holder,
                claim_id: claim.claim_id,
                claim_fence: claim.fence,
                summary: "Supporting observation".into(),
                refs: vec![],
                actor: actor("runner"),
                idempotency_key: "supporting-note".into(),
                recorded_at: at(26),
            },
            &DevelopmentNoopRedactor,
        )
        .unwrap()
        .evidence
}

fn qualify_onward_check(onward: &mut Fixture, mut request: ApplicabilityRequest) -> ObjectId {
    request.binding = onward.binding.clone();
    request.decision = ObjectId::mint();
    let actor = onward.local_actor();
    onward
        .store
        .associate_imported_verification(&project(), &session(), &actor, &request, at(39))
        .unwrap();
    request.decision
}

fn qualify_sealed_verification(
    receiver: &mut Fixture,
    origin: &ObjectId,
    cuts: &[ObjectId],
    seal: &CompletionSeal,
    cited: ObjectId,
    criterion: Option<usize>,
) -> ObjectId {
    let mut check = intent(receiver, cited, origin.clone());
    check.criterion = criterion;
    check.origin_cut = cuts
        .iter()
        .find(|id| {
            let (_, bytes) = object_on(&receiver.store.connection, id).unwrap().unwrap();
            let cut: crate::task_sync::evidence::witnesses::OriginFeedCut =
                serde_json::from_slice(&bytes).unwrap();
            cut.source.feed == FeedId::RunExecution(seal.run_id)
        })
        .unwrap()
        .clone();
    qualify_onward_check(receiver, check)
}

/// Reconstruct the exported origin, cut and evaluation witness on the receiver.
fn receive_judged_seal(
    origin: &Fixture,
    target: &mut Fixture,
    seal: &CompletionSeal,
    qualify: impl FnOnce(&mut Fixture, &ObjectId, &[ObjectId]) -> Vec<ObjectId>,
) -> AcceptanceUseRequest {
    let id = origin.store.stored_seal_id(seal);
    let packs = capture_completed_source_change(origin, &id);
    let (producer, cuts, witness) =
        evaluated_seal_context(&packs, &id, seal.acceptance_evaluation.as_ref().unwrap());
    let admissions: Vec<_> = packs.iter().map(|_| ObjectId::mint()).collect();
    target
        .store
        .retain_evidence_batch(
            &project(),
            &packs.iter().zip(&admissions).collect::<Vec<_>>(),
        )
        .unwrap();
    let decisions = qualify(target, &producer, &cuts);
    let request = AcceptanceUseRequest {
        decision: ObjectId::mint(),
        origin: producer,
        proof: HistoricalProof::NativeCompletion {
            seal: id,
            governing_witness: Some(witness),
        },
        origin_cuts: cuts,
        binding: target.binding.clone(),
        verification_decisions: decisions,
    };
    let actor = target.local_actor();
    let receipt = target
        .store
        .associate_imported_acceptance(&project(), &session(), &actor, &request, at(40))
        .unwrap();
    let summary = target
        .store
        .imported_acceptance_summary(&receipt, at(41))
        .unwrap();
    assert!(summary.currently_eligible, "{summary:?}");
    request
}

// Count the newest-evaluation lookup that every evaluated seal node performs.
fn assert_each_seal_checked_once(receiver: &Fixture, proof: &AcceptanceUseRequest, seals: usize) {
    use rusqlite::trace::{TraceEvent, TraceEventCodes};
    use std::cell::Cell;
    thread_local! {
        static VISITS: Cell<usize> = const { Cell::new(0) };
    }
    VISITS.set(0);
    receiver.store.connection.trace_v2(
        TraceEventCodes::SQLITE_TRACE_STMT,
        Some(|event| {
            if let TraceEvent::Stmt(_, sql) = event
                && sql.contains("object_kind = 'acceptance_evaluation'")
                && sql.starts_with(
                    "SELECT position, object_id FROM work_task_sync_evidence_feed_members",
                )
            {
                VISITS.set(VISITS.get() + 1);
            }
        }),
    );
    let summary = receiver
        .store
        .imported_acceptance_summary(&proof.decision, at(41));
    receiver
        .store
        .connection
        .trace_v2(TraceEventCodes::empty(), None);
    assert!(summary.unwrap().currently_eligible);
    assert_eq!(
        VISITS.get(),
        seals,
        "each host's sealed evaluation is checked once"
    );
}

/// Seal a judgment that cites the previous host's acceptance, then qualify it
/// on one more independently restored host.
fn forward_judgment(
    target: &mut Fixture,
    root: &std::path::Path,
    proof: &AcceptanceUseRequest,
) -> (Fixture, AcceptanceUseRequest) {
    let citation = consume(target, &proof.decision, true).consumption;
    judgment::judge(target, root, &citation);
    let mut onward = destination_at(target, root, 31);
    onward.observe(root, 36);
    enable(&mut onward.store);
    let input = completion(target, root, &citation, false);
    let result = target
        .store
        .complete_work_for_protocol(&input, &DevelopmentNoopRedactor, &[])
        .unwrap();
    let crate::storage::work::CompleteWorkStorageResult::Completed(seal) = result else {
        panic!("expected completed judgment");
    };
    let accepted = receive_judged_seal(target, &mut onward, &seal, |_, _, _| vec![]);
    (onward, accepted)
}

#[test]
fn judged_imported_acceptance_survives_label_edits_at_admission_completion_and_onward_use() {
    let root = repository();
    let mut origin = Fixture::with_bindings(root.path(), false);
    origin.observe(root.path(), 5);
    let evidence = origin.record(10).verifications[0].record_id.clone();
    evaluate(&mut origin, root.path(), &evidence);
    let mut middle = destination_at(&mut origin, root.path(), 13);
    middle.observe(root.path(), 18);
    enable(&mut middle.store);
    let input = completion(&mut origin, root.path(), &evidence, false);
    let seal = origin
        .store
        .complete_work(&input, &DevelopmentNoopRedactor)
        .unwrap();
    let accepted = receive_judged_seal(&origin, &mut middle, &seal, |middle, producer, cuts| {
        vec![qualify_sealed_verification(
            middle, producer, cuts, &seal, evidence, None,
        )]
    });
    let used = consume(&mut middle, &accepted.decision, true).consumption;
    revise_after_use(
        &mut middle,
        WorkRevisionPatch {
            add_labels: vec!["reviewing".into()],
            ..Default::default()
        },
        "label-before-judgment",
    );
    let evaluation = judgment::judge(&mut middle, root.path(), &used);
    revise_after_use(
        &mut middle,
        WorkRevisionPatch {
            add_labels: vec!["ready".into()],
            ..Default::default()
        },
        "label-before-done",
    );
    let mut receiver = destination_at(&mut middle, root.path(), 14);
    receiver.observe(root.path(), 18);
    enable(&mut receiver.store);
    let input = completion(&mut middle, root.path(), &used, false);
    // Default protocol completion retains the consumption as a judgment
    // citation. It was not explicitly chosen to derive the verdict vector.
    let result = middle
        .store
        .complete_work_for_protocol(&input, &DevelopmentNoopRedactor, &[])
        .unwrap();
    let crate::storage::work::CompleteWorkStorageResult::Completed(seal) = result else {
        panic!("expected completed native judgment")
    };
    assert_eq!(seal.acceptance_evaluation, Some(evaluation.evaluation));
    assert_eq!(seal.acceptance[0].evidence, vec![used]);
    let qualified = receive_judged_seal(&middle, &mut receiver, &seal, |_, _, _| vec![]);
    let (mut receiver, mut onward) = forward_judgment(&mut receiver, root.path(), &qualified);
    assert_each_seal_checked_once(&receiver, &onward, 3);
    retain_producer_conflict(&mut origin, &accepted.origin, &mut receiver);
    onward.decision = ObjectId::mint();
    let actor = receiver.local_actor();
    let result = receiver.store.associate_imported_acceptance(
        &project(),
        &session(),
        &actor,
        &onward,
        at(43),
    );
    assert!(
        matches!(
            result,
            Err(
                crate::storage::work::task_sync::evidence::PersistenceError::Evidence(
                    EvidenceError::InvalidPack("historical input terminal execution is conflicted")
                )
            )
        ),
        "{result:?}"
    );
}

#[test]
fn onward_seal_keeps_the_original_resolution_after_removing_a_satisfied_binding() {
    removed_binding_resolution(false);
}

#[test]
fn onward_seal_keeps_a_native_resolution_after_removing_a_satisfied_binding() {
    removed_binding_resolution(true);
}

fn removed_binding_resolution(native: bool) {
    let mut data = selected(false);
    retain_original_context(&mut data);
    let checked = if native {
        retirement::fresh_native(&mut data, "runner", 23)
    } else {
        consume(&mut data.target, &data.verification.decision, false).consumption
    };
    let obligations = data
        .target
        .store
        .work_run_obligations(data.target.binding.run_id)
        .unwrap();
    let original = obligations
        .iter()
        .find(|record| {
            crate::control::acceptance_binding_criterion(&record.obligation.rule) == Some(1)
        })
        .unwrap();
    assert!(matches!(&original.resolution.as_ref().unwrap().resolution,
        WorkObligationResolution::Satisfied { evidence, .. } if evidence == &checked));
    revise_after_use(
        &mut data.target,
        WorkRevisionPatch {
            acceptance_bindings: Some(vec![]),
            ..Default::default()
        },
        "remove-satisfied-binding",
    );
    let witness = native.then(|| record_evaluation_source_witness(&mut data));
    let note = second_citation(&mut data, false);
    let evaluation = judgment::judge(&mut data.target, data.root.path(), &note);
    if let Some(witness) = witness {
        assert_eq!(
            evaluation
                .record
                .registered_input_decision
                .as_ref()
                .unwrap()
                .verification,
            witness
        );
    }
    let mut receiver = destination_at(&mut data.target, data.root.path(), 31);
    receiver.observe(data.root.path(), 36);
    enable(&mut receiver.store);
    if !native {
        retain_producer_conflict(
            &mut data.origin,
            &data.verification.origin,
            &mut data.target,
        );
    }
    let input = completion(&mut data.target, data.root.path(), &note, false);
    let seal = data
        .target
        .store
        .complete_work(&input, &DevelopmentNoopRedactor)
        .unwrap();
    assert_eq!(seal.acceptance_evaluation, Some(evaluation.evaluation));
    assert_eq!(seal.acceptance[0].evidence, vec![note]);
    let retained = seal
        .obligations
        .iter()
        .find(|entry| entry.obligation_id == original.obligation.obligation_id)
        .unwrap();
    assert_eq!(Some(&retained.resolution), original.resolution_id.as_ref());
    let accepted = receive_judged_seal(&data.target, &mut receiver, &seal, |_, _, _| vec![]);
    if native {
        retain_closed_run_conflict(&mut data.target, &mut receiver, &accepted.origin, &checked);
    } else {
        retain_late_conflict(&mut data, &mut receiver);
    }
    let summary = receiver
        .store
        .imported_acceptance_summary(&accepted.decision, at(44))
        .unwrap();
    assert!(summary.currently_eligible, "{summary:?}");
}

#[test]
fn bound_onward_replacement_can_be_witnessed_outside_explicit_seal_evidence() {
    check_bound_replacement(BoundConflict::None);
}

#[test]
fn bound_replacement_refuses_a_conflict_on_the_uncited_newest_check() {
    check_bound_replacement(BoundConflict::Selected);
}

#[test]
fn bound_onward_replacement_ignores_a_conflict_on_another_input() {
    check_bound_replacement(BoundConflict::OtherInput);
}

#[test]
fn label_only_edit_still_rechecks_the_native_verification_selected_at_done() {
    check_bound_replacement(BoundConflict::AfterLabelEdit);
}

#[test]
fn onward_judgment_rechecks_its_remote_citation_independently_of_its_witness() {
    let mut data = selected_bindings(false, false);
    let cited = retirement::fresh_native(&mut data, "runner", 23);
    let witness = record_evaluation_source_witness(&mut data);
    let evaluation = judgment::judge(&mut data.target, data.root.path(), &cited);
    assert_eq!(
        evaluation
            .record
            .registered_input_decision
            .unwrap()
            .verification,
        witness
    );
    let mut receiver = destination_at(&mut data.target, data.root.path(), 31);
    receiver.observe(data.root.path(), 36);
    enable(&mut receiver.store);
    let input = completion(&mut data.target, data.root.path(), &cited, false);
    let seal = data
        .target
        .store
        .complete_work(&input, &DevelopmentNoopRedactor)
        .unwrap();
    let accepted = receive_judged_seal(&data.target, &mut receiver, &seal, |_, _, _| vec![]);
    retain_closed_run_conflict(&mut data.target, &mut receiver, &accepted.origin, &cited);
    let summary = receiver
        .store
        .imported_acceptance_summary(&accepted.decision, at(44))
        .unwrap();
    assert_eq!(
        summary.refusal,
        Some(AcceptanceUseRefusal::CitationIneligible),
        "{summary:?}"
    );
}

#[test]
fn evaluated_done_rechecks_cited_remote_test_after_a_label_edit() {
    check_conflicting_evaluation_proof(false);
}

#[test]
fn evaluated_done_rechecks_remote_source_witness_after_a_label_edit() {
    check_conflicting_evaluation_proof(true);
}

fn check_conflicting_evaluation_proof(conflict_on_witness: bool) {
    let mut data = selected_bindings(false, !conflict_on_witness);
    let cited = retirement::fresh_native(&mut data, "runner", 23);
    let newer = retirement::fresh_native(&mut data, "runner", 26);
    // With a bound criterion the newer test carries it, and an independent
    // lint witnesses the source. Without a binding only the witness uses the
    // newer remote execution.
    let witness = if conflict_on_witness {
        newer.clone()
    } else {
        record_evaluation_source_witness(&mut data)
    };
    let evaluation = judgment::judge_citations(
        &mut data.target,
        data.root.path(),
        std::slice::from_ref(&cited),
        AcceptanceBasis::Observed,
    );
    assert_eq!(
        evaluation
            .record
            .registered_input_decision
            .as_ref()
            .unwrap()
            .verification,
        witness
    );
    assert_ne!(cited, newer);
    assert_ne!(cited, witness);
    let conflicted = if conflict_on_witness {
        &witness
    } else {
        &cited
    };
    retirement::conflict_with_native(&mut data.target, conflicted);
    revise_after_use(
        &mut data.target,
        WorkRevisionPatch {
            add_labels: vec!["ready-to-land".into()],
            ..Default::default()
        },
        "label-after-evaluation",
    );
    let input = completion(&mut data.target, data.root.path(), &cited, false);
    let result = data
        .target
        .store
        .complete_work(&input, &DevelopmentNoopRedactor);
    assert!(
        matches!(&result, Err(StoreError::WorkCompletionRefused { reason, .. })
        if reason.contains("conflicting terminal results") && reason.contains(conflicted.as_str())),
        "completion should refuse the specific conflicted proof: {:?}",
        result.as_ref().err()
    );
    assert!(
        data.target
            .store
            .get_work_run(input.run_id)
            .unwrap()
            .completion_seal
            .is_none()
    );
}

#[test]
fn onward_rechecks_the_new_test_selected_after_a_native_resolution() {
    check_bound_replacement(BoundConflict::NativeOriginal);
}

#[test]
fn onward_accepts_the_registered_binding_check_after_its_git_input_is_restored() {
    check_bound_replacement(BoundConflict::RestoredInput);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BoundConflict {
    RestoredInput,
    NativeOriginal,
    AfterLabelEdit,
    None,
    Selected,
    OtherInput,
}

fn change_then_restore_checked_input(data: &mut Selected) {
    let input = source(data.root.path());
    git(
        data.root.path(),
        &[
            "-c",
            "user.name=fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "--allow-empty",
            "-m",
            "Intermediate source change",
        ],
    );
    let changed = source(data.root.path());
    assert_ne!(changed, input);
    let target = &mut data.target;
    let item = target.store.get_work_item(target.binding.work_id).unwrap();
    let claim = target.store.claim_fixture(item.work_id);
    let mutation = crate::storage::work::test_support::source_mutation_from_basis(
        &mut target.store,
        &item,
        &claim,
        "runner",
        "intermediate-input",
        28,
        Some(crate::domain::ExecutionSourceBasis {
            workspace_id: target.workspace.clone(),
            source_revision: format!("git-commit:{}", changed.commit),
            source_root_generation: Some(target.request.association.root.generation),
            source_root_state: Some(SourceRootState::Named),
            git_tree: None,
        }),
        None,
    );
    git(data.root.path(), &["switch", "--detach", &input.commit]);
    assert_eq!(source(data.root.path()), input);
    target.token = target
        .store
        .resume_work_connection(&session(), at(29))
        .unwrap();
    target.observe(data.root.path(), 29);
    let stock = target
        .store
        .work_run_obligations(target.binding.run_id)
        .unwrap()
        .into_iter()
        .find(|row| row.obligation.triggering_observation == mutation)
        .unwrap();
    target
        .store
        .waive_work_obligation(
            &crate::domain::WaiveWorkObligationRequest {
                obligation_id: stock.obligation.obligation_id,
                expected_definition: stock.definition_id,
                waived_by: "operator".into(),
                reason: "Restored the checked input".into(),
                actor: actor("operator"),
                idempotency_key: "waive-restored-change".into(),
                waived_at: at(29),
            },
            &DevelopmentNoopRedactor,
        )
        .unwrap();
}

fn check_bound_replacement(conflict: BoundConflict) {
    let mut data = selected(false);
    retain_original_context(&mut data);
    let old = if matches!(
        conflict,
        BoundConflict::NativeOriginal | BoundConflict::RestoredInput
    ) {
        retirement::fresh_native(&mut data, "runner", 23)
    } else {
        consume(&mut data.target, &data.verification.decision, false).consumption
    };
    let label_edit = matches!(
        conflict,
        BoundConflict::AfterLabelEdit
            | BoundConflict::NativeOriginal
            | BoundConflict::RestoredInput
    );
    let patch = if label_edit {
        WorkRevisionPatch {
            add_labels: vec!["reviewed".into()],
            ..Default::default()
        }
    } else {
        WorkRevisionPatch {
            outcome: Some("Revised deliverable".into()),
            ..Default::default()
        }
    };
    revise_after_use(&mut data.target, patch, "revise-original");
    let cited = retirement::fresh_native(&mut data, "runner", 26);
    let latest = retirement::fresh_native(&mut data, "runner", 27);
    let other = if conflict == BoundConflict::OtherInput {
        let other_root = repository();
        git(
            other_root.path(),
            &[
                "-c",
                "user.name=fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "--allow-empty",
                "-m",
                "Another input",
            ],
        );
        let input = source(other_root.path());
        assert_ne!(input.commit, source(data.root.path()).commit);
        Some(retirement::fresh_native_on(&mut data, "runner", 28, input))
    } else {
        None
    };
    if conflict == BoundConflict::RestoredInput {
        change_then_restore_checked_input(&mut data);
    }
    let witness = label_edit.then(|| record_evaluation_source_witness(&mut data));
    let evaluation = judgment::judge_citations(
        &mut data.target,
        data.root.path(),
        std::slice::from_ref(&cited),
        AcceptanceBasis::Observed,
    );
    if let Some(witness) = witness {
        assert_eq!(
            evaluation
                .record
                .registered_input_decision
                .as_ref()
                .unwrap()
                .verification,
            witness
        );
    }
    let mut receiver = destination_at(&mut data.target, data.root.path(), 31);
    receiver.observe(data.root.path(), 36);
    enable(&mut receiver.store);
    let conflict_record = match conflict {
        BoundConflict::None
        | BoundConflict::AfterLabelEdit
        | BoundConflict::NativeOriginal
        | BoundConflict::RestoredInput => None,
        BoundConflict::Selected => {
            Some(retirement::conflict_with_native(&mut data.target, &latest))
        }
        BoundConflict::OtherInput => Some(retirement::conflict_with_native(
            &mut data.target,
            other.as_ref().unwrap(),
        )),
    };
    if conflict == BoundConflict::AfterLabelEdit {
        retain_producer_conflict(
            &mut data.origin,
            &data.verification.origin,
            &mut data.target,
        );
    }
    let input = completion(&mut data.target, data.root.path(), &cited, false);
    let result = data
        .target
        .store
        .complete_work(&input, &DevelopmentNoopRedactor);
    if conflict == BoundConflict::Selected {
        assert!(
            matches!(&result, Err(StoreError::WorkCompletionRefused { reason, .. })
            if reason.contains("conflicting terminal results") && reason.contains(latest.as_str())),
            "{result:?}"
        );
        return;
    }
    let seal = result.unwrap();
    assert_eq!(seal.acceptance_evaluation, Some(evaluation.evaluation));
    assert_eq!(seal.evidence, vec![cited.clone()]);
    assert!(!seal.evidence.contains(&latest));
    assert!(!seal.evidence.contains(&old));
    let accepted = receive_judged_seal(
        &data.target,
        &mut receiver,
        &seal,
        |receiver, origin, cuts| {
            if let Some(record) = conflict_record {
                retain(
                    &mut receiver.store,
                    &pack(origin, vec![envelope(&data.target.store, origin, &record)]),
                );
            }
            vec![qualify_sealed_verification(
                receiver,
                origin,
                cuts,
                &seal,
                cited,
                Some(1),
            )]
        },
    );
    if label_edit {
        retain_closed_run_conflict(&mut data.target, &mut receiver, &accepted.origin, &latest);
        let summary = receiver
            .store
            .imported_acceptance_summary(&accepted.decision, at(44))
            .unwrap();
        assert_eq!(
            summary.refusal,
            Some(AcceptanceUseRefusal::IncompleteClosure)
        );
    }
}

#[test]
fn default_done_uses_the_current_native_evaluation_after_a_label_edit() {
    use crate::verbs::{AgentVerbs, DoneInput, UpdateInput};
    let home = crate::test_support::temp_home().unwrap();
    let database = home.path().join("work.sqlite3");
    let mut data = selected_in(false, false, SqliteStore::open(&database).unwrap());
    let used = consume(&mut data.target, &data.acceptance.decision, true).consumption;
    let note = second_citation(&mut data, false);
    let evaluation = judgment::judge(&mut data.target, data.root.path(), &note).evaluation;
    let connection = &data.target.store.connection;
    let before = [
        object_on(connection, &used).unwrap(),
        object_on(connection, &evaluation).unwrap(),
    ];
    let words = AgentVerbs::new(database, project(), "runner".into(), session(), None);
    let work_ref = data.target.binding.work_id.0.to_string();
    let basis = words.show(&work_ref, at(31)).unwrap().value["acceptance_basis"].clone();
    words
        .update(
            UpdateInput {
                work_ref: Some(work_ref.clone()),
                action: serde_json::from_value(
                    serde_json::json!({"action":"revise", "labels":["ready-to-land"]}),
                )
                .unwrap(),
            },
            at(32),
        )
        .unwrap();
    let shown = words.show(&work_ref, at(33)).unwrap();
    assert_eq!(shown.value["acceptance_basis"], basis);
    assert_eq!(
        shown.value["acceptance_evaluation"]["evaluation"],
        evaluation.as_str()
    );
    let completed = words
        .done(
            DoneInput {
                work_ref: Some(work_ref),
                summary: Some("completed with the native assessment".into()),
                source_id: Some(source(data.root.path())),
                ..Default::default()
            },
            at(34),
        )
        .unwrap();
    assert!(!completed.owed, "{}", completed.text());
    assert_eq!(
        completed.value["acceptance"]["evaluation"],
        evaluation.as_str()
    );
    assert_eq!(
        [
            object_on(connection, &used).unwrap(),
            object_on(connection, &evaluation).unwrap()
        ],
        before
    );
    healthy(&data.target.store);
}

#[test]
fn onward_completion_rechecks_the_independent_replacement_for_retired_stock_credit() {
    let mut data = selected_bindings(false, false);
    retain_original_context(&mut data);
    data.target.report_source(data.root.path(), 22, true);
    let original = consume(&mut data.target, &data.verification.decision, false).consumption;
    revise_after_use(
        &mut data.target,
        WorkRevisionPatch {
            outcome: Some("revised outcome".into()),
            ..Default::default()
        },
        "new-contract",
    );
    data.target.binding.work_revision = data
        .target
        .store
        .get_work_item(data.target.binding.work_id)
        .unwrap()
        .revision;

    let native_fallback = retirement::fresh_native(&mut data, "runner", 26);
    let mut producer = Fixture::with_bindings(data.root.path(), false);
    producer.request.completion.run_id = "replacement-run".into();
    let (id, other) = closure::complete_origin(&mut producer, data.root.path());
    let (pack, producer_origin, cuts) = seal_pack(&producer, &id, &other, false);
    retain(&mut data.target.store, &pack);
    retain_context(&producer, &mut data.target, &producer_origin);
    let mut replacement = intent(
        &data.target,
        other.acceptance[0].evidence[0].clone(),
        producer_origin.clone(),
    );
    replacement.origin_cut = cuts
        .into_iter()
        .find(|id| {
            let (_, bytes) = object_on(&data.target.store.connection, id)
                .unwrap()
                .unwrap();
            let cut: crate::task_sync::evidence::witnesses::OriginFeedCut =
                serde_json::from_slice(&bytes).unwrap();
            cut.source.feed == FeedId::RunExecution(other.run_id)
        })
        .unwrap();
    let decision = qualify_onward_check(&mut data.target, replacement);
    let current = consume(&mut data.target, &decision, false).consumption;
    let note = second_citation(&mut data, false);
    let evaluation = judgment::judge(&mut data.target, data.root.path(), &note);
    let mut onward = destination_at(&mut data.target, data.root.path(), 31);
    onward.observe(data.root.path(), 36);
    let input = completion_with_evidence(
        &mut data.target,
        data.root.path(),
        &[original, native_fallback, current, note.clone()],
        false,
    );
    let seal = data
        .target
        .store
        .complete_work(&input, &DevelopmentNoopRedactor)
        .unwrap();
    assert_eq!(seal.acceptance[0].evidence, vec![note]);
    let id = data.target.store.stored_seal_id(&seal);
    let packs = capture_completed_source_change(&data.target, &id);
    let (origin, cuts, witness) = evaluated_seal_context(&packs, &id, &evaluation.evaluation);
    let admissions: Vec<_> = packs.iter().map(|_| ObjectId::mint()).collect();
    onward
        .store
        .retain_evidence_batch(
            &project(),
            &packs.iter().zip(&admissions).collect::<Vec<_>>(),
        )
        .unwrap();
    enable(&mut onward.store);
    let mut request = AcceptanceUseRequest {
        decision: ObjectId::mint(),
        origin,
        proof: HistoricalProof::NativeCompletion {
            seal: id,
            governing_witness: Some(witness),
        },
        origin_cuts: cuts,
        binding: onward.binding.clone(),
        verification_decisions: vec![],
    };
    let actor = onward.local_actor();
    let first = onward
        .store
        .associate_imported_acceptance(&project(), &session(), &actor, &request, at(40))
        .unwrap();
    let summary = onward
        .store
        .imported_acceptance_summary(&first, at(41))
        .unwrap();
    assert!(summary.currently_eligible, "{summary:?}");
    retain_producer_conflict(&mut producer, &producer_origin, &mut onward);
    request.decision = ObjectId::mint();
    let second = onward
        .store
        .associate_imported_acceptance(&project(), &session(), &actor, &request, at(43))
        .unwrap();
    let summary = onward
        .store
        .imported_acceptance_summary(&second, at(44))
        .unwrap();
    assert_eq!(
        summary.refusal,
        Some(AcceptanceUseRefusal::IncompleteClosure)
    );
    healthy(&onward.store);
}

#[test]
fn onward_evaluated_seal_uses_the_original_verification_across_label_edits() {
    for observed in [true, false] {
        let mut data = selected_bindings(false, observed);
        retain_original_context(&mut data);
        let used = consume(&mut data.target, &data.verification.decision, false).consumption;
        // Keep the evaluator's original basis and citation across an in-flight edit.
        revise_after_use(
            &mut data.target,
            WorkRevisionPatch {
                add_labels: vec!["in-review".into()],
                ..Default::default()
            },
            "label-before-evaluate",
        );
        let other = second_citation(&mut data, observed);
        let citations = [other.clone(), used];
        let basis = if observed {
            AcceptanceBasis::Observed
        } else {
            AcceptanceBasis::Judgment
        };
        let evaluation =
            judgment::judge_citations(&mut data.target, data.root.path(), &citations, basis);
        revise_after_use(
            &mut data.target,
            WorkRevisionPatch {
                remove_labels: vec!["in-review".into()],
                add_labels: vec!["ready-to-land".into()],
                ..Default::default()
            },
            "label-after-evaluate",
        );
        let mut onward = destination_at(&mut data.target, data.root.path(), 31);
        onward.observe(data.root.path(), 36);
        let request =
            completion_with_evidence(&mut data.target, data.root.path(), &citations, false);
        let seal = data
            .target
            .store
            .complete_work(&request, &DevelopmentNoopRedactor)
            .unwrap();
        assert_eq!(
            seal.acceptance_evaluation.as_ref(),
            Some(&evaluation.evaluation)
        );
        let id = data
            .target
            .store
            .get_work_run(seal.run_id)
            .unwrap()
            .completion_seal
            .unwrap();
        let packs = capture_completed_source_change(&data.target, &id);
        let (origin, cuts, witness) = evaluated_seal_context(&packs, &id, &evaluation.evaluation);
        let admissions: Vec<_> = packs.iter().map(|_| ObjectId::mint()).collect();
        onward
            .store
            .retain_evidence_batch(
                &project(),
                &packs.iter().zip(&admissions).collect::<Vec<_>>(),
            )
            .unwrap();
        enable(&mut onward.store);
        let actor = onward.local_actor();
        let mut decisions = vec![qualify_onward_check(&mut onward, data.verification.clone())];
        if observed {
            let mut other_check = intent(&onward, other, origin.clone());
            other_check.criterion = Some(1);
            other_check.origin_cut = cuts
                .iter()
                .find(|id| {
                    let (_, bytes) = object_on(&onward.store.connection, id).unwrap().unwrap();
                    let cut: crate::task_sync::evidence::witnesses::OriginFeedCut =
                        serde_json::from_slice(&bytes).unwrap();
                    cut.source.feed == FeedId::RunExecution(seal.run_id)
                })
                .unwrap()
                .clone();
            decisions.push(qualify_onward_check(&mut onward, other_check));
        }
        let mut request = AcceptanceUseRequest {
            decision: ObjectId::mint(),
            origin,
            proof: HistoricalProof::NativeCompletion {
                seal: id,
                governing_witness: Some(witness),
            },
            origin_cuts: cuts,
            binding: onward.binding.clone(),
            verification_decisions: decisions,
        };
        let id = onward
            .store
            .associate_imported_acceptance(&project(), &session(), &actor, &request, at(40))
            .unwrap();
        let summary = onward
            .store
            .imported_acceptance_summary(&id, at(41))
            .unwrap();
        assert!(
            summary.currently_eligible,
            "observed={observed} {summary:?}"
        );
        retain_late_conflict(&mut data, &mut onward);
        request.decision = ObjectId::mint();
        let refused = onward
            .store
            .associate_imported_acceptance(&project(), &session(), &actor, &request, at(43))
            .unwrap();
        let summary = onward
            .store
            .imported_acceptance_summary(&refused, at(44))
            .unwrap();
        assert_eq!(
            summary.refusal,
            Some(AcceptanceUseRefusal::CitationIneligible),
            "observed={observed} {summary:?}"
        );
        healthy(&onward.store);
    }
}

#[test]
#[allow(
    clippy::too_many_lines,
    reason = "one real three-host proof is checked before and after a later terminal without rewriting history"
)]
fn onward_source_change_consumption_rejects_a_later_original_terminal_conflict() {
    let mut data = selected_bindings(false, false);
    retain_original_context(&mut data);
    data.target.report_source(data.root.path(), 22, true);
    let consumed = consume(&mut data.target, &data.verification.decision, false);
    let obligations = data
        .target
        .store
        .work_run_obligations(data.target.binding.run_id)
        .unwrap();
    assert_ne!(obligations, []);
    assert!(obligations.iter().all(|binding| {
        crate::control::acceptance_binding_criterion(&binding.obligation.rule).is_none()
            && binding.state == WorkObligationState::Satisfied
            && matches!(&binding.resolution.as_ref().unwrap().resolution,
                WorkObligationResolution::Satisfied { evidence, .. } if evidence == &consumed.consumption)
    }), "the imported check must be needed only by the source-change obligation");
    // Restore open planning before the middle host seals its native run.
    let mut onward = destination_at(&mut data.target, data.root.path(), 31);
    onward.observe(data.root.path(), 36);
    assert_eq!(
        onward
            .store
            .get_work_item(onward.binding.work_id)
            .unwrap()
            .acceptance_bindings,
        []
    );
    let input = completion(
        &mut data.target,
        data.root.path(),
        &consumed.consumption,
        false,
    );
    let seal = data
        .target
        .store
        .complete_work(&input, &DevelopmentNoopRedactor)
        .unwrap();
    let seal_id = data
        .target
        .store
        .get_work_run(seal.run_id)
        .unwrap()
        .completion_seal
        .unwrap();
    let packs = capture_completed_source_change(&data.target, &seal_id);
    let origin = original(&packs, &seal_id).origin().clone();
    let cuts = packs
        .iter()
        .flat_map(EvidencePack::records)
        .filter_map(|record| {
            if record.kind() != RecordKind::OriginFeedCut {
                return None;
            }
            let cut: crate::task_sync::evidence::witnesses::OriginFeedCut =
                serde_json::from_slice(record.canonical_bytes()).unwrap();
            (cut.source.origin == origin).then(|| record.object_id().clone())
        })
        .collect::<Vec<_>>();
    let admissions = packs.iter().map(|_| ObjectId::mint()).collect::<Vec<_>>();
    onward
        .store
        .retain_evidence_batch(
            &project(),
            &packs.iter().zip(&admissions).collect::<Vec<_>>(),
        )
        .unwrap();
    let consumed_bytes = object_on(&onward.store.connection, &consumed.consumption)
        .unwrap()
        .unwrap();
    let seal_bytes = object_on(&onward.store.connection, &seal_id)
        .unwrap()
        .unwrap();
    let mut request = AcceptanceUseRequest {
        decision: ObjectId::mint(),
        origin,
        proof: HistoricalProof::NativeCompletion {
            seal: seal_id.clone(),
            governing_witness: None,
        },
        origin_cuts: cuts,
        binding: onward.binding.clone(),
        verification_decisions: vec![],
    };
    let actor = onward.local_actor();
    let valid = onward
        .store
        .associate_imported_acceptance(&project(), &session(), &actor, &request, at(40))
        .unwrap();
    let initial = onward
        .store
        .imported_acceptance_summary(&valid, at(41))
        .unwrap();
    assert!(
        initial.currently_eligible,
        "initial complete onward proof: {initial:?}"
    );
    healthy(&onward.store);

    // The original execution is unchanged; a new carrier reports an opposing
    // terminal. It belongs to the original verification's origin, not the seal's.
    retain_late_conflict(&mut data, &mut onward);
    let (_, _, execution) =
        crate::storage::work::task_sync::evidence::verification::applicability::candidate_facts_on(
            &onward.store.connection,
            &project(),
            &data.verification.origin,
            &data.verification.original,
        )
        .unwrap();
    assert!(
        crate::storage::work::task_sync::evidence::verification::union_on(
            &onward.store.connection,
            &execution.unwrap()
        )
        .unwrap()
        .conflicted
    );
    // Doctor validates what was consumed then, without changing the sealed past.
    healthy(&onward.store);
    crate::storage::work::task_sync::evidence::consumption::load_on(
        &onward.store.connection,
        &consumed.consumption,
    )
    .unwrap();
    assert_eq!(
        object_on(&onward.store.connection, &consumed.consumption)
            .unwrap()
            .unwrap(),
        consumed_bytes
    );
    assert_eq!(
        object_on(&onward.store.connection, &seal_id)
            .unwrap()
            .unwrap(),
        seal_bytes
    );

    request.decision = ObjectId::mint();
    let rejected = onward
        .store
        .associate_imported_acceptance(&project(), &session(), &actor, &request, at(43))
        .unwrap();
    let current = onward
        .store
        .imported_acceptance_summary(&rejected, at(44))
        .unwrap();
    assert!(
        !current.currently_eligible,
        "new onward use must recheck the consumed check's current terminal union: {current:?}"
    );
    assert_eq!(
        current.refusal,
        Some(AcceptanceUseRefusal::IncompleteClosure)
    );
    healthy(&onward.store);
    assert_eq!(
        object_on(&onward.store.connection, &consumed.consumption)
            .unwrap()
            .unwrap(),
        consumed_bytes
    );
    assert_eq!(
        object_on(&onward.store.connection, &seal_id)
            .unwrap()
            .unwrap(),
        seal_bytes
    );
    assert!(
        !onward
            .store
            .get_work_run(onward.binding.run_id)
            .unwrap()
            .is_finished()
    );
}
