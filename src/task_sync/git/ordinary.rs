//! Bounded Git commands for ordinary folder sync.

use anyhow::{Context, Result, anyhow, ensure};
use std::{
    path::Path,
    process::{Command, ExitStatus, Stdio},
    time::Instant,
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

pub(crate) async fn run(command: Command, action: &str) -> Result<Output> {
    run_with_deadline(command, action, Some(crate::operation_time::MINIMUM)).await
}

async fn run_with_deadline(
    mut command: Command,
    action: &str,
    deadline: Option<std::time::Duration>,
) -> Result<Output> {
    let started = Instant::now();
    command.stdout(Stdio::piped()).stderr(Stdio::null());
    #[cfg(windows)]
    let mut command = {
        let mut command = crate::task_sync::exchange::confined_command(command);
        command.command_mut().stderr(Stdio::null());
        command
    };
    #[cfg(unix)]
    let mut command = {
        use process_wrap::tokio::{CommandWrap, ProcessGroup};
        let mut command = CommandWrap::from(tokio::process::Command::from(command));
        command.wrap(ProcessGroup::leader());
        command
    };
    let _warning = crate::operation_time::Warning::start("task-sync Git");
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

pub(crate) fn network(repository: &Path, args: &[&str]) -> Command {
    let mut command = super::configured_command(repository);
    command
        .args(args)
        .env("GIT_ALLOW_PROTOCOL", "file:https:ssh")
        .env("GCM_INTERACTIVE", "Never")
        .env("GIT_SSH_COMMAND", "ssh -o BatchMode=yes")
        .env("LC_ALL", "C");
    command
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

#[cfg(test)]
pub(crate) async fn checked_unbounded(command: Command, action: &str) -> Result<Vec<u8>> {
    let output = run_with_deadline(command, action, None).await?;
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
    mut command: Command,
    stdin_bytes: &[u8],
    max_output_bytes: u64,
    action: &str,
) -> Result<Output> {
    let started = Instant::now();
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    let mut command = {
        let mut command = crate::task_sync::exchange::confined_command(command);
        command
            .command_mut()
            .stdin(Stdio::piped())
            .stderr(Stdio::null());
        command
    };
    #[cfg(unix)]
    let mut command = {
        use process_wrap::tokio::{CommandWrap, ProcessGroup};
        let mut command = CommandWrap::from(tokio::process::Command::from(command));
        command.wrap(ProcessGroup::leader());
        command
    };
    let _warning = crate::operation_time::Warning::start("task-sync Git");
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
