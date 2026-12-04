use super::*;
use serde_json::json;

#[test]
fn task_sync_export_requires_the_fixed_data_folder_even_when_other_parent_exists() {
    let fixture = Fixture::new();
    let source = fixture.store("source");
    fixture.add(&source, "shared task");
    let relative = Path::new("missing/.engram");
    for parent_exists in [false, true] {
        if parent_exists {
            fs::create_dir(fixture.root.join("missing")).unwrap();
        }
        for json in [false, true] {
            let output = fixture
                .raw_command_with(&source, "export", relative, json, &[])
                .current_dir(&fixture.root)
                .output()
                .unwrap();
            assert!(!output.status.success());
            assert_eq!(output.stdout, b"");
            assert!(stderr(&output).contains("dedicated data worktree"));
            assert!(!fixture.root.join(relative).exists());
        }
    }
    // The relative spelling is accepted, with the same commit-first rule.
    let export = || {
        fixture
            .raw_command_with(
                &source,
                "export",
                Path::new(".engram-data/.engram"),
                true,
                &[],
            )
            .current_dir(&fixture.root)
            .output()
            .unwrap()
    };
    let initial = export();
    assert!(initial.status.success(), "{}", stderr(&initial));
    let receipt: Value = serde_json::from_slice(&initial.stdout).unwrap();
    assert_eq!(receipt["route"], "bootstrap");
    let next = receipt["next"].as_array().unwrap();
    assert!(
        next.iter()
            .filter_map(Value::as_str)
            .any(|step| step.contains("`engram task-sync export DIRECTORY`"))
    );
    let blocked = refusal(&export());
    assert_eq!(
        blocked["error"]["code"],
        "task_sync_incremental_basis_unavailable"
    );
    assert_eq!(
        blocked["error"]["details"]["reason"],
        "commit the exported folder, then run `engram task-sync export` again, or rerun with `--rebuild` to replace the uncommitted export"
    );
    let data = fixture.root.join(".engram-data");
    data_worktree::git(
        &data,
        &["add", "--", ".engram/project.json", ".engram/tasks"],
    );
    data_worktree::git(
        &data,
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
    let repeated = export();
    assert!(repeated.status.success(), "{}", stderr(&repeated));
    let receipt: Value = serde_json::from_slice(&repeated.stdout).unwrap();
    assert_eq!(receipt["route"], "unchanged");
    assert_eq!(receipt["written"], 0);
}

#[test]
fn task_sync_json_oversized_note_keeps_byte_details_without_a_work_remedy() {
    use engram::task_sync::{
        SharedActor,
        notes::{SharedNote, SharedNoteKind},
        progress::ExportProfile,
    };
    let fixture = Fixture::new();
    let limit = 64 * 1024;
    let body = "Ω".repeat(limit / "Ω".len());
    // A self-consistent folder carrying a note at the limit.
    let mut folder = directory::read_folder(&fixture.candidate("plain")).unwrap();
    folder.profile = ExportProfile {
        include_notes: true,
        origin_machine: Some("machine-A".into()),
    };
    folder.tree.project.notes_included = true;
    folder.tree.tasks[0].notes = vec![SharedNote {
        id: engram::CanonicalObject::mint(&"shared note")
            .unwrap()
            .key()
            .clone(),
        kind: SharedNoteKind::Generic,
        body: body.clone(),
        author: SharedActor {
            actor_id: "writer".into(),
            actor_kind: "agent".into(),
        },
        recorded_at: "1970-01-01T00:00:01Z".parse().unwrap(),
        origin_machine: "machine-A".into(),
    }];
    let valid = fixture.root.join("valid-notes");
    directory::write_folder(&valid, &folder.tree, &folder.profile).unwrap();
    // The same folder with one byte too many in the note body.
    let candidate = fixture.root.join("notes");
    fs::create_dir_all(candidate.join("tasks")).unwrap();
    fs::copy(valid.join("project.json"), candidate.join("project.json")).unwrap();
    let task_name = format!("{}.json", folder.tree.tasks[0].id.0);
    let mut task: Value =
        serde_json::from_slice(&fs::read(valid.join("tasks").join(&task_name)).unwrap()).unwrap();
    task["notes"][0]["body"] = json!(format!("{body}x"));
    fs::write(
        candidate.join("tasks").join(&task_name),
        serde_json::to_vec(&task).unwrap(),
    )
    .unwrap();
    let target = fixture.store("target");
    let refused = refusal(&fixture.exchange_snapshot(&target, "import", &candidate, true));
    assert_eq!(refused["error"]["code"], "task_sync_invalid_graph");
    assert_eq!(
        refused["error"]["details"],
        json!({
            "bytes": limit + 1, "limit": limit,
            "reason": "note body exceeds the UTF-8 byte limit"
        })
    );
    assert_plain_text_kept(
        &fixture.exchange_snapshot(&target, "import", &candidate, false),
        &refused,
    );
    assert_imports_once(&fixture, &target, &valid);
}

/// The folder lands, and its exact repeat replays the same receipt.
fn assert_imports_once(fixture: &Fixture, target: &Path, folder: &Path) {
    let mut empty = directory::read_folder(folder).unwrap();
    empty.tree.tasks.clear();
    let saved = fixture.root.join("empty-basis");
    directory::write_folder(&saved, &empty.tree, &empty.profile).unwrap();
    let empty_basis = saved.join("project.json");
    let receipts = [0, 1].map(|_| {
        let output = fixture.import_with_basis(target, folder, &empty_basis, true);
        assert!(output.status.success(), "{}", stderr(&output));
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    });
    assert_eq!(receipts[0]["changed"], true);
    assert_eq!(receipts[1], receipts[0]);
}

#[test]
fn task_sync_json_file_refusal_omits_the_plain_reading_path_context() {
    let mut fixture = Fixture::new();
    fixture.marker = fixture.root.join(".").join(".engram-project");
    let candidate = fixture.candidate("candidate");
    let target = fixture.store("target");
    let path = candidate.join("project.json");
    let original = fs::read(&path).unwrap();
    fs::write(&path, vec![b' '; 1024 * 1024 + 1]).unwrap();
    let plain = fixture.exchange_snapshot(&target, "import", &candidate, false);
    let plain_stderr = stderr(&plain);
    assert!(!plain.status.success(), "{plain_stderr}");
    let data = engram::task_sync::data_worktree::DataWorktree::observe_project(
        &fixture.marker,
        &engram::ProjectId(PROJECT.into()),
        "engram-data",
    )
    .unwrap();
    let reading_path = data.checkout.join(".engram").join("project.json");
    let git_path = engram::task_sync::git::plain_path(&reading_path);
    assert!(
        std::iter::once(&reading_path)
            .chain(git_path.as_ref())
            .any(|spelling| plain_stderr.contains(&format!("reading {}", spelling.display()))),
        "{plain_stderr}"
    );
    let refused = refusal(&fixture.exchange_snapshot(&target, "import", &candidate, true));
    assert_eq!(refused["error"]["code"], "task_sync_destination_file_limit");
    assert_eq!(
        refused["error"]["details"],
        json!({
            "reason": "task candidate file must be an ordinary bounded file"
        })
    );
    assert_eq!(
        refused["error"]["message"],
        "local work input is invalid: task candidate file must be an ordinary bounded file"
    );
    // Compare JSON with JSON so Windows backslash escaping cannot hide a path.
    let refusal_json = refused.to_string();
    for spelling in std::iter::once(&reading_path).chain(git_path.as_ref()) {
        let encoded_path = serde_json::to_string(&spelling.to_string_lossy()).unwrap();
        assert!(
            !refusal_json.contains(&encoded_path[1..encoded_path.len() - 1]),
            "{refused}"
        );
    }
    assert!(refused["error"].get("path").is_none());
    assert_plain_text_kept(&plain, &refused);
    fs::write(&path, original).unwrap();
    assert!(
        fixture
            .exchange_snapshot(&target, "import", &candidate, true)
            .status
            .success()
    );
}

#[cfg(windows)]
#[tokio::test]
async fn task_sync_real_locked_store_failure_keeps_its_generic_storage_code() {
    let fixture = Fixture::new();
    let candidate = fixture.candidate("candidate");
    let target = fixture.store("target");
    let database = engram::project_database_path(&target, &engram::ProjectId(PROJECT.into()));
    let connection = rusqlite::Connection::open(&database).unwrap();
    connection.execute_batch("BEGIN IMMEDIATE").unwrap();
    // The acquired transaction is the synchronization point. It stays owned
    // across the real CLI call; no sleep guesses when another process is ready.
    let mut command = tokio::process::Command::from(
        fixture.staged_snapshot_command(&target, "import", &candidate, true),
    );
    command.env("ENGRAM_TEST_LOCK_WAIT_MS", "100");
    command.kill_on_drop(true);
    // Retained limit: the CLI really waits out its one-minute busy wait first,
    // so this hang guard sits a further minute above it.
    let output = tokio::time::timeout(engram::operation_time::MINIMUM * 2, command.output())
        .await
        .expect("task-sync import must finish within its bounded SQLite wait and CLI watchdog")
        .unwrap();
    let refused = refusal(&output);
    assert_eq!(refused["error"]["code"], "engram_store_error");
    let sqlite_code = refused["error"]["details"]["sqlite_primary_code"].as_i64();
    let message = refused["error"]["message"].as_str().unwrap();
    assert!(
        sqlite_code == Some(i64::from(rusqlite::ffi::SQLITE_BUSY))
            || sqlite_code == Some(i64::from(rusqlite::ffi::SQLITE_LOCKED))
            || message.contains("database is locked"),
        "expected a SQLite busy/locked failure: {refused}"
    );
    assert!(
        !refused["error"]["code"]
            .as_str()
            .unwrap()
            .starts_with("task_sync_")
    );
    assert!(refused["error"]["details"].get("remedy").is_none());
    connection.execute_batch("ROLLBACK").unwrap();
    assert_imports_once(&fixture, &target, &candidate);
}
