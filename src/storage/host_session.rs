//! Authority of an embedding host's project-local evidence channel.

use super::{CanonicalObject, ObjectId, StoredControlOperation, work};
use super::{Connection, SessionId, SqliteStore, StoreError};
use crate::ProjectId;
use chrono::{DateTime, Utc};
use rusqlite::{OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

/// New ordinary receipts use the existing work-result owner. The external
/// receipt and immutable intent are unchanged; this envelope supplies the
/// project/session scope formerly supplied by the control-session foreign key.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct WorkHostReceipt {
    project_id: ProjectId,
    session_id: SessionId,
    operation: String,
    idempotency_key: String,
    intent: serde_json::Value,
    result: serde_json::Value,
}

fn work_operation(operation: &str) -> Result<&'static str, StoreError> {
    match operation {
        "named_root_bind" => Ok("host_named_root_bind"),
        "execution_observe" => Ok("host_execution_observe"),
        "verification_record" => Ok("host_verification_record"),
        "verification_bind" => Ok("host_verification_bind"),
        "remote_verification_record" => Ok("host_remote_verification_record"),
        _ => Err(StoreError::InvalidWorkProjection(
            "unknown ordinary host operation".into(),
        )),
    }
}

fn scoped_key(project: &ProjectId, session: &SessionId, key: &str) -> Result<String, StoreError> {
    serde_json::to_string(&(project, session, key)).map_err(StoreError::Json)
}

pub(super) fn verify_work_receipt_with_obligations_on(
    connection: &Connection,
    operation: &str,
    key: &str,
    request_hash: &str,
    bytes: &[u8],
    opened_obligations: Option<&super::doctor::OpenedObligationsIndex>,
) -> Result<(), StoreError> {
    let receipt: WorkHostReceipt = serde_json::from_slice(bytes)?;
    let intent = CanonicalObject::freeze(&receipt.intent)?;
    if work_operation(&receipt.operation)? != operation
        || scoped_key(
            &receipt.project_id,
            &receipt.session_id,
            &receipt.idempotency_key,
        )? != key
        || intent.key().as_str() != request_hash
    {
        return Err(StoreError::InvalidWorkProjection(
            "ordinary host receipt scope or intent differs".into(),
        ));
    }
    let field = match receipt.operation.as_str() {
        "named_root_bind" => "event",
        "execution_observe" => "observation",
        "verification_record" => "producer",
        "verification_bind" => "original",
        "remote_verification_record" => "operation",
        _ => {
            return Err(StoreError::InvalidWorkProjection(
                "unknown ordinary host operation".into(),
            ));
        }
    };
    let record_id = receipt
        .result
        .get(field)
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| {
            StoreError::InvalidWorkProjection("ordinary host receipt has no record".into())
        })?;
    let record: Vec<u8> = connection.query_row(
        "SELECT canonical_json FROM objects WHERE object_id = ?1",
        [record_id],
        |row| row.get(0),
    )?;
    let record: serde_json::Value = serde_json::from_slice(&record)?;
    if record.get("project_id") != Some(&serde_json::to_value(&receipt.project_id)?) {
        return Err(StoreError::InvalidWorkProjection(
            "ordinary host receipt crosses its project".into(),
        ));
    }
    SqliteStore::verify_control_operation_with_obligations(
        connection,
        &StoredControlOperation {
            sequence: 0,
            session_id: receipt.session_id.0,
            operation: receipt.operation,
            idempotency_key: receipt.idempotency_key,
            intent_hash: request_hash.into(),
            intent_json: intent.bytes().to_vec(),
            result_json: crate::canonical::canonical_bytes(&receipt.result)?,
        },
        opened_obligations,
    )
}

#[derive(Clone, Copy)]
pub(crate) enum HostSessionAuthority {
    Work,
}

impl HostSessionAuthority {
    #[allow(
        clippy::too_many_arguments,
        reason = "receipt persistence retains each scoped retry input"
    )]
    pub(super) fn persist<T: Serialize>(
        self,
        tx: &Transaction<'_>,
        project: &ProjectId,
        session: &SessionId,
        operation: &str,
        key: &str,
        intent: &CanonicalObject,
        result: &T,
        _now: DateTime<Utc>,
    ) -> Result<(), StoreError> {
        let Self::Work = self;
        if key.trim().is_empty() {
            return Err(StoreError::InvalidWork(
                "host operation idempotency key is empty".into(),
            ));
        }
        let stored = WorkHostReceipt {
            project_id: project.clone(),
            session_id: session.clone(),
            operation: operation.into(),
            idempotency_key: key.into(),
            intent: serde_json::from_slice(intent.bytes())?,
            result: serde_json::to_value(result)?,
        };
        let operation = work_operation(operation)?;
        let key = scoped_key(project, session, key)?;
        work::persist_operation_result(tx, operation, &key, intent.key(), &stored)
    }

    pub(super) fn verify_on(
        self,
        connection: &Connection,
        _project: &ProjectId,
        session: &SessionId,
        connection_token: &str,
    ) -> Result<(), StoreError> {
        let Self::Work = self;
        SqliteStore::verify_control_connection(connection, session, connection_token)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum HostReplaySource {
    LegacyControl,
    WorkOperation,
}

impl SqliteStore {
    /// Read an exact preserved historical receipt or an ordinary work receipt.
    /// No historical operation is executed or settled by this lookup.
    pub(super) fn replay_host_operation<T: DeserializeOwned>(
        tx: &Transaction<'_>,
        project: &ProjectId,
        session: &SessionId,
        operation: &str,
        key: &str,
        intent_hash: &ObjectId,
    ) -> Result<Option<T>, StoreError> {
        Self::replay_host_operation_with_source(tx, project, session, operation, key, intent_hash)
            .map(|replayed| replayed.map(|(receipt, _)| receipt))
    }

    pub(super) fn replay_host_operation_with_source<T: DeserializeOwned>(
        tx: &Transaction<'_>,
        project: &ProjectId,
        session: &SessionId,
        operation: &str,
        key: &str,
        intent_hash: &ObjectId,
    ) -> Result<Option<(T, HostReplaySource)>, StoreError> {
        if let Some(receipt) =
            SqliteStore::replay_control_operation(tx, session, operation, key, intent_hash)?
        {
            return Ok(Some((receipt, HostReplaySource::LegacyControl)));
        }
        let work_operation = work_operation(operation)?;
        let original_key = key;
        let key = scoped_key(project, session, key)?;
        let stored: Option<(String, Vec<u8>)> = tx
            .query_row(
                "SELECT request_hash, result_json FROM work_operation_results
             WHERE operation = ?1 AND idempotency_key = ?2",
                params![work_operation, key],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((hash, bytes)) = stored else {
            return Ok(None);
        };
        if hash != intent_hash.as_str() {
            return Err(StoreError::ControlOperationIdempotencyConflict {
                operation: operation.into(),
                key: original_key.into(),
            });
        }
        let receipt: WorkHostReceipt = serde_json::from_slice(&bytes)?;
        if receipt.project_id != *project
            || receipt.session_id != *session
            || receipt.operation != operation
            || receipt.idempotency_key != original_key
        {
            return Err(StoreError::InvalidWorkProjection(
                "ordinary host receipt scope or intent differs".into(),
            ));
        }
        serde_json::from_value(receipt.result)
            .map(|result| Some((result, HostReplaySource::WorkOperation)))
            .map_err(StoreError::Json)
    }

    /// Check that this connection still serves the session, on one read snapshot.
    pub(crate) fn verify_current_control_connection(
        &self,
        session_id: &SessionId,
        connection_token: &str,
    ) -> Result<(), StoreError> {
        work::on_one_snapshot(&self.connection, |connection| {
            Self::verify_control_connection(connection, session_id, connection_token)
        })
    }

    pub(crate) fn resume_work_connection(
        &mut self,
        session: &SessionId,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<String, StoreError> {
        super::admit_session_id(session)?;
        super::control_runtime::control_lifecycle_transaction(&mut self.connection, |tx| {
            Self::rotate_host_connection_on(tx, session, now)
        })
    }
    pub(super) fn rotate_host_connection_on(
        tx: &rusqlite::Transaction<'_>,
        session: &SessionId,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<String, StoreError> {
        let token = uuid::Uuid::now_v7().to_string();
        tx.execute(
            "INSERT INTO control_connections (session_id, connection_token, opened_at_ms)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(session_id) DO UPDATE SET
                    connection_token = excluded.connection_token,
                    opened_at_ms = excluded.opened_at_ms",
            rusqlite::params![session.0, token, now.timestamp_millis()],
        )?;
        Ok(token)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_receipt_persist_and_replay_skip_doctor_crosscheck_while_preserving_scope_conflict_and_doctor()
     {
        let mut store = SqliteStore::open_in_memory().expect("in-memory store");
        let project = ProjectId("project-host-session".into());
        let session = SessionId(uuid::Uuid::now_v7().to_string());
        let intent = CanonicalObject::freeze(&serde_json::json!({
            "kind": "synthetic_intent",
            "key": "op-1",
        }))
        .expect("intent");
        let other_intent = CanonicalObject::freeze(&serde_json::json!({
            "kind": "synthetic_intent",
            "key": "op-2",
        }))
        .expect("other intent");
        let missing_record = ObjectId::mint();
        let receipt_value = serde_json::json!({ "event": missing_record.as_str() });
        let now = Utc::now();

        // Persist writes the receipt directly without invoking doctor cross-table checks
        // against `objects` (the synthetic `event` object does not exist).
        super::super::control_runtime::control_lifecycle_transaction(&mut store.connection, |tx| {
            HostSessionAuthority::Work.persist(
                tx,
                &project,
                &session,
                "named_root_bind",
                "k1",
                &intent,
                &receipt_value,
                now,
            )
        })
        .expect("persist without doctor self-check");

        // Operational replay succeeds with a single decode and classifies as WorkOperation.
        let replayed = super::super::control_runtime::control_lifecycle_transaction(
            &mut store.connection,
            |tx| {
                SqliteStore::replay_host_operation_with_source::<serde_json::Value>(
                    tx,
                    &project,
                    &session,
                    "named_root_bind",
                    "k1",
                    intent.key(),
                )
            },
        )
        .expect("replay work receipt");
        assert_eq!(
            replayed,
            Some((receipt_value.clone(), HostReplaySource::WorkOperation))
        );

        // Idempotency conflict detection remains enforced on request_hash mismatch.
        let conflict = super::super::control_runtime::control_lifecycle_transaction(
            &mut store.connection,
            |tx| {
                SqliteStore::replay_host_operation_with_source::<serde_json::Value>(
                    tx,
                    &project,
                    &session,
                    "named_root_bind",
                    "k1",
                    other_intent.key(),
                )
            },
        );
        assert!(matches!(
            conflict,
            Err(StoreError::ControlOperationIdempotencyConflict { ref operation, ref key })
                if operation == "named_root_bind" && key == "k1"
        ));

        // Doctor still catches the missing canonical target object via verify_work_receipt_with_obligations_on.
        let report = store.verify_all().expect("doctor report");
        assert!(
            !report.is_healthy()
                && report
                    .invalid_work_records
                    .iter()
                    .any(|entry| entry.contains("host_named_root_bind")),
            "expected doctor to flag synthetic receipt with missing target object: {report:?}"
        );

        // Tampering an envelope scope field is rejected on replay.
        let key = scoped_key(&project, &session, "k1").expect("scoped key");
        let other_project = ProjectId("project-other".into());
        let mismatched = WorkHostReceipt {
            project_id: other_project,
            session_id: session.clone(),
            operation: "named_root_bind".into(),
            idempotency_key: "k1".into(),
            intent: serde_json::from_slice(intent.bytes()).expect("intent json"),
            result: receipt_value,
        };
        store
            .connection
            .execute(
                "UPDATE work_operation_results SET result_json = ?1
                 WHERE operation = 'host_named_root_bind' AND idempotency_key = ?2",
                params![serde_json::to_vec(&mismatched).expect("bytes"), key],
            )
            .expect("overwrite scope");
        let scope_err = super::super::control_runtime::control_lifecycle_transaction(
            &mut store.connection,
            |tx| {
                SqliteStore::replay_host_operation_with_source::<serde_json::Value>(
                    tx,
                    &project,
                    &session,
                    "named_root_bind",
                    "k1",
                    intent.key(),
                )
            },
        );
        assert!(matches!(
            scope_err,
            Err(StoreError::InvalidWorkProjection(ref message))
                if message.contains("scope or intent differs")
        ));
    }

    #[test]
    fn replay_host_operation_classifies_legacy_control_rows() {
        let mut store = SqliteStore::open_in_memory().expect("in-memory store");
        let project = ProjectId("project-legacy".into());
        let session = SessionId(uuid::Uuid::now_v7().to_string());
        let intent =
            CanonicalObject::freeze(&serde_json::json!({ "legacy": true })).expect("intent");
        let payload = serde_json::json!({ "event": ObjectId::mint().as_str() });
        store
            .connection
            .execute(
                "INSERT INTO control_operation_results
                 (session_id, operation, idempotency_key, intent_hash, intent_json, result_json, created_at_ms)
                 VALUES (?1, 'named_root_bind', 'legacy-k1', ?2, ?3, ?4, 1790000000000)",
                params![
                    session.0,
                    intent.key().as_str(),
                    intent.bytes(),
                    crate::canonical::canonical_bytes(&payload).expect("canonical payload"),
                ],
            )
            .expect("seed legacy row");
        let replayed = super::super::control_runtime::control_lifecycle_transaction(
            &mut store.connection,
            |tx| {
                SqliteStore::replay_host_operation_with_source::<serde_json::Value>(
                    tx,
                    &project,
                    &session,
                    "named_root_bind",
                    "legacy-k1",
                    intent.key(),
                )
            },
        )
        .expect("replay legacy row");
        assert_eq!(replayed, Some((payload, HostReplaySource::LegacyControl)));
    }
}
