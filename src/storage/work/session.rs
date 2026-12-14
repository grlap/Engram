use std::collections::HashSet;

use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Serialize, de::DeserializeOwned};

use super::super::{
    BeginWorkProtocolAttempt, DECOMPOSE_PROTOCOL_OPERATION, SqliteStore, StaleRecoveryContext,
    StoreError,
};
use super::completion::{ancestors_admit_execution, feed_head};
use super::feeds::{
    load_typed_work_object, require_work_protocol_result_object,
    validate_work_protocol_result_binding,
};
use super::planning::{normalize_text, root_participant_is_accounted, validate_live_claim_on};
use super::query::{
    active_root_execution_optional, bounded_prerequisite_projection_rows,
    completion_recovery_snapshot_on, current_required_child_waivers, feed_parts,
    load_retained_root_execution, load_root_execution, load_work_claim_optional, load_work_item,
    load_work_items_query, load_work_run, on_one_snapshot, parse_work_id, parse_work_run_id,
    resolve_work_id_on, resolve_work_ref_on,
};
use super::{
    CompletionRecoverySnapshot, StageWorkSessionDelivery, WorkPrerequisitePage, WorkProtocolAttempt,
};
use crate::{
    CanonicalObject, ObjectId,
    domain::{
        FeedId, SessionId, WorkClaim, WorkCompletionRecoveryCause, WorkEvent, WorkId, WorkItem,
        WorkLifecycle, WorkRun, WorkRunId, WorkSessionState, WorkTransition,
    },
};

/// Comparison guard for one admitted, pending protocol attempt. It carries the
/// recorded basis, never a refreshed live basis, and grants no mutation authority.
pub(crate) struct PendingWorkProtocolAttempt {
    project_id: crate::domain::ProjectId,
    session_id: SessionId,
    operation: String,
    idempotency_key: String,
    request: CanonicalObject,
    basis: CanonicalObject,
}

#[cfg(test)]
thread_local! {
    static BEFORE_REFUSED_RETIREMENT: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn before_refused_retirement(hook: impl FnOnce() + 'static) {
    BEFORE_REFUSED_RETIREMENT.with(|slot| {
        assert!(slot.borrow_mut().replace(Box::new(hook)).is_none());
    });
}

impl PendingWorkProtocolAttempt {
    pub(crate) fn new<I: Serialize>(
        project_id: &crate::domain::ProjectId,
        session_id: &SessionId,
        operation: &str,
        idempotency_key: &str,
        intent: &I,
        basis: &serde_json::Value,
    ) -> Result<Self, StoreError> {
        Ok(Self {
            project_id: project_id.clone(),
            session_id: session_id.clone(),
            operation: operation.to_owned(),
            idempotency_key: idempotency_key.to_owned(),
            request: CanonicalObject::freeze(intent)?,
            basis: CanonicalObject::freeze(basis)?,
        })
    }

    pub(super) fn require_pending_on(
        &self,
        transaction: &Transaction<'_>,
    ) -> Result<(), StoreError> {
        let Some(stored) = work_protocol_attempt_row_on(
            transaction,
            &self.project_id,
            &self.session_id,
            &self.operation,
            &self.idempotency_key,
        )?
        else {
            return Err(StoreError::InvalidWork(
                crate::storage::STALE_SELECTED_UNBLOCK_REFUSAL.into(),
            ));
        };
        if stored.request_hash != self.request.key().as_str() {
            return Err(StoreError::WorkOperationIdempotencyConflict {
                operation: self.operation.clone(),
                key: self.idempotency_key.clone(),
            });
        }
        if stored.basis_hash.as_deref() != Some(self.basis.key().as_str())
            || stored.basis_json.as_deref() != Some(self.basis.bytes())
            || stored.result_id.is_some()
            || stored.result_json.is_some()
        {
            return Err(StoreError::InvalidWork(
                crate::storage::STALE_SELECTED_UNBLOCK_REFUSAL.into(),
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;

struct WorkProtocolAttemptRow {
    request_hash: String,
    basis_hash: Option<String>,
    basis_json: Option<Vec<u8>>,
    result_id: Option<String>,
    result_json: Option<Vec<u8>>,
}

pub(super) const MAX_PROCESS_DEFAULT_SESSION_RECLAIMS_PER_CREATION: usize = 64;
// Retention is conservative through the boundary millisecond. It must not
// delete a holder's or recipient's session while its exact claim or handoff
// timestamp is still live; retained rows never extend mutation authority.
pub(super) const PROCESS_DEFAULT_SESSION_RECLAMATION_CANDIDATES_SQL: &str = r"
    SELECT stale.session_id
    FROM work_session_state AS stale INDEXED BY work_session_state_retention
    WHERE stale.project_id = ?1
      AND stale.updated_at_ms <= ?2
      AND stale.session_id GLOB ?3
      AND stale.session_id != ?4
      AND stale.tentative_delivery_token IS NULL
      AND NOT EXISTS (
          SELECT 1 FROM work_protocol_attempts AS recent
          WHERE recent.project_id = ?1
            AND recent.session_id = stale.session_id
            AND recent.initiated_at_ms > ?2
      )
      AND NOT EXISTS (
          SELECT 1 FROM work_protocol_attempts AS pending
          WHERE pending.project_id = ?1
            AND pending.session_id = stale.session_id
            AND (pending.result_id IS NULL OR pending.result_json IS NULL)
      )
      AND NOT EXISTS (
          SELECT 1
          FROM work_claims AS claim INDEXED BY work_claims_holder_live
          JOIN work_items AS item ON item.work_id = claim.work_id
          WHERE claim.holder_session_id = stale.session_id
            AND claim.state = 'active'
            AND claim.expires_at_ms >= ?5
            AND item.project_id = ?1
      )
      AND NOT EXISTS (
          SELECT 1
          FROM work_handoff_offers AS offer INDEXED BY work_handoff_offer_from_live
          JOIN work_items AS item ON item.work_id = offer.work_id
          WHERE json_extract(offer.offer_json, '$.from') = stale.session_id
            AND offer.state = 'offered'
            AND offer.expires_at_ms >= ?5
            AND item.project_id = ?1
      )
      AND NOT EXISTS (
          SELECT 1
          FROM work_handoff_offers AS offer INDEXED BY work_handoff_offer_to_live
          JOIN work_items AS item ON item.work_id = offer.work_id
          WHERE json_extract(offer.offer_json, '$.to') = stale.session_id
            AND offer.state = 'offered'
            AND offer.expires_at_ms >= ?5
            AND item.project_id = ?1
      )
    ORDER BY stale.updated_at_ms, stale.session_id
    LIMIT ?6
";

/// A focus move written in a transaction, for the word's disclosure once that
/// transaction commits.
#[must_use = "record the move once its transaction commits"]
pub(in crate::storage) struct FocusMove(Option<Moved>);

/// The focus a move left, the item it moved to, and that item's binding.
struct Moved {
    from: Option<(WorkId, String)>,
    to: (WorkId, String),
    binding: Option<super::focus_journal::FocusBinding>,
}

impl FocusMove {
    /// Records the move in the word's focus journal, after the transaction
    /// that wrote it has committed.
    pub(in crate::storage) fn record(
        self,
        project_id: &crate::domain::ProjectId,
        session_id: &SessionId,
    ) {
        if let Some(Moved { from, to, binding }) = self.0 {
            super::focus_journal::record_move(project_id, session_id, from, to, binding);
        }
    }
}

/// Moves `session_id`'s focus to `item` inside `transaction`, which commits
/// it with the caller's own write. The caller has checked that `item`
/// belongs to `project_id`.
pub(in crate::storage) fn focus_work_session_on(
    transaction: &Transaction<'_>,
    project_id: &crate::domain::ProjectId,
    session_id: &SessionId,
    item: &crate::domain::WorkItem,
    now: DateTime<Utc>,
) -> Result<FocusMove, StoreError> {
    let work_id = item.work_id;
    // A word that discloses its focus change reads the move here, in the
    // transaction that writes it; nothing is read without a journal. The
    // disclosure never refuses the move: a failed read records none.
    let moved = if super::focus_journal::recording() {
        let previous = || -> Result<Option<(WorkId, String)>, StoreError> {
            transaction
                .query_row(
                    "SELECT focused_work_id FROM work_session_state
                     WHERE project_id = ?1 AND session_id = ?2",
                    params![project_id.0, session_id.0],
                    |row| row.get::<_, Option<String>>(0),
                )
                .optional()?
                .flatten()
                .map(|stored| {
                    let previous = load_work_item(transaction, parse_work_id(&stored)?)?;
                    Ok((previous.work_id, previous.short_ref))
                })
                .transpose()
        };
        match previous() {
            Ok(from) if from.as_ref().is_some_and(|(id, _)| *id == work_id) => None,
            Ok(from) => Some(Moved {
                from,
                to: (item.work_id, item.short_ref.clone()),
                binding: super::focus_journal::focus_binding_on(
                    transaction,
                    project_id,
                    session_id,
                    item,
                    now,
                ),
            }),
            Err(_) => None,
        }
    } else {
        None
    };
    // A staged change page was projected under the previous focus. A
    // different focus discards it so the next call recomputes the same
    // interval under the new visibility basis; nothing is confirmed here.
    transaction.execute(
        "UPDATE work_session_state SET
             tentative_project_cursor = NULL,
             tentative_delivery_token = NULL,
             tentative_delivery_payload = NULL
         WHERE project_id = ?1 AND session_id = ?2
           AND focused_work_id IS NOT ?3",
        params![project_id.0, session_id.0, work_id.0.to_string()],
    )?;
    transaction.execute(
        "INSERT INTO work_session_state (
             project_id, session_id, focused_work_id, project_cursor, updated_at_ms
         ) VALUES (?1, ?2, ?3, 0, ?4)
         ON CONFLICT(project_id, session_id) DO UPDATE SET
             focused_work_id = excluded.focused_work_id,
             updated_at_ms = excluded.updated_at_ms",
        params![
            project_id.0,
            session_id.0,
            work_id.0.to_string(),
            now.timestamp_millis()
        ],
    )?;
    Ok(FocusMove(moved))
}

impl SqliteStore {
    /// Whether `session_id` already has its session row in `project_id`, by a
    /// read alone: a process that reuses a registered process-default session
    /// owes no registration.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the row cannot be read.
    #[cfg(test)]
    pub(crate) fn work_session_row_exists(
        &self,
        project_id: &crate::domain::ProjectId,
        session_id: &SessionId,
    ) -> Result<bool, StoreError> {
        Ok(self.connection.query_row(
            "SELECT EXISTS(
                 SELECT 1 FROM work_session_state
                 WHERE project_id = ?1 AND session_id = ?2
             )",
            params![project_id.0, session_id.0],
            |row| row.get::<_, i64>(0),
        )? == 1)
    }
}

/// Registers a fresh process-default session inside `transaction`: it
/// reclaims idle process-default sessions past retention and inserts this
/// session's row, unless the row exists. Returns whether it registered. The
/// registration is the caller's to keep: committing keeps it, and dropping
/// the transaction, as any refusal does, rolls it back with the caller's own
/// write.
pub(in crate::storage) fn register_process_default_work_session_on(
    transaction: &Transaction<'_>,
    project_id: &crate::domain::ProjectId,
    session_id: &SessionId,
    now: DateTime<Utc>,
) -> Result<bool, StoreError> {
    let exists = transaction.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM work_session_state
             WHERE project_id = ?1 AND session_id = ?2
         )",
        params![project_id.0, session_id.0],
        |row| row.get::<_, i64>(0),
    )? == 1;
    if exists {
        return Ok(false);
    }
    let retained_since = now
        .checked_sub_signed(chrono::TimeDelta::seconds(
            super::super::PROCESS_DEFAULT_WORK_SESSION_RETENTION_SECONDS,
        ))
        .ok_or_else(|| {
            StoreError::InvalidWorkProjection(
                "process-default session retention boundary overflowed".into(),
            )
        })?;
    reclaim_inactive_process_default_work_sessions_on(
        transaction,
        project_id,
        session_id,
        retained_since,
        now,
    )?;
    transaction.execute(
        "INSERT INTO work_session_state (
             project_id, session_id, focused_work_id, project_cursor, updated_at_ms
         ) VALUES (?1, ?2, NULL, 0, ?3)",
        params![project_id.0, session_id.0, now.timestamp_millis()],
    )?;
    Ok(true)
}

/// Registers a fresh process-default session inside a write that is not a
/// work mutation, such as a project-memory write, under the same admission
/// a work mutation applies: the work schema the store was opened at.
///
/// # Errors
///
/// Refuses a work schema that changed since the store was opened, and
/// returns any failure to reclaim or insert.
pub(in crate::storage) fn register_process_default_in_write(
    transaction: &Transaction<'_>,
    work_schema_version: i64,
    project_id: &crate::domain::ProjectId,
    session_id: &SessionId,
    now: DateTime<Utc>,
) -> Result<bool, StoreError> {
    super::schema::require_work_schema_version(transaction, work_schema_version)?;
    register_process_default_work_session_on(transaction, project_id, session_id, now)
}

/// Reclaims one bounded page of inactive CLI-generated session projections.
///
/// This runs only inside the transaction that creates another process-default
/// session row. The row being created, every previously bound session,
/// staged deliveries, pending protocol attempts, and live claim or handoff
/// authority are retained fail-closed.
fn reclaim_inactive_process_default_work_sessions_on(
    transaction: &Transaction<'_>,
    project_id: &crate::domain::ProjectId,
    creating_session_id: &SessionId,
    retained_since: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Result<usize, StoreError> {
    let process_default_glob = format!("{}*", super::super::PROCESS_DEFAULT_WORK_SESSION_NAMESPACE);
    let mut statement = transaction.prepare(PROCESS_DEFAULT_SESSION_RECLAMATION_CANDIDATES_SQL)?;
    let candidates = statement
        .query_map(
            params![
                project_id.0,
                retained_since.timestamp_millis(),
                process_default_glob,
                creating_session_id.0,
                now.timestamp_millis(),
                i64::try_from(MAX_PROCESS_DEFAULT_SESSION_RECLAIMS_PER_CREATION).map_err(|_| {
                    StoreError::InvalidWorkProjection(
                        "process-default session reclamation bound overflowed".into(),
                    )
                })?
            ],
            |row| row.get::<_, String>(0),
        )?
        .collect::<Result<Vec<_>, _>>()?;
    drop(statement);

    let mut reclaimed = 0;
    for session_id in candidates {
        transaction.execute(
            "DELETE FROM work_protocol_attempts
             WHERE project_id = ?1 AND session_id = ?2",
            params![project_id.0, session_id],
        )?;
        transaction.execute(
            "DELETE FROM work_session_state
             WHERE project_id = ?1 AND session_id = ?2",
            params![project_id.0, session_id],
        )?;
        reclaimed += 1;
    }
    Ok(reclaimed)
}

pub(super) fn begin_work_protocol_attempt_on<T: Serialize, B: Serialize>(
    connection: &Connection,
    request: &BeginWorkProtocolAttempt<'_, T, B>,
) -> Result<WorkProtocolAttempt, StoreError> {
    let project_id = request.project_id;
    let session_id = request.session_id;
    let operation = request.operation;
    super::receipts::admit_protocol_result(operation)?;
    let idempotency_key = normalize_text(request.idempotency_key, "work idempotency key")?;
    let request_object = CanonicalObject::freeze(request.intent)?;
    let basis_object = CanonicalObject::freeze(request.basis)?;
    connection.execute(
        "INSERT INTO work_protocol_attempts (
             project_id, session_id, operation, idempotency_key,
             request_hash, basis_hash, basis_json, initiated_at_ms,
             result_id, result_json
          ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, NULL, NULL)
         ON CONFLICT(project_id, session_id, operation, idempotency_key)
         DO NOTHING",
        params![
            project_id.0,
            session_id.0,
            operation,
            idempotency_key,
            request_object.key().as_str(),
            basis_object.key().as_str(),
            basis_object.bytes(),
            request.now.timestamp_millis()
        ],
    )?;
    let stored = work_protocol_attempt_row_on(
        connection,
        project_id,
        session_id,
        operation,
        &idempotency_key,
    )?
    .ok_or_else(|| {
        StoreError::InvalidWorkProjection("work-protocol attempt was not recorded".into())
    })?;
    if stored.request_hash != request_object.key().as_str() {
        return Err(StoreError::WorkOperationIdempotencyConflict {
            operation: operation.to_owned(),
            key: idempotency_key,
        });
    }
    stored_work_protocol_attempt_on(
        connection,
        project_id,
        operation,
        idempotency_key,
        stored,
        Some(&basis_object),
    )
}

/// This session's attempt row of `operation` under `idempotency_key`, as
/// stored.
fn work_protocol_attempt_row_on(
    connection: &Connection,
    project_id: &crate::domain::ProjectId,
    session_id: &SessionId,
    operation: &str,
    idempotency_key: &str,
) -> Result<Option<WorkProtocolAttemptRow>, StoreError> {
    Ok(connection
        .query_row(
            "SELECT request_hash, basis_hash, basis_json, result_id, result_json
             FROM work_protocol_attempts
             WHERE project_id = ?1 AND session_id = ?2
               AND operation = ?3 AND idempotency_key = ?4",
            params![project_id.0, session_id.0, operation, idempotency_key],
            |row| {
                Ok(WorkProtocolAttemptRow {
                    request_hash: row.get(0)?,
                    basis_hash: row.get(1)?,
                    basis_json: row.get(2)?,
                    result_id: row.get(3)?,
                    result_json: row.get(4)?,
                })
            },
        )
        .optional()?)
}

/// A stored attempt decoded and verified the way a replay reads it: its
/// durable basis, compared with `basis` when one is given, and its result
/// record, checked against the row's exact bytes and its project binding.
fn stored_work_protocol_attempt_on(
    connection: &Connection,
    project_id: &crate::domain::ProjectId,
    operation: &str,
    idempotency_key: String,
    stored: WorkProtocolAttemptRow,
    basis_object: Option<&CanonicalObject>,
) -> Result<WorkProtocolAttempt, StoreError> {
    let basis_matches = basis_object.is_some_and(|basis_object| {
        stored.basis_hash.as_deref() == Some(basis_object.key().as_str())
            && stored.basis_json.as_deref() == Some(basis_object.bytes())
    });
    let stored_basis = match (&stored.basis_hash, &stored.basis_json) {
        (Some(stored_hash), Some(bytes)) => {
            let hash = ObjectId::from_stored(stored_hash.clone())
                .ok_or_else(|| StoreError::InvalidStoredKey(stored_hash.clone()))?;
            Some(CanonicalObject::stored(&hash, bytes.clone())?.decode()?)
        }
        (_, None) if stored.result_id.is_some() && stored.result_json.is_some() => None,
        _ => {
            return Err(StoreError::InvalidWorkProjection(
                "work-protocol attempt has no verified durable basis".into(),
            ));
        }
    };
    let result = match (stored.result_id, stored.result_json) {
        (None, None) => None,
        (Some(stored_hash), Some(bytes)) => {
            let hash = ObjectId::from_stored(stored_hash.clone())
                .ok_or(StoreError::InvalidStoredKey(stored_hash))?;
            let value = load_typed_work_object::<serde_json::Value>(
                connection,
                &hash,
                "work_protocol_result",
            )?;
            // The row carries the result record's exact bytes. Its id was
            // minted when the record was written and is not derived from them.
            if serde_json_canonicalizer::to_vec(&value)? != bytes {
                return Err(StoreError::InvalidWorkProjection(
                    "work-protocol replay bytes differ from their canonical result".into(),
                ));
            }
            validate_work_protocol_result_binding(connection, &project_id.0, operation, &value)?;
            Some(value)
        }
        _ => {
            return Err(StoreError::InvalidWorkProjection(
                "work-protocol result id and bytes must be present together".into(),
            ));
        }
    };
    if operation == DECOMPOSE_PROTOCOL_OPERATION && stored_basis.is_none() {
        return Err(StoreError::WorkOperationIdempotencyConflict {
            operation: operation.to_owned(),
            key: idempotency_key,
        });
    }
    Ok(WorkProtocolAttempt {
        result,
        basis_matches,
        basis: stored_basis,
    })
}

impl SqliteStore {
    /// Returns one current work projection.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the item is absent, corrupt, or unreadable.
    pub fn get_work_item(&self, work_id: WorkId) -> Result<WorkItem, StoreError> {
        load_work_item(&self.connection, work_id)
    }

    /// Returns the active or historical run by stable identity.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the run is absent, corrupt, or unreadable.
    pub fn get_work_run(&self, run_id: WorkRunId) -> Result<WorkRun, StoreError> {
        load_work_run(&self.connection, run_id)
    }

    /// Distinguishes an absent navigation target from a corrupt existing run
    /// projection on a single read snapshot. Canonical run-feed cross-checks
    /// run in `engram doctor`.
    pub(crate) fn find_work_run(&self, run_id: WorkRunId) -> Result<Option<WorkRun>, StoreError> {
        self.work_read_snapshot(|store| {
            let exists: bool = store.connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM work_runs WHERE run_id = ?1)",
                [run_id.0.to_string()],
                |row| row.get(0),
            )?;
            exists.then(|| store.get_work_run(run_id)).transpose()
        })
    }

    /// Returns the newest run generation for work, including a terminal run.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when a persisted run identity or projection is invalid.
    pub fn latest_work_run(&self, work_id: WorkId) -> Result<Option<WorkRun>, StoreError> {
        let run_id: Option<String> = self
            .connection
            .query_row(
                "SELECT run_id FROM work_runs WHERE work_id = ?1
                 ORDER BY generation DESC LIMIT 1",
                [work_id.0.to_string()],
                |row| row.get(0),
            )
            .optional()?;
        run_id
            .map(|value| parse_work_run_id(&value).and_then(|run_id| self.get_work_run(run_id)))
            .transpose()
    }

    /// Resolves a model-facing short reference or full UUID inside one project.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the reference is empty, absent, ambiguous,
    /// or its stored projection is invalid.
    pub fn resolve_work_ref(
        &self,
        project_id: &crate::domain::ProjectId,
        work_ref: &str,
    ) -> Result<WorkItem, StoreError> {
        self.work_read_snapshot(|store| {
            resolve_work_ref_on(&store.connection, project_id, work_ref)
        })
    }

    /// The id a reference names, without loading the item.
    pub(crate) fn resolve_work_id(
        &self,
        project_id: &crate::domain::ProjectId,
        work_ref: &str,
    ) -> Result<WorkId, StoreError> {
        self.work_read_snapshot(|store| resolve_work_id_on(&store.connection, project_id, work_ref))
    }

    /// Builds current completion-recovery guidance without persisting a
    /// replayable refusal.
    pub(crate) fn work_completion_recovery(
        &self,
        expected_work: &WorkItem,
        claim: &WorkClaim,
        now: DateTime<Utc>,
        cause: &WorkCompletionRecoveryCause,
        context: StaleRecoveryContext,
    ) -> Result<CompletionRecoverySnapshot, StoreError> {
        debug_assert!(self.connection.is_autocommit());
        let transaction = self.connection.unchecked_transaction()?;
        let origin_scope = super::task_sync::enter_origin_scope(&transaction)?;
        let (work, _, _) = validate_live_claim_on(
            &transaction,
            expected_work.work_id,
            claim.run_id,
            expected_work.revision,
            &claim.holder,
            claim.claim_id,
            claim.fence,
            now,
            false,
        )?;
        // The preflight admits only acceptance causes, which a read derives
        // without an execution write. A criterion-bearing cause must name a
        // criterion of the bound work revision; the stale cause carries its
        // reason alone. Obligation, child, and contribution causes stay with
        // the transactional completion path.
        match cause {
            WorkCompletionRecoveryCause::MissingAcceptance { criterion }
            | WorkCompletionRecoveryCause::MissingAcceptanceEvaluation { criterion }
            | WorkCompletionRecoveryCause::AcceptanceFailed { criterion }
            | WorkCompletionRecoveryCause::AcceptanceInsufficientEvidence { criterion }
            | WorkCompletionRecoveryCause::AcceptanceNeedsHuman { criterion } => {
                if !work.acceptance.contains(criterion) {
                    return Err(StoreError::InvalidWorkProjection(
                        "preflight completion recovery criterion is absent from the bound work revision"
                            .into(),
                    ));
                }
            }
            WorkCompletionRecoveryCause::AcceptanceEvaluationStale { .. } => {}
            WorkCompletionRecoveryCause::OpenObligation { .. }
            | WorkCompletionRecoveryCause::RequiredChildUnsealed { .. }
            | WorkCompletionRecoveryCause::MissingContribution { .. } => {
                return Err(StoreError::InvalidWorkProjection(
                    "preflight completion recovery accepts only acceptance causes".into(),
                ));
            }
        }
        let recovery = completion_recovery_snapshot_on(
            &transaction,
            &work,
            claim.run_id,
            cause.clone(),
            context,
        )?;
        drop(origin_scope);
        transaction.commit()?;
        Ok(recovery)
    }

    /// Creates the operational row for one validated process-default session.
    ///
    /// Only the creator runs one bounded reclamation page. Existing rows take
    /// the primary-key read path and never scan the retention index again.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the row or reclamation projection cannot be
    /// read or written atomically.
    pub(crate) fn initialize_process_default_work_session(
        &mut self,
        project_id: &crate::domain::ProjectId,
        session_id: &SessionId,
        now: DateTime<Utc>,
    ) -> Result<bool, StoreError> {
        let exists = self.connection.query_row(
            "SELECT EXISTS(
                 SELECT 1 FROM work_session_state
                 WHERE project_id = ?1 AND session_id = ?2
             )",
            params![project_id.0, session_id.0],
            |row| row.get::<_, i64>(0),
        )? == 1;
        if exists {
            return Ok(false);
        }
        let transaction = self.begin_work_mutation()?;
        let registered =
            register_process_default_work_session_on(&transaction, project_id, session_id, now)?;
        transaction.commit()?;
        Ok(registered)
    }

    /// The work schema version this store was opened at, for a write that
    /// registers a session inside a transaction of its own.
    pub(in crate::storage) const fn opened_work_schema_version(&self) -> i64 {
        self.work_schema_version
    }

    /// Returns ambient navigation state, defaulting to no focus and cursor zero.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the projection cannot be read.
    pub fn work_session_state(
        &self,
        project_id: &crate::domain::ProjectId,
        session_id: &SessionId,
        now: DateTime<Utc>,
    ) -> Result<WorkSessionState, StoreError> {
        let row = self
            .connection
            .query_row(
                "SELECT focused_work_id, project_cursor,
                        tentative_project_cursor, tentative_delivery_token,
                        tentative_delivery_payload, updated_at_ms
                 FROM work_session_state WHERE project_id = ?1 AND session_id = ?2",
                params![project_id.0, session_id.0],
                |row| {
                    Ok((
                        row.get::<_, Option<String>>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, Option<i64>>(2)?,
                        row.get::<_, Option<String>>(3)?,
                        row.get::<_, Option<Vec<u8>>>(4)?,
                        row.get::<_, i64>(5)?,
                    ))
                },
            )
            .optional()?;
        let Some((
            focused_work_id,
            project_cursor,
            tentative_project_cursor,
            tentative_delivery_token,
            tentative_delivery_payload,
            updated_at_ms,
        )) = row
        else {
            return Ok(WorkSessionState {
                project_id: project_id.clone(),
                session_id: session_id.clone(),
                focused_work_id: None,
                project_cursor: 0,
                tentative_project_cursor: None,
                tentative_delivery_token: None,
                updated_at: now,
            });
        };
        let pending_fields = [
            tentative_project_cursor.is_some(),
            tentative_delivery_token.is_some(),
            tentative_delivery_payload.is_some(),
        ];
        if pending_fields
            .iter()
            .any(|present| *present != pending_fields[0])
        {
            return Err(StoreError::InvalidWorkProjection(
                "staged work delivery cursor, token, and payload must be present together".into(),
            ));
        }
        if let Some(payload) = tentative_delivery_payload {
            serde_json::from_slice::<serde::de::IgnoredAny>(&payload)?;
        }
        Ok(WorkSessionState {
            project_id: project_id.clone(),
            session_id: session_id.clone(),
            focused_work_id: focused_work_id
                .map(|value| parse_work_id(&value))
                .transpose()?,
            project_cursor,
            tentative_project_cursor,
            tentative_delivery_token,
            updated_at: DateTime::from_timestamp_millis(updated_at_ms).ok_or_else(|| {
                StoreError::InvalidWorkProjection(format!(
                    "invalid work-session timestamp {updated_at_ms}"
                ))
            })?,
        })
    }

    /// Returns advisory direct-child waiver candidates from current bindings.
    /// Completion and doctor, not this listing, verify canonical waiver history.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when parent/root projections or current waiver
    /// bindings are invalid, or when candidate children cannot be read.
    pub fn waivable_required_children(
        &self,
        parent: &WorkItem,
        limit: usize,
    ) -> Result<Vec<WorkItem>, StoreError> {
        self.work_read_snapshot(|store| {
            store.waivable_required_children_in_scope(parent, limit, None)
        })
    }

    pub(crate) fn waivable_required_children_in_scope(
        &self,
        parent: &WorkItem,
        limit: usize,
        scope: Option<&super::RootReadScope<'_>>,
    ) -> Result<Vec<WorkItem>, StoreError> {
        if let Some(scope) = scope {
            scope.check_connection(&self.connection)?;
        }
        if limit == 0 || parent.lifecycle != WorkLifecycle::Open {
            return Ok(Vec::new());
        }
        let mut statement = self.connection.prepare(
            "SELECT work_id FROM work_items
             WHERE parent_id = ?1
               AND child_requirement = 'required'
               AND lifecycle IN ('cancelled', 'superseded')
             ORDER BY created_at_ms, work_id",
        )?;
        let child_ids = statement
            .query_map([parent.work_id.0.to_string()], |row| {
                row.get::<_, String>(0)
            })?
            .collect::<Result<Vec<_>, _>>()?;
        #[cfg(test)]
        super::cost::sql("waivable_children", &statement);
        drop(statement);
        if child_ids.is_empty() {
            return Ok(Vec::new());
        }
        if !ancestors_admit_execution(&self.connection, parent)? {
            return Ok(Vec::new());
        }
        let root_execution = match scope {
            Some(scope) => scope.active_optional(parent.root_id)?,
            None => active_root_execution_optional(&self.connection, parent.root_id)?
                .map(std::rc::Rc::new),
        };
        // Imported planning can have disposed required children before any
        // local execution exists to record a waiver against.
        let Some(root_execution) = root_execution else {
            return Ok(Vec::new());
        };
        let waived =
            current_required_child_waivers(&self.connection, parent.work_id, &root_execution)?;

        let mut eligible = Vec::new();
        for stored_id in child_ids {
            let child_id = parse_work_id(&stored_id)?;
            if waived.contains(&child_id) {
                continue;
            }
            let child = load_work_item(&self.connection, child_id)?;
            if super::child_resolution::required_child_successor_on(
                &self.connection,
                &child,
                Some(root_execution.root_execution_id),
            )?
            .is_some_and(|state| state.resolution.is_some())
            {
                continue;
            }
            eligible.push(child);
            if eligible.len() == limit {
                break;
            }
        }
        Ok(eligible)
    }

    /// This session's attempt of `operation` under the caller's
    /// `idempotency_key` for the intent fingerprint `request_hash`, the
    /// fingerprint [`Self::begin_work_protocol_attempt`] compares: `None`
    /// when there is none for that intent, else whether it finished. Reads
    /// only.
    pub(crate) fn work_protocol_attempt_finished(
        &self,
        project_id: &crate::domain::ProjectId,
        session_id: &SessionId,
        operation: &str,
        idempotency_key: &str,
        request_hash: &ObjectId,
    ) -> Result<Option<bool>, StoreError> {
        let idempotency_key = normalize_text(idempotency_key, "work idempotency key")?;
        Ok(self
            .connection
            .query_row(
                "SELECT result_id IS NOT NULL AND result_json IS NOT NULL
                 FROM work_protocol_attempts
                 WHERE project_id = ?1 AND session_id = ?2
                   AND operation = ?3 AND idempotency_key = ?4
                   AND request_hash = ?5",
                params![
                    project_id.0,
                    session_id.0,
                    operation,
                    idempotency_key,
                    request_hash.as_str()
                ],
                |row| row.get::<_, bool>(0),
            )
            .optional()?)
    }

    /// This session's attempt of `operation` under `idempotency_key` for the
    /// intent fingerprint `request_hash`, decoded and verified as
    /// [`Self::begin_work_protocol_attempt`] replays it, or `None` when there
    /// is none for that intent. Its `basis_matches` is always false: no basis
    /// is compared. Reads only.
    pub(crate) fn stored_work_protocol_attempt(
        &self,
        project_id: &crate::domain::ProjectId,
        session_id: &SessionId,
        operation: &str,
        idempotency_key: &str,
        request_hash: &ObjectId,
    ) -> Result<Option<WorkProtocolAttempt>, StoreError> {
        let idempotency_key = normalize_text(idempotency_key, "work idempotency key")?;
        let Some(stored) = work_protocol_attempt_row_on(
            &self.connection,
            project_id,
            session_id,
            operation,
            &idempotency_key,
        )?
        else {
            return Ok(None);
        };
        if stored.request_hash != request_hash.as_str() {
            return Ok(None);
        }
        stored_work_protocol_attempt_on(
            &self.connection,
            project_id,
            operation,
            idempotency_key,
            stored,
            None,
        )
        .map(Some)
    }

    /// Starts or replays one caller-visible ambient protocol intent before any
    /// mutable focus, claim, revision, or handoff state is inferred.
    pub(crate) fn begin_work_protocol_attempt<T: Serialize, B: Serialize>(
        &mut self,
        request: &BeginWorkProtocolAttempt<'_, T, B>,
    ) -> Result<WorkProtocolAttempt, StoreError> {
        crate::storage::admit_session_id(request.session_id)?;
        let transaction = self.begin_work_mutation()?;
        let attempt = begin_work_protocol_attempt_on(&transaction, request)?;
        transaction.commit()?;
        Ok(attempt)
    }

    /// Persists the caller-visible result for exact lost-response replay.
    pub(crate) fn finish_work_protocol_attempt<T: Serialize>(
        &mut self,
        project_id: &crate::domain::ProjectId,
        session_id: &SessionId,
        operation: &str,
        idempotency_key: &str,
        result: &T,
    ) -> Result<(), StoreError> {
        super::receipts::admit_protocol_result(operation)?;
        let compact_result = require_work_protocol_result_object(serde_json::to_value(result)?)?;
        let transaction = self.begin_work_mutation()?;
        validate_work_protocol_result_binding(
            &transaction,
            &project_id.0,
            operation,
            &compact_result,
        )?;
        let result_object = CanonicalObject::mint(&compact_result)?;
        #[cfg(test)]
        super::receipts::assert_protocol_result_decodes(operation, result_object.bytes());
        Self::insert_object(&transaction, "work_protocol_result", &result_object)?;
        let changed = transaction.execute(
            "UPDATE work_protocol_attempts
             SET basis_json = CASE WHEN operation = ?7
                                   THEN basis_json ELSE NULL END,
                 result_id = ?5, result_json = ?6
             WHERE project_id = ?1 AND session_id = ?2
               AND operation = ?3 AND idempotency_key = ?4
               AND result_id IS NULL AND result_json IS NULL",
            params![
                project_id.0,
                session_id.0,
                operation,
                idempotency_key,
                result_object.key().as_str(),
                result_object.bytes(),
                DECOMPOSE_PROTOCOL_OPERATION
            ],
        )?;
        if changed == 0 {
            let stored = transaction
                .query_row(
                    "SELECT result_id, result_json FROM work_protocol_attempts
                     WHERE project_id = ?1 AND session_id = ?2
                       AND operation = ?3 AND idempotency_key = ?4",
                    params![project_id.0, session_id.0, operation, idempotency_key],
                    |row| {
                        Ok((
                            row.get::<_, Option<String>>(0)?,
                            row.get::<_, Option<Vec<u8>>>(1)?,
                        ))
                    },
                )
                .optional()?;
            if stored
                != Some((
                    Some(result_object.key().as_str().to_owned()),
                    Some(result_object.bytes().to_vec()),
                ))
            {
                return Err(StoreError::InvalidWorkProjection(
                    "work-protocol result completion conflicted with its durable attempt".into(),
                ));
            }
        } else if changed != 1 {
            return Err(StoreError::InvalidWorkProjection(
                "work-protocol result updated more than one durable attempt".into(),
            ));
        }
        transaction.commit()?;
        Ok(())
    }

    /// Retires one pending protocol attempt whose core operation was refused,
    /// so that repeating the same call begins a fresh attempt on the state
    /// the item has then. An attempt that recorded a result is never retired:
    /// it stays for exact replay. The core-result check and deletion share the
    /// write transaction; a replacement attempt on another basis is preserved.
    pub(crate) fn retire_refused_work_protocol_attempt(
        &mut self,
        attempt: &PendingWorkProtocolAttempt,
        core_operation: &str,
        core_key: &str,
    ) -> Result<(), StoreError> {
        #[cfg(test)]
        BEFORE_REFUSED_RETIREMENT.with(|slot| {
            let hook = slot.borrow_mut().take();
            if let Some(hook) = hook {
                hook();
            }
        });
        let transaction = self.begin_work_mutation()?;
        transaction.execute(
            "DELETE FROM work_protocol_attempts
             WHERE project_id = ?1 AND session_id = ?2
               AND operation = ?3 AND idempotency_key = ?4
               AND request_hash = ?5 AND basis_hash = ?6 AND basis_json = ?7
               AND result_id IS NULL AND result_json IS NULL
               AND NOT EXISTS (SELECT 1 FROM work_operation_results
                 WHERE operation = ?8 AND idempotency_key = ?9)",
            params![
                attempt.project_id.0,
                attempt.session_id.0,
                attempt.operation,
                attempt.idempotency_key,
                attempt.request.key().as_str(),
                attempt.basis.key().as_str(),
                attempt.basis.bytes(),
                core_operation,
                core_key
            ],
        )?;
        transaction.commit()?;
        Ok(())
    }

    /// Refreshes one pending protocol attempt to a newer live basis without
    /// losing its caller-key, request, or target binding. The caller first
    /// verifies that both bases name the same work item.
    pub(crate) fn refresh_pending_work_protocol_attempt_basis<B: Serialize>(
        &mut self,
        project_id: &crate::domain::ProjectId,
        session_id: &SessionId,
        operation: &str,
        idempotency_key: &str,
        expected_basis: &serde_json::Value,
        current_basis: &B,
    ) -> Result<(), StoreError> {
        let expected = CanonicalObject::freeze(expected_basis)?;
        let current = CanonicalObject::freeze(current_basis)?;
        let transaction = self.begin_work_mutation()?;
        let changed = transaction.execute(
            "UPDATE work_protocol_attempts
             SET basis_hash = ?7, basis_json = ?8
             WHERE project_id = ?1 AND session_id = ?2
               AND operation = ?3 AND idempotency_key = ?4
               AND basis_hash = ?5 AND basis_json = ?6
               AND result_id IS NULL AND result_json IS NULL",
            params![
                project_id.0,
                session_id.0,
                operation,
                idempotency_key,
                expected.key().as_str(),
                expected.bytes(),
                current.key().as_str(),
                current.bytes()
            ],
        )?;
        if changed == 0 {
            let matches_current = transaction
                .query_row(
                    "SELECT basis_hash, basis_json
                     FROM work_protocol_attempts
                     WHERE project_id = ?1 AND session_id = ?2
                       AND operation = ?3 AND idempotency_key = ?4
                       AND result_id IS NULL AND result_json IS NULL",
                    params![project_id.0, session_id.0, operation, idempotency_key],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?)),
                )
                .optional()?
                .is_some_and(|(hash, bytes)| {
                    hash == current.key().as_str() && bytes == current.bytes()
                });
            if !matches_current {
                return Err(StoreError::WorkOperationIdempotencyConflict {
                    operation: operation.to_owned(),
                    key: idempotency_key.to_owned(),
                });
            }
        } else if changed != 1 {
            return Err(StoreError::InvalidWorkProjection(
                "pending work-protocol basis refresh updated more than one attempt".into(),
            ));
        }
        transaction.commit()?;
        Ok(())
    }

    /// Returns a committed core-operation result after an interrupted ambient
    /// wrapper. The already-matched protocol intent makes this lookup safe.
    pub(crate) fn work_operation_result_value(
        &self,
        operation: &str,
        idempotency_key: &str,
    ) -> Result<Option<serde_json::Value>, StoreError> {
        let bytes: Option<Vec<u8>> = self
            .connection
            .query_row(
                "SELECT result_json FROM work_operation_results
                 WHERE operation = ?1 AND idempotency_key = ?2",
                params![operation, idempotency_key],
                |row| row.get(0),
            )
            .optional()?;
        bytes
            .map(|value| serde_json::from_slice(&value).map_err(StoreError::from))
            .transpose()
    }

    /// Loads the canonical object named by a committed id-valued core
    /// operation result. The caller still replays the operation so its stored
    /// request fingerprint verifies the reconstructed request exactly.
    pub(crate) fn work_operation_result_object<T: DeserializeOwned>(
        &self,
        operation: &str,
        idempotency_key: &str,
        object_kind: &str,
    ) -> Result<Option<T>, StoreError> {
        let Some(value) = self.work_operation_result_value(operation, idempotency_key)? else {
            return Ok(None);
        };
        let hash: ObjectId = serde_json::from_value(value)?;
        load_typed_work_object(&self.connection, &hash, object_kind).map(Some)
    }

    /// Changes ambient focus without claiming or releasing work.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the target is outside the project or the
    /// mutable navigation projection cannot be written.
    pub fn focus_work_session(
        &mut self,
        project_id: &crate::domain::ProjectId,
        session_id: &SessionId,
        work_id: WorkId,
        now: DateTime<Utc>,
    ) -> Result<WorkSessionState, StoreError> {
        crate::storage::admit_session_id(session_id)?;
        let transaction = self.begin_work_mutation()?;
        let item = load_work_item(&transaction, work_id)?;
        if item.project_id != *project_id {
            return Err(StoreError::InvalidWork(
                "focused work must belong to the bound project".into(),
            ));
        }
        let moved = focus_work_session_on(&transaction, project_id, session_id, &item, now)?;
        transaction.commit()?;
        moved.record(project_id, session_id);
        self.work_session_state(project_id, session_id, now)
    }

    /// Stages one replayable delivery without acknowledging it.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the cursor is invalid or cannot be stored.
    pub(crate) fn stage_work_session_delivery(
        &mut self,
        project_id: &crate::domain::ProjectId,
        session_id: &SessionId,
        request: StageWorkSessionDelivery<'_>,
    ) -> Result<Option<WorkSessionState>, StoreError> {
        let StageWorkSessionDelivery {
            expected_confirmed_through,
            expected_focused_work_id,
            delivered_through,
            delivered_entries,
            delivery_payload,
            now,
        } = request;
        if expected_confirmed_through < 0 || delivered_through < 0 {
            return Err(StoreError::InvalidWork(
                "work delivery cursor must not be negative".into(),
            ));
        }
        let transaction = self.begin_work_mutation()?;
        transaction.execute(
            "INSERT INTO work_session_state (
                 project_id, session_id, focused_work_id, project_cursor,
                 updated_at_ms
              ) VALUES (?1, ?2, NULL, 0, ?3)
              ON CONFLICT(project_id, session_id) DO NOTHING",
            params![project_id.0, session_id.0, now.timestamp_millis()],
        )?;
        let (focused_work_id, confirmed, pending): (Option<String>, i64, Option<i64>) = transaction
            .query_row(
                "SELECT focused_work_id, project_cursor, tentative_project_cursor
             FROM work_session_state WHERE project_id = ?1 AND session_id = ?2",
                params![project_id.0, session_id.0],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )?;
        let focused_work_id = focused_work_id
            .map(|value| parse_work_id(&value))
            .transpose()?;
        if confirmed != expected_confirmed_through
            || focused_work_id != expected_focused_work_id
            || pending.is_some()
        {
            return Ok(None);
        }
        let feed = FeedId::Project(project_id.clone());
        let head = feed_head(&transaction, &feed)?;
        if delivered_through < confirmed || delivered_through > head {
            return Err(StoreError::InvalidWork(format!(
                "work delivery cursor {delivered_through} must be within [{confirmed}, {head}]"
            )));
        }
        if delivered_through > confirmed {
            let expected_count = usize::try_from(delivered_through - confirmed).map_err(|_| {
                StoreError::InvalidWork("work delivery interval size overflowed".into())
            })?;
            if delivered_entries.len() != expected_count
                || delivered_entries.iter().enumerate().any(|(offset, entry)| {
                    entry.position.feed != feed
                        || i64::try_from(offset)
                            .ok()
                            .is_none_or(|offset| entry.position.position != confirmed + offset + 1)
                })
            {
                return Err(StoreError::InvalidWork(
                    "work delivery payload does not bind the exact dense interval".into(),
                ));
            }
            let (feed_kind, feed_id) = feed_parts(&feed);
            let stored_entries = transaction
                .prepare(
                    "SELECT position, object_kind, object_id
                 FROM work_feed_entries
                 WHERE feed_kind = ?1 AND feed_id = ?2
                   AND position > ?3 AND position <= ?4
                 ORDER BY position",
                )?
                .query_map(
                    params![feed_kind, feed_id, confirmed, delivered_through],
                    |row| {
                        Ok((
                            row.get::<_, i64>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                        ))
                    },
                )?
                .collect::<Result<Vec<_>, _>>()?;
            let stored_matches = stored_entries.len() == expected_count
                && stored_entries.iter().zip(delivered_entries).all(
                    |((position, object_kind, object_id), delivered)| {
                        *position == delivered.position.position
                            && object_kind == &delivered.object_kind
                            && object_id == delivered.object_id.as_str()
                    },
                );
            if !stored_matches {
                return Err(StoreError::InvalidWorkProjection(format!(
                    "work delivery interval ({confirmed}, {delivered_through}] is not dense"
                )));
            }
        } else if !delivered_entries.is_empty() {
            return Err(StoreError::InvalidWork(
                "an empty work delivery interval cannot bind feed entries".into(),
            ));
        }
        let new_delivery_token = uuid::Uuid::new_v4().to_string();
        let tentative = (delivered_through > confirmed).then_some(delivered_through);
        let tentative_delivery_token = tentative.map(|_| new_delivery_token);
        let changed = transaction.execute(
            "UPDATE work_session_state SET
                 tentative_project_cursor = ?3,
                 tentative_delivery_token = ?4,
                 tentative_delivery_payload = ?5,
                 updated_at_ms = ?6
             WHERE project_id = ?1 AND session_id = ?2
               AND project_cursor = ?7
               AND tentative_project_cursor IS NULL
               AND focused_work_id IS ?8",
            params![
                project_id.0,
                session_id.0,
                tentative,
                tentative_delivery_token.as_deref(),
                tentative.map(|_| delivery_payload),
                now.timestamp_millis(),
                expected_confirmed_through,
                expected_focused_work_id.map(|work_id| work_id.0.to_string())
            ],
        )?;
        if changed != 1 {
            return Ok(None);
        }
        let staged = WorkSessionState {
            project_id: project_id.clone(),
            session_id: session_id.clone(),
            focused_work_id,
            project_cursor: confirmed,
            tentative_project_cursor: tentative,
            tentative_delivery_token,
            updated_at: now,
        };
        transaction.commit()?;
        Ok(Some(staged))
    }

    /// Loads the exact frozen agent page bound to a pending delivery.
    pub(crate) fn staged_work_session_delivery_payload(
        &self,
        project_id: &crate::domain::ProjectId,
        session_id: &SessionId,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        let row = self
            .connection
            .query_row(
                "SELECT tentative_delivery_payload
                 FROM work_session_state
                 WHERE project_id = ?1 AND session_id = ?2",
                params![project_id.0, session_id.0],
                |row| row.get::<_, Option<Vec<u8>>>(0),
            )
            .optional()?;
        Ok(row.flatten())
    }

    /// Acknowledges the exact staged delivery using compare-and-swap semantics.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the acknowledgement is stale, was never
    /// staged, or cannot be persisted.
    pub fn acknowledge_work_session_delivery(
        &mut self,
        project_id: &crate::domain::ProjectId,
        session_id: &SessionId,
        through: i64,
        delivery_token: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<WorkSessionState, StoreError> {
        if through < 0 {
            return Err(StoreError::InvalidWork(
                crate::storage::refusal_labels::NEGATIVE_ACK_CURSOR.into(),
            ));
        }
        let transaction = self.begin_work_mutation()?;
        let changed = transaction.execute(
            "UPDATE work_session_state SET
                 project_cursor = ?3,
                 tentative_project_cursor = NULL,
                 tentative_delivery_token = NULL,
                 tentative_delivery_payload = NULL,
                 updated_at_ms = ?5
             WHERE project_id = ?1 AND session_id = ?2
               AND tentative_project_cursor = ?3
               AND tentative_delivery_token = ?4",
            params![
                project_id.0,
                session_id.0,
                through,
                delivery_token,
                now.timestamp_millis()
            ],
        )?;
        transaction.commit()?;
        let state = self.work_session_state(project_id, session_id, now)?;
        if changed == 0 {
            if state.project_cursor == through {
                return Ok(state);
            }
            return Err(StoreError::InvalidWork(
                "work delivery acknowledgement does not match the pending page; explicit-ACK hosts: serialize this session's recovery against other advancing calls and focus changes: run engram work core next --sections focus without acknowledgement, read session.confirmed_project_cursor, then run engram work core next --sections changes --acknowledge-through <confirmed_project_cursor> without a token (a no-op ACK of the confirmed cursor) to replay pending changes; acknowledge the returned delivered_through and delivery_token after delivering that page. Warning: changes without acknowledge_through implicitly acknowledge the pending page"
                    .into(),
            ));
        }
        Ok(state)
    }

    /// Confirms the page staged for this session, if one is still pending,
    /// in one statement. `next` without an explicit acknowledgement counts
    /// the page its session's previous call returned as delivered. Another
    /// process using the same session may confirm that page, and pages after
    /// it, at any moment. Confirming whatever is pending in one statement
    /// leaves no gap in which a page read as pending is confirmed past.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the session row cannot be updated.
    pub(crate) fn confirm_pending_work_session_delivery(
        &mut self,
        project_id: &crate::domain::ProjectId,
        session_id: &SessionId,
        now: DateTime<Utc>,
    ) -> Result<(), StoreError> {
        let transaction = self.begin_work_mutation()?;
        transaction.execute(
            "UPDATE work_session_state SET
                 project_cursor = tentative_project_cursor,
                 tentative_project_cursor = NULL,
                 tentative_delivery_token = NULL,
                 tentative_delivery_payload = NULL,
                 updated_at_ms = ?3
             WHERE project_id = ?1 AND session_id = ?2
               AND tentative_project_cursor IS NOT NULL",
            params![project_id.0, session_id.0, now.timestamp_millis()],
        )?;
        transaction.commit()?;
        Ok(())
    }

    /// Lists direct children in stable creation order.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when a child projection cannot be decoded.
    pub fn work_children(&self, work_id: WorkId) -> Result<Vec<WorkItem>, StoreError> {
        load_work_items_query(
            &self.connection,
            "SELECT item_json FROM work_items
             WHERE parent_id = ?1 ORDER BY created_at_ms, work_id",
            work_id,
        )
    }

    /// Current advisory waiver membership for the parent's execution, including
    /// terminal parents whose execution is no longer active. No proof replay.
    pub(crate) fn work_child_waivers_in_scope(
        &self,
        parent: &WorkItem,
        run: Option<&WorkRun>,
        scope: Option<&super::RootReadScope<'_>>,
    ) -> Result<HashSet<WorkId>, StoreError> {
        if let Some(scope) = scope {
            scope.check_connection(&self.connection)?;
        }
        let execution = if let Some(run) = run {
            if run.work_id != parent.work_id {
                return Err(StoreError::InvalidWorkProjection(
                    "child summary run does not belong to its parent".into(),
                ));
            }
            Some(match scope {
                Some(scope) => scope.retained(run.root_execution_id)?,
                None => std::rc::Rc::new(load_retained_root_execution(
                    &self.connection,
                    run.root_execution_id,
                )?),
            })
        } else {
            match scope {
                Some(scope) => scope.active_optional(parent.root_id)?,
                None => active_root_execution_optional(&self.connection, parent.root_id)?
                    .map(std::rc::Rc::new),
            }
        };
        let Some(execution) = execution else {
            return Ok(HashSet::new());
        };
        if execution.root_id != parent.root_id || execution.project_id != parent.project_id {
            return Err(StoreError::InvalidWorkProjection(
                "child summary execution does not belong to its parent root/project".into(),
            ));
        }
        current_required_child_waivers(&self.connection, parent.work_id, &execution)
    }

    /// Lists explicit prerequisites in stable id order.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when a prerequisite projection cannot be decoded.
    pub fn work_prerequisites(&self, work_id: WorkId) -> Result<Vec<WorkItem>, StoreError> {
        load_work_items_query(
            &self.connection,
            "SELECT prerequisite.item_json
             FROM work_prerequisites edge
             JOIN work_items prerequisite ON prerequisite.work_id = edge.prerequisite_id
             WHERE edge.work_id = ?1 ORDER BY prerequisite.work_id",
            work_id,
        )
    }

    pub(crate) fn work_prerequisites_with_state(
        &self,
        work_id: WorkId,
        limit: usize,
    ) -> Result<WorkPrerequisitePage, StoreError> {
        self.work_read_snapshot(|store| {
            bounded_prerequisite_projection_rows(&store.connection, work_id, limit)
        })
    }

    /// Returns the projected claim for the active run, or the latest
    /// historical run after a terminal transition clears the active run.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when work or claim projections are invalid.
    pub fn current_work_claim(&self, work_id: WorkId) -> Result<Option<WorkClaim>, StoreError> {
        let item = load_work_item(&self.connection, work_id)?;
        self.current_work_claim_for_item(&item)
    }

    pub(crate) fn current_work_claim_for_item(
        &self,
        item: &WorkItem,
    ) -> Result<Option<WorkClaim>, StoreError> {
        item.active_run_id
            .or(self.latest_work_run(item.work_id)?.map(|run| run.run_id))
            .map(|run_id| load_work_claim_optional(&self.connection, run_id))
            .transpose()
            .map(Option::flatten)
    }

    /// Lists the work this session holds under a live claim, with each claim's
    /// expiry, from the claim projection alone.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when a stored work id is invalid.
    pub fn work_held_by(
        &self,
        holder: &SessionId,
        now: DateTime<Utc>,
    ) -> Result<Vec<(WorkId, DateTime<Utc>)>, StoreError> {
        let mut statement = self.connection.prepare(
            "SELECT work_id, expires_at_ms FROM work_claims
             WHERE holder_session_id = ?1 AND state = 'active' AND expires_at_ms > ?2
             ORDER BY expires_at_ms, work_id",
        )?;
        let rows = statement.query_map(params![holder.0, now.timestamp_millis()], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?;
        let mut held = Vec::new();
        for row in rows {
            let (work_id, expires_at_ms) = row?;
            let work_id = uuid::Uuid::parse_str(&work_id).map(WorkId).map_err(|_| {
                StoreError::InvalidWorkProjection(format!("claim has invalid work id {work_id}"))
            })?;
            let expires_at =
                DateTime::<Utc>::from_timestamp_millis(expires_at_ms).ok_or_else(|| {
                    StoreError::InvalidWorkProjection("claim has an invalid expiry".into())
                })?;
            held.push((work_id, expires_at));
        }
        Ok(held)
    }

    /// The project's work this session holds under a live claim, by work id
    /// and short ref, in short-ref order, from the claim and item projections
    /// alone.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when a stored work id is invalid.
    pub fn work_held_refs_in_project(
        &self,
        project_id: &crate::domain::ProjectId,
        holder: &SessionId,
        now: DateTime<Utc>,
    ) -> Result<Vec<(WorkId, String)>, StoreError> {
        let mut statement = self.connection.prepare(
            "SELECT claim.work_id, item.short_ref FROM work_claims claim
             JOIN work_items item ON item.work_id = claim.work_id
             WHERE item.project_id = ?1 AND claim.holder_session_id = ?2
               AND claim.state = 'active' AND claim.expires_at_ms > ?3
             ORDER BY item.short_ref, claim.work_id",
        )?;
        let rows = statement.query_map(
            params![project_id.0, holder.0, now.timestamp_millis()],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )?;
        let mut held = Vec::new();
        for row in rows {
            let (work_id, short_ref) = row?;
            let work_id = uuid::Uuid::parse_str(&work_id).map(WorkId).map_err(|_| {
                StoreError::InvalidWorkProjection(format!("claim has invalid work id {work_id}"))
            })?;
            held.push((work_id, short_ref));
        }
        Ok(held)
    }

    /// The short ref of open work whose current claim is still recorded as
    /// this session's, but whose expiry has passed: the session's own lapsed
    /// claim, for a read reminder. It prefers the session's focused item, then
    /// the latest expiry, then work id. A released, ended, taken-over or
    /// terminal claim never counts, and nothing here renews or reclaims.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the claim or item projection is invalid.
    pub(crate) fn own_lapsed_claim_ref(
        &self,
        project_id: &crate::domain::ProjectId,
        holder: &SessionId,
        now: DateTime<Utc>,
    ) -> Result<Option<String>, StoreError> {
        self.work_read_snapshot(|store| {
            let mut statement = store.connection.prepare(
                "SELECT claim.work_id FROM work_claims claim
                 JOIN work_items item ON item.work_id = claim.work_id
                     AND item.active_run_id = claim.run_id
                 WHERE claim.holder_session_id = ?2 AND claim.state = 'active'
                   AND claim.expires_at_ms <= ?3
                   AND item.project_id = ?1 AND item.lifecycle = 'open'
                 ORDER BY claim.work_id IS (SELECT state.focused_work_id
                     FROM work_session_state state
                     WHERE state.project_id = ?1 AND state.session_id = ?2) DESC,
                   claim.expires_at_ms DESC, claim.work_id
                 LIMIT 8",
            )?;
            let candidates = statement
                .query_map(
                    params![project_id.0, holder.0, now.timestamp_millis()],
                    |row| row.get::<_, String>(0),
                )?
                .collect::<Result<Vec<_>, _>>()?;
            for work_id in candidates {
                let work_id = super::query::parse_work_id(&work_id)?;
                let item = super::query::load_work_item(&store.connection, work_id)?;
                let claim = item
                    .active_run_id
                    .map(|run| super::query::load_work_claim_optional(&store.connection, run))
                    .transpose()?
                    .flatten();
                // The canonical rows decide; the millisecond projection only
                // narrows the candidates.
                if item.project_id == *project_id
                    && item.lifecycle == crate::domain::WorkLifecycle::Open
                    && claim.is_some_and(|claim| {
                        claim.holder == *holder
                            && claim.state == crate::domain::WorkClaimState::Active
                            && claim.expires_at <= now
                    })
                {
                    return Ok(Some(item.short_ref));
                }
            }
            Ok(None)
        })
    }

    /// Every live claim this session holds on the project's work, each with
    /// the time the session acquired it: the claim event, or the accepted
    /// handoff that gave it the claim. A renewal keeps that time. Rows come in
    /// work id order; callers choose their own.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when a stored claim or its events are invalid,
    /// including a live claim with no event that gave it to this session.
    pub fn work_claims_held_in_project(
        &self,
        project_id: &crate::domain::ProjectId,
        holder: &SessionId,
        now: DateTime<Utc>,
    ) -> Result<Vec<(WorkClaim, DateTime<Utc>)>, StoreError> {
        // The claims are selected by holder, then reloaded: one commit, so a
        // handoff accepted in between cannot list the recipient's claim.
        on_one_snapshot(&self.connection, |connection| {
            let run_ids = {
                let mut statement = connection.prepare(
                    "SELECT claim.run_id FROM work_claims claim
                     JOIN work_items item ON item.work_id = claim.work_id
                     WHERE item.project_id = ?1 AND claim.holder_session_id = ?2
                       AND claim.state = 'active' AND claim.expires_at_ms > ?3
                     ORDER BY claim.work_id",
                )?;
                statement
                    .query_map(
                        params![project_id.0, holder.0, now.timestamp_millis()],
                        |row| row.get::<_, String>(0),
                    )?
                    .collect::<Result<Vec<_>, _>>()?
            };
            let mut held = Vec::with_capacity(run_ids.len());
            for run_id in run_ids {
                let claim = load_work_claim_optional(connection, parse_work_run_id(&run_id)?)?
                    .ok_or_else(|| {
                        StoreError::InvalidWorkProjection(format!("claim of run {run_id} vanished"))
                    })?;
                let acquired_at = claim_acquired_at_on(connection, &claim)?;
                held.push((claim, acquired_at));
            }
            Ok(held)
        })
    }

    /// Lists every live project claim needed to render compact catalog rows.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when a projected work id or expiry is invalid.
    pub fn live_work_claims(
        &self,
        project_id: &crate::domain::ProjectId,
        now: DateTime<Utc>,
    ) -> Result<Vec<(WorkId, SessionId, DateTime<Utc>)>, StoreError> {
        let mut statement = self.connection.prepare(
            "SELECT claim.work_id, claim.holder_session_id, claim.expires_at_ms
             FROM work_claims claim
             JOIN work_items item ON item.work_id = claim.work_id
             WHERE item.project_id = ?1
               AND claim.state = 'active' AND claim.expires_at_ms > ?2
             ORDER BY claim.work_id",
        )?;
        let rows = statement.query_map(
            params![project_id.0.as_str(), now.timestamp_millis()],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            },
        )?;
        let mut claims = Vec::new();
        for row in rows {
            let (work_id, holder, expires_at_ms) = row?;
            let work_id = uuid::Uuid::parse_str(&work_id).map(WorkId).map_err(|_| {
                StoreError::InvalidWorkProjection(format!("claim has invalid work id {work_id}"))
            })?;
            let expires_at =
                DateTime::<Utc>::from_timestamp_millis(expires_at_ms).ok_or_else(|| {
                    StoreError::InvalidWorkProjection("claim has an invalid expiry".into())
                })?;
            claims.push((work_id, SessionId(holder), expires_at));
        }
        Ok(claims)
    }

    /// Reports whether taking the current run from another prior holder needs
    /// an attributed claim-recovery waiver.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the work, run, claim, or root projection is
    /// invalid.
    pub fn work_claim_recovery_required(
        &self,
        work_id: WorkId,
        claimant: &SessionId,
    ) -> Result<bool, StoreError> {
        on_one_snapshot(&self.connection, |_| {
            let item = load_work_item(&self.connection, work_id)?;
            let claim = self.current_work_claim_for_item(&item)?;
            self.work_claim_recovery_required_for_item(&item, claim.as_ref(), claimant)
        })
    }

    pub(crate) fn work_claim_recovery_required_for_item(
        &self,
        item: &WorkItem,
        claim: Option<&WorkClaim>,
        claimant: &SessionId,
    ) -> Result<bool, StoreError> {
        self.work_claim_recovery_required_in_scope(item, claim, claimant, None)
    }

    pub(crate) fn work_claim_recovery_required_in_scope(
        &self,
        item: &WorkItem,
        claim: Option<&WorkClaim>,
        claimant: &SessionId,
        scope: Option<&super::RootReadScope<'_>>,
    ) -> Result<bool, StoreError> {
        if let Some(scope) = scope {
            scope.check_connection(&self.connection)?;
        }
        if claim.is_none_or(|claim| claim.holder == *claimant) {
            return Ok(false);
        }
        let Some(run_id) = item.active_run_id else {
            return Ok(false);
        };
        let run = load_work_run(&self.connection, run_id)?;
        let execution = match scope {
            Some(scope) => scope.current(run.root_execution_id)?,
            None => std::rc::Rc::new(load_root_execution(
                &self.connection,
                run.root_execution_id,
            )?),
        };
        Ok(claim.is_some_and(|claim| {
            claim.run_id == run_id
                && claim.holder != *claimant
                && !root_participant_is_accounted(&execution, &claim.holder)
        }))
    }
}

/// When `claim`'s holder acquired it: the newest claim or accepted-handoff
/// event of the item that carries this claim at its current fence and gives
/// it to that holder. Only such an event changes a live claim's id and fence,
/// so it is the acquisition. Renewals and the holder's revisions keep the
/// fence and are not acquisitions, so they never move the time.
///
/// The read goes newest first through the item's event index and stops at
/// the acquisition, so it reads each event recorded since this holder
/// acquired the claim, one canonical body at a time: the cost follows the
/// claim's own life, not the item's history before it.
fn claim_acquired_at_on(
    connection: &Connection,
    claim: &WorkClaim,
) -> Result<DateTime<Utc>, StoreError> {
    let stored: Option<String> = connection
        .query_row(
            "SELECT entry.object_id FROM work_feed_entries entry
             JOIN objects object ON object.object_id = entry.object_id
             WHERE entry.feed_kind = 'project' AND entry.object_kind = 'work_event'
               AND entry.work_id = ?1 AND object.object_kind = 'work_event'
               AND json_extract(object.canonical_json, '$.claim.claim_id') = ?2
               AND json_extract(object.canonical_json, '$.claim.fence') = ?3
               AND json_extract(object.canonical_json, '$.transition.kind')
                   IN ('claimed', 'handed_off')
             ORDER BY entry.position DESC LIMIT 1",
            params![
                claim.work_id.0.to_string(),
                claim.claim_id.0.to_string(),
                claim.fence
            ],
            |row| row.get(0),
        )
        .optional()?;
    let missing = || {
        StoreError::InvalidWorkProjection(format!(
            "live claim {} has no event that gave it to its holder",
            claim.claim_id.0
        ))
    };
    let hash = stored.ok_or_else(missing)?;
    let hash = ObjectId::from_stored(hash.clone()).ok_or(StoreError::InvalidStoredKey(hash))?;
    let event: WorkEvent = load_typed_work_object(connection, &hash, "work_event")?;
    let acquired = event.work_id == claim.work_id
        && match &event.transition {
            WorkTransition::Claimed { claim: taken, .. } => {
                taken.claim_id == claim.claim_id
                    && taken.fence == claim.fence
                    && taken.holder == claim.holder
            }
            WorkTransition::HandedOff {
                claim_id,
                to,
                fence,
                ..
            } => *claim_id == claim.claim_id && *fence == claim.fence && *to == claim.holder,
            _ => false,
        };
    if acquired {
        Ok(event.created_at)
    } else {
        Err(missing())
    }
}
