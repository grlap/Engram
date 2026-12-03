use super::ring::{Ring, Sink};
use super::*;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{self, Write},
    path::Path,
    time::Duration,
};

// Record assertions need completion, not the best-effort production exit
// budget. This finite watchdog bounds a broken test under host or disk load.
pub(crate) const RECORD_DRAIN: Duration = Duration::from_secs(30);

pub(crate) fn drain(sink: &Diagnostics) {
    assert!(
        sink.flush(RECORD_DRAIN),
        "diagnostic drain or sink failed within the {RECORD_DRAIN:?} allowance: {sink:#?}"
    );
}

pub(crate) fn records(home: &Path) -> Vec<Value> {
    (0..4)
        .flat_map(|index| {
            fs::read_to_string(home.join(format!("diagnostics/engram-{index}.jsonl")))
                .unwrap_or_default()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect::<Vec<_>>()
        })
        .collect()
}

#[test]
fn diagnostics_writer_admission_keeps_native_fields_without_source_text() {
    let home = crate::test_support::temp_home().unwrap();
    let sentinel = "PRIVATE SQL path and argument";
    let sink = Diagnostics::start(home.path(), "session-11296", Surface::Mcp);
    let error = crate::StoreError::WorkWriterAdmissionRefused {
        reason: crate::storage::WorkWriterAdmissionReason::BusyBudgetExhausted,
        phase: crate::storage::WorkWriterAdmissionPhase::BeginImmediate,
        elapsed_ms: 10_007,
        budget_ms: 10_000,
        sqlite_primary_code: Some(rusqlite::ffi::SQLITE_BUSY),
        sqlite_extended_code: Some(rusqlite::ffi::SQLITE_BUSY),
        source: Box::new(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
            Some(sentinel.into()),
        )),
    };
    sink.emit(Event::failure(
        "note",
        Correlation::default(),
        Duration::from_millis(10_011),
        Fault::store(&error),
    ));
    sink.emit(Event::failure(
        "note",
        Correlation::default(),
        Duration::ZERO,
        Fault::mcp_verb(&error.into()),
    ));
    drain(&sink);
    let rows = records(home.path());
    let event = &rows
        .iter()
        .find(|row| row["event"]["code"] == "writer_admission_refused")
        .unwrap()["event"];
    assert_eq!(event["writer_admission"]["reason"], "busy_budget_exhausted");
    assert_eq!(event["writer_admission"]["phase"], "begin_immediate");
    assert_eq!(event["writer_admission"]["elapsed_ms"], 10_007);
    assert_eq!(event["writer_admission"]["budget_ms"], 10_000);
    assert_eq!(
        event["writer_admission"]["sqlite_primary_code"],
        rusqlite::ffi::SQLITE_BUSY
    );
    assert_eq!(
        event["writer_admission"]["sqlite_extended_code"],
        rusqlite::ffi::SQLITE_BUSY
    );
    assert_eq!(event["elapsed_ms"], 10_011);
    let mcp_event = &rows
        .iter()
        .find(|row| row["event"]["code"] == "engram_store_error")
        .unwrap()["event"];
    assert_eq!(mcp_event["sqlite_code"], rusqlite::ffi::SQLITE_BUSY);
    assert!(mcp_event["writer_admission"].is_object());
    assert_eq!(mcp_event["writer_admission"], event["writer_admission"]);
    assert_eq!(mcp_event["reason"], event["reason"]);
    assert!(!serde_json::to_string(&rows).unwrap().contains(sentinel));

    let rolled_back = crate::StoreError::WorkWriterAdmissionRefused {
        reason: crate::storage::WorkWriterAdmissionReason::BusyBudgetExhausted,
        phase: crate::storage::WorkWriterAdmissionPhase::BeforeCommit,
        elapsed_ms: 1_200,
        budget_ms: 1_000,
        sqlite_primary_code: Some(rusqlite::ffi::SQLITE_BUSY),
        sqlite_extended_code: Some(rusqlite::ffi::SQLITE_BUSY),
        source: Box::new(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
            Some(sentinel.into()),
        )),
    };
    let rolled_back_json = serde_json::to_value(Fault::store(&rolled_back)).unwrap();
    assert_eq!(
        rolled_back_json["writer_admission"]["phase"],
        "before_commit"
    );
    assert_eq!(rolled_back_json["writer_admission"]["elapsed_ms"], 1_200);
    assert_eq!(rolled_back_json["writer_admission"]["budget_ms"], 1_000);
    assert!(
        rolled_back_json["reason"]
            .as_str()
            .unwrap()
            .contains("rolled back")
    );
    assert!(!rolled_back_json.to_string().contains(sentinel));
}

#[test]
fn mcp_verb_faults_keep_native_sqlite_details_and_control_codes() {
    for (native_code, control_code) in [
        (rusqlite::ffi::SQLITE_BUSY_SNAPSHOT, "sqlite_busy"),
        (rusqlite::ffi::SQLITE_LOCKED_SHAREDCACHE, "sqlite_locked"),
        (rusqlite::ffi::SQLITE_IOERR, "sqlite_error"),
    ] {
        let source = rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(native_code),
            Some("PRIVATE SQL path and argument".into()),
        );
        let error: crate::verbs::VerbError = crate::StoreError::Sqlite(source).into();
        let control = serde_json::to_value(Fault::store(&error.error)).unwrap();
        let mcp = serde_json::to_value(Fault::mcp_verb(&error)).unwrap();
        assert_eq!(control["code"], control_code);
        assert_eq!(mcp["code"], "engram_store_error");
        assert_eq!(mcp["sqlite_code"], native_code);
        assert_eq!(mcp["reason"], control["reason"]);
        assert!(!serde_json::to_string(&mcp).unwrap().contains("PRIVATE"));
    }
    let error: crate::verbs::VerbError =
        crate::StoreError::InvalidWork("PRIVATE refusal".into()).into();
    let control = serde_json::to_value(Fault::store(&error.error)).unwrap();
    let mcp = serde_json::to_value(Fault::mcp_verb(&error)).unwrap();
    assert_eq!(control["code"], "storage_error");
    assert_eq!(mcp["code"], "work_invalid");
    assert!(!serde_json::to_string(&mcp).unwrap().contains("PRIVATE"));
}

#[test]
fn exact_fingerprints_and_privacy_survive_normal_exit() {
    let home = crate::test_support::temp_home().unwrap();
    let sentinel = "PRIVATE actor SQL SELECT token path C:/secret arbitrary identity";
    let sink = Diagnostics::start(home.path(), sentinel, Surface::Mcp);
    let error = crate::StoreError::Sqlite(rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
        Some(sentinel.into()),
    ));
    sink.emit(Event::failure(
        sentinel,
        Correlation {
            attempt_fingerprint: Some(Fingerprint::attempt(sentinel)),
            ..Correlation::default()
        },
        Duration::from_secs(6),
        Fault::store(&error),
    ));
    drain(&sink);
    let rows = records(home.path());
    assert_eq!(rows.len(), 2);
    let row = rows
        .iter()
        .find(|row| row["event"]["code"] == "sqlite_busy")
        .unwrap();
    assert_eq!(row["event"]["sqlite_code"], rusqlite::ffi::SQLITE_BUSY);
    assert_eq!(row["event"]["elapsed_ms"], 6000);
    assert_eq!(row["event"]["operation"], "unknown");
    assert!(row["producer"]["session_id"].is_null());
    let mut reference = Sha256::new();
    reference.update(b"engram-diagnostic-session-v1");
    reference.update([0]);
    reference.update(sentinel.as_bytes());
    assert_eq!(
        row["producer"]["session_fingerprint"],
        format!("{:x}", reference.finalize())
    );
    assert_ne!(
        Fingerprint::session(sentinel),
        Fingerprint::attempt(sentinel)
    );
    assert_ne!(Fingerprint::attempt(" key"), Fingerprint::attempt("key"));
    assert!(!serde_json::to_string(&rows).unwrap().contains(sentinel));
    assert_eq!(
        row["producer"]["build_fingerprint"],
        crate::build_identity::current()
            .build_fingerprint
            .as_ref()
            .unwrap()
            .as_str()
    );
}

#[test]
fn ring_repairs_only_a_bounded_torn_tail_and_refuses_bad_layouts() {
    let home = crate::test_support::temp_home().unwrap();
    let ring = Ring::new(home.path());
    ring.append(b"{\"ok\":1}\n").unwrap();
    fs::OpenOptions::new()
        .append(true)
        .open(home.path().join("diagnostics/engram-0.jsonl"))
        .unwrap()
        .write_all(b"{\"torn\":")
        .unwrap();
    ring.append(b"{\"ok\":2}\n").unwrap();
    assert_eq!(records(home.path()).len(), 2);
    fs::write(home.path().join("diagnostics/engram.lock"), b"not empty").unwrap();
    assert_eq!(
        ring.append(b"{}\n").unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
    fs::write(home.path().join("diagnostics/engram.lock"), b"").unwrap();
    fs::create_dir(home.path().join("diagnostics/engram-1.jsonl")).unwrap();
    assert_eq!(
        ring.append(b"{}\n").unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );
    assert_eq!(
        ring.append(&vec![0; MAX_RECORD_BYTES + 1])
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidData
    );
}

fn fill_ring(home: &Path) {
    let directory = home.join("diagnostics");
    fs::create_dir(&directory).unwrap();
    // Leave space for one writer record. The next record rotates it into
    // segment 1 while the writers are still active.
    let record = format!("{:width$}\n", "{}", width = MAX_RECORD_BYTES - 1);
    let segment = record.repeat(usize::try_from(ring::FILE_BYTES).unwrap() / record.len());
    assert_eq!(segment.len() as u64, ring::FILE_BYTES);
    let active = &segment[..segment.len() - record.len()];
    fs::write(directory.join("engram-0.jsonl"), active).unwrap();
    for index in 1..4 {
        fs::write(directory.join(format!("engram-{index}.jsonl")), &segment).unwrap();
    }
}

#[test]
fn concurrent_writers_rotate_without_interleaving_or_exceeding_bounds() {
    let home = crate::test_support::temp_home().unwrap();
    fill_ring(home.path());
    let successes = std::thread::scope(|scope| {
        let writers = (0..2)
            .map(|producer| {
                let root = home.path();
                scope.spawn(move || {
                    let ring = Ring::new(root);
                    let padding = "x".repeat(3900);
                    let mut successes = 0;
                    for sequence in 0..64 {
                        let line = format!(
                            "{{\"producer\":{producer},\"sequence\":{sequence},\"padding\":\"{padding}\"}}\n"
                        );
                        match ring.append(line.as_bytes()) {
                            Ok(()) => successes += 1,
                            Err(error) => assert_eq!(
                                error.kind(),
                                io::ErrorKind::WouldBlock,
                                "unexpected ring append error: {error}"
                            ),
                        }
                    }
                    successes
                })
            })
            .collect::<Vec<_>>();
        writers
            .into_iter()
            .map(|writer| writer.join().unwrap())
            .sum::<usize>()
    });
    // A single lock holder can make its peer skip every attempt. Across
    // both writers, the successful holder also has uncontended attempts.
    assert!(successes >= 2);
    let rows = records(home.path());
    assert_eq!(
        rows.iter()
            .filter(|row| row.get("producer").is_some())
            .count(),
        successes
    );
    let rotated = fs::read_to_string(home.path().join("diagnostics/engram-1.jsonl")).unwrap();
    assert!(rotated.contains("\"producer\":"));
    let mut total = 0;
    for entry in fs::read_dir(home.path().join("diagnostics")).unwrap() {
        let entry = entry.unwrap();
        let size = entry.metadata().unwrap().len();
        assert!(size <= ring::FILE_BYTES);
        total += size;
    }
    assert!(total <= 4 * ring::FILE_BYTES);
    assert_eq!(
        fs::metadata(home.path().join("diagnostics/engram.lock"))
            .unwrap()
            .len(),
        0
    );
}

#[test]
fn record_write_handles_partial_writes_full_disk_and_flush_failure() {
    struct Broken {
        writes: usize,
        fail_flush: bool,
    }
    impl Write for Broken {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.writes += 1;
            if self.writes == 1 {
                Ok(bytes.len().min(2))
            } else if self.fail_flush {
                Ok(bytes.len())
            } else {
                Err(io::ErrorKind::StorageFull.into())
            }
        }
        fn flush(&mut self) -> io::Result<()> {
            Err(io::ErrorKind::PermissionDenied.into())
        }
    }
    assert_eq!(
        ring::write_record(
            &mut Broken {
                writes: 0,
                fail_flush: false
            },
            b"record\n"
        )
        .unwrap_err()
        .kind(),
        io::ErrorKind::StorageFull
    );
    assert_eq!(
        ring::write_record(
            &mut Broken {
                writes: 0,
                fail_flush: true
            },
            b"record\n"
        )
        .unwrap_err()
        .kind(),
        io::ErrorKind::PermissionDenied
    );
}

#[test]
fn real_sqlite_contention_preserves_typed_codes_without_logging_sql() {
    let home = crate::test_support::temp_home().unwrap();
    let database = home.path().join("contention.sqlite3");
    let first = rusqlite::Connection::open(&database).unwrap();
    first
        .execute_batch("CREATE TABLE observed (value TEXT); BEGIN IMMEDIATE;")
        .unwrap();
    let second = rusqlite::Connection::open(&database).unwrap();
    second.busy_timeout(Duration::ZERO).unwrap();
    let error = second
        .execute_batch("INSERT INTO observed VALUES ('PRIVATE-SQL-text')")
        .unwrap_err();
    let sink = Diagnostics::start(home.path(), "session-1", Surface::Mcp);
    sink.emit(Event::failure(
        "note",
        Correlation::default(),
        Duration::ZERO,
        Fault::store(&crate::StoreError::Sqlite(error)),
    ));
    drain(&sink);
    let rows = records(home.path());
    let error = rows
        .iter()
        .find(|row| row["event"]["code"] == "sqlite_busy")
        .unwrap();
    assert_eq!(error["event"]["sqlite_code"], rusqlite::ffi::SQLITE_BUSY);
    assert!(!serde_json::to_string(&rows).unwrap().contains("PRIVATE"));
}

#[test]
fn ordinary_busy_diagnostics_preserve_extended_codes_without_statement_prose() {
    let home = crate::test_support::temp_home().unwrap();
    let marker = uuid::Uuid::new_v4().to_string();
    assert!(!home.path().to_string_lossy().contains(&marker));
    let sink = Diagnostics::start(home.path(), "control-busy", Surface::Control);
    for code in [
        rusqlite::ffi::SQLITE_BUSY_SNAPSHOT,
        rusqlite::ffi::SQLITE_LOCKED_SHAREDCACHE,
    ] {
        let error = crate::StoreError::Sqlite(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(code),
            Some(marker.clone()),
        ));
        sink.emit(Event::failure(
            "execution_observe",
            Correlation::default(),
            Duration::ZERO,
            Fault::store(&error),
        ));
    }
    drain(&sink);
    let rows = records(home.path());
    let codes = rows
        .iter()
        .filter(|row| {
            matches!(
                row["event"]["code"].as_str(),
                Some("sqlite_busy" | "sqlite_locked")
            )
        })
        .map(|row| row["event"]["sqlite_code"].as_i64().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        codes,
        [
            i64::from(rusqlite::ffi::SQLITE_BUSY_SNAPSHOT),
            i64::from(rusqlite::ffi::SQLITE_LOCKED_SHAREDCACHE)
        ]
    );
    assert!(!serde_json::to_string(&rows).unwrap().contains(&marker));
}

#[test]
fn diagnostic_ring_process_worker() {
    let Some(root) = std::env::var_os("ENGRAM_DIAGNOSTICS_TEST_HOME") else {
        return;
    };
    let root = std::path::PathBuf::from(root).canonicalize().unwrap();
    let anchor = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("target")
        .canonicalize()
        .unwrap();
    assert!(root.starts_with(anchor));
    let ring = Ring::new(&root);
    let pid = std::process::id();
    let padding = "x".repeat(3900);
    for sequence in 0..64 {
        let line = format!("{{\"pid\":{pid},\"sequence\":{sequence},\"padding\":\"{padding}\"}}\n");
        match ring.append(line.as_bytes()) {
            Ok(()) => {}
            Err(error) => assert_eq!(
                error.kind(),
                io::ErrorKind::WouldBlock,
                "unexpected ring append error: {error}"
            ),
        }
    }
}

#[test]
fn separate_processes_share_one_bounded_ring_and_never_interleave() {
    let home = crate::test_support::temp_home().unwrap();
    fill_ring(home.path());
    let mut children = Vec::new();
    for _ in 0..2 {
        children.push(
            std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "diagnostics::tests::diagnostic_ring_process_worker",
                    "--nocapture",
                ])
                .env("ENGRAM_DIAGNOSTICS_TEST_HOME", home.path())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap(),
        );
    }
    for child in children {
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let mut total = 0;
    let mut records_written = 0;
    let mut rotated = false;
    for index in 0..4 {
        let path = home
            .path()
            .join(format!("diagnostics/engram-{index}.jsonl"));
        let size = fs::metadata(&path).unwrap().len();
        assert!(size <= ring::FILE_BYTES);
        total += size;
        for line in fs::read(&path)
            .unwrap()
            .split_inclusive(|byte| *byte == b'\n')
        {
            assert!(line.len() <= MAX_RECORD_BYTES);
            let row: Value = serde_json::from_slice(line).unwrap();
            if row.get("pid").is_some() {
                records_written += 1;
                rotated |= index == 1;
            }
        }
    }
    assert!(total <= 4 * ring::FILE_BYTES);
    assert!(records_written >= 2);
    assert!(rotated);
}
