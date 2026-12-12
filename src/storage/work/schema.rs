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
    ("index", "work_task_sync_feed_withheld_object"),
    ("index", "work_task_sync_feed_segment_position"),
    ("table", "work_task_sync_evidence_feed_members"),
    ("table", "work_task_sync_evidence_witnesses"),
    ("index", "work_task_sync_evidence_members_original"),
    ("table", "work_task_sync_evidence_members"),
    ("index", "work_task_sync_evidence_imported_lifecycle"),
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
    ("index", "objects_work_event_completion_lifecycle"),
    ("index", "objects_work_restored_record_binding"),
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
    ("trigger", "work_restored_objects_cov_after_delete"),
    ("trigger", "work_restored_objects_cov_after_update"),
    ("trigger", "work_restored_objects_cov_after_insert"),
    ("trigger", "work_restored_records_cov_delete"),
    ("trigger", "work_restored_records_cov_update"),
    ("trigger", "work_restored_records_cov_insert"),
    ("table", "work_restored_binding_state"),
    ("table", "work_restored_coverage"),
    ("index", "work_restored_records_with_notes"),
    ("table", "work_restored_records"),
    ("table", "work_native_completion_counts"),
    ("table", "work_observations"),
    ("table", "work_restored_evidence"),
    ("index", "work_restored_evidence_work"),
    ("index", "work_restored_evidence_gate"),
    ("index", "work_session_state_retention"),
    ("trigger", "work_feed_entries_require_work_id"),
    ("table", "work_project_feed_tasks"),
    ("index", "work_feed_entries_planning"),
    ("index", "work_feed_entries_shared_disposal"),
    ("index", "work_project_feed_tasks_task"),
    ("index", "work_project_feed_tasks_planning"),
    ("table", "work_project_feed_coverage"),
    ("trigger", "work_open_participation_prune_closed"),
    ("index", "work_open_participation_actor"),
    ("index", "work_open_participation_session"),
    ("table", "work_open_participation"),
    ("table", "work_task_sync_folder_heads"),
    ("table", "work_task_sync_baseline"),
    ("index", "work_task_sync_baseline_retired"),
    ("table", "work_task_sync_baseline_heads"),
    ("table", "work_task_sync_shared_disposals"),
    ("index", "work_task_sync_shared_disposals_replacement"),
    ("table", "work_task_sync_last_noted"),
    ("table", "work_task_sync_withdrawn_notes"),
    ("table", "work_task_sync_note_first_admissions"),
    ("index", "work_task_sync_admitted_notes_by_note"),
    ("index", "work_task_sync_planning_members_record"),
    ("index", "work_task_sync_planning_members_withdrawals"),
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

/// Historical rebuildable shared-disposal projection objects retired from the
/// current schema. Recognized only so `doctor --repair-projections` drops them
/// cleanly during a projection repair; never recreated.
const RETIRED_REBUILDABLE_WORK_SCHEMA_OBJECTS: &[(&str, &str)] = &[
    ("trigger", "work_feed_entries_shared_disposal_cov_delete"),
    ("trigger", "work_feed_entries_shared_disposal_cov_insert"),
    (
        "trigger",
        "work_feed_entries_shared_disposal_cov_replace_insert",
    ),
    (
        "trigger",
        "work_feed_entries_shared_disposal_cov_replace_update",
    ),
    (
        "trigger",
        "work_feed_entries_shared_disposal_cov_update_new",
    ),
    (
        "trigger",
        "work_feed_entries_shared_disposal_cov_update_old",
    ),
    (
        "trigger",
        "work_task_sync_baseline_shared_disposal_cov_delete",
    ),
    (
        "trigger",
        "work_task_sync_baseline_shared_disposal_cov_insert",
    ),
    (
        "trigger",
        "work_task_sync_baseline_shared_disposal_cov_update",
    ),
    (
        "trigger",
        "work_task_sync_baseline_shared_disposal_pending_insert",
    ),
    (
        "trigger",
        "work_task_sync_baseline_shared_disposal_pending_update",
    ),
    (
        "trigger",
        "work_task_sync_shared_disposal_pending_cov_delete",
    ),
    (
        "trigger",
        "work_task_sync_shared_disposal_pending_cov_update_new",
    ),
    (
        "trigger",
        "work_task_sync_shared_disposal_pending_cov_update_old",
    ),
    (
        "trigger",
        "work_task_sync_shared_disposal_verified_cov_delete",
    ),
    (
        "trigger",
        "work_task_sync_shared_disposal_verified_cov_insert",
    ),
    (
        "trigger",
        "work_task_sync_shared_disposal_verified_cov_update_new",
    ),
    (
        "trigger",
        "work_task_sync_shared_disposal_verified_cov_update_old",
    ),
    ("trigger", "work_task_sync_shared_disposals_cov_delete"),
    ("trigger", "work_task_sync_shared_disposals_cov_insert"),
    ("trigger", "work_task_sync_shared_disposals_cov_update"),
    ("index", "work_feed_entries_shared_disposal_project"),
    ("index", "work_task_sync_shared_disposals_invalid"),
    ("table", "work_task_sync_shared_disposal_coverage"),
    ("table", "work_task_sync_shared_disposal_pending"),
    ("table", "work_task_sync_shared_disposal_verified"),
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
        || RETIRED_REBUILDABLE_WORK_SCHEMA_OBJECTS.contains(&(object_type, name))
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
    preflight_schema_with_definitions(connection, allow_initialization, None)
}

pub(in crate::storage) fn preflight_schema_with_definitions(
    connection: &Connection,
    allow_initialization: bool,
    actual_definitions: Option<&[super::super::SchemaDefinition]>,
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
    let durable_issue = match actual_definitions {
        Some(actual) => super::super::current_schema_definition_issue_for_definitions(
            actual,
            SchemaOwner::Work,
            SchemaDurability::Durable,
        )?,
        None => current_work_durable_schema_issue(connection)?,
    };
    if durable_issue.is_some() {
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
) -> Result<i64, StoreError> {
    // Validate durable schema, version marker, and rebuildable projections in
    // one read snapshot so concurrent writers cannot split them across checks.
    let snapshot = connection.unchecked_transaction()?;
    let metadata_exists = snapshot.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM sqlite_master
             WHERE type = 'table' AND name = 'work_schema_metadata'
         )",
        [],
        |row| row.get::<_, bool>(0),
    )?;
    if metadata_exists {
        let actual = super::super::stored_schema_definitions(&snapshot)?;
        if super::super::current_schema_definition_issue_for_definitions(
            &actual,
            SchemaOwner::Work,
            SchemaDurability::Durable,
        )?
        .is_some()
        {
            return Err(super::super::different_build_store_error());
        }
        let version = snapshot.query_row(
            "SELECT schema_version FROM work_schema_metadata WHERE singleton = 1",
            [],
            |row| row.get::<_, i64>(0),
        )?;
        super::super::require_current_schema_marker(version, CURRENT_WORK_SCHEMA_VERSION)?;
        if super::super::current_schema_definition_issue_for_definitions(
            &actual,
            SchemaOwner::Work,
            SchemaDurability::Rebuildable,
        )?
        .is_none()
        {
            snapshot.commit()?;
            return Ok(version);
        }
        return Err(StoreError::InvalidWorkProjection(
            super::super::schema_diagnostics::WORK_PROJECTION_REFUSAL.into(),
        ));
    }
    preflight_schema(&snapshot, allow_initialization)?;
    snapshot.commit()?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    preflight_schema(&transaction, allow_initialization)?;
    create_schema_on(&transaction)?;
    let version = schema_version(&transaction)?;
    transaction.commit()?;
    Ok(version)
}

/// Creates the work schema and its marker inside the caller's write
/// transaction, so a new store's core and work schemas commit together.
pub(in crate::storage) fn create_schema_on(connection: &Connection) -> Result<(), StoreError> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS work_schema_metadata (
             singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
             schema_version INTEGER NOT NULL CHECK(schema_version > 0),
             task_sync_durable_format INTEGER NOT NULL DEFAULT 1 CHECK(task_sync_durable_format = 1)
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
         CREATE TABLE IF NOT EXISTS work_task_sync_planning_members (
             project_id TEXT NOT NULL,
             work_id TEXT NOT NULL,
             position INTEGER NOT NULL CHECK(position > 0),
             record_id TEXT NOT NULL REFERENCES objects(object_id),
             document_json BLOB,
             include_notes INTEGER NOT NULL CHECK(include_notes IN (0, 1)),
             PRIMARY KEY(project_id, work_id, position)
         ) STRICT, WITHOUT ROWID;
         CREATE TABLE IF NOT EXISTS work_task_sync_admitted_notes (
             project_id TEXT NOT NULL,
             work_id TEXT NOT NULL,
             note_id TEXT NOT NULL,
             record_id TEXT NOT NULL REFERENCES objects(object_id),
             note_index INTEGER NOT NULL CHECK(note_index >= 0),
             note_json BLOB NOT NULL,
             PRIMARY KEY(project_id, work_id, note_id)
         ) STRICT, WITHOUT ROWID;
         CREATE TABLE IF NOT EXISTS work_completion_episode_bounds (
             work_id TEXT PRIMARY KEY REFERENCES work_items(work_id) ON DELETE CASCADE,
             has_restored INTEGER NOT NULL DEFAULT 0 CHECK(has_restored IN (0, 1)),
             inherited_restored_count INTEGER NOT NULL DEFAULT 0 CHECK(inherited_restored_count >= 0),
             latest_restored_generation INTEGER,
             latest_restored_record_id TEXT REFERENCES objects(object_id),
             max_explicit_episode INTEGER,
             untagged_episode_slots INTEGER,
             restored_note_total INTEGER NOT NULL DEFAULT 0 CHECK(restored_note_total >= 0),
             native_completed INTEGER NOT NULL DEFAULT 0 CHECK(native_completed >= 0),
             native_lifecycle_count INTEGER NOT NULL DEFAULT 0 CHECK(native_lifecycle_count >= 0),
             latest_lifecycle_position INTEGER,
             latest_lifecycle_event_id TEXT REFERENCES objects(object_id),
             CHECK(has_restored = 1 OR native_completed > 0 OR native_lifecycle_count > 0 OR latest_lifecycle_event_id IS NOT NULL),
             CHECK(has_restored = 1 OR (
                 inherited_restored_count = 0
                 AND latest_restored_generation IS NULL
                 AND latest_restored_record_id IS NULL
                 AND max_explicit_episode IS NULL
                 AND untagged_episode_slots IS NULL
                 AND restored_note_total = 0
             )),
             CHECK(has_restored = 0 OR (
                 latest_restored_generation IS NOT NULL
                 AND latest_restored_generation >= 0
                 AND latest_restored_record_id IS NOT NULL
             )),
             CHECK((latest_lifecycle_position IS NULL) = (latest_lifecycle_event_id IS NULL)),
             CHECK(latest_lifecycle_position IS NULL OR latest_lifecycle_position > 0),
             CHECK((native_lifecycle_count = 0) = (latest_lifecycle_event_id IS NULL)),
             CHECK(native_completed = 0 OR latest_lifecycle_event_id IS NOT NULL)
         ) STRICT, WITHOUT ROWID;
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
             max_explicit_episode INTEGER,
             untagged_episode_slots INTEGER,
             note_count INTEGER NOT NULL DEFAULT 0 CHECK(note_count >= 0),
             disposal_lifecycle TEXT,
             disposal_superseded_by TEXT,
             disposal_reason TEXT,
             PRIMARY KEY(work_id, generation_index),
             CHECK(generation_index >= 0)
         ) STRICT, WITHOUT ROWID;
         CREATE INDEX IF NOT EXISTS work_restored_records_with_notes
             ON work_restored_records(work_id, generation_index, record_id)
             WHERE note_count > 0;
         CREATE TABLE IF NOT EXISTS work_restored_coverage (
             work_id TEXT PRIMARY KEY REFERENCES work_items(work_id) ON DELETE CASCADE,
             row_count INTEGER NOT NULL CHECK(row_count >= 0),
             valid_binding_count INTEGER NOT NULL CHECK(valid_binding_count >= 0)
         ) STRICT, WITHOUT ROWID;
         CREATE TABLE IF NOT EXISTS work_restored_binding_state (
             work_id TEXT NOT NULL REFERENCES work_items(work_id) ON DELETE CASCADE,
             generation_index INTEGER NOT NULL CHECK(generation_index >= 0),
             record_id TEXT NOT NULL UNIQUE,
             is_valid INTEGER NOT NULL CHECK(is_valid IN (0, 1)),
             PRIMARY KEY(work_id, generation_index)
         ) STRICT, WITHOUT ROWID;
         CREATE TABLE IF NOT EXISTS work_native_completion_counts (
             work_id TEXT PRIMARY KEY REFERENCES work_items(work_id) ON DELETE CASCADE,
             native_completed INTEGER NOT NULL DEFAULT 0 CHECK(native_completed >= 0),
             native_lifecycle_count INTEGER NOT NULL DEFAULT 0 CHECK(native_lifecycle_count >= 0),
             latest_lifecycle_position INTEGER,
             latest_lifecycle_event_id TEXT REFERENCES objects(object_id),
             CHECK(native_completed > 0 OR native_lifecycle_count > 0 OR latest_lifecycle_event_id IS NOT NULL),
             CHECK((latest_lifecycle_position IS NULL) = (latest_lifecycle_event_id IS NULL)),
             CHECK(latest_lifecycle_position IS NULL OR latest_lifecycle_position > 0),
             CHECK((native_lifecycle_count = 0) = (latest_lifecycle_event_id IS NULL)),
             CHECK(native_completed = 0 OR latest_lifecycle_event_id IS NOT NULL)
         ) STRICT, WITHOUT ROWID;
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
         CREATE INDEX IF NOT EXISTS objects_work_event_completion_lifecycle
             ON objects(
                 json_extract(canonical_json, '$.work_id'),
                 json_extract(canonical_json, '$.revision') DESC,
                 object_id DESC
             )
             WHERE object_kind = 'work_event'
               AND json_extract(canonical_json, '$.transition.kind')
                   IN ('completed', 'completion_reported', 'reopened');
         CREATE INDEX IF NOT EXISTS objects_work_restored_record_binding
             ON objects(
                 object_kind,
                 object_id,
                 CASE WHEN json_valid(canonical_json) = 1
                           AND json_type(canonical_json, '$.project_id') = 'text'
                      THEN json_extract(canonical_json, '$.project_id') END,
                 CASE WHEN json_valid(canonical_json) = 1
                           AND json_type(canonical_json, '$.work_id') = 'text'
                      THEN json_extract(canonical_json, '$.work_id') END,
                 CASE WHEN json_valid(canonical_json) = 1
                           AND json_type(canonical_json, '$.generation_index') = 'integer'
                           AND typeof(json_extract(canonical_json, '$.generation_index')) = 'integer'
                      THEN json_extract(canonical_json, '$.generation_index') END,
                 CASE WHEN json_valid(canonical_json) = 1
                           AND json_type(canonical_json, '$.item.work_id') = 'text'
                      THEN json_extract(canonical_json, '$.item.work_id') END
             )
             WHERE object_kind = 'work_restored_record';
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
         CREATE INDEX IF NOT EXISTS work_feed_entries_shared_disposal
             ON work_feed_entries(feed_kind, feed_id, work_id, position DESC)
             WHERE feed_kind = 'project'
               AND object_kind = 'task_sync_shared_disposal_admission'
               AND work_id IS NOT NULL;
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
         CREATE INDEX IF NOT EXISTS work_task_sync_admitted_notes_by_note
             ON work_task_sync_admitted_notes(note_id, project_id, work_id);
         CREATE INDEX IF NOT EXISTS work_task_sync_planning_members_record
             ON work_task_sync_planning_members(project_id, work_id, record_id);
         CREATE INDEX IF NOT EXISTS work_task_sync_planning_members_withdrawals
             ON work_task_sync_planning_members(project_id, work_id, position)
             WHERE document_json IS NULL;
         CREATE INDEX IF NOT EXISTS work_session_state_retention
             ON work_session_state(project_id, updated_at_ms, session_id);",
    )?;
    connection.execute_batch(WORK_RESTORED_COVERAGE_TRIGGERS_SQL)?;
    super::observation::create_schema(connection)?;
    super::task_sync::evidence::create_schema(connection)?;
    super::task_sync::reconciliation::active::create_schema(connection)?;
    super::note_index::create_schema(connection)?;
    super::feed_tasks::create_schema(connection)?;
    super::open_participation::create_schema(connection)?;
    super::task_sync::baseline::create_schema(connection)?;
    super::task_sync::shared_disposal::create_schema(connection)?;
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
    for (_, object) in RETIRED_REBUILDABLE_WORK_SCHEMA_OBJECTS {
        super::super::drop_schema_object(connection, object)?;
    }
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
             max_explicit_episode INTEGER,
             untagged_episode_slots INTEGER,
             note_count INTEGER NOT NULL DEFAULT 0 CHECK(note_count >= 0),
             disposal_lifecycle TEXT,
             disposal_superseded_by TEXT,
             disposal_reason TEXT,
             PRIMARY KEY(work_id, generation_index),
             CHECK(generation_index >= 0)
         ) STRICT, WITHOUT ROWID;
         CREATE INDEX IF NOT EXISTS work_restored_records_with_notes
             ON work_restored_records(work_id, generation_index, record_id)
             WHERE note_count > 0;
         CREATE TABLE IF NOT EXISTS work_restored_coverage (
             work_id TEXT PRIMARY KEY REFERENCES work_items(work_id) ON DELETE CASCADE,
             row_count INTEGER NOT NULL CHECK(row_count >= 0),
             valid_binding_count INTEGER NOT NULL CHECK(valid_binding_count >= 0)
         ) STRICT, WITHOUT ROWID;
         CREATE TABLE IF NOT EXISTS work_restored_binding_state (
             work_id TEXT NOT NULL REFERENCES work_items(work_id) ON DELETE CASCADE,
             generation_index INTEGER NOT NULL CHECK(generation_index >= 0),
             record_id TEXT NOT NULL UNIQUE,
             is_valid INTEGER NOT NULL CHECK(is_valid IN (0, 1)),
             PRIMARY KEY(work_id, generation_index)
         ) STRICT, WITHOUT ROWID;
         CREATE TABLE IF NOT EXISTS work_native_completion_counts (
             work_id TEXT PRIMARY KEY REFERENCES work_items(work_id) ON DELETE CASCADE,
             native_completed INTEGER NOT NULL DEFAULT 0 CHECK(native_completed >= 0),
             native_lifecycle_count INTEGER NOT NULL DEFAULT 0 CHECK(native_lifecycle_count >= 0),
             latest_lifecycle_position INTEGER,
             latest_lifecycle_event_id TEXT REFERENCES objects(object_id),
             CHECK(native_completed > 0 OR native_lifecycle_count > 0 OR latest_lifecycle_event_id IS NOT NULL),
             CHECK((latest_lifecycle_position IS NULL) = (latest_lifecycle_event_id IS NULL)),
             CHECK(latest_lifecycle_position IS NULL OR latest_lifecycle_position > 0),
             CHECK((native_lifecycle_count = 0) = (latest_lifecycle_event_id IS NULL)),
             CHECK(native_completed = 0 OR latest_lifecycle_event_id IS NOT NULL)
         ) STRICT, WITHOUT ROWID;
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
         CREATE INDEX IF NOT EXISTS objects_work_event_completion_lifecycle
             ON objects(
                 json_extract(canonical_json, '$.work_id'),
                 json_extract(canonical_json, '$.revision') DESC,
                 object_id DESC
             )
             WHERE object_kind = 'work_event'
               AND json_extract(canonical_json, '$.transition.kind')
                   IN ('completed', 'completion_reported', 'reopened');
         CREATE INDEX IF NOT EXISTS objects_work_restored_record_binding
             ON objects(
                 object_kind,
                 object_id,
                 CASE WHEN json_valid(canonical_json) = 1
                           AND json_type(canonical_json, '$.project_id') = 'text'
                      THEN json_extract(canonical_json, '$.project_id') END,
                 CASE WHEN json_valid(canonical_json) = 1
                           AND json_type(canonical_json, '$.work_id') = 'text'
                      THEN json_extract(canonical_json, '$.work_id') END,
                 CASE WHEN json_valid(canonical_json) = 1
                           AND json_type(canonical_json, '$.generation_index') = 'integer'
                           AND typeof(json_extract(canonical_json, '$.generation_index')) = 'integer'
                      THEN json_extract(canonical_json, '$.generation_index') END,
                 CASE WHEN json_valid(canonical_json) = 1
                           AND json_type(canonical_json, '$.item.work_id') = 'text'
                      THEN json_extract(canonical_json, '$.item.work_id') END
             )
             WHERE object_kind = 'work_restored_record';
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
         CREATE INDEX IF NOT EXISTS work_feed_entries_shared_disposal
             ON work_feed_entries(feed_kind, feed_id, work_id, position DESC)
             WHERE feed_kind = 'project'
               AND object_kind = 'task_sync_shared_disposal_admission'
               AND work_id IS NOT NULL;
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
             ON work_items(project_id, work_id);
         CREATE INDEX IF NOT EXISTS work_task_sync_admitted_notes_by_note
             ON work_task_sync_admitted_notes(note_id, project_id, work_id);
         CREATE INDEX IF NOT EXISTS work_task_sync_planning_members_record
             ON work_task_sync_planning_members(project_id, work_id, record_id);
         CREATE INDEX IF NOT EXISTS work_task_sync_planning_members_withdrawals
             ON work_task_sync_planning_members(project_id, work_id, position)
             WHERE document_json IS NULL;",
    )?;
    connection.execute_batch(WORK_RESTORED_COVERAGE_TRIGGERS_SQL)?;
    super::observation::create_schema(connection)?;
    super::task_sync::evidence::create_schema(connection)?;
    super::task_sync::reconciliation::active::create_schema(connection)?;
    super::note_index::create_schema(connection)?;
    super::feed_tasks::create_schema(connection)?;
    super::open_participation::create_schema(connection)?;
    super::task_sync::baseline::create_schema(connection)?;
    super::task_sync::shared_disposal::create_schema(connection)?;
    super::task_sync::folder_head::create_schema(connection)?;
    super::task_sync::ledger::view::create_schema(connection)?;
    super::task_sync::producing_origin::view::create_schema(connection)?;
    super::task_sync::closure::documents::create_schema(connection)?;
    super::task_sync::closure::graph::create_schema(connection)?;
    super::task_sync::evidence::rebuild(connection)?;
    let mut restored_findings = rebuild_restored_projections_on(connection)?;
    restored_findings.extend(rebuild_native_completion_counts_on(connection)?);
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
    restored_findings.extend(super::task_sync::shared_disposal::rebuild(connection)?);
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
    // Scan compact `(work_id, generation_index, object_id)` metadata first without
    // buffering canonical JSON bodies or decoded `RestoredRecord`s, sort the compact
    // keys in `(work_id, generation_index, object_id)` order, and then fetch, decode,
    // and fold ONE `RestoredRecord` at a time.
    let mut restored_keys: Vec<(Option<String>, Option<i64>, String)> = Vec::new();
    {
        let mut statement = connection.prepare(
            "SELECT object_id,
                    CASE WHEN json_valid(canonical_json) = 1
                              AND json_type(canonical_json, '$.work_id') = 'text'
                              AND typeof(json_extract(canonical_json, '$.work_id')) = 'text'
                         THEN json_extract(canonical_json, '$.work_id')
                         ELSE NULL
                    END,
                    CASE WHEN json_valid(canonical_json) = 1
                              AND json_type(canonical_json, '$.generation_index') = 'integer'
                              AND typeof(json_extract(canonical_json, '$.generation_index')) = 'integer'
                         THEN json_extract(canonical_json, '$.generation_index')
                         ELSE NULL
                    END
             FROM objects
             WHERE object_kind = ?1
               AND NOT EXISTS(
                   SELECT 1 FROM work_task_sync_evidence_imported foreign_record
                   WHERE foreign_record.object_id = objects.object_id
               )",
        )?;
        let mut rows = statement.query(["work_restored_record"])?;
        while let Some(row) = rows.next()? {
            restored_keys.push((
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<i64>>(2)?,
                row.get::<_, String>(0)?,
            ));
        }
    }
    restored_keys.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));
    let mut prev_stats =
        std::collections::HashMap::<String, super::query::RestoredEpisodeStats>::new();
    let mut expected_generation = std::collections::HashMap::<String, i64>::new();
    let mut restored_summaries = std::collections::BTreeMap::<
        String,
        (i64, i64, String, super::query::RestoredEpisodeStats, i64),
    >::new();
    let reported_record_ids: std::collections::BTreeSet<String> = connection
        .prepare(
            "SELECT DISTINCT json_extract(object.canonical_json, '$.transition.record')
             FROM work_feed_entries AS entry
             JOIN objects AS object ON object.object_id = entry.object_id
             WHERE entry.feed_kind = 'project'
               AND entry.object_kind = 'work_event'
               AND object.object_kind = 'work_event'
               AND json_valid(object.canonical_json) = 1
               AND json_extract(object.canonical_json, '$.transition.kind') = 'completion_reported'
               AND NOT EXISTS(
                   SELECT 1 FROM work_task_sync_evidence_imported AS foreign_record
                   WHERE foreign_record.object_id = object.object_id
               )",
        )?
        .query_map([], |row| row.get::<_, Option<String>>(0))?
        .filter_map(Result::transpose)
        .collect::<Result<_, _>>()?;
    let local_planning_ids: std::collections::BTreeSet<String> = connection
        .prepare(
            "SELECT object.object_id
             FROM objects AS object
             WHERE object.object_kind = ?1
               AND NOT EXISTS(
                   SELECT 1 FROM work_task_sync_evidence_imported AS foreign_record
                   WHERE foreign_record.object_id = object.object_id
               )",
        )?
        .query_map([super::task_sync::folder::IMPORT_PLANNING_KIND], |row| {
            row.get::<_, String>(0)
        })?
        .collect::<Result<_, _>>()?;
    let mut saw_local_restored = std::collections::BTreeSet::<String>::new();
    let mut fetch_restored_stmt =
        connection.prepare_cached("SELECT canonical_json FROM objects WHERE object_id = ?1")?;
    for (meta_work_id, meta_gen, stored_hash) in restored_keys {
        let label = format!("work_restored_record:{stored_hash}");
        let Some(hash) = ObjectId::from_stored(stored_hash) else {
            findings.push(format!("{label}:invalid_id"));
            continue;
        };
        let bytes: Vec<u8> = fetch_restored_stmt.query_row([hash.as_str()], |row| row.get(0))?;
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
        if meta_work_id.as_deref() != Some(work_id.as_str()) || meta_gen != Some(generation) {
            findings.push(format!("{label}:metadata_mismatch"));
            continue;
        }
        if !item_exists(&work_id)? {
            findings.push(format!("{label}:missing_item"));
            continue;
        }
        let expected_gen = expected_generation.entry(work_id.clone()).or_default();
        let prev = if generation == *expected_gen {
            prev_stats
                .get(&work_id)
                .copied()
                .unwrap_or_else(super::query::RestoredEpisodeStats::initial)
        } else {
            super::query::RestoredEpisodeStats::saturated()
        };
        let stats = super::query::next_restored_episode_stats(prev, &record);
        prev_stats.insert(work_id.clone(), stats);
        if generation == *expected_gen {
            *expected_gen += 1;
        }
        let is_local_proof = match record.history.events.as_slice() {
            [marker] if marker.kind == "shared_completion_proof" => marker
                .reason
                .as_deref()
                .and_then(|reason| reason.split_once(' '))
                .is_some_and(|(_, planning)| local_planning_ids.contains(planning)),
            _ => false,
        };
        let is_local_record = reported_record_ids.contains(hash.as_str()) || is_local_proof;
        let (prev_inherited, prev_note_total) = restored_summaries
            .get(&work_id)
            .map_or((0_i64, 0_i64), |entry| (entry.0, entry.4));
        let next_inherited = if is_local_record {
            saw_local_restored.insert(work_id.clone());
            prev_inherited
        } else {
            if saw_local_restored.contains(&work_id) {
                findings.push(format!("{label}:inherited_after_local"));
            }
            prev_inherited.saturating_add(1)
        };
        let note_count = i64::try_from(record.history.notes.len()).unwrap_or(i64::MAX);
        restored_summaries.insert(
            work_id.clone(),
            (
                next_inherited,
                generation,
                hash.as_str().to_owned(),
                stats,
                prev_note_total.saturating_add(note_count),
            ),
        );
        let (disposal_lifecycle, disposal_superseded_by, disposal_reason) =
            super::task_sync::shared_disposal::restored_disposal_summary(&record);
        insert_restored_row(
            connection,
            "INSERT INTO work_restored_records
                 (work_id, generation_index, record_id, max_explicit_episode, untagged_episode_slots, note_count, disposal_lifecycle, disposal_superseded_by, disposal_reason)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            &[
                &work_id,
                &generation,
                &hash.as_str(),
                &stats.max_explicit_episode,
                &stats.untagged_episode_slots,
                &note_count,
                &disposal_lifecycle,
                &disposal_superseded_by,
                &disposal_reason,
            ],
            &label,
            &mut findings,
        )?;
    }
    if findings.is_empty() {
        let mut durable_stmt = connection.prepare(
            "SELECT work_id, has_restored, inherited_restored_count,
                    latest_restored_generation, latest_restored_record_id,
                    max_explicit_episode, untagged_episode_slots, restored_note_total
             FROM work_completion_episode_bounds
             ORDER BY work_id",
        )?;
        let mut seen_durable = std::collections::BTreeSet::new();
        for row in durable_stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)? != 0,
                row.get::<_, i64>(2)?,
                row.get::<_, Option<i64>>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<i64>>(5)?,
                row.get::<_, Option<i64>>(6)?,
                row.get::<_, i64>(7)?,
            ))
        })? {
            let (
                work_id,
                has_restored,
                inherited_count,
                latest_gen,
                latest_record_id,
                max_explicit,
                untagged_slots,
                restored_note_total,
            ) = row?;
            let expected = restored_summaries.get(&work_id).map_or(
                (false, 0_i64, None, None, None, None, 0_i64),
                |(exp_inherited, gen_idx, record_id, stats, note_total)| {
                    (
                        true,
                        *exp_inherited,
                        Some(*gen_idx),
                        Some(record_id.clone()),
                        stats.max_explicit_episode,
                        stats.untagged_episode_slots,
                        *note_total,
                    )
                },
            );
            if (
                has_restored,
                inherited_count,
                latest_gen,
                latest_record_id,
                max_explicit,
                untagged_slots,
                restored_note_total,
            ) != expected
            {
                findings.push(format!(
                    "work_completion_episode_bounds:{work_id}:restored_mismatch"
                ));
            }
            seen_durable.insert(work_id);
        }
        for work_id in restored_summaries.keys() {
            if !seen_durable.contains(work_id) {
                findings.push(format!(
                    "work_completion_episode_bounds:{work_id}:missing_durable_bounds"
                ));
            }
        }
    }
    let mut evidence_stmt = connection.prepare(
        "SELECT object_id, canonical_json FROM objects
         WHERE object_kind = ?1
           AND NOT EXISTS(
               SELECT 1 FROM work_task_sync_evidence_imported foreign_record
               WHERE foreign_record.object_id = objects.object_id
           )
         ORDER BY object_id",
    )?;
    let mut evidence_rows = evidence_stmt.query(["work_restored_evidence"])?;
    while let Some(row) = evidence_rows.next()? {
        let stored_hash: String = row.get(0)?;
        let bytes: Vec<u8> = row.get(1)?;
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

const WORK_RESTORED_COVERAGE_TRIGGERS_SQL: &str = "
CREATE TRIGGER IF NOT EXISTS work_restored_records_cov_insert
    AFTER INSERT ON work_restored_records
    BEGIN
        UPDATE work_restored_coverage
           SET row_count = MAX(0, row_count - 1),
               valid_binding_count = MAX(0, valid_binding_count - (
                   SELECT is_valid FROM work_restored_binding_state
                   WHERE work_id = NEW.work_id AND generation_index = NEW.generation_index
               ))
         WHERE work_id = NEW.work_id
           AND EXISTS (
               SELECT 1 FROM work_restored_binding_state
               WHERE work_id = NEW.work_id AND generation_index = NEW.generation_index
           );
        DELETE FROM work_restored_binding_state
         WHERE work_id = NEW.work_id AND generation_index = NEW.generation_index;
        UPDATE work_restored_coverage
           SET row_count = MAX(0, row_count - 1),
               valid_binding_count = MAX(0, valid_binding_count - (
                   SELECT is_valid FROM work_restored_binding_state
                   WHERE record_id = NEW.record_id
               ))
         WHERE work_id = (
             SELECT work_id FROM work_restored_binding_state
             WHERE record_id = NEW.record_id
         );
        DELETE FROM work_restored_coverage
         WHERE row_count = 0
           AND work_id = (
               SELECT work_id FROM work_restored_binding_state
               WHERE record_id = NEW.record_id
           );
        DELETE FROM work_restored_binding_state
         WHERE record_id = NEW.record_id;
        INSERT INTO work_restored_binding_state(work_id, generation_index, record_id, is_valid)
        VALUES (
            NEW.work_id,
            NEW.generation_index,
            NEW.record_id,
            EXISTS (
                SELECT 1
                FROM work_items AS wi
                JOIN objects AS o INDEXED BY objects_work_restored_record_binding
                  ON o.object_id = NEW.record_id
                 AND o.object_kind = 'work_restored_record'
                 AND CASE WHEN json_valid(o.canonical_json) = 1
                               AND json_type(o.canonical_json, '$.project_id') = 'text'
                          THEN json_extract(o.canonical_json, '$.project_id') END = wi.project_id
                 AND CASE WHEN json_valid(o.canonical_json) = 1
                               AND json_type(o.canonical_json, '$.work_id') = 'text'
                          THEN json_extract(o.canonical_json, '$.work_id') END = NEW.work_id
                 AND CASE WHEN json_valid(o.canonical_json) = 1
                               AND json_type(o.canonical_json, '$.generation_index') = 'integer'
                               AND typeof(json_extract(o.canonical_json, '$.generation_index')) = 'integer'
                          THEN json_extract(o.canonical_json, '$.generation_index') END = NEW.generation_index
                 AND CASE WHEN json_valid(o.canonical_json) = 1
                               AND json_type(o.canonical_json, '$.item.work_id') = 'text'
                          THEN json_extract(o.canonical_json, '$.item.work_id') END = NEW.work_id
                WHERE wi.work_id = NEW.work_id
            )
        );
        INSERT INTO work_restored_coverage(work_id, row_count, valid_binding_count)
        VALUES (
            NEW.work_id,
            1,
            (SELECT is_valid FROM work_restored_binding_state
             WHERE work_id = NEW.work_id AND generation_index = NEW.generation_index)
        )
        ON CONFLICT(work_id) DO UPDATE SET
            row_count = row_count + 1,
            valid_binding_count = valid_binding_count + excluded.valid_binding_count;
    END;
CREATE TRIGGER IF NOT EXISTS work_restored_records_cov_delete
    AFTER DELETE ON work_restored_records
    BEGIN
        UPDATE work_restored_coverage
           SET row_count = MAX(0, row_count - 1),
               valid_binding_count = MAX(0, valid_binding_count - (
                   SELECT is_valid FROM work_restored_binding_state
                   WHERE work_id = OLD.work_id AND generation_index = OLD.generation_index
               ))
         WHERE work_id = OLD.work_id
           AND EXISTS (
               SELECT 1 FROM work_restored_binding_state
               WHERE work_id = OLD.work_id AND generation_index = OLD.generation_index
           );
        DELETE FROM work_restored_binding_state
         WHERE work_id = OLD.work_id AND generation_index = OLD.generation_index;
        DELETE FROM work_restored_coverage
         WHERE work_id = OLD.work_id AND row_count = 0;
    END;
CREATE TRIGGER IF NOT EXISTS work_restored_records_cov_update
    AFTER UPDATE OF work_id, generation_index, record_id ON work_restored_records
    BEGIN
        UPDATE work_restored_coverage
           SET row_count = MAX(0, row_count - 1),
               valid_binding_count = MAX(0, valid_binding_count - (
                   SELECT is_valid FROM work_restored_binding_state
                   WHERE work_id = OLD.work_id AND generation_index = OLD.generation_index
               ))
         WHERE work_id = OLD.work_id
           AND EXISTS (
               SELECT 1 FROM work_restored_binding_state
               WHERE work_id = OLD.work_id AND generation_index = OLD.generation_index
           );
        DELETE FROM work_restored_binding_state
         WHERE work_id = OLD.work_id AND generation_index = OLD.generation_index;
        DELETE FROM work_restored_coverage
         WHERE work_id = OLD.work_id AND row_count = 0;
        UPDATE work_restored_coverage
           SET row_count = MAX(0, row_count - 1),
               valid_binding_count = MAX(0, valid_binding_count - (
                   SELECT is_valid FROM work_restored_binding_state
                   WHERE work_id = NEW.work_id AND generation_index = NEW.generation_index
               ))
         WHERE work_id = NEW.work_id
           AND EXISTS (
               SELECT 1 FROM work_restored_binding_state
               WHERE work_id = NEW.work_id AND generation_index = NEW.generation_index
           );
        DELETE FROM work_restored_binding_state
         WHERE work_id = NEW.work_id AND generation_index = NEW.generation_index;
        UPDATE work_restored_coverage
           SET row_count = MAX(0, row_count - 1),
               valid_binding_count = MAX(0, valid_binding_count - (
                   SELECT is_valid FROM work_restored_binding_state
                   WHERE record_id = NEW.record_id
               ))
         WHERE work_id = (
             SELECT work_id FROM work_restored_binding_state
             WHERE record_id = NEW.record_id
         );
        DELETE FROM work_restored_coverage
         WHERE row_count = 0
           AND work_id = (
               SELECT work_id FROM work_restored_binding_state
               WHERE record_id = NEW.record_id
           );
        DELETE FROM work_restored_binding_state
         WHERE record_id = NEW.record_id;
        INSERT INTO work_restored_binding_state(work_id, generation_index, record_id, is_valid)
        VALUES (
            NEW.work_id,
            NEW.generation_index,
            NEW.record_id,
            EXISTS (
                SELECT 1
                FROM work_items AS wi
                JOIN objects AS o INDEXED BY objects_work_restored_record_binding
                  ON o.object_id = NEW.record_id
                 AND o.object_kind = 'work_restored_record'
                 AND CASE WHEN json_valid(o.canonical_json) = 1
                               AND json_type(o.canonical_json, '$.project_id') = 'text'
                          THEN json_extract(o.canonical_json, '$.project_id') END = wi.project_id
                 AND CASE WHEN json_valid(o.canonical_json) = 1
                               AND json_type(o.canonical_json, '$.work_id') = 'text'
                          THEN json_extract(o.canonical_json, '$.work_id') END = NEW.work_id
                 AND CASE WHEN json_valid(o.canonical_json) = 1
                               AND json_type(o.canonical_json, '$.generation_index') = 'integer'
                               AND typeof(json_extract(o.canonical_json, '$.generation_index')) = 'integer'
                          THEN json_extract(o.canonical_json, '$.generation_index') END = NEW.generation_index
                 AND CASE WHEN json_valid(o.canonical_json) = 1
                               AND json_type(o.canonical_json, '$.item.work_id') = 'text'
                          THEN json_extract(o.canonical_json, '$.item.work_id') END = NEW.work_id
                WHERE wi.work_id = NEW.work_id
            )
        );
        INSERT INTO work_restored_coverage(work_id, row_count, valid_binding_count)
        VALUES (
            NEW.work_id,
            1,
            (SELECT is_valid FROM work_restored_binding_state
             WHERE work_id = NEW.work_id AND generation_index = NEW.generation_index)
        )
        ON CONFLICT(work_id) DO UPDATE SET
            row_count = row_count + 1,
            valid_binding_count = valid_binding_count + excluded.valid_binding_count;
    END;
CREATE TRIGGER IF NOT EXISTS work_restored_objects_cov_after_insert
    AFTER INSERT ON objects
    WHEN EXISTS (SELECT 1 FROM work_restored_binding_state WHERE record_id = NEW.object_id)
    BEGIN
        UPDATE work_restored_coverage
           SET valid_binding_count = valid_binding_count + 1
         WHERE work_id = (
             SELECT s.work_id
             FROM work_restored_binding_state AS s
             JOIN work_items AS wi ON wi.work_id = s.work_id
             WHERE s.record_id = NEW.object_id
               AND s.is_valid = 0
               AND NEW.object_kind = 'work_restored_record'
               AND CASE WHEN json_valid(NEW.canonical_json) = 1
                             AND json_type(NEW.canonical_json, '$.project_id') = 'text'
                        THEN json_extract(NEW.canonical_json, '$.project_id') END = wi.project_id
               AND CASE WHEN json_valid(NEW.canonical_json) = 1
                             AND json_type(NEW.canonical_json, '$.work_id') = 'text'
                        THEN json_extract(NEW.canonical_json, '$.work_id') END = s.work_id
               AND CASE WHEN json_valid(NEW.canonical_json) = 1
                             AND json_type(NEW.canonical_json, '$.generation_index') = 'integer'
                             AND typeof(json_extract(NEW.canonical_json, '$.generation_index')) = 'integer'
                        THEN json_extract(NEW.canonical_json, '$.generation_index') END = s.generation_index
               AND CASE WHEN json_valid(NEW.canonical_json) = 1
                             AND json_type(NEW.canonical_json, '$.item.work_id') = 'text'
                        THEN json_extract(NEW.canonical_json, '$.item.work_id') END = s.work_id
         );
        UPDATE work_restored_binding_state
           SET is_valid = 1
         WHERE record_id = NEW.object_id
           AND is_valid = 0
           AND EXISTS (
               SELECT 1
               FROM work_items AS wi
               WHERE wi.work_id = work_restored_binding_state.work_id
                 AND NEW.object_kind = 'work_restored_record'
                 AND CASE WHEN json_valid(NEW.canonical_json) = 1
                               AND json_type(NEW.canonical_json, '$.project_id') = 'text'
                          THEN json_extract(NEW.canonical_json, '$.project_id') END = wi.project_id
                 AND CASE WHEN json_valid(NEW.canonical_json) = 1
                               AND json_type(NEW.canonical_json, '$.work_id') = 'text'
                          THEN json_extract(NEW.canonical_json, '$.work_id') END = work_restored_binding_state.work_id
                 AND CASE WHEN json_valid(NEW.canonical_json) = 1
                               AND json_type(NEW.canonical_json, '$.generation_index') = 'integer'
                               AND typeof(json_extract(NEW.canonical_json, '$.generation_index')) = 'integer'
                          THEN json_extract(NEW.canonical_json, '$.generation_index') END = work_restored_binding_state.generation_index
                 AND CASE WHEN json_valid(NEW.canonical_json) = 1
                               AND json_type(NEW.canonical_json, '$.item.work_id') = 'text'
                          THEN json_extract(NEW.canonical_json, '$.item.work_id') END = work_restored_binding_state.work_id
           );
        UPDATE work_restored_coverage
           SET valid_binding_count = MAX(0, valid_binding_count - 1)
         WHERE work_id = (
             SELECT s.work_id
             FROM work_restored_binding_state AS s
             WHERE s.record_id = NEW.object_id
               AND s.is_valid = 1
               AND NOT EXISTS (
                   SELECT 1
                   FROM work_items AS wi
                   WHERE wi.work_id = s.work_id
                     AND NEW.object_kind = 'work_restored_record'
                     AND CASE WHEN json_valid(NEW.canonical_json) = 1
                                   AND json_type(NEW.canonical_json, '$.project_id') = 'text'
                              THEN json_extract(NEW.canonical_json, '$.project_id') END = wi.project_id
                     AND CASE WHEN json_valid(NEW.canonical_json) = 1
                                   AND json_type(NEW.canonical_json, '$.work_id') = 'text'
                              THEN json_extract(NEW.canonical_json, '$.work_id') END = s.work_id
                     AND CASE WHEN json_valid(NEW.canonical_json) = 1
                                   AND json_type(NEW.canonical_json, '$.generation_index') = 'integer'
                                   AND typeof(json_extract(NEW.canonical_json, '$.generation_index')) = 'integer'
                              THEN json_extract(NEW.canonical_json, '$.generation_index') END = s.generation_index
                     AND CASE WHEN json_valid(NEW.canonical_json) = 1
                                   AND json_type(NEW.canonical_json, '$.item.work_id') = 'text'
                              THEN json_extract(NEW.canonical_json, '$.item.work_id') END = s.work_id
               )
         );
        UPDATE work_restored_binding_state
           SET is_valid = 0
         WHERE record_id = NEW.object_id
           AND is_valid = 1
           AND NOT EXISTS (
               SELECT 1
               FROM work_items AS wi
               WHERE wi.work_id = work_restored_binding_state.work_id
                 AND NEW.object_kind = 'work_restored_record'
                 AND CASE WHEN json_valid(NEW.canonical_json) = 1
                               AND json_type(NEW.canonical_json, '$.project_id') = 'text'
                          THEN json_extract(NEW.canonical_json, '$.project_id') END = wi.project_id
                 AND CASE WHEN json_valid(NEW.canonical_json) = 1
                               AND json_type(NEW.canonical_json, '$.work_id') = 'text'
                          THEN json_extract(NEW.canonical_json, '$.work_id') END = work_restored_binding_state.work_id
                 AND CASE WHEN json_valid(NEW.canonical_json) = 1
                               AND json_type(NEW.canonical_json, '$.generation_index') = 'integer'
                               AND typeof(json_extract(NEW.canonical_json, '$.generation_index')) = 'integer'
                          THEN json_extract(NEW.canonical_json, '$.generation_index') END = work_restored_binding_state.generation_index
                 AND CASE WHEN json_valid(NEW.canonical_json) = 1
                               AND json_type(NEW.canonical_json, '$.item.work_id') = 'text'
                          THEN json_extract(NEW.canonical_json, '$.item.work_id') END = work_restored_binding_state.work_id
           );
    END;
CREATE TRIGGER IF NOT EXISTS work_restored_objects_cov_after_update
    AFTER UPDATE OF object_id, object_kind, canonical_json ON objects
    WHEN EXISTS (SELECT 1 FROM work_restored_binding_state WHERE record_id IN (OLD.object_id, NEW.object_id))
    BEGIN
        UPDATE work_restored_coverage
           SET valid_binding_count = MAX(0, valid_binding_count - 1)
         WHERE OLD.object_id != NEW.object_id
           AND work_id = (
               SELECT s.work_id
               FROM work_restored_binding_state AS s
               WHERE s.record_id = OLD.object_id AND s.is_valid = 1
           );
        UPDATE work_restored_binding_state
           SET is_valid = 0
         WHERE OLD.object_id != NEW.object_id
           AND record_id = OLD.object_id
           AND is_valid = 1;
        UPDATE work_restored_coverage
           SET valid_binding_count = valid_binding_count + 1
         WHERE work_id = (
             SELECT s.work_id
             FROM work_restored_binding_state AS s
             JOIN work_items AS wi ON wi.work_id = s.work_id
             WHERE s.record_id = NEW.object_id
               AND s.is_valid = 0
               AND NEW.object_kind = 'work_restored_record'
               AND CASE WHEN json_valid(NEW.canonical_json) = 1
                             AND json_type(NEW.canonical_json, '$.project_id') = 'text'
                        THEN json_extract(NEW.canonical_json, '$.project_id') END = wi.project_id
               AND CASE WHEN json_valid(NEW.canonical_json) = 1
                             AND json_type(NEW.canonical_json, '$.work_id') = 'text'
                        THEN json_extract(NEW.canonical_json, '$.work_id') END = s.work_id
               AND CASE WHEN json_valid(NEW.canonical_json) = 1
                             AND json_type(NEW.canonical_json, '$.generation_index') = 'integer'
                             AND typeof(json_extract(NEW.canonical_json, '$.generation_index')) = 'integer'
                        THEN json_extract(NEW.canonical_json, '$.generation_index') END = s.generation_index
               AND CASE WHEN json_valid(NEW.canonical_json) = 1
                             AND json_type(NEW.canonical_json, '$.item.work_id') = 'text'
                        THEN json_extract(NEW.canonical_json, '$.item.work_id') END = s.work_id
         );
        UPDATE work_restored_binding_state
           SET is_valid = 1
         WHERE record_id = NEW.object_id
           AND is_valid = 0
           AND EXISTS (
               SELECT 1
               FROM work_items AS wi
               WHERE wi.work_id = work_restored_binding_state.work_id
                 AND NEW.object_kind = 'work_restored_record'
                 AND CASE WHEN json_valid(NEW.canonical_json) = 1
                               AND json_type(NEW.canonical_json, '$.project_id') = 'text'
                          THEN json_extract(NEW.canonical_json, '$.project_id') END = wi.project_id
                 AND CASE WHEN json_valid(NEW.canonical_json) = 1
                               AND json_type(NEW.canonical_json, '$.work_id') = 'text'
                          THEN json_extract(NEW.canonical_json, '$.work_id') END = work_restored_binding_state.work_id
                 AND CASE WHEN json_valid(NEW.canonical_json) = 1
                               AND json_type(NEW.canonical_json, '$.generation_index') = 'integer'
                               AND typeof(json_extract(NEW.canonical_json, '$.generation_index')) = 'integer'
                          THEN json_extract(NEW.canonical_json, '$.generation_index') END = work_restored_binding_state.generation_index
                 AND CASE WHEN json_valid(NEW.canonical_json) = 1
                               AND json_type(NEW.canonical_json, '$.item.work_id') = 'text'
                          THEN json_extract(NEW.canonical_json, '$.item.work_id') END = work_restored_binding_state.work_id
           );
        UPDATE work_restored_coverage
           SET valid_binding_count = MAX(0, valid_binding_count - 1)
         WHERE work_id = (
             SELECT s.work_id
             FROM work_restored_binding_state AS s
             WHERE s.record_id = NEW.object_id
               AND s.is_valid = 1
               AND NOT EXISTS (
                   SELECT 1
                   FROM work_items AS wi
                   WHERE wi.work_id = s.work_id
                     AND NEW.object_kind = 'work_restored_record'
                     AND CASE WHEN json_valid(NEW.canonical_json) = 1
                                   AND json_type(NEW.canonical_json, '$.project_id') = 'text'
                              THEN json_extract(NEW.canonical_json, '$.project_id') END = wi.project_id
                     AND CASE WHEN json_valid(NEW.canonical_json) = 1
                                   AND json_type(NEW.canonical_json, '$.work_id') = 'text'
                              THEN json_extract(NEW.canonical_json, '$.work_id') END = s.work_id
                     AND CASE WHEN json_valid(NEW.canonical_json) = 1
                                   AND json_type(NEW.canonical_json, '$.generation_index') = 'integer'
                                   AND typeof(json_extract(NEW.canonical_json, '$.generation_index')) = 'integer'
                              THEN json_extract(NEW.canonical_json, '$.generation_index') END = s.generation_index
                     AND CASE WHEN json_valid(NEW.canonical_json) = 1
                                   AND json_type(NEW.canonical_json, '$.item.work_id') = 'text'
                              THEN json_extract(NEW.canonical_json, '$.item.work_id') END = s.work_id
               )
         );
        UPDATE work_restored_binding_state
           SET is_valid = 0
         WHERE record_id = NEW.object_id
           AND is_valid = 1
           AND NOT EXISTS (
               SELECT 1
               FROM work_items AS wi
               WHERE wi.work_id = work_restored_binding_state.work_id
                 AND NEW.object_kind = 'work_restored_record'
                 AND CASE WHEN json_valid(NEW.canonical_json) = 1
                               AND json_type(NEW.canonical_json, '$.project_id') = 'text'
                          THEN json_extract(NEW.canonical_json, '$.project_id') END = wi.project_id
                 AND CASE WHEN json_valid(NEW.canonical_json) = 1
                               AND json_type(NEW.canonical_json, '$.work_id') = 'text'
                          THEN json_extract(NEW.canonical_json, '$.work_id') END = work_restored_binding_state.work_id
                 AND CASE WHEN json_valid(NEW.canonical_json) = 1
                               AND json_type(NEW.canonical_json, '$.generation_index') = 'integer'
                               AND typeof(json_extract(NEW.canonical_json, '$.generation_index')) = 'integer'
                          THEN json_extract(NEW.canonical_json, '$.generation_index') END = work_restored_binding_state.generation_index
                 AND CASE WHEN json_valid(NEW.canonical_json) = 1
                               AND json_type(NEW.canonical_json, '$.item.work_id') = 'text'
                          THEN json_extract(NEW.canonical_json, '$.item.work_id') END = work_restored_binding_state.work_id
           );
    END;
CREATE TRIGGER IF NOT EXISTS work_restored_objects_cov_after_delete
    AFTER DELETE ON objects
    WHEN EXISTS (SELECT 1 FROM work_restored_binding_state WHERE record_id = OLD.object_id)
    BEGIN
        UPDATE work_restored_coverage
           SET valid_binding_count = MAX(0, valid_binding_count - 1)
         WHERE work_id = (
             SELECT s.work_id
             FROM work_restored_binding_state AS s
             WHERE s.record_id = OLD.object_id AND s.is_valid = 1
         );
        UPDATE work_restored_binding_state
           SET is_valid = 0
         WHERE record_id = OLD.object_id AND is_valid = 1;
    END;";

pub(in crate::storage) const REBUILD_NATIVE_COMPLETION_COUNTS_SQL: &str = "SELECT entry.feed_id,
            entry.work_id,
            entry.position,
            object.object_id,
            object.canonical_json,
            EXISTS(
                SELECT 1 FROM work_task_sync_evidence_imported AS foreign_record
                WHERE foreign_record.object_id = object.object_id
            ) AS is_imported,
            EXISTS(
                SELECT 1 FROM work_items AS item
                WHERE item.work_id = entry.work_id
            ) AS item_exists
     FROM work_feed_entries AS entry
          INDEXED BY work_feed_entries_work_event_item
     CROSS JOIN objects AS object
       ON object.object_id = entry.object_id
     WHERE entry.feed_kind = 'project'
       AND entry.object_kind = 'work_event'
       AND entry.work_id IS NOT NULL
       AND object.object_kind = 'work_event'
       AND (
           json_valid(object.canonical_json) = 0
           OR json_extract(object.canonical_json, '$.transition.kind')
               IN ('completed', 'completion_reported', 'reopened')
       )
     ORDER BY entry.work_id ASC, entry.position DESC";

fn rebuild_native_completion_counts_on(connection: &Connection) -> Result<Vec<String>, StoreError> {
    connection.execute("DELETE FROM work_native_completion_counts", [])?;
    let mut findings = Vec::new();
    let mut flagged_objects = std::collections::BTreeSet::new();
    let mut rows = std::collections::BTreeMap::<String, (i64, i64, Option<(i64, String)>)>::new();

    // Diagnose malformed NULL work_id feed entries separately so the main per-work
    // streaming scan can traverse `work_feed_entries_work_event_item` with 0 SQLite sorts.
    let mut null_work_stmt = connection.prepare(
        "SELECT entry.object_id,
                object.canonical_json,
                EXISTS(
                    SELECT 1 FROM work_task_sync_evidence_imported AS foreign_record
                    WHERE foreign_record.object_id = object.object_id
                ) AS is_imported
         FROM work_feed_entries AS entry
         JOIN objects AS object ON object.object_id = entry.object_id
         WHERE entry.feed_kind = 'project'
           AND entry.object_kind = 'work_event'
           AND entry.work_id IS NULL
           AND object.object_kind = 'work_event'
           AND (
               json_valid(object.canonical_json) = 0
               OR json_extract(object.canonical_json, '$.transition.kind')
                   IN ('completed', 'completion_reported', 'reopened')
           )
         ORDER BY entry.object_id",
    )?;
    for row in null_work_stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, Vec<u8>>(1)?,
            row.get::<_, bool>(2)?,
        ))
    })? {
        let (object_id, bytes, is_imported) = row?;
        if is_imported {
            findings.push(format!(
                "work_native_completion_counts:{object_id}:imported_custody_conflict"
            ));
            flagged_objects.insert(object_id);
            continue;
        }
        let decoded = crate::ObjectId::from_stored(object_id.clone())
            .ok_or_else(|| StoreError::InvalidStoredKey(object_id.clone()))
            .and_then(|id| {
                crate::CanonicalObject::stored(&id, bytes)
                    .and_then(|object| object.decode::<crate::WorkEvent>())
            });
        if decoded.is_err() {
            findings.push(format!(
                "work_native_completion_counts:{object_id}:invalid_event"
            ));
        } else {
            findings.push(format!(
                "work_native_completion_counts:{object_id}:binding_mismatch"
            ));
        }
        flagged_objects.insert(object_id);
    }

    let mut current_group: Option<String> = None;
    let mut current_work: Option<crate::WorkId> = None;
    let mut current_work_flagged = false;
    let mut current_boundaries: Vec<super::query::LifecycleBoundaryEntry> = Vec::new();
    let flush_work_boundaries = |work_id: Option<crate::WorkId>,
                                 work_flagged: &mut bool,
                                 boundaries: &mut Vec<super::query::LifecycleBoundaryEntry>,
                                 findings: &mut Vec<String>|
     -> Result<(), StoreError> {
        let skip = *work_flagged || boundaries.is_empty();
        *work_flagged = false;
        let Some(work_id) = work_id else {
            boundaries.clear();
            return Ok(());
        };
        if skip {
            boundaries.clear();
            return Ok(());
        }
        // Rows arrive in `position DESC` directly from `work_feed_entries_work_event_item`;
        // reverse this single work item's tiny boundary list to ascending position order.
        boundaries.reverse();
        let durable = super::query::durable_episode_bounds(connection, work_id)?;
        let res = super::query::validate_lifecycle_boundary_entries(
            connection,
            work_id,
            durable.as_ref(),
            boundaries,
        );
        boundaries.clear();
        match res {
            Ok(()) => Ok(()),
            Err(StoreError::InvalidWorkProjection(detail)) => {
                findings.push(format!(
                    "work_native_completion_counts:{}:lifecycle_boundary_invalid:{detail}",
                    work_id.0
                ));
                Ok(())
            }
            Err(err) => Err(err),
        }
    };
    let mut statement = connection.prepare(REBUILD_NATIVE_COMPLETION_COUNTS_SQL)?;
    for row in statement.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, Vec<u8>>(4)?,
            row.get::<_, bool>(5)?,
            row.get::<_, bool>(6)?,
        ))
    })? {
        let (feed_id, entry_work_id, position, object_id, bytes, is_imported, item_exists) = row?;
        if current_group.as_deref() != Some(entry_work_id.as_str()) {
            flush_work_boundaries(
                current_work.take(),
                &mut current_work_flagged,
                &mut current_boundaries,
                &mut findings,
            )?;
            current_group = Some(entry_work_id.clone());
        }
        if is_imported {
            findings.push(format!(
                "work_native_completion_counts:{object_id}:imported_custody_conflict"
            ));
            flagged_objects.insert(object_id);
            current_work_flagged = true;
            continue;
        }
        let decoded = crate::ObjectId::from_stored(object_id.clone())
            .ok_or_else(|| StoreError::InvalidStoredKey(object_id.clone()))
            .and_then(|id| {
                crate::CanonicalObject::stored(&id, bytes)
                    .and_then(|object| object.decode::<crate::WorkEvent>())
            });
        let Ok(event) = decoded else {
            findings.push(format!(
                "work_native_completion_counts:{object_id}:invalid_event"
            ));
            flagged_objects.insert(object_id);
            current_work_flagged = true;
            continue;
        };
        let canonical_work_id = event.work_id.0.to_string();
        if entry_work_id != canonical_work_id || event.project_id.0 != feed_id || !item_exists {
            findings.push(format!(
                "work_native_completion_counts:{object_id}:binding_mismatch"
            ));
            flagged_objects.insert(object_id);
            current_work_flagged = true;
            continue;
        }
        let Some(boundary_entry) = super::query::LifecycleBoundaryEntry::from_work_event(&event)
        else {
            continue;
        };
        let is_completed = matches!(
            boundary_entry,
            super::query::LifecycleBoundaryEntry::Completed { .. }
        );
        let work_id = event.work_id;
        if current_work.is_none() {
            current_work = Some(work_id);
        }
        current_boundaries.push(boundary_entry);
        let entry = rows.entry(canonical_work_id).or_insert((0, 0, None));
        if is_completed {
            entry.0 += 1;
        }
        entry.1 += 1;
        let candidate = (position, object_id);
        if entry.2.as_ref().is_none_or(|prev| {
            candidate.0 > prev.0 || (candidate.0 == prev.0 && candidate.1 > prev.1)
        }) {
            entry.2 = Some(candidate);
        }
    }
    flush_work_boundaries(
        current_work.take(),
        &mut current_work_flagged,
        &mut current_boundaries,
        &mut findings,
    )?;

    let mut orphaned_stmt = connection.prepare(
        "SELECT object.object_id
         FROM objects AS object
         WHERE object.object_kind = 'work_event'
           AND json_valid(object.canonical_json) = 1
           AND json_extract(object.canonical_json, '$.transition.kind')
               IN ('completed', 'completion_reported', 'reopened')
           AND NOT EXISTS(
               SELECT 1 FROM work_task_sync_evidence_imported AS foreign_record
               WHERE foreign_record.object_id = object.object_id
           )
           AND NOT EXISTS(
               SELECT 1 FROM work_feed_entries AS entry
               WHERE entry.feed_kind = 'project'
                 AND entry.feed_id = json_extract(object.canonical_json, '$.project_id')
                 AND entry.object_kind = 'work_event'
                 AND entry.object_id = object.object_id
                 AND entry.work_id = json_extract(object.canonical_json, '$.work_id')
           )
         ORDER BY object.object_id",
    )?;
    for row in orphaned_stmt.query_map([], |row| row.get::<_, String>(0))? {
        let object_id = row?;
        if flagged_objects.contains(&object_id) {
            continue;
        }
        findings.push(format!(
            "work_native_completion_counts:{object_id}:missing_project_feed_entry"
        ));
    }

    if findings.is_empty() {
        let mut durable_stmt = connection.prepare(
            "SELECT work_id, native_completed, native_lifecycle_count,
                    latest_lifecycle_position, latest_lifecycle_event_id
             FROM work_completion_episode_bounds
             ORDER BY work_id",
        )?;
        let mut seen_durable = std::collections::BTreeSet::new();
        for row in durable_stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, Option<i64>>(3)?,
                row.get::<_, Option<String>>(4)?,
            ))
        })? {
            let (work_id, durable_completed, durable_lifecycle, durable_pos, durable_event_id) =
                row?;
            let expected = rows.get(&work_id).map_or(
                (0_i64, 0_i64, None, None),
                |(completed_count, lifecycle_count, latest)| {
                    (
                        *completed_count,
                        *lifecycle_count,
                        latest.as_ref().map(|(pos, _)| *pos),
                        latest.as_ref().map(|(_, id)| id.clone()),
                    )
                },
            );
            if (
                durable_completed,
                durable_lifecycle,
                durable_pos,
                durable_event_id,
            ) != expected
            {
                findings.push(format!(
                    "work_completion_episode_bounds:{work_id}:lifecycle_mismatch"
                ));
            }
            seen_durable.insert(work_id);
        }
        for work_id in rows.keys() {
            if !seen_durable.contains(work_id) {
                findings.push(format!(
                    "work_completion_episode_bounds:{work_id}:missing_durable_bounds"
                ));
            }
        }
    }

    if findings.is_empty() {
        let mut completed_runs_stmt = connection.prepare(
            "SELECT DISTINCT work_id
             FROM work_runs
             WHERE state = 'completed' OR completion_seal_id IS NOT NULL
             ORDER BY work_id",
        )?;
        for row in completed_runs_stmt.query_map([], |row| row.get::<_, String>(0))? {
            let work_id_str = row?;
            if !rows.contains_key(&work_id_str) {
                findings.push(format!(
                    "work_native_completion_counts:{work_id_str}:missing_completed_lifecycle_boundary"
                ));
            }
        }
    }

    if findings.is_empty() {
        let mut insert = connection.prepare(
            "INSERT INTO work_native_completion_counts
                 (work_id, native_completed, native_lifecycle_count,
                  latest_lifecycle_position, latest_lifecycle_event_id)
             VALUES (?1, ?2, ?3, ?4, ?5)",
        )?;
        for (work_id, (native_completed, native_lifecycle_count, latest)) in rows {
            let (pos, event_id) = match latest {
                Some((pos, id)) => (Some(pos), Some(id)),
                None => (None, None),
            };
            insert.execute(rusqlite::params![
                work_id,
                native_completed,
                native_lifecycle_count,
                pos,
                event_id
            ])?;
        }
    }
    Ok(findings)
}
