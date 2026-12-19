//! Hardened local Git query construction for optional task exchange and diagnostics.

mod delta;
mod evidence;
pub(crate) mod ordinary;
mod path;
mod query;
mod snapshot;

#[cfg(test)]
pub(crate) use delta::take_blob_reads;
#[cfg(test)]
pub(crate) use delta::with_choice_batch_chunk_limit;
pub use delta::{
    ChangedTask, CommitTaskDelta, VerifiedTaskDelta, read_rooted_task_diff, read_task_delta,
    read_tasks_at, read_verified_task_delta,
};
pub(crate) use delta::{
    ChoiceAcceptanceSummary, ImportTaskSelection, ResolutionMergeTasks,
    read_choice_acceptance_batch_until, read_choice_tasks_at, read_import_task_selection,
    read_resolution_merge_tasks, read_resolution_task_proof_at, read_tasks_with_sizes_at,
};
pub(crate) use delta::{
    ExportParentPaths, FolderTaskSelection, GitTaskConflict, TaskLink, TaskLinks, absent_task_ids,
    divergent_memory_retirements, matches_export_commit, memory_fast_forward_retirements,
    memory_merge_local_parent_retirements, memory_publication_retirements, read_folder_task_delta,
    read_legacy_writes, read_unmerged_task_text_in_env, require_immutable_memory_revisions,
    require_sole_parent, task_links, task_merge_delta, task_path, with_task_links,
};
#[cfg(test)]
pub(crate) use evidence::decode_selected_pack;
pub(crate) use evidence::read_selected_evidence_remaining;
pub use evidence::{CommitEvidenceBatch, SelectionMismatch, read_selected_evidence};
pub use path::plain_path;
pub(crate) use path::set_repository_ceiling;
#[cfg(test)]
pub(crate) use query::BEFORE_QUERY;
pub(crate) use query::Failure as QueryFailure;
pub(crate) use query::StderrPolicy as QueryStderrPolicy;
pub(crate) use query::run as query;
pub(crate) use query::run_command as run_query_command;
#[cfg(any(test, debug_assertions))]
pub(crate) use query::run_command_unbounded as run_query_command_unbounded;
pub(crate) use query::run_command_until as run_query_command_until;
pub(crate) use query::run_observed as query_observed;
#[cfg(any(test, debug_assertions))]
pub(crate) use query::stream_command_unbounded as stream_query_command_unbounded;
pub(crate) use query::stream_command_until as stream_query_command_until;
#[cfg(all(test, windows))]
pub(crate) use query::test_clock::PendingQuery;
#[cfg(test)]
pub(crate) use query::wait_until_exit;
pub(crate) use query::{
    MAX_LISTING_BYTES, batch_blobs_observed, batch_path_metadata, ignored_paths,
    run_full_history_until as query_full_history_until,
    run_listing_full_history_until_with_input as query_listing_full_history_until_with_input,
    run_listing_observed as query_listing, stream_full_history_lines_until_with_input,
    stream_full_history_records_until,
};
pub(crate) use snapshot::observe_commit;
pub use snapshot::read_memory_snapshot;
pub(crate) use snapshot::read_memory_snapshot_with_blobs;
pub use snapshot::{CommitObject, CommitTaskSnapshot, read_task_snapshot};
pub(crate) use snapshot::{
    read_folder_snapshot_bounded, read_task_snapshot_bounded, validate_evidence_at,
};

use std::{
    path::Path,
    process::{Command, Stdio},
};

const GIT_HARDENING: &[&str] = &[
    "--no-pager",
    "--no-optional-locks",
    "--no-replace-objects",
    "-c",
    "core.commitGraph=false",
    "-c",
    "fetch.writeCommitGraph=false",
    "-c",
    "maintenance.auto=false",
    "-c",
    "gc.auto=0",
    "-c",
    "core.longpaths=true",
    "-c",
    "core.fsmonitor=",
    "-c",
    "core.hooksPath=",
    "-c",
    "protocol.allow=never",
];

/// Environment that could point git at another repository, object store,
/// shallow file or configuration; cleared so the named repository alone is
/// read. It holds every repository-local variable git names (`git rev-parse
/// --local-env-vars`) except `GIT_GRAFT_FILE`, which [`command`] sets.
const CLEARED_GIT_ENVIRONMENT: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_PREFIX",
    "GIT_INTERNAL_SUPER_PREFIX",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_SHALLOW_FILE",
    "GIT_NO_REPLACE_OBJECTS",
    "GIT_REPLACE_REF_BASE",
    "GIT_NAMESPACE",
    "GIT_CONFIG",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
];

/// Construct a non-interactive local Git query with transport, hooks, monitor,
/// replacement ancestry and repository redirection disabled. The caller bounds
/// execution and admits attributes before commands that compare worktree bytes.
pub fn command(repository: &Path, args: &[&str]) -> Command {
    let mut command = configured_command(repository);
    command.args(["-c", "credential.helper="]).args(args);
    command
}

fn configured_command(repository: &Path) -> Command {
    let mut command = Command::new("git");
    command
        .current_dir(repository)
        .args(GIT_HARDENING)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_ALLOW_PROTOCOL", "")
        // Git reads the null device as an empty graft file on every platform.
        .env("GIT_GRAFT_FILE", "/dev/null")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    for name in CLEARED_GIT_ENVIRONMENT {
        command.env_remove(name);
    }
    set_repository_ceiling(&mut command, repository);
    command
}
