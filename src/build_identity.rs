//! Process-local diagnostics, never store admission or authenticated identity.
//! Storage must not call back into this module: identity initialization reads
//! the storage schema reference and must never re-enter its own once-only latch.

use std::{
    io,
    sync::{Condvar, Mutex, OnceLock, PoisonError},
    time::Instant,
};

use serde::Serialize;

use crate::{CanonicalObject, ObjectId, StoreError};

/// Inputs visible to operators when comparing two running processes.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct BuildComponents {
    pub package_version: String,
    /// UTC modification timestamp (`mtime`) of the running executable from a
    /// single `stat()` call at process startup — never reads or hashes file
    /// bytes on disk, and distinguishes each newly built/installed executable.
    pub executable_modified: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub executable: Option<&'static str>,
    pub schema_reference: Option<ObjectId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schema: Option<&'static str>,
    /// Always `"unavailable"`: executables are never stamped at build time,
    /// and source identity is carried externally via `source_id`.
    pub source_revision: String,
}

/// A comparable diagnostic token with its independently inspectable inputs.
#[derive(Clone, Debug, Serialize)]
pub struct BuildIdentity {
    pub build: BuildComponents,
    pub build_fingerprint: Option<ObjectId>,
}

/// Hashes precisely the visible component object, without persisting it.
///
/// # Errors
/// Returns an error if the diagnostic object cannot be canonicalized.
pub fn fingerprint(build: &BuildComponents) -> Result<ObjectId, StoreError> {
    Ok(CanonicalObject::freeze(build)?.key().clone())
}

/// The process's identity, latched once.
static IDENTITY: Latch<BuildIdentity> = Latch::new();

/// Latches the in-memory schema reference and build components once per process.
/// Executables are never stamped at build time or read/hashed on disk.
/// Long-lived MCP hosts call at startup; short-lived CLI words call only when
/// emitting diagnostics. Diagnostic unavailability must never refuse a word.
#[must_use]
pub fn current() -> &'static BuildIdentity {
    IDENTITY.get_or_init(identify)
}

/// [`current`], but waiting for its first latch only until `deadline`, which
/// `None` leaves unbounded. The first latch computes the in-memory schema
/// reference on a thread of its own and goes on after a wait gives up; a later
/// call finds it latched. `None` means the identity was not read in time: the
/// deadline passed first, no thread could be started to read it, or the
/// reading this call started panicked. A bounded call never reads in its
/// own thread, which no deadline could bound.
#[must_use]
pub fn current_by(deadline: Option<Instant>) -> Option<&'static BuildIdentity> {
    #[cfg(test)]
    if let Some((latch, init)) = STAND_IN.with(std::cell::Cell::get) {
        return latch.get_by(deadline, init);
    }
    IDENTITY.get_by(deadline, identify)
}

fn identify() -> BuildIdentity {
    let executable_modified = executable_modified_at().ok();
    let schema_reference = crate::storage::running_schema_reference().ok();
    let build = BuildComponents {
        package_version: env!("CARGO_PKG_VERSION").into(),
        executable: executable_modified.is_none().then_some("unavailable"),
        executable_modified,
        schema: schema_reference.is_none().then_some("unavailable"),
        schema_reference,
        source_revision: source_revision().into(),
    };
    BuildIdentity {
        build_fingerprint: fingerprint(&build).ok(),
        build,
    }
}

fn executable_modified_at() -> io::Result<String> {
    let modified = std::fs::metadata(std::env::current_exe()?)?.modified()?;
    Ok(chrono::DateTime::<chrono::Utc>::from(modified)
        .to_rfc3339_opts(chrono::SecondsFormat::Nanos, true))
}

#[cfg(test)]
type StandIn = Option<(&'static Latch<BuildIdentity>, fn() -> BuildIdentity)>;

#[cfg(test)]
thread_local! {
    /// A latch, with the reading that fills it, that stands in for the
    /// process's identity in [`current_by`] on this thread.
    static STAND_IN: std::cell::Cell<StandIn> = const { std::cell::Cell::new(None) };
}

/// Makes [`current_by`] on this thread wait on `latch`, filled by `init`,
/// instead of the process's identity, until the returned guard drops.
#[cfg(test)]
pub(crate) fn stand_in(
    latch: &'static Latch<BuildIdentity>,
    init: fn() -> BuildIdentity,
) -> impl Drop {
    struct Restore(StandIn);
    impl Drop for Restore {
        fn drop(&mut self) {
            STAND_IN.with(|slot| slot.set(self.0));
        }
    }
    Restore(STAND_IN.with(|slot| slot.replace(Some((latch, init)))))
}

/// A value latched once per process, which a caller may wait for with a
/// deadline. Its first bounded wait starts the reading on a thread of its own.
pub(crate) struct Latch<T: 'static> {
    value: OnceLock<T>,
    reading: Mutex<Reading>,
    /// Told when the value latches or the reading thread ends.
    changed: Condvar,
    /// Optional test hook: either signals immediately before the real
    /// `Condvar::wait_timeout` while the reading lock is held, or drives
    /// explicit deadline clock steps without sleeping.
    #[cfg(test)]
    wait_probe: OnceLock<tests::WaitProbe>,
}

/// Where the reading thread of a [`Latch`] is.
#[derive(Clone, Copy, Eq, PartialEq)]
enum Reading {
    NotStarted,
    Running,
    /// It ended, with or without a value, or could not start.
    Ended,
}

/// Marks the reading thread ended when it returns or unwinds.
struct ReadingEnds<T: 'static>(&'static Latch<T>);

impl<T: 'static> Drop for ReadingEnds<T> {
    fn drop(&mut self) {
        *self.0.lock() = Reading::Ended;
        self.0.changed.notify_all();
    }
}

impl<T: 'static> Latch<T> {
    pub(crate) const fn new() -> Self {
        Self {
            value: OnceLock::new(),
            reading: Mutex::new(Reading::NotStarted),
            changed: Condvar::new(),
            #[cfg(test)]
            wait_probe: OnceLock::new(),
        }
    }

    /// The reading state; no holder of this lock can panic, so a poisoned
    /// lock still holds a consistent state.
    fn lock(&self) -> std::sync::MutexGuard<'_, Reading> {
        self.reading.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl<T: Send + Sync + 'static> Latch<T> {
    fn get_or_init(&'static self, init: fn() -> T) -> &'static T {
        if let Some(value) = self.value.get() {
            return value;
        }
        let value = self.value.get_or_init(init);
        // Wakes a bounded wait, whichever caller filled the latch. Taking the
        // lock orders this after a waiter's check that found it empty.
        drop(self.lock());
        self.changed.notify_all();
        value
    }

    pub(crate) fn get_by(
        &'static self,
        deadline: Option<Instant>,
        init: fn() -> T,
    ) -> Option<&'static T> {
        if let Some(value) = self.value.get() {
            return Some(value);
        }
        let Some(deadline) = deadline else {
            return Some(self.get_or_init(init));
        };
        let mut reading = self.lock();
        // This call starts at most one reading: the first, or a new one after
        // an earlier reading ended without a value.
        let mut started_here = false;
        loop {
            if let Some(value) = self.value.get() {
                return Some(value);
            }
            if *reading != Reading::Running {
                if started_here {
                    // The reading this call started ended without a value:
                    // it panicked. Never read here, which no deadline bounds.
                    return None;
                }
                started_here = true;
                *reading = Reading::Running;
                let spawned = std::thread::Builder::new()
                    .name("engram-latch".into())
                    .spawn(move || {
                        let _ends = ReadingEnds(self);
                        self.get_or_init(init);
                    });
                if spawned.is_err() {
                    *reading = Reading::Ended;
                    return None;
                }
            }
            let now = {
                #[cfg(test)]
                {
                    self.wait_probe
                        .get()
                        .and_then(tests::WaitProbe::now)
                        .unwrap_or_else(Instant::now)
                }
                #[cfg(not(test))]
                {
                    Instant::now()
                }
            };
            let left = deadline.saturating_duration_since(now);
            if left.is_zero() {
                return None;
            }
            #[cfg(test)]
            if let Some(probe) = self.wait_probe.get()
                && probe.step_wait(left)
            {
                continue;
            }
            reading = self
                .changed
                .wait_timeout(reading, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }
}

/// Executables are never stamped at build time, so the compiled-in source
/// revision is always `"unavailable"`. Source identity is carried externally
/// via `source_id`.
#[must_use]
pub const fn source_revision() -> &'static str {
    "unavailable"
}

/// A source revision shortened for display, keeping its `+dirty` marker.
#[must_use]
pub fn short_revision(revision: &str) -> String {
    if revision == "unavailable" {
        return revision.to_owned();
    }
    match revision.split_once('+') {
        Some((commit, marker)) => format!("{}+{marker}", short_hash(Some(commit))),
        None => short_hash(Some(revision)).to_owned(),
    }
}

/// Package version plus compact process and schema diagnostics for clap.
#[must_use]
pub fn version() -> &'static str {
    static VERSION: OnceLock<String> = OnceLock::new();
    VERSION.get_or_init(|| {
        let identity = current();
        format!(
            "{} build {} (schema {}, rev {})",
            identity.build.package_version,
            short_hash(identity.build_fingerprint.as_ref().map(ObjectId::as_str)),
            short_hash(
                identity
                    .build
                    .schema_reference
                    .as_ref()
                    .map(ObjectId::as_str)
            ),
            short_revision(&identity.build.source_revision),
        )
    })
}

pub(crate) fn short_hash(hash: Option<&str>) -> &str {
    hash.and_then(|hash| hash.get(..12))
        .unwrap_or("unavailable")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprint_binds_the_visible_runtime_derived_components() {
        let identity = current();
        let build = &identity.build;
        assert_eq!(
            build.executable_modified,
            Some(executable_modified_at().unwrap())
        );
        assert_eq!(
            build.schema_reference,
            Some(crate::storage::running_schema_reference().unwrap())
        );
        let expected = CanonicalObject::freeze(build).unwrap();
        assert_eq!(identity.build_fingerprint.as_ref(), Some(expected.key()));
        assert_eq!(
            fingerprint(build).unwrap(),
            fingerprint(&build.clone()).unwrap()
        );
        for component in 0..4 {
            let mut changed = build.clone();
            match component {
                0 => changed.package_version.push_str("-different"),
                1 => {
                    changed.executable_modified = Some("2026-01-01T00:00:00.000000001Z".into());
                }
                2 => changed.source_revision.push_str("+different"),
                _ => {
                    changed.schema_reference = Some(
                        CanonicalObject::freeze(&"different schema")
                            .unwrap()
                            .key()
                            .clone(),
                    );
                }
            }
            assert_ne!(fingerprint(&changed).unwrap(), *expected.key());
        }
        assert!(std::ptr::eq(current(), current()));
    }

    /// Blocks until `open` is set through [`release`].
    fn wait_open(open: &Mutex<bool>, opened: &Condvar) {
        let mut guard = open.lock().unwrap();
        while !*guard {
            guard = opened.wait(guard).unwrap();
        }
    }

    fn release(open: &Mutex<bool>, opened: &Condvar) {
        *open.lock().unwrap() = true;
        opened.notify_all();
    }

    const FAR_OFF: std::time::Duration = std::time::Duration::from_hours(24);

    /// Test hook for [`Latch::get_by`]: either observes entry to the real
    /// `Condvar::wait_timeout` while the latch mutex is held, or steps a
    /// controlled deadline clock without real-time sleeping.
    pub(super) enum WaitProbe {
        BeforeWait(std::sync::mpsc::Sender<()>),
        ControlledDeadline {
            clock: Mutex<Instant>,
            observed: Mutex<Vec<std::time::Duration>>,
            steps: Mutex<std::collections::VecDeque<std::time::Duration>>,
        },
    }

    impl WaitProbe {
        pub(super) fn now(&self) -> Option<Instant> {
            match self {
                Self::BeforeWait(_) => None,
                Self::ControlledDeadline { clock, .. } => Some(*clock.lock().unwrap()),
            }
        }

        pub(super) fn step_wait(&self, left: std::time::Duration) -> bool {
            match self {
                Self::BeforeWait(waiting) => {
                    let _ = waiting.send(());
                    false
                }
                Self::ControlledDeadline {
                    clock,
                    observed,
                    steps,
                } => {
                    let Some(step) = steps.lock().unwrap().pop_front() else {
                        return false;
                    };
                    observed.lock().unwrap().push(left);
                    *clock.lock().unwrap() += step;
                    true
                }
            }
        }
    }

    #[test]
    fn a_waiting_bounded_call_is_woken_by_an_unbounded_callers_fill() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        static OPEN: Mutex<bool> = Mutex::new(false);
        static OPENED: Condvar = Condvar::new();
        static STARTED: AtomicBool = AtomicBool::new(false);
        static READINGS: AtomicUsize = AtomicUsize::new(0);
        static LATCH: Latch<usize> = Latch::new();
        /// A reading that takes until the test lets it finish.
        fn read_once_opened() -> usize {
            STARTED.store(true, Ordering::SeqCst);
            wait_open(&OPEN, &OPENED);
            READINGS.fetch_add(1, Ordering::SeqCst) + 1
        }
        struct ReleaseFiller {
            filler: Option<std::thread::JoinHandle<usize>>,
        }
        impl Drop for ReleaseFiller {
            fn drop(&mut self) {
                release(&OPEN, &OPENED);
                if let Some(handle) = self.filler.take() {
                    let _ = handle.join();
                }
            }
        }
        #[derive(Debug)]
        enum WaiterOutcome {
            Panicked,
            Returned(Option<usize>),
        }
        struct NotifyWaiterExit {
            done: Option<std::sync::mpsc::Sender<WaiterOutcome>>,
            waiting: std::sync::mpsc::Sender<()>,
            outcome: WaiterOutcome,
        }
        impl Drop for NotifyWaiterExit {
            fn drop(&mut self) {
                if let Some(done) = self.done.take() {
                    let report = std::mem::replace(&mut self.outcome, WaiterOutcome::Panicked);
                    let _ = done.send(report);
                }
                let _ = self.waiting.send(());
            }
        }

        // An unbounded caller runs the reading in its own thread.
        let mut filler_guard = ReleaseFiller {
            filler: Some(std::thread::spawn(|| {
                *LATCH.get_by(None, read_once_opened).unwrap()
            })),
        };
        while !STARTED.load(Ordering::SeqCst) {
            std::thread::yield_now();
        }
        let (waiting, entered) = std::sync::mpsc::channel();
        assert!(
            LATCH
                .wait_probe
                .set(WaitProbe::BeforeWait(waiting.clone()))
                .is_ok()
        );
        let (waiter_done_tx, waiter_done_rx) = std::sync::mpsc::channel();
        let waiter = std::thread::spawn(move || {
            let mut guard = NotifyWaiterExit {
                done: Some(waiter_done_tx),
                waiting,
                outcome: WaiterOutcome::Panicked,
            };
            let result = LATCH
                .get_by(Some(Instant::now() + FAR_OFF), read_once_opened)
                .copied();
            guard.outcome = WaiterOutcome::Returned(result);
            result
        });
        // Release the reading only once the bounded call is waiting, so the
        // fill must wake it rather than find the value already latched. If the
        // waiter returned or panicked before reaching the probe, release the
        // filler before failing so no background thread stays parked.
        entered.recv().unwrap();
        if let Ok(early) = waiter_done_rx.try_recv() {
            drop(filler_guard);
            let _ = waiter.join();
            match early {
                WaiterOutcome::Panicked => {
                    panic!("bounded waiter panicked before reaching WaitProbe");
                }
                WaiterOutcome::Returned(value) => {
                    panic!("bounded waiter returned {value:?} before reaching WaitProbe");
                }
            }
        }
        release(&OPEN, &OPENED);
        let filler_result = filler_guard.filler.take().unwrap().join();
        if filler_result.is_err() {
            LATCH.changed.notify_all();
        }
        let waiter_result = waiter.join();
        assert_eq!(filler_result.unwrap(), 1);
        assert_eq!(waiter_result.unwrap(), Some(1));
        assert_eq!(READINGS.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_bounded_call_never_reads_itself_after_its_reading_panicked() {
        use std::{
            sync::atomic::{AtomicUsize, Ordering},
            time::Duration,
        };

        static OPEN: Mutex<bool> = Mutex::new(false);
        static OPENED: Condvar = Condvar::new();
        static READINGS: AtomicUsize = AtomicUsize::new(0);
        static CALLER_THREAD: OnceLock<std::thread::ThreadId> = OnceLock::new();
        static LATCH: Latch<usize> = Latch::new();
        struct ReleaseOpen;
        impl Drop for ReleaseOpen {
            fn drop(&mut self) {
                release(&OPEN, &OPENED);
            }
        }
        /// The first reading panics; a later one takes until the test lets
        /// it finish.
        fn panic_first() -> usize {
            let reading = READINGS.fetch_add(1, Ordering::SeqCst) + 1;
            assert!(reading > 1, "the first reading fails");
            assert_ne!(
                Some(&std::thread::current().id()),
                CALLER_THREAD.get(),
                "bounded get_by must not retry the initializer inline on the calling thread"
            );
            wait_open(&OPEN, &OPENED);
            reading
        }

        CALLER_THREAD
            .set(std::thread::current().id())
            .expect("record calling thread");

        // The reading this call started panicked: it gives up at once rather
        // than read in its own thread.
        let value = LATCH.get_by(Some(Instant::now() + FAR_OFF), panic_first);
        assert_eq!(value, None);
        assert_eq!(READINGS.load(Ordering::SeqCst), 1);

        // A later call starts a new reading and waits for it until its own
        // deadline: drive the wait loop across two explicit clock steps so the
        // test proves get_by stays in its wait until the deadline expires
        // without sleeping on wall time. Always open the gate on unwind so the
        // retry thread cannot stay parked if an assertion fails.
        let _release_on_unwind = ReleaseOpen;
        let deadline_start = Instant::now();
        let deadline = deadline_start + Duration::from_millis(300);
        assert!(
            LATCH
                .wait_probe
                .set(WaitProbe::ControlledDeadline {
                    clock: Mutex::new(deadline_start),
                    observed: Mutex::new(Vec::new()),
                    steps: Mutex::new(std::collections::VecDeque::from([
                        Duration::from_millis(150),
                        Duration::from_millis(150),
                    ])),
                })
                .is_ok()
        );
        let value = LATCH.get_by(Some(deadline), panic_first);
        assert_eq!(value, None);
        let observed = match LATCH.wait_probe.get().expect("controlled probe") {
            WaitProbe::ControlledDeadline { observed, .. } => observed.lock().unwrap().clone(),
            WaitProbe::BeforeWait(_) => unreachable!(),
        };
        assert_eq!(
            observed,
            vec![Duration::from_millis(300), Duration::from_millis(150)]
        );
        // That call's reading runs in a thread it spawned, which need not have
        // begun yet; wait until it has, failing fast if the reading stopped
        // without incrementing READINGS (e.g. thread spawn failed).
        while READINGS.load(Ordering::SeqCst) < 2 {
            assert!(
                *LATCH.lock() == Reading::Running,
                "retry reading stopped before running"
            );
            std::thread::yield_now();
        }
        assert_eq!(READINGS.load(Ordering::SeqCst), 2);
        // A deadline already passed gives up at once and starts no other.
        assert_eq!(LATCH.get_by(Some(deadline), panic_first), None);
        assert_eq!(READINGS.load(Ordering::SeqCst), 2);

        // Released, that reading latches for every caller (steps are exhausted,
        // so get_by enters the real Condvar wait until the retry thread fills).
        release(&OPEN, &OPENED);
        let value = LATCH.get_by(Some(deadline + FAR_OFF), panic_first);
        assert_eq!(value, Some(&2));
        assert_eq!(READINGS.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn unavailable_components_are_explicit_and_still_comparable() {
        let build = BuildComponents {
            package_version: env!("CARGO_PKG_VERSION").into(),
            executable_modified: None,
            executable: Some("unavailable"),
            schema_reference: None,
            schema: Some("unavailable"),
            source_revision: "unavailable".into(),
        };
        let value = serde_json::to_value(&build).unwrap();
        assert!(value["executable_modified"].is_null());
        assert_eq!(value["executable"], "unavailable");
        assert!(value["schema_reference"].is_null());
        assert_eq!(value["schema"], "unavailable");
        assert_eq!(
            fingerprint(&build).unwrap(),
            *CanonicalObject::freeze(&value).unwrap().key()
        );
        assert_eq!(short_hash(None), "unavailable");
    }
}
