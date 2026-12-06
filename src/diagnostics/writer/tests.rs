use super::*;
use crate::diagnostics::{Correlation, Fault};
use std::sync::atomic::AtomicUsize;

mod control_exit;

#[derive(Clone, Copy)]
struct DrainStart {
    timeouts: u64,
    requested: u64,
}

impl DrainStart {
    fn capture(writer: &Writer) -> Self {
        Self {
            timeouts: writer.shared.counters.timeout.load(Ordering::Relaxed),
            requested: writer.shared.flush_requested.load(Ordering::Acquire),
        }
    }
}

// Test drains have one sequential flush caller; another caller would advance
// the generation independently of the flush whose result we are checking.
fn drained(writer: &Writer, start: DrainStart, result: bool) -> bool {
    assert_eq!(
        writer.shared.counters.timeout.load(Ordering::Relaxed),
        start.timeouts,
        "diagnostic drain timed out: {writer:#?}"
    );
    let generation = start.requested + 1;
    assert_eq!(
        writer.shared.flush_requested.load(Ordering::Acquire),
        generation,
        "diagnostic drain did not request exactly one generation: {writer:#?}"
    );
    assert!(
        writer.shared.flushed.load(Ordering::Acquire) >= generation,
        "{writer:#?}"
    );
    assert!(
        writer.shared.processed.load(Ordering::Acquire)
            >= writer.shared.flush_target.load(Ordering::Acquire),
        "{writer:#?}"
    );
    result
}

fn drain(writer: &Writer) -> bool {
    let start = DrainStart::capture(writer);
    let result = writer.flush_unbounded();
    drained(writer, start, result)
}

#[test]
fn drain_rejects_timeout_even_after_late_acknowledgement() {
    let (sender, _receiver) = mpsc::sync_channel(1);
    let shared = Arc::new(Shared::default());
    let writer = Writer::from_spawn(sender, Arc::clone(&shared), true);
    shared.accepted.store(1, Ordering::Release);
    let start = DrainStart::capture(&writer);
    let result = writer.flush(Duration::ZERO);
    assert!(!result);
    assert_eq!(
        shared.counters.timeout.load(Ordering::Relaxed),
        start.timeouts + 1
    );
    let requested = shared.flush_requested.load(Ordering::Acquire);
    let target = shared.flush_target.load(Ordering::Acquire);
    assert_eq!(requested, start.requested + 1);
    assert_eq!(target, 1);
    // No worker runs: model its acknowledgement after the timeout directly.
    shared.flushed.store(requested, Ordering::Release);
    shared.processed.store(target, Ordering::Release);
    // Both old drain checks pass, despite the false result being a timeout.
    assert_eq!(
        shared.flushed.load(Ordering::Acquire),
        shared.flush_requested.load(Ordering::Acquire)
    );
    assert!(
        shared.processed.load(Ordering::Acquire) >= shared.flush_target.load(Ordering::Acquire)
    );
    assert!(std::panic::catch_unwind(|| drained(&writer, start, result)).is_err());
}

#[test]
fn drain_rejects_early_return_without_a_new_generation() {
    let (sender, _receiver) = mpsc::sync_channel(1);
    let shared = Arc::new(Shared::default());
    let writer = Writer::from_spawn(sender, Arc::clone(&shared), false);
    let start = DrainStart::capture(&writer);
    let result = writer.flush(Duration::ZERO);
    assert!(!result);
    assert_eq!(
        shared.counters.timeout.load(Ordering::Relaxed),
        start.timeouts
    );
    assert_eq!(
        shared.flush_requested.load(Ordering::Acquire),
        start.requested
    );
    assert_eq!(
        shared.flushed.load(Ordering::Acquire),
        shared.flush_requested.load(Ordering::Acquire)
    );
    assert!(
        shared.processed.load(Ordering::Acquire) >= shared.flush_target.load(Ordering::Acquire)
    );
    assert!(std::panic::catch_unwind(|| drained(&writer, start, result)).is_err());
}

#[test]
fn completed_flush_is_observed_before_wait_without_notification() {
    let (sender, _receiver) = mpsc::sync_channel(1);
    let shared = Arc::new(Shared::default());
    let writer = Writer::from_spawn(sender, Arc::clone(&shared), true);
    shared.accepted.store(1, Ordering::Release);
    shared.processed.store(1, Ordering::Release);
    shared.flush_target.store(1, Ordering::Release);
    shared.flush_requested.store(1, Ordering::Release);
    shared.flushed.store(1, Ordering::Release);
    let guard = shared.notification.0.lock().unwrap();
    // Model acknowledgement arriving before the caller starts to wait. No
    // notification is sent, and no scheduling or remaining budget is needed.
    assert!(writer.wait_for_flush(1, guard, Instant::now(), Some(Duration::ZERO)));
    assert_eq!(shared.counters.timeout.load(Ordering::Relaxed), 0);
}

#[test]
fn pending_flush_with_no_remaining_allowance_counts_timeout() {
    let (sender, _receiver) = mpsc::sync_channel(1);
    let shared = Arc::new(Shared::default());
    let writer = Writer::from_spawn(sender, Arc::clone(&shared), true);
    shared.accepted.store(1, Ordering::Release);
    shared.flush_target.store(1, Ordering::Release);
    shared.flush_requested.store(1, Ordering::Release);
    let guard = shared.notification.0.lock().unwrap();
    assert!(!writer.wait_for_flush(1, guard, Instant::now(), Some(Duration::ZERO)));
    assert_eq!(shared.flushed.load(Ordering::Acquire), 0);
    assert_eq!(shared.processed.load(Ordering::Acquire), 0);
    assert_eq!(shared.counters.timeout.load(Ordering::Relaxed), 1);
}

fn event() -> Event {
    Event::failure(
        "note",
        Correlation::default(),
        Duration::ZERO,
        Fault::tool_error(),
    )
}

#[test]
fn post_fence_drops_cannot_acknowledge_older_queued_records() {
    struct Barriers {
        entered: mpsc::SyncSender<usize>,
        resume: Mutex<mpsc::Receiver<()>>,
        appends: AtomicUsize,
        lines: Arc<Mutex<Vec<serde_json::Value>>>,
    }
    impl Sink for Barriers {
        fn append(&self, line: &[u8]) -> io::Result<()> {
            let index = self.appends.fetch_add(1, Ordering::Relaxed);
            if index < 2 {
                self.entered.send(index).unwrap();
                self.resume.lock().unwrap().recv().unwrap();
            }
            self.lines
                .lock()
                .unwrap()
                .push(serde_json::from_slice(line).unwrap());
            Ok(())
        }
    }
    let (entered, observed) = mpsc::sync_channel(1);
    let (resume, waiting) = mpsc::sync_channel(1);
    let lines = Arc::new(Mutex::new(Vec::new()));
    let writer = Writer::with_sink(
        "session-1",
        Surface::Mcp,
        Barriers {
            entered,
            resume: Mutex::new(waiting),
            appends: AtomicUsize::new(0),
            lines: Arc::clone(&lines),
        },
    );
    writer.emit(&event());
    assert_eq!(observed.recv().unwrap(), 0);
    for _ in 0..super::super::QUEUE_CAPACITY {
        writer.emit(&event());
    }
    assert!(!writer.flush(Duration::ZERO));
    assert_eq!(writer.shared.flush_target.load(Ordering::Acquire), 257);
    let concurrent = Arc::clone(&writer);
    std::thread::spawn(move || {
        for _ in 0..=super::super::QUEUE_CAPACITY {
            concurrent.emit(&event());
        }
    })
    .join()
    .unwrap();
    resume.send(()).unwrap();
    assert_eq!(observed.recv().unwrap(), 1);
    assert_eq!(writer.shared.flushed.load(Ordering::Acquire), 0);
    assert_eq!(writer.shared.processed.load(Ordering::Acquire), 1);
    assert_eq!(lines.lock().unwrap().len(), 1);
    resume.send(()).unwrap();
    assert!(drain(&writer), "{writer:#?}");
    let rows = lines.lock().unwrap();
    assert_eq!(
        rows.iter()
            .filter(|row| row["event"]["code"] == "tool_error")
            .count(),
        257
    );
    assert_eq!(rows.last().unwrap()["loss"]["queue"], 257);
}

#[test]
fn flush_does_not_overtake_a_publication_in_progress() {
    let (sender, _receiver) = mpsc::sync_channel(1);
    let shared = Arc::new(Shared::default());
    let writer = Writer::from_spawn(sender, Arc::clone(&shared), true);
    let _publication = shared.publication.lock().unwrap();
    assert!(!writer.flush(super::super::EXIT_FLUSH));
    assert_eq!(shared.flush_requested.load(Ordering::Acquire), 0);
    assert_eq!(shared.counters.timeout.load(Ordering::Relaxed), 1);
    writer.emit(&event());
    assert_eq!(shared.accepted.load(Ordering::Acquire), 0);
    assert_eq!(shared.processed.load(Ordering::Acquire), 0);
    assert_eq!(shared.counters.queue.load(Ordering::Relaxed), 1);
}

#[test]
fn writer_start_failure_is_counted_and_exit_stays_bounded() {
    let (sender, _receiver) = mpsc::sync_channel(1);
    let shared = Arc::new(Shared::default());
    let writer = Writer::from_spawn(sender, Arc::clone(&shared), false);
    assert_eq!(shared.counters.start.load(Ordering::Relaxed), 1);
    writer.emit(&event());
    assert_eq!(shared.counters.queue.load(Ordering::Relaxed), 1);
    assert!(!writer.flush(super::super::EXIT_FLUSH));
    assert_eq!(shared.counters.timeout.load(Ordering::Relaxed), 0);
    assert_eq!(shared.flush_requested.load(Ordering::Relaxed), 0);
}

struct Fake {
    lines: Arc<Mutex<Vec<serde_json::Value>>>,
    failures: Arc<AtomicUsize>,
    failure: io::ErrorKind,
}
impl Sink for Fake {
    fn append(&self, line: &[u8]) -> io::Result<()> {
        if self
            .failures
            .try_update(Ordering::AcqRel, Ordering::Acquire, |remaining| {
                remaining.checked_sub(1)
            })
            .is_ok()
        {
            return Err(self.failure.into());
        }
        self.lines
            .lock()
            .unwrap()
            .push(serde_json::from_slice(line).unwrap());
        Ok(())
    }
}

#[test]
fn control_startup_and_admission_do_not_wait_for_build_identity() {
    let expected = crate::build_identity::current()
        .build_fingerprint
        .as_ref()
        .map(ToString::to_string);
    let identity = expected.clone();
    let lines = Arc::new(Mutex::new(Vec::new()));
    let retained = Arc::clone(&lines);
    let (entered, observed) = mpsc::sync_channel(1);
    let (resume, waiting) = mpsc::sync_channel(1);
    let (returned, ready) = mpsc::sync_channel(1);
    let startup = std::thread::spawn(move || {
        let caller = std::thread::current().id();
        let writer = Writer::with_identity(
            "session-1",
            Surface::Control,
            Fake {
                lines: retained,
                failures: Arc::new(AtomicUsize::new(0)),
                failure: io::ErrorKind::Other,
            },
            move || {
                let reader = std::thread::current().id();
                assert_ne!(
                    reader, caller,
                    "identity must be read off the startup thread"
                );
                entered.send(reader).unwrap();
                waiting.recv().unwrap();
                identity
            },
        );
        returned.send((caller, writer)).unwrap();
    });
    let reader = observed.recv().expect("identity reader entered");
    // Wrong-thread reads fail inside the callback before it waits. If startup
    // instead joins this separate reader while its input is withheld, neither
    // can advance; such a deadlock requires cancellation of the run.
    let (caller, writer) = ready.recv().expect("startup thread returned its writer");
    assert_ne!(caller, reader);
    writer.emit(&event());
    assert_eq!(writer.shared.accepted.load(Ordering::Acquire), 1);
    assert_eq!(writer.shared.processed.load(Ordering::Acquire), 0);
    assert!(!writer.flush(Duration::ZERO));
    assert_eq!(writer.shared.flush_target.load(Ordering::Acquire), 1);
    assert_eq!(writer.shared.flushed.load(Ordering::Acquire), 0);
    assert_eq!(writer.shared.counters.timeout.load(Ordering::Relaxed), 1);
    resume.send(()).unwrap();
    startup.join().unwrap();
    assert!(drain(&writer), "{writer:#?}");
    let rows = lines.lock().unwrap();
    assert_eq!(rows[0]["event"]["code"], "tool_error");
    assert_eq!(rows[0]["producer"]["surface"], "control");
    assert_eq!(
        rows[0]["producer"]["build_fingerprint"],
        serde_json::json!(expected)
    );
    assert_eq!(rows.last().unwrap()["event"]["code"], "loss_summary");
    assert_eq!(rows.last().unwrap()["loss"]["flush_timeout"], 1);
}

#[test]
fn idle_flush_wakes_writer_and_clean_exit_is_a_summary() {
    let lines = Arc::new(Mutex::new(Vec::new()));
    let writer = Writer::with_sink(
        "session-1",
        Surface::Control,
        Fake {
            lines: Arc::clone(&lines),
            failures: Arc::new(AtomicUsize::new(0)),
            failure: io::ErrorKind::Other,
        },
    );
    assert!(drain(&writer), "{writer:#?}");
    let lines = lines.lock().unwrap();
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0]["event"]["kind"], "summary");
    assert_eq!(lines[0]["event"]["code"], "loss_summary");
    assert_eq!(lines[0]["loss"]["queue"], 0);
    assert_eq!(lines[0]["loss"]["flush_timeout"], 0);
}

#[test]
fn losses_are_saturating_and_disclosed_after_each_injected_io_failure() {
    for failure in [
        io::ErrorKind::PermissionDenied,
        io::ErrorKind::StorageFull,
        io::ErrorKind::UnexpectedEof,
        io::ErrorKind::InvalidInput,
        io::ErrorKind::WouldBlock,
    ] {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let writer = Writer::with_sink(
            "session-11296",
            Surface::Control,
            Fake {
                lines: Arc::clone(&lines),
                failures: Arc::new(AtomicUsize::new(1)),
                failure,
            },
        );
        writer.emit(&event());
        writer.emit(&event());
        assert!(!drain(&writer), "{writer:#?}");
        let lines = lines.lock().unwrap();
        assert_eq!(lines.len(), 2);
        let field = if failure == io::ErrorKind::WouldBlock {
            "lock"
        } else {
            "io"
        };
        assert_eq!(lines.last().unwrap()["loss"][field], 1);
        assert_eq!(lines[0]["producer"]["session_id"], "session-11296");
    }
    let counter = AtomicU64::new(u64::MAX);
    increment(&counter);
    assert_eq!(counter.load(Ordering::Relaxed), u64::MAX);
}

#[test]
fn queue_full_exit_signal_cannot_be_dropped_or_join_a_blocked_writer() {
    struct Blocked {
        entered: mpsc::SyncSender<()>,
        resume: Mutex<mpsc::Receiver<()>>,
        first: AtomicUsize,
        lines: Arc<Mutex<Vec<serde_json::Value>>>,
    }
    impl Sink for Blocked {
        fn append(&self, line: &[u8]) -> io::Result<()> {
            if self.first.fetch_add(1, Ordering::Relaxed) == 0 {
                self.entered.send(()).unwrap();
                self.resume.lock().unwrap().recv().unwrap();
            }
            self.lines
                .lock()
                .unwrap()
                .push(serde_json::from_slice(line).unwrap());
            Ok(())
        }
    }
    let (entered, observed) = mpsc::sync_channel(1);
    let (resume, waiting) = mpsc::sync_channel(1);
    let lines = Arc::new(Mutex::new(Vec::new()));
    let writer = Writer::with_sink(
        "session-1",
        Surface::Mcp,
        Blocked {
            entered,
            resume: Mutex::new(waiting),
            first: AtomicUsize::new(0),
            lines: Arc::clone(&lines),
        },
    );
    writer.emit(&event());
    observed.recv().unwrap();
    for _ in 0..=super::super::QUEUE_CAPACITY {
        writer.emit(&event());
    }
    assert!(!writer.flush(Duration::from_millis(20)));
    assert_eq!(writer.shared.processed.load(Ordering::Acquire), 0);
    assert_eq!(writer.shared.flushed.load(Ordering::Acquire), 0);
    assert_eq!(writer.shared.counters.timeout.load(Ordering::Relaxed), 1);
    resume.send(()).unwrap();
    assert!(drain(&writer), "{writer:#?}");
    let lines = lines.lock().unwrap();
    let summary = lines.last().unwrap();
    assert_eq!(summary["event"]["code"], "loss_summary");
    assert_eq!(summary["event"]["kind"], "summary");
    assert_eq!(summary["loss"]["queue"], 1);
    assert_eq!(summary["loss"]["flush_timeout"], 1);
    assert_eq!(
        lines
            .iter()
            .filter(|row| row["event"]["code"] == "tool_error")
            .count(),
        super::super::QUEUE_CAPACITY + 1
    );
}

#[test]
fn flush_returns_false_after_worker_panics_without_timeout_loss() {
    struct PanickingSink {
        entered: mpsc::SyncSender<()>,
        allow_panic: Mutex<mpsc::Receiver<()>>,
    }
    impl Sink for PanickingSink {
        fn append(&self, _: &[u8]) -> io::Result<()> {
            self.entered.send(()).unwrap();
            let _ = self.allow_panic.lock().unwrap().recv();
            panic!("simulated diagnostic sink failure");
        }
    }
    let (entered, observe_sink) = mpsc::sync_channel(1);
    let (allow_panic, wait_for_flush) = mpsc::sync_channel(1);
    let writer = Writer::with_sink(
        "panic-flush-test",
        Surface::Mcp,
        PanickingSink {
            entered,
            allow_panic: Mutex::new(wait_for_flush),
        },
    );
    writer.emit(&event());
    observe_sink.recv().unwrap();
    // Gate the sink panic on wait_for_flush entering its condvar wait so the
    // test reliably covers waking an in-flight unbounded flush on worker exit.
    *writer.shared.on_flush_wait.lock().unwrap() = Some(allow_panic);
    assert!(!writer.flush_unbounded());
    assert!(writer.shared.worker_exited.load(Ordering::Acquire));
    assert!(!writer.flush(Duration::ZERO));
    assert_eq!(writer.shared.counters.timeout.load(Ordering::Relaxed), 0);
}
