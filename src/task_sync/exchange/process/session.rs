//! A pre-created OS thread owns each child independently of Tokio's runtime.
//! The unreaped leader reserves its group id throughout cleanup. Unproved
//! cleanup retains that reservation in a bounded registry and returns failure.

mod members;

use super::super::RunError;
use process_wrap::std::{ChildWrapper, CommandWrap, ProcessSession, ResetSigmask};
use rustix::process::{
    Pid, Signal, WaitId, WaitIdOptions, WaitIdStatus, kill_process_group, waitid,
};
use std::{
    any::Any,
    io,
    process::{self, Command, Stdio},
    sync::{
        Arc, Condvar, Mutex, MutexGuard, OnceLock,
        atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::process::{ChildStderr, ChildStdout};

const POLL: Duration = Duration::from_millis(5);
const CLEANUP_GRACE: Duration = Duration::from_secs(1);
const MAX_PENDING: usize = 64;
static NEXT_CONTROLLER: AtomicU64 = AtomicU64::new(1);
static PENDING: OnceLock<Mutex<Vec<Arc<Control>>>> = OnceLock::new();

#[cfg(test)]
pub(in super::super) fn no_live_members(group: i32) -> bool {
    u32::try_from(group)
        .ok()
        .and_then(|group| members::snapshot(group).ok())
        .is_some_and(|members| members.iter().all(|member| member.terminal))
}

#[cfg(test)]
pub(in super::super) fn fail_for(group: i32, observation: bool) {
    let controllers = lock(pending());
    let control = controllers
        .iter()
        .find(|c| c.group.load(Ordering::Acquire) == group)
        .expect("owned fixture controller");
    if observation {
        control
            .observe_failure
            .store(rustix::io::Errno::INVAL.raw_os_error(), Ordering::Release);
    } else {
        control
            .signal_failure
            .store(rustix::io::Errno::PERM.raw_os_error(), Ordering::Release);
    }
    control.wake.notify_all();
}

#[cfg(test)]
std::thread_local! {
    pub(in super::super) static SETUP_FAILURE: std::cell::RefCell<Option<Box<dyn FnOnce() -> RunError>>> = const { std::cell::RefCell::new(None) };
    pub(in super::super) static OBSERVE_FAILURE: std::cell::Cell<Option<rustix::io::Errno>> = const { std::cell::Cell::new(None) };
    pub(in super::super) static SIGNAL_FAILURE: std::cell::Cell<Option<rustix::io::Errno>> = const { std::cell::Cell::new(None) };
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // Poisoning must never discard the only child owner.
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}
fn pending() -> &'static Mutex<Vec<Arc<Control>>> {
    PENDING.get_or_init(Mutex::default)
}

struct Owned {
    root: Box<dyn ChildWrapper>,
    group: Option<Pid>,
}

struct Deadlines {
    operation: Instant,
    cleanup: Instant,
}

impl Deadlines {
    fn new(started: Instant, allowance: Duration) -> Result<Self, RunError> {
        let operation = started
            .checked_add(allowance)
            .ok_or(RunError::InvalidLimits)?;
        let cleanup = operation
            .checked_add(CLEANUP_GRACE)
            .ok_or(RunError::InvalidLimits)?;
        Ok(Self { operation, cleanup })
    }
}

#[cfg(test)]
#[test]
fn operation_uses_the_full_allowance_before_cleanup_grace() {
    let started = Instant::now();
    for allowance in [
        Duration::from_secs(60),
        Duration::from_secs(120),
        Duration::from_millis(10),
    ] {
        let deadlines = Deadlines::new(started, allowance).unwrap();
        assert_eq!(deadlines.operation, started + allowance);
        assert_eq!(
            deadlines.cleanup,
            started + allowance + Duration::from_secs(1)
        );
    }
}

#[derive(Default)]
enum RootObservation {
    #[default]
    Running,
    Exited(RootExit),
    Deadline,
}

#[derive(Clone, Copy)]
pub(super) struct RootExit {
    pub(super) code: Option<i32>,
}

#[derive(Default)]
struct Progress {
    root: RootObservation,
    settlement: Option<Result<(), RunError>>,
}

impl Progress {
    fn observe_root(&mut self, exit: Option<RootExit>, expired: bool) {
        // WNOWAIT establishes completion without releasing the group
        // reservation. Settlement can follow after the operation cutoff.
        if matches!(self.root, RootObservation::Running) {
            if expired {
                self.root = RootObservation::Deadline;
            } else if let Some(exit) = exit {
                self.root = RootObservation::Exited(exit);
            }
        }
    }
}

#[cfg(test)]
#[test]
fn proof_after_operation_cutoff_preserves_the_observed_exit() {
    let mut progress = Progress::default();
    let git_exit = Some(RootExit { code: Some(1) });
    progress.observe_root(git_exit, false);
    progress.observe_root(git_exit, true);
    assert!(matches!(
        progress.root,
        RootObservation::Exited(RootExit { code: Some(1) })
    ));
    assert!(progress.settlement.is_none());

    let mut late = Progress::default();
    late.observe_root(None, true);
    late.observe_root(git_exit, true);
    assert!(matches!(late.root, RootObservation::Deadline));
}

struct Control {
    id: u64,
    owner: Mutex<Option<Owned>>,
    prepared: AtomicBool,
    stop: AtomicBool,
    wake: Condvar,
    progress: Mutex<Progress>,
    deadlines: Option<Deadlines>,
    observe_failure: AtomicI32,
    signal_failure: AtomicI32,
    group: AtomicI32,
}

impl Control {
    fn failure(
        &self,
        group: Option<Pid>,
        phase: &'static str,
        error: Option<&io::Error>,
        pids: &[u32],
    ) -> RunError {
        let group = group.map(Pid::as_raw_pid).or_else(|| {
            let known = self.group.load(Ordering::Acquire);
            (known != 0).then_some(known)
        });
        let errno = error.and_then(io::Error::raw_os_error);
        let fallback = group.and_then(|pid| u32::try_from(pid).ok());
        let pids = if pids.is_empty() {
            fallback.as_slice()
        } else {
            pids
        };
        // Membership errors contain only our generated checks or kernel error
        // descriptions. Bound and sanitize that explanation; never command text.
        let reason: String = if phase == "member_enumeration" {
            error
                .map_or_else(String::new, ToString::to_string)
                .chars()
                .take(160)
                .map(|c| {
                    if c.is_ascii_alphanumeric() || matches!(c, ' ' | '_' | '-' | '.' | ':' | '=') {
                        c
                    } else {
                        '_'
                    }
                })
                .collect()
        } else {
            String::new()
        };
        RunError::Cleanup {
            controller: self.id,
            detail: format!(
                "group={group:?} check={phase} errno={errno:?} reason={reason} remaining_or_unproven={:?} total={} reservation=retained; end any surviving group members and restart Engram",
                &pids[..pids.len().min(32)],
                pids.len()
            ),
            interrupted: None,
        }
    }
    fn publish(&self, result: Result<(), RunError>) {
        lock(&self.progress).settlement = Some(result);
        self.wake.notify_all();
    }
    fn pause(&self) {
        let state = lock(&self.progress);
        drop(
            self.wake
                .wait_timeout(state, self.poll_delay())
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
    }
    fn cleanup_remaining(&self) -> Option<Duration> {
        self.deadlines
            .as_ref()
            .map(|deadlines| deadlines.cleanup.saturating_duration_since(Instant::now()))
    }
    fn poll_delay(&self) -> Duration {
        self.cleanup_remaining().map_or(POLL, |left| left.min(POLL))
    }
    fn observe(&self, group: Pid) -> io::Result<Option<WaitIdStatus>> {
        let injected = self.observe_failure.swap(0, Ordering::AcqRel);
        if injected != 0 {
            return Err(io::Error::from_raw_os_error(injected));
        }
        waitid(
            WaitId::Pid(group),
            WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT,
        )
        .map_err(Into::into)
    }
    fn signal(&self, group: Pid) -> io::Result<()> {
        let injected = self.signal_failure.swap(0, Ordering::AcqRel);
        if injected != 0 {
            return Err(io::Error::from_raw_os_error(injected));
        }
        kill_process_group(group, Signal::KILL).map_err(Into::into)
    }
    fn run(&self, owned: &mut Owned) -> Result<(), RunError> {
        let group = owned
            .group
            .ok_or_else(|| self.failure(None, "root_identity", None, &[]))?;
        if !(&*owned.root as &dyn Any).is::<process::Child>() {
            return Err(self.failure(Some(group), "root_wrapper", None, &[]));
        }
        let group_id = u32::try_from(group.as_raw_pid())
            .map_err(|_| self.failure(Some(group), "group_identity", None, &[]))?;
        let mut terminal_before = Vec::new();
        let mut remaining = vec![group_id];
        let mut ending = false;
        loop {
            // No other Engram code reaps this child. A foreign reaper or
            // SIGCHLD auto-reaping violates that ownership precondition.
            let observation = self
                .observe(group)
                .map_err(|e| self.failure(Some(group), "root_observation", Some(&e), &remaining))?;
            let exited = observation.is_some();
            let expired = self
                .deadlines
                .as_ref()
                .is_some_and(|deadlines| Instant::now() >= deadlines.operation);
            let stop = self.stop.load(Ordering::Acquire);
            if exited || expired {
                let root_exit = observation.map(|status| RootExit {
                    code: status.exit_status(),
                });
                lock(&self.progress).observe_root(root_exit, expired);
            }
            ending |= exited || stop || expired;
            if ending {
                let signalled = self.signal(group);
                let snapshot = members::snapshot(group_id).map_err(|e| {
                    self.failure(Some(group), "member_enumeration", Some(&e), &remaining)
                })?;
                if !snapshot
                    .iter()
                    .any(|m| m.pid == group_id && (!exited || m.terminal))
                {
                    return Err(self.failure(
                        Some(group),
                        "root_layout_or_state",
                        None,
                        &[group_id],
                    ));
                }
                remaining = snapshot
                    .iter()
                    .filter(|m| !m.terminal)
                    .map(|m| m.pid)
                    .collect();
                // EPERM is ambiguous on macOS (including zombie-only groups).
                // Only an independently complete terminal snapshot admits it.
                if let Err(error) = signalled {
                    let benign = error.raw_os_error()
                        == Some(rustix::io::Errno::SRCH.raw_os_error())
                        || cfg!(target_os = "macos")
                            && remaining.is_empty()
                            && error.raw_os_error() == Some(rustix::io::Errno::PERM.raw_os_error());
                    if !benign {
                        return Err(self.failure(
                            Some(group),
                            "group_signal",
                            Some(&error),
                            &remaining,
                        ));
                    }
                }
                // Newly published identities force another pass. This is a
                // bounded verifier, not a universal guarantee about forks whose
                // publication the kernel has not yet exposed.
                if exited
                    && remaining.is_empty()
                    && snapshot
                        .iter()
                        .all(|member| terminal_before.binary_search(member).is_ok())
                {
                    if self.cleanup_remaining() == Some(Duration::ZERO) {
                        return Err(self.failure(
                            Some(group),
                            "cleanup_deadline",
                            None,
                            &remaining,
                        ));
                    }
                    owned
                        .root
                        .try_wait()
                        .map_err(|e| self.failure(Some(group), "root_reap", Some(&e), &[group_id]))?
                        .ok_or_else(|| {
                            self.failure(Some(group), "root_reap_unproven", None, &[group_id])
                        })?;
                    return Ok(());
                }
                terminal_before = snapshot.into_iter().filter(|m| m.terminal).collect();
            }
            if self.cleanup_remaining() == Some(Duration::ZERO) {
                return Err(self.failure(Some(group), "cleanup_deadline", None, &remaining));
            }
            self.pause();
        }
    }
}

pub(super) struct Tree {
    control: Arc<Control>,
    stdout: Option<process::ChildStdout>,
    stderr: Option<process::ChildStderr>,
}
impl Tree {
    pub(super) fn spawn(
        mut command: Command,
        request_start: Option<Instant>,
        allowance: Duration,
    ) -> Result<Self, RunError> {
        let deadlines = request_start
            .map(|started| Deadlines::new(started, allowance))
            .transpose()?;
        let control = Arc::new(Control {
            id: NEXT_CONTROLLER.fetch_add(1, Ordering::Relaxed),
            owner: Mutex::new(None),
            prepared: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            wake: Condvar::new(),
            progress: Mutex::new(Progress::default()),
            deadlines,
            observe_failure: AtomicI32::new(0),
            signal_failure: AtomicI32::new(0),
            group: AtomicI32::new(0),
        });
        {
            let mut registry = lock(pending());
            if registry.len() >= MAX_PENDING {
                return Err(RunError::CleanupCapacity);
            }
            registry.push(control.clone());
        }
        let worker = control.clone();
        // Creating a thread can fail, so it must happen BEFORE Git exists.
        if std::thread::Builder::new()
            .name("engram-git-cleanup".into())
            .spawn(move || {
                while !worker.prepared.load(Ordering::Acquire) {
                    let state = lock(&worker.progress);
                    drop(
                        worker
                            .wake
                            .wait_timeout(state, POLL)
                            .unwrap_or_else(std::sync::PoisonError::into_inner),
                    );
                }
                let mut custody = lock(&worker.owner);
                let Some(owned) = custody.as_mut() else {
                    return;
                };
                // The owner remains outside this unwind boundary and in the
                // registry on every failure, including panic and deadline.
                let outcome =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| worker.run(owned)))
                        .unwrap_or_else(|_| {
                            Err(worker.failure(owned.group, "cleanup_worker_panic", None, &[]))
                        });
                if outcome.is_ok() {
                    custody.take();
                    lock(pending()).retain(|entry| !Arc::ptr_eq(entry, &worker));
                }
                drop(custody);
                worker.publish(outcome);
            })
            .is_err()
        {
            // A concurrent drain may already have picked up the reservation.
            control.publish(Ok(()));
            lock(pending()).retain(|entry| !Arc::ptr_eq(entry, &control));
            return Err(RunError::Spawn);
        }
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut wrapped = CommandWrap::from(command);
        wrapped.wrap(ProcessSession).wrap(ResetSigmask);
        let Ok(root) = wrapped.spawn() else {
            // The synchronous spawn has not handed out a live child. Record
            // this before removing the reservation and releasing the worker.
            control.publish(Ok(()));
            control.prepared.store(true, Ordering::Release);
            control.wake.notify_all();
            lock(pending()).retain(|entry| !Arc::ptr_eq(entry, &control));
            return Err(RunError::Spawn);
        };
        // ProcessSession is the only child wrapper; ResetSigmask only has a
        // pre-exec hook. Retain the standard child, which no Tokio SIGCHLD
        // driver or wrapper can reap before the group proof.
        let mut root = root.into_inner();
        let group = i32::try_from(root.id()).ok().and_then(Pid::from_raw);
        let stdout = root.stdout().take();
        let stderr = root.stderr().take();
        if let Some(group) = group {
            control.group.store(group.as_raw_pid(), Ordering::Release);
        }
        *lock(&control.owner) = Some(Owned { root, group });
        control.prepared.store(true, Ordering::Release);
        control.wake.notify_all();
        Ok(Self {
            control,
            stdout,
            stderr,
        })
    }
    pub(super) fn pipes(&mut self) -> Result<(ChildStdout, ChildStderr), RunError> {
        let stdout = self.stdout.take().ok_or(RunError::Process)?;
        let stderr = self.stderr.take().ok_or(RunError::Process)?;
        // The controller already owns the unreaped leader. Either conversion
        // can fail during reactor setup; the caller goes through finish().
        let stdout = register_pipe(|| ChildStdout::from_std(stdout))?;
        #[cfg(test)]
        if let Some(fail) = SETUP_FAILURE.with(std::cell::RefCell::take) {
            return Err(fail());
        }
        let stderr = register_pipe(|| ChildStderr::from_std(stderr))?;
        Ok((stdout, stderr))
    }

    pub(super) fn root_exited(&mut self) -> Result<Option<RootExit>, RunError> {
        #[cfg(test)]
        {
            if let Some(error) = OBSERVE_FAILURE.with(std::cell::Cell::take) {
                self.control
                    .observe_failure
                    .store(error.raw_os_error(), Ordering::Release);
            }
            if let Some(error) = SIGNAL_FAILURE.with(std::cell::Cell::take) {
                self.control
                    .signal_failure
                    .store(error.raw_os_error(), Ordering::Release);
            }
        }
        let progress = lock(&self.control.progress);
        if let Some(Err(error)) = &progress.settlement {
            return Err(error.clone());
        }
        match progress.root {
            RootObservation::Running => Ok(None),
            RootObservation::Exited(exit) => Ok(Some(exit)),
            RootObservation::Deadline => Err(RunError::Deadline),
        }
    }
    pub(super) fn settlement_expired(&self) -> bool {
        self.control.cleanup_remaining() == Some(Duration::ZERO)
    }
    pub(super) async fn finish(
        &mut self,
        interrupted: Result<(), RunError>,
    ) -> Result<(), RunError> {
        self.control.stop.store(true, Ordering::Release);
        self.control.wake.notify_all();
        loop {
            if let Some(result) = lock(&self.control.progress).settlement.clone() {
                return match result {
                    Ok(()) => interrupted,
                    Err(RunError::Cleanup {
                        controller, detail, ..
                    }) => Err(RunError::Cleanup {
                        controller,
                        detail,
                        interrupted: interruption(interrupted),
                    }),
                    Err(error) => Err(error),
                };
            }
            if self.settlement_expired() {
                let mut failure =
                    self.control
                        .failure(None, "cleanup_worker_completion_deadline", None, &[]);
                if let RunError::Cleanup {
                    interrupted: cause, ..
                } = &mut failure
                {
                    *cause = interruption(interrupted);
                }
                return Err(failure);
            }
            tokio::time::sleep(self.control.poll_delay()).await;
        }
    }
}

fn register_pipe<T>(
    register: impl FnOnce() -> io::Result<T> + std::panic::UnwindSafe,
) -> Result<T, RunError> {
    // Tokio can panic when this runtime has no I/O driver. Finish must still
    // settle the owned child and report a cleanup refusal if proof fails.
    std::panic::catch_unwind(register)
        .map_err(|_| RunError::Process)?
        .map_err(|_| RunError::Process)
}

impl Drop for Tree {
    fn drop(&mut self) {
        self.control.stop.store(true, Ordering::Release);
        self.control.wake.notify_all();
    }
}

fn interruption(result: Result<(), RunError>) -> Option<Box<RunError>> {
    result
        .err()
        .filter(|error| !matches!(error, RunError::Cleanup { .. }))
        .map(Box::new)
}

/// Runs after the CLI runtime is gone. Work is proportional to pending
/// controllers, bounded by `MAX_PENDING` and each original absolute deadline.
pub(in super::super) fn drain(reported: Option<u64>) -> Result<(), RunError> {
    let controllers = lock(pending()).clone();
    let mut failure = None;
    for controller in controllers {
        if reported == Some(controller.id) {
            continue;
        }
        controller.stop.store(true, Ordering::Release);
        controller.wake.notify_all();
        let mut result = lock(&controller.progress);
        while result.settlement.is_none() {
            result = match controller.cleanup_remaining() {
                Some(Duration::ZERO) => break,
                Some(remaining) => {
                    controller
                        .wake
                        .wait_timeout(result, remaining)
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .0
                }
                None => controller
                    .wake
                    .wait(result)
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
            };
        }
        match result.settlement.as_ref() {
            Some(Ok(())) => {}
            Some(Err(error)) => {
                failure.get_or_insert_with(|| error.clone());
            }
            None => {
                failure.get_or_insert_with(|| {
                    controller.failure(None, "cleanup_worker_completion", None, &[])
                });
            }
        }
    }
    failure.map_or(Ok(()), Err)
}
