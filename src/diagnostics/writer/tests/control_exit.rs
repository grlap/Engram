use super::*;
use crate::diagnostics::tests::records;

fn fatal_line(writer: &Writer) -> Vec<u8> {
    let mut bytes = serde_json::to_vec(
        &writer
            .control_exit_envelope(
                &serde_json::json!({"kind":"control_exit","code":"control_abnormal_exit"}),
                None,
            )
            .unwrap(),
    )
    .unwrap();
    bytes.push(b'\n');
    bytes
}

struct ClearHooks(Arc<Writer>);

impl Drop for ClearHooks {
    fn drop(&mut self) {
        let _guard = self
            .0
            .shared
            .notification
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let cleared = self
            .0
            .shared
            .append_hooks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(hooks) = cleared {
            // Drop the held sender even while the test still retains its Arc so
            // observe_held.recv() fails immediately on an early fatal exit.
            *hooks
                .held
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        }
        self.0.shared.notification.1.notify_all();
    }
}

#[test]
fn control_exit_serializes_with_the_worker_after_a_drain_timeout() {
    let home = crate::test_support::temp_home().unwrap();
    let (initializing, initialized) = mpsc::sync_channel(1);
    let (resume_identity, identity) = mpsc::sync_channel(1);
    let writer = Writer::with_identity(
        "session-1",
        Surface::Control,
        Ring::new(home.path()),
        move || {
            initializing.send(()).unwrap();
            identity.recv().unwrap();
            None
        },
    );
    initialized.recv().unwrap();
    writer.emit(&event());
    assert!(!writer.flush(Duration::ZERO));
    assert_eq!(writer.shared.counters.timeout.load(Ordering::Relaxed), 1);

    let (held, observe_held) = mpsc::sync_channel(1);
    let (release, resume_append) = mpsc::sync_channel(1);
    let hooks = Arc::new(AppendHooks {
        held: Mutex::new(Some(held)),
        release: Mutex::new(resume_append),
        contended: std::sync::atomic::AtomicBool::new(false),
    });
    *writer.shared.append_hooks.lock().unwrap() = Some(Arc::clone(&hooks));
    let fatal_writer = Arc::clone(&writer);
    let fatal_home = home.path().to_owned();
    let line = fatal_line(&writer);
    let fatal = std::thread::spawn(move || {
        let _clear = ClearHooks(Arc::clone(&fatal_writer));
        fatal_writer.append_control_exit_by(&fatal_home, &line, None)
    });
    // Both local and OS locks are held before the worker is released.
    if observe_held.recv().is_err() {
        let result = fatal.join().unwrap();
        panic!("fatal append ended before acquiring the ring lock: {result:?}");
    }
    resume_identity.send(()).unwrap();
    // The worker actually attempted the same local gate; absence of a
    // completion or a scheduling delay is not used as evidence. Wait on the
    // shared notification condvar so worker contention, exit, flush completion,
    // or hook teardown all wake immediately with no polling sleep.
    let mut guard = writer.shared.notification.0.lock().unwrap();
    while !hooks.contended.load(Ordering::Acquire) {
        if writer.shared.append_hooks().is_none() {
            drop(guard);
            let _ = release.send(());
            let _ = fatal.join();
            panic!("append hooks cleared before worker contended on the append gate");
        }
        if writer.shared.worker_exited.load(Ordering::Acquire) {
            drop(guard);
            let _ = release.send(());
            let _ = fatal.join();
            panic!("diagnostic worker exited before contending on the append gate");
        }
        if writer.shared.flushed.load(Ordering::Acquire) >= 1 {
            drop(guard);
            let _ = release.send(());
            let _ = fatal.join();
            panic!(
                "diagnostic worker completed the queued record without contending on the append gate"
            );
        }
        guard = writer.shared.notification.1.wait(guard).unwrap();
    }
    drop(guard);
    release.send(()).unwrap();
    fatal.join().unwrap().unwrap();
    assert!(drain(&writer), "{writer:#?}");
    let rows = records(home.path());
    for code in ["control_abnormal_exit", "tool_error"] {
        assert_eq!(
            rows.iter()
                .filter(|row| row["event"]["code"] == code)
                .count(),
            1,
            "{rows:?}"
        );
    }
    assert!(rows.iter().any(|row| row["event"]["kind"] == "summary"));
    assert_eq!(rows.last().unwrap()["loss"]["flush_timeout"], 1);
    let shared = &writer.shared;
    for counter in [
        &shared.counters.lock,
        &shared.counters.io,
        &shared.counters.start,
        &shared.counters.queue,
        &shared.counters.tracking,
    ] {
        assert_eq!(counter.load(Ordering::Relaxed), 0, "{writer:#?}");
    }
    assert_eq!(shared.counters.timeout.load(Ordering::Relaxed), 1);
    assert_eq!(shared.accepted.load(Ordering::Acquire), 1);
    assert_eq!(shared.processed.load(Ordering::Acquire), 1);
    assert_eq!(
        shared.flushed.load(Ordering::Acquire),
        shared.flush_requested.load(Ordering::Acquire)
    );
    assert!(drain(&writer), "a later flush remains healthy");
    assert_eq!(shared.counters.timeout.load(Ordering::Relaxed), 1);
}

struct BlockedAppend {
    entered: mpsc::SyncSender<()>,
    resume: Mutex<mpsc::Receiver<()>>,
    calls: AtomicUsize,
}

impl Sink for BlockedAppend {
    fn append(&self, _: &[u8]) -> io::Result<()> {
        if self.calls.fetch_add(1, Ordering::Relaxed) == 0 {
            self.entered.send(()).unwrap();
            self.resume.lock().unwrap().recv().unwrap();
        }
        Ok(())
    }
}

#[test]
fn control_exit_append_deadline_does_not_wait_for_a_blocked_worker() {
    let home = crate::test_support::temp_home().unwrap();
    let (entered, observe_append) = mpsc::sync_channel(1);
    let (resume, release_append) = mpsc::sync_channel(1);
    let writer = Writer::with_identity(
        "session-1",
        Surface::Control,
        BlockedAppend {
            entered,
            resume: Mutex::new(release_append),
            calls: AtomicUsize::new(0),
        },
        || None,
    );
    writer.emit(&event());
    observe_append.recv().unwrap();
    assert!(matches!(
        writer.shared.append.try_lock(),
        Err(TryLockError::WouldBlock)
    ));
    let line = fatal_line(&writer);
    let result = writer.append_control_exit_by(home.path(), &line, Some(Instant::now()));
    resume.send(()).unwrap();
    let error = result.unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    assert_eq!(error.to_string(), "diagnostic append lock deadline expired");
    assert!(!home.path().join("diagnostics").exists());
    assert!(drain(&writer));
    writer.append_control_exit(home.path(), &line).unwrap();
    assert_eq!(records(home.path()).len(), 1);
}

#[test]
fn control_exit_and_worker_recover_the_poisoned_unit_append_gate() {
    let home = crate::test_support::temp_home().unwrap();
    let writer = Writer::with_identity(
        "session-1",
        Surface::Control,
        Ring::new(home.path()),
        || None,
    );
    assert!(
        std::panic::catch_unwind(|| {
            let _gate = writer.shared.append.lock().unwrap();
            panic!("injected append-gate unwind");
        })
        .is_err()
    );
    writer
        .append_control_exit(home.path(), &fatal_line(&writer))
        .unwrap();
    writer.emit(&event());
    assert!(drain(&writer));
    let rows = records(home.path());
    assert!(rows.iter().any(|row| row["event"]["code"] == "tool_error"));
    assert!(
        rows.iter()
            .any(|row| row["event"]["code"] == "control_abnormal_exit")
    );
    assert_eq!(writer.shared.counters.lock.load(Ordering::Relaxed), 0);
}
