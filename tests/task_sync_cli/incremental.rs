//! The ordinary route between two hosts with their own checkouts: export,
//! commit, merge, commit, import, writing and reading only changed tasks.

use std::fmt::Write as _;

use super::*;

#[path = "ordinary.rs"]
mod ordinary;

const PROJECT: &str = "incremental-cli";

struct Host {
    home: std::path::PathBuf,
    marker: std::path::PathBuf,
}

impl Host {
    fn new(root: &Path, name: &str) -> Self {
        let checkout = root.join(name);
        fs::create_dir(&checkout).unwrap();
        let marker = checkout.join(".engram-project");
        fs::write(&marker, format!("{PROJECT}\n")).unwrap();
        data_worktree::initialize(&marker);
        let home = root.join(format!("home-{name}"));
        task_sync_opt_in::enable(&home, PROJECT);
        let output = command(&home, &marker).arg("init").output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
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

    fn sync(&self, operation: &str, extra: &[&str]) -> Output {
        let mut extra = extra.to_vec();
        extra.push("--json");
        sync_output(&self.home, &self.marker, operation, &self.folder(), &extra)
    }

    #[track_caller]
    fn receipt(&self, operation: &str, extra: &[&str]) -> Value {
        let output = self.sync(operation, extra);
        assert!(
            output.status.success(),
            "{operation} {extra:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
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

    fn work(&self, args: &[&str]) {
        work(&self.home, &self.marker, args);
    }

    fn add_ref(&self, title: &str) -> String {
        let output = work(&self.home, &self.marker, &["add", title, "--json"]);
        let receipt: Value = serde_json::from_slice(&output.stdout).unwrap();
        receipt["work"]["short_ref"].as_str().unwrap().to_owned()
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
    fn commit_and_confirm_export(&self, args: &[&str], subject: &str) {
        assert_export_commit_first(&self.sync("export", args));
        self.commit(subject);
        let confirmed = self.receipt("export", args);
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
    a.work(&["add", "Shared"]);
    assert_eq!(a.receipt("export", &NOTES_A)["route"], "bootstrap");
    let a_basis = root.join("a-basis.json");
    fs::copy(a.folder().join("project.json"), &a_basis).unwrap();
    a.commit("Publish planning from A");
    let id = directory::read_folder(&a.folder()).unwrap().tree.tasks[0].id;
    b.merge_from(&a);
    b.receipt("import", &["--empty-basis"]);
    a.receipt("import", &["--basis", a_basis.to_str().unwrap()]);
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
fn task_sync_cli_a_renewed_claim_takes_another_hosts_note_without_divergence() {
    let fixture = test_support::temp_home().unwrap();
    let (a, b, id) = noted_exchange(fixture.path());
    let reference = id.0.to_string();
    a.work(&["claim", &reference]);
    assert_eq!(a.receipt("export", &NOTES_A)["written"], 1);
    a.commit("Claim on A");
    b.merge_from(&a);
    assert_eq!(b.receipt("import", &[])["route"], "incremental");
    // B notes the task without changing what governs it.
    b.work(&["claim", &reference]);
    b.work(&["note", "Seen from B"]);
    assert_eq!(b.receipt("export", &NOTES_B)["written"], 1);
    b.commit("Note on B");
    // A renews its claim: execution, not planning.
    a.work(&["claim", &reference]);
    a.merge_from(&b);
    let imported = a.receipt("import", &[]);
    assert_eq!(imported["route"], "incremental");
    assert!(
        imported["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .all(|task| task["status"] == "applied"),
        "{imported}"
    );
}

#[test]
fn task_sync_cli_another_hosts_child_of_a_task_whose_note_export_was_discarded_is_admitted() {
    let fixture = test_support::temp_home().unwrap();
    let (a, b, _) = noted_exchange(fixture.path());
    // A publishes a new task and, before importing its own commit, notes it
    // and exports again; that export is discarded.
    a.work(&["add", "Parent on A"]);
    assert_eq!(a.receipt("export", &NOTES_A)["written"], 1);
    a.commit("Add a parent on A");
    let parent = directory::read_folder(&a.folder())
        .unwrap()
        .tree
        .tasks
        .into_iter()
        .find(|task| task.title == "Parent on A")
        .unwrap()
        .id;
    let reference = parent.0.to_string();
    a.work(&["claim", &reference]);
    a.work(&["note", "Started on A"]);
    assert_eq!(a.receipt("export", &NOTES_A)["written"], 1);
    a.git(&["checkout", "--", ".engram"]);
    // A releases its claim, which would otherwise hold a child under it.
    a.work(&[
        "update",
        &reference,
        "--release",
        "--reason",
        "Hand the task on",
    ]);
    // B adds a child of that task.
    b.merge_from(&a);
    assert_eq!(b.receipt("import", &[])["route"], "incremental");
    b.work(&["add", "Child on B", "--under", &reference]);
    assert!(b.receipt("export", &NOTES_B)["written"].as_u64().unwrap() >= 1);
    b.commit("Add a child on B");
    // A's import reads its own published parent as shared and admits the
    // child; the discarded note stays owed and the next export writes it.
    a.merge_from(&b);
    let imported = a.receipt("import", &[]);
    assert_eq!(imported["route"], "incremental");
    assert!(
        imported["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .all(|task| task["status"] == "applied"),
        "{imported}"
    );
    assert!(
        directory::read_folder(&a.folder())
            .unwrap()
            .tree
            .tasks
            .iter()
            .any(|task| task.title == "Child on B")
    );
    assert!(a.receipt("export", &NOTES_A)["written"].as_u64().unwrap() >= 1);
    let task = a.task_file(parent);
    assert!(
        task["notes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|note| note["body"] == "Started on A"),
        "{task}"
    );
}

#[test]
fn task_sync_cli_a_discarded_note_on_a_new_child_admits_another_hosts_edit_of_its_new_parent() {
    let fixture = test_support::temp_home().unwrap();
    let (a, b, _) = noted_exchange(fixture.path());
    let id_of = |host: &Host, title: &str| {
        directory::read_folder(&host.folder())
            .unwrap()
            .tree
            .tasks
            .into_iter()
            .find(|task| task.title == title)
            .unwrap()
            .id
    };
    // A publishes a new parent and its new child in one commit, without
    // importing it.
    let parent_ref = a.add_ref("Parent on A");
    a.work(&["add", "Child on A", "--under", &parent_ref]);
    assert_eq!(a.receipt("export", &NOTES_A)["written"], 2);
    a.commit_and_confirm_export(&NOTES_A, "Add a parent and a child on A");
    let parent = id_of(&a, "Parent on A");
    let child = id_of(&a, "Child on A");
    let child_ref = child.0.to_string();
    // A notes the child and exports again; that export is discarded.
    a.work(&["claim", &child_ref]);
    a.work(&["note", "Started on A"]);
    assert!(a.receipt("export", &NOTES_A)["written"].as_u64().unwrap() >= 1);
    a.git(&["checkout", "--", ".engram"]);
    a.work(&[
        "update",
        &child_ref,
        "--release",
        "--reason",
        "Hand the task on",
    ]);
    // B renames the new parent and leaves the child as A published it.
    b.merge_from(&a);
    assert_eq!(b.receipt("import", &[])["route"], "incremental");
    b.work(&[
        "update",
        &parent_ref,
        "--title",
        "Parent on A, renamed on B",
    ]);
    assert!(b.receipt("export", &NOTES_B)["written"].as_u64().unwrap() >= 1);
    b.commit("Rename the parent on B");
    // The child joins the baseline only beside its parent, so neither a dry
    // run, the import nor a retry meets a baseline missing that parent.
    a.merge_from(&b);
    let dry = a.receipt("import", &["--dry-run"]);
    assert_eq!(dry["route"], "incremental");
    let imported = a.receipt("import", &[]);
    assert_eq!(imported["route"], "incremental");
    assert!(
        imported["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .all(|task| task["status"] == "applied"),
        "{imported}"
    );
    assert_eq!(a.title(parent), "Parent on A, renamed on B");
    a.receipt("import", &[]);
    // The discarded note stays owed, and the next export writes it.
    assert!(a.receipt("export", &NOTES_A)["written"].as_u64().unwrap() >= 1);
    let task = a.task_file(child);
    assert!(
        task["notes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|note| note["body"] == "Started on A"),
        "{task}"
    );
}

#[test]
fn task_sync_cli_another_hosts_child_of_a_new_child_with_a_discarded_note_is_admitted() {
    let fixture = test_support::temp_home().unwrap();
    let (a, b, _) = noted_exchange(fixture.path());
    let id_of = |host: &Host, title: &str| {
        directory::read_folder(&host.folder())
            .unwrap()
            .tree
            .tasks
            .into_iter()
            .find(|task| task.title == title)
            .unwrap()
            .id
    };
    // A publishes a new parent and its new child in one commit, without
    // importing it, then notes the child in an export that is discarded.
    let parent_ref = a.add_ref("Parent on A");
    a.work(&["add", "Child on A", "--under", &parent_ref]);
    assert_eq!(a.receipt("export", &NOTES_A)["written"], 2);
    a.commit_and_confirm_export(&NOTES_A, "Add a parent and a child on A");
    let parent = id_of(&a, "Parent on A");
    let child = id_of(&a, "Child on A");
    let child_ref = child.0.to_string();
    a.work(&["claim", &child_ref]);
    a.work(&["note", "Started on A"]);
    assert!(a.receipt("export", &NOTES_A)["written"].as_u64().unwrap() >= 1);
    a.git(&["checkout", "--", ".engram"]);
    a.work(&[
        "update",
        &child_ref,
        "--release",
        "--reason",
        "Hand the task on",
    ]);
    // B renames the new parent and adds a child under the new child.
    b.merge_from(&a);
    assert_eq!(b.receipt("import", &[])["route"], "incremental");
    b.work(&[
        "update",
        &parent_ref,
        "--title",
        "Parent on A, renamed on B",
    ]);
    b.work(&["add", "Grandchild on B", "--under", &child_ref]);
    assert!(b.receipt("export", &NOTES_B)["written"].as_u64().unwrap() >= 1);
    b.commit("Rename the parent and add a grandchild on B");
    let grandchild = id_of(&b, "Grandchild on B");
    // Admission judges against everything A published, so the grandchild
    // finds its parent in a dry run, the import and a retry alike.
    a.merge_from(&b);
    let dry = a.receipt("import", &["--dry-run"]);
    assert_eq!(dry["route"], "incremental");
    let imported = a.receipt("import", &[]);
    assert_eq!(imported["route"], "incremental");
    assert!(
        imported["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .all(|task| task["status"] == "applied"),
        "{imported}"
    );
    assert_eq!(a.title(parent), "Parent on A, renamed on B");
    assert_eq!(a.title(grandchild), "Grandchild on B");
    a.receipt("import", &[]);
    // The discarded note stays owed, and the next export writes it.
    assert!(a.receipt("export", &NOTES_A)["written"].as_u64().unwrap() >= 1);
    let task = a.task_file(child);
    assert!(
        task["notes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|note| note["body"] == "Started on A"),
        "{task}"
    );
}

#[test]
fn task_sync_cli_a_discarded_note_beside_a_reversed_prerequisite_admits_another_hosts_edit() {
    let fixture = test_support::temp_home().unwrap();
    let (a, b, _) = noted_exchange(fixture.path());
    let id_of = |host: &Host, title: &str| {
        directory::read_folder(&host.folder())
            .unwrap()
            .tree
            .tasks
            .into_iter()
            .find(|task| task.title == title)
            .unwrap()
            .id
    };
    // Both hosts hold First waiting for Second.
    let first_ref = a.add_ref("First");
    let second_ref = a.add_ref("Second");
    a.work(&["update", &first_ref, "--after", &second_ref]);
    assert_eq!(a.receipt("export", &NOTES_A)["written"], 2);
    a.commit_and_confirm_export(&NOTES_A, "First waits for Second on A");
    let first = id_of(&a, "First");
    let second = id_of(&a, "Second");
    b.merge_from(&a);
    assert_eq!(b.receipt("import", &[])["route"], "incremental");
    // A starts on Second while it waits for nothing, reverses the order and
    // publishes it, then notes Second in an export that is discarded.
    a.work(&["claim", &second_ref]);
    a.work(&["update", &first_ref, "--drop-after", &second_ref]);
    a.work(&["update", &second_ref, "--after", &first_ref]);
    assert!(a.receipt("export", &NOTES_A)["written"].as_u64().unwrap() >= 2);
    a.commit("Second waits for First on A");
    a.work(&["note", &second_ref, "Started on A"]);
    assert!(a.receipt("export", &NOTES_A)["written"].as_u64().unwrap() >= 1);
    a.git(&["checkout", "--", ".engram"]);
    a.work(&[
        "update",
        &second_ref,
        "--release",
        "--reason",
        "Hand the task on",
    ]);
    // B takes the new order and renames First.
    b.merge_from(&a);
    assert_eq!(b.receipt("import", &[])["route"], "incremental");
    b.work(&["update", &first_ref, "--title", "First, renamed on B"]);
    assert_eq!(b.receipt("export", &NOTES_B)["written"], 1);
    b.commit("Rename First on B");
    // Admission judges against the order A published, never beside the old
    // one, so no dry run, import or retry meets a cycle.
    a.merge_from(&b);
    let dry = a.receipt("import", &["--dry-run"]);
    assert_eq!(dry["route"], "incremental");
    let imported = a.receipt("import", &[]);
    assert_eq!(imported["route"], "incremental");
    assert!(
        imported["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .all(|task| task["status"] == "applied"),
        "{imported}"
    );
    assert_eq!(a.title(first), "First, renamed on B");
    a.receipt("import", &[]);
    // The discarded note stays owed, and the next export writes it.
    assert!(a.receipt("export", &NOTES_A)["written"].as_u64().unwrap() >= 1);
    let task = a.task_file(second);
    assert!(
        task["notes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|note| note["body"] == "Started on A"),
        "{task}"
    );
}

#[test]
fn task_sync_cli_another_hosts_revert_of_a_published_edit_keeps_later_imports_admitted() {
    let fixture = test_support::temp_home().unwrap();
    let (a, b, id) = noted_exchange(fixture.path());
    let reference = id.0.to_string();
    // B, which imported A's task, publishes an edit of it.
    b.work(&["update", &reference, "--title", "Shared, renamed on B"]);
    assert_eq!(b.receipt("export", &NOTES_B)["written"], 1);
    b.commit("Rename on B");
    // A takes the edit and returns the task to its earlier bytes.
    a.merge_from(&b);
    assert_eq!(a.receipt("import", &[])["route"], "incremental");
    a.work(&["update", &reference, "--title", "Shared"]);
    assert_eq!(a.receipt("export", &NOTES_A)["written"], 1);
    a.commit("Rename back on A");
    // B's import takes the revert over the edit it published.
    b.merge_from(&a);
    let imported = b.receipt("import", &[]);
    assert_eq!(imported["route"], "incremental");
    assert!(
        imported["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .all(|task| task["status"] == "applied"),
        "{imported}"
    );
    assert_eq!(b.title(id), "Shared");
    // A later edit of the same task still applies on B.
    a.work(&[
        "update",
        &reference,
        "--title",
        "Shared, renamed again on A",
    ]);
    assert_eq!(a.receipt("export", &NOTES_A)["written"], 1);
    a.commit("Rename again on A");
    b.merge_from(&a);
    let again = b.receipt("import", &[]);
    assert_eq!(again["route"], "incremental");
    assert!(
        again["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .all(|task| task["status"] == "applied"),
        "{again}"
    );
    assert_eq!(b.title(id), "Shared, renamed again on A");
}

#[test]
fn task_sync_cli_a_note_on_a_held_task_stays_owed_and_never_conflicts() {
    let fixture = test_support::temp_home().unwrap();
    let (a, b, id) = noted_exchange(fixture.path());
    let reference = id.0.to_string();
    // B edits the task while A works on it: A's import holds the edit.
    b.work(&["update", &reference, "--title", "Shared, edited on B"]);
    assert_eq!(b.receipt("export", &NOTES_B)["written"], 1);
    b.commit("Edit on B");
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
fn task_sync_cli_ordinary_exchange_writes_and_reads_only_changed_tasks() {
    let fixture = test_support::temp_home().unwrap();
    let root = fixture.path();
    let a = Host::new(root, "a");
    let b = Host::new(root, "b");
    for title in ["First", "Second", "Third", "Fourth"] {
        a.work(&["add", title]);
    }

    // A writes its complete folder once and keeps its own basis.
    let bootstrap = a.receipt("export", &[]);
    assert_eq!(bootstrap["route"], "bootstrap");
    assert_eq!(
        (&bootstrap["written"], &bootstrap["task_count"]),
        (&4.into(), &4.into())
    );
    let a_basis = root.join("a-basis.json");
    fs::copy(a.folder().join("project.json"), &a_basis).unwrap();
    a.commit("Publish planning from A");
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
    b.commit("Edit Second on B");

    // A enrols from the merged folder against its own export.
    a.merge_from(&b);
    let enrolled = a.receipt("import", &["--basis", a_basis.to_str().unwrap()]);
    assert_eq!(
        (&enrolled["route"], &enrolled["changed"]),
        (&"enrol".into(), &true.into())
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
        host.commit("Edit one task");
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

    // An incremental import reads a commit, never loose files.
    a.work(&[
        "update",
        &reference("Fourth"),
        "--title",
        "Fourth, edited on A",
    ]);
    assert_eq!(a.receipt("export", &[])["written"], 1);
    let (code, message) = a.refusal("import", &[]);
    assert_eq!(code, "task_sync_commit_context_required");
    assert!(message.contains("--rebuild"), "{message}");
    a.commit("Edit Fourth on A");

    // A force-moved data branch is refused by name. The complete route
    // imports it again against this host's own fresh export.
    b.git(&["commit", "--amend", "-m", "Rewrite the merged planning"]);
    let (code, message) = b.refusal("import", &[]);
    assert_eq!(code, "task_sync_source_history_diverged");
    assert!(message.contains("--rebuild"), "{message}");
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
    let a_basis = root.join("a-basis.json");
    fs::copy(a.folder().join("project.json"), &a_basis).unwrap();
    a.commit("Publish planning from A");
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
    b.commit("Edit First on B");
    a.work(&["claim", &reference("First")]);
    a.merge_from(&b);
    let partial = a.sync("import", &["--basis", a_basis.to_str().unwrap()]);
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

    // That import applied nothing, so it recorded neither a baseline nor a
    // head: the next import is the same complete one, named by its basis.
    let (code, message) = a.refusal("import", &[]);
    assert_eq!(code, "task_sync_incremental_basis_unavailable");
    assert!(message.contains("--basis"), "{message}");
    a.work(&[
        "update",
        &reference("First"),
        "--release",
        "--reason",
        "Yield to the edit from B",
    ]);
    // A starts on another task before enrolling.
    a.work(&["claim", &reference("Second")]);
    let enrolled = a.receipt("import", &["--basis", a_basis.to_str().unwrap()]);
    assert_eq!(enrolled["route"], "enrol");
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
    b.commit("Edit Second on B");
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
    b.commit("Edit Third on B");
    a.merge_from(&b);
    assert_eq!(a.receipt("import", &[])["route"], "incremental");
    assert_eq!(a.title(id("Third")), "Third, edited on B");
    let exported = a.receipt("export", &[]);
    assert_eq!(
        (&exported["route"], &exported["written"]),
        (&"incremental".into(), &1.into())
    );
    a.commit("Edit Second on A");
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
    b.commit("Edit Third again on B");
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
            && message.contains("run `engram task-sync import` first")
            && message.contains("`engram task-sync export --rebuild`"),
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
    a.commit("Edit First on A");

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
    let a_basis = root.join("a-basis.json");
    fs::copy(a.folder().join("project.json"), &a_basis).unwrap();
    a.commit("Publish planning from A");
    assert_eq!(
        a.receipt("import", &["--basis", a_basis.to_str().unwrap()])["route"],
        "enrol"
    );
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
    b.commit("Edit Child on B");
    let before_merge = a.head();
    a.merge_from(&b);
    let (code, message) = a.refusal("import", &[]);
    assert_eq!(code, "task_sync_divergent_planning");
    let set_aside = format!("--source={before_merge}");
    assert!(message.contains(&set_aside), "{message}");
    assert!(
        message.contains("and commit that; import, then export and commit;"),
        "{message}"
    );
    assert!(message.contains("git revert"), "{message}");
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
    b.commit("Edit Other on B");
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
    a.commit("Keep A's version of Other");
    a.receipt("import", &[]);
    b.merge_from(&a);
    assert_eq!(b.receipt("import", &[])["route"], "incremental");
    assert_eq!(b.title(other), "Other, edited on A");

    // An exported change discarded before its commit stays owed through the
    // next import, and the export after it writes the change again.
    a.work(&[
        "update",
        &reference(other),
        "--title",
        "Other, edited again on A",
    ]);
    assert_eq!(a.receipt("export", &[])["written"], 1);
    a.git(&["checkout", "--", ".engram"]);
    b.work(&[
        "update",
        &reference(child),
        "--title",
        "Child, edited again on B",
    ]);
    assert_eq!(b.receipt("export", &[])["written"], 1);
    b.commit("Edit Child again on B");
    a.merge_from(&b);
    assert_eq!(a.receipt("import", &[])["route"], "incremental");
    let exported = a.receipt("export", &[]);
    assert_eq!(
        (&exported["route"], &exported["written"]),
        (&"incremental".into(), &1.into())
    );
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
    let a = Host::new(root, "a");
    let b = Host::new(root, "b");
    let remote = root.join("data.git");
    fs::create_dir(&remote).unwrap();
    data_worktree::git(&remote, &["init", "--bare"]);
    for host in [&a, &b] {
        host.git(&["remote", "add", "origin", remote.to_str().unwrap()]);
    }
    plan(&a);
    assert_eq!(a.receipt("export", &[])["route"], "bootstrap");
    let a_basis = root.join("a-basis.json");
    fs::copy(a.folder().join("project.json"), &a_basis).unwrap();
    a.commit("Publish planning from A");
    a.receipt("import", &["--basis", a_basis.to_str().unwrap()]);
    push(&a);
    b.merge_from(&a);
    b.receipt("import", &["--empty-basis"]);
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
    let output = command(&host.home, &host.marker)
        .args(["task-sync", "sync", "--no-push", "--comparison-dir"])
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
    let comparison = task_overlap(&message);
    assert_eq!(comparison["task"], task_ref);
    assert_eq!(comparison["incoming_commit"], a.head());
    assert_eq!(comparison["base"], base);
    assert_eq!(comparison["local"]["title"], local_title);
    assert_eq!(comparison["incoming"], a.task_file(task));
    assert_eq!(a.title(task), local_title);
    let sync = command(&a.home, &a.marker)
        .args(["task-sync", "sync", "--no-push"])
        .output()
        .unwrap();
    assert!(!sync.status.success(), "{sync:?}");
    let refusal = String::from_utf8(sync.stderr).unwrap();
    assert_eq!(task_overlap(&refusal), comparison);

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
    let manifest = files.join("resolution.json");
    let generated: Value = serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
    assert_eq!(generated["overlaps"], serde_json::json!([comparison]));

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
    let comparison = task_overlap(&detail);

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
        task_overlap(&detail)["incoming"]["title"],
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
fn task_sync_cli_resolves_with_the_discarded_export_and_replays_without_a_new_head() {
    let fixture = test_support::temp_home().unwrap();
    let (a, b) = published_on_a(fixture.path(), |a| {
        a.add_ref("Shared");
    });
    let task = exported_id(&a, "Shared");
    let task_ref = task.0.to_string();
    let file = a.folder().join("tasks").join(format!("{task_ref}.json"));
    a.work(&["update", &task_ref, "--title", "Local export"]);
    assert_eq!(a.receipt("export", &[])["written"], 1);
    let chosen = fs::read(&file).unwrap();
    a.git(&["restore", "--worktree", "--", ".engram"]);

    b.work(&["update", &task_ref, "--title", "Incoming"]);
    assert_eq!(b.receipt("export", &[])["written"], 1);
    b.commit("Publish incoming planning");
    a.merge_from(&b);
    let (code, detail) = a.refusal("import", &[]);
    assert_eq!(code, "task_sync_divergent_planning");
    let comparison = task_overlap(&detail);
    assert_eq!(comparison["base"]["title"], "Shared");
    assert_eq!(comparison["local"]["title"], "Local export");
    assert_eq!(comparison["incoming"]["title"], "Incoming");

    let manifest = commit_task_resolution(&a, task, &chosen, &comparison);
    let options = ["--task-resolution", manifest.to_str().unwrap()];
    assert_eq!(a.receipt("import", &options)["route"], "incremental");
    assert_eq!(a.title(task), "Local export");
    let folder_head = || {
        let project = ProjectId(PROJECT.into());
        SqliteStore::open(project_database_path(&a.home, &project))
            .unwrap()
            .task_sync_folder_head(
                &project,
                &engram::task_sync::progress::ExportProfile {
                    include_notes: false,
                    origin_machine: None,
                },
            )
            .unwrap()
            .unwrap()
            .0
    };
    let admitted = folder_head();
    let replay = a.receipt("import", &options);
    assert_eq!(replay["route"], "unchanged");
    assert_eq!(folder_head(), admitted);
}

#[test]
fn task_sync_cli_selected_removal_keeps_a_discarded_first_export_owed() {
    let fixture = test_support::temp_home().unwrap();
    let (a, b) = published_on_a(fixture.path(), |a| {
        a.add_ref("Shared");
    });
    a.add_ref("Local only");
    assert_eq!(a.receipt("export", &[])["written"], 1);
    let task = exported_id(&a, "Local only");
    let path = format!(".engram/tasks/{}.json", task.0);
    let mut incoming = a.task_file(task);
    incoming["title"] = Value::from("Peer version");
    fs::remove_file(a.data().join(&path)).unwrap();
    a.git(&["restore", "--worktree", "--", ".engram"]);
    fs::write(b.data().join(&path), serde_json::to_vec(&incoming).unwrap()).unwrap();
    b.commit("Commit the peer version of a loose task file");
    a.merge_from(&b);
    let (code, detail) = a.refusal("import", &[]);
    assert_eq!(code, "task_sync_divergent_planning");
    let comparison = task_overlap(&detail);
    assert_eq!(comparison["base"], Value::Null);
    assert_eq!(comparison["local"]["title"], "Local only");
    assert_eq!(comparison["incoming"]["title"], "Peer version");

    a.git(&["rm", "--", &path]);
    a.commit("Select absence in the shared folder");
    let manifest = write_task_resolution(&a, &comparison);
    let (code, _) = a.refusal("import", &["--task-resolution", manifest.to_str().unwrap()]);
    assert_eq!(code, "task_sync_import_conflict");
    a.receipt("import", &[]);
    assert_eq!(a.title(task), "Local only");
    assert_eq!(a.receipt("export", &[])["written"], 1);
    assert_eq!(a.task_file(task)["title"], "Local only");
}

#[test]
fn task_sync_cli_rejects_a_resolution_merge_over_a_newer_held_peer_edit() {
    let fixture = test_support::temp_home().unwrap();
    let (a, b) = published_on_a(fixture.path(), |a| {
        a.add_ref("Shared");
    });
    let task = exported_id(&a, "Shared");
    let task_ref = task.0.to_string();
    a.work(&["claim", &task_ref]);
    b.work(&["update", &task_ref, "--title", "First incoming"]);
    assert_eq!(b.receipt("export", &[])["written"], 1);
    b.commit("Publish the first peer edit");
    let compared = b.head();
    a.merge_from(&b);
    assert_eq!(a.sync("import", &[]).status.code(), Some(3));
    a.work(&["update", &task_ref, "--title", "Local"]);
    let output = a.sync("import", &[]);
    assert_eq!(output.status.code(), Some(3));
    let held: Value = serde_json::from_slice(&output.stdout).unwrap();
    let comparison = task_overlap(held["tasks"][0]["detail"].as_str().unwrap());
    assert_eq!(comparison["incoming_commit"], compared);

    b.work(&["update", &task_ref, "--title", "Newer incoming"]);
    assert_eq!(b.receipt("export", &[])["written"], 1);
    b.commit("Publish a newer peer edit");
    let newer = b.head();
    a.merge_from(&b);
    assert_eq!(a.sync("import", &[]).status.code(), Some(3));
    a.work(&[
        "update",
        &task_ref,
        "--release",
        "--reason",
        "Review held planning",
    ]);

    // Make a forward-only merge whose first parent was compared, but whose
    // second parent carries the newer held edit. Reuse the older task tree.
    let merged = data_worktree::git(
        &a.data(),
        &identity(&[
            "commit-tree",
            &format!("{compared}^{{tree}}"),
            "-p",
            &compared,
            "-p",
            &newer,
            "-m",
            "Select the older task tree",
        ]),
    );
    let merged = std::str::from_utf8(&merged).unwrap().trim();
    a.git(&["merge", "--ff-only", merged]);
    let manifest = write_task_resolution(&a, &comparison);
    let (_, detail) = a.refusal("import", &["--task-resolution", manifest.to_str().unwrap()]);
    assert!(detail.contains("must have exactly one parent"), "{detail}");
    assert_eq!(a.title(task), "Local");
}

#[test]
fn task_sync_cli_compares_a_held_task_and_refuses_an_invalid_resolved_edge() {
    let fixture = test_support::temp_home().unwrap();
    let (a, b) = published_on_a(fixture.path(), |a| {
        a.add_ref("Shared");
    });
    let task = exported_id(&a, "Shared");
    let task_ref = task.0.to_string();
    a.work(&["claim", &task_ref]);
    b.work(&["update", &task_ref, "--title", "Incoming"]);
    assert_eq!(b.receipt("export", &[])["written"], 1);
    b.commit("Publish task change");
    a.merge_from(&b);
    assert_eq!(a.sync("import", &[]).status.code(), Some(3));

    a.work(&["update", &task_ref, "--title", "Local"]);
    a.work(&[
        "update",
        &task_ref,
        "--release",
        "--reason",
        "Compare task text",
    ]);
    let output = a.sync("import", &[]);
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    let receipt: Value = serde_json::from_slice(&output.stdout).unwrap();
    let row = &receipt["tasks"][0];
    assert_eq!(row["reason"], "local_planning_changed");
    let comparison = task_overlap(row["detail"].as_str().unwrap());
    assert_eq!(comparison["task"], task_ref);
    assert_eq!(comparison["base"]["title"], "Shared");
    assert_eq!(comparison["local"]["title"], "Local");
    assert_eq!(comparison["incoming"]["title"], "Incoming");

    let mut final_text = a.task_file(task);
    final_text["prerequisites"] = serde_json::json!([task_ref]);
    let manifest = commit_task_resolution(
        &a,
        task,
        &serde_json::to_vec(&final_text).unwrap(),
        &comparison,
    );
    let (code, _) = a.refusal("import", &["--task-resolution", manifest.to_str().unwrap()]);
    assert_eq!(code, "task_sync_invalid_graph");
    assert_eq!(a.title(task), "Local");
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
    let comparison = task_overlap(&detail);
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
    let comparison = task_overlap(&detail);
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
    let comparison = task_overlap(&detail);
    assert!(comparison["incoming"].is_null(), "{comparison}");
    let files = sync_comparison_files(&receiver, &receiver.checkout().join("removal comparison"));
    let name = format!("{task_ref}.json");
    assert!(files.join("base").join(&name).is_file());
    assert!(files.join("local").join(&name).is_file());
    assert!(!files.join("incoming").join(&name).exists());
    let manifest = files.join("resolution.json");
    let generated: Value = serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
    assert_eq!(generated["overlaps"], serde_json::json!([comparison]));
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
    let task_ref = task.0.to_string();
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
    let receipt: Value = serde_json::from_slice(&output.stdout).unwrap();
    let rows = receipt["tasks"].as_array().unwrap();
    let held = rows.iter().find(|row| row["task"] == task_ref).unwrap();
    assert_eq!(held["status"], "held");
    let detail = held["detail"].as_str().unwrap();
    assert!(
        detail.contains("operand exceeds 2 MiB") && detail.contains("set-aside"),
        "{detail}"
    );
    assert_eq!(a.title(task), "Local");
    let details: Vec<_> = [first, second]
        .iter()
        .map(|id| {
            let row = rows
                .iter()
                .find(|row| row["task"] == id.0.to_string())
                .unwrap();
            assert_eq!(row["status"], "held");
            row["detail"].as_str().unwrap()
        })
        .collect();
    assert_eq!(
        details
            .iter()
            .filter(|d| d.contains("task_text_overlaps="))
            .count(),
        1
    );
    assert_eq!(
        details
            .iter()
            .filter(|d| d.contains("inline task comparisons exceed"))
            .count(),
        1
    );
    assert_eq!(a.title(unrelated), "Unrelated");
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
    b.commit("Change planning under A's work on B");
    a.merge_from(b);
    assert_eq!(a.sync("import", &[]).status.code(), Some(3));

    unpublished(a);
    b.work(&["add", "Newcomer", "--under", &newcomer_parent.0.to_string()]);
    assert_eq!(b.receipt("export", &[])["written"], 1);
    let newcomer = exported_id(b, "Newcomer");
    b.commit("Add Newcomer on B");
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
    a.commit("Publish A's planning");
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

/// A prerequisite this host dropped and has not exported still joins the
/// held task to its dependent in the graph the last import recorded.
#[test]
fn task_sync_cli_the_printed_set_aside_works_beside_a_dropped_prerequisite() {
    let fixture = test_support::temp_home().unwrap();
    let (a, b) = published_on_a(fixture.path(), |a| {
        let held = a.add_ref("Held");
        let dependent = a.add_ref("Dependent");
        a.work(&["update", &dependent, "--after", &held]);
    });
    let (held, dependent) = (exported_id(&a, "Held"), exported_id(&a, "Dependent"));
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
                &dependent.0.to_string(),
                "--drop-after",
                &held.0.to_string(),
            ]);
        },
        |_| {
            vec![format!(
                "{} <--baseline prerequisite-- {}",
                held.0, dependent.0
            )]
        },
        dependent,
    );
    assert_eq!(a.title(held), "Held, edited on B");
    let prerequisites = |host: &Host| {
        SqliteStore::open(project_database_path(
            &host.home,
            &ProjectId(PROJECT.into()),
        ))
        .unwrap()
        .work_prerequisites(dependent)
        .unwrap()
        .len()
    };
    assert_eq!((prerequisites(&a), prerequisites(&b)), (0, 0));
}

/// A task added under the held task waits with it, and so does one added
/// under that addition, which this host's graph would otherwise lack.
#[test]
fn task_sync_cli_the_printed_set_aside_keeps_additions_under_a_held_task_together() {
    const ADDITIONS: [&str; 2] = ["Child", "Grandchild"];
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
    let (_, added) = run_printed_set_aside(
        &a,
        &b,
        held,
        |b| {
            let mut under = held.0.to_string();
            for title in ADDITIONS {
                let output = work(
                    &b.home,
                    &b.marker,
                    &["add", title, "--under", &under, "--json"],
                );
                let child: Value = serde_json::from_slice(&output.stdout).unwrap();
                under = child["work"]["short_ref"].as_str().unwrap().to_owned();
            }
            ADDITIONS.to_vec()
        },
        |a| {
            a.work(&[
                "update",
                &sibling.0.to_string(),
                "--title",
                "Sibling, edited on A",
            ]);
        },
        |waiting| {
            (0..waiting.len())
                .map(|index| {
                    let mut path = waiting[index].0.to_string();
                    let next = waiting[..index]
                        .iter()
                        .rev()
                        .copied()
                        .chain([held, parent, sibling]);
                    for (edge, id) in next.take(8).enumerate() {
                        let arrow = if edge < index + 1 {
                            " --incoming parent--> "
                        } else if id == parent {
                            " --local parent--> "
                        } else {
                            " <--local parent-- "
                        };
                        path.push_str(arrow);
                        path.push_str(&id.0.to_string());
                    }
                    if index + 3 > 8 {
                        write!(path, " ... {}", sibling.0).unwrap();
                    }
                    path
                })
                .collect()
        },
        parent,
    );
    let titles = added.iter().map(|id| a.title(*id)).collect::<Vec<_>>();
    assert_eq!(titles, ADDITIONS);
    assert_eq!(b.title(sibling), "Sibling, edited on A");
}

#[test]
fn task_sync_cli_reports_the_blocking_task_at_the_end_of_a_long_prerequisite_route() {
    const CHAIN: [&str; 10] = [
        "Held",
        "First",
        "Second",
        "Third",
        "Fourth",
        "Fifth",
        "Sixth",
        "Seventh",
        "Eighth",
        "Unpublished",
    ];
    let fixture = test_support::temp_home().unwrap();
    let (a, b) = published_on_a(fixture.path(), |a| {
        let mut previous = a.add_ref(CHAIN[0]);
        for title in &CHAIN[1..] {
            let task = a.add_ref(title);
            a.work(&["update", &task, "--after", &previous]);
            previous = task;
        }
    });
    let ids = CHAIN.map(|title| exported_id(&a, title));
    let held = ids[0];
    let unpublished = ids[9];
    run_printed_set_aside(
        &a,
        &b,
        held,
        |b| {
            b.work(&["update", &held.0.to_string(), "--title", "Edited on B"]);
            vec!["Edited on B"]
        },
        |a| {
            a.work(&[
                "update",
                &unpublished.0.to_string(),
                "--title",
                "Edited on A",
            ]);
        },
        |_| {
            let mut route = held.0.to_string();
            for id in &ids[1..=8] {
                write!(route, " <--local prerequisite-- {}", id.0).unwrap();
            }
            write!(route, " ... {}", unpublished.0).unwrap();
            vec![route]
        },
        unpublished,
    );
    assert_eq!(a.title(held), "Edited on B");
}

/// A task this host changed and has not exported is never held back with a
/// held task: when the other host links it to a held addition, the import
/// still refuses, and this host's change stays.
#[test]
fn task_sync_cli_a_link_to_a_held_addition_from_planning_changed_here_refuses() {
    let fixture = test_support::temp_home().unwrap();
    let (a, b) = published_on_a(fixture.path(), |a| {
        let parent = a.add_ref("Parent");
        a.work(&["add", "Linked", "--under", &parent]);
        a.work(&["add", "Held", "--under", &parent]);
    });
    let (linked, held) = (exported_id(&a, "Linked"), exported_id(&a, "Held"));
    a.work(&["claim", &held.0.to_string()]);
    let output = work(
        &b.home,
        &b.marker,
        &["add", "Child", "--under", &held.0.to_string(), "--json"],
    );
    let child: Value = serde_json::from_slice(&output.stdout).unwrap();
    let child = child["work"]["short_ref"].as_str().unwrap().to_owned();
    assert_eq!(b.receipt("export", &[])["written"], 1);
    b.commit("Add Child under Held on B");
    a.merge_from(&b);
    assert_eq!(a.sync("import", &[]).status.code(), Some(3));

    a.work(&[
        "update",
        &linked.0.to_string(),
        "--title",
        "Linked, renamed on A",
    ]);
    b.work(&["update", &linked.0.to_string(), "--after", &child]);
    assert_eq!(b.receipt("export", &[])["written"], 1);
    b.commit("Make Linked wait on Child on B");
    a.merge_from(&b);
    let (code, _) = a.refusal("import", &[]);
    assert_eq!(code, "task_sync_divergent_planning");
    assert_eq!(a.title(linked), "Linked, renamed on A");
}

/// A removal another host made stays held for good once this host has
/// worked on the task. When tasks this host changed name it, as a parent and
/// as a prerequisite, every refusal on the printed path names an exit the
/// next step takes: the set-aside, then the rebuild that writes the removed
/// task back, through to an import and a push. The other host's next import
/// then refuses that task's return and holds back the tasks naming it, each
/// by name, applies the rest, and its own planning still publishes.
#[test]
fn task_sync_cli_the_printed_set_aside_works_beside_a_held_removal() {
    let fixture = test_support::temp_home().unwrap();
    let (a, b) = published_on_a(fixture.path(), |a| {
        let parent = a.add_ref("Parent");
        a.work(&["add", "Linked", "--under", &parent]);
        a.work(&["add", "Removed"]);
    });
    let (parent, linked, removed) = (
        exported_id(&a, "Parent"),
        exported_id(&a, "Linked"),
        exported_id(&a, "Removed"),
    );

    // A works on Removed; B removes it, so A holds the removal.
    a.work(&["claim", &removed.0.to_string()]);
    fs::remove_file(b.folder().join("tasks").join(format!("{}.json", removed.0))).unwrap();
    b.commit("Remove Removed on B");
    b.receipt("import", &[]);
    a.merge_from(&b);
    assert_eq!(a.sync("import", &[]).status.code(), Some(3));

    // A renames Linked, makes it wait on Removed and adds a child under
    // Removed and, before exporting that, takes B's new child of Parent: the
    // import refuses and names the set-aside.
    a.work(&[
        "update",
        &linked.0.to_string(),
        "--title",
        "Linked, renamed on A",
    ]);
    a.work(&[
        "update",
        &linked.0.to_string(),
        "--after",
        &removed.0.to_string(),
    ]);
    a.work(&["add", "Child", "--under", &removed.0.to_string()]);
    b.work(&["add", "Newcomer", "--under", &parent.0.to_string()]);
    assert_eq!(b.receipt("export", &[])["written"], 1);
    let newcomer = exported_id(&b, "Newcomer");
    b.commit("Add Newcomer on B");
    let before_merge = a.head();
    a.merge_from(&b);
    let merged = a.head();
    let (code, message) = a.refusal("import", &[]);
    assert_eq!(code, "task_sync_divergent_planning");
    let aside = set_aside_as_printed(&a, &message, &before_merge);
    assert_eq!(a.sync("import", &[]).status.code(), Some(3));

    // A also renames Parent and adds a task of its own, neither related to
    // Removed. The export refuses the references to the held removal and
    // names the rebuild that writes Removed back beside them; run as printed,
    // it goes ahead and Removed is no longer held.
    a.work(&[
        "update",
        &parent.0.to_string(),
        "--title",
        "Parent, renamed on A",
    ]);
    a.work(&["add", "Elsewhere"]);
    let (code, message) = a.refusal("export", &[]);
    assert_eq!(code, "task_sync_invalid_graph");
    // The printed exit is this same export with one flag added.
    let added = message
        .split('`')
        .find(|part| part.starts_with("--"))
        .unwrap_or_else(|| panic!("{message}"));
    let rebuilt = a.receipt("export", &[added]);
    assert_eq!(
        rebuilt["superseded"],
        serde_json::json!([removed.0.to_string()])
    );
    let (child, elsewhere) = (exported_id(&a, "Child"), exported_id(&a, "Elsewhere"));
    a.commit("Publish A's planning with Removed back");
    a.git(&["revert", "--no-edit", &aside]);

    // B's planning arrives, and nothing stays held on A.
    let imported = a.sync("import", &[]);
    assert_eq!(
        imported.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&imported.stdout)
    );
    a.git(&["merge-base", "--is-ancestor", &merged, "HEAD"]);
    assert_eq!(a.title(newcomer), "Newcomer");
    assert_eq!(a.title(linked), "Linked, renamed on A");
    push(&a);

    // B, which retired Removed, refuses its return and holds back the tasks
    // that name it, each by name, and applies every other change A
    // published. Its own planning still exports and publishes.
    b.merge_from(&a);
    let imported = b.sync("import", &[]);
    let report = String::from_utf8_lossy(&imported.stdout).into_owned();
    assert_eq!(imported.status.code(), Some(3), "{report}");
    let imported: Value = serde_json::from_slice(&imported.stdout).unwrap();
    let unapplied = imported["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|task| task["status"] != "applied")
        .map(|task| {
            (
                task["task"].as_str().unwrap().to_owned(),
                (
                    task["status"].as_str().unwrap().to_owned(),
                    task["reason"].as_str().unwrap().to_owned(),
                ),
            )
        })
        .collect::<std::collections::BTreeMap<_, _>>();
    let expected = [
        (removed, "refused", "id_collision"),
        (linked, "refused", "prerequisite_lifecycle"),
        (child, "held", "ancestor_binding"),
    ]
    .into_iter()
    .map(|(id, status, reason)| (id.0.to_string(), (status.to_owned(), reason.to_owned())))
    .collect::<std::collections::BTreeMap<_, _>>();
    assert_eq!(unapplied, expected, "{report}");
    assert_eq!(b.title(parent), "Parent, renamed on A");
    assert_eq!(b.title(elsewhere), "Elsewhere");
    b.work(&["add", "Later on B"]);
    assert_eq!(b.receipt("export", &[])["written"], 1);
    b.commit("Add Later on B");
    push(&b);
}

#[test]
fn task_sync_cli_complete_import_keeps_a_retained_local_task_owed_to_the_export() {
    let fixture = test_support::temp_home().unwrap();
    let root = fixture.path();
    let a = Host::new(root, "a");
    let b = Host::new(root, "b");
    b.work(&["add", "Shared from B"]);
    assert_eq!(b.receipt("export", &[])["route"], "bootstrap");
    b.commit("Publish planning from B");
    a.work(&["add", "Only on A"]);
    assert_eq!(a.receipt("export", &[])["route"], "bootstrap");
    let a_basis = root.join("a-basis.json");
    fs::copy(a.folder().join("project.json"), &a_basis).unwrap();
    let only_on_a = directory::read_folder(&a.folder()).unwrap().tree.tasks[0].id;
    a.commit("Publish planning from A");

    // A takes B's folder in place of its own and imports it completely: B's
    // task joins, and A's own task, which no shared folder has held, stays
    // A's and is owed to A's next export.
    let source = b.checkout().to_str().unwrap().to_owned();
    a.git(&["fetch", &source, "engram-data"]);
    a.git(&["reset", "--hard", "FETCH_HEAD"]);
    let enrolled = a.receipt("import", &["--basis", a_basis.to_str().unwrap()]);
    assert_eq!(enrolled["route"], "enrol");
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
fn task_sync_cli_an_export_beside_a_held_task_refuses_a_graph_neither_host_wrote() {
    let fixture = test_support::temp_home().unwrap();
    let root = fixture.path();
    let a = Host::new(root, "a");
    let b = Host::new(root, "b");
    for title in ["First", "Second"] {
        a.work(&["add", title]);
    }
    assert_eq!(a.receipt("export", &[])["route"], "bootstrap");
    let a_basis = root.join("a-basis.json");
    fs::copy(a.folder().join("project.json"), &a_basis).unwrap();
    a.commit("Publish planning from A");
    let tasks = directory::read_folder(&a.folder()).unwrap().tree.tasks;
    let id = |title: &str| tasks.iter().find(|task| task.title == title).unwrap().id;
    let reference = |title: &str| id(title).0.to_string();
    // A starts on First before enrolling, so the claim is no local change.
    a.work(&["claim", &reference("First")]);
    let enrolled = a.receipt("import", &["--basis", a_basis.to_str().unwrap()]);
    assert_eq!(enrolled["route"], "enrol");
    b.merge_from(&a);
    b.receipt("import", &["--empty-basis"]);

    // B makes First wait for Second; A holds that edit while it works on First.
    b.work(&[
        "update",
        &reference("First"),
        "--after",
        &reference("Second"),
    ]);
    assert_eq!(b.receipt("export", &[])["written"], 1);
    b.commit("First waits for Second on B");
    a.merge_from(&b);
    let held = a.sync("import", &[]);
    assert_eq!(
        held.status.code(),
        Some(3),
        "{}",
        String::from_utf8_lossy(&held.stderr)
    );

    // Here Second waits for First: valid in A's own graph, but a cycle beside
    // the held edit, which the export refuses rather than publishes.
    a.work(&[
        "update",
        &reference("Second"),
        "--after",
        &reference("First"),
    ]);
    let before = a.task_file(id("Second"));
    let (code, message) = a.refusal("export", &[]);
    assert_eq!(code, "task_sync_invalid_graph");
    assert!(message.contains("held"), "{message}");
    assert_eq!(a.task_file(id("Second")), before);
}

#[test]
fn task_sync_cli_another_hosts_exact_revert_of_a_task_exported_here_is_imported() {
    let fixture = test_support::temp_home().unwrap();
    let root = fixture.path();
    let a = Host::new(root, "a");
    let b = Host::new(root, "b");
    a.work(&["add", "Shared"]);
    assert_eq!(a.receipt("export", &[])["route"], "bootstrap");
    let a_basis = root.join("a-basis.json");
    fs::copy(a.folder().join("project.json"), &a_basis).unwrap();
    a.commit("Publish planning from A");
    assert_eq!(
        a.receipt("import", &["--basis", a_basis.to_str().unwrap()])["route"],
        "enrol"
    );
    let shared = directory::read_folder(&a.folder()).unwrap().tree.tasks[0].id;
    let reference = shared.0.to_string();
    let file = format!("tasks/{reference}.json");
    let original = fs::read(a.folder().join(&file)).unwrap();
    b.merge_from(&a);
    b.receipt("import", &["--empty-basis"]);

    // A renames the task and publishes it; B imports that, renames it back
    // and publishes the file exactly as it was at A's last import.
    a.work(&["update", &reference, "--title", "Shared, renamed on A"]);
    assert_eq!(a.receipt("export", &[])["written"], 1);
    a.commit("Rename Shared on A");
    b.merge_from(&a);
    assert_eq!(b.receipt("import", &[])["route"], "incremental");
    assert_eq!(b.title(shared), "Shared, renamed on A");
    b.work(&["update", &reference, "--title", "Shared"]);
    assert_eq!(b.receipt("export", &[])["written"], 1);
    b.commit("Rename Shared back on B");
    assert_eq!(fs::read(b.folder().join(&file)).unwrap(), original);

    // A's last import read the original file, so a diff from there shows
    // nothing for the task; the import still takes B's revert.
    a.merge_from(&b);
    assert_eq!(a.receipt("import", &[])["route"], "incremental");
    assert_eq!(a.title(shared), "Shared");
    assert_eq!(a.receipt("export", &[])["route"], "unchanged");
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
    let a_basis = root.join("a-basis.json");
    fs::copy(a.folder().join("project.json"), &a_basis).unwrap();
    a.commit("Publish planning from A");
    assert_eq!(
        a.receipt("import", &["--basis", a_basis.to_str().unwrap()])["route"],
        "enrol"
    );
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
    let a_basis = root.join("a-basis.json");
    fs::copy(a.folder().join("project.json"), &a_basis).unwrap();
    a.commit("Publish planning from A");
    assert_eq!(
        a.receipt("import", &["--basis", a_basis.to_str().unwrap()])["route"],
        "enrol"
    );
    let id = directory::read_folder(&a.folder()).unwrap().tree.tasks[0].id;
    b.merge_from(&a);
    b.receipt("import", &["--empty-basis"]);
    let reference = id.0.to_string();
    a.work(&["update", &reference, "--title", "Renamed on A"]);
    assert_eq!(a.receipt("export", &[])["written"], 1);
    a.commit("Rename on A");
    b.merge_from(&a);
    assert_eq!(b.receipt("import", &[])["route"], "incremental");
    assert_eq!(b.title(id), "Renamed on A");
    (a, b, id)
}

/// As [`published_rename`], and A then exports and commits an unrelated new
/// task without importing, so the rename was published by an earlier export
/// than the last one.
fn published_rename_then_another_export(root: &Path) -> (Host, Host, engram::WorkId) {
    let (a, b, id) = published_rename(root);
    a.work(&["add", "Unrelated on A"]);
    assert_eq!(a.receipt("export", &[])["written"], 1);
    a.commit("Add an unrelated task on A");
    (a, b, id)
}

#[test]
fn task_sync_cli_a_local_revert_after_a_later_export_meets_another_hosts_edit_as_divergence() {
    let fixture = test_support::temp_home().unwrap();
    let (a, b, id) = published_rename_then_another_export(fixture.path());
    let reference = id.0.to_string();
    a.work(&["update", &reference, "--title", "Shared"]);
    b.work(&["update", &reference, "--title", "Renamed on A, then on B"]);
    assert_eq!(b.receipt("export", &[])["written"], 1);
    b.commit("Rename on B");
    a.merge_from(&b);
    let (code, message) = a.refusal("import", &[]);
    assert_eq!(code, "task_sync_divergent_planning");
    assert!(message.contains(&reference), "{message}");
    assert_eq!(a.title(id), "Shared");
}

#[test]
fn task_sync_cli_a_claim_after_a_later_export_takes_another_hosts_edit() {
    let fixture = test_support::temp_home().unwrap();
    let (a, b, id) = published_rename_then_another_export(fixture.path());
    let reference = id.0.to_string();
    a.work(&["claim", &reference]);
    a.work(&[
        "update",
        &reference,
        "--release",
        "--reason",
        "Leave the task to B",
    ]);
    b.work(&["update", &reference, "--title", "Renamed on A, then on B"]);
    assert_eq!(b.receipt("export", &[])["written"], 1);
    b.commit("Rename on B");
    a.merge_from(&b);
    let imported = a.receipt("import", &[]);
    assert_eq!(imported["route"], "incremental");
    assert!(
        imported["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .all(|task| task["status"] == "applied"),
        "{imported}"
    );
    assert_eq!(a.title(id), "Renamed on A, then on B");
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
    b.commit("Rename on B");
    a.merge_from(&b);
    let (code, message) = a.refusal("import", &[]);
    assert_eq!(code, "task_sync_divergent_planning");
    assert!(message.contains(&reference), "{message}");
    assert_eq!(a.title(id), "Shared");
}

#[test]
fn task_sync_cli_a_claim_on_a_published_edit_takes_another_hosts_edit() {
    let fixture = test_support::temp_home().unwrap();
    let (a, b, id) = published_rename(fixture.path());
    let reference = id.0.to_string();
    // A only claims and releases the task it published: execution, not
    // planning. A live claim would hold the incoming edit instead.
    a.work(&["claim", &reference]);
    a.work(&[
        "update",
        &reference,
        "--release",
        "--reason",
        "Leave the task to B",
    ]);
    b.work(&["update", &reference, "--title", "Renamed on A, then on B"]);
    assert_eq!(b.receipt("export", &[])["written"], 1);
    b.commit("Rename on B");
    a.merge_from(&b);
    let imported = a.receipt("import", &[]);
    assert_eq!(imported["route"], "incremental");
    assert!(
        imported["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .all(|task| task["status"] == "applied"),
        "{imported}"
    );
    assert_eq!(a.title(id), "Renamed on A, then on B");
}

#[test]
fn task_sync_cli_an_exact_revert_of_a_rebuilt_folder_is_imported() {
    let fixture = test_support::temp_home().unwrap();
    let root = fixture.path();
    let a = Host::new(root, "a");
    let b = Host::new(root, "b");
    a.work(&["add", "Shared"]);
    assert_eq!(a.receipt("export", &[])["route"], "bootstrap");
    let a_basis = root.join("a-basis.json");
    fs::copy(a.folder().join("project.json"), &a_basis).unwrap();
    a.commit("Publish planning from A");
    assert_eq!(
        a.receipt("import", &["--basis", a_basis.to_str().unwrap()])["route"],
        "enrol"
    );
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
    a.commit("Rebuild the folder on A");
    b.merge_from(&a);
    b.receipt("import", &[]);
    assert_eq!(b.title(shared), "Shared, renamed on A");
    b.work(&["update", &reference, "--title", "Shared"]);
    b.receipt("export", &[]);
    b.commit("Rename Shared back on B");
    assert_eq!(fs::read(b.folder().join(&file)).unwrap(), original);

    // No diff from A's last import shows the task, and the rebuild kept no
    // record of what it published; A imports the folder completely against
    // its own head and takes B's revert.
    a.merge_from(&b);
    assert_eq!(a.receipt("import", &[])["route"], "complete");
    assert_eq!(a.title(shared), "Shared");
    assert_eq!(a.receipt("export", &[])["route"], "unchanged");
}

#[test]
fn task_sync_cli_an_exact_revert_of_a_rebuilt_folder_is_imported_after_a_later_incremental_export()
{
    let fixture = test_support::temp_home().unwrap();
    let root = fixture.path();
    let a = Host::new(root, "a");
    let b = Host::new(root, "b");
    a.work(&["add", "Shared"]);
    a.work(&["add", "Other"]);
    assert_eq!(a.receipt("export", &[])["route"], "bootstrap");
    let a_basis = root.join("a-basis.json");
    fs::copy(a.folder().join("project.json"), &a_basis).unwrap();
    a.commit("Publish planning from A");
    assert_eq!(
        a.receipt("import", &["--basis", a_basis.to_str().unwrap()])["route"],
        "enrol"
    );
    let tasks = directory::read_folder(&a.folder()).unwrap().tree.tasks;
    let shared = tasks.iter().find(|task| task.title == "Shared").unwrap().id;
    let other = tasks.iter().find(|task| task.title == "Other").unwrap().id;
    let (shared_ref, other_ref) = (shared.0.to_string(), other.0.to_string());
    let file = format!("tasks/{shared_ref}.json");
    let original = fs::read(a.folder().join(&file)).unwrap();
    b.merge_from(&a);
    b.receipt("import", &["--empty-basis"]);

    // A renames Shared and rewrites the complete folder, then renames Other
    // and exports only that, committing both before importing.
    a.work(&["update", &shared_ref, "--title", "Shared, renamed on A"]);
    assert_eq!(a.receipt("export", &["--rebuild"])["route"], "rebuild");
    a.commit("Rebuild the folder on A");
    a.work(&["update", &other_ref, "--title", "Other, renamed on A"]);
    assert_eq!(a.receipt("export", &[])["route"], "incremental");
    a.commit("Rename Other on A");

    // B takes both, and returns Shared exactly to its bytes at A's import.
    b.merge_from(&a);
    b.receipt("import", &[]);
    b.work(&["update", &shared_ref, "--title", "Shared"]);
    b.receipt("export", &[]);
    b.commit("Rename Shared back on B");
    assert_eq!(fs::read(b.folder().join(&file)).unwrap(), original);

    // The incremental export adopts A's exact rebuild commit. Import compares
    // B's revert against that planning and takes the revert incrementally.
    a.merge_from(&b);
    assert_eq!(a.receipt("import", &[])["route"], "incremental");
    assert_eq!(a.title(shared), "Shared");
    assert_eq!(a.title(other), "Other, renamed on A");
}

#[test]
fn task_sync_cli_a_merge_keeping_the_other_hosts_version_imports_it_and_a_discarded_export_is_owed_again()
 {
    let fixture = test_support::temp_home().unwrap();
    let root = fixture.path();
    let a = Host::new(root, "a");
    let b = Host::new(root, "b");
    a.work(&["add", "Shared"]);
    assert_eq!(a.receipt("export", &[])["route"], "bootstrap");
    let a_basis = root.join("a-basis.json");
    fs::copy(a.folder().join("project.json"), &a_basis).unwrap();
    a.commit("Publish planning from A");
    let enrolled = a.receipt("import", &["--basis", a_basis.to_str().unwrap()]);
    assert_eq!(enrolled["route"], "enrol");
    let shared = directory::read_folder(&a.folder()).unwrap().tree.tasks[0].id;
    let reference = shared.0.to_string();
    b.merge_from(&a);
    b.receipt("import", &["--empty-basis"]);

    // Both hosts change the same task and commit; A merges B and keeps B's
    // version. A's own commit is still in the history, so its write was
    // published, and the import applies B's version.
    a.work(&["update", &reference, "--title", "Shared, edited on A"]);
    assert_eq!(a.receipt("export", &[])["written"], 1);
    a.commit("Edit Shared on A");
    b.work(&["update", &reference, "--title", "Shared, edited on B"]);
    assert_eq!(b.receipt("export", &[])["written"], 1);
    b.commit("Edit Shared on B");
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

    // A change exported and then discarded, with no commit since, is owed
    // again by the next import and written by the export after it.
    a.work(&["update", &reference, "--title", "Shared, edited again on A"]);
    assert_eq!(a.receipt("export", &[])["written"], 1);
    a.git(&["checkout", "--", ".engram"]);
    assert_eq!(a.receipt("import", &[])["route"], "incremental");
    let exported = a.receipt("export", &[]);
    assert_eq!(
        (&exported["route"], &exported["written"]),
        (&"incremental".into(), &1.into())
    );
    assert_eq!(a.task_file(shared)["title"], "Shared, edited again on A");
}
