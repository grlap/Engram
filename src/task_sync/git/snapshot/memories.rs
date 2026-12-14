//! Validate the complete memory component when retaining a data commit.
//!
//! One key listing and one recursive listing select the memory files. A
//! complete snapshot checks their sizes and reads them in one blob stream.
//! Ordinary combined import shares its blob stream with the task documents.
use super::super::delta::{Entry, Reader};
use anyhow::{Context, Result, ensure};
use std::collections::BTreeMap;

use crate::{ProjectId, task_sync::memories::KeyHistory};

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
            "memory carrier must be an ordinary tree"
        );
        // Each key with its files' names and object ids, in listing order. The
        // recursive listing names an entry by its path, so a malformed root entry
        // whose own name holds a slash would read as another key's file: the
        // root's own entries are listed alone first, and each must be a key tree.
        let mut keys: BTreeMap<String, Vec<MemoryFile>> = BTreeMap::new();
        for entry in reader.entries(&root.oid, &[])? {
            ensure!(
                entry.mode == "040000" && entry.kind == "tree" && !entry.name.contains('/'),
                "memory key must be an ordinary tree"
            );
            keys.insert(entry.name, Vec::new());
            ensure!(keys.len() <= MAX_KEYS, "memory key count limit exceeded");
        }
        let mut total_bytes = 0_u64;
        for entry in reader.recursive_entries(&root.oid)? {
            match entry.name.split_once('/') {
                None => ensure!(
                    entry.mode == "040000"
                        && entry.kind == "tree"
                        && keys.contains_key(&entry.name),
                    "memory key must be an ordinary tree"
                ),
                Some((key, file)) => {
                    ensure!(
                        !file.contains('/') && entry.mode == "100644" && entry.kind == "blob",
                        "memory file must be an ordinary blob"
                    );
                    let path = format!(".engram/memories/{key}/{file}");
                    let size = entry
                        .size
                        .context("memory file size missing from Git tree listing")?;
                    ensure!(
                        size <= MAX_FILE_BYTES,
                        "memory file {path} exceeds the per-file limit of {MAX_FILE_BYTES} bytes"
                    );
                    total_bytes = total_bytes.saturating_add(size);
                    ensure!(
                        total_bytes <= MAX_TOTAL_BYTES as u64,
                        "memory snapshot exceeds {} MiB",
                        MAX_TOTAL_BYTES / (1024 * 1024)
                    );
                    let files = keys
                        .get_mut(key)
                        .ok_or_else(|| anyhow::anyhow!("memory key must be an ordinary tree"))?;
                    files.push(MemoryFile {
                        name: file.to_owned(),
                        path,
                        oid: entry.oid,
                    });
                    ensure!(
                        files.len() <= MAX_FILES_PER_KEY,
                        "memory file count limit exceeded"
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
                let body = bodies.next().context("memory blob batch ended early")?;
                bytes += body.len();
                ensure!(bytes <= MAX_TOTAL_BYTES, "memory snapshot exceeds 128 MiB");
                documents.insert(file.name, body);
            }
            let selected = crate::task_sync::memories::directory::decode_key(&key, &documents)?;
            ensure!(
                &selected.project_id == project,
                "memory snapshot belongs to another project"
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
