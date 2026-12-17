//! The remedies of the shared error rendering that name a word's arguments,
//! each written in its CLI and its MCP spelling. The rendering emits the CLI
//! spelling; the agent projection gives an MCP caller the field names.

use crate::argument_names::{ArgumentNames, Twin};
use crate::storage::StoreError;

/// A refused listing continuation.
pub(crate) const CATALOG_CURSOR_REMEDY: Twin = Twin {
    cli: "repeat the listing without --after, then continue from the new token",
    mcp: "repeat the listing without after, then continue from the new token",
};
/// A refused show continuation.
pub(crate) const SHOW_CURSOR_REMEDY: Twin = Twin {
    cli: "repeat show without --after, then continue from the new token",
    mcp: "repeat show without after, then continue from the new token",
};
/// A refused criterion evidence link.
pub(crate) const CRITERION_LINK_REMEDY: Twin = Twin {
    cli: "read show for the current acceptance basis and show --notes --gates for existing current-run evidence; an explicit author link is not verification",
    mcp: "read show for the current acceptance basis and show with notes and gates for existing current-run evidence; an explicit author link is not verification",
};
/// A peer's refused decomposition of work it does not hold.
pub(crate) const PEER_DECOMPOSITION_REMEDY: Twin = Twin {
    cli: "ask the parent holder to add required children or prerequisites; a peer may use add --under REF --optional",
    mcp: "ask the parent holder to add required children or prerequisites; a peer may use add with under and optional",
};
/// A single-ID note lookup that matched a local-only history or execution record.
pub(crate) const LOCAL_HISTORY_RECORD_REMEDY: Twin = Twin {
    cli: "inspect the item's history window with show --history instead of --note",
    mcp: "inspect the item's history window with show and history instead of note",
};
/// A full original ID lookup not present locally on a synced or imported task.
pub(crate) const UNAVAILABLE_REMOTE_RECORD_REMEDY: Twin = Twin {
    cli: "if a shareable decision was added recently, run task-sync sync and retry show --note with the same full id; otherwise inspect the record on the host where it was recorded",
    mcp: "if a shareable decision was added recently, sync the task exchange and retry show with note and the same full id; otherwise inspect the record on the host where it was recorded",
};
/// A full original ID lookup unavailable on a restricted task (surface-neutral, no flag names).
pub(crate) const UNAVAILABLE_RESTRICTED_TASK_REMEDY: &str = "task exchange withholds portable decisions and notes while the task is restricted; inspect the record on the host where it was recorded, or remove the restriction label before sharing a decision";

/// The remedy of a project-memory refusal that names the memory's key, with
/// the `memories` and `remember` arguments spelled as the caller passes them.
pub(crate) fn project_memory_remedy(error: &StoreError, names: ArgumentNames) -> Option<String> {
    let mcp = names == ArgumentNames::Mcp;
    let read = |key: &str| {
        if mcp {
            format!("read memories with query {key} and full")
        } else {
            format!("read memories {key} --full")
        }
    };
    match error {
        StoreError::ProjectMemoryExists(key) => Some(if mcp {
            format!(
                "{}; use remember with key {key} and revise to retain history",
                read(key)
            )
        } else {
            format!(
                "{}; use remember with --key {key} --revise to retain history",
                read(key)
            )
        }),
        StoreError::ProjectMemoryRevisionConflict { key, .. } => {
            Some(format!("{} and reconcile before revising", read(key)))
        }
        StoreError::ProjectMemoryRevisionNotFound { key, .. } => {
            Some(format!("{} for the current version", read(key)))
        }
        _ => None,
    }
}
