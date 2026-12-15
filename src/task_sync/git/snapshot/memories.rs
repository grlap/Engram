//! Validate the complete memory component when retaining a data commit.
//!
//! One key listing and one recursive listing select the memory files. A
//! complete snapshot checks their sizes and reads them in one blob stream.
//! Ordinary combined import shares its blob stream with the task documents.
use super::super::delta::{Entry, Reader};
use anyhow::{Context, Result, ensure};
use std::collections::BTreeMap;

use crate::{
    ProjectId,
    storage::StoreError,
    task_sync::{TaskSyncRefusal, memories::KeyHistory},
};

fn augment_memory_listing_error(error: anyhow::Error) -> anyhow::Error {
    if let Some(StoreError::TaskSyncRefused {
        refusal: TaskSyncRefusal::DestinationNonUtf8Name,
        inner,
    }) = error.downcast_ref::<StoreError>()
    {
        let text = inner.to_string();
        let problem = text
            .strip_suffix(super::super::delta::NON_UTF8_GIT_PATH_REMEDY_SUFFIX)
            .unwrap_or(text.as_str());
        return TaskSyncRefusal::DestinationNonUtf8Name
            .invalid(format!(
                "committed memory basis check: {problem} while listing committed memory carrier .engram/memories; rename or remove the non-UTF-8 entry under .engram/memories/ on the data branch, commit the repair, then retry"
            ))
            .into();
    }
    if let Some(StoreError::TaskSyncRefused {
        refusal: TaskSyncRefusal::InvalidGraph,
        inner,
    }) = error.downcast_ref::<StoreError>()
    {
        let text = inner.to_string();
        let problem = text
            .strip_suffix(super::super::delta::INVALID_GRAPH_GIT_OBJECTS_REMEDY_SUFFIX)
            .unwrap_or(text.as_str());
        return TaskSyncRefusal::InvalidGraph
            .invalid(format!(
                "committed memory basis check failed while listing committed memory carrier .engram/memories ({problem}); verify or repair the data branch Git objects, commit the repair if needed, then retry"
            ))
            .into();
    }
    if matches!(
        error.downcast_ref::<super::super::QueryFailure>(),
        Some(super::super::QueryFailure::OutputLimit)
    ) {
        return error.context(
            "committed memory basis check: Git listing of committed memory carrier .engram/memories exceeded output byte bound; reduce committed entries under .engram/memories/ on the data branch, commit the repair, then retry",
        );
    }
    error
}

const MAX_KEYS: usize = 100_000;
const MAX_FILES_PER_KEY: usize = 100_000;
const MAX_FILE_BYTES: u64 = 1024 * 1024;
pub(in crate::task_sync::git) const MAX_TOTAL_BYTES: usize = 128 * 1024 * 1024;

#[derive(Default)]
pub(in crate::task_sync::git) struct MemoryFiles {
    keys: BTreeMap<String, Vec<MemoryFile>>,
}

struct MemoryFile {
    name: String,
    path: String,
    oid: String,
}

pub(in crate::task_sync) type CommittedMemoryBlobs = BTreeMap<String, BTreeMap<String, Vec<u8>>>;

pub(super) fn read(
    reader: &Reader<'_>,
    root: &Entry,
    project: &ProjectId,
) -> Result<(BTreeMap<String, KeyHistory>, usize)> {
    let files = MemoryFiles::list(reader, root)?;
    let bodies = reader.memory_blobs(&files.wanted(), MAX_FILE_BYTES, MAX_TOTAL_BYTES)?;
    files.decode(bodies, project)
}

pub(super) fn read_with_blobs(
    reader: &Reader<'_>,
    root: &Entry,
    project: &ProjectId,
) -> Result<(BTreeMap<String, KeyHistory>, CommittedMemoryBlobs, usize)> {
    let files = MemoryFiles::list(reader, root)?;
    let bodies = reader.memory_blobs(&files.wanted(), MAX_FILE_BYTES, MAX_TOTAL_BYTES)?;
    files.decode_with_blobs(bodies, project)
}

impl MemoryFiles {
    pub(in crate::task_sync::git) fn list(reader: &Reader<'_>, root: &Entry) -> Result<Self> {
        ensure!(
            root.mode == "040000" && root.kind == "tree",
            "memory carrier must be an ordinary tree; replace .engram/memories on the data branch with an ordinary directory tree, commit the repair, then retry"
        );
        // Each key with its files' names and object ids, in listing order. The
        // recursive listing names an entry by its path, so a malformed root entry
        // whose own name holds a slash would read as another key's file: the
        // root's own entries are listed alone first, and each must be a key tree.
        let mut keys: BTreeMap<String, Vec<MemoryFile>> = BTreeMap::new();
        for entry in reader
            .entries(&root.oid, &[])
            .map_err(augment_memory_listing_error)?
        {
            ensure!(
                entry.mode == "040000" && entry.kind == "tree" && !entry.name.contains('/'),
                "memory key must be an ordinary tree; replace invalid entries under .engram/memories/ on the data branch with ordinary key directories, commit the repair, then retry"
            );
            keys.insert(entry.name, Vec::new());
            ensure!(
                keys.len() <= MAX_KEYS,
                "memory key count limit exceeded (maximum {MAX_KEYS} keys); reduce the number of committed memory keys on the data branch, commit the reduction, then retry"
            );
        }
        let mut total_bytes = 0_u64;
        for entry in reader
            .recursive_entries(&root.oid)
            .map_err(augment_memory_listing_error)?
        {
            match entry.name.split_once('/') {
                None => ensure!(
                    entry.mode == "040000"
                        && entry.kind == "tree"
                        && keys.contains_key(&entry.name),
                    "memory key must be an ordinary tree; replace invalid entries under .engram/memories/ on the data branch with ordinary key directories, commit the repair, then retry"
                ),
                Some((key, file)) => {
                    ensure!(
                        !file.contains('/') && entry.mode == "100644" && entry.kind == "blob",
                        "memory file must be an ordinary blob (.engram/memories/{key}/{file}); replace non-file or nested entries under .engram/memories/ on the data branch with ordinary files, commit the repair, then retry"
                    );
                    let path = format!(".engram/memories/{key}/{file}");
                    let size = entry
                        .size
                        .context("memory file size missing from Git tree listing; verify the data branch objects in Git and retry")?;
                    ensure!(
                        size <= MAX_FILE_BYTES,
                        "memory file {path} exceeds the per-file limit of {MAX_FILE_BYTES} bytes; reduce or replace that committed memory document on the data branch (or restore a valid prior commit), commit the repair, then retry"
                    );
                    total_bytes = total_bytes.saturating_add(size);
                    let max_mib = MAX_TOTAL_BYTES / (1024 * 1024);
                    ensure!(
                        total_bytes <= MAX_TOTAL_BYTES as u64,
                        "memory snapshot exceeds {max_mib} MiB; reduce the committed memory component on the data branch so it fits within {max_mib} MiB, commit the reduction, then retry"
                    );
                    let files = keys.get_mut(key).ok_or_else(|| {
                        anyhow::anyhow!(
                            "memory key must be an ordinary tree; replace invalid entries under .engram/memories/ on the data branch with ordinary key directories, commit the repair, then retry"
                        )
                    })?;
                    files.push(MemoryFile {
                        name: file.to_owned(),
                        path,
                        oid: entry.oid,
                    });
                    ensure!(
                        files.len() <= MAX_FILES_PER_KEY,
                        "memory file count limit exceeded for key {key} (maximum {MAX_FILES_PER_KEY} files); reduce committed revision files under .engram/memories/{key}/ on the data branch, commit the reduction, then retry"
                    );
                }
            }
        }
        Ok(Self { keys })
    }

    pub(in crate::task_sync::git) fn wanted(&self) -> Vec<(&str, &str)> {
        self.keys
            .values()
            .flatten()
            .map(|file| (file.oid.as_str(), file.path.as_str()))
            .collect()
    }

    pub(in crate::task_sync::git) fn decode(
        self,
        bodies: impl IntoIterator<Item = Vec<u8>>,
        project: &ProjectId,
    ) -> Result<(BTreeMap<String, KeyHistory>, usize)> {
        let (histories, _, bytes) = self.decode_inner(bodies, project, false)?;
        Ok((histories, bytes))
    }

    pub(in crate::task_sync::git) fn decode_with_blobs(
        self,
        bodies: impl IntoIterator<Item = Vec<u8>>,
        project: &ProjectId,
    ) -> Result<(BTreeMap<String, KeyHistory>, CommittedMemoryBlobs, usize)> {
        self.decode_inner(bodies, project, true)
    }

    fn decode_inner(
        self,
        bodies: impl IntoIterator<Item = Vec<u8>>,
        project: &ProjectId,
        retain_blobs: bool,
    ) -> Result<(BTreeMap<String, KeyHistory>, CommittedMemoryBlobs, usize)> {
        let mut bodies = bodies.into_iter();
        let mut bytes = 0usize;
        let mut histories = BTreeMap::new();
        let mut blobs = BTreeMap::new();
        for (key, files) in self.keys {
            let mut documents = BTreeMap::new();
            for file in files {
                let body = bodies.next().context(
                    "memory blob batch ended early; fetch the data branch completely and retry",
                )?;
                bytes += body.len();
                let max_mib = MAX_TOTAL_BYTES / (1024 * 1024);
                ensure!(
                    bytes <= MAX_TOTAL_BYTES,
                    "memory snapshot exceeds {max_mib} MiB; reduce the committed memory component on the data branch so it fits within {max_mib} MiB, commit the reduction, then retry"
                );
                documents.insert(file.name, body);
            }
            let selected = crate::task_sync::memories::directory::decode_key(&key, &documents)?;
            ensure!(
                &selected.project_id == project,
                "memory snapshot belongs to another project; select the matching Engram project or switch the data worktree to this project's data branch before retrying"
            );
            if retain_blobs {
                histories.insert(key.clone(), selected);
                blobs.insert(key, documents);
            } else {
                histories.insert(key, selected);
            }
        }
        Ok((histories, blobs, bytes))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_utf8_memory_listing_preserves_refusal_code_with_carrier_remedy() {
        let base: anyhow::Error = TaskSyncRefusal::DestinationNonUtf8Name
            .invalid("Git task path is not UTF-8")
            .into();
        let augmented = augment_memory_listing_error(base);
        let store = augmented.downcast_ref::<StoreError>().unwrap();
        assert!(matches!(
            store,
            StoreError::TaskSyncRefused {
                refusal: TaskSyncRefusal::DestinationNonUtf8Name,
                ..
            }
        ));
        let text = store.to_string();
        assert!(
            text.contains("Git task path is not UTF-8")
                && text.contains(".engram/memories")
                && text.contains("commit the repair"),
            "{text}"
        );
    }
}
