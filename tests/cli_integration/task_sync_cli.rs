use crate::test_support;

use crate::task_sync_opt_in;

use crate::data_worktree;

mod steps;

mod any_host;

mod basis;

mod memories;

mod incremental;

use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

use engram::{
    ProjectId, SqliteStore, project_database_path,
    task_sync::{directory, progress::ExportProfile},
};
use serde_json::Value;

fn refusal_json(output: &Output) -> Value {
    serde_json::from_slice(&output.stderr).unwrap_or_else(|error| {
        let head = &output.stderr[..output.stderr.len().min(2048)];
        let tail = &output.stderr[output.stderr.len().saturating_sub(2048)..];
        panic!(
            "expected one JSON refusal: {error}; exit={}; stdout_bytes={}; stderr_bytes={}; stderr_head={:?}; stderr_tail={:?}",
            output.status,
            output.stdout.len(),
            output.stderr.len(),
            String::from_utf8_lossy(head),
            String::from_utf8_lossy(tail),
        )
    })
}

#[track_caller]
fn assert_export_commit_first(output: &Output) {
    assert!(!output.status.success());
    let refusal = refusal_json(output);
    assert_eq!(
        refusal["error"]["code"],
        "task_sync_incremental_basis_unavailable"
    );
    assert_eq!(
        refusal["error"]["details"]["reason"],
        "commit the exported folder, then run `engram task-sync export DIRECTORY` again, or rerun with `--rebuild` to replace the uncommitted export"
    );
}

#[derive(Debug, PartialEq, Eq)]
struct CodeSourceSnapshot {
    #[cfg(debug_assertions)]
    source_id: engram::source::SourceId,
    #[cfg(not(debug_assertions))]
    git_state: (Vec<u8>, Vec<u8>, Vec<u8>),
}

fn source_identity(root: &Path) -> CodeSourceSnapshot {
    #[cfg(debug_assertions)]
    {
        let started = std::time::Instant::now();
        let observation = engram::source::inspect_for_test(root);
        if started.elapsed() >= engram::operation_time::WARN_AFTER {
            eprintln!(
                "test source observation: elapsed_ms={}; status={:?}",
                started.elapsed().as_millis(),
                observation.status,
            );
        }
        let source_id = observation.source_id.unwrap_or_else(|| {
            panic!(
                "source observation failed: status={:?}; refusal={:?}",
                observation.status, observation.refusal,
            )
        });
        CodeSourceSnapshot { source_id }
    }
    #[cfg(not(debug_assertions))]
    {
        CodeSourceSnapshot {
            git_state: (
                data_worktree::git(root, &["rev-parse", "--verify", "HEAD"]),
                data_worktree::git(root, &["rev-parse", "--verify", "HEAD^{tree}"]),
                data_worktree::git(
                    root,
                    &["status", "--porcelain=v2", "-z", "--untracked-files=all"],
                ),
            ),
        }
    }
}

fn command(home: &Path, marker: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_engram"));
    command
        // Single-request task-sync CLI invocations need no CPU-sized idle Tokio pool.
        .env("TOKIO_WORKER_THREADS", "1")
        .arg("--home")
        .arg(home)
        .arg("--project-file")
        .arg(marker)
        .env("ENGRAM_TEST_DISABLE_SOURCE_DEADLINE", "1")
        .env_remove("ENGRAM_ACTOR_CONTEXT");
    command
}

fn sync_output(home: &Path, marker: &Path, operation: &str, path: &Path, extra: &[&str]) -> Output {
    let mut command = command(home, marker);
    command
        .env(
            "ENGRAM_ACTOR_CONTEXT",
            "injected task-sync operator context",
        )
        .args([
            "task-sync",
            "--actor-id",
            "operator",
            "--session-id",
            "sync-operator",
            operation,
        ])
        .arg(path)
        .args(extra);
    let started = std::time::Instant::now();
    let output = command.output().unwrap();
    if started.elapsed() >= engram::operation_time::WARN_AFTER {
        eprintln!(
            "test task-sync {operation}: elapsed_ms={}; exit={}; stdout_bytes={}; stderr_bytes={}",
            started.elapsed().as_millis(),
            output.status,
            output.stdout.len(),
            output.stderr.len(),
        );
    }
    output
}

/// One exchange through a retained whole-folder snapshot. Snapshots are
/// copied in and out of the data folder rather than committed and merged, so
/// these exchanges take the complete route, `--rebuild`, on purpose; the
/// committed incremental route has its own tests.
fn snapshot_output(
    home: &Path,
    marker: &Path,
    operation: &str,
    snapshot: &Path,
    extra: &[&str],
) -> Output {
    match operation {
        "export" => data_worktree::clear(marker),
        "import" => data_worktree::stage_snapshot(marker, snapshot),
        _ => panic!("unsupported snapshot operation"),
    }
    let mut extra = extra.to_vec();
    if !extra.contains(&"--empty-basis") {
        extra.push("--rebuild");
    }
    let output = sync_output(
        home,
        marker,
        operation,
        &data_worktree::folder(marker),
        &extra,
    );
    if operation == "export" && output.status.success() {
        data_worktree::retain_snapshot(marker, snapshot);
    }
    output
}

fn exchange_snapshot(
    home: &Path,
    marker: &Path,
    operation: &str,
    path: &Path,
    extra: &[&str],
) -> Value {
    let output = snapshot_output(home, marker, operation, path, extra);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn basis(folder: &Path) -> String {
    folder.join("project.json").to_str().unwrap().to_owned()
}

fn feed_rows(database: &Path, planning: bool) -> i64 {
    let connection = rusqlite::Connection::open(database).unwrap();
    let operator = if planning { "=" } else { "!=" };
    connection
        .query_row(
            &format!(
                "SELECT count(*) FROM work_feed_entries
                 WHERE object_kind {operator} 'task_sync_import_planning'"
            ),
            [],
            |row| row.get(0),
        )
        .unwrap()
}

fn receipts(database: &Path) -> i64 {
    rusqlite::Connection::open(database)
        .unwrap()
        .query_row("SELECT count(*) FROM work_operation_results", [], |row| {
            row.get(0)
        })
        .unwrap()
}

#[test]
fn task_sync_cli_round_trips_a_git_folder_without_creating_runtime_state() {
    let fixture = test_support::temp_home().unwrap();
    let marker = fixture.path().join(".engram-project");
    fs::write(&marker, "task-sync-cli\n").unwrap();
    data_worktree::initialize(&marker);
    let project = ProjectId("task-sync-cli".into());
    let source = fixture.path().join("source-home");
    let target = fixture.path().join("target-home");
    // SqliteStore::open below checks the store against the host default, so
    // initialize with that policy rather than guessing it per platform.
    let host_policy = if engram::HostPathPolicy::host_default().case_fold_paths {
        "case_fold"
    } else {
        "case_sensitive"
    };
    for home in [&source, &target] {
        task_sync_opt_in::enable(home, &project.0);
        let output = command(home, &marker)
            .args(["--host-path-policy", host_policy, "init"])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let output = command(&source, &marker)
        .args([
            "work",
            "--actor-id",
            "author",
            "--session-id",
            "author-session",
            "add",
            "shared task",
            "--note",
            "Shared progress",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    // A source with no exchange history exports its whole planning.
    let output = command(&source, &marker)
        .current_dir(fixture.path())
        .args([
            "task-sync",
            "--actor-id",
            "operator",
            "--session-id",
            "sync-operator",
            "export",
            ".engram-data/.engram",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stderr).contains("development no-op"));
    assert!(!fixture.path().join(".engram").exists());
    let path = fixture.path().join("candidate");
    data_worktree::retain_snapshot(&marker, &path);
    let original = directory::read_folder(&path).unwrap();
    assert_eq!(original.tree.tasks.len(), 1);
    assert_eq!(
        directory::read_folder_basis(&path.join("project.json"))
            .unwrap()
            .export_basis,
        Some(original.export_basis)
    );
    let empty = fixture.path().join("empty-own-basis");
    directory::write_folder(
        &empty,
        &engram::task_sync::TaskTree {
            project: original.tree.project.clone(),
            tasks: Vec::new(),
        },
        &original.profile,
    )
    .unwrap();
    let empty_basis = basis(&empty);

    // A dry run performs the import and leaves nothing behind.
    let database = project_database_path(&target, &project);
    let no_receipts = receipts(&database);
    let dry = exchange_snapshot(
        &target,
        &marker,
        "import",
        &path,
        &["--basis", &empty_basis, "--dry-run"],
    );
    assert_eq!(
        (&dry["dry_run"], &dry["changed"]),
        (&Value::Bool(true), &Value::Bool(true))
    );
    let store = SqliteStore::open(&database).unwrap();
    assert_eq!(
        store
            .export_task_sync_folder(
                &project,
                &ExportProfile {
                    include_notes: false,
                    origin_machine: None,
                },
            )
            .unwrap()
            .tree
            .tasks,
        []
    );
    drop(store);
    assert_eq!(feed_rows(&database, true), 0);
    assert_eq!(receipts(&database), no_receipts);

    let first = exchange_snapshot(
        &target,
        &marker,
        "import",
        &path,
        &["--basis", &empty_basis],
    );
    assert_eq!(
        (&first["dry_run"], &first["changed"]),
        (&Value::Bool(false), &Value::Bool(true))
    );
    // The exact repeat replays its first receipt and records nothing more;
    // a dry run of it predicts that replay.
    assert_eq!(
        exchange_snapshot(
            &target,
            &marker,
            "import",
            &path,
            &["--basis", &empty_basis]
        ),
        first
    );
    let committed = receipts(&database);
    let mut predicted = first.clone();
    predicted["dry_run"] = Value::Bool(true);
    assert_eq!(
        exchange_snapshot(
            &target,
            &marker,
            "import",
            &path,
            &["--basis", &empty_basis, "--dry-run"]
        ),
        predicted
    );
    assert_eq!(feed_rows(&database, true), 1);
    assert_eq!(receipts(&database), committed);

    let exported = fixture.path().join("reexport");
    let receipt = exchange_snapshot(&target, &marker, "export", &exported, &["--json"]);
    let reexport = directory::read_folder(&exported).unwrap();
    assert_eq!(
        reexport.tree.documents().unwrap(),
        original.tree.documents().unwrap()
    );
    assert_eq!(receipt["export_basis"], reexport.export_basis.as_str());
    // Against this host's own basis an unchanged folder changes nothing; a dry
    // run on the enrolled store says so first and writes nothing.
    let dry = exchange_snapshot(
        &target,
        &marker,
        "import",
        &path,
        &["--basis", &basis(&exported), "--dry-run"],
    );
    assert_eq!(
        (&dry["dry_run"], &dry["changed"]),
        (&Value::Bool(true), &Value::Bool(false))
    );
    assert_eq!(feed_rows(&database, true), 1);
    assert_eq!(receipts(&database), committed);
    let unchanged = exchange_snapshot(
        &target,
        &marker,
        "import",
        &path,
        &["--basis", &basis(&exported)],
    );
    assert_eq!(unchanged["changed"], false);
    assert_eq!(feed_rows(&database, true), 1);

    let notes_path = fixture.path().join("with-notes");
    let output = command(&source, &marker)
        .args(["task-sync", "export"])
        .arg(&notes_path)
        .arg("--include-notes")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(!notes_path.exists());
    assert!(String::from_utf8_lossy(&output.stderr).contains("--origin-machine"));
    let output = snapshot_output(
        &source,
        &marker,
        "export",
        &notes_path,
        &["--include-notes", "--origin-machine", "host-A"],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let receipt: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(receipt["notes_included"], true);
    assert_eq!(receipt["omissions"]["counts"], serde_json::json!({}));
    let notes = directory::read_folder(&notes_path).unwrap();
    assert_eq!(notes.profile.origin_machine.as_deref(), Some("host-A"));
    assert_eq!(notes.tree.tasks[0].notes.len(), 1);
    assert_eq!(notes.tree.tasks[0].notes[0].body, "Shared progress");
    assert_eq!(notes.tree.tasks[0].notes[0].origin_machine, "host-A");
    assert!(
        !notes
            .tree
            .documents()
            .unwrap()
            .values()
            .any(|b| String::from_utf8_lossy(b).contains("omissions"))
    );
    let candidate_bytes =
        serde_json_canonicalizer::to_vec(&original.tree.documents().unwrap()).unwrap();
    eprintln!(
        "task-sync round-trip: tasks=1 kinds=task repeat_replayed=true directory_fingerprint={}",
        engram::ObjectId::from_canonical_bytes(&candidate_bytes)
    );
    let connection = rusqlite::Connection::open(&database).unwrap();
    let origin: Vec<u8> = connection
        .query_row(
            "SELECT canonical_json FROM objects WHERE object_kind = 'task_sync_import_origin'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let origin: Value = serde_json::from_slice(&origin).unwrap();
    let actor: engram::ActorContext = serde_json::from_value(origin["actor"].clone()).unwrap();
    assert_eq!(
        actor.attribution_context(),
        Some("injected task-sync operator context")
    );
    for table in ["work_session_state", "work_runs", "work_claims"] {
        let count: i64 = connection
            .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, 0, "import/export creates no {table}");
    }
    // The planning baseline is the only feed entry an import adds.
    assert_eq!(feed_rows(&database, false), 0);

    // The source may enrol its own unchanged task without replacing native
    // creation or execution history.
    let source_database = project_database_path(&source, &project);
    let source_before = SqliteStore::open(&source_database)
        .unwrap()
        .get_work_item(original.tree.tasks[0].id)
        .unwrap();
    let source_events = feed_rows(&source_database, false);
    let output = snapshot_output(
        &source,
        &marker,
        "import",
        &path,
        &["--basis", &basis(&path)],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let receipt: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(receipt["changed"], true);
    assert!(receipt.get("tasks").is_none());
    let source_store = SqliteStore::open(&source_database).unwrap();
    assert_eq!(
        source_store.get_work_item(source_before.work_id).unwrap(),
        source_before
    );
    assert_eq!(feed_rows(&source_database, false), source_events);
    assert!(source_store.verify_all().unwrap().is_healthy());
}

#[test]
fn task_sync_hosts_with_distinct_aliases_exchange_folders() {
    let fixture = test_support::temp_home().unwrap();
    let marker = fixture.path().join(".engram-project");
    fs::write(&marker, "task-sync-hosts\n").unwrap();
    data_worktree::initialize(&marker);
    let [origin, host_a, host_b] = ["origin", "host-a", "host-b"].map(|name| {
        let home = fixture.path().join(format!("{name}-home"));
        task_sync_opt_in::enable(&home, "task-sync-hosts");
        let output = command(&home, &marker).arg("init").output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        home
    });
    let output = command(&origin, &marker)
        .args([
            "work",
            "--actor-id",
            "author",
            "--session-id",
            "author-session",
            "add",
            "shared task",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let first = fixture.path().join("first");
    exchange_snapshot(&origin, &marker, "export", &first, &["--json"]);

    // Each host enrols, then exports under its own alias.
    let folder_a = fixture.path().join("folder-a");
    exchange_snapshot(&host_a, &marker, "import", &first, &["--empty-basis"]);
    exchange_snapshot(
        &host_a,
        &marker,
        "export",
        &folder_a,
        &["--origin-machine", "host-A"],
    );
    let folder_b = fixture.path().join("folder-b");
    let enrolled = exchange_snapshot(&host_b, &marker, "import", &folder_a, &["--empty-basis"]);
    assert_eq!(enrolled["changed"], true);
    let receipt = exchange_snapshot(
        &host_b,
        &marker,
        "export",
        &folder_b,
        &["--origin-machine", "host-B"],
    );
    assert_eq!(
        directory::read_folder(&folder_b)
            .unwrap()
            .profile
            .origin_machine
            .as_deref(),
        Some("host-B")
    );
    assert_eq!(
        receipt["export_basis"],
        directory::read_folder(&folder_b)
            .unwrap()
            .export_basis
            .as_str()
    );

    // Each host imports the other's folder against its own basis, though the
    // folder names the other host's alias.
    for (home, folder, own) in [
        (&host_a, &folder_b, &folder_a),
        (&host_b, &folder_a, &folder_b),
    ] {
        let result = exchange_snapshot(home, &marker, "import", folder, &["--basis", &basis(own)]);
        assert_eq!(result["changed"], false);
    }

    // A renames the shared task and exports again; B takes the rename from
    // that folder against its own basis. A second rename follows on top of
    // the first, on a store that S1's empty-graph import would now refuse as
    // holding native state.
    let task = directory::read_folder(&folder_b).unwrap().tree.tasks[0].id;
    let mut own = folder_b.clone();
    for (round, title) in ["Renamed on host A", "Renamed twice on host A"]
        .into_iter()
        .enumerate()
    {
        let output = command(&host_a, &marker)
            .args([
                "work",
                "--actor-id",
                "author",
                "--session-id",
                "author-session",
                "update",
                &task.0.to_string(),
                "--title",
                title,
            ])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let renamed = fixture.path().join(format!("folder-a-round-{round}"));
        exchange_snapshot(
            &host_a,
            &marker,
            "export",
            &renamed,
            &["--origin-machine", "host-A"],
        );
        let applied = exchange_snapshot(
            &host_b,
            &marker,
            "import",
            &renamed,
            &["--basis", &basis(&own)],
        );
        assert_eq!(applied["changed"], true, "{round}");
        own = fixture.path().join(format!("folder-b-round-{round}"));
        exchange_snapshot(
            &host_b,
            &marker,
            "export",
            &own,
            &["--origin-machine", "host-B"],
        );
        assert_eq!(
            directory::read_folder(&own).unwrap().tree.tasks[0].title,
            title
        );
    }
}

fn work(home: &Path, marker: &Path, args: &[&str]) -> Output {
    let output = command(home, marker)
        .args([
            "work",
            "--actor-id",
            "author",
            "--session-id",
            "author-session",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

#[test]
fn task_sync_enrolled_hosts_exchange_new_tasks_both_ways_with_notes_and_activity() {
    let fixture = test_support::temp_home().unwrap();
    let marker = fixture.path().join(".engram-project");
    fs::write(&marker, "task-sync-adds\n").unwrap();
    data_worktree::initialize(&marker);
    let [host_a, host_b] = ["host-a", "host-b"].map(|name| {
        let home = fixture.path().join(format!("{name}-home"));
        task_sync_opt_in::enable(&home, "task-sync-adds");
        let output = command(&home, &marker).arg("init").output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        home
    });
    let notes_a = ["--include-notes", "--origin-machine", "host-A"];
    let notes_b = ["--include-notes", "--origin-machine", "host-B"];

    // Both hosts enrol on an empty folder that shares notes.
    let empty = fixture.path().join("empty");
    exchange_snapshot(&host_a, &marker, "export", &empty, &notes_a);
    for home in [&host_a, &host_b] {
        let enrolled = exchange_snapshot(
            home,
            &marker,
            "import",
            &empty,
            &["--basis", &basis(&empty)],
        );
        assert_eq!(enrolled["changed"], true);
    }

    // A creates a task natively, claims it and records a shared note.
    work(&host_a, &marker, &["add", "native on A"]);
    let probe = fixture.path().join("probe-a");
    exchange_snapshot(&host_a, &marker, "export", &probe, &notes_a);
    let native = directory::read_folder(&probe).unwrap().tree.tasks[0].id;
    work(&host_a, &marker, &["claim", &native.0.to_string()]);
    work(&host_a, &marker, &["note", "Found the cause"]);
    let folder_a = fixture.path().join("folder-a");
    exchange_snapshot(&host_a, &marker, "export", &folder_a, &notes_a);
    let shared = directory::read_folder(&folder_a).unwrap().tree.tasks[0].clone();
    assert_eq!(shared.id, native);
    assert_eq!(shared.notes.len(), 1);
    assert!(!shared.activity.is_empty());

    // B adds it from A's folder, against its own basis.
    let own_b = fixture.path().join("own-b");
    exchange_snapshot(&host_b, &marker, "export", &own_b, &notes_b);
    let added = exchange_snapshot(
        &host_b,
        &marker,
        "import",
        &folder_a,
        &["--basis", &basis(&own_b)],
    );
    assert_eq!(added["changed"], true);

    // B creates its own task and exports both.
    work(&host_b, &marker, &["add", "native on B"]);
    let folder_b = fixture.path().join("folder-b");
    exchange_snapshot(&host_b, &marker, "export", &folder_b, &notes_b);
    let from_b = directory::read_folder(&folder_b).unwrap().tree;
    assert_eq!(
        from_b.tasks.iter().find(|task| task.id == native),
        Some(&shared)
    );
    let new_on_b = from_b
        .tasks
        .iter()
        .find(|task| task.id != native)
        .unwrap()
        .clone();

    // The return leg: A's own native task passes through unchanged, and B's
    // new task is restored on A.
    let returned = exchange_snapshot(
        &host_a,
        &marker,
        "import",
        &folder_b,
        &["--basis", &basis(&folder_a)],
    );
    assert_eq!(returned["changed"], true);
    let folder_a2 = fixture.path().join("folder-a-2");
    exchange_snapshot(&host_a, &marker, "export", &folder_a2, &notes_a);
    let on_a = directory::read_folder(&folder_a2).unwrap().tree;
    assert_eq!(
        on_a.tasks.iter().find(|task| task.id == native),
        Some(&shared)
    );
    assert_eq!(
        on_a.tasks.iter().find(|task| task.id == new_on_b.id),
        Some(&new_on_b)
    );
    let store = SqliteStore::open(project_database_path(
        &host_a,
        &ProjectId("task-sync-adds".into()),
    ))
    .unwrap();
    assert!(store.verify_all().unwrap().is_healthy());
    drop(store);

    // A still holds its live claim. The returned edit is held visibly for
    // that reason, independently of which host originally created the task.
    work(
        &host_b,
        &marker,
        &["update", &native.0.to_string(), "--title", "Renamed on B"],
    );
    let renamed = fixture.path().join("folder-b-2");
    exchange_snapshot(&host_b, &marker, "export", &renamed, &notes_b);
    let output = snapshot_output(
        &host_a,
        &marker,
        "import",
        &renamed,
        &["--basis", &basis(&folder_a2), "--json"],
    );
    assert_eq!(
        output.status.code(),
        Some(3),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    let held = result["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|task| task["task"] == native.0.to_string())
        .unwrap();
    assert_eq!(held["status"], "held");
    assert_eq!(held["reason"], "active_run");
    let store = SqliteStore::open(project_database_path(
        &host_a,
        &ProjectId("task-sync-adds".into()),
    ))
    .unwrap();
    assert_eq!(store.get_work_item(native).unwrap().title, "native on A");
}

#[test]
fn task_sync_import_accepts_at_most_one_destination_basis() {
    let fixture = test_support::temp_home().unwrap();
    let marker = fixture.path().join(".engram-project");
    fs::write(&marker, "task-sync-cli\n").unwrap();
    let home = fixture.path().join("home");
    let folder = fixture.path().join("folder");
    let output = sync_output(
        &home,
        &marker,
        "import",
        &folder,
        &["--empty-basis", "--basis", "project.json"],
    );
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("--basis"), "{stderr}");
    assert!(!home.exists(), "a usage error opens no store");
}

#[test]
fn task_sync_cli_uses_only_data_worktree_and_keeps_code_source_unchanged() {
    let fixture = test_support::temp_home().unwrap();
    let marker = fixture.path().join(".engram-project");
    fs::write(&marker, "data-folder-cli\n").unwrap();
    let folder = data_worktree::initialize(&marker);
    let [source, target] = ["source", "target"].map(|name| {
        let home = fixture.path().join(name);
        task_sync_opt_in::enable(&home, "data-folder-cli");
        let initialized = command(&home, &marker).arg("init").output().unwrap();
        assert!(initialized.status.success());
        home
    });
    work(&source, &marker, &["add", "Shared planning"]);
    let before = source_identity(fixture.path());
    let code_index = fs::read(fixture.path().join(".git/index")).unwrap();
    let data = folder.parent().unwrap();
    let data_branch = data_worktree::git(data, &["symbolic-ref", "HEAD"]);
    fs::create_dir(&folder).unwrap();
    // Commit the data folder policy before producing the exact export.
    fs::write(folder.join(".gitignore"), "*.pending\n").unwrap();
    fs::write(folder.join(".gitattributes"), "*.json text eol=lf\n").unwrap();
    data_worktree::git(data, &["add", "--", ".engram"]);
    data_worktree::git(
        data,
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "-m",
            "Configure the data folder",
        ],
    );
    let exported = sync_output(&source, &marker, "export", &folder, &["--json"]);
    assert!(
        exported.status.success(),
        "{}",
        String::from_utf8_lossy(&exported.stderr)
    );
    let project_bytes = fs::read(folder.join("project.json")).unwrap();
    let first: Value = serde_json::from_slice(&exported.stdout).unwrap();
    assert_eq!(first["route"], "bootstrap");
    let uncommitted = sync_output(&source, &marker, "export", &folder, &["--json"]);
    assert_export_commit_first(&uncommitted);
    data_worktree::git(
        data,
        &["add", "--", ".engram/project.json", ".engram/tasks"],
    );
    data_worktree::git(
        data,
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "-m",
            "Publish shared planning",
        ],
    );
    let repeat = sync_output(&source, &marker, "export", &folder, &["--json"]);
    assert!(
        repeat.status.success(),
        "{}",
        String::from_utf8_lossy(&repeat.stderr)
    );
    let repeat: Value = serde_json::from_slice(&repeat.stdout).unwrap();
    assert_eq!(
        (&repeat["route"], &repeat["written"], &repeat["removed"]),
        (&Value::from("unchanged"), &Value::from(0), &Value::from(0))
    );
    assert_eq!(repeat["inventory_root"], first["inventory_root"]);
    assert_eq!(
        fs::read(folder.join("project.json")).unwrap(),
        project_bytes
    );
    assert_eq!(fs::read(folder.join(".gitignore")).unwrap(), b"*.pending\n");
    assert_eq!(
        fs::read(folder.join(".gitattributes")).unwrap(),
        b"*.json text eol=lf\n"
    );
    for extra in [&["--empty-basis", "--dry-run"][..], &["--empty-basis"][..]] {
        let imported = sync_output(&target, &marker, "import", &folder, extra);
        assert!(
            imported.status.success(),
            "{}",
            String::from_utf8_lossy(&imported.stderr)
        );
        let receipt: Value = serde_json::from_slice(&imported.stdout).unwrap();
        assert_eq!(receipt["changed"], true);
    }
    assert!(!fixture.path().join(".engram").exists());
    assert_eq!(
        fs::read(fixture.path().join(".git/index")).unwrap(),
        code_index
    );
    assert_eq!(
        data_worktree::git(data, &["symbolic-ref", "HEAD"]),
        data_branch
    );
    assert_eq!(
        source_identity(fixture.path()),
        before,
        "data export/import must preserve the complete code source identity"
    );
}

#[test]
fn task_sync_cli_refuses_other_directories_before_opening_store_or_reading_basis() {
    let fixture = test_support::temp_home().unwrap();
    let marker = fixture.path().join(".engram-project");
    fs::write(&marker, "confined-folder-cli\n").unwrap();
    let folder = data_worktree::initialize(&marker);
    let home = fixture.path().join("home");
    task_sync_opt_in::enable(&home, "confined-folder-cli");
    let before = source_identity(fixture.path());
    for path in [
        fixture.path().join(".engram"),
        fixture.path().join("candidate"),
        folder.parent().unwrap().join("nested/.engram"),
        folder.join("../.engram"),
    ] {
        for operation in ["export", "import"] {
            let extra = if operation == "import" {
                &["--basis", "missing-project.json"][..]
            } else {
                &[]
            };
            let refused = sync_output(&home, &marker, operation, &path, extra);
            assert!(!refused.status.success());
            assert!(
                String::from_utf8_lossy(&refused.stderr).contains("dedicated data worktree"),
                "{}",
                String::from_utf8_lossy(&refused.stderr)
            );
        }
    }
    let wrong_branch = sync_output(&home, &marker, "export", &folder, &["--branch", "code"]);
    assert!(!wrong_branch.status.success());
    assert!(String::from_utf8_lossy(&wrong_branch.stderr).contains("selected branch changed"));
    assert!(!folder.exists());
    assert!(!fixture.path().join(".engram").exists());
    task_sync_opt_in::assert_no_database(&home);
    assert_eq!(source_identity(fixture.path()), before);
}

#[cfg(unix)]
#[test]
fn task_sync_cli_refuses_linked_data_folder_without_reading_its_target() {
    let fixture = test_support::temp_home().unwrap();
    let marker = fixture.path().join(".engram-project");
    fs::write(&marker, "linked-folder-cli\n").unwrap();
    let folder = data_worktree::initialize(&marker);
    let unrelated = fixture.path().join("unrelated");
    fs::create_dir(&unrelated).unwrap();
    fs::write(unrelated.join("sentinel"), "untouched").unwrap();
    std::os::unix::fs::symlink(&unrelated, &folder).unwrap();
    let home = fixture.path().join("home");
    task_sync_opt_in::enable(&home, "linked-folder-cli");
    for operation in ["export", "import"] {
        let extra = if operation == "import" {
            &["--empty-basis"][..]
        } else {
            &[]
        };
        assert!(
            !sync_output(&home, &marker, operation, &folder, extra)
                .status
                .success()
        );
    }
    assert_eq!(fs::read(unrelated.join("sentinel")).unwrap(), b"untouched");
    assert_eq!(fs::read_dir(unrelated).unwrap().count(), 1);
    task_sync_opt_in::assert_no_database(&home);
}
