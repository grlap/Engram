use rusqlite::{Connection, OptionalExtension, TransactionBehavior};

use super::super::{SchemaDurability, SchemaOwner, StoreError};
use super::CURRENT_WORK_SCHEMA_VERSION;
use super::integrity::verify_work_catalog_projections;
use crate::{CanonicalObject, ObjectId, RestoredRecord, RestoredWorkEvidence};

#[cfg(test)]
mod tests;

const REBUILDABLE_WORK_SCHEMA_OBJECTS: &[(&str, &str)] = &[
    ("index", "work_task_sync_evidence_applicability_execution"),
    ("table", "work_task_sync_evidence_applicability_keys"),
    ("table", "work_task_sync_evidence_applicability"),
    ("table", "work_task_sync_acceptance_uses"),
    ("index", "work_task_sync_evidence_terminal_key"),
    ("table", "work_task_sync_evidence_terminals"),
    ("table", "work_task_sync_evidence_execution_keys"),
    ("index", "work_task_sync_feed_event_position"),
    ("index", "work_task_sync_feed_run_position"),
    ("table", "work_task_sync_evidence_feed_members"),
    ("table", "work_task_sync_evidence_witnesses"),
    ("index", "work_task_sync_evidence_members_original"),
    ("table", "work_task_sync_evidence_members"),
    ("table", "work_task_sync_evidence_imported"),
    ("table", "work_task_sync_evidence_origins"),
    ("table", "work_task_sync_evidence_packs"),
    ("table", "work_task_sync_origin_recovery_bindings"),
    ("index", "objects_task_sync_origin_recovery_operation"),
    ("index", "objects_task_sync_origin_recovery_predecessor"),
    ("table", "work_task_sync_producing_origin_heads"),
    ("table", "work_task_sync_producing_origin_members"),
    ("index", "objects_task_sync_producing_origin_project"),
    ("index", "objects_task_sync_producing_origin_operation"),
    ("table", "work_task_sync_exchange_operations"),
    ("table", "work_task_sync_exchange_heads"),
    ("index", "objects_task_sync_exchange_sequence"),
    ("index", "objects_task_sync_exchange_operation"),
    ("index", "objects_task_sync_exchange_key"),
    ("index", "objects_task_sync_exchange_prepared"),
    ("index", "objects_task_sync_exchange_checkpoint"),
    ("index", "objects_task_sync_custody_checkpoint"),
    ("index", "objects_task_sync_exchange_incoming_completed"),
    ("index", "objects_task_sync_exchange_outgoing_completed"),
    ("index", "objects_task_sync_exchange_delta_planning"),
    ("index", "objects_task_sync_exchange_successor_hold"),
    ("index", "objects_task_sync_membership_checkpoint"),
    ("index", "objects_task_sync_binding_scope"),
    ("index", "objects_task_sync_binding_successor"),
    ("index", "objects_task_sync_binding_root"),
    ("index", "objects_task_sync_exchange_push_started"),
    ("index", "objects_task_sync_exchange_reconciliation"),
    ("index", "objects_task_sync_exchange_reconciliation_key"),
    ("index", "objects_task_sync_exchange_retry_push_started"),
    ("table", "work_task_sync_reconciliation_active"),
    ("index", "work_task_sync_reconciliation_active_hold"),
    ("index", "work_task_sync_reconciliation_holds_by_hold"),
    ("trigger", "work_reconciliation_active_no_update"),
    ("trigger", "work_reconciliation_active_guard_delete"),
    ("table", "work_catalog_fts"),
    ("table", "work_note_fts"),
    ("index", "objects_work_evidence_gate_name"),
    ("index", "objects_work_event_work_id"),
    ("index", "objects_work_actor_session"),
    ("index", "objects_work_named_root_binding_bound"),
    ("index", "objects_work_remote_association_item"),
    ("index", "objects_task_sync_reconciliation_scope"),
    ("index", "objects_work_source_proposal_work"),
    ("index", "objects_work_source_key"),
    ("index", "work_items_source_snapshot"),
    ("index", "work_feed_entries_work_event_item"),
    ("index", "work_feed_entries_environment_cut"),
    ("index", "work_blockers_active"),
    ("index", "work_claims_holder_live"),
    ("index", "work_claims_live"),
    ("index", "work_handoff_offer_active"),
    ("index", "work_handoff_offer_from_live"),
    ("index", "work_handoff_offer_to_live"),
    ("index", "work_items_parent"),
    ("index", "work_items_assigned"),
    ("index", "work_items_catalog_after"),
    ("index", "work_items_ready"),
    ("index", "work_items_root"),
    ("index", "work_items_replacement_reverse"),
    ("index", "work_completion_seals_work"),
    ("index", "work_item_labels_lookup"),
    ("index", "work_prerequisites_reverse"),
    ("index", "work_root_execution_active"),
    ("index", "work_run_active"),
    ("index", "work_run_evidence_run"),
    ("index", "work_run_evidence_work"),
    ("index", "work_run_obligations_run"),
    ("table", "work_restored_records"),
    ("table", "work_observations"),
    ("table", "work_restored_evidence"),
    ("index", "work_restored_evidence_work"),
    ("index", "work_restored_evidence_gate"),
    ("index", "work_session_state_retention"),
    ("trigger", "work_feed_entries_require_work_id"),
    ("table", "work_project_feed_tasks"),
    ("index", "work_feed_entries_planning"),
    ("index", "work_project_feed_tasks_task"),
    ("table", "work_project_feed_coverage"),
    ("trigger", "work_open_participation_prune_closed"),
    ("index", "work_open_participation_actor"),
    ("index", "work_open_participation_session"),
    ("table", "work_open_participation"),
    ("table", "work_task_sync_folder_heads"),
    ("table", "work_task_sync_baseline"),
    ("index", "work_task_sync_baseline_retired"),
    ("table", "work_task_sync_baseline_heads"),
    ("table", "work_task_sync_graph_edges"),
    ("index", "work_task_sync_graph_edges_target"),
    ("table", "work_task_sync_graph_nodes"),
    ("table", "work_task_sync_graph_identity_members"),
    ("index", "work_task_sync_graph_identity_lookup"),
    ("index", "work_task_sync_graph_identity_original"),
    ("table", "work_task_sync_graph_heads"),
    ("table", "work_task_sync_source_heads"),
    ("table", "work_task_sync_shared_identity_members"),
    ("index", "work_task_sync_shared_identity_lookup"),
    ("table", "work_task_sync_document_members"),
];

pub(in crate::storage) fn owns_schema_object(name: &str) -> bool {
    name.starts_with("work_")
        || name.starts_with("objects_work_")
        || name == "objects_task_sync_reconciliation_scope"
        || name == "objects_task_sync_membership_checkpoint"
        || name == "objects_task_sync_custody_checkpoint"
        || name.starts_with("objects_task_sync_exchange_")
        || name.starts_with("objects_task_sync_binding_")
        || name.starts_with("objects_task_sync_producing_origin_")
        || name.starts_with("objects_task_sync_origin_recovery_")
}

pub(in crate::storage) fn is_rebuildable_schema_object(object_type: &str, name: &str) -> bool {
    (object_type == "table"
        && ["work_catalog_fts", "work_note_fts"]
            .iter()
            .any(|table| super::super::is_fts_schema_object(name, table)))
        || REBUILDABLE_WORK_SCHEMA_OBJECTS.contains(&(object_type, name))
}

/// An ordinary table repair drops and derives again from the records it
/// projects. A search index and its shadow tables are not in this list; they
/// are classified by SQLite's own kind wherever that matters.
pub(in crate::storage) fn is_rebuilt_projection_table(name: &str) -> bool {
    REBUILDABLE_WORK_SCHEMA_OBJECTS.contains(&("table", name))
}

pub(in crate::storage) fn preflight_schema(
    connection: &Connection,
    allow_initialization: bool,
) -> Result<(), StoreError> {
    let metadata_exists = connection.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM sqlite_master
             WHERE type = 'table' AND name = 'work_schema_metadata'
         )",
        [],
        |row| row.get::<_, bool>(0),
    )?;
    if !metadata_exists {
        #[cfg(test)]
        super::super::run_between_work_schema_probes();
        let existing_work_tables = connection.query_row(
            "SELECT COUNT(*) FROM sqlite_master
             WHERE type = 'table' AND name GLOB 'work_*'",
            [],
            |row| row.get::<_, i64>(0),
        )?;
        if existing_work_tables == 0 && allow_initialization {
            return Ok(());
        }
        return Err(super::super::different_build_store_error());
    }
    if current_work_durable_schema_issue(connection)?.is_some() {
        return Err(super::super::different_build_store_error());
    }
    let version = connection.query_row(
        "SELECT schema_version FROM work_schema_metadata WHERE singleton = 1",
        [],
        |row| row.get::<_, i64>(0),
    )?;
    super::super::require_current_schema_marker(version, CURRENT_WORK_SCHEMA_VERSION)
}

pub(super) fn current_work_durable_schema_issue(
    connection: &Connection,
) -> Result<Option<String>, StoreError> {
    super::super::current_schema_definition_issue(
        connection,
        SchemaOwner::Work,
        SchemaDurability::Durable,
    )
}

fn current_work_rebuildable_schema_issue(
    connection: &Connection,
) -> Result<Option<String>, StoreError> {
    super::super::current_schema_definition_issue(
        connection,
        SchemaOwner::Work,
        SchemaDurability::Rebuildable,
    )
}

pub(in crate::storage) fn schema_version(connection: &Connection) -> Result<i64, StoreError> {
    connection
        .query_row(
            "SELECT schema_version FROM work_schema_metadata WHERE singleton = 1",
            [],
            |row| row.get::<_, i64>(0),
        )
        .optional()?
        .ok_or_else(|| {
            StoreError::InvalidWorkProjection(
                "local-work schema metadata has no singleton row".into(),
            )
        })
}

pub(in crate::storage) fn require_work_schema_version(
    connection: &Connection,
    expected_version: i64,
) -> Result<(), StoreError> {
    let version = schema_version(connection)?;
    super::super::require_current_schema_marker(version, expected_version)
}

pub(in crate::storage) fn initialize_schema(
    connection: &mut Connection,
    allow_initialization: bool,
) -> Result<(), StoreError> {
    preflight_schema(connection, allow_initialization)?;
    if current_work_schema_is_complete(connection)? {
        return Ok(());
    }
    let metadata_exists = connection.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM sqlite_master
             WHERE type = 'table' AND name = 'work_schema_metadata'
         )",
        [],
        |row| row.get::<_, bool>(0),
    )?;
    if metadata_exists {
        return Err(StoreError::InvalidWorkProjection(
            super::super::schema_diagnostics::WORK_PROJECTION_REFUSAL.into(),
        ));
    }
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    preflight_schema(&transaction, allow_initialization)?;
    create_schema_on(&transaction)?;
    transaction.commit()?;
    Ok(())
}

/// Creates the work schema and its marker inside the caller's write
/// transaction, so a new store's core and work schemas commit together.
pub(in crate::storage) fn create_schema_on(connection: &Connection) -> Result<(), StoreError> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS work_schema_metadata (
             singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
             schema_version INTEGER NOT NULL CHECK(schema_version > 0)
         ) STRICT;
         CREATE TABLE IF NOT EXISTS work_items (
             work_id TEXT PRIMARY KEY,
             project_id TEXT NOT NULL,
             short_ref TEXT NOT NULL,
             root_id TEXT NOT NULL REFERENCES work_items(work_id),
             parent_id TEXT REFERENCES work_items(work_id),
             child_requirement TEXT NOT NULL,
             lifecycle TEXT NOT NULL,
             priority INTEGER NOT NULL,
             assigned_to TEXT,
             assigned_to_key TEXT,
             search_text_key TEXT NOT NULL DEFAULT '',
             deferred_until_ms INTEGER,
             revision INTEGER NOT NULL,
             active_run_id TEXT,
             superseded_by TEXT REFERENCES work_items(work_id),
             source_snapshot_id TEXT REFERENCES objects(object_id),
             latest_event_id TEXT REFERENCES objects(object_id),
             created_at_ms INTEGER NOT NULL,
             updated_at_ms INTEGER NOT NULL,
             item_json BLOB NOT NULL,
             UNIQUE(project_id, short_ref),
             CHECK(priority BETWEEN 0 AND 4),
             CHECK(revision > 0)
         ) STRICT;
         CREATE INDEX IF NOT EXISTS work_items_ready
             ON work_items(project_id, lifecycle, priority, deferred_until_ms, created_at_ms);
         CREATE INDEX IF NOT EXISTS work_items_parent
             ON work_items(parent_id, lifecycle);
         CREATE INDEX IF NOT EXISTS work_items_root
             ON work_items(project_id, root_id, work_id);
         CREATE INDEX IF NOT EXISTS work_items_replacement_reverse
             ON work_items(superseded_by, work_id) WHERE superseded_by IS NOT NULL;
         CREATE TABLE IF NOT EXISTS work_item_labels (
             work_id TEXT NOT NULL REFERENCES work_items(work_id) ON DELETE CASCADE,
             label_key TEXT NOT NULL,
             PRIMARY KEY(work_id, label_key)
         ) STRICT;
         CREATE INDEX IF NOT EXISTS work_item_labels_lookup
             ON work_item_labels(label_key, work_id);
         CREATE VIRTUAL TABLE IF NOT EXISTS work_catalog_fts USING fts5(
             work_id UNINDEXED,
             search_text,
             tokenize='trigram'
         );
         CREATE TABLE IF NOT EXISTS work_root_executions (
             root_execution_id TEXT PRIMARY KEY,
             project_id TEXT NOT NULL,
             root_id TEXT NOT NULL REFERENCES work_items(work_id),
             generation INTEGER NOT NULL,
             state TEXT NOT NULL,
             revision INTEGER NOT NULL,
             created_at_ms INTEGER NOT NULL,
             updated_at_ms INTEGER NOT NULL,
             header_json BLOB NOT NULL,
             head_id TEXT NOT NULL REFERENCES objects(object_id),
             UNIQUE(root_id, generation)
         ) STRICT;
         CREATE TABLE IF NOT EXISTS work_root_members (
             root_execution_id TEXT NOT NULL REFERENCES work_root_executions(root_execution_id),
             member_hash TEXT NOT NULL,
             member_json BLOB NOT NULL,
             PRIMARY KEY(root_execution_id, member_hash)
         ) STRICT;
         CREATE UNIQUE INDEX IF NOT EXISTS work_root_execution_active
             ON work_root_executions(root_id) WHERE state = 'active';
         CREATE TABLE IF NOT EXISTS work_runs (
             run_id TEXT PRIMARY KEY,
             root_execution_id TEXT NOT NULL REFERENCES work_root_executions(root_execution_id),
             work_id TEXT NOT NULL REFERENCES work_items(work_id),
             generation INTEGER NOT NULL,
             executor_session_id TEXT,
             state TEXT NOT NULL,
             revision INTEGER NOT NULL,
             claim_fence_head INTEGER NOT NULL DEFAULT 0,
             last_checkpoint_id TEXT REFERENCES objects(object_id),
             completion_seal_id TEXT REFERENCES objects(object_id),
             created_at_ms INTEGER NOT NULL,
             updated_at_ms INTEGER NOT NULL,
             run_json BLOB NOT NULL,
             UNIQUE(work_id, generation),
             CHECK(revision > 0),
             CHECK(claim_fence_head >= 0)
         ) STRICT;
         CREATE UNIQUE INDEX IF NOT EXISTS work_run_active
             ON work_runs(work_id) WHERE state != 'completed' AND state != 'cancelled'
                 AND state != 'superseded_by_import';
         CREATE TABLE IF NOT EXISTS work_task_sync_import_heads (
             project_id TEXT NOT NULL,
             work_id TEXT NOT NULL REFERENCES work_items(work_id),
             head_id TEXT NOT NULL REFERENCES objects(object_id),
             PRIMARY KEY(project_id, work_id)
         ) STRICT;
         CREATE TABLE IF NOT EXISTS work_task_sync_reconciliation_holds (
             run_id TEXT PRIMARY KEY REFERENCES work_runs(run_id),
             hold_id TEXT NOT NULL REFERENCES objects(object_id),
             resolution_id TEXT REFERENCES objects(object_id)
         ) STRICT;
         CREATE TABLE IF NOT EXISTS work_claims (
             run_id TEXT PRIMARY KEY REFERENCES work_runs(run_id),
             work_id TEXT NOT NULL REFERENCES work_items(work_id),
             claim_id TEXT NOT NULL UNIQUE,
             holder_session_id TEXT NOT NULL,
             state TEXT NOT NULL,
             expires_at_ms INTEGER NOT NULL,
             revision INTEGER NOT NULL,
             fence INTEGER NOT NULL,
             claim_json BLOB NOT NULL,
             CHECK(revision > 0),
             CHECK(fence > 0)
         ) STRICT;
         CREATE INDEX IF NOT EXISTS work_claims_live
             ON work_claims(work_id, state, expires_at_ms);
         CREATE INDEX IF NOT EXISTS work_claims_holder_live
             ON work_claims(holder_session_id, state, expires_at_ms, work_id);
         CREATE TABLE IF NOT EXISTS work_handoff_offers (
             offer_id TEXT PRIMARY KEY,
             run_id TEXT NOT NULL REFERENCES work_runs(run_id),
             work_id TEXT NOT NULL REFERENCES work_items(work_id),
             state TEXT NOT NULL,
             expires_at_ms INTEGER NOT NULL,
             offer_object_id TEXT REFERENCES objects(object_id),
             offer_json BLOB NOT NULL
         ) STRICT;
         CREATE UNIQUE INDEX IF NOT EXISTS work_handoff_offer_active
             ON work_handoff_offers(run_id) WHERE state = 'offered';
         CREATE INDEX IF NOT EXISTS work_handoff_offer_from_live
             ON work_handoff_offers(
                 json_extract(offer_json, '$.from'), expires_at_ms, work_id
             ) WHERE state = 'offered';
         CREATE INDEX IF NOT EXISTS work_handoff_offer_to_live
             ON work_handoff_offers(
                 json_extract(offer_json, '$.to'), expires_at_ms, work_id
             ) WHERE state = 'offered';
         CREATE TABLE IF NOT EXISTS work_prerequisites (
             work_id TEXT NOT NULL REFERENCES work_items(work_id),
             prerequisite_id TEXT NOT NULL REFERENCES work_items(work_id),
             event_id TEXT NOT NULL REFERENCES objects(object_id),
             PRIMARY KEY(work_id, prerequisite_id),
             CHECK(work_id != prerequisite_id)
         ) STRICT;
         CREATE INDEX IF NOT EXISTS work_prerequisites_reverse
             ON work_prerequisites(prerequisite_id, work_id);
         CREATE TABLE IF NOT EXISTS work_blockers (
             blocker_id TEXT PRIMARY KEY,
             work_id TEXT NOT NULL REFERENCES work_items(work_id),
             state TEXT NOT NULL,
             blocker_json BLOB NOT NULL,
             created_event_id TEXT NOT NULL REFERENCES objects(object_id),
             cleared_event_id TEXT REFERENCES objects(object_id)
         ) STRICT;
         CREATE INDEX IF NOT EXISTS work_blockers_active
             ON work_blockers(work_id, state);
         CREATE TABLE IF NOT EXISTS work_restored_records (
             work_id TEXT NOT NULL REFERENCES work_items(work_id) ON DELETE CASCADE,
             generation_index INTEGER NOT NULL,
             record_id TEXT NOT NULL UNIQUE REFERENCES objects(object_id),
             PRIMARY KEY(work_id, generation_index),
             CHECK(generation_index >= 0)
         ) STRICT;
         CREATE TABLE IF NOT EXISTS work_restored_evidence (
             evidence_id TEXT PRIMARY KEY REFERENCES objects(object_id),
             work_id TEXT NOT NULL REFERENCES work_items(work_id) ON DELETE CASCADE,
             record_id TEXT NOT NULL REFERENCES objects(object_id),
             sequence INTEGER NOT NULL,
             gate_name TEXT,
             created_at_ms INTEGER NOT NULL,
             UNIQUE(work_id, sequence),
             CHECK(sequence > 0)
         ) STRICT;
         CREATE INDEX IF NOT EXISTS work_restored_evidence_work
             ON work_restored_evidence(work_id, sequence, evidence_id);
         CREATE INDEX IF NOT EXISTS work_restored_evidence_gate
             ON work_restored_evidence(work_id, gate_name, sequence, evidence_id)
             WHERE gate_name IS NOT NULL;
         CREATE TABLE IF NOT EXISTS work_run_evidence (
             evidence_id TEXT PRIMARY KEY REFERENCES objects(object_id),
             work_id TEXT NOT NULL REFERENCES work_items(work_id),
             run_id TEXT NOT NULL REFERENCES work_runs(run_id),
             evidence_kind TEXT NOT NULL DEFAULT 'generic',
             workspace_id TEXT,
             source_revision TEXT,
             producer_session_id TEXT,
             producer_observation_id TEXT REFERENCES objects(object_id),
             check_fingerprint TEXT,
             verification_result TEXT,
             observed_at_ms INTEGER,
             environment_fingerprint TEXT,
             environment_evidence_id TEXT REFERENCES objects(object_id),
             components_json BLOB
         ) STRICT;
         CREATE INDEX IF NOT EXISTS work_run_evidence_run
             ON work_run_evidence(run_id, evidence_id);
         CREATE INDEX IF NOT EXISTS work_run_evidence_work
             ON work_run_evidence(work_id, evidence_id);
         CREATE TABLE IF NOT EXISTS work_run_obligations (
             obligation_id TEXT PRIMARY KEY,
             definition_id TEXT NOT NULL UNIQUE REFERENCES objects(object_id),
             project_id TEXT NOT NULL,
             root_execution_id TEXT NOT NULL REFERENCES work_root_executions(root_execution_id),
             root_id TEXT NOT NULL REFERENCES work_items(work_id),
             work_id TEXT NOT NULL REFERENCES work_items(work_id),
             run_id TEXT NOT NULL REFERENCES work_runs(run_id),
             work_revision INTEGER NOT NULL,
             rule_set_id TEXT NOT NULL REFERENCES objects(object_id),
             rule_id TEXT NOT NULL,
             rule_version INTEGER NOT NULL,
             triggering_observation_id TEXT NOT NULL REFERENCES objects(object_id),
             trigger_position INTEGER NOT NULL,
             check_kind TEXT NOT NULL,
             check_fingerprint TEXT,
             state TEXT NOT NULL,
             resolution_id TEXT UNIQUE REFERENCES objects(object_id),
             resolution_kind TEXT,
             evidence_id TEXT REFERENCES objects(object_id),
             opened_at_ms INTEGER NOT NULL,
             resolved_at_ms INTEGER,
             UNIQUE(run_id, rule_id, rule_version, triggering_observation_id),
             CHECK(work_revision > 0),
             CHECK(rule_version > 0),
             CHECK(trigger_position > 0)
         ) STRICT;
         CREATE INDEX IF NOT EXISTS work_run_obligations_run
             ON work_run_obligations(run_id, state, trigger_position, obligation_id);
         CREATE TABLE IF NOT EXISTS work_completion_seals (
             seal_id TEXT PRIMARY KEY REFERENCES objects(object_id),
             work_id TEXT NOT NULL REFERENCES work_items(work_id),
             run_id TEXT NOT NULL UNIQUE REFERENCES work_runs(run_id),
             root_execution_id TEXT NOT NULL REFERENCES work_root_executions(root_execution_id),
             seal_json BLOB NOT NULL
         ) STRICT;
         CREATE INDEX IF NOT EXISTS work_completion_seals_work
             ON work_completion_seals(work_id, seal_id);
         CREATE TABLE IF NOT EXISTS work_feed_heads (
             feed_kind TEXT NOT NULL,
             feed_id TEXT NOT NULL,
             position INTEGER NOT NULL,
             PRIMARY KEY(feed_kind, feed_id),
             CHECK(position >= 0)
         ) STRICT;
         CREATE TABLE IF NOT EXISTS work_feed_entries (
             feed_kind TEXT NOT NULL,
             feed_id TEXT NOT NULL,
             position INTEGER NOT NULL,
             object_kind TEXT NOT NULL,
             object_id TEXT NOT NULL REFERENCES objects(object_id),
             work_id TEXT REFERENCES work_items(work_id),
             PRIMARY KEY(feed_kind, feed_id, position),
             UNIQUE(feed_kind, feed_id, object_id),
             FOREIGN KEY(feed_kind, feed_id)
                 REFERENCES work_feed_heads(feed_kind, feed_id)
         ) STRICT;
         CREATE INDEX IF NOT EXISTS objects_work_remote_association_item
             ON objects(json_extract(CAST(canonical_json AS TEXT), '$.request.association.binding.work_id'))
             WHERE object_kind = 'remote_verification_association';
         CREATE INDEX IF NOT EXISTS objects_work_source_proposal_work
             ON objects(json_extract(canonical_json, '$.work_id'))
             WHERE object_kind = 'work_source_proposal';
         CREATE INDEX IF NOT EXISTS objects_work_source_key
             ON objects(json_extract(canonical_json, '$.adapter_kind'), json_extract(canonical_json, '$.canonical_ref'))
             WHERE object_kind = 'work_source_snapshot';
         CREATE INDEX IF NOT EXISTS work_items_source_snapshot
             ON work_items(source_snapshot_id, project_id);
         CREATE INDEX IF NOT EXISTS objects_work_event_work_id
             ON objects(json_extract(canonical_json, '$.work_id'))
             WHERE object_kind = 'work_event';
         CREATE INDEX IF NOT EXISTS objects_work_actor_session
             ON objects(
                 replace(
                     replace(
                         replace(
                             replace(
                                 lower(
                                     CASE WHEN json_valid(canonical_json) THEN
                                         CASE
                                             WHEN object_kind IN ('verification_evidence', 'environment_evidence')
                                                  THEN json_extract(canonical_json, '$.binding.work_id')
                                             WHEN object_kind = 'imported_evidence_consumption'
                                                  THEN json_extract(canonical_json, '$.request.binding.work_id')
                                             ELSE json_extract(canonical_json, '$.work_id')
                                         END
                                     END
                                 ),
                                 'urn:uuid:', ''
                             ),
                             '{', ''
                         ),
                         '}', ''
                     ),
                     '-', ''
                 ),
                 CASE WHEN json_valid(canonical_json)
                      THEN json_extract(canonical_json, '$.actor.session_id') END,
                 object_kind,
                 object_id
             )
             WHERE object_kind IN (
                 'work_event',
                 'work_evidence',
                 'verification_evidence',
                 'environment_evidence',
                 'imported_evidence_consumption',
                 'work_restored_evidence',
                 'work_observation'
             )
               AND CASE WHEN json_valid(canonical_json)
                        THEN json_type(canonical_json, '$.actor.session_id') END = 'text';
         CREATE INDEX IF NOT EXISTS objects_work_named_root_binding_bound
             ON objects(
                 CASE WHEN json_valid(canonical_json)
                      THEN json_extract(canonical_json, '$.claim_id') END,
                 CASE WHEN json_valid(canonical_json)
                      THEN json_extract(canonical_json, '$.generation') END
             )
             WHERE object_kind = 'named_root_binding'
               AND CASE WHEN json_valid(canonical_json)
                        THEN json_extract(canonical_json, '$.kind') END = 'bound';
         CREATE INDEX IF NOT EXISTS objects_task_sync_reconciliation_scope
             ON objects(object_kind,
                 CASE WHEN object_kind='task_sync_reconciliation_hold'
                      THEN json_extract(canonical_json, '$.project_id')
                      ELSE json_extract(canonical_json, '$.binding') END,
                 json_extract(canonical_json, '$.transition.prepared'))
             WHERE object_kind IN ('task_sync_reconciliation_hold', 'task_sync_exchange_event')
               AND json_valid(canonical_json);
         CREATE INDEX IF NOT EXISTS objects_work_evidence_gate_name
             ON objects(
                 json_extract(canonical_json, '$.run_id'),
                 json_extract(canonical_json, '$.gate.name')
             )
             WHERE object_kind = 'work_evidence'
               AND json_type(canonical_json, '$.gate') = 'object';
         CREATE TABLE IF NOT EXISTS work_operation_results (
             operation TEXT NOT NULL,
             idempotency_key TEXT NOT NULL,
             request_hash TEXT NOT NULL,
             result_json BLOB NOT NULL,
             PRIMARY KEY(operation, idempotency_key)
         ) STRICT;
         CREATE TABLE IF NOT EXISTS work_session_state (
             project_id TEXT NOT NULL,
             session_id TEXT NOT NULL,
             focused_work_id TEXT REFERENCES work_items(work_id),
             project_cursor INTEGER NOT NULL DEFAULT 0 CHECK(project_cursor >= 0),
             tentative_project_cursor INTEGER CHECK(tentative_project_cursor >= 0),
             tentative_delivery_token TEXT,
             tentative_delivery_payload BLOB,
             updated_at_ms INTEGER NOT NULL,
             PRIMARY KEY(project_id, session_id)
         ) STRICT;
         CREATE TABLE IF NOT EXISTS work_protocol_attempts (
             project_id TEXT NOT NULL,
             session_id TEXT NOT NULL,
             operation TEXT NOT NULL,
             idempotency_key TEXT NOT NULL,
             request_hash TEXT NOT NULL,
             basis_hash TEXT,
             basis_json BLOB,
             initiated_at_ms INTEGER NOT NULL,
             result_id TEXT REFERENCES objects(object_id),
             result_json BLOB,
             PRIMARY KEY(project_id, session_id, operation, idempotency_key)
         ) STRICT;",
    )?;
    connection.execute(
        "INSERT INTO work_schema_metadata (singleton, schema_version)
         VALUES (1, ?1) ON CONFLICT(singleton) DO NOTHING",
        [CURRENT_WORK_SCHEMA_VERSION],
    )?;
    connection.execute_batch(
        "CREATE INDEX IF NOT EXISTS work_feed_entries_work_event_item
             ON work_feed_entries(feed_kind, work_id, position DESC)
             WHERE object_kind = 'work_event' AND work_id IS NOT NULL;
         CREATE INDEX IF NOT EXISTS work_feed_entries_environment_cut
             ON work_feed_entries(feed_id, position, object_id)
             WHERE feed_kind = 'run_execution'
               AND object_kind = 'environment_evidence';
         CREATE TRIGGER IF NOT EXISTS work_feed_entries_require_work_id
             BEFORE INSERT ON work_feed_entries
             WHEN NEW.object_kind = 'work_event' AND NEW.work_id IS NULL
             BEGIN
                 SELECT RAISE(ABORT, 'work-event feed entry requires work_id');
             END;
         CREATE INDEX IF NOT EXISTS work_items_assigned
             ON work_items(project_id, assigned_to_key, work_id);
         CREATE INDEX IF NOT EXISTS work_items_catalog_after
             ON work_items(project_id, work_id);
         CREATE INDEX IF NOT EXISTS work_session_state_retention
             ON work_session_state(project_id, updated_at_ms, session_id);",
    )?;
    super::observation::create_schema(connection)?;
    super::task_sync::evidence::create_schema(connection)?;
    super::task_sync::reconciliation::active::create_schema(connection)?;
    super::note_index::create_schema(connection)?;
    super::feed_tasks::create_schema(connection)?;
    super::open_participation::create_schema(connection)?;
    super::task_sync::baseline::create_schema(connection)?;
    super::task_sync::folder_head::create_schema(connection)?;
    super::task_sync::ledger::view::create_schema(connection)?;
    super::task_sync::producing_origin::view::create_schema(connection)?;
    super::task_sync::closure::documents::create_schema(connection)?;
    super::task_sync::closure::graph::create_schema(connection)?;
    connection.execute(
        "UPDATE work_schema_metadata SET schema_version = ?1 WHERE singleton = 1",
        [CURRENT_WORK_SCHEMA_VERSION],
    )?;
    Ok(())
}

/// Rebuilds every local-work projection that repair owns. A restored record
/// or restored evidence that cannot be projected is left out and named in
/// the returned findings, so the caller refuses the whole repair and rolls
/// it back with every such record listed.
pub(in crate::storage) fn repair_rebuildable_schema_on(
    connection: &Connection,
) -> Result<Vec<String>, StoreError> {
    preflight_schema(connection, false)?;
    for (_, object) in REBUILDABLE_WORK_SCHEMA_OBJECTS {
        super::super::drop_schema_object(connection, object)?;
    }
    // Catalog search reads work_id from this table's FTS5 content table, as
    // its column c0, so keep work_id first and the default content mode here
    // and in the schema creation above.
    connection.execute_batch(
        "CREATE VIRTUAL TABLE IF NOT EXISTS work_catalog_fts USING fts5(
             work_id UNINDEXED,
             search_text,
             tokenize='trigram'
         );
         CREATE INDEX IF NOT EXISTS work_items_ready
             ON work_items(project_id, lifecycle, priority, deferred_until_ms, created_at_ms);
         CREATE INDEX IF NOT EXISTS work_items_parent
             ON work_items(parent_id, lifecycle);
         CREATE INDEX IF NOT EXISTS work_items_root
             ON work_items(project_id, root_id, work_id);
         CREATE INDEX IF NOT EXISTS work_items_replacement_reverse
             ON work_items(superseded_by, work_id) WHERE superseded_by IS NOT NULL;
         CREATE INDEX IF NOT EXISTS work_completion_seals_work
             ON work_completion_seals(work_id, seal_id);
         CREATE INDEX IF NOT EXISTS work_item_labels_lookup
             ON work_item_labels(label_key, work_id);
         CREATE UNIQUE INDEX IF NOT EXISTS work_root_execution_active
             ON work_root_executions(root_id) WHERE state = 'active';
         CREATE UNIQUE INDEX IF NOT EXISTS work_run_active
             ON work_runs(work_id) WHERE state != 'completed' AND state != 'cancelled'
                 AND state != 'superseded_by_import';
         CREATE INDEX IF NOT EXISTS work_claims_live
             ON work_claims(work_id, state, expires_at_ms);
         CREATE INDEX IF NOT EXISTS work_claims_holder_live
             ON work_claims(holder_session_id, state, expires_at_ms, work_id);
         CREATE UNIQUE INDEX IF NOT EXISTS work_handoff_offer_active
             ON work_handoff_offers(run_id) WHERE state = 'offered';
         CREATE INDEX IF NOT EXISTS work_handoff_offer_from_live
             ON work_handoff_offers(
                 json_extract(offer_json, '$.from'), expires_at_ms, work_id
             ) WHERE state = 'offered';
         CREATE INDEX IF NOT EXISTS work_handoff_offer_to_live
             ON work_handoff_offers(
                 json_extract(offer_json, '$.to'), expires_at_ms, work_id
             ) WHERE state = 'offered';
         CREATE INDEX IF NOT EXISTS work_prerequisites_reverse
             ON work_prerequisites(prerequisite_id, work_id);
         CREATE INDEX IF NOT EXISTS work_blockers_active
             ON work_blockers(work_id, state);
         CREATE TABLE IF NOT EXISTS work_restored_records (
             work_id TEXT NOT NULL REFERENCES work_items(work_id) ON DELETE CASCADE,
             generation_index INTEGER NOT NULL,
             record_id TEXT NOT NULL UNIQUE REFERENCES objects(object_id),
             PRIMARY KEY(work_id, generation_index),
             CHECK(generation_index >= 0)
         ) STRICT;
         CREATE TABLE IF NOT EXISTS work_restored_evidence (
             evidence_id TEXT PRIMARY KEY REFERENCES objects(object_id),
             work_id TEXT NOT NULL REFERENCES work_items(work_id) ON DELETE CASCADE,
             record_id TEXT NOT NULL REFERENCES objects(object_id),
             sequence INTEGER NOT NULL,
             gate_name TEXT,
             created_at_ms INTEGER NOT NULL,
             UNIQUE(work_id, sequence),
             CHECK(sequence > 0)
         ) STRICT;
         CREATE INDEX IF NOT EXISTS work_restored_evidence_work
             ON work_restored_evidence(work_id, sequence, evidence_id);
         CREATE INDEX IF NOT EXISTS work_restored_evidence_gate
             ON work_restored_evidence(work_id, gate_name, sequence, evidence_id)
             WHERE gate_name IS NOT NULL;
         CREATE INDEX IF NOT EXISTS work_run_evidence_run
             ON work_run_evidence(run_id, evidence_id);
         CREATE INDEX IF NOT EXISTS work_run_evidence_work
             ON work_run_evidence(work_id, evidence_id);
         CREATE INDEX IF NOT EXISTS work_run_obligations_run
             ON work_run_obligations(run_id, state, trigger_position, obligation_id);
         CREATE INDEX IF NOT EXISTS objects_work_remote_association_item
             ON objects(json_extract(CAST(canonical_json AS TEXT), '$.request.association.binding.work_id'))
             WHERE object_kind = 'remote_verification_association';
         CREATE INDEX IF NOT EXISTS objects_work_source_proposal_work
             ON objects(json_extract(canonical_json, '$.work_id'))
             WHERE object_kind = 'work_source_proposal';
         CREATE INDEX IF NOT EXISTS objects_work_source_key
             ON objects(json_extract(canonical_json, '$.adapter_kind'), json_extract(canonical_json, '$.canonical_ref'))
             WHERE object_kind = 'work_source_snapshot';
         CREATE INDEX IF NOT EXISTS work_items_source_snapshot
             ON work_items(source_snapshot_id, project_id);
         CREATE INDEX IF NOT EXISTS objects_work_event_work_id
             ON objects(json_extract(canonical_json, '$.work_id'))
             WHERE object_kind = 'work_event';
         CREATE INDEX IF NOT EXISTS objects_work_actor_session
             ON objects(
                 replace(
                     replace(
                         replace(
                             replace(
                                 lower(
                                     CASE WHEN json_valid(canonical_json) THEN
                                         CASE
                                             WHEN object_kind IN ('verification_evidence', 'environment_evidence')
                                                  THEN json_extract(canonical_json, '$.binding.work_id')
                                             WHEN object_kind = 'imported_evidence_consumption'
                                                  THEN json_extract(canonical_json, '$.request.binding.work_id')
                                             ELSE json_extract(canonical_json, '$.work_id')
                                         END
                                     END
                                 ),
                                 'urn:uuid:', ''
                             ),
                             '{', ''
                         ),
                         '}', ''
                     ),
                     '-', ''
                 ),
                 CASE WHEN json_valid(canonical_json)
                      THEN json_extract(canonical_json, '$.actor.session_id') END,
                 object_kind,
                 object_id
             )
             WHERE object_kind IN (
                 'work_event',
                 'work_evidence',
                 'verification_evidence',
                 'environment_evidence',
                 'imported_evidence_consumption',
                 'work_restored_evidence',
                 'work_observation'
             )
               AND CASE WHEN json_valid(canonical_json)
                        THEN json_type(canonical_json, '$.actor.session_id') END = 'text';
         CREATE INDEX IF NOT EXISTS objects_work_named_root_binding_bound
             ON objects(
                 CASE WHEN json_valid(canonical_json)
                      THEN json_extract(canonical_json, '$.claim_id') END,
                 CASE WHEN json_valid(canonical_json)
                      THEN json_extract(canonical_json, '$.generation') END
             )
             WHERE object_kind = 'named_root_binding'
               AND CASE WHEN json_valid(canonical_json)
                        THEN json_extract(canonical_json, '$.kind') END = 'bound';
         CREATE INDEX IF NOT EXISTS objects_task_sync_reconciliation_scope
             ON objects(object_kind,
                 CASE WHEN object_kind='task_sync_reconciliation_hold'
                      THEN json_extract(canonical_json, '$.project_id')
                      ELSE json_extract(canonical_json, '$.binding') END,
                 json_extract(canonical_json, '$.transition.prepared'))
             WHERE object_kind IN ('task_sync_reconciliation_hold', 'task_sync_exchange_event')
               AND json_valid(canonical_json);
         CREATE INDEX IF NOT EXISTS objects_work_evidence_gate_name
             ON objects(
                 json_extract(canonical_json, '$.run_id'),
                 json_extract(canonical_json, '$.gate.name')
             )
             WHERE object_kind = 'work_evidence'
               AND json_type(canonical_json, '$.gate') = 'object';
         CREATE INDEX IF NOT EXISTS work_feed_entries_work_event_item
             ON work_feed_entries(feed_kind, work_id, position DESC)
             WHERE object_kind = 'work_event' AND work_id IS NOT NULL;
         CREATE INDEX IF NOT EXISTS work_feed_entries_environment_cut
             ON work_feed_entries(feed_id, position, object_id)
             WHERE feed_kind = 'run_execution'
               AND object_kind = 'environment_evidence';
         CREATE INDEX IF NOT EXISTS work_session_state_retention
             ON work_session_state(project_id, updated_at_ms, session_id);
         CREATE TRIGGER IF NOT EXISTS work_feed_entries_require_work_id
             BEFORE INSERT ON work_feed_entries
             WHEN NEW.object_kind = 'work_event' AND NEW.work_id IS NULL
             BEGIN
                 SELECT RAISE(ABORT, 'work-event feed entry requires work_id');
             END;
         CREATE INDEX IF NOT EXISTS work_items_assigned
             ON work_items(project_id, assigned_to_key, work_id);
         CREATE INDEX IF NOT EXISTS work_items_catalog_after
             ON work_items(project_id, work_id);",
    )?;
    super::observation::create_schema(connection)?;
    super::task_sync::evidence::create_schema(connection)?;
    super::task_sync::reconciliation::active::create_schema(connection)?;
    super::note_index::create_schema(connection)?;
    super::feed_tasks::create_schema(connection)?;
    super::open_participation::create_schema(connection)?;
    super::task_sync::baseline::create_schema(connection)?;
    super::task_sync::folder_head::create_schema(connection)?;
    super::task_sync::ledger::view::create_schema(connection)?;
    super::task_sync::producing_origin::view::create_schema(connection)?;
    super::task_sync::closure::documents::create_schema(connection)?;
    super::task_sync::closure::graph::create_schema(connection)?;
    super::task_sync::evidence::rebuild(connection)?;
    let mut restored_findings = rebuild_restored_projections_on(connection)?;
    restored_findings.extend(super::task_sync::producing_origin::view::rebuild(
        connection,
    )?);
    super::task_sync::ledger::recovery::projection::rebuild(connection)?;
    restored_findings.extend(super::task_sync::ledger::view::rebuild_for_repair(
        connection,
    )?);
    super::task_sync::reconciliation::active::rebuild(connection)?;
    restored_findings.extend(super::observation::rebuild(connection)?);
    restored_findings.extend(super::note_index::rebuild_for_repair(connection)?);
    restored_findings.extend(super::feed_tasks::rebuild(connection)?);
    restored_findings.extend(super::open_participation::rebuild(connection)?);
    restored_findings.extend(super::task_sync::baseline::rebuild(connection)?);
    restored_findings.extend(super::task_sync::folder_head::rebuild(connection)?);
    restored_findings.extend(super::task_sync::closure::documents::rebuild(connection)?);
    restored_findings.extend(super::task_sync::closure::source::rebuild(connection)?);
    restored_findings.extend(super::task_sync::closure::graph::rebuild(connection)?);
    connection.execute("DELETE FROM work_catalog_fts", [])?;
    connection.execute(
        "INSERT INTO work_catalog_fts (work_id, search_text)
         SELECT work_id, search_text_key FROM work_items ORDER BY work_id",
        [],
    )?;
    let mut checked = 0;
    let mut invalid = Vec::new();
    verify_work_catalog_projections(connection, &mut checked, &mut invalid)?;
    if !invalid.is_empty() {
        return Err(StoreError::InvalidWorkProjection(format!(
            "explicit projection repair did not rebuild work_catalog_fts: {}",
            invalid.join(", ")
        )));
    }
    if current_work_rebuildable_schema_issue(connection)?.is_some() {
        return Err(StoreError::InvalidWorkProjection(
            "explicit local-work projection repair did not restore the current schema".into(),
        ));
    }
    Ok(restored_findings)
}

/// Inserts one restored projection row, or names why it cannot hold: a
/// constraint the row breaks is a finding about that record; any other
/// failure, such as a busy or failing database, is an error.
fn insert_restored_row(
    connection: &Connection,
    sql: &str,
    params: &[&dyn rusqlite::ToSql],
    label: &str,
    findings: &mut Vec<String>,
) -> Result<bool, StoreError> {
    match connection.execute(sql, params) {
        Ok(_) => Ok(true),
        Err(error)
            if error.sqlite_error_code() == Some(rusqlite::ErrorCode::ConstraintViolation) =>
        {
            findings.push(format!("{label}:projection_constraint"));
            Ok(false)
        }
        Err(error) => Err(error.into()),
    }
}

/// Rebuilds the restored-record and restored-evidence projections from their
/// canonical objects. A record that cannot be projected (it does not decode,
/// its generation is out of range, its work item is missing, or its row breaks
/// a constraint) is left out and named as a typed finding, and every other
/// record is still rebuilt, so the findings are complete; the caller refuses
/// and rolls back. Only a failure that is no finding about a record, such as
/// a busy or failing database, is returned as an error.
fn rebuild_restored_projections_on(connection: &Connection) -> Result<Vec<String>, StoreError> {
    let mut findings = Vec::new();
    let item_exists = |work_id: &str| -> Result<bool, StoreError> {
        Ok(connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM work_items WHERE work_id = ?1)",
            [work_id],
            |row| row.get::<_, bool>(0),
        )?)
    };
    let mut statement = connection.prepare(
        "SELECT object_id, canonical_json FROM objects
         WHERE object_kind = ?1 AND NOT EXISTS(SELECT 1 FROM work_task_sync_evidence_imported foreign_record WHERE foreign_record.object_id=objects.object_id) ORDER BY object_id",
    )?;
    let restored_records = statement
        .query_map(["work_restored_record"], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    for (stored_hash, bytes) in restored_records {
        let label = format!("work_restored_record:{stored_hash}");
        let Some(hash) = ObjectId::from_stored(stored_hash) else {
            findings.push(format!("{label}:invalid_id"));
            continue;
        };
        let record: RestoredRecord =
            match CanonicalObject::stored(&hash, bytes).and_then(|object| object.decode()) {
                Ok(record) => record,
                Err(error) => {
                    findings.push(crate::storage::decode_failure_label(
                        format!("{label}:decode"),
                        &error,
                    ));
                    continue;
                }
            };
        let Ok(generation) = i64::try_from(record.generation_index) else {
            findings.push(format!("{label}:generation_out_of_range"));
            continue;
        };
        let work_id = record.work_id.0.to_string();
        if !item_exists(&work_id)? {
            findings.push(format!("{label}:missing_item"));
            continue;
        }
        insert_restored_row(
            connection,
            "INSERT INTO work_restored_records (work_id, generation_index, record_id)
             VALUES (?1, ?2, ?3)",
            &[&work_id, &generation, &hash.as_str()],
            &label,
            &mut findings,
        )?;
    }
    let restored_evidence = statement
        .query_map(["work_restored_evidence"], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    for (stored_hash, bytes) in restored_evidence {
        let label = format!("work_restored_evidence:{stored_hash}");
        let Some(hash) = ObjectId::from_stored(stored_hash) else {
            findings.push(format!("{label}:invalid_id"));
            continue;
        };
        let evidence: RestoredWorkEvidence =
            match CanonicalObject::stored(&hash, bytes).and_then(|object| object.decode()) {
                Ok(evidence) => evidence,
                Err(error) => {
                    findings.push(crate::storage::decode_failure_label(
                        format!("{label}:decode"),
                        &error,
                    ));
                    continue;
                }
            };
        let work_id = evidence.work_id.0.to_string();
        if !item_exists(&work_id)? {
            findings.push(format!("{label}:missing_item"));
            continue;
        }
        insert_restored_row(
            connection,
            "INSERT INTO work_restored_evidence (
                 evidence_id, work_id, record_id, sequence, gate_name, created_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            &[
                &hash.as_str(),
                &work_id,
                &evidence.restored_record.as_str(),
                &evidence.sequence,
                &evidence.gate.as_ref().map(|gate| gate.name.as_str()),
                &evidence.created_at.timestamp_millis(),
            ],
            &label,
            &mut findings,
        )?;
    }
    Ok(findings)
}

fn current_work_schema_is_complete(connection: &Connection) -> Result<bool, StoreError> {
    let metadata_exists = connection.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM sqlite_master
             WHERE type = 'table' AND name = 'work_schema_metadata'
         )",
        [],
        |row| row.get::<_, bool>(0),
    )?;
    if !metadata_exists {
        return Ok(false);
    }
    let version = connection
        .query_row(
            "SELECT schema_version FROM work_schema_metadata WHERE singleton = 1",
            [],
            |row| row.get::<_, i64>(0),
        )
        .optional()?;
    if version != Some(CURRENT_WORK_SCHEMA_VERSION) {
        return Ok(false);
    }
    Ok(current_work_durable_schema_issue(connection)?.is_none()
        && current_work_rebuildable_schema_issue(connection)?.is_none())
}
