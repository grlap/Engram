//! Isolated conflict directory lifecycle and ref-only write-ahead intents with
//! confined no-follow directory handles, pre-CAS commit admission, and
//! zero-auto-delete edit preservation.

use super::task_sync_sync::sync_ref_name;
use crate::{
    ObjectId, ProjectId, WorkId,
    storage::FolderHead,
    task_sync::{
        TaskSyncRefusal,
        data_worktree::{
            CONFLICT_OPEN_EXPANSION_FACTOR, ConfinedDir, IgnorePolicySource, IsolatedMergeEnv,
            RefTxOp, admit_tree_structure_and_bounds_in, atomic_sync_ref_tx_sync,
            build_tree_from_admitted_paths, cas_update_ref, check_added_paths_not_ignored_in,
            check_commit_in, check_ref_at, commit_exists_in, commit_tree_in, delete_ref_in,
            ensure_direct_ref_in, is_ancestor_in, pin_ref_sync, resolve_ref_oid,
            resolve_ref_oid_sync,
        },
        directory,
        evidence::limits as evidence_limits,
        file_lock::HeldLock,
        git::{self, ExportParentPaths, ordinary},
        setup::PrivateDirectory,
    },
};
use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{Read as _, Write as _},
    path::{Path, PathBuf},
};

pub(super) const CONFLICTS_DIR_NAME: &str = ".engram-conflicts";

fn needs_terminal_escape(ch: char) -> bool {
    let mut buf = [0_u8; 4];
    let text: &str = ch.encode_utf8(&mut buf);
    ch.is_whitespace() || crate::terminal_error_command(text) != text
}

/// Render an argument safely for copyable recovery commands:
/// - Keep terminal control, invisible, format, and whitespace characters (such
///   as U+200D or U+00A0, which `terminal_error_line` would otherwise rewrite)
///   out of the rendered text while reconstructing the exact original argument
///   in the host shell (`('' + [char]0x... + ...)` in PowerShell on Windows, or
///   POSIX `$(printf '...\OOO...')` on Unix).
/// - Quote whenever shell metacharacters (such as `$`, leading `@` splatting,
///   quotes, or globs) are present, doubling PowerShell's full set of
///   single-quote delimiters (`'`, U+2018..=U+201B) on Windows.
pub(super) fn format_shell_literal_arg(raw: &str) -> String {
    if !raw.is_empty()
        && !raw.starts_with('@')
        && raw.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'/' | b':' | b'@')
        })
    {
        return raw.to_owned();
    }
    #[cfg(windows)]
    {
        let quote_segment = |segment: &str| -> String {
            let mut quoted = String::with_capacity(segment.len() + 2);
            quoted.push('\'');
            for ch in segment.chars() {
                if matches!(ch, '\'' | '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}') {
                    quoted.push(ch);
                }
                quoted.push(ch);
            }
            quoted.push('\'');
            quoted
        };
        if !raw.chars().any(needs_terminal_escape) {
            return quote_segment(raw);
        }
        let mut parts: Vec<String> = Vec::new();
        let mut plain = String::new();
        for ch in raw.chars() {
            if needs_terminal_escape(ch) {
                if !plain.is_empty() {
                    parts.push(quote_segment(&plain));
                    plain.clear();
                }
                let code = ch as u32;
                if code <= 0xFFFF {
                    parts.push(format!("[char]0x{code:04X}"));
                } else {
                    parts.push(format!("[char]::ConvertFromUtf32(0x{code:X})"));
                }
            } else {
                plain.push(ch);
            }
        }
        if !plain.is_empty() {
            parts.push(quote_segment(&plain));
        }
        if parts.is_empty() {
            "''".to_owned()
        } else {
            // Seed concatenation with `''` so leading `[char]` expressions
            // always perform PowerShell string concatenation rather than
            // numeric addition.
            format!("('' + {})", parts.join(" + "))
        }
    }
    #[cfg(not(windows))]
    {
        if !raw.chars().any(needs_terminal_escape) {
            return format!("'{}'", raw.replace('\'', "'\\''"));
        }
        let mut encoded = String::from("\"$(printf '");
        let mut utf8 = [0_u8; 4];
        for ch in raw.chars() {
            if needs_terminal_escape(ch) || matches!(ch, '\'' | '\\' | '%') {
                for &byte in ch.encode_utf8(&mut utf8).as_bytes() {
                    use std::fmt::Write as _;
                    let _ = write!(encoded, "\\{byte:03o}");
                }
            } else {
                encoded.push(ch);
            }
        }
        encoded.push_str("')\"");
        encoded
    }
}

pub(super) fn format_resolve_conflict_command(
    conflict_id: &str,
    remote: &str,
    branch: &str,
    no_push: bool,
) -> String {
    let mut cmd = format!(
        "engram task-sync sync --resolve-conflict {}",
        format_shell_literal_arg(conflict_id)
    );
    if remote != "origin" {
        cmd.push_str(" --remote ");
        cmd.push_str(&format_shell_literal_arg(remote));
    }
    if branch != "engram-data" {
        cmd.push_str(" --branch ");
        cmd.push_str(&format_shell_literal_arg(branch));
    }
    if no_push {
        cmd.push_str(" --no-push");
    }
    cmd
}

pub(super) fn format_abort_conflict_command(
    conflict_id: &str,
    branch: &str,
    discard_edits: bool,
) -> String {
    let mut cmd = format!(
        "engram task-sync sync --abort-conflict {}",
        format_shell_literal_arg(conflict_id)
    );
    if branch != "engram-data" {
        cmd.push_str(" --branch ");
        cmd.push_str(&format_shell_literal_arg(branch));
    }
    if discard_edits {
        cmd.push_str(" --discard-edits");
    } else {
        cmd.push_str(" --keep-files");
    }
    cmd
}
const CONFLICT_STATE_SCHEMA_VERSION: u32 = 1;
const EXPORT_INTENT_SCHEMA_VERSION: u32 = 1;
const MAX_CONFLICT_OPEN_TEXT_BYTES: u64 =
    directory::MAX_FILE_BYTES * CONFLICT_OPEN_EXPANSION_FACTOR;
const MAX_CONFLICT_DIR_ENTRIES: usize = crate::task_sync::data_worktree::MAX_DATA_TREE_ENTRIES;
const MAX_CONFLICT_DIR_DEPTH: usize = 8;
const MAX_CONFLICT_REMOVE_DEPTH: usize = 16;
/// Derived from `directory::MAX_TASKS` (100k) so a compact `SyncExportIntent`
/// carrying full worst-case `FolderDisk::Written.files`, `exported`, `pending`,
/// `unexported`, `changed_ids`, and `confirming_holds` (~41.5 MiB compact JSON
/// for 100k task updates plus removal-entry headroom) always fits below the
/// shared read/write ceiling.
const MAX_ADMIN_STATE_BYTES: usize = directory::MAX_TASKS * 640 + 2 * 1024 * 1024;
const MAX_STORED_CONFLICT_PATH_SAMPLES: usize = 64;

#[cfg(test)]
type ConflictTestHook = Box<dyn FnOnce() -> Result<()>>;

#[cfg(test)]
thread_local! {
    /// Fires right after durable `fsync` of `planned_merge_oid` and right after
    /// CAS `update-ref` succeeds (before import/cleanup), allowing tests to
    /// inject a simulated crash or post-CAS agent edit deterministically.
    pub(crate) static AFTER_CONFLICT_CAS_BEFORE_CLEANUP: std::cell::Cell<Option<ConflictTestHook>> =
        const { std::cell::Cell::new(None) };

    /// Fires right after ref-only export CAS `update-ref` succeeds and before
    /// SQLite confirmation, allowing tests to simulate a post-CAS export crash.
    pub(crate) static AFTER_EXPORT_CAS_BEFORE_CONFIRM: std::cell::Cell<Option<ConflictTestHook>> =
        const { std::cell::Cell::new(None) };

    /// Fires right after SQLite records the provisional `FolderDisk::Written`
    /// export head and before the confirming import commits, allowing tests to
    /// verify idempotent recovery without `BaselineHeadMoved`.
    pub(crate) static AFTER_EXPORT_CONFIRM_BEFORE_IMPORT: std::cell::Cell<Option<ConflictTestHook>> =
        const { std::cell::Cell::new(None) };

    /// Fires right after `ConflictPhase::Opening` is persisted and the
    /// isolated conflict directory is created, before advancing to `Open`.
    pub(crate) static AFTER_CONFLICT_OPENING_PERSISTED_BEFORE_OPEN:
        std::cell::Cell<Option<ConflictTestHook>> = const { std::cell::Cell::new(None) };

    /// Fires right after the resolved merge commit has been imported and
    /// committed into SQLite, before `remove_conflict_state` deletes the
    /// published conflict record.
    pub(crate) static AFTER_CONFLICT_IMPORT_BEFORE_CLEANUP:
        std::cell::Cell<Option<ConflictTestHook>> = const { std::cell::Cell::new(None) };

    /// Fires in `export_sync_ref` after `plan_sync_ref_export` and
    /// `check_added_paths_not_ignored_in` admit the exact folder paths and
    /// immediately before `build_tree_from_admitted_paths` stages and commits
    /// the private tree, allowing tests to simulate concurrent edits under the
    /// same HEAD during ref-only staging/commit.
    pub(crate) static BEFORE_EXPORT_STAGE: std::cell::Cell<Option<ConflictTestHook>> =
        const { std::cell::Cell::new(None) };

    /// Fires in `export_sync_ref` right before `publish_and_confirm_sync_ref_export_parts`
    /// enters SQLite's `BEGIN IMMEDIATE` transaction, allowing tests to simulate
    /// a concurrent SQLite `FolderHead` advance before CAS.
    pub(crate) static BEFORE_EXPORT_PUBLISH: std::cell::Cell<Option<ConflictTestHook>> =
        const { std::cell::Cell::new(None) };

    /// Fires in `admit_and_publish_merge_commit` right before entering SQLite's
    /// fenced `BEGIN IMMEDIATE` merge-import + CAS transaction, allowing tests
    /// to simulate a concurrent local claim or competing `sync_ref` advance.
    pub(crate) static BEFORE_DIVERGENT_MERGE_ADMIT: std::cell::Cell<Option<ConflictTestHook>> =
        const { std::cell::Cell::new(None) };

    /// Fires in `run_task_sync_commit_from_ref` right after reading the baseline
    /// `FolderHead` and before acquiring SQLite's `BEGIN IMMEDIATE` write lock,
    /// allowing tests to simulate a concurrent `BaselineHeadMoved` race.
    pub(crate) static BEFORE_REF_IMPORT_SQLITE_LOCK: std::cell::Cell<Option<ConflictTestHook>> =
        const { std::cell::Cell::new(None) };

    /// Fires at the entry of `open_isolated_conflict` after merge preparation
    /// queries (`merge-tree` and tree bounds admission) and immediately before
    /// revalidating the live sync ref, pinning, seeding the scratch index, or
    /// creating a conflict checkout.
    pub(crate) static BEFORE_CONFLICT_OPEN: std::cell::Cell<Option<ConflictTestHook>> =
        const { std::cell::Cell::new(None) };

    /// Fires in `open_isolated_conflict` immediately after the awaited pre-open
    /// ignore probe completes and before revalidating `sync_ref` prior to
    /// creating `IsolatedMergeEnv`, pinning `incoming_parent`, or writing the
    /// scratch index and worktree.
    pub(crate) static AFTER_PREOPEN_IGNORE_PROBE_BEFORE_SCRATCH:
        std::cell::Cell<Option<ConflictTestHook>> = const { std::cell::Cell::new(None) };

    /// Fires in `open_isolated_conflict` after the isolated scratch merge and
    /// worktree scan finish and immediately before the final effective-ignore
    /// check, `Opening` persistence, and `.engram-conflicts/<id>/` creation.
    pub(crate) static BEFORE_CONFLICT_MATERIALIZE: std::cell::Cell<Option<ConflictTestHook>> =
        const { std::cell::Cell::new(None) };

    /// Fires in `open_isolated_conflict` right before acquiring the Git-side
    /// expected-ref lock (`HeldSyncRefGuard`) at the durable write boundary
    /// (`.engram-conflicts/` creation and `Opening` state persistence).
    pub(crate) static BEFORE_CONFLICT_PERSIST: std::cell::Cell<Option<ConflictTestHook>> =
        const { std::cell::Cell::new(None) };

    /// Fires in `open_isolated_conflict` immediately after `HeldSyncRefGuard`
    /// has locked and verified `sync_ref` at `local_parent`, allowing tests to
    /// prove Git rejects a concurrent `update-ref` and that post-guard ignore
    /// policy edits are still caught during the durable conflict-opening
    /// transition.
    pub(crate) static AFTER_CONFLICT_REF_GUARD_ACQUIRED: std::cell::Cell<Option<ConflictTestHook>> =
        const { std::cell::Cell::new(None) };

    /// Optional pending gate awaited on the production child-wait path of
    /// `HeldSyncRefGuard::graceful_abort_or_kill` (after closing stdin/stdout
    /// and borrowing `self.child`) so tests can deterministically assert
    /// `Poll::Pending`, cancel the wait mid-flight, and verify `guard` still
    /// owns `self.child` for `Drop` cleanup.
    pub(crate) static PAUSE_REF_GUARD_CLEANUP:
        std::cell::Cell<Option<tokio::sync::oneshot::Receiver<()>>> =
        const { std::cell::Cell::new(None) };

    /// Fires in `adopt_legacy_descendant_commit` and
    /// `migrate_legacy_branch_to_sync_ref` right after SQLite commits a
    /// confirmed legacy `FolderWrite` migration/adoption and immediately before
    /// `recovery.finish` removes the journal, allowing tests to simulate a
    /// post-CAS crash and verify settled-ref recovery on retry.
    pub(crate) static AFTER_LEGACY_MIGRATION_COMMIT_BEFORE_JOURNAL_FINISH:
        std::cell::Cell<Option<ConflictTestHook>> = const { std::cell::Cell::new(None) };

    /// Fires inside `before_commit` of `adopt_legacy_descendant_commit` and
    /// `migrate_legacy_branch_to_sync_ref` immediately after
    /// `atomic_sync_ref_tx_sync` succeeds and before SQLite commits,
    /// forcing SQLite to roll back while `sync_ref` has already settled so
    /// tests can verify post-CAS rollback recovery of a pending `FolderWrite`.
    pub(crate) static AFTER_LEGACY_MIGRATION_CAS_BEFORE_SQLITE_COMMIT:
        std::cell::Cell<Option<ConflictTestHook>> = const { std::cell::Cell::new(None) };
}

/// How `--abort-conflict` handles the isolated conflict directory on disk.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum AbortConflictMode {
    /// Refuse to close without an explicit `--keep-files` or `--discard-edits`
    /// disposition whenever the conflict directory still exists on disk.
    #[default]
    RefuseIfEdited,
    /// Close the conflict record while preserving the directory and all files
    /// on disk untouched.
    KeepFiles,
    /// Explicitly discard the isolated conflict directory through verified
    /// confined directory handles.
    DiscardEdits,
}

/// Optional conflict-management action on `engram task-sync sync`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SyncConflictAction<'a> {
    #[default]
    None,
    Resolve(&'a str),
    Abort {
        id: &'a str,
        mode: AbortConflictMode,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum ConflictPhase {
    Opening,
    Open,
    Publishing,
    PublishedAwaitingImport,
}

/// Durable conflict resume record stored under
/// `<common_git_dir>/engram-task-sync/conflicts/`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct SyncConflictState {
    pub(super) schema_version: u32,
    pub(super) conflict_id: String,
    pub(super) project_id: ProjectId,
    pub(super) remote: String,
    pub(super) branch: String,
    pub(super) no_push: bool,
    pub(super) sync_ref: String,
    pub(super) local_parent: String,
    pub(super) incoming_parent: String,
    pub(super) conflict_worktree: PathBuf,
    pub(super) include_notes: bool,
    pub(super) memory_capable_required: bool,
    pub(super) conflicted_paths: Vec<String>,
    pub(super) conflicted_path_count: usize,
    pub(super) phase: ConflictPhase,
    pub(super) planned_merge_oid: Option<String>,
    pub(super) created_at: DateTime<Utc>,
}

/// Durable write-ahead intent persisted before ordinary ref-only export CAS so
/// any crash across CAS or between SQLite publication and confirming import
/// recovers cleanly without misclassifying this host's own export as a peer
/// overlap or wedging on `BaselineHeadMoved`. Task bodies live in the pinned
/// Git commit (`planned_commit_oid`) and are reconstructed on recovery from
/// `changed_ids` so the intent file stays compact even for large exports.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct SyncExportIntent {
    pub(super) schema_version: u32,
    pub(super) owner: ObjectId,
    pub(super) project_id: ProjectId,
    pub(super) branch: String,
    pub(super) sync_ref: String,
    pub(super) parent_oid: String,
    pub(super) planned_commit_oid: String,
    pub(super) next_head: FolderHead,
    pub(super) task_bytes: u64,
    pub(super) changed_ids: Vec<WorkId>,
    pub(super) include_memories: bool,
    pub(super) confirming_holds: BTreeSet<WorkId>,
}

/// Exclusive per-branch lock for ref-only sync and conflict operations under
/// `<common_git_dir>/engram-task-sync/`.
pub(super) struct SyncLock {
    _lock: HeldLock,
}

fn ensure_confined_child(parent: &PrivateDirectory, name: &str) -> Result<PrivateDirectory> {
    let child_name = Path::new(name);
    match parent.child(child_name) {
        Ok(dir) => Ok(dir),
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound) =>
        {
            match parent.create_child(child_name) {
                Ok(dir) => {
                    sync_private_dir(&dir)?;
                    sync_private_dir(parent)?;
                    Ok(dir)
                }
                Err(create_err)
                    if create_err
                        .downcast_ref::<std::io::Error>()
                        .is_some_and(|io| io.kind() == std::io::ErrorKind::AlreadyExists) =>
                {
                    parent.child(child_name)
                }
                Err(create_err) => Err(create_err),
            }
        }
        Err(error) => Err(error),
    }
}

fn sync_admin_handles(common_git_dir: &Path) -> Result<(PrivateDirectory, PrivateDirectory)> {
    let common_dir = PrivateDirectory::open(common_git_dir)?;
    let admin_dir = ensure_confined_child(&common_dir, "engram-task-sync")?;
    Ok((common_dir, admin_dir))
}

fn exports_dir_handles(
    common_git_dir: &Path,
) -> Result<(PrivateDirectory, PrivateDirectory, PrivateDirectory)> {
    let (common_dir, admin_dir) = sync_admin_handles(common_git_dir)?;
    let exports_dir = ensure_confined_child(&admin_dir, "exports")?;
    Ok((common_dir, admin_dir, exports_dir))
}

fn conflicts_dir_handles(
    common_git_dir: &Path,
) -> Result<(PrivateDirectory, PrivateDirectory, PrivateDirectory)> {
    let (common_dir, admin_dir) = sync_admin_handles(common_git_dir)?;
    let conflicts_dir = ensure_confined_child(&admin_dir, "conflicts")?;
    Ok((common_dir, admin_dir, conflicts_dir))
}

/// Read `<common_git_dir>/shallow` strictly through a confined no-follow
/// directory handle so isolated merge environments inherit the exact same
/// pinned shallow boundary as the main repository.
pub(super) fn read_repo_shallow_bytes(common_git_dir: &Path) -> Result<Option<Vec<u8>>> {
    let common_dir = PrivateDirectory::open(common_git_dir)?;
    common_dir.read(Path::new("shallow"))
}

pub(super) fn sync_admin_dir(common_git_dir: &Path) -> Result<ConfinedDir> {
    let (_, admin_dir) = sync_admin_handles(common_git_dir)?;
    ConfinedDir::new(admin_dir, &common_git_dir.join("engram-task-sync"))
}

fn branch_key(project: &ProjectId, branch: &str) -> String {
    ObjectId::from_canonical_bytes(format!("{}\0{branch}", project.0).as_bytes()).to_string()
}

fn conflict_incoming_pin_prefix(project: &ProjectId, branch: &str) -> String {
    format!("refs/engram/conflicts/{}/", branch_key(project, branch))
}

fn conflict_incoming_pin_ref(project: &ProjectId, branch: &str, conflict_id: &str) -> String {
    format!(
        "{}{conflict_id}/incoming",
        conflict_incoming_pin_prefix(project, branch)
    )
}

fn conflict_planned_pin_ref(project: &ProjectId, branch: &str, conflict_id: &str) -> String {
    format!(
        "{}{conflict_id}/planned",
        conflict_incoming_pin_prefix(project, branch)
    )
}

fn short_branch_key(project: &ProjectId, branch: &str) -> String {
    branch_key(project, branch)[..16].to_owned()
}

pub(super) fn branch_staging_dir(
    common_git_dir: &Path,
    project: &ProjectId,
    branch: &str,
) -> Result<ConfinedDir> {
    let (_, admin_dir) = sync_admin_handles(common_git_dir)?;
    let staging_root = ensure_confined_child(&admin_dir, "s")?;
    let key = short_branch_key(project, branch);
    let staging_dir = ensure_confined_child(&staging_root, &key)?;
    ConfinedDir::new(
        staging_dir,
        &common_git_dir.join("engram-task-sync").join("s").join(key),
    )
}

fn export_planned_pin_ref(project: &ProjectId, branch: &str) -> String {
    format!(
        "refs/engram/exports/{}/planned",
        branch_key(project, branch)
    )
}

/// Pin a planned ref-only export commit before writing the export intent so
/// `git gc` cannot prune the commit if CAS fails ambiguously before recovery.
pub(super) async fn pin_export_planned_commit(
    code_checkout: &Path,
    project: &ProjectId,
    branch: &str,
    commit_oid: &str,
) -> Result<()> {
    let pin = export_planned_pin_ref(project, branch);
    ordinary::checked(
        git::command(
            code_checkout,
            &["update-ref", "--no-deref", &pin, commit_oid],
        ),
        "pin planned sync export commit",
    )
    .await?;
    Ok(())
}

/// Remove the branch's planned export pin ref once the export intent is done.
pub(super) async fn unpin_export_planned_commit(
    code_checkout: &Path,
    project: &ProjectId,
    branch: &str,
) -> Result<()> {
    delete_ref_in(code_checkout, &export_planned_pin_ref(project, branch)).await
}

/// Under the branch's exclusive `SyncLock`, remove any orphaned private staging
/// directories under `<common_git_dir>/engram-task-sync/s/<short_branch_key>/`
/// and any unreferenced conflict/export pin refs not owned by the active
/// conflict record. Never touches `MAIN/.engram-conflicts/` or any other
/// branch's state.
pub(super) async fn sweep_unreferenced_conflict_staging_and_pins(
    code_checkout: &Path,
    common_git_dir: &Path,
    project: &ProjectId,
    branch: &str,
    active_conflict_id: Option<&str>,
    has_export_intent: bool,
) -> Result<()> {
    let (_, admin_dir) = sync_admin_handles(common_git_dir)?;
    if let Ok(staging_root) = admin_dir.child(Path::new("s"))
        && let Ok(staging_handle) =
            staging_root.child(Path::new(&short_branch_key(project, branch)))
    {
        let _ =
            staging_handle.remove_dir_contents(MAX_CONFLICT_REMOVE_DEPTH, MAX_CONFLICT_DIR_ENTRIES);
    }

    let prefix = conflict_incoming_pin_prefix(project, branch);
    let export_pin = (!has_export_intent).then(|| export_planned_pin_ref(project, branch));
    let active_incoming_pin =
        active_conflict_id.map(|id| conflict_incoming_pin_ref(project, branch, id));
    let active_planned_pin =
        active_conflict_id.map(|id| conflict_planned_pin_ref(project, branch, id));
    let mut args = vec!["for-each-ref", "--format=%(refname)", "--", &prefix];
    if let Some(export_ref) = export_pin.as_deref() {
        args.push(export_ref);
    }
    let out = ordinary::run(
        git::command(code_checkout, &args),
        "list branch conflict and export pin refs",
    )
    .await?;
    if out.status.success() {
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            let reference = line.trim();
            if reference.is_empty()
                || active_incoming_pin
                    .as_deref()
                    .is_some_and(|keep| keep == reference)
                || active_planned_pin
                    .as_deref()
                    .is_some_and(|keep| keep == reference)
            {
                continue;
            }
            let _ = delete_ref_in(code_checkout, reference).await;
        }
    }
    Ok(())
}

/// Atomically write `bytes` to `file_name` strictly through retained no-follow
/// `PrivateDirectory` handles (shared size ceiling + temp file + `fsync` +
/// same-directory rename), then durably flush the published entry and its
/// ancestry:
/// - On Unix: flushes `dir` and every known admin ancestor bottom-up via
///   `fsync` on the directory handles.
/// - On Windows: re-opens the renamed target file through the confined handle
///   with write access (without truncating) and calls `FlushFileBuffers`
///   (`sync_file`), flushing the post-rename MFT/directory-index transaction
///   and any newly created parent directory entries in the NTFS journal.
fn write_file_atomic_confined(
    dir: &PrivateDirectory,
    ancestors: &[&PrivateDirectory],
    file_name: &str,
    bytes: &[u8],
) -> Result<()> {
    ensure!(
        bytes.len() <= MAX_ADMIN_STATE_BYTES,
        "persisted task-sync admin record {file_name} ({} bytes) exceeds the {MAX_ADMIN_STATE_BYTES}-byte limit",
        bytes.len()
    );
    let tmp_name = format!("tmp-{}.tmp", uuid::Uuid::new_v4());
    let tmp_path = Path::new(&tmp_name);
    let mut file = dir.open_file(tmp_path, true, true)?;
    if let Err(error) = file
        .write_all(bytes)
        .and_then(|()| crate::durability::sync_file(&file))
    {
        drop(file);
        let _ = dir.dir().remove_file(tmp_path);
        return Err(error).with_context(|| format!("writing temporary file for {file_name}"));
    }
    drop(file);
    if let Err(error) = dir.dir().rename(tmp_path, dir.dir(), Path::new(file_name)) {
        let _ = dir.dir().remove_file(tmp_path);
        return Err(error).with_context(|| format!("persisting {file_name}"));
    }
    #[cfg(windows)]
    {
        let _ = ancestors;
        if !crate::durability::ephemeral_test_io() {
            let published = dir.open_for_sync(Path::new(file_name))?;
            crate::durability::sync_file(&published)?;
        }
    }
    #[cfg(not(windows))]
    {
        sync_private_dir(dir)?;
        for ancestor in ancestors {
            sync_private_dir(ancestor)?;
        }
    }
    Ok(())
}

pub(super) fn acquire_sync_lock(
    common_git_dir: &Path,
    project: &ProjectId,
    branch: &str,
) -> Result<SyncLock> {
    let (_, admin_dir) = sync_admin_handles(common_git_dir)?;
    let lock_name = format!("sync-{}.lock", branch_key(project, branch));
    let file = admin_dir.open_lock_file(Path::new(&lock_name))?;
    let lock = HeldLock::try_acquire(file).map_err(|error| match error {
        std::fs::TryLockError::WouldBlock => crate::task_sync::TaskSyncRefusal::FolderBusy
            .invalid(
                "another task-sync operation is running for this project and branch; retry when it finishes",
            )
            .into(),
        std::fs::TryLockError::Error(io) => {
            anyhow::Error::from(io).context("locking the project task-sync admin state")
        }
    })?;
    Ok(SyncLock { _lock: lock })
}

fn branch_state_file_name(project: &ProjectId, branch: &str) -> String {
    format!("{}.json", branch_key(project, branch))
}

pub(super) fn export_intent_path(
    common_git_dir: &Path,
    project: &ProjectId,
    branch: &str,
) -> Result<PathBuf> {
    let _ = exports_dir_handles(common_git_dir)?;
    Ok(common_git_dir
        .join("engram-task-sync")
        .join("exports")
        .join(branch_state_file_name(project, branch)))
}

pub(super) fn has_export_intent(
    common_git_dir: &Path,
    project: &ProjectId,
    branch: &str,
) -> Result<bool> {
    let (_, _, exports_dir) = exports_dir_handles(common_git_dir)?;
    Ok(exports_dir
        .dir()
        .try_exists(Path::new(&branch_state_file_name(project, branch)))?)
}

pub(super) fn save_export_intent_atomic(
    common_git_dir: &Path,
    intent: &SyncExportIntent,
) -> Result<()> {
    let (common_dir, admin_dir, exports_dir) = exports_dir_handles(common_git_dir)?;
    let file_name = branch_state_file_name(&intent.project_id, &intent.branch);
    let bytes = serde_json::to_vec(intent)?;
    write_file_atomic_confined(&exports_dir, &[&admin_dir, &common_dir], &file_name, &bytes)
}

pub(super) fn load_export_intent(
    common_git_dir: &Path,
    project: &ProjectId,
    branch: &str,
) -> Result<Option<SyncExportIntent>> {
    let (_, _, exports_dir) = exports_dir_handles(common_git_dir)?;
    let file_name = branch_state_file_name(project, branch);
    let display_path = common_git_dir
        .join("engram-task-sync")
        .join("exports")
        .join(&file_name);
    let Some(bytes) = exports_dir
        .read_bounded_up_to(Path::new(&file_name), MAX_ADMIN_STATE_BYTES)
        .with_context(|| {
            format!(
                "reading export intent {} (inspect or remove it if corrupted before retrying)",
                display_path.display()
            )
        })?
    else {
        return Ok(None);
    };
    let intent: SyncExportIntent = serde_json::from_slice(&bytes)
        .with_context(|| format!("parsing export intent {}", display_path.display()))?;
    ensure!(
        intent.schema_version == EXPORT_INTENT_SCHEMA_VERSION,
        "unsupported export intent schema version {}",
        intent.schema_version
    );
    ensure!(
        intent.project_id == *project
            && intent.branch == branch
            && intent.sync_ref == sync_ref_name(branch),
        "export intent {} does not match project {} and branch {branch}",
        display_path.display(),
        project.0
    );
    Ok(Some(intent))
}

pub(super) fn remove_export_intent(
    common_git_dir: &Path,
    project: &ProjectId,
    branch: &str,
) -> Result<()> {
    let (common_dir, admin_dir, exports_dir) = exports_dir_handles(common_git_dir)?;
    let file_name = branch_state_file_name(project, branch);
    match exports_dir.dir().remove_file(Path::new(&file_name)) {
        Ok(()) => {
            // Best-effort post-unlink directory flushes, matching
            // `remove_conflict_state`: once the intent file is unlinked,
            // do not fail a completed sync on a directory fsync error.
            let _ = sync_private_dir(&exports_dir);
            let _ = sync_private_dir(&admin_dir);
            let _ = sync_private_dir(&common_dir);
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

pub(super) fn load_conflict_state(
    code_checkout: &Path,
    common_git_dir: &Path,
    project: &ProjectId,
    branch: &str,
) -> Result<Option<SyncConflictState>> {
    let (_, _, conflicts_dir) = conflicts_dir_handles(common_git_dir)?;
    let file_name = branch_state_file_name(project, branch);
    let display_path = common_git_dir
        .join("engram-task-sync")
        .join("conflicts")
        .join(&file_name);
    let Some(bytes) = conflicts_dir
        .read_bounded_up_to(Path::new(&file_name), MAX_ADMIN_STATE_BYTES)
        .with_context(|| {
            format!(
                "reading conflict state {} (inspect or remove it if corrupted before retrying)",
                display_path.display()
            )
        })?
    else {
        return Ok(None);
    };
    let state: SyncConflictState = serde_json::from_slice(&bytes)
        .with_context(|| format!("parsing conflict state {}", display_path.display()))?;
    ensure!(
        state.schema_version == CONFLICT_STATE_SCHEMA_VERSION,
        "unsupported conflict state schema version {}",
        state.schema_version
    );
    ensure!(
        state.project_id == *project
            && state.branch == branch
            && state.sync_ref == sync_ref_name(branch),
        "conflict state {} does not match project {} and branch {branch}",
        display_path.display(),
        project.0
    );
    let parsed_id = uuid::Uuid::parse_str(&state.conflict_id)
        .with_context(|| format!("invalid conflict id in {}", display_path.display()))?;
    let expected_worktree = code_checkout
        .join(CONFLICTS_DIR_NAME)
        .join(parsed_id.to_string());
    ensure!(
        state.conflict_worktree == expected_worktree,
        "conflict state worktree {} does not match expected isolated directory {}",
        state.conflict_worktree.display(),
        expected_worktree.display()
    );
    Ok(Some(state))
}

pub(super) fn save_conflict_state_atomic(
    common_git_dir: &Path,
    state: &SyncConflictState,
) -> Result<()> {
    let (common_dir, admin_dir, conflicts_dir) = conflicts_dir_handles(common_git_dir)?;
    let file_name = branch_state_file_name(&state.project_id, &state.branch);
    let bytes = serde_json::to_vec_pretty(state)?;
    write_file_atomic_confined(
        &conflicts_dir,
        &[&admin_dir, &common_dir],
        &file_name,
        &bytes,
    )
}

pub(super) fn remove_conflict_state(
    common_git_dir: &Path,
    project: &ProjectId,
    branch: &str,
) -> Result<()> {
    let (common_dir, admin_dir, conflicts_dir) = conflicts_dir_handles(common_git_dir)?;
    let file_name = branch_state_file_name(project, branch);
    match conflicts_dir.dir().remove_file(Path::new(&file_name)) {
        Ok(()) => {
            // Once unlink succeeds, the durable record is removed; flush
            // parent directories best-effort so a post-unlink flush failure
            // never reports an error after the binding is already gone.
            let _ = sync_private_dir(&conflicts_dir);
            let _ = sync_private_dir(&admin_dir);
            let _ = sync_private_dir(&common_dir);
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// Durable recovery marker written before a legacy migration or descendant
/// adoption that confirms a pending `FolderWrite` journal. Bound to the
/// original journal's `journal_owner`, `recorded_head_id`, and `journal_parent`
/// so a replacement manual export in the same slot is preserved for normal
/// adoption rather than misclassified as the interrupted migration's journal.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct SyncLegacyJournalMarker {
    pub(super) schema_version: u32,
    pub(super) project_id: ProjectId,
    pub(super) branch: String,
    pub(super) candidate_commit: String,
    pub(super) include_notes: bool,
    pub(super) include_memories: bool,
    pub(super) journal_owner: ObjectId,
    pub(super) recorded_head_id: ObjectId,
    pub(super) journal_parent: Option<directory::ExportParent>,
}

fn legacy_journal_marker_file_name(project: &ProjectId, branch: &str) -> String {
    format!("legacy-journal-{}.json", branch_key(project, branch))
}

pub(super) fn legacy_journal_marker_path(
    common_git_dir: &Path,
    project: &ProjectId,
    branch: &str,
) -> Result<PathBuf> {
    let _ = exports_dir_handles(common_git_dir)?;
    Ok(common_git_dir
        .join("engram-task-sync")
        .join("exports")
        .join(legacy_journal_marker_file_name(project, branch)))
}

pub(super) fn load_legacy_journal_marker(
    common_git_dir: &Path,
    project: &ProjectId,
    branch: &str,
) -> Result<Option<SyncLegacyJournalMarker>> {
    let (_, _, exports_dir) = exports_dir_handles(common_git_dir)?;
    let file_name = legacy_journal_marker_file_name(project, branch);
    let display_path = common_git_dir
        .join("engram-task-sync")
        .join("exports")
        .join(&file_name);
    let Some(bytes) = exports_dir
        .read_bounded_up_to(Path::new(&file_name), MAX_ADMIN_STATE_BYTES)
        .with_context(|| {
            format!(
                "reading legacy journal recovery marker {}",
                display_path.display()
            )
        })?
    else {
        return Ok(None);
    };
    let marker: SyncLegacyJournalMarker = serde_json::from_slice(&bytes).with_context(|| {
        format!(
            "parsing legacy journal recovery marker {}",
            display_path.display()
        )
    })?;
    ensure!(
        marker.schema_version == EXPORT_INTENT_SCHEMA_VERSION,
        "unsupported legacy journal recovery marker schema version {}",
        marker.schema_version
    );
    ensure!(
        marker.project_id == *project && marker.branch == branch,
        "legacy journal recovery marker {} does not match project {} and branch {branch}",
        display_path.display(),
        project.0
    );
    Ok(Some(marker))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn save_legacy_journal_marker_atomic(
    common_git_dir: &Path,
    project: &ProjectId,
    branch: &str,
    candidate_commit: &str,
    include_notes: bool,
    include_memories: bool,
    journal_owner: ObjectId,
    recorded_head_id: ObjectId,
    journal_parent: Option<directory::ExportParent>,
) -> Result<()> {
    let (common_dir, admin_dir, exports_dir) = exports_dir_handles(common_git_dir)?;
    let marker = SyncLegacyJournalMarker {
        schema_version: EXPORT_INTENT_SCHEMA_VERSION,
        project_id: project.clone(),
        branch: branch.to_owned(),
        candidate_commit: candidate_commit.to_owned(),
        include_notes,
        include_memories,
        journal_owner,
        recorded_head_id,
        journal_parent,
    };
    let file_name = legacy_journal_marker_file_name(project, branch);
    let bytes = serde_json::to_vec(&marker)?;
    write_file_atomic_confined(&exports_dir, &[&admin_dir, &common_dir], &file_name, &bytes)
}

pub(super) fn remove_legacy_journal_marker(
    common_git_dir: &Path,
    project: &ProjectId,
    branch: &str,
) -> Result<()> {
    let (common_dir, admin_dir, exports_dir) = exports_dir_handles(common_git_dir)?;
    let file_name = legacy_journal_marker_file_name(project, branch);
    match exports_dir.dir().remove_file(Path::new(&file_name)) {
        Ok(()) => {
            let _ = sync_private_dir(&exports_dir);
            let _ = sync_private_dir(&admin_dir);
            let _ = sync_private_dir(&common_dir);
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// Holds a live, platform-confined Git ref lock on `sync_ref` verified at exact
/// `expected_oid` via `git update-ref --stdin -z` (`start` / `verify` /
/// `prepare`), configured with `core.filesRefLockTimeout=0`,
/// `core.packedRefsTimeout=0`, and `reftable.lockTimeout=0` so this guard's
/// own lock acquisition fails immediately on both files and reftable backends
/// instead of hanging. Prevents any external `git update-ref` from advancing
/// `sync_ref` across the durable conflict-opening transition. Note: on
/// reftable repositories Git locks the repository ref stack for this short
/// window (covering ignore probes, root setup, `Opening` state persistence,
/// and `<conflict_id>/` creation), delaying or refusing concurrent user ref
/// writes according to the writer's own lock-timeout settings until the guard
/// releases; Engram performs no ref writes inside the window.
///
/// Call `release().await` to verify lock-holder liveness and abort cleanly. If
/// the guard is dropped on future cancellation or panic without `release()`,
/// `Drop` closes stdin first (sending EOF so Git aborts the prepared
/// transaction and unlinks its lock cleanly) and gives Git a short bounded
/// window (`GRACEFUL_EOF_TIMEOUT`, chosen short because synchronous `Drop`
/// runs on the dropping thread) before escalating to forced termination.
pub(super) struct HeldSyncRefGuard {
    stdin: Option<tokio::process::ChildStdin>,
    stdout: Option<tokio::io::BufReader<tokio::process::ChildStdout>>,
    child: Option<Box<dyn process_wrap::tokio::ChildWrapper>>,
    files_lock_hint: String,
    reftable_lock_hint: String,
}

impl HeldSyncRefGuard {
    const GRACEFUL_EOF_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);
    const FORCED_REAP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

    pub(super) async fn acquire(
        code_checkout: &Path,
        common_git_dir: &Path,
        sync_ref: &str,
        expected_oid: &str,
    ) -> Result<Self> {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        const MAX_HANDSHAKE_LINES: usize = 16;

        ensure!(
            !sync_ref.contains('\0')
                && !sync_ref.contains('\n')
                && !expected_oid.contains('\0')
                && !expected_oid.contains('\n'),
            "invalid ref name or OID for Git ref lock guard"
        );
        let mut files_lock_os = sync_ref
            .split('/')
            .fold(common_git_dir.to_path_buf(), |path, segment| {
                path.join(segment)
            })
            .into_os_string();
        files_lock_os.push(".lock");
        let files_lock_hint = PathBuf::from(files_lock_os).display().to_string();
        let reftable_lock_hint = common_git_dir
            .join("reftable")
            .join("tables.list.lock")
            .display()
            .to_string();
        let started = std::time::Instant::now();
        let command = git::command(
            code_checkout,
            &[
                "-c",
                "core.filesRefLockTimeout=0",
                "-c",
                "core.packedRefsTimeout=0",
                "-c",
                "reftable.lockTimeout=0",
                "update-ref",
                "--no-deref",
                "--stdin",
                "-z",
            ],
        );
        let _warning = crate::operation_time::Warning::start("task-sync Git ref guard");
        let mut command = ordinary::wrap_local_command(
            command,
            true,
            Some(crate::operation_time::MINIMUM.saturating_sub(started.elapsed())),
        )
        .await;
        if crate::operation_time::MINIMUM
            .saturating_sub(started.elapsed())
            .is_zero()
        {
            bail!(
                "timed out after 60 seconds acquiring Git expected-ref lock on {sync_ref}; inspect ref locks and retry"
            );
        }
        let child = command
            .spawn()
            .context("spawning Git expected-ref lock transaction")?;
        let mut guard = Self {
            stdin: None,
            stdout: None,
            child: Some(child),
            files_lock_hint,
            reftable_lock_hint,
        };
        let mut stdin = guard
            .child
            .as_mut()
            .expect("guard owns child")
            .stdin()
            .take()
            .context("capturing Git ref-lock transaction stdin")?;
        let stdout = guard
            .child
            .as_mut()
            .expect("guard owns child")
            .stdout()
            .take()
            .context("capturing Git ref-lock transaction stdout")?;

        let payload = format!("start\0verify {sync_ref}\0{expected_oid}\0prepare\0");
        let mut reader = BufReader::new(stdout);
        let handshake = async {
            stdin.write_all(payload.as_bytes()).await?;
            stdin.flush().await?;
            let mut line = String::new();
            for _ in 0..MAX_HANDSHAKE_LINES {
                line.clear();
                let n = reader.read_line(&mut line).await?;
                if n == 0 {
                    return Ok::<bool, anyhow::Error>(false);
                }
                if line.trim_end_matches(['\r', '\n']) == "prepare: ok" {
                    return Ok(true);
                }
            }
            bail!("Git expected-ref lock transaction produced unexpected handshake output");
        };

        let remaining = crate::operation_time::MINIMUM.saturating_sub(started.elapsed());
        let prepared = match tokio::time::timeout(remaining, handshake).await {
            Ok(Ok(prepared)) => prepared,
            Ok(Err(error)) => {
                drop(stdin);
                drop(reader);
                let clean = guard.graceful_abort_or_kill(started).await;
                let recovery = guard.recovery_suffix(clean);
                return Err(error).with_context(|| {
                    format!(
                        "sync branch moved or is locked by another Git operation before persisting conflict checkout{recovery}"
                    )
                });
            }
            Err(_) => {
                drop(stdin);
                drop(reader);
                let clean = guard.graceful_abort_or_kill(started).await;
                let recovery = guard.recovery_suffix(clean);
                bail!(
                    "Git expected-ref lock transaction exceeded 60 seconds; inspect the data branch before retrying{recovery}"
                );
            }
        };

        if !prepared {
            drop(stdin);
            drop(reader);
            let status = guard.wait_and_disarm(started).await?;
            let recovery = guard.recovery_suffix(Self::exited_normally_with_code(status));
            bail!(
                "sync branch moved or is locked by another Git operation before persisting conflict checkout (Git ref-lock verify exited with {status}){recovery}"
            );
        }

        guard.stdin = Some(stdin);
        guard.stdout = Some(reader);
        // Verify directness while holding the `--no-deref` ref lock on
        // `sync_ref` so a concurrent replacement of `sync_ref` with a symref
        // pointing to a branch at `expected_oid` is refused before conflict
        // root creation or `Opening` persistence without locking the referent.
        if let Err(direct_err) = ensure_direct_ref_in(code_checkout, sync_ref).await {
            if let Err(release_err) = guard.release().await {
                return Err(direct_err.context(format!(
                    "sync reference directness check failed and Git expected-ref lock cleanup also reported: {release_err:#}"
                )));
            }
            return Err(direct_err);
        }
        Ok(guard)
    }

    fn exited_normally_with_code(status: std::process::ExitStatus) -> bool {
        // On Unix, any `Some(_)` code indicates a normal exit/die (where Git's
        // exit handler removes its lockfiles) rather than a signal kill (`None`).
        // On Windows, external `TerminateProcess` callers can supply small codes
        // like `1`, so treat only `0` (clean abort) and `128` (Git `die()`) as
        // confirmed normal cleanup and surface lock-recovery paths otherwise.
        #[cfg(unix)]
        {
            status.code().is_some()
        }
        #[cfg(windows)]
        {
            matches!(status.code(), Some(0 | 128))
        }
    }

    pub(super) fn is_active(&self) -> bool {
        self.child.is_some()
    }

    fn recovery_suffix(&self, clean_exit: bool) -> String {
        if clean_exit {
            String::new()
        } else {
            format!(
                "; lock cleanup could not be confirmed—after verifying no Git process is running, check for and remove any stale lock file at {} (files backend) or {} (reftable backend)",
                crate::terminal_error_command(&self.files_lock_hint),
                crate::terminal_error_command(&self.reftable_lock_hint),
            )
        }
    }

    fn assert_alive(&mut self) -> Result<()> {
        let child = self
            .child
            .as_mut()
            .context("Git expected-ref lock guard is no longer active")?;
        if let Some(status) = child.inner_mut().try_wait()? {
            self.stdin = None;
            self.stdout = None;
            self.child = None;
            let recovery = self.recovery_suffix(Self::exited_normally_with_code(status));
            bail!(
                "Git expected-ref lock transaction exited prematurely before persisting conflict checkout ({status}){recovery}"
            );
        }
        Ok(())
    }

    async fn release(mut self) -> Result<()> {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

        const MAX_ABORT_LINES: usize = 8;

        self.assert_alive()?;
        let started = std::time::Instant::now();
        let mut stdin = self
            .stdin
            .take()
            .context("Git expected-ref lock guard missing stdin")?;
        let mut reader = self
            .stdout
            .take()
            .context("Git expected-ref lock guard missing stdout")?;
        let abort_step = async {
            stdin.write_all(b"abort\0").await?;
            stdin.flush().await?;
            stdin.shutdown().await?;
            drop(stdin);
            let mut line = String::new();
            for _ in 0..MAX_ABORT_LINES {
                line.clear();
                let n = reader.read_line(&mut line).await?;
                if n == 0 {
                    bail!("Git expected-ref lock transaction closed before acknowledging abort");
                }
                if line.trim_end_matches(['\r', '\n']) == "abort: ok" {
                    return Ok::<(), anyhow::Error>(());
                }
            }
            bail!("Git expected-ref lock transaction produced unexpected abort output");
        };
        let remaining = crate::operation_time::MINIMUM.saturating_sub(started.elapsed());
        match tokio::time::timeout(remaining, abort_step).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                drop(reader);
                let clean = self.graceful_abort_or_kill(started).await;
                let recovery = self.recovery_suffix(clean);
                return Err(error)
                    .with_context(|| format!("aborting Git expected-ref lock{recovery}"));
            }
            Err(_) => {
                drop(reader);
                let clean = self.graceful_abort_or_kill(started).await;
                let recovery = self.recovery_suffix(clean);
                bail!("Git expected-ref lock abort exceeded 60 seconds{recovery}");
            }
        }
        drop(reader);
        let status = self.wait_and_disarm(started).await?;
        ensure!(
            status.success(),
            "Git expected-ref lock transaction abort exited with {status}"
        );
        Ok(())
    }

    async fn wait_and_disarm(
        &mut self,
        started: std::time::Instant,
    ) -> Result<std::process::ExitStatus> {
        let Some(child) = self.child.as_mut() else {
            bail!("Git expected-ref lock child already reaped");
        };
        let remaining = crate::operation_time::MINIMUM.saturating_sub(started.elapsed());
        match tokio::time::timeout(remaining, child.inner_mut().wait()).await {
            Ok(Ok(status)) => {
                self.child = None;
                Ok(status)
            }
            Ok(Err(error)) => {
                let clean = self.graceful_abort_or_kill(started).await;
                let recovery = self.recovery_suffix(clean);
                Err(anyhow::Error::from(error)
                    .context(format!("waiting for Git expected-ref lock exit{recovery}")))
            }
            Err(_) => {
                let clean = self.graceful_abort_or_kill(started).await;
                let recovery = self.recovery_suffix(clean);
                bail!("Git expected-ref lock transaction wait exceeded 60 seconds{recovery}");
            }
        }
    }

    /// Close stdin/stdout first and wait for Git to exit on EOF (aborting the
    /// prepared transaction and unlinking its lock cleanly) before escalating
    /// to forced termination. Keeps `self.child` owned by `self` across every
    /// `.await` so cancellation during this helper still runs
    /// `HeldSyncRefGuard::drop`. Returns `true` only when Git exited normally
    /// with an ordinary exit code (0..=255, where Git's own exit/die path
    /// removes its lockfiles); returns `false` on abnormal termination or
    /// forced kill so callers surface backend lock-recovery guidance.
    pub(super) async fn graceful_abort_or_kill(&mut self, started: std::time::Instant) -> bool {
        self.stdin = None;
        self.stdout = None;
        let Some(child) = self.child.as_mut() else {
            return true;
        };
        let remaining = crate::operation_time::MINIMUM
            .saturating_sub(started.elapsed())
            .max(Self::GRACEFUL_EOF_TIMEOUT);
        #[cfg(test)]
        let wait_fut = async {
            if let Some(gate) = PAUSE_REF_GUARD_CLEANUP.with(std::cell::Cell::take) {
                let _ = gate.await;
            }
            child.inner_mut().wait().await
        };
        #[cfg(not(test))]
        let wait_fut = child.inner_mut().wait();
        if let Ok(Ok(status)) = tokio::time::timeout(remaining, wait_fut).await {
            self.child = None;
            return Self::exited_normally_with_code(status);
        }
        let _ = child.start_kill();
        if let Ok(Ok(_)) =
            tokio::time::timeout(Self::FORCED_REAP_TIMEOUT, child.inner_mut().wait()).await
        {
            self.child = None;
        }
        false
    }
}

impl Drop for HeldSyncRefGuard {
    fn drop(&mut self) {
        // Close stdin/stdout first so Git receives EOF and aborts its prepared
        // transaction, unlinking its lock cleanly (typically ~2-5ms) before
        // any forced kill can strand the lock file. Because synchronous `Drop`
        // runs on the dropping thread, use a short bounded `GRACEFUL_EOF_TIMEOUT`
        // here (async cleanup paths use the full `operation_time::MINIMUM` budget).
        self.stdin = None;
        self.stdout = None;
        if let Some(mut child) = self.child.take() {
            let deadline = std::time::Instant::now() + Self::GRACEFUL_EOF_TIMEOUT;
            let mut exited = false;
            loop {
                match child.inner_mut().try_wait() {
                    Ok(Some(_)) | Err(_) => {
                        exited = true;
                        break;
                    }
                    Ok(None) => {
                        if std::time::Instant::now() >= deadline {
                            break;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(2));
                    }
                }
            }
            if !exited {
                let _ = child.start_kill();
                let kill_deadline =
                    std::time::Instant::now() + std::time::Duration::from_millis(250);
                while std::time::Instant::now() < kill_deadline {
                    if matches!(child.inner_mut().try_wait(), Ok(Some(_)) | Err(_)) {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
            }
        }
    }
}

struct ScopedExcludeProbe<'a> {
    parent: &'a ConfinedDir,
    name: String,
    path: PathBuf,
    expected: Vec<u8>,
    dev: u64,
    ino: u64,
    verified_owned: bool,
    file: Option<cap_std::fs::File>,
}

impl<'a> ScopedExcludeProbe<'a> {
    fn create(parent: &'a ConfinedDir) -> Result<Self> {
        use cap_fs_ext::MetadataExt;
        parent.verify_identity()?;
        let name = format!("exclude-probe-{}.tmp", uuid::Uuid::new_v4());
        let path = git::plain_path(&parent.path.join(&name))
            .context("confined conflict exclude probe path is unsupported by Git")?;
        let expected = format!("/{CONFLICTS_DIR_NAME}/\n").into_bytes();
        let std_file = parent.handle.open_file(Path::new(&name), true, true)?;
        let cap_file = cap_std::fs::File::from_std(std_file);
        // Capture `(dev, ino)` BEFORE writing so any write error goes through
        // `Drop`'s ownership-verified cleanup, and if `metadata()` itself fails
        // we retain the scratch entry for the next sync sweep rather than
        // unlinking by name without file identity.
        let meta = cap_file.metadata()?;
        let mut probe = Self {
            parent,
            name,
            path,
            expected: expected.clone(),
            dev: meta.dev(),
            ino: meta.ino(),
            verified_owned: true,
            file: Some(cap_file),
        };
        probe
            .file
            .as_mut()
            .expect("probe owns open file")
            .write_all(&expected)?;
        probe.verify_unchanged()?;
        Ok(probe)
    }

    fn verify_unchanged(&mut self) -> Result<()> {
        use cap_fs_ext::MetadataExt;
        use std::io::Read;
        if let Err(error) = self.parent.verify_identity() {
            self.verified_owned = false;
            return Err(error);
        }
        let observed = match self
            .parent
            .handle
            .open_file(Path::new(&self.name), false, false)
        {
            Ok(file) => cap_std::fs::File::from_std(file),
            Err(error) => {
                self.verified_owned = false;
                return Err(error);
            }
        };
        let meta = match observed.metadata() {
            Ok(meta) => meta,
            Err(error) => {
                self.verified_owned = false;
                return Err(error.into());
            }
        };
        if meta.dev() != self.dev || meta.ino() != self.ino {
            self.verified_owned = false;
            bail!(
                "confined conflict exclude probe {} changed file identity during Git check-ignore",
                self.path.display()
            );
        }
        let mut observed_bytes = Vec::with_capacity(self.expected.len() + 1);
        observed
            .take((self.expected.len() + 1) as u64)
            .read_to_end(&mut observed_bytes)?;
        ensure!(
            observed_bytes == self.expected,
            "confined conflict exclude probe {} changed contents during Git check-ignore",
            self.path.display()
        );
        Ok(())
    }
}

impl Drop for ScopedExcludeProbe<'_> {
    fn drop(&mut self) {
        use cap_fs_ext::MetadataExt;
        if !self.verified_owned || self.parent.verify_identity().is_err() {
            self.file = None;
            return;
        }
        let still_ours = self
            .parent
            .handle
            .open_file(Path::new(&self.name), false, false)
            .ok()
            .map(cap_std::fs::File::from_std)
            .and_then(|file| file.metadata().ok())
            .is_some_and(|meta| meta.dev() == self.dev && meta.ino() == self.ino);
        // On Windows the retained handle must close before `remove_file`; on
        // Unix keeping it open until after unlink preserves the inode against
        // recycling across the identity check.
        #[cfg(windows)]
        {
            self.file = None;
        }
        if still_ours {
            let _ = self.parent.handle.dir().remove_file(Path::new(&self.name));
        }
        self.file = None;
    }
}

fn check_ignore_command(
    code_checkout: &Path,
    probe_excludes_file: Option<&Path>,
    args: &[&str],
) -> std::process::Command {
    let mut cmd = git::command(code_checkout, &[]);
    if let Some(probe_path) = probe_excludes_file {
        let mut opt = std::ffi::OsString::from("core.excludesFile=");
        opt.push(probe_path.as_os_str());
        cmd.arg("-c").arg(opt);
    }
    cmd.args(args);
    cmd
}

/// Probe effective Git ignore policy for `.engram-conflicts/` WITHOUT mutating
/// `.git/info/exclude`, by supplying `/.engram-conflicts/` through a temporary
/// confined `core.excludesFile` (lowest Git precedence, overridden by
/// `.git/info/exclude` and `.gitignore`). The probe's confined file identity
/// and exact bytes are verified both before and after Git runs.
async fn verify_conflicts_effectively_ignored_before_exclude(
    code_checkout: &Path,
    staging_dir: &ConfinedDir,
    conflict_id: &str,
) -> Result<()> {
    let mut probe = ScopedExcludeProbe::create(staging_dir)?;
    verify_conflicts_effectively_ignored_with_probe(code_checkout, conflict_id, Some(&mut probe))
        .await
}

/// Verify that Git in `code_checkout` effectively ignores both
/// `.engram-conflicts/` and editable files inside it under the live ignore
/// configuration (`.engram-conflicts/.gitignore`, root `.gitignore`,
/// `.git/info/exclude`, and global Git excludes).
async fn verify_conflicts_effectively_ignored(
    code_checkout: &Path,
    conflict_id: &str,
) -> Result<()> {
    verify_conflicts_effectively_ignored_with_probe(code_checkout, conflict_id, None).await
}

async fn verify_conflicts_effectively_ignored_with_probe(
    code_checkout: &Path,
    conflict_id: &str,
    probe: Option<&mut ScopedExcludeProbe<'_>>,
) -> Result<()> {
    let dir_probe = format!("{CONFLICTS_DIR_NAME}/");
    let file_probe = format!("{CONFLICTS_DIR_NAME}/{conflict_id}/.engram/tasks/probe.json");
    let stdin_payload = format!("{dir_probe}\0{file_probe}\0");
    let output = ordinary::run_with_stdin(
        check_ignore_command(
            code_checkout,
            probe.as_deref().map(|p| p.path.as_path()),
            &["check-ignore", "-v", "-n", "-z", "--no-index", "--stdin"],
        ),
        stdin_payload.as_bytes(),
        "verify isolated conflict directory ignore policy",
    )
    .await?;
    if let Some(p) = probe {
        p.verify_unchanged()?;
    }
    ensure!(
        output.status.success() || output.status.code() == Some(1),
        "Git could not verify ignore policy for {dir_probe} ({})",
        output.status
    );
    let (dir_ignored, file_ignored, overriding_rule) =
        parse_check_ignore_z_output(&output.stdout, &dir_probe, &file_probe);
    if output.status.success() && dir_ignored && file_ignored {
        return Ok(());
    }
    if let Some(rule) = overriding_rule {
        bail!(
            "isolated conflict directory {dir_probe} is not effectively ignored in {} because ignore rule `{}` overrides `/{dir_probe}`; remove or narrow that negation rule before retrying sync",
            crate::terminal_error_command(&code_checkout.display().to_string()),
            crate::terminal_error_command(&rule),
        );
    }
    bail!(
        "isolated conflict directory {dir_probe} is not effectively ignored in {}; a negation rule in `.gitignore`, `.git/info/exclude`, or global Git excludes overrides `/{dir_probe}` and would expose conflict files to `git add -A`. Remove the overriding negation rule before retrying sync",
        crate::terminal_error_command(&code_checkout.display().to_string()),
    )
}

pub(super) fn validate_conflicts_gitignore_bytes(code_checkout: &Path, bytes: &[u8]) -> Result<()> {
    let text = std::str::from_utf8(bytes).with_context(|| {
        format!(
            "{CONFLICTS_DIR_NAME}/.gitignore in {} is not valid UTF-8",
            crate::terminal_error_command(&code_checkout.display().to_string())
        )
    })?;
    // Require an independently protective catch-all `*` rule with no later
    // negation (`!...`) so `.engram-conflicts/` remains self-ignoring even if
    // higher-level `.gitignore` or `info/exclude` is edited concurrently after
    // preflight. `str::lines()` strips at most one `\r` before `\n` (matching
    // Git's single-CR-before-LF handling so malformed `*\r\r\n` does not match
    // `*`, and conservatively rejecting an unterminated bare `*\r` at EOF).
    let mut protected = false;
    for line in text.lines() {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line == "*" {
            protected = true;
        } else if line.starts_with('!') {
            protected = false;
        }
    }
    ensure!(
        protected,
        "existing {CONFLICTS_DIR_NAME}/.gitignore in {} does not independently ignore all conflict files (expected a catch-all `*` rule with no later negation); update or remove it before retrying sync",
        crate::terminal_error_command(&code_checkout.display().to_string())
    );
    Ok(())
}

/// Open the verified non-symlink/non-junction `.engram-conflicts` directory
/// under `code_checkout`, creating it if absent, installing a self-ignoring
/// `.engram-conflicts/.gitignore` (`*\n`) if absent (or refusing if an existing
/// `.engram-conflicts/.gitignore` is not valid UTF-8 or lacks an exact
/// catch-all `*` rule with no later negation) so concurrent edits to the root
/// `.gitignore` or `.git/info/exclude` cannot unignore materialized conflict
/// files, and flushing directory metadata.
fn ensure_confined_conflicts_root(
    code_checkout: &Path,
) -> Result<(PrivateDirectory, PrivateDirectory)> {
    let code_dir = PrivateDirectory::open(code_checkout)?;
    let name = Path::new(CONFLICTS_DIR_NAME);
    let dir = match code_dir.child(name) {
        Ok(dir) => dir,
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound) =>
        {
            let dir = code_dir.create_child(name)?;
            sync_private_dir(&code_dir)?;
            dir
        }
        Err(error) => return Err(error),
    };
    match dir.read_bounded_up_to(Path::new(".gitignore"), MAX_ADMIN_STATE_BYTES)? {
        None => {
            write_file_atomic_confined(&dir, &[&code_dir], ".gitignore", b"*\n")?;
        }
        Some(bytes) => {
            validate_conflicts_gitignore_bytes(code_checkout, &bytes)?;
        }
    }
    Ok((code_dir, dir))
}

/// Open an existing verified non-symlink/non-junction `.engram-conflicts`
/// directory under `code_checkout`, returning `Ok(None)` if absent.
fn open_confined_conflicts_root(code_checkout: &Path) -> Result<Option<PrivateDirectory>> {
    let code_dir = PrivateDirectory::open(code_checkout)?;
    match code_dir.child(Path::new(CONFLICTS_DIR_NAME)) {
        Ok(dir) => Ok(Some(dir)),
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

#[derive(Clone, Copy)]
struct ScanByteBudgets {
    text_file: u64,
    evidence_file: u64,
    text_total: u64,
    evidence_total: u64,
}

impl ScanByteBudgets {
    fn for_opening() -> Self {
        Self {
            text_file: MAX_CONFLICT_OPEN_TEXT_BYTES,
            evidence_file: evidence_limits::MAX_PACK_BYTES as u64,
            text_total: (directory::MAX_TREE_BYTES as u64)
                .saturating_mul(CONFLICT_OPEN_EXPANSION_FACTOR),
            evidence_total: evidence_limits::MAX_COMPONENT_BYTES as u64,
        }
    }

    fn for_resolution() -> Self {
        Self {
            text_file: directory::MAX_FILE_BYTES,
            evidence_file: evidence_limits::MAX_PACK_BYTES as u64,
            text_total: directory::MAX_TREE_BYTES as u64,
            evidence_total: evidence_limits::MAX_COMPONENT_BYTES as u64,
        }
    }
}

struct ScanAccumulator {
    seen_entries: usize,
    text_total_bytes: u64,
    evidence_total_bytes: u64,
    engram_files: BTreeMap<String, Vec<u8>>,
    extras: Vec<String>,
}

type WorktreeScan = (BTreeMap<String, Vec<u8>>, Vec<String>);

fn scan_confined_worktree_rec(
    dir: &PrivateDirectory,
    prefix: &str,
    depth: usize,
    budgets: ScanByteBudgets,
    acc: &mut ScanAccumulator,
) -> Result<()> {
    for os_name in dir.names(MAX_CONFLICT_DIR_ENTRIES)? {
        acc.seen_entries = acc.seen_entries.saturating_add(1);
        ensure!(
            acc.seen_entries <= MAX_CONFLICT_DIR_ENTRIES,
            "conflict directory exceeds entry count bound"
        );
        if prefix.is_empty() && os_name == ".git" {
            continue;
        }
        let name_str = os_name
            .to_str()
            .context("non-UTF8 path in conflict directory")?;
        let rel_str = if prefix.is_empty() {
            name_str.to_owned()
        } else {
            format!("{prefix}/{name_str}")
        };
        let child_name = Path::new(name_str);
        let meta = dir.dir().symlink_metadata(child_name)?;
        ensure!(
            !meta.file_type().is_symlink(),
            "conflict directory contains a symbolic link: {rel_str}"
        );
        if meta.is_dir() {
            ensure!(
                depth < MAX_CONFLICT_DIR_DEPTH,
                "conflict directory exceeds maximum nesting depth: {rel_str}"
            );
            let child = dir.child(child_name)?;
            scan_confined_worktree_rec(&child, &rel_str, depth + 1, budgets, acc)?;
            continue;
        }
        ensure!(
            meta.is_file(),
            "conflict directory contains irregular entry: {rel_str}"
        );
        let Some(inner) = rel_str.strip_prefix(".engram/") else {
            acc.extras.push(rel_str);
            continue;
        };
        let is_evidence = inner.starts_with("evidence/");
        let (file_limit, remaining_budget) = if is_evidence {
            (
                budgets.evidence_file,
                budgets
                    .evidence_total
                    .saturating_sub(acc.evidence_total_bytes),
            )
        } else {
            (
                budgets.text_file,
                budgets.text_total.saturating_sub(acc.text_total_bytes),
            )
        };
        let read_cap = file_limit.min(remaining_budget);
        let file = dir.open_file(child_name, false, false)?;
        let mut bytes = Vec::new();
        file.take(read_cap.saturating_add(1))
            .read_to_end(&mut bytes)?;
        let byte_len = u64::try_from(bytes.len())?;
        ensure!(
            byte_len <= file_limit,
            "conflict file .engram/{inner} exceeds the per-file size limit ({file_limit} bytes)"
        );
        ensure!(
            byte_len <= remaining_budget,
            "conflict directory exceeds the aggregate size limit before reading .engram/{inner}"
        );
        if is_evidence {
            acc.evidence_total_bytes = acc.evidence_total_bytes.saturating_add(byte_len);
        } else {
            acc.text_total_bytes = acc.text_total_bytes.saturating_add(byte_len);
        }
        acc.engram_files.insert(inner.to_owned(), bytes);
    }
    Ok(())
}

fn scan_verified_worktree(
    root: &PrivateDirectory,
    budgets: ScanByteBudgets,
) -> Result<WorktreeScan> {
    let mut acc = ScanAccumulator {
        seen_entries: 0,
        text_total_bytes: 0,
        evidence_total_bytes: 0,
        engram_files: BTreeMap::new(),
        extras: Vec::new(),
    };
    scan_confined_worktree_rec(root, "", 0, budgets, &mut acc)?;
    acc.extras.sort();
    Ok((acc.engram_files, acc.extras))
}

#[cfg_attr(not(unix), allow(clippy::unnecessary_wraps))]
fn sync_private_dir(dir: &PrivateDirectory) -> Result<()> {
    if crate::durability::ephemeral_test_io() {
        return Ok(());
    }
    #[cfg(unix)]
    {
        let dir_handle = dir.dir().open(".")?;
        crate::durability::sync_file(&dir_handle)?;
    }
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

/// Write a map of `.engram/<rel>` files strictly through a verified confined
/// `PrivateDirectory` handle (using `create_child` and `open_file(..., true, true)`
/// with `FollowSymlinks::No`), flushing every file and directory entry before
/// returning so `Opening` never advances to `Open` with unpersisted files.
///
/// Exploits the lexicographical order of `BTreeMap` to retain only an O(depth)
/// stack of open directory handles, flushing and releasing each subdirectory
/// handle as soon as its subtree completes so large memory trees never exhaust
/// per-process file descriptor limits.
fn materialize_engram_files_confined(
    target_root: &PrivateDirectory,
    files: &BTreeMap<String, Vec<u8>>,
) -> Result<()> {
    let engram_dir = target_root.create_child(Path::new(".engram"))?;
    let mut dir_stack: Vec<(String, PrivateDirectory)> = Vec::new();
    for (relative, bytes) in files {
        let components: Vec<&str> = relative.split('/').collect();
        ensure!(
            !components.is_empty()
                && components
                    .iter()
                    .all(|part| !part.is_empty() && *part != "." && *part != ".."),
            "unsafe materialized path .engram/{relative}"
        );
        let (file_name, dir_parts) = components.split_last().context("empty materialized path")?;
        ensure!(
            dir_parts.len() <= MAX_CONFLICT_DIR_DEPTH,
            "materialized path .engram/{relative} exceeds maximum directory nesting depth"
        );

        // Unwind any completed subtrees deepest-first, flushing and dropping
        // their handles before descending into sibling subtrees.
        let common_prefix = dir_stack
            .iter()
            .zip(dir_parts.iter())
            .take_while(|((existing, _), part)| existing.as_str() == **part)
            .count();
        while dir_stack.len() > common_prefix {
            if let Some((_, finished_dir)) = dir_stack.pop() {
                sync_private_dir(&finished_dir)?;
            }
        }

        // Descend into any new path components, creating missing subdirectories.
        for &part in &dir_parts[common_prefix..] {
            let parent = dir_stack.last().map_or(&engram_dir, |(_, dir)| dir);
            let next_name = Path::new(part);
            let next = match parent.child(next_name) {
                Ok(existing) => existing,
                Err(error)
                    if error
                        .downcast_ref::<std::io::Error>()
                        .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound) =>
                {
                    parent.create_child(next_name)?
                }
                Err(error) => return Err(error),
            };
            dir_stack.push((part.to_owned(), next));
        }

        let dir = dir_stack.last().map_or(&engram_dir, |(_, dir)| dir);
        let mut file = dir.open_file(Path::new(file_name), true, true)?;
        file.write_all(bytes)?;
        crate::durability::sync_file(&file)?;
    }

    while let Some((_, finished_dir)) = dir_stack.pop() {
        sync_private_dir(&finished_dir)?;
    }
    sync_private_dir(&engram_dir)?;
    sync_private_dir(target_root)?;
    Ok(())
}

/// Run the importer's full commit-level admission against `commit_oid` before
/// advancing `sync_ref` via CAS. Validates commit/tree confinement, project
/// envelope, every task document, full task graph invariants, every memory key
/// layout/canonical encoding, every inert evidence pack, unknown `.engram`
/// entries, and aggregate byte/count limits.
pub(super) fn admit_sync_candidate_commit(
    code_checkout: &Path,
    project: &ProjectId,
    commit_oid: &str,
    expected_include_notes: bool,
    memory_capable_required: bool,
) -> Result<bool> {
    check_commit_in(code_checkout, commit_oid)?;
    // Enforce exact per-file and aggregate folder byte bounds across ALL files
    // under `.engram/` (including `.gitignore` and `.gitattributes`) before
    // full snapshot admission and CAS.
    admit_tree_structure_and_bounds_in(code_checkout, commit_oid, false)?;
    let snapshot = git::read_folder_snapshot_bounded(
        code_checkout,
        project,
        commit_oid,
        crate::operation_time::MINIMUM,
    )?;
    ensure!(
        snapshot.tasks.envelope.project_id == *project,
        "candidate sync commit belongs to a different project"
    );
    ensure!(
        snapshot.tasks.envelope.profile.include_notes == expected_include_notes,
        "candidate sync commit changed notes_included from {expected_include_notes} to {}",
        snapshot.tasks.envelope.profile.include_notes
    );
    let memory_capable = snapshot.tasks.envelope.memory_capable;
    if memory_capable_required {
        ensure!(
            memory_capable,
            "the data history drops its memory profile. Restore memory_profile in .engram/project.json before publishing"
        );
    }
    // Verify task-to-memory local retirement target closure: every active
    // memory revision naming a local task must reference a task present in the
    // candidate commit's task tree so the commit is self-contained and importable.
    if !snapshot.memories.is_empty() {
        let task_ids: BTreeSet<WorkId> = snapshot
            .tasks
            .tree
            .tasks
            .iter()
            .map(|task| task.id)
            .collect();
        for (key, history) in &snapshot.memories {
            if !matches!(
                history.head,
                crate::task_sync::memories::Head::Active { .. }
            ) {
                continue;
            }
            for revision in history.revisions.values() {
                if let Some(crate::domain::ProjectMemoryRetiringTarget::Local { work_id, .. }) =
                    &revision.provenance.retiring_target
                {
                    ensure!(
                        task_ids.contains(work_id),
                        "active project memory `{key}` references local retirement target {}, which is absent from the candidate commit's task tree",
                        work_id.0
                    );
                }
            }
        }
    }
    Ok(memory_capable)
}

/// Verify that every local retirement target named by an active memory
/// revision in `commit_oid` exists in `commit_oid`'s `.engram/tasks/` tree.
/// Reads only `.engram/memories/` plus the specific referenced task blobs
/// (O(#memories), never scanning unrelated tasks).
pub(super) fn admit_memory_retirement_targets_in(
    code_checkout: &Path,
    project: &ProjectId,
    commit_oid: &str,
) -> Result<()> {
    let memories = git::read_memory_snapshot(code_checkout, project, commit_oid)?;
    let mut targets: BTreeMap<WorkId, String> = BTreeMap::new();
    for (key, history) in &memories {
        if !matches!(
            history.head,
            crate::task_sync::memories::Head::Active { .. }
        ) {
            continue;
        }
        for revision in history.revisions.values() {
            if let Some(crate::domain::ProjectMemoryRetiringTarget::Local { work_id, .. }) =
                &revision.provenance.retiring_target
            {
                targets.entry(*work_id).or_insert_with(|| key.clone());
            }
        }
    }
    if targets.is_empty() {
        return Ok(());
    }
    let found = git::read_tasks_with_sizes_at(
        code_checkout,
        project,
        commit_oid,
        targets.keys().copied(),
        crate::operation_time::MINIMUM,
    )?;
    for (work_id, key) in &targets {
        ensure!(
            found.get(work_id).is_some_and(Option::is_some),
            "active project memory `{key}` references local retirement target {}, which is absent from the candidate commit's task tree",
            work_id.0
        );
    }
    Ok(())
}

/// O(1) (+ evidence check only if `.engram/evidence` changed) pre-CAS layout
/// admission for a remote fast-forward (`previous_tip -> incoming`). Returns
/// `(memory_capable, memories_changed)` so the paired fenced O(delta) ref
/// importer skips reading/decoding unchanged memory trees.
pub(super) fn admit_fast_forward_layout_and_evidence(
    code_checkout: &Path,
    project: &ProjectId,
    previous_tip: &str,
    incoming: &str,
    expected_include_notes: bool,
    memory_capable_required: bool,
) -> Result<(bool, bool)> {
    check_commit_in(code_checkout, incoming)?;
    let envelope = directory::committed_folder_basis_in(code_checkout, incoming)?
        .context("candidate sync commit is missing .engram/project.json")?;
    ensure!(
        envelope.project_id == *project,
        "candidate sync commit belongs to a different project"
    );
    ensure!(
        envelope.profile.include_notes == expected_include_notes,
        "candidate sync commit changed notes_included from {expected_include_notes} to {}",
        envelope.profile.include_notes
    );
    let memory_capable = envelope.memory_capable;
    if memory_capable_required {
        ensure!(
            memory_capable,
            "the data history drops its memory profile. Restore memory_profile in .engram/project.json before publishing"
        );
    }

    // O(1): verify direct children of `<incoming>:.engram` (at most 6 entries).
    let engram_listing = git::query_listing(
        code_checkout,
        &["ls-tree", "-z", &format!("{incoming}:.engram")],
        crate::operation_time::MINIMUM,
        git::MAX_LISTING_BYTES,
    )?;
    let mut incoming_evidence_oid: Option<String> = None;
    let mut incoming_memories_oid: Option<String> = None;
    for record in engram_listing
        .split(|byte| *byte == 0)
        .filter(|record| !record.is_empty())
    {
        let (header, name) = std::str::from_utf8(record)?
            .split_once('\t')
            .context("committed .engram entry is missing its name")?;
        let mut fields = header.split_ascii_whitespace();
        let mode = fields.next().context("missing .engram entry mode")?;
        let kind = fields.next().context("missing .engram entry kind")?;
        let oid = fields.next().context("missing .engram entry oid")?;
        match name {
            "project.json" | ".gitignore" | ".gitattributes" => {
                ensure!(
                    mode == "100644" && kind == "blob",
                    "data tree entry .engram/{name} must be an ordinary 100644 blob"
                );
            }
            "tasks" => {
                ensure!(
                    mode == "040000" && kind == "tree",
                    "data tree entry .engram/tasks must be a tree"
                );
            }
            "memories" => {
                ensure!(
                    mode == "040000" && kind == "tree",
                    "data tree entry .engram/memories must be a tree"
                );
                ensure!(
                    memory_capable,
                    "memory Git tree requires its advertised project capability"
                );
                incoming_memories_oid = Some(oid.to_owned());
            }
            "evidence" => {
                ensure!(
                    mode == "040000" && kind == "tree",
                    "data tree entry .engram/evidence must be a tree"
                );
                incoming_evidence_oid = Some(oid.to_owned());
            }
            _ => {
                return Err(TaskSyncRefusal::DestinationUnknownEntry
                    .invalid(format!(
                        "unexpected .engram/{name} entry in incoming commit"
                    ))
                    .into());
            }
        }
    }

    // O(1): inspect `<previous_tip>:.engram`'s `evidence` and `memories` tree
    // OIDs in one query so unchanged evidence or memory subtrees are never
    // re-decoded.
    let mut prev_evidence_oid: Option<String> = None;
    let mut prev_memories_oid: Option<String> = None;
    if incoming_evidence_oid.is_some()
        || incoming_memories_oid.is_some()
        || memory_capable_required
        || memory_capable
    {
        let prev_listing = git::query_listing(
            code_checkout,
            &[
                "ls-tree",
                "-z",
                &format!("{previous_tip}:.engram"),
                "--",
                "evidence",
                "memories",
            ],
            crate::operation_time::MINIMUM,
            git::MAX_LISTING_BYTES,
        )?;
        for record in prev_listing
            .split(|byte| *byte == 0)
            .filter(|record| !record.is_empty())
        {
            if let Ok(line) = std::str::from_utf8(record)
                && let Some((header, name)) = line.split_once('\t')
                && let Some(oid) = header.split_ascii_whitespace().nth(2)
            {
                match name {
                    "evidence" => prev_evidence_oid = Some(oid.to_owned()),
                    "memories" => prev_memories_oid = Some(oid.to_owned()),
                    _ => {}
                }
            }
        }
    }

    if let Some(incoming_ev_oid) = incoming_evidence_oid
        && prev_evidence_oid.as_deref() != Some(incoming_ev_oid.as_str())
    {
        git::validate_evidence_at(
            code_checkout,
            project,
            incoming,
            crate::operation_time::MINIMUM,
        )?;
    }

    let memories_changed = prev_memories_oid != incoming_memories_oid;
    Ok((memory_capable, memories_changed))
}

pub(super) struct OpenedConflict {
    pub(super) state: SyncConflictState,
    pub(super) tasks: Vec<git::GitTaskConflict>,
}

/// Materialize a genuine divergent merge conflict (or an auto-merged tree that
/// failed full graph/snapshot admission) by running the hardened Git merge in a
/// private staging worktree inside `<common_git_dir>/engram-task-sync/staging/`,
/// then copying the resulting editable `.engram/` files strictly through our
/// verified confined `PrivateDirectory` handle under
/// `MAIN/.engram-conflicts/<conflict_id>/`.
#[allow(clippy::too_many_arguments, clippy::fn_params_excessive_bools)]
pub(super) async fn open_isolated_conflict(
    code_checkout: &Path,
    common_git_dir: &Path,
    project: &ProjectId,
    remote: &str,
    branch: &str,
    no_push: bool,
    sync_ref: &str,
    local_parent: &str,
    incoming_parent: &str,
    include_notes: bool,
    memory_capable_required: bool,
    conflicted_paths: Vec<String>,
    expect_textual_conflict: bool,
    shallow_bytes: Option<&[u8]>,
) -> Result<OpenedConflict> {
    // Revalidate the live sync ref after preparation queries and before
    // pinning, seeding the scratch index, or creating any conflict checkout.
    // Conflict opening never mutates user-owned `.git/info/exclude`; ignore
    // safety is checked via a temporary confined `core.excludesFile` probe and
    // enforced on disk by `.engram-conflicts/.gitignore` (`*`).
    #[cfg(test)]
    if let Some(hook) = BEFORE_CONFLICT_OPEN.with(std::cell::Cell::take) {
        hook()?;
    }
    check_ref_at(code_checkout, sync_ref, local_parent)
        .context("sync branch moved before opening conflict checkout")?;
    let conflict_id = uuid::Uuid::now_v7().to_string();
    let conflict_worktree = code_checkout.join(CONFLICTS_DIR_NAME).join(&conflict_id);
    let pin_ref = conflict_incoming_pin_ref(project, branch, &conflict_id);
    let staging_dir = branch_staging_dir(common_git_dir, project, branch)?;
    // Fail fast on an existing negation rule in `.gitignore` or
    // `.git/info/exclude` without mutating `info/exclude`, creating a pin, or
    // running the scratch merge.
    verify_conflicts_effectively_ignored_before_exclude(code_checkout, &staging_dir, &conflict_id)
        .await?;
    #[cfg(test)]
    if let Some(hook) = AFTER_PREOPEN_IGNORE_PROBE_BEFORE_SCRATCH.with(std::cell::Cell::take) {
        hook()?;
    }
    // Revalidate the live sync ref again immediately after the awaited pre-open
    // ignore probe and before creating the scratch staging environment, pinning
    // `incoming_parent`, or writing the scratch index and worktree.
    check_ref_at(code_checkout, sync_ref, local_parent)
        .context("sync branch moved after pre-open ignore probe before creating scratch staging")?;
    let mut merge_env = IsolatedMergeEnv::new(
        &staging_dir,
        common_git_dir,
        local_parent.len(),
        shallow_bytes,
    )?;
    let mut state_may_be_persisted = false;
    let mut exposed = false;

    let created = (|| async {
        // Pin `incoming_parent` while the conflict is open so `git gc` cannot
        // prune the fetched commit before the agent finishes resolving it.
        cas_update_ref(code_checkout, &pin_ref, incoming_parent, None).await?;

        let _ = merge_env.create_work_tree()?;
        merge_env.set_head_ref_oid(local_parent)?;
        ordinary::checked(
            merge_env.work_tree_command(&["read-tree", "--reset", "-u", "HEAD"])?,
            "seed isolated staging index and worktree at exact local commit",
        )
        .await?;

        let mut merge_cmd = merge_env.work_tree_command(&[
            "-c",
            "user.name=Engram task sync",
            "-c",
            "user.email=task-sync@engram.invalid",
            "merge",
            "--no-ff",
            "--no-commit",
            "--no-gpg-sign",
            "--no-verify-signatures",
            "--no-overwrite-ignore",
            "--",
            incoming_parent,
        ])?;
        merge_cmd
            .env("GIT_AUTHOR_NAME", "Engram task sync")
            .env("GIT_AUTHOR_EMAIL", "task-sync@engram.invalid")
            .env("GIT_COMMITTER_NAME", "Engram task sync")
            .env("GIT_COMMITTER_EMAIL", "task-sync@engram.invalid");
        let merge_result = ordinary::run(
            merge_cmd,
            "materialize conflict in isolated staging directory",
        )
        .await?;
        if expect_textual_conflict {
            ensure!(
                merge_result.status.code() == Some(1),
                "isolated conflict merge did not stop on conflict (status: {})",
                merge_result.status
            );
        } else {
            ensure!(
                merge_result.status.success() || merge_result.status.code() == Some(1),
                "isolated conflict merge failed unexpectedly (status: {})",
                merge_result.status
            );
        }

        // Verify the staging worktree's identity and retain its confined handle
        // before reading unmerged stages or copying materialized files under
        // `MAIN/.engram-conflicts/<conflict_id>/`.
        let stage_handle = merge_env.work_tree_handle()?;
        let tasks = if merge_result.status.code() == Some(1) {
            git::read_unmerged_task_text_in_env(&merge_env).await?
        } else {
            Vec::new()
        };
        let (materialized_files, extras) =
            scan_verified_worktree(stage_handle, ScanByteBudgets::for_opening())?;
        ensure!(
            extras.is_empty(),
            "isolated conflict merge produced unexpected paths outside .engram/: {}",
            extras.join(", ")
        );

        #[cfg(test)]
        if let Some(hook) = BEFORE_CONFLICT_MATERIALIZE.with(std::cell::Cell::take) {
            hook()?;
        }
        // Revalidate the live sync ref again immediately after the scratch
        // merge so a competing ref advance fails cleanly before any ignore
        // probe, `.engram-conflicts/` creation, or `Opening` persistence.
        check_ref_at(code_checkout, sync_ref, local_parent)
            .context("sync branch moved before materializing conflict checkout")?;

        // Prepare the durable `Opening` record before acquiring
        // `HeldSyncRefGuard`. Conflict opening never mutates user-owned
        // `.git/info/exclude`: ignore safety is enforced by read-only
        // effective-ignore probing before root creation plus the self-ignoring
        // `.engram-conflicts/.gitignore` (`*\n`) verified under the live Git
        // ref lock. Mark `state_may_be_persisted` BEFORE attempting the atomic
        // write so an error during post-rename durability flush never deletes a
        // pin referenced by a landed `Opening` record (if the rename itself
        // failed, the next sync's sweep removes any unreferenced pin).
        let conflicted_path_count = conflicted_paths.len();
        let sampled_paths: Vec<String> = conflicted_paths
            .into_iter()
            .take(MAX_STORED_CONFLICT_PATH_SAMPLES)
            .collect();
        let mut state = SyncConflictState {
            schema_version: CONFLICT_STATE_SCHEMA_VERSION,
            conflict_id: conflict_id.clone(),
            project_id: project.clone(),
            remote: remote.to_owned(),
            branch: branch.to_owned(),
            no_push,
            sync_ref: sync_ref.to_owned(),
            local_parent: local_parent.to_owned(),
            incoming_parent: incoming_parent.to_owned(),
            conflict_worktree: conflict_worktree.clone(),
            include_notes,
            memory_capable_required,
            conflicted_paths: sampled_paths,
            conflicted_path_count,
            phase: ConflictPhase::Opening,
            planned_merge_oid: None,
            created_at: Utc::now(),
        };

        #[cfg(test)]
        if let Some(hook) = BEFORE_CONFLICT_PERSIST.with(std::cell::Cell::take) {
            hook()?;
        }
        // Acquire Git's own expected-ref lock on `sync_ref` BEFORE creating
        // `.engram-conflicts/` or persisting `Opening`, and hold it through
        // editable conflict file materialization and `Open` persistence so a
        // late ref advance leaves `.engram-conflicts/` untouched and no
        // external `git update-ref` can race ignore verification, file
        // materialization, or `Opening` -> `Open` persistence.
        let mut ref_guard =
            HeldSyncRefGuard::acquire(code_checkout, common_git_dir, sync_ref, local_parent)
                .await?;
        let guarded = async {
            #[cfg(test)]
            if let Some(hook) = AFTER_CONFLICT_REF_GUARD_ACQUIRED.with(std::cell::Cell::take) {
                hook()?;
            }
            // Re-verify effective ignore policy without modifying
            // `.git/info/exclude` BEFORE creating `.engram-conflicts/`, catching
            // any `.gitignore` or `info/exclude` negation added during scratch
            // merge or after acquiring the ref lock.
            verify_conflicts_effectively_ignored_before_exclude(
                code_checkout,
                &staging_dir,
                &conflict_id,
            )
            .await?;
            let (code_dir, conflicts_root) = ensure_confined_conflicts_root(code_checkout)?;
            // Verify live effective ignore policy with
            // `.engram-conflicts/.gitignore` (`*\n`) in place before persisting
            // `Opening` or exposing `<conflict_id>/`. Git satisfies the
            // trailing-slash `.engram-conflicts/` directory probe directly from
            // `.engram-conflicts/.gitignore` (`*`) even when `.git/info/exclude`
            // has no entry for `.engram-conflicts/`.
            verify_conflicts_effectively_ignored(code_checkout, &conflict_id).await?;
            ref_guard.assert_alive()?;
            state_may_be_persisted = true;
            save_conflict_state_atomic(common_git_dir, &state)?;
            let dest_handle = conflicts_root.create_child(Path::new(&conflict_id))?;
            exposed = true;
            #[cfg(test)]
            if let Some(hook) =
                AFTER_CONFLICT_OPENING_PERSISTED_BEFORE_OPEN.with(std::cell::Cell::take)
            {
                hook()?;
            }
            materialize_engram_files_confined(&dest_handle, &materialized_files)?;
            sync_private_dir(&conflicts_root)?;
            sync_private_dir(&code_dir)?;
            // Confirm Git's ref lock remained active across editable conflict
            // file materialization and directory syncs before promoting the
            // conflict state from `Opening` to `Open`.
            ref_guard.assert_alive()?;
            state.phase = ConflictPhase::Open;
            save_conflict_state_atomic(common_git_dir, &state)?;
            Ok::<_, anyhow::Error>(())
        }
        .await;
        match guarded {
            Ok(()) => {
                ref_guard.release().await?;
            }
            Err(error) => {
                // Gracefully abort the prepared ref transaction before
                // returning so Git cleanly removes its `.lock` file; if the
                // guard was already reaped (e.g. by `assert_alive`), avoid a
                // redundant inactive-guard error. Otherwise attach any release
                // failure alongside the underlying error.
                if ref_guard.is_active()
                    && let Err(release_err) = ref_guard.release().await
                {
                    return Err(error.context(format!(
                        "conflict opening failed and Git expected-ref lock cleanup also reported: {release_err:#}"
                    )));
                }
                return Err(error);
            }
        }
        Ok(OpenedConflict { state, tasks })
    })()
    .await;

    // `merge_env` drops here, removing the private scratch Git dir and staging
    // worktree inside `<common_git_dir>/engram-task-sync/s/<short_branch_key>/`
    // without ever touching repo-wide `git worktree` state.
    drop(merge_env);

    if created.is_err() && !state_may_be_persisted && !exposed {
        let _ = delete_ref_in(code_checkout, &pin_ref).await;
    }
    created
}

/// Validate the agent's text-edited resolution in the isolated directory with
/// the importer's full commit admission, both-parent memory publication rules,
/// and the current fetched remote tip's memory immutability and retirement
/// checks, then fence SQLite admission, pinning, write-ahead intent
/// (`planned_merge_oid`), and CAS `update-ref` inside one SQLite write
/// transaction so no concurrent local claim or memory write can slip between
/// admission and ref publication. Returns `(published_oid, memory_capable,
/// already_imported_in_tx)`.
pub(super) async fn publish_conflict_resolution<F, Fut>(
    code_checkout: &Path,
    common_git_dir: &Path,
    state: &mut SyncConflictState,
    validate_merge_memories: impl Fn(&str, &str, &str) -> Result<()>,
    validate_remote_memories: F,
    fenced_import_and_publish: impl FnOnce(&str, bool, &mut dyn FnMut() -> Result<()>) -> Result<()>,
) -> Result<(String, bool, bool)>
where
    F: FnOnce(String) -> Fut,
    Fut: std::future::Future<Output = Result<()>>,
{
    let admin_dir = sync_admin_dir(common_git_dir)?;
    let resolve_cmd = format_resolve_conflict_command(
        &state.conflict_id,
        &state.remote,
        &state.branch,
        state.no_push,
    );
    let abort_keep_cmd = format_abort_conflict_command(&state.conflict_id, &state.branch, false);
    let abort_discard_cmd = format_abort_conflict_command(&state.conflict_id, &state.branch, true);
    if state.phase == ConflictPhase::Opening {
        bail!(
            "conflict {} did not finish materializing its editable directory at {}; inspect any partial files, cancel with `{abort_keep_cmd}` (or `{abort_discard_cmd}`), then rerun sync",
            state.conflict_id,
            crate::terminal_error_command(&state.conflict_worktree.display().to_string()),
        );
    }

    // If an earlier attempt already persisted `planned_merge_oid` before a
    // crash and that exact commit is already on `sync_ref`, resume strictly
    // from Git ancestry without inspecting mutable disk.
    if matches!(
        state.phase,
        ConflictPhase::Publishing | ConflictPhase::PublishedAwaitingImport
    ) && let Some(planned_oid) = state.planned_merge_oid.clone()
        && let Some(current_tip) = resolve_ref_oid(code_checkout, &state.sync_ref).await?
    {
        let planned_landed = current_tip == planned_oid
            || (commit_exists_in(code_checkout, &planned_oid).await?
                && is_ancestor_in(code_checkout, &planned_oid, &current_tip).await?);
        if planned_landed {
            state.phase = ConflictPhase::PublishedAwaitingImport;
            save_conflict_state_atomic(common_git_dir, state)?;
            let basis = directory::committed_folder_basis_in(code_checkout, &current_tip)?
                .context("published conflict merge commit is missing .engram/project.json")?;
            return Ok((current_tip, basis.memory_capable, false));
        }
        if current_tip != state.local_parent {
            bail!(
                "sync reference {} moved from expected local_parent {} to {} while resolving conflict {}; your edited files are preserved at {} — inspect them, run `{abort_keep_cmd}` (or `{abort_discard_cmd}`), then rerun sync",
                state.sync_ref,
                state.local_parent,
                current_tip,
                state.conflict_id,
                crate::terminal_error_command(&state.conflict_worktree.display().to_string()),
            );
        }
    }

    // Verify the legacy branch contains no commits missing from `local_parent`
    // for EVERY still-unpublished resolution (both `Open` and unpublished
    // `Publishing` retries), and pin the observed `legacy_ref` value for the
    // atomic `sync_ref` CAS transaction below so concurrent legacy commits
    // cannot slip in between this check and CAS.
    let legacy_ref = format!("refs/heads/{}", state.branch);
    let observed_legacy = resolve_ref_oid(code_checkout, &legacy_ref).await?;
    if let Some(legacy_tip) = observed_legacy.as_deref()
        && legacy_tip != state.local_parent
        && !is_ancestor_in(code_checkout, legacy_tip, &state.local_parent).await?
    {
        bail!(
            "legacy data branch {legacy_ref} ({legacy_tip}) contains commits not included in {} ({}) while resolving conflict {}; preserve or reconcile those legacy commits, cancel with `{abort_keep_cmd}` (or `{abort_discard_cmd}`), and rerun sync so legacy commits are adopted before re-merging",
            state.sync_ref,
            state.local_parent,
            state.conflict_id,
        );
    }

    let conflicts_root = open_confined_conflicts_root(code_checkout)?.with_context(|| {
        format!(
            "isolated conflict directory {} is missing; cancel with `{abort_discard_cmd}` and rerun sync",
            crate::terminal_error_command(&state.conflict_worktree.display().to_string()),
        )
    })?;
    let wt_handle = conflicts_root
        .child(Path::new(&state.conflict_id))
        .with_context(|| {
            format!(
                "isolated conflict directory {} is missing or redirected; cancel with `{abort_discard_cmd}` and rerun sync",
                crate::terminal_error_command(&state.conflict_worktree.display().to_string()),
            )
        })?;

    let (files, extras) = scan_verified_worktree(&wt_handle, ScanByteBudgets::for_resolution())?;
    ensure!(
        extras.is_empty(),
        "conflict directory {} has unexpected files outside .engram/: {}; remove them and retry `{resolve_cmd}`",
        crate::terminal_error_command(&state.conflict_worktree.display().to_string()),
        extras.join(", "),
    );

    // Check effective Git ignore policy for any path newly introduced by the
    // resolution (absent from both parents), using the resolved `.engram/.gitignore`
    // plus repo excludes so newly ignored files cannot bypass policy via plumbing.
    let all_rel = files.keys().cloned().collect::<BTreeSet<_>>();
    let local_parents = ExportParentPaths::read(
        code_checkout,
        &state.project_id,
        Some(state.local_parent.as_str()),
        all_rel.clone(),
        crate::operation_time::MINIMUM,
    )?;
    let incoming_parents = ExportParentPaths::read(
        code_checkout,
        &state.project_id,
        Some(state.incoming_parent.as_str()),
        all_rel,
        crate::operation_time::MINIMUM,
    )?;
    let mut newly_added = Vec::new();
    for rel in files.keys() {
        if local_parents.matches(rel, None)? && incoming_parents.matches(rel, None)? {
            newly_added.push(rel.clone());
        }
    }
    check_added_paths_not_ignored_in(
        code_checkout,
        common_git_dir,
        &admin_dir,
        &state.local_parent,
        &newly_added,
        IgnorePolicySource::Explicit(files.get(".gitignore").map(Vec::as_slice)),
    )
    .await?;

    // Check for leftover Git conflict markers (any valid width >= 7) on every
    // editable text file (including project.json, policy files, tasks, memories).
    let envelope_bytes = files
        .get("project.json")
        .context("resolved conflict directory is missing .engram/project.json")?;
    ensure_no_conflict_markers("project.json", envelope_bytes)?;
    let envelope = directory::folder_basis_from_bytes(envelope_bytes)
        .context("parsing resolved .engram/project.json")?;
    ensure!(
        envelope.project_id == state.project_id,
        "resolved .engram/project.json belongs to a different project"
    );
    ensure!(
        envelope.profile.include_notes == state.include_notes,
        "resolved .engram/project.json changed notes_included from {} to {}",
        state.include_notes,
        envelope.profile.include_notes
    );
    if state.memory_capable_required {
        ensure!(
            envelope.memory_capable,
            "the data history drops its memory profile. Restore memory_profile in .engram/project.json and retry `{resolve_cmd}`"
        );
    }
    let mut has_memory_files = false;
    for (relative, bytes) in &files {
        if relative == "project.json" {
            continue;
        }
        if matches!(relative.as_str(), ".gitignore" | ".gitattributes")
            || relative.starts_with("tasks/")
        {
            ensure_no_conflict_markers(relative, bytes)?;
            continue;
        }
        if relative.starts_with("memories/") {
            ensure_no_conflict_markers(relative, bytes)?;
            has_memory_files = true;
        }
    }

    // Build exact tree and exact 2-parent merge commit [local_parent, incoming_parent].
    let admitted = files
        .into_iter()
        .map(|(k, v)| (k, Some(v)))
        .collect::<BTreeMap<_, _>>();
    let planned_tree =
        build_tree_from_admitted_paths(code_checkout, &admin_dir, None, &admitted).await?;
    let planned_merge = commit_tree_in(
        code_checkout,
        &planned_tree,
        &[&state.local_parent, &state.incoming_parent],
        "Merge shared project task data",
    )
    .await?;

    // Run the importer's FULL commit-level admission (envelope, all tasks,
    // full TaskTree graph invariants, all memory layouts/canonical bytes, all
    // evidence packs, unknown entries, and aggregate size limits) BEFORE
    // persisting intent or advancing `sync_ref` via CAS.
    let resolved_memory_capable = admit_sync_candidate_commit(
        code_checkout,
        &state.project_id,
        &planned_merge,
        state.include_notes,
        state.memory_capable_required,
    )?;

    // Run full memory history, immutability, and known-retirement admission
    // against BOTH `incoming_parent` AND `local_parent` (allowing competing
    // tombstones to reconcile by adopting `incoming_parent`'s exact tombstone),
    // plus the current fetched remote tip, BEFORE SQLite import or CAS so
    // selecting one side can never silently drop or alter another parent's or
    // remote's history.
    let include_memories = resolved_memory_capable || has_memory_files;
    if include_memories {
        validate_merge_memories(&state.local_parent, &state.incoming_parent, &planned_merge)?;
        validate_remote_memories(planned_merge.clone()).await?;
    }

    // Fence SQLite task+memory admission, pinning, durable `Publishing`, and
    // CAS `update-ref` inside ONE SQLite `BEGIN IMMEDIATE` write transaction
    // so no concurrent local claim or memory edit can race between admission
    // and ref publication. If admission or CAS fails, SQLite rolls back; if a
    // crash occurs right after CAS before SQLite commits, durable `Publishing`
    // + `planned_merge_oid` lets the next sync resume idempotently.
    let planned_pin =
        conflict_planned_pin_ref(&state.project_id, &state.branch, &state.conflict_id);
    let mut publish_on_admitted = || -> Result<()> {
        pin_ref_sync(code_checkout, &planned_pin, &planned_merge)?;
        state.phase = ConflictPhase::Publishing;
        state.planned_merge_oid = Some(planned_merge.clone());
        save_conflict_state_atomic(common_git_dir, state)?;

        let legacy_verify = match observed_legacy.as_deref() {
            Some(tip) => RefTxOp::Verify {
                reference: &legacy_ref,
                oid: tip,
            },
            None => RefTxOp::VerifyMissing {
                reference: &legacy_ref,
                oid_len: state.local_parent.len(),
            },
        };
        let tx_ops = [
            legacy_verify,
            RefTxOp::Update {
                reference: &state.sync_ref,
                new_oid: &planned_merge,
                old_oid: &state.local_parent,
            },
        ];
        if let Err(error) = atomic_sync_ref_tx_sync(code_checkout, &tx_ops) {
            let observed_sync = resolve_ref_oid_sync(code_checkout, &state.sync_ref)
                .ok()
                .flatten()
                .unwrap_or_else(|| "<missing>".to_owned());
            let current_legacy = resolve_ref_oid_sync(code_checkout, &legacy_ref)
                .ok()
                .flatten();
            if current_legacy != observed_legacy {
                bail!(
                    "cannot publish conflict {} because legacy data branch {legacy_ref} changed concurrently ({:?} -> {:?}, {error:#}); your edited files are preserved at {} — inspect any new legacy commits, cancel with `{abort_keep_cmd}` (or `{abort_discard_cmd}`), then rerun sync",
                    state.conflict_id,
                    observed_legacy,
                    current_legacy,
                    crate::terminal_error_command(&state.conflict_worktree.display().to_string()),
                );
            }
            bail!(
                "cannot publish conflict {} because {} moved from expected local_parent {} to {} ({error:#}); your edited files are preserved at {} — inspect them, cancel with `{abort_keep_cmd}` (or `{abort_discard_cmd}`), then rerun sync",
                state.conflict_id,
                state.sync_ref,
                state.local_parent,
                observed_sync,
                crate::terminal_error_command(&state.conflict_worktree.display().to_string()),
            );
        }

        #[cfg(test)]
        if let Some(hook) = AFTER_CONFLICT_CAS_BEFORE_CLEANUP.with(std::cell::Cell::take) {
            hook()?;
        }

        state.phase = ConflictPhase::PublishedAwaitingImport;
        save_conflict_state_atomic(common_git_dir, state)?;
        Ok(())
    };
    fenced_import_and_publish(&planned_merge, include_memories, &mut publish_on_admitted)?;
    Ok((planned_merge, resolved_memory_capable, true))
}

/// Finalize a published conflict after its commit has been imported. Removes
/// the conflict record and incoming pin ref while preserving the plain editable
/// directory on disk for explicit operator disposal, eliminating any
/// scan-then-delete race against concurrent editors or shells on POSIX/Windows.
pub(super) async fn finish_published_conflict_cleanup(
    code_checkout: &Path,
    common_git_dir: &Path,
    state: &SyncConflictState,
) -> Result<Option<String>> {
    // Compute the user-facing preservation notice BEFORE removing the durable
    // conflict record so an inaccessible or removed editable directory never
    // fails the command after its `--no-push`/remote binding has been unlinked.
    let worktree_exists = open_confined_conflicts_root(code_checkout)
        .ok()
        .flatten()
        .is_some_and(|root| {
            root.dir()
                .try_exists(Path::new(&state.conflict_id))
                .unwrap_or(false)
        });
    let notice = if worktree_exists {
        Some(format!(
            "conflict {} was published; resolved editable files were preserved at {} for inspection or manual removal",
            state.conflict_id,
            crate::terminal_error_command(&state.conflict_worktree.display().to_string())
        ))
    } else {
        None
    };
    let _ = delete_ref_in(
        code_checkout,
        &conflict_incoming_pin_ref(&state.project_id, &state.branch, &state.conflict_id),
    )
    .await;
    let _ = delete_ref_in(
        code_checkout,
        &conflict_planned_pin_ref(&state.project_id, &state.branch, &state.conflict_id),
    )
    .await;
    #[cfg(test)]
    if let Some(hook) = AFTER_CONFLICT_IMPORT_BEFORE_CLEANUP.with(std::cell::Cell::take) {
        hook()?;
    }
    remove_conflict_state(common_git_dir, &state.project_id, &state.branch)?;
    Ok(notice)
}

/// Cancel an open conflict without touching any branch reference. Never deletes
/// user files without explicit `--discard-edits`.
pub(super) async fn abort_isolated_conflict(
    code_checkout: &Path,
    common_git_dir: &Path,
    state: &SyncConflictState,
    mode: AbortConflictMode,
) -> Result<Option<String>> {
    let resolve_cmd = format_resolve_conflict_command(
        &state.conflict_id,
        &state.remote,
        &state.branch,
        state.no_push,
    );
    let abort_keep_cmd = format_abort_conflict_command(&state.conflict_id, &state.branch, false);
    let abort_discard_cmd = format_abort_conflict_command(&state.conflict_id, &state.branch, true);
    // Refuse to abort a conflict whose planned commit was already published.
    if let Some(planned_oid) = state.planned_merge_oid.as_deref()
        && let Some(current_tip) = resolve_ref_oid(code_checkout, &state.sync_ref).await?
        && (current_tip == planned_oid
            || (commit_exists_in(code_checkout, planned_oid).await?
                && is_ancestor_in(code_checkout, planned_oid, &current_tip).await?))
    {
        bail!(
            "conflict {} was already published as commit {} on {}; run `{resolve_cmd}` to finish importing and cleanup",
            state.conflict_id,
            planned_oid,
            state.sync_ref,
        );
    }

    let mut preserved_notice = None;
    let wt_name = Path::new(&state.conflict_id);
    if let Some(conflicts_root) = open_confined_conflicts_root(code_checkout)?
        && conflicts_root.dir().try_exists(wt_name)?
    {
        match mode {
            AbortConflictMode::RefuseIfEdited => {
                bail!(
                    "conflict directory {} exists on disk; rerun with `{abort_keep_cmd}` to close the conflict while preserving your files, or `{abort_discard_cmd}` to delete them",
                    crate::terminal_error_command(&state.conflict_worktree.display().to_string()),
                );
            }
            AbortConflictMode::KeepFiles => {
                preserved_notice = Some(format!(
                    "closed conflict {} and preserved edited files at {}",
                    state.conflict_id,
                    crate::terminal_error_command(&state.conflict_worktree.display().to_string())
                ));
            }
            AbortConflictMode::DiscardEdits => {
                conflicts_root.remove_dir_recursive(
                    wt_name,
                    MAX_CONFLICT_REMOVE_DEPTH,
                    MAX_CONFLICT_DIR_ENTRIES,
                )?;
            }
        }
    }
    // Retire the open conflict record BEFORE deleting GC pin refs so a crash or
    // unlink failure never leaves an open conflict pointing at unpinned commits;
    // any pins left behind after unlink are swept on the next sync.
    remove_conflict_state(common_git_dir, &state.project_id, &state.branch)?;
    let _ = delete_ref_in(
        code_checkout,
        &conflict_incoming_pin_ref(&state.project_id, &state.branch, &state.conflict_id),
    )
    .await;
    let _ = delete_ref_in(
        code_checkout,
        &conflict_planned_pin_ref(&state.project_id, &state.branch, &state.conflict_id),
    )
    .await;
    Ok(preserved_notice)
}

/// Reject any Git conflict marker line of width >= 7 (`<<<<<<<`, `=======`,
/// `>>>>>>>`, `|||||||`), covering both default 7-character markers and wider
/// `conflict-marker-size` settings.
fn is_conflict_marker_line(line: &str) -> bool {
    let bytes = line.as_bytes();
    if bytes.len() < 7 {
        return false;
    }
    match bytes[0] {
        b'<' | b'>' | b'|' => {
            let marker = bytes[0];
            let count = bytes.iter().take_while(|&&b| b == marker).count();
            count >= 7 && (count == bytes.len() || bytes[count] == b' ')
        }
        b'=' => bytes.iter().all(|&b| b == b'='),
        _ => false,
    }
}

fn ensure_no_conflict_markers(relative: &str, bytes: &[u8]) -> Result<()> {
    let text = std::str::from_utf8(bytes)
        .with_context(|| format!("resolved file .engram/{relative} is not valid UTF-8"))?;
    for line in text.lines() {
        if is_conflict_marker_line(line) {
            bail!(
                "resolved file .engram/{relative} still contains Git conflict markers; resolve all markers and retry"
            );
        }
    }
    Ok(())
}

/// Extract conflicted path list from `git merge-tree --write-tree --name-only -z`
/// stdout records (everything after the first tree OID up to the empty separator).
pub(super) fn parse_merge_tree_conflicted_paths(stdout: &[u8]) -> Vec<String> {
    let mut paths = BTreeSet::new();
    let mut parts = stdout.split(|byte| *byte == 0);
    let _tree = parts.next();
    for part in parts {
        if part.is_empty() {
            break;
        }
        if let Ok(path) = std::str::from_utf8(part) {
            paths.insert(path.to_owned());
        }
    }
    paths.into_iter().collect()
}

/// Classify `git check-ignore -v -n -z --no-index --stdin` output using raw
/// NUL-delimited byte fields so non-UTF-8 negation patterns are never decoded
/// as empty ignore matches. Lossy UTF-8 decoding is used only for diagnostics.
fn parse_check_ignore_z_output(
    stdout: &[u8],
    dir_probe: &str,
    file_probe: &str,
) -> (bool, bool, Option<String>) {
    let mut dir_ignored = false;
    let mut file_ignored = false;
    let mut overriding_rule = None;
    let fields: Vec<&[u8]> = stdout
        .strip_suffix(b"\0")
        .unwrap_or(stdout)
        .split(|byte| *byte == 0)
        .collect();
    if fields.len().is_multiple_of(4) {
        for chunk in fields.as_chunks::<4>().0 {
            let source = chunk[0];
            let pattern = chunk[2];
            let pathname = chunk[3];
            if !source.is_empty() && !pattern.is_empty() && !pattern.starts_with(b"!") {
                if pathname == dir_probe.as_bytes() {
                    dir_ignored = true;
                } else if pathname == file_probe.as_bytes() {
                    file_ignored = true;
                }
            } else if overriding_rule.is_none() && !source.is_empty() && pattern.starts_with(b"!") {
                let source = String::from_utf8_lossy(source);
                let linenum = String::from_utf8_lossy(chunk[1]);
                let pattern = String::from_utf8_lossy(pattern);
                let pathname = String::from_utf8_lossy(pathname);
                overriding_rule =
                    Some(format!("{source}:{linenum}:{pattern} (matched {pathname})"));
            }
        }
    }
    (dir_ignored, file_ignored, overriding_rule)
}

#[cfg(test)]
mod tests {
    use super::parse_check_ignore_z_output;

    #[test]
    fn check_ignore_z_parser_rejects_non_utf8_negation_pattern() {
        let dir_probe = ".engram-conflicts/";
        let file_probe = ".engram-conflicts/c1/.engram/tasks/probe.json";

        let mut non_utf8_negation = Vec::new();
        for field in [
            b".gitignore".as_slice(),
            b"2".as_slice(),
            b"![\xff].engram-conflicts/".as_slice(),
            dir_probe.as_bytes(),
            b".git/info/exclude".as_slice(),
            b"1".as_slice(),
            b"/.engram-conflicts/".as_slice(),
            file_probe.as_bytes(),
        ] {
            non_utf8_negation.extend_from_slice(field);
            non_utf8_negation.push(0);
        }

        let (dir_ignored, file_ignored, overriding) =
            parse_check_ignore_z_output(&non_utf8_negation, dir_probe, file_probe);
        assert!(
            !dir_ignored,
            "non-UTF-8 negation pattern must never be credited as ignoring {dir_probe}"
        );
        assert!(file_ignored);
        let rule = overriding.expect("non-UTF-8 negation must produce an overriding diagnostic");
        assert!(rule.contains(".gitignore:2:!["), "got diagnostic: {rule}");
        assert!(rule.contains(dir_probe), "got diagnostic: {rule}");
    }
}
