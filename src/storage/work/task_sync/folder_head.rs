//! The shared task folder's recorded membership.
//!
//! The folder on disk is one membership that both an export and a complete
//! import produce, so one append-only chain per project and export profile
//! records it. Each record names its predecessor and is appended only while
//! that predecessor is still the head, in the writer's transaction, so two
//! racing writers cannot both advance. The heads table is a rebuildable
//! projection of the chain; the doctor compares the two.

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::{
    CanonicalObject, ObjectId, ProjectId, WorkId,
    storage::{SqliteStore, StoreError},
    task_sync::{
        TaskSyncRefusal,
        inventory::InventoryRoot,
        progress::{ExportCut, ExportProfile},
    },
};

pub(crate) const FOLDER_HEAD_KIND: &str = "task_sync_folder_head";

/// Why a folder membership was recorded.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FolderHeadReason {
    /// The first export of a profile: a complete export that seeds the chain.
    Bootstrap,
    /// An export that wrote only the tasks changed since the previous head.
    Export,
    /// A complete or partial import of a committed folder.
    Import,
    /// An explicit, named rebuild.
    Rebuild,
}

/// One recorded folder membership. The root is the folder as it is on disk,
/// including the other host's bytes of every pending task.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FolderHead {
    pub project_id: ProjectId,
    pub profile: ExportProfile,
    pub previous: Option<ObjectId>,
    pub reason: FolderHeadReason,
    /// The local project-feed cut this membership reflects.
    pub cut: ExportCut,
    /// The local `project_planning_decisions` feed head position this
    /// membership reflects (`None` when zero native planning decisions existed
    /// in this project, keeping pre-decision canonical bytes unchanged).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision_position: Option<i64>,
    /// The folder on disk.
    pub inventory_root: InventoryRoot,
    pub task_count: u64,
    /// The bytes its task files hold as stored, not as re-encoded, kept so an
    /// incremental export checks the folder's size limit without reading
    /// every task.
    pub task_bytes: u64,
    /// The data commit the last import read. Own-export confirmation leaves
    /// this provenance intact and records the new comparison commit in `disk`.
    pub source: Option<FolderSource>,
    /// How the folder on disk relates to the data branch, so the next export
    /// can prove the disk is this head's before it writes over it.
    pub disk: FolderDisk,
    /// Tasks that still need ordinary import. This includes held tasks and
    /// tasks applied locally by an explicit selected import ahead of the
    /// folder baseline. Each stores the local planning fingerprint at that
    /// point, or `None` when the local task was absent. If it still matches,
    /// the next import may apply the incoming document.
    pub pending: BTreeMap<WorkId, Option<String>>,
    /// Local changes an import passed over: the next export writes them,
    /// although the cut has moved past them.
    pub unexported: BTreeSet<WorkId>,
    /// The tasks incremental exports wrote or removed after the comparison
    /// basis, each with the fingerprint of the written file or `None` for a
    /// removal. They stay owed to import until that import adjudicates them
    /// or an exact own commit becomes the comparison basis.
    pub exported: BTreeMap<WorkId, Option<String>>,
    /// Whether a complete export rewrote the folder after its last import.
    /// Exact confirmation or an applied import clears it.
    pub rewritten: bool,
}

impl FolderHead {
    /// Compare only planning, as when the selection was recorded. Shared
    /// notes and activity alone do not turn an older version into a new edit.
    pub(crate) fn matches_pending_planning(
        &self,
        document: &crate::task_sync::TaskDocument,
    ) -> Result<bool, StoreError> {
        let Some(Some(expected)) = self.pending.get(&document.id) else {
            return Ok(false);
        };
        Ok(*expected == super::incremental::planning_fingerprint(document.clone())?)
    }

    /// A rebuild without a matched parent must replace the full membership.
    pub(crate) fn rebuild_needs_complete_import(&self) -> bool {
        self.rewritten
            && self.reason == FolderHeadReason::Rebuild
            && matches!(self.disk, FolderDisk::Unbound)
    }

    /// The committed folder represented by the keyed planning baseline.
    /// A pending write has no admitted commit to import from.
    #[must_use]
    pub fn import_basis(&self) -> Option<FolderSource> {
        let FolderDisk::Committed { commit } = &self.disk else {
            return None;
        };
        Some(FolderSource {
            commit: commit.clone(),
            inventory_root: self.inventory_root,
            task_count: self.task_count,
            task_bytes: self.task_bytes,
        })
    }
}

/// Only ref-only sync retries pending selections against the fetched tip
/// in the same operation. A manual export must still flag conflicting edits.
#[derive(Clone, Copy)]
pub(crate) enum FolderExportTarget<'a> {
    Checkout(Option<&'a str>),
    /// The preceding import identified selections and incoming dependents
    /// that must wait together for the fetched history.
    SyncRef(&'a BTreeSet<WorkId>),
}

/// The retained write and the exact commit that was proved to hold it.
pub(crate) struct FolderExportConfirmation {
    pub(crate) expected: ObjectId,
    pub(crate) head: FolderHead,
    pub(crate) commit: String,
    pub(crate) task_bytes: u64,
    pub(crate) changes: BTreeMap<WorkId, Option<crate::task_sync::TaskDocument>>,
    pub(crate) explicit_rebuild: bool,
}

impl FolderExportConfirmation {
    /// The fields an import needs to plan Git reads. The storage transaction
    /// will apply the confirmation before it uses the keyed baseline.
    pub(crate) fn comparison_head(&self) -> FolderHead {
        let mut head = self.head.clone();
        head.disk = FolderDisk::Committed {
            commit: self.commit.clone(),
        };
        head.task_bytes = self.task_bytes;
        head.exported.clear();
        head.rewritten = false;
        head
    }
}

/// The folder on disk, as the last export or import left it.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", tag = "state", deny_unknown_fields)]
pub enum FolderDisk {
    /// Exactly this data commit, as an import read it or an export published it.
    Committed { commit: String },
    /// An incremental export wrote `files` onto the clean commit `from`: each
    /// task's content fingerprint, `None` for a removed file.
    Written {
        from: FolderSource,
        files: BTreeMap<WorkId, Option<String>>,
    },
    /// A complete export, or an import of loose files, with no commit to
    /// compare by: the next export reads the whole folder once to prove it.
    Unbound,
}

/// A data commit and the membership root verified for it.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FolderSource {
    pub commit: String,
    pub inventory_root: InventoryRoot,
    pub task_count: u64,
    pub task_bytes: u64,
}

/// One planned folder export, read on one snapshot.
#[derive(Clone, Debug)]
pub struct FolderExportPlan {
    /// The head this export was planned against; none for the bootstrap.
    pub head: Option<(ObjectId, FolderHead)>,
    /// The project-feed cut the documents were captured at.
    pub cut: ExportCut,
    /// The `project_planning_decisions` feed head position captured alongside `cut`.
    pub decision_position: Option<i64>,
    pub project: crate::task_sync::ProjectDocument,
    /// For the bootstrap every exported task; otherwise only the tasks that
    /// changed since the head, `None` removing one. Pending tasks never appear.
    pub changes: BTreeMap<WorkId, Option<crate::task_sync::TaskDocument>>,
    pub omissions: crate::task_sync::notes::NoteOmissions,
    pub activity_omissions: crate::task_sync::notes::NoteOmissions,
    /// Whether `changes` holds every exported task: the bootstrap or a rebuild.
    pub complete: bool,
    /// On the complete route, the held tasks whose local planning changed
    /// since they were held: a rebuild writes this host's version over the
    /// held bytes. Empty on the incremental route, which refuses them.
    pub conflicted: BTreeSet<WorkId>,
    /// Local changes still owed after export, including changes that depend
    /// on a selected task whose commit the sync ref has yet to reach.
    pub held_owed: BTreeSet<WorkId>,
    /// Local edits withheld at export and the pending tasks they depend on.
    pub(crate) withheld_tasks: BTreeMap<WorkId, WorkId>,
}

pub(in crate::storage::work) fn create_schema(connection: &Connection) -> Result<(), StoreError> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS work_task_sync_folder_heads (
             project_id TEXT NOT NULL,
             profile_key TEXT NOT NULL,
             record_id TEXT NOT NULL REFERENCES objects(object_id) ON DELETE CASCADE,
             PRIMARY KEY(project_id, profile_key)
         ) STRICT, WITHOUT ROWID;
         CREATE TABLE IF NOT EXISTS work_task_sync_folder_head_profiles (
             project_id TEXT NOT NULL,
             profile_key TEXT NOT NULL,
             record_id TEXT NOT NULL REFERENCES objects(object_id) ON DELETE CASCADE,
             include_notes INTEGER NOT NULL CHECK(include_notes IN (0, 1)),
             origin_machine TEXT,
             cut_position INTEGER NOT NULL,
             decision_position INTEGER NOT NULL,
             disk_committed INTEGER NOT NULL CHECK(disk_committed IN (0, 1)),
             PRIMARY KEY(project_id, profile_key)
         ) STRICT, WITHOUT ROWID;
         CREATE TABLE IF NOT EXISTS work_task_sync_folder_head_dirty_tasks (
             project_id TEXT NOT NULL,
             profile_key TEXT NOT NULL,
             work_id TEXT NOT NULL,
             PRIMARY KEY(project_id, profile_key, work_id)
         ) STRICT, WITHOUT ROWID;",
    )?;
    Ok(())
}

/// One chain per project and note selection. The origin alias is a host's own
/// and a merged folder can carry another host's, so it is recorded in the
/// head, never used to find it; a different alias on export is a rebuild.
fn profile_key(profile: &ExportProfile) -> &'static str {
    if profile.include_notes {
        "notes"
    } else {
        "plain"
    }
}

#[cfg(test)]
thread_local! {
    pub(crate) static FOLDER_HEAD_DECODES: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

/// The current head of `project` and `profile`, if any.
///
/// # Errors
/// Refuses a projected head whose record is missing or of another project or
/// profile; repair is explicit.
pub(in crate::storage::work) fn head_on(
    connection: &Connection,
    project: &ProjectId,
    profile: &ExportProfile,
) -> Result<Option<(ObjectId, FolderHead)>, StoreError> {
    let stored: Option<String> = connection
        .query_row(
            "SELECT record_id FROM work_task_sync_folder_heads
             WHERE project_id = ?1 AND profile_key = ?2",
            params![project.0, profile_key(profile)],
            |row| row.get(0),
        )
        .optional()?;
    let Some(stored) = stored else {
        return Ok(None);
    };
    let id = ObjectId::from_stored(stored).ok_or_else(|| invalid("folder head id is invalid"))?;
    #[cfg(test)]
    FOLDER_HEAD_DECODES.with(|count| count.set(count.get().saturating_add(1)));
    let head: FolderHead = SqliteStore::get_typed_object_on(connection, &id, FOLDER_HEAD_KIND)?
        .ok_or_else(|| invalid("folder head record is missing"))?;
    if head.project_id != *project || head.profile.include_notes != profile.include_notes {
        return Err(invalid(
            "folder head belongs to another project or note selection",
        ));
    }
    Ok(Some((id, head)))
}

/// Returns the newest configured export profile(s) across recorded folder heads
/// for `project` (at most two rows: notes-off and notes-on), without decoding
/// any `FolderHead` payload (which embeds `pending`, `unexported`, and `exported`).
/// When both profiles share the exact same `(cut_position, decision_position)`
/// (e.g. an explicit profile rebuild with no intervening local work), returns
/// both tied profiles deterministically (`include_notes DESC`) so decision
/// budgeting never depends on a random content-addressed `record_id`.
pub(in crate::storage::work) fn latest_profiles_on(
    connection: &Connection,
    project: &ProjectId,
) -> Result<Vec<ExportProfile>, StoreError> {
    let mut stmt = connection.prepare_cached(
        "SELECT cut_position, decision_position, include_notes, origin_machine
         FROM work_task_sync_folder_head_profiles
         WHERE project_id = ?1
         ORDER BY cut_position DESC, decision_position DESC, include_notes DESC",
    )?;
    let rows = stmt
        .query_map([&project.0], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    #[cfg(test)]
    super::super::cost::sql("latest_folder_head_profile", &stmt);
    let Some(&(max_cut, max_dec, _, _)) = rows.first() else {
        return Ok(Vec::new());
    };
    Ok(rows
        .into_iter()
        .take_while(|(cut, dec, _, _)| *cut == max_cut && *dec == max_dec)
        .map(|(_, _, include_notes, origin_machine)| ExportProfile {
            include_notes: include_notes != 0,
            origin_machine,
        })
        .collect())
}

/// Keyed O(1) check whether a committed folder head for `project` with the
/// exact requested `origin_machine` alias already reached `min_cut_position`
/// without holding `work_id` in its `unexported` or `pending` sets. Never
/// deserializes any `FolderHead` payload, so cost is independent of unrelated
/// held or unexported tasks in the project.
pub(in crate::storage::work) fn has_clean_committed_head_covering_task(
    connection: &Connection,
    project: &ProjectId,
    origin_machine: &str,
    work_id: WorkId,
    min_cut_position: i64,
) -> Result<bool, StoreError> {
    let work_id_str = work_id.0.to_string();
    let mut stmt = connection.prepare_cached(
        "SELECT EXISTS(
             SELECT 1
             FROM work_task_sync_folder_head_profiles p
             WHERE p.project_id = ?1
               AND p.origin_machine = ?2
               AND p.disk_committed = 1
               AND p.cut_position >= ?3
               AND NOT EXISTS (
                   SELECT 1
                   FROM work_task_sync_folder_head_dirty_tasks d
                   WHERE d.project_id = p.project_id
                     AND d.profile_key = p.profile_key
                     AND d.work_id = ?4
               )
         )",
    )?;
    let covered: bool = stmt.query_row(
        params![
            project.0.as_str(),
            origin_machine,
            min_cut_position,
            work_id_str.as_str(),
        ],
        |row| row.get(0),
    )?;
    #[cfg(test)]
    super::super::cost::sql("folder_head_clean_coverage", &stmt);
    Ok(covered)
}

/// The latest task baseline must belong to the recorded Git comparison.
pub(super) fn require_current_baseline_cut(
    connection: &Connection,
    head: &FolderHead,
    include_memories: bool,
) -> Result<(), StoreError> {
    let baseline = super::baseline::head(connection, &head.project_id)?;
    let latest = connection
        .query_row(
            "SELECT object_id, position FROM work_feed_entries
             WHERE feed_kind = 'project' AND feed_id = ?1
               AND object_kind = 'task_sync_import_planning'
             ORDER BY position DESC LIMIT 1",
            [&head.project_id.0],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
        )
        .optional()?;
    if baseline
        .as_ref()
        .map(|head| (head.record.as_str(), head.position))
        != latest
            .as_ref()
            .map(|(id, position)| (id.as_str(), *position))
    {
        return Err(TaskSyncRefusal::FeedProjectionGap.invalid(
            "the task baseline projection disagrees with the planning feed; repair the projections with `engram doctor --repair-projections`",
        ));
    }
    let Some(baseline) = baseline else {
        return Ok(());
    };
    if baseline.position <= head.cut.position {
        return Ok(());
    }
    // An export can confirm the previous commit and record the next write
    // together. The write keeps its planning cut, taken before confirmation.
    // Its exact committed predecessor owns the ensuing baseline advance.
    if let (FolderDisk::Written { from, .. }, Some(previous_id)) = (&head.disk, &head.previous)
        && let Some(previous) = SqliteStore::get_typed_object_on::<FolderHead>(
            connection,
            previous_id,
            FOLDER_HEAD_KIND,
        )?
        && previous.project_id == head.project_id
        && previous.profile.include_notes == head.profile.include_notes
        && previous.import_basis().as_ref() == Some(from)
        && baseline.position <= previous.cut.position
    {
        super::producing_origin::check_cut_on(connection, &head.project_id, &previous.cut)?;
        return Ok(());
    }
    let recovery = crate::task_sync::data_worktree::saved_basis_import_command(include_memories);
    Err(TaskSyncRefusal::IncrementalBasisUnavailable.invalid(format!(
        "the task baseline advanced after the recorded folder cut; run `{recovery}` with your saved envelope"
    )))
}

/// The import comparison base when a newer write is awaiting its commit.
/// Same-parent writes can carry `Written.from` from the keyed baseline; older
/// written heads without that proof continue from their applied import.
pub(super) fn import_basis_on(
    connection: &Connection,
    head: &FolderHead,
) -> Result<Option<FolderSource>, StoreError> {
    if let Some(basis) = head.import_basis() {
        return Ok(Some(basis));
    }
    if let FolderDisk::Written { from, .. } = &head.disk {
        let mut previous_id = head.previous.clone();
        while let Some(id) = previous_id {
            let previous: FolderHead =
                SqliteStore::get_typed_object_on(connection, &id, FOLDER_HEAD_KIND)?
                    .ok_or_else(|| invalid("folder head predecessor is missing"))?;
            if previous.project_id != head.project_id
                || previous.profile.include_notes != head.profile.include_notes
            {
                return Err(invalid(
                    "folder head predecessor belongs to another project or note selection",
                ));
            }
            if previous.import_basis().as_ref() == Some(from) {
                return Ok(Some(from.clone()));
            }
            if !matches!(&previous.disk, FolderDisk::Written { from: prior, .. } if prior == from) {
                break;
            }
            previous_id = previous.previous;
        }
    }
    Ok(head.source.clone())
}

/// Append `head` if its predecessor is still the current head, in the
/// caller's transaction.
///
/// # Errors
/// Refuses with [`TaskSyncRefusal::BaselineHeadMoved`] when another writer
/// advanced the chain first, and refuses an invalid record.
pub(in crate::storage::work) fn append_on(
    connection: &Connection,
    head: &FolderHead,
) -> Result<ObjectId, StoreError> {
    if head.project_id.0.trim().is_empty() {
        return Err(invalid("folder head project is blank"));
    }
    // A head records the alias this host last exported under, if it has
    // exported yet: one an import records first may have none, even with
    // notes shared.
    if let Some(alias) = &head.profile.origin_machine {
        crate::task_sync::notes::validate_machine_alias(alias)?;
    }
    if head.reason == FolderHeadReason::Bootstrap && head.previous.is_some() {
        return Err(invalid("a folder bootstrap head cannot have a predecessor"));
    }
    if head
        .source
        .as_ref()
        .is_some_and(|source| crate::task_sync::ledger::oid(&source.commit).is_err())
    {
        return Err(invalid("folder head commit is not an exact object id"));
    }
    let current = head_on(connection, &head.project_id, &head.profile)?;
    if current.as_ref().map(|(id, _)| id) != head.previous.as_ref() {
        return Err(TaskSyncRefusal::BaselineHeadMoved.invalid(
            "another export or import recorded the shared folder first; export or import again",
        ));
    }
    let prev_head = current.map(|(_, prev)| prev);
    let object = CanonicalObject::mint(head)?;
    SqliteStore::insert_object(connection, FOLDER_HEAD_KIND, &object)?;
    let pkey = profile_key(&head.profile);
    connection.execute(
        "INSERT INTO work_task_sync_folder_heads (project_id, profile_key, record_id)
         VALUES (?1, ?2, ?3)
         ON CONFLICT(project_id, profile_key) DO UPDATE SET record_id = excluded.record_id",
        params![head.project_id.0, pkey, object.key().as_str()],
    )?;
    let disk_committed = i64::from(matches!(head.disk, FolderDisk::Committed { .. }));
    connection.execute(
        "INSERT INTO work_task_sync_folder_head_profiles
             (project_id, profile_key, record_id, include_notes, origin_machine, cut_position, decision_position, disk_committed)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT(project_id, profile_key) DO UPDATE SET
             record_id = excluded.record_id,
             include_notes = excluded.include_notes,
             origin_machine = excluded.origin_machine,
             cut_position = excluded.cut_position,
             decision_position = excluded.decision_position,
             disk_committed = excluded.disk_committed",
        params![
            head.project_id.0,
            pkey,
            object.key().as_str(),
            i64::from(head.profile.include_notes),
            head.profile.origin_machine.as_deref(),
            head.cut.position,
            head.decision_position.unwrap_or(0),
            disk_committed,
        ],
    )?;
    let next_dirty: BTreeSet<WorkId> = head
        .unexported
        .iter()
        .copied()
        .chain(head.pending.keys().copied())
        .collect();
    if let Some(prev) = prev_head {
        let prev_dirty: BTreeSet<WorkId> = prev
            .unexported
            .iter()
            .copied()
            .chain(prev.pending.keys().copied())
            .collect();
        let mut delete_stmt: Option<rusqlite::CachedStatement<'_>> = None;
        for work_id in prev_dirty.difference(&next_dirty) {
            let stmt = match delete_stmt.as_mut() {
                Some(stmt) => stmt,
                None => delete_stmt.insert(connection.prepare_cached(
                    "DELETE FROM work_task_sync_folder_head_dirty_tasks
                     WHERE project_id = ?1 AND profile_key = ?2 AND work_id = ?3",
                )?),
            };
            stmt.execute(params![head.project_id.0, pkey, work_id.0.to_string()])?;
            #[cfg(test)]
            super::super::cost::sql("folder_head_dirty_delete", stmt);
        }
        let mut insert_stmt: Option<rusqlite::CachedStatement<'_>> = None;
        for work_id in next_dirty.difference(&prev_dirty) {
            let stmt = match insert_stmt.as_mut() {
                Some(stmt) => stmt,
                None => insert_stmt.insert(connection.prepare_cached(
                    "INSERT OR IGNORE INTO work_task_sync_folder_head_dirty_tasks
                         (project_id, profile_key, work_id)
                     VALUES (?1, ?2, ?3)",
                )?),
            };
            stmt.execute(params![head.project_id.0, pkey, work_id.0.to_string()])?;
            #[cfg(test)]
            super::super::cost::sql("folder_head_dirty_insert", stmt);
        }
    } else {
        connection.execute(
            "DELETE FROM work_task_sync_folder_head_dirty_tasks
             WHERE project_id = ?1 AND profile_key = ?2",
            params![head.project_id.0, pkey],
        )?;
        if !next_dirty.is_empty() {
            let mut insert_dirty = connection.prepare_cached(
                "INSERT OR IGNORE INTO work_task_sync_folder_head_dirty_tasks
                     (project_id, profile_key, work_id)
                 VALUES (?1, ?2, ?3)",
            )?;
            for work_id in &next_dirty {
                insert_dirty.execute(params![head.project_id.0, pkey, work_id.0.to_string()])?;
                #[cfg(test)]
                super::super::cost::sql("folder_head_dirty_insert", &insert_dirty);
            }
        }
    }
    Ok(object.key().clone())
}

/// Rebuild every head from the recorded chains, naming each chain that has
/// no single tip.
pub(in crate::storage::work) fn rebuild(
    connection: &Connection,
) -> Result<Vec<String>, StoreError> {
    connection.execute("DELETE FROM work_task_sync_folder_head_dirty_tasks", [])?;
    connection.execute("DELETE FROM work_task_sync_folder_head_profiles", [])?;
    connection.execute("DELETE FROM work_task_sync_folder_heads", [])?;
    let (heads, findings) = derive(connection, None)?;
    let mut insert_dirty = connection.prepare(
        "INSERT INTO work_task_sync_folder_head_dirty_tasks
             (project_id, profile_key, work_id)
         VALUES (?1, ?2, ?3)",
    )?;
    for ((project, profile), tip) in heads {
        connection.execute(
            "INSERT INTO work_task_sync_folder_heads (project_id, profile_key, record_id)
             VALUES (?1, ?2, ?3)",
            params![project, profile, tip.record_id],
        )?;
        connection.execute(
            "INSERT INTO work_task_sync_folder_head_profiles
                 (project_id, profile_key, record_id, include_notes, origin_machine, cut_position, decision_position, disk_committed)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                project,
                profile,
                tip.record_id,
                i64::from(tip.include_notes),
                tip.origin_machine,
                tip.cut_position,
                tip.decision_position,
                i64::from(tip.disk_committed),
            ],
        )?;
        for work_id in tip.dirty_tasks {
            insert_dirty.execute(params![project, profile, work_id])?;
        }
    }
    Ok(findings)
}

/// Compare the projected heads with the chains.
pub(in crate::storage::work) fn verify(
    connection: &Connection,
    inventory: Option<&crate::storage::doctor::DoctorObjectInventory>,
    checked: &mut usize,
    invalid: &mut Vec<String>,
) -> Result<(), StoreError> {
    let (expected, findings) = derive(connection, inventory)?;
    invalid.extend(findings);
    let actual = connection
        .prepare("SELECT project_id, profile_key, record_id FROM work_task_sync_folder_heads")?
        .query_map([], |row| Ok(((row.get(0)?, row.get(1)?), row.get(2)?)))?
        .collect::<Result<BTreeMap<(String, String), String>, _>>()?;
    let mut actual_dirty: BTreeMap<(String, String), BTreeSet<String>> = BTreeMap::new();
    let dirty_rows = connection
        .prepare(
            "SELECT project_id, profile_key, work_id
             FROM work_task_sync_folder_head_dirty_tasks",
        )?
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    for (project_id, profile_key, work_id) in dirty_rows {
        actual_dirty
            .entry((project_id, profile_key))
            .or_default()
            .insert(work_id);
    }
    let actual_profiles = connection
        .prepare(
            "SELECT project_id, profile_key, record_id, include_notes, origin_machine, cut_position, decision_position, disk_committed
             FROM work_task_sync_folder_head_profiles",
        )?
        .query_map([], |row| {
            let key = (row.get::<_, String>(0)?, row.get::<_, String>(1)?);
            Ok((
                key,
                HeadTip {
                    record_id: row.get(2)?,
                    include_notes: row.get::<_, i64>(3)? != 0,
                    origin_machine: row.get(4)?,
                    cut_position: row.get(5)?,
                    decision_position: row.get(6)?,
                    disk_committed: row.get::<_, i64>(7)? != 0,
                    dirty_tasks: BTreeSet::new(),
                },
            ))
        })?
        .collect::<Result<BTreeMap<(String, String), HeadTip>, _>>()?;
    let keys = expected
        .keys()
        .chain(actual.keys())
        .chain(actual_profiles.keys())
        .chain(actual_dirty.keys())
        .collect::<BTreeSet<_>>();
    *checked += keys.len();
    let empty_dirty = BTreeSet::new();
    for key in keys {
        if expected.get(key).map(|tip| &tip.record_id) != actual.get(key) {
            invalid.push(format!("work_task_sync_folder_heads:{}:{}", key.0, key.1));
        }
        let expected_profile = expected.get(key).map(|tip| {
            (
                &tip.record_id,
                tip.include_notes,
                &tip.origin_machine,
                tip.cut_position,
                tip.decision_position,
                tip.disk_committed,
            )
        });
        let actual_profile = actual_profiles.get(key).map(|tip| {
            (
                &tip.record_id,
                tip.include_notes,
                &tip.origin_machine,
                tip.cut_position,
                tip.decision_position,
                tip.disk_committed,
            )
        });
        if expected_profile != actual_profile {
            invalid.push(format!(
                "work_task_sync_folder_head_profiles:{}:{}",
                key.0, key.1
            ));
        }
        let expected_dirty_set = expected
            .get(key)
            .map_or(&empty_dirty, |tip| &tip.dirty_tasks);
        let actual_dirty_set = actual_dirty.get(key).unwrap_or(&empty_dirty);
        if expected_dirty_set != actual_dirty_set {
            invalid.push(format!(
                "work_task_sync_folder_head_dirty_tasks:{}:{}",
                key.0, key.1
            ));
        }
    }
    Ok(())
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct HeadTip {
    record_id: String,
    include_notes: bool,
    origin_machine: Option<String>,
    cut_position: i64,
    decision_position: i64,
    disk_committed: bool,
    dirty_tasks: BTreeSet<String>,
}

type Heads = BTreeMap<(String, String), HeadTip>;

/// Each chain's tip: the one record no other record of its project and
/// profile names as its predecessor. A chain starts at a bootstrap export or
/// at a complete import, either with no predecessor.
fn derive(
    connection: &Connection,
    inventory: Option<&crate::storage::doctor::DoctorObjectInventory>,
) -> Result<(Heads, Vec<String>), StoreError> {
    let mut chains: BTreeMap<(String, String), BTreeMap<String, Option<String>>> = BTreeMap::new();
    let mut meta_by_id: BTreeMap<String, HeadTip> = BTreeMap::new();
    let mut findings = Vec::new();
    let mut process = |id: String, bytes: &[u8]| -> Result<(), StoreError> {
        match CanonicalObject::decode_bytes::<FolderHead>(bytes)
            .map(|head| (profile_key(&head.profile).to_owned(), head))
        {
            Ok((profile, head)) => {
                let dirty_tasks: BTreeSet<String> = head
                    .unexported
                    .iter()
                    .chain(head.pending.keys())
                    .map(|work_id| work_id.0.to_string())
                    .collect();
                meta_by_id.insert(
                    id.clone(),
                    HeadTip {
                        record_id: id.clone(),
                        include_notes: head.profile.include_notes,
                        origin_machine: head.profile.origin_machine.clone(),
                        cut_position: head.cut.position,
                        decision_position: head.decision_position.unwrap_or(0),
                        disk_committed: matches!(head.disk, FolderDisk::Committed { .. }),
                        dirty_tasks,
                    },
                );
                chains
                    .entry((head.project_id.0.clone(), profile))
                    .or_default()
                    .insert(
                        id,
                        head.previous.map(|previous| previous.as_str().to_owned()),
                    );
            }
            Err(StoreError::Sqlite(error)) => return Err(error.into()),
            Err(error) => findings.push(crate::storage::decode_failure_label(
                format!("work_task_sync_folder_heads:{id}"),
                &error,
            )),
        }
        Ok(())
    };
    if let Some(inventory) = inventory {
        let ids = inventory.ids_by_kind(FOLDER_HEAD_KIND);
        if !ids.is_empty() {
            let mut lookup =
                connection.prepare("SELECT canonical_json FROM objects WHERE object_id = ?1")?;
            for id in ids {
                let bytes: Vec<u8> = lookup.query_row([id.as_str()], |row| row.get(0))?;
                process(id.clone(), &bytes)?;
            }
        }
    } else {
        let mut statement = connection
            .prepare("SELECT object_id, canonical_json FROM objects WHERE object_kind = ?1")?;
        let mut rows = statement.query([FOLDER_HEAD_KIND])?;
        while let Some(row) = rows.next()? {
            let id: String = row.get(0)?;
            let bytes: Vec<u8> = row.get(1)?;
            process(id, &bytes)?;
        }
    }
    let mut heads = BTreeMap::new();
    for (key, records) in chains {
        let named = records.values().flatten().collect::<BTreeSet<_>>();
        let tips = records
            .keys()
            .filter(|id| !named.contains(id))
            .collect::<Vec<_>>();
        // Walk back from the single tip; every record must be on that path,
        // so a fork or a dangling predecessor is a finding, not a guess.
        let walked = match tips.as_slice() {
            [tip] => {
                let mut seen = BTreeSet::new();
                let mut cursor = Some((*tip).clone());
                let mut sound = true;
                while let Some(id) = cursor.take() {
                    // A predecessor outside the chain or a repeated record
                    // leaves the chain unsound.
                    let Some(previous) = records.get(&id) else {
                        sound = false;
                        break;
                    };
                    if !seen.insert(id) {
                        sound = false;
                        break;
                    }
                    cursor.clone_from(previous);
                }
                (sound && seen.len() == records.len()).then(|| (*tip).clone())
            }
            _ => None,
        };
        match walked {
            Some(tip) => {
                if let Some(meta) = meta_by_id.remove(&tip) {
                    heads.insert(key, meta);
                }
            }
            None => findings.push(format!(
                "work_task_sync_folder_heads:{}:{}:chain",
                key.0, key.1
            )),
        }
    }
    Ok((heads, findings))
}

fn invalid(message: &str) -> StoreError {
    StoreError::InvalidWorkProjection(format!(
        "task folder head {message}; repair projections explicitly"
    ))
}
