//! Two-store reconciliation of independently disposed terminal tasks without
//! rewriting native `Disposed` history, revisions, waivers, or completion seals.

use std::collections::{BTreeMap, BTreeSet};

use super::*;
use crate::storage::migration::{export_json, import_json};
use crate::storage::work::task_sync::shared_disposal::{
    SHARED_DISPOSAL_ADMISSION_KIND, TaskSyncSharedDisposalAdmission, reconciled_disposal_on,
};
use crate::storage::work::test_support::{checkpoint, complete, evidence};
use crate::storage::{FolderCompleteApply, FolderDeltaApply, FolderSource};
use crate::{WorkTransition, domain::WaiveRequiredChildRequest};

fn complete_natively(store: &mut SqliteStore, id: WorkId, summary: &str, second: i64) -> ObjectId {
    let claim = claim_restored(store, id, "native-author", second);
    let current = query::load_work_item(&store.connection, id).unwrap();
    let proof = evidence(
        store,
        &current,
        &claim,
        "native-author",
        "native proof",
        second + 1,
    );
    checkpoint(
        store,
        &current,
        &claim,
        "native-author",
        "native checkpoint",
        second + 2,
        std::slice::from_ref(&proof),
    );
    let _seal = complete(
        store,
        &current,
        &claim,
        "native-author",
        &proof,
        summary,
        second + 3,
    )
    .unwrap();
    let seal_id: String = store
        .connection
        .query_row(
            "SELECT seal_id FROM work_completion_seals WHERE work_id = ?1",
            [id.0.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    ObjectId::from_stored(seal_id).unwrap()
}

fn waive_required_child(store: &mut SqliteStore, parent: WorkId, child: WorkId, second: i64) {
    let parent_item = query::load_work_item(&store.connection, parent).unwrap();
    store
        .waive_required_child(
            &WaiveRequiredChildRequest {
                parent_id: parent,
                child_id: child,
                expected_parent_revision: parent_item.revision,
                reason: "Child cancelled natively".into(),
                actor: actor("planner"),
                idempotency_key: format!("waive-{second}"),
                waived_at: at(second),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap();
}

fn admission_count(store: &SqliteStore, work_id: WorkId) -> i64 {
    store
        .connection
        .query_row(
            "SELECT COUNT(*) FROM work_feed_entries
             WHERE feed_kind = 'project'
               AND object_kind = ?1
               AND work_id = ?2",
            rusqlite::params![SHARED_DISPOSAL_ADMISSION_KIND, work_id.0.to_string()],
            |row| row.get(0),
        )
        .unwrap()
}

fn latest_admission(store: &SqliteStore, work_id: WorkId) -> TaskSyncSharedDisposalAdmission {
    let id: String = store
        .connection
        .query_row(
            "SELECT object_id FROM work_feed_entries
             WHERE feed_kind = 'project'
               AND object_kind = ?1
               AND work_id = ?2
             ORDER BY position DESC LIMIT 1",
            rusqlite::params![SHARED_DISPOSAL_ADMISSION_KIND, work_id.0.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    let oid = ObjectId::from_stored(id).unwrap();
    SqliteStore::get_typed_object_on(&store.connection, &oid, SHARED_DISPOSAL_ADMISSION_KIND)
        .unwrap()
        .unwrap()
}

fn native_disposed_reasons(store: &SqliteStore, work_id: WorkId) -> Vec<String> {
    query::canonical_work_event_records_for_item(&store.connection, work_id)
        .unwrap()
        .into_iter()
        .filter_map(|(_, event)| match event.transition {
            WorkTransition::Disposed { reason, .. } => Some(reason),
            _ => None,
        })
        .collect()
}

fn shared_seed_tree() -> (TaskTree, WorkId, WorkId, WorkId, WorkId) {
    let p = document("parent", None);
    let mut t1 = document("required cancelled conflict", Some(p.id));
    t1.child_requirement = ChildRequirement::Required;
    let mut t2 = document("optional cancel-vs-supersede conflict", Some(t1.id));
    t2.child_requirement = ChildRequirement::Optional;
    let t3 = document("unrelated completed task", None);
    let mut tasks = vec![p.clone(), t1.clone(), t2.clone(), t3.clone()];
    tasks.sort_by_key(|task| task.id.0);
    let tree = TaskTree {
        project: ProjectDocument {
            format: FORMAT.into(),
            project_id: ProjectId(PROJECT.into()),
            notes_included: false,
        },
        tasks,
    };
    (tree, p.id, t1.id, t2.id, t3.id)
}

#[test]
fn two_store_concurrent_disposals_and_unrelated_reported_completion_round_trip() {
    let temp = crate::test_support::temp_home().unwrap();
    let store_a_path = temp.path().join("store-a.db");
    let (base_tree, p_id, t1_id, t2_id, t3_id) = shared_seed_tree();
    let mut store_a = SqliteStore::open(&store_a_path).unwrap();
    let mut store_b = SqliteStore::open_in_memory().unwrap();
    exchange(&mut store_a, &base_tree, "enrol-a", 1).unwrap();
    exchange(&mut store_b, &base_tree, "enrol-b", 1).unwrap();

    // Store A (WinB model): cancels T2 then T1, waives required T1 on P (binding
    // T1's exact revision), and natively completes unrelated T3 with a native seal.
    native_dispose(&mut store_a, t2_id, None, "WinB local cancel T2", 10);
    native_dispose(&mut store_a, t1_id, None, "WinB local cancel T1", 11);
    waive_required_child(&mut store_a, p_id, t1_id, 12);
    let native_seal_t3 = complete_natively(&mut store_a, t3_id, "Delivered on WinB", 13);
    let t1_native_rev = query::load_work_item(&store_a.connection, t1_id)
        .unwrap()
        .revision;
    let t2_native_rev = query::load_work_item(&store_a.connection, t2_id)
        .unwrap()
        .revision;

    // Store A refreshes export and self-confirms its local commit.
    let export_a = exported(&store_a);
    let t3_exported = export_a.tasks.iter().find(|task| task.id == t3_id).unwrap();
    assert_eq!(t3_exported.lifecycle, WorkLifecycle::Completed);
    assert!(t3_exported.completion.is_some());
    assert_eq!(t3_exported.notes, Vec::new());
    let confirm_a = exchange(&mut store_a, &export_a, "confirm-a", 20).unwrap();
    assert_eq!(confirm_a.tasks, Vec::new());

    // Store B (Central model): creates replacement R, cancels T1 with B's reason,
    // supersedes T2 -> R with B's reason.
    let r_doc = document("replacement R", None);
    let r_id = r_doc.id;
    let mut tree_with_r = exported(&store_b);
    tree_with_r.tasks.push(r_doc);
    tree_with_r.tasks.sort_by_key(|task| task.id.0);
    exchange(&mut store_b, &tree_with_r, "add-r-b", 21).unwrap();
    native_dispose(
        &mut store_b,
        t2_id,
        Some(r_id),
        "Central supersede T2 -> R",
        22,
    );
    native_dispose(&mut store_b, t1_id, None, "Central cancel T1", 23);
    let export_b = exported(&store_b);
    exchange(&mut store_b, &export_b, "confirm-b", 24).unwrap();

    // Two-parent merged folder M: selects Store B's terminal fields for T1/T2
    // plus replacement R, and Store A's reported completion for T3.
    let mut merged = export_b.clone();
    let t3_slot = merged
        .tasks
        .iter_mut()
        .find(|task| task.id == t3_id)
        .unwrap();
    *t3_slot = t3_exported.clone();
    merged.tasks.sort_by_key(|task| task.id.0);

    // Dry-run on Store A: clean apply preview with zero refused/held and rollback.
    let basis_a = store_a
        .export_task_sync_folder(&ProjectId(PROJECT.into()), &profile())
        .unwrap()
        .export_basis;
    let dry_run = store_a
        .apply_task_sync_folder_with_memories(
            TaskSyncFolderApply {
                project: &ProjectId(PROJECT.into()),
                actor: &actor("sync-a"),
                tree: &merged,
                export_basis: &basis_a,
                profile: &profile(),
                complete: true,
                now: at(30),
            },
            "dry-run-a",
            &BTreeMap::new(),
            &BTreeMap::new(),
            true,
        )
        .unwrap();
    assert!(dry_run.tasks.dry_run);
    assert!(
        dry_run
            .tasks
            .tasks
            .iter()
            .all(|task| task.status == TaskSyncTaskStatus::Applied),
        "dry-run must admit every task cleanly: {dry_run:?}"
    );
    assert_eq!(admission_count(&store_a, t1_id), 0);
    assert_eq!(admission_count(&store_a, t2_id), 0);

    // Live apply on Store A.
    let applied_a = exchange(&mut store_a, &merged, "apply-merged-a", 31).unwrap();
    for id in [r_id, t1_id, t2_id] {
        assert_eq!(status(&applied_a, id), (TaskSyncTaskStatus::Applied, None));
    }
    assert_eq!(admission_count(&store_a, t1_id), 1);
    assert_eq!(admission_count(&store_a, t2_id), 1);

    // Native facts, revisions, waivers, and seals stay completely unchanged on Store A.
    let t1_after = query::load_work_item(&store_a.connection, t1_id).unwrap();
    let t2_after = query::load_work_item(&store_a.connection, t2_id).unwrap();
    assert_eq!(t1_after.lifecycle, WorkLifecycle::Cancelled);
    assert_eq!(t1_after.superseded_by, None);
    assert_eq!(t1_after.revision, t1_native_rev);
    assert_eq!(t2_after.lifecycle, WorkLifecycle::Cancelled);
    assert_eq!(t2_after.superseded_by, None);
    assert_eq!(t2_after.revision, t2_native_rev);
    assert_eq!(
        native_disposed_reasons(&store_a, t1_id),
        vec!["WinB local cancel T1".to_owned()]
    );
    assert_eq!(
        native_disposed_reasons(&store_a, t2_id),
        vec!["WinB local cancel T2".to_owned()]
    );
    let seal_still_present: bool = store_a
        .connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM work_completion_seals WHERE work_id = ?1 AND seal_id = ?2)",
            rusqlite::params![t3_id.0.to_string(), native_seal_t3.as_str()],
            |row| row.get(0),
        )
        .unwrap();
    assert!(seal_still_present);

    // Deterministic no-op re-export and repeat import on Store A.
    assert_eq!(exported(&store_a), merged);
    let repeat_a = exchange(&mut store_a, &merged, "repeat-merged-a", 32).unwrap();
    assert!(!repeat_a.changed);
    assert_eq!(repeat_a.tasks, Vec::new());

    // Effective reverse edge in closure/native.rs includes T2 when starting from R,
    // and removal of R is refused while T2 points to R via shared disposal.
    let comp_r = store_a
        .capture_task_sync_native_component(&ProjectId(PROJECT.into()), [r_id])
        .unwrap();
    assert!(comp_r.documents.contains_key(&t2_id));
    let drop_r = TaskTree {
        project: merged.project.clone(),
        tasks: merged
            .tasks
            .iter()
            .filter(|task| task.id != r_id)
            .cloned()
            .map(|mut task| {
                if task.id == t2_id {
                    task.lifecycle = WorkLifecycle::Cancelled;
                    task.superseded_by = None;
                    task.disposal_reason = Some("Attempt rollback while dropping R".into());
                }
                task
            })
            .collect(),
    };
    let drop_result = exchange(&mut store_a, &drop_r, "drop-r-refused", 33).unwrap();
    assert_eq!(
        status(&drop_result, t2_id),
        (
            TaskSyncTaskStatus::Refused,
            Some("unsupported_fields".into())
        )
    );
    assert_eq!(
        status(&drop_result, r_id),
        (
            TaskSyncTaskStatus::Refused,
            Some("retained_reference".into())
        )
    );
    let report_a = store_a.verify_all().unwrap();
    assert!(report_a.is_healthy(), "store_a doctor: {report_a:#?}");

    // Store B imports M cleanly: T1/T2 unchanged (0 admissions minted), T3 arrives
    // strictly as reported completion with zero native seal.
    let applied_b = exchange(&mut store_b, &merged, "apply-merged-b", 35).unwrap();
    assert_eq!(
        status(&applied_b, t3_id),
        (TaskSyncTaskStatus::Applied, None)
    );
    assert_eq!(applied_b.tasks.len(), 1);
    assert_eq!(admission_count(&store_b, t1_id), 0);
    assert_eq!(admission_count(&store_b, t2_id), 0);
    let b_t3_seals: i64 = store_b
        .connection
        .query_row(
            "SELECT COUNT(*) FROM work_completion_seals WHERE work_id = ?1",
            [t3_id.0.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(b_t3_seals, 0);
    assert_eq!(
        query::load_work_item(&store_b.connection, t3_id)
            .unwrap()
            .lifecycle,
        WorkLifecycle::Completed
    );
    assert_eq!(exported(&store_b), merged);
    let report_b = store_b.verify_all().unwrap();
    assert!(report_b.is_healthy(), "store_b doctor: {report_b:#?}");

    // Full-store migration round-trip + projection rebuild + work_next feed
    // projection preserve admissions, doctor health, deterministic no-op
    // re-export, and effective reverse edge.
    drop(store_a);
    assert!(
        SqliteStore::repair_rebuildable_projections(&store_a_path)
            .unwrap()
            .is_healthy()
    );
    let observer = crate::work_service::LocalWorkService::new(
        store_a_path.clone(),
        ProjectId(PROJECT.into()),
        "observer".into(),
        crate::SessionId("observer-session".into()),
        None,
    );
    let mut saw_admission_change = false;
    for step in 0..4 {
        let next_view = observer
            .work_next(
                20,
                crate::work_service::WorkNextQuery::default(),
                at(40 + step),
            )
            .unwrap();
        let changes = next_view.changes.as_deref().unwrap_or(&[]);
        if changes.iter().any(|change| {
            change.entry.object_kind == SHARED_DISPOSAL_ADMISSION_KIND
                && matches!(
                    &change.delivery,
                    crate::work_service::WorkChangeProjection::Visible(summary)
                        if summary.work_id == Some(t2_id)
                )
        }) {
            saw_admission_change = true;
            break;
        }
        if changes.is_empty() {
            break;
        }
    }
    assert!(
        saw_admission_change,
        "work_next must project shared disposal admission cleanly"
    );
    let migration_path = temp.path().join("migration.jsonl");
    export_json(&store_a_path, &migration_path).unwrap();
    let migrated_db = temp.path().join("migrated.db");
    import_json(&migration_path, &migrated_db).unwrap();
    let migrated = SqliteStore::open(&migrated_db).unwrap();
    let report_mig = migrated.verify_all().unwrap();
    assert!(report_mig.is_healthy(), "migrated doctor: {report_mig:#?}");
    assert_eq!(admission_count(&migrated, t1_id), 1);
    assert_eq!(admission_count(&migrated, t2_id), 1);
    assert_eq!(exported(&migrated), merged);
    let migrated_comp_r = migrated
        .capture_task_sync_native_component(&ProjectId(PROJECT.into()), [r_id])
        .unwrap();
    assert!(migrated_comp_r.documents.contains_key(&t2_id));
}

#[test]
fn post_admission_reversal_and_replacement_swap_remain_refused_while_reason_update_chains() {
    let (base_tree, _p_id, _t1_id, t2_id, _t3_id) = shared_seed_tree();
    let r1 = document("replacement R1", None);
    let r2 = document("replacement R2", None);
    let (r1_id, r2_id) = (r1.id, r2.id);
    let mut tree = base_tree;
    tree.tasks.push(r1);
    tree.tasks.push(r2);
    tree.tasks.sort_by_key(|task| task.id.0);

    let mut store = SqliteStore::open_in_memory().unwrap();
    exchange(&mut store, &tree, "enrol", 1).unwrap();
    native_dispose(&mut store, t2_id, None, "Original local cancel", 5);
    let local_export = exported(&store);
    exchange(&mut store, &local_export, "confirm-local", 6).unwrap();

    // First admission: Cancelled -> Superseded(R1).
    let sup_r1 = superseded(&local_export, t2_id, r1_id, "First shared supersession");
    let first = exchange(&mut store, &sup_r1, "admit-r1", 7).unwrap();
    assert_eq!(status(&first, t2_id), (TaskSyncTaskStatus::Applied, None));
    let first_admission = latest_admission(&store, t2_id);
    assert!(first_admission.previous_admission_id.is_none());
    assert_eq!(first_admission.from_lifecycle, WorkLifecycle::Cancelled);
    assert_eq!(first_admission.lifecycle, WorkLifecycle::Superseded);
    assert_eq!(first_admission.superseded_by, Some(r1_id));

    // Later import trying to roll back Superseded(R1) -> Cancelled MUST refuse,
    // even though native work_items is still Cancelled.
    let rollback = edited(&sup_r1, t2_id, |task| {
        task.lifecycle = WorkLifecycle::Cancelled;
        task.superseded_by = None;
        task.disposal_reason = Some("Attempted rollback".into());
    });
    let rollback_res = exchange(&mut store, &rollback, "refuse-rollback", 8).unwrap();
    assert_eq!(
        status(&rollback_res, t2_id),
        (
            TaskSyncTaskStatus::Refused,
            Some("unsupported_fields".into())
        )
    );

    // Later import trying to swap Superseded(R1) -> Superseded(R2) MUST refuse.
    let swap = superseded(&sup_r1, t2_id, r2_id, "Attempted swap");
    let swap_res = exchange(&mut store, &swap, "refuse-swap", 9).unwrap();
    assert_eq!(
        status(&swap_res, t2_id),
        (
            TaskSyncTaskStatus::Refused,
            Some("unsupported_fields".into())
        )
    );
    assert_eq!(exported(&store), sup_r1);

    // Simultaneous scalar edit alongside a shared disposal reason change on an
    // already-disposed task MUST still be refused (`lifecycle`).
    let scalar_and_reason = edited(&sup_r1, t2_id, |task| {
        task.title = "Edited disposed title".into();
        task.disposal_reason = Some("Reason plus disallowed scalar edit".into());
    });
    let scalar_res = exchange(&mut store, &scalar_and_reason, "refuse-scalar-edit", 11).unwrap();
    assert_eq!(
        status(&scalar_res, t2_id),
        (TaskSyncTaskStatus::Refused, Some("lifecycle".into()))
    );
    assert_eq!(exported(&store), sup_r1);

    // Updating only disposal_reason on the same Superseded(R1) chains cleanly.
    let refined = superseded(&sup_r1, t2_id, r1_id, "Refined shared supersession reason");
    let second = exchange(&mut store, &refined, "admit-reason-update", 12).unwrap();
    assert_eq!(status(&second, t2_id), (TaskSyncTaskStatus::Applied, None));
    assert_eq!(admission_count(&store, t2_id), 2);
    let second_admission = latest_admission(&store, t2_id);
    assert!(second_admission.previous_admission_id.is_some());
    assert_eq!(second_admission.from_lifecycle, WorkLifecycle::Superseded);
    assert_eq!(second_admission.from_superseded_by, Some(r1_id));
    assert_eq!(
        second_admission.disposal_reason,
        "Refined shared supersession reason"
    );
    assert_eq!(exported(&store), refined);
    let report = store.verify_all().unwrap();
    assert!(report.is_healthy(), "chain doctor: {report:#?}");
}

#[test]
fn bare_baseline_append_and_withdrawn_readded_baseline_never_grant_or_reactivate_admission() {
    let (base_tree, _p_id, _t1_id, t2_id, _t3_id) = shared_seed_tree();
    let r = document("replacement R", None);
    let r_id = r.id;
    let mut tree = base_tree;
    tree.tasks.push(r);
    tree.tasks.sort_by_key(|task| task.id.0);

    // (a) Bare baseline::append_object writing Superseded(R) without an explicit
    // admission MUST NOT change export or reverse component lookup.
    let mut store_bare = SqliteStore::open_in_memory().unwrap();
    exchange(&mut store_bare, &tree, "enrol-bare", 1).unwrap();
    native_dispose(&mut store_bare, t2_id, None, "Original native cancel", 5);
    let local_export = exported(&store_bare);
    exchange(&mut store_bare, &local_export, "confirm-bare", 6).unwrap();

    let unadmitted_doc = superseded(&local_export, t2_id, r_id, "Unadmitted bare baseline")
        .tasks
        .into_iter()
        .find(|task| task.id == t2_id)
        .unwrap();
    let head_before = baseline::head(&store_bare.connection, &ProjectId(PROJECT.into()))
        .unwrap()
        .unwrap();
    {
        let tx = store_bare.connection.transaction().unwrap();
        let changes = BTreeMap::from([(t2_id, Some(unadmitted_doc.clone()))]);
        let next_root = baseline::next_root(&tx, &ProjectId(PROJECT.into()), &changes).unwrap();
        let obj = CanonicalObject::mint(&baseline::TaskSyncImportPlanning {
            project_id: ProjectId(PROJECT.into()),
            previous: Some(head_before.record.clone()),
            changes,
            inventory_root: next_root,
            export_basis: None,
            profile: profile(),
            created_at: at(7),
            retired_unshared: BTreeSet::new(),
        })
        .unwrap();
        baseline::append_object(&tx, &obj).unwrap();
        tx.commit().unwrap();
    }
    let t2_item_bare = query::load_work_item(&store_bare.connection, t2_id).unwrap();
    assert_eq!(
        reconciled_disposal_on(&store_bare.connection, &t2_item_bare).unwrap(),
        None
    );
    let t2_out = exported(&store_bare)
        .tasks
        .into_iter()
        .find(|task| task.id == t2_id)
        .unwrap();
    assert_eq!(t2_out.lifecycle, WorkLifecycle::Cancelled);
    assert_eq!(
        t2_out.disposal_reason.as_deref(),
        Some("Original native cancel")
    );
    let comp_r = store_bare
        .capture_task_sync_native_component(&ProjectId(PROJECT.into()), [r_id])
        .unwrap();
    assert!(!comp_r.documents.contains_key(&t2_id));

    // (b) Properly admit T2 -> Superseded(R), then withdraw T2 from baseline and
    // re-add with an accidentally identical triple via bare baseline::append_object:
    // old admission MUST NOT reactivate.
    let mut store = SqliteStore::open_in_memory().unwrap();
    exchange(&mut store, &tree, "enrol", 1).unwrap();
    native_dispose(&mut store, t2_id, None, "Original native cancel", 5);
    let local_export = exported(&store);
    exchange(&mut store, &local_export, "confirm-local", 6).unwrap();
    let t2_item = query::load_work_item(&store.connection, t2_id).unwrap();

    let admitted_tree = superseded(&local_export, t2_id, r_id, "Properly admitted");
    let admitted_doc = admitted_tree
        .tasks
        .iter()
        .find(|task| task.id == t2_id)
        .unwrap()
        .clone();
    let admitted = exchange(&mut store, &admitted_tree, "proper-admit", 8).unwrap();
    assert_eq!(
        status(&admitted, t2_id),
        (TaskSyncTaskStatus::Applied, None)
    );
    assert!(
        reconciled_disposal_on(&store.connection, &t2_item)
            .unwrap()
            .is_some()
    );

    let head_admitted = baseline::head(&store.connection, &ProjectId(PROJECT.into()))
        .unwrap()
        .unwrap();
    {
        let tx = store.connection.transaction().unwrap();
        let withdraw_changes = BTreeMap::from([(t2_id, None)]);
        let w_root =
            baseline::next_root(&tx, &ProjectId(PROJECT.into()), &withdraw_changes).unwrap();
        let w_obj = CanonicalObject::mint(&baseline::TaskSyncImportPlanning {
            project_id: ProjectId(PROJECT.into()),
            previous: Some(head_admitted.record.clone()),
            changes: withdraw_changes,
            inventory_root: w_root,
            export_basis: None,
            profile: profile(),
            created_at: at(9),
            retired_unshared: BTreeSet::new(),
        })
        .unwrap();
        let w_id = baseline::append_object(&tx, &w_obj).unwrap();
        let readd_changes = BTreeMap::from([(t2_id, Some(admitted_doc))]);
        let r_root = baseline::next_root(&tx, &ProjectId(PROJECT.into()), &readd_changes).unwrap();
        let r_obj = CanonicalObject::mint(&baseline::TaskSyncImportPlanning {
            project_id: ProjectId(PROJECT.into()),
            previous: Some(w_id),
            changes: readd_changes,
            inventory_root: r_root,
            export_basis: None,
            profile: profile(),
            created_at: at(10),
            retired_unshared: BTreeSet::new(),
        })
        .unwrap();
        baseline::append_object(&tx, &r_obj).unwrap();
        tx.commit().unwrap();
    }
    assert_eq!(
        reconciled_disposal_on(&store.connection, &t2_item).unwrap(),
        None
    );
    let comp_r_after_readd = store
        .capture_task_sync_native_component(&ProjectId(PROJECT.into()), [r_id])
        .unwrap();
    assert!(!comp_r_after_readd.documents.contains_key(&t2_id));
}

fn inventory_root(tasks: &[TaskDocument]) -> crate::task_sync::inventory::InventoryRoot {
    tasks
        .iter()
        .try_fold(
            crate::task_sync::inventory::InventoryRoot::ZERO,
            crate::task_sync::inventory::InventoryRoot::including,
        )
        .unwrap()
}

#[test]
fn incremental_folder_delta_admits_shared_disposal_in_same_transaction() {
    let (base_tree, _p_id, _t1_id, t2_id, _t3_id) = shared_seed_tree();
    let r = document("replacement R", None);
    let r_id = r.id;
    let mut tree = base_tree;
    tree.tasks.push(r);
    tree.tasks.sort_by_key(|task| task.id.0);

    let mut store = SqliteStore::open_in_memory().unwrap();
    let project_id = project();
    let importer = actor("delta-importer");
    let export_profile = profile();
    let empty_memories = BTreeMap::new();
    let empty_memory_options = BTreeMap::new();

    // Enroll complete folder head on the store, then dispose T2 natively and
    // confirm the updated head via complete apply.
    let enrol_basis = basis(&store);
    let enrol_root = inventory_root(&tree.tasks);
    let enrol_bytes: u64 = tree
        .tasks
        .iter()
        .map(|task| u64::try_from(crate::task_sync::pretty(task).unwrap().len()).unwrap())
        .sum();
    store
        .apply_task_sync_folder_complete(FolderCompleteApply {
            apply: TaskSyncFolderApply {
                project: &project_id,
                actor: &importer,
                tree: &tree,
                export_basis: &enrol_basis,
                profile: &export_profile,
                complete: true,
                now: at(1),
            },
            idempotency_key: "enrol-delta",
            previous: None,
            commit: Some("1111111111111111111111111111111111111111".into()),
            inventory_root: enrol_root,
            task_count: tree.tasks.len().try_into().unwrap(),
            task_bytes: enrol_bytes,
            rebuild: false,
            memories: &empty_memories,
            memory_options: &empty_memory_options,
        })
        .unwrap();

    native_dispose(&mut store, t2_id, None, "Native cancel before delta", 5);
    let local_export = exported(&store);
    let local_basis = basis(&store);
    let (head_after_enrol, _) = store
        .task_sync_folder_head(&project_id, &export_profile)
        .unwrap()
        .unwrap();
    let local_root = inventory_root(&local_export.tasks);
    let local_bytes: u64 = local_export
        .tasks
        .iter()
        .map(|task| u64::try_from(crate::task_sync::pretty(task).unwrap().len()).unwrap())
        .sum();
    store
        .apply_task_sync_folder_complete(FolderCompleteApply {
            apply: TaskSyncFolderApply {
                project: &project_id,
                actor: &importer,
                tree: &local_export,
                export_basis: &local_basis,
                profile: &export_profile,
                complete: true,
                now: at(6),
            },
            idempotency_key: "confirm-local-delta",
            previous: Some(&head_after_enrol),
            commit: Some("2222222222222222222222222222222222222222".into()),
            inventory_root: local_root,
            task_count: local_export.tasks.len().try_into().unwrap(),
            task_bytes: local_bytes,
            rebuild: false,
            memories: &empty_memories,
            memory_options: &empty_memory_options,
        })
        .unwrap();

    // Now apply an incremental folder delta upgrading T2 -> Superseded(R).
    let (head_id, _) = store
        .task_sync_folder_head(&project_id, &export_profile)
        .unwrap()
        .unwrap();
    let incoming_tree = superseded(&local_export, t2_id, r_id, "Delta shared supersession");
    let incoming_t2 = incoming_tree
        .tasks
        .iter()
        .find(|task| task.id == t2_id)
        .unwrap()
        .clone();
    let incoming_root = inventory_root(&incoming_tree.tasks);
    let incoming_bytes: u64 = incoming_tree
        .tasks
        .iter()
        .map(|task| u64::try_from(crate::task_sync::pretty(task).unwrap().len()).unwrap())
        .sum();
    let changes = BTreeMap::from([(t2_id, Some(incoming_t2))]);
    let empty_docs = BTreeMap::new();
    let empty_written = BTreeMap::new();
    let empty_ids = BTreeSet::new();
    let delta_outcome = store
        .apply_task_sync_folder_delta(&FolderDeltaApply {
            project: &project_id,
            actor: &importer,
            profile: &export_profile,
            head: &head_id,
            incoming: FolderSource {
                commit: "3333333333333333333333333333333333333333".into(),
                inventory_root: incoming_root,
                task_count: incoming_tree.tasks.len().try_into().unwrap(),
                task_bytes: incoming_bytes,
            },
            changes: &changes,
            shared: &empty_docs,
            discarded: &empty_ids,
            written: &empty_written,
            memories: &empty_memories,
            memory_options: &empty_memory_options,
            dry_run: false,
            now: at(7),
        })
        .unwrap();
    assert_eq!(
        status(&delta_outcome.result, t2_id),
        (TaskSyncTaskStatus::Applied, None)
    );
    assert_eq!(admission_count(&store, t2_id), 1);
    assert_eq!(exported(&store), incoming_tree);
    let report = store.verify_all().unwrap();
    assert!(report.is_healthy(), "delta doctor: {report:#?}");
}

#[test]
fn restored_record_disposed_task_reconciles_and_passes_doctor_and_migration() {
    let temp = crate::test_support::temp_home().unwrap();
    let db_path = temp.path().join("restored-disposed.db");
    let (base_tree, _p_id, _t1_id, t2_id, _t3_id) = shared_seed_tree();
    let r = document("replacement R", None);
    let r_id = r.id;
    let mut seed = cancelled(&base_tree, t2_id, "Restored initial cancel");
    seed.tasks.push(r);
    seed.tasks.sort_by_key(|task| task.id.0);

    // Enroll T2 already Cancelled so its native provenance is a `work_restored_record`
    // with zero `work_event` rows.
    let mut store = SqliteStore::open(&db_path).unwrap();
    exchange(&mut store, &seed, "enrol-restored-cancelled", 1).unwrap();
    assert_eq!(
        query::canonical_work_event_records_for_item(&store.connection, t2_id)
            .unwrap()
            .len(),
        0
    );

    let sup_tree = superseded(&seed, t2_id, r_id, "Reconciled restored disposal");
    let res = exchange(&mut store, &sup_tree, "reconcile-restored", 5).unwrap();
    assert_eq!(status(&res, t2_id), (TaskSyncTaskStatus::Applied, None));
    assert_eq!(admission_count(&store, t2_id), 1);
    let report = store.verify_all().unwrap();
    assert!(report.is_healthy(), "restored doctor: {report:#?}");
    assert_eq!(exported(&store), sup_tree);

    drop(store);
    assert!(
        SqliteStore::repair_rebuildable_projections(&db_path)
            .unwrap()
            .is_healthy()
    );
    let migration_path = temp.path().join("restored-migration.jsonl");
    export_json(&db_path, &migration_path).unwrap();
    let migrated_db = temp.path().join("restored-migrated.db");
    import_json(&migration_path, &migrated_db).unwrap();
    let migrated = SqliteStore::open(&migrated_db).unwrap();
    let mig_report = migrated.verify_all().unwrap();
    assert!(
        mig_report.is_healthy(),
        "migrated restored: {mig_report:#?}"
    );
    assert_eq!(exported(&migrated), sup_tree);
}

#[test]
fn native_prerequisite_closing_cycle_through_admitted_shared_supersession_is_refused() {
    let mut x = document("open dependent X", None);
    let t = document("disposed task T", None);
    let r = document("open replacement R", None);
    let (x_id, t_id, r_id) = (x.id, t.id, r.id);
    x.prerequisites = vec![t_id];
    let mut tasks = vec![x, t, r];
    tasks.sort_by_key(|task| task.id.0);
    let seed = TaskTree {
        project: ProjectDocument {
            format: FORMAT.into(),
            project_id: ProjectId(PROJECT.into()),
            notes_included: false,
        },
        tasks,
    };

    let mut store = SqliteStore::open_in_memory().unwrap();
    exchange(&mut store, &seed, "enrol-cycle-guard", 1).unwrap();
    // Cancel T natively, then admit T -> R in shared planning.
    native_dispose(&mut store, t_id, None, "Local cancel T", 5);
    let local_export = exported(&store);
    exchange(&mut store, &local_export, "confirm-cancel-t", 6).unwrap();
    let sup_tree = superseded(&local_export, t_id, r_id, "Shared supersession T -> R");
    let admitted = exchange(&mut store, &sup_tree, "admit-t-to-r", 7).unwrap();
    assert_eq!(status(&admitted, t_id), (TaskSyncTaskStatus::Applied, None));

    // Adding native prerequisite R -> X would close R -> X -> T -> R through
    // the admitted shared replacement edge and MUST be refused before commit.
    let r_item = query::load_work_item(&store.connection, r_id).unwrap();
    let err = store
        .add_work_prerequisite(
            &crate::domain::ChangeWorkPrerequisiteRequest {
                work_id: r_id,
                prerequisite_id: x_id,
                expected_revision: r_item.revision,
                authority: WorkPlanningAuthority::Project,
                actor: actor("local-planner"),
                idempotency_key: "cycle-through-shared-supersession".into(),
                changed_at: at(8),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap_err();
    assert!(
        matches!(err, StoreError::WorkDependencyCycle),
        "expected WorkDependencyCycle, got: {err:?}"
    );
    assert_eq!(exported(&store), sup_tree);
    let report = store.verify_all().unwrap();
    assert!(report.is_healthy(), "cycle guard doctor: {report:#?}");
}

#[test]
fn shared_disposal_projection_desync_is_caught_by_doctor_and_repaired_deterministically() {
    let temp = crate::test_support::temp_home().unwrap();
    let db_path = temp.path().join("projection-desync.db");
    let (base_tree, _p_id, _t1_id, t2_id, _t3_id) = shared_seed_tree();
    let r = document("replacement R", None);
    let r_id = r.id;
    let mut tree = base_tree;
    tree.tasks.push(r);
    tree.tasks.sort_by_key(|task| task.id.0);

    let mut store = SqliteStore::open(&db_path).unwrap();
    exchange(&mut store, &tree, "enrol", 1).unwrap();
    native_dispose(&mut store, t2_id, None, "Original cancel", 5);
    let local_export = exported(&store);
    exchange(&mut store, &local_export, "confirm-local", 6).unwrap();
    let sup_tree = superseded(&local_export, t2_id, r_id, "Admitted supersession");
    exchange(&mut store, &sup_tree, "admit-sup", 7).unwrap();
    assert!(store.verify_all().unwrap().is_healthy());

    // Directly mutate the rebuildable projection table out-of-band.
    store
        .connection
        .execute(
            "UPDATE work_task_sync_shared_disposals
             SET disposal_reason = 'Tampered projection reason'
             WHERE project_id = ?1 AND work_id = ?2",
            rusqlite::params![PROJECT, t2_id.0.to_string()],
        )
        .unwrap();

    let tampered_report = store.verify_all().unwrap();
    assert!(!tampered_report.is_healthy());
    assert!(
        tampered_report
            .invalid_work_records
            .iter()
            .any(|label| label.starts_with("work_task_sync_shared_disposals:")),
        "doctor must flag projection drift in work_task_sync_shared_disposals: {:?}",
        tampered_report.invalid_work_records
    );
    drop(store);

    // Projection repair must deterministically rebuild the table and restore full health.
    let repaired_report = SqliteStore::repair_rebuildable_projections(&db_path).unwrap();
    assert!(
        repaired_report.is_healthy(),
        "repaired store must be healthy: {repaired_report:#?}"
    );
    let reopened = SqliteStore::open(&db_path).unwrap();
    assert!(reopened.verify_all().unwrap().is_healthy());
    assert_eq!(exported(&reopened), sup_tree);
}

#[test]
fn reason_only_correction_on_already_superseded_task_avoids_graph_scan() {
    let (base_tree, _p_id, _t1_id, t2_id, _t3_id) = shared_seed_tree();
    let r = document("replacement R", None);
    let r_id = r.id;
    let mut tree = base_tree;
    tree.tasks.push(r);
    tree.tasks.sort_by_key(|task| task.id.0);

    let mut store = SqliteStore::open_in_memory().unwrap();
    exchange(&mut store, &tree, "enrol", 1).unwrap();
    native_dispose(&mut store, t2_id, None, "Native cancel", 5);
    let local_export = exported(&store);
    exchange(&mut store, &local_export, "confirm-local", 6).unwrap();

    // First admit Cancelled -> Superseded(R).
    let sup_initial = superseded(&local_export, t2_id, r_id, "Initial supersession reason");
    let first = exchange(&mut store, &sup_initial, "admit-sup", 7).unwrap();
    assert_eq!(status(&first, t2_id), (TaskSyncTaskStatus::Applied, None));

    // Now apply a reason-only correction (Superseded(R) -> Superseded(R)).
    // No replacement edge is added, so folder admission must avoid both durable
    // graph scans and connected-component native graph capture.
    let sup_refined = superseded(&sup_initial, t2_id, r_id, "Refined supersession reason");
    let current_basis = basis(&store);
    crate::storage::work::integrity::take_graph_scan_metrics();
    crate::storage::work::task_sync::closure::native::NODE_LOOKUPS.with(|count| count.set(0));
    let refined = store
        .apply_task_sync_folder(
            TaskSyncFolderApply {
                project: &project(),
                actor: &actor("folder-importer"),
                tree: &sup_refined,
                export_basis: &current_basis,
                profile: &profile(),
                complete: true,
                now: at(8),
            },
            "reason-only-supersession-update",
        )
        .unwrap();
    assert_eq!(status(&refined, t2_id), (TaskSyncTaskStatus::Applied, None));
    assert_eq!(
        crate::storage::work::integrity::take_graph_scan_metrics(),
        (0, 0),
        "reason-only supersession update must not trigger graph scans"
    );
    assert_eq!(
        crate::storage::work::task_sync::closure::native::NODE_LOOKUPS.with(std::cell::Cell::get),
        0,
        "reason-only supersession update must not trigger component graph capture"
    );
    assert_eq!(exported(&store), sup_refined);
    assert!(store.verify_all().unwrap().is_healthy());
}

#[test]
fn native_component_capture_includes_admitted_shared_supersession_owner() {
    let (base_tree, _p_id, _t1_id, t2_id, _t3_id) = shared_seed_tree();
    let r = document("replacement R", None);
    let r_id = r.id;
    let mut tree = base_tree;
    tree.tasks.push(r);
    tree.tasks.sort_by_key(|task| task.id.0);

    let mut store = SqliteStore::open_in_memory().unwrap();
    exchange(&mut store, &tree, "enrol", 1).unwrap();
    native_dispose(&mut store, t2_id, None, "Original cancel", 5);
    let local_export = exported(&store);
    exchange(&mut store, &local_export, "confirm-local", 6).unwrap();

    let sup_tree = superseded(&local_export, t2_id, r_id, "Admitted supersession");
    exchange(&mut store, &sup_tree, "admit-sup", 7).unwrap();

    let component = store
        .capture_task_sync_native_component(&ProjectId(PROJECT.into()), [r_id])
        .unwrap();
    assert!(component.documents.contains_key(&r_id));
    assert!(component.documents.contains_key(&t2_id));
    assert_eq!(
        component.documents[&t2_id].lifecycle,
        WorkLifecycle::Superseded
    );
    assert_eq!(component.documents[&t2_id].superseded_by, Some(r_id));
    assert!(store.verify_all().unwrap().is_healthy());
}

#[test]
fn retired_shared_disposal_projections_repair_cleanly_while_unknown_or_wrong_type_objects_refuse() {
    // 1. A store carrying retired shared-disposal projection objects (table,
    // index, trigger) refuses ordinary open with projection_repair_required,
    // drops all retired objects during repair_rebuildable_projections, never
    // recreates them, and reopens healthy.
    let temp = crate::test_support::temp_home().unwrap();
    let db_path = temp.path().join("retired-projections.db");
    {
        let store = SqliteStore::open(&db_path).unwrap();
        store
            .connection
            .execute_batch(
                "CREATE TABLE work_task_sync_shared_disposal_coverage (
                     project_id TEXT PRIMARY KEY,
                     drift_count INTEGER NOT NULL DEFAULT 0
                 ) STRICT;
                 CREATE INDEX work_task_sync_shared_disposals_invalid
                     ON work_task_sync_shared_disposals(project_id, work_id);
                 CREATE TRIGGER work_task_sync_shared_disposals_cov_insert
                     AFTER INSERT ON work_task_sync_shared_disposals
                     BEGIN SELECT 1; END;",
            )
            .unwrap();
    }
    let open_err = SqliteStore::open(&db_path)
        .err()
        .expect("retired rebuildable objects must refuse ordinary open");
    assert!(
        matches!(open_err, StoreError::InvalidWorkProjection(_)),
        "retired rebuildable objects must require projection repair, got: {open_err:?}"
    );
    let repaired = SqliteStore::repair_rebuildable_projections(&db_path).unwrap();
    assert!(
        repaired.is_healthy(),
        "repaired store must be healthy: {repaired:#?}"
    );
    let reopened = SqliteStore::open(&db_path).unwrap();
    let remaining_retired: i64 = reopened
        .connection
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master
             WHERE name IN (
                 'work_task_sync_shared_disposal_coverage',
                 'work_task_sync_shared_disposals_invalid',
                 'work_task_sync_shared_disposals_cov_insert'
             )",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        remaining_retired, 0,
        "repair must drop retired projection objects and never recreate them"
    );
    drop(reopened);

    // 2. Unknown work_* object or a retired object name with the wrong SQLite
    // type must still refuse as DifferentBuildSchema without mutating.
    let unknown_path = temp.path().join("unknown-work-object.db");
    {
        let store = SqliteStore::open(&unknown_path).unwrap();
        store
            .connection
            .execute_batch("CREATE TABLE work_unknown_projection (id TEXT PRIMARY KEY) STRICT;")
            .unwrap();
    }
    assert!(
        matches!(
            SqliteStore::open(&unknown_path)
                .err()
                .expect("unknown work_* table must refuse ordinary open"),
            StoreError::DifferentBuildSchema
        ),
        "unknown work_* table must refuse as DifferentBuildSchema"
    );
    assert!(
        matches!(
            SqliteStore::repair_rebuildable_projections(&unknown_path).unwrap_err(),
            StoreError::DifferentBuildSchema
        ),
        "projection repair must refuse unknown work_* table"
    );

    let wrong_type_path = temp.path().join("wrong-type-retired.db");
    {
        let store = SqliteStore::open(&wrong_type_path).unwrap();
        store
            .connection
            .execute_batch(
                "CREATE TABLE work_task_sync_shared_disposals_cov_insert (id TEXT PRIMARY KEY) STRICT;",
            )
            .unwrap();
    }
    assert!(
        matches!(
            SqliteStore::repair_rebuildable_projections(&wrong_type_path).unwrap_err(),
            StoreError::DifferentBuildSchema
        ),
        "retired trigger name stored as a table must refuse as DifferentBuildSchema"
    );
}

#[test]
fn retired_reconciliation_triggers_and_shadow_tables_repair_cleanly() {
    // A store carrying all five retired objects (two reconciliation triggers
    // and three redundant shadow tables) refuses ordinary open with
    // InvalidWorkProjection (not DifferentBuildSchema), drops all five during
    // repair_rebuildable_projections, never recreates them, and reopens healthy.
    let temp = crate::test_support::temp_home().unwrap();
    let db_path = temp.path().join("retired-task-sync-shadows.db");
    {
        let store = SqliteStore::open(&db_path).unwrap();
        store
            .connection
            .execute_batch(
                "CREATE TRIGGER work_reconciliation_active_no_update
                     BEFORE UPDATE ON work_task_sync_reconciliation_active
                     BEGIN SELECT RAISE(ABORT, 'active hold cannot be overwritten'); END;
                 CREATE TRIGGER work_reconciliation_active_guard_delete
                     BEFORE DELETE ON work_task_sync_reconciliation_active
                     BEGIN SELECT RAISE(ABORT, 'active hold cannot be deleted'); END;
                 CREATE TABLE work_native_completion_counts (
                     work_id TEXT PRIMARY KEY
                 ) STRICT, WITHOUT ROWID;
                 CREATE TABLE work_project_feed_coverage (
                     project_id TEXT NOT NULL,
                     position INTEGER NOT NULL,
                     PRIMARY KEY(project_id, position)
                 ) STRICT;
                 CREATE TABLE work_task_sync_note_first_admissions (
                     project_id TEXT NOT NULL,
                     work_id TEXT NOT NULL,
                     note_id TEXT NOT NULL,
                     PRIMARY KEY(project_id, work_id, note_id)
                 ) STRICT;",
            )
            .unwrap();
    }
    let open_err = SqliteStore::open(&db_path)
        .err()
        .expect("store with retired triggers and shadow tables must refuse ordinary open");
    assert!(
        matches!(open_err, StoreError::InvalidWorkProjection(_)),
        "retired triggers and shadow tables must require projection repair, got: {open_err:?}"
    );
    let repaired = SqliteStore::repair_rebuildable_projections(&db_path).unwrap();
    assert!(
        repaired.is_healthy(),
        "repaired store must be healthy: {repaired:#?}"
    );
    let reopened = SqliteStore::open(&db_path).unwrap();
    let remaining: i64 = reopened
        .connection
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master
             WHERE name IN (
                 'work_reconciliation_active_no_update',
                 'work_reconciliation_active_guard_delete',
                 'work_native_completion_counts',
                 'work_project_feed_coverage',
                 'work_task_sync_note_first_admissions'
             )",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        remaining, 0,
        "repair must drop all five retired triggers and shadow tables and never recreate them"
    );
    assert!(reopened.verify_all().unwrap().is_healthy());
    drop(reopened);

    // Wrong SQLite object type for a newly retired name still refuses as DifferentBuildSchema.
    let wrong_type_path = temp.path().join("wrong-type-retired-shadow.db");
    {
        let store = SqliteStore::open(&wrong_type_path).unwrap();
        store
            .connection
            .execute_batch(
                "CREATE TABLE work_reconciliation_active_no_update (id TEXT PRIMARY KEY) STRICT;",
            )
            .unwrap();
    }
    assert!(
        matches!(
            SqliteStore::repair_rebuildable_projections(&wrong_type_path).unwrap_err(),
            StoreError::DifferentBuildSchema
        ),
        "retired trigger name stored as a table must refuse as DifferentBuildSchema"
    );
}
