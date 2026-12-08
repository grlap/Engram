//! Explicitly stage and retain private snapshots around the real CLI data folder.

use std::{
    collections::HashMap,
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::{Arc, Mutex, OnceLock},
};

struct DataWorktreeTemplate {
    snapshot: crate::test_support::DirSnapshot,
    admin_name: String,
}

type TemplateCell = Arc<OnceLock<DataWorktreeTemplate>>;
type TemplateCache = Mutex<HashMap<Vec<u8>, TemplateCell>>;

fn template_cell(marker_bytes: &[u8]) -> TemplateCell {
    static TEMPLATES: OnceLock<TemplateCache> = OnceLock::new();
    let mut cache = TEMPLATES
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    Arc::clone(
        cache
            .entry(marker_bytes.to_vec())
            .or_insert_with(|| Arc::new(OnceLock::new())),
    )
}

pub fn git_path(path: &Path) -> String {
    let plain = engram::task_sync::git::plain_path(path).unwrap();
    let text = plain.to_string_lossy();
    #[cfg(windows)]
    {
        text.replace('\\', "/")
    }
    #[cfg(not(windows))]
    {
        text.into_owned()
    }
}

fn build_template(marker_bytes: &[u8]) -> DataWorktreeTemplate {
    let seed = crate::test_support::temp_home().unwrap();
    let code = seed.path();
    fs::write(code.join(".engram-project"), marker_bytes).unwrap();
    git(code, &["init", "--template=", "--initial-branch=code"]);
    fs::create_dir_all(code.join(".git/info")).unwrap();
    // Keep LF endings in test fixtures regardless of Windows system core.autocrlf.
    let config_path = code.join(".git/config");
    let mut config = fs::read_to_string(&config_path).unwrap();
    config.push_str("\n[core]\n\tautocrlf = false\n");
    fs::write(&config_path, config).unwrap();
    // The rest of this owned fixture holds stores and retained snapshots.
    fs::write(
        code.join(".gitignore"),
        "/*\n!/.engram-project\n!/.gitignore\n",
    )
    .unwrap();
    git(code, &["add", "--", ".engram-project", ".gitignore"]);
    git(
        code,
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "-m",
            "Create code fixture",
        ],
    );
    let data = code.join(".engram-data");
    let argument = engram::task_sync::git::plain_path(&data).unwrap();
    git(
        code,
        &[
            "worktree",
            "add",
            "--detach",
            "--no-checkout",
            argument.to_str().unwrap(),
            "HEAD",
        ],
    );
    git(&data, &["symbolic-ref", "HEAD", "refs/heads/engram-data"]);
    git(&data, &["read-tree", "--empty"]);
    let gitfile = fs::read_to_string(data.join(".git")).unwrap();
    let admin_name = Path::new(gitfile.trim().strip_prefix("gitdir:").unwrap().trim())
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let snapshot = crate::test_support::DirSnapshot::capture(code);
    DataWorktreeTemplate {
        snapshot,
        admin_name,
    }
}

pub fn git(root: &Path, args: &[&str]) -> Vec<u8> {
    let output = Command::new("git")
        .current_dir(root)
        .args([
            "--no-optional-locks",
            "-c",
            "core.hooksPath=",
            "-c",
            "core.fsmonitor=",
            "-c",
            "maintenance.auto=false",
            "-c",
            "gc.auto=0",
            "-c",
            "fetch.writeCommitGraph=false",
        ])
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", root.join(".gitconfig-absent"))
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

pub fn initialize(marker: &Path) -> PathBuf {
    assert_eq!(
        marker.file_name(),
        Some(OsStr::new(".engram-project")),
        "data_worktree::initialize expects .engram-project: {}",
        marker.display()
    );
    let marker_bytes = fs::read(marker).unwrap();
    let cell = template_cell(&marker_bytes);
    let template = cell.get_or_init(|| build_template(&marker_bytes));
    let code = marker.parent().unwrap();
    template.snapshot.materialize(code);
    let data = code.join(".engram-data");
    let code_path = git_path(code);
    let data_path = git_path(&data);
    fs::write(
        data.join(".git"),
        format!(
            "gitdir: {code_path}/.git/worktrees/{}\n",
            template.admin_name
        ),
    )
    .unwrap();
    fs::write(
        code.join(format!(".git/worktrees/{}/gitdir", template.admin_name)),
        format!("{data_path}/.git\n"),
    )
    .unwrap();
    data.join(".engram")
}

pub fn folder(marker: &Path) -> PathBuf {
    marker.parent().unwrap().join(".engram-data/.engram")
}

/// Preserve previous public bytes as a private fixture snapshot, without deletion.
pub fn clear(marker: &Path) {
    let live = folder(marker);
    if live.exists() {
        let retired = marker
            .parent()
            .unwrap()
            .join(format!("retained-{}", uuid::Uuid::new_v4()));
        fs::rename(live, retired).unwrap();
    }
}

pub fn stage_snapshot(marker: &Path, snapshot: &Path) {
    clear(marker);
    copy_folder(snapshot, &folder(marker));
}

pub fn retain_snapshot(marker: &Path, snapshot: &Path) {
    copy_folder(&folder(marker), snapshot);
}

fn copy_folder(source: &Path, target: &Path) {
    fs::create_dir(target).unwrap();
    for entry in fs::read_dir(source).unwrap() {
        let entry = entry.unwrap();
        assert!(!entry.file_type().unwrap().is_symlink());
        if entry.file_name() == "tasks" {
            fs::create_dir(target.join("tasks")).unwrap();
            for task in fs::read_dir(entry.path()).unwrap() {
                let task = task.unwrap();
                assert!(task.file_type().unwrap().is_file());
                fs::copy(task.path(), target.join("tasks").join(task.file_name())).unwrap();
            }
        } else {
            assert!(entry.file_type().unwrap().is_file());
            fs::copy(entry.path(), target.join(entry.file_name())).unwrap();
        }
    }
}
