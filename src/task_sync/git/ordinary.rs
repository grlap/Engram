//! Bounded Git commands for ordinary folder sync.

use anyhow::{Context, Result, anyhow, ensure};
#[cfg(any(windows, test))]
use std::ffi::OsStr;
use std::{
    path::Path,
    process::{Command, ExitStatus, Stdio},
    time::{Duration, Instant},
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};

pub(crate) struct Output {
    pub status: ExitStatus,
    pub stdout: Vec<u8>,
}

struct ChildGuard {
    child: Option<Box<dyn process_wrap::tokio::ChildWrapper>>,
}

impl ChildGuard {
    fn new(child: Box<dyn process_wrap::tokio::ChildWrapper>) -> Self {
        Self { child: Some(child) }
    }

    fn as_mut(&mut self) -> &mut dyn process_wrap::tokio::ChildWrapper {
        self.child
            .as_deref_mut()
            .expect("child guard still owns child")
    }

    fn disarm(&mut self) {
        self.child = None;
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.start_kill();
        }
    }
}

pub(crate) struct NetworkCommand(Command);

impl NetworkCommand {
    pub(crate) fn bind_destination(mut self, token: &str, address: &str) -> Self {
        // Use separate environment keys and values so even local paths
        // containing '=' remain a single Git config subsection.
        self.0
            .env("GIT_CONFIG_COUNT", "4")
            .env("GIT_CONFIG_KEY_0", format!("remote.{token}.url"))
            .env("GIT_CONFIG_VALUE_0", token)
            .env("GIT_CONFIG_KEY_1", format!("remote.{token}.pushurl"))
            .env("GIT_CONFIG_VALUE_1", token)
            .env("GIT_CONFIG_KEY_2", format!("url.{address}.insteadOf"))
            .env("GIT_CONFIG_VALUE_2", token)
            .env("GIT_CONFIG_KEY_3", "http.followRedirects")
            .env("GIT_CONFIG_VALUE_3", "false");
        if address.starts_with("https://") {
            // An address-specific value outranks the generic HTTP default.
            self.0
                .env("GIT_CONFIG_COUNT", "5")
                .env(
                    "GIT_CONFIG_KEY_4",
                    format!("http.{address}.followRedirects"),
                )
                .env("GIT_CONFIG_VALUE_4", "false");
        }
        self
    }

    #[cfg(test)]
    pub(crate) fn into_command(self) -> Command {
        self.0
    }
}

pub(crate) async fn run(command: Command, action: &str) -> Result<Output> {
    run_with_deadline(command, action, Some(crate::operation_time::MINIMUM), false).await
}

pub(crate) async fn run_network(command: NetworkCommand, action: &str) -> Result<Output> {
    run_with_deadline(
        command.0,
        action,
        Some(crate::operation_time::MINIMUM),
        true,
    )
    .await
}

#[cfg(test)]
thread_local! {
    pub(crate) static FAIL_PUSH_SETUP: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    pub(crate) static MISSING_PUSH_PROGRAM: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

// Tokio on Unix can return a spawn error after exec, while attaching
// pipes or the reaper. Own the native group before any async setup.
#[cfg(unix)]
struct PushChild {
    child: Option<std::process::Child>,
    reaper: super::query::ReaperHandle,
}

#[cfg(unix)]
impl Drop for PushChild {
    fn drop(&mut self) {
        use rustix::process::{Pid, Signal, kill_process_group};
        if let Some(child) = self.child.take() {
            let _ = kill_process_group(Pid::from_child(&child), Signal::KILL);
            super::query::terminate_and_reap(child, Some(&self.reaper));
        }
    }
}

#[cfg(unix)]
impl PushChild {
    async fn output(mut self) -> Result<Output> {
        let child = self.child.as_mut().context("missing Git child")?;
        let pipe = child.stdout.take().context("missing Git stdout")?;
        let stdout = read_output(tokio::process::ChildStdout::from_std(pipe)?).await?;
        // EOF may precede Git exit. Keep the group owned and the deadline
        // active without blocking the runtime on wait or spawning a waiter.
        let status = loop {
            if let Some(status) = child.try_wait()? {
                break status;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        };
        self.child = None;
        Ok(Output { status, stdout })
    }
}

#[cfg(windows)]
impl ChildGuard {
    async fn output(mut self) -> Result<Output> {
        let pipe = self
            .as_mut()
            .stdout()
            .take()
            .context("missing Git stdout")?;
        let stdout = read_output(pipe).await?;
        let status = self.as_mut().inner_mut().wait().await?;
        self.disarm();
        Ok(Output { status, stdout })
    }
}

/// Own the launched process so the caller can release its local Git
/// transaction before waiting for the remote result.
pub(crate) struct DispatchedPush {
    #[cfg(unix)]
    child: PushChild,
    #[cfg(windows)]
    child: ChildGuard,
    started: Instant,
    action: &'static str,
    _warning: crate::operation_time::Warning,
}

/// The admission callback sees an error from launch only for proven
/// nonlaunch. Report every setup error after native creation outside the
/// callback so the caller counts the launch and retains its durable intent.
pub(crate) fn dispatch_network(
    command: NetworkCommand,
    action: &'static str,
    admit: impl FnOnce(&mut dyn FnMut() -> Result<()>) -> Result<()>,
) -> Result<DispatchedPush> {
    let mut started = Instant::now();
    let warning = crate::operation_time::Warning::start("task-sync Git");
    let limit = crate::operation_time::MINIMUM;
    let mut command = command.0;
    #[cfg(test)]
    if MISSING_PUSH_PROGRAM.take() {
        command = Command::new("");
    }
    command.stderr(Stdio::null());
    #[cfg(unix)]
    let reaper = {
        use std::os::unix::process::CommandExt;
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .process_group(0);
        super::query::ensure_reaper()?
    };
    #[cfg(windows)]
    let mut command = {
        let mut wrapped = crate::task_sync::exchange::confined_command(command);
        wrapped.command_mut().stderr(Stdio::null());
        wrapped
    };
    let mut launched = None;
    admit(&mut || {
        ensure!(launched.is_none(), "duplicate Git launch");
        ensure!(
            started.elapsed() < limit,
            "Git {action} exceeded {} seconds before launch",
            limit.as_secs()
        );
        // Waiting for local admission must not consume Git's transport
        // budget. Keep the pre-launch deadline above as a separate bound.
        started = Instant::now();
        #[cfg(unix)]
        {
            let child = command
                .spawn()
                .with_context(|| format!("start Git {action}"))?;
            launched = Some(Ok::<_, std::io::Error>(PushChild {
                child: Some(child),
                reaper: reaper.clone(),
            }));
        }
        #[cfg(windows)]
        {
            // JobObject creates a suspended child. Count it before the
            // wrapper attaches the job and resumes the process.
            let mut created = false;
            let result = command.spawn_with(|cmd| {
                let child = cmd.spawn()?;
                created = true;
                Ok(child)
            });
            launched = Some(match result {
                Err(error) if !created => {
                    return Err(error).with_context(|| format!("start Git {action}"));
                }
                other => other.map(ChildGuard::new),
            });
        }
        Ok(())
    })?;
    let child = launched
        .context("Git dispatch was not admitted")?
        .with_context(|| format!("configure Git {action}"))?;
    #[cfg(test)]
    if FAIL_PUSH_SETUP.take() {
        anyhow::bail!("failed Git setup after launch");
    }
    Ok(DispatchedPush {
        child,
        started,
        action,
        _warning: warning,
    })
}

impl DispatchedPush {
    pub(crate) async fn finish(self) -> Result<Output> {
        let action = self.action;
        let limit = crate::operation_time::MINIMUM;
        tokio::time::timeout(
            limit.saturating_sub(self.started.elapsed()),
            self.child.output(),
        )
        .await
        .map_err(|_| {
            anyhow!(
                "Git {action} exceeded {} seconds, inspect the data branch before retrying",
                limit.as_secs()
            )
        })?
        .with_context(|| format!("Git {action}"))
    }
}

async fn run_with_deadline(
    command: Command,
    action: &str,
    deadline: Option<Duration>,
    confine_job: bool,
) -> Result<Output> {
    let started = Instant::now();
    let _warning = crate::operation_time::Warning::start("task-sync Git");
    let remaining_after_start = || deadline.map(|limit| limit.saturating_sub(started.elapsed()));
    #[cfg(windows)]
    let mut command = if confine_job {
        let mut command = crate::task_sync::exchange::confined_command(command);
        command.command_mut().stderr(Stdio::null());
        command
    } else {
        wrap_local_command(command, false, remaining_after_start()).await
    };
    #[cfg(unix)]
    let mut command = {
        let _ = confine_job;
        wrap_local_command(command, false, remaining_after_start()).await
    };
    if let Some(limit) = deadline
        && limit.saturating_sub(started.elapsed()).is_zero()
    {
        return Err(anyhow!(
            "Git {action} exceeded {} seconds; inspect the data branch before retrying",
            limit.as_secs()
        ));
    }
    let mut child = ChildGuard::new(
        command
            .spawn()
            .with_context(|| format!("start Git {action}"))?,
    );
    let stdout = child
        .as_mut()
        .stdout()
        .take()
        .context("missing Git stdout")?;
    let run = async {
        let stdout = read_output(stdout).await?;
        // Wait for Git itself without entering the wrapper's blocking job or
        // process-group wait. The wrapper still owns termination on failure.
        let status = child.as_mut().inner_mut().wait().await?;
        Ok::<_, anyhow::Error>(Output { status, stdout })
    };
    let result = match deadline {
        Some(limit) => {
            match tokio::time::timeout(limit.saturating_sub(started.elapsed()), run).await {
                Ok(result) => result.with_context(|| format!("Git {action}")),
                Err(_) => Err(anyhow!(
                    "Git {action} exceeded {} seconds; inspect the data branch before retrying",
                    limit.as_secs()
                )),
            }
        }
        None => run.await.with_context(|| format!("Git {action}")),
    };
    if result.is_ok() {
        child.disarm();
    }
    result
}

async fn read_output(stdout: impl AsyncRead + Unpin) -> Result<Vec<u8>> {
    read_output_limit(stdout, super::MAX_LISTING_BYTES).await
}

async fn read_output_limit(stdout: impl AsyncRead + Unpin, limit: u64) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    stdout
        .take(limit.saturating_add(1))
        .read_to_end(&mut bytes)
        .await?;
    ensure!(bytes.len() as u64 <= limit, "Git output exceeded its bound");
    Ok(bytes)
}

pub(crate) fn network(repository: &Path, args: &[&str]) -> NetworkCommand {
    let mut command = super::configured_command(repository);
    command
        .args(args)
        .env("GIT_ALLOW_PROTOCOL", "file:https:ssh")
        .env("GCM_INTERACTIVE", "Never")
        .env("GIT_SSH_COMMAND", "ssh -o BatchMode=yes")
        .env("LC_ALL", "C");
    NetworkCommand(command)
}

pub(crate) async fn checked(command: Command, action: &str) -> Result<Vec<u8>> {
    let output = run(command, action).await?;
    ensure!(
        output.status.success(),
        "Git {action} failed ({})",
        output.status
    );
    Ok(output.stdout)
}

pub(crate) async fn checked_network(command: NetworkCommand, action: &str) -> Result<Vec<u8>> {
    let output = run_network(command, action).await?;
    ensure!(
        output.status.success(),
        "Git {action} failed ({})",
        output.status
    );
    Ok(output.stdout)
}

#[cfg(test)]
pub(crate) async fn checked_unbounded_local(command: Command, action: &str) -> Result<Vec<u8>> {
    let output = run_with_deadline(command, action, None, false).await?;
    ensure!(
        output.status.success(),
        "Git {action} failed ({})",
        output.status
    );
    Ok(output.stdout)
}

pub(crate) async fn run_with_stdin(
    command: Command,
    stdin_bytes: &[u8],
    action: &str,
) -> Result<Output> {
    run_with_stdin_limit(command, stdin_bytes, super::MAX_LISTING_BYTES, action).await
}

async fn run_with_stdin_limit(
    command: Command,
    stdin_bytes: &[u8],
    max_output_bytes: u64,
    action: &str,
) -> Result<Output> {
    let started = Instant::now();
    let _warning = crate::operation_time::Warning::start("task-sync Git");
    let remaining = crate::operation_time::MINIMUM.saturating_sub(started.elapsed());
    let mut command = wrap_local_command(command, true, Some(remaining)).await;
    if crate::operation_time::MINIMUM
        .saturating_sub(started.elapsed())
        .is_zero()
    {
        return Err(anyhow!(
            "Git {action} exceeded 60 seconds; inspect the data branch before retrying"
        ));
    }
    let mut child = ChildGuard::new(
        command
            .spawn()
            .with_context(|| format!("start Git {action}"))?,
    );
    let mut stdin = child.as_mut().stdin().take().context("missing Git stdin")?;
    let stdout = child
        .as_mut()
        .stdout()
        .take()
        .context("missing Git stdout")?;
    let run = async {
        let write = async {
            stdin.write_all(stdin_bytes).await?;
            stdin.shutdown().await?;
            drop(stdin);
            Ok::<_, anyhow::Error>(())
        };
        let ((), stdout) = tokio::try_join!(write, read_output_limit(stdout, max_output_bytes))?;
        let status = child.as_mut().inner_mut().wait().await?;
        Ok::<_, anyhow::Error>(Output { status, stdout })
    };
    let result = match tokio::time::timeout(
        crate::operation_time::MINIMUM.saturating_sub(started.elapsed()),
        run,
    )
    .await
    {
        Ok(result) => result.with_context(|| format!("Git {action}")),
        Err(_) => Err(anyhow!(
            "Git {action} exceeded 60 seconds; inspect the data branch before retrying"
        )),
    };
    if result.is_ok() {
        child.disarm();
    }
    result
}

pub(crate) async fn checked_with_stdin(
    command: Command,
    stdin_bytes: &[u8],
    action: &str,
) -> Result<Vec<u8>> {
    checked_with_stdin_limit(command, stdin_bytes, super::MAX_LISTING_BYTES, action).await
}

pub(crate) async fn checked_with_stdin_limit(
    command: Command,
    stdin_bytes: &[u8],
    max_output_bytes: u64,
    action: &str,
) -> Result<Vec<u8>> {
    let output = run_with_stdin_limit(command, stdin_bytes, max_output_bytes, action).await?;
    ensure!(
        output.status.success(),
        "Git {action} failed ({})",
        output.status
    );
    Ok(output.stdout)
}

pub(crate) fn oid(bytes: &[u8]) -> Result<String> {
    let oid = std::str::from_utf8(bytes)?.trim();
    crate::task_sync::ledger::oid(oid)?;
    Ok(oid.to_owned())
}

/// Wrap a local Git command for bounded cancellation.
///
/// On Windows, `process_wrap::tokio::JobObject` spawns suspended and takes a
/// system-wide `TH32CS_SNAPTHREAD` snapshot to resume the child thread, which
/// adds heavy per-spawn latency and kernel contention under parallel tests.
/// However, `git.exe` in Git for Windows's `cmd\` directory is a launcher shim
/// that spawns the real `git.exe` as a child process, so single-process
/// cancellation is only sound when we prove we are launching the actual core
/// `git.exe` directly, confirm no pre-`PATH` Git executable would be selected
/// by `Command::new("git")`, AND verify the command is a hardened local C
/// built-in that will not spawn descendants. Any other invocation (wrappers,
/// custom `PATH`, pre-`PATH` Git, network transports, `merge`, worktree
/// checkouts, or unrecognized commands) falls back to full `JobObject`
/// confinement. Discovery probes themselves run asynchronously through the
/// bounded `JobObject` runner under the caller's remaining deadline.
pub(crate) async fn wrap_local_command(
    command: Command,
    pipe_stdin: bool,
    remaining: Option<Duration>,
) -> process_wrap::tokio::CommandWrap {
    #[cfg(windows)]
    {
        if let Some(wrapped) = try_direct_windows_local_git(&command, pipe_stdin, remaining).await {
            return wrapped;
        }
        let mut wrapped = crate::task_sync::exchange::confined_command(command);
        wrapped
            .command_mut()
            .stdin(if pipe_stdin {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stderr(Stdio::null());
        wrapped
    }
    #[cfg(unix)]
    {
        use process_wrap::tokio::{CommandWrap, ProcessGroup};
        let _ = remaining;
        let mut command = command;
        command
            .stdin(if pipe_stdin {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut wrapped = CommandWrap::from(tokio::process::Command::from(command));
        wrapped.wrap(ProcessGroup::leader());
        wrapped
    }
}

/// Returns `true` only when `command` targets `"git"` without a custom `PATH`
/// or `GIT_EXEC_PATH`, carries all local hardening `-c` overrides without
/// re-enabling hooks/monitors/protocols/credentials/filters/drivers/signers,
/// and invokes an allowlisted local C built-in that never spawns descendants.
#[cfg(any(windows, test))]
fn is_direct_local_builtin(command: &Command) -> bool {
    if command.get_program() != OsStr::new("git") {
        return false;
    }
    for (key, value) in command.get_envs() {
        let Some(key) = key.to_str() else {
            return false;
        };
        if key.eq_ignore_ascii_case("PATH")
            || key.eq_ignore_ascii_case("GIT_EXEC_PATH")
            || key.eq_ignore_ascii_case("GIT_SSH")
            || key.eq_ignore_ascii_case("GIT_SSH_COMMAND")
            || key.eq_ignore_ascii_case("GIT_EXTERNAL_DIFF")
        {
            return false;
        }
        if key.eq_ignore_ascii_case("GIT_ALLOW_PROTOCOL")
            && value.is_some_and(|val| !val.is_empty())
        {
            return false;
        }
    }

    let mut has_fsmonitor_off = false;
    let mut has_hooks_off = false;
    let mut has_protocol_never = false;
    let mut has_credential_off = false;

    let mut args = command.get_args();
    let mut subcommand: Option<&str> = None;
    let mut subcommand_args: Vec<&str> = Vec::new();

    while let Some(arg) = args.next() {
        let Some(arg) = arg.to_str() else {
            return false;
        };
        if subcommand.is_some() {
            subcommand_args.push(arg);
            continue;
        }
        match arg {
            "--no-pager" | "--no-optional-locks" | "--no-replace-objects" => {}
            "-C" | "--git-dir" | "--work-tree" => {
                if args.next().is_none() {
                    return false;
                }
            }
            s if s.starts_with("--git-dir=") || s.starts_with("--work-tree=") => {}
            "-c" => {
                let Some(kv) = args.next().and_then(OsStr::to_str) else {
                    return false;
                };
                let Some((raw_key, value)) = kv.split_once('=') else {
                    return false;
                };
                let key = raw_key.to_ascii_lowercase();
                match key.as_str() {
                    "core.fsmonitor" => has_fsmonitor_off = value.is_empty() || value == "false",
                    "core.hookspath" => has_hooks_off = value.is_empty(),
                    "protocol.allow" => has_protocol_never = value.eq_ignore_ascii_case("never"),
                    "credential.helper" => has_credential_off = value.is_empty(),
                    k if k.starts_with("alias.")
                        || k.starts_with("filter.")
                        || k.starts_with("diff.")
                        || k.starts_with("merge.")
                        || k.starts_with("gpg.")
                        || k == "core.pager"
                        || k == "core.sshcommand"
                        || k == "core.editor"
                        || k == "commit.gpgsign" =>
                    {
                        return false;
                    }
                    _ => {}
                }
            }
            s if s.starts_with('-') => return false,
            cmd => subcommand = Some(cmd),
        }
    }

    if !(has_fsmonitor_off && has_hooks_off && has_protocol_never && has_credential_off) {
        return false;
    }

    match subcommand {
        Some(
            "cat-file" | "check-ignore" | "check-ref-format" | "diff-tree" | "fast-import"
            | "for-each-ref" | "ls-files" | "ls-tree" | "merge-base" | "merge-tree" | "rev-parse"
            | "show-ref" | "symbolic-ref" | "update-index" | "update-ref" | "write-tree",
        ) => true,
        Some("commit-tree") => subcommand_args.contains(&"--no-gpg-sign"),
        Some("read-tree") => !subcommand_args.iter().any(|arg| {
            matches!(*arg, "-u" | "-m" | "--reset")
                || arg.starts_with("--prefix=")
                || (arg.starts_with('-') && !arg.starts_with("--") && arg.contains(['u', 'm']))
        }),
        _ => false,
    }
}

#[cfg(windows)]
const EXEC_PATH_OUTPUT_LIMIT: u64 = 64 * 1024;

#[cfg(windows)]
const MAX_DISCOVERY_FS_THREADS: usize = 8;

/// Cap optional Windows direct-Git discovery well below the 60-second Git
/// operation deadline so a stalled filesystem or probe always falls back to
/// the normal confined `JobObject` runner with ample execution budget left.
#[cfg(windows)]
const DISCOVERY_BUDGET_CAP: Duration = Duration::from_secs(2);

/// Returns `Some(budget)` for optional discovery when the caller has enough
/// remaining budget to spare `DISCOVERY_BUDGET_CAP` and still run the confined
/// `JobObject` fallback, or `None` to skip optional discovery immediately.
#[cfg(windows)]
fn optional_discovery_budget(remaining: Option<Duration>) -> Option<Duration> {
    match remaining {
        Some(limit) if limit <= DISCOVERY_BUDGET_CAP => None,
        Some(_) | None => Some(DISCOVERY_BUDGET_CAP),
    }
}

#[cfg(windows)]
fn is_absolute_local_drive_path(path: &Path) -> bool {
    use std::path::{Component, Prefix};
    let mut components = path.components();
    matches!(
        (components.next(), components.next()),
        (Some(Component::Prefix(prefix)), Some(Component::RootDir))
            if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
    )
}

#[cfg(windows)]
fn dir_has_windows_git_exe(dir: &Path) -> bool {
    std::fs::metadata(dir.join("git.exe")).is_ok_and(|meta| meta.is_file())
}

#[cfg(windows)]
fn windows_pre_path_dirs() -> Option<Vec<std::path::PathBuf>> {
    let exe_dir = std::env::current_exe().ok()?.parent()?.to_path_buf();
    let system_root = std::env::var_os("SystemRoot").or_else(|| std::env::var_os("WINDIR"))?;
    if system_root.is_empty() {
        return None;
    }
    let root = std::path::PathBuf::from(&system_root);
    Some(vec![
        exe_dir,
        root.join("System32"),
        root.join("System"),
        root,
    ])
}

/// Run an optional Windows discovery filesystem check off the Tokio runtime on
/// a bounded pool of detached OS threads so a stalled mapped drive neither
/// blocks async workers nor holds `tokio::runtime::Runtime::drop` during CLI
/// shutdown.
#[cfg(windows)]
async fn run_bounded_fs<T: Send + 'static>(
    remaining: Option<Duration>,
    work: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    run_bounded_fs_with_spawner(remaining, work, |task| {
        std::thread::Builder::new()
            .name("engram-git-discover".to_owned())
            .spawn(task)
            .is_ok()
    })
    .await
}

#[cfg(windows)]
async fn run_bounded_fs_with_spawner<T: Send + 'static>(
    remaining: Option<Duration>,
    work: impl FnOnce() -> T + Send + 'static,
    spawn: impl FnOnce(Box<dyn FnOnce() + Send>) -> bool,
) -> Option<T> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static ACTIVE_THREADS: AtomicUsize = AtomicUsize::new(0);

    struct ActiveGuard;
    impl Drop for ActiveGuard {
        fn drop(&mut self) {
            ACTIVE_THREADS.fetch_sub(1, Ordering::AcqRel);
        }
    }

    if let Some(limit) = remaining
        && limit.is_zero()
    {
        return None;
    }
    let mut current = ACTIVE_THREADS.load(Ordering::Acquire);
    loop {
        if current >= MAX_DISCOVERY_FS_THREADS {
            return None;
        }
        match ACTIVE_THREADS.compare_exchange_weak(
            current,
            current + 1,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => break,
            Err(observed) => current = observed,
        }
    }
    let guard = ActiveGuard;
    let (tx, rx) = tokio::sync::oneshot::channel();
    let task: Box<dyn FnOnce() + Send> = Box::new(move || {
        let _guard = guard;
        let _ = tx.send(work());
    });
    if !spawn(task) {
        return None;
    }
    match remaining {
        Some(limit) => tokio::time::timeout(limit, rx).await.ok()?.ok(),
        None => rx.await.ok(),
    }
}

#[cfg(windows)]
#[derive(Clone, Debug, PartialEq, Eq)]
struct LocatedWindowsGit {
    canonical_path: std::path::PathBuf,
    file_len: u64,
    modified: Option<std::time::SystemTime>,
}

#[cfg(windows)]
fn verify_live_core_git(expected: &LocatedWindowsGit) -> bool {
    if !is_absolute_local_drive_path(&expected.canonical_path) {
        return false;
    }
    let Ok(meta) = std::fs::symlink_metadata(&expected.canonical_path) else {
        return false;
    };
    meta.is_file() && meta.len() == expected.file_len && meta.modified().ok() == expected.modified
}

/// Locate the exact `git.exe` that Rust's `Command::new("git")` resolves on
/// Windows (searching only `git.exe` across pre-`PATH` directories and `PATH`),
/// returning `None` whenever a pre-`PATH` directory holds `git.exe`, or any
/// inspected directory is not an absolute local-drive path (such as a UNC share
/// or drive-relative entry).
#[cfg(windows)]
fn locate_windows_git_on_disk(
    pre_path_dirs: &[std::path::PathBuf],
    path_env: &OsStr,
) -> Option<LocatedWindowsGit> {
    use std::path::PathBuf;

    for dir in pre_path_dirs {
        if !is_absolute_local_drive_path(dir) || dir_has_windows_git_exe(dir) {
            return None;
        }
    }

    let mut found_git: Option<PathBuf> = None;
    for dir in std::env::split_paths(path_env) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        if !is_absolute_local_drive_path(&dir) {
            return None;
        }
        let candidate = dir.join("git.exe");
        if std::fs::metadata(&candidate).is_ok_and(|meta| meta.is_file()) {
            found_git = Some(candidate);
            break;
        }
    }
    let canonical_path = std::fs::canonicalize(found_git?).ok()?;
    if !is_absolute_local_drive_path(&canonical_path) {
        return None;
    }
    let meta = std::fs::metadata(&canonical_path).ok()?;
    if !meta.is_file() {
        return None;
    }
    Some(LocatedWindowsGit {
        canonical_path,
        file_len: meta.len(),
        modified: meta.modified().ok(),
    })
}

#[cfg(windows)]
async fn try_direct_windows_local_git(
    command: &Command,
    pipe_stdin: bool,
    remaining: Option<Duration>,
) -> Option<process_wrap::tokio::CommandWrap> {
    use process_wrap::tokio::{CommandWrap, CreationFlags, KillOnDrop};
    use windows::Win32::System::Threading::CREATE_NO_WINDOW;

    if !is_direct_local_builtin(command) {
        return None;
    }
    let discovery_budget = optional_discovery_budget(remaining)?;
    let direct_git = resolve_direct_windows_git(Some(discovery_budget)).await?;
    let mut rebuilt = tokio::process::Command::new(&direct_git);
    rebuilt.args(command.get_args());
    if let Some(dir) = command.get_current_dir() {
        rebuilt.current_dir(dir);
    }
    for (key, value) in command.get_envs() {
        match value {
            Some(value) => {
                rebuilt.env(key, value);
            }
            None => {
                rebuilt.env_remove(key);
            }
        }
    }
    rebuilt
        .stdin(if pipe_stdin {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut wrapped = CommandWrap::from(rebuilt);
    wrapped
        .wrap(CreationFlags(CREATE_NO_WINDOW))
        .wrap(KillOnDrop);
    Some(wrapped)
}

#[cfg(windows)]
#[derive(Debug, PartialEq, Eq)]
enum DiscoveryOutcome {
    Resolved(Option<LocatedWindowsGit>),
    Indeterminate,
}

#[cfg(windows)]
async fn resolve_direct_windows_git(remaining: Option<Duration>) -> Option<std::path::PathBuf> {
    use std::sync::{Mutex, OnceLock};
    type CachedProbe = Option<(LocatedWindowsGit, Option<LocatedWindowsGit>)>;
    static CACHE: OnceLock<Mutex<CachedProbe>> = OnceLock::new();
    static PROBE_GATE: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();

    let started = Instant::now();
    let rem = || remaining.map(|limit| limit.saturating_sub(started.elapsed()));
    let pre_path_dirs = windows_pre_path_dirs()?;
    let current_path = std::env::var_os("PATH")?;

    let cache = CACHE.get_or_init(|| Mutex::new(None));
    let cached_snapshot = cache.lock().ok().and_then(|guard| guard.clone());

    // Re-verify BOTH the live Windows executable search result AND any cached
    // companion core `git.exe` on every call inside a deadline-bounded detached
    // OS thread so new pre-PATH installs, PATH changes, or companion repairs
    // take effect immediately without delaying Tokio runtime shutdown.
    let (located, cached_direct_valid) = run_bounded_fs(rem(), move || {
        let located = locate_windows_git_on_disk(&pre_path_dirs, &current_path)?;
        let direct_valid = match cached_snapshot {
            Some((ref cached_launcher, Some(ref cached_direct))) if cached_launcher == &located => {
                verify_live_core_git(cached_direct).then(|| Some(cached_direct.clone()))
            }
            Some((ref cached_launcher, None)) if cached_launcher == &located => Some(None),
            _ => None,
        };
        Some((located, direct_valid))
    })
    .await??;

    if let Some(valid_direct) = cached_direct_valid {
        return valid_direct.map(|entry| entry.canonical_path);
    }

    let probe_gate = PROBE_GATE.get_or_init(|| tokio::sync::Mutex::new(()));
    let _probe_guard = match rem() {
        Some(limit) => {
            if limit.is_zero() {
                return None;
            }
            tokio::time::timeout(limit, probe_gate.lock()).await.ok()?
        }
        None => probe_gate.lock().await,
    };
    let rechecked_snapshot = cache.lock().ok().and_then(|guard| guard.clone());
    if let Some((cached_launcher, cached_direct)) = rechecked_snapshot
        && cached_launcher == located
    {
        match cached_direct {
            Some(direct) => {
                let direct_check = direct.clone();
                if run_bounded_fs(rem(), move || verify_live_core_git(&direct_check))
                    .await
                    .unwrap_or(false)
                {
                    return Some(direct.canonical_path);
                }
            }
            None => return None,
        }
    }

    match probe_direct_windows_git(&located.canonical_path, rem()).await {
        DiscoveryOutcome::Resolved(resolved) => {
            if let Ok(mut guard) = cache.lock() {
                *guard = Some((located, resolved.clone()));
            }
            resolved.map(|entry| entry.canonical_path)
        }
        DiscoveryOutcome::Indeterminate => None,
    }
}

#[cfg(windows)]
#[derive(Debug, PartialEq, Eq)]
enum ExecPathOutcome {
    Resolved(Option<std::path::PathBuf>),
    Indeterminate,
}

#[cfg(windows)]
async fn probe_exec_path_confined(program: &Path, remaining: Option<Duration>) -> ExecPathOutcome {
    let started = Instant::now();
    let rem = || remaining.map(|limit| limit.saturating_sub(started.elapsed()));
    if let Some(limit) = remaining
        && limit.is_zero()
    {
        return ExecPathOutcome::Indeterminate;
    }
    let mut cmd = Command::new(program);
    cmd.arg("--exec-path");
    let mut wrapped = crate::task_sync::exchange::confined_command(cmd);
    wrapped.command_mut().stderr(Stdio::null());
    let Ok(child) = wrapped.spawn() else {
        return ExecPathOutcome::Indeterminate;
    };
    let mut child = ChildGuard::new(child);
    let Some(stdout) = child.as_mut().stdout().take() else {
        return ExecPathOutcome::Indeterminate;
    };
    let run = async {
        let bytes = read_output_limit(stdout, EXEC_PATH_OUTPUT_LIMIT).await?;
        let status = child.as_mut().inner_mut().wait().await?;
        Ok::<_, anyhow::Error>((status, bytes))
    };
    let outcome = match rem() {
        Some(limit) => match tokio::time::timeout(limit, run).await {
            Ok(Ok(value)) => Some(value),
            Ok(Err(_)) | Err(_) => None,
        },
        None => run.await.ok(),
    };
    let Some((status, bytes)) = outcome else {
        return ExecPathOutcome::Indeterminate;
    };
    child.disarm();
    if !status.success() {
        return ExecPathOutcome::Resolved(None);
    }
    let Ok(raw) = std::str::from_utf8(&bytes) else {
        return ExecPathOutcome::Resolved(None);
    };
    let raw = raw.trim();
    if raw.is_empty() {
        return ExecPathOutcome::Resolved(None);
    }
    let raw_path = std::path::PathBuf::from(raw);
    if !is_absolute_local_drive_path(&raw_path) {
        return ExecPathOutcome::Resolved(None);
    }
    let Some(canonical) =
        run_bounded_fs(rem(), move || std::fs::canonicalize(&raw_path).ok()).await
    else {
        return ExecPathOutcome::Indeterminate;
    };
    match canonical {
        Some(path) if is_absolute_local_drive_path(&path) => ExecPathOutcome::Resolved(Some(path)),
        _ => ExecPathOutcome::Resolved(None),
    }
}

#[cfg(any(windows, test))]
fn classify_windows_git_install(found_git: &Path, exec_path: &Path, direct_git: &Path) -> bool {
    let Some(git_core_name) = exec_path.file_name().and_then(OsStr::to_str) else {
        return false;
    };
    let Some(libexec_name) = exec_path
        .parent()
        .and_then(Path::file_name)
        .and_then(OsStr::to_str)
    else {
        return false;
    };
    if !git_core_name.eq_ignore_ascii_case("git-core")
        || !libexec_name.eq_ignore_ascii_case("libexec")
    {
        return false;
    }
    if direct_git == found_git {
        return true;
    }
    if let Some(found_dir) = found_git.parent()
        && let Some(found_dir_name) = found_dir.file_name().and_then(OsStr::to_str)
        && let Some(found_root) = found_dir.parent()
    {
        if found_dir_name.eq_ignore_ascii_case("cmd") {
            exec_path.starts_with(found_root)
        } else if found_dir_name.eq_ignore_ascii_case("bin") {
            exec_path.parent().and_then(Path::parent) == Some(found_root)
        } else {
            false
        }
    } else {
        false
    }
}

#[cfg(windows)]
async fn probe_direct_windows_git(
    found_git: &Path,
    remaining: Option<Duration>,
) -> DiscoveryOutcome {
    let started = Instant::now();
    let rem = || remaining.map(|limit| limit.saturating_sub(started.elapsed()));

    let exec_path = match probe_exec_path_confined(found_git, rem()).await {
        ExecPathOutcome::Resolved(Some(path)) => path,
        ExecPathOutcome::Resolved(None) => return DiscoveryOutcome::Resolved(None),
        ExecPathOutcome::Indeterminate => return DiscoveryOutcome::Indeterminate,
    };

    let direct_git_raw = exec_path.join("git.exe");
    let Some(direct_git_opt) = run_bounded_fs(rem(), move || {
        let sym_meta = std::fs::symlink_metadata(&direct_git_raw).ok()?;
        if !sym_meta.is_file() {
            return None;
        }
        let canonical = std::fs::canonicalize(&direct_git_raw).ok()?;
        if !is_absolute_local_drive_path(&canonical) {
            return None;
        }
        let meta = std::fs::symlink_metadata(&canonical).ok()?;
        if !meta.is_file() {
            return None;
        }
        Some(LocatedWindowsGit {
            canonical_path: canonical,
            file_len: meta.len(),
            modified: meta.modified().ok(),
        })
    })
    .await
    else {
        return DiscoveryOutcome::Indeterminate;
    };
    let Some(direct_git) = direct_git_opt else {
        return DiscoveryOutcome::Resolved(None);
    };
    if !classify_windows_git_install(found_git, &exec_path, &direct_git.canonical_path) {
        return DiscoveryOutcome::Resolved(None);
    }

    // Confirm the core executable runs directly and reports the exact same
    // canonical exec-path.
    match probe_exec_path_confined(&direct_git.canonical_path, rem()).await {
        ExecPathOutcome::Resolved(Some(direct_exec_path)) if direct_exec_path == exec_path => {
            DiscoveryOutcome::Resolved(Some(direct_git))
        }
        ExecPathOutcome::Resolved(_) => DiscoveryOutcome::Resolved(None),
        ExecPathOutcome::Indeterminate => DiscoveryOutcome::Indeterminate,
    }
}

#[cfg(all(windows, test))]
async fn resolve_direct_windows_git_with_dirs(
    pre_path_dirs: &[std::path::PathBuf],
    path_env: Option<&OsStr>,
    remaining: Option<Duration>,
) -> DiscoveryOutcome {
    let started = Instant::now();
    let rem = || remaining.map(|limit| limit.saturating_sub(started.elapsed()));
    let Some(path_env) = path_env.map(OsStr::to_os_string) else {
        return DiscoveryOutcome::Resolved(None);
    };
    let pre_dirs = pre_path_dirs.to_vec();
    let Some(located) = run_bounded_fs(rem(), move || {
        locate_windows_git_on_disk(&pre_dirs, &path_env)
    })
    .await
    else {
        return DiscoveryOutcome::Indeterminate;
    };
    let Some(located) = located else {
        return DiscoveryOutcome::Resolved(None);
    };
    probe_direct_windows_git(&located.canonical_path, rem()).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_local_builtin_allowlist_accepts_hardened_builtins_and_rejects_descendant_paths() {
        let repo = Path::new(".");
        assert!(is_direct_local_builtin(&super::super::command(
            repo,
            &[
                "-c",
                "core.filesRefLockTimeout=0",
                "update-ref",
                "--no-deref",
                "--stdin",
                "-z",
            ],
        )));
        assert!(is_direct_local_builtin(&super::super::command(
            repo,
            &["commit-tree", "--no-gpg-sign", "abc", "-m", "msg"],
        )));
        assert!(is_direct_local_builtin(&super::super::command(
            repo,
            &["read-tree", "abc"],
        )));

        // Commands that may spawn helpers, filters, signers, or transports must
        // stay on full JobObject confinement.
        assert!(!is_direct_local_builtin(&super::super::command(
            repo,
            &["merge", "--no-commit", "--no-ff", "abc"],
        )));
        assert!(!is_direct_local_builtin(&super::super::command(
            repo,
            &["read-tree", "--reset", "-u", "HEAD"],
        )));
        assert!(!is_direct_local_builtin(&super::super::command(
            repo,
            &["commit-tree", "abc", "-m", "msg"],
        )));
        assert!(!is_direct_local_builtin(&super::super::command(
            repo,
            &["status", "--porcelain=v1"],
        )));
        assert!(!is_direct_local_builtin(
            &network(repo, &["fetch", "origin", "abc"]).into_command()
        ));
        assert!(!is_direct_local_builtin(&super::super::command(
            repo,
            &["-c", "filter.custom.clean=cat", "rev-parse", "HEAD"],
        )));
        let mut custom_path = super::super::command(repo, &["rev-parse", "HEAD"]);
        custom_path.env("PATH", "C:\\custom");
        assert!(!is_direct_local_builtin(&custom_path));
    }

    #[test]
    fn classify_windows_git_install_accepts_matching_core_and_rejects_shims() {
        let exec = Path::new("C:/Git/mingw64/libexec/git-core");
        let direct = Path::new("C:/Git/mingw64/libexec/git-core/git.exe");
        assert!(classify_windows_git_install(
            Path::new("C:/Git/cmd/git.exe"),
            exec,
            direct
        ));
        assert!(classify_windows_git_install(
            Path::new("C:/Git/mingw64/bin/git.exe"),
            exec,
            direct
        ));
        assert!(classify_windows_git_install(direct, exec, direct));

        // Third-party shim directories and mismatched roots must fall back to
        // JobObject confinement.
        assert!(!classify_windows_git_install(
            Path::new("C:/Git/shims/git.exe"),
            exec,
            direct
        ));
        assert!(!classify_windows_git_install(
            Path::new("C:/OtherGit/cmd/git.exe"),
            exec,
            direct
        ));
        assert!(!classify_windows_git_install(
            Path::new("C:/Git/cmd/git.exe"),
            Path::new("C:/Git/cmd"),
            Path::new("C:/Git/cmd/git.exe")
        ));
    }

    #[cfg(windows)]
    #[test]
    fn absolute_local_drive_path_rejects_unc_device_relative_and_drive_relative() {
        assert!(is_absolute_local_drive_path(Path::new(
            r"C:\Program Files\Git\cmd"
        )));
        assert!(is_absolute_local_drive_path(Path::new(
            "C:/Program Files/Git/cmd"
        )));
        assert!(is_absolute_local_drive_path(Path::new(
            r"\\?\C:\Program Files\Git\cmd"
        )));

        assert!(!is_absolute_local_drive_path(Path::new(
            r"\\server\share\bin"
        )));
        assert!(!is_absolute_local_drive_path(Path::new(
            r"\\?\UNC\server\share\bin"
        )));
        assert!(!is_absolute_local_drive_path(Path::new(r"\\.\pipe\git")));
        assert!(!is_absolute_local_drive_path(Path::new("Z:tools")));
        assert!(!is_absolute_local_drive_path(Path::new(r".\bin")));
        assert!(!is_absolute_local_drive_path(Path::new("")));
    }

    #[cfg(windows)]
    #[test]
    fn resolve_direct_windows_git_respects_pre_path_shims_core_revalidation_and_zero_budget() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let home = crate::test_support::temp_home().unwrap();

        // Optional discovery budget must stay capped well below the 60s
        // operational deadline and skip discovery when remaining budget is
        // already at or below the cap.
        assert_eq!(
            optional_discovery_budget(Some(Duration::from_secs(60))),
            Some(DISCOVERY_BUDGET_CAP)
        );
        assert_eq!(optional_discovery_budget(Some(DISCOVERY_BUDGET_CAP)), None);
        assert_eq!(optional_discovery_budget(Some(Duration::ZERO)), None);

        // Exhausted budget must not even submit a spawn request to the
        // blocking worker boundary (verified synchronously at spawn time).
        let spawn_submissions = Arc::new(AtomicUsize::new(0));
        let submissions_clone = Arc::clone(&spawn_submissions);
        let zero_result = rt.block_on(run_bounded_fs_with_spawner(
            Some(Duration::ZERO),
            || 1usize,
            move |_task| {
                submissions_clone.fetch_add(1, Ordering::SeqCst);
                false
            },
        ));
        assert_eq!(zero_result, None);
        assert_eq!(
            spawn_submissions.load(Ordering::SeqCst),
            0,
            "exhausted deadline must return before submitting any worker thread"
        );

        // Companion core git.exe cache revalidation must reject size changes and
        // missing executables immediately.
        let fake_core = home.path().join("fake-core-git.exe");
        std::fs::write(&fake_core, b"v1-binary").unwrap();
        let canonical_core = std::fs::canonicalize(&fake_core).unwrap();
        let meta = std::fs::symlink_metadata(&canonical_core).unwrap();
        let recorded = LocatedWindowsGit {
            canonical_path: canonical_core,
            file_len: meta.len(),
            modified: meta.modified().ok(),
        };
        assert!(verify_live_core_git(&recorded));
        std::fs::write(&fake_core, b"v2-replaced-binary").unwrap();
        assert!(
            !verify_live_core_git(&recorded),
            "replaced companion core executable must invalidate positive cache hit"
        );
        std::fs::remove_file(&fake_core).unwrap();
        assert!(
            !verify_live_core_git(&recorded),
            "deleted companion core executable must invalidate positive cache hit"
        );

        // When the ambient host selects direct execution, it must point to the
        // core libexec/git-core/git.exe binary; fallback hosts returning None
        // are equally valid.
        if let Some(direct) = rt.block_on(resolve_direct_windows_git(Some(Duration::from_secs(30))))
        {
            assert_eq!(
                direct
                    .file_name()
                    .and_then(OsStr::to_str)
                    .map(str::to_ascii_lowercase),
                Some("git.exe".to_owned())
            );
            assert_eq!(
                direct
                    .parent()
                    .and_then(Path::file_name)
                    .and_then(OsStr::to_str)
                    .map(str::to_ascii_lowercase),
                Some("git-core".to_owned())
            );
        }

        // A non-local/UNC PATH entry earlier in PATH must cleanly refuse direct
        // launch before inspecting disk.
        let unc_path = std::ffi::OsString::from(r"\\engram-nonexistent-host.invalid\share\bin");
        assert_eq!(
            rt.block_on(resolve_direct_windows_git_with_dirs(
                &[],
                Some(unc_path.as_os_str()),
                Some(Duration::from_secs(10)),
            )),
            DiscoveryOutcome::Resolved(None),
            "UNC PATH entry must fall back to JobObject confinement"
        );

        // A git.exe in a pre-PATH directory (e.g. adjacent to engram.exe) must
        // refuse direct launch so direct and confined paths never diverge.
        let pre_dir = home.path().join("exe-dir");
        std::fs::create_dir_all(&pre_dir).unwrap();
        std::fs::write(pre_dir.join("git.exe"), b"stub").unwrap();
        assert_eq!(
            rt.block_on(resolve_direct_windows_git_with_dirs(
                &[pre_dir],
                std::env::var_os("PATH").as_deref(),
                Some(Duration::from_secs(10)),
            )),
            DiscoveryOutcome::Resolved(None),
            "pre-PATH git.exe must fall back to JobObject confinement"
        );

        // Zero remaining deadline must abort discovery without launching any
        // synthetic executable.
        let fake_bin = home.path().join("fake-git-bin");
        std::fs::create_dir_all(&fake_bin).unwrap();
        std::fs::write(fake_bin.join("git.exe"), b"not-a-valid-pe").unwrap();
        assert_eq!(
            rt.block_on(resolve_direct_windows_git_with_dirs(
                &[],
                Some(fake_bin.as_os_str()),
                Some(Duration::ZERO),
            )),
            DiscoveryOutcome::Indeterminate,
            "zero remaining budget must abort discovery before scheduling work"
        );
    }
}
