//! Directory candidates are explicit, immutable inputs, never Git or store backups.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{Read, Write},
    path::Path,
};

use crate::task_sync::{
    ProjectDocument, TaskSyncRefusal, TaskTree,
    data_worktree::{AdmittedRead, ReadSelection},
    pretty,
    progress::{ExportProfile, documents_fingerprint},
};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

pub(crate) const MAX_FILE_BYTES: u64 = 1024 * 1024;
pub(crate) const MAX_TREE_BYTES: usize = 128 * 1024 * 1024;
pub(crate) const MAX_TASKS: usize = 100_000;

mod envelope;
mod evidence;
mod incremental;
pub(crate) use envelope::{complete_envelope, prepare_folder_documents};
#[cfg(test)]
pub(crate) use incremental::{BEFORE_EXPORT_COMPLETION, take_folder_write_payload_reads};
pub use incremental::{ExportParent, FolderWrite};

#[derive(Clone, Copy)]
struct Limits {
    file_bytes: u64,
    tree_bytes: usize,
    tasks: usize,
}

const LIMITS: Limits = Limits {
    file_bytes: MAX_FILE_BYTES,
    tree_bytes: MAX_TREE_BYTES,
    tasks: MAX_TASKS,
};

type Checkpoint<'a> = dyn FnMut(&str, &Path) -> Result<()> + 'a;

#[derive(Clone, Copy)]
enum MemoryRecovery<'a> {
    None,
    Keys,
    Capability(&'a [u8]),
}

/// A complete folder candidate together with the inventory observed when its
/// destination host exported it. The basis is a caller-selected content
/// comparison, not authentication; import callers must select their own copy.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FolderExchange {
    pub tree: TaskTree,
    pub export_basis: String,
    pub profile: ExportProfile,
}

/// The destination basis a caller selected from this host's own pre-merge
/// folder export: its project document, kept before the Git merge. It is a
/// content comparison, not an authenticated host identity, so selecting this
/// host's own copy is the caller's obligation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FolderBasis {
    pub project_id: crate::ProjectId,
    pub profile: ExportProfile,
    /// The complete folder's ordered fingerprint; absent from an incremental
    /// envelope, which never reads every task to compute it.
    pub export_basis: Option<String>,
    /// The incremental membership basis, when the folder was written by an
    /// incremental export.
    pub incremental: Option<IncrementalBasis>,
    /// Whether the envelope advertises the memory component, which only an
    /// export or import that includes memories may read or write over.
    pub memory_capable: bool,
}

pub const INCREMENTAL_FORMAT: &str = "engram-task-sync-folder-incremental-v1";

/// An incremental folder envelope: the additive membership root and count of
/// the folder on disk, and the exporter's own project-feed cut. The cut is
/// meaningful only to the host that wrote it; an importer never trusts a cut
/// carried by a merged folder.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct IncrementalBasis {
    pub format: String,
    pub inventory_root: crate::task_sync::inventory::InventoryRoot,
    pub task_count: u64,
    pub cut: crate::task_sync::progress::ExportCut,
}

/// The destination basis selected for one folder import.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DestinationBasis {
    /// This host's own pre-merge folder export.
    Recorded(Box<FolderBasis>),
    /// A first import into a destination with no shared planning. The
    /// applying transaction checks that the destination is in fact empty.
    Empty,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct FolderProjectDocument {
    project: ProjectDocument,
    profile: ExportProfile,
    folder_exchange: FolderExchangeDocument,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    memory_profile: Option<String>,
}

/// The complete folder's ordered fingerprint, an incremental export's
/// membership root, or both after a complete export. A build that knows only
/// the fingerprint refuses the membership root rather than misreading it.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct FolderExchangeDocument {
    complete: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    export_basis: Option<FolderExportBasis>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    incremental: Option<IncrementalBasis>,
}

impl FolderExchangeDocument {
    fn one_basis(&self) -> Result<()> {
        if !self.complete {
            return Err(TaskSyncRefusal::InvalidGraph
                .invalid("task folder exchange must be complete")
                .into());
        }
        match (&self.export_basis, &self.incremental) {
            (_, Some(incremental)) if incremental.format != INCREMENTAL_FORMAT => {
                Err(TaskSyncRefusal::InvalidGraph
                    .invalid("unsupported incremental task folder format")
                    .into())
            }
            (None, None) => Err(TaskSyncRefusal::InvalidGraph
                .invalid("task folder exchange must carry a basis")
                .into()),
            _ => Ok(()),
        }
    }
}

/// The project document of a folder written by an incremental export.
///
/// # Errors
/// Refuses an invalid profile or a disclosure the project document does not
/// match.
/// `memories` advertises the memory component in the envelope.
pub(crate) fn incremental_envelope(
    project: &ProjectDocument,
    profile: &ExportProfile,
    basis: IncrementalBasis,
    memories: bool,
) -> Result<Vec<u8>> {
    profile.options().validate()?;
    if project.notes_included != profile.include_notes || basis.format != INCREMENTAL_FORMAT {
        return Err(TaskSyncRefusal::InvalidGraph
            .invalid("task folder profile and tree disclosure differ")
            .into());
    }
    Ok(pretty(&FolderProjectDocument {
        project: project.clone(),
        profile: profile.clone(),
        folder_exchange: FolderExchangeDocument {
            complete: true,
            export_basis: None,
            incremental: Some(basis),
        },
        memory_profile: memories.then(|| super::memories::FORMAT.into()),
    })
    .map_err(|error| TaskSyncRefusal::InvalidGraph.classify(error))?)
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct FolderExportBasis {
    inventory_fingerprint: String,
}

/// Read one complete directory without following links or ignoring unknown entries.
///
/// # Errors
/// Refuses partial, oversized, linked or malformed candidates.
pub fn read(path: &Path) -> Result<TaskTree> {
    let tree = read_stored(path)?;
    tree.validate()
        .map_err(|error| TaskSyncRefusal::InvalidGraph.classify(error))?;
    Ok(tree)
}

/// Reads the Git-folder envelope.  Its embedded basis proves only that the
/// folder is self-consistent; the destination's caller supplies the retained
/// local basis when applying a merged folder.
///
/// # Errors
///
/// Refuses malformed, incomplete, or self-inconsistent folder data.
pub fn read_folder(path: &Path) -> Result<FolderExchange> {
    let exchange = read_folder_stored(path, true)?;
    exchange
        .tree
        .validate_folder()
        .map_err(|error| TaskSyncRefusal::InvalidGraph.classify(error))?;
    Ok(exchange)
}

/// Reads a human-resolved Git folder for import. A merge that edits a task
/// leaves the embedded inventory fingerprint stale, and Git cannot regenerate
/// it, so the inventory is computed from the files instead. Every other check
/// stays: the envelope, `complete`, the profile, the strict graph and the
/// limits. What the destination compares is its own selected basis, never
/// this folder's.
///
/// # Errors
///
/// Refuses malformed, incomplete or invalid folder data.
pub fn read_resolved_folder(path: &Path) -> Result<FolderExchange> {
    let exchange = read_folder_stored(path, false)?;
    exchange
        .tree
        .validate_folder()
        .map_err(|error| TaskSyncRefusal::InvalidGraph.classify(error))?;
    Ok(exchange)
}

/// Reads a folder envelope and verifies its structural tree, and with
/// `verify_inventory` its embedded inventory fingerprint, without applying
/// current note-disclosure admission.
fn read_folder_stored(path: &Path, verify_inventory: bool) -> Result<FolderExchange> {
    folder_from_documents(
        read_raw_documents_with_tasks(path, false)?,
        verify_inventory,
    )
}

/// Read resolved task text from an admitted data worktree, accepting its two
/// ordinary policy files without treating them as task documents. Unknown
/// entries still refuse. Private raw candidates retain their strict layout.
///
/// # Errors
/// Refuses changed worktree selection, unsafe files or invalid task graphs.
pub fn read_resolved_data_folder(
    data: &super::data_worktree::DataWorktree,
) -> Result<FolderExchange> {
    read_resolved_data_folder_profile(data, false)
}

/// Reads the task component of an explicitly selected memory-capable profile.
/// The caller separately consumes its validated memory component after tasks.
///
/// # Errors
/// Refuses unsafe worktrees or malformed task/memory data.
pub fn read_resolved_data_folder_with_memories(
    data: &super::data_worktree::DataWorktree,
) -> Result<FolderExchange> {
    let held = super::memories::directory::publication_lock(data)?;
    read_resolved_data_folder_with_memories_locked(data, &held)
}

/// Reads the folder under the same fence as its separately consumed memories.
///
/// # Errors
/// Refuses a different checkout fence or malformed task/memory data.
pub fn read_resolved_data_folder_with_memories_locked(
    data: &super::data_worktree::DataWorktree,
    held: &super::memories::directory::PublicationLock,
) -> Result<FolderExchange> {
    held.validate(data)?;
    read_resolved_data_folder_profile(data, true)
}

/// Admits an existing unchanged task component for memory-only publication.
///
/// # Errors
/// Refuses a different occupied task folder, including unimported resolutions.
pub fn matching_memory_task_export(
    data: &super::data_worktree::DataWorktree,
    tree: &TaskTree,
    profile: &ExportProfile,
    recovering: bool,
) -> Result<Option<FolderExchange>> {
    let path = data.select_folder(&data.checkout.join(".engram"))?;
    if !path.exists() {
        return Ok(None);
    }
    anyhow::ensure!(
        recovering || !memory_profile_recovery_pending(data)?,
        "memory capability staging requires --memory-recovery-basis"
    );
    let folder = read_resolved_data_folder_for_memory_recovery(data)?.0;
    if folder.tree != *tree || folder.profile != *profile {
        return Err(occupied().into());
    }
    Ok(Some(folder))
}

/// Admit the checkout inventory before reading its committed task documents.
/// A clean checkout can contain bodies transformed by Git attributes.
pub(crate) fn committed_task_paths(selection: &impl ReadSelection) -> Result<BTreeSet<String>> {
    let data = selection.worktree();
    let folder = selection.select_read_folder(&data.checkout.join(".engram"))?;
    regular_directory(&folder)?;
    let mut paths = BTreeSet::new();
    for entry in fs::read_dir(folder)? {
        let entry = entry?;
        let path = entry.path();
        match entry.file_name().to_str() {
            Some("project.json") => {
                regular_file(&path)?;
                paths.insert(".engram/project.json".into());
            }
            Some(".gitignore" | ".gitattributes") => {
                regular_file(&path)?;
            }
            Some("tasks") => {
                regular_directory(&path)?;
                for (index, task) in fs::read_dir(path)?.enumerate() {
                    if index >= MAX_TASKS {
                        return Err(TaskSyncRefusal::DestinationTaskLimit
                            .invalid("task candidate count limit exceeded")
                            .into());
                    }
                    let task = task?;
                    let name = task.file_name().into_string().map_err(|raw| {
                        let display =
                            super::data_worktree::format_malformed_bytes(raw.as_encoded_bytes());
                        TaskSyncRefusal::DestinationNonUtf8Name.invalid(format!(
                            "data worktree task folder check found a non-UTF8 task filename (.engram/tasks/{display}); rename or remove the non-UTF-8 entry under .engram/tasks/ in the data worktree and retry"
                        ))
                    })?;
                    regular_file(&task.path())?;
                    paths.insert(format!(".engram/tasks/{name}"));
                }
            }
            Some("evidence") => evidence::validate(&path)?,
            Some("memories") => regular_directory(&path)?,
            _ => {
                return Err(TaskSyncRefusal::DestinationUnknownEntry
                    .invalid("unknown task directory entry")
                    .into());
            }
        }
    }
    Ok(paths)
}

pub(crate) fn read_resolved_data_folder_profile(
    selection: &impl ReadSelection,
    memories: bool,
) -> Result<FolderExchange> {
    selection.check_read()?;
    let data = selection.worktree();
    let documents = read_documents_with_policy(
        &data.checkout.join(".engram"),
        LIMITS,
        false,
        true,
        &mut |_, _| Ok(()),
    )?;
    let exchange = folder_from_documents_profile(documents, false, memories)?;
    exchange
        .tree
        .validate_folder()
        .map_err(|error| TaskSyncRefusal::InvalidGraph.classify(error))?;
    selection.check_read()?;
    Ok(exchange)
}

pub(crate) fn folder_from_documents(
    documents: BTreeMap<String, Vec<u8>>,
    verify_inventory: bool,
) -> Result<FolderExchange> {
    folder_from_documents_profile(documents, verify_inventory, false)
}

pub(in crate::task_sync) fn folder_from_documents_profile(
    mut documents: BTreeMap<String, Vec<u8>>,
    verify_inventory: bool,
    memories: bool,
) -> Result<FolderExchange> {
    let project = documents
        .remove("project.json")
        .ok_or_else(|| TaskSyncRefusal::InvalidGraph.invalid("project.json missing"))?;
    let envelope: FolderProjectDocument = crate::task_sync::parse(&project)
        .map_err(|error| TaskSyncRefusal::InvalidGraph.classify(error))?;
    if let Some(profile) = &envelope.memory_profile {
        anyhow::ensure!(
            profile == crate::task_sync::memories::FORMAT,
            "unsupported memory capability"
        );
        anyhow::ensure!(
            memories,
            super::TaskSyncRefusal::MemoryProfileRequiresOptIn
                .invalid("memory-capable profile requires explicit --include-memories")
        );
    }
    envelope.folder_exchange.one_basis()?;
    envelope.profile.options().validate()?;
    if envelope.project.notes_included != envelope.profile.include_notes {
        return Err(TaskSyncRefusal::InvalidGraph
            .invalid("task folder profile and tree disclosure differ")
            .into());
    }
    documents.insert(
        "project.json".into(),
        pretty(&envelope.project).map_err(|error| TaskSyncRefusal::InvalidGraph.classify(error))?,
    );
    let tree = TaskTree::from_stored_documents(&documents)
        .map_err(|error| TaskSyncRefusal::InvalidGraph.classify(error))?;
    let fingerprint = documents_fingerprint(&tree.folder_documents()?);
    if verify_inventory {
        let fingerprint_consistent = envelope
            .folder_exchange
            .export_basis
            .as_ref()
            .is_none_or(|basis| basis.inventory_fingerprint == fingerprint);
        let root_consistent = match &envelope.folder_exchange.incremental {
            None => true,
            Some(basis) => {
                basis.task_count == tree.tasks.len() as u64
                    && basis.inventory_root
                        == tree.tasks.iter().try_fold(
                            crate::task_sync::inventory::InventoryRoot::ZERO,
                            crate::task_sync::inventory::InventoryRoot::including,
                        )?
            }
        };
        let consistent = fingerprint_consistent && root_consistent;
        if !consistent {
            return Err(TaskSyncRefusal::InvalidGraph
                .invalid("task folder exchange inventory fingerprint is inconsistent")
                .into());
        }
    }
    Ok(FolderExchange {
        tree,
        export_basis: fingerprint,
        profile: envelope.profile,
    })
}

/// Reads one folder project document as a destination basis, with the same
/// file bounds as a folder read.
///
/// # Errors
///
/// Refuses a linked, irregular, oversized, malformed or incomplete document.
pub fn read_folder_basis(path: &Path) -> Result<FolderBasis> {
    let bytes = read_file_with(path, LIMITS, &mut |_, _| Ok(()))?;
    folder_basis_from_bytes(&bytes)
}

pub(crate) fn folder_basis_from_bytes(bytes: &[u8]) -> Result<FolderBasis> {
    let envelope: FolderProjectDocument = crate::task_sync::parse(bytes)
        .map_err(|error| TaskSyncRefusal::InvalidGraph.classify(error))?;
    if let Some(profile) = &envelope.memory_profile {
        anyhow::ensure!(
            profile == crate::task_sync::memories::FORMAT,
            "unsupported memory capability"
        );
    }
    if envelope.project.format != crate::task_sync::FORMAT {
        return Err(TaskSyncRefusal::InvalidGraph
            .invalid("unsupported task format")
            .into());
    }
    envelope.folder_exchange.one_basis()?;
    envelope.profile.options().validate()?;
    if envelope.project.notes_included != envelope.profile.include_notes {
        return Err(TaskSyncRefusal::InvalidGraph
            .invalid("task folder basis profile and disclosure differ")
            .into());
    }
    let export_basis = envelope
        .folder_exchange
        .export_basis
        .map(|basis| basis.inventory_fingerprint);
    if export_basis.as_ref().is_some_and(|basis| {
        basis.len() != 64
            || !basis
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    }) {
        return Err(TaskSyncRefusal::InvalidGraph
            .invalid("task folder basis fingerprint is malformed")
            .into());
    }
    Ok(FolderBasis {
        project_id: envelope.project.project_id,
        profile: envelope.profile,
        export_basis,
        incremental: envelope.folder_exchange.incremental,
        memory_capable: envelope.memory_profile.is_some(),
    })
}

fn read_stored(path: &Path) -> Result<TaskTree> {
    Ok(stored_tree(&read_documents(path)?)?)
}

fn stored_tree(
    documents: &BTreeMap<String, Vec<u8>>,
) -> Result<TaskTree, crate::storage::StoreError> {
    TaskTree::from_stored_documents(documents)
        .map_err(|error| TaskSyncRefusal::InvalidGraph.classify(error))
}

/// Read retained bytes without applying today's note disclosure admission.
pub(crate) fn read_documents(path: &Path) -> Result<BTreeMap<String, Vec<u8>>> {
    let documents = read_raw_documents(path)?;
    stored_tree(&documents)?;
    Ok(documents)
}

fn read_raw_documents(path: &Path) -> Result<BTreeMap<String, Vec<u8>>> {
    read_raw_documents_with_tasks(path, true)
}

fn read_raw_documents_with_tasks(
    path: &Path,
    require_tasks: bool,
) -> Result<BTreeMap<String, Vec<u8>>> {
    read_documents_with(path, LIMITS, require_tasks, &mut |_, _| Ok(()))
}

fn read_documents_with(
    path: &Path,
    limits: Limits,
    require_tasks: bool,
    checkpoint: &mut Checkpoint<'_>,
) -> Result<BTreeMap<String, Vec<u8>>> {
    read_documents_with_policy(path, limits, require_tasks, false, checkpoint)
}

fn read_documents_with_policy(
    path: &Path,
    limits: Limits,
    require_tasks: bool,
    allow_policy: bool,
    checkpoint: &mut Checkpoint<'_>,
) -> Result<BTreeMap<String, Vec<u8>>> {
    Ok(read_documents_with_memory_mode(
        path,
        limits,
        require_tasks,
        allow_policy,
        checkpoint,
        MemoryRecovery::None,
    )?
    .0)
}

fn read_documents_with_memory_mode(
    path: &Path,
    limits: Limits,
    require_tasks: bool,
    allow_policy: bool,
    checkpoint: &mut Checkpoint<'_>,
    recovery: MemoryRecovery<'_>,
) -> Result<(BTreeMap<String, Vec<u8>>, usize)> {
    regular_directory(path)?;
    let mut documents = BTreeMap::new();
    let mut total_bytes = 0;
    let mut task_count = 0;
    let mut has_tasks = false;
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let name = entry.file_name();
        if name == "project.json" {
            add_document(
                &mut documents,
                &mut total_bytes,
                "project.json".into(),
                &entry.path(),
                limits,
                checkpoint,
            )?;
        } else if name == "tasks" {
            has_tasks = true;
            regular_directory(&entry.path())?;
            for task in fs::read_dir(entry.path())? {
                let task = task?;
                let name = task.file_name().into_string().map_err(|raw| {
                    let display =
                        super::data_worktree::format_malformed_bytes(raw.as_encoded_bytes());
                    TaskSyncRefusal::DestinationNonUtf8Name.invalid(format!(
                        "data worktree task folder check found a non-UTF8 task filename (.engram/tasks/{display}); rename or remove the non-UTF-8 entry under .engram/tasks/ in the data worktree and retry"
                    ))
                })?;
                task_count += 1;
                if task_count > limits.tasks {
                    return Err(TaskSyncRefusal::DestinationTaskLimit
                        .invalid("task candidate count limit exceeded")
                        .into());
                }
                add_document(
                    &mut documents,
                    &mut total_bytes,
                    format!("tasks/{name}"),
                    &task.path(),
                    limits,
                    checkpoint,
                )?;
            }
        } else if allow_policy && name == "evidence" {
            evidence::validate(&entry.path())?;
        } else if allow_policy && name == "memories" {
            if matches!(recovery, MemoryRecovery::None) {
                let (_, bytes) = crate::task_sync::memories::directory::read_root_with_bytes(
                    &crate::task_sync::setup::PrivateDirectory::open(path)?,
                )?;
                total_bytes = total_bytes
                    .checked_add(bytes)
                    .context("combined tree byte overflow")?;
                anyhow::ensure!(
                    total_bytes <= limits.tree_bytes,
                    "combined task and memory tree exceeds byte bound"
                );
            }
        } else if allow_policy && (name == ".gitignore" || name == ".gitattributes") {
            let policy_name = name.to_string_lossy();
            let bytes = read_file_with(&entry.path(), limits, checkpoint).map_err(|error| {
                augment_task_sync_refusal(error, |reason| {
                    format!(
                        "{reason} (.engram/{policy_name}, limit {} bytes; preserve any loose edits outside .engram/, restore committed .engram/{policy_name} from data HEAD or move the loose file out of .engram/, and retry)",
                        limits.file_bytes
                    )
                })
            })?;
            total_bytes += bytes.len();
            if total_bytes > limits.tree_bytes {
                return Err(TaskSyncRefusal::DestinationTreeLimit
                    .invalid("task data and policy files exceed byte bound")
                    .into());
            }
        } else if let MemoryRecovery::Capability(intended) = recovery
            && name.to_str().is_some_and(is_memory_profile_pending)
        {
            let pending_name = name.to_string_lossy();
            let bytes = read_file_with(&entry.path(), limits, checkpoint).map_err(|error| {
                augment_task_sync_refusal(error, |reason| {
                    format!(
                        "{reason} (.engram/{pending_name}, limit {} bytes; preserve the staged file outside .engram/, restore the committed .engram/ folder from data HEAD, and retry export)",
                        limits.file_bytes
                    )
                })
            })?;
            anyhow::ensure!(
                intended.starts_with(&bytes),
                "pending memory capability differs from retained selection at .engram/{pending_name}; preserve the staged file outside .engram/, restore the committed .engram/ folder from data HEAD, and retry export"
            );
            total_bytes = total_bytes
                .checked_add(bytes.len())
                .context("capability staging byte overflow")?;
        } else {
            return Err(TaskSyncRefusal::DestinationUnknownEntry
                .invalid("unknown task directory entry")
                .into());
        }
    }
    if require_tasks && !has_tasks {
        return Err(TaskSyncRefusal::DestinationMissingTasks
            .invalid("tasks directory missing")
            .into());
    }
    anyhow::ensure!(
        total_bytes <= limits.tree_bytes,
        "combined task and memory tree exceeds byte bound"
    );
    Ok((documents, total_bytes))
}

pub(in crate::task_sync) fn read_resolved_data_folder_for_memory_recovery(
    selection: &impl ReadSelection,
) -> Result<(FolderExchange, usize)> {
    selection.check_read()?;
    let data = selection.worktree();
    let file_limit =
        usize::try_from(MAX_FILE_BYTES).context("file byte limit exceeds addressable size")?;
    let intended = if memory_profile_recovery_pending(&AdmittedRead(data))? {
        let root = super::setup::PrivateDirectory::open(
            &data.select_admitted_folder(&data.checkout.join(".engram"))?,
        )
        .context(
            "failed to open .engram/ during memory capability recovery; preserve any loose files, restore the committed .engram/ directory from data HEAD, and retry export",
        )?;
        let bytes = root
            .read_bounded(Path::new("project.json"), file_limit)
            .with_context(|| {
                format!(
                    "failed to read .engram/project.json during memory capability recovery (limit {file_limit} bytes); preserve any loose edits outside .engram/, restore committed .engram/project.json from data HEAD, and retry export"
                )
            })?
            .context("current project envelope missing at .engram/project.json; preserve any loose edits outside .engram/, restore committed .engram/project.json from data HEAD, and retry export")?;
        let mut envelope: FolderProjectDocument = super::parse(&bytes).map_err(|error| {
            augment_invalid_work(
                error,
                "current project envelope .engram/project.json",
                "preserve any loose edits outside .engram/, restore committed .engram/project.json from data HEAD, and retry export",
            )
        })?;
        envelope.memory_profile = Some(super::memories::FORMAT.into());
        Some(pretty(&envelope)?)
    } else {
        None
    };
    let (documents, bytes) = read_documents_with_memory_mode(
        &data.checkout.join(".engram"),
        LIMITS,
        false,
        true,
        &mut |_, _| Ok(()),
        intended
            .as_deref()
            .map_or(MemoryRecovery::Keys, MemoryRecovery::Capability),
    )?;
    let folder = folder_from_documents_profile(documents, intended.is_some(), true)?;
    folder.tree.validate_folder()?;
    selection.check_read()?;
    Ok((folder, bytes))
}

fn is_memory_profile_pending(name: &str) -> bool {
    name.strip_prefix("project-")
        .and_then(|name| name.strip_suffix(".pending"))
        .is_some_and(|id| uuid::Uuid::parse_str(id).is_ok_and(|parsed| parsed.to_string() == id))
}

/// Reports only the recognized capability staging namespace, without mutation.
///
/// # Errors
/// Refuses unsafe directory access. Standalone selections also refuse worktree
/// drift. Commands leave that check to the write owner.
pub fn memory_profile_recovery_pending(selection: &impl ReadSelection) -> Result<bool> {
    let path = selection.select_read_folder(&selection.worktree().checkout.join(".engram"))?;
    capability_staging_at(&path)
}

pub(crate) fn require_no_capability_staging(
    data: &super::data_worktree::DataWorktree,
) -> Result<()> {
    if capability_staging_at(&data.checkout.join(".engram"))? {
        return Err(TaskSyncRefusal::IncrementalBasisUnavailable
            .invalid("memory capability staging is pending; run `engram task-sync export DIRECTORY --include-memories --memory-recovery-basis OWN_EXPORT` (where DIRECTORY is this checkout's .engram folder; keep the original selection and `--branch` options if used) before continuing. Add `--rebuild` to replace an unfinished combined export")
            .into());
    }
    Ok(())
}

fn capability_staging_at(path: &Path) -> Result<bool> {
    if !path.try_exists().with_context(|| {
        format!(
            "failed to inspect {} while checking memory capability staging; preserve any loose files, restore the committed .engram/ directory from data HEAD, and retry export",
            path.display()
        )
    })? {
        return Ok(false);
    }
    let root = super::setup::PrivateDirectory::open(path).with_context(|| {
        format!(
            "failed to open {} while checking memory capability staging; preserve any loose files, restore the committed .engram/ directory from data HEAD, and retry export",
            path.display()
        )
    })?;
    Ok(root
        .names(MAX_TASKS)
        .with_context(|| {
            format!(
                "failed to list {} while checking memory capability staging; preserve any loose files, restore the committed .engram/ directory from data HEAD, and retry export",
                path.display()
            )
        })?
        .iter()
        .any(|name| name.to_str().is_some_and(is_memory_profile_pending)))
}

pub(in crate::task_sync) fn memory_export_task_bytes(
    tree: &TaskTree,
    profile: &ExportProfile,
) -> Result<usize> {
    let (mut documents, _) = prepare_folder_documents(&tree.folder_documents()?, profile)?;
    let mut envelope: FolderProjectDocument = super::parse(&documents["project.json"])?;
    envelope.memory_profile = Some(super::memories::FORMAT.into());
    documents.insert("project.json".into(), pretty(&envelope)?);
    Ok(documents.values().map(Vec::len).sum())
}

/// Recovers interrupted capability publication against an explicit retained
/// envelope. All root entries and staging bytes are admitted before cleanup.
///
/// # Errors
/// Refuses changed envelopes, unrelated files, unsafe paths or staged bytes
/// that are not a prefix of the intended capability envelope.
pub fn recover_memory_profile(
    data: &super::data_worktree::DataWorktree,
    retained: &Path,
) -> Result<()> {
    let held = super::memories::directory::publication_lock(data)?;
    recover_memory_profile_locked(data, retained, &held)
}

/// Recovers the capability under the encompassing export's fence.
///
/// # Errors
/// Refuses unrelated or changed staging content.
pub fn recover_memory_profile_locked(
    data: &super::data_worktree::DataWorktree,
    retained: &Path,
    held: &super::memories::directory::PublicationLock,
) -> Result<()> {
    if clear_memory_profile_staging_locked(data, retained, held)? {
        enable_memory_profile(data)?;
    }
    Ok(())
}

/// Validate and remove interrupted capability staging under the publication
/// fence. The combined task writer publishes the replacement envelope.
///
/// # Errors
/// Refuses a changed worktree, invalid envelope or unrelated staging before
/// removing any staged file.
pub fn clear_memory_profile_staging_locked(
    data: &super::data_worktree::DataWorktree,
    retained: &Path,
    held: &super::memories::directory::PublicationLock,
) -> Result<bool> {
    let Some((root, pending)) = capability_staging_for_recovery(data, retained, held)? else {
        return Ok(false);
    };
    data.check_head()?;
    let remedy = super::memories::directory::INTERRUPTED_PUBLICATION_REMEDY;
    for name in pending {
        root.dir().remove_file(&name).with_context(|| {
            format!(
                "failed to remove admitted capability staging file .engram/{}; {remedy}",
                name.to_string_lossy()
            )
        })?;
    }
    Ok(true)
}

/// Admit capability staging without removing it.
///
/// # Errors
/// Refuses an invalid envelope or unrelated staging under the publication fence.
/// Standalone selections also refuse worktree drift; commands leave that check
/// to the write owner.
pub fn validate_memory_profile_staging_locked(
    selection: &impl ReadSelection,
    retained: &Path,
    held: &super::memories::directory::PublicationLock,
) -> Result<()> {
    if capability_staging_for_recovery(selection, retained, held)?.is_some() {
        selection.check_read()?;
    }
    Ok(())
}

fn capability_staging_for_recovery(
    selection: &impl ReadSelection,
    retained: &Path,
    held: &super::memories::directory::PublicationLock,
) -> Result<Option<(super::setup::PrivateDirectory, Vec<std::ffi::OsString>)>> {
    use crate::task_sync::setup::PrivateDirectory;
    let data = selection.worktree();
    held.validate(data)?;
    selection.check_read()?;
    if !memory_profile_recovery_pending(&AdmittedRead(data))? {
        return Ok(None);
    }
    let file_limit =
        usize::try_from(MAX_FILE_BYTES).context("file byte limit exceeds addressable size")?;
    let root = PrivateDirectory::open(
        &data.select_admitted_folder(&data.checkout.join(".engram"))?,
    )
    .context(
        "failed to open .engram/ during memory capability recovery; preserve any loose files, restore the committed .engram/ directory from data HEAD, and retry export",
    )?;
    let retained_dir = PrivateDirectory::open(retained).with_context(|| {
        format!(
            "failed to open retained recovery directory {}; verify the --memory-recovery-basis path and retry export",
            retained.display()
        )
    })?;
    let before = retained_dir
        .read_bounded(Path::new("project.json"), file_limit)
        .with_context(|| {
            format!(
                "failed to read retained project envelope {}/project.json (limit {file_limit} bytes); provide an ordinary retained .engram/project.json within 1 MiB for --memory-recovery-basis and retry export",
                retained.display()
            )
        })?
        .with_context(|| {
            format!(
                "retained project envelope missing at {}/project.json; provide an intact --memory-recovery-basis copy containing project.json from the matching committed data export and retry export",
                retained.display()
            )
        })?;
    let envelope: FolderProjectDocument = crate::task_sync::parse(&before).map_err(|error| {
        augment_invalid_work(
            error,
            &format!("retained project envelope {}/project.json", retained.display()),
            "provide an intact --memory-recovery-basis copy with a valid project.json from the matching committed data export and retry export",
        )
    })?;
    anyhow::ensure!(
        envelope
            .memory_profile
            .as_deref()
            .is_none_or(|profile| profile == super::memories::FORMAT),
        "unsupported retained memory capability; pass a --memory-recovery-basis from a supported Engram memory profile or restore the committed .engram/ folder from data HEAD"
    );
    let current = root
        .read_bounded(Path::new("project.json"), file_limit)
        .with_context(|| {
            format!(
                "failed to read .engram/project.json during memory capability recovery (limit {file_limit} bytes); preserve any loose edits outside .engram/, restore committed .engram/project.json from data HEAD, and retry export"
            )
        })?
        .context("current project envelope missing at .engram/project.json; preserve any loose edits outside .engram/, restore committed .engram/project.json from data HEAD, and retry export")?;
    let mut current_envelope: FolderProjectDocument =
        crate::task_sync::parse(&current).map_err(|error| {
            augment_invalid_work(
                error,
                "current project envelope .engram/project.json",
                "preserve any loose edits outside .engram/, restore committed .engram/project.json from data HEAD, and retry export",
            )
        })?;
    anyhow::ensure!(
        current_envelope.project.project_id == envelope.project.project_id,
        "memory capability recovery project changed; pass the matching --memory-recovery-basis for this project or restore the committed .engram/ folder from data HEAD"
    );
    current_envelope.memory_profile = Some(super::memories::FORMAT.into());
    let intended = pretty(&current_envelope)?;
    let (documents, _) = read_documents_with_memory_mode(
        &data.checkout.join(".engram"),
        LIMITS,
        false,
        true,
        &mut |_, _| Ok(()),
        MemoryRecovery::Capability(&intended),
    )?;
    folder_from_documents_profile(documents, true, true)?
        .tree
        .validate_folder()?;
    let mut pending = Vec::new();
    for name in root.names(MAX_TASKS).context(
        "failed to list .engram/ during memory capability recovery; preserve any loose files, restore the committed .engram/ directory from data HEAD, and retry export",
    )? {
        if name.to_str().is_some_and(is_memory_profile_pending) {
            let bytes = root
                .read_bounded(Path::new(&name), file_limit)
                .with_context(|| {
                    format!(
                        "failed to read memory capability staging file .engram/{} (limit {file_limit} bytes); preserve the file outside .engram/, restore the committed .engram/ folder from data HEAD, and retry export",
                        name.to_string_lossy()
                    )
                })?
                .with_context(|| {
                    format!(
                        "capability staging file disappeared: .engram/{}; wait for concurrent changes to finish and retry recovery",
                        name.to_string_lossy()
                    )
                })?;
            anyhow::ensure!(
                intended.starts_with(&bytes),
                "pending memory capability changed during recovery at .engram/{}; preserve the staged file outside .engram/, restore the committed .engram/ folder from data HEAD, and retry export",
                name.to_string_lossy()
            );
            pending.push(name);
        }
    }
    anyhow::ensure!(
        root.read_bounded(Path::new("project.json"), file_limit)
            .with_context(|| {
                format!(
                    "failed to re-read .engram/project.json during memory capability recovery (limit {file_limit} bytes); preserve any loose edits outside .engram/, restore committed .engram/project.json from data HEAD, and retry export"
                )
            })?
            .as_ref()
            == Some(&current),
        "project envelope changed during recovery at .engram/project.json; wait for concurrent changes to finish, restore committed .engram/project.json from data HEAD if needed, and retry export"
    );
    Ok(Some((root, pending)))
}

/// Explicitly advertises the memory capability in the shared project envelope.
/// Old readers reject this unknown field instead of claiming complete import.
///
/// # Errors
/// Refuses unsafe paths, unsupported envelopes or a concurrently changed file.
pub fn enable_memory_profile(data: &super::data_worktree::DataWorktree) -> Result<()> {
    let file_limit =
        usize::try_from(MAX_FILE_BYTES).context("file byte limit exceeds addressable size")?;
    let root = crate::task_sync::setup::PrivateDirectory::open(
        &data.select_admitted_folder(&data.checkout.join(".engram"))?,
    )
    .context(
        "failed to open .engram/ before memory capability publication; preserve any loose files, restore the committed .engram/ directory from data HEAD, and retry export",
    )?;
    let before = root
        .read_bounded(Path::new("project.json"), file_limit)
        .with_context(|| {
            format!(
                "failed to read .engram/project.json before memory capability publication (limit {file_limit} bytes); preserve any loose edits outside .engram/, restore committed .engram/project.json from data HEAD, and retry export"
            )
        })?
        .context("project envelope missing at .engram/project.json; preserve any loose edits outside .engram/, restore committed .engram/project.json from data HEAD, and retry export")?;
    let Some(bytes) = with_memory_capability(&before).map_err(|error| {
        if let Some(crate::storage::StoreError::InvalidWork(reason)) =
            error.downcast_ref::<crate::storage::StoreError>()
        {
            crate::storage::StoreError::InvalidWork(format!(
                "{reason} (current project envelope .engram/project.json); preserve any loose edits outside .engram/, restore committed .engram/project.json from data HEAD, and retry export"
            ))
            .into()
        } else {
            error.context(
                "failed to prepare memory capability for .engram/project.json; preserve any loose edits outside .engram/, restore committed .engram/project.json from data HEAD, and retry export",
            )
        }
    })? else {
        data.revalidate()?;
        return Ok(());
    };
    data.revalidate()?;
    let pending = format!("project-{}.pending", uuid::Uuid::new_v4());
    let remedy = super::memories::directory::INTERRUPTED_PUBLICATION_REMEDY;
    let mut file = root
        .open_file(Path::new(&pending), true, true)
        .with_context(|| {
            format!("failed to create capability staging file .engram/{pending}; {remedy}")
        })?;
    file.write_all(&bytes).with_context(|| {
        format!("failed to write capability staging file .engram/{pending}; {remedy}")
    })?;
    crate::durability::sync_file(&file).with_context(|| {
        format!("failed to sync capability staging file .engram/{pending}; {remedy}")
    })?;
    drop(file);
    anyhow::ensure!(
        root.read_bounded(Path::new("project.json"), file_limit)
            .with_context(|| {
                format!(
                    "failed to re-read .engram/project.json before memory capability publication (limit {file_limit} bytes); preserve any loose edits outside .engram/, restore committed .engram/project.json from data HEAD, and retry export"
                )
            })?
            .as_ref()
            == Some(&before),
        "project envelope changed before capability publication at .engram/project.json; preserve any loose edits, restore committed .engram/project.json from data HEAD, and retry export"
    );
    root.dir()
        .rename(&pending, root.dir(), "project.json")
        .with_context(|| {
            format!("failed to publish .engram/project.json from .engram/{pending}; {remedy}")
        })?;
    Ok(())
}

fn augment_invalid_work(
    error: crate::storage::StoreError,
    path: &str,
    remedy: &str,
) -> anyhow::Error {
    match error {
        crate::storage::StoreError::InvalidWork(reason) => {
            crate::storage::StoreError::InvalidWork(format!("{reason} ({path}); {remedy}")).into()
        }
        other => anyhow::Error::from(other).context(format!("invalid {path}; {remedy}")),
    }
}

fn augment_task_sync_refusal(
    error: anyhow::Error,
    augment: impl FnOnce(&str) -> String,
) -> anyhow::Error {
    if let Some(crate::storage::StoreError::TaskSyncRefused { refusal, inner }) =
        error.downcast_ref::<crate::storage::StoreError>()
        && let crate::storage::StoreError::InvalidWork(reason) = inner.as_ref()
    {
        return refusal.invalid(augment(reason)).into();
    }
    let detail = augment(&error.to_string());
    error.context(detail)
}

pub(crate) fn memory_capability_bytes(path: &Path) -> Result<Option<Vec<u8>>> {
    let before = read_file_with(path, LIMITS, &mut |_, _| Ok(()))?;
    with_memory_capability(&before)
}

pub(crate) fn memory_capability_bytes_from_slice(before: &[u8]) -> Result<Option<Vec<u8>>> {
    with_memory_capability(before)
}

fn with_memory_capability(before: &[u8]) -> Result<Option<Vec<u8>>> {
    let mut envelope: FolderProjectDocument = crate::task_sync::parse(before)?;
    if let Some(profile) = &envelope.memory_profile {
        anyhow::ensure!(
            profile == crate::task_sync::memories::FORMAT,
            "unsupported memory capability"
        );
        return Ok(None);
    }
    envelope.memory_profile = Some(crate::task_sync::memories::FORMAT.into());
    Ok(Some(pretty(&envelope)?))
}

/// Preflight existing output without recording a pending operation.
pub(crate) fn matching_destination(
    path: &Path,
    documents: &BTreeMap<String, Vec<u8>>,
) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) if read_documents(path)? == *documents => Ok(true),
        Ok(_) => Err(occupied().into()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

/// Refuse documents that `write_documents` could never publish. It reads
/// nothing from disk, so a caller can check it before changing anything.
pub(crate) fn admit_documents(documents: &BTreeMap<String, Vec<u8>>) -> Result<()> {
    let tree = stored_tree(documents)?;
    if tree.project.notes_included && tree.tasks.is_empty() {
        return Err(TaskSyncRefusal::InvalidGraph
            .invalid("notes_included requires at least one task")
            .into());
    }
    admit_limits(documents)
}

/// Refuse documents over a candidate limit, naming the first limit exceeded.
fn admit_limits(documents: &BTreeMap<String, Vec<u8>>) -> Result<()> {
    admit_limits_with(documents, LIMITS)
}

fn admit_limits_with(documents: &BTreeMap<String, Vec<u8>>, limits: Limits) -> Result<()> {
    let refusal = if documents.len().saturating_sub(1) > limits.tasks {
        TaskSyncRefusal::DestinationTaskLimit
    } else if documents
        .values()
        .any(|bytes| bytes.len() as u64 > limits.file_bytes)
    {
        TaskSyncRefusal::DestinationFileLimit
    } else if documents.values().map(Vec::len).sum::<usize>() > limits.tree_bytes {
        TaskSyncRefusal::DestinationTreeLimit
    } else {
        return Ok(());
    };
    Err(refusal
        .invalid("export exceeds the supported task candidate limits")
        .into())
}

/// Refuse an incremental or complete folder write the readers could not take
/// back: a written file over the per-file limit, or a resulting folder of
/// `tasks` task files holding `task_bytes`, beside its envelope and the
/// `policy_bytes` of its policy files, over the task or size limit. Only the
/// written files are inspected, never the whole folder.
pub(crate) fn admit_written(
    files: &BTreeMap<String, Option<String>>,
    tasks: u64,
    task_bytes: u64,
    policy_bytes: u64,
) -> Result<()> {
    // The readers count the envelope and the folder's policy files too.
    let envelope = (files
        .get("project.json")
        .and_then(Option::as_ref)
        .map_or(0, String::len) as u64)
        .saturating_add(policy_bytes);
    let total_bytes = task_bytes.saturating_add(envelope);
    if tasks > LIMITS.tasks as u64 {
        return Err(TaskSyncRefusal::DestinationTaskLimit
            .invalid(format!(
                "export holds {tasks} tasks, more than the {} a folder may hold; nothing was written. Archive, delete, or narrow tasks so the shared folder stays within the limit, then export again",
                LIMITS.tasks
            ))
            .into());
    }
    if let Some((path, bytes)) = files.iter().find_map(|(path, bytes)| {
        bytes
            .as_ref()
            .filter(|bytes| bytes.len() as u64 > LIMITS.file_bytes)
            .map(|bytes| (path, bytes.len()))
    }) {
        return Err(TaskSyncRefusal::DestinationFileLimit
            .invalid(format!(
                "export file {path} holds {bytes} bytes, more than the {} a shared file may hold; nothing was written. Shorten or split that document to stay within the limit, then export again",
                LIMITS.file_bytes
            ))
            .into());
    }
    if total_bytes > LIMITS.tree_bytes as u64 {
        return Err(TaskSyncRefusal::DestinationTreeLimit
            .invalid(format!(
                "export folder files (tasks, envelope, policy, and any selected memory component) together hold {total_bytes} bytes, more than the {} a folder may hold; nothing was written. Select fewer memories, or remove or shorten tasks from the exchange, then export again",
                LIMITS.tree_bytes
            ))
            .into());
    }
    Ok(())
}

/// The limits the complete folder reader enforces, for a folder whose task
/// count and stored size an incremental import derived from a verified delta:
/// a delta never accepts a folder the complete route would then refuse.
///
/// # Errors
/// Refuses more tasks than a folder may hold, and a folder larger than the
/// tree limit, naming the counts.
pub(crate) fn admit_folder_size(tasks: u64, folder_bytes: u64) -> Result<()> {
    let refusal = if tasks > LIMITS.tasks as u64 {
        TaskSyncRefusal::DestinationTaskLimit.invalid(format!(
            "the incoming folder holds {tasks} tasks, more than the {} a folder may hold; resolve the merge so the shared folder stays within it, then import again",
            LIMITS.tasks
        ))
    } else if folder_bytes > LIMITS.tree_bytes as u64 {
        TaskSyncRefusal::DestinationTreeLimit.invalid(format!(
            "the incoming folder holds {folder_bytes} bytes, more than the {} a folder may hold; resolve the merge so the shared folder stays within it, then import again",
            LIMITS.tree_bytes
        ))
    } else {
        return Ok(());
    };
    Err(refusal.into())
}

/// An export that writes no task file still publishes the memory component
/// beside the folder as it stands, with its envelope advertising that
/// component: refuse, before anything is written, a component that would
/// take the folder past its size limit.
///
/// # Errors
/// Refuses an oversized folder by name.
pub(crate) fn admit_memories_beside(
    folder: &Path,
    task_bytes: u64,
    memory_bytes: u64,
) -> Result<()> {
    let mut bytes = task_bytes.saturating_add(memory_bytes);
    for name in ["project.json", ".gitignore", ".gitattributes"] {
        if let Ok(meta) = fs::symlink_metadata(folder.join(name)) {
            bytes = bytes.saturating_add(meta.len());
        }
    }
    // [`enable_memory_profile`] adds the capability to an envelope that
    // lacks it; one it cannot read is refused there by name. The read stays
    // within the per-file limit even if the file is replaced meanwhile.
    let read_bounded = |path: &Path| -> Option<Vec<u8>> {
        let mut bytes = Vec::new();
        fs::File::open(path)
            .ok()?
            .take(MAX_FILE_BYTES)
            .read_to_end(&mut bytes)
            .ok()?;
        Some(bytes)
    };
    if let Ok(meta) = fs::symlink_metadata(folder.join("project.json"))
        && meta.is_file()
        && meta.len() <= MAX_FILE_BYTES
        && let Some(before) = read_bounded(&folder.join("project.json"))
        && let Ok(mut envelope) = crate::task_sync::parse::<FolderProjectDocument>(&before)
        && envelope.memory_profile.is_none()
    {
        envelope.memory_profile = Some(crate::task_sync::memories::FORMAT.into());
        let advertised = u64::try_from(pretty(&envelope)?.len())?;
        bytes = bytes.saturating_add(advertised.saturating_sub(meta.len()));
    }
    if bytes > LIMITS.tree_bytes as u64 {
        return Err(TaskSyncRefusal::DestinationTreeLimit
            .invalid(format!(
                "the folder's files and the selected memory component together hold {bytes} bytes, more than the {} a folder may hold; nothing was written. Select fewer memories, or remove tasks from the exchange",
                LIMITS.tree_bytes
            ))
            .into());
    }
    Ok(())
}

fn occupied() -> crate::storage::StoreError {
    TaskSyncRefusal::DestinationOccupied
        .invalid("export destination already contains a different candidate")
}

fn destination_parent(path: &Path) -> Result<&Path> {
    path.parent().ok_or_else(|| {
        TaskSyncRefusal::DestinationNoParent
            .invalid("export directory has no parent")
            .into()
    })
}

/// Publish already selected documents, preserving exact bytes on retry.
pub(crate) fn write_documents(path: &Path, documents: &BTreeMap<String, Vec<u8>>) -> Result<()> {
    admit_documents(documents)?;
    let absolute = std::path::absolute(path)?;
    let path = absolute.as_path();
    if matching_destination(path, documents)? {
        return Ok(());
    }
    let parent = destination_parent(path)?;
    regular_directory(parent)?;
    let staging = parent.join(format!(".engram-task-candidate-{}", uuid::Uuid::now_v7()));
    fs::create_dir(&staging)?;
    let result = (|| {
        fs::create_dir(staging.join("tasks"))?;
        for (relative, bytes) in documents {
            use std::io::Write;
            let mut file = fs::File::create(staging.join(relative))?;
            file.write_all(bytes)?;
            crate::durability::sync_file(&file)?;
        }
        super::publication::publish(&staging, path)?;
        Ok(())
    })();
    if result.is_err() {
        // The UUID staging path was created by this call under the checked parent.
        let _ = fs::remove_dir_all(&staging);
    }
    result
}

fn add_document(
    documents: &mut BTreeMap<String, Vec<u8>>,
    total: &mut usize,
    name: String,
    path: &Path,
    limits: Limits,
    checkpoint: &mut Checkpoint<'_>,
) -> Result<()> {
    let bytes = read_file_with(path, limits, checkpoint).with_context(|| {
        let display_path = super::git::plain_path(path).unwrap_or_else(|| path.to_path_buf());
        format!("reading {}", display_path.display())
    })?;
    *total += bytes.len();
    if *total > limits.tree_bytes {
        return Err(TaskSyncRefusal::DestinationTreeLimit
            .invalid("task candidate byte limit exceeded")
            .into());
    }
    documents.insert(name, bytes);
    Ok(())
}

/// Publish a validated directory once. Existing divergent candidates are preserved.
///
/// # Errors
/// Refuses overwrite, links, invalid data, or an I/O failure.
pub fn write(path: &Path, tree: &TaskTree) -> Result<()> {
    write_with(path, tree, LIMITS, &mut |_, _| Ok(()))
}

/// Publishes a complete Git folder with its deterministic exchange envelope.
/// The destination must be absent, or must already contain the exact same
/// bytes from an earlier attempt.
///
/// # Errors
///
/// Refuses an invalid profile, mismatched disclosure, unsafe destination, or
/// I/O failure.
pub fn write_folder(
    path: &Path,
    tree: &TaskTree,
    profile: &ExportProfile,
) -> Result<FolderExchange> {
    write_folder_at(path, tree, profile, false)
}

/// Publish a folder only inside the admitted data checkout, preserving its
/// ordinary policy files and evidence packs on an exact retry. Evidence carrier
/// names and file types are checked without reading their payloads.
/// No branch or index is changed.
///
/// # Errors
/// Refuses worktree drift, unsafe files or an occupied divergent destination.
pub fn write_data_folder(
    data: &super::data_worktree::DataWorktree,
    tree: &TaskTree,
    profile: &ExportProfile,
) -> Result<FolderExchange> {
    write_data_folder_profile(data, tree, profile, false)
}

/// Publishes tasks as part of an explicitly selected memory-capable export.
///
/// # Errors
/// Refuses worktree drift, unsafe files or an occupied divergent destination.
pub fn write_data_folder_with_memories(
    data: &super::data_worktree::DataWorktree,
    tree: &TaskTree,
    profile: &ExportProfile,
) -> Result<FolderExchange> {
    write_data_folder_profile(data, tree, profile, true)
}

fn write_data_folder_profile(
    data: &super::data_worktree::DataWorktree,
    tree: &TaskTree,
    profile: &ExportProfile,
    include_memories: bool,
) -> Result<FolderExchange> {
    let path = data.select_folder(&data.checkout.join(".engram"))?;
    if !include_memories {
        require_task_only_head(data, "export")?;
    }
    write_folder_at(&path, tree, profile, true)
}

pub(crate) fn invalid_memory_export_basis(
    head: &str,
    problem: impl std::fmt::Display,
) -> crate::storage::StoreError {
    TaskSyncRefusal::MemoryExportBasisInvalid.invalid(format!(
        "committed memory basis {head} at .engram/project.json: {problem}; restore, fetch or merge a valid matching project envelope and memory capability from data history, commit the repair, then retry"
    ))
}

pub(crate) fn committed_memory_envelope(bytes: &[u8], head: &str) -> Result<(FolderBasis, bool)> {
    let basis =
        folder_basis_from_bytes(bytes).map_err(|error| invalid_memory_export_basis(head, error))?;
    let envelope: FolderProjectDocument =
        serde_json::from_slice(bytes).map_err(|error| invalid_memory_export_basis(head, error))?;
    Ok((basis, envelope.memory_profile.is_some()))
}

/// Refuses a task-only operation on a data HEAD that carries memories, or
/// whose committed envelope or memory capability is missing or invalid.
pub(crate) fn require_task_only_head(
    data: &super::data_worktree::DataWorktree,
    operation: &str,
) -> Result<()> {
    let Some(head) = &data.head else {
        return Ok(());
    };
    if committed_folder_basis(data, head)?.is_some_and(|basis| basis.memory_capable) {
        return Err(TaskSyncRefusal::MemoryProfileRequiresOptIn
            .invalid(format!(
                "the committed data folder carries the memory component: {operation} with --include-memories"
            ))
            .into());
    }
    Ok(())
}

pub(crate) fn committed_folder_basis(
    data: &super::data_worktree::DataWorktree,
    head: &str,
) -> Result<Option<FolderBasis>> {
    committed_folder_basis_in(&data.checkout, head)
}

pub(crate) fn committed_folder_basis_in(repo: &Path, head: &str) -> Result<Option<FolderBasis>> {
    let entries = super::git::query(
        repo,
        &[
            "ls-tree",
            "-z",
            head,
            "--",
            ".engram/project.json",
            ".engram/memories",
        ],
        false,
        None,
        super::data_worktree::QUERY_BOUND,
    )?;
    let has_memories = entries
        .split(|byte| *byte == 0)
        .any(|entry| entry.ends_with(b"\t.engram/memories"));
    let project = entries
        .split(|byte| *byte == 0)
        .find(|entry| entry.ends_with(b"\t.engram/project.json"));
    let Some(project) = project else {
        anyhow::ensure!(
            !has_memories,
            invalid_memory_export_basis(head, "project envelope is absent while memories exist")
        );
        return Ok(None);
    };
    anyhow::ensure!(
        project.starts_with(b"100644 blob "),
        invalid_memory_export_basis(
            head,
            format!(
                "expected an ordinary 100644 blob, observed {}",
                String::from_utf8_lossy(project)
            )
        )
    );
    let bytes = super::git::query(
        repo,
        &["show", &format!("{head}:.engram/project.json")],
        false,
        None,
        super::data_worktree::QUERY_BOUND,
    )?;
    let (basis, capable) = committed_memory_envelope(&bytes, head)?;
    anyhow::ensure!(
        !has_memories || capable,
        invalid_memory_export_basis(
            head,
            "memories exist but memory_profile capability is absent or null"
        )
    );
    Ok(Some(basis))
}

fn write_folder_at(
    path: &Path,
    tree: &TaskTree,
    profile: &ExportProfile,
    allow_policy: bool,
) -> Result<FolderExchange> {
    let documents = tree
        .folder_documents()
        .map_err(|error| TaskSyncRefusal::InvalidGraph.classify(error))?;
    let (documents, export_basis) = prepare_folder_documents(&documents, profile)?;
    write_folder_documents(path, &documents, allow_policy)?;
    Ok(FolderExchange {
        tree: tree.clone(),
        export_basis,
        profile: profile.clone(),
    })
}

fn write_folder_documents(
    path: &Path,
    documents: &BTreeMap<String, Vec<u8>>,
    allow_policy: bool,
) -> Result<()> {
    admit_limits(documents)?;
    let absolute = std::path::absolute(path)?;
    let path = absolute.as_path();
    match fs::symlink_metadata(path) {
        Ok(_)
            if read_documents_with_policy(path, LIMITS, false, allow_policy, &mut |_, _| {
                Ok(())
            })? == *documents =>
        {
            return Ok(());
        }
        Ok(_) => return Err(occupied().into()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let parent = destination_parent(path)?;
    regular_directory(parent)?;
    let pending = parent.join(format!(".engram-task-candidate-{}", uuid::Uuid::now_v7()));
    fs::create_dir(&pending)?;
    let result = (|| {
        fs::create_dir(pending.join("tasks"))?;
        for (relative, bytes) in documents {
            let mut file = fs::File::create(pending.join(relative))?;
            file.write_all(bytes)?;
            crate::durability::sync_file(&file)?;
        }
        // Re-parse before publication with structural validation and the
        // envelope fingerprint. Retained historical notes need not satisfy
        // today's public disclosure admission until a consumer reads them.
        read_folder_stored(&pending, true)?;
        super::publication::publish(&pending, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(&pending);
    }
    result
}

fn write_with(
    path: &Path,
    tree: &TaskTree,
    limits: Limits,
    checkpoint: &mut Checkpoint<'_>,
) -> Result<()> {
    let absolute = std::path::absolute(path)?;
    let path = absolute.as_path();
    let documents = tree
        .documents()
        .map_err(|error| TaskSyncRefusal::InvalidGraph.classify(error))?;
    admit_limits_with(&documents, limits)?;
    if path.try_exists()? {
        let existing = read_stored(path)?
            .documents()
            .map_err(|error| TaskSyncRefusal::InvalidGraph.classify(error))?;
        if existing == documents {
            return Ok(());
        }
        return Err(occupied().into());
    }
    let parent = destination_parent(path)?;
    regular_directory(parent)?;
    let staging = parent.join(format!(".engram-task-candidate-{}", uuid::Uuid::now_v7()));
    fs::create_dir(&staging)?;
    let result = (|| {
        fs::create_dir(staging.join("tasks"))?;
        for (relative, bytes) in documents {
            fs::write(staging.join(relative), bytes)?;
        }
        // Never replace an existing directory, even one created after the first check.
        checkpoint("before-publish", path)?;
        if path.try_exists()? {
            return Err(TaskSyncRefusal::DestinationAppeared
                .invalid("export destination appeared during preparation")
                .into());
        }
        super::publication::publish(&staging, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(&staging);
    }
    result
}

fn regular_directory(path: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(path)?;
    let refusal = if meta.file_type().is_symlink() {
        TaskSyncRefusal::DestinationLink
    } else if !meta.is_dir() {
        TaskSyncRefusal::DestinationNotDirectory
    } else {
        return Ok(());
    };
    Err(refusal
        .invalid("task candidate directory must be an ordinary directory")
        .into())
}

fn read_file_with(path: &Path, limits: Limits, checkpoint: &mut Checkpoint<'_>) -> Result<Vec<u8>> {
    if regular_file(path)?.len() > limits.file_bytes {
        return Err(TaskSyncRefusal::DestinationFileLimit
            .invalid("task candidate file must be an ordinary bounded file")
            .into());
    }
    let mut bytes = Vec::new();
    checkpoint("before-file-read", path)?;
    fs::File::open(path)?
        .take(limits.file_bytes + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limits.file_bytes {
        return Err(TaskSyncRefusal::DestinationFileGrew
            .invalid("task candidate file grew beyond byte limit")
            .into());
    }
    Ok(bytes)
}

fn regular_file(path: &Path) -> Result<fs::Metadata> {
    let meta = fs::symlink_metadata(path)?;
    let refusal = if meta.file_type().is_symlink() {
        Some(TaskSyncRefusal::DestinationLink)
    } else if !meta.is_file() {
        Some(TaskSyncRefusal::DestinationNotFile)
    } else {
        None
    };
    if let Some(refusal) = refusal {
        return Err(refusal
            .invalid("task candidate file must be an ordinary bounded file")
            .into());
    }
    Ok(meta)
}

#[cfg(test)]
mod tests;
