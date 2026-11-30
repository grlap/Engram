//! Real native completions, followed by a first foreign delivery of altered proof.
use super::*;
use crate::CanonicalObject;

pub(super) fn complete_origin(
    origin: &mut Fixture,
    root: &std::path::Path,
) -> (ObjectId, CompletionSeal) {
    origin.report_source(root, 5, true);
    let receipt = origin.record(10);
    let work = origin.store.get_work_item(origin.binding.work_id).unwrap();
    let held = origin.store.claim_fixture(work.work_id);
    let check = &receipt.verifications[0].record_id;
    checkpoint(
        &mut origin.store,
        &work,
        &held,
        "runner",
        "closure-checkpoint",
        12,
        std::slice::from_ref(check),
    );
    let mut request = completion_request(&work, &held, "runner", check, "closure-complete", 15);
    request.source_id = Some(source(root));
    let seal = origin
        .store
        .complete_work(&request, &DevelopmentNoopRedactor)
        .unwrap();
    let id = origin
        .store
        .get_work_run(seal.run_id)
        .unwrap()
        .completion_seal
        .unwrap();
    (id, seal)
}

fn request(
    target: &Fixture,
    origin: ObjectId,
    seal: ObjectId,
    cuts: Vec<ObjectId>,
) -> AcceptanceUseRequest {
    AcceptanceUseRequest {
        decision: ObjectId::mint(),
        origin,
        proof: HistoricalProof::NativeCompletion {
            seal,
            governing_witness: None,
        },
        origin_cuts: cuts,
        binding: target.binding.clone(),
        verification_decisions: vec![],
    }
}

pub(super) fn altered<T: serde::Serialize>(record: &RecordEnvelope, value: &T) -> RecordEnvelope {
    RecordEnvelope::from_canonical(
        record.origin().clone(),
        record.object_id().clone(),
        record.kind().as_str(),
        serde_json_canonicalizer::to_vec(value).unwrap(),
    )
    .unwrap()
}

#[test]
fn native_seal_rechecks_rule_trigger_matcher_and_exact_terminal_accounting() {
    for fault in [
        "none",
        "fingerprint",
        "rule",
        "trigger",
        "missing-binding",
        "foreign-list",
    ] {
        let root = repository();
        let mut origin = Fixture::with_bindings(root.path(), false);
        let mut target = destination(&mut origin, root.path());
        target.observe(root.path(), 16);
        let (seal_id, seal) = complete_origin(&mut origin, root.path());
        assert_ne!(seal.obligations.len(), 0);
        let (original, origin_id, cuts) = seal_pack(&origin, &seal_id, &seal, false);
        let records = original
            .records()
            .iter()
            .map(|record| {
                if fault == "fingerprint" && record.kind() == RecordKind::VerificationEvidence {
                    let mut check: VerificationEvidence =
                        serde_json::from_slice(record.canonical_bytes()).unwrap();
                    check.check_fingerprint = CanonicalObject::freeze(&check.check_fingerprint)
                        .unwrap()
                        .key()
                        .clone();
                    return altered(record, &check);
                }
                if matches!(fault, "rule" | "trigger")
                    && record.kind() == RecordKind::WorkObligation
                {
                    let mut definition: WorkObligation =
                        serde_json::from_slice(record.canonical_bytes()).unwrap();
                    if fault == "rule" {
                        definition.rule.rule_version += 1;
                    } else {
                        definition.opened_at += chrono::Duration::seconds(1);
                    }
                    return altered(record, &definition);
                }
                if record.object_id() == &seal_id
                    && matches!(fault, "missing-binding" | "foreign-list")
                {
                    let mut seal = seal.clone();
                    if fault == "missing-binding" {
                        seal.obligations.pop();
                    } else {
                        seal.foreign_workspace_changes
                            .push(seal.obligations[0].definition.clone());
                    }
                    return altered(record, &seal);
                }
                record.clone()
            })
            .collect();
        let incoming = pack(&origin_id, records);
        retain(&mut target.store, &incoming);
        let request = request(&target, origin_id, seal_id.clone(), cuts);
        let before =
            crate::storage::test_database_shape_snapshot(&target.store.connection).unwrap();
        let actor = target.local_actor();
        match target.store.associate_imported_acceptance(
            &project(),
            &session(),
            &actor,
            &request,
            at(22),
        ) {
            Ok(id) => {
                let summary = target
                    .store
                    .imported_acceptance_summary(&id, at(23))
                    .unwrap();
                assert_eq!(
                    summary.currently_eligible,
                    fault == "none",
                    "fault={fault}: {summary:?}"
                );
                let again = target
                    .store
                    .associate_imported_acceptance(&project(), &session(), &actor, &request, at(24))
                    .unwrap();
                assert_eq!(id, again);
            }
            Err(error) => {
                assert_ne!(fault, "none", "{error:?}");
                assert_eq!(
                    before,
                    crate::storage::test_database_shape_snapshot(&target.store.connection).unwrap()
                );
            }
        }
        assert!(
            !target
                .store
                .get_work_run(target.binding.run_id)
                .unwrap()
                .is_finished()
        );
        let (_, retained) = object_on(&target.store.connection, &seal_id)
            .unwrap()
            .unwrap();
        assert_eq!(
            retained,
            incoming
                .records()
                .iter()
                .find(|record| record.object_id() == &seal_id)
                .unwrap()
                .canonical_bytes()
        );
        healthy(&origin.store);
    }
}

#[test]
fn required_child_waiver_is_checked_against_its_original_event_and_child_set() {
    use crate::storage::work::test_support::child;
    for missing in [false, true] {
        let root = repository();
        let mut origin = Fixture::with_bindings(root.path(), false);
        let work = origin.store.get_work_item(origin.binding.work_id).unwrap();
        let children = origin
            .store
            .decompose_work(
                &DecomposeWorkRequest {
                    parent_id: work.work_id,
                    expected_parent_revision: work.revision,
                    children: vec![child(
                        "omitted",
                        ChildRequirement::Required,
                        "Deliberately omitted child",
                    )],
                    prerequisites: vec![],
                    authority: WorkPlanningAuthority::Claim {
                        run_id: origin.binding.run_id,
                        holder: session(),
                        claim_id: origin.binding.claim_id,
                        claim_fence: origin.binding.claim_fence,
                    },
                    actor: actor("runner"),
                    idempotency_key: "closure-child".into(),
                    created_at: at(4),
                },
                &DevelopmentNoopRedactor,
            )
            .unwrap();
        origin.binding.work_revision = children.parent.revision;
        origin.request.association.binding = origin.binding.clone();
        let child = &children.children[0];
        origin
            .store
            .dispose_work(
                &DisposeWorkRequest {
                    work_id: child.work_id,
                    expected_work_revision: child.revision,
                    disposition: WorkDisposition::Cancelled,
                    replacement_id: None,
                    reason: "deliberately omit this part".into(),
                    actor: actor("planner"),
                    idempotency_key: "closure-cancel".into(),
                    disposed_at: at(4),
                },
                &DevelopmentNoopRedactor,
            )
            .unwrap();
        origin
            .store
            .waive_required_child(
                &WaiveRequiredChildRequest {
                    parent_id: children.parent.work_id,
                    child_id: child.work_id,
                    expected_parent_revision: children.parent.revision,
                    reason: "explicitly accepted omission".into(),
                    actor: actor("planner"),
                    idempotency_key: "closure-waiver".into(),
                    waived_at: at(4),
                },
                &DevelopmentNoopRedactor,
            )
            .unwrap();
        let mut target = destination(&mut origin, root.path());
        target.observe(root.path(), 16);
        let (seal_id, seal) = complete_origin(&mut origin, root.path());
        assert_eq!(seal.required_child_waivers.len(), 1);
        let (original, origin_id, cuts) = seal_pack(&origin, &seal_id, &seal, false);
        let records = original
            .records()
            .iter()
            .map(|record| {
                if missing && record.object_id() == &seal_id {
                    let mut omitted = seal.clone();
                    omitted.required_child_waivers.clear();
                    altered(record, &omitted)
                } else {
                    record.clone()
                }
            })
            .collect();
        retain(&mut target.store, &pack(&origin_id, records));
        let request = request(&target, origin_id, seal_id, cuts);
        let actor = target.local_actor();
        let id = target
            .store
            .associate_imported_acceptance(&project(), &session(), &actor, &request, at(22))
            .unwrap();
        let summary = target
            .store
            .imported_acceptance_summary(&id, at(23))
            .unwrap();
        assert_eq!(summary.currently_eligible, !missing, "{summary:?}");
        assert!(
            !target
                .store
                .get_work_run(target.binding.run_id)
                .unwrap()
                .is_finished()
        );
    }
}

#[derive(Clone, Copy)]
enum ChildProof {
    ConflictedSourceWitness,
    Original,
    Omitted,
    Evaluated,
    SubstitutedCitation,
    ContractReverted,
    LateCitation,
}

#[test]
fn onward_required_child_rechecks_its_remote_source_witness() {
    check_required_child(ChildProof::ConflictedSourceWitness);
}

#[test]
fn completed_required_child_is_checked_recursively_and_cannot_be_omitted() {
    check_required_child(ChildProof::Original);
    check_required_child(ChildProof::Omitted);
}

#[test]
fn required_child_results_must_derive_from_its_cut_bound_evaluation() {
    check_required_child(ChildProof::Evaluated);
    check_required_child(ChildProof::SubstitutedCitation);
    check_required_child(ChildProof::LateCitation);
    check_required_child(ChildProof::ContractReverted);
}

#[allow(
    clippy::too_many_lines,
    reason = "the same required-child closure admits original proofs and refuses altered proof"
)]
fn check_required_child(case: ChildProof) {
    use crate::storage::work::test_support::{child, complete, evidence};
    let root = repository();
    let mut origin = Fixture::with_bindings(root.path(), false);
    let work = origin.store.get_work_item(origin.binding.work_id).unwrap();
    let children = origin
        .store
        .decompose_work(
            &DecomposeWorkRequest {
                parent_id: work.work_id,
                expected_parent_revision: work.revision,
                children: vec![child(
                    "finished",
                    ChildRequirement::Required,
                    "Required finished child",
                )],
                prerequisites: vec![],
                authority: WorkPlanningAuthority::Claim {
                    run_id: origin.binding.run_id,
                    holder: session(),
                    claim_id: origin.binding.claim_id,
                    claim_fence: origin.binding.claim_fence,
                },
                actor: actor("runner"),
                idempotency_key: "completed-child".into(),
                created_at: at(4),
            },
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    origin.binding.work_revision = children.parent.revision;
    origin.request.association.binding = origin.binding.clone();
    let child = &children.children[0];
    let held = claim(
        &mut origin.store,
        child,
        "child-runner",
        "child-claim",
        4,
        3600,
    );
    let proof = evidence(
        &mut origin.store,
        child,
        &held,
        "child-runner",
        "child-note",
        4,
    );
    let alternative = matches!(
        case,
        ChildProof::Evaluated
            | ChildProof::ConflictedSourceWitness
            | ChildProof::SubstitutedCitation
            | ChildProof::ContractReverted
            | ChildProof::LateCitation
    )
    .then(|| {
        evidence(
            &mut origin.store,
            child,
            &held,
            "child-runner",
            "child-alternative-citation",
            4,
        )
    });
    let mut citations = vec![proof.clone()];
    citations.extend(alternative.iter().cloned());
    let remote = matches!(case, ChildProof::ConflictedSourceWitness)
        .then(|| record_child_source_check(&mut origin, child, &held));
    let source_id = remote.as_ref().map(|_| source(root.path()));
    let child_seal = if alternative.is_some() {
        complete_evaluated_child(
            &mut origin.store,
            child,
            &held,
            &proof,
            citations,
            source_id,
        )
    } else {
        checkpoint(
            &mut origin.store,
            child,
            &held,
            "child-runner",
            "child-checkpoint",
            4,
            &citations,
        );
        complete(
            &mut origin.store,
            child,
            &held,
            "child-runner",
            &proof,
            "child-complete",
            4,
        )
        .unwrap()
    };
    if let Some(receipt) = &remote {
        let evaluation = origin
            .store
            .completion_seal_evaluation(&child_seal)
            .unwrap()
            .unwrap();
        assert_eq!(
            evaluation.registered_input_decision.unwrap().verification,
            receipt.verifications[0].record_id
        );
        assert_eq!(child_seal.acceptance[0].evidence, vec![proof.clone()]);
    }
    let child_seal_id = origin.store.stored_seal_id(&child_seal);
    let mut target = destination(&mut origin, root.path());
    target.observe(root.path(), 16);
    let (seal_id, seal) = complete_origin(&mut origin, root.path());
    assert_eq!(seal.required_child_seals.len(), 1);
    let (original, origin_id, cuts) = seal_pack(&origin, &seal_id, &seal, false);
    let mut records: Vec<_> = original
        .records()
        .iter()
        .map(|record| {
            if matches!(case, ChildProof::Omitted) && record.object_id() == &seal_id {
                let mut omitted = seal.clone();
                omitted.required_child_seals.clear();
                altered(record, &omitted)
            } else if matches!(case, ChildProof::ContractReverted)
                && record.kind() == RecordKind::WorkEvent
            {
                let mut event: crate::domain::WorkEvent =
                    serde_json::from_slice(record.canonical_bytes()).unwrap();
                if event.work_id == child.work_id
                    && event
                        .work
                        .labels
                        .iter()
                        .any(|label| label == "review-pending")
                {
                    event.work.outcome.push_str(" with a different contract");
                    altered(record, &event)
                } else {
                    record.clone()
                }
            } else if matches!(case, ChildProof::LateCitation)
                && (record.object_id() == &child_seal_id
                    || child_seal.acceptance_evaluation.as_ref() == Some(record.object_id()))
            {
                let late = child_seal
                    .evidence
                    .iter()
                    .find(|id| **id != proof && Some(*id) != alternative.as_ref())
                    .unwrap();
                if record.object_id() == &child_seal_id {
                    let mut changed = child_seal.clone();
                    changed.acceptance[0].evidence = vec![late.clone()];
                    altered(record, &changed)
                } else {
                    let mut changed: crate::domain::AcceptanceEvaluation =
                        serde_json::from_slice(record.canonical_bytes()).unwrap();
                    changed.verdicts[0].evidence = vec![late.clone()];
                    changed.evidence_basis = vec![late.clone()];
                    altered(record, &changed)
                }
            } else if matches!(case, ChildProof::SubstitutedCitation)
                && record.object_id() == &child_seal_id
            {
                let mut substituted = child_seal.clone();
                let alternate = alternative.as_ref().unwrap();
                assert!(substituted.evidence.contains(alternate));
                assert!(!substituted.acceptance[0].evidence.contains(alternate));
                substituted.acceptance[0].evidence = vec![alternate.clone()];
                altered(record, &substituted)
            } else {
                record.clone()
            }
        })
        .collect();
    if matches!(case, ChildProof::ContractReverted) {
        assert_contract_revert_refused_natively(&origin.store, &child_seal, &original, &records);
    }
    if let Some(receipt) = &remote {
        let terminal = receipt.origin.as_ref().unwrap();
        records.push(envelope(&origin.store, &origin_id, terminal));
    }
    retain(&mut target.store, &pack(&origin_id, records));
    let request = request(&target, origin_id, seal_id, cuts);
    let actor = target.local_actor();
    let id = target
        .store
        .associate_imported_acceptance(&project(), &session(), &actor, &request, at(22))
        .unwrap();
    let summary = target
        .store
        .imported_acceptance_summary(&id, at(23))
        .unwrap();
    let refusal = match case {
        ChildProof::Original | ChildProof::Evaluated | ChildProof::ConflictedSourceWitness => None,
        ChildProof::LateCitation => Some(AcceptanceUseRefusal::CitationUnavailable),
        ChildProof::ContractReverted => Some(AcceptanceUseRefusal::EvaluationBasisMoved),
        ChildProof::Omitted => Some(AcceptanceUseRefusal::IncompleteClosure),
        ChildProof::SubstitutedCitation => Some(AcceptanceUseRefusal::EvaluationShape),
    };
    assert_eq!(summary.refusal, refusal, "{summary:?}");
    assert_eq!(summary.currently_eligible, refusal.is_none(), "{summary:?}");
    if remote.is_some() {
        origin.request.operation_key = "receiver-learns-child-conflict".into();
        origin.request.completion.run_id = "child-witness-run".into();
        origin.request.completion.result.verdict = RemoteRunVerdict::Fail;
        let conflict = origin.record(42);
        retain(
            &mut target.store,
            &pack(
                &request.origin,
                vec![envelope(
                    &origin.store,
                    &request.origin,
                    &conflict.operation,
                )],
            ),
        );
        let after = target.store.imported_acceptance_summary(&id, at(43));
        assert!(
            matches!(&after, Err(error) if error.to_string().contains("terminal execution is conflicted")),
            "{after:?}"
        );
    }
    assert!(
        !target
            .store
            .get_work_run(target.binding.run_id)
            .unwrap()
            .is_finished()
    );
}

fn assert_contract_revert_refused_natively(
    store: &SqliteStore,
    seal: &CompletionSeal,
    original: &EvidencePack,
    altered: &[RecordEnvelope],
) {
    assert!(store.completion_seal_evaluation(seal).unwrap().is_some());
    for (before, after) in original.records().iter().zip(altered) {
        if before.canonical_bytes() != after.canonical_bytes() {
            assert_eq!(before.object_id(), after.object_id());
            assert_eq!(after.kind(), RecordKind::WorkEvent);
            store
                .connection
                .execute(
                    "UPDATE objects SET canonical_json = ?1 WHERE object_id = ?2",
                    rusqlite::params![after.canonical_bytes(), after.object_id().as_str()],
                )
                .unwrap();
        }
    }
    let error = store.completion_seal_evaluation(seal).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("acceptance contract at the completion cut"),
        "{error}"
    );
}

fn record_child_source_check(
    origin: &mut Fixture,
    child: &crate::WorkItem,
    held: &WorkClaim,
) -> RemoteVerificationReceipt {
    let store = &mut origin.store;
    let mut request = origin.request.clone();
    request.operation_key = "child-source-witness".into();
    request.completion.run_id = "child-witness-run".into();
    request.completion.finished_at = Some(at(4));
    request.association.binding = ControlWorkBinding {
        work_id: child.work_id,
        run_id: held.run_id,
        claim_id: held.claim_id,
        claim_fence: held.fence,
        work_revision: child.revision,
        ..origin.binding.clone()
    };
    let token = store.resume_work_connection(&held.holder, at(4)).unwrap();
    let mut child_actor = actor("child-runner");
    child_actor.run_id = Some(held.run_id.0.to_string());
    store
        .bind_named_root(
            &project(),
            &held.holder,
            &token,
            HostSessionAuthority::Work,
            held.claim_id,
            held.fence,
            &origin.workspace,
            1,
            at(4),
            NamedRootBindingKind::Bound,
            None,
            &mut child_actor,
            "child-root",
            at(4),
        )
        .unwrap();
    let receipt = store
        .record_remote_verification(
            &project(),
            &held.holder,
            &token,
            HostSessionAuthority::Work,
            &child_actor,
            &request,
            at(4),
        )
        .unwrap();
    assert!(receipt.qualification.credited, "{receipt:?}");
    receipt
}

fn complete_evaluated_child(
    store: &mut SqliteStore,
    work: &crate::WorkItem,
    held: &WorkClaim,
    proof: &ObjectId,
    mut citations: Vec<ObjectId>,
    source_id: Option<crate::source::SourceId>,
) -> CompletionSeal {
    store
        .set_acceptance_evaluation_policy(
            &AcceptanceEvaluationPolicy {
                allowed_modes: vec![AcceptanceEvaluationMode::IndependentSession],
                ..Default::default()
            },
            &actor("policy-admin"),
            "enable-child-evaluation",
            None,
            at(4),
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    let cut = store
        .work_feed_head(&FeedId::RunExecution(held.run_id))
        .unwrap();
    let basis = store.acceptance_basis(work).unwrap();
    let receipt = store
        .record_acceptance_evaluation_registering(
            &RecordAcceptanceEvaluationRequest {
                project_id: project(),
                work_id: work.work_id,
                expected_work_revision: basis,
                evaluated_through: cut,
                mode: AcceptanceEvaluationMode::IndependentSession,
                execution_identity: None,
                parent_session: None,
                evaluator_model: None,
                source_basis: AcceptanceSourceBasis::from_declaration(source_id.clone()),
                verdicts: vec![CriterionVerdictInput {
                    criterion: 1,
                    verdict: AcceptanceVerdict::Pass,
                    basis: AcceptanceBasis::Judgment,
                    rationale: "the required child delivered its result".into(),
                    evidence: vec![proof.clone()],
                }],
                evaluator: actor("child-reviewer"),
                attempt_key: Some("evaluate-child".into()),
                recorded_at: at(4),
                supersedes: None,
            },
            &DevelopmentNoopRedactor,
            Some((&SessionId("child-reviewer".into()), at(4))),
        )
        .unwrap();
    citations.push(crate::storage::work::test_support::evidence(
        store,
        work,
        held,
        "child-runner",
        "child-evidence-after-evaluation",
        4,
    ));
    // Two metadata revisions leave the outcome unchanged at both endpoints.
    // The altered pack changes only the intervening snapshot.
    let mut work = work.clone();
    for (key, patch) in [
        (
            "mark-child",
            WorkRevisionPatch {
                add_labels: vec!["review-pending".into()],
                ..Default::default()
            },
        ),
        (
            "unmark-child",
            WorkRevisionPatch {
                remove_labels: vec!["review-pending".into()],
                ..Default::default()
            },
        ),
    ] {
        work = store
            .revise_work(
                &ReviseWorkRequest {
                    work_id: work.work_id,
                    expected_revision: work.revision,
                    patch,
                    authority: WorkPlanningAuthority::Claim {
                        run_id: held.run_id,
                        holder: held.holder.clone(),
                        claim_id: held.claim_id,
                        claim_fence: held.fence,
                    },
                    actor: actor("child-runner"),
                    idempotency_key: key.into(),
                    updated_at: at(4),
                },
                &DevelopmentNoopRedactor,
            )
            .unwrap();
    }
    let work = &work;
    checkpoint(
        store,
        work,
        held,
        "child-runner",
        "child-checkpoint",
        4,
        &citations,
    );
    let mut request = completion_request(work, held, "child-runner", proof, "child-complete", 4);
    request.evidence = citations;
    request.source_id = source_id;
    request.acceptance.clear();
    let seal = store
        .complete_work(&request, &DevelopmentNoopRedactor)
        .unwrap();
    assert_eq!(seal.acceptance_evaluation, Some(receipt.evaluation));
    store
        .set_acceptance_evaluation_policy(
            &AcceptanceEvaluationPolicy::default(),
            &actor("policy-admin"),
            "restore-parent-policy",
            None,
            at(4),
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    seal
}
