use super::*;
use std::fs;

mod advance;
mod commit;
mod evidence;
mod memories;
mod mixed_planning;
mod reserved_path;
mod spawn_count;

#[test]
fn administration_queries_keep_the_original_operation_deadline() {
    crate::storage::operation_deadline::with_test_clock(|started| {
        let budget = Budget::within(started, Duration::from_secs(60)).unwrap();
        super::budget_probe::install(Some((0, Duration::from_secs(30))));
        let remaining = budget.bound().unwrap();
        let (bounds, stalled) = super::budget_probe::finish();
        assert!(stalled && bounds == [remaining]);
        assert!(remaining <= Duration::from_secs(30));
        assert!(!remaining.is_zero());

        super::budget_probe::install(Some((0, Duration::from_secs(60))));
        let error = budget.bound().unwrap_err();
        let (bounds, stalled) = super::budget_probe::finish();
        assert!(stalled && bounds.is_empty());
        assert!(matches!(
            error.downcast_ref::<git::QueryFailure>(),
            Some(git::QueryFailure::Deadline)
        ));
    });
}

struct Fixture {
    home: crate::test_support::TempHome,
    code: PathBuf,
    data: PathBuf,
}

fn run(root: &Path, args: &[&str]) -> Vec<u8> {
    let mut command = git::command(root, args);
    command
        .env("GIT_DEFAULT_REF_FORMAT", "files")
        .env("GIT_AUTHOR_NAME", "Data fixture")
        .env("GIT_AUTHOR_EMAIL", "data@example.invalid")
        .env("GIT_COMMITTER_NAME", "Data fixture")
        .env("GIT_COMMITTER_EMAIL", "data@example.invalid")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", root.join("absent-global-config"));
    git::run_query_command_unbounded(
        command,
        args[0],
        false,
        None,
        git::QueryStderrPolicy::ErrorOnly,
    )
    .unwrap()
}

impl Fixture {
    fn new() -> Self {
        static TEMPLATE: std::sync::OnceLock<(crate::test_support::DirSnapshot, String)> =
            std::sync::OnceLock::new();
        let (template, admin_name) = TEMPLATE.get_or_init(|| {
            let fixture = Self::code_only(true);
            run(
                &fixture.code,
                &[
                    "worktree",
                    "add",
                    "--detach",
                    "--no-checkout",
                    fixture.data.to_str().unwrap(),
                    "HEAD",
                ],
            );
            run(
                &fixture.data,
                &["symbolic-ref", "HEAD", "refs/heads/engram-data"],
            );
            run(&fixture.data, &["read-tree", "--empty"]);
            let gitfile = fs::read_to_string(fixture.data.join(".git")).unwrap();
            let admin_name = Path::new(gitfile.trim().strip_prefix("gitdir:").unwrap().trim())
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned();
            (
                crate::test_support::DirSnapshot::capture(&fixture.code),
                admin_name,
            )
        });
        let home = crate::test_support::temp_home().unwrap();
        let code = home.path().join("code");
        template.materialize(&code);
        let data = code.join(DIRECTORY_NAME);
        let code_fwd = code.to_str().unwrap().replace('\\', "/");
        let data_fwd = data.to_str().unwrap().replace('\\', "/");
        fs::write(
            data.join(".git"),
            format!("gitdir: {code_fwd}/.git/worktrees/{admin_name}\n"),
        )
        .unwrap();
        fs::write(
            code.join(format!(".git/worktrees/{admin_name}/gitdir")),
            format!("{data_fwd}/.git\n"),
        )
        .unwrap();
        Self { home, code, data }
    }

    fn code_only(ignored: bool) -> Self {
        static IGNORED_TEMPLATE: std::sync::OnceLock<crate::test_support::DirSnapshot> =
            std::sync::OnceLock::new();
        static UNIGNORED_TEMPLATE: std::sync::OnceLock<crate::test_support::DirSnapshot> =
            std::sync::OnceLock::new();
        let slot = if ignored {
            &IGNORED_TEMPLATE
        } else {
            &UNIGNORED_TEMPLATE
        };
        let template = slot.get_or_init(|| {
            let home = crate::test_support::temp_home().unwrap();
            let code = home.path().join("code");
            fs::create_dir(&code).unwrap();
            run(&code, &["init", "--initial-branch=code"]);
            fs::write(
                code.join(".gitignore"),
                if ignored {
                    "/target/\n/.engram-data/\n"
                } else {
                    "/target/\n"
                },
            )
            .unwrap();
            fs::write(code.join(".engram-project"), "data/fixture\n").unwrap();
            fs::write(code.join("code.rs"), "fn main() {}\n").unwrap();
            run(&code, &["add", ".gitignore", "code.rs", ".engram-project"]);
            run(&code, &["commit", "-m", "Seed code"]);
            fs::create_dir(code.join("target")).unwrap();
            crate::test_support::DirSnapshot::capture(&code)
        });
        let home = crate::test_support::temp_home().unwrap();
        let code = home.path().join("code");
        template.materialize(&code);
        let data = code.join(DIRECTORY_NAME);
        Self { home, code, data }
    }

    fn code_snapshot(&self) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
        (
            run(&self.code, &["rev-parse", "HEAD"]),
            fs::read(self.code.join(".git/index")).unwrap(),
            run(
                &self.code,
                &["status", "--porcelain=v1", "--untracked-files=all"],
            ),
        )
    }
}

#[test]
fn orphan_data_export_and_commit_leave_code_head_index_and_worktree_unchanged() {
    let fixture = Fixture::new();
    let before = fixture.code_snapshot();
    let selected = DataWorktree::observe(&fixture.code, &fixture.data, "engram-data").unwrap();
    assert_eq!(selected.head, None);
    assert_ne!(selected.git_directory, selected.common_directory);
    fs::create_dir(fixture.data.join(".engram")).unwrap();
    fs::write(fixture.data.join(".engram/project.json"), "{}\n").unwrap();
    selected.check_data_paths().unwrap();
    run(&fixture.data, &["add", ".engram/project.json"]);
    run(&fixture.data, &["commit", "-m", "Export metadata"]);
    let committed = DataWorktree::observe(&fixture.code, &fixture.data, "engram-data").unwrap();
    assert!(committed.head.is_some());
    assert_eq!(run(&fixture.data, &["rev-list", "--count", "HEAD"]), b"1\n");
    assert_eq!(fixture.code_snapshot(), before);
    assert!(!fixture.code.join(".engram").exists());
}

#[test]
fn data_worktree_refuses_foreign_staged_and_untracked_files_and_admits_ignored_ones() {
    let fixture = Fixture::new();
    let selected = DataWorktree::observe(&fixture.code, &fixture.data, "engram-data").unwrap();
    fs::write(fixture.data.join("foreign.rs"), "preserve me\n").unwrap();
    assert!(selected.check_data_paths().is_err());
    assert!(DataWorktree::observe(&fixture.code, &fixture.data, "engram-data").is_err());
    run(&fixture.data, &["add", "foreign.rs"]);
    fs::remove_file(fixture.data.join("foreign.rs")).unwrap();
    assert!(selected.check_data_paths().is_err());
    run(&fixture.data, &["rm", "--cached", "foreign.rs"]);
    selected.check_data_paths().unwrap();
    // Git never commits an ignored file, so it is left alone and admitted.
    fs::write(
        selected.common_directory.join("info/exclude"),
        "secret.rs\n",
    )
    .unwrap();
    fs::write(
        fixture.data.join("secret.rs"),
        "ignored but not shared data\n",
    )
    .unwrap();
    selected.check_data_paths().unwrap();
    DataWorktree::observe(&fixture.code, &fixture.data, "engram-data").unwrap();
    assert_eq!(
        fs::read_to_string(fixture.data.join("secret.rs")).unwrap(),
        "ignored but not shared data\n"
    );
}

#[test]
fn incoming_commit_admission_checks_the_selected_tree_not_only_current_head() {
    let fixture = Fixture::new();
    fs::create_dir(fixture.data.join(".engram")).unwrap();
    fs::write(fixture.data.join(".engram/project.json"), "{}\n").unwrap();
    run(&fixture.data, &["add", ".engram/project.json"]);
    run(&fixture.data, &["commit", "-m", "Initial task data"]);
    let selected = DataWorktree::observe(&fixture.code, &fixture.data, "engram-data").unwrap();
    let before = fixture.code_snapshot();
    selected
        .check_commit(selected.head.as_ref().unwrap())
        .unwrap();
    let code_head = String::from_utf8(run(&fixture.code, &["rev-parse", "HEAD"])).unwrap();
    assert!(
        selected
            .check_commit(code_head.trim())
            .unwrap_err()
            .to_string()
            .contains("orphan history")
    );
    // This exact object is not HEAD. A caller must not smuggle an otherwise
    // retained code file through a task-only snapshot of an incoming commit.
    fs::write(fixture.data.join("foreign.rs"), "preserve me\n").unwrap();
    run(&fixture.data, &["add", "foreign.rs"]);
    let tree = String::from_utf8(run(&fixture.data, &["write-tree"])).unwrap();
    let incoming = String::from_utf8(run(
        &fixture.data,
        &["commit-tree", tree.trim(), "-m", "Foreign payload"],
    ))
    .unwrap();
    assert!(
        selected
            .check_commit(incoming.trim())
            .unwrap_err()
            .to_string()
            .contains("outside the .engram/")
    );
    assert_eq!(
        selected.head.as_ref().unwrap(),
        String::from_utf8(run(&fixture.data, &["rev-parse", "HEAD"]))
            .unwrap()
            .trim()
    );
    assert_eq!(fixture.code_snapshot(), before);
}

#[test]
fn admitted_folder_reads_policy_files_without_exporting_them_as_task_documents() {
    let fixture = Fixture::new();
    let tree = crate::task_sync::TaskTree {
        project: crate::task_sync::ProjectDocument {
            format: crate::task_sync::FORMAT.into(),
            project_id: crate::ProjectId("data/fixture".into()),
            notes_included: false,
        },
        tasks: Vec::new(),
    };
    let profile = crate::task_sync::progress::ExportProfile {
        include_notes: false,
        origin_machine: None,
    };
    let path = fixture.data.join(".engram");
    crate::task_sync::directory::write_folder(&path, &tree, &profile).unwrap();
    assert_eq!(
        crate::task_sync::directory::read_resolved_folder(&path)
            .unwrap()
            .tree,
        tree
    );
    fs::write(path.join(".gitignore"), "# operator policy\n").unwrap();
    fs::write(path.join(".gitattributes"), "* text eol=lf -filter\n").unwrap();
    let selected = DataWorktree::observe(&fixture.code, &fixture.data, "engram-data").unwrap();
    let before = fixture.code_snapshot();
    let read = crate::task_sync::directory::read_resolved_data_folder(&selected).unwrap();
    assert_eq!(read.tree, tree);
    assert_eq!(read.profile, profile);
    assert!(
        crate::task_sync::directory::read_resolved_folder(&path).is_err(),
        "standalone folder candidates must retain their strict layout"
    );
    fs::write(path.join("unexpected.json"), "{}\n").unwrap();
    assert!(crate::task_sync::directory::read_resolved_data_folder(&selected).is_err());
    assert_eq!(fixture.code_snapshot(), before);
}

#[test]
fn code_history_and_unignored_worktrees_are_not_adopted_as_data() {
    let fixture = Fixture::new();
    run(&fixture.data, &["switch", "-c", "borrowed", "code"]);
    assert!(
        DataWorktree::observe(&fixture.code, &fixture.data, "borrowed")
            .unwrap_err()
            .to_string()
            .contains("orphan history")
    );
    let visible = fixture.code.join("visible-data");
    run(
        &fixture.code,
        &[
            "worktree",
            "add",
            "--detach",
            "--no-checkout",
            visible.to_str().unwrap(),
            "HEAD",
        ],
    );
    run(
        &visible,
        &["symbolic-ref", "HEAD", "refs/heads/visible-data"],
    );
    run(&visible, &["read-tree", "--empty"]);
    assert!(
        DataWorktree::observe(&fixture.code, &visible, "visible-data")
            .unwrap_err()
            .to_string()
            .contains("fixed .engram-data directory")
    );
    fs::write(fixture.code.join(".gitignore"), "/target/\n").unwrap();
    assert!(
        DataWorktree::observe(&fixture.code, &fixture.data, "borrowed")
            .unwrap_err()
            .to_string()
            .contains("ignored by the code checkout")
    );
    assert!(DataWorktree::observe(&fixture.code, &fixture.code, "code").is_err());
    assert!(DataWorktree::observe(&fixture.code, &fixture.data, "other-data").is_err());
}

#[test]
fn initialization_creates_locked_orphan_data_and_preserves_code_source_identity() {
    let _no_wall_clock_deadlines =
        crate::task_sync::exchange::test_support::DisableWallClockDeadlines::enter();
    let fixture = Fixture::code_only(false);
    let before = fixture.code_snapshot();
    let source = crate::source::inspect_for_test(&fixture.code).source_id;
    assert!(
        source.is_some(),
        "code source must be observable before initialization"
    );
    let before_ignore = fs::read(fixture.code.join(".gitignore")).unwrap();
    let info = fixture.code.join(".git/info/exclude");
    fs::write(&info, b"# retain unterminated operator rule").unwrap();
    let receipt = initialize(
        &fixture.code.join(".engram-project"),
        &crate::ProjectId("data/fixture".into()),
        "engram-data",
    )
    .unwrap();
    assert!(receipt.created && receipt.locked);
    assert_eq!(receipt.checkout, fs::canonicalize(&fixture.data).unwrap());
    let selected = DataWorktree::observe(&fixture.code, &fixture.data, "engram-data").unwrap();
    assert_eq!(selected.head, None);
    assert!(selected.git_directory.join("locked").is_file());
    assert_eq!(
        fs::read(&info).unwrap(),
        b"# retain unterminated operator rule\n/.engram-data/\n"
    );
    assert_eq!(
        fs::read(fixture.code.join(".gitignore")).unwrap(),
        before_ignore
    );
    assert_eq!(fixture.code_snapshot(), before);
    assert!(
        crate::source::inspect_for_test(&fixture.code).source_id == source,
        "data initialization changed code source identity"
    );
    let local_rules = fs::read(&info).unwrap();
    let repeated = initialize(
        &fixture.code.join(".engram-project"),
        &crate::ProjectId("data/fixture".into()),
        "engram-data",
    )
    .unwrap();
    assert!(!repeated.created && repeated.locked);
    assert_eq!(fs::read(&info).unwrap(), local_rules);
    run(
        &fixture.code,
        &["worktree", "unlock", fixture.data.to_str().unwrap()],
    );
    assert!(!selected.git_directory.join("locked").exists());
    let relocked = initialize(
        &fs::canonicalize(fixture.code.join(".engram-project")).unwrap(),
        &crate::ProjectId("data/fixture".into()),
        "engram-data",
    )
    .unwrap();
    assert!(!relocked.created && relocked.locked);
    assert_eq!(relocked.checkout, receipt.checkout);
    assert!(selected.git_directory.join("locked").is_file());
    assert_eq!(fixture.code_snapshot(), before);
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(fixture.code.join(".git/engram-data.lock"))
        .unwrap();
    lock.try_lock().unwrap();
    let error = initialize(
        &fixture.code.join(".engram-project"),
        &crate::ProjectId("data/fixture".into()),
        "engram-data",
    )
    .unwrap_err();
    assert!(error.to_string().contains("initialization busy"));
    lock.unlock().unwrap();
    assert!(
        query(
            &fixture.code,
            &["worktree", "remove", fixture.data.to_str().unwrap()],
            false
        )
        .is_err()
    );
    assert!(fixture.data.is_dir());
}

#[test]
fn initialization_preserves_occupied_paths_branches_and_missing_locked_registration() {
    let fixture = Fixture::code_only(false);
    let info = fixture.code.join(".git/info/exclude");
    let rules = fs::read(&info).unwrap();
    let marker = fixture.code.join(".engram-project");
    let project = crate::ProjectId("data/fixture".into());
    assert!(initialize(&marker, &project, "code").is_err());
    assert_eq!(fs::read(&info).unwrap(), rules);
    fs::create_dir(&fixture.data).unwrap();
    fs::write(fixture.data.join("sentinel"), b"unowned data").unwrap();
    assert!(initialize(&marker, &project, "engram-data").is_err());
    assert_eq!(
        fs::read(fixture.data.join("sentinel")).unwrap(),
        b"unowned data"
    );
    assert_eq!(fs::read(&info).unwrap(), rules);

    let fixture = Fixture::code_only(false);
    let marker = fixture.code.join(".engram-project");
    initialize(&marker, &project, "engram-data").unwrap();
    let selected = DataWorktree::observe(&fixture.code, &fixture.data, "engram-data").unwrap();
    let preserved = fixture.home.path().join("temporarily-absent-data");
    fs::rename(&fixture.data, &preserved).unwrap();
    run(&fixture.code, &["worktree", "prune", "--expire=now"]);
    assert!(selected.git_directory.join("locked").is_file());
    assert!(initialize(&marker, &project, "engram-data").is_err());
    assert!(preserved.join(".git").is_file());
    assert!(!fixture.data.exists());
}

#[test]
fn initialization_refuses_a_linked_exclusion_file_without_touching_its_target() {
    let fixture = Fixture::code_only(false);
    let target = fixture.home.path().join("operator-rules");
    fs::write(&target, b"preserve rules\n").unwrap();
    let exclude = fixture.code.join(".git/info/exclude");
    fs::rename(&exclude, fixture.home.path().join("original-exclude")).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&target, &exclude).unwrap();
    #[cfg(windows)]
    {
        // Ordinary files also exercise refusal before any append when the
        // bounded input is not a regular file; no symlink privilege is needed.
        fs::create_dir(&exclude).unwrap();
    }
    assert!(
        initialize(
            &fixture.code.join(".engram-project"),
            &crate::ProjectId("data/fixture".into()),
            "engram-data"
        )
        .is_err()
    );
    assert_eq!(fs::read(&target).unwrap(), b"preserve rules\n");
    assert!(!fixture.data.exists());
}

#[test]
fn the_managed_folder_policy_admits_new_task_files_and_an_excluding_rule_refuses() {
    let fixture = Fixture::new();
    let folder = fixture.data.join(".engram");
    fs::create_dir_all(folder.join("tasks")).unwrap();
    let policy = crate::task_sync::setup::propose_policy(".gitignore", None).unwrap();
    fs::write(folder.join(".gitignore"), &policy.after).unwrap();
    let selected = DataWorktree::observe(&fixture.code, &fixture.data, "engram-data").unwrap();
    let kept = format!("tasks/{}.json", uuid::Uuid::new_v4());
    let excluded = format!("tasks/{}.json", uuid::Uuid::new_v4());
    // The policy re-includes task files with a negated rule: not ignored.
    selected
        .refuse_ignored_files([kept.as_str(), "project.json"])
        .unwrap();
    // A deeper rule that does exclude one task file refuses, naming it.
    let name = excluded.strip_prefix("tasks/").unwrap();
    fs::write(folder.join("tasks/.gitignore"), format!("{name}\n")).unwrap();
    let error = selected
        .refuse_ignored_files([kept.as_str(), excluded.as_str()])
        .unwrap_err();
    assert!(
        matches!(
            error.downcast_ref::<crate::storage::StoreError>(),
            Some(crate::storage::StoreError::TaskSyncRefused {
                refusal: crate::task_sync::TaskSyncRefusal::TaskIgnorePolicyExcludesFile,
                ..
            })
        ),
        "{error:#}"
    );
    assert!(error.to_string().contains(name), "{error:#}");
}

#[test]
fn folder_status_parser_refuses_non_utf8_and_malformed_records_with_check_and_remedy() {
    for (record, operation, expected_entry) in [
        (
            b"?? .engram/tasks/bad-\xff.json\0".as_slice(),
            "export",
            ".engram/tasks/bad-\\xff.json",
        ),
        (
            b" M .engram/memories/bad-\xfe/head.json\0".as_slice(),
            "import",
            ".engram/memories/bad-\\xfe/head.json",
        ),
    ] {
        let error = parse_folder_status_records(record, false, true, operation)
            .expect_err("non-UTF-8 status path must refuse");
        assert!(
            matches!(
                error.downcast_ref::<crate::storage::StoreError>(),
                Some(crate::storage::StoreError::TaskSyncRefused {
                    refusal: crate::task_sync::TaskSyncRefusal::DestinationNonUtf8Name,
                    ..
                })
            ),
            "{error:#}"
        );
        let text = error.to_string();
        assert!(
            text.contains(&format!("{operation} status check")),
            "{text}"
        );
        assert!(text.contains(expected_entry), "{text}");
        assert!(text.contains("remove or move"), "{text}");
        assert!(text.contains(&format!("retry {operation}")), "{text}");
    }

    for (raw, expected_snippet) in [
        (b"??\0".as_slice(), "??"),
        (b"!! \0".as_slice(), "!! "),
        (b"!! /\0".as_slice(), "!! /"),
        (b" M \0".as_slice(), " M "),
        (
            b"??.engram/tasks/a.json\0".as_slice(),
            "??.engram/tasks/a.json",
        ),
        (
            b"?? .engram/tasks/a.json".as_slice(),
            "?? .engram/tasks/a.json",
        ),
    ] {
        let malformed = parse_folder_status_records(raw, false, true, "export")
            .expect_err("malformed or unterminated status record must refuse");
        let text = malformed.to_string();
        assert!(text.contains("export status check"), "{text}");
        assert!(text.contains(expected_snippet), "{text}");
        assert!(text.contains("git status"), "{text}");
        assert!(text.contains("retry export"), "{text}");
    }

    let mut long_unterminated = Vec::new();
    for i in 0..16 {
        long_unterminated
            .extend_from_slice(format!(" M .engram/tasks/task-{i:02}.json\0").as_bytes());
    }
    assert!(long_unterminated.len() > MAX_MALFORMED_RECORD_DISPLAY_BYTES);
    long_unterminated.extend_from_slice(b"?? .engram/tasks/trailing-unterminated.json");
    let long_err = parse_folder_status_records(&long_unterminated, false, true, "export")
        .expect_err("long unterminated status listing must refuse with offending tail");
    let long_text = long_err.to_string();
    assert!(long_text.contains("export status check"), "{long_text}");
    assert!(
        long_text.contains("?? .engram/tasks/trailing-unterminated.json"),
        "{long_text}"
    );
    assert!(long_text.contains("git status"), "{long_text}");
}

#[test]
fn data_path_and_committed_inventory_checks_refuse_non_utf8_paths_with_check_and_remedy() {
    let commit = "0123456789abcdef0123456789abcdef01234567";
    let tree_oid = "fedcba9876543210fedcba9876543210fedcba98";

    let inventory_error = check_paths(b".engram/tasks/bad-\xff.json\0")
        .expect_err("non-UTF-8 path inventory entry must refuse");
    assert!(
        matches!(
            inventory_error.downcast_ref::<crate::storage::StoreError>(),
            Some(crate::storage::StoreError::TaskSyncRefused {
                refusal: crate::task_sync::TaskSyncRefusal::DestinationNonUtf8Name,
                ..
            })
        ),
        "{inventory_error:#}"
    );
    let inventory_text = inventory_error.to_string();
    assert!(
        inventory_text.contains("data worktree path inventory check"),
        "{inventory_text}"
    );
    assert!(
        inventory_text.contains(".engram/tasks/bad-\\xff.json"),
        "{inventory_text}"
    );
    assert!(
        inventory_text.contains("remove or move"),
        "{inventory_text}"
    );

    let unterminated_inventory = check_paths(b".engram/tasks/a.json")
        .expect_err("unterminated data path inventory must refuse");
    let unterminated_text = unterminated_inventory.to_string();
    assert!(
        unterminated_text.contains("data worktree path inventory check"),
        "{unterminated_text}"
    );
    assert!(
        unterminated_text.contains(".engram/tasks/a.json"),
        "{unterminated_text}"
    );
    assert!(
        unterminated_text.contains("git status"),
        "{unterminated_text}"
    );

    let committed_error = parse_committed_ls_tree_record(
        b"100644 blob 0123456789abcdef0123456789abcdef01234567     12\t.engram/tasks/bad-\xff.json",
        "committed task inventory check",
        commit,
        true,
        "inspect commit 0123456789abcdef0123456789abcdef01234567 with git ls-tree; rename or remove the non-UTF-8 entry, then retry",
    )
    .expect_err("non-UTF-8 committed ls-tree path must refuse");
    assert!(
        matches!(
            committed_error.downcast_ref::<crate::storage::StoreError>(),
            Some(crate::storage::StoreError::TaskSyncRefused {
                refusal: crate::task_sync::TaskSyncRefusal::DestinationNonUtf8Name,
                ..
            })
        ),
        "{committed_error:#}"
    );
    let committed_text = committed_error.to_string();
    assert!(
        committed_text.contains("committed task inventory check"),
        "{committed_text}"
    );
    assert!(
        committed_text.contains(".engram/tasks/bad-\\xff.json"),
        "{committed_text}"
    );
    assert!(
        committed_text.contains("rename or remove"),
        "{committed_text}"
    );

    for (raw, expected_snippet) in [
        (
            b"100644 blob 0123456789abcdef0123456789abcdef01234567 12".as_slice(),
            "100644 blob",
        ),
        (b"\t.engram/tasks/a.json".as_slice(), ".engram/tasks/a.json"),
        (
            b"100644 blob 0123456789abcdef0123456789abcdef01234567     12\t".as_slice(),
            "100644 blob",
        ),
        (
            b"100644\t.engram/.gitignore".as_slice(),
            ".engram/.gitignore",
        ),
        (
            b"100644 blob 0123456789abcdef0123456789abcdef01234567\t.engram/.gitignore".as_slice(),
            ".engram/.gitignore",
        ),
        (
            b"100644 blob 0123456789abcdef0123456789abcdef01234567 badsize\t.engram/.gitignore"
                .as_slice(),
            "badsize",
        ),
        (
            b"100644 tree 0123456789abcdef0123456789abcdef01234567 -\t.engram/.gitignore"
                .as_slice(),
            "100644 tree",
        ),
        (
            b"999999 blob 0123456789abcdef0123456789abcdef01234567 12\t.engram/.gitignore"
                .as_slice(),
            "999999 blob",
        ),
    ] {
        let err = parse_committed_ls_tree_record(
            raw,
            "committed policy inventory check",
            commit,
            true,
            "retry",
        )
        .expect_err("malformed ls-tree record must refuse");
        let text = err.to_string();
        assert!(text.contains("committed policy inventory check"), "{text}");
        assert!(text.contains(commit), "{text}");
        assert!(text.contains(expected_snippet), "{text}");
        assert!(text.contains("git ls-tree"), "{text}");
    }

    let valid_tree = parse_committed_ls_tree_record(
        b"040000 tree 0123456789abcdef0123456789abcdef01234567 -\t.engram/memories",
        "committed policy inventory check",
        commit,
        true,
        "retry",
    )
    .expect("well-formed non-blob long ls-tree record must parse");
    assert_eq!(valid_tree.kind, "tree");
    assert_eq!(valid_tree.size, None);

    let unterminated_listing = split_nul_terminated_listing(
        b"100644 blob 0123456789abcdef0123456789abcdef01234567     12\t.engram/project.json",
        "committed policy inventory check",
        commit,
    )
    .expect_err("unterminated ls-tree listing must refuse");
    assert!(
        unterminated_listing
            .to_string()
            .contains("committed policy inventory check")
            && unterminated_listing.to_string().contains(commit)
            && unterminated_listing.to_string().contains("git ls-tree"),
        "{unterminated_listing:#}"
    );

    let mut raw_tree = Vec::new();
    raw_tree.extend_from_slice(b"100644 bad-\xff.json\0");
    raw_tree.extend_from_slice(&[0xab; 20]);
    let raw_tree_err = visit_raw_git_tree_entries(
        commit,
        tree_oid,
        "memories/key",
        &raw_tree,
        20,
        |_, _, _| Ok(()),
    )
    .expect_err("non-UTF-8 raw Git tree entry must refuse with full path and revision");
    assert!(
        matches!(
            raw_tree_err.downcast_ref::<crate::storage::StoreError>(),
            Some(crate::storage::StoreError::TaskSyncRefused {
                refusal: crate::task_sync::TaskSyncRefusal::DestinationNonUtf8Name,
                ..
            })
        ),
        "{raw_tree_err:#}"
    );
    let raw_tree_text = raw_tree_err.to_string();
    assert!(raw_tree_text.contains(commit), "{raw_tree_text}");
    assert!(raw_tree_text.contains(tree_oid), "{raw_tree_text}");
    assert!(
        raw_tree_text.contains(".engram/memories/key/bad-\\xff.json"),
        "{raw_tree_text}"
    );
    assert!(
        raw_tree_text.contains("clean data-branch history"),
        "{raw_tree_text}"
    );

    let malformed_tree_err = visit_raw_git_tree_entries(
        commit,
        tree_oid,
        "tasks",
        b"100644missing-space",
        20,
        |_, _, _| Ok(()),
    )
    .expect_err("malformed raw Git tree entry must refuse with check and fsck remedy");
    let malformed_tree_text = malformed_tree_err.to_string();
    assert!(
        malformed_tree_text.contains(commit),
        "{malformed_tree_text}"
    );
    assert!(
        malformed_tree_text.contains(tree_oid),
        "{malformed_tree_text}"
    );
    assert!(
        malformed_tree_text.contains("100644missing-space"),
        "{malformed_tree_text}"
    );
    assert!(
        malformed_tree_text.contains("git fsck"),
        "{malformed_tree_text}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn linux_folder_export_changes_admitted_refuses_untracked_non_utf8_task_filename() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let fixture = Fixture::new();
    fs::create_dir_all(fixture.data.join(".engram/tasks")).unwrap();
    fs::write(fixture.data.join(".engram/project.json"), "{}\n").unwrap();
    run(&fixture.data, &["add", ".engram/project.json"]);
    run(&fixture.data, &["commit", "-m", "Seed data"]);

    let admitted = DataWorktree::observe(&fixture.code, &fixture.data, "engram-data").unwrap();
    let bad_path = fixture
        .data
        .join(".engram/tasks")
        .join(OsStr::from_bytes(b"bad-\xff.json"));
    fs::write(&bad_path, "{}\n").unwrap();

    let error = admitted
        .folder_export_changes_admitted(true)
        .expect_err("untracked non-UTF-8 task filename must refuse");
    assert!(
        matches!(
            error.downcast_ref::<crate::storage::StoreError>(),
            Some(crate::storage::StoreError::TaskSyncRefused {
                refusal: crate::task_sync::TaskSyncRefusal::DestinationNonUtf8Name,
                ..
            })
        ),
        "{error:#}"
    );
    let text = error.to_string();
    assert!(text.contains("export status check"), "{text}");
    assert!(text.contains(".engram/tasks/bad-\\xff.json"), "{text}");
    assert!(text.contains("remove or move"), "{text}");
    assert!(text.contains("retry export"), "{text}");
}
