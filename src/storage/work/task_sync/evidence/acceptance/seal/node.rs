use crate::domain::{
    AcceptanceEvaluation, COMPLETION_ENVIRONMENT_SCHEMA_VERSION,
    COMPLETION_OBLIGATION_SCHEMA_VERSION, CompletionSeal, RootExecution, SCHEMA_VERSION,
    WorkCheckpoint, WorkEvent, WorkTransition,
};
use crate::storage::work::acceptance_evaluation::{
    contract::same_contract, seal_acceptance_matches_evaluation,
};
use crate::storage::work::task_sync::evidence::acceptance::{
    History, Refusal, Result, RootWorkFeedRow, invalid, params,
};
use crate::storage::work::task_sync::evidence::{store_error, verification};
use crate::{FeedId, ObjectId, WorkItem};
use rusqlite::OptionalExtension;

mod children;
mod obligations;

pub(super) fn validate(
    history: &History<'_>,
    id: &ObjectId,
    seen: &mut std::collections::BTreeSet<ObjectId>,
    budget: &mut crate::task_sync::evidence::limits::StagingBudget,
    depth: usize,
) -> Result<Option<Refusal>> {
    if depth > 1_024 || !seen.insert(id.clone()) {
        return Ok(Some(Refusal::IncompleteClosure));
    }
    let result = validate_node(history, id, seen, budget, depth);
    seen.remove(id);
    result
}

fn validate_node(
    history: &History<'_>,
    id: &ObjectId,
    seen: &mut std::collections::BTreeSet<ObjectId>,
    budget: &mut crate::task_sync::evidence::limits::StagingBudget,
    depth: usize,
) -> Result<Option<Refusal>> {
    let bytes = history.bytes(id, "completion_seal")?;
    budget
        .reserve(bytes.len())
        .map_err(crate::task_sync::evidence::EvidenceError::from)?;
    let seal: CompletionSeal = serde_json::from_slice(&bytes)?;
    if seal.restored || !seal.restored_child_completions.is_empty() {
        return Ok(Some(Refusal::ReportedCompletion));
    }
    if seal.schema_version != SCHEMA_VERSION
        || seal.obligation_schema_version != COMPLETION_OBLIGATION_SCHEMA_VERSION
        || seal.environment_schema_version != COMPLETION_ENVIRONMENT_SCHEMA_VERSION
        || !seal.drain.released_resource_leases.is_empty()
    {
        return Ok(Some(Refusal::IncompleteClosure));
    }
    let governing: WorkItem =
        history.load(&seal.accepted_work_revision_hash, "work_item_revision")?;
    // Planning may have been imported before this native run. Completion
    // provenance comes from the seal and its exact native event/root proof.
    if governing.project_id != *history.project
        || governing.work_id != seal.work_id
        || governing.root_id != seal.root_id
        || governing.revision != seal.accepted_work_revision
        || governing.acceptance.len() != seal.acceptance.len()
        || governing
            .acceptance
            .iter()
            .zip(&seal.acceptance)
            .any(|(criterion, result)| criterion != &result.criterion || !result.satisfied)
    {
        return Ok(Some(Refusal::GoverningContentDiffers));
    }
    let feed = FeedId::RunExecution(seal.run_id);
    let Some(cut) = history.cut(&feed) else {
        return Ok(Some(Refusal::OriginContextUnavailable));
    };
    if seal.completion_cut.feed != feed || seal.completion_cut.position > cut.through {
        return Ok(Some(Refusal::OriginContextDiffers));
    }
    // The native writer stores the seal as a linked object. Its Completed
    // event, validated below against the exact root predecessor, is the feed
    // member; the seal itself has no run-feed position.
    if let Some(refusal) = obligations::validate(
        history,
        &seal,
        &governing.acceptance_bindings,
        &feed,
        budget,
    )? {
        return Ok(Some(refusal));
    }
    if let Some(refusal) = proof_links(history, &seal, &feed)? {
        return Ok(Some(refusal));
    }
    if let Some(evaluation) = &seal.acceptance_evaluation
        && let Some(refusal) = evaluation_link(
            history,
            &seal,
            &governing,
            &feed,
            evaluation,
            budget,
            depth > 0,
        )?
    {
        return Ok(Some(refusal));
    }
    if history.cut(&FeedId::RootWork(seal.root_id)).is_none() {
        return Ok(Some(Refusal::OriginContextUnavailable));
    }
    let (root, completed_at) = match root_at_completion(history, id, &seal, budget)? {
        Ok(found) => found,
        Err(refusal) => return Ok(Some(refusal)),
    };
    children::validate(history, &seal, &root, completed_at, seen, budget, depth)
}

fn proof_links(
    history: &History<'_>,
    seal: &CompletionSeal,
    feed: &FeedId,
) -> Result<Option<Refusal>> {
    for evidence in &seal.evidence {
        let (kind, _) = verification::applicability::qualified_bytes(
            history.connection,
            history.project,
            &history.request.origin,
            evidence,
        )?;
        if !history.member(feed, evidence, &kind, seal.completion_cut.position)? {
            return Ok(Some(Refusal::IncompleteClosure));
        }
    }
    for result in &seal.acceptance {
        if !result.satisfied
            || result
                .evidence
                .iter()
                .any(|evidence| !seal.evidence.contains(evidence))
        {
            return Ok(Some(Refusal::BlockingVerdict));
        }
    }
    if let Some(checkpoint) = &seal.checkpoint {
        let _: WorkCheckpoint = history.load(checkpoint, "work_checkpoint")?;
    }
    for action in &seal.drain.reconciled_action_outcomes {
        verification::applicability::qualified_bytes(
            history.connection,
            history.project,
            &history.request.origin,
            action,
        )?;
    }
    Ok(None)
}

fn evaluation_link(
    history: &History<'_>,
    seal: &CompletionSeal,
    accepted: &WorkItem,
    feed: &FeedId,
    evaluation: &ObjectId,
    budget: &mut crate::task_sync::evidence::limits::StagingBudget,
    required_child: bool,
) -> Result<Option<Refusal>> {
    // A required child carries its own run and cut, even when the parent
    // has no evaluation. Use the newest evaluation in that exact cut.
    let latest: Option<(i64, String)> = history
        .connection
        .query_row(
            "SELECT position, object_id FROM work_task_sync_evidence_feed_members
         WHERE project_id = ?1 AND origin_id = ?2 AND feed = ?3
           AND position <= ?4 AND object_kind = 'acceptance_evaluation'
           AND withheld_reason IS NULL
         ORDER BY position DESC LIMIT 1",
            params![
                history.project.0,
                history.request.origin.as_str(),
                serde_json::to_string(feed)?,
                seal.completion_cut.position,
            ],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((position, _)) = latest.filter(|(_, id)| id == evaluation.as_str()) else {
        return Ok(Some(Refusal::OriginContextDiffers));
    };
    let record: AcceptanceEvaluation = history.load(evaluation, "acceptance_evaluation")?;
    if record.schema_version != SCHEMA_VERSION
        || record.project_id != *history.project
        || record.work_id != seal.work_id
        || record.root_id != seal.root_id
        || record.run_id != seal.run_id
        || record.evaluated_cut.feed != *feed
        || !(0..position).contains(&record.evaluated_cut.position)
    {
        return Ok(Some(Refusal::OriginContextDiffers));
    }
    if !record.all_pass() {
        return Ok(Some(Refusal::BlockingVerdict));
    }
    if !seal_acceptance_matches_evaluation(seal, &record) {
        return Ok(Some(Refusal::EvaluationShape));
    }
    // The requested evaluation's source and native citations were checked by
    // movement::inspect. A required child has its own evaluation and run.
    if required_child
        && (record.registered_input_decision.is_some() || record.registered_input_witness.is_some())
    {
        let Some(id) = &record.named_root_binding else {
            return Ok(Some(Refusal::OriginContextDiffers));
        };
        let root = history.load(id, "named_root_binding")?;
        super::super::movement::recorded_input_at_cut(history, &record, &root, feed)?;
    }
    for citation in record.verdicts.iter().flat_map(|verdict| &verdict.evidence) {
        let (kind, _) = verification::applicability::qualified_bytes(
            history.connection,
            history.project,
            &history.request.origin,
            citation,
        )?;
        if !matches!(
            kind.as_str(),
            "work_evidence"
                | "verification_evidence"
                | "environment_evidence"
                | crate::task_sync::evidence::consumption::CONSUMPTION_KIND
        ) || !history.member(feed, citation, &kind, record.evaluated_cut.position)?
        {
            return Ok(Some(Refusal::CitationUnavailable));
        }
        if required_child && kind == "verification_evidence" {
            let check: crate::domain::VerificationEvidence = history.load(citation, &kind)?;
            let (kind, bytes) = verification::applicability::qualified_bytes(
                history.connection,
                history.project,
                &history.request.origin,
                &check.producer_observation,
            )?;
            if verification::producer_terminal_conflicted(
                history.connection,
                &check.producer_observation,
                &kind,
                &bytes,
            )? {
                return Ok(Some(Refusal::CitationIneligible));
            }
        }
        if kind == crate::task_sync::evidence::consumption::CONSUMPTION_KIND {
            let source = record
                .source_basis
                .as_ref()
                .and_then(crate::domain::AcceptanceSourceBasis::source_id);
            let Some(source) = source else {
                return Ok(Some(Refusal::CitationIneligible));
            };
            if super::super::imported::validated_citation(
                history,
                accepted,
                source,
                &record,
                citation,
                &seal.completion_cut,
            )?
            .is_none()
            {
                return Ok(Some(Refusal::CitationIneligible));
            }
        }
    }
    // A child has no separate governing witness in the parent's request.
    // The run itself witnesses both exact snapshots and the contract between them.
    let mut judged = None;
    let mut accepted_is_exact = false;
    let mut contract_moved = false;
    let mut context_differs = false;
    let complete = history.walk(feed, seal.completion_cut.position, |at, id, kind| {
        if kind == "work_event" {
            let bytes = history.bytes(id, kind)?;
            budget
                .reserve(bytes.len())
                .map_err(crate::task_sync::evidence::EvidenceError::from)?;
            let event: WorkEvent = serde_json::from_slice(&bytes)?;
            context_differs |= event.project_id != record.project_id
                || event.work_id != record.work_id
                || event.root_id != record.root_id
                || event.run_id != Some(record.run_id)
                || event.work.work_id != record.work_id
                || event.work.project_id != record.project_id
                || event.work.root_id != record.root_id;
            accepted_is_exact = &event.work == accepted;
            if at < position {
                judged = Some(event.work);
            } else {
                contract_moved |= !same_contract(&event.work, accepted);
            }
        }
        Ok(())
    })?;
    if !complete {
        return Ok(Some(Refusal::OriginContextUnavailable));
    }
    let Some(judged) = judged else {
        return Ok(Some(Refusal::OriginContextDiffers));
    };
    if context_differs
        || !accepted_is_exact
        || judged.revision != record.work_revision
        || judged.active_run_id != Some(record.run_id)
        || judged.acceptance != record.criteria
        || crate::CanonicalObject::freeze(&judged)?.key() != &record.work_revision_hash
    {
        return Ok(Some(Refusal::OriginContextDiffers));
    }
    Ok((contract_moved || !same_contract(&judged, accepted))
        .then_some(Refusal::EvaluationBasisMoved))
}

fn root_at_completion(
    history: &History<'_>,
    id: &ObjectId,
    seal: &CompletionSeal,
    budget: &mut crate::task_sync::evidence::limits::StagingBudget,
) -> Result<std::result::Result<(RootExecution, i64), Refusal>> {
    let root_feed = FeedId::RootWork(seal.root_id);
    let Some(root_cut) = history.cut(&root_feed) else {
        return Ok(Err(Refusal::OriginContextUnavailable));
    };
    let mut completion = None;
    if !history.walk_work_events_with_withheld(&root_feed, root_cut.through, |row| match row {
        RootWorkFeedRow::Withheld(withheld) => Ok(withheld.work_id != seal.work_id),
        RootWorkFeedRow::Present(position, event_id, kind) => {
            if kind == "work_event" {
                let event: WorkEvent = history.load(event_id, kind)?;
                if matches!(&event.transition, WorkTransition::Completed { seal } if seal == id) {
                    if completion.is_some() {
                        return Err(invalid("foreign completion repeats its native event"));
                    }
                    completion = Some((event, position));
                }
            }
            Ok(true)
        }
    })? {
        return Ok(Err(Refusal::OriginContextUnavailable));
    }
    let Some((event, position)) = completion else {
        return Ok(Err(Refusal::IncompleteClosure));
    };
    crate::storage::work::completion::validate_seal_event_fields(seal, id, &event)?;
    let after = event
        .root_execution
        .as_ref()
        .ok_or_else(|| invalid("foreign completed root is unavailable"))?;
    crate::storage::work::root_state::verify_retained_completion_predecessor(
        &seal.root_execution,
        after,
        &history.load(&seal.root_execution.head, "work_root_delta")?,
        &history.load(&after.head, "work_root_delta")?,
    )?;
    let root = crate::storage::work::root_state::resolve_retained(&seal.root_execution, |id| {
        let bytes = history.bytes(id, "work_root_delta").map_err(store_error)?;
        budget
            .reserve(bytes.len())
            .map_err(crate::task_sync::evidence::EvidenceError::from)
            .map_err(|error| store_error(error.into()))?;
        Ok(serde_json::from_slice(&bytes)?)
    })?;
    if !root.run_ids.contains(&seal.run_id)
        || seal.actor.session_id.as_ref().is_none_or(|holder| {
            !root.expected_contributors.contains(holder)
                || !root.contributions.iter().any(|contribution| {
                    &contribution.participant == holder
                        && seal.checkpoint.as_ref() == Some(&contribution.object)
                })
        })
        || (seal.work_id == seal.root_id
            && crate::storage::work::planning::first_unaccounted_root_contributor(&root).is_some())
    {
        return Ok(Err(Refusal::IncompleteClosure));
    }
    for contribution in &root.contributions {
        verification::applicability::qualified_bytes(
            history.connection,
            history.project,
            &history.request.origin,
            &contribution.object,
        )?;
    }
    Ok(Ok((root, position)))
}
