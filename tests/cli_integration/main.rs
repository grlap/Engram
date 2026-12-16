//! Consolidated CLI integration test crate.
//! Consolidates all integration test modules into one binary to avoid 34x
//! redundant compilation/linking and to share one parallel worker pool.

#[path = "common/task_sync_data_worktree.rs"]
mod data_worktree;
#[path = "common/task_sync_opt_in.rs"]
mod task_sync_opt_in;
#[path = "../../src/test_support.rs"]
mod test_support;

mod backup_change_signal_cli;
mod backup_doctor_cli;
mod backup_fetch_cli;
mod backup_push_cli;
mod backup_restore_cli;
mod backup_status_cli;
mod backup_status_receipt_cli;
mod backup_target_cli;
mod backup_visibility_cli;
mod bare_target_cli;
mod cli_terminal_errors;
mod diagnostics_cli;
mod graph_snapshot_cli;
mod input_cli;
mod local_restore_cli;
mod locked_phrase_refusal_cli;
mod mcp_runtime_cli;
mod migration_cli;
mod project_selection_cli;
mod readiness_cli;
mod response_budget_cli;
mod session_id_admission_cli;
mod task_prepare_cli;
mod task_sync_activity_cli;
mod task_sync_audit_cli;
mod task_sync_cli;
mod task_sync_materialize_cli;
mod task_sync_origin_cli;
mod task_sync_refusal_codes;
mod task_sync_settings_cli;
mod task_sync_setup_cli;
mod work_held_cli;
mod work_inspect_cli;
mod work_ls_page_bytes;
mod work_plan_cli;
