use super::*;
use crate::domain::{
    NoteRequest, NoteVisibility, ReviseWorkRequest, Sensitivity, WorkPlanningAuthority,
    WorkRevisionPatch,
};

#[test]
fn corrected_completion_prevents_reexport_of_earlier_evidence_with_same_text() {
    use crate::storage::TaskSyncFolderApply;
    use crate::storage::work::test_support::complete;

    let mut f = fixture();
    let captured = capture(&mut f);
    let item = f.store.get_work_item(f.work).unwrap();
    let held = crate::storage::work::query::load_work_claim_optional(
        &f.store.connection,
        item.active_run_id.unwrap(),
    )
    .unwrap()
    .unwrap();
    let independent = f
        .store
        .record_work_evidence(
            &crate::RecordWorkEvidenceRequest {
                work_id: f.work,
                run_id: held.run_id,
                expected_work_revision: item.revision,
                holder: SessionId("runner".into()),
                claim_id: held.claim_id,
                claim_fence: held.fence,
                summary: "Shared native finding".into(),
                refs: Vec::new(),
                actor: actor("runner"),
                idempotency_key: "independent-equal-text".into(),
                recorded_at: at(4),
            },
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    f.store
        .checkpoint_work(
            &crate::CheckpointWorkRequest {
                work_id: f.work,
                run_id: held.run_id,
                expected_work_revision: item.revision,
                holder: SessionId("runner".into()),
                claim_id: held.claim_id,
                claim_fence: held.fence,
                summary: "Shared native finding".into(),
                evidence: Some(vec![f.original.clone()]),
                actor: actor("runner"),
                idempotency_key: "shared-summary-checkpoint".into(),
                checkpointed_at: at(5),
            },
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    complete(
        &mut f.store,
        &item,
        &held,
        "runner",
        &f.original,
        "shared-summary-completion",
        6,
    )
    .unwrap();
    let project = project();
    let profile = f.request.profile.clone();
    let exported = f.store.export_task_sync_folder(&project, &profile).unwrap();
    let mut incoming = exported.tree;
    incoming
        .tasks
        .iter_mut()
        .find(|task| task.id == f.work)
        .unwrap()
        .completion
        .as_mut()
        .unwrap()
        .summary = "Corrected shared summary".into();
    f.store
        .apply_task_sync_folder(
            TaskSyncFolderApply {
                project: &project,
                actor: &actor("folder-importer"),
                tree: &incoming,
                export_basis: &exported.export_basis,
                profile: &profile,
                complete: true,
                now: at(7),
            },
            "correct-completion",
        )
        .unwrap();
    let superseded = crate::storage::work::task_sync::shared::superseded_completion_record_ids(
        &f.store.connection,
        f.work,
    )
    .unwrap();
    assert_eq!(
        superseded.get(&f.original).map(String::as_str),
        Some("Shared native finding")
    );
    assert!(!superseded.contains_key(&independent));
    let error = f
        .store
        .export_native_evidence_capture(&project, &captured.cursor, 32, &profile)
        .err()
        .unwrap();
    assert!(
        error.to_string().contains("superseded completion text"),
        "{error}"
    );
    let folder = f.store.export_task_sync_folder(&project, &profile).unwrap();
    let task = folder
        .tree
        .tasks
        .iter()
        .find(|task| task.id == f.work)
        .unwrap();
    assert!(!task.notes.iter().any(|note| note.id == f.original));
    assert!(task.notes.iter().any(|note| note.id == independent));
    let mut resolved = folder.tree.clone();
    resolved
        .tasks
        .iter_mut()
        .find(|task| task.id == f.work)
        .unwrap()
        .notes
        .retain(|note| note.id != independent);
    let removal = f
        .store
        .apply_task_sync_folder(
            TaskSyncFolderApply {
                project: &project,
                actor: &actor("folder-importer"),
                tree: &resolved,
                export_basis: &folder.export_basis,
                profile: &profile,
                complete: true,
                now: at(7),
            },
            "resolved-remove-shared-native-note",
        )
        .unwrap();
    assert!(removal.changed, "{removal:?}");
    let after_removal = f.store.export_task_sync_folder(&project, &profile).unwrap();
    let after_task = after_removal
        .tree
        .tasks
        .iter()
        .find(|task| task.id == f.work)
        .unwrap();
    assert!(!after_task.notes.iter().any(|note| note.id == independent));
    let current = f.store.get_work_item(f.work).unwrap();
    f.store
        .reopen_work(
            &crate::ReopenWorkRequest {
                work_id: f.work,
                expected_work_revision: current.revision,
                reason: "Next iteration".into(),
                actor: actor("runner"),
                idempotency_key: "reopen-after-correction".into(),
                reopened_at: at(8),
            },
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    let reopened_error = f
        .store
        .export_native_evidence_capture(&project, &captured.cursor, 32, &profile)
        .err()
        .unwrap();
    assert!(
        reopened_error
            .to_string()
            .contains("superseded completion text"),
        "{reopened_error}"
    );
    let snapshot = f
        .store
        .save_work_graph_snapshot(
            &project,
            &actor("saver"),
            None,
            crate::WorkGraphSnapshotDestinationKind::Stdout,
            at(9),
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    let mut restored = SqliteStore::open_in_memory().unwrap();
    restored
        .load_work_graph_snapshot(
            &project,
            &actor("loader"),
            &serde_json::to_vec(&snapshot.document).unwrap(),
            false,
            at(10),
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    let health = restored.verify_all().unwrap();
    assert!(health.is_healthy(), "{health:?}");
    assert_eq!(
        restored.get_work_item(f.work).unwrap().lifecycle,
        crate::WorkLifecycle::Open
    );
    let history = restored
        .work_record_index(
            &project,
            f.work,
            crate::storage::work::record_windows::WorkRecordKind::History,
        )
        .unwrap();
    let mut found = false;
    for entry in &history {
        if let crate::storage::work::record_windows::WorkRecordContent::InheritedHistory {
            kind,
            actor,
            member,
            ..
        } = restored
            .work_record_content(&project, f.work, entry)
            .unwrap()
            && kind == "shared_completion_text"
            && member["text"] == "Corrected shared summary"
        {
            assert_eq!(actor.actor_id, "unrecorded");
            assert_eq!(member["editor"], "not recorded");
            found = true;
        }
    }
    assert!(found);
    assert!(
        crate::storage::work::task_sync::shared::superseded_completion_text(
            &restored.connection,
            f.work,
            "Shared native finding"
        )
        .unwrap()
    );
    assert!(
        !crate::storage::work::task_sync::shared::superseded_completion_text(
            &restored.connection,
            f.work,
            "Corrected shared summary"
        )
        .unwrap()
    );
    let marker_count = |store: &SqliteStore| {
        crate::storage::graph_snapshot::restored_records_on(&store.connection, f.work)
            .unwrap()
            .iter()
            .flat_map(|(_, _, record)| &record.history.events)
            .filter(|event| event.kind == "shared_completion_text")
            .count()
    };
    let before_count = marker_count(&restored);
    let item = restored.get_work_item(f.work).unwrap();
    restored
        .revise_work(
            &ReviseWorkRequest {
                work_id: f.work,
                expected_revision: item.revision,
                patch: WorkRevisionPatch {
                    title: Some("Edited after restoring".into()),
                    ..Default::default()
                },
                authority: WorkPlanningAuthority::Project,
                actor: actor("planner"),
                idempotency_key: "edit-before-resave".into(),
                updated_at: at(11),
            },
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    let second = restored
        .save_work_graph_snapshot(
            &project,
            &actor("saver"),
            None,
            crate::WorkGraphSnapshotDestinationKind::Stdout,
            at(12),
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    let mut again = SqliteStore::open_in_memory().unwrap();
    again
        .load_work_graph_snapshot(
            &project,
            &actor("loader"),
            &serde_json::to_vec(&second.document).unwrap(),
            false,
            at(13),
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    assert_eq!(marker_count(&again), before_count);
    assert!(again.verify_all().unwrap().is_healthy());
}

fn memory(f: &mut Fixture, sensitivity: Sensitivity) -> (ObjectId, Vec<u8>) {
    f.store
        .focus_work_session(&project(), &SessionId("runner".into()), f.work, at(5))
        .unwrap();
    let receipt = f
        .store
        .insert_historical_memory_fixture(
            &NoteRequest {
                project_id: project(),
                task_id: None,
                work_id: Some(f.work),
                prose: "Shared native finding".into(),
                visibility: NoteVisibility::Shared,
                kind: None,
                authority: None,
                sensitivity: Some(sensitivity),
                title: None,
                tags: Vec::new(),
                evidence: Vec::new(),
                refs: Vec::new(),
                actor: actor("runner"),
                idempotency_key: "native-note".into(),
                created_at: at(5),
            },
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    let run = serde_json::from_slice::<crate::WorkEvidence>(&f.bytes)
        .unwrap()
        .run_id;
    f.request.feeds[0].through =
        crate::storage::work::feeds::current_run_feed_cut_on(&f.store.connection, run)
            .unwrap()
            .position;
    let bytes = f
        .store
        .connection
        .query_row(
            "SELECT canonical_json FROM objects WHERE object_id=?1",
            [receipt.version.as_str()],
            |row| row.get(0),
        )
        .unwrap();
    (receipt.version, bytes)
}

fn restrict(f: &mut Fixture) {
    let item = f.store.get_work_item(f.work).unwrap();
    let held = crate::storage::work::query::load_work_claim_optional(
        &f.store.connection,
        item.active_run_id.unwrap(),
    )
    .unwrap()
    .unwrap();
    f.store
        .revise_work(
            &ReviseWorkRequest {
                work_id: f.work,
                expected_revision: item.revision,
                patch: WorkRevisionPatch {
                    add_labels: vec!["restricted".into()],
                    ..WorkRevisionPatch::default()
                },
                authority: WorkPlanningAuthority::Claim {
                    run_id: held.run_id,
                    holder: SessionId("runner".into()),
                    claim_id: held.claim_id,
                    claim_fence: held.fence,
                },
                actor: actor("runner"),
                idempotency_key: "restrict-note".into(),
                updated_at: at(12),
            },
            &DevelopmentNoopRedactor,
        )
        .unwrap();
}

fn complete_for_capture(f: &mut Fixture, second: i64) -> ObjectId {
    use crate::storage::work::test_support::{checkpoint, complete};

    let item = f.store.get_work_item(f.work).unwrap();
    let held = crate::storage::work::query::load_work_claim_optional(
        &f.store.connection,
        item.active_run_id.unwrap(),
    )
    .unwrap()
    .unwrap();
    checkpoint(
        &mut f.store,
        &item,
        &held,
        "runner",
        "disclosure-checkpoint",
        second,
        std::slice::from_ref(&f.original),
    );
    let seal = complete(
        &mut f.store,
        &item,
        &held,
        "runner",
        &f.original,
        "disclosure-completion",
        second + 1,
    )
    .unwrap();
    f.request.roots = vec![
        f.store
            .work_event_tail(f.work, 1)
            .unwrap()
            .pop()
            .unwrap()
            .object_id,
    ];
    f.request.feeds[0].through = f.store.work_feed_head(&f.request.feeds[0].feed).unwrap();
    seal.accepted_work_revision_hash
}

fn reopen(f: &mut Fixture) {
    let item = f.store.get_work_item(f.work).unwrap();
    f.store
        .reopen_work(
            &crate::ReopenWorkRequest {
                work_id: f.work,
                expected_work_revision: item.revision,
                reason: "restrict disclosure after capturing completed history".into(),
                actor: actor("human"),
                idempotency_key: "disclosure-reopen".into(),
                reopened_at: at(9),
            },
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    let item = f.store.get_work_item(f.work).unwrap();
    claim(&mut f.store, &item, "runner", "reopened-claim", 10, 600);
}

pub(super) fn assert_generic_refused(
    store: &SqliteStore,
    cursor: &crate::storage::work::task_sync::evidence::PackCursor,
) {
    let error = store.export_evidence_packs(cursor).err().unwrap();
    assert!(
        error.to_string().contains("profile-bound export"),
        "{error}"
    );
}

#[test]
fn reference_bearing_evidence_refuses_capture_without_retaining_packs() {
    let mut f = fixture_with_refs(vec!["cargo:test".into()]);
    let before = test_database_shape_snapshot(&f.store.connection).unwrap();
    let error = f
        .store
        .capture_native_evidence(
            &project(),
            &SessionId("collector".into()),
            &actor("collector"),
            &f.request,
            &DevelopmentNoopRedactor,
        )
        .unwrap_err();
    assert!(error.to_string().contains("note disclosure refused"));
    assert_eq!(
        test_database_shape_snapshot(&f.store.connection).unwrap(),
        before
    );
    assert!(
        f.store
            .capture_evidence_packs(&project())
            .unwrap()
            .is_none()
    );
    let original: Vec<u8> = f
        .store
        .connection
        .query_row(
            "SELECT canonical_json FROM objects WHERE object_id=?1",
            [f.original.as_str()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(original, f.bytes);
}

#[test]
fn notes_off_refuses_native_memory_and_evidence_summary_without_retaining_packs() {
    for with_memory in [false, true] {
        let mut f = fixture();
        if with_memory {
            memory(&mut f, Sensitivity::Internal);
        }
        f.request.profile.include_notes = false;
        let before = test_database_shape_snapshot(&f.store.connection).unwrap();
        let error = f
            .store
            .capture_native_evidence(
                &project(),
                &SessionId("collector".into()),
                &actor("collector"),
                &f.request,
                &DevelopmentNoopRedactor,
            )
            .unwrap_err();
        assert!(error.to_string().contains("note disclosure refused"));
        assert_eq!(
            test_database_shape_snapshot(&f.store.connection).unwrap(),
            before
        );
        assert!(
            f.store
                .capture_evidence_packs(&project())
                .unwrap()
                .is_none()
        );
    }
}

#[test]
fn disclosed_native_memory_keeps_original_bytes_and_profile_bound_replay() {
    let mut f = fixture();
    let (id, bytes) = memory(&mut f, Sensitivity::Internal);
    let first = capture(&mut f);
    let page = f
        .store
        .export_native_evidence_capture(&project(), &first.cursor, 32, &f.request.profile)
        .unwrap();
    let original = page
        .packs
        .iter()
        .flat_map(crate::task_sync::evidence::EvidencePack::records)
        .find(|record| record.object_id() == &id)
        .unwrap();
    assert_eq!(original.canonical_bytes(), bytes);
    let before = test_database_shape_snapshot(&f.store.connection).unwrap();
    let repeated = capture(&mut f);
    assert!(repeated.replayed);
    assert_eq!(repeated.packs, first.packs);
    assert_eq!(
        test_database_shape_snapshot(&f.store.connection).unwrap(),
        before
    );
    let mut profile = f.request.profile.clone();
    profile.include_notes = false;
    assert!(
        f.store
            .export_native_evidence_capture(&project(), &first.cursor, 32, &profile)
            .err()
            .unwrap()
            .to_string()
            .contains("disclosure profile differs")
    );
    f.request.profile = profile;
    assert!(
        f.store
            .capture_native_evidence(
                &project(),
                &SessionId("collector".into()),
                &actor("collector"),
                &f.request,
                &DevelopmentNoopRedactor
            )
            .unwrap_err()
            .to_string()
            .contains("retry intent differs")
    );
    assert_eq!(
        test_database_shape_snapshot(&f.store.connection).unwrap(),
        before
    );
}

#[test]
fn restricted_memory_and_task_labels_refuse_capture_atomically() {
    for sensitive_memory in [false, true] {
        let mut f = fixture();
        memory(
            &mut f,
            if sensitive_memory {
                Sensitivity::Restricted
            } else {
                Sensitivity::Internal
            },
        );
        if !sensitive_memory {
            restrict(&mut f);
        }
        let before = test_database_shape_snapshot(&f.store.connection).unwrap();
        let error = f
            .store
            .capture_native_evidence(
                &project(),
                &SessionId("collector".into()),
                &actor("collector"),
                &f.request,
                &DevelopmentNoopRedactor,
            )
            .unwrap_err();
        assert!(error.to_string().contains("disclosure refused"));
        assert_eq!(
            test_database_shape_snapshot(&f.store.connection).unwrap(),
            before
        );
        assert!(
            f.store
                .capture_evidence_packs(&project())
                .unwrap()
                .is_none()
        );
    }
}

#[test]
fn newly_restricted_task_blocks_export_and_capture_replay_without_rewriting_history() {
    let mut f = fixture();
    memory(&mut f, Sensitivity::Internal);
    let captured = capture(&mut f);
    let generic = f.store.capture_evidence_packs(&project()).unwrap().unwrap();
    let permitted = f
        .store
        .export_native_evidence_capture(&project(), &captured.cursor, 32, &f.request.profile)
        .unwrap();
    let original_packs = permitted
        .packs
        .iter()
        .map(|pack| (pack.pack_id().clone(), pack.to_bytes().unwrap()))
        .collect::<Vec<_>>();
    restrict(&mut f);
    let before = test_database_shape_snapshot(&f.store.connection).unwrap();
    assert_generic_refused(&f.store, &generic);
    assert_generic_refused(
        &f.store,
        &f.store.capture_evidence_packs(&project()).unwrap().unwrap(),
    );
    assert!(
        f.store
            .export_native_evidence_capture(&project(), &captured.cursor, 32, &f.request.profile)
            .err()
            .unwrap()
            .to_string()
            .contains("disclosure refused")
    );
    assert!(
        f.store
            .capture_native_evidence(
                &project(),
                &SessionId("collector".into()),
                &actor("collector"),
                &f.request,
                &DevelopmentNoopRedactor
            )
            .unwrap_err()
            .to_string()
            .contains("disclosure refused")
    );
    assert_eq!(
        test_database_shape_snapshot(&f.store.connection).unwrap(),
        before
    );
    for (id, bytes) in original_packs {
        let retained = crate::storage::work::task_sync::evidence::load_retained_pack_on(
            &f.store.connection,
            &project(),
            &id,
        )
        .unwrap();
        assert_eq!(retained.to_bytes().unwrap(), bytes);
    }
    assert!(f.store.verify_all().unwrap().is_healthy());
}

#[test]
fn every_single_record_page_rechecks_task_disclosure_without_companion_records() {
    let mut f = fixture();
    let revision = complete_for_capture(&mut f, 6);
    f.request.maximum_pack_records = 1;
    let captured = capture(&mut f);
    let generic = f.store.capture_evidence_packs(&project()).unwrap().unwrap();
    let before = test_database_shape_snapshot(&f.store.connection).unwrap();
    let mut revision_page = false;
    let mut originals = Vec::new();
    for after in 0..captured.packs.len() {
        let cursor = super::super::NativeEvidenceCursor {
            after,
            ..captured.cursor.clone()
        };
        let page = f
            .store
            .export_native_evidence_capture(&project(), &cursor, 1, &f.request.profile)
            .unwrap();
        assert_eq!(page.packs.len(), 1);
        assert_eq!(page.packs[0].pack_id(), &captured.packs[after]);
        assert_eq!(page.packs[0].records().len(), 1);
        let record = &page.packs[0].records()[0];
        if record.object_id() == &revision {
            assert_eq!(
                record.kind(),
                crate::task_sync::evidence::RecordKind::WorkItemRevision
            );
            revision_page = true;
        }
        let stored: Vec<u8> = f
            .store
            .connection
            .query_row(
                "SELECT canonical_json FROM objects WHERE object_id=?1",
                [record.object_id().as_str()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(record.canonical_bytes(), stored);
        assert_eq!(record.origin(), &f.request.origin);
        originals.push((record.object_id().clone(), stored));
        let repeated = f
            .store
            .export_native_evidence_capture(&project(), &cursor, 1, &f.request.profile)
            .unwrap();
        assert_eq!(repeated.packs[0], page.packs[0]);
        assert_eq!(repeated.next, page.next);
        let generic_page = crate::storage::work::task_sync::evidence::PackCursor {
            capture: captured.packs[after].clone(),
            after: after
                .checked_sub(1)
                .map(|index| captured.packs[index].clone()),
            ..generic.clone()
        };
        assert_generic_refused(&f.store, &generic_page);
    }
    assert!(revision_page, "exercise a task-revision-only page");
    assert_eq!(
        test_database_shape_snapshot(&f.store.connection).unwrap(),
        before
    );

    reopen(&mut f);
    restrict(&mut f);
    let before = test_database_shape_snapshot(&f.store.connection).unwrap();
    for after in 0..captured.packs.len() {
        let cursor = super::super::NativeEvidenceCursor {
            after,
            ..captured.cursor.clone()
        };
        let error = f
            .store
            .export_native_evidence_capture(&project(), &cursor, 1, &f.request.profile)
            .err()
            .unwrap();
        assert!(error.to_string().contains("disclosure refused"), "{error}");
        let generic_page = crate::storage::work::task_sync::evidence::PackCursor {
            capture: captured.packs[after].clone(),
            after: after
                .checked_sub(1)
                .map(|index| captured.packs[index].clone()),
            ..generic.clone()
        };
        assert_generic_refused(&f.store, &generic_page);
    }
    assert_eq!(
        test_database_shape_snapshot(&f.store.connection).unwrap(),
        before
    );
    for (id, bytes) in originals {
        let retained: Vec<u8> = f
            .store
            .connection
            .query_row(
                "SELECT canonical_json FROM objects WHERE object_id=?1",
                [id.as_str()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(retained, bytes);
    }
    assert!(f.store.verify_all().unwrap().is_healthy());
}

#[test]
fn captured_task_restrictions_refuse_without_native_task_or_companion_records() {
    let mut f = fixture();
    restrict(&mut f);
    let id = complete_for_capture(&mut f, 13);
    let bytes: Vec<u8> = f
        .store
        .connection
        .query_row(
            "SELECT canonical_json FROM objects WHERE object_id=?1 AND object_kind='work_item_revision'",
            [id.as_str()],
            |row| row.get(0),
        )
        .unwrap();
    let item: crate::WorkItem = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(item.work_id, f.work);
    assert!(item.labels.iter().any(|label| label == "restricted"));
    let record = crate::task_sync::evidence::RecordEnvelope::from_canonical(
        f.request.origin.clone(),
        id.clone(),
        "work_item_revision",
        bytes.clone(),
    )
    .unwrap();
    let destination = SqliteStore::open_in_memory().unwrap();
    let before = test_database_shape_snapshot(&destination.connection).unwrap();
    let empty = std::collections::BTreeMap::new();
    let error = super::super::disclosure::validate(
        &destination.connection,
        &f.request.profile,
        std::iter::once(&record),
        &empty,
    )
    .unwrap_err();
    assert!(
        error.to_string().contains("task disclosure refused"),
        "{error}"
    );
    // The same captured restriction must also guard a page with no task snapshot.
    let labels = std::collections::BTreeMap::from([(f.work, vec!["restricted".into()])]);
    assert!(
        super::super::disclosure::validate(
            &destination.connection,
            &f.request.profile,
            std::iter::empty(),
            &labels,
        )
        .is_err()
    );
    assert_eq!(record.object_id(), &id);
    assert_eq!(record.canonical_bytes(), bytes);
    assert_eq!(
        test_database_shape_snapshot(&destination.connection).unwrap(),
        before
    );
}

#[test]
fn run_activity_requires_an_explicit_machine_disclosure() {
    let mut f = fixture();
    f.request.profile.include_notes = false;
    f.request.profile.origin_machine = None;
    let before = test_database_shape_snapshot(&f.store.connection).unwrap();
    let error = f
        .store
        .capture_native_evidence(
            &project(),
            &SessionId("collector".into()),
            &actor("collector"),
            &f.request,
            &DevelopmentNoopRedactor,
        )
        .unwrap_err();
    assert!(error.to_string().contains("activity disclosure refused"));
    assert_eq!(
        test_database_shape_snapshot(&f.store.connection).unwrap(),
        before
    );
}

#[test]
fn capture_closure_probe_skips_when_project_has_no_sync_state_and_propagates_errors() {
    // 1. Fresh project with no task-sync baseline and no restored items performs zero closure decodes.
    let mut f = fixture();
    super::super::disclosure::CLOSURE_PROBE_OBJECT_DECODES.with(|c| c.set(0));
    let _captured = capture(&mut f);
    let decodes = super::super::disclosure::CLOSURE_PROBE_OBJECT_DECODES.with(std::cell::Cell::get);
    assert_eq!(
        decodes, 0,
        "capture on a project with no task-sync baseline or restored items must skip closure probe"
    );

    // 2. Corrupting an earlier restored record layer propagates a storage/decode error instead of
    // silently classifying the entry as SupersededCompletionText.
    let mut f2 = fixture();
    let item = f2.store.get_work_item(f2.work).unwrap();
    let held = crate::storage::work::query::load_work_claim_optional(
        &f2.store.connection,
        item.active_run_id.unwrap(),
    )
    .unwrap()
    .unwrap();
    crate::storage::work::test_support::checkpoint(
        &mut f2.store,
        &item,
        &held,
        "runner",
        "completed-before-corruption",
        5,
        std::slice::from_ref(&f2.original),
    );
    crate::storage::work::test_support::complete(
        &mut f2.store,
        &item,
        &held,
        "runner",
        &f2.original,
        "completed-before-corruption",
        6,
    )
    .unwrap();
    let project_id = project();
    let profile = f2.request.profile.clone();
    let exported = f2
        .store
        .export_task_sync_folder(&project_id, &profile)
        .unwrap();
    let mut incoming = exported.tree;
    incoming
        .tasks
        .iter_mut()
        .find(|task| task.id == f2.work)
        .unwrap()
        .completion
        .as_mut()
        .unwrap()
        .summary = "Corrected summary".into();
    f2.store
        .apply_task_sync_folder(
            crate::storage::TaskSyncFolderApply {
                project: &project_id,
                actor: &actor("folder-importer"),
                tree: &incoming,
                export_basis: &exported.export_basis,
                profile: &profile,
                complete: true,
                now: at(7),
            },
            "correct-before-corrupt",
        )
        .unwrap();
    // Insert a corrupt work_restored_record pointing to f2.work so superseded_completion_record_ids fails.
    let bad_id = ObjectId::mint();
    f2.store
        .connection
        .execute(
            "INSERT INTO objects(object_id, object_kind, canonical_json, created_at) VALUES (?1, 'work_restored_record', X'7B7D', '2026-08-27T03:00:00Z')",
            [bad_id.as_str()],
        )
        .unwrap();
    f2.store
        .connection
        .execute(
            "INSERT INTO work_restored_records(work_id, generation_index, record_id) VALUES (?1, 0, ?2)",
            rusqlite::params![f2.work.0.to_string(), bad_id.as_str()],
        )
        .unwrap();
    let feed = crate::FeedId::Project(project_id.clone());
    let through = f2.store.work_feed_head(&feed).unwrap();
    let err = f2
        .store
        .capture_native_evidence(
            &project_id,
            &SessionId("collector".into()),
            &actor("collector"),
            &crate::storage::NativeEvidenceCaptureRequest {
                capture: ObjectId::mint(),
                origin: f2.request.origin.clone(),
                profile,
                roots: vec![f2.original.clone()],
                feeds: vec![crate::storage::NativeEvidenceFeed { feed, through }],
                maximum_pack_records: 64,
            },
            &DevelopmentNoopRedactor,
        )
        .unwrap_err();
    assert!(
        !err.to_string().contains("superseded completion text"),
        "corrupt restored record must propagate decode/integrity failure, not masquerade as superseded text: {err}"
    );
}

#[test]
#[allow(
    clippy::too_many_lines,
    reason = "end-to-end two-store withheld-member capture, peer retention, and cross-task acceptance mark walk"
)]
fn withheld_project_feed_completion_fails_closed_without_body_and_allows_unrelated_task_mark_once_verified()
 {
    use crate::domain::{
        AcceptanceBasis, AcceptanceEvaluationMode, AcceptanceEvaluationPolicy, AcceptanceVerdict,
        CriterionVerdictInput, MechanicalBasis, RecordAcceptanceEvaluationRequest,
    };
    use crate::storage::TaskSyncFolderApply;
    use crate::storage::work::test_support::{checkpoint, complete};

    let mut f = fixture();
    let project_id = project();
    let mut profile = f.request.profile.clone();
    profile.include_notes = true;

    // Task A (f.work): complete natively and correct completion text via task-sync
    // so Task A's completion checkpoint and Completed work_event on FeedId::Project are withheld.
    let task_a = f.store.get_work_item(f.work).unwrap();
    let claim_a = crate::storage::work::query::load_work_claim_optional(
        &f.store.connection,
        task_a.active_run_id.unwrap(),
    )
    .unwrap()
    .unwrap();
    checkpoint(
        &mut f.store,
        &task_a,
        &claim_a,
        "runner",
        "SECRET_SUPERSEDED_PROSE_TASK_A",
        4,
        std::slice::from_ref(&f.original),
    );
    complete(
        &mut f.store,
        &task_a,
        &claim_a,
        "runner",
        &f.original,
        "SECRET_SUPERSEDED_PROSE_TASK_A",
        5,
    )
    .unwrap();
    // Task B (same project): enable same-session evaluation policy, create Task B marked SameSession
    // by a distinct author, claim and record an evidence note + same-session acceptance evaluation.
    f.store
        .set_acceptance_evaluation_policy(
            &AcceptanceEvaluationPolicy {
                allowed_modes: vec![
                    AcceptanceEvaluationMode::IndependentSession,
                    AcceptanceEvaluationMode::SameSession,
                ],
                mechanical_basis: MechanicalBasis::Observed,
                require_source_freshness: false,
            },
            &actor("policy-admin"),
            "enable-same-session-policy",
            None,
            at(7),
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    let mut req_b =
        crate::storage::work::test_support::root_request(&project_id.0, "task-b-create", 8);
    req_b.evaluation_mode = Some(AcceptanceEvaluationMode::SameSession);
    req_b.actor = actor("mark-author");
    let task_b = f
        .store
        .create_work(&req_b, &DevelopmentNoopRedactor)
        .unwrap();
    let claim_b = crate::storage::work::test_support::claim(
        &mut f.store,
        &task_b,
        "executor-b",
        "claim-task-b",
        9,
        300,
    );
    let ev_b = f
        .store
        .record_work_evidence(
            &crate::RecordWorkEvidenceRequest {
                work_id: task_b.work_id,
                run_id: claim_b.run_id,
                expected_work_revision: task_b.revision,
                holder: SessionId("executor-b".into()),
                claim_id: claim_b.claim_id,
                claim_fence: claim_b.fence,
                summary: "Task B clean evidence note".into(),
                refs: Vec::new(),
                actor: actor("executor-b"),
                idempotency_key: "task-b-ev".into(),
                recorded_at: at(10),
            },
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    let peer_repo = crate::test_support::temp_home().unwrap();
    for args in [
        &["init", "--quiet"][..],
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "--allow-empty",
            "-m",
            "init",
        ][..],
    ] {
        let out = crate::task_sync::git::command(peer_repo.path(), &["-c", "commit.gpgsign=false"])
            .args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", peer_repo.path().join("absent-global"))
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let peer_source_id = crate::source::inspect(peer_repo.path(), crate::source::MAX_BUDGET)
        .source_id
        .unwrap();
    let exec_b_session = SessionId("executor-b".into());
    let exec_b_token = f
        .store
        .resume_work_connection(&exec_b_session, at(10))
        .unwrap();
    let origin_workspace = peer_repo.path().to_string_lossy().into_owned();
    f.store
        .bind_named_root(
            &project_id,
            &exec_b_session,
            &exec_b_token,
            crate::storage::HostSessionAuthority::Work,
            claim_b.claim_id,
            claim_b.fence,
            &origin_workspace,
            1,
            at(10),
            crate::domain::NamedRootBindingKind::Bound,
            None,
            &mut actor("executor-b"),
            "bind-origin-b",
            at(10),
        )
        .unwrap();
    let origin_run_b =
        crate::storage::work::query::load_work_run(&f.store.connection, claim_b.run_id).unwrap();
    let origin_binding_b = crate::domain::ControlWorkBinding {
        work_id: task_b.work_id,
        run_id: claim_b.run_id,
        root_execution_id: origin_run_b.root_execution_id,
        work_revision: task_b.revision,
        claim_id: claim_b.claim_id,
        claim_fence: claim_b.fence,
    };
    let mut origin_exec_actor = actor("executor-b");
    origin_exec_actor.session_id = Some(exec_b_session.clone());
    origin_exec_actor.run_id = Some(claim_b.run_id.0.to_string());
    let origin_current_root = f
        .store
        .read_named_root(
            &project_id,
            &exec_b_session,
            &exec_b_token,
            crate::storage::HostSessionAuthority::Work,
            claim_b.run_id,
            claim_b.claim_id,
        )
        .unwrap();
    let origin_root_gen = match &origin_current_root.named_root {
        crate::domain::NamedRootState::Bound { generation, .. } => *generation,
        other => panic!("expected bound root: {other:?}"),
    };
    let origin_control_policy =
        SqliteStore::load_active_control_policy(&f.store.connection).unwrap();
    f.store
        .record_unadmitted_execution_observation(
            &project_id,
            &exec_b_session,
            &exec_b_token,
            crate::storage::HostSessionAuthority::Work,
            &origin_exec_actor,
            crate::domain::ExecutionObserveInput {
                idempotency_key: "origin-sighting-b".into(),
                binding: origin_binding_b,
                root_basis: crate::domain::ObservationRootBasis {
                    capture_run_cut: origin_current_root.read_cut.position,
                    latest_event: origin_current_root
                        .latest_event
                        .as_ref()
                        .map(|e| e.event.clone()),
                    state: origin_current_root.named_root,
                },
                observed_interval: crate::domain::ObservedInterval {
                    from: at(10),
                    through: at(10),
                },
                occurrence: crate::domain::ObservedOccurrence::SourceSighting {
                    source_basis: crate::domain::VerificationSourceBasis {
                        workspace_id: origin_workspace.clone(),
                        identity: crate::domain::VerificationSourceIdentity::SourceId {
                            source_id: peer_source_id.clone(),
                        },
                        source_root_generation: Some(origin_root_gen),
                        source_root_state: Some(crate::domain::SourceRootState::Named),
                    },
                    observed_at: at(10),
                },
                causality: crate::domain::ObservationCausality::Unknown {},
                policy_basis: crate::domain::ObservationPolicyBasis::AccountIfEligible {
                    project_policy_epoch: origin_control_policy.epoch,
                    policy: origin_control_policy.policy_id,
                    obligation_rule_set: origin_control_policy.obligation_rule_set,
                },
            },
            at(10),
        )
        .unwrap();
    let run_cut_b =
        crate::storage::work::feeds::current_run_feed_cut_on(&f.store.connection, claim_b.run_id)
            .unwrap();
    let eval_b = f
        .store
        .record_acceptance_evaluation_registering(
            &RecordAcceptanceEvaluationRequest {
                project_id: project_id.clone(),
                work_id: task_b.work_id,
                expected_work_revision: task_b.revision,
                evaluated_through: run_cut_b.position,
                mode: AcceptanceEvaluationMode::SameSession,
                execution_identity: None,
                parent_session: None,
                evaluator_model: None,
                source_basis: Some(crate::domain::AcceptanceSourceBasis {
                    workspace_id: None,
                    identity: crate::domain::VerificationSourceIdentity::SourceId {
                        source_id: peer_source_id.clone(),
                    },
                }),
                verdicts: vec![CriterionVerdictInput {
                    criterion: 1,
                    verdict: AcceptanceVerdict::Pass,
                    basis: AcceptanceBasis::Judgment,
                    rationale: "Task B verified independently".into(),
                    evidence: vec![ev_b],
                }],
                evaluator: actor("executor-b"),
                attempt_key: Some("eval-task-b".into()),
                recorded_at: at(11),
                supersedes: None,
            },
            &DevelopmentNoopRedactor,
            Some((&SessionId("executor-b".into()), at(11))),
        )
        .unwrap();
    let project_feed = crate::FeedId::Project(project_id.clone());
    let project_through = f.store.work_feed_head(&project_feed).unwrap();
    let run_feed_b = crate::FeedId::RunExecution(claim_b.run_id);
    let run_through_b = f.store.work_feed_head(&run_feed_b).unwrap();

    // Now correct Task A's completion text via task-sync so Task A's completion checkpoint and
    // Completed work_event inside `project_feed` (<= project_through) must be withheld.
    let exported = f
        .store
        .export_task_sync_folder(&project_id, &profile)
        .unwrap();
    let mut incoming = exported.tree;
    incoming
        .tasks
        .iter_mut()
        .find(|task| task.id == f.work)
        .unwrap()
        .completion
        .as_mut()
        .unwrap()
        .summary = "Sanitized Task A summary".into();
    f.store
        .apply_task_sync_folder(
            TaskSyncFolderApply {
                project: &project_id,
                actor: &actor("folder-importer"),
                tree: &incoming,
                export_basis: &exported.export_basis,
                profile: &profile,
                complete: true,
                now: at(12),
            },
            "correct-task-a",
        )
        .unwrap();

    // Capture Task B's evaluation alongside BOTH FeedId::Project (which contains Task A's
    // withheld completion event!) and FeedId::RunExecution(claim_b.run_id).
    let capture_res = f
        .store
        .capture_native_evidence(
            &project_id,
            &SessionId("collector".into()),
            &actor("collector"),
            &crate::storage::NativeEvidenceCaptureRequest {
                capture: ObjectId::mint(),
                origin: f.request.origin.clone(),
                profile: profile.clone(),
                roots: vec![eval_b.evaluation.clone()],
                feeds: vec![
                    crate::storage::NativeEvidenceFeed {
                        feed: project_feed.clone(),
                        through: project_through,
                    },
                    crate::storage::NativeEvidenceFeed {
                        feed: run_feed_b.clone(),
                        through: run_through_b,
                    },
                ],
                maximum_pack_records: 128,
            },
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    let page = f
        .store
        .export_native_evidence_capture(&project_id, &capture_res.cursor, 64, &profile)
        .unwrap();
    assert_ne!(page.packs.len(), 0);

    // Confirm at least one FeedMember carries SupersededCompletionText + Task A's work_id,
    // and ZERO bytes of Task A's superseded prose leak into any exported pack.
    let mut saw_withheld_task_a = false;
    for record in page
        .packs
        .iter()
        .flat_map(crate::task_sync::evidence::EvidencePack::records)
    {
        let text = String::from_utf8_lossy(record.canonical_bytes());
        assert!(
            !text.contains("SECRET_SUPERSEDED_PROSE_TASK_A"),
            "superseded prose leaked in exported pack: {text}"
        );
        if record.kind() == crate::task_sync::evidence::RecordKind::OriginFeedSegment {
            let segment: crate::task_sync::evidence::witnesses::OriginFeedSegment =
                serde_json::from_slice(record.canonical_bytes()).unwrap();
            for entry in segment.entries {
                if entry.withheld_reason
                    == Some(
                        crate::task_sync::evidence::witnesses::FeedMemberWithheldReason::SupersededCompletionText,
                    )
                    && entry.withheld_work_id == Some(f.work)
                {
                    saw_withheld_task_a = true;
                }
            }
        }
    }
    assert!(
        saw_withheld_task_a,
        "project feed segment must contain a withheld work_event for Task A"
    );

    // Retain the packs on a fresh peer (which first imports planning tasks via task-sync)
    // and verify doctor is 100% healthy.
    let mut peer = SqliteStore::open_in_memory().unwrap();
    let peer_profile = crate::task_sync::progress::ExportProfile {
        include_notes: false,
        ..profile.clone()
    };
    let peer_empty_export = peer
        .export_task_sync_folder(&project_id, &peer_profile)
        .unwrap();
    let mut peer_incoming = incoming.clone();
    peer_incoming.project.notes_included = false;
    for task in &mut peer_incoming.tasks {
        task.evaluation_mode = None;
        task.notes.clear();
    }
    let peer_import = peer
        .apply_task_sync_folder(
            TaskSyncFolderApply {
                project: &project_id,
                actor: &actor("peer-importer"),
                tree: &peer_incoming,
                export_basis: &peer_empty_export.export_basis,
                profile: &peer_profile,
                complete: true,
                now: at(12),
            },
            "peer-import",
        )
        .unwrap();
    assert!(
        peer_import
            .tasks
            .iter()
            .all(|task| task.status == crate::storage::work::task_sync::TaskSyncTaskStatus::Applied),
        "{peer_import:?}"
    );
    let admissions: Vec<ObjectId> = page.packs.iter().map(|_| ObjectId::mint()).collect();
    let batch: Vec<(&crate::task_sync::evidence::EvidencePack, &ObjectId)> =
        page.packs.iter().zip(&admissions).collect();
    peer.retain_evidence_batch(&project_id, &batch).unwrap();
    let health = peer.verify_all().unwrap();
    assert!(
        health.is_healthy(),
        "peer doctor must be healthy: {health:?}"
    );

    // Verify peer's acceptance use of Task B SUCCEEDS across the project feed containing
    // Task A's withheld completion event!
    let mut peer_cuts = Vec::new();
    for record in page
        .packs
        .iter()
        .flat_map(crate::task_sync::evidence::EvidencePack::records)
    {
        if record.kind() == crate::task_sync::evidence::RecordKind::OriginFeedCut {
            peer_cuts.push(record.object_id().clone());
        }
    }
    let witness_id = ObjectId::mint();
    let witness = crate::task_sync::evidence::witnesses::GoverningSnapshotWitness {
        basis: crate::task_sync::evidence::witnesses::GoverningBasis {
            evaluation: eval_b.evaluation.clone(),
            project_id: project_id.clone(),
            work_id: task_b.work_id,
            work_revision: eval_b.record.work_revision,
            content_fingerprint: eval_b.record.work_revision_hash.clone(),
        },
        snapshot: crate::task_sync::evidence::witnesses::SnapshotAvailability::Exact {
            snapshot: Box::new(task_b.clone()),
            source_snapshot: None,
        },
    };
    let witness_env = crate::task_sync::evidence::RecordEnvelope::from_canonical(
        f.request.origin.clone(),
        witness_id.clone(),
        crate::task_sync::evidence::RecordKind::GoverningSnapshotWitness.as_str(),
        serde_json_canonicalizer::to_vec(&witness).unwrap(),
    )
    .unwrap();
    let witness_pack = crate::task_sync::evidence::EvidencePack::prepare(
        ObjectId::mint(),
        project_id.clone(),
        f.request.origin.clone(),
        vec![witness_env],
    )
    .unwrap();
    peer.retain_evidence_batch(&project_id, &[(&witness_pack, &ObjectId::mint())])
        .unwrap();

    // Set up matching Task B on peer and associate Task B's imported acceptance evaluation!
    peer.set_acceptance_evaluation_policy(
        &AcceptanceEvaluationPolicy {
            allowed_modes: vec![
                AcceptanceEvaluationMode::IndependentSession,
                AcceptanceEvaluationMode::SameSession,
            ],
            mechanical_basis: MechanicalBasis::Observed,
            require_source_freshness: false,
        },
        &actor("policy-admin"),
        "peer-policy",
        None,
        at(12),
        &DevelopmentNoopRedactor,
    )
    .unwrap();
    let peer_task_b_initial = peer.get_work_item(task_b.work_id).unwrap();
    let peer_task_b = peer
        .revise_work(
            &ReviseWorkRequest {
                work_id: peer_task_b_initial.work_id,
                expected_revision: peer_task_b_initial.revision,
                authority: WorkPlanningAuthority::Project,
                patch: WorkRevisionPatch {
                    evaluation_mode: Some(AcceptanceEvaluationMode::SameSession),
                    ..Default::default()
                },
                actor: actor("peer-mark-author"),
                idempotency_key: "peer-mark-task-b".into(),
                updated_at: at(12),
            },
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    let peer_claim_b = peer
        .claim_work(
            &crate::ClaimWorkRequest {
                work_id: peer_task_b.work_id,
                expected_work_revision: peer_task_b.revision,
                expected_run_id: None,
                holder: SessionId("peer-executor".into()),
                ttl_seconds: 300,
                recovery_reason: None,
                actor: actor("peer-executor"),
                idempotency_key: "peer-claim-b".into(),
                claimed_at: at(13),
            },
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    let peer_task_b = peer.get_work_item(task_b.work_id).unwrap();
    let peer_exec_session = SessionId("peer-executor".into());
    let peer_exec_token = peer
        .resume_work_connection(&peer_exec_session, at(13))
        .unwrap();
    let peer_workspace = peer_repo.path().to_string_lossy().into_owned();
    peer.bind_named_root(
        &project_id,
        &peer_exec_session,
        &peer_exec_token,
        crate::storage::HostSessionAuthority::Work,
        peer_claim_b.claim_id,
        peer_claim_b.fence,
        &peer_workspace,
        1,
        at(13),
        crate::domain::NamedRootBindingKind::Bound,
        None,
        &mut actor("peer-executor"),
        "bind-peer-b",
        at(13),
    )
    .unwrap();
    let peer_run_b =
        crate::storage::work::query::load_work_run(&peer.connection, peer_claim_b.run_id).unwrap();
    let peer_binding_b = crate::domain::ControlWorkBinding {
        work_id: peer_task_b.work_id,
        run_id: peer_claim_b.run_id,
        root_execution_id: peer_run_b.root_execution_id,
        work_revision: peer_task_b.revision,
        claim_id: peer_claim_b.claim_id,
        claim_fence: peer_claim_b.fence,
    };
    let mut peer_exec_actor = actor("peer-executor");
    peer_exec_actor.session_id = Some(peer_exec_session.clone());
    peer_exec_actor.run_id = Some(peer_claim_b.run_id.0.to_string());
    let current_root = peer
        .read_named_root(
            &project_id,
            &peer_exec_session,
            &peer_exec_token,
            crate::storage::HostSessionAuthority::Work,
            peer_claim_b.run_id,
            peer_claim_b.claim_id,
        )
        .unwrap();
    let root_gen = match &current_root.named_root {
        crate::domain::NamedRootState::Bound { generation, .. } => *generation,
        other => panic!("expected bound root: {other:?}"),
    };
    let peer_control_policy = SqliteStore::load_active_control_policy(&peer.connection).unwrap();
    peer.record_unadmitted_execution_observation(
        &project_id,
        &peer_exec_session,
        &peer_exec_token,
        crate::storage::HostSessionAuthority::Work,
        &peer_exec_actor,
        crate::domain::ExecutionObserveInput {
            idempotency_key: "peer-sighting-b".into(),
            binding: peer_binding_b.clone(),
            root_basis: crate::domain::ObservationRootBasis {
                capture_run_cut: current_root.read_cut.position,
                latest_event: current_root.latest_event.as_ref().map(|e| e.event.clone()),
                state: current_root.named_root,
            },
            observed_interval: crate::domain::ObservedInterval {
                from: at(13),
                through: at(13),
            },
            occurrence: crate::domain::ObservedOccurrence::SourceSighting {
                source_basis: crate::domain::VerificationSourceBasis {
                    workspace_id: peer_workspace.clone(),
                    identity: crate::domain::VerificationSourceIdentity::SourceId {
                        source_id: peer_source_id,
                    },
                    source_root_generation: Some(root_gen),
                    source_root_state: Some(crate::domain::SourceRootState::Named),
                },
                observed_at: at(13),
            },
            causality: crate::domain::ObservationCausality::Unknown {},
            policy_basis: crate::domain::ObservationPolicyBasis::AccountIfEligible {
                project_policy_epoch: peer_control_policy.epoch,
                policy: peer_control_policy.policy_id,
                obligation_rule_set: peer_control_policy.obligation_rule_set,
            },
        },
        at(13),
    )
    .unwrap();
    let decision_id = peer
        .associate_imported_acceptance(
            &project_id,
            &peer_exec_session,
            &peer_exec_actor,
            &crate::task_sync::evidence::acceptance::AcceptanceUseRequest {
                decision: ObjectId::mint(),
                origin: f.request.origin.clone(),
                binding: peer_binding_b.clone(),
                proof: crate::task_sync::evidence::acceptance::HistoricalProof::Evaluation {
                    evaluation: eval_b.evaluation.clone(),
                    governing_witness: witness_id.clone(),
                },
                origin_cuts: peer_cuts.clone(),
                verification_decisions: Vec::new(),
            },
            at(14),
        )
        .unwrap();
    let summary = peer
        .imported_acceptance_summary(&decision_id, at(15))
        .unwrap();
    // Without Task A's canonical WorkEvent body in peer's `objects`, the withheld
    // project-feed entry's scope is unverified and mark authorship must fail closed.
    assert!(
        !summary.recorded_eligible,
        "unverified withheld project WorkEvent scope must not grant SameSession mark standing: {summary:?}"
    );
    assert!(summary.refusal.is_some());
    let peer_health = peer.verify_all().unwrap();
    assert!(peer_health.is_healthy(), "{peer_health:?}");

    // Copying Task A's canonical WorkEvent object into `objects` WITHOUT qualifying it
    // under `(project_id, f.request.origin)` in `work_task_sync_evidence_members` (as
    // would happen if held solely from another origin) MUST still fail closed!
    let withheld_events: Vec<(String, String, Vec<u8>)> = peer
        .connection
        .prepare(
            "SELECT object_id FROM work_task_sync_evidence_feed_members
             WHERE project_id=?1 AND withheld_reason IS NOT NULL",
        )
        .unwrap()
        .query_map([project_id.0.as_str()], |row| row.get::<_, String>(0))
        .unwrap()
        .map(|id| {
            let id = id.unwrap();
            let (kind, bytes): (String, Vec<u8>) = f
                .store
                .connection
                .query_row(
                    "SELECT object_kind, canonical_json FROM objects WHERE object_id=?1",
                    [id.as_str()],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap();
            (id, kind, bytes)
        })
        .collect();
    for (id, kind, bytes) in &withheld_events {
        peer.connection
            .execute(
                "INSERT OR IGNORE INTO objects (object_id, object_kind, canonical_json)
                 VALUES (?1, ?2, ?3)",
                rusqlite::params![id, kind, bytes],
            )
            .unwrap();
    }
    let unqualified_decision_id = peer
        .associate_imported_acceptance(
            &project_id,
            &peer_exec_session,
            &peer_exec_actor,
            &crate::task_sync::evidence::acceptance::AcceptanceUseRequest {
                decision: ObjectId::mint(),
                origin: f.request.origin.clone(),
                binding: peer_binding_b.clone(),
                proof: crate::task_sync::evidence::acceptance::HistoricalProof::Evaluation {
                    evaluation: eval_b.evaluation.clone(),
                    governing_witness: witness_id.clone(),
                },
                origin_cuts: peer_cuts.clone(),
                verification_decisions: Vec::new(),
            },
            at(15),
        )
        .unwrap();
    let unqualified_summary = peer
        .imported_acceptance_summary(&unqualified_decision_id, at(15))
        .unwrap();
    assert!(
        !unqualified_summary.recorded_eligible && unqualified_summary.refusal.is_some(),
        "withheld body present only in global objects without origin qualification must fail closed: {unqualified_summary:?}"
    );

    // Once the withheld objects are qualified under `(project_id, f.request.origin)`
    // in `work_task_sync_evidence_members`, peer holds canonical, typed-valid bytes
    // from that origin whose structural fields match `event.work_id == Task A != Task B`.
    let (pack_id, mut next_ord): (String, i64) = peer
        .connection
        .query_row(
            "SELECT p.pack_id, COALESCE(MAX(m.ordinal), -1) + 1
             FROM work_task_sync_evidence_packs p
             LEFT JOIN work_task_sync_evidence_members m ON m.pack_id = p.pack_id
             WHERE p.project_id = ?1
             GROUP BY p.pack_id
             LIMIT 1",
            [project_id.0.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    for (id, kind, _) in &withheld_events {
        peer.connection
            .execute(
                "INSERT OR IGNORE INTO work_task_sync_evidence_members
                 (pack_id, ordinal, object_id, object_kind, origin_id)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                rusqlite::params![pack_id, next_ord, id, kind, f.request.origin.as_str()],
            )
            .unwrap();
        next_ord += 1;
    }
    let verified_decision_id = peer
        .associate_imported_acceptance(
            &project_id,
            &peer_exec_session,
            &peer_exec_actor,
            &crate::task_sync::evidence::acceptance::AcceptanceUseRequest {
                decision: ObjectId::mint(),
                origin: f.request.origin.clone(),
                binding: peer_binding_b.clone(),
                proof: crate::task_sync::evidence::acceptance::HistoricalProof::Evaluation {
                    evaluation: eval_b.evaluation.clone(),
                    governing_witness: witness_id.clone(),
                },
                origin_cuts: peer_cuts.clone(),
                verification_decisions: Vec::new(),
            },
            at(16),
        )
        .unwrap();
    let verified_summary = peer
        .imported_acceptance_summary(&verified_decision_id, at(17))
        .unwrap();
    assert!(
        verified_summary.recorded_eligible && verified_summary.currently_eligible,
        "verified unrelated withheld project WorkEvent must allow Task B mark standing: {verified_summary:?}"
    );
    assert_eq!(verified_summary.refusal, None);

    // Tamper the project projection's withheld_child_requirement on the verified
    // withheld WorkEvent: walk_rows_with(SkipUnrelatedWork) must fail closed!
    let updated_req = peer
        .connection
        .execute(
            "UPDATE work_task_sync_evidence_feed_members
             SET withheld_child_requirement = 'optional'
             WHERE project_id=?1 AND object_kind='work_event' AND withheld_reason IS NOT NULL",
            [project_id.0.as_str()],
        )
        .unwrap();
    assert!(updated_req >= 1);
    let mismatched_req_decision = peer
        .associate_imported_acceptance(
            &project_id,
            &peer_exec_session,
            &peer_exec_actor,
            &crate::task_sync::evidence::acceptance::AcceptanceUseRequest {
                decision: ObjectId::mint(),
                origin: f.request.origin.clone(),
                binding: peer_binding_b.clone(),
                proof: crate::task_sync::evidence::acceptance::HistoricalProof::Evaluation {
                    evaluation: eval_b.evaluation.clone(),
                    governing_witness: witness_id.clone(),
                },
                origin_cuts: peer_cuts.clone(),
                verification_decisions: Vec::new(),
            },
            at(18),
        )
        .unwrap();
    let mismatched_req_summary = peer
        .imported_acceptance_summary(&mismatched_req_decision, at(19))
        .unwrap();
    assert!(
        !mismatched_req_summary.recorded_eligible && mismatched_req_summary.refusal.is_some(),
        "mismatched withheld_child_requirement on project feed must fail closed: {mismatched_req_summary:?}"
    );

    // Restore requirement, then corrupt a non-event withheld object in `objects`
    // with malformed JSON: verified_withheld_bytes must refuse fail-closed!
    peer.connection
        .execute(
            "UPDATE work_task_sync_evidence_feed_members
             SET withheld_child_requirement = 'required'
             WHERE project_id=?1 AND object_kind='work_event' AND withheld_reason IS NOT NULL",
            [project_id.0.as_str()],
        )
        .unwrap();
    let corrupted_non_event = peer
        .connection
        .execute(
            "UPDATE objects SET canonical_json = X'7B'
             WHERE object_id IN (
                 SELECT object_id FROM work_task_sync_evidence_feed_members
                 WHERE project_id=?1 AND object_kind!='work_event' AND withheld_reason IS NOT NULL
             )",
            [project_id.0.as_str()],
        )
        .unwrap();
    assert!(corrupted_non_event >= 1);
    let malformed_decision = peer
        .associate_imported_acceptance(
            &project_id,
            &peer_exec_session,
            &peer_exec_actor,
            &crate::task_sync::evidence::acceptance::AcceptanceUseRequest {
                decision: ObjectId::mint(),
                origin: f.request.origin.clone(),
                binding: peer_binding_b,
                proof: crate::task_sync::evidence::acceptance::HistoricalProof::Evaluation {
                    evaluation: eval_b.evaluation.clone(),
                    governing_witness: witness_id,
                },
                origin_cuts: peer_cuts,
                verification_decisions: Vec::new(),
            },
            at(20),
        )
        .unwrap();
    let malformed_summary = peer
        .imported_acceptance_summary(&malformed_decision, at(21))
        .unwrap();
    assert!(
        !malformed_summary.recorded_eligible && malformed_summary.refusal.is_some(),
        "malformed non-event withheld object must fail closed: {malformed_summary:?}"
    );
}

#[test]
fn requalifying_withheld_feed_position_updates_member_and_rejects_contradictory_withheld_work_id() {
    use crate::task_sync::evidence::witnesses::{
        FeedMember, FeedMemberWithheldReason, OriginFeed, OriginFeedSegment,
    };
    use crate::task_sync::evidence::{EvidencePack, RecordEnvelope, RecordKind};

    let f = fixture();
    let project_id = project();
    let origin = f.request.origin.clone();
    let project_feed = crate::FeedId::Project(project_id.clone());

    // Fetch a real native WorkEvent at position 1 on FeedId::Project from producer store.
    let (event_id_raw, event_bytes): (String, Vec<u8>) = f
        .store
        .connection
        .query_row(
            "SELECT e.object_id, o.canonical_json
             FROM work_feed_entries e
             JOIN objects o ON o.object_id = e.object_id
             WHERE e.feed_kind='project' AND e.feed_id=?1 AND e.position=1",
            [project_id.0.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    let event_id = ObjectId::from_stored(event_id_raw).unwrap();
    let event: crate::WorkEvent = serde_json::from_slice(&event_bytes).unwrap();
    let source = OriginFeed {
        origin: origin.clone(),
        project_id: project_id.clone(),
        feed: project_feed,
    };

    let make_segment_pack = |entry: FeedMember, extra: Option<RecordEnvelope>| {
        let segment = OriginFeedSegment {
            source: source.clone(),
            from_exclusive: 0,
            through: 1,
            predecessor: None,
            anchor: None,
            entries: vec![entry],
        };
        let seg_bytes = serde_json_canonicalizer::to_vec(&segment).unwrap();
        let seg_env = RecordEnvelope::from_canonical(
            origin.clone(),
            ObjectId::mint(),
            RecordKind::OriginFeedSegment.as_str(),
            seg_bytes,
        )
        .unwrap();
        let mut records = Vec::new();
        if let Some(env) = extra {
            records.push(env);
        }
        records.push(seg_env);
        EvidencePack::prepare(
            ObjectId::mint(),
            project_id.clone(),
            origin.clone(),
            records,
        )
        .unwrap()
    };

    let (origin_kind, origin_bytes): (String, Vec<u8>) = f
        .store
        .connection
        .query_row(
            "SELECT object_kind, canonical_json FROM objects WHERE object_id=?1",
            [origin.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    let origin_env =
        RecordEnvelope::from_canonical(origin.clone(), origin.clone(), &origin_kind, origin_bytes)
            .unwrap();

    let mut peer = SqliteStore::open_in_memory().unwrap();
    // 1. Retain a withheld segment claiming the real work_id (with the origin record).
    let withheld_pack = make_segment_pack(
        FeedMember {
            position: 1,
            object_kind: "work_event".into(),
            object_id: event_id.clone(),
            withheld_reason: Some(FeedMemberWithheldReason::SupersededCompletionText),
            withheld_work_id: Some(event.work_id),
            withheld_parent_id: event.work.parent_id,
            withheld_child_requirement: Some(event.work.child_requirement),
        },
        Some(origin_env),
    );
    peer.retain_evidence_batch(&project_id, &[(&withheld_pack, &ObjectId::mint())])
        .unwrap();
    let before_withheld: Option<String> = peer
        .connection
        .query_row(
            "SELECT withheld_reason FROM work_task_sync_evidence_feed_members WHERE position=1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        before_withheld.as_deref(),
        Some("superseded_completion_text")
    );

    // 2. Reject a contradictory withheld segment claiming a DIFFERENT work_id at position 1.
    let wrong_work_id = crate::WorkId::new();
    let forged_pack = make_segment_pack(
        FeedMember {
            position: 1,
            object_kind: "work_event".into(),
            object_id: event_id.clone(),
            withheld_reason: Some(FeedMemberWithheldReason::SupersededCompletionText),
            withheld_work_id: Some(wrong_work_id),
            withheld_parent_id: event.work.parent_id,
            withheld_child_requirement: Some(event.work.child_requirement),
        },
        None,
    );
    assert!(
        peer.retain_evidence_batch(&project_id, &[(&forged_pack, &ObjectId::mint())])
            .is_err(),
        "contradictory withheld work_id at existing position must be refused"
    );

    // 3. Retain a later non-withheld segment supplying the qualified original body for position 1.
    let event_env = RecordEnvelope::from_canonical(
        origin.clone(),
        event_id.clone(),
        RecordKind::WorkEvent.as_str(),
        event_bytes,
    )
    .unwrap();
    let qualified_pack = make_segment_pack(
        FeedMember {
            position: 1,
            object_kind: "work_event".into(),
            object_id: event_id.clone(),
            withheld_reason: None,
            withheld_work_id: None,
            withheld_parent_id: None,
            withheld_child_requirement: None,
        },
        Some(event_env),
    );
    peer.retain_evidence_batch(&project_id, &[(&qualified_pack, &ObjectId::mint())])
        .unwrap();
    let (after_withheld, after_work_id): (Option<String>, Option<String>) = peer
        .connection
        .query_row(
            "SELECT withheld_reason, work_id FROM work_task_sync_evidence_feed_members WHERE position=1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(after_withheld, None);
    assert_eq!(
        after_work_id.as_deref(),
        Some(event.work_id.0.to_string().as_str())
    );

    // 4. Reject a withheld segment claiming a wrong work_id against the now-retained qualified body.
    assert!(
        peer.retain_evidence_batch(&project_id, &[(&forged_pack, &ObjectId::mint())])
            .is_err(),
        "contradictory withheld work_id against retained qualified original must be refused"
    );
    let health = peer.verify_all().unwrap();
    assert!(health.is_healthy(), "{health:?}");
}

#[test]
fn closure_probe_enforces_object_budget_iteratively() {
    use crate::storage::TaskSyncFolderApply;
    use crate::task_sync::evidence::limits::{Dimension, LimitKind};

    struct ResetGuard;
    impl Drop for ResetGuard {
        fn drop(&mut self) {
            super::super::disclosure::CLOSURE_PROBE_MAX_OBJECTS_OVERRIDE
                .with(|limit| limit.set(None));
        }
    }

    let mut f = fixture();
    let project_id = project();
    let mut profile = f.request.profile.clone();
    profile.include_notes = true;
    // Create sync baseline so the project pre-check enables closure probing.
    let exported = f
        .store
        .export_task_sync_folder(&project_id, &profile)
        .unwrap();
    f.store
        .apply_task_sync_folder(
            TaskSyncFolderApply {
                project: &project_id,
                actor: &actor("importer"),
                tree: &exported.tree,
                export_basis: &exported.export_basis,
                profile: &profile,
                complete: true,
                now: at(6),
            },
            "seed-baseline-for-budget",
        )
        .unwrap();

    let _guard = ResetGuard;
    super::super::disclosure::CLOSURE_PROBE_MAX_OBJECTS_OVERRIDE.with(|limit| limit.set(Some(1)));
    let err = f
        .store
        .capture_native_evidence(
            &project_id,
            &SessionId("runner".into()),
            &actor("runner"),
            &f.request,
            &DevelopmentNoopRedactor,
        )
        .unwrap_err();
    match err {
        crate::storage::work::task_sync::evidence::PersistenceError::Evidence(
            crate::task_sync::evidence::EvidenceError::Oversize(oversize),
        ) => {
            assert_eq!(oversize.kind, LimitKind::BatchTooLarge);
            assert_eq!(oversize.dimension, Dimension::Objects);
            assert_eq!(oversize.limit, 1);
        }
        other => panic!("expected typed BatchTooLarge object limit error, got {other:?}"),
    }
}

#[test]
fn tagged_historical_marker_is_not_superseded_by_later_same_actor_time_episode() {
    use crate::storage::TaskSyncFolderApply;
    use crate::storage::work::test_support::{claim, complete, evidence};

    let mut store = SqliteStore::open_in_memory().unwrap();
    let project_id = project();
    let profile = crate::task_sync::progress::ExportProfile {
        include_notes: true,
        origin_machine: Some("native-test".into()),
    };
    let item = store
        .create_work(
            &crate::storage::work::test_support::root_request(&project_id.0, "tagged-marker", 1),
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    let claim_a = claim(&mut store, &item, "runner", "claim-tm-a", 2, 300);
    let ev_a = evidence(&mut store, &item, &claim_a, "runner", "ev-tm-a", 3);
    store
        .checkpoint_work(
            &crate::CheckpointWorkRequest {
                work_id: item.work_id,
                run_id: claim_a.run_id,
                expected_work_revision: item.revision,
                holder: SessionId("runner".into()),
                claim_id: claim_a.claim_id,
                claim_fence: claim_a.fence,
                summary: "A_orig".into(),
                evidence: Some(vec![ev_a.clone()]),
                actor: actor("runner"),
                idempotency_key: "cp-tm-a".into(),
                checkpointed_at: at(4),
            },
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    complete(
        &mut store,
        &item,
        &claim_a,
        "runner",
        &ev_a,
        "done-tm-a",
        10,
    )
    .unwrap();

    // Revise episode A to "A_final".
    let exported = store
        .export_task_sync_folder(&project_id, &profile)
        .unwrap();
    let mut revised_a = exported.tree;
    revised_a.tasks[0].completion.as_mut().unwrap().summary = "A_final".into();
    store
        .apply_task_sync_folder(
            TaskSyncFolderApply {
                project: &project_id,
                actor: &actor("importer"),
                tree: &revised_a,
                export_basis: &exported.export_basis,
                profile: &profile,
                complete: true,
                now: at(11),
            },
            "revise-tm-a",
        )
        .unwrap();

    // Reopen and complete episode B with the EXACT same actor & timestamp (10) and "B_final".
    let current = store.get_work_item(item.work_id).unwrap();
    store
        .reopen_work(
            &crate::ReopenWorkRequest {
                work_id: item.work_id,
                expected_work_revision: current.revision,
                reason: "Reopen for B".into(),
                actor: actor("planner"),
                idempotency_key: "reopen-tm-b".into(),
                reopened_at: at(12),
            },
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    let reopened = store.get_work_item(item.work_id).unwrap();
    let claim_b = claim(&mut store, &reopened, "runner", "claim-tm-b", 13, 300);
    let ev_b = evidence(&mut store, &reopened, &claim_b, "runner", "ev-tm-b", 14);
    store
        .checkpoint_work(
            &crate::CheckpointWorkRequest {
                work_id: reopened.work_id,
                run_id: claim_b.run_id,
                expected_work_revision: reopened.revision,
                holder: SessionId("runner".into()),
                claim_id: claim_b.claim_id,
                claim_fence: claim_b.fence,
                summary: "B_final".into(),
                evidence: Some(vec![ev_b.clone()]),
                actor: actor("runner"),
                idempotency_key: "cp-tm-b".into(),
                checkpointed_at: at(15),
            },
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    complete(
        &mut store,
        &reopened,
        &claim_b,
        "runner",
        &ev_b,
        "done-tm-b",
        10,
    )
    .unwrap();

    // Episode A's tagged final marker ("A_final", episode 0) must NOT be treated as superseded
    // by episode B ("B_final", episode 1) even though both share actor=runner and completed_at=10.
    let marker_a_final = crate::WorkGraphSnapshotCompletion {
        summary: "A_final".into(),
        completed_at: at(10),
        actor: actor("runner"),
        shared_text_revision: false,
        completion_episode: Some(0),
    };
    super::super::disclosure::check_restored_completion(
        &store.connection,
        item.work_id,
        &marker_a_final,
    )
    .expect("episode 0 final marker must not be superseded by episode 1");

    // Meanwhile episode A's old text ("A_orig", episode 0) MUST still be refused!
    let marker_a_orig = crate::WorkGraphSnapshotCompletion {
        summary: "A_orig".into(),
        completed_at: at(10),
        actor: actor("runner"),
        shared_text_revision: false,
        completion_episode: Some(0),
    };
    assert!(
        super::super::disclosure::check_restored_completion(
            &store.connection,
            item.work_id,
            &marker_a_orig,
        )
        .is_err()
    );

    // Untagged queries (completion_episode: None) must NOT attribute supersession
    // across separate same-actor/time episodes: A_final stays allowed, while A_orig
    // (superseded in episode 0) is still refused.
    let untagged_a_final = crate::WorkGraphSnapshotCompletion {
        completion_episode: None,
        ..marker_a_final
    };
    super::super::disclosure::check_restored_completion(
        &store.connection,
        item.work_id,
        &untagged_a_final,
    )
    .expect("untagged A_final must not be falsely superseded by episode B_final");
    let untagged_a_orig = crate::WorkGraphSnapshotCompletion {
        completion_episode: None,
        ..marker_a_orig
    };
    assert!(
        super::super::disclosure::check_restored_completion(
            &store.connection,
            item.work_id,
            &untagged_a_orig,
        )
        .is_err(),
        "untagged A_orig must still be refused"
    );

    // Also verify untagged marker fallback when the enclosing restored record belongs
    // to a later episode with a DIFFERENT completed_at (so record_id episode lookup
    // must NOT shadow the earlier episode's untagged supersession entry).
    let cur = store.get_work_item(item.work_id).unwrap();
    store
        .reopen_work(
            &crate::ReopenWorkRequest {
                work_id: item.work_id,
                expected_work_revision: cur.revision,
                actor: actor("planner"),
                reason: "reopen for later timestamp episode C".into(),
                idempotency_key: "ep-c-reopen".into(),
                reopened_at: at(18),
            },
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    let cur = store.get_work_item(item.work_id).unwrap();
    let held_c = claim(&mut store, &cur, "runner", "ep-c-claim", 19, 300);
    let ev_c = evidence(&mut store, &cur, &held_c, "runner", "ep-c-ev", 19);
    let _cp_c = crate::storage::work::test_support::checkpoint(
        &mut store,
        &cur,
        &held_c,
        "runner",
        "ep-c-cp",
        19,
        std::slice::from_ref(&ev_c),
    );
    complete(&mut store, &cur, &held_c, "runner", &ev_c, "ep-c-done", 20).unwrap();
    let snap_c = store
        .save_work_graph_snapshot(
            &project_id,
            &actor("saver"),
            None,
            crate::WorkGraphSnapshotDestinationKind::File,
            at(21),
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    let mut loaded_c = SqliteStore::open_in_memory().unwrap();
    loaded_c
        .load_work_graph_snapshot(
            &project_id,
            &actor("loader"),
            &serde_json::to_vec(&snap_c.document).unwrap(),
            false,
            at(22),
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    let rec_rows: Vec<String> = loaded_c
        .connection
        .prepare(
            "SELECT record_id FROM work_restored_records WHERE work_id=?1 ORDER BY generation_index",
        )
        .unwrap()
        .query_map([item.work_id.0.to_string()], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let latest_rec_id = ObjectId::from_stored(rec_rows.last().unwrap().clone()).unwrap();
    let info_c = crate::storage::work::task_sync::shared::work_disclosure_supersession(
        &loaded_c.connection,
        item.work_id,
    )
    .unwrap();
    assert!(
        info_c.is_restored_completion_superseded_in_record(Some(&latest_rec_id), &untagged_a_orig),
        "untagged superseded marker from an earlier episode must still be detected inside a later-timestamp episode's restored record"
    );
}

#[test]
fn withheld_work_id_checked_against_local_object_and_reverse_order_body_admission() {
    use crate::task_sync::evidence::witnesses::{
        FeedMember, FeedMemberWithheldReason, OriginFeed, OriginFeedSegment,
    };
    use crate::task_sync::evidence::{EvidencePack, RecordEnvelope, RecordKind};

    let f = fixture();
    let project_id = project();
    let origin = f.request.origin.clone();
    let project_feed = crate::FeedId::Project(project_id.clone());

    let (event_id_raw, event_bytes): (String, Vec<u8>) = f
        .store
        .connection
        .query_row(
            "SELECT e.object_id, o.canonical_json
             FROM work_feed_entries e
             JOIN objects o ON o.object_id = e.object_id
             WHERE e.feed_kind='project' AND e.feed_id=?1 AND e.position=1",
            [project_id.0.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    let event_id = ObjectId::from_stored(event_id_raw).unwrap();
    let (origin_kind, origin_bytes): (String, Vec<u8>) = f
        .store
        .connection
        .query_row(
            "SELECT object_kind, canonical_json FROM objects WHERE object_id=?1",
            [origin.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    let origin_env =
        RecordEnvelope::from_canonical(origin.clone(), origin.clone(), &origin_kind, origin_bytes)
            .unwrap();
    let event_env = RecordEnvelope::from_canonical(
        origin.clone(),
        event_id.clone(),
        RecordKind::WorkEvent.as_str(),
        event_bytes.clone(),
    )
    .unwrap();
    let source = OriginFeed {
        origin: origin.clone(),
        project_id: project_id.clone(),
        feed: project_feed,
    };

    let wrong_work_id = crate::WorkId::new();
    let forged_segment = OriginFeedSegment {
        source,
        from_exclusive: 0,
        through: 1,
        predecessor: None,
        anchor: None,
        entries: vec![FeedMember {
            position: 1,
            object_kind: "work_event".into(),
            object_id: event_id.clone(),
            withheld_reason: Some(FeedMemberWithheldReason::SupersededCompletionText),
            withheld_work_id: Some(wrong_work_id),
            withheld_parent_id: None,
            withheld_child_requirement: Some(crate::ChildRequirement::Required),
        }],
    };
    let forged_seg_env = RecordEnvelope::from_canonical(
        origin.clone(),
        ObjectId::mint(),
        RecordKind::OriginFeedSegment.as_str(),
        serde_json_canonicalizer::to_vec(&forged_segment).unwrap(),
    )
    .unwrap();

    // Case A: local unqualified WorkEvent already exists natively in `f.store`; admitting a
    // withheld segment from a foreign origin claiming a wrong work_id must be refused immediately.
    let foreign = fixture();
    let foreign_origin = foreign.request.origin.clone();
    let (foreign_origin_kind, foreign_origin_bytes): (String, Vec<u8>) = foreign
        .store
        .connection
        .query_row(
            "SELECT object_kind, canonical_json FROM objects WHERE object_id=?1",
            [foreign_origin.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    let foreign_origin_env = RecordEnvelope::from_canonical(
        foreign_origin.clone(),
        foreign_origin.clone(),
        &foreign_origin_kind,
        foreign_origin_bytes,
    )
    .unwrap();
    let foreign_forged_segment = OriginFeedSegment {
        source: OriginFeed {
            origin: foreign_origin.clone(),
            project_id: project_id.clone(),
            feed: crate::FeedId::Project(project_id.clone()),
        },
        from_exclusive: 0,
        through: 1,
        predecessor: None,
        anchor: None,
        entries: vec![FeedMember {
            position: 1,
            object_kind: "work_event".into(),
            object_id: event_id.clone(),
            withheld_reason: Some(FeedMemberWithheldReason::SupersededCompletionText),
            withheld_work_id: Some(wrong_work_id),
            withheld_parent_id: None,
            withheld_child_requirement: Some(crate::ChildRequirement::Required),
        }],
    };
    let foreign_forged_seg_env = RecordEnvelope::from_canonical(
        foreign_origin.clone(),
        ObjectId::mint(),
        RecordKind::OriginFeedSegment.as_str(),
        serde_json_canonicalizer::to_vec(&foreign_forged_segment).unwrap(),
    )
    .unwrap();
    let mut f = f;
    let pack_a = EvidencePack::prepare(
        ObjectId::mint(),
        project_id.clone(),
        foreign_origin,
        vec![foreign_origin_env, foreign_forged_seg_env],
    )
    .unwrap();
    assert!(
        f.store
            .retain_evidence_batch(&project_id, &[(&pack_a, &ObjectId::mint())])
            .is_err(),
        "withheld segment contradicting local work_event must be refused"
    );
    assert!(f.store.verify_all().unwrap().is_healthy());

    // Case B (reverse order): withheld segment with wrong work_id is retained BEFORE the body
    // exists; later admitting the WorkEvent body alone (with NO segment) must be refused!
    let mut peer_b = SqliteStore::open_in_memory().unwrap();
    let pack_b1 = EvidencePack::prepare(
        ObjectId::mint(),
        project_id.clone(),
        origin.clone(),
        vec![origin_env, forged_seg_env],
    )
    .unwrap();
    peer_b
        .retain_evidence_batch(&project_id, &[(&pack_b1, &ObjectId::mint())])
        .unwrap();
    let pack_b2 = EvidencePack::prepare(
        ObjectId::mint(),
        project_id.clone(),
        origin.clone(),
        vec![event_env],
    )
    .unwrap();
    assert!(
        peer_b
            .retain_evidence_batch(&project_id, &[(&pack_b2, &ObjectId::mint())])
            .is_err(),
        "admitting a WorkEvent body contradicting an existing withheld feed member must be refused"
    );
    assert!(peer_b.verify_all().unwrap().is_healthy());

    // Case C (M3 reverse order): withheld WorkEvent admitted first for an absent object_id,
    // then a valid non-WorkEvent body (WorkEvidence) arrives under that same object_id -> REFUSED.
    let non_event_id = f.original.clone();
    let non_event_bytes: Vec<u8> = f
        .store
        .connection
        .query_row(
            "SELECT canonical_json FROM objects WHERE object_id=?1",
            [non_event_id.as_str()],
            |row| row.get(0),
        )
        .unwrap();
    let non_event_env = RecordEnvelope::from_canonical(
        origin.clone(),
        non_event_id.clone(),
        RecordKind::WorkEvidence.as_str(),
        non_event_bytes.clone(),
    )
    .unwrap();
    let conflicting_kind_seg = OriginFeedSegment {
        source: OriginFeed {
            origin: origin.clone(),
            project_id: project_id.clone(),
            feed: crate::FeedId::Project(project_id.clone()),
        },
        from_exclusive: 0,
        through: 1,
        predecessor: None,
        anchor: None,
        entries: vec![FeedMember {
            position: 1,
            object_kind: "work_event".into(),
            object_id: non_event_id.clone(),
            withheld_reason: Some(FeedMemberWithheldReason::SupersededCompletionText),
            withheld_work_id: Some(f.work),
            withheld_parent_id: None,
            withheld_child_requirement: Some(crate::ChildRequirement::Required),
        }],
    };
    let conflicting_kind_seg_env = RecordEnvelope::from_canonical(
        origin.clone(),
        ObjectId::mint(),
        RecordKind::OriginFeedSegment.as_str(),
        serde_json_canonicalizer::to_vec(&conflicting_kind_seg).unwrap(),
    )
    .unwrap();
    let (origin_kind2, origin_bytes2): (String, Vec<u8>) = f
        .store
        .connection
        .query_row(
            "SELECT object_kind, canonical_json FROM objects WHERE object_id=?1",
            [origin.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    let origin_env_c = RecordEnvelope::from_canonical(
        origin.clone(),
        origin.clone(),
        &origin_kind2,
        origin_bytes2.clone(),
    )
    .unwrap();
    let mut peer_c = SqliteStore::open_in_memory().unwrap();
    let reverse_seg_pack = EvidencePack::prepare(
        ObjectId::mint(),
        project_id.clone(),
        origin.clone(),
        vec![origin_env_c, conflicting_kind_seg_env.clone()],
    )
    .unwrap();
    peer_c
        .retain_evidence_batch(&project_id, &[(&reverse_seg_pack, &ObjectId::mint())])
        .unwrap();
    let reverse_body_pack = EvidencePack::prepare(
        ObjectId::mint(),
        project_id.clone(),
        origin.clone(),
        vec![non_event_env.clone()],
    )
    .unwrap();
    assert!(
        peer_c
            .retain_evidence_batch(&project_id, &[(&reverse_body_pack, &ObjectId::mint())])
            .is_err(),
        "admitting a non-WorkEvent body under a withheld WorkEvent object_id must be refused"
    );
    assert!(peer_c.verify_all().unwrap().is_healthy());

    // Case D (M3 forward order): non-WorkEvent body arrives first, then withheld WorkEvent
    // segment under that same object_id -> REFUSED.
    let origin_env_d = RecordEnvelope::from_canonical(
        origin.clone(),
        origin.clone(),
        &origin_kind2,
        origin_bytes2,
    )
    .unwrap();
    let mut peer_d = SqliteStore::open_in_memory().unwrap();
    let forward_body_pack = EvidencePack::prepare(
        ObjectId::mint(),
        project_id.clone(),
        origin.clone(),
        vec![origin_env_d, non_event_env],
    )
    .unwrap();
    peer_d
        .retain_evidence_batch(&project_id, &[(&forward_body_pack, &ObjectId::mint())])
        .unwrap();
    let forward_seg_pack = EvidencePack::prepare(
        ObjectId::mint(),
        project_id.clone(),
        origin.clone(),
        vec![conflicting_kind_seg_env],
    )
    .unwrap();
    assert!(
        peer_d
            .retain_evidence_batch(&project_id, &[(&forward_seg_pack, &ObjectId::mint())])
            .is_err(),
        "admitting a withheld WorkEvent segment for an existing non-WorkEvent object_id must be refused"
    );
    assert!(peer_d.verify_all().unwrap().is_healthy());

    // Case E (M4 bounded index lookup): verify SQLite uses the partial withheld index
    // (work_task_sync_feed_withheld_object) scoped to (project_id, origin_id, object_id)
    // with zero full-table-scan steps.
    let mut probe_stmt = peer_c
        .connection
        .prepare(
            "SELECT position, object_kind, work_id, withheld_parent_id, withheld_child_requirement
             FROM work_task_sync_evidence_feed_members
             INDEXED BY work_task_sync_feed_withheld_object
             WHERE project_id=?1 AND origin_id=?2 AND object_id=?3 AND withheld_reason IS NOT NULL",
        )
        .unwrap();
    let _hit_count = probe_stmt
        .query_map(
            rusqlite::params![
                project_id.0.as_str(),
                origin.as_str(),
                non_event_id.as_str()
            ],
            |row| row.get::<_, i64>(0),
        )
        .unwrap()
        .count();
    let _miss_count = probe_stmt
        .query_map(
            rusqlite::params![
                project_id.0.as_str(),
                origin.as_str(),
                ObjectId::mint().as_str()
            ],
            |row| row.get::<_, i64>(0),
        )
        .unwrap()
        .count();
    assert_eq!(
        probe_stmt.get_status(rusqlite::StatementStatus::FullscanStep),
        0,
        "withheld reverse-arrival probe must execute zero full-table-scan steps"
    );
    let plan_rows: Vec<String> = peer_c
        .connection
        .prepare(
            "EXPLAIN QUERY PLAN
             SELECT position, object_kind, work_id, withheld_parent_id, withheld_child_requirement
             FROM work_task_sync_evidence_feed_members
             INDEXED BY work_task_sync_feed_withheld_object
             WHERE project_id=?1 AND origin_id=?2 AND object_id=?3 AND withheld_reason IS NOT NULL",
        )
        .unwrap()
        .query_map(
            rusqlite::params![
                project_id.0.as_str(),
                origin.as_str(),
                non_event_id.as_str()
            ],
            |row| row.get::<_, String>(3),
        )
        .unwrap()
        .collect::<std::result::Result<Vec<_>, _>>()
        .unwrap();
    assert!(
        plan_rows.iter().any(|detail| detail.contains("SEARCH")
            && detail.contains("work_task_sync_feed_withheld_object")),
        "withheld reverse-arrival probe must use partial index work_task_sync_feed_withheld_object: {plan_rows:?}"
    );

    // Case F (non-work_event withheld kind conflict in BOTH arrival orders + verify_counts):
    // a withheld work_checkpoint marker referencing an object_id that is actually a canonical WorkEvent.
    let withheld_checkpoint_seg = OriginFeedSegment {
        source: OriginFeed {
            origin: origin.clone(),
            project_id: project_id.clone(),
            feed: crate::FeedId::Project(project_id.clone()),
        },
        from_exclusive: 0,
        through: 1,
        predecessor: None,
        anchor: None,
        entries: vec![FeedMember {
            position: 1,
            object_kind: RecordKind::WorkCheckpoint.as_str().into(),
            object_id: event_id.clone(),
            withheld_reason: Some(FeedMemberWithheldReason::SupersededCompletionText),
            withheld_work_id: None,
            withheld_parent_id: None,
            withheld_child_requirement: None,
        }],
    };
    let withheld_checkpoint_seg_env = RecordEnvelope::from_canonical(
        origin.clone(),
        ObjectId::mint(),
        RecordKind::OriginFeedSegment.as_str(),
        serde_json_canonicalizer::to_vec(&withheld_checkpoint_seg).unwrap(),
    )
    .unwrap();
    let (origin_kind3, origin_bytes3): (String, Vec<u8>) = f
        .store
        .connection
        .query_row(
            "SELECT object_kind, canonical_json FROM objects WHERE object_id=?1",
            [origin.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    let event_bytes_f: Vec<u8> = f
        .store
        .connection
        .query_row(
            "SELECT canonical_json FROM objects WHERE object_id=?1",
            [event_id.as_str()],
            |row| row.get(0),
        )
        .unwrap();
    let event_env_f = RecordEnvelope::from_canonical(
        origin.clone(),
        event_id.clone(),
        RecordKind::WorkEvent.as_str(),
        event_bytes_f,
    )
    .unwrap();

    // F1 (reverse order): withheld work_checkpoint marker first, then canonical WorkEvent -> REFUSED.
    let mut peer_f1 = SqliteStore::open_in_memory().unwrap();
    let origin_env_f1 = RecordEnvelope::from_canonical(
        origin.clone(),
        origin.clone(),
        &origin_kind3,
        origin_bytes3.clone(),
    )
    .unwrap();
    let pack_f1_seg = EvidencePack::prepare(
        ObjectId::mint(),
        project_id.clone(),
        origin.clone(),
        vec![origin_env_f1, withheld_checkpoint_seg_env.clone()],
    )
    .unwrap();
    peer_f1
        .retain_evidence_batch(&project_id, &[(&pack_f1_seg, &ObjectId::mint())])
        .unwrap();
    let pack_f1_ev = EvidencePack::prepare(
        ObjectId::mint(),
        project_id.clone(),
        origin.clone(),
        vec![event_env_f.clone()],
    )
    .unwrap();
    assert!(
        peer_f1
            .retain_evidence_batch(&project_id, &[(&pack_f1_ev, &ObjectId::mint())])
            .is_err(),
        "admitting a canonical WorkEvent colliding with a withheld work_checkpoint marker must be refused"
    );
    assert!(peer_f1.verify_all().unwrap().is_healthy());

    // F2 (forward order): canonical WorkEvent first, then withheld work_checkpoint marker -> REFUSED.
    let mut peer_f2 = SqliteStore::open_in_memory().unwrap();
    let origin_env_f2 = RecordEnvelope::from_canonical(
        origin.clone(),
        origin.clone(),
        &origin_kind3,
        origin_bytes3,
    )
    .unwrap();
    let pack_f2_ev = EvidencePack::prepare(
        ObjectId::mint(),
        project_id.clone(),
        origin.clone(),
        vec![origin_env_f2, event_env_f],
    )
    .unwrap();
    peer_f2
        .retain_evidence_batch(&project_id, &[(&pack_f2_ev, &ObjectId::mint())])
        .unwrap();
    let pack_f2_seg = EvidencePack::prepare(
        ObjectId::mint(),
        project_id.clone(),
        origin.clone(),
        vec![withheld_checkpoint_seg_env],
    )
    .unwrap();
    assert!(
        peer_f2
            .retain_evidence_batch(&project_id, &[(&pack_f2_seg, &ObjectId::mint())])
            .is_err(),
        "admitting a withheld work_checkpoint marker colliding with an existing WorkEvent must be refused"
    );
    assert!(peer_f2.verify_all().unwrap().is_healthy());

    // F3 (verify_counts doctor detection): injecting a withheld work_checkpoint row whose
    // object_id already exists in objects as work_event must fail verify_all().
    peer_f1
        .connection
        .execute(
            "INSERT INTO objects(object_id, object_kind, canonical_json, created_at)
             VALUES (?1, 'work_event', ?2, '2026-01-01T00:00:00Z')",
            rusqlite::params![event_id.as_str(), b"{}".as_slice()],
        )
        .unwrap();
    assert!(
        !peer_f1.verify_all().unwrap().is_healthy(),
        "verify_counts must flag a withheld non-work_event feed member whose object_id has a different canonical kind"
    );
}

#[test]
fn restored_layer_tagged_completion_checkpoint_blocked_when_proof_in_another_layer() {
    use crate::storage::work::test_support::{claim, complete, evidence, root_request};
    use crate::task_sync::evidence::{RecordEnvelope, RecordKind};
    use crate::{WorkGraphSnapshotEvent, WorkGraphSnapshotRecordPayload};
    use std::collections::BTreeMap;

    let mut store = SqliteStore::open_in_memory().unwrap();
    let project_id = project();
    let work = store
        .create_work(
            &root_request(&project_id.0, "Cross-layer checkpoint task", 1),
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    let held = claim(&mut store, &work, "runner", "cross-layer-claim", 2, 300);
    let ev = evidence(&mut store, &work, &held, "runner", "cross-layer-ev", 3);
    store
        .checkpoint_work(
            &crate::CheckpointWorkRequest {
                work_id: work.work_id,
                run_id: held.run_id,
                expected_work_revision: work.revision,
                holder: SessionId("runner".into()),
                claim_id: held.claim_id,
                claim_fence: held.fence,
                summary: "Superseded cross-layer prose".into(),
                evidence: Some(vec![ev.clone()]),
                actor: actor("runner"),
                idempotency_key: "cross-layer-cp".into(),
                checkpointed_at: at(4),
            },
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    complete(
        &mut store,
        &work,
        &held,
        "runner",
        &ev,
        "cross-layer-complete",
        5,
    )
    .unwrap();

    // Save a base snapshot, then construct a valid 3-generation graph where:
    // - gen 0 has the tagged completion checkpoint (`completion_checkpoint: true`,
    //   `completion_episode: Some(0)`) while `history.completion` is `None` (item open)
    // - gen 1 has the matching tagged completion proof (`completion_episode: Some(0)`,
    //   same superseded summary)
    // - gen 2 corrects episode 0 (`shared_text_revision: true`) to clean prose.
    let snap = store
        .save_work_graph_snapshot(
            &project_id,
            &actor("saver"),
            None,
            crate::WorkGraphSnapshotDestinationKind::File,
            at(6),
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    let mut doc = snap.document;
    let orig_rec = doc.body.records[0].clone();
    let WorkGraphSnapshotRecordPayload::Native {
        history: orig_history,
    } = &orig_rec.payload
    else {
        panic!("expected native payload");
    };
    let orig_comp = orig_history.completion.clone().unwrap();
    let mut gen0 = orig_rec.clone();
    gen0.generation_index = 0;
    let mut gen0_item = doc.body.items[0].clone();
    gen0_item.lifecycle = crate::WorkLifecycle::Open;
    let gen0_record = crate::RestoredRecord {
        schema_version: crate::WORK_GRAPH_SNAPSHOT_SCHEMA_VERSION,
        project_id: project_id.clone(),
        work_id: work.work_id,
        generation_index: 0,
        item: gen0_item,
        relations: crate::RestoredRelationBasis {
            prerequisites: Vec::new(),
            blockers: Vec::new(),
        },
        history: crate::WorkGraphSnapshotHistory {
            source_notices: Vec::new(),
            notes: Vec::new(),
            events: vec![WorkGraphSnapshotEvent {
                kind: "checkpointed".into(),
                work_revision: work.revision,
                actor: actor("runner"),
                occurred_at: at(4),
                reason: Some("Superseded cross-layer prose".into()),
                lifecycle: None,
                related_work_id: None,
                related_work_revision: None,
                completion_checkpoint: true,
                completion_episode: Some(0),
            }],
            completion: None,
        },
    };
    let gen0_obj = crate::CanonicalObject::mint(&gen0_record).unwrap();
    gen0.payload = WorkGraphSnapshotRecordPayload::Restored {
        object_id: gen0_obj.key().clone(),
        canonical_json: serde_json::to_value(&gen0_record).unwrap(),
    };

    let mut gen1 = orig_rec.clone();
    gen1.generation_index = 1;
    let mut gen1_comp = orig_comp.clone();
    gen1_comp.summary = "Superseded cross-layer prose".into();
    gen1_comp.completion_episode = Some(0);
    let gen1_record = crate::RestoredRecord {
        schema_version: crate::WORK_GRAPH_SNAPSHOT_SCHEMA_VERSION,
        project_id: project_id.clone(),
        work_id: work.work_id,
        generation_index: 1,
        item: doc.body.items[0].clone(),
        relations: crate::RestoredRelationBasis {
            prerequisites: Vec::new(),
            blockers: Vec::new(),
        },
        history: crate::WorkGraphSnapshotHistory {
            source_notices: Vec::new(),
            notes: Vec::new(),
            events: Vec::new(),
            completion: Some(gen1_comp),
        },
    };
    let gen1_obj = crate::CanonicalObject::mint(&gen1_record).unwrap();
    gen1.payload = WorkGraphSnapshotRecordPayload::Restored {
        object_id: gen1_obj.key().clone(),
        canonical_json: serde_json::to_value(&gen1_record).unwrap(),
    };

    let mut gen2 = orig_rec;
    gen2.generation_index = 2;
    let mut gen2_comp = orig_comp;
    gen2_comp.summary = "Clean corrected cross-layer prose".into();
    gen2_comp.shared_text_revision = true;
    gen2_comp.completion_episode = Some(0);
    gen2.payload = WorkGraphSnapshotRecordPayload::Native {
        history: Box::new(crate::WorkGraphSnapshotHistory {
            source_notices: Vec::new(),
            notes: Vec::new(),
            events: Vec::new(),
            completion: Some(gen2_comp),
        }),
    };

    doc.body.records = vec![gen0, gen1, gen2];
    doc.body.summary.section_counts.records = 3;
    doc.manifest.summary = doc.body.summary.clone();
    doc.manifest.body_sha256 = crate::CanonicalObject::freeze(&doc.body)
        .unwrap()
        .key()
        .clone();

    let loaded_home = crate::test_support::temp_home().unwrap();
    let loaded_db = crate::project_database_path(loaded_home.path(), &project_id);
    std::fs::create_dir_all(loaded_db.parent().unwrap()).unwrap();
    let mut loaded = SqliteStore::open(&loaded_db).unwrap();
    loaded
        .load_work_graph_snapshot(
            &project_id,
            &actor("loader"),
            &serde_json::to_vec(&doc).unwrap(),
            false,
            at(7),
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    let origin = loaded
        .enroll_task_sync_origin(
            &project_id,
            &actor("loader"),
            &EnrollRequest {
                operation: uuid::Uuid::new_v4(),
                predecessor: None,
            },
            at(8),
        )
        .unwrap()
        .origin_id;

    let gen0_stored_id: String = loaded
        .connection
        .query_row(
            "SELECT record_id FROM work_restored_records WHERE work_id=?1 AND generation_index=0",
            [work.work_id.0.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    let gen0_stored_id = ObjectId::from_stored(gen0_stored_id).unwrap();
    let gen0_bytes: Vec<u8> = loaded
        .connection
        .query_row(
            "SELECT canonical_json FROM objects WHERE object_id=?1",
            [gen0_stored_id.as_str()],
            |row| row.get(0),
        )
        .unwrap();
    let gen0_env = RecordEnvelope::from_canonical(
        origin.clone(),
        gen0_stored_id.clone(),
        RecordKind::WorkRestoredRecord.as_str(),
        gen0_bytes,
    )
    .unwrap();

    // 1. Direct disclosure::validate must refuse gen 0 even though the completion proof is in gen 1.
    let profile = fixture().request.profile;
    let err = super::super::disclosure::validate(
        &loaded.connection,
        &profile,
        [&gen0_env].into_iter(),
        &BTreeMap::new(),
    )
    .unwrap_err();
    assert!(
        err.to_string().contains("superseded completion text"),
        "disclosure::validate must refuse restored layer with superseded tagged checkpoint, got: {err}"
    );

    // 2. Closure probe must also classify gen 0 as containing superseded completion text.
    let mut probe_state = super::super::disclosure::ClosureProbeState::default();
    assert!(
        super::super::disclosure::closure_contains_superseded_completion(
            &loaded.connection,
            &origin,
            &gen0_stored_id,
            &mut probe_state,
        )
        .unwrap(),
        "closure probe must mark gen 0 as superseded when its tagged checkpoint belongs to a corrected episode"
    );
}

#[test]
fn optional_sibling_withheld_completion_requires_verified_body_while_required_child_always_refuses()
{
    use crate::WorkId;
    use crate::domain::{ChildRequirement, ReopenWorkRequest};
    use crate::storage::TaskSyncFolderApply;
    use crate::storage::work::test_support::{claim, complete, root_request};
    use crate::task_sync::evidence::acceptance::{
        AcceptanceUseRefusal, AcceptanceUseRequest, HistoricalProof,
    };

    let base_profile = fixture().request.profile;
    let project_id = project();

    // Build a helper that runs the full producer -> capture -> receiver seal check.
    let run_scenario = |correct_required_child: bool| {
        let origin_home = crate::test_support::temp_home().unwrap();
        let origin_db = crate::project_database_path(origin_home.path(), &project_id);
        std::fs::create_dir_all(origin_db.parent().unwrap()).unwrap();
        let mut store = SqliteStore::open(&origin_db).unwrap();
        let origin = store
            .enroll_task_sync_origin(
                &project_id,
                &actor("owner"),
                &EnrollRequest {
                    operation: uuid::Uuid::new_v4(),
                    predecessor: None,
                },
                at(1),
            )
            .unwrap()
            .origin_id;
        let root = store
            .create_work(
                &root_request(&project_id.0, "Root task", 1),
                &DevelopmentNoopRedactor,
            )
            .unwrap();
        let decomp = store
            .decompose_work(
                &crate::domain::DecomposeWorkRequest {
                    parent_id: root.work_id,
                    expected_parent_revision: root.revision,
                    children: vec![
                        crate::domain::ChildWorkDraft {
                            external_ref: None,
                            notes: Vec::new(),
                            local_key: "req".into(),
                            child_requirement: ChildRequirement::Required,
                            title: "Required child".into(),
                            outcome: "Required outcome".into(),
                            acceptance: vec!["Required done".into()],
                            acceptance_bindings: Vec::new(),
                            kind: crate::domain::WorkItemKind::Task,
                            priority: 1,
                            labels: Vec::new(),
                            assigned_to: None,
                            deferred_until: None,
                            evaluation_mode: None,
                        },
                        crate::domain::ChildWorkDraft {
                            external_ref: None,
                            notes: Vec::new(),
                            local_key: "opt".into(),
                            child_requirement: ChildRequirement::Optional,
                            title: "Optional sibling".into(),
                            outcome: "Optional outcome".into(),
                            acceptance: vec!["Optional done".into()],
                            acceptance_bindings: Vec::new(),
                            kind: crate::domain::WorkItemKind::Task,
                            priority: 1,
                            labels: Vec::new(),
                            assigned_to: None,
                            deferred_until: None,
                            evaluation_mode: None,
                        },
                    ],
                    prerequisites: Vec::new(),
                    authority: WorkPlanningAuthority::Project,
                    actor: actor("owner"),
                    idempotency_key: "sib-decomp".into(),
                    created_at: at(2),
                },
                &DevelopmentNoopRedactor,
            )
            .unwrap();
        let required_child = decomp.children[0].clone();
        let optional_sibling = decomp.children[1].clone();

        let complete_one =
            |store: &mut SqliteStore, work_id: WorkId, key: &str, summary: &str, tick: i64| {
                let item = store.get_work_item(work_id).unwrap();
                let held = claim(
                    store,
                    &item,
                    &format!("runner-{key}"),
                    &format!("claim-{key}"),
                    tick,
                    300,
                );
                let ev = store
                    .record_work_evidence(
                        &crate::RecordWorkEvidenceRequest {
                            work_id,
                            run_id: held.run_id,
                            expected_work_revision: item.revision,
                            holder: SessionId(format!("runner-{key}")),
                            claim_id: held.claim_id,
                            claim_fence: held.fence,
                            summary: format!("Evidence {key}"),
                            refs: Vec::new(),
                            actor: actor(&format!("runner-{key}")),
                            idempotency_key: format!("ev-{key}"),
                            recorded_at: at(tick + 1),
                        },
                        &DevelopmentNoopRedactor,
                    )
                    .unwrap();
                store
                    .checkpoint_work(
                        &crate::CheckpointWorkRequest {
                            work_id,
                            run_id: held.run_id,
                            expected_work_revision: item.revision,
                            holder: SessionId(format!("runner-{key}")),
                            claim_id: held.claim_id,
                            claim_fence: held.fence,
                            summary: summary.into(),
                            evidence: Some(vec![ev.clone()]),
                            actor: actor(&format!("runner-{key}")),
                            idempotency_key: format!("cp-{key}"),
                            checkpointed_at: at(tick + 2),
                        },
                        &DevelopmentNoopRedactor,
                    )
                    .unwrap();
                let _seal = complete(
                    store,
                    &item,
                    &held,
                    &format!("runner-{key}"),
                    &ev,
                    &format!("done-{key}"),
                    tick + 3,
                )
                .unwrap();
                let seal_id: String = store
                    .connection
                    .query_row(
                        "SELECT completion_seal_id FROM work_runs WHERE run_id=?1",
                        [held.run_id.0.to_string()],
                        |row| row.get(0),
                    )
                    .unwrap();
                (ObjectId::from_stored(seal_id).unwrap(), held.run_id)
            };

        // Report optional sibling (and, in scenario 2, required child v1) as completed via
        // task-sync (emitting CompletionReported WorkEvents on RootWork(root) without adding
        // superseded checkpoints to root's native WorkRootDelta chain), then correct their
        // shared completion text so those WorkEvents on RootWork(root) are withheld with
        // non-prose (parent_id=root, child_requirement=optional/required) BEFORE root completes.
        let exported0 = store
            .export_task_sync_folder(&project_id, &base_profile)
            .unwrap();
        let mut tree0 = exported0.tree;
        let opt_task = tree0
            .tasks
            .iter_mut()
            .find(|t| t.id == optional_sibling.work_id)
            .unwrap();
        opt_task.lifecycle = crate::WorkLifecycle::Completed;
        opt_task.completion = Some(crate::task_sync::SharedCompletion {
            summary: "Optional outdated completion draft".into(),
            completed_at: at(10),
            actor: crate::task_sync::SharedActor::from_actor(&actor("remote-opt")),
        });
        if correct_required_child {
            let req_task = tree0
                .tasks
                .iter_mut()
                .find(|t| t.id == required_child.work_id)
                .unwrap();
            req_task.lifecycle = crate::WorkLifecycle::Completed;
            req_task.completion = Some(crate::task_sync::SharedCompletion {
                summary: "Required v1 outdated draft".into(),
                completed_at: at(11),
                actor: crate::task_sync::SharedActor::from_actor(&actor("remote-req")),
            });
        }
        store
            .apply_task_sync_folder(
                TaskSyncFolderApply {
                    project: &project_id,
                    actor: &actor("importer"),
                    tree: &tree0,
                    export_basis: &exported0.export_basis,
                    profile: &base_profile,
                    complete: true,
                    now: at(15),
                },
                "report-v1-completions",
            )
            .unwrap();
        let exported1 = store
            .export_task_sync_folder(&project_id, &base_profile)
            .unwrap();
        let mut tree1 = exported1.tree;
        tree1
            .tasks
            .iter_mut()
            .find(|t| t.id == optional_sibling.work_id)
            .unwrap()
            .completion
            .as_mut()
            .unwrap()
            .summary = "Optional clean completion text".into();
        if correct_required_child {
            tree1
                .tasks
                .iter_mut()
                .find(|t| t.id == required_child.work_id)
                .unwrap()
                .completion
                .as_mut()
                .unwrap()
                .summary = "Required v1 clean text".into();
        }
        store
            .apply_task_sync_folder(
                TaskSyncFolderApply {
                    project: &project_id,
                    actor: &actor("importer"),
                    tree: &tree1,
                    export_basis: &exported1.export_basis,
                    profile: &base_profile,
                    complete: true,
                    now: at(25),
                },
                "correct-v1-completions",
            )
            .unwrap();
        if correct_required_child {
            let req_now = store.get_work_item(required_child.work_id).unwrap();
            store
                .reopen_work(
                    &ReopenWorkRequest {
                        work_id: req_now.work_id,
                        expected_work_revision: req_now.revision,
                        reason: "Reopen required child for clean native completion".into(),
                        actor: actor("owner"),
                        idempotency_key: "reopen-req-v2".into(),
                        reopened_at: at(27),
                    },
                    &DevelopmentNoopRedactor,
                )
                .unwrap();
        }
        // Shared clean Git repository so origin's root-v2 run and peer's run observe
        // the exact same SourceId.
        let shared_repo = tempfile::tempdir().unwrap();
        for args in [
            &["init"][..],
            &["config", "user.email", "test@example.com"],
            &["config", "user.name", "Test"],
        ] {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(shared_repo.path())
                .status()
                .unwrap();
            assert!(status.success());
        }
        std::fs::write(shared_repo.path().join("README.md"), "ok\n").unwrap();
        for args in [&["add", "README.md"][..], &["commit", "-m", "init"]] {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(shared_repo.path())
                .status()
                .unwrap();
            assert!(status.success());
        }
        let shared_source_id =
            crate::source::inspect(shared_repo.path(), crate::source::MAX_BUDGET)
                .source_id
                .unwrap();
        let shared_ws = shared_repo.path().to_string_lossy().into_owned();

        let (_req_seal, req_run) = complete_one(
            &mut store,
            required_child.work_id,
            "req-v2",
            "Required v2 clean summary",
            28,
        );
        // Complete root-v2 with a bound named root and matching SourceSighting so
        // seal.rs passes source-basis checks and reaches children::validate.
        let root_item = store.get_work_item(root.work_id).unwrap();
        let root_held = claim(
            &mut store,
            &root_item,
            "runner-root-v2",
            "claim-root-v2",
            35,
            300,
        );
        let root_session = SessionId("runner-root-v2".into());
        let root_token = store.resume_work_connection(&root_session, at(35)).unwrap();
        store
            .bind_named_root(
                &project_id,
                &root_session,
                &root_token,
                crate::storage::HostSessionAuthority::Work,
                root_held.claim_id,
                root_held.fence,
                &shared_ws,
                1,
                at(35),
                crate::domain::NamedRootBindingKind::Bound,
                None,
                &mut actor("runner-root-v2"),
                "origin-bind-root-v2",
                at(35),
            )
            .unwrap();
        let origin_run =
            crate::storage::work::query::load_work_run(&store.connection, root_held.run_id)
                .unwrap();
        let origin_binding = crate::domain::ControlWorkBinding {
            work_id: root_item.work_id,
            run_id: root_held.run_id,
            root_execution_id: origin_run.root_execution_id,
            work_revision: root_item.revision,
            claim_id: root_held.claim_id,
            claim_fence: root_held.fence,
        };
        let mut origin_exec_actor = actor("runner-root-v2");
        origin_exec_actor.session_id = Some(root_session.clone());
        origin_exec_actor.run_id = Some(root_held.run_id.0.to_string());
        let origin_root_view = store
            .read_named_root(
                &project_id,
                &root_session,
                &root_token,
                crate::storage::HostSessionAuthority::Work,
                root_held.run_id,
                root_held.claim_id,
            )
            .unwrap();
        let origin_root_gen = match &origin_root_view.named_root {
            crate::domain::NamedRootState::Bound { generation, .. } => *generation,
            other => panic!("expected bound root: {other:?}"),
        };
        let origin_control_policy =
            SqliteStore::load_active_control_policy(&store.connection).unwrap();
        store
            .record_unadmitted_execution_observation(
                &project_id,
                &root_session,
                &root_token,
                crate::storage::HostSessionAuthority::Work,
                &origin_exec_actor,
                crate::domain::ExecutionObserveInput {
                    idempotency_key: "origin-obs-root-v2".into(),
                    binding: origin_binding,
                    root_basis: crate::domain::ObservationRootBasis {
                        capture_run_cut: origin_root_view.read_cut.position,
                        latest_event: origin_root_view
                            .latest_event
                            .as_ref()
                            .map(|e| e.event.clone()),
                        state: origin_root_view.named_root,
                    },
                    observed_interval: crate::domain::ObservedInterval {
                        from: at(35),
                        through: at(35),
                    },
                    occurrence: crate::domain::ObservedOccurrence::SourceSighting {
                        source_basis: crate::domain::VerificationSourceBasis {
                            workspace_id: shared_ws.clone(),
                            identity: crate::domain::VerificationSourceIdentity::SourceId {
                                source_id: shared_source_id.clone(),
                            },
                            source_root_generation: Some(origin_root_gen),
                            source_root_state: Some(crate::domain::SourceRootState::Named),
                        },
                        observed_at: at(35),
                    },
                    causality: crate::domain::ObservationCausality::Unknown {},
                    policy_basis: crate::domain::ObservationPolicyBasis::AccountIfEligible {
                        project_policy_epoch: origin_control_policy.epoch,
                        policy: origin_control_policy.policy_id,
                        obligation_rule_set: origin_control_policy.obligation_rule_set,
                    },
                },
                at(35),
            )
            .unwrap();
        let root_ev = store
            .record_work_evidence(
                &crate::RecordWorkEvidenceRequest {
                    work_id: root_item.work_id,
                    run_id: root_held.run_id,
                    expected_work_revision: root_item.revision,
                    holder: root_session.clone(),
                    claim_id: root_held.claim_id,
                    claim_fence: root_held.fence,
                    summary: "Evidence root-v2".into(),
                    refs: Vec::new(),
                    actor: actor("runner-root-v2"),
                    idempotency_key: "ev-root-v2".into(),
                    recorded_at: at(36),
                },
                &DevelopmentNoopRedactor,
            )
            .unwrap();
        store
            .checkpoint_work(
                &crate::CheckpointWorkRequest {
                    work_id: root_item.work_id,
                    run_id: root_held.run_id,
                    expected_work_revision: root_item.revision,
                    holder: root_session,
                    claim_id: root_held.claim_id,
                    claim_fence: root_held.fence,
                    summary: "Root v2 clean completion summary".into(),
                    evidence: Some(vec![root_ev.clone()]),
                    actor: actor("runner-root-v2"),
                    idempotency_key: "cp-root-v2".into(),
                    checkpointed_at: at(37),
                },
                &DevelopmentNoopRedactor,
            )
            .unwrap();
        let _ = complete(
            &mut store,
            &root_item,
            &root_held,
            "runner-root-v2",
            &root_ev,
            "done-root-v2",
            38,
        )
        .unwrap();
        let root_seal_str: String = store
            .connection
            .query_row(
                "SELECT completion_seal_id FROM work_runs WHERE run_id=?1",
                [root_held.run_id.0.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        let root_seal = ObjectId::from_stored(root_seal_str).unwrap();
        let root_run = root_held.run_id;

        let root_feed_head: i64 = store
            .connection
            .query_row(
                "SELECT position FROM work_feed_heads WHERE feed_kind='root_work' AND feed_id=?1",
                [root.work_id.0.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        let req_run_head: i64 = store
            .connection
            .query_row(
                "SELECT position FROM work_feed_heads WHERE feed_kind='run_execution' AND feed_id=?1",
                [req_run.0.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        let root_run_head: i64 = store
            .connection
            .query_row(
                "SELECT position FROM work_feed_heads WHERE feed_kind='run_execution' AND feed_id=?1",
                [root_run.0.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        let root_completed_event_id: String = store
            .connection
            .query_row(
                "SELECT object_id FROM work_feed_entries
                 WHERE feed_kind='root_work' AND feed_id=?1 AND position=?2",
                rusqlite::params![root.work_id.0.to_string(), root_feed_head],
                |row| row.get(0),
            )
            .unwrap();
        let root_completed_event_id = ObjectId::from_stored(root_completed_event_id).unwrap();
        let cap_req = NativeEvidenceCaptureRequest {
            capture: ObjectId::mint(),
            origin: origin.clone(),
            profile: base_profile.clone(),
            roots: vec![root_completed_event_id],
            feeds: vec![
                NativeEvidenceFeed {
                    feed: crate::FeedId::RootWork(root.work_id),
                    through: root_feed_head,
                },
                NativeEvidenceFeed {
                    feed: crate::FeedId::RunExecution(req_run),
                    through: req_run_head,
                },
                NativeEvidenceFeed {
                    feed: crate::FeedId::RunExecution(root_run),
                    through: root_run_head,
                },
            ],
            maximum_pack_records: 64,
        };
        let cap = store
            .capture_native_evidence(
                &project_id,
                &SessionId("owner".into()),
                &actor("owner"),
                &cap_req,
                &DevelopmentNoopRedactor,
            )
            .unwrap();
        let mut packs = Vec::new();
        let mut cursor = Some(cap.cursor);
        while let Some(c) = cursor {
            let page = store
                .export_native_evidence_capture(&project_id, &c, 16, &base_profile)
                .unwrap();
            packs.extend(page.packs);
            cursor = page.next;
        }

        let mut peer = SqliteStore::open_in_memory().unwrap();
        // Import root's planning item into peer (as open) so peer_root shares root's exact
        // work_id and governing contract!
        let peer_profile = crate::task_sync::progress::ExportProfile {
            include_notes: false,
            ..base_profile.clone()
        };
        let exported_for_peer = store
            .export_task_sync_folder(&project_id, &base_profile)
            .unwrap();
        let mut peer_tree = exported_for_peer.tree;
        peer_tree.project.notes_included = false;
        peer_tree.tasks.retain(|t| t.id == root.work_id);
        peer_tree.tasks[0].lifecycle = crate::WorkLifecycle::Open;
        peer_tree.tasks[0].completion = None;
        peer_tree.tasks[0].notes.clear();
        let peer_empty = peer
            .export_task_sync_folder(&project_id, &peer_profile)
            .unwrap();
        peer.apply_task_sync_folder(
            TaskSyncFolderApply {
                project: &project_id,
                actor: &actor("peer-importer"),
                tree: &peer_tree,
                export_basis: &peer_empty.export_basis,
                profile: &peer_profile,
                complete: true,
                now: at(41),
            },
            "peer-import-root",
        )
        .unwrap();
        let peer_root = peer.get_work_item(root.work_id).unwrap();
        let peer_claim = peer
            .claim_work(
                &crate::ClaimWorkRequest {
                    work_id: peer_root.work_id,
                    expected_work_revision: peer_root.revision,
                    expected_run_id: None,
                    holder: SessionId("peer-exec".into()),
                    ttl_seconds: 300,
                    recovery_reason: None,
                    actor: actor("peer-exec"),
                    idempotency_key: "peer-claim-sib".into(),
                    claimed_at: at(42),
                },
                &DevelopmentNoopRedactor,
            )
            .unwrap();
        let peer_root = peer.get_work_item(root.work_id).unwrap();
        let peer_source_id = shared_source_id;
        let peer_ws = shared_ws;
        let peer_exec_session = SessionId("peer-exec".into());
        let peer_token = peer
            .resume_work_connection(&peer_exec_session, at(42))
            .unwrap();
        peer.bind_named_root(
            &project_id,
            &peer_exec_session,
            &peer_token,
            crate::storage::HostSessionAuthority::Work,
            peer_claim.claim_id,
            peer_claim.fence,
            &peer_ws,
            1,
            at(42),
            crate::domain::NamedRootBindingKind::Bound,
            None,
            &mut actor("peer-exec"),
            "peer-bind-sib",
            at(42),
        )
        .unwrap();
        let peer_run =
            crate::storage::work::query::load_work_run(&peer.connection, peer_claim.run_id)
                .unwrap();
        let peer_binding = crate::domain::ControlWorkBinding {
            work_id: peer_root.work_id,
            run_id: peer_claim.run_id,
            root_execution_id: peer_run.root_execution_id,
            work_revision: peer_root.revision,
            claim_id: peer_claim.claim_id,
            claim_fence: peer_claim.fence,
        };
        let mut peer_exec_actor = actor("peer-exec");
        peer_exec_actor.session_id = Some(peer_exec_session.clone());
        peer_exec_actor.run_id = Some(peer_claim.run_id.0.to_string());
        let current_root = peer
            .read_named_root(
                &project_id,
                &peer_exec_session,
                &peer_token,
                crate::storage::HostSessionAuthority::Work,
                peer_claim.run_id,
                peer_claim.claim_id,
            )
            .unwrap();
        let root_gen = match &current_root.named_root {
            crate::domain::NamedRootState::Bound { generation, .. } => *generation,
            other => panic!("expected bound root: {other:?}"),
        };
        let peer_control_policy =
            SqliteStore::load_active_control_policy(&peer.connection).unwrap();
        peer.record_unadmitted_execution_observation(
            &project_id,
            &peer_exec_session,
            &peer_token,
            crate::storage::HostSessionAuthority::Work,
            &peer_exec_actor,
            crate::domain::ExecutionObserveInput {
                idempotency_key: "peer-obs-sib".into(),
                binding: peer_binding.clone(),
                root_basis: crate::domain::ObservationRootBasis {
                    capture_run_cut: current_root.read_cut.position,
                    latest_event: current_root.latest_event.as_ref().map(|e| e.event.clone()),
                    state: current_root.named_root,
                },
                observed_interval: crate::domain::ObservedInterval {
                    from: at(43),
                    through: at(43),
                },
                occurrence: crate::domain::ObservedOccurrence::SourceSighting {
                    source_basis: crate::domain::VerificationSourceBasis {
                        workspace_id: peer_ws,
                        identity: crate::domain::VerificationSourceIdentity::SourceId {
                            source_id: peer_source_id,
                        },
                        source_root_generation: Some(root_gen),
                        source_root_state: Some(crate::domain::SourceRootState::Named),
                    },
                    observed_at: at(43),
                },
                causality: crate::domain::ObservationCausality::Unknown {},
                policy_basis: crate::domain::ObservationPolicyBasis::AccountIfEligible {
                    project_policy_epoch: peer_control_policy.epoch,
                    policy: peer_control_policy.policy_id,
                    obligation_rule_set: peer_control_policy.obligation_rule_set,
                },
            },
            at(43),
        )
        .unwrap();
        let admissions: Vec<ObjectId> = packs.iter().map(|_| ObjectId::mint()).collect();
        let batch: Vec<_> = packs.iter().zip(&admissions).collect();
        peer.retain_evidence_batch(&project_id, &batch).unwrap();
        assert!(peer.verify_all().unwrap().is_healthy());
        let use_req = AcceptanceUseRequest {
            decision: ObjectId::mint(),
            origin: origin.clone(),
            proof: HistoricalProof::NativeCompletion {
                seal: root_seal,
                governing_witness: None,
            },
            origin_cuts: cap.feed_cuts,
            binding: peer_binding,
            verification_decisions: Vec::new(),
        };
        let decision_id = peer
            .associate_imported_acceptance(
                &project_id,
                &peer_exec_session,
                &peer_exec_actor,
                &use_req,
                at(44),
            )
            .unwrap();
        let unverified = peer
            .imported_acceptance_summary(&decision_id, at(45))
            .unwrap();
        // Realistic fresh peer without withheld bodies retains the independent evidence
        // cleanly and passes store verification while failing closed on qualification.
        let fresh_health = peer.verify_all().unwrap();
        assert!(fresh_health.is_healthy(), "{fresh_health:?}");
        // Copy canonical withheld objects into peer's `objects` table to test verified structural binding.
        let withheld_rows: Vec<(String, String, Vec<u8>)> = peer
            .connection
            .prepare(
                "SELECT object_id FROM work_task_sync_evidence_feed_members
                 WHERE project_id=?1 AND withheld_reason IS NOT NULL",
            )
            .unwrap()
            .query_map([project_id.0.as_str()], |row| row.get::<_, String>(0))
            .unwrap()
            .map(|id| {
                let id = id.unwrap();
                let (kind, bytes): (String, Vec<u8>) = store
                    .connection
                    .query_row(
                        "SELECT object_kind, canonical_json FROM objects WHERE object_id=?1",
                        [id.as_str()],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .unwrap();
                (id, kind, bytes)
            })
            .collect();
        for (id, kind, bytes) in &withheld_rows {
            peer.connection
                .execute(
                    "INSERT OR IGNORE INTO objects (object_id, object_kind, canonical_json)
                     VALUES (?1, ?2, ?3)",
                    rusqlite::params![id, kind, bytes],
                )
                .unwrap();
        }
        // Without origin qualification in `work_task_sync_evidence_members`, even present
        // `objects` bytes must fail closed!
        let unqualified_decision_id = peer
            .associate_imported_acceptance(
                &project_id,
                &peer_exec_session,
                &peer_exec_actor,
                &AcceptanceUseRequest {
                    decision: ObjectId::mint(),
                    ..use_req.clone()
                },
                at(45),
            )
            .unwrap();
        let unqualified = peer
            .imported_acceptance_summary(&unqualified_decision_id, at(45))
            .unwrap();
        assert_eq!(
            unqualified.refusal,
            Some(AcceptanceUseRefusal::OriginContextUnavailable),
            "unqualified global objects bytes must still refuse fail-closed"
        );
        // Qualify those withheld objects under `(project_id, origin.origin_id)` to test
        // verified origin-scoped structural binding.
        let (pack_id, mut next_ord): (String, i64) = peer
            .connection
            .query_row(
                "SELECT p.pack_id, COALESCE(MAX(m.ordinal), -1) + 1
                 FROM work_task_sync_evidence_packs p
                 LEFT JOIN work_task_sync_evidence_members m ON m.pack_id = p.pack_id
                 WHERE p.project_id = ?1
                 GROUP BY p.pack_id
                 LIMIT 1",
                [project_id.0.as_str()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        for (id, kind, _) in &withheld_rows {
            peer.connection
                .execute(
                    "INSERT OR IGNORE INTO work_task_sync_evidence_members
                     (pack_id, ordinal, object_id, object_kind, origin_id)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    rusqlite::params![pack_id, next_ord, id, kind, origin.as_str()],
                )
                .unwrap();
            next_ord += 1;
        }
        let verified_use_req = AcceptanceUseRequest {
            decision: ObjectId::mint(),
            ..use_req
        };
        let verified_decision_id = peer
            .associate_imported_acceptance(
                &project_id,
                &peer_exec_session,
                &peer_exec_actor,
                &verified_use_req,
                at(46),
            )
            .unwrap();
        let verified = peer
            .imported_acceptance_summary(&verified_decision_id, at(47))
            .unwrap();
        // Tamper the verified optional sibling WorkEvent's root_id in `objects` (keeping
        // valid canonical JSON) to confirm walk_work_events_with_withheld checks feed root_id!
        let mut wrong_root_refusal = None;
        if !correct_required_child {
            let opt_event_id: String = peer
                .connection
                .query_row(
                    "SELECT object_id FROM work_task_sync_evidence_feed_members
                     WHERE project_id=?1 AND object_kind='work_event' AND withheld_reason IS NOT NULL
                     LIMIT 1",
                    [project_id.0.as_str()],
                    |row| row.get(0),
                )
                .unwrap();
            let raw: Vec<u8> = peer
                .connection
                .query_row(
                    "SELECT canonical_json FROM objects WHERE object_id=?1",
                    [opt_event_id.as_str()],
                    |row| row.get(0),
                )
                .unwrap();
            let mut tampered_event: crate::WorkEvent = serde_json::from_slice(&raw).unwrap();
            tampered_event.root_id = WorkId(uuid::Uuid::new_v4());
            let tampered_bytes = serde_json_canonicalizer::to_vec(&tampered_event).unwrap();
            peer.connection
                .execute(
                    "UPDATE objects SET canonical_json = ?2 WHERE object_id = ?1",
                    rusqlite::params![opt_event_id.as_str(), tampered_bytes],
                )
                .unwrap();
            let wrong_root_decision = peer
                .associate_imported_acceptance(
                    &project_id,
                    &peer_exec_session,
                    &peer_exec_actor,
                    &AcceptanceUseRequest {
                        decision: ObjectId::mint(),
                        ..verified_use_req
                    },
                    at(48),
                )
                .unwrap();
            wrong_root_refusal = peer
                .imported_acceptance_summary(&wrong_root_decision, at(49))
                .unwrap()
                .refusal;
        }
        (unverified, verified, wrong_root_refusal)
    };

    // 1. Only optional sibling withheld on RootWork(root):
    //    - Without verified canonical WorkEvent body: MUST refuse fail-closed (OriginContextUnavailable).
    //    - With verified canonical WorkEvent body proving optional sibling: root seal stays usable!
    //    - With a root_id mismatch in the verified body: MUST refuse fail-closed (OriginContextUnavailable).
    let (unverified_opt, verified_opt, wrong_root_refusal) = run_scenario(false);
    assert_eq!(
        unverified_opt.refusal,
        Some(AcceptanceUseRefusal::OriginContextUnavailable),
        "unverified withheld optional sibling scope must refuse fail-closed: {unverified_opt:?}"
    );
    assert!(
        verified_opt.currently_eligible,
        "verified withheld optional sibling completion must not break root's independent seal: {verified_opt:?}"
    );
    assert_eq!(
        wrong_root_refusal,
        Some(AcceptanceUseRefusal::OriginContextUnavailable),
        "root_id mismatch on withheld RootWork event must refuse fail-closed"
    );

    // 2. Required direct child has a withheld completion event on RootWork(root):
    //    root seal MUST refuse fail-closed both before and after canonical verification!
    let (unverified_req, verified_req, _) = run_scenario(true);
    assert_eq!(
        unverified_req.refusal,
        Some(AcceptanceUseRefusal::OriginContextUnavailable),
        "unverified withheld required direct child completion must refuse root's seal: {unverified_req:?}"
    );
    assert_eq!(
        verified_req.refusal,
        Some(AcceptanceUseRefusal::OriginContextUnavailable),
        "verified withheld required direct child completion must still refuse root's seal: {verified_req:?}"
    );
}

#[test]
fn disclosure_validate_and_closure_probe_run_completion_episodes_once_per_work_id() {
    use crate::WorkGraphSnapshotEvent;
    use crate::storage::work::test_support::{claim, complete, root_request};
    use crate::task_sync::evidence::{RecordEnvelope, RecordKind};
    use std::collections::BTreeMap;

    let mut origin = SqliteStore::open_in_memory().unwrap();
    let project_id = project();
    let item = origin
        .create_work(
            &root_request(&project_id.0, "Multi-marker disclosure scaling", 1),
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    let held = claim(&mut origin, &item, "runner", "scale-claim-1", 2, 300);
    let ev = origin
        .record_work_evidence(
            &crate::RecordWorkEvidenceRequest {
                work_id: item.work_id,
                run_id: held.run_id,
                expected_work_revision: item.revision,
                holder: SessionId("runner".into()),
                claim_id: held.claim_id,
                claim_fence: held.fence,
                summary: "Clean evidence without refs".into(),
                refs: Vec::new(),
                actor: actor("runner"),
                idempotency_key: "scale-ev-1".into(),
                recorded_at: at(2),
            },
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    origin
        .checkpoint_work(
            &crate::CheckpointWorkRequest {
                work_id: item.work_id,
                run_id: held.run_id,
                expected_work_revision: item.revision,
                holder: SessionId("runner".into()),
                claim_id: held.claim_id,
                claim_fence: held.fence,
                summary: "Current clean text".into(),
                evidence: Some(vec![ev.clone()]),
                actor: actor("runner"),
                idempotency_key: "scale-cp-1".into(),
                checkpointed_at: at(3),
            },
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    complete(&mut origin, &item, &held, "runner", &ev, "scale-done-1", 3).unwrap();

    let mut snap = origin
        .save_work_graph_snapshot(
            &project_id,
            &actor("saver"),
            None,
            crate::WorkGraphSnapshotDestinationKind::File,
            at(4),
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    let crate::WorkGraphSnapshotRecordPayload::Native { history } =
        &mut snap.document.body.records[0].payload
    else {
        panic!("expected native record");
    };
    // Add 5 distinct non-superseded shared_completion_text markers to the restored layer
    // (mix of tagged and untagged markers) so every marker runs through the full check path.
    for i in 0..5u8 {
        history.events.push(WorkGraphSnapshotEvent {
            kind: "shared_completion_text".into(),
            work_revision: item.revision,
            occurred_at: at(100 + i64::from(i)),
            actor: actor("runner"),
            reason: Some(format!("Distinct clean marker {i}")),
            lifecycle: None,
            related_work_id: None,
            related_work_revision: None,
            completion_episode: if i % 2 == 0 {
                Some(usize::from(i) + 1)
            } else {
                None
            },
            completion_checkpoint: false,
        });
    }
    snap.document.manifest.body_sha256 = crate::CanonicalObject::freeze(&snap.document.body)
        .unwrap()
        .key()
        .clone();

    // Load into peer1, record one late note so peer1 produces a second layer, then save so
    // peer2 has 2 restored layers for the same WorkId!
    let mut peer1 = SqliteStore::open_in_memory().unwrap();
    peer1
        .load_work_graph_snapshot(
            &project_id,
            &actor("loader-1"),
            &serde_json::to_vec(&snap.document).unwrap(),
            false,
            at(10),
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    let p1_item = peer1.get_work_item(item.work_id).unwrap();
    let mut late_actor = actor("observer");
    late_actor
        .provenance_chain
        .push(crate::domain::ProvenanceLink {
            relation: crate::domain::ProvenanceRelation::DerivedFrom,
            source: crate::domain::POST_COMPLETION_EVIDENCE_PROVENANCE_SOURCE.into(),
            reference: Some(crate::domain::POST_COMPLETION_EVIDENCE_PROVENANCE_REFERENCE.into()),
        });
    peer1
        .record_restored_work_evidence(
            &crate::domain::RecordRestoredWorkEvidenceRequest {
                work_id: item.work_id,
                expected_work_revision: p1_item.revision,
                holder: SessionId("observer".into()),
                input: crate::domain::RestoredWorkEvidenceInput::Note {
                    status: false,
                    summary: "Late observation creating second restored layer".into(),
                    refs: Vec::new(),
                },
                actor: late_actor,
                idempotency_key: "scale-late-note".into(),
                recorded_at: at(10),
            },
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    let snap2 = peer1
        .save_work_graph_snapshot(
            &project_id,
            &actor("saver-2"),
            None,
            crate::WorkGraphSnapshotDestinationKind::File,
            at(11),
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    let peer2_home = crate::test_support::temp_home().unwrap();
    let peer2_db = crate::project_database_path(peer2_home.path(), &project_id);
    std::fs::create_dir_all(peer2_db.parent().unwrap()).unwrap();
    let mut peer2 = SqliteStore::open(&peer2_db).unwrap();
    peer2
        .load_work_graph_snapshot(
            &project_id,
            &actor("loader-2"),
            &serde_json::to_vec(&snap2.document).unwrap(),
            false,
            at(12),
            &DevelopmentNoopRedactor,
        )
        .unwrap();

    let origin_id = ObjectId::mint();
    let restored_rows =
        crate::storage::graph_snapshot::restored_records_on(&peer2.connection, item.work_id)
            .unwrap();
    assert_eq!(restored_rows.len(), 2);
    let envelopes: Vec<RecordEnvelope> = restored_rows
        .iter()
        .map(|(record_id, _, _)| {
            let bytes: Vec<u8> = peer2
                .connection
                .query_row(
                    "SELECT canonical_json FROM objects WHERE object_id=?1",
                    [record_id.as_str()],
                    |row| row.get(0),
                )
                .unwrap();
            RecordEnvelope::from_canonical(
                origin_id.clone(),
                record_id.clone(),
                RecordKind::WorkRestoredRecord.as_str(),
                bytes,
            )
            .unwrap()
        })
        .collect();

    let export_profile = crate::task_sync::progress::ExportProfile {
        include_notes: true,
        origin_machine: Some("host-a".into()),
    };

    // 1. disclosure::validate across 2 restored layers + 5 shared_completion_text markers
    //    must invoke completion_episodes EXACTLY ONCE for this WorkId!
    SqliteStore::reset_completion_episodes_calls();
    super::super::disclosure::validate(
        &peer2.connection,
        &export_profile,
        envelopes.iter(),
        &BTreeMap::new(),
    )
    .unwrap();
    assert_eq!(
        SqliteStore::completion_episodes_calls(),
        1,
        "disclosure::validate must compute completion_episodes once per WorkId across all layers and markers"
    );

    // 2. closure_contains_superseded_completion across BOTH restored layers sharing one
    //    ClosureProbeState must also invoke completion_episodes EXACTLY ONCE for this WorkId!
    SqliteStore::reset_completion_episodes_calls();
    let mut probe_state = super::super::disclosure::ClosureProbeState::default();
    for (record_id, _, _) in &restored_rows {
        let hit = super::super::disclosure::closure_contains_superseded_completion(
            &peer2.connection,
            &origin_id,
            record_id,
            &mut probe_state,
        )
        .unwrap();
        assert!(!hit);
    }
    assert_eq!(
        SqliteStore::completion_episodes_calls(),
        1,
        "ClosureProbeState must compute completion_episodes once per WorkId across all probed layers and markers"
    );

    // 3. Full capture_native_evidence must share one supersession cache across BOTH
    //    context::feeds probing AND final disclosure::validate (1 call total, no reset!).
    let p2_item = peer2.get_work_item(item.work_id).unwrap();
    let mut p2_late_actor = actor("observer-2");
    p2_late_actor
        .provenance_chain
        .push(crate::domain::ProvenanceLink {
            relation: crate::domain::ProvenanceRelation::DerivedFrom,
            source: crate::domain::POST_COMPLETION_EVIDENCE_PROVENANCE_SOURCE.into(),
            reference: Some(crate::domain::POST_COMPLETION_EVIDENCE_PROVENANCE_REFERENCE.into()),
        });
    peer2
        .record_restored_work_evidence(
            &crate::domain::RecordRestoredWorkEvidenceRequest {
                work_id: item.work_id,
                expected_work_revision: p2_item.revision,
                holder: SessionId("observer-2".into()),
                input: crate::domain::RestoredWorkEvidenceInput::Note {
                    status: false,
                    summary: "Clean late observation for full capture".into(),
                    refs: Vec::new(),
                },
                actor: p2_late_actor,
                idempotency_key: "scale-late-note-2".into(),
                recorded_at: at(13),
            },
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    let capture_origin = peer2
        .enroll_task_sync_origin(
            &project_id,
            &actor("capturer"),
            &EnrollRequest {
                operation: uuid::Uuid::new_v4(),
                predecessor: None,
            },
            at(14),
        )
        .unwrap()
        .origin_id;
    let (through, seed_raw): (i64, String) = peer2
        .connection
        .query_row(
            "SELECT position, object_id FROM work_feed_entries
             WHERE feed_kind='project' AND feed_id=?1
             ORDER BY position DESC LIMIT 1",
            [project_id.0.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    let seed_id = ObjectId::from_stored(seed_raw).unwrap();
    let capture_req = NativeEvidenceCaptureRequest {
        capture: ObjectId::mint(),
        origin: capture_origin,
        profile: export_profile,
        roots: vec![seed_id],
        feeds: vec![NativeEvidenceFeed {
            feed: FeedId::Project(project_id.clone()),
            through,
        }],
        maximum_pack_records: 128,
    };
    SqliteStore::reset_completion_episodes_calls();
    peer2
        .capture_native_evidence(
            &project_id,
            &SessionId("capturer".into()),
            &actor("capturer"),
            &capture_req,
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    assert_eq!(
        SqliteStore::completion_episodes_calls(),
        1,
        "full capture_native_evidence must compute completion_episodes once per WorkId across feed probing and final disclosure"
    );
}

#[test]
fn withheld_rows_across_feeds_cannot_disagree_while_canonical_body_is_absent() {
    use crate::task_sync::evidence::witnesses::{
        FeedMember, FeedMemberWithheldReason, OriginFeed, OriginFeedSegment,
    };
    use crate::task_sync::evidence::{EvidencePack, RecordEnvelope, RecordKind};

    let origin_home = crate::test_support::temp_home().unwrap();
    let project_id = project();
    let origin_db = crate::project_database_path(origin_home.path(), &project_id);
    std::fs::create_dir_all(origin_db.parent().unwrap()).unwrap();
    let mut origin_store = SqliteStore::open(&origin_db).unwrap();
    let origin = origin_store
        .enroll_task_sync_origin(
            &project_id,
            &actor("origin"),
            &EnrollRequest {
                operation: uuid::Uuid::new_v4(),
                predecessor: None,
            },
            at(1),
        )
        .unwrap()
        .origin_id;
    let (origin_kind, origin_bytes): (String, Vec<u8>) = origin_store
        .connection
        .query_row(
            "SELECT object_kind, canonical_json FROM objects WHERE object_id=?1",
            [origin.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    let origin_env =
        RecordEnvelope::from_canonical(origin.clone(), origin.clone(), &origin_kind, origin_bytes)
            .unwrap();

    let absent_id = ObjectId::mint();
    let work_a = crate::WorkId::new();
    let work_b = crate::WorkId::new();

    // Feed 1 (Project): withheld WorkEvent for absent_id with work_a.
    let seg_project = OriginFeedSegment {
        source: OriginFeed {
            origin: origin.clone(),
            project_id: project_id.clone(),
            feed: FeedId::Project(project_id.clone()),
        },
        from_exclusive: 0,
        through: 1,
        predecessor: None,
        anchor: None,
        entries: vec![FeedMember {
            position: 1,
            object_kind: RecordKind::WorkEvent.as_str().into(),
            object_id: absent_id.clone(),
            withheld_reason: Some(FeedMemberWithheldReason::SupersededCompletionText),
            withheld_work_id: Some(work_a),
            withheld_parent_id: None,
            withheld_child_requirement: Some(crate::ChildRequirement::Required),
        }],
    };
    let seg_project_env = RecordEnvelope::from_canonical(
        origin.clone(),
        ObjectId::mint(),
        RecordKind::OriginFeedSegment.as_str(),
        serde_json_canonicalizer::to_vec(&seg_project).unwrap(),
    )
    .unwrap();

    let mut peer = SqliteStore::open_in_memory().unwrap();
    let pack1 = EvidencePack::prepare(
        ObjectId::mint(),
        project_id.clone(),
        origin.clone(),
        vec![origin_env, seg_project_env],
    )
    .unwrap();
    peer.retain_evidence_batch(&project_id, &[(&pack1, &ObjectId::mint())])
        .unwrap();
    assert!(peer.verify_all().unwrap().is_healthy());

    // Feed 2a (RootWork): same absent_id, different withheld_work_id (work_b) -> REFUSED!
    let seg_root_bad_work = OriginFeedSegment {
        source: OriginFeed {
            origin: origin.clone(),
            project_id: project_id.clone(),
            feed: FeedId::RootWork(work_b),
        },
        from_exclusive: 0,
        through: 1,
        predecessor: None,
        anchor: None,
        entries: vec![FeedMember {
            position: 1,
            object_kind: RecordKind::WorkEvent.as_str().into(),
            object_id: absent_id.clone(),
            withheld_reason: Some(FeedMemberWithheldReason::SupersededCompletionText),
            withheld_work_id: Some(work_b),
            withheld_parent_id: None,
            withheld_child_requirement: Some(crate::ChildRequirement::Required),
        }],
    };
    let bad_work_pack = EvidencePack::prepare(
        ObjectId::mint(),
        project_id.clone(),
        origin.clone(),
        vec![
            RecordEnvelope::from_canonical(
                origin.clone(),
                ObjectId::mint(),
                RecordKind::OriginFeedSegment.as_str(),
                serde_json_canonicalizer::to_vec(&seg_root_bad_work).unwrap(),
            )
            .unwrap(),
        ],
    )
    .unwrap();
    assert!(
        peer.retain_evidence_batch(&project_id, &[(&bad_work_pack, &ObjectId::mint())])
            .is_err(),
        "cross-feed withheld segment with conflicting work_id must be refused even when body is absent"
    );

    // Feed 2b (RootWork): same absent_id, different object_kind (work_checkpoint) -> REFUSED!
    let seg_root_bad_kind = OriginFeedSegment {
        source: OriginFeed {
            origin: origin.clone(),
            project_id: project_id.clone(),
            feed: FeedId::RootWork(work_a),
        },
        from_exclusive: 0,
        through: 1,
        predecessor: None,
        anchor: None,
        entries: vec![FeedMember {
            position: 1,
            object_kind: RecordKind::WorkCheckpoint.as_str().into(),
            object_id: absent_id.clone(),
            withheld_reason: Some(FeedMemberWithheldReason::SupersededCompletionText),
            withheld_work_id: None,
            withheld_parent_id: None,
            withheld_child_requirement: None,
        }],
    };
    let bad_kind_pack = EvidencePack::prepare(
        ObjectId::mint(),
        project_id.clone(),
        origin.clone(),
        vec![
            RecordEnvelope::from_canonical(
                origin.clone(),
                ObjectId::mint(),
                RecordKind::OriginFeedSegment.as_str(),
                serde_json_canonicalizer::to_vec(&seg_root_bad_kind).unwrap(),
            )
            .unwrap(),
        ],
    )
    .unwrap();
    assert!(
        peer.retain_evidence_batch(&project_id, &[(&bad_kind_pack, &ObjectId::mint())])
            .is_err(),
        "cross-feed withheld segment with conflicting object_kind must be refused even when body is absent"
    );
    assert!(peer.verify_all().unwrap().is_healthy());

    // Doctor verify_counts check: directly inserting a conflicting withheld row for absent_id
    // (with NO canonical row in objects) must fail verify_all()!
    let seg_id: String = peer
        .connection
        .query_row(
            "SELECT segment_id FROM work_task_sync_evidence_feed_members LIMIT 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    peer.connection
        .execute(
            "INSERT INTO work_task_sync_evidence_feed_members
                (project_id, origin_id, feed, position, object_kind, object_id, segment_id, work_id, run_id, withheld_reason, withheld_parent_id, withheld_child_requirement)
             VALUES (?1, ?2, ?3, 1, 'work_event', ?4, ?5, ?6, NULL, 'superseded_completion_text', NULL, 'required')",
            rusqlite::params![
                project_id.0,
                origin.as_str(),
                serde_json::to_string(&FeedId::RootWork(work_b)).unwrap(),
                absent_id.as_str(),
                seg_id,
                work_b.0.to_string(),
            ],
        )
        .unwrap();
    assert!(
        !peer.verify_all().unwrap().is_healthy(),
        "verify_counts must detect conflicting withheld feed members for the same absent object_id"
    );
}

#[test]
fn supersession_lookup_scales_linearly_for_many_episodes_and_markers() {
    use crate::WorkGraphSnapshotEvent;
    use crate::storage::work::test_support::root_request;
    use crate::task_sync::evidence::{RecordEnvelope, RecordKind};
    use std::collections::BTreeMap;

    let mut origin = SqliteStore::open_in_memory().unwrap();
    let project_id = project();
    let item = origin
        .create_work(
            &root_request(&project_id.0, "Keyed supersession scaling", 1),
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    let mut snap = origin
        .save_work_graph_snapshot(
            &project_id,
            &actor("saver"),
            None,
            crate::WorkGraphSnapshotDestinationKind::Stdout,
            at(2),
            &DevelopmentNoopRedactor,
        )
        .unwrap();

    let episode_count = 120usize;
    let marker_actor = actor("scale-marker");
    if let crate::WorkGraphSnapshotRecordPayload::Native { history } =
        &mut snap.document.body.records[0].payload
    {
        for i in 0..episode_count {
            for suffix in ["orig", "current"] {
                history.events.push(WorkGraphSnapshotEvent {
                    kind: "shared_completion_text".into(),
                    work_revision: 1,
                    occurred_at: at(10),
                    actor: marker_actor.clone(),
                    reason: Some(format!("ep-{i}-{suffix}")),
                    lifecycle: None,
                    related_work_id: None,
                    related_work_revision: None,
                    completion_episode: Some(i),
                    completion_checkpoint: false,
                });
            }
        }
    }
    snap.document.manifest.body_sha256 = crate::CanonicalObject::freeze(&snap.document.body)
        .unwrap()
        .key()
        .clone();
    let bytes = serde_json::to_vec(&snap.document).unwrap();

    let mut store = SqliteStore::open_in_memory().unwrap();
    store
        .load_work_graph_snapshot(
            &project_id,
            &actor("loader"),
            &bytes,
            false,
            at(3),
            &DevelopmentNoopRedactor,
        )
        .unwrap();

    // Build a clean RestoredRecord carrying N current tagged markers (none superseded)
    // and validate it under disclosure: keyed lookup must do exactly 1 lookup per marker.
    let mut clean_record =
        crate::storage::graph_snapshot::restored_records_on(&store.connection, item.work_id)
            .unwrap()
            .pop()
            .unwrap()
            .2;
    clean_record.history.events = (0..episode_count)
        .map(|i| WorkGraphSnapshotEvent {
            kind: "shared_completion_text".into(),
            work_revision: 1,
            occurred_at: at(10),
            actor: marker_actor.clone(),
            reason: Some(format!("ep-{i}-current")),
            lifecycle: None,
            related_work_id: None,
            related_work_revision: None,
            completion_episode: Some(i),
            completion_checkpoint: false,
        })
        .collect();
    let clean_bytes = serde_json_canonicalizer::to_vec(&clean_record).unwrap();
    let env = RecordEnvelope::from_canonical(
        ObjectId::mint(),
        ObjectId::mint(),
        RecordKind::WorkRestoredRecord.as_str(),
        clean_bytes,
    )
    .unwrap();
    let profile = crate::task_sync::progress::ExportProfile {
        include_notes: true,
        origin_machine: Some("host-a".into()),
    };

    crate::storage::work::task_sync::shared::COMPLETION_EPISODES_CALLS.with(|c| c.set(0));
    crate::storage::work::task_sync::shared::SUPERSESSION_LOOKUP_WORK.with(|c| c.set(0));
    super::super::disclosure::validate(
        &store.connection,
        &profile,
        std::iter::once(&env),
        &BTreeMap::new(),
    )
    .unwrap();
    let episode_calls = crate::storage::work::task_sync::shared::COMPLETION_EPISODES_CALLS
        .with(std::cell::Cell::get);
    let lookup_work = crate::storage::work::task_sync::shared::SUPERSESSION_LOOKUP_WORK
        .with(std::cell::Cell::get);
    assert_eq!(episode_calls, 1);
    assert_eq!(lookup_work, episode_count);
}

#[test]
fn batch_corrected_native_capture_and_export_decode_shared_planning_record_once() {
    use crate::storage::work::test_support::{claim, complete, root_request};
    use crate::task_sync::progress::ExportProfile;

    let home = crate::test_support::temp_home().unwrap();
    let project_id = project();
    let db = crate::project_database_path(home.path(), &project_id);
    std::fs::create_dir_all(db.parent().unwrap()).unwrap();
    let mut store = SqliteStore::open(&db).unwrap();
    let origin = store
        .enroll_task_sync_origin(
            &project_id,
            &actor("origin"),
            &EnrollRequest {
                operation: uuid::Uuid::new_v4(),
                predecessor: None,
            },
            at(1),
        )
        .unwrap()
        .origin_id;
    let profile = ExportProfile {
        include_notes: true,
        origin_machine: Some("host-a".into()),
    };

    let task_count = 10usize;
    let mut work_ids = Vec::with_capacity(task_count);
    let mut roots = Vec::with_capacity(task_count);
    for i in 0..task_count {
        let item = store
            .create_work(
                &root_request(&project_id.0, &format!("Batch capture task {i}"), 1),
                &DevelopmentNoopRedactor,
            )
            .unwrap();
        let held = claim(
            &mut store,
            &item,
            "runner-1",
            &format!("bc-claim-{i}"),
            2,
            300,
        );
        let ev = store
            .record_work_evidence(
                &crate::RecordWorkEvidenceRequest {
                    work_id: item.work_id,
                    run_id: held.run_id,
                    expected_work_revision: item.revision,
                    holder: SessionId("runner-1".into()),
                    claim_id: held.claim_id,
                    claim_fence: held.fence,
                    summary: format!("Independent native finding {i}"),
                    refs: Vec::new(),
                    actor: actor("runner-1"),
                    idempotency_key: format!("bc-ev-{i}"),
                    recorded_at: at(2),
                },
                &DevelopmentNoopRedactor,
            )
            .unwrap();
        store
            .checkpoint_work(
                &crate::CheckpointWorkRequest {
                    work_id: item.work_id,
                    run_id: held.run_id,
                    expected_work_revision: item.revision,
                    holder: SessionId("runner-1".into()),
                    claim_id: held.claim_id,
                    claim_fence: held.fence,
                    summary: format!("Original prose {i}"),
                    evidence: Some(vec![ev.clone()]),
                    actor: actor("runner-1"),
                    idempotency_key: format!("bc-cp-{i}"),
                    checkpointed_at: at(3),
                },
                &DevelopmentNoopRedactor,
            )
            .unwrap();
        complete(
            &mut store,
            &item,
            &held,
            "runner-1",
            &ev,
            &format!("bc-done-{i}"),
            4,
        )
        .unwrap();
        work_ids.push(item.work_id);
        roots.push(ev);
    }

    // Apply ONE admitted batch planning record correcting all 10 completions.
    let base = store
        .export_task_sync_folder(&project_id, &profile)
        .unwrap();
    let mut corrected = base.tree.clone();
    for (idx, task) in corrected.tasks.iter_mut().enumerate() {
        task.completion.as_mut().unwrap().summary = format!("Corrected prose {idx}");
    }
    store
        .apply_task_sync_folder(
            crate::storage::TaskSyncFolderApply {
                project: &project_id,
                actor: &actor("importer"),
                tree: &corrected,
                export_basis: &base.export_basis,
                profile: &profile,
                complete: true,
                now: at(5),
            },
            "bc-batch-correct",
        )
        .unwrap();

    let feeds: Vec<NativeEvidenceFeed> = work_ids
        .iter()
        .map(|&work_id| {
            let through: i64 = store
                .connection
                .query_row(
                    "SELECT MAX(position) FROM work_feed_entries
                     WHERE feed_kind='root_work' AND feed_id=?1",
                    [work_id.0.to_string()],
                    |row| row.get(0),
                )
                .unwrap();
            NativeEvidenceFeed {
                feed: FeedId::RootWork(work_id),
                through,
            }
        })
        .collect();
    let req = NativeEvidenceCaptureRequest {
        capture: ObjectId::mint(),
        origin,
        profile,
        roots,
        feeds,
        maximum_pack_records: 256,
    };

    // 1. First capture_native_evidence must decode the batch planning record at most once.
    crate::storage::work::task_sync::origin::PLANNING_DECODES.with(|c| c.set(0));
    let first = store
        .capture_native_evidence(
            &project_id,
            &SessionId("capturer".into()),
            &actor("capturer"),
            &req,
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    let decodes_first =
        crate::storage::work::task_sync::origin::PLANNING_DECODES.with(std::cell::Cell::get);
    assert!(
        decodes_first <= 2,
        "capture_native_evidence decoded the shared batch planning record {decodes_first} times across {task_count} tasks (expected <= 2)"
    );

    // 2. Retry capture_native_evidence must also decode the batch planning record at most once.
    crate::storage::work::task_sync::origin::PLANNING_DECODES.with(|c| c.set(0));
    let retry = store
        .capture_native_evidence(
            &project_id,
            &SessionId("capturer".into()),
            &actor("capturer"),
            &req,
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    assert!(retry.replayed);
    let decodes_retry =
        crate::storage::work::task_sync::origin::PLANNING_DECODES.with(std::cell::Cell::get);
    assert!(
        decodes_retry <= 2,
        "retry capture_native_evidence decoded the shared batch planning record {decodes_retry} times across {task_count} tasks (expected <= 2)"
    );

    // 3. export_native_evidence_capture must also decode the batch planning record at most once.
    crate::storage::work::task_sync::origin::PLANNING_DECODES.with(|c| c.set(0));
    let exported = store
        .export_native_evidence_capture(&project_id, &first.cursor, 256, &req.profile)
        .unwrap();
    assert!(exported.next.is_none());
    let decodes_export =
        crate::storage::work::task_sync::origin::PLANNING_DECODES.with(std::cell::Cell::get);
    assert!(
        decodes_export <= 2,
        "export_native_evidence_capture decoded the shared batch planning record {decodes_export} times across {task_count} tasks (expected <= 2)"
    );
}

#[test]
fn unrelated_planning_history_does_not_inflate_single_task_completion_or_capture_decodes() {
    use crate::storage::work::test_support::{claim, complete, root_request};
    use crate::task_sync::progress::ExportProfile;

    let home = crate::test_support::temp_home().unwrap();
    let project_id = project();
    let db = crate::project_database_path(home.path(), &project_id);
    std::fs::create_dir_all(db.parent().unwrap()).unwrap();
    let mut store = SqliteStore::open(&db).unwrap();
    let origin = store
        .enroll_task_sync_origin(
            &project_id,
            &actor("origin"),
            &EnrollRequest {
                operation: uuid::Uuid::new_v4(),
                predecessor: None,
            },
            at(1),
        )
        .unwrap()
        .origin_id;
    let profile = ExportProfile {
        include_notes: true,
        origin_machine: Some("host-a".into()),
    };

    // Create and complete ONE target task, then apply ONE planning correction to it.
    let target = store
        .create_work(
            &root_request(&project_id.0, "Target completed task", 1),
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    let held = claim(&mut store, &target, "runner-1", "u-claim-t", 2, 300);
    let target_ev = store
        .record_work_evidence(
            &crate::RecordWorkEvidenceRequest {
                work_id: target.work_id,
                run_id: held.run_id,
                expected_work_revision: target.revision,
                holder: SessionId("runner-1".into()),
                claim_id: held.claim_id,
                claim_fence: held.fence,
                summary: "Target independent finding".into(),
                refs: Vec::new(),
                actor: actor("runner-1"),
                idempotency_key: "u-ev-t".into(),
                recorded_at: at(2),
            },
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    store
        .checkpoint_work(
            &crate::CheckpointWorkRequest {
                work_id: target.work_id,
                run_id: held.run_id,
                expected_work_revision: target.revision,
                holder: SessionId("runner-1".into()),
                claim_id: held.claim_id,
                claim_fence: held.fence,
                summary: "Target original completion prose".into(),
                evidence: Some(vec![target_ev.clone()]),
                actor: actor("runner-1"),
                idempotency_key: "u-cp-t".into(),
                checkpointed_at: at(3),
            },
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    complete(
        &mut store, &target, &held, "runner-1", &target_ev, "u-done-t", 4,
    )
    .unwrap();
    let base = store
        .export_task_sync_folder(&project_id, &profile)
        .unwrap();
    let mut corrected_target = base.tree.clone();
    corrected_target
        .tasks
        .iter_mut()
        .find(|t| t.id == target.work_id)
        .unwrap()
        .completion
        .as_mut()
        .unwrap()
        .summary = "Target sanitized completion prose".into();
    store
        .apply_task_sync_folder(
            crate::storage::TaskSyncFolderApply {
                project: &project_id,
                actor: &actor("importer"),
                tree: &corrected_target,
                export_basis: &base.export_basis,
                profile: &profile,
                complete: true,
                now: at(5),
            },
            "u-correct-target",
        )
        .unwrap();

    // Helper measuring SQLite work (VM steps & fullscan steps) on the EXACT
    // production `COMPLETION_PLANNING_MEMBERS_UNBOUNDED_SQL` query for the target task.
    let measure_sqlite_work = |store: &SqliteStore| -> (i32, i32) {
        let mut stmt = store
            .connection
            .prepare(
                crate::storage::work::task_sync::shared::COMPLETION_PLANNING_MEMBERS_UNBOUNDED_SQL,
            )
            .unwrap();
        let count = stmt
            .query_map(
                rusqlite::params![project_id.0.as_str(), target.work_id.0.to_string(), 1i64],
                |row| row.get::<_, i64>(0),
            )
            .unwrap()
            .count();
        assert_eq!(count, 1);
        (
            stmt.get_status(rusqlite::StatementStatus::VmStep),
            stmt.get_status(rusqlite::StatementStatus::FullscanStep),
        )
    };

    let (vm_before_unrelated, fullscan_before) = measure_sqlite_work(&store);
    assert_eq!(fullscan_before, 0);

    // Now grow unrelated project planning history independently (20 separate
    // admitted planning records on unrelated tasks).
    let unrelated_count = 20usize;
    for i in 0..unrelated_count {
        let other = store
            .create_work(
                &root_request(&project_id.0, &format!("Unrelated task {i}"), 1),
                &DevelopmentNoopRedactor,
            )
            .unwrap();
        let snap = store
            .export_task_sync_folder(&project_id, &profile)
            .unwrap();
        let mut edited = snap.tree.clone();
        edited
            .tasks
            .iter_mut()
            .find(|t| t.id == other.work_id)
            .unwrap()
            .title = format!("Unrelated task {i} updated");
        store
            .apply_task_sync_folder(
                crate::storage::TaskSyncFolderApply {
                    project: &project_id,
                    actor: &actor("importer"),
                    tree: &edited,
                    export_basis: &snap.export_basis,
                    profile: &profile,
                    complete: true,
                    now: at(10 + i64::try_from(i).unwrap()),
                },
                &format!("u-unrelated-{i}"),
            )
            .unwrap();
    }

    let (vm_after_unrelated, fullscan_after) = measure_sqlite_work(&store);
    assert_eq!(
        fullscan_after, 0,
        "target planning membership lookup must perform zero fullscan steps"
    );
    assert!(
        vm_after_unrelated <= vm_before_unrelated + 8,
        "SQLite VM steps grew from {vm_before_unrelated} to {vm_after_unrelated} after adding {unrelated_count} unrelated planning records"
    );

    // 1. Single-task completion_episodes / disclosure read must decode ONLY the
    //    target task's 1 planning record (independent of the 15 unrelated ones).
    crate::storage::work::task_sync::origin::PLANNING_DECODES.with(|c| c.set(0));
    let info = crate::storage::work::task_sync::shared::work_disclosure_supersession(
        &store.connection,
        target.work_id,
    )
    .unwrap();
    assert!(!info.native_records.is_empty());
    let decodes_single =
        crate::storage::work::task_sync::origin::PLANNING_DECODES.with(std::cell::Cell::get);
    assert_eq!(
        decodes_single, 1,
        "single-task disclosure decoded {decodes_single} planning records across {unrelated_count} unrelated planning records (expected 1)"
    );

    // 2. Single-task native evidence capture and export must ALSO decode ONLY
    //    the target task's 1 planning record.
    let through: i64 = store
        .connection
        .query_row(
            "SELECT MAX(position) FROM work_feed_entries
             WHERE feed_kind='root_work' AND feed_id=?1",
            [target.work_id.0.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    let req = NativeEvidenceCaptureRequest {
        capture: ObjectId::mint(),
        origin,
        profile,
        roots: vec![target_ev],
        feeds: vec![NativeEvidenceFeed {
            feed: FeedId::RootWork(target.work_id),
            through,
        }],
        maximum_pack_records: 64,
    };
    crate::storage::work::task_sync::origin::PLANNING_DECODES.with(|c| c.set(0));
    let captured = store
        .capture_native_evidence(
            &project_id,
            &SessionId("capturer".into()),
            &actor("capturer"),
            &req,
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    let decodes_capture =
        crate::storage::work::task_sync::origin::PLANNING_DECODES.with(std::cell::Cell::get);
    assert_eq!(
        decodes_capture, 1,
        "single-task capture decoded {decodes_capture} planning records across {unrelated_count} unrelated planning records (expected 1)"
    );

    crate::storage::work::task_sync::origin::PLANNING_DECODES.with(|c| c.set(0));
    let page = store
        .export_native_evidence_capture(&project_id, &captured.cursor, 64, &req.profile)
        .unwrap();
    assert!(page.next.is_none());
    let decodes_export =
        crate::storage::work::task_sync::origin::PLANNING_DECODES.with(std::cell::Cell::get);
    assert_eq!(
        decodes_export, 1,
        "single-task export decoded {decodes_export} planning records across {unrelated_count} unrelated planning records (expected 1)"
    );

    // 3. Reopen `target` so its completed window becomes a CLOSED [start, reopen)
    //    range, then add 15 SAME-TASK planning edits after the reopen. Both
    //    COMPLETION_PLANNING_MEMBERS_BOUNDED_SQL VM steps and PLANNING_DECODES
    //    must stay constant (SQLite uses the finite upper bound `< ?4` in its PK
    //    range seek and never touches or decodes post-reopen same-task edits).
    let cur_target = store.get_work_item(target.work_id).unwrap();
    store
        .reopen_work(
            &crate::ReopenWorkRequest {
                work_id: target.work_id,
                expected_work_revision: cur_target.revision,
                actor: actor("planner"),
                reason: "close episode 0 window".into(),
                idempotency_key: "u-reopen-target".into(),
                reopened_at: at(100),
            },
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    let reopen_pos: i64 = store
        .connection
        .query_row(
            "SELECT MAX(position) FROM work_feed_entries
             WHERE feed_kind='project' AND feed_id=?1",
            [project_id.0.as_str()],
            |row| row.get(0),
        )
        .unwrap();
    let measure_bounded_work = |store: &SqliteStore| -> (i32, i32) {
        let mut stmt = store
            .connection
            .prepare(
                crate::storage::work::task_sync::shared::COMPLETION_PLANNING_MEMBERS_BOUNDED_SQL,
            )
            .unwrap();
        let count = stmt
            .query_map(
                rusqlite::params![
                    project_id.0.as_str(),
                    target.work_id.0.to_string(),
                    1i64,
                    reopen_pos
                ],
                |row| row.get::<_, i64>(0),
            )
            .unwrap()
            .count();
        assert_eq!(count, 1);
        (
            stmt.get_status(rusqlite::StatementStatus::VmStep),
            stmt.get_status(rusqlite::StatementStatus::FullscanStep),
        )
    };
    let (bounded_vm_before, bounded_fullscan_before) = measure_bounded_work(&store);
    assert_eq!(bounded_fullscan_before, 0);

    for i in 0..15usize {
        let snap = store
            .export_task_sync_folder(&project_id, &req.profile)
            .unwrap();
        let mut edited = snap.tree.clone();
        edited
            .tasks
            .iter_mut()
            .find(|t| t.id == target.work_id)
            .unwrap()
            .title = format!("Target post-reopen title {i}");
        store
            .apply_task_sync_folder(
                crate::storage::TaskSyncFolderApply {
                    project: &project_id,
                    actor: &actor("importer"),
                    tree: &edited,
                    export_basis: &snap.export_basis,
                    profile: &req.profile,
                    complete: true,
                    now: at(110 + i64::try_from(i).unwrap()),
                },
                &format!("u-target-post-reopen-{i}"),
            )
            .unwrap();
    }
    let (bounded_vm_after, bounded_fullscan_after) = measure_bounded_work(&store);
    assert_eq!(bounded_fullscan_after, 0);
    assert!(
        bounded_vm_after <= bounded_vm_before + 8,
        "closed-window SQLite VM steps grew from {bounded_vm_before} to {bounded_vm_after} after 15 post-reopen same-task planning edits"
    );
    crate::storage::work::task_sync::origin::PLANNING_DECODES.with(|c| c.set(0));
    let reopened_info = crate::storage::work::task_sync::shared::work_disclosure_supersession(
        &store.connection,
        target.work_id,
    )
    .unwrap();
    assert!(!reopened_info.native_records.is_empty());
    let decodes_after_reopen_edits =
        crate::storage::work::task_sync::origin::PLANNING_DECODES.with(std::cell::Cell::get);
    assert_eq!(
        decodes_after_reopen_edits, 1,
        "reopened target decoded {decodes_after_reopen_edits} planning records despite 15 post-reopen same-task edits (expected 1)"
    );

    // 4. Deleting work_project_feed_coverage for the planning position must fail closed.
    let planning_pos: i64 = store
        .connection
        .query_row(
            "SELECT position FROM work_feed_entries
             WHERE feed_kind='project' AND feed_id=?1 AND object_kind='task_sync_import_planning'
             ORDER BY position ASC LIMIT 1",
            [project_id.0.as_str()],
            |row| row.get(0),
        )
        .unwrap();
    store
        .connection
        .execute(
            "DELETE FROM work_project_feed_coverage WHERE project_id=?1 AND position=?2",
            rusqlite::params![project_id.0.as_str(), planning_pos],
        )
        .unwrap();
    let cov_err = crate::storage::work::task_sync::shared::work_disclosure_supersession(
        &store.connection,
        target.work_id,
    )
    .err()
    .expect("missing work_project_feed_coverage row must fail closed");
    assert!(
        cov_err
            .to_string()
            .contains("coverage projection is missing"),
        "unexpected coverage error: {cov_err}"
    );
}

#[test]
fn completion_lifecycle_sql_and_disclosure_stay_constant_across_revised_events() {
    let mut store = SqliteStore::open_in_memory().unwrap();
    let project_id = project();
    let target = store
        .create_work(
            &crate::storage::work::test_support::root_request(
                &project_id.0,
                "Indexed completion lifecycle target",
                1,
            ),
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    let held = claim(&mut store, &target, "runner-1", "cls-c1", 2, 300);
    let ev = crate::storage::work::test_support::evidence(
        &mut store, &target, &held, "runner-1", "cls-e1", 2,
    );
    crate::storage::work::test_support::checkpoint(
        &mut store,
        &target,
        &held,
        "runner-1",
        "cls-cp1",
        2,
        std::slice::from_ref(&ev),
    );
    crate::storage::work::test_support::complete(
        &mut store, &target, &held, "runner-1", &ev, "cls-d1", 3,
    )
    .unwrap();
    let completed = store.get_work_item(target.work_id).unwrap();
    store
        .reopen_work(
            &crate::ReopenWorkRequest {
                work_id: target.work_id,
                expected_work_revision: completed.revision,
                actor: actor("planner"),
                reason: "reopen before revisions".into(),
                idempotency_key: "cls-reopen".into(),
                reopened_at: at(4),
            },
            &DevelopmentNoopRedactor,
        )
        .unwrap();

    let measure_lifecycle_sql = |store: &SqliteStore| -> (usize, i32, i32, i32) {
        let mut stmt = store
            .connection
            .prepare(crate::storage::work::query::COMPLETION_LIFECYCLE_EVENTS_SQL)
            .unwrap();
        let count = stmt
            .query_map(
                rusqlite::params![target.work_id.0.to_string(), project_id.0.as_str()],
                |row| row.get::<_, i64>(0),
            )
            .unwrap()
            .count();
        (
            count,
            stmt.get_status(rusqlite::StatementStatus::VmStep),
            stmt.get_status(rusqlite::StatementStatus::FullscanStep),
            stmt.get_status(rusqlite::StatementStatus::Sort),
        )
    };

    let (count_before, vm_before, fullscan_before, sort_before) = measure_lifecycle_sql(&store);
    assert_eq!(count_before, 2, "expected completed + reopened events");
    assert_eq!(fullscan_before, 0);
    assert_eq!(sort_before, 0);

    // Record 30 Revised title-edit events on the reopened target.
    for i in 0..30usize {
        let cur = store.get_work_item(target.work_id).unwrap();
        store
            .revise_work(
                &crate::ReviseWorkRequest {
                    work_id: target.work_id,
                    expected_revision: cur.revision,
                    patch: crate::WorkRevisionPatch {
                        title: Some(format!("Revised target title {i}")),
                        ..crate::WorkRevisionPatch::default()
                    },
                    authority: crate::WorkPlanningAuthority::Project,
                    actor: actor("planner"),
                    idempotency_key: format!("cls-rev-{i}"),
                    updated_at: at(10 + i64::try_from(i).unwrap()),
                },
                &DevelopmentNoopRedactor,
            )
            .unwrap();
    }

    let (count_after, vm_after, fullscan_after, sort_after) = measure_lifecycle_sql(&store);
    assert_eq!(count_after, 2);
    assert_eq!(fullscan_after, 0);
    assert_eq!(sort_after, 0);
    assert!(
        vm_after <= vm_before + 8,
        "COMPLETION_LIFECYCLE_EVENTS_SQL VM steps grew from {vm_before} to {vm_after} after 30 Revised events"
    );

    // Disclosure supersession on the reopened item must short-circuit current
    // completion without scanning Revised events.
    let open_info = crate::storage::work::task_sync::shared::work_disclosure_supersession(
        &store.connection,
        target.work_id,
    )
    .unwrap();
    assert!(open_info.native_records.is_empty());
    assert!(
        crate::storage::work::task_sync::shared::current_completion(
            &store.connection,
            target.work_id
        )
        .unwrap()
        .is_none()
    );

    // Complete again and verify disclosure also stays indexed on a completed item
    // with 30 prior Revised events.
    let cur = store.get_work_item(target.work_id).unwrap();
    let held2 = claim(&mut store, &cur, "runner-2", "cls-c2", 50, 300);
    let ev2 = crate::storage::work::test_support::evidence(
        &mut store, &cur, &held2, "runner-2", "cls-e2", 50,
    );
    crate::storage::work::test_support::checkpoint(
        &mut store,
        &cur,
        &held2,
        "runner-2",
        "cls-cp2",
        50,
        std::slice::from_ref(&ev2),
    );
    crate::storage::work::test_support::complete(
        &mut store, &cur, &held2, "runner-2", &ev2, "cls-d2", 51,
    )
    .unwrap();
    let (count_completed, vm_completed, fullscan_completed, sort_completed) =
        measure_lifecycle_sql(&store);
    assert_eq!(count_completed, 3);
    assert_eq!(fullscan_completed, 0);
    assert_eq!(sort_completed, 0);
    assert!(
        vm_completed <= vm_before + 60,
        "COMPLETION_LIFECYCLE_EVENTS_SQL VM steps on completed item with 30 Revised events grew unexpectedly to {vm_completed} (baseline {vm_before})"
    );
    let _completed_info = crate::storage::work::task_sync::shared::work_disclosure_supersession(
        &store.connection,
        target.work_id,
    )
    .unwrap();
    assert!(
        crate::storage::work::task_sync::shared::current_completion(
            &store.connection,
            target.work_id
        )
        .unwrap()
        .is_some()
    );
}

#[test]
fn missing_durable_planning_member_row_fails_closed_for_reopened_capture() {
    let home = crate::test_support::temp_home().unwrap();
    let project_id = project();
    let db = crate::project_database_path(home.path(), &project_id);
    std::fs::create_dir_all(db.parent().unwrap()).unwrap();
    let mut store = SqliteStore::open(&db).unwrap();
    let profile = crate::task_sync::progress::ExportProfile {
        include_notes: true,
        origin_machine: Some("host-a".into()),
    };
    let target = store
        .create_work(
            &crate::storage::work::test_support::root_request(
                &project_id.0,
                "Durable membership fail-closed target",
                1,
            ),
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    let held = claim(&mut store, &target, "runner-1", "mdpm-c1", 2, 300);
    let ev = crate::storage::work::test_support::evidence(
        &mut store, &target, &held, "runner-1", "mdpm-e1", 2,
    );
    crate::storage::work::test_support::checkpoint(
        &mut store,
        &target,
        &held,
        "runner-1",
        "mdpm-cp1",
        2,
        std::slice::from_ref(&ev),
    );
    crate::storage::work::test_support::complete(
        &mut store, &target, &held, "runner-1", &ev, "mdpm-d1", 3,
    )
    .unwrap();

    // Admit a shared completion-text correction via task-sync import.
    let snap = store
        .export_task_sync_folder(&project_id, &profile)
        .unwrap();
    let mut corrected = snap.tree.clone();
    corrected.tasks[0]
        .completion
        .as_mut()
        .expect("completed task has completion")
        .summary = "Corrected completion prose".into();
    store
        .apply_task_sync_folder(
            crate::storage::TaskSyncFolderApply {
                project: &project_id,
                actor: &actor("importer"),
                tree: &corrected,
                export_basis: &snap.export_basis,
                profile: &profile,
                complete: true,
                now: at(4),
            },
            "mdpm-correct",
        )
        .unwrap();

    // Reopen the task so the corrected episode becomes a closed [start, reopen) window.
    let cur = store.get_work_item(target.work_id).unwrap();
    store
        .reopen_work(
            &crate::ReopenWorkRequest {
                work_id: target.work_id,
                expected_work_revision: cur.revision,
                actor: actor("planner"),
                reason: "reopen after correction".into(),
                idempotency_key: "mdpm-reopen".into(),
                reopened_at: at(5),
            },
            &DevelopmentNoopRedactor,
        )
        .unwrap();

    // Delete ONLY the durable `work_task_sync_planning_members` row while keeping
    // canonical planning records and `work_project_feed_tasks` intact.
    let deleted = store
        .connection
        .execute(
            "DELETE FROM work_task_sync_planning_members WHERE project_id = ?1 AND work_id = ?2",
            rusqlite::params![project_id.0.as_str(), target.work_id.0.to_string()],
        )
        .unwrap();
    assert_eq!(deleted, 1);

    let disc_err = crate::storage::work::task_sync::shared::work_disclosure_supersession(
        &store.connection,
        target.work_id,
    )
    .err()
    .expect("missing durable planning membership row must fail closed in disclosure");
    assert!(
        disc_err
            .to_string()
            .contains("durable planning membership table is missing an affected task position"),
        "unexpected disclosure error: {disc_err}"
    );

    let origin = store
        .enroll_task_sync_origin(
            &project_id,
            &actor("origin"),
            &EnrollRequest {
                operation: uuid::Uuid::new_v4(),
                predecessor: None,
            },
            at(1),
        )
        .unwrap()
        .origin_id;
    let through: i64 = store
        .connection
        .query_row(
            "SELECT position FROM work_feed_heads WHERE feed_kind='root_work' AND feed_id=?1",
            [target.work_id.0.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    let req = NativeEvidenceCaptureRequest {
        capture: ObjectId::mint(),
        origin,
        profile,
        roots: vec![ev],
        feeds: vec![NativeEvidenceFeed {
            feed: FeedId::RootWork(target.work_id),
            through,
        }],
        maximum_pack_records: 64,
    };
    let capture_err = store
        .capture_native_evidence(
            &project_id,
            &SessionId("capturer".into()),
            &actor("capturer"),
            &req,
            &DevelopmentNoopRedactor,
        )
        .expect_err("reopened-task native evidence capture must fail closed when durable planning membership row is deleted");
    assert!(
        capture_err
            .to_string()
            .contains("durable planning membership table is missing an affected task position"),
        "unexpected capture error: {capture_err}"
    );
}

#[test]
fn untagged_marker_in_event_only_record_uses_resolved_episode_not_same_key_union() {
    // Regression test: two distinct episodes share `(actor, completed_at)`:
    // Episode 0 revises "X" -> "Y" (so "X" is superseded in Episode 0), while
    // Episode 1 ends at "X" (uncorrected!). An event-only restored record
    // carrying Episode 1's untagged `shared_completion_text` marker "X" has no
    // `restored_layers` entry, so disclosure must use the per-marker episode
    // resolved during replay and MUST NOT falsely withhold Episode 1's "X".
    let project_id = ProjectId("disclosure-marker-ep-binding".into());
    let mut source = SqliteStore::open_in_memory().unwrap();
    let item = source
        .create_work(
            &crate::storage::work::test_support::root_request(
                &project_id.0,
                "Same-key event-only marker binding",
                1,
            ),
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    let mut snap = source
        .save_work_graph_snapshot(
            &project_id,
            &actor("exporter"),
            None,
            crate::WorkGraphSnapshotDestinationKind::Stdout,
            at(3),
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    {
        let crate::WorkGraphSnapshotRecordPayload::Native { history } =
            &mut snap.document.body.records[0].payload
        else {
            panic!("expected native payload");
        };
        // Gen 0 — Episode 0 (tagged 0): revised "X" -> "Y".
        history.events.push(crate::WorkGraphSnapshotEvent {
            kind: "shared_completion_text".into(),
            work_revision: 1,
            occurred_at: at(10),
            reason: Some("X".into()),
            lifecycle: None,
            related_work_id: None,
            related_work_revision: None,
            actor: actor("runner"),
            completion_checkpoint: false,
            completion_episode: Some(0),
        });
        history.events.push(crate::WorkGraphSnapshotEvent {
            kind: "shared_completion_text".into(),
            work_revision: 1,
            occurred_at: at(10),
            reason: Some("Y".into()),
            lifecycle: None,
            related_work_id: None,
            related_work_revision: None,
            actor: actor("runner"),
            completion_checkpoint: false,
            completion_episode: Some(0),
        });
    }
    snap.document.manifest.summary = snap.document.body.summary.clone();
    snap.document.manifest.body_sha256 = crate::CanonicalObject::freeze(&snap.document.body)
        .unwrap()
        .key()
        .clone();
    let gen0_bytes = serde_json::to_vec(&snap.document).unwrap();

    // Load Gen 0, record a revision to produce Gen 1, and attach a `reopened`
    // + untagged `shared_completion_text` "X" (Episode 1, uncorrected) on the
    // event-only Gen 1 restored record.
    let mut stage = SqliteStore::open_in_memory().unwrap();
    stage
        .load_work_graph_snapshot(
            &project_id,
            &actor("loader-0"),
            &gen0_bytes,
            false,
            at(11),
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    let stage_item = stage.get_work_item(item.work_id).unwrap();
    stage
        .revise_work(
            &crate::ReviseWorkRequest {
                work_id: item.work_id,
                expected_revision: stage_item.revision,
                patch: WorkRevisionPatch {
                    title: Some("Gen 1 event-only layer".into()),
                    ..Default::default()
                },
                authority: crate::WorkPlanningAuthority::Project,
                actor: actor("planner"),
                idempotency_key: "disclosure-marker-ep1-rev".into(),
                updated_at: at(11),
            },
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    let mut snap1 = stage
        .save_work_graph_snapshot(
            &project_id,
            &actor("exporter-1"),
            None,
            crate::WorkGraphSnapshotDestinationKind::Stdout,
            at(12),
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    assert_eq!(snap1.document.body.records.len(), 2);
    {
        let crate::WorkGraphSnapshotRecordPayload::Native { history } =
            &mut snap1.document.body.records[1].payload
        else {
            panic!("expected native payload");
        };
        history.events.push(crate::WorkGraphSnapshotEvent {
            kind: "reopened".into(),
            work_revision: 2,
            occurred_at: at(10),
            reason: Some("Reopen before Episode 1".into()),
            lifecycle: None,
            related_work_id: None,
            related_work_revision: None,
            actor: actor("planner"),
            completion_checkpoint: false,
            completion_episode: None,
        });
        history.events.push(crate::WorkGraphSnapshotEvent {
            kind: "shared_completion_text".into(),
            work_revision: 2,
            occurred_at: at(10),
            reason: Some("X".into()),
            lifecycle: None,
            related_work_id: None,
            related_work_revision: None,
            actor: actor("runner"),
            completion_checkpoint: false,
            completion_episode: None,
        });
    }
    snap1.document.manifest.summary = snap1.document.body.summary.clone();
    snap1.document.manifest.body_sha256 = crate::CanonicalObject::freeze(&snap1.document.body)
        .unwrap()
        .key()
        .clone();
    let bytes = serde_json::to_vec(&snap1.document).unwrap();

    let store_home = crate::test_support::temp_home().unwrap();
    let store_db = crate::project_database_path(store_home.path(), &project_id);
    std::fs::create_dir_all(store_db.parent().unwrap()).unwrap();
    let mut store = SqliteStore::open(&store_db).unwrap();
    store
        .load_work_graph_snapshot(
            &project_id,
            &actor("loader-1"),
            &bytes,
            false,
            at(13),
            &DevelopmentNoopRedactor,
        )
        .unwrap();

    let records =
        crate::storage::graph_snapshot::restored_records_on(&store.connection, item.work_id)
            .unwrap();
    assert_eq!(records.len(), 2);
    let (gen0_id, _, gen0_rec) = &records[0];
    let (gen1_id, _, gen1_rec) = &records[1];
    let info = crate::storage::work::task_sync::shared::work_disclosure_supersession(
        &store.connection,
        item.work_id,
    )
    .unwrap();
    let ep0_x_idx = gen0_rec
        .history
        .events
        .iter()
        .position(|e| {
            e.kind == "shared_completion_text"
                && e.completion_episode == Some(0)
                && e.reason.as_deref() == Some("X")
        })
        .unwrap();
    let ep1_x_idx = gen1_rec
        .history
        .events
        .iter()
        .position(|e| {
            e.kind == "shared_completion_text"
                && e.completion_episode.is_none()
                && e.reason.as_deref() == Some("X")
        })
        .unwrap();
    let untagged_x = crate::WorkGraphSnapshotCompletion {
        summary: "X".into(),
        completed_at: at(10),
        actor: actor("runner"),
        shared_text_revision: false,
        completion_episode: None,
    };
    assert!(
        info.is_restored_marker_superseded_in_record(gen0_id, ep0_x_idx, &untagged_x),
        "Episode 0's superseded X marker must still be withheld"
    );
    assert!(
        !info.is_restored_marker_superseded_in_record(gen1_id, ep1_x_idx, &untagged_x),
        "Episode 1's independent untagged X marker must NOT be falsely withheld by Episode 0's supersession"
    );

    // Foreign peer WorkRestoredRecord cases (object IDs absent from local work_restored_records):
    // Episode 0 superseded "X" -> "Y" while Episode 1 still holds "X" live at the same
    // (completed_at, actor).
    let profile = crate::task_sync::progress::ExportProfile {
        include_notes: true,
        origin_machine: Some("host-a".into()),
    };
    let foreign_origin = ObjectId::mint();

    // 1. Completely untagged foreign record for Episode 1's "X" (no completion_episode tag
    //    anywhere in the segment) must classify as explicit `Unresolved` (not `Superseded`)
    //    and pass both disclosure validation and closure probing without false withholding.
    let mut foreign_untagged_rec = gen1_rec.clone();
    foreign_untagged_rec.item.title = "Foreign peer untagged B record".into();
    let foreign_untagged_obj = crate::CanonicalObject::mint(&foreign_untagged_rec).unwrap();
    let foreign_untagged_id = foreign_untagged_obj.key().clone();
    assert_ne!(&foreign_untagged_id, gen0_id);
    assert_ne!(&foreign_untagged_id, gen1_id);
    let foreign_untagged_prov =
        crate::storage::work::task_sync::shared::RestoredRecordProvenance::build(
            &foreign_untagged_rec,
        );
    assert_eq!(
        info.classify_restored_marker_supersession_in_record(
            &foreign_untagged_id,
            ep1_x_idx,
            &untagged_x,
        ),
        crate::storage::work::task_sync::shared::RestoredMarkerSupersession::Unresolved,
        "ambiguous foreign untagged marker must return explicit Unresolved outcome"
    );
    assert_eq!(
        info.classify_restored_marker_supersession_in_restored_record(
            &foreign_untagged_id,
            &foreign_untagged_prov,
            ep1_x_idx,
            &untagged_x,
        ),
        crate::storage::work::task_sync::shared::RestoredMarkerSupersession::Unresolved,
    );
    assert!(
        !info.is_restored_marker_superseded_in_record(&foreign_untagged_id, ep1_x_idx, &untagged_x),
        "ambiguous foreign untagged B marker must NOT be classified as superseded"
    );
    let foreign_untagged_env = crate::task_sync::evidence::RecordEnvelope::from_canonical(
        foreign_origin.clone(),
        foreign_untagged_id.clone(),
        crate::task_sync::evidence::RecordKind::WorkRestoredRecord.as_str(),
        foreign_untagged_obj.bytes().to_vec(),
    )
    .unwrap();
    super::super::disclosure::validate(
        &store.connection,
        &profile,
        std::iter::once(&foreign_untagged_env),
        &std::collections::BTreeMap::new(),
    )
    .expect("valid peer WorkRestoredRecord with untagged B marker must pass disclosure validation");

    // 2. Foreign record carrying peer ordinal `Some(1)` or `Some(0)` on this duplicated
    //    `(at(10), runner)` key (where Episode 0 superseded "X" and Episode 1 still holds "X"
    //    live) MUST NOT trust host-local peer ordinals to disambiguate — both classify as
    //    explicit `Unresolved` (and pass disclosure without falsely withholding live "X").
    let mut peer_live_rec = foreign_untagged_rec.clone();
    peer_live_rec.item.title = "Foreign peer duplicated-key ordinal 1 record".into();
    peer_live_rec.history.completion = Some(crate::WorkGraphSnapshotCompletion {
        summary: "X".into(),
        completed_at: at(10),
        actor: actor("runner"),
        shared_text_revision: false,
        completion_episode: Some(1),
    });
    let peer_live_obj = crate::CanonicalObject::mint(&peer_live_rec).unwrap();
    let peer_live_id = peer_live_obj.key().clone();
    let peer_live_prov =
        crate::storage::work::task_sync::shared::RestoredRecordProvenance::build(&peer_live_rec);
    assert_eq!(
        info.classify_restored_marker_supersession_in_restored_record(
            &peer_live_id,
            &peer_live_prov,
            ep1_x_idx,
            &untagged_x,
        ),
        crate::storage::work::task_sync::shared::RestoredMarkerSupersession::Unresolved,
        "foreign duplicated-key marker with peer ordinal 1 must remain Unresolved, not trust peer ordinal"
    );
    let peer_live_env = crate::task_sync::evidence::RecordEnvelope::from_canonical(
        foreign_origin.clone(),
        peer_live_id.clone(),
        crate::task_sync::evidence::RecordKind::WorkRestoredRecord.as_str(),
        peer_live_obj.bytes().to_vec(),
    )
    .unwrap();
    super::super::disclosure::validate(
        &store.connection,
        &profile,
        std::iter::once(&peer_live_env),
        &std::collections::BTreeMap::new(),
    )
    .expect("foreign duplicated-key record with live summary X must pass disclosure validation");

    // 3. Foreign untagged completion checkpoint at `generation_index = 0` (which locally maps to
    //    superseded Episode 0!) MUST NOT use local generation coordinates or trust peer ordinals
    //    on a duplicated key: since "X" is live in Episode 1, it classifies as `Unresolved`.
    let checkpoint_event = crate::WorkGraphSnapshotEvent {
        kind: "checkpointed".into(),
        work_revision: 1,
        occurred_at: at(9),
        reason: Some("X".into()),
        lifecycle: None,
        related_work_id: None,
        related_work_revision: None,
        actor: actor("runner"),
        completion_checkpoint: true,
        completion_episode: None,
    };
    let mut peer_cp_ep1_rec = gen0_rec.clone();
    peer_cp_ep1_rec.generation_index = 0;
    peer_cp_ep1_rec.item.title = "Foreign peer gen0 live Episode 1 checkpoint".into();
    peer_cp_ep1_rec.history.events = vec![checkpoint_event.clone()];
    peer_cp_ep1_rec.history.completion = Some(crate::WorkGraphSnapshotCompletion {
        summary: "X".into(),
        completed_at: at(10),
        actor: actor("runner"),
        shared_text_revision: false,
        completion_episode: Some(1),
    });
    let peer_cp_ep1_obj = crate::CanonicalObject::mint(&peer_cp_ep1_rec).unwrap();
    let peer_cp_ep1_id = peer_cp_ep1_obj.key().clone();
    let peer_cp_ep1_prov =
        crate::storage::work::task_sync::shared::RestoredRecordProvenance::build(&peer_cp_ep1_rec);
    assert_eq!(
        info.classify_restored_checkpoint_supersession_in_restored_record(
            &peer_cp_ep1_id,
            &peer_cp_ep1_rec,
            &peer_cp_ep1_prov,
            0,
            &checkpoint_event,
        ),
        crate::storage::work::task_sync::shared::RestoredMarkerSupersession::Unresolved,
        "peer gen0 checkpoint on duplicated key must NOT use local gen0 Episode 0 epoch"
    );
    let peer_cp_ep1_env = crate::task_sync::evidence::RecordEnvelope::from_canonical(
        foreign_origin.clone(),
        peer_cp_ep1_id.clone(),
        crate::task_sync::evidence::RecordKind::WorkRestoredRecord.as_str(),
        peer_cp_ep1_obj.bytes().to_vec(),
    )
    .unwrap();
    super::super::disclosure::validate(
        &store.connection,
        &profile,
        std::iter::once(&peer_cp_ep1_env),
        &std::collections::BTreeMap::new(),
    )
    .expect("peer gen0 record with live summary X checkpoint must pass disclosure validation");

    let mut peer_cp_untagged_rec = peer_cp_ep1_rec.clone();
    peer_cp_untagged_rec.item.title = "Foreign peer gen0 untagged checkpoint".into();
    peer_cp_untagged_rec.history.completion = None;
    let peer_cp_untagged_obj = crate::CanonicalObject::mint(&peer_cp_untagged_rec).unwrap();
    let peer_cp_untagged_id = peer_cp_untagged_obj.key().clone();
    let peer_cp_untagged_prov =
        crate::storage::work::task_sync::shared::RestoredRecordProvenance::build(
            &peer_cp_untagged_rec,
        );
    assert_eq!(
        info.classify_restored_checkpoint_supersession_in_restored_record(
            &peer_cp_untagged_id,
            &peer_cp_untagged_rec,
            &peer_cp_untagged_prov,
            0,
            &checkpoint_event,
        ),
        crate::storage::work::task_sync::shared::RestoredMarkerSupersession::Unresolved,
        "peer gen0 untagged checkpoint matching both superseded and live summary must be Unresolved"
    );

    // 4. Linear O(E) provenance scan bound: a foreign record with N = 400 untagged
    //    `shared_completion_text` markers and no tagged sibling must visit each event ONCE
    //    during `disclosure::validate` and ONCE during `closure_contains_superseded_completion`
    //    (never quadratic O(N^2)).
    let many_n = 400usize;
    let mut many_untagged_rec = gen1_rec.clone();
    many_untagged_rec.item.title = "Foreign peer many untagged markers".into();
    many_untagged_rec.history.completion = None;
    many_untagged_rec.history.events = (0..many_n)
        .map(|_| crate::WorkGraphSnapshotEvent {
            kind: "shared_completion_text".into(),
            work_revision: 2,
            occurred_at: at(10),
            reason: Some("X".into()),
            lifecycle: None,
            related_work_id: None,
            related_work_revision: None,
            actor: actor("runner"),
            completion_checkpoint: false,
            completion_episode: None,
        })
        .collect();
    let many_untagged_obj = crate::CanonicalObject::mint(&many_untagged_rec).unwrap();
    let many_untagged_id = many_untagged_obj.key().clone();
    let many_untagged_env = crate::task_sync::evidence::RecordEnvelope::from_canonical(
        foreign_origin.clone(),
        many_untagged_id.clone(),
        crate::task_sync::evidence::RecordKind::WorkRestoredRecord.as_str(),
        many_untagged_obj.bytes().to_vec(),
    )
    .unwrap();
    crate::storage::work::task_sync::shared::RESTORED_PROVENANCE_EVENT_VISITS.with(|v| v.set(0));
    super::super::disclosure::validate(
        &store.connection,
        &profile,
        std::iter::once(&many_untagged_env),
        &std::collections::BTreeMap::new(),
    )
    .expect("foreign record with 400 untagged B markers must pass disclosure linearly");
    assert_eq!(
        crate::storage::work::task_sync::shared::RESTORED_PROVENANCE_EVENT_VISITS
            .with(std::cell::Cell::get),
        many_n,
        "disclosure::validate must scan events once O(E), not O(M*E)"
    );

    assert!(store.verify_all().unwrap().is_healthy());

    // 5. Verify closure probing (enter_probe_node) on the stored foreign records.
    for (obj_id, obj_bytes) in [
        (&foreign_untagged_id, foreign_untagged_obj.bytes()),
        (&peer_live_id, peer_live_obj.bytes()),
        (&peer_cp_ep1_id, peer_cp_ep1_obj.bytes()),
        (&peer_cp_untagged_id, peer_cp_untagged_obj.bytes()),
        (&many_untagged_id, many_untagged_obj.bytes()),
    ] {
        store
            .connection
            .execute(
                "INSERT INTO objects(object_id, object_kind, canonical_json) VALUES (?1, ?2, ?3)",
                rusqlite::params![
                    obj_id.as_str(),
                    crate::task_sync::evidence::RecordKind::WorkRestoredRecord.as_str(),
                    obj_bytes,
                ],
            )
            .unwrap();
    }
    let mut probe_state = super::super::disclosure::ClosureProbeState::default();
    for (label, obj_id) in [
        ("ambiguous untagged B", &foreign_untagged_id),
        ("duplicated-key peer ordinal 1", &peer_live_id),
        ("peer gen0 live X checkpoint", &peer_cp_ep1_id),
        ("peer gen0 untagged checkpoint", &peer_cp_untagged_id),
    ] {
        assert!(
            !super::super::disclosure::closure_contains_superseded_completion(
                &store.connection,
                &foreign_origin,
                obj_id,
                &mut probe_state,
            )
            .unwrap(),
            "closure probe must not falsely withhold {label} record"
        );
    }
    crate::storage::work::task_sync::shared::RESTORED_PROVENANCE_EVENT_VISITS.with(|v| v.set(0));
    assert!(
        !super::super::disclosure::closure_contains_superseded_completion(
            &store.connection,
            &foreign_origin,
            &many_untagged_id,
            &mut probe_state,
        )
        .unwrap()
    );
    assert_eq!(
        crate::storage::work::task_sync::shared::RESTORED_PROVENANCE_EVENT_VISITS
            .with(std::cell::Cell::get),
        many_n,
        "closure probe must scan events once O(E), not O(M*E)"
    );
}

#[test]
fn single_episode_intra_record_provenance_still_rejects_unseen_stale_peer_summary() {
    let project_id = project();
    let mut store = SqliteStore::open_in_memory().unwrap();
    let item = store
        .create_work(
            &crate::storage::work::test_support::root_request(
                &project_id.0,
                "Single episode stale peer summary",
                1,
            ),
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    let held = claim(&mut store, &item, "runner", "se-claim", 1, 300);
    let ev = crate::storage::work::test_support::evidence(
        &mut store, &item, &held, "runner", "se-ev", 2,
    );
    let _cp = crate::storage::work::test_support::checkpoint(
        &mut store,
        &item,
        &held,
        "runner",
        "se-cp",
        2,
        std::slice::from_ref(&ev),
    );
    crate::storage::work::test_support::complete(
        &mut store, &item, &held, "runner", &ev, "se-done", 10,
    )
    .unwrap();
    let snap = store
        .save_work_graph_snapshot(
            &project_id,
            &actor("saver"),
            None,
            crate::WorkGraphSnapshotDestinationKind::Stdout,
            at(11),
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    let mut loaded = SqliteStore::open_in_memory().unwrap();
    loaded
        .load_work_graph_snapshot(
            &project_id,
            &actor("loader"),
            &serde_json::to_vec(&snap.document).unwrap(),
            false,
            at(12),
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    let records =
        crate::storage::graph_snapshot::restored_records_on(&loaded.connection, item.work_id)
            .unwrap();
    let (_, _, base_rec) = &records[0];
    let current_summary = base_rec
        .history
        .completion
        .as_ref()
        .unwrap()
        .summary
        .clone();
    assert_ne!(current_summary, "UnseenStalePeerZ");

    // Foreign record carries an untagged marker with text "UnseenStalePeerZ" (never seen locally)
    // alongside a same-segment tagged `history.completion` for episode 0 on the sole (t, actor).
    let mut peer_rec = base_rec.clone();
    peer_rec.item.title = "Foreign single-episode unseen stale marker".into();
    peer_rec.history.notes.clear();
    peer_rec.history.events.push(crate::WorkGraphSnapshotEvent {
        kind: "shared_completion_text".into(),
        work_revision: 1,
        occurred_at: at(10),
        reason: Some("UnseenStalePeerZ".into()),
        lifecycle: None,
        related_work_id: None,
        related_work_revision: None,
        actor: actor("runner"),
        completion_checkpoint: false,
        completion_episode: None,
    });
    peer_rec.history.completion = Some(crate::WorkGraphSnapshotCompletion {
        summary: current_summary,
        completed_at: at(10),
        actor: actor("runner"),
        shared_text_revision: false,
        completion_episode: Some(0),
    });
    let peer_obj = crate::CanonicalObject::mint(&peer_rec).unwrap();
    let peer_id = peer_obj.key().clone();
    let peer_prov =
        crate::storage::work::task_sync::shared::RestoredRecordProvenance::build(&peer_rec);
    let loaded_info = crate::storage::work::task_sync::shared::work_disclosure_supersession(
        &loaded.connection,
        item.work_id,
    )
    .unwrap();
    let marker_idx = peer_rec.history.events.len() - 1;
    assert_eq!(
        loaded_info.classify_restored_marker_supersession_in_restored_record(
            &peer_id,
            &peer_prov,
            marker_idx,
            &crate::WorkGraphSnapshotCompletion {
                summary: "UnseenStalePeerZ".into(),
                completed_at: at(10),
                actor: actor("runner"),
                shared_text_revision: false,
                completion_episode: None,
            },
        ),
        crate::storage::work::task_sync::shared::RestoredMarkerSupersession::Superseded,
        "single-episode intra-record provenance must classify unseen stale peer summary Z as Superseded"
    );
    let peer_env = crate::task_sync::evidence::RecordEnvelope::from_canonical(
        ObjectId::mint(),
        peer_id,
        crate::task_sync::evidence::RecordKind::WorkRestoredRecord.as_str(),
        peer_obj.bytes().to_vec(),
    )
    .unwrap();
    let profile = crate::task_sync::progress::ExportProfile {
        include_notes: true,
        origin_machine: Some("host-a".into()),
    };
    let err = super::super::disclosure::validate(
        &loaded.connection,
        &profile,
        std::iter::once(&peer_env),
        &std::collections::BTreeMap::new(),
    )
    .unwrap_err();
    assert!(
        err.to_string().contains("superseded completion text"),
        "single-episode intra-record provenance must still refuse unseen stale peer summary Z, got: {err}"
    );
}

#[test]
fn foreign_unknown_ordinals_colliding_checkpoint_identities_and_wide_tagged_provenance() {
    let project_id = project();
    let profile = crate::task_sync::progress::ExportProfile {
        include_notes: true,
        origin_machine: Some("host-a".into()),
    };

    // Part A: Single local episode (at(10), runner-a) corrected "OldSecretX" -> "CleanY".
    // Foreign peer records carrying an unknown/out-of-range ordinal `Some(7)` on:
    //  1) eventless `history.completion`,
    //  2) a `shared_completion_text` marker, and
    //  3) a `completion_checkpoint` event
    // MUST NOT bypass disclosure via a missing tagged lookup — all three must classify
    // `Superseded`, fail `disclosure::validate`, and be withheld by closure probing.
    let mut src_a = SqliteStore::open_in_memory().unwrap();
    let item_a = src_a
        .create_work(
            &crate::storage::work::test_support::root_request(
                &project_id.0,
                "Foreign unknown ordinal refusal",
                1,
            ),
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    let held_a = claim(&mut src_a, &item_a, "runner-a", "fuo-claim", 1, 300);
    let ev_a = crate::storage::work::test_support::evidence(
        &mut src_a, &item_a, &held_a, "runner-a", "fuo-ev", 2,
    );
    crate::storage::work::test_support::checkpoint(
        &mut src_a,
        &item_a,
        &held_a,
        "runner-a",
        "fuo-cp",
        2,
        std::slice::from_ref(&ev_a),
    );
    crate::storage::work::test_support::complete(
        &mut src_a, &item_a, &held_a, "runner-a", &ev_a, "fuo-done", 10,
    )
    .unwrap();
    let mut snap_a = src_a
        .save_work_graph_snapshot(
            &project_id,
            &actor("saver-a"),
            None,
            crate::WorkGraphSnapshotDestinationKind::Stdout,
            at(11),
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    {
        let crate::WorkGraphSnapshotRecordPayload::Native { history } =
            &mut snap_a.document.body.records[0].payload
        else {
            panic!("expected native payload");
        };
        history.notes.clear();
        history.events.clear();
        history.completion = Some(crate::WorkGraphSnapshotCompletion {
            summary: "CleanY".into(),
            completed_at: at(10),
            actor: actor("runner-a"),
            shared_text_revision: false,
            completion_episode: Some(0),
        });
        history.events.push(crate::WorkGraphSnapshotEvent {
            kind: "shared_completion_text".into(),
            work_revision: 1,
            occurred_at: at(10),
            reason: Some("OldSecretX".into()),
            lifecycle: None,
            related_work_id: None,
            related_work_revision: None,
            actor: actor("runner-a"),
            completion_checkpoint: false,
            completion_episode: Some(0),
        });
        history.events.push(crate::WorkGraphSnapshotEvent {
            kind: "shared_completion_text".into(),
            work_revision: 1,
            occurred_at: at(10),
            reason: Some("CleanY".into()),
            lifecycle: None,
            related_work_id: None,
            related_work_revision: None,
            actor: actor("runner-a"),
            completion_checkpoint: false,
            completion_episode: Some(0),
        });
    }
    snap_a.document.manifest.summary = snap_a.document.body.summary.clone();
    snap_a.document.manifest.body_sha256 = crate::CanonicalObject::freeze(&snap_a.document.body)
        .unwrap()
        .key()
        .clone();
    let store_a_home = crate::test_support::temp_home().unwrap();
    let store_a_db = crate::project_database_path(store_a_home.path(), &project_id);
    std::fs::create_dir_all(store_a_db.parent().unwrap()).unwrap();
    let mut store_a = SqliteStore::open(&store_a_db).unwrap();
    store_a
        .load_work_graph_snapshot(
            &project_id,
            &actor("loader-a"),
            &serde_json::to_vec(&snap_a.document).unwrap(),
            false,
            at(12),
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    let base_a =
        crate::storage::graph_snapshot::restored_records_on(&store_a.connection, item_a.work_id)
            .unwrap()[0]
            .2
            .clone();
    let origin_a = ObjectId::mint();

    // 1) Eventless foreign record with unknown peer ordinal Some(7) on history.completion.
    let mut unknown_comp_rec = base_a.clone();
    unknown_comp_rec.item.title = "Unknown peer ordinal completion".into();
    unknown_comp_rec.history.events.clear();
    unknown_comp_rec.history.completion = Some(crate::WorkGraphSnapshotCompletion {
        summary: "OldSecretX".into(),
        completed_at: at(10),
        actor: actor("runner-a"),
        shared_text_revision: false,
        completion_episode: Some(7),
    });
    let unknown_comp_obj = crate::CanonicalObject::mint(&unknown_comp_rec).unwrap();
    let unknown_comp_id = unknown_comp_obj.key().clone();
    let unknown_comp_env = crate::task_sync::evidence::RecordEnvelope::from_canonical(
        origin_a.clone(),
        unknown_comp_id.clone(),
        crate::task_sync::evidence::RecordKind::WorkRestoredRecord.as_str(),
        unknown_comp_obj.bytes().to_vec(),
    )
    .unwrap();
    assert!(
        super::super::disclosure::validate(
            &store_a.connection,
            &profile,
            std::iter::once(&unknown_comp_env),
            &std::collections::BTreeMap::new(),
        )
        .is_err(),
        "unknown peer ordinal Some(7) on history.completion must NOT bypass disclosure"
    );

    // 2) Foreign shared_completion_text marker carrying unknown peer ordinal Some(7).
    let mut unknown_marker_rec = base_a.clone();
    unknown_marker_rec.item.title = "Unknown peer ordinal marker".into();
    unknown_marker_rec.history.completion = None;
    unknown_marker_rec.history.events = vec![crate::WorkGraphSnapshotEvent {
        kind: "shared_completion_text".into(),
        work_revision: 1,
        occurred_at: at(10),
        reason: Some("OldSecretX".into()),
        lifecycle: None,
        related_work_id: None,
        related_work_revision: None,
        actor: actor("runner-a"),
        completion_checkpoint: false,
        completion_episode: Some(7),
    }];
    let unknown_marker_obj = crate::CanonicalObject::mint(&unknown_marker_rec).unwrap();
    let unknown_marker_id = unknown_marker_obj.key().clone();
    let unknown_marker_env = crate::task_sync::evidence::RecordEnvelope::from_canonical(
        origin_a.clone(),
        unknown_marker_id.clone(),
        crate::task_sync::evidence::RecordKind::WorkRestoredRecord.as_str(),
        unknown_marker_obj.bytes().to_vec(),
    )
    .unwrap();
    assert!(
        super::super::disclosure::validate(
            &store_a.connection,
            &profile,
            std::iter::once(&unknown_marker_env),
            &std::collections::BTreeMap::new(),
        )
        .is_err(),
        "unknown peer ordinal Some(7) on shared_completion_text marker must NOT bypass disclosure"
    );

    // 3) Foreign completion_checkpoint carrying unknown peer ordinal Some(7).
    let mut unknown_cp_rec = base_a.clone();
    unknown_cp_rec.item.title = "Unknown peer ordinal checkpoint".into();
    unknown_cp_rec.history.completion = None;
    unknown_cp_rec.history.events = vec![crate::WorkGraphSnapshotEvent {
        kind: "checkpointed".into(),
        work_revision: 1,
        occurred_at: at(9),
        reason: Some("OldSecretX".into()),
        lifecycle: None,
        related_work_id: None,
        related_work_revision: None,
        actor: actor("runner-a"),
        completion_checkpoint: true,
        completion_episode: Some(7),
    }];
    let unknown_cp_obj = crate::CanonicalObject::mint(&unknown_cp_rec).unwrap();
    let unknown_cp_id = unknown_cp_obj.key().clone();
    let unknown_cp_env = crate::task_sync::evidence::RecordEnvelope::from_canonical(
        origin_a.clone(),
        unknown_cp_id.clone(),
        crate::task_sync::evidence::RecordKind::WorkRestoredRecord.as_str(),
        unknown_cp_obj.bytes().to_vec(),
    )
    .unwrap();
    assert!(
        super::super::disclosure::validate(
            &store_a.connection,
            &profile,
            std::iter::once(&unknown_cp_env),
            &std::collections::BTreeMap::new(),
        )
        .is_err(),
        "unknown peer ordinal Some(7) on completion_checkpoint must NOT bypass disclosure"
    );

    for (obj_id, obj_bytes) in [
        (&unknown_comp_id, unknown_comp_obj.bytes()),
        (&unknown_marker_id, unknown_marker_obj.bytes()),
        (&unknown_cp_id, unknown_cp_obj.bytes()),
    ] {
        store_a
            .connection
            .execute(
                "INSERT INTO objects(object_id, object_kind, canonical_json) VALUES (?1, ?2, ?3)",
                rusqlite::params![
                    obj_id.as_str(),
                    crate::task_sync::evidence::RecordKind::WorkRestoredRecord.as_str(),
                    obj_bytes,
                ],
            )
            .unwrap();
    }
    let mut probe_a = super::super::disclosure::ClosureProbeState::default();
    for (label, obj_id) in [
        ("completion", &unknown_comp_id),
        ("marker", &unknown_marker_id),
        ("checkpoint", &unknown_cp_id),
    ] {
        assert!(
            super::super::disclosure::closure_contains_superseded_completion(
                &store_a.connection,
                &origin_a,
                obj_id,
                &mut probe_a,
            )
            .unwrap(),
            "closure probe must withhold unknown peer ordinal {label} carrying OldSecretX"
        );
    }

    // End-to-end evidence selection (`capture_native_evidence`) targeting the eventless
    // foreign record carrying superseded `history.completion` ("OldSecretX", peer ordinal 7)
    // must fail closed with superseded completion text error.
    let capture_origin_a = store_a
        .enroll_task_sync_origin(
            &project_id,
            &actor("capturer-a"),
            &EnrollRequest {
                operation: uuid::Uuid::new_v4(),
                predecessor: None,
            },
            at(14),
        )
        .unwrap()
        .origin_id;
    let project_through_a: i64 = store_a
        .connection
        .query_row(
            "SELECT COALESCE(MAX(position), 0) FROM work_feed_entries
             WHERE feed_kind='project' AND feed_id=?1",
            [project_id.0.as_str()],
            |row| row.get(0),
        )
        .unwrap();
    let capture_through_a = project_through_a + 1;
    store_a
        .connection
        .execute(
            "INSERT INTO work_feed_entries(feed_kind, feed_id, position, object_kind, object_id, work_id)
             VALUES ('project', ?1, ?2, ?3, ?4, ?5)",
            rusqlite::params![
                project_id.0.as_str(),
                capture_through_a,
                crate::task_sync::evidence::RecordKind::WorkRestoredRecord.as_str(),
                unknown_comp_id.as_str(),
                item_a.work_id.0.to_string(),
            ],
        )
        .unwrap();
    store_a
        .connection
        .execute(
            "INSERT INTO work_feed_heads(feed_kind, feed_id, position)
             VALUES ('project', ?1, ?2)
             ON CONFLICT(feed_kind, feed_id) DO UPDATE SET position = excluded.position",
            rusqlite::params![project_id.0.as_str(), capture_through_a],
        )
        .unwrap();
    let capture_err_a = store_a
        .capture_native_evidence(
            &project_id,
            &SessionId("collector-a".into()),
            &actor("collector-a"),
            &NativeEvidenceCaptureRequest {
                capture: ObjectId::mint(),
                origin: capture_origin_a,
                profile: profile.clone(),
                roots: vec![unknown_comp_id.clone()],
                feeds: vec![NativeEvidenceFeed {
                    feed: FeedId::Project(project_id.clone()),
                    through: capture_through_a,
                }],
                maximum_pack_records: 64,
            },
            &DevelopmentNoopRedactor,
        )
        .unwrap_err();
    assert!(
        capture_err_a
            .to_string()
            .contains("superseded completion text"),
        "evidence selection must refuse eventless foreign record with superseded history.completion, got: {capture_err_a}"
    );

    // Part A2: Locally indexed (graph-loaded) second restored layer carrying a superseded
    // checkpoint tagged with an unbound episode ordinal `Some(7)` alongside carried live
    // completion tagged `Some(0)` MUST fall back to verified lifecycle-epoch supersession
    // and be refused by disclosure::validate and withheld by closure probing.
    let mut snap_a2 = snap_a.document.clone();
    let carried_record = crate::WorkGraphSnapshotRecord {
        work_id: item_a.work_id,
        generation_index: 1,
        payload: crate::WorkGraphSnapshotRecordPayload::Native {
            history: Box::new(crate::WorkGraphSnapshotHistory {
                source_notices: Vec::new(),
                notes: Vec::new(),
                events: vec![crate::WorkGraphSnapshotEvent {
                    kind: "checkpointed".into(),
                    work_revision: 2,
                    occurred_at: at(10),
                    reason: Some("OldSecretX".into()),
                    lifecycle: None,
                    related_work_id: None,
                    related_work_revision: None,
                    actor: actor("runner-a"),
                    completion_checkpoint: true,
                    completion_episode: Some(7),
                }],
                completion: Some(crate::WorkGraphSnapshotCompletion {
                    summary: "CleanY".into(),
                    completed_at: at(10),
                    actor: actor("runner-a"),
                    shared_text_revision: false,
                    completion_episode: Some(0),
                }),
            }),
        },
    };
    snap_a2.body.records.push(carried_record);
    snap_a2.body.summary.section_counts.records = snap_a2.body.records.len();
    snap_a2.manifest.summary = snap_a2.body.summary.clone();
    snap_a2.manifest.body_sha256 = crate::CanonicalObject::freeze(&snap_a2.body)
        .unwrap()
        .key()
        .clone();
    let mut store_a2 = SqliteStore::open_in_memory().unwrap();
    store_a2
        .load_work_graph_snapshot(
            &project_id,
            &actor("loader-a2"),
            &serde_json::to_vec(&snap_a2).unwrap(),
            false,
            at(13),
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    let loaded_a2 =
        crate::storage::graph_snapshot::restored_records_on(&store_a2.connection, item_a.work_id)
            .unwrap();
    assert_eq!(loaded_a2.len(), 2);
    let (gen1_a2_id, _, _) = &loaded_a2[1];
    let gen1_a2_bytes: Vec<u8> = store_a2
        .connection
        .query_row(
            "SELECT canonical_json FROM objects WHERE object_id = ?1",
            [gen1_a2_id.as_str()],
            |row| row.get(0),
        )
        .unwrap();
    let gen1_a2_env = crate::task_sync::evidence::RecordEnvelope::from_canonical(
        origin_a.clone(),
        gen1_a2_id.clone(),
        crate::task_sync::evidence::RecordKind::WorkRestoredRecord.as_str(),
        gen1_a2_bytes,
    )
    .unwrap();
    assert!(
        super::super::disclosure::validate(
            &store_a2.connection,
            &profile,
            std::iter::once(&gen1_a2_env),
            &std::collections::BTreeMap::new(),
        )
        .is_err(),
        "graph-loaded local layer with unbound checkpoint ordinal Some(7) carrying OldSecretX must be refused"
    );
    let mut probe_a2 = super::super::disclosure::ClosureProbeState::default();
    assert!(
        super::super::disclosure::closure_contains_superseded_completion(
            &store_a2.connection,
            &origin_a,
            gen1_a2_id,
            &mut probe_a2,
        )
        .unwrap(),
        "closure probe must withhold graph-loaded local layer with unbound checkpoint ordinal Some(7)"
    );

    // Part B: Colliding cross-host episode ordinals with different (completed_at, actor) keys.
    // Local Episode 0 (at(10), runner-a) corrected "SharedX" -> "CleanY".
    // Local Episode 1 (at(20), runner-b) still holds "SharedX" live.
    // A peer record for Episode 1 uses host-local ordinal 0 on its completion/checkpoint.
    // Verified completion identity `(at(20), runner-b)` must map it to local Episode 1
    // (`NotSuperseded`), and a bare checkpoint carrying ordinal 0 without completion identity
    // must return `Unresolved` rather than falsely withholding under local Episode 0.
    let mut snap_b = snap_a.document.clone();
    {
        let crate::WorkGraphSnapshotRecordPayload::Native { history } =
            &mut snap_b.body.records[0].payload
        else {
            panic!("expected native payload");
        };
        history.events.clear();
        history.events.push(crate::WorkGraphSnapshotEvent {
            kind: "shared_completion_text".into(),
            work_revision: 1,
            occurred_at: at(10),
            reason: Some("SharedX".into()),
            lifecycle: None,
            related_work_id: None,
            related_work_revision: None,
            actor: actor("runner-a"),
            completion_checkpoint: false,
            completion_episode: Some(0),
        });
        history.events.push(crate::WorkGraphSnapshotEvent {
            kind: "shared_completion_text".into(),
            work_revision: 1,
            occurred_at: at(10),
            reason: Some("CleanY".into()),
            lifecycle: None,
            related_work_id: None,
            related_work_revision: None,
            actor: actor("runner-a"),
            completion_checkpoint: false,
            completion_episode: Some(0),
        });
        history.events.push(crate::WorkGraphSnapshotEvent {
            kind: "reopened".into(),
            work_revision: 2,
            occurred_at: at(15),
            reason: Some("Reopen for second episode".into()),
            lifecycle: None,
            related_work_id: None,
            related_work_revision: None,
            actor: actor("planner"),
            completion_checkpoint: false,
            completion_episode: None,
        });
        history.events.push(crate::WorkGraphSnapshotEvent {
            kind: "shared_completion_text".into(),
            work_revision: 2,
            occurred_at: at(20),
            reason: Some("SharedX".into()),
            lifecycle: None,
            related_work_id: None,
            related_work_revision: None,
            actor: actor("runner-b"),
            completion_checkpoint: false,
            completion_episode: Some(1),
        });
        history.completion = Some(crate::WorkGraphSnapshotCompletion {
            summary: "SharedX".into(),
            completed_at: at(20),
            actor: actor("runner-b"),
            shared_text_revision: false,
            completion_episode: Some(1),
        });
    }
    snap_b.manifest.summary = snap_b.body.summary.clone();
    snap_b.manifest.body_sha256 = crate::CanonicalObject::freeze(&snap_b.body)
        .unwrap()
        .key()
        .clone();
    let mut store_b = SqliteStore::open_in_memory().unwrap();
    store_b
        .load_work_graph_snapshot(
            &project_id,
            &actor("loader-b"),
            &serde_json::to_vec(&snap_b).unwrap(),
            false,
            at(21),
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    let info_b = crate::storage::work::task_sync::shared::work_disclosure_supersession(
        &store_b.connection,
        item_a.work_id,
    )
    .unwrap();
    let base_b =
        crate::storage::graph_snapshot::restored_records_on(&store_b.connection, item_a.work_id)
            .unwrap()[0]
            .2
            .clone();

    let colliding_cp_event = crate::WorkGraphSnapshotEvent {
        kind: "checkpointed".into(),
        work_revision: 1,
        occurred_at: at(19),
        reason: Some("SharedX".into()),
        lifecycle: None,
        related_work_id: None,
        related_work_revision: None,
        actor: actor("runner-b"),
        completion_checkpoint: true,
        completion_episode: Some(0),
    };
    let mut colliding_peer_rec = base_b.clone();
    colliding_peer_rec.item.title = "Peer episode 1 using colliding ordinal 0".into();
    colliding_peer_rec.history.events = vec![colliding_cp_event.clone()];
    colliding_peer_rec.history.completion = Some(crate::WorkGraphSnapshotCompletion {
        summary: "SharedX".into(),
        completed_at: at(20),
        actor: actor("runner-b"),
        shared_text_revision: false,
        completion_episode: Some(0),
    });
    let colliding_peer_obj = crate::CanonicalObject::mint(&colliding_peer_rec).unwrap();
    let colliding_peer_id = colliding_peer_obj.key().clone();
    let colliding_peer_prov =
        crate::storage::work::task_sync::shared::RestoredRecordProvenance::build(
            &colliding_peer_rec,
        );
    assert_eq!(
        info_b.classify_restored_checkpoint_supersession_in_restored_record(
            &colliding_peer_id,
            &colliding_peer_rec,
            &colliding_peer_prov,
            0,
            &colliding_cp_event,
        ),
        crate::storage::work::task_sync::shared::RestoredMarkerSupersession::NotSuperseded,
        "peer checkpoint with colliding ordinal 0 must resolve by (at(20), runner-b) completion identity to live Episode 1"
    );
    let colliding_peer_env = crate::task_sync::evidence::RecordEnvelope::from_canonical(
        origin_a.clone(),
        colliding_peer_id,
        crate::task_sync::evidence::RecordKind::WorkRestoredRecord.as_str(),
        colliding_peer_obj.bytes().to_vec(),
    )
    .unwrap();
    super::super::disclosure::validate(
        &store_b.connection,
        &profile,
        std::iter::once(&colliding_peer_env),
        &std::collections::BTreeMap::new(),
    )
    .expect("peer Episode 1 record with colliding ordinal 0 must pass disclosure validation");

    let mut bare_colliding_rec = colliding_peer_rec.clone();
    bare_colliding_rec.item.title = "Peer bare colliding ordinal 0 checkpoint".into();
    bare_colliding_rec.history.completion = None;
    let bare_colliding_obj = crate::CanonicalObject::mint(&bare_colliding_rec).unwrap();
    let bare_colliding_id = bare_colliding_obj.key().clone();
    let bare_colliding_prov =
        crate::storage::work::task_sync::shared::RestoredRecordProvenance::build(
            &bare_colliding_rec,
        );
    assert_eq!(
        info_b.classify_restored_checkpoint_supersession_in_restored_record(
            &bare_colliding_id,
            &bare_colliding_rec,
            &bare_colliding_prov,
            0,
            &colliding_cp_event,
        ),
        crate::storage::work::task_sync::shared::RestoredMarkerSupersession::Unresolved,
        "bare foreign checkpoint with colliding ordinal 0 and no completion identity must return Unresolved, not Superseded"
    );

    // Part C: Wide tagged foreign record (N = 400 distinct tagged `(segment, occurred_at, actor)`
    // keys) builds hash/vector provenance in a single O(E) pass during both validate and probe.
    let wide_n = 400usize;
    let mut wide_tagged_rec = base_b;
    wide_tagged_rec.item.title = "Wide tagged peer record".into();
    wide_tagged_rec.history.completion = None;
    wide_tagged_rec.history.events = (0..wide_n)
        .map(|idx| crate::WorkGraphSnapshotEvent {
            kind: "shared_completion_text".into(),
            work_revision: 2,
            occurred_at: at(100 + i64::try_from(idx).unwrap()),
            reason: Some("CleanY".into()),
            lifecycle: None,
            related_work_id: None,
            related_work_revision: None,
            actor: actor(&format!("peer-tag-{idx}")),
            completion_checkpoint: false,
            completion_episode: Some(1),
        })
        .collect();
    let wide_tagged_obj = crate::CanonicalObject::mint(&wide_tagged_rec).unwrap();
    let wide_tagged_id = wide_tagged_obj.key().clone();
    let wide_tagged_env = crate::task_sync::evidence::RecordEnvelope::from_canonical(
        origin_a.clone(),
        wide_tagged_id.clone(),
        crate::task_sync::evidence::RecordKind::WorkRestoredRecord.as_str(),
        wide_tagged_obj.bytes().to_vec(),
    )
    .unwrap();
    crate::storage::work::task_sync::shared::RESTORED_PROVENANCE_EVENT_VISITS.with(|v| v.set(0));
    super::super::disclosure::validate(
        &store_b.connection,
        &profile,
        std::iter::once(&wide_tagged_env),
        &std::collections::BTreeMap::new(),
    )
    .expect("wide tagged peer record with clean summaries must pass disclosure");
    assert_eq!(
        crate::storage::work::task_sync::shared::RESTORED_PROVENANCE_EVENT_VISITS
            .with(std::cell::Cell::get),
        wide_n
    );
    store_b
        .connection
        .execute(
            "INSERT INTO objects(object_id, object_kind, canonical_json) VALUES (?1, ?2, ?3)",
            rusqlite::params![
                wide_tagged_id.as_str(),
                crate::task_sync::evidence::RecordKind::WorkRestoredRecord.as_str(),
                wide_tagged_obj.bytes(),
            ],
        )
        .unwrap();
    let mut probe_b = super::super::disclosure::ClosureProbeState::default();
    crate::storage::work::task_sync::shared::RESTORED_PROVENANCE_EVENT_VISITS.with(|v| v.set(0));
    assert!(
        !super::super::disclosure::closure_contains_superseded_completion(
            &store_b.connection,
            &origin_a,
            &wide_tagged_id,
            &mut probe_b,
        )
        .unwrap()
    );
    assert_eq!(
        crate::storage::work::task_sync::shared::RESTORED_PROVENANCE_EVENT_VISITS
            .with(std::cell::Cell::get),
        wide_n
    );

    // Part D: Duplicated `(completed_at, actor)` key collision where Episode 0 corrected
    // `"DupOldX" -> "DupCleanY"`, Episode 1 holds unrelated live text `"DupLiveZ"` under
    // the EXACT SAME `(at(10), runner-a)`, AND an unrelated Episode 2 at a DIFFERENT
    // `(at(30), runner-c)` still holds `"DupOldX"` live.
    // A foreign peer record for Episode 0 using colliding peer ordinal `1` on
    // (a) `history.completion`, (b) `shared_completion_text` marker, or (c) `completion_checkpoint`
    // MUST NOT bind to local Episode 1 and MUST NOT lose its `(at(10), runner-a)` completion key
    // to task-wide live `"DupOldX"` from Episode 2 — all three must classify `Superseded`,
    // fail `disclosure::validate`, and be withheld by `closure_contains_superseded_completion`.
    // Meanwhile, (d) a foreign checkpoint whose segment completion key `(at(99), runner-unknown)`
    // matches NO local episode must classify `NotSuperseded` and pass disclosure rather than
    // being wrongly withheld by task-wide superseded summaries.
    let mut snap_d = snap_a.document.clone();
    {
        let crate::WorkGraphSnapshotRecordPayload::Native { history } =
            &mut snap_d.body.records[0].payload
        else {
            panic!("expected native payload");
        };
        history.events.clear();
        history.events.push(crate::WorkGraphSnapshotEvent {
            kind: "shared_completion_text".into(),
            work_revision: 1,
            occurred_at: at(10),
            reason: Some("DupOldX".into()),
            lifecycle: None,
            related_work_id: None,
            related_work_revision: None,
            actor: actor("runner-a"),
            completion_checkpoint: false,
            completion_episode: Some(0),
        });
        history.events.push(crate::WorkGraphSnapshotEvent {
            kind: "shared_completion_text".into(),
            work_revision: 1,
            occurred_at: at(10),
            reason: Some("DupCleanY".into()),
            lifecycle: None,
            related_work_id: None,
            related_work_revision: None,
            actor: actor("runner-a"),
            completion_checkpoint: false,
            completion_episode: Some(0),
        });
        history.events.push(crate::WorkGraphSnapshotEvent {
            kind: "reopened".into(),
            work_revision: 2,
            occurred_at: at(10),
            reason: Some("Reopen for same-key episode 1".into()),
            lifecycle: None,
            related_work_id: None,
            related_work_revision: None,
            actor: actor("planner"),
            completion_checkpoint: false,
            completion_episode: None,
        });
        history.events.push(crate::WorkGraphSnapshotEvent {
            kind: "shared_completion_text".into(),
            work_revision: 2,
            occurred_at: at(10),
            reason: Some("DupLiveZ".into()),
            lifecycle: None,
            related_work_id: None,
            related_work_revision: None,
            actor: actor("runner-a"),
            completion_checkpoint: false,
            completion_episode: Some(1),
        });
        history.events.push(crate::WorkGraphSnapshotEvent {
            kind: "reopened".into(),
            work_revision: 3,
            occurred_at: at(25),
            reason: Some("Reopen for unrelated episode 2 keeping DupOldX live".into()),
            lifecycle: None,
            related_work_id: None,
            related_work_revision: None,
            actor: actor("planner"),
            completion_checkpoint: false,
            completion_episode: None,
        });
        history.events.push(crate::WorkGraphSnapshotEvent {
            kind: "shared_completion_text".into(),
            work_revision: 3,
            occurred_at: at(30),
            reason: Some("DupOldX".into()),
            lifecycle: None,
            related_work_id: None,
            related_work_revision: None,
            actor: actor("runner-c"),
            completion_checkpoint: false,
            completion_episode: Some(2),
        });
        history.completion = Some(crate::WorkGraphSnapshotCompletion {
            summary: "DupOldX".into(),
            completed_at: at(30),
            actor: actor("runner-c"),
            shared_text_revision: false,
            completion_episode: Some(2),
        });
    }
    snap_d.manifest.summary = snap_d.body.summary.clone();
    snap_d.manifest.body_sha256 = crate::CanonicalObject::freeze(&snap_d.body)
        .unwrap()
        .key()
        .clone();
    let mut store_d = SqliteStore::open_in_memory().unwrap();
    store_d
        .load_work_graph_snapshot(
            &project_id,
            &actor("loader-d"),
            &serde_json::to_vec(&snap_d).unwrap(),
            false,
            at(22),
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    let base_d =
        crate::storage::graph_snapshot::restored_records_on(&store_d.connection, item_a.work_id)
            .unwrap()[0]
            .2
            .clone();

    // (a) Foreign completion carrying DupOldX with colliding peer ordinal 1.
    let mut dup_comp_rec = base_d.clone();
    dup_comp_rec.item.title = "Dup-key colliding ordinal 1 completion".into();
    dup_comp_rec.history.events.clear();
    dup_comp_rec.history.completion = Some(crate::WorkGraphSnapshotCompletion {
        summary: "DupOldX".into(),
        completed_at: at(10),
        actor: actor("runner-a"),
        shared_text_revision: false,
        completion_episode: Some(1),
    });
    // (b) Foreign shared_completion_text marker carrying DupOldX with colliding peer ordinal 1.
    let mut dup_marker_rec = base_d.clone();
    dup_marker_rec.item.title = "Dup-key colliding ordinal 1 marker".into();
    dup_marker_rec.history.completion = None;
    dup_marker_rec.history.events = vec![crate::WorkGraphSnapshotEvent {
        kind: "shared_completion_text".into(),
        work_revision: 1,
        occurred_at: at(10),
        reason: Some("DupOldX".into()),
        lifecycle: None,
        related_work_id: None,
        related_work_revision: None,
        actor: actor("runner-a"),
        completion_checkpoint: false,
        completion_episode: Some(1),
    }];
    // (c) Foreign checkpoint carrying DupOldX tagged 1 alongside completion DupCleanY tagged 1.
    let mut dup_cp_rec = base_d.clone();
    dup_cp_rec.item.title = "Dup-key colliding ordinal 1 checkpoint".into();
    dup_cp_rec.history.events = vec![crate::WorkGraphSnapshotEvent {
        kind: "checkpointed".into(),
        work_revision: 1,
        occurred_at: at(9),
        reason: Some("DupOldX".into()),
        lifecycle: None,
        related_work_id: None,
        related_work_revision: None,
        actor: actor("runner-a"),
        completion_checkpoint: true,
        completion_episode: Some(1),
    }];
    dup_cp_rec.history.completion = Some(crate::WorkGraphSnapshotCompletion {
        summary: "DupCleanY".into(),
        completed_at: at(10),
        actor: actor("runner-a"),
        shared_text_revision: false,
        completion_episode: Some(1),
    });

    let mut probe_d = super::super::disclosure::ClosureProbeState::default();
    for (label, rec) in [
        ("completion", dup_comp_rec),
        ("marker", dup_marker_rec),
        ("checkpoint", dup_cp_rec),
    ] {
        let obj = crate::CanonicalObject::mint(&rec).unwrap();
        let id = obj.key().clone();
        let env = crate::task_sync::evidence::RecordEnvelope::from_canonical(
            origin_a.clone(),
            id.clone(),
            crate::task_sync::evidence::RecordKind::WorkRestoredRecord.as_str(),
            obj.bytes().to_vec(),
        )
        .unwrap();
        assert!(
            super::super::disclosure::validate(
                &store_d.connection,
                &profile,
                std::iter::once(&env),
                &std::collections::BTreeMap::new(),
            )
            .is_err(),
            "duplicated-key foreign {label} with colliding peer ordinal 1 carrying DupOldX must be refused even when Episode 2 at another key keeps DupOldX live"
        );
        store_d
            .connection
            .execute(
                "INSERT INTO objects(object_id, object_kind, canonical_json) VALUES (?1, ?2, ?3)",
                rusqlite::params![
                    id.as_str(),
                    crate::task_sync::evidence::RecordKind::WorkRestoredRecord.as_str(),
                    obj.bytes(),
                ],
            )
            .unwrap();
        assert!(
            super::super::disclosure::closure_contains_superseded_completion(
                &store_d.connection,
                &origin_a,
                &id,
                &mut probe_d,
            )
            .unwrap(),
            "closure probe must withhold duplicated-key foreign {label} with colliding peer ordinal 1 carrying DupOldX"
        );
    }

    // (d) Foreign checkpoint whose segment completion key `(at(99), runner-unknown)` matches
    // no local episode must classify `NotSuperseded` and pass disclosure rather than falling
    // back to task-wide superseded summaries.
    let mut unknown_key_cp_rec = base_d;
    unknown_key_cp_rec.item.title = "Unknown-key foreign checkpoint".into();
    unknown_key_cp_rec.history.events = vec![crate::WorkGraphSnapshotEvent {
        kind: "checkpointed".into(),
        work_revision: 4,
        occurred_at: at(98),
        reason: Some("DupOldX".into()),
        lifecycle: None,
        related_work_id: None,
        related_work_revision: None,
        actor: actor("runner-unknown"),
        completion_checkpoint: true,
        completion_episode: Some(0),
    }];
    unknown_key_cp_rec.history.completion = Some(crate::WorkGraphSnapshotCompletion {
        summary: "DupOldX".into(),
        completed_at: at(99),
        actor: actor("runner-unknown"),
        shared_text_revision: false,
        completion_episode: Some(0),
    });
    let unknown_key_obj = crate::CanonicalObject::mint(&unknown_key_cp_rec).unwrap();
    let unknown_key_id = unknown_key_obj.key().clone();
    let unknown_key_prov = crate::storage::work::task_sync::shared::RestoredRecordProvenance::build(
        &unknown_key_cp_rec,
    );
    let info_d = crate::storage::work::task_sync::shared::work_disclosure_supersession(
        &store_d.connection,
        item_a.work_id,
    )
    .unwrap();
    assert_eq!(
        info_d.classify_restored_checkpoint_supersession_in_restored_record(
            &unknown_key_id,
            &unknown_key_cp_rec,
            &unknown_key_prov,
            0,
            &unknown_key_cp_rec.history.events[0],
        ),
        crate::storage::work::task_sync::shared::RestoredMarkerSupersession::NotSuperseded,
        "foreign checkpoint with an explicit segment completion key absent from local episodes must classify NotSuperseded"
    );
    let unknown_key_env = crate::task_sync::evidence::RecordEnvelope::from_canonical(
        origin_a.clone(),
        unknown_key_id.clone(),
        crate::task_sync::evidence::RecordKind::WorkRestoredRecord.as_str(),
        unknown_key_obj.bytes().to_vec(),
    )
    .unwrap();
    super::super::disclosure::validate(
        &store_d.connection,
        &profile,
        std::iter::once(&unknown_key_env),
        &std::collections::BTreeMap::new(),
    )
    .expect("foreign checkpoint with unknown explicit completion key must pass disclosure");
    store_d
        .connection
        .execute(
            "INSERT INTO objects(object_id, object_kind, canonical_json) VALUES (?1, ?2, ?3)",
            rusqlite::params![
                unknown_key_id.as_str(),
                crate::task_sync::evidence::RecordKind::WorkRestoredRecord.as_str(),
                unknown_key_obj.bytes(),
            ],
        )
        .unwrap();
    assert!(
        !super::super::disclosure::closure_contains_superseded_completion(
            &store_d.connection,
            &origin_a,
            &unknown_key_id,
            &mut probe_d,
        )
        .unwrap(),
        "closure probe must not withhold foreign checkpoint with unknown explicit completion key"
    );
}
