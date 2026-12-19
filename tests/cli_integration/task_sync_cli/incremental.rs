//! The ordinary route between two hosts with their own checkouts: export,
//! commit, merge, commit, import, writing and reading only changed tasks.

use super::*;

#[path = "ordinary.rs"]
mod ordinary;

#[path = "selective_sync.rs"]
mod selective_sync;

const PROJECT: &str = "incremental-cli";

struct Host {
    home: std::path::PathBuf,
    marker: std::path::PathBuf,
}

impl Host {
    fn at(root: &Path, name: &str) -> Self {
        Self {
            home: root.join(format!("home-{name}")),
            marker: root.join(name).join(".engram-project"),
        }
    }

    fn new(root: &Path, name: &str) -> Self {
        let host = Self::at(root, name);
        fs::create_dir(host.checkout()).unwrap();
        fs::write(&host.marker, format!("{PROJECT}\n")).unwrap();
        data_worktree::initialize(&host.marker);
        task_sync_opt_in::enable(&host.home, PROJECT);
        let db = project_database_path(&host.home, &ProjectId(PROJECT.into()));
        fs::create_dir_all(db.parent().unwrap()).unwrap();
        drop(SqliteStore::open(&db).unwrap());
        host
    }

    fn verbs(&self) -> engram::verbs::AgentVerbs {
        engram::verbs::AgentVerbs::new(
            project_database_path(&self.home, &ProjectId(PROJECT.into())),
            ProjectId(PROJECT.into()),
            "author".into(),
            engram::SessionId("author-session".into()),
            None,
        )
    }

    fn service(&self) -> engram::LocalWorkService {
        engram::LocalWorkService::new_with_attribution(
            project_database_path(&self.home, &ProjectId(PROJECT.into())),
            ProjectId(PROJECT.into()),
            "operator".into(),
            engram::SessionId("sync-operator".into()),
            None,
            Some("injected task-sync operator context".into()),
            engram::work_service::WorkAttributionDefaults::default(),
        )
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

    fn sync(&self, operation: &str, extra: &[&str]) -> Output {
        let mut extra = extra.to_vec();
        extra.push("--json");
        sync_output(&self.home, &self.marker, operation, &self.folder(), &extra)
    }

    #[track_caller]
    fn receipt(&self, operation: &str, extra: &[&str]) -> Value {
        if let Some(value) = self.try_receipt_in_process(operation, extra) {
            return value;
        }
        let output = self.sync(operation, extra);
        assert!(
            output.status.success(),
            "{operation} {extra:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn try_receipt_in_process(&self, operation: &str, extra: &[&str]) -> Option<Value> {
        let project = ProjectId(PROJECT.into());
        let service = self.service();
        let now = chrono::Utc::now();
        match operation {
            "export" => {
                let mut include_notes = false;
                let mut origin_machine = None;
                let mut rebuild = false;
                let mut index = 0;
                while index < extra.len() {
                    match extra[index] {
                        "--rebuild" => {
                            rebuild = true;
                            index += 1;
                        }
                        "--include-notes" => {
                            include_notes = true;
                            index += 1;
                        }
                        "--origin-machine" if index + 1 < extra.len() => {
                            origin_machine = Some(extra[index + 1].to_owned());
                            index += 2;
                        }
                        _ => return None,
                    }
                }
                let profile = ExportProfile {
                    include_notes,
                    origin_machine,
                };
                if let Some(alias) = profile.origin_machine.as_deref() {
                    engram::task_sync::notes::validate_machine_alias(alias).unwrap();
                }
                let data = engram::task_sync::data_worktree::DataWorktree::observe_project(
                    &self.marker,
                    &project,
                    "engram-data",
                )
                .unwrap();
                let path = data.select_admitted_folder(&self.folder()).unwrap();
                let receipt = service
                    .export_task_sync_data_folder(&data, &profile, rebuild, None, now)
                    .unwrap();
                let mut value = serde_json::to_value(&receipt).unwrap();
                value["directory"] = serde_json::to_value(&path).unwrap();
                value["next"] = serde_json::json!([
                    "commit the exported folder in the data worktree before merging or importing"
                ]);
                Some(value)
            }
            "import" => {
                let mut rebuild = false;
                let mut empty_basis = false;
                let mut basis_path: Option<&str> = None;
                let mut index = 0;
                while index < extra.len() {
                    match extra[index] {
                        "--rebuild" => {
                            rebuild = true;
                            index += 1;
                        }
                        "--empty-basis" => {
                            empty_basis = true;
                            index += 1;
                        }
                        "--basis" if index + 1 < extra.len() => {
                            basis_path = Some(extra[index + 1]);
                            index += 2;
                        }
                        _ => return None,
                    }
                }
                let data = engram::task_sync::data_worktree::DataWorktree::observe_project(
                    &self.marker,
                    &project,
                    "engram-data",
                )
                .unwrap();
                let basis = match (basis_path, empty_basis) {
                    (Some(path), false) => Some(directory::DestinationBasis::Recorded(Box::new(
                        directory::read_folder_basis(Path::new(path)).unwrap(),
                    ))),
                    (None, true) => Some(directory::DestinationBasis::Empty),
                    (None, false) => None,
                    (Some(_), true) => return None,
                };
                data.revalidate().unwrap();
                let receipt = service
                    .import_task_sync_data_folder(&data, basis.as_ref(), rebuild, false, None, now)
                    .unwrap();
                assert!(
                    receipt
                        .result
                        .tasks
                        .iter()
                        .all(|task| task.status == engram::storage::TaskSyncTaskStatus::Applied),
                    "in-process import had non-applied tasks: {:?}",
                    receipt.result.tasks
                );
                Some(serde_json::to_value(&receipt).unwrap())
            }
            _ => None,
        }
    }

    #[track_caller]
    fn refusal(&self, operation: &str, extra: &[&str]) -> (String, String) {
        let output = self.sync(operation, extra);
        assert!(!output.status.success(), "{operation} {extra:?}");
        let error = refusal_json(&output);
        (
            error["error"]["code"].as_str().unwrap().to_owned(),
            error["error"]["message"].as_str().unwrap().to_owned(),
        )
    }

    fn revise(
        &self,
        work_ref: &str,
        title: Option<&str>,
        acceptance: Option<&str>,
        priority: Option<i32>,
        label: Option<&str>,
    ) {
        use engram::verbs::{UpdateAction, UpdateInput};
        self.verbs()
            .update(
                UpdateInput {
                    work_ref: Some(work_ref.into()),
                    action: UpdateAction::Revise {
                        external: None,
                        clear_external: false,
                        title: title.map(str::to_owned),
                        outcome: None,
                        acceptance: acceptance.map(|criterion| vec![criterion.into()]),
                        bindings: None,
                        assignee: None,
                        priority,
                        defer: None,
                        kind: None,
                        labels: label.into_iter().map(str::to_owned).collect(),
                        unlabels: Vec::new(),
                    },
                },
                chrono::Utc::now(),
            )
            .unwrap();
    }

    fn work(&self, args: &[&str]) {
        use engram::verbs::{
            AddInput, ClaimInput, ForgetInput, NoteInput, RememberInput, UpdateAction, UpdateInput,
        };
        let now = chrono::Utc::now();
        let verbs = self.verbs();
        match args {
            ["add", title] => {
                verbs
                    .add(
                        AddInput {
                            title: (*title).into(),
                            ..AddInput::default()
                        },
                        now,
                    )
                    .unwrap();
            }
            ["add", title, "--under", parent] => {
                verbs
                    .add(
                        AddInput {
                            title: (*title).into(),
                            under: Some((*parent).into()),
                            ..AddInput::default()
                        },
                        now,
                    )
                    .unwrap();
            }
            ["claim", work_ref] => {
                verbs
                    .claim(
                        ClaimInput {
                            work_ref: (*work_ref).into(),
                            ttl_seconds: None,
                            recover: None,
                        },
                        now,
                    )
                    .unwrap();
            }
            ["note", work_ref, text] => {
                verbs
                    .note(
                        &NoteInput {
                            work_ref: Some((*work_ref).into()),
                            text: (*text).into(),
                            status: false,
                            decision: false,
                            refs: Vec::new(),
                        },
                        now,
                    )
                    .unwrap();
            }
            ["note", work_ref, text, "--decision"] => {
                verbs
                    .note(
                        &NoteInput {
                            work_ref: Some((*work_ref).into()),
                            text: (*text).into(),
                            status: false,
                            decision: true,
                            refs: Vec::new(),
                        },
                        now,
                    )
                    .unwrap();
            }
            ["done", work_ref, summary] => {
                let receipt = verbs
                    .done(
                        engram::DoneInput {
                            work_ref: Some((*work_ref).into()),
                            summary: Some((*summary).into()),
                            ..Default::default()
                        },
                        now,
                    )
                    .unwrap();
                assert!(
                    !receipt.owed,
                    "in-process work done {work_ref:?} returned owed completion refusal: {:?}",
                    receipt.value
                );
            }
            ["remember", text, "--key", key] => {
                verbs
                    .remember(
                        RememberInput {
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
            }
            ["remember", text, "--key", key, "--revise"] => {
                verbs
                    .remember(
                        RememberInput {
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
            }
            ["forget", key] => {
                verbs
                    .forget(ForgetInput { key: (*key).into() }, now)
                    .unwrap();
            }
            ["update", work_ref, "--title", title] => {
                self.revise(work_ref, Some(title), None, None, None);
            }
            ["update", work_ref, "--accept", criterion] => {
                self.revise(work_ref, None, Some(criterion), None, None);
            }
            ["update", work_ref, "--title", title, "--accept", criterion] => {
                self.revise(work_ref, Some(title), Some(criterion), None, None);
            }
            ["update", work_ref, "--label", label] => {
                self.revise(work_ref, None, None, None, Some(label));
            }
            ["update", work_ref, "--priority", priority] => {
                self.revise(work_ref, None, None, Some(priority.parse().unwrap()), None);
            }
            ["update", work_ref, "--after", prerequisite] => {
                verbs
                    .update(
                        UpdateInput {
                            work_ref: Some((*work_ref).into()),
                            action: UpdateAction::After {
                                prerequisite: (*prerequisite).into(),
                            },
                        },
                        now,
                    )
                    .unwrap();
            }
            ["update", work_ref, "--drop-after", prerequisite] => {
                verbs
                    .update(
                        UpdateInput {
                            work_ref: Some((*work_ref).into()),
                            action: UpdateAction::DropAfter {
                                prerequisite: (*prerequisite).into(),
                            },
                        },
                        now,
                    )
                    .unwrap();
            }
            ["update", work_ref, "--cancel", reason] => {
                verbs
                    .update(
                        UpdateInput {
                            work_ref: Some((*work_ref).into()),
                            action: UpdateAction::Cancel {
                                reason: (*reason).into(),
                            },
                        },
                        now,
                    )
                    .unwrap();
            }
            ["update", work_ref, "--release", "--reason", reason] => {
                verbs
                    .update(
                        UpdateInput {
                            work_ref: Some((*work_ref).into()),
                            action: UpdateAction::Release {
                                reason: Some((*reason).into()),
                            },
                        },
                        now,
                    )
                    .unwrap();
            }
            [
                "update",
                work_ref,
                "--supersede-with",
                replacement,
                "--reason",
                reason,
            ] => {
                verbs
                    .update(
                        UpdateInput {
                            work_ref: Some((*work_ref).into()),
                            action: UpdateAction::Supersede {
                                replacement: (*replacement).into(),
                                reason: (*reason).into(),
                            },
                        },
                        now,
                    )
                    .unwrap();
            }
            _ => {
                work(&self.home, &self.marker, args);
            }
        }
    }

    fn add_ref(&self, title: &str) -> String {
        self.add_ref_under(title, None)
    }

    fn add_ref_under(&self, title: &str, parent: Option<&str>) -> String {
        let receipt = self
            .verbs()
            .add(
                engram::verbs::AddInput {
                    title: title.into(),
                    under: parent.map(str::to_owned),
                    ..engram::verbs::AddInput::default()
                },
                chrono::Utc::now(),
            )
            .unwrap();
        receipt.value["work"]["short_ref"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    fn title(&self, id: engram::WorkId) -> String {
        SqliteStore::open(project_database_path(
            &self.home,
            &ProjectId(PROJECT.into()),
        ))
        .unwrap()
        .get_work_item(id)
        .unwrap()
        .title
    }

    fn git(&self, args: &[&str]) {
        data_worktree::git(&self.data(), &identity(args));
    }

    fn commit(&self, subject: &str) {
        self.git(&["add", "-A", "--", ".engram"]);
        self.git(&["commit", "-m", subject]);
    }

    #[track_caller]
    fn publish(&self, subject: &str) {
        let basis = directory::read_folder_basis(&self.folder().join("project.json")).unwrap();
        let mut flags = Vec::new();
        if basis.memory_capable {
            flags.push("--include-memories");
        }
        if basis.profile.include_notes {
            flags.push("--include-notes");
        }
        if let Some(alias) = basis.profile.origin_machine.as_deref() {
            flags.extend(["--origin-machine", alias]);
        }
        self.commit(subject);
        let confirmed = self.receipt("export", &flags);
        assert_eq!(confirmed["route"], "unchanged");
        assert_eq!(confirmed["written"], 0);
    }

    /// The data branch's current commit.
    fn head(&self) -> String {
        let data = self.data();
        let output = Command::new("git")
            .current_dir(&data)
            .args(["rev-parse", "HEAD"])
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", data.join(".gitconfig-absent"))
            .output()
            .unwrap();
        assert!(output.status.success());
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    /// The task file this host's folder holds for `id`.
    fn task_file(&self, id: engram::WorkId) -> Value {
        serde_json::from_slice(
            &fs::read(self.folder().join("tasks").join(format!("{}.json", id.0))).unwrap(),
        )
        .unwrap()
    }

    /// Bring in the other host's data branch: adopt it on an unborn branch,
    /// fast-forward to it, or merge it. A merge keeps this host's envelope,
    /// which no import trusts; disjoint task files merge on their own.
    fn merge_from(&self, other: &Host) {
        let source = other.checkout().to_str().unwrap().to_owned();
        self.git(&["fetch", &source, "engram-data"]);
        let data = self.data();
        let born = Command::new("git")
            .current_dir(&data)
            .args(["rev-parse", "--verify", "--quiet", "HEAD"])
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", data.join(".gitconfig-absent"))
            .output()
            .unwrap()
            .status
            .success();
        if !born {
            self.git(&["reset", "--hard", "FETCH_HEAD"]);
            return;
        }
        let ancestor = Command::new("git")
            .current_dir(&data)
            .args(["merge-base", "--is-ancestor", "HEAD", "FETCH_HEAD"])
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", data.join(".gitconfig-absent"))
            .output()
            .unwrap()
            .status
            .success();
        if ancestor {
            self.git(&["merge", "--ff-only", "FETCH_HEAD"]);
            return;
        }
        // The envelope conflicts: both hosts rewrote it.
        let merge = Command::new("git")
            .current_dir(&data)
            .args(identity(&["merge", "--no-ff", "--no-commit", "FETCH_HEAD"]))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", data.join(".gitconfig-absent"))
            .output()
            .unwrap();
        assert!(
            merge.status.code().is_some_and(|code| code <= 1),
            "{}",
            String::from_utf8_lossy(&merge.stderr)
        );
        self.git(&["checkout", "--ours", "--", ".engram/project.json"]);
        self.git(&["add", "-A", "--", ".engram"]);
        self.git(&["commit", "-m", "Merge the other host's planning"]);
    }
}

fn identity<'a>(args: &[&'a str]) -> Vec<&'a str> {
    let mut all = vec![
        "-c",
        "user.name=Fixture",
        "-c",
        "user.email=fixture@example.invalid",
    ];
    all.extend_from_slice(args);
    all
}

/// Two hosts that share notes under their own aliases, enrolled on host A's
/// published task, and that task's id.
fn noted_exchange(root: &Path) -> (Host, Host, engram::WorkId) {
    let a = Host::new(root, "a");
    let b = Host::new(root, "b");
    let remote = root.join("data.git");
    fs::create_dir(&remote).unwrap();
    data_worktree::git(&remote, &["init", "--bare"]);
    for host in [&a, &b] {
        host.git(&["remote", "add", "origin", remote.to_str().unwrap()]);
    }
    a.work(&["add", "Shared"]);
    assert_eq!(a.receipt("export", &NOTES_A)["route"], "bootstrap");
    a.publish("Publish planning from A");
    push(&a);
    let id = directory::read_folder(&a.folder()).unwrap().tree.tasks[0].id;
    b.merge_from(&a);
    b.receipt("import", &["--empty-basis"]);
    (a, b, id)
}

const NOTES_A: [&str; 3] = ["--include-notes", "--origin-machine", "host-a"];
const NOTES_B: [&str; 3] = ["--include-notes", "--origin-machine", "host-b"];

#[test]
fn task_sync_cli_adds_under_imported_parent_after_required_child_removal() {
    let fixture = test_support::temp_home().unwrap();
    let a = Host::new(fixture.path(), "a");
    let b = Host::new(fixture.path(), "b");
    let parent_ref = a.add_ref("Parent");
    a.work(&["add", "Required child", "--under", &parent_ref]);
    a.receipt("export", &[]);
    a.commit("Publish parent and required child");
    let exported = directory::read_folder(&a.folder()).unwrap();
    let child = exported
        .tree
        .tasks
        .iter()
        .find(|task| task.title == "Required child")
        .unwrap();
    let parent_id = child.parent_id.unwrap();

    b.merge_from(&a);
    b.receipt("import", &["--empty-basis"]);
    fs::remove_file(
        a.folder()
            .join("tasks")
            .join(format!("{}.json", child.id.0)),
    )
    .unwrap();
    a.commit("Remove required child from shared folder");
    b.merge_from(&a);
    b.receipt("import", &[]);

    let store =
        SqliteStore::open(project_database_path(&b.home, &ProjectId(PROJECT.into()))).unwrap();
    let parent = store.get_work_item(parent_id).unwrap();
    assert!(parent.active_run_id.is_none());
    let removed = store.get_work_item(child.id).unwrap();
    assert_eq!(removed.lifecycle, engram::WorkLifecycle::Cancelled);
    assert_eq!(
        removed.child_requirement,
        engram::ChildRequirement::Required
    );
    drop(store);

    let added = work(
        &b.home,
        &b.marker,
        &["add", "New child", "--under", &parent_ref, "--json"],
    );
    let receipt: Value = serde_json::from_slice(&added.stdout).unwrap();
    assert_eq!(receipt["parent_ref"], parent_ref);
    assert_eq!(receipt["work"]["title"], "New child");
}

#[test]
fn task_sync_cli_a_note_on_a_held_task_stays_owed_and_never_conflicts() {
    let fixture = test_support::temp_home().unwrap();
    let (a, b, id) = noted_exchange(fixture.path());
    let reference = id.0.to_string();
    // B edits the task while A works on it: A's import holds the edit.
    b.work(&["update", &reference, "--title", "Shared, edited on B"]);
    assert_eq!(b.receipt("export", &NOTES_B)["written"], 1);
    b.publish("Edit on B");
    a.work(&["claim", &reference]);
    a.merge_from(&b);
    let held = a.sync("import", &[]);
    assert_eq!(
        held.status.code(),
        Some(3),
        "{}",
        String::from_utf8_lossy(&held.stderr)
    );
    // A notes the task it holds: no conflict with the held edit, neither for
    // the export nor for the next import, which holds it for its run alone.
    a.work(&["note", "Progress on A"]);
    let exported = a.sync("export", &NOTES_A);
    assert!(
        exported.status.success(),
        "{}",
        String::from_utf8_lossy(&exported.stderr)
    );
    let again = a.sync("import", &[]);
    assert_eq!(
        again.status.code(),
        Some(3),
        "{}",
        String::from_utf8_lossy(&again.stderr)
    );
    let again: Value = serde_json::from_slice(&again.stdout).unwrap();
    let entry = again["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|task| task["task"] == reference)
        .unwrap()
        .clone();
    assert_eq!(
        (entry["status"].clone(), entry["reason"].clone()),
        ("held".into(), "active_run".into()),
        "{again}"
    );
    // Released, the next import applies B's edit, and the next export
    // publishes A's note beside it.
    a.work(&[
        "update",
        &reference,
        "--release",
        "--reason",
        "Yield to the edit from B",
    ]);
    assert_eq!(a.receipt("import", &[])["route"], "incremental");
    assert_eq!(a.title(id), "Shared, edited on B");
    assert_eq!(a.receipt("export", &NOTES_A)["written"], 1);
    let task = a.task_file(id);
    assert_eq!(task["title"], "Shared, edited on B");
    assert!(
        task["notes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|note| note["body"] == "Progress on A"),
        "{task}"
    );
}

#[test]
fn task_sync_cli_loose_bootstrap_names_the_committed_rebuild_path() {
    let fixture = test_support::temp_home().unwrap();
    let root = fixture.path();
    let publisher = Host::new(root, "publisher");
    let receiver = Host::new(root, "receiver");
    publisher.work(&["add", "Shared planning"]);
    publisher.receipt("export", &[]);
    data_worktree::stage_snapshot(&receiver.marker, &publisher.folder());

    let output = receiver.sync("import", &["--empty-basis"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let receipt: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(receipt["route"], "enrol-unbound");
    assert_eq!(receipt["task_count"], 1);
    let next = receipt["next"].as_array().unwrap();
    for command in [
        "engram task-sync export DIRECTORY --rebuild",
        "engram task-sync import DIRECTORY --rebuild --basis",
    ] {
        assert!(
            next.iter()
                .any(|step| step.as_str().unwrap().contains(command))
        );
    }

    receiver.commit("Keep incoming planning");
    assert_eq!(
        receiver.refusal("import", &[]).0,
        "task_sync_incremental_basis_unavailable"
    );
    receiver.work(&["add", "Local planning"]);
    receiver.receipt("export", &["--rebuild"]);
    let saved = root.join("own-project.json");
    fs::copy(receiver.folder().join("project.json"), &saved).unwrap();
    receiver.commit("Publish the reconciled planning");
    let rebuilt = receiver.receipt("import", &["--rebuild", "--basis", saved.to_str().unwrap()]);
    assert_eq!(rebuilt["route"], "rebuild");
    assert_eq!(rebuilt["task_count"], 2);
    assert_eq!(receiver.receipt("import", &[])["route"], "unchanged");
}

#[test]
fn task_sync_cli_ordinary_exchange_writes_and_reads_only_changed_tasks() {
    let fixture = test_support::temp_home().unwrap();
    let root = fixture.path();
    let a = Host::new(root, "a");
    let b = Host::new(root, "b");
    for title in ["First", "Second", "Third", "Fourth"] {
        a.work(&["add", title]);
    }

    // A writes its complete folder once and confirms it.
    let bootstrap = a.receipt("export", &[]);
    assert_eq!(bootstrap["route"], "bootstrap");
    assert_eq!(
        (&bootstrap["written"], &bootstrap["task_count"]),
        (&4.into(), &4.into())
    );
    a.publish("Publish planning from A");
    let tasks = directory::read_folder(&a.folder()).unwrap().tree.tasks;
    let id = |title: &str| tasks.iter().find(|task| task.title == title).unwrap().id;
    let reference = |title: &str| id(title).0.to_string();

    // B's first import names its basis; without one it is refused, by name.
    b.merge_from(&a);
    let (code, message) = b.refusal("import", &[]);
    assert_eq!(code, "task_sync_incremental_basis_unavailable");
    assert!(message.contains("--empty-basis"), "{message}");
    let enrolled = b.receipt("import", &["--empty-basis"]);
    assert_eq!(
        (&enrolled["route"], &enrolled["changed"]),
        (&"enrol".into(), &true.into())
    );

    // B edits one task; its export writes that one file.
    b.work(&[
        "update",
        &reference("Second"),
        "--title",
        "Second, edited on B",
    ]);
    let exported = b.receipt("export", &[]);
    assert_eq!(exported["route"], "incremental");
    assert_eq!(
        (
            &exported["written"],
            &exported["removed"],
            &exported["task_count"]
        ),
        (&1.into(), &0.into(), &4.into())
    );
    assert!(exported.get("export_basis").is_none());
    b.publish("Edit Second on B");

    // A imports the merge against its confirmed export.
    a.merge_from(&b);
    let enrolled = a.receipt("import", &[]);
    assert_eq!(
        (&enrolled["route"], &enrolled["changed"]),
        (&"incremental".into(), &true.into())
    );
    assert_eq!(a.title(id("Second")), "Second, edited on B");

    // Both hosts edit different tasks at once. Each export writes one file,
    // and a merge of the two branches carries both edits.
    a.work(&[
        "update",
        &reference("First"),
        "--title",
        "First, edited on A",
    ]);
    b.work(&[
        "update",
        &reference("Third"),
        "--title",
        "Third, edited on B",
    ]);
    for host in [&a, &b] {
        let exported = host.receipt("export", &[]);
        assert_eq!(exported["route"], "incremental");
        assert_eq!(exported["written"], 1);
        host.publish("Edit one task");
    }
    b.merge_from(&a);
    assert_eq!(b.receipt("import", &[])["route"], "incremental");
    assert_eq!(b.title(id("First")), "First, edited on A");
    assert_eq!(b.receipt("import", &[])["route"], "unchanged");
    a.merge_from(&b);
    assert_eq!(a.receipt("import", &[])["route"], "incremental");
    assert_eq!(a.title(id("Third")), "Third, edited on B");
    // Nothing changed on A since that import.
    let unchanged = a.receipt("export", &[]);
    assert_eq!(
        (&unchanged["route"], &unchanged["written"]),
        (&"unchanged".into(), &0.into())
    );

    // An unfinished local publication needs a confirmed commit.
    a.work(&[
        "update",
        &reference("Fourth"),
        "--title",
        "Fourth, edited on A",
    ]);
    assert_eq!(a.receipt("export", &[])["written"], 1);
    let (code, message) = a.refusal("import", &[]);
    assert_eq!(code, "task_sync_incremental_basis_unavailable");
    assert!(message.contains("--rebuild"), "{message}");
    a.publish("Edit Fourth on A");

    // A force-moved data branch is refused by name. The complete route
    // imports it again against this host's own fresh export.
    b.git(&["commit", "--amend", "-m", "Rewrite the merged planning"]);
    let (code, message) = b.refusal("import", &[]);
    assert_eq!(code, "task_sync_source_history_diverged");
    assert!(
        message.contains(
            "`engram task-sync import DIRECTORY --rebuild --basis OWN_EXPORT/project.json`"
        ),
        "{message}"
    );
    let rebuilt = b.receipt("export", &["--rebuild"]);
    assert_eq!(rebuilt["route"], "rebuild");
    assert_eq!(rebuilt["task_count"], 4);
    assert!(rebuilt["export_basis"].is_string());
    let b_basis = root.join("b-basis.json");
    fs::copy(b.folder().join("project.json"), &b_basis).unwrap();
    b.git(&["checkout", "--", ".engram"]);
    let reimported = b.receipt(
        "import",
        &["--rebuild", "--basis", b_basis.to_str().unwrap()],
    );
    assert_eq!(reimported["route"], "rebuild");
    assert_eq!(b.receipt("import", &[])["route"], "unchanged");
    let store =
        SqliteStore::open(project_database_path(&b.home, &ProjectId(PROJECT.into()))).unwrap();
    assert!(store.verify_all().unwrap().is_healthy());
}

#[test]
fn task_sync_cli_ordinary_exchange_retries_held_tasks_keeps_local_edits_and_refuses_unimported_commits()
 {
    let fixture = test_support::temp_home().unwrap();
    let root = fixture.path();
    let a = Host::new(root, "a");
    let b = Host::new(root, "b");
    for title in ["First", "Second", "Third"] {
        a.work(&["add", title]);
    }
    assert_eq!(a.receipt("export", &[])["route"], "bootstrap");
    a.publish("Publish planning from A");
    let tasks = directory::read_folder(&a.folder()).unwrap().tree.tasks;
    let id = |title: &str| tasks.iter().find(|task| task.title == title).unwrap().id;
    let reference = |title: &str| id(title).0.to_string();
    b.merge_from(&a);
    b.receipt("import", &["--empty-basis"]);

    // B edits a task A is working on: A's first import holds that edit.
    b.work(&[
        "update",
        &reference("First"),
        "--title",
        "First, edited on B",
    ]);
    assert_eq!(b.receipt("export", &[])["written"], 1);
    b.publish("Edit First on B");
    a.work(&["claim", &reference("First")]);
    a.merge_from(&b);
    let partial = a.sync("import", &[]);
    assert_eq!(
        partial.status.code(),
        Some(3),
        "{}",
        String::from_utf8_lossy(&partial.stderr)
    );
    let partial: Value = serde_json::from_slice(&partial.stdout).unwrap();
    let held = partial["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|task| task["task"] == reference("First"))
        .unwrap();
    assert_eq!(held["status"], "held");
    assert_eq!(a.title(id("First")), "First");

    let retry = a.sync("import", &[]);
    assert_eq!(retry.status.code(), Some(3));
    let retry: Value = serde_json::from_slice(&retry.stdout).unwrap();
    assert_eq!(retry["route"], "incremental");
    assert_eq!(retry["tasks"], partial["tasks"]);
    a.work(&[
        "update",
        &reference("First"),
        "--release",
        "--reason",
        "Yield to the edit from B",
    ]);
    // A starts on another task before retrying the held edit.
    a.work(&["claim", &reference("Second")]);
    let enrolled = a.receipt("import", &[]);
    assert_eq!(enrolled["route"], "incremental");
    assert_eq!(a.title(id("First")), "First, edited on B");

    // An incremental import holds B's edit to the task A is working on.
    // Released, the next import reads it again at the same commit and
    // applies it: a claim and its release are not planning changes.
    b.work(&[
        "update",
        &reference("Second"),
        "--title",
        "Second, edited on B",
    ]);
    assert_eq!(b.receipt("export", &[])["written"], 1);
    b.publish("Edit Second on B");
    a.merge_from(&b);
    let partial = a.sync("import", &[]);
    assert_eq!(
        partial.status.code(),
        Some(3),
        "{}",
        String::from_utf8_lossy(&partial.stderr)
    );
    let partial: Value = serde_json::from_slice(&partial.stdout).unwrap();
    assert_eq!(partial["route"], "incremental");
    let held = partial["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|task| task["task"] == reference("Second"))
        .unwrap();
    assert_eq!(held["status"], "held");
    assert_eq!(a.title(id("Second")), "Second");
    a.work(&[
        "update",
        &reference("Second"),
        "--release",
        "--reason",
        "Yield to the edit from B",
    ]);
    assert_eq!(a.receipt("import", &[])["route"], "incremental");
    assert_eq!(a.title(id("Second")), "Second, edited on B");

    // A local edit the next import passes over stays owed to the export.
    a.work(&[
        "update",
        &reference("Second"),
        "--title",
        "Second, edited on A",
    ]);
    b.work(&[
        "update",
        &reference("Third"),
        "--title",
        "Third, edited on B",
    ]);
    assert_eq!(b.receipt("export", &[])["written"], 1);
    b.publish("Edit Third on B");
    a.merge_from(&b);
    assert_eq!(a.receipt("import", &[])["route"], "incremental");
    assert_eq!(a.title(id("Third")), "Third, edited on B");
    let exported = a.receipt("export", &[]);
    assert_eq!(
        (&exported["route"], &exported["written"]),
        (&"incremental".into(), &1.into())
    );
    a.publish("Edit Second on A");
    b.merge_from(&a);
    assert_eq!(b.receipt("import", &[])["route"], "incremental");
    assert_eq!(b.title(id("Second")), "Second, edited on A");

    // A commit another host added is imported before this host exports over
    // it, whatever the folder's envelope says.
    b.work(&[
        "update",
        &reference("Third"),
        "--title",
        "Third, edited again on B",
    ]);
    assert_eq!(b.receipt("export", &[])["written"], 1);
    b.publish("Edit Third again on B");
    a.merge_from(&b);
    a.work(&[
        "update",
        &reference("First"),
        "--title",
        "First, edited on A",
    ]);
    let (code, message) = a.refusal("export", &[]);
    assert_eq!(code, "task_sync_incremental_basis_unavailable");
    assert!(
        message.contains("does not match the admitted export basis")
            && message.contains("run `engram task-sync import DIRECTORY` first")
            && message.contains("`engram task-sync export DIRECTORY --rebuild`"),
        "{message}"
    );
    assert_eq!(a.receipt("import", &[])["route"], "incremental");
    assert_eq!(a.title(id("Third")), "Third, edited again on B");
    assert_eq!(a.title(id("First")), "First, edited on A");
    let exported = a.receipt("export", &[]);
    assert_eq!(
        (&exported["route"], &exported["written"]),
        (&"incremental".into(), &1.into())
    );
    a.publish("Edit First on A");

    // This host's own incremental export is a basis for the complete route
    // while nothing changed since it.
    let own = root.join("a-incremental-basis.json");
    fs::copy(a.folder().join("project.json"), &own).unwrap();
    let rebuilt = a.receipt("import", &["--rebuild", "--basis", own.to_str().unwrap()]);
    assert_eq!(rebuilt["route"], "rebuild");
    assert_eq!(a.receipt("import", &[])["route"], "unchanged");
    for host in [&a, &b] {
        let store = SqliteStore::open(project_database_path(
            &host.home,
            &ProjectId(PROJECT.into()),
        ))
        .unwrap();
        assert!(store.verify_all().unwrap().is_healthy());
    }
}

#[test]
fn task_sync_cli_ordinary_exchange_names_an_exit_for_every_conflict() {
    let fixture = test_support::temp_home().unwrap();
    let root = fixture.path();
    let a = Host::new(root, "a");
    let b = Host::new(root, "b");
    for title in ["Parent", "Other"] {
        a.work(&["add", title]);
    }
    assert_eq!(a.receipt("export", &[])["route"], "bootstrap");
    a.publish("Publish planning from A");
    assert_eq!(a.receipt("import", &[])["route"], "unchanged");
    let first = directory::read_folder(&a.folder()).unwrap().tree.tasks;
    let parent = first.iter().find(|task| task.title == "Parent").unwrap().id;
    let other = first.iter().find(|task| task.title == "Other").unwrap().id;
    a.work(&["add", "Child", "--under", &parent.0.to_string()]);
    // Adding a child also moves other tasks in the project feed. A file
    // whose bytes stay the same is not rewritten, and the import of this
    // commit relies on that.
    let added = a.receipt("export", &[]);
    assert_eq!(
        (&added["route"], &added["written"]),
        (&"incremental".into(), &1.into())
    );
    let child = directory::read_folder(&a.folder())
        .unwrap()
        .tree
        .tasks
        .into_iter()
        .find(|task| task.title == "Child")
        .unwrap()
        .id;
    a.commit("Add Child on A");
    let confirmed = a.receipt("import", &[]);
    assert_eq!(confirmed["route"], "unchanged");
    assert_eq!(confirmed["changed"], false);
    let reference = |id: engram::WorkId| id.0.to_string();

    // A first export over another host's planning is refused by name: the
    // folder is imported first, or replaced explicitly.
    b.merge_from(&a);
    let (code, message) = b.refusal("export", &[]);
    assert_eq!(code, "task_sync_destination_occupied");
    assert!(message.contains("--empty-basis"), "{message}");
    assert!(message.contains("--rebuild"), "{message}");
    assert_eq!(
        directory::read_folder(&b.folder())
            .unwrap()
            .tree
            .tasks
            .len(),
        3
    );
    b.receipt("import", &["--empty-basis"]);

    // A changes Parent and merges B's change to its Child before exporting:
    // the import refuses and names an exit that only moves the data branch
    // forward, and that exit works.
    a.work(&[
        "update",
        &reference(parent),
        "--title",
        "Parent, edited on A",
    ]);
    b.work(&["update", &reference(child), "--title", "Child, edited on B"]);
    assert_eq!(b.receipt("export", &[])["written"], 1);
    b.publish("Edit Child on B");
    let before_merge = a.head();
    a.merge_from(&b);
    let (code, message) = a.refusal("import", &[]);
    assert_eq!(code, "task_sync_divergent_planning");
    let set_aside = format!("--source={before_merge}");
    assert!(message.contains(&set_aside), "{message}");
    assert!(
        message
            .find("`engram task-sync export DIRECTORY`")
            .zip(message.find("`git revert --no-edit`"))
            .is_some_and(|(confirm, revert)| confirm < revert),
        "{message}"
    );
    let merged = a.head();
    a.git(&[
        "restore",
        &set_aside,
        "--staged",
        "--worktree",
        "--",
        ".engram/tasks",
    ]);
    a.git(&["commit", "-m", "Set B's planning aside"]);
    let aside = a.head();
    assert_eq!(a.receipt("import", &[])["route"], "incremental");
    assert_eq!(a.title(child), "Child");
    assert_eq!(a.title(parent), "Parent, edited on A");
    // A starts on Other before this export, which takes its feed position
    // without rewriting its unchanged file.
    a.work(&["claim", &reference(other)]);
    assert_eq!(a.receipt("export", &[])["written"], 1);
    a.commit("Edit Parent on A");
    let confirmed = a.receipt("export", &[]);
    assert_eq!(confirmed["route"], "unchanged");
    assert_eq!(confirmed["written"], 0);
    a.git(&["revert", "--no-edit", &aside]);
    assert_eq!(a.receipt("import", &[])["route"], "incremental");
    // The branch only moved forward.
    a.git(&["merge-base", "--is-ancestor", &merged, "HEAD"]);
    assert_eq!(a.title(child), "Child, edited on B");
    assert_eq!(a.title(parent), "Parent, edited on A");

    // B's edit to a task A works on is held. A then changes it too: the
    // import holds it as a conflict and goes ahead, the export refuses it
    // by name, and a rebuild writes A's version over the held one and says
    // so.
    b.merge_from(&a);
    assert_eq!(b.receipt("import", &[])["route"], "incremental");
    b.work(&["update", &reference(other), "--title", "Other, edited on B"]);
    assert_eq!(b.receipt("export", &[])["written"], 1);
    b.publish("Edit Other on B");
    a.merge_from(&b);
    let held = a.sync("import", &[]);
    assert_eq!(held.status.code(), Some(3));
    a.work(&["update", &reference(other), "--title", "Other, edited on A"]);
    let conflicted = a.sync("import", &[]);
    assert_eq!(
        conflicted.status.code(),
        Some(3),
        "{}",
        String::from_utf8_lossy(&conflicted.stderr)
    );
    let conflicted: Value = serde_json::from_slice(&conflicted.stdout).unwrap();
    let task = conflicted["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|task| task["task"] == reference(other))
        .unwrap();
    assert_eq!(
        (&task["status"], &task["reason"]),
        (&"held".into(), &"local_planning_changed".into())
    );
    let (code, message) = a.refusal("export", &[]);
    assert_eq!(code, "task_sync_import_conflict");
    assert!(message.contains("--rebuild"), "{message}");
    let rebuilt = a.receipt("export", &["--rebuild"]);
    assert_eq!(
        (&rebuilt["route"], &rebuilt["superseded"]),
        (&"rebuild".into(), &serde_json::json!([reference(other)]))
    );
    assert_eq!(a.task_file(other)["title"], "Other, edited on A");
    a.publish("Keep A's version of Other");
    a.receipt("import", &[]);
    b.merge_from(&a);
    assert_eq!(b.receipt("import", &[])["route"], "incremental");
    assert_eq!(b.title(other), "Other, edited on A");

    // A discarded publication followed by a peer commit needs a named
    // rebuild. Keep A's edit in the merged folder before importing it.
    a.work(&[
        "update",
        &reference(other),
        "--title",
        "Other, edited again on A",
    ]);
    assert_eq!(a.receipt("export", &[])["written"], 1);
    let discarded_basis = root.join("discarded-export.json");
    fs::copy(a.folder().join("project.json"), &discarded_basis).unwrap();
    let local_file = a.folder().join("tasks").join(format!("{}.json", other.0));
    let local_edit = fs::read(&local_file).unwrap();
    a.git(&["checkout", "--", ".engram"]);
    b.work(&[
        "update",
        &reference(child),
        "--title",
        "Child, edited again on B",
    ]);
    assert_eq!(b.receipt("export", &[])["written"], 1);
    b.publish("Edit Child again on B");
    a.merge_from(&b);
    let (code, message) = a.refusal("import", &[]);
    assert_eq!(code, "task_sync_incremental_basis_unavailable");
    assert!(message.contains("--rebuild --basis"), "{message}");
    assert_eq!(a.title(other), "Other, edited again on A");
    a.work(&[
        "update",
        &reference(other),
        "--release",
        "--reason",
        "Resolve the held edit in the committed folder",
    ]);
    fs::write(&local_file, local_edit).unwrap();
    a.commit("Keep the local edit alongside the incoming child");
    assert_eq!(
        a.receipt(
            "import",
            &["--rebuild", "--basis", discarded_basis.to_str().unwrap()]
        )["route"],
        "rebuild",
    );
    assert_eq!(a.title(child), "Child, edited again on B");
    assert_eq!(a.title(other), "Other, edited again on A");
    assert_eq!(a.task_file(other)["title"], "Other, edited again on A");
    for host in [&a, &b] {
        let store = SqliteStore::open(project_database_path(
            &host.home,
            &ProjectId(PROJECT.into()),
        ))
        .unwrap();
        assert!(store.verify_all().unwrap().is_healthy());
    }
}

/// The id of the task titled `title` in the folder `host` last exported.
fn exported_id(host: &Host, title: &str) -> engram::WorkId {
    directory::read_folder(&host.folder())
        .unwrap()
        .tree
        .tasks
        .into_iter()
        .find(|task| task.title == title)
        .unwrap()
        .id
}

/// Hosts A and B, both enrolled on the planning `plan` adds on A, which A
/// published to their shared remote `origin`.
fn published_on_a(root: &Path, plan: impl FnOnce(&Host)) -> (Host, Host) {
    published_on_a_with_flags(root, &[], plan)
}

fn published_on_a_with_flags(
    root: &Path,
    flags: &[&str],
    plan: impl FnOnce(&Host),
) -> (Host, Host) {
    let a = Host::new(root, "a");
    let b = Host::new(root, "b");
    let remote = root.join("data.git");
    fs::create_dir(&remote).unwrap();
    data_worktree::git(&remote, &["init", "--bare"]);
    for host in [&a, &b] {
        host.git(&["remote", "add", "origin", remote.to_str().unwrap()]);
    }
    plan(&a);
    assert_eq!(a.receipt("export", flags)["route"], "bootstrap");
    a.publish("Publish planning from A");
    push(&a);
    b.merge_from(&a);
    let mut import = flags.to_vec();
    import.push("--empty-basis");
    b.receipt("import", &import);
    (a, b)
}

fn task_overlap(message: &str) -> Value {
    let (_, comparison) = message.split_once("task_text_overlaps=").unwrap();
    let mut comparisons: Vec<Value> = serde_json::from_str(comparison).unwrap();
    assert_eq!(comparisons.len(), 1);
    comparisons.pop().unwrap()
}

fn fixture_author() -> engram::ActorContext {
    engram::ActorContext {
        actor_id: "author".into(),
        actor_kind: "test_agent".into(),
        assurance: engram::domain::AssuranceLevel::Asserted,
        run_id: None,
        session_id: Some(engram::SessionId("author-session".into())),
        source_tool: None,
        source_skill: None,
        provenance_chain: Vec::new(),
        reason: "prepare task-sync fixture".into(),
    }
}

fn commit_task_resolution(
    host: &Host,
    task: engram::WorkId,
    final_text: &[u8],
    comparison: &Value,
) -> std::path::PathBuf {
    let tasks = host.folder().join("tasks");
    fs::create_dir_all(&tasks).unwrap();
    fs::write(tasks.join(format!("{}.json", task.0)), final_text).unwrap();
    host.commit("Resolve compared task text");
    write_task_resolution(host, comparison)
}

fn write_task_resolution(host: &Host, comparison: &Value) -> std::path::PathBuf {
    let manifest = host.checkout().join("task-resolution.json");
    fs::write(
        &manifest,
        serde_json::to_vec(&serde_json::json!({
            "resolved_commit": host.head(),
            "overlaps": [comparison]
        }))
        .unwrap(),
    )
    .unwrap();
    manifest
}

fn sync_comparison_files(host: &Host, directory: &Path) -> std::path::PathBuf {
    sync_comparison_files_with(host, directory, &[])
}

fn sync_comparison_files_with(host: &Host, directory: &Path, extra: &[&str]) -> std::path::PathBuf {
    let output = command(&host.home, &host.marker)
        .args(["task-sync", "sync", "--no-push"])
        .args(extra)
        .arg("--comparison-dir")
        .arg(directory)
        .output()
        .unwrap();
    let detail = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{output:?}");
    assert!(detail.contains("Task comparison files written"), "{detail}");
    directory.join(host.head())
}

fn bind_resolution_file(path: &Path, host: &Host) {
    let mut template: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    assert_eq!(template["resolved_commit"], "");
    template["resolved_commit"] = Value::from(host.head());
    fs::write(path, serde_json::to_vec(&template).unwrap()).unwrap();
}

#[test]
fn task_sync_cli_imports_only_the_compared_resolution_and_keeps_an_unrelated_hold() {
    let fixture = test_support::temp_home().unwrap();
    let (a, b) = published_on_a(fixture.path(), |a| {
        a.add_ref("Shared");
        a.add_ref("Other");
    });
    let task = exported_id(&a, "Shared");
    let other = exported_id(&a, "Other");
    let task_ref = task.0.to_string();
    let other_ref = other.0.to_string();
    let base_path = format!(".engram/tasks/{task_ref}.json");
    let base_text = fs::read(a.data().join(&base_path)).unwrap();
    let base: Value = serde_json::from_slice(&base_text).unwrap();
    let base_commit = a.head();
    let local_title = "Local  résumé\u{7f}";
    a.work(&["claim", &other_ref]);
    a.work(&["update", &task_ref, "--title", local_title]);
    b.work(&["update", &task_ref, "--priority", "3"]);
    b.work(&["update", &other_ref, "--title", "Other on B"]);
    assert_eq!(b.receipt("export", &[])["written"], 2);
    b.commit("Publish the incoming planning");
    a.merge_from(&b);

    let (code, message) = a.refusal("import", &[]);
    assert_eq!(code, "task_sync_divergent_planning");
    let inline = task_overlap(&message);
    assert_eq!(
        inline,
        serde_json::json!({
            "task": task_ref,
            "operands_omitted": "metadata_only",
        })
    );
    assert!(!message.contains(local_title), "{message}");
    assert_eq!(a.title(task), local_title);
    let sync = command(&a.home, &a.marker)
        .args(["task-sync", "sync", "--no-push"])
        .output()
        .unwrap();
    assert!(!sync.status.success(), "{sync:?}");
    let refusal = String::from_utf8(sync.stderr).unwrap();
    assert_eq!(task_overlap(&refusal), inline);
    assert!(!refusal.contains(local_title), "{refusal}");

    let inside_data = a.folder().join("comparison files");
    let refused = command(&a.home, &a.marker)
        .args(["task-sync", "sync", "--no-push", "--comparison-dir"])
        .arg(&inside_data)
        .output()
        .unwrap();
    let detail = String::from_utf8_lossy(&refused.stderr);
    assert!(
        !refused.status.success() && detail.contains("outside the data worktree"),
        "{detail}"
    );
    assert!(!inside_data.exists());

    let files = sync_comparison_files(&a, &a.checkout().join("comparison files"));
    let manifest = files.join("resolution.json");
    let generated: Value = serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
    let comparison = generated["overlaps"][0].clone();
    assert_eq!(generated["overlaps"].as_array().unwrap().len(), 1);
    assert_eq!(comparison["task"], task_ref);
    assert_eq!(comparison["incoming_commit"], a.head());
    assert_eq!(comparison["base"], base);
    assert_eq!(comparison["local"]["title"], local_title);
    assert_eq!(comparison["incoming"], a.task_file(task));
    let task_file = format!("{task_ref}.json");
    for side in ["base", "local", "incoming"] {
        let bytes = fs::read(files.join(side).join(&task_file)).unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes).unwrap(),
            comparison[side]
        );
        assert!(!files.join(side).join(format!("{other_ref}.json")).exists());
    }
    let merge = Command::new("git")
        .current_dir(&files)
        .args(["merge-file", "--stdout"])
        .args(["local", "base", "incoming"].map(|side| Path::new(side).join(&task_file)))
        .output()
        .unwrap();
    assert!(merge.status.success(), "{merge:?}");
    let merged: Value = serde_json::from_slice(&merge.stdout).unwrap();
    assert_eq!(merged["title"], local_title);
    assert_eq!(merged["priority"], 3);

    // Select the exact original Git bytes, proving a resolution can net to
    // the base even though the generated normalized document is equivalent.
    fs::write(a.data().join(&base_path), &base_text).unwrap();
    a.commit("Resolve compared task text from the base");
    bind_resolution_file(&manifest, &a);
    assert_eq!(
        data_worktree::git(
            &a.data(),
            &[
                "diff",
                "--name-only",
                &base_commit,
                "HEAD",
                "--",
                &base_path
            ]
        ),
        b"".as_slice()
    );
    let options = ["--task-resolution", manifest.to_str().unwrap()];

    // Plain import sees only the unrelated held change and reaches the
    // resolution commit without seeing the task whose file nets to base.
    assert_eq!(a.sync("import", &[]).status.code(), Some(3));
    assert_eq!(a.title(task), local_title);

    a.work(&["update", &task_ref, "--title", "Moved after comparison"]);
    let (code, message) = a.refusal("import", &options);
    assert_eq!(code, "task_sync_divergent_planning");
    assert!(message.contains("no longer matches"), "{message}");
    assert_eq!(a.title(task), "Moved after comparison");
    assert_eq!(a.title(other), "Other");

    a.work(&["update", &task_ref, "--title", local_title]);
    for _ in 0..2 {
        let output = a.sync("import", &options);
        assert_eq!(output.status.code(), Some(3), "{output:?}");
        let receipt: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(receipt["route"], "incremental");
        assert!(
            receipt["tasks"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| { row["task"] == other_ref && row["status"] == "held" })
        );
        assert_eq!(a.title(task), "Shared");
        assert_eq!(a.title(other), "Other");
    }
}

#[test]
fn task_sync_cli_rolls_back_a_held_resolution_before_a_plain_successor_import() {
    let fixture = test_support::temp_home().unwrap();
    let (a, b) = published_on_a(fixture.path(), |a| {
        a.add_ref("Shared");
        a.add_ref("Other");
    });
    let task = exported_id(&a, "Shared");
    let other = exported_id(&a, "Other");
    let task_ref = task.0.to_string();
    a.work(&["update", &task_ref, "--title", "Local"]);
    b.work(&["update", &task_ref, "--title", "Incoming"]);
    b.work(&["update", &other.0.to_string(), "--title", "Incoming other"]);
    assert_eq!(b.receipt("export", &[])["written"], 2);
    b.commit("Publish incoming planning");
    a.merge_from(&b);
    let (_, detail) = a.refusal("import", &[]);
    assert_eq!(
        task_overlap(&detail),
        serde_json::json!({
            "task": task_ref,
            "operands_omitted": "metadata_only",
        })
    );
    assert!(!detail.contains("Incoming"), "{detail}");
    let cmp_files = sync_comparison_files(&a, &a.checkout().join("rollback comparison"));
    let generated: Value =
        serde_json::from_slice(&fs::read(cmp_files.join("resolution.json")).unwrap()).unwrap();
    let comparison = generated["overlaps"][0].clone();

    // Keeping the incoming bytes still takes one explicit resolution commit.
    a.git(&["commit", "--allow-empty", "-m", "Select incoming task text"]);
    let manifest = write_task_resolution(&a, &comparison);
    let mut options = vec!["--task-resolution", manifest.to_str().unwrap()];
    a.work(&["claim", &task_ref]);
    let (code, detail) = a.refusal("import", &options);
    assert_eq!(code, "task_sync_import_conflict");
    assert!(
        detail.contains(&task_ref) && detail.contains("rolled back"),
        "{detail}"
    );
    assert_eq!(a.title(task), "Local");
    assert_eq!(a.title(other), "Other");
    a.work(&[
        "update",
        &task_ref,
        "--release",
        "--reason",
        "Resume task import",
    ]);

    options.push("--dry-run");
    let retry = a.receipt("import", &options);
    assert!(
        retry["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| { row["task"] == task_ref && row["status"] == "applied" })
    );
    assert_eq!(a.title(task), "Local");

    let mut successor = a.task_file(task);
    successor["title"] = Value::from("Unselected successor");
    fs::write(
        a.folder().join("tasks").join(format!("{task_ref}.json")),
        serde_json::to_vec(&successor).unwrap(),
    )
    .unwrap();
    a.commit("Change the compared task again");
    let (code, detail) = a.refusal("import", &[]);
    assert_eq!(code, "task_sync_divergent_planning");
    assert_eq!(
        task_overlap(&detail),
        serde_json::json!({
            "task": task_ref,
            "operands_omitted": "metadata_only",
        })
    );
    assert!(!detail.contains("Unselected successor"), "{detail}");
    let successor_files = sync_comparison_files(&a, &a.checkout().join("successor comparison"));
    let successor_manifest: Value =
        serde_json::from_slice(&fs::read(successor_files.join("resolution.json")).unwrap())
            .unwrap();
    assert_eq!(
        successor_manifest["overlaps"][0]["incoming"]["title"],
        "Unselected successor"
    );
    assert_eq!(a.title(task), "Local");
    assert_eq!(a.title(other), "Other");
}

#[test]
fn task_sync_cli_resolution_reader_round_trips_large_escaped_operands() {
    use engram::task_sync::folder_resolution::{TaskTextOverlap, TaskTextResolution};
    use std::io::{BufWriter, Write};

    let fixture = test_support::temp_home().unwrap();
    let host = Host::new(fixture.path(), "a");
    host.add_ref("Shared");
    host.receipt("export", &[]);
    host.commit("Record the compared folder");
    let compared = host.head();
    host.git(&["commit", "--allow-empty", "-m", "Select incoming task text"]);
    let resolved = host.head();
    let mut document = directory::read_folder(&host.folder())
        .unwrap()
        .tree
        .tasks
        .remove(0);
    let text = "é\"\\\n".repeat(120_000);
    document.outcome = format!("{text}Base");
    assert!(serde_json::to_vec(&document).unwrap().len() < 1024 * 1024);
    let mut overlaps = Vec::new();
    for _ in 0..6 {
        document.id = engram::WorkId(uuid::Uuid::new_v4());
        let mut local = document.clone();
        local.outcome = format!("{text}Local");
        let mut incoming = document.clone();
        incoming.outcome = format!("{text}Incoming");
        overlaps.push(TaskTextOverlap {
            task: document.id,
            incoming_commit: compared.clone(),
            base: Some(document.clone()),
            local: Some(local),
            incoming: Some(incoming),
        });
    }
    let manifest = host.checkout().join("large-resolution.json");
    {
        let mut file = BufWriter::new(fs::File::create(&manifest).unwrap());
        write!(file, "{{\"resolved_commit\":\"{resolved}\",\"overlaps\":").unwrap();
        serde_json::to_writer(&mut file, &overlaps).unwrap();
        file.write_all(b"}").unwrap();
        file.flush().unwrap();
    }
    assert!(fs::metadata(&manifest).unwrap().len() > 16 * 1024 * 1024);
    let read = TaskTextResolution::read(&manifest).unwrap();
    assert_eq!(read.resolved_commit, resolved);
    assert_eq!(read.overlaps.len(), overlaps.len());
    // Report the first changed row without printing megabytes of task text.
    assert_eq!(
        read.overlaps
            .iter()
            .zip(&overlaps)
            .position(|(row, expected)| row != expected),
        None
    );

    document.outcome = "x".repeat(2 * 1024 * 1024);
    let excess = TaskTextOverlap {
        task: document.id,
        incoming_commit: compared,
        base: None,
        local: Some(document),
        incoming: None,
    };
    fs::write(
        &manifest,
        serde_json::to_vec(&serde_json::json!({
            "resolved_commit": resolved, "overlaps": [excess]
        }))
        .unwrap(),
    )
    .unwrap();
    let error = TaskTextResolution::read(&manifest).unwrap_err();
    assert!(
        error.to_string().contains("operand exceeds 2 MiB"),
        "{error:#}"
    );

    // Serde accepts the same document as a positional struct. Its compact
    // size stays legal while padding pushes it over the wire limit.
    let doc = read.overlaps[0].base.as_ref().unwrap();
    let mut fields = serde_json::to_value(doc).unwrap();
    fields["notes"] = serde_json::json!([]);
    fields["decisions"] = serde_json::json!([]);
    fields["activity"] = serde_json::json!({});
    let positional = Value::Array(
        [
            "id",
            "external_ref",
            "title",
            "outcome",
            "acceptance",
            "acceptance_bindings",
            "evaluation_mode",
            "kind",
            "priority",
            "labels",
            "assigned_to",
            "deferred_until",
            "lifecycle",
            "parent_id",
            "child_requirement",
            "prerequisites",
            "blockers",
            "superseded_by",
            "disposal_reason",
            "completion",
            "notes",
            "decisions",
            "activity",
        ]
        .iter()
        .map(|key| fields[*key].take())
        .collect(),
    );
    let parsed: engram::task_sync::TaskDocument =
        serde_json::from_value(positional.clone()).unwrap();
    assert_eq!(&parsed, doc);
    let bytes = serde_json::to_vec(&positional).unwrap();
    {
        let mut file = BufWriter::new(fs::File::create(&manifest).unwrap());
        write!(file,
            "{{\"resolved_commit\":\"{resolved}\",\"overlaps\":[{{\"task\":\"{}\",\"incoming_commit\":\"{}\",\"base\":null,\"local\":[",
            doc.id.0, read.overlaps[0].incoming_commit,
        ).unwrap();
        file.write_all(&vec![b' '; 12 * 1024 * 1024]).unwrap();
        file.write_all(&bytes[1..]).unwrap();
        file.write_all(b",\"incoming\":null}]}").unwrap();
        file.flush().unwrap();
    }
    let error = TaskTextResolution::read(&manifest).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("operand exceeds its encoded byte limit"),
        "{error:#}"
    );
}

#[test]
fn task_sync_cli_resolves_an_incoming_removal_and_keeps_a_local_note_owed() {
    let fixture = test_support::temp_home().unwrap();
    let (a, b, task) = noted_exchange(fixture.path());
    let task_ref = task.0.to_string();
    let path = format!(".engram/tasks/{task_ref}.json");
    let base_text = fs::read(a.data().join(&path)).unwrap();
    a.work(&["claim", &task_ref]);
    a.work(&["note", "Local note still needs export"]);
    a.work(&["update", &task_ref, "--title", "Locally edited"]);
    a.work(&[
        "update",
        &task_ref,
        "--release",
        "--reason",
        "Resolve task planning",
    ]);

    b.git(&["rm", "--", &path]);
    b.commit("Remove incoming task");
    a.merge_from(&b);
    let (code, detail) = a.refusal("import", &[]);
    assert_eq!(code, "task_sync_divergent_planning");
    assert_eq!(
        task_overlap(&detail),
        serde_json::json!({
            "task": task_ref,
            "operands_omitted": "metadata_only",
        })
    );
    assert!(!detail.contains("Locally edited"), "{detail}");
    let cmp_files = sync_comparison_files_with(
        &a,
        &a.checkout().join("removal comparison"),
        &["--origin-machine", "host-a"],
    );
    let generated: Value =
        serde_json::from_slice(&fs::read(cmp_files.join("resolution.json")).unwrap()).unwrap();
    let comparison = generated["overlaps"][0].clone();
    assert_eq!(comparison["task"], task_ref);
    assert!(
        comparison
            .as_object()
            .unwrap()
            .get("incoming")
            .is_some_and(Value::is_null)
    );
    let manifest = commit_task_resolution(&a, task, &base_text, &comparison);

    assert_eq!(
        a.receipt("import", &["--task-resolution", manifest.to_str().unwrap()])["route"],
        "incremental"
    );
    assert_eq!(a.title(task), "Shared");
    assert_eq!(a.receipt("export", &NOTES_A)["written"], 1);
    let exported = a.task_file(task);
    assert!(
        exported["notes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|note| { note["body"] == "Local note still needs export" }),
        "{exported}"
    );
}

#[test]
fn task_sync_cli_compares_unpublished_notes_without_borrowing_the_peer_alias() {
    let fixture = test_support::temp_home().unwrap();
    let (a, b, task) = noted_exchange(fixture.path());
    let task_ref = task.0.to_string();
    b.work(&["claim", &task_ref]);
    b.work(&["note", "Native note from B"]);
    b.work(&["update", &task_ref, "--title", "Title on B"]);
    b.work(&[
        "update",
        &task_ref,
        "--release",
        "--reason",
        "Resolve planning",
    ]);
    a.work(&["update", &task_ref, "--title", "Title on A"]);
    assert_eq!(a.receipt("export", &NOTES_A)["written"], 1);
    a.commit("Publish A's title");
    b.merge_from(&a);

    let (code, detail) = b.refusal("import", &[]);
    assert_eq!(code, "task_sync_divergent_planning");
    assert_eq!(
        task_overlap(&detail),
        serde_json::json!({
            "task": task_ref,
            "operands_omitted": "metadata_only",
        })
    );
    assert!(!detail.contains("Title on B"), "{detail}");
    assert!(!detail.contains("Title on A"), "{detail}");
    let cmp_files = sync_comparison_files_with(
        &b,
        &b.checkout().join("unpublished comparison"),
        &["--origin-machine", "host-b"],
    );
    let generated: Value =
        serde_json::from_slice(&fs::read(cmp_files.join("resolution.json")).unwrap()).unwrap();
    let comparison = generated["overlaps"][0].clone();
    assert_eq!(comparison["local"]["title"], "Title on B");
    assert!(comparison["local"]["notes"].is_null(), "{comparison}");
    let chosen = serde_json::to_vec(&comparison["local"]).unwrap();
    let manifest = commit_task_resolution(&b, task, &chosen, &comparison);
    assert_eq!(
        b.receipt("import", &["--task-resolution", manifest.to_str().unwrap()])["route"],
        "incremental"
    );

    assert_eq!(b.receipt("export", &NOTES_B)["written"], 1);
    let exported = b.task_file(task);
    assert!(
        exported["notes"].as_array().unwrap().iter().any(|note| {
            note["body"] == "Native note from B" && note["origin_machine"] == "host-b"
        }),
        "{exported}"
    );
}

#[test]
fn task_sync_cli_reintroduced_retired_resolution_is_an_id_collision() {
    let fixture = test_support::temp_home().unwrap();
    let (publisher, receiver) = published_on_a(fixture.path(), |origin| {
        origin.add_ref("Shared");
    });
    let task = exported_id(&receiver, "Shared");
    let task_ref = task.0.to_string();
    let path = format!(".engram/tasks/{task_ref}.json");
    let original = fs::read(receiver.data().join(&path)).unwrap();
    let mut store = SqliteStore::open(project_database_path(
        &receiver.home,
        &ProjectId(PROJECT.into()),
    ))
    .unwrap();
    // Native creation starts a run on the publisher. The receiver imported only planning.
    assert!(store.latest_work_run(task).unwrap().is_none());
    let revision = store.get_work_item(task).unwrap().revision;
    store
        .revise_work(
            &engram::ReviseWorkRequest {
                work_id: task,
                expected_revision: revision,
                patch: engram::WorkRevisionPatch {
                    title: Some("Local".into()),
                    ..Default::default()
                },
                authority: engram::WorkPlanningAuthority::Project,
                actor: fixture_author(),
                idempotency_key: format!("retirement-fixture-{}", task.0),
                updated_at: chrono::Utc::now(),
            },
            &engram::DevelopmentNoopRedactor,
        )
        .unwrap();
    drop(store);
    publisher.git(&["rm", "--", &path]);
    publisher.commit("Remove the shared task");
    receiver.merge_from(&publisher);
    let (code, detail) = receiver.refusal("import", &[]);
    assert_eq!(code, "task_sync_divergent_planning");
    assert_eq!(
        task_overlap(&detail),
        serde_json::json!({
            "task": task_ref,
            "operands_omitted": "metadata_only",
        })
    );
    assert!(!detail.contains("\"Local\""), "{detail}");
    let files = sync_comparison_files(&receiver, &receiver.checkout().join("removal comparison"));
    let name = format!("{task_ref}.json");
    assert!(files.join("base").join(&name).is_file());
    assert!(files.join("local").join(&name).is_file());
    assert!(!files.join("incoming").join(&name).exists());
    let manifest = files.join("resolution.json");
    let generated: Value = serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
    assert_eq!(generated["overlaps"].as_array().unwrap().len(), 1);
    assert_eq!(generated["overlaps"][0]["task"], task_ref);
    assert!(
        generated["overlaps"][0]["incoming"].is_null(),
        "{generated}"
    );
    receiver.git(&["commit", "--allow-empty", "-m", "Select the removal"]);
    bind_resolution_file(&manifest, &receiver);
    assert_eq!(
        receiver.receipt("import", &["--task-resolution", manifest.to_str().unwrap()])["route"],
        "incremental"
    );

    fs::create_dir_all(receiver.folder().join("tasks")).unwrap();
    fs::write(receiver.data().join(&path), original).unwrap();
    receiver.commit("Reintroduce the retired task file");
    let output = receiver.sync("import", &[]);
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    let receipt: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(
        receipt["tasks"].as_array().unwrap().iter().any(|row| {
            row["task"] == task_ref && row["status"] == "refused" && row["reason"] == "id_collision"
        }),
        "{receipt}"
    );
    assert!(
        !receipt.to_string().contains("task_text_overlaps="),
        "{receipt}"
    );
}

#[test]
fn task_sync_cli_large_held_comparison_preserves_unrelated_import() {
    let fixture = test_support::temp_home().unwrap();
    let (a, b, task) = noted_exchange(fixture.path());
    b.add_ref("First smaller overlap");
    b.add_ref("Second smaller overlap");
    b.receipt("export", &NOTES_B);
    b.commit("Publish tasks for the combined comparison");
    a.merge_from(&b);
    a.receipt("import", &[]);
    let first = exported_id(&b, "First smaller overlap");
    let second = exported_id(&b, "Second smaller overlap");
    for id in [task, first, second] {
        let reference = id.0.to_string();
        a.work(&["claim", &reference]);
        b.work(&["update", &reference, "--title", "Incoming"]);
    }
    assert_eq!(b.receipt("export", &NOTES_B)["written"], 3);
    b.commit("Publish the held edits");
    a.merge_from(&b);
    assert_eq!(a.sync("import", &[]).status.code(), Some(3));
    let body = "sample ".repeat(8_250);
    for (task, count) in [(task, 40), (first, 26), (second, 26)] {
        a.work(&["update", &task.0.to_string(), "--title", "Local"]);
        let mut store =
            SqliteStore::open(project_database_path(&a.home, &ProjectId(PROJECT.into()))).unwrap();
        let revision = store.get_work_item(task).unwrap().revision;
        let claim = store.current_work_claim(task).unwrap().unwrap();
        for index in 0..count {
            store
                .record_work_evidence(
                    &engram::RecordWorkEvidenceRequest {
                        work_id: task,
                        run_id: claim.run_id,
                        expected_work_revision: revision,
                        holder: claim.holder.clone(),
                        claim_id: claim.claim_id,
                        claim_fence: claim.fence,
                        summary: format!("Planning note {index} {body} end"),
                        refs: Vec::new(),
                        actor: fixture_author(),
                        idempotency_key: format!("large-held-comparison-{}-{index}", task.0),
                        recorded_at: chrono::Utc::now(),
                    },
                    &engram::DevelopmentNoopRedactor,
                )
                .unwrap();
        }
    }

    b.add_ref("Unrelated");
    let exported = b.receipt("export", &NOTES_B);
    assert_eq!(exported["written"], 1);
    let unrelated = exported_id(&b, "Unrelated");
    b.commit("Publish unrelated planning");
    a.merge_from(&b);
    let output = a.sync("import", &[]);
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    let stdout_text = String::from_utf8_lossy(&output.stdout);
    let stderr_text = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stdout_text.contains("Planning note") && !stderr_text.contains("Planning note"),
        "inline import output must stay metadata-only without task/note bodies"
    );
    let receipt: Value = serde_json::from_slice(&output.stdout).unwrap();
    let rows = receipt["tasks"].as_array().unwrap();
    let held = rows
        .iter()
        .find(|row| row["task"] == task.0.to_string())
        .unwrap();
    assert_eq!(held["status"], "held");
    let detail = held["detail"].as_str().unwrap();
    assert!(
        !detail.contains("operand exceeds 2 MiB"),
        "default inline held-overlap output without --comparison-dir must not let private operand limits change the metadata-only diagnostic: {detail}"
    );
    for id in [task, first, second] {
        let id_str = id.0.to_string();
        let row = rows.iter().find(|row| row["task"] == id_str).unwrap();
        assert_eq!(row["status"], "held");
        let detail = row["detail"].as_str().unwrap();
        assert_eq!(
            task_overlap(detail),
            serde_json::json!({
                "task": id_str,
                "operands_omitted": "metadata_only",
            })
        );
    }
    assert_eq!(a.title(task), "Local");
    assert_eq!(a.title(unrelated), "Unrelated");

    // Releasing the held tasks (including the oversized >2 MiB task) must keep
    // the oversized task out of private tree construction and report the
    // set-aside recovery path instead of aborting at the 1 MiB file-size guard.
    for id in [task, first, second] {
        a.work(&[
            "update",
            &id.0.to_string(),
            "--release",
            "--reason",
            "Check oversized released recovery",
        ]);
    }
    let released_sync = command(&a.home, &a.marker)
        .args([
            "task-sync",
            "sync",
            "--no-push",
            "--origin-machine",
            "host-a",
        ])
        .output()
        .unwrap();
    let released_err = String::from_utf8_lossy(&released_sync.stderr);
    assert!(
        !released_sync.status.success()
            && !released_err.contains("Planning note")
            && !released_err.contains("exceeds the 1048576")
            && released_err.contains("operand exceeds 2 MiB")
            && released_err.contains("set-aside"),
        "{released_err}"
    );
}

/// Publish `host`'s data branch to the shared remote, fast-forward only.
fn push(host: &Host) {
    host.git(&["push", "origin", "HEAD:refs/heads/engram-data"]);
    let remote = host.checkout().parent().unwrap().join("data.git");
    let tip = data_worktree::git(&remote, &["rev-parse", "refs/heads/engram-data"]);
    assert_eq!(String::from_utf8(tip).unwrap().trim(), host.head());
}

/// The arguments of the backticked command starting with `program` that
/// `message` prints, without the program itself.
fn printed_command(message: &str, program: &str) -> Vec<String> {
    let printed = message
        .split('`')
        .find(|part| part.starts_with(program))
        .unwrap_or_else(|| panic!("{message}"));
    printed[program.len()..]
        .split_whitespace()
        .map(str::to_owned)
        .collect()
}

/// A task held because this host works on it is read again at every import.
/// A works on `held`, so B's `held_change` waits on A as held. A then makes
/// its `unpublished` change and, before exporting it, takes B's Newcomer
/// under `newcomer_parent`: the import refuses and names the set-aside, which
/// A runs exactly as printed. The tasks `held_change` changed, named by their
/// titles after it, stay held for A's unpublished planning while the rest of
/// that import applies; after the export and the revert, releasing `held`
/// lets them in. Returns Newcomer and the held tasks.
fn run_printed_set_aside(
    a: &Host,
    b: &Host,
    held: engram::WorkId,
    held_change: impl FnOnce(&Host) -> Vec<&'static str>,
    unpublished: impl FnOnce(&Host),
    expected_paths: impl FnOnce(&[engram::WorkId]) -> Vec<String>,
    newcomer_parent: engram::WorkId,
) -> (engram::WorkId, Vec<engram::WorkId>) {
    a.work(&["claim", &held.0.to_string()]);
    let waiting = held_change(b);
    assert_eq!(b.receipt("export", &[])["written"], waiting.len());
    let waiting = waiting
        .into_iter()
        .map(|title| exported_id(b, title))
        .collect::<Vec<_>>();
    b.publish("Change planning under A's work on B");
    a.merge_from(b);
    assert_eq!(a.sync("import", &[]).status.code(), Some(3));

    unpublished(a);
    b.work(&["add", "Newcomer", "--under", &newcomer_parent.0.to_string()]);
    assert_eq!(b.receipt("export", &[])["written"], 1);
    let newcomer = exported_id(b, "Newcomer");
    b.publish("Add Newcomer on B");
    let before_merge = a.head();
    a.merge_from(b);
    let merged = a.head();
    let (code, message) = a.refusal("import", &[]);
    assert_eq!(code, "task_sync_divergent_planning");

    let aside = set_aside_as_printed(a, &message, &before_merge);
    let imported = a.sync("import", &[]);
    assert_eq!(
        imported.status.code(),
        Some(3),
        "{}",
        String::from_utf8_lossy(&imported.stderr)
    );
    let imported: Value = serde_json::from_slice(&imported.stdout).unwrap();
    let paths = expected_paths(&waiting);
    assert_eq!(paths.len(), waiting.len());
    let paths = waiting
        .iter()
        .map(|id| id.0.to_string())
        .zip(paths)
        .collect::<std::collections::BTreeMap<_, _>>();
    let still_held = imported["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|task| task["status"] == "held")
        .map(|task| {
            let detail = task["detail"].as_str().unwrap();
            let id = task["task"].as_str().unwrap();
            assert!(
                detail.contains(&format!("{} (unpublished task", paths[id])),
                "{detail}"
            );
            (id.to_owned(), task["reason"].clone())
        })
        .collect::<std::collections::BTreeMap<_, _>>();
    assert_eq!(
        still_held,
        waiting
            .iter()
            .map(|id| (id.0.to_string(), Value::from("local_planning_unpublished")))
            .collect::<std::collections::BTreeMap<_, _>>()
    );
    assert_eq!(a.receipt("export", &[])["written"], 1);
    a.publish("Publish A's planning");
    a.git(&["revert", "--no-edit", &aside]);
    a.work(&[
        "update",
        &held.0.to_string(),
        "--release",
        "--reason",
        "B's planning is taken",
    ]);
    assert_eq!(a.receipt("import", &[])["route"], "incremental");
    // The branch only moved forward, both hosts' changes are here, and the
    // result publishes by fast-forward.
    a.git(&["merge-base", "--is-ancestor", &merged, "HEAD"]);
    assert_eq!(a.title(newcomer), "Newcomer");
    push(a);
    b.merge_from(a);
    assert_eq!(b.receipt("import", &[])["route"], "incremental");
    (newcomer, waiting)
}

/// The set-aside command a divergence refusal prints, run exactly as given:
/// it sets aside what the other host added since this host's last import,
/// which the commit before the merge holds. Returns the set-aside commit.
fn set_aside_as_printed(host: &Host, message: &str, before_merge: &str) -> String {
    let restore = printed_command(message, "git ");
    assert!(
        restore.contains(&format!("--source={before_merge}")),
        "{message}"
    );
    host.git(&restore.iter().map(String::as_str).collect::<Vec<_>>());
    host.git(&["commit", "-m", "Set the other host's planning aside"]);
    host.head()
}

#[test]
fn task_sync_cli_the_printed_set_aside_works_beside_a_held_task() {
    let fixture = test_support::temp_home().unwrap();
    let (a, b) = published_on_a(fixture.path(), |a| {
        let parent = a.add_ref("Parent");
        a.work(&["add", "Sibling", "--under", &parent]);
        a.work(&["add", "Held", "--under", &parent]);
    });
    let (parent, sibling, held) = (
        exported_id(&a, "Parent"),
        exported_id(&a, "Sibling"),
        exported_id(&a, "Held"),
    );
    run_printed_set_aside(
        &a,
        &b,
        held,
        |b| {
            b.work(&[
                "update",
                &held.0.to_string(),
                "--title",
                "Held, edited on B",
            ]);
            vec!["Held, edited on B"]
        },
        |a| {
            a.work(&[
                "update",
                &sibling.0.to_string(),
                "--title",
                "Sibling, edited on A",
            ]);
        },
        |_| {
            vec![format!(
                "{} --local parent--> {} <--local parent-- {}",
                held.0, parent.0, sibling.0
            )]
        },
        parent,
    );
    assert_eq!(a.title(held), "Held, edited on B");
    assert_eq!(a.title(sibling), "Sibling, edited on A");
    assert_eq!(b.title(sibling), "Sibling, edited on A");
}

#[test]
fn task_sync_cli_complete_import_keeps_a_retained_local_task_owed_to_the_export() {
    let fixture = test_support::temp_home().unwrap();
    let root = fixture.path();
    let a = Host::new(root, "a");
    let b = Host::new(root, "b");
    b.work(&["add", "Shared from B"]);
    assert_eq!(b.receipt("export", &[])["route"], "bootstrap");
    b.publish("Publish planning from B");
    a.work(&["add", "Only on A"]);
    assert_eq!(a.receipt("export", &[])["route"], "bootstrap");
    let own_basis = root.join("a-basis.json");
    fs::copy(a.folder().join("project.json"), &own_basis).unwrap();
    let only_on_a = directory::read_folder(&a.folder()).unwrap().tree.tasks[0].id;
    a.commit("Compose planning on A before selecting the shared branch");

    // A takes B's folder in place of its own and imports it completely: B's
    // task joins, and A's own task, which no shared folder has held, stays
    // A's and is owed to A's next export.
    let source = b.checkout().to_str().unwrap().to_owned();
    a.git(&["fetch", &source, "engram-data"]);
    a.git(&["reset", "--hard", "FETCH_HEAD"]);
    let rebuilt = a.receipt(
        "import",
        &["--rebuild", "--basis", own_basis.to_str().unwrap()],
    );
    assert_eq!(rebuilt["route"], "rebuild");
    assert_eq!(a.title(only_on_a), "Only on A");
    let exported = a.receipt("export", &[]);
    assert_eq!(
        (
            &exported["route"],
            &exported["written"],
            &exported["task_count"]
        ),
        (&"incremental".into(), &1.into(), &2.into())
    );
    assert_eq!(a.task_file(only_on_a)["title"], "Only on A");
}

#[test]
fn task_sync_cli_another_hosts_supersession_and_cancellation_import_incrementally_and_return_unchanged()
 {
    let fixture = test_support::temp_home().unwrap();
    let root = fixture.path();
    let a = Host::new(root, "a");
    let b = Host::new(root, "b");
    for title in ["Old", "Replacement", "Dropped"] {
        a.work(&["add", title]);
    }
    assert_eq!(a.receipt("export", &[])["route"], "bootstrap");
    a.publish("Publish planning from A");
    assert_eq!(a.receipt("import", &[])["route"], "unchanged");
    let tasks = directory::read_folder(&a.folder()).unwrap().tree.tasks;
    let id = |title: &str| tasks.iter().find(|task| task.title == title).unwrap().id;
    let (old, replacement, dropped) = (id("Old"), id("Replacement"), id("Dropped"));
    b.merge_from(&a);
    b.receipt("import", &["--empty-basis"]);
    let item = |host: &Host, id: engram::WorkId| {
        SqliteStore::open(project_database_path(
            &host.home,
            &ProjectId(PROJECT.into()),
        ))
        .unwrap()
        .get_work_item(id)
        .unwrap()
    };

    // A supersedes one open task with another and cancels a third.
    a.work(&[
        "update",
        &old.0.to_string(),
        "--supersede-with",
        &replacement.0.to_string(),
        "--reason",
        "Folded into the replacement",
    ]);
    a.work(&[
        "update",
        &dropped.0.to_string(),
        "--cancel",
        "No longer needed",
    ]);
    assert_eq!(a.receipt("export", &[])["written"], 2);
    a.commit("Supersede and cancel on A");

    // B takes both through the ordinary incremental import.
    b.merge_from(&a);
    let imported = b.receipt("import", &[]);
    assert_eq!(imported["route"], "incremental");
    let statuses = imported["tasks"].as_array().unwrap();
    assert_eq!(statuses.len(), 2, "{imported}");
    assert!(
        statuses.iter().all(|task| task["status"] == "applied"),
        "{imported}"
    );
    let superseded = item(&b, old);
    assert_eq!(superseded.lifecycle, engram::WorkLifecycle::Superseded);
    assert_eq!(superseded.superseded_by, Some(replacement));
    assert_eq!(
        item(&b, dropped).lifecycle,
        engram::WorkLifecycle::Cancelled
    );
    assert_eq!(
        b.task_file(old)["disposal_reason"],
        "Folded into the replacement"
    );

    // B's own export carries the same lifecycle, replacement and reason, so
    // it writes nothing; the same folder again changes nothing.
    assert_eq!(b.receipt("export", &[])["route"], "unchanged");
    let revisions = [old, dropped].map(|id| item(&b, id).revision);
    let repeat = b.receipt("import", &[]);
    assert_eq!(repeat["route"], "unchanged", "{repeat}");
    assert_ne!(repeat["changed"], true, "{repeat}");
    assert!(
        repeat["tasks"]
            .as_array()
            .is_none_or(std::vec::Vec::is_empty),
        "{repeat}"
    );
    assert_eq!([old, dropped].map(|id| item(&b, id).revision), revisions);
    assert_eq!(b.receipt("export", &[])["route"], "unchanged");
}

/// Two hosts enrolled on host A's published task after A renamed it,
/// published the rename and B imported it, and that task's id.
fn published_rename(root: &Path) -> (Host, Host, engram::WorkId) {
    let a = Host::new(root, "a");
    let b = Host::new(root, "b");
    a.work(&["add", "Shared"]);
    assert_eq!(a.receipt("export", &[])["route"], "bootstrap");
    a.publish("Publish planning from A");
    assert_eq!(a.receipt("import", &[])["route"], "unchanged");
    let id = directory::read_folder(&a.folder()).unwrap().tree.tasks[0].id;
    b.merge_from(&a);
    b.receipt("import", &["--empty-basis"]);
    let reference = id.0.to_string();
    a.work(&["update", &reference, "--title", "Renamed on A"]);
    assert_eq!(a.receipt("export", &[])["written"], 1);
    a.publish("Rename on A");
    b.merge_from(&a);
    assert_eq!(b.receipt("import", &[])["route"], "incremental");
    assert_eq!(b.title(id), "Renamed on A");
    (a, b, id)
}

#[test]
fn task_sync_cli_a_local_revert_of_a_published_edit_meets_another_hosts_edit_as_divergence() {
    let fixture = test_support::temp_home().unwrap();
    let (a, b, id) = published_rename(fixture.path());
    let reference = id.0.to_string();
    // A returns the title to what its baseline still holds: a planning edit
    // after what A published, which another host's edit never overwrites.
    a.work(&["update", &reference, "--title", "Shared"]);
    b.work(&["update", &reference, "--title", "Renamed on A, then on B"]);
    assert_eq!(b.receipt("export", &[])["written"], 1);
    b.publish("Rename on B");
    a.merge_from(&b);
    let (code, message) = a.refusal("import", &[]);
    assert_eq!(code, "task_sync_divergent_planning");
    assert!(message.contains(&reference), "{message}");
    assert_eq!(a.title(id), "Shared");
}

#[test]
fn task_sync_cli_an_exact_revert_of_a_rebuilt_folder_is_imported() {
    let fixture = test_support::temp_home().unwrap();
    let root = fixture.path();
    let a = Host::new(root, "a");
    let b = Host::new(root, "b");
    a.work(&["add", "Shared"]);
    assert_eq!(a.receipt("export", &[])["route"], "bootstrap");
    a.publish("Publish planning from A");
    assert_eq!(a.receipt("import", &[])["route"], "unchanged");
    let shared = directory::read_folder(&a.folder()).unwrap().tree.tasks[0].id;
    let reference = shared.0.to_string();
    let file = format!("tasks/{reference}.json");
    let original = fs::read(a.folder().join(&file)).unwrap();
    b.merge_from(&a);
    b.receipt("import", &["--empty-basis"]);

    // A renames the task and rewrites the complete folder; B imports that,
    // renames it back and publishes the file exactly as it was at A's last
    // import.
    a.work(&["update", &reference, "--title", "Shared, renamed on A"]);
    assert_eq!(a.receipt("export", &["--rebuild"])["route"], "rebuild");
    a.publish("Rebuild the folder on A");
    b.merge_from(&a);
    b.receipt("import", &[]);
    assert_eq!(b.title(shared), "Shared, renamed on A");
    b.work(&["update", &reference, "--title", "Shared"]);
    b.receipt("export", &[]);
    b.publish("Rename Shared back on B");
    assert_eq!(fs::read(b.folder().join(&file)).unwrap(), original);

    // A compares B's revert with its own confirmed rebuild commit. The
    // resulting delta contains the task even though it matches A's last import.
    a.merge_from(&b);
    assert_eq!(a.receipt("import", &[])["route"], "incremental");
    assert_eq!(a.title(shared), "Shared");
    assert_eq!(a.receipt("export", &[])["route"], "unchanged");
}

#[test]
fn task_sync_cli_takes_the_merged_choice_and_recovers_a_discarded_exact_export() {
    let fixture = test_support::temp_home().unwrap();
    let root = fixture.path();
    let a = Host::new(root, "a");
    let b = Host::new(root, "b");
    a.work(&["add", "Shared"]);
    assert_eq!(a.receipt("export", &[])["route"], "bootstrap");
    a.publish("Publish planning from A");
    let enrolled = a.receipt("import", &[]);
    assert_eq!(enrolled["route"], "unchanged");
    let shared = directory::read_folder(&a.folder()).unwrap().tree.tasks[0].id;
    let reference = shared.0.to_string();
    b.merge_from(&a);
    b.receipt("import", &["--empty-basis"]);

    // Both hosts change the same task and commit; A merges B and keeps B's
    // version. A's own commit is still in the history, so its write was
    // published, and the import applies B's version.
    a.work(&["update", &reference, "--title", "Shared, edited on A"]);
    assert_eq!(a.receipt("export", &[])["written"], 1);
    a.publish("Edit Shared on A");
    b.work(&["update", &reference, "--title", "Shared, edited on B"]);
    assert_eq!(b.receipt("export", &[])["written"], 1);
    b.publish("Edit Shared on B");
    let source = b.checkout().to_str().unwrap().to_owned();
    a.git(&["fetch", &source, "engram-data"]);
    let data = a.data();
    let merge = Command::new("git")
        .current_dir(&data)
        .args(identity(&["merge", "--no-ff", "--no-commit", "FETCH_HEAD"]))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", data.join(".gitconfig-absent"))
        .output()
        .unwrap();
    assert!(
        merge.status.code().is_some_and(|code| code <= 1),
        "{}",
        String::from_utf8_lossy(&merge.stderr)
    );
    let path = format!(".engram/tasks/{reference}.json");
    a.git(&["checkout", "--theirs", "--", &path]);
    a.git(&["checkout", "--ours", "--", ".engram/project.json"]);
    a.git(&["add", "-A", "--", ".engram"]);
    a.git(&["commit", "-m", "Keep B's version of Shared"]);
    assert_eq!(a.receipt("import", &[])["route"], "incremental");
    assert_eq!(a.title(shared), "Shared, edited on B");

    // No commit followed the pending write. Restore its exact files on
    // the original parent to recover without a complete rebuild.
    a.work(&["update", &reference, "--title", "Shared, edited again on A"]);
    assert_eq!(a.receipt("export", &[])["written"], 1);
    let envelope = a.folder().join("project.json");
    let task = a.data().join(&path);
    let written = [fs::read(&envelope).unwrap(), fs::read(&task).unwrap()];
    a.git(&["checkout", "--", ".engram"]);
    let (code, message) = a.refusal("import", &[]);
    assert_eq!(code, "task_sync_incremental_basis_unavailable");
    assert!(
        message.contains("restore the exact exported files"),
        "{message}"
    );
    assert_eq!(a.title(shared), "Shared, edited again on A");
    for (path, bytes) in [envelope, task].into_iter().zip(written) {
        fs::write(path, bytes).unwrap();
    }
    a.commit("Publish the recovered exact export");
    assert_eq!(a.receipt("import", &[])["route"], "unchanged");
    let exported = a.receipt("export", &[]);
    assert_eq!(
        (&exported["route"], &exported["written"]),
        (&"unchanged".into(), &0.into())
    );
    assert_eq!(a.task_file(shared)["title"], "Shared, edited again on A");
}

#[test]
fn task_sync_cli_rebuild_basis_import_keeps_post_rebuild_local_edits_owed_for_incremental_export() {
    let fixture = test_support::temp_home().unwrap();
    let root = fixture.path();
    let a = Host::new(root, "a");
    let b = Host::new(root, "b");

    // Seed another store's commit on the data branch so A's first rebuild has
    // an unbound FolderHead requiring its saved basis before ordinary export.
    b.work(&["add", "Prior branch task"]);
    let b_seed = b.sync("export", &[]);
    assert!(
        b_seed.status.success(),
        "{}",
        String::from_utf8_lossy(&b_seed.stderr)
    );
    b.commit("Seed prior branch commit");
    a.merge_from(&b);

    a.work(&["add", "First live task"]);
    a.work(&["add", "Unchanged live task"]);

    // Run real CLI `task-sync export --rebuild`, save OWN_EXPORT/project.json,
    // and commit the rebuilt folder.
    let rebuild_out = a.sync("export", &["--rebuild"]);
    assert!(
        rebuild_out.status.success(),
        "{}",
        String::from_utf8_lossy(&rebuild_out.stderr)
    );
    let rebuild_receipt: Value = serde_json::from_slice(&rebuild_out.stdout).unwrap();
    assert_eq!(rebuild_receipt["route"], "rebuild");
    assert_eq!(rebuild_receipt["task_count"], 2);
    let saved_basis = root.join("own-rebuild-project.json");
    fs::copy(a.folder().join("project.json"), &saved_basis).unwrap();
    let tasks = directory::read_folder(&a.folder()).unwrap().tree.tasks;
    let first_id = tasks
        .iter()
        .find(|task| task.title == "First live task")
        .unwrap()
        .id;
    let unchanged_id = tasks
        .iter()
        .find(|task| task.title == "Unchanged live task")
        .unwrap()
        .id;
    a.commit("Publish rebuilt folder from A");

    // Before the basis import, ordinary export refuses with
    // task_sync_commit_context_required.
    let (pre_code, _) = a.refusal("export", &[]);
    assert_eq!(pre_code, "task_sync_commit_context_required");

    // Local edits happen on the live store after the rebuild is committed:
    // edit an existing task and add a new task.
    a.work(&[
        "update",
        &first_id.0.to_string(),
        "--title",
        "First live task, edited after rebuild",
    ]);
    a.work(&["add", "Added after rebuild"]);

    // Real CLI basis import succeeds instead of refusing as divergent planning,
    // and preserves both post-rebuild local changes untouched in SQLite.
    let import_out = a.sync(
        "import",
        &["--rebuild", "--basis", saved_basis.to_str().unwrap()],
    );
    assert!(
        import_out.status.success(),
        "{}",
        String::from_utf8_lossy(&import_out.stderr)
    );
    let import_receipt: Value = serde_json::from_slice(&import_out.stdout).unwrap();
    assert_eq!(import_receipt["route"], "rebuild");
    assert_eq!(import_receipt["task_count"], 2);
    assert_eq!(a.title(first_id), "First live task, edited after rebuild");

    // The next ordinary CLI export takes the incremental route (no
    // task_sync_commit_context_required) and writes only the edited + added tasks.
    let export_out = a.sync("export", &[]);
    assert!(
        export_out.status.success(),
        "{}",
        String::from_utf8_lossy(&export_out.stderr)
    );
    let exported: Value = serde_json::from_slice(&export_out.stdout).unwrap();
    assert_eq!(
        (
            &exported["route"],
            &exported["written"],
            &exported["removed"],
            &exported["task_count"]
        ),
        (&"incremental".into(), &2.into(), &0.into(), &3.into())
    );
    assert_eq!(
        a.task_file(first_id)["title"],
        "First live task, edited after rebuild"
    );
    assert_eq!(a.task_file(unchanged_id)["title"], "Unchanged live task");
    let after_tasks = directory::read_folder(&a.folder()).unwrap().tree.tasks;
    let added = after_tasks
        .iter()
        .find(|task| task.title == "Added after rebuild")
        .expect("added post-rebuild task written by incremental export");
    assert_eq!(a.title(added.id), "Added after rebuild");

    // Committing the incremental export confirms cleanly on the next export.
    a.commit("Publish post-rebuild local edits incrementally");
    let confirm_out = a.sync("export", &[]);
    assert!(
        confirm_out.status.success(),
        "{}",
        String::from_utf8_lossy(&confirm_out.stderr)
    );
    let confirmed: Value = serde_json::from_slice(&confirm_out.stdout).unwrap();
    assert_eq!(
        (&confirmed["route"], &confirmed["written"]),
        (&"unchanged".into(), &0.into())
    );
    let store =
        SqliteStore::open(project_database_path(&a.home, &ProjectId(PROJECT.into()))).unwrap();
    assert!(store.verify_all().unwrap().is_healthy());
}

#[test]
fn task_sync_cli_rebuild_basis_import_still_refuses_genuine_peer_change_to_same_task() {
    let fixture = test_support::temp_home().unwrap();
    let root = fixture.path();
    let a = Host::new(root, "a");
    let b = Host::new(root, "b");

    a.work(&["add", "Contested task"]);
    a.work(&["add", "Peer-only task"]);
    assert_eq!(a.receipt("export", &[])["route"], "bootstrap");
    a.publish("Seed shared planning");
    let tasks = directory::read_folder(&a.folder()).unwrap().tree.tasks;
    let contested = tasks
        .iter()
        .find(|task| task.title == "Contested task")
        .unwrap()
        .id;
    let peer_only = tasks
        .iter()
        .find(|task| task.title == "Peer-only task")
        .unwrap()
        .id;
    b.merge_from(&a);
    b.receipt("import", &["--empty-basis"]);

    // Host A rebuilds, saves OWN_EXPORT/project.json, and commits the rebuild.
    let rebuild_out = a.sync("export", &["--rebuild"]);
    assert!(
        rebuild_out.status.success(),
        "{}",
        String::from_utf8_lossy(&rebuild_out.stderr)
    );
    let saved_basis = root.join("a-rebuild-project.json");
    fs::copy(a.folder().join("project.json"), &saved_basis).unwrap();
    a.commit("Publish rebuild from A");

    // Host B pulls A's rebuild commit and edits Peer-only task first, then
    // commits a second change editing Contested task.
    b.merge_from(&a);
    assert_eq!(b.receipt("import", &[])["route"], "incremental");
    b.work(&[
        "update",
        &peer_only.0.to_string(),
        "--title",
        "Peer-only task, edited on B",
    ]);
    assert_eq!(b.receipt("export", &[])["route"], "incremental");
    b.publish("Peer edits Peer-only task");
    let peer_disjoint_commit = b.head();

    b.work(&[
        "update",
        &contested.0.to_string(),
        "--title",
        "Contested task, edited on B",
    ]);
    assert_eq!(b.receipt("export", &[])["route"], "incremental");
    b.publish("Peer edits Contested task");

    // Host A edits Contested task locally after its rebuild.
    a.work(&[
        "update",
        &contested.0.to_string(),
        "--title",
        "Contested task, edited locally on A",
    ]);

    // Pull B's commit touching the SAME task Contested: basis import MUST
    // still refuse as task_sync_divergent_planning.
    a.merge_from(&b);
    let (code, message) = a.refusal(
        "import",
        &["--rebuild", "--basis", saved_basis.to_str().unwrap()],
    );
    assert_eq!(code, "task_sync_divergent_planning", "{message}");
    assert!(
        message.contains(&contested.0.to_string())
            && message.contains("\"operands_omitted\":\"metadata_only\""),
        "{message}"
    );
    assert!(
        !message.contains("Contested task, edited locally on A")
            && !message.contains("Contested task, edited on B"),
        "{message}"
    );
    assert_eq!(a.title(contested), "Contested task, edited locally on A");
    assert_eq!(a.title(peer_only), "Peer-only task");

    // Resetting the data branch to B's earlier commit (which touched only the
    // disjoint Peer-only task, leaving Contested equal to A's rebuild) allows
    // the basis import to admit B's disjoint change while keeping A's local
    // edit on Contested owed to the next incremental export.
    a.git(&["reset", "--hard", &peer_disjoint_commit]);
    let import_out = a.sync(
        "import",
        &["--rebuild", "--basis", saved_basis.to_str().unwrap()],
    );
    assert!(
        import_out.status.success(),
        "{}",
        String::from_utf8_lossy(&import_out.stderr)
    );
    assert_eq!(a.title(contested), "Contested task, edited locally on A");
    assert_eq!(a.title(peer_only), "Peer-only task, edited on B");
    let export_out = a.sync("export", &[]);
    assert!(
        export_out.status.success(),
        "{}",
        String::from_utf8_lossy(&export_out.stderr)
    );
    let exported: Value = serde_json::from_slice(&export_out.stdout).unwrap();
    assert_eq!(
        (&exported["route"], &exported["written"]),
        (&"incremental".into(), &1.into())
    );
    assert_eq!(
        a.task_file(contested)["title"],
        "Contested task, edited locally on A"
    );
    let store =
        SqliteStore::open(project_database_path(&a.home, &ProjectId(PROJECT.into()))).unwrap();
    assert!(store.verify_all().unwrap().is_healthy());
}

#[test]
fn cli_receiver_retrieves_late_imported_decision_by_original_id_with_notes_off() {
    let temp = tempfile::tempdir().unwrap();
    let a = Host::new(temp.path(), "a");
    let b = Host::new(temp.path(), "b");

    a.work(&["add", "CLI two-store late decision target"]);
    assert_eq!(a.receipt("export", &[])["route"], "bootstrap");
    let task_id = exported_id(&a, "CLI two-store late decision target");
    let work_ref = task_id.0.to_string();
    a.publish("Host A initial task");

    b.merge_from(&a);
    let _ = b.receipt("import", &["--empty-basis"]);

    // Author a late portable planning decision on Host A through the real `engram` CLI binary.
    let late_body = "Late CLI architectural decision delivered with notes_included=false";
    let note_out = std::process::Command::new(env!("CARGO_BIN_EXE_engram"))
        .env("ENGRAM_HOME", &a.home)
        .env("ENGRAM_ACTOR_ID", "architect/cli")
        .env("ENGRAM_SESSION_ID", "arch-cli-session")
        .current_dir(a.checkout())
        .args(["work", "note", &work_ref, late_body, "--decision", "--json"])
        .output()
        .unwrap();
    assert!(
        note_out.status.success(),
        "CLI note --decision failed: {}",
        String::from_utf8_lossy(&note_out.stderr)
    );
    let note_json: Value = serde_json::from_slice(&note_out.stdout).unwrap();
    assert_eq!(note_json["decision"], true);
    assert_eq!(note_json["shareable"], true);
    let late_id = note_json["evidence"].as_str().unwrap().to_owned();

    // Incremental export on Host A picks up the standalone decision and publishes with notes off.
    let export_out = a.sync("export", &[]);
    assert!(
        export_out.status.success(),
        "{}",
        String::from_utf8_lossy(&export_out.stderr)
    );
    let exported: Value = serde_json::from_slice(&export_out.stdout).unwrap();
    assert_eq!(exported["route"], "incremental");
    assert_eq!(exported["written"], 1);
    a.publish("Host A late decision");

    // Host B merges and imports with notes off, then retrieves via the real `engram` CLI binary.
    b.merge_from(&a);
    let import_out = b.sync("import", &[]);
    assert!(
        import_out.status.success(),
        "{}",
        String::from_utf8_lossy(&import_out.stderr)
    );

    let show_out = std::process::Command::new(env!("CARGO_BIN_EXE_engram"))
        .env("ENGRAM_HOME", &b.home)
        .env("ENGRAM_ACTOR_ID", "coder/cli")
        .env("ENGRAM_SESSION_ID", "coder-cli-session")
        .current_dir(b.checkout())
        .args(["work", "show", &work_ref, "--note", &late_id, "--json"])
        .output()
        .unwrap();
    assert!(
        show_out.status.success(),
        "receiver CLI show --note failed: {}",
        String::from_utf8_lossy(&show_out.stderr)
    );
    let show_json: Value = serde_json::from_slice(&show_out.stdout).unwrap();
    assert_eq!(show_json["note"]["kind"], "decision");
    assert_eq!(show_json["note"]["original_id"], late_id);
    assert_eq!(show_json["note"]["summary"], late_body);
    assert_eq!(show_json["note"]["author"]["actor_id"], "architect/cli");
    assert_eq!(show_json["note"]["author"]["actor_kind"], "agent");
    assert!(
        show_json["note"]["by"]
            .as_str()
            .is_some_and(|by| !by.is_empty() && by != "you"),
        "receiver CLI show must preserve peer attribution: {show_json}"
    );

    let show_text_out = std::process::Command::new(env!("CARGO_BIN_EXE_engram"))
        .env("ENGRAM_HOME", &b.home)
        .env("ENGRAM_ACTOR_ID", "coder/cli")
        .env("ENGRAM_SESSION_ID", "coder-cli-session")
        .current_dir(b.checkout())
        .args(["work", "show", &work_ref, "--note", &late_id])
        .output()
        .unwrap();
    assert!(show_text_out.status.success());
    let show_text = String::from_utf8(show_text_out.stdout).unwrap();
    let author_line = "\n  author: architect/cli (agent)\n";
    let author_pos = show_text.find(author_line).unwrap_or_else(|| {
        panic!("CLI human decision detail must show recorded author line: {show_text}")
    });
    let body_pos = show_text
        .find(late_body)
        .unwrap_or_else(|| panic!("CLI human decision detail must show body: {show_text}"));
    assert!(
        author_pos < body_pos,
        "CLI human author metadata must precede indented body prose: {show_text}"
    );

    let notes_out = std::process::Command::new(env!("CARGO_BIN_EXE_engram"))
        .env("ENGRAM_HOME", &b.home)
        .env("ENGRAM_ACTOR_ID", "coder/cli")
        .env("ENGRAM_SESSION_ID", "coder-cli-session")
        .current_dir(b.checkout())
        .args(["work", "show", &work_ref, "--notes", "--gates", "--json"])
        .output()
        .unwrap();
    assert!(notes_out.status.success());
    let notes_json: Value = serde_json::from_slice(&notes_out.stdout).unwrap();
    assert_eq!(notes_json["notes"].as_array().unwrap().len(), 0);
}
