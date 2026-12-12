//! Admitted shared-planning disposal reconciliation without rewriting native
//! terminal history, revisions, waivers, or completion proofs.

use std::collections::{BTreeMap, HashMap, HashSet};

use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};

use super::super::query;
use super::baseline::TaskSyncImportPlanning;
use super::folder::IMPORT_PLANNING_KIND;
use crate::storage::{SqliteStore, StoreError};
use crate::task_sync::{TaskDocument, folder_plan};
use crate::{
    ActorContext, CanonicalObject, ObjectId, ProjectId, RestoredRecord, WorkEvent, WorkId,
    WorkItem, WorkLifecycle, WorkTransition,
};

pub(crate) const SHARED_DISPOSAL_ADMISSION_KIND: &str = "task_sync_shared_disposal_admission";

/// Canonical durable proof that a task-sync folder import explicitly admitted
/// a shared-planning disposal reconciliation for an already-disposed local task.
///
/// The task's native `Disposed` event, `work_items` row, and `revision` stay
/// unchanged. Only the import path writes this record; ordinary baseline
/// appends never grant shared-disposal admission.
#[derive(Clone, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct TaskSyncSharedDisposalAdmission {
    pub project_id: ProjectId,
    pub work_id: WorkId,
    pub planning_record_id: ObjectId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_admission_id: Option<ObjectId>,
    pub native_work_revision: i64,
    pub native_disposal_record_id: ObjectId,
    pub native_lifecycle: WorkLifecycle,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_superseded_by: Option<WorkId>,
    pub from_lifecycle: WorkLifecycle,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_superseded_by: Option<WorkId>,
    pub lifecycle: WorkLifecycle,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub superseded_by: Option<WorkId>,
    pub disposal_reason: String,
    pub actor: ActorContext,
    pub admitted_at: DateTime<Utc>,
}

/// Active admitted shared disposal used by capture, comparison, re-export, and
/// exchange-graph edge lookup.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(in crate::storage::work::task_sync) struct EffectiveSharedDisposal {
    pub admission_id: ObjectId,
    pub native_work_revision: i64,
    pub native_disposal_record_id: ObjectId,
    pub native_lifecycle: WorkLifecycle,
    pub native_superseded_by: Option<WorkId>,
    pub lifecycle: WorkLifecycle,
    pub superseded_by: Option<WorkId>,
    pub disposal_reason: String,
}

/// Effective prior disposal captured immediately before the baseline write so
/// admission chaining never depends on reading the replaced baseline row.
#[derive(Clone, Debug)]
pub(in crate::storage::work::task_sync) struct PriorDisposalBasis {
    pub previous_admission_id: Option<ObjectId>,
    pub native_work_revision: i64,
    pub native_disposal_record_id: ObjectId,
    pub native_lifecycle: WorkLifecycle,
    pub native_superseded_by: Option<WorkId>,
    pub from_lifecycle: WorkLifecycle,
    pub from_superseded_by: Option<WorkId>,
    pub from_disposal_reason: Option<String>,
}

/// Exact row stored in the rebuildable keyed head table
/// `work_task_sync_shared_disposals`.
#[derive(Clone, Debug, Eq, PartialEq)]
struct ProjectedSharedDisposal {
    admission_id: String,
    admission_position: i64,
    planning_record_id: String,
    planning_position: i64,
    native_work_revision: i64,
    native_disposal_record_id: String,
    native_lifecycle: String,
    native_superseded_by: Option<String>,
    lifecycle: String,
    superseded_by: Option<String>,
    disposal_reason: String,
}

impl ProjectedSharedDisposal {
    fn from_admission(
        admission_id: &ObjectId,
        admission_position: i64,
        planning_position: i64,
        admission: &TaskSyncSharedDisposalAdmission,
    ) -> Result<Self, StoreError> {
        Ok(Self {
            admission_id: admission_id.to_string(),
            admission_position,
            planning_record_id: admission.planning_record_id.to_string(),
            planning_position,
            native_work_revision: admission.native_work_revision,
            native_disposal_record_id: admission.native_disposal_record_id.to_string(),
            native_lifecycle: encode_disposed_lifecycle(admission.native_lifecycle)?.into(),
            native_superseded_by: admission.native_superseded_by.map(|id| id.0.to_string()),
            lifecycle: encode_disposed_lifecycle(admission.lifecycle)?.into(),
            superseded_by: admission.superseded_by.map(|id| id.0.to_string()),
            disposal_reason: admission.disposal_reason.clone(),
        })
    }
}

fn invalid(reason: impl Into<String>) -> StoreError {
    StoreError::InvalidWorkProjection(reason.into())
}

fn encode_disposed_lifecycle(lifecycle: WorkLifecycle) -> Result<&'static str, StoreError> {
    match lifecycle {
        WorkLifecycle::Cancelled => Ok("cancelled"),
        WorkLifecycle::Superseded => Ok("superseded"),
        WorkLifecycle::Proposed | WorkLifecycle::Open | WorkLifecycle::Completed => {
            Err(invalid("shared disposal projection lifecycle is invalid"))
        }
    }
}

fn decode_disposed_lifecycle(raw: &str) -> Result<WorkLifecycle, StoreError> {
    match raw {
        "cancelled" => Ok(WorkLifecycle::Cancelled),
        "superseded" => Ok(WorkLifecycle::Superseded),
        _ => Err(invalid("shared disposal projection lifecycle is invalid")),
    }
}

fn decode_optional_work_id(raw: Option<String>) -> Result<Option<WorkId>, StoreError> {
    raw.map(|value| {
        uuid::Uuid::parse_str(&value)
            .map(WorkId)
            .map_err(|_| invalid("shared disposal projection work_id is invalid"))
    })
    .transpose()
}

/// Creates the rebuildable keyed shared-disposal head table and its partial
/// replacement-edge index.
pub(in crate::storage::work) fn create_schema(connection: &Connection) -> Result<(), StoreError> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS work_task_sync_shared_disposals (
             project_id TEXT NOT NULL,
             work_id TEXT NOT NULL,
             admission_id TEXT NOT NULL,
             admission_position INTEGER NOT NULL CHECK(admission_position > 0),
             planning_record_id TEXT NOT NULL,
             planning_position INTEGER NOT NULL CHECK(planning_position > 0),
             native_work_revision INTEGER NOT NULL CHECK(native_work_revision > 0),
             native_disposal_record_id TEXT NOT NULL,
             native_lifecycle TEXT NOT NULL CHECK(native_lifecycle IN ('cancelled', 'superseded')),
             native_superseded_by TEXT,
             lifecycle TEXT NOT NULL CHECK(lifecycle IN ('cancelled', 'superseded')),
             superseded_by TEXT,
             disposal_reason TEXT NOT NULL,
             PRIMARY KEY (project_id, work_id)
         ) STRICT, WITHOUT ROWID;
         CREATE INDEX IF NOT EXISTS work_task_sync_shared_disposals_replacement
             ON work_task_sync_shared_disposals (project_id, superseded_by, work_id)
             WHERE lifecycle = 'superseded' AND superseded_by IS NOT NULL;",
    )?;
    Ok(())
}

fn is_disposed_pair(
    lifecycle: WorkLifecycle,
    superseded_by: Option<WorkId>,
    work_id: WorkId,
) -> bool {
    match lifecycle {
        WorkLifecycle::Cancelled => superseded_by.is_none(),
        WorkLifecycle::Superseded => superseded_by.is_some_and(|target| target != work_id),
        WorkLifecycle::Proposed | WorkLifecycle::Open | WorkLifecycle::Completed => false,
    }
}

/// Whether transitioning a shared disposal from `(from_lifecycle, from_superseded_by)`
/// to `(to_lifecycle, to_superseded_by)` is permitted under the monotonic
/// reconciliation rules.
pub(crate) fn is_monotonic_disposal_transition(
    from_lifecycle: WorkLifecycle,
    from_superseded_by: Option<WorkId>,
    to_lifecycle: WorkLifecycle,
    to_superseded_by: Option<WorkId>,
    work_id: WorkId,
) -> bool {
    if !is_disposed_pair(from_lifecycle, from_superseded_by, work_id)
        || !is_disposed_pair(to_lifecycle, to_superseded_by, work_id)
    {
        return false;
    }
    match (from_lifecycle, to_lifecycle) {
        (WorkLifecycle::Cancelled, WorkLifecycle::Cancelled) => true,
        (WorkLifecycle::Superseded, WorkLifecycle::Superseded) => {
            from_superseded_by == to_superseded_by
        }
        (WorkLifecycle::Cancelled, WorkLifecycle::Superseded) => {
            to_superseded_by.is_some_and(|target| target != work_id)
        }
        (WorkLifecycle::Superseded, WorkLifecycle::Cancelled)
        | (WorkLifecycle::Proposed | WorkLifecycle::Open | WorkLifecycle::Completed, _)
        | (_, WorkLifecycle::Proposed | WorkLifecycle::Open | WorkLifecycle::Completed) => false,
    }
}

impl TaskSyncSharedDisposalAdmission {
    pub(crate) fn validate_shape(&self) -> Result<(), StoreError> {
        if self.native_work_revision < 1 {
            return Err(invalid(
                "shared disposal admission has an invalid native work revision",
            ));
        }
        if self.disposal_reason.trim().is_empty() {
            return Err(invalid("shared disposal admission has an empty reason"));
        }
        if !is_disposed_pair(
            self.native_lifecycle,
            self.native_superseded_by,
            self.work_id,
        ) || !is_disposed_pair(self.from_lifecycle, self.from_superseded_by, self.work_id)
            || !is_disposed_pair(self.lifecycle, self.superseded_by, self.work_id)
        {
            return Err(invalid(
                "shared disposal admission names a non-disposed or self-referential state",
            ));
        }
        if self.previous_admission_id.is_none()
            && (self.from_lifecycle != self.native_lifecycle
                || self.from_superseded_by != self.native_superseded_by)
        {
            return Err(invalid(
                "initial shared disposal admission must transition from the native disposal",
            ));
        }
        if !is_monotonic_disposal_transition(
            self.native_lifecycle,
            self.native_superseded_by,
            self.from_lifecycle,
            self.from_superseded_by,
            self.work_id,
        ) || !is_monotonic_disposal_transition(
            self.from_lifecycle,
            self.from_superseded_by,
            self.lifecycle,
            self.superseded_by,
            self.work_id,
        ) {
            return Err(invalid(
                "shared disposal admission violates monotonic disposal reconciliation",
            ));
        }
        Ok(())
    }
}

/// Extracts the newest terminal disposal summary from a canonical
/// `RestoredRecord` for storage in rebuildable `work_restored_records`.
pub(in crate::storage) fn restored_disposal_summary(
    record: &RestoredRecord,
) -> (Option<&'static str>, Option<String>, Option<String>) {
    let Some(event) = record.history.events.iter().rev().find(|event| {
        event.kind == "disposed"
            && matches!(
                event.lifecycle,
                Some(WorkLifecycle::Cancelled | WorkLifecycle::Superseded)
            )
    }) else {
        return (None, None, None);
    };
    let lifecycle = match event.lifecycle {
        Some(WorkLifecycle::Cancelled) => Some("cancelled"),
        Some(WorkLifecycle::Superseded) => Some("superseded"),
        Some(WorkLifecycle::Proposed | WorkLifecycle::Open | WorkLifecycle::Completed) | None => {
            None
        }
    };
    let superseded_by = event.related_work_id.map(|id| id.0.to_string());
    let reason = event.reason.clone().or_else(|| {
        record.history.events.iter().rev().find_map(|candidate| {
            (candidate.kind == "disposed"
                && candidate.lifecycle == event.lifecycle
                && candidate.related_work_id == event.related_work_id)
                .then(|| candidate.reason.clone())
                .flatten()
        })
    });
    (lifecycle, superseded_by, reason)
}

#[derive(Deserialize)]
struct PlanningRecordedAt {
    created_at: DateTime<Utc>,
}

struct ContiguousAdmissionBatch {
    project_id: String,
    planning_record_id: ObjectId,
    planning_pos: i64,
    admitted_at: DateTime<Utc>,
    last_pos: i64,
    valid: bool,
    seen_work_ids: HashSet<WorkId>,
}

/// Forward-pass batch tracker shared by projection derivation and doctor feed
/// verification so a batch of N admissions decodes its cited planning metadata
/// at most once and validates contiguity, per-task uniqueness, and cross-batch
/// predecessor validity in O(1) per admission.
#[derive(Default)]
pub(in crate::storage::work) struct SharedDisposalBatchTracker {
    active_batch: Option<ContiguousAdmissionBatch>,
    task_heads: HashMap<(String, WorkId), (i64, bool)>,
}

impl SharedDisposalBatchTracker {
    fn validate_and_advance_with_planning(
        &mut self,
        connection: &Connection,
        project_id: &str,
        planning_record_id: &ObjectId,
        admission_pos: i64,
        work_id: WorkId,
        admitted_at: DateTime<Utc>,
    ) -> Result<i64, StoreError> {
        if let Some(batch) = self.active_batch.as_mut()
            && batch.project_id == project_id
            && batch.planning_record_id == *planning_record_id
            && batch.last_pos + 1 == admission_pos
        {
            batch.last_pos = admission_pos;
            if !batch.valid
                || batch.admitted_at != admitted_at
                || !batch.seen_work_ids.insert(work_id)
            {
                batch.valid = false;
                return Err(invalid(
                    "shared disposal admission follows an invalid or duplicate admission in its planning batch",
                ));
            }
            return Ok(batch.planning_pos);
        }
        let planning_pos = load_planning_position_only(connection, project_id, planning_record_id)?;
        if planning_pos >= admission_pos {
            self.invalidate_position(project_id, admission_pos);
            return Err(invalid(
                "shared disposal admission does not follow its cited planning record",
            ));
        }
        if admission_pos != planning_pos + 1 {
            self.invalidate_position(project_id, admission_pos);
            return Err(invalid(
                "shared disposal admission is separated from its planning record by another feed entry",
            ));
        }
        let (_, planning_created_at) =
            load_planning_position_and_time(connection, project_id, planning_record_id)?;
        if planning_created_at != admitted_at {
            self.invalidate_position(project_id, admission_pos);
            return Err(invalid(
                "shared disposal admission timestamp disagrees with its cited planning record",
            ));
        }
        let mut seen_work_ids = HashSet::new();
        seen_work_ids.insert(work_id);
        self.active_batch = Some(ContiguousAdmissionBatch {
            project_id: project_id.to_owned(),
            planning_record_id: planning_record_id.clone(),
            planning_pos,
            admitted_at,
            last_pos: admission_pos,
            valid: true,
            seen_work_ids,
        });
        Ok(planning_pos)
    }

    pub(in crate::storage::work) fn invalidate_position(
        &mut self,
        project_id: &str,
        position: i64,
    ) {
        if let Some(batch) = self.active_batch.as_mut()
            && batch.project_id == project_id
            && (batch.last_pos == position || batch.last_pos + 1 == position)
        {
            batch.valid = false;
            batch.last_pos = position;
        }
    }

    pub(in crate::storage::work) fn record_task_verdict(
        &mut self,
        project_id: &str,
        work_id: WorkId,
        position: i64,
        valid: bool,
    ) {
        self.task_heads
            .insert((project_id.to_owned(), work_id), (position, valid));
    }

    pub(in crate::storage::work) fn record_raw_invalid_work(
        &mut self,
        project_id: &str,
        raw_work_id: Option<&str>,
        position: i64,
    ) {
        if let Some(raw) = raw_work_id
            && let Ok(parsed) = uuid::Uuid::parse_str(raw)
        {
            self.record_task_verdict(project_id, WorkId(parsed), position, false);
        }
    }

    fn prior_task_head_verified(&self, project_id: &str, work_id: WorkId, prev_pos: i64) -> bool {
        self.task_heads
            .get(&(project_id.to_owned(), work_id))
            .is_some_and(|&(pos, valid)| pos == prev_pos && valid)
    }
}

fn load_planning_position_only(
    connection: &Connection,
    project_id: &str,
    planning_record_id: &ObjectId,
) -> Result<i64, StoreError> {
    connection
        .prepare_cached(
            "SELECT position FROM work_feed_entries
             WHERE feed_kind = 'project'
               AND feed_id = ?1
               AND object_id = ?2
               AND object_kind = ?3",
        )?
        .query_row(
            params![
                project_id,
                planning_record_id.as_str(),
                IMPORT_PLANNING_KIND
            ],
            |row| row.get(0),
        )
        .optional()?
        .ok_or_else(|| {
            invalid("shared disposal admission names a missing task-sync planning record")
        })
}

fn load_planning_position_and_time(
    connection: &Connection,
    project_id: &str,
    planning_record_id: &ObjectId,
) -> Result<(i64, DateTime<Utc>), StoreError> {
    let planning_row: Option<(i64, Vec<u8>)> = connection
        .prepare_cached(
            "SELECT entry.position, obj.canonical_json
             FROM work_feed_entries AS entry
             JOIN objects AS obj ON obj.object_id = entry.object_id
             WHERE entry.feed_kind = 'project'
               AND entry.feed_id = ?1
               AND entry.object_id = ?2
               AND entry.object_kind = ?3
               AND obj.object_kind = ?3",
        )?
        .query_row(
            params![
                project_id,
                planning_record_id.as_str(),
                IMPORT_PLANNING_KIND
            ],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let (planning_pos, planning_object_bytes) = planning_row.ok_or_else(|| {
        invalid("shared disposal admission names a missing task-sync planning record")
    })?;
    let planning_meta: PlanningRecordedAt = serde_json::from_slice(&planning_object_bytes)
        .map_err(|error| {
            invalid(format!(
                "shared disposal admission planning record is unreadable: {error}"
            ))
        })?;
    Ok((planning_pos, planning_meta.created_at))
}

fn load_projected_row(
    connection: &Connection,
    project_id: &str,
    work_id_str: &str,
) -> Result<Option<ProjectedSharedDisposal>, StoreError> {
    connection
        .prepare_cached(
            "SELECT admission_id, admission_position, planning_record_id, planning_position,
                    native_work_revision, native_disposal_record_id, native_lifecycle,
                    native_superseded_by, lifecycle, superseded_by, disposal_reason
             FROM work_task_sync_shared_disposals
             WHERE project_id = ?1 AND work_id = ?2",
        )?
        .query_row(params![project_id, work_id_str], |row| {
            Ok(ProjectedSharedDisposal {
                admission_id: row.get(0)?,
                admission_position: row.get(1)?,
                planning_record_id: row.get(2)?,
                planning_position: row.get(3)?,
                native_work_revision: row.get(4)?,
                native_disposal_record_id: row.get(5)?,
                native_lifecycle: row.get(6)?,
                native_superseded_by: row.get(7)?,
                lifecycle: row.get(8)?,
                superseded_by: row.get(9)?,
                disposal_reason: row.get(10)?,
            })
        })
        .optional()
        .map_err(Into::into)
}

fn store_projected_row(
    connection: &Connection,
    project_id: &str,
    work_id_str: &str,
    row: &ProjectedSharedDisposal,
) -> Result<(), StoreError> {
    connection.execute(
        "INSERT OR REPLACE INTO work_task_sync_shared_disposals (
             project_id, work_id, admission_id, admission_position,
             planning_record_id, planning_position, native_work_revision,
             native_disposal_record_id, native_lifecycle, native_superseded_by,
             lifecycle, superseded_by, disposal_reason
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
        params![
            project_id,
            work_id_str,
            row.admission_id,
            row.admission_position,
            row.planning_record_id,
            row.planning_position,
            row.native_work_revision,
            row.native_disposal_record_id,
            row.native_lifecycle,
            row.native_superseded_by,
            row.lifecycle,
            row.superseded_by,
            row.disposal_reason,
        ],
    )?;
    Ok(())
}

fn latest_withdrawal_before(
    connection: &Connection,
    project_id: &str,
    work_id_str: &str,
    before_position: i64,
) -> Result<Option<i64>, StoreError> {
    connection
        .prepare_cached(
            "SELECT position
             FROM work_task_sync_planning_members
             INDEXED BY work_task_sync_planning_members_withdrawals
             WHERE project_id = ?1
               AND work_id = ?2
               AND position < ?3
               AND document_json IS NULL
             ORDER BY position DESC
             LIMIT 1",
        )?
        .query_row(params![project_id, work_id_str, before_position], |row| {
            row.get(0)
        })
        .optional()
        .map_err(Into::into)
}

fn has_withdrawal_between(
    connection: &Connection,
    project_id: &str,
    work_id_str: &str,
    after_position: i64,
    before_position: Option<i64>,
) -> Result<bool, StoreError> {
    let found: Option<i64> = match before_position {
        Some(limit) => connection
            .prepare_cached(
                "SELECT position
                 FROM work_task_sync_planning_members
                 INDEXED BY work_task_sync_planning_members_withdrawals
                 WHERE project_id = ?1
                   AND work_id = ?2
                   AND position > ?3
                   AND position < ?4
                   AND document_json IS NULL
                 ORDER BY position ASC
                 LIMIT 1",
            )?
            .query_row(
                params![project_id, work_id_str, after_position, limit],
                |row| row.get(0),
            )
            .optional()?,
        None => connection
            .prepare_cached(
                "SELECT position
                 FROM work_task_sync_planning_members
                 INDEXED BY work_task_sync_planning_members_withdrawals
                 WHERE project_id = ?1
                   AND work_id = ?2
                   AND position > ?3
                   AND document_json IS NULL
                 ORDER BY position ASC
                 LIMIT 1",
            )?
            .query_row(params![project_id, work_id_str, after_position], |row| {
                row.get(0)
            })
            .optional()?,
    };
    Ok(found.is_some())
}

fn latest_admission_id(
    connection: &Connection,
    project: &ProjectId,
    work_id: WorkId,
) -> Result<Option<String>, StoreError> {
    connection
        .prepare_cached(
            "SELECT object_id
             FROM work_feed_entries
             INDEXED BY work_feed_entries_shared_disposal
             WHERE feed_kind = 'project'
               AND feed_id = ?1
               AND object_kind = 'task_sync_shared_disposal_admission'
               AND work_id = ?2
               AND work_id IS NOT NULL
             ORDER BY position DESC
             LIMIT 1",
        )?
        .query_row(params![project.0.as_str(), work_id.0.to_string()], |row| {
            row.get(0)
        })
        .optional()
        .map_err(Into::into)
}

fn previous_admission_in_epoch_before(
    connection: &Connection,
    project: &ProjectId,
    work_id: WorkId,
    epoch_floor_position: i64,
    before_position: i64,
) -> Result<Option<(ObjectId, i64, TaskSyncSharedDisposalAdmission)>, StoreError> {
    let row: Option<(String, i64)> = connection
        .prepare_cached(
            "SELECT object_id, position
             FROM work_feed_entries
             INDEXED BY work_feed_entries_shared_disposal
             WHERE feed_kind = 'project'
               AND feed_id = ?1
               AND object_kind = 'task_sync_shared_disposal_admission'
               AND work_id = ?2
               AND work_id IS NOT NULL
               AND position > ?3
               AND position < ?4
             ORDER BY position DESC
             LIMIT 1",
        )?
        .query_row(
            params![
                project.0.as_str(),
                work_id.0.to_string(),
                epoch_floor_position,
                before_position,
            ],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((stored_id, position)) = row else {
        return Ok(None);
    };
    let id = ObjectId::from_stored(stored_id)
        .ok_or_else(|| invalid("shared disposal admission object id is invalid"))?;
    let admission: TaskSyncSharedDisposalAdmission =
        SqliteStore::get_typed_object_on(connection, &id, SHARED_DISPOSAL_ADMISSION_KIND)?
            .ok_or_else(|| invalid("shared disposal admission object is missing"))?;
    admission.validate_shape()?;
    if admission.project_id != *project || admission.work_id != work_id {
        return Err(invalid(
            "shared disposal admission disagrees with its project feed binding",
        ));
    }
    Ok(Some((id, position, admission)))
}

fn document_matches_triple(
    document: &TaskDocument,
    work_id: WorkId,
    lifecycle: WorkLifecycle,
    superseded_by: Option<WorkId>,
    disposal_reason: &str,
) -> bool {
    document.id == work_id
        && document.lifecycle == lifecycle
        && document.superseded_by == superseded_by
        && document.disposal_reason.as_deref() == Some(disposal_reason)
}

fn document_matches_admission(
    document: &TaskDocument,
    admission: &TaskSyncSharedDisposalAdmission,
) -> bool {
    document_matches_triple(
        document,
        admission.work_id,
        admission.lifecycle,
        admission.superseded_by,
        &admission.disposal_reason,
    )
}

fn verify_planning_member_matches(
    connection: &Connection,
    admission: &TaskSyncSharedDisposalAdmission,
    planning_pos: i64,
) -> Result<(), StoreError> {
    let member_bytes: Option<Vec<u8>> = connection
        .prepare_cached(
            "SELECT document_json FROM work_task_sync_planning_members
             WHERE project_id = ?1
               AND work_id = ?2
               AND position = ?3
               AND record_id = ?4",
        )?
        .query_row(
            params![
                admission.project_id.0.as_str(),
                admission.work_id.0.to_string(),
                planning_pos,
                admission.planning_record_id.as_str(),
            ],
            |row| row.get(0),
        )
        .optional()?
        .flatten();
    let Some(bytes) = member_bytes else {
        return Err(invalid(
            "shared disposal admission planning record does not change this task",
        ));
    };
    let document: TaskDocument = serde_json::from_slice(&bytes).map_err(|error| {
        invalid(format!(
            "shared disposal admission planning document is unreadable: {error}"
        ))
    })?;
    if !document_matches_admission(&document, admission) {
        return Err(invalid(
            "shared disposal admission disagrees with its cited planning document",
        ));
    }
    Ok(())
}

fn verify_active_baseline_matches(
    connection: &Connection,
    project_id: &str,
    work_id: WorkId,
    planning_pos: i64,
    lifecycle: WorkLifecycle,
    superseded_by: Option<WorkId>,
    disposal_reason: &str,
) -> Result<(), StoreError> {
    let row: Option<(i64, Option<Vec<u8>>)> = connection
        .prepare_cached(
            "SELECT position, document
             FROM work_task_sync_baseline
             WHERE project_id = ?1 AND work_id = ?2",
        )?
        .query_row(params![project_id, work_id.0.to_string()], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .optional()?;
    let Some((baseline_pos, Some(baseline_bytes))) = row else {
        return Err(invalid(
            "active shared disposal admission has no matching baseline entry",
        ));
    };
    if baseline_pos < planning_pos {
        return Err(invalid(
            "active shared disposal admission postdates its baseline entry",
        ));
    }
    let baseline_doc: TaskDocument = serde_json::from_slice(&baseline_bytes).map_err(|error| {
        invalid(format!(
            "active baseline document for shared disposal is unreadable: {error}"
        ))
    })?;
    if !document_matches_triple(
        &baseline_doc,
        work_id,
        lifecycle,
        superseded_by,
        disposal_reason,
    ) {
        return Err(invalid(
            "active shared disposal admission disagrees with current task-sync baseline",
        ));
    }
    Ok(())
}

fn validate_native_disposal_record_on(
    connection: &Connection,
    item: &WorkItem,
    admission: &TaskSyncSharedDisposalAdmission,
) -> Result<(), StoreError> {
    let (native_record, _) = native_disposal_record_and_reason_on(connection, item)?;
    if native_record != admission.native_disposal_record_id {
        return Err(invalid(
            "shared disposal admission cites a mismatched native disposal record",
        ));
    }
    Ok(())
}

/// Clears `work_task_sync_shared_disposals` rows for tasks explicitly withdrawn
/// (`None`) by a newly appended `task_sync_import_planning` record.
pub(in crate::storage::work) fn record_planning_withdrawals_on(
    transaction: &Transaction<'_>,
    project_id: &str,
    object: &CanonicalObject,
) -> Result<(), StoreError> {
    let Ok(planning) = object.decode::<TaskSyncImportPlanning>() else {
        return Ok(());
    };
    if planning.project_id.0 != project_id {
        return Ok(());
    }
    let mut delete_stmt = transaction.prepare_cached(
        "DELETE FROM work_task_sync_shared_disposals
         WHERE project_id = ?1 AND work_id = ?2",
    )?;
    for (work_id, document) in &planning.changes {
        if document.is_none() {
            delete_stmt.execute(params![project_id, work_id.0.to_string()])?;
        }
    }
    Ok(())
}

/// Maintains the keyed `work_task_sync_shared_disposals` projection when a
/// `task_sync_shared_disposal_admission` entry is appended to the project feed.
pub(in crate::storage::work) fn record_admission_projection_on(
    transaction: &Transaction<'_>,
    project_id: &str,
    position: i64,
    object: &CanonicalObject,
    work_id: Option<WorkId>,
) -> Result<(), StoreError> {
    let Some(work_id) = work_id else {
        return Ok(());
    };
    let work_id_str = work_id.0.to_string();
    let admission: TaskSyncSharedDisposalAdmission = object.decode()?;
    admission.validate_shape()?;
    if admission.project_id.0 != project_id || admission.work_id != work_id {
        return Err(invalid(
            "shared disposal admission disagrees with its project feed binding",
        ));
    }
    let planning_pos =
        load_planning_position_only(transaction, project_id, &admission.planning_record_id)?;
    if planning_pos >= position {
        return Err(invalid(
            "shared disposal admission does not follow its cited planning record",
        ));
    }
    let current = load_projected_row(transaction, project_id, &work_id_str)?;
    if let Some(prev) = &current {
        if admission
            .previous_admission_id
            .as_ref()
            .map(ObjectId::as_str)
            != Some(prev.admission_id.as_str())
            || admission.native_work_revision != prev.native_work_revision
            || admission.native_disposal_record_id.as_str() != prev.native_disposal_record_id
            || encode_disposed_lifecycle(admission.from_lifecycle)? != prev.lifecycle
            || admission.from_superseded_by.map(|id| id.0.to_string()) != prev.superseded_by
        {
            return Err(invalid(
                "shared disposal admission disagrees with active shared disposal head",
            ));
        }
    } else if admission.previous_admission_id.is_some() {
        return Err(invalid(
            "initial shared disposal admission names an unexpected predecessor",
        ));
    }
    let next =
        ProjectedSharedDisposal::from_admission(object.key(), position, planning_pos, &admission)?;
    store_projected_row(transaction, project_id, &work_id_str, &next)?;
    Ok(())
}

type ProjectedSharedDisposalMap = BTreeMap<(String, String), ProjectedSharedDisposal>;

fn derive_projection_rows(
    connection: &Connection,
) -> Result<(ProjectedSharedDisposalMap, Vec<String>), StoreError> {
    let mut statement = connection.prepare(
        "SELECT entry.feed_id, entry.position, entry.object_id, entry.work_id, obj.object_kind, obj.canonical_json
         FROM work_feed_entries AS entry
         JOIN objects AS obj ON obj.object_id = entry.object_id
         WHERE entry.feed_kind = 'project'
           AND entry.object_kind = 'task_sync_shared_disposal_admission'
         ORDER BY entry.feed_id, entry.position",
    )?;
    let mut rows = statement.query([])?;
    let mut projected: ProjectedSharedDisposalMap = BTreeMap::new();
    let mut findings = Vec::new();
    let mut batch_tracker = SharedDisposalBatchTracker::default();
    while let Some(row) = rows.next()? {
        let project_id: String = row.get(0)?;
        let position: i64 = row.get(1)?;
        let object_id_raw: String = row.get(2)?;
        let work_id_raw: Option<String> = row.get(3)?;
        let stored_object_kind: String = row.get(4)?;
        let bytes: Vec<u8> = row.get(5)?;
        let Some(work_id_str) = work_id_raw else {
            batch_tracker.invalidate_position(&project_id, position);
            findings.push(format!(
                "work_task_sync_shared_disposals:{project_id}:{position}:missing_work_id"
            ));
            continue;
        };
        let Ok(parsed_uuid) = uuid::Uuid::parse_str(&work_id_str) else {
            batch_tracker.invalidate_position(&project_id, position);
            findings.push(format!(
                "work_task_sync_shared_disposals:{project_id}:{position}:invalid_work_id"
            ));
            continue;
        };
        let work_id = WorkId(parsed_uuid);
        let Some(object_id) = ObjectId::from_stored(object_id_raw) else {
            batch_tracker.invalidate_position(&project_id, position);
            findings.push(format!(
                "work_task_sync_shared_disposals:{project_id}:{position}:invalid_object_id"
            ));
            continue;
        };
        if stored_object_kind != SHARED_DISPOSAL_ADMISSION_KIND {
            batch_tracker.invalidate_position(&project_id, position);
            batch_tracker.record_task_verdict(&project_id, work_id, position, false);
            findings.push(format!(
                "work_task_sync_shared_disposals:{project_id}:{work_id_str}:{position}:wrong_object_kind"
            ));
            continue;
        }
        let Ok(object) = CanonicalObject::stored(&object_id, bytes) else {
            batch_tracker.invalidate_position(&project_id, position);
            batch_tracker.record_task_verdict(&project_id, work_id, position, false);
            findings.push(format!(
                "work_task_sync_shared_disposals:{project_id}:{work_id_str}:{position}:corrupt_object"
            ));
            continue;
        };
        let Ok(admission) = object.decode::<TaskSyncSharedDisposalAdmission>() else {
            batch_tracker.invalidate_position(&project_id, position);
            batch_tracker.record_task_verdict(&project_id, work_id, position, false);
            findings.push(format!(
                "work_task_sync_shared_disposals:{project_id}:{work_id_str}:{position}:invalid"
            ));
            continue;
        };
        let key = (project_id.clone(), work_id_str.clone());
        if let Some(prev) = projected.get(&key)
            && has_withdrawal_between(
                connection,
                &project_id,
                &work_id_str,
                prev.admission_position,
                Some(position),
            )?
        {
            projected.remove(&key);
        }
        let step_result = (|| -> Result<ProjectedSharedDisposal, StoreError> {
            admission.validate_shape()?;
            if admission.project_id.0 != project_id || admission.work_id != work_id {
                return Err(invalid(
                    "shared disposal admission disagrees with its project feed binding",
                ));
            }
            let item = query::load_work_item(connection, work_id)?;
            if item.project_id.0 != project_id
                || item.revision != admission.native_work_revision
                || item.lifecycle != admission.native_lifecycle
                || item.superseded_by != admission.native_superseded_by
            {
                return Err(invalid(
                    "shared disposal admission disagrees with native work item",
                ));
            }
            let planning_pos = batch_tracker.validate_and_advance_with_planning(
                connection,
                &project_id,
                &admission.planning_record_id,
                position,
                work_id,
                admission.admitted_at,
            )?;
            verify_planning_member_matches(connection, &admission, planning_pos)?;
            let epoch_floor =
                latest_withdrawal_before(connection, &project_id, &work_id_str, position)?
                    .unwrap_or(0);
            if planning_pos <= epoch_floor {
                return Err(invalid(
                    "shared disposal admission cites planning preceding its epoch withdrawal boundary",
                ));
            }
            match projected.get(&key) {
                None => {
                    if admission.previous_admission_id.is_some() {
                        return Err(invalid(
                            "epoch root shared disposal admission names an unexpected predecessor",
                        ));
                    }
                    validate_native_disposal_record_on(connection, &item, &admission)?;
                }
                Some(prev) => {
                    if !batch_tracker.prior_task_head_verified(
                        &project_id,
                        work_id,
                        prev.admission_position,
                    ) {
                        return Err(invalid(
                            "shared disposal admission chains onto an invalid prior admission",
                        ));
                    }
                    if prev.admission_position >= planning_pos {
                        return Err(invalid(
                            "shared disposal admission cites planning out of order with its prior admission",
                        ));
                    }
                    if admission
                        .previous_admission_id
                        .as_ref()
                        .map(ObjectId::as_str)
                        != Some(prev.admission_id.as_str())
                        || admission.native_work_revision != prev.native_work_revision
                        || admission.native_disposal_record_id.as_str()
                            != prev.native_disposal_record_id
                        || encode_disposed_lifecycle(admission.native_lifecycle)?
                            != prev.native_lifecycle
                        || admission.native_superseded_by.map(|id| id.0.to_string())
                            != prev.native_superseded_by
                        || encode_disposed_lifecycle(admission.from_lifecycle)? != prev.lifecycle
                        || admission.from_superseded_by.map(|id| id.0.to_string())
                            != prev.superseded_by
                    {
                        return Err(invalid(
                            "shared disposal admission disagrees with its predecessor",
                        ));
                    }
                }
            }
            ProjectedSharedDisposal::from_admission(&object_id, position, planning_pos, &admission)
        })();
        match step_result {
            Ok(next) => {
                batch_tracker.record_task_verdict(&project_id, work_id, position, true);
                projected.insert(key, next);
            }
            Err(StoreError::Sqlite(error)) => return Err(StoreError::Sqlite(error)),
            Err(_) => {
                batch_tracker.invalidate_position(&project_id, position);
                batch_tracker.record_task_verdict(&project_id, work_id, position, false);
                projected.remove(&key);
                findings.push(format!(
                    "work_task_sync_shared_disposals:{project_id}:{work_id_str}:{position}:invalid"
                ));
            }
        }
    }
    drop(rows);
    drop(statement);
    let mut withdrawn_keys = Vec::new();
    for ((project_id, work_id_str), entry) in &projected {
        if has_withdrawal_between(
            connection,
            project_id,
            work_id_str,
            entry.admission_position,
            None,
        )? {
            withdrawn_keys.push((project_id.clone(), work_id_str.clone()));
        }
    }
    for key in withdrawn_keys {
        projected.remove(&key);
    }
    Ok((projected, findings))
}

/// Rebuilds `work_task_sync_shared_disposals` deterministically from canonical
/// `work_feed_entries` and `objects`.
pub(in crate::storage::work) fn rebuild(
    connection: &Connection,
) -> Result<Vec<String>, StoreError> {
    let (derived, findings) = derive_projection_rows(connection)?;
    connection.execute("DELETE FROM work_task_sync_shared_disposals", [])?;
    for ((project_id, work_id_str), row) in &derived {
        store_projected_row(connection, project_id, work_id_str, row)?;
    }
    Ok(findings)
}

/// Verifies `work_task_sync_shared_disposals` against an independent replay of
/// canonical `work_feed_entries` and `objects` during `doctor --verify-all`.
pub(in crate::storage::work) fn verify(
    connection: &Connection,
    checked: &mut usize,
    invalid_findings: &mut Vec<String>,
) -> Result<(), StoreError> {
    let (derived, derive_findings) = derive_projection_rows(connection)?;
    invalid_findings.extend(derive_findings);

    let mut actual: ProjectedSharedDisposalMap = BTreeMap::new();
    let mut statement = connection.prepare(
        "SELECT project_id, work_id, admission_id, admission_position,
                planning_record_id, planning_position, native_work_revision,
                native_disposal_record_id, native_lifecycle, native_superseded_by,
                lifecycle, superseded_by, disposal_reason
         FROM work_task_sync_shared_disposals
         ORDER BY project_id, work_id",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((
            (row.get::<_, String>(0)?, row.get::<_, String>(1)?),
            ProjectedSharedDisposal {
                admission_id: row.get(2)?,
                admission_position: row.get(3)?,
                planning_record_id: row.get(4)?,
                planning_position: row.get(5)?,
                native_work_revision: row.get(6)?,
                native_disposal_record_id: row.get(7)?,
                native_lifecycle: row.get(8)?,
                native_superseded_by: row.get(9)?,
                lifecycle: row.get(10)?,
                superseded_by: row.get(11)?,
                disposal_reason: row.get(12)?,
            },
        ))
    })?;
    for row in rows {
        let (key, value) = row?;
        actual.insert(key, value);
    }

    for (key, expected_row) in &derived {
        *checked += 1;
        if actual.get(key) != Some(expected_row) {
            invalid_findings.push(format!(
                "work_task_sync_shared_disposals:{}:{}",
                key.0, key.1
            ));
        }
    }
    for key in actual.keys() {
        if !derived.contains_key(key) {
            *checked += 1;
            invalid_findings.push(format!(
                "work_task_sync_shared_disposals:{}:{}:extra",
                key.0, key.1
            ));
        }
    }
    Ok(())
}

/// Returns the active admitted shared disposal for `item`, if any, via a single
/// O(1) keyed lookup on `work_task_sync_shared_disposals`.
pub(in crate::storage::work::task_sync) fn reconciled_disposal_on(
    connection: &Connection,
    item: &WorkItem,
) -> Result<Option<EffectiveSharedDisposal>, StoreError> {
    if !matches!(
        item.lifecycle,
        WorkLifecycle::Cancelled | WorkLifecycle::Superseded
    ) {
        return Ok(None);
    }
    let work_id_str = item.work_id.0.to_string();
    let Some(projected) = load_projected_row(connection, item.project_id.0.as_str(), &work_id_str)?
    else {
        return Ok(None);
    };
    let admission_id = ObjectId::from_stored(projected.admission_id)
        .ok_or_else(|| invalid("active shared disposal projection admission_id is invalid"))?;
    let native_disposal_record_id = ObjectId::from_stored(projected.native_disposal_record_id)
        .ok_or_else(|| invalid("active shared disposal projection native record id is invalid"))?;
    let native_lifecycle = decode_disposed_lifecycle(&projected.native_lifecycle)?;
    let native_superseded_by = decode_optional_work_id(projected.native_superseded_by)?;
    let lifecycle = decode_disposed_lifecycle(&projected.lifecycle)?;
    let superseded_by = decode_optional_work_id(projected.superseded_by)?;
    Ok(Some(EffectiveSharedDisposal {
        admission_id,
        native_work_revision: projected.native_work_revision,
        native_disposal_record_id,
        native_lifecycle,
        native_superseded_by,
        lifecycle,
        superseded_by,
        disposal_reason: projected.disposal_reason,
    }))
}

/// Returns all active admitted shared-disposal `Superseded(target)` edges for
/// `project_id` directly from the partial replacement index.
pub(in crate::storage::work) fn active_shared_replacements_on(
    connection: &Connection,
    project_id: &str,
) -> Result<Vec<(WorkId, WorkId)>, StoreError> {
    let mut statement = connection.prepare_cached(
        "SELECT work_id, superseded_by
         FROM work_task_sync_shared_disposals
         INDEXED BY work_task_sync_shared_disposals_replacement
         WHERE project_id = ?1
           AND lifecycle = 'superseded'
           AND superseded_by IS NOT NULL",
    )?;
    let rows = statement
        .query_map([project_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut edges = Vec::with_capacity(rows.len());
    for (raw_id, raw_target) in rows {
        let work_id = uuid::Uuid::parse_str(&raw_id)
            .map(WorkId)
            .map_err(|_| invalid("shared disposal projection work_id is invalid"))?;
        let target = uuid::Uuid::parse_str(&raw_target)
            .map(WorkId)
            .map_err(|_| invalid("shared disposal projection superseded_by is invalid"))?;
        edges.push((work_id, target));
    }
    Ok(edges)
}

fn native_disposal_record_and_reason_on(
    connection: &Connection,
    item: &WorkItem,
) -> Result<(ObjectId, Option<String>), StoreError> {
    let work_id_str = item.work_id.0.to_string();
    let mut statement = connection.prepare_cached(
        "SELECT entry.feed_id, entry.object_id
         FROM work_feed_entries AS entry
         INDEXED BY work_feed_entries_work_event_item
         WHERE entry.feed_kind = 'project'
           AND entry.work_id = ?1
           AND entry.object_kind = 'work_event'
         ORDER BY entry.position DESC",
    )?;
    let mut rows = statement.query([work_id_str.as_str()])?;
    while let Some(row) = rows.next()? {
        let entry_feed_id: String = row.get(0)?;
        if entry_feed_id != item.project_id.0 {
            return Err(invalid(
                "native work event feed entry belongs to another project",
            ));
        }
        let stored: String = row.get(1)?;
        let id = ObjectId::from_stored(stored)
            .ok_or_else(|| invalid("native work event object id is invalid"))?;
        let event: WorkEvent = SqliteStore::get_typed_object_on(connection, &id, "work_event")?
            .ok_or_else(|| invalid("native work event object is missing"))?;
        if event.project_id != item.project_id || event.work_id != item.work_id {
            return Err(invalid(
                "native work event disagrees with its project feed binding",
            ));
        }
        match event.transition {
            WorkTransition::Disposed {
                lifecycle,
                replacement_id,
                reason,
                ..
            } => {
                if lifecycle == item.lifecycle && replacement_id == item.superseded_by {
                    return Ok((id, Some(reason)));
                }
                return Err(invalid(
                    "newest native disposal event disagrees with work item disposal state",
                ));
            }
            WorkTransition::TypedEvidenceAdded { .. } => {}
            _ => {
                return Err(invalid(
                    "newest native work event does not establish current disposal state",
                ));
            }
        }
    }
    let expected_lc = encode_disposed_lifecycle(item.lifecycle)?;
    let expected_sup = item.superseded_by.map(|id| id.0.to_string());
    let newest_restored = connection
        .prepare_cached(
            "SELECT record_id, disposal_lifecycle, disposal_superseded_by, disposal_reason
             FROM work_restored_records
             WHERE work_id = ?1
             ORDER BY generation_index DESC
             LIMIT 1",
        )?
        .query_row([work_id_str.as_str()], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        })
        .optional()?;
    let Some((stored, disp_lc, disp_sup, disp_reason)) = newest_restored else {
        return Err(invalid(
            "disposed task lacks canonical native disposal provenance",
        ));
    };
    let id = ObjectId::from_stored(stored)
        .ok_or_else(|| invalid("restored record object id is invalid"))?;
    if disp_lc.as_deref() == Some(expected_lc) && disp_sup == expected_sup {
        return Ok((id, disp_reason));
    }
    if disp_lc.is_some() {
        return Err(invalid(
            "newest restored disposal record disagrees with work item disposal state",
        ));
    }
    Err(invalid(
        "disposed task lacks canonical native disposal provenance",
    ))
}

/// Returns the effective `(lifecycle, superseded_by, disposal_reason)` for an
/// already-disposed task, applying any active admitted shared disposal.
pub(in crate::storage::work::task_sync) fn effective_disposal_on(
    connection: &Connection,
    item: &WorkItem,
) -> Result<(WorkLifecycle, Option<WorkId>, Option<String>), StoreError> {
    if let Some(reconciled) = reconciled_disposal_on(connection, item)? {
        return Ok((
            reconciled.lifecycle,
            reconciled.superseded_by,
            Some(reconciled.disposal_reason),
        ));
    }
    let (_, native_reason) = native_disposal_record_and_reason_on(connection, item)?;
    Ok((item.lifecycle, item.superseded_by, native_reason))
}

/// Captures the prior effective disposal basis for each applied `shared_disposal`
/// task before the import writes the new baseline record.
pub(in crate::storage::work::task_sync) fn capture_prior_for_plan_on(
    connection: &Connection,
    project: &ProjectId,
    plan: &folder_plan::DeltaPlan,
) -> Result<BTreeMap<WorkId, PriorDisposalBasis>, StoreError> {
    let mut captured = BTreeMap::new();
    for task in &plan.tasks {
        let folder_plan::TaskDelta::Changed(change) = &task.delta else {
            continue;
        };
        if !change.shared_disposal {
            continue;
        }
        let item = query::load_work_item(connection, task.id)?;
        if item.project_id != *project {
            return Err(invalid("shared disposal task belongs to another project"));
        }
        if !matches!(
            item.lifecycle,
            WorkLifecycle::Cancelled | WorkLifecycle::Superseded
        ) {
            return Err(invalid(
                "shared disposal admission requires an already-disposed local task",
            ));
        }
        let basis = if let Some(active) = reconciled_disposal_on(connection, &item)? {
            PriorDisposalBasis {
                previous_admission_id: Some(active.admission_id),
                native_work_revision: active.native_work_revision,
                native_disposal_record_id: active.native_disposal_record_id,
                native_lifecycle: active.native_lifecycle,
                native_superseded_by: active.native_superseded_by,
                from_lifecycle: active.lifecycle,
                from_superseded_by: active.superseded_by,
                from_disposal_reason: Some(active.disposal_reason),
            }
        } else {
            let (native_record, native_reason) =
                native_disposal_record_and_reason_on(connection, &item)?;
            PriorDisposalBasis {
                previous_admission_id: None,
                native_work_revision: item.revision,
                native_disposal_record_id: native_record,
                native_lifecycle: item.lifecycle,
                native_superseded_by: item.superseded_by,
                from_lifecycle: item.lifecycle,
                from_superseded_by: item.superseded_by,
                from_disposal_reason: native_reason,
            }
        };
        captured.insert(task.id, basis);
    }
    Ok(captured)
}

/// Persists explicit canonical `task_sync_shared_disposal_admission` records
/// immediately after the import's `task_sync_import_planning` baseline write,
/// in the same SQLite transaction.
pub(in crate::storage::work::task_sync) fn record_admissions_for_plan_on(
    transaction: &Transaction<'_>,
    project: &ProjectId,
    prior: &BTreeMap<WorkId, PriorDisposalBasis>,
    documents: &HashMap<WorkId, &TaskDocument>,
    actor: &ActorContext,
    now: DateTime<Utc>,
) -> Result<(), StoreError> {
    for (&work_id, basis) in prior {
        let document = documents.get(&work_id).copied().ok_or_else(|| {
            invalid("shared disposal admission is missing its admitted task document")
        })?;
        let disposal_reason = document
            .disposal_reason
            .clone()
            .filter(|reason| !reason.trim().is_empty())
            .ok_or_else(|| invalid("admitted shared disposal is missing disposal_reason"))?;
        if document.lifecycle == basis.from_lifecycle
            && document.superseded_by == basis.from_superseded_by
            && basis.from_disposal_reason.as_deref() == Some(disposal_reason.as_str())
        {
            return Err(invalid(
                "shared disposal prior basis disagrees with planned disposal change",
            ));
        }
        let baseline_row: Option<(String, Option<Vec<u8>>)> = transaction
            .prepare_cached(
                "SELECT record_id, document FROM work_task_sync_baseline
                 WHERE project_id = ?1 AND work_id = ?2",
            )?
            .query_row(params![project.0.as_str(), work_id.0.to_string()], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .optional()?;
        let Some((record_id, Some(baseline_bytes))) = baseline_row else {
            return Err(invalid(
                "admitted shared disposal has no active baseline record",
            ));
        };
        let planning_record_id = ObjectId::from_stored(record_id)
            .ok_or_else(|| invalid("baseline planning record id is invalid"))?;
        let admission = TaskSyncSharedDisposalAdmission {
            project_id: project.clone(),
            work_id,
            planning_record_id,
            previous_admission_id: basis.previous_admission_id.clone(),
            native_work_revision: basis.native_work_revision,
            native_disposal_record_id: basis.native_disposal_record_id.clone(),
            native_lifecycle: basis.native_lifecycle,
            native_superseded_by: basis.native_superseded_by,
            from_lifecycle: basis.from_lifecycle,
            from_superseded_by: basis.from_superseded_by,
            lifecycle: document.lifecycle,
            superseded_by: document.superseded_by,
            disposal_reason,
            actor: actor.clone(),
            admitted_at: now,
        };
        admission.validate_shape()?;
        let baseline_doc: TaskDocument =
            serde_json::from_slice(&baseline_bytes).map_err(|error| {
                invalid(format!(
                    "active baseline document for shared disposal is unreadable: {error}"
                ))
            })?;
        if !document_matches_admission(&baseline_doc, &admission) {
            return Err(invalid(
                "active baseline document disagrees with newly admitted shared disposal",
            ));
        }
        let object = CanonicalObject::mint(&admission)?;
        SqliteStore::insert_object(transaction, SHARED_DISPOSAL_ADMISSION_KIND, &object)?;
        super::super::feeds::append_to_project_feed_for_work(
            transaction,
            project,
            work_id,
            SHARED_DISPOSAL_ADMISSION_KIND,
            &object,
        )?;
    }
    Ok(())
}

/// Validates one canonical `task_sync_shared_disposal_admission` object during
/// doctor feed verification.
pub(in crate::storage::work) fn verify_shared_disposal_admission_on(
    connection: &Connection,
    hash: &ObjectId,
    admission: &TaskSyncSharedDisposalAdmission,
    admission_pos: i64,
    batch_tracker: &mut SharedDisposalBatchTracker,
) -> Result<(), StoreError> {
    let canonical_result = (|| -> Result<i64, StoreError> {
        admission.validate_shape()?;
        let item = query::load_work_item(connection, admission.work_id)?;
        if item.project_id != admission.project_id
            || item.revision != admission.native_work_revision
            || item.lifecycle != admission.native_lifecycle
            || item.superseded_by != admission.native_superseded_by
        {
            return Err(invalid(
                "shared disposal admission disagrees with native work item",
            ));
        }
        let planning_pos = batch_tracker.validate_and_advance_with_planning(
            connection,
            admission.project_id.0.as_str(),
            &admission.planning_record_id,
            admission_pos,
            admission.work_id,
            admission.admitted_at,
        )?;
        verify_planning_member_matches(connection, admission, planning_pos)?;
        let work_id_str = admission.work_id.0.to_string();
        let epoch_floor = latest_withdrawal_before(
            connection,
            admission.project_id.0.as_str(),
            &work_id_str,
            admission_pos,
        )?
        .unwrap_or(0);
        if planning_pos <= epoch_floor {
            return Err(invalid(
                "shared disposal admission cites planning preceding its epoch withdrawal boundary",
            ));
        }
        if admission.previous_admission_id.as_ref() == Some(hash) {
            return Err(invalid("shared disposal admission references itself"));
        }
        match previous_admission_in_epoch_before(
            connection,
            &admission.project_id,
            admission.work_id,
            epoch_floor,
            admission_pos,
        )? {
            None => {
                if admission.previous_admission_id.is_some() {
                    return Err(invalid(
                        "epoch root shared disposal admission names an unexpected predecessor",
                    ));
                }
                validate_native_disposal_record_on(connection, &item, admission)?;
            }
            Some((prev_id, prev_pos, previous)) => {
                if !batch_tracker.prior_task_head_verified(
                    admission.project_id.0.as_str(),
                    admission.work_id,
                    prev_pos,
                ) {
                    return Err(invalid(
                        "shared disposal admission chains onto an invalid prior admission",
                    ));
                }
                let prev_planning_pos = load_planning_position_only(
                    connection,
                    previous.project_id.0.as_str(),
                    &previous.planning_record_id,
                )?;
                if prev_planning_pos >= prev_pos || prev_pos >= planning_pos {
                    return Err(invalid(
                        "shared disposal admission cites planning out of order with its prior admission",
                    ));
                }
                if admission.previous_admission_id.as_ref() != Some(&prev_id) {
                    return Err(invalid(
                        "shared disposal admission must chain directly from the prior active admission",
                    ));
                }
                if previous.project_id != admission.project_id
                    || previous.work_id != admission.work_id
                    || previous.native_work_revision != admission.native_work_revision
                    || previous.native_disposal_record_id != admission.native_disposal_record_id
                    || previous.native_lifecycle != admission.native_lifecycle
                    || previous.native_superseded_by != admission.native_superseded_by
                    || previous.lifecycle != admission.from_lifecycle
                    || previous.superseded_by != admission.from_superseded_by
                {
                    return Err(invalid(
                        "shared disposal admission chain disagrees with its predecessor",
                    ));
                }
            }
        }
        Ok(planning_pos)
    })();
    match canonical_result {
        Ok(planning_pos) => {
            batch_tracker.record_task_verdict(
                admission.project_id.0.as_str(),
                admission.work_id,
                admission_pos,
                true,
            );
            let work_id_str = admission.work_id.0.to_string();
            if latest_admission_id(connection, &admission.project_id, admission.work_id)?.as_deref()
                == Some(hash.as_str())
                && !has_withdrawal_between(
                    connection,
                    admission.project_id.0.as_str(),
                    &work_id_str,
                    admission_pos,
                    None,
                )?
            {
                verify_active_baseline_matches(
                    connection,
                    admission.project_id.0.as_str(),
                    admission.work_id,
                    planning_pos,
                    admission.lifecycle,
                    admission.superseded_by,
                    &admission.disposal_reason,
                )?;
            }
            Ok(())
        }
        Err(error) => {
            batch_tracker.invalidate_position(admission.project_id.0.as_str(), admission_pos);
            batch_tracker.record_task_verdict(
                admission.project_id.0.as_str(),
                admission.work_id,
                admission_pos,
                false,
            );
            Err(error)
        }
    }
}

/// Validates that a strict-delta receipt's `after_cut` either names `local_planning`
/// directly or names the last contiguous `task_sync_shared_disposal_admission`
/// appended for `local_planning` in the same transaction at `recorded_at`, and
/// never stops before a subsequent admission belonging to `local_planning`.
pub(in crate::storage::work::task_sync) fn verify_delta_after_cut_on(
    connection: &Connection,
    project: &ProjectId,
    local_planning: &ObjectId,
    after_cut: &crate::task_sync::delta::OriginQualifiedCut,
    recorded_at: DateTime<Utc>,
    max_admissions: usize,
) -> Result<(), StoreError> {
    query::on_one_snapshot(connection, |connection| {
        let Some(anchor) = &after_cut.anchor else {
            return Err(invalid("delta receipt final planning anchor is missing"));
        };
        let planning_pos = connection
            .prepare_cached(
                "SELECT position FROM work_feed_entries
                 WHERE feed_kind = 'project'
                   AND feed_id = ?1
                   AND object_id = ?2
                   AND object_kind = ?3",
            )?
            .query_row(
                params![
                    project.0.as_str(),
                    local_planning.as_str(),
                    IMPORT_PLANNING_KIND
                ],
                |row| row.get::<_, i64>(0),
            )
            .optional()?
            .ok_or_else(|| invalid("delta receipt local planning record is missing from feed"))?;
        if planning_pos <= 0 {
            return Err(invalid("delta receipt local planning position is invalid"));
        }
        let after_pos = after_cut.position.position;
        if anchor.object_kind == IMPORT_PLANNING_KIND {
            if anchor.object_id != *local_planning || after_pos != planning_pos {
                return Err(invalid("delta receipt final planning cut differs"));
            }
        } else if anchor.object_kind == SHARED_DISPOSAL_ADMISSION_KIND {
            if after_pos <= planning_pos {
                return Err(invalid(
                    "delta receipt shared disposal cut does not follow local planning",
                ));
            }
            let span = after_pos
                .checked_sub(planning_pos)
                .ok_or_else(|| invalid("delta receipt shared disposal cut span overflow"))?;
            let expected_len = usize::try_from(span)
                .map_err(|_| invalid("delta receipt shared disposal cut span is invalid"))?;
            if expected_len > max_admissions {
                return Err(invalid(
                    "delta receipt shared disposal cut exceeds its delta candidate member bound",
                ));
            }
            let mut stmt = connection.prepare_cached(
                "SELECT position, object_kind, object_id, work_id
                 FROM work_feed_entries
                 WHERE feed_kind = 'project'
                   AND feed_id = ?1
                   AND position > ?2
                   AND position <= ?3
                 ORDER BY position",
            )?;
            let mut rows = stmt.query(params![project.0.as_str(), planning_pos, after_pos])?;
            let mut expected_pos = planning_pos;
            let mut seen = 0usize;
            let mut seen_work_ids = HashSet::new();
            while let Some(row) = rows.next()? {
                let pos: i64 = row.get(0)?;
                let kind: String = row.get(1)?;
                let object_id: String = row.get(2)?;
                let row_work_id: Option<String> = row.get(3)?;
                expected_pos += 1;
                seen += 1;
                if pos != expected_pos {
                    return Err(invalid(
                        "delta receipt shared disposal cut has non-contiguous feed positions",
                    ));
                }
                if kind != SHARED_DISPOSAL_ADMISSION_KIND {
                    return Err(invalid(
                        "delta receipt cut contains a non-admission entry after local planning",
                    ));
                }
                let id = ObjectId::from_stored(object_id).ok_or_else(|| {
                    invalid("delta receipt shared disposal admission id is invalid")
                })?;
                let admission: TaskSyncSharedDisposalAdmission = SqliteStore::get_typed_object_on(
                    connection,
                    &id,
                    SHARED_DISPOSAL_ADMISSION_KIND,
                )?
                .ok_or_else(|| invalid("delta receipt shared disposal admission is missing"))?;
                admission.validate_shape()?;
                if admission.project_id != *project
                    || admission.planning_record_id != *local_planning
                    || admission.admitted_at != recorded_at
                {
                    return Err(invalid(
                        "delta receipt shared disposal admission disagrees with local planning",
                    ));
                }
                let work_id_str = admission.work_id.0.to_string();
                if row_work_id.as_deref() != Some(work_id_str.as_str()) {
                    return Err(invalid(
                        "delta receipt shared disposal feed row work binding disagrees with admission",
                    ));
                }
                if !seen_work_ids.insert(admission.work_id) {
                    return Err(invalid(
                        "delta receipt shared disposal batch repeats the same task",
                    ));
                }
                if pos == after_pos && id != anchor.object_id {
                    return Err(invalid(
                        "delta receipt final anchor disagrees with last shared disposal admission",
                    ));
                }
            }
            if seen != expected_len {
                return Err(invalid(
                    "delta receipt shared disposal cut has non-contiguous feed positions",
                ));
            }
        } else {
            return Err(invalid(
                "delta receipt final cut names an unexpected object kind",
            ));
        }
        let next_pos = after_pos
            .checked_add(1)
            .ok_or_else(|| invalid("delta receipt cut position overflow"))?;
        let next_row: Option<(String, String)> = connection
            .prepare_cached(
                "SELECT object_kind, object_id
                 FROM work_feed_entries
                 WHERE feed_kind = 'project'
                   AND feed_id = ?1
                   AND position = ?2",
            )?
            .query_row(params![project.0.as_str(), next_pos], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .optional()?;
        if let Some((next_kind, next_object_id)) = next_row
            && next_kind == SHARED_DISPOSAL_ADMISSION_KIND
        {
            let next_id = ObjectId::from_stored(next_object_id)
                .ok_or_else(|| invalid("following shared disposal admission id is invalid"))?;
            let next_admission: TaskSyncSharedDisposalAdmission = SqliteStore::get_typed_object_on(
                connection,
                &next_id,
                SHARED_DISPOSAL_ADMISSION_KIND,
            )?
            .ok_or_else(|| invalid("following shared disposal admission is missing"))?;
            if next_admission.project_id == *project
                && next_admission.planning_record_id == *local_planning
            {
                return Err(invalid(
                    "delta receipt cut omits a subsequent shared disposal admission for local planning",
                ));
            }
        }
        Ok(())
    })
}

#[derive(Debug)]
pub(crate) struct SharedDisposalProjection {
    pub work_id: WorkId,
    pub work_ref: String,
    pub revision: i64,
    pub summary: String,
    pub actor: ActorContext,
    pub created_at: DateTime<Utc>,
}

pub(crate) fn shared_disposal_projection(
    store: &SqliteStore,
    position: &crate::FeedPosition,
    object: serde_json::Value,
    project_id: &ProjectId,
) -> Result<SharedDisposalProjection, StoreError> {
    if position.feed != crate::FeedId::Project(project_id.clone()) || position.position <= 0 {
        return Err(invalid(
            "shared disposal admission delivery position disagrees with project feed",
        ));
    }
    let admission: TaskSyncSharedDisposalAdmission = serde_json::from_value(object)?;
    admission.validate_shape()?;
    if admission.project_id != *project_id {
        return Err(invalid(
            "shared disposal admission belongs to another project",
        ));
    }
    let item = query::load_work_item(&store.connection, admission.work_id)?;
    if item.project_id != admission.project_id
        || item.revision != admission.native_work_revision
        || item.lifecycle != admission.native_lifecycle
        || item.superseded_by != admission.native_superseded_by
    {
        return Err(invalid(
            "shared disposal admission disagrees with native work item",
        ));
    }
    let lifecycle_label = match admission.lifecycle {
        WorkLifecycle::Cancelled => "cancelled",
        WorkLifecycle::Superseded => "superseded",
        WorkLifecycle::Proposed | WorkLifecycle::Open | WorkLifecycle::Completed => {
            return Err(invalid("shared disposal admission lifecycle is invalid"));
        }
    };
    let summary = match admission.superseded_by {
        Some(replacement) => format!(
            "reconciled shared disposal to {lifecycle_label} by {}",
            replacement.0
        ),
        None => format!("reconciled shared disposal to {lifecycle_label}"),
    };
    Ok(SharedDisposalProjection {
        work_id: admission.work_id,
        work_ref: item.short_ref,
        revision: admission.native_work_revision,
        summary,
        actor: admission.actor,
        created_at: admission.admitted_at,
    })
}
