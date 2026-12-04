//! Immutable foreign facts. Native execution and exchange dispatch stay with their owners.

use std::collections::HashMap;

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};

use crate::storage::{SqliteStore, StoreError};
use crate::task_sync::evidence::{EvidenceError, EvidencePack, RecordEnvelope, RecordKind};
use crate::{CanonicalObject, FeedId, ObjectId, ProjectId, WorkEvent, WorkId, WorkRunId};

pub(crate) mod acceptance;
pub(crate) mod consumption;
mod native_capture;
mod packs;
mod records;
mod schema;
pub(crate) mod verification;
mod witnesses;

#[cfg(test)]
pub(in crate::storage::work::task_sync) use native_capture::check_restored_completion;
pub use native_capture::{
    NativeEvidenceCapture, NativeEvidenceCaptureRequest, NativeEvidenceCursor, NativeEvidenceFeed,
    NativeEvidencePage,
};
pub(crate) use packs::header_on as retained_pack_header_on;
pub(crate) use packs::load_on as load_retained_pack_on;
#[cfg(test)]
pub(crate) use packs::load_probe as retained_pack_load_probe;
pub use packs::{PackBatch, PackCursor, Retention};
pub(crate) use packs::{retain_batch_on, retain_pack_on};
pub(in crate::storage) use schema::{
    BoundedAdmissionCache, EVIDENCE_ADMISSION_CACHE_MEMBER_CAP, canonical_imported_object_ids_on,
    create_schema, rebuild, verify, verify_imported_custody_admission_batch,
    verify_imported_custody_if_cached,
};
#[cfg(test)]
pub(in crate::storage) use schema::{
    EVIDENCE_ADMISSION_CACHE_EVICTIONS, EVIDENCE_ADMISSION_CACHE_PEAK_MEMBERS,
    EVIDENCE_ADMISSION_DECODES,
};

#[cfg(test)]
pub(crate) mod test_support;
#[cfg(test)]
mod tests;

pub const MANIFEST_KIND: &str = "task_sync_evidence_pack_manifest";
pub const ADMISSION_KIND: &str = "task_sync_evidence_admission";

#[derive(Debug, thiserror::Error)]
pub enum PersistenceError {
    #[error(transparent)]
    Evidence(#[from] EvidenceError),
    #[error(transparent)]
    Storage(#[from] StoreError),
    #[error("destination source_id formats are incomparable")]
    IncomparableSourceIdFormats,
}

impl From<rusqlite::Error> for PersistenceError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Storage(error.into())
    }
}

impl From<serde_json::Error> for PersistenceError {
    fn from(error: serde_json::Error) -> Self {
        Self::Evidence(error.into())
    }
}

type Result<T> = std::result::Result<T, PersistenceError>;

pub(crate) fn store_error(error: PersistenceError) -> StoreError {
    match error {
        PersistenceError::Storage(error) => error,
        PersistenceError::Evidence(error) => StoreError::InvalidWorkProjection(error.to_string()),
        PersistenceError::IncomparableSourceIdFormats => {
            StoreError::InvalidWorkProjection(error.to_string())
        }
    }
}

impl From<PersistenceError> for StoreError {
    fn from(error: PersistenceError) -> Self {
        store_error(error)
    }
}

fn invalid(reason: &'static str) -> PersistenceError {
    EvidenceError::InvalidPack(reason).into()
}

fn stored_id(value: String) -> Result<ObjectId> {
    ObjectId::from_stored(value).ok_or_else(|| invalid("invalid retained evidence id"))
}

/// The pack's original UUID identifies its immutable header and membership.
/// Bodies live once in `objects`; encoding reconstructs the identical transport.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    project_id: ProjectId,
    publishing_origin: ObjectId,
    members: Vec<Member>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Member {
    object_id: ObjectId,
    object_kind: RecordKind,
    origin: ObjectId,
}

impl Manifest {
    fn from_pack(pack: &EvidencePack) -> Self {
        Self {
            project_id: pack.project_id().clone(),
            publishing_origin: pack.publishing_origin().clone(),
            members: pack
                .records()
                .iter()
                .map(|record| Member {
                    object_id: record.object_id().clone(),
                    object_kind: record.kind(),
                    origin: record.origin().clone(),
                })
                .collect(),
        }
    }
}

/// Local receipt metadata, minted/prepared by the calling exchange operation.
/// It is never an incoming original, a native feed entry or an execution proof.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Admission {
    project_id: ProjectId,
    pack_id: ObjectId,
    position: i64,
    imported_objects: Vec<ObjectId>,
}

fn object_on(connection: &Connection, id: &ObjectId) -> Result<Option<(String, Vec<u8>)>> {
    Ok(connection
        .query_row(
            "SELECT object_kind,canonical_json FROM objects WHERE object_id=?1",
            [id.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?)
}

/// Keyed native-reader boundary. Raw imported records are read only through
/// the evidence owner, until a separate destination association is admitted.
pub(in crate::storage) fn is_imported_only(
    connection: &Connection,
    id: &ObjectId,
) -> std::result::Result<bool, StoreError> {
    let indexed: Option<String> = connection
        .query_row(
            "SELECT admission_id FROM work_task_sync_evidence_imported WHERE object_id=?1",
            [id.as_str()],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(admission) = indexed {
        let valid: bool = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM objects receipt,json_each(receipt.canonical_json,'$.imported_objects') original
             WHERE receipt.object_id=?1 AND receipt.object_kind=?2 AND original.value=?3)",
            params![admission,ADMISSION_KIND,id.as_str()], |row| row.get(0))?;
        if !valid {
            return Err(StoreError::InvalidWorkProjection(
                "imported evidence partition differs from its immutable admission".into(),
            ));
        }
        return Ok(true);
    }
    let missing: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM work_task_sync_evidence_members member
         JOIN work_task_sync_evidence_packs pack ON pack.pack_id=member.pack_id
         JOIN objects receipt ON receipt.object_id=pack.admission_id,
         json_each(receipt.canonical_json,'$.imported_objects') original
         WHERE member.object_id=?1 AND receipt.object_kind=?2 AND original.value=?1)",
        params![id.as_str(), ADMISSION_KIND],
        |row| row.get(0),
    )?;
    if missing {
        return Err(StoreError::InvalidWorkProjection(
            "imported evidence partition is missing; repair projections explicitly".into(),
        ));
    }
    Ok(false)
}

/// Every original that an immutable admission receipt imported; `?2` binds
/// [`ADMISSION_KIND`]. Native projection owners read the receipts rather than
/// the imported partition, so their rebuild does not depend on rebuild order.
const IMPORTED_ORIGINALS: &str = "SELECT imported.value FROM objects receipt,json_each(receipt.canonical_json,'$.imported_objects') imported WHERE receipt.object_kind=?2";

pub(in crate::storage) fn require_native(
    connection: &Connection,
    id: &ObjectId,
) -> std::result::Result<(), StoreError> {
    if is_imported_only(connection, id)? {
        return Err(StoreError::InvalidWorkProjection(
            "retained foreign evidence is not a native execution record".into(),
        ));
    }
    Ok(())
}

/// Advance each work/run independently in each producing feed for this import.
#[derive(Default)]
pub(in crate::storage::work) struct WitnessedStarts {
    streams: HashMap<(String, FeedId, WorkId, WorkRunId), WitnessProgress>,
    budget: crate::task_sync::evidence::limits::StagingBudget,
}

#[derive(Default)]
struct WitnessProgress {
    through: i64,
    pending: super::activity::PendingSuccessor,
    actions: HashMap<ObjectId, bool>,
}

#[cfg(test)]
thread_local! {
    pub(super) static WITNESS_EVENT_DECODES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl WitnessedStarts {
    pub(super) fn contains(
        &mut self,
        connection: &Connection,
        id: &ObjectId,
        event: &WorkEvent,
    ) -> Result<bool> {
        let Some(run) = event.run_id else {
            return Ok(false);
        };
        let origin: String = connection.query_row(
            "SELECT member.origin_id FROM work_task_sync_evidence_imported original
             JOIN work_task_sync_evidence_packs pack ON pack.admission_id=original.admission_id
             JOIN work_task_sync_evidence_members member
               ON member.pack_id=pack.pack_id AND member.object_id=original.object_id
             WHERE original.object_id=?1 AND pack.project_id=?2",
            params![id.as_str(), event.project_id.0],
            |row| row.get(0),
        )?;
        for feed in [
            FeedId::RunExecution(run),
            FeedId::RootWork(event.root_id),
            FeedId::Project(event.project_id.clone()),
        ] {
            let progress = self
                .streams
                .entry((origin.clone(), feed.clone(), event.work_id, run))
                .or_default();
            if progress.contains(connection, &origin, &feed, id, event, &mut self.budget)? {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

impl WitnessProgress {
    fn contains(
        &mut self,
        connection: &Connection,
        origin: &str,
        feed: &FeedId,
        id: &ObjectId,
        action: &WorkEvent,
        budget: &mut crate::task_sync::evidence::limits::StagingBudget,
    ) -> Result<bool> {
        // Remember non-starting actions too, so an older echo can be answered
        // after advancing the stream past it.
        if let Some(started) = self.actions.get(id) {
            return Ok(*started);
        }
        let project = &action.project_id.0;
        let feed_key = serde_json::to_string(feed)?;
        let endpoint: Option<i64> = connection
            .prepare_cached(
                "SELECT position FROM work_task_sync_evidence_feed_members
             INDEXED BY work_task_sync_feed_event_position
             WHERE project_id=?1 AND origin_id=?2 AND feed=?3 AND position>?4
               AND object_kind='work_event' AND object_id=?5 ORDER BY position LIMIT 1",
            )?
            .query_row(
                params![project, origin, feed_key, self.through, id.as_str()],
                |row| row.get(0),
            )
            .optional()?;
        let Some(endpoint) = endpoint else {
            return Ok(false);
        };
        // Seek just the next interval of this work/run in the producing feed.
        let mut statement = connection.prepare_cached(
            "SELECT member.object_id, object.canonical_json
             FROM work_task_sync_evidence_feed_members member INDEXED BY work_task_sync_feed_run_position
             CROSS JOIN objects object ON object.object_id=member.object_id
             WHERE member.project_id=?1 AND member.origin_id=?2 AND member.feed=?3
               AND member.position>?4 AND member.position<=?5 AND member.object_kind='work_event'
               AND member.work_id=?6 AND member.run_id=?7 AND object.object_kind='work_event'
             ORDER BY member.position",
        )?;
        let mut rows = statement.query(params![
            project,
            origin,
            feed_key,
            self.through,
            endpoint,
            action.work_id.0.to_string(),
            action.run_id.map(|run| run.0.to_string()),
        ])?;
        while let Some(row) = rows.next()? {
            let rusqlite::types::ValueRef::Blob(bytes) = row.get_ref(1)? else {
                return Err(invalid("activity witness event is not canonical bytes"));
            };
            #[cfg(test)]
            WITNESS_EVENT_DECODES.with(|count| count.set(count.get() + 1));
            let event: WorkEvent = serde_json::from_slice(bytes)?;
            if event.project_id != action.project_id
                || event.work_id != action.work_id
                || event.run_id != action.run_id
                || matches!(feed, FeedId::RootWork(root) if event.root_id != *root)
            {
                return Err(invalid(
                    "activity witness contains an event outside its feed",
                ));
            }
            let was_waiting = self.pending.waiting_claim().is_some();
            let started = self.pending.observe(&event).is_some();
            if super::activity::successor_action(&event.transition) {
                let id = stored_id(row.get(0)?)?;
                if let std::collections::hash_map::Entry::Vacant(entry) = self.actions.entry(id) {
                    budget
                        .reserve(
                            entry.key().as_str().len() + std::mem::size_of::<(ObjectId, bool)>(),
                        )
                        .map_err(EvidenceError::from)?;
                    entry.insert(started);
                }
            }
            if !was_waiting && let Some(claim) = self.pending.waiting_claim() {
                budget
                    .reserve(std::mem::size_of_val(claim) + claim.holder.0.len())
                    .map_err(EvidenceError::from)?;
            }
        }
        self.through = endpoint;
        Ok(self.actions.get(id).copied().unwrap_or(false))
    }
}

/// Read an admitted foreign original for inert shared-member comparison only.
/// This does not associate it with native execution or change its partition.
pub(super) fn shared_original_on(
    connection: &Connection,
    project: &ProjectId,
    id: &ObjectId,
    object_kind: &str,
) -> std::result::Result<CanonicalObject, StoreError> {
    if !is_imported_only(connection, id)? {
        return Err(StoreError::InvalidWorkProjection(
            "shared foreign comparison requires an admitted original".into(),
        ));
    }
    let held_project: String = connection.query_row(
        "SELECT pack.project_id FROM work_task_sync_evidence_imported original
         JOIN work_task_sync_evidence_packs pack ON pack.admission_id=original.admission_id
         WHERE original.object_id=?1",
        [id.as_str()],
        |row| row.get(0),
    )?;
    if held_project != project.0 {
        return Err(crate::task_sync::TaskSyncRefusal::IdCollision
            .invalid("shared identity names a foreign original from another project"));
    }
    let (stored_kind, bytes) = object_on(connection, id)?
        .ok_or_else(|| StoreError::InvalidWorkProjection("foreign original is missing".into()))?;
    if stored_kind != object_kind {
        return Err(StoreError::ObjectKindMismatch {
            hash: id.clone(),
            stored: stored_kind,
            requested: object_kind.into(),
        });
    }
    CanonicalObject::stored(id, bytes)
}
