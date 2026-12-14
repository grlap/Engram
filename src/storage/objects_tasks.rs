use super::{
    CanonicalObject, Connection, DateTime, DeserializeOwned, MemoryId, MemoryStatus, MemorySummary,
    MemorySummaryRow, ObjectId, OptionalExtension, Scope, SqliteStore, StoreError, TaskId,
    lookup_project_memory_on, params, parse_enum,
};
#[cfg(test)]
use super::{
    ChangeCursor, DeltaItem, MAX_TASK_CHANGE_OBJECT_BYTES, MemoryAssertionEvent, Serialize,
    SessionId, TaskChange, TaskDelta, Transaction, TransactionBehavior,
};

#[cfg(test)]
mod tests;

impl SqliteStore {
    /// Appends an immutable object under a newly minted id. Appending equal
    /// content again stores a second record.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on serialization or SQLite failure.
    #[cfg(test)]
    pub fn append<T: Serialize>(
        &mut self,
        object_kind: &str,
        value: &T,
    ) -> Result<CanonicalObject, StoreError> {
        let object = CanonicalObject::mint(value)?;
        let transaction = self.connection.transaction()?;
        Self::insert_object(&transaction, object_kind, &object)?;
        transaction.commit()?;
        Ok(object)
    }

    /// Inspects a historical task-feed fixture under its visibility boundaries.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when task membership fails or a referenced
    /// canonical object is corrupt.
    #[cfg(test)]
    pub(crate) fn inspect_historical_task_delta(
        &self,
        project_id: &crate::domain::ProjectId,
        task_id: TaskId,
        session_id: &SessionId,
        agent_id: &str,
        after: ChangeCursor,
        limit: u32,
    ) -> Result<TaskDelta, StoreError> {
        Self::ensure_active_task_on(&self.connection, project_id, task_id, session_id)?;
        let visible = self.inspect_historical_memory_projections(
            project_id,
            Some(task_id),
            None,
            session_id,
            agent_id,
            None,
            1_000,
        )?;
        let changes = self.control_changes_since(task_id, after, limit)?;
        let mut items = Vec::with_capacity(changes.len());
        for change in changes {
            let object: serde_json::Value = self
                .get_typed_object(&change.object_id, &change.object_kind)?
                .ok_or_else(|| {
                    StoreError::InvalidTaskProjection(format!(
                        "change {} references a missing object",
                        change.cursor.0
                    ))
                })?;
            let memory = if change.object_kind == "memory_assertion_event" {
                let assertion: MemoryAssertionEvent = serde_json::from_value(object.clone())?;
                visible
                    .iter()
                    .find(|candidate| candidate.version == assertion.version)
                    .cloned()
            } else {
                None
            };
            items.push(DeltaItem {
                cursor: change.cursor,
                object_kind: change.object_kind,
                object_id: change.object_id,
                memory,
                object,
            });
        }
        let cursor = items.last().map_or(after, |item| item.cursor);
        Ok(TaskDelta {
            task_id,
            after,
            cursor,
            changes: items,
        })
    }

    /// Appends an immutable task object and records its ordered peer-visible
    /// change in the same transaction.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when canonicalization or the atomic SQLite write
    /// fails.
    #[cfg(test)]
    pub fn append_task_object<T: Serialize>(
        &mut self,
        task_id: TaskId,
        object_kind: &str,
        value: &T,
    ) -> Result<(CanonicalObject, ChangeCursor), StoreError> {
        let object = CanonicalObject::mint(value)?;
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        Self::insert_object(&transaction, object_kind, &object)?;
        let cursor = Self::insert_task_change(&transaction, task_id, object_kind, &object)?;
        transaction.commit()?;
        Ok((object, cursor))
    }

    /// Returns ordered changes after the caller's last processed cursor.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when SQLite cannot read the feed or a stored
    /// object id is invalid.
    #[cfg(test)]
    pub fn control_changes_since(
        &self,
        task_id: TaskId,
        after: ChangeCursor,
        limit: u32,
    ) -> Result<Vec<TaskChange>, StoreError> {
        let mut statement = self.connection.prepare(
            "SELECT task_cursor, object_kind, object_id
             FROM control_changes
             WHERE task_id = ?1 AND task_cursor > ?2
             ORDER BY task_cursor
             LIMIT ?3",
        )?;
        let rows = statement.query_map(
            params![
                task_id.0.to_string(),
                after.0,
                i64::from(limit.clamp(1, 1_000))
            ],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            },
        )?;

        rows.map(|row| {
            let (cursor, object_kind, stored_hash) = row?;
            let object_id = ObjectId::from_stored(stored_hash.clone())
                .ok_or(StoreError::InvalidStoredKey(stored_hash))?;
            Ok(TaskChange {
                cursor: ChangeCursor(cursor),
                task_id,
                object_kind,
                object_id,
            })
        })
        .collect()
    }

    /// Loads and verifies an object before deserializing it.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when SQLite fails, stored bytes fail integrity
    /// verification, or the object cannot be decoded as `T`.
    pub fn get<T: DeserializeOwned>(&self, hash: &ObjectId) -> Result<Option<T>, StoreError> {
        let bytes: Option<Vec<u8>> = self
            .connection
            .query_row(
                "SELECT canonical_json FROM objects WHERE object_id = ?1",
                [hash.as_str()],
                |row| row.get(0),
            )
            .optional()?;

        bytes
            .map(|bytes| CanonicalObject::decode_bytes(&bytes))
            .transpose()
    }

    #[cfg(test)]
    pub(super) fn get_typed_object<T: DeserializeOwned>(
        &self,
        hash: &ObjectId,
        object_kind: &str,
    ) -> Result<Option<T>, StoreError> {
        Self::get_typed_object_on(&self.connection, hash, object_kind)
    }

    pub(super) fn get_typed_object_on<T: DeserializeOwned>(
        connection: &Connection,
        hash: &ObjectId,
        object_kind: &str,
    ) -> Result<Option<T>, StoreError> {
        Self::get_object_bytes_on(connection, hash, object_kind)?
            .map(|bytes| CanonicalObject::decode_bytes(&bytes))
            .transpose()
    }

    pub(super) fn get_canonical_object_on(
        connection: &Connection,
        hash: &ObjectId,
        object_kind: &str,
    ) -> Result<Option<CanonicalObject>, StoreError> {
        Self::get_object_bytes_on(connection, hash, object_kind)?
            .map(|bytes| CanonicalObject::stored(hash, bytes))
            .transpose()
    }

    pub(super) fn get_object_bytes_on(
        connection: &Connection,
        hash: &ObjectId,
        object_kind: &str,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        super::work::task_sync::evidence::require_native(connection, hash)?;
        let stored: Option<(String, Vec<u8>)> = connection
            .query_row(
                "SELECT object_kind, canonical_json FROM objects WHERE object_id = ?1",
                [hash.as_str()],
                |row| {
                    super::search_budget::record_row(connection, row)?;
                    Ok((row.get(0)?, row.get(1)?))
                },
            )
            .optional()?;
        let Some((stored_kind, bytes)) = stored else {
            return Ok(None);
        };
        if stored_kind != object_kind {
            return Err(StoreError::ObjectKindMismatch {
                hash: hash.clone(),
                stored: stored_kind,
                requested: object_kind.into(),
            });
        }
        Ok(Some(bytes))
    }

    pub(super) fn decode_memory_summary(
        row: &rusqlite::Row<'_>,
    ) -> rusqlite::Result<MemorySummaryRow> {
        Ok((
            row.get(0)?,
            row.get(1)?,
            row.get(2)?,
            row.get(3)?,
            row.get(4)?,
            row.get(5)?,
            row.get(6)?,
            row.get(7)?,
            row.get(8)?,
            row.get(9)?,
            row.get(10)?,
            row.get(11)?,
            row.get(12)?,
            row.get(13)?,
            row.get(14)?,
        ))
    }

    pub(super) fn parse_memory_summary(row: MemorySummaryRow) -> Result<MemorySummary, StoreError> {
        let (
            memory_id,
            version,
            status,
            kind,
            authority,
            delivery,
            scope_kind,
            project_id,
            task_id,
            work_id,
            agent_id,
            title,
            body,
            sensitivity,
            created_at_ms,
        ) = row;
        let memory_id = uuid::Uuid::parse_str(&memory_id)
            .map(MemoryId)
            .map_err(|error| StoreError::InvalidMemoryProjection(error.to_string()))?;
        let version =
            ObjectId::from_stored(version.clone()).ok_or(StoreError::InvalidStoredKey(version))?;
        let project = crate::domain::ProjectId(project_id);
        let task = task_id
            .map(|value| {
                uuid::Uuid::parse_str(&value)
                    .map(TaskId)
                    .map_err(|error| StoreError::InvalidMemoryProjection(error.to_string()))
            })
            .transpose()?;
        let work = work_id
            .map(|value| {
                uuid::Uuid::parse_str(&value)
                    .map(crate::domain::WorkId)
                    .map_err(|error| StoreError::InvalidMemoryProjection(error.to_string()))
            })
            .transpose()?;
        let scope = match scope_kind.as_str() {
            "project" => Scope::Project { project },
            "task" => Scope::Task {
                project,
                task: task.ok_or_else(|| {
                    StoreError::InvalidMemoryProjection("task scope has no task id".into())
                })?,
            },
            "work" => Scope::Work {
                project,
                work: work.ok_or_else(|| {
                    StoreError::InvalidMemoryProjection("work scope has no work id".into())
                })?,
            },
            "agent" => Scope::Agent {
                project,
                task,
                work,
                agent: agent_id.ok_or_else(|| {
                    StoreError::InvalidMemoryProjection("agent scope has no agent id".into())
                })?,
            },
            other => {
                return Err(StoreError::InvalidMemoryProjection(format!(
                    "unknown scope kind {other:?}"
                )));
            }
        };
        let created_at = DateTime::from_timestamp_millis(created_at_ms).ok_or_else(|| {
            StoreError::InvalidMemoryProjection(format!(
                "invalid created-at timestamp {created_at_ms}"
            ))
        })?;

        Ok(MemorySummary {
            memory_id,
            version,
            status: parse_enum(&status)?,
            kind: parse_enum(&kind)?,
            authority: parse_enum(&authority)?,
            delivery: parse_enum(&delivery)?,
            scope,
            title,
            body,
            sensitivity: parse_enum(&sensitivity)?,
            created_at,
        })
    }

    pub(super) fn insert_object(
        connection: &Connection,
        object_kind: &str,
        object: &CanonicalObject,
    ) -> Result<(), StoreError> {
        match connection.execute(
            "INSERT INTO objects (object_id, object_kind, canonical_json)
             VALUES (?1, ?2, ?3)",
            params![object.key().as_str(), object_kind, object.bytes()],
        ) {
            Ok(_) => Ok(()),
            Err(error) if is_object_key_or_unique_conflict(&error) => {
                let existing: Option<(String, Vec<u8>)> = connection
                    .query_row(
                        "SELECT object_kind, canonical_json FROM objects WHERE object_id = ?1",
                        [object.key().as_str()],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .optional()?;
                match existing {
                    Some((stored_kind, bytes))
                        if bytes == object.bytes() && stored_kind == object_kind =>
                    {
                        Ok(())
                    }
                    Some((stored_kind, bytes)) if bytes == object.bytes() => {
                        Err(StoreError::ObjectKindMismatch {
                            hash: object.key().clone(),
                            stored: stored_kind,
                            requested: object_kind.to_owned(),
                        })
                    }
                    Some(_) => Err(StoreError::ImmutableCollision(object.key().clone())),
                    None => Err(StoreError::Sqlite(error)),
                }
            }
            Err(error) => Err(StoreError::Sqlite(error)),
        }
    }

    pub(super) fn insert_project_memory_version_object(
        connection: &Connection,
        object: &CanonicalObject,
        project_id: &crate::domain::ProjectId,
        key: &str,
    ) -> Result<(), StoreError> {
        match Self::insert_object(connection, "memory_version", object) {
            Ok(()) => Ok(()),
            Err(StoreError::Sqlite(rusqlite::Error::SqliteFailure(failure, _)))
                if failure.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE =>
            {
                match lookup_project_memory_on(connection, project_id, key)? {
                    Some(existing) => match existing.assertion.status {
                        MemoryStatus::Active => {
                            Err(StoreError::ProjectMemoryExists(key.to_owned()))
                        }
                        MemoryStatus::Tombstoned => {
                            Err(StoreError::ProjectMemoryRetired(key.to_owned()))
                        }
                        status => Err(StoreError::InvalidMemoryProjection(format!(
                            "project memory key has unsupported status {status:?}"
                        ))),
                    },
                    None => Err(StoreError::InvalidMemoryProjection(
                        "project memory uniqueness was violated without a canonical key binding"
                            .into(),
                    )),
                }
            }
            Err(other) => Err(other),
        }
    }

    #[cfg(test)]
    pub(super) fn insert_task_change(
        transaction: &Transaction<'_>,
        task_id: TaskId,
        object_kind: &str,
        object: &CanonicalObject,
    ) -> Result<ChangeCursor, StoreError> {
        if object.bytes().len() > MAX_TASK_CHANGE_OBJECT_BYTES {
            return Err(StoreError::InvalidTaskProjection(format!(
                "task event requires {} bytes, exceeding the {}-byte object limit",
                object.bytes().len(),
                MAX_TASK_CHANGE_OBJECT_BYTES
            )));
        }
        let task_id_text = task_id.0.to_string();
        if let Some(cursor) = transaction
            .query_row(
                "SELECT task_cursor FROM control_changes
             WHERE task_id = ?1 AND object_id = ?2",
                params![task_id_text, object.key().as_str()],
                |row| row.get(0),
            )
            .optional()?
        {
            return Ok(ChangeCursor(cursor));
        }
        let current = transaction.query_row(
            "SELECT MAX(task_cursor) FROM control_changes WHERE task_id = ?1",
            [&task_id_text],
            |row| row.get::<_, Option<i64>>(0),
        )?;
        let cursor = current.unwrap_or(0).checked_add(1).ok_or_else(|| {
            StoreError::InvalidTaskProjection("task change cursor overflowed".into())
        })?;
        transaction.execute(
            "INSERT INTO control_changes (
                 task_id, task_cursor, object_kind, object_id
             ) VALUES (?1, ?2, ?3, ?4)",
            params![task_id_text, cursor, object_kind, object.key().as_str()],
        )?;
        Ok(ChangeCursor(cursor))
    }
}

fn is_object_key_or_unique_conflict(error: &rusqlite::Error) -> bool {
    matches!(
        error,
        rusqlite::Error::SqliteFailure(failure, _)
            if matches!(
                failure.extended_code,
                rusqlite::ffi::SQLITE_CONSTRAINT_PRIMARYKEY
                    | rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE
            )
    )
}
