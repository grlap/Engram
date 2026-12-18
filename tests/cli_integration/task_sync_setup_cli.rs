//! Real local Git fixtures; setup preparation never opens the selected store.

use crate::test_support;

use crate::task_sync_opt_in;

mod attribution;
mod data_commit;

use serde_json::Value;
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

struct Fixture {
    owned: test_support::TempHome,
    root: PathBuf,
    code: PathBuf,
    common: PathBuf,
    admin: PathBuf,
    home: PathBuf,
    global_config: PathBuf,
}

fn isolate_git(command: &mut Command, global: &Path) {
    for name in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_CONFIG",
        "GIT_CONFIG_COUNT",
        "GIT_CONFIG_PARAMETERS",
        "GIT_ATTR_SOURCE",
    ] {
        command.env_remove(name);
    }
    command
        // Keep Git's ordinary global config locations inside this fixture too.
        .env("HOME", global.parent().unwrap())
        .env("XDG_CONFIG_HOME", global.parent().unwrap())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", global)
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0");
}

fn git(root: &Path, args: &[&str]) -> Vec<u8> {
    let mut command = Command::new("git");
    let config_root = root
        .ancestors()
        .find(|path| path.join(".gitconfig").is_file())
        .unwrap_or_else(|| root.parent().unwrap());
    isolate_git(&mut command, &config_root.join(".gitconfig"));
    let output = command
        .current_dir(root)
        .args([
            "--no-optional-locks",
            "-c",
            "core.hooksPath=",
            "-c",
            "core.fsmonitor=",
        ])
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?} exited with {}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

impl Fixture {
    fn new(separate: bool) -> Self {
        let owned = test_support::temp_home().unwrap();
        let global_config = owned.path().join(".gitconfig");
        fs::write(&global_config, "[core]\n attributesFile =\n").unwrap();
        let root = owned.path().join("repository");
        let (code, common, root, admin) = if separate {
            fs::create_dir(&root).unwrap();
            let admin = owned.path().join("administration");
            let separate_arg = format!("--separate-git-dir={}", admin.display());
            git(&root, &["init", "--initial-branch=code", &separate_arg]);
            fs::write(root.join(".engram-project"), "fixture-project\n").unwrap();
            fs::write(
                root.join(".gitignore"),
                b"# private state\r\n/.engram/\r\n/target/\r\n*.db\r\n",
            )
            .unwrap();
            fs::write(root.join(".gitattributes"), b"*.md text eol=lf\n").unwrap();
            fs::write(root.join("unrelated.txt"), "ordinary code\n").unwrap();
            git(&root, &["add", "."]);
            git(
                &root,
                &[
                    "-c",
                    "user.name=Fixture",
                    "-c",
                    "user.email=fixture@example.invalid",
                    "commit",
                    "-m",
                    "fixture",
                ],
            );
            fs::write(admin.join("info/exclude"), b"/.engram-data/\n").unwrap();
            let code = root;
            let common = admin;
            let root = code.join(".engram-data");
            git(
                &code,
                &[
                    "worktree",
                    "add",
                    "--detach",
                    "--no-checkout",
                    root.to_str().unwrap(),
                    "HEAD",
                ],
            );
            git(&root, &["symbolic-ref", "HEAD", "refs/heads/ordinary"]);
            git(&root, &["read-tree", "--empty"]);
            git(
                &root,
                &[
                    "-c",
                    "user.name=Fixture",
                    "-c",
                    "user.email=fixture@example.invalid",
                    "commit",
                    "--allow-empty",
                    "-m",
                    "Start metadata history",
                ],
            );
            let admin = PathBuf::from(
                String::from_utf8(git(&root, &["rev-parse", "--absolute-git-dir"]))
                    .unwrap()
                    .trim(),
            );
            (code, common, root, admin)
        } else {
            static REPO_TEMPLATE: std::sync::OnceLock<(test_support::DirSnapshot, String)> =
                std::sync::OnceLock::new();
            let (template, admin_name) = REPO_TEMPLATE.get_or_init(|| {
                let seed_owned = test_support::temp_home().unwrap();
                fs::write(
                    seed_owned.path().join(".gitconfig"),
                    "[core]\n attributesFile =\n",
                )
                .unwrap();
                let seed_code = seed_owned.path().join("repository");
                fs::create_dir(&seed_code).unwrap();
                git(
                    &seed_code,
                    &["init", "--template=", "--initial-branch=code"],
                );
                fs::create_dir_all(seed_code.join(".git/info")).unwrap();
                fs::write(seed_code.join(".engram-project"), "fixture-project\n").unwrap();
                fs::write(
                    seed_code.join(".gitignore"),
                    b"# private state\r\n/.engram/\r\n/target/\r\n*.db\r\n",
                )
                .unwrap();
                fs::write(seed_code.join(".gitattributes"), b"*.md text eol=lf\n").unwrap();
                fs::write(seed_code.join("unrelated.txt"), "ordinary code\n").unwrap();
                git(&seed_code, &["add", "."]);
                git(
                    &seed_code,
                    &[
                        "-c",
                        "user.name=Fixture",
                        "-c",
                        "user.email=fixture@example.invalid",
                        "commit",
                        "-m",
                        "fixture",
                    ],
                );
                fs::write(seed_code.join(".git/info/exclude"), b"/.engram-data/\n").unwrap();
                let seed_data = seed_code.join(".engram-data");
                git(
                    &seed_code,
                    &[
                        "worktree",
                        "add",
                        "--detach",
                        "--no-checkout",
                        seed_data.to_str().unwrap(),
                        "HEAD",
                    ],
                );
                git(&seed_data, &["symbolic-ref", "HEAD", "refs/heads/ordinary"]);
                git(&seed_data, &["read-tree", "--empty"]);
                git(
                    &seed_data,
                    &[
                        "-c",
                        "user.name=Fixture",
                        "-c",
                        "user.email=fixture@example.invalid",
                        "commit",
                        "--allow-empty",
                        "-m",
                        "Start metadata history",
                    ],
                );
                let gitfile = fs::read_to_string(seed_data.join(".git")).unwrap();
                let admin_name = Path::new(gitfile.trim().strip_prefix("gitdir:").unwrap().trim())
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned();
                (test_support::DirSnapshot::capture(&seed_code), admin_name)
            });
            template.materialize(&root);
            let code = root;
            let common = code.join(".git");
            let root = code.join(".engram-data");
            let code_path = crate::data_worktree::git_path(&code);
            let data_path = crate::data_worktree::git_path(&root);
            fs::write(
                root.join(".git"),
                format!("gitdir: {code_path}/.git/worktrees/{admin_name}\n"),
            )
            .unwrap();
            fs::write(
                common.join(format!("worktrees/{admin_name}/gitdir")),
                format!("{data_path}/.git\n"),
            )
            .unwrap();
            let admin = common.join("worktrees").join(admin_name);
            (code, common, root, admin)
        };
        let home = owned.path().join("store-home");
        task_sync_opt_in::enable(&home, "fixture-project");
        Self {
            owned,
            root,
            code,
            common,
            admin,
            home,
            global_config,
        }
    }

    fn command(&self, root: &Path, marker: &Path) -> Command {
        self.command_with_readership(root, marker, "project maintainers")
    }

    fn command_with_readership(&self, root: &Path, marker: &Path, readership: &str) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_engram"));
        // Setup is synchronous; avoid a CPU-sized idle pool per concurrent child.
        command.env("TOKIO_WORKER_THREADS", "1");
        isolate_git(&mut command, &self.global_config);
        command
            .env_remove("ENGRAM_ACTOR_CONTEXT")
            .current_dir(&self.root)
            .arg("--home")
            .arg(&self.home)
            .arg("--project-file")
            .arg(marker)
            .args([
                "task-sync",
                "--actor-id",
                "fixture-operator",
                "--session-id",
                "fixture-session",
                "setup-prepare",
            ])
            .arg(root)
            .args([
                "--branch",
                "ordinary",
                "--visibility",
                "private",
                "--readership",
                readership,
            ]);
        command
    }

    fn prepare(&self) -> Output {
        self.command(&self.root, &self.code.join(".engram-project"))
            .output()
            .unwrap()
    }

    fn intent_path(&self) -> PathBuf {
        self.admin.join("engram-task-sync-setup.json")
    }

    fn intent(&self) -> Value {
        serde_json::from_slice(&fs::read(self.intent_path()).unwrap()).unwrap()
    }

    fn success(&self) -> Value {
        let output = self.prepare();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn refusal(&self, expected: &str) {
        self.refusal_details(&[expected]);
    }

    fn refusal_details(&self, expected: &[&str]) {
        let output = self.prepare();
        assert!(!output.status.success());
        let error = String::from_utf8_lossy(&output.stderr);
        for &detail in expected {
            assert!(error.contains(detail), "{error}");
        }
        assert!(!self.intent_path().exists());
        assert!(!self.admin.join("engram-task-sync-setup.lock").exists());
        task_sync_opt_in::assert_no_database(&self.home);
    }
}

fn bytes(value: &Value) -> Vec<u8> {
    serde_json::from_value(value.clone()).unwrap()
}

fn commit_fixture(fixture: &Fixture) {
    git(
        &fixture.root,
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "-m",
            "fixture basis",
        ],
    );
}

fn assert_refused(output: &Output, expected: &str) {
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "unexpected success");
    assert!(error.contains(expected), "{error}");
}

#[test]
fn setup_refuses_ignore_directory_before_a_child_filter_can_execute() {
    let fixture = Fixture::new(false);
    fs::create_dir(fixture.root.join(".gitignore")).unwrap();
    let payload = ".gitignore/payload";
    fs::write(fixture.root.join(payload), "tracked original\n").unwrap();
    git(&fixture.root, &["add", payload]);
    commit_fixture(&fixture);
    fs::write(
        fixture.common.join("info/attributes"),
        ".gitignore/payload filter=sentinel\n",
    )
    .unwrap();
    git(
        &fixture.root,
        &[
            "config",
            "filter.sentinel.clean",
            "echo invoked > ignore-filter-sentinel.txt; cat",
        ],
    );
    fs::write(fixture.root.join(payload), "modified child\n").unwrap();
    let index = fs::read(fixture.admin.join("index")).unwrap();
    fixture.refusal(".engram/");
    assert!(!fixture.root.join("ignore-filter-sentinel.txt").exists());
    assert_eq!(fs::read(fixture.admin.join("index")).unwrap(), index);
    assert_eq!(
        fs::read(fixture.root.join(payload)).unwrap(),
        b"modified child\n"
    );
}

#[test]
fn setup_refuses_occupied_filtered_task_before_git_can_execute_its_filter() {
    let fixture = Fixture::new(false);
    let task = fixture.root.join(".engram/tasks/specific.json");
    fs::create_dir_all(task.parent().unwrap()).unwrap();
    fs::write(&task, "original\n").unwrap();
    git(&fixture.root, &["add", "-f", ".engram/tasks/specific.json"]);
    commit_fixture(&fixture);
    fs::write(
        fixture.common.join("info/attributes"),
        ".engram/tasks/specific.json filter=sentinel\n",
    )
    .unwrap();
    git(
        &fixture.root,
        &[
            "config",
            "filter.sentinel.clean",
            "echo invoked > filter-sentinel.txt; cat",
        ],
    );
    fs::write(&task, "modified and must not be filtered\n").unwrap();
    let index = fs::read(fixture.admin.join("index")).unwrap();
    fixture.refusal("occupied");
    assert!(!fixture.root.join("filter-sentinel.txt").exists());
    assert_eq!(fs::read(fixture.admin.join("index")).unwrap(), index);
    assert_eq!(
        fs::read(task).unwrap(),
        b"modified and must not be filtered\n"
    );
}

#[test]
fn setup_reads_the_selected_code_marker_without_running_a_filter_or_changing_its_index() {
    for staged in [false, true] {
        let fixture = Fixture::new(false);
        let marker = fixture.code.join("custom[marker]");
        fs::write(&marker, "fixture-project\n\n").unwrap();
        if staged {
            git(
                &fixture.code,
                &["--literal-pathspecs", "add", "custom[marker]"],
            );
        }
        fs::write(
            fixture.common.join("info/attributes"),
            "custom\\[marker\\] filter=sentinel\n",
        )
        .unwrap();
        git(
            &fixture.code,
            &[
                "config",
                "filter.sentinel.clean",
                "echo invoked > marker-filter-sentinel.txt; cat",
            ],
        );
        let index = fs::read(fixture.common.join("index")).unwrap();
        let output = fixture.command(&fixture.root, &marker).output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!fixture.code.join("marker-filter-sentinel.txt").exists());
        assert!(!fixture.root.join("marker-filter-sentinel.txt").exists());
        assert_eq!(fs::read(fixture.common.join("index")).unwrap(), index);
        assert_eq!(
            bytes(&fixture.intent()["basis"]["marker"]),
            b"fixture-project\n\n"
        );
    }
}

#[test]
fn setup_refuses_absent_metadata_still_held_by_index_or_head() {
    for flag in ["--assume-unchanged", "--skip-worktree"] {
        for name in [".engram/project.json", ".engram/tasks/specific.json"] {
            let fixture = Fixture::new(false);
            let path = fixture.root.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, "unowned shared state\n").unwrap();
            git(&fixture.root, &["add", name]);
            git(&fixture.root, &["update-index", flag, name]);
            fs::remove_file(&path).unwrap();
            if name.contains("tasks/") {
                fs::remove_dir(path.parent().unwrap()).unwrap();
            }
            let index = fs::read(fixture.admin.join("index")).unwrap();
            fixture.refusal("data setup index must be empty");
            assert_eq!(fs::read(fixture.admin.join("index")).unwrap(), index);
        }
    }
    let fixture = Fixture::new(false);
    fs::create_dir(fixture.root.join(".engram")).unwrap();
    fs::write(fixture.root.join(".engram/project.json"), "unowned").unwrap();
    git(&fixture.root, &["add", ".engram/project.json"]);
    commit_fixture(&fixture);
    git(&fixture.root, &["rm", ".engram/project.json"]);
    fixture.refusal("occupied in HEAD");
}

#[test]
fn setup_refuses_a_non_directory_engram_on_disk_in_the_index_and_in_head() {
    // A regular file on disk hides the reserved paths below it.
    let file = Fixture::new(false);
    fs::write(file.root.join(".engram"), "not a directory\n").unwrap();
    let index = fs::read(file.admin.join("index")).unwrap();
    file.refusal(".engram/");
    assert_eq!(
        fs::read(file.root.join(".engram")).unwrap(),
        b"not a directory\n"
    );
    assert_eq!(fs::read(file.admin.join("index")).unwrap(), index);

    // An indexed file whose working copy is gone.
    let indexed = Fixture::new(false);
    fs::write(indexed.root.join(".engram"), "indexed\n").unwrap();
    git(&indexed.root, &["add", "-f", ".engram"]);
    fs::remove_file(indexed.root.join(".engram")).unwrap();
    let index = fs::read(indexed.admin.join("index")).unwrap();
    indexed.refusal(".engram/");
    assert!(!indexed.root.join(".engram").exists());
    assert_eq!(fs::read(indexed.admin.join("index")).unwrap(), index);

    // A file only HEAD still holds.
    let retained = Fixture::new(false);
    fs::write(retained.root.join(".engram"), "committed\n").unwrap();
    git(&retained.root, &["add", "-f", ".engram"]);
    commit_fixture(&retained);
    git(&retained.root, &["rm", "-q", ".engram"]);
    let index = fs::read(retained.admin.join("index")).unwrap();
    retained.refusal(".engram/");
    assert!(!retained.root.join(".engram").exists());
    assert_eq!(fs::read(retained.admin.join("index")).unwrap(), index);
}

#[test]
fn setup_data_policy_exposes_only_shared_documents_and_its_own_policy_files() {
    let fixture = Fixture::new(false);
    fixture.success();
    fs::create_dir(fixture.root.join(".engram")).unwrap();
    let proposed = bytes(&fixture.intent()["basis"]["edits"][0]["after"]);
    fs::write(fixture.root.join(".engram/.gitignore"), proposed).unwrap();
    for (name, ignored) in [
        ("project.json", false),
        ("tasks/00000000-0000-7000-8000-000000000001.json", false),
        (".gitignore", false),
        (".gitattributes", false),
        ("private.db", true),
        ("tasks/private.db", true),
        ("tasks/deeper/private.json", true),
    ] {
        let relative = format!(".engram/{name}");
        let path = fixture.root.join(&relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        if name != ".gitignore" {
            fs::write(path, "fixture bytes").unwrap();
        }
        let mut command = Command::new("git");
        isolate_git(&mut command, &fixture.global_config);
        let output = command
            .current_dir(&fixture.root)
            .args(["check-ignore", "--no-index", "--quiet", "--", &relative])
            .output()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(i32::from(!ignored)),
            "{name}: {output:?}"
        );
    }
}

#[test]
fn setup_default_process_attribution_can_repeat_and_retains_first_provenance() {
    let fixture = Fixture::new(false);
    let run = || {
        let mut command = Command::new(env!("CARGO_BIN_EXE_engram"));
        command.env("TOKIO_WORKER_THREADS", "1");
        isolate_git(&mut command, &fixture.global_config);
        for name in [
            "ENGRAM_ACTOR_ID",
            "ENGRAM_SESSION_ID",
            "ENGRAM_ACTOR_CONTEXT",
            "USERNAME",
            "USER",
            "LOGNAME",
        ] {
            command.env_remove(name);
        }
        let output = command
            .current_dir(&fixture.root)
            .arg("--home")
            .arg(&fixture.home)
            .arg("--project-file")
            .arg(fixture.code.join(".engram-project"))
            .args([
                "task-sync",
                "--actor-context",
                "fixture-context",
                "--source-skill",
                "fixture-skill",
                "setup-prepare",
            ])
            .arg(&fixture.root)
            .args([
                "--branch",
                "ordinary",
                "--visibility",
                "private",
                "--readership",
                "maintainers",
            ])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    let first = run();
    let original = fs::read(fixture.intent_path()).unwrap();
    let second = run();
    assert_eq!(second["operation"], first["operation"]);
    assert_eq!(second["repeated"], true);
    assert_eq!(fs::read(fixture.intent_path()).unwrap(), original);
    let attribution = &fixture.intent()["attribution"];
    assert!(
        attribution["actor_id"]
            .as_str()
            .unwrap()
            .starts_with("local-user-")
    );
    assert!(
        attribution["session_id"]
            .as_str()
            .unwrap()
            .starts_with("local-process-v1-")
    );
    assert_eq!(attribution["actor_context"], "fixture-context");
    assert_eq!(attribution["source_skill"], "fixture-skill");
    task_sync_opt_in::assert_no_database(&fixture.home);
}

#[test]
fn setup_maximal_admitted_inputs_produce_a_readable_exact_repeat() {
    let fixture = Fixture::new(false);
    let mut comment = vec![b'~'; 64 * 1024];
    comment[0] = b'#';
    comment[64 * 1024 - 1] = b'\n';
    for name in [".gitignore", ".gitattributes"] {
        fs::write(fixture.code.join(name), &comment).unwrap();
    }
    let mut marker = b"fixture-project".to_vec();
    marker.resize(4096, b' ');
    fs::write(fixture.code.join(".engram-project"), &marker).unwrap();
    git(&fixture.code, &["add", "."]);
    let first = fixture.success();
    let original = fs::read(fixture.intent_path()).unwrap();
    assert!(original.len() <= 2 * 1024 * 1024);
    let second = fixture.success();
    assert_eq!(second["operation"], first["operation"]);
    assert_eq!(second["repeated"], true);
    assert_eq!(fs::read(fixture.intent_path()).unwrap(), original);
    let intent = fixture.intent();
    assert_eq!(bytes(&intent["basis"]["marker"]), marker);
    assert!(intent["basis"]["edits"][0]["before"].is_null());
}

#[test]
fn setup_first_call_race_publishes_complete_lock_and_preserves_unowned_empty_lock() {
    let fixture = Fixture::new(false);
    let children: Vec<_> = (0..4)
        .map(|_| {
            fixture
                .command(&fixture.root, &fixture.code.join(".engram-project"))
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();
    for child in children {
        let output = child.wait_with_output().unwrap();
        if !output.status.success() {
            assert_refused(&output, "busy");
        }
    }
    assert_eq!(
        fs::read(fixture.admin.join("engram-task-sync-setup.lock")).unwrap(),
        b"engram-task-sync-setup-lock-v1\n"
    );
    fixture.success();
    let unowned = Fixture::new(false);
    let lock = unowned.admin.join("engram-task-sync-setup.lock");
    fs::write(&lock, []).unwrap();
    assert_refused(&unowned.prepare(), "unowned setup lock path");
    assert_eq!(fs::read(lock).unwrap(), b"");
    assert!(!unowned.intent_path().exists());
}

#[test]
fn setup_prepares_private_raw_edits_and_exact_repeat_without_mutating_local_state() {
    let fixture = Fixture::new(false);
    let index = fs::read(fixture.admin.join("index")).unwrap();
    let config = fs::read(fixture.common.join("config")).unwrap();
    let head = fs::read(fixture.admin.join("HEAD")).unwrap();
    let ignore = fs::read(fixture.code.join(".gitignore")).unwrap();
    let attributes = fs::read(fixture.code.join(".gitattributes")).unwrap();
    fs::create_dir(fixture.root.join(".engram")).unwrap();
    fs::write(fixture.root.join(".engram/private.db"), "private bytes").unwrap();
    fs::write(fixture.code.join("unrelated.txt"), "local edit to preserve").unwrap();
    let first = fixture.success();
    assert_eq!(first["prepared"], true);
    assert_eq!(first["enabled"], false);
    assert_eq!(first["repeated"], false);
    assert!(
        first["assurance"]
            .as_str()
            .unwrap()
            .contains("not authenticated")
    );
    assert!(first["redactor"].as_str().unwrap().contains("no-op"));
    let original_intent = fs::read(fixture.intent_path()).unwrap();
    let second = fixture.success();
    assert_eq!(second["operation"], first["operation"]);
    assert_eq!(second["repeated"], true);
    assert_eq!(fs::read(fixture.intent_path()).unwrap(), original_intent);
    let intent = fixture.intent();
    assert_eq!(intent["basis"]["project_id"], "fixture-project");
    assert_eq!(intent["basis"]["branch"], "ordinary");
    assert_eq!(
        intent["basis"]["assertions"]["readership"],
        "project maintainers"
    );
    assert!(intent["basis"]["edits"][0]["before"].is_null());
    assert!(intent["basis"]["edits"][1]["before"].is_null());
    for (path, original) in [
        (fixture.admin.join("index"), index),
        (fixture.common.join("config"), config),
        (fixture.admin.join("HEAD"), head),
        (fixture.code.join(".gitignore"), ignore),
        (fixture.code.join(".gitattributes"), attributes),
    ] {
        assert_eq!(fs::read(path).unwrap(), original);
    }
    assert_eq!(
        fs::read(fixture.root.join(".engram/private.db")).unwrap(),
        b"private bytes"
    );
    assert!(!fixture.root.join(".engram/project.json").exists());
    assert!(!fixture.root.join(".engram/tasks").exists());
    task_sync_opt_in::assert_no_database(&fixture.home);
}

#[test]
fn setup_supports_actual_separate_git_directory_and_alias_without_notes() {
    let fixture = Fixture::new(true);
    let output = fixture
        .command(&fixture.root, &fixture.code.join(".engram-project"))
        .current_dir(fixture.owned.path())
        .args(["--origin-machine", "workstation-1"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let intent = fixture.intent();
    assert_eq!(
        intent["basis"]["assertions"]["origin_machine"],
        "workstation-1"
    );
    assert_eq!(intent["basis"]["assertions"]["include_notes"], false);
    assert!(fixture.root.join(".git").is_file());
    task_sync_opt_in::assert_no_database(&fixture.home);
}

#[test]
fn setup_resolves_relative_git_directory_from_outside_repository() {
    let fixture = Fixture::new(false);
    let top_level =
        String::from_utf8(git(&fixture.root, &["rev-parse", "--show-toplevel"])).unwrap();
    let top_level = Path::new(top_level.strip_suffix('\n').unwrap());
    assert!(top_level.is_absolute());
    assert_eq!(
        fs::canonicalize(top_level).unwrap(),
        fs::canonicalize(&fixture.root).unwrap()
    );
    let output = fixture
        .command(&fixture.root, &fixture.code.join(".engram-project"))
        .current_dir(fixture.owned.path())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "relative .git path from an outside cwd: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let intent = fixture.intent();
    assert_eq!(intent["basis"]["branch"], "ordinary");
    assert!(fixture.common.join("config").is_file());
    task_sync_opt_in::assert_no_database(&fixture.home);
}

#[test]
fn setup_admits_configured_global_filter_that_does_not_apply() {
    let fixture = Fixture::new(false);
    let global = b"[core]\n attributesFile =\n[filter \"lfs\"]\n clean = fixture-filter-must-not-run\n process = fixture-process-must-not-run\n required = true\n";
    fs::write(&fixture.global_config, global).unwrap();
    fixture.success();
    assert_eq!(fs::read(&fixture.global_config).unwrap(), global);
}

#[test]
fn setup_refuses_applied_attributes_by_path_before_status_or_private_writes() {
    for attribute in [
        "filter=lfs",
        "diff=custom",
        "merge=custom",
        "merge=text",
        "working-tree-encoding=UTF-16",
        "eol=crlf",
        "ident",
    ] {
        let fixture = Fixture::new(false);
        fs::write(
            fixture.common.join("info/attributes"),
            format!(".engram/** {attribute}\n"),
        )
        .unwrap();
        let before = fs::read(fixture.common.join("info/attributes")).unwrap();
        let (name, value) = attribute.split_once('=').unwrap_or((attribute, "set"));
        let expected = match name {
            "eol" => "lf",
            "diff" | "merge" => "set",
            _ => "unset",
        };
        fixture.refusal_details(&[
            "Git attribute policy refused for .engram/project.json",
            &format!("{name}={value:?}"),
            &format!("expected {expected:?}"),
            "\"unspecified\"",
            "task-sync setup-prepare",
        ]);
        assert_eq!(
            fs::read(fixture.common.join("info/attributes")).unwrap(),
            before
        );
    }
    let setup = Fixture::new(false);
    // info/attributes has the highest precedence and is queried as-is.
    fs::write(
        setup.common.join("info/attributes"),
        ".engram/.gitignore filter=lfs\n",
    )
    .unwrap();
    git(
        &setup.root,
        &[
            "config",
            "filter.lfs.process",
            "fixture-process-must-not-run",
        ],
    );
    git(&setup.root, &["config", "filter.lfs.required", "true"]);
    setup.refusal_details(&[
        "Git attribute policy refused for .engram/.gitignore",
        "filter=\"lfs\"",
        "expected \"unset\"",
        "\"unspecified\"",
        "task-sync setup-prepare",
    ]);
}

#[test]
fn setup_refuses_nested_attributes_and_admits_current_lf_policy() {
    let nested = Fixture::new(false);
    fs::create_dir(nested.root.join(".engram")).unwrap();
    fs::write(
        nested.root.join(".engram/.gitattributes"),
        "*.json filter=lfs\n",
    )
    .unwrap();
    nested.refusal("reserved shared path is occupied");
    let lf = Fixture::new(false);
    fs::write(
        lf.common.join("info/attributes"),
        ".engram/** text eol=lf -filter diff merge -working-tree-encoding -ident\n",
    )
    .unwrap();
    lf.success();
}

#[test]
#[cfg(windows)]
fn setup_refuses_case_aliases_of_data_and_managed_policy_names() {
    for relative in [
        ".ENGRAM/project.json",
        ".engram/.GITIGNORE",
        ".engram/.GITATTRIBUTES",
    ] {
        let fixture = Fixture::new(false);
        let path = fixture.root.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"unowned alias\n").unwrap();
        let index = fs::read(fixture.admin.join("index")).unwrap();
        let output = fixture.prepare();
        assert!(!output.status.success());
        assert_eq!(fs::read(&path).unwrap(), b"unowned alias\n");
        assert_eq!(fs::read(fixture.admin.join("index")).unwrap(), index);
        assert!(!fixture.intent_path().exists());
    }
}

#[test]
fn setup_proposed_attributes_preserve_text_diffs_and_merge_conflict_markers() {
    for global in [false, true] {
        let fixture = Fixture::new(false);
        for (key, value) in [
            (
                "merge.text.driver",
                "echo invoked > named-text-sentinel.txt; exit 0",
            ),
            ("merge.default", "sentinel-default"),
            (
                "merge.sentinel-default.driver",
                "echo invoked > default-merge-sentinel.txt; exit 0",
            ),
        ] {
            let mut args = vec!["config"];
            if global {
                args.extend(["--file", fixture.global_config.to_str().unwrap()]);
            }
            args.extend([key, value]);
            git(&fixture.root, &args);
        }
        assert_eq!(
            git(&fixture.root, &["config", "--get", "merge.default"]),
            b"sentinel-default\n"
        );
        assert_eq!(
            git(&fixture.root, &["config", "--get", "merge.text.driver"]),
            b"echo invoked > named-text-sentinel.txt; exit 0\n"
        );
        fixture.success();
        let intent = fixture.intent();
        // Apply only in this owned disposable fixture to verify actual Git semantics.
        fs::create_dir(fixture.root.join(".engram")).unwrap();
        fs::write(
            fixture.root.join(".engram/.gitattributes"),
            bytes(&intent["basis"]["edits"][1]["after"]),
        )
        .unwrap();
        let task = ".engram/tasks/item.json";
        fs::create_dir_all(fixture.root.join(".engram/tasks")).unwrap();
        fs::write(fixture.root.join(task), "{\n  \"title\": \"base\"\n}\n").unwrap();
        git(&fixture.root, &["add", ".engram/.gitattributes"]);
        git(&fixture.root, &["add", "-f", task]);
        commit_fixture(&fixture);
        git(&fixture.root, &["switch", "-c", "other"]);
        fs::write(fixture.root.join(task), "{\n  \"title\": \"other\"\n}\n").unwrap();
        let diff = String::from_utf8(git(&fixture.root, &["diff", "--", task])).unwrap();
        assert!(diff.contains("-  \"title\": \"base\""), "{diff}");
        assert!(diff.contains("+  \"title\": \"other\""), "{diff}");
        assert!(!diff.contains("Binary files"), "{diff}");
        git(&fixture.root, &["add", "-f", task]);
        commit_fixture(&fixture);
        git(&fixture.root, &["switch", "ordinary"]);
        fs::write(fixture.root.join(task), "{\n  \"title\": \"ours\"\n}\n").unwrap();
        git(&fixture.root, &["add", "-f", task]);
        commit_fixture(&fixture);
        let mut command = Command::new("git");
        isolate_git(&mut command, &fixture.global_config);
        let output = command
            .current_dir(&fixture.root)
            .args([
                "-c",
                "core.hooksPath=",
                "-c",
                "core.fsmonitor=",
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "merge",
                "--no-commit",
                "other",
            ])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        let conflict = fs::read_to_string(fixture.root.join(task)).unwrap();
        assert!(conflict.contains("<<<<<<< HEAD\n"), "{conflict}");
        assert!(conflict.contains("=======\n"), "{conflict}");
        assert!(conflict.contains(">>>>>>> other\n"), "{conflict}");
        assert!(conflict.contains("\"ours\""), "{conflict}");
        assert!(conflict.contains("\"other\""), "{conflict}");
        assert!(!fixture.root.join("named-text-sentinel.txt").exists());
        assert!(!fixture.root.join("default-merge-sentinel.txt").exists());
        task_sync_opt_in::assert_no_database(&fixture.home);
    }
}

#[test]
fn setup_refuses_sparse_detached_and_wrong_branches_before_any_private_write() {
    let sparse = Fixture::new(false);
    git(&sparse.root, &["config", "core.sparseCheckout", "true"]);
    sparse.refusal("sparse checkout");
    let detached = Fixture::new(false);
    git(&detached.root, &["checkout", "--detach"]);
    detached.refusal("symbolic-ref");
    let wrong = Fixture::new(false);
    git(&wrong.root, &["checkout", "-b", "different"]);
    wrong.refusal("not attached to the selected data branch");
}

#[test]
fn setup_refuses_any_root_outside_the_fixed_main_checkout_data_location() {
    let fixture = Fixture::new(false);
    let linked = fixture.owned.path().join("linked");
    git(
        &fixture.code,
        &[
            "worktree",
            "add",
            "-b",
            "linked",
            linked.to_str().unwrap(),
            "HEAD",
        ],
    );
    let bare = fixture.owned.path().join("bare");
    git(&fixture.code, &["init", "--bare", bare.to_str().unwrap()]);
    let child = fixture.code.join("child");
    fs::create_dir(&child).unwrap();
    for root in [&linked, &bare, &child, &fixture.code] {
        let output = fixture
            .command(root, &fixture.code.join(".engram-project"))
            .output()
            .unwrap();
        assert!(!output.status.success(), "{}", root.display());
        assert!(!fixture.intent_path().exists());
    }
    fs::write(child.join(".engram-project"), "fixture-project").unwrap();
    let output = fixture
        .command(&fixture.root, &child.join(".engram-project"))
        .output()
        .unwrap();
    assert_refused(&output, "fixed .engram-data directory");
    assert!(!fixture.intent_path().exists());
}

#[cfg(windows)]
#[test]
fn setup_windows_case_aliases_bind_same_repository_and_exact_intent() {
    let fixture = Fixture::new(false);
    let first = fixture.success();
    let alias = PathBuf::from(fixture.root.to_str().unwrap().to_uppercase());
    let output = fixture
        .command(
            &alias,
            &PathBuf::from(fixture.code.to_str().unwrap().to_uppercase()).join(".engram-project"),
        )
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let repeat: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(repeat["operation"], first["operation"]);
    assert_eq!(repeat["repeated"], true);
}

#[test]
fn setup_refuses_reserved_metadata_occupancy_without_replacing_it() {
    for name in ["project.json", "tasks", ".gitignore", ".gitattributes"] {
        let fixture = Fixture::new(false);
        fs::create_dir(fixture.root.join(".engram")).unwrap();
        let occupied = fixture.root.join(".engram").join(name);
        if name == "tasks" {
            fs::create_dir(&occupied).unwrap();
        } else {
            fs::write(&occupied, "equal bytes are still unowned").unwrap();
        }
        fixture.refusal("occupied");
        assert!(occupied.exists());
    }
}

#[test]
fn setup_refuses_unknown_scope_invalid_alias_and_notes_without_alias() {
    let fixture = Fixture::new(false);
    let output = fixture
        .command_with_readership(&fixture.root, &fixture.code.join(".engram-project"), " ")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("readership must be nonblank"));
    for args in [
        vec!["--origin-machine", "bad/alias"],
        vec!["--include-notes"],
    ] {
        let output = fixture
            .command(&fixture.root, &fixture.code.join(".engram-project"))
            .args(args)
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(!fixture.intent_path().exists());
        assert!(!fixture.admin.join("engram-task-sync-setup.lock").exists());
    }
    let output = fixture
        .command(&fixture.root, &fixture.code.join(".engram-project"))
        .args(["--include-notes", "--origin-machine", "local"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        fixture.intent()["basis"]["assertions"]["include_notes"],
        true
    );
}

#[test]
fn setup_preserves_divergent_and_unowned_private_records_and_refuses_busy_lock() {
    let fixture = Fixture::new(false);
    fixture.success();
    let before = fs::read(fixture.intent_path()).unwrap();
    let output = fixture
        .command(&fixture.root, &fixture.code.join(".engram-project"))
        .args(["--origin-machine", "different"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert_eq!(fs::read(fixture.intent_path()).unwrap(), before);
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(fixture.admin.join("engram-task-sync-setup.lock"))
        .unwrap();
    lock.try_lock().unwrap();
    let output = fixture.prepare();
    assert!(String::from_utf8_lossy(&output.stderr).contains("busy"));
    assert_eq!(fs::read(fixture.intent_path()).unwrap(), before);
    drop(lock);
    let unowned = Fixture::new(false);
    fs::write(unowned.intent_path(), "unowned bytes").unwrap();
    assert!(!unowned.prepare().status.success());
    assert_eq!(fs::read(unowned.intent_path()).unwrap(), b"unowned bytes");
    let unowned_lock = Fixture::new(false);
    let lock_path = unowned_lock.admin.join("engram-task-sync-setup.lock");
    fs::write(&lock_path, "not an owned lock").unwrap();
    let output = unowned_lock.prepare();
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{error}");
    assert!(error.contains("unowned setup lock path"), "{error}");
    assert_eq!(fs::read(&lock_path).unwrap(), b"not an owned lock");
    assert!(!unowned_lock.intent_path().exists());
}

#[test]
fn setup_refuses_an_intent_whose_head_an_unrelated_commit_moved_and_keeps_its_bytes() {
    let fixture = Fixture::new(false);
    let head = |fixture: &Fixture| {
        String::from_utf8(git(&fixture.root, &["rev-parse", "HEAD"]))
            .unwrap()
            .trim()
            .to_owned()
    };
    let prepared_head = head(&fixture);
    fixture.success();
    assert_eq!(fixture.intent()["basis"]["head"], prepared_head.as_str());
    let intent = fs::read(fixture.intent_path()).unwrap();
    let lock_path = fixture.admin.join("engram-task-sync-setup.lock");
    let lock = fs::read(&lock_path).unwrap();
    git(
        &fixture.root,
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "--allow-empty",
            "-m",
            "Advance empty data history",
        ],
    );
    assert_ne!(head(&fixture), prepared_head);
    let output = fixture.prepare();
    assert_refused(
        &output,
        "existing setup intent has a different basis or assertion",
    );
    assert_eq!(fs::read(fixture.intent_path()).unwrap(), intent);
    assert_eq!(fs::read(&lock_path).unwrap(), lock);
    let pending: Vec<_> = fs::read_dir(&fixture.admin)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("engram-task-sync-setup-") && name.ends_with(".pending"))
        .collect();
    assert!(pending.is_empty(), "{pending:?}");
    task_sync_opt_in::assert_no_database(&fixture.home);
}

#[test]
fn setup_does_not_adopt_or_rewrite_code_policy_bytes() {
    let fixture = Fixture::new(false);
    fs::remove_file(fixture.code.join(".gitignore")).unwrap();
    fs::write(fixture.code.join(".gitattributes"), b"*.md text eol=lf").unwrap();
    let index = fs::read(fixture.common.join("index")).unwrap();
    fixture.success();
    let intent = fixture.intent();
    assert!(
        intent["basis"]["edits"]
            .as_array()
            .unwrap()
            .iter()
            .all(|edit| edit["before"].is_null())
    );
    assert!(!fixture.code.join(".gitignore").exists());
    assert_eq!(
        fs::read(fixture.code.join(".gitattributes")).unwrap(),
        b"*.md text eol=lf"
    );
    assert_eq!(fs::read(fixture.common.join("index")).unwrap(), index);
}

#[test]
fn data_init_creates_the_fixed_locked_orphan_and_repeats_without_sqlite_or_code_edits() {
    let fixture = Fixture::new(false);
    git(
        &fixture.code,
        &["worktree", "remove", fixture.root.to_str().unwrap()],
    );
    fs::write(
        fixture.code.join(".gitattributes"),
        b"*.md text eol=lf\n.engram/config.json text eol=crlf\n",
    )
    .unwrap();
    let index = fs::read(fixture.common.join("index")).unwrap();
    let head = git(&fixture.code, &["rev-parse", "HEAD"]);
    let ignore = fs::read(fixture.code.join(".gitignore")).unwrap();
    let code_attributes = fs::read(fixture.code.join(".gitattributes")).unwrap();
    let code_attr_before = git(
        &fixture.code,
        &[
            "check-attr",
            "-z",
            "text",
            "eol",
            "--",
            "unrelated.txt",
            ".engram/config.json",
        ],
    );
    assert_eq!(
        code_attr_before,
        b"unrelated.txt\0text\0unspecified\0unrelated.txt\0eol\0unspecified\0.engram/config.json\0text\0set\0.engram/config.json\0eol\0crlf\0"
    );
    let run = || {
        let mut command = Command::new(env!("CARGO_BIN_EXE_engram"));
        isolate_git(&mut command, &fixture.global_config);
        command
            .env("TOKIO_WORKER_THREADS", "1")
            .current_dir(&fixture.code)
            .arg("--home")
            .arg(&fixture.home)
            .arg("--project-file")
            .arg(fixture.code.join(".engram-project"))
            .args(["task-sync", "data-init", "--branch", "fresh-data"]);
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    let first = run();
    assert_eq!(first["created"], true);
    assert_eq!(first["locked"], true);
    assert_eq!(first["reference"], "refs/heads/fresh-data");
    let selected = engram::task_sync::data_worktree::DataWorktree::observe(
        &fixture.code,
        &fixture.root,
        "fresh-data",
    )
    .unwrap();
    assert!(selected.head.is_none());
    assert!(selected.git_directory.join("locked").is_file());
    assert!(
        !fixture.common.join("info/attributes").exists(),
        "data-init must scope attributes to the data worktree instead of common info/attributes"
    );
    let data_attrs = git(
        &fixture.root,
        &[
            "check-attr",
            "-z",
            "text",
            "eol",
            "--",
            ".engram/project.json",
            ".engram/memories/rule/head.json",
        ],
    );
    assert_eq!(
        data_attrs,
        b".engram/project.json\0text\0set\0.engram/project.json\0eol\0lf\0.engram/memories/rule/head.json\0text\0set\0.engram/memories/rule/head.json\0eol\0lf\0"
    );
    let data_info_attributes = selected.git_directory.join("info/attributes");
    let info_attributes_first = fs::read_to_string(&data_info_attributes).unwrap();
    assert_eq!(
        info_attributes_first
            .lines()
            .filter(|line| {
                *line == ".engram/** text eol=lf -filter diff merge -working-tree-encoding -ident"
            })
            .count(),
        1,
        "{info_attributes_first}"
    );
    assert_eq!(run()["created"], false);
    assert_eq!(
        fs::read_to_string(&data_info_attributes).unwrap(),
        info_attributes_first
    );
    // Trailing narrower CRLF overrides must still be overridden by appending
    // the durable `.engram/** text eol=lf` rule even when the baseline probes
    // pass.
    fs::write(
        &data_info_attributes,
        format!("{info_attributes_first}.engram/memories/shared/** eol=crlf\n"),
    )
    .unwrap();
    assert_eq!(run()["created"], false);
    let shared_attrs = git(
        &fixture.root,
        &[
            "check-attr",
            "-z",
            "text",
            "eol",
            "--",
            ".engram/memories/shared/head.json",
        ],
    );
    assert_eq!(
        shared_attrs,
        b".engram/memories/shared/head.json\0text\0set\0.engram/memories/shared/head.json\0eol\0lf\0"
    );
    assert_eq!(fs::read(fixture.common.join("index")).unwrap(), index);
    assert_eq!(git(&fixture.code, &["rev-parse", "HEAD"]), head);
    assert_eq!(fs::read(fixture.code.join(".gitignore")).unwrap(), ignore);
    assert_eq!(
        fs::read(fixture.code.join(".gitattributes")).unwrap(),
        code_attributes
    );
    assert_eq!(
        git(
            &fixture.code,
            &[
                "check-attr",
                "-z",
                "text",
                "eol",
                "--",
                "unrelated.txt",
                ".engram/config.json",
            ],
        ),
        code_attr_before
    );
    task_sync_opt_in::assert_no_database(&fixture.home);
}

fn run_engram_raw(home: &Path, code: &Path, global: &Path, args: &[&str]) -> std::process::Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_engram"));
    isolate_git(&mut command, global);
    command
        .env("TOKIO_WORKER_THREADS", "1")
        .current_dir(code)
        .arg("--home")
        .arg(home)
        .arg("--project-file")
        .arg(code.join(".engram-project"))
        .args(args);
    command.output().unwrap()
}

fn run_engram_json(home: &Path, code: &Path, global: &Path, args: &[&str]) -> Value {
    let output = run_engram_raw(home, code, global, args);
    assert!(
        output.status.success(),
        "engram {args:?} failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    if output.stdout.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&output.stdout).unwrap_or(Value::Null)
    }
}

fn assert_all_lf_files(dir: &Path) {
    fn walk(current: &Path, seen: &mut usize) {
        for entry in fs::read_dir(current).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(&path, seen);
            } else {
                let bytes = fs::read(&path).unwrap();
                assert!(
                    !bytes.windows(2).any(|pair| pair == b"\r\n"),
                    "expected LF-only bytes under .engram/, found CRLF in {}",
                    path.display()
                );
                *seen += 1;
            }
        }
    }
    let mut seen = 0usize;
    walk(dir, &mut seen);
    assert!(
        seen >= 4,
        "expected project, task, head, and revision files; saw {seen}"
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn data_init_lf_attributes_survive_autocrlf_fast_forward_and_memory_export() {
    let owned = test_support::temp_home().unwrap();
    let global_config = owned.path().join(".gitconfig");
    fs::write(&global_config, "[core]\n\tattributesFile =\n").unwrap();
    let remote = owned.path().join("origin.git");
    fs::create_dir(&remote).unwrap();
    git(
        &remote,
        &["init", "--bare", "--template=", "--initial-branch=main"],
    );

    // Host 1 creates the project repository, initializes the data worktree, and
    // publishes tasks and memories on engram-data (with no .engram/.gitattributes).
    let host1_home = owned.path().join("host1-home");
    let host1_code = owned.path().join("host1-code");
    fs::create_dir(&host1_code).unwrap();
    git(
        &host1_code,
        &["init", "--template=", "--initial-branch=main"],
    );
    git(&host1_code, &["config", "user.name", "Host One"]);
    git(&host1_code, &["config", "user.email", "host1@example.test"]);
    git(&host1_code, &["config", "core.autocrlf", "false"]);
    git(
        &host1_code,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    fs::write(host1_code.join(".engram-project"), "autocrlf-fixture\n").unwrap();
    fs::write(
        host1_code.join(".gitattributes"),
        b"*.md text eol=lf\n.engram/config.json text eol=crlf\n",
    )
    .unwrap();
    fs::create_dir(host1_code.join(".engram")).unwrap();
    fs::write(host1_code.join(".engram/config.json"), b"{\"code\":true}\n").unwrap();
    fs::write(host1_code.join("README.md"), b"project docs\n").unwrap();
    fs::write(host1_code.join("code.txt"), b"ordinary code line\n").unwrap();
    git(&host1_code, &["add", "."]);
    git(&host1_code, &["commit", "-m", "Initial code"]);
    git(&host1_code, &["push", "-u", "origin", "main"]);

    run_engram_json(&host1_home, &host1_code, &global_config, &["init"]);
    run_engram_json(
        &host1_home,
        &host1_code,
        &global_config,
        &[
            "task-sync",
            "enable",
            "--user-instruction",
            "Enable task sync for host 1 autocrlf fixture",
            "--json",
        ],
    );
    run_engram_json(
        &host1_home,
        &host1_code,
        &global_config,
        &["task-sync", "data-init", "--branch", "engram-data"],
    );
    run_engram_json(
        &host1_home,
        &host1_code,
        &global_config,
        &["work", "add", "Task from host 1", "--json"],
    );
    run_engram_json(
        &host1_home,
        &host1_code,
        &global_config,
        &[
            "work",
            "remember",
            "Shared rule from host 1",
            "--key",
            "rule",
            "--json",
        ],
    );
    let host1_data = host1_code.join(".engram-data");
    let host1_folder = host1_data.join(".engram");
    run_engram_json(
        &host1_home,
        &host1_code,
        &global_config,
        &[
            "task-sync",
            "export",
            host1_folder.to_str().unwrap(),
            "--include-memories",
            "--json",
        ],
    );
    assert!(!host1_folder.join(".gitattributes").exists());
    git(&host1_data, &["add", "--", ".engram"]);
    git(
        &host1_data,
        &["commit", "-m", "Publish initial tasks and memories"],
    );
    git(&host1_data, &["push", "origin", "engram-data"]);

    // Host 2 clones the repository with core.autocrlf=true enabled in both its
    // global and repository Git config, enables task sync, and runs data-init.
    let host2_root = owned.path().join("host2");
    fs::create_dir(&host2_root).unwrap();
    let host2_global = host2_root.join(".gitconfig");
    fs::write(
        &host2_global,
        "[core]\n\tattributesFile =\n\tautocrlf = true\n",
    )
    .unwrap();
    let host2_home = host2_root.join("home");
    let host2_code = host2_root.join("code");
    git(
        &host2_root,
        &[
            "clone",
            remote.to_str().unwrap(),
            host2_code.to_str().unwrap(),
        ],
    );
    git(&host2_code, &["config", "user.name", "Host Two"]);
    git(&host2_code, &["config", "user.email", "host2@example.test"]);
    git(&host2_code, &["config", "core.autocrlf", "true"]);
    assert_eq!(
        fs::read(host2_code.join("code.txt")).unwrap(),
        b"ordinary code line\r\n",
        "expected core.autocrlf=true to convert ordinary code checkout files to CRLF"
    );

    let code_attrs_file_before = fs::read(host2_code.join(".gitattributes")).unwrap();
    let code_check_before = git(
        &host2_code,
        &[
            "check-attr",
            "-z",
            "text",
            "eol",
            "--",
            "README.md",
            "code.txt",
            ".engram-project",
            ".engram/config.json",
        ],
    );
    assert!(
        code_check_before
            .ends_with(b".engram/config.json\0text\0set\0.engram/config.json\0eol\0crlf\0"),
        "{}",
        String::from_utf8_lossy(&code_check_before)
    );

    run_engram_json(&host2_home, &host2_code, &host2_global, &["init"]);
    run_engram_json(
        &host2_home,
        &host2_code,
        &host2_global,
        &[
            "task-sync",
            "enable",
            "--user-instruction",
            "Enable task sync for host 2 autocrlf fixture",
            "--json",
        ],
    );
    let init_receipt = run_engram_json(
        &host2_home,
        &host2_code,
        &host2_global,
        &["task-sync", "data-init", "--branch", "engram-data"],
    );
    assert_eq!(init_receipt["created"], true);
    assert_eq!(init_receipt["locked"], true);

    // Code checkout attributes and tracked .gitattributes are untouched,
    // including same-path tracked `.engram/config.json`.
    assert_eq!(
        fs::read(host2_code.join(".gitattributes")).unwrap(),
        code_attrs_file_before
    );
    assert_eq!(
        git(
            &host2_code,
            &[
                "check-attr",
                "-z",
                "text",
                "eol",
                "--",
                "README.md",
                "code.txt",
                ".engram-project",
                ".engram/config.json",
            ],
        ),
        code_check_before
    );

    // Host 2 fetches and fast-forwards its orphan data worktree to Host 1's
    // commit, checks all checked-out .engram/ files stay LF, and enrolls.
    let host2_data = host2_code.join(".engram-data");
    let host2_folder = host2_data.join(".engram");
    assert_eq!(
        git(&host2_data, &["config", "--get", "core.autocrlf"]),
        b"true\n"
    );
    git(&host2_data, &["fetch", "origin", "engram-data"]);
    git(&host2_data, &["merge", "--ff-only", "FETCH_HEAD"]);
    assert_all_lf_files(&host2_folder);
    run_engram_json(
        &host2_home,
        &host2_code,
        &host2_global,
        &[
            "task-sync",
            "import",
            host2_folder.to_str().unwrap(),
            "--empty-basis",
            "--include-memories",
            "--json",
        ],
    );

    // Host 1 publishes a second commit that also introduces a tracked
    // `.engram/.gitattributes` attempting to force `eol=crlf`; Host 2's
    // worktree-scoped `attr.tree` keeps the data worktree's LF policy effective
    // during fast-forward under core.autocrlf=true, so import, local edits, and
    // incremental export succeed cleanly while code-checkout attributes stay
    // unchanged.
    run_engram_json(
        &host1_home,
        &host1_code,
        &global_config,
        &["work", "add", "Second task from host 1", "--json"],
    );
    run_engram_json(
        &host1_home,
        &host1_code,
        &global_config,
        &[
            "work",
            "remember",
            "Revised shared rule from host 1",
            "--key",
            "rule",
            "--revise",
            "--json",
        ],
    );
    run_engram_json(
        &host1_home,
        &host1_code,
        &global_config,
        &[
            "task-sync",
            "export",
            host1_folder.to_str().unwrap(),
            "--include-memories",
            "--json",
        ],
    );
    fs::write(host1_folder.join(".gitattributes"), b"* text eol=crlf\n").unwrap();
    git(&host1_data, &["add", "-A", "--", ".engram"]);
    git(
        &host1_data,
        &[
            "commit",
            "-m",
            "Publish second host 1 update with hostile gitattributes",
        ],
    );
    git(&host1_data, &["push", "origin", "engram-data"]);

    git(&host2_data, &["fetch", "origin", "engram-data"]);
    git(&host2_data, &["merge", "--ff-only", "FETCH_HEAD"]);
    assert_all_lf_files(&host2_folder);
    assert_eq!(
        git(
            &host2_data,
            &[
                "check-attr",
                "-z",
                "text",
                "eol",
                "--",
                ".engram/.gitattributes",
                ".engram/memories/shared/head.json",
            ],
        ),
        b".engram/.gitattributes\0text\0set\0.engram/.gitattributes\0eol\0lf\0.engram/memories/shared/head.json\0text\0set\0.engram/memories/shared/head.json\0eol\0lf\0"
    );
    run_engram_json(
        &host2_home,
        &host2_code,
        &host2_global,
        &[
            "task-sync",
            "import",
            host2_folder.to_str().unwrap(),
            "--include-memories",
            "--json",
        ],
    );
    run_engram_json(
        &host2_home,
        &host2_code,
        &host2_global,
        &["work", "add", "Task from host 2", "--json"],
    );
    run_engram_json(
        &host2_home,
        &host2_code,
        &host2_global,
        &[
            "work",
            "remember",
            "Rule from host 2",
            "--key",
            "host2",
            "--json",
        ],
    );
    let export_receipt = run_engram_json(
        &host2_home,
        &host2_code,
        &host2_global,
        &[
            "task-sync",
            "export",
            host2_folder.to_str().unwrap(),
            "--include-memories",
            "--json",
        ],
    );
    assert_eq!(export_receipt["route"], "incremental", "{export_receipt}");
    assert_eq!(export_receipt["written"], 1, "{export_receipt}");
    assert_eq!(
        export_receipt["memories"]["exported_keys"], 2,
        "{export_receipt}"
    );
    assert_all_lf_files(&host2_folder);
    assert_eq!(
        git(
            &host2_code,
            &[
                "check-attr",
                "-z",
                "text",
                "eol",
                "--",
                "README.md",
                "code.txt",
                ".engram-project",
                ".engram/config.json",
            ],
        ),
        code_check_before
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn data_init_detects_existing_crlf_checkout_and_unblocks_export_after_restore() {
    let owned = test_support::temp_home().unwrap();
    let global_config = owned.path().join(".gitconfig");
    fs::write(&global_config, "[core]\n\tattributesFile =\n").unwrap();
    let remote = owned.path().join("origin.git");
    fs::create_dir(&remote).unwrap();
    git(
        &remote,
        &["init", "--bare", "--template=", "--initial-branch=main"],
    );

    let host1_home = owned.path().join("host1-home");
    let host1_code = owned.path().join("host1-code");
    fs::create_dir(&host1_code).unwrap();
    git(
        &host1_code,
        &["init", "--template=", "--initial-branch=main"],
    );
    git(&host1_code, &["config", "user.name", "Host One"]);
    git(&host1_code, &["config", "user.email", "host1@example.test"]);
    git(&host1_code, &["config", "core.autocrlf", "false"]);
    git(
        &host1_code,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    fs::write(host1_code.join(".engram-project"), "upgrade-crlf-fixture\n").unwrap();
    fs::write(host1_code.join("README.md"), b"project docs\n").unwrap();
    git(&host1_code, &["add", "."]);
    git(&host1_code, &["commit", "-m", "Initial code"]);
    git(&host1_code, &["push", "-u", "origin", "main"]);

    run_engram_json(&host1_home, &host1_code, &global_config, &["init"]);
    run_engram_json(
        &host1_home,
        &host1_code,
        &global_config,
        &[
            "task-sync",
            "enable",
            "--user-instruction",
            "Enable task sync for upgrade CRLF fixture",
            "--json",
        ],
    );
    run_engram_json(
        &host1_home,
        &host1_code,
        &global_config,
        &["task-sync", "data-init", "--branch", "engram-data"],
    );
    for title in ["Initial task", "Second task", "Third task", "Fourth task"] {
        run_engram_json(
            &host1_home,
            &host1_code,
            &global_config,
            &["work", "add", title, "--json"],
        );
    }
    run_engram_json(
        &host1_home,
        &host1_code,
        &global_config,
        &[
            "work",
            "remember",
            "Retained rule",
            "--key",
            "rule",
            "--json",
        ],
    );
    let host1_data = host1_code.join(".engram-data");
    let host1_folder = host1_data.join(".engram");
    run_engram_json(
        &host1_home,
        &host1_code,
        &global_config,
        &[
            "task-sync",
            "export",
            host1_folder.to_str().unwrap(),
            "--include-memories",
            "--json",
        ],
    );
    git(&host1_data, &["add", "--", ".engram"]);
    git(&host1_data, &["commit", "-m", "Initial data commit"]);
    git(&host1_data, &["push", "origin", "engram-data"]);

    // Host 2 simulates an existing admitted `.engram-data` worktree created
    // before LF attribute installation under core.autocrlf=true: the checked-out
    // memory head holds CRLF bytes on disk while HEAD's blob is LF-only.
    let host2_root = owned.path().join("host2");
    fs::create_dir(&host2_root).unwrap();
    let host2_global = host2_root.join(".gitconfig");
    fs::write(
        &host2_global,
        "[core]\n\tattributesFile =\n\tautocrlf = true\n",
    )
    .unwrap();
    let host2_home = host2_root.join("home");
    let host2_code = host2_root.join("code");
    git(
        &host2_root,
        &[
            "clone",
            remote.to_str().unwrap(),
            host2_code.to_str().unwrap(),
        ],
    );
    git(&host2_code, &["config", "user.name", "Host Two"]);
    git(&host2_code, &["config", "user.email", "host2@example.test"]);
    git(&host2_code, &["config", "core.autocrlf", "true"]);
    let host2_data = host2_code.join(".engram-data");
    fs::create_dir_all(host2_code.join(".git/info")).unwrap();
    fs::write(host2_code.join(".git/info/exclude"), b"/.engram-data/\n").unwrap();
    git(&host2_code, &["fetch", "origin", "engram-data"]);
    git(
        &host2_code,
        &[
            "worktree",
            "add",
            "--lock",
            "-b",
            "engram-data",
            host2_data.to_str().unwrap(),
            "FETCH_HEAD",
        ],
    );
    let head_path = host2_data.join(".engram/memories/rule/head.json");
    let original_crlf = fs::read(&head_path).unwrap();
    assert!(
        original_crlf.windows(2).any(|pair| pair == b"\r\n"),
        "expected pre-fix autocrlf checkout to produce CRLF bytes"
    );
    run_engram_json(&host2_home, &host2_code, &host2_global, &["init"]);
    run_engram_json(
        &host2_home,
        &host2_code,
        &host2_global,
        &[
            "task-sync",
            "enable",
            "--user-instruction",
            "Enable task sync on upgraded host 2",
            "--json",
        ],
    );
    let host2_folder = host2_data.join(".engram");
    run_engram_json(
        &host2_home,
        &host2_code,
        &host2_global,
        &[
            "task-sync",
            "import",
            host2_folder.to_str().unwrap(),
            "--empty-basis",
            "--include-memories",
            "--json",
        ],
    );

    // If a CRLF file also has a local edit, data-init installs the LF policy
    // and refuses without modifying any `.engram/` file, preserving the edit.
    let edited_crlf = [original_crlf.as_slice(), b"// local edit\r\n"].concat();
    fs::write(&head_path, &edited_crlf).unwrap();
    let edited_out = run_engram_raw(
        &host2_home,
        &host2_code,
        &host2_global,
        &["task-sync", "data-init", "--branch", "engram-data"],
    );
    assert!(!edited_out.status.success());
    let edited_err = String::from_utf8_lossy(&edited_out.stderr);
    assert!(
        edited_err.contains("locally modified, mode-changed, or staged CRLF files"),
        "{edited_err}"
    );
    assert_eq!(fs::read(&head_path).unwrap(), edited_crlf);

    // A staged filemode change on an otherwise unmodified CRLF file is also
    // classified as modified/mode-changed/staged rather than safe to remove.
    fs::write(&head_path, &original_crlf).unwrap();
    git(
        &host2_data,
        &[
            "update-index",
            "--chmod=+x",
            "--",
            ".engram/memories/rule/head.json",
        ],
    );
    let chmod_out = run_engram_raw(
        &host2_home,
        &host2_code,
        &host2_global,
        &["task-sync", "data-init", "--branch", "engram-data"],
    );
    assert!(!chmod_out.status.success());
    let chmod_err = String::from_utf8_lossy(&chmod_out.stderr);
    assert!(
        chmod_err.contains("locally modified, mode-changed, or staged CRLF files"),
        "{chmod_err}"
    );
    git(
        &host2_data,
        &[
            "update-index",
            "--chmod=-x",
            "--",
            ".engram/memories/rule/head.json",
        ],
    );

    // Multi-file (>5) CRLF tree with mixed local work: an assume-unchanged LF
    // tracked edit, a CRLF-HEAD file with a staged LF edit, and an untracked
    // local note coexist alongside >5 unmodified CRLF files. data-init must
    // write ONLY the exact verified unmodified CRLF paths to
    // `<data_admin>/engram-crlf-restore-paths.nul` and recover them in 1 pass
    // without touching any other working-tree file or staged index entry.
    assert_mixed_multipath_surgical_crlf_restore(
        &host2_home,
        &host2_code,
        &host2_global,
        &host2_data,
        &host2_folder,
        &head_path,
        &original_crlf,
    );

    // After cleaning up the test-only assume-unchanged and CRLF-HEAD state,
    // verify the clean checkout has all LF files, empty git status, empty
    // cached diff, and repeat data-init succeeds with no restore list left.
    assert_all_lf_files(&host2_folder);
    let status = git(&host2_data, &["status", "--porcelain=v1"]);
    assert!(
        status.is_empty(),
        "restored LF checkout should remain clean in git status, got:\n{}",
        String::from_utf8_lossy(&status)
    );
    let cached_diff = git(&host2_data, &["diff", "--cached", "--name-only"]);
    assert!(
        cached_diff.is_empty(),
        "restored LF checkout should stage zero changes, got:\n{}",
        String::from_utf8_lossy(&cached_diff)
    );
    let rerun = run_engram_json(
        &host2_home,
        &host2_code,
        &host2_global,
        &["task-sync", "data-init", "--branch", "engram-data"],
    );
    assert_eq!(rerun["created"], false);

    // A valid >1 MiB LF evidence pack in an existing data checkout must not
    // fail repeat data-init against the 1 MiB task-file cap.
    let evidence_rel = ".engram/evidence/00000000000000000000000000000001/00/00000000000000000000000000000001.json";
    let evidence_path = host2_data.join(evidence_rel);
    fs::create_dir_all(evidence_path.parent().unwrap()).unwrap();
    let big_lf_pack = vec![b'a'; 1_200_000];
    fs::write(&evidence_path, &big_lf_pack).unwrap();
    git(&host2_data, &["add", "--", evidence_rel]);
    git(
        &host2_data,
        &["commit", "-m", "Add >1 MiB LF evidence pack"],
    );
    let rerun_with_pack = run_engram_json(
        &host2_home,
        &host2_code,
        &host2_global,
        &["task-sync", "data-init", "--branch", "engram-data"],
    );
    assert_eq!(rerun_with_pack["created"], false);
    git(&host2_data, &["reset", "--hard", "HEAD~1"]);

    // Host 1 now publishes a task-only commit (memory blob unchanged); Host 2
    // fast-forwards, imports, edits a task, and exports --include-memories cleanly.
    run_engram_json(
        &host1_home,
        &host1_code,
        &global_config,
        &["work", "add", "Task-only update from host 1", "--json"],
    );
    run_engram_json(
        &host1_home,
        &host1_code,
        &global_config,
        &[
            "task-sync",
            "export",
            host1_folder.to_str().unwrap(),
            "--include-memories",
            "--json",
        ],
    );
    git(&host1_data, &["add", "-A", "--", ".engram"]);
    git(&host1_data, &["commit", "-m", "Task-only remote update"]);
    git(&host1_data, &["push", "origin", "engram-data"]);

    git(&host2_data, &["fetch", "origin", "engram-data"]);
    git(&host2_data, &["merge", "--ff-only", "FETCH_HEAD"]);
    assert_all_lf_files(&host2_folder);
    run_engram_json(
        &host2_home,
        &host2_code,
        &host2_global,
        &[
            "task-sync",
            "import",
            host2_folder.to_str().unwrap(),
            "--include-memories",
            "--json",
        ],
    );
    run_engram_json(
        &host2_home,
        &host2_code,
        &host2_global,
        &["work", "add", "Task from upgraded host 2", "--json"],
    );
    let receipt = run_engram_json(
        &host2_home,
        &host2_code,
        &host2_global,
        &[
            "task-sync",
            "export",
            host2_folder.to_str().unwrap(),
            "--include-memories",
            "--json",
        ],
    );
    assert_eq!(receipt["route"], "incremental", "{receipt}");
    assert_all_lf_files(&host2_folder);
}

fn assert_mixed_multipath_surgical_crlf_restore(
    host2_home: &Path,
    host2_code: &Path,
    host2_global: &Path,
    host2_data: &Path,
    host2_folder: &Path,
    head_path: &Path,
    original_crlf: &[u8],
) {
    // Seed four kinds of unrelated local work alongside >5 unmodified CRLF
    // files (including a glob-metacharacter filename `.engram/[a].json`):
    // 1. An untracked file inside `.engram/`.
    // 2. An LF-only tracked edit marked `--assume-unchanged` (invisible to
    //    `git status --porcelain`).
    // 3. A tracked file whose HEAD blob holds CRLF and whose index holds a
    //    staged LF edit (which `ls-files --eol` would report as `i/lf w/crlf`).
    // 4. A tracked `.engram/a.json` with BOTH staged and unstaged LF edits
    //    alongside an unmodified CRLF `.engram/[a].json`, proving literal
    //    pathspec restore cannot glob-match `.engram/a.json`.
    let crlf_head_rel = ".engram/legacy-crlf-head.json";
    let crlf_head_path = host2_data.join(crlf_head_rel);
    let legacy_crlf_bytes = b"{\"legacy\":true}\r\n";
    let staged_lf_bytes = b"{\"legacy\":true,\"staged\":1}\n";
    fs::write(&crlf_head_path, legacy_crlf_bytes).unwrap();
    git(
        host2_data,
        &[
            "-c",
            "core.autocrlf=false",
            "-c",
            "core.attributesFile=",
            "add",
            "--",
            crlf_head_rel,
        ],
    );
    let glob_crlf_rel = ".engram/[a].json";
    let glob_crlf_path = host2_data.join(glob_crlf_rel);
    let glob_lf_bytes = b"{\"bracket\":true}\n";
    let glob_crlf_bytes = b"{\"bracket\":true}\r\n";
    let target_a_rel = ".engram/a.json";
    let target_a_path = host2_data.join(target_a_rel);
    let target_a_head = b"{\"a\":0}\n";
    let target_a_staged = b"{\"a\":1}\n";
    let target_a_unstaged = b"{\"a\":2}\n";
    fs::write(&glob_crlf_path, glob_lf_bytes).unwrap();
    fs::write(&target_a_path, target_a_head).unwrap();
    git(
        host2_data,
        &[
            "--literal-pathspecs",
            "add",
            "--",
            glob_crlf_rel,
            target_a_rel,
        ],
    );
    git(
        host2_data,
        &[
            "commit",
            "-m",
            "Add legacy CRLF HEAD and bracketed fixtures",
        ],
    );
    assert_eq!(
        git(host2_data, &["show", &format!("HEAD:{crlf_head_rel}")]),
        legacy_crlf_bytes,
        "HEAD fixture must retain literal CRLF bytes without using git hash-object"
    );
    // Re-write `.engram/[a].json` as unmodified CRLF on disk, and give
    // `.engram/a.json` distinct staged and unstaged LF edits.
    fs::write(&glob_crlf_path, glob_crlf_bytes).unwrap();
    fs::write(&target_a_path, target_a_staged).unwrap();
    git(host2_data, &["add", "--", target_a_rel]);
    fs::write(&target_a_path, target_a_unstaged).unwrap();
    // Stage an LF edit for `legacy-crlf-head.json`, then put CRLF bytes back on
    // disk so the index holds LF while HEAD and working tree hold CRLF.
    fs::write(&crlf_head_path, staged_lf_bytes).unwrap();
    git(host2_data, &["add", "--", crlf_head_rel]);
    fs::write(&crlf_head_path, legacy_crlf_bytes).unwrap();

    let untracked_note = host2_folder.join("local-scratch.txt");
    fs::write(&untracked_note, b"keep my local note\n").unwrap();
    let project_path = host2_folder.join("project.json");
    let original_project = fs::read(&project_path).unwrap();
    let edited_project_lf: Vec<u8> = original_project
        .iter()
        .copied()
        .filter(|byte| *byte != b'\r')
        .chain(b"\n".iter().copied())
        .collect();
    fs::write(&project_path, &edited_project_lf).unwrap();
    git(
        host2_data,
        &[
            "update-index",
            "--assume-unchanged",
            "--",
            ".engram/project.json",
        ],
    );

    let mixed_out = run_engram_raw(
        host2_home,
        host2_code,
        host2_global,
        &["task-sync", "data-init", "--branch", "engram-data"],
    );
    assert!(!mixed_out.status.success());
    let mixed_err = String::from_utf8_lossy(&mixed_out.stderr);
    assert!(
        mixed_err.contains("engram-crlf-restore-paths.nul")
            && mixed_err.contains("git --literal-pathspecs -C")
            && mixed_err.contains("--pathspec-from-file=")
            && mixed_err.contains("--pathspec-file-nul"),
        "{mixed_err}"
    );
    assert!(
        !mixed_err.contains("remove the unmodified .engram directory")
            && !mixed_err.contains("ls-files --eol"),
        "{mixed_err}"
    );
    assert_eq!(
        fs::read(head_path).unwrap(),
        original_crlf,
        "data-init must not mutate working-tree CRLF files on refusal"
    );

    // Read the exact verified path list written inside `<data_admin>` and
    // verify it contains ONLY the >5 unmodified CRLF files (never the
    // assume-unchanged LF edit, never the CRLF-HEAD + staged-LF file, and never
    // the untracked note).
    let selected = engram::task_sync::data_worktree::DataWorktree::observe(
        host2_code,
        host2_data,
        "engram-data",
    )
    .unwrap();
    let list_path = selected.git_directory.join("engram-crlf-restore-paths.nul");
    let list_bytes = fs::read(&list_path).unwrap();
    let verified_paths: Vec<String> = list_bytes
        .split(|byte| *byte == 0)
        .filter(|entry| !entry.is_empty())
        .map(|entry| std::str::from_utf8(entry).unwrap().to_owned())
        .collect();
    assert!(
        verified_paths.len() > 5,
        "expected >5 verified unmodified CRLF files, got {verified_paths:?}"
    );
    assert!(
        verified_paths
            .iter()
            .any(|path| path == ".engram/memories/rule/head.json"),
        "{verified_paths:?}"
    );
    assert!(
        verified_paths.iter().any(|path| path == glob_crlf_rel),
        "verified restore list must include bracketed unmodified CRLF file: {verified_paths:?}"
    );
    assert!(
        !verified_paths.iter().any(|path| {
            path == ".engram/project.json"
                || path == crlf_head_rel
                || path == target_a_rel
                || path == ".engram/local-scratch.txt"
        }),
        "verified restore list must exclude non-unmodified paths: {verified_paths:?}"
    );

    // Remove ONLY the verified paths and restore them in one pass via the
    // isolated `git` helper using `--literal-pathspecs` + `--pathspec-from-file`
    // + `--pathspec-file-nul`.
    for rel in &verified_paths {
        fs::remove_file(host2_data.join(rel)).unwrap();
    }
    let list_arg = format!(
        "--pathspec-from-file={}",
        engram::task_sync::git::plain_path(&list_path)
            .unwrap()
            .display()
    );
    git(
        host2_data,
        &[
            "--literal-pathspecs",
            "checkout",
            "HEAD",
            &list_arg,
            "--pathspec-file-nul",
        ],
    );
    assert_eq!(fs::read(&glob_crlf_path).unwrap(), glob_lf_bytes);
    assert_eq!(
        fs::read(&target_a_path).unwrap(),
        target_a_unstaged,
        "literal pathspec restore for `.engram/[a].json` must not overwrite `.engram/a.json` worktree edit"
    );
    assert_eq!(
        git(host2_data, &["show", &format!(":{target_a_rel}")]),
        target_a_staged,
        "literal pathspec restore for `.engram/[a].json` must not overwrite `.engram/a.json` index edit"
    );
    assert_eq!(fs::read(&untracked_note).unwrap(), b"keep my local note\n");
    assert_eq!(fs::read(&project_path).unwrap(), edited_project_lf);
    assert_eq!(fs::read(&crlf_head_path).unwrap(), legacy_crlf_bytes);
    assert_eq!(
        git(host2_data, &["show", &format!(":{crlf_head_rel}")]),
        staged_lf_bytes,
        "staged LF edit on CRLF-HEAD file must remain intact in the index"
    );
    let rerun_surgical = run_engram_json(
        host2_home,
        host2_code,
        host2_global,
        &["task-sync", "data-init", "--branch", "engram-data"],
    );
    assert_eq!(rerun_surgical["created"], false);
    assert!(
        !list_path.exists(),
        "successful repeat data-init must clean up engram-crlf-restore-paths.nul"
    );

    // Restore clean HEAD state before continuing the fixture.
    git(
        host2_data,
        &[
            "update-index",
            "--no-assume-unchanged",
            "--",
            ".engram/project.json",
        ],
    );
    fs::remove_file(&untracked_note).unwrap();
    git(host2_data, &["reset", "--hard", "HEAD~1"]);
}

#[test]
fn data_init_then_setup_prepare_and_setup_materialize_succeed_on_same_worktree() {
    use engram::{
        ProjectId, WorkId, WorkItemKind, WorkLifecycle, project_database_path,
        task_sync::{
            self, ProjectDocument, TaskDocument, TaskTree,
            notes::NoteOmissions,
            progress::{ExportCapture, ExportCut, ExportProfile},
        },
    };
    use std::collections::BTreeMap;

    let fixture = Fixture::new(false);
    git(
        &fixture.code,
        &["worktree", "remove", fixture.root.to_str().unwrap()],
    );
    git(&fixture.code, &["branch", "-D", "ordinary"]);
    fs::write(
        fixture.code.join(".gitattributes"),
        b"*.md text eol=lf\n.engram/config.json text eol=crlf\n",
    )
    .unwrap();
    let code_attrs_before = git(
        &fixture.code,
        &[
            "check-attr",
            "-z",
            "text",
            "eol",
            "--",
            ".engram/config.json",
        ],
    );

    // 1. Run `task-sync data-init` on the code checkout.
    let init_out = run_engram_json(
        &fixture.home,
        &fixture.code,
        &fixture.global_config,
        &["task-sync", "data-init", "--branch", "ordinary"],
    );
    assert_eq!(init_out["created"], true);
    git(
        &fixture.root,
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "--allow-empty",
            "-m",
            "Start metadata history",
        ],
    );

    // 2. Run `task-sync setup-prepare` on the initialized data worktree.
    let prepared_setup = fixture.prepare();
    assert!(
        prepared_setup.status.success(),
        "{}",
        String::from_utf8_lossy(&prepared_setup.stderr)
    );
    let setup_json: Value = serde_json::from_slice(&prepared_setup.stdout).unwrap();
    let setup_operation = setup_json["operation"].as_str().unwrap().to_owned();

    // 3. Prepare a valid task-sync candidate and run `task-sync setup-materialize`
    //    on the same `data-init`-initialized data worktree.
    let project = ProjectId("fixture-project".into());
    let store = project_database_path(&fixture.home, &project);
    fs::create_dir_all(store.parent().unwrap()).unwrap();
    fs::write(&store, b"source must not be opened as SQLite").unwrap();
    let progress = fixture.owned.path().join("progress");
    let candidate = fixture.owned.path().join("candidate");
    let tree = TaskTree {
        project: ProjectDocument {
            format: task_sync::FORMAT.into(),
            project_id: project.clone(),
            notes_included: false,
        },
        tasks: vec![TaskDocument {
            id: WorkId::new(),
            external_ref: None,
            title: "Shared task".into(),
            outcome: "Deliver it".into(),
            acceptance: vec!["Implemented".into()],
            acceptance_bindings: Vec::new(),
            evaluation_mode: None,
            kind: WorkItemKind::Task,
            priority: 2,
            labels: Vec::new(),
            assigned_to: None,
            deferred_until: None,
            lifecycle: WorkLifecycle::Open,
            parent_id: None,
            child_requirement: engram::ChildRequirement::Required,
            prerequisites: Vec::new(),
            blockers: Vec::new(),
            superseded_by: None,
            disposal_reason: None,
            completion: None,
            notes: Vec::new(),
            decisions: Vec::new(),
            activity: BTreeMap::new(),
        }],
    };
    let prepared_op = task_sync::progress::prepare(
        &candidate,
        &progress,
        &store,
        &project,
        &ExportProfile {
            include_notes: false,
            origin_machine: None,
        },
        false,
        |_| {
            Ok(ExportCapture {
                tree,
                omissions: NoteOmissions::default(),
                activity_omissions: NoteOmissions::default(),
                cut: ExportCut {
                    position: 0,
                    anchor: None,
                },
                full_reason: None,
            })
        },
    )
    .unwrap()
    .operation
    .to_string();

    let mut materialize = Command::new(env!("CARGO_BIN_EXE_engram"));
    isolate_git(&mut materialize, &fixture.global_config);
    let materialize_out = materialize
        .env("TOKIO_WORKER_THREADS", "1")
        .current_dir(&fixture.root)
        .arg("--home")
        .arg(&fixture.home)
        .arg("--project-file")
        .arg(fixture.code.join(".engram-project"))
        .args([
            "task-sync",
            "--actor-id",
            "fixture-operator",
            "--session-id",
            "fixture-cli",
            "setup-materialize",
        ])
        .arg(&fixture.root)
        .args(["--setup-operation", &setup_operation])
        .args(["--prepared-operation", &prepared_op])
        .args(["--progress-directory", progress.to_str().unwrap()])
        .args(["--candidate-directory", candidate.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        materialize_out.status.success(),
        "setup-materialize failed on data-init worktree:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&materialize_out.stdout),
        String::from_utf8_lossy(&materialize_out.stderr)
    );
    assert!(fixture.root.join(".engram/project.json").is_file());
    assert!(fixture.root.join(".engram/.gitattributes").is_file());
    assert_eq!(
        git(
            &fixture.code,
            &[
                "check-attr",
                "-z",
                "text",
                "eol",
                "--",
                ".engram/config.json"
            ],
        ),
        code_attrs_before
    );
}

#[test]
fn data_init_refuses_conflicting_worktree_config_and_common_info_attributes() {
    // 1. Common-config core.worktree must be refused before changing config or
    //    creating the data worktree.
    let worktree_cfg = Fixture::new(false);
    git(
        &worktree_cfg.code,
        &["worktree", "remove", worktree_cfg.root.to_str().unwrap()],
    );
    git(
        &worktree_cfg.code,
        &["config", "--local", "core.worktree", ".."],
    );
    let config_before = fs::read(worktree_cfg.common.join("config")).unwrap();
    let out = run_engram_raw(
        &worktree_cfg.home,
        &worktree_cfg.code,
        &worktree_cfg.global_config,
        &["task-sync", "data-init", "--branch", "fresh-data"],
    );
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("core.worktree"), "{err}");
    assert_eq!(
        fs::read(worktree_cfg.common.join("config")).unwrap(),
        config_before
    );
    assert!(!worktree_cfg.root.exists());

    // 2. Unknown extensions.* under format version 0 must be refused before
    //    upgrading core.repositoryformatversion to 1.
    let unknown_ext = Fixture::new(false);
    git(
        &unknown_ext.code,
        &["worktree", "remove", unknown_ext.root.to_str().unwrap()],
    );
    git(
        &unknown_ext.code,
        &["config", "--local", "extensions.customFlag", "true"],
    );
    let ext_config_before = fs::read(unknown_ext.common.join("config")).unwrap();
    let out = run_engram_raw(
        &unknown_ext.home,
        &unknown_ext.code,
        &unknown_ext.global_config,
        &["task-sync", "data-init", "--branch", "fresh-data"],
    );
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("extensions.customflag"), "{err}");
    assert_eq!(
        fs::read(unknown_ext.common.join("config")).unwrap(),
        ext_config_before
    );
    assert!(!unknown_ext.root.exists());

    // 3. Pre-existing inactive `<common>/config.worktree` must be refused before
    //    enabling `extensions.worktreeConfig`, so enabling the extension cannot
    //    silently activate dormant code-checkout settings such as attributes.
    let dormant_wt = Fixture::new(false);
    git(
        &dormant_wt.code,
        &["worktree", "remove", dormant_wt.root.to_str().unwrap()],
    );
    let dormant_attrs = dormant_wt.common.join("dormant.gitattributes");
    fs::write(&dormant_attrs, b"* text eol=crlf\n").unwrap();
    let dormant_attrs_value = dormant_attrs.to_str().unwrap().replace('\\', "/");
    fs::write(
        dormant_wt.common.join("config.worktree"),
        format!("[core]\n\tattributesFile = {dormant_attrs_value}\n"),
    )
    .unwrap();
    let dormant_config_before = fs::read(dormant_wt.common.join("config")).unwrap();
    let dormant_code_attr_before = git(
        &dormant_wt.code,
        &["check-attr", "-z", "text", "eol", "--", "README.md"],
    );
    let out = run_engram_raw(
        &dormant_wt.home,
        &dormant_wt.code,
        &dormant_wt.global_config,
        &["task-sync", "data-init", "--branch", "fresh-data"],
    );
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("inactive worktree config file"), "{err}");
    assert_eq!(
        fs::read(dormant_wt.common.join("config")).unwrap(),
        dormant_config_before
    );
    assert!(!dormant_wt.root.exists());
    assert_eq!(
        git(
            &dormant_wt.code,
            &["check-attr", "-z", "text", "eol", "--", "README.md"],
        ),
        dormant_code_attr_before
    );

    // 4. Higher-priority common info/attributes overriding a specific .engram/
    //    subtree (including with a leading UTF-8 BOM, even when baseline probes
    //    pass) must be refused on fresh data-init; disjoint rules outside
    //    `.engram/` are still allowed.
    let common_attrs = Fixture::new(false);
    git(
        &common_attrs.code,
        &["worktree", "remove", common_attrs.root.to_str().unwrap()],
    );
    fs::create_dir_all(common_attrs.common.join("info")).unwrap();
    fs::write(
        common_attrs.common.join("info/attributes"),
        b"\xef\xbb\xbf.engram/memories/shared/** eol=crlf\n",
    )
    .unwrap();
    let out = run_engram_raw(
        &common_attrs.home,
        &common_attrs.code,
        &common_attrs.global_config,
        &["task-sync", "data-init", "--branch", "fresh-data"],
    );
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("common Git info/attributes line 1"), "{err}");
    assert!(!common_attrs.root.exists());

    fs::write(
        common_attrs.common.join("info/attributes"),
        b".engram/** text eol=lf\n.engram/memories/shared/** eol=crlf\n",
    )
    .unwrap();
    let out = run_engram_raw(
        &common_attrs.home,
        &common_attrs.code,
        &common_attrs.global_config,
        &["task-sync", "data-init", "--branch", "fresh-data"],
    );
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("common Git info/attributes line 2"), "{err}");
    assert!(!common_attrs.root.exists());

    fs::write(
        common_attrs.common.join("info/attributes"),
        b"\"\\056engram/**\" filter=lfs\n",
    )
    .unwrap();
    let out = run_engram_raw(
        &common_attrs.home,
        &common_attrs.code,
        &common_attrs.global_config,
        &["task-sync", "data-init", "--branch", "fresh-data"],
    );
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("common Git info/attributes line 1"), "{err}");
    assert!(!common_attrs.root.exists());

    fs::write(
        common_attrs.common.join("info/attributes"),
        b"src/** eol=crlf\n*.png binary\n\"test data/**\" filter=lfs\n",
    )
    .unwrap();
    let ok = run_engram_json(
        &common_attrs.home,
        &common_attrs.code,
        &common_attrs.global_config,
        &["task-sync", "data-init", "--branch", "fresh-data"],
    );
    assert_eq!(ok["created"], true);
}

#[cfg(windows)]
#[test]
fn setup_rejects_junction_ancestors_without_touching_their_targets() {
    let fixture = Fixture::new(false);
    let outside = fixture.owned.path().join("private-target");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("sentinel"), "private").unwrap();
    let link = fixture.root.join(".engram");
    junction::create(&outside, &link).unwrap();
    let output = fixture.prepare();
    // Unlink before assertions so an assertion failure cannot strand a junction.
    junction::delete(link).unwrap();
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{error}");
    assert!(error.contains("linked path refused"), "{error}");
    assert!(!fixture.intent_path().exists());
    assert!(!fixture.admin.join("engram-task-sync-setup.lock").exists());
    task_sync_opt_in::assert_no_database(&fixture.home);
    assert_eq!(fs::read(outside.join("sentinel")).unwrap(), b"private");
}
