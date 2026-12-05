use super::*;
use std::{cell::RefCell, collections::BTreeMap, rc::Rc};

fn task_path(id: WorkId) -> String {
    format!(".engram/tasks/{}.json", id.0)
}

fn publish_task_changes(exchange: &Exchange, tasks: &[TaskDocument], label: &str) {
    for task in tasks {
        let mut edited = task.clone();
        edited.title = format!("{} {label}", edited.title);
        fs::write(
            exchange.checkout.join(task_path(task.id)),
            task_sync::pretty(&edited).unwrap(),
        )
        .unwrap();
    }
    exchange.commit(label);
}

fn publish_changes(exchange: &Exchange, changed: usize, label: &str) {
    publish_task_changes(exchange, &exchange.tree.tasks[..changed], label);
}

struct ImportObservation {
    receipt: crate::work_service::FolderImportReceipt,
    task_reads: BTreeMap<String, usize>,
    queries: BTreeMap<String, usize>,
}

fn observe_import(exchange: &Exchange) -> ImportObservation {
    let _ = git::take_blob_reads();
    let queries = Rc::new(RefCell::new(BTreeMap::<String, usize>::new()));
    let observed_queries = Rc::clone(&queries);
    let previous = git::BEFORE_QUERY.with(|hook| {
        hook.replace(Some(Box::new(move |command| {
            *observed_queries
                .borrow_mut()
                .entry(command.to_owned())
                .or_default() += 1;
        })))
    });
    let result = exchange.a.service.import_task_sync_data_folder(
        &exchange.data(),
        None,
        false,
        false,
        None,
        fixture_now(),
    );
    git::BEFORE_QUERY.with(|hook| hook.replace(previous));
    let receipt = result.unwrap();
    let mut task_reads = BTreeMap::new();
    for path in git::take_blob_reads()
        .into_iter()
        .filter(|path| path.starts_with(".engram/tasks/"))
    {
        *task_reads.entry(path).or_insert(0) += 1;
    }
    let queries = queries.borrow().clone();
    ImportObservation {
        receipt,
        task_reads,
        queries,
    }
}

fn import_counts(exchange: &Exchange, changed: usize) -> BTreeMap<String, usize> {
    let ImportObservation {
        receipt,
        task_reads,
        queries,
    } = observe_import(exchange);
    let expected = exchange.tree.tasks[..changed]
        .iter()
        .map(|task| (task_path(task.id), 2))
        .collect::<BTreeMap<_, _>>();
    assert_eq!(
        task_reads, expected,
        "only the exact old and current bodies of changed tasks"
    );
    if changed == 0 {
        assert_eq!(receipt.route, "unchanged");
        assert!(!receipt.result.changed);
    } else {
        assert_eq!(receipt.route, "incremental");
        assert!(receipt.result.changed);
        assert_eq!(receipt.result.tasks.len(), changed);
        assert!(
            receipt
                .result
                .tasks
                .iter()
                .all(|entry| { entry.status == crate::storage::TaskSyncTaskStatus::Applied })
        );
    }
    assert!(!queries.is_empty());
    if changed > 0 {
        assert_eq!(queries.get("diff-tree"), Some(&1));
        // Two commit objects and one shared document stream.
        assert_eq!(queries.get("cat-file"), Some(&3));
    }
    let starts: usize = queries.values().sum();
    eprintln!(
        "ordinary import N={} K={changed} Git starts: {starts} {queries:?}",
        exchange.tree.tasks.len()
    );
    queries
}

#[test]
fn ordinary_import_refuses_when_a_separate_import_advanced_its_baseline() {
    let exchange = Exchange::new(2);
    let host = &exchange.a;
    let envelope = exchange.checkout.join(".engram/project.json");
    let basis =
        DestinationBasis::Recorded(Box::new(directory::read_folder_basis(&envelope).unwrap()));
    let separately_imported = exchange.home.path().join("separately-imported");
    let mut tree = exchange.tree.clone();
    tree.tasks[0].title = "Independent baseline change".into();
    directory::write_folder(&separately_imported, &tree, &profile()).unwrap();
    let folder = directory::read_folder(&separately_imported).unwrap();
    assert!(
        host.service
            .import_task_sync_folder(&folder, &basis, false, fixture_now())
            .unwrap()
            .changed
    );

    let head = || {
        SqliteStore::open(host.database())
            .unwrap()
            .task_sync_folder_head(&project(), &profile())
            .unwrap()
            .unwrap()
    };
    let prior = head();
    publish_task_changes(&exchange, &exchange.tree.tasks[1..], "Unrelated Git edit");
    let error = host
        .service
        .import_task_sync_data_folder(&exchange.data(), None, false, false, None, fixture_now())
        .unwrap_err();
    assert!(matches!(
        error.downcast_ref::<crate::storage::StoreError>(),
        Some(crate::storage::StoreError::TaskSyncRefused {
            refusal: task_sync::TaskSyncRefusal::IncrementalBasisUnavailable,
            ..
        })
    ));
    assert!(
        error
            .to_string()
            .contains("baseline advanced after the recorded folder cut"),
        "{error}"
    );
    assert!(
        error.to_string().contains(
            "`engram task-sync import DIRECTORY --rebuild --basis OWN_EXPORT/project.json`"
        ),
        "{error}"
    );
    {
        let data = exchange.data();
        let fence = task_sync::memories::directory::publication_lock(&data).unwrap();
        let error = host
            .service
            .import_task_sync_data_folder_with_memory_options(
                &data,
                None,
                false,
                false,
                &fence,
                &BTreeMap::new(),
                fixture_now(),
            )
            .unwrap_err();
        assert!(matches!(
            error.downcast_ref::<crate::storage::StoreError>(),
            Some(crate::storage::StoreError::TaskSyncRefused {
                refusal: task_sync::TaskSyncRefusal::IncrementalBasisUnavailable,
                ..
            })
        ));
        assert!(
            error.to_string().contains(
                "`engram task-sync import DIRECTORY --rebuild --basis OWN_EXPORT/project.json --include-memories`"
            ),
            "{error}"
        );
    }
    assert_eq!(head(), prior);
    assert_eq!(host.title(tree.tasks[0].id), "Independent baseline change");
    assert_eq!(host.title(tree.tasks[1].id), tree.tasks[1].title);

    // Keep both host edits in the commit and recover against the saved
    // envelope for the local planning that was already applied.
    fs::write(
        exchange.checkout.join(task_path(tree.tasks[0].id)),
        task_sync::pretty(&tree.tasks[0]).unwrap(),
    )
    .unwrap();
    exchange.commit("Retain the independent edit beside the peer edit");
    let saved = DestinationBasis::Recorded(Box::new(
        directory::read_folder_basis(&separately_imported.join("project.json")).unwrap(),
    ));
    let data = exchange.data();
    let fence = task_sync::memories::directory::publication_lock(&data).unwrap();
    let recovered = host
        .service
        .import_task_sync_data_folder_with_memory_options(
            &data,
            Some(&saved),
            true,
            false,
            &fence,
            &BTreeMap::new(),
            fixture_now(),
        )
        .unwrap();
    assert_eq!(recovered.route, "rebuild");
    assert_eq!(host.title(tree.tasks[0].id), "Independent baseline change");
    assert_eq!(
        host.title(tree.tasks[1].id),
        format!("{} Unrelated Git edit", tree.tasks[1].title)
    );
}

#[test]
fn saved_basis_replay_keeps_the_head_and_a_forward_revert_checks_current_planning() {
    for incremental in [false, true] {
        check_saved_basis_replay(incremental);
    }
}

fn saved_replay_basis(exchange: &Exchange, incremental: bool) -> DestinationBasis {
    if incremental {
        exchange.a.rename(&exchange.ids(), "Own incremental export");
        let exported = exchange
            .a
            .service
            .export_task_sync_data_folder(&exchange.data(), &profile(), false, None, fixture_now())
            .unwrap();
        assert_eq!(exported.route, "incremental");
        exchange.commit("Publish the exact own incremental export");
        observe_import(exchange);
    }
    let envelope = exchange.checkout.join(".engram/project.json");
    let saved = directory::read_folder_basis(&envelope).unwrap();
    if incremental {
        assert!(saved.export_basis.is_none());
        assert!(saved.incremental.is_some());
    } else {
        assert!(saved.export_basis.is_some());
    }
    DestinationBasis::Recorded(Box::new(saved))
}

fn check_saved_basis_replay(incremental: bool) {
    let exchange = Exchange::new(1);
    let host = &exchange.a;
    let task = &exchange.tree.tasks[0];
    let original = saved_replay_basis(&exchange, incremental);
    let rebuild = |basis, dry_run| {
        host.service.import_task_sync_data_folder(
            &exchange.data(),
            Some(basis),
            true,
            dry_run,
            None,
            fixture_now(),
        )
    };
    let head = || {
        SqliteStore::open(host.database())
            .unwrap()
            .task_sync_folder_head(&project(), &profile())
            .unwrap()
            .unwrap()
    };

    publish_changes(&exchange, 1, "Rebuilt title");
    let first = rebuild(&original, false).unwrap();
    assert!(first.result.changed);
    let rebuilt_head = head();
    let receipt = serde_json::to_value(first).unwrap();
    assert_eq!(
        serde_json::to_value(rebuild(&original, false).unwrap()).unwrap(),
        receipt
    );
    let mut predicted = receipt;
    predicted["dry_run"] = serde_json::Value::Bool(true);
    assert_eq!(
        serde_json::to_value(rebuild(&original, true).unwrap()).unwrap(),
        predicted
    );
    assert_eq!(head(), rebuilt_head);

    publish_changes(&exchange, 1, "Later peer title");
    assert_eq!(observe_import(&exchange).receipt.route, "incremental");
    let later_head = head();
    let local = host
        .service
        .export_task_sync_folder(&profile(), fixture_now())
        .unwrap();
    let saved = exchange.home.path().join("later-basis");
    directory::write_folder(&saved, &local.tree, &profile()).unwrap();
    let later_basis = DestinationBasis::Recorded(Box::new(
        directory::read_folder_basis(&saved.join("project.json")).unwrap(),
    ));
    publish_changes(&exchange, 1, "Rebuilt title");

    for dry_run in [true, false] {
        let error = rebuild(&original, dry_run).unwrap_err();
        assert!(
            matches!(
                error.downcast_ref::<crate::storage::StoreError>(),
                Some(crate::storage::StoreError::TaskSyncRefused {
                    refusal: task_sync::TaskSyncRefusal::DivergentPlanning,
                    ..
                })
            ),
            "{error:#}"
        );
        assert_eq!(head(), later_head);
        assert_eq!(
            host.title(task.id),
            format!("{} Later peer title", task.title)
        );
    }

    assert!(rebuild(&later_basis, false).unwrap().result.changed);
    assert_ne!(head(), later_head);
    assert_eq!(host.title(task.id), format!("{} Rebuilt title", task.title));
    publish_changes(&exchange, 1, "Following peer title");
    assert_eq!(observe_import(&exchange).receipt.route, "incremental");
    assert_eq!(
        host.title(task.id),
        format!("{} Following peer title", task.title)
    );
}

#[test]
fn saved_complete_rebuild_envelope_replays_after_applying_a_retained_held_edit() {
    let exchange = Exchange::new(1);
    let host = &exchange.a;
    let task = &exchange.tree.tasks[0];
    let claim = host.claim(task.id, fixture_now());
    publish_changes(&exchange, 1, "Peer edit retained by rebuild");
    let peer_receipt = observe_import(&exchange).receipt;
    assert!(peer_receipt.result.tasks.iter().any(|entry| {
        entry.task == task.id && entry.status == crate::storage::TaskSyncTaskStatus::Held
    }));
    host.add("Independent local task exported by the rebuild");
    let exported = host
        .service
        .export_task_sync_data_folder(&exchange.data(), &profile(), true, None, fixture_now())
        .unwrap();
    assert_eq!(exported.route, "rebuild");
    let envelope =
        directory::read_folder_basis(&exchange.checkout.join(".engram/project.json")).unwrap();
    assert!(envelope.export_basis.is_some());
    assert!(envelope.incremental.is_some());
    let local = host
        .service
        .export_task_sync_folder(&profile(), fixture_now())
        .unwrap();
    assert_ne!(
        envelope.export_basis.as_deref(),
        Some(local.export_basis.as_str())
    );
    let basis = DestinationBasis::Recorded(Box::new(envelope));
    exchange.commit("Commit full rebuild retaining the held peer edit");
    host.release(&claim, fixture_now());

    let import = |dry_run| {
        host.service
            .import_task_sync_data_folder(
                &exchange.data(),
                Some(&basis),
                true,
                dry_run,
                None,
                fixture_now(),
            )
            .unwrap()
    };
    let head = || {
        host.service
            .task_sync_folder_head(&profile(), fixture_now())
            .unwrap()
            .unwrap()
            .0
    };
    let first = import(false);
    assert!(first.result.changed);
    assert_eq!(
        host.title(task.id),
        format!("{} Peer edit retained by rebuild", task.title)
    );
    let first_head = head();
    let receipt = serde_json::to_value(first).unwrap();
    assert_eq!(serde_json::to_value(import(false)).unwrap(), receipt);
    let mut predicted = receipt;
    predicted["dry_run"] = serde_json::Value::Bool(true);
    assert_eq!(serde_json::to_value(import(true)).unwrap(), predicted);
    assert_eq!(head(), first_head);
}

#[test]
fn an_unscoped_task_receipt_cannot_replay_at_another_admitted_tip() {
    let exchange = Exchange::new(1);
    let host = &exchange.a;
    let task = &exchange.tree.tasks[0];
    let basis = saved_replay_basis(&exchange, false);
    let DestinationBasis::Recorded(recorded) = &basis else {
        unreachable!()
    };
    assert!(recorded.incremental.is_none());
    let import = |dry_run| {
        host.service.import_task_sync_data_folder(
            &exchange.data(),
            Some(&basis),
            true,
            dry_run,
            None,
            fixture_now(),
        )
    };
    let head = || {
        host.service
            .task_sync_folder_head(&profile(), fixture_now())
            .unwrap()
            .unwrap()
    };

    publish_changes(&exchange, 1, "First rebuild title");
    let first_tip = exchange.data().head_commit().unwrap().to_owned();
    // The headless entry point writes the same task-only receipt old folder
    // imports recorded. It has no Git tip or folder predecessor.
    let folder = directory::read_resolved_data_folder(&exchange.data()).unwrap();
    let old = host
        .service
        .import_task_sync_folder(&folder, &basis, false, fixture_now())
        .unwrap();
    assert!(old.changed);
    import(false).unwrap();
    publish_changes(&exchange, 1, "Later peer title");
    assert_eq!(observe_import(&exchange).receipt.route, "incremental");
    publish_changes(&exchange, 1, "First rebuild title");
    assert_eq!(observe_import(&exchange).receipt.route, "incremental");
    let admitted = head();
    assert_ne!(admitted.1.import_basis().unwrap().commit, first_tip);
    host.rename(&[task.id], "Locally edited again");

    for dry_run in [true, false] {
        let error = import(dry_run).unwrap_err();
        assert!(
            matches!(
                error.downcast_ref::<crate::storage::StoreError>(),
                Some(crate::storage::StoreError::TaskSyncRefused {
                    refusal: task_sync::TaskSyncRefusal::DivergentPlanning,
                    ..
                })
            ),
            "{error:#}"
        );
        assert_eq!(head(), admitted);
        assert_eq!(
            host.title(task.id),
            format!("{} First rebuild title Locally edited again", task.title)
        );
    }
}

#[test]
fn ordinary_import_after_a_partial_rebuild_accepts_an_unchanged_native_member() {
    let exchange = Exchange::new(1);
    let host = &exchange.a;
    let held = &exchange.tree.tasks[0];
    let claim = host.claim(held.id, fixture_now());
    let added = host.add("Native task that joins the folder");
    let local = host
        .service
        .export_task_sync_folder(&profile(), fixture_now())
        .unwrap();
    let basis_dir = exchange.home.path().join("own-basis");
    directory::write_folder(&basis_dir, &local.tree, &profile()).unwrap();
    let basis = DestinationBasis::Recorded(Box::new(
        directory::read_folder_basis(&basis_dir.join("project.json")).unwrap(),
    ));
    let added = local
        .tree
        .tasks
        .iter()
        .find(|task| task.id == added)
        .unwrap();
    fs::write(
        exchange.checkout.join(task_path(added.id)),
        task_sync::pretty(added).unwrap(),
    )
    .unwrap();
    publish_task_changes(
        &exchange,
        std::slice::from_ref(held),
        "Peer edit while held",
    );

    let rebuilt = host
        .service
        .import_task_sync_data_folder(
            &exchange.data(),
            Some(&basis),
            true,
            false,
            None,
            fixture_now(),
        )
        .unwrap();
    assert_eq!(rebuilt.route, "rebuild");
    assert_eq!(rebuilt.result.tasks.len(), 1);
    assert_eq!(rebuilt.result.tasks[0].task, held.id);
    assert_eq!(
        rebuilt.result.tasks[0].status,
        crate::storage::TaskSyncTaskStatus::Held
    );
    assert_eq!(host.title(held.id), held.title);

    publish_task_changes(
        &exchange,
        std::slice::from_ref(added),
        "Peer edit after rebuild",
    );
    let updated = observe_import(&exchange).receipt;
    assert_eq!(updated.route, "incremental");
    assert_eq!(
        host.title(added.id),
        format!("{} Peer edit after rebuild", added.title)
    );
    assert_eq!(host.title(held.id), held.title);

    host.release(&claim, fixture_now());
    let retried = observe_import(&exchange).receipt;
    assert_eq!(retried.route, "incremental");
    assert_eq!(
        host.title(held.id),
        format!("{} Peer edit while held", held.title)
    );
}

#[test]
fn ordinary_import_retains_exact_folder_membership_when_a_prior_task_was_held() {
    let exchange = Exchange::new(3);
    let host = &exchange.a;
    let pending = &exchange.tree.tasks[0];
    let removed = &exchange.tree.tasks[1];
    let path = |task: &TaskDocument| format!(".engram/tasks/{}.json", task.id.0);
    let import = || {
        host.service
            .import_task_sync_data_folder(&exchange.data(), None, false, false, None, fixture_now())
            .unwrap()
    };
    host.claim(pending.id, fixture_now());
    let mut first = pending.clone();
    first.title = "First held version".into();
    fs::write(
        exchange.checkout.join(path(&first)),
        serde_json::to_vec(&first).unwrap(),
    )
    .unwrap();
    fs::write(
        exchange.checkout.join(path(removed)),
        serde_json::to_vec(removed).unwrap(),
    )
    .unwrap();
    exchange.commit("Publish changed JSON with different formatting");
    import();
    let (_, held) = host
        .service
        .task_sync_folder_head(&profile(), fixture_now())
        .unwrap()
        .unwrap();
    assert!(held.pending.contains_key(&pending.id));
    assert_eq!(host.title(pending.id), pending.title);

    let mut second = first;
    second.title = "Second held version".into();
    fs::write(
        exchange.checkout.join(path(&second)),
        task_sync::pretty(&second).unwrap(),
    )
    .unwrap();
    fs::remove_file(exchange.checkout.join(path(removed))).unwrap();
    exchange.commit("Advance a held task and remove a reformatted task");
    let _ = git::take_blob_reads();
    import();
    let mut reads = git::take_blob_reads()
        .into_iter()
        .filter(|read| read.starts_with(".engram/tasks/"))
        .collect::<Vec<_>>();
    reads.sort_unstable();
    let mut expected_reads = [path(pending), path(pending), path(removed)];
    expected_reads.sort_unstable();
    assert_eq!(reads, expected_reads);
    let folder = exchange.checkout.join(".engram");
    let tree = directory::read_resolved_folder(&folder).unwrap().tree;
    let expected = tree
        .tasks
        .iter()
        .try_fold(
            task_sync::inventory::InventoryRoot::ZERO,
            task_sync::inventory::InventoryRoot::including,
        )
        .unwrap();
    let (_, recorded) = host
        .service
        .task_sync_folder_head(&profile(), fixture_now())
        .unwrap()
        .unwrap();
    assert_eq!(recorded.inventory_root, expected);
    assert_eq!(recorded.task_count, 2);
    assert_eq!(
        recorded.task_bytes,
        crate::work_service::task_sync_folder_export::stored_task_bytes(&folder).unwrap()
    );
    assert!(recorded.pending.contains_key(&pending.id));
    assert_eq!(host.title(pending.id), pending.title);
}

pub(super) fn assert_ordinary_import_git_starts(
    small_size: usize,
    large_size: usize,
    changes: &[(usize, &str)],
) {
    let small = Exchange::new(small_size);
    let unchanged = import_counts(&small, 0);
    publish_changes(&small, 1, "one selected change");
    let expected = import_counts(&small, 1);

    let large = Exchange::new(large_size);
    assert_eq!(small.tree.tasks[0], large.tree.tasks[0]);
    assert_eq!(import_counts(&large, 0), unchanged);
    for &(changed, label) in changes {
        publish_changes(&large, changed, label);
        assert_eq!(
            import_counts(&large, changed),
            expected,
            "changed set {changed}"
        );
        let last = &large.tree.tasks[changed - 1];
        assert_eq!(large.a.title(last.id), format!("{} {label}", last.title));
    }
}

#[test]
fn ordinary_import_git_starts_are_constant_across_total_and_changed_tasks() {
    // 200 task paths (~11 KiB) crosses the 8 KiB argv batch boundary while
    // keeping 10x total-size growth (N=20 vs N=200). The N=2,000 scale check
    // lives beside the export scale check in benches/scenarios/task_sync_folder.rs.
    assert_ordinary_import_git_starts(
        20,
        200,
        &[
            (1, "one selected change"),
            (20, "twenty changes"),
            (200, "all changed"),
        ],
    );
}

// At 55 bytes per task path argument, this selection overflows the old
// 8 KiB argv batch even when no peer edit touches a held task.
const HELD_TASKS: usize = 160;

fn held_tasks(exchange: &Exchange) -> &[TaskDocument] {
    &exchange.tree.tasks[exchange.tree.tasks.len() - HELD_TASKS..]
}

fn assert_held_observation(exchange: &Exchange, changed: usize, observed: &ImportObservation) {
    let mut expected = exchange.tree.tasks[..changed]
        .iter()
        .map(|task| (task_path(task.id), 2))
        .collect::<BTreeMap<_, _>>();
    // Changed paths already account for both bodies. An unchanged held
    // member is retried from its current body only.
    for task in held_tasks(exchange) {
        expected.entry(task_path(task.id)).or_insert(1);
    }
    assert_eq!(observed.task_reads, expected);
    assert_eq!(observed.receipt.route, "incremental");
    assert_eq!(
        observed.receipt.result.task_count,
        exchange.tree.tasks.len()
    );
    let held = observed
        .receipt
        .result
        .tasks
        .iter()
        .filter(|result| result.status == crate::storage::TaskSyncTaskStatus::Held)
        .map(|result| result.task)
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(
        held,
        held_tasks(exchange).iter().map(|task| task.id).collect()
    );
    let first_held = &held_tasks(exchange)[0];
    assert_eq!(exchange.a.title(first_held.id), first_held.title);
}

fn confirm_own_export_with_held_tasks(exchange: &Exchange) -> BTreeMap<String, usize> {
    let held = held_tasks(exchange);
    assert!(
        held.iter()
            .map(|task| task_path(task.id).len() + 1)
            .sum::<usize>()
            > 8 * 1024
    );
    let held_ids = held.iter().map(|task| task.id).collect::<Vec<_>>();
    exchange.a.claim_many(&held_ids, fixture_now());
    publish_task_changes(exchange, held, "Peer edits held tasks");
    exchange
        .a
        .service
        .import_task_sync_data_folder(&exchange.data(), None, false, false, None, fixture_now())
        .unwrap();

    let own = exchange.tree.tasks[0].id;
    exchange.a.rename(&[own], "Own export");
    let export = exchange
        .a
        .service
        .export_task_sync_data_folder(&exchange.data(), &profile(), false, None, fixture_now())
        .unwrap();
    assert_eq!(export.written, 1);
    exchange.commit("Commit the exact own export before import");
    let incoming = exchange.data().head_commit().unwrap().to_owned();
    let observed = observe_import(exchange);
    assert_held_observation(exchange, 0, &observed);
    // Exact export confirmation runs one raw diff; the subsequent same-tip
    // shared read reuses that basis without launching a second diff-tree.
    assert_eq!(
        observed.queries.get("diff-tree"),
        Some(&1),
        "{:?}",
        observed.queries
    );
    let (_, confirmed) = exchange
        .a
        .service
        .task_sync_folder_head(&profile(), fixture_now())
        .unwrap()
        .unwrap();
    assert_eq!(confirmed.import_basis().unwrap().commit, incoming);
    assert_eq!(confirmed.pending.len(), HELD_TASKS);
    assert!(exchange.a.title(own).ends_with("Own export"));
    eprintln!(
        "own export import N={} held={} Git starts: {} {:?}",
        exchange.tree.tasks.len(),
        HELD_TASKS,
        observed.queries.values().sum::<usize>(),
        observed.queries
    );
    observed.queries
}

fn held_import_counts(exchange: &Exchange, changed: usize) -> BTreeMap<String, usize> {
    let observed = observe_import(exchange);
    assert_held_observation(exchange, changed, &observed);
    assert_eq!(observed.queries.get("diff-tree"), Some(&1));
    assert_eq!(observed.queries.get("cat-file"), Some(&3));
    eprintln!(
        "ordinary import N={} K={changed} held={} Git starts: {} {:?}",
        exchange.tree.tasks.len(),
        HELD_TASKS,
        observed.queries.values().sum::<usize>(),
        observed.queries
    );
    observed.queries
}

#[test]
fn import_git_starts_are_constant_after_confirming_own_export_with_held_tasks() {
    let small = Exchange::new(165);
    let confirmation = confirm_own_export_with_held_tasks(&small);
    publish_changes(&small, 1, "One later peer change");
    let expected = held_import_counts(&small, 1);

    // At 56 bytes per task path argument, HELD_TASKS=160 (~9 KiB) already spans
    // two old 8 KiB argv batches; 300 tasks (~16.8 KiB) spans three so any
    // regression back to 8 KiB path batching changes the observed Git starts.
    let large = Exchange::new(300);
    assert!(
        large
            .tree
            .tasks
            .iter()
            .map(|task| task_path(task.id).len() + 1)
            .sum::<usize>()
            > 2 * 8 * 1024
    );
    assert_eq!(small.tree.tasks[0], large.tree.tasks[0]);
    assert_eq!(confirm_own_export_with_held_tasks(&large), confirmation);
    for (changed, label) in [
        (1, "One later peer change"),
        (20, "Twenty later peer changes"),
        (300, "All later peer changes"),
    ] {
        publish_changes(&large, changed, label);
        assert_eq!(
            held_import_counts(&large, changed),
            expected,
            "changed set {changed}"
        );
    }
}

#[test]
fn ordinary_import_refuses_an_unconfirmed_export_with_no_git_history_reads() {
    let exchange = Exchange::new(2);
    let host = &exchange.a;
    let now = fixture_now();
    host.rename(&exchange.ids()[..1], "not committed");
    host.service
        .export_task_sync_data_folder(&exchange.data(), &profile(), false, None, now)
        .unwrap();
    exchange.git(&["restore", "--", ".engram"]);
    let _ = git::take_blob_reads();
    let error = host
        .service
        .import_task_sync_data_folder(&exchange.data(), None, false, false, None, now)
        .unwrap_err();
    assert!(
        matches!(
            error.downcast_ref::<crate::storage::StoreError>(),
            Some(crate::storage::StoreError::TaskSyncRefused {
                refusal: task_sync::TaskSyncRefusal::IncrementalBasisUnavailable,
                ..
            })
        ),
        "{error:#}"
    );
    assert!(
        error.to_string().contains("confirm the exact export"),
        "{error:#}"
    );
    assert_eq!(git::take_blob_reads(), [] as [String; 0]);
    assert!(host.title(exchange.ids()[0]).ends_with("not committed"));
}

// Legacy folders can hold a Written head without a retained journal. Publish
// one exact file in an intervening commit, discard the rest, then revert the
// published file so only history can distinguish those outcomes.
fn legacy_written_counts(
    exchange: &Exchange,
    changed: usize,
    suffix: &str,
) -> BTreeMap<String, usize> {
    let size = exchange.tree.tasks.len();
    let host = &exchange.a;
    let ids = &exchange.ids()[..changed];
    host.rename(ids, suffix);
    let data = exchange.data();
    let written = host
        .service
        .export_task_sync_data_folder(&data, &profile(), false, None, fixture_now())
        .unwrap();
    assert_eq!(written.written, changed);
    let owner = host.service.folder_write_owner().unwrap();
    directory::FolderWrite::discard(&data, Some(&owner)).unwrap();
    let (_, head) = host
        .service
        .task_sync_folder_head(&profile(), fixture_now())
        .unwrap()
        .unwrap();
    assert!(matches!(
        head.disk,
        crate::storage::FolderDisk::Written { .. }
    ));

    let first = &exchange.tree.tasks[0];
    let path = task_path(first.id);
    exchange.git(&["add", "--", &path]);
    exchange.git(&["commit", "-m", "Publish one Written file"]);
    exchange.git(&["restore", "--worktree", "--", ".engram"]);
    fs::write(
        exchange.checkout.join(&path),
        task_sync::pretty(first).unwrap(),
    )
    .unwrap();
    exchange.commit("Return the published task to its original bytes");

    let observed = observe_import(exchange);
    assert_eq!(observed.receipt.route, "incremental");
    assert_eq!(host.title(first.id), first.title);
    let (_, head) = host
        .service
        .task_sync_folder_head(&profile(), fixture_now())
        .unwrap()
        .unwrap();
    let discarded = ids
        .iter()
        .skip(1)
        .copied()
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(head.unexported, discarded);
    for &id in &discarded {
        assert!(host.title(id).ends_with(suffix));
    }
    let selected_paths = ids
        .iter()
        .map(|&id| task_path(id))
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(
        observed
            .task_reads
            .keys()
            .cloned()
            .collect::<std::collections::BTreeSet<_>>(),
        selected_paths
    );
    assert_eq!(observed.queries.get("log"), Some(&1));
    assert!(!observed.queries.contains_key("rev-list"));
    let starts = observed.queries.values().sum::<usize>();
    eprintln!(
        "legacy Written import N={size} K={changed} Git starts: {starts} {:?}",
        observed.queries
    );
    observed.queries
}

#[test]
fn legacy_written_import_git_starts_are_constant_across_total_and_written_tasks() {
    // 200 task paths (~11 KiB) crosses the 8 KiB argv batch boundary while
    // comparing 10x total-size growth (N=20 vs N=200) on one reused fixture.
    let small = Exchange::new(20);
    let expected = legacy_written_counts(&small, 1, "local Written edit small");
    let large = Exchange::new(200);
    for changed in [1, 20, 200] {
        let suffix = format!("local Written edit {changed}");
        assert_eq!(
            legacy_written_counts(&large, changed, &suffix),
            expected,
            "written set {changed}"
        );
        // Confirm the discarded local edits from K=20 so K=200 starts from a
        // clean Committed head with empty unexported set while keeping task 0
        // at its original baseline bytes.
        if changed == 20 {
            large
                .a
                .service
                .export_task_sync_data_folder(&large.data(), &profile(), false, None, fixture_now())
                .unwrap();
            large.commit("Confirm intermediate discarded edits");
            let confirmed = large
                .a
                .service
                .import_task_sync_data_folder(
                    &large.data(),
                    None,
                    false,
                    false,
                    None,
                    fixture_now(),
                )
                .unwrap();
            assert_eq!(confirmed.route, "unchanged");
        }
    }
}

fn current_written_refusal_counts(
    exchange: &Exchange,
    changed: usize,
    suffix: &str,
    confirm_after: bool,
) -> BTreeMap<String, usize> {
    let host = &exchange.a;
    let ids = &exchange.ids()[..changed];
    host.rename(ids, suffix);
    let now = fixture_now();
    let written = host
        .service
        .export_task_sync_data_folder(&exchange.data(), &profile(), false, None, now)
        .unwrap();
    assert_eq!(written.written, changed);
    let saved_files = confirm_after.then(|| {
        let mut files = vec![(
            ".engram/project.json".to_owned(),
            fs::read(exchange.checkout.join(".engram/project.json")).unwrap(),
        )];
        for &id in ids {
            let path = task_path(id);
            let bytes = fs::read(exchange.checkout.join(&path)).unwrap();
            files.push((path, bytes));
        }
        files
    });
    exchange.git(&["restore", "--worktree", "--", ".engram"]);
    let (result, queries) = counted_queries(|| {
        host.service
            .import_task_sync_data_folder(&exchange.data(), None, false, false, None, now)
    });
    let error = result.unwrap_err();
    assert!(
        matches!(
            error.downcast_ref::<crate::storage::StoreError>(),
            Some(crate::storage::StoreError::TaskSyncRefused {
                refusal: task_sync::TaskSyncRefusal::IncrementalBasisUnavailable,
                ..
            })
        ),
        "{error:#}"
    );
    assert!(
        error
            .to_string()
            .contains("restore the exact exported files"),
        "{error:#}"
    );
    assert!(error.to_string().contains("--rebuild --basis"), "{error:#}");
    assert_eq!(git::take_blob_reads(), [] as [String; 0]);
    assert!(!queries.contains_key("log") && !queries.contains_key("rev-list"));
    let after = directory::FolderWrite::pending(
        &exchange.data(),
        Some(&host.service.folder_write_owner().unwrap()),
    )
    .unwrap();
    assert!(after.is_some());
    if let Some(files) = saved_files {
        for (path, bytes) in files {
            fs::write(exchange.checkout.join(path), bytes).unwrap();
        }
        exchange.commit("Confirm exported files before next refusal measurement");
        let confirmed = host
            .service
            .import_task_sync_data_folder(&exchange.data(), None, false, false, None, now)
            .unwrap();
        assert_eq!(confirmed.route, "unchanged");
    }
    let starts = queries.values().sum::<usize>();
    eprintln!(
        "unconfirmed owned Written refusal N={} K={changed} Git starts: {starts} {queries:?}",
        exchange.tree.tasks.len()
    );
    queries
}

#[test]
fn unconfirmed_owned_export_refusal_has_constant_git_starts() {
    // 200 task paths (~11 KiB) crosses the 8 KiB argv batch boundary on one reused fixture.
    let exchange = Exchange::new(200);
    assert_eq!(
        current_written_refusal_counts(&exchange, 1, "unconfirmed edit 1", true),
        current_written_refusal_counts(&exchange, 200, "unconfirmed edit 200", false)
    );
}

#[test]
fn combined_sync_import_with_memories_shares_one_body_stream() {
    let exchange = Exchange::new(10);
    let host = &exchange.a;
    let peer = Host::new(exchange.home.path(), "peer-mem");
    let now = fixture_now();
    // Enrol peer and enable the memory-capable folder profile.
    peer.service
        .import_task_sync_data_folder(
            &exchange.data(),
            Some(&DestinationBasis::Empty),
            false,
            false,
            None,
            now,
        )
        .unwrap();
    // Seed shared memories on peer, export with memories so both hosts have a
    // memory-capable folder head, then publish a combined task edit + memory
    // revision + memory retirement.
    peer.service
        .remember_project_memory(
            "Initial shared memory".into(),
            Some("shared-note".into()),
            false,
            None,
            now,
        )
        .unwrap();
    peer.service
        .remember_project_memory(
            "Will retire on sync".into(),
            Some("retired-note".into()),
            false,
            None,
            now,
        )
        .unwrap();

    let project_id = project();
    let data = exchange.data();
    let lock = crate::task_sync::memories::directory::publication_lock(&data).unwrap();
    let selected = crate::task_sync::memories::directory::committed(&data, &project_id).unwrap();
    let resolutions = BTreeMap::new();
    let mut admitted = None;
    let export_mem = crate::work_service::FolderMemoryExport::publication(
        &data,
        &project_id,
        &selected,
        &lock,
        &resolutions,
        None,
        &mut admitted,
    )
    .unwrap();
    peer.service
        .export_task_sync_data_folder(&data, &profile(), true, Some(export_mem), now)
        .unwrap();
    drop(lock);
    exchange.commit("Enable memory-capable profile with initial memories");

    // Host A imports the initial memory-capable tip.
    let data = exchange.data();
    let lock = crate::task_sync::memories::directory::publication_lock(&data).unwrap();
    host.service
        .import_task_sync_data_folder_with_memory_options(
            &data,
            None,
            false,
            false,
            &lock,
            &BTreeMap::new(),
            now,
        )
        .unwrap();
    drop(lock);

    // Peer edits one task, revises one memory, and retires the other.
    let edited_task = exchange.tree.tasks[0].id;
    peer.rename(&[edited_task], "combined sync edit");
    peer.service
        .remember_project_memory(
            "Revised shared memory".into(),
            Some("shared-note".into()),
            true,
            Some(1),
            now,
        )
        .unwrap();
    peer.service
        .forget_project_memory("retired-note".into(), now)
        .unwrap();
    let data = exchange.data();
    let lock = crate::task_sync::memories::directory::publication_lock(&data).unwrap();
    let selected = crate::task_sync::memories::directory::committed(&data, &project_id).unwrap();
    let mut admitted = None;
    let export_mem = crate::work_service::FolderMemoryExport::publication(
        &data,
        &project_id,
        &selected,
        &lock,
        &resolutions,
        None,
        &mut admitted,
    )
    .unwrap();
    peer.service
        .export_task_sync_data_folder(&data, &profile(), false, Some(export_mem), now)
        .unwrap();
    drop(lock);
    exchange.commit("Combined task edit, memory revision, and memory retirement");

    // Measure import_sync_folder on Host A: it must open only ONE shared body stream.
    let _ = git::take_blob_reads();
    let retired_keys = RefCell::new(Vec::<String>::new());
    let on_retirement = |outcome: &crate::task_sync::memories::ImportOutcome| {
        retired_keys.borrow_mut().push(outcome.key.clone());
    };
    let (unapplied, queries) = counted_queries(|| {
        host.service
            .import_sync_folder(&exchange.data(), true, &on_retirement, None, None)
    });
    assert_eq!(
        unapplied.unwrap(),
        [] as [crate::storage::TaskSyncTaskResult; 0]
    );
    assert_eq!(retired_keys.borrow().as_slice(), &["retired-note"]);
    assert!(host.title(edited_task).ends_with("combined sync edit"));
    // Two commit objects and one shared cat-file --batch stream for envelopes,
    // changed task bodies, and selected memory files.
    assert_eq!(queries.get("diff-tree"), Some(&1), "{queries:?}");
    assert_eq!(queries.get("cat-file"), Some(&3), "{queries:?}");
    let reads = git::take_blob_reads();
    let task_reads = reads
        .iter()
        .filter(|path| path.starts_with(".engram/tasks/"))
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(
        task_reads,
        vec![task_path(edited_task), task_path(edited_task)]
    );
    assert!(
        reads
            .iter()
            .any(|path| path.starts_with(".engram/memories/")),
        "expected selected memory bodies in the shared stream: {reads:?}"
    );
    let starts: usize = queries.values().sum();
    eprintln!("combined sync import with memories Git starts: {starts} {queries:?}");

    // Confirming Host A's own committed task+memory export must run only one
    // raw diff (for confirmation) and share one body stream for memories.
    host.rename(&[edited_task], "own memory export");
    let data = exchange.data();
    let lock = crate::task_sync::memories::directory::publication_lock(&data).unwrap();
    let selected = crate::task_sync::memories::directory::committed(&data, &project_id).unwrap();
    let mut admitted = None;
    let export_mem = crate::work_service::FolderMemoryExport::publication(
        &data,
        &project_id,
        &selected,
        &lock,
        &resolutions,
        None,
        &mut admitted,
    )
    .unwrap();
    host.service
        .export_task_sync_data_folder(&data, &profile(), false, Some(export_mem), now)
        .unwrap();
    drop(lock);
    exchange.commit("Host A own export with memories");
    let _ = git::take_blob_reads();
    let (confirm_unapplied, confirm_queries) = counted_queries(|| {
        host.service
            .import_sync_folder(&exchange.data(), true, &on_retirement, None, None)
    });
    assert_eq!(
        confirm_unapplied.unwrap(),
        [] as [crate::storage::TaskSyncTaskResult; 0]
    );
    assert_eq!(
        confirm_queries.get("diff-tree"),
        Some(&1),
        "{confirm_queries:?}"
    );
    assert_eq!(
        confirm_queries.get("cat-file"),
        Some(&4),
        "{confirm_queries:?}"
    );
    let confirm_starts: usize = confirm_queries.values().sum();
    eprintln!("confirm own export with memories Git starts: {confirm_starts} {confirm_queries:?}");
}

#[test]
fn saved_basis_rebuild_recovers_after_own_export_and_separate_baseline_advance() {
    let exchange = Exchange::new(2);
    let host = &exchange.a;
    let now = fixture_now();

    // Export and commit an exact own write so the folder journal retains a
    // confirmation witness pointing at the pre-advance folder head.
    let own = exchange.tree.tasks[0].id;
    host.rename(&[own], "own committed edit");
    host.service
        .export_task_sync_data_folder(&exchange.data(), &profile(), false, None, now)
        .unwrap();
    exchange.commit("Commit exact own export");

    // A separate folder import advances SQLite's planning baseline without
    // advancing the recorded Git folder head.
    let separate_basis_dir = exchange.home.path().join("separate-basis");
    let local_before = host
        .service
        .export_task_sync_folder(&profile(), now)
        .unwrap();
    directory::write_folder(&separate_basis_dir, &local_before.tree, &profile()).unwrap();
    let separate_basis = DestinationBasis::Recorded(Box::new(
        directory::read_folder_basis(&separate_basis_dir.join("project.json")).unwrap(),
    ));
    let mut separate_tree = local_before.tree.clone();
    separate_tree.tasks[1].title = "Separate import advanced baseline".into();
    let separate_dir = exchange.home.path().join("separate-import");
    directory::write_folder(&separate_dir, &separate_tree, &profile()).unwrap();
    let separate_folder = directory::read_folder(&separate_dir).unwrap();
    host.service
        .import_task_sync_folder(&separate_folder, &separate_basis, false, now)
        .unwrap();

    // Ordinary import refuses at require_current_baseline_cut and directs the
    // operator to `--rebuild --basis`.
    let refused = host
        .service
        .import_task_sync_data_folder(&exchange.data(), None, false, false, None, now)
        .unwrap_err();
    assert!(
        matches!(
            refused.downcast_ref::<crate::storage::StoreError>(),
            Some(crate::storage::StoreError::TaskSyncRefused {
                refusal: task_sync::TaskSyncRefusal::IncrementalBasisUnavailable,
                ..
            })
        ),
        "{refused:#}"
    );
    assert!(
        refused.to_string().contains("--rebuild --basis"),
        "{refused:#}"
    );

    // Explicit saved-basis rebuild must recover instead of repeating the same
    // stale-baseline refusal on the retained confirmation witness.
    let recovery_basis_dir = exchange.home.path().join("recovery-basis");
    let local_after = host
        .service
        .export_task_sync_folder(&profile(), now)
        .unwrap();
    directory::write_folder(&recovery_basis_dir, &local_after.tree, &profile()).unwrap();
    let recovery_basis = DestinationBasis::Recorded(Box::new(
        directory::read_folder_basis(&recovery_basis_dir.join("project.json")).unwrap(),
    ));
    let rebuilt = host
        .service
        .import_task_sync_data_folder(
            &exchange.data(),
            Some(&recovery_basis),
            true,
            false,
            None,
            now,
        )
        .unwrap();
    assert_eq!(rebuilt.route, "rebuild");
    assert!(
        directory::FolderWrite::pending(
            &exchange.data(),
            Some(&host.service.folder_write_owner().unwrap()),
        )
        .unwrap()
        .is_none()
    );

    // Subsequent ordinary incremental import succeeds cleanly from the rebuilt head.
    publish_task_changes(
        &exchange,
        std::slice::from_ref(&exchange.tree.tasks[0]),
        "Post-rebuild peer edit",
    );
    let follow_up = observe_import(&exchange);
    assert_eq!(follow_up.receipt.route, "incremental");
    assert!(host.title(own).ends_with("Post-rebuild peer edit"));
}

fn task_resolution_to_base_counts(
    exchange: &Exchange,
    resolved_count: usize,
    suffix: &str,
) -> BTreeMap<String, usize> {
    use crate::task_sync::folder_resolution::{TaskTextOverlap, TaskTextResolution};

    let host = &exchange.a;
    let resolved_tasks = &exchange.tree.tasks[..resolved_count];
    let resolved_ids = resolved_tasks
        .iter()
        .map(|task| task.id)
        .collect::<Vec<_>>();

    // Local edits on Host A for the resolved tasks (not exported).
    host.rename(&resolved_ids, suffix);
    let local_docs = host
        .service
        .export_task_sync_folder(&profile(), fixture_now())
        .unwrap()
        .tree
        .tasks
        .into_iter()
        .map(|task| (task.id, task))
        .collect::<BTreeMap<_, _>>();

    // Peer publishes conflicting edits for those tasks in the compared commit.
    let mut overlaps = Vec::with_capacity(resolved_count);
    for task in resolved_tasks {
        let mut peer_doc = task.clone();
        peer_doc.title = format!("{} peer edit", task.title);
        fs::write(
            exchange.checkout.join(task_path(task.id)),
            task_sync::pretty(&peer_doc).unwrap(),
        )
        .unwrap();
    }
    exchange.commit("Peer edits colliding with local planning");
    let compared_commit = exchange.data().head_commit().unwrap().to_owned();

    // Resolution commit restores every resolved task to its exact baseline
    // bytes, so the basis-to-tip diff omits all of them.
    for task in resolved_tasks {
        let mut peer_doc = task.clone();
        peer_doc.title = format!("{} peer edit", task.title);
        fs::write(
            exchange.checkout.join(task_path(task.id)),
            task_sync::pretty(task).unwrap(),
        )
        .unwrap();
        overlaps.push(TaskTextOverlap {
            task: task.id,
            incoming_commit: compared_commit.clone(),
            base: Some(task.clone()),
            local: Some(local_docs[&task.id].clone()),
            incoming: Some(peer_doc),
        });
    }
    exchange.commit("Resolve colliding tasks back to baseline bytes");
    let resolved_commit = exchange.data().head_commit().unwrap().to_owned();
    let resolution = TaskTextResolution {
        resolved_commit,
        overlaps,
    };

    let _ = git::take_blob_reads();
    let (receipt, queries) = counted_queries(|| {
        host.service.import_task_sync_data_folder_with_resolution(
            &exchange.data(),
            None,
            false,
            false,
            None,
            Some(&resolution),
            fixture_now(),
        )
    });
    let receipt = receipt.unwrap();
    assert_eq!(receipt.route, "incremental");
    assert_eq!(receipt.result.tasks.len(), resolved_count);
    assert!(
        receipt
            .result
            .tasks
            .iter()
            .all(|entry| entry.status == crate::storage::TaskSyncTaskStatus::Applied)
    );
    for task in resolved_tasks {
        assert_eq!(host.title(task.id), task.title);
    }
    let mut task_reads = BTreeMap::new();
    for path in git::take_blob_reads()
        .into_iter()
        .filter(|path| path.starts_with(".engram/tasks/"))
    {
        *task_reads.entry(path).or_insert(0) += 1;
    }
    let expected_reads = resolved_tasks
        .iter()
        .map(|task| (task_path(task.id), 2))
        .collect::<BTreeMap<_, _>>();
    assert_eq!(
        task_reads, expected_reads,
        "only resolved tasks (incoming + compared parent) should be opened"
    );
    // Base commit + incoming commit + compared parent commit + 1 shared body stream.
    assert_eq!(queries.get("diff-tree"), Some(&1), "{queries:?}");
    assert_eq!(queries.get("cat-file"), Some(&4), "{queries:?}");
    assert!(!queries.contains_key("rev-list"), "{queries:?}");
    let starts: usize = queries.values().sum();
    eprintln!(
        "incremental task-resolution to base N=200 R={resolved_count} Git starts: {starts} {queries:?}"
    );
    queries
}

#[test]
fn incremental_task_resolution_to_base_has_constant_git_starts_across_batch_boundary() {
    // 160 task paths (~9 KiB) crosses the former 8 KiB path-batching boundary.
    let exchange = Exchange::new(200);
    assert_eq!(
        task_resolution_to_base_counts(&exchange, 1, "local edit 1"),
        task_resolution_to_base_counts(&exchange, 160, "local edit 160")
    );
}

#[test]
fn saved_basis_rebuild_does_not_replay_stale_success_after_separate_baseline_advance() {
    let exchange = Exchange::new(2);
    let host = &exchange.a;
    let now = fixture_now();

    // First saved-basis rebuild records a folder head and its receipt at the
    // current Git tip.
    let initial_basis_dir = exchange.home.path().join("initial-rebuild-basis");
    let local_initial = host
        .service
        .export_task_sync_folder(&profile(), now)
        .unwrap();
    directory::write_folder(&initial_basis_dir, &local_initial.tree, &profile()).unwrap();
    let initial_basis = DestinationBasis::Recorded(Box::new(
        directory::read_folder_basis(&initial_basis_dir.join("project.json")).unwrap(),
    ));
    let first_rebuild = host
        .service
        .import_task_sync_data_folder(
            &exchange.data(),
            Some(&initial_basis),
            true,
            false,
            None,
            now,
        )
        .unwrap();
    assert_eq!(first_rebuild.route, "rebuild");

    // A separate folder import advances SQLite's planning baseline past the
    // recorded folder head cut without touching Git.
    let mut separate_tree = local_initial.tree.clone();
    separate_tree.tasks[1].title = "Separate import advanced baseline".into();
    let separate_dir = exchange.home.path().join("separate-import-after-rebuild");
    directory::write_folder(&separate_dir, &separate_tree, &profile()).unwrap();
    let separate_folder = directory::read_folder(&separate_dir).unwrap();
    host.service
        .import_task_sync_folder(&separate_folder, &initial_basis, false, now)
        .unwrap();
    assert_eq!(
        host.title(exchange.tree.tasks[1].id),
        "Separate import advanced baseline"
    );

    // Ordinary import refuses on the stale baseline cut.
    let refused = host
        .service
        .import_task_sync_data_folder(&exchange.data(), None, false, false, None, now)
        .unwrap_err();
    assert!(
        matches!(
            refused.downcast_ref::<crate::storage::StoreError>(),
            Some(crate::storage::StoreError::TaskSyncRefused {
                refusal: task_sync::TaskSyncRefusal::IncrementalBasisUnavailable,
                ..
            })
        ),
        "{refused:#}"
    );

    // Repeating the same `--rebuild --basis` against the same Git tip with the
    // pre-advance basis must NOT replay the old receipt: the live planning
    // inventory diverged from `initial_basis`.
    for dry_run in [true, false] {
        let stale_retry = host
            .service
            .import_task_sync_data_folder(
                &exchange.data(),
                Some(&initial_basis),
                true,
                dry_run,
                None,
                now,
            )
            .unwrap_err();
        assert!(
            matches!(
                stale_retry.downcast_ref::<crate::storage::StoreError>(),
                Some(crate::storage::StoreError::TaskSyncRefused {
                    refusal: task_sync::TaskSyncRefusal::DivergentPlanning,
                    ..
                })
            ),
            "dry_run={dry_run}: {stale_retry:#}"
        );
    }

    // Rebuilding with a fresh saved basis matching the advanced store records a
    // new folder head at the current baseline cut and admits the Git tip cleanly.
    let fresh_basis_dir = exchange.home.path().join("fresh-rebuild-basis");
    let local_after = host
        .service
        .export_task_sync_folder(&profile(), now)
        .unwrap();
    directory::write_folder(&fresh_basis_dir, &local_after.tree, &profile()).unwrap();
    let fresh_basis = DestinationBasis::Recorded(Box::new(
        directory::read_folder_basis(&fresh_basis_dir.join("project.json")).unwrap(),
    ));
    let second_rebuild = host
        .service
        .import_task_sync_data_folder(&exchange.data(), Some(&fresh_basis), true, false, None, now)
        .unwrap();
    assert_eq!(second_rebuild.route, "rebuild");
    assert_eq!(
        host.title(exchange.tree.tasks[1].id),
        exchange.tree.tasks[1].title
    );

    // An exact retry of the fresh rebuild replays cleanly, and subsequent
    // ordinary incremental imports succeed from the updated head cut.
    let replay = host
        .service
        .import_task_sync_data_folder(&exchange.data(), Some(&fresh_basis), true, false, None, now)
        .unwrap();
    assert_eq!(replay.route, "rebuild");
    assert_eq!(replay.result.changed, second_rebuild.result.changed);

    publish_task_changes(
        &exchange,
        std::slice::from_ref(&exchange.tree.tasks[0]),
        "Post-re-rebuild peer edit",
    );
    let follow_up = observe_import(&exchange);
    assert_eq!(follow_up.receipt.route, "incremental");
    assert!(
        host.title(exchange.tree.tasks[0].id)
            .ends_with("Post-re-rebuild peer edit")
    );
}

#[test]
fn first_confirmation_rebuild_exact_retry_preserves_changed_result() {
    let exchange = Exchange::unborn(0);
    let host = &exchange.a;
    let now = fixture_now();

    let task = host.add("First exported task");
    host.service
        .export_task_sync_data_folder(&exchange.data(), &profile(), false, None, now)
        .unwrap();
    exchange.commit("First export");

    let saved_basis = DestinationBasis::Recorded(Box::new(
        directory::read_folder_basis(&exchange.checkout.join(".engram/project.json")).unwrap(),
    ));
    let first = host
        .service
        .import_task_sync_data_folder(&exchange.data(), Some(&saved_basis), true, false, None, now)
        .unwrap();
    assert_eq!(first.route, "rebuild");
    assert!(first.result.changed);
    assert_eq!(first.result.task_count, 1);
    assert_eq!(host.title(task), "First exported task");

    for dry_run in [false, true] {
        let retry = host
            .service
            .import_task_sync_data_folder(
                &exchange.data(),
                Some(&saved_basis),
                true,
                dry_run,
                None,
                now,
            )
            .unwrap();
        assert_eq!(retry.route, "rebuild");
        assert!(retry.result.changed, "dry_run={dry_run}: {retry:?}");
        assert_eq!(retry.result.dry_run, dry_run);
        assert_eq!(retry.result.task_count, first.result.task_count);
    }
}
