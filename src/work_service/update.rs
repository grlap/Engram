use super::{
    ActorContext, AddWorkBlockerRequest, BeginGateWorkProtocolAttempt, BeginWorkProtocolAttempt,
    COMPLETED_WORK_LATE_FINDING_REFUSAL, CanonicalObject, ChangeWorkPrerequisiteRequest,
    CheckpointWorkRequest, ClaimWorkRequest, ClearWorkBlockerRequest, CommittedMutation,
    CompletionSeal, DEFAULT_WORK_CLAIM_TTL_SECONDS, DateTime, DevelopmentNoopRedactor,
    DisposeWorkRequest, INTERRUPTED_SELECTED_UNBLOCK_PREFIX, LocalWorkService, ObjectId, ProjectId,
    REJECT_PROTOCOL_OPERATION, RecordGateEvidenceRequest, RecordRestoredWorkEvidenceRequest,
    RecordWorkEvidenceRequest, RecordWorkNoteRequest, ReleaseWorkRequest, ReopenWorkRequest,
    RestoredWorkEvidenceInput, ReviseWorkRequest, Serialize, SessionId, SqliteStore, StoreError,
    Utc, WaiveRequiredChildRequest, WorkClaimId, WorkClaimState, WorkDisposition, WorkEvidenceKind,
    WorkGateIntent, WorkId, WorkItem, WorkLifecycle, WorkMutationReceipt, WorkNoteCapture,
    WorkNoteIntent, WorkNoteResult, WorkProtocolBasis, WorkRun, WorkRunId, WorkRunState,
    WorkUpdateInput, WorkUpdateResult, agent_update_receipt, bindable_control_work_binding,
    compact_mutation_receipt, compact_obligations, ensure_agent_response_budget,
    ensure_protocol_basis, parse_record_id, parse_record_ids, replayed_obligation_page,
    retry_stable_basis_matches, unique_blocker_id, update_metadata, work_obligation_page,
};
use crate::domain::AppendRestoredWorkGateRequest;

pub(super) mod committed;
mod reject_retry;

#[cfg(test)]
thread_local! {
    static BEFORE_SELECTED_CLEAR: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
    static BEFORE_NOTE_CAPTURE: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn before_note_capture(hook: impl FnOnce() + 'static) {
    BEFORE_NOTE_CAPTURE.with(|slot| {
        assert!(slot.borrow_mut().replace(Box::new(hook)).is_none());
    });
}

#[cfg(test)]
pub(crate) fn before_selected_clear(hook: impl FnOnce() + 'static) {
    BEFORE_SELECTED_CLEAR.with(|slot| {
        assert!(slot.borrow_mut().replace(Box::new(hook)).is_none());
    });
}

impl LocalWorkService {
    /// The blocker whose committed clear moved `work_id` to `revision`, as it
    /// was recorded when it was raised: what an unblock receipt names, read
    /// from the clear itself rather than from any earlier read.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the store cannot be opened or the clear's
    /// records disagree with their bindings.
    pub(crate) fn blocker_cleared_at(
        &self,
        work_id: crate::domain::WorkId,
        revision: i64,
        now: DateTime<Utc>,
    ) -> Result<Option<crate::WorkBlocker>, StoreError> {
        self.lock_store_at(now)?
            .blocker_cleared_at(work_id, revision)
    }

    /// Applies one typed update to ambient focused work.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when focus/authority/fences are absent or stale.
    pub fn work_update(
        &self,
        input: WorkUpdateInput,
        now: DateTime<Utc>,
    ) -> Result<WorkUpdateResult, StoreError> {
        self.work_update_on(None, input, now)
    }

    /// Records one typed gate transition through the evidence path. Storage
    /// serializes the latest same-name observation with the append. Native
    /// gates retain exact consecutive retry; completed-by-record gates always
    /// append a distinct observation, including an identical repeated call.
    #[cfg(test)]
    pub(crate) fn work_gate(
        &self,
        name: &str,
        failed: &[String],
        evidence_ref: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<WorkUpdateResult, StoreError> {
        self.work_gate_on(None, name, failed, evidence_ref, now)
    }

    /// Like [`Self::work_gate`], but binds an explicit target through the same
    /// storage operation so concurrent focus changes cannot redirect evidence.
    #[cfg(test)]
    pub(crate) fn work_gate_on(
        &self,
        work_ref: Option<&str>,
        name: &str,
        failed: &[String],
        evidence_ref: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<WorkUpdateResult, StoreError> {
        self.work_gate_with_commit_on(
            work_ref,
            &WorkGateIntent {
                name,
                failed,
                evidence_ref,
            },
            now,
            &mut None,
        )
    }

    #[allow(
        clippy::too_many_lines,
        reason = "gate routing keeps native retry and restored append-only authority paths together"
    )]
    pub(crate) fn work_gate_with_commit_on(
        &self,
        work_ref: Option<&str>,
        gate: &WorkGateIntent<'_>,
        now: DateTime<Utc>,
        committed: &mut Option<CommittedMutation>,
    ) -> Result<WorkUpdateResult, StoreError> {
        let WorkGateIntent {
            name,
            failed,
            evidence_ref,
        } = *gate;
        crate::domain::normalize_gate_evidence_input(name, failed, evidence_ref)
            .map_err(StoreError::InvalidWork)?;
        let mut store = self.lock_store_at(now)?;
        let target = self.resolve_target(&store, work_ref)?;
        let basis = self.protocol_basis(&store, true, false, target, now)?;
        self.register_on(&mut store, now)?;
        let work = basis.focused_work.clone().ok_or_else(|| {
            StoreError::InvalidWorkProjection("gate attempt has no bound focused work".into())
        })?;
        if store.work_completed_by_restored_record(work.work_id)? {
            // Each late restored gate call records a new observation, even
            // with identical text and time. There is no caller retry key on
            // this word; do not replay a receipt against the immutable item
            // basis. Storage binds the current restored proof, next dense
            // position, and prior gate record id in the same append transaction.
            let evidence = store.append_restored_work_gate(
                &AppendRestoredWorkGateRequest {
                    work_id: work.work_id,
                    expected_work_revision: work.revision,
                    holder: self.session_id.clone(),
                    name: name.to_owned(),
                    failed: failed.to_owned(),
                    evidence_ref: evidence_ref.map(str::to_owned),
                    actor: self.post_completion_actor(
                        "work_update",
                        "record a gate finding against restored completion history",
                    ),
                    recorded_at: now,
                },
                &DevelopmentNoopRedactor,
            )?;
            CommittedMutation::capture(
                committed,
                "gate",
                &work.short_ref,
                &WorkNoteCapture {
                    non_holder: false,
                    evidence: evidence.clone(),
                    checkpoint: None,
                },
            );
            let result = self.work_update_result(
                &store,
                "evidence",
                work.work_id,
                serde_json::to_value(&evidence)?,
                now,
            )?;
            CommittedMutation::phase(committed, "focus_selection");
            return self.focus_held_result(
                &mut store,
                target,
                basis.claim.as_ref(),
                Ok(result),
                now,
            );
        }
        let (run_id, claim_id, claim_fence, actor) = if work.lifecycle == WorkLifecycle::Completed {
            let (run, seal) = Self::completed_evidence_basis(&store, &work)?;
            (
                run.run_id,
                seal.claim_id,
                seal.claim_fence,
                self.post_completion_actor(
                    "work_update",
                    "record post-completion gate evidence for ambient work",
                ),
            )
        } else {
            // Storage resolves exact replay before enforcing expiry on a new gate.
            let claim = self.protocol_holder_claim(&store, &basis, &work)?;
            if work.lifecycle != WorkLifecycle::Open {
                return Err(StoreError::WorkNotOpen(work.work_id));
            }
            (
                claim.run_id,
                claim.claim_id,
                claim.fence,
                self.actor("work_update", "record gate evidence for ambient work"),
            )
        };
        let attempt = store.record_gate_evidence_protocol(
            &RecordGateEvidenceRequest {
                work_id: work.work_id,
                run_id,
                expected_work_revision: work.revision,
                holder: self.session_id.clone(),
                claim_id,
                claim_fence,
                name: name.to_owned(),
                failed: failed.to_owned(),
                evidence_ref: evidence_ref.map(str::to_owned),
                actor,
                recorded_at: now,
            },
            &BeginGateWorkProtocolAttempt {
                project_id: &self.project_id,
                session_id: &self.session_id,
                basis: &basis,
                now,
            },
            &DevelopmentNoopRedactor,
        )?;
        let protocol_operation = "work_update:gate";
        // Gate does not use `basis_matches`: its protocol key already binds
        // work, run, claim id/fence, normalized observation, and the canonical
        // previous transition. A new append revalidates either the live claim
        // or the immutable completed-seal basis inside the same transaction.
        if let Some(result) = attempt.result {
            let mut result: WorkUpdateResult = serde_json::from_value(result)?;
            CommittedMutation::replay(committed, "gate", &result.receipt, &result.receipt, false)?;
            replayed_obligation_page(&store, Some(run_id), &mut result.obligation_page)?;
            CommittedMutation::phase(committed, "focus_selection");
            return self.focus_held_result(
                &mut store,
                target,
                basis.claim.as_ref(),
                Ok(result),
                now,
            );
        }
        CommittedMutation::capture(
            committed,
            "gate",
            &work.short_ref,
            &WorkNoteCapture {
                non_holder: false,
                evidence: attempt.evidence.clone(),
                checkpoint: None,
            },
        );
        let result = self.work_update_result(
            &store,
            "evidence",
            work.work_id,
            serde_json::to_value(&attempt.evidence)?,
            now,
        )?;
        CommittedMutation::phase(committed, "protocol_result_recording");
        store.finish_work_protocol_attempt(
            &self.project_id,
            &self.session_id,
            protocol_operation,
            &attempt.idempotency_key,
            &result,
        )?;
        CommittedMutation::phase(committed, "focus_selection");
        self.focus_held_result(&mut store, target, basis.claim.as_ref(), Ok(result), now)
    }

    #[cfg(test)]
    pub(crate) fn work_note_on(
        &self,
        work_ref: Option<&str>,
        summary: &str,
        refs: &[String],
        now: DateTime<Utc>,
    ) -> Result<WorkNoteResult, StoreError> {
        self.work_note_with_status_on(work_ref, summary, refs, false, now)
    }

    #[cfg(test)]
    pub(crate) fn work_note_with_status_on(
        &self,
        work_ref: Option<&str>,
        summary: &str,
        refs: &[String],
        status: bool,
        now: DateTime<Utc>,
    ) -> Result<WorkNoteResult, StoreError> {
        self.work_note_with_commit_on(
            work_ref,
            &WorkNoteIntent {
                status,
                summary,
                refs,
            },
            now,
            &mut None,
        )
    }

    pub(crate) fn work_note_with_commit_on(
        &self,
        work_ref: Option<&str>,
        note: &WorkNoteIntent<'_>,
        now: DateTime<Utc>,
        committed: &mut Option<CommittedMutation>,
    ) -> Result<WorkNoteResult, StoreError> {
        let summary = note.summary;
        crate::storage::normalize_note_text(summary, crate::storage::refusal_labels::NOTE_SUMMARY)?;
        self.with_note_store_at(now, |store| {
            self.capture_note_on(store, work_ref, note, now, committed)
        })
    }

    /// Captures one note under one explicit work target. A live holder also
    /// checkpoints; a non-holder's observation never changes execution.
    /// Completed evidence stays after the frozen cut.
    #[allow(
        clippy::too_many_lines,
        reason = "the note's existing transactions share one admission window"
    )]
    fn capture_note_on(
        &self,
        store: &mut SqliteStore,
        work_ref: Option<&str>,
        note: &WorkNoteIntent<'_>,
        now: DateTime<Utc>,
        committed: &mut Option<CommittedMutation>,
    ) -> Result<WorkNoteResult, StoreError> {
        let WorkNoteIntent {
            status,
            summary,
            refs,
        } = *note;
        let target = self.resolve_target(store, work_ref)?;
        let basis = self.protocol_basis(store, true, false, target, now)?;
        // The store is already inside the note's admission window, so the
        // session registers there, before the note's first write.
        self.initialize_process_default_session_on(store, now)?;
        let note = WorkNoteIntent {
            status,
            summary,
            refs,
        };
        let intent = self.protocol_intent(&note);
        let protocol_operation = "work_update:note";
        let raw_key =
            self.effective_idempotency_key("", protocol_operation, &basis, &intent, now)?;
        let attempt = store.begin_work_protocol_attempt(&BeginWorkProtocolAttempt {
            project_id: &self.project_id,
            session_id: &self.session_id,
            operation: protocol_operation,
            idempotency_key: &raw_key,
            intent: &intent,
            basis: &basis,
            now,
        })?;
        if let Some(result) = attempt.result {
            let mut result: WorkNoteResult = serde_json::from_value(result)?;
            CommittedMutation::replay(
                committed,
                "note",
                &result.receipt,
                &result.evidence,
                result.non_holder,
            )?;
            replayed_obligation_page(
                store,
                replayed_run_id(attempt.basis.as_ref(), &result.receipt),
                &mut result.obligation_page,
            )?;
            CommittedMutation::phase(committed, "focus_selection");
            return self.focus_held_result(store, target, basis.claim.as_ref(), Ok(result), now);
        }
        let basis_matches =
            retry_stable_basis_matches(attempt.basis_matches, attempt.basis.as_ref(), &basis)?;
        let scoped_key =
            self.core_operation_key(protocol_operation, &raw_key, "record_work_note")?;
        if let Some(value) = store.work_operation_result_value("record_work_note", &scoped_key)? {
            let capture: WorkNoteCapture = serde_json::from_value(value)?;
            let durable_basis: WorkProtocolBasis =
                serde_json::from_value(attempt.basis.ok_or_else(|| {
                    StoreError::InvalidWorkProjection(
                        "committed note has no durable attempt basis".into(),
                    )
                })?)?;
            let work = durable_basis.focused_work.ok_or_else(|| {
                StoreError::InvalidWorkProjection("committed note basis has no focused work".into())
            })?;
            CommittedMutation::capture(committed, "note", &work.short_ref, &capture);
            let result = self.work_note_result(store, work.work_id, &capture, now)?;
            CommittedMutation::phase(committed, "protocol_result_recording");
            store.finish_work_protocol_attempt(
                &self.project_id,
                &self.session_id,
                protocol_operation,
                &raw_key,
                &result,
            )?;
            CommittedMutation::phase(committed, "focus_selection");
            return self.focus_held_result(store, target, basis.claim.as_ref(), Ok(result), now);
        }
        // A restored late note committed before an interrupted response is
        // recovered under the same key when its content is this intent's;
        // its stored request holds the original time, so a fresh capture
        // would conflict instead of replaying.
        if let Some(work) = attempt
            .basis
            .as_ref()
            .map(|basis| serde_json::from_value::<WorkProtocolBasis>(basis.clone()))
            .transpose()?
            .and_then(|durable| durable.focused_work)
            && let Some(evidence) = store.recover_restored_work_note(
                &scoped_key,
                work.work_id,
                status,
                summary,
                refs,
            )?
        {
            let capture = WorkNoteCapture {
                non_holder: false,
                evidence,
                checkpoint: None,
            };
            CommittedMutation::capture(committed, "note", &work.short_ref, &capture);
            let result = self.work_note_result(store, work.work_id, &capture, now)?;
            CommittedMutation::phase(committed, "protocol_result_recording");
            store.finish_work_protocol_attempt(
                &self.project_id,
                &self.session_id,
                protocol_operation,
                &raw_key,
                &result,
            )?;
            CommittedMutation::phase(committed, "focus_selection");
            return self.focus_held_result(store, target, basis.claim.as_ref(), Ok(result), now);
        }
        if !basis_matches {
            self.refuse_pending_holder_transfer(store, attempt.basis.as_ref())?;
        }
        ensure_protocol_basis(basis_matches, protocol_operation, &raw_key, false)?;
        let work = basis.focused_work.clone().ok_or_else(|| {
            StoreError::InvalidWorkProjection("note attempt has no bound focused work".into())
        })?;
        if store.work_completed_by_restored_record(work.work_id)? {
            let evidence = store.record_restored_work_evidence(
                &RecordRestoredWorkEvidenceRequest {
                    work_id: work.work_id,
                    expected_work_revision: work.revision,
                    holder: self.session_id.clone(),
                    input: RestoredWorkEvidenceInput::Note {
                        status,
                        summary: summary.to_owned(),
                        refs: refs.to_owned(),
                    },
                    actor: self.post_completion_actor(
                        "work_update",
                        "record a note finding against restored completion history",
                    ),
                    idempotency_key: scoped_key,
                    recorded_at: now,
                },
                &DevelopmentNoopRedactor,
            )?;
            let capture = WorkNoteCapture {
                non_holder: false,
                evidence,
                checkpoint: None,
            };
            CommittedMutation::capture(committed, "note", &work.short_ref, &capture);
            let result = self.work_note_result(store, work.work_id, &capture, now)?;
            CommittedMutation::phase(committed, "protocol_result_recording");
            store.finish_work_protocol_attempt(
                &self.project_id,
                &self.session_id,
                protocol_operation,
                &raw_key,
                &result,
            )?;
            CommittedMutation::phase(committed, "focus_selection");
            return self.focus_held_result(store, target, basis.claim.as_ref(), Ok(result), now);
        }
        let holds_live_claim = basis.claim.as_ref().is_some_and(|claim| {
            claim.holder == self.session_id
                && claim.state == WorkClaimState::Active
                && claim.expires_at > now
        });
        #[cfg(test)]
        if let Some(hook) = BEFORE_NOTE_CAPTURE.with(|slot| slot.borrow_mut().take()) {
            hook();
        }
        let capture = if work.lifecycle == WorkLifecycle::Open && !holds_live_claim {
            store.record_work_observation(
                &crate::domain::RecordWorkObservationRequest {
                    status,
                    project_id: self.project_id.clone(),
                    work_id: work.work_id,
                    expected_work_revision: work.revision,
                    session_id: self.session_id.clone(),
                    summary: summary.to_owned(),
                    refs: refs.to_owned(),
                    actor: self.non_holder_note_actor(),
                    idempotency_key: scoped_key,
                    recorded_at: now,
                },
                &DevelopmentNoopRedactor,
            )?
        } else {
            let (run_id, claim_id, claim_fence, actor) =
                self.work_note_evidence_basis(store, &basis, &work, now)?;
            store.record_work_note(
                &RecordWorkNoteRequest {
                    status,
                    work_id: work.work_id,
                    run_id,
                    expected_work_revision: work.revision,
                    holder: self.session_id.clone(),
                    claim_id,
                    claim_fence,
                    summary: summary.to_owned(),
                    refs: refs.to_owned(),
                    actor,
                    idempotency_key: scoped_key,
                    recorded_at: now,
                },
                &DevelopmentNoopRedactor,
            )?
        };
        CommittedMutation::capture(committed, "note", &work.short_ref, &capture);
        let result = self.work_note_result(store, work.work_id, &capture, now)?;
        CommittedMutation::phase(committed, "protocol_result_recording");
        store.finish_work_protocol_attempt(
            &self.project_id,
            &self.session_id,
            protocol_operation,
            &raw_key,
            &result,
        )?;
        CommittedMutation::phase(committed, "focus_selection");
        self.focus_held_result(store, target, basis.claim.as_ref(), Ok(result), now)
    }

    fn work_note_result(
        &self,
        store: &SqliteStore,
        work_id: WorkId,
        capture: &WorkNoteCapture,
        now: DateTime<Utc>,
    ) -> Result<WorkNoteResult, StoreError> {
        // Built after the note committed: one read commit, so a concurrent
        // write cannot make a committed note report a false inconsistency.
        store.work_read_snapshot(|store| {
            let guidance = self.work_guidance(store, work_id, now)?;
            let evidence = compact_mutation_receipt(
                &guidance.status.work,
                None,
                serde_json::to_value(&capture.evidence)?,
            );
            let primary = capture
                .checkpoint
                .as_ref()
                .unwrap_or(&capture.evidence)
                .clone();
            let result = WorkNoteResult {
                non_holder: capture.non_holder,
                operation: "note".into(),
                receipt: compact_mutation_receipt(
                    &guidance.status.work,
                    None,
                    serde_json::to_value(primary)?,
                ),
                obligations: compact_obligations(&guidance.status),
                obligation_page: work_obligation_page(store, work_id)?,
                allowed_next: guidance.allowed_next,
                evidence,
            };
            ensure_agent_response_budget(&result, "work_update")?;
            Ok(result)
        })
    }

    fn work_note_evidence_basis(
        &self,
        store: &SqliteStore,
        basis: &WorkProtocolBasis,
        work: &WorkItem,
        now: DateTime<Utc>,
    ) -> Result<(WorkRunId, WorkClaimId, i64, ActorContext), StoreError> {
        match work.lifecycle {
            WorkLifecycle::Open => {
                let claim = self.require_protocol_claim(store, basis, work, now)?;
                Ok((
                    claim.run_id,
                    claim.claim_id,
                    claim.fence,
                    self.actor("work_update", super::change_context::NOTE_CHECKPOINT_REASON),
                ))
            }
            WorkLifecycle::Completed => {
                let (run, seal) = Self::completed_evidence_basis(store, work)?;
                Ok((
                    run.run_id,
                    seal.claim_id,
                    seal.claim_fence,
                    self.post_completion_actor(
                        "work_update",
                        "record post-completion note evidence for ambient work",
                    ),
                ))
            }
            WorkLifecycle::Proposed | WorkLifecycle::Cancelled | WorkLifecycle::Superseded => self
                .require_protocol_claim(store, basis, work, now)
                .map(|claim| {
                    (
                        claim.run_id,
                        claim.claim_id,
                        claim.fence,
                        self.actor("work_update", super::change_context::NOTE_CHECKPOINT_REASON),
                    )
                }),
        }
    }

    /// The completed run and seal that post-completion evidence attaches to.
    /// The item, its newest run and the seal are read on one snapshot, and the
    /// item must still be the completed revision the caller read. A reopen
    /// committed after the caller's read adds a fresh, unsealed run; that is a
    /// revision conflict, not a broken store.
    fn completed_evidence_basis(
        store: &SqliteStore,
        work: &WorkItem,
    ) -> Result<(WorkRun, CompletionSeal), StoreError> {
        store.work_read_snapshot(|store| {
            let current = store.get_work_item(work.work_id)?;
            if current.revision != work.revision {
                return Err(StoreError::WorkRevisionConflict {
                    work: work.work_id,
                    expected: work.revision,
                    current: current.revision,
                });
            }
            // Every lifecycle change bumps the revision, so the same revision
            // with another lifecycle is a broken projection, not a race.
            if current.lifecycle != WorkLifecycle::Completed {
                return Err(StoreError::InvalidWorkProjection(
                    "completed work changed lifecycle without a new revision".into(),
                ));
            }
            let run = store.latest_work_run(work.work_id)?.ok_or_else(|| {
                StoreError::InvalidWorkProjection(
                    "completed work has no historical execution run".into(),
                )
            })?;
            let seal_id = run.completion_seal.as_ref().ok_or_else(|| {
                StoreError::InvalidWorkProjection("completed work has no completion seal".into())
            })?;
            let seal: CompletionSeal = store.get(seal_id)?.ok_or_else(|| {
                StoreError::InvalidWorkProjection(
                    "completed work has no canonical completion seal".into(),
                )
            })?;
            if run.work_id != work.work_id
                || run.state != WorkRunState::Completed
                || seal.work_id != work.work_id
                || seal.run_id != run.run_id
            {
                return Err(StoreError::InvalidWorkProjection(
                    "completed evidence basis crosses its work or run binding".into(),
                ));
            }
            Ok((run, seal))
        })
    }

    /// Like [`Self::work_update`], with a pinned explicit target selected as
    /// ambient focus only after the service succeeds.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] under the same conditions as [`Self::work_update`],
    /// or when `work_ref` does not resolve inside the project.
    pub fn work_update_on(
        &self,
        work_ref: Option<&str>,
        input: WorkUpdateInput,
        now: DateTime<Utc>,
    ) -> Result<WorkUpdateResult, StoreError> {
        self.work_update_with_commit_on(work_ref, input, now, &mut None)
    }

    /// Runs an update against `work_ref`, returning the serialized
    /// [`WorkUpdateResult`] on success or the degraded committed-outcome JSON
    /// payload if the core mutation committed before response finalization
    /// failed. Pre-core refusals remain `Err`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the update was refused before a core
    /// mutation committed or when serialization fails.
    pub fn work_update_or_committed_value(
        &self,
        work_ref: Option<&str>,
        input: WorkUpdateInput,
        now: DateTime<Utc>,
    ) -> Result<serde_json::Value, StoreError> {
        let mut committed = None;
        match self.work_update_with_commit_on(work_ref, input, now, &mut committed) {
            Ok(value) => serde_json::to_value(value).map_err(StoreError::from),
            Err(error) => {
                if let Some(value) = committed.and_then(|proof| proof.into_core_update_json(&error))
                {
                    Ok(value)
                } else {
                    Err(error)
                }
            }
        }
    }

    /// Failure-only lazy enrichment when an outer agent `receipt_enrichment`
    /// step fails after `work_update_with_commit_on` returned `Ok`. Never
    /// called on successful mutations, and returns without touching storage
    /// when no fallback key was attached.
    pub(crate) fn enrich_committed_on_failure(&self, committed: &mut CommittedMutation) {
        let Some(fallback) = committed.take_fallback() else {
            return;
        };
        let needs_lookup = match &fallback {
            committed::CommittedUpdateFallback::UnblockCleared { .. } => {
                committed.needs_cleared_blocker()
            }
            committed::CommittedUpdateFallback::LegacyWaiver { .. } => {
                committed.needs_waived_child()
            }
        };
        if !needs_lookup {
            return;
        }
        let Ok(store) = self.lock_validated_store() else {
            return;
        };
        match fallback {
            committed::CommittedUpdateFallback::UnblockCleared { work_id, revision } => {
                if let Ok(Some(blocker)) = store.blocker_cleared_at(work_id, revision) {
                    committed.attach_cleared_blocker(&blocker.blocker_id);
                }
            }
            committed::CommittedUpdateFallback::LegacyWaiver {
                core_operation,
                scoped_key,
            } => {
                if let Ok(Some(core_value)) =
                    store.work_operation_result_value(core_operation, &scoped_key)
                    && let Ok(waiver) =
                        serde_json::from_value::<crate::RequiredChildWaiver>(core_value)
                {
                    committed.attach_waived_child(waiver.work_id, waiver.work_revision);
                }
            }
        }
    }

    #[allow(
        clippy::too_many_lines,
        reason = "the tagged update union is translated in one exhaustive match so new variants cannot bypass ambient fence inference"
    )]
    pub(crate) fn work_update_with_commit_on(
        &self,
        work_ref: Option<&str>,
        input: WorkUpdateInput,
        now: DateTime<Utc>,
        committed: &mut Option<CommittedMutation>,
    ) -> Result<WorkUpdateResult, StoreError> {
        validate_update_shape(&input, now)?;
        // The session registers at prepare_target, after every check below.
        let mut store = self.lock_store_at(now)?;
        // The target (named, or the current focus unless this repeats an
        // admitted act), read alone, so a ref the request names can be
        // compared with it before focus moves or an attempt is written.
        let named_target = match &input {
            WorkUpdateInput::AddPrerequisite { .. }
            | WorkUpdateInput::RemovePrerequisite { .. }
            | WorkUpdateInput::Supersede { .. }
            | WorkUpdateInput::WaiveRequiredChild { .. } => {
                let (operation, core_operation, raw_key) = update_metadata(&input);
                self.preflight_target(
                    &store,
                    work_ref,
                    &format!("work_update:{operation}"),
                    core_operation,
                    raw_key,
                    &self.protocol_intent(&input),
                    now,
                )?
                .map(|item| item.work_id)
            }
            _ => None,
        };
        match &input {
            WorkUpdateInput::AddPrerequisite { prerequisite, .. }
            | WorkUpdateInput::RemovePrerequisite { prerequisite, .. } => {
                let prerequisite = store.resolve_work_ref(&self.project_id, prerequisite)?;
                // An item cannot be its own prerequisite, whatever the store holds.
                if named_target == Some(prerequisite.work_id) {
                    return Err(StoreError::WorkDependencyCycle);
                }
            }
            WorkUpdateInput::Supersede { replacement, .. } => {
                let replacement = store.resolve_work_ref(&self.project_id, replacement)?;
                if named_target == Some(replacement.work_id) {
                    return Err(StoreError::InvalidWork(
                        crate::storage::refusal_labels::SELF_SUPERSEDE.into(),
                    ));
                }
            }
            WorkUpdateInput::WaiveRequiredChild { child, .. } => {
                let child = store.resolve_work_ref(&self.project_id, child)?;
                // An item is never its own child, so it cannot waive itself;
                // storage's refusal, given before focus moves.
                if named_target == Some(child.work_id) {
                    return Err(StoreError::InvalidWork(
                        crate::storage::refusal_labels::WAIVER_NEEDS_DISPOSED_REQUIRED_CHILD.into(),
                    ));
                }
            }
            // A pin naming a stored record is refused by a read alone, so it
            // is refused before the update moves focus.
            WorkUpdateInput::Revise { patch, .. } => {
                if let Some(bindings) = &patch.acceptance_bindings {
                    store.refuse_record_id_pins(bindings)?;
                }
            }
            _ => {}
        }
        let target = self.prepare_target(&mut store, work_ref, now)?;
        let operation_kind = committed::UpdateOperation::from_input(&input);
        let (operation, core_operation, raw_key) = update_metadata(&input);
        let protocol_operation = if matches!(&input, WorkUpdateInput::Reject { .. }) {
            REJECT_PROTOCOL_OPERATION.to_owned()
        } else {
            format!("work_update:{operation}")
        };
        // Every update form, claims included, acts on the focus when it names
        // no item, under the agent words' implicit-target rule, checked before
        // any claim or attempt is written.
        let intent = self.protocol_intent(&input);
        let basis = self.ambient_protocol_basis(
            &store,
            target,
            &protocol_operation,
            core_operation,
            raw_key,
            &intent,
            now,
        )?;
        let auto_rejection =
            raw_key.trim().is_empty() && protocol_operation == REJECT_PROTOCOL_OPERATION;
        let keyless_claim = match &input {
            WorkUpdateInput::Claim {
                ttl_seconds,
                recovery_reason,
                ..
            } if raw_key.is_empty() => Some((ttl_seconds, recovery_reason, false)),
            WorkUpdateInput::ClaimNextReady {
                ttl_seconds,
                recovery_reason,
                ..
            } if raw_key.is_empty() => Some((ttl_seconds, recovery_reason, true)),
            _ => None,
        };
        if let Some((ttl_seconds, recovery_reason, next_ready)) = keyless_claim {
            // Agent claims deliberately carry no replay key: repeating one
            // renews the live claim rather than returning an older expiry.
            let work = basis.focused_work.as_ref().ok_or_else(|| {
                StoreError::InvalidWorkProjection("claim has no bound focused work".into())
            })?;
            if work.lifecycle == WorkLifecycle::Completed {
                return Err(StoreError::InvalidWork(
                    COMPLETED_WORK_LATE_FINDING_REFUSAL.into(),
                ));
            }
            let ttl_seconds = ttl_seconds.unwrap_or(DEFAULT_WORK_CLAIM_TTL_SECONDS);
            if next_ready {
                let selection = store.claim_next_ready_child(
                    &crate::domain::ClaimNextReadyChildRequest {
                        parent_id: work.work_id,
                        holder: self.session_id.clone(),
                        ttl_seconds,
                        recovery_reason: recovery_reason.clone(),
                        actor: self.actor(
                            "work_update",
                            "claim the next ready child under ambient local work",
                        ),
                        idempotency_key: String::new(),
                        claimed_at: now,
                    },
                    &DevelopmentNoopRedactor,
                )?;
                let work_id = selection.work_id;
                let raw_receipt = serde_json::to_value(&selection)?;
                CommittedMutation::capture_update(
                    committed,
                    committed::UpdateOperation::ClaimNextReady,
                    &work.short_ref,
                    &raw_receipt,
                );
                let result = match self.work_update_result(
                    &store,
                    "claim_next_ready",
                    work_id,
                    agent_update_receipt("claim_next_ready", raw_receipt)?,
                    now,
                ) {
                    Ok(result) => {
                        CommittedMutation::set_work_ref(committed, result.receipt.work_ref.clone());
                        result
                    }
                    Err(error) => {
                        if committed.is_some()
                            && let Ok(item) = store.get_work_item(work_id)
                        {
                            CommittedMutation::set_work_ref(committed, item.short_ref);
                        }
                        return Err(error);
                    }
                };
                CommittedMutation::phase(committed, "focus_selection");
                return self.focus_result(&mut store, target, Ok(result), now);
            }
            let claim = store.claim_work_with_basis(
                &ClaimWorkRequest {
                    work_id: work.work_id,
                    expected_work_revision: work.revision,
                    expected_run_id: work.active_run_id,
                    holder: self.session_id.clone(),
                    ttl_seconds,
                    recovery_reason: recovery_reason.clone(),
                    actor: self.actor("work_update", "claim or renew ambient local work"),
                    idempotency_key: String::new(),
                    claimed_at: now,
                },
                basis.claim.as_ref(),
                &DevelopmentNoopRedactor,
            )?;
            let raw_receipt = serde_json::to_value(&claim)?;
            CommittedMutation::capture_update(
                committed,
                committed::UpdateOperation::Claim,
                &work.short_ref,
                &raw_receipt,
            );
            let result =
                self.work_update_result(&store, "claim", work.work_id, raw_receipt, now)?;
            CommittedMutation::phase(committed, "focus_selection");
            return self.focus_result(&mut store, target, Ok(result), now);
        }
        // A selected clear is one intent for its one blocker, and a blocker
        // is cleared at most once, so its keyless retry identity binds the
        // blocker instead of the item's revision, which the clear bumps.
        // Repeating it after a lost answer replays the recorded result; a
        // bare unblock keeps the ordinary identity.
        let selected_unblock_key = match &input {
            WorkUpdateInput::Unblock {
                blocker_id: Some(blocker_id),
                ..
            } if raw_key.trim().is_empty() && !blocker_id.trim().is_empty() => {
                Some(self.selected_unblock_idempotency_key(&basis, blocker_id, &intent)?)
            }
            _ => None,
        };
        let raw_key = self.effective_idempotency_key(
            selected_unblock_key.as_deref().unwrap_or(raw_key),
            &protocol_operation,
            &basis,
            &intent,
            now,
        )?;
        let attempt = store
            .begin_work_protocol_attempt(&BeginWorkProtocolAttempt {
                project_id: &self.project_id,
                session_id: &self.session_id,
                operation: &protocol_operation,
                idempotency_key: &raw_key,
                intent: &intent,
                basis: &basis,
                now,
            })
            .map_err(|error| {
                // The derived key embeds the request's canonical intent hash,
                // so a begin-time intent conflict has no ordinary retry path.
                // Retain a bounded refusal for inconsistent stored request
                // identity; this is defense in depth, not concurrent recovery.
                if auto_rejection
                    && matches!(error, StoreError::WorkOperationIdempotencyConflict { .. })
                {
                    reject_retry::refusal(
                        &store,
                        &basis,
                        "the original rejection intent could not be recovered",
                    )
                } else {
                    error
                }
            })?;
        let scoped_key = self.core_operation_key(&protocol_operation, &raw_key, core_operation)?;
        let core_receipt = if auto_rejection {
            store.work_operation_result_value(core_operation, &scoped_key)?
        } else {
            None
        };
        if auto_rejection {
            if let Some(receipt) = core_receipt.as_ref() {
                reject_retry::guard_committed(&store, &basis, receipt)?;
            } else if attempt.result.is_some() {
                return Err(StoreError::InvalidWorkProjection(
                    "completed rejection attempt has no committed core result".into(),
                ));
            }
        }
        let core_committed = !matches!(
            &input,
            WorkUpdateInput::Evidence {
                attach: Some(_),
                ..
            }
        );
        if let Some(result) = attempt.result {
            let mut result: WorkUpdateResult = serde_json::from_value(result)?;
            let replay_operation = result.operation.clone();
            let replay_work_id = result.receipt.work_id;
            let replay_revision = result.receipt.revision;
            if core_committed {
                CommittedMutation::from_update_result(committed, &result);
                if let WorkUpdateInput::Unblock {
                    blocker_id: Some(ref blocker_id),
                    ..
                } = input
                {
                    // The matched selected-unblock intent already proves the
                    // cleared blocker selector without scanning history.
                    CommittedMutation::set_cleared_blocker(committed, blocker_id);
                } else if replay_operation == "unblock" {
                    let cleared_revision = CommittedMutation::update_identity_mut(committed)
                        .and_then(|identity| identity.revision)
                        .unwrap_or(replay_revision);
                    CommittedMutation::set_fallback(
                        committed,
                        committed::CommittedUpdateFallback::UnblockCleared {
                            work_id: replay_work_id,
                            revision: cleared_revision,
                        },
                    );
                } else if replay_operation == "waive_required_child"
                    && committed
                        .as_ref()
                        .is_some_and(CommittedMutation::needs_waived_child)
                {
                    CommittedMutation::set_fallback(
                        committed,
                        committed::CommittedUpdateFallback::LegacyWaiver {
                            core_operation,
                            scoped_key: scoped_key.clone(),
                        },
                    );
                }
            }
            let finalized = (|| -> Result<WorkUpdateResult, StoreError> {
                replayed_obligation_page(
                    &store,
                    replayed_run_id(attempt.basis.as_ref(), &result.receipt),
                    &mut result.obligation_page,
                )?;
                CommittedMutation::phase(committed, "focus_selection");
                self.focus_result(&mut store, target, Ok(result), now)
            })();
            if finalized.is_err() {
                enrich_committed_update_replay_on_failure(
                    &store,
                    committed,
                    &replay_operation,
                    replay_work_id,
                    replay_revision,
                    core_operation,
                    &scoped_key,
                );
            }
            return finalized;
        }
        let core_receipt = if auto_rejection {
            core_receipt
        } else {
            store.work_operation_result_value(core_operation, &scoped_key)?
        };
        let basis_matches =
            retry_stable_basis_matches(attempt.basis_matches, attempt.basis.as_ref(), &basis)?;
        if let Some(receipt) = core_receipt {
            let durable_basis: WorkProtocolBasis =
                serde_json::from_value(attempt.basis.ok_or_else(|| {
                    StoreError::InvalidWorkProjection(
                        "core-committed update has no durable attempt basis".into(),
                    )
                })?)?;
            let current_work = durable_basis.focused_work.ok_or_else(|| {
                StoreError::InvalidWorkProjection(
                    "core-committed update basis has no focused work".into(),
                )
            })?;
            let selected_child_id =
                matches!(operation_kind, committed::UpdateOperation::ClaimNextReady)
                    .then(|| {
                        serde_json::from_value::<crate::domain::NextReadyChildClaim>(
                            receipt.clone(),
                        )
                        .ok()
                    })
                    .flatten()
                    .map(|selection| selection.work_id);
            if core_committed {
                CommittedMutation::capture_update(
                    committed,
                    operation_kind,
                    &current_work.short_ref,
                    &receipt,
                );
                if let WorkUpdateInput::Unblock {
                    blocker_id: Some(ref blocker_id),
                    ..
                } = input
                {
                    CommittedMutation::set_cleared_blocker(committed, blocker_id);
                } else if matches!(operation_kind, committed::UpdateOperation::Unblock)
                    && let Some(cleared_revision) =
                        CommittedMutation::update_identity_mut(committed)
                            .and_then(|identity| identity.revision)
                {
                    CommittedMutation::set_fallback(
                        committed,
                        committed::CommittedUpdateFallback::UnblockCleared {
                            work_id: current_work.work_id,
                            revision: cleared_revision,
                        },
                    );
                }
            }
            let finalized = (|| -> Result<WorkUpdateResult, StoreError> {
                let result = self.work_update_result(
                    &store,
                    operation,
                    current_work.work_id,
                    agent_update_receipt(operation, receipt)?,
                    now,
                )?;
                CommittedMutation::set_work_ref(committed, result.receipt.work_ref.clone());
                CommittedMutation::phase(committed, "protocol_result_recording");
                store.finish_work_protocol_attempt(
                    &self.project_id,
                    &self.session_id,
                    &protocol_operation,
                    &raw_key,
                    &result,
                )?;
                CommittedMutation::phase(committed, "focus_selection");
                self.focus_result(&mut store, target, Ok(result), now)
            })();
            if finalized.is_err() {
                enrich_committed_update_core_receipt_on_failure(
                    &store,
                    committed,
                    operation_kind,
                    current_work.work_id,
                    selected_child_id,
                );
            }
            return finalized;
        }
        if !basis_matches
            && matches!(
                input,
                WorkUpdateInput::Claim { .. }
                    | WorkUpdateInput::Checkpoint { .. }
                    | WorkUpdateInput::Evidence { .. }
                    | WorkUpdateInput::Release { .. }
                    | WorkUpdateInput::Revise { .. }
                    | WorkUpdateInput::Block { .. }
                    | WorkUpdateInput::Unblock { .. }
                    | WorkUpdateInput::AddPrerequisite { .. }
                    | WorkUpdateInput::RemovePrerequisite { .. }
            )
        {
            self.refuse_pending_holder_transfer(&store, attempt.basis.as_ref())?;
        }
        if let Err(error) =
            ensure_protocol_basis(basis_matches, &protocol_operation, &raw_key, false)
        {
            if auto_rejection
                && matches!(error, StoreError::WorkOperationIdempotencyConflict { .. })
            {
                let recorded_basis: WorkProtocolBasis =
                    serde_json::from_value(attempt.basis.ok_or_else(|| {
                        StoreError::InvalidWorkProjection(
                            "pending rejection has no durable attempt basis".into(),
                        )
                    })?)?;
                return Err(reject_retry::pending_refusal(
                    &store,
                    &basis,
                    &recorded_basis,
                ));
            }
            if selected_unblock_key.is_some()
                && matches!(error, StoreError::WorkOperationIdempotencyConflict { .. })
            {
                // An interrupted selected clear is not replayed onto an item
                // that changed since; say so with what the caller can run.
                let work_ref = basis
                    .focused_work
                    .as_ref()
                    .map_or("the item", |work| work.short_ref.as_str());
                return Err(StoreError::InvalidWork(format!(
                    "{INTERRUPTED_SELECTED_UNBLOCK_PREFIX}, and {work_ref} has changed since, so its selector is not carried onto the changed item; run engram work show {work_ref}: a blocker still active there can be cleared by another session, or by a bare unblock once it is the only one"
                )));
            }
            return Err(error);
        }
        let selected_attempt = if selected_unblock_key.is_some() {
            Some(crate::storage::PendingWorkProtocolAttempt::new(
                &self.project_id,
                &self.session_id,
                &protocol_operation,
                &raw_key,
                &intent,
                attempt.basis.as_ref().ok_or_else(|| {
                    StoreError::InvalidWorkProjection(
                        "selected unblock has no durable attempt basis".into(),
                    )
                })?,
            )?)
        } else {
            None
        };
        let work = basis.focused_work.clone().ok_or_else(|| {
            StoreError::InvalidWorkProjection("update attempt has no bound focused work".into())
        })?;
        if work.lifecycle == WorkLifecycle::Completed
            && !matches!(&input, WorkUpdateInput::Reopen { .. })
        {
            return Err(StoreError::InvalidWork(
                COMPLETED_WORK_LATE_FINDING_REFUSAL.into(),
            ));
        }
        let mut cleared_blocker_id: Option<String> = None;
        let (_, receipt) = match input {
            WorkUpdateInput::Claim {
                ttl_seconds,
                recovery_reason,
                idempotency_key: _,
            } => {
                let claim = store.claim_work_with_basis(
                    &ClaimWorkRequest {
                        work_id: work.work_id,
                        expected_work_revision: work.revision,
                        expected_run_id: work.active_run_id,
                        holder: self.session_id.clone(),
                        ttl_seconds: ttl_seconds.unwrap_or(DEFAULT_WORK_CLAIM_TTL_SECONDS),
                        recovery_reason,
                        actor: self.actor("work_update", "claim ambient local work"),
                        idempotency_key: scoped_key,
                        claimed_at: now,
                    },
                    basis.claim.as_ref(),
                    &DevelopmentNoopRedactor,
                )?;
                ("claim", serde_json::to_value(claim)?)
            }
            WorkUpdateInput::ClaimNextReady {
                ttl_seconds,
                recovery_reason,
                idempotency_key: _,
            } => {
                let selection = store.claim_next_ready_child(
                    &crate::domain::ClaimNextReadyChildRequest {
                        parent_id: work.work_id,
                        holder: self.session_id.clone(),
                        ttl_seconds: ttl_seconds.unwrap_or(DEFAULT_WORK_CLAIM_TTL_SECONDS),
                        recovery_reason,
                        actor: self.actor(
                            "work_update",
                            "claim the next ready child under ambient local work",
                        ),
                        idempotency_key: scoped_key,
                        claimed_at: now,
                    },
                    &DevelopmentNoopRedactor,
                )?;
                ("claim_next_ready", serde_json::to_value(selection)?)
            }
            WorkUpdateInput::Release {
                reason,
                waiver_reason,
                idempotency_key: _,
            } => {
                let claim = self.require_protocol_claim(&store, &basis, &work, now)?;
                // The release decides and stores `waiver_recorded` in its own
                // transaction, so a recovered receipt reports the same flag.
                let released = store.release_work(
                    &ReleaseWorkRequest {
                        work_id: work.work_id,
                        run_id: claim.run_id,
                        expected_work_revision: work.revision,
                        holder: self.session_id.clone(),
                        claim_id: claim.claim_id,
                        claim_fence: claim.fence,
                        reason,
                        waiver_reason,
                        actor: self.actor("work_update", "release ambient local work"),
                        idempotency_key: scoped_key,
                        released_at: now,
                    },
                    &DevelopmentNoopRedactor,
                )?;
                ("release", serde_json::to_value(released)?)
            }
            WorkUpdateInput::Checkpoint {
                summary,
                evidence,
                idempotency_key: _,
            } => {
                let claim = self.require_protocol_claim(&store, &basis, &work, now)?;
                let checkpoint = store.checkpoint_work(
                    &CheckpointWorkRequest {
                        work_id: work.work_id,
                        run_id: claim.run_id,
                        expected_work_revision: work.revision,
                        holder: self.session_id.clone(),
                        claim_id: claim.claim_id,
                        claim_fence: claim.fence,
                        summary,
                        evidence: evidence.as_deref().map(parse_record_ids).transpose()?,
                        actor: self.actor("work_update", "checkpoint ambient local work"),
                        idempotency_key: scoped_key,
                        checkpointed_at: now,
                    },
                    &DevelopmentNoopRedactor,
                )?;
                ("checkpoint", serde_json::to_value(checkpoint)?)
            }
            WorkUpdateInput::Evidence {
                summary,
                refs,
                attach,
                idempotency_key: _,
            } => {
                let claim = self.require_protocol_claim(&store, &basis, &work, now)?;
                if let Some(attach) = attach {
                    let evidence = parse_record_id(&attach.evidence)?;
                    let evidence_kind = store.work_evidence_kind(claim.run_id, &evidence)?;
                    if evidence_kind == WorkEvidenceKind::Generic {
                        return Err(StoreError::InvalidWork(
                            "typed evidence attach requires verification or environment evidence"
                                .into(),
                        ));
                    }
                    let (applicability, assessment) = if evidence_kind
                        == WorkEvidenceKind::Verification
                    {
                        let record = store.load_verification_evidence(&evidence)?;
                        let assessment = store.verification_applicability_assessment(&record)?;
                        (record.applicability, assessment)
                    } else {
                        (None, None)
                    };
                    (
                        "evidence",
                        serde_json::json!({
                            "attached": true,
                            "attribution_only": true,
                            "applicability": applicability,
                            "applicability_mismatch": assessment,
                            "evidence": evidence,
                            "evidence_kind": evidence_kind,
                        }),
                    )
                } else {
                    let evidence = store.record_work_evidence(
                        &RecordWorkEvidenceRequest {
                            work_id: work.work_id,
                            run_id: claim.run_id,
                            expected_work_revision: work.revision,
                            holder: self.session_id.clone(),
                            claim_id: claim.claim_id,
                            claim_fence: claim.fence,
                            summary,
                            refs,
                            actor: self.actor("work_update", "record evidence for ambient work"),
                            idempotency_key: scoped_key,
                            recorded_at: now,
                        },
                        &DevelopmentNoopRedactor,
                    )?;
                    ("evidence", serde_json::to_value(evidence)?)
                }
            }
            WorkUpdateInput::Block {
                blocker_kind,
                detail,
                idempotency_key: _,
            } => {
                let authority = self.planning_authority(basis.claim.as_ref(), &work, now);
                let blocker = store.add_work_blocker(
                    &AddWorkBlockerRequest {
                        work_id: work.work_id,
                        expected_work_revision: work.revision,
                        kind: blocker_kind,
                        detail,
                        authority,
                        actor: self.actor("work_update", "block ambient local work"),
                        idempotency_key: scoped_key,
                        blocked_at: now,
                    },
                    &DevelopmentNoopRedactor,
                )?;
                ("block", serde_json::to_value(blocker)?)
            }
            WorkUpdateInput::Unblock {
                blocker_id,
                idempotency_key: _,
            } => {
                let authority = self.planning_authority(basis.claim.as_ref(), &work, now);
                let blocker_id = match blocker_id {
                    Some(blocker_id) => blocker_id,
                    None => unique_blocker_id(&store.inspect_work(work.work_id, now)?.blockers)?,
                };
                let core_key = scoped_key.clone();
                #[cfg(test)]
                if selected_attempt.is_some() {
                    let hook = BEFORE_SELECTED_CLEAR.with(|slot| slot.borrow_mut().take());
                    if let Some(hook) = hook {
                        hook();
                    }
                }
                let cleared = store.clear_work_blocker_with_attempt(
                    &ClearWorkBlockerRequest {
                        work_id: work.work_id,
                        expected_work_revision: work.revision,
                        blocker_id: blocker_id.clone(),
                        authority,
                        actor: self.actor("work_update", "clear an ambient work blocker"),
                        idempotency_key: scoped_key,
                        cleared_at: now,
                    },
                    &DevelopmentNoopRedactor,
                    selected_attempt.as_ref(),
                );
                let item = match cleared {
                    Ok(item) => {
                        cleared_blocker_id = Some(blocker_id);
                        item
                    }
                    // A selected clear's identity outlives the item's
                    // revision, so an attempt the core refused, such as one
                    // under a peer's live claim, would otherwise refuse every
                    // later repeat once the item changed. Retire it: the
                    // repeat begins afresh and is admitted like any clear.
                    // An attempt interrupted before the core answered stays,
                    // and still refuses once the item changed. So does one
                    // whose core result committed. Conflicts may instead
                    // name a different intent; a stale guard may name a
                    // retired, replaced or completed attempt. Neither may
                    // be retired by this caller.
                    Err(error) => {
                        if matches!(&error, StoreError::InvalidWork(reason)
                            if reason == crate::storage::STALE_SELECTED_UNBLOCK_REFUSAL)
                        {
                            return Err(StoreError::InvalidWork(format!(
                                "{}; run engram work show {} before repeating the command",
                                crate::storage::STALE_SELECTED_UNBLOCK_REFUSAL,
                                work.short_ref,
                            )));
                        }
                        if let Some(attempt) = selected_attempt.as_ref()
                            && !matches!(error, StoreError::WorkOperationIdempotencyConflict { .. })
                        {
                            store.retire_refused_work_protocol_attempt(
                                attempt,
                                core_operation,
                                &core_key,
                            )?;
                        }
                        return Err(error);
                    }
                };
                ("unblock", serde_json::to_value(item)?)
            }
            WorkUpdateInput::Revise {
                patch,
                idempotency_key: _,
            } => {
                let authority = self.planning_authority(basis.claim.as_ref(), &work, now);
                let item = store.revise_work(
                    &ReviseWorkRequest {
                        work_id: work.work_id,
                        expected_revision: work.revision,
                        patch,
                        authority,
                        actor: self.actor("work_update", "revise ambient local work"),
                        idempotency_key: scoped_key,
                        updated_at: now,
                    },
                    &DevelopmentNoopRedactor,
                )?;
                ("revise", serde_json::to_value(item)?)
            }
            WorkUpdateInput::AddPrerequisite {
                prerequisite,
                idempotency_key: _,
            } => {
                let prerequisite = store.resolve_work_ref(&self.project_id, &prerequisite)?;
                let authority = self.planning_authority(basis.claim.as_ref(), &work, now);
                let item = store.add_work_prerequisite(
                    &ChangeWorkPrerequisiteRequest {
                        work_id: work.work_id,
                        prerequisite_id: prerequisite.work_id,
                        expected_revision: work.revision,
                        authority,
                        actor: self.actor("work_update", "add an ambient work prerequisite"),
                        idempotency_key: scoped_key,
                        changed_at: now,
                    },
                    &DevelopmentNoopRedactor,
                )?;
                ("add_prerequisite", serde_json::to_value(item)?)
            }
            WorkUpdateInput::RemovePrerequisite {
                prerequisite,
                idempotency_key: _,
            } => {
                let prerequisite = store.resolve_work_ref(&self.project_id, &prerequisite)?;
                let authority = self.planning_authority(basis.claim.as_ref(), &work, now);
                let item = store.remove_work_prerequisite(
                    &ChangeWorkPrerequisiteRequest {
                        work_id: work.work_id,
                        prerequisite_id: prerequisite.work_id,
                        expected_revision: work.revision,
                        authority,
                        actor: self.actor("work_update", "remove an ambient work prerequisite"),
                        idempotency_key: scoped_key,
                        changed_at: now,
                    },
                    &DevelopmentNoopRedactor,
                )?;
                ("remove_prerequisite", serde_json::to_value(item)?)
            }
            WorkUpdateInput::Reject {
                reason,
                idempotency_key: _,
            } => {
                let expected_parent_revision = work
                    .parent_id
                    .map(|id| store.get_work_item(id).map(|parent| parent.revision))
                    .transpose()?;
                let receipt = store.reject_required_child(
                    &crate::RejectRequiredChildRequest {
                        work_id: work.work_id,
                        expected_work_revision: work.revision,
                        expected_parent_revision,
                        reason,
                        actor: self
                            .actor("work_update", "reject required child and waive its barrier"),
                        idempotency_key: scoped_key,
                        rejected_at: now,
                    },
                    &DevelopmentNoopRedactor,
                )?;
                ("reject", serde_json::to_value(receipt)?)
            }
            WorkUpdateInput::Reopen {
                reason,
                idempotency_key: _,
            } => {
                let item = store.reopen_work(
                    &ReopenWorkRequest {
                        work_id: work.work_id,
                        expected_work_revision: work.revision,
                        reason,
                        actor: self.actor("work_update", "reopen ambient completed work"),
                        idempotency_key: scoped_key,
                        reopened_at: now,
                    },
                    &DevelopmentNoopRedactor,
                )?;
                ("reopen", serde_json::to_value(item)?)
            }
            WorkUpdateInput::Cancel {
                reason,
                idempotency_key: _,
            } => {
                let item = store.dispose_work(
                    &DisposeWorkRequest {
                        work_id: work.work_id,
                        expected_work_revision: work.revision,
                        disposition: WorkDisposition::Cancelled,
                        replacement_id: None,
                        reason,
                        actor: self.actor("work_update", "cancel ambient local work"),
                        idempotency_key: scoped_key,
                        disposed_at: now,
                    },
                    &DevelopmentNoopRedactor,
                )?;
                ("cancel", serde_json::to_value(item)?)
            }
            WorkUpdateInput::Supersede {
                replacement,
                reason,
                idempotency_key: _,
            } => {
                let replacement = store.resolve_work_ref(&self.project_id, &replacement)?;
                let item = store.dispose_work(
                    &DisposeWorkRequest {
                        work_id: work.work_id,
                        expected_work_revision: work.revision,
                        disposition: WorkDisposition::Superseded,
                        replacement_id: Some(replacement.work_id),
                        reason,
                        actor: self.actor("work_update", "supersede ambient local work"),
                        idempotency_key: scoped_key,
                        disposed_at: now,
                    },
                    &DevelopmentNoopRedactor,
                )?;
                ("supersede", serde_json::to_value(item)?)
            }
            WorkUpdateInput::Detach {
                reason,
                idempotency_key: _,
            } => {
                let root = store.detach_work(
                    &crate::DetachWorkRequest {
                        project_id: self.project_id.clone(),
                        work_id: work.work_id,
                        expected_work_revision: work.revision,
                        reason,
                        actor: self.actor(
                            "work_update",
                            "detach stranded work into an independent root",
                        ),
                        idempotency_key: scoped_key,
                        detached_at: now,
                    },
                    &DevelopmentNoopRedactor,
                )?;
                ("detach", serde_json::to_value(root)?)
            }
            WorkUpdateInput::WaiveRequiredChild {
                child,
                reason,
                idempotency_key: _,
            } => {
                let child = store.resolve_work_ref(&self.project_id, &child)?;
                let waiver = store.waive_required_child(
                    &WaiveRequiredChildRequest {
                        parent_id: work.work_id,
                        child_id: child.work_id,
                        expected_parent_revision: work.revision,
                        reason,
                        actor: self.actor(
                            "work_update",
                            "waive a disposed required child from the completion barrier",
                        ),
                        idempotency_key: scoped_key,
                        waived_at: now,
                    },
                    &DevelopmentNoopRedactor,
                )?;
                ("waive_required_child", serde_json::to_value(waiver)?)
            }
        };
        let selected_child_id =
            matches!(operation_kind, committed::UpdateOperation::ClaimNextReady)
                .then(|| {
                    serde_json::from_value::<crate::domain::NextReadyChildClaim>(receipt.clone())
                        .ok()
                })
                .flatten()
                .map(|selection| selection.work_id);
        if core_committed {
            CommittedMutation::capture_update(committed, operation_kind, &work.short_ref, &receipt);
            if let Some(blocker_id) = cleared_blocker_id.as_deref() {
                CommittedMutation::set_cleared_blocker(committed, blocker_id);
            }
        }
        let finalized = (|| -> Result<WorkUpdateResult, StoreError> {
            let shaped = agent_update_receipt(operation, receipt)?;
            let result = self.work_update_result(&store, operation, work.work_id, shaped, now)?;
            CommittedMutation::set_work_ref(committed, result.receipt.work_ref.clone());
            CommittedMutation::phase(committed, "protocol_result_recording");
            store.finish_work_protocol_attempt(
                &self.project_id,
                &self.session_id,
                &protocol_operation,
                &raw_key,
                &result,
            )?;
            CommittedMutation::phase(committed, "focus_selection");
            self.focus_result(&mut store, target, Ok(result), now)
        })();
        if finalized.is_err() && cleared_blocker_id.is_none() {
            enrich_committed_update_core_receipt_on_failure(
                &store,
                committed,
                operation_kind,
                work.work_id,
                selected_child_id,
            );
        }
        finalized
    }

    pub(super) fn work_update_result(
        &self,
        store: &SqliteStore,
        operation: &str,
        work_id: WorkId,
        receipt: serde_json::Value,
        now: DateTime<Utc>,
    ) -> Result<WorkUpdateResult, StoreError> {
        store.work_root_read_snapshot(|scope| {
            self.work_update_result_in_scope(store, operation, work_id, receipt, now, scope)
        })
    }

    pub(super) fn work_update_result_in_scope(
        &self,
        store: &SqliteStore,
        operation: &str,
        work_id: WorkId,
        receipt: serde_json::Value,
        now: DateTime<Utc>,
        scope: &crate::storage::RootReadScope<'_>,
    ) -> Result<WorkUpdateResult, StoreError> {
        // Detach returns the independent successor and a next-ready claim the
        // selected child, not the item the request named. This also applies
        // when recovering a core commit without a protocol receipt.
        let work_id = if operation == "detach" || operation == "claim_next_ready" {
            serde_json::from_value::<WorkId>(receipt["work_id"].clone())?
        } else {
            work_id
        };
        let guidance = self.work_guidance_in_scope(store, work_id, now, scope)?;
        let control_binding = if operation == "claim" || operation == "claim_next_ready" {
            guidance
                .claim
                .as_ref()
                .map(|claim| store.get_work_run(claim.run_id))
                .transpose()?
                .map(|run| {
                    bindable_control_work_binding(
                        store,
                        &self.project_id,
                        &self.session_id,
                        &guidance.status.work,
                        &run,
                        guidance.claim.as_ref(),
                        now,
                    )
                })
                .transpose()?
                .flatten()
        } else {
            None
        };
        let result = WorkUpdateResult {
            operation: operation.to_owned(),
            receipt: compact_mutation_receipt(&guidance.status.work, control_binding, receipt),
            obligations: compact_obligations(&guidance.status),
            obligation_page: work_obligation_page(store, work_id)?,
            allowed_next: guidance.allowed_next,
        };
        ensure_agent_response_budget(&result, "work_update")?;
        Ok(result)
    }
}

#[cfg(test)]
mod tests;

/// Failure-only enrichment for a committed update proof recovered from a raw
/// core receipt. Never called on successful finalization, so normal replays
/// incur zero extra blocker-history or work-item queries.
fn enrich_committed_update_core_receipt_on_failure(
    store: &SqliteStore,
    committed: &mut Option<CommittedMutation>,
    operation: committed::UpdateOperation,
    work_id: WorkId,
    selected_child_id: Option<WorkId>,
) {
    if committed.is_none() {
        return;
    }
    match operation {
        committed::UpdateOperation::Unblock => {
            if committed
                .as_ref()
                .is_some_and(CommittedMutation::needs_cleared_blocker)
                && let Some(cleared_revision) = CommittedMutation::update_identity_mut(committed)
                    .and_then(|identity| identity.revision)
                && let Ok(Some(blocker)) = store.blocker_cleared_at(work_id, cleared_revision)
            {
                CommittedMutation::set_cleared_blocker(committed, &blocker.blocker_id);
            }
        }
        committed::UpdateOperation::ClaimNextReady => {
            if let Some(child_id) = selected_child_id
                && let Ok(item) = store.get_work_item(child_id)
            {
                CommittedMutation::set_work_ref(committed, item.short_ref);
            }
        }
        _ => {}
    }
}

/// Failure-only enrichment for a committed update proof loaded from a replayed
/// `WorkUpdateResult`. Never called on successful replay, and skipped when the
/// caller did not supply a commit-proof slot.
fn enrich_committed_update_replay_on_failure(
    store: &SqliteStore,
    committed: &mut Option<CommittedMutation>,
    operation: &str,
    work_id: WorkId,
    receipt_revision: i64,
    core_operation: &str,
    scoped_key: &str,
) {
    if committed.is_none() {
        return;
    }
    if operation == "unblock" {
        if committed
            .as_ref()
            .is_some_and(CommittedMutation::needs_cleared_blocker)
        {
            let cleared_revision = CommittedMutation::update_identity_mut(committed)
                .and_then(|identity| identity.revision)
                .unwrap_or(receipt_revision);
            if let Ok(Some(blocker)) = store.blocker_cleared_at(work_id, cleared_revision) {
                CommittedMutation::set_cleared_blocker(committed, &blocker.blocker_id);
            }
        }
    } else if operation == "waive_required_child"
        && CommittedMutation::update_identity_mut(committed)
            .is_some_and(|identity| identity.waived_child.is_none())
        && let Ok(Some(core_value)) = store.work_operation_result_value(core_operation, scoped_key)
        && let Ok(waiver) = serde_json::from_value::<crate::RequiredChildWaiver>(core_value)
        && let Some(identity) = CommittedMutation::update_identity_mut(committed)
    {
        identity.waived_child = Some(waiver.work_id);
        if identity.waived_child_revision.is_none() {
            identity.waived_child_revision = Some(waiver.work_revision);
        }
    }
}

/// The run a stored receipt names, which decides a replayed page only when
/// the page has no rows of its own to name their run. A claim's receipt
/// names its claimed run in its control binding. Otherwise the run comes
/// from the attempt's durable basis, but only when that basis focused the
/// receipt's own item, since an operation such as claiming a parent's next
/// ready child answers with another item's page. The basis is read through a
/// minimal, lenient shape, so a receipt the replay returned before can never
/// fail on it.
fn replayed_run_id(
    basis: Option<&serde_json::Value>,
    receipt: &super::WorkMutationReceipt,
) -> Option<crate::WorkRunId> {
    #[derive(serde::Deserialize)]
    struct Focused {
        work_id: crate::WorkId,
        #[serde(default)]
        active_run_id: Option<crate::WorkRunId>,
    }
    #[derive(serde::Deserialize)]
    struct Claimed {
        work_id: crate::WorkId,
        run_id: crate::WorkRunId,
    }
    #[derive(serde::Deserialize)]
    struct Basis {
        #[serde(default)]
        focused_work: Option<Focused>,
        #[serde(default)]
        claim: Option<Claimed>,
    }
    if let Some(binding) = &receipt.control_binding
        && binding.work_id == receipt.work_id
    {
        return Some(binding.run_id);
    }
    let basis: Basis = serde_json::from_value(basis?.clone()).ok()?;
    let focused = basis.focused_work?;
    if focused.work_id != receipt.work_id {
        return None;
    }
    focused.active_run_id.or_else(|| {
        basis
            .claim
            .filter(|claim| claim.work_id == receipt.work_id)
            .map(|claim| claim.run_id)
    })
}

/// Request syntax is admitted before navigation; execution admission stays in storage.
fn validate_update_shape(input: &WorkUpdateInput, now: DateTime<Utc>) -> Result<(), StoreError> {
    use crate::storage::{claim_expiry, normalize_note_text, normalize_text};
    match input {
        // A supplied recovery or waiver reason is read only when a recovery
        // or waiver applies, which depends on stored state, so its checks
        // stay in storage.
        WorkUpdateInput::Claim { ttl_seconds, .. }
        | WorkUpdateInput::ClaimNextReady { ttl_seconds, .. } => {
            claim_expiry(now, ttl_seconds.unwrap_or(DEFAULT_WORK_CLAIM_TTL_SECONDS))?;
        }
        WorkUpdateInput::Revise { patch, .. } => {
            crate::storage::validate_revision_patch(patch)?;
        }
        WorkUpdateInput::Checkpoint {
            summary, evidence, ..
        } => {
            normalize_text(summary, crate::storage::refusal_labels::CHECKPOINT_SUMMARY)?;
            if let Some(evidence) = evidence {
                parse_record_ids(evidence)?;
            }
        }
        WorkUpdateInput::Evidence {
            summary,
            refs,
            attach,
            ..
        } => {
            if let Some(attach) = attach {
                if !summary.trim().is_empty() || !refs.is_empty() {
                    return Err(StoreError::InvalidWork(
                        "typed evidence attach cannot also supply generic summary or refs".into(),
                    ));
                }
                parse_record_id(&attach.evidence)?;
            } else {
                normalize_note_text(summary, crate::storage::refusal_labels::EVIDENCE_SUMMARY)?;
            }
        }
        WorkUpdateInput::Block { detail, .. } => {
            normalize_text(detail, crate::storage::refusal_labels::BLOCKER_DETAIL)?;
        }
        WorkUpdateInput::Unblock {
            blocker_id: Some(blocker_id),
            ..
        } if blocker_id.trim().is_empty() => {
            return Err(StoreError::InvalidWork(
                "blocker_id must not be empty; omit it to infer one active blocker".into(),
            ));
        }
        WorkUpdateInput::Release { reason, .. } => {
            normalize_text(reason, crate::storage::refusal_labels::RELEASE_REASON)?;
        }
        WorkUpdateInput::Reopen { reason, .. } => {
            normalize_text(reason, crate::storage::refusal_labels::REOPEN_REASON)?;
        }
        WorkUpdateInput::Cancel { reason, .. } | WorkUpdateInput::Supersede { reason, .. } => {
            normalize_text(reason, crate::storage::refusal_labels::WORK_DISPOSAL_REASON)?;
        }
        WorkUpdateInput::Reject { reason, .. } => {
            normalize_text(
                reason,
                crate::storage::refusal_labels::REQUIRED_CHILD_REJECTION_REASON,
            )?;
        }
        WorkUpdateInput::Detach { reason, .. } => {
            normalize_text(reason, crate::storage::refusal_labels::DETACH_REASON)?;
        }
        WorkUpdateInput::WaiveRequiredChild { reason, .. } => {
            normalize_text(
                reason,
                crate::storage::refusal_labels::REQUIRED_CHILD_WAIVER_REASON,
            )?;
        }
        WorkUpdateInput::Unblock { .. }
        | WorkUpdateInput::AddPrerequisite { .. }
        | WorkUpdateInput::RemovePrerequisite { .. } => {}
    }
    Ok(())
}
