//! Actual CLI selection, contention, opt-in and LF/index preservation in owned repositories.

use crate::task_sync_opt_in;
use crate::test_support;

mod attribution;

use engram::{
    ProjectId, project_database_path,
    task_sync::{
        self,
        notes::NoteOmissions,
        progress::{ExportCapture, ExportCut, ExportProfile},
    },
};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

struct Fixture {
    owned: test_support::TempHome,
    root: PathBuf,
    code: PathBuf,
    admin: PathBuf,
    home: PathBuf,
    marker: PathBuf,
    store: PathBuf,
    setup: String,
    prepared: String,
    progress: PathBuf,
    candidate: PathBuf,
    documents: BTreeMap<String, Vec<u8>>,
}

fn git_config_path(path: &Path) -> String {
    let mut quoted = String::from("\"");
    for ch in crate::data_worktree::git_path(path).chars() {
        match ch {
            '\\' => quoted.push_str("\\\\"),
            '"' => quoted.push_str("\\\""),
            _ => quoted.push(ch),
        }
    }
    quoted.push('"');
    quoted
}

impl Fixture {
    fn new() -> Self {
        static REPO_TEMPLATE: std::sync::OnceLock<(test_support::DirSnapshot, String, String)> =
            std::sync::OnceLock::new();

        let owned = test_support::temp_home().unwrap();
        fs::write(
            owned.path().join("global.config"),
            b"[core]\n autocrlf = true\n eol = crlf\n",
        )
        .unwrap();
        let attributes_path = owned.path().join("attributes");
        let excludes_path = owned.path().join("excludes");
        fs::write(&attributes_path, b"").unwrap();
        fs::write(&excludes_path, b"").unwrap();
        let (template, base_config, admin_name) = REPO_TEMPLATE.get_or_init(|| {
            let seed_owned = test_support::temp_home().unwrap();
            fs::write(
                seed_owned.path().join("global.config"),
                b"[core]\n autocrlf = true\n eol = crlf\n",
            )
            .unwrap();
            let seed_code = seed_owned.path().join("repository");
            fs::create_dir(&seed_code).unwrap();
            git(
                &seed_code,
                &["init", "--template=", "--initial-branch=code"],
            );
            fs::create_dir_all(seed_code.join(".git/info")).unwrap();
            let base_config = fs::read_to_string(seed_code.join(".git/config")).unwrap();
            let seed_attr = seed_owned.path().join("attributes");
            let seed_excl = seed_owned.path().join("excludes");
            fs::write(&seed_attr, b"").unwrap();
            fs::write(&seed_excl, b"").unwrap();
            let mut config = base_config.clone();
            let _ = std::fmt::Write::write_fmt(
                &mut config,
                format_args!(
                    "\n[core]\n\tautocrlf = false\n\tattributesFile = {}\n\texcludesFile = {}\n",
                    git_config_path(&seed_attr),
                    git_config_path(&seed_excl),
                ),
            );
            fs::write(seed_code.join(".git/config"), config).unwrap();
            fs::write(seed_code.join(".engram-project"), b"materialize-cli\n").unwrap();
            fs::write(seed_code.join(".gitignore"), b"/.engram/\n").unwrap();
            fs::write(seed_code.join(".gitattributes"), b"*.md text eol=lf\n").unwrap();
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
            (
                test_support::DirSnapshot::capture(&seed_code),
                base_config,
                admin_name,
            )
        });
        let code = owned.path().join("repository");
        template.materialize(&code);
        let mut config = base_config.clone();
        let _ = std::fmt::Write::write_fmt(
            &mut config,
            format_args!(
                "\n[core]\n\tautocrlf = false\n\tattributesFile = {}\n\texcludesFile = {}\n",
                git_config_path(&attributes_path),
                git_config_path(&excludes_path),
            ),
        );
        fs::write(code.join(".git/config"), config).unwrap();
        let marker = code.join(".engram-project");
        let root = code.join(".engram-data");
        let code_path = crate::data_worktree::git_path(&code);
        let data_path = crate::data_worktree::git_path(&root);
        fs::write(
            root.join(".git"),
            format!("gitdir: {code_path}/.git/worktrees/{admin_name}\n"),
        )
        .unwrap();
        fs::write(
            code.join(format!(".git/worktrees/{admin_name}/gitdir")),
            format!("{data_path}/.git\n"),
        )
        .unwrap();
        let admin = code.join(".git").join("worktrees").join(admin_name);
        let home = owned.path().join("home");
        let project = ProjectId("materialize-cli".into());
        task_sync_opt_in::enable(&home, &project.0);
        let store = project_database_path(&home, &project);
        fs::write(&store, b"source must not be opened as SQLite").unwrap();
        let progress = owned.path().join("progress");
        let candidate = owned.path().join("candidate");
        let tree = task_sync::TaskTree {
            project: task_sync::ProjectDocument {
                format: task_sync::FORMAT.into(),
                project_id: project.clone(),
                notes_included: false,
            },
            tasks: vec![task_sync::TaskDocument {
                id: engram::WorkId::new(),
                external_ref: None,
                title: "Shared task".into(),
                outcome: "Deliver it".into(),
                acceptance: vec!["Implemented".into()],
                acceptance_bindings: Vec::new(),
                evaluation_mode: None,
                kind: engram::WorkItemKind::Task,
                priority: 2,
                labels: Vec::new(),
                assigned_to: None,
                deferred_until: None,
                lifecycle: engram::WorkLifecycle::Open,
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
        let documents = tree.documents().unwrap();
        let prepared = task_sync::progress::prepare(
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
        let mut fixture = Self {
            owned,
            root,
            code,
            admin,
            home,
            marker,
            store,
            setup: String::new(),
            prepared,
            progress,
            candidate,
            documents,
        };
        let output = fixture
            .command()
            .args(["setup-prepare"])
            .arg(&fixture.root)
            .args([
                "--branch",
                "ordinary",
                "--visibility",
                "private",
                "--readership",
                "fixture maintainers",
            ])
            .output()
            .unwrap();
        let setup: Value = success(&output);
        fixture.setup = setup["operation"].as_str().unwrap().into();
        fixture
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_engram"));
        // Setup materialization is synchronous; avoid a CPU-sized idle pool per child.
        command.env("TOKIO_WORKER_THREADS", "1");
        isolate(&mut command, &self.root);
        command
            .current_dir(&self.root)
            .arg("--home")
            .arg(&self.home)
            .arg("--project-file")
            .arg(&self.marker)
            .args([
                "task-sync",
                "--actor-id",
                "fixture-operator",
                "--session-id",
                "fixture-cli",
            ]);
        command
    }

    fn materialize_state(&self) -> test_support::PathSnapshot {
        // Check publication and staging in the data checkout, stray
        // publication in the code checkout, and the private state and inputs.
        test_support::snapshot_paths([
            self.root.clone(),
            self.code.join(".engram"),
            self.admin.clone(),
            self.code.join(".git/config"),
            self.code.join(".git/index"),
            self.candidate.clone(),
            self.progress.clone(),
            self.store.parent().unwrap().to_owned(),
        ])
    }

    fn materialize(&self) -> Output {
        self.materialize_command().output().unwrap()
    }

    fn materialize_command(&self) -> Command {
        let mut command = self.command();
        command
            .arg("setup-materialize")
            .arg(&self.root)
            .arg("--setup-operation")
            .arg(&self.setup)
            .arg("--prepared-operation")
            .arg(&self.prepared)
            .arg("--progress-directory")
            .arg(&self.progress)
            .arg("--candidate-directory")
            .arg(&self.candidate);
        command
    }
}

fn isolate(command: &mut Command, root: &Path) {
    let config_root = root
        .ancestors()
        .find(|path| path.join("global.config").is_file())
        .unwrap_or_else(|| root.parent().unwrap());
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
        .env("HOME", config_root)
        .env("XDG_CONFIG_HOME", config_root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_GLOBAL", config_root.join("global.config"))
        .env_remove("ENGRAM_ACTOR_CONTEXT");
}

fn git(root: &Path, args: &[&str]) -> Vec<u8> {
    let mut command = Command::new("git");
    isolate(&mut command, root);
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
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn success(output: &Output) -> Value {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn task_materialize_cli_reports_attribute_value_and_recovery_before_publication() {
    for (attribute, value, expected, rule) in [
        ("text", "auto", "set", "text=auto"),
        ("text", "unset", "set", "-text"),
        ("text", "unspecified", "set", "!text"),
        ("eol", "crlf", "lf", "eol=crlf"),
        ("filter", "unsafe-driver", "unset", "filter=unsafe-driver"),
        ("diff", "unsafe-driver", "set", "diff=unsafe-driver"),
        ("merge", "unsafe-driver", "set", "merge=unsafe-driver"),
        (
            "working-tree-encoding",
            "UTF-16",
            "unset",
            "working-tree-encoding=UTF-16",
        ),
        ("ident", "set", "unset", "ident"),
    ] {
        let fixture = Fixture::new();
        fs::write(
            fixture.code.join(".git/info/attributes"),
            format!(".engram/project.json {rule}\n"),
        )
        .unwrap();
        let index = fs::read(fixture.admin.join("index")).unwrap();
        let candidate = test_support::snapshot_paths([fixture.candidate.clone()]);
        let output = fixture.materialize();
        assert_eq!(output.status.code(), Some(1), "{rule}");
        let error = String::from_utf8(output.stderr).unwrap();
        assert!(error.contains(".engram/project.json"), "{error}");
        assert!(error.contains(&format!("{attribute}={value:?}")), "{error}");
        assert!(error.contains(&format!("expected {expected:?}")), "{error}");
        assert!(error.contains("task-sync setup-materialize"), "{error}");
        assert!(!fixture.root.join(".engram").exists(), "{rule}");
        assert_eq!(fs::read(fixture.admin.join("index")).unwrap(), index);
        assert_eq!(
            test_support::snapshot_paths([fixture.candidate.clone()]),
            candidate
        );
        assert_eq!(
            fs::read(&fixture.store).unwrap(),
            b"source must not be opened as SQLite"
        );
    }
}

#[test]
fn task_materialize_cli_keeps_lf_bytes_and_index_unchanged_before_operator_staging() {
    let fixture = Fixture::new();
    // Local autocrlf and the isolated global eol would normalize without the block.
    git(&fixture.root, &["config", "core.autocrlf", "true"]);
    let index = fs::read(fixture.admin.join("index")).unwrap();
    let code_head = git(&fixture.code, &["rev-parse", "HEAD"]);
    let code_status = git(
        &fixture.code,
        &["status", "--porcelain=v1", "--untracked-files=all"],
    );
    let receipt = success(&fixture.materialize());
    let completion: Value = serde_json::from_slice(
        &fs::read(fixture.admin.join(format!(
            "engram-task-sync-materialize-{}-{}/complete",
            fixture.setup, fixture.prepared
        )))
        .unwrap(),
    )
    .unwrap();
    assert_eq!(completion["operation"], receipt["operation"]);
    assert_eq!(receipt["repeated"], false);
    assert!(receipt["redactor"].as_str().unwrap().contains("no-op"));
    assert_eq!(fs::read(fixture.admin.join("index")).unwrap(), index);
    assert_eq!(
        fs::read(&fixture.store).unwrap(),
        b"source must not be opened as SQLite"
    );
    let mut published = BTreeMap::new();
    let retained = fixture.admin.join(format!(
        "engram-task-sync-materialize-{}-{}/raw",
        fixture.setup, fixture.prepared
    ));
    for (path, bytes) in &fixture.documents {
        let output = fs::read(fixture.root.join(format!(".engram/{path}"))).unwrap();
        assert!(output.ends_with(b"\n") && !output.contains(&b'\r'));
        if path == "project.json" {
            let envelope: Value = serde_json::from_slice(&output).unwrap();
            assert_eq!(
                envelope["project"],
                serde_json::from_slice::<Value>(bytes).unwrap()
            );
            assert_eq!(envelope["profile"]["include_notes"], false);
            assert_eq!(envelope["folder_exchange"]["complete"], true);
        } else {
            assert_eq!(&output, bytes);
        }
        assert_eq!(&fs::read(retained.join(path)).unwrap(), bytes);
        published.insert(path.clone(), output);
    }
    let before = fixture.materialize_state();
    assert_eq!(
        success(&fixture.materialize())["operation"],
        receipt["operation"]
    );
    assert_eq!(fixture.materialize_state(), before);
    assert_eq!(git(&fixture.code, &["rev-parse", "HEAD"]), code_head);
    assert_eq!(
        git(
            &fixture.code,
            &["status", "--porcelain=v1", "--untracked-files=all"]
        ),
        code_status
    );
    // This is the fixture operator's staging, after proving the command did none.
    git(
        &fixture.root,
        &["add", ".engram/project.json", ".engram/tasks"],
    );
    for (path, bytes) in &published {
        assert_eq!(
            &git(&fixture.root, &["show", &format!(":.engram/{path}")]),
            bytes
        );
    }
}

#[test]
fn task_materialize_cli_off_and_contended_existing_lock_create_no_state() {
    let fixture = Fixture::new();
    success(
        &fixture
            .command()
            .args(["disable", "--json"])
            .output()
            .unwrap(),
    );
    let before = fixture.materialize_state();
    let output = fixture.materialize();
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("not enabled"));
    assert_eq!(fixture.materialize_state(), before);
    let fixture = Fixture::new();
    let before = fixture.materialize_state();
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(fixture.admin.join("engram-task-sync-setup.lock"))
        .unwrap();
    lock.try_lock().unwrap();
    let output = fixture.materialize();
    lock.unlock().unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("busy"));
    assert_eq!(fixture.materialize_state(), before);
}

#[test]
fn task_materialize_cli_refuses_parent_components_before_private_state() {
    let fixture = Fixture::new();
    for selected in 0..3 {
        let paths = [&fixture.root, &fixture.progress, &fixture.candidate];
        let invalid = Path::new("unused/../selection");
        let before = fixture.materialize_state();
        let output = fixture
            .command()
            .arg("setup-materialize")
            .arg(if selected == 0 { invalid } else { paths[0] })
            .arg("--setup-operation")
            .arg(&fixture.setup)
            .arg("--prepared-operation")
            .arg(&fixture.prepared)
            .arg("--progress-directory")
            .arg(if selected == 1 { invalid } else { paths[1] })
            .arg("--candidate-directory")
            .arg(if selected == 2 { invalid } else { paths[2] })
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1));
        assert!(
            String::from_utf8_lossy(&output.stderr)
                .contains("selection paths must not contain '..'")
        );
        assert_eq!(fixture.materialize_state(), before);
        assert!(
            test_support::snapshot_paths([
                fixture.root.join("unused"),
                fixture.root.join("selection")
            ])
            .is_empty()
        );
    }
}

#[test]
fn task_sync_cli_start_guards_preserve_sync_state_when_setting_is_not_enabled() {
    for state in [
        "absent",
        "disabled",
        "malformed",
        "oversized",
        "nonordinary",
    ] {
        let fixture = Fixture::new();
        let setting = fixture
            .store
            .parent()
            .unwrap()
            .join("task-sync-setting.json");
        match state {
            "absent" => fs::remove_file(&setting).unwrap(),
            "disabled" => {
                success(
                    &fixture
                        .command()
                        .args(["disable", "--json"])
                        .output()
                        .unwrap(),
                );
            }
            "malformed" => fs::write(&setting, b"invalid JSON").unwrap(),
            "oversized" => fs::write(&setting, vec![b' '; 128 * 1024]).unwrap(),
            "nonordinary" => {
                fs::rename(&setting, fixture.owned.path().join("original-setting")).unwrap();
                fs::create_dir(&setting).unwrap();
            }
            _ => unreachable!(),
        }
        // Export and prepare stage output beside the destination.
        let outputs = fixture.owned.path().join("outputs");
        fs::create_dir(&outputs).unwrap();
        let before = fixture.materialize_state();
        let export = fixture
            .command()
            .arg("export")
            .arg(outputs.join("new-export"))
            .output()
            .unwrap();
        assert_eq!(export.status.code(), Some(1), "{state}");
        for dry in [false, true] {
            let mut command = fixture.command();
            command
                .arg("import")
                .arg(&fixture.candidate)
                .arg("--empty-basis");
            if dry {
                command.arg("--dry-run");
            }
            assert_eq!(command.output().unwrap().status.code(), Some(1), "{state}");
        }
        let prepare = fixture
            .command()
            .arg("prepare")
            .arg(outputs.join("new-prepare"))
            .arg("--progress-directory")
            .arg(outputs.join("new-progress"))
            .output()
            .unwrap();
        assert_eq!(prepare.status.code(), Some(1), "{state}");
        let setup = fixture
            .command()
            .arg("setup-prepare")
            .arg(&fixture.root)
            .args([
                "--branch",
                "ordinary",
                "--visibility",
                "private",
                "--readership",
                "fixture maintainers",
            ])
            .output()
            .unwrap();
        assert_eq!(setup.status.code(), Some(1), "{state}");
        assert_eq!(fixture.materialize().status.code(), Some(1), "{state}");
        assert_eq!(fixture.materialize_state(), before, "{state}");
        assert!(fs::read_dir(&outputs).unwrap().next().is_none(), "{state}");
    }
}
