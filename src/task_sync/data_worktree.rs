//! Admission and explicit initialization of the separate task/evidence checkout. Observing this
//! value grants no commit or push authority and never changes the code checkout.

use anyhow::{Context, Result, ensure};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::{git, setup::PrivateDirectory};

fn is_shell_safe_cli_token(value: &str) -> bool {
    !value.is_empty()
        && !value.starts_with('-')
        && !value.starts_with('@')
        && value.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'/' | b':' | b'@')
        })
}

pub(crate) fn format_cli_arg_or_placeholder<'a>(value: &'a str, placeholder: &'a str) -> &'a str {
    if is_shell_safe_cli_token(value) {
        value
    } else {
        placeholder
    }
}

pub(crate) fn custom_branch_name(reference: &str) -> Option<&str> {
    reference
        .strip_prefix("refs/heads/")
        .filter(|branch| *branch != "engram-data")
}

pub(crate) fn custom_branch_flag(branch: Option<&str>) -> String {
    match branch.filter(|branch| *branch != "engram-data") {
        Some(branch) => format!(
            " --branch {}",
            format_cli_arg_or_placeholder(branch, "BRANCH")
        ),
        None => String::new(),
    }
}

fn branch_not_attached_message(prefix: &str, reference: &str, observed: Option<&str>) -> String {
    let branch = reference.strip_prefix("refs/heads/").unwrap_or(reference);
    let safe_branch = format_cli_arg_or_placeholder(branch, "BRANCH");
    match observed {
        Some(current) => format!(
            "{prefix}; data worktree is not attached to the selected data branch (expected {reference}, observed {current}); attach the selected project's `{DIRECTORY_NAME}` data worktree to `{safe_branch}` (for example `git -C DATA_WORKTREE checkout {safe_branch}`, where `DATA_WORKTREE` is the selected project checkout's `{DIRECTORY_NAME}` directory) and retry"
        ),
        None => format!(
            "{prefix}; data worktree is not attached to the selected data branch (expected {reference}); reattach the selected project's `{DIRECTORY_NAME}` data worktree to `{safe_branch}` (for example `git -C DATA_WORKTREE checkout {safe_branch}`, where `DATA_WORKTREE` is the selected project checkout's `{DIRECTORY_NAME}` directory) and retry"
        ),
    }
}

/// Format CLI option suffixes for `engram task-sync export` remedies.
///
/// Guarantees `--include-notes` is always paired with `--origin-machine`
/// (falling back to `ALIAS` when this host's alias is unavailable) and replaces
/// shell-sensitive branch or alias values with safe placeholders (`BRANCH` /
/// `ALIAS`) so copied commands never expand in PowerShell or POSIX shells.
#[must_use]
pub fn export_command_flags(
    include_memories: bool,
    include_notes: bool,
    origin_machine: Option<&str>,
    branch: Option<&str>,
) -> String {
    let mut flags = String::new();
    if include_memories {
        flags.push_str(" --include-memories");
    }
    if include_notes {
        flags.push_str(" --include-notes");
    }
    let origin = match origin_machine {
        Some(alias) => Some(format_cli_arg_or_placeholder(alias, "ALIAS")),
        None if include_notes => Some("ALIAS"),
        None => None,
    };
    if let Some(alias) = origin {
        flags.push_str(" --origin-machine ");
        flags.push_str(alias);
    }
    flags.push_str(&custom_branch_flag(branch));
    flags
}

pub(crate) fn import_command_flags(include_memories: bool, branch: Option<&str>) -> String {
    let mut flags = String::new();
    if include_memories {
        flags.push_str(" --include-memories");
    }
    flags.push_str(&custom_branch_flag(branch));
    flags
}

pub(crate) fn saved_basis_import_command_for(
    include_memories: bool,
    branch: Option<&str>,
) -> String {
    format!(
        "engram task-sync import DIRECTORY --rebuild --basis OWN_EXPORT/project.json{}",
        import_command_flags(include_memories, branch)
    )
}

pub(crate) fn saved_basis_import_command(include_memories: bool) -> &'static str {
    if include_memories {
        "engram task-sync import DIRECTORY --rebuild --basis OWN_EXPORT/project.json --include-memories"
    } else {
        "engram task-sync import DIRECTORY --rebuild --basis OWN_EXPORT/project.json"
    }
}

/// The forward-only way past another host's commits merged in before this
/// host exported its own changes: a new commit sets their task files aside,
/// this host exports and confirms its commit, and reverting the set-aside
/// commit brings the peer changes back for import. `commit` is the
/// folder this host last recorded, when it was a commit.
pub(crate) fn set_aside_exit(commit: Option<&str>, include_memories: bool) -> String {
    let source = commit.map_or_else(
        || "COMMIT, the data branch's commit that holds this host's last export".to_owned(),
        str::to_owned,
    );
    let memory_flag = if include_memories {
        " --include-memories"
    } else {
        ""
    };
    format!(
        "set the other host's task changes aside without moving the branch back. In the data worktree, run `git restore --source={source} --staged --worktree -- .engram/tasks` and commit the restored files, then import. Export and commit your planning, then confirm that exact commit by running `engram task-sync export DIRECTORY{memory_flag}` again with the same data branch and profile. Run `git revert --no-edit` on the set-aside commit. Resolve any conflict as an agent merge and commit the result. Then import again"
    )
}

/// The fixed bound of one local administration query.
pub(crate) const QUERY_BOUND: Duration = crate::operation_time::MINIMUM;

/// How long the local queries of one observation may take. `PerQuery` keeps
/// each query's own fixed bound. `Until` caps every query at the time left in
/// the caller's operation and refuses with a deadline once that time is spent,
/// so an observation never outlasts the operation that requested it.
#[derive(Clone, Copy, Debug)]
pub enum Budget {
    PerQuery,
    Until(Instant),
    /// As `Until`, while an enclosing read owns the operation warning.
    ObservedUntil(Instant),
}

impl Budget {
    /// The budget of an operation that started at `started` with `deadline`.
    ///
    /// # Errors
    /// Refuses a deadline that cannot be represented.
    pub fn within(started: Instant, deadline: Duration) -> Result<Self> {
        started
            .checked_add(deadline)
            .map(Self::Until)
            .context("operation deadline cannot be represented")
    }

    pub(crate) fn observed_within(
        started: Instant,
        deadline: Duration,
        _warning: &crate::operation_time::Warning,
    ) -> Result<Self> {
        started
            .checked_add(deadline)
            .map(Self::ObservedUntil)
            .context("operation deadline cannot be represented")
    }

    fn bound(self) -> Result<Duration> {
        let (Self::Until(end) | Self::ObservedUntil(end)) = self else {
            return Ok(QUERY_BOUND);
        };
        #[cfg(test)]
        if super::exchange::test_support::wall_clock_deadlines_disabled() {
            return Ok(QUERY_BOUND);
        }
        #[cfg(test)]
        let skew = budget_probe::before_query();
        let now = crate::storage::operation_deadline::now();
        #[cfg(test)]
        let now = now + skew;
        let left = end.saturating_duration_since(now);
        if left.is_zero() {
            return Err(git::QueryFailure::Deadline.into());
        }
        let bound = left.min(QUERY_BOUND);
        #[cfg(test)]
        budget_probe::record(bound);
        Ok(bound)
    }
}

mod advance;
mod commit;
mod evidence;
mod initialize;
mod project;
mod read;
#[cfg(test)]
pub(crate) use commit::BEFORE_SYNC_REF_CAS;
pub use commit::StagedCommitRequest;
pub(crate) use commit::{
    ConfinedDir, IgnorePolicySource, IsolatedMergeEnv, RefTxOp, atomic_sync_ref_tx_sync,
    build_tree_from_admitted_paths, cas_update_ref, check_added_paths_not_ignored_in, check_ref_at,
    check_ref_contains_commit, commit_exists_in, commit_tree_in, delete_ref_in,
    ensure_direct_ref_in, is_ancestor_in, is_ancestor_sync, pin_ref_sync, replace_tree_envelope_in,
    resolve_ref_oid, resolve_ref_oid_sync, verify_merge_tree_deltas,
};
pub use evidence::PackFile;
pub use initialize::{Initialization, initialize};
pub(crate) use read::AdmittedRead;
pub use read::{CommandRead, ReadSelection};

/// Persistent project metadata, outside build output and task-retention paths.
pub const DIRECTORY_NAME: &str = ".engram-data";

#[derive(Clone, Debug)]
struct ObservedReftable {
    reference: String,
    head: Option<String>,
    manifest: ReftableManifest,
}

#[derive(Clone, Debug)]
pub struct DataWorktree {
    pub code_checkout: PathBuf,
    pub checkout: PathBuf,
    pub git_directory: PathBuf,
    pub common_directory: PathBuf,
    pub reference: String,
    pub head: Option<String>,
    observed_reftable: Option<Box<ObservedReftable>>,
}

impl PartialEq for DataWorktree {
    fn eq(&self, other: &Self) -> bool {
        self.code_checkout == other.code_checkout
            && self.checkout == other.checkout
            && self.git_directory == other.git_directory
            && self.common_directory == other.common_directory
            && self.reference == other.reference
            && self.head == other.head
    }
}

impl Eq for DataWorktree {}

impl DataWorktree {
    /// Observe the checkout selected by a retained binding. The historical
    /// `main_checkout` field keeps its wire name; new bindings select the data
    /// checkout there, never the code checkout.
    ///
    /// # Errors
    /// Refuses code/foreign checkout selection and changed administration.
    pub fn from_binding(binding: &super::ledger::Binding) -> Result<Self> {
        Self::from_binding_within(binding, Budget::PerQuery)
    }

    /// [`Self::from_binding`] within an operation's remaining budget.
    ///
    /// # Errors
    /// As [`Self::from_binding`], and a deadline once the budget is spent.
    pub fn from_binding_within(binding: &super::ledger::Binding, budget: Budget) -> Result<Self> {
        let checkout = &binding.repository.main_checkout;
        ensure!(
            checkout.file_name() == Some(std::ffi::OsStr::new(DIRECTORY_NAME)),
            "exchange binding must select the dedicated .engram-data worktree"
        );
        let code = checkout
            .parent()
            .context("data checkout has no code parent")?;
        let branch = binding
            .branch
            .strip_prefix("refs/heads/")
            .context("binding requires a data branch ref")?;
        let observed = Self::observe_within(code, checkout, branch, budget, true)?;
        ensure!(
            observed.git_directory == std::fs::canonicalize(&binding.repository.git_directory)?,
            "data worktree administration differs from binding"
        );
        Ok(observed)
    }

    /// Capture a repository basis for a new binding without changing canonical
    /// historical bindings or granting exchange authority.
    pub fn repository_basis(&self, enrollment: uuid::Uuid) -> super::ledger::RepositoryBasis {
        super::ledger::RepositoryBasis {
            enrollment,
            main_checkout: self.checkout.clone(),
            git_directory: self.git_directory.clone(),
        }
    }

    /// The observed HEAD commit, when Git status reports nothing staged,
    /// modified or untracked among the folder's task files and envelope.
    /// Ignored files are not reported, so a complete import separately
    /// compares the commit's task files with those it reads. Policy files and
    /// other data beside them do not count. A HEAD that moved since the
    /// observation refuses rather than certifying another commit.
    ///
    /// # Errors
    /// Refuses a failed or unbounded Git status read, and drift.
    pub fn committed_folder(&self) -> Result<Option<String>> {
        let (commit, _) = self.folder_import_tip(false)?;
        Ok(commit)
    }

    /// Return the clean committed tip, if any, and whether Git ignored any
    /// selected memory paths. Those paths must not enter a loose import.
    pub(crate) fn folder_import_tip(
        &self,
        include_memories: bool,
    ) -> Result<(Option<String>, bool)> {
        if self.head.is_none() && !include_memories {
            return Ok((None, false));
        }
        let (paths, ignored_memories) =
            self.folder_status(include_memories, include_memories, false, "import")?;
        self.revalidate()?;
        let commit = if paths.is_empty() && !ignored_memories {
            self.head.clone()
        } else {
            None
        };
        Ok((commit, ignored_memories))
    }

    /// The observed HEAD commit, if the branch has one.
    #[must_use]
    pub fn head_commit(&self) -> Option<&str> {
        self.head.as_deref()
    }

    /// The task files and envelope that differ from HEAD: staged, modified,
    /// deleted or untracked, as paths relative to the data checkout, exactly
    /// as Git reports them. Ignored files are not listed; an export never
    /// overwrites a file whose bytes differ from what it planned over.
    ///
    /// Comparing worktree bytes lets Git apply attributes, so every configured
    /// filter driver is disabled for this read: no clean or process command
    /// runs, and a file a filter would have normalised reads as changed, never
    /// as clean. End-of-line conversion still applies, so a file that differs
    /// only in its line endings may read as clean; imports read the commit,
    /// never these bytes. The observation is checked again afterwards, so the
    /// result belongs to the HEAD it was observed with.
    ///
    /// # Errors
    /// Refuses a failed or unbounded Git read, and drift since observation.
    pub fn folder_changes(&self) -> Result<std::collections::BTreeSet<String>> {
        let paths = self.folder_changes_admitted(false)?;
        self.revalidate()?;
        Ok(paths)
    }

    /// Observe status under an existing admission for task/envelope (and
    /// optionally memory) paths without folder policy files.
    pub(crate) fn folder_changes_admitted(
        &self,
        include_memories: bool,
    ) -> Result<std::collections::BTreeSet<String>> {
        let (paths, _) = self.folder_status(include_memories, false, false, "export")?;
        Ok(paths)
    }

    /// Observe status under an existing admission for export gating, including
    /// tracked, modified, untracked, or ignored `.engram/.gitignore` and
    /// `.engram/.gitattributes` policy files alongside task, envelope, and
    /// optionally memory paths.
    pub(crate) fn folder_export_changes_admitted(
        &self,
        include_memories: bool,
    ) -> Result<std::collections::BTreeSet<String>> {
        let (paths, _) = self.folder_status(include_memories, false, true, "export")?;
        Ok(paths)
    }

    fn folder_status(
        &self,
        include_memories: bool,
        include_ignored_memories: bool,
        include_policy: bool,
        operation: &str,
    ) -> Result<(std::collections::BTreeSet<String>, bool)> {
        // The same bound as every other folder listing: a status over a folder
        // at its task limit on a slow disk must finish, not time out.
        let deadline = QUERY_BOUND;
        // A folder whose every task changed is reported in full, so the status
        // takes the folder listing limit rather than the general query limit.
        let listing = |args: &[&str]| {
            let _warning = crate::operation_time::Warning::start("local Git query");
            super::git::query_listing(
                &self.checkout,
                args,
                deadline,
                super::git::MAX_LISTING_BYTES,
            )
        };
        // Only Git's own change report is read: an index entry an operator
        // marked assume-unchanged or skip-worktree is trusted as marked.
        let mut selected = vec![".engram/tasks", ".engram/project.json"];
        if include_policy {
            selected.extend([".engram/.gitignore", ".engram/.gitattributes"]);
        }
        if include_memories {
            selected.push(".engram/memories");
        }
        let overrides = self.filter_overrides_within(Budget::PerQuery)?;
        let mut args = overrides.iter().map(String::as_str).collect::<Vec<_>>();
        args.extend([
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--no-renames",
        ]);
        if include_ignored_memories || include_policy {
            args.push("--ignored=matching");
        }
        args.push("--");
        args.extend_from_slice(&selected);
        let status = listing(args.as_slice())?;
        let (mut paths, ignored_memories, ignored_engram_root) = parse_folder_status_records(
            &status,
            include_ignored_memories,
            include_policy,
            operation,
        )?;
        if include_policy && ignored_engram_root {
            let root = PrivateDirectory::open(&self.checkout)?;
            if let Ok(engram_dir) = root.child(Path::new(".engram")) {
                for name in [".gitignore", ".gitattributes"] {
                    if engram_dir.dir().symlink_metadata(Path::new(name)).is_ok() {
                        paths.insert(format!(".engram/{name}"));
                    }
                }
            }
        }
        Ok((paths, ignored_memories))
    }

    /// Refuse folder files, named relative to `.engram/`, that an ignore rule
    /// would keep out of `git add`, naming the first matching rule. Only these
    /// paths are asked; a tracked file is not subject to ignore rules.
    ///
    /// # Errors
    /// Refuses an ignored file and a failed Git query.
    pub(crate) fn refuse_ignored_files<'a>(
        &self,
        files: impl IntoIterator<Item = &'a str>,
    ) -> Result<()> {
        let mut input = Vec::new();
        for file in files {
            input.extend_from_slice(b".engram/");
            input.extend_from_slice(file.as_bytes());
            input.push(0);
        }
        if input.is_empty() {
            return Ok(());
        }
        // Plain check-ignore names only paths a rule effectively excludes; a
        // path the folder's own policy re-includes with `!` is not reported.
        let ignored = git::ignored_paths(&self.checkout, &input, QUERY_BOUND)?;
        let Some(path) = ignored
            .split(|byte| *byte == 0)
            .find(|path| !path.is_empty())
        else {
            return Ok(());
        };
        // Only for the refusal: which rule excludes that one path.
        let mut first = path.to_vec();
        first.push(0);
        let verbose = git::query(
            &self.checkout,
            &["check-ignore", "-v", "-z", "--stdin"],
            true,
            Some(&first),
            QUERY_BOUND,
        )?;
        // The match is its rule's source, line and pattern, then the path.
        let fields = verbose
            .split(|byte| *byte == 0)
            .map(String::from_utf8_lossy)
            .collect::<Vec<_>>();
        let path = String::from_utf8_lossy(path);
        let rule = match fields.as_slice() {
            [source, line, pattern, ..] => format!("`{pattern}` at {source}:{line}"),
            _ => "an ignore rule".to_owned(),
        };
        Err(super::TaskSyncRefusal::TaskIgnorePolicyExcludesFile
            .invalid(format!(
                "task_sync_ignore_policy_excludes_file: {path} is ignored by {rule}, so committing the export would leave it out; remove or narrow that rule, then export again"
            ))
            .into())
    }

    /// The envelope and task paths and total raw task blob bytes in a data
    /// commit, for a complete publication or import that records that commit.
    /// Separately return the size of the envelope and ordinary policy blobs.
    ///
    /// # Errors
    /// Refuses a failed or unbounded Git read or an invalid committed file.
    pub(crate) fn committed_task_files(
        &self,
        commit: &str,
    ) -> Result<(std::collections::BTreeSet<String>, u64, u64)> {
        committed_task_files_in(&self.checkout, commit)
    }

    /// Prevent worktree reads and effects from invoking configured Git filters.
    pub(crate) fn filter_overrides_within(&self, budget: Budget) -> Result<Vec<String>> {
        let configured = query_within(
            &self.checkout,
            &["config", "--name-only", "--get-regexp", r"^filter\."],
            true,
            budget,
        )?;
        Ok(filter_overrides_from_names(
            String::from_utf8(configured)?.lines(),
        ))
    }

    /// Recheck the bound branch and commit immediately before an effect.
    pub(crate) fn check_head(&self) -> Result<()> {
        self.check_head_within(Budget::PerQuery)
    }

    fn check_administration_within(&self, budget: Budget) -> Result<()> {
        PrivateDirectory::open(&self.checkout)?;
        let [common_directory, git_directory] =
            git_paths_within(&self.checkout, ["--git-common-dir", "--git-dir"], budget)?;
        ensure!(
            common_directory == self.common_directory && git_directory == self.git_directory,
            "data worktree administration changed since observation"
        );
        Ok(())
    }

    fn check_head_within(&self, budget: Budget) -> Result<()> {
        PrivateDirectory::open(&self.checkout)?;
        if let Some(proof) = &self.observed_reftable
            && proof.reference == self.reference
            && proof.head == self.head
        {
            verify_linked_administration_files(
                &self.checkout,
                &self.git_directory,
                &self.common_directory,
                budget,
            )?;
            if read_reftable_tables_list(&self.git_directory, &self.common_directory, budget)?
                .as_ref()
                == Some(&proof.manifest)
            {
                self.check_administration_within(budget)?;
                verify_linked_administration_files(
                    &self.checkout,
                    &self.git_directory,
                    &self.common_directory,
                    budget,
                )?;
                if read_reftable_tables_list(&self.git_directory, &self.common_directory, budget)?
                    .as_ref()
                    == Some(&proof.manifest)
                {
                    return check_budget_deadline(budget);
                }
            }
        }
        if self.head.is_some() && !is_reftable_repository(&self.common_directory) {
            match query_within(
                &self.checkout,
                &[
                    "rev-parse",
                    "--path-format=absolute",
                    "--git-common-dir",
                    "--git-dir",
                    "HEAD",
                    "HEAD^{commit}",
                    "--symbolic-full-name",
                    "HEAD",
                ],
                false,
                budget,
            ) {
                Ok(bytes) => {
                    if let Ok(text) = std::str::from_utf8(&bytes)
                        && let Some(text) = text.strip_suffix('\n')
                        && !text.contains(['\r', '\0'])
                    {
                        let lines: Vec<&str> = text.split('\n').collect();
                        if let [common_raw, git_dir_raw, raw_head, commit_head, resolved_sym] =
                            lines.as_slice()
                        {
                            let [common, git_dir] =
                                resolve_private_paths(&self.checkout, [*common_raw, *git_dir_raw])?;
                            ensure!(
                                common == self.common_directory && git_dir == self.git_directory,
                                "data worktree administration changed since observation"
                            );
                            let fast_match = *resolved_sym == self.reference
                                && raw_head == commit_head
                                && super::ledger::oid(commit_head).is_ok()
                                && read_immediate_head_target_within(
                                    &self.checkout,
                                    &self.git_directory,
                                    budget,
                                )?
                                .as_deref()
                                    == Some(self.reference.as_str())
                                && files_ref_matches_commit(
                                    &self.common_directory,
                                    &self.reference,
                                    commit_head,
                                    budget,
                                )?
                                && read_immediate_head_target_within(
                                    &self.checkout,
                                    &self.git_directory,
                                    budget,
                                )?
                                .as_deref()
                                    == Some(self.reference.as_str());
                            if fast_match {
                                verify_linked_administration_files(
                                    &self.checkout,
                                    &self.git_directory,
                                    &self.common_directory,
                                    budget,
                                )?;
                                self.require_expected_tip(resolved_sym, Some(commit_head))?;
                                return check_budget_deadline(budget);
                            }
                        }
                    }
                }
                Err(error) if is_nonzero_git_query(&error) => {}
                Err(error) => return Err(error),
            }
        }
        self.check_administration_within(budget)?;
        let (branch, commit) = self.observe_tip_within(budget)?;
        verify_linked_administration_files(
            &self.checkout,
            &self.git_directory,
            &self.common_directory,
            budget,
        )?;
        self.require_expected_tip(&branch, commit.as_deref())?;
        check_budget_deadline(budget)
    }

    /// Recheck the checked-out ref, tip, and administration after syncing the
    /// publication so administration drift or symbolic-alias attachment cannot
    /// be certified as published, without running extra Git queries around tip
    /// observation.
    pub(crate) fn publication_tip_matches(&self) -> Result<bool> {
        verify_linked_administration_files(
            &self.checkout,
            &self.git_directory,
            &self.common_directory,
            Budget::PerQuery,
        )?;
        let (branch, commit) = self.observe_tip()?;
        verify_linked_administration_files(
            &self.checkout,
            &self.git_directory,
            &self.common_directory,
            Budget::PerQuery,
        )?;
        Ok(branch == self.reference && commit == self.head)
    }

    fn observe_tip(&self) -> Result<(String, Option<String>)> {
        self.observe_tip_within(Budget::PerQuery)
    }

    fn observe_tip_within(&self, budget: Budget) -> Result<(String, Option<String>)> {
        let reftable_before =
            read_reftable_tables_list(&self.git_directory, &self.common_directory, budget)?;
        let branch =
            read_immediate_head_target_within(&self.checkout, &self.git_directory, budget)?
                .unwrap_or_default();
        if branch != self.reference {
            let commit = query_within(
                &self.checkout,
                &["rev-parse", "--verify", "--quiet", "HEAD"],
                true,
                budget,
            )?;
            let commit = if commit.is_empty() {
                None
            } else {
                Some(oid_line(&commit)?)
            };
            return Ok((branch, commit));
        }
        match resolve_direct_commit_ref_within(
            &self.checkout,
            &self.common_directory,
            &branch,
            HeadAttachment::Immediate {
                git_directory: &self.git_directory,
                reftable_before: reftable_before.as_ref(),
            },
            budget,
        )? {
            DirectCommitResolution::Attached(oid) => Ok((branch, Some(oid))),
            DirectCommitResolution::Unborn => Ok((branch, None)),
            DirectCommitResolution::HeadDetachedOrMoved(oid) => {
                let current_branch = if reftable_before.is_some() {
                    String::new()
                } else {
                    read_immediate_head_target_within(&self.checkout, &self.git_directory, budget)?
                        .unwrap_or_default()
                };
                let observed_branch = if current_branch == self.reference {
                    String::new()
                } else {
                    current_branch
                };
                Ok((observed_branch, Some(oid)))
            }
        }
    }

    fn require_expected_tip(&self, branch: &str, commit: Option<&str>) -> Result<()> {
        if branch != self.reference || commit != self.head.as_deref() {
            let expected_tip = self.head.as_deref().unwrap_or("<unborn>");
            let observed_tip = commit.unwrap_or("<unborn>");
            let observed_branch = if branch.is_empty() {
                "<detached>"
            } else {
                branch
            };
            return Err(super::TaskSyncRefusal::IncrementalBasisUnavailable
                .invalid(format!(
                    "data worktree HEAD changed since observation: expected {} at {expected_tip}, observed {observed_branch} at {observed_tip}; verify the data branch and rerun import at the new tip. When exporting, import the new tip first",
                    self.reference,
                ))
                .into());
        }
        Ok(())
    }

    /// Recheck the worktree's administration, attached branch and HEAD before
    /// an effect. The admission itself is not repeated: one session syncs a
    /// data folder at a time, and the tip check catches any other writer.
    ///
    /// # Errors
    /// Refuses a changed administration, branch or HEAD.
    pub fn revalidate(&self) -> Result<()> {
        self.revalidate_within(Budget::PerQuery)
    }

    /// [`Self::revalidate`] within an operation's remaining budget.
    ///
    /// # Errors
    /// As [`Self::revalidate`], and a deadline once the budget is spent.
    pub fn revalidate_within(&self, budget: Budget) -> Result<()> {
        self.check_head_within(budget)
    }

    /// Bind an existing dedicated linked worktree, including an unborn orphan
    /// branch. Existing canonical repository observations are never rewritten.
    ///
    /// # Errors
    /// Refuses another repository, a code-history branch, a non-ignored
    /// location, or a staged, changed or untracked file outside the shared
    /// data directory. A committed entry outside it is refused where a commit
    /// is made, taken in, recorded or pushed, not here.
    pub fn observe(code_checkout: &Path, checkout: &Path, branch: &str) -> Result<Self> {
        Self::observe_within(code_checkout, checkout, branch, Budget::PerQuery, true)
    }

    fn observe_within(
        code_checkout: &Path,
        checkout: &Path,
        branch: &str,
        budget: Budget,
        inspect_worktree: bool,
    ) -> Result<Self> {
        // Every query below spends the same operation budget.
        let query =
            |root: &Path, args: &[&str], missing: bool| query_within(root, args, missing, budget);
        PrivateDirectory::open(code_checkout)?;
        PrivateDirectory::open(checkout)?;
        let code_checkout = std::fs::canonicalize(code_checkout)?;
        let checkout = std::fs::canonicalize(checkout)?;
        ensure!(
            code_checkout != checkout,
            "data and code checkouts must be separate"
        );
        ensure!(
            checkout == code_checkout.join(DIRECTORY_NAME),
            "data worktree must use the fixed .engram-data directory in the main checkout"
        );
        let (
            [code_top, common_directory, code_git_dir],
            preobserved_code_head,
            observed_code_reftable,
        ) = git_code_paths_and_head_with_reftable_within(&code_checkout, budget)?;
        let (
            [data_top, git_directory, data_common_dir],
            preobserved_data_head,
            preobserved_data_reftable,
        ) = discover_data_paths_and_fast_head_within(&checkout, &common_directory, branch, budget)?;
        ensure!(
            code_top == code_checkout && data_top == checkout,
            "select exact code and data worktree roots"
        );
        ensure!(
            code_git_dir == common_directory,
            "select the main code checkout, not a linked code worktree"
        );
        let code_head = check_code_path_untracked_with_head_within(
            &code_checkout,
            ObservedCodeHead::Observed(preobserved_code_head),
            budget,
        )?;
        verify_code_head_unchanged(
            &code_checkout,
            &code_git_dir,
            &common_directory,
            code_head.as_deref(),
            observed_code_reftable.as_ref(),
            budget,
        )?;
        // Read sparseCheckout and filter.* in a single git config query.
        let config_bytes = query(
            &checkout,
            &[
                "config",
                "--null",
                "--get-regexp",
                r"^(core\.sparsecheckout|filter\.)",
            ],
            true,
        )?;
        let mut sparse_config = SparseConfig::Absent;
        let mut filter_names = Vec::new();
        for entry in config_bytes
            .split(|byte| *byte == 0)
            .filter(|entry| !entry.is_empty())
        {
            let (key_bytes, value_bytes) = match entry.iter().position(|byte| *byte == b'\n') {
                Some(position) => (&entry[..position], Some(&entry[position + 1..])),
                None => (entry, None),
            };
            let key = std::str::from_utf8(key_bytes)?;
            if key.eq_ignore_ascii_case("core.sparsecheckout") {
                sparse_config = SparseConfig::Value(value_bytes);
            } else if key.starts_with("filter.") {
                filter_names.push(key);
            }
        }
        match sparse_config {
            SparseConfig::Absent => {}
            SparseConfig::Value(None) => {
                anyhow::bail!("data worktree must be complete; sparse checkout is not supported");
            }
            SparseConfig::Value(Some(value)) => match parse_sparse_bool(value) {
                Some(false) => {}
                Some(true) => {
                    anyhow::bail!(
                        "data worktree must be complete; sparse checkout is not supported"
                    );
                }
                None => {
                    ensure!(
                        query(
                            &checkout,
                            &["config", "--bool", "--get", "core.sparseCheckout"],
                            true
                        )? != b"true\n",
                        "data worktree must be complete; sparse checkout is not supported"
                    );
                }
            },
        }
        let filter_overrides = filter_overrides_from_names(filter_names.into_iter());
        ensure!(
            data_common_dir == common_directory && git_directory != common_directory,
            "data worktree must have its own administration in the code repository"
        );
        ensure!(
            !branch.is_empty() && !branch.starts_with('-'),
            "select an ordinary data branch name"
        );
        let reference = format!("refs/heads/{branch}");
        if !is_simple_valid_branch(branch) {
            query(&checkout, &["check-ref-format", &reference], false)?;
        }
        let (head, observed_reftable) = if let Some(fast_head) = preobserved_data_head {
            (Some(fast_head), preobserved_data_reftable)
        } else {
            let reftable_before =
                read_reftable_tables_list(&git_directory, &common_directory, budget)?;
            ensure_attached_head_target_within(&checkout, &git_directory, &reference, budget)?;
            let head = match resolve_direct_commit_ref_within(
                &checkout,
                &common_directory,
                &reference,
                HeadAttachment::Immediate {
                    git_directory: &git_directory,
                    reftable_before: reftable_before.as_ref(),
                },
                budget,
            )? {
                DirectCommitResolution::Attached(oid) => Some(oid),
                DirectCommitResolution::Unborn => None,
                DirectCommitResolution::HeadDetachedOrMoved(_) => {
                    anyhow::bail!(
                        "{}",
                        branch_not_attached_message("selected branch changed", &reference, None)
                    );
                }
            };
            (head, reftable_before)
        };
        verify_linked_administration_files(&checkout, &git_directory, &common_directory, budget)?;
        ensure!(
            !query(
                &code_checkout,
                &["check-ignore", "--no-index", "--", DIRECTORY_NAME],
                true
            )?
            .is_empty(),
            "data worktree must be ignored by the code checkout"
        );
        let observed = Self {
            code_checkout,
            checkout,
            git_directory,
            common_directory,
            reference: reference.clone(),
            head: head.clone(),
            observed_reftable: observed_reftable.clone().map(|manifest| {
                Box::new(ObservedReftable {
                    reference,
                    head,
                    manifest,
                })
            }),
        };
        // HEAD's tree is not listed here: every commit this host makes or
        // takes in has its root tree checked when it is admitted.
        if let Some(head) = &observed.head {
            observed.check_orphan_with_code_head_within(
                head,
                ObservedCodeHead::Observed(code_head.as_deref()),
                budget,
            )?;
        }
        if inspect_worktree {
            observed.check_data_paths_with_overrides_within(&filter_overrides, budget)?;
        }
        verify_code_head_unchanged(
            &observed.code_checkout,
            &observed.common_directory,
            &observed.common_directory,
            code_head.as_deref(),
            observed_code_reftable.as_ref(),
            budget,
        )?;
        verify_linked_administration_files(
            &observed.checkout,
            &observed.git_directory,
            &observed.common_directory,
            budget,
        )?;
        observed.verify_observed_head_unchanged(observed_reftable.as_ref(), budget)?;
        Ok(observed)
    }

    fn verify_observed_head_unchanged(
        &self,
        observed_reftable: Option<&ReftableManifest>,
        budget: Budget,
    ) -> Result<()> {
        if let Some(expected_reftable) = observed_reftable {
            if read_reftable_tables_list(&self.git_directory, &self.common_directory, budget)?
                .as_ref()
                == Some(expected_reftable)
            {
                return check_budget_deadline(budget);
            }
            // Shared reftable `tables.list` may advance due to an unrelated ref
            // update (e.g., background fetch). Perform one fresh
            // manifest-bracketed observation of exact data HEAD attachment and
            // tip before treating manifest drift as HEAD movement.
            let fresh_before =
                read_reftable_tables_list(&self.git_directory, &self.common_directory, budget)?;
            ensure!(
                fresh_before.is_some()
                    && read_immediate_head_target_within(
                        &self.checkout,
                        &self.git_directory,
                        budget
                    )?
                    .as_deref()
                        == Some(self.reference.as_str()),
                "selected branch changed; data worktree HEAD changed during observation"
            );
            let actual = resolve_direct_commit_ref_impl(
                &self.checkout,
                &self.common_directory,
                &self.reference,
                HeadAttachment::Immediate {
                    git_directory: &self.git_directory,
                    reftable_before: fresh_before.as_ref(),
                },
                false,
                budget,
            )?;
            let unchanged = match (&self.head, actual) {
                (Some(expected), DirectCommitResolution::Attached(oid)) => oid == *expected,
                (None, DirectCommitResolution::Unborn) => true,
                _ => false,
            };
            ensure!(
                unchanged,
                "selected branch changed; data worktree HEAD changed during observation"
            );
            return check_budget_deadline(budget);
        }
        ensure_attached_head_target_within(
            &self.checkout,
            &self.git_directory,
            &self.reference,
            budget,
        )?;
        let loose_exists =
            check_loose_ref_exact_case(&self.common_directory, &self.reference, budget)?;
        if let Some(expected_head) = self.head.as_deref() {
            if loose_exists {
                ensure!(
                    loose_ref_matches_commit(
                        &self.common_directory,
                        &self.reference,
                        expected_head,
                        budget,
                    )?,
                    "selected branch changed; data worktree HEAD changed during observation"
                );
            } else {
                ensure!(
                    verify_packed_ref_matches(
                        &self.common_directory,
                        &self.reference,
                        Some(expected_head),
                        budget,
                    )?,
                    "selected branch changed; data worktree HEAD changed during observation"
                );
            }
        } else {
            ensure!(
                !loose_exists
                    && verify_packed_ref_matches(
                        &self.common_directory,
                        &self.reference,
                        None,
                        budget,
                    )?,
                "selected branch changed; data worktree HEAD changed during observation"
            );
        }
        ensure_attached_head_target_within(
            &self.checkout,
            &self.git_directory,
            &self.reference,
            budget,
        )?;
        check_budget_deadline(budget)
    }

    /// Admit an exact incoming or outgoing commit, not only the current HEAD.
    /// Inspect the root tree instead of enumerating every unchanged task.
    ///
    /// # Errors
    /// Refuses code ancestry and any root other than the ordinary `.engram` tree.
    pub fn check_commit(&self, commit: &str) -> Result<()> {
        self.check_commit_within(commit, Budget::PerQuery)
    }

    /// [`Self::check_commit`] within an operation's remaining budget.
    ///
    /// # Errors
    /// As [`Self::check_commit`], and a deadline once the budget is spent.
    pub fn check_commit_within(&self, commit: &str, budget: Budget) -> Result<()> {
        self.check_orphan_within(commit, budget)?;
        self.check_root_tree_within(commit, budget)
    }

    fn check_orphan_within(&self, commit: &str, budget: Budget) -> Result<()> {
        self.check_orphan_with_code_head_within(commit, ObservedCodeHead::Unchecked, budget)
    }

    fn check_orphan_with_code_head_within(
        &self,
        commit: &str,
        observed_code_head: ObservedCodeHead<&str>,
        budget: Budget,
    ) -> Result<()> {
        super::ledger::oid(commit)?;
        let owned_code_head;
        let code_head = match observed_code_head {
            ObservedCodeHead::Observed(Some(head)) => head,
            ObservedCodeHead::Observed(None) => {
                anyhow::bail!(
                    "code HEAD is absent; commit the code checkout before admitting existing data history"
                );
            }
            ObservedCodeHead::Unchecked => {
                owned_code_head = git_code_paths_and_head_within(&self.code_checkout, budget)?
                    .1
                    .context(
                        "code HEAD is absent; commit the code checkout before admitting existing data history",
                    )?;
                &owned_code_head
            }
        };
        ensure!(
            query_within(
                &self.checkout,
                &["merge-base", commit, code_head],
                true,
                budget
            )?
            .is_empty(),
            "data branch must have orphan history separate from code"
        );
        Ok(())
    }

    /// Refuse a commit or tree whose root holds anything but `.engram/`.
    ///
    /// # Errors
    /// Refuses another root entry and a failed Git read.
    pub(crate) fn check_root_tree(&self, tree: &str) -> Result<()> {
        self.check_root_tree_within(tree, Budget::PerQuery)
    }

    fn check_root_tree_within(&self, tree: &str, budget: Budget) -> Result<()> {
        check_root_tree_in_within(&self.checkout, tree, budget).map(|_| ())
    }

    /// Refuse a staged, modified, deleted or untracked path outside `.engram/`,
    /// as Git reports it. Unchanged index entries and ignored files are not
    /// listed: Git never commits an ignored file, and the root tree of every
    /// commit is checked when it is admitted.
    ///
    /// # Errors
    /// Refuses an unreadable status and any changed path outside `.engram/`.
    pub fn check_data_paths(&self) -> Result<()> {
        self.check_data_paths_within(Budget::PerQuery)
    }

    fn check_data_paths_within(&self, budget: Budget) -> Result<()> {
        // Comparing worktree bytes must not run a configured clean filter.
        let overrides = self.filter_overrides_within(budget)?;
        self.check_data_paths_with_overrides_within(&overrides, budget)
    }

    fn check_data_paths_with_overrides_within(
        &self,
        overrides: &[String],
        budget: Budget,
    ) -> Result<()> {
        let mut args = overrides.iter().map(String::as_str).collect::<Vec<_>>();
        args.extend([
            "status",
            "--porcelain=v2",
            "--branch",
            "--no-ahead-behind",
            "-z",
            "--untracked-files=all",
            "--no-renames",
        ]);
        let status = git::query_listing(
            &self.checkout,
            &args,
            budget.bound()?,
            git::MAX_LISTING_BYTES,
        )?;
        #[cfg(test)]
        status_probe::after_status();
        if status.is_empty() || status.last() != Some(&0) {
            return Err(malformed_git_record(
                "data worktree path inventory check",
                "received an unterminated data path inventory",
                unterminated_tail(&status),
                "inspect the data worktree with git status and retry",
            ));
        }
        let mut status_oid: Option<&[u8]> = None;
        let mut status_head: Option<&[u8]> = None;
        let mut paths = Vec::with_capacity(status.len());
        let mut records = status[..status.len() - 1].split(|byte| *byte == 0);
        let malformed_status = |record: &[u8]| {
            malformed_git_record(
                "data worktree path inventory check",
                "received a malformed Git status record",
                record,
                "inspect the data worktree with git status and retry",
            )
        };
        while let Some(record) = records.next() {
            if let Some(oid) = record.strip_prefix(b"# branch.oid ") {
                if status_oid.replace(oid).is_some() {
                    return Err(malformed_status(record));
                }
            } else if let Some(head) = record.strip_prefix(b"# branch.head ") {
                if status_head.replace(head).is_some() {
                    return Err(malformed_status(record));
                }
            } else if record.starts_with(b"# ") {
                // Other branch/stash headers carry no path inventory.
            } else if record.starts_with(b"1 ") {
                let path = record
                    .splitn(9, |byte| *byte == b' ')
                    .nth(8)
                    .filter(|path| !path.is_empty())
                    .ok_or_else(|| malformed_status(record))?;
                paths.extend_from_slice(path);
                paths.push(0);
            } else if record.starts_with(b"2 ") {
                let path = record
                    .splitn(10, |byte| *byte == b' ')
                    .nth(9)
                    .filter(|path| !path.is_empty())
                    .ok_or_else(|| malformed_status(record))?;
                let orig_path = records
                    .next()
                    .filter(|path| !path.is_empty())
                    .ok_or_else(|| malformed_status(record))?;
                paths.extend_from_slice(path);
                paths.push(0);
                paths.extend_from_slice(orig_path);
                paths.push(0);
            } else if record.starts_with(b"u ") {
                let path = record
                    .splitn(11, |byte| *byte == b' ')
                    .nth(10)
                    .filter(|path| !path.is_empty())
                    .ok_or_else(|| malformed_status(record))?;
                paths.extend_from_slice(path);
                paths.push(0);
            } else if let Some(path) = record
                .strip_prefix(b"? ")
                .or_else(|| record.strip_prefix(b"! "))
            {
                if path.is_empty() {
                    return Err(malformed_status(record));
                }
                paths.extend_from_slice(path);
                paths.push(0);
            } else {
                return Err(malformed_status(record));
            }
        }
        let expected_oid = self.head.as_deref().unwrap_or("(initial)").as_bytes();
        let expected_branch = self
            .reference
            .strip_prefix("refs/heads/")
            .context("selected branch must be under refs/heads/")?
            .as_bytes();
        ensure!(
            status_head == Some(expected_branch),
            "{}",
            branch_not_attached_message(
                "selected branch changed; data worktree HEAD changed during observation",
                &self.reference,
                None,
            )
        );
        ensure!(
            status_oid == Some(expected_oid),
            "selected branch changed; data worktree HEAD changed during observation"
        );
        check_paths(&paths)
    }
}

fn try_read_linked_git_dir_hint(checkout: &Path) -> Option<PathBuf> {
    let raw = PrivateDirectory::open(checkout)
        .ok()?
        .read_bounded(Path::new(".git"), 4096)
        .ok()??;
    let text = std::str::from_utf8(&raw).ok()?;
    let target = text
        .strip_prefix("gitdir: ")?
        .trim_end_matches(['\r', '\n']);
    if target.is_empty() || target.contains(['\r', '\n', '\0']) {
        return None;
    }
    let resolved = resolve_linked_admin_target(checkout, target).ok()?;
    PrivateDirectory::open(&resolved).ok()?;
    std::fs::canonicalize(&resolved).ok()
}

fn discover_data_paths_and_fast_head_within(
    checkout: &Path,
    common_directory: &Path,
    branch: &str,
    budget: Budget,
) -> Result<([PathBuf; 3], Option<String>, Option<ReftableManifest>)> {
    let reference_hint =
        (!branch.is_empty() && !branch.starts_with('-') && is_simple_valid_branch(branch))
            .then(|| format!("refs/heads/{branch}"));
    let mut pre_packed: Option<(String, PackedRefsStamp)> = None;
    let mut pre_reftable: Option<(PathBuf, ReftableManifest)> = None;
    let try_fast_path = if let Some(reference) = reference_hint.as_deref() {
        if is_reftable_repository(common_directory) {
            if let Some(git_dir_hint) = try_read_linked_git_dir_hint(checkout)
                && let Some(manifest) =
                    read_reftable_tables_list(&git_dir_hint, common_directory, budget)
                        .ok()
                        .flatten()
            {
                pre_reftable = Some((git_dir_hint, manifest));
                true
            } else {
                false
            }
        } else {
            match open_loose_ref_exact_case(common_directory, reference, false, budget) {
                Ok(OpenedLooseRef::RegularFile { .. }) => true,
                Ok(OpenedLooseRef::Missing) => {
                    match lookup_packed_ref_with_stamp(common_directory, reference, budget) {
                        Ok((Some(oid), Some(stamp))) => {
                            pre_packed = Some((oid, stamp));
                            true
                        }
                        _ => false,
                    }
                }
                _ => false,
            }
        }
    } else {
        false
    };
    if !try_fast_path {
        return Ok((
            git_paths_within(
                checkout,
                ["--show-toplevel", "--git-dir", "--git-common-dir"],
                budget,
            )?,
            None,
            None,
        ));
    }
    let reference = reference_hint.as_deref().unwrap_or_default();
    let mut batched = None;
    match query_within(
        checkout,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--show-toplevel",
            "--git-dir",
            "--git-common-dir",
            "HEAD",
            "HEAD^{commit}",
            "--symbolic-full-name",
            "HEAD",
        ],
        false,
        budget,
    ) {
        Ok(bytes) => {
            if let Ok(text) = std::str::from_utf8(&bytes)
                && let Some(text) = text.strip_suffix('\n')
                && !text.contains(['\r', '\0'])
            {
                let lines: Vec<&str> = text.split('\n').collect();
                if let [
                    data_top_raw,
                    git_dir_raw,
                    data_common_raw,
                    raw_head,
                    commit_head,
                    resolved_sym,
                ] = lines.as_slice()
                {
                    let paths = resolve_private_paths(
                        checkout,
                        [*data_top_raw, *git_dir_raw, *data_common_raw],
                    )?;
                    let (fast_head, fast_reftable) = if let Some((git_dir_hint, reftable_before)) =
                        &pre_reftable
                    {
                        if paths[0] == checkout
                            && paths[2] == common_directory
                            && paths[1] == *git_dir_hint
                            && paths[1] != common_directory
                            && *resolved_sym == reference
                            && raw_head == commit_head
                            && super::ledger::oid(commit_head).is_ok()
                            && read_immediate_head_target_within(checkout, &paths[1], budget)?
                                .as_deref()
                                == Some(reference)
                            && read_reftable_tables_list(&paths[1], common_directory, budget)?
                                .as_ref()
                                == Some(reftable_before)
                        {
                            verify_linked_administration_files(
                                checkout,
                                &paths[1],
                                common_directory,
                                budget,
                            )?;
                            (
                                Some((*commit_head).to_owned()),
                                Some(reftable_before.clone()),
                            )
                        } else {
                            (None, None)
                        }
                    } else if paths[0] == checkout
                        && paths[2] == common_directory
                        && paths[1] != common_directory
                        && *resolved_sym == reference
                        && raw_head == commit_head
                        && super::ledger::oid(commit_head).is_ok()
                        && read_immediate_head_target_within(checkout, &paths[1], budget)?
                            .as_deref()
                            == Some(reference)
                        && match &pre_packed {
                            Some((pre_oid, pre_stamp)) if pre_oid == commit_head => {
                                if !check_loose_ref_exact_case(common_directory, reference, budget)?
                                    && packed_refs_stamp_at_path(common_directory, budget)?.as_ref()
                                        == Some(pre_stamp)
                                {
                                    true
                                } else {
                                    files_ref_matches_commit(
                                        common_directory,
                                        reference,
                                        commit_head,
                                        budget,
                                    )?
                                }
                            }
                            _ => files_ref_matches_commit(
                                common_directory,
                                reference,
                                commit_head,
                                budget,
                            )?,
                        }
                        && read_immediate_head_target_within(checkout, &paths[1], budget)?
                            .as_deref()
                            == Some(reference)
                    {
                        verify_linked_administration_files(
                            checkout,
                            &paths[1],
                            common_directory,
                            budget,
                        )?;
                        (Some((*commit_head).to_owned()), None)
                    } else {
                        (None, None)
                    };
                    batched = Some((paths, fast_head, fast_reftable));
                }
            }
        }
        Err(error) if is_nonzero_git_query(&error) => {}
        Err(error) => return Err(error),
    }
    if let Some(batched) = batched {
        Ok(batched)
    } else {
        Ok((
            git_paths_within(
                checkout,
                ["--show-toplevel", "--git-dir", "--git-common-dir"],
                budget,
            )?,
            None,
            None,
        ))
    }
}

pub(super) fn check_code_path_untracked(code: &Path) -> Result<()> {
    let _ = check_code_path_untracked_within(code, Budget::PerQuery)?;
    Ok(())
}

#[derive(Clone, Copy)]
enum ObservedCodeHead<T = String> {
    Unchecked,
    Observed(Option<T>),
}

fn check_code_path_untracked_within(code: &Path, budget: Budget) -> Result<Option<String>> {
    check_code_path_untracked_with_head_within(code, ObservedCodeHead::Unchecked, budget)
}

fn check_code_path_untracked_with_head_within(
    code: &Path,
    preobserved_head: ObservedCodeHead,
    budget: Budget,
) -> Result<Option<String>> {
    ensure!(
        query_within(
            code,
            &["ls-files", "-z", "--cached", "--", DIRECTORY_NAME],
            false,
            budget
        )?
        .is_empty(),
        "code index tracks the reserved .engram-data path; preserve it and resolve before exchange"
    );
    let head = match preobserved_head {
        ObservedCodeHead::Observed(head) => head,
        ObservedCodeHead::Unchecked => git_code_paths_and_head_within(code, budget)?.1,
    };
    if let Some(head) = head {
        ensure!(
            query_within(
                code,
                &["ls-tree", "-z", &head, "--", DIRECTORY_NAME],
                false,
                budget
            )?
            .is_empty(),
            "code HEAD tracks the reserved .engram-data path; preserve it and resolve before exchange"
        );
        return Ok(Some(head));
    }
    Ok(None)
}

fn verify_code_head_unchanged(
    code_checkout: &Path,
    code_git_dir: &Path,
    common_directory: &Path,
    expected_code_head: Option<&str>,
    observed_code_reftable: Option<&ReftableManifest>,
    budget: Budget,
) -> Result<()> {
    let recheck_via_git = || -> Result<()> {
        let ([top, common, git_dir], head) = git_code_paths_and_head_within(code_checkout, budget)?;
        verify_main_code_administration_file(code_checkout, code_git_dir, budget)?;
        ensure!(
            top == code_checkout
                && common == common_directory
                && git_dir == code_git_dir
                && head.as_deref() == expected_code_head,
            "code worktree HEAD changed during observation"
        );
        Ok(())
    };
    verify_main_code_administration_file(code_checkout, code_git_dir, budget)?;
    if let Some(expected_reftable) = observed_code_reftable {
        if read_reftable_tables_list(code_git_dir, common_directory, budget)?.as_ref()
            == Some(expected_reftable)
        {
            verify_main_code_administration_file(code_checkout, code_git_dir, budget)?;
            return check_budget_deadline(budget);
        }
        return recheck_via_git();
    }
    if is_reftable_repository(common_directory) {
        return recheck_via_git();
    }
    let Ok(immediate) = read_immediate_head_within(code_checkout, code_git_dir, budget) else {
        return recheck_via_git();
    };
    match (expected_code_head, &immediate) {
        (Some(expected_oid), ImmediateHead::Detached(Some(raw_oid))) => {
            ensure!(
                raw_oid == expected_oid,
                "code worktree HEAD changed during observation"
            );
        }
        (Some(expected_oid), ImmediateHead::Symbolic(target)) => {
            if !target.starts_with("refs/heads/")
                || !matches!(
                    open_loose_ref_exact_case(common_directory, target, true, budget),
                    Ok(OpenedLooseRef::RegularFile { .. } | OpenedLooseRef::Missing)
                )
                || !matches!(
                    files_ref_matches_commit(common_directory, target, expected_oid, budget),
                    Ok(true)
                )
            {
                return recheck_via_git();
            }
        }
        (None, ImmediateHead::Symbolic(target)) => {
            if !target.starts_with("refs/heads/")
                || !matches!(
                    open_loose_ref_exact_case(common_directory, target, true, budget),
                    Ok(OpenedLooseRef::Missing)
                )
                || !matches!(
                    verify_packed_ref_matches(common_directory, target, None, budget),
                    Ok(true)
                )
            {
                return recheck_via_git();
            }
        }
        (Some(_), ImmediateHead::Detached(None)) | (None, ImmediateHead::Detached(_)) => {
            anyhow::bail!("code worktree HEAD changed during observation");
        }
    }
    ensure!(
        read_immediate_head_within(code_checkout, code_git_dir, budget)? == immediate,
        "code worktree HEAD changed during observation"
    );
    verify_main_code_administration_file(code_checkout, code_git_dir, budget)?;
    check_budget_deadline(budget)
}

const MAX_MALFORMED_RECORD_DISPLAY_BYTES: usize = 256;

fn escape_status_path(bytes: &[u8]) -> String {
    use std::fmt::Write as _;

    let mut out = String::with_capacity(bytes.len());
    for chunk in bytes.utf8_chunks() {
        for ch in chunk.valid().chars() {
            if ch.is_control() {
                out.extend(ch.escape_default());
            } else {
                out.push(ch);
            }
        }
        for &byte in chunk.invalid() {
            let _ = write!(out, "\\x{byte:02x}");
        }
    }
    out
}

fn format_malformed_bytes(bytes: &[u8]) -> String {
    if bytes.len() <= MAX_MALFORMED_RECORD_DISPLAY_BYTES {
        escape_status_path(bytes)
    } else {
        format!(
            "{}... ({} bytes total)",
            escape_status_path(&bytes[..MAX_MALFORMED_RECORD_DISPLAY_BYTES]),
            bytes.len()
        )
    }
}

fn malformed_git_record(check: &str, problem: &str, bytes: &[u8], remedy: &str) -> anyhow::Error {
    let display = format_malformed_bytes(bytes);
    anyhow::anyhow!("{check} {problem} ({display}); {remedy}")
}

fn non_utf8_data_path(check: &str, bytes: &[u8], remedy: &str) -> anyhow::Error {
    let display = escape_status_path(bytes);
    super::TaskSyncRefusal::DestinationNonUtf8Name
        .invalid(format!(
            "{check} found a non-UTF-8 path ({display}); {remedy}"
        ))
        .into()
}

fn parse_folder_status_records(
    status: &[u8],
    include_ignored_memories: bool,
    include_policy: bool,
    operation: &str,
) -> Result<(std::collections::BTreeSet<String>, bool, bool)> {
    let check = format!("{operation} status check");
    let inspect_remedy = format!("inspect the data worktree with git status and retry {operation}");
    let non_utf8_remedy = format!(
        "remove or move the non-UTF-8 entry out of the data worktree (and commit the removal on the data branch if it is tracked), then retry {operation}"
    );
    let mut paths = std::collections::BTreeSet::new();
    let mut ignored_memories = false;
    let mut ignored_engram_root = false;
    if status.is_empty() {
        return Ok((paths, ignored_memories, ignored_engram_root));
    }
    if status.last() != Some(&0) {
        return Err(malformed_git_record(
            &check,
            "received an unterminated Git status listing",
            unterminated_tail(status),
            &inspect_remedy,
        ));
    }
    for record in status[..status.len() - 1].split(|byte| *byte == 0) {
        if record.len() < 4 || record[2] != b' ' {
            return Err(malformed_git_record(
                &check,
                "received a malformed Git status record",
                record,
                &inspect_remedy,
            ));
        }
        let path = &record[3..];
        if record.starts_with(b"!! ") {
            // Git can report an ignored ancestor of a selected pathspec.
            let path = path.strip_suffix(b"/").unwrap_or(path);
            if path.is_empty() {
                return Err(malformed_git_record(
                    &check,
                    "received a malformed Git status record with an empty ignored path",
                    record,
                    &inspect_remedy,
                ));
            }
            if include_ignored_memories {
                ignored_memories |= path == b".engram"
                    || path == b".engram/memories"
                    || path.starts_with(b".engram/memories/");
            }
            if include_policy {
                if path == b".engram/.gitattributes" {
                    paths.insert(".engram/.gitattributes".to_owned());
                } else if path == b".engram/.gitignore" {
                    paths.insert(".engram/.gitignore".to_owned());
                } else if path == b".engram" {
                    ignored_engram_root = true;
                }
            }
            continue;
        }
        let decoded = std::str::from_utf8(path)
            .map_err(|_| non_utf8_data_path(&check, path, &non_utf8_remedy))?;
        paths.insert(decoded.to_owned());
    }
    Ok((paths, ignored_memories, ignored_engram_root))
}

fn unterminated_tail(bytes: &[u8]) -> &[u8] {
    bytes
        .iter()
        .rposition(|&byte| byte == 0)
        .map_or(bytes, |pos| &bytes[pos + 1..])
}

#[derive(Debug)]
struct LsTreeRecord<'a> {
    mode: &'a str,
    kind: &'a str,
    oid: &'a str,
    size: Option<u64>,
    path: &'a str,
}

fn split_nul_terminated_listing<'a>(
    listing: &'a [u8],
    check: &str,
    commit: &str,
) -> Result<Vec<&'a [u8]>> {
    if listing.is_empty() {
        return Ok(Vec::new());
    }
    if listing.last() != Some(&0) {
        return Err(malformed_git_record(
            check,
            &format!("received an unterminated Git ls-tree listing for {commit}"),
            unterminated_tail(listing),
            &format!("verify commit {commit} with git ls-tree and retry"),
        ));
    }
    let mut records = Vec::new();
    for record in listing[..listing.len() - 1].split(|byte| *byte == 0) {
        if record.is_empty() {
            return Err(malformed_git_record(
                check,
                &format!("received an empty Git ls-tree record for {commit}"),
                record,
                &format!("verify commit {commit} with git ls-tree and retry"),
            ));
        }
        records.push(record);
    }
    Ok(records)
}

fn parse_committed_ls_tree_record<'a>(
    record: &'a [u8],
    check: &str,
    commit: &str,
    require_long_size: bool,
    remedy: &str,
) -> Result<LsTreeRecord<'a>> {
    let inspect_remedy = || format!("verify commit {commit} with git ls-tree and retry");
    let Some(tab) = record.iter().position(|&byte| byte == b'\t') else {
        return Err(malformed_git_record(
            check,
            &format!("received a Git ls-tree record missing its path separator for {commit}"),
            record,
            &inspect_remedy(),
        ));
    };
    let header = std::str::from_utf8(&record[..tab]).map_err(|_| {
        malformed_git_record(
            check,
            &format!("received a non-UTF-8 Git ls-tree header for {commit}"),
            &record[..tab],
            &inspect_remedy(),
        )
    })?;
    let path = std::str::from_utf8(&record[tab + 1..])
        .map_err(|_| non_utf8_data_path(check, &record[tab + 1..], remedy))?;
    if path.is_empty() {
        return Err(malformed_git_record(
            check,
            &format!("received a Git ls-tree record with an empty path for {commit}"),
            record,
            &inspect_remedy(),
        ));
    }
    let mut fields = header.split_ascii_whitespace();
    let (Some(mode), Some(kind), Some(oid)) = (fields.next(), fields.next(), fields.next()) else {
        return Err(malformed_git_record(
            check,
            &format!("received a Git ls-tree record with an incomplete header for {commit}"),
            record,
            &inspect_remedy(),
        ));
    };
    let valid_mode_kind = matches!(
        (mode, kind),
        ("100644" | "100755" | "120000", "blob") | ("040000", "tree") | ("160000", "commit")
    );
    if !valid_mode_kind || super::ledger::oid(oid).is_err() {
        return Err(malformed_git_record(
            check,
            &format!("received a Git ls-tree record with an invalid header for {commit}"),
            record,
            &inspect_remedy(),
        ));
    }
    let size = if require_long_size {
        let Some(size_field) = fields.next() else {
            return Err(malformed_git_record(
                check,
                &format!("received a Git ls-tree record missing its size field for {commit}"),
                record,
                &inspect_remedy(),
            ));
        };
        if fields.next().is_some() {
            return Err(malformed_git_record(
                check,
                &format!(
                    "received a Git ls-tree record with unexpected extra header fields for {commit}"
                ),
                record,
                &inspect_remedy(),
            ));
        }
        if kind == "blob" {
            let parsed = size_field.parse::<u64>().map_err(|_| {
                malformed_git_record(
                    check,
                    &format!(
                        "received a Git ls-tree blob record missing a valid size for {commit}"
                    ),
                    record,
                    &inspect_remedy(),
                )
            })?;
            Some(parsed)
        } else if size_field == "-" {
            None
        } else {
            return Err(malformed_git_record(
                check,
                &format!(
                    "received a Git ls-tree non-blob record with an invalid size field for {commit}"
                ),
                record,
                &inspect_remedy(),
            ));
        }
    } else {
        if fields.next().is_some() {
            return Err(malformed_git_record(
                check,
                &format!(
                    "received a Git ls-tree record with unexpected extra header fields for {commit}"
                ),
                record,
                &inspect_remedy(),
            ));
        }
        None
    };
    Ok(LsTreeRecord {
        mode,
        kind,
        oid,
        size,
        path,
    })
}

fn check_paths(bytes: &[u8]) -> Result<()> {
    if !bytes.is_empty() && bytes.last() != Some(&0) {
        return Err(malformed_git_record(
            "data worktree path inventory check",
            "received an unterminated data path inventory",
            unterminated_tail(bytes),
            "inspect the data worktree with git status and retry",
        ));
    }
    for path in bytes
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
    {
        let path = std::str::from_utf8(path).map_err(|_| {
            non_utf8_data_path(
                "data worktree path inventory check",
                path,
                "remove or move the non-UTF-8 entry out of the data worktree (and commit the removal on the data branch if it is tracked), then retry",
            )
        })?;
        ensure!(
            path.starts_with(".engram/")
                && path.split('/').all(|part| !matches!(part, "" | "." | ".."))
                && !path.contains(['\\', '\r', '\n']),
            "data worktree contains a path outside .engram/; preserve it and resolve before exchange"
        );
    }
    Ok(())
}

fn query(root: &Path, args: &[&str], missing: bool) -> Result<Vec<u8>> {
    query_within(root, args, missing, Budget::PerQuery)
}

/// Bound both selection comparisons and recursive sync merge planning.
pub(crate) const MAX_RECURSIVE_MERGE_BASES: usize = 64;

/// Common history for deciding whether a missing selection was ever shared.
/// Keep all best bases so a criss-cross merge cannot hide prior membership.
/// None means the local preview object was pruned. Other Git failures
/// still refuse the import.
pub(crate) fn selection_bases(
    repo: &Path,
    selected: &str,
    incoming: &str,
) -> Result<Option<Vec<String>>> {
    super::ledger::oid(selected)?;
    super::ledger::oid(incoming)?;
    if selected == incoming {
        return Ok(Some(vec![selected.to_owned()]));
    }
    let out = match query(repo, &["merge-base", "--all", selected, incoming], true) {
        Ok(out) => out,
        Err(error) => {
            let probe = query(
                repo,
                &[
                    "rev-parse",
                    "--verify",
                    "--quiet",
                    "--end-of-options",
                    &format!("{selected}^{{commit}}"),
                ],
                true,
            )?;
            if probe.is_empty() {
                return Ok(None);
            }
            return Err(error).with_context(|| {
                format!("cannot compare selected commit {selected} with {incoming}")
            });
        }
    };
    let bases = out
        .split_inclusive(|byte| *byte == b'\n')
        .map(oid_line)
        .collect::<Result<Vec<_>>>()?;
    ensure!(
        bases.len() <= MAX_RECURSIVE_MERGE_BASES,
        "selected and incoming data histories have too many merge bases to bound safely. Reconcile the branches before retrying import"
    );
    Ok(Some(bases))
}

pub(crate) fn committed_task_files_in(
    repo: &Path,
    commit: &str,
) -> Result<(std::collections::BTreeSet<String>, u64, u64)> {
    super::ledger::oid(commit)?;
    let listing = git::query_listing(
        repo,
        &[
            "ls-tree",
            "-z",
            "-r",
            "-t",
            "--long",
            commit,
            "--",
            ".engram/project.json",
            ".engram/.gitignore",
            ".engram/.gitattributes",
            ".engram/tasks/",
        ],
        QUERY_BOUND,
        git::MAX_LISTING_BYTES,
    )?;
    let check = "committed task inventory check";
    let non_utf8_remedy = format!(
        "inspect commit {commit} with git ls-tree; rename or remove the non-UTF-8 entry and commit the repair if this is the branch tip, or sync from a clean data-branch history without that offending revision, then retry"
    );
    let mut paths = std::collections::BTreeSet::new();
    let mut task_bytes = 0_u64;
    let mut metadata_bytes = 0_u64;
    for record in split_nul_terminated_listing(&listing, check, commit)? {
        let entry = parse_committed_ls_tree_record(record, check, commit, true, &non_utf8_remedy)?;
        if matches!(
            (entry.path, entry.mode, entry.kind),
            (".engram" | ".engram/tasks", "040000", "tree")
        ) {
            continue;
        }
        if (entry.mode, entry.kind) != ("100644", "blob") {
            return Err(super::TaskSyncRefusal::DestinationNotFile
                .invalid(format!(
                    "committed folder file {} must be a regular Git blob with mode 100644",
                    entry.path
                ))
                .into());
        }
        let Some(size) = entry.size else {
            return Err(malformed_git_record(
                check,
                &format!("received a Git ls-tree blob record missing a valid size for {commit}"),
                record,
                &format!("verify commit {commit} with git ls-tree and retry"),
            ));
        };
        let path = entry.path;
        #[cfg(test)]
        super::folder_counts::git_object_metadata(1);
        let limit = super::directory::MAX_FILE_BYTES;
        if size > limit {
            return Err(super::TaskSyncRefusal::DestinationFileLimit
                .invalid(format!(
                    "committed folder file {path} holds {size} bytes, over the {limit}-byte limit"
                ))
                .into());
        }
        if path.starts_with(".engram/tasks/") {
            #[cfg(test)]
            super::folder_counts::git_task_entry();
            task_bytes = task_bytes
                .checked_add(size)
                .context("committed task byte count overflow")?;
        } else {
            metadata_bytes = metadata_bytes
                .checked_add(size)
                .context("committed folder metadata byte count overflow")?;
            if matches!(path, ".engram/.gitignore" | ".engram/.gitattributes") {
                continue;
            }
        }
        paths.insert(path.to_owned());
    }
    Ok((paths, task_bytes, metadata_bytes))
}

pub(crate) fn policy_bytes_in(repo: &Path, commit: &str) -> Result<u64> {
    super::ledger::oid(commit)?;
    let listing = git::query_listing(
        repo,
        &[
            "ls-tree",
            "-z",
            "--long",
            commit,
            "--",
            ".engram/.gitignore",
            ".engram/.gitattributes",
        ],
        QUERY_BOUND,
        git::MAX_LISTING_BYTES,
    )?;
    let check = "committed policy inventory check";
    let non_utf8_remedy = format!(
        "inspect commit {commit} with git ls-tree; rename or remove the non-UTF-8 policy entry and commit the repair if this is the branch tip, or sync from a clean data-branch history without that offending revision, then retry"
    );
    let mut total = 0_u64;
    for record in split_nul_terminated_listing(&listing, check, commit)? {
        let entry = parse_committed_ls_tree_record(record, check, commit, true, &non_utf8_remedy)?;
        if (entry.mode, entry.kind) == ("100644", "blob") {
            let Some(size) = entry.size else {
                return Err(malformed_git_record(
                    check,
                    &format!(
                        "received a Git ls-tree blob record missing a valid size for {commit}"
                    ),
                    record,
                    &format!("verify commit {commit} with git ls-tree and retry"),
                ));
            };
            total = total.saturating_add(size);
        }
    }
    Ok(total)
}

/// Build hardened `-c` overrides that neutralize configured Git filter drivers,
/// custom merge drivers, external attributes files, and EOL normalization for
/// commands that merge, read, or materialize files.
pub(crate) fn filter_and_merge_overrides_in(repo: &Path) -> Result<Vec<String>> {
    let mut overrides = vec![
        "-c".to_owned(),
        "core.autocrlf=false".to_owned(),
        "-c".to_owned(),
        "core.eol=lf".to_owned(),
        "-c".to_owned(),
        "core.attributesFile=".to_owned(),
    ];
    let configured_filters = query_within(
        repo,
        &["config", "--name-only", "--get-regexp", r"^filter\."],
        true,
        Budget::PerQuery,
    )?;
    overrides.extend(filter_overrides_from_names(
        String::from_utf8(configured_filters)?.lines(),
    ));
    let configured_merge = query_within(
        repo,
        &[
            "config",
            "--name-only",
            "--get-regexp",
            r"^merge\..*\.driver$",
        ],
        true,
        Budget::PerQuery,
    )?;
    let merge_drivers = String::from_utf8(configured_merge)?
        .lines()
        .filter_map(|key| {
            key.strip_prefix("merge.")
                .and_then(|rest| rest.strip_suffix(".driver"))
        })
        .map(str::to_owned)
        .collect::<std::collections::BTreeSet<_>>();
    for driver in merge_drivers {
        overrides.push("-c".to_owned());
        overrides.push(format!("merge.{driver}.driver="));
    }
    Ok(overrides)
}

/// O(1) lookup of `<commit>:.engram`'s `memories` subtree OID, returning
/// `Ok(None)` when `.engram/memories` is absent.
pub(crate) fn committed_memories_tree_oid_in(repo: &Path, commit: &str) -> Result<Option<String>> {
    super::ledger::oid(commit)?;
    let listing = git::query_listing(
        repo,
        &[
            "ls-tree",
            "-z",
            &format!("{commit}:.engram"),
            "--",
            "memories",
        ],
        QUERY_BOUND,
        git::MAX_LISTING_BYTES,
    )?;
    let check = "committed memories tree check";
    let non_utf8_remedy = format!(
        "inspect commit {commit} with git ls-tree; rename or remove the non-UTF-8 entry under .engram and commit the repair if this is the branch tip, or sync from a clean data-branch history without that offending revision, then retry"
    );
    for record in split_nul_terminated_listing(&listing, check, commit)? {
        let entry = parse_committed_ls_tree_record(record, check, commit, false, &non_utf8_remedy)?;
        if entry.path == "memories" {
            ensure!(
                entry.mode == "040000" && entry.kind == "tree",
                "data tree entry .engram/memories must be a tree"
            );
            return Ok(Some(entry.oid.to_owned()));
        }
    }
    Ok(None)
}

/// Shared expansion multiplier for three-way conflict text bounds so
/// pre-staging tree checks and conflict-opening scans enforce the exact same
/// per-file and aggregate ceilings.
pub(crate) const CONFLICT_OPEN_EXPANSION_FACTOR: u64 = 3;
const MAX_DATA_TREE_DEPTH: usize = 8;
/// Maximum entries across `.engram/` derived from the admitted component
/// bounds so no valid legacy folder is ever rejected:
/// - tasks: `directory::MAX_TASKS` (100k task files)
/// - memories: up to `memories::directory::MAX_KEYS` (100k key directories +
///   100k `head.json` files) plus the worst-case revision files fitting within
///   `memories::directory::MAX_TREE_BYTES` (conservatively >= 128 bytes/file)
/// - evidence: `evidence::limits::MAX_COMPONENT_OBJECTS * 2`
/// - root/subdir/policy overhead: `2_048`
pub(crate) const MAX_DATA_TREE_ENTRIES: usize = super::directory::MAX_TASKS
    + super::memories::directory::MAX_KEYS * 2
    + super::memories::directory::MAX_TREE_BYTES / 128
    + super::evidence::limits::MAX_COMPONENT_OBJECTS * 2
    + 2_048;
const MAX_TREE_BATCH_CHUNK: usize = 4_096;
const MAX_BLOB_METADATA_CHUNK: usize = 500_000;

fn visit_raw_git_tree_entries(
    commit_or_tree: &str,
    tree_oid: &str,
    dir_prefix: &str,
    tree_bytes: &[u8],
    oid_byte_len: usize,
    mut visitor: impl FnMut(&str, &str, &[u8]) -> Result<()>,
) -> Result<()> {
    let check =
        format!("committed data tree check for revision {commit_or_tree} (tree {tree_oid})");
    let inspect_remedy = format!(
        "verify revision {commit_or_tree} (tree {tree_oid}) with git fsck and git ls-tree, then retry"
    );
    let mut cursor = 0_usize;
    while cursor < tree_bytes.len() {
        let Some(space) = tree_bytes[cursor..].iter().position(|&b| b == b' ') else {
            return Err(malformed_git_record(
                &check,
                "received a malformed Git tree entry missing its mode separator",
                &tree_bytes[cursor..],
                &inspect_remedy,
            ));
        };
        let mode = std::str::from_utf8(&tree_bytes[cursor..cursor + space]).map_err(|_| {
            malformed_git_record(
                &check,
                "received a non-UTF-8 Git tree entry mode",
                &tree_bytes[cursor..cursor + space],
                &inspect_remedy,
            )
        })?;
        cursor += space + 1;
        let Some(nul) = tree_bytes[cursor..].iter().position(|&b| b == 0) else {
            return Err(malformed_git_record(
                &check,
                "received a malformed Git tree entry missing its NUL separator",
                &tree_bytes[cursor..],
                &inspect_remedy,
            ));
        };
        let name_bytes = &tree_bytes[cursor..cursor + nul];
        let name = std::str::from_utf8(name_bytes).map_err(|_| {
            let mut full_path = Vec::with_capacity(
                ".engram/".len() + dir_prefix.len() + 1 + name_bytes.len(),
            );
            full_path.extend_from_slice(b".engram/");
            if !dir_prefix.is_empty() {
                full_path.extend_from_slice(dir_prefix.as_bytes());
                full_path.push(b'/');
            }
            full_path.extend_from_slice(name_bytes);
            non_utf8_data_path(
                &check,
                &full_path,
                &format!(
                    "inspect revision {commit_or_tree} (tree {tree_oid}) with git ls-tree; rename or remove the non-UTF-8 entry and commit the repair if this is the branch tip, or sync from a clean data-branch history without that offending revision, then retry"
                ),
            )
        })?;
        if name.is_empty() || name == "." || name == ".." || name.contains('/') {
            return Err(malformed_git_record(
                &check,
                "received an unsafe Git tree entry name",
                name_bytes,
                &inspect_remedy,
            ));
        }
        cursor += nul + 1;
        if cursor + oid_byte_len > tree_bytes.len() {
            return Err(malformed_git_record(
                &check,
                "received a truncated Git tree entry OID",
                &tree_bytes[cursor..],
                &inspect_remedy,
            ));
        }
        let oid_bytes = &tree_bytes[cursor..cursor + oid_byte_len];
        cursor += oid_byte_len;
        #[cfg(test)]
        if dir_prefix == "tasks" {
            super::folder_counts::git_task_entry();
        }
        visitor(mode, name, oid_bytes)?;
    }
    Ok(())
}

fn encode_oid_hex(oid_bytes: &[u8]) -> String {
    let mut hex = String::with_capacity(oid_bytes.len() * 2);
    for &byte in oid_bytes {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

/// Verify all `.engram/` directories (including empty subtrees), paths, file
/// modes, nesting depth (`<= 8`), per-file byte limits, and aggregate
/// tree/evidence budgets in `commit_or_tree` using a bounded level-by-level
/// `git cat-file --batch` tree walk BEFORE running merge-tree or materializing
/// any staging checkout. Never invokes an unbounded recursive Git tree walk.
pub(crate) fn admit_tree_structure_and_bounds_in(
    repo: &Path,
    commit_or_tree: &str,
    allow_conflict_expansion: bool,
) -> Result<()> {
    use super::evidence::limits as evidence_limits;

    let max_text_file = if allow_conflict_expansion {
        super::directory::MAX_FILE_BYTES.saturating_mul(CONFLICT_OPEN_EXPANSION_FACTOR)
    } else {
        super::directory::MAX_FILE_BYTES
    };
    let max_text_total = if allow_conflict_expansion {
        (super::directory::MAX_TREE_BYTES as u64).saturating_mul(CONFLICT_OPEN_EXPANSION_FACTOR)
    } else {
        super::directory::MAX_TREE_BYTES as u64
    };

    super::ledger::oid(commit_or_tree)?;
    let oid_byte_len = commit_or_tree.len() / 2;
    let Some(engram_tree_oid) = check_root_tree_in_within(repo, commit_or_tree, Budget::PerQuery)?
    else {
        return Ok(());
    };

    // Level-by-level bounded breadth-first tree walk inspecting every tree
    // (including empty subtrees) before descending.
    let mut current_level: Vec<(String, String)> = vec![(String::new(), engram_tree_oid)];
    let mut blobs: Vec<(String, String)> = Vec::new();
    let mut total_entries = 0_usize;
    let mut depth = 0_usize;
    while !current_level.is_empty() {
        let mut next_level: Vec<(String, String)> = Vec::new();
        for chunk in current_level.chunks(MAX_TREE_BATCH_CHUNK) {
            let mut batch_input = String::new();
            for (_, tree_oid) in chunk {
                batch_input.push_str(tree_oid);
                batch_input.push('\n');
            }
            let batch_out = git::batch_blobs_observed(
                repo,
                batch_input.as_bytes(),
                QUERY_BOUND,
                git::MAX_LISTING_BYTES,
                git::QueryStderrPolicy::RequireEmpty,
                false,
            )?;
            let mut offset = 0_usize;
            for (prefix, expected_oid) in chunk {
                let nl = batch_out[offset..]
                    .iter()
                    .position(|&b| b == b'\n')
                    .context("truncated git cat-file --batch tree header")?;
                let header = std::str::from_utf8(&batch_out[offset..offset + nl])
                    .context("non-UTF8 git cat-file --batch tree header")?;
                offset += nl + 1;
                let mut fields = header.split_ascii_whitespace();
                let oid = fields.next().context("missing tree oid in batch header")?;
                let kind = fields.next().context("missing tree kind in batch header")?;
                let size = fields
                    .next()
                    .and_then(|s| s.parse::<usize>().ok())
                    .context("missing tree size in batch header")?;
                ensure!(
                    oid == expected_oid && kind == "tree",
                    "expected tree object {expected_oid}, observed {header}"
                );
                ensure!(
                    offset + size < batch_out.len() && batch_out[offset + size] == b'\n',
                    "truncated git cat-file --batch tree body for {expected_oid}"
                );
                let body = &batch_out[offset..offset + size];
                offset += size + 1;

                visit_raw_git_tree_entries(
                    commit_or_tree,
                    expected_oid,
                    prefix,
                    body,
                    oid_byte_len,
                    |mode, name, oid_bytes| {
                        // Charge the entry budget BEFORE allocating path or OID strings.
                        total_entries = total_entries.saturating_add(1);
                        ensure!(
                            total_entries <= MAX_DATA_TREE_ENTRIES,
                            "data tree exceeds entry count bound"
                        );
                        let rel = if prefix.is_empty() {
                            name.to_owned()
                        } else {
                            format!("{prefix}/{name}")
                        };
                        if mode == "40000" {
                            if prefix.is_empty() {
                                ensure!(
                                    matches!(name, "tasks" | "memories" | "evidence"),
                                    "unexpected entry .engram/{rel} in data tree"
                                );
                            } else {
                                ensure!(
                                    !rel.starts_with("tasks/"),
                                    "unexpected subdirectory .engram/{rel} under .engram/tasks/"
                                );
                            }
                            ensure!(
                                depth + 1 < MAX_DATA_TREE_DEPTH,
                                "data tree directory .engram/{rel} exceeds maximum directory nesting depth"
                            );
                            next_level.push((rel, encode_oid_hex(oid_bytes)));
                        } else {
                            ensure!(
                                mode == "100644",
                                "data tree entry .engram/{rel} must be an ordinary 100644 blob"
                            );
                            ensure!(
                                rel.split('/').count() <= MAX_DATA_TREE_DEPTH,
                                "data tree entry .engram/{rel} exceeds maximum directory nesting depth"
                            );
                            blobs.push((rel, encode_oid_hex(oid_bytes)));
                        }
                        Ok(())
                    },
                )?;
            }
            ensure!(
                offset == batch_out.len(),
                "unexpected trailing bytes in git cat-file --batch tree output"
            );
        }
        current_level = next_level;
        depth += 1;
    }

    if blobs.is_empty() {
        return Ok(());
    }

    // Batch-check exact blob sizes in bounded chunks (1 Git invocation for
    // ordinary folders, safely chunked below `MAX_LISTING_BYTES` for maximum
    // admitted memory histories).
    let mut text_total = 0_u64;
    let mut evidence_total = 0_u64;
    let mut task_count = 0_usize;
    let mut evidence_objects = 0_usize;
    for chunk in blobs.chunks(MAX_BLOB_METADATA_CHUNK) {
        let mut size_input = String::new();
        for (_, blob_oid) in chunk {
            size_input.push_str(blob_oid);
            size_input.push('\n');
        }
        let size_out = git::batch_path_metadata(
            repo,
            size_input.as_bytes(),
            QUERY_BOUND,
            git::MAX_LISTING_BYTES,
        )?;
        let size_text = std::str::from_utf8(&size_out)?;
        let mut size_lines = size_text.lines();

        for (rel, expected_oid) in chunk {
            let line = size_lines
                .next()
                .context("truncated git cat-file --batch-check output")?;
            let mut fields = line.split_ascii_whitespace();
            let oid = fields.next().context("missing blob oid in batch-check")?;
            let kind = fields.next().context("missing blob kind in batch-check")?;
            let size = fields
                .next()
                .and_then(|s| s.parse::<u64>().ok())
                .context("missing blob size in batch-check")?;
            ensure!(
                oid == expected_oid && kind == "blob",
                "data tree entry .engram/{rel} is not a valid blob ({line})"
            );
            let path = format!(".engram/{rel}");
            if rel == "project.json" || matches!(rel.as_str(), ".gitignore" | ".gitattributes") {
                ensure!(
                    size <= max_text_file,
                    "data tree file {path} exceeds per-file byte limit"
                );
                text_total = text_total
                    .checked_add(size)
                    .context("data tree byte overflow")?;
            } else if let Some(task_file) = rel.strip_prefix("tasks/") {
                let valid_task = task_file
                    .strip_suffix(".json")
                    .and_then(|raw| uuid::Uuid::parse_str(raw).ok())
                    .is_some_and(|id| task_file == format!("{id}.json"));
                ensure!(valid_task, "unexpected task entry {path} in data tree");
                ensure!(
                    size <= max_text_file,
                    "task blob {path} exceeds per-file byte limit"
                );
                task_count = task_count.saturating_add(1);
                ensure!(
                    task_count <= super::directory::MAX_TASKS,
                    "data tree exceeds maximum task count"
                );
                text_total = text_total
                    .checked_add(size)
                    .context("data tree byte overflow")?;
            } else if rel.starts_with("memories/") {
                ensure!(
                    size <= max_text_file,
                    "memory blob {path} exceeds per-file byte limit"
                );
                text_total = text_total
                    .checked_add(size)
                    .context("data tree byte overflow")?;
            } else if rel.starts_with("evidence/") {
                ensure!(
                    size <= evidence_limits::MAX_PACK_BYTES as u64,
                    "evidence blob {path} exceeds evidence pack byte limit"
                );
                evidence_objects = evidence_objects.saturating_add(1);
                ensure!(
                    evidence_objects <= evidence_limits::MAX_COMPONENT_OBJECTS,
                    "data tree exceeds evidence object limit"
                );
                evidence_total = evidence_total
                    .checked_add(size)
                    .context("evidence component byte overflow")?;
                ensure!(
                    evidence_total <= evidence_limits::MAX_COMPONENT_BYTES as u64,
                    "data tree exceeds evidence component byte limit"
                );
            } else {
                anyhow::bail!("unexpected entry {path} in data tree");
            }
            ensure!(
                text_total <= max_text_total,
                "data tree exceeds aggregate byte limit"
            );
        }
        ensure!(
            size_lines.next().is_none(),
            "unexpected trailing lines in git cat-file --batch-check output"
        );
    }
    Ok(())
}

/// Read the exact stored Git blob byte lengths of `.engram/project.json` and
/// every committed file under `.engram/memories/` at `commit` in one query.
pub(crate) fn committed_envelope_and_memory_sizes_in(
    repo: &Path,
    commit: &str,
) -> Result<(u64, std::collections::BTreeMap<String, u64>)> {
    super::ledger::oid(commit)?;
    let listing = git::query_listing(
        repo,
        &[
            "ls-tree",
            "-r",
            "-l",
            "-z",
            commit,
            "--",
            ".engram/project.json",
            ".engram/memories",
        ],
        QUERY_BOUND,
        git::MAX_LISTING_BYTES,
    )?;
    let check = "committed envelope and memory inventory check";
    let non_utf8_remedy = format!(
        "inspect commit {commit} with git ls-tree; rename or remove the non-UTF-8 entry and commit the repair if this is the branch tip, or sync from a clean data-branch history without that offending revision, then retry"
    );
    let mut envelope_bytes = 0_u64;
    let mut memory_sizes = std::collections::BTreeMap::new();
    for record in split_nul_terminated_listing(&listing, check, commit)? {
        let entry = parse_committed_ls_tree_record(record, check, commit, true, &non_utf8_remedy)?;
        if (entry.mode, entry.kind) == ("100644", "blob") {
            let Some(size) = entry.size else {
                return Err(malformed_git_record(
                    check,
                    &format!(
                        "received a Git ls-tree blob record missing a valid size for {commit}"
                    ),
                    record,
                    &format!("verify commit {commit} with git ls-tree and retry"),
                ));
            };
            if entry.path == ".engram/project.json" {
                envelope_bytes = size;
            } else if let Some(rel) = entry.path.strip_prefix(".engram/") {
                memory_sizes.insert(rel.to_owned(), size);
            }
        }
    }
    Ok((envelope_bytes, memory_sizes))
}

/// Resolve the main code checkout and common Git directory for a project marker
/// without requiring a clean or attached `.engram-data` worktree.
pub(crate) fn resolve_sync_repository(
    marker: &Path,
    project: &crate::ProjectId,
) -> Result<(PathBuf, PathBuf)> {
    let code = project::code_for_project(marker, project)?;
    let common = sync_common_dir(&code)?;
    Ok((code, common))
}

pub(crate) fn sync_common_dir(code: &Path) -> Result<PathBuf> {
    let (toplevel, git_dir_raw, common_raw) = {
        let out = query_within(
            code,
            &[
                "rev-parse",
                "--show-toplevel",
                "--git-dir",
                "--git-common-dir",
            ],
            false,
            Budget::PerQuery,
        )?;
        let text = std::str::from_utf8(&out)?;
        let mut lines = text.lines();
        let top = lines.next().context("missing Git toplevel")?;
        let git_dir = lines.next().context("missing Git dir")?;
        let common = lines.next().context("missing Git common dir")?;
        (
            PathBuf::from(top),
            PathBuf::from(git_dir),
            PathBuf::from(common),
        )
    };
    let toplevel = std::fs::canonicalize(toplevel)?;
    ensure!(
        toplevel == code,
        "project marker must live at the main code checkout root"
    );
    let git_dir = if git_dir_raw.is_absolute() {
        std::fs::canonicalize(git_dir_raw)?
    } else {
        std::fs::canonicalize(code.join(git_dir_raw))?
    };
    let common_dir = if common_raw.is_absolute() {
        std::fs::canonicalize(common_raw)?
    } else {
        std::fs::canonicalize(code.join(common_raw))?
    };
    ensure!(
        git_dir == common_dir,
        "task-sync sync must run from the main code checkout, not a linked Git worktree"
    );
    Ok(common_dir)
}

/// Validate a sync branch name and verify `commit` is an orphan data-only
/// commit separate from `code_checkout`'s code history.
pub(crate) fn check_commit_in(code_checkout: &Path, commit: &str) -> Result<()> {
    super::ledger::oid(commit)?;
    let code_head = git_code_paths_and_head_within(code_checkout, Budget::PerQuery)?
        .1
        .context(
            "code HEAD is absent; commit the code checkout before admitting existing data history",
        )?;
    ensure!(
        query_within(
            code_checkout,
            &["merge-base", commit, &code_head],
            true,
            Budget::PerQuery,
        )?
        .is_empty(),
        "data branch must have orphan history separate from code"
    );
    check_root_tree_in(code_checkout, commit)
}

/// Validate a Git branch name component for `refs/heads/<branch>` and
/// `refs/engram/data/<branch>`.
pub(crate) fn check_sync_branch_name(code_checkout: &Path, branch: &str) -> Result<()> {
    ensure!(
        !branch.is_empty() && !branch.starts_with('-'),
        "invalid data branch name"
    );
    if is_simple_valid_branch(branch) {
        return Ok(());
    }
    let full = format!("refs/heads/{branch}");
    query_within(
        code_checkout,
        &["check-ref-format", &full],
        false,
        Budget::PerQuery,
    )
    .with_context(|| format!("invalid data branch name {branch}"))?;
    Ok(())
}

pub(crate) fn check_root_tree_in(repo: &Path, tree: &str) -> Result<()> {
    let _ = check_root_tree_in_within(repo, tree, Budget::PerQuery)?;
    Ok(())
}

fn check_root_tree_in_within(repo: &Path, tree: &str, budget: Budget) -> Result<Option<String>> {
    let entries = query_within(repo, &["ls-tree", "-z", "--full-tree", tree], false, budget)?;
    ensure!(
        entries.is_empty() || entries.last() == Some(&0),
        "unterminated data tree"
    );
    let mut engram_tree_oid = None;
    for entry in entries
        .split(|byte| *byte == 0)
        .filter(|entry| !entry.is_empty())
    {
        let split = entry
            .iter()
            .position(|byte| *byte == b'\t')
            .context("invalid data tree")?;
        let header = std::str::from_utf8(&entry[..split])?
            .split(' ')
            .collect::<Vec<_>>();
        ensure!(
            header.len() == 3
                && header[0] == "040000"
                && header[1] == "tree"
                && &entry[split + 1..] == b".engram",
            "data commit contains an entry outside the .engram/ directory"
        );
        super::ledger::oid(header[2])?;
        ensure!(
            engram_tree_oid.is_none(),
            "data commit contains duplicate .engram/ tree entries"
        );
        engram_tree_oid = Some(header[2].to_owned());
    }
    Ok(engram_tree_oid)
}

fn query_within(root: &Path, args: &[&str], missing: bool, budget: Budget) -> Result<Vec<u8>> {
    let bound = budget.bound()?;
    if matches!(budget, Budget::ObservedUntil(_)) {
        git::query_observed(root, args, missing, None, bound)
    } else {
        git::query(root, args, missing, None, bound)
    }
}

fn filter_overrides_from_names<'a>(names: impl Iterator<Item = &'a str>) -> Vec<String> {
    let drivers = names
        .filter_map(|key| key.strip_prefix("filter.")?.rsplit_once('.'))
        .map(|(driver, _)| driver.to_owned())
        .collect::<std::collections::BTreeSet<_>>();
    let mut overrides = Vec::new();
    for driver in &drivers {
        for (key, value) in [
            ("clean", ""),
            ("smudge", ""),
            ("process", ""),
            ("required", "false"),
        ] {
            overrides.push("-c".to_owned());
            overrides.push(format!("filter.{driver}.{key}={value}"));
        }
    }
    overrides
}

/// Fast path for strictly ordinary ASCII Git branch names guaranteed valid by
/// `git-check-ref-format(1)`. Any unusual spelling falls back to Git itself.
fn is_simple_valid_branch(branch: &str) -> bool {
    if branch.is_empty()
        || branch.starts_with('/')
        || branch.ends_with('/')
        || branch.ends_with('.')
        || branch.contains("..")
        || branch.contains("//")
    {
        return false;
    }
    branch.split('/').all(|component| {
        !component.is_empty()
            && !component.starts_with('.')
            && !std::path::Path::new(component)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("lock"))
            && component
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
    })
}

fn git_path(root: &Path, flag: &str) -> Result<PathBuf> {
    git_path_within(root, flag, Budget::PerQuery)
}

fn git_path_within(root: &Path, flag: &str, budget: Budget) -> Result<PathBuf> {
    let [path] = git_paths_within(root, [flag], budget)?;
    Ok(path)
}

fn resolve_private_paths<const N: usize>(root: &Path, lines: [&str; N]) -> Result<[PathBuf; N]> {
    let mut resolved = Vec::with_capacity(N);
    for line in lines {
        let path = root.join(line);
        PrivateDirectory::open(&path)?;
        resolved.push(std::fs::canonicalize(path)?);
    }
    resolved
        .try_into()
        .map_err(|_| anyhow::anyhow!("ambiguous Git administration path"))
}

fn is_nonzero_git_query(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<git::QueryFailure>(),
            Some(git::QueryFailure::Nonzero { .. })
        )
    })
}

fn is_git_exit_code(error: &anyhow::Error, expected: i32) -> bool {
    error.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<git::QueryFailure>(),
            Some(git::QueryFailure::Nonzero { code: Some(code), .. }) if *code == expected
        )
    })
}

enum SparseConfig<'a> {
    Absent,
    Value(Option<&'a [u8]>),
}

fn parse_sparse_bool(value: &[u8]) -> Option<bool> {
    if value.is_empty()
        || value.eq_ignore_ascii_case(b"false")
        || value.eq_ignore_ascii_case(b"no")
        || value.eq_ignore_ascii_case(b"off")
        || value == b"0"
    {
        return Some(false);
    }
    if value.eq_ignore_ascii_case(b"true")
        || value.eq_ignore_ascii_case(b"yes")
        || value.eq_ignore_ascii_case(b"on")
        || value == b"1"
    {
        return Some(true);
    }
    // Fast-path only canonical non-zero decimal `i32` values without a leading
    // zero (which Git parses as octal via strtol) so malformed values such as
    // `08` or out-of-range integers defer to `git config --bool`.
    let text = std::str::from_utf8(value).ok()?;
    let digits = text.strip_prefix(['+', '-']).unwrap_or(text);
    if !digits.is_empty()
        && !digits.starts_with('0')
        && digits.bytes().all(|byte| byte.is_ascii_digit())
    {
        let parsed = text.parse::<i32>().ok()?;
        return Some(parsed != 0);
    }
    None
}

#[derive(Eq, PartialEq)]
enum ImmediateHead {
    Symbolic(String),
    Detached(Option<String>),
}

#[derive(Debug)]
struct NonUtf8SymbolicHead;

impl std::fmt::Display for NonUtf8SymbolicHead {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Git HEAD symbolic target must be UTF-8")
    }
}

impl std::error::Error for NonUtf8SymbolicHead {}

fn is_non_utf8_symbolic_head(error: &anyhow::Error) -> bool {
    error
        .chain()
        .any(<dyn std::error::Error + 'static>::is::<NonUtf8SymbolicHead>)
}

/// Validate a symlink-backed `HEAD` or intermediate symref target produced by
/// Git's `core.preferSymlinkRefs` option without dereferencing the symlink.
fn parse_symlink_head_target(target_path: &Path) -> Result<String> {
    let Some(target) = target_path.to_str() else {
        return Err(NonUtf8SymbolicHead.into());
    };
    ensure!(
        target.len() <= 4096
            && target.starts_with("refs/")
            && target != "refs/heads/.invalid"
            && !target.ends_with('.')
            && !target_path.is_absolute()
            && !target_path.has_root()
            && !target.bytes().any(|byte| byte <= 0x20 || byte == 0x7f)
            && target.split('/').all(|part| {
                !part.is_empty()
                    && !part.starts_with('.')
                    && !part.as_bytes().ends_with(b".lock")
                    && !part.contains("..")
                    && !part.contains("@{")
                    && !part.contains(['\\', '~', '^', ':', '?', '*', '['])
            }),
        "Git HEAD symlink must point to a relative refs/ reference"
    );
    Ok(target.to_owned())
}

/// Read the immediate (non-recursive) state of `HEAD`. Reading
/// `git_directory/HEAD` through `PrivateDirectory` uses link-safe handle checks
/// and a bounded read (`<= 4096 B`) on Git 2.31+ files-backend repositories
/// (and recognizes Git's `core.preferSymlinkRefs` relative `refs/` symlink form
/// via `read_link_contents` without dereferencing it) without spawning a
/// subprocess; reftable stub files (`refs/heads/.invalid`, Git 2.45+) fall back
/// to `symbolic-ref --no-recurse`.
fn read_immediate_head_within(
    checkout: &Path,
    git_directory: &Path,
    budget: Budget,
) -> Result<ImmediateHead> {
    check_budget_deadline(budget)?;
    let dir = PrivateDirectory::open(git_directory)?;
    match dir.dir().symlink_metadata(Path::new("HEAD")) {
        Ok(meta) if meta.file_type().is_symlink() => {
            let link_target = dir
                .dir()
                .read_link_contents(Path::new("HEAD"))
                .context("Git HEAD symlink could not be read")?;
            let target = parse_symlink_head_target(&link_target)?;
            return Ok(ImmediateHead::Symbolic(target));
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            anyhow::bail!("Git HEAD file is missing");
        }
        Err(error) => return Err(error.into()),
    }
    let raw = dir
        .read_bounded(Path::new("HEAD"), 4096)
        .context("Git HEAD must be an ordinary bounded file")?
        .context("Git HEAD file is missing")?;
    let Some(rest) = raw.strip_prefix(b"ref:") else {
        let detached = std::str::from_utf8(&raw)
            .ok()
            .map(|text| text.trim_end_matches(['\r', '\n']).to_owned());
        return Ok(ImmediateHead::Detached(detached));
    };
    let Ok(text) = std::str::from_utf8(rest) else {
        return Err(NonUtf8SymbolicHead.into());
    };
    let target = text
        .trim_start_matches([' ', '\t'])
        .trim_end_matches(['\r', '\n']);
    ensure!(
        !target.is_empty() && !target.contains(['\r', '\n', '\0']),
        "ambiguous Git HEAD symbolic target"
    );
    if target == "refs/heads/.invalid" {
        let bytes = query_within(
            checkout,
            &["symbolic-ref", "--no-recurse", "--quiet", "HEAD"],
            true,
            budget,
        )?;
        if bytes.is_empty() {
            return Ok(ImmediateHead::Detached(None));
        }
        let Ok(target_text) = std::str::from_utf8(&bytes) else {
            return Err(NonUtf8SymbolicHead.into());
        };
        let target = target_text
            .strip_suffix('\n')
            .context("unterminated Git symbolic ref")?;
        ensure!(
            !target.is_empty() && !target.contains(['\r', '\n', '\0']),
            "ambiguous Git symbolic ref"
        );
        return Ok(ImmediateHead::Symbolic(target.to_owned()));
    }
    Ok(ImmediateHead::Symbolic(target.to_owned()))
}

fn read_immediate_head_target_within(
    checkout: &Path,
    git_directory: &Path,
    budget: Budget,
) -> Result<Option<String>> {
    match read_immediate_head_within(checkout, git_directory, budget)? {
        ImmediateHead::Symbolic(target) => Ok(Some(target)),
        ImmediateHead::Detached(_) => Ok(None),
    }
}

fn ensure_attached_head_target_within(
    checkout: &Path,
    git_directory: &Path,
    reference: &str,
    budget: Budget,
) -> Result<()> {
    match read_immediate_head_target_within(checkout, git_directory, budget)?.as_deref() {
        Some(current) if current == reference => Ok(()),
        Some(current) => anyhow::bail!(
            "{}",
            branch_not_attached_message("selected branch changed", reference, Some(current))
        ),
        None => anyhow::bail!(
            "{}",
            branch_not_attached_message(
                "selected branch changed; data worktree HEAD is detached (symbolic-ref required)",
                reference,
                None,
            )
        ),
    }
}

fn effective_query_budget(budget: Budget) -> Budget {
    match budget {
        Budget::PerQuery => Budget::Until(crate::storage::operation_deadline::now() + QUERY_BOUND),
        other => other,
    }
}

fn check_budget_deadline(budget: Budget) -> Result<()> {
    let (Budget::Until(end) | Budget::ObservedUntil(end)) = budget else {
        return Ok(());
    };
    #[cfg(test)]
    if super::exchange::test_support::wall_clock_deadlines_disabled() {
        return Ok(());
    }
    let now = crate::storage::operation_deadline::now();
    #[cfg(test)]
    let now = now + budget_probe::skew();
    if end.saturating_duration_since(now).is_zero() {
        return Err(git::QueryFailure::Deadline.into());
    }
    Ok(())
}

/// Resolve a linked worktree `.git` or `commondir` target using native path
/// components without lexically discarding components before `..` and without
/// following symlinks along relative traversals.
fn resolve_linked_admin_target(base: &Path, target: &str) -> Result<PathBuf> {
    use std::path::Component;

    let target_path = Path::new(target);
    if target_path.is_absolute() {
        ensure!(
            !target_path
                .components()
                .any(|component| matches!(component, Component::ParentDir)),
            "data worktree administration changed since observation"
        );
        return Ok(target_path.to_path_buf());
    }
    ensure!(
        !target_path.has_root(),
        "data worktree administration changed since observation"
    );
    let mut current = base.to_path_buf();
    for component in target_path.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(part) => {
                current.push(part);
                let meta = std::fs::symlink_metadata(&current)
                    .context("data worktree administration changed since observation")?;
                ensure!(
                    !meta.file_type().is_symlink() && meta.is_dir(),
                    "data worktree administration changed since observation"
                );
            }
            Component::ParentDir => {
                ensure!(
                    current.pop(),
                    "data worktree administration changed since observation"
                );
                let meta = std::fs::symlink_metadata(&current)
                    .context("data worktree administration changed since observation")?;
                ensure!(
                    !meta.file_type().is_symlink() && meta.is_dir(),
                    "data worktree administration changed since observation"
                );
            }
            Component::Prefix(_) | Component::RootDir => {
                anyhow::bail!("data worktree administration changed since observation");
            }
        }
    }
    Ok(current)
}

/// Re-verify the linked worktree's `.git` gitfile and `commondir` pointer on
/// disk without spawning Git so administration drift during admission,
/// pre-write revalidation, or post-publication verification is refused.
fn verify_linked_administration_files(
    checkout: &Path,
    git_directory: &Path,
    common_directory: &Path,
    budget: Budget,
) -> Result<()> {
    check_budget_deadline(budget)?;
    let raw_gitfile = PrivateDirectory::open(checkout)?
        .read_bounded(Path::new(".git"), 4096)?
        .context("data worktree administration changed since observation")?;
    let gitfile_text = std::str::from_utf8(&raw_gitfile)
        .context("data worktree administration changed since observation")?;
    let gitdir_target = gitfile_text
        .strip_prefix("gitdir: ")
        .context("data worktree administration changed since observation")?
        .trim_end_matches(['\r', '\n']);
    ensure!(
        !gitdir_target.is_empty() && !gitdir_target.contains(['\r', '\n', '\0']),
        "data worktree administration changed since observation"
    );
    let resolved_git_path = resolve_linked_admin_target(checkout, gitdir_target)?;
    PrivateDirectory::open(&resolved_git_path)?;
    ensure!(
        std::fs::canonicalize(&resolved_git_path)? == git_directory,
        "data worktree administration changed since observation"
    );
    let raw_commondir = PrivateDirectory::open(git_directory)?
        .read_bounded(Path::new("commondir"), 4096)?
        .context("data worktree administration changed since observation")?;
    let commondir_target = std::str::from_utf8(&raw_commondir)
        .context("data worktree administration changed since observation")?
        .trim_end_matches(['\r', '\n']);
    ensure!(
        !commondir_target.is_empty() && !commondir_target.contains(['\r', '\n', '\0']),
        "data worktree administration changed since observation"
    );
    let resolved_common_path = resolve_linked_admin_target(git_directory, commondir_target)?;
    PrivateDirectory::open(&resolved_common_path)?;
    ensure!(
        std::fs::canonicalize(&resolved_common_path)? == common_directory,
        "data worktree administration changed since observation"
    );
    check_budget_deadline(budget)
}

/// Re-verify that the main code checkout's `.git` directory or separate-git-dir
/// gitfile still resolves to `code_git_dir` (with no `commondir` pointer)
/// without spawning Git.
fn verify_main_code_administration_file(
    code_checkout: &Path,
    code_git_dir: &Path,
    budget: Budget,
) -> Result<()> {
    check_budget_deadline(budget)?;
    let dot_git = code_checkout.join(".git");
    let meta = std::fs::symlink_metadata(&dot_git)
        .context("code worktree HEAD changed during observation")?;
    ensure!(
        !meta.file_type().is_symlink(),
        "code worktree HEAD changed during observation"
    );
    if meta.is_dir() {
        PrivateDirectory::open(&dot_git)?;
        ensure!(
            std::fs::canonicalize(&dot_git)? == code_git_dir,
            "code worktree HEAD changed during observation"
        );
    } else if meta.is_file() {
        let raw_gitfile = PrivateDirectory::open(code_checkout)?
            .read_bounded(Path::new(".git"), 4096)?
            .context("code worktree HEAD changed during observation")?;
        let gitfile_text = std::str::from_utf8(&raw_gitfile)
            .context("code worktree HEAD changed during observation")?;
        let gitdir_target = gitfile_text
            .strip_prefix("gitdir: ")
            .context("code worktree HEAD changed during observation")?
            .trim_end_matches(['\r', '\n']);
        ensure!(
            !gitdir_target.is_empty() && !gitdir_target.contains(['\r', '\n', '\0']),
            "code worktree HEAD changed during observation"
        );
        let resolved_git_path = resolve_linked_admin_target(code_checkout, gitdir_target)
            .context("code worktree HEAD changed during observation")?;
        PrivateDirectory::open(&resolved_git_path)?;
        ensure!(
            std::fs::canonicalize(&resolved_git_path)? == code_git_dir,
            "code worktree HEAD changed during observation"
        );
    } else {
        anyhow::bail!("code worktree HEAD changed during observation");
    }
    ensure!(
        matches!(
            std::fs::symlink_metadata(code_git_dir.join("commondir")),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound
        ),
        "code worktree HEAD changed during observation"
    );
    check_budget_deadline(budget)
}

fn is_reftable_repository(common_directory: &Path) -> bool {
    let Ok(root) = PrivateDirectory::open(common_directory) else {
        return false;
    };
    let Ok(refs) = root.child(Path::new("refs")) else {
        return false;
    };
    refs.dir()
        .symlink_metadata(Path::new("heads"))
        .is_ok_and(|meta| !meta.file_type().is_symlink() && meta.is_file())
}

/// Snapshot both reftable stack manifests (`tables.list`) on disk without
/// spawning Git so a multi-query reftable observation (`symbolic-ref --no-recurse`
/// plus `for-each-ref` / `show-ref --exists`) can detect any ref update across
/// the worktree or shared ref stacks without running a trailing Git query.
type ReftableManifest = (Vec<u8>, Vec<u8>);

fn read_reftable_tables_list(
    git_directory: &Path,
    common_directory: &Path,
    budget: Budget,
) -> Result<Option<ReftableManifest>> {
    if !is_reftable_repository(common_directory) {
        return Ok(None);
    }
    check_budget_deadline(budget)?;
    let git_tables = PrivateDirectory::open(&git_directory.join("reftable"))?
        .read_bounded(Path::new("tables.list"), 65_536)?
        .context("reftable tables.list is missing in worktree git directory")?;
    let common_tables = PrivateDirectory::open(&common_directory.join("reftable"))?
        .read_bounded(Path::new("tables.list"), 65_536)?
        .context("reftable tables.list is missing in common git directory")?;
    check_budget_deadline(budget)?;
    Ok(Some((git_tables, common_tables)))
}

enum OpenedLooseRef {
    Missing,
    RegularFile {
        parent: PrivateDirectory,
        leaf: String,
    },
    Symlink {
        parent: PrivateDirectory,
        leaf: String,
    },
}

fn open_loose_ref_exact_case(
    common_directory: &Path,
    reference: &str,
    allow_leaf_symlink: bool,
    budget: Budget,
) -> Result<OpenedLooseRef> {
    let budget = effective_query_budget(budget);
    let parts: Vec<&str> = reference.split('/').collect();
    for part in &parts {
        ensure!(
            !part.is_empty()
                && !matches!(*part, "." | "..")
                && !part.contains(['\\', '\0', '\r', '\n']),
            "ambiguous Git reference path {reference}"
        );
    }
    let mut current = PrivateDirectory::open(common_directory)?;
    let last_index = parts.len() - 1;
    for (index, part) in parts.iter().enumerate() {
        check_budget_deadline(budget)?;
        let part_path = Path::new(part);
        let meta = match current.dir().symlink_metadata(part_path) {
            Ok(meta) => meta,
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                return Ok(OpenedLooseRef::Missing);
            }
            Err(error) => return Err(error.into()),
        };
        let is_symlink = meta.file_type().is_symlink();
        if is_symlink && (index < last_index || !allow_leaf_symlink) {
            anyhow::bail!("loose Git reference {reference} must not be a symbolic link");
        }
        let expected_name = std::ffi::OsStr::new(part);
        let mut exact_match = false;
        for (scanned, entry) in current.dir().entries()?.enumerate() {
            if scanned.trailing_zeros() >= 8 {
                check_budget_deadline(budget)?;
            }
            if entry?.file_name() == expected_name {
                exact_match = true;
                break;
            }
        }
        check_budget_deadline(budget)?;
        ensure!(
            exact_match,
            "reference {reference} resolved differently from its exact canonical ref name"
        );
        if index == last_index {
            return Ok(if is_symlink {
                OpenedLooseRef::Symlink {
                    parent: current,
                    leaf: (*part).to_owned(),
                }
            } else if meta.is_file() {
                OpenedLooseRef::RegularFile {
                    parent: current,
                    leaf: (*part).to_owned(),
                }
            } else {
                OpenedLooseRef::Missing
            });
        }
        if !meta.is_dir() {
            return Ok(OpenedLooseRef::Missing);
        }
        current = match current.child(part_path) {
            Ok(child) => child,
            Err(error)
                if error.chain().any(|cause| {
                    cause.downcast_ref::<std::io::Error>().is_some_and(|io| {
                        matches!(
                            io.kind(),
                            std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                        )
                    })
                }) =>
            {
                return Ok(OpenedLooseRef::Missing);
            }
            Err(error) => return Err(error),
        };
    }
    Ok(OpenedLooseRef::Missing)
}

/// Reject any loose ref whose filesystem entry resolves via a case-folded alias
/// on case-insensitive filesystems (for example `refs/engram/data/ENGRAM-DATA`
/// matching `refs/engram/data/engram-data`).
pub(crate) fn verify_exact_case_loose_ref(common_directory: &Path, reference: &str) -> Result<()> {
    let _ = check_loose_ref_exact_case(common_directory, reference, Budget::PerQuery)?;
    Ok(())
}

/// Check the on-disk loose reference file for `reference` without spawning Git
/// (walking retained no-follow directory handles and verifying each stored
/// directory entry while respecting `budget`). Returns `Ok(true)` if an
/// exact-case regular loose ref file exists, `Ok(false)` when absent or on a
/// reftable repository (where `<common>/refs/heads` is a compatibility stub
/// file), and refuses symlinks or ASCII/non-ASCII case aliases even when an
/// exact-case packed ref exists (covering casefolded Linux ext4/CIFS/drvfs
/// alongside Windows NTFS and macOS APFS).
fn check_loose_ref_exact_case(
    common_directory: &Path,
    reference: &str,
    budget: Budget,
) -> Result<bool> {
    Ok(matches!(
        open_loose_ref_exact_case(common_directory, reference, false, budget)?,
        OpenedLooseRef::RegularFile { .. }
    ))
}

#[derive(Eq, PartialEq)]
struct PackedRefsStamp {
    dev: u64,
    ino: u64,
    len: u64,
    modified: Option<cap_std::time::SystemTime>,
    created: Option<cap_std::time::SystemTime>,
}

impl PackedRefsStamp {
    fn from_cap_metadata(meta: &cap_std::fs::Metadata) -> Self {
        use cap_fs_ext::MetadataExt as _;

        Self {
            dev: meta.dev(),
            ino: meta.ino(),
            len: meta.len(),
            modified: meta.modified().ok(),
            created: meta.created().ok(),
        }
    }
}

fn packed_refs_stamp_at_path(
    common_directory: &Path,
    budget: Budget,
) -> Result<Option<PackedRefsStamp>> {
    let budget = effective_query_budget(budget);
    check_budget_deadline(budget)?;
    let dir = PrivateDirectory::open(common_directory)?;
    let name = Path::new("packed-refs");
    match dir.dir().symlink_metadata(name) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
        Ok(meta) => ensure!(
            !meta.file_type().is_symlink() && meta.is_file(),
            "Git packed-refs must be an ordinary file"
        ),
    }
    let file = match dir.open_file(name, false, false) {
        Ok(file) => file,
        Err(error)
            if error.chain().any(|cause| {
                cause
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound)
            }) =>
        {
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    let cap_file = cap_std::fs::File::from_std(file);
    let meta = cap_file.metadata()?;
    ensure!(meta.is_file(), "Git packed-refs must be an ordinary file");
    Ok(Some(PackedRefsStamp::from_cap_metadata(&meta)))
}

/// Look up an exact ref entry in `<common_directory>/packed-refs` without
/// spawning Git (no hashing; O(1) bounded streaming read via `PrivateDirectory`
/// so arbitrarily large `packed-refs` files verify cleanly within `budget`),
/// returning both the matched OID and the scanned file's handle-derived
/// volume/file identity stamp.
fn lookup_packed_ref_with_stamp(
    common_directory: &Path,
    reference: &str,
    budget: Budget,
) -> Result<(Option<String>, Option<PackedRefsStamp>)> {
    use std::io::Read as _;

    let budget = effective_query_budget(budget);
    check_budget_deadline(budget)?;
    let dir = PrivateDirectory::open(common_directory)?;
    let name = Path::new("packed-refs");
    match dir.dir().symlink_metadata(name) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok((None, None)),
        Err(error) => return Err(error.into()),
        Ok(meta) => ensure!(
            !meta.file_type().is_symlink() && meta.is_file(),
            "Git packed-refs must be an ordinary file"
        ),
    }
    let file = match dir.open_file(name, false, false) {
        Ok(file) => file,
        Err(error)
            if error.chain().any(|cause| {
                cause
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound)
            }) =>
        {
            return Ok((None, None));
        }
        Err(error) => return Err(error),
    };
    let mut cap_file = cap_std::fs::File::from_std(file);
    let meta = cap_file.metadata()?;
    ensure!(meta.is_file(), "Git packed-refs must be an ordinary file");
    let stamp = Some(PackedRefsStamp::from_cap_metadata(&meta));
    let target = reference.as_bytes();
    let max_line_bytes = target.len().saturating_add(128).max(4096);
    let mut chunk = [0u8; 16_384];
    let mut line = Vec::with_capacity(256);
    let mut skip_long_line = false;
    loop {
        check_budget_deadline(budget)?;
        let read = cap_file.read(&mut chunk)?;
        if read == 0 {
            break;
        }
        for &byte in &chunk[..read] {
            if byte == b'\n' {
                if !skip_long_line && let Some(oid) = parse_packed_ref_line(&line, target)? {
                    return Ok((Some(oid), stamp));
                }
                line.clear();
                skip_long_line = false;
            } else if !skip_long_line {
                if line.len() < max_line_bytes {
                    line.push(byte);
                } else {
                    line.clear();
                    skip_long_line = true;
                }
            }
        }
    }
    if !skip_long_line
        && !line.is_empty()
        && let Some(oid) = parse_packed_ref_line(&line, target)?
    {
        return Ok((Some(oid), stamp));
    }
    check_budget_deadline(budget)?;
    Ok((None, stamp))
}

/// Linearizably verify on a files-backend repository that `reference` has no
/// shadowing loose ref and its packed entry equals `expected` (`Some(oid)` or
/// `None`), enforcing loose-over-packed precedence AFTER the final packed scan
/// and verifying that `<common_directory>/packed-refs` still matches the
/// scanned file stamp.
fn verify_packed_ref_matches(
    common_directory: &Path,
    reference: &str,
    expected: Option<&str>,
    budget: Budget,
) -> Result<bool> {
    let budget = effective_query_budget(budget);
    let (oid_before, stamp_before) =
        lookup_packed_ref_with_stamp(common_directory, reference, budget)?;
    if oid_before.as_deref() != expected {
        return Ok(false);
    }
    #[cfg(test)]
    packed_lookup_probe::after_lookup();
    if check_loose_ref_exact_case(common_directory, reference, budget)? {
        return Ok(false);
    }
    let (oid_after, stamp_after) =
        lookup_packed_ref_with_stamp(common_directory, reference, budget)?;
    if oid_after.as_deref() != expected || stamp_after != stamp_before {
        return Ok(false);
    }
    if check_loose_ref_exact_case(common_directory, reference, budget)? {
        return Ok(false);
    }
    Ok(packed_refs_stamp_at_path(common_directory, budget)? == stamp_after)
}

fn parse_packed_ref_line(raw_line: &[u8], target: &[u8]) -> Result<Option<String>> {
    let line = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
    if line.is_empty() || line[0] == b'#' || line[0] == b'^' {
        return Ok(None);
    }
    if let Some(space) = line.iter().position(|byte| *byte == b' ') {
        let (oid_bytes, rest) = line.split_at(space);
        if &rest[1..] == target {
            let oid =
                std::str::from_utf8(oid_bytes).context("Git packed-refs OID must be UTF-8")?;
            super::ledger::oid(oid)?;
            return Ok(Some(oid.to_owned()));
        }
    }
    Ok(None)
}

fn loose_ref_matches_commit(
    common_directory: &Path,
    reference: &str,
    expected_oid: &str,
    budget: Budget,
) -> Result<bool> {
    let OpenedLooseRef::RegularFile { parent, leaf } =
        open_loose_ref_exact_case(common_directory, reference, false, budget)?
    else {
        return Ok(false);
    };
    let Some(raw) = parent.read_bounded(Path::new(&leaf), 4096)? else {
        return Ok(false);
    };
    Ok(std::str::from_utf8(&raw)
        .ok()
        .map(|text| text.trim_end_matches(['\r', '\n']))
        == Some(expected_oid))
}

/// Verify on a files-backend repository that `reference` resolves directly to
/// `expected_oid` either as an exact-case loose ref or as a packed-only ref
/// without a shadowing loose ref (enforcing loose-over-packed precedence and
/// ruling out a concurrent loose-to-packed transition), without spawning Git.
fn files_ref_matches_commit(
    common_directory: &Path,
    reference: &str,
    expected_oid: &str,
    budget: Budget,
) -> Result<bool> {
    if is_reftable_repository(common_directory) {
        return Ok(false);
    }
    match open_loose_ref_exact_case(common_directory, reference, false, budget)? {
        OpenedLooseRef::RegularFile { parent, leaf } => {
            let Some(raw) = parent.read_bounded(Path::new(&leaf), 4096)? else {
                return Ok(false);
            };
            Ok(std::str::from_utf8(&raw)
                .ok()
                .map(|text| text.trim_end_matches(['\r', '\n']))
                == Some(expected_oid))
        }
        OpenedLooseRef::Missing => {
            verify_packed_ref_matches(common_directory, reference, Some(expected_oid), budget)
        }
        OpenedLooseRef::Symlink { .. } => {
            unreachable!("symlinks are refused when allow_leaf_symlink is false")
        }
    }
}

fn read_loose_symref_target(
    common_directory: &Path,
    reference: &str,
    budget: Budget,
) -> Result<Option<String>> {
    let (parent, leaf) = match open_loose_ref_exact_case(common_directory, reference, true, budget)?
    {
        OpenedLooseRef::Missing => return Ok(None),
        OpenedLooseRef::Symlink { parent, leaf } => {
            let link_target = parent
                .dir()
                .read_link_contents(Path::new(&leaf))
                .context("Git symbolic reference symlink could not be read")?;
            return Ok(Some(parse_symlink_head_target(&link_target)?));
        }
        OpenedLooseRef::RegularFile { parent, leaf } => (parent, leaf),
    };
    let Some(raw) = parent.read_bounded(Path::new(&leaf), 4096)? else {
        return Ok(None);
    };
    let Some(rest) = raw.strip_prefix(b"ref:") else {
        return Ok(None);
    };
    let Ok(text) = std::str::from_utf8(rest) else {
        return Ok(None);
    };
    let target = text
        .trim_start_matches([' ', '\t'])
        .trim_end_matches(['\r', '\n']);
    if target.is_empty() || target.contains(['\r', '\n', '\0']) {
        return Ok(None);
    }
    Ok(Some(target.to_owned()))
}

/// Verify on a files-backend repository that `HEAD` still equals
/// `expected_immediate` and that every intermediate symbolic link in the chain
/// still leads directly to `terminal_ref` (within Git's recursion bound).
fn verify_files_symref_chain_reaches(
    checkout: &Path,
    git_directory: &Path,
    common_directory: &Path,
    expected_immediate: &ImmediateHead,
    terminal_ref: &str,
    budget: Budget,
) -> Result<bool> {
    if read_immediate_head_within(checkout, git_directory, budget)? != *expected_immediate {
        return Ok(false);
    }
    let ImmediateHead::Symbolic(first_target) = expected_immediate else {
        return Ok(false);
    };
    let mut current = first_target.clone();
    for _ in 0..16 {
        check_budget_deadline(budget)?;
        if current == terminal_ref {
            return Ok(
                read_immediate_head_within(checkout, git_directory, budget)? == *expected_immediate
            );
        }
        let Some(next) = read_loose_symref_target(common_directory, &current, budget)? else {
            return Ok(false);
        };
        current = next;
    }
    Ok(false)
}

#[derive(Clone, Copy)]
enum HeadAttachment<'a> {
    Immediate {
        git_directory: &'a Path,
        reftable_before: Option<&'a ReftableManifest>,
    },
    Resolved {
        git_directory: &'a Path,
        expected_immediate: &'a ImmediateHead,
        reftable_before: Option<&'a ReftableManifest>,
    },
}

enum DirectCommitResolution {
    Attached(String),
    Unborn,
    HeadDetachedOrMoved(String),
}

struct ResolvedDirectCommit {
    oid: String,
    head_attached: bool,
}

fn resolve_direct_commit_ref_within(
    root: &Path,
    common_directory: &Path,
    reference: &str,
    attachment: HeadAttachment<'_>,
    budget: Budget,
) -> Result<DirectCommitResolution> {
    resolve_direct_commit_ref_impl(root, common_directory, reference, attachment, true, budget)
}

fn resolve_direct_commit_ref_impl(
    root: &Path,
    common_directory: &Path,
    reference: &str,
    attachment: HeadAttachment<'_>,
    allow_reftable_retry: bool,
    budget: Budget,
) -> Result<DirectCommitResolution> {
    let bytes = query_within(
        root,
        &[
            "for-each-ref",
            "--format=%(HEAD)%00%(refname)%00%(objecttype)%00%(objectname)%00%(symref)",
            "--",
            reference,
        ],
        false,
        budget,
    )?;
    let mut resolved = None;
    if !bytes.is_empty() {
        let content = bytes
            .strip_suffix(b"\n")
            .context("unterminated Git reference inventory")?;
        for line in content.split(|&byte| byte == b'\n') {
            let mut fields = line.split(|&byte| byte == b'\0');
            let (
                Some(head_marker),
                Some(refname),
                Some(object_type),
                Some(object_name),
                Some(symref),
                None,
            ) = (
                fields.next(),
                fields.next(),
                fields.next(),
                fields.next(),
                fields.next(),
                fields.next(),
            )
            else {
                anyhow::bail!("malformed Git reference record");
            };
            if refname != reference.as_bytes() {
                continue;
            }
            let head_marker = std::str::from_utf8(head_marker)?;
            let object_type = std::str::from_utf8(object_type)?;
            let object_name = std::str::from_utf8(object_name)?;
            let symref = std::str::from_utf8(symref)?;
            ensure!(
                matches!(head_marker, "*" | " "),
                "malformed Git reference HEAD marker"
            );
            ensure!(
                symref.is_empty(),
                "selected branch must point directly to a commit, not a symbolic reference"
            );
            ensure!(
                object_type == "commit",
                "selected branch must point directly to a commit, not {object_type}"
            );
            super::ledger::oid(object_name)?;
            ensure!(
                resolved
                    .replace(ResolvedDirectCommit {
                        oid: object_name.to_owned(),
                        head_attached: head_marker == "*",
                    })
                    .is_none(),
                "duplicate Git reference record for {reference}"
            );
        }
    }
    // Check on-disk loose-ref existence and exact stored spelling without
    // spawning Git (fixed Git process count; one directory scan per component);
    // for the selected data branch (`HeadAttachment::Immediate`), this catches
    // both ASCII/non-ASCII case aliases alongside packed refs and corrupt/empty
    // loose refs without letting unrelated broken byte-prefix siblings block
    // admission. For the user's code checkout (`HeadAttachment::Resolved`),
    // a case-mismatched parent directory on a case-insensitive filesystem falls
    // back to Git's own `for-each-ref` / `show-ref` resolution.
    let strict_exact_case = matches!(attachment, HeadAttachment::Immediate { .. });
    let loose_exists = if strict_exact_case {
        Some(check_loose_ref_exact_case(
            common_directory,
            reference,
            budget,
        )?)
    } else {
        check_loose_ref_exact_case(common_directory, reference, budget).ok()
    };
    if let Some(resolved) = resolved {
        let Some(loose_exists) = loose_exists else {
            return resolve_case_folded_code_ref_within(
                root,
                common_directory,
                reference,
                attachment,
                budget,
            );
        };
        let files_state_matches = files_fallback_matches_commit(
            common_directory,
            reference,
            loose_exists,
            &resolved.oid,
            budget,
        )?;
        let immediate_ok = match attachment {
            HeadAttachment::Immediate {
                git_directory,
                reftable_before: Some(before),
            } => {
                if read_reftable_tables_list(git_directory, common_directory, budget)?.as_ref()
                    == Some(before)
                {
                    true
                } else if allow_reftable_retry {
                    let fresh_before =
                        read_reftable_tables_list(git_directory, common_directory, budget)?;
                    if fresh_before.is_none()
                        || read_immediate_head_target_within(root, git_directory, budget)?
                            .as_deref()
                            != Some(reference)
                    {
                        return Ok(DirectCommitResolution::HeadDetachedOrMoved(resolved.oid));
                    }
                    return resolve_direct_commit_ref_impl(
                        root,
                        common_directory,
                        reference,
                        HeadAttachment::Immediate {
                            git_directory,
                            reftable_before: fresh_before.as_ref(),
                        },
                        false,
                        budget,
                    );
                } else {
                    false
                }
            }
            HeadAttachment::Resolved {
                git_directory,
                expected_immediate,
                reftable_before: Some(before),
            } => {
                if read_reftable_tables_list(git_directory, common_directory, budget)?.as_ref()
                    == Some(before)
                {
                    true
                } else if allow_reftable_retry {
                    let fresh_before =
                        read_reftable_tables_list(git_directory, common_directory, budget)?;
                    if fresh_before.is_none()
                        || read_immediate_head_within(root, git_directory, budget)?
                            != *expected_immediate
                        || query_within(root, &["symbolic-ref", "--quiet", "HEAD"], true, budget)?
                            != format!("{reference}\n").as_bytes()
                    {
                        return Ok(DirectCommitResolution::HeadDetachedOrMoved(resolved.oid));
                    }
                    return resolve_direct_commit_ref_impl(
                        root,
                        common_directory,
                        reference,
                        HeadAttachment::Resolved {
                            git_directory,
                            expected_immediate,
                            reftable_before: fresh_before.as_ref(),
                        },
                        false,
                        budget,
                    );
                } else {
                    false
                }
            }
            HeadAttachment::Immediate {
                git_directory,
                reftable_before: None,
            } => {
                read_immediate_head_target_within(root, git_directory, budget)?.as_deref()
                    == Some(reference)
            }
            HeadAttachment::Resolved {
                git_directory,
                expected_immediate,
                reftable_before: None,
            } => verify_files_symref_chain_reaches(
                root,
                git_directory,
                common_directory,
                expected_immediate,
                reference,
                budget,
            )?,
        };
        if !resolved.head_attached || !immediate_ok || !files_state_matches {
            return Ok(DirectCommitResolution::HeadDetachedOrMoved(resolved.oid));
        }
        return Ok(DirectCommitResolution::Attached(resolved.oid));
    }
    ensure!(
        !loose_exists.unwrap_or(false),
        "selected branch reference {reference} is corrupt, dangling, or unreadable"
    );
    if let HeadAttachment::Immediate {
        git_directory,
        reftable_before,
    } = attachment
    {
        ensure!(
            query_within(root, &["symbolic-ref", "--quiet", "HEAD"], false, budget)?
                == format!("{reference}\n").as_bytes(),
            "selected branch must be a direct branch reference, not a symbolic reference"
        );
        if reftable_before.is_none() {
            ensure!(
                read_immediate_head_target_within(root, git_directory, budget)?.as_deref()
                    == Some(reference),
                "{}",
                branch_not_attached_message("selected branch changed", reference, None)
            );
        }
    }
    // Confirm genuine absence as the final Git query, then recheck on-disk
    // loose-ref state and HEAD attachment (or reftable `tables.list` manifest)
    // so a concurrent dangling symref, branch commit, or HEAD switch cannot be
    // certified as unborn. Reftable repositories (Git 2.45+) use
    // `show-ref --exists` (Git 2.43+, exit 2 = absent, exit 0 = populated or
    // dangling symref); files-backend repositories (Git 2.31+) use
    // `show-ref --verify --quiet` plus an immediate post-check via
    // `check_loose_ref_exact_case`.
    if is_reftable_repository(common_directory) {
        match query_within(
            root,
            &["show-ref", "--exists", "--", reference],
            false,
            budget,
        ) {
            Ok(_) if !strict_exact_case && loose_exists.is_none() => {
                return resolve_case_folded_code_ref_within(
                    root,
                    common_directory,
                    reference,
                    attachment,
                    budget,
                );
            }
            Ok(_) => {
                anyhow::bail!(
                    "reference {reference} resolved differently from its exact canonical ref name or HEAD changed since observation"
                );
            }
            Err(error) if is_git_exit_code(&error, 2) => {}
            Err(error) => return Err(error),
        }
    } else {
        match query_within(
            root,
            &["show-ref", "--verify", "--quiet", "--", reference],
            false,
            budget,
        ) {
            Ok(_) if !strict_exact_case && loose_exists.is_none() => {
                return resolve_case_folded_code_ref_within(
                    root,
                    common_directory,
                    reference,
                    attachment,
                    budget,
                );
            }
            Ok(_) => {
                anyhow::bail!(
                    "reference {reference} resolved differently from its exact canonical ref name or HEAD changed since observation"
                );
            }
            Err(error) if is_git_exit_code(&error, 1) => {}
            Err(error) => return Err(error),
        }
        if strict_exact_case || loose_exists.is_some() {
            verify_files_fallback_unborn(common_directory, reference, budget)?;
        } else {
            ensure!(
                lookup_packed_ref_with_stamp(common_directory, reference, budget)?
                    .0
                    .is_none(),
                "HEAD changed since observation; selected branch reference {reference} appeared"
            );
        }
    }
    verify_unborn_head_attachment_within(
        root,
        common_directory,
        reference,
        attachment,
        strict_exact_case,
        loose_exists,
        allow_reftable_retry,
        budget,
    )?;
    Ok(DirectCommitResolution::Unborn)
}

#[allow(clippy::too_many_arguments)]
fn verify_unborn_head_attachment_within(
    root: &Path,
    common_directory: &Path,
    reference: &str,
    attachment: HeadAttachment<'_>,
    strict_exact_case: bool,
    loose_exists: Option<bool>,
    allow_reftable_retry: bool,
    budget: Budget,
) -> Result<()> {
    match attachment {
        HeadAttachment::Immediate {
            git_directory,
            reftable_before: Some(before),
        } => {
            if read_reftable_tables_list(git_directory, common_directory, budget)?.as_ref()
                != Some(before)
            {
                ensure!(
                    allow_reftable_retry,
                    "{}",
                    branch_not_attached_message("HEAD changed since observation", reference, None)
                );
                let fresh_before =
                    read_reftable_tables_list(git_directory, common_directory, budget)?;
                ensure!(
                    fresh_before.is_some()
                        && read_immediate_head_target_within(root, git_directory, budget)?
                            .as_deref()
                            == Some(reference),
                    "{}",
                    branch_not_attached_message("HEAD changed since observation", reference, None)
                );
                ensure!(
                    query_within(root, &["symbolic-ref", "--quiet", "HEAD"], false, budget)?
                        == format!("{reference}\n").as_bytes(),
                    "selected branch must be a direct branch reference, not a symbolic reference"
                );
                let still_absent = match query_within(
                    root,
                    &["show-ref", "--exists", "--", reference],
                    false,
                    budget,
                ) {
                    Ok(_) => false,
                    Err(error) if is_git_exit_code(&error, 2) => true,
                    Err(error) => return Err(error),
                };
                ensure!(
                    still_absent,
                    "HEAD changed since observation; selected branch reference {reference} appeared"
                );
                ensure!(
                    read_reftable_tables_list(git_directory, common_directory, budget)?.as_ref()
                        == fresh_before.as_ref(),
                    "{}",
                    branch_not_attached_message("HEAD changed since observation", reference, None)
                );
            }
        }
        HeadAttachment::Immediate {
            git_directory,
            reftable_before: None,
        } => {
            ensure!(
                read_immediate_head_target_within(root, git_directory, budget)?.as_deref()
                    == Some(reference),
                "{}",
                branch_not_attached_message("HEAD changed since observation", reference, None)
            );
        }
        HeadAttachment::Resolved {
            git_directory,
            expected_immediate,
            reftable_before,
        } => {
            if let Some(before) = reftable_before {
                if read_reftable_tables_list(git_directory, common_directory, budget)?.as_ref()
                    != Some(before)
                {
                    ensure!(
                        allow_reftable_retry,
                        "code worktree HEAD changed during observation"
                    );
                    let fresh_before =
                        read_reftable_tables_list(git_directory, common_directory, budget)?;
                    ensure!(
                        fresh_before.is_some()
                            && read_immediate_head_within(root, git_directory, budget)?
                                == *expected_immediate
                            && query_within(
                                root,
                                &["symbolic-ref", "--quiet", "HEAD"],
                                true,
                                budget
                            )? == format!("{reference}\n").as_bytes(),
                        "code worktree HEAD changed during observation"
                    );
                    let still_absent = match query_within(
                        root,
                        &["show-ref", "--exists", "--", reference],
                        false,
                        budget,
                    ) {
                        Ok(_) => false,
                        Err(error) if is_git_exit_code(&error, 2) => true,
                        Err(error) => return Err(error),
                    };
                    ensure!(
                        still_absent
                            && read_reftable_tables_list(git_directory, common_directory, budget)?
                                .as_ref()
                                == fresh_before.as_ref(),
                        "code worktree HEAD changed during observation"
                    );
                }
            } else {
                ensure!(
                    verify_files_symref_chain_reaches(
                        root,
                        git_directory,
                        common_directory,
                        expected_immediate,
                        reference,
                        budget,
                    )?,
                    "code worktree HEAD changed during observation"
                );
                if let ImmediateHead::Symbolic(immediate_target) = expected_immediate
                    && immediate_target != reference
                {
                    if strict_exact_case || loose_exists.is_some() {
                        verify_files_fallback_unborn(common_directory, reference, budget)?;
                    } else {
                        ensure!(
                            lookup_packed_ref_with_stamp(common_directory, reference, budget)?
                                .0
                                .is_none(),
                            "HEAD changed since observation; selected branch reference {reference} appeared"
                        );
                    }
                    ensure!(
                        verify_files_symref_chain_reaches(
                            root,
                            git_directory,
                            common_directory,
                            expected_immediate,
                            reference,
                            budget,
                        )?,
                        "code worktree HEAD changed during observation"
                    );
                }
            }
        }
    }
    Ok(())
}

fn files_fallback_matches_commit(
    common_directory: &Path,
    reference: &str,
    loose_exists: bool,
    expected_oid: &str,
    budget: Budget,
) -> Result<bool> {
    if is_reftable_repository(common_directory) {
        return Ok(true);
    }
    if loose_exists {
        return loose_ref_matches_commit(common_directory, reference, expected_oid, budget);
    }
    verify_packed_ref_matches(common_directory, reference, Some(expected_oid), budget)
}

fn verify_files_fallback_unborn(
    common_directory: &Path,
    reference: &str,
    budget: Budget,
) -> Result<()> {
    ensure!(
        !check_loose_ref_exact_case(common_directory, reference, budget)?,
        "selected branch reference {reference} is corrupt, dangling, or unreadable"
    );
    ensure!(
        verify_packed_ref_matches(common_directory, reference, None, budget)?,
        "HEAD changed since observation; selected branch reference {reference} appeared"
    );
    Ok(())
}

/// Resolve a user code branch whose loose file or parent directory differs in
/// case on a case-insensitive filesystem (e.g. `refs/heads/Feature/b` for
/// `HEAD -> refs/heads/feature/b`) directly through Git while keeping strict
/// exact-case enforcement for the selected data branch.
fn resolve_case_folded_code_ref_within(
    root: &Path,
    common_directory: &Path,
    reference: &str,
    attachment: HeadAttachment<'_>,
    budget: Budget,
) -> Result<DirectCommitResolution> {
    let mut active_reftable: Option<ReftableManifest> = None;
    for attempt in 0..2 {
        let oid_bytes = query_within(
            root,
            &["rev-parse", "--verify", "--quiet", reference],
            false,
            budget,
        )?;
        let commit_bytes = query_within(
            root,
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("{reference}^{{commit}}"),
            ],
            false,
            budget,
        )?;
        let raw_oid = oid_line(&oid_bytes)?;
        let commit_oid = oid_line(&commit_bytes)?;
        ensure!(
            raw_oid == commit_oid,
            "code HEAD must point directly to a commit"
        );
        match attachment {
            HeadAttachment::Resolved {
                git_directory,
                expected_immediate,
                reftable_before: Some(before),
            } => {
                let expected_manifest = active_reftable.as_ref().unwrap_or(before);
                if read_reftable_tables_list(git_directory, common_directory, budget)?.as_ref()
                    == Some(expected_manifest)
                {
                    return Ok(DirectCommitResolution::Attached(commit_oid));
                }
                ensure!(
                    attempt == 0,
                    "code worktree HEAD changed during observation"
                );
                let fresh_before =
                    read_reftable_tables_list(git_directory, common_directory, budget)?;
                ensure!(
                    fresh_before.is_some()
                        && read_immediate_head_within(root, git_directory, budget)?
                            == *expected_immediate
                        && query_within(root, &["symbolic-ref", "--quiet", "HEAD"], true, budget)?
                            == format!("{reference}\n").as_bytes(),
                    "code worktree HEAD changed during observation"
                );
                active_reftable = fresh_before;
            }
            HeadAttachment::Resolved {
                git_directory,
                expected_immediate,
                reftable_before: None,
            } => {
                ensure!(
                    verify_files_symref_chain_reaches(
                        root,
                        git_directory,
                        common_directory,
                        expected_immediate,
                        reference,
                        budget,
                    )?,
                    "code worktree HEAD changed during observation"
                );
                return Ok(DirectCommitResolution::Attached(commit_oid));
            }
            HeadAttachment::Immediate { .. } => {
                return Ok(DirectCommitResolution::Attached(commit_oid));
            }
        }
    }
    anyhow::bail!("code worktree HEAD changed during observation")
}

fn read_exact_root_head_oid_within(root: &Path, budget: Budget) -> Result<Option<String>> {
    let show_ref = match query_within(root, &["show-ref", "--head", "--", "HEAD"], false, budget) {
        Ok(bytes) => bytes,
        Err(error) if is_git_exit_code(&error, 1) => Vec::new(),
        Err(error) => return Err(error),
    };
    ensure!(
        show_ref.is_empty() || show_ref.ends_with(b"\n"),
        "unterminated Git show-ref output"
    );
    let mut head_oid: Option<String> = None;
    for line in show_ref.split(|&byte| byte == b'\n') {
        if line.is_empty() {
            continue;
        }
        let Some(space) = line.iter().position(|&byte| byte == b' ') else {
            anyhow::bail!("malformed Git show-ref record");
        };
        if &line[space + 1..] == b"HEAD" {
            let oid = std::str::from_utf8(&line[..space]).context("Git HEAD OID must be UTF-8")?;
            super::ledger::oid(oid)?;
            ensure!(
                head_oid.replace(oid.to_owned()).is_none(),
                "duplicate Git HEAD record"
            );
        }
    }
    Ok(head_oid)
}

/// Resolve a user code checkout whose symbolic `HEAD` target (direct,
/// indirect, or reftable-backed) uses valid non-UTF-8 bytes without decoding
/// the branch name as UTF-8. On reftable repositories, brackets the lookup
/// with `tables.list` snapshots (at most one fresh retry on concurrent drift)
/// and returns the manifest that actually confirmed the observed OID/absence.
/// On files-backend repositories, re-reads both the exact root `HEAD` OID (or
/// absence) and symbolic target after the commit type check so a concurrent
/// tip update on the same branch cannot be certified as stale.
fn resolve_non_utf8_code_head_within(
    root: &Path,
    git_directory: &Path,
    common_directory: &Path,
    budget: Budget,
) -> Result<(Option<String>, Option<ReftableManifest>)> {
    for attempt in 0..2 {
        let reftable_before = read_reftable_tables_list(git_directory, common_directory, budget)?;
        let symref = query_within(root, &["symbolic-ref", "--quiet", "HEAD"], false, budget)?;
        ensure!(
            !symref.is_empty(),
            "code HEAD must point directly to a commit"
        );
        let head_oid = read_exact_root_head_oid_within(root, budget)?;
        if let Some(oid) = head_oid.as_deref() {
            ensure!(
                query_within(root, &["cat-file", "-t", oid], false, budget)? == b"commit\n",
                "code HEAD must point directly to a commit"
            );
        }
        if let Some(before) = reftable_before {
            if read_reftable_tables_list(git_directory, common_directory, budget)?.as_ref()
                == Some(&before)
            {
                return Ok((head_oid, Some(before)));
            }
            ensure!(
                attempt == 0,
                "code worktree HEAD changed during observation"
            );
            continue;
        }
        let current_head_oid = read_exact_root_head_oid_within(root, budget)?;
        let current_symref =
            query_within(root, &["symbolic-ref", "--quiet", "HEAD"], false, budget)?;
        ensure!(
            current_head_oid == head_oid && current_symref == symref,
            "code worktree HEAD changed during observation"
        );
        return Ok((head_oid, None));
    }
    anyhow::bail!("code worktree HEAD changed during observation")
}

fn try_read_code_reftable_hint(root: &Path, budget: Budget) -> Option<ReftableManifest> {
    let dot_git = root.join(".git");
    let meta = std::fs::symlink_metadata(&dot_git).ok()?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return None;
    }
    read_reftable_tables_list(&dot_git, &dot_git, budget)
        .ok()
        .flatten()
}

/// Read the code checkout administration paths and its HEAD commit, if any.
/// Code checkouts may be on a branch or detached at a direct commit, or unborn
/// on a symbolic ref whose terminal target does not yet exist; non-commit,
/// annotated-tag, missing-object, and corrupt code HEAD targets are refused.
fn git_code_paths_and_head_within(
    root: &Path,
    budget: Budget,
) -> Result<([PathBuf; 3], Option<String>)> {
    let (paths, head, _) = git_code_paths_and_head_with_reftable_within(root, budget)?;
    Ok((paths, head))
}

fn git_code_paths_and_head_with_reftable_within(
    root: &Path,
    budget: Budget,
) -> Result<([PathBuf; 3], Option<String>, Option<ReftableManifest>)> {
    let code_reftable_hint = try_read_code_reftable_hint(root, budget);
    let mut preobserved: Option<([PathBuf; 3], ImmediateHead, Option<ReftableManifest>)> = None;
    match query_within(
        root,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--show-toplevel",
            "--git-common-dir",
            "--git-dir",
            "HEAD",
            "HEAD^{commit}",
            "--symbolic-full-name",
            "HEAD",
        ],
        false,
        budget,
    ) {
        Ok(bytes) => {
            if let Ok(text) = std::str::from_utf8(&bytes)
                && let Some(text) = text.strip_suffix('\n')
                && !text.contains(['\r', '\0'])
            {
                let lines: Vec<&str> = text.split('\n').collect();
                if let [top, common, git_dir, raw_head, commit_head, resolved_sym] =
                    lines.as_slice()
                {
                    let paths = resolve_private_paths(root, [*top, *common, *git_dir])?;
                    let immediate = match read_immediate_head_within(root, &paths[2], budget) {
                        Ok(immediate) => immediate,
                        Err(error) if is_non_utf8_symbolic_head(&error) => {
                            let (head, manifest) = resolve_non_utf8_code_head_within(
                                root, &paths[2], &paths[1], budget,
                            )?;
                            return Ok((paths, head, manifest));
                        }
                        Err(error) => return Err(error),
                    };
                    let reftable_after = read_reftable_tables_list(&paths[2], &paths[1], budget)?;
                    // Reftable fast path: `tables.list` equality before `rev-parse`
                    // and after `read_immediate_head_within` confirms no ref changed
                    // while both queries agreed on the immediate `refs/heads/*` branch
                    // and its direct commit OID (excluding DWIM symbolic refs such as
                    // `refs/tags/HEAD -> refs/heads/*` when `HEAD` is unborn).
                    if let Some(manifest) = &reftable_after
                        && code_reftable_hint.as_ref() == Some(manifest)
                        && matches!(
                            &immediate,
                            ImmediateHead::Symbolic(target)
                                if target == resolved_sym && target.starts_with("refs/heads/")
                        )
                        && raw_head == commit_head
                        && super::ledger::oid(commit_head).is_ok()
                    {
                        return Ok((
                            paths,
                            Some((*commit_head).to_owned()),
                            Some(manifest.clone()),
                        ));
                    }
                    let matches_actual_head = match &immediate {
                        ImmediateHead::Detached(Some(raw_oid)) => {
                            *resolved_sym == "HEAD" && raw_oid == *commit_head
                        }
                        ImmediateHead::Detached(None) => false,
                        ImmediateHead::Symbolic(target) => {
                            *resolved_sym == target.as_str()
                                && target.starts_with("refs/heads/")
                                && matches!(
                                    files_ref_matches_commit(
                                        &paths[1],
                                        target,
                                        commit_head,
                                        budget,
                                    ),
                                    Ok(true)
                                )
                                && read_immediate_head_within(root, &paths[2], budget)? == immediate
                        }
                    };
                    if matches_actual_head {
                        ensure!(
                            raw_head == commit_head,
                            "code HEAD must point directly to a commit"
                        );
                        super::ledger::oid(commit_head)?;
                        return Ok((paths, Some((*commit_head).to_owned()), None));
                    }
                    // HEAD resolved via DWIM (such as a tag literally named
                    // `HEAD` while HEAD points to an unborn branch) or an
                    // indirect symref chain; fall through to exact resolution.
                    preobserved = Some((paths, immediate, reftable_after));
                }
            }
        }
        Err(error) if is_nonzero_git_query(&error) => {}
        Err(error) => return Err(error),
    }
    let (paths, immediate, reftable_before) = if let Some(preobserved) = preobserved {
        preobserved
    } else {
        let paths = git_paths_within(
            root,
            ["--show-toplevel", "--git-common-dir", "--git-dir"],
            budget,
        )?;
        let reftable_before = read_reftable_tables_list(&paths[2], &paths[1], budget)?;
        let immediate = match read_immediate_head_within(root, &paths[2], budget) {
            Ok(immediate) => immediate,
            Err(error) if is_non_utf8_symbolic_head(&error) => {
                let (head, manifest) =
                    resolve_non_utf8_code_head_within(root, &paths[2], &paths[1], budget)?;
                return Ok((paths, head, manifest));
            }
            Err(error) => return Err(error),
        };
        (paths, immediate, reftable_before)
    };
    match immediate {
        ImmediateHead::Symbolic(_) => {
            let symref_bytes =
                query_within(root, &["symbolic-ref", "--quiet", "HEAD"], false, budget)?;
            let Ok(target_text) = std::str::from_utf8(&symref_bytes) else {
                let (head, manifest) =
                    resolve_non_utf8_code_head_within(root, &paths[2], &paths[1], budget)?;
                return Ok((paths, head, manifest));
            };
            let target_ref = target_text
                .strip_suffix('\n')
                .context("unterminated Git symbolic ref")?;
            ensure!(
                !target_ref.is_empty() && !target_ref.contains(['\r', '\n', '\0']),
                "ambiguous Git symbolic ref"
            );
            let head = match resolve_direct_commit_ref_within(
                root,
                &paths[1],
                target_ref,
                HeadAttachment::Resolved {
                    git_directory: &paths[2],
                    expected_immediate: &immediate,
                    reftable_before: reftable_before.as_ref(),
                },
                budget,
            )? {
                DirectCommitResolution::Attached(oid) => Some(oid),
                DirectCommitResolution::Unborn => None,
                DirectCommitResolution::HeadDetachedOrMoved(_) => {
                    anyhow::bail!("code worktree HEAD changed during observation");
                }
            };
            Ok((paths, head, reftable_before))
        }
        ImmediateHead::Detached(Some(raw_oid)) => {
            ensure!(
                super::ledger::oid(&raw_oid).is_ok()
                    && query_within(root, &["cat-file", "-t", &raw_oid], false, budget)?
                        == b"commit\n",
                "code HEAD must point directly to a commit"
            );
            ensure!(
                read_immediate_head_within(root, &paths[2], budget)?
                    == ImmediateHead::Detached(Some(raw_oid.clone())),
                "code worktree HEAD changed during observation"
            );
            Ok((paths, Some(raw_oid), None))
        }
        ImmediateHead::Detached(None) => {
            // Reftable detached HEAD (Git 2.45+ supports `--include-root-refs`).
            let Some(initial_before) = reftable_before else {
                anyhow::bail!("code HEAD must point directly to a commit");
            };
            let (oid, manifest) = resolve_detached_reftable_code_head_within(
                root,
                &paths[2],
                &paths[1],
                initial_before,
                budget,
            )?;
            Ok((paths, Some(oid), Some(manifest)))
        }
    }
}

fn resolve_detached_reftable_code_head_within(
    root: &Path,
    git_directory: &Path,
    common_directory: &Path,
    mut before: ReftableManifest,
    budget: Budget,
) -> Result<(String, ReftableManifest)> {
    for attempt in 0..2 {
        let bytes = query_within(
            root,
            &[
                "for-each-ref",
                "--include-root-refs",
                "--format=%(refname)%00%(objecttype)%00%(objectname)%00%(symref)",
                "--",
                "HEAD",
            ],
            false,
            budget,
        )?;
        let text = std::str::from_utf8(&bytes)?
            .strip_suffix('\n')
            .context("code HEAD must point directly to a commit")?;
        let mut matched_oid = None;
        for line in text.split('\n') {
            let mut fields = line.split('\0');
            if let (Some("HEAD"), Some("commit"), Some(oid), Some(""), None) = (
                fields.next(),
                fields.next(),
                fields.next(),
                fields.next(),
                fields.next(),
            ) {
                super::ledger::oid(oid)?;
                matched_oid = Some(oid.to_owned());
                break;
            }
        }
        let Some(oid) = matched_oid else {
            anyhow::bail!("code HEAD must point directly to a commit");
        };
        if read_reftable_tables_list(git_directory, common_directory, budget)?.as_ref()
            == Some(&before)
        {
            return Ok((oid, before));
        }
        ensure!(
            attempt == 0,
            "code worktree HEAD changed during observation"
        );
        let Some(fresh_before) =
            read_reftable_tables_list(git_directory, common_directory, budget)?
        else {
            anyhow::bail!("code worktree HEAD changed during observation");
        };
        ensure!(
            read_immediate_head_within(root, git_directory, budget)?
                == ImmediateHead::Detached(None),
            "code worktree HEAD changed during observation"
        );
        before = fresh_before;
    }
    anyhow::bail!("code worktree HEAD changed during observation")
}

fn git_paths_within<const N: usize>(
    root: &Path,
    flags: [&str; N],
    budget: Budget,
) -> Result<[PathBuf; N]> {
    let mut args = Vec::with_capacity(2 + N);
    args.extend(["rev-parse", "--path-format=absolute"]);
    args.extend(flags);
    let bytes = query_within(root, &args, false, budget)?;
    let text = std::str::from_utf8(&bytes)?
        .strip_suffix('\n')
        .context("unterminated Git administration path")?;
    ensure!(
        !text.contains(['\r', '\0']),
        "ambiguous Git administration path"
    );
    let lines: Vec<&str> = text.split('\n').collect();
    ensure!(lines.len() == N, "ambiguous Git administration path");
    let mut resolved = Vec::with_capacity(N);
    for line in lines {
        let path = root.join(line);
        PrivateDirectory::open(&path)?;
        resolved.push(std::fs::canonicalize(path)?);
    }
    resolved
        .try_into()
        .map_err(|_| anyhow::anyhow!("ambiguous Git administration path"))
}

fn oid_line(bytes: &[u8]) -> Result<String> {
    let value = std::str::from_utf8(bytes)?
        .strip_suffix('\n')
        .context("unterminated Git object id")?;
    super::ledger::oid(value)?;
    Ok(value.to_owned())
}

#[cfg(test)]
mod tests;

/// Observe the budgeted queries of this test thread. At query `index`, the
/// operation loses `stall` of its budget as if that query had been slow, so a
/// test needs no real delay to exhaust a deadline at an exact point.
#[cfg(test)]
pub(crate) mod budget_probe {
    use std::{cell::RefCell, time::Duration};

    #[derive(Default)]
    struct Probe {
        queries: usize,
        stall: Option<(usize, Duration)>,
        stalled: bool,
        skew: Duration,
        bounds: Vec<Duration>,
    }

    thread_local! {
        static PROBE: RefCell<Option<Probe>> = const { RefCell::new(None) };
    }

    pub(crate) fn install(stall: Option<(usize, Duration)>) {
        PROBE.with(|probe| {
            *probe.borrow_mut() = Some(Probe {
                stall,
                ..Probe::default()
            });
        });
    }

    /// The bounds given to each budgeted query and whether the stall was
    /// reached. Removes the probe.
    pub(crate) fn finish() -> (Vec<Duration>, bool) {
        PROBE.with(|probe| {
            probe
                .borrow_mut()
                .take()
                .map_or((Vec::new(), false), |probe| (probe.bounds, probe.stalled))
        })
    }

    pub(super) fn before_query() -> Duration {
        PROBE.with(|probe| {
            let mut probe = probe.borrow_mut();
            let Some(probe) = probe.as_mut() else {
                return Duration::ZERO;
            };
            if crate::storage::operation_deadline::test_clock_active() {
                crate::storage::operation_deadline::advance_test_clock(Duration::from_millis(1));
            }
            if let Some((index, stall)) = probe.stall
                && index == probe.queries
            {
                probe.skew += stall;
                probe.stalled = true;
            }
            probe.queries += 1;
            probe.skew
        })
    }

    pub(super) fn skew() -> Duration {
        PROBE.with(|probe| {
            probe
                .borrow()
                .as_ref()
                .map_or(Duration::ZERO, |probe| probe.skew)
        })
    }

    pub(super) fn record(bound: Duration) {
        PROBE.with(|probe| {
            if let Some(probe) = probe.borrow_mut().as_mut() {
                probe.bounds.push(bound);
            }
        });
    }
}

#[cfg(test)]
pub(super) mod packed_lookup_probe {
    use std::cell::RefCell;

    type Hook = Box<dyn FnMut()>;

    thread_local! {
        static HOOK: RefCell<Option<Hook>> = RefCell::new(None);
    }

    pub(crate) fn install(hook: impl FnMut() + 'static) {
        HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(hook));
        });
    }

    pub(crate) fn clear() {
        HOOK.with(|slot| {
            *slot.borrow_mut() = None;
        });
    }

    pub(super) fn after_lookup() {
        let hook = HOOK.with(|slot| slot.borrow_mut().take());
        if let Some(mut hook) = hook {
            hook();
            HOOK.with(|slot| {
                if slot.borrow().is_none() {
                    *slot.borrow_mut() = Some(hook);
                }
            });
        }
    }
}

#[cfg(test)]
pub(super) mod status_probe {
    use std::cell::RefCell;

    type Hook = Box<dyn FnMut()>;

    thread_local! {
        static HOOK: RefCell<Option<Hook>> = RefCell::new(None);
    }

    pub(crate) fn install(hook: impl FnMut() + 'static) {
        HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(hook));
        });
    }

    pub(crate) fn clear() {
        HOOK.with(|slot| {
            *slot.borrow_mut() = None;
        });
    }

    pub(super) fn after_status() {
        let hook = HOOK.with(|slot| slot.borrow_mut().take());
        if let Some(mut hook) = hook {
            hook();
            HOOK.with(|slot| {
                if slot.borrow().is_none() {
                    *slot.borrow_mut() = Some(hook);
                }
            });
        }
    }
}

#[cfg(test)]
mod remedy_flag_tests {
    use super::*;

    #[test]
    fn export_and_import_command_flags_require_origin_for_notes_and_guard_shell_tokens() {
        assert_eq!(
            export_command_flags(false, false, None, Some("engram-data")),
            ""
        );
        assert_eq!(
            export_command_flags(true, true, None, Some("team-data")),
            " --include-memories --include-notes --origin-machine ALIAS --branch team-data"
        );
        assert_eq!(
            export_command_flags(true, true, Some("host-a"), Some("team-data")),
            " --include-memories --include-notes --origin-machine host-a --branch team-data"
        );
        assert_eq!(
            export_command_flags(true, true, Some("host$a"), Some("team$data")),
            " --include-memories --include-notes --origin-machine ALIAS --branch BRANCH"
        );
        assert_eq!(
            export_command_flags(false, false, Some("-bad"), Some("a'b")),
            " --origin-machine ALIAS --branch BRANCH"
        );
        assert_eq!(
            export_command_flags(true, false, Some("@splat"), Some("@engramReviewBranch")),
            " --include-memories --origin-machine ALIAS --branch BRANCH"
        );
        assert_eq!(
            saved_basis_import_command_for(true, Some("@engramReviewBranch")),
            "engram task-sync import DIRECTORY --rebuild --basis OWN_EXPORT/project.json --include-memories --branch BRANCH"
        );
        assert_eq!(
            saved_basis_import_command_for(true, Some("team$data")),
            "engram task-sync import DIRECTORY --rebuild --basis OWN_EXPORT/project.json --include-memories --branch BRANCH"
        );
        assert_eq!(
            saved_basis_import_command_for(true, Some("team-data")),
            "engram task-sync import DIRECTORY --rebuild --basis OWN_EXPORT/project.json --include-memories --branch team-data"
        );
        let detached = branch_not_attached_message(
            "selected branch changed; data worktree HEAD is detached (symbolic-ref required)",
            "refs/heads/engram-data",
            None,
        );
        assert!(
            detached.contains("not attached to the selected data branch")
                && detached.contains("expected refs/heads/engram-data")
                && detached.contains("`git -C DATA_WORKTREE checkout engram-data`")
                && detached.contains("`.engram-data` directory")
                && detached.contains("and retry"),
            "{detached}"
        );
        let wrong_branch = branch_not_attached_message(
            "selected branch changed",
            "refs/heads/@engramReviewBranch",
            Some("refs/heads/other"),
        );
        assert!(
            wrong_branch.contains("observed refs/heads/other")
                && wrong_branch.contains("`git -C DATA_WORKTREE checkout BRANCH`")
                && !wrong_branch.contains("checkout @engramReviewBranch"),
            "{wrong_branch}"
        );
    }
}
