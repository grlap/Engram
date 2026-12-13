//! One launch owns its process tree and bounds its output. Cleanup is requested
//! on every exit path of the launch: root exit,
//! cancellation, deadline, output or pipe failure, and a dropped future.
//!
//! Windows places Git in a kill-on-close job. Unix starts Git as the leader of
//! a new session and verifies cleanup of that group, returning a typed failure
//! when termination cannot be proved. A descendant that starts its own session
//! or moves to another group leaves Engram's ownership. The runner settles
//! by the operation deadline plus its cleanup allowance. The Unix group can
//! outlive an abrupt Engram exit.

use super::{Cancellation, RunError, RunLimits, RunOutput};
use std::{
    process::Command,
    time::{Duration, Instant},
};
use tokio::io::{AsyncRead, AsyncReadExt};

#[cfg(windows)]
mod job;
#[cfg(windows)]
use job as platform;
#[cfg(windows)]
pub(crate) use job::confined_command;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod session;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use session as platform;
#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
pub(super) use session::{SETUP_FAILURE, fail_for, no_live_members};

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(super) fn drain(reported: Option<u64>) -> Result<(), RunError> {
    session::drain(reported)
}

pub(super) async fn execute(
    command: Command,
    limits: RunLimits,
    cancel: &Cancellation,
    allow_missing_config: bool,
) -> Result<RunOutput, RunError> {
    execute_sanitized(
        command,
        limits,
        cancel,
        allow_missing_config,
        #[cfg(test)]
        TestDeadline::Request,
    )
    .await
}

pub(super) async fn execute_sanitized(
    command: Command,
    limits: RunLimits,
    cancel: &Cancellation,
    allow_missing_config: bool,
    #[cfg(test)] deadline: TestDeadline<'_>,
) -> Result<RunOutput, RunError> {
    let mut capture = Capture::default();
    execute_into(
        command,
        limits,
        cancel,
        allow_missing_config,
        &mut capture,
        #[cfg(test)]
        deadline,
        #[cfg(all(test, windows))]
        true,
        #[cfg(all(test, windows))]
        None,
    )
    .await?;
    Ok(RunOutput {
        stdout: capture.stdout,
        stderr_bytes: capture.stderr.len(),
    })
}

/// Classify only a completed, drained push command. Deadline, cancellation,
/// pipe and output-limit failures keep their original uncertainty.
pub(super) async fn execute_push(
    mut command: Command,
    limits: RunLimits,
    cancel: &Cancellation,
    commit: &str,
    reference: &str,
) -> Result<RunOutput, RunError> {
    command.env("LC_ALL", "C").env("LANG", "C");
    let mut capture = Capture::default();
    execute_into(
        command,
        limits,
        cancel,
        false,
        &mut capture,
        #[cfg(test)]
        TestDeadline::Request,
        #[cfg(all(test, windows))]
        true,
        #[cfg(all(test, windows))]
        None,
    )
    .await
    .map_err(|error| {
        super::push::classify_failure(error, capture.exit_code, &capture.stdout, commit, reference)
    })?;
    Ok(RunOutput {
        stdout: capture.stdout,
        stderr_bytes: capture.stderr.len(),
    })
}

#[derive(Default)]
struct Capture {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    exit_code: Option<i32>,
}

// Only the owned test supervisor can receive raw failure output. The production
// entry above still returns the same sanitized RunError and counts stderr only.
#[cfg(test)]
pub(super) struct DiagnosticOutput {
    pub(super) result: Result<(), RunError>,
    pub(super) stdout: Vec<u8>,
    pub(super) stderr: Vec<u8>,
}

#[cfg(test)]
pub(super) type DeadlineHook<'a> = Option<&'a (dyn Fn(&[u8], &[u8]) -> bool + Sync)>;

#[cfg(test)]
#[derive(Clone, Copy)]
pub(super) enum TestDeadline<'a> {
    Request,
    Fixture(DeadlineHook<'a>),
}

#[cfg(test)]
pub(super) async fn execute_diagnostic(
    command: Command,
    limits: RunLimits,
    cancel: &Cancellation,
    deadline_hook: DeadlineHook<'_>,
) -> DiagnosticOutput {
    let mut capture = Capture::default();
    // A fixture ends on child exit, cancellation, or the injected event.
    // Time spent waiting for the host is diagnostic only.
    let result = match limits.validate() {
        Err(error) => Err(error),
        Ok(()) if cancel.is_cancelled() => Err(RunError::Cancelled),
        Ok(()) => {
            execute_into(
                command,
                limits,
                cancel,
                false,
                &mut capture,
                TestDeadline::Fixture(deadline_hook),
                #[cfg(windows)]
                true,
                #[cfg(windows)]
                None,
            )
            .await
        }
    };
    DiagnosticOutput {
        result,
        stdout: capture.stdout,
        stderr: capture.stderr,
    }
}

#[cfg(all(test, windows))]
pub(super) async fn execute_without_root_exit_reap(
    command: Command,
    limits: RunLimits,
    cancel: &Cancellation,
    after_root_exit: Option<&(dyn Fn() -> bool + Sync)>,
) -> Result<RunOutput, RunError> {
    let mut capture = Capture::default();
    execute_into(
        command,
        limits,
        cancel,
        false,
        &mut capture,
        TestDeadline::Fixture(None),
        false,
        after_root_exit,
    )
    .await?;
    Ok(RunOutput {
        stdout: capture.stdout,
        stderr_bytes: capture.stderr.len(),
    })
}

async fn execute_into(
    command: Command,
    limits: RunLimits,
    cancel: &Cancellation,
    allow_missing_config: bool,
    capture: &mut Capture,
    #[cfg(test)] deadline: TestDeadline<'_>,
    #[cfg(all(test, windows))] reap_on_root_exit: bool,
    #[cfg(all(test, windows))] after_root_exit: Option<&(dyn Fn() -> bool + Sync)>,
) -> Result<(), RunError> {
    let started = Instant::now();
    #[cfg(not(test))]
    let request_start = Some(started);
    #[cfg(test)]
    let request_start = (matches!(deadline, TestDeadline::Request)
        && !super::test_support::wall_clock_deadlines_disabled())
    .then_some(started);
    // Settlement waits on Tokio's timer. Confirm the driver before giving
    // the runtime any Unix child to settle. An unpolled Sleep registers no timer.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    drop(
        std::panic::catch_unwind(|| tokio::time::sleep(Duration::ZERO))
            .map_err(|_| RunError::Process)?,
    );
    #[cfg(all(test, windows))]
    let mut probe_gate = super::tests::windows::readiness::ProbeGate::for_command(&command);
    #[cfg(all(test, windows))]
    let mut stage_trace = super::tests::windows::readiness::Trace::for_command(&command);
    #[cfg(all(test, windows))]
    let label = super::fixture_diagnostics::label(&command);
    #[cfg(test)]
    let subcommand = git_subcommand(&command);
    // Native spawn itself is synchronous. Check the same deadline immediately
    // after it returns; no native-kernel preemption is claimed.
    #[cfg(test)]
    super::test_support::LAUNCHES.with(|count| count.set(count.get() + 1));
    #[cfg(all(test, windows))]
    let trace = super::fixture_diagnostics::product(label);
    #[cfg(all(test, windows))]
    if let Some(trace) = &mut stage_trace {
        trace.stage("before-native-spawn");
    }
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    let spawned = platform::Tree::spawn(command, request_start, limits.deadline);
    #[cfg(windows)]
    let spawned = platform::Tree::spawn(command).map_err(|_| RunError::Spawn);
    #[cfg(all(test, windows))]
    if let Some(trace) = &mut stage_trace {
        trace.stage(if spawned.is_ok() {
            "after-native-spawn"
        } else {
            "native-spawn-failed"
        });
    }
    let mut tree = match spawned {
        Ok(tree) => tree,
        Err(error) => {
            #[cfg(all(test, windows))]
            if let Some(gate) = &mut probe_gate {
                gate.publish();
            }
            #[cfg(all(test, windows))]
            trace.finish(Some(&error));
            return Err(error);
        }
    };
    let result = async {
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        let (stdout, stderr) = tree.pipes()?;
        #[cfg(windows)]
        let stdout = tree.stdout().ok_or(RunError::Process)?;
        #[cfg(windows)]
        let stderr = tree.stderr().ok_or(RunError::Process)?;
        #[cfg(test)]
        let observed_out = std::sync::Mutex::new(Vec::new());
        #[cfg(test)]
        let observes_output = matches!(deadline, TestDeadline::Fixture(Some(_)));
        #[cfg(test)]
        let observed_err = std::sync::Mutex::new(Vec::new());
        let stdout = bounded_read(
            stdout,
            limits.stdout_bytes,
            &mut capture.stdout,
            #[cfg(test)]
            observes_output.then_some(&observed_out),
        );
        let stderr = bounded_read(
            stderr,
            limits.stderr_bytes,
            &mut capture.stderr,
            #[cfg(test)]
            observes_output.then_some(&observed_err),
        );
        tokio::pin!(stdout, stderr);
        let mut out_done = false;
        let mut err_done = false;
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        let mut pipes_closed_in_budget = false;
        #[cfg(windows)]
        let mut status: Option<std::process::ExitStatus> = None;
        loop {
            if cancel.is_cancelled() {
                return Err(RunError::Cancelled);
            }
            let expired = request_start.is_some_and(|start| start.elapsed() >= limits.deadline);
            #[cfg(test)]
            let expired = match deadline {
                TestDeadline::Request => expired,
                TestDeadline::Fixture(hook) => hook.is_some_and(|hook| {
                    hook(&observed_out.lock().unwrap(), &observed_err.lock().unwrap())
                }),
            };
            #[cfg(test)]
            if request_start.is_none() && expired {
                return Err(RunError::Deadline);
            }
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            {
                if let Some(exit) = tree.root_exited()?.filter(|_| pipes_closed_in_budget) {
                    capture.exit_code = exit.code;
                    return command_result(exit.code, allow_missing_config);
                }
                // When EOF was observed in time, let the controller report
                // whether it observed root exit before its operation cutoff.
                // Group proof is awaited separately by finish().
                if expired && (!pipes_closed_in_budget || tree.settlement_expired()) {
                    return Err(RunError::Deadline);
                }
            }
            #[cfg(windows)]
            {
                if expired {
                    return Err(RunError::Deadline);
                }
                if status.is_none() {
                    status = tree.try_wait().map_err(|_| RunError::Process)?;
                    if status.is_some() {
                        // Do not await the wrapper's potentially blocking completion-
                        // port wait. Terminate the job, keep it owned while draining,
                        // and close it on every return/drop (including cancellation).
                        #[cfg(not(test))]
                        let reap_on_root_exit = true;
                        if reap_on_root_exit {
                            tree.start_kill().map_err(|_| RunError::Process)?;
                        }
                        #[cfg(test)]
                        if let Some(gate) = &mut probe_gate {
                            gate.publish();
                        }
                        #[cfg(test)]
                        if after_root_exit.is_some_and(|check| check()) {
                            return Err(RunError::Deadline);
                        }
                    }
                }
                if let Some(status) = status.as_ref().filter(|_| out_done && err_done) {
                    capture.exit_code = status.code();
                    return command_result(capture.exit_code, allow_missing_config);
                }
            }
            tokio::select! {
                result = &mut stdout, if !out_done => { result?; out_done = true; }
                result = &mut stderr, if !err_done => { result?; err_done = true; }
                () = tokio::time::sleep(Duration::from_millis(5)) => {}
            }
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            if out_done && err_done && !pipes_closed_in_budget {
                pipes_closed_in_budget =
                    request_start.is_none_or(|start| start.elapsed() < limits.deadline);
            }
        }
    }
    .await;
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    let result = tree.finish(result).await;
    // The readers borrowed the captured output until the block above ended.
    #[cfg(windows)]
    drop(tree);
    // The readers and confined job dropped before this point, so releasing the
    // fixture probe gate here strictly signals any escaped descendants.
    #[cfg(all(test, windows))]
    if let Some(gate) = &mut probe_gate {
        gate.publish();
    }
    #[cfg(test)]
    if let (Err(RunError::Git), Some(subcommand)) = (&result, &subcommand) {
        report_git_failure(subcommand, capture.exit_code, &capture.stderr);
    }
    #[cfg(all(test, windows))]
    trace.finish(result.as_ref().err());
    result
}

fn command_result(code: Option<i32>, allow_missing_config: bool) -> Result<(), RunError> {
    if code == Some(0) || allow_missing_config && code == Some(1) {
        Ok(())
    } else {
        Err(RunError::Git)
    }
}

/// The Git subcommand only: never its other arguments, which may name a URL.
/// A command that does not run Git, such as a supervised test child, has none.
#[cfg(test)]
fn git_subcommand(command: &Command) -> Option<String> {
    let program = std::path::Path::new(command.get_program());
    if !program
        .file_stem()
        .is_some_and(|stem| stem.eq_ignore_ascii_case("git"))
    {
        return None;
    }
    let mut option_value = false;
    for arg in command.get_args() {
        if std::mem::take(&mut option_value) {
            continue;
        }
        if arg == "-c" || arg == "-C" {
            option_value = true;
            continue;
        }
        let arg = arg.to_string_lossy();
        if !arg.starts_with('-') {
            return Some(
                arg.chars()
                    .filter(char::is_ascii_graphic)
                    .take(32)
                    .collect(),
            );
        }
    }
    Some("unknown".into())
}

/// A failed Git command in a test build names its subcommand, exit code and a
/// short single-line stderr excerpt, so a refusal can be classified. The
/// production refusal stays the same sanitized `RunError` with no Git output.
#[cfg(test)]
fn report_git_failure(subcommand: &str, exit: Option<i32>, stderr: &[u8]) {
    const EXCERPT: usize = 512;
    let excerpt: String = String::from_utf8_lossy(&stderr[..stderr.len().min(EXCERPT)])
        .chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect();
    eprintln!("exchange-git-failure subcommand={subcommand} exit={exit:?} stderr={excerpt}");
}

async fn bounded_read(
    mut pipe: impl AsyncRead + Unpin,
    limit: usize,
    output: &mut Vec<u8>,
    #[cfg(test)] observed: Option<&std::sync::Mutex<Vec<u8>>>,
) -> Result<(), RunError> {
    let mut buffer = [0; 4096];
    loop {
        let read_size = limit.saturating_sub(output.len()).min(buffer.len() - 1) + 1;
        let count = pipe
            .read(&mut buffer[..read_size])
            .await
            .map_err(|_| RunError::Process)?;
        if count == 0 {
            return Ok(());
        }
        append_bounded(output, &buffer[..count], limit)?;
        #[cfg(test)]
        if let Some(observed) = observed {
            observed.lock().unwrap().extend_from_slice(&buffer[..count]);
        }
    }
}

fn append_bounded(output: &mut Vec<u8>, bytes: &[u8], limit: usize) -> Result<(), RunError> {
    let remaining = limit.saturating_sub(output.len());
    output.extend_from_slice(&bytes[..bytes.len().min(remaining)]);
    if bytes.len() > remaining {
        return Err(RunError::OutputLimit);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_exchange_deadline_diagnostics_zero_exact_and_over_limit() {
        let mut output = Vec::new();
        assert_eq!(append_bounded(&mut output, b"", 0), Ok(()));
        assert_eq!(
            append_bounded(&mut output, b"x", 0),
            Err(RunError::OutputLimit)
        );
        assert_eq!(output, [] as [u8; 0]);
        assert_eq!(append_bounded(&mut output, b"ab", 4), Ok(()));
        assert_eq!(append_bounded(&mut output, b"cd", 4), Ok(()));
        assert_eq!(
            append_bounded(&mut output, b"e", 4),
            Err(RunError::OutputLimit)
        );
        assert_eq!(output, b"abcd");
        let mut output = Vec::new();
        assert_eq!(
            append_bounded(&mut output, b"abcde", 4),
            Err(RunError::OutputLimit)
        );
        assert_eq!(output, b"abcd");
    }
}
