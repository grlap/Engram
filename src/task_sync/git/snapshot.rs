//! Complete cold reads. No retention reference or exchange intent is invented.

use std::{collections::BTreeMap, path::Path};

use anyhow::{Context, Result};
use sha2::{Digest, Sha256};

mod evidence;
pub(super) mod memories;

use super::delta::{self, Change, Reader};
use crate::{
    ObjectId, ProjectId,
    task_sync::{TaskSyncRefusal, TaskTree, directory::FolderBasis, memories::KeyHistory},
};

/// Exact local commit bytes observed without creating a retention reference.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CommitObject {
    pub oid: String,
    pub tree: String,
    pub parents: Vec<String>,
    pub raw_bytes_fingerprint: ObjectId,
}

/// Complete typed snapshot for a named cold audit, not admission or delivery.
#[derive(Clone, Debug)]
pub struct CommitTaskSnapshot {
    pub commit: CommitObject,
    pub tree: TaskTree,
    /// Embedded export comparison may be stale after a task-text merge.
    pub envelope: FolderBasis,
}

pub(crate) struct CommitFolderSnapshot {
    pub tasks: CommitTaskSnapshot,
    pub memories: BTreeMap<String, KeyHistory>,
    pub memory_bytes: usize,
}

/// Parse the same commit object for cold reads and explicit retained execution.
/// Callers establish exact object selection before supplying these bytes.
pub(crate) fn observe_commit(commit: &str, bytes: &[u8]) -> Result<CommitObject> {
    use crate::task_sync::ledger::{oid, require};
    oid(commit)?;
    let headers = bytes
        .windows(2)
        .position(|pair| pair == b"\n\n")
        .context("commit header boundary missing")?;
    let mut lines = bytes[..headers].split(|byte| *byte == b'\n');
    let tree = std::str::from_utf8(lines.next().context("commit tree missing")?)?
        .strip_prefix("tree ")
        .context("commit tree header missing")?
        .to_owned();
    oid(&tree)?;
    require(tree.len() == commit.len(), "mixed Git object formats")?;
    let mut parents = Vec::new();
    for line in lines {
        if let Some(parent) = line.strip_prefix(b"parent ") {
            let parent = std::str::from_utf8(parent)?;
            oid(parent)?;
            require(parent.len() == commit.len(), "mixed Git parent format")?;
            parents.push(parent.to_owned());
        }
    }
    require(parents.len() <= 64, "too many retained commit parents")?;
    Ok(CommitObject {
        oid: commit.into(),
        tree,
        parents,
        raw_bytes_fingerprint: format!("{:x}", Sha256::digest(bytes))
            .parse()
            .map_err(anyhow::Error::msg)?,
    })
}

/// Read every task document from an exact commit through bounded local Git.
/// Worktree files, refs, index, retention and SQLite remain untouched.
///
/// # Errors
/// Refuses missing commits, unknown entries, unsafe modes/paths, malformed
/// envelopes/documents, incomplete graphs, disclosure violations and limits.
pub fn read_task_snapshot(
    repository: &Path,
    project: &ProjectId,
    commit: &str,
) -> Result<CommitTaskSnapshot> {
    read_with_limit(repository, project, commit, delta::MAX_DELTA_BYTES)
}

/// Reads the exact committed memory component without consulting worktree files.
///
/// # Errors
/// Refuses malformed memory trees, foreign scope or absent capability metadata.
pub fn read_memory_snapshot(
    repository: &Path,
    project: &ProjectId,
    commit: &str,
) -> Result<std::collections::BTreeMap<String, crate::task_sync::memories::KeyHistory>> {
    Ok(read_memory_snapshot_with_bytes(repository, project, commit)?.0)
}

pub(crate) fn read_memory_snapshot_with_bytes(
    repository: &Path,
    project: &ProjectId,
    commit: &str,
) -> Result<(
    BTreeMap<String, crate::task_sync::memories::KeyHistory>,
    usize,
)> {
    let (histories, _, bytes) = read_memory_snapshot_inner(repository, project, commit, false)?;
    Ok((histories, bytes))
}

pub(crate) fn read_memory_snapshot_with_blobs(
    repository: &Path,
    project: &ProjectId,
    commit: &str,
) -> Result<(
    BTreeMap<String, crate::task_sync::memories::KeyHistory>,
    memories::CommittedMemoryBlobs,
    usize,
)> {
    read_memory_snapshot_inner(repository, project, commit, true)
}

fn read_memory_snapshot_inner(
    repository: &Path,
    project: &ProjectId,
    commit: &str,
    retain_blobs: bool,
) -> Result<(
    BTreeMap<String, crate::task_sync::memories::KeyHistory>,
    memories::CommittedMemoryBlobs,
    usize,
)> {
    let reader = Reader::new(repository, project)?;
    let commit = reader.commit_object(commit, "memory export basis")?;
    let roots = reader
        .entries(&commit.tree, &[".engram"])
        .map_err(|error| augment_memory_basis_root_listing_error(error, &commit.oid))?;
    let Some(root) = roots.first() else {
        return Ok((BTreeMap::default(), BTreeMap::default(), 0));
    };
    if root.kind != "tree" || root.mode != "040000" {
        return Ok((BTreeMap::default(), BTreeMap::default(), 0));
    }
    let children = reader
        .entries(&root.oid, &[])
        .map_err(|error| augment_memory_basis_root_listing_error(error, &commit.oid))?;
    if !children.iter().any(|entry| entry.name == "memories") {
        return Ok((BTreeMap::default(), BTreeMap::default(), 0));
    }
    let project_file = children
        .iter()
        .find(|entry| entry.name == "project.json")
        .ok_or_else(|| {
            crate::task_sync::directory::invalid_memory_export_basis(
                &commit.oid,
                "project envelope is absent while memories exist",
            )
        })?;
    anyhow::ensure!(
        project_file.mode == "100644" && project_file.kind == "blob",
        crate::task_sync::directory::invalid_memory_export_basis(
            &commit.oid,
            format!(
                "expected an ordinary 100644 blob, observed {} {}",
                project_file.mode, project_file.kind
            )
        )
    );
    let bytes = reader
        .evidence_blob(&project_file.oid, 1024 * 1024)
        .map_err(|error| {
            if matches!(
                error.downcast_ref::<super::QueryFailure>(),
                Some(super::QueryFailure::OutputLimit)
            ) {
                error.context(format!(
                    "Git admission output exceeded byte bound while reading committed .engram/project.json at {} (limit 1048576 bytes); reduce .engram/project.json on the data branch below 1 MiB and commit the repair before retrying",
                    commit.oid
                ))
            } else {
                error.context(format!(
                    "failed to read committed .engram/project.json at {}; verify or recover the local data-branch Git objects and retry",
                    commit.oid
                ))
            }
        })?;
    let (basis, capable) =
        crate::task_sync::directory::committed_memory_envelope(&bytes, &commit.oid)?;
    anyhow::ensure!(
        basis.project_id == *project,
        TaskSyncRefusal::OriginMismatch.invalid(
            "task commit project differs from selected project; select the matching Engram project or switch the data worktree to this project's data branch before retrying"
        )
    );
    if children
        .iter()
        .any(|entry| entry.name == "tasks" && (entry.mode != "040000" || entry.kind != "tree"))
    {
        return Err(TaskSyncRefusal::DestinationNotDirectory
            .invalid("task commit tasks entry must be a tree; replace .engram/tasks on the data branch with an ordinary directory tree, commit the repair, then retry")
            .into());
    }
    for entry in children {
        if entry.name == "memories" {
            anyhow::ensure!(
                capable,
                crate::task_sync::directory::invalid_memory_export_basis(
                    &commit.oid,
                    "memories exist but memory_profile capability is absent or null"
                )
            );
            if retain_blobs {
                return memories::read_with_blobs(&reader, &entry, project);
            }
            let (histories, bytes) = memories::read(&reader, &entry, project)?;
            return Ok((histories, BTreeMap::default(), bytes));
        }
    }
    Ok((BTreeMap::default(), BTreeMap::default(), 0))
}

pub(super) fn read_with_limit(
    repository: &Path,
    project: &ProjectId,
    commit: &str,
    byte_limit: usize,
) -> Result<CommitTaskSnapshot> {
    let _warning = crate::operation_time::Warning::start("Git task snapshot read");
    let reader = Reader::cold(repository, project)?;
    Ok(read_selected(&reader, project, commit, byte_limit)?.tasks)
}

pub(crate) fn read_task_snapshot_bounded(
    repository: &Path,
    project: &ProjectId,
    commit: &str,
    deadline: std::time::Duration,
) -> Result<CommitTaskSnapshot> {
    Ok(read_folder_snapshot_bounded(repository, project, commit, deadline)?.tasks)
}

pub(crate) fn read_folder_snapshot_bounded(
    repository: &Path,
    project: &ProjectId,
    commit: &str,
    deadline: std::time::Duration,
) -> Result<CommitFolderSnapshot> {
    let _warning = crate::operation_time::Warning::start("Git task snapshot read");
    let reader = Reader::bounded(repository, project, deadline)?;
    read_selected(&reader, project, commit, delta::MAX_DELTA_BYTES)
}

/// Validate only `.engram/evidence` in `commit` without reading `.engram/tasks`.
pub(crate) fn validate_evidence_at(
    repository: &Path,
    project: &ProjectId,
    commit: &str,
    deadline: std::time::Duration,
) -> Result<()> {
    let reader = Reader::bounded(repository, project, deadline)?;
    let commit = reader.commit_object(commit, "fast-forward evidence validation")?;
    let roots = reader
        .entries(&commit.tree, &[".engram"])
        .map_err(|error| augment_memory_basis_root_listing_error(error, &commit.oid))?;
    let Some(root) = roots.first() else {
        return Ok(());
    };
    if root.mode != "040000" || root.kind != "tree" {
        return Err(TaskSyncRefusal::InvalidGraph
            .invalid("task commit requires an ordinary .engram tree")
            .into());
    }
    let entries = reader.entries(&root.oid, &["evidence"])?;
    for entry in entries {
        if entry.name == "evidence" {
            evidence::validate(&reader, entry)?;
        }
    }
    Ok(())
}

fn read_selected(
    reader: &Reader<'_>,
    project: &ProjectId,
    commit: &str,
    byte_limit: usize,
) -> Result<CommitFolderSnapshot> {
    let commit = reader.commit_object(commit, "cold audit")?;
    let (envelope, mut metadata_bytes, memory_profile) =
        reader.metadata_with_size(&commit.tree, project)?;
    let roots = reader
        .entries(&commit.tree, &[".engram"])
        .map_err(|error| augment_memory_basis_root_listing_error(error, &commit.oid))?;
    // metadata_with_size has already checked this exact immutable root's mode.
    let root = roots.first().context("task snapshot root disappeared")?;
    let entries = reader.entries(&root.oid, &[])?;
    let mut changes = Vec::new();
    let mut histories = BTreeMap::new();
    let mut memory_bytes = 0;
    for entry in entries {
        match entry.name.as_str() {
            "project.json" => (), // The same immutable blob was strictly decoded above.
            ".gitignore" | ".gitattributes" => {
                if entry.mode != "100644" || entry.kind != "blob" {
                    return Err(TaskSyncRefusal::DestinationNotFile
                        .invalid("data policy entry must be an ordinary blob")
                        .into());
                }
            }
            "tasks" => {
                for task in reader.entries(&entry.oid, &[])? {
                    let path = format!(".engram/tasks/{}", task.name);
                    delta::task_path(&path)?;
                    if task.mode != "100644" || task.kind != "blob" {
                        return Err(TaskSyncRefusal::DestinationNotFile
                            .invalid("task snapshot requires ordinary task blobs")
                            .into());
                    }
                    changes.push(Change {
                        path,
                        status: "A".into(),
                        old_oid: String::new(),
                        new_oid: task.oid,
                    });
                    if changes.len() > 100_000 {
                        return Err(TaskSyncRefusal::DestinationTreeLimit
                            .invalid("task snapshot exceeds task count bound")
                            .into());
                    }
                }
            }
            "evidence" => evidence::validate(reader, entry)?,
            "memories" => {
                anyhow::ensure!(
                    memory_profile,
                    "memory Git tree requires its advertised project capability"
                );
                (histories, memory_bytes) = memories::read(reader, &entry, project)?;
                metadata_bytes = metadata_bytes
                    .checked_add(memory_bytes)
                    .context("memory snapshot byte overflow")?;
            }
            _ => {
                return Err(TaskSyncRefusal::DestinationUnknownEntry
                    .invalid("task snapshot contains an unknown .engram entry")
                    .into());
            }
        }
    }
    let remaining = byte_limit.checked_sub(metadata_bytes).ok_or_else(|| {
        TaskSyncRefusal::DestinationTreeLimit.invalid("task snapshot exceeds byte bound")
    })?;
    let (documents, _) = delta::read_documents(
        reader,
        &changes,
        project,
        envelope.profile.include_notes,
        remaining,
    )?;
    let tree = TaskTree {
        project: crate::task_sync::ProjectDocument {
            format: crate::task_sync::FORMAT.into(),
            project_id: project.clone(),
            notes_included: envelope.profile.include_notes,
        },
        tasks: documents.into_values().collect(),
    };
    tree.validate_folder()
        .map_err(|error| TaskSyncRefusal::InvalidGraph.classify(error))?;
    Ok(CommitFolderSnapshot {
        tasks: CommitTaskSnapshot {
            commit,
            tree,
            envelope,
        },
        memories: histories,
        memory_bytes,
    })
}

fn augment_memory_basis_root_listing_error(
    error: anyhow::Error,
    commit_oid: &str,
) -> anyhow::Error {
    if let Some(crate::storage::StoreError::TaskSyncRefused {
        refusal: TaskSyncRefusal::DestinationNonUtf8Name,
        inner,
    }) = error.downcast_ref::<crate::storage::StoreError>()
    {
        let text = inner.to_string();
        let problem = text
            .strip_suffix(delta::NON_UTF8_GIT_PATH_REMEDY_SUFFIX)
            .unwrap_or(text.as_str());
        return TaskSyncRefusal::DestinationNonUtf8Name
            .invalid(format!(
                "committed memory export basis check at {commit_oid}: {problem} while listing committed .engram/ tree; rename or remove the non-UTF-8 entry under .engram/ on the data branch, commit the repair, then retry"
            ))
            .into();
    }
    if let Some(crate::storage::StoreError::TaskSyncRefused {
        refusal: TaskSyncRefusal::InvalidGraph,
        inner,
    }) = error.downcast_ref::<crate::storage::StoreError>()
    {
        let text = inner.to_string();
        let problem = text
            .strip_suffix(delta::INVALID_GRAPH_GIT_OBJECTS_REMEDY_SUFFIX)
            .unwrap_or(text.as_str());
        return TaskSyncRefusal::InvalidGraph
            .invalid(format!(
                "committed memory export basis check at {commit_oid} failed while listing committed .engram/ tree ({problem}); verify or repair the data branch Git objects, commit the repair if needed, then retry"
            ))
            .into();
    }
    if matches!(
        error.downcast_ref::<super::QueryFailure>(),
        Some(super::QueryFailure::OutputLimit)
    ) {
        return error.context(format!(
            "committed memory export basis check at {commit_oid}: Git listing of committed .engram/ tree exceeded output byte bound; reduce committed entries directly under .engram/ on the data branch, commit the repair, then retry"
        ));
    }
    error
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;
    use std::process::{Command, Stdio};

    fn git_output(repo: &Path, args: &[&str], stdin_bytes: Option<&[u8]>) -> String {
        let mut command = Command::new("git");
        command.current_dir(repo).args(args);
        if stdin_bytes.is_some() {
            command.stdin(Stdio::piped());
        }
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = command.spawn().expect("spawn git");
        if let Some(bytes) = stdin_bytes {
            child
                .stdin
                .as_mut()
                .expect("git stdin")
                .write_all(bytes)
                .expect("write stdin");
        }
        let output = child.wait_with_output().expect("wait git");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout)
            .expect("git oid stdout")
            .trim()
            .to_owned()
    }

    fn init_repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        git_output(dir.path(), &["init", "-q"], None);
        dir
    }

    fn hash_blob(repo: &Path, content: &[u8]) -> String {
        git_output(repo, &["hash-object", "-w", "--stdin"], Some(content))
    }

    fn mktree(repo: &Path, entries: &[(&str, &str, &str, &[u8])]) -> String {
        let mut payload = Vec::new();
        for (mode, kind, oid, name) in entries {
            payload.extend_from_slice(format!("{mode} {kind} {oid}\t").as_bytes());
            payload.extend_from_slice(name);
            payload.push(0);
        }
        git_output(repo, &["mktree", "-z"], Some(&payload))
    }

    fn commit_tree(repo: &Path, tree_oid: &str) -> String {
        let mut command = Command::new("git");
        command
            .current_dir(repo)
            .args(["commit-tree", tree_oid, "-m", "fixture"])
            .env("GIT_AUTHOR_NAME", "Engram Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Engram Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com");
        let output = command.output().expect("commit-tree");
        assert!(
            output.status.success(),
            "git commit-tree failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout)
            .expect("commit oid")
            .trim()
            .to_owned()
    }

    fn project_envelope_bytes(project: &ProjectId) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "format": crate::task_sync::FORMAT,
            "project_id": project.0,
            "export_profile": {
                "include_notes": false,
                "include_history": false
            },
            "memory_profile": {
                "format": "engram.memory.directory.v1"
            }
        }))
        .expect("project envelope json")
    }

    #[test]
    fn committed_non_utf8_entry_under_engram_root_refuses_with_memory_basis_check_entry_and_remedy()
    {
        let repo = init_repo();
        let project = ProjectId("test/project".into());
        let project_blob = hash_blob(repo.path(), &project_envelope_bytes(&project));
        let dummy_blob = hash_blob(repo.path(), b"{}\n");
        let memories_tree = mktree(repo.path(), &[]);
        let engram_tree = mktree(
            repo.path(),
            &[
                ("100644", "blob", &project_blob, b"project.json"),
                ("040000", "tree", &memories_tree, b"memories"),
                ("100644", "blob", &dummy_blob, b"bad;x\xffentry"),
            ],
        );
        let root_tree = mktree(repo.path(), &[("040000", "tree", &engram_tree, b".engram")]);
        let commit_oid = commit_tree(repo.path(), &root_tree);

        let error = read_memory_snapshot_with_blobs(repo.path(), &project, &commit_oid)
            .expect_err("non-UTF-8 committed entry under .engram/ must refuse");
        let store = error
            .downcast_ref::<crate::storage::StoreError>()
            .expect("TaskSyncRefused store error");
        assert!(
            matches!(
                store,
                crate::storage::StoreError::TaskSyncRefused {
                    refusal: TaskSyncRefusal::DestinationNonUtf8Name,
                    ..
                }
            ),
            "{store}"
        );
        let text = store.to_string();
        assert!(
            text.contains(&format!(
                "committed memory export basis check at {commit_oid}"
            )) && text.contains("bad;x\\xffentry")
                && text.contains(".engram/")
                && text.contains("rename or remove")
                && text.contains("commit the repair"),
            "{text}"
        );
    }

    #[test]
    fn committed_non_utf8_entry_under_memories_refuses_with_check_entry_and_remedy() {
        let repo = init_repo();
        let project = ProjectId("test/project".into());
        let project_blob = hash_blob(repo.path(), &project_envelope_bytes(&project));
        let dummy_blob = hash_blob(repo.path(), b"{}\n");
        let memories_tree = mktree(repo.path(), &[("100644", "blob", &dummy_blob, b"key\xfe")]);
        let engram_tree = mktree(
            repo.path(),
            &[
                ("100644", "blob", &project_blob, b"project.json"),
                ("040000", "tree", &memories_tree, b"memories"),
            ],
        );
        let root_tree = mktree(repo.path(), &[("040000", "tree", &engram_tree, b".engram")]);
        let commit_oid = commit_tree(repo.path(), &root_tree);

        let error = read_memory_snapshot_with_blobs(repo.path(), &project, &commit_oid)
            .expect_err("non-UTF-8 committed entry under .engram/memories/ must refuse");
        let store = error
            .downcast_ref::<crate::storage::StoreError>()
            .expect("TaskSyncRefused store error");
        assert!(
            matches!(
                store,
                crate::storage::StoreError::TaskSyncRefused {
                    refusal: TaskSyncRefusal::DestinationNonUtf8Name,
                    ..
                }
            ),
            "{store}"
        );
        let text = store.to_string();
        assert!(
            text.contains("committed memory basis check")
                && text.contains("key\\xfe")
                && text.contains(".engram/memories")
                && text.contains("rename or remove")
                && text.contains("commit the repair"),
            "{text}"
        );
    }
}
