use super::*;
use engram::task_sync::data_worktree::DataWorktree;
use std::collections::BTreeMap;

#[track_caller]
fn success(output: Output) -> Output {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn setup() -> (
    test_support::TempHome,
    std::path::PathBuf,
    std::path::PathBuf,
) {
    let owned = test_support::temp_home().unwrap();
    let marker = owned.path().join(".engram-project");
    fs::write(&marker, "memory-cli-fixture\n").unwrap();
    data_worktree::initialize(&marker);
    let home = owned.path().join("store-home");
    task_sync_opt_in::enable(&home, "memory-cli-fixture");
    let db = project_database_path(&home, &ProjectId("memory-cli-fixture".into()));
    fs::create_dir_all(db.parent().unwrap()).unwrap();
    drop(SqliteStore::open(&db).unwrap());
    (owned, marker, home)
}

fn work(home: &Path, marker: &Path, args: &[&str]) {
    let project_id = fs::read_to_string(marker).unwrap().trim().to_owned();
    let verbs = engram::verbs::AgentVerbs::new(
        project_database_path(home, &ProjectId(project_id.clone())),
        ProjectId(project_id),
        "memory-fixture".into(),
        engram::SessionId("memory-session".into()),
        None,
    );
    let now = chrono::Utc::now();
    match args {
        ["add", title] => {
            verbs
                .add(
                    engram::verbs::AddInput {
                        title: (*title).into(),
                        ..engram::verbs::AddInput::default()
                    },
                    now,
                )
                .unwrap();
            return;
        }
        ["remember", text, "--key", key] => {
            verbs
                .remember(
                    engram::verbs::RememberInput {
                        text: (*text).into(),
                        key: Some((*key).into()),
                        revise: false,
                        expected_revision: None,
                        retires_with: None,
                        clear_retires_with: false,
                        append: false,
                        section: None,
                    },
                    now,
                )
                .unwrap();
            return;
        }
        ["remember", text, "--key", key, "--revise"] => {
            verbs
                .remember(
                    engram::verbs::RememberInput {
                        text: (*text).into(),
                        key: Some((*key).into()),
                        revise: true,
                        expected_revision: None,
                        retires_with: None,
                        clear_retires_with: false,
                        append: false,
                        section: None,
                    },
                    now,
                )
                .unwrap();
            return;
        }
        ["forget", key] => {
            verbs
                .forget(engram::verbs::ForgetInput { key: (*key).into() }, now)
                .unwrap();
            return;
        }
        _ => {}
    }
    success(
        command(home, marker)
            .args([
                "work",
                "--actor-id",
                "memory-fixture",
                "--session-id",
                "memory-session",
            ])
            .args(args)
            .output()
            .unwrap(),
    );
}

fn git(root: &Path, args: &[&str]) {
    success(
        Command::new("git")
            .arg("-C")
            .arg(root)
            .args([
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
            ])
            .args(args)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", root.join("absent-config"))
            .output()
            .unwrap(),
    );
}

fn copy_tree(source: &Path, target: &Path) {
    fs::create_dir(target).unwrap();
    for entry in fs::read_dir(source).unwrap() {
        let entry = entry.unwrap();
        let kind = entry.file_type().unwrap();
        assert!(!kind.is_symlink());
        if kind.is_dir() {
            copy_tree(&entry.path(), &target.join(entry.file_name()));
        } else {
            fs::copy(entry.path(), target.join(entry.file_name())).unwrap();
        }
    }
}

fn combined_folder_head(home: &Path) -> engram::ObjectId {
    let project = ProjectId("memory-cli-fixture".into());
    let profile = ExportProfile {
        include_notes: false,
        origin_machine: None,
    };
    SqliteStore::open(project_database_path(home, &project))
        .unwrap()
        .task_sync_folder_head(&project, &profile)
        .unwrap()
        .unwrap()
        .0
}

fn files(root: &Path) -> std::collections::BTreeMap<std::path::PathBuf, Vec<u8>> {
    fn collect(
        root: &Path,
        directory: &Path,
        result: &mut std::collections::BTreeMap<std::path::PathBuf, Vec<u8>>,
    ) {
        for entry in fs::read_dir(directory).unwrap() {
            let entry = entry.unwrap();
            assert!(!entry.file_type().unwrap().is_symlink());
            if entry.file_type().unwrap().is_dir() {
                collect(root, &entry.path(), result);
            } else {
                result.insert(
                    entry.path().strip_prefix(root).unwrap().to_owned(),
                    fs::read(entry.path()).unwrap(),
                );
            }
        }
    }
    let mut result = BTreeMap::default();
    collect(root, root, &mut result);
    result
}

/// How many Git processes one `--include-memories` export starts, read from
/// Git's own trace, once `keys` memory keys are committed and one of them has
/// a new revision since.
fn export_git_starts(keys: usize) -> usize {
    let (owned, marker, home) = setup();
    for n in 0..keys {
        let key = format!("rule-{n}");
        work(
            &home,
            &marker,
            &["remember", &format!("rule {n}"), "--key", &key],
        );
    }
    let folder = data_worktree::folder(&marker);
    let data = folder.parent().unwrap();
    let export = ["--include-memories", "--json"];
    success(sync_output(&home, &marker, "export", &folder, &export));
    git(data, &["add", ".engram"]);
    git(data, &["commit", "-m", "Record the memory keys"]);
    work(
        &home,
        &marker,
        &["remember", "rule 0 revised", "--key", "rule-0", "--revise"],
    );
    let trace = owned.path().join("export-git-trace.json");
    success(
        command(&home, &marker)
            .env("GIT_TRACE2_EVENT", &trace)
            .args([
                "task-sync",
                "--actor-id",
                "operator",
                "--session-id",
                "sync-operator",
                "export",
            ])
            .arg(&folder)
            .args(export)
            .output()
            .unwrap(),
    );
    let starts = fs::read_to_string(&trace)
        .unwrap()
        .lines()
        .filter(|line| line.contains(r#""event":"start""#))
        .count();
    assert!(starts > 0, "Git's trace recorded no process start");
    starts
}

#[test]
fn memory_sync_cli_export_starts_as_many_git_processes_for_many_keys_as_for_two() {
    let few = export_git_starts(2);
    let many = export_git_starts(10);
    assert_eq!(
        many, few,
        "an export over 10 committed memory keys started {many} Git processes, over 2 keys {few}"
    );
}

#[test]
#[allow(
    clippy::too_many_lines,
    reason = "one two-store history exercises selection and ordinary retries on the same commits"
)]
fn selected_import_keeps_pending_memory_retirement_for_ordinary_import() {
    let (owned, marker, author) = setup();
    let receiver = owned.path().join("peer-home");
    let project = ProjectId("memory-cli-fixture".into());
    task_sync_opt_in::enable(&receiver, &project.0);
    success(command(&receiver, &marker).arg("init").output().unwrap());
    let folder = data_worktree::folder(&marker);
    let data = folder.parent().unwrap();
    let ordinary = ["--include-memories", "--json"];
    let export_args = |machine| {
        [
            "--include-memories",
            "--include-notes",
            "--origin-machine",
            machine,
            "--json",
        ]
    };
    let run = |args: &[&str]| sync_output(&receiver, &marker, "import", &folder, args);
    let export = |message| {
        let args = export_args("publisher");
        success(sync_output(&author, &marker, "export", &folder, &args));
        git(data, &["add", "-A", "--", ".engram"]);
        git(data, &["commit", "-m", message]);
        success(sync_output(&author, &marker, "export", &folder, &args));
    };
    let store = || SqliteStore::open(project_database_path(&receiver, &project)).unwrap();
    let folder_head = || {
        store()
            .task_sync_folder_head(
                &project,
                &ExportProfile {
                    include_notes: true,
                    origin_machine: None,
                },
            )
            .unwrap()
            .unwrap()
    };
    let session = engram::SessionId("memory-session".into());
    let actor = engram::ActorContext {
        actor_id: "memory-fixture".into(),
        actor_kind: "agent".into(),
        assurance: engram::domain::AssuranceLevel::Asserted,
        run_id: None,
        session_id: Some(session.clone()),
        source_tool: None,
        source_skill: None,
        provenance_chain: Vec::new(),
        reason: "Read the receiver's memory state".into(),
    };
    let memory_history = || store().project_memory_full(&project, &session, &actor, "rule", None);
    let document = |title| {
        let observed =
            DataWorktree::observe(marker.parent().unwrap(), data, "engram-data").unwrap();
        directory::read_resolved_data_folder_with_memories(&observed)
            .unwrap()
            .tree
            .tasks
            .into_iter()
            .find(|task| task.title == title)
            .unwrap()
    };

    work(&author, &marker, &["add", "Already shared"]);
    let created = super::work(&author, &marker, &["add", "Task to revise", "--json"]);
    let created: Value = serde_json::from_slice(&created.stdout).unwrap();
    let original_ref = created["work"]["short_ref"].as_str().unwrap();
    work(&author, &marker, &["claim", original_ref]);
    work(
        &author,
        &marker,
        &[
            "update",
            original_ref,
            "--release",
            "--reason",
            "Publisher activity recorded",
        ],
    );
    work(
        &author,
        &marker,
        &["remember", "Still needed here", "--key", "rule"],
    );
    export("Enroll both stores");
    let local = document("Already shared").id;
    let enrolled = document("Task to revise");
    assert!(!enrolled.activity.is_empty());
    let revised = enrolled.id;
    let revised_arg = revised.0.to_string();
    let local_arg = local.0.to_string();
    let cold = refusal_json(&run(&["--task", &local_arg, "--json"]));
    assert!(
        cold.to_string().contains("confirmed folder basis"),
        "{cold}"
    );
    assert!(store().get_work_item(local).is_err());
    success(run(&["--empty-basis", "--include-memories", "--json"]));
    work(
        &receiver,
        &marker,
        &[
            "update",
            &local.0.to_string(),
            "--title",
            "Unpublished local edit",
        ],
    );
    let memory = memory_history().unwrap();
    assert_eq!(memory.body, "Still needed here");
    let assert_memory_preserved = || {
        let held = memory_history().unwrap();
        assert_eq!(held.current_revision, memory.current_revision);
        assert_eq!(held.body, memory.body);
    };
    let (base, ordinary_head) = folder_head();

    let parent = super::work(&author, &marker, &["add", "Selected parent", "--json"]);
    let added: Value = serde_json::from_slice(&parent.stdout).unwrap();
    let parent_ref = added["work"]["short_ref"].as_str().unwrap();
    work(
        &author,
        &marker,
        &["add", "Selected child", "--under", parent_ref],
    );
    work(
        &author,
        &marker,
        &["add", "Child of edited parent", "--under", &local_arg],
    );
    work(
        &author,
        &marker,
        &["update", &revised_arg, "--title", "Revised on the branch"],
    );
    work(&author, &marker, &["add", "Removed in successor"]);
    work(&author, &marker, &["add", "Omitted task"]);
    work(&author, &marker, &["forget", "rule"]);
    export("Publish selected tasks, an omitted task and a memory retirement");

    let parent = document("Selected parent").id;
    let child = document("Selected child").id;
    let omitted = document("Omitted task").id;
    let linked = document("Child of edited parent").id;
    let removed = document("Removed in successor").id;
    let removed_arg = removed.0.to_string();
    let parent_arg = parent.0.to_string();
    let child_arg = child.0.to_string();
    let selected = [
        "--branch",
        "selection",
        "--task",
        parent_arg.as_str(),
        "--task",
        child_arg.as_str(),
        "--task",
        revised_arg.as_str(),
        "--task",
        removed_arg.as_str(),
        "--json",
    ];
    let refusal = refusal_json(&run(&["--task", &child_arg, "--json"]));
    let reason = refusal["error"]["details"]["reason"].as_str().unwrap();
    assert!(
        reason.contains("unresolved parent") && reason.contains(&parent_arg),
        "{refusal}"
    );
    assert_eq!(folder_head().0, base);
    assert!(store().get_work_item(child).is_err());
    assert_memory_preserved();
    let bypass = refusal_json(&run(&[
        "--task",
        &linked.0.to_string(),
        "--task",
        &local_arg,
        "--json",
    ]));
    let reason = bypass["error"]["details"]["reason"].as_str().unwrap();
    assert!(
        reason.contains("different local planning") && reason.contains(&local_arg),
        "{bypass}"
    );
    assert!(store().get_work_item(linked).is_err());

    // The ordinary branch will remove a task shared by both siblings.
    git(data, &["switch", "-c", "selection"]);
    git(
        data,
        &["commit", "--allow-empty", "-m", "Preview shared tasks"],
    );
    let unrelated_memory = folder.join("memories").join("unrelated-working-file");
    fs::write(&unrelated_memory, b"outside the committed selection").unwrap();
    let receipt: Value = serde_json::from_slice(&success(run(&selected)).stdout).unwrap();
    fs::remove_file(unrelated_memory).unwrap();
    assert_eq!(receipt["route"], "selected");
    assert_eq!(receipt["changed"], true);
    let (selected_head, selected_basis) = folder_head();
    assert_eq!(selected_basis.import_basis(), ordinary_head.import_basis());
    assert_eq!(selected_basis.cut, ordinary_head.cut);
    let before_retry = store().get_work_item(child).unwrap();
    assert_eq!(before_retry.parent_id, Some(parent));
    assert_eq!(before_retry.root_id, parent);
    assert!(store().get_work_item(omitted).is_err());
    assert_eq!(
        store().get_work_item(local).unwrap().title,
        "Unpublished local edit"
    );
    assert_memory_preserved();

    let retry: Value = serde_json::from_slice(&success(run(&selected)).stdout).unwrap();
    assert_eq!(retry["changed"], false);
    assert_eq!(folder_head().0, selected_head);
    assert_eq!(store().get_work_item(child).unwrap(), before_retry);
    assert_eq!(
        store().get_work_item(revised).unwrap().title,
        "Revised on the branch"
    );
    git(data, &["switch", "engram-data"]);
    work(&receiver, &marker, &["claim", &revised_arg]);
    work(
        &receiver,
        &marker,
        &[
            "update",
            &revised_arg,
            "--title",
            "Edit layered over selection",
        ],
    );
    work(
        &receiver,
        &marker,
        &[
            "update",
            &revised_arg,
            "--release",
            "--reason",
            "Local revision recorded",
        ],
    );
    work(
        &receiver,
        &marker,
        &["update", &revised_arg, "--after", &removed_arg],
    );
    work(
        &receiver,
        &marker,
        &["update", &revised_arg, "--label", "restricted"],
    );

    work(
        &receiver,
        &marker,
        &[
            "update",
            &child_arg,
            "--title",
            "Local change after selection",
        ],
    );
    let refusal = refusal_json(&run(&["--task", &child_arg, "--json"]));
    assert!(
        refusal["error"]["details"]["reason"]
            .as_str()
            .unwrap()
            .contains(&child_arg),
        "{refusal}"
    );
    assert_eq!(
        store().get_work_item(child).unwrap().title,
        "Local change after selection"
    );
    assert_eq!(folder_head().0, selected_head);
    assert_memory_preserved();

    work(
        &author,
        &marker,
        &[
            "update",
            &child_arg,
            "--title",
            "Selected child in successor",
        ],
    );
    work(
        &author,
        &marker,
        &["note", &revised_arg, "Peer note from the successor"],
    );
    export("Change a previously selected task before ordinary admission");
    assert!(
        document("Revised on the branch")
            .notes
            .iter()
            .any(|note| note.body == "Peer note from the successor")
    );
    let removed_file = format!(".engram/tasks/{removed_arg}.json");
    let linked_file = format!(".engram/tasks/{}.json", linked.0);
    git(data, &["rm", "--", &removed_file, &linked_file]);
    git(data, &["commit", "-m", "Remove a selected task"]);
    let dry = run(&["--include-memories", "--json", "--dry-run"]);
    assert_eq!(dry.status.code(), Some(3), "{dry:?}");
    let preview: Value = serde_json::from_slice(&dry.stdout).unwrap();
    assert!(
        preview["tasks"].as_array().unwrap().iter().any(|row| {
            row["task"] == child_arg
                && row["status"] == "held"
                && row["reason"] == "local_planning_changed"
        }),
        "{preview}"
    );
    assert!(
        preview["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| { row["task"] == removed_arg && row["reason"] == "retained_reference" }),
        "{preview}"
    );
    assert!(
        preview["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| { row["task"] == omitted.0.to_string() && row["status"] == "applied" }),
        "{preview}"
    );
    assert_eq!(folder_head().0, selected_head);
    assert_memory_preserved();
    work(
        &receiver,
        &marker,
        &["update", &revised_arg, "--drop-after", &removed_arg],
    );
    let revised_file = format!(".engram/tasks/{revised_arg}.json");
    let revised_path = data.join(&revised_file);
    let valid_bytes = fs::read(&revised_path).unwrap();
    let mut invalid_peer: engram::task_sync::TaskDocument =
        serde_json::from_slice(&valid_bytes).unwrap();
    invalid_peer.activity.clear();
    invalid_peer.notes.clear();
    fs::write(
        &revised_path,
        format!("{}\n", serde_json::to_string_pretty(&invalid_peer).unwrap()),
    )
    .unwrap();
    git(data, &["add", "--", &revised_file]);
    git(
        data,
        &["commit", "-m", "Remove a retained activity episode"],
    );
    let partial = run(&ordinary);
    assert_eq!(partial.status.code(), Some(3), "{partial:?}");
    let partial: Value = serde_json::from_slice(&partial.stdout).unwrap();
    assert!(
        partial["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| { row["task"] == revised_arg && row["reason"] == "activity_removal" }),
        "{partial}"
    );
    assert_eq!(
        folder_head().1.pending.get(&revised),
        selected_basis.pending.get(&revised)
    );
    assert_eq!(
        store().get_work_item(revised).unwrap().title,
        "Edit layered over selection"
    );
    assert!(
        partial["memories"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| { row["key"] == "rule" && row["outcome"]["retired"] == true }),
        "{partial}"
    );

    fs::write(&revised_path, valid_bytes).unwrap();
    git(data, &["add", "--", &revised_file]);
    git(
        data,
        &["commit", "-m", "Restore the retained activity episode"],
    );
    work(
        &receiver,
        &marker,
        &["update", &child_arg, "--title", "Selected child"],
    );
    let receipt: Value = serde_json::from_slice(&success(run(&ordinary)).stdout).unwrap();
    assert_eq!(receipt["route"], "incremental");
    let store = store();
    // The successor really removed this selected addition before ordinary
    // membership. Both the keyed head and the full history replay must agree.
    assert!(matches!(
        store
            .task_sync_imported_baseline_state(&project, removed)
            .unwrap(),
        Some(engram::task_sync::reconciliation::ImportedBaseline::Removed { .. })
    ));
    assert_eq!(
        store.get_work_item(removed).unwrap().lifecycle,
        engram::WorkLifecycle::Cancelled
    );
    let report = store.verify_all().unwrap();
    assert!(report.is_healthy(), "{:?}", report.invalid_work_records);
    let imported_child = store.get_work_item(child).unwrap();
    assert_eq!(imported_child.parent_id, Some(parent));
    assert_eq!(imported_child.title, "Selected child in successor");
    assert_eq!(store.get_work_item(omitted).unwrap().title, "Omitted task");
    assert_eq!(
        store.get_work_item(revised).unwrap().title,
        "Edit layered over selection"
    );
    assert_eq!(
        store.get_work_item(local).unwrap().title,
        "Unpublished local edit"
    );
    assert!(matches!(
        memory_history(),
        Err(engram::storage::StoreError::ProjectMemoryRetired(ref key)) if key == "rule"
    ));
    let shown = super::work(
        &receiver,
        &marker,
        &["show", &revised_arg, "--notes", "--json"],
    );
    assert!(String::from_utf8_lossy(&shown.stdout).contains("Peer note from the successor"));
    let exported: Value = serde_json::from_slice(
        &success(sync_output(
            &receiver,
            &marker,
            "export",
            &folder,
            &export_args("receiver"),
        ))
        .stdout,
    )
    .unwrap();
    assert_eq!(exported["route"], "incremental");
    assert!(!data.join(&removed_file).exists());
    let exported_task = document("Edit layered over selection");
    assert_eq!(exported_task.id, revised);
    assert_eq!(
        exported_task.notes,
        [] as [engram::task_sync::notes::SharedNote; 0]
    );
}

#[test]
fn memory_sync_cli_explicit_retirement_reports_unseen_suffix_and_counterpart_retirement() {
    let (owned, marker, author_home) = setup();
    let peer_home = owned.path().join("peer-home");
    task_sync_opt_in::enable(&peer_home, "memory-cli-fixture");
    success(command(&peer_home, &marker).arg("init").output().unwrap());
    work(&author_home, &marker, &["remember", "r1", "--key", "rule"]);
    let folder = data_worktree::folder(&marker);
    let data = folder.parent().unwrap();
    let export_args = ["--include-memories", "--json"];
    let import_args = ["--include-memories", "--empty-basis", "--json"];
    success(sync_output(
        &author_home,
        &marker,
        "export",
        &folder,
        &export_args,
    ));
    git(data, &["add", ".engram"]);
    git(data, &["commit", "-m", "Record first revision"]);
    success(sync_output(
        &author_home,
        &marker,
        "import",
        &folder,
        &export_args,
    ));
    success(sync_output(
        &peer_home,
        &marker,
        "import",
        &folder,
        &import_args,
    ));
    work(
        &peer_home,
        &marker,
        &["remember", "r2", "--key", "rule", "--revise"],
    );
    success(sync_output(
        &peer_home,
        &marker,
        "export",
        &folder,
        &export_args,
    ));
    git(data, &["add", ".engram"]);
    git(data, &["commit", "-m", "Record peer suffix"]);
    success(sync_output(
        &peer_home,
        &marker,
        "export",
        &folder,
        &export_args,
    ));
    let project = ProjectId("memory-cli-fixture".into());
    let store = SqliteStore::open(project_database_path(&peer_home, &project)).unwrap();
    let suffix = store
        .project_memory_sync_head(&project, "rule")
        .unwrap()
        .unwrap();
    drop(store);
    work(&author_home, &marker, &["forget", "rule"]);
    let before = files(&folder);
    let pending = sync_output(
        &author_home,
        &marker,
        "import",
        &folder,
        &["--include-memories", "--json", "--dry-run"],
    );
    assert_eq!(
        pending.status.code(),
        Some(3),
        "{}",
        String::from_utf8_lossy(&pending.stderr)
    );
    let receipt: Value = serde_json::from_slice(&pending.stdout).unwrap();
    let conflict = &receipt["memories"][0];
    assert_eq!(conflict["status"], "memory_concurrent_retirement");
    assert_eq!(
        conflict["unseen_revisions"],
        serde_json::json!([suffix.clone()])
    );
    assert!(
        conflict["remedy"]
            .as_str()
            .unwrap()
            .contains("--retire-unseen rule")
    );
    // Advance the task comparison basis to the peer commit. The memory
    // retirement still needs its own explicit decision.
    let applied = sync_output(&author_home, &marker, "import", &folder, &export_args);
    assert_eq!(applied.status.code(), Some(3), "{applied:?}");
    let receipt: Value = serde_json::from_slice(&applied.stdout).unwrap();
    assert_eq!(
        receipt["memories"][0]["status"],
        "memory_concurrent_retirement"
    );
    let withheld = success(sync_output(
        &author_home,
        &marker,
        "export",
        &folder,
        &export_args,
    ));
    let receipt: Value = serde_json::from_slice(&withheld.stdout).unwrap();
    assert_eq!(receipt["memories"]["withheld"].as_array().unwrap().len(), 1);
    assert!(String::from_utf8_lossy(&withheld.stderr).contains("Memory key rule withheld:"));
    assert_eq!(files(&folder), before);
    let resolution_file = owned.path().join("retirement-options.json");
    fs::write(
        &resolution_file,
        serde_json::to_vec(&serde_json::json!({
            "rule": { "retire_unseen": true }
        }))
        .unwrap(),
    )
    .unwrap();
    let ungranted = success(sync_output(
        &author_home,
        &marker,
        "export",
        &folder,
        &[
            "--include-memories",
            "--memory-resolution",
            resolution_file.to_str().unwrap(),
            "--json",
        ],
    ));
    let receipt: Value = serde_json::from_slice(&ungranted.stdout).unwrap();
    assert_eq!(receipt["memories"]["withheld"].as_array().unwrap().len(), 1);
    assert_eq!(files(&folder), before);
    let resolved = success(sync_output(
        &author_home,
        &marker,
        "export",
        &folder,
        &["--include-memories", "--retire-unseen", "rule", "--json"],
    ));
    let receipt: Value = serde_json::from_slice(&resolved.stdout).unwrap();
    assert_eq!(
        receipt["memories"]["retired_unseen"][0]["revisions"],
        serde_json::json!([suffix.clone()])
    );
    git(data, &["add", ".engram"]);
    git(data, &["commit", "-m", "Explicitly retire unseen suffix"]);
    success(sync_output(
        &author_home,
        &marker,
        "export",
        &folder,
        &export_args,
    ));
    let received = success(sync_output(
        &peer_home,
        &marker,
        "import",
        &folder,
        &export_args,
    ));
    let receipt: Value = serde_json::from_slice(&received.stdout).unwrap();
    let retired = &receipt["memories"][0]["outcome"];
    assert_eq!(retired["retired"], true);
    assert!(
        retired["retired_local_revisions"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!(suffix))
    );
    assert_eq!(
        retired["retired_local_revisions"].as_array().unwrap().len(),
        2
    );
}

#[test]
fn memory_sync_cli_invalid_committed_envelope_refuses_before_export_writes() {
    for missing in [true, false] {
        let (owned, marker, home) = setup();
        let peer_home = owned.path().join("peer-home");
        task_sync_opt_in::enable(&peer_home, "memory-cli-fixture");
        success(command(&peer_home, &marker).arg("init").output().unwrap());
        work(
            &peer_home,
            &marker,
            &["remember", "peer-only history", "--key", "peer"],
        );
        let folder = data_worktree::folder(&marker);
        let data = folder.parent().unwrap();
        success(sync_output(
            &peer_home,
            &marker,
            "export",
            &folder,
            &["--include-memories", "--json"],
        ));
        let valid = fs::read(folder.join("project.json")).unwrap();
        let peer_files = files(&folder.join("memories"));
        git(data, &["add", ".engram"]);
        git(data, &["commit", "-m", "Record peer-only memory"]);
        work(
            &home,
            &marker,
            &["remember", "local-only history", "--key", "local"],
        );
        if missing {
            fs::remove_file(folder.join("project.json")).unwrap();
        } else {
            fs::write(folder.join("project.json"), "malformed envelope").unwrap();
        }
        git(data, &["add", ".engram"]);
        git(data, &["commit", "-m", "Record invalid project envelope"]);
        let before = files(&folder);
        let saved = owned.path().join("saved-component");
        fs::rename(&folder, &saved).unwrap();
        for args in [vec!["--include-memories", "--json"], vec!["--json"]] {
            let refused = sync_output(&home, &marker, "export", &folder, &args);
            assert_eq!(
                refused.status.code(),
                Some(1),
                "{}",
                String::from_utf8_lossy(&refused.stderr)
            );
            let error = refusal_json(&refused);
            assert_eq!(error["error"]["code"], "memory_export_basis_invalid");
            assert!(
                !folder.exists(),
                "refusal must not recreate any shared export file"
            );
            assert_eq!(files(&saved), before);
        }
        fs::rename(&saved, &folder).unwrap();
        fs::write(folder.join("project.json"), &valid).unwrap();
        git(data, &["add", ".engram"]);
        git(
            data,
            &["commit", "-m", "Restore matching committed envelope"],
        );
        success(sync_output(
            &home,
            &marker,
            "export",
            &folder,
            &["--include-memories", "--json"],
        ));
        let after = files(&folder.join("memories"));
        for (path, bytes) in peer_files {
            assert_eq!(
                after.get(&path),
                Some(&bytes),
                "peer revision {path:?} must survive"
            );
        }
        assert!(folder.join("memories/local/head.json").is_file());
        assert!(folder.join("memories/peer/head.json").is_file());
    }
}

#[test]
fn memory_sync_cli_withholds_a_key_whose_target_a_held_removal_keeps_out_of_the_folder() {
    let (_owned, marker, home) = setup();
    let folder = data_worktree::folder(&marker);
    let data = folder.parent().unwrap();
    work(&home, &marker, &["add", "Retiring target"]);
    success(sync_output(
        &home,
        &marker,
        "export",
        &folder,
        &["--include-memories", "--json"],
    ));
    // The folder carries the memory component, which the task-only folder
    // reader refuses, so the one task's id is read from its file name.
    let target = fs::read_dir(folder.join("tasks"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| {
            path.extension()
                .is_some_and(|extension| extension == "json")
        })
        .and_then(|path| path.file_stem()?.to_str().map(str::to_owned))
        .unwrap();
    git(data, &["add", ".engram"]);
    git(data, &["commit", "-m", "Publish the target"]);
    success(sync_output(
        &home,
        &marker,
        "import",
        &folder,
        &["--include-memories", "--json"],
    ));
    work(
        &home,
        &marker,
        &[
            "remember",
            "retires with the target",
            "--key",
            "rule",
            "--retires-with",
            &format!("local:{target}"),
        ],
    );
    // Another host removes the target; this host created it, so the removal
    // is refused and held, and the folder keeps it out.
    fs::remove_file(folder.join("tasks").join(format!("{target}.json"))).unwrap();
    git(data, &["add", "-A", ".engram"]);
    git(data, &["commit", "-m", "Remove the target elsewhere"]);
    let held = sync_output(
        &home,
        &marker,
        "import",
        &folder,
        &["--include-memories", "--json"],
    );
    assert_eq!(
        held.status.code(),
        Some(3),
        "{}",
        String::from_utf8_lossy(&held.stderr)
    );
    // The key whose target the folder does not hold is withheld whole.
    let exported = success(sync_output(
        &home,
        &marker,
        "export",
        &folder,
        &["--include-memories", "--json"],
    ));
    assert!(
        String::from_utf8_lossy(&exported.stderr).contains("Memory key rule withheld:"),
        "{}",
        String::from_utf8_lossy(&exported.stderr)
    );
    assert!(!folder.join("tasks").join(format!("{target}.json")).exists());
}

#[test]
fn memory_sync_cli_task_only_export_preserves_committed_memories() {
    let (_owned, marker, home) = setup();
    work(&home, &marker, &["remember", "retained", "--key", "rule"]);
    let folder = data_worktree::folder(&marker);
    success(sync_output(
        &home,
        &marker,
        "export",
        &folder,
        &["--include-memories", "--json"],
    ));
    git(folder.parent().unwrap(), &["add", ".engram"]);
    git(
        folder.parent().unwrap(),
        &["commit", "-m", "Record memory profile"],
    );
    let before = files(&folder);
    let result = sync_output(&home, &marker, "export", &folder, &["--json"]);
    assert_eq!(result.status.code(), Some(1));
    assert_eq!(
        refusal_json(&result)["error"]["code"],
        "memory_profile_requires_opt_in"
    );
    assert_eq!(files(&folder), before);
}

#[test]
fn memory_sync_cli_loose_memory_tree_refusal_names_restore() {
    let (owned, marker, home) = setup();
    let folder = data_worktree::folder(&marker);
    let data = folder.parent().unwrap();
    let args = ["--include-memories", "--json"];
    work(
        &home,
        &marker,
        &["remember", "shared rule", "--key", "rule"],
    );
    work(&home, &marker, &["add", "first task"]);
    success(sync_output(&home, &marker, "export", &folder, &args));
    git(data, &["add", ".engram"]);
    git(data, &["commit", "-m", "Record the first exchange"]);
    success(sync_output(&home, &marker, "import", &folder, &args));

    fs::rename(folder.join("memories"), owned.path().join("saved-memories")).unwrap();
    work(&home, &marker, &["add", "task awaiting export"]);
    let before = files(&folder);
    let refused = sync_output(&home, &marker, "export", &folder, &args);
    assert!(!refused.status.success());
    let error = refusal_json(&refused);
    assert_eq!(error["error"]["code"], "memory_export_component_changed");
    let reason = error["error"]["details"]["reason"].as_str().unwrap();
    assert!(
        reason.contains("restore") && reason.contains("retry"),
        "{reason}"
    );
    assert_eq!(files(&folder), before, "no task file was written");
}

#[test]
fn memory_sync_cli_incremental_import_applies_new_memories() {
    let (owned, marker, source) = setup();
    let target = owned.path().join("second-home");
    task_sync_opt_in::enable(&target, "memory-cli-fixture");
    success(command(&target, &marker).arg("init").output().unwrap());
    let folder = data_worktree::folder(&marker);
    let data = folder.parent().unwrap();
    let export_and_commit = |message: &str| {
        success(sync_output(
            &source,
            &marker,
            "export",
            &folder,
            &["--include-memories", "--json"],
        ));
        git(data, &["add", ".engram"]);
        git(data, &["commit", "-m", message]);
    };
    work(
        &source,
        &marker,
        &["remember", "first rule", "--key", "first"],
    );
    work(&source, &marker, &["add", "first task"]);
    export_and_commit("Record the first exchange");
    success(sync_output(
        &target,
        &marker,
        "import",
        &folder,
        &["--include-memories", "--empty-basis", "--json"],
    ));
    work(
        &source,
        &marker,
        &["remember", "second rule", "--key", "second"],
    );
    work(&source, &marker, &["add", "second task"]);
    success(sync_output(
        &source,
        &marker,
        "export",
        &folder,
        &["--include-memories", "--json"],
    ));
    git(
        data,
        &["add", "--", ".engram/project.json", ".engram/tasks"],
    );
    git(data, &["commit", "-m", "Record the task exchange alone"]);

    let import = || {
        sync_output(
            &target,
            &marker,
            "import",
            &folder,
            &["--include-memories", "--json"],
        )
    };
    let assert_uncommitted = || {
        let refused = refusal_json(&import());
        assert_eq!(
            refused["error"]["code"], "task_sync_commit_context_required",
            "{refused}"
        );
    };
    assert_uncommitted();

    let excludes = owned.path().join("ignore-second-memory");
    fs::write(&excludes, "/.engram/memories/second/\n").unwrap();
    git(
        data,
        &["config", "core.excludesFile", excludes.to_str().unwrap()],
    );
    git(
        data,
        &["check-ignore", "--", ".engram/memories/second/head.json"],
    );
    assert_uncommitted();

    fs::write(excludes, "").unwrap();
    git(data, &["add", "--", ".engram/memories"]);
    assert_uncommitted();
    let project = ProjectId("memory-cli-fixture".into());
    let store = SqliteStore::open(project_database_path(&target, &project)).unwrap();
    assert!(
        store
            .project_memory_sync_head(&project, "second")
            .unwrap()
            .is_none()
    );
    drop(store);

    git(data, &["commit", "-m", "Record the shared memory"]);
    let imported = success(import());
    let receipt: Value = serde_json::from_slice(&imported.stdout).unwrap();
    assert_eq!(receipt["route"], "incremental", "{receipt}");
    assert!(
        receipt["memories"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["key"] == "second" && entry["status"] == "applied"),
        "{receipt}"
    );
    let store = SqliteStore::open(project_database_path(&target, &project)).unwrap();
    let observed = DataWorktree::observe(marker.parent().unwrap(), data, "engram-data").unwrap();
    let published = directory::read_resolved_data_folder_with_memories(&observed).unwrap();
    let second = published
        .tree
        .tasks
        .iter()
        .find(|task| task.title == "second task")
        .unwrap();
    let imported_task = store.get_work_item(second.id).unwrap();
    assert_eq!(imported_task.title, second.title);
    assert_eq!(imported_task.outcome, second.outcome);
    assert_eq!(imported_task.lifecycle, second.lifecycle);
    assert!(
        store
            .project_memory_sync_head(&project, "second")
            .unwrap()
            .is_some()
    );
}

#[test]
fn memory_sync_cli_refusal_leaves_tasks_and_capability_untouched() {
    let (_owned, marker, home) = setup();
    let folder = data_worktree::folder(&marker);
    success(sync_output(&home, &marker, "export", &folder, &["--json"]));
    fs::write(
        folder.join(".gitignore"),
        "/*\n!/.gitignore\n!/project.json\n!/tasks/\n",
    )
    .unwrap();
    let data = folder.parent().unwrap();
    git(data, &["add", ".engram"]);
    git(data, &["commit", "-m", "Record original task-only policy"]);
    work(&home, &marker, &["add", "unexported task"]);
    work(
        &home,
        &marker,
        &["remember", "unexported rule", "--key", "rule"],
    );
    let before = files(&folder);
    let refused = sync_output(
        &home,
        &marker,
        "export",
        &folder,
        &["--include-memories", "--json"],
    );
    assert!(!refused.status.success());
    assert_eq!(
        refusal_json(&refused)["error"]["code"],
        "memory_ignore_policy_excludes_tree"
    );
    assert_eq!(files(&folder), before);
}

#[test]
fn memory_sync_cli_import_reports_refusals_and_requires_explicit_seed_override() {
    use engram::task_sync::memories::{self, ImportOptions, SeedManifestEntry};
    let (owned, marker, source) = setup();
    let target = owned.path().join("second-home");
    task_sync_opt_in::enable(&target, "memory-cli-fixture");
    success(command(&target, &marker).arg("init").output().unwrap());
    for home in [&source, &target] {
        work(home, &marker, &["remember", "seed body", "--key", "seed"]);
    }
    work(
        &source,
        &marker,
        &["remember", "shared", "--key", "conflict"],
    );
    work(
        &target,
        &marker,
        &["remember", "local edit", "--key", "conflict"],
    );
    let folder = data_worktree::folder(&marker);
    success(sync_output(
        &source,
        &marker,
        "export",
        &folder,
        &["--include-memories", "--json"],
    ));
    git(folder.parent().unwrap(), &["add", ".engram"]);
    git(
        folder.parent().unwrap(),
        &["commit", "-m", "Record shared memories"],
    );
    let refused = sync_output(
        &target,
        &marker,
        "import",
        &folder,
        &["--empty-basis", "--json"],
    );
    assert_eq!(refused.status.code(), Some(1));
    assert_eq!(
        refusal_json(&refused)["error"]["code"],
        "memory_profile_requires_opt_in"
    );
    let project = ProjectId("memory-cli-fixture".into());
    let store = SqliteStore::open(project_database_path(&target, &project)).unwrap();
    let local = store
        .project_memory_sync_head(&project, "seed")
        .unwrap()
        .unwrap();
    drop(store);
    let source_store = SqliteStore::open(project_database_path(&source, &project)).unwrap();
    let shared = source_store
        .project_memory_sync_head(&project, "seed")
        .unwrap()
        .unwrap();
    drop(source_store);
    let options = std::collections::BTreeMap::from([(
        "seed".to_owned(),
        ImportOptions {
            seed: Some(SeedManifestEntry {
                project_id: project,
                key: "seed".into(),
                local_version_id: local,
                shared_revision_id: shared,
                body_sha256: memories::body_sha256("seed body"),
            }),
            // The CLI must override this serialized value unless explicitly granted.
            mark_untagged_seed: true,
            ..ImportOptions::default()
        },
    )]);
    let resolution = owned.path().join("resolution.json");
    fs::write(&resolution, serde_json::to_vec(&options).unwrap()).unwrap();
    let args = [
        "--include-memories",
        "--empty-basis",
        "--json",
        "--memory-resolution",
        resolution.to_str().unwrap(),
    ];
    let first = sync_output(&target, &marker, "import", &folder, &args);
    assert_eq!(first.status.code(), Some(3));
    let receipt: Value = serde_json::from_slice(&first.stdout).unwrap();
    assert_eq!(receipt["memory_partial"], true);
    assert!(
        receipt["memories"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["key"] == "seed" && entry["status"] == "refused")
    );
    let mut override_args = args.to_vec();
    override_args.retain(|flag| *flag != "--empty-basis");
    override_args.push("--mark-untagged-seeds");
    let second = sync_output(&target, &marker, "import", &folder, &override_args);
    assert_eq!(second.status.code(), Some(3));
    let receipt: Value = serde_json::from_slice(&second.stdout).unwrap();
    assert!(
        receipt["memories"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["key"] == "conflict" && entry["status"] == "refused")
    );
    assert!(
        receipt["memories"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["key"] == "seed"
                && entry["status"] == "applied"
                && entry["outcome"]["appended_revisions"] == 1)
    );
}

#[test]
fn memory_sync_cli_concurrent_publication_refuses_before_task_writes() {
    let (_owned, marker, home) = setup();
    let folder = data_worktree::folder(&marker);
    success(sync_output(&home, &marker, "export", &folder, &["--json"]));
    work(&home, &marker, &["add", "task awaiting export"]);
    let observed = engram::task_sync::data_worktree::DataWorktree::observe(
        marker.parent().unwrap(),
        folder.parent().unwrap(),
        "engram-data",
    )
    .unwrap();
    let held = engram::task_sync::memories::directory::publication_lock(&observed).unwrap();
    let before = files(&folder);
    let refused = sync_output(
        &home,
        &marker,
        "export",
        &folder,
        &["--include-memories", "--json"],
    );
    assert!(!refused.status.success());
    let error = refusal_json(&refused);
    assert_eq!(error["error"]["code"], "task_sync_folder_busy");
    let reason = error["error"]["details"]["reason"].as_str().unwrap();
    assert!(
        reason.contains("memory publication lock") && reason.contains("retry"),
        "{reason}"
    );
    assert_eq!(files(&folder), before);
    drop(held);
}

#[test]
#[allow(
    clippy::too_many_lines,
    reason = "one two-host fixture exercises refresh export, peer import, and self-explaining worktree refusals"
)]
fn memory_sync_cli_refresh_export_after_task_change_imports_both_on_peer() {
    let (owned, marker, host_a) = setup();
    let host_b = owned.path().join("host-b");
    let project = ProjectId("memory-cli-fixture".into());
    task_sync_opt_in::enable(&host_b, &project.0);
    success(command(&host_b, &marker).arg("init").output().unwrap());

    let folder = data_worktree::folder(&marker);
    let data = folder.parent().unwrap();
    let export_args = ["--include-memories", "--json"];

    let created = super::work(&host_a, &marker, &["add", "Initial task", "--json"]);
    let created: Value = serde_json::from_slice(&created.stdout).unwrap();
    let initial_ref = created["work"]["short_ref"].as_str().unwrap().to_owned();
    let initial_id = SqliteStore::open(project_database_path(&host_a, &project))
        .unwrap()
        .resolve_work_ref(&project, &initial_ref)
        .unwrap()
        .work_id;
    work(
        &host_a,
        &marker,
        &["remember", "First shared rule", "--key", "rule"],
    );
    work(
        &host_a,
        &marker,
        &["remember", "Shared guide", "--key", "guide"],
    );
    work(
        &host_a,
        &marker,
        &["remember", "Temporary note", "--key", "retire-me"],
    );

    // Host A publishes memories and initial task, commits, and enrolls per the
    // documented manual procedure. Commit hand-formatted (trailing newline)
    // `guide` (head and retained revision) and `retire-me` files before their
    // first commit so committed revision bytes stay immutable while proving
    // clean admission of non-writer whitespace on retained and retiring files.
    success(sync_output(
        &host_a,
        &marker,
        "export",
        &folder,
        &export_args,
    ));
    let mut guide_rev_path = None;
    let mut guide_rev_committed = Vec::new();
    for entry in fs::read_dir(folder.join("memories/guide")).unwrap() {
        let path = entry.unwrap().path();
        let mut bytes = fs::read(&path).unwrap();
        bytes.push(b'\n');
        fs::write(&path, &bytes).unwrap();
        if path.file_name().and_then(|n| n.to_str()) != Some("head.json") {
            guide_rev_path = Some(path);
            guide_rev_committed = bytes;
        }
    }
    let guide_rev_path = guide_rev_path.expect("guide revision file");
    let guide_rev_name = guide_rev_path
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    for entry in fs::read_dir(folder.join("memories/retire-me")).unwrap() {
        let path = entry.unwrap().path();
        let mut bytes = fs::read(&path).unwrap();
        bytes.push(b'\n');
        fs::write(&path, &bytes).unwrap();
    }
    let saved_basis = owned.path().join("host-a-basis.json");
    fs::copy(folder.join("project.json"), &saved_basis).unwrap();
    let gitattributes_path = folder.join(".gitattributes");
    let original_gitattributes = b"# tracked task-sync attributes file\n".to_vec();
    fs::write(&gitattributes_path, &original_gitattributes).unwrap();
    git(data, &["add", "--", ".engram"]);
    git(data, &["commit", "-m", "Publish initial memories and task"]);
    success(sync_output(
        &host_a,
        &marker,
        "import",
        &folder,
        &[
            "--rebuild",
            "--basis",
            saved_basis.to_str().unwrap(),
            "--include-memories",
            "--json",
        ],
    ));

    // Host A changes the existing task, adds a follow-up task, and updates memories.
    work(
        &host_a,
        &marker,
        &[
            "update",
            &initial_ref,
            "--title",
            "Updated task on A",
            "--outcome",
            "Refreshed outcome on A",
        ],
    );
    let followup = super::work(&host_a, &marker, &["add", "Follow-up task on A", "--json"]);
    let followup: Value = serde_json::from_slice(&followup.stdout).unwrap();
    let followup_ref = followup["work"]["short_ref"].as_str().unwrap().to_owned();
    let followup_id = SqliteStore::open(project_database_path(&host_a, &project))
        .unwrap()
        .resolve_work_ref(&project, &followup_ref)
        .unwrap()
        .work_id;
    work(
        &host_a,
        &marker,
        &[
            "remember",
            "Revised shared rule",
            "--key",
            "rule",
            "--revise",
        ],
    );
    work(
        &host_a,
        &marker,
        &["remember", "Extra shared rule", "--key", "extra"],
    );
    work(&host_a, &marker, &["forget", "retire-me"]);

    let assert_refusal = |extra: &[&str], expected_code: &str, check: &str, remedy: &str| {
        let before = files(&folder);
        let refused = sync_output(&host_a, &marker, "export", &folder, extra);
        assert!(!refused.status.success());
        let error = refusal_json(&refused);
        assert_eq!(error["error"]["code"], expected_code, "{error}");
        let reason = error["error"]["details"]["reason"].as_str().unwrap();
        assert!(
            reason.contains(check) && reason.contains(remedy),
            "expected check `{check}` and remedy `{remedy}` in: {reason}"
        );
        assert_eq!(files(&folder), before, "refusal must not mutate .engram/");
    };

    // 1. Held publication lock refuses with named check and remedy.
    let observed = DataWorktree::observe(marker.parent().unwrap(), data, "engram-data").unwrap();
    let held_lock = engram::task_sync::memories::directory::publication_lock(&observed).unwrap();
    assert_refusal(
        &export_args,
        "task_sync_folder_busy",
        "memory publication lock",
        "retry",
    );
    drop(held_lock);

    // 2. Uncommitted edit to a task file refuses with named check and remedy.
    let task_path = folder.join("tasks").join(format!("{}.json", initial_id.0));
    let original_task = fs::read(&task_path).unwrap();
    let mut dirty_task = original_task.clone();
    dirty_task.push(b'\n');
    fs::write(&task_path, &dirty_task).unwrap();
    assert_refusal(
        &export_args,
        "task_sync_incremental_basis_unavailable",
        "uncommitted changes",
        "commit or restore",
    );
    fs::write(&task_path, &original_task).unwrap();

    // 3. Uncommitted edit to project.json refuses with named check and remedy.
    let project_path = folder.join("project.json");
    let original_project = fs::read(&project_path).unwrap();
    let mut dirty_project = original_project.clone();
    dirty_project.push(b'\n');
    fs::write(&project_path, &dirty_project).unwrap();
    assert_refusal(
        &export_args,
        "task_sync_incremental_basis_unavailable",
        "uncommitted changes",
        "commit or restore",
    );
    fs::write(&project_path, &original_project).unwrap();

    // 3b. Comment-only uncommitted edit to tracked .engram/.gitattributes
    // refuses with named check and remedy.
    let mut dirty_gitattributes = original_gitattributes.clone();
    dirty_gitattributes.extend_from_slice(b"# uncommitted policy comment\n");
    fs::write(&gitattributes_path, &dirty_gitattributes).unwrap();
    assert_refusal(
        &export_args,
        "task_sync_incremental_basis_unavailable",
        ".engram/.gitattributes",
        "commit or restore",
    );
    fs::write(&gitattributes_path, &original_gitattributes).unwrap();

    // 4. Uncommitted formatting-only edit and Git-normalized CRLF edit to
    // memory head.json refuse on both ordinary refresh and --rebuild instead
    // of silently overwriting the loose head.
    let head_path = folder.join("memories/rule/head.json");
    let original_head = fs::read(&head_path).unwrap();
    let mut dirty_head = original_head.clone();
    dirty_head.push(b'\n');
    fs::write(&head_path, &dirty_head).unwrap();
    assert_refusal(
        &export_args,
        "memory_export_component_changed",
        "memories/rule/head.json",
        "restore",
    );
    assert_refusal(
        &["--rebuild", "--include-memories", "--json"],
        "memory_export_component_changed",
        "memories/rule/head.json",
        "restore",
    );
    let crlf_head = String::from_utf8(original_head.clone())
        .unwrap()
        .replace('\n', "\r\n");
    git(data, &["config", "core.autocrlf", "true"]);
    fs::remove_file(&head_path).unwrap();
    git(data, &["checkout", "--", ".engram/memories/rule/head.json"]);
    assert_eq!(fs::read(&head_path).unwrap(), crlf_head.as_bytes());
    let status = success(
        Command::new("git")
            .arg("-C")
            .arg(data)
            .args([
                "status",
                "--porcelain=v1",
                "--",
                ".engram/memories/rule/head.json",
            ])
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", data.join("absent-config"))
            .output()
            .unwrap(),
    );
    assert!(
        status.stdout.is_empty(),
        "expected core.autocrlf=true checkout to normalize CRLF in git status: {}",
        String::from_utf8_lossy(&status.stdout)
    );
    assert_refusal(
        &export_args,
        "memory_export_component_changed",
        "CRLF",
        "restore",
    );
    assert_refusal(
        &["--rebuild", "--include-memories", "--json"],
        "memory_export_component_changed",
        "CRLF",
        "restore",
    );
    git(data, &["config", "core.autocrlf", "false"]);
    fs::remove_file(&head_path).unwrap();
    git(data, &["checkout", "--", ".engram/memories/rule/head.json"]);
    assert_eq!(fs::read(&head_path).unwrap(), original_head);

    // 4b. Uncommitted formatting-only edit to a retained committed memory
    // revision (which itself was committed with a trailing newline) refuses
    // with a restore remedy, and restoring from the data branch restores the
    // exact committed bytes so the clean export succeeds below.
    let mut dirty_guide_rev = guide_rev_committed.clone();
    dirty_guide_rev.push(b'\n');
    fs::write(&guide_rev_path, &dirty_guide_rev).unwrap();
    let guide_rev_rel = format!("memories/guide/{guide_rev_name}");
    assert_refusal(
        &export_args,
        "memory_export_component_changed",
        &guide_rev_rel,
        "restore",
    );
    git(
        data,
        &["checkout", "--", &format!(".engram/{guide_rev_rel}")],
    );
    assert_eq!(fs::read(&guide_rev_path).unwrap(), guide_rev_committed);

    // 5. Uncommitted stray entries (both top-level under memories/ and nested
    // inside a key directory) refuse as structured refusals naming the deciding
    // check and restore remedy.
    let top_stray = folder.join("memories/top-stray.txt");
    fs::write(&top_stray, b"uncommitted top-level stray file").unwrap();
    assert_refusal(
        &export_args,
        "memory_export_component_changed",
        ".engram/memories/top-stray.txt",
        "restore",
    );
    fs::remove_file(&top_stray).unwrap();

    let stray = folder.join("memories/rule/stray.txt");
    fs::write(&stray, b"uncommitted stray file").unwrap();
    assert_refusal(
        &export_args,
        "memory_export_component_changed",
        "unknown memory directory entry",
        "restore",
    );
    fs::remove_file(&stray).unwrap();

    // 6. Uncommitted .engram/.gitignore refuses with named check and remedy.
    let ignore_path = folder.join(".gitignore");
    assert!(!ignore_path.exists());
    fs::write(&ignore_path, b"# uncommitted policy edit\n").unwrap();
    assert_refusal(
        &export_args,
        "memory_ignore_policy_uncommitted",
        ".engram/.gitignore",
        "commit or restore",
    );
    fs::remove_file(&ignore_path).unwrap();

    // 7. Missing .engram folder while committed HEAD holds memories refuses
    // with named check and remedy without recreating the directory.
    let saved_folder = owned.path().join("saved-engram");
    fs::rename(&folder, &saved_folder).unwrap();
    let missing_refused = sync_output(&host_a, &marker, "export", &folder, &export_args);
    assert!(!missing_refused.status.success());
    let missing_error = refusal_json(&missing_refused);
    assert_eq!(
        missing_error["error"]["code"],
        "memory_export_component_missing"
    );
    let missing_reason = missing_error["error"]["details"]["reason"]
        .as_str()
        .unwrap();
    assert!(
        missing_reason.contains("committed data HEAD") && missing_reason.contains("restore"),
        "{missing_reason}"
    );
    assert!(!folder.exists());
    fs::rename(&saved_folder, &folder).unwrap();

    // Clean refresh export succeeds under the publication lock, rewriting the
    // changed task component and updating the memory component.
    let refreshed = success(sync_output(
        &host_a,
        &marker,
        "export",
        &folder,
        &export_args,
    ));
    let receipt: Value = serde_json::from_slice(&refreshed.stdout).unwrap();
    assert_eq!(receipt["route"], "incremental", "{receipt}");
    assert_eq!(receipt["written"], 2, "{receipt}");
    assert_eq!(receipt["memories"]["exported_keys"], 4, "{receipt}");
    assert_eq!(
        receipt["memories"]["withheld"].as_array().unwrap().len(),
        0,
        "{receipt}"
    );
    assert_eq!(
        fs::read(&guide_rev_path).unwrap(),
        guide_rev_committed,
        "retained committed revision bytes must stay untouched"
    );
    git(data, &["add", "-A", "--", ".engram"]);
    git(
        data,
        &["commit", "-m", "Refresh changed tasks and memories"],
    );

    // Policy-only edits (both `.engram/.gitattributes` and `.engram/.gitignore`)
    // while the committed export awaits confirmation must name the dirty policy
    // file and advise setting aside or restoring it without creating another
    // commit (so the existing export commit stays confirmable).
    let mut pending_dirty_attrs = original_gitattributes.clone();
    pending_dirty_attrs.extend_from_slice(b"# pending confirmation edit\n");
    fs::write(&gitattributes_path, &pending_dirty_attrs).unwrap();
    let pending_refused = sync_output(&host_a, &marker, "export", &folder, &export_args);
    assert!(!pending_refused.status.success());
    let pending_error = refusal_json(&pending_refused);
    assert_eq!(
        pending_error["error"]["code"],
        "task_sync_incremental_basis_unavailable"
    );
    let pending_reason = pending_error["error"]["details"]["reason"]
        .as_str()
        .unwrap();
    assert!(
        pending_reason.contains(".engram/.gitattributes")
            && pending_reason.contains("without creating another commit")
            && !pending_reason.contains("commit or restore"),
        "{pending_reason}"
    );
    fs::write(&gitattributes_path, &original_gitattributes).unwrap();

    fs::write(&ignore_path, b"# pending confirmation ignore edit\n").unwrap();
    let pending_ignore_refused = sync_output(&host_a, &marker, "export", &folder, &export_args);
    assert!(!pending_ignore_refused.status.success());
    let pending_ignore_error = refusal_json(&pending_ignore_refused);
    assert_eq!(
        pending_ignore_error["error"]["code"],
        "task_sync_incremental_basis_unavailable"
    );
    let pending_ignore_reason = pending_ignore_error["error"]["details"]["reason"]
        .as_str()
        .unwrap();
    assert!(
        pending_ignore_reason.contains(".engram/.gitignore")
            && pending_ignore_reason.contains("without creating another commit")
            && !pending_ignore_reason.contains("commit or restore"),
        "{pending_ignore_reason}"
    );
    fs::remove_file(&ignore_path).unwrap();

    // A second refresh export after a task-only edit (with unchanged memories
    // and without a separate confirmation pass) also succeeds cleanly.
    work(
        &host_a,
        &marker,
        &[
            "update",
            &followup_ref,
            "--title",
            "Follow-up task refined on A",
        ],
    );
    let task_only_refresh = success(sync_output(
        &host_a,
        &marker,
        "export",
        &folder,
        &export_args,
    ));
    let task_only_receipt: Value = serde_json::from_slice(&task_only_refresh.stdout).unwrap();
    assert_eq!(
        task_only_receipt["route"], "incremental",
        "{task_only_receipt}"
    );
    assert_eq!(task_only_receipt["written"], 1, "{task_only_receipt}");
    assert_eq!(
        fs::read(&guide_rev_path).unwrap(),
        guide_rev_committed,
        "retained committed revision bytes must stay untouched after task-only refresh"
    );
    git(data, &["add", "-A", "--", ".engram"]);
    git(
        data,
        &[
            "commit",
            "-m",
            "Refresh follow-up task beside existing memories",
        ],
    );

    // Host B imports and receives both the task changes and all memories, even
    // while tracked `.engram/.gitattributes` has an uncommitted comment edit
    // (policy-only edits must not discard the committed import tip or push an
    // empty store onto enrol-unbound).
    let mut import_dirty_attrs = original_gitattributes.clone();
    import_dirty_attrs.extend_from_slice(b"# policy-only comment during import\n");
    fs::write(&gitattributes_path, &import_dirty_attrs).unwrap();
    let imported = success(sync_output(
        &host_b,
        &marker,
        "import",
        &folder,
        &["--empty-basis", "--include-memories", "--json"],
    ));
    let import_receipt: Value = serde_json::from_slice(&imported.stdout).unwrap();
    assert_eq!(import_receipt["route"], "enrol", "{import_receipt}");
    let reimport = success(sync_output(
        &host_b,
        &marker,
        "import",
        &folder,
        &["--include-memories", "--json"],
    ));
    let reimport_receipt: Value = serde_json::from_slice(&reimport.stdout).unwrap();
    assert_eq!(
        reimport_receipt["route"], "incremental",
        "{reimport_receipt}"
    );
    assert_eq!(reimport_receipt["changed"], false, "{reimport_receipt}");
    fs::write(&gitattributes_path, &original_gitattributes).unwrap();
    assert_eq!(
        fs::read(&guide_rev_path).unwrap(),
        guide_rev_committed,
        "retained committed revision bytes must stay untouched after peer import"
    );

    let store_b = SqliteStore::open(project_database_path(&host_b, &project)).unwrap();
    let imported_initial = store_b.get_work_item(initial_id).unwrap();
    assert_eq!(imported_initial.title, "Updated task on A");
    assert_eq!(imported_initial.outcome, "Refreshed outcome on A");
    let imported_followup = store_b.get_work_item(followup_id).unwrap();
    assert_eq!(imported_followup.title, "Follow-up task refined on A");

    let session = engram::SessionId("memory-session".into());
    let actor = engram::ActorContext {
        actor_id: "memory-fixture".into(),
        actor_kind: "agent".into(),
        assurance: engram::domain::AssuranceLevel::Asserted,
        run_id: None,
        session_id: Some(session.clone()),
        source_tool: None,
        source_skill: None,
        provenance_chain: Vec::new(),
        reason: "Verify imported memories on host B".into(),
    };
    for (key, expected_body) in [
        ("rule", "Revised shared rule"),
        ("guide", "Shared guide"),
        ("extra", "Extra shared rule"),
    ] {
        let memory = store_b
            .project_memory_full(&project, &session, &actor, key, None)
            .unwrap();
        assert_eq!(memory.body, expected_body, "memory key `{key}`");
    }
    assert!(matches!(
        store_b.project_memory_full(&project, &session, &actor, "retire-me", None),
        Err(engram::storage::StoreError::ProjectMemoryRetired(ref key)) if key == "retire-me"
    ));

    // Confirm Host A's committed export, then have peer B advance the clean
    // data HEAD; Host A's combined export refuses with basis mismatch naming
    // runnable `DIRECTORY` import and rebuild remedies, and executing the
    // printed import command unblocks A's export.
    success(sync_output(
        &host_a,
        &marker,
        "import",
        &folder,
        &["--include-memories", "--json"],
    ));
    work(
        &host_b,
        &marker,
        &[
            "update",
            &followup_ref,
            "--title",
            "Follow-up task updated on B",
        ],
    );
    success(sync_output(
        &host_b,
        &marker,
        "export",
        &folder,
        &export_args,
    ));
    git(data, &["add", "-A", "--", ".engram"]);
    git(data, &["commit", "-m", "Peer B advances clean data HEAD"]);

    work(
        &host_a,
        &marker,
        &[
            "update",
            &initial_ref,
            "--title",
            "Updated task on A after peer advance",
        ],
    );
    let basis_refused = sync_output(&host_a, &marker, "export", &folder, &export_args);
    assert!(!basis_refused.status.success());
    let basis_error = refusal_json(&basis_refused);
    assert_eq!(
        basis_error["error"]["code"], "task_sync_incremental_basis_unavailable",
        "{basis_error}"
    );
    let basis_reason = basis_error["error"]["details"]["reason"].as_str().unwrap();
    assert!(
        basis_reason.contains("does not match the admitted export basis")
            && basis_reason
                .contains("run `engram task-sync import DIRECTORY --include-memories` first")
            && basis_reason
                .contains("`engram task-sync export DIRECTORY --rebuild --include-memories`"),
        "{basis_reason}"
    );
    success(sync_output(
        &host_a,
        &marker,
        "import",
        &folder,
        &["--include-memories", "--json"],
    ));
    let unblocked = success(sync_output(
        &host_a,
        &marker,
        "export",
        &folder,
        &export_args,
    ));
    let unblocked_receipt: Value = serde_json::from_slice(&unblocked.stdout).unwrap();
    assert_eq!(
        unblocked_receipt["route"], "incremental",
        "{unblocked_receipt}"
    );
}

#[test]
#[allow(
    clippy::too_many_lines,
    reason = "single two-host custom-branch fixture exercises alias rebuild, peer-advance basis, pending export, partial-import conflict, and shell-sensitive branch remedies end to end"
)]
fn memory_sync_cli_basis_and_alias_refusals_preserve_branch_and_profile_options() {
    let (owned, marker, host_a) = setup();
    let folder = data_worktree::folder(&marker);
    let data = folder.parent().unwrap();
    git(data, &["symbolic-ref", "HEAD", "refs/heads/team-data"]);

    let project = ProjectId("memory-cli-fixture".into());
    let host_b = owned.path().join("host-b");
    task_sync_opt_in::enable(&host_b, &project.0);
    let host_b_db = project_database_path(&host_b, &project);
    fs::create_dir_all(host_b_db.parent().unwrap()).unwrap();
    drop(SqliteStore::open(&host_b_db).unwrap());

    let export_a_v1 = [
        "--include-memories",
        "--include-notes",
        "--origin-machine",
        "host-a",
        "--branch",
        "team-data",
        "--json",
    ];
    let export_a_v2 = [
        "--include-memories",
        "--include-notes",
        "--origin-machine",
        "host-b",
        "--branch",
        "team-data",
        "--json",
    ];
    let export_b = [
        "--include-memories",
        "--include-notes",
        "--origin-machine",
        "peer-b",
        "--branch",
        "team-data",
        "--json",
    ];
    let import_combined = ["--include-memories", "--branch", "team-data", "--json"];

    let created = super::work(&host_a, &marker, &["add", "Initial task", "--json"]);
    let created: Value = serde_json::from_slice(&created.stdout).unwrap();
    let initial_ref = created["work"]["short_ref"].as_str().unwrap().to_owned();
    work(
        &host_a,
        &marker,
        &["remember", "Shared rule", "--key", "rule"],
    );

    success(sync_output(
        &host_a,
        &marker,
        "export",
        &folder,
        &export_a_v1,
    ));
    git(data, &["add", "-A", "--", ".engram"]);
    git(
        data,
        &["commit", "-m", "Initial custom-branch combined export"],
    );
    let confirmed = success(sync_output(
        &host_a,
        &marker,
        "export",
        &folder,
        &export_a_v1,
    ));
    let confirmed_receipt: Value = serde_json::from_slice(&confirmed.stdout).unwrap();
    assert_eq!(
        confirmed_receipt["route"], "unchanged",
        "{confirmed_receipt}"
    );

    // Changing --origin-machine on a memory-capable custom branch must print a
    // rebuild command carrying --include-memories, --include-notes, the new
    // --origin-machine, and --branch, and running that rebuild must succeed.
    work(
        &host_a,
        &marker,
        &["update", &initial_ref, "--title", "Alias-change edit on A"],
    );
    let alias_refused = sync_output(&host_a, &marker, "export", &folder, &export_a_v2);
    assert!(!alias_refused.status.success());
    let alias_error = refusal_json(&alias_refused);
    assert_eq!(
        alias_error["error"]["code"], "task_sync_divergent_planning",
        "{alias_error}"
    );
    let alias_reason = alias_error["error"]["details"]["reason"].as_str().unwrap();
    assert!(
        alias_reason.contains(
            "`engram task-sync export DIRECTORY --rebuild --include-memories --include-notes --origin-machine host-b --branch team-data`"
        ),
        "{alias_reason}"
    );
    success(sync_output(
        &host_a,
        &marker,
        "export",
        &folder,
        &[
            "--rebuild",
            "--include-memories",
            "--include-notes",
            "--origin-machine",
            "host-b",
            "--branch",
            "team-data",
            "--json",
        ],
    ));
    let rebuild_basis = owned.path().join("a-rebuild-project.json");
    fs::copy(folder.join("project.json"), &rebuild_basis).unwrap();
    git(data, &["add", "-A", "--", ".engram"]);
    git(data, &["commit", "-m", "Rebuild under new alias host-b"]);
    success(sync_output(
        &host_a,
        &marker,
        "import",
        &folder,
        &[
            "--rebuild",
            "--basis",
            rebuild_basis.to_str().unwrap(),
            "--include-memories",
            "--branch",
            "team-data",
            "--json",
        ],
    ));

    // Peer B enrolls and advances HEAD on the custom branch; Host A's basis
    // mismatch must preserve --include-memories, --branch, --include-notes,
    // and --origin-machine on its printed remedies.
    success(sync_output(
        &host_b,
        &marker,
        "import",
        &folder,
        &[
            "--empty-basis",
            "--include-memories",
            "--branch",
            "team-data",
            "--json",
        ],
    ));
    work(&host_b, &marker, &["add", "Peer task on B"]);
    success(sync_output(&host_b, &marker, "export", &folder, &export_b));
    git(data, &["add", "-A", "--", ".engram"]);
    git(data, &["commit", "-m", "Peer B advances team-data"]);
    success(sync_output(&host_b, &marker, "export", &folder, &export_b));

    work(
        &host_a,
        &marker,
        &[
            "update",
            &initial_ref,
            "--title",
            "Task edit on A after peer",
        ],
    );
    let basis_refused = sync_output(&host_a, &marker, "export", &folder, &export_a_v2);
    assert!(!basis_refused.status.success());
    let basis_error = refusal_json(&basis_refused);
    assert_eq!(
        basis_error["error"]["code"], "task_sync_incremental_basis_unavailable",
        "{basis_error}"
    );
    let basis_reason = basis_error["error"]["details"]["reason"].as_str().unwrap();
    assert!(
        basis_reason.contains("does not match the admitted export basis")
            && basis_reason.contains(
                "run `engram task-sync import DIRECTORY --include-memories --branch team-data` first"
            )
            && basis_reason.contains(
                "`engram task-sync export DIRECTORY --rebuild --include-memories --include-notes --origin-machine host-b --branch team-data`"
            ),
        "{basis_reason}"
    );
    success(sync_output(
        &host_a,
        &marker,
        "import",
        &folder,
        &import_combined,
    ));
    let exported = success(sync_output(
        &host_a,
        &marker,
        "export",
        &folder,
        &export_a_v2,
    ));
    let exported_receipt: Value = serde_json::from_slice(&exported.stdout).unwrap();
    assert_eq!(
        exported_receipt["route"], "incremental",
        "{exported_receipt}"
    );

    // Host A now has a pending unconfirmed combined export. Save its envelope,
    // commit Host A's export, and let peer B advance HEAD on top without Host A
    // confirming first: Host A's basis mismatch must direct it to saved-basis
    // import (not ordinary import, which cannot confirm the exact export).
    let pending_basis = owned.path().join("a-pending-project.json");
    fs::copy(folder.join("project.json"), &pending_basis).unwrap();
    git(data, &["add", "-A", "--", ".engram"]);
    git(data, &["commit", "-m", "Host A export left unconfirmed"]);

    success(sync_output(
        &host_b,
        &marker,
        "import",
        &folder,
        &import_combined,
    ));
    work(&host_b, &marker, &["add", "Second peer task on B"]);
    success(sync_output(&host_b, &marker, "export", &folder, &export_b));
    git(data, &["add", "-A", "--", ".engram"]);
    git(
        data,
        &["commit", "-m", "Peer B advances past unconfirmed export"],
    );
    success(sync_output(&host_b, &marker, "export", &folder, &export_b));

    // Host A retries export to confirm its unconfirmed export after peer B
    // advanced HEAD: basis mismatch must direct it to saved-basis import (not
    // ordinary import, which cannot confirm the exact export).
    let pending_refused = sync_output(&host_a, &marker, "export", &folder, &export_a_v2);
    assert!(!pending_refused.status.success());
    let pending_error = refusal_json(&pending_refused);
    assert_eq!(
        pending_error["error"]["code"], "task_sync_incremental_basis_unavailable",
        "{pending_error}"
    );
    let pending_reason = pending_error["error"]["details"]["reason"]
        .as_str()
        .unwrap();
    assert!(
        pending_reason.contains("does not match the admitted export basis")
            && pending_reason.contains(
                "run `engram task-sync import DIRECTORY --rebuild --basis OWN_EXPORT/project.json --include-memories --branch team-data` with your saved envelope first"
            )
            && pending_reason.contains(
                "`engram task-sync export DIRECTORY --rebuild --include-memories --include-notes --origin-machine host-b --branch team-data`"
            )
            && !pending_reason.contains(
                "run `engram task-sync import DIRECTORY --include-memories --branch team-data` first"
            ),
        "{pending_reason}"
    );
    success(sync_output(
        &host_a,
        &marker,
        "import",
        &folder,
        &[
            "--rebuild",
            "--basis",
            pending_basis.to_str().unwrap(),
            "--include-memories",
            "--branch",
            "team-data",
            "--json",
        ],
    ));
    work(
        &host_a,
        &marker,
        &[
            "update",
            &initial_ref,
            "--title",
            "Edit on A after saved-basis recovery",
        ],
    );
    let recovered = success(sync_output(
        &host_a,
        &marker,
        "export",
        &folder,
        &export_a_v2,
    ));
    let recovered_receipt: Value = serde_json::from_slice(&recovered.stdout).unwrap();
    assert_eq!(
        recovered_receipt["route"], "incremental",
        "{recovered_receipt}"
    );
    git(data, &["add", "-A", "--", ".engram"]);
    git(
        data,
        &["commit", "-m", "Commit A edit after saved-basis recovery"],
    );
    success(sync_output(
        &host_a,
        &marker,
        "export",
        &folder,
        &export_a_v2,
    ));

    // Notes-enabled combined partial import (`local_planning_changed`) must
    // print the identical runnable rebuild command (with --include-memories,
    // --include-notes, --origin-machine, and --branch) in both the per-task
    // detail and the partial-import summary, and running that rebuild succeeds.
    super::work(&host_a, &marker, &["claim", &initial_ref]);
    success(sync_output(
        &host_b,
        &marker,
        "import",
        &folder,
        &import_combined,
    ));
    work(
        &host_b,
        &marker,
        &[
            "update",
            &initial_ref,
            "--title",
            "Conflicting peer title on B",
        ],
    );
    success(sync_output(&host_b, &marker, "export", &folder, &export_b));
    git(data, &["add", "-A", "--", ".engram"]);
    git(
        data,
        &["commit", "-m", "Peer B edits shared task for conflict"],
    );
    let held_first = sync_output(&host_a, &marker, "import", &folder, &import_combined);
    assert_eq!(
        held_first.status.code(),
        Some(3),
        "{}",
        String::from_utf8_lossy(&held_first.stderr)
    );
    super::work(
        &host_a,
        &marker,
        &[
            "update",
            &initial_ref,
            "--title",
            "Conflicting local title on A",
        ],
    );
    let partial = sync_output(&host_a, &marker, "import", &folder, &import_combined);
    let partial_stderr = String::from_utf8_lossy(&partial.stderr);
    assert_eq!(partial.status.code(), Some(3), "{partial_stderr}");
    let expected_rebuild = "`engram task-sync export DIRECTORY --rebuild --include-memories --include-notes --origin-machine host-b --branch team-data`";
    let partial_json: Value = serde_json::from_slice(&partial.stdout).unwrap();
    let held_detail = partial_json["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|task| task["reason"] == "local_planning_changed")
        .and_then(|task| task["detail"].as_str())
        .expect("expected local_planning_changed held detail");
    assert!(held_detail.contains(expected_rebuild), "{held_detail}");
    let summary_line = partial_stderr
        .lines()
        .find(|line| line.starts_with("Partial task import:"))
        .expect("expected Partial task import summary on stderr");
    assert!(summary_line.contains(expected_rebuild), "{summary_line}");

    success(sync_output(
        &host_a,
        &marker,
        "export",
        &folder,
        &[
            "--rebuild",
            "--include-memories",
            "--include-notes",
            "--origin-machine",
            "host-b",
            "--branch",
            "team-data",
            "--json",
        ],
    ));

    // A shell-sensitive custom branch (`team$data`) must not interpolate `$data`
    // unquoted into runnable guidance, and unbound rebuild guidance must retain
    // `--branch BRANCH` rather than defaulting to `engram-data`.
    git(data, &["add", "-A", "--", ".engram"]);
    git(
        data,
        &["commit", "-m", "Commit rebuild after partial import"],
    );
    git(data, &["branch", "-m", "team-data", "team$data"]);
    super::work(
        &host_a,
        &marker,
        &[
            "update",
            &initial_ref,
            "--title",
            "Unbound rebuild title on shell-sensitive branch",
        ],
    );
    success(sync_output(
        &host_a,
        &marker,
        "export",
        &folder,
        &[
            "--rebuild",
            "--include-memories",
            "--include-notes",
            "--origin-machine",
            "host-b",
            "--branch",
            "team$data",
            "--json",
        ],
    ));
    git(data, &["add", "-A", "--", ".engram"]);
    git(
        data,
        &["commit", "-m", "Commit unbound rebuild on team$data"],
    );
    let unbound_refused = sync_output(
        &host_a,
        &marker,
        "export",
        &folder,
        &[
            "--include-memories",
            "--include-notes",
            "--origin-machine",
            "host-b",
            "--branch",
            "team$data",
            "--json",
        ],
    );
    assert!(!unbound_refused.status.success());
    let unbound_error = refusal_json(&unbound_refused);
    assert_eq!(
        unbound_error["error"]["code"], "task_sync_commit_context_required",
        "{unbound_error}"
    );
    let unbound_reason = unbound_error["error"]["details"]["reason"]
        .as_str()
        .unwrap();
    assert!(
        unbound_reason.contains(
            "`engram task-sync import DIRECTORY --rebuild --basis OWN_EXPORT/project.json --include-memories --branch BRANCH`"
        ) && !unbound_reason.contains("team$data"),
        "{unbound_reason}"
    );
}

#[test]
fn memory_sync_cli_refresh_refuses_ignored_untracked_gitattributes() {
    let (_owned, marker, home) = setup();
    let folder = data_worktree::folder(&marker);
    let data = folder.parent().unwrap();
    let export_args = ["--include-memories", "--json"];

    work(&home, &marker, &["add", "Initial task"]);
    work(
        &home,
        &marker,
        &["remember", "Shared rule", "--key", "rule"],
    );
    success(sync_output(&home, &marker, "export", &folder, &export_args));
    git(data, &["add", "-A", "--", ".engram"]);
    git(
        data,
        &["commit", "-m", "Initial export without gitattributes"],
    );
    let confirmed = success(sync_output(&home, &marker, "export", &folder, &export_args));
    let confirmed_receipt: Value = serde_json::from_slice(&confirmed.stdout).unwrap();
    assert_eq!(
        confirmed_receipt["route"], "unchanged",
        "{confirmed_receipt}"
    );
    // Commit a `.engram/.gitignore` allowlist that intentionally omits
    // `!/.gitattributes`, keeping `.engram/.gitattributes` untracked, then
    // advance the store's committed basis via ordinary import.
    fs::write(
        folder.join(".gitignore"),
        "/*\n!/.gitignore\n!/project.json\n!/tasks/\n/tasks/*\n!/tasks/*.json\n!/memories/\n/memories/*\n!/memories/*/\n!/memories/*/*.json\n",
    )
    .unwrap();
    git(data, &["add", "--", ".engram/.gitignore"]);
    git(
        data,
        &["commit", "-m", "Add allowlist without gitattributes"],
    );
    success(sync_output(&home, &marker, "import", &folder, &export_args));

    // Modify a task and place an ignored, untracked `.engram/.gitattributes`.
    work(&home, &marker, &["add", "Second task"]);
    let loose_attrs = folder.join(".gitattributes");
    fs::write(&loose_attrs, b"* text eol=crlf\n").unwrap();
    let ignored_status = success(
        Command::new("git")
            .arg("-C")
            .arg(data)
            .args([
                "status",
                "--porcelain=v1",
                "--ignored=matching",
                "--",
                ".engram/.gitattributes",
            ])
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", data.join("absent-config"))
            .output()
            .unwrap(),
    );
    assert_eq!(
        String::from_utf8_lossy(&ignored_status.stdout).trim(),
        "!! .engram/.gitattributes"
    );

    let before_files = files(&folder);
    let refused = sync_output(&home, &marker, "export", &folder, &export_args);
    assert!(!refused.status.success());
    let error = refusal_json(&refused);
    assert_eq!(
        error["error"]["code"],
        "task_sync_incremental_basis_unavailable"
    );
    let reason = error["error"]["details"]["reason"].as_str().unwrap();
    assert!(
        reason.contains(".engram/.gitattributes") && reason.contains("commit or restore"),
        "{reason}"
    );
    assert_eq!(files(&folder), before_files);

    // Removing the ignored loose `.engram/.gitattributes` unblocks refresh.
    fs::remove_file(&loose_attrs).unwrap();
    let refreshed = success(sync_output(&home, &marker, "export", &folder, &export_args));
    let receipt: Value = serde_json::from_slice(&refreshed.stdout).unwrap();
    assert_eq!(receipt["route"], "incremental", "{receipt}");
    assert_eq!(receipt["written"], 1, "{receipt}");
}

#[test]
fn memory_sync_cli_export_refuses_oversized_committed_memory_blob_with_remedy() {
    let (owned, marker, home) = setup();
    let folder = data_worktree::folder(&marker);
    let data = folder.parent().unwrap();
    let export_args = ["--include-memories", "--json"];

    work(
        &home,
        &marker,
        &["remember", "Initial rule", "--key", "rule"],
    );
    work(&home, &marker, &["add", "Initial task"]);
    success(sync_output(&home, &marker, "export", &folder, &export_args));
    git(data, &["add", "--", ".engram"]);
    git(data, &["commit", "-m", "Publish initial memory and task"]);

    // Confirm the initial export so the next export takes the incremental refresh path.
    let confirmed = success(sync_output(&home, &marker, "export", &folder, &export_args));
    assert_eq!(
        serde_json::from_slice::<Value>(&confirmed.stdout).unwrap()["route"],
        "unchanged"
    );

    // Commit an oversized (>1 MiB) blob under `.engram/memories/rule/` on the
    // data branch and verify refresh export refuses with BOTH the deciding
    // per-file limit check and a concrete recovery remedy without touching files.
    let oversized_rel = ".engram/memories/rule/oversized.json";
    let oversized_path = data.join(oversized_rel);
    let oversized_body = vec![b'x'; 1024 * 1024 + 1];
    fs::write(&oversized_path, &oversized_body).unwrap();
    git(data, &["add", "--", oversized_rel]);
    git(data, &["commit", "-m", "Commit oversized memory blob"]);

    work(
        &home,
        &marker,
        &["add", "Task change after oversized commit"],
    );
    let before_files = files(&folder);
    let refused = sync_output(&home, &marker, "export", &folder, &["--include-memories"]);
    assert!(!refused.status.success());
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(
        stderr.contains(oversized_rel)
            && stderr.contains("exceeds the per-file limit of 1048576 bytes")
            && stderr
                .contains("reduce or replace that committed memory document on the data branch")
            && stderr.contains("commit the repair"),
        "{stderr}"
    );
    assert_eq!(files(&folder), before_files);

    // Restore clean committed state and verify two more reachable refusal paths:
    // 1. JSON-mode export when committed `head.json` references a missing revision
    //    preserves `memory_invalid` while carrying the key path and repair remedy.
    git(data, &["reset", "--hard", "HEAD~1"]);
    let rev_name = fs::read_dir(folder.join("memories/rule"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .find(|name| name != "head.json")
        .unwrap();
    let rev_rel = format!(".engram/memories/rule/{rev_name}");
    fs::remove_file(data.join(&rev_rel)).unwrap();
    git(data, &["add", "-A", "--", ".engram"]);
    git(
        data,
        &["commit", "-m", "Remove revision referenced by head"],
    );
    let missing_rev_out = sync_output(&home, &marker, "export", &folder, &export_args);
    assert!(!missing_rev_out.status.success());
    let missing_rev_err: Value = serde_json::from_slice(&missing_rev_out.stderr).unwrap();
    assert_eq!(missing_rev_err["error"]["code"], "memory_invalid");
    let missing_rev_reason = missing_rev_err["error"]["details"]["reason"]
        .as_str()
        .unwrap();
    assert!(
        missing_rev_reason.contains(".engram/memories/rule")
            && missing_rev_reason.contains("commit the repair"),
        "{missing_rev_reason}"
    );

    // 2. Explicit recovery (`--rebuild --include-memories --memory-recovery-basis`)
    //    with a stale `head-<uuid>.pending` after revising local memory names the
    //    staged file and concrete recovery action.
    git(data, &["reset", "--hard", "HEAD~1"]);
    let retained_basis = owned.path().join("retained-basis");
    copy_tree(&folder, &retained_basis);
    work(
        &home,
        &marker,
        &["remember", "Updated rule", "--key", "rule", "--revise"],
    );
    let pending_name = format!("head-{}.pending", uuid::Uuid::new_v4());
    let pending_rel = format!(".engram/memories/rule/{pending_name}");
    fs::write(data.join(&pending_rel), b"{\"stale\":true}\n").unwrap();
    let recovery_out = sync_output(
        &home,
        &marker,
        "export",
        &folder,
        &[
            "--rebuild",
            "--include-memories",
            "--memory-recovery-basis",
            retained_basis.to_str().unwrap(),
        ],
    );
    assert!(!recovery_out.status.success());
    let recovery_stderr = String::from_utf8_lossy(&recovery_out.stderr);
    assert!(
        recovery_stderr.contains(&pending_rel)
            && recovery_stderr.contains("pending memory head differs from recovery selection")
            && recovery_stderr.contains("restore the committed memory component from data HEAD"),
        "{recovery_stderr}"
    );

    // 3. Explicit recovery with an oversized (>1 MiB) `head-<uuid>.pending`
    //    names the staged file, byte limit, and preserve/restore remedy without
    //    mutating `.engram/`.
    fs::write(data.join(&pending_rel), &oversized_body).unwrap();
    let before_oversized_pending = files(&folder);
    let oversized_recovery_out = sync_output(
        &home,
        &marker,
        "export",
        &folder,
        &[
            "--rebuild",
            "--include-memories",
            "--memory-recovery-basis",
            retained_basis.to_str().unwrap(),
        ],
    );
    assert!(!oversized_recovery_out.status.success());
    let oversized_recovery_stderr = String::from_utf8_lossy(&oversized_recovery_out.stderr);
    assert!(
        oversized_recovery_stderr.contains(&pending_rel)
            && oversized_recovery_stderr.contains("limit 1048576 bytes")
            && oversized_recovery_stderr.contains("preserve the file outside .engram/memories/")
            && oversized_recovery_stderr
                .contains("restore the committed memory component from data HEAD"),
        "{oversized_recovery_stderr}"
    );
    assert_eq!(files(&folder), before_oversized_pending);
    fs::remove_file(data.join(&pending_rel)).unwrap();

    // 4. Committed oversized `.engram/project.json` preserves the original
    //    `Git admission output exceeded byte bound` wording (and does not switch
    //    `--json` to `memory_export_basis_invalid`) while naming the envelope
    //    path, limit, and repair remedy.
    fs::write(data.join(".engram/project.json"), &oversized_body).unwrap();
    git(data, &["add", "--", ".engram/project.json"]);
    git(data, &["commit", "-m", "Commit oversized project envelope"]);
    let envelope_out = sync_output(&home, &marker, "export", &folder, &export_args);
    assert!(!envelope_out.status.success());
    let envelope_stderr = String::from_utf8_lossy(&envelope_out.stderr);
    assert!(
        envelope_stderr.contains("Git admission output exceeded byte bound")
            && envelope_stderr.contains(".engram/project.json")
            && envelope_stderr.contains("1048576 bytes")
            && envelope_stderr.contains("commit the repair")
            && !envelope_stderr.contains("memory_export_basis_invalid"),
        "{envelope_stderr}"
    );

    // 5a. Loose oversized (>1 MiB) `.engram/.gitignore` when data HEAD has no
    //     committed `.engram/.gitignore` advises moving the loose file out of
    //     `.engram/` (NOT restoring a nonexistent committed file).
    git(data, &["reset", "--hard", "HEAD~1"]);
    fs::write(data.join(".engram/.gitignore"), &oversized_body).unwrap();
    let before_oversized_gitignore = files(&folder);
    for args in [
        &["--include-memories"][..],
        &["--include-memories", "--json"][..],
    ] {
        let gitignore_out = sync_output(&home, &marker, "export", &folder, args);
        assert!(!gitignore_out.status.success());
        let gitignore_stderr = String::from_utf8_lossy(&gitignore_out.stderr);
        assert!(
            gitignore_stderr.contains(".engram/.gitignore")
                && gitignore_stderr.contains("limit 1048576 bytes")
                && gitignore_stderr.contains("move the loose .engram/.gitignore out of .engram/")
                && !gitignore_stderr
                    .contains("restore committed .engram/.gitignore from data HEAD"),
            "{gitignore_stderr}"
        );
    }
    assert_eq!(files(&folder), before_oversized_gitignore);

    // 5b. Once `.engram/.gitignore` IS committed on data HEAD, overwriting it
    //     with an oversized loose file advises restoring the committed file.
    fs::write(data.join(".engram/.gitignore"), b"!.engram/memories/**\n").unwrap();
    git(data, &["add", "--", ".engram/.gitignore"]);
    git(data, &["commit", "-m", "Commit memory ignore policy"]);
    fs::write(data.join(".engram/.gitignore"), &oversized_body).unwrap();
    let committed_gitignore_out =
        sync_output(&home, &marker, "export", &folder, &["--include-memories"]);
    assert!(!committed_gitignore_out.status.success());
    let committed_gitignore_stderr = String::from_utf8_lossy(&committed_gitignore_out.stderr);
    assert!(
        committed_gitignore_stderr.contains(".engram/.gitignore")
            && committed_gitignore_stderr.contains("limit 1048576 bytes")
            && committed_gitignore_stderr
                .contains("restore committed .engram/.gitignore from data HEAD"),
        "{committed_gitignore_stderr}"
    );
    git(data, &["checkout", "--", ".engram/.gitignore"]);

    // 6. Oversized `project-<uuid>.pending` during explicit capability recovery
    //    names the staged file, numeric limit, and recovery action (keeping
    //    `task_sync_destination_file_limit` in `--json` mode).
    let pending_cap_name = format!("project-{}.pending", uuid::Uuid::new_v4());
    let pending_cap_rel = format!(".engram/{pending_cap_name}");
    fs::write(data.join(&pending_cap_rel), &oversized_body).unwrap();
    let cap_out = sync_output(
        &home,
        &marker,
        "export",
        &folder,
        &[
            "--rebuild",
            "--include-memories",
            "--memory-recovery-basis",
            retained_basis.to_str().unwrap(),
            "--json",
        ],
    );
    assert!(!cap_out.status.success());
    let cap_err: Value = serde_json::from_slice(&cap_out.stderr).unwrap();
    assert_eq!(cap_err["error"]["code"], "task_sync_destination_file_limit");
    let cap_reason = cap_err["error"]["details"]["reason"].as_str().unwrap();
    assert!(
        cap_reason.contains(&pending_cap_rel)
            && cap_reason.contains("1048576 bytes")
            && cap_reason.contains("restore the committed .engram/ folder from data HEAD"),
        "{cap_reason}"
    );
    fs::remove_file(data.join(&pending_cap_rel)).unwrap();

    // 7. Oversized `head.json` inside the caller-supplied `--memory-recovery-basis`
    //    reports the actual retained basis path and basis-replacement remedy
    //    (not `.engram/` or restoring the live worktree).
    let bad_retained = owned.path().join("bad-retained-basis");
    copy_tree(&retained_basis, &bad_retained);
    fs::write(
        bad_retained.join("memories/rule/head.json"),
        &oversized_body,
    )
    .unwrap();
    let bad_basis_out = sync_output(
        &home,
        &marker,
        "export",
        &folder,
        &[
            "--rebuild",
            "--include-memories",
            "--memory-recovery-basis",
            bad_retained.to_str().unwrap(),
        ],
    );
    assert!(!bad_basis_out.status.success());
    let bad_basis_stderr = String::from_utf8_lossy(&bad_basis_out.stderr);
    let bad_basis_expected = format!("{}/memories/rule/head.json", bad_retained.display());
    assert!(
        bad_basis_stderr.contains(&bad_basis_expected)
            && bad_basis_stderr.contains("provide an intact --memory-recovery-basis copy")
            && !bad_basis_stderr.contains(".engram/memories/rule/head.json"),
        "{bad_basis_stderr}"
    );

    // 7b. A retained recovery basis whose `project.json` passes `read_basis`
    //     (`memory_profile` + `project.project_id` + matching memories) but
    //     omits `folder_exchange` fails typed capability-recovery parsing with
    //     `work_invalid`, preserving the typed parse reason, the exact retained
    //     `project.json` path, and the intact-basis remedy.
    let bad_envelope_retained = owned.path().join("bad-envelope-retained");
    copy_tree(&retained_basis, &bad_envelope_retained);
    let mut retained_project_doc: Value =
        serde_json::from_slice(&fs::read(bad_envelope_retained.join("project.json")).unwrap())
            .unwrap();
    retained_project_doc
        .as_object_mut()
        .unwrap()
        .remove("folder_exchange");
    fs::write(
        bad_envelope_retained.join("project.json"),
        serde_json::to_vec_pretty(&retained_project_doc).unwrap(),
    )
    .unwrap();
    let pending_cap_for_parse = format!("project-{}.pending", uuid::Uuid::new_v4());
    let pending_cap_for_parse_path = folder.join(&pending_cap_for_parse);
    fs::write(&pending_cap_for_parse_path, b"{").unwrap();
    // Ordinary retry without `--memory-recovery-basis` must print a valid
    // recovery command including the required `DIRECTORY` positional argument.
    let pending_retry_out = sync_output(&home, &marker, "export", &folder, &export_args);
    assert!(!pending_retry_out.status.success());
    let pending_retry_err: Value = serde_json::from_slice(&pending_retry_out.stderr).unwrap();
    let pending_retry_reason = pending_retry_err["error"]["details"]["reason"]
        .as_str()
        .unwrap();
    assert!(
        pending_retry_reason.contains(
            "`engram task-sync export DIRECTORY --include-memories --memory-recovery-basis OWN_EXPORT`"
        ),
        "{pending_retry_reason}"
    );
    let bad_envelope_out = sync_output(
        &home,
        &marker,
        "export",
        &folder,
        &[
            "--rebuild",
            "--include-memories",
            "--memory-recovery-basis",
            bad_envelope_retained.to_str().unwrap(),
            "--json",
        ],
    );
    assert!(!bad_envelope_out.status.success());
    let bad_envelope_err: Value = serde_json::from_slice(&bad_envelope_out.stderr).unwrap();
    assert_eq!(bad_envelope_err["error"]["code"], "work_invalid");
    let bad_envelope_reason = bad_envelope_err["error"]["details"]["reason"]
        .as_str()
        .unwrap();
    let bad_envelope_path = format!("{}/project.json", bad_envelope_retained.display());
    assert!(
        bad_envelope_reason.contains("folder_exchange")
            && bad_envelope_reason.contains(&bad_envelope_path)
            && bad_envelope_reason.contains(
                "provide an intact --memory-recovery-basis copy with a valid project.json"
            ),
        "{bad_envelope_reason}"
    );
    fs::remove_file(&pending_cap_for_parse_path).unwrap();

    // 8. Replacing `.engram` with a committed regular file fails at initial
    //    folder admission naming the path and directory recovery remedy.
    fs::remove_dir_all(&folder).unwrap();
    fs::write(&folder, b"not a directory").unwrap();
    git(data, &["add", "-A", "--", ".engram"]);
    git(data, &["commit", "-m", "Commit non-directory .engram"]);
    let bad_root_out = sync_output(&home, &marker, "export", &folder, &["--include-memories"]);
    assert!(!bad_root_out.status.success());
    let bad_root_stderr = String::from_utf8_lossy(&bad_root_out.stderr);
    assert!(
        bad_root_stderr.contains(".engram must be an ordinary directory")
            && bad_root_stderr
                .contains("replace the non-directory .engram entry with an ordinary directory"),
        "{bad_root_stderr}"
    );
}

#[test]
fn memory_sync_cli_committed_imports_preserve_git_memory_bodies() {
    let (owned, marker, source) = setup();
    let target = owned.path().join("second-home");
    let project = ProjectId("memory-cli-fixture".into());
    task_sync_opt_in::enable(&target, &project.0);
    success(command(&target, &marker).arg("init").output().unwrap());
    let folder = data_worktree::folder(&marker);
    let data = folder.parent().unwrap();
    for (route, key, body) in [
        ("enrol", "first", "First rule with $Id$"),
        ("incremental", "second", "Second rule with $Id$"),
    ] {
        if route == "enrol" {
            work(&source, &marker, &["remember", body, "--key", key]);
            success(sync_output(
                &source,
                &marker,
                "export",
                &folder,
                &["--include-memories", "--json"],
            ));
            fs::write(folder.join(".gitattributes"), "memories/*/*.json ident\n").unwrap();
        } else {
            // Publish the new key and task independently, then add them to
            // the receiver's Git branch as a peer change.
            let (_peer, peer_marker, peer_home) = setup();
            let peer_folder = data_worktree::folder(&peer_marker);
            work(&peer_home, &peer_marker, &["remember", body, "--key", key]);
            work(
                &peer_home,
                &peer_marker,
                &["add", "A task beside the second rule"],
            );
            success(sync_output(
                &peer_home,
                &peer_marker,
                "export",
                &peer_folder,
                &["--include-memories", "--json"],
            ));
            let memory_dir = Path::new("memories").join(key);
            copy_tree(&peer_folder.join(&memory_dir), &folder.join(&memory_dir));
            let tasks = folder.join("tasks");
            fs::create_dir_all(&tasks).unwrap();
            for entry in fs::read_dir(peer_folder.join("tasks")).unwrap() {
                let entry = entry.unwrap();
                fs::copy(entry.path(), tasks.join(entry.file_name())).unwrap();
            }
        }
        git(data, &["add", "--", ".engram"]);
        git(data, &["commit", "-m", "Publish a memory"]);

        let revision = fs::read_dir(folder.join("memories").join(key))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .find(|name| name != "head.json")
            .unwrap();
        let relative = format!(".engram/memories/{key}/{revision}");
        let path = data.join(&relative);
        fs::remove_file(&path).unwrap();
        git(data, &["checkout", "--", &relative]);
        assert!(fs::read_to_string(&path).unwrap().contains("$Id: "));

        let mut args = vec!["--include-memories", "--json"];
        if route == "enrol" {
            args.push("--empty-basis");
        }
        let imported = success(sync_output(&target, &marker, "import", &folder, &args));
        let receipt: Value = serde_json::from_slice(&imported.stdout).unwrap();
        assert_eq!(receipt["route"], route, "{receipt}");
        if route == "incremental" {
            assert_eq!(receipt["task_count"], 1, "{receipt}");
        }
        assert!(
            receipt["memories"]
                .as_array()
                .unwrap()
                .iter()
                .any(|memory| memory["key"] == key && memory["status"] == "applied"),
            "{receipt}"
        );

        let memory = success(
            command(&target, &marker)
                .args([
                    "work",
                    "--actor-id",
                    "memory-fixture",
                    "--session-id",
                    "memory-session",
                    "memories",
                    key,
                    "--full",
                    "--json",
                ])
                .output()
                .unwrap(),
        );
        let memory: Value = serde_json::from_slice(&memory.stdout).unwrap();
        assert_eq!(memory["body"], body);
    }
}

#[test]
fn memory_sync_cli_bootstrap_requires_an_ordinary_committed_memory_file() {
    let (owned, marker, source) = setup();
    let target = owned.path().join("second-home");
    let project = ProjectId("memory-cli-fixture".into());
    task_sync_opt_in::enable(&target, &project.0);
    success(command(&target, &marker).arg("init").output().unwrap());
    let folder = data_worktree::folder(&marker);
    let data = folder.parent().unwrap();
    work(
        &source,
        &marker,
        &["remember", "first rule", "--key", "first"],
    );
    success(sync_output(
        &source,
        &marker,
        "export",
        &folder,
        &["--include-memories", "--json"],
    ));
    let head = ".engram/memories/first/head.json";
    git(data, &["config", "core.filemode", "false"]);
    git(data, &["add", "--", ".engram"]);
    git(data, &["update-index", "--chmod=+x", "--", head]);
    git(
        data,
        &["commit", "-m", "Publish memory with an executable head"],
    );
    let import = || {
        sync_output(
            &target,
            &marker,
            "import",
            &folder,
            &["--include-memories", "--empty-basis", "--json"],
        )
    };
    let refused = import();
    assert!(!refused.status.success());
    let store = SqliteStore::open(project_database_path(&target, &project)).unwrap();
    assert!(
        store
            .project_memory_sync_head(&project, "first")
            .unwrap()
            .is_none()
    );
    drop(store);

    git(data, &["update-index", "--chmod=-x", "--", head]);
    git(
        data,
        &["commit", "-m", "Correct the committed memory file mode"],
    );
    let imported = success(import());
    let receipt: Value = serde_json::from_slice(&imported.stdout).unwrap();
    assert_eq!(receipt["route"], "enrol", "{receipt}");
    let store = SqliteStore::open(project_database_path(&target, &project)).unwrap();
    assert!(
        store
            .project_memory_sync_head(&project, "first")
            .unwrap()
            .is_some()
    );
}

#[test]
fn memory_sync_cli_bootstrap_refuses_ignored_memories_before_and_after_first_commit() {
    let (owned, marker, source) = setup();
    let receiver = owned.path().join("receiver-home");
    let project = ProjectId("memory-cli-fixture".into());
    task_sync_opt_in::enable(&receiver, &project.0);
    success(command(&receiver, &marker).arg("init").output().unwrap());
    let folder = data_worktree::folder(&marker);
    let data = folder.parent().unwrap();
    for (key, body) in [("first", "Published rule"), ("second", "Loose rule")] {
        work(&source, &marker, &["remember", body, "--key", key]);
    }
    success(sync_output(
        &source,
        &marker,
        "export",
        &folder,
        &["--include-memories", "--json"],
    ));
    let excludes = owned.path().join("ignore-bootstrap-memory");
    git(
        data,
        &["config", "core.excludesFile", excludes.to_str().unwrap()],
    );
    let import = || {
        sync_output(
            &receiver,
            &marker,
            "import",
            &folder,
            &["--include-memories", "--empty-basis", "--json"],
        )
    };
    let database = project_database_path(&receiver, &project);
    let assert_ignored = |rule| {
        fs::write(&excludes, rule).unwrap();
        git(
            data,
            &["check-ignore", "--", ".engram/memories/second/head.json"],
        );
        let error = refusal_json(&import());
        assert_eq!(error["error"]["code"], "task_sync_commit_context_required");
        let store = SqliteStore::open(&database).unwrap();
        for key in ["first", "second"] {
            assert!(
                store
                    .project_memory_sync_head(&project, key)
                    .unwrap()
                    .is_none()
            );
        }
    };
    // Git can report the ignored parent rather than the selected memory path.
    assert_ignored("/.engram/\n");
    fs::write(&excludes, "").unwrap();
    git(
        data,
        &[
            "add",
            "--",
            ".engram/project.json",
            ".engram/memories/first",
        ],
    );
    git(data, &["commit", "-m", "Publish the first memory only"]);
    assert_ignored("/.engram/memories/second/\n");

    fs::write(excludes, "").unwrap();
    git(data, &["add", "--", ".engram/memories/second"]);
    git(data, &["commit", "-m", "Publish the second memory"]);
    let receipt: Value = serde_json::from_slice(&success(import()).stdout).unwrap();
    assert_eq!(receipt["route"], "enrol");
    let store = SqliteStore::open(database).unwrap();
    for key in ["first", "second"] {
        assert!(
            store
                .project_memory_sync_head(&project, key)
                .unwrap()
                .is_some()
        );
    }
}

#[test]
fn memory_sync_cli_loose_bootstrap_names_combined_saved_basis() {
    let (_source, source_marker, source) = setup();
    let (_target, marker, home) = setup();
    work(&source, &source_marker, &["add", "Shared task"]);
    work(
        &source,
        &source_marker,
        &["remember", "Shared rule", "--key", "rule"],
    );
    let args = ["--include-memories", "--json"];
    let source_folder = data_worktree::folder(&source_marker);
    success(sync_output(
        &source,
        &source_marker,
        "export",
        &source_folder,
        &args,
    ));
    let folder = data_worktree::folder(&marker);
    data_worktree::clear(&marker);
    copy_tree(&source_folder, &folder);
    let checkout = folder.parent().unwrap();
    let refused = refusal_json(&sync_output(&home, &marker, "import", &folder, &args));
    assert_eq!(
        refused["error"]["code"],
        "task_sync_incremental_basis_unavailable"
    );
    let reason = refused["error"]["details"]["reason"].as_str().unwrap();
    assert!(
        reason.contains("`engram task-sync import DIRECTORY --rebuild --basis OWN_EXPORT/project.json --include-memories`"),
        "{reason}"
    );
    let (_populated, populated_marker, populated_home) = setup();
    work(&populated_home, &populated_marker, &["add", "Local task"]);
    let populated_folder = data_worktree::folder(&populated_marker);
    data_worktree::clear(&populated_marker);
    copy_tree(&source_folder, &populated_folder);
    let refused = refusal_json(&sync_output(
        &populated_home,
        &populated_marker,
        "import",
        &populated_folder,
        &["--include-memories", "--empty-basis", "--json"],
    ));
    assert_eq!(
        refused["error"]["code"],
        "task_sync_incremental_basis_unavailable"
    );
    let reason = refused["error"]["details"]["reason"].as_str().unwrap();
    assert!(reason.contains("empty project"), "{reason}");
    assert!(
        reason.contains("`engram task-sync import DIRECTORY --rebuild --basis OWN_EXPORT/project.json --include-memories`"),
        "{reason}"
    );
    let imported = success(sync_output(
        &home,
        &marker,
        "import",
        &folder,
        &["--include-memories", "--empty-basis", "--json"],
    ));
    let receipt: Value = serde_json::from_slice(&imported.stdout).unwrap();
    assert_eq!(receipt["route"], "enrol-unbound");
    git(checkout, &["add", "--", ".engram"]);
    git(checkout, &["commit", "-m", "Commit the received folder"]);
    let head = combined_folder_head(&home);
    let before = files(&folder);

    let refused = refusal_json(&sync_output(&home, &marker, "export", &folder, &args));
    assert_eq!(
        refused["error"]["code"],
        "task_sync_incremental_basis_unavailable"
    );
    let reason = refused["error"]["details"]["reason"].as_str().unwrap();
    assert!(
        reason.contains("`engram task-sync export DIRECTORY --rebuild --include-memories`"),
        "{reason}"
    );
    assert_eq!(combined_folder_head(&home), head);
    assert_eq!(files(&folder), before);

    let refused = refusal_json(&sync_output(&home, &marker, "import", &folder, &args));
    assert_eq!(
        refused["error"]["code"],
        "task_sync_incremental_basis_unavailable"
    );
    let reason = refused["error"]["details"]["reason"].as_str().unwrap();
    assert!(
        reason.contains("`engram task-sync import DIRECTORY --rebuild --basis OWN_EXPORT/project.json --include-memories`"),
        "{reason}"
    );
    assert_eq!(combined_folder_head(&home), head);
    assert_eq!(files(&folder), before);
}

#[test]
fn memory_sync_cli_divergent_planning_names_combined_confirmation() {
    let (_owned, marker, home) = setup();
    work(&home, &marker, &["add", "Shared task"]);
    let folder = data_worktree::folder(&marker);
    let checkout = folder.parent().unwrap();
    let args = ["--include-memories", "--json"];
    success(sync_output(&home, &marker, "export", &folder, &args));
    git(checkout, &["add", "--", ".engram"]);
    git(checkout, &["commit", "-m", "Publish the combined folder"]);
    success(sync_output(&home, &marker, "export", &folder, &args));

    let path = fs::read_dir(folder.join("tasks"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let id = path.file_stem().unwrap().to_str().unwrap();
    work(&home, &marker, &["update", id, "--title", "Local edit"]);
    let mut task: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    task["title"] = "Peer edit".into();
    fs::write(&path, serde_json::to_vec_pretty(&task).unwrap()).unwrap();
    git(checkout, &["add", "--", ".engram/tasks"]);
    git(checkout, &["commit", "-m", "Receive a task edit"]);
    let head = combined_folder_head(&home);
    let before = files(&folder);

    let refused = refusal_json(&sync_output(&home, &marker, "import", &folder, &args));
    assert_eq!(refused["error"]["code"], "task_sync_divergent_planning");
    let reason = refused["error"]["details"]["reason"].as_str().unwrap();
    assert!(
        reason.contains("`engram task-sync export DIRECTORY --include-memories`"),
        "{reason}"
    );
    assert_eq!(combined_folder_head(&home), head);
    assert_eq!(files(&folder), before);
}

fn git_trace_starts(trace: &Path) -> Vec<Vec<String>> {
    fs::read_to_string(trace)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|record| {
            record["event"] == "start" && !record["sid"].as_str().unwrap().contains('/')
        })
        .map(|record| serde_json::from_value(record["argv"].clone()).unwrap())
        .collect()
}

fn count_full_admissions(starts: &[Vec<String>]) -> (usize, usize, usize) {
    let check_ignore = starts
        .iter()
        .filter(|argv| {
            argv.iter().any(|arg| arg == "check-ignore")
                && argv.iter().any(|arg| arg == ".engram-data")
        })
        .count();
    let status_v2 = starts
        .iter()
        .filter(|argv| argv.iter().any(|arg| arg == "--porcelain=v2"))
        .count();
    let sparse_and_filter_config = starts
        .iter()
        .filter(|argv| {
            argv.iter().any(|arg| arg == "config")
                && argv.iter().any(|arg| arg.contains("core\\.sparsecheckout"))
        })
        .count();
    (check_ignore, status_v2, sparse_and_filter_config)
}

fn count_head_revalidations(starts: &[Vec<String>]) -> usize {
    starts
        .iter()
        .filter(|argv| {
            argv.iter().any(|arg| arg == "rev-parse")
                && argv.iter().any(|arg| arg == "--symbolic-full-name")
                && !argv.iter().any(|arg| arg == "--show-toplevel")
        })
        .count()
}

#[test]
fn memory_sync_cli_command_admits_once_on_success_and_refusal_without_unrelated_file_growth() {
    let (owned, marker, home) = setup();
    let peer_home = owned.path().join("peer-home");
    task_sync_opt_in::enable(&peer_home, "memory-cli-fixture");
    success(command(&peer_home, &marker).arg("init").output().unwrap());

    work(&home, &marker, &["add", "initial task"]);
    work(
        &home,
        &marker,
        &["remember", "line one\nline two", "--key", "rule"],
    );
    let folder = data_worktree::folder(&marker);
    let data = folder.parent().unwrap();
    let export_args = ["--include-memories", "--json"];
    success(sync_output(&home, &marker, "export", &folder, &export_args));
    git(data, &["add", "--", ".engram"]);
    git(data, &["commit", "-m", "Record initial combined state"]);
    // Confirm the initial bootstrap commit before measuring ordinary commands.
    success(sync_output(&home, &marker, "export", &folder, &export_args));

    let trace_command = |label: &str, store_home: &Path, subcommand: &str, extra: &[&str]| {
        let trace = owned.path().join(format!("{label}.trace.json"));
        let trace = engram::task_sync::git::plain_path(&trace).unwrap();
        let output = command(store_home, &marker)
            .env("GIT_TRACE2_EVENT", &trace)
            .env_remove("GIT_TRACE2_PARENT_SID")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", owned.path().join(".gitconfig-absent"))
            .args([
                "task-sync",
                "--actor-id",
                "operator",
                "--session-id",
                "sync-operator",
                subcommand,
            ])
            .arg(&folder)
            .args(extra)
            .output()
            .unwrap();
        let starts = git_trace_starts(&trace);
        assert!(!starts.is_empty(), "{label}: Git produced no start records");
        // One full data-worktree admission per command: one ignore check, one
        // porcelain v2 checkout status, and one sparse/filter config query.
        assert_eq!(
            count_full_admissions(&starts),
            (1, 1, 1),
            "{label}: expected exactly one command admission: {starts:?}"
        );
        (output, starts)
    };

    let code = marker.parent().unwrap();
    let files_refs = !code.join(".git/reftable").exists();
    // Unignore `unrelated/` in the code checkout so unrelated file growth adds
    // real tracked and untracked unignored files, not ignored paths.
    let mut gitignore = fs::read_to_string(code.join(".gitignore")).unwrap();
    gitignore.push_str("!/unrelated/\n!/unrelated/**\n");
    fs::write(code.join(".gitignore"), gitignore).unwrap();
    git(code, &["add", "--", ".gitignore"]);
    git(code, &["commit", "-m", "Allow unrelated code files"]);

    let grow_unrelated = |range: std::ops::Range<usize>| {
        let dir = code.join("unrelated");
        fs::create_dir_all(&dir).unwrap();
        for index in range {
            let kind = if index % 2 == 0 {
                "tracked"
            } else {
                "untracked"
            };
            fs::write(dir.join(format!("{kind}-{index}.rs")), "untouched\n").unwrap();
        }
        git(code, &["add", "--", "unrelated/tracked-*.rs"]);
        git(code, &["commit", "-m", "Add unrelated tracked code files"]);
    };

    // 1. Successful unchanged combined export stays constant across 200
    // unignored (tracked + untracked) code files.
    let (out, unchanged_before) = trace_command("unchanged-before", &home, "export", &export_args);
    let out = success(out);
    assert_eq!(
        serde_json::from_slice::<Value>(&out.stdout).unwrap()["route"],
        "unchanged"
    );
    grow_unrelated(0..200);
    let (out, unchanged_after) = trace_command("unchanged-after", &home, "export", &export_args);
    let out = success(out);
    assert_eq!(
        serde_json::from_slice::<Value>(&out.stdout).unwrap()["route"],
        "unchanged"
    );
    assert_eq!(unchanged_after.len(), unchanged_before.len());

    // 2. Successful changed combined export admits once and stays constant
    // across 200 additional unignored code files.
    work(&home, &marker, &["add", "second task"]);
    work(
        &home,
        &marker,
        &["remember", "revised rule", "--key", "rule", "--revise"],
    );
    let (out, changed_before) = trace_command("changed-before", &home, "export", &export_args);
    let out = success(out);
    assert_eq!(
        serde_json::from_slice::<Value>(&out.stdout).unwrap()["route"],
        "incremental"
    );
    git(data, &["add", "--", ".engram"]);
    git(data, &["commit", "-m", "Publish changed combined export"]);
    success(sync_output(&home, &marker, "export", &folder, &export_args));

    grow_unrelated(200..400);
    work(&home, &marker, &["add", "third task"]);
    work(
        &home,
        &marker,
        &["remember", "third rule", "--key", "rule", "--revise"],
    );
    let (out, changed_after) = trace_command("changed-after", &home, "export", &export_args);
    let out = success(out);
    assert_eq!(
        serde_json::from_slice::<Value>(&out.stdout).unwrap()["route"],
        "incremental"
    );
    assert_eq!(changed_after.len(), changed_before.len());
    git(data, &["add", "--", ".engram"]);
    git(
        data,
        &["commit", "-m", "Publish second changed combined export"],
    );
    success(sync_output(&home, &marker, "export", &folder, &export_args));

    // 3. Successful combined import into peer store admits once.
    let (out, import_starts) = trace_command(
        "combined-import",
        &peer_home,
        "import",
        &["--include-memories", "--empty-basis", "--json"],
    );
    let out = success(out);
    assert_eq!(
        serde_json::from_slice::<Value>(&out.stdout).unwrap()["route"],
        "enrol"
    );

    // 4. Refusal on CRLF-converted immutable revision bytes admits once,
    // leaves `.engram/` untouched, and stays constant across 200 more files.
    let revision = fs::read_dir(folder.join("memories").join("rule"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.file_name().unwrap() != "head.json")
        .unwrap();
    let converted = fs::read_to_string(&revision).unwrap().replace('\n', "\r\n");
    fs::write(&revision, converted).unwrap();
    work(&home, &marker, &["add", "task blocked by refusal"]);
    let before = files(&folder);
    let check_refusal = |label: &str| {
        let (refused, starts) = trace_command(label, &home, "export", &export_args);
        assert!(!refused.status.success());
        let error = refusal_json(&refused);
        assert_eq!(error["error"]["code"], "memory_export_component_changed");
        assert!(error.to_string().contains("CRLF"), "{error}");
        assert_eq!(files(&folder), before, "refusal must not mutate .engram/");
        starts
    };
    let refused_before = check_refusal("refused-before");
    grow_unrelated(400..600);
    let refused_after = check_refusal("refused-after");
    assert_eq!(refused_after.len(), refused_before.len());
    // Guard total Git process starts against regressions in addition to
    // admission-count and growth-invariance checks.
    let (max_unchanged, max_changed, max_import, max_refused) = if files_refs {
        (30, 30, 32, 22)
    } else {
        (33, 33, 35, 25)
    };
    assert!(
        unchanged_before.len() <= max_unchanged,
        "unchanged combined export Git starts regressed: {} > {max_unchanged}: {unchanged_before:?}",
        unchanged_before.len()
    );
    assert!(
        changed_before.len() <= max_changed,
        "changed combined export Git starts regressed: {} > {max_changed}: {changed_before:?}",
        changed_before.len()
    );
    assert!(
        import_starts.len() <= max_import,
        "combined import Git starts regressed: {} > {max_import}: {import_starts:?}",
        import_starts.len()
    );
    assert!(
        refused_before.len() <= max_refused,
        "memory refusal export Git starts regressed: {} > {max_refused}: {refused_before:?}",
        refused_before.len()
    );
    // Read-only phases reuse the command's single admission without repeating
    // head revalidations, while write/import owners still revalidate before effects.
    assert_eq!(count_head_revalidations(&refused_before), 0);
    assert_eq!(count_head_revalidations(&refused_after), 0);
    if files_refs {
        assert_eq!(count_head_revalidations(&unchanged_before), 2);
        assert_eq!(count_head_revalidations(&unchanged_after), 2);
        assert_eq!(count_head_revalidations(&changed_before), 3);
        assert_eq!(count_head_revalidations(&changed_after), 3);
        assert_eq!(count_head_revalidations(&import_starts), 2);
    } else {
        assert!(count_head_revalidations(&unchanged_before) <= 2);
        assert!(count_head_revalidations(&unchanged_after) <= 2);
        assert!(count_head_revalidations(&changed_before) <= 3);
        assert!(count_head_revalidations(&changed_after) <= 3);
        assert!(count_head_revalidations(&import_starts) <= 2);
    }
}

#[test]
fn memory_sync_cli_detached_head_and_unknown_task_entry_refusals_name_check_and_remedy() {
    let (_owned, marker, home) = setup();
    let folder = data_worktree::folder(&marker);
    let data = folder.parent().unwrap();
    let export_args = ["--include-memories", "--json"];

    work(&home, &marker, &["add", "Seed task"]);
    work(
        &home,
        &marker,
        &["remember", "Shared rule", "--key", "rule"],
    );
    success(sync_output(&home, &marker, "export", &folder, &export_args));
    git(data, &["add", "--", ".engram"]);
    git(data, &["commit", "-m", "Initial memory-bearing tip"]);
    success(sync_output(&home, &marker, "export", &folder, &export_args));

    // 1. Detached HEAD at the memory-bearing tip must name both the detached
    // branch-attachment check and a concrete reattach-and-retry remedy.
    work(&home, &marker, &["add", "Change while detached"]);
    git(data, &["checkout", "--detach", "HEAD"]);
    let before_detached = files(&folder);
    let detached = sync_output(&home, &marker, "export", &folder, &export_args);
    assert!(!detached.status.success());
    let detached_stderr = String::from_utf8_lossy(&detached.stderr);
    assert!(
        detached_stderr.contains("data worktree HEAD is detached")
            && detached_stderr.contains("not attached to the selected data branch")
            && detached_stderr.contains("expected refs/heads/engram-data")
            && detached_stderr.contains("git -C DATA_WORKTREE checkout engram-data")
            && detached_stderr.contains("`.engram-data` directory")
            && detached_stderr.contains("and retry"),
        "{detached_stderr}"
    );
    assert_eq!(files(&folder), before_detached);

    // Executing the printed reattach remedy against the selected data checkout unblocks export.
    git(data, &["checkout", "engram-data"]);
    let reattached = success(sync_output(&home, &marker, "export", &folder, &export_args));
    assert_eq!(
        serde_json::from_slice::<Value>(&reattached.stdout).unwrap()["route"],
        "incremental"
    );
    git(data, &["add", "--", ".engram"]);
    git(data, &["commit", "-m", "Commit refresh after reattaching"]);

    // 2. Combined rebuild with a tracked unknown file under `.engram/tasks/`
    // must name the offending path and direct removing it and committing the
    // removal on the data branch before retrying export.
    let stray_file = folder.join("tasks").join("stray.txt");
    fs::write(&stray_file, b"unexpected task entry\n").unwrap();
    git(data, &["add", "--", ".engram/tasks/stray.txt"]);
    git(data, &["commit", "-m", "Commit stray task entry"]);
    let before_stray = files(&folder);
    let unknown = sync_output(
        &home,
        &marker,
        "export",
        &folder,
        &["--rebuild", "--include-memories", "--json"],
    );
    assert!(!unknown.status.success());
    let unknown_error = refusal_json(&unknown);
    assert_eq!(
        unknown_error["error"]["code"], "task_sync_destination_unknown_entry",
        "{unknown_error}"
    );
    let unknown_reason = unknown_error["error"]["details"]["reason"]
        .as_str()
        .unwrap();
    assert!(
        unknown_reason.contains(".engram/tasks/stray.txt")
            && unknown_reason.contains("remove or move")
            && unknown_reason.contains("commit the removal on the data branch if it is tracked")
            && unknown_reason.contains("retry export"),
        "{unknown_reason}"
    );
    assert_eq!(files(&folder), before_stray);

    // Removing the offending tracked entry and committing the removal unblocks rebuild.
    git(data, &["rm", "--", ".engram/tasks/stray.txt"]);
    git(data, &["commit", "-m", "Remove stray task entry"]);
    let rebuilt = success(sync_output(
        &home,
        &marker,
        "export",
        &folder,
        &["--rebuild", "--include-memories", "--json"],
    ));
    assert_eq!(
        serde_json::from_slice::<Value>(&rebuilt.stdout).unwrap()["route"],
        "rebuild"
    );
}

#[test]
fn memory_sync_cli_obstructed_folder_lock_and_journal_refusals_name_check_and_remedy() {
    let (_owned, marker, home) = setup();
    let folder = data_worktree::folder(&marker);
    let data = folder.parent().unwrap();
    let export_args = ["--include-memories", "--json"];

    work(&home, &marker, &["add", "Seed task"]);
    work(
        &home,
        &marker,
        &["remember", "Shared rule", "--key", "rule"],
    );
    success(sync_output(&home, &marker, "export", &folder, &export_args));
    git(data, &["add", "--", ".engram"]);
    git(data, &["commit", "-m", "Initial memory-bearing tip"]);
    success(sync_output(&home, &marker, "export", &folder, &export_args));

    let git_dir_out = std::process::Command::new("git")
        .current_dir(data)
        .args(["rev-parse", "--path-format=absolute", "--git-dir"])
        .output()
        .unwrap();
    assert!(git_dir_out.status.success());
    let data_git_dir =
        std::path::PathBuf::from(String::from_utf8(git_dir_out.stdout).unwrap().trim());

    work(
        &home,
        &marker,
        &["add", "Change blocked by lock obstruction"],
    );

    // 1. A directory obstructing `engram-task-sync-folder.lock` must name the
    // task-sync folder publication lock, the obstructed path, the confirmed
    // non-file obstruction, and the remedy to move or remove it and retry,
    // without mutating `.engram/`.
    let folder_lock = data_git_dir.join("engram-task-sync-folder.lock");
    if folder_lock.exists() {
        fs::remove_file(&folder_lock).unwrap();
    }
    fs::create_dir(&folder_lock).unwrap();
    let before_lock = files(&folder);
    let obstructed_lock = sync_output(&home, &marker, "export", &folder, &export_args);
    assert!(!obstructed_lock.status.success());
    let lock_stderr = String::from_utf8_lossy(&obstructed_lock.stderr);
    assert!(
        lock_stderr.contains("task-sync folder publication lock")
            && lock_stderr.contains("engram-task-sync-folder.lock")
            && lock_stderr.contains("obstructed by a non-file entry")
            && lock_stderr.contains("move or remove that obstruction")
            && lock_stderr.contains("retry"),
        "{lock_stderr}"
    );
    assert_eq!(files(&folder), before_lock);
    fs::remove_dir(&folder_lock).unwrap();

    // 2. A directory obstructing the unowned export journal slot must name the
    // journal check, obstructed path, and move/remove remedy, leaving `.engram/` intact.
    let unowned_journal = data_git_dir.join("engram-task-sync-folder-write.json");
    fs::create_dir(&unowned_journal).unwrap();
    let before_journal = files(&folder);
    let obstructed_journal = sync_output(&home, &marker, "export", &folder, &export_args);
    assert!(!obstructed_journal.status.success());
    let journal_stderr = String::from_utf8_lossy(&obstructed_journal.stderr);
    assert!(
        journal_stderr.contains("unowned export journal")
            && journal_stderr.contains("engram-task-sync-folder-write.json")
            && journal_stderr.contains("move or remove the non-file obstruction")
            && journal_stderr.contains("retry"),
        "{journal_stderr}"
    );
    assert_eq!(files(&folder), before_journal);
    fs::remove_dir(&unowned_journal).unwrap();

    // 3. A regular file obstructing `engram-task-sync-folder-staging` must name
    // the export journal staging directory check, the obstructed path, and the
    // remedy to move or remove it and retry, leaving `.engram/` and the file intact.
    let staging = data_git_dir.join("engram-task-sync-folder-staging");
    if staging.is_dir() {
        fs::remove_dir_all(&staging).unwrap();
    } else if staging.exists() {
        fs::remove_file(&staging).unwrap();
    }
    fs::write(&staging, b"obstructing staging file").unwrap();
    let before_staging = files(&folder);
    let obstructed_staging = sync_output(&home, &marker, "export", &folder, &export_args);
    assert!(!obstructed_staging.status.success());
    let staging_stderr = String::from_utf8_lossy(&obstructed_staging.stderr);
    assert!(
        staging_stderr.contains("export journal staging directory check")
            && staging_stderr.contains("engram-task-sync-folder-staging")
            && staging_stderr.contains("must be an ordinary directory")
            && staging_stderr.contains("move or remove the obstruction")
            && staging_stderr.contains("retry"),
        "{staging_stderr}"
    );
    assert_eq!(files(&folder), before_staging);
    assert_eq!(fs::read(&staging).unwrap(), b"obstructing staging file");
    fs::remove_file(&staging).unwrap();

    // 4. Removing the obstructions unblocks the exact same combined refresh export.
    let refreshed = success(sync_output(&home, &marker, "export", &folder, &export_args));
    assert_eq!(
        serde_json::from_slice::<Value>(&refreshed.stdout).unwrap()["route"],
        "incremental"
    );
}

const RECONCILE_SYNC_PROJECT: &str = "memory-reconcile-sync-fixture";

struct ReconcileSyncHost {
    home: std::path::PathBuf,
    marker: std::path::PathBuf,
}

impl ReconcileSyncHost {
    fn new(root: &Path, name: &str) -> Self {
        let checkout = root.join(name);
        fs::create_dir(&checkout).unwrap();
        let marker = checkout.join(".engram-project");
        fs::write(&marker, format!("{RECONCILE_SYNC_PROJECT}\n")).unwrap();
        data_worktree::initialize(&marker);
        let home = root.join(format!("home-{name}"));
        task_sync_opt_in::enable(&home, RECONCILE_SYNC_PROJECT);
        let db = project_database_path(&home, &ProjectId(RECONCILE_SYNC_PROJECT.into()));
        fs::create_dir_all(db.parent().unwrap()).unwrap();
        drop(SqliteStore::open(&db).unwrap());
        Self { home, marker }
    }

    fn checkout(&self) -> &Path {
        self.marker.parent().unwrap()
    }

    fn data(&self) -> std::path::PathBuf {
        self.checkout().join(".engram-data")
    }

    fn folder(&self) -> std::path::PathBuf {
        data_worktree::folder(&self.marker)
    }

    fn store(&self) -> SqliteStore {
        let db = project_database_path(&self.home, &ProjectId(RECONCILE_SYNC_PROJECT.into()));
        SqliteStore::open(db).unwrap()
    }

    fn work(&self, args: &[&str]) {
        work(&self.home, &self.marker, args);
    }

    fn receipt(&self, operation: &str, extra: &[&str]) -> Value {
        let mut args = extra.to_vec();
        args.push("--json");
        let out = success(sync_output(
            &self.home,
            &self.marker,
            operation,
            &self.folder(),
            &args,
        ));
        serde_json::from_slice(&out.stdout).unwrap()
    }

    fn commit(&self, message: &str) {
        let data = self.data();
        git(&data, &["add", ".engram"]);
        git(&data, &["commit", "-m", message]);
    }

    fn head(&self) -> String {
        git_text(&self.data(), &["rev-parse", "HEAD"])
    }

    fn run_cli_sync(&self, extra: &[&str]) -> Output {
        command(&self.home, &self.marker)
            .args([
                "task-sync",
                "--actor-id",
                "operator",
                "--session-id",
                "sync-operator",
                "sync",
                "--json",
            ])
            .args(extra)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env(
                "GIT_CONFIG_GLOBAL",
                self.checkout().join(".gitconfig-absent"),
            )
            .output()
            .unwrap()
    }

    fn active_memories(&self) -> BTreeMap<String, String> {
        let project = ProjectId(RECONCILE_SYNC_PROJECT.into());
        let (session, actor) = reconcile_read_context();
        let store = self.store();
        store
            .project_memories(&project, &session, &actor, None, None)
            .unwrap()
            .memories
            .into_iter()
            .map(|entry| {
                let full = store
                    .project_memory_full(&project, &session, &actor, &entry.key, None)
                    .unwrap();
                (entry.key, full.body)
            })
            .collect()
    }

    fn active_revisions(&self) -> BTreeMap<String, u64> {
        let project = ProjectId(RECONCILE_SYNC_PROJECT.into());
        let (session, actor) = reconcile_read_context();
        self.store()
            .project_memories(&project, &session, &actor, None, None)
            .unwrap()
            .memories
            .into_iter()
            .map(|entry| (entry.key, entry.revision))
            .collect()
    }

    fn task_plan(&self) -> Vec<engram::task_sync::TaskDocument> {
        let project = ProjectId(RECONCILE_SYNC_PROJECT.into());
        let profile = ExportProfile {
            include_notes: false,
            origin_machine: None,
        };
        self.store()
            .export_task_sync_folder(&project, &profile)
            .unwrap()
            .tree
            .tasks
    }
}

fn reconcile_read_context() -> (engram::SessionId, engram::ActorContext) {
    let session = engram::SessionId("memory-session".into());
    let actor = engram::ActorContext {
        actor_id: "memory-fixture".into(),
        actor_kind: "agent".into(),
        assurance: engram::domain::AssuranceLevel::Asserted,
        run_id: None,
        session_id: Some(session.clone()),
        source_tool: Some("test".into()),
        source_skill: None,
        provenance_chain: Vec::new(),
        reason: "inspect converged project memories".into(),
    };
    (session, actor)
}

fn git_text(dir: &Path, args: &[&str]) -> String {
    String::from_utf8(data_worktree::git(dir, args))
        .unwrap()
        .trim()
        .to_owned()
}

fn setup_reconciled_three_host_fixture(
    root: &Path,
) -> (
    ReconcileSyncHost,
    ReconcileSyncHost,
    ReconcileSyncHost,
    String,
) {
    let remote = root.join("origin.git");
    fs::create_dir(&remote).unwrap();
    git(&remote, &["init", "--bare", "--template="]);

    let host_a = ReconcileSyncHost::new(root, "host-a");
    let host_b = ReconcileSyncHost::new(root, "host-b");
    let host_c = ReconcileSyncHost::new(root, "host-c");
    for host in [&host_a, &host_b, &host_c] {
        git(
            host.checkout(),
            &["remote", "add", "origin", remote.to_str().unwrap()],
        );
    }

    let project = ProjectId(RECONCILE_SYNC_PROJECT.into());

    host_a.work(&["add", "Shared task alpha"]);
    host_a.work(&["add", "Shared task beta"]);
    host_a.work(&["remember", "shared base", "--key", "rule"]);
    host_a.work(&["remember", "untouched memory", "--key", "other"]);
    host_a.work(&["remember", "retired before merge", "--key", "retired-rule"]);
    host_a.work(&["forget", "retired-rule"]);

    assert_eq!(
        host_a.receipt("export", &["--include-memories"])["route"],
        "bootstrap"
    );
    host_a.commit("Seed tasks and memories");
    host_a.receipt("import", &["--include-memories"]);
    git(&host_a.data(), &["push", "origin", "engram-data"]);

    for host in [&host_b, &host_c] {
        let data = host.data();
        git(&data, &["fetch", "origin", "engram-data"]);
        git(&data, &["merge", "--ff-only", "FETCH_HEAD"]);
        host.receipt("import", &["--empty-basis", "--include-memories"]);
    }

    let common_rule = host_a
        .store()
        .export_project_memory_sync(&project, &BTreeMap::new())
        .unwrap()
        .keys["rule"]
        .clone();

    host_a.work(&["remember", "side A", "--key", "rule", "--revise"]);
    let side_a = host_a
        .store()
        .export_project_memory_sync(
            &project,
            &BTreeMap::from([("rule".into(), common_rule.clone())]),
        )
        .unwrap()
        .keys["rule"]
        .clone();
    host_a.receipt("export", &["--include-memories"]);
    host_a.commit("Host A edits rule");
    host_a.receipt("import", &["--include-memories"]);
    git(&host_a.data(), &["push", "origin", "engram-data"]);

    host_b.work(&["remember", "side B draft", "--key", "rule", "--revise"]);
    host_b.work(&["remember", "side B final", "--key", "rule", "--revise"]);
    let side_b = host_b
        .store()
        .export_project_memory_sync(
            &project,
            &BTreeMap::from([("rule".into(), common_rule.clone())]),
        )
        .unwrap()
        .keys["rule"]
        .clone();

    host_a.work(&["remember", "merged A and B", "--key", "rule", "--revise"]);
    let author_merge_file = root.join("author-merge.json");
    fs::write(
        &author_merge_file,
        serde_json::to_vec(&BTreeMap::from([(
            "rule".to_owned(),
            engram::task_sync::memories::ImportOptions {
                merge: Some(engram::task_sync::memories::MergeInputs {
                    common: Some(common_rule.clone()),
                    local: side_a.clone(),
                    incoming: side_b.clone(),
                }),
                ..engram::task_sync::memories::ImportOptions::default()
            },
        )]))
        .unwrap(),
    )
    .unwrap();
    host_a.receipt(
        "export",
        &[
            "--include-memories",
            "--memory-resolution",
            author_merge_file.to_str().unwrap(),
        ],
    );
    host_a.commit("Compared merge of rule");
    host_a.receipt("import", &["--include-memories"]);
    let merged_tip = host_a.head();
    git(&host_a.data(), &["push", "origin", "engram-data"]);

    let peer_merge_file = root.join("peer-merge.json");
    fs::write(
        &peer_merge_file,
        serde_json::to_vec(&BTreeMap::from([(
            "rule".to_owned(),
            engram::task_sync::memories::ImportOptions {
                merge: Some(engram::task_sync::memories::MergeInputs {
                    common: Some(common_rule),
                    local: side_b,
                    incoming: side_a,
                }),
                ..engram::task_sync::memories::ImportOptions::default()
            },
        )]))
        .unwrap(),
    )
    .unwrap();
    let b_data = host_b.data();
    git(&b_data, &["fetch", "origin", "engram-data"]);
    git(&b_data, &["merge", "--ff-only", "FETCH_HEAD"]);
    host_b.receipt(
        "import",
        &[
            "--include-memories",
            "--memory-resolution",
            peer_merge_file.to_str().unwrap(),
        ],
    );

    let c_data = host_c.data();
    git(&c_data, &["fetch", "origin", "engram-data"]);
    git(&c_data, &["merge", "--ff-only", "FETCH_HEAD"]);
    host_c.receipt("import", &["--include-memories"]);

    for host in [&host_a, &host_b, &host_c] {
        let receipt: Value =
            serde_json::from_slice(&success(host.run_cli_sync(&["--no-push"])).stdout).unwrap();
        assert_eq!(receipt["local_head"], merged_tip);
        assert_eq!(receipt["remote_head"], merged_tip);
        assert_eq!(receipt["pushed"], false);
    }
    (host_a, host_b, host_c, merged_tip)
}

fn assert_concurrent_memory_edit_refusal(host_a: &ReconcileSyncHost, host_c: &ReconcileSyncHost) {
    host_a.work(&["remember", "concurrent A edit", "--key", "rule", "--revise"]);
    host_a.work(&[
        "remember",
        "non-conflicting other from A",
        "--key",
        "other",
        "--revise",
    ]);
    host_a.work(&["add", "Task added on A"]);
    let concurrent_a: Value =
        serde_json::from_slice(&success(host_a.run_cli_sync(&["--no-push"])).stdout).unwrap();
    let head_concurrent_a = concurrent_a["local_head"].as_str().unwrap().to_owned();
    git(
        host_a.checkout(),
        &[
            "push",
            "--no-follow-tags",
            "origin",
            &format!("{head_concurrent_a}:refs/heads/engram-data"),
        ],
    );

    host_c.work(&["remember", "concurrent C edit", "--key", "rule", "--revise"]);
    assert_eq!(host_c.active_revisions()["rule"], 5);
    let project = ProjectId(RECONCILE_SYNC_PROJECT.into());
    let local_head = host_c
        .store()
        .project_memory_sync_head(&project, "rule")
        .unwrap()
        .unwrap();
    let c_data = host_c.data();
    git(&c_data, &["fetch", "origin", "engram-data"]);
    git(&c_data, &["merge", "--ff-only", "FETCH_HEAD"]);
    git(
        host_c.checkout(),
        &[
            "update-ref",
            "refs/engram/data/engram-data",
            &head_concurrent_a,
        ],
    );
    let partial_import = || {
        let partial = sync_output(
            &host_c.home,
            &host_c.marker,
            "import",
            &host_c.folder(),
            &["--include-memories", "--json"],
        );
        assert_eq!(
            partial.status.code(),
            Some(3),
            "expected partial import exit 3, stderr={}",
            String::from_utf8_lossy(&partial.stderr)
        );
        let receipt: Value = serde_json::from_slice(&partial.stdout).unwrap();
        assert_eq!(receipt["memory_partial"], true);
        assert_eq!(receipt["incoming_memory_commit"], head_concurrent_a);
        receipt
    };
    let receipt = partial_import();
    assert_eq!(receipt["changed"], true);
    let memories = receipt["memories"].as_array().unwrap();
    let other = memories
        .iter()
        .find(|entry| entry["key"] == "other")
        .unwrap();
    assert_eq!(other["status"], "applied");
    assert_eq!(other["outcome"]["appended_revisions"], 1);
    let reported_commit = receipt["incoming_memory_commit"].as_str().unwrap();
    let selected =
        engram::task_sync::git::read_memory_snapshot(host_c.checkout(), &project, reported_commit)
            .unwrap();
    let engram::task_sync::memories::Head::Active { chain } = &selected["rule"].head else {
        panic!("synthetic conflicting memory is active");
    };
    let incoming_head = chain.last().unwrap();
    let rule = memories
        .iter()
        .find(|entry| entry["key"] == "rule")
        .unwrap();
    assert_eq!(rule["status"], "refused");
    let reason = rule["reason"].as_str().unwrap();
    assert!(reason.contains("memory_history_diverged"));
    let (_, reported_heads) = reason.split_once("; local native revision ").unwrap();
    let (reported_local, reported_incoming) = reported_heads
        .split_once("; incoming shared revision ")
        .unwrap();
    let reported_local: engram::ObjectId = reported_local.parse().unwrap();
    assert_eq!(reported_local, local_head);
    assert_eq!(reported_incoming, incoming_head.as_str());
    let recovered: engram::MemoryVersion = host_c.store().get(&reported_local).unwrap().unwrap();
    assert_eq!(recovered.project_key.as_deref(), Some("rule"));
    assert!(
        matches!(recovered.scope, engram::domain::Scope::Project { project: id } if id == project)
    );
    assert_eq!(recovered.body, "concurrent C edit");
    assert_eq!(host_c.active_revisions()["rule"], 5);
    assert_eq!(host_c.active_memories()["rule"], "concurrent C edit");
    assert_eq!(
        host_c.active_memories()["other"],
        "non-conflicting other from A"
    );
    assert!(
        host_c
            .task_plan()
            .iter()
            .any(|task| task.title == "Task added on A")
    );

    let active = host_c.active_memories();
    let revisions = host_c.active_revisions();
    let tasks = host_c.task_plan();
    let memory_heads = || {
        let store = host_c.store();
        ["rule", "other", "retired-rule"]
            .map(|key| store.project_memory_sync_head(&project, key).unwrap())
    };
    let heads = memory_heads();
    assert_eq!(heads[0].as_ref(), Some(&local_head));

    let retry = partial_import();
    assert_eq!(retry["changed"], false);
    let retry_rule = retry["memories"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["key"] == "rule")
        .unwrap();
    assert_eq!(retry_rule, rule);
    let assert_unchanged = || {
        assert_eq!(host_c.active_memories(), active);
        assert_eq!(host_c.active_revisions(), revisions);
        assert_eq!(host_c.task_plan(), tasks);
        assert_eq!(memory_heads(), heads);
    };
    assert_unchanged();

    let sync = host_c.run_cli_sync(&["--no-push"]);
    assert!(!sync.status.success());
    let diagnostic = String::from_utf8(sync.stderr).unwrap();
    assert!(diagnostic.contains(&format!("Incoming memory commit: {reported_commit}")));
    assert!(diagnostic.contains("committed changes to 0 tasks and 0 memory keys"));
    assert!(diagnostic.contains("rule"));
    assert!(diagnostic.contains(reason));
    assert_unchanged();
}

#[test]
fn memory_sync_cli_reconciled_head_publishes_subsequent_local_revision_and_converges_three_hosts() {
    let owned = test_support::temp_home().unwrap();
    let (host_a, host_b, host_c, merged_tip) = setup_reconciled_three_host_fixture(owned.path());
    let project = ProjectId(RECONCILE_SYNC_PROJECT.into());
    let (read_session, read_actor) = reconcile_read_context();
    let initial_tasks = host_a.task_plan();
    assert_eq!(initial_tasks.len(), 2);
    assert_eq!(host_a.active_revisions()["rule"], 3);
    assert_eq!(host_b.active_revisions()["rule"], 4);
    assert_eq!(host_c.active_revisions()["rule"], 2);

    let merged_rule_head: Value = serde_json::from_str(&git_text(
        host_b.checkout(),
        &[
            "show",
            &format!("{merged_tip}:.engram/memories/rule/head.json"),
        ],
    ))
    .unwrap();
    let merged_chain: Vec<String> =
        serde_json::from_value(merged_rule_head["head"]["chain"].clone()).unwrap();
    assert_eq!(merged_chain.len(), 2);
    let prefix_blobs: Vec<String> = merged_chain
        .iter()
        .map(|id| {
            git_text(
                host_b.checkout(),
                &[
                    "show",
                    &format!("{merged_tip}:.engram/memories/rule/{id}.json"),
                ],
            )
        })
        .collect();

    host_b.work(&[
        "remember",
        "post-merge local edit from B",
        "--key",
        "rule",
        "--revise",
    ]);
    assert_eq!(host_b.active_revisions()["rule"], 5);

    let prepared: Value =
        serde_json::from_slice(&success(host_b.run_cli_sync(&["--no-push"])).stdout).unwrap();
    let prepared_head = prepared["local_head"].as_str().unwrap().to_owned();
    assert_ne!(prepared_head, merged_tip);
    assert_eq!(prepared["remote_head"], merged_tip);
    assert_eq!(prepared["pushed"], false);
    assert!(prepared.get("held_tasks").is_none());
    assert!(prepared.get("withheld_memories").is_none());

    let next_rule_head: Value = serde_json::from_str(&git_text(
        host_b.checkout(),
        &[
            "show",
            &format!("{prepared_head}:.engram/memories/rule/head.json"),
        ],
    ))
    .unwrap();
    let next_chain: Vec<String> =
        serde_json::from_value(next_rule_head["head"]["chain"].clone()).unwrap();
    assert_eq!(next_chain.len(), 3);
    assert_eq!(&next_chain[..2], merged_chain.as_slice());
    for (id, expected_blob) in merged_chain.iter().zip(&prefix_blobs) {
        assert_eq!(
            git_text(
                host_b.checkout(),
                &[
                    "show",
                    &format!("{prepared_head}:.engram/memories/rule/{id}.json"),
                ],
            ),
            *expected_blob
        );
    }
    let changed_paths: Vec<String> = git_text(
        host_b.checkout(),
        &[
            "diff-tree",
            "--no-commit-id",
            "--name-only",
            "-r",
            &merged_tip,
            &prepared_head,
        ],
    )
    .lines()
    .map(ToOwned::to_owned)
    .collect();
    let mut expected_paths = vec![
        format!(".engram/memories/rule/{}.json", next_chain[2]),
        ".engram/memories/rule/head.json".to_owned(),
    ];
    expected_paths.sort();
    assert_eq!(changed_paths, expected_paths);

    let retry_prepared: Value =
        serde_json::from_slice(&success(host_b.run_cli_sync(&["--no-push"])).stdout).unwrap();
    assert_eq!(retry_prepared["local_head"], prepared_head);
    assert_eq!(host_b.active_revisions()["rule"], 5);

    git(
        host_b.checkout(),
        &[
            "push",
            "--no-follow-tags",
            "origin",
            &format!("{prepared_head}:refs/heads/engram-data"),
        ],
    );
    for host in [&host_a, &host_c] {
        let received: Value =
            serde_json::from_slice(&success(host.run_cli_sync(&["--no-push"])).stdout).unwrap();
        assert_eq!(received["local_head"], prepared_head);
        assert_eq!(received["remote_head"], prepared_head);
        assert_eq!(received["pushed"], false);
    }
    assert_eq!(host_a.active_revisions()["rule"], 4);
    assert_eq!(host_b.active_revisions()["rule"], 5);
    assert_eq!(host_c.active_revisions()["rule"], 3);

    let expected_active = BTreeMap::from([
        ("other".to_owned(), "untouched memory".to_owned()),
        ("rule".to_owned(), "post-merge local edit from B".to_owned()),
    ]);
    let committed_at_prepared =
        engram::task_sync::git::read_memory_snapshot(host_b.checkout(), &project, &prepared_head)
            .unwrap();
    for host in [&host_a, &host_b, &host_c] {
        assert_eq!(host.active_memories(), expected_active);
        assert_eq!(host.task_plan(), initial_tasks);
        assert!(matches!(
            host.store().project_memory_full(
                &project,
                &read_session,
                &read_actor,
                "retired-rule",
                None,
            ),
            Err(engram::storage::StoreError::ProjectMemoryRetired(ref key)) if key == "retired-rule"
        ));
        let exported = host
            .store()
            .export_project_memory_sync(&project, &committed_at_prepared)
            .unwrap();
        assert!(exported.withheld.is_empty(), "{:?}", exported.withheld);
        assert!(matches!(
            exported.keys["retired-rule"].head,
            engram::task_sync::memories::Head::Tombstone { .. }
        ));
    }

    for host in [&host_a, &host_b, &host_c] {
        let noop: Value =
            serde_json::from_slice(&success(host.run_cli_sync(&["--no-push"])).stdout).unwrap();
        assert_eq!(noop["local_head"], prepared_head);
        assert_eq!(noop["remote_head"], prepared_head);
        assert_eq!(noop["pushed"], false);
    }

    host_a.work(&[
        "remember",
        "post-merge local edit from A",
        "--key",
        "rule",
        "--revise",
    ]);
    let from_a: Value =
        serde_json::from_slice(&success(host_a.run_cli_sync(&["--no-push"])).stdout).unwrap();
    let head_a = from_a["local_head"].as_str().unwrap().to_owned();
    assert_ne!(head_a, prepared_head);
    git(
        host_a.checkout(),
        &[
            "push",
            "--no-follow-tags",
            "origin",
            &format!("{head_a}:refs/heads/engram-data"),
        ],
    );
    for host in [&host_b, &host_c] {
        let synced: Value =
            serde_json::from_slice(&success(host.run_cli_sync(&["--no-push"])).stdout).unwrap();
        assert_eq!(synced["local_head"], head_a);
    }
    assert_eq!(host_a.active_revisions()["rule"], 5);
    assert_eq!(host_b.active_revisions()["rule"], 6);
    assert_eq!(host_c.active_revisions()["rule"], 4);

    assert_concurrent_memory_edit_refusal(&host_a, &host_c);
}
