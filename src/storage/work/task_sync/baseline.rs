//! Exchange baselines as a chain of changes, and the per-task view of the
//! latest one.
//!
//! Each `task_sync_import_planning` record holds only what changed against
//! the record it names as `previous`: the task documents that joined or
//! changed, and the members that left. Reading the baseline replays nothing.
//! `work_task_sync_baseline` holds each task's latest baseline document, or
//! its departure, with the record and project-feed position that set it.
//! `work_task_sync_baseline_heads` holds each project's latest record and the
//! content fingerprint of its whole membership. Every planning append applies
//! its record here in the same transaction, refusing a record whose
//! predecessor is no longer the head. Repair rebuilds both tables by
//! replaying the records in feed order, and the doctor compares that replay
//! with the stored rows.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

use super::folder::IMPORT_PLANNING_KIND;
use crate::task_sync::inventory::InventoryRoot as Root;
use crate::{
    CanonicalObject, ObjectId, ProjectId, WorkId,
    storage::StoreError,
    task_sync::{FORMAT, ProjectDocument, TaskDocument, TaskSyncRefusal, TaskTree},
};

/// One exchange baseline, as the changes since its predecessor. A `None`
/// change records a member that left the exchange; its id stays retired
/// until a later baseline brings it back.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(in crate::storage::work) struct TaskSyncImportPlanning {
    pub project_id: ProjectId,
    pub previous: Option<ObjectId>,
    pub changes: BTreeMap<WorkId, Option<TaskDocument>>,
    /// The membership fingerprint after these changes. A content
    /// fingerprint for comparison, never an identity.
    pub inventory_root: String,
    /// The full BEFORE-export folder fingerprint, written by complete-folder
    /// writers. A strict delta writer, which never exports the whole folder,
    /// omits it; nothing may read its absence as a match.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub export_basis: Option<String>,
    pub profile: crate::task_sync::progress::ExportProfile,
    pub created_at: DateTime<Utc>,
    /// Removals of tasks this host published since its last import that
    /// another host removed before they ever joined the baseline: each is
    /// recorded retired, so no later export publishes it again, although it
    /// never was a member. Every other removal must name a member.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub retired_unshared: BTreeSet<WorkId>,
}

impl TaskSyncImportPlanning {
    /// Checks what one record can show on its own: its project, its
    /// envelope, and that each change names the task it carries.
    pub(in crate::storage::work) fn validate(&self, project: &ProjectId) -> Result<(), StoreError> {
        let consistent = self.project_id == *project
            && self
                .export_basis
                .as_deref()
                .is_none_or(|basis| !basis.trim().is_empty())
            && self.profile.options().validate().is_ok()
            && Root::parse(&self.inventory_root).is_some()
            && self.changes.iter().all(|(id, change)| {
                change.as_ref().is_none_or(|document| {
                    document.id == *id && (self.profile.include_notes || document.notes.is_empty())
                })
            })
            && self
                .retired_unshared
                .iter()
                .all(|id| matches!(self.changes.get(id), Some(None)));
        if consistent {
            Ok(())
        } else {
            Err(invalid("task folder baseline record is inconsistent"))
        }
    }
}

/// A project's latest exchange baseline.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(in crate::storage::work) struct BaselineHead {
    pub record: ObjectId,
    pub position: i64,
    pub inventory_root: String,
    /// The head record's full-folder fingerprint, when its writer recorded one.
    pub export_basis: Option<String>,
    pub include_notes: bool,
}

/// The latest complete baseline of a project, read from the per-task view.
pub(in crate::storage::work) struct Baseline {
    pub head: BaselineHead,
    pub tree: TaskTree,
}

pub(in crate::storage::work) fn create_schema(connection: &Connection) -> Result<(), StoreError> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS work_task_sync_baseline (
             project_id TEXT NOT NULL,
             work_id TEXT NOT NULL,
             record_id TEXT NOT NULL,
             position INTEGER NOT NULL CHECK(position > 0),
             document BLOB,
             leaf BLOB CHECK(leaf IS NULL OR length(leaf) = 32),
             PRIMARY KEY(project_id, work_id),
             CHECK((document IS NULL) = (leaf IS NULL))
         ) STRICT;
         CREATE INDEX IF NOT EXISTS work_task_sync_baseline_retired
             ON work_task_sync_baseline(project_id, work_id)
             WHERE document IS NULL;
         CREATE TABLE IF NOT EXISTS work_task_sync_baseline_heads (
             project_id TEXT PRIMARY KEY,
             record_id TEXT NOT NULL,
             position INTEGER NOT NULL CHECK(position > 0),
             inventory_root TEXT NOT NULL,
             export_basis TEXT NOT NULL,
             include_notes INTEGER NOT NULL CHECK(include_notes IN (0, 1))
         ) STRICT;
         CREATE TABLE IF NOT EXISTS work_task_sync_last_noted (
             project_id TEXT NOT NULL,
             work_id TEXT NOT NULL,
             record_id TEXT NOT NULL,
             document BLOB NOT NULL,
             PRIMARY KEY(project_id, work_id)
         ) STRICT;
         CREATE TABLE IF NOT EXISTS work_task_sync_withdrawn_notes (
             project_id TEXT NOT NULL,
             work_id TEXT NOT NULL,
             note_id TEXT NOT NULL,
             PRIMARY KEY(project_id, work_id, note_id)
         ) STRICT;
         CREATE TABLE IF NOT EXISTS work_task_sync_note_first_admissions (
             project_id TEXT NOT NULL,
             work_id TEXT NOT NULL,
             note_id TEXT NOT NULL,
             record_id TEXT NOT NULL,
             position INTEGER NOT NULL CHECK(position > 0),
             note_index INTEGER NOT NULL CHECK(note_index >= 0),
             note_json BLOB NOT NULL,
             PRIMARY KEY(project_id, work_id, note_id)
         ) STRICT;",
    )?;
    Ok(())
}

/// Applies one planning append to the view, in the caller's transaction.
pub(in crate::storage::work) fn record_on(
    connection: &Connection,
    project: &str,
    position: i64,
    object: &CanonicalObject,
) -> Result<(), StoreError> {
    let planning = object.decode::<TaskSyncImportPlanning>()?;
    apply(
        &mut SqlView(connection),
        project,
        position,
        object.key(),
        &planning,
    )
}

/// The latest baseline head of `project`, if it was ever enrolled.
pub(in crate::storage::work) fn head(
    connection: &Connection,
    project: &ProjectId,
) -> Result<Option<BaselineHead>, StoreError> {
    SqlView(connection).head(&project.0)
}

/// Keyed O(1) lookup of the latest admitted document that included notes for `work_id`.
pub(in crate::storage::work) fn last_noted_document(
    connection: &Connection,
    project: &ProjectId,
    id: WorkId,
) -> Result<Option<(ObjectId, TaskDocument)>, StoreError> {
    let found: Option<(String, Vec<u8>)> = connection
        .query_row(
            "SELECT record_id, document FROM work_task_sync_last_noted
             WHERE project_id = ?1 AND work_id = ?2",
            params![project.0, id.0.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    found
        .map(|(record_id, bytes)| {
            let record = parse_record(record_id)?;
            let document: TaskDocument = serde_json::from_slice(&bytes)?;
            Ok((record, document))
        })
        .transpose()
}

const DECISION_FIRST_ADMISSION_PREFIX: &str = "decision:";
const DECISION_FIRST_ADMISSION_UPPER: &str = "decision;";

fn decision_admission_key(id: &ObjectId) -> String {
    format!("{DECISION_FIRST_ADMISSION_PREFIX}{}", id.as_str())
}

fn parse_first_admission_key(stored: String) -> Result<String, StoreError> {
    if let Some(raw_id) = stored.strip_prefix(DECISION_FIRST_ADMISSION_PREFIX) {
        parse_record(raw_id.to_owned())?;
        Ok(stored)
    } else {
        parse_record(stored.clone())?;
        Ok(stored)
    }
}

/// Keyed O(1) lookup of one admitted shared planning decision for `(project, id, decision_id)`
/// from `work_task_sync_note_first_admissions` (strictly disjoint from ordinary note IDs
/// via the `"decision:"` key prefix and never touching `work_task_sync_admitted_notes`).
pub(in crate::storage::work) fn admitted_decision(
    connection: &Connection,
    project: &ProjectId,
    id: WorkId,
    decision_id: &ObjectId,
) -> Result<Option<crate::task_sync::notes::SharedDecision>, StoreError> {
    let mut statement = connection.prepare_cached(
        "SELECT note_json
         FROM work_task_sync_note_first_admissions
         WHERE project_id = ?1
           AND work_id = ?2
           AND note_id = ?3",
    )?;
    let key = decision_admission_key(decision_id);
    let bytes: Option<Vec<u8>> = statement
        .query_row(params![project.0, id.0.to_string(), key], |row| row.get(0))
        .optional()?;
    #[cfg(test)]
    super::super::cost::sql("admitted_decision_pk", &statement);
    let Some(bytes) = bytes else {
        return Ok(None);
    };
    let decision: crate::task_sync::notes::SharedDecision = serde_json::from_slice(&bytes)?;
    if decision.id != *decision_id {
        return Err(invalid(
            "admitted decision record differs from decision identity",
        ));
    }
    Ok(Some(decision))
}

/// Keyed B-tree prefix seek (`note_id >= 'decision:' AND note_id < 'decision;'`)
/// returning every admitted shared planning decision ever recorded for `(project, id)`
/// across arbitrary restriction or withdrawal cycles, touching zero ordinary-note rows
/// and zero planning-member rows when a task has no decisions.
pub(in crate::storage::work) fn admitted_decisions(
    connection: &Connection,
    project: &ProjectId,
    id: WorkId,
) -> Result<Vec<crate::task_sync::notes::SharedDecision>, StoreError> {
    let mut statement = connection.prepare_cached(
        "SELECT note_json
         FROM work_task_sync_note_first_admissions
         WHERE project_id = ?1
           AND work_id = ?2
           AND note_id >= ?3
           AND note_id < ?4
         ORDER BY note_id",
    )?;
    let rows = statement
        .query_map(
            params![
                project.0,
                id.0.to_string(),
                DECISION_FIRST_ADMISSION_PREFIX,
                DECISION_FIRST_ADMISSION_UPPER,
            ],
            |row| row.get::<_, Vec<u8>>(0),
        )?
        .collect::<Result<Vec<_>, _>>()?;
    #[cfg(test)]
    super::super::cost::sql("admitted_decisions_scan", &statement);
    let mut decisions = Vec::with_capacity(rows.len());
    for bytes in rows {
        decisions.push(serde_json::from_slice(&bytes)?);
    }
    Ok(decisions)
}

/// Keyed O(1) existence check for any admitted shared planning decision on `(project, id)`.
pub(in crate::storage::work) fn has_admitted_decisions(
    connection: &Connection,
    project: &ProjectId,
    id: WorkId,
) -> Result<bool, StoreError> {
    Ok(connection
        .prepare_cached(
            "SELECT EXISTS(
                 SELECT 1 FROM work_task_sync_note_first_admissions
                 WHERE project_id = ?1
                   AND work_id = ?2
                   AND note_id >= ?3
                   AND note_id < ?4
             )",
        )?
        .query_row(
            params![
                project.0,
                id.0.to_string(),
                DECISION_FIRST_ADMISSION_PREFIX,
                DECISION_FIRST_ADMISSION_UPPER,
            ],
            |row| row.get::<_, bool>(0),
        )?)
}

/// Keyed O(1) point check whether `note_id` is currently recorded as withdrawn for `work_id`.
pub(in crate::storage::work) fn is_note_withdrawn(
    connection: &Connection,
    project: &ProjectId,
    id: WorkId,
    note_id: &ObjectId,
) -> Result<bool, StoreError> {
    let mut statement = connection.prepare_cached(
        "SELECT EXISTS(
             SELECT 1 FROM work_task_sync_withdrawn_notes
             WHERE project_id = ?1 AND work_id = ?2 AND note_id = ?3
         )",
    )?;
    Ok(statement.query_row(
        params![project.0.as_str(), id.0.to_string(), note_id.as_str()],
        |row| row.get::<_, bool>(0),
    )?)
}

/// Note disclosure stays bound to the admitted exchange baseline. Machine
/// aliases remain local to each host and are not part of this comparison.
pub(super) fn validate_note_selection(
    connection: &Connection,
    project: &ProjectId,
    include_notes: bool,
) -> Result<(), StoreError> {
    if head(connection, project)?.is_some_and(|head| head.include_notes != include_notes) {
        return Err(TaskSyncRefusal::DivergentPlanning
            .invalid("task folder export note selection differs from its complete baseline"));
    }
    Ok(())
}

/// One task's latest baseline entry: the record and project-feed position
/// that set it, and its document, or `None` once the task left the exchange.
/// A task with no entry was never shared.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(in crate::storage::work) struct BaselineEntry {
    pub record: ObjectId,
    pub position: i64,
    pub document: Option<TaskDocument>,
    pub leaf: Option<[u8; 32]>,
}

/// The baseline entries of exactly `ids`: one keyed row read each, whatever
/// the size of the membership. Doctor owns full feed-provenance, leaf-hash,
/// and canonical record replay verification.
pub(in crate::storage::work) fn entries(
    connection: &Connection,
    project: &ProjectId,
    ids: impl IntoIterator<Item = WorkId>,
) -> Result<BTreeMap<WorkId, BaselineEntry>, StoreError> {
    let mut view = SqlView(connection);
    let mut found = BTreeMap::new();
    for id in ids {
        let Some(row) = view.row(&project.0, id)? else {
            continue;
        };
        let document = row
            .document
            .as_deref()
            .map(serde_json::from_slice::<TaskDocument>)
            .transpose()
            .map_err(|error| {
                invalid(format!(
                    "task folder baseline entry for {} does not decode: {error}",
                    id.0
                ))
            })?;
        let consistent = match &document {
            Some(document) => document.id == id && row.leaf.is_some(),
            None => row.leaf.is_none(),
        };
        if !consistent {
            return Err(invalid(format!(
                "task folder baseline entry for {} does not match its task",
                id.0
            )));
        }
        found.insert(
            id,
            BaselineEntry {
                record: row.record,
                position: row.position,
                document,
                leaf: row.leaf,
            },
        );
    }
    Ok(found)
}

/// The tasks that left the exchange of `project`.
pub(in crate::storage::work) fn retired(
    connection: &Connection,
    project: &ProjectId,
) -> Result<BTreeSet<WorkId>, StoreError> {
    // The partial index serves this read, so it costs the retired rows only.
    connection
        .prepare(
            "SELECT work_id FROM work_task_sync_baseline
             INDEXED BY work_task_sync_baseline_retired
             WHERE project_id = ?1 AND document IS NULL",
        )?
        .query_map([&project.0], |row| row.get::<_, String>(0))?
        .map(|row| parse_work_id(&row?))
        .collect()
}

/// Which of `ids` the exchange retired, one keyed read each, so the cost
/// follows the ids asked about and never the project's removal history.
pub(in crate::storage::work) fn retired_among(
    connection: &Connection,
    project: &ProjectId,
    ids: impl IntoIterator<Item = WorkId>,
) -> Result<BTreeSet<WorkId>, StoreError> {
    let mut statement = connection.prepare(
        "SELECT 1 FROM work_task_sync_baseline
         WHERE project_id = ?1 AND work_id = ?2 AND document IS NULL",
    )?;
    let mut retired = BTreeSet::new();
    for id in ids {
        if statement.exists(rusqlite::params![project.0, id.0.to_string()])? {
            retired.insert(id);
        }
    }
    Ok(retired)
}

/// The complete latest baseline of `project`. Only a complete-folder
/// exchange, which compares the whole folder, reads every member. Doctor's
/// comparison with a replay of the records stays the check that the view,
/// its leaf hashes, and its head fingerprint match canonical history.
pub(in crate::storage::work) fn load(
    connection: &Connection,
    project: &ProjectId,
) -> Result<Option<Baseline>, StoreError> {
    let Some(head) = head(connection, project)? else {
        return Ok(None);
    };
    let rows = connection
        .prepare(
            "SELECT work_id, document FROM work_task_sync_baseline
             WHERE project_id = ?1 AND document IS NOT NULL
             ORDER BY work_id",
        )?
        .query_map([&project.0], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut tasks = Vec::with_capacity(rows.len());
    for (work_id, document) in rows {
        let id = parse_work_id(&work_id)?;
        let document = serde_json::from_slice::<TaskDocument>(&document)?;
        if document.id != id {
            return Err(invalid(format!(
                "task folder baseline entry for {} does not match its task",
                id.0
            )));
        }
        tasks.push(document);
    }
    let mut tree = TaskTree {
        project: ProjectDocument {
            format: FORMAT.into(),
            project_id: project.clone(),
            notes_included: head.include_notes,
        },
        tasks,
    };
    tree.tasks.sort_by_key(|task| task.id.0);
    Ok(Some(Baseline { head, tree }))
}

/// Appends one baseline record of `changes` against `previous`, which must
/// be the current head, and applies it to the view. Reads and writes the
/// changed tasks' entries alone, whatever the size of the membership.
pub(in crate::storage::work) fn append(
    transaction: &rusqlite::Transaction<'_>,
    project: &ProjectId,
    previous: Option<ObjectId>,
    changes: BTreeMap<WorkId, Option<TaskDocument>>,
    export_basis: Option<&str>,
    profile: &crate::task_sync::progress::ExportProfile,
    now: DateTime<Utc>,
) -> Result<ObjectId, StoreError> {
    append_retiring(
        transaction,
        project,
        previous,
        changes,
        BTreeSet::new(),
        export_basis,
        profile,
        now,
    )
}

/// [`append`], also retiring `retired_unshared`: removals among `changes` of
/// tasks this host published since its last import, which never joined the
/// baseline but must stay out of every later export.
#[allow(
    clippy::too_many_arguments,
    reason = "the baseline record's own fields beside the unshared retirements"
)]
pub(in crate::storage::work) fn append_retiring(
    transaction: &rusqlite::Transaction<'_>,
    project: &ProjectId,
    previous: Option<ObjectId>,
    changes: BTreeMap<WorkId, Option<TaskDocument>>,
    retired_unshared: BTreeSet<WorkId>,
    export_basis: Option<&str>,
    profile: &crate::task_sync::progress::ExportProfile,
    now: DateTime<Utc>,
) -> Result<ObjectId, StoreError> {
    let planning = TaskSyncImportPlanning {
        project_id: project.clone(),
        previous,
        inventory_root: next_root(transaction, project, &changes)?,
        changes,
        export_basis: export_basis.map(str::to_owned),
        profile: profile.clone(),
        created_at: now,
        retired_unshared,
    };
    let object = CanonicalObject::mint(&planning)?;
    append_object(transaction, &object)
}

/// Records the durable canonical per-task planning membership and admitted-note
/// rows for one admitted `task_sync_import_planning` project-feed entry in the
/// caller's transaction.
pub(in crate::storage) fn record_planning_members_on(
    connection: &Connection,
    project: &str,
    position: i64,
    object: &CanonicalObject,
) -> Result<(), StoreError> {
    let planning: TaskSyncImportPlanning = object.decode()?;
    if planning.project_id.0 != project {
        return Err(invalid("task folder planning belongs to another project"));
    }
    let mut insert_member = connection.prepare_cached(
        "INSERT INTO work_task_sync_planning_members
             (project_id, work_id, position, record_id, document_json, include_notes)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
    )?;
    let mut insert_note = connection.prepare_cached(
        "INSERT OR IGNORE INTO work_task_sync_admitted_notes
             (project_id, work_id, note_id, record_id, note_index, note_json)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
    )?;
    let mut prior_planning_note = connection.prepare_cached(
        "SELECT EXISTS(
             SELECT 1
             FROM work_task_sync_shared_identity_members AS identity
             JOIN work_feed_entries AS entry
               ON entry.feed_kind = 'project'
              AND entry.feed_id = ?1
              AND entry.object_id = identity.record_id
              AND entry.object_kind = 'task_sync_import_planning'
             WHERE identity.family = 'note'
               AND identity.machine = ''
               AND identity.value = ?2
               AND identity.work_id = ?3
               AND identity.record_id != ?4
         )",
    )?;
    let include_notes_flag = i64::from(planning.profile.include_notes);
    for (&id, change) in &planning.changes {
        let work_id = id.0.to_string();
        let document_json = change.as_ref().map(serde_json::to_vec).transpose()?;
        insert_member.execute(params![
            project,
            work_id,
            position,
            object.key().as_str(),
            document_json,
            include_notes_flag,
        ])?;
        if let Some(document) = change {
            for (note_index, note) in document.notes.iter().enumerate() {
                let note_index_i64 = i64::try_from(note_index)
                    .map_err(|_| invalid("shared note index exceeds SQLite range"))?;
                let note_json = serde_json::to_vec(note)?;
                let inserted = insert_note.execute(params![
                    project,
                    work_id,
                    note.id.as_str(),
                    object.key().as_str(),
                    note_index_i64,
                    note_json,
                ])?;
                if inserted > 0
                    && prior_planning_note.query_row(
                        params![project, note.id.as_str(), work_id, object.key().as_str()],
                        |row| row.get::<_, bool>(0),
                    )?
                {
                    return Err(invalid(
                        "admitted note table is missing an admitted shared note",
                    ));
                }
            }
        }
    }
    Ok(())
}

/// Backfills durable `work_task_sync_planning_members` from canonical
/// `work_feed_entries` and `objects` during explicit migration import from a
/// pre-fence export that predates the table. Returns the number of rows written.
pub(in crate::storage) fn backfill_planning_members_on(
    connection: &Connection,
) -> Result<u64, StoreError> {
    let mut statement = connection.prepare(
        "SELECT entry.feed_id, entry.position, entry.object_id, object.canonical_json
         FROM work_feed_entries entry
         JOIN objects object ON object.object_id = entry.object_id
         WHERE entry.feed_kind = 'project'
           AND entry.object_kind = 'task_sync_import_planning'
         ORDER BY entry.feed_id, entry.position",
    )?;
    let mut entries = statement.query([])?;
    let mut insert = connection.prepare(
        "INSERT INTO work_task_sync_planning_members
             (project_id, work_id, position, record_id, document_json, include_notes)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
    )?;
    let mut written = 0u64;
    while let Some(entry) = entries.next()? {
        let project = entry.get::<_, String>(0)?;
        let position = entry.get::<_, i64>(1)?;
        let object_id = parse_record(entry.get::<_, String>(2)?)?;
        let bytes = entry.get::<_, Vec<u8>>(3)?;
        let planning = CanonicalObject::decode_bytes::<TaskSyncImportPlanning>(&bytes)?;
        if planning.project_id.0 != project {
            return Err(invalid("task folder planning belongs to another project"));
        }
        let include_notes_flag = i64::from(planning.profile.include_notes);
        for (&id, change) in &planning.changes {
            let document_json = change.as_ref().map(serde_json::to_vec).transpose()?;
            written += u64::try_from(insert.execute(params![
                project.as_str(),
                id.0.to_string(),
                position,
                object_id.as_str(),
                document_json,
                include_notes_flag,
            ])?)
            .unwrap_or(0);
        }
    }
    Ok(written)
}

/// Backfills durable `work_task_sync_admitted_notes` from canonical
/// `work_feed_entries` and `objects` during explicit migration import from a
/// pre-fence export that predates the table. Returns the number of rows written.
pub(in crate::storage) fn backfill_admitted_notes_on(
    connection: &Connection,
) -> Result<u64, StoreError> {
    let mut statement = connection.prepare(
        "SELECT entry.feed_id, entry.position, entry.object_id, object.canonical_json
         FROM work_feed_entries entry
         JOIN objects object ON object.object_id = entry.object_id
         WHERE entry.feed_kind = 'project'
           AND entry.object_kind = 'task_sync_import_planning'
         ORDER BY entry.feed_id, entry.position",
    )?;
    let mut entries = statement.query([])?;
    let mut insert = connection.prepare(
        "INSERT OR IGNORE INTO work_task_sync_admitted_notes
             (project_id, work_id, note_id, record_id, note_index, note_json)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
    )?;
    let mut written = 0u64;
    while let Some(entry) = entries.next()? {
        let project = entry.get::<_, String>(0)?;
        let _position = entry.get::<_, i64>(1)?;
        let object_id = parse_record(entry.get::<_, String>(2)?)?;
        let bytes = entry.get::<_, Vec<u8>>(3)?;
        let planning = CanonicalObject::decode_bytes::<TaskSyncImportPlanning>(&bytes)?;
        if planning.project_id.0 != project {
            return Err(invalid("task folder planning belongs to another project"));
        }
        for (&id, change) in &planning.changes {
            if let Some(document) = change {
                let work_id = id.0.to_string();
                for (note_index, note) in document.notes.iter().enumerate() {
                    let note_index_i64 = i64::try_from(note_index)
                        .map_err(|_| invalid("shared note index exceeds SQLite range"))?;
                    let note_json = serde_json::to_vec(note)?;
                    written += u64::try_from(insert.execute(params![
                        project.as_str(),
                        work_id.as_str(),
                        note.id.as_str(),
                        object_id.as_str(),
                        note_index_i64,
                        note_json,
                    ])?)
                    .unwrap_or(0);
                }
            }
        }
    }
    Ok(written)
}

/// Append a caller's already frozen local baseline identity through the same
/// feed and projection owner. The feed projector validates the exact current
/// predecessor and recomputes membership; this grants no planning admission.
pub(in crate::storage::work) fn append_object(
    transaction: &rusqlite::Transaction<'_>,
    object: &CanonicalObject,
) -> Result<ObjectId, StoreError> {
    let planning: TaskSyncImportPlanning = object.decode()?;
    crate::storage::SqliteStore::insert_object(transaction, IMPORT_PLANNING_KIND, object)?;
    super::super::feeds::append_to_project_feed(
        transaction,
        &planning.project_id,
        IMPORT_PLANNING_KIND,
        object,
    )?;
    Ok(object.key().clone())
}

/// The membership fingerprint after `changes`, from the current head and the
/// changed tasks' entries alone.
pub(in crate::storage::work) fn next_root(
    connection: &Connection,
    project: &ProjectId,
    changes: &BTreeMap<WorkId, Option<TaskDocument>>,
) -> Result<String, StoreError> {
    let mut view = SqlView(connection);
    let mut root = match view.head(&project.0)? {
        Some(head) => Root::parse(&head.inventory_root)
            .ok_or_else(|| invalid("task folder baseline head has an invalid root"))?,
        None => Root::ZERO,
    };
    for (id, change) in changes {
        if let Some(leaf) = view.row(&project.0, *id)?.and_then(|stored| stored.leaf) {
            root = root.sub(&leaf);
        }
        if let Some(document) = change {
            root = root.add(&leaf(document)?);
        }
    }
    Ok(root.hex())
}

/// Rebuilds both tables by replaying every planning record in feed order,
/// naming each record it cannot apply so that the caller refuses the whole
/// repair with every such record listed.
pub(in crate::storage::work) fn rebuild(
    connection: &Connection,
) -> Result<Vec<String>, StoreError> {
    let (derived, findings) = derive(connection)?;
    connection.execute("DELETE FROM work_task_sync_baseline", [])?;
    connection.execute("DELETE FROM work_task_sync_baseline_heads", [])?;
    connection.execute("DELETE FROM work_task_sync_last_noted", [])?;
    connection.execute("DELETE FROM work_task_sync_withdrawn_notes", [])?;
    connection.execute("DELETE FROM work_task_sync_note_first_admissions", [])?;
    let mut view = SqlView(connection);
    for ((project, id), row) in &derived.rows {
        view.put_row(project, *id, row)?;
    }
    for (project, head) in &derived.heads {
        view.put_head(project, head)?;
    }
    for ((project, id), (record, bytes)) in &derived.last_noted {
        view.put_last_noted(project, *id, record, bytes)?;
    }
    for ((project, id), withdrawn) in &derived.withdrawn_notes {
        view.apply_withdrawn_notes_delta(project, *id, withdrawn, &BTreeSet::new())?;
    }
    for ((project, id, note_key), row) in &derived.note_first_admissions {
        view.put_first_note_admission(project, *id, note_key, row)?;
    }
    Ok(findings)
}

/// Compares the stored view with a replay of the records.
pub(in crate::storage::work) fn verify(
    connection: &Connection,
    checked: &mut usize,
    invalid: &mut Vec<String>,
) -> Result<(), StoreError> {
    let (expected, findings) = derive(connection)?;
    invalid.extend(findings);
    let actual = match stored(connection) {
        Ok(view) => view,
        Err(StoreError::Sqlite(error)) => return Err(error.into()),
        Err(error) => {
            invalid.push(crate::storage::decode_failure_label(
                "work_task_sync_baseline:unreadable".into(),
                &error,
            ));
            verify_durable_planning_tables(connection, checked, invalid)?;
            return Ok(());
        }
    };
    let keys = expected
        .rows
        .keys()
        .chain(actual.rows.keys())
        .collect::<BTreeSet<_>>();
    // One check per row and per head either side holds.
    for key in keys {
        *checked += 1;
        if expected.rows.get(key) != actual.rows.get(key) {
            invalid.push(format!("work_task_sync_baseline:{}:{}", key.0, key.1.0));
        }
    }
    let projects = expected
        .heads
        .keys()
        .chain(actual.heads.keys())
        .collect::<BTreeSet<_>>();
    for project in projects {
        *checked += 1;
        if expected.heads.get(project) != actual.heads.get(project) {
            invalid.push(format!("work_task_sync_baseline_heads:{project}"));
        }
    }
    let noted_keys = expected
        .last_noted
        .keys()
        .chain(actual.last_noted.keys())
        .collect::<BTreeSet<_>>();
    for key in noted_keys {
        *checked += 1;
        if expected.last_noted.get(key) != actual.last_noted.get(key) {
            invalid.push(format!("work_task_sync_last_noted:{}:{}", key.0, key.1.0));
        }
    }
    let withdrawn_keys = expected
        .withdrawn_notes
        .keys()
        .chain(actual.withdrawn_notes.keys())
        .collect::<BTreeSet<_>>();
    for key in withdrawn_keys {
        *checked += 1;
        let expected_set = expected.withdrawn_notes.get(key);
        let actual_set = actual.withdrawn_notes.get(key);
        let empty = BTreeSet::new();
        if expected_set.unwrap_or(&empty) != actual_set.unwrap_or(&empty) {
            invalid.push(format!(
                "work_task_sync_withdrawn_notes:{}:{}",
                key.0, key.1.0
            ));
        }
    }
    let first_admission_keys = expected
        .note_first_admissions
        .keys()
        .chain(actual.note_first_admissions.keys())
        .collect::<BTreeSet<_>>();
    for key in first_admission_keys {
        *checked += 1;
        if expected.note_first_admissions.get(key) != actual.note_first_admissions.get(key) {
            invalid.push(format!(
                "work_task_sync_note_first_admissions:{}:{}:{}",
                key.0, key.1.0, key.2
            ));
        }
    }
    verify_durable_planning_tables(connection, checked, invalid)?;
    Ok(())
}

#[derive(Debug, Eq, PartialEq)]
struct DurableAdmittedNoteRecord {
    record_id: String,
    note_index: i64,
    note: Option<crate::task_sync::notes::SharedNote>,
}

#[derive(Debug, Eq, PartialEq)]
struct DurablePlanningMemberRecord {
    record_id: String,
    include_notes: bool,
    /// `Ok(Some(doc))` for a member document, `Ok(None)` for a tombstone, or
    /// `Err(())` when stored `document_json` failed to decode.
    document: Result<Option<TaskDocument>, ()>,
}

type DurablePlanningMemberMap = BTreeMap<(String, String, i64), DurablePlanningMemberRecord>;
type DurableAdmittedNoteMap = BTreeMap<(String, String, String), DurableAdmittedNoteRecord>;

/// Independently derives and verifies durable `work_task_sync_planning_members`
/// and `work_task_sync_admitted_notes` from every canonical planning feed entry
/// using exact canonical text keys, unaffected by baseline chain `apply()` errors.
fn verify_durable_planning_tables(
    connection: &Connection,
    checked: &mut usize,
    invalid: &mut Vec<String>,
) -> Result<(), StoreError> {
    let mut expected_members: DurablePlanningMemberMap = BTreeMap::new();
    let mut expected_notes: DurableAdmittedNoteMap = BTreeMap::new();
    let mut statement = connection.prepare(
        "SELECT entry.feed_id, entry.position, entry.object_id, object.canonical_json
         FROM work_feed_entries entry
         JOIN objects object ON object.object_id = entry.object_id
         WHERE entry.feed_kind = 'project'
           AND entry.object_kind = 'task_sync_import_planning'
         ORDER BY entry.feed_id, entry.position",
    )?;
    let mut entries = statement.query([])?;
    while let Some(entry) = entries.next()? {
        let project = entry.get::<_, String>(0)?;
        let position = entry.get::<_, i64>(1)?;
        let object_id = entry.get::<_, String>(2)?;
        let bytes = entry.get::<_, Vec<u8>>(3)?;
        let decoded = parse_record(object_id.clone()).and_then(|id| {
            let planning =
                CanonicalObject::decode_bytes_syntax_first::<TaskSyncImportPlanning>(&id, &bytes)?;
            Ok((id, planning))
        });
        let (id, planning) = match decoded {
            Ok(pair) => pair,
            Err(error) => {
                *checked += 1;
                invalid.push(crate::storage::decode_failure_label(
                    format!("work_task_sync_planning_members:undecodable:{project}:{position}"),
                    &error,
                ));
                continue;
            }
        };
        if planning.project_id.0 != project {
            *checked += 1;
            invalid.push(format!(
                "work_task_sync_planning_members:project_mismatch:{project}:{position}:{object_id}"
            ));
            continue;
        }
        let record_str = id.as_str().to_owned();
        let include_notes = planning.profile.include_notes;
        for (&work_id, change) in &planning.changes {
            let work_str = work_id.0.to_string();
            expected_members.insert(
                (project.clone(), work_str.clone(), position),
                DurablePlanningMemberRecord {
                    record_id: record_str.clone(),
                    include_notes,
                    document: Ok(change.clone()),
                },
            );
            if let Some(document) = change {
                for (note_index, note) in document.notes.iter().enumerate() {
                    let key = (
                        project.clone(),
                        work_str.clone(),
                        note.id.as_str().to_owned(),
                    );
                    if let std::collections::btree_map::Entry::Vacant(slot) =
                        expected_notes.entry(key)
                    {
                        let note_index_i64 = i64::try_from(note_index)
                            .map_err(|_| self::invalid("shared note index exceeds SQLite range"))?;
                        slot.insert(DurableAdmittedNoteRecord {
                            record_id: record_str.clone(),
                            note_index: note_index_i64,
                            note: Some(note.clone()),
                        });
                    }
                }
            }
        }
    }

    let actual_members = stored_planning_members(connection)?;
    let member_keys = expected_members
        .keys()
        .chain(actual_members.keys())
        .collect::<BTreeSet<_>>();
    for key in member_keys {
        *checked += 1;
        if expected_members.get(key) != actual_members.get(key) {
            invalid.push(format!(
                "work_task_sync_planning_members:{}:{}:{}",
                key.0, key.1, key.2
            ));
        }
    }

    let actual_notes = stored_admitted_notes(connection)?;
    let note_keys = expected_notes
        .keys()
        .chain(actual_notes.keys())
        .collect::<BTreeSet<_>>();
    for key in note_keys {
        *checked += 1;
        if expected_notes.get(key) != actual_notes.get(key) {
            invalid.push(format!(
                "work_task_sync_admitted_notes:{}:{}:{}",
                key.0, key.1, key.2
            ));
        }
    }
    Ok(())
}

fn stored_planning_members(
    connection: &Connection,
) -> Result<DurablePlanningMemberMap, StoreError> {
    let mut rows_map = BTreeMap::new();
    let rows = connection
        .prepare(
            "SELECT project_id, work_id, position, record_id, document_json, include_notes
             FROM work_task_sync_planning_members",
        )?
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<Vec<u8>>>(4)?,
                row.get::<_, i64>(5)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    for (project, work_id, position, record_id, document_json, include_notes) in rows {
        let document = match document_json {
            Some(bytes) => serde_json::from_slice::<TaskDocument>(&bytes)
                .map(Some)
                .map_err(|_| ()),
            None => Ok(None),
        };
        rows_map.insert(
            (project, work_id, position),
            DurablePlanningMemberRecord {
                record_id,
                include_notes: include_notes != 0,
                document,
            },
        );
    }
    Ok(rows_map)
}

fn stored_admitted_notes(connection: &Connection) -> Result<DurableAdmittedNoteMap, StoreError> {
    let mut rows_map = DurableAdmittedNoteMap::new();
    let rows = connection
        .prepare(
            "SELECT project_id, work_id, note_id, record_id, note_index, note_json
             FROM work_task_sync_admitted_notes",
        )?
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, Vec<u8>>(5)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    for (project, work_id, note_id, record_id, note_index, note_json) in rows {
        let note = serde_json::from_slice::<crate::task_sync::notes::SharedNote>(&note_json).ok();
        rows_map.insert(
            (project, work_id, note_id),
            DurableAdmittedNoteRecord {
                record_id,
                note_index,
                note,
            },
        );
    }
    Ok(rows_map)
}

/// The leaf one member contributes to the membership fingerprint: the
/// fingerprint of its exported file, path included.
pub(in crate::storage::work) fn leaf(document: &TaskDocument) -> Result<[u8; 32], StoreError> {
    crate::task_sync::inventory::leaf(document)
}

/// The membership fingerprint of a complete tree, computed from scratch.
pub(in crate::storage::work) fn tree_root(tree: &TaskTree) -> Result<String, StoreError> {
    let mut root = Root::ZERO;
    for task in &tree.tasks {
        root = root.add(&leaf(task)?);
    }
    Ok(root.hex())
}

/// One stored row: the canonical document bytes and their leaf.
#[derive(Clone, Debug, Eq, PartialEq)]
struct StoredRow {
    record: ObjectId,
    position: i64,
    document: Option<Vec<u8>>,
    leaf: Option<[u8; 32]>,
}

#[cfg(test)]
thread_local! {
    pub(crate) static WITHDRAWN_NOTE_WRITES: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

/// Where the replay reads and writes: the stored tables on the hot path, or
/// memory for repair and the doctor.
trait View {
    fn head(&mut self, project: &str) -> Result<Option<BaselineHead>, StoreError>;
    fn row(&mut self, project: &str, id: WorkId) -> Result<Option<StoredRow>, StoreError>;
    fn put_row(&mut self, project: &str, id: WorkId, row: &StoredRow) -> Result<(), StoreError>;
    fn put_head(&mut self, project: &str, head: &BaselineHead) -> Result<(), StoreError>;
    fn last_noted(
        &mut self,
        project: &str,
        id: WorkId,
    ) -> Result<Option<(ObjectId, Vec<u8>)>, StoreError>;
    fn put_last_noted(
        &mut self,
        project: &str,
        id: WorkId,
        record: &ObjectId,
        bytes: &[u8],
    ) -> Result<(), StoreError>;
    fn apply_withdrawn_notes_delta(
        &mut self,
        project: &str,
        id: WorkId,
        added: &BTreeSet<ObjectId>,
        restored: &BTreeSet<ObjectId>,
    ) -> Result<(), StoreError>;
    fn put_first_note_admission(
        &mut self,
        project: &str,
        id: WorkId,
        note_key: &str,
        row: &FirstNoteAdmissionRow,
    ) -> Result<(), StoreError>;
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct FirstNoteAdmissionRow {
    record: ObjectId,
    position: i64,
    note_index: usize,
    note_json: Vec<u8>,
}

/// Applies one record: its predecessor must be the head, a departure must
/// name a current member, and the record's fingerprint must equal the head's
/// updated for exactly its changes. Every check runs before the first write,
/// so a refused record leaves the view as it was.
fn apply(
    view: &mut impl View,
    project: &str,
    position: i64,
    record: &ObjectId,
    planning: &TaskSyncImportPlanning,
) -> Result<(), StoreError> {
    planning.validate(&ProjectId(project.into()))?;
    let head = view.head(project)?;
    if planning.previous.as_ref() != head.as_ref().map(|head| &head.record) {
        return Err(TaskSyncRefusal::BaselineHeadMoved.invalid(format!(
            "task folder baseline names {} as its predecessor, but the latest baseline is {}",
            planning
                .previous
                .as_ref()
                .map_or("none".into(), ToString::to_string),
            head.as_ref()
                .map_or("none".into(), |head| head.record.to_string()),
        )));
    }
    if head
        .as_ref()
        .is_some_and(|head| head.include_notes != planning.profile.include_notes)
    {
        return Err(TaskSyncRefusal::DivergentPlanning
            .invalid("task folder baseline note selection differs from its predecessor"));
    }
    let mut root = match &head {
        Some(head) => Root::parse(&head.inventory_root)
            .ok_or_else(|| invalid("task folder baseline head has an invalid root"))?,
        None => Root::ZERO,
    };
    let mut staged = Vec::with_capacity(planning.changes.len());
    for (id, change) in &planning.changes {
        let previous = view.row(project, *id)?;
        if let Some(leaf) = previous.as_ref().and_then(|row| row.leaf) {
            root = root.sub(&leaf);
        }
        let (document, leaf) = match change {
            Some(document) => (
                Some(serde_json::to_vec(document)?),
                Some(self::leaf(document)?),
            ),
            None if previous.as_ref().is_some_and(|row| row.leaf.is_some()) => (None, None),
            // Retired although it never joined: the root has nothing to drop.
            None if previous.is_none() && planning.retired_unshared.contains(id) => (None, None),
            None => {
                return Err(invalid(format!(
                    "task folder baseline retires {}, which is not a member",
                    id.0
                )));
            }
        };
        if let Some(leaf) = &leaf {
            root = root.add(leaf);
        }
        staged.push((
            *id,
            StoredRow {
                record: record.clone(),
                position,
                document,
                leaf,
            },
        ));
    }
    if root.hex() != planning.inventory_root {
        return Err(invalid(
            "task folder baseline fingerprint does not match its changes",
        ));
    }
    for (id, row) in &staged {
        view.put_row(project, *id, row)?;
        if let Some(Some(document)) = planning.changes.get(id)
            && !document.decisions.is_empty()
        {
            for (decision_index, decision) in document.decisions.iter().enumerate() {
                let decision_json = serde_json::to_vec(decision)?;
                view.put_first_note_admission(
                    project,
                    *id,
                    &decision_admission_key(&decision.id),
                    &FirstNoteAdmissionRow {
                        record: record.clone(),
                        position,
                        note_index: decision_index,
                        note_json: decision_json,
                    },
                )?;
            }
        }
        if planning.profile.include_notes
            && let Some(bytes) = &row.document
            && let Some(Some(document)) = planning.changes.get(id)
        {
            let previous_notes = match view.last_noted(project, *id)? {
                Some((_, old_bytes)) => {
                    let old_doc: TaskDocument = serde_json::from_slice(&old_bytes)?;
                    old_doc
                        .notes
                        .into_iter()
                        .map(|note| note.id)
                        .collect::<BTreeSet<_>>()
                }
                None => BTreeSet::new(),
            };
            let current_notes = document
                .notes
                .iter()
                .map(|note| note.id.clone())
                .collect::<BTreeSet<_>>();
            let newly_withdrawn = previous_notes
                .difference(&current_notes)
                .cloned()
                .collect::<BTreeSet<_>>();
            let newly_present = current_notes
                .difference(&previous_notes)
                .cloned()
                .collect::<BTreeSet<_>>();
            view.apply_withdrawn_notes_delta(project, *id, &newly_withdrawn, &newly_present)?;
            if !newly_present.is_empty() {
                for (note_index, note) in document.notes.iter().enumerate() {
                    if newly_present.contains(&note.id) {
                        let note_json = serde_json::to_vec(note)?;
                        view.put_first_note_admission(
                            project,
                            *id,
                            note.id.as_str(),
                            &FirstNoteAdmissionRow {
                                record: record.clone(),
                                position,
                                note_index,
                                note_json,
                            },
                        )?;
                    }
                }
            }
            view.put_last_noted(project, *id, record, bytes)?;
        }
    }
    view.put_head(
        project,
        &BaselineHead {
            record: record.clone(),
            position,
            inventory_root: planning.inventory_root.clone(),
            export_basis: planning.export_basis.clone(),
            include_notes: planning.profile.include_notes,
        },
    )
}

struct SqlView<'a>(&'a Connection);

impl View for SqlView<'_> {
    fn head(&mut self, project: &str) -> Result<Option<BaselineHead>, StoreError> {
        self.0
            .query_row(
                "SELECT record_id, position, inventory_root, export_basis, include_notes
                 FROM work_task_sync_baseline_heads WHERE project_id = ?1",
                [project],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, i64>(4)?,
                    ))
                },
            )
            .optional()?
            .map(|(record, position, inventory_root, export_basis, notes)| {
                Ok(BaselineHead {
                    record: parse_record(record)?,
                    position,
                    inventory_root,
                    // The column stores an absent basis as '', which no
                    // full-folder SHA can be.
                    export_basis: (!export_basis.is_empty()).then_some(export_basis),
                    include_notes: notes == 1,
                })
            })
            .transpose()
    }

    fn row(&mut self, project: &str, id: WorkId) -> Result<Option<StoredRow>, StoreError> {
        self.0
            .query_row(
                "SELECT record_id, position, document, leaf FROM work_task_sync_baseline
                 WHERE project_id = ?1 AND work_id = ?2",
                params![project, id.0.to_string()],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, Option<Vec<u8>>>(2)?,
                        row.get::<_, Option<Vec<u8>>>(3)?,
                    ))
                },
            )
            .optional()?
            .map(|(record, position, document, leaf)| stored_row(record, position, document, leaf))
            .transpose()
    }

    fn put_row(&mut self, project: &str, id: WorkId, row: &StoredRow) -> Result<(), StoreError> {
        self.0.execute(
            "INSERT INTO work_task_sync_baseline
                 (project_id, work_id, record_id, position, document, leaf)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(project_id, work_id) DO UPDATE SET
                 record_id = excluded.record_id, position = excluded.position,
                 document = excluded.document, leaf = excluded.leaf",
            params![
                project,
                id.0.to_string(),
                row.record.as_str(),
                row.position,
                row.document,
                row.leaf.map(Vec::from),
            ],
        )?;
        Ok(())
    }

    fn put_head(&mut self, project: &str, head: &BaselineHead) -> Result<(), StoreError> {
        self.0.execute(
            "INSERT INTO work_task_sync_baseline_heads
                 (project_id, record_id, position, inventory_root, export_basis, include_notes)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(project_id) DO UPDATE SET
                 record_id = excluded.record_id, position = excluded.position,
                 inventory_root = excluded.inventory_root,
                 export_basis = excluded.export_basis,
                 include_notes = excluded.include_notes",
            params![
                project,
                head.record.as_str(),
                head.position,
                head.inventory_root,
                head.export_basis.as_deref().unwrap_or(""),
                i64::from(head.include_notes),
            ],
        )?;
        Ok(())
    }

    fn last_noted(
        &mut self,
        project: &str,
        id: WorkId,
    ) -> Result<Option<(ObjectId, Vec<u8>)>, StoreError> {
        self.0
            .query_row(
                "SELECT record_id, document FROM work_task_sync_last_noted
                 WHERE project_id = ?1 AND work_id = ?2",
                params![project, id.0.to_string()],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?)),
            )
            .optional()?
            .map(|(record, bytes)| Ok((parse_record(record)?, bytes)))
            .transpose()
    }

    fn put_last_noted(
        &mut self,
        project: &str,
        id: WorkId,
        record: &ObjectId,
        bytes: &[u8],
    ) -> Result<(), StoreError> {
        self.0.execute(
            "INSERT INTO work_task_sync_last_noted (project_id, work_id, record_id, document)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(project_id, work_id) DO UPDATE SET
                 record_id = excluded.record_id,
                 document = excluded.document",
            params![project, id.0.to_string(), record.as_str(), bytes],
        )?;
        Ok(())
    }

    fn apply_withdrawn_notes_delta(
        &mut self,
        project: &str,
        id: WorkId,
        added: &BTreeSet<ObjectId>,
        restored: &BTreeSet<ObjectId>,
    ) -> Result<(), StoreError> {
        let work_id = id.0.to_string();
        if !added.is_empty() {
            let mut insert = self.0.prepare_cached(
                "INSERT OR IGNORE INTO work_task_sync_withdrawn_notes (project_id, work_id, note_id)
                 VALUES (?1, ?2, ?3)",
            )?;
            for note_id in added {
                #[cfg(test)]
                WITHDRAWN_NOTE_WRITES.with(|count| count.set(count.get().saturating_add(1)));
                insert.execute(params![project, work_id, note_id.as_str()])?;
                super::super::sync_projections::set_shareable_native_note_withdrawn_on(
                    self.0, id, note_id, true,
                )?;
            }
        }
        if !restored.is_empty() {
            let mut delete = self.0.prepare_cached(
                "DELETE FROM work_task_sync_withdrawn_notes
                 WHERE project_id = ?1 AND work_id = ?2 AND note_id = ?3",
            )?;
            for note_id in restored {
                #[cfg(test)]
                WITHDRAWN_NOTE_WRITES.with(|count| count.set(count.get().saturating_add(1)));
                delete.execute(params![project, work_id, note_id.as_str()])?;
                super::super::sync_projections::set_shareable_native_note_withdrawn_on(
                    self.0, id, note_id, false,
                )?;
            }
        }
        Ok(())
    }

    fn put_first_note_admission(
        &mut self,
        project: &str,
        id: WorkId,
        note_key: &str,
        row: &FirstNoteAdmissionRow,
    ) -> Result<(), StoreError> {
        let note_index = i64::try_from(row.note_index)
            .map_err(|_| invalid("shared note index exceeds SQLite range"))?;
        self.0
            .prepare_cached(
                "INSERT OR IGNORE INTO work_task_sync_note_first_admissions
                     (project_id, work_id, note_id, record_id, position, note_index, note_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            )?
            .execute(params![
                project,
                id.0.to_string(),
                note_key,
                row.record.as_str(),
                row.position,
                note_index,
                row.note_json,
            ])?;
        Ok(())
    }
}

#[derive(Default)]
struct MemoryView {
    rows: BTreeMap<(String, WorkId), StoredRow>,
    heads: BTreeMap<String, BaselineHead>,
    last_noted: BTreeMap<(String, WorkId), (ObjectId, Vec<u8>)>,
    withdrawn_notes: BTreeMap<(String, WorkId), BTreeSet<ObjectId>>,
    note_first_admissions: BTreeMap<(String, WorkId, String), FirstNoteAdmissionRow>,
}

impl View for MemoryView {
    fn head(&mut self, project: &str) -> Result<Option<BaselineHead>, StoreError> {
        Ok(self.heads.get(project).cloned())
    }

    fn row(&mut self, project: &str, id: WorkId) -> Result<Option<StoredRow>, StoreError> {
        Ok(self.rows.get(&(project.to_owned(), id)).cloned())
    }

    fn put_row(&mut self, project: &str, id: WorkId, row: &StoredRow) -> Result<(), StoreError> {
        self.rows.insert((project.to_owned(), id), row.clone());
        Ok(())
    }

    fn put_head(&mut self, project: &str, head: &BaselineHead) -> Result<(), StoreError> {
        self.heads.insert(project.to_owned(), head.clone());
        Ok(())
    }

    fn last_noted(
        &mut self,
        project: &str,
        id: WorkId,
    ) -> Result<Option<(ObjectId, Vec<u8>)>, StoreError> {
        Ok(self.last_noted.get(&(project.to_owned(), id)).cloned())
    }

    fn put_last_noted(
        &mut self,
        project: &str,
        id: WorkId,
        record: &ObjectId,
        bytes: &[u8],
    ) -> Result<(), StoreError> {
        self.last_noted
            .insert((project.to_owned(), id), (record.clone(), bytes.to_vec()));
        Ok(())
    }

    fn apply_withdrawn_notes_delta(
        &mut self,
        project: &str,
        id: WorkId,
        added: &BTreeSet<ObjectId>,
        restored: &BTreeSet<ObjectId>,
    ) -> Result<(), StoreError> {
        let key = (project.to_owned(), id);
        if !added.is_empty() {
            let entry = self.withdrawn_notes.entry(key.clone()).or_default();
            for note_id in added {
                #[cfg(test)]
                WITHDRAWN_NOTE_WRITES.with(|count| count.set(count.get().saturating_add(1)));
                entry.insert(note_id.clone());
            }
        }
        if !restored.is_empty()
            && let Some(entry) = self.withdrawn_notes.get_mut(&key)
        {
            for note_id in restored {
                #[cfg(test)]
                WITHDRAWN_NOTE_WRITES.with(|count| count.set(count.get().saturating_add(1)));
                entry.remove(note_id);
            }
            if entry.is_empty() {
                self.withdrawn_notes.remove(&key);
            }
        }
        Ok(())
    }

    fn put_first_note_admission(
        &mut self,
        project: &str,
        id: WorkId,
        note_key: &str,
        row: &FirstNoteAdmissionRow,
    ) -> Result<(), StoreError> {
        self.note_first_admissions
            .entry((project.to_owned(), id, note_key.to_owned()))
            .or_insert_with(|| row.clone());
        Ok(())
    }
}

/// Replays every planning record, project by project in feed order, naming
/// each record that cannot be applied. Only a database failure is an error.
fn derive(connection: &Connection) -> Result<(MemoryView, Vec<String>), StoreError> {
    // The kind is a literal so that the partial planning index serves this
    // read instead of a scan of every project-feed entry.
    // Records are streamed, one in memory at a time.
    let mut statement = connection.prepare(
        "SELECT entry.feed_id, entry.position, entry.object_id, object.canonical_json
         FROM work_feed_entries entry
         JOIN objects object ON object.object_id = entry.object_id
         WHERE entry.feed_kind = 'project'
           AND entry.object_kind = 'task_sync_import_planning'
         ORDER BY entry.feed_id, entry.position",
    )?;
    let mut entries = statement.query([])?;
    let mut view = MemoryView::default();
    let mut findings = Vec::new();
    // A record that cannot be applied breaks its project's chain: the
    // project's later records are not replayed against a wrong head.
    let mut broken = BTreeSet::new();
    while let Some(entry) = entries.next()? {
        let project = entry.get::<_, String>(0)?;
        if broken.contains(&project) {
            continue;
        }
        let position = entry.get::<_, i64>(1)?;
        let object_id = entry.get::<_, String>(2)?;
        let bytes = entry.get::<_, Vec<u8>>(3)?;
        let applied = parse_record(object_id.clone()).and_then(|id| {
            let planning =
                CanonicalObject::decode_bytes_syntax_first::<TaskSyncImportPlanning>(&id, &bytes)?;
            apply(&mut view, &project, position, &id, &planning)
        });
        match applied {
            Ok(()) => {}
            Err(StoreError::Sqlite(error)) => return Err(error.into()),
            Err(error) => {
                findings.push(crate::storage::decode_failure_label(
                    format!("work_task_sync_baseline:underivable:{project}:{object_id}"),
                    &error,
                ));
                broken.insert(project);
            }
        }
    }
    Ok((view, findings))
}

/// Reads both stored tables whole, for the doctor.
fn stored(connection: &Connection) -> Result<MemoryView, StoreError> {
    let mut view = MemoryView::default();
    let rows = connection
        .prepare(
            "SELECT project_id, work_id, record_id, position, document, leaf
             FROM work_task_sync_baseline",
        )?
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, Option<Vec<u8>>>(4)?,
                row.get::<_, Option<Vec<u8>>>(5)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    for (project, work_id, record, position, document, leaf) in rows {
        view.rows.insert(
            (project, parse_work_id(&work_id)?),
            stored_row(record, position, document, leaf)?,
        );
    }
    let projects = connection
        .prepare("SELECT project_id FROM work_task_sync_baseline_heads")?
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    for project in projects {
        if let Some(head) = SqlView(connection).head(&project)? {
            view.heads.insert(project, head);
        }
    }
    let noted_rows = connection
        .prepare("SELECT project_id, work_id, record_id, document FROM work_task_sync_last_noted")?
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Vec<u8>>(3)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    for (project, work_id, record, bytes) in noted_rows {
        view.last_noted.insert(
            (project, parse_work_id(&work_id)?),
            (parse_record(record)?, bytes),
        );
    }
    let withdrawn_rows = connection
        .prepare("SELECT project_id, work_id, note_id FROM work_task_sync_withdrawn_notes")?
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    for (project, work_id, note_id) in withdrawn_rows {
        view.withdrawn_notes
            .entry((project, parse_work_id(&work_id)?))
            .or_default()
            .insert(parse_record(note_id)?);
    }
    let first_rows = connection
        .prepare(
            "SELECT project_id, work_id, note_id, record_id, position, note_index, note_json
             FROM work_task_sync_note_first_admissions",
        )?
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, i64>(5)?,
                row.get::<_, Vec<u8>>(6)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    for (project, work_id, note_id, record, position, note_index, note_json) in first_rows {
        let note_index = usize::try_from(note_index)
            .map_err(|_| invalid("shared note first-admission index is negative"))?;
        view.note_first_admissions.insert(
            (
                project,
                parse_work_id(&work_id)?,
                parse_first_admission_key(note_id)?,
            ),
            FirstNoteAdmissionRow {
                record: parse_record(record)?,
                position,
                note_index,
                note_json,
            },
        );
    }
    Ok(view)
}

fn stored_row(
    record: String,
    position: i64,
    document: Option<Vec<u8>>,
    leaf: Option<Vec<u8>>,
) -> Result<StoredRow, StoreError> {
    Ok(StoredRow {
        record: parse_record(record)?,
        position,
        document,
        leaf: leaf
            .map(|leaf| {
                <[u8; 32]>::try_from(leaf.as_slice())
                    .map_err(|_| invalid("task folder baseline leaf is not 32 bytes"))
            })
            .transpose()?,
    })
}

fn parse_record(stored: String) -> Result<ObjectId, StoreError> {
    let shown = stored.clone();
    ObjectId::from_stored(stored).ok_or_else(|| {
        invalid(format!(
            "task folder baseline names an invalid record {shown}"
        ))
    })
}

fn parse_work_id(stored: &str) -> Result<WorkId, StoreError> {
    uuid::Uuid::parse_str(stored).map(WorkId).map_err(|_| {
        invalid(format!(
            "task folder baseline names an invalid work id {stored}"
        ))
    })
}

fn invalid(reason: impl Into<String>) -> StoreError {
    StoreError::InvalidWorkProjection(reason.into())
}
