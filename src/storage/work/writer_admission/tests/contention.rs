//! A synthetic two-process holder/waiter protocol. All files and stores are
//! below the repository target directory; no operational store is opened.
use super::*;
use crate::diagnostics::{
    Correlation, Diagnostics, Fingerprint, Surface,
    tests::{drain, records},
    transaction::{Context, Scope},
};
use std::{
    fs,
    io::{BufRead, BufReader, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
};
const CHILD_HOME: &str = "ENGRAM_WRITER_CONTENTION_HOME";
const CHILD_CAPTURE: &str = "ENGRAM_WRITER_CONTENTION_CAPTURE";

fn scoped(home: &Path, operation: &str) -> (Diagnostics, Scope) {
    let sink = Diagnostics::start(home, "session-12329", Surface::Mcp);
    let scope = Scope::enter(
        Context::new(
            sink.clone(),
            operation,
            Correlation::default(),
            Fingerprint::store(&home.join("shared.db")),
        )
        .capture_all_for_test(),
    );
    (sink, scope)
}
pub(super) fn within_target(home: &Path) -> PathBuf {
    let home = home.canonicalize().unwrap();
    let target = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("target")
        .canonicalize()
        .unwrap();
    assert!(home.starts_with(target));
    home
}
pub(super) const CHILD_READY_MARKER: &str = "ENGRAM_CHILD_READY";

pub(super) fn signal_ready() {
    let mut stdout = std::io::stdout().lock();
    // Emit a leading newline so the marker always starts on its own line even
    // when single-threaded libtest prints `test <name> ... ` without a newline.
    writeln!(stdout, "\n{CHILD_READY_MARKER}").expect("signal child readiness");
    stdout.flush().expect("flush child readiness");
}

pub(super) fn wait_for_release() {
    let mut signal = [0; 1];
    std::io::stdin()
        .read_exact(&mut signal)
        .expect("parent released the fixture");
    assert_eq!(&signal, b"!");
}
fn holder(home: &Path) {
    let home = within_target(home);
    let capture = std::env::var(CHILD_CAPTURE).unwrap() == "1";
    let mut store = SqliteStore::open(home.join("shared.db")).unwrap();
    let diagnostic = capture.then(|| scoped(&home, "update"));
    let transaction = store.begin_work_mutation().unwrap();
    let started = Instant::now();
    // Test protocol only: make the acquisition evidence durable before the
    // parent starts waiting. Product transaction hooks never flush to disk.
    if let Some((sink, _)) = &diagnostic {
        drain(sink);
    }
    signal_ready();
    wait_for_release();
    transaction.commit().unwrap();
    let held_ms = u64::try_from(started.elapsed().as_millis()).unwrap();
    if let Some((sink, _)) = &diagnostic {
        drain(sink);
    }
    fs::write(
        home.join("holder.json"),
        serde_json::to_vec(&serde_json::json!({
            "pid": std::process::id(), "observed_interval_ms": held_ms,
        }))
        .unwrap(),
    )
    .unwrap();
}

pub(super) struct OwnedChild {
    pub(super) process: Child,
    pub(super) home: PathBuf,
    stdout_drain: Option<std::thread::JoinHandle<()>>,
}
impl OwnedChild {
    pub(super) fn new(process: Child, home: PathBuf) -> Self {
        Self {
            process,
            home,
            stdout_drain: None,
        }
    }

    fn evidence(&self) -> String {
        fn tail(path: &Path) -> String {
            let Ok(mut file) = fs::File::open(path) else {
                return "unavailable".into();
            };
            let length = file
                .metadata()
                .map_or(0, |metadata| metadata.len())
                .min(16384);
            if file
                .seek(SeekFrom::End(-i64::try_from(length).unwrap()))
                .is_err()
            {
                return "unreadable".into();
            }
            let mut bytes = Vec::new();
            if file.take(16384).read_to_end(&mut bytes).is_err() {
                return "unreadable".into();
            }
            String::from_utf8_lossy(&bytes).into_owned()
        }
        format!(
            "stdout:\n{}\nstderr:\n{}",
            tail(&self.home.join("child.stdout")),
            tail(&self.home.join("child.stderr"))
        )
    }

    pub(super) fn ready(&mut self) {
        let stdout = self
            .process
            .stdout
            .take()
            .expect("owned child piped stdout");
        let mut reader = BufReader::new(stdout);
        let mut log = fs::File::create(self.home.join("child.stdout")).unwrap();
        let mut line = String::new();
        let mut saw_ready = false;
        loop {
            line.clear();
            let read = reader.read_line(&mut line).unwrap();
            if read == 0 {
                break;
            }
            let _ = log.write_all(line.as_bytes());
            if line.trim() == CHILD_READY_MARKER {
                saw_ready = true;
                break;
            }
        }
        let _ = log.flush();
        if !saw_ready {
            let status = self.process.wait().unwrap();
            panic!(
                "owned holder exited before acquisition: {status}\n{}",
                self.evidence()
            );
        }
        self.stdout_drain = Some(std::thread::spawn(move || {
            let _ = std::io::copy(&mut reader, &mut log);
        }));
    }

    pub(super) fn release(&mut self) {
        self.process
            .stdin
            .take()
            .expect("child input")
            .write_all(b"!")
            .unwrap();
    }

    pub(super) fn wait(&mut self) {
        let status = self.process.wait().unwrap();
        if let Some(drain) = self.stdout_drain.take() {
            let _ = drain.join();
        }
        assert!(status.success(), "owned holder failed\n{}", self.evidence());
    }
}
impl Drop for OwnedChild {
    fn drop(&mut self) {
        if self.process.try_wait().ok().flatten().is_none() {
            let _ = self.process.kill();
            let _ = self.process.wait();
        }
        if let Some(drain) = self.stdout_drain.take() {
            let _ = drain.join();
        }
        if std::thread::panicking() {
            eprintln!("owned holder failure evidence\n{}", self.evidence());
        }
    }
}

/// The note window this test waits out, shorter than the product's minute.
const NOTE_WINDOW: Duration = Duration::from_secs(2);

fn window_ms() -> u64 {
    u64::try_from(NOTE_WINDOW.as_millis()).unwrap()
}

#[test]
fn known_holder_is_identified_without_changing_the_note_budget() {
    if let Some(home) = std::env::var_os(CHILD_HOME) {
        holder(Path::new(&home));
        return;
    }
    let mut measurements = Vec::new();
    for capture in [false, true] {
        let home = crate::test_support::temp_home().unwrap();
        let root = within_target(home.path());
        let mut store = SqliteStore::open(root.join("shared.db")).unwrap();
        // Keep the synthetic seed inside the admitted store schema. A second
        // real opener validates it before starting the child protocol.
        drop(SqliteStore::open(root.join("shared.db")).expect("admitted synthetic seed"));
        let before = crate::storage::test_database_shape_snapshot(&store.connection).unwrap();
        let module = module_path!().split_once("::").unwrap().1;
        let child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                &format!("{module}::known_holder_is_identified_without_changing_the_note_budget"),
                "--nocapture",
            ])
            .env(CHILD_HOME, &root)
            .env(CHILD_CAPTURE, if capture { "1" } else { "0" })
            .stdin(Stdio::piped())
            .current_dir(&root)
            .stdout(Stdio::piped())
            .stderr(Stdio::from(
                fs::File::create(root.join("child.stderr")).unwrap(),
            ))
            .spawn()
            .unwrap();
        let mut child = OwnedChild::new(child, root.clone());
        child.ready();
        let diagnostic = capture.then(|| scoped(&root, "note"));
        // The child holds the real cross-process write lock until `release()`
        // below. Drive the waiter's note window on the deterministic test clock
        // so this test never waits out real seconds or compares wall clocks.
        let (error, simulated_ms) = crate::storage::operation_deadline::with_test_clock(|_| {
            let started = crate::storage::operation_deadline::now();
            let error = crate::storage::operation_deadline::with_wait_pause_hook(
                |_| {
                    crate::storage::operation_deadline::advance_test_clock(Duration::from_millis(
                        500,
                    ));
                },
                || {
                    test_policy::with_writer_admission_test_policy(
                        Some(NOTE_WINDOW),
                        || {},
                        || {
                            let mut note = store.note_writer_admission();
                            note.begin_work_mutation().unwrap_err()
                        },
                    )
                },
            );
            let simulated_ms = u64::try_from(
                crate::storage::operation_deadline::now()
                    .saturating_duration_since(started)
                    .as_millis(),
            )
            .unwrap();
            (error, simulated_ms)
        });
        let StoreError::WorkWriterAdmissionRefused {
            reason: WorkWriterAdmissionReason::BusyBudgetExhausted,
            budget_ms,
            ..
        } = error
        else {
            panic!("expected native admission refusal: {error:?}");
        };
        assert_eq!(budget_ms, window_ms());
        assert!(
            simulated_ms >= window_ms(),
            "simulated_ms={simulated_ms} < window_ms={}",
            window_ms()
        );
        assert_eq!(timeout(&store), ordinary_ms());
        assert!(store.connection.is_autocommit());
        // Evidence protocol only: drain the waiter while the child's writer
        // is idle at the release barrier. Production ring writes remain
        // nonblocking and may lose records under concurrent lock contention.
        if let Some((sink, _)) = &diagnostic {
            drain(sink);
        }
        child.release();
        child.wait();
        let holder: serde_json::Value =
            serde_json::from_slice(&fs::read(root.join("holder.json")).unwrap()).unwrap();
        let held_ms = holder["observed_interval_ms"].as_u64().unwrap();
        assert_eq!(
            crate::storage::test_database_shape_snapshot(&store.connection).unwrap(),
            before,
            "neither the holding transaction nor refused attempt changes durable rows"
        );
        if let Some((sink, _)) = &diagnostic {
            drain(sink);
        }
        let rows = records(&root);
        let transactions = rows
            .iter()
            .filter(|r| r["event"]["kind"] == "store_transaction")
            .collect::<Vec<_>>();
        if capture {
            let acquired = transactions
                .iter()
                .find(|r| r["event"]["stage"] == "acquired")
                .unwrap();
            let settled = transactions
                .iter()
                .find(|r| r["event"]["stage"] == "settled")
                .unwrap();
            let refused = transactions
                .iter()
                .find(|r| r["event"]["stage"] == "acquisition_failed")
                .unwrap();
            assert_eq!(transactions.len(), 3, "{transactions:?}");
            assert_eq!(acquired["producer"]["pid"], holder["pid"]);
            assert_eq!(settled["producer"]["pid"], holder["pid"]);
            assert_ne!(refused["producer"]["pid"], holder["pid"]);
            assert_eq!(
                acquired["producer"]["instance_id"],
                settled["producer"]["instance_id"]
            );
            assert_eq!(
                acquired["event"]["store_transaction"]["transaction_seq"],
                settled["event"]["store_transaction"]["transaction_seq"]
            );
            assert_eq!(settled["event"]["operation"], "update");
            assert_eq!(refused["event"]["operation"], "note");
            assert_eq!(
                settled["event"]["store_transaction"]["store_path_fingerprint"],
                refused["event"]["store_transaction"]["store_path_fingerprint"]
            );
            assert_eq!(
                settled["event"]["store_transaction"]["connection_autocommit"],
                true
            );
            assert!(refused["event"]["store_transaction"]["acquired_interval_ms"].is_null());
            assert_eq!(
                refused["event"]["store_transaction"]["budget"]["shared_window_ms"],
                window_ms()
            );
            assert!(
                settled["event"]["store_transaction"]["acquired_interval_ms"]
                    .as_u64()
                    .is_some()
            );
            assert!(
                refused["event"]["store_transaction"]["admission_ms"]
                    .as_u64()
                    .is_some()
            );
        } else {
            assert_eq!(transactions, Vec::<&serde_json::Value>::new());
        }
        measurements.push(serde_json::json!({
            "capture": if capture { "full" } else { "no_observer" },
            "configured_note_window_ms": window_ms(), "effective_allowance_ms": budget_ms,
            "waiter_simulated_ms": simulated_ms, "holder_observed_interval_ms": held_ms,
            "retained_transaction_records": transactions.len(), "holder_pid": holder["pid"],
            "diagnostic_holder": transactions.iter()
                .find(|r| r["event"]["stage"] == "settled")
                .map(|r| serde_json::json!({
                    "instance_id": r["producer"]["instance_id"],
                    "transaction_seq": r["event"]["store_transaction"]["transaction_seq"],
                    "acquired_interval_ms": r["event"]["store_transaction"]["acquired_interval_ms"],
                })),
        }));
    }
    println!(
        "synthetic_writer_contention={}",
        serde_json::to_string(&measurements).unwrap()
    );
}
