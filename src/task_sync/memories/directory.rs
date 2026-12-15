//! Bounded memory files in the existing admitted task-data checkout.

use super::{FORMAT, Head, KeyHistory, ObjectId, Revision, validate_key};
use crate::task_sync::{
    data_worktree::{AdmittedRead, DataWorktree, ReadSelection},
    setup::PrivateDirectory,
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, io::Write, path::Path};

const FILE_LIMIT: usize = 1024 * 1024;
const TREE_LIMIT: usize = 128 * 1024 * 1024;
const ENTRY_LIMIT: usize = 100_000;
const CHECK_IGNORE_CHUNK_BYTES: usize = 512 * 1024;
pub(crate) const MAX_KEYS: usize = ENTRY_LIMIT;
pub(crate) const MAX_TREE_BYTES: usize = TREE_LIMIT;
pub(in crate::task_sync) const INTERRUPTED_PUBLICATION_REMEDY: &str = "finish the interrupted publication with `engram task-sync export DIRECTORY --rebuild --include-memories --memory-recovery-basis OWN_EXPORT` (where DIRECTORY is this checkout's .engram folder; keep the original selection and `--branch` options if used)";
mod recovery;

#[cfg(test)]
thread_local! {
    pub(crate) static BEFORE_MEMORY_WRITE: std::cell::Cell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::Cell::new(None) };
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct HeadDocument {
    format: String,
    project_id: crate::ProjectId,
    key: String,
    head: Head,
}

/// Find interrupted memory publication before task export can confirm or write.
pub(crate) fn require_no_pending_publication(data: &DataWorktree) -> Result<()> {
    let folder = data.checkout.join(".engram");
    if !folder.try_exists()? {
        return Ok(());
    }
    let root = PrivateDirectory::open(&folder).context(
        "failed to open .engram/ while checking pending memory publication; preserve any loose files, restore the committed .engram/ directory from data HEAD, and retry export",
    )?;
    match root.dir().symlink_metadata("memories") {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(anyhow::Error::from(error).context(
                "failed to inspect .engram/memories while checking pending memory publication; preserve any loose memory edits, restore the committed memory component from data HEAD, and retry export",
            ));
        }
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
            return Err(crate::task_sync::TaskSyncRefusal::MemoryExportComponentChanged
                .invalid(
                    "memory_export_component_changed: .engram/memories is not an ordinary directory. Preserve any loose memory edits, then restore the committed memory component from data HEAD and retry.",
                )
                .into());
        }
        Ok(_) => {}
    }
    let Some(memories) = optional_child(&root, Path::new("memories")).context(
        "failed to open .engram/memories while checking pending memory publication; preserve any loose memory edits, restore the committed memory component from data HEAD, and retry export",
    )? else {
        return Ok(());
    };
    for key in memories.names(ENTRY_LIMIT).context(
        "failed to list .engram/memories while checking pending memory publication; preserve any loose memory edits, restore the committed memory component from data HEAD, and retry export",
    )? {
        let directory = open_memory_key_dir(&memories, &key)?;
        if directory
            .names(ENTRY_LIMIT)
            .with_context(|| {
                format!(
                    "failed to list .engram/memories/{}/ while checking pending memory publication; preserve any loose memory edits, restore the committed memory component from data HEAD, and retry export",
                    key.to_string_lossy()
                )
            })?
            .iter()
            .any(|name| {
                name.to_str().is_some_and(|name| {
                    name.ends_with(".pending")
                        && (name.starts_with("head-") || name.starts_with("revision-"))
                })
            })
        {
            return Err(crate::task_sync::TaskSyncRefusal::MemoryExportComponentChanged
                .invalid(format!(
                    "memory publication staging is pending; {INTERRUPTED_PUBLICATION_REMEDY}"
                ))
                .into());
        }
    }
    Ok(())
}

fn open_memory_key_dir(
    memories: &PrivateDirectory,
    key: &std::ffi::OsStr,
) -> Result<PrivateDirectory> {
    let meta = memories.dir().symlink_metadata(key).with_context(|| {
        format!(
            "failed to inspect .engram/memories/{} while checking pending memory publication; preserve any loose memory edits, restore the committed memory component from data HEAD, and retry export",
            key.to_string_lossy()
        )
    })?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(crate::task_sync::TaskSyncRefusal::MemoryExportComponentChanged
            .invalid(format!(
                "memory_export_component_changed: unexpected entry .engram/memories/{} is not an ordinary memory key directory. Preserve any loose memory edits, then restore the committed memory component from data HEAD and retry.",
                key.to_string_lossy()
            ))
            .into());
    }
    memories.child(Path::new(key)).with_context(|| {
        format!(
            "failed to open .engram/memories/{}/ while checking pending memory publication; preserve any loose memory edits, restore the committed memory component from data HEAD, and retry export",
            key.to_string_lossy()
        )
    })
}

/// Reads every selected key without following links. Import refuses unresolved
/// revision files even when Git merged their names without a text conflict.
///
/// # Errors
/// Refuses malformed, oversized, linked or structurally divergent selections.
pub fn read(data: &DataWorktree) -> Result<BTreeMap<String, KeyHistory>> {
    let held = publication_lock(data)?;
    read_locked(data, &held)
}

/// Reads under the fence held by an encompassing folder import.
///
/// # Errors
/// Refuses a different checkout fence or malformed memory selection. Standalone
/// selections also refuse worktree drift. Commands leave that check to the
/// write owner.
pub fn read_locked(
    selection: &impl ReadSelection,
    held: &PublicationLock,
) -> Result<BTreeMap<String, KeyHistory>> {
    read_locked_with_bytes(selection, held).map(|(histories, _)| histories)
}

/// [`read_locked`], with the bytes the memory files hold on disk as read, for
/// an import that counts them against the folder's size limit.
///
/// # Errors
/// As [`read_locked`].
pub fn read_locked_with_bytes(
    selection: &impl ReadSelection,
    held: &PublicationLock,
) -> Result<(BTreeMap<String, KeyHistory>, u64)> {
    let data = selection.worktree();
    held.validate(data)?;
    let selected = selection.select_read_folder(&data.checkout.join(".engram"))?;
    let root = PrivateDirectory::open(&selected)?;
    let (result, bytes) = read_root_with_bytes(&root)?;
    selection.check_read()?;
    Ok((result, u64::try_from(bytes)?))
}

/// Committed memory histories alongside the exact raw Git blob bytes read in
/// the same single batch, so preflight verifies on-disk head and retiring
/// revision bytes without spawning per-key Git processes.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CommittedBasis {
    histories: BTreeMap<String, KeyHistory>,
    blobs: BTreeMap<String, BTreeMap<String, Vec<u8>>>,
}

impl CommittedBasis {
    /// Decoded committed memory histories keyed by memory key.
    #[must_use]
    pub fn histories(&self) -> &BTreeMap<String, KeyHistory> {
        &self.histories
    }

    /// Whether the committed data HEAD holds no memory keys.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.histories.is_empty()
    }

    pub(crate) fn blobs(&self) -> &BTreeMap<String, BTreeMap<String, Vec<u8>>> {
        &self.blobs
    }
}

/// Captures the data worktree HEAD component together with its exact committed
/// raw file bytes in one bounded Git batch read, or an empty unborn basis.
///
/// # Errors
/// Refuses malformed committed memories or missing history. Standalone
/// selections also refuse worktree drift.
pub fn committed_basis(
    selection: &impl ReadSelection,
    project: &crate::ProjectId,
) -> Result<CommittedBasis> {
    let data = selection.worktree();
    selection.check_read()?;
    let (histories, blobs) = match &data.head {
        Some(head) => {
            let (histories, blobs, _) = crate::task_sync::git::read_memory_snapshot_with_blobs(
                &data.checkout,
                project,
                head,
            )?;
            (histories, blobs)
        }
        None => (BTreeMap::new(), BTreeMap::new()),
    };
    selection.check_read()?;
    Ok(CommittedBasis { histories, blobs })
}

/// Captures the data worktree HEAD component, or an unborn bootstrap basis.
/// A command reads the immutable objects at its admitted HEAD. Its write
/// owners check the selection again before acting.
///
/// # Errors
/// Refuses malformed committed memories or missing history. Standalone
/// selections also refuse worktree drift.
pub fn committed(
    selection: &impl ReadSelection,
    project: &crate::ProjectId,
) -> Result<BTreeMap<String, KeyHistory>> {
    Ok(committed_basis(selection, project)?.histories)
}

fn ensure_memory_policy(
    data: &DataWorktree,
    root: Option<&PrivateDirectory>,
    selected: &BTreeMap<String, KeyHistory>,
) -> Result<()> {
    use crate::task_sync::{data_worktree::QUERY_BOUND, git};
    if let Some(head) = &data.head {
        let entry = git::query(
            &data.checkout,
            &["ls-tree", "-z", head, "--", ".engram/.gitignore"],
            false,
            None,
            QUERY_BOUND,
        )
        .context(
            "failed to inspect committed .engram/.gitignore in data HEAD; verify Git access in the data worktree and retry export",
        )?;
        let committed = if entry.is_empty() {
            None
        } else {
            ensure!(
                entry.starts_with(b"100644 blob "),
                crate::task_sync::TaskSyncRefusal::MemoryIgnorePolicyUncommitted.invalid("memory_ignore_policy_uncommitted: committed .engram/.gitignore is not an ordinary file; replace it with an ordinary file, commit the policy, and retry export")
            );
            Some(
                git::query(
                    &data.checkout,
                    &["show", &format!("{head}:.engram/.gitignore")],
                    false,
                    None,
                    QUERY_BOUND,
                )
                .map_err(|error| {
                    if matches!(
                        error.downcast_ref::<git::QueryFailure>(),
                        Some(git::QueryFailure::OutputLimit)
                    ) {
                        error.context(format!(
                            "Git admission output exceeded byte bound while reading committed .engram/.gitignore at {head} (limit {FILE_LIMIT} bytes); reduce .engram/.gitignore on the data branch below 1 MiB and commit the repair before retrying export"
                        ))
                    } else {
                        error.context(format!(
                            "failed to read committed .engram/.gitignore at {head}; verify Git access in the data worktree and retry export"
                        ))
                    }
                })?,
            )
        };
        let on_disk_gitignore = match root {
            Some(root) => root
                .read_bounded(Path::new(".gitignore"), FILE_LIMIT)
                .with_context(|| {
                    if committed.is_some() {
                        format!(
                            "failed to read on-disk .engram/.gitignore (limit {FILE_LIMIT} bytes); preserve any loose edits outside .engram/, restore committed .engram/.gitignore from data HEAD, and retry export"
                        )
                    } else {
                        format!(
                            "failed to read on-disk .engram/.gitignore (limit {FILE_LIMIT} bytes); preserve any loose edits and move the loose .engram/.gitignore out of .engram/ (data HEAD has no committed .engram/.gitignore), then retry export"
                        )
                    }
                })?,
            None => None,
        };
        ensure!(
            on_disk_gitignore == committed,
            crate::task_sync::TaskSyncRefusal::MemoryIgnorePolicyUncommitted.invalid("memory_ignore_policy_uncommitted: on-disk .engram/.gitignore differs from committed data HEAD; commit or restore the explicit memory policy block before export")
        );
    }
    let mut paths = Vec::new();
    for (key, history) in selected {
        for name in std::iter::once("head.json".to_owned())
            .chain(history.revisions.keys().map(|id| format!("{id}.json")))
        {
            paths.push(format!(".engram/memories/{key}/{name}"));
        }
    }
    for_each_nul_chunk(&paths, CHECK_IGNORE_CHUNK_BYTES, |bytes| {
        let ignored = git::query(
            &data.checkout,
            &["check-ignore", "--no-index", "-z", "--stdin"],
            true,
            Some(bytes),
            QUERY_BOUND,
        )
        .context(
            "memory ignore-policy check (`git check-ignore`) failed; verify Git access in the data worktree and retry export",
        )?;
        ensure!(
            ignored.is_empty(),
            crate::task_sync::TaskSyncRefusal::MemoryIgnorePolicyExcludesTree.invalid("memory_ignore_policy_excludes_tree: git check-ignore excludes selected memory files; explicitly update and commit the .engram/.gitignore memory allowlist, then retry export (see the memory profile documentation)")
        );
        Ok(())
    })?;
    Ok(())
}

fn for_each_nul_chunk(
    paths: &[String],
    max_chunk_bytes: usize,
    mut visit: impl FnMut(&[u8]) -> Result<()>,
) -> Result<()> {
    let mut chunk = Vec::new();
    for path in paths {
        let entry_len = path.len().saturating_add(1);
        ensure!(
            entry_len <= max_chunk_bytes,
            "memory path {path} exceeds the ignore-policy check limit ({max_chunk_bytes} bytes); shorten the key name before retrying export"
        );
        if !chunk.is_empty() && chunk.len() + entry_len > max_chunk_bytes {
            visit(&chunk)?;
            chunk.clear();
        }
        chunk.extend_from_slice(path.as_bytes());
        chunk.push(0);
    }
    if !chunk.is_empty() {
        visit(&chunk)?;
    }
    Ok(())
}

/// Performs all memory publication admission before any shared-file write.
///
/// # Errors
/// Refuses a changed basis, unsafe policy/content, invalid recovery evidence,
/// immutable rewrites and combined task/memory size or project mismatches.
pub fn preflight(
    selection: &impl ReadSelection,
    basis: &BTreeMap<String, KeyHistory>,
    selected: &BTreeMap<String, KeyHistory>,
    recovering: bool,
    tasks: &crate::task_sync::TaskTree,
    profile: &crate::task_sync::progress::ExportProfile,
) -> Result<()> {
    let task_bytes = crate::task_sync::directory::memory_export_task_bytes(tasks, profile)?;
    preflight_component(
        selection,
        basis,
        selected,
        recovering,
        &tasks.project.project_id,
        Some(task_bytes),
    )
    .map(drop)
}

/// Validate a memory selection against its committed basis in memory without
/// reading or touching any shared data worktree on disk, returning the total
/// encoded byte size of the memory component.
pub(crate) fn preflight_component_in_memory(
    basis: &BTreeMap<String, KeyHistory>,
    selected: &BTreeMap<String, KeyHistory>,
    project: &crate::ProjectId,
    task_bytes: Option<usize>,
) -> Result<u64> {
    ensure!(
        selected.len() <= MAX_KEYS,
        "memory key count limit exceeded (maximum {MAX_KEYS} keys); reduce the number of committed memory keys on the data branch before retrying export"
    );
    let mut total = 0_usize;
    for (key, history) in selected {
        history.validate()?;
        ensure!(
            key == &history.key && history.project_id == *project,
            "memory publication project/key mismatch for key {key}; select the matching Engram project and data branch before retrying export"
        );
        ensure!(
            history.revisions.len().saturating_add(1) <= ENTRY_LIMIT,
            "memory key file count limit exceeded for key {key} (maximum {ENTRY_LIMIT} files); use a new memory key or reduce revision files for key {key} on the data branch before retrying export"
        );
        let head = serde_json::to_vec_pretty(&HeadDocument {
            format: FORMAT.into(),
            project_id: history.project_id.clone(),
            key: key.clone(),
            head: history.head.clone(),
        })?;
        ensure!(
            head.len() <= FILE_LIMIT,
            "memory head exceeds 1 MiB for key {key}; shorten memory head metadata or use a new memory key before retrying export"
        );
        total = total
            .checked_add(head.len())
            .context("memory publication byte overflow")?;
        for revision in history.revisions.values() {
            let bytes = serde_json::to_vec_pretty(revision)?;
            ensure!(
                bytes.len() <= FILE_LIMIT,
                "memory revision exceeds 1 MiB for key {key}; shorten the memory body so each revision fits within 1 MiB before retrying export"
            );
            total = total
                .checked_add(bytes.len())
                .context("memory publication byte overflow")?;
        }
    }
    ensure!(
        total <= TREE_LIMIT,
        "memory component exceeds 128 MiB; reduce the memory component size on the data branch so it fits within 128 MiB before retrying export"
    );
    if let Some(task_bytes) = task_bytes {
        ensure!(
            total
                .checked_add(task_bytes)
                .is_some_and(|combined| combined <= TREE_LIMIT),
            "combined task and memory tree exceeds 128 MiB; reduce tasks or memory data so the combined .engram tree fits within 128 MiB before retrying export"
        );
    }
    for (key, old) in basis {
        old.validate()?;
        let new = selected.get(key).with_context(|| {
            format!(
                "memory export cannot omit a selected key ({key}); keep all committed memory keys in the export selection or pass --retire-unseen {key} before retrying"
            )
        })?;
        ensure!(
            old.project_id == *project,
            "memory basis project mismatch for key {key}; select the matching Engram project and data branch before retrying export"
        );
        if matches!(old.head, Head::Tombstone { .. }) {
            ensure!(
                old == new,
                "permanent tombstone cannot be replaced for key {key}; keep the retired tombstone unchanged or use a new memory key before retrying export"
            );
        }
        for (id, revision) in &old.revisions {
            if let Some(value) = new.revisions.get(id) {
                ensure!(
                    value == revision,
                    "immutable shared revision bytes changed for key {key}; preserve any loose edits, restore the committed revision file from the data branch, and retry export"
                );
            }
        }
    }
    Ok(u64::try_from(total)?)
}

/// Compute exact memory file postimages relative to `.engram/` purely from the
/// committed basis and selected histories without touching any worktree.
pub(crate) fn publication_changes_in_memory(
    basis: &BTreeMap<String, KeyHistory>,
    selected: &BTreeMap<String, KeyHistory>,
) -> Result<BTreeMap<String, Option<String>>> {
    let mut changes = BTreeMap::new();
    for (key, history) in selected {
        validate_key(key)?;
        let previous = basis.get(key);
        let head = serde_json::to_string_pretty(&HeadDocument {
            format: FORMAT.into(),
            project_id: history.project_id.clone(),
            key: key.clone(),
            head: history.head.clone(),
        })?;
        if previous.is_none_or(|previous| previous.head != history.head) {
            changes.insert(format!("memories/{key}/head.json"), Some(head));
        }
        for (id, revision) in &history.revisions {
            if previous.is_none_or(|previous| !previous.revisions.contains_key(id)) {
                changes.insert(
                    format!("memories/{key}/{id}.json"),
                    Some(serde_json::to_string_pretty(revision)?),
                );
            }
        }
        if let Some(previous) = previous {
            for id in previous.revisions.keys() {
                if !history.revisions.contains_key(id) {
                    changes.insert(format!("memories/{key}/{id}.json"), None);
                }
            }
        }
    }
    Ok(changes)
}

/// [`preflight`] for an export whose task files are written and sized by
/// their own incremental route: every memory admission check, and the
/// combined size only when `task_bytes` is given. Returns the bytes of the
/// selected memory component, for the task route's size limit.
///
/// # Errors
/// As [`preflight`], with worktree drift checked here only for standalone
/// selections. A command leaves that check to the write owner.
pub fn preflight_component(
    selection: &impl ReadSelection,
    basis: &BTreeMap<String, KeyHistory>,
    selected: &BTreeMap<String, KeyHistory>,
    recovering: bool,
    project: &crate::ProjectId,
    task_bytes: Option<usize>,
) -> Result<u64> {
    preflight_component_with_blobs(
        selection, basis, None, selected, recovering, project, task_bytes,
    )
}

pub(crate) fn preflight_component_with_blobs(
    selection: &impl ReadSelection,
    basis: &BTreeMap<String, KeyHistory>,
    committed_blobs: Option<&BTreeMap<String, BTreeMap<String, Vec<u8>>>>,
    selected: &BTreeMap<String, KeyHistory>,
    recovering: bool,
    project: &crate::ProjectId,
    task_bytes: Option<usize>,
) -> Result<u64> {
    let data = selection.worktree();
    selection.check_read()?;
    let mut total = 0_usize;
    for (key, history) in selected {
        history.validate()?;
        ensure!(
            key == &history.key && history.project_id == *project,
            "memory publication project/key mismatch for key {key}; select the matching Engram project and data branch before retrying export"
        );
        let head = serde_json::to_vec_pretty(&HeadDocument {
            format: FORMAT.into(),
            project_id: history.project_id.clone(),
            key: key.clone(),
            head: history.head.clone(),
        })?;
        ensure!(
            head.len() <= FILE_LIMIT,
            "memory head exceeds 1 MiB for key {key}; shorten memory head metadata or use a new memory key before retrying export"
        );
        total = total
            .checked_add(head.len())
            .context("memory publication byte overflow")?;
        for (id, revision) in &history.revisions {
            let name = format!("{id}.json");
            let len = match committed_blobs
                .and_then(|blobs| blobs.get(key))
                .and_then(|files| files.get(&name))
            {
                Some(committed) => committed.len(),
                None => serde_json::to_vec_pretty(revision)?.len(),
            };
            ensure!(
                len <= FILE_LIMIT,
                "memory revision exceeds 1 MiB for key {key} ({name}); shorten the memory body so each revision fits within 1 MiB before retrying export"
            );
            total = total
                .checked_add(len)
                .context("memory publication byte overflow")?;
        }
    }
    if let Some(task_bytes) = task_bytes {
        ensure!(
            total
                .checked_add(task_bytes)
                .is_some_and(|combined| combined <= TREE_LIMIT),
            "combined task and memory tree exceeds 128 MiB; reduce tasks or memory data so the combined .engram tree fits within 128 MiB before retrying export"
        );
    }
    for (key, old) in basis {
        old.validate()?;
        let new = selected.get(key).with_context(|| {
            format!(
                "memory export cannot omit a selected key ({key}); keep all committed memory keys in the export selection or pass --retire-unseen {key} before retrying"
            )
        })?;
        ensure!(
            old.project_id == *project,
            "memory basis project mismatch for key {key}; select the matching Engram project and data branch before retrying export"
        );
        if matches!(old.head, Head::Tombstone { .. }) {
            ensure!(
                old == new,
                "permanent tombstone cannot be replaced for key {key}; keep the retired tombstone unchanged or use a new memory key before retrying export"
            );
        }
        for (id, revision) in &old.revisions {
            if let Some(value) = new.revisions.get(id) {
                ensure!(
                    value == revision,
                    "immutable shared revision bytes changed for key {key}; preserve any loose edits, restore the committed revision file from the data branch, and retry export"
                );
            }
        }
    }
    let path = selection.select_read_folder(&data.checkout.join(".engram"))?;
    let root = if path.exists() {
        Some(PrivateDirectory::open(&path).context(
            "failed to open .engram/; preserve any loose files, restore the committed .engram/ directory from data HEAD, and retry export",
        )?)
    } else {
        None
    };
    ensure_memory_policy(data, root.as_ref(), selected)?;
    match root {
        Some(root) if recovering => {
            recovery::validate(&root, basis, committed_blobs, selected)?;
        }
        Some(root) => {
            let on_disk = read_root_for_capability(&root, true, MemoryRootContext::LiveWorktree)
                .map_err(|error| -> anyhow::Error {
                    if error.is::<crate::storage::StoreError>() || error.is::<std::io::Error>() {
                        error
                    } else {
                        crate::task_sync::TaskSyncRefusal::MemoryExportComponentChanged
                            .invalid(format!(
                                "memory_export_component_changed: on-disk memory tree could not be admitted against the committed basis ({error:#}). Preserve any loose memory edits, then restore the committed memory component and retry export."
                            ))
                            .into()
                    }
                })?;
            ensure!(
                on_disk.0 == *basis,
                crate::task_sync::TaskSyncRefusal::MemoryExportComponentChanged.invalid(
                    "memory_export_component_changed: on-disk memory tree differs from the committed basis. Preserve any loose memory edits, then restore the committed memory component and retry export."
                )
            );
            ensure_head_bytes(&root, basis, committed_blobs)?;
            ensure_revision_bytes(&root, basis, selected, committed_blobs)?;
        }
        None => ensure!(
            basis.is_empty(),
            crate::task_sync::TaskSyncRefusal::MemoryExportComponentMissing.invalid("memory_export_component_missing: data folder is missing while committed data HEAD holds a memory component; restore the committed .engram folder from data HEAD and retry export")
        ),
    }
    selection.check_read()?;
    Ok(u64::try_from(total)?)
}

/// The exact memory paths and postimages the admitted publication will
/// change, for confirming a combined task and memory commit later.
///
/// # Errors
/// Refuses invalid selections or unsafe or unreadable memory paths.
pub fn publication_changes(
    data: &DataWorktree,
    basis: &BTreeMap<String, KeyHistory>,
    selected: &BTreeMap<String, KeyHistory>,
    recovering: bool,
) -> Result<BTreeMap<String, Option<String>>> {
    publication_changes_with_blobs(data, basis, None, selected, recovering)
}

pub(crate) fn publication_changes_with_blobs(
    data: &DataWorktree,
    basis: &BTreeMap<String, KeyHistory>,
    committed_blobs: Option<&BTreeMap<String, BTreeMap<String, Vec<u8>>>>,
    selected: &BTreeMap<String, KeyHistory>,
    recovering: bool,
) -> Result<BTreeMap<String, Option<String>>> {
    let folder = data.select_admitted_folder(&data.checkout.join(".engram"))?;
    let memories = if folder.exists() {
        optional_child(
            &PrivateDirectory::open(&folder).context(
                "failed to open .engram/; preserve any loose files, restore the committed .engram/ directory from data HEAD, and retry export",
            )?,
            Path::new("memories"),
        )
        .context(
            "failed to open .engram/memories/; preserve any loose memory edits, restore the committed memory component from data HEAD, and retry export",
        )?
    } else {
        None
    };
    let mut changes = BTreeMap::new();
    for (key, history) in selected {
        validate_key(key)?;
        let previous = basis.get(key);
        let head = serde_json::to_string_pretty(&HeadDocument {
            format: FORMAT.into(),
            project_id: history.project_id.clone(),
            key: key.clone(),
            head: history.head.clone(),
        })?;
        let path = format!("memories/{key}/head.json");
        let directory = match &memories {
            Some(memories) => optional_child(memories, Path::new(key)).with_context(|| {
                format!(
                    "failed to open .engram/memories/{key}/; preserve any loose memory edits, restore the committed memory component from data HEAD, and retry export"
                )
            })?,
            None => None,
        };
        let existing = match &directory {
            Some(directory) => directory
                .read_bounded(Path::new("head.json"), FILE_LIMIT)
                .with_context(|| {
                    format!(
                        "failed to read .engram/memories/{key}/head.json (limit {FILE_LIMIT} bytes); preserve any loose edits outside .engram/memories/, restore the committed memory component from data HEAD, and retry export"
                    )
                })?,
            None => None,
        };
        if previous.is_none_or(|previous| previous.head != history.head)
            || existing.as_deref() != Some(head.as_bytes())
        {
            changes.insert(path, Some(head));
        }
        for (id, revision) in &history.revisions {
            let is_new = previous.is_none_or(|previous| !previous.revisions.contains_key(id));
            if !is_new && !recovering {
                continue;
            }
            let name = format!("{id}.json");
            // Recovery preflight already admitted this retained history.
            // Its writer will restore a missing revision to these exact bytes.
            let restores_missing = if !is_new && let Some(directory) = &directory {
                match directory.dir().symlink_metadata(&name) {
                    Ok(_) => false,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
                    Err(error) => {
                        return Err(anyhow::Error::from(error).context(format!(
                            "failed to inspect .engram/memories/{key}/{name}; preserve any loose memory edits, restore the committed memory component from data HEAD, and retry export"
                        )));
                    }
                }
            } else {
                false
            };
            if is_new || restores_missing {
                let postimage = if restores_missing
                    && let Some(committed) = committed_blobs
                        .and_then(|blobs| blobs.get(key))
                        .and_then(|files| files.get(&name))
                {
                    std::str::from_utf8(committed)
                        .context("committed memory revision is not UTF-8")?
                        .to_owned()
                } else {
                    serde_json::to_string_pretty(revision)?
                };
                changes.insert(format!("memories/{key}/{name}"), Some(postimage));
            }
        }
        if let Some(previous) = previous {
            for id in previous.revisions.keys() {
                if !history.revisions.contains_key(id) {
                    changes.insert(format!("memories/{key}/{id}.json"), None);
                }
            }
        }
    }
    Ok(changes)
}

fn optional_child(root: &PrivateDirectory, name: &Path) -> Result<Option<PrivateDirectory>> {
    match root.child(name) {
        Ok(child) => Ok(Some(child)),
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

/// Each committed memory head already on disk holds exact committed bytes,
/// catching Git-normalized line-ending or formatting edits that `git status`
/// does not report without spawning per-key Git processes.
fn ensure_head_bytes(
    root: &PrivateDirectory,
    basis: &BTreeMap<String, KeyHistory>,
    committed_blobs: Option<&BTreeMap<String, BTreeMap<String, Vec<u8>>>>,
) -> Result<()> {
    if basis.is_empty() {
        return Ok(());
    }
    let absent = |error: &anyhow::Error| {
        error
            .downcast_ref::<std::io::Error>()
            .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound)
    };
    let memories = match root.child(Path::new("memories")) {
        Ok(child) => child,
        Err(error) if absent(&error) => return Ok(()),
        Err(error) => {
            return Err(error.context(
                "failed to open .engram/memories/ while verifying committed heads; preserve any loose memory edits, restore the committed memory component from data HEAD, and retry export",
            ));
        }
    };
    for (key, history) in basis {
        let directory = match memories.child(Path::new(key)) {
            Ok(child) => child,
            Err(error) if absent(&error) => continue,
            Err(error) => {
                return Err(error.context(format!(
                    "failed to open .engram/memories/{key}/ while verifying committed heads; preserve any loose memory edits, restore the committed memory component from data HEAD, and retry export"
                )));
            }
        };
        let Some(existing) = directory
            .read_bounded(Path::new("head.json"), FILE_LIMIT)
            .with_context(|| {
                format!(
                    "failed to read .engram/memories/{key}/head.json (limit {FILE_LIMIT} bytes); preserve any loose edits outside .engram/memories/, restore the committed memory component from data HEAD, and retry export"
                )
            })?
        else {
            continue;
        };
        let expected_matches = if let Some(committed) = committed_blobs
            .and_then(|blobs| blobs.get(key))
            .and_then(|files| files.get("head.json"))
        {
            existing == *committed
        } else {
            let canonical = serde_json::to_vec_pretty(&HeadDocument {
                format: FORMAT.into(),
                project_id: history.project_id.clone(),
                key: key.clone(),
                head: history.head.clone(),
            })?;
            existing == canonical
        };
        if expected_matches {
            continue;
        }
        let eol = if existing.windows(2).any(|pair| pair == b"\r\n") {
            " It holds CRLF line endings: keep `text eol=lf` in .engram/.gitattributes and check core.autocrlf, then restore the file from the data branch."
        } else {
            " Preserve any loose edits, then restore it from the data branch."
        };
        return Err(crate::task_sync::TaskSyncRefusal::MemoryExportComponentChanged
            .invalid(format!(
                "memory_export_component_changed: memories/{key}/head.json differs byte for byte from the committed memory head, so nothing was written.{eol}"
            ))
            .into());
    }
    Ok(())
}

/// Each committed revision already on disk (whether retained or retiring)
/// matches its exact committed Git blob when available (falling back to
/// writer-canonical bytes otherwise), so valid non-writer whitespace in data
/// HEAD exports and retires cleanly while uncommitted edits still refuse.
fn ensure_revision_bytes(
    root: &PrivateDirectory,
    basis: &BTreeMap<String, KeyHistory>,
    selected: &BTreeMap<String, KeyHistory>,
    committed_blobs: Option<&BTreeMap<String, BTreeMap<String, Vec<u8>>>>,
) -> Result<()> {
    let absent = |error: &anyhow::Error| {
        error
            .downcast_ref::<std::io::Error>()
            .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound)
    };
    let memories = match root.child(Path::new("memories")) {
        Ok(child) => child,
        Err(error) if absent(&error) => return Ok(()),
        Err(error) => {
            return Err(error.context(
                "failed to open .engram/memories/ while verifying committed revisions; preserve any loose memory edits, restore the committed memory component from data HEAD, and retry export",
            ));
        }
    };
    for (key, history) in selected {
        let directory = match memories.child(Path::new(key)) {
            Ok(child) => child,
            Err(error) if absent(&error) => continue,
            Err(error) => {
                return Err(error.context(format!(
                    "failed to open .engram/memories/{key}/ while verifying committed revisions; preserve any loose memory edits, restore the committed memory component from data HEAD, and retry export"
                )));
            }
        };
        for (id, revision) in &history.revisions {
            let name = format!("{id}.json");
            let Some(existing) = directory
                .read_bounded(Path::new(&name), FILE_LIMIT)
                .with_context(|| {
                    format!(
                        "failed to read .engram/memories/{key}/{name} (limit {FILE_LIMIT} bytes); preserve any loose edits outside .engram/memories/, restore the committed memory component from data HEAD, and retry export"
                    )
                })?
            else {
                continue;
            };
            let committed = committed_blobs
                .and_then(|blobs| blobs.get(key))
                .and_then(|files| files.get(&name));
            let matches_expected = match committed {
                Some(committed) => existing == *committed,
                None => existing == serde_json::to_vec_pretty(revision)?,
            };
            if !matches_expected {
                let eol = if existing.windows(2).any(|pair| pair == b"\r\n") {
                    " It holds CRLF line endings: keep `text eol=lf` in .engram/.gitattributes and check core.autocrlf, then restore the file from the data branch."
                } else if committed.is_some() {
                    " Preserve any loose edits, then restore it from the data branch."
                } else {
                    " Preserve any loose edits, then restore the committed memory component from the data branch or remove the uncommitted revision file before retrying."
                };
                let expectation = if committed.is_some() {
                    "the committed shared revision"
                } else {
                    "the shared revision it records"
                };
                return Err(crate::task_sync::TaskSyncRefusal::MemoryExportComponentChanged
                    .invalid(format!(
                        "memory_export_component_changed: memories/{key}/{name} differs byte for byte from {expectation}, so nothing was written.{eol}"
                    ))
                    .into());
            }
        }
    }
    for (key, history) in basis {
        let directory = match memories.child(Path::new(key)) {
            Ok(child) => child,
            Err(error) if absent(&error) => continue,
            Err(error) => {
                return Err(error.context(format!(
                    "failed to open .engram/memories/{key}/ while verifying retiring revisions; preserve any loose memory edits, restore the committed memory component from data HEAD, and retry export"
                )));
            }
        };
        for (id, revision) in &history.revisions {
            if selected
                .get(key)
                .is_some_and(|next| next.revisions.contains_key(id))
            {
                continue;
            }
            let name = format!("{id}.json");
            let Some(existing) = directory
                .read_bounded(Path::new(&name), FILE_LIMIT)
                .with_context(|| {
                    format!(
                        "failed to read .engram/memories/{key}/{name} (limit {FILE_LIMIT} bytes); preserve any loose edits outside .engram/memories/, restore the committed memory component from data HEAD, and retry export"
                    )
                })?
            else {
                continue;
            };
            let matches_committed = match committed_blobs
                .and_then(|blobs| blobs.get(key))
                .and_then(|files| files.get(&name))
            {
                Some(committed) => existing == *committed,
                None => existing == serde_json::to_vec_pretty(revision)?,
            };
            if !matches_committed {
                let eol = if existing.windows(2).any(|pair| pair == b"\r\n") {
                    " It holds CRLF line endings: keep `text eol=lf` in .engram/.gitattributes and check core.autocrlf, then restore the file from the data branch."
                } else {
                    " Preserve any loose edits, then restore it from the data branch."
                };
                return Err(crate::task_sync::TaskSyncRefusal::MemoryExportComponentChanged
                    .invalid(format!(
                        "memory_export_component_changed: memories/{key}/{name} differs byte for byte from the committed revision being retired, so nothing was written.{eol}"
                    ))
                    .into());
            }
        }
    }
    Ok(())
}

/// Reads a caller-retained pre-export folder as explicit recovery evidence.
/// No host-private mapping or publication checkpoint is created.
///
/// # Errors
/// Refuses unsafe, malformed or incomplete retained memory data.
pub fn read_basis(path: &Path) -> Result<BTreeMap<String, KeyHistory>> {
    let root = PrivateDirectory::open(path).with_context(|| {
        format!(
            "failed to open memory recovery basis {}; verify the --memory-recovery-basis directory path and retry export",
            path.display()
        )
    })?;
    Ok(read_root_for_capability(&root, false, MemoryRootContext::RetainedBasis(path))?.0)
}

/// Reads only the unchanged task component while explicit memory recovery is
/// pending. Recovery separately validates every memory entry before changing it.
///
/// # Errors
/// Refuses unsafe files, unknown root entries and malformed task metadata.
pub fn read_tasks_for_recovery(
    data: &DataWorktree,
) -> Result<crate::task_sync::directory::FolderExchange> {
    Ok(crate::task_sync::directory::read_resolved_data_folder_for_memory_recovery(data)?.0)
}

/// Reads bounded caller-selected reconciliation evidence without following links.
///
/// # Errors
/// Refuses unsafe/oversized files or malformed per-key options.
pub fn read_options(path: &Path) -> Result<BTreeMap<String, super::ImportOptions>> {
    let absolute = std::path::absolute(path).with_context(|| {
        format!(
            "failed to resolve memory resolution path {}; provide an ordinary JSON file within 1 MiB for --memory-resolution and retry",
            path.display()
        )
    })?;
    let parent_path = absolute.parent().with_context(|| {
        format!(
            "memory resolution parent missing for {}; provide an ordinary JSON file within 1 MiB for --memory-resolution and retry",
            path.display()
        )
    })?;
    let parent = PrivateDirectory::open(parent_path).with_context(|| {
        format!(
            "failed to open parent directory for memory resolution file {}; provide an ordinary JSON file within 1 MiB for --memory-resolution and retry",
            path.display()
        )
    })?;
    let file_name = absolute.file_name().with_context(|| {
        format!(
            "memory resolution filename missing for {}; provide an ordinary JSON file within 1 MiB for --memory-resolution and retry",
            path.display()
        )
    })?;
    let bytes = parent
        .read_bounded(Path::new(file_name), FILE_LIMIT)
        .with_context(|| {
            format!(
                "failed to read memory resolution file {} (limit {FILE_LIMIT} bytes); provide an ordinary JSON file within 1 MiB for --memory-resolution and retry",
                path.display()
            )
        })?
        .with_context(|| {
            format!(
                "memory resolution file missing: {}; provide an ordinary JSON file within 1 MiB for --memory-resolution and retry",
                path.display()
            )
        })?;
    serde_json::from_slice(&bytes).with_context(|| {
        format!(
            "invalid JSON in memory resolution file {}; fix the per-key resolution JSON for --memory-resolution and retry",
            path.display()
        )
    })
}

#[derive(Clone, Copy)]
enum MemoryRootContext<'a> {
    LiveWorktree,
    RetainedBasis(&'a Path),
}

impl MemoryRootContext<'_> {
    fn path(self, rel: &str) -> String {
        match self {
            Self::LiveWorktree => format!(".engram/{rel}"),
            Self::RetainedBasis(root) => format!("{}/{rel}", root.display()),
        }
    }

    fn remedy(self) -> &'static str {
        match self {
            Self::LiveWorktree => {
                "preserve any loose memory edits, restore the committed memory component from data HEAD, and retry"
            }
            Self::RetainedBasis(_) => {
                "provide an intact --memory-recovery-basis copy from the matching committed data export and retry"
            }
        }
    }

    fn envelope_remedy(self) -> &'static str {
        match self {
            Self::LiveWorktree => {
                "preserve any loose edits outside .engram/, restore committed .engram/project.json from data HEAD, and retry"
            }
            Self::RetainedBasis(_) => {
                "provide an intact --memory-recovery-basis copy with a valid project.json from the matching committed data export and retry"
            }
        }
    }
}

pub(in crate::task_sync) fn read_root(
    root: &PrivateDirectory,
) -> Result<BTreeMap<String, KeyHistory>> {
    Ok(read_root_with_bytes(root)?.0)
}

pub(in crate::task_sync) fn read_root_with_bytes(
    root: &PrivateDirectory,
) -> Result<(BTreeMap<String, KeyHistory>, usize)> {
    read_root_for_capability(root, false, MemoryRootContext::LiveWorktree)
}

fn read_root_for_capability(
    root: &PrivateDirectory,
    allow_absent: bool,
    context: MemoryRootContext<'_>,
) -> Result<(BTreeMap<String, KeyHistory>, usize)> {
    let memories_path = context.path("memories");
    let remedy = context.remedy();
    match root.dir().symlink_metadata("memories") {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((BTreeMap::new(), 0)),
        Err(e) => {
            return Err(anyhow::Error::from(e)
                .context(format!("failed to inspect {memories_path}; {remedy}")));
        }
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
            anyhow::bail!("{memories_path} is not an ordinary directory; {remedy}");
        }
        Ok(_) => {}
    }
    let memories = root
        .child(Path::new("memories"))
        .with_context(|| format!("failed to open {memories_path}/; {remedy}"))?;
    let project_path = context.path("project.json");
    let envelope_remedy = context.envelope_remedy();
    let envelope_bytes = root
        .read_bounded(Path::new("project.json"), FILE_LIMIT)
        .with_context(|| {
            format!("failed to read {project_path} (limit {FILE_LIMIT} bytes); {envelope_remedy}")
        })?
        .with_context(|| {
            format!("memory profile envelope missing ({project_path}); {envelope_remedy}")
        })?;
    let envelope: serde_json::Value = serde_json::from_slice(&envelope_bytes)
        .with_context(|| format!("invalid JSON in {project_path}; {envelope_remedy}"))?;
    ensure!(
        envelope
            .get("memory_profile")
            .and_then(serde_json::Value::as_str)
            == Some(FORMAT)
            || (allow_absent && envelope.get("memory_profile").is_none()),
        "memory directory requires its versioned project capability ({project_path}); {envelope_remedy}"
    );
    let project = envelope
        .get("project")
        .and_then(|p| p.get("project_id"))
        .and_then(serde_json::Value::as_str)
        .with_context(|| {
            format!("memory profile project missing ({project_path}); {envelope_remedy}")
        })?;
    let mut result = BTreeMap::new();
    let mut total = 0usize;
    for name in memories
        .names(ENTRY_LIMIT)
        .with_context(|| format!("failed to list {memories_path}/; {remedy}"))?
    {
        let entry_path = context.path(&format!("memories/{}", name.to_string_lossy()));
        let meta = memories
            .dir()
            .symlink_metadata(&name)
            .with_context(|| format!("failed to inspect {entry_path}; {remedy}"))?;
        ensure!(
            !meta.file_type().is_symlink() && meta.is_dir(),
            "unexpected entry {entry_path} is not an ordinary memory key directory; {remedy}",
        );
        let key = name
            .to_str()
            .with_context(|| format!("non-UTF8 memory key ({entry_path}); {remedy}"))?;
        let key_path = context.path(&format!("memories/{key}"));
        validate_key(key).map_err(|error| {
            augment_memory_store_error(error.into(), |reason| {
                format!("{reason} (at {key_path}; {remedy})")
            })
        })?;
        let directory = memories
            .child(Path::new(key))
            .with_context(|| format!("failed to open {key_path}/; {remedy}"))?;
        let head_path = context.path(&format!("memories/{key}/head.json"));
        let raw = directory
            .read_bounded(Path::new("head.json"), FILE_LIMIT)
            .with_context(|| {
                format!("failed to read {head_path} (limit {FILE_LIMIT} bytes); {remedy}")
            })?
            .with_context(|| format!("memory head missing ({head_path}); {remedy}"))?;
        total = total
            .checked_add(raw.len())
            .context("memory head byte overflow")?;
        ensure!(total <= TREE_LIMIT, "memory tree exceeds 128 MiB; {remedy}");
        let head: HeadDocument = serde_json::from_slice(&raw)
            .with_context(|| format!("invalid JSON in {head_path}; {remedy}"))?;
        ensure!(
            head.format == FORMAT && head.key == key,
            "memory head format/key mismatch ({head_path}); {remedy}"
        );
        let mut revisions = BTreeMap::new();
        for filename in directory
            .names(ENTRY_LIMIT)
            .with_context(|| format!("failed to list {key_path}/; {remedy}"))?
        {
            if filename == "head.json" {
                continue;
            }
            let file_display =
                context.path(&format!("memories/{key}/{}", filename.to_string_lossy()));
            let filename = filename
                .to_str()
                .with_context(|| format!("non-UTF8 memory filename ({file_display}); {remedy}"))?;
            let rev_path = context.path(&format!("memories/{key}/{filename}"));
            let id: ObjectId = filename
                .strip_suffix(".json")
                .with_context(|| format!("unknown memory directory entry ({rev_path}); {remedy}"))?
                .parse()
                .map_err(anyhow::Error::msg)
                .with_context(|| {
                    format!("invalid memory revision filename ({rev_path}); {remedy}")
                })?;
            super::validate_id(&id).map_err(|error| {
                augment_memory_store_error(error.into(), |reason| {
                    format!("{reason} (at {rev_path}; {remedy})")
                })
            })?;
            let bytes = directory
                .read_bounded(Path::new(filename), FILE_LIMIT)
                .with_context(|| {
                    format!("failed to read {rev_path} (limit {FILE_LIMIT} bytes); {remedy}")
                })?
                .with_context(|| format!("memory revision missing ({rev_path}); {remedy}"))?;
            total = total
                .checked_add(bytes.len())
                .context("memory byte count overflow")?;
            ensure!(total <= TREE_LIMIT, "memory tree exceeds 128 MiB; {remedy}");
            let revision: Revision = serde_json::from_slice(&bytes)
                .with_context(|| format!("invalid JSON in {rev_path}; {remedy}"))?;
            ensure!(
                revision.provenance.revision_id == id,
                "memory filename/id mismatch ({rev_path}); {remedy}"
            );
            revisions.insert(id, revision);
        }
        let history = KeyHistory {
            format: head.format,
            project_id: head.project_id,
            key: head.key,
            head: head.head,
            revisions,
        };
        history.validate().map_err(|error| {
            augment_memory_store_error(error.into(), |reason| {
                format!("{reason} (at {key_path}; {remedy})")
            })
        })?;
        ensure!(
            history.project_id.0 == project,
            "memory key belongs to another project ({key_path}); {remedy}"
        );
        result.insert(key.into(), history);
    }
    ensure!(total <= TREE_LIMIT, "memory tree exceeds 128 MiB; {remedy}");
    Ok((result, total))
}

pub(super) fn augment_memory_store_error(
    error: anyhow::Error,
    augment: impl FnOnce(&str) -> String,
) -> anyhow::Error {
    if let Some(crate::storage::StoreError::InvalidProjectMemory(reason)) =
        error.downcast_ref::<crate::storage::StoreError>()
    {
        return crate::storage::StoreError::InvalidProjectMemory(augment(reason)).into();
    }
    let detail = augment(&error.to_string());
    error.context(detail)
}

pub(in crate::task_sync) fn decode_key(
    key: &str,
    documents: &BTreeMap<String, Vec<u8>>,
) -> Result<KeyHistory> {
    let (project_id, head) = decode_head(
        key,
        documents.get("head.json").with_context(|| {
            format!(
                "memory head missing for .engram/memories/{key}/head.json; restore or repair the committed memory key on the data branch, commit the repair, then retry"
            )
        })?,
    )?;
    let mut revisions = BTreeMap::new();
    for (name, bytes) in documents {
        if name == "head.json" {
            continue;
        }
        let id: ObjectId = name
            .strip_suffix(".json")
            .with_context(|| {
                format!(
                    "unknown memory file .engram/memories/{key}/{name}; remove unrecognized files under .engram/memories/{key}/ on the data branch, commit the repair, then retry"
                )
            })?
            .parse()
            .map_err(anyhow::Error::msg)
            .with_context(|| {
                format!(
                    "invalid memory revision filename .engram/memories/{key}/{name}; restore or remove the invalid file under .engram/memories/{key}/ on the data branch, commit the repair, then retry"
                )
            })?;
        let revision: Revision = serde_json::from_slice(bytes).with_context(|| {
            format!(
                "invalid memory revision JSON in .engram/memories/{key}/{name}; restore or repair the committed revision file on the data branch, commit the repair, then retry"
            )
        })?;
        ensure!(
            revision.provenance.revision_id == id,
            "memory filename/id mismatch in .engram/memories/{key}/{name}; restore or repair the committed revision file on the data branch, commit the repair, then retry"
        );
        revisions.insert(id, revision);
    }
    let history = KeyHistory {
        format: FORMAT.to_owned(),
        project_id,
        key: key.to_owned(),
        head,
        revisions,
    };
    history.validate().map_err(|error| {
        augment_memory_store_error(error.into(), |reason| {
            format!(
                "{reason} (in committed memory key .engram/memories/{key}; restore or repair the committed memory key on the data branch, commit the repair, then retry)"
            )
        })
    })?;
    Ok(history)
}

pub(in crate::task_sync) fn decode_head(
    key: &str,
    bytes: &[u8],
) -> Result<(crate::ProjectId, Head)> {
    validate_key(key).map_err(|error| {
        augment_memory_store_error(error.into(), |reason| {
            format!(
                "{reason} (for committed memory key .engram/memories/{key}; rename or remove the invalid key directory on the data branch, commit the repair, then retry)"
            )
        })
    })?;
    let head: HeadDocument = serde_json::from_slice(bytes).with_context(|| {
        format!(
            "invalid memory head JSON in .engram/memories/{key}/head.json; restore or repair the committed head file on the data branch, commit the repair, then retry"
        )
    })?;
    ensure!(
        head.key == key && head.format == FORMAT,
        "memory head format/key mismatch in .engram/memories/{key}/head.json; restore or repair the committed head file on the data branch, commit the repair, then retry"
    );
    Ok((head.project_id, head.head))
}

/// Publishes deterministic revision bytes and updates heads last. Existing UUID
/// bytes are immutable. The caller's exact selected basis is rechecked under
/// the existing file-lock primitive before publication.
///
/// # Errors
/// Refuses stale inputs, changed immutable files and unsafe paths. Failed
/// publication retains its files for explicit recovery; it never deletes a key.
pub fn write(
    data: &DataWorktree,
    basis: &BTreeMap<String, KeyHistory>,
    selected: &BTreeMap<String, KeyHistory>,
) -> Result<()> {
    write_inner(data, basis, selected, false)
}

/// Recovers only files proved to be an interrupted publication of the explicit
/// retained basis to the newly recaptured canonical selection. Unknown bytes,
/// immutable rewrites and changed selected heads refuse without mutation.
///
/// # Errors
/// Refuses unrelated files or changes, unsafe paths and invalid recovery input.
pub fn recover(
    data: &DataWorktree,
    basis: &BTreeMap<String, KeyHistory>,
    selected: &BTreeMap<String, KeyHistory>,
) -> Result<()> {
    write_inner(data, basis, selected, true)
}

/// Holds the memory publication fence across admission and all component writes.
pub struct PublicationLock {
    _held: crate::task_sync::file_lock::HeldLock,
    git_directory: std::path::PathBuf,
}

impl PublicationLock {
    pub(crate) fn validate(&self, data: &DataWorktree) -> Result<()> {
        ensure!(
            self.git_directory == data.git_directory,
            "memory publication fence belongs to another checkout"
        );
        Ok(())
    }
}

/// Acquires the checkout's memory publication fence.
///
/// # Errors
/// Refuses a concurrent publication or an unsafe Git admin path.
pub fn publication_lock(data: &DataWorktree) -> Result<PublicationLock> {
    let lock_path = data.git_directory.join("memory-sync.lock");
    let admin = PrivateDirectory::open(&data.git_directory).with_context(|| {
        format!(
            "failed to open Git admin directory {} for memory publication lock; verify data-worktree Git directory permissions and retry",
            data.git_directory.display()
        )
    })?;
    let lock = match admin.open_file(Path::new("memory-sync.lock"), true, false) {
        Ok(file) => file,
        Err(error) => {
            if error
                .downcast_ref::<std::io::Error>()
                .is_none_or(|e| e.kind() != std::io::ErrorKind::NotFound)
            {
                return Err(error.context(format!(
                    "failed to open memory publication lock {}; check permissions or remove any non-file obstruction at that path and retry",
                    lock_path.display()
                )));
            }
            admin
                .open_file(Path::new("memory-sync.lock"), true, true)
                .with_context(|| {
                    format!(
                        "failed to create memory publication lock {}; check Git admin directory permissions and retry",
                        lock_path.display()
                    )
                })?
        }
    };
    let held = crate::task_sync::file_lock::HeldLock::try_acquire(lock).map_err(
        |error| -> anyhow::Error {
            match error {
                std::fs::TryLockError::WouldBlock => crate::task_sync::TaskSyncRefusal::FolderBusy
                    .invalid(
                        "memory publication lock is held by another task-sync export or import on this data worktree; wait for it to finish and retry",
                    )
                    .into(),
                std::fs::TryLockError::Error(error) => anyhow::Error::from(error).context(format!(
                    "locking the data worktree's memory publication fence at {}; verify file-locking access and retry",
                    lock_path.display()
                )),
            }
        },
    )?;
    Ok(PublicationLock {
        _held: held,
        git_directory: data.git_directory.clone(),
    })
}

fn write_inner(
    data: &DataWorktree,
    basis: &BTreeMap<String, KeyHistory>,
    selected: &BTreeMap<String, KeyHistory>,
    recovering: bool,
) -> Result<()> {
    let held = publication_lock(data)?;
    write_locked(data, basis, selected, recovering, &held)
}

/// Publishes under a fence already held by the encompassing export.
///
/// # Errors
/// Refuses changed basis, invalid content or unsafe filesystem operations.
pub fn write_locked(
    data: &DataWorktree,
    basis: &BTreeMap<String, KeyHistory>,
    selected: &BTreeMap<String, KeyHistory>,
    recovering: bool,
    fence: &PublicationLock,
) -> Result<()> {
    fence.validate(data)?;
    data.revalidate()?;
    let (tasks, task_bytes) =
        crate::task_sync::directory::read_resolved_data_folder_for_memory_recovery(&AdmittedRead(
            data,
        ))?;
    write_admitted(
        data,
        basis,
        selected,
        recovering,
        fence,
        &tasks.tree.project.project_id,
        task_bytes,
    )
}

/// [`write_locked`] for an export whose task route already admitted the
/// folder: it gives the folder's project and the bytes its task files hold,
/// so no task file is read again.
///
/// # Errors
/// As [`write_locked`].
pub fn write_admitted(
    data: &DataWorktree,
    basis: &BTreeMap<String, KeyHistory>,
    selected: &BTreeMap<String, KeyHistory>,
    recovering: bool,
    fence: &PublicationLock,
    project: &crate::ProjectId,
    task_bytes: usize,
) -> Result<()> {
    write_admitted_with_blobs(
        data, basis, None, selected, recovering, fence, project, task_bytes,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn write_admitted_with_blobs(
    data: &DataWorktree,
    basis: &BTreeMap<String, KeyHistory>,
    committed_blobs: Option<&BTreeMap<String, BTreeMap<String, Vec<u8>>>>,
    selected: &BTreeMap<String, KeyHistory>,
    recovering: bool,
    fence: &PublicationLock,
    project: &crate::ProjectId,
    task_bytes: usize,
) -> Result<()> {
    fence.validate(data)?;
    let root = PrivateDirectory::open(
        &data.select_admitted_folder(&data.checkout.join(".engram"))?,
    )
    .context(
        "failed to open .engram/ before memory publication; preserve any loose files, restore the committed .engram/ directory from data HEAD, and retry export",
    )?;
    if let Err(error) = preflight_component_with_blobs(
        &AdmittedRead(data),
        basis,
        committed_blobs,
        selected,
        recovering,
        project,
        Some(task_bytes),
    ) {
        data.check_head()?;
        return Err(error);
    }
    for (key, old) in basis {
        old.validate()?;
        let new = selected.get(key).with_context(|| {
            format!(
                "memory export cannot omit a selected key ({key}); keep all committed memory keys in the export selection or pass --retire-unseen {key} before retrying"
            )
        })?;
        if matches!(old.head, Head::Tombstone { .. }) {
            ensure!(
                old == new,
                "permanent tombstone cannot be replaced for key {key}; keep the retired tombstone unchanged or use a new memory key before retrying export"
            );
        }
    }
    let mut total = 0usize;
    for (key, history) in selected {
        history.validate()?;
        ensure!(
            key == &history.key,
            "memory map key mismatch for key {key}; retry export after verifying the local memory selection"
        );
        let head = serde_json::to_vec_pretty(&HeadDocument {
            format: FORMAT.into(),
            project_id: history.project_id.clone(),
            key: key.clone(),
            head: history.head.clone(),
        })?;
        ensure!(
            head.len() <= FILE_LIMIT,
            "memory head exceeds 1 MiB for key {key}; shorten memory head metadata or use a new memory key before retrying export"
        );
        total = total
            .checked_add(head.len())
            .context("memory head byte overflow")?;
        for (id, revision) in &history.revisions {
            let name = format!("{id}.json");
            let len = match committed_blobs
                .and_then(|blobs| blobs.get(key))
                .and_then(|files| files.get(&name))
            {
                Some(committed) => committed.len(),
                None => serde_json::to_vec_pretty(revision)?.len(),
            };
            ensure!(
                len <= FILE_LIMIT,
                "memory revision exceeds 1 MiB for key {key} ({name}); shorten the memory body so each revision fits within 1 MiB before retrying export"
            );
            total = total
                .checked_add(len)
                .context("memory tree size overflow")?;
        }
    }
    ensure!(
        total <= TREE_LIMIT,
        "memory tree exceeds 128 MiB; reduce the memory component size on the data branch so it fits within 128 MiB before retrying export"
    );
    ensure!(
        selected
            .values()
            .chain(basis.values())
            .all(|history| history.project_id == *project),
        "memory publication belongs to another project; select the matching Engram project and data branch before retrying export"
    );
    ensure!(
        total
            .checked_add(task_bytes)
            .is_some_and(|bytes| bytes <= TREE_LIMIT),
        "combined task and memory tree exceeds 128 MiB; reduce tasks or memory data so the combined .engram tree fits within 128 MiB before retrying export"
    );
    let cleanup = if recovering {
        match recovery::validate(&root, basis, committed_blobs, selected) {
            Ok(cleanup) => cleanup,
            Err(error) => {
                data.check_head()?;
                return Err(error);
            }
        }
    } else {
        if read_root(&root)? != *basis {
            data.check_head()?;
            return Err(crate::task_sync::TaskSyncRefusal::MemoryExportComponentChanged
                .invalid("memory_export_component_changed: selected memory export basis changed; an interrupted publication requires --memory-recovery-basis")
                .into());
        }
        Vec::new()
    };
    let memories = optional_child(&root, Path::new("memories")).context(
        "failed to open .engram/memories/ before memory publication; preserve any loose memory edits, restore the committed memory component from data HEAD, and retry export",
    )?;
    #[cfg(test)]
    if let Some(hook) = BEFORE_MEMORY_WRITE.with(std::cell::Cell::take) {
        hook();
    }
    data.check_head()?;
    recovery::remove_staging(&root, cleanup)?;
    let memories = match memories {
        Some(child) => child,
        None => root.create_child(Path::new("memories")).with_context(|| {
            format!(
                "failed to create .engram/memories/ during memory publication; {INTERRUPTED_PUBLICATION_REMEDY}"
            )
        })?,
    };
    for (key, history) in selected {
        let directory = match memories.child(Path::new(key)) {
            Ok(child) => child,
            Err(error)
                if error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
            {
                memories.create_child(Path::new(key)).with_context(|| {
                    format!(
                        "failed to create .engram/memories/{key}/ during memory publication; {INTERRUPTED_PUBLICATION_REMEDY}"
                    )
                })?
            }
            Err(error) => {
                return Err(error.context(format!(
                    "failed to open .engram/memories/{key}/ during memory publication; {INTERRUPTED_PUBLICATION_REMEDY}"
                )));
            }
        };
        for (id, revision) in &history.revisions {
            let name = format!("{id}.json");
            let committed = committed_blobs
                .and_then(|blobs| blobs.get(key))
                .and_then(|files| files.get(&name));
            if let Some(existing) = directory
                .read_bounded(Path::new(&name), FILE_LIMIT)
                .with_context(|| {
                    format!(
                        "failed to read .engram/memories/{key}/{name} (limit {FILE_LIMIT} bytes); preserve any loose edits outside .engram/memories/, restore the committed memory component from data HEAD, and retry export"
                    )
                })?
            {
                let matches_expected = match committed {
                    Some(committed) => existing == *committed,
                    None => existing == serde_json::to_vec_pretty(revision)?,
                };
                ensure!(
                    matches_expected,
                    "immutable shared revision bytes changed for key {key} ({name}); preserve any loose edits, restore the committed revision file from the data branch, and retry export"
                );
            } else {
                let owned;
                let bytes = if let Some(committed) = committed {
                    committed.as_slice()
                } else {
                    owned = serde_json::to_vec_pretty(revision)?;
                    owned.as_slice()
                };
                ensure!(
                    bytes.len() <= FILE_LIMIT,
                    "memory revision exceeds 1 MiB for key {key} ({name}); shorten the memory body so each revision fits within 1 MiB before retrying export"
                );
                let pending = format!("revision-{id}.pending");
                let mut file = directory
                    .open_file(Path::new(&pending), true, true)
                    .with_context(|| {
                        format!(
                            "failed to create staged revision .engram/memories/{key}/{pending}; {INTERRUPTED_PUBLICATION_REMEDY}"
                        )
                    })?;
                file.write_all(bytes).with_context(|| {
                    format!(
                        "failed to write staged revision .engram/memories/{key}/{pending}; {INTERRUPTED_PUBLICATION_REMEDY}"
                    )
                })?;
                crate::durability::sync_file(&file).with_context(|| {
                    format!(
                        "failed to sync staged revision .engram/memories/{key}/{pending}; {INTERRUPTED_PUBLICATION_REMEDY}"
                    )
                })?;
                drop(file);
                directory
                    .dir()
                    .hard_link(&pending, directory.dir(), &name)
                    .with_context(|| {
                        format!(
                            "failed to publish revision .engram/memories/{key}/{name} from .engram/memories/{key}/{pending}; {INTERRUPTED_PUBLICATION_REMEDY}"
                        )
                    })?;
                directory
                    .dir()
                    .remove_file(&pending)
                    .with_context(|| {
                        format!(
                            "failed to clean up staged revision .engram/memories/{key}/{pending}; {INTERRUPTED_PUBLICATION_REMEDY}"
                        )
                    })?;
            }
        }
        let head = serde_json::to_vec_pretty(&HeadDocument {
            format: FORMAT.into(),
            project_id: history.project_id.clone(),
            key: key.clone(),
            head: history.head.clone(),
        })?;
        let temporary = format!("head-{}.pending", uuid::Uuid::new_v4());
        let mut file = directory
            .open_file(Path::new(&temporary), true, true)
            .with_context(|| {
                format!(
                    "failed to create staged memory head .engram/memories/{key}/{temporary}; {INTERRUPTED_PUBLICATION_REMEDY}"
                )
            })?;
        file.write_all(&head).with_context(|| {
            format!(
                "failed to write staged memory head .engram/memories/{key}/{temporary}; {INTERRUPTED_PUBLICATION_REMEDY}"
            )
        })?;
        crate::durability::sync_file(&file).with_context(|| {
            format!(
                "failed to sync staged memory head .engram/memories/{key}/{temporary}; {INTERRUPTED_PUBLICATION_REMEDY}"
            )
        })?;
        drop(file);
        directory
            .dir()
            .rename(&temporary, directory.dir(), "head.json")
            .with_context(|| {
                format!(
                    "failed to publish .engram/memories/{key}/head.json from .engram/memories/{key}/{temporary}; {INTERRUPTED_PUBLICATION_REMEDY}"
                )
            })?;
        // Only old, validated selected revision files are removed. Their Git
        // history and original canonical local histories remain unchanged.
        if let Some(old) = basis.get(key) {
            for id in old
                .revisions
                .keys()
                .filter(|id| !history.revisions.contains_key(*id))
            {
                let retired_name = format!("{id}.json");
                match directory.dir().remove_file(&retired_name) {
                    Ok(()) => {}
                    Err(error) if recovering && error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => {
                        return Err(anyhow::Error::from(error).context(format!(
                            "failed to remove retired revision .engram/memories/{key}/{retired_name}; {INTERRUPTED_PUBLICATION_REMEDY}"
                        )));
                    }
                }
            }
        }
    }
    ensure!(
        read_root(&root)? == *selected,
        "memory publication did not match selected content; preserve any loose edits outside .engram/memories/, restore the committed memory component from data HEAD, and retry export"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nul_chunking_splits_large_memory_policy_lists_on_path_boundaries() {
        let paths: Vec<String> = (0..12)
            .map(|i| format!(".engram/memories/key-{i:02}/head.json"))
            .collect();
        let mut chunks = Vec::new();
        for_each_nul_chunk(&paths, 80, |chunk| {
            assert!(chunk.len() <= 80);
            assert_eq!(chunk.last(), Some(&0));
            chunks.push(chunk.to_vec());
            Ok(())
        })
        .unwrap();
        assert!(chunks.len() > 1);
        let roundtrip: Vec<String> = chunks
            .into_iter()
            .flat_map(|chunk| {
                chunk
                    .split(|byte| *byte == 0)
                    .filter(|entry| !entry.is_empty())
                    .map(|entry| std::str::from_utf8(entry).unwrap().to_owned())
                    .collect::<Vec<_>>()
            })
            .collect();
        assert_eq!(roundtrip, paths);
    }
}
