//! Construct exact operation-owned Git bytes without advancing the data branch.

use super::{DataWorktree, QUERY_BOUND, Result, ensure, git, oid_line, query};
use crate::task_sync::{ledger::RetainedCommit, retention, setup::PrivateDirectory};
use anyhow::{Context, bail};
use chrono::{DateTime, Utc};
use std::{
    collections::BTreeMap,
    fmt::Write,
    io::Write as _,
    path::{Path, PathBuf},
};

const MAX_SCRATCH_REMOVE_DEPTH: usize = 16;
const MAX_SCRATCH_REMOVE_ENTRIES: usize = super::MAX_DATA_TREE_ENTRIES + 4_096;
/// Upper bound per `:<mark> <oid>\n` line in `git fast-import --export-marks`
/// (even for 64-byte SHA-256 object IDs and 20-digit mark numbers).
const MAX_FAST_IMPORT_MARK_LINE_BYTES: usize = 96;

#[cfg(test)]
thread_local! {
    pub(crate) static BEFORE_SYNC_REF_CAS: std::cell::Cell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::Cell::new(None) };
}

/// A verified no-follow directory handle paired with its exact plain path so
/// scratch creation, file reads/writes, subprocess boundary verification, and
/// recursive cleanup never drop back to unchecked ambient path operations.
pub(crate) struct ConfinedDir {
    pub(crate) handle: PrivateDirectory,
    pub(crate) path: PathBuf,
}

impl ConfinedDir {
    pub(crate) fn new(handle: PrivateDirectory, raw_path: &Path) -> Result<Self> {
        let path = git::plain_path(raw_path).context("confined Git admin path is unsupported")?;
        let dir = Self { handle, path };
        dir.verify_identity()?;
        Ok(dir)
    }

    #[cfg(test)]
    pub(crate) fn open(raw_path: &Path) -> Result<Self> {
        let handle = PrivateDirectory::open(raw_path)?;
        Self::new(handle, raw_path)
    }

    /// Re-open `self.path` through `PrivateDirectory::open` (no-follow,
    /// non-reparse) and confirm its device/inode identity still matches our
    /// retained handle before passing paths to a Git subprocess.
    pub(crate) fn verify_identity(&self) -> Result<()> {
        let observed = PrivateDirectory::open(&self.path)?;
        ensure!(
            observed.same_identity(&self.handle)?,
            "confined admin directory {} changed identity before Git subprocess boundary",
            self.path.display()
        );
        Ok(())
    }
}

struct TempAdminFile {
    parent: PrivateDirectory,
    name: String,
    path: PathBuf,
}

impl TempAdminFile {
    fn in_confined(parent_dir: &ConfinedDir, prefix: &str) -> Result<Self> {
        parent_dir.verify_identity()?;
        let name = format!("{prefix}-{}.tmp", uuid::Uuid::new_v4());
        let raw = parent_dir.path.join(&name);
        Ok(Self {
            parent: parent_dir.handle.clone(),
            name,
            path: git::plain_path(&raw).context("temporary Git admin path is unsupported")?,
        })
    }
}

impl Drop for TempAdminFile {
    fn drop(&mut self) {
        let _ = self.parent.dir().remove_file(Path::new(&self.name));
        let lock = format!("{}.lock", self.name);
        let _ = self.parent.dir().remove_file(Path::new(&lock));
    }
}

fn validate_admitted_relative_path(relative: &str) -> Result<()> {
    ensure!(
        !relative.is_empty()
            && !relative.starts_with('/')
            && !relative.ends_with('/')
            && !relative.contains(['\\', '\0', '\n', '\r']),
        "unsafe admitted export path {relative}"
    );
    for component in relative.split('/') {
        ensure!(
            !component.is_empty() && component != "." && component != "..",
            "unsafe admitted export path {relative}"
        );
    }
    Ok(())
}

/// Complete caller selection. A fixed whole-second date and exact message keep
/// the same Git object across a lost response; no user/global Git identity is
/// consulted. This transient request grants no commit or publication authority.
#[derive(Clone, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct StagedCommitRequest {
    pub operation: uuid::Uuid,
    pub tree: String,
    pub expected_head: Option<String>,
    pub parents: Vec<String>,
    pub author_name: String,
    pub author_email: String,
    pub authored_at: DateTime<Utc>,
    pub message: String,
}

impl StagedCommitRequest {
    fn bytes(&self) -> Result<Vec<u8>> {
        ensure!(!self.operation.is_nil(), "missing data commit operation");
        super::super::ledger::oid(&self.tree)?;
        ensure!(self.parents.len() <= 2, "data commit has too many parents");
        ensure!(
            match &self.expected_head {
                Some(head) => self.parents.first() == Some(head),
                None => self.parents.is_empty(),
            },
            "data commit must retain the selected local head as first parent"
        );
        for (index, parent) in self.parents.iter().enumerate() {
            super::super::ledger::oid(parent)?;
            ensure!(
                parent.len() == self.tree.len() && !self.parents[..index].contains(parent),
                "data commit has mixed object formats or repeated parents"
            );
        }
        for text in [&self.author_name, &self.author_email] {
            ensure!(
                !text.is_empty()
                    && text.trim() == text
                    && text.len() <= 256
                    && !text.chars().any(char::is_control)
                    && !text.contains(['<', '>']),
                "data commit author must be bounded single-line identity text"
            );
        }
        ensure!(
            !self.author_email.chars().any(char::is_whitespace),
            "data commit email contains whitespace"
        );
        ensure!(
            self.authored_at.timestamp() >= 0 && self.authored_at.timestamp_subsec_nanos() == 0,
            "data commit requires a fixed whole-second Git date"
        );
        ensure!(
            !self.message.trim().is_empty()
                && self.message.len() <= 64 * 1024
                && self.message.ends_with('\n')
                && !self.message.contains('\0'),
            "data commit requires a bounded nonempty message ending with newline"
        );
        let mut bytes = format!("tree {}\n", self.tree);
        for parent in &self.parents {
            writeln!(bytes, "parent {parent}")?;
        }
        let identity = format!(
            "{} <{}> {} +0000",
            self.author_name,
            self.author_email,
            self.authored_at.timestamp()
        );
        write!(
            bytes,
            "author {identity}\ncommitter {identity}\n\n{}",
            self.message
        )?;
        Ok(bytes.into_bytes())
    }
}

/// Resolve `reference` to a commit OID inside `repo`, or `None` if absent.
pub(crate) async fn resolve_ref_oid(repo: &Path, reference: &str) -> Result<Option<String>> {
    use super::git::ordinary;

    let output = ordinary::run(
        git::command(
            repo,
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                "--end-of-options",
                &format!("{reference}^{{commit}}"),
            ],
        ),
        "resolve sync reference",
    )
    .await?;
    if output.status.success() {
        return Ok(Some(ordinary::oid(&output.stdout)?));
    }
    if output.status.code() == Some(1) && output.stdout.is_empty() {
        return Ok(None);
    }
    bail!("failed to resolve Git reference {reference}")
}

/// Synchronously check whether `ancestor` is an ancestor of (or equal to) `descendant`.
pub(crate) fn is_ancestor_sync(repo: &Path, ancestor: &str, descendant: &str) -> Result<bool> {
    super::super::ledger::oid(ancestor)?;
    super::super::ledger::oid(descendant)?;
    if ancestor == descendant {
        return Ok(true);
    }
    let out = query(repo, &["merge-base", ancestor, descendant], true)?;
    if out.is_empty() {
        return Ok(false);
    }
    Ok(oid_line(&out)? == ancestor)
}

/// Synchronously verify that `reference` points to `commit` or a descendant of `commit`.
pub(crate) fn check_ref_contains_commit(repo: &Path, reference: &str, commit: &str) -> Result<()> {
    let out = query(
        repo,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            &format!("{reference}^{{commit}}"),
        ],
        false,
    )?;
    let observed = oid_line(&out)?;
    if observed == commit || is_ancestor_sync(repo, commit, &observed)? {
        return Ok(());
    }
    bail!("sync reference {reference} ({observed}) does not contain expected commit {commit}")
}

/// One atomic `git update-ref --stdin -z` transaction operation.
pub(crate) enum RefTxOp<'a> {
    Verify {
        reference: &'a str,
        oid: &'a str,
    },
    VerifyMissing {
        reference: &'a str,
        oid_len: usize,
    },
    Create {
        reference: &'a str,
        oid: &'a str,
    },
    Update {
        reference: &'a str,
        new_oid: &'a str,
        old_oid: &'a str,
    },
}

fn encode_ref_tx_script(ops: &[RefTxOp<'_>]) -> Result<Vec<u8>> {
    let mut script = Vec::new();
    script.extend_from_slice(b"start\0");
    for op in ops {
        match op {
            RefTxOp::Verify { reference, oid } => {
                super::super::ledger::oid(oid)?;
                script.extend_from_slice(format!("verify {reference}\0{oid}\0").as_bytes());
            }
            RefTxOp::VerifyMissing { reference, oid_len } => {
                ensure!(
                    matches!(oid_len, 40 | 64),
                    "invalid object id length for missing ref verification"
                );
                let zeros = "0".repeat(*oid_len);
                script.extend_from_slice(format!("verify {reference}\0{zeros}\0").as_bytes());
            }
            RefTxOp::Create { reference, oid } => {
                super::super::ledger::oid(oid)?;
                script.extend_from_slice(format!("create {reference}\0{oid}\0").as_bytes());
            }
            RefTxOp::Update {
                reference,
                new_oid,
                old_oid,
            } => {
                super::super::ledger::oid(new_oid)?;
                super::super::ledger::oid(old_oid)?;
                script.extend_from_slice(
                    format!("update {reference}\0{new_oid}\0{old_oid}\0").as_bytes(),
                );
            }
        }
    }
    script.extend_from_slice(b"commit\0");
    Ok(script)
}

/// Refuse if `reference` is a symbolic ref so ref-only sync operations never
/// indirectly mutate a third branch through a symbolic `refs/engram/data/*`.
pub(crate) async fn ensure_direct_ref_in(repo: &Path, reference: &str) -> Result<()> {
    use super::git::ordinary;

    let out = ordinary::run(
        git::command(repo, &["symbolic-ref", "--quiet", "--", reference]),
        "verify sync reference is direct",
    )
    .await?;
    if out.status.success() {
        let target = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        bail!(
            "sync reference {reference} is a symbolic reference to {target}; replace it with a direct commit reference before syncing"
        );
    }
    if out.status.code() == Some(1) && out.stdout.is_empty() {
        return Ok(());
    }
    bail!(
        "Git symbolic-ref failed while verifying direct reference {reference} ({})",
        out.status
    )
}

/// Check whether `commit_oid` currently exists as a commit object in `repo`
/// without failing when garbage collection has removed an unreachable commit.
pub(crate) async fn commit_exists_in(repo: &Path, commit_oid: &str) -> Result<bool> {
    use super::git::ordinary;

    super::super::ledger::oid(commit_oid)?;
    let out = ordinary::run(
        git::command(
            repo,
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                "--end-of-options",
                &format!("{commit_oid}^{{commit}}"),
            ],
        ),
        "check whether commit object exists",
    )
    .await?;
    if out.status.success() {
        return Ok(true);
    }
    if out.status.code() == Some(1) && out.stdout.is_empty() {
        return Ok(false);
    }
    bail!(
        "Git rev-parse failed while checking commit {commit_oid} ({})",
        out.status
    )
}

/// Delete a detached reference if it exists (idempotent).
pub(crate) async fn delete_ref_in(repo: &Path, reference: &str) -> Result<()> {
    use super::git::ordinary;

    if resolve_ref_oid(repo, reference).await?.is_none() {
        return Ok(());
    }
    ordinary::checked(
        git::command(repo, &["update-ref", "--no-deref", "-d", reference]),
        "delete temporary sync reference",
    )
    .await?;
    Ok(())
}

struct TempAdminDir {
    parent: PrivateDirectory,
    name: String,
    handle: Option<PrivateDirectory>,
    path: PathBuf,
}

impl TempAdminDir {
    fn in_confined(parent_dir: &ConfinedDir, name: String) -> Result<Self> {
        parent_dir.verify_identity()?;
        let handle = parent_dir.handle.create_child(Path::new(&name))?;
        let raw = parent_dir.path.join(&name);
        let path = git::plain_path(&raw).context("temporary Git admin dir path is unsupported")?;
        let dir = Self {
            parent: parent_dir.handle.clone(),
            name,
            handle: Some(handle),
            path,
        };
        dir.verify_identity()?;
        Ok(dir)
    }

    fn handle(&self) -> Result<&PrivateDirectory> {
        self.handle
            .as_ref()
            .context("temporary Git admin directory handle already closed")
    }

    fn verify_identity(&self) -> Result<()> {
        let observed = PrivateDirectory::open(&self.path)?;
        ensure!(
            observed.same_identity(self.handle()?)?,
            "temporary Git admin directory {} changed identity",
            self.path.display()
        );
        Ok(())
    }
}

impl Drop for TempAdminDir {
    fn drop(&mut self) {
        // Close our open directory handle before removing `self.name` so
        // Windows never attempts to delete an actively held directory handle.
        drop(self.handle.take());
        let _ = self.parent.remove_dir_recursive(
            Path::new(&self.name),
            MAX_SCRATCH_REMOVE_DEPTH,
            MAX_SCRATCH_REMOVE_ENTRIES,
        );
    }
}

fn write_new_confined_file(dir: &PrivateDirectory, name: &str, bytes: &[u8]) -> Result<()> {
    let mut file = dir.open_file(Path::new(name), true, true)?;
    file.write_all(bytes)?;
    Ok(())
}

/// How `.engram/.gitignore` is sourced for [`check_added_paths_not_ignored_in`].
#[derive(Clone, Copy, Debug)]
pub(crate) enum IgnorePolicySource<'a> {
    /// Read committed `.engram/.gitignore` from `base_commit` (used by
    /// ordinary ref-only export which does not modify `.engram/.gitignore`).
    FromBaseCommit,
    /// Use the explicit `.engram/.gitignore` bytes from a resolved tree, or
    /// `None` when the resolution removed `.engram/.gitignore`.
    Explicit(Option<&'a [u8]>),
}

fn git_file_path(path: &Path) -> String {
    let text = path.to_string_lossy();
    #[cfg(windows)]
    {
        if !text.starts_with("\\\\") {
            return text.replace('\\', "/");
        }
    }
    text.into_owned()
}

/// Scratch Git environment isolated from the code repository's `config`,
/// `$GIT_DIR/info/attributes`, global/system config/attributes, and committed
/// `.gitattributes` (via `GIT_ATTR_SOURCE=<empty tree>`, requiring Git >= 2.43).
///
/// Shares the main repository's object database read-only via
/// `objects/info/alternates`, or read-write via `GIT_OBJECT_DIRECTORY` when a
/// caller (`merge-tree --write-tree`) needs newly written trees visible in the
/// main repository.
pub(crate) struct IsolatedMergeEnv {
    // Drop child handles before `root: TempAdminDir` deletes `m-<id>` so open
    // directory handles never block Windows directory removal on drop.
    work_tree: Option<(PrivateDirectory, PathBuf)>,
    git_dir: PrivateDirectory,
    root: TempAdminDir,
    common_objects: PathBuf,
    absent_global_config: PathBuf,
    empty_tree_oid: &'static str,
}

impl IsolatedMergeEnv {
    const EMPTY_TREE_SHA1: &'static str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
    const EMPTY_TREE_SHA256: &'static str =
        "6ef19b41225c5369f1c104d45d8d85efa9b057b53b14b4b9b939dd74decc5321";

    pub(crate) fn new(
        staging_dir: &ConfinedDir,
        common_git_dir: &Path,
        oid_len: usize,
        shallow_bytes: Option<&[u8]>,
    ) -> Result<Self> {
        let short_id = &uuid::Uuid::new_v4().simple().to_string()[..12];
        let root = TempAdminDir::in_confined(staging_dir, format!("m-{short_id}"))?;
        let git_dir = root.handle()?.create_child(Path::new("g"))?;
        let common_dir = PrivateDirectory::open(common_git_dir)?;
        let _objects_guard = common_dir.child(Path::new("objects"))?;
        let common_objects = git::plain_path(&common_git_dir.join("objects"))
            .context("common Git objects path is unsupported")?;
        let _info = git_dir.create_child(Path::new("info"))?;
        let refs = git_dir.create_child(Path::new("refs"))?;
        let _heads = refs.create_child(Path::new("heads"))?;
        let objects = git_dir.create_child(Path::new("objects"))?;
        let objects_info = objects.create_child(Path::new("info"))?;
        write_new_confined_file(&git_dir, "HEAD", b"ref: refs/heads/engram-isolated-merge\n")?;
        let (config, empty_tree_oid) = if oid_len == 64 {
            (
                "[core]\n\trepositoryformatversion = 1\n\tfilemode = false\n\tbare = false\n[extensions]\n\tobjectformat = sha256\n",
                Self::EMPTY_TREE_SHA256,
            )
        } else {
            (
                "[core]\n\trepositoryformatversion = 0\n\tfilemode = false\n\tbare = false\n",
                Self::EMPTY_TREE_SHA1,
            )
        };
        write_new_confined_file(&git_dir, "config", config.as_bytes())?;
        let alternates = format!("{}\n", git_file_path(&common_objects));
        write_new_confined_file(&objects_info, "alternates", alternates.as_bytes())?;
        if let Some(shallow) = shallow_bytes {
            write_new_confined_file(&git_dir, "shallow", shallow)?;
        }
        let absent_global_config = root.path.join("no-cfg");
        Ok(Self {
            root,
            git_dir,
            work_tree: None,
            common_objects,
            absent_global_config,
            empty_tree_oid,
        })
    }

    fn verify_git_dir_identity(&self) -> Result<()> {
        self.root.verify_identity()?;
        let git_path = self.root.path.join("g");
        ensure!(
            PrivateDirectory::open(&git_path)?.same_identity(&self.git_dir)?,
            "isolated merge Git directory {} changed identity",
            git_path.display()
        );
        Ok(())
    }

    /// Point the private scratch branch (`refs/heads/engram-isolated-merge`,
    /// targeted by `HEAD`) directly at `oid` through the confined Git dir handle.
    pub(crate) fn set_head_ref_oid(&self, oid: &str) -> Result<()> {
        super::super::ledger::oid(oid)?;
        self.verify_git_dir_identity()?;
        let refs = self.git_dir.child(Path::new("refs"))?;
        let heads = refs.child(Path::new("heads"))?;
        write_new_confined_file(
            &heads,
            "engram-isolated-merge",
            format!("{oid}\n").as_bytes(),
        )
    }

    /// Verify the staging worktree's path identity and return its retained
    /// no-follow `PrivateDirectory` handle for reading/scanning materialized
    /// conflict files without reopening by ambient path.
    pub(crate) fn work_tree_handle(&self) -> Result<&PrivateDirectory> {
        self.verify_git_dir_identity()?;
        let (wt_handle, wt_path) = self
            .work_tree
            .as_ref()
            .context("isolated merge worktree was not created")?;
        ensure!(
            PrivateDirectory::open(wt_path)?.same_identity(wt_handle)?,
            "isolated merge worktree {} changed identity",
            wt_path.display()
        );
        Ok(wt_handle)
    }

    pub(crate) fn create_work_tree(&mut self) -> Result<&Path> {
        self.verify_git_dir_identity()?;
        let wt_handle = self.root.handle()?.create_child(Path::new("w"))?;
        write_new_confined_file(&wt_handle, ".git", b"gitdir: ../g\n")?;
        let wt_path = self.root.path.join("w");
        self.work_tree = Some((wt_handle, wt_path));
        Ok(&self.work_tree.as_ref().expect("work_tree just set").1)
    }

    fn base_command(
        &self,
        cwd: &Path,
        git_dir: &str,
        args: &[&str],
        write_objects_to_repo: bool,
    ) -> std::process::Command {
        let mut full_args = vec![
            "-c",
            "core.attributesFile=",
            "-c",
            "core.autocrlf=false",
            "-c",
            "core.eol=lf",
            "-c",
            "merge.default=text",
            "-c",
            "merge.verifySignatures=false",
            "-c",
            "merge.autoStash=false",
        ];
        full_args.extend_from_slice(args);
        let mut cmd = git::command(cwd, &full_args);
        cmd.env("GIT_DIR", git_dir)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", &self.absent_global_config)
            .env("GIT_ATTR_NOSYSTEM", "1")
            .env("GIT_ATTR_SOURCE", self.empty_tree_oid);
        if write_objects_to_repo {
            cmd.env("GIT_OBJECT_DIRECTORY", &self.common_objects);
        }
        cmd
    }

    pub(crate) fn command(
        &self,
        args: &[&str],
        write_objects_to_repo: bool,
    ) -> Result<std::process::Command> {
        self.verify_git_dir_identity()?;
        Ok(self.base_command(&self.root.path, "g", args, write_objects_to_repo))
    }

    pub(crate) fn work_tree_command(&self, args: &[&str]) -> Result<std::process::Command> {
        let _ = self.work_tree_handle()?;
        let (_, wt_path) = self
            .work_tree
            .as_ref()
            .context("isolated merge worktree was not created")?;
        let mut cmd = self.base_command(wt_path, "../g", args, false);
        cmd.env("GIT_WORK_TREE", ".");
        Ok(cmd)
    }
}

/// Evaluate effective Git ignore rules for newly added `.engram/<rel>` paths
/// against the selected `.engram/.gitignore` policy and repository excludes
/// without reading any live checkout.
pub(crate) async fn check_added_paths_not_ignored_in(
    repo: &Path,
    common_git_dir: &Path,
    admin_dir: &ConfinedDir,
    base_commit: &str,
    added_paths: &[String],
    ignore_policy: IgnorePolicySource<'_>,
) -> Result<()> {
    use super::git::ordinary;

    if added_paths.is_empty() {
        return Ok(());
    }
    for relative in added_paths {
        validate_admitted_relative_path(relative)?;
    }

    let temp_wt = TempAdminDir::in_confined(
        admin_dir,
        format!("engram-sync-ignore-wt-{}", uuid::Uuid::new_v4()),
    )?;
    let temp_index = TempAdminFile::in_confined(admin_dir, "engram-sync-ignore-idx")?;
    admin_dir.verify_identity()?;
    let mut read_tree = git::command(repo, &["read-tree", base_commit]);
    read_tree.env("GIT_INDEX_FILE", &temp_index.path);
    ordinary::checked(read_tree, "seed temporary index for ignore check").await?;

    let gitignore_bytes = match ignore_policy {
        IgnorePolicySource::Explicit(bytes) => bytes.map(<[u8]>::to_vec),
        IgnorePolicySource::FromBaseCommit => {
            let gitignore_out = ordinary::run(
                git::command(
                    repo,
                    &["show", &format!("{base_commit}:.engram/.gitignore")],
                ),
                "read committed data .gitignore",
            )
            .await?;
            gitignore_out
                .status
                .success()
                .then_some(gitignore_out.stdout)
        }
    };
    if let Some(bytes) = gitignore_bytes {
        let engram_dir = temp_wt.handle()?.create_child(Path::new(".engram"))?;
        write_new_confined_file(&engram_dir, ".gitignore", &bytes)?;
    }

    temp_wt.verify_identity()?;
    admin_dir.verify_identity()?;
    let plain_git_dir =
        git::plain_path(common_git_dir).context("common Git dir path is unsupported")?;
    let git_dir_arg = format!("--git-dir={}", plain_git_dir.to_string_lossy());
    let wt_arg = format!("--work-tree={}", temp_wt.path.to_string_lossy());
    let mut input = Vec::new();
    for relative in added_paths {
        input.extend_from_slice(b".engram/");
        input.extend_from_slice(relative.as_bytes());
        input.push(0);
    }
    let mut cmd = git::command(
        &temp_wt.path,
        &[&git_dir_arg, &wt_arg, "check-ignore", "-z", "--stdin"],
    );
    cmd.env("GIT_INDEX_FILE", &temp_index.path);
    cmd.env_remove("GIT_ATTR_SOURCE");
    for name in [
        "GIT_LITERAL_PATHSPECS",
        "GIT_GLOB_PATHSPECS",
        "GIT_NOGLOB_PATHSPECS",
        "GIT_ICASE_PATHSPECS",
    ] {
        cmd.env_remove(name);
    }
    let out =
        ordinary::run_with_stdin(cmd, &input, "check ignore rules on added export paths").await?;
    if out.status.success() {
        if let Some(first) = out
            .stdout
            .split(|byte| *byte == 0)
            .find(|entry| !entry.is_empty())
        {
            return Err(crate::task_sync::TaskSyncRefusal::TaskIgnorePolicyExcludesFile
                .invalid(format!(
                    "export path {} is excluded by Git ignore rules; remove or adjust the ignore rule before syncing",
                    String::from_utf8_lossy(first)
                ))
                .into());
        }
        return Ok(());
    }
    if out.status.code() == Some(1) && out.stdout.is_empty() {
        return Ok(());
    }
    bail!("Git check-ignore failed while admitting ref-only export paths")
}

/// Synchronously verify that `reference` still points to `expected_oid`.
pub(crate) fn check_ref_at(repo: &Path, reference: &str, expected_oid: &str) -> Result<()> {
    let out = query(
        repo,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            &format!("{reference}^{{commit}}"),
        ],
        false,
    )?;
    let observed = oid_line(&out)?;
    ensure!(
        observed == expected_oid,
        "sync reference {reference} moved from {expected_oid} to {observed}"
    );
    Ok(())
}

/// Atomically advance or create `reference` via compare-and-swap without
/// touching any worktree checkout or live index.
pub(crate) async fn cas_update_ref(
    repo: &Path,
    reference: &str,
    target_commit: &str,
    expected_old: Option<&str>,
) -> Result<()> {
    use super::git::ordinary;

    super::super::ledger::oid(target_commit)?;
    if let Some(old) = expected_old {
        super::super::ledger::oid(old)?;
    }
    #[cfg(test)]
    if let Some(hook) = BEFORE_SYNC_REF_CAS.with(std::cell::Cell::take) {
        hook();
    }
    let zero_oid = "0".repeat(target_commit.len());
    let old_oid = expected_old.unwrap_or(&zero_oid);
    ordinary::checked(
        git::command(
            repo,
            &[
                "update-ref",
                "--no-deref",
                reference,
                target_commit,
                old_oid,
            ],
        ),
        "advance the sync branch reference",
    )
    .await?;
    Ok(())
}

/// Synchronously pin `target_commit` at `reference` without dereferencing.
pub(crate) fn pin_ref_sync(repo: &Path, reference: &str, target_commit: &str) -> Result<()> {
    super::super::ledger::oid(target_commit)?;
    query(
        repo,
        &["update-ref", "--no-deref", reference, target_commit],
        false,
    )?;
    Ok(())
}

/// Synchronously execute multiple ref verifications/updates in a single atomic
/// `git update-ref --no-deref --stdin -z` transaction (for use inside a SQLite
/// write transaction fence).
pub(crate) fn atomic_sync_ref_tx_sync(repo: &Path, ops: &[RefTxOp<'_>]) -> Result<()> {
    let script = encode_ref_tx_script(ops)?;
    #[cfg(test)]
    if let Some(hook) = BEFORE_SYNC_REF_CAS.with(std::cell::Cell::take) {
        hook();
    }
    git::query(
        repo,
        &["update-ref", "--no-deref", "--stdin", "-z"],
        false,
        Some(&script),
        QUERY_BOUND,
    )?;
    Ok(())
}

/// Synchronously resolve `reference` to a commit OID, or `None` if absent.
pub(crate) fn resolve_ref_oid_sync(repo: &Path, reference: &str) -> Result<Option<String>> {
    let out = query(
        repo,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            &format!("{reference}^{{commit}}"),
        ],
        true,
    )?;
    if out.is_empty() {
        return Ok(None);
    }
    Ok(Some(oid_line(&out)?))
}

/// Return true when `ancestor` is an ancestor of (or equal to) `descendant`.
pub(crate) async fn is_ancestor_in(repo: &Path, ancestor: &str, descendant: &str) -> Result<bool> {
    use super::git::ordinary;

    super::super::ledger::oid(ancestor)?;
    super::super::ledger::oid(descendant)?;
    let out = ordinary::run(
        git::command(repo, &["merge-base", "--is-ancestor", ancestor, descendant]),
        "check Git commit ancestry",
    )
    .await?;
    if out.status.success() {
        return Ok(true);
    }
    if out.status.code() == Some(1) {
        return Ok(false);
    }
    bail!("failed to check commit ancestry between {ancestor} and {descendant}")
}

/// Batch-write admitted in-memory blobs into `repo`'s object store via a single
/// `git fast-import` process without touching any worktree.
pub(crate) async fn write_admitted_blobs_in(
    repo: &Path,
    admin_dir: &ConfinedDir,
    blobs: &[(&str, &[u8])],
) -> Result<BTreeMap<usize, String>> {
    use super::git::ordinary;
    use std::io::Write as _;

    if blobs.is_empty() {
        return Ok(BTreeMap::new());
    }
    ensure!(
        blobs.len() <= super::MAX_DATA_TREE_ENTRIES,
        "admitted blob batch exceeds data tree entry bound"
    );
    let max_marks_bytes = blobs
        .len()
        .checked_mul(MAX_FAST_IMPORT_MARK_LINE_BYTES)
        .and_then(|n| n.checked_add(4_096))
        .context("fast-import marks byte limit overflow")?;
    let marks = TempAdminFile::in_confined(admin_dir, "engram-sync-marks")?;
    let mut stream = Vec::new();
    for (index, (_, bytes)) in blobs.iter().enumerate() {
        let mark = index + 1;
        write!(stream, "blob\nmark :{mark}\ndata {}\n", bytes.len())
            .context("encode fast-import blob header")?;
        stream.extend_from_slice(bytes);
        stream.push(b'\n');
    }
    stream.extend_from_slice(b"done\n");
    admin_dir.verify_identity()?;
    let export_arg = format!("--export-marks={}", marks.path.to_string_lossy());
    ordinary::checked_with_stdin(
        git::command(repo, &["fast-import", "--quiet", "--done", &export_arg]),
        &stream,
        "write admitted export blobs",
    )
    .await?;
    let marks_bytes = marks
        .parent
        .read_bounded_up_to(Path::new(&marks.name), max_marks_bytes)?
        .context("exported blob marks missing after fast-import")?;
    let marks_text = String::from_utf8(marks_bytes).context("exported blob marks not UTF-8")?;
    let mut oids = BTreeMap::new();
    for line in marks_text.lines().filter(|line| !line.is_empty()) {
        let (mark, oid) = line
            .split_once(' ')
            .context("malformed fast-import mark record")?;
        let id: usize = mark
            .strip_prefix(':')
            .context("fast-import mark missing leading colon")?
            .parse()
            .context("invalid fast-import mark number")?;
        oids.insert(id, ordinary::oid(oid.as_bytes())?);
    }
    ensure!(
        oids.len() == blobs.len(),
        "fast-import mark count mismatch ({} != {})",
        oids.len(),
        blobs.len()
    );
    Ok(oids)
}

/// Build an exact `.engram/` tree in a private temporary `GIT_INDEX_FILE`
/// seeded optionally from `base_tree_or_commit`, without touching any live
/// index or worktree.
pub(crate) async fn build_tree_from_admitted_paths(
    repo: &Path,
    admin_dir: &ConfinedDir,
    base_tree_or_commit: Option<&str>,
    paths: &BTreeMap<String, Option<Vec<u8>>>,
) -> Result<String> {
    use super::git::ordinary;

    let temp_index = TempAdminFile::in_confined(admin_dir, "engram-sync-index")?;
    admin_dir.verify_identity()?;
    if let Some(base) = base_tree_or_commit {
        let mut read_tree = git::command(repo, &["read-tree", base]);
        read_tree.env("GIT_INDEX_FILE", &temp_index.path);
        ordinary::checked(read_tree, "seed temporary index from parent commit").await?;
    }

    let mut blobs: Vec<(&str, &[u8])> = Vec::new();
    let mut removals = Vec::new();
    for (relative, content) in paths {
        validate_admitted_relative_path(relative)?;
        if let Some(bytes) = content {
            blobs.push((relative.as_str(), bytes.as_slice()));
        } else {
            removals.extend_from_slice(format!(".engram/{relative}").as_bytes());
            removals.push(0);
        }
    }
    let blob_oids = write_admitted_blobs_in(repo, admin_dir, &blobs).await?;
    if !blobs.is_empty() {
        let mut index_info = Vec::new();
        for (index, (relative, _)) in blobs.iter().enumerate() {
            let blob_oid = blob_oids
                .get(&(index + 1))
                .context("missing exported blob OID")?;
            index_info.extend_from_slice(
                format!("100644 blob {blob_oid}\t.engram/{relative}\0").as_bytes(),
            );
        }
        admin_dir.verify_identity()?;
        let mut update = git::command(repo, &["update-index", "-z", "--index-info"]);
        update.env("GIT_INDEX_FILE", &temp_index.path);
        ordinary::checked_with_stdin(update, &index_info, "stage admitted export blobs").await?;
    }
    if !removals.is_empty() {
        admin_dir.verify_identity()?;
        let mut remove = git::command(repo, &["update-index", "--force-remove", "-z", "--stdin"]);
        remove.env("GIT_INDEX_FILE", &temp_index.path);
        ordinary::checked_with_stdin(remove, &removals, "stage admitted export removals").await?;
    }
    admin_dir.verify_identity()?;
    let mut write_tree = git::command(repo, &["write-tree"]);
    write_tree.env("GIT_INDEX_FILE", &temp_index.path);
    let tree = ordinary::oid(&ordinary::checked(write_tree, "write admitted export tree").await?)?;
    drop(temp_index);
    super::check_root_tree_in(repo, &tree)?;
    Ok(tree)
}

/// Verify consecutive trees from exact, already checked object IDs. The
/// scratch index reuses unchanged blobs without requesting their sizes.
pub(crate) async fn verify_merge_tree_deltas(
    repo: &Path,
    admin_dir: &ConfinedDir,
    base: &str,
    steps: &[(&str, Vec<u8>)],
) -> Result<()> {
    use super::git::ordinary;

    let temp_index = TempAdminFile::in_confined(admin_dir, "engram-sync-index")?;
    let index_command = |args: &[&str]| {
        let mut command = git::command(repo, args);
        command.env("GIT_INDEX_FILE", &temp_index.path);
        command
    };
    admin_dir.verify_identity()?;
    ordinary::checked(
        index_command(&["read-tree", "--no-sparse-checkout", base]),
        "load recorded task merge tree",
    )
    .await?;
    for (expected, updates) in steps {
        if !updates.is_empty() {
            admin_dir.verify_identity()?;
            ordinary::checked_with_stdin(
                index_command(&["update-index", "-z", "--index-info"]),
                updates,
                "stage exact task merge paths",
            )
            .await?;
        }
        admin_dir.verify_identity()?;
        let rebuilt = ordinary::oid(
            &ordinary::checked(
                index_command(&["write-tree", "--missing-ok"]),
                "verify exact task merge tree",
            )
            .await?,
        )?;
        ensure!(
            rebuilt == *expected,
            "task merge delta did not reproduce the exact tree"
        );
    }
    Ok(())
}

/// Replace `.engram/project.json` in `base_tree` with the exact blob from
/// `envelope_commit` inside a private temporary index, returning the new tree OID.
pub(crate) async fn replace_tree_envelope_in(
    repo: &Path,
    admin_dir: &ConfinedDir,
    base_tree: &str,
    envelope_commit: &str,
) -> Result<String> {
    use super::git::ordinary;

    let entry = ordinary::checked(
        git::command(
            repo,
            &[
                "ls-tree",
                "-z",
                envelope_commit,
                "--",
                ".engram/project.json",
            ],
        ),
        "read selected project envelope blob",
    )
    .await?;
    let line = entry
        .strip_suffix(b"\0")
        .context("selected commit has no .engram/project.json")?;
    let tab = line
        .iter()
        .position(|byte| *byte == b'\t')
        .context("malformed ls-tree record for .engram/project.json")?;
    let (meta, path) = (&line[..tab], &line[tab + 1..]);
    ensure!(
        path == b".engram/project.json",
        "unexpected ls-tree path for .engram/project.json"
    );
    let blob_oid = meta
        .strip_prefix(b"100644 blob ")
        .context("selected .engram/project.json must be a regular blob")?;
    let blob_oid = ordinary::oid(blob_oid)?;

    let temp_index = TempAdminFile::in_confined(admin_dir, "engram-sync-index")?;
    admin_dir.verify_identity()?;
    let mut read_tree = git::command(repo, &["read-tree", base_tree]);
    read_tree.env("GIT_INDEX_FILE", &temp_index.path);
    ordinary::checked(read_tree, "load merged tree into temporary index").await?;
    admin_dir.verify_identity()?;
    let cacheinfo = format!("100644,{blob_oid},.engram/project.json");
    let mut update = git::command(repo, &["update-index", "--add", "--cacheinfo", &cacheinfo]);
    update.env("GIT_INDEX_FILE", &temp_index.path);
    ordinary::checked(update, "select merged project envelope").await?;
    admin_dir.verify_identity()?;
    let mut write_tree = git::command(repo, &["write-tree"]);
    write_tree.env("GIT_INDEX_FILE", &temp_index.path);
    let tree = ordinary::oid(&ordinary::checked(write_tree, "write resolved merge tree").await?)?;
    drop(temp_index);
    super::check_root_tree_in(repo, &tree)?;
    Ok(tree)
}

/// Create a Git commit object from an exact validated `.engram/` tree and
/// parents without advancing any ref or touching any worktree.
pub(crate) async fn commit_tree_in(
    repo: &Path,
    tree: &str,
    parents: &[&str],
    message: &str,
) -> Result<String> {
    use super::git::ordinary;

    super::check_root_tree_in(repo, tree)?;
    let mut args: Vec<&str> = vec!["commit-tree", "--no-gpg-sign", tree];
    for parent in parents {
        super::super::ledger::oid(parent)?;
        args.push("-p");
        args.push(parent);
    }
    // An explicit merge can record many task UUIDs. Keep the message
    // outside platform command-line limits.
    let mut command = git::command(repo, &args);
    command
        .env("GIT_AUTHOR_NAME", "Engram task sync")
        .env("GIT_AUTHOR_EMAIL", "task-sync@engram.invalid")
        .env("GIT_COMMITTER_NAME", "Engram task sync")
        .env("GIT_COMMITTER_EMAIL", "task-sync@engram.invalid");
    if !message.contains('\n') {
        command.args(["-m", message]);
        return ordinary::oid(&ordinary::checked(command, "create exact data commit").await?);
    }
    let input = format!("{message}\n");
    ordinary::oid(
        &ordinary::checked_with_stdin(command, input.as_bytes(), "create exact data commit")
            .await?,
    )
}

impl DataWorktree {
    /// Create and retain the caller's exact staged data commit, without staging
    /// files, changing the index or advancing any branch. The later explicit
    /// `advance_retained` step remains separate. No remote is contacted.
    ///
    /// Replay returns the original retained commit after verifying its pin and
    /// raw bytes. Missing or partial retention is refused rather than repaired.
    /// Only the selected operation's private ref can be created. Invocation
    /// grants no commit or push authority; the caller must already hold it.
    ///
    /// # Errors
    /// Refuses changed requests, index or branch, non-data trees or parents,
    /// foreign administration, incomplete retention and bounded Git failures.
    pub fn create_retained(&self, request: &StagedCommitRequest) -> Result<RetainedCommit> {
        let bytes = request.bytes()?;
        let oid = oid_line(&git::query(
            &self.checkout,
            &["hash-object", "-t", "commit", "--stdin"],
            false,
            Some(&bytes),
            QUERY_BOUND,
        )?)?;
        let observed = git::observe_commit(&oid, &bytes)?;
        let selected = RetainedCommit {
            oid,
            tree: observed.tree,
            parents: observed.parents,
            retention_ref: format!(
                "refs/engram/task-sync/exchange/{}/commit",
                request.operation
            ),
            raw_bytes_fingerprint: observed.raw_bytes_fingerprint,
        };
        selected.validate()?;
        let current = self.observe_advance(&selected, request.expected_head.as_deref())?;
        let guard = retention::audit::AuditReservation::acquire(&current.git_directory)?;
        current.check_staged_commit(request)?;
        if let Some(retained) =
            retention::commit_selection(&current.git_directory, request.operation)?
        {
            ensure!(
                retained == selected,
                "data commit request differs from its retained selection"
            );
            current.verify_created(&retained, &bytes)?;
            return Ok(retained);
        }
        ensure!(
            query(
                &current.checkout,
                &[
                    "for-each-ref",
                    "--format=%(objectname) %(symref)",
                    &selected.retention_ref
                ],
                false
            )?
            .is_empty(),
            "unrecorded data commit pin exists; preserve it"
        );
        guard.reserve_artifact(
            request.operation,
            retention::audit::journal::Family::Commit,
            &selected,
        )?;
        let created = git::query(
            &current.checkout,
            &["hash-object", "-t", "commit", "-w", "--stdin"],
            false,
            Some(&bytes),
            QUERY_BOUND,
        )?;
        ensure!(
            oid_line(&created)? == selected.oid,
            "created data commit differs from exact input"
        );
        current.check_commit(&selected.oid)?;
        let current = current.observe_advance(&selected, request.expected_head.as_deref())?;
        current.check_staged_commit(request)?;
        retention::reserve_commit(&current.git_directory, request.operation, &selected, &guard)?;
        query(
            &current.checkout,
            &[
                "update-ref",
                "--no-deref",
                &selected.retention_ref,
                &selected.oid,
                &"0".repeat(selected.oid.len()),
            ],
            false,
        )?;
        current.verify_created(&selected, &bytes)?;
        Ok(selected)
    }

    fn check_staged_commit(&self, request: &StagedCommitRequest) -> Result<()> {
        ensure!(
            query(&self.checkout, &["cat-file", "-t", &request.tree], false)? == b"tree\n",
            "data commit requires an exact tree object"
        );
        self.check_root_tree(&request.tree)?;
        for parent in &request.parents {
            self.check_commit(parent)?;
        }
        ensure!(
            self.has_staged_tree(&request.tree)?,
            "staged data tree changed; preserve the selected commit request"
        );
        Ok(())
    }

    fn verify_created(&self, retained: &RetainedCommit, bytes: &[u8]) -> Result<()> {
        ensure!(
            query(
                &self.checkout,
                &[
                    "for-each-ref",
                    "--format=%(objectname) %(symref)",
                    &retained.retention_ref
                ],
                false
            )? == format!("{} \n", retained.oid).as_bytes(),
            "data commit pin is missing or changed; preserve uncertainty"
        );
        ensure!(
            query(
                &self.checkout,
                &["cat-file", "commit", &retained.oid],
                false
            )? == bytes,
            "data commit raw bytes differ from the selected request"
        );
        Ok(())
    }
}
