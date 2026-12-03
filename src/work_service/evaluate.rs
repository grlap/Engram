//! `evaluate`: host-submitted acceptance verdicts recorded under the ambient
//! session's attributed identity. The core validates and binds; nothing here
//! calls a model or judges relevance.
//!
//! The response is bounded by construction: the actual representation is
//! measured before the commit with the same envelope it will have afterwards,
//! and verdict rows beyond the budget are omitted with an exact count rather
//! than truncated silently or failed after the record exists.

use chrono::{DateTime, Utc};
use serde_json::json;

use super::{
    LocalWorkService, MAX_AGENT_WORK_RESPONSE_BYTES, WorkEvaluateInput, WorkEvaluateResult,
    WorkEvaluationBlocking, WorkEvaluationProjection, WorkEvaluationVerdictRow,
    WorkMutationReceipt, compact_text, ensure_agent_response_budget,
};
use crate::domain::{
    AcceptanceBasis, AcceptanceEvaluation, AcceptanceEvaluationMode, AcceptanceSourceBasis,
    AcceptanceVerdict, CriterionVerdict, CriterionVerdictInput, EvaluatorModel,
    MAX_EVALUATOR_MODEL_SEGMENT_BYTES, RecordAcceptanceEvaluationRequest, SessionId, WorkItem,
    WorkRunId,
};
use crate::{DevelopmentNoopRedactor, ObjectId, SqliteStore, StoreError};

/// Bytes the service preflight leaves free for the `evaluate` word's own
/// JSON envelope on top of the fitted service result, so the word never
/// needs a post-commit refusal. The word receipt is the shared projection
/// (already inside the service envelope) plus these word-only fields, each
/// bounded by an admitted limit and counted at its worst-case compact JSON
/// escaping. Two of them admit interior control characters (a stored title
/// is only trimmed and its summary compaction keeps interior bytes; a
/// session id is only length-checked), and a control byte escapes to six
/// bytes (``); the others are hex, enum words, numbers, instants, or
/// the display pseudonym, which escape one to one: `operation` (~22),
/// `work` (`short_ref` 14, `title` at most `MAX_SUMMARY_BYTES` = 192 →
/// 1152 escaped, `lifecycle`, `revision`; ~1250), `claim` (`holder` label
/// "you" or a 29-byte pseudonym, allowed 64, plus an RFC 3339 instant;
/// ~150), the `evaluation` and `replayed` extras on the evaluation block
/// (at most ~100 for supported 64-character ids),
/// `obligations` counts (~45), `omissions` (at most one entry per `next`
/// section, seven; ~490), `full_detail` (~50), an empty `reminders` list and
/// one retained `next` command (~70), and `effective_session_id` at the
/// 64-byte session bound → 384 escaped (~410): about 2.5 KiB, under this
/// reserve with margin. Reminders and the extra `next` commands are shed by
/// the word before the reserve is relied upon, and the word's last resort
/// is a minimal measured provenance receipt. The verbs tests pin this
/// derivation by constructing that maximal envelope from a real receipt
/// with control-character fields, by pinning the minimal receipt's size,
/// and by measuring a real word receipt against its service result. The
/// word's focus disclosure is reserved on top: the word fits its receipt to
/// the budget less that disclosure's room.
pub const EVALUATE_WORD_RESERVE: usize =
    EVALUATE_WORD_ONLY_RESERVE + crate::storage::FOCUS_CHANGE_RESERVE;

/// The room for the word's own envelope alone, without the focus disclosure
/// reserved beside it; the derivation above measures against this.
pub const EVALUATE_WORD_ONLY_RESERVE: usize = 3072;

const SERVICE_ENVELOPE_BUDGET: usize = MAX_AGENT_WORK_RESPONSE_BYTES - EVALUATE_WORD_RESERVE;

struct OwedReplay {
    run: crate::domain::WorkRunId,
    registration_owed: bool,
    focus_owed: bool,
}

enum ReplaySnapshotOutcome {
    Answered(Box<(WorkEvaluateResult, Option<crate::WorkFocusView>)>),
    Owed(OwedReplay),
    Miss,
}

fn map_preflight_expiry(error: StoreError) -> StoreError {
    crate::storage::map_expired_phase_error(
        crate::storage::WorkWriterAdmissionPhase::ReadOnlyReplay,
        error,
    )
}

#[cfg(test)]
thread_local! {
    static BEFORE_REPLAY_SETTLE_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
    static AFTER_REPLAY_RESPONSE_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn with_before_replay_settle_hook<T>(
    hook: impl FnOnce() + 'static,
    act: impl FnOnce() -> T,
) -> T {
    struct Restore(Option<Box<dyn FnOnce()>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            BEFORE_REPLAY_SETTLE_HOOK.with(|slot| {
                *slot.borrow_mut() = self.0.take();
            });
        }
    }
    let previous = BEFORE_REPLAY_SETTLE_HOOK.with(|slot| slot.borrow_mut().replace(Box::new(hook)));
    let _restore = Restore(previous);
    act()
}

#[cfg(test)]
fn fire_before_replay_settle_hook() {
    let hook = BEFORE_REPLAY_SETTLE_HOOK.with(|slot| slot.borrow_mut().take());
    if let Some(hook) = hook {
        hook();
    }
}

#[cfg(test)]
pub(crate) fn with_after_replay_response_hook<T>(
    hook: impl FnOnce() + 'static,
    act: impl FnOnce() -> T,
) -> T {
    struct Restore(Option<Box<dyn FnOnce()>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            AFTER_REPLAY_RESPONSE_HOOK.with(|slot| {
                *slot.borrow_mut() = self.0.take();
            });
        }
    }
    let previous =
        AFTER_REPLAY_RESPONSE_HOOK.with(|slot| slot.borrow_mut().replace(Box::new(hook)));
    let _restore = Restore(previous);
    act()
}

#[cfg(test)]
fn fire_after_replay_response_hook() {
    let hook = AFTER_REPLAY_RESPONSE_HOOK.with(|slot| slot.borrow_mut().take());
    if let Some(hook) = hook {
        hook();
    }
}

impl LocalWorkService {
    /// The evaluation alone, without the item's view, for tests that read
    /// only the evaluation's result.
    #[cfg(test)]
    pub(crate) fn work_evaluate_on(
        &self,
        input: &WorkEvaluateInput,
        now: DateTime<Utc>,
    ) -> Result<WorkEvaluateResult, StoreError> {
        self.evaluate_on(input, false, now)
            .map(|(result, _)| result)
    }

    /// Records one acceptance evaluation on the targeted item's active run,
    /// and returns it with the item's view captured atomically inside the
    /// committing transaction (or read-only replay snapshot) before `COMMIT`,
    /// so no SQLite read runs after commit.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the target or revision basis is stale, a
    /// word is unknown, a citation is malformed, the core refuses the record
    /// for policy, identity, criteria, provenance, or size reasons, or the
    /// row-free response envelope cannot fit the agent budget (checked
    /// before anything is recorded).
    pub(crate) fn work_evaluate_viewed_on(
        &self,
        input: &WorkEvaluateInput,
        now: DateTime<Utc>,
    ) -> Result<(WorkEvaluateResult, crate::WorkFocusView), StoreError> {
        let (result, view) = self.evaluate_on(input, true, now)?;
        let view = view.ok_or_else(|| {
            StoreError::InvalidWorkProjection(
                "work_evaluate response view missing after atomic evaluation".into(),
            )
        })?;
        Ok((result, view))
    }

    fn evaluate_on(
        &self,
        input: &WorkEvaluateInput,
        want_view: bool,
        now: DateTime<Utc>,
    ) -> Result<(WorkEvaluateResult, Option<crate::WorkFocusView>), StoreError> {
        let ParsedEvaluation {
            mode,
            verdicts,
            evaluator_model,
            supersedes,
            verdict_bytes,
        } = parse_evaluation_words(input)?;
        // The open, the source read and the write share one deadline; inside
        // the word's own, the earlier one holds.
        let _deadline = crate::storage::OperationDeadlineScope::operation();
        // The session registers just before the evaluation's first write,
        // after the checks below. `lock_store_at` scopes SQLite lock waits on
        // the cached connection to the active operation deadline.
        let mut store = self.lock_store_at(now)?;
        let target = self
            .resolve_target(&store, input.work_ref.as_deref())
            .map_err(map_preflight_expiry)?;
        let basis = self
            .protocol_basis(&store, true, false, target, now)
            .map_err(map_preflight_expiry)?;
        let work = basis.focused_work.clone().ok_or_else(|| {
            StoreError::InvalidWorkProjection("evaluation attempt has no bound focused work".into())
        })?;
        let mut request = RecordAcceptanceEvaluationRequest {
            project_id: self.project_id.clone(),
            work_id: work.work_id,
            // The submitted basis, not the current revision: an exact resend
            // must produce the identity it produced when it was recorded.
            expected_work_revision: input.acceptance_basis,
            evaluated_through: input.evidence_basis,
            mode,
            execution_identity: input.execution_identity.clone(),
            parent_session: input.parent_session.clone().map(SessionId),
            evaluator_model,
            source_basis: AcceptanceSourceBasis::from_declaration(input.source_id.clone()),
            verdicts,
            evaluator: self.actor("work_evaluate", "record an acceptance evaluation"),
            attempt_key: input.attempt.clone(),
            recorded_at: now,
            supersedes,
        };
        crate::storage::validate_evaluation_verdicts(
            work.work_id,
            request
                .verdicts
                .iter()
                .zip(&input.verdicts)
                .map(|(v, submitted)| {
                    (
                        v.criterion,
                        v.verdict,
                        v.basis,
                        v.rationale.as_str(),
                        submitted.evidence.len(),
                    )
                }),
        )?;
        crate::storage::validate_evaluation_metadata(&request)?;
        for verdict in &input.verdicts {
            for value in &verdict.evidence {
                crate::storage::validate_criterion_evidence_locator(value).map_err(|reason| {
                    StoreError::AcceptanceEvaluationRefused {
                        work: work.work_id,
                        reason: format!("criterion {} cites {value}: {reason}", verdict.criterion),
                    }
                })?;
            }
        }
        // The record holds the verdict list under its own key, each verdict
        // with its criterion's text and resolved citations, so it is larger
        // than that list with those at their smallest: a list at the cap
        // proves the record over it, whatever the item and the run supply, and
        // an evaluation already recorded under the cap is never refused here.
        // Storage checks the record's exact bytes. The bases name a revision
        // (from 1) and a feed position (from 0). Each is refused before a
        // holder's focus moves, with the refusal the record would get.
        if verdict_bytes >= crate::domain::MAX_ACCEPTANCE_EVALUATION_CONTENT_BYTES {
            return Err(StoreError::AcceptanceEvaluationRefused {
                work: work.work_id,
                reason: format!(
                    "the evaluation's verdicts alone take {verdict_bytes} canonical bytes, so the record would pass the {} byte cap; shorten the rationales",
                    crate::domain::MAX_ACCEPTANCE_EVALUATION_CONTENT_BYTES
                ),
            });
        }
        if input.evidence_basis < 0 {
            return Err(StoreError::AcceptanceEvaluationRefused {
                work: work.work_id,
                reason: format!(
                    "evidence basis {} is not a position on this run's feed; re-read show",
                    input.evidence_basis
                ),
            });
        }
        if input.acceptance_basis < 1 {
            return Err(StoreError::AcceptanceEvaluationRefused {
                work: work.work_id,
                reason: format!(
                    "acceptance basis {} must be positive; use the acceptance_basis printed by show",
                    input.acceptance_basis
                ),
            });
        }
        // A fresh process-default session registers inside the evaluation's
        // own write transaction below, or on a replay just before it answers,
        // so no refusal leaves a session behind. Successful results navigate
        // under the holder policy; an independent evaluator does not hold
        // the item and leaves its focus where it was.
        // The run an attempt binds: the active run, or the latest run when
        // the item has since completed, so an exact resend can still find
        // the committed attempt. Fresh writes are admitted only further down.
        let run_id = match work.active_run_id {
            Some(run_id) => run_id,
            None => store
                .latest_work_run(work.work_id)
                .map_err(map_preflight_expiry)?
                .map(|run| run.run_id)
                .ok_or_else(|| StoreError::AcceptanceEvaluationRefused {
                    work: work.work_id,
                    reason: "the item has no active run to evaluate".into(),
                })?,
        };
        self.resolve_evaluation_citations(&store, &work, run_id, input, &mut request)?;
        let full_detail = format!("engram work show {} --full", work.short_ref);
        let attempt = crate::storage::acceptance_attempt_identity(&request, run_id)?;

        // An exact resend recovers the committed attempt, current claim,
        // session row, focus, and complete response on one consistent read
        // snapshot before any fresh write admission, whatever the item's
        // revision or lifecycle is now; a contradicting payload under the same
        // explicit key conflicts here.
        let register_at = self.process_default_registration_due(now);
        if crate::storage::operation_deadline::is_expired() {
            return Err(crate::storage::deadline_passed_for(
                crate::storage::WorkWriterAdmissionPhase::ReadOnlyReplay,
            ));
        }
        let early = store
            .work_read_snapshot(|store| {
                let outcome = match store.probe_acceptance_evaluation_replay(
                    &request,
                    register_at.map(|at| (&self.session_id, at)),
                    target.is_some(),
                    &self.session_id,
                    Some(run_id),
                    Some((run_id, &attempt)),
                )? {
                    None => ReplaySnapshotOutcome::Miss,
                    Some(probe) if !probe.registration_owed && !probe.focus_owed => {
                        let (result, view) = self.build_evaluation_response(
                            store,
                            &probe.item,
                            &probe.receipt,
                            &full_detail,
                            None,
                            want_view,
                            now,
                        )?;
                        #[cfg(test)]
                        fire_after_replay_response_hook();
                        ReplaySnapshotOutcome::Answered(Box::new((result, view)))
                    }
                    Some(probe) => ReplaySnapshotOutcome::Owed(OwedReplay {
                        run: probe.run,
                        registration_owed: probe.registration_owed,
                        focus_owed: probe.focus_owed,
                    }),
                };
                if crate::storage::operation_deadline::is_expired() {
                    return Err(crate::storage::deadline_passed_for(
                        crate::storage::WorkWriterAdmissionPhase::ReadOnlyReplay,
                    ));
                }
                Ok(outcome)
            })
            .map_err(map_preflight_expiry)?;
        match early {
            ReplaySnapshotOutcome::Answered(answered) => {
                if register_at.is_some() {
                    self.process_default_registered();
                }
                return Ok(*answered);
            }
            ReplaySnapshotOutcome::Owed(owed) => {
                return self.settle_replay_obligations(
                    &mut store,
                    &request,
                    owed,
                    register_at,
                    target.is_some(),
                    Some((run_id, &attempt)),
                    &full_detail,
                    want_view,
                    now,
                );
            }
            ReplaySnapshotOutcome::Miss => {}
        }
        // Preflight the actual representation before the commit. The item
        // receipt, guidance, and obligation page do not change with the
        // record, so the row prefix that fits now fits afterwards too; the
        // placeholder fingerprint is at least as long as supported record ids,
        // and the attempt key is the exact one the core will record.
        let acceptance_basis = store
            .acceptance_basis(&work)
            .map_err(map_preflight_expiry)?;
        if acceptance_basis != input.acceptance_basis {
            return Err(StoreError::AcceptanceBasisConflict {
                work: work.work_id,
                expected: input.acceptance_basis,
                current: acceptance_basis,
            });
        }
        if work.active_run_id != Some(run_id) {
            return Err(StoreError::AcceptanceEvaluationRefused {
                work: work.work_id,
                reason: "the item has no active run to evaluate".into(),
            });
        }
        let preview = preview_projection(
            &request,
            &work,
            run_id,
            full_detail.clone(),
            attempt.key.clone(),
        );
        let placeholder = ObjectId::from_canonical_bytes(b"acceptance evaluation preflight");
        let mut preflight = self
            .assemble(&store, &work, placeholder, false, preview, now)
            .map_err(map_preflight_expiry)?;
        if !fit_projection(&mut preflight)? {
            return Err(StoreError::InvalidWorkProjection(
                "work_evaluate response envelope exceeds the agent protocol limit before any verdict row; nothing was recorded"
                    .into(),
            ));
        }
        let visible = preflight.projection.verdicts.len();

        // The record, the session's registration, a holder's focus, and the
        // response assembly all run on the single committing transaction
        // before COMMIT: once COMMIT returns, nothing is left to read or
        // write, so no post-commit contention can delay or fail the answer.
        // A holder's focus moves to a named item only, as it always has.
        let register_at = self.process_default_registration_due(now);
        let register = register_at.map(|now| (&self.session_id, now));
        let outcome = store.record_acceptance_evaluation_for_run_with_response(
            &request,
            &DevelopmentNoopRedactor,
            register,
            target.is_some(),
            run_id,
            &attempt,
            |store, committed_item, receipt| {
                self.build_evaluation_response(
                    store,
                    committed_item,
                    receipt,
                    &full_detail,
                    Some(visible),
                    want_view,
                    now,
                )
            },
        )?;
        if register_at.is_some() {
            self.process_default_registered();
        }
        Ok(outcome)
    }

    fn resolve_evaluation_citations(
        &self,
        store: &SqliteStore,
        work: &WorkItem,
        run_id: crate::domain::WorkRunId,
        input: &WorkEvaluateInput,
        request: &mut RecordAcceptanceEvaluationRequest,
    ) -> Result<(), StoreError> {
        // A citation is what the agent saw: a note/gate locator from `show
        // --notes --gates`, resolved exactly as `done --link` resolves it
        // (observations, inherited members, and other runs refuse), or the
        // full record id of host-minted verification or environment evidence on
        // this run, which no locator window prints.
        let index = store
            .work_record_index(
                &self.project_id,
                work.work_id,
                crate::storage::WorkRecordKind::NotesWithGates,
            )
            .map_err(map_preflight_expiry)?;
        let resolve_citation = |criterion: usize, value: &str| -> Result<ObjectId, StoreError> {
            if let Ok(record_id) = value.parse::<ObjectId>()
                && store
                    .host_minted_run_evidence(run_id, &record_id)
                    .map_err(map_preflight_expiry)?
            {
                return Ok(record_id);
            }
            match store
                .resolve_criterion_evidence_classified(
                    &self.project_id,
                    work.work_id,
                    run_id,
                    value,
                    &index,
                )
                .map_err(map_preflight_expiry)?
            {
                Ok(record) => Ok(record),
                Err(failure) => {
                    let reason = format!("criterion {criterion} cites {value}: {}", failure.reason);
                    if failure.not_on_run {
                        use crate::domain::{
                            AcceptanceEvaluationAdmissionCause, CitationAdmissionCause,
                            EvaluationAdmissionRemedy, EvaluationCitationMismatch,
                        };
                        Err(StoreError::AcceptanceEvaluationAdmissionRefused {
                            work: work.work_id,
                            reason,
                            cause: Box::new(AcceptanceEvaluationAdmissionCause::Citation(
                                Box::new(CitationAdmissionCause {
                                    mismatch: EvaluationCitationMismatch::NotOnRun,
                                    criterion,
                                    citation: value.into(),
                                    run_id,
                                    evaluated_cut: input.evidence_basis,
                                    citation_position: None,
                                    requirement: work
                                        .acceptance_bindings
                                        .iter()
                                        .find(|binding| binding.criterion == criterion)
                                        .map(|binding| binding.requirement.clone()),
                                    checked_revision: None,
                                    judged_revision: None,
                                    producer_observation: None,
                                    citable_records: None,
                                    remedy: EvaluationAdmissionRemedy::ReadRunEvidence,
                                }),
                            )),
                        })
                    } else {
                        Err(StoreError::AcceptanceEvaluationRefused {
                            work: work.work_id,
                            reason,
                        })
                    }
                }
            }
        };
        for (verdict, submitted) in request.verdicts.iter_mut().zip(&input.verdicts) {
            verdict.evidence = submitted
                .evidence
                .iter()
                .map(|value| resolve_citation(verdict.criterion, value))
                .collect::<Result<Vec<_>, StoreError>>()?;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn settle_replay_obligations(
        &self,
        store: &mut SqliteStore,
        request: &RecordAcceptanceEvaluationRequest,
        initial: OwedReplay,
        register_at: Option<DateTime<Utc>>,
        focus_holder: bool,
        cached_attempt: Option<(crate::domain::WorkRunId, &crate::storage::AttemptIdentity)>,
        full_detail: &str,
        want_view: bool,
        now: DateTime<Utc>,
    ) -> Result<(WorkEvaluateResult, Option<crate::WorkFocusView>), StoreError> {
        // Re-probe on the already-matched run right before writer admission in
        // case a concurrent resend settled registration/focus, or the item
        // completed/reopened (ending the old claim), while we prepared to
        // settle obligations.
        #[cfg(test)]
        fire_before_replay_settle_hook();
        if crate::storage::operation_deadline::is_expired() {
            return Err(crate::storage::deadline_passed_for(
                crate::storage::WorkWriterAdmissionPhase::ReadOnlyReplay,
            ));
        }
        let fresh = store
            .work_read_snapshot(|store| {
                let outcome = match store.probe_acceptance_evaluation_replay(
                    request,
                    register_at.map(|at| (&self.session_id, at)),
                    focus_holder,
                    &self.session_id,
                    Some(initial.run),
                    cached_attempt,
                )? {
                    None => ReplaySnapshotOutcome::Miss,
                    Some(probe) if !probe.registration_owed && !probe.focus_owed => {
                        let (result, view) = self.build_evaluation_response(
                            store,
                            &probe.item,
                            &probe.receipt,
                            full_detail,
                            None,
                            want_view,
                            now,
                        )?;
                        ReplaySnapshotOutcome::Answered(Box::new((result, view)))
                    }
                    Some(probe) => ReplaySnapshotOutcome::Owed(OwedReplay {
                        run: probe.run,
                        registration_owed: probe.registration_owed,
                        focus_owed: probe.focus_owed,
                    }),
                };
                if crate::storage::operation_deadline::is_expired() {
                    return Err(crate::storage::deadline_passed_for(
                        crate::storage::WorkWriterAdmissionPhase::ReadOnlyReplay,
                    ));
                }
                Ok(outcome)
            })
            .map_err(map_preflight_expiry)?;
        let owed = match fresh {
            ReplaySnapshotOutcome::Answered(answered) => {
                if register_at.is_some() {
                    self.process_default_registered();
                }
                return Ok(*answered);
            }
            ReplaySnapshotOutcome::Owed(owed) => owed,
            ReplaySnapshotOutcome::Miss => initial,
        };
        let mut build = |store: &SqliteStore,
                         item: &WorkItem,
                         receipt: &crate::AcceptanceEvaluationReceipt| {
            self.build_evaluation_response(store, item, receipt, full_detail, None, want_view, now)
        };
        match store.replay_acceptance_evaluation_owing_with_response(
            request,
            &DevelopmentNoopRedactor,
            owed.run,
            register_at
                .filter(|_| owed.registration_owed)
                .map(|at| (&self.session_id, at)),
            owed.focus_owed,
            cached_attempt,
            &mut build,
        ) {
            Ok(outcome) => {
                if register_at.is_some() {
                    self.process_default_registered();
                }
                Ok(outcome)
            }
            Err(error)
                if crate::storage::is_transient_busy_error(&error)
                    && !crate::storage::operation_deadline::is_expired() =>
            {
                // Re-probe the pinned run on one read snapshot: if a concurrent
                // writer settled registration/focus or ended the claim, nothing
                // remains owed and we answer the replay from that snapshot.
                match store
                    .work_read_snapshot(|store| {
                        let found =
                            if let Some(rechecked) = store.probe_acceptance_evaluation_replay(
                                request,
                                register_at.map(|at| (&self.session_id, at)),
                                focus_holder,
                                &self.session_id,
                                Some(owed.run),
                                cached_attempt,
                            )? && !rechecked.registration_owed
                                && !rechecked.focus_owed
                            {
                                let outcome = self.build_evaluation_response(
                                    store,
                                    &rechecked.item,
                                    &rechecked.receipt,
                                    full_detail,
                                    None,
                                    want_view,
                                    now,
                                )?;
                                #[cfg(test)]
                                fire_after_replay_response_hook();
                                Some(outcome)
                            } else {
                                None
                            };
                        if crate::storage::operation_deadline::is_expired() {
                            return Err(crate::storage::deadline_passed_for(
                                crate::storage::WorkWriterAdmissionPhase::ReadOnlyReplay,
                            ));
                        }
                        Ok(found)
                    })
                    .map_err(map_preflight_expiry)
                {
                    Ok(Some(outcome)) => {
                        if register_at.is_some() {
                            self.process_default_registered();
                        }
                        Ok(outcome)
                    }
                    Err(
                        replay_error @ StoreError::WorkWriterAdmissionRefused {
                            phase: crate::storage::WorkWriterAdmissionPhase::ReadOnlyReplay,
                            ..
                        },
                    ) => Err(replay_error),
                    Ok(None) | Err(_) => Err(error),
                }
            }
            Err(error) => Err(error),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn build_evaluation_response(
        &self,
        store: &SqliteStore,
        work: &WorkItem,
        receipt: &crate::AcceptanceEvaluationReceipt,
        full_detail: &str,
        visible: Option<usize>,
        want_view: bool,
        now: DateTime<Utc>,
    ) -> Result<(WorkEvaluateResult, Option<crate::WorkFocusView>), StoreError> {
        let mut projection = project_record(&receipt.record, full_detail.to_owned());
        if let Some(visible) = visible {
            projection.verdicts.truncate(visible);
            projection.verdicts_omitted = projection.verdicts_total - projection.verdicts.len();
        }
        store.work_root_read_settled_write(|scope| {
            let mut result = self.assemble_in_scope(
                store,
                work,
                receipt.evaluation.clone(),
                receipt.replayed,
                projection,
                now,
                scope,
            )?;
            // Fit the envelope on the exact committed item and projection,
            // keeping every count exact.
            fit_projection(&mut result)?;
            ensure_agent_response_budget(&result, "work_evaluate")?;
            let view = if want_view {
                Some(self.focus_view_settled_in_scope(
                    store,
                    work.work_id,
                    false,
                    true,
                    now,
                    scope,
                )?)
            } else {
                None
            };
            Ok((result, view))
        })
    }

    fn assemble(
        &self,
        store: &SqliteStore,
        work: &WorkItem,
        evaluation: ObjectId,
        replayed: bool,
        projection: WorkEvaluationProjection,
        now: DateTime<Utc>,
    ) -> Result<WorkEvaluateResult, StoreError> {
        store.work_root_read_snapshot(|scope| {
            self.assemble_in_scope(store, work, evaluation, replayed, projection, now, scope)
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn assemble_in_scope(
        &self,
        store: &SqliteStore,
        work: &WorkItem,
        evaluation: ObjectId,
        replayed: bool,
        projection: WorkEvaluationProjection,
        now: DateTime<Utc>,
        scope: &crate::storage::RootReadScope<'_>,
    ) -> Result<WorkEvaluateResult, StoreError> {
        // The compact mutation receipt keeps scalar facts only; the bounded
        // projection travels beside it as typed data.
        let mutation = WorkMutationReceipt {
            work_id: work.work_id,
            work_ref: work.short_ref.clone(),
            revision: work.revision,
            control_binding: None,
            result: json!({
                "evaluation": evaluation.as_str(),
                "replayed": replayed,
            }),
        };
        let update = self.work_update_result_in_scope(
            store,
            "evaluate",
            work.work_id,
            serde_json::to_value(&mutation)?,
            now,
            scope,
        )?;
        Ok(WorkEvaluateResult {
            operation: update.operation,
            receipt: update.receipt,
            evaluation,
            replayed,
            projection,
            obligations: update.obligations,
            obligation_page: update.obligation_page,
            allowed_next: update.allowed_next,
        })
    }
}

/// Keeps the longest verdict-row prefix whose whole response fits the
/// service share of the agent budget (the word's reserve stays free),
/// counting the rest as omitted. Returns whether the row-free envelope
/// itself fits.
fn fit_projection(result: &mut WorkEvaluateResult) -> Result<bool, StoreError> {
    let fits = |result: &WorkEvaluateResult| -> Result<bool, StoreError> {
        Ok(serde_json::to_vec(result)?.len() < SERVICE_ENVELOPE_BUDGET)
    };
    if fits(result)? {
        return Ok(true);
    }
    let rows = std::mem::take(&mut result.projection.verdicts);
    let total = result.projection.verdicts_total;
    let (mut lower, mut upper) = (0, rows.len());
    while lower < upper {
        let probe = lower + (upper - lower).div_ceil(2);
        result.projection.verdicts = rows[..probe].to_vec();
        result.projection.verdicts_omitted = total - probe;
        if fits(result)? {
            lower = probe;
        } else {
            upper = probe - 1;
        }
    }
    result.projection.verdicts = rows[..lower].to_vec();
    result.projection.verdicts_omitted = total - lower;
    fits(result)
}

/// The projection the response would carry, built from the request before
/// the record exists: the same rows and counts the record will produce.
pub(super) fn preview_projection(
    request: &RecordAcceptanceEvaluationRequest,
    work: &WorkItem,
    run_id: WorkRunId,
    full_detail: String,
    attempt_key: String,
) -> WorkEvaluationProjection {
    let mut inputs = request.verdicts.iter().collect::<Vec<_>>();
    inputs.sort_by_key(|verdict| verdict.criterion);
    let rows = inputs
        .iter()
        .map(|verdict| {
            let mut evidence = verdict.evidence.clone();
            evidence.sort();
            evidence.dedup();
            (
                verdict.criterion,
                verdict.verdict,
                verdict.basis,
                evidence.len(),
                work.acceptance
                    .get(verdict.criterion.wrapping_sub(1))
                    .map_or("", String::as_str),
            )
        })
        .collect::<Vec<_>>();
    projection_from_rows(
        request.mode,
        work.revision,
        run_id,
        request.evaluated_through,
        &rows,
        request.source_basis.as_ref(),
        attempt_key,
        request.supersedes.clone(),
        full_detail,
    )
}

/// The projection of a recorded evaluation.
fn project_record(record: &AcceptanceEvaluation, full_detail: String) -> WorkEvaluationProjection {
    let rows = record
        .verdicts
        .iter()
        .enumerate()
        .map(|(index, verdict)| {
            (
                index + 1,
                verdict.verdict,
                verdict.basis,
                verdict.evidence.len(),
                verdict.criterion.as_str(),
            )
        })
        .collect::<Vec<_>>();
    projection_from_rows(
        record.mode,
        record.work_revision,
        record.run_id,
        record.evaluated_cut.position,
        &rows,
        record.source_basis.as_ref(),
        record.attempt_key.clone(),
        record.supersedes.clone(),
        full_detail,
    )
}

#[allow(
    clippy::too_many_arguments,
    reason = "one projection is assembled from the same facts before and after the record exists"
)]
fn projection_from_rows(
    mode: AcceptanceEvaluationMode,
    work_revision: i64,
    run_id: WorkRunId,
    evaluated_cut: i64,
    rows: &[(usize, AcceptanceVerdict, AcceptanceBasis, usize, &str)],
    source_basis: Option<&crate::domain::AcceptanceSourceBasis>,
    attempt_key: String,
    supersedes: Option<ObjectId>,
    full_detail: String,
) -> WorkEvaluationProjection {
    let blocking = [
        AcceptanceVerdict::Fail,
        AcceptanceVerdict::InsufficientEvidence,
        AcceptanceVerdict::NeedsHuman,
    ]
    .into_iter()
    .find_map(|kind| {
        rows.iter()
            .find(|(_, verdict, _, _, _)| *verdict == kind)
            .map(
                |(position, verdict, _, _, criterion)| WorkEvaluationBlocking {
                    position: *position,
                    verdict: *verdict,
                    criterion: compact_text(criterion),
                },
            )
    });
    WorkEvaluationProjection {
        mode,
        work_revision,
        run_id,
        evaluated_cut,
        verdicts_total: rows.len(),
        verdicts_omitted: 0,
        verdicts: rows
            .iter()
            .map(
                |(position, verdict, basis, citations, _)| WorkEvaluationVerdictRow {
                    position: *position,
                    verdict: *verdict,
                    basis: *basis,
                    citations: *citations,
                },
            )
            .collect(),
        passed: rows
            .iter()
            .filter(|(_, verdict, _, _, _)| *verdict == AcceptanceVerdict::Pass)
            .count(),
        blocking,
        source_fingerprint: source_basis
            .and_then(|basis| basis.legacy_fingerprint().map(str::to_owned)),
        source_id_summary: source_basis
            .and_then(|basis| basis.source_id().map(crate::source::SourceId::summary)),
        attempt_key,
        supersedes,
        full_detail,
    }
}

/// `PROVIDER/MODEL[@VERSION]` as structured, asserted metadata. The segment
/// bounds are the domain's; the core checks them again at its write boundary.
/// An evaluation request's words, parsed before its target is resolved.
struct ParsedEvaluation {
    mode: AcceptanceEvaluationMode,
    verdicts: Vec<CriterionVerdictInput>,
    evaluator_model: Option<EvaluatorModel>,
    supersedes: Option<ObjectId>,
    /// The canonical size of the verdict list as the record would hold it,
    /// with every part the item or the store supplies at its smallest.
    verdict_bytes: usize,
}

/// The checks an evaluation request passes without its item: its words, its
/// model and superseded record syntax, and each rationale's size. Refused
/// before the target is resolved, so no refusal about the target can stand
/// in front of them; every request storage could admit passes.
///
/// # Errors
///
/// Returns [`StoreError::InvalidWork`] naming the malformed field.
pub(crate) fn validate_evaluation_words(input: &WorkEvaluateInput) -> Result<(), StoreError> {
    parse_evaluation_words(input).map(|_| ())
}

fn parse_evaluation_words(input: &WorkEvaluateInput) -> Result<ParsedEvaluation, StoreError> {
    crate::domain::AcceptanceSourceBasis::validate_declaration(input.source_id.as_ref())?;
    let mode = AcceptanceEvaluationMode::parse(&input.mode).ok_or_else(|| {
        StoreError::InvalidWork(format!(
            "unknown evaluation mode {:?}; use same_session, sub_agent, or independent_session",
            input.mode
        ))
    })?;
    let verdicts = input
        .verdicts
        .iter()
        .map(|verdict| {
            Ok(CriterionVerdictInput {
                criterion: verdict.criterion,
                verdict: AcceptanceVerdict::parse(&verdict.verdict).ok_or_else(|| {
                    StoreError::InvalidWork(format!(
                        "unknown verdict {:?} for criterion {}; use pass, fail, insufficient_evidence, or needs_human",
                        verdict.verdict, verdict.criterion
                    ))
                })?,
                basis: AcceptanceBasis::parse(&verdict.basis).ok_or_else(|| {
                    StoreError::InvalidWork(format!(
                        "unknown basis {:?} for criterion {}; use observed, asserted, judgment, or human_required",
                        verdict.basis, verdict.criterion
                    ))
                })?,
                rationale: verdict.rationale.clone(),
                evidence: Vec::new(),
            })
        })
        .collect::<Result<Vec<_>, StoreError>>()?;
    let evaluator_model = input
        .model
        .as_deref()
        .map(parse_evaluator_model)
        .transpose()?;
    let supersedes = input
        .supersedes
        .as_deref()
        .map(|value| {
            value.trim().parse::<ObjectId>().map_err(|_| {
                StoreError::InvalidWork(format!(
                    "supersedes {value:?} is not a record id; name the carried failing evaluation by the id show prints"
                ))
            })
        })
        .transpose()?;
    // A blank rationale is left to the verdict checks after the item is
    // resolved, which refuse it naming its criterion and the item; only the
    // size bound applies here.
    let smallest_verdicts = verdicts
        .iter()
        .map(|verdict| {
            let rationale = if verdict.rationale.trim().is_empty() {
                String::new()
            } else {
                crate::storage::normalize_note_text(
                    &verdict.rationale,
                    crate::storage::refusal_labels::RATIONALE,
                )?
            };
            // As the record holds it, with the criterion's text, which the
            // item supplies, and the resolved citations at their smallest.
            Ok(CriterionVerdict {
                criterion: String::new(),
                verdict: verdict.verdict,
                basis: verdict.basis,
                rationale,
                evidence: Vec::new(),
            })
        })
        .collect::<Result<Vec<_>, StoreError>>()?;
    let verdict_bytes = crate::canonical::CanonicalObject::freeze(&smallest_verdicts)?
        .bytes()
        .len();
    Ok(ParsedEvaluation {
        mode,
        verdicts,
        evaluator_model,
        supersedes,
        verdict_bytes,
    })
}

fn parse_evaluator_model(value: &str) -> Result<EvaluatorModel, StoreError> {
    let invalid = || {
        StoreError::InvalidWork(format!(
            "evaluator model {value:?} must be PROVIDER/MODEL or PROVIDER/MODEL@VERSION with non-empty segments of at most {MAX_EVALUATOR_MODEL_SEGMENT_BYTES} bytes"
        ))
    };
    let (provider, rest) = value.split_once('/').ok_or_else(invalid)?;
    let (model, version) = match rest.split_once('@') {
        Some((model, version)) => (model, Some(version)),
        None => (rest, None),
    };
    let parsed = EvaluatorModel {
        provider: provider.trim().to_owned(),
        model: model.trim().to_owned(),
        version: version.map(|text| text.trim().to_owned()),
    };
    parsed.validate().map_err(|_| invalid())?;
    Ok(parsed)
}

#[cfg(test)]
mod tests;
