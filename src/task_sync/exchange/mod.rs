//! Explicit HTTPS Git execution. This module grants no commit or push authority.
//!
//! Engram launches Git directly. Git may use its own shell to invoke an admitted
//! credential helper; caller text is never a shell command. SSH is unsupported.
//! Windows children start suspended, join a kill-on-close job, then resume. A
//! hard parent exit before assignment can leave an inert suspended child: this
//! is not atomic confinement. After assignment, dropping the job kills its tree.
//! On macOS and Linux, Git leads a new session. An independent controller
//! verifies its group's cleanup or returns a typed failure on every exit
//! path of the launch. A descendant that leaves that group, by setsid or
//! setpgid, is not owned, and nothing ends the group if Engram's own process
//! dies abruptly.

pub(crate) use attempt::publish_outgoing_remaining;
pub(crate) use bootstrap::audit_incoming_data_commit_remaining;
pub(crate) use delta::{
    apply_delta_exchange_remaining, inspect_delta_resolution_remaining,
    publish_delta_outgoing_remaining, publish_delta_retry_remaining,
    record_delta_export_commit_remaining, record_delta_publication_remaining,
    record_delta_resolution_remaining, record_delta_retry_progress_remaining,
    retain_incoming_delta_remaining,
};
pub(crate) use evidence::apply_evidence_exchange_remaining;
pub(crate) use retained::{retain_commit_remaining, verify_retained_commit_remaining};

mod admission;
mod attempt;
mod bootstrap;
pub use bootstrap::audit_incoming_data_commit;
mod command;
pub(crate) mod delta;
pub(crate) mod evidence;
pub use evidence::apply_evidence_exchange;
mod successor;
pub use successor::apply_planning_successor;
#[cfg(all(test, windows))]
#[path = "tests/windows/diagnostics.rs"]
mod fixture_diagnostics;
#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
mod process;
#[cfg(windows)]
pub(crate) use process::confined_command;
/// Confined process control exists on Windows, macOS and Linux. Elsewhere every launch
/// is refused before spawn, behind the same awaited interface.
#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
mod process {
    use super::{Cancellation, RunError, RunLimits, RunOutput};

    pub(super) fn execute(
        command: std::process::Command,
        _limits: RunLimits,
        _cancel: &Cancellation,
        _allow_missing_config: bool,
    ) -> std::future::Ready<Result<RunOutput, RunError>> {
        drop(command);
        std::future::ready(Err(RunError::UnsupportedPlatform))
    }

    pub(super) fn execute_push(
        command: std::process::Command,
        limits: RunLimits,
        cancel: &Cancellation,
        _commit: &str,
        _reference: &str,
    ) -> std::future::Ready<Result<RunOutput, RunError>> {
        execute(command, limits, cancel, false)
    }
}
#[cfg(test)]
mod phase_trace;
#[cfg(any(windows, target_os = "macos", target_os = "linux", test))]
mod push;
mod retained;
mod target;
#[cfg(test)]
mod tests;

// Single-thread Tokio tests observe the actual spawn boundary, inject an
// earlier service start, or disable real wall-clock deadline expiry in
// functional tests without sleeps or a production clock API.
#[cfg(test)]
pub(crate) mod test_support {
    std::thread_local! {
        pub(crate) static LAUNCHES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
        pub(crate) static SERVICE_STARTED: std::cell::Cell<Option<std::time::Instant>> = const { std::cell::Cell::new(None) };
        static WALL_CLOCK_DEADLINES_DISABLED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    pub(crate) fn wall_clock_deadlines_disabled() -> bool {
        WALL_CLOCK_DEADLINES_DISABLED.with(std::cell::Cell::get)
    }

    /// Thread-local guard disabling cumulative and per-command relative
    /// wall-clock expiry on the guarded thread while keeping absolute
    /// deadlines, limit validation, cancellation, process ownership, and
    /// explicit finite-deadline tests unchanged.
    pub(crate) struct DisableWallClockDeadlines(bool);

    impl DisableWallClockDeadlines {
        pub(crate) fn enter() -> Self {
            WALL_CLOCK_DEADLINES_DISABLED.with(|flag| Self(flag.replace(true)))
        }
    }

    impl Drop for DisableWallClockDeadlines {
        fn drop(&mut self) {
            WALL_CLOCK_DEADLINES_DISABLED.with(|flag| flag.set(self.0));
        }
    }
}

pub use admission::{
    InspectedExchange, apply_exchange, inspect_exchange, prepare_exchange, record_exchange_progress,
};
pub use attempt::{PublicationAttempt, publish_outgoing};
pub use delta::{
    DeltaOutgoingSelection, DeltaPublicationRequest, DeltaResolutionRequest,
    InspectedDeltaResolution, apply_delta_exchange, inspect_delta_resolution,
    publish_delta_outgoing, publish_delta_retry, record_delta_export_commit,
    record_delta_publication, record_delta_resolution, record_delta_retry_progress,
    retain_incoming_delta,
};
pub use retained::{retain_commit, verify_retained_commit};
pub use target::{ExchangeTarget, TargetSelection};

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

/// Caller cancellation is separate from a Git result or publication receipt.
#[derive(Clone, Debug, Default)]
pub struct Cancellation(Arc<AtomicBool>);

impl Cancellation {
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Release);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

/// Per-request ceilings. They do not establish a transfer or repository quota.
#[derive(Clone, Copy, Debug)]
pub struct RunLimits {
    /// A new request admits sixty through one hundred twenty seconds. Internal
    /// phases receive only the unspent part of that operation's allowance.
    /// Unix may spend up to one additional second settling a terminated group.
    pub deadline: Duration,
    pub stdout_bytes: usize,
    pub stderr_bytes: usize,
}

impl Default for RunLimits {
    fn default() -> Self {
        Self {
            deadline: crate::operation_time::MINIMUM,
            stdout_bytes: 1024 * 1024,
            stderr_bytes: 64 * 1024,
        }
    }
}

impl RunLimits {
    // Public overrides are complete operation budgets. Private subprocesses
    // may receive less than a minute after part of that budget has been spent.
    pub(crate) fn validate_request(self) -> Result<(), RunError> {
        self.validate()?;
        if self.deadline < crate::operation_time::MINIMUM {
            return Err(RunError::InvalidLimits);
        }
        Ok(())
    }

    pub(crate) fn validate(self) -> Result<(), RunError> {
        if self.deadline.is_zero()
            || self.deadline > Duration::from_secs(120)
            || self.stdout_bytes > 1024 * 1024
            || self.stderr_bytes > 1024 * 1024
        {
            return Err(RunError::InvalidLimits);
        }
        Ok(())
    }
}

/// Only these Git operations can reach the explicit network runner.
#[derive(Clone, Debug)]
pub enum ExchangeOperation {
    Observe,
    Fetch {
        commit: String,
        retention_ref: String,
    },
    Push {
        commit: String,
    },
}

/// Bounded Git stdout is protocol data; stderr is counted and never returned.
pub struct RunOutput {
    pub stdout: Vec<u8>,
    pub stderr_bytes: usize,
}

impl std::fmt::Debug for RunOutput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunOutput")
            .field("stdout_bytes", &self.stdout.len())
            .field("stderr_bytes", &self.stderr_bytes)
            .finish()
    }
}

/// Refusals deliberately contain no URL, helper output or credential material.
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum RunError {
    #[error("task exchange process control is supported only on Windows, macOS and Linux")]
    UnsupportedPlatform,
    #[error(
        "task exchange requires one direct HTTPS URL without userinfo, query, fragment or unsafe characters; use an ASCII unreserved path, '/' and percent encoding; SSH and other transports are unsupported"
    )]
    UnsupportedTarget,
    #[error(
        "task exchange requires Git Credential Manager (manager or manager-core) or this platform's own helper (wincred on Windows, osxkeychain on macOS, libsecret on Linux) without helper arguments; remove unsupported helper configuration explicitly"
    )]
    UnsupportedHelper,
    #[error(
        "task exchange cannot bind the Git Credential Manager store; change credential.credentialStore or GCM_CREDENTIAL_STORE from cache or an unsupported value to a supported non-cache store"
    )]
    UnsupportedCredentialStore,
    #[error(
        "task exchange refuses credential.<redacted URL scope>.helper from {origin}; move an admitted helper to unscoped credential.helper or remove the scoped entry"
    )]
    UnsupportedScopedHelper { origin: String },
    #[error(
        "task exchange requires Git >= 2.31; found {found}; install a supported Git before using this workflow"
    )]
    UnsupportedGitVersion { found: String },
    #[error(
        "task exchange does not support Git URL rewrite configuration; choose a direct configured HTTPS destination"
    )]
    UnsupportedRewrite,
    #[error(
        "task exchange does not support configured bundle fetch sources or default push options; remove them explicitly for this workflow"
    )]
    UnsupportedConfiguration,
    #[error("task exchange target configuration changed; capture a new target")]
    TargetChanged,
    #[error("task exchange requires an ordinary repository and a canonical selected branch ref")]
    InvalidSelection,
    #[error("task exchange operation or retained commit/ref is invalid")]
    InvalidOperation,
    #[error("task exchange process limits are outside supported bounds")]
    InvalidLimits,
    #[error("task exchange was cancelled; no success or publication is implied")]
    Cancelled,
    #[error("task exchange deadline expired; a remote result may be unknown")]
    Deadline,
    #[error("task exchange output exceeded its bound; a remote result may be unknown")]
    OutputLimit,
    #[error("task exchange could not start its confined Git process")]
    Spawn,
    #[error("task exchange process or pipe failed; a remote result may be unknown")]
    Process,
    #[error(
        "task exchange cleanup was not proved: {detail}; interrupted={interrupted:?}; no success or publication is implied"
    )]
    Cleanup {
        /// Process-local identity used only to correlate the final CLI drain.
        controller: u64,
        detail: String,
        interrupted: Option<Box<Self>>,
    },
    #[error("task exchange cleanup capacity is full; no new Git process was launched")]
    CleanupCapacity,
    #[error("task exchange Git command failed; no success or publication is implied")]
    Git,
    #[error(
        "task exchange selected branch was refused as non-fast-forward; preserve the commit and reconcile the data tips"
    )]
    NonFastForward,
}

/// Settle cleanup left by dropped exchange futures after their runtime ends.
/// A failure means a process-group cleanup could not be proved; it must make
/// an otherwise successful command fail. This never grants execution credit.
///
/// # Errors
/// Returns a bounded, sanitized cleanup refusal for pending or failed cleanup.
pub fn drain_process_cleanup(reported: Option<&RunError>) -> Result<(), RunError> {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        process::drain(reported.and_then(|error| match error {
            RunError::Cleanup { controller, .. } => Some(*controller),
            _ => None,
        }))
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = reported;
        Ok(())
    }
}

/// Execute a previously captured target after rechecking its effective configuration.
/// Opt-in and action authority belong to the service/calling workflow, not this handle.
///
/// # Errors
/// Refuses drift, unsupported operations, cancellation and bounded process failures.
pub async fn run(
    target: &ExchangeTarget,
    operation: &ExchangeOperation,
    limits: RunLimits,
    cancel: &Cancellation,
) -> Result<RunOutput, RunError> {
    let started = std::time::Instant::now();
    limits.validate_request()?;
    let _warning = crate::operation_time::Warning::start("task exchange run");
    let limits = crate::task_sync::exchange::remaining(limits, started)?;
    run_remaining(target, operation, limits, cancel).await
}

// The public ingress admitted the full budget; internal calls spend its remainder.
pub(crate) async fn run_remaining(
    target: &ExchangeTarget,
    operation: &ExchangeOperation,
    limits: RunLimits,
    cancel: &Cancellation,
) -> Result<RunOutput, RunError> {
    limits.validate()?;
    let started = Instant::now();
    let current =
        ExchangeTarget::capture_remaining(&target.selection, remaining(limits, started)?, cancel)
            .await?;
    if &current != target {
        return Err(RunError::TargetChanged);
    }
    let command = command::network(target, operation)?;
    if let ExchangeOperation::Push { commit } = operation {
        let remaining = remaining(limits, started)?;
        if cancel.is_cancelled() {
            return Err(RunError::Cancelled);
        }
        return process::execute_push(
            command,
            remaining,
            cancel,
            commit,
            &target.selection.reference,
        )
        .await;
    }
    execute(command, remaining(limits, started)?, cancel).await
}

pub(crate) fn remaining(mut limits: RunLimits, started: Instant) -> Result<RunLimits, RunError> {
    #[cfg(test)]
    if test_support::wall_clock_deadlines_disabled() {
        return Ok(limits);
    }
    limits.deadline = limits
        .deadline
        .checked_sub(started.elapsed())
        .ok_or(RunError::Deadline)?;
    if limits.deadline.is_zero() {
        return Err(RunError::Deadline);
    }
    Ok(limits)
}

async fn execute(
    command: std::process::Command,
    limits: RunLimits,
    cancel: &Cancellation,
) -> Result<RunOutput, RunError> {
    limits.validate()?;
    if cancel.is_cancelled() {
        return Err(RunError::Cancelled);
    }
    process::execute(command, limits, cancel, false).await
}

async fn execute_config(
    command: std::process::Command,
    limits: RunLimits,
    cancel: &Cancellation,
) -> Result<Vec<u8>, RunError> {
    limits.validate()?;
    if cancel.is_cancelled() {
        return Err(RunError::Cancelled);
    }
    Ok(process::execute(command, limits, cancel, true)
        .await?
        .stdout)
}
