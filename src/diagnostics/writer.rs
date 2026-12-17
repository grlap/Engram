use super::{
    Event, Fingerprint, Surface,
    ring::{Ring, Sink},
};
use serde::Serialize;
use std::{
    io,
    path::Path,
    sync::{
        Arc, Condvar, Mutex, MutexGuard, OnceLock, TryLockError,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

#[derive(Debug, Default)]
struct Counters {
    queue: AtomicU64,
    io: AtomicU64,
    lock: AtomicU64,
    start: AtomicU64,
    oversized: AtomicU64,
    tracking: AtomicU64,
    quarantine_overflow: AtomicU64,
    timeout: AtomicU64,
}
fn increment(counter: &AtomicU64) {
    let _ = counter.try_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
        Some(value.saturating_add(1))
    });
}

#[derive(Debug, Default)]
struct Shared {
    producer: OnceLock<Producer>,
    counters: Counters,
    append: Mutex<()>,
    #[cfg(test)]
    append_hooks: Mutex<Option<Arc<AppendHooks>>>,
    #[cfg(test)]
    on_flush_wait: Mutex<Option<mpsc::SyncSender<()>>>,
    publication: Mutex<()>,
    accepted: AtomicU64,
    processed: AtomicU64,
    flush_requested: AtomicU64,
    flush_target: AtomicU64,
    flushed: AtomicU64,
    worker_exited: std::sync::atomic::AtomicBool,
    notification: (Mutex<()>, Condvar),
}

#[cfg(test)]
#[derive(Debug)]
struct AppendHooks {
    held: Mutex<Option<mpsc::SyncSender<()>>>,
    release: Mutex<mpsc::Receiver<()>>,
    contended: std::sync::atomic::AtomicBool,
}

impl Shared {
    #[cfg(test)]
    fn append_hooks(&self) -> Option<Arc<AppendHooks>> {
        self.append_hooks.lock().unwrap().clone()
    }

    fn worker_append_guard(&self) -> MutexGuard<'_, ()> {
        match self.append.try_lock() {
            Ok(guard) => guard,
            // This unit mutex protects exclusion, not mutable data. A prior
            // unwind released the ring's OS lock through its own RAII guard.
            Err(TryLockError::Poisoned(error)) => error.into_inner(),
            Err(TryLockError::WouldBlock) => {
                #[cfg(test)]
                if let Some(hooks) = self.append_hooks() {
                    let _guard = self
                        .notification
                        .0
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    hooks.contended.store(true, Ordering::Release);
                    self.notification.1.notify_all();
                }
                self.append
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
            }
        }
    }
}

#[derive(Clone, Debug, Serialize)]
struct Producer {
    build_fingerprint: Option<String>,
    source_revision: &'static str,
    pid: u32,
    instance_id: uuid::Uuid,
    surface: Surface,
    session_id: Option<String>,
    session_fingerprint: Option<Fingerprint>,
}

#[derive(Debug)]
pub(super) struct Writer {
    sender: Option<mpsc::SyncSender<Option<Event>>>,
    shared: Arc<Shared>,
}

impl Writer {
    pub(super) fn start(home: &Path, session: &str, surface: Surface) -> Arc<Self> {
        Self::with_sink(session, surface, Ring::new(home))
    }

    fn with_sink(session: &str, surface: Surface, ring: impl Sink + 'static) -> Arc<Self> {
        Self::with_identity(session, surface, ring, || {
            crate::build_identity::current()
                .build_fingerprint
                .as_ref()
                .map(ToString::to_string)
        })
    }

    fn with_identity(
        session: &str,
        surface: Surface,
        ring: impl Sink + 'static,
        identity: impl FnOnce() -> Option<String> + Send + 'static,
    ) -> Arc<Self> {
        let opaque = session.strip_prefix("session-").is_some_and(|tail| {
            !tail.is_empty() && tail.len() <= 20 && tail.bytes().all(|byte| byte.is_ascii_digit())
        });
        let mut producer = Producer {
            build_fingerprint: None,
            source_revision: crate::build_identity::source_revision(),
            pid: std::process::id(),
            instance_id: uuid::Uuid::new_v4(),
            surface,
            session_id: opaque.then(|| session.to_owned()),
            session_fingerprint: (!opaque).then(|| Fingerprint::session(session)),
        };
        let shared = Arc::new(Shared::default());
        let _ = shared.producer.set(producer.clone());
        let worker_shared = Arc::clone(&shared);
        let (sender, receiver) = mpsc::sync_channel(super::QUEUE_CAPACITY);
        let started = std::thread::Builder::new()
            .name("engram-diagnostics".into())
            .spawn(move || {
                struct WorkerExitGuard<'a> {
                    shared: &'a Shared,
                    receiver: Option<mpsc::Receiver<Option<Event>>>,
                }
                impl Drop for WorkerExitGuard<'_> {
                    fn drop(&mut self) {
                        // Publish receiver disconnection and worker_exited
                        // atomically under the same notification lock flush()
                        // holds around try_send(None).
                        let _guard = self
                            .shared
                            .notification
                            .0
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        drop(self.receiver.take());
                        self.shared.worker_exited.store(true, Ordering::Release);
                        self.shared.notification.1.notify_all();
                    }
                }
                let exit_guard = WorkerExitGuard {
                    shared: &worker_shared,
                    receiver: Some(receiver),
                };
                // The first identity lookup may read the executable. Keep it
                // off the startup caller just like all diagnostic disk work.
                producer.build_fingerprint = identity();
                run(
                    exit_guard
                        .receiver
                        .as_ref()
                        .expect("receiver lives for worker run"),
                    &worker_shared,
                    &ring,
                    &producer,
                );
            });
        Self::from_spawn(sender, shared, started.is_ok())
    }

    fn from_spawn(
        sender: mpsc::SyncSender<Option<Event>>,
        shared: Arc<Shared>,
        started: bool,
    ) -> Arc<Self> {
        if !started {
            increment(&shared.counters.start);
        }
        Arc::new(Self {
            sender: started.then_some(sender),
            shared,
        })
    }

    pub(super) fn emit(&self, event: &Event) {
        // Publish and count under one short, nonblocking admission lock.
        // Flush cannot capture an in-progress publication; dropped attempts
        // never advance the writer's ordered completion fence.
        let Ok(_publication) = self.shared.publication.try_lock() else {
            increment(&self.shared.counters.queue);
            return;
        };
        if self
            .sender
            .as_ref()
            .is_none_or(|sender| sender.try_send(Some(*event)).is_err())
        {
            increment(&self.shared.counters.queue);
        } else {
            increment(&self.shared.accepted);
        }
    }

    pub(super) fn control_exit_envelope(
        &self,
        event: &serde_json::Value,
        build: Option<String>,
    ) -> io::Result<serde_json::Value> {
        let mut producer = self
            .shared
            .producer
            .get()
            .ok_or_else(|| io::Error::other("diagnostic producer unavailable"))?
            .clone();
        producer.build_fingerprint = build;
        Ok(envelope(event, &self.shared, &producer))
    }

    pub(super) fn append_control_exit(&self, home: &Path, line: &[u8]) -> io::Result<()> {
        self.append_control_exit_by(home, line, Some(Instant::now() + super::EXIT_FLUSH))
    }

    fn append_control_exit_by(
        &self,
        home: &Path,
        line: &[u8],
        deadline: Option<Instant>,
    ) -> io::Result<()> {
        let _append = loop {
            if deadline.is_some_and(|limit| Instant::now() >= limit) {
                return Err(append_deadline());
            }
            match self.shared.append.try_lock() {
                Ok(guard) => break guard,
                Err(TryLockError::Poisoned(error)) => break error.into_inner(),
                Err(TryLockError::WouldBlock) => wait_for_append(deadline)?,
            }
        };
        let ring = Ring::new(home);
        loop {
            if deadline.is_some_and(|limit| Instant::now() >= limit) {
                return Err(append_deadline());
            }
            let result = ring.append_durable(line, || {
                #[cfg(test)]
                if let Some(hooks) = self.shared.append_hooks() {
                    if let Some(held) = hooks
                        .held
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .take()
                    {
                        held.send(()).unwrap();
                    }
                    hooks.release.lock().unwrap().recv().unwrap();
                }
            });
            match result {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    wait_for_append(deadline)?;
                }
                result => return result,
            }
        }
    }

    pub(super) fn has_activity(&self) -> bool {
        let counters = &self.shared.counters;
        self.shared.accepted.load(Ordering::Acquire) != 0
            || [
                &counters.queue,
                &counters.io,
                &counters.lock,
                &counters.start,
                &counters.oversized,
                &counters.tracking,
                &counters.quarantine_overflow,
                &counters.timeout,
            ]
            .iter()
            .any(|counter| counter.load(Ordering::Relaxed) != 0)
    }

    pub(super) fn tracking_lost(&self) {
        increment(&self.shared.counters.tracking);
    }

    pub(super) fn quarantine_overflow(&self) {
        increment(&self.shared.counters.quarantine_overflow);
    }

    /// Waits for all records accepted before this call to flush within
    /// `allowance`, stopping early if the worker has exited.
    pub(super) fn flush(&self, allowance: Duration) -> bool {
        self.flush_with_limit(Some(allowance))
    }

    /// Test-only unbounded drain without a wall-clock verdict, stopping early
    /// if the worker exits.
    #[cfg(test)]
    pub(super) fn flush_unbounded(&self) -> bool {
        self.flush_with_limit(None)
    }

    fn flush_with_limit(&self, allowance: Option<Duration>) -> bool {
        let Some(sender) = &self.sender else {
            return false;
        };
        let started = Instant::now();
        let Ok(guard) = self.shared.notification.0.lock() else {
            return false;
        };
        {
            let Ok(_publication) = self.shared.publication.try_lock() else {
                increment(&self.shared.counters.timeout);
                return false;
            };
            self.shared.flush_target.store(
                self.shared.accepted.load(Ordering::Acquire),
                Ordering::Release,
            );
        }
        let generation = self
            .shared
            .flush_requested
            .fetch_add(1, Ordering::AcqRel)
            .saturating_add(1);
        // Empty queues need a wake. A full queue already keeps the writer
        // active; the independent atomic fence cannot be dropped with it.
        if let Err(mpsc::TrySendError::Disconnected(_)) = sender.try_send(None) {
            return false;
        }
        self.wait_for_flush(generation, guard, started, allowance)
    }

    fn wait_for_flush(
        &self,
        generation: u64,
        mut guard: std::sync::MutexGuard<'_, ()>,
        started: Instant,
        allowance: Option<Duration>,
    ) -> bool {
        while self.shared.flushed.load(Ordering::Acquire) < generation {
            if self.shared.worker_exited.load(Ordering::Acquire) {
                return false;
            }
            #[cfg(test)]
            if let Some(hook) = self
                .shared
                .on_flush_wait
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()
            {
                let _ = hook.send(());
            }
            let Some(allowance) = allowance else {
                let Ok(next) = self.shared.notification.1.wait(guard) else {
                    return false;
                };
                guard = next;
                continue;
            };
            let remaining = allowance.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                increment(&self.shared.counters.timeout);
                return false;
            }
            let Ok((next, _)) = self.shared.notification.1.wait_timeout(guard, remaining) else {
                return false;
            };
            guard = next;
        }
        self.shared.counters.start.load(Ordering::Relaxed) == 0
            && self.shared.counters.io.load(Ordering::Relaxed) == 0
            && self.shared.counters.lock.load(Ordering::Relaxed) == 0
    }
}

fn append_deadline() -> io::Error {
    io::Error::new(
        io::ErrorKind::TimedOut,
        "diagnostic append lock deadline expired",
    )
}

fn wait_for_append(deadline: Option<Instant>) -> io::Result<()> {
    let sleep = match deadline {
        Some(limit) => {
            let remaining = limit.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(append_deadline());
            }
            remaining.min(Duration::from_millis(5))
        }
        None => Duration::from_millis(5),
    };
    std::thread::sleep(sleep);
    Ok(())
}

fn write(event: &Event, shared: &Shared, ring: &impl Sink, producer: &Producer) {
    let value = envelope(event, shared, producer);
    let mut line = value.to_string().into_bytes();
    line.push(b'\n');
    if line.len() > super::MAX_RECORD_BYTES {
        increment(&shared.counters.oversized);
        return;
    }
    let _append = shared.worker_append_guard();
    if let Err(error) = ring.append(&line) {
        increment(if error.kind() == io::ErrorKind::WouldBlock {
            &shared.counters.lock
        } else {
            &shared.counters.io
        });
    }
}

fn envelope(event: &impl Serialize, shared: &Shared, producer: &Producer) -> serde_json::Value {
    serde_json::json!({"engram_diagnostic":1,"producer":producer,"event":event,"loss":{"queue":shared.counters.queue.load(Ordering::Relaxed),"io":shared.counters.io.load(Ordering::Relaxed),"lock":shared.counters.lock.load(Ordering::Relaxed),"writer_start":shared.counters.start.load(Ordering::Relaxed),"oversized":shared.counters.oversized.load(Ordering::Relaxed),"tracking":shared.counters.tracking.load(Ordering::Relaxed),"quarantine_overflow":shared.counters.quarantine_overflow.load(Ordering::Relaxed),"flush_timeout":shared.counters.timeout.load(Ordering::Relaxed)}})
}

fn run(
    receiver: &mpsc::Receiver<Option<Event>>,
    shared: &Shared,
    ring: &impl Sink,
    producer: &Producer,
) {
    loop {
        match receiver.recv() {
            Ok(Some(event)) => {
                write(&event, shared, ring, producer);
                increment(&shared.processed);
            }
            Err(_) => return,
            Ok(None) => {}
        }
        let generation = shared.flush_requested.load(Ordering::Acquire);
        if generation > shared.flushed.load(Ordering::Acquire)
            && shared.processed.load(Ordering::Acquire)
                >= shared.flush_target.load(Ordering::Acquire)
        {
            write(&Event::summary(), shared, ring, producer);
            shared.flushed.store(generation, Ordering::Release);
            if let Ok(_guard) = shared.notification.0.lock() {
                shared.notification.1.notify_all();
            }
        }
    }
}

#[cfg(test)]
mod tests;
