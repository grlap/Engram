//! Local basis inspection uses the normal read attribution, without registering a session.

use engram::{LocalWorkService, storage::StoreError};
use std::process::ExitCode;

pub(super) fn print_error(code: &'static str, json: bool) {
    if json {
        println!("{}", serde_json::json!({"error": {"code": code}}));
    } else {
        eprintln!("Cannot inspect the local task-sync basis ({code}).");
    }
}

pub(super) fn run(service: &LocalWorkService, json: bool) -> ExitCode {
    let refuse = |code| {
        print_error(code, json);
        ExitCode::FAILURE
    };
    let report = match service.task_sync_basis(chrono::Utc::now()) {
        Ok(report) => report,
        Err(StoreError::StoreNotInitialized) => return refuse("store_not_initialized"),
        Err(StoreError::InvalidWork(_)) => return refuse("invalid_attribution"),
        Err(_) => return refuse("store_unavailable"),
    };
    let rendered = if json {
        serde_json::to_string(&report)
    } else {
        serde_json::to_string_pretty(&report)
    };
    let Ok(rendered) = rendered else {
        return refuse("report_unavailable");
    };
    println!("{rendered}");
    if report.is_consistent() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
