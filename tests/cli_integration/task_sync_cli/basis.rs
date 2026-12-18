use super::*;
use engram::{
    WorkId,
    storage::{FolderDisk, FolderHead, FolderHeadReason, FolderSource},
    task_sync::{inventory::InventoryRoot, progress::ExportCut},
};
use serde_json::json;
use std::collections::BTreeMap;

pub(super) fn inspect(home: &Path, marker: &Path, success: bool) -> Value {
    report(home, marker, &["--json"], success)
}

fn run_basis(home: &Path, marker: &Path, options: &[&str]) -> Output {
    command(home, marker)
        .current_dir(marker.parent().unwrap())
        .env("PATH", home.join("no-executables"))
        .env_remove("ENGRAM_SESSION_ID")
        .env_remove("ENGRAM_ACTOR_ID")
        .args(["task-sync", "basis"])
        .args(options)
        .output()
        .unwrap()
}

fn report(home: &Path, marker: &Path, options: &[&str], success: bool) -> Value {
    let output = run_basis(home, marker, options);
    assert_eq!(output.status.code(), Some(i32::from(!success)));
    assert_eq!(output.stderr.as_slice(), b"");
    let stdout = std::str::from_utf8(&output.stdout).unwrap();
    if options.contains(&"--json") {
        assert_eq!(stdout.lines().count(), 1);
    } else {
        assert!(stdout.lines().count() > 1);
    }
    serde_json::from_str(stdout).unwrap()
}

#[test]
fn task_sync_basis_never_bootstraps_or_prints_read_errors() {
    let root = test_support::temp_home().unwrap();
    let marker = root.path().join(".engram-project");
    let home = root.path().join("missing-home");
    let inspect = || inspect(&home, &marker, false);
    assert_eq!(
        inspect(),
        json!({"error":{"code":"project_selection_failed"}})
    );
    fs::write(&marker, "basis").unwrap();
    assert_eq!(
        report(
            &home,
            &marker,
            &["--json", "--session-id", &"s".repeat(65)],
            false
        ),
        json!({"error":{"code":"invalid_attribution"}})
    );
    assert_eq!(inspect(), json!({"error":{"code":"store_not_initialized"}}));
    let failure = run_basis(&home, &marker, &[]);
    assert_eq!(failure.status.code(), Some(1));
    assert_eq!(failure.stdout.as_slice(), b"");
    let diagnostic = std::str::from_utf8(&failure.stderr).unwrap();
    assert!(diagnostic.contains("store_not_initialized"));
    assert!(!diagnostic.contains("missing-home"));
    assert!(!home.exists());

    let db = project_database_path(&home, &ProjectId("basis".into()));
    fs::create_dir_all(&db).unwrap();
    assert_eq!(inspect(), json!({"error":{"code":"store_unavailable"}}));
}

// Compare the fixture without dumping its contents on assertion failure.
#[derive(PartialEq, Eq)]
struct StoreBytes {
    database: Vec<u8>,
    wal: Vec<u8>,
}

fn store_bytes(db: &Path) -> StoreBytes {
    // A closed store may have no WAL. An empty WAL has no frames.
    let wal = match fs::read(db.with_extension("db-wal")) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => panic!("cannot inspect fixture WAL: {error}"),
    };
    StoreBytes {
        database: fs::read(db).unwrap(),
        wal,
    }
}

#[test]
fn task_sync_basis_reports_both_receiver_heads_without_exchange() {
    let root = test_support::temp_home().unwrap();
    let marker = root.path().join(".engram-project");
    let home = root.path().join("home");
    let project = ProjectId("basis".into());
    fs::write(&marker, &project.0).unwrap();
    let db = project_database_path(&home, &project);
    fs::create_dir_all(db.parent().unwrap()).unwrap();
    let mut store = SqliteStore::open(&db).unwrap();
    let read = |options: &[&str], success| {
        let before = store_bytes(&db);
        let result = report(&home, &marker, options, success);
        assert!(before == store_bytes(&db), "basis changed stored bytes");
        result
    };
    let mut expected = json!({
        "project_id":"basis", "store_scope":"selected_local_store",
        "store_id":"unknown", "memory_participation":"unknown",
        "plain":{"status":"missing"}, "notes":{"status":"missing"}
    });
    assert_eq!(read(&["--json"], true), expected);

    let source = FolderSource {
        commit: "a".repeat(40),
        inventory_root: InventoryRoot::ZERO,
        task_count: 2,
        task_bytes: 512,
    };
    let mut head = FolderHead {
        project_id: project,
        profile: ExportProfile {
            include_notes: false,
            origin_machine: Some("private-alias".into()),
        },
        previous: None,
        reason: FolderHeadReason::Import,
        cut: ExportCut {
            position: 0,
            anchor: None,
        },
        decision_position: None,
        inventory_root: InventoryRoot::ZERO,
        task_count: 2,
        task_bytes: 512,
        source: Some(source.clone()),
        disk: FolderDisk::Committed {
            commit: source.commit.clone(),
        },
        pending: [(WorkId::new(), Some("private-fingerprint".into()))].into(),
        unexported: [WorkId::new(), WorkId::new()].into(),
        exported: BTreeMap::new(),
        rewritten: false,
    };
    // Establish that the newly committed head can only be read through WAL.
    let imported = {
        let before = store_bytes(&db);
        let id = store.record_task_sync_folder_head(&head).unwrap();
        let committed = store_bytes(&db);
        assert!(before.database.iter().eq(&committed.database));
        assert!(!committed.wal.is_empty() && before.wal != committed.wal);
        id
    };
    expected["plain"] = json!({
        "status":"recorded", "record_id":imported, "reason":"import",
        "last_import_commit":source.commit, "disk":{"state":"committed","comparison_commit":source.commit},
        "rewritten":false, "pending":1, "unexported":2, "exported":0, "written_files":0
    });
    assert_eq!(read(&["--json"], true), expected);

    // A divergent checkout cannot supply or override either recorded OID.
    let checkout = root.path().join(".engram-data/.engram");
    fs::create_dir_all(&checkout).unwrap();
    fs::write(checkout.join("project.json"), b"unrelated manifest").unwrap();
    fs::write(
        checkout.parent().unwrap().join(".git"),
        b"gitdir: elsewhere",
    )
    .unwrap();
    let mut notes = head.clone();
    notes.profile.include_notes = true;
    notes.reason = FolderHeadReason::Rebuild;
    notes.source = None;
    notes.disk = FolderDisk::Unbound;
    notes.rewritten = true;
    let unbound = store.record_task_sync_folder_head(&notes).unwrap();
    expected["notes"] = json!({
        "status":"recorded", "record_id":unbound, "reason":"rebuild",
        "last_import_commit":null, "disk":{"state":"unbound"},
        "rewritten":true, "pending":1, "unexported":2, "exported":0, "written_files":0
    });
    head.reason = FolderHeadReason::Export;
    head.previous = Some(imported);
    head.exported.insert(WorkId::new(), None);
    head.disk = FolderDisk::Written {
        from: source.clone(),
        files: head.exported.clone(),
    };
    let written = store.record_task_sync_folder_head(&head).unwrap();
    expected["plain"]["record_id"] = json!(written);
    expected["plain"]["reason"] = json!("export");
    expected["plain"]["disk"] = json!({"state":"written", "from":source.commit});
    expected["plain"]["exported"] = json!(1);
    expected["plain"]["written_files"] = json!(1);
    assert_eq!(read(&["--json"], true), expected);

    head.previous = Some(written);
    head.exported.clear();
    let comparison = "b".repeat(64);
    head.disk = FolderDisk::Committed {
        commit: comparison.clone(),
    };
    let confirmed = store.record_task_sync_folder_head(&head).unwrap();
    expected["plain"]["record_id"] = json!(confirmed);
    expected["plain"]["disk"] = json!({"state":"committed","comparison_commit":comparison});
    expected["plain"]["exported"] = json!(0);
    expected["plain"]["written_files"] = json!(0);
    assert_eq!(read(&["--json"], true), expected);

    // Exercise a cleanly closed receiver and the default rendering.
    drop(store);
    assert_eq!(read(&[], true), expected);
    let mut store = SqliteStore::open(&db).unwrap();

    notes.previous = Some(unbound);
    notes.disk = FolderDisk::Committed {
        commit: "not-an-oid".into(),
    };
    store.record_task_sync_folder_head(&notes).unwrap();
    expected["notes"] = json!({"status":"inconsistent"});
    assert_eq!(read(&["--json"], false), expected);
    assert_eq!(read(&[], false), expected);
}
