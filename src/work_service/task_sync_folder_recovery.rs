//! One export or import at a time on a data worktree, and an export
//! interrupted after recording its head: finished by the next export or
//! import over the folder it was planned against, refused over a folder that
//! changed since. Unowned journals are left for explicit operator recovery.

use std::{collections::BTreeMap, fs};

use super::task_sync_folder_counts::{Exchange, counted_queries, profile, run};
use crate::task_sync::directory::{ExportParent, FolderWrite};

fn now() -> chrono::DateTime<chrono::Utc> {
    chrono::Utc::now()
}

fn owned_write(
    service: &super::LocalWorkService,
    data: &crate::task_sync::data_worktree::DataWorktree,
) -> Option<FolderWrite> {
    FolderWrite::pending(data, Some(&service.folder_write_owner().unwrap())).unwrap()
}

fn assert_basis_refusal(error: &anyhow::Error, remedy: &str) {
    assert!(
        matches!(
            error.downcast_ref::<crate::storage::StoreError>(),
            Some(crate::storage::StoreError::TaskSyncRefused {
                refusal: crate::task_sync::TaskSyncRefusal::IncrementalBasisUnavailable,
                ..
            })
        ),
        "{error:#}"
    );
    assert!(format!("{error:#}").contains(remedy), "{error:#}");
}

fn assert_writer_tip_move_keeps_publication<T>(
    exchange: &Exchange,
    data: &crate::task_sync::data_worktree::DataWorktree,
    apply: impl FnOnce() -> anyhow::Result<T>,
) {
    let service = &exchange.a.service;
    let proof = owned_write(service, data).unwrap();
    let head = service.task_sync_folder_head(&profile(), now()).unwrap();
    let journal = proof.retained_bytes(data).unwrap();
    let folder = data.checkout.join(".engram");
    let files = preimages(&folder, proof.files.keys());
    let checkout = data.checkout.clone();
    let mut moved = false;
    let refused = crate::storage::with_writer_admission_test_policy(
        None,
        move || {
            if !moved {
                run(
                    &checkout,
                    &[
                        "commit",
                        "--allow-empty",
                        "-m",
                        "Move during writer admission",
                    ],
                );
                moved = true;
            }
        },
        apply,
    )
    .err()
    .expect("a moved tip refuses the write");
    assert_basis_refusal(&refused, "HEAD changed since observation");
    assert!(refused.to_string().contains("rerun import at the new tip"));
    assert_ne!(exchange.data().head_commit(), data.head_commit());
    assert_eq!(
        service.task_sync_folder_head(&profile(), now()).unwrap(),
        head
    );
    assert_eq!(proof.retained_bytes(data).unwrap(), journal);
    assert_eq!(preimages(&folder, proof.files.keys()), files);
}

fn combined_export() -> super::FolderMemoryExport<'static> {
    static SELECTED: BTreeMap<String, crate::task_sync::memories::KeyHistory> = BTreeMap::new();
    static RESOLUTIONS: BTreeMap<String, crate::task_sync::memories::ImportOptions> =
        BTreeMap::new();
    super::FolderMemoryExport {
        selected: &SELECTED,
        resolutions: &RESOLUTIONS,
        recovery_basis_matches: None,
        admit: Box::new(|_| {
            Ok(super::FolderMemoryAdmission {
                bytes: 0,
                files: BTreeMap::new(),
                clear_capability_staging: None,
                publish: Box::new(|_| Ok(())),
            })
        }),
    }
}

/// A path spelled as Git accepts it in configuration: Git cannot open a
/// Windows verbatim (`\\?\`) path as an exclude file.
fn git_path(path: &std::path::Path) -> String {
    crate::task_sync::git::plain_path(path)
        .and_then(|plain| plain.to_str().map(str::to_owned))
        .expect("test paths have a plain Git spelling")
}

/// Each path's content fingerprint as the folder holds it now.
fn preimages<'a>(
    folder: &std::path::Path,
    paths: impl Iterator<Item = &'a String>,
) -> BTreeMap<String, Option<String>> {
    paths
        .map(|path| {
            let bytes = fs::read(folder.join(path)).ok();
            (
                path.clone(),
                bytes.map(|bytes| crate::ObjectId::from_canonical_bytes(&bytes).to_string()),
            )
        })
        .collect()
}

#[test]
fn a_running_export_or_import_refuses_another_on_the_same_data_worktree() {
    let (exchange, peer) = Exchange::with_peer(3);
    let data = exchange.data();
    let held = super::task_sync_folder_export::lock_folder(&data).unwrap();
    let export = exchange
        .a
        .service
        .export_task_sync_data_folder(&data, &profile(), false, None, now())
        .unwrap_err();
    let import = peer
        .service
        .import_task_sync_data_folder(&data, None, false, false, None, now())
        .unwrap_err();
    for refusal in [export, import] {
        assert!(
            format!("{refusal:#}").contains("another task-sync export or import is running"),
            "{refusal:#}"
        );
    }
    drop(held);
    let receipt = exchange
        .a
        .service
        .export_task_sync_data_folder(&data, &profile(), false, None, now())
        .unwrap();
    assert_eq!(receipt.route, "unchanged");
}

#[test]
fn an_owned_interrupted_export_refuses_an_edit_and_finishes_at_its_parent() {
    let exchange = Exchange::new(4);
    let ids = exchange.ids();
    let a = &exchange.a;
    let data = exchange.data();
    a.rename(&ids[..1], "edited on A");
    let receipt = a
        .service
        .export_task_sync_data_folder(&data, &profile(), false, None, now())
        .unwrap();
    assert_eq!((receipt.route, receipt.written), ("incremental", 1));

    // The publication as it stood once its head was recorded: the journal
    // retained, the folder still the commit it was planned against.
    let folder = exchange.checkout.join(".engram");
    let edited = format!("tasks/{}.json", ids[0].0);
    let mut interrupted = owned_write(&a.service, &data).unwrap();
    let exported = interrupted.files[&edited].clone();
    exchange.git(&["restore", "--", ".engram"]);
    interrupted.published = false;
    interrupted.retain(&data).unwrap();

    let head = a.service.task_sync_folder_head(&profile(), now()).unwrap();
    let journal = interrupted.retained_bytes(&data).unwrap();
    let preimages_before = preimages(&folder, interrupted.files.keys());
    let mut combined = combined_export();
    combined.admit = Box::new(|_| panic!("a combined command must refuse before admission"));
    let refused = a
        .service
        .export_task_sync_data_folder(&data, &profile(), false, Some(combined), now())
        .unwrap_err();
    assert_basis_refusal(&refused, "without --include-memories");
    assert_eq!(interrupted.retained_bytes(&data).unwrap(), journal);
    assert_eq!(
        preimages(&folder, interrupted.files.keys()),
        preimages_before
    );
    assert_eq!(
        a.service.task_sync_folder_head(&profile(), now()).unwrap(),
        head
    );

    // A later edit to a file the journal writes is never overwritten: the
    // import refuses and keeps the journal.
    let target = folder.join(&edited);
    let original = fs::read(&target).unwrap();
    fs::write(&target, b"{}").unwrap();
    let refusal = a
        .service
        .import_task_sync_data_folder(&data, None, false, false, None, now())
        .unwrap_err();
    assert!(
        format!("{refusal:#}").contains("changed after this export was planned"),
        "{refusal:#}"
    );
    assert_eq!(fs::read(&target).unwrap(), b"{}");
    assert_eq!(owned_write(&a.service, &data), Some(interrupted));

    // Back at its preimage, the next export finishes it.
    fs::write(&target, original).unwrap();
    let receipt = a
        .service
        .export_task_sync_data_folder(&data, &profile(), false, None, now())
        .unwrap();
    assert_eq!(receipt.route, "unchanged");
    assert_eq!(
        fs::read_to_string(folder.join(&edited)).ok(),
        exported,
        "the interrupted export's file is written"
    );
    assert!(owned_write(&a.service, &data).unwrap().published);
    let parent = data.head_commit().unwrap().to_owned();
    exchange.commit("Edit one task on A");
    let data = exchange.data();
    let completed = owned_write(&a.service, &data).unwrap();
    let mut unfinished = completed.clone();
    unfinished.published = false;
    unfinished.retain(&data).unwrap();
    let refused = a
        .service
        .export_task_sync_data_folder(&data, &profile(), false, None, now())
        .unwrap_err();
    assert_basis_refusal(
        &refused,
        &format!("restore the original basis at data commit {parent}"),
    );
    assert_eq!(owned_write(&a.service, &data).as_ref(), Some(&unfinished));
    completed.retain(&data).unwrap();
    let receipt = a
        .service
        .import_task_sync_data_folder(&data, None, false, false, None, now())
        .unwrap();
    assert_eq!(receipt.route, "unchanged");
    assert!(owned_write(&a.service, &data).is_none());
}

#[test]
fn an_existing_envelope_conflict_refuses_replay_before_any_task_effect() {
    let exchange = Exchange::unborn(1);
    let service = &exchange.a.service;
    crate::task_sync::directory::write_data_folder(&exchange.data(), &exchange.tree, &profile())
        .unwrap();
    exchange.commit("Publish another store's planning");
    let added = exchange.a.add("replacement task");
    let data = exchange.data();
    service
        .export_task_sync_data_folder(&data, &profile(), true, None, now())
        .unwrap();

    let folder = exchange.checkout.join(".engram");
    let replacement_path = format!("tasks/{}.json", added.0);
    let removed_path = format!("tasks/{}.json", exchange.ids()[0].0);
    let replacement = folder.join(&replacement_path);
    let removed = folder.join(&removed_path);
    let envelope = folder.join("project.json");
    let mut interrupted = owned_write(service, &data).unwrap();
    assert_eq!(interrupted.files[&removed_path], None);
    assert!(interrupted.files[&replacement_path].is_some());
    // Recreate the state just after recording the write, with a conflicting
    // envelope already on disk when recovery begins.
    exchange.git(&["restore", "--worktree", "--", ".engram"]);
    fs::remove_file(&replacement).unwrap();
    interrupted.published = false;
    interrupted.retain(&data).unwrap();
    let conflict = [fs::read(&envelope).unwrap(), b"\n ".to_vec()].concat();
    fs::write(&envelope, &conflict).unwrap();
    let original = fs::read(&removed).unwrap();
    let head = service.task_sync_folder_head(&profile(), now()).unwrap();

    for export in [true, false] {
        let error = if export {
            service
                .export_task_sync_data_folder(&data, &profile(), false, None, now())
                .unwrap_err()
        } else {
            service
                .import_task_sync_data_folder(
                    &data,
                    Some(&crate::task_sync::directory::DestinationBasis::Empty),
                    false,
                    false,
                    None,
                    now(),
                )
                .unwrap_err()
        };
        assert_basis_refusal(&error, "project.json changed after this export was planned");
        assert_eq!(fs::read(&removed).unwrap(), original);
        assert!(!replacement.exists());
        assert_eq!(fs::read(&envelope).unwrap(), conflict);
        assert_eq!(owned_write(service, &data).as_ref(), Some(&interrupted));
        assert_eq!(
            service.task_sync_folder_head(&profile(), now()).unwrap(),
            head
        );
    }
}

#[test]
fn identical_heads_in_two_stores_do_not_authorize_unowned_journal_replay() {
    let exchange = Exchange::unborn(0);
    let peer = exchange.new_peer();
    let data = exchange.data();
    let a = &exchange.a.service;
    let b = &peer.service;
    a.export_task_sync_data_folder(&data, &profile(), false, None, now())
        .unwrap();
    let (_, head) = a.task_sync_folder_head(&profile(), now()).unwrap().unwrap();
    b.record_task_sync_folder_head(&head, now()).unwrap();
    let before = b.task_sync_folder_head(&profile(), now()).unwrap();
    let mut unowned = owned_write(a, &data).unwrap();
    unowned.owner = None;
    unowned.parent = None;
    unowned.published = false;
    unowned.retain(&data).unwrap();
    let folder = exchange.checkout.join(".engram");
    let envelope = fs::read(folder.join("project.json")).unwrap();

    let export = b
        .export_task_sync_data_folder(&data, &profile(), false, None, now())
        .unwrap_err();
    let import = b
        .import_task_sync_data_folder(&data, None, false, false, None, now())
        .unwrap_err();
    for error in [export, import] {
        assert_basis_refusal(&error, "engram-task-sync-folder-write.json");
        assert!(format!("{error:#}").contains("originating store and build"));
    }
    assert_eq!(b.task_sync_folder_head(&profile(), now()).unwrap(), before);
    assert_eq!(fs::read(folder.join("project.json")).unwrap(), envelope);
    assert_eq!(
        FolderWrite::pending(&data, None).unwrap(),
        Some(unowned.clone())
    );

    peer.add("new planning on the second store");
    b.export_task_sync_data_folder(&data, &profile(), true, None, now())
        .unwrap();
    assert_eq!(FolderWrite::pending(&data, None).unwrap(), Some(unowned));
}

fn assert_refused(
    error: &anyhow::Error,
    expected: crate::task_sync::TaskSyncRefusal,
    reason: &str,
) {
    assert!(
        matches!(
            error.downcast_ref::<crate::storage::StoreError>(),
            Some(crate::storage::StoreError::TaskSyncRefused { refusal, .. }) if *refusal == expected
        ),
        "{error:#}"
    );
    assert!(format!("{error:#}").contains(reason), "{error:#}");
}

#[test]
fn a_modified_or_untracked_task_file_is_refused_and_kept() {
    use crate::task_sync::TaskSyncRefusal::{CommitContextRequired, IncrementalBasisUnavailable};
    let (exchange, peer) = Exchange::with_peer(3);
    let ids = exchange.ids();
    // A tracked task file edited in place, then a task file Git does not track.
    let tracked = format!(".engram/tasks/{}.json", ids[0].0);
    let untracked = format!(".engram/tasks/{}.json", crate::WorkId::new().0);
    let modified = exchange.checkout.join(&tracked);
    let mut edited = fs::read_to_string(&modified).unwrap();
    edited.push('\n');
    let original = fs::read_to_string(&modified).unwrap();
    for (path, bytes) in [(&tracked, edited.clone()), (&untracked, original.clone())] {
        fs::write(exchange.checkout.join(path), &bytes).unwrap();
        let data = exchange.data();
        assert!(data.folder_changes().unwrap().contains(path));
        let export = exchange
            .a
            .service
            .export_task_sync_data_folder(&data, &profile(), false, None, now())
            .unwrap_err();
        assert_refused(&export, IncrementalBasisUnavailable, "uncommitted changes");
        let import = peer
            .service
            .import_task_sync_data_folder(&data, None, false, false, None, now())
            .unwrap_err();
        assert_refused(&import, CommitContextRequired, "commit the merged folder");
        // Nothing overwrote or removed the loose file.
        assert_eq!(
            fs::read_to_string(exchange.checkout.join(path)).unwrap(),
            bytes
        );
        if path == &tracked {
            fs::write(&modified, &original).unwrap();
        }
    }
}

#[test]
fn an_ignored_task_file_is_not_listed_and_is_left_in_place() {
    let exchange = Exchange::new(3);
    let committed = exchange.data().committed_folder().unwrap();
    assert!(committed.is_some());
    // A rule outside the folder ignores a loose task file at a canonical path.
    // Only Git's own change report is read, so the rule is trusted as set.
    let path = format!(".engram/tasks/{}.json", crate::WorkId::new().0);
    let excludes = exchange.data().git_directory.join("folder-excludes");
    fs::write(&excludes, format!("/{path}\n")).unwrap();
    exchange.git(&["config", "core.excludesFile", &git_path(&excludes)]);
    let first = format!(".engram/tasks/{}.json", exchange.ids()[0].0);
    fs::copy(exchange.checkout.join(first), exchange.checkout.join(&path)).unwrap();
    let bytes = fs::read(exchange.checkout.join(&path)).unwrap();
    let data = exchange.data();
    assert!(!data.folder_changes().unwrap().contains(&path));
    assert_eq!(data.committed_folder().unwrap(), committed);
    assert_eq!(fs::read(exchange.checkout.join(&path)).unwrap(), bytes);
}

#[test]
fn an_export_never_writes_a_task_file_an_ignore_rule_would_leave_uncommitted() {
    let exchange = Exchange::new(3);
    let a = &exchange.a;
    // An operator rule outside the folder matches every task file.
    let excludes = exchange.data().git_directory.join("folder-excludes");
    fs::write(&excludes, "/.engram/tasks/*.json\n").unwrap();
    exchange.git(&["config", "core.excludesFile", &git_path(&excludes)]);
    // A tracked task file is not subject to ignore rules: its edit exports
    // and commits as usual.
    a.rename(&exchange.ids()[..1], "edited on A");
    let receipt = a
        .service
        .export_task_sync_data_folder(&exchange.data(), &profile(), false, None, now())
        .unwrap();
    assert_eq!((receipt.route, receipt.written), ("incremental", 1));
    exchange.commit("Publish the edit");
    // A new task file would be left out of `git add`, so the export refuses
    // before writing it, naming the rule.
    let added = a.add("added on A");
    let path = exchange
        .checkout
        .join(".engram/tasks")
        .join(format!("{}.json", added.0));
    let data = exchange.data();
    let head = a.service.task_sync_folder_head(&profile(), now()).unwrap();
    let journal = owned_write(&a.service, &data);
    let refused = a
        .service
        .export_task_sync_data_folder(&data, &profile(), false, None, now())
        .unwrap_err();
    assert_refused(
        &refused,
        crate::task_sync::TaskSyncRefusal::TaskIgnorePolicyExcludesFile,
        "/.engram/tasks/*.json",
    );
    assert!(!path.exists());
    // Refused before the export was recorded: the head and the retained
    // journal are as they were, so nothing new is left to replay.
    assert_eq!(
        a.service.task_sync_folder_head(&profile(), now()).unwrap(),
        head
    );
    assert_eq!(owned_write(&a.service, &data), journal);
}

#[test]
fn an_export_never_adopts_a_commit_whose_root_holds_a_file_outside_the_folder() {
    let exchange = Exchange::unborn(0);
    // The data branch starts with a commit holding a file beside `.engram/`.
    fs::write(exchange.checkout.join("foreign.rs"), b"not task data\n").unwrap();
    exchange.git(&["add", "--", "foreign.rs"]);
    exchange.git(&["commit", "-m", "Commit a file outside the folder"]);
    let a = &exchange.a;
    a.add("local planning");
    a.service
        .export_task_sync_data_folder(&exchange.data(), &profile(), false, None, now())
        .unwrap();
    // The export is committed on top; foreign.rs is inherited unchanged.
    exchange.commit("Publish the export");
    let data = exchange.data();
    let head = a.service.task_sync_folder_head(&profile(), now()).unwrap();
    let refused = a
        .service
        .export_task_sync_data_folder(&data, &profile(), false, None, now())
        .unwrap_err();
    assert!(
        format!("{refused:#}").contains("outside the .engram/"),
        "{refused:#}"
    );
    assert_eq!(
        a.service.task_sync_folder_head(&profile(), now()).unwrap(),
        head
    );
}

#[test]
fn an_incremental_import_refuses_a_commit_with_a_file_outside_the_folder() {
    let (exchange, peer) = Exchange::with_peer(3);
    // A clean descendant on the data branch with a file beside `.engram/`.
    fs::write(exchange.checkout.join("foreign.rs"), b"not task data\n").unwrap();
    exchange.git(&["add", "--", "foreign.rs"]);
    exchange.git(&["commit", "-m", "Commit a file outside the folder"]);
    let data = exchange.data();
    let head = peer
        .service
        .task_sync_folder_head(&profile(), now())
        .unwrap();
    let refused = peer
        .service
        .import_task_sync_data_folder(&data, None, false, false, None, now())
        .unwrap_err();
    assert!(
        format!("{refused:#}").contains("outside the .engram/"),
        "{refused:#}"
    );
    assert_eq!(
        peer.service
            .task_sync_folder_head(&profile(), now())
            .unwrap(),
        head
    );
}

#[test]
fn a_complete_import_refuses_a_task_file_its_commit_lacks() {
    let exchange = Exchange::unborn(3);
    let data = exchange.data();
    crate::task_sync::directory::write_data_folder(&data, &exchange.tree, &profile()).unwrap();
    exchange.commit("Publish the shared planning");
    // One task file leaves the commit but stays on disk, where an operator
    // rule hides it from Git status.
    let path = format!(".engram/tasks/{}.json", exchange.ids()[0].0);
    let excludes = exchange.data().git_directory.join("folder-excludes");
    fs::write(&excludes, format!("/{path}\n")).unwrap();
    exchange.git(&["config", "core.excludesFile", &git_path(&excludes)]);
    exchange.git(&["rm", "--cached", "--quiet", "--", &path]);
    exchange.git(&["commit", "-m", "Drop one task from the commit"]);
    let data = exchange.data();
    assert!(data.committed_folder().unwrap().is_some());
    let head = exchange
        .a
        .service
        .task_sync_folder_head(&profile(), now())
        .unwrap();
    let refused = exchange
        .a
        .service
        .import_task_sync_data_folder(
            &data,
            Some(&crate::task_sync::directory::DestinationBasis::Empty),
            false,
            false,
            None,
            now(),
        )
        .unwrap_err();
    assert_refused(
        &refused,
        crate::task_sync::TaskSyncRefusal::CommitContextRequired,
        "differ from its commit",
    );
    assert_eq!(
        exchange
            .a
            .service
            .task_sync_folder_head(&profile(), now())
            .unwrap(),
        head
    );
    assert!(exchange.checkout.join(&path).exists());
}

#[test]
fn an_addition_whose_id_another_project_holds_refuses_the_incremental_import_and_names_the_rebuild()
{
    use super::task_sync_folder_counts::document;
    use crate::storage::TaskSyncTaskStatus::{Applied, Held, Refused};
    let exchange = Exchange::new(1);
    let a = &exchange.a;
    // This host publishes an export of its own, whose basis the rebuild
    // takes later.
    let _own = a.add("Own on A");
    a.service
        .export_task_sync_data_folder(&exchange.data(), &profile(), false, None, now())
        .unwrap();
    let basis = crate::task_sync::directory::read_folder_basis(
        &exchange.checkout.join(".engram/project.json"),
    )
    .unwrap();
    exchange.commit("Publish a task from A");
    // Another host's commit adds a task whose id another project holds in
    // this store, a child of it, and an independent task.
    let foreign = a.add_to_project("another-project", "held by another project");
    let mut colliding = document(1);
    colliding.id = foreign;
    let mut child = document(2);
    child.parent_id = Some(foreign);
    let independent = document(3);
    let folder = exchange.checkout.join(".engram").join("tasks");
    for task in [&colliding, &child, &independent] {
        fs::write(
            folder.join(format!("{}.json", task.id.0)),
            crate::task_sync::pretty(task).unwrap(),
        )
        .unwrap();
    }
    exchange.commit("Another host adds a colliding task");
    // The incremental import refuses as a whole, in a dry run and for real,
    // naming the id, its project and the rebuild; nothing applies.
    for dry_run in [true, false] {
        let refusal = a
            .service
            .import_task_sync_data_folder(&exchange.data(), None, false, dry_run, None, now())
            .unwrap_err();
        let text = format!("{refusal:#}");
        assert!(
            text.contains(&foreign.0.to_string())
                && text.contains("another-project")
                && text.contains("--rebuild"),
            "{text}"
        );
    }
    assert!(!a.holds(independent.id));
    assert!(!a.holds(child.id));
    // The rebuild it names refuses the colliding addition, holds its child
    // and applies the rest.
    let receipt = a
        .service
        .import_task_sync_data_folder(
            &exchange.data(),
            Some(&crate::task_sync::directory::DestinationBasis::Recorded(
                Box::new(basis),
            )),
            true,
            false,
            None,
            now(),
        )
        .unwrap();
    assert_eq!(receipt.route, "rebuild");
    let decided = receipt
        .result
        .tasks
        .iter()
        .map(|task| (task.task, (task.status, task.reason.clone())))
        .collect::<BTreeMap<_, _>>();
    for (id, expected) in [
        (foreign, (Refused, Some("id_collision".to_owned()))),
        (child.id, (Held, Some("ancestor_binding".to_owned()))),
        (independent.id, (Applied, None)),
    ] {
        assert_eq!(decided.get(&id), Some(&expected), "{decided:?}");
    }
    assert_eq!(a.title(independent.id), "task 3");
    assert_eq!(a.title(foreign), "held by another project");
    let pending = |a: &super::task_sync_folder_counts::Host| {
        let (_, head) = a
            .service
            .task_sync_folder_head(&profile(), now())
            .unwrap()
            .unwrap();
        head.pending.keys().copied().collect::<Vec<_>>()
    };
    let mut held = vec![foreign, child.id];
    held.sort();
    assert_eq!(pending(a), held);
    // The rebuild holds both, so each plain import reads them again and
    // refuses while the folder carries them, naming both exits; so it does
    // once the other project's task is gone and only a task naming it stays.
    let plain = |a: &super::task_sync_folder_counts::Host| {
        a.service
            .import_task_sync_data_folder(&exchange.data(), None, false, false, None, now())
    };
    let refusal = format!("{:#}", plain(a).unwrap_err());
    assert!(
        refusal.contains(&foreign.0.to_string())
            && refusal.contains("another-project")
            && refusal.contains("Remove those tasks")
            && refusal.contains("--rebuild"),
        "{refusal}"
    );
    fs::remove_file(folder.join(format!("{}.json", foreign.0))).unwrap();
    exchange.commit("Remove another project's task from the folder");
    let refusal = format!("{:#}", plain(a).unwrap_err());
    assert!(
        refusal.contains(&format!("{}, which names {}", child.id.0, foreign.0))
            && refusal.contains("Remove those tasks")
            && refusal.contains("--rebuild"),
        "{refusal}"
    );
    assert!(!a.holds(child.id));
    // With every such task out of the folder, the incremental route imports
    // again and holds nothing.
    fs::remove_file(folder.join(format!("{}.json", child.id.0))).unwrap();
    exchange.commit("Remove the task naming it");
    assert_eq!(plain(a).unwrap().route, "incremental");
    assert_eq!(pending(a), Vec::<crate::WorkId>::new());
    assert!(!a.holds(child.id));
    assert_eq!(a.title(foreign), "held by another project");
}

#[test]
fn projection_repair_derives_the_folder_heads_feed_coverage_and_custody_index_a_store_never_held() {
    use crate::storage::{SqliteStore, StoreError};
    use rusqlite::Connection;
    let exchange = Exchange::new(3);
    exchange.a.rename(&exchange.ids()[..1], "edited on A");
    exchange
        .a
        .service
        .export_task_sync_data_folder(&exchange.data(), &profile(), false, None, now())
        .unwrap();
    // A consistent copy of a store that recorded folder heads and feed
    // coverage, then without those structures, as a store written before
    // they existed holds none of them.
    let database = exchange.a.database().with_file_name("never-held.db");
    Connection::open(exchange.a.database())
        .unwrap()
        .execute("VACUUM INTO ?1", [database.to_str().unwrap()])
        .unwrap();
    let rows = |connection: &Connection| {
        let heads = connection
            .prepare(
                "SELECT project_id, profile_key, record_id FROM work_task_sync_folder_heads
                 ORDER BY project_id, profile_key",
            )
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap()
            .collect::<Result<Vec<(String, String, String)>, _>>()
            .unwrap();
        let coverage = connection
            .prepare(
                "SELECT project_id, position FROM work_project_feed_coverage
                 ORDER BY project_id, position",
            )
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<Result<Vec<(String, i64)>, _>>()
            .unwrap();
        (heads, coverage)
    };
    let index = |connection: &Connection| {
        connection
            .query_row(
                "SELECT COUNT(*) FROM sqlite_schema
                 WHERE type = 'index' AND name = 'objects_task_sync_custody_checkpoint'",
                [],
                |row| row.get::<_, i64>(0),
            )
            .unwrap()
    };
    let before = {
        let connection = Connection::open(&database).unwrap();
        let before = rows(&connection);
        assert!(!before.0.is_empty() && !before.1.is_empty(), "{before:?}");
        assert_eq!(index(&connection), 1);
        connection
            .execute_batch(
                "DROP TABLE work_task_sync_folder_heads;
                 DROP TABLE work_project_feed_coverage;
                 DROP INDEX objects_task_sync_custody_checkpoint;",
            )
            .unwrap();
        before
    };
    // Such a store is one projection repair away from this build, never a
    // store of a different build.
    let Err(error) = SqliteStore::open(&database) else {
        panic!("a store without the projections opened without repair");
    };
    assert!(
        matches!(&error, StoreError::InvalidWorkProjection(message) if message.contains("--repair-projections")),
        "{error}"
    );
    let report = SqliteStore::repair_rebuildable_projections(&database).unwrap();
    assert!(report.is_healthy(), "{report:?}");
    drop(SqliteStore::open(&database).unwrap());
    let connection = Connection::open(&database).unwrap();
    assert_eq!(rows(&connection), before);
    assert_eq!(index(&connection), 1);
}

#[test]
fn an_incremental_export_under_another_alias_refuses_and_names_the_rebuild() {
    let exchange = Exchange::new(3);
    let ids = exchange.ids();
    let aliased = |alias: Option<&str>| crate::task_sync::progress::ExportProfile {
        origin_machine: alias.map(str::to_owned),
        ..profile()
    };
    exchange.a.rename(&ids[..1], "first");
    exchange
        .a
        .service
        .export_task_sync_data_folder(
            &exchange.data(),
            &aliased(Some("host-a")),
            false,
            None,
            now(),
        )
        .unwrap();
    exchange.commit("Export under host-a");
    exchange.a.rename(&ids[1..2], "second");
    for other in [None, Some("host-b")] {
        let refusal = exchange
            .a
            .service
            .export_task_sync_data_folder(&exchange.data(), &aliased(other), false, None, now())
            .unwrap_err();
        assert!(format!("{refusal:#}").contains("--rebuild"), "{refusal:#}");
    }
    let receipt = exchange
        .a
        .service
        .export_task_sync_data_folder(
            &exchange.data(),
            &aliased(Some("host-a")),
            false,
            None,
            now(),
        )
        .unwrap();
    assert_eq!(receipt.route, "incremental");
}

#[test]
fn an_interrupted_export_whose_starting_point_was_discarded_is_superseded_by_a_rebuild() {
    let exchange = Exchange::new(3);
    let ids = exchange.ids();
    let a = &exchange.a;
    let data = exchange.data();
    a.rename(&ids[..1], "edited on A");
    a.service
        .export_task_sync_data_folder(&data, &profile(), false, None, now())
        .unwrap();
    let folder = exchange.checkout.join(".engram");
    let edited = format!("tasks/{}.json", ids[0].0);
    let files = [edited.clone(), "project.json".to_owned()]
        .into_iter()
        .map(|path| {
            let bytes = fs::read_to_string(folder.join(&path)).unwrap();
            (path, Some(bytes))
        })
        .collect::<BTreeMap<_, _>>();
    let (_, head) = a
        .service
        .task_sync_folder_head(&profile(), now())
        .unwrap()
        .unwrap();
    // The export started from an earlier uncommitted export's bytes, which
    // were discarded since: the folder holds neither its preimage nor its
    // output, and nothing can bring that preimage back.
    exchange.git(&["restore", "--", ".engram"]);
    let mut before = preimages(&folder, files.keys());
    before.insert(
        edited.clone(),
        Some("an earlier export's discarded bytes".into()),
    );
    FolderWrite::discard(&data, Some(&a.service.folder_write_owner().unwrap())).unwrap();
    FolderWrite {
        owner: Some(a.service.folder_write_owner().unwrap()),
        head_id: None,
        parent: data
            .head_commit()
            .map(|commit| ExportParent::Commit(commit.to_owned())),
        commit_paths: None,
        published: false,
        memory_files: BTreeMap::new(),
        head: serde_json::to_value(&head).unwrap(),
        files,
        before,
    }
    .retain(&data)
    .unwrap();
    let refusal = a
        .service
        .export_task_sync_data_folder(&data, &profile(), false, None, now())
        .unwrap_err();
    assert!(
        format!("{refusal:#}").contains("changed after this export was planned"),
        "{refusal:#}"
    );
    let receipt = a
        .service
        .export_task_sync_data_folder(&data, &profile(), true, None, now())
        .unwrap();
    assert_eq!(receipt.route, "rebuild");
    assert!(owned_write(&a.service, &data).unwrap().published);
    assert!(
        fs::read_to_string(folder.join(&edited))
            .unwrap()
            .contains("edited on A")
    );
}

fn checkout_crlf(exchange: &Exchange, paths: &[&str]) {
    exchange.git(&["config", "core.autocrlf", "true"]);
    for relative in paths {
        let path = exchange.checkout.join(relative);
        let lf = run(&exchange.checkout, &["show", &format!("HEAD:{relative}")]);
        let lf = std::str::from_utf8(&lf).unwrap();
        assert!(lf.contains('\n') && !lf.contains('\r'));
        let crlf = lf.replace('\n', "\r\n");
        fs::remove_file(&path).unwrap();
        exchange.git(&["checkout", "--", relative]);
        if fs::read(&path).unwrap() == lf.as_bytes() {
            // Some checkout environments leave LF in place.
            fs::write(&path, &crlf).unwrap();
        }
        assert_eq!(fs::read(path).unwrap(), crlf.as_bytes());
    }
    assert!(
        exchange
            .data()
            .folder_changes_admitted(false)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn incremental_export_and_exact_confirmation_accept_clean_crlf_preimages() {
    let exchange = Exchange::new(2);
    let service = &exchange.a.service;
    let ids = exchange.ids();
    let selected = format!(".engram/tasks/{}.json", ids[0].0);
    let untouched = format!(".engram/tasks/{}.json", ids[1].0);
    let untouched_bytes = fs::metadata(exchange.checkout.join(&untouched))
        .unwrap()
        .len();
    assert!(!exchange.checkout.join(".engram/.gitattributes").exists());
    checkout_crlf(&exchange, &[".engram/project.json", &selected, &untouched]);
    let untouched_preimage = fs::read(exchange.checkout.join(&untouched)).unwrap();
    exchange.a.rename(&ids[..1], "renamed with CRLF checkout");

    let data = exchange.data();
    let exported = service
        .export_task_sync_data_folder(&data, &profile(), false, None, now())
        .unwrap();
    assert_eq!(
        (exported.route, exported.written, exported.removed),
        ("incremental", 1, 0)
    );
    let written = fs::read(exchange.checkout.join(&selected)).unwrap();
    let task: crate::task_sync::TaskDocument = crate::task_sync::parse(&written).unwrap();
    assert!(task.title.contains("renamed with CRLF checkout"));
    assert_eq!(
        exported.task_bytes,
        untouched_bytes + u64::try_from(written.len()).unwrap()
    );
    assert_eq!(
        fs::read(exchange.checkout.join(&untouched)).unwrap(),
        untouched_preimage
    );
    assert!(owned_write(service, &data).unwrap().published);

    exchange.commit("Publish the selected task from a CRLF checkout");
    let committed = exchange.data();
    let confirmed = service
        .export_task_sync_data_folder(&committed, &profile(), false, None, now())
        .unwrap();
    assert_eq!((confirmed.route, confirmed.written), ("unchanged", 0));
    assert_eq!(confirmed.task_bytes, exported.task_bytes);
    assert!(owned_write(service, &committed).is_none());
}

#[test]
fn a_tip_move_during_file_publication_keeps_fresh_and_replayed_writes_unfinished() {
    for replay in [false, true] {
        let exchange = Exchange::new(2);
        let service = &exchange.a.service;
        let data = exchange.data();
        let ids = exchange.ids();
        let original = data.head_commit().unwrap();
        let export = || service.export_task_sync_data_folder(&data, &profile(), false, None, now());
        exchange.a.rename(&ids[..1], "exported local task");
        if replay {
            export().unwrap();
            exchange.git(&["restore", "--", ".engram/project.json", ".engram/tasks"]);
            let mut write = owned_write(service, &data).unwrap();
            write.published = false;
            write.retain(&data).unwrap();
        }
        let checkout = exchange.checkout.clone();
        let peer_path = format!(".engram/tasks/{}.json", ids[1].0);
        let owner = service.folder_write_owner().unwrap();
        let hook_data = data.clone();
        crate::task_sync::directory::BEFORE_EXPORT_COMPLETION.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                let write = FolderWrite::pending(&hook_data, Some(&owner))
                    .unwrap()
                    .unwrap();
                assert!(!write.published);
                let file = checkout.join(&peer_path);
                let mut task: crate::task_sync::TaskDocument =
                    crate::task_sync::parse(&fs::read(&file).unwrap()).unwrap();
                task.title.push_str(" — committed during publication");
                fs::write(&file, crate::task_sync::pretty(&task).unwrap()).unwrap();
                run(
                    &checkout,
                    &["commit", "-m", "Commit another task", "--", &peer_path],
                );
            }));
        });

        let refusal = export().unwrap_err();
        assert_basis_refusal(
            &refusal,
            &format!("restore the original basis at data commit {original}"),
        );
        let moved = exchange.data();
        assert_ne!(moved.head_commit(), Some(original));
        let unfinished = owned_write(service, &moved).unwrap();
        assert!(!unfinished.published);
        assert_eq!(
            unfinished.parent,
            Some(ExportParent::Commit(original.to_owned()))
        );
        let relative = format!("tasks/{}.json", ids[0].0);
        assert_eq!(
            fs::read_to_string(moved.checkout.join(".engram").join(&relative)).unwrap(),
            *unfinished.files[&relative].as_ref().unwrap()
        );
        let (id, head) = service
            .task_sync_folder_head(&profile(), now())
            .unwrap()
            .unwrap();
        assert_eq!(unfinished.head_id, Some(id));
        assert_eq!(unfinished.head, serde_json::to_value(head).unwrap());
    }
}

#[test]
fn a_combined_export_is_unfinished_until_the_memory_writer_succeeds() {
    let exchange = Exchange::new(1);
    let a = &exchange.a;
    let export = |memory| {
        a.service.export_task_sync_data_folder(
            &exchange.data(),
            &profile(),
            false,
            Some(memory),
            now(),
        )
    };
    export(combined_export()).unwrap();
    exchange.commit("Publish the memory-capable parent");
    export(combined_export()).unwrap();
    let excludes = exchange.data().git_directory.join("pending-excludes");
    fs::write(&excludes, "/.engram/memories/*/*.pending\n").unwrap();
    exchange.git(&["config", "core.excludesFile", &git_path(&excludes)]);
    let stage_path = format!(".engram/memories/key/head-{}.pending", uuid::Uuid::new_v4());
    let staging = exchange.checkout.join(&stage_path);
    let mut interrupted = combined_export();
    interrupted.recovery_basis_matches = Some(true);
    let stage = staging.clone();
    interrupted.admit = Box::new(move |_| {
        Ok(super::FolderMemoryAdmission {
            bytes: 0,
            files: BTreeMap::new(),
            clear_capability_staging: None,
            publish: Box::new(move |_| {
                fs::create_dir_all(stage.parent().unwrap())?;
                fs::write(stage, b"{")?;
                anyhow::bail!("stop between the task and memory writers")
            }),
        })
    });
    a.rename(&exchange.ids(), "combined task edit");
    let error = export(interrupted).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("stop between the task and memory writers")
    );
    let data = exchange.data();
    let unfinished = owned_write(&a.service, &data).unwrap();
    assert!(!unfinished.published);
    let mut retry = combined_export();
    retry.recovery_basis_matches = Some(true);
    let error = export(retry).unwrap_err();
    assert_basis_refusal(
        &error,
        "export --rebuild --include-memories --memory-recovery-basis",
    );
    assert_eq!(owned_write(&a.service, &data).unwrap(), unfinished);
    assert_eq!(fs::read(&staging).unwrap(), b"{");
    exchange.git(&["check-ignore", "--", &stage_path]);
    exchange.commit("Commit only the task phase");
    let data = exchange.data();
    let before = a.service.task_sync_folder_head(&profile(), now()).unwrap();
    let journal = owned_write(&a.service, &data).unwrap();
    assert!(!journal.published);

    let error = export(combined_export()).unwrap_err();
    assert!(error.to_string().contains("--memory-recovery-basis"));
    assert_eq!(fs::read(&staging).unwrap(), b"{");
    assert_eq!(
        a.service.task_sync_folder_head(&profile(), now()).unwrap(),
        before
    );
    assert_eq!(owned_write(&a.service, &data).as_ref(), Some(&journal));

    fs::remove_file(staging).unwrap();
    assert_basis_refusal(
        &export(combined_export()).unwrap_err(),
        "restore the original basis",
    );
    assert_eq!(
        a.service.task_sync_folder_head(&profile(), now()).unwrap(),
        before
    );
    assert_eq!(owned_write(&a.service, &data).as_ref(), Some(&journal));
}

#[test]
fn a_task_published_here_and_removed_elsewhere_is_held_by_its_return_import_not_republished() {
    let exchange = Exchange::new(2);
    let a = &exchange.a;
    let added = a.add("added on A");
    let receipt = a
        .service
        .export_task_sync_data_folder(&exchange.data(), &profile(), false, None, now())
        .unwrap();
    assert_eq!((receipt.route, receipt.written), ("incremental", 1));
    exchange.commit("Add a task on A");
    // Another host removes it in a merge resolution before A imports again,
    // so the task never reached A's import baseline.
    fs::remove_file(
        exchange
            .checkout
            .join(".engram/tasks")
            .join(format!("{}.json", added.0)),
    )
    .unwrap();
    exchange.commit("Remove the task A added");
    let (_, head) = a
        .service
        .task_sync_folder_head(&profile(), now())
        .unwrap()
        .unwrap();
    assert!(
        head.exported.contains_key(&added)
            && matches!(head.disk, crate::storage::FolderDisk::Written { .. }),
        "the export recorded the file it published: {:?} {:?}",
        head.disk,
        head.exported
    );
    let receipt = a
        .service
        .import_task_sync_data_folder(&exchange.data(), None, false, false, None, now())
        .unwrap();
    assert_eq!(receipt.route, "incremental");
    assert_removal_held(a, &exchange, added, &receipt.result);
}

/// The other host's removal of `task`, a task created here and so with a run
/// here, is refused by name and held: the task stays open here, the next
/// export does not publish it again over the removal, and the next import
/// decides it again rather than refusing the whole folder.
fn assert_removal_held(
    host: &super::task_sync_folder_counts::Host,
    exchange: &Exchange,
    task: crate::WorkId,
    result: &crate::storage::TaskSyncImportResult,
) {
    assert_refused_and_held(host, task, result);
    host.service
        .export_task_sync_data_folder(&exchange.data(), &profile(), false, None, now())
        .unwrap();
    assert!(
        !exchange
            .checkout
            .join(".engram/tasks")
            .join(format!("{}.json", task.0))
            .exists(),
        "no export publishes the task again over the other host's removal"
    );
    let again = host
        .service
        .import_task_sync_data_folder(&exchange.data(), None, false, false, None, now())
        .unwrap();
    assert_eq!(again.route, "incremental");
    assert_refused_and_held(host, task, &again.result);
}

/// The import refused the other host's removal of `task` by name, and the
/// task stays open and held here.
fn assert_refused_and_held(
    host: &super::task_sync_folder_counts::Host,
    task: crate::WorkId,
    result: &crate::storage::TaskSyncImportResult,
) {
    assert!(
        result.tasks.iter().any(|entry| entry.task == task
            && entry.status == crate::storage::TaskSyncTaskStatus::Refused
            && entry.reason.as_deref() == Some("execution_history")),
        "the other host's removal is refused by name here: {result:?}"
    );
    assert_eq!(host.lifecycle(task), crate::WorkLifecycle::Open);
    let (_, head) = host
        .service
        .task_sync_folder_head(&profile(), now())
        .unwrap()
        .unwrap();
    assert!(head.pending.contains_key(&task), "{:?}", head.pending);
}

#[test]
fn an_export_requires_importing_a_reformatting_commit_first() {
    let exchange = Exchange::new(4);
    let ids = exchange.ids();
    let folder = exchange.checkout.join(".engram");
    // Another host's commit reformats one task file without changing it.
    let file = folder.join(format!("tasks/{}.json", ids[0].0));
    let text = fs::read_to_string(&file).unwrap();
    fs::write(
        &file,
        text.replacen('{', &format!("{{{}", " ".repeat(64 * 1024)), 1),
    )
    .unwrap();
    exchange.commit("Reformat one task file");
    // Equal decoded documents are insufficient proof of an own export.
    exchange.a.rename(&ids[1..2], "renamed here");
    let refusal = exchange
        .a
        .service
        .export_task_sync_data_folder(&exchange.data(), &profile(), false, None, now())
        .unwrap_err();
    assert!(format!("{refusal:#}").contains("engram task-sync import"));
    exchange
        .a
        .service
        .import_task_sync_data_folder(&exchange.data(), None, false, false, None, now())
        .unwrap();
    let receipt = exchange
        .a
        .service
        .export_task_sync_data_folder(&exchange.data(), &profile(), false, None, now())
        .unwrap();
    assert_eq!(receipt.route, "incremental");
    let (_, head) = exchange
        .a
        .service
        .task_sync_folder_head(&profile(), now())
        .unwrap()
        .unwrap();
    assert_eq!(
        head.task_bytes,
        super::task_sync_folder_export::stored_task_bytes(&folder).unwrap()
    );
}

#[test]
fn an_explicit_empty_basis_refuses_without_adopting_an_exact_export() {
    let exchange = Exchange::unborn(0);
    let a = &exchange.a;
    let service = &a.service;
    let id = a.add("nonempty local planning");
    service
        .export_task_sync_data_folder(&exchange.data(), &profile(), false, None, now())
        .unwrap();
    exchange.commit("Publish the exact initial export");
    let data = exchange.data();
    let before = service.task_sync_folder_head(&profile(), now()).unwrap();
    let mut journal = owned_write(service, &data).unwrap();
    for published in [false, true] {
        journal.published = published;
        journal.retain(&data).unwrap();
        for dry_run in [true, false] {
            let refusal = service
                .import_task_sync_data_folder(
                    &data,
                    Some(&crate::task_sync::directory::DestinationBasis::Empty),
                    false,
                    dry_run,
                    None,
                    now(),
                )
                .unwrap_err();
            if published {
                assert!(
                    matches!(
                        refusal.downcast_ref::<crate::storage::StoreError>(),
                        Some(crate::storage::StoreError::TaskSyncRefused {
                            refusal: crate::task_sync::TaskSyncRefusal::DivergentPlanning,
                            ..
                        })
                    ),
                    "{refusal:#}"
                );
            } else {
                assert_basis_refusal(&refusal, "import --basis OWN_EXPORT/project.json");
            }
            assert_eq!(
                service.task_sync_folder_head(&profile(), now()).unwrap(),
                before
            );
            assert_eq!(owned_write(service, &data).as_ref(), Some(&journal));
            assert!(a.title(id).ends_with("nonempty local planning"));
        }
    }
    let imported = service
        .import_task_sync_data_folder(&data, None, false, false, None, now())
        .unwrap();
    assert_eq!(imported.route, "unchanged");
    assert!(owned_write(service, &data).is_none());
}

#[test]
fn a_tip_move_during_writer_admission_keeps_the_head_proof_and_folder() {
    let exchange = Exchange::new(2);
    let a = &exchange.a;
    let data = exchange.data();
    a.rename(&exchange.ids()[..1], "first edit");
    a.service
        .export_task_sync_data_folder(&data, &profile(), false, None, now())
        .unwrap();
    a.rename(&exchange.ids()[..1], "later edit");
    assert_writer_tip_move_keeps_publication(&exchange, &data, || {
        a.service
            .export_task_sync_data_folder(&data, &profile(), true, None, now())
    });
}

#[test]
fn a_displaced_proof_keeps_export_decodes_constant_across_head_history() {
    use crate::task_sync::directory::{
        DestinationBasis, read_folder_basis, take_folder_write_payload_reads,
    };
    let exchange = Exchange::new(2);
    let service = &exchange.a.service;
    let quiet_export =
        || service.export_task_sync_data_folder(&exchange.data(), &profile(), false, None, now());
    let (quiet, without_proof) = counted_queries(quiet_export);
    assert_eq!(quiet.unwrap().route, "unchanged");

    exchange
        .a
        .rename(&exchange.ids()[..1], "an edit to rebuild");
    let rebuild = service
        .export_task_sync_data_folder(&exchange.data(), &profile(), true, None, now())
        .unwrap();
    assert_eq!(rebuild.route, "rebuild");
    exchange.commit("Publish the rebuilt planning");
    let data = exchange.data();
    let proof = owned_write(service, &data).unwrap();
    assert_eq!(
        proof
            .files
            .keys()
            .filter(|path| path.starts_with("tasks/"))
            .count(),
        exchange.tree.tasks.len()
    );
    let before = proof.retained_bytes(&data).unwrap();
    let basis = DestinationBasis::Recorded(Box::new(
        read_folder_basis(&data.checkout.join(".engram/project.json")).unwrap(),
    ));
    service
        .import_task_sync_data_folder(&data, Some(&basis), false, false, None, now())
        .unwrap();
    let measure = || {
        crate::canonical::reset_canonical_decode_count();
        take_folder_write_payload_reads();
        let (receipt, queries) = counted_queries(quiet_export);
        let receipt = receipt.unwrap();
        assert_eq!(
            (receipt.route, receipt.written, receipt.removed),
            ("unchanged", 0, 0)
        );
        assert_eq!(take_folder_write_payload_reads(), 0);
        assert_eq!(queries, without_proof);
        assert_eq!(proof.retained_bytes(&data).unwrap(), before);
        crate::canonical::canonical_decode_count()
    };
    let (mut id, mut head) = service
        .task_sync_folder_head(&profile(), now())
        .unwrap()
        .unwrap();
    assert_ne!(Some(&id), proof.head_id.as_ref());
    let one = measure();
    for _ in 0..7 {
        head.previous = Some(id);
        id = service.record_task_sync_folder_head(&head, now()).unwrap();
    }
    let eight = measure();
    println!(
        "unchanged export with a displaced proof: one head={one}, eight heads={eight} canonical decodes"
    );
    println!("quiet export: zero displaced-journal payload reads, Git starts={without_proof:?}");
    assert_eq!(one, eight);
}

#[test]
fn an_uncommitted_export_refuses_replacement_and_keeps_its_proof() {
    let exchange = Exchange::new(2);
    let a = &exchange.a;
    let ids = exchange.ids();
    a.rename(&ids[..1], "first edit");
    let first = a
        .service
        .export_task_sync_data_folder(&exchange.data(), &profile(), false, None, now())
        .unwrap();
    assert_eq!((first.route, first.written), ("incremental", 1));
    let data = exchange.data();
    let before = a.service.task_sync_folder_head(&profile(), now()).unwrap();
    let retained = owned_write(&a.service, &data);
    let envelope = data.checkout.join(".engram/project.json");
    let bytes = fs::read(&envelope).unwrap();
    a.rename(&ids, "later edit");
    super::task_sync_folder_export::AFTER_EXPORT_RETAIN.with(|hook| {
        hook.set(Some(|| {
            anyhow::bail!("stop between retention and head recording")
        }));
    });
    let second = a
        .service
        .export_task_sync_data_folder(&data, &profile(), false, None, now())
        .unwrap_err();
    assert!(super::task_sync_folder_export::AFTER_EXPORT_RETAIN.with(|hook| hook.take().is_some()));
    assert_basis_refusal(&second, "commit the exported folder");
    assert_eq!(owned_write(&a.service, &data), retained);
    assert_eq!(
        a.service.task_sync_folder_head(&profile(), now()).unwrap(),
        before
    );
    assert_eq!(fs::read(envelope).unwrap(), bytes);
    exchange.commit("Publish the first export");

    let data = exchange.data();
    let confirmed = a
        .service
        .import_task_sync_data_folder(&data, None, false, false, None, now())
        .unwrap();
    assert_eq!(confirmed.route, "unchanged");
    assert!(owned_write(&a.service, &data).is_none());
    assert_eq!(
        a.service
            .export_task_sync_data_folder(&data, &profile(), false, None, now())
            .unwrap()
            .written,
        2
    );
}
