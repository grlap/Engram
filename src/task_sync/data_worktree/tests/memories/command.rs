use super::*;
use crate::task_sync::data_worktree::{CommandRead, ReadSelection};

fn admit_command(fixture: &Fixture) -> Result<CommandRead> {
    CommandRead::observe_project(
        &fixture.code.join(".engram-project"),
        &ProjectId("data/fixture".into()),
        "engram-data",
    )
}

#[track_caller]
fn assert_head_changed<T: std::fmt::Debug>(result: Result<T>) {
    let error = result.unwrap_err();
    let message = format!("{error:#}");
    assert!(
        message.contains("HEAD changed since observation"),
        "{message}"
    );
}

#[test]
fn command_read_selection_never_bypasses_the_write_owner_after_head_moves() {
    let (fixture, _) = fixture();
    run(&fixture.data, &["add", ".engram"]);
    run(&fixture.data, &["commit", "-m", "Record selected data"]);
    let selected = BTreeMap::from([("rule".into(), history("must not publish", None))]);
    let selection = admit_command(&fixture).unwrap();
    let data = selection.worktree();
    let held = memories::directory::publication_lock(data).unwrap();
    let project = ProjectId("data/fixture".into());
    let basis = memories::directory::committed(&selection, &project).unwrap();
    run(
        &fixture.data,
        &["commit", "--allow-empty", "-m", "Competing data head"],
    );
    let competing_head = run(&fixture.data, &["rev-parse", "HEAD"]);
    let index = fs::read(data.git_directory.join("index")).unwrap();
    // Standalone readers still enforce their admission contract on stale HEAD.
    assert_head_changed(memories::directory::committed(data, &project));
    assert_head_changed(memories::directory::preflight_component(
        data, &basis, &selected, false, &project, None,
    ));
    // Write owners still refuse a stale selection before touching any file.
    assert_head_changed(memories::directory::write_locked(
        data, &basis, &selected, false, &held,
    ));
    assert_head_changed(memories::directory::write_admitted(
        data, &basis, &selected, false, &held, &project, 0,
    ));
    // Even if on-disk memory files also differ after HEAD moved, write_admitted
    // reports HEAD drift first rather than misleading component-changed advice.
    fs::create_dir_all(fixture.data.join(".engram/memories/foreign")).unwrap();
    fs::write(
        fixture.data.join(".engram/memories/foreign/head.json"),
        "{not-json",
    )
    .unwrap();
    assert_head_changed(memories::directory::write_admitted(
        data, &basis, &selected, false, &held, &project, 0,
    ));
    assert_eq!(run(&fixture.data, &["rev-parse", "HEAD"]), competing_head);
    assert_eq!(fs::read(data.git_directory.join("index")).unwrap(), index);
    assert!(!fixture.data.join(".engram/memories/rule").exists());
}

#[test]
fn command_reads_refuse_another_folder_and_uncommitted_policy() {
    let (fixture, _) = fixture();
    run(&fixture.data, &["add", ".engram"]);
    run(&fixture.data, &["commit", "-m", "Record memory policy"]);
    let selection = admit_command(&fixture).unwrap();
    assert!(
        selection
            .select_folder(&fixture.code.join(".engram"))
            .is_err()
    );
    assert!(
        selection
            .select_folder(&fixture.data.join("../.engram"))
            .is_err()
    );
    fs::write(fixture.data.join(".engram/.gitignore"), "changed policy\n").unwrap();
    let selected = BTreeMap::from([("rule".into(), history("preserved", None))]);
    let error = memories::directory::preflight_component(
        &selection,
        &BTreeMap::new(),
        &selected,
        false,
        &ProjectId("data/fixture".into()),
        None,
    )
    .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("memory_ignore_policy_uncommitted"),
        "{error:#}"
    );
    assert!(!fixture.data.join(".engram/memories").exists());
}

#[test]
fn enable_memory_profile_refuses_stale_head_before_staging_and_recovery_preflight_respects_scope() {
    let fixture = Fixture::new();
    let data = DataWorktree::observe(&fixture.code, &fixture.data, "engram-data").unwrap();
    let tree = task_sync::TaskTree {
        project: task_sync::ProjectDocument {
            format: task_sync::FORMAT.into(),
            project_id: ProjectId("data/fixture".into()),
            notes_included: false,
        },
        tasks: Vec::new(),
    };
    task_sync::directory::write_data_folder(
        &data,
        &tree,
        &task_sync::progress::ExportProfile {
            include_notes: false,
            origin_machine: None,
        },
    )
    .unwrap();
    run(&fixture.data, &["add", ".engram"]);
    run(&fixture.data, &["commit", "-m", "Seed task envelope"]);
    let selection = admit_command(&fixture).unwrap();
    let admitted = selection.worktree();
    let held = memories::directory::publication_lock(admitted).unwrap();
    let retained = fixture.code.parent().unwrap().join("retained-basis");
    fs::create_dir_all(&retained).unwrap();
    let envelope_before = fs::read(fixture.data.join(".engram/project.json")).unwrap();
    fs::write(retained.join("project.json"), &envelope_before).unwrap();

    // Advance HEAD with an empty commit that leaves project.json unchanged.
    run(
        &fixture.data,
        &["commit", "--allow-empty", "-m", "Competing head"],
    );

    // enable_memory_profile must still refuse the stale HEAD before creating
    // any `.pending` file or replacing `project.json`.
    assert_head_changed(task_sync::directory::enable_memory_profile(admitted));
    assert_eq!(
        fs::read(fixture.data.join(".engram/project.json")).unwrap(),
        envelope_before
    );
    let pending_left: Vec<_> = fs::read_dir(fixture.data.join(".engram"))
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_string_lossy().ends_with(".pending"))
        .collect();
    assert!(
        pending_left.is_empty(),
        "stale enable_memory_profile must leave no .pending staging file: {pending_left:?}"
    );

    // Standalone validate_memory_profile_staging_locked still enforces HEAD
    // drift refusal, whereas the command's admitted read scope skips redundant
    // read-phase revalidation (leaving final guards to clear/write owners).
    assert_head_changed(
        task_sync::directory::validate_memory_profile_staging_locked(admitted, &retained, &held),
    );
    task_sync::directory::validate_memory_profile_staging_locked(&selection, &retained, &held)
        .unwrap();
    assert_head_changed(task_sync::directory::clear_memory_profile_staging_locked(
        admitted, &retained, &held,
    ));
}
