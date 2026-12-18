use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, Transaction, params};

use super::super::{SqliteStore, StaleRecoveryContext, StoreError};
use super::execution::{
    ensure_restored_execution_state, ensure_run_evidence, live_handoff_on,
    validate_gate_evidence_chain, validate_work_evidence_event_phase_on,
};
use super::feeds::{
    append_to_work_feeds, append_work_event, checkpoint_feed_end, current_run_feed_cut_on,
    expire_handoff_offers, inspect_work_request, latest_claim_release_on,
    latest_named_root_binding_on, latest_named_root_sighting_on, latest_source_mutation_on,
    latest_unlocated_source_change_on, load_source_observation_on, load_typed_work_object,
    named_root_event_on, replay_operation, request_object, run_feed_position_for_object_on,
    verify_anchored_memory_feeds,
};
use super::integrity::{
    combined_graph_is_acyclic_with_dependency, expected_environment_projection,
    expected_verification_projection, verify_blocker_rows, verify_canonical_work_rows,
    verify_completion_rows, verify_evidence_rows, verify_json_projection, verify_obligation_rows,
    verify_prerequisite_rows, verify_restored_evidence_rows, verify_work_catalog_projections,
    verify_work_feed_integrity, verify_work_protocol_attempts, verify_work_scalar_bindings,
};
use super::planning::{
    add_root_contribution, apply_work_relation_transition, assert_actor_session, assert_revision,
    encode_state, expect_root_contributor, first_unaccounted_root_contributor, normalize_text,
    persist_claim, persist_operation_result, persist_root_execution, persist_work_item,
    persist_work_run, unique_hashes, validate_live_claim_on, waive_root_contributor,
    work_relation_fingerprint,
};
use super::query::{
    active_root_execution, active_root_execution_optional, completion_recovery_snapshot_on,
    feed_parts, incomplete_prerequisite_projections, latest_canonical_work_event_for_item_optional,
    load_root_execution, load_root_execution_with_ref, load_work_claim_optional, load_work_item,
    load_work_run, parse_work_id, parse_work_run_id, work_completed_by_restored_record_on,
};
use super::{
    CompleteWorkStorageResult, EvidenceProjectionRow, MAX_COMPLETION_ENVIRONMENT_EVIDENCE,
    MAX_OPEN_COMPLETION_OBLIGATIONS, ObligationProjectionRow, WorkEventDraft, WorkObligationRecord,
    WorkObligationWaiverFingerprint, WorkRelationBasis, WorkRelationBlockerBasis,
    empty_work_relation_basis,
};
#[cfg(test)]
use crate::domain::{EnvironmentEvidence, ExecutionObservation};
use crate::{
    CanonicalObject, ObjectId, RestoredRecord,
    domain::{
        AcceptanceResult, COMPLETION_ENVIRONMENT_SCHEMA_VERSION,
        COMPLETION_OBLIGATION_SCHEMA_VERSION, ChildRequirement, CompleteWorkRequest,
        CompletionObligationBinding, CompletionSeal, ControlWorkBinding, DisposeWorkRequest,
        FeedId, FeedPosition, MemoryAssertionEvent, MemoryVersion, NamedRootBindingEvent,
        NamedRootBindingKind, OpenWorkObligation, ReopenWorkRequest, RequiredChildWaiver,
        RootExecution, RootExecutionId, RootExecutionState, SCHEMA_VERSION, SessionId,
        VerificationEvidence, WaiveRequiredChildRequest, WaiveWorkObligationRequest, WorkBlocker,
        WorkCheckpoint, WorkClaim, WorkClaimId, WorkClaimState, WorkCompletionRecoveryCause,
        WorkDisposition, WorkEvent, WorkEvidence, WorkEvidenceKind, WorkHandoffOffer, WorkId,
        WorkItem, WorkLifecycle, WorkObligation, WorkObligationId, WorkObligationResolution,
        WorkObligationResolutionEvent, WorkObligationState, WorkRun, WorkRunId, WorkRunState,
        WorkTransition,
    },
    memory::Redactor,
};

mod acceptance_bindings;
pub(super) use acceptance_bindings::bound_import_superseded_on;
mod binding_construction;
#[cfg(test)]
use acceptance_bindings::binding_freshness_mismatch;
use acceptance_bindings::{bind_acceptance_to_obligations_on, bound_live_input_consumed_on};
pub(super) use binding_construction::{
    apply_successor_binding_obligations_on, plan_binding_obligation_identities_on,
};
mod assessment;
pub(crate) use assessment::{
    AssessmentBoundary, RecordedObligationEnd, VerificationAssessment,
    VerificationObligationAssessment,
};
mod child_barriers;
mod child_resolutions;
pub(super) use child_resolutions::validate_retained_resolution;
mod landings;
pub use landings::RecordedLanding;
mod lifecycle;
pub(super) use lifecycle::{is_import_retired_on, reopen_successor_on};
mod named_root;
mod obligation_audit;
mod obligation_facts;
pub(super) use obligation_audit::ObligationAudit;
pub(crate) use obligation_facts::{binding_trigger_matches, source_trigger_matches};
mod obligation_guidance;
pub(super) use obligation_guidance::finished_run_cut_on;
pub(crate) use obligation_guidance::{
    criteria_without_evidence_link, unlinked_criteria_owe_bound_check,
};
use obligation_guidance::{
    require_expected_obligations_with_filter_on, require_projected_obligations_on,
};
mod imported;
mod projections;
pub(in crate::storage::work) use imported::append_on as append_imported_evidence_on;
pub(in crate::storage::work) use imported::validate_acceptance_on as validate_imported_acceptance_on;
mod repeat;
pub(in crate::storage) use repeat::newest_change_repeated_on;
#[cfg(test)]
pub(in crate::storage) use repeat::source_revision_repeats_on;
mod root_binding;

use named_root::{
    NamedRootContext, displaced_source_changes_on, displaces_on, named_root_context_on,
    refuse_unresolved_named_root_changes_on, resolve_source_change_obligations_on,
};

pub(super) use named_root::named_root_at_cut_on;
pub(crate) use named_root::{
    ForeignChange, classify_change_with_history, foreign_change_may_match,
};
pub(super) use root_binding::{
    validate_seal_event_fields, validate_seal_root_event, validate_stored_seal_root,
};

#[cfg(test)]
pub(super) use child_barriers::validate_completion_seal_children_on;
pub(super) use child_barriers::{
    AncestorExecutionState, ancestors_admit_execution, blocking_ancestor_on, feed_head,
    first_blocking_ancestor, live_descendant_execution_authority,
    run_uses_active_root_execution_in_scope, validate_completion_seal_children_with_cache_on,
    validated_required_child_waivers, work_is_ancestor_of, work_run_uses_active_root_execution,
};
use child_barriers::{
    refuse_completed_ancestor, required_child_seals, required_restored_child_completions,
    unfinished_optional_children, verify_required_child_waiver_bindings,
};

#[cfg(test)]
mod tests;

impl SqliteStore {
    /// Completes one run only after acceptance, evidence, graph, and fence checks.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when authority is stale, acceptance is incomplete,
    /// evidence is invalid, graph barriers remain, or persistence fails.
    pub fn complete_work<R: Redactor>(
        &mut self,
        request: &CompleteWorkRequest,
        redactor: &R,
    ) -> Result<CompletionSeal, StoreError> {
        match self.complete_work_internal(request, redactor, None)? {
            CompleteWorkStorageResult::Completed(seal) => Ok(*seal),
            CompleteWorkStorageResult::Recovery(_) => Err(StoreError::InvalidWorkProjection(
                "core completion unexpectedly returned an ambient recovery receipt".into(),
            )),
        }
    }

    pub(crate) fn complete_work_for_protocol<R: Redactor>(
        &mut self,
        request: &CompleteWorkRequest,
        redactor: &R,
        explicit_evidence: &[ObjectId],
    ) -> Result<CompleteWorkStorageResult, StoreError> {
        self.complete_work_internal(request, redactor, Some(explicit_evidence))
    }

    fn complete_work_internal<R: Redactor>(
        &mut self,
        request: &CompleteWorkRequest,
        redactor: &R,
        protocol_evidence: Option<&[ObjectId]>,
    ) -> Result<CompleteWorkStorageResult, StoreError> {
        let return_recovery = protocol_evidence.is_some();
        inspect_work_request(redactor, request, &request.actor)?;
        assert_actor_session(&request.actor, &request.holder)?;
        if let Some(landing) = &request.landing {
            landing.validate().map_err(StoreError::InvalidWork)?;
        }
        let request_object = request_object(request)?;
        let replay_exists = {
            let snapshot = self.connection.unchecked_transaction()?;
            replay_operation::<CompletionSeal>(
                &snapshot,
                "complete_work",
                &request.idempotency_key,
                request_object.key(),
            )?
            .is_some()
        };
        let retired_declaration = request.source_fingerprint.is_some();
        let needs_live_input = !replay_exists
            && !retired_declaration
            && super::query::on_one_snapshot(&self.connection, |connection| {
                completion_needs_live_input_on(connection, request)
            })?;
        let currency = if needs_live_input {
            super::registered_commit_currency::LiveCurrency::measure(
                self,
                request.work_id,
                request.run_id,
            )?
        } else {
            super::registered_commit_currency::LiveCurrency::default()
        };
        let imported_uses = if replay_exists || retired_declaration {
            None
        } else {
            super::task_sync::evidence::consumption::measure_selected_on(
                &self.connection,
                request.work_id,
                request.run_id,
                &request.evidence,
                true,
                &currency,
            )?
        };
        let transaction = self.begin_work_mutation()?;
        if let Some(seal) = replay_operation::<CompletionSeal>(
            &transaction,
            "complete_work",
            &request.idempotency_key,
            request_object.key(),
        )? {
            transaction.commit()?;
            Self::journal_claim_ended(request);
            return Ok(CompleteWorkStorageResult::Completed(Box::new(seal)));
        }
        if retired_declaration {
            return Err(StoreError::WorkCompletionRefused {
                work: request.work_id,
                reason:
                    "source_fingerprint is retired; declare the complete source_id being judged"
                        .into(),
            });
        }
        crate::domain::AcceptanceSourceBasis::validate_declaration(request.source_id.as_ref())?;
        expire_handoff_offers(
            &transaction,
            request.run_id,
            request.completed_at,
            &request.actor,
        )?;
        let (mut item, mut run, mut claim) = validate_live_claim_on(
            &transaction,
            request.work_id,
            request.run_id,
            request.expected_work_revision,
            &request.holder,
            request.claim_id,
            request.claim_fence,
            request.completed_at,
            false,
        )?;
        if !currency.active() && completion_needs_live_input_on(&transaction, request)? {
            return Err(StoreError::WorkCompletionRefused {
                work: item.work_id,
                reason: "completion requirements changed before the Git decision; read the current item and retry".into(),
            });
        }
        let offered_handoffs = transaction.query_row(
            "SELECT COUNT(*) FROM work_handoff_offers WHERE run_id = ?1 AND state = 'offered'",
            [run.run_id.0.to_string()],
            |row| row.get::<_, i64>(0),
        )?;
        if offered_handoffs != 0 {
            return Err(StoreError::InvalidWorkProjection(
                "completion cannot terminalize a run with an offered handoff".into(),
            ));
        }
        let has_active_blockers: bool = transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM work_blockers WHERE work_id = ?1 AND state = 'active')",
            [item.work_id.0.to_string()],
            |row| row.get(0),
        )?;
        if has_active_blockers {
            return Err(StoreError::WorkCompletionRefused {
                work: item.work_id,
                reason: "one or more explicit blockers remain active".into(),
            });
        }
        let checkpoint =
            run.last_checkpoint
                .clone()
                .ok_or_else(|| StoreError::WorkCompletionRefused {
                    work: item.work_id,
                    reason: "the current run has no checkpoint".into(),
                })?;
        let checkpoint_value: WorkCheckpoint =
            load_typed_work_object(&transaction, &checkpoint, "work_checkpoint")?;
        if checkpoint_value.work_id != item.work_id
            || checkpoint_value.run_id != run.run_id
            || checkpoint_value.claim_id != claim.claim_id
            || checkpoint_value.claim_fence != claim.fence
        {
            return Err(StoreError::WorkCompletionRefused {
                work: item.work_id,
                reason: "the latest checkpoint was not written under the completing claim fence"
                    .into(),
            });
        }
        let evidence = unique_hashes(&request.evidence);
        if evidence.is_empty() {
            return Err(StoreError::WorkCompletionRefused {
                work: item.work_id,
                reason: "completion requires at least one evidence object".into(),
            });
        }
        ensure_run_evidence(&transaction, run.run_id, &evidence)?;
        if !evidence
            .iter()
            .all(|hash| checkpoint_value.evidence.contains(hash))
        {
            return Err(StoreError::WorkCompletionRefused {
                work: item.work_id,
                reason:
                    "the final checkpoint does not acknowledge every completion evidence object"
                        .into(),
            });
        }
        let acceptance_policy = SqliteStore::load_acceptance_evaluation_policy_on(&transaction)?;
        let imported_uses = super::task_sync::evidence::consumption::reselect_on(
            &transaction,
            request.work_id,
            request.run_id,
            &evidence,
            true,
            imported_uses,
        )?;
        let explicit_evidence = protocol_evidence.unwrap_or(&evidence);
        let native_evaluation = if acceptance_policy.is_evaluated()
            && !imported_uses
                .as_ref()
                .is_some_and(|uses| uses.has_selected_acceptance(explicit_evidence))
        {
            if !request.acceptance.is_empty() {
                return Err(StoreError::WorkCompletionRefused {
                    work: item.work_id,
                    reason: "explicit acceptance results are not accepted under an evaluated acceptance policy; record an acceptance evaluation with evaluate instead".into(),
                });
            }
            let assessment = super::acceptance_evaluation::assess_live_on(
                &transaction,
                &item,
                run.run_id,
                &acceptance_policy,
                request.source_id.as_ref(),
                &currency,
            )?;
            // A fresh, all-pass evaluation is the only path to a sealed vector;
            // everything else is a recovery cause the evaluator must resolve.
            let outcome: Result<
                (Vec<AcceptanceResult>, ObjectId),
                (WorkCompletionRecoveryCause, StaleRecoveryContext),
            > = match assessment {
                super::acceptance_evaluation::AcceptanceEvaluationAssessment::Absent => Err((
                    WorkCompletionRecoveryCause::MissingAcceptanceEvaluation {
                        criterion: item.acceptance.first().cloned().unwrap_or_default(),
                    },
                    StaleRecoveryContext::default(),
                )),
                super::acceptance_evaluation::AcceptanceEvaluationAssessment::Stale(
                    reason,
                    context,
                ) => Err((
                    WorkCompletionRecoveryCause::AcceptanceEvaluationStale { reason },
                    context,
                )),
                super::acceptance_evaluation::AcceptanceEvaluationAssessment::Fresh {
                    hash,
                    evaluation,
                } => match super::acceptance_evaluation::blocking_cause(&evaluation) {
                    Some(cause) => Err((cause, StaleRecoveryContext::default())),
                    None => Ok((
                        super::acceptance_evaluation::derive_acceptance_results(
                            &evaluation,
                            request.actor.assurance,
                        ),
                        hash,
                    )),
                },
            };
            match outcome {
                Ok((derived, hash)) => {
                    // The evaluation froze its own run-evidence selection when
                    // it was recorded; shape, coverage, and assurance are
                    // re-checked against the item being sealed, and the
                    // closure invariant still holds: every citation the sealed
                    // vector carries must be named by the completion evidence
                    // set the checkpoint acknowledged.
                    let derived = normalize_completion_acceptance_shape(
                        &item,
                        &derived,
                        request.actor.assurance,
                    )?;
                    ensure_acceptance_citations_within(&item, &evidence, &derived)?;
                    Some((derived, hash))
                }
                Err((cause, context)) if return_recovery => {
                    let recovery = completion_recovery_snapshot_on(
                        &transaction,
                        &item,
                        run.run_id,
                        cause,
                        context,
                    )?;
                    return Ok(CompleteWorkStorageResult::Recovery(recovery));
                }
                Err((cause, context)) => {
                    return Err(StoreError::WorkCompletionRecoveryRequired {
                        work: item.work_id,
                        cause,
                        context: Box::new(context),
                    });
                }
            }
        } else {
            None
        };
        let selected_imports = imported::select_on(
            &transaction,
            request,
            imported_uses,
            if acceptance_policy.is_evaluated() && native_evaluation.is_none() {
                explicit_evidence
            } else {
                &evidence
            },
            native_evaluation
                .as_ref()
                .map(|(results, _)| results.as_slice()),
        )?;
        let imported_acceptance = &selected_imports.acceptance;
        let (acceptance_results, acceptance_evaluation) =
            if let Some((derived, hash)) = native_evaluation {
                (derived, Some(hash))
            } else if let Some(imported) = imported_acceptance {
                (
                    imported::derive_on(&item, request, &evidence, &imported.results)?,
                    None,
                )
            } else {
                let results = match validate_acceptance(
                    &item,
                    &evidence,
                    &request.acceptance,
                    request.actor.assurance,
                ) {
                    Ok(value) => value,
                    Err(StoreError::WorkCompletionRecoveryRequired { cause, context, .. })
                        if return_recovery =>
                    {
                        let recovery = completion_recovery_snapshot_on(
                            &transaction,
                            &item,
                            run.run_id,
                            cause,
                            *context,
                        )?;
                        return Ok(CompleteWorkStorageResult::Recovery(recovery));
                    }
                    Err(error) => return Err(error),
                };
                (results, None)
            };
        let acceptance = acceptance_results;
        let evaluation = acceptance_evaluation
            .as_ref()
            .map(|id| {
                load_typed_work_object::<crate::domain::AcceptanceEvaluation>(
                    &transaction,
                    id,
                    "acceptance_evaluation",
                )
            })
            .transpose()?;
        let mut live_commit_consumed = !selected_imports.current_verifications.is_empty();
        if let Some(evaluation) = &evaluation {
            live_commit_consumed |= evaluation.registered_input_decision.is_some();
            // The evaluation's source witness can be independent of both the
            // verdict citations and the verification selected by a binding.
            if let Some(witness) = evaluation
                .registered_input_decision
                .as_ref()
                .map(|decision| &decision.verification)
                .or(evaluation.registered_input_witness.as_ref())
            {
                let checked: VerificationEvidence =
                    load_typed_work_object(&transaction, witness, "verification_evidence")?;
                acceptance_bindings::require_clear_terminal_on(
                    &transaction,
                    item.work_id,
                    witness,
                    &checked.producer_observation,
                )?;
            }
            live_commit_consumed |= acceptance_bindings::check_retired_obligations_on(
                &transaction,
                &claim,
                &selected_imports,
                &evidence,
                &currency,
            )?;
        }
        for citation in acceptance
            .iter()
            .filter(|result| result.satisfied)
            .flat_map(|result| &result.evidence)
        {
            let kind: Option<String> = transaction
                .query_row(
                    "SELECT object_kind FROM objects WHERE object_id=?1",
                    [citation.as_str()],
                    |row| row.get(0),
                )
                .optional()?;
            if kind.as_deref() != Some("verification_evidence") {
                continue;
            }
            let live = currency.check_on(&transaction, citation)?;
            if !live && evaluation.is_none() {
                continue;
            }
            let checked: VerificationEvidence =
                load_typed_work_object(&transaction, citation, "verification_evidence")?;
            if evaluation.is_some() {
                acceptance_bindings::require_clear_terminal_on(
                    &transaction,
                    item.work_id,
                    citation,
                    &checked.producer_observation,
                )?;
            }
            if live {
                live_commit_consumed = true;
                let declared = crate::domain::AcceptanceSourceBasis::from_declaration(
                    request.source_id.clone(),
                );
                if declared.as_ref().is_some_and(|declared| {
                    !declared
                        .identity
                        .same_source(&checked.source_basis.identity)
                }) {
                    let remedy = if checked.source_basis.source_id().is_some() {
                        "supply the check's complete source_id, or omit the declaration for unevaluated completion"
                    } else {
                        "omit the declaration for unevaluated completion, or run and cite a new check that records a complete source_id"
                    };
                    return Err(StoreError::WorkCompletionRefused {
                        work: item.work_id,
                        reason: format!(
                            "completion declares an input other than its current registered check; {remedy}"
                        ),
                    });
                }
            }
        }
        let drain = request.drain.clone();
        if !drain.reconciled_action_outcomes.is_empty()
            || !drain.released_resource_leases.is_empty()
        {
            return Err(StoreError::WorkCompletionRefused {
                work: item.work_id,
                reason: "V1 completion drain accepts only a zero-linked-state attestation: action outcomes are not yet linked to work runs, and the historical resource-lease drain field must be empty".into(),
            });
        }
        let incomplete = incomplete_prerequisite_projections(&transaction, item.work_id)?;
        if !incomplete.is_empty() {
            return Err(StoreError::WorkCompletionRefused {
                work: item.work_id,
                reason: format!("prerequisites remain incomplete: {incomplete:?}"),
            });
        }
        let (mut root_execution, pre_seal_root) =
            load_root_execution_with_ref(&transaction, run.root_execution_id)?;
        let (required_child_seals, child_seal_is_restored) =
            required_child_seals(&transaction, item.work_id, run.root_execution_id)?;
        let restored_child_completions =
            required_restored_child_completions(&transaction, item.work_id)?;
        let required_child_waivers =
            validated_required_child_waivers(&transaction, item.work_id, &root_execution)?;
        let required_child_resolutions =
            super::child_resolution::required_successor_resolutions_on(
                &transaction,
                item.work_id,
                run.root_execution_id,
                &required_child_waivers
                    .iter()
                    .map(|waiver| waiver.work_id)
                    .collect(),
            )?;
        let unfinished_optional_children =
            unfinished_optional_children(&transaction, item.work_id)?;
        let required_child_count = transaction.query_row(
            "SELECT COUNT(*) FROM work_items child
             WHERE child.parent_id = ?1
               AND child.child_requirement = 'required'",
            [item.work_id.0.to_string()],
            |row| row.get::<_, i64>(0),
        )?;
        if usize::try_from(required_child_count).ok()
            != Some(
                required_child_seals.len()
                    + restored_child_completions.len()
                    + required_child_waivers.len()
                    + required_child_resolutions.len(),
            )
        {
            let sealed_children = required_child_seals
                .iter()
                .map(|hash| {
                    load_typed_work_object::<CompletionSeal>(&transaction, hash, "completion_seal")
                        .map(|seal| seal.work_id)
                })
                .collect::<Result<HashSet<_>, StoreError>>()?;
            let waived_children = required_child_waivers
                .iter()
                .map(|waiver| waiver.work_id)
                .collect::<HashSet<_>>();
            let restored_children = restored_child_completions
                .iter()
                .map(|hash| {
                    load_typed_work_object::<RestoredRecord>(
                        &transaction,
                        hash,
                        "work_restored_record",
                    )
                    .map(|record| record.work_id)
                })
                .collect::<Result<HashSet<_>, StoreError>>()?;
            let mut statement = transaction.prepare(
                "SELECT work_id FROM work_items
                 WHERE parent_id = ?1 AND child_requirement = 'required'
                 ORDER BY work_id",
            )?;
            let required_children = statement
                .query_map([item.work_id.0.to_string()], |row| row.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            drop(statement);
            let child = required_children
                .into_iter()
                .map(|value| parse_work_id(&value))
                .collect::<Result<Vec<_>, StoreError>>()?
                .into_iter()
                .find(|child| {
                    !sealed_children.contains(child)
                        && !restored_children.contains(child)
                        && !waived_children.contains(child)
                        && !required_child_resolutions
                            .iter()
                            .any(|resolution| resolution.work_id() == *child)
                })
                .ok_or_else(|| {
                    StoreError::InvalidWorkProjection(
                        "required-child barrier count disagrees with its accounted identities"
                            .into(),
                    )
                })?;
            let child_item = load_work_item(&transaction, child)?;
            if child_item.lifecycle == WorkLifecycle::Completed {
                return Err(StoreError::InvalidWorkProjection(format!(
                    "completed required child {child:?} has no completion seal in the active root execution"
                )));
            }
            let cause = WorkCompletionRecoveryCause::RequiredChildUnsealed { child };
            if return_recovery {
                let recovery = completion_recovery_snapshot_on(
                    &transaction,
                    &item,
                    run.run_id,
                    cause,
                    StaleRecoveryContext::default(),
                )?;
                return Ok(CompleteWorkStorageResult::Recovery(recovery));
            }
            return Err(StoreError::WorkCompletionRecoveryRequired {
                work: item.work_id,
                cause,
                context: Box::default(),
            });
        }
        let run_feed = FeedId::RunExecution(run.run_id);
        let checkpoint_cut =
            checkpoint_feed_end(checkpoint_value.acknowledged_run_position.position)?;
        if checkpoint_value.acknowledged_run_position.feed != run_feed
            || checkpoint_cut != feed_head(&transaction, &run_feed)?
        {
            return Err(StoreError::WorkCompletionRefused {
                work: item.work_id,
                reason: "the final checkpoint does not reach the current pre-seal run-feed cut"
                    .into(),
            });
        }
        // The stock source-change rule records rather than blocks. The
        // source-change obligations still open here are resolved after the
        // checkpoint and inside the sealed cut: the stock rule's are waived in
        // the completing actor's name, a pre-binding foreign change is displaced
        // under any source-change rule, and the changes a named root holds open
        // stay open for the refusal that follows. So the seal still binds only
        // terminal obligations, and the untested or displaced change stays on
        // record. A refusal below rolls these resolutions back with the rest,
        // and a recovery answer is read from the state before them.
        transaction.execute_batch(&format!("SAVEPOINT {UNTESTED_WAIVERS_SAVEPOINT}"))?;
        resolve_live_registered_obligations_on(
            &transaction,
            &item,
            run.run_id,
            &currency,
            &request.actor,
            request.completed_at,
        )?;
        // A bound criterion can consume a live check without the caller
        // citing it directly. Preflight only that live source decision;
        // full binding validation keeps its original position below.
        let binding_cut = current_run_feed_cut_on(&transaction, run.run_id)?;
        live_commit_consumed |=
            bound_live_input_consumed_on(&transaction, &item, &claim, &binding_cut, &currency)?;
        resolve_source_change_obligations_on(
            &transaction,
            &item,
            run.run_id,
            claim.claim_id,
            live_commit_consumed,
            &request.actor,
            request.completed_at,
        )?;
        refuse_unresolved_named_root_changes_on(
            &transaction,
            &item,
            run.run_id,
            claim.claim_id,
            live_commit_consumed,
        )?;
        let completion_cut = FeedPosition {
            position: feed_head(&transaction, &run_feed)?,
            feed: run_feed,
        };
        let obligations = match completion_obligation_basis_on(
            &transaction,
            item.work_id,
            run.run_id,
            &completion_cut,
        ) {
            Ok(value) => value,
            Err(StoreError::OpenWorkObligations { obligations, .. }) if return_recovery => {
                let obligation = obligations.first().ok_or_else(|| {
                    StoreError::InvalidWorkProjection(
                        "open-obligation refusal contains no exact obligation".into(),
                    )
                })?;
                let cause = WorkCompletionRecoveryCause::OpenObligation {
                    obligation_id: obligation.obligation_id,
                    definition: obligation.definition.clone(),
                    required_check: obligation.required_check,
                };
                return recovery_before_untested_waivers(&transaction, &item, run.run_id, cause);
            }
            Err(error) => return Err(error),
        };
        let foreign_workspace_changes =
            displaced_source_changes_on(&transaction, run.run_id, &obligations)?;
        let acceptance = bind_acceptance_to_obligations_on(
            &transaction,
            &item,
            &claim,
            &completion_cut,
            &evidence,
            &selected_imports,
            acceptance_evaluation.is_some() || imported_acceptance.is_some(),
            request.source_id.as_ref(),
            acceptance,
            &currency,
        )?;
        let environment =
            completion_environment_basis_on(&transaction, run.run_id, &completion_cut)?;
        if environment.len() > MAX_COMPLETION_ENVIRONMENT_EVIDENCE {
            return Err(StoreError::WorkCompletionRefused {
                work: item.work_id,
                reason: format!(
                    "completion cites {} environment records; checkpoint fewer environment records (maximum {})",
                    environment.len(),
                    MAX_COMPLETION_ENVIRONMENT_EVIDENCE
                ),
            });
        }
        if live_descendant_execution_authority(&transaction, item.work_id, request.completed_at)? {
            return Err(StoreError::WorkCompletionRefused {
                work: item.work_id,
                reason: "completion requires every descendant claim and handoff offer to be released, completed, or expired".into(),
            });
        }
        let accepted_work_revision = CanonicalObject::mint(&item)?;
        SqliteStore::insert_object(&transaction, "work_item_revision", &accepted_work_revision)?;
        // The checkpoint commits both facts atomically. Completion must not
        // heal missing canonical accounting or seal a state at another address.
        if !root_execution.expected_contributors.contains(&claim.holder)
            || !root_execution.contributions.iter().any(|contribution| {
                contribution.participant == claim.holder && contribution.object == checkpoint
            })
        {
            return Err(StoreError::InvalidWorkProjection(
                "completion root accounting is missing the holder or current checkpoint; run `engram doctor` and inspect the recorded history before restoring a verified store; completion does not repair canonical accounting".into(),
            ));
        }
        if item.work_id == item.root_id
            && let Some(participant) = first_unaccounted_root_contributor(&root_execution)
        {
            let cause = WorkCompletionRecoveryCause::MissingContribution {
                participant: participant.clone(),
            };
            if return_recovery {
                return recovery_before_untested_waivers(&transaction, &item, run.run_id, cause);
            }
            return Err(StoreError::WorkCompletionRecoveryRequired {
                work: item.work_id,
                cause,
                context: Box::default(),
            });
        }
        let seal = CompletionSeal {
            schema_version: SCHEMA_VERSION,
            work_id: item.work_id,
            root_id: item.root_id,
            root_execution_id: run.root_execution_id,
            root_execution: pre_seal_root.clone(),
            run_id: run.run_id,
            run_generation: run.generation,
            accepted_work_revision: item.revision,
            accepted_work_revision_hash: accepted_work_revision.key().clone(),
            claim_id: claim.claim_id,
            claim_fence: claim.fence,
            completion_cut,
            checkpoint: Some(checkpoint),
            evidence,
            acceptance,
            acceptance_evaluation,
            obligation_schema_version: COMPLETION_OBLIGATION_SCHEMA_VERSION,
            obligations,
            foreign_workspace_changes,
            environment_schema_version: COMPLETION_ENVIRONMENT_SCHEMA_VERSION,
            environment,
            required_child_seals,
            required_child_waivers,
            required_child_resolutions,
            restored: child_seal_is_restored || !restored_child_completions.is_empty(),
            restored_child_completions,
            unfinished_optional_children,
            drain,
            actor: request.actor.clone(),
            completed_at: request.completed_at,
            landing: request.landing.clone(),
        };
        let seal_object = CanonicalObject::mint(&seal)?;
        SqliteStore::insert_object(&transaction, "completion_seal", &seal_object)?;
        transaction.execute(
            "INSERT INTO work_completion_seals (
                 seal_id, work_id, run_id, root_execution_id, seal_json
             ) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                seal_object.key().as_str(),
                item.work_id.0.to_string(),
                run.run_id.0.to_string(),
                run.root_execution_id.0.to_string(),
                serde_json::to_vec(&seal)?
            ],
        )?;

        claim.state = WorkClaimState::Completed;
        claim.revision += 1;
        claim.fence += 1;
        claim.expires_at = request.completed_at;
        run.state = WorkRunState::Completed;
        run.completion_seal = Some(seal_object.key().clone());
        run.revision += 1;
        run.updated_at = request.completed_at;
        item.lifecycle = WorkLifecycle::Completed;
        item.active_run_id = None;
        item.revision += 1;
        item.updated_at = request.completed_at;
        persist_claim(&transaction, &claim)?;
        persist_work_run(&transaction, &run, claim.fence)?;
        persist_work_item(&transaction, &item)?;

        if item.work_id == item.root_id {
            root_execution.state = RootExecutionState::Completed;
            root_execution
                .required_child_seals
                .clone_from(&seal.required_child_seals);
            // Root membership is a set in canonical member order. The seal
            // retains its separate child-proof order.
            root_execution
                .required_child_seals
                .sort_by(super::root_state::compare_seals);
        } else if item.child_requirement == ChildRequirement::Required {
            root_execution
                .required_child_seals
                .push(seal_object.key().clone());
            root_execution
                .required_child_seals
                .sort_by(super::root_state::compare_seals);
            root_execution.required_child_seals.dedup();
        }
        root_execution.revision += 1;
        root_execution.updated_at = request.completed_at;
        super::root_state::persist_completion(&transaction, &root_execution, &pre_seal_root)?;

        let event = WorkEventDraft {
            schema_version: SCHEMA_VERSION,
            project_id: item.project_id.clone(),
            root_id: item.root_id,
            work_id: item.work_id,
            run_id: Some(run.run_id),
            revision: item.revision,
            work: item.clone(),
            run: Some(run.clone()),
            root_execution: Some(root_execution.clone()),
            claim: Some(claim.clone()),
            handoff_offer: None,
            blocker: None,
            transition: WorkTransition::Completed {
                seal: seal_object.key().clone(),
            },
            actor: request.actor.clone(),
            created_at: request.completed_at,
        };
        append_work_event(&transaction, &event)?;
        if super::decision::item_has_decisions_on(&transaction, &item)? {
            let summary = match seal.checkpoint.as_ref() {
                Some(cp) => {
                    load_typed_work_object::<crate::WorkCheckpoint>(
                        &transaction,
                        cp,
                        "work_checkpoint",
                    )?
                    .summary
                }
                None => "completed".into(),
            };
            super::decision::validate_decision_bearing_lifecycle_transition_on(
                &transaction,
                &item,
                None,
                Some(crate::task_sync::SharedCompletion {
                    summary,
                    completed_at: seal.completed_at,
                    actor: crate::task_sync::SharedActor::from_actor(&seal.actor),
                }),
            )?;
        }
        let updated_projected = transaction.execute(
            "UPDATE work_native_completion_counts
             SET native_completed = native_completed + 1
             WHERE work_id = ?1",
            [item.work_id.0.to_string()],
        )?;
        if updated_projected != 1 {
            return Err(StoreError::InvalidWorkProjection(
                "rebuildable native completion counts missing lifecycle row for native completion"
                    .into(),
            ));
        }
        super::query::increment_durable_native_completion_bound(&transaction, item.work_id)?;
        persist_operation_result(
            &transaction,
            "complete_work",
            &request.idempotency_key,
            request_object.key(),
            &seal,
        )?;
        transaction.commit()?;
        Self::journal_claim_ended(request);
        Ok(CompleteWorkStorageResult::Completed(Box::new(seal)))
    }

    /// A completion ends the holder's claim, so a word that moved focus to
    /// the completed item promises no binding for it.
    fn journal_claim_ended(request: &CompleteWorkRequest) {
        super::focus_journal::record_ended(&request.holder, request.work_id);
    }

    /// Resolves one exact open obligation through an attributed local shell
    /// action. This operation is absent from the ambient agent work protocol,
    /// but the shell path itself is neither authenticated nor run-bound.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the definition changed, the obligation is
    /// already terminal or the request conflicts with an idempotent replay.
    pub fn waive_work_obligation<R: Redactor>(
        &mut self,
        request: &WaiveWorkObligationRequest,
        redactor: &R,
    ) -> Result<WorkObligationResolutionEvent, StoreError> {
        inspect_work_request(redactor, request, &request.actor)?;
        let waived_by = normalize_text(&request.waived_by, "obligation waiver actor")?;
        let reason = normalize_text(&request.reason, "obligation waiver reason")?;
        let request_object = request_object(&WorkObligationWaiverFingerprint {
            obligation_id: request.obligation_id,
            expected_definition: &request.expected_definition,
            waived_by: &request.waived_by,
            reason: &request.reason,
            actor: &request.actor,
            idempotency_key: &request.idempotency_key,
        })?;
        let transaction = self.begin_work_mutation()?;
        if let Some(event) = replay_operation::<WorkObligationResolutionEvent>(
            &transaction,
            "waive_work_obligation",
            &request.idempotency_key,
            request_object.key(),
        )? {
            transaction.commit()?;
            return Ok(event);
        }
        let run_id = work_obligation_run_id_on(&transaction, request.obligation_id)?;
        let record = load_complete_work_obligation_records_on(&transaction, run_id)?
            .into_iter()
            .find(|record| record.obligation.obligation_id == request.obligation_id)
            .ok_or_else(|| {
                StoreError::InvalidWorkProjection(format!(
                    "obligation {} disappeared during its verified load",
                    request.obligation_id.0
                ))
            })?;
        if record.definition_id != request.expected_definition {
            return Err(StoreError::InvalidWork(format!(
                "obligation {} definition changed: expected {}, current {}",
                request.obligation_id.0, request.expected_definition, record.definition_id
            )));
        }
        if record.state != WorkObligationState::Open {
            return Err(StoreError::InvalidWork(format!(
                "obligation {} is already terminal",
                request.obligation_id.0
            )));
        }
        let event = WorkObligationResolutionEvent {
            registered_input_decision: None,
            schema_version: SCHEMA_VERSION,
            project_id: record.obligation.project_id.clone(),
            obligation_id: record.obligation.obligation_id,
            definition: record.definition_id.clone(),
            run_id: record.obligation.run_id,
            resolution: WorkObligationResolution::Waived { waived_by, reason },
            actor: request.actor.clone(),
            created_at: request.waived_at,
        };
        append_obligation_resolution_on(&transaction, &record, &event)?;
        persist_operation_result(
            &transaction,
            "waive_work_obligation",
            &request.idempotency_key,
            request_object.key(),
            &event,
        )?;
        transaction.commit()?;
        Ok(event)
    }
}

#[cfg(test)]
pub(super) fn applicable_work_obligations_at_cut_on(
    connection: &Connection,
    run_id: WorkRunId,
    cut: &FeedPosition,
    source_changed: Option<&crate::storage::doctor::SourceChangedIndex>,
) -> Result<Vec<WorkObligationRecord>, StoreError> {
    audit_applicable_work_obligations_at_cut_on(connection, run_id, cut, source_changed)
}

fn audit_applicable_work_obligations_at_cut_on(
    connection: &Connection,
    run_id: WorkRunId,
    cut: &FeedPosition,
    source_changed: Option<&crate::storage::doctor::SourceChangedIndex>,
) -> Result<Vec<WorkObligationRecord>, StoreError> {
    if cut.feed != FeedId::RunExecution(run_id) {
        return Err(StoreError::InvalidWorkProjection(
            "obligation cut does not name the requested run feed".into(),
        ));
    }
    if cut.position > feed_head(connection, &cut.feed)? {
        return Err(StoreError::InvalidWorkProjection(
            "obligation cut exceeds the current run-feed head".into(),
        ));
    }
    let records =
        audit_complete_work_obligation_records_with_filter_on(connection, run_id, source_changed)?;
    let mut applicable = Vec::new();
    for record in records {
        if record.obligation.trigger_position.position > cut.position {
            continue;
        }
        let definition_position =
            run_feed_position_for_object_on(connection, run_id, &record.definition_id)?;
        if definition_position.position > cut.position {
            return Err(StoreError::InvalidWorkProjection(format!(
                "run-feed cut {} splits mutation obligation {} from its trigger",
                cut.position, record.obligation.obligation_id.0
            )));
        }
        applicable.push(record);
    }
    Ok(applicable)
}

fn completion_obligation_basis_on(
    connection: &Connection,
    work_id: WorkId,
    run_id: WorkRunId,
    cut: &FeedPosition,
) -> Result<Vec<CompletionObligationBinding>, StoreError> {
    if cut.feed != FeedId::RunExecution(run_id) {
        return Err(StoreError::InvalidWorkProjection(
            "obligation cut does not name the requested run feed".into(),
        ));
    }
    if cut.position > feed_head(connection, &cut.feed)? {
        return Err(StoreError::InvalidWorkProjection(
            "obligation cut exceeds the current run-feed head".into(),
        ));
    }
    let records = load_work_obligation_records_on(connection, run_id, None)?;
    let mut open = Vec::new();
    let mut bindings = Vec::new();
    for record in records {
        if record.obligation.trigger_position.position > cut.position {
            continue;
        }
        let terminal_at_cut = record
            .resolution_position
            .filter(|position| position.position <= cut.position);
        let Some(resolution_position) = terminal_at_cut else {
            open.push(OpenWorkObligation {
                obligation_id: record.obligation.obligation_id,
                definition: record.definition_id,
                required_check: record.obligation.requirement.check_kind,
            });
            continue;
        };
        if resolution_position.feed != cut.feed {
            return Err(StoreError::InvalidWorkProjection(
                "obligation resolution position names another run feed".into(),
            ));
        }
        bindings.push(CompletionObligationBinding {
            obligation_id: record.obligation.obligation_id,
            definition: record.definition_id,
            resolution: record.resolution_id.ok_or_else(|| {
                StoreError::InvalidWorkProjection(
                    "terminal work obligation has no resolution hash".into(),
                )
            })?,
        });
    }
    open.sort_by(|left, right| {
        left.obligation_id
            .0
            .as_bytes()
            .cmp(right.obligation_id.0.as_bytes())
    });
    if !open.is_empty() {
        let omitted_count = open.len().saturating_sub(MAX_OPEN_COMPLETION_OBLIGATIONS);
        open.truncate(MAX_OPEN_COMPLETION_OBLIGATIONS);
        return Err(StoreError::OpenWorkObligations {
            work: work_id,
            obligations: open,
            omitted_count,
        });
    }
    bindings.sort_by(|left, right| {
        left.obligation_id
            .0
            .as_bytes()
            .cmp(right.obligation_id.0.as_bytes())
            .then_with(|| left.definition.as_str().cmp(right.definition.as_str()))
    });
    Ok(bindings)
}

fn audit_completion_obligation_basis_with_filter_on(
    connection: &Connection,
    work_id: WorkId,
    run_id: WorkRunId,
    cut: &FeedPosition,
    source_changed: Option<&crate::storage::doctor::SourceChangedIndex>,
) -> Result<Vec<CompletionObligationBinding>, StoreError> {
    let records =
        audit_applicable_work_obligations_at_cut_on(connection, run_id, cut, source_changed)?;
    let mut open = Vec::new();
    let mut bindings = Vec::new();
    for record in records {
        let terminal_at_cut = record
            .resolution_id
            .as_ref()
            .map(|hash| run_feed_position_for_object_on(connection, run_id, hash))
            .transpose()?
            .filter(|position| position.position <= cut.position);
        let Some(resolution_position) = terminal_at_cut else {
            open.push(OpenWorkObligation {
                obligation_id: record.obligation.obligation_id,
                definition: record.definition_id,
                required_check: record.obligation.requirement.check_kind,
            });
            continue;
        };
        if resolution_position.feed != cut.feed {
            return Err(StoreError::InvalidWorkProjection(
                "obligation resolution position names another run feed".into(),
            ));
        }
        bindings.push(CompletionObligationBinding {
            obligation_id: record.obligation.obligation_id,
            definition: record.definition_id,
            resolution: record.resolution_id.ok_or_else(|| {
                StoreError::InvalidWorkProjection(
                    "terminal work obligation has no resolution hash".into(),
                )
            })?,
        });
    }
    open.sort_by(|left, right| {
        left.obligation_id
            .0
            .as_bytes()
            .cmp(right.obligation_id.0.as_bytes())
    });
    if !open.is_empty() {
        let omitted_count = open.len().saturating_sub(MAX_OPEN_COMPLETION_OBLIGATIONS);
        open.truncate(MAX_OPEN_COMPLETION_OBLIGATIONS);
        return Err(StoreError::OpenWorkObligations {
            work: work_id,
            obligations: open,
            omitted_count,
        });
    }
    bindings.sort_by(|left, right| {
        left.obligation_id
            .0
            .as_bytes()
            .cmp(right.obligation_id.0.as_bytes())
            .then_with(|| left.definition.as_str().cmp(right.definition.as_str()))
    });
    Ok(bindings)
}

fn completion_environment_basis_on(
    connection: &Connection,
    run_id: WorkRunId,
    cut: &FeedPosition,
) -> Result<Vec<ObjectId>, StoreError> {
    if cut.feed != FeedId::RunExecution(run_id) {
        return Err(StoreError::InvalidWorkProjection(
            "environment cut does not name the requested run feed".into(),
        ));
    }
    if cut.position > feed_head(connection, &cut.feed)? {
        return Err(StoreError::InvalidWorkProjection(
            "environment cut exceeds the current run-feed head".into(),
        ));
    }
    let mut statement = connection.prepare(
        "SELECT DISTINCT object_id FROM work_feed_entries
         WHERE feed_kind = 'run_execution' AND feed_id = ?1
           AND position <= ?2 AND object_kind = 'environment_evidence'
         ORDER BY object_id LIMIT ?3",
    )?;
    let limit = i64::try_from(MAX_COMPLETION_ENVIRONMENT_EVIDENCE + 1).map_err(|_| {
        StoreError::InvalidWorkProjection("completion environment limit does not fit SQLite".into())
    })?;
    let rows = statement
        .query_map(params![run_id.0.to_string(), cut.position, limit], |row| {
            row.get::<_, String>(0)
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut environment = Vec::with_capacity(rows.len());
    for stored in rows {
        let hash =
            ObjectId::from_stored(stored.clone()).ok_or(StoreError::InvalidStoredKey(stored))?;
        environment.push(hash);
    }
    Ok(environment)
}

pub(super) fn validate_completion_seal_environment_basis_on(
    connection: &Connection,
    seal: &CompletionSeal,
) -> Result<(), StoreError> {
    if seal.environment_schema_version != COMPLETION_ENVIRONMENT_SCHEMA_VERSION {
        return Err(StoreError::InvalidWorkProjection(format!(
            "completion seal for run {} has unsupported environment schema {}",
            seal.run_id.0, seal.environment_schema_version
        )));
    }
    let expected = completion_environment_basis_on(connection, seal.run_id, &seal.completion_cut)?;
    for hash in &expected {
        expected_environment_projection(connection, hash)?;
    }
    if expected.len() > MAX_COMPLETION_ENVIRONMENT_EVIDENCE || seal.environment != expected {
        return Err(StoreError::InvalidWorkProjection(format!(
            "completion seal for run {} does not bind the exact environment cut",
            seal.run_id.0
        )));
    }
    Ok(())
}

#[cfg(test)]
pub(super) fn validate_completion_seal_obligation_basis_on(
    connection: &Connection,
    seal: &CompletionSeal,
) -> Result<(), StoreError> {
    validate_completion_seal_obligation_basis_with_filter_on(connection, seal, None)
}

pub(super) fn validate_completion_seal_obligation_basis_with_filter_on(
    connection: &Connection,
    seal: &CompletionSeal,
    source_changed: Option<&crate::storage::doctor::SourceChangedIndex>,
) -> Result<(), StoreError> {
    if seal.obligation_schema_version != COMPLETION_OBLIGATION_SCHEMA_VERSION {
        return Err(StoreError::InvalidWorkProjection(format!(
            "completion seal for run {} has unsupported obligation schema {}",
            seal.run_id.0, seal.obligation_schema_version
        )));
    }
    let expected = audit_completion_obligation_basis_with_filter_on(
        connection,
        seal.work_id,
        seal.run_id,
        &seal.completion_cut,
        source_changed,
    )
    .map_err(|error| match error {
        StoreError::OpenWorkObligations { .. } => StoreError::InvalidWorkProjection(format!(
            "completion seal for run {} was frozen with open obligations",
            seal.run_id.0
        )),
        other => other,
    })?;
    if seal.obligations != expected {
        return Err(StoreError::InvalidWorkProjection(format!(
            "completion seal for run {} does not bind the exact obligation cut",
            seal.run_id.0
        )));
    }
    if seal.foreign_workspace_changes
        != displaced_source_changes_on(connection, seal.run_id, &expected)?
    {
        return Err(StoreError::InvalidWorkProjection(format!(
            "completion seal for run {} does not disclose its foreign workspace changes",
            seal.run_id.0
        )));
    }
    Ok(())
}

/// The projection columns [`obligation_projection_row`] reads, in its order.
const OBLIGATION_COLUMNS: &str = "obligation_id, definition_id, project_id, root_execution_id,
    root_id, work_id, run_id, work_revision, rule_set_id, rule_id, rule_version,
    triggering_observation_id, trigger_position, check_kind,
    check_fingerprint, state, resolution_id, resolution_kind,
    evidence_id, opened_at_ms, resolved_at_ms";

fn obligation_projection_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ObligationProjectionRow> {
    Ok(ObligationProjectionRow {
        obligation_id: row.get(0)?,
        definition_id: row.get(1)?,
        project_id: row.get(2)?,
        root_execution_id: row.get(3)?,
        root_id: row.get(4)?,
        work_id: row.get(5)?,
        run_id: row.get(6)?,
        work_revision: row.get(7)?,
        rule_set_id: row.get(8)?,
        rule_id: row.get(9)?,
        rule_version: row.get(10)?,
        triggering_observation_id: row.get(11)?,
        trigger_position: row.get(12)?,
        check_kind: row.get(13)?,
        check_fingerprint: row.get(14)?,
        state: row.get(15)?,
        resolution_id: row.get(16)?,
        resolution_kind: row.get(17)?,
        evidence_id: row.get(18)?,
        opened_at_ms: row.get(19)?,
        resolved_at_ms: row.get(20)?,
    })
}

/// Operational obligation read directly from `work_run_obligations` joined with
/// its canonical definition/resolution bodies and run-feed resolution position.
/// Exhaustive 15-column, trigger, feed-coverage, and rule-set audits stay in
/// `audit_work_obligation_records_with_filter_on` for `doctor`.
pub(super) fn load_work_obligation_records_on(
    connection: &Connection,
    run_id: WorkRunId,
    state: Option<WorkObligationState>,
) -> Result<Vec<WorkObligationRecord>, StoreError> {
    let state_filter = state.map(encode_state).transpose()?;
    let mut statement = connection.prepare(
        "SELECT o.definition_id, o.state, o.resolution_id,
                def_obj.canonical_json, res_obj.canonical_json, res_feed.position
         FROM work_run_obligations o
         LEFT JOIN objects def_obj
           ON def_obj.object_id = o.definition_id
          AND def_obj.object_kind = 'work_obligation'
         LEFT JOIN objects res_obj
           ON res_obj.object_id = o.resolution_id
          AND res_obj.object_kind = 'work_obligation_resolution'
         LEFT JOIN work_feed_entries res_feed
           ON res_feed.feed_kind = 'run_execution'
          AND res_feed.feed_id = o.run_id
          AND res_feed.object_id = o.resolution_id
         WHERE o.run_id = ?1 AND (?2 IS NULL OR o.state = ?2)
         ORDER BY o.trigger_position, o.obligation_id",
    )?;
    let rows = statement
        .query_map(params![run_id.0.to_string(), state_filter], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<Vec<u8>>>(3)?,
                row.get::<_, Option<Vec<u8>>>(4)?,
                row.get::<_, Option<i64>>(5)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    rows.into_iter()
        .map(
            |(raw_def, raw_state, raw_res, def_bytes, res_bytes, res_pos)| {
                let definition_id = ObjectId::from_stored(raw_def.clone())
                    .ok_or(StoreError::InvalidStoredKey(raw_def))?;
                let def_bytes = def_bytes.ok_or_else(|| {
                    StoreError::InvalidWorkProjection(format!("object {definition_id} is missing"))
                })?;
                let obligation: WorkObligation = serde_json::from_slice(&def_bytes)?;
                let state: WorkObligationState =
                    serde_json::from_value(serde_json::Value::String(raw_state))?;
                let resolution_id = raw_res
                    .map(|value| {
                        ObjectId::from_stored(value.clone())
                            .ok_or(StoreError::InvalidStoredKey(value))
                    })
                    .transpose()?;
                let (resolution, resolution_position) = if let Some(res_id) = &resolution_id {
                    let res_bytes = res_bytes.ok_or_else(|| {
                        StoreError::InvalidWorkProjection(format!("object {res_id} is missing"))
                    })?;
                    let event: WorkObligationResolutionEvent = serde_json::from_slice(&res_bytes)?;
                    let position = res_pos.ok_or_else(|| {
                        StoreError::InvalidWorkProjection(format!(
                            "work obligation resolution {res_id} is missing from run feed"
                        ))
                    })?;
                    (
                        Some(event),
                        Some(FeedPosition {
                            feed: FeedId::RunExecution(run_id),
                            position,
                        }),
                    )
                } else {
                    (None, None)
                };
                Ok(WorkObligationRecord {
                    definition_id,
                    obligation,
                    state,
                    resolution_id,
                    resolution,
                    resolution_position,
                })
            },
        )
        .collect()
}

/// Operational complete-run obligation read (every state, trusting atomic
/// `work_run_obligations` writes; full feed/rule-set verification stays in
/// `doctor`'s `audit_complete_work_obligation_records_with_filter_on`).
pub(super) fn load_complete_work_obligation_records_on(
    connection: &Connection,
    run_id: WorkRunId,
) -> Result<Vec<WorkObligationRecord>, StoreError> {
    load_work_obligation_records_on(connection, run_id, None)
}

pub(super) fn audit_work_obligation_records_with_filter_on(
    connection: &Connection,
    run_id: WorkRunId,
    state: Option<WorkObligationState>,
    source_changed: Option<&crate::storage::doctor::SourceChangedIndex>,
) -> Result<Vec<WorkObligationRecord>, StoreError> {
    let state = state.map(encode_state).transpose()?;
    let mut statement = connection.prepare(&format!(
        "SELECT {OBLIGATION_COLUMNS}
         FROM work_run_obligations
         WHERE run_id = ?1 AND (?2 IS NULL OR state = ?2)
         ORDER BY trigger_position, obligation_id"
    ))?;
    let rows = statement
        .query_map(
            params![run_id.0.to_string(), state],
            obligation_projection_row,
        )?
        .collect::<Result<Vec<_>, _>>()?;
    let records = rows
        .into_iter()
        .map(|row| load_work_obligation_record_on(connection, &row))
        .collect::<Result<Vec<_>, _>>()?;
    if state.is_none() {
        require_expected_obligations_with_filter_on(connection, run_id, &records, source_changed)?;
    }
    Ok(records)
}

pub(super) fn audit_complete_work_obligation_records_with_filter_on(
    connection: &Connection,
    run_id: WorkRunId,
    source_changed: Option<&crate::storage::doctor::SourceChangedIndex>,
) -> Result<Vec<WorkObligationRecord>, StoreError> {
    let records =
        audit_work_obligation_records_with_filter_on(connection, run_id, None, source_changed)?;
    require_projected_obligations_on(connection, run_id, &records)?;
    Ok(records)
}

// Retain the original one-shot audit lookup as the equivalence test oracle.
#[cfg(test)]
pub(super) fn load_work_obligation_by_id_on(
    connection: &Connection,
    obligation_id: WorkObligationId,
) -> Result<WorkObligationRecord, StoreError> {
    let run_id = work_obligation_run_id_on(connection, obligation_id)?;
    audit_work_obligation_records_with_filter_on(connection, run_id, None, None)?
        .into_iter()
        .find(|record| record.obligation.obligation_id == obligation_id)
        .ok_or_else(|| {
            StoreError::InvalidWorkProjection(format!(
                "obligation {} disappeared during its verified load",
                obligation_id.0
            ))
        })
}

fn work_obligation_run_id_on(
    connection: &Connection,
    obligation_id: WorkObligationId,
) -> Result<WorkRunId, StoreError> {
    let run_id = connection
        .query_row(
            "SELECT run_id FROM work_run_obligations WHERE obligation_id = ?1",
            [obligation_id.0.to_string()],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .ok_or_else(|| {
            StoreError::InvalidWork(format!(
                "work obligation {} does not exist",
                obligation_id.0
            ))
        })?;
    parse_work_run_id(&run_id)
}

fn load_work_obligation_record_on(
    connection: &Connection,
    row: &ObligationProjectionRow,
) -> Result<WorkObligationRecord, StoreError> {
    let definition_id = ObjectId::from_stored(row.definition_id.clone())
        .ok_or(StoreError::InvalidStoredKey(row.definition_id.clone()))?;
    let obligation =
        load_typed_work_object::<WorkObligation>(connection, &definition_id, "work_obligation")?;
    let state: WorkObligationState =
        serde_json::from_value(serde_json::Value::String(row.state.clone()))?;
    let check_kind: crate::domain::VerificationKind =
        serde_json::from_value(serde_json::Value::String(row.check_kind.clone()))?;
    let check_fingerprint = row
        .check_fingerprint
        .as_ref()
        .map(|value| {
            ObjectId::from_stored(value.clone())
                .ok_or_else(|| StoreError::InvalidStoredKey(value.clone()))
        })
        .transpose()?;
    let expected_rule_set = ObjectId::from_stored(row.rule_set_id.clone())
        .ok_or_else(|| StoreError::InvalidStoredKey(row.rule_set_id.clone()))?;
    let expected_trigger = ObjectId::from_stored(row.triggering_observation_id.clone()).ok_or(
        StoreError::InvalidStoredKey(row.triggering_observation_id.clone()),
    )?;
    let scalar_matches = obligation.obligation_id.0.to_string() == row.obligation_id
        && obligation.project_id.0 == row.project_id
        && obligation.root_execution_id.0.to_string() == row.root_execution_id
        && obligation.root_id.0.to_string() == row.root_id
        && obligation.work_id.0.to_string() == row.work_id
        && obligation.run_id.0.to_string() == row.run_id
        && obligation.work_revision == row.work_revision
        && obligation.rule_set == expected_rule_set
        && obligation.rule.rule_id == row.rule_id
        && i64::from(obligation.rule.rule_version) == row.rule_version
        && obligation.triggering_observation == expected_trigger
        && obligation.trigger_position
            == (FeedPosition {
                feed: FeedId::RunExecution(obligation.run_id),
                position: row.trigger_position,
            })
        && obligation.requirement.check_kind == check_kind
        && obligation.requirement.check_fingerprint == check_fingerprint
        && obligation.opened_at.timestamp_millis() == row.opened_at_ms;
    if !scalar_matches {
        return Err(StoreError::InvalidWorkProjection(format!(
            "obligation {} does not match its redundant projection",
            row.obligation_id
        )));
    }
    let trigger_entry_matches = |kind: &str| -> Result<bool, StoreError> {
        Ok(connection.query_row(
            "SELECT EXISTS(
                 SELECT 1 FROM work_feed_entries
                 WHERE feed_kind = 'run_execution' AND feed_id = ?1
                   AND position = ?2 AND object_id = ?3
                   AND object_kind = ?4
             )",
            params![
                obligation.run_id.0.to_string(),
                obligation.trigger_position.position,
                obligation.triggering_observation.as_str(),
                kind
            ],
            |query| query.get::<_, bool>(0),
        )?)
    };
    let definition_position: Option<i64> = connection
        .query_row(
            "SELECT position FROM work_feed_entries
             WHERE feed_kind = 'run_execution' AND feed_id = ?1
               AND object_kind = 'work_obligation' AND object_id = ?2",
            params![obligation.run_id.0.to_string(), definition_id.as_str()],
            |query| query.get(0),
        )
        .optional()?;
    // A builtin rule is triggered by a source mutation the host observed; an
    // acceptance binding by the planning event (creation, claim or revision)
    // that authored the binding, which must still carry it.
    let trigger_matches = if let Some(criterion) = binding_rule_criterion(&obligation.rule) {
        let trigger = load_typed_work_object::<crate::domain::WorkEvent>(
            connection,
            &obligation.triggering_observation,
            "work_event",
        )?;
        binding_trigger_matches(&obligation, &trigger, criterion)
            && trigger_entry_matches("work_event")?
    } else {
        let trigger = load_source_observation_on(connection, &obligation.triggering_observation)?;
        source_trigger_matches(&obligation, &trigger)
            && trigger_entry_matches(if trigger.admitted {
                "execution_observation"
            } else {
                super::UNADMITTED_OBSERVATION_KIND
            })?
    };
    if !trigger_matches
        || definition_position
            .is_none_or(|position| position <= obligation.trigger_position.position)
    {
        return Err(StoreError::InvalidWorkProjection(format!(
            "obligation {} has an invalid trigger or feed binding",
            obligation.obligation_id.0
        )));
    }
    let resolution_id = row
        .resolution_id
        .as_ref()
        .map(|value| {
            ObjectId::from_stored(value.clone())
                .ok_or_else(|| StoreError::InvalidStoredKey(value.clone()))
        })
        .transpose()?;
    let resolution = resolution_id
        .as_ref()
        .map(|hash| {
            load_typed_work_object::<WorkObligationResolutionEvent>(
                connection,
                hash,
                "work_obligation_resolution",
            )
        })
        .transpose()?;
    let resolution_position = validate_obligation_resolution_projection(
        connection,
        &definition_id,
        &obligation,
        state,
        resolution_id.as_ref(),
        resolution.as_ref(),
        row.resolution_kind.as_deref(),
        row.evidence_id.as_deref(),
        row.resolved_at_ms,
    )?;
    Ok(WorkObligationRecord {
        definition_id,
        obligation,
        state,
        resolution_id,
        resolution,
        resolution_position,
    })
}

#[allow(
    clippy::too_many_arguments,
    reason = "obligation resolution validation keeps every redundant binding explicit"
)]
fn validate_obligation_resolution_projection(
    connection: &Connection,
    definition_id: &ObjectId,
    obligation: &WorkObligation,
    state: WorkObligationState,
    resolution_id: Option<&ObjectId>,
    event: Option<&WorkObligationResolutionEvent>,
    projected_kind: Option<&str>,
    projected_evidence: Option<&str>,
    resolved_at_ms: Option<i64>,
) -> Result<Option<FeedPosition>, StoreError> {
    if state == WorkObligationState::Open {
        if resolution_id.is_some()
            || event.is_some()
            || projected_kind.is_some()
            || projected_evidence.is_some()
            || resolved_at_ms.is_some()
        {
            return Err(StoreError::InvalidWorkProjection(format!(
                "open obligation {} carries terminal projection data",
                obligation.obligation_id.0
            )));
        }
        return Ok(None);
    }
    let (resolution_id, event, resolved_at_ms) = resolution_id
        .zip(event)
        .zip(resolved_at_ms)
        .map(|((hash, event), at)| (hash, event, at))
        .ok_or_else(|| {
            StoreError::InvalidWorkProjection(format!(
                "terminal obligation {} has incomplete resolution data",
                obligation.obligation_id.0
            ))
        })?;
    if event.project_id != obligation.project_id
        || event.obligation_id != obligation.obligation_id
        || event.definition != *definition_id
        || event.run_id != obligation.run_id
        || event.created_at.timestamp_millis() != resolved_at_ms
    {
        return Err(StoreError::InvalidWorkProjection(format!(
            "obligation resolution {resolution_id} crosses its definition binding"
        )));
    }
    let resolution_position =
        run_feed_position_for_object_on(connection, obligation.run_id, resolution_id)?;
    if event.registered_input_decision.is_some()
        && !matches!(event.resolution, WorkObligationResolution::Satisfied { .. })
    {
        return Err(StoreError::InvalidWorkProjection(
            "registered input decision is not attached to an eligible satisfied obligation".into(),
        ));
    }
    match &event.resolution {
        WorkObligationResolution::Satisfied {
            evidence,
            evaluated_cut,
        } => {
            if state != WorkObligationState::Satisfied
                || projected_kind != Some("satisfied")
                || projected_evidence != Some(evidence.as_str())
                || evaluated_cut.feed != FeedId::RunExecution(obligation.run_id)
                || evaluated_cut.position >= resolution_position.position
            {
                return Err(StoreError::InvalidWorkProjection(format!(
                    "satisfied obligation {} has inconsistent terminal bindings",
                    obligation.obligation_id.0
                )));
            }
            let imported: bool = connection.query_row(
                "SELECT object_kind=?2 FROM objects WHERE object_id=?1",
                params![
                    evidence.as_str(),
                    crate::task_sync::evidence::consumption::CONSUMPTION_KIND
                ],
                |row| row.get(0),
            )?;
            if imported {
                if event.registered_input_decision.is_some()
                    || !imported::historical_resolution_on(
                        connection,
                        evidence,
                        obligation,
                        evaluated_cut,
                    )?
                {
                    return Err(StoreError::InvalidWorkProjection(
                        "imported obligation satisfaction differs from its canonical use".into(),
                    ));
                }
                return Ok(Some(resolution_position));
            }
            let verification = load_typed_work_object::<VerificationEvidence>(
                connection,
                evidence,
                "verification_evidence",
            )?;
            if let Some(decision) = &event.registered_input_decision {
                if &decision.verification != evidence {
                    return Err(StoreError::InvalidWorkProjection(
                        "obligation input decision names another verification".into(),
                    ));
                }
                super::registered_commit_currency::validate_decision_on(
                    connection,
                    decision,
                    obligation.work_id,
                    obligation.run_id,
                    evaluated_cut.position,
                    Some(&obligation.requirement),
                )?;
                if !registered_obligation_matches_on(
                    connection,
                    decision,
                    obligation,
                    evaluated_cut.position,
                )? {
                    return Err(StoreError::InvalidWorkProjection("registered input decision crosses an obligation's definition or named-root scope".into()));
                }
            } else {
                let at_cut = assessment::VerificationAtCut::load_on(
                    connection,
                    verification,
                    evidence,
                    evaluated_cut.clone(),
                )?;
                match at_cut.assess_on(connection, obligation)? {
                    crate::control::ObligationAssessment::Matches => {}
                    crate::control::ObligationAssessment::Skipped(
                        crate::control::ObligationSkip::ForeignOrDisplaced,
                    ) => {
                        return Err(StoreError::InvalidWorkProjection(format!(
                            "satisfied obligation {} belongs to a foreign workspace",
                            obligation.obligation_id.0
                        )));
                    }
                    _ => {
                        return Err(StoreError::InvalidWorkProjection(format!(
                            "satisfied obligation {} does not match its verification evidence",
                            obligation.obligation_id.0
                        )));
                    }
                }
            }
        }
        WorkObligationResolution::Waived { waived_by, reason } => {
            if state != WorkObligationState::Waived
                || projected_kind != Some("waived")
                || projected_evidence.is_some()
                || waived_by.trim().is_empty()
                || waived_by.trim() != waived_by
                || reason.trim().is_empty()
                || reason.trim() != reason
            {
                return Err(StoreError::InvalidWorkProjection(format!(
                    "waived obligation {} has inconsistent terminal bindings",
                    obligation.obligation_id.0
                )));
            }
        }
        WorkObligationResolution::Displaced {
            binding,
            trigger_workspace_id,
        } => {
            if state != WorkObligationState::Displaced
                || projected_kind != Some("displaced")
                || projected_evidence.is_some()
                || !crate::control::is_source_change_obligation(&obligation.rule)
            {
                return Err(StoreError::InvalidWorkProjection(format!(
                    "displaced obligation {} has inconsistent terminal bindings",
                    obligation.obligation_id.0
                )));
            }
            let trigger =
                load_source_observation_on(connection, &obligation.triggering_observation)?;
            let root = named_root_context_on(
                connection,
                obligation.run_id,
                trigger.binding.claim_id,
                resolution_position.position - 1,
            )?
            .ok_or_else(|| {
                StoreError::InvalidWorkProjection(
                    "displaced source change has no active named root".into(),
                )
            })?;
            let basis = trigger.source_basis.as_ref().ok_or_else(|| {
                StoreError::InvalidWorkProjection(
                    "displaced source change has unknown workspace".into(),
                )
            })?;
            if &root.binding_id != binding
                || trigger_workspace_id != &basis.workspace_id
                || !displaces_on(
                    connection,
                    &root,
                    &trigger,
                    obligation.trigger_position.position,
                )?
            {
                return Err(StoreError::InvalidWorkProjection(format!(
                    "displaced obligation {} is not a pre-binding foreign change",
                    obligation.obligation_id.0
                )));
            }
        }
    }
    Ok(Some(resolution_position))
}

struct TypedEvidenceProjection<'a> {
    note: Option<&'a VerificationEvidence>,
    kind: WorkEvidenceKind,
    workspace_id: &'a str,
    source_revision: Option<&'a str>,
    producer_session_id: &'a SessionId,
    producer_observation: Option<&'a ObjectId>,
    check_fingerprint: Option<&'a ObjectId>,
    verification_result: Option<String>,
    observed_at: DateTime<Utc>,
    environment_fingerprint: Option<&'a ObjectId>,
    environment_evidence: Option<&'a ObjectId>,
    components_json: Option<Vec<u8>>,
}

pub(in crate::storage) fn append_control_verification_evidence_on(
    transaction: &Transaction<'_>,
    evidence: &VerificationEvidence,
) -> Result<ObjectId, StoreError> {
    if evidence.applicability.is_some() {
        SqliteStore::require_verification_applicability_on(transaction)?;
        crate::control::check_verification_applicability(
            evidence.applicability.as_ref(),
            evidence.source_basis.legacy_basis().as_ref(),
        )
        .map_err(|_| {
            StoreError::InvalidWork(
                "applicability.tree requires an equal producer source_basis.git_tree".into(),
            )
        })?;
    }
    let object = CanonicalObject::mint(evidence)?;
    let result = encode_state(evidence.result)?;
    let evidence_id = append_control_typed_evidence_on(
        transaction,
        &evidence.project_id,
        &evidence.binding,
        &evidence.session_id,
        &evidence.actor,
        evidence.recorded_at,
        &object,
        &TypedEvidenceProjection {
            note: Some(evidence),
            kind: WorkEvidenceKind::Verification,
            workspace_id: &evidence.source_basis.workspace_id,
            source_revision: evidence.source_basis.legacy_revision(),
            producer_session_id: &evidence.session_id,
            producer_observation: Some(&evidence.producer_observation),
            check_fingerprint: Some(&evidence.check_fingerprint),
            verification_result: Some(result),
            observed_at: evidence.completed_at,
            environment_fingerprint: None,
            environment_evidence: evidence.environment.as_ref(),
            components_json: None,
        },
    )?;
    // A late check on a finished run neither satisfies nor resolves any of
    // its obligations: the seal already decided them.
    if !load_work_run(transaction, evidence.binding.run_id)?.is_finished() {
        satisfy_open_obligations_on(transaction, evidence, &evidence_id)?;
    }
    Ok(evidence_id)
}

#[cfg(test)]
pub(in crate::storage) fn append_control_environment_evidence_on(
    transaction: &Transaction<'_>,
    evidence: &EnvironmentEvidence,
) -> Result<ObjectId, StoreError> {
    let object = CanonicalObject::mint(evidence)?;
    append_control_typed_evidence_on(
        transaction,
        &evidence.project_id,
        &evidence.binding,
        &evidence.session_id,
        &evidence.actor,
        evidence.recorded_at,
        &object,
        &TypedEvidenceProjection {
            note: None,
            kind: WorkEvidenceKind::Environment,
            workspace_id: &evidence.source_basis.workspace_id,
            source_revision: Some(&evidence.source_basis.source_revision),
            producer_session_id: &evidence.session_id,
            producer_observation: None,
            check_fingerprint: None,
            verification_result: None,
            observed_at: evidence.observed_at,
            environment_fingerprint: Some(&evidence.environment_fingerprint),
            environment_evidence: None,
            components_json: evidence
                .components
                .as_ref()
                .map(serde_json::to_vec)
                .transpose()?,
        },
    )
}

#[allow(
    clippy::too_many_arguments,
    reason = "typed evidence persistence keeps every redundant binding explicit"
)]
fn append_control_typed_evidence_on(
    transaction: &Transaction<'_>,
    project_id: &crate::domain::ProjectId,
    binding: &ControlWorkBinding,
    session_id: &SessionId,
    actor: &crate::domain::ActorContext,
    recorded_at: DateTime<Utc>,
    object: &CanonicalObject,
    projection: &TypedEvidenceProjection<'_>,
) -> Result<ObjectId, StoreError> {
    let item = load_work_item(transaction, binding.work_id)?;
    let run = load_work_run(transaction, binding.run_id)?;
    let mut root_execution = load_root_execution(transaction, binding.root_execution_id)?;
    if &item.project_id != project_id
        || item.root_id != root_execution.root_id
        || run.work_id != item.work_id
        || run.root_execution_id != root_execution.root_execution_id
        || binding.root_execution_id != run.root_execution_id
    {
        return Err(StoreError::InvalidWorkProjection(
            "typed evidence binding does not match canonical work state".into(),
        ));
    }
    let object_kind = match projection.kind {
        WorkEvidenceKind::Generic => {
            return Err(StoreError::InvalidWorkProjection(
                "generic evidence cannot use the typed evidence writer".into(),
            ));
        }
        WorkEvidenceKind::Verification => "verification_evidence",
        WorkEvidenceKind::Environment => "environment_evidence",
        WorkEvidenceKind::Imported => crate::task_sync::evidence::consumption::CONSUMPTION_KIND,
    };
    SqliteStore::insert_object(transaction, object_kind, object)?;
    transaction.execute(
        "INSERT INTO work_run_evidence (
             evidence_id, work_id, run_id, evidence_kind,
             workspace_id, source_revision, producer_session_id,
             producer_observation_id, check_fingerprint,
             verification_result, observed_at_ms, environment_fingerprint,
             environment_evidence_id, components_json
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
        params![
            object.key().as_str(),
            item.work_id.0.to_string(),
            run.run_id.0.to_string(),
            encode_state(projection.kind)?,
            projection.workspace_id,
            projection.source_revision,
            projection.producer_session_id.0,
            projection.producer_observation.map(ObjectId::as_str),
            projection.check_fingerprint.map(ObjectId::as_str),
            projection.verification_result.as_deref(),
            projection.observed_at.timestamp_millis(),
            projection.environment_fingerprint.map(ObjectId::as_str),
            projection.environment_evidence.map(ObjectId::as_str),
            projection.components_json.as_deref(),
        ],
    )?;
    match projection.kind {
        WorkEvidenceKind::Verification => {
            super::sync_projections::record_fixed_note_exclusion_on(
                transaction,
                item.work_id,
                "host verification",
            )?;
        }
        WorkEvidenceKind::Environment => {
            super::sync_projections::record_fixed_note_exclusion_on(
                transaction,
                item.work_id,
                "environment",
            )?;
        }
        WorkEvidenceKind::Generic | WorkEvidenceKind::Imported => {}
    }
    let positions = append_to_work_feeds(
        transaction,
        &item.project_id,
        item.root_id,
        Some(run.run_id),
        None,
        object_kind,
        object,
    )?;
    if let Some(note) = projection.note {
        super::note_index::append_native(
            transaction,
            &positions,
            object.key(),
            &super::note_index::NativeNote::Verification(note),
        )?;
    } else if projection.kind == WorkEvidenceKind::Imported {
        imported::append_note_on(transaction, &positions, object)?;
    }
    // A late record on a finished run is audit only: it never becomes a
    // contributor or a contribution of the root, whose sealed accounting
    // already closed over the run.
    let root_changed = !run.is_finished()
        && (expect_root_contributor(&mut root_execution, session_id)
            | add_root_contribution(&mut root_execution, session_id, object.key()));
    if root_changed {
        root_execution.revision += 1;
        root_execution.updated_at = recorded_at;
        persist_root_execution(transaction, &root_execution)?;
    }
    let claim = load_work_claim_optional(transaction, run.run_id)?;
    let event = WorkEventDraft {
        schema_version: SCHEMA_VERSION,
        project_id: item.project_id.clone(),
        root_id: item.root_id,
        work_id: item.work_id,
        run_id: Some(run.run_id),
        revision: item.revision,
        work: item,
        run: Some(run),
        root_execution: Some(root_execution),
        claim,
        handoff_offer: None,
        blocker: None,
        transition: WorkTransition::TypedEvidenceAdded {
            evidence: object.key().clone(),
            evidence_kind: projection.kind,
        },
        actor: actor.clone(),
        created_at: recorded_at,
    };
    append_work_event(transaction, &event)?;
    Ok(object.key().clone())
}

#[cfg(test)]
pub(in crate::storage) fn append_control_execution_observation_on(
    transaction: &Transaction<'_>,
    observation: &ExecutionObservation,
) -> Result<ObjectId, StoreError> {
    let item = load_work_item(transaction, observation.binding.work_id)?;
    let run = load_work_run(transaction, observation.binding.run_id)?;
    let root_execution = load_root_execution(transaction, observation.binding.root_execution_id)?;
    if item.project_id != observation.project_id
        || item.root_id != root_execution.root_id
        || run.work_id != item.work_id
        || run.root_execution_id != root_execution.root_execution_id
        || observation.binding.root_execution_id != run.root_execution_id
    {
        return Err(StoreError::InvalidWorkProjection(
            "execution observation binding does not match canonical work state".into(),
        ));
    }
    let object = CanonicalObject::mint(observation)?;
    SqliteStore::insert_object(transaction, "execution_observation", &object)?;
    let positions = append_to_work_feeds(
        transaction,
        &item.project_id,
        item.root_id,
        Some(run.run_id),
        None,
        "execution_observation",
        &object,
    )?;
    let trigger_position = positions
        .iter()
        .find(|position| position.feed == FeedId::RunExecution(run.run_id))
        .cloned()
        .ok_or_else(|| {
            StoreError::InvalidWorkProjection(
                "execution observation did not receive a run-feed position".into(),
            )
        })?;
    // A late observation on a finished run is kept for audit under its
    // original binding, but it opens no obligation: the run's seal already
    // froze what it owed, and nobody can act on the run again.
    if !run.is_finished() {
        append_builtin_obligations_on(
            transaction,
            &crate::domain::SourceObservation::admitted(object.key().clone(), observation),
            &trigger_position,
        )?;
    }
    Ok(object.key().clone())
}

pub(super) fn obligation_rule_set_for_observation_on(
    connection: &Connection,
    observation: &crate::domain::SourceObservation,
) -> Result<crate::domain::ObligationRuleSet, StoreError> {
    SqliteStore::load_obligation_rule_set_on(connection, &observation.obligation_rule_set)
}

/// Opens the obligations `observation`'s rule set asks of it, triggered by
/// the source record itself at `trigger_position`.
pub(in crate::storage::work) fn append_builtin_obligations_on(
    transaction: &Transaction<'_>,
    observation: &crate::domain::SourceObservation,
    trigger_position: &FeedPosition,
) -> Result<Vec<ObjectId>, StoreError> {
    let item = load_work_item(transaction, observation.binding.work_id)?;
    let mut definitions = Vec::new();
    let rule_set = obligation_rule_set_for_observation_on(transaction, observation)?;
    for (rule, requirement) in
        crate::control::evaluate_obligation_rules(&rule_set, observation.source_changed)
    {
        let obligation = WorkObligation {
            schema_version: SCHEMA_VERSION,
            obligation_id: WorkObligationId::new(),
            project_id: item.project_id.clone(),
            root_execution_id: observation.binding.root_execution_id,
            root_id: item.root_id,
            work_id: item.work_id,
            run_id: observation.binding.run_id,
            work_revision: observation.binding.work_revision,
            rule_set: observation.obligation_rule_set.clone(),
            rule,
            triggering_observation: observation.record.clone(),
            trigger_position: trigger_position.clone(),
            requirement,
            opened_at: observation.recorded_at,
        };
        definitions.push(persist_obligation_on(transaction, &obligation)?);
    }
    Ok(definitions)
}

/// Stores one obligation as a record, on the feeds and in the projection,
/// returning the definition's id.
fn persist_obligation_on(
    transaction: &Transaction<'_>,
    obligation: &WorkObligation,
) -> Result<ObjectId, StoreError> {
    persist_obligation_with_id_on(transaction, obligation, None)
}

fn persist_obligation_with_id_on(
    transaction: &Transaction<'_>,
    obligation: &WorkObligation,
    planned: Option<&ObjectId>,
) -> Result<ObjectId, StoreError> {
    let object = match planned {
        Some(id) => CanonicalObject::identified(id, obligation)?,
        None => CanonicalObject::mint(obligation)?,
    };
    SqliteStore::insert_object(transaction, "work_obligation", &object)?;
    append_to_work_feeds(
        transaction,
        &obligation.project_id,
        obligation.root_id,
        Some(obligation.run_id),
        None,
        "work_obligation",
        &object,
    )?;
    transaction.execute(
        "INSERT INTO work_run_obligations (
             obligation_id, definition_id, project_id, root_execution_id,
             root_id, work_id, run_id, work_revision, rule_set_id, rule_id, rule_version,
             triggering_observation_id, trigger_position, check_kind,
             check_fingerprint, state, opened_at_ms
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)",
        params![
            obligation.obligation_id.0.to_string(),
            object.key().as_str(),
            obligation.project_id.0,
            obligation.root_execution_id.0.to_string(),
            obligation.root_id.0.to_string(),
            obligation.work_id.0.to_string(),
            obligation.run_id.0.to_string(),
            obligation.work_revision,
            obligation.rule_set.as_str(),
            obligation.rule.rule_id,
            obligation.rule.rule_version,
            obligation.triggering_observation.as_str(),
            obligation.trigger_position.position,
            encode_state(obligation.requirement.check_kind)?,
            obligation
                .requirement
                .check_fingerprint
                .as_ref()
                .map(ObjectId::as_str),
            encode_state(WorkObligationState::Open)?,
            obligation.opened_at.timestamp_millis(),
        ],
    )?;
    Ok(object.key().clone())
}

pub(super) use crate::control::{
    acceptance_binding_criterion as binding_rule_criterion, acceptance_binding_rule as binding_rule,
};

/// Opens one obligation on the item's run for each bound criterion the run
/// does not already hold an obligation for, triggered by the planning event
/// (creation, claim or revision) at `trigger_position`. An obligation waived
/// by an earlier revision does not count as held: the binding was re-authored
/// and opens again from this trigger. `reauthored` names the positions whose
/// criterion this revision rewrote under an unchanged binding: an obligation
/// an earlier revision opened there answers for the old sentence, so it does
/// not count as held either. Returns the definitions opened.
pub(super) fn open_binding_obligations_on(
    transaction: &Transaction<'_>,
    item: &WorkItem,
    run: &WorkRun,
    trigger: &ObjectId,
    trigger_position: &FeedPosition,
    reauthored: &[usize],
    now: DateTime<Utc>,
) -> Result<Vec<ObjectId>, StoreError> {
    binding_construction::open_on(
        transaction,
        item,
        run,
        trigger,
        trigger_position,
        reauthored,
        now,
        None,
    )
}

/// The obligation that answers for `binding` on a run: the newest, by
/// trigger position, opened for its criterion and requirement. One a
/// revision opened again supersedes the record an earlier sentence
/// satisfied.
pub(super) fn binding_obligation<'a>(
    records: &'a [WorkObligationRecord],
    binding: &crate::domain::AcceptanceBinding,
) -> Option<&'a WorkObligationRecord> {
    newest_binding_obligation(
        records.iter().map(|record| (&record.obligation, record)),
        binding,
    )
}

/// Select the same obligation from native rows or witnessed feed definitions.
pub(super) fn newest_binding_obligation<'a, T>(
    definitions: impl Iterator<Item = (&'a WorkObligation, T)>,
    binding: &crate::domain::AcceptanceBinding,
) -> Option<T> {
    let rule = binding_rule(binding.criterion);
    definitions
        .filter(|(obligation, _)| {
            obligation.rule == rule && obligation.requirement == binding.requirement
        })
        .max_by_key(|(obligation, _)| {
            (
                obligation.trigger_position.position,
                obligation.obligation_id.0,
            )
        })
        .map(|(_, selected)| selected)
}

/// The verification that satisfied a binding's newest obligation, when that
/// obligation is satisfied. Only then can a self-asserted completion cite a
/// verification for the bound criterion; a waived or open one adds none.
pub(super) fn satisfied_binding<'a>(
    records: &'a [WorkObligationRecord],
    binding: &crate::domain::AcceptanceBinding,
) -> Option<&'a ObjectId> {
    let record = binding_obligation(records, binding)
        .filter(|record| record.state == WorkObligationState::Satisfied)?;
    match record.resolution.as_ref().map(|event| &event.resolution) {
        Some(WorkObligationResolution::Satisfied { evidence, .. }) => Some(evidence),
        _ => None,
    }
}

/// Resolves as waived, in the revising actor's name, every open obligation on
/// `run_id` that an acceptance binding opened and the revised item no longer
/// binds, or binds at a position in `reauthored`, whose criterion this
/// revision rewrote. Revision is how a requirement changes; the waiver is the
/// audited record of that change on the obligation it retires.
pub(super) fn waive_unbound_obligations_on(
    transaction: &Transaction<'_>,
    item: &WorkItem,
    run_id: WorkRunId,
    reauthored: &[usize],
    actor: &crate::domain::ActorContext,
    now: DateTime<Utc>,
) -> Result<Vec<ObjectId>, StoreError> {
    binding_construction::waive_on(transaction, item, run_id, reauthored, actor, now, None)
}

/// Savepoint that brackets completion's untested-change waivers, so a
/// recovery answer can read the state before them.
const UNTESTED_WAIVERS_SAVEPOINT: &str = "completion_untested_waivers";

/// The recovery answer for `cause`, read after rolling back to
/// [`UNTESTED_WAIVERS_SAVEPOINT`]: the returned page shows what the store
/// holds once the refused completion's transaction is dropped, never a waiver
/// that rollback discards.
fn recovery_before_untested_waivers(
    transaction: &Transaction<'_>,
    item: &WorkItem,
    run_id: WorkRunId,
    cause: WorkCompletionRecoveryCause,
) -> Result<CompleteWorkStorageResult, StoreError> {
    transaction.execute_batch(&format!("ROLLBACK TO {UNTESTED_WAIVERS_SAVEPOINT}"))?;
    let open_obligation_check = match &cause {
        WorkCompletionRecoveryCause::OpenObligation { obligation_id, .. } => {
            assessment::open_obligation_check_on(transaction, run_id, *obligation_id)?
        }
        _ => None,
    };
    let mut recovery = completion_recovery_snapshot_on(
        transaction,
        item,
        run_id,
        cause,
        StaleRecoveryContext::default(),
    )?;
    recovery.recovery.open_obligation_check = open_obligation_check.map(Box::new);
    Ok(CompleteWorkStorageResult::Recovery(recovery))
}

fn completion_needs_live_input_on(
    connection: &Connection,
    request: &CompleteWorkRequest,
) -> Result<bool, StoreError> {
    let item = load_work_item(connection, request.work_id)?;
    if SqliteStore::load_acceptance_evaluation_policy_on(connection)?.is_evaluated()
        || !item.acceptance_bindings.is_empty()
    {
        return Ok(true);
    }
    let citations: Vec<_> = if request.acceptance.is_empty() {
        request.evidence.iter().collect()
    } else {
        request
            .acceptance
            .iter()
            .filter(|result| result.satisfied)
            .flat_map(|result| &result.evidence)
            .collect()
    };
    for id in citations {
        let kind: Option<String> = connection
            .query_row(
                "SELECT object_kind FROM objects WHERE object_id=?1",
                [id.as_str()],
                |row| row.get(0),
            )
            .optional()?;
        if kind.as_deref() != Some("verification_evidence") {
            continue;
        }
        let evidence: VerificationEvidence =
            load_typed_work_object(connection, id, "verification_evidence")?;
        if super::load_verification_producer_on(connection, &evidence)?
            .has_registered_live_input(&evidence)
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn resolve_live_registered_obligations_on(
    transaction: &Transaction<'_>,
    item: &WorkItem,
    run_id: WorkRunId,
    currency: &super::registered_commit_currency::LiveCurrency,
    actor: &crate::ActorContext,
    now: DateTime<Utc>,
) -> Result<(), StoreError> {
    let cut = current_run_feed_cut_on(transaction, run_id)?;
    for record in load_complete_work_obligation_records_on(transaction, run_id)? {
        if record.state != WorkObligationState::Open {
            continue;
        }
        let obligation = &record.obligation;
        let source_change = crate::control::is_source_change_obligation(&obligation.rule);
        if source_change
            && !crate::control::is_stock_source_change_obligation(
                &obligation.rule,
                &obligation.requirement,
            )
        {
            // Operator rules keep the post-change check required by the
            // ordinary matcher when verification is recorded.
            continue;
        }
        let selected = if source_change {
            currency.select_current_on(transaction, &obligation.requirement, cut.position)?
        } else {
            currency.select_on(transaction, &obligation.requirement, cut.position)?
        };
        let Some(decision) = selected else {
            continue;
        };
        super::registered_commit_currency::validate_decision_on(
            transaction,
            &decision,
            item.work_id,
            run_id,
            cut.position,
            Some(&obligation.requirement),
        )?;
        if !registered_obligation_matches_on(transaction, &decision, obligation, cut.position)? {
            continue;
        }
        let event = WorkObligationResolutionEvent {
            registered_input_decision: Some(decision.clone()),
            schema_version: SCHEMA_VERSION,
            project_id: item.project_id.clone(),
            obligation_id: obligation.obligation_id,
            definition: record.definition_id.clone(),
            run_id,
            resolution: WorkObligationResolution::Satisfied {
                evidence: decision.verification,
                evaluated_cut: cut.clone(),
            },
            actor: actor.clone(),
            created_at: now,
        };
        append_obligation_resolution_on(transaction, &record, &event)?;
    }
    Ok(())
}

fn registered_obligation_matches_on(
    connection: &Connection,
    decision: &crate::domain::RegisteredInputDecision,
    obligation: &WorkObligation,
    cut: i64,
) -> Result<bool, StoreError> {
    if obligation.trigger_position.position > cut {
        return Ok(false);
    }
    let evidence: VerificationEvidence =
        load_typed_work_object(connection, &decision.verification, "verification_evidence")?;
    let position =
        run_feed_position_for_object_on(connection, obligation.run_id, &decision.verification)?
            .position;
    if crate::control::acceptance_binding_criterion(&obligation.rule).is_some() {
        // Currency cannot make a check precede a criterion's definition.
        return Ok(position > obligation.trigger_position.position);
    }
    let root = named_root_context_on(
        connection,
        obligation.run_id,
        evidence.binding.claim_id,
        cut,
    )?;
    if !named_root::obligation_matches_named_root(connection, obligation, root.as_ref())? {
        return Ok(false);
    }
    // The live endpoint decides this root's currency even when a turn report
    // cannot locate its change. Located foreign/displaced changes remain
    // excluded by obligation_matches_named_root above. The legacy matcher
    // retains its position and completion-time floors.
    Ok(true)
}

fn satisfy_open_obligations_on(
    transaction: &Transaction<'_>,
    evidence: &VerificationEvidence,
    evidence_id: &ObjectId,
) -> Result<Vec<ObjectId>, StoreError> {
    let evaluated_cut = current_run_feed_cut_on(transaction, evidence.binding.run_id)?;
    let at_cut = assessment::VerificationAtCut::load_on(
        transaction,
        evidence.clone(),
        evidence_id,
        evaluated_cut.clone(),
    )?;
    let records = load_complete_work_obligation_records_on(transaction, evidence.binding.run_id)?
        .into_iter()
        .filter(|record| record.state == WorkObligationState::Open)
        .collect::<Vec<_>>();
    // Every open obligation is decided at the cut before any resolution is
    // appended.
    let mut satisfied = Vec::new();
    for record in &records {
        if at_cut.assess_on(transaction, &record.obligation)?
            == crate::control::ObligationAssessment::Matches
        {
            satisfied.push(record);
        }
    }
    let mut resolution_hashes = Vec::new();
    for record in satisfied {
        let event = WorkObligationResolutionEvent {
            registered_input_decision: None,
            schema_version: SCHEMA_VERSION,
            project_id: evidence.project_id.clone(),
            obligation_id: record.obligation.obligation_id,
            definition: record.definition_id.clone(),
            run_id: evidence.binding.run_id,
            resolution: WorkObligationResolution::Satisfied {
                evidence: evidence_id.clone(),
                evaluated_cut: evaluated_cut.clone(),
            },
            actor: evidence.actor.clone(),
            created_at: evidence.recorded_at,
        };
        let object = append_obligation_resolution_on(transaction, record, &event)?;
        resolution_hashes.push(object);
    }
    Ok(resolution_hashes)
}

fn append_obligation_resolution_on(
    transaction: &Transaction<'_>,
    record: &WorkObligationRecord,
    event: &WorkObligationResolutionEvent,
) -> Result<ObjectId, StoreError> {
    append_obligation_resolution_with_id_on(transaction, record, event, None)
}

fn append_obligation_resolution_with_id_on(
    transaction: &Transaction<'_>,
    record: &WorkObligationRecord,
    event: &WorkObligationResolutionEvent,
    planned: Option<&ObjectId>,
) -> Result<ObjectId, StoreError> {
    let (state, kind, evidence_id) = match &event.resolution {
        WorkObligationResolution::Satisfied { evidence, .. } => (
            WorkObligationState::Satisfied,
            "satisfied",
            Some(evidence.as_str()),
        ),
        WorkObligationResolution::Waived { .. } => (WorkObligationState::Waived, "waived", None),
        WorkObligationResolution::Displaced { .. } => {
            (WorkObligationState::Displaced, "displaced", None)
        }
    };
    let object = match planned {
        Some(id) => CanonicalObject::identified(id, event)?,
        None => CanonicalObject::mint(event)?,
    };
    SqliteStore::insert_object(transaction, "work_obligation_resolution", &object)?;
    append_to_work_feeds(
        transaction,
        &record.obligation.project_id,
        record.obligation.root_id,
        Some(record.obligation.run_id),
        None,
        "work_obligation_resolution",
        &object,
    )?;
    let changed = transaction.execute(
        "UPDATE work_run_obligations SET
             state = ?3, resolution_id = ?4, resolution_kind = ?5,
             evidence_id = ?6, resolved_at_ms = ?7
         WHERE obligation_id = ?1 AND definition_id = ?2
           AND state = 'open' AND resolution_id IS NULL",
        params![
            event.obligation_id.0.to_string(),
            record.definition_id.as_str(),
            encode_state(state)?,
            object.key().as_str(),
            kind,
            evidence_id,
            event.created_at.timestamp_millis(),
        ],
    )?;
    if changed != 1 {
        return Err(StoreError::InvalidWorkProjection(format!(
            "obligation {} lost its open-state compare-and-swap",
            event.obligation_id.0
        )));
    }
    Ok(object.key().clone())
}

/// Empty criterion evidence is an asserted result without a linked artifact.
/// Any explicit citation must still belong to the completion evidence set.
fn validate_acceptance(
    item: &WorkItem,
    completion_evidence: &[ObjectId],
    results: &[AcceptanceResult],
    actor_assurance: crate::domain::AssuranceLevel,
) -> Result<Vec<AcceptanceResult>, StoreError> {
    let shaped = normalize_completion_acceptance_shape(item, results, actor_assurance)?;
    let mut normalized = Vec::with_capacity(shaped.len());
    for mut result in shaped {
        result.evidence = unique_hashes(&result.evidence);
        normalized.push(result);
    }
    ensure_acceptance_citations_within(item, completion_evidence, &normalized)?;
    Ok(normalized)
}

/// The closure invariant shared by the self-asserted and evaluated routes:
/// every citation a sealed criterion carries belongs to the completion
/// evidence set, so the seal names it and the final checkpoint acknowledged
/// it.
fn ensure_acceptance_citations_within(
    item: &WorkItem,
    completion_evidence: &[ObjectId],
    results: &[AcceptanceResult],
) -> Result<(), StoreError> {
    let completion_evidence = completion_evidence
        .iter()
        .map(ObjectId::as_str)
        .collect::<HashSet<_>>();
    for result in results {
        if result
            .evidence
            .iter()
            .any(|hash| !completion_evidence.contains(hash.as_str()))
        {
            return Err(StoreError::WorkCompletionRefused {
                work: item.work_id,
                reason: format!(
                    "acceptance criterion {:?} cites evidence outside the completion evidence set",
                    result.criterion
                ),
            });
        }
    }
    Ok(())
}

pub(crate) fn normalize_completion_acceptance_shape(
    item: &WorkItem,
    results: &[AcceptanceResult],
    actor_assurance: crate::domain::AssuranceLevel,
) -> Result<Vec<AcceptanceResult>, StoreError> {
    if item.acceptance.len() != results.len() {
        let missing = item.acceptance.iter().find(|criterion| {
            !results
                .iter()
                .any(|result| result.criterion.trim() == criterion.as_str())
        });
        if let Some(criterion) = missing {
            return Err(StoreError::WorkCompletionRecoveryRequired {
                work: item.work_id,
                cause: WorkCompletionRecoveryCause::MissingAcceptance {
                    criterion: criterion.clone(),
                },
                context: Box::default(),
            });
        }
        return Err(StoreError::WorkCompletionRefused {
            work: item.work_id,
            reason: "acceptance results do not cover every current criterion".into(),
        });
    }
    let mut by_criterion = HashMap::new();
    for result in results {
        if result.assurance != actor_assurance {
            return Err(StoreError::WorkCompletionRefused {
                work: item.work_id,
                reason: "acceptance assurance must equal the completing actor assurance".into(),
            });
        }
        let criterion = normalize_text(
            &result.criterion,
            crate::storage::refusal_labels::ACCEPTANCE_CRITERION,
        )?;
        if by_criterion.insert(criterion, result).is_some() {
            return Err(StoreError::WorkCompletionRefused {
                work: item.work_id,
                reason: crate::storage::refusal_labels::DUPLICATE_ACCEPTANCE_CRITERION.into(),
            });
        }
    }
    let mut normalized = Vec::with_capacity(item.acceptance.len());
    for criterion in &item.acceptance {
        let Some(result) = by_criterion.get(criterion) else {
            return Err(StoreError::WorkCompletionRecoveryRequired {
                work: item.work_id,
                cause: WorkCompletionRecoveryCause::MissingAcceptance {
                    criterion: criterion.clone(),
                },
                context: Box::default(),
            });
        };
        if !result.satisfied {
            return Err(StoreError::WorkCompletionRecoveryRequired {
                work: item.work_id,
                cause: WorkCompletionRecoveryCause::MissingAcceptance {
                    criterion: criterion.clone(),
                },
                context: Box::default(),
            });
        }
        normalized.push(AcceptanceResult {
            criterion: criterion.clone(),
            satisfied: true,
            evidence: result.evidence.clone(),
            assurance: result.assurance,
            note: result.note.trim().to_owned(),
        });
    }
    Ok(normalized)
}
