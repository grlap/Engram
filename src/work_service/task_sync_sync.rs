//! The one-command workflow over the ordinary folder owners and Git.

use super::{FolderMemoryExport, LocalWorkService, MemoryImport};
use crate::{
    WorkId,
    storage::{TaskSyncTaskResult, TaskSyncTaskStatus},
    task_sync::{
        data_worktree::{Budget, DataWorktree},
        directory,
        folder_resolution::TaskComparisonOutput,
        git::{self, ordinary},
        memories::{ImportOutcome, KeyImportResult, WithheldKey, directory as memory_directory},
        progress::ExportProfile,
    },
};
use anyhow::{Context, Result, bail, ensure};
use chrono::Utc;
use serde::Serialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::{self, Write},
    io,
    path::Path,
    process::Command,
};

const DROPPED_MEMORY_PROFILE: &str =
    "the data history drops its memory profile. Restore the profile before syncing";
const DATA_MERGE_CONFLICT: &str = "the data merge has conflicts; resolve them through the existing folder workflow before publishing.";

/// Parameters for an ordinary folder sync.
pub struct FolderSyncOptions<'a> {
    pub remote: &'a str,
    pub branch: &'a str,
    pub origin_machine: Option<&'a str>,
    pub no_push: bool,
    pub include_memories: bool,
}

/// Terminal observation of an ordinary folder sync.
#[derive(Debug, Serialize)]
pub struct FolderSyncReceipt {
    pub local_head: String,
    pub remote_head: Option<String>,
    pub pushed: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub held_tasks: Vec<TaskSyncTaskResult>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub withheld_memories: Vec<WithheldKey>,
}

/// An open Git merge with task files still unmerged.
pub struct FolderGitConflict {
    tasks: Vec<git::GitTaskConflict>,
}

impl fmt::Debug for FolderGitConflict {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("FolderGitConflict")
            .field("task_count", &self.tasks.len())
            .finish()
    }
}

impl fmt::Display for FolderGitConflict {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(DATA_MERGE_CONFLICT)
    }
}

impl std::error::Error for FolderGitConflict {}

impl FolderGitConflict {
    /// Stream the exact stage text as a single JSON array.
    ///
    /// # Errors
    /// Returns serialization or output errors.
    pub fn write_json(&self, output: impl io::Write) -> serde_json::Result<()> {
        self.tasks
            .serialize(&mut serde_json::Serializer::with_formatter(
                output,
                TerminalConflictJson,
            ))
    }
}

/// Keep Unicode and DEL escapes without allocating an expanded stage or
/// replacing ordinary spaces. The JSON serializer emits the other escapes.
struct TerminalConflictJson;

impl serde_json::ser::Formatter for TerminalConflictJson {
    fn write_string_fragment<W: ?Sized + io::Write>(
        &mut self,
        output: &mut W,
        text: &str,
    ) -> io::Result<()> {
        let mut start = 0;
        for (index, character) in text.char_indices() {
            if character.is_ascii_graphic() || character == ' ' {
                continue;
            }
            output.write_all(&text.as_bytes()[start..index])?;
            for unit in character.encode_utf16(&mut [0; 2]) {
                write!(output, "\\u{unit:04x}")?;
            }
            start = index + character.len_utf8();
        }
        output.write_all(&text.as_bytes()[start..])
    }
}

impl LocalWorkService {
    /// Export and reconcile an enrolled data folder, then publish by fast-forward.
    /// A memory-capable folder exchanges memories automatically.
    /// Reports each applied memory retirement as soon as its import commits.
    ///
    /// # Errors
    /// Refuses a dirty data worktree, an import blocked by anything other than
    /// retained planning holds, a Git conflict or failed publication. Local
    /// commits stay available when publication fails.
    pub async fn sync_task_folder(
        &self,
        marker: &Path,
        options: &FolderSyncOptions<'_>,
        on_retirement: impl Fn(&ImportOutcome),
    ) -> Result<FolderSyncReceipt> {
        self.sync_task_folder_with_comparisons(marker, options, on_retirement, None)
            .await
    }

    /// Sync and collect typed task comparisons for a selected output directory.
    ///
    /// # Errors
    /// Refuses an unusable output directory and the same conflicts and
    /// publication failures as an ordinary sync. The caller can write any
    /// comparisons even if task admission refused.
    pub async fn sync_task_folder_with_comparisons(
        &self,
        marker: &Path,
        options: &FolderSyncOptions<'_>,
        on_retirement: impl Fn(&ImportOutcome),
        mut comparisons: Option<&mut TaskComparisonOutput>,
    ) -> Result<FolderSyncReceipt> {
        self.require_task_sync_writer()?;
        self.require_task_sync_enabled()?;
        self.validate_read_attribution(Utc::now())?;
        let mut data = DataWorktree::observe_project(marker, &self.project_id, options.branch)?;
        if let Some(output) = comparisons.as_deref_mut() {
            output.validate_destination(&data.checkout)?;
        }
        ensure!(
            clean_data(&data).await?,
            "finish the existing data merge or preserve uncommitted data files before syncing"
        );
        ordinary::checked(
            git::command(
                &data.code_checkout,
                &["remote", "get-url", "--", options.remote],
            ),
            "read the configured data remote",
        )
        .await?;
        let basis = directory::read_folder_basis(&data.checkout.join(".engram/project.json"))
            .context("initialize and import the committed data folder before syncing")?;
        let (_, head) = self
            .task_sync_folder_head(&basis.profile, Utc::now())?
            .filter(|(_, head)| head.source.is_some())
            .context("import the committed data folder to enroll this host before syncing")?;
        let mut profile = head.profile;
        if let Some(alias) = options.origin_machine {
            ensure!(
                profile
                    .origin_machine
                    .as_deref()
                    .is_none_or(|recorded| recorded == alias),
                "use this host's recorded export alias for sync"
            );
            profile.origin_machine = Some(alias.to_owned());
        }
        ensure!(
            !profile.include_notes || profile.origin_machine.is_some(),
            "supply this host's export alias with --origin-machine to sync a notes-enabled folder"
        );
        profile.validate()?;

        // Check an already resolved memory commit against the fetched tip
        // before importing the resolution into SQLite.
        let mut first_fetch = if basis.memory_capable {
            Some(fetch(&data, options.remote).await?)
        } else {
            None
        };
        let mut admitted = None;
        if let Some(Some(incoming)) = &first_fetch {
            let local = data.head_commit().context("missing data commit")?;
            if incoming != local {
                let base = merge_base(&data, local, incoming).await?;
                if base == *incoming {
                    self.require_sync_memory_publication(&data, incoming, local)?;
                    admitted = Some((incoming.clone(), local.to_owned()));
                } else {
                    git::require_immutable_memory_revisions(
                        &data.checkout,
                        &self.project_id,
                        incoming,
                        local,
                    )?;
                    // The peer may have retired a revision after the local
                    // merge incorporated it. Its bytes are still in the base.
                    if base != local {
                        git::require_immutable_memory_revisions(
                            &data.checkout,
                            &self.project_id,
                            &base,
                            local,
                        )?;
                    }
                }
            }
        }
        // Retry pending tasks before exporting independent changes.
        let mut held_tasks = self.import_sync_folder(
            &data,
            basis.memory_capable,
            &on_retirement,
            None,
            comparisons.as_deref_mut(),
        )?;
        let mut sync_memories = basis.memory_capable;
        let mut withheld_memories = self
            .export_sync_folder(
                &mut data,
                &profile,
                sync_memories,
                &on_retirement,
                &mut held_tasks,
                comparisons.as_deref_mut(),
            )
            .await?;
        for _ in 0..2 {
            let incoming = if let Some(incoming) = first_fetch.take() {
                incoming
            } else {
                let incoming = fetch(&data, options.remote).await?;
                if sync_memories
                    && let Some(remote_tip) = incoming.as_deref()
                    && let Some(local) = data.head_commit().filter(|local| *local != remote_tip)
                {
                    git::require_immutable_memory_revisions(
                        &data.checkout,
                        &self.project_id,
                        remote_tip,
                        local,
                    )?;
                }
                incoming
            };
            let before_merge = data
                .head_commit()
                .context("missing data commit")?
                .to_owned();
            let merged_profile = match incoming.as_deref() {
                Some(incoming) => merge(&mut data, incoming, &basis, sync_memories).await?,
                None => None,
            };
            if let (Some(merged_memories), Some(incoming)) = (merged_profile, incoming.as_ref()) {
                sync_memories = merged_memories;
                let local = data.head_commit().context("missing data commit")?;
                if incoming != local {
                    self.require_sync_memory_publication(&data, incoming, local)?;
                    admitted = Some((incoming.clone(), local.to_owned()));
                }
                let unchanged = unchanged_held_tasks(&data, &before_merge, local, &held_tasks)?;
                held_tasks = self.import_sync_folder(
                    &data,
                    sync_memories,
                    &on_retirement,
                    Some(&unchanged),
                    comparisons.as_deref_mut(),
                )?;
            }
            // Check the committed tips before enabling the profile so an
            // opt-in cannot hide a merge that discarded an established one.
            if merged_profile.is_some() || (options.include_memories && !sync_memories) {
                sync_memories |= options.include_memories;
                withheld_memories = self
                    .export_sync_folder(
                        &mut data,
                        &profile,
                        sync_memories,
                        &on_retirement,
                        &mut held_tasks,
                        comparisons.as_deref_mut(),
                    )
                    .await?;
            }
            let local = data.head_commit().context("missing data commit")?;
            let same = incoming.as_deref() == Some(local);
            // Reuse admission only for the same fetched and outgoing commits.
            if let Some(remote_tip) = incoming.as_deref().filter(|tip| *tip != local)
                && admitted
                    .as_ref()
                    .is_none_or(|(remote, candidate)| remote != remote_tip || candidate != local)
            {
                self.require_sync_memory_publication(&data, remote_tip, local)?;
            }
            if options.no_push || same {
                return Ok(FolderSyncReceipt {
                    local_head: local.into(),
                    remote_head: incoming,
                    pushed: false,
                    held_tasks,
                    withheld_memories,
                });
            }
            data.check_head()?;
            if push(&data, options.remote, local).await? {
                return Ok(FolderSyncReceipt {
                    local_head: local.into(),
                    remote_head: Some(local.into()),
                    pushed: true,
                    held_tasks,
                    withheld_memories,
                });
            }
        }
        bail!(
            "the data branch rejected two pushes; the local commit is preserved. Check the remote branch and run task-sync sync again"
        )
    }

    fn require_sync_memory_publication(
        &self,
        data: &DataWorktree,
        incoming: &str,
        local: &str,
    ) -> Result<()> {
        let retired =
            git::memory_publication_retirements(&data.checkout, &self.project_id, incoming, local)?;
        if !retired.is_empty() {
            self.read_store_at(Utc::now())?
                .require_known_memory_retirements(&self.project_id, &retired)?;
        }
        Ok(())
    }

    fn import_sync_folder(
        &self,
        data: &DataWorktree,
        include_memories: bool,
        on_retirement: &impl Fn(&ImportOutcome),
        confirming_holds: Option<&BTreeSet<WorkId>>,
        comparisons: Option<&mut TaskComparisonOutput>,
    ) -> Result<Vec<TaskSyncTaskResult>> {
        let receipt = if include_memories {
            let fence = memory_directory::publication_lock(data)?;
            let head = data.head_commit().context("missing data commit")?;
            let (selected, bytes) =
                git::read_memory_snapshot_with_bytes(&data.checkout, &self.project_id, head)?;
            let memory = MemoryImport {
                fence: &fence,
                selected: &selected,
                options: &BTreeMap::new(),
                bytes: u64::try_from(bytes)?,
                on_retirement: Some(on_retirement),
            };
            self.import_task_sync_data_folder_observed(
                data,
                None,
                false,
                false,
                Some(&memory),
                None,
                comparisons,
                Utc::now(),
            )?
        } else {
            self.import_task_sync_data_folder_observed(
                data,
                None,
                false,
                false,
                None,
                None,
                comparisons,
                Utc::now(),
            )?
        };
        let unapplied_tasks = receipt
            .result
            .tasks
            .into_iter()
            .filter(|task| task.status != TaskSyncTaskStatus::Applied)
            .collect::<Vec<_>>();
        if !receipt.memory_partial
            && unapplied_tasks.iter().all(|task| {
                task.status == TaskSyncTaskStatus::Held
                    // Only the initial import can establish which tasks this
                    // sync may leave held. A concurrent planning edit can
                    // change a hold's reason after the merge changed its file.
                    && match (confirming_holds, task.reason.as_deref()) {
                        (None, Some("local_planning_unpublished")) => true,
                        (Some(allowed), Some("local_planning_unpublished" | "active_run")) => {
                            allowed.contains(&task.task)
                        }
                        _ => false,
                    }
            })
        {
            return Ok(unapplied_tasks);
        }
        let mut memory_issues = String::new();
        for result in &receipt.memories {
            let (key, reason) = match result {
                KeyImportResult::Applied { .. } => continue,
                KeyImportResult::Refused { key, reason } => (key, reason),
                KeyImportResult::ConcurrentRetirement { key, remedy, .. } => (key, remedy),
            };
            writeln!(
                memory_issues,
                "{} ({})",
                super::terminal_error_line(key),
                super::terminal_error_line(reason)
            )?;
        }
        let mut task_issues = String::new();
        for task in &unapplied_tasks {
            let status = match task.status {
                TaskSyncTaskStatus::Applied => continue,
                TaskSyncTaskStatus::Held => "held",
                TaskSyncTaskStatus::Refused => "refused",
            };
            write!(
                task_issues,
                "{} {status} ({})",
                task.task.0,
                task.reason.as_deref().unwrap_or("reason unavailable")
            )?;
            if let Some(detail) = &task.detail {
                write!(task_issues, " {}", super::terminal_error_line(detail))?;
            }
            task_issues.push('\n');
        }
        let mut unapplied = String::new();
        if receipt.memory_partial {
            write!(
                unapplied,
                "the data import did not apply these memories:\n{memory_issues}"
            )?;
        }
        if !task_issues.is_empty() {
            write!(
                unapplied,
                "the data import did not apply these tasks:\n{task_issues}"
            )?;
        }
        let separate_import = if include_memories {
            String::new()
        } else {
            format!(
                "To retry the import separately, use `engram task-sync import DIRECTORY` with the data folder at {} and the same branch. ",
                super::terminal_error_command(&data.checkout.join(".engram").to_string_lossy())
            )
        };
        bail!(
            "{unapplied}Resolve the listed issues. {separate_import}Rerun your original `engram task-sync sync` \
             invocation with all its options, including any `--no-push` and `--remote`."
        )
    }

    async fn export_sync_folder(
        &self,
        data: &mut DataWorktree,
        profile: &ExportProfile,
        include_memories: bool,
        on_retirement: &impl Fn(&ImportOutcome),
        held_tasks: &mut Vec<TaskSyncTaskResult>,
        comparisons: Option<&mut TaskComparisonOutput>,
    ) -> Result<Vec<WithheldKey>> {
        let withheld = if include_memories {
            let fence = memory_directory::publication_lock(data)?;
            let basis = memory_directory::committed(data, &self.project_id)?;
            let resolutions = BTreeMap::new();
            let mut admitted = None;
            let export = FolderMemoryExport::publication(
                data,
                &self.project_id,
                &basis,
                &fence,
                &resolutions,
                None,
                &mut admitted,
            )?;
            self.export_task_sync_data_folder(data, profile, false, Some(export), Utc::now())?;
            admitted.context("memory capture missing")?.withheld
        } else {
            self.export_task_sync_data_folder(data, profile, false, None, Utc::now())?;
            Vec::new()
        };
        if data.folder_changes_admitted(include_memories)?.is_empty() {
            return Ok(withheld);
        }
        stage_folder(data).await?;
        data.commit_folder("Export project task data").await?;
        // Confirm this export while its single-parent commit is still HEAD.
        // Publishing local planning may expose the underlying active run on a
        // task this sync already set aside. No newly held task gets that exception.
        let confirming_holds = held_tasks.iter().map(|task| task.task).collect();
        *held_tasks = self.import_sync_folder(
            data,
            include_memories,
            on_retirement,
            Some(&confirming_holds),
            comparisons,
        )?;
        Ok(withheld)
    }
}

/// A merge may retry an already accepted hold only while the committed
/// path still has the same bytes (or is still absent).
fn unchanged_held_tasks(
    data: &DataWorktree,
    before: &str,
    after: &str,
    held: &[TaskSyncTaskResult],
) -> Result<BTreeSet<WorkId>> {
    if held.is_empty() {
        return Ok(BTreeSet::new());
    }
    let paths = git::query_listing(
        &data.checkout,
        &[
            "diff-tree",
            "-r",
            "--name-only",
            "-z",
            "--no-commit-id",
            "--no-renames",
            "--no-ext-diff",
            "--no-textconv",
            before,
            after,
            "--",
            ".engram/tasks",
        ],
        crate::operation_time::MINIMUM,
        git::MAX_LISTING_BYTES,
    )?;
    let changed: BTreeSet<_> = std::str::from_utf8(&paths)?
        .split_terminator('\0')
        .collect();
    Ok(held
        .iter()
        .map(|row| row.task)
        .filter(|id| !changed.contains(format!(".engram/tasks/{}.json", id.0).as_str()))
        .collect())
}

fn folder_command(data: &DataWorktree, args: &[&str]) -> Result<Command> {
    let config = data.filter_overrides_within(Budget::PerQuery)?;
    let mut options = config.iter().map(String::as_str).collect::<Vec<_>>();
    options.extend_from_slice(args);
    Ok(git::command(&data.checkout, &options))
}

async fn clean_data(data: &DataWorktree) -> Result<bool> {
    if data.git_directory.join("MERGE_HEAD").try_exists()? {
        return Ok(false);
    }
    let command = folder_command(data, &["status", "--porcelain=v1", "--untracked-files=all"])?;
    Ok(ordinary::checked(command, "check the data worktree")
        .await?
        .is_empty())
}

async fn stage_folder(data: &DataWorktree) -> Result<()> {
    data.check_head()?;
    ordinary::checked(
        folder_command(data, &["add", "--all", "--", ".engram"])?,
        "stage the data folder",
    )
    .await?;
    Ok(())
}

async fn fetch(data: &DataWorktree, remote: &str) -> Result<Option<String>> {
    // Relative remote paths are rooted in the main checkout. Both worktrees
    // share the object store, so the data checkout can read the fetched commit.
    let result = ordinary::run(
        ordinary::network(
            &data.code_checkout,
            &[
                "ls-remote",
                "--exit-code",
                "--refs",
                "--",
                remote,
                &data.reference,
            ],
        ),
        "observe the data branch",
    )
    .await?;
    if result.status.code() == Some(2) && result.stdout.is_empty() {
        return Ok(None);
    }
    ensure!(
        result.status.success(),
        "Git could not observe the configured data branch"
    );
    let row = std::str::from_utf8(&result.stdout)?.trim_end_matches(['\r', '\n']);
    let (oid, reference) = row
        .split_once('\t')
        .context("invalid Git remote data ref")?;
    ensure!(
        reference == data.reference,
        "unexpected Git remote data ref"
    );
    let incoming = ordinary::oid(oid.as_bytes())?;
    if data.head_commit() != Some(incoming.as_str()) {
        ordinary::checked(
            ordinary::network(
                &data.code_checkout,
                &[
                    "fetch",
                    "--no-tags",
                    "--no-recurse-submodules",
                    "--no-write-fetch-head",
                    "--",
                    remote,
                    &incoming,
                ],
            ),
            "fetch the data commit",
        )
        .await?;
    }
    Ok(Some(incoming))
}

async fn merge(
    data: &mut DataWorktree,
    incoming: &str,
    local_basis: &directory::FolderBasis,
    local_memories: bool,
) -> Result<Option<bool>> {
    let local = data.head_commit().context("missing data commit")?;
    if local == incoming {
        return Ok(None);
    }
    data.check_commit(incoming)?;
    let base = merge_base(data, local, incoming).await?;
    if base == incoming {
        // A manually resolved merge can keep the task-only envelope even
        // though the remote ancestor already enabled memories.
        ensure!(
            local_memories
                || !directory::committed_folder_basis(data, incoming)?
                    .is_some_and(|basis| basis.memory_capable),
            DROPPED_MEMORY_PROFILE
        );
        return Ok(None);
    }
    let incoming_basis = directory::committed_folder_basis(data, incoming)?
        .context("the fetched data commit has no project envelope")?;
    ensure!(
        incoming_basis.project_id == local_basis.project_id
            && incoming_basis.profile.include_notes == local_basis.profile.include_notes,
        "the fetched data commit belongs to a different project or uses a different notes profile"
    );
    let incoming_memories = incoming_basis.memory_capable;
    if local_memories != incoming_memories {
        // One side may still be working from before the first memory export.
        // A side that has removed the established capability must repair it.
        ensure!(
            !directory::committed_folder_basis(data, &base)?
                .is_some_and(|basis| basis.memory_capable),
            DROPPED_MEMORY_PROFILE
        );
    }
    data.check_head()?;
    if base == local {
        ordinary::checked(
            folder_command(
                data,
                &[
                    "merge",
                    "--ff-only",
                    "--no-overwrite-ignore",
                    "--",
                    incoming,
                ],
            )?,
            "fast-forward the data branch without overwriting local files",
        )
        .await?;
        data.refresh_sync_tip().await?;
        return Ok(Some(incoming_memories));
    }

    merge_divergent(
        data,
        &local_basis.project_id,
        incoming,
        incoming_memories && !local_memories,
    )
    .await?;
    Ok(Some(local_memories || incoming_memories))
}

async fn merge_base(data: &DataWorktree, local: &str, incoming: &str) -> Result<String> {
    ordinary::oid(
        &ordinary::checked(
            git::command(&data.checkout, &["merge-base", local, incoming]),
            "find the common data history",
        )
        .await?,
    )
}

async fn merge_divergent(
    data: &mut DataWorktree,
    project: &crate::ProjectId,
    incoming: &str,
    take_incoming_envelope: bool,
) -> Result<()> {
    // Git's three-way merge can overwrite ignored files despite its flag.
    let ignored = ordinary::checked(
        git::command(
            &data.checkout,
            &[
                "ls-files",
                "--others",
                "--ignored",
                "--exclude-standard",
                "--directory",
                "-z",
                "--",
                ".engram",
            ],
        ),
        "check for ignored files in the data folder",
    )
    .await?;
    ensure!(
        ignored.is_empty(),
        "set aside ignored local files under .engram before merging divergent data branches"
    );
    let result = ordinary::run(
        folder_command(
            data,
            &[
                "-c",
                "user.name=Engram task sync",
                "-c",
                "user.email=task-sync@engram.invalid",
                "merge",
                "--no-ff",
                "--no-commit",
                "--no-gpg-sign",
                "--no-overwrite-ignore",
                "--",
                incoming,
            ],
        )?,
        "merge the fetched data branch",
    )
    .await?;
    if !result.status.success() {
        ensure!(
            result.status.code() == Some(1),
            "Git data merge failed; inspect the data worktree"
        );
        let unmerged = ordinary::checked(
            git::command(
                &data.checkout,
                &["diff", "--name-only", "--diff-filter=U", "-z"],
            ),
            "read data merge conflicts",
        )
        .await?;
        ensure!(
            !unmerged.is_empty(),
            "Git could not start the data merge; check the data worktree for obstructing local files"
        );
        // The importer recomputes the shared basis from the merged commit.
        // Keep the local envelope unless the incoming side enabled memories.
        if unmerged != b".engram/project.json\0" {
            let conflicts = git::read_unmerged_task_text(
                &data.checkout,
                project,
                crate::operation_time::MINIMUM,
            )?;
            ensure!(!conflicts.is_empty(), DATA_MERGE_CONFLICT);
            return Err(FolderGitConflict { tasks: conflicts }.into());
        }
        let envelope = if take_incoming_envelope {
            "--theirs"
        } else {
            "--ours"
        };
        ordinary::checked(
            folder_command(data, &["checkout", envelope, "--", ".engram/project.json"])?,
            "keep the selected folder envelope",
        )
        .await?;
        stage_folder(data).await?;
    }
    data.commit_folder("Merge shared project task data").await?;
    Ok(())
}

async fn push(data: &DataWorktree, remote: &str, local: &str) -> Result<bool> {
    let spec = format!("{local}:{}", data.reference);
    let output = ordinary::run(
        ordinary::network(
            &data.code_checkout,
            &[
                "push",
                "--porcelain",
                "--no-follow-tags",
                "--recurse-submodules=no",
                "--",
                remote,
                &spec,
            ],
        ),
        "push the data branch",
    )
    .await?;
    if output.status.success() {
        return Ok(true);
    }
    let text = std::str::from_utf8(&output.stdout)?;
    let rejection = format!("!\t{spec}\t");
    if output.status.code() == Some(1)
        && text.lines().any(|line| {
            line.strip_prefix(rejection.as_str()).is_some_and(|reason| {
                matches!(
                    reason,
                    "[rejected] (non-fast-forward)"
                        | "[rejected] (fetch first)"
                        | "[remote rejected] (failed to update ref)"
                )
            })
        })
    {
        return Ok(false);
    }
    bail!("Git could not push the data branch; the local commit is preserved")
}
