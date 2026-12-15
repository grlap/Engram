//! Write an incremental export into the existing data folder in place.
//!
//! Only the named paths are touched: each written file goes through a
//! temporary file in the worktree's Git administration directory and is
//! renamed over its path, each removal deletes one file, and the envelope is
//! written last. A journal of the exact operations is retained in the same
//! administration directory before the folder head is recorded, so an
//! interrupted publication is finished by repeating the same operations.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{Read, Seek, Write},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use super::TaskSyncRefusal;
use crate::{CanonicalObject, ObjectId, task_sync::data_worktree::DataWorktree};

const JOURNAL: &str = "engram-task-sync-folder-write.json";
const STAGING: &str = "engram-task-sync-folder-staging";
const KEYED_JOURNAL_PREFIX: &[u8] = b"{\"header\":";

#[cfg(test)]
thread_local! {
    pub(crate) static BEFORE_EXPORT_COMPLETION: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
    static FOLDER_WRITE_PAYLOAD_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn take_folder_write_payload_reads() -> usize {
    FOLDER_WRITE_PAYLOAD_READS.with(std::cell::Cell::take)
}

/// The Git parent observed before this export wrote to the data worktree.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExportParent {
    Unborn,
    Commit(String),
}

/// The exact file operations of one export, relative to the `.engram`
/// folder: `tasks/<id>.json` or `project.json`, `None` removing a file.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FolderWrite {
    /// The local store/project journal slot used for this write.
    #[serde(skip)]
    pub owner: Option<ObjectId>,
    /// What the caller recorded before publication, compared on recovery.
    pub head: serde_json::Value,
    /// The minted record key of that head, if this journal recorded it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_id: Option<ObjectId>,
    pub files: BTreeMap<String, Option<String>>,
    /// Each written path's content fingerprint before the write, `None` for
    /// an absent file. Recovery replays only over these preimages, or over
    /// files already published, so it never overwrites a later edit.
    pub before: BTreeMap<String, Option<String>>,
    /// The recorded Git parent is required to replay or confirm an owned write.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<ExportParent>,
    /// Paths whose postimages differ from the commit named by `parent`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_paths: Option<BTreeSet<String>>,
    /// A finished publication is retained until its commit is confirmed.
    #[serde(default)]
    pub published: bool,
    /// Whether this export was requested with explicit `--rebuild`, preserved
    /// even when an unborn branch records its first head as `bootstrap`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub explicit_rebuild: bool,
    /// Postimages already admitted by the separate memory publisher.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub memory_files: BTreeMap<String, Option<String>>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct FolderWriteHeader {
    id: ObjectId,
    fingerprint: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct KeyedFolderWrite<T> {
    header: FolderWriteHeader,
    write: T,
}

pub(crate) struct FolderWriteReader {
    file: File,
    owner: Option<ObjectId>,
    path: PathBuf,
}

impl FolderWriteReader {
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn head_key(&mut self) -> Result<Option<(ObjectId, String)>> {
        // Inspect only the bounded header. An older journal without one
        // falls back to the full reader and its original validation.
        let mut prefix = Vec::with_capacity(256);
        (&mut self.file)
            .take(256)
            .read_to_end(&mut prefix)
            .with_context(|| {
                format!(
                    "failed to read retained export journal header at {}; check permissions or move/remove any non-file obstruction at that path and retry",
                    self.path.display()
                )
            })?;
        let Some(prefix) = prefix.strip_prefix(KEYED_JOURNAL_PREFIX) else {
            return Ok(None);
        };
        let mut fields =
            serde_json::Deserializer::from_slice(prefix).into_iter::<FolderWriteHeader>();
        Ok(fields.next().and_then(Result::ok).and_then(|header| {
            prefix[fields.byte_offset()..]
                .starts_with(b",\"write\":{")
                .then_some((header.id, header.fingerprint))
        }))
    }

    pub(crate) fn read(mut self) -> Result<FolderWrite> {
        self.file.rewind().with_context(|| {
            format!(
                "failed to rewind retained export journal at {}; check permissions or move/remove any non-file obstruction at that path and retry",
                self.path.display()
            )
        })?;
        #[cfg(test)]
        FOLDER_WRITE_PAYLOAD_READS.with(|count| count.set(count.get() + 1));
        let mut bytes = Vec::new();
        self.file.read_to_end(&mut bytes).with_context(|| {
            format!(
                "failed to read retained export journal at {}; check permissions or move/remove any non-file obstruction at that path and retry",
                self.path.display()
            )
        })?;
        let mut write: FolderWrite = if bytes.starts_with(KEYED_JOURNAL_PREFIX) {
            serde_json::from_slice::<KeyedFolderWrite<FolderWrite>>(&bytes)
                .with_context(|| {
                    format!(
                        "retained export journal at {} is malformed; preserve any loose folder files, restore committed .engram/ from data HEAD if needed, and rebuild the folder export with your original export options (including --include-memories, --branch, or notes flags if used)",
                        self.path.display()
                    )
                })?
                .write
        } else {
            serde_json::from_slice(&bytes).with_context(|| {
                format!(
                    "retained export journal at {} is malformed; preserve any loose folder files, restore committed .engram/ from data HEAD if needed, and rebuild the folder export with your original export options (including --include-memories, --branch, or notes flags if used)",
                    self.path.display()
                )
            })?
        };
        write.owner = self.owner;
        Ok(write)
    }
}

impl FolderWrite {
    /// Retain this write before the head it publishes is recorded.
    ///
    /// # Errors
    /// Refuses a path outside the folder layout, a preimage set that does not
    /// name exactly the written paths, and I/O failures.
    pub fn retain(&self, data: &DataWorktree) -> Result<()> {
        for path in self.files.keys() {
            relative(path)?;
        }
        anyhow::ensure!(
            self.before.keys().eq(self.files.keys()),
            "folder write preimages must name exactly its written paths"
        );
        sweep(&data.git_directory.join(STAGING))?;
        let bytes = if let Some(id) = &self.head_id {
            let fingerprint = CanonicalObject::freeze(&self.head)?
                .key()
                .as_str()
                .to_owned();
            serde_json::to_vec(&KeyedFolderWrite {
                header: FolderWriteHeader {
                    id: id.clone(),
                    fingerprint,
                },
                write: self,
            })?
        } else {
            serde_json::to_vec(self)?
        };
        let target = journal_path(data, self.owner.as_ref());
        replace(&data.git_directory, &target, &bytes)?;
        // The journal is durable before the head it replays is recorded.
        sync_parent(&target)
    }

    /// The retained write, if one was left by an interrupted export.
    ///
    /// # Errors
    /// Refuses an unreadable or malformed journal.
    pub fn pending(data: &DataWorktree, owner: Option<&ObjectId>) -> Result<Option<Self>> {
        Self::open(data, owner)?
            .map(FolderWriteReader::read)
            .transpose()
    }

    pub(crate) fn open(
        data: &DataWorktree,
        owner: Option<&ObjectId>,
    ) -> Result<Option<FolderWriteReader>> {
        let path = journal_path(data, owner);
        match fs::symlink_metadata(&path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(anyhow::Error::from(error).context(format!(
                    "failed to inspect retained export journal {}; check permissions or move/remove any non-file obstruction at that path and retry",
                    path.display()
                )));
            }
            Ok(meta) if !meta.is_file() || meta.file_type().is_symlink() => {
                anyhow::bail!(
                    "failed to open retained export journal {}: path is not an ordinary file; move or remove the non-file obstruction at that path and retry",
                    path.display()
                );
            }
            Ok(_) => {}
        }
        match File::open(&path) {
            Ok(file) => Ok(Some(FolderWriteReader {
                file,
                owner: owner.cloned(),
                path,
            })),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(anyhow::Error::from(error).context(format!(
                "failed to open retained export journal {}; check permissions or move/remove any non-file obstruction at that path and retry",
                path.display()
            ))),
        }
    }

    pub(crate) fn retained_bytes(&self, data: &DataWorktree) -> Result<Option<Vec<u8>>> {
        let path = journal_path(data, self.owner.as_ref());
        match fs::symlink_metadata(&path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(anyhow::Error::from(error).context(format!(
                    "failed to inspect retained export journal {}; check permissions or move/remove any non-file obstruction at that path and retry",
                    path.display()
                )));
            }
            Ok(meta) if !meta.is_file() || meta.file_type().is_symlink() => {
                anyhow::bail!(
                    "failed to read retained export journal {}: path is not an ordinary file; move or remove the non-file obstruction at that path and retry",
                    path.display()
                );
            }
            Ok(_) => {}
        }
        match fs::read(&path) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(anyhow::Error::from(error).context(format!(
                "failed to read retained export journal {}; check permissions or move/remove any non-file obstruction at that path and retry",
                path.display()
            ))),
        }
    }

    #[cfg(test)]
    pub(crate) fn retained_path(data: &DataWorktree, owner: Option<&ObjectId>) -> PathBuf {
        journal_path(data, owner)
    }

    pub(crate) fn restore_retained(
        &self,
        data: &DataWorktree,
        previous: Option<&[u8]>,
    ) -> Result<()> {
        if let Some(bytes) = previous {
            let target = journal_path(data, self.owner.as_ref());
            replace(&data.git_directory, &target, bytes)?;
            sync_parent(&target)
        } else {
            Self::discard(data, self.owner.as_ref())
        }
    }

    /// An older unowned slot cannot establish who may replay or remove it.
    pub(crate) fn require_no_unowned_journal(data: &DataWorktree) -> Result<()> {
        let path = journal_path(data, None);
        match fs::symlink_metadata(&path) {
            Ok(meta) if !meta.is_file() || meta.file_type().is_symlink() => {
                anyhow::bail!(
                    "failed to inspect unowned export journal {}: path is not an ordinary file; move or remove the non-file obstruction at that path and retry",
                    path.display()
                );
            }
            Ok(_) => Err(TaskSyncRefusal::IncrementalBasisUnavailable
                .invalid(format!(
                    "unowned export journal at {}; finish that interrupted export with its originating store and build",
                    path.display()
                ))
                .into()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(anyhow::Error::from(error).context(format!(
                "failed to inspect unowned export journal {}; check permissions or move/remove any non-file obstruction at that path and retry",
                path.display()
            ))),
        }
    }

    /// Apply every operation idempotently. Retain a completed export for
    /// confirmation when it has an exact expected Git parent.
    ///
    /// # Errors
    /// Refuses a changed worktree, a linked or irregular path and I/O failures.
    pub fn publish(self, data: &DataWorktree) -> Result<()> {
        self.publish_with_memories(data, || Ok(()))
    }

    pub(crate) fn publish_with_memories(
        mut self,
        data: &DataWorktree,
        publish_memories: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        self.publish_files(data)?;
        publish_memories()?;
        #[cfg(test)]
        if let Some(hook) = BEFORE_EXPORT_COMPLETION.with(|hook| hook.borrow_mut().take()) {
            hook();
        }
        if !data.publication_tip_matches()? {
            return Err(self.moved_interrupted_export(data)?);
        }
        self.published = true;
        self.retain(data)
    }

    pub(crate) fn writes_memories(&self) -> Result<bool> {
        if !self.memory_files.is_empty() {
            return Ok(true);
        }
        self.files
            .get("project.json")
            .and_then(Option::as_deref)
            .map(|bytes| super::committed_memory_envelope(bytes.as_bytes(), "retained export"))
            .transpose()
            .map(|envelope| envelope.is_some_and(|(_, capable)| capable))
    }

    pub(crate) fn restore_combined_export(&self, data: &DataWorktree) -> anyhow::Error {
        if self.parent == Some(ExportParent::Unborn) {
            return import_interrupted_root(true, data);
        }
        moved(&format!(
            "preserve the current tip and exported files, {}, then run `engram task-sync export DIRECTORY --rebuild --include-memories --memory-recovery-basis OWN_EXPORT` (where DIRECTORY is this checkout's .engram folder; keep the original selection and `--branch` options if used)",
            self.restore_original_basis()
        ))
    }

    fn restore_original_basis(&self) -> String {
        match &self.parent {
            Some(ExportParent::Commit(commit)) => {
                format!("restore the original basis at data commit {commit}")
            }
            _ => "restore the original basis".to_owned(),
        }
    }

    pub(crate) fn moved_interrupted_export(&self, data: &DataWorktree) -> Result<anyhow::Error> {
        Ok(if self.writes_memories()? {
            self.restore_combined_export(data)
        } else if self.parent == Some(ExportParent::Unborn) {
            import_interrupted_root(false, data)
        } else {
            let profile = serde_json::from_value::<crate::task_sync::progress::ExportProfile>(
                self.head["profile"].clone(),
            )
            .ok();
            let flags = crate::task_sync::data_worktree::export_command_flags(
                false,
                profile
                    .as_ref()
                    .is_some_and(|profile| profile.include_notes),
                profile
                    .as_ref()
                    .and_then(|profile| profile.origin_machine.as_deref()),
                crate::task_sync::data_worktree::custom_branch_name(&data.reference),
            );
            moved(&format!(
                "preserve the current tip and exported files, {}, then run `engram task-sync export DIRECTORY{flags}` to finish the interrupted write",
                self.restore_original_basis()
            ))
        })
    }

    /// Refuse a conflict already present anywhere in the interrupted write
    /// before replay changes any file.
    pub(crate) fn replay(self, data: &DataWorktree) -> Result<()> {
        self.validate_replay(data)?;
        self.publish(data)
    }

    pub(crate) fn validate_replay(&self, data: &DataWorktree) -> Result<()> {
        // A fresh export checked this before it was recorded; a replay checks
        // again, so it never commits less than it writes either.
        data.refuse_ignored_files(
            self.files
                .iter()
                .filter(|(_, bytes)| bytes.is_some())
                .map(|(path, _)| path.as_str()),
        )?;
        let folder = data.checkout.join(".engram");
        for directory in [&folder, &folder.join("tasks")] {
            match fs::symlink_metadata(directory) {
                Ok(_) => regular_directory(directory, "task-folder layout directory check")?,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(anyhow::Error::from(error).context(format!(
                        "task-folder layout directory check failed while inspecting {}; check permissions or move/remove any obstruction at that path and retry",
                        directory.display()
                    )));
                }
            }
        }
        for (path, bytes) in &self.files {
            self.check_preimage(&folder.join(relative(path)?), path, bytes.as_deref())?;
        }
        Ok(())
    }

    fn publish_files(&self, data: &DataWorktree) -> Result<()> {
        data.check_head()?;
        let folder = data.checkout.join(".engram");
        // A bootstrap may find no folder yet; an existing one must be ordinary.
        // Each directory's own entry is made durable in its parent before the
        // journal that could replay this write is dropped, including one an
        // interrupted attempt created without syncing it.
        for directory in [&folder, &folder.join("tasks")] {
            match fs::symlink_metadata(directory) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    fs::create_dir(directory).with_context(|| {
                        format!(
                            "task-folder layout directory check failed while creating {}; check permissions or move/remove any obstructing entry at that path and retry",
                            directory.display()
                        )
                    })?;
                }
                Err(error) => {
                    return Err(anyhow::Error::from(error).context(format!(
                        "task-folder layout directory check failed while inspecting {}; check permissions or move/remove any obstruction at that path and retry",
                        directory.display()
                    )));
                }
                Ok(_) => {}
            }
            regular_directory(directory, "task-folder layout directory check")?;
            sync_parent(directory)?;
        }
        // Removals go first, then writes that shrink a file before those that
        // grow one, so the task files never hold more tasks or bytes on the way
        // than at either end. The envelope goes last, so a shrinking envelope
        // can leave the folder at most its own size difference over that until
        // it is written; an interruption there is finished from the journal.
        let (envelope, tasks): (Vec<_>, Vec<_>) = self
            .files
            .iter()
            .partition(|(path, _)| path.as_str() == "project.json");
        let (removals, writes): (Vec<_>, Vec<_>) =
            tasks.into_iter().partition(|(_, bytes)| bytes.is_none());
        let mut writes = writes
            .into_iter()
            .map(|(path, bytes)| {
                let target = folder.join(relative(path)?);
                let old = match fs::symlink_metadata(&target) {
                    Ok(meta) => i128::from(meta.len()),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
                    Err(error) => {
                        return Err(anyhow::Error::from(error).context(format!(
                            "task-folder publish sizing check failed while inspecting {}; check permissions or move/remove any obstruction at that path and retry",
                            target.display()
                        )));
                    }
                };
                let new = i128::try_from(bytes.as_deref().map_or(0, str::len))?;
                Ok((new - old, (path, bytes)))
            })
            .collect::<Result<Vec<_>>>()?;
        writes.sort_by_key(|(growth, _)| *growth);
        let writes = writes.into_iter().map(|(_, write)| write);
        for (path, bytes) in removals.into_iter().chain(writes).chain(envelope) {
            let target = folder.join(relative(path)?);
            // Each path must still hold its preimage, or already the bytes
            // this write publishes, right before it is replaced or removed, so
            // an edit made since the export was planned is not overwritten. An
            // outside write landing between this check and the rename itself
            // is not fenced: no tool outside Engram honours its folder lock.
            self.check_preimage(&target, path, bytes.as_deref())?;
            match bytes {
                Some(bytes) => replace(&data.git_directory, &target, bytes.as_bytes())?,
                None => remove(&target)?,
            }
        }
        // The journal goes only once every rename and removal it names is
        // durable, including one an interrupted earlier attempt already made
        // and this attempt therefore found in place.
        sync_directory(&folder.join("tasks"))?;
        sync_directory(&folder)
    }

    fn check_preimage(&self, target: &Path, path: &str, bytes: Option<&str>) -> Result<()> {
        let current = fingerprint_target(target)?;
        let published = bytes.map(|bytes| fingerprint(bytes.as_bytes()));
        if current != published && self.before.get(path) != Some(&current) {
            return Err(TaskSyncRefusal::IncrementalBasisUnavailable
                .invalid(format!(
                    "the data folder's {path} changed after this export was planned; nothing more was written. Preserve that change, restore the file to what it held before, and export again"
                ))
                .into());
        }
        Ok(())
    }

    /// Drop the journal of a write whose head was never recorded; the folder
    /// was not touched before the head.
    ///
    /// # Errors
    /// Refuses I/O failures other than an absent journal.
    pub fn discard(data: &DataWorktree, owner: Option<&ObjectId>) -> Result<()> {
        let path = journal_path(data, owner);
        match fs::remove_file(&path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                Err(anyhow::Error::from(error).context(format!(
                    "failed to remove retained export journal {}; check permissions or move/remove any non-file obstruction at that path and retry",
                    path.display()
                )))
            }
            // The removal is made durable, so a crash cannot bring back a
            // journal of a write already finished or dropped.
            Ok(()) => sync_directory(&data.git_directory),
            Err(_) => Ok(()),
        }
    }
}

fn moved(reason: &str) -> anyhow::Error {
    TaskSyncRefusal::IncrementalBasisUnavailable
        .invalid(reason.to_owned())
        .into()
}

fn import_interrupted_root(combined: bool, data: &DataWorktree) -> anyhow::Error {
    let recovery = crate::task_sync::data_worktree::saved_basis_import_command_for(
        combined,
        crate::task_sync::data_worktree::custom_branch_name(&data.reference),
    );
    moved(&format!(
        "the interrupted export began on an unborn data branch; preserve the current tip and set aside any loose files, then import the clean committed folder with `{recovery}` using your saved pre-merge envelope"
    ))
}

fn journal_path(data: &DataWorktree, owner: Option<&ObjectId>) -> PathBuf {
    let name = owner.map_or_else(
        || JOURNAL.to_owned(),
        |owner| format!("engram-task-sync-folder-write-{}.json", owner.as_str()),
    );
    data.git_directory.join(name)
}

/// Only the folder's own layout: the envelope or one canonical task file.
fn relative(path: &str) -> Result<PathBuf> {
    if path == "project.json" {
        return Ok(PathBuf::from(path));
    }
    let id = path
        .strip_prefix("tasks/")
        .and_then(|name| name.strip_suffix(".json"))
        .and_then(|id| uuid::Uuid::parse_str(id).ok());
    match id {
        Some(id) if path == format!("tasks/{id}.json") => {
            Ok(Path::new("tasks").join(format!("{id}.json")))
        }
        _ => Err(TaskSyncRefusal::DestinationUnknownEntry
            .invalid("folder write names a path outside the task folder layout")
            .into()),
    }
}

fn regular_directory(path: &Path, check: &str) -> Result<()> {
    let meta = fs::symlink_metadata(path).with_context(|| {
        format!(
            "{check} failed while inspecting {}; check permissions or move/remove any obstruction at that path and retry",
            path.display()
        )
    })?;
    if !meta.is_dir() || meta.file_type().is_symlink() || reparse(&meta) {
        return Err(TaskSyncRefusal::DestinationNotDirectory
            .invalid(format!(
                "{check} failed: {} must be an ordinary directory (obstructed by a non-directory or symlink entry); move or remove the obstruction at that path and retry",
                path.display()
            ))
            .into());
    }
    Ok(())
}

fn existing_file(path: &Path, check: &str) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() && !meta.file_type().is_symlink() && !reparse(&meta) => Ok(true),
        Ok(_) => Err(TaskSyncRefusal::DestinationNotFile
            .invalid(format!(
                "{check} failed: {} must be an ordinary file (obstructed by a directory, symlink, or non-file entry); move or remove the obstruction at that path and retry",
                path.display()
            ))
            .into()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(anyhow::Error::from(error).context(format!(
            "{check} failed while inspecting {}; check permissions or move/remove any obstruction at that path and retry",
            path.display()
        ))),
    }
}

/// A file's content fingerprint, the same comparison the export records as
/// each path's preimage: `None` for an absent file.
fn fingerprint(bytes: &[u8]) -> String {
    crate::ObjectId::from_canonical_bytes(bytes).to_string()
}

fn fingerprint_target(target: &Path) -> Result<Option<String>> {
    if !existing_file(target, "task-folder preimage check")? {
        return Ok(None);
    }
    let len = fs::metadata(target)
        .with_context(|| {
            format!(
                "task-folder preimage check failed while inspecting {}; verify permissions and retry",
                target.display()
            )
        })?
        .len();
    if len > super::MAX_FILE_BYTES {
        return Err(TaskSyncRefusal::DestinationFileLimit
            .invalid(format!(
                "task-folder preimage check failed: {} is larger than the per-file limit ({len} bytes > {} bytes); restore or reduce the oversized file in the data worktree and retry",
                target.display(),
                super::MAX_FILE_BYTES
            ))
            .into());
    }
    let bytes = fs::read(target).with_context(|| {
        format!(
            "task-folder preimage check failed while reading {}; verify permissions and retry",
            target.display()
        )
    })?;
    Ok(Some(fingerprint(&bytes)))
}

/// Write `bytes` beside nothing in the folder: stage the file in the
/// administration directory, sync it, and rename it over `target`. The
/// caller syncs the folder's directories before it drops the journal.
fn replace(administration: &Path, target: &Path, bytes: &[u8]) -> Result<()> {
    // Only a file of the same length is read whole to compare it.
    if existing_file(target, "task-folder write target check")?
        && fs::metadata(target)
            .with_context(|| {
                format!(
                    "task-folder write target check failed while inspecting {}; verify permissions and retry",
                    target.display()
                )
            })?
            .len()
            == bytes.len() as u64
        && fs::read(target).with_context(|| {
            format!(
                "task-folder write target check failed while reading {}; verify permissions and retry",
                target.display()
            )
        })? == bytes
    {
        return Ok(());
    }
    let staging = administration.join(STAGING);
    match fs::symlink_metadata(&staging) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir_all(&staging).with_context(|| {
                format!(
                    "export journal staging directory check failed while creating {}; verify Git admin directory permissions or move/remove any obstructing entry at that path and retry",
                    staging.display()
                )
            })?;
        }
        Err(error) => {
            return Err(anyhow::Error::from(error).context(format!(
                "export journal staging directory check failed while inspecting {}; check permissions or move/remove any obstruction at that path and retry",
                staging.display()
            )));
        }
        Ok(_) => {}
    }
    regular_directory(&staging, "export journal staging directory check")?;
    let temporary = staging.join(uuid::Uuid::now_v7().to_string());
    let result = (|| {
        let mut file = fs::File::create_new(&temporary).with_context(|| {
            format!(
                "export journal staging write check failed while creating temporary file {}; verify Git admin directory permissions and retry",
                temporary.display()
            )
        })?;
        file.write_all(bytes).with_context(|| {
            format!(
                "export journal staging write check failed while writing temporary file {}; verify disk space and permissions and retry",
                temporary.display()
            )
        })?;
        crate::durability::sync_file(&file).with_context(|| {
            format!(
                "export journal staging write check failed while syncing temporary file {}; verify disk and filesystem health and retry",
                temporary.display()
            )
        })?;
        drop(file);
        fs::rename(&temporary, target).with_context(|| {
            format!(
                "task-folder publish check failed while replacing {} from staging; check permissions or move/remove any obstruction at that path and retry",
                target.display()
            )
        })
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

/// The caller syncs the folder's directories before it drops the journal.
fn remove(target: &Path) -> Result<()> {
    if existing_file(target, "task-folder removal target check")? {
        fs::remove_file(target).with_context(|| {
            format!(
                "task-folder removal target check failed while removing {}; check permissions or move/remove any obstruction at that path and retry",
                target.display()
            )
        })?;
    }
    Ok(())
}

/// Make a rename or removal durable: on Unix a directory entry survives a
/// power loss only once its directory is synced.
fn sync_parent(target: &Path) -> Result<()> {
    match target.parent() {
        Some(parent) => sync_directory(parent),
        None => Ok(()),
    }
}

#[cfg(unix)]
fn sync_directory(directory: &Path) -> Result<()> {
    let dir = fs::File::open(directory).with_context(|| {
        format!(
            "task-folder durability sync check failed while opening {}; verify directory permissions and retry",
            directory.display()
        )
    })?;
    crate::durability::sync_file(&dir).with_context(|| {
        format!(
            "task-folder durability sync check failed while syncing {}; verify disk and filesystem health and retry",
            directory.display()
        )
    })?;
    Ok(())
}

#[cfg(not(unix))]
#[allow(
    clippy::unnecessary_wraps,
    reason = "the Unix form can fail, and the callers propagate either way"
)]
fn sync_directory(_: &Path) -> Result<()> {
    Ok(())
}

/// Remove the temporary files an interrupted write left in the staging
/// directory. The folder lock is held, so no other write is staging there.
fn sweep(staging: &Path) -> Result<()> {
    match fs::symlink_metadata(staging) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(anyhow::Error::from(error).context(format!(
                "export journal staging directory check failed while inspecting {}; check permissions or move/remove any obstruction at that path and retry",
                staging.display()
            )));
        }
        Ok(_) => {}
    }
    regular_directory(staging, "export journal staging directory check")?;
    for entry in fs::read_dir(staging).with_context(|| {
        format!(
            "export journal staging directory check failed while listing {}; check permissions or move/remove any obstruction at that path and retry",
            staging.display()
        )
    })? {
        let entry = entry.with_context(|| {
            format!(
                "export journal staging directory check failed while reading entries in {}; check permissions and retry",
                staging.display()
            )
        })?;
        let staged = entry
            .file_name()
            .to_str()
            .is_some_and(|name| uuid::Uuid::parse_str(name).is_ok());
        let entry_path = entry.path();
        if staged && existing_file(&entry_path, "export journal staging entry check")? {
            fs::remove_file(&entry_path).with_context(|| {
                format!(
                    "export journal staging entry check failed while removing stale temporary file {}; check permissions or remove that entry and retry",
                    entry_path.display()
                )
            })?;
        }
    }
    Ok(())
}

#[cfg(windows)]
fn reparse(meta: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    meta.file_attributes() & 0x400 != 0
}

#[cfg(not(windows))]
fn reparse(_: &fs::Metadata) -> bool {
    false
}

#[cfg(test)]
mod interrupted_remedy_tests {
    use super::*;

    fn dummy_write(parent: ExportParent, writes_memories: bool) -> FolderWrite {
        let mut memory_files = BTreeMap::new();
        if writes_memories {
            memory_files.insert("memories/rule/head.json".to_owned(), Some("{}".to_owned()));
        }
        FolderWrite {
            owner: None,
            head_id: None,
            head: serde_json::json!({
                "profile": {
                    "include_notes": true,
                    "origin_machine": "host-a"
                }
            }),
            parent: Some(parent),
            commit_paths: None,
            before: BTreeMap::new(),
            files: BTreeMap::new(),
            memory_files,
            published: false,
            explicit_rebuild: false,
        }
    }

    #[test]
    fn interrupted_export_remedies_preserve_branch_profile_and_shell_safety() {
        let owned = tempfile::tempdir().unwrap();
        let init = std::process::Command::new("git")
            .arg("-C")
            .arg(owned.path())
            .arg("init")
            .output()
            .unwrap();
        assert!(init.status.success());
        let project = crate::ProjectId("interrupted-remedy-fixture".to_owned());
        let marker = owned.path().join(".engram-project");
        fs::write(&marker, format!("{}\n", project.0)).unwrap();
        crate::task_sync::data_worktree::initialize(&marker, &project, "engram-data").unwrap();
        let mut data = DataWorktree::observe_project(&marker, &project, "engram-data").unwrap();
        data.reference = "refs/heads/team-data".to_owned();

        let unborn_combined = dummy_write(ExportParent::Unborn, true);
        let message = format!(
            "{:#}",
            unborn_combined.moved_interrupted_export(&data).unwrap()
        );
        assert!(
            message.contains(
                "`engram task-sync import DIRECTORY --rebuild --basis OWN_EXPORT/project.json --include-memories --branch team-data`"
            ),
            "{message}"
        );

        let moved_task_only = dummy_write(ExportParent::Commit("11111111".to_owned()), false);
        let message = format!(
            "{:#}",
            moved_task_only.moved_interrupted_export(&data).unwrap()
        );
        assert!(
            message.contains(
                "`engram task-sync export DIRECTORY --include-notes --origin-machine host-a --branch team-data`"
            ),
            "{message}"
        );

        data.reference = "refs/heads/@engramReviewBranch".to_owned();
        let message = format!(
            "{:#}",
            unborn_combined.moved_interrupted_export(&data).unwrap()
        );
        assert!(
            message.contains(
                "`engram task-sync import DIRECTORY --rebuild --basis OWN_EXPORT/project.json --include-memories --branch BRANCH`"
            ) && !message.contains("@engramReviewBranch"),
            "{message}"
        );
    }
}
