//! Execution, run, and claim state readers within their existing snapshot wrappers.

use super::{
    Connection, OptionalExtension, RootExecution, RootExecutionId, StoreError, WorkClaim, WorkId,
    WorkItem, WorkRun, WorkRunId, latest_canonical_work_event_on_feed, load_work_run,
    parse_root_execution_id,
};

pub(super) fn load_work_run_on_snapshot(
    connection: &Connection,
    run_id: WorkRunId,
) -> Result<WorkRun, StoreError> {
    let row: Option<Vec<u8>> = connection
        .query_row(
            "SELECT run_json FROM work_runs WHERE run_id = ?1",
            [run_id.0.to_string()],
            |row| {
                super::super::search_budget::record_row(connection, row)?;
                row.get::<_, Vec<u8>>(0)
            },
        )
        .optional()?;
    let bytes =
        row.ok_or_else(|| StoreError::InvalidWorkProjection(format!("run {run_id:?} is missing")))?;
    let run: WorkRun = serde_json::from_slice(&bytes)?;
    if run.run_id != run_id || run.schema_version != crate::schema::SCHEMA_VERSION {
        return Err(StoreError::InvalidWorkProjection(format!(
            "work run {run_id:?} differs from its projection binding"
        )));
    }
    Ok(run)
}

pub(in crate::storage::work) fn active_run_snapshot(
    connection: &Connection,
    item: &WorkItem,
) -> Result<Option<WorkRun>, StoreError> {
    item.active_run_id
        .map(|run_id| load_work_run(connection, run_id))
        .transpose()
}

pub(in crate::storage::work) fn verify_root_execution_reference_on(
    connection: &Connection,
    address: &crate::domain::RootExecutionRef,
) -> Result<(), StoreError> {
    let event = latest_canonical_work_event_on_feed(
        connection,
        "root_work",
        &address.root_id.0.to_string(),
        "$.root_execution",
    )?;
    if event.root_execution.as_ref() != Some(address) {
        return Err(StoreError::InvalidWorkProjection(
            "root execution differs from its canonical event binding".into(),
        ));
    }
    Ok(())
}

pub(super) fn load_retained_root_execution_on_snapshot(
    connection: &Connection,
    root_execution_id: RootExecutionId,
) -> Result<RootExecution, StoreError> {
    let (execution, _) = super::super::root_state::projected(connection, root_execution_id)?;
    Ok(execution)
}

pub(super) fn active_root_execution_on_snapshot(
    connection: &Connection,
    root_id: WorkId,
) -> Result<Option<RootExecution>, StoreError> {
    let row: Option<String> = connection
        .query_row(
            "SELECT root_execution_id
             FROM work_root_executions
             WHERE root_id = ?1 AND state = 'active'",
            [root_id.0.to_string()],
            |row| row.get(0),
        )
        .optional()?;
    let Some(id) = row else {
        return Ok(None);
    };
    let (execution, _) =
        super::super::root_state::projected(connection, parse_root_execution_id(&id)?)?;
    if execution.root_id != root_id {
        return Err(StoreError::InvalidWorkProjection(format!(
            "active root execution for {root_id:?} differs from its root binding"
        )));
    }
    Ok(Some(execution))
}

pub(super) fn load_work_claim_on_snapshot(
    connection: &Connection,
    run_id: WorkRunId,
) -> Result<Option<WorkClaim>, StoreError> {
    let row: Option<Vec<u8>> = connection
        .query_row(
            "SELECT claim_json FROM work_claims WHERE run_id = ?1",
            [run_id.0.to_string()],
            |row| {
                super::super::search_budget::record_row(connection, row)?;
                row.get::<_, Vec<u8>>(0)
            },
        )
        .optional()?;
    let Some(bytes) = row else {
        return Ok(None);
    };
    let claim: WorkClaim = serde_json::from_slice(&bytes)?;
    if claim.run_id != run_id {
        return Err(StoreError::InvalidWorkProjection(format!(
            "work claim for {run_id:?} differs from its projection binding"
        )));
    }
    Ok(Some(claim))
}
