use super::service::ImplicitTargetRule;
use super::{
    AcceptanceResult, ActorContext, AssuranceLevel, BeginWorkProtocolAttempt,
    COMPLETED_WORK_LATE_FINDING_REFUSAL, CanonicalObject, CheckpointWorkRequest,
    CompleteWorkRequest, CompleteWorkStorageResult, CompletionDrainAttestation,
    CompletionEvidencePlan, CompletionRemedyModes, CompletionSeal, DateTime,
    DevelopmentNoopRedactor, FeedId, FeedPosition, LocalWorkService, ObjectId,
    PreparedCompletionEvidence, RecordWorkEvidenceRequest, Serialize, SqliteStore, StoreError, Utc,
    WorkAcceptanceEvidence, WorkAcceptanceInput, WorkClaim, WorkCompleteInput, WorkCompleteRefusal,
    WorkCompleteResult, WorkCompletedReceipt, WorkCompletionAttemptKey, WorkCompletionCaptureKey,
    WorkCompletionRecovery, WorkCompletionRecoveryCause, WorkEvidence, WorkId, WorkItem,
    WorkLifecycle, WorkObligationPage, WorkProtocolBasis, WorkProtocolIntent, acceptance,
    advisory_error_class, completion_basis_refresh_is_safe, ensure_protocol_basis,
    normalize_completion_acceptance_shape, parse_record_ids, retry_stable_basis_matches,
    sealed_work_obligation_page, source_recovery_remedy, work_completion_recovery_page,
};

mod links;

const COMPLETION_NOTE_WITH_ACCEPTANCE: &str =
    "completion note may be supplied only when acceptance is omitted";

/// The explicit acceptance's relations with the request itself, refused with
/// storage's text before focus moves or an attempt is written, and ahead of
/// storage's count and coverage recovery: two results naming one criterion
/// and, when the request names its evidence, a citation outside that set.
/// Each depends on the request alone, never on the item's current criteria,
/// so an exact resend of a completion already admitted passes them whatever
/// the item became since and reaches its replay. Reading an unnamed result
/// against the item's criteria, whether the results cover them, and citations
/// against the implicit all-run basis stay with storage.
fn refuse_misaddressed_acceptance(
    item: &WorkItem,
    acceptance: &[WorkAcceptanceInput],
    evidence: &[String],
) -> Result<(), StoreError> {
    let mut named = std::collections::HashSet::new();
    for result in acceptance {
        if let Some(criterion) = result.criterion.as_deref()
            && !named.insert(criterion.trim())
        {
            return Err(StoreError::WorkCompletionRefused {
                work: item.work_id,
                reason: crate::storage::refusal_labels::DUPLICATE_ACCEPTANCE_CRITERION.into(),
            });
        }
    }
    if evidence.is_empty() {
        return Ok(());
    }
    let requested = parse_record_ids(evidence)?
        .into_iter()
        .collect::<std::collections::HashSet<_>>();
    for result in acceptance {
        if let Some(evidence_id) = parse_record_ids(&result.evidence)?
            .into_iter()
            .find(|evidence_id| !requested.contains(evidence_id))
        {
            // The refusal names the criterion as storage would; an unnamed
            // result is the item's sole criterion, or names none.
            let criterion = match result.criterion.as_deref() {
                Some(criterion) => format!("acceptance criterion {:?}", criterion.trim()),
                None if item.acceptance.len() == 1 => {
                    format!("acceptance criterion {:?}", item.acceptance[0])
                }
                None => "an unnamed acceptance result".to_owned(),
            };
            return Err(StoreError::WorkCompletionRefused {
                work: item.work_id,
                reason: format!(
                    "{criterion} cites evidence {evidence_id} outside the requested completion basis"
                ),
            });
        }
    }
    Ok(())
}

/// The completion request's own shape and the relations among its fields,
/// which need neither the store nor the item: refused before the target is
/// resolved, focus moves or an attempt is written. Every request storage
/// could admit passes, so an exact replay still reaches its replay.
pub(crate) fn validate_completion_request(input: &WorkCompleteInput) -> Result<(), StoreError> {
    crate::domain::AcceptanceSourceBasis::validate_declaration(input.source_id.as_ref())?;
    links::validate_shape(input)?;
    // A note beside an empty result list is admitted under an evaluated
    // policy, which reads no explicit results; beside results it never is.
    if input
        .acceptance
        .as_ref()
        .is_some_and(|acceptance| !acceptance.is_empty())
        && input.note.is_some()
    {
        return Err(StoreError::InvalidWork(
            COMPLETION_NOTE_WITH_ACCEPTANCE.into(),
        ));
    }
    // A supplied criterion that is blank can name no criterion of any
    // item, so it is refused here, with the text storage uses once it
    // reaches it. Storage reaches it only after its typed recovery for a
    // result count that differs from the item's, which needs the item;
    // that recovery stays there.
    for result in input.acceptance.iter().flatten() {
        if let Some(criterion) = result.criterion.as_deref() {
            crate::storage::normalize_text(
                criterion,
                crate::storage::refusal_labels::ACCEPTANCE_CRITERION,
            )?;
        }
    }
    // A result without a criterion stands for an item's sole criterion,
    // so beside another result it can name none any item admits.
    if let Some(acceptance) = &input.acceptance
        && acceptance.len() > 1
        && acceptance.iter().any(|result| result.criterion.is_none())
    {
        return Err(StoreError::InvalidWork(
            "each acceptance result needs its criterion when more than one is given".into(),
        ));
    }
    // A malformed landing is refused before anything is recorded.
    if let Some(landing) = &input.landing {
        landing.validate().map_err(StoreError::InvalidWork)?;
    }
    if let Some(capture) = &input.capture {
        crate::storage::normalize_note_text(
            &capture.summary,
            crate::storage::refusal_labels::EVIDENCE_SUMMARY,
        )?;
    }
    parse_record_ids(&input.evidence)?;
    if let Some(acceptance) = &input.acceptance {
        for result in acceptance {
            parse_record_ids(&result.evidence)?;
        }
    }
    Ok(())
}

/// A sealed completion's landing is frozen with it: naming a landing its seal
/// does not already record is a late finding, refused like any other change
/// to completed work, so a later push is recorded in a note.
fn landing_frozen(input: &WorkCompleteInput, seal: &CompletionSeal) -> Result<(), StoreError> {
    match &input.landing {
        Some(landing) if seal.landing.as_ref() != Some(landing) => Err(StoreError::InvalidWork(
            COMPLETED_WORK_LATE_FINDING_REFUSAL.into(),
        )),
        _ => Ok(()),
    }
}

/// Decodes a stored completion result by its discriminant, so that a result
/// this build cannot read is refused with the reason of the one shape it
/// claims, not the untagged union's "matches no variant". A present `seal`
/// selects the receipt, even when null or malformed; otherwise a `code`
/// selects the refusal. The reason names an unknown or missing member and
/// otherwise only the kind of problem, never a stored value.
fn replayed_completion_result(result: serde_json::Value) -> Result<WorkCompleteResult, StoreError> {
    let refused = |reason: &str| {
        StoreError::Json(<serde_json::Error as serde::de::Error>::custom(format!(
            "stored work_complete result: {reason}"
        )))
    };
    let decoded = if result.get("seal").is_some() {
        serde_json::from_value(result).map(WorkCompleteResult::Completed)
    } else if result.get("code").is_some() {
        serde_json::from_value(result).map(WorkCompleteResult::Refused)
    } else {
        return Err(refused("neither a `seal` nor a refusal `code`"));
    };
    decoded.map_err(|error| refused(&crate::storage::undecodable_json_reason(&error)))
}

/// The seal an interrupted completion attempt already committed: the run its
/// stored basis binds, through its claim or else the work's active run, when
/// that run is sealed. Every binding is checked against the stored focus.
fn pending_completion_seal(
    store: &SqliteStore,
    stored_basis: &WorkProtocolBasis,
    stored_work: &WorkItem,
) -> Result<Option<CompletionSeal>, StoreError> {
    let stored_run_id = if let Some(claim) = stored_basis.claim.as_ref() {
        if claim.work_id != stored_work.work_id {
            return Err(StoreError::InvalidWorkProjection(
                "pending completion claim crosses its focused work binding".into(),
            ));
        }
        Some(claim.run_id)
    } else {
        stored_work.active_run_id
    };
    let Some(run_id) = stored_run_id else {
        return Ok(None);
    };
    let run = store.get_work_run(run_id)?;
    if run.work_id != stored_work.work_id {
        return Err(StoreError::InvalidWorkProjection(
            "pending completion run crosses its focused work binding".into(),
        ));
    }
    let Some(seal_id) = run.completion_seal else {
        return Ok(None);
    };
    let seal: CompletionSeal = store.get(&seal_id)?.ok_or_else(|| {
        StoreError::InvalidWorkProjection(
            "completed pending run has no canonical completion seal".into(),
        )
    })?;
    if seal.work_id != stored_work.work_id || seal.run_id != run_id {
        return Err(StoreError::InvalidWorkProjection(
            "pending completion seal crosses its original work or run binding".into(),
        ));
    }
    Ok(Some(seal))
}

impl LocalWorkService {
    /// Whether a completion that named no item repeats one this session
    /// already admitted on its focus `work`, which the implicit-target rule
    /// for new acts leaves to the replay: its attempt under `raw_key` for
    /// this exact intent finished with a receipt for `work`, or is pending
    /// with `work` as its bound focus and the run its stored basis binds
    /// already sealed. Another intent under the key, an attempt that sealed
    /// nothing, and a receipt for other work are not admitted. Reads only;
    /// the replay still checks the receipt, seal, landing and links.
    fn admitted_completion_replay<T: Serialize>(
        &self,
        store: &SqliteStore,
        raw_key: &str,
        intent: &WorkProtocolIntent<'_, T>,
        work: WorkId,
    ) -> Result<bool, StoreError> {
        let Some(attempt) = store.stored_work_protocol_attempt(
            &self.project_id,
            &self.session_id,
            "work_complete",
            raw_key,
            CanonicalObject::freeze(intent)?.key(),
        )?
        else {
            return Ok(false);
        };
        if let Some(result) = attempt.result {
            return Ok(matches!(
                replayed_completion_result(result)?,
                WorkCompleteResult::Completed(receipt) if receipt.work_id == work
            ));
        }
        let Some(stored_basis) = attempt
            .basis
            .map(serde_json::from_value::<WorkProtocolBasis>)
            .transpose()?
        else {
            return Ok(false);
        };
        let Some(stored_work) = stored_basis.focused_work.as_ref() else {
            return Ok(false);
        };
        Ok(stored_work.work_id == work
            && pending_completion_seal(store, &stored_basis, stored_work)?.is_some())
    }

    /// Completes ambient focused work under inferred run/claim/fence state.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when evidence/acceptance is incomplete, authority
    /// is absent, or any current lifecycle fence changed.
    pub fn work_complete(
        &self,
        input: WorkCompleteInput,
        now: DateTime<Utc>,
    ) -> Result<WorkCompleteResult, StoreError> {
        self.work_complete_on(None, input, now)
    }

    /// Like [`Self::work_complete`], but first binds `work_ref` as the ambient
    /// focus and the completion target inside the same call.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] under the same conditions as
    /// [`Self::work_complete`], or when `work_ref` does not resolve inside the
    /// project.
    #[allow(
        clippy::too_many_lines,
        reason = "capture, evidence closure, acceptance, checkpoint, and seal stay in one auditable completion path"
    )]
    pub fn work_complete_on(
        &self,
        work_ref: Option<&str>,
        input: WorkCompleteInput,
        now: DateTime<Utc>,
    ) -> Result<WorkCompleteResult, StoreError> {
        validate_completion_request(&input)?;
        // The session registers at prepare_target, after the checks below.
        let mut store = self.lock_store_at(now)?;
        if let Some(acceptance) = &input.acceptance
            && let Some(item) = self.preview_target(&store, work_ref, now)?
        {
            refuse_misaddressed_acceptance(&item, acceptance, &input.evidence)?;
        }
        let target = self.prepare_target(&mut store, work_ref, now)?;
        // The work and retained claim jointly identify the run, including
        // after sealing. Do not combine two cuts across a concurrent reopen.
        // A completion that named no item also reads this session's live
        // claims in the same snapshot, for the implicit-target rule below.
        let (basis, held) = store.work_read_snapshot(|store| {
            let basis = self.protocol_basis(store, true, false, target, now)?;
            let held = match (target, basis.focused_work.as_ref()) {
                (None, Some(_)) => Some(store.work_held_refs_in_project(
                    &self.project_id,
                    &self.session_id,
                    now,
                )?),
                _ => None,
            };
            Ok((basis, held))
        })?;
        let intent = self.protocol_intent(&input);
        let raw_key = if !input.links.is_empty() && input.idempotency_key.trim().is_empty() {
            // A positional link already carries an explicit read basis. Its
            // exact intent must retain its identity across the sealed revision;
            // a different intent still cannot amend an existing seal.
            let identity = CanonicalObject::freeze(&serde_json::json!({
                "project": self.project_id, "session": self.session_id,
                "operation": "work_complete", "work": basis.focused_work.as_ref().map(|work| work.work_id),
                "intent": intent,
            }))?;
            format!("linked-completion:{}", identity.key())
        } else {
            self.effective_idempotency_key(
                &input.idempotency_key,
                "work_complete",
                &basis,
                &intent,
                now,
            )?
        };
        // A completion that named no item follows the agent words' rule for
        // a bare `done`, checked before the attempt is written: refused while
        // the session holds a claim on other work, unless it repeats a
        // completion this session already admitted on the focus, which the
        // replay below answers.
        if let (Some(held), Some(work)) = (held, basis.focused_work.as_ref())
            && let Some(refusal) = self.implicit_target_refusal(
                "work_complete",
                ImplicitTargetRule::SoleClaim,
                work,
                basis.claim.as_ref(),
                held,
                now,
            )
            && !self.admitted_completion_replay(&store, &raw_key, &intent, work.work_id)?
        {
            return Err(refusal);
        }
        let attempt = store.begin_work_protocol_attempt(&BeginWorkProtocolAttempt {
            project_id: &self.project_id,
            session_id: &self.session_id,
            operation: "work_complete",
            idempotency_key: &raw_key,
            intent: &intent,
            basis: &basis,
            now,
        })?;
        if let Some(result) = attempt.result {
            let mut result = replayed_completion_result(result)?;
            match &mut result {
                WorkCompleteResult::Completed(receipt) => {
                    ensure_completion_replay_target(&basis, receipt.work_id, &raw_key)?;
                    // The canonical replay receipt already proves completion.
                    // An advisory reload failure must not turn it into refusal;
                    // the agent renderer explicitly discloses unavailable facts.
                    match acceptance::for_seal(
                        &store,
                        &receipt.seal,
                        receipt.work_id,
                        receipt.run_id,
                    ) {
                        Ok(facts) => receipt.acceptance_evidence = Some(facts),
                        Err(error) => {
                            receipt.acceptance_evidence_error_class =
                                Some(advisory_error_class(&error));
                        }
                    }
                    // Provenance is reloaded from the frozen seal the same
                    // way, so a replay discloses what the first receipt did.
                    receipt.acceptance_provenance = acceptance::provenance_for_seal(
                        &store,
                        &receipt.seal,
                        receipt.work_id,
                        receipt.run_id,
                    )
                    .ok();
                    // A landing that cannot be read back is disclosed as
                    // unavailable, never silently dropped from the receipt.
                    match acceptance::bound_seal(
                        &store,
                        &receipt.seal,
                        receipt.work_id,
                        receipt.run_id,
                    ) {
                        Ok(seal) => receipt.landing = seal.landing,
                        Err(error) => {
                            receipt.landing_unavailable = Some(advisory_error_class(&error));
                        }
                    }
                    // A receipt stored before pages carried their run's
                    // history reads as history now that its run is sealed.
                    // Like the reloads above, this is advisory: a page whose
                    // history cannot be read is returned as recorded, never
                    // turned into a refusal of a proven completion.
                    let _advisory = super::projection::replayed_obligation_page(
                        &store,
                        Some(receipt.run_id),
                        &mut receipt.obligation_page,
                    );
                    return self.focus_completion_result(&mut store, target, result, now);
                }
                WorkCompleteResult::Refused(_) => {
                    return Err(StoreError::InvalidWorkProjection(
                        "stored work_complete attempt contains a refusal result".into(),
                    ));
                }
            }
        }
        let stored_basis = attempt
            .basis
            .clone()
            .map(serde_json::from_value::<WorkProtocolBasis>)
            .transpose()?;
        if let Some(stored_basis) = stored_basis.as_ref() {
            let stored_work = stored_basis.focused_work.as_ref().ok_or_else(|| {
                StoreError::InvalidWorkProjection(
                    "pending completion attempt has no bound focused work".into(),
                )
            })?;
            if stored_work.lifecycle == WorkLifecycle::Completed {
                links::frozen(&input)?;
            }
            ensure_completion_replay_target(&basis, stored_work.work_id, &raw_key)?;
            if let Some(seal) = pending_completion_seal(&store, stored_basis, stored_work)? {
                let retained_claim = stored_basis
                    .claim
                    .as_ref()
                    .filter(|claim| claim.holder == self.session_id);
                if let Some(error) =
                    store.sealed_claim_transfer_refusal(&seal, &self.session_id, retained_claim)?
                {
                    return Err(error);
                }
                landing_frozen(&input, &seal)?;
                if !input.links.is_empty() {
                    // Mirror prepare_completion_evidence: capture keys its
                    // pre-checkpoint cut; no capture keys the head it read,
                    // which completion requires to be where the checkpoint
                    // ends. The seal's cut can lie past it: completion
                    // appends its untested-change waivers first.
                    let checkpoint = seal
                        .checkpoint
                        .as_ref()
                        .map(|checkpoint_id| {
                            store
                                .get::<crate::domain::WorkCheckpoint>(checkpoint_id)?
                                .ok_or_else(|| {
                                    StoreError::InvalidWorkProjection(
                                        "completed pending run has no canonical checkpoint".into(),
                                    )
                                })
                        })
                        .transpose()?;
                    let attempt_cut = match (input.capture.is_some(), checkpoint) {
                        (true, Some(checkpoint)) => checkpoint.acknowledged_run_position,
                        (true, None) => {
                            return Err(StoreError::InvalidWorkProjection(
                                "captured completion has no checkpoint binding".into(),
                            ));
                        }
                        (false, Some(checkpoint)) => {
                            crate::storage::checkpoint_run_feed_end(&checkpoint)?
                        }
                        (false, None) => seal.completion_cut.clone(),
                    };
                    let attempt_key = completion_attempt_key(&raw_key, &attempt_cut)?;
                    let core_key =
                        self.core_operation_key("work_complete", &attempt_key, "complete_work")?;
                    let committed = store
                        .work_operation_result_value("complete_work", &core_key)?
                        .map(serde_json::from_value::<CompletionSeal>)
                        .transpose()?;
                    if committed.as_ref() != Some(&seal) {
                        links::frozen(&input)?;
                    }
                }
                links::validate_recovered_seal(
                    stored_basis,
                    &input,
                    &seal,
                    &self.actor("work_complete", "complete ambient local work"),
                )?;
                let result = completion_result(&store, &seal)?;
                store.finish_work_protocol_attempt(
                    &self.project_id,
                    &self.session_id,
                    "work_complete",
                    &raw_key,
                    &result,
                )?;
                return self.focus_completion_result(&mut store, target, result, now);
            }
        }
        let mut basis_matches =
            retry_stable_basis_matches(attempt.basis_matches, attempt.basis.as_ref(), &basis)?;
        if !basis_matches
            && let Some(stored) = stored_basis.as_ref()
            && completion_basis_refresh_is_safe(&store, stored, &basis, &self.session_id, &input)?
        {
            let expected_basis = attempt.basis.as_ref().ok_or_else(|| {
                StoreError::InvalidWorkProjection(
                    "pending completion basis refresh has no durable source basis".into(),
                )
            })?;
            store.refresh_pending_work_protocol_attempt_basis(
                &self.project_id,
                &self.session_id,
                "work_complete",
                &raw_key,
                expected_basis,
                &basis,
            )?;
            basis_matches = true;
        }
        // A fresh attempt against work that was already sealed has no claim in
        // its basis. Only use the latest run while that exact completed basis
        // still matches; interrupted core completion above is bound to its
        // original claimed run instead.
        if basis_matches
            && let Some(work) = basis.focused_work.as_ref()
            && work.lifecycle == WorkLifecycle::Completed
            && let Some(run) = store.latest_work_run(work.work_id)?
            && let Some(seal_id) = run.completion_seal
        {
            let seal: CompletionSeal = store.get(&seal_id)?.ok_or_else(|| {
                StoreError::InvalidWorkProjection(
                    "completed work has no canonical completion seal".into(),
                )
            })?;
            if let Some(error) =
                store.sealed_claim_transfer_refusal(&seal, &self.session_id, None)?
            {
                return Err(error);
            }
            links::frozen(&input)?;
            landing_frozen(&input, &seal)?;
            let result = completion_result(&store, &seal)?;
            store.finish_work_protocol_attempt(
                &self.project_id,
                &self.session_id,
                "work_complete",
                &raw_key,
                &result,
            )?;
            return self.focus_completion_result(&mut store, target, result, now);
        }
        if !basis_matches {
            self.refuse_pending_holder_transfer(&store, attempt.basis.as_ref())?;
        }
        if !basis_matches && !input.links.is_empty() {
            return Err(StoreError::WorkCriterionLinkInvalid {
                criterion: None,
                reason: "the pending completion basis changed; read show and reconcile the links before a new intent",
            });
        }
        if !basis_matches
            && input.links.is_empty()
            && input.idempotency_key.trim().is_empty()
            && let Some(work) = basis.focused_work.as_ref()
        {
            // A refused refresh grants no authority and changes no pending row.
            // Preserve the claim guidance a fresh keyless attempt would return,
            // rather than asking its caller to supply a different derived key.
            self.require_protocol_claim(&store, &basis, work, now)?;
        }
        ensure_protocol_basis(basis_matches, "work_complete", &raw_key, false)?;
        let work = basis.focused_work.clone().ok_or_else(|| {
            StoreError::InvalidWorkProjection("completion attempt has no bound focused work".into())
        })?;
        let actor = self.actor("work_complete", "complete ambient local work");
        let claim = self.require_protocol_claim(&store, &basis, &work, now)?;
        let remedy_modes = CompletionRemedyModes {
            mark: work.evaluation_mode,
            admitted: store.acceptance_evaluation_policy()?.allowed_modes,
        };
        let mut evidence_basis = Self::completion_evidence_basis(&store, &claim, &input.evidence)?;
        // A checkpoint may retain every run record. Only caller-selected
        // imported acceptance may take the place of the native evaluation.
        let explicit_evidence = if input.evidence.is_empty() {
            Vec::new()
        } else {
            evidence_basis.clone()
        };
        let validated_acceptance =
            links::validated_acceptance(&store, &work, &claim, &input, &actor, &evidence_basis);
        let acceptance = match validated_acceptance {
            Ok(acceptance) => acceptance,
            Err(StoreError::WorkCompletionRecoveryRequired { cause, context, .. }) => {
                let snapshot =
                    store.work_completion_recovery(&work, &claim, now, &cause, *context)?;
                let obligation_page = work_completion_recovery_page(&store, &snapshot)?;
                let result = completion_recovery_result(
                    work.work_id,
                    snapshot.recovery,
                    obligation_page,
                    snapshot.required_child_successor,
                    &remedy_modes,
                );
                return self.focus_completion_result(&mut store, target, result, now);
            }
            Err(error) => return Err(error),
        };
        // Under an evaluated policy the readiness decision is taken before
        // any capture is recorded: the shared assessment answers with the
        // same typed recovery the storage completion would, and the storage
        // completion still repeats it inside its transaction. A ready
        // evaluation's citations join the completion evidence set, so the
        // capture checkpoint acknowledges them and the seal names them.
        match store.acceptance_evaluation_readiness(
            work.work_id,
            claim.run_id,
            input.source_id.as_ref(),
        )? {
            crate::storage::AcceptanceEvaluationReadiness::Blocked(cause, context) => {
                let snapshot =
                    store.work_completion_recovery(&work, &claim, now, &cause, context)?;
                let obligation_page = work_completion_recovery_page(&store, &snapshot)?;
                return Ok(completion_recovery_result(
                    work.work_id,
                    snapshot.recovery,
                    obligation_page,
                    snapshot.required_child_successor,
                    &remedy_modes,
                ));
            }
            crate::storage::AcceptanceEvaluationReadiness::Ready(evaluation) => {
                evidence_basis.extend(
                    evaluation
                        .verdicts
                        .iter()
                        .flat_map(|verdict| verdict.evidence.iter().cloned()),
                );
            }
            crate::storage::AcceptanceEvaluationReadiness::SelfAsserted => {}
        }
        let capture = input.capture;
        let prepared = self.prepare_completion_evidence(
            &mut store,
            CompletionEvidencePlan {
                work: &work,
                claim: &claim,
                capture: capture.as_ref(),
                evidence: evidence_basis,
                base_key: &raw_key,
                now,
            },
        )?;
        let scoped_key =
            self.core_operation_key("work_complete", &prepared.attempt_key, "complete_work")?;
        let evidence = prepared.evidence;
        let completion = store.complete_work_for_protocol(
            &CompleteWorkRequest {
                work_id: work.work_id,
                run_id: claim.run_id,
                holder: self.session_id.clone(),
                expected_work_revision: work.revision,
                claim_id: claim.claim_id,
                claim_fence: claim.fence,
                evidence,
                acceptance,
                drain: CompletionDrainAttestation {
                    reconciled_action_outcomes: Vec::new(),
                    released_resource_leases: Vec::new(),
                },
                source_fingerprint: None,
                source_id: input.source_id.clone(),
                landing: input.landing.clone(),
                actor,
                idempotency_key: scoped_key,
                completed_at: now,
            },
            &DevelopmentNoopRedactor,
            &explicit_evidence,
        );
        let result = match completion? {
            CompleteWorkStorageResult::Completed(seal) => completion_result(&store, &seal)?,
            CompleteWorkStorageResult::Recovery(snapshot) => {
                let obligation_page = work_completion_recovery_page(&store, &snapshot)?;
                let result = completion_recovery_result(
                    work.work_id,
                    snapshot.recovery,
                    obligation_page,
                    snapshot.required_child_successor,
                    &remedy_modes,
                );
                return self.focus_completion_result(&mut store, target, result, now);
            }
        };
        store.finish_work_protocol_attempt(
            &self.project_id,
            &self.session_id,
            "work_complete",
            &raw_key,
            &result,
        )?;
        self.focus_completion_result(&mut store, target, result, now)
    }

    fn focus_completion_result(
        &self,
        store: &mut SqliteStore,
        target: Option<WorkId>,
        result: WorkCompleteResult,
        now: DateTime<Utc>,
    ) -> Result<WorkCompleteResult, StoreError> {
        // Recovery is a typed refusal inside Ok, not a successful completion.
        if matches!(result, WorkCompleteResult::Completed(_)) {
            self.focus_result(store, target, Ok(result), now)
        } else {
            Ok(result)
        }
    }

    pub(super) fn prepare_completion_evidence(
        &self,
        store: &mut SqliteStore,
        plan: CompletionEvidencePlan<'_>,
    ) -> Result<PreparedCompletionEvidence, StoreError> {
        let CompletionEvidencePlan {
            work,
            claim,
            capture,
            mut evidence,
            base_key,
            now,
        } = plan;
        if let Some(capture) = capture {
            let capture_key = completion_capture_key(base_key, work, claim)?;
            let evidence_key =
                self.core_operation_key("work_complete", &capture_key, "record_work_evidence")?;
            let recorded_at = store
                .work_operation_result_object::<WorkEvidence>(
                    "record_work_evidence",
                    &evidence_key,
                    "work_evidence",
                )?
                .map_or(now, |committed| committed.created_at);
            let captured = store.record_work_evidence(
                &RecordWorkEvidenceRequest {
                    work_id: work.work_id,
                    run_id: claim.run_id,
                    expected_work_revision: work.revision,
                    holder: self.session_id.clone(),
                    claim_id: claim.claim_id,
                    claim_fence: claim.fence,
                    summary: capture.summary.clone(),
                    refs: capture.refs.clone(),
                    actor: self.actor(
                        "work_complete",
                        super::change_context::COMPLETION_CAPTURE_REASON,
                    ),
                    idempotency_key: evidence_key,
                    recorded_at,
                },
                &DevelopmentNoopRedactor,
            )?;
            evidence.push(captured);
        }
        evidence.sort();
        evidence.dedup();
        let run_feed_cut = if let Some(capture) = capture {
            let (_, cut) = store.checkpoint_work_for_completion(
                &CheckpointWorkRequest {
                    work_id: work.work_id,
                    run_id: claim.run_id,
                    expected_work_revision: work.revision,
                    holder: self.session_id.clone(),
                    claim_id: claim.claim_id,
                    claim_fence: claim.fence,
                    summary: capture.summary.clone(),
                    evidence: Some(evidence.clone()),
                    actor: self.actor(
                        "work_complete",
                        super::change_context::COMPLETION_CHECKPOINT_REASON,
                    ),
                    idempotency_key: base_key.to_owned(),
                    checkpointed_at: now,
                },
                |cut| {
                    let attempt_key = completion_attempt_key(base_key, cut)?;
                    self.core_operation_key("work_complete", &attempt_key, "checkpoint_work")
                },
                &DevelopmentNoopRedactor,
            )?;
            cut
        } else {
            FeedPosition {
                feed: FeedId::RunExecution(claim.run_id),
                position: store.work_feed_head(&FeedId::RunExecution(claim.run_id))?,
            }
        };
        let attempt_key = completion_attempt_key(base_key, &run_feed_cut)?;
        Ok(PreparedCompletionEvidence {
            evidence,
            attempt_key,
        })
    }

    pub(super) fn completion_evidence_basis(
        store: &SqliteStore,
        claim: &WorkClaim,
        supplied: &[String],
    ) -> Result<Vec<ObjectId>, StoreError> {
        let available = store.work_run_evidence(claim.run_id)?;
        let mut requested = parse_record_ids(supplied)?;
        if requested.is_empty() {
            return Ok(available);
        }
        let available = available.iter().collect::<std::collections::HashSet<_>>();
        if let Some(evidence_id) = requested
            .iter()
            .find(|evidence_id| !available.contains(evidence_id))
        {
            return Err(StoreError::InvalidWork(format!(
                "evidence object {evidence_id} does not belong to the focused run"
            )));
        }
        requested.sort();
        requested.dedup();
        Ok(requested)
    }

    pub(super) fn prevalidate_completion_acceptance(
        work: &WorkItem,
        supplied: Option<&[WorkAcceptanceInput]>,
        note: Option<&str>,
        evidence_basis: &[ObjectId],
        assurance: AssuranceLevel,
        actor_id: &str,
    ) -> Result<Vec<AcceptanceResult>, StoreError> {
        let translated = if let Some(supplied) = supplied {
            if note.is_some() {
                return Err(StoreError::InvalidWork(
                    COMPLETION_NOTE_WITH_ACCEPTANCE.into(),
                ));
            }
            supplied
                .iter()
                .map(|result| {
                    let criterion = match result.criterion.as_deref() {
                        Some(value) => value.trim().to_owned(),
                        None if work.acceptance.len() == 1 => work.acceptance[0].clone(),
                        None => {
                            return Err(StoreError::InvalidWork(
                                "criterion is required when work has multiple acceptance criteria"
                                    .into(),
                            ));
                        }
                    };
                    Ok(AcceptanceResult {
                        criterion,
                        satisfied: result.satisfied,
                        evidence: parse_record_ids(&result.evidence)?,
                        assurance,
                        note: result.note.clone(),
                    })
                })
                .collect::<Result<Vec<_>, StoreError>>()?
        } else {
            let note = note
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map_or_else(
                    || format!("accepted by {actor_id} via work done"),
                    str::to_owned,
                );
            work.acceptance
                .iter()
                .map(|criterion| AcceptanceResult {
                    criterion: criterion.clone(),
                    satisfied: true,
                    evidence: Vec::new(),
                    assurance,
                    note: note.clone(),
                })
                .collect()
        };
        let normalized = normalize_completion_acceptance_shape(work, &translated, assurance)?;
        let evidence_basis = evidence_basis
            .iter()
            .collect::<std::collections::HashSet<_>>();
        for result in &normalized {
            if let Some(evidence_id) = result
                .evidence
                .iter()
                .find(|evidence_id| !evidence_basis.contains(evidence_id))
            {
                return Err(StoreError::WorkCompletionRefused {
                    work: work.work_id,
                    reason: format!(
                        "acceptance criterion {:?} cites evidence {evidence_id} outside the requested completion basis",
                        result.criterion
                    ),
                });
            }
        }
        Ok(normalized)
    }
}

#[cfg(test)]
mod tests;

fn completion_result(
    store: &SqliteStore,
    seal: &CompletionSeal,
) -> Result<WorkCompleteResult, StoreError> {
    // The seal's id is the one the completed run records. It was minted when
    // the seal was written and cannot be re-derived from the seal's content.
    let seal_id = store
        .get_work_run(seal.run_id)?
        .completion_seal
        .ok_or_else(|| {
            StoreError::InvalidWorkProjection("a completed run records no completion seal".into())
        })?;
    Ok(WorkCompleteResult::Completed(WorkCompletedReceipt {
        seal: seal_id,
        work_id: seal.work_id,
        run_id: seal.run_id,
        completed_at: seal.completed_at,
        acceptance_criteria_asserted: seal.acceptance.len(),
        acceptance_evidence: Some(WorkAcceptanceEvidence::from_seal(seal).with_previews(store)),
        acceptance_evidence_error_class: None,
        acceptance_provenance: acceptance::provenance(store, seal).ok(),
        landing: seal.landing.clone(),
        landing_unavailable: None,
        obligation_page: sealed_work_obligation_page(store, seal)?,
    }))
}

pub(super) fn completion_attempt_key(
    base_key: &str,
    run_feed_cut: &FeedPosition,
) -> Result<String, StoreError> {
    let key = CanonicalObject::freeze(&WorkCompletionAttemptKey {
        base_key,
        run_feed_cut,
    })?;
    Ok(format!("attempt:{}", key.key().as_str()))
}

pub(super) fn completion_capture_key(
    base_key: &str,
    work: &WorkItem,
    claim: &WorkClaim,
) -> Result<String, StoreError> {
    let key = CanonicalObject::freeze(&WorkCompletionCaptureKey {
        base_key,
        work_id: work.work_id,
        work_revision: work.revision,
        run_id: claim.run_id,
        claim_id: claim.claim_id,
        claim_fence: claim.fence,
    })?;
    Ok(format!("capture:{}", key.key().as_str()))
}

fn ensure_completion_replay_target(
    basis: &WorkProtocolBasis,
    actual: WorkId,
    key: &str,
) -> Result<(), StoreError> {
    if basis
        .focused_work
        .as_ref()
        .is_some_and(|work| work.work_id == actual)
    {
        return Ok(());
    }
    Err(StoreError::WorkOperationIdempotencyConflict {
        operation: "work_complete".into(),
        key: key.into(),
    })
}

/// What to do about a missing acceptance evaluation, by the task's mark and
/// the modes the project admits (`admitted` empty when unread): an
/// evaluation is requested from the host, independent unless the task is
/// marked for another mode or the project admits no independent one, and
/// never recorded by the executor itself; only a task marked for
/// same-session, or a project that admits no other mode, is evaluated with
/// the evaluate word by the completing session. It never asks for a mode the
/// project does not admit.
pub(crate) fn missing_evaluation_remedy(
    mark: Option<crate::domain::AcceptanceEvaluationMode>,
    admitted: &[crate::domain::AcceptanceEvaluationMode],
) -> &'static str {
    use crate::domain::AcceptanceEvaluationMode as Mode;
    let admits = |mode: Mode| admitted.is_empty() || admitted.contains(&mode);
    match mark {
        Some(mark) if !admits(mark) => {
            "it is marked for a mode this project does not admit: change the mark to a mode the project admits, then request an evaluation in that mode; only a change to same_session needs a session that never held or executed this run"
        }
        Some(Mode::SameSession) => {
            "it is marked for same-session evaluation: if a session that never held or executed this run set the mark, record one in that mode with evaluate, then retry done; otherwise such a session must first clear the mark and set it again"
        }
        Some(Mode::SubAgent) => {
            "request a sub-agent acceptance evaluation of every current criterion from the host, then retry done"
        }
        _ if admits(Mode::IndependentSession) => {
            "request an independent acceptance evaluation of every current criterion from the host, then retry done; do not record one yourself"
        }
        _ if admits(Mode::SubAgent) => {
            "request a sub-agent acceptance evaluation of every current criterion from the host, then retry done; do not record one yourself"
        }
        _ => {
            "this project admits only same-session evaluation: record one in that mode with evaluate, then retry done"
        }
    }
}

/// Every cause behind an evaluation stale with reason policy, which the
/// refusal does not tell apart: the mode, the session or a mark's author is
/// no longer admitted, or the policy now requires observed passes while the
/// record holds an asserted one.
pub(crate) const POLICY_STALE_CAUSES: &str = "the project's policy or the task's mark no longer admits it: its mode, the session it was recorded from or the mark's author is no longer admitted, or the policy now requires observed passes and it holds an asserted one";

fn completion_recovery_result(
    work_id: WorkId,
    recovery: WorkCompletionRecovery,
    obligation_page: WorkObligationPage,
    required_child_successor: Option<Box<crate::storage::RequiredChildSuccessor>>,
    modes: &CompletionRemedyModes,
) -> WorkCompleteResult {
    let code = match &recovery.cause {
        WorkCompletionRecoveryCause::OpenObligation { .. } => "open_work_obligations",
        WorkCompletionRecoveryCause::RequiredChildUnsealed { .. } => "required_child_unsealed",
        WorkCompletionRecoveryCause::MissingContribution { .. } => "missing_contribution",
        WorkCompletionRecoveryCause::MissingAcceptance { .. } => "missing_acceptance",
        WorkCompletionRecoveryCause::MissingAcceptanceEvaluation { .. } => {
            "missing_acceptance_evaluation"
        }
        WorkCompletionRecoveryCause::AcceptanceEvaluationStale { .. } => {
            "acceptance_evaluation_stale"
        }
        WorkCompletionRecoveryCause::AcceptanceFailed { .. } => "acceptance_failed",
        WorkCompletionRecoveryCause::AcceptanceInsufficientEvidence { .. } => {
            "acceptance_insufficient_evidence"
        }
        WorkCompletionRecoveryCause::AcceptanceNeedsHuman { .. } => "acceptance_needs_human",
    };
    let remedy = if let Some(source) = &recovery.source {
        source_recovery_remedy(source)
    } else if matches!(
        &recovery.cause,
        WorkCompletionRecoveryCause::OpenObligation { .. }
    ) {
        "record the matching host verification, then checkpoint_work acknowledging it, then complete; or request a host/operator waiver"
            .into()
    } else if matches!(
        &recovery.cause,
        WorkCompletionRecoveryCause::MissingAcceptanceEvaluation { .. }
    ) {
        format!(
            "{}; evaluator absence never falls back to self-asserted completion",
            missing_evaluation_remedy(modes.mark, &modes.admitted)
        )
    } else if let WorkCompletionRecoveryCause::AcceptanceEvaluationStale {
        reason: crate::AcceptanceStaleReason::Policy,
    } = &recovery.cause
    {
        format!(
            "{}: {}; evaluator absence never falls back to self-asserted completion",
            POLICY_STALE_CAUSES,
            missing_evaluation_remedy(modes.mark, &modes.admitted)
        )
    } else if let WorkCompletionRecoveryCause::AcceptanceEvaluationStale {
        reason: crate::AcceptanceStaleReason::Identity,
    } = &recovery.cause
    {
        format!(
            "{}; evaluator absence never falls back to self-asserted completion",
            missing_evaluation_remedy(modes.mark, &modes.admitted)
        )
    } else if let WorkCompletionRecoveryCause::AcceptanceEvaluationStale {
        reason: crate::AcceptanceStaleReason::UnadmittedChange,
    } = &recovery.cause
    {
        "a source change the host observed without admission followed the evaluated cut and is a barrier whatever revision it reports, the declared one included; record a fresh acceptance evaluation of every current criterion in a mode the project admits and the task's mark allows, then retry completion; evaluator absence never falls back to self-asserted completion"
            .into()
    } else if matches!(
        &recovery.cause,
        WorkCompletionRecoveryCause::AcceptanceEvaluationStale { .. }
    ) {
        "record a fresh acceptance evaluation of every current criterion in a mode the project admits and the task's mark allows, then retry completion; evaluator absence never falls back to self-asserted completion"
            .into()
    } else if matches!(
        &recovery.cause,
        WorkCompletionRecoveryCause::AcceptanceFailed { .. }
            | WorkCompletionRecoveryCause::AcceptanceInsufficientEvidence { .. }
    ) {
        "do the corrective work or record the missing evidence, then record a new acceptance evaluation and retry completion"
            .into()
    } else if matches!(
        &recovery.cause,
        WorkCompletionRecoveryCause::AcceptanceNeedsHuman { .. }
    ) {
        "obtain a human decision on the criterion; only a separately authorized revision or cancellation changes the requirement, and a new evaluation follows that decision"
            .into()
    } else {
        format!(
            "resolve {} for {} {:?}, then retry completion",
            code.replace('_', " "),
            recovery.item.short_ref,
            recovery.item.title
        )
    };
    WorkCompleteResult::Refused(WorkCompleteRefusal {
        code: code.into(),
        work_id,
        obligation_page,
        remedy,
        recovery,
        required_child_successor,
    })
}
