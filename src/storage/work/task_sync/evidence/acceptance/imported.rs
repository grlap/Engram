//! Follow explicit uses without replacing their original producing namespace.

use super::{History, Refusal, Result, same_governing};
use crate::domain::{
    AcceptanceBinding, AcceptanceEvaluation, AcceptanceEvaluationPolicy, CompletionSeal,
    SCHEMA_VERSION,
};
use crate::storage::work::acceptance_evaluation::contract::same_contract;
use crate::storage::work::task_sync::evidence::verification::applicability::{
    Destination, VerificationUse,
};
use crate::task_sync::evidence::acceptance::AcceptanceUseDecision;
use crate::task_sync::evidence::consumption::{
    CONSUMPTION_KIND, ConsumedProof, ImportedEvidenceConsumption,
};
use crate::{CanonicalObject, ObjectId, source::SourceId};

/// Read the consumption's original run before comparing a destination claim
/// across hosts. A label may change on that run, but a contract edit followed
/// by a revert still ends the interval in which the original proof applies.
pub(super) fn governing_matches(
    history: &History<'_>,
    item: &crate::WorkItem,
    record: &ImportedEvidenceConsumption,
    id: &ObjectId,
    cut: Option<&crate::FeedPosition>,
) -> Result<bool> {
    let Some(cut) = cut else {
        return same_governing(&record.governing, item);
    };
    if !governing_at_cut(history, item, record, id, cut)? {
        return Ok(false);
    }
    if let ConsumedProof::Verification {
        execution: Some(key),
        ..
    } = &record.proof
        && super::super::verification::union_on(history.connection, key)?.conflicted
    {
        return Ok(false);
    }
    Ok(true)
}

/// Whether the original use matched the contract and claim at the sealed cut.
pub(super) fn governing_at_cut(
    history: &History<'_>,
    item: &crate::WorkItem,
    record: &ImportedEvidenceConsumption,
    id: &ObjectId,
    cut: &crate::FeedPosition,
) -> Result<bool> {
    let binding = &record.request.binding;
    if &record.request.consumption != id
        || record.project_id != *history.project
        || binding.work_id != item.work_id
        || record.governing.work_id != binding.work_id
        || record.governing.revision != binding.work_revision
        || cut.feed != crate::FeedId::RunExecution(binding.run_id)
        || !same_contract(&record.governing, item)
        || !history.member(&cut.feed, id, CONSUMPTION_KIND, cut.position)?
        || super::movement::position(history, &cut.feed, id)? <= record.destination_cut
    {
        return Ok(false);
    }
    // The destination decision qualifies the source today. The original
    // consumption must also agree with its recorded decision and provenance.
    super::super::consumption::load_on(history.connection, id)?;
    let mut snapshot_matches = false;
    let mut claim_matches = false;
    let mut root_matches = false;
    let mut continuous = true;
    let complete = history.walk(&cut.feed, cut.position, |at, event_id, kind| {
        if kind == "named_root_binding" {
            let root: crate::domain::NamedRootBindingEvent = history.load(event_id, kind)?;
            root_matches = event_id == &record.named_root
                && root.claim_id == binding.claim_id
                && root.kind == crate::domain::NamedRootBindingKind::Bound;
        }
        if kind == "work_event" {
            let event: crate::domain::WorkEvent = history.load(event_id, kind)?;
            continuous &= event.project_id == record.project_id
                && event.work_id == binding.work_id
                && event.run_id == Some(binding.run_id)
                && event.work.work_id == binding.work_id
                && event.work.project_id == record.project_id;
            if let Some(claim) = &event.claim {
                claim_matches = claim.claim_id == binding.claim_id
                    && claim.fence == binding.claim_fence
                    && claim.holder == record.session_id
                    && claim.state == crate::domain::WorkClaimState::Active;
            }
            if at <= record.destination_cut {
                snapshot_matches = event.work == record.governing;
            } else {
                continuous &= same_contract(&event.work, &record.governing);
            }
        }
        if at >= record.destination_cut {
            continuous &= claim_matches && root_matches;
        }
        Ok(())
    })?;
    Ok(complete && snapshot_matches && continuous)
}

pub(super) fn verification(
    history: &History<'_>,
    destination: &Destination,
    source: &SourceId,
    id: &ObjectId,
    bound: Option<&AcceptanceBinding>,
    cut: Option<&crate::FeedPosition>,
) -> Result<bool> {
    let record: ImportedEvidenceConsumption = history.load(id, CONSUMPTION_KIND)?;
    if &record.source != source || !governing_matches(history, &destination.item, &record, id, cut)?
    {
        return Ok(false);
    }
    supporting_verification(history, destination, source, &record, bound)
}

/// Qualification for a particular observed criterion, after validating the
/// citation's own provenance. Other valid citations may supply its support.
pub(super) fn supporting_verification(
    history: &History<'_>,
    destination: &Destination,
    source: &SourceId,
    record: &ImportedEvidenceConsumption,
    bound: Option<&AcceptanceBinding>,
) -> Result<bool> {
    let ConsumedProof::Verification {
        origin,
        original,
        origin_cut,
        requirement,
        criterion,
        ..
    } = &record.proof
    else {
        return Ok(false);
    };
    if bound.is_some_and(|bound| {
        criterion != &Some(bound.criterion) || requirement != &bound.requirement
    }) {
        return Ok(false);
    }
    // Re-read the actual original producer and complete witnessed scope.
    super::super::verification::applicability::candidate_in_context(
        history.connection,
        history.project,
        origin,
        original,
        origin_cut,
    )?;
    let governing = CanonicalObject::freeze(&destination.item)?.key().clone();
    let context = VerificationUse {
        project: history.project,
        origin,
        original,
        binding: &history.request.binding,
        criterion: bound.map(|bound| bound.criterion),
        requirement: bound.map(|bound| &bound.requirement),
        governing: &governing,
        root: &destination.root,
        source,
    };
    for decision in &history.request.verification_decisions {
        if history.verification_supports(decision, &context)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Every cited imported use must be valid, even when a sibling citation
/// already supports the verdict. Keep its producing namespace for qualification.
pub(super) fn validated_citation(
    history: &History<'_>,
    item: &crate::WorkItem,
    source: &SourceId,
    evaluation: &AcceptanceEvaluation,
    id: &ObjectId,
    cut: &crate::FeedPosition,
) -> Result<Option<ImportedEvidenceConsumption>> {
    let record: ImportedEvidenceConsumption = history.load(id, CONSUMPTION_KIND)?;
    if record.schema_version != SCHEMA_VERSION
        || &record.request.consumption != id
        || record.project_id != *history.project
        || record.request.binding.run_id != evaluation.run_id
        || record.request.binding.work_id != evaluation.work_id
        || &record.source != source
        || CanonicalObject::freeze(&record.governing)?.key() != &record.governing_fingerprint
        || !governing_matches(history, item, &record, id, Some(cut))?
    {
        return Ok(None);
    }
    if let ConsumedProof::Acceptance { origin, proof } = &record.proof {
        // Outer run, contract, source and cut checks above still apply to
        // every citation. Only the immutable inner destination is reusable.
        let key = (history.request.origin.clone(), id.clone());
        if history.qualified_citations.borrow().contains(&key) {
            return Ok(Some(record));
        }
        let decision: AcceptanceUseDecision =
            history.load(&record.request.decision, "task_sync_acceptance_use")?;
        if decision.refusal.is_some()
            || &decision.request.origin != origin
            || &decision.request.proof != proof
            || decision.request.binding != record.request.binding
        {
            return Ok(None);
        }
        // This is a citation of the middle host's qualification. Recheck the
        // original proof and its producer facts at that historical destination.
        let root = history.load(&record.named_root, "named_root_binding")?;
        let Some(basis) = history.source_at(&cut.feed, record.destination_cut, &root)? else {
            return Ok(None);
        };
        if basis.source_id() != Some(source) {
            return Ok(None);
        }
        let destination = Destination {
            item: record.governing.clone(),
            root: record.named_root.clone(),
            cut: record.destination_cut,
            basis,
        };
        let mut nested = history.nested(&decision.request)?;
        nested.decision_issuer = Some(history.request.origin.clone());
        if super::inspect(&nested, &destination, &record.policy, source)?.is_some() {
            return Ok(None);
        }
        history.qualified_citations.borrow_mut().insert(key);
    }
    Ok(Some(record))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn acceptance(
    history: &History<'_>,
    destination: &Destination,
    policy: &AcceptanceEvaluationPolicy,
    source: &SourceId,
    seal: &CompletionSeal,
    id: &ObjectId,
    selected: &mut bool,
) -> Result<Option<Refusal>> {
    let record: ImportedEvidenceConsumption = history.load(id, CONSUMPTION_KIND)?;
    let ConsumedProof::Acceptance { origin, proof } = &record.proof else {
        return Ok(None);
    };
    if *selected
        || record.request.binding.work_id != seal.work_id
        || record.request.binding.run_id != seal.run_id
        || &record.source != source
        || !same_governing(&record.governing, &destination.item)?
    {
        return Ok(Some(Refusal::OriginContextDiffers));
    }
    let decision: AcceptanceUseDecision =
        history.load(&record.request.decision, "task_sync_acceptance_use")?;
    if decision.refusal.is_some()
        || &decision.request.origin != origin
        || &decision.request.proof != proof
        || decision.request.binding != record.request.binding
    {
        return Ok(Some(Refusal::IncompleteClosure));
    }
    // Only the new assessment context changes. Original proof ids, cuts and
    // origin remain the recorded immutable request; no stored bytes change.
    let mut request = decision.request;
    request.binding = history.request.binding.clone();
    request
        .verification_decisions
        .clone_from(&history.request.verification_decisions);
    let nested = history.nested(&request)?;
    if let Some(refusal) = super::inspect(&nested, destination, policy, source)? {
        return Ok(Some(refusal));
    }
    let mut results = match &request.proof {
        super::HistoricalProof::Evaluation { evaluation, .. } => {
            crate::storage::work::acceptance_evaluation::derive_acceptance_results(
                &nested.load(evaluation, "acceptance_evaluation")?,
                record.actor.assurance,
            )
        }
        super::HistoricalProof::NativeCompletion { seal, .. } => {
            nested
                .load::<CompletionSeal>(seal, "completion_seal")?
                .acceptance
        }
    };
    for result in &mut results {
        result.evidence = vec![id.clone()];
    }
    if results != seal.acceptance {
        return Ok(Some(Refusal::EvaluationShape));
    }
    *selected = true;
    Ok(None)
}
