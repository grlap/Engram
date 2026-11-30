//! Claim selection, fencing, renewal, and release.

use super::{
    BTreeMap, ClaimNextReadyChildRequest, ClaimWorkRequest, DateTime, FeedId, NextReadyChildClaim,
    Redactor, ReleaseWorkRequest, SCHEMA_VERSION, SqliteStore, StoreError, Transaction, Utc,
    WorkAvailability, WorkClaim, WorkClaimId, WorkClaimState, WorkEventDraft, WorkId, WorkItem,
    WorkLifecycle, WorkRelease, WorkRunState, WorkTransition, append_work_event,
    assert_actor_session, assert_revision, claim_expiry, ensure_restored_execution_state,
    expect_root_contributor, expire_handoff_offers, held_open_child_on, inspect_work_canonical_on,
    inspect_work_request, load_root_execution, load_work_claim_optional, load_work_item,
    load_work_run, normalize_text, open_children_by_ready_order_on, persist_claim,
    persist_operation_result, persist_root_execution, persist_work_run, replay_operation,
    request_object, root_participant_is_accounted, validate_live_claim_for_item_on,
    validate_live_claim_on, waive_root_contributor,
};

use super::super::receipts::TRANSFER_WORK_CLAIM_OPERATION;
use crate::domain::{
    ActorContext, AssuranceLevel, CLAIM_TRANSFER_SOURCE_TOOL, DEFAULT_WORK_CLAIM_TTL_SECONDS,
    TransferWorkClaimRequest, WorkClaimTransfer, WorkRun,
};

#[derive(Clone, Copy)]
enum ClaimBasis<'a> {
    Ordinary(Option<&'a WorkClaim>),
    ReleasedForTransfer(&'a WorkClaim),
}

impl SqliteStore {
    /// Atomically claims ready work, renews a live claim held by the caller,
    /// or recovers an expired/released claim. Only a nonempty explicit key
    /// requests exact replay; a keyless call is a fresh claim/renewal.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when work is not ready, another live claim wins,
    /// the request conflicts with an idempotent retry, or persistence fails.
    pub fn claim_work<R: Redactor>(
        &mut self,
        request: &ClaimWorkRequest,
        redactor: &R,
    ) -> Result<WorkClaim, StoreError> {
        self.claim_work_with_basis(request, None, redactor)
    }

    pub(crate) fn claim_work_with_basis<R: Redactor>(
        &mut self,
        request: &ClaimWorkRequest,
        observed: Option<&WorkClaim>,
        redactor: &R,
    ) -> Result<WorkClaim, StoreError> {
        inspect_work_request(redactor, request, &request.actor)?;
        assert_actor_session(&request.actor, &request.holder)?;
        let request_object = request_object(request)?;
        let transaction = self.begin_work_mutation()?;
        let keyed = !request.idempotency_key.is_empty();
        if keyed
            && let Some(claim) = replay_operation::<WorkClaim>(
                &transaction,
                "claim_work",
                &request.idempotency_key,
                request_object.key(),
            )?
        {
            transaction.commit()?;
            return Ok(claim);
        }
        let claim = Self::claim_work_on(&transaction, request, ClaimBasis::Ordinary(observed))?;
        if keyed {
            persist_operation_result(
                &transaction,
                "claim_work",
                &request.idempotency_key,
                request_object.key(),
                &claim,
            )?;
        }
        let journaled = Self::claimed_binding_on(
            &transaction,
            &request.holder,
            claim.work_id,
            request.claimed_at,
        );
        transaction.commit()?;
        if let Some((project_id, binding)) = journaled {
            super::super::focus_journal::record_binding(
                &project_id,
                &request.holder,
                claim.work_id,
                binding,
            );
        }
        Ok(claim)
    }

    /// The binding a claim just taken, renewed or recovered leaves on
    /// `work_id`, read in the claim's transaction for a word that discloses
    /// its focus change; `None` when no journal is installed. Like every
    /// disclosure read, it never refuses the claim: a failed read records
    /// nothing.
    pub(super) fn claimed_binding_on(
        connection: &rusqlite::Connection,
        holder: &crate::domain::SessionId,
        work_id: WorkId,
        now: DateTime<Utc>,
    ) -> Option<(crate::domain::ProjectId, Option<super::super::FocusBinding>)> {
        if !super::super::focus_journal::recording() {
            return None;
        }
        let item = load_work_item(connection, work_id).ok()?;
        let binding = super::super::focus_journal::focus_binding_on(
            connection,
            &item.project_id,
            holder,
            &item,
            now,
        );
        Some((item.project_id, binding))
    }

    /// Selects the next ready direct child of one parent and claims it in the
    /// same write transaction. Candidates are the parent's open children in
    /// the `ls --ready` order (priority, then work id) whose canonical basis
    /// is ready; blocked, deferred, held and terminal children are never
    /// selected. A child this holder already holds under the parent is the
    /// answer to a repeat: the call renews it instead of taking a second one.
    /// A ready child whose prior claim lapsed under an unaccounted holder is
    /// passed over unless the request carries a recovery reason. A nonempty
    /// key replays the original selection exactly.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the parent is unknown, no child can be
    /// claimed, the request conflicts with an idempotent retry, or
    /// persistence fails. A refusal claims nothing.
    pub fn claim_next_ready_child<R: Redactor>(
        &mut self,
        request: &ClaimNextReadyChildRequest,
        redactor: &R,
    ) -> Result<NextReadyChildClaim, StoreError> {
        inspect_work_request(redactor, request, &request.actor)?;
        assert_actor_session(&request.actor, &request.holder)?;
        let request_object = request_object(request)?;
        let transaction = self.begin_work_mutation()?;
        let keyed = !request.idempotency_key.is_empty();
        if keyed
            && let Some(selection) = replay_operation::<NextReadyChildClaim>(
                &transaction,
                "claim_next_ready_child",
                &request.idempotency_key,
                request_object.key(),
            )?
        {
            transaction.commit()?;
            return Ok(selection);
        }
        let parent = load_work_item(&transaction, request.parent_id)?;
        // The caller's own child is found from claim metadata alone, under
        // whatever word the projection gives it: a renewal keeps a live claim
        // alive and must not depend on reading any sibling.
        let held = held_open_child_on(
            &transaction,
            parent.work_id,
            &request.holder,
            request.claimed_at,
        )?;
        let mut candidates = Vec::new();
        let mut others = BTreeMap::new();
        for (child_id, availability) in
            open_children_by_ready_order_on(&transaction, parent.work_id, request.claimed_at)?
        {
            if availability == "ready" {
                candidates.push(child_id);
            } else {
                *others.entry(availability).or_insert(0) += 1;
            }
        }
        let claim_request = |item: &WorkItem, recovery_reason: Option<String>| ClaimWorkRequest {
            work_id: item.work_id,
            expected_work_revision: item.revision,
            expected_run_id: item.active_run_id,
            holder: request.holder.clone(),
            ttl_seconds: request.ttl_seconds,
            recovery_reason,
            actor: request.actor.clone(),
            idempotency_key: String::new(),
            claimed_at: request.claimed_at,
        };
        let selection = if let Some(child_id) = held {
            // The claim body revalidates the child's canonical authority. No
            // sibling is inspected, so the count is the projection's.
            let item = load_work_item(&transaction, child_id)?;
            let claim = Self::claim_work_on(
                &transaction,
                &claim_request(&item, None),
                ClaimBasis::Ordinary(None),
            )?;
            NextReadyChildClaim {
                parent_id: parent.work_id,
                work_id: item.work_id,
                claim,
                position: None,
                ready_count: candidates.len(),
                renewed: true,
            }
        } else {
            let ready = Self::verified_ready_children_on(
                &transaction,
                candidates,
                request.claimed_at,
                &mut others,
            )?;
            let (item, position) =
                Self::select_next_ready_child_on(&transaction, &ready, request, &others)?;
            let claim = Self::claim_work_on(
                &transaction,
                &claim_request(&item, request.recovery_reason.clone()),
                ClaimBasis::Ordinary(None),
            )?;
            NextReadyChildClaim {
                parent_id: parent.work_id,
                work_id: item.work_id,
                claim,
                position: Some(position),
                ready_count: ready.len(),
                renewed: false,
            }
        };
        if keyed {
            persist_operation_result(
                &transaction,
                "claim_next_ready_child",
                &request.idempotency_key,
                request_object.key(),
                &selection,
            )?;
        }
        let journaled = Self::claimed_binding_on(
            &transaction,
            &request.holder,
            selection.work_id,
            request.claimed_at,
        );
        transaction.commit()?;
        if let Some((project_id, binding)) = journaled {
            super::super::focus_journal::record_binding(
                &project_id,
                &request.holder,
                selection.work_id,
                binding,
            );
        }
        Ok(selection)
    }

    /// The projection narrows the candidates; the canonical basis decides, so
    /// an entry it does not confirm is counted as not ready and left out.
    /// Returns the verified ready children's ids in their order. A fresh
    /// selection is strict: a candidate whose basis cannot be read fails it.
    fn verified_ready_children_on(
        transaction: &Transaction<'_>,
        candidates: Vec<WorkId>,
        now: DateTime<Utc>,
        others: &mut BTreeMap<String, usize>,
    ) -> Result<Vec<WorkId>, StoreError> {
        let mut verified = Vec::new();
        for child_id in candidates {
            let view = inspect_work_canonical_on(transaction, child_id, now)?;
            if matches!(view.availability, WorkAvailability::Ready) {
                verified.push(child_id);
            } else {
                *others.entry("not ready".to_owned()).or_insert(0) += 1;
            }
        }
        Ok(verified)
    }

    /// Returns the first verified ready child this request may claim and its
    /// one-based place in that order; only a child it considers is loaded.
    fn select_next_ready_child_on(
        transaction: &Transaction<'_>,
        ready: &[WorkId],
        request: &ClaimNextReadyChildRequest,
        others: &BTreeMap<String, usize>,
    ) -> Result<(WorkItem, usize), StoreError> {
        let mut lapsed = 0;
        for (index, child_id) in ready.iter().enumerate() {
            let item = load_work_item(transaction, *child_id)?;
            if request.recovery_reason.is_none()
                && Self::lapsed_under_unaccounted_holder_on(transaction, &item, &request.holder)?
            {
                lapsed += 1;
                continue;
            }
            return Ok((item, index + 1));
        }
        Err(StoreError::InvalidWork(Self::no_ready_child_reason(
            others, lapsed,
        )))
    }

    /// A ready child whose last claim belongs to a different holder that the
    /// root execution has neither credited nor waived needs attributed
    /// recovery, exactly as an explicit claim of it would.
    fn lapsed_under_unaccounted_holder_on(
        transaction: &Transaction<'_>,
        item: &WorkItem,
        holder: &crate::domain::SessionId,
    ) -> Result<bool, StoreError> {
        let Some(run_id) = item.active_run_id else {
            return Ok(false);
        };
        let Some(prior) = load_work_claim_optional(transaction, run_id)? else {
            return Ok(false);
        };
        if prior.holder == *holder {
            return Ok(false);
        }
        let run = load_work_run(transaction, run_id)?;
        let execution = load_root_execution(transaction, run.root_execution_id)?;
        Ok(!root_participant_is_accounted(&execution, &prior.holder))
    }

    fn no_ready_child_reason(others: &BTreeMap<String, usize>, lapsed: usize) -> String {
        let mut parts = others
            .iter()
            .map(|(availability, count)| format!("{count} {availability}"))
            .collect::<Vec<_>>();
        if lapsed > 0 {
            parts.push(format!(
                "{lapsed} ready but lapsed under another holder; pass a recovery reason to take one over"
            ));
        }
        if parts.is_empty() {
            return "no ready child to claim: the item has no open children".into();
        }
        format!("no ready child to claim: {}", parts.join(", "))
    }

    /// The claim body shared by an explicit claim and a next-ready selection;
    /// the caller owns replay and commit.
    fn claim_work_on(
        transaction: &Transaction<'_>,
        request: &ClaimWorkRequest,
        basis: ClaimBasis<'_>,
    ) -> Result<WorkClaim, StoreError> {
        let expires_at = claim_expiry(request.claimed_at, request.ttl_seconds)?;
        let mut item = load_work_item(transaction, request.work_id)?;
        let retained = match basis {
            ClaimBasis::Ordinary(observed) => observed.filter(|claim| {
                claim.holder == request.holder && claim.state == WorkClaimState::Active
            }),
            ClaimBasis::ReleasedForTransfer(_) => None,
        };
        if let Err(error) = assert_revision(&item, request.expected_work_revision) {
            if let Some(previous) = retained
                && let Some(reason) = super::super::planning::claim_transfer_refusal_on(
                    transaction,
                    item.work_id,
                    previous.run_id,
                    &request.holder,
                    Some(previous.fence),
                )?
            {
                return Err(reason);
            }
            return Err(error);
        }
        if item.active_run_id != request.expected_run_id {
            return Err(StoreError::InvalidWorkProjection(
                "claim request does not match the current active run".into(),
            ));
        }
        if let Some(run_id) = request.expected_run_id {
            expire_handoff_offers(transaction, run_id, request.claimed_at, &request.actor)?;
        }
        if item.lifecycle != WorkLifecycle::Open {
            return Err(StoreError::WorkNotOpen(item.work_id));
        }
        let current = item
            .active_run_id
            .map(|run| load_work_claim_optional(transaction, run))
            .transpose()?
            .flatten();
        if let Some(previous) = retained
            && !current.as_ref().is_some_and(|claim| {
                claim.claim_id == previous.claim_id && claim.fence == previous.fence
            })
        {
            return Err(super::super::planning::claim_transfer_refusal_on(
                transaction,
                item.work_id,
                previous.run_id,
                &request.holder,
                Some(previous.fence),
            )?
            .unwrap_or(StoreError::WorkClaimMismatch { work: item.work_id }));
        }
        if let Some(claim) = current.as_ref()
            && claim.holder == request.holder
            && claim.state == WorkClaimState::Active
            && claim.expires_at > request.claimed_at
        {
            let (item, run, mut claim) = validate_live_claim_for_item_on(
                transaction,
                item,
                claim.run_id,
                request.expected_work_revision,
                &request.holder,
                claim.claim_id,
                claim.fence,
                request.claimed_at,
                false,
            )?;
            let root_execution = load_root_execution(transaction, run.root_execution_id)?;
            claim.expires_at = claim.expires_at.max(expires_at);
            claim.revision += 1;
            persist_claim(transaction, &claim)?;
            append_work_event(
                transaction,
                &WorkEventDraft {
                    schema_version: SCHEMA_VERSION,
                    project_id: item.project_id.clone(),
                    root_id: item.root_id,
                    work_id: item.work_id,
                    run_id: Some(run.run_id),
                    revision: item.revision,
                    work: item,
                    run: Some(run),
                    root_execution: Some(root_execution),
                    claim: Some(claim.clone()),
                    handoff_offer: None,
                    blocker: None,
                    transition: WorkTransition::ClaimRenewed {
                        claim: claim.clone(),
                    },
                    actor: request.actor.clone(),
                    created_at: request.claimed_at,
                },
            )?;
            return Ok(claim);
        }
        super::super::task_sync::reconciliation::refuse_held_on(transaction, item.work_id)?;
        let view = inspect_work_canonical_on(transaction, item.work_id, request.claimed_at)?;
        // The recipient inherits a live run whose operator release is part of
        // this transaction. Its scheduling restrictions survive the transfer.
        let transfer_while_restricted = matches!(basis, ClaimBasis::ReleasedForTransfer(released)
            if current.as_ref() == Some(released))
            && view.reason_codes.iter().any(|reason| {
                matches!(
                    reason,
                    crate::domain::WorkReadinessReason::DeferredUntil
                        | crate::domain::WorkReadinessReason::TypedBlockerActive
                        | crate::domain::WorkReadinessReason::PrerequisiteIncomplete
                )
            });
        if view.availability != WorkAvailability::Ready && !transfer_while_restricted {
            if matches!(
                view.availability,
                WorkAvailability::Claimed | WorkAvailability::Active
            ) && let Some(run_id) = item.active_run_id
                && let Some(claim) = load_work_claim_optional(transaction, run_id)?
            {
                if let Some(error) = super::super::planning::claim_transfer_refusal_on(
                    transaction,
                    item.work_id,
                    run_id,
                    &request.holder,
                    None,
                )? {
                    return Err(error);
                }
                return Err(StoreError::WorkClaimHeld {
                    work: item.work_id,
                    holder: claim.holder.0,
                    expires_at: claim.expires_at.timestamp_millis(),
                });
            }
            if let Some(ancestor) = view.blocking_ancestor {
                return Err(StoreError::WorkAncestorNotOpen {
                    work: item.work_id,
                    ancestor,
                });
            }
            return Err(StoreError::InvalidWork(format!(
                "work is not ready: {:?}",
                view.availability
            )));
        }
        let (mut root_execution, mut run, created_run) =
            ensure_restored_execution_state(transaction, &mut item, request.claimed_at)?;
        let run_id = run.run_id;
        let prior = if created_run {
            None
        } else {
            load_work_claim_optional(transaction, run_id)?
        };
        if let Some(claim) = prior.as_ref()
            && claim.state == WorkClaimState::Active
            && claim.expires_at > request.claimed_at
        {
            return Err(StoreError::WorkClaimHeld {
                work: item.work_id,
                holder: claim.holder.0.clone(),
                expires_at: claim.expires_at.timestamp_millis(),
            });
        }
        let fence_head = transaction.query_row(
            "SELECT claim_fence_head FROM work_runs WHERE run_id = ?1",
            [run_id.0.to_string()],
            |row| row.get::<_, i64>(0),
        )?;
        let recovered = prior.is_some();
        let claim = WorkClaim {
            claim_id: prior
                .as_ref()
                .map_or_else(WorkClaimId::new, |claim| claim.claim_id),
            work_id: item.work_id,
            run_id,
            accepted_work_revision: item.revision,
            holder: request.holder.clone(),
            expires_at,
            revision: prior.as_ref().map_or(1, |claim| claim.revision + 1),
            fence: fence_head + 1,
            state: WorkClaimState::Active,
        };
        let mut root_changed = expect_root_contributor(&mut root_execution, &request.holder);
        if let Some(prior_claim) = prior.as_ref()
            && prior_claim.holder != request.holder
            && !root_participant_is_accounted(&root_execution, &prior_claim.holder)
        {
            let reason = request.recovery_reason.as_deref().ok_or_else(|| {
                StoreError::InvalidWork(
                    "claim recovery requires an explicit attributed reason".into(),
                )
            })?;
            let reason = normalize_text(reason, "claim recovery reason")?;
            root_changed |= waive_root_contributor(
                &mut root_execution,
                &prior_claim.holder,
                &request.actor.actor_id,
                &reason,
            );
        }
        if root_changed {
            root_execution.revision += 1;
            root_execution.updated_at = request.claimed_at;
            persist_root_execution(transaction, &root_execution)?;
        }
        let preserve_active_run = run.state == WorkRunState::Active
            && prior
                .as_ref()
                .is_some_and(|claim| claim.holder == request.holder);
        run.executor = Some(request.holder.clone());
        if !preserve_active_run {
            run.state = WorkRunState::Claimed;
        }
        run.revision += 1;
        run.updated_at = request.claimed_at;
        persist_claim(transaction, &claim)?;
        persist_work_run(transaction, &run, claim.fence)?;
        let event = WorkEventDraft {
            schema_version: SCHEMA_VERSION,
            project_id: item.project_id.clone(),
            root_id: item.root_id,
            work_id: item.work_id,
            run_id: Some(run_id),
            revision: item.revision,
            work: item.clone(),
            run: Some(run.clone()),
            root_execution: Some(root_execution),
            claim: Some(claim.clone()),
            handoff_offer: None,
            blocker: None,
            transition: WorkTransition::Claimed {
                claim: claim.clone(),
                recovered,
            },
            actor: request.actor.clone(),
            created_at: request.claimed_at,
        };
        let (event_id, positions) = append_work_event(transaction, &event)?;
        // A run this claim is the first to hold may still owe the obligations
        // its bound criteria open; a run that already holds them keeps them.
        if let Some(position) = positions
            .iter()
            .find(|position| position.feed == FeedId::RunExecution(run_id))
        {
            super::super::completion::open_binding_obligations_on(
                transaction,
                &item,
                &run,
                &event_id,
                position,
                &[],
                request.claimed_at,
            )?;
        }
        Ok(claim)
    }

    /// Releases a live claim and advances its fence without reviving old authority.
    /// A holder with neither a contribution nor a waiver under the root
    /// execution needs `waiver_reason`, recorded as its participant waiver;
    /// the result says whether this release recorded one.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the exact work, run, claim, revision, holder,
    /// or fence basis is stale, or persistence fails.
    pub fn release_work<R: Redactor>(
        &mut self,
        request: &ReleaseWorkRequest,
        redactor: &R,
    ) -> Result<WorkRelease, StoreError> {
        inspect_work_request(redactor, request, &request.actor)?;
        assert_actor_session(&request.actor, &request.holder)?;
        let reason = normalize_text(
            &request.reason,
            crate::storage::refusal_labels::RELEASE_REASON,
        )?;
        let request_object = request_object(request)?;
        let transaction = self.begin_work_mutation()?;
        if let Some(release) = replay_operation::<WorkRelease>(
            &transaction,
            "release_work",
            &request.idempotency_key,
            request_object.key(),
        )? {
            transaction.commit()?;
            return Ok(release);
        }
        expire_handoff_offers(
            &transaction,
            request.run_id,
            request.released_at,
            &request.actor,
        )?;
        let (item, run, claim) = validate_live_claim_on(
            &transaction,
            request.work_id,
            request.run_id,
            request.expected_work_revision,
            &request.holder,
            request.claim_id,
            request.claim_fence,
            request.released_at,
            false,
        )?;
        let (release, _) = Self::release_work_on(&transaction, request, reason, &item, run, claim)?;
        persist_operation_result(
            &transaction,
            "release_work",
            &request.idempotency_key,
            request_object.key(),
            &release,
        )?;
        transaction.commit()?;
        // The released claim no longer binds; a replay above ended nothing.
        super::super::focus_journal::record_ended(&release.claim.holder, release.claim.work_id);
        Ok(release)
    }

    /// Releases one exact live claim under asserted operator attribution. When a
    /// successor is supplied, the recovery claim commits with the release.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the request or exact claim basis is invalid,
    /// the item cannot be recovered, or persistence fails.
    #[allow(
        clippy::too_many_lines,
        reason = "operator admission, replay and both claim transitions share one transaction"
    )]
    pub fn transfer_work_claim<R: Redactor>(
        &mut self,
        request: &TransferWorkClaimRequest,
        clock: impl FnOnce() -> DateTime<Utc>,
        redactor: &R,
    ) -> Result<WorkClaimTransfer, StoreError> {
        let reason = crate::storage::work::planning::normalize_note_text(
            &request.reason,
            "claim transfer reason",
        )?;
        let actor = ActorContext {
            actor_id: normalize_text(&request.by, "operator actor")?,
            actor_kind: "host_operator".into(),
            assurance: AssuranceLevel::Asserted,
            run_id: None,
            // Work events need a session for attribution. This synthetic
            // session belongs to the operator action, never to either holder.
            session_id: Some(crate::SessionId(uuid::Uuid::now_v7().to_string())),
            source_tool: Some(CLAIM_TRANSFER_SOURCE_TOOL.into()),
            source_skill: None,
            provenance_chain: Vec::new(),
            reason: "recover a live claim from a stopped holder".into(),
        };
        inspect_work_request(redactor, request, &actor)?;
        let key = normalize_text(&request.idempotency_key, "claim transfer idempotency key")?;
        let request_object = request_object(request)?;
        if let Some(successor) = &request.successor {
            crate::storage::admit_session_id(successor)?;
            if crate::domain::is_peer_display_label(&successor.0) {
                return Err(StoreError::InvalidWork(
                    "the successor is a peer display label; supply the recipient's real session id"
                        .into(),
                ));
            }
            if successor.0.trim().is_empty() || successor.0.trim() != successor.0 {
                return Err(StoreError::InvalidWork(
                    "supply the successor's real session id".into(),
                ));
            }
        }
        let tx = self.begin_work_mutation()?;
        if let Some(transfer) = replay_operation(
            &tx,
            TRANSFER_WORK_CLAIM_OPERATION,
            &key,
            request_object.key(),
        )? {
            tx.commit()?;
            return Ok(transfer);
        }
        // Lock contention can outlast the lease. Date both transitions only
        // after acquiring the writer and resolving any committed retry.
        let now = clock();
        let item = load_work_item(&tx, request.work_id)?;
        if item.project_id != request.project_id {
            return Err(StoreError::WorkNotFound(request.work_id));
        }
        let mismatch = || {
            StoreError::InvalidWork(
                "claim transfer basis changed; inspect the current live claim before retrying"
                    .into(),
            )
        };
        let run_id = item.active_run_id.ok_or_else(mismatch)?;
        let claim = load_work_claim_optional(&tx, run_id)?.ok_or_else(mismatch)?;
        if claim.claim_id != request.claim_id
            || claim.fence != request.claim_fence
            || claim.revision != request.claim_revision
            || claim.state != WorkClaimState::Active
            || claim.expires_at <= now
        {
            return Err(mismatch());
        }
        if request.successor.as_ref() == Some(&claim.holder) {
            return Err(StoreError::InvalidWork(
                "the successor must differ from the stopped claim holder".into(),
            ));
        }
        let release_request = ReleaseWorkRequest {
            work_id: item.work_id,
            run_id,
            expected_work_revision: item.revision,
            holder: claim.holder,
            claim_id: request.claim_id,
            claim_fence: request.claim_fence,
            reason: reason.clone(),
            waiver_reason: Some(reason.clone()),
            actor,
            idempotency_key: key.clone(),
            released_at: now,
        };
        expire_handoff_offers(&tx, run_id, now, &release_request.actor)?;
        let (item, run, claim) = validate_live_claim_on(
            &tx,
            release_request.work_id,
            run_id,
            release_request.expected_work_revision,
            &release_request.holder,
            release_request.claim_id,
            release_request.claim_fence,
            now,
            true,
        )?;
        if let Some(offer) = super::live_handoff_on(&tx, run_id, now)? {
            Self::record_handoff_cancellation(
                &tx,
                offer,
                (&item, &run, &claim),
                &release_request.actor,
                reason.clone(),
                now,
            )?;
        }
        let (release, release_event) =
            Self::release_work_on(&tx, &release_request, reason, &item, run, claim)?;
        let successor = request
            .successor
            .as_ref()
            .map(|holder| {
                Self::claim_work_on(
                    &tx,
                    &ClaimWorkRequest {
                        work_id: release_request.work_id,
                        expected_work_revision: release_request.expected_work_revision,
                        expected_run_id: Some(run_id),
                        holder: holder.clone(),
                        ttl_seconds: DEFAULT_WORK_CLAIM_TTL_SECONDS,
                        recovery_reason: release_request.waiver_reason,
                        actor: release_request.actor,
                        idempotency_key: key.clone(),
                        claimed_at: now,
                    },
                    ClaimBasis::ReleasedForTransfer(&release.claim),
                )
            })
            .transpose()?;
        let transfer = WorkClaimTransfer {
            release,
            release_event,
            successor,
        };
        persist_operation_result(
            &tx,
            TRANSFER_WORK_CLAIM_OPERATION,
            &key,
            request_object.key(),
            &transfer,
        )?;
        tx.commit()?;
        super::super::focus_journal::record_ended(&transfer.release.claim.holder, request.work_id);
        Ok(transfer)
    }

    fn release_work_on(
        transaction: &Transaction<'_>,
        request: &ReleaseWorkRequest,
        reason: String,
        item: &WorkItem,
        mut run: WorkRun,
        mut claim: WorkClaim,
    ) -> Result<(WorkRelease, crate::ObjectId), StoreError> {
        let mut root_execution = load_root_execution(transaction, run.root_execution_id)?;
        let mut waiver_recorded = false;
        if !root_participant_is_accounted(&root_execution, &claim.holder) {
            let reason =
                request
                    .waiver_reason
                    .as_deref()
                    .ok_or(StoreError::WorkReleaseWaiverRequired {
                        work: request.work_id,
                    })?;
            let reason = normalize_text(reason, "completion waiver reason")?;
            if waive_root_contributor(
                &mut root_execution,
                &claim.holder,
                &request.actor.actor_id,
                &reason,
            ) {
                waiver_recorded = true;
                root_execution.revision += 1;
                root_execution.updated_at = request.released_at;
                persist_root_execution(transaction, &root_execution)?;
            }
        }
        claim.state = WorkClaimState::Released;
        claim.revision += 1;
        claim.fence += 1;
        claim.expires_at = request.released_at;
        run.executor = None;
        run.state = WorkRunState::Open;
        run.revision += 1;
        run.updated_at = request.released_at;
        persist_claim(transaction, &claim)?;
        persist_work_run(transaction, &run, claim.fence)?;
        let event = WorkEventDraft {
            schema_version: SCHEMA_VERSION,
            project_id: item.project_id.clone(),
            root_id: item.root_id,
            work_id: item.work_id,
            run_id: Some(run.run_id),
            revision: item.revision,
            work: item.to_owned(),
            run: Some(run.clone()),
            root_execution: Some(root_execution),
            claim: Some(claim.clone()),
            handoff_offer: None,
            blocker: None,
            transition: WorkTransition::Released {
                claim_id: claim.claim_id,
                fence: claim.fence,
                reason,
            },
            actor: request.actor.clone(),
            created_at: request.released_at,
        };
        let (event_id, _) = append_work_event(transaction, &event)?;
        Ok((
            WorkRelease {
                claim,
                waiver_recorded: Some(waiver_recorded),
            },
            event_id,
        ))
    }
}
