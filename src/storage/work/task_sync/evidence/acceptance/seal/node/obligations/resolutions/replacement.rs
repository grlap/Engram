//! Reconstruct current obligation credit from the immutable completion cut.
use super::{
    CONSUMPTION_KIND, ConsumedProof, History, ImportedEvidenceConsumption, Result, context,
    definitions, matches_imported, movement, ordinary, verification,
};
use crate::domain::{
    CompletionSeal, VerificationEvidence, VerificationResult, VerificationSourceBasis,
    WorkObligation,
};
use crate::storage::work::completion::ForeignChange;
use crate::storage::work::task_sync::evidence::acceptance::imported::governing_at_cut;
use crate::{ObjectId, WorkItem};

pub(super) fn supports_at_completion(
    history: &History<'_>,
    seal: &CompletionSeal,
    obligation: &WorkObligation,
    original: &ImportedEvidenceConsumption,
) -> Result<bool> {
    let cut = &seal.completion_cut;
    let root = context::root_at(history, &cut.feed, seal.claim_id, cut.position)?;
    if crate::control::is_source_change_obligation(&obligation.rule) {
        let change = definitions::source(history, &obligation.triggering_observation)?;
        if context::classify(
            history,
            &cut.feed,
            root.as_ref(),
            &change,
            obligation.trigger_position.position,
        )? == ForeignChange::Displaced
        {
            return Ok(true);
        }
    }
    let item: WorkItem = history.load(&seal.accepted_work_revision_hash, "work_item_revision")?;
    let source = match &root {
        Some(root) => history.source_at(&cut.feed, cut.position, &root.event)?,
        None => None,
    };
    let source = source.as_ref().and_then(VerificationSourceBasis::source_id);
    let current = |record: &ImportedEvidenceConsumption| -> Result<bool> {
        Ok(source == Some(&record.source)
            && record.request.binding.claim_id == seal.claim_id
            && record.request.binding.claim_fence == seal.claim_fence
            && (matches!(record.proof, ConsumedProof::Verification { .. })
                || record.governing == item)
            && governing_at_cut(history, &item, record, &record.request.consumption, cut)?)
    };
    let bound = crate::control::acceptance_binding_criterion(&obligation.rule).is_some();
    let original_current = current(original)?;
    if original_current && !bound {
        return matches_imported(history, &cut.feed, obligation, original, true);
    }
    let original_at = movement::position(history, &cut.feed, &original.request.consumption)?;
    // An imported replacement must follow the newest native check of the
    // required kind, including a failed or unselected native check.
    let Some(native) = native_checks(history, seal, obligation, root.as_ref(), original_at)? else {
        return Ok(false);
    };
    if original_current && native.newest.is_none() {
        return matches_imported(history, &cut.feed, obligation, original, true);
    }
    let floor = native.newest.as_ref().map_or(original_at, |(at, _, _)| *at);
    if !original_current {
        for id in &seal.evidence {
            let (kind, _) = verification::applicability::qualified_bytes(
                history.connection,
                history.project,
                &history.request.origin,
                id,
            )?;
            if kind == CONSUMPTION_KIND && movement::position(history, &cut.feed, id)? > floor {
                let candidate: ImportedEvidenceConsumption = history.load(id, CONSUMPTION_KIND)?;
                if matches!(candidate.proof, ConsumedProof::Verification { .. })
                    && current(&candidate)?
                    && matches_imported(history, &cut.feed, obligation, &candidate, false)?
                {
                    return matches_imported(history, &cut.feed, obligation, &candidate, true);
                }
            }
        }
    }
    let Some((id, check)) = native.selected(history, true)? else {
        return Ok(false);
    };
    Ok((bound || seal.evidence.contains(&id))
        && check.binding.claim_id == seal.claim_id
        && check.binding.claim_fence == seal.claim_fence
        && check.result == VerificationResult::Passed
        && ordinary(history, &cut.feed, obligation, &id, cut, true, None)?)
}

struct NativeChecks {
    newest: Option<(i64, ObjectId, VerificationEvidence)>,
    newest_on_input: Option<(ObjectId, VerificationEvidence)>,
    judged_source: Option<crate::source::SourceId>,
}

fn native_checks(
    history: &History<'_>,
    seal: &CompletionSeal,
    obligation: &WorkObligation,
    root: Option<&context::Root>,
    original_at: i64,
) -> Result<Option<NativeChecks>> {
    let cut = &seal.completion_cut;
    let evaluation = if crate::control::acceptance_binding_criterion(&obligation.rule).is_some() {
        seal.acceptance_evaluation
            .as_ref()
            .map(|id| {
                history.load::<crate::domain::AcceptanceEvaluation>(id, "acceptance_evaluation")
            })
            .transpose()?
    } else {
        None
    };
    let judged_source = evaluation
        .as_ref()
        .and_then(|record| record.source_basis.as_ref())
        .and_then(crate::domain::AcceptanceSourceBasis::source_id);
    let mut newest = None;
    let mut newest_on_input = None;
    if !history.walk(&cut.feed, cut.position, |at, id, kind| {
        if kind == "verification_evidence" && at > original_at {
            let check: VerificationEvidence = history.load(id, kind)?;
            if check.check_kind == obligation.requirement.check_kind
                && obligation
                    .requirement
                    .check_fingerprint
                    .as_ref()
                    .is_none_or(|fp| fp == &check.check_fingerprint)
                && root.is_none_or(|root| {
                    at > root.position
                        && crate::storage::work::acceptance_evaluation::source::within_named_root(
                            &root.event,
                            &check.source_basis,
                        )
                })
            {
                if judged_source
                    .is_some_and(|source| check.source_basis.matches_measured_input(source))
                    && check.bound_from.is_none()
                {
                    let (kind, _) = verification::applicability::qualified_bytes(
                        history.connection,
                        history.project,
                        &history.request.origin,
                        &check.producer_observation,
                    )?;
                    if matches!(
                        kind.as_str(),
                        "registered_host_run" | crate::domain::REMOTE_VERIFICATION_ASSOCIATION_KIND
                    ) {
                        newest_on_input = Some((id.clone(), check.clone()));
                    }
                }
                newest = Some((at, id.clone(), check));
            }
        }
        Ok(())
    })? {
        return Ok(None);
    }
    Ok(Some(NativeChecks {
        newest,
        newest_on_input,
        judged_source: judged_source.cloned(),
    }))
}

impl NativeChecks {
    fn selected(
        self,
        history: &History<'_>,
        imported: bool,
    ) -> Result<Option<(ObjectId, VerificationEvidence)>> {
        let Some((_, id, check)) = self.newest else {
            return Ok(None);
        };
        // The binding selects the native check on its run feed. The evaluation
        // retains its own citations, which can name an earlier passing check.
        let (id, check) = if let Some(source) = self.judged_source.as_ref()
            && (!imported || check.result == VerificationResult::Passed)
            && !check.source_basis.matches_measured_input(source)
        {
            let (_, producer, _) = verification::applicability::candidate_facts_on(
                history.connection,
                history.project,
                &history.request.origin,
                &id,
            )?;
            if producer.has_registered_live_input(&check) {
                let Some(selected) = self.newest_on_input else {
                    return Ok(None);
                };
                selected
            } else {
                (id, check)
            }
        } else {
            (id, check)
        };
        Ok(Some((id, check)))
    }
}

/// Reconstruct the verification that carried a native criterion, independently
/// of its original resolution and the evaluation's own citations.
pub(super) fn native_binding_at_completion(
    history: &History<'_>,
    seal: &CompletionSeal,
    obligation: &WorkObligation,
    original: &ObjectId,
) -> Result<bool> {
    let cut = &seal.completion_cut;
    let root = context::root_at(history, &cut.feed, seal.claim_id, cut.position)?;
    let Some(native) = native_checks(history, seal, obligation, root.as_ref(), 0)? else {
        return Ok(false);
    };
    let judged_source = native.judged_source.clone();
    let Some((id, check)) = native.selected(history, false)? else {
        return Ok(false);
    };
    if check.result != VerificationResult::Passed {
        return Ok(false);
    }
    // The original was already validated at its resolution cut. If the
    // writer kept it, only its subsequent terminal history remains to check.
    let mut carried = id.clone();
    if id != *original
        && root.is_none()
        && check.applicability.is_none()
        && context::sources(history, &cut.feed, None, cut.position)?
            .latest_mutation
            .is_none()
    {
        let (_, producer, _) = verification::applicability::candidate_facts_on(
            history.connection,
            history.project,
            &history.request.origin,
            &id,
        )?;
        if producer.registered_git_basis(&check).is_none()
            && producer.registered_source_id_basis(&check).is_none()
        {
            carried.clone_from(original);
        }
    }
    if carried == *original {
        let (_, _, execution) = verification::applicability::candidate_facts_on(
            history.connection,
            history.project,
            &history.request.origin,
            original,
        )?;
        return match execution {
            Some(key) => Ok(!verification::union_on(history.connection, &key)?.conflicted),
            None => Ok(true),
        };
    }
    ordinary(
        history,
        &cut.feed,
        obligation,
        &id,
        cut,
        true,
        judged_source.as_ref(),
    )
}
