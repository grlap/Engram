//! Full and bounded listing reads over rebuildable project-memory heads and
//! on-demand canonical history.

use chrono::{DateTime, Utc};

use super::history::memory_full_from_version;
use super::retirement::retiring_state_on;
use super::state::{project_memory_key_changes_on, project_memory_state_on};
use super::{
    ActorContext, Connection, FILTERED_SEARCH_AFTER_REFUSAL, MemoryAssertionEvent, MemoryVersion,
    ObjectId, OptionalExtension, PROJECT_MEMORY_FIRST_LINE_BYTES, PROJECT_MEMORY_LIST_LIMIT,
    ProjectMemoryFull, ProjectMemoryHeadMeta, ProjectMemoryList, ProjectMemoryListRow,
    ProjectMemoryListingCut, SessionId, SqliteStore, StoreError, StoredProjectMemory,
    admit_live_project_memory_sessions, fts_query, history, memory_full,
    normalize_project_memory_query, params, project_memory_history_on,
    validate_project_memory_authorization, validate_project_memory_key,
};
use crate::domain::{ProjectMemoryRetiringTarget, ProjectMemoryRetiringTargetDropped};
use crate::storage::enum_name;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(in crate::storage) struct ProjectMemoryHeadRow {
    pub(in crate::storage) project_id: String,
    pub(in crate::storage) project_key: String,
    pub(in crate::storage) memory_id: String,
    pub(in crate::storage) version_id: String,
    pub(in crate::storage) assertion_id: String,
    pub(in crate::storage) status: String,
    pub(in crate::storage) revision: i64,
    pub(in crate::storage) first_line: String,
    pub(in crate::storage) remembered_at: String,
    pub(in crate::storage) actor_id: String,
    pub(in crate::storage) actor_context: Option<String>,
    pub(in crate::storage) retiring_target_json: Option<String>,
    pub(in crate::storage) retiring_target_dropped_json: Option<String>,
}

impl ProjectMemoryHeadRow {
    pub(super) fn revision_u64(&self) -> Result<u64, StoreError> {
        u64::try_from(self.revision)
            .ok()
            .filter(|revision| *revision >= 1)
            .ok_or_else(|| {
                StoreError::InvalidMemoryProjection("project memory revision is invalid".into())
            })
    }

    pub(super) fn retiring_target_dropped(
        &self,
    ) -> Result<Option<ProjectMemoryRetiringTargetDropped>, StoreError> {
        self.retiring_target_dropped_json
            .as_deref()
            .map(|raw| {
                serde_json::from_str(raw).map_err(|_| {
                    StoreError::InvalidMemoryProjection(
                        "project memory retiring_target_dropped projection is invalid".into(),
                    )
                })
            })
            .transpose()
    }
}

fn canonical_json_text<T: serde::Serialize>(value: &T) -> Result<String, StoreError> {
    String::from_utf8(crate::canonical::canonical_bytes(value)?).map_err(|_| {
        StoreError::InvalidMemoryProjection("project memory projection JSON is not UTF-8".into())
    })
}

pub(in crate::storage) fn project_memory_head_row_from_parts(
    project_id: &crate::domain::ProjectId,
    key: &str,
    version_id: &ObjectId,
    assertion_id: &ObjectId,
    version: &MemoryVersion,
    assertion: &MemoryAssertionEvent,
    meta: &ProjectMemoryHeadMeta,
) -> Result<ProjectMemoryHeadRow, StoreError> {
    let revision = i64::try_from(meta.revision)
        .ok()
        .filter(|value| *value >= 1)
        .ok_or_else(|| {
            StoreError::InvalidMemoryProjection(
                "project memory revision exceeds SQLite range".into(),
            )
        })?;
    Ok(ProjectMemoryHeadRow {
        project_id: project_id.0.clone(),
        project_key: key.to_owned(),
        memory_id: version.memory_id.0.to_string(),
        version_id: version_id.as_str().to_owned(),
        assertion_id: assertion_id.as_str().to_owned(),
        status: enum_name(assertion.status)?,
        revision,
        first_line: project_memory_first_line(&version.body),
        remembered_at: version.created_at.to_rfc3339(),
        actor_id: version.actor.actor_id.clone(),
        actor_context: version.actor.attribution_context().map(str::to_owned),
        retiring_target_json: version
            .retiring_target
            .as_ref()
            .map(canonical_json_text)
            .transpose()?,
        retiring_target_dropped_json: meta
            .retiring_target_dropped
            .as_ref()
            .map(canonical_json_text)
            .transpose()?,
    })
}

#[allow(
    clippy::too_many_arguments,
    reason = "head projection upsert binds the complete validated head identity and metadata"
)]
pub(in crate::storage) fn upsert_project_memory_head_on(
    connection: &Connection,
    project_id: &crate::domain::ProjectId,
    key: &str,
    version_id: &ObjectId,
    assertion_id: &ObjectId,
    version: &MemoryVersion,
    assertion: &MemoryAssertionEvent,
    meta: &ProjectMemoryHeadMeta,
) -> Result<(), StoreError> {
    let row = project_memory_head_row_from_parts(
        project_id,
        key,
        version_id,
        assertion_id,
        version,
        assertion,
        meta,
    )?;
    connection.execute(
        "INSERT INTO project_memory_heads (
             project_id, project_key, memory_id, version_id, assertion_id,
             status, revision, first_line, remembered_at, actor_id,
             actor_context, retiring_target_json, retiring_target_dropped_json
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
         ON CONFLICT(project_id, project_key) DO UPDATE SET
             memory_id = excluded.memory_id,
             version_id = excluded.version_id,
             assertion_id = excluded.assertion_id,
             status = excluded.status,
             revision = excluded.revision,
             first_line = excluded.first_line,
             remembered_at = excluded.remembered_at,
             actor_id = excluded.actor_id,
             actor_context = excluded.actor_context,
             retiring_target_json = excluded.retiring_target_json,
             retiring_target_dropped_json = excluded.retiring_target_dropped_json",
        params![
            row.project_id,
            row.project_key,
            row.memory_id,
            row.version_id,
            row.assertion_id,
            row.status,
            row.revision,
            row.first_line,
            row.remembered_at,
            row.actor_id,
            row.actor_context,
            row.retiring_target_json,
            row.retiring_target_dropped_json,
        ],
    )?;
    Ok(())
}

pub(super) const PROJECT_MEMORY_HEAD_BY_KEY_SQL: &str =
    "SELECT project_id, project_key, memory_id, version_id, assertion_id,
            status, revision, first_line, remembered_at, actor_id,
            actor_context, retiring_target_json, retiring_target_dropped_json
     FROM project_memory_heads
     WHERE project_id = ?1 AND project_key = ?2";

pub(super) const PROJECT_MEMORY_LIST_FTS_SQL: &str =
    "SELECT head.project_key, head.revision, head.first_line, head.remembered_at,
            head.actor_id, head.actor_context, head.retiring_target_json,
            head.retiring_target_dropped_json, COUNT(*) OVER()
     FROM object_fts AS f
     JOIN project_memory_heads AS head INDEXED BY project_memory_heads_version
       ON head.version_id = f.object_id
     WHERE head.project_id = ?1
       AND head.status = 'active'
       AND object_fts MATCH ?2
     ORDER BY
         CASE
             WHEN head.project_key = ?3 THEN 0
             WHEN lower(head.project_key) LIKE ?4 || '%' ESCAPE '\\' THEN 1
             ELSE 2
         END,
         f.rank,
         head.project_key
     LIMIT ?5";

pub(super) const PROJECT_MEMORY_LIST_UNFILTERED_AFTER_SQL: &str =
    "SELECT project_key, revision, first_line, remembered_at,
            actor_id, actor_context, retiring_target_json,
            retiring_target_dropped_json
     FROM project_memory_heads INDEXED BY project_memory_heads_active_key
     WHERE project_id = ?1
       AND status = 'active'
       AND project_key > ?2
     ORDER BY project_key
     LIMIT ?3";

pub(super) const PROJECT_MEMORY_LIST_UNFILTERED_SQL: &str =
    "SELECT project_key, revision, first_line, remembered_at,
            actor_id, actor_context, retiring_target_json,
            retiring_target_dropped_json
     FROM project_memory_heads INDEXED BY project_memory_heads_active_key
     WHERE project_id = ?1
       AND status = 'active'
     ORDER BY project_key
     LIMIT ?2";

pub(super) fn load_project_memory_head_on(
    connection: &Connection,
    project_id: &crate::domain::ProjectId,
    key: &str,
) -> Result<Option<ProjectMemoryHeadRow>, StoreError> {
    connection
        .query_row(
            PROJECT_MEMORY_HEAD_BY_KEY_SQL,
            params![project_id.0, key],
            row_to_project_memory_head,
        )
        .optional()
        .map_err(StoreError::from)
}

pub(in crate::storage) fn load_project_memory_head_rows_on(
    connection: &Connection,
) -> Result<Vec<ProjectMemoryHeadRow>, StoreError> {
    let mut statement = connection.prepare(
        "SELECT project_id, project_key, memory_id, version_id, assertion_id,
                status, revision, first_line, remembered_at, actor_id,
                actor_context, retiring_target_json, retiring_target_dropped_json
         FROM project_memory_heads
         ORDER BY project_id, project_key",
    )?;
    let rows = statement
        .query_map([], row_to_project_memory_head)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

fn row_to_project_memory_head(row: &rusqlite::Row<'_>) -> rusqlite::Result<ProjectMemoryHeadRow> {
    Ok(ProjectMemoryHeadRow {
        project_id: row.get(0)?,
        project_key: row.get(1)?,
        memory_id: row.get(2)?,
        version_id: row.get(3)?,
        assertion_id: row.get(4)?,
        status: row.get(5)?,
        revision: row.get(6)?,
        first_line: row.get(7)?,
        remembered_at: row.get(8)?,
        actor_id: row.get(9)?,
        actor_context: row.get(10)?,
        retiring_target_json: row.get(11)?,
        retiring_target_dropped_json: row.get(12)?,
    })
}

pub(in crate::storage) fn derived_project_memory_head_rows_on(
    connection: &Connection,
) -> Result<Vec<ProjectMemoryHeadRow>, StoreError> {
    let keys = connection
        .prepare(
            "SELECT DISTINCT
                 json_extract(canonical_json, '$.scope.project'),
                 json_extract(canonical_json, '$.project_key')
             FROM objects INDEXED BY objects_project_memory_key
             WHERE object_kind = 'memory_version'
               AND json_extract(canonical_json, '$.scope.kind') = 'project'
               AND json_type(canonical_json, '$.project_key') = 'text'
             ORDER BY 1, 2",
        )?
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut rows = Vec::with_capacity(keys.len());
    for (project_raw, key) in keys {
        let project_id = crate::domain::ProjectId(project_raw);
        let history = project_memory_history_on(connection, &project_id, &key)?;
        let Some(head) = history.last() else {
            return Err(StoreError::InvalidMemoryProjection(format!(
                "project memory {key:?} has no canonical head"
            )));
        };
        let meta = ProjectMemoryHeadMeta {
            revision: history_revision(&history)?,
            retiring_target_dropped: history::retiring_target_dropped(&history, history.len() - 1),
        };
        rows.push(project_memory_head_row_from_parts(
            &project_id,
            &key,
            &head.version_id,
            &head.assertion_id,
            &head.version,
            &head.assertion,
            &meta,
        )?);
    }
    Ok(rows)
}

impl SqliteStore {
    /// Returns a dedicated bounded full-read envelope for one live key.
    ///
    /// # Errors
    ///
    /// Returns a typed project-memory refusal when authorization, key
    /// resolution, lifecycle, or stored-envelope validation fails.
    pub fn project_memory_full(
        &self,
        project_id: &crate::domain::ProjectId,
        session_id: &SessionId,
        actor: &ActorContext,
        key: &str,
        revision: Option<u64>,
    ) -> Result<ProjectMemoryFull, StoreError> {
        admit_live_project_memory_sessions(session_id, actor)?;
        validate_project_memory_authorization(session_id, actor)?;
        if self.connection.is_autocommit() {
            let snapshot = self.connection.unchecked_transaction()?;
            let full = self.project_memory_full(project_id, session_id, actor, key, revision)?;
            snapshot.commit()?;
            return Ok(full);
        }
        let key = validate_project_memory_key(key)?;
        let Some(head) = load_project_memory_head_on(&self.connection, project_id, &key)? else {
            return Err(StoreError::ProjectMemoryNotFound(key));
        };
        if head.status == "tombstoned" {
            return Err(StoreError::ProjectMemoryRetired(key));
        }
        if head.status != "active" {
            return Err(StoreError::InvalidMemoryProjection(format!(
                "project memory key has unsupported status {:?}",
                head.status
            )));
        }
        let current = head.revision_u64()?;
        let requested = revision.unwrap_or(current);
        if requested == 0 || requested > current {
            return Err(StoreError::ProjectMemoryRevisionNotFound {
                key,
                revision: requested,
                current,
            });
        }
        let mut full = if requested == current {
            let version_id = ObjectId::from_stored(head.version_id.clone())
                .ok_or_else(|| StoreError::InvalidStoredKey(head.version_id.clone()))?;
            let version: MemoryVersion =
                SqliteStore::get_typed_object_on(&self.connection, &version_id, "memory_version")?
                    .ok_or_else(|| {
                        StoreError::InvalidMemoryProjection(
                            "project memory version is missing".into(),
                        )
                    })?;
            memory_full_from_version(
                &key,
                &version,
                current,
                current,
                head.retiring_target_dropped()?,
            )
        } else {
            let history = project_memory_history_on(&self.connection, project_id, &key)?;
            let history_current = history_revision(&history)?;
            let index = requested
                .checked_sub(1)
                .and_then(|n| usize::try_from(n).ok())
                .filter(|index| *index < history.len())
                .ok_or_else(|| StoreError::ProjectMemoryRevisionNotFound {
                    key: key.clone(),
                    revision: requested,
                    current: history_current,
                })?;
            memory_full(&key, &history, index, history_current)
        };
        full.retiring_state =
            retiring_state_on(&self.connection, project_id, full.retiring_target.as_ref())?;
        Ok(full)
    }

    /// Lists live project memories without returning their bodies.
    ///
    /// # Errors
    ///
    /// Returns a typed project-memory refusal when authorization, cursor, or
    /// query validation fails, or when the stored projection is invalid.
    pub fn project_memories(
        &self,
        project_id: &crate::domain::ProjectId,
        session_id: &SessionId,
        actor: &ActorContext,
        query: Option<&str>,
        after: Option<&str>,
    ) -> Result<ProjectMemoryList, StoreError> {
        self.project_memories_at_cut(
            project_id,
            session_id,
            actor,
            query,
            after,
            false,
            PROJECT_MEMORY_LIST_LIMIT,
        )
        .map(|(list, _)| list)
    }

    /// The listing, and with `records` the memory position its own snapshot
    /// read. A listing that carries a context generation records that
    /// position, so a memory a peer writes after the snapshot is announced
    /// again. Only that listing reads the position: every other form lists
    /// from the memory rows alone, as it always did, even while the position
    /// is missing. The record is advisory, so a position that cannot be read
    /// leaves the listing delivered and unrecorded.
    #[allow(
        clippy::too_many_arguments,
        reason = "one read carries the caller's identity, the query, the cursor, whether it records, and its page size"
    )]
    pub(crate) fn project_memories_at_cut(
        &self,
        project_id: &crate::domain::ProjectId,
        session_id: &SessionId,
        actor: &ActorContext,
        query: Option<&str>,
        after: Option<&str>,
        records: bool,
        limit: usize,
    ) -> Result<(ProjectMemoryList, Option<ProjectMemoryListingCut>), StoreError> {
        admit_live_project_memory_sessions(session_id, actor)?;
        validate_project_memory_authorization(session_id, actor)?;
        let normalized_query = normalize_project_memory_query(query)?;
        if normalized_query.is_some() && after.is_some() {
            return Err(StoreError::InvalidProjectMemory(
                FILTERED_SEARCH_AFTER_REFUSAL.cli.into(),
            ));
        }
        let normalized_after = after.map(validate_project_memory_key).transpose()?;
        // One snapshot: its own, or an enclosing read transaction it joins.
        let read = |connection: &Connection| -> Result<_, StoreError> {
            let rows = project_memory_rows_on(
                connection,
                project_id,
                normalized_query,
                normalized_after.as_deref(),
                limit + 1,
            )?;
            let state = records
                .then(|| project_memory_state_on(connection, project_id).ok())
                .flatten();
            // What changed since the session's recorded position, read in this
            // snapshot before the listing records its own. Advisory: a read
            // that fails leaves the changes unnamed.
            let changes = state.and_then(|(_, current)| {
                SqliteStore::recorded_project_memory_position_on(connection, project_id, session_id)
                    .ok()
                    .flatten()
                    .and_then(|since| {
                        project_memory_key_changes_on(connection, project_id, since, current).ok()
                    })
            });
            Ok((rows, state, changes))
        };
        let ((rows, total_matches), state, changes) = if self.connection.is_autocommit() {
            let transaction = self.connection.unchecked_transaction()?;
            let read = read(&transaction)?;
            transaction.commit()?;
            read
        } else {
            read(&self.connection)?
        };
        let has_more = rows.len() > limit;
        let memories = rows.into_iter().take(limit).collect::<Vec<_>>();
        let omitted_count = total_matches
            .unwrap_or(memories.len())
            .saturating_sub(memories.len());
        let next_after = if normalized_query.is_none() && has_more {
            memories.last().map(|row| row.key.clone())
        } else {
            None
        };
        let exhausted = if normalized_query.is_some() {
            omitted_count == 0
        } else {
            next_after.is_none()
        };
        let listing = state.map(|(_, change_position)| ProjectMemoryListingCut { change_position });
        Ok((
            ProjectMemoryList {
                memories,
                next_after,
                omitted_count,
                exhausted,
                changes,
            },
            listing,
        ))
    }
}

pub(in crate::storage) fn lookup_project_memory_on(
    connection: &Connection,
    project_id: &crate::domain::ProjectId,
    key: &str,
) -> Result<Option<StoredProjectMemory>, StoreError> {
    let Some(head) = load_project_memory_head_on(connection, project_id, key)? else {
        return Ok(None);
    };
    let version_id = ObjectId::from_stored(head.version_id.clone())
        .ok_or_else(|| StoreError::InvalidStoredKey(head.version_id.clone()))?;
    let assertion_id = ObjectId::from_stored(head.assertion_id.clone())
        .ok_or_else(|| StoreError::InvalidStoredKey(head.assertion_id.clone()))?;
    let version: MemoryVersion =
        SqliteStore::get_typed_object_on(connection, &version_id, "memory_version")?.ok_or_else(
            || StoreError::InvalidMemoryProjection("project memory version is missing".into()),
        )?;
    let assertion: MemoryAssertionEvent =
        SqliteStore::get_typed_object_on(connection, &assertion_id, "memory_assertion_event")?
            .ok_or_else(|| {
                StoreError::InvalidMemoryProjection("project memory assertion is missing".into())
            })?;
    Ok(Some(StoredProjectMemory {
        version_id,
        assertion_id,
        version,
        assertion,
    }))
}

pub(in crate::storage) fn history_revision(
    history: &[StoredProjectMemory],
) -> Result<u64, StoreError> {
    u64::try_from(history.len()).map_err(|_| {
        StoreError::InvalidMemoryProjection("memory revision exceeds its range".into())
    })
}

// On-demand canonical chain lookup for write/sync/historical-revision callers.
// Absent keys resolve in O(1) via `project_memory_heads` without an extra
// fallback scan on `objects`; doctor retains full head/object verification.
pub(super) fn lookup_project_memory_history_on(
    connection: &Connection,
    project_id: &crate::domain::ProjectId,
    key: &str,
) -> Result<Vec<StoredProjectMemory>, StoreError> {
    if load_project_memory_head_on(connection, project_id, key)?.is_none() {
        return Ok(Vec::new());
    }
    let history = project_memory_history_on(connection, project_id, key)?;
    if history.is_empty() {
        return Err(StoreError::InvalidMemoryProjection(
            "project memory head is missing its canonical history".into(),
        ));
    }
    Ok(history)
}

pub(in crate::storage) fn validate_stored_project_memory_key(
    key: &str,
) -> Result<String, StoreError> {
    validate_project_memory_key(key).map_err(|_| {
        StoreError::InvalidMemoryProjection(
            "project memory list candidate has an unsafe canonical key".into(),
        )
    })
}

struct ProjectedListColumns {
    project_key: String,
    revision: i64,
    first_line: String,
    remembered_at: String,
    actor_id: String,
    actor_context: Option<String>,
    retiring_target_json: Option<String>,
    retiring_target_dropped_json: Option<String>,
}

fn read_projected_list_columns(row: &rusqlite::Row<'_>) -> rusqlite::Result<ProjectedListColumns> {
    Ok(ProjectedListColumns {
        project_key: row.get(0)?,
        revision: row.get(1)?,
        first_line: row.get(2)?,
        remembered_at: row.get(3)?,
        actor_id: row.get(4)?,
        actor_context: row.get(5)?,
        retiring_target_json: row.get(6)?,
        retiring_target_dropped_json: row.get(7)?,
    })
}

pub(super) fn project_memory_rows_on(
    connection: &Connection,
    project_id: &crate::domain::ProjectId,
    query: Option<&str>,
    after: Option<&str>,
    limit: usize,
) -> Result<(Vec<ProjectMemoryListRow>, Option<usize>), StoreError> {
    let limit = i64::try_from(limit)
        .map_err(|_| StoreError::InvalidProjectMemory("memory list limit is invalid".into()))?;
    let (projected, total_matches) = if let Some(query) = query {
        let lowered_key_query = query.to_ascii_lowercase();
        let escaped_key_query = lowered_key_query
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_");
        // A query with no searchable fragment finds nothing.
        let Some(fts_query) = fts_query(query)? else {
            return Ok((Vec::new(), Some(0)));
        };
        let mut statement = connection.prepare(PROJECT_MEMORY_LIST_FTS_SQL)?;
        let matches = statement
            .query_map(
                params![
                    project_id.0,
                    fts_query,
                    lowered_key_query,
                    escaped_key_query,
                    limit
                ],
                |row| Ok((read_projected_list_columns(row)?, row.get::<_, i64>(8)?)),
            )?
            .collect::<Result<Vec<_>, _>>()?;
        let total = matches
            .first()
            .map_or(Ok(0), |(_, total)| usize::try_from(*total))
            .map_err(|_| {
                StoreError::InvalidMemoryProjection("memory match count is invalid".into())
            })?;
        (
            matches.into_iter().map(|(cols, _)| cols).collect(),
            Some(total),
        )
    } else if let Some(after) = after {
        let mut statement = connection.prepare(PROJECT_MEMORY_LIST_UNFILTERED_AFTER_SQL)?;
        (
            statement
                .query_map(
                    params![project_id.0, after, limit],
                    read_projected_list_columns,
                )?
                .collect::<Result<Vec<_>, _>>()?,
            None,
        )
    } else {
        let mut statement = connection.prepare(PROJECT_MEMORY_LIST_UNFILTERED_SQL)?;
        (
            statement
                .query_map(params![project_id.0, limit], read_projected_list_columns)?
                .collect::<Result<Vec<_>, _>>()?,
            None,
        )
    };
    let rows = projected
        .into_iter()
        .map(|cols| {
            let key = validate_stored_project_memory_key(&cols.project_key)?;
            let revision = u64::try_from(cols.revision)
                .ok()
                .filter(|value| *value >= 1)
                .ok_or_else(|| {
                    StoreError::InvalidMemoryProjection("project memory revision is invalid".into())
                })?;
            let remembered_at = cols.remembered_at.parse::<DateTime<Utc>>().map_err(|_| {
                StoreError::InvalidMemoryProjection(
                    "project memory remembered_at projection is invalid".into(),
                )
            })?;
            let retiring_target: Option<ProjectMemoryRetiringTarget> = cols
                .retiring_target_json
                .as_deref()
                .map(|raw| {
                    serde_json::from_str(raw).map_err(|_| {
                        StoreError::InvalidMemoryProjection(
                            "project memory retiring_target projection is invalid".into(),
                        )
                    })
                })
                .transpose()?;
            let retiring_target_dropped: Option<ProjectMemoryRetiringTargetDropped> = cols
                .retiring_target_dropped_json
                .as_deref()
                .map(|raw| {
                    serde_json::from_str(raw).map_err(|_| {
                        StoreError::InvalidMemoryProjection(
                            "project memory retiring_target_dropped projection is invalid".into(),
                        )
                    })
                })
                .transpose()?;
            let retiring_state =
                retiring_state_on(connection, project_id, retiring_target.as_ref())?;
            let workaround = retiring_target.as_ref().map(|_| true);
            Ok(ProjectMemoryListRow {
                key,
                revision,
                first_line: cols.first_line,
                remembered_at,
                actor_id: cols.actor_id,
                actor_context: cols.actor_context,
                retiring_target,
                retiring_state,
                retiring_target_dropped,
                workaround,
            })
        })
        .collect::<Result<Vec<_>, StoreError>>()?;
    Ok((rows, total_matches))
}

pub(in crate::storage) fn project_memory_first_line(body: &str) -> String {
    let line = body
        .lines()
        .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
        .find(|line| !line.is_empty())
        .unwrap_or_default();
    if line.len() <= PROJECT_MEMORY_FIRST_LINE_BYTES {
        return line;
    }
    let mut end = PROJECT_MEMORY_FIRST_LINE_BYTES;
    while !line.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", line[..end].trim_end())
}
