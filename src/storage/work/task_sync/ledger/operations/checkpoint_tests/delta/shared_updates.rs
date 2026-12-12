use super::*;

#[test]
fn strict_completion_correction_refreshes_restored_proof() {
    let mut tree = claimable();
    let task = tree
        .tasks
        .iter_mut()
        .find(|task| task.parent_id.is_none() && task.lifecycle == crate::WorkLifecycle::Open)
        .unwrap();
    task.lifecycle = crate::WorkLifecycle::Completed;
    task.completion = Some(crate::task_sync::SharedCompletion {
        summary: "Original completion".into(),
        completed_at: at(20),
        actor: crate::task_sync::SharedActor::from_actor(&actor("remote")),
    });
    let id = task.id;
    let mut f = Fixture::with_changes(&tree, |tree| {
        let mut task = tree
            .tasks
            .iter()
            .find(|task| task.id == id)
            .unwrap()
            .clone();
        task.completion.as_mut().unwrap().summary = "Corrected completion".into();
        BTreeMap::from([(id, Some(task))])
    });
    f.apply().unwrap();
    let (_, proof) = crate::storage::work::query::latest_restored_record(&f.store.connection, id)
        .unwrap()
        .unwrap();
    assert_eq!(
        proof.history.completion.unwrap().summary,
        "Corrected completion"
    );
    let health = f.store.verify_all().unwrap();
    assert!(health.is_healthy(), "{health:?}");
}

#[test]
fn strict_delta_does_not_refresh_source_only_addition() {
    let tree = claimable();
    let source_only = crate::WorkId(uuid::Uuid::new_v4());
    let mut remote = tree
        .tasks
        .iter()
        .find(|task| task.parent_id.is_none() && task.lifecycle == crate::WorkLifecycle::Open)
        .unwrap()
        .clone();
    remote.id = source_only;
    remote.title = "Source only addition".into();
    remote.external_ref = None;
    remote.prerequisites.clear();
    let mut f = Fixture::with_store_changes_selection(
        &tree,
        |_, tree| {
            let mut selected = tree
                .tasks
                .iter()
                .find(|task| {
                    task.parent_id.is_none() && task.lifecycle == crate::WorkLifecycle::Open
                })
                .unwrap()
                .clone();
            selected.title = "Locally selected edit".into();
            BTreeMap::from([
                (selected.id, Some(selected)),
                (remote.id, Some(remote.clone())),
            ])
        },
        |store, _| {
            let profile = crate::task_sync::progress::ExportProfile {
                include_notes: false,
                origin_machine: None,
            };
            let mut local = store
                .export_task_sync_folder(&tree.project.project_id, &profile)
                .unwrap();
            local.tree.tasks.push(remote.clone());
            local.tree.tasks.sort_by_key(|task| task.id);
            store
                .apply_task_sync_folder(
                    crate::storage::TaskSyncFolderApply {
                        project: &tree.project.project_id,
                        actor: &actor("local"),
                        tree: &local.tree,
                        export_basis: &local.export_basis,
                        profile: &profile,
                        complete: true,
                        now: at(31),
                    },
                    "source-only-preexisting",
                )
                .unwrap();
        },
        |_, _, _| {},
        false,
        Some(source_only),
    );
    crate::storage::work::task_sync::reported::REFRESHED_WORKS
        .with(|works| works.borrow_mut().clear());
    f.apply().unwrap();
    crate::storage::work::task_sync::reported::REFRESHED_WORKS.with(|works| {
        assert_eq!(works.borrow().as_slice(), &[f.selected]);
    });
    assert_eq!(
        f.store.get_work_item(f.selected).unwrap().title,
        "Locally selected edit"
    );
    assert_eq!(
        f.store.get_work_item(source_only).unwrap().title,
        "Source only addition"
    );
    let health = f.store.verify_all().unwrap();
    assert!(health.is_healthy(), "{health:?}");
}
use crate::storage::work::task_sync::baseline;
use crate::storage::work::test_support::{DevelopmentNoopRedactor, actor};
use crate::task_sync::activity::{ActivityNotice, ActivityState};

mod disclosure;

fn claimable() -> crate::task_sync::TaskTree {
    let mut tree = candidate();
    for task in &mut tree.tasks {
        if task.parent_id.is_none() && task.lifecycle == crate::WorkLifecycle::Open {
            task.assigned_to = None;
            task.deferred_until = None;
            task.prerequisites.clear();
        }
    }
    tree
}

fn add_activity(task: &mut crate::task_sync::TaskDocument) {
    let id = ObjectId::mint();
    task.activity.entry("remote".into()).or_default().insert(
        id.clone(),
        ActivityNotice {
            activity_id: id.clone(),
            task_id: task.id,
            origin_machine: "remote".into(),
            actor: crate::task_sync::SharedActor::from_actor(&actor("remote-executor")),
            state: ActivityState::Started,
            state_revision: 1,
            event_id: id,
        },
    );
}

fn claim_local(store: &mut SqliteStore, id: crate::WorkId, second: i64) -> crate::WorkClaim {
    let item = store.get_work_item(id).unwrap();
    store
        .claim_work(
            &crate::ClaimWorkRequest {
                work_id: id,
                expected_work_revision: item.revision,
                expected_run_id: item.active_run_id,
                holder: crate::SessionId("local".into()),
                ttl_seconds: 600,
                recovery_reason: None,
                actor: actor("local"),
                idempotency_key: "local-claim".into(),
                claimed_at: at(second),
            },
            &DevelopmentNoopRedactor,
        )
        .unwrap()
}

#[test]
fn shared_only_delta_applies_under_claims_before_or_after_cut_without_claiming_their_events() {
    for after_cut in [false, true] {
        let mut f = Fixture::with_setup(
            &claimable(),
            |tree| {
                let mut task = tree
                    .tasks
                    .iter()
                    .find(|task| {
                        task.parent_id.is_none() && task.lifecycle == crate::WorkLifecycle::Open
                    })
                    .unwrap()
                    .clone();
                add_activity(&mut task);
                BTreeMap::from([(task.id, Some(task))])
            },
            |store, id| {
                if !after_cut {
                    claim_local(store, id, 31);
                }
            },
        );
        if after_cut {
            claim_local(&mut f.store, f.selected, 35);
        }
        let before = f.store.get_work_item(f.selected).unwrap();
        let payload = f.input.payload.clone();
        let original = f.apply().unwrap();
        let Transition::DeltaImportApplied { receipt, .. } = &original.event.transition else {
            panic!("shared change was deferred");
        };
        assert!(
            receipt
                .tasks
                .iter()
                .all(|task| task.local_record_ids.is_empty())
        );
        assert_eq!(f.store.get_work_item(f.selected).unwrap(), before);
        let current = f
            .store
            .capture_task_documents(
                &f.input.binding.project,
                &f.input.binding.profile,
                [f.selected],
            )
            .unwrap();
        let crate::task_sync::CapturedTask::Present(current) = &current.documents[&f.selected]
        else {
            panic!("present task expected");
        };
        assert_eq!(
            current.as_ref(),
            payload.documents[&f.selected].as_ref().unwrap()
        );
        let baseline =
            baseline::entries(&f.store.connection, &f.input.binding.project, [f.selected]).unwrap();
        assert_eq!(
            baseline[&f.selected].document,
            payload.documents[&f.selected]
        );
        assert_eq!(f.input.payload, payload);
        assert_eq!(
            f.store
                .completed_task_sync_delta_import(&f.input.binding_id, &f.input.intent)
                .unwrap(),
            Some(original)
        );
        let health = f.store.verify_all().unwrap();
        assert!(health.is_healthy(), "{health:?}");
    }
}

#[test]
fn a_mixed_delta_defers_its_shared_members_with_its_governing_changes() {
    let mut f = Fixture::with_setup(
        &claimable(),
        |tree| {
            let mut task = tree
                .tasks
                .iter()
                .find(|task| {
                    task.parent_id.is_none() && task.lifecycle == crate::WorkLifecycle::Open
                })
                .unwrap()
                .clone();
            task.title.push_str(" resolved");
            add_activity(&mut task);
            BTreeMap::from([(task.id, Some(task))])
        },
        |store, id| {
            claim_local(store, id, 31);
        },
    );
    let before = f
        .store
        .export_task_sync_folder(&f.input.binding.project, &f.input.binding.profile)
        .unwrap();
    let old_head = baseline::head(&f.store.connection, &f.input.binding.project).unwrap();
    let completed = f.apply().unwrap();
    assert!(matches!(
        completed.event.transition,
        Transition::PlanningDeferred { .. }
    ));
    assert_eq!(
        f.store
            .export_task_sync_folder(&f.input.binding.project, &f.input.binding.profile)
            .unwrap(),
        before
    );
    assert_eq!(
        baseline::head(&f.store.connection, &f.input.binding.project).unwrap(),
        old_head
    );
    let health = f.store.verify_all().unwrap();
    assert!(health.is_healthy(), "{health:?}");
}

#[test]
#[allow(
    clippy::too_many_lines,
    reason = "one deferred workflow checks the complete mixed successor and its receipt"
)]
fn a_mixed_successor_applies_shared_members_after_normal_local_completion() {
    use crate::storage::work::test_support::{checkpoint, complete, evidence};
    let mut tree = claimable();
    tree.tasks
        .retain(|task| task.parent_id.is_none() && task.lifecycle == crate::WorkLifecycle::Open);
    tree.tasks.truncate(1);
    tree.tasks[0].acceptance_bindings.clear();
    tree.tasks[0].evaluation_mode = None;
    tree.project.notes_included = true;
    let mut independent = tree.tasks[0].clone();
    independent.id = crate::WorkId(uuid::Uuid::new_v4());
    independent.external_ref = None;
    independent.title = "Independent shared-only task".into();
    tree.tasks.push(independent);
    tree.tasks.sort_by_key(|task| task.id);
    let mut f = Fixture::with_setup(
        &tree,
        |tree| {
            let mut task = tree.tasks[0].clone();
            task.title.push_str(" resolved");
            add_activity(&mut task);
            let mut shared = tree.tasks[1].clone();
            shared.notes.push(crate::task_sync::notes::SharedNote {
                id: ObjectId::mint(),
                kind: crate::task_sync::notes::SharedNoteKind::Generic,
                body: "Independent shared-only note".into(),
                author: crate::task_sync::SharedActor::from_actor(&actor("peer")),
                recorded_at: at(35),
                origin_machine: "remote".into(),
            });
            BTreeMap::from([(task.id, Some(task)), (shared.id, Some(shared))])
        },
        |store, id| {
            claim_local(store, id, 31);
        },
    );
    let original = f.apply().unwrap();
    let Transition::PlanningDeferred { hold, .. } = &original.event.transition else {
        panic!("mixed candidate must defer as a whole");
    };
    let hold = f
        .store
        .task_sync_reconciliation_hold(hold)
        .unwrap()
        .unwrap();
    assert!(
        f.input
            .intent
            .candidate
            .changed
            .iter()
            .all(|id| hold.seeds.contains(id))
    );
    let claim = f.store.claim_fixture(f.selected);
    let item = f.store.get_work_item(f.selected).unwrap();
    let proof = evidence(&mut f.store, &item, &claim, "local", "proof", 41);
    checkpoint(
        &mut f.store,
        &item,
        &claim,
        "local",
        "checkpoint",
        42,
        std::slice::from_ref(&proof),
    );
    complete(&mut f.store, &item, &claim, "local", &proof, "complete", 43).unwrap();
    let completed = f
        .store
        .export_task_sync_folder(&f.input.binding.project, &f.input.binding.profile)
        .unwrap();
    let native_activity = completed
        .tree
        .tasks
        .iter()
        .find(|task| task.id == f.selected)
        .unwrap()
        .activity["fixture-host"]
        .clone();
    assert_eq!(native_activity.len(), 1);
    assert!(
        native_activity.values().all(|notice| {
            notice.state == ActivityState::Finished && notice.state_revision == 2
        })
    );
    let mut request = deferred::successor_request(&f, &original);
    request.intent.candidate.directory = retention::delta::candidate_directory(
        &f.input.binding.repository.git_directory,
        request.intent.operation,
    );
    let mut payload = f.input.payload.clone();
    payload.operation = request.intent.operation;
    payload.output.inventory_root = InventoryRoot::parse(
        &baseline::next_root(
            &f.store.connection,
            &f.input.binding.project,
            &payload.documents,
        )
        .unwrap(),
    )
    .unwrap();
    request.intent.candidate.output = payload.output.clone();
    request.intent.candidate.content_fingerprint =
        CanonicalObject::freeze(&payload).unwrap().key().clone();
    let retained = f
        .store
        .retain_task_sync_planning_successor(
            &f.input.binding_id,
            &request,
            &payload,
            at(70),
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    let applied = f
        .store
        .apply_task_sync_planning_successor(&f.input.binding, &retained, &DevelopmentNoopRedactor)
        .unwrap();
    let current = f
        .store
        .export_task_sync_folder(&f.input.binding.project, &f.input.binding.profile)
        .unwrap();
    let admitted = baseline::entries(
        &f.store.connection,
        &f.input.binding.project,
        payload.documents.keys().copied(),
    )
    .unwrap();
    for task in payload.documents.values().flatten() {
        assert_eq!(admitted[&task.id].document.as_ref(), Some(task));
        let mut expected = task.clone();
        if task.id == f.selected {
            expected
                .activity
                .insert("fixture-host".into(), native_activity.clone());
        }
        assert_eq!(
            current
                .tree
                .tasks
                .iter()
                .find(|actual| actual.id == task.id),
            Some(&expected)
        );
    }
    let Transition::PlanningSuccessorApplied { receipt, .. } = applied.event.transition else {
        panic!("successor receipt expected");
    };
    assert_eq!(receipt.tasks.len(), 2);
    let health = f.store.verify_all().unwrap();
    assert!(health.is_healthy(), "{health:?}");
}

#[test]
fn strict_returned_completion_keeps_exact_input_while_next_export_closes_native_episode() {
    let mut f = Fixture::with_store_changes(
        &claimable(),
        |store, tree| {
            let work = store
                .create_work(
                    &crate::storage::work::test_support::root_request(
                        &tree.project.project_id.0,
                        "new-native",
                        31,
                    ),
                    &DevelopmentNoopRedactor,
                )
                .unwrap();
            crate::storage::work::test_support::claim(
                store,
                &work,
                "expired",
                "short-claim",
                32,
                1,
            );
            let profile = crate::task_sync::progress::ExportProfile {
                include_notes: false,
                origin_machine: Some("local".into()),
            };
            let mut task = store
                .export_task_sync_folder(&tree.project.project_id, &profile)
                .unwrap()
                .tree
                .tasks
                .into_iter()
                .find(|task| task.id == work.work_id)
                .unwrap();
            task.lifecycle = crate::WorkLifecycle::Completed;
            task.completion = Some(crate::task_sync::SharedCompletion {
                summary: "Finished remotely".into(),
                completed_at: at(34),
                actor: crate::task_sync::SharedActor::from_actor(&actor("remote")),
            });
            BTreeMap::from([(task.id, Some(task))])
        },
        |_, _| {},
        |_, _, _| {},
    );
    let incoming = f.input.payload.documents[&f.selected].clone().unwrap();
    let original_payload = f.input.payload.clone();
    assert!(
        incoming.activity["local"]
            .values()
            .all(|notice| notice.state == ActivityState::Started)
    );
    let applied = f.apply().unwrap();
    let Transition::DeltaImportApplied { receipt, .. } = &applied.event.transition else {
        panic!("completion expected");
    };
    assert_ne!(receipt.tasks[0].local_record_ids, Vec::<ObjectId>::new());
    let baseline =
        baseline::entries(&f.store.connection, &f.input.binding.project, [f.selected]).unwrap();
    assert_eq!(baseline[&f.selected].document.as_ref(), Some(&incoming));
    assert_eq!(f.input.payload, original_payload);
    let outgoing = f
        .store
        .export_task_sync_folder(&f.input.binding.project, &f.input.binding.profile)
        .unwrap();
    let actual = outgoing
        .tree
        .tasks
        .iter()
        .find(|task| task.id == f.selected)
        .unwrap();
    assert!(crate::task_sync::shared::governing_equal(&incoming, actual));
    assert!(
        actual.activity["local"]
            .values()
            .all(|notice| notice.state == ActivityState::Abandoned)
    );
    assert_ne!(actual, &incoming);
    assert_eq!(
        f.store
            .completed_task_sync_delta_import(&f.input.binding_id, &f.input.intent)
            .unwrap(),
        Some(applied)
    );
    let health = f.store.verify_all().unwrap();
    assert!(health.is_healthy(), "{health:?}");
}

#[test]
#[allow(
    clippy::too_many_lines,
    reason = "end-to-end deferred strict-delta successor applying completion text correction and terminal scalars"
)]
fn a_deferred_successor_applies_completion_text_correction_and_terminal_scalars() {
    use crate::storage::work::test_support::{checkpoint, complete, evidence};

    let mut tree = claimable();
    tree.tasks
        .retain(|task| task.parent_id.is_none() && task.lifecycle == crate::WorkLifecycle::Open);
    tree.tasks.truncate(1);
    tree.tasks[0].acceptance_bindings.clear();
    tree.tasks[0].evaluation_mode = None;
    let mut completed_task = tree.tasks[0].clone();
    completed_task.id = crate::WorkId(uuid::Uuid::new_v4());
    completed_task.external_ref = None;
    completed_task.title = "Already completed task".into();
    completed_task.outcome = "Original completed outcome".into();
    completed_task.lifecycle = crate::WorkLifecycle::Completed;
    completed_task.completion = Some(crate::task_sync::SharedCompletion {
        summary: "Initial reported summary".into(),
        completed_at: at(25),
        actor: crate::task_sync::SharedActor::from_actor(&actor("peer")),
    });
    let completed_id = completed_task.id;
    let open_id = tree.tasks[0].id;
    tree.tasks.push(completed_task);
    tree.tasks.sort_by_key(|task| task.id);

    let mut f = Fixture::with_setup(
        &tree,
        |tree| {
            let mut open = tree.tasks.iter().find(|t| t.id == open_id).unwrap().clone();
            open.title.push_str(" updated");
            add_activity(&mut open);
            let mut done = tree
                .tasks
                .iter()
                .find(|t| t.id == completed_id)
                .unwrap()
                .clone();
            done.outcome = "Corrected completed outcome".into();
            done.priority = 0;
            done.completion.as_mut().unwrap().summary = "Corrected via successor".into();
            BTreeMap::from([(open.id, Some(open)), (done.id, Some(done))])
        },
        |store, _| {
            claim_local(store, open_id, 31);
        },
    );

    let original = f.apply().unwrap();
    assert!(
        matches!(
            original.event.transition,
            Transition::PlanningDeferred { .. }
        ),
        "held open task must defer the batch as a whole"
    );

    let claim = f.store.claim_fixture(open_id);
    let item = f.store.get_work_item(open_id).unwrap();
    let proof = evidence(&mut f.store, &item, &claim, "local", "proof", 41);
    checkpoint(
        &mut f.store,
        &item,
        &claim,
        "local",
        "checkpoint",
        42,
        std::slice::from_ref(&proof),
    );
    complete(&mut f.store, &item, &claim, "local", &proof, "complete", 43).unwrap();

    let mut request = deferred::successor_request(&f, &original);
    request.intent.candidate.directory = retention::delta::candidate_directory(
        &f.input.binding.repository.git_directory,
        request.intent.operation,
    );
    let mut payload = f.input.payload.clone();
    payload.operation = request.intent.operation;
    payload.output.inventory_root = InventoryRoot::parse(
        &baseline::next_root(
            &f.store.connection,
            &f.input.binding.project,
            &payload.documents,
        )
        .unwrap(),
    )
    .unwrap();
    request.intent.candidate.output = payload.output.clone();
    request.intent.candidate.content_fingerprint =
        CanonicalObject::freeze(&payload).unwrap().key().clone();
    let retained = f
        .store
        .retain_task_sync_planning_successor(
            &f.input.binding_id,
            &request,
            &payload,
            at(70),
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    f.store
        .apply_task_sync_planning_successor(&f.input.binding, &retained, &DevelopmentNoopRedactor)
        .unwrap();

    let updated = f.store.get_work_item(completed_id).unwrap();
    assert_eq!(updated.outcome, "Corrected completed outcome");
    assert_eq!(updated.priority, 0);
    assert_eq!(
        crate::storage::work::task_sync::shared::current_completion(
            &f.store.connection,
            completed_id
        )
        .unwrap()
        .unwrap()
        .summary,
        "Corrected via successor"
    );
    assert_eq!(
        f.store
            .task_sync_completion_text_correction(completed_id)
            .unwrap(),
        Some((
            "Initial reported summary".into(),
            "Corrected via successor".into()
        ))
    );
    let health = f.store.verify_all().unwrap();
    assert!(health.is_healthy(), "{health:?}");
}

#[test]
fn strict_delta_shared_disposal_admission_verifies_after_cut_and_doctor() {
    let mut tree = claimable();
    let template = tree
        .tasks
        .iter()
        .find(|task| task.parent_id.is_none() && task.lifecycle == crate::WorkLifecycle::Open)
        .unwrap()
        .clone();
    let replacement_id = template.id;
    let disposed_id = crate::WorkId::new();
    let mut disposed = template;
    disposed.id = disposed_id;
    disposed.title = "Strict delta disposed task".into();
    disposed.external_ref = None;
    disposed.prerequisites.clear();
    disposed.lifecycle = crate::WorkLifecycle::Cancelled;
    disposed.disposal_reason = Some("Initial restored cancel".into());
    tree.tasks.push(disposed);
    tree.tasks.sort_by_key(|task| task.id);

    let mut f = Fixture::with_changes(&tree, |tree| {
        let mut updated = tree
            .tasks
            .iter()
            .find(|task| task.id == disposed_id)
            .unwrap()
            .clone();
        updated.lifecycle = crate::WorkLifecycle::Superseded;
        updated.superseded_by = Some(replacement_id);
        updated.disposal_reason = Some("Strict delta shared supersession".into());
        BTreeMap::from([(disposed_id, Some(updated))])
    });
    let applied = f.apply().unwrap();
    let Transition::DeltaImportApplied { receipt, .. } = &applied.event.transition else {
        panic!("expected strict delta shared disposal apply");
    };
    assert_eq!(
        receipt
            .after_cut
            .anchor
            .as_ref()
            .map(|anchor| anchor.object_kind.as_str()),
        Some(crate::storage::work::task_sync::shared_disposal::SHARED_DISPOSAL_ADMISSION_KIND)
    );
    assert_eq!(
        f.store
            .completed_task_sync_delta_import(&f.input.binding_id, &f.input.intent)
            .unwrap(),
        Some(applied)
    );
    let captured = f
        .store
        .capture_task_documents(
            &f.input.binding.project,
            &f.input.binding.profile,
            [disposed_id],
        )
        .unwrap();
    let crate::task_sync::CapturedTask::Present(doc) = &captured.documents[&disposed_id] else {
        panic!("expected present task document");
    };
    assert_eq!(doc.lifecycle, crate::WorkLifecycle::Superseded);
    assert_eq!(doc.superseded_by, Some(replacement_id));
    assert_eq!(
        doc.disposal_reason.as_deref(),
        Some("Strict delta shared supersession")
    );
    let health = f.store.verify_all().unwrap();
    assert!(health.is_healthy(), "{health:?}");
}

#[test]
fn strict_delta_after_cut_rejects_planning_only_and_partial_admission_prefixes() {
    let mut tree = claimable();
    let template = tree
        .tasks
        .iter()
        .find(|task| task.parent_id.is_none() && task.lifecycle == crate::WorkLifecycle::Open)
        .unwrap()
        .clone();
    let replacement_id = template.id;
    let first_id = crate::WorkId::new();
    let second_id = crate::WorkId::new();
    for (id, title) in [
        (first_id, "First disposed task"),
        (second_id, "Second disposed task"),
    ] {
        let mut disposed = template.clone();
        disposed.id = id;
        disposed.title = title.into();
        disposed.external_ref = None;
        disposed.prerequisites.clear();
        disposed.lifecycle = crate::WorkLifecycle::Cancelled;
        disposed.disposal_reason = Some("Initial restored cancel".into());
        tree.tasks.push(disposed);
    }
    tree.tasks.sort_by_key(|task| task.id);

    let mut f = Fixture::with_changes(&tree, |tree| {
        let mut updates = BTreeMap::new();
        for (id, reason) in [
            (first_id, "Strict delta shared supersession 1"),
            (second_id, "Strict delta shared supersession 2"),
        ] {
            let mut updated = tree
                .tasks
                .iter()
                .find(|task| task.id == id)
                .unwrap()
                .clone();
            updated.lifecycle = crate::WorkLifecycle::Superseded;
            updated.superseded_by = Some(replacement_id);
            updated.disposal_reason = Some(reason.into());
            updates.insert(id, Some(updated));
        }
        updates
    });
    let applied = f.apply().unwrap();
    let Transition::DeltaImportApplied { receipt, .. } = &applied.event.transition else {
        panic!("expected strict delta shared disposal apply");
    };
    let planning: crate::task_sync::delta::DeltaPlanning = SqliteStore::get_typed_object_on(
        &f.store.connection,
        &receipt.planning,
        "task_sync_delta_planning",
    )
    .unwrap()
    .unwrap();
    let after_pos = receipt.after_cut.position.position;
    let planning_pos = after_pos - 2;
    let first_adm_pos = after_pos - 1;
    let first_adm_id: String = f
        .store
        .connection
        .query_row(
            "SELECT object_id FROM work_feed_entries
             WHERE feed_kind = 'project' AND feed_id = ?1 AND position = ?2",
            rusqlite::params![f.input.binding.project.0.as_str(), first_adm_pos],
            |row| row.get(0),
        )
        .unwrap();

    let max_admissions = f.input.intent.candidate.changed.len();
    // Full cut (second of two admissions) verifies cleanly.
    crate::storage::work::task_sync::shared_disposal::verify_delta_after_cut_on(
        &f.store.connection,
        &f.input.binding.project,
        &planning.local_planning,
        &receipt.after_cut,
        applied.event.recorded_at,
        max_admissions,
    )
    .unwrap();

    // Oversized after_cut span beyond the candidate's changed-member bound
    // MUST be rejected before scanning/allocating feed rows.
    let mut oversized = receipt.after_cut.clone();
    oversized.position.position = planning_pos + i64::try_from(max_admissions).unwrap() + 10_000;
    let oversized_err =
        crate::storage::work::task_sync::shared_disposal::verify_delta_after_cut_on(
            &f.store.connection,
            &f.input.binding.project,
            &planning.local_planning,
            &oversized,
            applied.event.recorded_at,
            max_admissions,
        )
        .unwrap_err();
    assert!(
        oversized_err
            .to_string()
            .contains("exceeds its delta candidate member bound"),
        "oversized after_cut must fail closed before scanning feed rows: {oversized_err}"
    );

    // Planning-only prefix MUST be rejected because admissions follow it.
    let mut planning_only = receipt.after_cut.clone();
    planning_only.position.position = planning_pos;
    planning_only.anchor = Some(crate::task_sync::progress::FeedAnchor {
        object_kind: crate::storage::work::task_sync::folder::IMPORT_PLANNING_KIND.into(),
        object_id: planning.local_planning.clone(),
    });
    assert!(
        crate::storage::work::task_sync::shared_disposal::verify_delta_after_cut_on(
            &f.store.connection,
            &f.input.binding.project,
            &planning.local_planning,
            &planning_only,
            applied.event.recorded_at,
            max_admissions,
        )
        .is_err(),
        "planning-only prefix must be rejected when admissions follow"
    );

    // First-of-two admission prefix MUST be rejected because a second admission follows it.
    let mut first_only = receipt.after_cut.clone();
    first_only.position.position = first_adm_pos;
    first_only.anchor = Some(crate::task_sync::progress::FeedAnchor {
        object_kind:
            crate::storage::work::task_sync::shared_disposal::SHARED_DISPOSAL_ADMISSION_KIND.into(),
        object_id: ObjectId::from_stored(first_adm_id).unwrap(),
    });
    assert!(
        crate::storage::work::task_sync::shared_disposal::verify_delta_after_cut_on(
            &f.store.connection,
            &f.input.binding.project,
            &planning.local_planning,
            &first_only,
            applied.event.recorded_at,
            max_admissions,
        )
        .is_err(),
        "first-of-two admission prefix must be rejected"
    );

    let health = f.store.verify_all().unwrap();
    assert!(health.is_healthy(), "{health:?}");

    // Receipt-first retry succeeds while the admission batch and its work_id
    // bindings stay intact.
    assert!(
        f.store
            .completed_task_sync_delta_import(&f.input.binding_id, &f.input.intent)
            .unwrap()
            .is_some(),
        "receipt-first retry must succeed on intact shared disposal admission cut"
    );
}

#[test]
#[allow(
    clippy::too_many_lines,
    reason = "end-to-end mixed deferred strict-delta successor settling an additive note on a reconciled shared supersession"
)]
fn a_deferred_successor_settles_additive_note_on_reconciled_shared_supersession() {
    use crate::storage::work::test_support::{checkpoint, complete, evidence};

    let mut tree = claimable();
    tree.project.notes_included = true;
    tree.tasks
        .retain(|task| task.parent_id.is_none() && task.lifecycle == crate::WorkLifecycle::Open);
    tree.tasks.truncate(1);
    tree.tasks[0].acceptance_bindings.clear();
    tree.tasks[0].evaluation_mode = None;
    let open_id = tree.tasks[0].id;

    let mut replacement = tree.tasks[0].clone();
    replacement.id = crate::WorkId::new();
    replacement.external_ref = None;
    replacement.title = "Replacement task R".into();
    let replacement_id = replacement.id;

    let mut disposed = tree.tasks[0].clone();
    disposed.id = crate::WorkId::new();
    disposed.external_ref = None;
    disposed.title = "Disposed task T".into();
    disposed.lifecycle = crate::WorkLifecycle::Cancelled;
    disposed.disposal_reason = Some("Native local cancel".into());
    let disposed_id = disposed.id;

    tree.tasks.push(replacement);
    tree.tasks.push(disposed);
    tree.tasks.sort_by_key(|task| task.id);

    let additive_note = crate::task_sync::notes::SharedNote {
        id: ObjectId::mint(),
        kind: crate::task_sync::notes::SharedNoteKind::Generic,
        body: "Additive note settled after shared supersession".into(),
        author: crate::task_sync::SharedActor::from_actor(&actor("peer")),
        recorded_at: at(35),
        origin_machine: "peer-host".into(),
    };

    // Step 1: apply an initial strict delta that reconciles disposed_id from
    // native Cancelled -> admitted shared Superseded(R).
    let mut reconciled_disposed = tree
        .tasks
        .iter()
        .find(|t| t.id == disposed_id)
        .unwrap()
        .clone();
    reconciled_disposed.lifecycle = crate::WorkLifecycle::Superseded;
    reconciled_disposed.superseded_by = Some(replacement_id);
    reconciled_disposed.disposal_reason = Some("Admitted shared supersession".into());
    let mut f = Fixture::with_changes(&tree, |_| {
        BTreeMap::from([(disposed_id, Some(reconciled_disposed.clone()))])
    });
    let first_applied = f.apply().unwrap();
    let DeltaBasis::Incoming {
        source_after: first_source_after,
        ..
    } = f.input.intent.basis.clone()
    else {
        panic!("expected incoming delta basis");
    };
    let native_before = f.store.get_work_item(disposed_id).unwrap();
    assert_eq!(native_before.lifecycle, crate::WorkLifecycle::Cancelled);

    // Step 2: claim open_id locally, then submit a second strict delta anchored
    // on `first_applied` carrying a live-held edit on open_id plus an additive
    // note on the already-reconciled Superseded(R) disposed_id.
    claim_local(&mut f.store, open_id, 40);
    let mut open_next = tree.tasks.iter().find(|t| t.id == open_id).unwrap().clone();
    open_next.title.push_str(" updated");
    add_activity(&mut open_next);
    let mut disposed_next = reconciled_disposed.clone();
    disposed_next.notes.push(additive_note.clone());
    let changes = BTreeMap::from([
        (open_id, Some(open_next)),
        (disposed_id, Some(disposed_next)),
    ]);

    let old_open = tree.tasks.iter().find(|t| t.id == open_id).unwrap();
    let mut source_root = first_source_after.membership.inventory_root;
    source_root = source_root.excluding(old_open).unwrap();
    source_root = source_root
        .including(changes[&open_id].as_ref().unwrap())
        .unwrap();
    source_root = source_root.excluding(&reconciled_disposed).unwrap();
    source_root = source_root
        .including(changes[&disposed_id].as_ref().unwrap())
        .unwrap();
    let source_output = OutputMembership {
        inventory_root: source_root,
        profile: f.input.binding.profile.clone(),
    };
    let head = baseline::head(&f.store.connection, &f.input.binding.project)
        .unwrap()
        .unwrap();
    let local_output = OutputMembership {
        inventory_root: InventoryRoot::parse(
            &baseline::next_root(&f.store.connection, &f.input.binding.project, &changes).unwrap(),
        )
        .unwrap(),
        profile: f.input.binding.profile.clone(),
    };
    let operation = uuid::Uuid::new_v4();
    let payload = DeltaCandidatePayload {
        format: DELTA_PAYLOAD_FORMAT.into(),
        project_id: f.input.binding.project.clone(),
        operation,
        output: local_output.clone(),
        documents: changes.clone(),
    };
    let fingerprint = CanonicalObject::freeze(&operation).unwrap().key().clone();
    let commit = crate::task_sync::ledger::RetainedCommit {
        oid: fingerprint.as_str()[..first_source_after.commit.oid.len()].into(),
        tree: fingerprint.as_str()[..first_source_after.commit.oid.len()].into(),
        parents: vec![first_source_after.commit.oid.clone()],
        retention_ref: format!("refs/engram/task-sync/exchange/{operation}/commit"),
        raw_bytes_fingerprint: fingerprint.clone(),
    };
    let cut = producing_origin::cut_on(&f.store.connection, &f.input.binding.project).unwrap();
    let intent = DeltaIntent {
        operation,
        key: operation.to_string(),
        direction: Direction::Incoming,
        actor: f.input.binding.actor.clone(),
        producer: fingerprint,
        expected_head: None,
        common_commit: None,
        local_cut: OriginQualifiedCut {
            binding: f.input.binding_id.clone(),
            origin: f.input.binding.store.origin.clone().unwrap(),
            restore_occurrence: f.input.binding.store.restore_occurrence,
            position: FeedPosition {
                feed: FeedId::Project(f.input.binding.project.clone()),
                position: cut.position,
            },
            anchor: cut.anchor,
        },
        basis: DeltaBasis::Incoming {
            source_before: Box::new(IncomingSourceBasis {
                anchor: IncomingSourceAnchor::Applied {
                    outcome: first_applied.outcome,
                },
                snapshot: *first_source_after,
            }),
            source_after: Box::new(MembershipSnapshot {
                commit: commit.clone(),
                membership: source_output,
            }),
            source_changed: changes.keys().copied().collect(),
            local_before: Box::new(DestinationPlanningBasis {
                baseline: head.record,
                membership: OutputMembership {
                    inventory_root: InventoryRoot::parse(&head.inventory_root).unwrap(),
                    profile: f.input.binding.profile.clone(),
                },
            }),
        },
        candidate: RetainedDeltaCandidate {
            operation,
            directory: retention::delta::candidate_directory(
                &f.input.binding.repository.git_directory,
                operation,
            ),
            content_fingerprint: CanonicalObject::freeze(&payload).unwrap().key().clone(),
            output: local_output,
            changed: changes.keys().copied().collect(),
        },
    };
    payload
        .validate(&f.input.binding_id, &f.input.binding, &intent)
        .unwrap();
    retention::delta::retain_candidate(&f.input.binding_id, &f.input.binding, &intent, &payload)
        .unwrap();
    let commits = f
        .input
        .binding
        .repository
        .git_directory
        .join("engram-task-sync-commits");
    {
        let reservation =
            retention::audit::AuditReservation::acquire(&f.input.binding.repository.git_directory)
                .unwrap();
        reservation
            .reserve_artifact(
                operation,
                retention::audit::journal::Family::Commit,
                &commit,
            )
            .unwrap();
    }
    std::fs::create_dir_all(&commits).unwrap();
    std::fs::write(
        commits.join(format!("{operation}.json")),
        crate::canonical::canonical_bytes(&commit).unwrap(),
    )
    .unwrap();
    f.input.intent = intent;
    f.input.payload = payload;

    let original = f.apply().unwrap();
    assert!(
        matches!(
            original.event.transition,
            Transition::PlanningDeferred { .. }
        ),
        "held open task must defer the mixed candidate"
    );

    // Release live work on open_id so the deferred successor can settle.
    let claim = f.store.claim_fixture(open_id);
    let item = f.store.get_work_item(open_id).unwrap();
    let proof = evidence(&mut f.store, &item, &claim, "local", "proof", 41);
    checkpoint(
        &mut f.store,
        &item,
        &claim,
        "local",
        "checkpoint",
        42,
        std::slice::from_ref(&proof),
    );
    complete(&mut f.store, &item, &claim, "local", &proof, "complete", 43).unwrap();

    // Retain and settle the deferred successor: the reconciled task now matches
    // the successor's effective Superseded(R) document and only adds a note.
    let mut request = deferred::successor_request(&f, &original);
    request.intent.candidate.directory = retention::delta::candidate_directory(
        &f.input.binding.repository.git_directory,
        request.intent.operation,
    );
    let mut payload = f.input.payload.clone();
    payload.operation = request.intent.operation;
    payload.output.inventory_root = InventoryRoot::parse(
        &baseline::next_root(
            &f.store.connection,
            &f.input.binding.project,
            &payload.documents,
        )
        .unwrap(),
    )
    .unwrap();
    request.intent.candidate.output = payload.output.clone();
    request.intent.candidate.content_fingerprint =
        CanonicalObject::freeze(&payload).unwrap().key().clone();
    let retained = f
        .store
        .retain_task_sync_planning_successor(
            &f.input.binding_id,
            &request,
            &payload,
            at(70),
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    f.store
        .apply_task_sync_planning_successor(&f.input.binding, &retained, &DevelopmentNoopRedactor)
        .unwrap();

    // Native row stays Cancelled at its original revision, while the effective
    // captured document preserves Superseded(R) AND carries the settled note.
    let native_after = f.store.get_work_item(disposed_id).unwrap();
    assert_eq!(native_after.lifecycle, crate::WorkLifecycle::Cancelled);
    assert_eq!(native_after.revision, native_before.revision);
    let captured = f
        .store
        .capture_task_documents(
            &f.input.binding.project,
            &f.input.binding.profile,
            [disposed_id],
        )
        .unwrap();
    let crate::task_sync::CapturedTask::Present(doc) = &captured.documents[&disposed_id] else {
        panic!("expected present task document");
    };
    assert_eq!(doc.lifecycle, crate::WorkLifecycle::Superseded);
    assert_eq!(doc.superseded_by, Some(replacement_id));
    assert_eq!(
        doc.disposal_reason.as_deref(),
        Some("Admitted shared supersession")
    );
    assert!(
        doc.notes.iter().any(|note| note.id == additive_note.id),
        "expected additive note to settle onto reconciled task: {:?}",
        doc.notes
    );
    let health = f.store.verify_all().unwrap();
    assert!(health.is_healthy(), "{health:?}");
}

#[test]
fn strict_delta_refuses_deferring_shared_disposal_reconciliation_alongside_live_work() {
    let mut tree = claimable();
    tree.tasks
        .retain(|task| task.parent_id.is_none() && task.lifecycle == crate::WorkLifecycle::Open);
    tree.tasks.truncate(1);
    tree.tasks[0].acceptance_bindings.clear();
    tree.tasks[0].evaluation_mode = None;
    let open_id = tree.tasks[0].id;

    let mut replacement = tree.tasks[0].clone();
    replacement.id = crate::WorkId::new();
    replacement.external_ref = None;
    replacement.title = "Replacement R".into();
    let replacement_id = replacement.id;

    let mut disposed = tree.tasks[0].clone();
    disposed.id = crate::WorkId::new();
    disposed.external_ref = None;
    disposed.title = "Disposed task T".into();
    disposed.lifecycle = crate::WorkLifecycle::Cancelled;
    disposed.disposal_reason = Some("Native local cancel".into());
    let disposed_id = disposed.id;

    tree.tasks.push(replacement);
    tree.tasks.push(disposed);
    tree.tasks.sort_by_key(|task| task.id);

    let mut f = Fixture::with_setup(
        &tree,
        |tree| {
            let mut open = tree.tasks.iter().find(|t| t.id == open_id).unwrap().clone();
            open.title.push_str(" updated");
            add_activity(&mut open);
            let mut sup = tree
                .tasks
                .iter()
                .find(|t| t.id == disposed_id)
                .unwrap()
                .clone();
            sup.lifecycle = crate::WorkLifecycle::Superseded;
            sup.superseded_by = Some(replacement_id);
            sup.disposal_reason = Some("Shared supersession alongside live work".into());
            BTreeMap::from([(open.id, Some(open)), (sup.id, Some(sup))])
        },
        |store, _| {
            claim_local(store, open_id, 31);
        },
    );

    let err = f.apply().unwrap_err();
    assert!(
        err.to_string()
            .contains("deferred planning cannot include shared-disposal reconciliation"),
        "expected explicit refusal before creating a hold, got: {err}"
    );
    let hold_count: i64 = f
        .store
        .connection
        .query_row(
            "SELECT COUNT(*) FROM work_task_sync_reconciliation_holds",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(hold_count, 0, "refused candidate must leave no hold");
    assert!(f.store.verify_all().unwrap().is_healthy());

    // A non-monotonic disposal change (Superseded(R) -> Cancelled) alongside
    // live work cannot be settled by a deferred successor either; refuse it
    // before creating a hold with its own unsupported-terminal wording.
    let mut tree_non_mono = tree.clone();
    let sup_task = tree_non_mono
        .tasks
        .iter_mut()
        .find(|task| task.id == disposed_id)
        .unwrap();
    sup_task.lifecycle = crate::WorkLifecycle::Superseded;
    sup_task.superseded_by = Some(replacement_id);
    sup_task.disposal_reason = Some("Initial supersession".into());
    let mut f_non_mono = Fixture::with_setup(
        &tree_non_mono,
        |tree| {
            let mut open = tree.tasks.iter().find(|t| t.id == open_id).unwrap().clone();
            open.title.push_str(" updated");
            add_activity(&mut open);
            let mut rev = tree
                .tasks
                .iter()
                .find(|t| t.id == disposed_id)
                .unwrap()
                .clone();
            rev.lifecycle = crate::WorkLifecycle::Cancelled;
            rev.superseded_by = None;
            rev.disposal_reason = Some("Non-monotonic reversal".into());
            BTreeMap::from([(open.id, Some(open)), (rev.id, Some(rev))])
        },
        |store, _| {
            claim_local(store, open_id, 31);
        },
    );
    let non_mono_err = f_non_mono.apply().unwrap_err();
    assert!(
        non_mono_err
            .to_string()
            .contains("deferred planning cannot include unsupported terminal disposal change"),
        "expected explicit unsupported-terminal refusal before creating a hold, got: {non_mono_err}"
    );
    let non_mono_holds: i64 = f_non_mono
        .store
        .connection
        .query_row(
            "SELECT COUNT(*) FROM work_task_sync_reconciliation_holds",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        non_mono_holds, 0,
        "refused non-monotonic candidate must leave no hold"
    );

    // Returning a shared-reconciled Superseded(R) task back to its native
    // Cancelled state alongside live work must also be refused before creating
    // a hold (successor derivation would reject it against effective Superseded).
    let mut reconciled_disposed = tree
        .tasks
        .iter()
        .find(|t| t.id == disposed_id)
        .unwrap()
        .clone();
    reconciled_disposed.lifecycle = crate::WorkLifecycle::Superseded;
    reconciled_disposed.superseded_by = Some(replacement_id);
    reconciled_disposed.disposal_reason = Some("Previously admitted supersession".into());
    let mut f_revert = Fixture::with_changes(&tree, |_| {
        BTreeMap::from([(disposed_id, Some(reconciled_disposed.clone()))])
    });
    let first_applied = f_revert.apply().unwrap();
    let DeltaBasis::Incoming {
        source_after: first_source_after,
        ..
    } = f_revert.input.intent.basis.clone()
    else {
        panic!("expected incoming delta basis");
    };
    claim_local(&mut f_revert.store, open_id, 40);
    let mut open_next = tree.tasks.iter().find(|t| t.id == open_id).unwrap().clone();
    open_next.title.push_str(" revert-reconciled");
    add_activity(&mut open_next);
    let back_to_native = tree
        .tasks
        .iter()
        .find(|t| t.id == disposed_id)
        .unwrap()
        .clone();
    let revert_changes = BTreeMap::from([
        (open_id, Some(open_next.clone())),
        (disposed_id, Some(back_to_native.clone())),
    ]);
    let old_open = tree.tasks.iter().find(|t| t.id == open_id).unwrap();
    let mut source_root = first_source_after.membership.inventory_root.clone();
    source_root = source_root.excluding(old_open).unwrap();
    source_root = source_root.including(&open_next).unwrap();
    source_root = source_root.excluding(&reconciled_disposed).unwrap();
    source_root = source_root.including(&back_to_native).unwrap();
    let source_output = OutputMembership {
        inventory_root: source_root,
        profile: f_revert.input.binding.profile.clone(),
    };
    let head = baseline::head(&f_revert.store.connection, &f_revert.input.binding.project)
        .unwrap()
        .unwrap();
    let local_output = OutputMembership {
        inventory_root: InventoryRoot::parse(
            &baseline::next_root(
                &f_revert.store.connection,
                &f_revert.input.binding.project,
                &revert_changes,
            )
            .unwrap(),
        )
        .unwrap(),
        profile: f_revert.input.binding.profile.clone(),
    };
    let operation = uuid::Uuid::new_v4();
    let payload = DeltaCandidatePayload {
        format: DELTA_PAYLOAD_FORMAT.into(),
        project_id: f_revert.input.binding.project.clone(),
        operation,
        output: local_output.clone(),
        documents: revert_changes.clone(),
    };
    let fingerprint = CanonicalObject::freeze(&operation).unwrap().key().clone();
    let commit = crate::task_sync::ledger::RetainedCommit {
        oid: fingerprint.as_str()[..first_source_after.commit.oid.len()].into(),
        tree: fingerprint.as_str()[..first_source_after.commit.oid.len()].into(),
        parents: vec![first_source_after.commit.oid.clone()],
        retention_ref: format!("refs/engram/task-sync/exchange/{operation}/commit"),
        raw_bytes_fingerprint: fingerprint.clone(),
    };
    let cut = producing_origin::cut_on(&f_revert.store.connection, &f_revert.input.binding.project)
        .unwrap();
    let intent = DeltaIntent {
        operation,
        key: operation.to_string(),
        direction: Direction::Incoming,
        actor: f_revert.input.binding.actor.clone(),
        producer: fingerprint,
        expected_head: None,
        common_commit: None,
        local_cut: OriginQualifiedCut {
            binding: f_revert.input.binding_id.clone(),
            origin: f_revert.input.binding.store.origin.clone().unwrap(),
            restore_occurrence: f_revert.input.binding.store.restore_occurrence,
            position: FeedPosition {
                feed: FeedId::Project(f_revert.input.binding.project.clone()),
                position: cut.position,
            },
            anchor: cut.anchor,
        },
        basis: DeltaBasis::Incoming {
            source_before: Box::new(IncomingSourceBasis {
                anchor: IncomingSourceAnchor::Applied {
                    outcome: first_applied.outcome,
                },
                snapshot: *first_source_after,
            }),
            source_after: Box::new(MembershipSnapshot {
                commit: commit.clone(),
                membership: source_output,
            }),
            source_changed: revert_changes.keys().copied().collect(),
            local_before: Box::new(DestinationPlanningBasis {
                baseline: head.record,
                membership: OutputMembership {
                    inventory_root: InventoryRoot::parse(&head.inventory_root).unwrap(),
                    profile: f_revert.input.binding.profile.clone(),
                },
            }),
        },
        candidate: RetainedDeltaCandidate {
            operation,
            directory: retention::delta::candidate_directory(
                &f_revert.input.binding.repository.git_directory,
                operation,
            ),
            content_fingerprint: CanonicalObject::freeze(&payload).unwrap().key().clone(),
            output: local_output,
            changed: revert_changes.keys().copied().collect(),
        },
    };
    payload
        .validate(&f_revert.input.binding_id, &f_revert.input.binding, &intent)
        .unwrap();
    retention::delta::retain_candidate(
        &f_revert.input.binding_id,
        &f_revert.input.binding,
        &intent,
        &payload,
    )
    .unwrap();
    let commits = f_revert
        .input
        .binding
        .repository
        .git_directory
        .join("engram-task-sync-commits");
    {
        let reservation = retention::audit::AuditReservation::acquire(
            &f_revert.input.binding.repository.git_directory,
        )
        .unwrap();
        reservation
            .reserve_artifact(
                operation,
                retention::audit::journal::Family::Commit,
                &commit,
            )
            .unwrap();
    }
    std::fs::create_dir_all(&commits).unwrap();
    std::fs::write(
        commits.join(format!("{operation}.json")),
        crate::canonical::canonical_bytes(&commit).unwrap(),
    )
    .unwrap();
    f_revert.input.intent = intent;
    f_revert.input.payload = payload;
    let revert_err = f_revert.apply().unwrap_err();
    assert!(
        revert_err
            .to_string()
            .contains("deferred planning cannot include unsupported terminal disposal change"),
        "reverting reconciled Superseded(R) back to native Cancelled alongside live work must refuse before hold, got: {revert_err}"
    );
    let revert_holds: i64 = f_revert
        .store
        .connection
        .query_row(
            "SELECT COUNT(*) FROM work_task_sync_reconciliation_holds",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        revert_holds, 0,
        "refused revert candidate must leave no hold"
    );
}
