//! Static normalized schema inventory for a freshly initialized current store.
//!
//! Avoiding an in-memory SQLite DDL build on process startup keeps CLI opens
//! free of per-process schema compilation while unit tests verify exact
//! equality against a freshly initialized in-memory store.
//!
//! When changing SQLite DDL, refresh this table from a freshly initialized
//! store's `sqlite_schema` query (`SELECT type, name, sql FROM sqlite_schema
//! WHERE substr(name, 1, 7) COLLATE NOCASE != 'sqlite_' AND sql IS NOT NULL
//! ORDER BY type, name`, whitespace collapsed to single spaces) and re-run
//! `static_schema_reference_matches_fresh_store_without_in_memory_open`.

pub(super) const CURRENT_SCHEMA_DEFINITIONS: &[(&str, &str, &str)] = &[
    (
        "index",
        "control_changes_task_cursor",
        "CREATE UNIQUE INDEX control_changes_task_cursor ON control_changes(task_id, task_cursor)",
    ),
    (
        "index",
        "memory_heads_scope",
        "CREATE INDEX memory_heads_scope ON memory_heads(project_id, task_id, work_id, agent_id, status)",
    ),
    (
        "index",
        "memory_heads_work_scope",
        "CREATE INDEX memory_heads_work_scope ON memory_heads(project_id, work_id, agent_id, status)",
    ),
    (
        "index",
        "objects_graph_snapshot_audit",
        "CREATE INDEX objects_graph_snapshot_audit ON objects( json_extract(canonical_json, '$.project_id'), json_extract(canonical_json, '$.attempt_id'), object_id ) WHERE object_kind = 'work_graph_snapshot_saved'",
    ),
    (
        "index",
        "objects_graph_snapshot_load_audit",
        "CREATE INDEX objects_graph_snapshot_load_audit ON objects( json_extract(canonical_json, '$.project_id'), json_extract(canonical_json, '$.attempt_id'), object_id ) WHERE object_kind = 'work_graph_snapshot_loaded'",
    ),
    (
        "index",
        "objects_memory_assertion_version",
        "CREATE INDEX objects_memory_assertion_version ON objects(json_extract(canonical_json, '$.version')) WHERE object_kind = 'memory_assertion_event'",
    ),
    (
        "index",
        "objects_project_memory_key",
        "CREATE INDEX objects_project_memory_key ON objects( json_extract(canonical_json, '$.scope.project'), json_extract(canonical_json, '$.project_key') ) WHERE object_kind = 'memory_version' AND json_extract(canonical_json, '$.scope.kind') = 'project' AND json_type(canonical_json, '$.project_key') = 'text'",
    ),
    (
        "index",
        "objects_project_memory_root",
        "CREATE UNIQUE INDEX objects_project_memory_root ON objects ( json_extract(canonical_json, '$.scope.project'), json_extract(canonical_json, '$.project_key') ) WHERE object_kind = 'memory_version' AND json_extract(canonical_json, '$.scope.kind') = 'project' AND json_type(canonical_json, '$.project_key') = 'text' AND json_array_length(canonical_json, '$.parents') = 0",
    ),
    (
        "index",
        "objects_task_sync_binding_root",
        "CREATE INDEX objects_task_sync_binding_root ON objects(CASE WHEN substr(CASE WHEN json_valid(canonical_json) THEN json_extract(canonical_json,'$.repository.git_directory') END,1,8)=char(92,92,63,92)||'UNC'||char(92) THEN char(92,92)||substr(CASE WHEN json_valid(canonical_json) THEN json_extract(canonical_json,'$.repository.git_directory') END,9) WHEN substr(CASE WHEN json_valid(canonical_json) THEN json_extract(canonical_json,'$.repository.git_directory') END,1,4)=char(92,92,63,92) THEN substr(CASE WHEN json_valid(canonical_json) THEN json_extract(canonical_json,'$.repository.git_directory') END,5) ELSE CASE WHEN json_valid(canonical_json) THEN json_extract(canonical_json,'$.repository.git_directory') END END,object_id) WHERE object_kind='task_sync_binding'",
    ),
    (
        "index",
        "objects_task_sync_binding_scope",
        "CREATE INDEX objects_task_sync_binding_scope ON objects(CASE WHEN json_valid(canonical_json) THEN json_extract(canonical_json,'$.project') END,CASE WHEN json_valid(canonical_json) THEN json_extract(canonical_json,'$.store.origin') END,object_id) WHERE object_kind='task_sync_binding'",
    ),
    (
        "index",
        "objects_task_sync_binding_successor",
        "CREATE INDEX objects_task_sync_binding_successor ON objects(CASE WHEN json_valid(canonical_json) THEN json_extract(canonical_json,'$.supersedes') END,object_id) WHERE object_kind='task_sync_binding'",
    ),
    (
        "index",
        "objects_task_sync_custody_checkpoint",
        "CREATE INDEX objects_task_sync_custody_checkpoint ON objects(object_id,json_object('schema',json_extract(canonical_json,'$.schema_version'),'binding',json_extract(canonical_json,'$.binding'),'reason',json_extract(canonical_json,'$.transition.checkpoint.reason'),'cut',json(json_extract(canonical_json,'$.transition.checkpoint.local_cut')))) WHERE object_kind='task_sync_exchange_event' AND json_valid(canonical_json) AND json_type(canonical_json,'$.transition.checkpoint')='object'",
    ),
    (
        "index",
        "objects_task_sync_exchange_checkpoint",
        "CREATE INDEX objects_task_sync_exchange_checkpoint ON objects(json_extract(canonical_json,'$.binding'),json_extract(canonical_json,'$.sequence')) WHERE object_kind='task_sync_exchange_event' AND json_valid(canonical_json) AND json_type(canonical_json,'$.transition.checkpoint')='object'",
    ),
    (
        "index",
        "objects_task_sync_exchange_delta_planning",
        "CREATE INDEX objects_task_sync_exchange_delta_planning ON objects(json_extract(canonical_json,'$.transition.receipt.planning')) WHERE object_kind='task_sync_exchange_event' AND json_valid(canonical_json) AND json_extract(canonical_json,'$.transition.transition') IN ('delta_import_applied','planning_successor_applied')",
    ),
    (
        "index",
        "objects_task_sync_exchange_incoming_completed",
        "CREATE INDEX objects_task_sync_exchange_incoming_completed ON objects(json_extract(canonical_json,'$.binding'),json_extract(canonical_json,'$.sequence')) WHERE object_kind='task_sync_exchange_event' AND json_valid(canonical_json) AND json_extract(canonical_json,'$.transition.transition') IN ('import_applied','reconciled_import_applied','delta_import_applied','planning_successor_applied')",
    ),
    (
        "index",
        "objects_task_sync_exchange_key",
        "CREATE INDEX objects_task_sync_exchange_key ON objects(json_extract(canonical_json,'$.binding'), COALESCE(json_extract(canonical_json,'$.transition.intent.key'), json_extract(canonical_json,'$.transition.checkpoint.key'), json_extract(canonical_json,'$.transition.recipe.request.intent.key'))) WHERE object_kind='task_sync_exchange_event' AND json_valid(canonical_json)",
    ),
    (
        "index",
        "objects_task_sync_exchange_operation",
        "CREATE INDEX objects_task_sync_exchange_operation ON objects(json_extract(canonical_json,'$.binding'), COALESCE(json_extract(canonical_json,'$.transition.intent.operation'), json_extract(canonical_json,'$.transition.checkpoint.operation'), json_extract(canonical_json,'$.transition.recipe.request.intent.operation'))) WHERE object_kind='task_sync_exchange_event' AND json_valid(canonical_json)",
    ),
    (
        "index",
        "objects_task_sync_exchange_outgoing_completed",
        "CREATE INDEX objects_task_sync_exchange_outgoing_completed ON objects(json_extract(canonical_json,'$.binding'),json_extract(canonical_json,'$.sequence')) WHERE object_kind='task_sync_exchange_event' AND json_valid(canonical_json) AND json_extract(canonical_json,'$.transition.transition')='push_observed' AND json_extract(canonical_json,'$.transition.observation.outcome')='confirmed'",
    ),
    (
        "index",
        "objects_task_sync_exchange_prepared",
        "CREATE INDEX objects_task_sync_exchange_prepared ON objects(json_extract(canonical_json,'$.binding'), json_extract(canonical_json,'$.transition.prepared'), json_extract(canonical_json,'$.sequence')) WHERE object_kind='task_sync_exchange_event' AND json_valid(canonical_json)",
    ),
    (
        "index",
        "objects_task_sync_exchange_push_started",
        "CREATE INDEX objects_task_sync_exchange_push_started ON objects(json_extract(canonical_json,'$.binding'),json_extract(canonical_json,'$.sequence'),object_id) WHERE object_kind='task_sync_exchange_event' AND CASE WHEN json_valid(canonical_json) THEN json_extract(canonical_json,'$.transition.transition') END='push_started'",
    ),
    (
        "index",
        "objects_task_sync_exchange_reconciliation",
        "CREATE INDEX objects_task_sync_exchange_reconciliation ON objects(json_extract(canonical_json,'$.binding'), json_extract(canonical_json,'$.transition.reconciliation.resolved.operation')) WHERE object_kind='task_sync_exchange_event' AND json_valid(canonical_json) AND json_extract(canonical_json,'$.transition.transition')='outgoing_reconciled' AND json_extract(canonical_json,'$.transition.reconciliation.step') IN ('resolved','delta_resolved')",
    ),
    (
        "index",
        "objects_task_sync_exchange_reconciliation_key",
        "CREATE INDEX objects_task_sync_exchange_reconciliation_key ON objects(json_extract(canonical_json,'$.binding'), json_extract(canonical_json,'$.transition.reconciliation.resolved.key')) WHERE object_kind='task_sync_exchange_event' AND json_valid(canonical_json) AND json_extract(canonical_json,'$.transition.transition')='outgoing_reconciled' AND json_extract(canonical_json,'$.transition.reconciliation.step') IN ('resolved','delta_resolved')",
    ),
    (
        "index",
        "objects_task_sync_exchange_retry_push_started",
        "CREATE INDEX objects_task_sync_exchange_retry_push_started ON objects(json_extract(canonical_json,'$.binding'),json_extract(canonical_json,'$.sequence'),object_id) WHERE object_kind='task_sync_exchange_event' AND CASE WHEN json_valid(canonical_json) THEN json_extract(canonical_json,'$.transition.transition')||':'||json_extract(canonical_json,'$.transition.reconciliation.step') END='outgoing_reconciled:push_started'",
    ),
    (
        "index",
        "objects_task_sync_exchange_sequence",
        "CREATE INDEX objects_task_sync_exchange_sequence ON objects(json_extract(canonical_json,'$.binding'), json_extract(canonical_json,'$.sequence')) WHERE object_kind='task_sync_exchange_event' AND json_valid(canonical_json)",
    ),
    (
        "index",
        "objects_task_sync_exchange_successor_hold",
        "CREATE INDEX objects_task_sync_exchange_successor_hold ON objects(json_extract(canonical_json,'$.binding'), json_extract(canonical_json,'$.transition.recipe.request.hold')) WHERE object_kind='task_sync_exchange_event' AND json_valid(canonical_json) AND json_extract(canonical_json,'$.transition.transition')='planning_successor_prepared'",
    ),
    (
        "index",
        "objects_task_sync_membership_checkpoint",
        "CREATE INDEX objects_task_sync_membership_checkpoint ON objects(object_id,json_object( 'schema',json_extract(canonical_json,'$.schema_version'), 'binding',json_extract(canonical_json,'$.binding'), 'transition',json_extract(canonical_json,'$.transition.transition'), 'cut',json(coalesce(json_extract(canonical_json,'$.transition.checkpoint.local_cut'), json_extract(canonical_json,'$.transition.intent.local_cut'), json_extract(canonical_json,'$.transition.recipe.request.intent.local_cut'), json_extract(canonical_json,'$.transition.receipt.after_cut'))), 'seed',json_extract(canonical_json,'$.transition.checkpoint.seed.kind'), 'direction',coalesce(json_extract(canonical_json,'$.transition.intent.direction'),json_extract(canonical_json,'$.transition.recipe.request.intent.direction')), 'checkpoint_source',json_extract(canonical_json,'$.transition.checkpoint.seed.snapshot'), 'checkpoint_export',json_extract(canonical_json,'$.transition.checkpoint.seed.membership'), 'prepared_output',coalesce(json_extract(canonical_json,'$.transition.intent.candidate.output'),json_extract(canonical_json,'$.transition.recipe.request.intent.candidate.output')), 'source_after',coalesce(json_extract(canonical_json,'$.transition.intent.basis.source_after'),json_extract(canonical_json,'$.transition.recipe.request.intent.basis.source_after')), 'prepared',json_extract(canonical_json,'$.transition.prepared'), 'record_bytes',length(canonical_json)),json_object( 'schema',json_extract(canonical_json,'$.schema_version'), 'binding',json_extract(canonical_json,'$.binding'), 'sequence',json_extract(canonical_json,'$.sequence'), 'predecessor',json_extract(canonical_json,'$.predecessor'), 'actor',json_extract(canonical_json,'$.actor'), 'transition',json_extract(canonical_json,'$.transition.transition'), 'delta_intent',json(CASE WHEN json_extract(canonical_json,'$.transition.transition')='delta_prepared' THEN json_extract(canonical_json,'$.transition.intent') END), 'record_bytes',length(canonical_json)),CASE WHEN json_extract(canonical_json,'$.transition.transition')='outgoing_reconciled' AND json_extract(canonical_json,'$.transition.reconciliation.step')='delta_resolved' THEN json_object( 'schema',json_extract(canonical_json,'$.schema_version'), 'binding',json_extract(canonical_json,'$.binding'), 'sequence',json_extract(canonical_json,'$.sequence'), 'predecessor',json_extract(canonical_json,'$.predecessor'), 'actor',json_extract(canonical_json,'$.actor'), 'prepared',json_extract(canonical_json,'$.transition.prepared'), 'failure',json_extract(canonical_json,'$.transition.reconciliation.failure'), 'resolved',json_extract(canonical_json,'$.transition.reconciliation.resolved'), 'commit',json_extract(canonical_json,'$.transition.reconciliation.commit'), 'record_bytes',length(canonical_json)) END) WHERE object_kind='task_sync_exchange_event' AND json_valid(canonical_json)",
    ),
    (
        "index",
        "objects_task_sync_origin_recovery_operation",
        "CREATE INDEX objects_task_sync_origin_recovery_operation ON objects(json_extract(canonical_json,'$.request.operation')) WHERE object_kind='task_sync_origin_recovery' AND json_valid(canonical_json)",
    ),
    (
        "index",
        "objects_task_sync_origin_recovery_predecessor",
        "CREATE INDEX objects_task_sync_origin_recovery_predecessor ON objects(json_extract(canonical_json,'$.request.predecessor')) WHERE object_kind='task_sync_origin_recovery' AND json_valid(canonical_json)",
    ),
    (
        "index",
        "objects_task_sync_producing_origin_operation",
        "CREATE INDEX objects_task_sync_producing_origin_operation ON objects(CASE WHEN json_valid(canonical_json) THEN json_extract(canonical_json,'$.enrollment_operation_id') END) WHERE object_kind='task_sync_producing_origin'",
    ),
    (
        "index",
        "objects_task_sync_producing_origin_project",
        "CREATE INDEX objects_task_sync_producing_origin_project ON objects( CASE WHEN json_valid(canonical_json) THEN json_extract(canonical_json,'$.project_id') END, CASE WHEN json_valid(canonical_json) THEN json_extract(canonical_json,'$.predecessor_origin_id') END) WHERE object_kind='task_sync_producing_origin'",
    ),
    (
        "index",
        "objects_task_sync_reconciliation_scope",
        "CREATE INDEX objects_task_sync_reconciliation_scope ON objects(object_kind, CASE WHEN object_kind='task_sync_reconciliation_hold' THEN json_extract(canonical_json, '$.project_id') ELSE json_extract(canonical_json, '$.binding') END, json_extract(canonical_json, '$.transition.prepared')) WHERE object_kind IN ('task_sync_reconciliation_hold', 'task_sync_exchange_event') AND json_valid(canonical_json)",
    ),
    (
        "index",
        "objects_verification_git_tree_applicability_v1",
        "CREATE INDEX objects_verification_git_tree_applicability_v1 ON objects(object_id) WHERE object_kind = 'verification_evidence'",
    ),
    (
        "index",
        "objects_work_actor_session",
        "CREATE INDEX objects_work_actor_session ON objects( replace( replace( replace( replace( lower( CASE WHEN json_valid(canonical_json) THEN CASE WHEN object_kind IN ('verification_evidence', 'environment_evidence') THEN json_extract(canonical_json, '$.binding.work_id') WHEN object_kind = 'imported_evidence_consumption' THEN json_extract(canonical_json, '$.request.binding.work_id') ELSE json_extract(canonical_json, '$.work_id') END END ), 'urn:uuid:', '' ), '{', '' ), '}', '' ), '-', '' ), CASE WHEN json_valid(canonical_json) THEN json_extract(canonical_json, '$.actor.session_id') END, object_kind, object_id ) WHERE object_kind IN ( 'work_event', 'work_evidence', 'verification_evidence', 'environment_evidence', 'imported_evidence_consumption', 'work_restored_evidence', 'work_observation' ) AND CASE WHEN json_valid(canonical_json) THEN json_type(canonical_json, '$.actor.session_id') END = 'text'",
    ),
    (
        "index",
        "objects_work_event_completion_lifecycle",
        "CREATE INDEX objects_work_event_completion_lifecycle ON objects( json_extract(canonical_json, '$.work_id'), json_extract(canonical_json, '$.revision') DESC, object_id DESC ) WHERE object_kind = 'work_event' AND json_extract(canonical_json, '$.transition.kind') IN ('completed', 'completion_reported', 'reopened')",
    ),
    (
        "index",
        "objects_work_event_work_id",
        "CREATE INDEX objects_work_event_work_id ON objects(json_extract(canonical_json, '$.work_id')) WHERE object_kind = 'work_event'",
    ),
    (
        "index",
        "objects_work_evidence_gate_name",
        "CREATE INDEX objects_work_evidence_gate_name ON objects( json_extract(canonical_json, '$.run_id'), json_extract(canonical_json, '$.gate.name') ) WHERE object_kind = 'work_evidence' AND json_type(canonical_json, '$.gate') = 'object'",
    ),
    (
        "index",
        "objects_work_named_root_binding_bound",
        "CREATE INDEX objects_work_named_root_binding_bound ON objects( CASE WHEN json_valid(canonical_json) THEN json_extract(canonical_json, '$.claim_id') END, CASE WHEN json_valid(canonical_json) THEN json_extract(canonical_json, '$.generation') END ) WHERE object_kind = 'named_root_binding' AND CASE WHEN json_valid(canonical_json) THEN json_extract(canonical_json, '$.kind') END = 'bound'",
    ),
    (
        "index",
        "objects_work_remote_association_item",
        "CREATE INDEX objects_work_remote_association_item ON objects(json_extract(CAST(canonical_json AS TEXT), '$.request.association.binding.work_id')) WHERE object_kind = 'remote_verification_association'",
    ),
    (
        "index",
        "objects_work_restored_record_binding",
        "CREATE INDEX objects_work_restored_record_binding ON objects( object_kind, object_id, CASE WHEN json_valid(canonical_json) = 1 AND json_type(canonical_json, '$.project_id') = 'text' THEN json_extract(canonical_json, '$.project_id') END, CASE WHEN json_valid(canonical_json) = 1 AND json_type(canonical_json, '$.work_id') = 'text' THEN json_extract(canonical_json, '$.work_id') END, CASE WHEN json_valid(canonical_json) = 1 AND json_type(canonical_json, '$.generation_index') = 'integer' AND typeof(json_extract(canonical_json, '$.generation_index')) = 'integer' THEN json_extract(canonical_json, '$.generation_index') END, CASE WHEN json_valid(canonical_json) = 1 AND json_type(canonical_json, '$.item.work_id') = 'text' THEN json_extract(canonical_json, '$.item.work_id') END ) WHERE object_kind = 'work_restored_record'",
    ),
    (
        "index",
        "objects_work_source_key",
        "CREATE INDEX objects_work_source_key ON objects(json_extract(canonical_json, '$.adapter_kind'), json_extract(canonical_json, '$.canonical_ref')) WHERE object_kind = 'work_source_snapshot'",
    ),
    (
        "index",
        "objects_work_source_proposal_work",
        "CREATE INDEX objects_work_source_proposal_work ON objects(json_extract(canonical_json, '$.work_id')) WHERE object_kind = 'work_source_proposal'",
    ),
    (
        "index",
        "work_activity_events_shareable",
        "CREATE INDEX work_activity_events_shareable ON work_activity_events(work_id, position) WHERE shareable = 1",
    ),
    (
        "index",
        "work_blockers_active",
        "CREATE INDEX work_blockers_active ON work_blockers(work_id, state)",
    ),
    (
        "index",
        "work_claims_holder_live",
        "CREATE INDEX work_claims_holder_live ON work_claims(holder_session_id, state, expires_at_ms, work_id)",
    ),
    (
        "index",
        "work_claims_live",
        "CREATE INDEX work_claims_live ON work_claims(work_id, state, expires_at_ms)",
    ),
    (
        "index",
        "work_completion_seals_work",
        "CREATE INDEX work_completion_seals_work ON work_completion_seals(work_id, seal_id)",
    ),
    (
        "index",
        "work_completion_supersession_members_open",
        "CREATE INDEX work_completion_supersession_members_open ON work_completion_supersession_members(project_id, work_id) WHERE reopen_position IS NULL",
    ),
    (
        "index",
        "work_feed_entries_environment_cut",
        "CREATE INDEX work_feed_entries_environment_cut ON work_feed_entries(feed_id, position, object_id) WHERE feed_kind = 'run_execution' AND object_kind = 'environment_evidence'",
    ),
    (
        "index",
        "work_feed_entries_planning",
        "CREATE INDEX work_feed_entries_planning ON work_feed_entries(feed_id, position) WHERE feed_kind = 'project' AND object_kind = 'task_sync_import_planning'",
    ),
    (
        "index",
        "work_feed_entries_shared_disposal",
        "CREATE INDEX work_feed_entries_shared_disposal ON work_feed_entries(feed_kind, feed_id, work_id, position DESC) WHERE feed_kind = 'project' AND object_kind = 'task_sync_shared_disposal_admission' AND work_id IS NOT NULL",
    ),
    (
        "index",
        "work_feed_entries_work_event_item",
        "CREATE INDEX work_feed_entries_work_event_item ON work_feed_entries(feed_kind, work_id, position DESC) WHERE object_kind = 'work_event' AND work_id IS NOT NULL",
    ),
    (
        "index",
        "work_handoff_offer_active",
        "CREATE UNIQUE INDEX work_handoff_offer_active ON work_handoff_offers(run_id) WHERE state = 'offered'",
    ),
    (
        "index",
        "work_handoff_offer_from_live",
        "CREATE INDEX work_handoff_offer_from_live ON work_handoff_offers( json_extract(offer_json, '$.from'), expires_at_ms, work_id ) WHERE state = 'offered'",
    ),
    (
        "index",
        "work_handoff_offer_to_live",
        "CREATE INDEX work_handoff_offer_to_live ON work_handoff_offers( json_extract(offer_json, '$.to'), expires_at_ms, work_id ) WHERE state = 'offered'",
    ),
    (
        "index",
        "work_item_labels_lookup",
        "CREATE INDEX work_item_labels_lookup ON work_item_labels(label_key, work_id)",
    ),
    (
        "index",
        "work_items_assigned",
        "CREATE INDEX work_items_assigned ON work_items(project_id, assigned_to_key, work_id)",
    ),
    (
        "index",
        "work_items_catalog_after",
        "CREATE INDEX work_items_catalog_after ON work_items(project_id, work_id)",
    ),
    (
        "index",
        "work_items_parent",
        "CREATE INDEX work_items_parent ON work_items(parent_id, lifecycle)",
    ),
    (
        "index",
        "work_items_ready",
        "CREATE INDEX work_items_ready ON work_items(project_id, lifecycle, priority, deferred_until_ms, created_at_ms)",
    ),
    (
        "index",
        "work_items_replacement_reverse",
        "CREATE INDEX work_items_replacement_reverse ON work_items(superseded_by, work_id) WHERE superseded_by IS NOT NULL",
    ),
    (
        "index",
        "work_items_root",
        "CREATE INDEX work_items_root ON work_items(project_id, root_id, work_id)",
    ),
    (
        "index",
        "work_items_source_snapshot",
        "CREATE INDEX work_items_source_snapshot ON work_items(source_snapshot_id, project_id)",
    ),
    (
        "index",
        "work_open_participation_actor",
        "CREATE INDEX work_open_participation_actor ON work_open_participation(project_id, actor_id, actor_kind, work_id, project_position DESC) WHERE actor_id IS NOT NULL",
    ),
    (
        "index",
        "work_open_participation_session",
        "CREATE INDEX work_open_participation_session ON work_open_participation(project_id, session_id, work_id, project_position DESC) WHERE session_id IS NOT NULL",
    ),
    (
        "index",
        "work_prerequisites_reverse",
        "CREATE INDEX work_prerequisites_reverse ON work_prerequisites(prerequisite_id, work_id)",
    ),
    (
        "index",
        "work_project_feed_tasks_planning",
        "CREATE INDEX work_project_feed_tasks_planning ON work_project_feed_tasks(project_id, work_id, position DESC) WHERE is_planning = 1",
    ),
    (
        "index",
        "work_project_feed_tasks_task",
        "CREATE INDEX work_project_feed_tasks_task ON work_project_feed_tasks(project_id, work_id, position)",
    ),
    (
        "index",
        "work_restored_evidence_gate",
        "CREATE INDEX work_restored_evidence_gate ON work_restored_evidence(work_id, gate_name, sequence, evidence_id) WHERE gate_name IS NOT NULL",
    ),
    (
        "index",
        "work_restored_evidence_work",
        "CREATE INDEX work_restored_evidence_work ON work_restored_evidence(work_id, sequence, evidence_id)",
    ),
    (
        "index",
        "work_restored_records_with_notes",
        "CREATE INDEX work_restored_records_with_notes ON work_restored_records(work_id, generation_index, record_id) WHERE note_count > 0",
    ),
    (
        "index",
        "work_root_execution_active",
        "CREATE UNIQUE INDEX work_root_execution_active ON work_root_executions(root_id) WHERE state = 'active'",
    ),
    (
        "index",
        "work_run_active",
        "CREATE UNIQUE INDEX work_run_active ON work_runs(work_id) WHERE state != 'completed' AND state != 'cancelled' AND state != 'superseded_by_import'",
    ),
    (
        "index",
        "work_run_evidence_run",
        "CREATE INDEX work_run_evidence_run ON work_run_evidence(run_id, evidence_id)",
    ),
    (
        "index",
        "work_run_evidence_work",
        "CREATE INDEX work_run_evidence_work ON work_run_evidence(work_id, evidence_id)",
    ),
    (
        "index",
        "work_run_obligations_run",
        "CREATE INDEX work_run_obligations_run ON work_run_obligations(run_id, state, trigger_position, obligation_id)",
    ),
    (
        "index",
        "work_session_state_retention",
        "CREATE INDEX work_session_state_retention ON work_session_state(project_id, updated_at_ms, session_id)",
    ),
    (
        "index",
        "work_task_sync_activity_witness_event",
        "CREATE INDEX work_task_sync_activity_witness_event ON work_task_sync_activity_witnesses (machine, activity_id, event_id)",
    ),
    (
        "index",
        "work_task_sync_admitted_notes_by_note",
        "CREATE INDEX work_task_sync_admitted_notes_by_note ON work_task_sync_admitted_notes(note_id, project_id, work_id)",
    ),
    (
        "index",
        "work_task_sync_baseline_retired",
        "CREATE INDEX work_task_sync_baseline_retired ON work_task_sync_baseline(project_id, work_id) WHERE document IS NULL",
    ),
    (
        "index",
        "work_task_sync_evidence_applicability_execution",
        "CREATE INDEX work_task_sync_evidence_applicability_execution ON work_task_sync_evidence_applicability_keys(project_id,host_id,run_id,decision_id)",
    ),
    (
        "index",
        "work_task_sync_evidence_imported_lifecycle",
        "CREATE INDEX work_task_sync_evidence_imported_lifecycle ON work_task_sync_evidence_imported(lifecycle_work_id, admission_id, object_id) WHERE lifecycle_work_id IS NOT NULL",
    ),
    (
        "index",
        "work_task_sync_evidence_members_original",
        "CREATE INDEX work_task_sync_evidence_members_original ON work_task_sync_evidence_members(object_id,origin_id)",
    ),
    (
        "index",
        "work_task_sync_evidence_terminal_key",
        "CREATE INDEX work_task_sync_evidence_terminal_key ON work_task_sync_evidence_terminals(project_id,host_id,run_id,object_id)",
    ),
    (
        "index",
        "work_task_sync_feed_event_position",
        "CREATE INDEX work_task_sync_feed_event_position ON work_task_sync_evidence_feed_members(project_id,origin_id,feed,object_id,position) WHERE object_kind='work_event'",
    ),
    (
        "index",
        "work_task_sync_feed_run_position",
        "CREATE INDEX work_task_sync_feed_run_position ON work_task_sync_evidence_feed_members(project_id,origin_id,feed,work_id,run_id,position) WHERE object_kind='work_event'",
    ),
    (
        "index",
        "work_task_sync_feed_segment_position",
        "CREATE INDEX work_task_sync_feed_segment_position ON work_task_sync_evidence_feed_members(segment_id, position)",
    ),
    (
        "index",
        "work_task_sync_feed_withheld_object",
        "CREATE INDEX work_task_sync_feed_withheld_object ON work_task_sync_evidence_feed_members(project_id, origin_id, object_id) WHERE withheld_reason IS NOT NULL",
    ),
    (
        "index",
        "work_task_sync_graph_edges_target",
        "CREATE INDEX work_task_sync_graph_edges_target ON work_task_sync_graph_edges(view_kind,scope_id,target_id,relation,owner_id)",
    ),
    (
        "index",
        "work_task_sync_graph_identity_lookup",
        "CREATE INDEX work_task_sync_graph_identity_lookup ON work_task_sync_graph_identity_members (view_kind,scope_id,family,machine,value,work_id)",
    ),
    (
        "index",
        "work_task_sync_graph_identity_original",
        "CREATE INDEX work_task_sync_graph_identity_original ON work_task_sync_graph_identity_members (family,machine,value,scope_id,work_id) WHERE view_kind='origin'",
    ),
    (
        "index",
        "work_task_sync_planning_members_record",
        "CREATE INDEX work_task_sync_planning_members_record ON work_task_sync_planning_members(project_id, work_id, record_id)",
    ),
    (
        "index",
        "work_task_sync_planning_members_withdrawals",
        "CREATE INDEX work_task_sync_planning_members_withdrawals ON work_task_sync_planning_members(project_id, work_id, position) WHERE document_json IS NULL",
    ),
    (
        "index",
        "work_task_sync_reconciliation_active_hold",
        "CREATE INDEX work_task_sync_reconciliation_active_hold ON work_task_sync_reconciliation_active(hold_id)",
    ),
    (
        "index",
        "work_task_sync_reconciliation_holds_by_hold",
        "CREATE INDEX work_task_sync_reconciliation_holds_by_hold ON work_task_sync_reconciliation_holds(hold_id)",
    ),
    (
        "index",
        "work_task_sync_shared_disposals_replacement",
        "CREATE INDEX work_task_sync_shared_disposals_replacement ON work_task_sync_shared_disposals (project_id, superseded_by, work_id) WHERE lifecycle = 'superseded' AND superseded_by IS NOT NULL",
    ),
    (
        "index",
        "work_task_sync_shared_identity_lookup",
        "CREATE INDEX work_task_sync_shared_identity_lookup ON work_task_sync_shared_identity_members (family, machine, value, record_id, work_id)",
    ),
    (
        "table",
        "agent_context_revisions",
        "CREATE TABLE agent_context_revisions ( project_id TEXT NOT NULL, agent_id TEXT NOT NULL, revision INTEGER NOT NULL CHECK(revision >= 0), PRIMARY KEY(project_id, agent_id) ) STRICT",
    ),
    (
        "table",
        "control_anchors",
        "CREATE TABLE control_anchors ( task_id TEXT PRIMARY KEY, project_id TEXT NOT NULL, external_ref TEXT NOT NULL, title TEXT NOT NULL, admission_epoch INTEGER NOT NULL DEFAULT 1, UNIQUE(project_id, external_ref) ) STRICT",
    ),
    (
        "table",
        "control_changes",
        "CREATE TABLE control_changes ( sequence INTEGER PRIMARY KEY AUTOINCREMENT, task_id TEXT NOT NULL, task_cursor INTEGER NOT NULL CHECK(task_cursor > 0), object_kind TEXT NOT NULL, object_id TEXT NOT NULL REFERENCES objects(object_id), UNIQUE(task_id, task_cursor), UNIQUE(task_id, object_id) ) STRICT",
    ),
    (
        "table",
        "control_connections",
        "CREATE TABLE control_connections ( session_id TEXT PRIMARY KEY, connection_token TEXT NOT NULL, opened_at_ms INTEGER NOT NULL ) STRICT",
    ),
    (
        "table",
        "control_host_path_policy",
        "CREATE TABLE control_host_path_policy ( singleton INTEGER PRIMARY KEY CHECK(singleton = 1), case_fold_paths INTEGER NOT NULL CHECK(case_fold_paths IN (0, 1)), windows_alias_rules INTEGER NOT NULL CHECK(windows_alias_rules IN (0, 1)) ) STRICT",
    ),
    (
        "table",
        "control_operation_results",
        "CREATE TABLE control_operation_results ( sequence INTEGER PRIMARY KEY AUTOINCREMENT, session_id TEXT NOT NULL, operation TEXT NOT NULL, idempotency_key TEXT NOT NULL, intent_hash TEXT NOT NULL, intent_json BLOB NOT NULL, result_json BLOB NOT NULL, created_at_ms INTEGER NOT NULL, UNIQUE(session_id, operation, idempotency_key) ) STRICT",
    ),
    (
        "table",
        "control_policy_operation_results",
        "CREATE TABLE control_policy_operation_results ( sequence INTEGER PRIMARY KEY AUTOINCREMENT, operation TEXT NOT NULL, idempotency_key TEXT NOT NULL, intent_hash TEXT NOT NULL, intent_json BLOB NOT NULL, result_json BLOB NOT NULL, created_at_ms INTEGER NOT NULL, UNIQUE(operation, idempotency_key) ) STRICT",
    ),
    (
        "table",
        "control_policy_state",
        "CREATE TABLE control_policy_state ( singleton INTEGER PRIMARY KEY CHECK(singleton = 1), schema_version INTEGER NOT NULL, policy_epoch INTEGER NOT NULL, policy_id TEXT REFERENCES objects(object_id) ) STRICT",
    ),
    (
        "table",
        "control_policy_versions",
        "CREATE TABLE control_policy_versions ( policy_id TEXT PRIMARY KEY REFERENCES objects(object_id), policy_epoch INTEGER NOT NULL UNIQUE CHECK(policy_epoch > 0), authority_id TEXT NOT NULL REFERENCES objects(object_id), policy_json BLOB NOT NULL ) STRICT",
    ),
    (
        "table",
        "memory_heads",
        "CREATE TABLE memory_heads ( memory_id TEXT PRIMARY KEY, version_id TEXT NOT NULL REFERENCES objects(object_id), assertion_id TEXT NOT NULL REFERENCES objects(object_id), schema_version INTEGER NOT NULL, status TEXT NOT NULL, scope_kind TEXT NOT NULL, project_id TEXT NOT NULL, task_id TEXT, work_id TEXT, agent_id TEXT, memory_kind TEXT NOT NULL, authority TEXT NOT NULL, delivery TEXT NOT NULL, sensitivity TEXT NOT NULL, title TEXT NOT NULL, body TEXT NOT NULL, created_at_ms INTEGER NOT NULL ) STRICT",
    ),
    (
        "table",
        "note_intents",
        "CREATE TABLE note_intents ( idempotency_key TEXT PRIMARY KEY, request_hash TEXT NOT NULL, receipt_json BLOB NOT NULL ) STRICT",
    ),
    (
        "table",
        "object_fts",
        "CREATE VIRTUAL TABLE object_fts USING fts5( object_id UNINDEXED, title, body )",
    ),
    (
        "table",
        "object_fts_config",
        "CREATE TABLE 'object_fts_config'(k PRIMARY KEY, v) WITHOUT ROWID",
    ),
    (
        "table",
        "object_fts_content",
        "CREATE TABLE 'object_fts_content'(id INTEGER PRIMARY KEY, c0, c1, c2)",
    ),
    (
        "table",
        "object_fts_data",
        "CREATE TABLE 'object_fts_data'(id INTEGER PRIMARY KEY, block BLOB)",
    ),
    (
        "table",
        "object_fts_docsize",
        "CREATE TABLE 'object_fts_docsize'(id INTEGER PRIMARY KEY, sz BLOB)",
    ),
    (
        "table",
        "object_fts_idx",
        "CREATE TABLE 'object_fts_idx'(segid, term, pgno, PRIMARY KEY(segid, term)) WITHOUT ROWID",
    ),
    (
        "table",
        "objects",
        "CREATE TABLE objects ( object_id TEXT PRIMARY KEY, object_kind TEXT NOT NULL, canonical_json BLOB NOT NULL, created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP ) STRICT",
    ),
    (
        "table",
        "project_context_revisions",
        "CREATE TABLE project_context_revisions ( project_id TEXT PRIMARY KEY, revision INTEGER NOT NULL CHECK(revision >= 0) ) STRICT",
    ),
    (
        "table",
        "project_memory_advertisements",
        "CREATE TABLE project_memory_advertisements ( project_id TEXT NOT NULL, session_id TEXT NOT NULL, context_generation_digest TEXT, memory_position INTEGER NOT NULL CHECK(memory_position >= 0), PRIMARY KEY(project_id, session_id) ) STRICT",
    ),
    (
        "table",
        "project_memory_state",
        "CREATE TABLE project_memory_state ( project_id TEXT PRIMARY KEY, active_count INTEGER NOT NULL CHECK(active_count >= 0), change_position INTEGER NOT NULL CHECK(change_position >= 0) ) STRICT",
    ),
    (
        "table",
        "work_activity_events",
        "CREATE TABLE work_activity_events ( work_id TEXT NOT NULL REFERENCES work_items(work_id) ON DELETE CASCADE, position INTEGER NOT NULL CHECK(position > 0), event_id TEXT NOT NULL UNIQUE REFERENCES objects(object_id), pending_transfer_json BLOB, shareable INTEGER NOT NULL DEFAULT 1 CHECK(shareable IN (0, 1)), episode_shareable INTEGER NOT NULL DEFAULT 0 CHECK(episode_shareable IN (0, 1)), PRIMARY KEY(work_id, position) ) STRICT, WITHOUT ROWID",
    ),
    (
        "table",
        "work_activity_excluded_counts",
        "CREATE TABLE work_activity_excluded_counts ( work_id TEXT NOT NULL REFERENCES work_items(work_id) ON DELETE CASCADE, reason TEXT NOT NULL, count INTEGER NOT NULL CHECK(count > 0), PRIMARY KEY(work_id, reason) ) STRICT, WITHOUT ROWID",
    ),
    (
        "table",
        "work_blockers",
        "CREATE TABLE work_blockers ( blocker_id TEXT PRIMARY KEY, work_id TEXT NOT NULL REFERENCES work_items(work_id), state TEXT NOT NULL, blocker_json BLOB NOT NULL, created_event_id TEXT NOT NULL REFERENCES objects(object_id), cleared_event_id TEXT REFERENCES objects(object_id) ) STRICT",
    ),
    (
        "table",
        "work_catalog_fts",
        "CREATE VIRTUAL TABLE work_catalog_fts USING fts5( work_id UNINDEXED, search_text, tokenize='trigram' )",
    ),
    (
        "table",
        "work_catalog_fts_config",
        "CREATE TABLE 'work_catalog_fts_config'(k PRIMARY KEY, v) WITHOUT ROWID",
    ),
    (
        "table",
        "work_catalog_fts_content",
        "CREATE TABLE 'work_catalog_fts_content'(id INTEGER PRIMARY KEY, c0, c1)",
    ),
    (
        "table",
        "work_catalog_fts_data",
        "CREATE TABLE 'work_catalog_fts_data'(id INTEGER PRIMARY KEY, block BLOB)",
    ),
    (
        "table",
        "work_catalog_fts_docsize",
        "CREATE TABLE 'work_catalog_fts_docsize'(id INTEGER PRIMARY KEY, sz BLOB)",
    ),
    (
        "table",
        "work_catalog_fts_idx",
        "CREATE TABLE 'work_catalog_fts_idx'(segid, term, pgno, PRIMARY KEY(segid, term)) WITHOUT ROWID",
    ),
    (
        "table",
        "work_claims",
        "CREATE TABLE work_claims ( run_id TEXT PRIMARY KEY REFERENCES work_runs(run_id), work_id TEXT NOT NULL REFERENCES work_items(work_id), claim_id TEXT NOT NULL UNIQUE, holder_session_id TEXT NOT NULL, state TEXT NOT NULL, expires_at_ms INTEGER NOT NULL, revision INTEGER NOT NULL, fence INTEGER NOT NULL, claim_json BLOB NOT NULL, CHECK(revision > 0), CHECK(fence > 0) ) STRICT",
    ),
    (
        "table",
        "work_completion_episode_bounds",
        "CREATE TABLE work_completion_episode_bounds ( work_id TEXT PRIMARY KEY REFERENCES work_items(work_id) ON DELETE CASCADE, has_restored INTEGER NOT NULL DEFAULT 0 CHECK(has_restored IN (0, 1)), inherited_restored_count INTEGER NOT NULL DEFAULT 0 CHECK(inherited_restored_count >= 0), latest_restored_generation INTEGER, latest_restored_record_id TEXT REFERENCES objects(object_id), max_explicit_episode INTEGER, untagged_episode_slots INTEGER, restored_note_total INTEGER NOT NULL DEFAULT 0 CHECK(restored_note_total >= 0), native_completed INTEGER NOT NULL DEFAULT 0 CHECK(native_completed >= 0), native_lifecycle_count INTEGER NOT NULL DEFAULT 0 CHECK(native_lifecycle_count >= 0), latest_lifecycle_position INTEGER, latest_lifecycle_event_id TEXT REFERENCES objects(object_id), CHECK(has_restored = 1 OR native_completed > 0 OR native_lifecycle_count > 0 OR latest_lifecycle_event_id IS NOT NULL), CHECK(has_restored = 1 OR ( inherited_restored_count = 0 AND latest_restored_generation IS NULL AND latest_restored_record_id IS NULL AND max_explicit_episode IS NULL AND untagged_episode_slots IS NULL AND restored_note_total = 0 )), CHECK(has_restored = 0 OR ( latest_restored_generation IS NOT NULL AND latest_restored_generation >= 0 AND latest_restored_record_id IS NOT NULL )), CHECK((latest_lifecycle_position IS NULL) = (latest_lifecycle_event_id IS NULL)), CHECK(latest_lifecycle_position IS NULL OR latest_lifecycle_position > 0), CHECK((native_lifecycle_count = 0) = (latest_lifecycle_event_id IS NULL)), CHECK(native_completed = 0 OR latest_lifecycle_event_id IS NOT NULL) ) STRICT, WITHOUT ROWID",
    ),
    (
        "table",
        "work_completion_seals",
        "CREATE TABLE work_completion_seals ( seal_id TEXT PRIMARY KEY REFERENCES objects(object_id), work_id TEXT NOT NULL REFERENCES work_items(work_id), run_id TEXT NOT NULL UNIQUE REFERENCES work_runs(run_id), root_execution_id TEXT NOT NULL REFERENCES work_root_executions(root_execution_id), seal_json BLOB NOT NULL ) STRICT",
    ),
    (
        "table",
        "work_completion_supersession_members",
        "CREATE TABLE work_completion_supersession_members ( project_id TEXT NOT NULL, work_id TEXT NOT NULL, member_id TEXT NOT NULL, completion_position INTEGER NOT NULL CHECK(completion_position > 0), completion_event_id TEXT NOT NULL REFERENCES objects(object_id) ON DELETE CASCADE, seal_id TEXT NOT NULL REFERENCES objects(object_id) ON DELETE CASCADE, checkpoint_id TEXT NOT NULL REFERENCES objects(object_id) ON DELETE CASCADE, reopen_position INTEGER CHECK(reopen_position IS NULL OR reopen_position > completion_position), PRIMARY KEY(project_id, work_id, member_id, completion_position) ) STRICT, WITHOUT ROWID",
    ),
    (
        "table",
        "work_feed_entries",
        "CREATE TABLE work_feed_entries ( feed_kind TEXT NOT NULL, feed_id TEXT NOT NULL, position INTEGER NOT NULL, object_kind TEXT NOT NULL, object_id TEXT NOT NULL REFERENCES objects(object_id), work_id TEXT REFERENCES work_items(work_id), PRIMARY KEY(feed_kind, feed_id, position), UNIQUE(feed_kind, feed_id, object_id), FOREIGN KEY(feed_kind, feed_id) REFERENCES work_feed_heads(feed_kind, feed_id) ) STRICT",
    ),
    (
        "table",
        "work_feed_heads",
        "CREATE TABLE work_feed_heads ( feed_kind TEXT NOT NULL, feed_id TEXT NOT NULL, position INTEGER NOT NULL, PRIMARY KEY(feed_kind, feed_id), CHECK(position >= 0) ) STRICT",
    ),
    (
        "table",
        "work_handoff_offers",
        "CREATE TABLE work_handoff_offers ( offer_id TEXT PRIMARY KEY, run_id TEXT NOT NULL REFERENCES work_runs(run_id), work_id TEXT NOT NULL REFERENCES work_items(work_id), state TEXT NOT NULL, expires_at_ms INTEGER NOT NULL, offer_object_id TEXT REFERENCES objects(object_id), offer_json BLOB NOT NULL ) STRICT",
    ),
    (
        "table",
        "work_item_labels",
        "CREATE TABLE work_item_labels ( work_id TEXT NOT NULL REFERENCES work_items(work_id) ON DELETE CASCADE, label_key TEXT NOT NULL, PRIMARY KEY(work_id, label_key) ) STRICT",
    ),
    (
        "table",
        "work_items",
        "CREATE TABLE work_items ( work_id TEXT PRIMARY KEY, project_id TEXT NOT NULL, short_ref TEXT NOT NULL, root_id TEXT NOT NULL REFERENCES work_items(work_id), parent_id TEXT REFERENCES work_items(work_id), child_requirement TEXT NOT NULL, lifecycle TEXT NOT NULL, priority INTEGER NOT NULL, assigned_to TEXT, assigned_to_key TEXT, search_text_key TEXT NOT NULL DEFAULT '', deferred_until_ms INTEGER, revision INTEGER NOT NULL, active_run_id TEXT, superseded_by TEXT REFERENCES work_items(work_id), source_snapshot_id TEXT REFERENCES objects(object_id), latest_event_id TEXT REFERENCES objects(object_id), created_at_ms INTEGER NOT NULL, updated_at_ms INTEGER NOT NULL, item_json BLOB NOT NULL, UNIQUE(project_id, short_ref), CHECK(priority BETWEEN 0 AND 4), CHECK(revision > 0) ) STRICT",
    ),
    (
        "table",
        "work_native_completion_counts",
        "CREATE TABLE work_native_completion_counts ( work_id TEXT PRIMARY KEY REFERENCES work_items(work_id) ON DELETE CASCADE, native_completed INTEGER NOT NULL DEFAULT 0 CHECK(native_completed >= 0), native_lifecycle_count INTEGER NOT NULL DEFAULT 0 CHECK(native_lifecycle_count >= 0), latest_lifecycle_position INTEGER, latest_lifecycle_event_id TEXT REFERENCES objects(object_id), CHECK(native_completed > 0 OR native_lifecycle_count > 0 OR latest_lifecycle_event_id IS NOT NULL), CHECK((latest_lifecycle_position IS NULL) = (latest_lifecycle_event_id IS NULL)), CHECK(latest_lifecycle_position IS NULL OR latest_lifecycle_position > 0), CHECK((native_lifecycle_count = 0) = (latest_lifecycle_event_id IS NULL)), CHECK(native_completed = 0 OR latest_lifecycle_event_id IS NOT NULL) ) STRICT, WITHOUT ROWID",
    ),
    (
        "table",
        "work_note_excluded_counts",
        "CREATE TABLE work_note_excluded_counts ( work_id TEXT NOT NULL REFERENCES work_items(work_id) ON DELETE CASCADE, category TEXT NOT NULL CHECK(category IN ('fixed', 'note')), reason TEXT NOT NULL, count INTEGER NOT NULL CHECK(count > 0), PRIMARY KEY(work_id, category, reason) ) STRICT, WITHOUT ROWID",
    ),
    (
        "table",
        "work_note_fts",
        "CREATE VIRTUAL TABLE work_note_fts USING fts5( locator UNINDEXED, work_id UNINDEXED, family UNINDEXED, layer UNINDEXED, generation UNINDEXED, position UNINDEXED, fields_json UNINDEXED, search_text, tokenize='trigram remove_diacritics 0' )",
    ),
    (
        "table",
        "work_note_fts_config",
        "CREATE TABLE 'work_note_fts_config'(k PRIMARY KEY, v) WITHOUT ROWID",
    ),
    (
        "table",
        "work_note_fts_content",
        "CREATE TABLE 'work_note_fts_content'(id INTEGER PRIMARY KEY, c0, c1, c2, c3, c4, c5, c6, c7)",
    ),
    (
        "table",
        "work_note_fts_data",
        "CREATE TABLE 'work_note_fts_data'(id INTEGER PRIMARY KEY, block BLOB)",
    ),
    (
        "table",
        "work_note_fts_docsize",
        "CREATE TABLE 'work_note_fts_docsize'(id INTEGER PRIMARY KEY, sz BLOB)",
    ),
    (
        "table",
        "work_note_fts_idx",
        "CREATE TABLE 'work_note_fts_idx'(segid, term, pgno, PRIMARY KEY(segid, term)) WITHOUT ROWID",
    ),
    (
        "table",
        "work_observations",
        "CREATE TABLE work_observations ( observation_id TEXT PRIMARY KEY REFERENCES objects(object_id), work_id TEXT NOT NULL REFERENCES work_items(work_id) ON DELETE CASCADE, sequence INTEGER NOT NULL CHECK(sequence > 0), created_at_ms INTEGER NOT NULL, UNIQUE(work_id, sequence) ) STRICT",
    ),
    (
        "table",
        "work_open_participation",
        "CREATE TABLE work_open_participation ( project_id TEXT NOT NULL, work_id TEXT NOT NULL REFERENCES work_items(work_id) ON DELETE CASCADE, object_id TEXT NOT NULL REFERENCES objects(object_id), object_kind TEXT NOT NULL, family TEXT NOT NULL, project_position INTEGER NOT NULL CHECK(project_position > 0), session_id TEXT, actor_id TEXT, actor_kind TEXT, PRIMARY KEY(work_id, object_id, family) ) STRICT",
    ),
    (
        "table",
        "work_operation_results",
        "CREATE TABLE work_operation_results ( operation TEXT NOT NULL, idempotency_key TEXT NOT NULL, request_hash TEXT NOT NULL, result_json BLOB NOT NULL, PRIMARY KEY(operation, idempotency_key) ) STRICT",
    ),
    (
        "table",
        "work_prerequisites",
        "CREATE TABLE work_prerequisites ( work_id TEXT NOT NULL REFERENCES work_items(work_id), prerequisite_id TEXT NOT NULL REFERENCES work_items(work_id), event_id TEXT NOT NULL REFERENCES objects(object_id), PRIMARY KEY(work_id, prerequisite_id), CHECK(work_id != prerequisite_id) ) STRICT",
    ),
    (
        "table",
        "work_project_feed_coverage",
        "CREATE TABLE work_project_feed_coverage ( project_id TEXT NOT NULL, position INTEGER NOT NULL CHECK(position > 0), PRIMARY KEY(project_id, position) ) STRICT, WITHOUT ROWID",
    ),
    (
        "table",
        "work_project_feed_tasks",
        "CREATE TABLE work_project_feed_tasks ( project_id TEXT NOT NULL, position INTEGER NOT NULL CHECK(position > 0), work_id TEXT NOT NULL, is_planning INTEGER NOT NULL DEFAULT 0 CHECK(is_planning IN (0, 1)), PRIMARY KEY(project_id, position, work_id) ) STRICT",
    ),
    (
        "table",
        "work_protocol_attempts",
        "CREATE TABLE work_protocol_attempts ( project_id TEXT NOT NULL, session_id TEXT NOT NULL, operation TEXT NOT NULL, idempotency_key TEXT NOT NULL, request_hash TEXT NOT NULL, basis_hash TEXT, basis_json BLOB, initiated_at_ms INTEGER NOT NULL, result_id TEXT REFERENCES objects(object_id), result_json BLOB, PRIMARY KEY(project_id, session_id, operation, idempotency_key) ) STRICT",
    ),
    (
        "table",
        "work_restored_binding_state",
        "CREATE TABLE work_restored_binding_state ( work_id TEXT NOT NULL REFERENCES work_items(work_id) ON DELETE CASCADE, generation_index INTEGER NOT NULL CHECK(generation_index >= 0), record_id TEXT NOT NULL UNIQUE, is_valid INTEGER NOT NULL CHECK(is_valid IN (0, 1)), PRIMARY KEY(work_id, generation_index) ) STRICT, WITHOUT ROWID",
    ),
    (
        "table",
        "work_restored_coverage",
        "CREATE TABLE work_restored_coverage ( work_id TEXT PRIMARY KEY REFERENCES work_items(work_id) ON DELETE CASCADE, row_count INTEGER NOT NULL CHECK(row_count >= 0), valid_binding_count INTEGER NOT NULL CHECK(valid_binding_count >= 0) ) STRICT, WITHOUT ROWID",
    ),
    (
        "table",
        "work_restored_evidence",
        "CREATE TABLE work_restored_evidence ( evidence_id TEXT PRIMARY KEY REFERENCES objects(object_id), work_id TEXT NOT NULL REFERENCES work_items(work_id) ON DELETE CASCADE, record_id TEXT NOT NULL REFERENCES objects(object_id), sequence INTEGER NOT NULL, gate_name TEXT, created_at_ms INTEGER NOT NULL, UNIQUE(work_id, sequence), CHECK(sequence > 0) ) STRICT",
    ),
    (
        "table",
        "work_restored_records",
        "CREATE TABLE work_restored_records ( work_id TEXT NOT NULL REFERENCES work_items(work_id) ON DELETE CASCADE, generation_index INTEGER NOT NULL, record_id TEXT NOT NULL UNIQUE REFERENCES objects(object_id), max_explicit_episode INTEGER, untagged_episode_slots INTEGER, note_count INTEGER NOT NULL DEFAULT 0 CHECK(note_count >= 0), disposal_lifecycle TEXT, disposal_superseded_by TEXT, disposal_reason TEXT, PRIMARY KEY(work_id, generation_index), CHECK(generation_index >= 0) ) STRICT, WITHOUT ROWID",
    ),
    (
        "table",
        "work_root_executions",
        "CREATE TABLE work_root_executions ( root_execution_id TEXT PRIMARY KEY, project_id TEXT NOT NULL, root_id TEXT NOT NULL REFERENCES work_items(work_id), generation INTEGER NOT NULL, state TEXT NOT NULL, revision INTEGER NOT NULL, created_at_ms INTEGER NOT NULL, updated_at_ms INTEGER NOT NULL, header_json BLOB NOT NULL, head_id TEXT NOT NULL REFERENCES objects(object_id), UNIQUE(root_id, generation) ) STRICT",
    ),
    (
        "table",
        "work_root_members",
        "CREATE TABLE work_root_members ( root_execution_id TEXT NOT NULL REFERENCES work_root_executions(root_execution_id), member_hash TEXT NOT NULL, member_json BLOB NOT NULL, PRIMARY KEY(root_execution_id, member_hash) ) STRICT",
    ),
    (
        "table",
        "work_run_evidence",
        "CREATE TABLE work_run_evidence ( evidence_id TEXT PRIMARY KEY REFERENCES objects(object_id), work_id TEXT NOT NULL REFERENCES work_items(work_id), run_id TEXT NOT NULL REFERENCES work_runs(run_id), evidence_kind TEXT NOT NULL DEFAULT 'generic', workspace_id TEXT, source_revision TEXT, producer_session_id TEXT, producer_observation_id TEXT REFERENCES objects(object_id), check_fingerprint TEXT, verification_result TEXT, observed_at_ms INTEGER, environment_fingerprint TEXT, environment_evidence_id TEXT REFERENCES objects(object_id), components_json BLOB ) STRICT",
    ),
    (
        "table",
        "work_run_obligations",
        "CREATE TABLE work_run_obligations ( obligation_id TEXT PRIMARY KEY, definition_id TEXT NOT NULL UNIQUE REFERENCES objects(object_id), project_id TEXT NOT NULL, root_execution_id TEXT NOT NULL REFERENCES work_root_executions(root_execution_id), root_id TEXT NOT NULL REFERENCES work_items(work_id), work_id TEXT NOT NULL REFERENCES work_items(work_id), run_id TEXT NOT NULL REFERENCES work_runs(run_id), work_revision INTEGER NOT NULL, rule_set_id TEXT NOT NULL REFERENCES objects(object_id), rule_id TEXT NOT NULL, rule_version INTEGER NOT NULL, triggering_observation_id TEXT NOT NULL REFERENCES objects(object_id), trigger_position INTEGER NOT NULL, check_kind TEXT NOT NULL, check_fingerprint TEXT, state TEXT NOT NULL, resolution_id TEXT UNIQUE REFERENCES objects(object_id), resolution_kind TEXT, evidence_id TEXT REFERENCES objects(object_id), opened_at_ms INTEGER NOT NULL, resolved_at_ms INTEGER, UNIQUE(run_id, rule_id, rule_version, triggering_observation_id), CHECK(work_revision > 0), CHECK(rule_version > 0), CHECK(trigger_position > 0) ) STRICT",
    ),
    (
        "table",
        "work_runs",
        "CREATE TABLE work_runs ( run_id TEXT PRIMARY KEY, root_execution_id TEXT NOT NULL REFERENCES work_root_executions(root_execution_id), work_id TEXT NOT NULL REFERENCES work_items(work_id), generation INTEGER NOT NULL, executor_session_id TEXT, state TEXT NOT NULL, revision INTEGER NOT NULL, claim_fence_head INTEGER NOT NULL DEFAULT 0, last_checkpoint_id TEXT REFERENCES objects(object_id), completion_seal_id TEXT REFERENCES objects(object_id), created_at_ms INTEGER NOT NULL, updated_at_ms INTEGER NOT NULL, run_json BLOB NOT NULL, UNIQUE(work_id, generation), CHECK(revision > 0), CHECK(claim_fence_head >= 0) ) STRICT",
    ),
    (
        "table",
        "work_schema_metadata",
        "CREATE TABLE work_schema_metadata ( singleton INTEGER PRIMARY KEY CHECK(singleton = 1), schema_version INTEGER NOT NULL CHECK(schema_version > 0), task_sync_durable_format INTEGER NOT NULL DEFAULT 1 CHECK(task_sync_durable_format = 1) ) STRICT",
    ),
    (
        "table",
        "work_session_state",
        "CREATE TABLE work_session_state ( project_id TEXT NOT NULL, session_id TEXT NOT NULL, focused_work_id TEXT REFERENCES work_items(work_id), project_cursor INTEGER NOT NULL DEFAULT 0 CHECK(project_cursor >= 0), tentative_project_cursor INTEGER CHECK(tentative_project_cursor >= 0), tentative_delivery_token TEXT, tentative_delivery_payload BLOB, updated_at_ms INTEGER NOT NULL, PRIMARY KEY(project_id, session_id) ) STRICT",
    ),
    (
        "table",
        "work_shareable_native_notes",
        "CREATE TABLE work_shareable_native_notes ( work_id TEXT NOT NULL REFERENCES work_items(work_id) ON DELETE CASCADE, note_id TEXT NOT NULL UNIQUE REFERENCES objects(object_id), withdrawn INTEGER NOT NULL DEFAULT 0 CHECK(withdrawn IN (0, 1)), family TEXT NOT NULL CHECK(family IN ('run', 'restored', 'observation')), object_kind TEXT NOT NULL CHECK(object_kind IN ('work_evidence', 'work_restored_evidence', 'work_observation')), PRIMARY KEY(work_id, withdrawn, note_id) ) STRICT, WITHOUT ROWID",
    ),
    (
        "table",
        "work_task_sync_acceptance_uses",
        "CREATE TABLE work_task_sync_acceptance_uses (decision_id TEXT PRIMARY KEY REFERENCES objects(object_id),project_id TEXT NOT NULL,eligible INTEGER NOT NULL CHECK(eligible IN (0,1))) STRICT",
    ),
    (
        "table",
        "work_task_sync_activity_owners",
        "CREATE TABLE work_task_sync_activity_owners ( machine TEXT NOT NULL, activity_id TEXT NOT NULL, project_id TEXT NOT NULL, work_id TEXT NOT NULL, actor_json BLOB NOT NULL, PRIMARY KEY(machine, activity_id, project_id, work_id, actor_json) ) STRICT, WITHOUT ROWID",
    ),
    (
        "table",
        "work_task_sync_activity_witnesses",
        "CREATE TABLE work_task_sync_activity_witnesses ( machine TEXT NOT NULL, activity_id TEXT NOT NULL, state_revision TEXT NOT NULL, event_id TEXT NOT NULL, notice_json BLOB NOT NULL, PRIMARY KEY(machine, activity_id, state_revision, event_id, notice_json) ) STRICT, WITHOUT ROWID",
    ),
    (
        "table",
        "work_task_sync_admitted_notes",
        "CREATE TABLE work_task_sync_admitted_notes ( project_id TEXT NOT NULL, work_id TEXT NOT NULL, note_id TEXT NOT NULL, record_id TEXT NOT NULL REFERENCES objects(object_id), note_index INTEGER NOT NULL CHECK(note_index >= 0), note_json BLOB NOT NULL, PRIMARY KEY(project_id, work_id, note_id) ) STRICT, WITHOUT ROWID",
    ),
    (
        "table",
        "work_task_sync_baseline",
        "CREATE TABLE work_task_sync_baseline ( project_id TEXT NOT NULL, work_id TEXT NOT NULL, record_id TEXT NOT NULL, position INTEGER NOT NULL CHECK(position > 0), document BLOB, leaf BLOB CHECK(leaf IS NULL OR length(leaf) = 32), PRIMARY KEY(project_id, work_id), CHECK((document IS NULL) = (leaf IS NULL)) ) STRICT",
    ),
    (
        "table",
        "work_task_sync_baseline_heads",
        "CREATE TABLE work_task_sync_baseline_heads ( project_id TEXT PRIMARY KEY, record_id TEXT NOT NULL, position INTEGER NOT NULL CHECK(position > 0), inventory_root TEXT NOT NULL, export_basis TEXT NOT NULL, include_notes INTEGER NOT NULL CHECK(include_notes IN (0, 1)) ) STRICT",
    ),
    (
        "table",
        "work_task_sync_confirmed_publication_heads",
        "CREATE TABLE work_task_sync_confirmed_publication_heads ( binding_id TEXT PRIMARY KEY REFERENCES objects(object_id) ON DELETE CASCADE, outcome_id TEXT NOT NULL REFERENCES objects(object_id) ON DELETE CASCADE, prepared_id TEXT REFERENCES objects(object_id) ON DELETE CASCADE ) STRICT",
    ),
    (
        "table",
        "work_task_sync_confirmed_task_publications",
        "CREATE TABLE work_task_sync_confirmed_task_publications ( binding_id TEXT NOT NULL REFERENCES objects(object_id) ON DELETE CASCADE, work_id TEXT NOT NULL, witness_json BLOB NOT NULL, PRIMARY KEY(binding_id, work_id) ) STRICT, WITHOUT ROWID",
    ),
    (
        "table",
        "work_task_sync_document_members",
        "CREATE TABLE work_task_sync_document_members ( record_id TEXT NOT NULL REFERENCES objects(object_id) ON DELETE CASCADE, work_id TEXT NOT NULL, project_id TEXT NOT NULL, member_path TEXT NOT NULL, document_json BLOB, PRIMARY KEY(record_id, work_id) ) STRICT",
    ),
    (
        "table",
        "work_task_sync_evidence_applicability",
        "CREATE TABLE work_task_sync_evidence_applicability ( decision_id TEXT PRIMARY KEY REFERENCES objects(object_id), eligible INTEGER NOT NULL CHECK(eligible IN (0,1)), invalidated INTEGER NOT NULL CHECK(invalidated IN (0,1)), consumed_by TEXT REFERENCES objects(object_id) ) STRICT",
    ),
    (
        "table",
        "work_task_sync_evidence_applicability_keys",
        "CREATE TABLE work_task_sync_evidence_applicability_keys ( decision_id TEXT PRIMARY KEY REFERENCES work_task_sync_evidence_applicability(decision_id), project_id TEXT NOT NULL, host_id TEXT NOT NULL, run_id TEXT NOT NULL ) STRICT",
    ),
    (
        "table",
        "work_task_sync_evidence_execution_keys",
        "CREATE TABLE work_task_sync_evidence_execution_keys ( project_id TEXT NOT NULL, host_id TEXT NOT NULL, run_id TEXT NOT NULL, representative_id TEXT NOT NULL REFERENCES objects(object_id), conflicted INTEGER NOT NULL CHECK(conflicted IN (0,1)), PRIMARY KEY(project_id,host_id,run_id) ) STRICT",
    ),
    (
        "table",
        "work_task_sync_evidence_feed_members",
        "CREATE TABLE work_task_sync_evidence_feed_members ( project_id TEXT NOT NULL, origin_id TEXT NOT NULL REFERENCES objects(object_id), feed TEXT NOT NULL, position INTEGER NOT NULL CHECK(position>0), object_kind TEXT NOT NULL, object_id TEXT NOT NULL, segment_id TEXT NOT NULL REFERENCES objects(object_id), work_id TEXT, run_id TEXT, withheld_reason TEXT, withheld_parent_id TEXT, withheld_child_requirement TEXT, PRIMARY KEY(project_id,origin_id,feed,position) ) STRICT",
    ),
    (
        "table",
        "work_task_sync_evidence_imported",
        "CREATE TABLE work_task_sync_evidence_imported ( object_id TEXT PRIMARY KEY REFERENCES objects(object_id), admission_id TEXT NOT NULL REFERENCES objects(object_id), lifecycle_work_id TEXT ) STRICT",
    ),
    (
        "table",
        "work_task_sync_evidence_members",
        "CREATE TABLE work_task_sync_evidence_members ( pack_id TEXT NOT NULL REFERENCES work_task_sync_evidence_packs(pack_id), ordinal INTEGER NOT NULL CHECK(ordinal>=0), object_id TEXT NOT NULL REFERENCES objects(object_id), object_kind TEXT NOT NULL, origin_id TEXT NOT NULL REFERENCES objects(object_id), PRIMARY KEY(pack_id,ordinal), UNIQUE(pack_id,object_id) ) STRICT",
    ),
    (
        "table",
        "work_task_sync_evidence_origins",
        "CREATE TABLE work_task_sync_evidence_origins ( origin_id TEXT PRIMARY KEY REFERENCES objects(object_id), project_id TEXT NOT NULL, predecessor_id TEXT REFERENCES objects(object_id) ) STRICT",
    ),
    (
        "table",
        "work_task_sync_evidence_packs",
        "CREATE TABLE work_task_sync_evidence_packs ( pack_id TEXT PRIMARY KEY REFERENCES objects(object_id), project_id TEXT NOT NULL, admission_id TEXT NOT NULL UNIQUE REFERENCES objects(object_id), publishing_origin TEXT NOT NULL REFERENCES objects(object_id), position INTEGER NOT NULL CHECK(position>0), UNIQUE(project_id,position) ) STRICT",
    ),
    (
        "table",
        "work_task_sync_evidence_terminals",
        "CREATE TABLE work_task_sync_evidence_terminals ( object_id TEXT PRIMARY KEY REFERENCES objects(object_id), project_id TEXT NOT NULL, host_id TEXT NOT NULL, run_id TEXT NOT NULL, FOREIGN KEY(project_id,host_id,run_id) REFERENCES work_task_sync_evidence_execution_keys(project_id,host_id,run_id) ) STRICT",
    ),
    (
        "table",
        "work_task_sync_evidence_witnesses",
        "CREATE TABLE work_task_sync_evidence_witnesses ( object_id TEXT PRIMARY KEY REFERENCES objects(object_id), object_kind TEXT NOT NULL, project_id TEXT NOT NULL, origin_id TEXT NOT NULL REFERENCES objects(object_id) ) STRICT",
    ),
    (
        "table",
        "work_task_sync_exchange_heads",
        "CREATE TABLE work_task_sync_exchange_heads ( binding_id TEXT PRIMARY KEY REFERENCES objects(object_id), tail_id TEXT NOT NULL REFERENCES objects(object_id), sequence INTEGER NOT NULL CHECK(sequence > 0), pending_prepared_id TEXT REFERENCES objects(object_id), stage TEXT NOT NULL CHECK(stage IN ('settled','prepared','committed','pushing','unknown')), superseded_by TEXT REFERENCES objects(object_id), last_incoming_completed_id TEXT REFERENCES objects(object_id), last_outgoing_completed_id TEXT REFERENCES objects(object_id), last_checkpoint_id TEXT REFERENCES objects(object_id) ) STRICT",
    ),
    (
        "table",
        "work_task_sync_exchange_operations",
        "CREATE TABLE work_task_sync_exchange_operations ( binding_id TEXT NOT NULL REFERENCES objects(object_id), operation TEXT NOT NULL, operation_key TEXT NOT NULL, prepared_id TEXT NOT NULL REFERENCES objects(object_id), latest_event_id TEXT NOT NULL REFERENCES objects(object_id), completed_event_id TEXT REFERENCES objects(object_id), direction TEXT NOT NULL CHECK(direction IN ('incoming','outgoing')), stage TEXT NOT NULL CHECK(stage IN ('settled','prepared','committed','pushing','unknown')), PRIMARY KEY(binding_id,operation), UNIQUE(binding_id,operation_key) ) STRICT",
    ),
    (
        "table",
        "work_task_sync_folder_head_dirty_tasks",
        "CREATE TABLE work_task_sync_folder_head_dirty_tasks ( project_id TEXT NOT NULL, profile_key TEXT NOT NULL, work_id TEXT NOT NULL, PRIMARY KEY(project_id, profile_key, work_id) ) STRICT, WITHOUT ROWID",
    ),
    (
        "table",
        "work_task_sync_folder_head_profiles",
        "CREATE TABLE work_task_sync_folder_head_profiles ( project_id TEXT NOT NULL, profile_key TEXT NOT NULL, record_id TEXT NOT NULL REFERENCES objects(object_id) ON DELETE CASCADE, include_notes INTEGER NOT NULL CHECK(include_notes IN (0, 1)), origin_machine TEXT, cut_position INTEGER NOT NULL, decision_position INTEGER NOT NULL, disk_committed INTEGER NOT NULL CHECK(disk_committed IN (0, 1)), PRIMARY KEY(project_id, profile_key) ) STRICT, WITHOUT ROWID",
    ),
    (
        "table",
        "work_task_sync_folder_heads",
        "CREATE TABLE work_task_sync_folder_heads ( project_id TEXT NOT NULL, profile_key TEXT NOT NULL, record_id TEXT NOT NULL REFERENCES objects(object_id) ON DELETE CASCADE, PRIMARY KEY(project_id, profile_key) ) STRICT, WITHOUT ROWID",
    ),
    (
        "table",
        "work_task_sync_graph_edges",
        "CREATE TABLE work_task_sync_graph_edges ( view_kind TEXT NOT NULL CHECK(view_kind IN ('origin','baseline','source','export')), scope_id TEXT NOT NULL, owner_id TEXT NOT NULL, relation TEXT NOT NULL CHECK(relation IN ('parent','prerequisite','replacement')), target_id TEXT NOT NULL, PRIMARY KEY(view_kind,scope_id,owner_id,relation,target_id), FOREIGN KEY(view_kind,scope_id,owner_id) REFERENCES work_task_sync_graph_nodes(view_kind,scope_id,work_id) ON DELETE CASCADE ) STRICT",
    ),
    (
        "table",
        "work_task_sync_graph_heads",
        "CREATE TABLE work_task_sync_graph_heads ( scope_id TEXT PRIMARY KEY, record_id TEXT NOT NULL REFERENCES objects(object_id) ON DELETE CASCADE, notes_included INTEGER NOT NULL CHECK(notes_included IN (0,1)) ) STRICT",
    ),
    (
        "table",
        "work_task_sync_graph_identity_members",
        "CREATE TABLE work_task_sync_graph_identity_members ( view_kind TEXT NOT NULL CHECK(view_kind IN ('origin','baseline','source','export')), scope_id TEXT NOT NULL, work_id TEXT NOT NULL, family TEXT NOT NULL CHECK(family IN ('note','activity')), machine TEXT NOT NULL, value TEXT NOT NULL, PRIMARY KEY(view_kind,scope_id,work_id,family,machine,value), FOREIGN KEY(view_kind,scope_id,work_id) REFERENCES work_task_sync_graph_nodes(view_kind,scope_id,work_id) ON DELETE CASCADE ) STRICT",
    ),
    (
        "table",
        "work_task_sync_graph_nodes",
        "CREATE TABLE work_task_sync_graph_nodes ( view_kind TEXT NOT NULL CHECK(view_kind IN ('origin','baseline','source','export')), scope_id TEXT NOT NULL, project_id TEXT NOT NULL, work_id TEXT NOT NULL, record_id TEXT NOT NULL, expected_root_id TEXT, notes_included INTEGER NOT NULL CHECK(notes_included IN (0,1)), PRIMARY KEY(view_kind,scope_id,work_id), FOREIGN KEY(record_id,work_id) REFERENCES work_task_sync_document_members(record_id,work_id) ON DELETE CASCADE ) STRICT",
    ),
    (
        "table",
        "work_task_sync_import_heads",
        "CREATE TABLE work_task_sync_import_heads ( project_id TEXT NOT NULL, work_id TEXT NOT NULL REFERENCES work_items(work_id), head_id TEXT NOT NULL REFERENCES objects(object_id), PRIMARY KEY(project_id, work_id) ) STRICT",
    ),
    (
        "table",
        "work_task_sync_last_noted",
        "CREATE TABLE work_task_sync_last_noted ( project_id TEXT NOT NULL, work_id TEXT NOT NULL, record_id TEXT NOT NULL, document BLOB NOT NULL, PRIMARY KEY(project_id, work_id) ) STRICT",
    ),
    (
        "table",
        "work_task_sync_note_first_admissions",
        "CREATE TABLE work_task_sync_note_first_admissions ( project_id TEXT NOT NULL, work_id TEXT NOT NULL, note_id TEXT NOT NULL, record_id TEXT NOT NULL, position INTEGER NOT NULL CHECK(position > 0), note_index INTEGER NOT NULL CHECK(note_index >= 0), note_json BLOB NOT NULL, PRIMARY KEY(project_id, work_id, note_id) ) STRICT",
    ),
    (
        "table",
        "work_task_sync_origin_decisions",
        "CREATE TABLE work_task_sync_origin_decisions ( project_id TEXT NOT NULL, work_id TEXT NOT NULL, decision_id TEXT NOT NULL, record_id TEXT NOT NULL REFERENCES objects(object_id) ON DELETE CASCADE, decision_index INTEGER NOT NULL CHECK(decision_index >= 0), decision_json BLOB NOT NULL, PRIMARY KEY(project_id, work_id, decision_id, record_id) ) STRICT, WITHOUT ROWID",
    ),
    (
        "table",
        "work_task_sync_origin_recovery_bindings",
        "CREATE TABLE work_task_sync_origin_recovery_bindings ( binding_id TEXT PRIMARY KEY REFERENCES objects(object_id), recovery_id TEXT NOT NULL REFERENCES objects(object_id) ) STRICT",
    ),
    (
        "table",
        "work_task_sync_planning_members",
        "CREATE TABLE work_task_sync_planning_members ( project_id TEXT NOT NULL, work_id TEXT NOT NULL, position INTEGER NOT NULL CHECK(position > 0), record_id TEXT NOT NULL REFERENCES objects(object_id), document_json BLOB, include_notes INTEGER NOT NULL CHECK(include_notes IN (0, 1)), PRIMARY KEY(project_id, work_id, position) ) STRICT, WITHOUT ROWID",
    ),
    (
        "table",
        "work_task_sync_producing_origin_heads",
        "CREATE TABLE work_task_sync_producing_origin_heads ( project_id TEXT PRIMARY KEY, origin_id TEXT NOT NULL REFERENCES work_task_sync_producing_origin_members(origin_id) ) STRICT",
    ),
    (
        "table",
        "work_task_sync_producing_origin_members",
        "CREATE TABLE work_task_sync_producing_origin_members ( origin_id TEXT PRIMARY KEY REFERENCES objects(object_id), project_id TEXT NOT NULL, predecessor_id TEXT REFERENCES objects(object_id), operation_id TEXT NOT NULL UNIQUE, feed_position INTEGER NOT NULL CHECK(feed_position > 0) ) STRICT",
    ),
    (
        "table",
        "work_task_sync_reconciliation_active",
        "CREATE TABLE work_task_sync_reconciliation_active ( work_id TEXT PRIMARY KEY REFERENCES work_items(work_id), hold_id TEXT NOT NULL REFERENCES objects(object_id) ) STRICT",
    ),
    (
        "table",
        "work_task_sync_reconciliation_holds",
        "CREATE TABLE work_task_sync_reconciliation_holds ( run_id TEXT PRIMARY KEY REFERENCES work_runs(run_id), hold_id TEXT NOT NULL REFERENCES objects(object_id), resolution_id TEXT REFERENCES objects(object_id) ) STRICT",
    ),
    (
        "table",
        "work_task_sync_shared_disposals",
        "CREATE TABLE work_task_sync_shared_disposals ( project_id TEXT NOT NULL, work_id TEXT NOT NULL, admission_id TEXT NOT NULL, admission_position INTEGER NOT NULL CHECK(admission_position > 0), planning_record_id TEXT NOT NULL, planning_position INTEGER NOT NULL CHECK(planning_position > 0), native_work_revision INTEGER NOT NULL CHECK(native_work_revision > 0), native_disposal_record_id TEXT NOT NULL, native_lifecycle TEXT NOT NULL CHECK(native_lifecycle IN ('cancelled', 'superseded')), native_superseded_by TEXT, lifecycle TEXT NOT NULL CHECK(lifecycle IN ('cancelled', 'superseded')), superseded_by TEXT, disposal_reason TEXT NOT NULL, PRIMARY KEY (project_id, work_id) ) STRICT, WITHOUT ROWID",
    ),
    (
        "table",
        "work_task_sync_shared_identity_members",
        "CREATE TABLE work_task_sync_shared_identity_members ( record_id TEXT NOT NULL, work_id TEXT NOT NULL, family TEXT NOT NULL CHECK(family IN ('note','activity')), machine TEXT NOT NULL, value TEXT NOT NULL, member_path TEXT NOT NULL, PRIMARY KEY(record_id, work_id, family, machine, value), FOREIGN KEY(record_id, work_id) REFERENCES work_task_sync_document_members(record_id, work_id) ON DELETE CASCADE ) STRICT",
    ),
    (
        "table",
        "work_task_sync_source_heads",
        "CREATE TABLE work_task_sync_source_heads ( binding_id TEXT NOT NULL REFERENCES objects(object_id), role TEXT NOT NULL CHECK(role IN ('source','export')), checkpoint_id TEXT NOT NULL REFERENCES objects(object_id), inventory_root TEXT NOT NULL, profile_json BLOB NOT NULL, PRIMARY KEY(binding_id,role) ) STRICT",
    ),
    (
        "table",
        "work_task_sync_withdrawn_notes",
        "CREATE TABLE work_task_sync_withdrawn_notes ( project_id TEXT NOT NULL, work_id TEXT NOT NULL, note_id TEXT NOT NULL, PRIMARY KEY(project_id, work_id, note_id) ) STRICT",
    ),
    (
        "trigger",
        "work_feed_entries_require_work_id",
        "CREATE TRIGGER work_feed_entries_require_work_id BEFORE INSERT ON work_feed_entries WHEN NEW.object_kind = 'work_event' AND NEW.work_id IS NULL BEGIN SELECT RAISE(ABORT, 'work-event feed entry requires work_id'); END",
    ),
    (
        "trigger",
        "work_open_participation_prune_closed",
        "CREATE TRIGGER work_open_participation_prune_closed AFTER UPDATE OF lifecycle ON work_items WHEN NEW.lifecycle != 'open' BEGIN DELETE FROM work_open_participation WHERE work_id = NEW.work_id; END",
    ),
    (
        "trigger",
        "work_reconciliation_active_guard_delete",
        "CREATE TRIGGER work_reconciliation_active_guard_delete BEFORE DELETE ON work_task_sync_reconciliation_active WHEN NOT EXISTS ( SELECT 1 FROM objects event JOIN objects held ON held.object_id=OLD.hold_id WHERE (event.object_kind='work_event' AND json_extract(event.canonical_json,'$.transition.kind')='reconciliation_hold_abandoned' AND json_extract(event.canonical_json,'$.transition.hold')=OLD.hold_id AND json_extract(event.canonical_json,'$.actor')=json_extract(held.canonical_json,'$.actor')) OR (event.object_kind='task_sync_exchange_event' AND json_extract(event.canonical_json,'$.transition.transition')='reconciled_import_applied' AND json_extract(event.canonical_json,'$.binding')=json_extract(held.canonical_json,'$.binding') AND json_extract(event.canonical_json,'$.transition.prepared')=json_extract(held.canonical_json,'$.prepared') AND json_extract(event.canonical_json,'$.transition.receipt.candidate_fingerprint')=json_extract(held.canonical_json,'$.candidate_fingerprint') AND OLD.hold_id IN (SELECT value FROM json_each(event.canonical_json,'$.transition.receipt.holds'))) OR (event.object_kind='task_sync_exchange_event' AND json_extract(event.canonical_json,'$.transition.transition')='planning_successor_applied' AND json_extract(event.canonical_json,'$.binding')=json_extract(held.canonical_json,'$.binding') AND OLD.hold_id IN (SELECT value FROM json_each(event.canonical_json,'$.transition.receipt.holds')) AND EXISTS(SELECT 1 FROM objects preparation WHERE preparation.object_id=json_extract(event.canonical_json,'$.transition.prepared') AND preparation.object_kind='task_sync_exchange_event' AND json_extract(preparation.canonical_json,'$.transition.transition')='planning_successor_prepared' AND json_extract(preparation.canonical_json,'$.binding')=json_extract(held.canonical_json,'$.binding') AND json_extract(preparation.canonical_json,'$.transition.recipe.request.hold')=OLD.hold_id AND json_extract(preparation.canonical_json,'$.transition.recipe.request.original_prepared')=json_extract(held.canonical_json,'$.prepared') AND json_extract(preparation.canonical_json,'$.transition.recipe.request.original_candidate')=json_extract(held.canonical_json,'$.candidate_fingerprint') AND json_extract(preparation.canonical_json,'$.transition.recipe.outcome')=event.object_id)) ) BEGIN SELECT RAISE(ABORT,'active reconciliation membership has no canonical resolution'); END",
    ),
    (
        "trigger",
        "work_reconciliation_active_no_update",
        "CREATE TRIGGER work_reconciliation_active_no_update BEFORE UPDATE ON work_task_sync_reconciliation_active BEGIN SELECT RAISE(ABORT,'active reconciliation membership is immutable'); END",
    ),
    (
        "trigger",
        "work_restored_objects_cov_after_delete",
        "CREATE TRIGGER work_restored_objects_cov_after_delete AFTER DELETE ON objects WHEN EXISTS (SELECT 1 FROM work_restored_binding_state WHERE record_id = OLD.object_id) BEGIN UPDATE work_restored_coverage SET valid_binding_count = MAX(0, valid_binding_count - 1) WHERE work_id = ( SELECT s.work_id FROM work_restored_binding_state AS s WHERE s.record_id = OLD.object_id AND s.is_valid = 1 ); UPDATE work_restored_binding_state SET is_valid = 0 WHERE record_id = OLD.object_id AND is_valid = 1; END",
    ),
    (
        "trigger",
        "work_restored_objects_cov_after_insert",
        "CREATE TRIGGER work_restored_objects_cov_after_insert AFTER INSERT ON objects WHEN EXISTS (SELECT 1 FROM work_restored_binding_state WHERE record_id = NEW.object_id) BEGIN UPDATE work_restored_coverage SET valid_binding_count = valid_binding_count + 1 WHERE work_id = ( SELECT s.work_id FROM work_restored_binding_state AS s JOIN work_items AS wi ON wi.work_id = s.work_id WHERE s.record_id = NEW.object_id AND s.is_valid = 0 AND NEW.object_kind = 'work_restored_record' AND CASE WHEN json_valid(NEW.canonical_json) = 1 AND json_type(NEW.canonical_json, '$.project_id') = 'text' THEN json_extract(NEW.canonical_json, '$.project_id') END = wi.project_id AND CASE WHEN json_valid(NEW.canonical_json) = 1 AND json_type(NEW.canonical_json, '$.work_id') = 'text' THEN json_extract(NEW.canonical_json, '$.work_id') END = s.work_id AND CASE WHEN json_valid(NEW.canonical_json) = 1 AND json_type(NEW.canonical_json, '$.generation_index') = 'integer' AND typeof(json_extract(NEW.canonical_json, '$.generation_index')) = 'integer' THEN json_extract(NEW.canonical_json, '$.generation_index') END = s.generation_index AND CASE WHEN json_valid(NEW.canonical_json) = 1 AND json_type(NEW.canonical_json, '$.item.work_id') = 'text' THEN json_extract(NEW.canonical_json, '$.item.work_id') END = s.work_id ); UPDATE work_restored_binding_state SET is_valid = 1 WHERE record_id = NEW.object_id AND is_valid = 0 AND EXISTS ( SELECT 1 FROM work_items AS wi WHERE wi.work_id = work_restored_binding_state.work_id AND NEW.object_kind = 'work_restored_record' AND CASE WHEN json_valid(NEW.canonical_json) = 1 AND json_type(NEW.canonical_json, '$.project_id') = 'text' THEN json_extract(NEW.canonical_json, '$.project_id') END = wi.project_id AND CASE WHEN json_valid(NEW.canonical_json) = 1 AND json_type(NEW.canonical_json, '$.work_id') = 'text' THEN json_extract(NEW.canonical_json, '$.work_id') END = work_restored_binding_state.work_id AND CASE WHEN json_valid(NEW.canonical_json) = 1 AND json_type(NEW.canonical_json, '$.generation_index') = 'integer' AND typeof(json_extract(NEW.canonical_json, '$.generation_index')) = 'integer' THEN json_extract(NEW.canonical_json, '$.generation_index') END = work_restored_binding_state.generation_index AND CASE WHEN json_valid(NEW.canonical_json) = 1 AND json_type(NEW.canonical_json, '$.item.work_id') = 'text' THEN json_extract(NEW.canonical_json, '$.item.work_id') END = work_restored_binding_state.work_id ); UPDATE work_restored_coverage SET valid_binding_count = MAX(0, valid_binding_count - 1) WHERE work_id = ( SELECT s.work_id FROM work_restored_binding_state AS s WHERE s.record_id = NEW.object_id AND s.is_valid = 1 AND NOT EXISTS ( SELECT 1 FROM work_items AS wi WHERE wi.work_id = s.work_id AND NEW.object_kind = 'work_restored_record' AND CASE WHEN json_valid(NEW.canonical_json) = 1 AND json_type(NEW.canonical_json, '$.project_id') = 'text' THEN json_extract(NEW.canonical_json, '$.project_id') END = wi.project_id AND CASE WHEN json_valid(NEW.canonical_json) = 1 AND json_type(NEW.canonical_json, '$.work_id') = 'text' THEN json_extract(NEW.canonical_json, '$.work_id') END = s.work_id AND CASE WHEN json_valid(NEW.canonical_json) = 1 AND json_type(NEW.canonical_json, '$.generation_index') = 'integer' AND typeof(json_extract(NEW.canonical_json, '$.generation_index')) = 'integer' THEN json_extract(NEW.canonical_json, '$.generation_index') END = s.generation_index AND CASE WHEN json_valid(NEW.canonical_json) = 1 AND json_type(NEW.canonical_json, '$.item.work_id') = 'text' THEN json_extract(NEW.canonical_json, '$.item.work_id') END = s.work_id ) ); UPDATE work_restored_binding_state SET is_valid = 0 WHERE record_id = NEW.object_id AND is_valid = 1 AND NOT EXISTS ( SELECT 1 FROM work_items AS wi WHERE wi.work_id = work_restored_binding_state.work_id AND NEW.object_kind = 'work_restored_record' AND CASE WHEN json_valid(NEW.canonical_json) = 1 AND json_type(NEW.canonical_json, '$.project_id') = 'text' THEN json_extract(NEW.canonical_json, '$.project_id') END = wi.project_id AND CASE WHEN json_valid(NEW.canonical_json) = 1 AND json_type(NEW.canonical_json, '$.work_id') = 'text' THEN json_extract(NEW.canonical_json, '$.work_id') END = work_restored_binding_state.work_id AND CASE WHEN json_valid(NEW.canonical_json) = 1 AND json_type(NEW.canonical_json, '$.generation_index') = 'integer' AND typeof(json_extract(NEW.canonical_json, '$.generation_index')) = 'integer' THEN json_extract(NEW.canonical_json, '$.generation_index') END = work_restored_binding_state.generation_index AND CASE WHEN json_valid(NEW.canonical_json) = 1 AND json_type(NEW.canonical_json, '$.item.work_id') = 'text' THEN json_extract(NEW.canonical_json, '$.item.work_id') END = work_restored_binding_state.work_id ); END",
    ),
    (
        "trigger",
        "work_restored_objects_cov_after_update",
        "CREATE TRIGGER work_restored_objects_cov_after_update AFTER UPDATE OF object_id, object_kind, canonical_json ON objects WHEN EXISTS (SELECT 1 FROM work_restored_binding_state WHERE record_id IN (OLD.object_id, NEW.object_id)) BEGIN UPDATE work_restored_coverage SET valid_binding_count = MAX(0, valid_binding_count - 1) WHERE OLD.object_id != NEW.object_id AND work_id = ( SELECT s.work_id FROM work_restored_binding_state AS s WHERE s.record_id = OLD.object_id AND s.is_valid = 1 ); UPDATE work_restored_binding_state SET is_valid = 0 WHERE OLD.object_id != NEW.object_id AND record_id = OLD.object_id AND is_valid = 1; UPDATE work_restored_coverage SET valid_binding_count = valid_binding_count + 1 WHERE work_id = ( SELECT s.work_id FROM work_restored_binding_state AS s JOIN work_items AS wi ON wi.work_id = s.work_id WHERE s.record_id = NEW.object_id AND s.is_valid = 0 AND NEW.object_kind = 'work_restored_record' AND CASE WHEN json_valid(NEW.canonical_json) = 1 AND json_type(NEW.canonical_json, '$.project_id') = 'text' THEN json_extract(NEW.canonical_json, '$.project_id') END = wi.project_id AND CASE WHEN json_valid(NEW.canonical_json) = 1 AND json_type(NEW.canonical_json, '$.work_id') = 'text' THEN json_extract(NEW.canonical_json, '$.work_id') END = s.work_id AND CASE WHEN json_valid(NEW.canonical_json) = 1 AND json_type(NEW.canonical_json, '$.generation_index') = 'integer' AND typeof(json_extract(NEW.canonical_json, '$.generation_index')) = 'integer' THEN json_extract(NEW.canonical_json, '$.generation_index') END = s.generation_index AND CASE WHEN json_valid(NEW.canonical_json) = 1 AND json_type(NEW.canonical_json, '$.item.work_id') = 'text' THEN json_extract(NEW.canonical_json, '$.item.work_id') END = s.work_id ); UPDATE work_restored_binding_state SET is_valid = 1 WHERE record_id = NEW.object_id AND is_valid = 0 AND EXISTS ( SELECT 1 FROM work_items AS wi WHERE wi.work_id = work_restored_binding_state.work_id AND NEW.object_kind = 'work_restored_record' AND CASE WHEN json_valid(NEW.canonical_json) = 1 AND json_type(NEW.canonical_json, '$.project_id') = 'text' THEN json_extract(NEW.canonical_json, '$.project_id') END = wi.project_id AND CASE WHEN json_valid(NEW.canonical_json) = 1 AND json_type(NEW.canonical_json, '$.work_id') = 'text' THEN json_extract(NEW.canonical_json, '$.work_id') END = work_restored_binding_state.work_id AND CASE WHEN json_valid(NEW.canonical_json) = 1 AND json_type(NEW.canonical_json, '$.generation_index') = 'integer' AND typeof(json_extract(NEW.canonical_json, '$.generation_index')) = 'integer' THEN json_extract(NEW.canonical_json, '$.generation_index') END = work_restored_binding_state.generation_index AND CASE WHEN json_valid(NEW.canonical_json) = 1 AND json_type(NEW.canonical_json, '$.item.work_id') = 'text' THEN json_extract(NEW.canonical_json, '$.item.work_id') END = work_restored_binding_state.work_id ); UPDATE work_restored_coverage SET valid_binding_count = MAX(0, valid_binding_count - 1) WHERE work_id = ( SELECT s.work_id FROM work_restored_binding_state AS s WHERE s.record_id = NEW.object_id AND s.is_valid = 1 AND NOT EXISTS ( SELECT 1 FROM work_items AS wi WHERE wi.work_id = s.work_id AND NEW.object_kind = 'work_restored_record' AND CASE WHEN json_valid(NEW.canonical_json) = 1 AND json_type(NEW.canonical_json, '$.project_id') = 'text' THEN json_extract(NEW.canonical_json, '$.project_id') END = wi.project_id AND CASE WHEN json_valid(NEW.canonical_json) = 1 AND json_type(NEW.canonical_json, '$.work_id') = 'text' THEN json_extract(NEW.canonical_json, '$.work_id') END = s.work_id AND CASE WHEN json_valid(NEW.canonical_json) = 1 AND json_type(NEW.canonical_json, '$.generation_index') = 'integer' AND typeof(json_extract(NEW.canonical_json, '$.generation_index')) = 'integer' THEN json_extract(NEW.canonical_json, '$.generation_index') END = s.generation_index AND CASE WHEN json_valid(NEW.canonical_json) = 1 AND json_type(NEW.canonical_json, '$.item.work_id') = 'text' THEN json_extract(NEW.canonical_json, '$.item.work_id') END = s.work_id ) ); UPDATE work_restored_binding_state SET is_valid = 0 WHERE record_id = NEW.object_id AND is_valid = 1 AND NOT EXISTS ( SELECT 1 FROM work_items AS wi WHERE wi.work_id = work_restored_binding_state.work_id AND NEW.object_kind = 'work_restored_record' AND CASE WHEN json_valid(NEW.canonical_json) = 1 AND json_type(NEW.canonical_json, '$.project_id') = 'text' THEN json_extract(NEW.canonical_json, '$.project_id') END = wi.project_id AND CASE WHEN json_valid(NEW.canonical_json) = 1 AND json_type(NEW.canonical_json, '$.work_id') = 'text' THEN json_extract(NEW.canonical_json, '$.work_id') END = work_restored_binding_state.work_id AND CASE WHEN json_valid(NEW.canonical_json) = 1 AND json_type(NEW.canonical_json, '$.generation_index') = 'integer' AND typeof(json_extract(NEW.canonical_json, '$.generation_index')) = 'integer' THEN json_extract(NEW.canonical_json, '$.generation_index') END = work_restored_binding_state.generation_index AND CASE WHEN json_valid(NEW.canonical_json) = 1 AND json_type(NEW.canonical_json, '$.item.work_id') = 'text' THEN json_extract(NEW.canonical_json, '$.item.work_id') END = work_restored_binding_state.work_id ); END",
    ),
    (
        "trigger",
        "work_restored_records_cov_delete",
        "CREATE TRIGGER work_restored_records_cov_delete AFTER DELETE ON work_restored_records BEGIN UPDATE work_restored_coverage SET row_count = MAX(0, row_count - 1), valid_binding_count = MAX(0, valid_binding_count - ( SELECT is_valid FROM work_restored_binding_state WHERE work_id = OLD.work_id AND generation_index = OLD.generation_index )) WHERE work_id = OLD.work_id AND EXISTS ( SELECT 1 FROM work_restored_binding_state WHERE work_id = OLD.work_id AND generation_index = OLD.generation_index ); DELETE FROM work_restored_binding_state WHERE work_id = OLD.work_id AND generation_index = OLD.generation_index; DELETE FROM work_restored_coverage WHERE work_id = OLD.work_id AND row_count = 0; END",
    ),
    (
        "trigger",
        "work_restored_records_cov_insert",
        "CREATE TRIGGER work_restored_records_cov_insert AFTER INSERT ON work_restored_records BEGIN UPDATE work_restored_coverage SET row_count = MAX(0, row_count - 1), valid_binding_count = MAX(0, valid_binding_count - ( SELECT is_valid FROM work_restored_binding_state WHERE work_id = NEW.work_id AND generation_index = NEW.generation_index )) WHERE work_id = NEW.work_id AND EXISTS ( SELECT 1 FROM work_restored_binding_state WHERE work_id = NEW.work_id AND generation_index = NEW.generation_index ); DELETE FROM work_restored_binding_state WHERE work_id = NEW.work_id AND generation_index = NEW.generation_index; UPDATE work_restored_coverage SET row_count = MAX(0, row_count - 1), valid_binding_count = MAX(0, valid_binding_count - ( SELECT is_valid FROM work_restored_binding_state WHERE record_id = NEW.record_id )) WHERE work_id = ( SELECT work_id FROM work_restored_binding_state WHERE record_id = NEW.record_id ); DELETE FROM work_restored_coverage WHERE row_count = 0 AND work_id = ( SELECT work_id FROM work_restored_binding_state WHERE record_id = NEW.record_id ); DELETE FROM work_restored_binding_state WHERE record_id = NEW.record_id; INSERT INTO work_restored_binding_state(work_id, generation_index, record_id, is_valid) VALUES ( NEW.work_id, NEW.generation_index, NEW.record_id, EXISTS ( SELECT 1 FROM work_items AS wi JOIN objects AS o INDEXED BY objects_work_restored_record_binding ON o.object_id = NEW.record_id AND o.object_kind = 'work_restored_record' AND CASE WHEN json_valid(o.canonical_json) = 1 AND json_type(o.canonical_json, '$.project_id') = 'text' THEN json_extract(o.canonical_json, '$.project_id') END = wi.project_id AND CASE WHEN json_valid(o.canonical_json) = 1 AND json_type(o.canonical_json, '$.work_id') = 'text' THEN json_extract(o.canonical_json, '$.work_id') END = NEW.work_id AND CASE WHEN json_valid(o.canonical_json) = 1 AND json_type(o.canonical_json, '$.generation_index') = 'integer' AND typeof(json_extract(o.canonical_json, '$.generation_index')) = 'integer' THEN json_extract(o.canonical_json, '$.generation_index') END = NEW.generation_index AND CASE WHEN json_valid(o.canonical_json) = 1 AND json_type(o.canonical_json, '$.item.work_id') = 'text' THEN json_extract(o.canonical_json, '$.item.work_id') END = NEW.work_id WHERE wi.work_id = NEW.work_id ) ); INSERT INTO work_restored_coverage(work_id, row_count, valid_binding_count) VALUES ( NEW.work_id, 1, (SELECT is_valid FROM work_restored_binding_state WHERE work_id = NEW.work_id AND generation_index = NEW.generation_index) ) ON CONFLICT(work_id) DO UPDATE SET row_count = row_count + 1, valid_binding_count = valid_binding_count + excluded.valid_binding_count; END",
    ),
    (
        "trigger",
        "work_restored_records_cov_update",
        "CREATE TRIGGER work_restored_records_cov_update AFTER UPDATE OF work_id, generation_index, record_id ON work_restored_records BEGIN UPDATE work_restored_coverage SET row_count = MAX(0, row_count - 1), valid_binding_count = MAX(0, valid_binding_count - ( SELECT is_valid FROM work_restored_binding_state WHERE work_id = OLD.work_id AND generation_index = OLD.generation_index )) WHERE work_id = OLD.work_id AND EXISTS ( SELECT 1 FROM work_restored_binding_state WHERE work_id = OLD.work_id AND generation_index = OLD.generation_index ); DELETE FROM work_restored_binding_state WHERE work_id = OLD.work_id AND generation_index = OLD.generation_index; DELETE FROM work_restored_coverage WHERE work_id = OLD.work_id AND row_count = 0; UPDATE work_restored_coverage SET row_count = MAX(0, row_count - 1), valid_binding_count = MAX(0, valid_binding_count - ( SELECT is_valid FROM work_restored_binding_state WHERE work_id = NEW.work_id AND generation_index = NEW.generation_index )) WHERE work_id = NEW.work_id AND EXISTS ( SELECT 1 FROM work_restored_binding_state WHERE work_id = NEW.work_id AND generation_index = NEW.generation_index ); DELETE FROM work_restored_binding_state WHERE work_id = NEW.work_id AND generation_index = NEW.generation_index; UPDATE work_restored_coverage SET row_count = MAX(0, row_count - 1), valid_binding_count = MAX(0, valid_binding_count - ( SELECT is_valid FROM work_restored_binding_state WHERE record_id = NEW.record_id )) WHERE work_id = ( SELECT work_id FROM work_restored_binding_state WHERE record_id = NEW.record_id ); DELETE FROM work_restored_coverage WHERE row_count = 0 AND work_id = ( SELECT work_id FROM work_restored_binding_state WHERE record_id = NEW.record_id ); DELETE FROM work_restored_binding_state WHERE record_id = NEW.record_id; INSERT INTO work_restored_binding_state(work_id, generation_index, record_id, is_valid) VALUES ( NEW.work_id, NEW.generation_index, NEW.record_id, EXISTS ( SELECT 1 FROM work_items AS wi JOIN objects AS o INDEXED BY objects_work_restored_record_binding ON o.object_id = NEW.record_id AND o.object_kind = 'work_restored_record' AND CASE WHEN json_valid(o.canonical_json) = 1 AND json_type(o.canonical_json, '$.project_id') = 'text' THEN json_extract(o.canonical_json, '$.project_id') END = wi.project_id AND CASE WHEN json_valid(o.canonical_json) = 1 AND json_type(o.canonical_json, '$.work_id') = 'text' THEN json_extract(o.canonical_json, '$.work_id') END = NEW.work_id AND CASE WHEN json_valid(o.canonical_json) = 1 AND json_type(o.canonical_json, '$.generation_index') = 'integer' AND typeof(json_extract(o.canonical_json, '$.generation_index')) = 'integer' THEN json_extract(o.canonical_json, '$.generation_index') END = NEW.generation_index AND CASE WHEN json_valid(o.canonical_json) = 1 AND json_type(o.canonical_json, '$.item.work_id') = 'text' THEN json_extract(o.canonical_json, '$.item.work_id') END = NEW.work_id WHERE wi.work_id = NEW.work_id ) ); INSERT INTO work_restored_coverage(work_id, row_count, valid_binding_count) VALUES ( NEW.work_id, 1, (SELECT is_valid FROM work_restored_binding_state WHERE work_id = NEW.work_id AND generation_index = NEW.generation_index) ) ON CONFLICT(work_id) DO UPDATE SET row_count = row_count + 1, valid_binding_count = valid_binding_count + excluded.valid_binding_count; END",
    ),
];
