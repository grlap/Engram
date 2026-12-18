//! One export or import at a time on a data worktree, and an export
//! interrupted after recording its head: finished by the next export or
//! import over the folder it was planned against, refused over a folder that
//! changed since. Unowned journals are left for explicit operator recovery.

use std::{collections::BTreeMap, fs};

use super::task_sync_folder_counts::{Exchange, counted_queries, profile, run};
use crate::task_sync::directory::{ExportParent, FolderWrite};

fn now() -> chrono::DateTime<chrono::Utc> {
    super::task_sync_folder_counts::fixture_now()
}

fn add_local_observation(
    exchange: &Exchange,
    id: crate::WorkId,
    key: &str,
    text: &str,
) -> crate::ObjectId {
    let mut store = crate::SqliteStore::open(exchange.a.database()).unwrap();
    let item = store.get_work_item(id).unwrap();
    store
        .record_work_observation(
            &crate::domain::RecordWorkObservationRequest {
                status: false,
                project_id: item.project_id.clone(),
                work_id: id,
                expected_work_revision: item.revision,
                session_id: crate::SessionId("observer".into()),
                summary: text.into(),
                refs: Vec::new(),
                actor: crate::domain::non_holder_note_actor(crate::ActorContext {
                    actor_id: "observer".into(),
                    actor_kind: "test_agent".into(),
                    assurance: crate::domain::AssuranceLevel::Asserted,
                    run_id: None,
                    session_id: Some(crate::SessionId("observer".into())),
                    source_tool: None,
                    source_skill: None,
                    provenance_chain: Vec::new(),
                    reason: "Record observation".into(),
                }),
                idempotency_key: key.into(),
                recorded_at: now(),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap()
        .evidence
}

#[test]
fn incremental_import_refuses_ambiguous_removal_of_partially_published_note() {
    use crate::task_sync::progress::ExportProfile;
    let exchange = Exchange::unborn(0);
    let id = exchange.a.add("partial publication");
    let service = &exchange.a.service;
    let profile = ExportProfile {
        include_notes: true,
        origin_machine: Some("host-a".into()),
    };
    service
        .export_task_sync_data_folder(&exchange.data(), &profile, false, None, now())
        .unwrap();
    exchange.commit("Publish initial task");
    service
        .import_task_sync_data_folder(&exchange.data(), None, false, false, None, now())
        .unwrap();
    let note = add_local_observation(&exchange, id, "partial-note", "Partially published note");
    service
        .export_task_sync_data_folder(&exchange.data(), &profile, false, None, now())
        .unwrap();
    discard_journal_for_legacy_fixture(&exchange, service);
    let path = exchange
        .data()
        .checkout
        .join(format!(".engram/tasks/{}.json", id.0));
    let mut task: crate::task_sync::TaskDocument =
        crate::task_sync::parse(&fs::read(&path).unwrap()).unwrap();
    task.title = "Peer title at publication".into();
    fs::write(&path, crate::task_sync::pretty(&task).unwrap()).unwrap();
    exchange.commit("Commit note with peer title");
    let compared_commit = exchange.data().head_commit().unwrap().to_owned();
    let compared_task = task.clone();
    let claim = exchange.a.claim(id, now());
    let before_held = service.task_sync_folder_head(&profile, now()).unwrap();
    let held = service
        .import_task_sync_data_folder(&exchange.data(), None, false, false, None, now())
        .unwrap_err();
    assert!(
        format!("{held:#}").contains("unconfirmed local note"),
        "{held:#}"
    );
    assert_eq!(
        service.task_sync_folder_head(&profile, now()).unwrap(),
        before_held
    );
    exchange.a.release(&claim, now());
    task.notes.retain(|candidate| candidate.id != note);
    fs::write(&path, crate::task_sync::pretty(&task).unwrap()).unwrap();
    exchange.commit("Remove published note");
    let before = service.task_sync_folder_head(&profile, now()).unwrap();
    let resolution = crate::task_sync::folder_resolution::TaskTextResolution {
        resolved_commit: exchange.data().head_commit().unwrap().to_owned(),
        overlaps: vec![crate::task_sync::folder_resolution::TaskTextOverlap {
            task: id,
            incoming_commit: compared_commit,
            base: None,
            local: None,
            incoming: Some(compared_task),
        }],
    };
    let resolved_error = service
        .import_task_sync_data_folder_with_resolution(
            &exchange.data(),
            None,
            false,
            false,
            None,
            Some(&resolution),
            now(),
        )
        .unwrap_err();
    assert!(
        format!("{resolved_error:#}").contains("unconfirmed local note"),
        "{resolved_error:#}"
    );
    assert_eq!(
        service.task_sync_folder_head(&profile, now()).unwrap(),
        before
    );
    let error = service
        .import_task_sync_data_folder(&exchange.data(), None, false, false, None, now())
        .unwrap_err();
    assert!(
        format!("{error:#}").contains("unconfirmed local note"),
        "{error:#}"
    );
    assert_eq!(
        service.task_sync_folder_head(&profile, now()).unwrap(),
        before
    );
}

#[test]
fn incremental_import_admits_unchanged_partially_published_note() {
    use crate::task_sync::progress::ExportProfile;
    let exchange = Exchange::unborn(0);
    let id = exchange.a.add("unchanged partial publication");
    let service = &exchange.a.service;
    let profile = ExportProfile {
        include_notes: true,
        origin_machine: Some("host-a".into()),
    };
    service
        .export_task_sync_data_folder(&exchange.data(), &profile, false, None, now())
        .unwrap();
    exchange.commit("Publish initial task");
    service
        .import_task_sync_data_folder(&exchange.data(), None, false, false, None, now())
        .unwrap();
    let note = add_local_observation(&exchange, id, "unchanged-note", "Shared note");
    service
        .export_task_sync_data_folder(&exchange.data(), &profile, false, None, now())
        .unwrap();
    discard_journal_for_legacy_fixture(&exchange, service);
    let path = exchange
        .data()
        .checkout
        .join(format!(".engram/tasks/{}.json", id.0));
    let task: crate::task_sync::TaskDocument =
        crate::task_sync::parse(&fs::read(&path).unwrap()).unwrap();
    fs::write(&path, serde_json::to_vec(&task).unwrap()).unwrap();
    exchange.commit("Publish same task with different formatting");
    service
        .import_task_sync_data_folder(&exchange.data(), None, false, false, None, now())
        .unwrap();
    assert!(
        crate::SqliteStore::open(exchange.a.database())
            .unwrap()
            .task_sync_note_was_admitted(&crate::ProjectId("folder-counts".into()), id, &note)
            .unwrap()
    );
}

#[test]
fn incremental_import_ignores_repaired_malformed_history_after_exact_export() {
    use crate::task_sync::progress::ExportProfile;
    let exchange = Exchange::unborn(0);
    let id = exchange.a.add("malformed history");
    let service = &exchange.a.service;
    let profile = ExportProfile {
        include_notes: true,
        origin_machine: Some("host-a".into()),
    };
    service
        .export_task_sync_data_folder(&exchange.data(), &profile, false, None, now())
        .unwrap();
    exchange.commit("Publish initial task");
    service
        .import_task_sync_data_folder(&exchange.data(), None, false, false, None, now())
        .unwrap();
    add_local_observation(&exchange, id, "history-note", "Published history note");
    service
        .export_task_sync_data_folder(&exchange.data(), &profile, false, None, now())
        .unwrap();
    exchange.commit("Publish exact local export");
    discard_journal_for_legacy_fixture(&exchange, service);
    let path = exchange
        .data()
        .checkout
        .join(format!(".engram/tasks/{}.json", id.0));
    let mut task: crate::task_sync::TaskDocument =
        crate::task_sync::parse(&fs::read(&path).unwrap()).unwrap();
    fs::write(&path, b"{").unwrap();
    exchange.commit("Temporary malformed task");
    task.title = "Repaired peer title".into();
    fs::write(&path, crate::task_sync::pretty(&task).unwrap()).unwrap();
    exchange.commit("Repair task");
    service
        .import_task_sync_data_folder(&exchange.data(), None, false, false, None, now())
        .unwrap();
    assert_eq!(
        crate::SqliteStore::open(exchange.a.database())
            .unwrap()
            .get_work_item(id)
            .unwrap()
            .title,
        "Repaired peer title"
    );
}

#[test]
fn incremental_import_ignores_repaired_malformed_history_without_exact_export() {
    use crate::task_sync::progress::ExportProfile;
    let exchange = Exchange::unborn(0);
    let id = exchange.a.add("unpublished malformed history");
    let service = &exchange.a.service;
    let profile = ExportProfile {
        include_notes: true,
        origin_machine: Some("host-a".into()),
    };
    service
        .export_task_sync_data_folder(&exchange.data(), &profile, false, None, now())
        .unwrap();
    exchange.commit("Publish initial task");
    service
        .import_task_sync_data_folder(&exchange.data(), None, false, false, None, now())
        .unwrap();
    add_local_observation(&exchange, id, "unpublished-history-note", "Local note");
    service
        .export_task_sync_data_folder(&exchange.data(), &profile, false, None, now())
        .unwrap();
    discard_journal_for_legacy_fixture(&exchange, service);
    let path = exchange
        .data()
        .checkout
        .join(format!(".engram/tasks/{}.json", id.0));
    let mut task: crate::task_sync::TaskDocument =
        crate::task_sync::parse(&fs::read(&path).unwrap()).unwrap();
    fs::write(&path, b"{").unwrap();
    exchange.commit("Temporary malformed task");
    task.title = "Repaired peer title".into();
    fs::write(&path, crate::task_sync::pretty(&task).unwrap()).unwrap();
    exchange.commit("Repair unpublished task");
    let claim = exchange.a.claim(id, now());
    let error = service
        .import_task_sync_data_folder(&exchange.data(), None, false, false, None, now())
        .unwrap_err();
    assert!(
        format!("{error:#}").contains("unconfirmed local note"),
        "{error:#}"
    );
    exchange.a.release(&claim, now());
    service
        .import_task_sync_data_folder(&exchange.data(), None, false, false, None, now())
        .unwrap();
    assert_eq!(
        crate::SqliteStore::open(exchange.a.database())
            .unwrap()
            .get_work_item(id)
            .unwrap()
            .title,
        "Repaired peer title"
    );
}

#[cfg(windows)]
#[test]
fn interrupted_first_export_with_unknown_note_removal_refuses_without_writes() {
    use crate::task_sync::{
        directory::{DestinationBasis, read_folder_basis},
        progress::ExportProfile,
    };
    let exchange = Exchange::unborn(0);
    let id = exchange.a.add("first export task");
    let service = &exchange.a.service;
    let profile = ExportProfile {
        include_notes: true,
        origin_machine: Some("host-a".into()),
    };
    let mut store = crate::SqliteStore::open(exchange.a.database()).unwrap();
    let item = store.get_work_item(id).unwrap();
    let note = store
        .record_work_observation(
            &crate::domain::RecordWorkObservationRequest {
                status: false,
                project_id: item.project_id.clone(),
                work_id: id,
                expected_work_revision: item.revision,
                session_id: crate::SessionId("observer".into()),
                summary: "Published before crash".into(),
                refs: Vec::new(),
                actor: crate::domain::non_holder_note_actor(crate::ActorContext {
                    actor_id: "observer".into(),
                    actor_kind: "test_agent".into(),
                    assurance: crate::domain::AssuranceLevel::Asserted,
                    run_id: None,
                    session_id: Some(crate::SessionId("observer".into())),
                    source_tool: None,
                    source_skill: None,
                    provenance_chain: Vec::new(),
                    reason: "Record observation".into(),
                }),
                idempotency_key: "first-note".into(),
                recorded_at: now(),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap()
        .evidence;
    drop(store);
    service
        .export_task_sync_data_folder(&exchange.data(), &profile, false, None, now())
        .unwrap();
    let mut pending = owned_write(service, &exchange.data()).unwrap();
    pending.published = false;
    pending.retain(&exchange.data()).unwrap();
    let basis = DestinationBasis::Recorded(Box::new(
        read_folder_basis(&exchange.data().checkout.join(".engram/project.json")).unwrap(),
    ));
    exchange.commit("Commit interrupted publication");
    let path = exchange
        .data()
        .checkout
        .join(format!(".engram/tasks/{}.json", id.0));
    let mut task: crate::task_sync::TaskDocument =
        crate::task_sync::parse(&fs::read(&path).unwrap()).unwrap();
    task.notes.retain(|candidate| candidate.id != note);
    fs::write(&path, crate::task_sync::pretty(&task).unwrap()).unwrap();
    exchange.commit("Resolve note removal");
    let before = service.task_sync_folder_head(&profile, now()).unwrap();
    {
        let delayed =
            crate::task_sync::git::PendingQuery::at("rev-list", std::time::Duration::from_secs(61));
        let error = service
            .import_task_sync_data_folder(&exchange.data(), Some(&basis), true, false, None, now())
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("cannot verify whether removed notes were published"),
            "{error:#}"
        );
        assert!(delayed.hits() > 0);
    }
    assert_eq!(
        service.task_sync_folder_head(&profile, now()).unwrap(),
        before
    );
    assert!(!owned_write(service, &exchange.data()).unwrap().published);
    service
        .import_task_sync_data_folder(&exchange.data(), Some(&basis), true, false, None, now())
        .unwrap();
    service
        .export_task_sync_data_folder(&exchange.data(), &profile, false, None, now())
        .unwrap();
    let exported: crate::task_sync::TaskDocument =
        crate::task_sync::parse(&fs::read(&path).unwrap()).unwrap();
    assert!(!exported.notes.iter().any(|candidate| candidate.id == note));
}

#[test]
fn optional_witness_limits_fall_back_but_invalid_data_still_fails() {
    use super::task_sync_folder_export::optional_git_witness;
    use crate::task_sync::git::QueryFailure;
    for failure in [QueryFailure::OutputLimit, QueryFailure::Deadline] {
        assert!(
            optional_git_witness::<()>(Err(failure.into()))
                .unwrap()
                .is_none()
        );
    }
    assert!(optional_git_witness::<()>(Err(anyhow::anyhow!("invalid witness"))).is_err());
    assert_eq!(optional_git_witness(Ok(Some(17))).unwrap(), Some(17));
}

#[cfg(windows)]
#[test]
fn optional_real_git_witness_deadlines_fall_back() {
    use super::task_sync_folder_export::optional_git_witness;
    use crate::task_sync::git::PendingQuery;
    use std::time::Duration;

    let exchange = Exchange::unborn(0);
    exchange.a.add("deadline task");
    exchange
        .a
        .service
        .export_task_sync_data_folder(&exchange.data(), &profile(), false, None, now())
        .unwrap();
    exchange.commit("Initial task");
    let data = exchange.data();
    let tip = data.head_commit().unwrap();
    let project = &exchange.a.service.project_id;
    {
        let delayed = PendingQuery::at("cat-file", Duration::from_secs(61));
        let result = crate::task_sync::git::matches_export_commit(
            &data.checkout,
            project,
            None,
            tip,
            &BTreeMap::new(),
            Duration::from_secs(60),
        )
        .map(Some);
        assert!(optional_git_witness(result).unwrap().is_none());
        assert!(delayed.hits() > 0);
    }
    {
        let delayed = PendingQuery::at("rev-parse", Duration::from_secs(61));
        let result = crate::task_sync::git::read_task_snapshot_bounded(
            &data.checkout,
            project,
            tip,
            Duration::from_secs(60),
        )
        .map(Some);
        assert!(optional_git_witness(result).unwrap().is_none());
        assert!(delayed.hits() > 0);
    }
}

#[test]
fn missing_retained_parent_is_an_unavailable_witness() {
    let exchange = Exchange::unborn(0);
    exchange.a.add("recovery task");
    exchange
        .a
        .service
        .export_task_sync_data_folder(&exchange.data(), &profile(), false, None, now())
        .unwrap();
    exchange.commit("Initial task");
    let data = exchange.data();
    let tip = data.head_commit().unwrap();
    let absent = "1111111111111111111111111111111111111111";
    assert_eq!(
        super::task_sync_folder_export::first_commit_after_parent(
            &data.checkout,
            tip,
            Some(absent)
        )
        .unwrap(),
        None
    );
    assert_eq!(
        super::task_sync_folder_export::first_commit_after_parent(&data.checkout, tip, None)
            .unwrap()
            .as_deref(),
        Some(tip)
    );
}

#[test]
fn rebuild_accepts_removed_published_note_and_keeps_unpublished_note() {
    use crate::task_sync::{
        directory::{DestinationBasis, read_folder_basis},
        progress::ExportProfile,
    };
    let exchange = Exchange::unborn(0);
    let id = exchange.a.add("shared task");
    let service = &exchange.a.service;
    let profile = ExportProfile {
        include_notes: true,
        origin_machine: Some("host-a".into()),
    };
    service
        .export_task_sync_data_folder(&exchange.data(), &profile, false, None, now())
        .unwrap();
    exchange.commit("Publish initial task");
    service
        .import_task_sync_data_folder(&exchange.data(), None, false, false, None, now())
        .unwrap();
    let add_note = |key: &str, text: &str| {
        let mut store = crate::SqliteStore::open(exchange.a.database()).unwrap();
        let item = store.get_work_item(id).unwrap();
        store
            .record_work_observation(
                &crate::domain::RecordWorkObservationRequest {
                    status: false,
                    project_id: item.project_id.clone(),
                    work_id: id,
                    expected_work_revision: item.revision,
                    session_id: crate::SessionId("observer".into()),
                    summary: text.into(),
                    refs: Vec::new(),
                    actor: crate::domain::non_holder_note_actor(crate::ActorContext {
                        actor_id: "observer".into(),
                        actor_kind: "test_agent".into(),
                        assurance: crate::domain::AssuranceLevel::Asserted,
                        run_id: None,
                        session_id: Some(crate::SessionId("observer".into())),
                        source_tool: None,
                        source_skill: None,
                        provenance_chain: Vec::new(),
                        reason: "Record a local observation".into(),
                    }),
                    idempotency_key: key.into(),
                    recorded_at: now(),
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap()
            .evidence
    };
    let published = add_note("published-note", "Published note");
    service
        .export_task_sync_data_folder(&exchange.data(), &profile, false, None, now())
        .unwrap();
    let basis = DestinationBasis::Recorded(Box::new(
        read_folder_basis(&exchange.data().checkout.join(".engram/project.json")).unwrap(),
    ));
    exchange.commit("Publish the note");
    let unpublished = add_note("unpublished-note", "New local note");
    let path = exchange
        .data()
        .checkout
        .join(format!(".engram/tasks/{}.json", id.0));
    let mut task: crate::task_sync::TaskDocument =
        crate::task_sync::parse(&fs::read(&path).unwrap()).unwrap();
    task.notes.retain(|note| note.id != published);
    fs::write(&path, crate::task_sync::pretty(&task).unwrap()).unwrap();
    exchange.commit("Resolve removal of published note");
    let pending = owned_write(service, &exchange.data()).unwrap();
    assert!(
        super::task_sync_folder_export::unconfirmed_note_removal(
            &exchange.data(),
            &pending,
            |work, note| Ok(service.read_store_at(now())?.task_sync_note_was_admitted(
                &service.project_id,
                work,
                note
            )?)
        )
        .unwrap()
    );
    let before = service.task_sync_folder_head(&profile, now()).unwrap();
    #[cfg(windows)]
    {
        let delayed =
            crate::task_sync::git::PendingQuery::at("cat-file", std::time::Duration::from_secs(61));
        let error = service
            .import_task_sync_data_folder(&exchange.data(), Some(&basis), true, false, None, now())
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("cannot verify whether removed notes were published"),
            "{error:#}"
        );
        assert!(delayed.hits() > 0);
        assert_eq!(
            service.task_sync_folder_head(&profile, now()).unwrap(),
            before
        );
    }
    let preview = service
        .import_task_sync_data_folder(&exchange.data(), Some(&basis), true, true, None, now())
        .unwrap();
    assert!(preview.result.dry_run);
    assert_eq!(
        service.task_sync_folder_head(&profile, now()).unwrap(),
        before
    );
    let observed = exchange.data();
    let checkout = observed.checkout.clone();
    let mut moved = false;
    let result = crate::storage::with_writer_admission_test_policy(
        None,
        move || {
            if !moved {
                run(
                    &checkout,
                    &[
                        "commit",
                        "--allow-empty",
                        "-m",
                        "Move during complete import",
                    ],
                );
                moved = true;
            }
        },
        || service.import_task_sync_data_folder(&observed, Some(&basis), true, false, None, now()),
    );
    assert!(result.is_err());
    assert_eq!(
        service.task_sync_folder_head(&profile, now()).unwrap(),
        before
    );
    service
        .import_task_sync_data_folder(&exchange.data(), Some(&basis), true, false, None, now())
        .unwrap();
    assert!(
        !super::task_sync_folder_export::unconfirmed_note_removal(
            &exchange.data(),
            &pending,
            |work, note| Ok(service.read_store_at(now())?.task_sync_note_was_admitted(
                &service.project_id,
                work,
                note
            )?)
        )
        .unwrap()
    );
    let repeat = service
        .import_task_sync_data_folder(&exchange.data(), None, false, false, None, now())
        .unwrap();
    assert!(!repeat.result.changed);
    service
        .export_task_sync_data_folder(&exchange.data(), &profile, false, None, now())
        .unwrap();
    let task: crate::task_sync::TaskDocument =
        crate::task_sync::parse(&fs::read(&path).unwrap()).unwrap();
    assert!(!task.notes.iter().any(|note| note.id == published));
    assert!(task.notes.iter().any(|note| note.id == unpublished));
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

fn assert_rebuild_basis_required(error: &anyhow::Error) {
    assert!(
        matches!(
            error.downcast_ref::<crate::storage::StoreError>(),
            Some(crate::storage::StoreError::TaskSyncRefused {
                refusal: crate::task_sync::TaskSyncRefusal::CommitContextRequired,
                ..
            })
        ),
        "{error:#}"
    );
    assert!(
        error
            .to_string()
            .contains("--basis OWN_EXPORT/project.json")
    );
}

fn confirm_export(host: &super::task_sync_folder_counts::Host, exchange: &Exchange) {
    let receipt = host
        .service
        .export_task_sync_data_folder(&exchange.data(), &profile(), false, None, now())
        .unwrap();
    assert_eq!((receipt.route, receipt.written), ("unchanged", 0));
}

fn saved_export_basis(exchange: &Exchange) -> crate::task_sync::directory::DestinationBasis {
    let basis = crate::task_sync::directory::read_folder_basis(
        &exchange.checkout.join(".engram/project.json"),
    )
    .unwrap();
    crate::task_sync::directory::DestinationBasis::Recorded(Box::new(basis))
}

// Model a store with a Written head from before retained publication journals.
fn discard_journal_for_legacy_fixture(exchange: &Exchange, service: &super::LocalWorkService) {
    let data = exchange.data();
    assert!(owned_write(service, &data).is_some());
    let owner = service.folder_write_owner().unwrap();
    FolderWrite::discard(&data, Some(&owner)).unwrap();
}

#[test]
fn incremental_import_keeps_newer_local_activity_owed_to_export() {
    use crate::task_sync::{activity::ActivityState, directory, progress::ExportProfile};

    let (exchange, peer) = Exchange::with_peer(1);
    let id = exchange.ids()[0];
    let alias = ExportProfile {
        include_notes: false,
        origin_machine: Some("host-a".into()),
    };
    let claim = exchange.a.claim(id, now());
    exchange
        .a
        .service
        .export_task_sync_data_folder(&exchange.data(), &alias, false, None, now())
        .unwrap();
    exchange.commit("Publish started activity");
    for host in [&exchange.a, &peer] {
        host.service
            .import_task_sync_data_folder(&exchange.data(), None, false, false, None, now())
            .unwrap();
    }
    exchange.a.release(&claim, now());
    peer.rename(&[id], "peer edit");
    peer.service
        .export_task_sync_data_folder(&exchange.data(), &profile(), false, None, now())
        .unwrap();
    exchange.commit("Publish peer planning");
    let imported = exchange
        .a
        .service
        .import_task_sync_data_folder(&exchange.data(), None, false, false, None, now())
        .unwrap();
    assert_eq!(imported.route, "incremental");
    let exported = exchange
        .a
        .service
        .export_task_sync_data_folder(&exchange.data(), &alias, false, None, now())
        .unwrap();
    assert_eq!(exported.written, 1);
    let tree = directory::read_folder(&exchange.checkout.join(".engram")).unwrap();
    let notice = tree
        .tree
        .tasks
        .iter()
        .find(|task| task.id == id)
        .unwrap()
        .activity["host-a"]
        .values()
        .next()
        .unwrap();
    assert_eq!(notice.state, ActivityState::Released);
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

/// Each path's raw bytes as the folder holds it now.
fn preimages<'a>(
    folder: &std::path::Path,
    paths: impl Iterator<Item = &'a String>,
) -> BTreeMap<String, Option<Vec<u8>>> {
    paths
        .map(|path| (path.clone(), fs::read(folder.join(path)).ok()))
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
    confirm_export(a, &exchange);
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
    let mut before = owned_write(&a.service, &data).unwrap().before;
    exchange.git(&["restore", "--", ".engram"]);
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
        explicit_rebuild: false,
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
fn committed_bootstrap_refuses_executable_task_envelope_or_policy() {
    use crate::task_sync::{TaskSyncRefusal, directory::DestinationBasis};

    let exchange = Exchange::unborn(1);
    let service = &exchange.a.service;
    let task = exchange.ids()[0];
    crate::task_sync::directory::write_data_folder(&exchange.data(), &exchange.tree, &profile())
        .unwrap();
    exchange.git(&["config", "core.filemode", "false"]);
    exchange.git(&["add", "--", ".engram"]);

    let import = || {
        service.import_task_sync_data_folder(
            &exchange.data(),
            Some(&DestinationBasis::Empty),
            false,
            false,
            None,
            now(),
        )
    };

    for name in ["project.json", "task", ".gitignore", ".gitattributes"] {
        let path = if name == "task" {
            format!(".engram/tasks/{}.json", task.0)
        } else {
            format!(".engram/{name}")
        };
        let expected = if name == "project.json" {
            TaskSyncRefusal::MemoryExportBasisInvalid
        } else {
            TaskSyncRefusal::DestinationNotFile
        };
        if matches!(name, ".gitignore" | ".gitattributes") {
            fs::write(exchange.checkout.join(&path), "# Task sync policy\n").unwrap();
            exchange.git(&["add", "--", &path]);
        }
        exchange.git(&["update-index", "--chmod=+x", "--", &path]);
        exchange.git(&["commit", "-m", "Publish an executable folder file"]);

        let refused = import().unwrap_err();
        assert_refused(&refused, expected, &path);
        assert!(
            service
                .task_sync_folder_head(&profile(), now())
                .unwrap()
                .is_none()
        );

        exchange.git(&["update-index", "--chmod=-x", "--", &path]);
    }

    exchange.git(&["commit", "-m", "Publish the ordinary file mode"]);
    let imported = import().unwrap();
    assert_eq!(imported.route, "enrol");
    assert_eq!(imported.result.task_count, 1);
}

#[test]
fn committed_bootstrap_counts_git_task_bytes_with_a_crlf_checkout() {
    let exchange = Exchange::unborn(1);
    let service = &exchange.a.service;
    let task = exchange.ids()[0];
    let relative = format!(".engram/tasks/{}.json", task.0);
    crate::task_sync::directory::write_data_folder(&exchange.data(), &exchange.tree, &profile())
        .unwrap();
    exchange.commit("Publish planning with LF bytes");
    let git_bytes =
        u64::try_from(run(&exchange.checkout, &["show", &format!("HEAD:{relative}")]).len())
            .unwrap();
    checkout_crlf(&exchange, &[&relative]);
    assert!(
        fs::metadata(exchange.checkout.join(&relative))
            .unwrap()
            .len()
            > git_bytes
    );

    service
        .import_task_sync_data_folder(
            &exchange.data(),
            Some(&crate::task_sync::directory::DestinationBasis::Empty),
            false,
            false,
            None,
            now(),
        )
        .unwrap();
    let head = || {
        service
            .task_sync_folder_head(&profile(), now())
            .unwrap()
            .unwrap()
            .1
    };
    assert_eq!(head().import_basis().unwrap().task_bytes, git_bytes);

    fs::remove_file(exchange.checkout.join(&relative)).unwrap();
    exchange.commit("Remove the published task");
    let imported = service
        .import_task_sync_data_folder(&exchange.data(), None, false, false, None, now())
        .unwrap();
    assert_eq!(imported.route, "incremental");
    let basis = head().import_basis().unwrap();
    assert_eq!((basis.task_count, basis.task_bytes), (0, 0));

    // Upgrade compatibility: an existing committed head written by the base
    // version recorded CRLF checkout bytes (`checkout_bytes > git_bytes`).
    // Deleting the sole task must normalize from Git tree metadata instead of
    // refusing with a positive residue.
    let upgraded = Exchange::unborn(1);
    let u_service = &upgraded.a.service;
    let u_task = upgraded.ids()[0];
    let u_rel = format!(".engram/tasks/{}.json", u_task.0);
    crate::task_sync::directory::write_data_folder(&upgraded.data(), &upgraded.tree, &profile())
        .unwrap();
    upgraded.commit("Publish single LF task for base-era head");
    let u_git_bytes =
        u64::try_from(run(&upgraded.checkout, &["show", &format!("HEAD:{u_rel}")]).len()).unwrap();
    checkout_crlf(&upgraded, &[&u_rel]);
    let u_crlf_bytes = fs::metadata(upgraded.checkout.join(&u_rel)).unwrap().len();
    assert!(u_crlf_bytes > u_git_bytes);
    u_service
        .import_task_sync_data_folder(
            &upgraded.data(),
            Some(&crate::task_sync::directory::DestinationBasis::Empty),
            false,
            false,
            None,
            now(),
        )
        .unwrap();
    let (u_head_id, mut u_head) = u_service
        .task_sync_folder_head(&profile(), now())
        .unwrap()
        .unwrap();
    u_head.task_bytes = u_crlf_bytes;
    u_head.previous = Some(u_head_id);
    u_service
        .record_task_sync_folder_head(&u_head, now())
        .unwrap();

    fs::remove_file(upgraded.checkout.join(&u_rel)).unwrap();
    upgraded.commit("Remove the only task from base-era CRLF head");
    let deleted = u_service
        .import_task_sync_data_folder(&upgraded.data(), None, false, false, None, now())
        .unwrap();
    assert_eq!(deleted.route, "incremental");
    let u_basis = u_service
        .task_sync_folder_head(&profile(), now())
        .unwrap()
        .unwrap()
        .1
        .import_basis()
        .unwrap();
    assert_eq!((u_basis.task_count, u_basis.task_bytes), (0, 0));

    // Upgrade compatibility for nonempty folders: inflated base-era byte totals
    // that would push size admission past MAX_TREE_BYTES must also normalize
    // from Git tree metadata without opening unrelated task blobs.
    let nonempty = Exchange::new(2);
    let n_service = &nonempty.a.service;
    let edited_id = nonempty.ids()[0];
    let untouched_id = nonempty.ids()[1];
    let (n_head_id, mut n_head) = n_service
        .task_sync_folder_head(&profile(), now())
        .unwrap()
        .unwrap();
    n_head.task_bytes = crate::task_sync::directory::MAX_TREE_BYTES as u64;
    n_head.previous = Some(n_head_id);
    n_service
        .record_task_sync_folder_head(&n_head, now())
        .unwrap();

    let mut edited_doc = nonempty.tree.tasks[0].clone();
    edited_doc.title = "Edited under inflated base-era byte total".into();
    let edited_rel = format!(".engram/tasks/{}.json", edited_id.0);
    let untouched_rel = format!(".engram/tasks/{}.json", untouched_id.0);
    fs::write(
        nonempty.checkout.join(&edited_rel),
        crate::task_sync::pretty(&edited_doc).unwrap(),
    )
    .unwrap();
    nonempty.commit("Edit one task with inflated base-era head");
    let expected_git_bytes = u64::try_from(
        run(&nonempty.checkout, &["show", &format!("HEAD:{edited_rel}")]).len()
            + run(
                &nonempty.checkout,
                &["show", &format!("HEAD:{untouched_rel}")],
            )
            .len(),
    )
    .unwrap();
    let _ = crate::task_sync::git::take_blob_reads();
    let normalized = n_service
        .import_task_sync_data_folder(&nonempty.data(), None, false, false, None, now())
        .unwrap();
    assert_eq!(normalized.route, "incremental");
    let reads = crate::task_sync::git::take_blob_reads();
    assert!(
        !reads.iter().any(|path| path == &untouched_rel),
        "normalization must not open unrelated task blobs: {reads:?}"
    );
    let n_basis = n_service
        .task_sync_folder_head(&profile(), now())
        .unwrap()
        .unwrap()
        .1
        .import_basis()
        .unwrap();
    assert_eq!(
        (n_basis.task_count, n_basis.task_bytes),
        (2, expected_git_bytes)
    );
}

#[test]
fn unchanged_import_refuses_a_missing_baseline_projection() {
    let exchange = Exchange::new(1);
    let service = &exchange.a.service;
    let data = exchange.data();
    let import = || service.import_task_sync_data_folder(&data, None, false, false, None, now());
    assert_eq!(import().unwrap().route, "unchanged");

    let connection = rusqlite::Connection::open(exchange.a.database()).unwrap();
    let removed = connection
        .execute("DELETE FROM work_task_sync_baseline_heads", [])
        .unwrap();
    assert_eq!(removed, 1);
    drop(connection);

    let refused = import().unwrap_err();
    assert_refused(
        &refused,
        crate::task_sync::TaskSyncRefusal::FeedProjectionGap,
        "engram doctor --repair-projections",
    );
}

#[test]
fn committed_bootstrap_applies_git_content_before_the_next_delta() {
    use crate::task_sync::directory::{self, DestinationBasis};

    let mut exchange = Exchange::unborn(1);
    let task = exchange.ids()[0];
    exchange.tree.tasks[0].title = "Task with $Id$".into();
    directory::write_data_folder(&exchange.data(), &exchange.tree, &profile()).unwrap();
    let relative = format!(".engram/tasks/{}.json", task.0);
    let path = exchange.checkout.join(&relative);
    fs::write(
        exchange.checkout.join(".engram/.gitattributes"),
        "tasks/*.json ident\n",
    )
    .unwrap();
    exchange.commit("Publish task with an ident checkout rule");
    fs::remove_file(&path).unwrap();
    exchange.git(&["checkout", "--", &relative]);
    assert!(fs::read_to_string(&path).unwrap().contains("$Id: "));

    let service = &exchange.a.service;
    let imported = service
        .import_task_sync_data_folder(
            &exchange.data(),
            Some(&DestinationBasis::Empty),
            false,
            false,
            None,
            now(),
        )
        .unwrap();
    assert_eq!(imported.route, "enrol");
    let store = crate::storage::SqliteStore::open(exchange.a.database()).unwrap();
    assert_eq!(store.get_work_item(task).unwrap().title, "Task with $Id$");
    drop(store);

    fs::remove_file(&path).unwrap();
    exchange.commit("Remove peer task");
    let imported = service
        .import_task_sync_data_folder(&exchange.data(), None, false, false, None, now())
        .unwrap();
    assert_eq!(
        (imported.route, imported.result.task_count),
        ("incremental", 0)
    );
}

#[test]
fn incremental_export_and_exact_confirmation_accept_clean_crlf_preimages() {
    let exchange = Exchange::new(2);
    let service = &exchange.a.service;
    let ids = exchange.ids();
    let selected = format!(".engram/tasks/{}.json", ids[0].0);
    let untouched = format!(".engram/tasks/{}.json", ids[1].0);
    let untouched_bytes =
        u64::try_from(run(&exchange.checkout, &["show", &format!("HEAD:{untouched}")]).len())
            .unwrap();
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
        "export DIRECTORY --rebuild --include-memories --memory-recovery-basis",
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
    confirm_export(a, &exchange);
    let published = exchange.data().head_commit().unwrap().to_owned();
    // Another host removes it before A imports again.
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
    assert_eq!(head.import_basis().unwrap().commit, published);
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
                assert_basis_refusal(&refusal, "empty-basis bootstrap requires");
            } else {
                assert_basis_refusal(
                    &refusal,
                    "import DIRECTORY --rebuild --basis OWN_EXPORT/project.json",
                );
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
fn task_only_import_preserves_an_unreadable_export_journal() {
    use crate::task_sync::directory::{DestinationBasis, read_folder_basis};
    let exchange = Exchange::unborn(0);
    let service = &exchange.a.service;
    exchange.a.add("local task");
    service
        .export_task_sync_data_folder(&exchange.data(), &profile(), false, None, now())
        .unwrap();
    let data = exchange.data();
    let journal = owned_write(service, &data).unwrap();
    let basis = DestinationBasis::Recorded(Box::new(
        read_folder_basis(&data.checkout.join(".engram/project.json")).unwrap(),
    ));
    exchange.commit("Publish the task folder");
    let data = exchange.data();
    journal.restore_retained(&data, Some(b"{")).unwrap();
    for dry_run in [true, false] {
        service
            .import_task_sync_data_folder(&data, Some(&basis), true, dry_run, None, now())
            .unwrap();
        assert_eq!(
            journal.retained_bytes(&data).unwrap().as_deref(),
            Some(b"{".as_slice())
        );
    }
}

#[test]
fn unreadable_note_export_journal_is_preserved_during_saved_basis_recovery() {
    use crate::task_sync::{
        directory::{DestinationBasis, read_folder_basis},
        progress::ExportProfile,
    };
    let exchange = Exchange::unborn(0);
    let service = &exchange.a.service;
    exchange.a.add("note-enabled recovery");
    let profile = ExportProfile {
        include_notes: true,
        origin_machine: Some("host-a".into()),
    };
    service
        .export_task_sync_data_folder(&exchange.data(), &profile, false, None, now())
        .unwrap();
    let data = exchange.data();
    let journal = owned_write(service, &data).unwrap();
    let basis = DestinationBasis::Recorded(Box::new(
        read_folder_basis(&data.checkout.join(".engram/project.json")).unwrap(),
    ));
    exchange.commit("Commit note-enabled export");
    let data = exchange.data();
    journal.restore_retained(&data, Some(b"{")).unwrap();
    let before = service.task_sync_folder_head(&profile, now()).unwrap();
    for dry_run in [true, false] {
        let error = service
            .import_task_sync_data_folder(&data, Some(&basis), true, dry_run, None, now())
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("shared note removals cannot be verified"),
            "{error:#}"
        );
        assert_eq!(
            service.task_sync_folder_head(&profile, now()).unwrap(),
            before
        );
        assert_eq!(
            journal.retained_bytes(&data).unwrap().as_deref(),
            Some(b"{".as_slice())
        );
    }
}

#[test]
fn interrupted_bootstrap_recovers_after_independent_local_note() {
    bootstrap_recovers_after_independent_local_note(false);
}

#[test]
fn unrecorded_bootstrap_recovers_after_independent_local_note() {
    bootstrap_recovers_after_independent_local_note(true);
}

fn bootstrap_recovers_after_independent_local_note(unrecorded: bool) {
    use crate::task_sync::{
        directory::{DestinationBasis, read_folder_basis},
        progress::ExportProfile,
    };
    let exchange = Exchange::unborn(0);
    let service = &exchange.a.service;
    let id = exchange.a.add("first export with local note");
    add_local_observation(&exchange, id, "bootstrap-published", "Published note");
    let profile = ExportProfile {
        include_notes: true,
        origin_machine: Some("host-a".into()),
    };
    service
        .export_task_sync_data_folder(&exchange.data(), &profile, false, None, now())
        .unwrap();
    let data = exchange.data();
    let mut journal = owned_write(service, &data).unwrap();
    journal.published = false;
    if unrecorded {
        journal.head_id = Some(crate::ObjectId::mint());
    }
    journal.retain(&data).unwrap();
    let basis = DestinationBasis::Recorded(Box::new(
        read_folder_basis(&data.checkout.join(".engram/project.json")).unwrap(),
    ));
    let path = data.checkout.join(format!(".engram/tasks/{}.json", id.0));
    let mut task: crate::task_sync::TaskDocument =
        crate::task_sync::parse(&fs::read(&path).unwrap()).unwrap();
    task.title = "Peer title at bootstrap".into();
    fs::write(&path, crate::task_sync::pretty(&task).unwrap()).unwrap();
    exchange.commit("Publish initial peer edit");
    let local_note =
        add_local_observation(&exchange, id, "bootstrap-unpublished", "Later local note");
    for dry_run in [true, false] {
        service
            .import_task_sync_data_folder(
                &exchange.data(),
                Some(&basis),
                true,
                dry_run,
                None,
                now(),
            )
            .unwrap();
    }
    service
        .export_task_sync_data_folder(&exchange.data(), &profile, false, None, now())
        .unwrap();
    let exported: crate::task_sync::TaskDocument =
        crate::task_sync::parse(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(exported.title, "Peer title at bootstrap");
    assert!(exported.notes.iter().any(|note| note.id == local_note));
}

#[test]
fn readable_unrecorded_journal_rejects_changed_local_planning() {
    use crate::task_sync::{
        directory::{DestinationBasis, read_folder_basis},
        progress::ExportProfile,
    };
    let exchange = Exchange::unborn(0);
    let service = &exchange.a.service;
    let id = exchange.a.add("changed local planning");
    let profile = ExportProfile {
        include_notes: true,
        origin_machine: Some("host-a".into()),
    };
    service
        .export_task_sync_data_folder(&exchange.data(), &profile, false, None, now())
        .unwrap();
    exchange.commit("Publish initial task");
    service
        .import_task_sync_data_folder(&exchange.data(), None, false, false, None, now())
        .unwrap();
    add_local_observation(&exchange, id, "changed-local-note", "Published note");
    service
        .export_task_sync_data_folder(&exchange.data(), &profile, false, None, now())
        .unwrap();
    let data = exchange.data();
    let mut journal = owned_write(service, &data).unwrap();
    journal.head_id = Some(crate::ObjectId::mint());
    journal.retain(&data).unwrap();
    let basis = DestinationBasis::Recorded(Box::new(
        read_folder_basis(&data.checkout.join(".engram/project.json")).unwrap(),
    ));
    exchange.commit("Publish retained export");
    exchange.a.rename(&[id], "local revision");
    let before = service.task_sync_folder_head(&profile, now()).unwrap();
    let error = service
        .import_task_sync_data_folder(&exchange.data(), Some(&basis), true, false, None, now())
        .unwrap_err();
    assert!(
        format!("{error:#}").contains("local planning changed"),
        "{error:#}"
    );
    assert_eq!(
        service.task_sync_folder_head(&profile, now()).unwrap(),
        before
    );
    assert_eq!(
        owned_write(service, &exchange.data()).as_ref(),
        Some(&journal)
    );
}

#[test]
fn readable_unrecorded_journal_survives_held_complete_import() {
    held_journal_survives_complete_import(true);
}

#[test]
fn recorded_unconfirmed_journal_survives_held_complete_import() {
    held_journal_survives_complete_import(false);
}

fn held_journal_survives_complete_import(unrecorded: bool) {
    use crate::task_sync::{
        directory::{DestinationBasis, read_folder_basis},
        progress::ExportProfile,
    };
    let exchange = Exchange::unborn(0);
    let service = &exchange.a.service;
    let id = exchange.a.add("held unrecorded note");
    let other = exchange.a.add("other task applies");
    let profile = ExportProfile {
        include_notes: true,
        origin_machine: Some("host-a".into()),
    };
    service
        .export_task_sync_data_folder(&exchange.data(), &profile, false, None, now())
        .unwrap();
    exchange.commit("Publish initial task");
    service
        .import_task_sync_data_folder(&exchange.data(), None, false, false, None, now())
        .unwrap();
    let claim = exchange.a.claim(id, now());
    let note = add_local_observation(&exchange, id, "held-unrecorded-note", "Published note");
    service
        .export_task_sync_data_folder(&exchange.data(), &profile, false, None, now())
        .unwrap();
    let data = exchange.data();
    let mut journal = owned_write(service, &data).unwrap();
    if unrecorded {
        journal.head_id = Some(crate::ObjectId::mint());
        journal.retain(&data).unwrap();
    }
    let basis = DestinationBasis::Recorded(Box::new(
        read_folder_basis(&data.checkout.join(".engram/project.json")).unwrap(),
    ));
    let unpublished =
        add_local_observation(&exchange, id, "held-unpublished-note", "Unpublished note");
    let path = data.checkout.join(format!(".engram/tasks/{}.json", id.0));
    let mut task: crate::task_sync::TaskDocument =
        crate::task_sync::parse(&fs::read(&path).unwrap()).unwrap();
    task.title = "Peer title while held".into();
    fs::write(&path, crate::task_sync::pretty(&task).unwrap()).unwrap();
    let other_path = data
        .checkout
        .join(format!(".engram/tasks/{}.json", other.0));
    let mut other_task: crate::task_sync::TaskDocument =
        crate::task_sync::parse(&fs::read(&other_path).unwrap()).unwrap();
    other_task.title = "Other peer title".into();
    fs::write(&other_path, crate::task_sync::pretty(&other_task).unwrap()).unwrap();
    exchange.commit("Publish note and peer title");
    let before = service.task_sync_folder_head(&profile, now()).unwrap();
    for dry_run in [true, false] {
        let error = service
            .import_task_sync_data_folder(
                &exchange.data(),
                Some(&basis),
                true,
                dry_run,
                None,
                now(),
            )
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("unconfirmed published note"),
            "{error:#}"
        );
        assert_eq!(
            service.task_sync_folder_head(&profile, now()).unwrap(),
            before
        );
        assert_eq!(
            owned_write(service, &exchange.data()).as_ref(),
            Some(&journal)
        );
        assert!(
            !crate::SqliteStore::open(exchange.a.database())
                .unwrap()
                .task_sync_note_was_admitted(
                    &crate::ProjectId("folder-counts".into()),
                    id,
                    &unpublished
                )
                .unwrap()
        );
    }
    exchange.a.release(&claim, now());
    service
        .import_task_sync_data_folder(&exchange.data(), Some(&basis), true, false, None, now())
        .unwrap();
    assert!(
        crate::SqliteStore::open(exchange.a.database())
            .unwrap()
            .task_sync_note_was_admitted(&crate::ProjectId("folder-counts".into()), id, &note)
            .unwrap()
    );
    if unrecorded {
        assert!(owned_write(service, &exchange.data()).is_none());
    }
    service
        .export_task_sync_data_folder(&exchange.data(), &profile, false, None, now())
        .unwrap();
    let exported: crate::task_sync::TaskDocument =
        crate::task_sync::parse(&fs::read(&path).unwrap()).unwrap();
    assert!(exported.notes.iter().any(|note| note.id == unpublished));
}

#[test]
fn readable_unrecorded_journal_refuses_ambiguous_removed_note() {
    use crate::task_sync::{
        directory::{DestinationBasis, read_folder_basis},
        progress::ExportProfile,
    };
    let exchange = Exchange::unborn(0);
    let service = &exchange.a.service;
    let id = exchange.a.add("interrupted export with note");
    let note = add_local_observation(&exchange, id, "unrecorded-note", "Published note");
    let profile = ExportProfile {
        include_notes: true,
        origin_machine: Some("host-a".into()),
    };
    service
        .export_task_sync_data_folder(&exchange.data(), &profile, false, None, now())
        .unwrap();
    let data = exchange.data();
    let mut journal = owned_write(service, &data).unwrap();
    journal.head_id = Some(crate::ObjectId::mint());
    journal.retain(&data).unwrap();
    let basis = DestinationBasis::Recorded(Box::new(
        read_folder_basis(&data.checkout.join(".engram/project.json")).unwrap(),
    ));
    exchange.commit("Publish note");
    let path = data.checkout.join(format!(".engram/tasks/{}.json", id.0));
    let mut task: crate::task_sync::TaskDocument =
        crate::task_sync::parse(&fs::read(&path).unwrap()).unwrap();
    task.notes.retain(|candidate| candidate.id != note);
    fs::write(&path, crate::task_sync::pretty(&task).unwrap()).unwrap();
    exchange.commit("Remove note");
    let before = service.task_sync_folder_head(&profile, now()).unwrap();
    for dry_run in [true, false] {
        let error = service
            .import_task_sync_data_folder(
                &exchange.data(),
                Some(&basis),
                true,
                dry_run,
                None,
                now(),
            )
            .unwrap_err();
        assert!(format!("{error:#}").contains("removed notes"), "{error:#}");
        assert_eq!(
            service.task_sync_folder_head(&profile, now()).unwrap(),
            before
        );
        assert_eq!(
            owned_write(service, &exchange.data()).as_ref(),
            Some(&journal)
        );
    }
}

#[test]
fn readable_unrecorded_journal_with_missing_parent_uses_saved_basis() {
    use crate::task_sync::{
        directory::{DestinationBasis, read_folder_basis},
        progress::ExportProfile,
    };
    let exchange = Exchange::unborn(0);
    let service = &exchange.a.service;
    exchange.a.add("missing retained parent");
    let profile = ExportProfile {
        include_notes: true,
        origin_machine: Some("host-a".into()),
    };
    service
        .export_task_sync_data_folder(&exchange.data(), &profile, false, None, now())
        .unwrap();
    let data = exchange.data();
    let mut journal = owned_write(service, &data).unwrap();
    journal.head_id = Some(crate::ObjectId::mint());
    journal.parent = Some(ExportParent::Commit(
        "1111111111111111111111111111111111111111".into(),
    ));
    journal.retain(&data).unwrap();
    let basis = DestinationBasis::Recorded(Box::new(
        read_folder_basis(&data.checkout.join(".engram/project.json")).unwrap(),
    ));
    exchange.commit("Publish retained task");
    service
        .import_task_sync_data_folder(&exchange.data(), Some(&basis), true, false, None, now())
        .unwrap();
    assert!(owned_write(service, &exchange.data()).is_none());
}

#[test]
fn readable_unrecorded_note_enabled_journal_can_recover_without_removals() {
    use crate::task_sync::{
        directory::{DestinationBasis, read_folder_basis},
        progress::ExportProfile,
    };
    let exchange = Exchange::unborn(0);
    let service = &exchange.a.service;
    exchange.a.add("readable interrupted export");
    let profile = ExportProfile {
        include_notes: true,
        origin_machine: Some("host-a".into()),
    };
    service
        .export_task_sync_data_folder(&exchange.data(), &profile, false, None, now())
        .unwrap();
    let data = exchange.data();
    let mut journal = owned_write(service, &data).unwrap();
    journal.head_id = Some(crate::ObjectId::mint());
    journal.retain(&data).unwrap();
    let basis = DestinationBasis::Recorded(Box::new(
        read_folder_basis(&data.checkout.join(".engram/project.json")).unwrap(),
    ));
    exchange.commit("Publish readable export");
    let data = exchange.data();
    service
        .import_task_sync_data_folder(&data, Some(&basis), true, false, None, now())
        .unwrap();
    assert!(owned_write(service, &data).is_none());
}

#[test]
fn bootstrap_proof_preserves_published_removal_and_retries_wholly_held_import() {
    use crate::storage::TaskSyncTaskStatus;
    use crate::task_sync::directory::{DestinationBasis, read_folder_basis};
    for (include_notes, rebuild) in [(false, false), (true, false), (false, true)] {
        let exchange = Exchange::unborn(0);
        if rebuild {
            crate::task_sync::directory::write_data_folder(
                &exchange.data(),
                &exchange.tree,
                &profile(),
            )
            .unwrap();
            exchange.commit("Start from an existing task folder");
        }
        let a = &exchange.a;
        let removed = a.add("published then removed by peer");
        let edited = a.add("peer edits while held");
        a.release(&a.claim(removed, now()), now());
        let claim = a.claim(edited, now());
        let mut selection = profile();
        selection.include_notes = include_notes;
        if include_notes {
            selection.origin_machine = Some("host-a".into());
            add_local_observation(&exchange, edited, "bootstrap-note", "Published note");
        }
        a.service
            .export_task_sync_data_folder(&exchange.data(), &selection, rebuild, None, now())
            .unwrap();
        exchange.commit("Publish original membership");
        let folder = exchange.checkout.join(".engram");
        let basis = DestinationBasis::Recorded(Box::new(
            read_folder_basis(&folder.join("project.json")).unwrap(),
        ));
        let before = a.service.task_sync_folder_head(&selection, now()).unwrap();
        let journal = owned_write(&a.service, &exchange.data()).unwrap();
        let removed_path = folder.join(format!("tasks/{}.json", removed.0));
        fs::remove_file(&removed_path).unwrap();
        let edited_path = folder.join(format!("tasks/{}.json", edited.0));
        let mut doc: crate::task_sync::TaskDocument =
            crate::task_sync::parse(&fs::read(&edited_path).unwrap()).unwrap();
        doc.title = "Peer title".into();
        fs::write(&edited_path, crate::task_sync::pretty(&doc).unwrap()).unwrap();
        exchange.commit("Remove one published task and edit another");
        let import = |dry_run| {
            a.service
                .import_task_sync_data_folder(
                    &exchange.data(),
                    Some(&basis),
                    true,
                    dry_run,
                    None,
                    now(),
                )
                .unwrap()
        };
        for dry_run in [true, false] {
            let receipt = import(dry_run);
            assert_eq!(receipt.route, "rebuild");
            assert!(
                receipt
                    .result
                    .tasks
                    .iter()
                    .any(|row| row.task == removed
                        && row.reason.as_deref() == Some("execution_history")),
                "{receipt:?}"
            );
            assert!(
                receipt
                    .result
                    .tasks
                    .iter()
                    .any(|row| row.task == edited && row.status == TaskSyncTaskStatus::Held)
            );
            assert!(!receipt.result.changed);
            assert_eq!(
                a.service.task_sync_folder_head(&selection, now()).unwrap(),
                before
            );
            assert_eq!(
                owned_write(&a.service, &exchange.data()).as_ref(),
                Some(&journal)
            );
        }
        a.release(&claim, now());
        let receipt = import(false);
        assert!(
            receipt
                .result
                .tasks
                .iter()
                .any(|row| row.task == edited && row.status == TaskSyncTaskStatus::Applied)
        );
        assert!(owned_write(&a.service, &exchange.data()).is_none());
        a.service
            .export_task_sync_data_folder(&exchange.data(), &selection, false, None, now())
            .unwrap();
        assert!(!removed_path.exists());
    }
}

#[test]
fn ordinary_export_after_empty_bootstrap_preserves_journal_when_wholly_held() {
    use crate::storage::TaskSyncTaskStatus;
    use crate::task_sync::directory::{DestinationBasis, read_folder_basis};
    let exchange = Exchange::unborn(0);
    let a = &exchange.a;
    let selection = profile();
    // Confirm an empty bootstrap: records a head with no admitted baseline yet.
    a.service
        .export_task_sync_data_folder(&exchange.data(), &selection, false, None, now())
        .unwrap();
    exchange.commit("Publish empty bootstrap");
    a.service
        .import_task_sync_data_folder(&exchange.data(), None, false, false, None, now())
        .unwrap();
    assert!(owned_write(&a.service, &exchange.data()).is_none());

    // Second (ordinary incremental) export publishes the first tasks.
    let removed = a.add("published after empty bootstrap then removed");
    let edited = a.add("published after empty bootstrap then edited while held");
    a.release(&a.claim(removed, now()), now());
    let claim = a.claim(edited, now());
    let second = a
        .service
        .export_task_sync_data_folder(&exchange.data(), &selection, false, None, now())
        .unwrap();
    assert_eq!(second.route, "incremental");
    exchange.commit("Publish first tasks after empty bootstrap");

    let folder = exchange.checkout.join(".engram");
    let basis = DestinationBasis::Recorded(Box::new(
        read_folder_basis(&folder.join("project.json")).unwrap(),
    ));
    let before = a.service.task_sync_folder_head(&selection, now()).unwrap();
    let journal = owned_write(&a.service, &exchange.data()).unwrap();
    let removed_path = folder.join(format!("tasks/{}.json", removed.0));
    fs::remove_file(&removed_path).unwrap();
    let edited_path = folder.join(format!("tasks/{}.json", edited.0));
    let mut doc: crate::task_sync::TaskDocument =
        crate::task_sync::parse(&fs::read(&edited_path).unwrap()).unwrap();
    doc.title = "Peer title after empty bootstrap".into();
    fs::write(&edited_path, crate::task_sync::pretty(&doc).unwrap()).unwrap();
    exchange.commit("Peer removes one task and edits held task");

    let import = |dry_run| {
        a.service
            .import_task_sync_data_folder(
                &exchange.data(),
                Some(&basis),
                true,
                dry_run,
                None,
                now(),
            )
            .unwrap()
    };
    for dry_run in [true, false] {
        let receipt = import(dry_run);
        assert!(
            receipt.result.tasks.iter().any(
                |row| row.task == removed && row.reason.as_deref() == Some("execution_history")
            ),
            "{receipt:?}"
        );
        assert!(
            receipt
                .result
                .tasks
                .iter()
                .any(|row| row.task == edited && row.status == TaskSyncTaskStatus::Held)
        );
        assert!(!receipt.result.changed);
        assert_eq!(
            a.service.task_sync_folder_head(&selection, now()).unwrap(),
            before
        );
        assert_eq!(
            owned_write(&a.service, &exchange.data()).as_ref(),
            Some(&journal)
        );
    }
    a.release(&claim, now());
    let receipt = import(false);
    assert!(
        receipt
            .result
            .tasks
            .iter()
            .any(|row| row.task == edited && row.status == TaskSyncTaskStatus::Applied)
    );
    assert!(owned_write(&a.service, &exchange.data()).is_none());
}

#[test]
fn bootstrap_proof_for_another_note_selection_remains_owned_across_recovery_states() {
    let exchange = Exchange::unborn(0);
    let service = &exchange.a.service;
    exchange.a.add("published");
    let selection = profile();
    service
        .export_task_sync_data_folder(&exchange.data(), &selection, false, None, now())
        .unwrap();
    exchange.commit("Publish bootstrap");
    let data = exchange.data();
    let mut write = owned_write(service, &data).unwrap();
    for (published, unrecorded) in [(true, false), (false, false), (false, true)] {
        write.published = published;
        if unrecorded {
            write.head_id = Some(crate::ObjectId::mint());
        }
        write.retain(&data).unwrap();
        let before = write.retained_bytes(&data).unwrap();
        let recovery = service
            .prepare_folder_import(
                &data,
                None,
                !selection.include_notes,
                super::task_sync_folder_export::FolderImportScope::TasksOnly,
                false,
                false,
                now(),
            )
            .unwrap();
        assert!(recovery.confirmation.is_none());
        recovery.finish(&data).unwrap();
        assert_eq!(write.retained_bytes(&data).unwrap(), before);
    }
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
        .import_task_sync_data_folder(&data, Some(&basis), true, false, None, now())
        .unwrap();
    // The confirmed import consumes its journal. Restore the old proof to
    // model a displaced journal left behind after the new head was recorded.
    assert_eq!(proof.retained_bytes(&data).unwrap(), None);
    proof.retain(&data).unwrap();
    assert_eq!(proof.retained_bytes(&data).unwrap(), before);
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

fn remember(host: &super::task_sync_folder_counts::Host, key: &str, body: &str) {
    host.service
        .remember_project_memory(body.into(), Some(key.into()), false, None, now())
        .unwrap();
}

fn export_with_memories(
    host: &super::task_sync_folder_counts::Host,
    data: &crate::task_sync::data_worktree::DataWorktree,
    rebuild: bool,
    recovery: Option<&std::path::Path>,
) -> anyhow::Result<super::FolderExportReceipt> {
    let lock = crate::task_sync::memories::directory::publication_lock(data)?;
    let committed =
        crate::task_sync::memories::directory::committed_basis(data, &host.service.project_id)?;
    let resolutions = BTreeMap::new();
    let mut admitted = None;
    let export = super::FolderMemoryExport::publication_with_basis(
        data,
        &host.service.project_id,
        &committed,
        &lock,
        &resolutions,
        recovery,
        &mut admitted,
    )?;
    host.service
        .export_task_sync_data_folder(data, &profile(), rebuild, Some(export), now())
}

fn import_with_memories(
    host: &super::task_sync_folder_counts::Host,
    data: &crate::task_sync::data_worktree::DataWorktree,
    basis: Option<&crate::task_sync::directory::DestinationBasis>,
    dry_run: bool,
    options: &BTreeMap<String, crate::task_sync::memories::ImportOptions>,
) -> anyhow::Result<super::FolderImportReceipt> {
    let lock = crate::task_sync::memories::directory::publication_lock(data)?;
    let (memories, bytes) =
        crate::task_sync::memories::directory::read_locked_with_bytes(data, &lock)?;
    let memory_import = super::MemoryImport {
        fence: &lock,
        selected: &memories,
        options,
        bytes,
        on_retirement: None,
    };
    host.service.import_task_sync_data_folder(
        data,
        basis,
        matches!(
            basis,
            Some(crate::task_sync::directory::DestinationBasis::Recorded(_))
        ),
        dry_run,
        Some(&memory_import),
        now(),
    )
}

fn folder_snapshot(folder: &std::path::Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(
        base: &std::path::Path,
        current: &std::path::Path,
        out: &mut BTreeMap<String, Vec<u8>>,
    ) {
        for entry in fs::read_dir(current).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(base, &path, out);
            } else {
                let relative = path
                    .strip_prefix(base)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                out.insert(relative, fs::read(&path).unwrap());
            }
        }
    }
    let mut out = BTreeMap::new();
    if folder.exists() {
        walk(folder, folder, &mut out);
    }
    out
}

fn copy_folder(source: &std::path::Path, target: &std::path::Path) {
    fs::create_dir_all(target).unwrap();
    for entry in fs::read_dir(source).unwrap() {
        let entry = entry.unwrap();
        let destination = target.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_folder(&entry.path(), &destination);
        } else {
            fs::copy(entry.path(), destination).unwrap();
        }
    }
}

fn owned_journal_path(
    service: &super::LocalWorkService,
    data: &crate::task_sync::data_worktree::DataWorktree,
) -> std::path::PathBuf {
    let owner = service.folder_write_owner().unwrap();
    FolderWrite::retained_path(data, Some(&owner))
}

fn confirmed_memory_exchange() -> Exchange {
    let exchange = Exchange::unborn(0);
    exchange.a.add("shared task");
    remember(&exchange.a, "rule", "shared rule");
    export_with_memories(&exchange.a, &exchange.data(), false, None).unwrap();
    exchange.commit("Publish task planning and memories");
    let confirmed = export_with_memories(&exchange.a, &exchange.data(), false, None).unwrap();
    assert_eq!(confirmed.route, "unchanged");
    exchange
}

#[test]
fn memory_sync_recovery_refuses_moved_tip_missing_revision_and_crlf_bytes() {
    use crate::task_sync::TaskSyncRefusal::MemoryExportComponentChanged;

    let exchange = Exchange::unborn(0);
    exchange.a.add("shared task");
    remember(&exchange.a, "rule", "shared rule");
    export_with_memories(&exchange.a, &exchange.data(), false, None).unwrap();
    let folder = exchange.checkout.join(".engram");
    let revision = fs::read_dir(folder.join("memories").join("rule"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.file_name().unwrap() != "head.json")
        .unwrap();
    let mut non_writer_revision = fs::read(&revision).unwrap();
    non_writer_revision.push(b'\n');
    fs::write(&revision, &non_writer_revision).unwrap();
    let saved_basis = exchange.root().join("saved-memory-basis.json");
    fs::copy(folder.join("project.json"), &saved_basis).unwrap();
    exchange.commit("Publish task planning and memories");
    let basis = crate::task_sync::directory::DestinationBasis::Recorded(Box::new(
        crate::task_sync::directory::read_folder_basis(&saved_basis).unwrap(),
    ));
    import_with_memories(
        &exchange.a,
        &exchange.data(),
        Some(&basis),
        false,
        &BTreeMap::new(),
    )
    .unwrap();
    let confirmed = export_with_memories(&exchange.a, &exchange.data(), false, None).unwrap();
    assert_eq!(confirmed.route, "unchanged");
    let retained = exchange.root().join("retained-memory-basis");
    copy_folder(&folder, &retained);
    let original = folder_snapshot(&folder);

    // 1) A moved tip refuses before capability staging cleanup, and restoring
    // the admitted tip recovers cleanly back to the original confirmed folder.
    let intended = fs::read(folder.join("project.json")).unwrap();
    let pending = folder.join(format!("project-{}.pending", uuid::Uuid::new_v4()));
    fs::write(&pending, &intended[..intended.len() / 2]).unwrap();
    exchange.git(&[
        "commit",
        "--allow-empty",
        "-m",
        "Move past the admitted tip",
    ]);

    let before = folder_snapshot(&folder);
    let refused =
        export_with_memories(&exchange.a, &exchange.data(), false, Some(&retained)).unwrap_err();
    assert_basis_refusal(&refused, "restore the admitted tip");
    let message = format!("{refused:#}");
    assert!(message.contains("--memory-recovery-basis"), "{message}");
    assert!(!message.contains("task-sync import"), "{message}");
    assert_eq!(folder_snapshot(&folder), before);
    assert!(pending.exists(), "capability staging must remain untouched");

    exchange.git(&["reset", "--keep", "HEAD^"]);
    let recovered =
        export_with_memories(&exchange.a, &exchange.data(), false, Some(&retained)).unwrap();
    assert_eq!(recovered.route, "unchanged");
    assert!(!pending.exists());
    assert_eq!(folder_snapshot(&folder), original);

    // 2) A missing retained revision refuses ordinary export without modifying
    // the folder, and explicit memory-recovery-basis restores the exact
    // committed bytes (including non-writer whitespace).
    let revision_id = revision.file_stem().unwrap().to_str().unwrap().to_owned();
    fs::remove_file(&revision).unwrap();

    let before = folder_snapshot(&folder);
    let refused = export_with_memories(&exchange.a, &exchange.data(), false, None).unwrap_err();
    assert!(
        matches!(
            refused.downcast_ref::<crate::storage::StoreError>(),
            Some(crate::storage::StoreError::InvalidProjectMemory(_))
        ),
        "{refused:#}"
    );
    assert!(
        format!("{refused:#}").contains("active head must select exactly every revision file"),
        "{refused:#}"
    );
    assert_eq!(folder_snapshot(&folder), before);

    let recovered =
        export_with_memories(&exchange.a, &exchange.data(), false, Some(&retained)).unwrap();
    assert_eq!(recovered.route, "unchanged");
    assert_eq!(fs::read(&revision).unwrap(), non_writer_revision);
    assert_eq!(folder_snapshot(&folder), original);
    exchange.git(&["diff", "--exit-code", "HEAD", "--", ".engram"]);

    // 3) A revision file rewritten with CRLF bytes refuses before any task writes.
    let converted = String::from_utf8(fs::read(&revision).unwrap())
        .unwrap()
        .replace('\n', "\r\n");
    fs::write(&revision, converted).unwrap();

    exchange.a.add("task awaiting export");
    let before = folder_snapshot(&folder);
    let refused = export_with_memories(&exchange.a, &exchange.data(), false, None).unwrap_err();
    assert_refused(&refused, MemoryExportComponentChanged, "CRLF");
    assert_eq!(folder_snapshot(&folder), before, "no task file was written");

    // 4) An interrupted pending restore holding the non-writer committed bytes
    // (including its trailing newline) validates and recovers cleanly under
    // explicit rebuild recovery, removing the pending file and restoring the
    // exact committed revision bytes.
    fs::remove_file(&revision).unwrap();
    let pending_revision = folder
        .join("memories")
        .join("rule")
        .join(format!("revision-{revision_id}.pending"));
    fs::write(&pending_revision, &non_writer_revision).unwrap();
    let rebuilt =
        export_with_memories(&exchange.a, &exchange.data(), true, Some(&retained)).unwrap();
    assert_eq!(rebuilt.route, "rebuild");
    assert!(!pending_revision.exists());
    assert_eq!(fs::read(&revision).unwrap(), non_writer_revision);
}

#[test]
fn memory_sync_discarded_combined_write_with_capability_staging_names_recovery() {
    let exchange = confirmed_memory_exchange();
    let folder = exchange.checkout.join(".engram");
    let retained = exchange.root().join("retained-memory-basis");
    copy_folder(&folder, &retained);

    exchange.a.add("second task");
    export_with_memories(&exchange.a, &exchange.data(), false, None).unwrap();
    exchange.git(&["restore", "--worktree", "--", ".engram/project.json"]);
    exchange.git(&["clean", "-f", "--", ".engram/tasks"]);
    let intended = fs::read(folder.join("project.json")).unwrap();
    let pending = folder.join(format!("project-{}.pending", uuid::Uuid::new_v4()));
    fs::write(&pending, &intended[..intended.len() / 2]).unwrap();

    let before = folder_snapshot(&folder);
    let refused =
        export_with_memories(&exchange.a, &exchange.data(), false, Some(&retained)).unwrap_err();
    assert_basis_refusal(&refused, "the combined export is unfinished");
    let message = format!("{refused:#}");
    assert!(
        message.contains("export DIRECTORY --rebuild --include-memories --memory-recovery-basis"),
        "{message}"
    );
    assert!(!message.contains("task-sync import"), "{message}");
    assert_eq!(folder_snapshot(&folder), before);

    let recovered =
        export_with_memories(&exchange.a, &exchange.data(), true, Some(&retained)).unwrap();
    assert_eq!(recovered.route, "rebuild");
    assert_eq!(recovered.task_count, 2);
    assert!(!pending.exists());
}

#[test]
fn memory_sync_unbound_and_invalid_proof_rebuilds_name_combined_saved_basis() {
    use crate::task_sync::{
        TaskSyncRefusal::CommitContextRequired,
        directory::{DestinationBasis, read_folder_basis},
    };
    let exchange = confirmed_memory_exchange();
    let folder = exchange.checkout.join(".engram");
    exchange.git(&[
        "commit",
        "--allow-empty",
        "-m",
        "Advance the unimported tip",
    ]);
    exchange.a.add("task to publish");
    export_with_memories(&exchange.a, &exchange.data(), true, None).unwrap();
    exchange.commit("Commit unbound rebuild");

    let data = exchange.data();
    let head = exchange
        .a
        .service
        .task_sync_folder_head(&profile(), now())
        .unwrap();
    let before = folder_snapshot(&folder);
    let journal = owned_write(&exchange.a.service, &data).unwrap();
    let proof_bytes = journal.retained_bytes(&data).unwrap();
    let empty = BTreeMap::new();

    for refused in [
        export_with_memories(&exchange.a, &data, false, None).unwrap_err(),
        import_with_memories(&exchange.a, &data, None, false, &empty).unwrap_err(),
    ] {
        assert_refused(
            &refused,
            CommitContextRequired,
            "this rebuild has no admitted comparison basis",
        );
        let message = format!("{refused:#}");
        assert!(
            message.contains(
                "import DIRECTORY --rebuild --basis OWN_EXPORT/project.json --include-memories"
            ),
            "{message}"
        );
        assert!(
            message.contains("with your saved pre-merge rebuild envelope"),
            "{message}"
        );
        assert_eq!(
            exchange
                .a
                .service
                .task_sync_folder_head(&profile(), now())
                .unwrap(),
            head
        );
        assert_eq!(journal.retained_bytes(&data).unwrap(), proof_bytes);
        assert_eq!(folder_snapshot(&folder), before);
    }

    let basis = DestinationBasis::Recorded(Box::new(
        read_folder_basis(&folder.join("project.json")).unwrap(),
    ));
    import_with_memories(&exchange.a, &data, Some(&basis), false, &empty).unwrap();
    assert_ne!(
        exchange
            .a
            .service
            .task_sync_folder_head(&profile(), now())
            .unwrap(),
        head
    );
    assert_eq!(folder_snapshot(&folder), before);

    // On the confirmed exchange, a combined rebuild with a corrupted proof
    // refuses and names the combined saved-basis import, then recovers cleanly.
    exchange.a.add("later task");
    export_with_memories(&exchange.a, &exchange.data(), true, None).unwrap();
    exchange.commit("Commit the combined rebuild");

    let data = exchange.data();
    let journal_path = owned_journal_path(&exchange.a.service, &data);
    fs::write(&journal_path, b"{").unwrap();
    let head = exchange
        .a
        .service
        .task_sync_folder_head(&profile(), now())
        .unwrap();
    let before = folder_snapshot(&folder);

    let refused = export_with_memories(&exchange.a, &data, true, None).unwrap_err();
    assert_basis_refusal(
        &refused,
        "import DIRECTORY --rebuild --basis OWN_EXPORT/project.json --include-memories",
    );
    assert!(
        format!("{refused:#}").contains("with your saved pre-merge envelope"),
        "{refused:#}"
    );
    assert_eq!(
        exchange
            .a
            .service
            .task_sync_folder_head(&profile(), now())
            .unwrap(),
        head
    );
    assert_eq!(fs::read(&journal_path).unwrap(), b"{");
    assert_eq!(folder_snapshot(&folder), before);

    let basis = DestinationBasis::Recorded(Box::new(
        read_folder_basis(&folder.join("project.json")).unwrap(),
    ));
    import_with_memories(&exchange.a, &data, Some(&basis), false, &empty).unwrap();
    assert_ne!(
        exchange
            .a
            .service
            .task_sync_folder_head(&profile(), now())
            .unwrap(),
        head
    );
    assert!(!journal_path.exists());
    assert_eq!(folder_snapshot(&folder), before);
}

#[test]
fn memory_sync_first_publication_recovery_requires_committed_memories() {
    use crate::task_sync::{
        TaskSyncRefusal::CommitContextRequired,
        directory::{DestinationBasis, read_folder_basis},
    };
    let exchange = Exchange::unborn(0);
    let folder = exchange.checkout.join(".engram");
    exchange.a.add("first task");
    remember(&exchange.a, "rule", "shared rule");
    export_with_memories(&exchange.a, &exchange.data(), false, None).unwrap();

    let saved = exchange.root().join("saved-project.json");
    fs::copy(folder.join("project.json"), &saved).unwrap();
    let data = exchange.data();
    let mut unfinished = owned_write(&exchange.a.service, &data).unwrap();
    assert_eq!(unfinished.parent, Some(ExportParent::Unborn));
    assert!(unfinished.published);
    unfinished.published = false;
    unfinished.retain(&data).unwrap();
    let proof_bytes = unfinished.retained_bytes(&data).unwrap();

    exchange.git(&["add", "--", ".engram/project.json", ".engram/tasks"]);
    exchange.git(&["commit", "-m", "Commit only the task phase"]);
    assert!(folder.join("memories/rule/head.json").is_file());

    let data = exchange.data();
    let before = folder_snapshot(&folder);
    let head = exchange
        .a
        .service
        .task_sync_folder_head(&profile(), now())
        .unwrap();
    let basis = DestinationBasis::Recorded(Box::new(read_folder_basis(&saved).unwrap()));
    let empty = BTreeMap::new();

    let refused =
        import_with_memories(&exchange.a, &data, Some(&basis), false, &empty).unwrap_err();
    assert_refused(
        &refused,
        CommitContextRequired,
        "clean committed task and memory folder",
    );
    assert!(
        format!("{refused:#}").contains(
            "import DIRECTORY --rebuild --basis OWN_EXPORT/project.json --include-memories"
        ),
        "{refused:#}"
    );
    assert_eq!(folder_snapshot(&folder), before);
    assert_eq!(
        exchange
            .a
            .service
            .task_sync_folder_head(&profile(), now())
            .unwrap(),
        head
    );
    assert_eq!(unfinished.retained_bytes(&data).unwrap(), proof_bytes);

    exchange.git(&["add", "--", ".engram/memories"]);
    exchange.git(&["commit", "-m", "Commit the complete memory component"]);
    let data = exchange.data();
    import_with_memories(&exchange.a, &data, Some(&basis), false, &empty).unwrap();
    assert_ne!(
        exchange
            .a
            .service
            .task_sync_folder_head(&profile(), now())
            .unwrap(),
        head
    );
    assert!(owned_write(&exchange.a.service, &data).is_none());
    assert_eq!(folder_snapshot(&folder), before);
}

#[test]
fn memory_sync_previews_its_own_combined_commit_without_consuming_the_proof() {
    let exchange = Exchange::unborn(0);
    let folder = exchange.checkout.join(".engram");
    remember(&exchange.a, "rule", "shared rule");
    exchange.a.add("shared task");
    export_with_memories(&exchange.a, &exchange.data(), false, None).unwrap();
    exchange.commit("Publish combined planning");

    let data = exchange.data();
    let before_head = exchange
        .a
        .service
        .task_sync_folder_head(&profile(), now())
        .unwrap();
    let journal = owned_write(&exchange.a.service, &data).unwrap();
    let before_proof = journal.retained_bytes(&data).unwrap();
    let before_files = folder_snapshot(&folder);
    let absent = BTreeMap::from([(
        "absent".to_owned(),
        crate::task_sync::memories::ImportOptions::default(),
    )]);

    for dry_run in [false, true] {
        let refused = import_with_memories(&exchange.a, &data, None, dry_run, &absent).unwrap_err();
        assert!(
            format!("{refused:#}").contains("memory resolution names an absent selected key"),
            "{refused:#}"
        );
        assert_eq!(folder_snapshot(&folder), before_files);
        assert_eq!(
            exchange
                .a
                .service
                .task_sync_folder_head(&profile(), now())
                .unwrap(),
            before_head
        );
        assert_eq!(journal.retained_bytes(&data).unwrap(), before_proof);
    }

    let empty = BTreeMap::new();
    let preview = import_with_memories(&exchange.a, &data, None, true, &empty).unwrap();
    assert_eq!(preview.route, "incremental");
    assert!(preview.memories.iter().any(|row| {
        matches!(
            row,
            crate::task_sync::memories::KeyImportResult::Applied { key, .. } if key == "rule"
        )
    }));
    assert_eq!(
        exchange
            .a
            .service
            .task_sync_folder_head(&profile(), now())
            .unwrap(),
        before_head
    );
    assert_eq!(journal.retained_bytes(&data).unwrap(), before_proof);

    import_with_memories(&exchange.a, &data, None, false, &empty).unwrap();
    assert_ne!(
        exchange
            .a
            .service
            .task_sync_folder_head(&profile(), now())
            .unwrap(),
        before_head
    );
    assert!(owned_write(&exchange.a.service, &data).is_none());
}

#[test]
fn export_refuses_unoccupied_folder_holding_other_hosts_planning() {
    use crate::task_sync::TaskSyncRefusal::DestinationOccupied;
    let exchange = Exchange::unborn(1);
    crate::task_sync::directory::write_data_folder(&exchange.data(), &exchange.tree, &profile())
        .unwrap();
    exchange.commit("Publish another host's planning");

    let folder = exchange.checkout.join(".engram");
    let before = folder_snapshot(&folder);
    let refused = exchange
        .a
        .service
        .export_task_sync_data_folder(&exchange.data(), &profile(), false, None, now())
        .unwrap_err();
    assert_refused(
        &refused,
        DestinationOccupied,
        "the data folder already holds shared planning this host has not imported",
    );
    assert_eq!(folder_snapshot(&folder), before);
}

#[test]
fn a_refused_combined_rebuild_keeps_valid_capability_staging() {
    use crate::task_sync::{directory, memories::directory::publication_lock};
    let exchange = Exchange::new(2);
    let a = &exchange.a;
    let data = exchange.data();
    let folder = data.checkout.join(".engram");
    let envelope = folder.join("project.json");
    let retained = exchange.root().join("retained-capability-basis");
    fs::create_dir_all(&retained).unwrap();
    fs::copy(&envelope, retained.join("project.json")).unwrap();
    a.rename(&exchange.ids()[..1], "first combined edit");
    a.service
        .export_task_sync_data_folder(&data, &profile(), false, Some(combined_export()), now())
        .unwrap();
    let proof = owned_write(&a.service, &data).unwrap();
    let before = proof.retained_bytes(&data).unwrap();
    let head = a.service.task_sync_folder_head(&profile(), now()).unwrap();
    let published_envelope = fs::read(&envelope).unwrap();
    let staging = folder.join(format!("project-{}.pending", uuid::Uuid::new_v4()));
    let staged = &published_envelope[..published_envelope.len() / 2];
    fs::write(&staging, staged).unwrap();
    a.rename(&exchange.ids()[..1], "later combined edit");
    let fence = publication_lock(&data).unwrap();
    let retry = || {
        let (data, retained, fence) = (&data, retained.as_path(), &fence);
        let memories = super::FolderMemoryExport {
            recovery_basis_matches: Some(true),
            admit: Box::new(move |_| {
                directory::validate_memory_profile_staging_locked(data, retained, fence)?;
                Ok(super::FolderMemoryAdmission {
                    bytes: 0,
                    files: BTreeMap::new(),
                    clear_capability_staging: Some(Box::new(move || {
                        directory::clear_memory_profile_staging_locked(data, retained, fence)?;
                        Ok(())
                    })),
                    publish: Box::new(|_| Ok(())),
                })
            }),
            ..combined_export()
        };
        a.service
            .export_task_sync_data_folder(data, &profile(), true, Some(memories), now())
    };
    super::task_sync_folder_export::AFTER_EXPORT_RETAIN.with(|hook| {
        hook.set(Some(|| {
            anyhow::bail!("simulate a refused head transaction")
        }));
    });
    let refused = retry().unwrap_err();
    assert!(
        refused
            .to_string()
            .contains("simulate a refused head transaction")
    );
    assert_eq!(proof.retained_bytes(&data).unwrap(), before);
    assert_eq!(
        a.service.task_sync_folder_head(&profile(), now()).unwrap(),
        head
    );
    assert_eq!(fs::read(&envelope).unwrap(), published_envelope);
    assert_eq!(fs::read(&staging).unwrap(), staged);
    assert_eq!(retry().unwrap().route, "rebuild");
    assert!(!staging.exists());
}

#[test]
fn memory_sync_ignored_staging_refusal_preserves_exact_proof() {
    let exchange = confirmed_memory_exchange();
    let folder = exchange.checkout.join(".engram");
    let parent = exchange.data().head_commit().unwrap().to_owned();
    let retained = exchange.root().join("retained-memory-basis");
    copy_folder(&folder, &retained);

    exchange.a.add("second task");
    remember(&exchange.a, "extra", "another shared rule");
    export_with_memories(&exchange.a, &exchange.data(), false, None).unwrap();
    exchange.commit("Publish exact planning");

    let excludes = exchange.root().join("recovery-excludes");
    fs::write(&excludes, "/.engram/memories/rule/*.pending\n").unwrap();
    exchange.git(&["config", "core.excludesFile", &git_path(&excludes)]);
    let memory = folder.join("memories/rule");
    let canonical = fs::read(memory.join("head.json")).unwrap();
    let pending_name = format!("head-{}.pending", uuid::Uuid::new_v4());
    let pending = memory.join(&pending_name);
    fs::write(&pending, b"unrelated staging").unwrap();
    let relative = format!(".engram/memories/rule/{pending_name}");
    exchange.git(&["check-ignore", "--", &relative]);

    let data = exchange.data();
    let head = exchange
        .a
        .service
        .task_sync_folder_head(&profile(), now())
        .unwrap();
    let journal = owned_write(&exchange.a.service, &data).unwrap();
    let proof = journal.retained_bytes(&data).unwrap();
    let before = folder_snapshot(&folder);

    let refused = export_with_memories(&exchange.a, &data, false, Some(&retained)).unwrap_err();
    assert_basis_refusal(&refused, "restore the original basis");
    let message = format!("{refused:#}");
    assert!(
        message.contains("export DIRECTORY --rebuild --include-memories --memory-recovery-basis"),
        "{message}"
    );
    assert!(message.contains(&parent), "{message}");
    assert_eq!(folder_snapshot(&folder), before);
    assert_eq!(
        exchange
            .a
            .service
            .task_sync_folder_head(&profile(), now())
            .unwrap(),
        head
    );
    assert_eq!(journal.retained_bytes(&data).unwrap(), proof);

    fs::rename(&pending, exchange.root().join("preserved-pending")).unwrap();
    fs::write(&pending, &canonical[..canonical.len() / 2]).unwrap();
    let before = folder_snapshot(&folder);
    let refused = export_with_memories(&exchange.a, &data, true, Some(&retained)).unwrap_err();
    assert_basis_refusal(&refused, &parent);
    assert!(
        format!("{refused:#}")
            .contains("export DIRECTORY --rebuild --include-memories --memory-recovery-basis"),
        "{refused:#}"
    );
    assert_eq!(folder_snapshot(&folder), before);
    assert_eq!(
        exchange
            .a
            .service
            .task_sync_folder_head(&profile(), now())
            .unwrap(),
        head
    );
    assert_eq!(journal.retained_bytes(&data).unwrap(), proof);

    exchange.git(&["branch", "preserve-exact-planning"]);
    exchange.git(&["reset", "--mixed", "HEAD^"]);
    let recovered =
        export_with_memories(&exchange.a, &exchange.data(), true, Some(&retained)).unwrap();
    assert_eq!(recovered.route, "rebuild");
    assert_eq!(recovered.task_count, 2);
    assert!(!pending.exists());
    assert!(folder.join("memories/extra/head.json").is_file());
    assert_ne!(
        exchange
            .a
            .service
            .task_sync_folder_head(&profile(), now())
            .unwrap(),
        head
    );
}

#[test]
fn a_git_commit_after_memory_planning_refuses_before_creating_the_component() {
    use crate::task_sync::memories::directory as memory_directory;
    let exchange = Exchange::new(1);
    let service = &exchange.a.service;
    let export = service
        .export_task_sync_data_folder(
            &exchange.data(),
            &profile(),
            false,
            Some(combined_export()),
            now(),
        )
        .unwrap();
    exchange.commit("Commit the memory-capable envelope");
    let data = exchange.data();
    let folder = exchange.checkout.join(".engram");
    let envelope = fs::read(folder.join("project.json")).unwrap();
    let fence = memory_directory::publication_lock(&data).unwrap();
    let checkout = exchange.checkout.clone();
    memory_directory::BEFORE_MEMORY_WRITE.with(|hook| {
        hook.set(Some(Box::new(move || {
            run(
                &checkout,
                &[
                    "commit",
                    "--allow-empty",
                    "-m",
                    "Move after memory preflight",
                ],
            );
        })));
    });
    let error = memory_directory::write_admitted(
        &data,
        &BTreeMap::new(),
        &BTreeMap::new(),
        false,
        &fence,
        &exchange.tree.project.project_id,
        usize::try_from(export.task_bytes).unwrap(),
    )
    .unwrap_err();
    assert_basis_refusal(&error, "HEAD changed since observation");
    assert_ne!(exchange.data().head_commit(), data.head_commit());
    assert!(!folder.join("memories").exists());
    assert_eq!(fs::read(folder.join("project.json")).unwrap(), envelope);
}

#[test]
fn memory_sync_refuses_a_published_key_whose_target_a_held_removal_keeps_out() {
    use crate::{
        domain::{ProjectMemoryRetiringTargetChange, ProjectMemoryRetiringTargetInput},
        storage::TaskSyncTaskStatus,
        task_sync::{
            TaskSyncRefusal::RemovedPlanning,
            directory::{DestinationBasis, read_folder_basis},
        },
    };
    let exchange = Exchange::unborn(0);
    let folder = exchange.checkout.join(".engram");
    let target = exchange.a.add("Retiring target");
    export_with_memories(&exchange.a, &exchange.data(), false, None).unwrap();

    let saved = exchange.root().join("own-basis.json");
    fs::copy(folder.join("project.json"), &saved).unwrap();
    exchange.commit("Publish the target");
    let basis = DestinationBasis::Recorded(Box::new(read_folder_basis(&saved).unwrap()));
    let empty = BTreeMap::new();
    import_with_memories(&exchange.a, &exchange.data(), Some(&basis), false, &empty).unwrap();

    exchange
        .a
        .service
        .remember_project_memory_with_target(
            "retires with the target".into(),
            Some("rule".into()),
            false,
            None,
            ProjectMemoryRetiringTargetChange::Set {
                target: ProjectMemoryRetiringTargetInput::Local {
                    work_ref: target.0.to_string(),
                },
            },
            now(),
        )
        .unwrap();
    export_with_memories(&exchange.a, &exchange.data(), false, None).unwrap();
    exchange.commit("Publish the key");
    import_with_memories(&exchange.a, &exchange.data(), None, false, &empty).unwrap();

    fs::remove_file(folder.join("tasks").join(format!("{}.json", target.0))).unwrap();
    exchange.commit("Remove the target elsewhere");
    let held = import_with_memories(&exchange.a, &exchange.data(), None, false, &empty).unwrap();
    assert!(
        held.result.tasks.iter().any(|row| row.task == target
            && row.status == TaskSyncTaskStatus::Refused
            && row.reason.as_deref() == Some("execution_history")),
        "{held:?}"
    );

    let before = folder_snapshot(&folder);
    let refused = export_with_memories(&exchange.a, &exchange.data(), false, None).unwrap_err();
    assert_refused(
        &refused,
        RemovedPlanning,
        &format!(
            "memory key rule is already in the folder and retires with task {}",
            target.0
        ),
    );
    assert_eq!(folder_snapshot(&folder), before);
}

#[test]
fn first_export_refuses_a_deleted_parent_task_missing_from_its_proof() {
    let exchange = Exchange::unborn(1);
    let service = &exchange.a.service;
    crate::task_sync::directory::write_data_folder(&exchange.data(), &exchange.tree, &profile())
        .unwrap();
    exchange.commit("Publish a parent task");
    let path = exchange
        .checkout
        .join(format!(".engram/tasks/{}.json", exchange.ids()[0].0));
    fs::remove_file(&path).unwrap();
    let data = exchange.data();
    let envelope = exchange.checkout.join(".engram/project.json");
    let original = fs::read(&envelope).unwrap();

    let refused = service
        .export_task_sync_data_folder(&data, &profile(), false, None, now())
        .unwrap_err();
    assert_basis_refusal(&refused, "uncommitted task deletion");
    assert!(
        service
            .task_sync_folder_head(&profile(), now())
            .unwrap()
            .is_none()
    );
    assert!(owned_write(service, &data).is_none());
    assert_eq!(fs::read(envelope).unwrap(), original);
    assert!(!path.exists());
}

#[test]
fn an_edit_after_status_is_never_used_as_the_admitted_parent_preimage() {
    let exchange = Exchange::new(2);
    let service = &exchange.a.service;
    let ids = exchange.ids();
    let relative = format!(".engram/tasks/{}.json", ids[0].0);

    for crlf in [false, true] {
        if crlf {
            exchange.git(&["checkout", "--", &relative]);
            checkout_crlf(&exchange, &[".engram/project.json", &relative]);
        }
        let data = exchange.data();
        let head = service.task_sync_folder_head(&profile(), now()).unwrap();
        let folder = data.checkout.join(".engram");
        let path = data.checkout.join(&relative);
        let mut edited: crate::task_sync::TaskDocument =
            crate::task_sync::parse(&fs::read(&path).unwrap()).unwrap();
        edited.title.push_str(" — loose edit after status");
        let bytes = crate::task_sync::pretty(&edited).unwrap();
        let bytes = if crlf {
            String::from_utf8(bytes)
                .unwrap()
                .replace('\n', "\r\n")
                .into_bytes()
        } else {
            bytes
        };
        let envelope = fs::read(folder.join("project.json")).unwrap();
        let suffix = if crlf {
            "local store edit crlf"
        } else {
            "local store edit lf"
        };
        exchange.a.rename(&ids[..1], suffix);
        let (edit_path, edit_bytes) = (path.clone(), bytes.clone());
        super::task_sync_folder_export::BEFORE_EXPORT_PREIMAGES.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                fs::write(edit_path, edit_bytes).unwrap();
            }));
        });

        let refusal = service
            .export_task_sync_data_folder(&data, &profile(), false, None, now())
            .unwrap_err();
        assert_basis_refusal(&refusal, "differs from the admitted commit");
        assert_basis_refusal(&refusal, "Commit and import the edit");
        assert_eq!(fs::read(&path).unwrap(), bytes);
        assert_eq!(fs::read(folder.join("project.json")).unwrap(), envelope);
        assert_eq!(
            service.task_sync_folder_head(&profile(), now()).unwrap(),
            head
        );
        assert!(owned_write(service, &data).is_none());
    }
}

#[test]
fn export_names_the_basis_and_remedy_when_data_head_is_rewound() {
    let exchange = Exchange::new(2);
    let service = &exchange.a.service;
    let older = exchange.data();
    let older_commit = older.head_commit().unwrap();
    exchange
        .a
        .rename(&exchange.ids()[..1], "publish a later edit");
    service
        .export_task_sync_data_folder(&older, &profile(), false, None, now())
        .unwrap();
    exchange.commit("Commit the later edit");
    let latest = exchange.data();
    let expected_commit = latest.head_commit().unwrap();
    service
        .export_task_sync_data_folder(&latest, &profile(), false, None, now())
        .unwrap();
    assert!(owned_write(service, &latest).is_none());
    let basis = service.task_sync_folder_head(&profile(), now()).unwrap();

    exchange.git(&["reset", "--hard", older_commit]);
    let rewound = exchange.data();
    assert_eq!(rewound.head_commit(), Some(older_commit));
    let error = service
        .export_task_sync_data_folder(&rewound, &profile(), false, None, now())
        .unwrap_err();
    assert_basis_refusal(
        &error,
        &format!(
            "data HEAD {older_commit} does not match the admitted export basis {expected_commit}"
        ),
    );
    let message = error.to_string();
    assert!(message.contains(&format!("restore the data branch to {expected_commit}")));
    assert!(message.contains("`engram task-sync export DIRECTORY --rebuild`"));
    assert!(!message.contains("ahead"));
    assert!(!message.contains("`engram task-sync import DIRECTORY`"));
    assert_eq!(
        service.task_sync_folder_head(&profile(), now()).unwrap(),
        basis
    );
    assert!(owned_write(service, &rewound).is_none());
}

#[test]
fn first_store_rebuild_of_an_existing_commit_requires_its_saved_basis() {
    use crate::task_sync::{
        TaskSyncRefusal::CommitContextRequired,
        directory::{DestinationBasis, read_folder_basis},
    };
    let exchange = Exchange::unborn(1);
    let service = &exchange.a.service;
    crate::task_sync::directory::write_data_folder(&exchange.data(), &exchange.tree, &profile())
        .unwrap();
    exchange.commit("Publish another store's planning");
    exchange.a.add("local replacement planning");
    let export = |rebuild| {
        service.export_task_sync_data_folder(&exchange.data(), &profile(), rebuild, None, now())
    };
    assert_eq!(export(true).unwrap().route, "rebuild");
    let before = service.task_sync_folder_head(&profile(), now()).unwrap();
    assert!(before.as_ref().unwrap().1.rebuild_needs_complete_import());
    let journal = owned_write(service, &exchange.data()).unwrap();

    let data = exchange.data();
    let mut unfinished = journal.clone();
    unfinished.published = false;
    unfinished.retain(&data).unwrap();
    let unfinished_bytes = unfinished.retained_bytes(&data).unwrap();
    let envelope_path = data.checkout.join(".engram/project.json");
    let envelope = fs::read(&envelope_path).unwrap();
    for dry_run in [true, false] {
        let refused = service
            .import_task_sync_data_folder(&data, None, false, dry_run, None, now())
            .unwrap_err();
        assert_refused(
            &refused,
            CommitContextRequired,
            "export DIRECTORY` to finish the interrupted write",
        );
        assert_eq!(unfinished.retained_bytes(&data).unwrap(), unfinished_bytes);
        assert_eq!(
            service.task_sync_folder_head(&profile(), now()).unwrap(),
            before
        );
        assert_eq!(fs::read(&envelope_path).unwrap(), envelope);
    }
    assert_eq!(export(false).unwrap().route, "unchanged");
    assert_eq!(owned_write(service, &data).as_ref(), Some(&journal));

    let basis = DestinationBasis::Recorded(Box::new(
        read_folder_basis(&exchange.checkout.join(".engram/project.json")).unwrap(),
    ));
    for committed in [false, true] {
        if committed {
            exchange.commit("Publish the replacement planning");
        }
        assert_refused(
            &export(false).unwrap_err(),
            CommitContextRequired,
            "this rebuild has no admitted comparison basis",
        );
        for dry_run in [false, true] {
            assert_refused(
                &service
                    .import_task_sync_data_folder(
                        &exchange.data(),
                        None,
                        false,
                        dry_run,
                        None,
                        now(),
                    )
                    .unwrap_err(),
                CommitContextRequired,
                "this rebuild has no admitted comparison basis",
            );
        }
        assert_eq!(
            service.task_sync_folder_head(&profile(), now()).unwrap(),
            before
        );
        assert_eq!(
            owned_write(service, &exchange.data()).as_ref(),
            Some(&journal)
        );
    }
    let imported = service
        .import_task_sync_data_folder(&exchange.data(), Some(&basis), true, false, None, now())
        .unwrap();
    assert_eq!(imported.route, "rebuild");
    // Proving and confirming the committed rebuild export during `import --basis`
    // consumes and discards the retained journal.
    assert!(owned_write(service, &exchange.data()).is_none());
    assert_eq!(export(false).unwrap().route, "unchanged");
}

#[test]
fn import_refuses_a_task_resolution_commit_with_two_parents() {
    use crate::task_sync::{
        TaskSyncRefusal::CommitContextRequired,
        folder_resolution::{TaskTextOverlap, TaskTextResolution},
    };
    let exchange = Exchange::new(1);
    let task = exchange.ids()[0];
    let base = exchange.data().head_commit().unwrap().to_owned();
    let original_title = exchange.a.title(task);
    exchange.a.rename(&[task], "local edit");
    let local_title = exchange.a.title(task);
    assert_ne!(local_title, original_title);

    let second_raw = run(
        &exchange.checkout,
        &[
            "commit-tree",
            &format!("{base}^{{tree}}"),
            "-p",
            &base,
            "-m",
            "Second branch",
        ],
    );
    let second = std::str::from_utf8(&second_raw).unwrap().trim().to_owned();
    let merged_raw = run(
        &exchange.checkout,
        &[
            "commit-tree",
            &format!("{base}^{{tree}}"),
            "-p",
            &base,
            "-p",
            &second,
            "-m",
            "Two-parent merge commit",
        ],
    );
    let merged = std::str::from_utf8(&merged_raw).unwrap().trim().to_owned();
    exchange.git(&["merge", "--ff-only", &merged]);

    let resolution = TaskTextResolution {
        resolved_commit: merged,
        overlaps: vec![TaskTextOverlap {
            task,
            incoming_commit: base,
            base: None,
            local: None,
            incoming: None,
        }],
    };
    let refused = exchange
        .a
        .service
        .import_task_sync_data_folder_with_resolution(
            &exchange.data(),
            None,
            false,
            false,
            None,
            Some(&resolution),
            now(),
        )
        .unwrap_err();
    assert_refused(
        &refused,
        CommitContextRequired,
        "must have exactly one parent",
    );
    assert_eq!(exchange.a.title(task), local_title);
}

#[test]
fn export_refuses_an_inconsistent_task_graph_beside_held_removal() {
    use crate::{task_sync::TaskSyncRefusal::InvalidGraph, work_service::WorkUpdateInput};
    let exchange = Exchange::unborn(0);
    let folder = exchange.checkout.join(".engram");
    let held = exchange.a.add("Held task");
    let sibling = exchange.a.add("Sibling task");
    exchange
        .a
        .service
        .export_task_sync_data_folder(&exchange.data(), &profile(), false, None, now())
        .unwrap();
    let saved = exchange.root().join("own-basis.json");
    fs::copy(folder.join("project.json"), &saved).unwrap();
    exchange.commit("Publish held and sibling tasks");
    let basis = crate::task_sync::directory::DestinationBasis::Recorded(Box::new(
        crate::task_sync::directory::read_folder_basis(&saved).unwrap(),
    ));
    exchange
        .a
        .service
        .import_task_sync_data_folder(&exchange.data(), Some(&basis), true, false, None, now())
        .unwrap();

    fs::remove_file(folder.join("tasks").join(format!("{}.json", held.0))).unwrap();
    exchange.commit("Remove the held task elsewhere");
    let imported = exchange
        .a
        .service
        .import_task_sync_data_folder(&exchange.data(), None, false, false, None, now())
        .unwrap();
    assert_refused_and_held(&exchange.a, held, &imported.result);

    exchange
        .a
        .service
        .work_update_on(
            Some(&sibling.0.to_string()),
            WorkUpdateInput::AddPrerequisite {
                prerequisite: held.0.to_string(),
                idempotency_key: "add-prereq-held".into(),
            },
            now(),
        )
        .unwrap();
    let before = folder_snapshot(&folder);
    let refused = exchange
        .a
        .service
        .export_task_sync_data_folder(&exchange.data(), &profile(), false, None, now())
        .unwrap_err();
    assert_refused(
        &refused,
        InvalidGraph,
        "would publish an inconsistent task graph",
    );
    assert_eq!(folder_snapshot(&folder), before);
}

#[test]
fn memory_publication_refuses_mutated_dropped_rolled_back_or_resurrected_memories() {
    use crate::task_sync::git::{
        memory_publication_retirements, require_immutable_memory_revisions,
    };

    let exchange = confirmed_memory_exchange();
    let folder = exchange.checkout.join(".engram");
    let project_id = &exchange.a.service.project_id;
    let base_tip = exchange.data().head_commit().unwrap().to_owned();
    let first_head = fs::read(folder.join("memories/rule/head.json")).unwrap();

    // 1) Mutating an immutable memory revision refuses before import and on publication.
    let revision_path = fs::read_dir(folder.join("memories/rule"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.file_name().is_some_and(|name| name != "head.json"))
        .unwrap();
    let mut revision: serde_json::Value =
        serde_json::from_slice(&fs::read(&revision_path).unwrap()).unwrap();
    revision["provenance"]["source"]["reason"] = "Reattributed during merge".into();
    fs::write(
        &revision_path,
        format!("{}\n", serde_json::to_string_pretty(&revision).unwrap()),
    )
    .unwrap();
    exchange.commit("Edit an immutable memory revision");
    let mutated = exchange.data().head_commit().unwrap().to_owned();

    let before_import =
        require_immutable_memory_revisions(&exchange.checkout, project_id, &base_tip, &mutated)
            .unwrap_err();
    assert!(
        format!("{before_import:#}").contains("changes the immutable memory revision"),
        "{before_import:#}"
    );
    let publication =
        memory_publication_retirements(&exchange.checkout, project_id, &base_tip, &mutated)
            .unwrap_err();
    assert!(
        format!("{publication:#}").contains("changes the immutable memory revision"),
        "{publication:#}"
    );

    // 2) Dropping a committed memory key refuses publication.
    exchange.git(&["reset", "--hard", &base_tip]);
    fs::remove_dir_all(folder.join("memories/rule")).unwrap();
    exchange.commit("Drop a committed memory key");
    let dropped = exchange.data().head_commit().unwrap().to_owned();
    let refused =
        memory_publication_retirements(&exchange.checkout, project_id, &base_tip, &dropped)
            .unwrap_err();
    let message = format!("{refused:#}");
    assert!(
        message.contains("drops memory keys")
            && message.contains(".engram/memories/rule/head.json"),
        "{message}"
    );

    // 3) Rolling back memory head or deleting an immutable revision refuses publication.
    exchange.git(&["reset", "--hard", &base_tip]);
    exchange
        .a
        .service
        .remember_project_memory(
            "revised shared rule".into(),
            Some("rule".into()),
            true,
            None,
            now(),
        )
        .unwrap();
    export_with_memories(&exchange.a, &exchange.data(), false, None).unwrap();
    exchange.commit("Publish second revision of rule");
    let rev2_tip = exchange.data().head_commit().unwrap().to_owned();
    let second_head = fs::read(folder.join("memories/rule/head.json")).unwrap();

    fs::write(folder.join("memories/rule/head.json"), &first_head).unwrap();
    exchange.commit("Roll back memory head to revision 1");
    let rolled_back = exchange.data().head_commit().unwrap().to_owned();
    let refused =
        memory_publication_retirements(&exchange.checkout, project_id, &rev2_tip, &rolled_back)
            .unwrap_err();
    assert!(
        format!("{refused:#}").contains("does not preserve the fetched revision history"),
        "{refused:#}"
    );

    fs::write(folder.join("memories/rule/head.json"), &second_head).unwrap();
    let revision_path = fs::read_dir(folder.join("memories/rule"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.file_name().is_some_and(|name| name != "head.json"))
        .unwrap();
    fs::remove_file(&revision_path).unwrap();
    exchange.commit("Delete an immutable revision without retiring");
    let removed_rev = exchange.data().head_commit().unwrap().to_owned();
    let refused =
        memory_publication_retirements(&exchange.checkout, project_id, &rev2_tip, &removed_rev)
            .unwrap_err();
    assert!(
        format!("{refused:#}").contains("removes immutable revisions of memory"),
        "{refused:#}"
    );

    // 4) Resurrecting a retired memory key refuses publication.
    exchange.git(&["reset", "--hard", &rev2_tip]);
    let confirmed = export_with_memories(&exchange.a, &exchange.data(), false, None).unwrap();
    assert_eq!(confirmed.route, "unchanged");
    exchange
        .a
        .service
        .forget_project_memory("rule".into(), now())
        .unwrap();
    export_with_memories(&exchange.a, &exchange.data(), false, None).unwrap();
    exchange.commit("Retire the shared memory key");
    let retired_tip = exchange.data().head_commit().unwrap().to_owned();

    fs::write(folder.join("memories/rule/head.json"), &second_head).unwrap();
    exchange.commit("Resurrect the retired memory key");
    let resurrected = exchange.data().head_commit().unwrap().to_owned();
    let refused =
        memory_publication_retirements(&exchange.checkout, project_id, &retired_tip, &resurrected)
            .unwrap_err();
    assert!(
        format!("{refused:#}").contains("changes the permanent retirement of memory"),
        "{refused:#}"
    );
}

#[test]
fn another_hosts_revert_of_a_task_whose_export_was_discarded_is_never_overwritten() {
    let exchange = Exchange::new(2);
    let ids = exchange.ids();
    let a = &exchange.a;
    let file = exchange
        .checkout
        .join(".engram/tasks")
        .join(format!("{}.json", ids[0].0));
    let original = fs::read(&file).unwrap();

    a.rename(&ids[..1], "edited on A");
    let receipt = a
        .service
        .export_task_sync_data_folder(&exchange.data(), &profile(), false, None, now())
        .unwrap();
    assert_eq!((receipt.route, receipt.written), ("incremental", 1));
    exchange.commit("Edit a task on A");

    a.rename(&ids[..1], "again");
    let receipt = a
        .service
        .export_task_sync_data_folder(&exchange.data(), &profile(), false, None, now())
        .unwrap();
    assert_eq!((receipt.route, receipt.written), ("incremental", 1));
    exchange.git(&["checkout", "--", ".engram"]);

    fs::write(&file, &original).unwrap();
    exchange.commit("Revert A's edit");
    let refusal = a
        .service
        .import_task_sync_data_folder(&exchange.data(), None, false, false, None, now())
        .unwrap_err();
    assert_basis_refusal(&refusal, "--rebuild --basis");
    assert!(
        a.service
            .export_task_sync_data_folder(&exchange.data(), &profile(), false, None, now())
            .is_err()
    );
    assert_eq!(fs::read(&file).unwrap(), original);
}

#[test]
fn import_refuses_prerequisite_targeting_cancelled_task() {
    use crate::{storage::TaskSyncTaskStatus, work_service::WorkUpdateInput};
    let (exchange, peer) = Exchange::with_peer(2);
    let ids = exchange.ids();
    let target = ids[0];
    let linked = ids[1];

    peer.service
        .work_update_on(
            Some(&target.0.to_string()),
            WorkUpdateInput::Cancel {
                reason: "cancelled locally on peer".into(),
                idempotency_key: "cancel-target-on-peer".into(),
            },
            now(),
        )
        .unwrap();
    peer.service
        .export_task_sync_data_folder(&exchange.data(), &profile(), false, None, now())
        .unwrap();
    exchange.commit("Cancel target on peer");
    peer.service
        .import_task_sync_data_folder(&exchange.data(), None, false, false, None, now())
        .unwrap();

    let target_path = exchange
        .checkout
        .join(format!(".engram/tasks/{}.json", target.0));
    let mut target_doc: crate::task_sync::TaskDocument =
        crate::task_sync::parse(&fs::read(&target_path).unwrap()).unwrap();
    target_doc.lifecycle = crate::WorkLifecycle::Open;
    target_doc.disposal_reason = None;
    fs::write(&target_path, crate::task_sync::pretty(&target_doc).unwrap()).unwrap();

    let linked_path = exchange
        .checkout
        .join(format!(".engram/tasks/{}.json", linked.0));
    let mut doc: crate::task_sync::TaskDocument =
        crate::task_sync::parse(&fs::read(&linked_path).unwrap()).unwrap();
    doc.prerequisites.push(target);
    fs::write(&linked_path, crate::task_sync::pretty(&doc).unwrap()).unwrap();
    exchange.commit("Return cancelled target as Open and link to it on another host");

    let imported = peer
        .service
        .import_task_sync_data_folder(&exchange.data(), None, false, false, None, now())
        .unwrap();
    let unapplied = imported
        .result
        .tasks
        .iter()
        .filter(|row| row.status != TaskSyncTaskStatus::Applied)
        .map(|row| (row.task, (row.status, row.reason.as_deref())))
        .collect::<BTreeMap<_, _>>();
    assert_eq!(
        unapplied,
        BTreeMap::from([
            (
                target,
                (TaskSyncTaskStatus::Refused, Some("unsupported_fields"))
            ),
            (
                linked,
                (TaskSyncTaskStatus::Refused, Some("prerequisite_lifecycle")),
            ),
        ]),
        "{imported:?}"
    );
    assert_eq!(peer.lifecycle(target), crate::WorkLifecycle::Cancelled);
    let peer_store = crate::SqliteStore::open(peer.database()).unwrap();
    assert_eq!(
        peer_store.work_prerequisites(linked).unwrap(),
        Vec::<crate::WorkItem>::new()
    );
}

#[test]
fn export_witness_is_recovered_through_a_merge_second_parent() {
    use crate::task_sync::progress::ExportProfile;

    let exchange = Exchange::unborn(0);
    let service = &exchange.a.service;
    let first = exchange.a.add("task with published note");
    let second = exchange.a.add("peer edited task");
    let profile = ExportProfile {
        include_notes: true,
        origin_machine: Some("host-a".into()),
    };
    service
        .export_task_sync_data_folder(&exchange.data(), &profile, false, None, now())
        .unwrap();
    exchange.commit("Initial note-enabled export");
    service
        .import_task_sync_data_folder(&exchange.data(), None, false, false, None, now())
        .unwrap();

    let note = add_local_observation(
        &exchange,
        first,
        "merge-second-parent-note",
        "Published via second parent",
    );
    // Export writes the folder and retains the unconfirmed journal with parent = P.
    let parent_commit = exchange.data().head_commit().unwrap().to_owned();
    service
        .export_task_sync_data_folder(&exchange.data(), &profile, false, None, now())
        .unwrap();
    assert!(owned_write(service, &exchange.data()).is_some());
    let saved_basis = saved_export_basis(&exchange);

    // Commit the exact export E on a side branch from P, then advance the main branch
    // from P with a peer edit on `second`, and merge the side branch so E is the merge's
    // SECOND parent.
    exchange.git(&["checkout", "-b", "export-side"]);
    exchange.commit("Exact export on side branch");
    exchange.git(&["checkout", "-"]);
    assert_eq!(exchange.data().head_commit(), Some(parent_commit.as_str()));
    let peer_path = exchange
        .data()
        .checkout
        .join(format!(".engram/tasks/{}.json", second.0));
    let mut peer_task: crate::task_sync::TaskDocument =
        crate::task_sync::parse(&fs::read(&peer_path).unwrap()).unwrap();
    peer_task.title = "Peer title on first parent".into();
    fs::write(&peer_path, crate::task_sync::pretty(&peer_task).unwrap()).unwrap();
    exchange.commit("Peer commit on first parent");
    exchange.git(&[
        "merge",
        "--no-ff",
        "export-side",
        "-m",
        "Merge exact export as second parent",
    ]);

    // Ordinary import refuses an unconfirmed export after the branch advanced;
    // explicit saved-basis rebuild recovers the exact export witness E through the
    // merge's second parent, confirms the published note, clears the journal, and
    // applies the peer edit on `second`.
    let refused = service
        .import_task_sync_data_folder(&exchange.data(), None, false, false, None, now())
        .unwrap_err();
    assert_basis_refusal(&refused, "--rebuild --basis");
    service
        .import_task_sync_data_folder(
            &exchange.data(),
            Some(&saved_basis),
            true,
            false,
            None,
            now(),
        )
        .unwrap();
    assert!(owned_write(service, &exchange.data()).is_none());
    assert!(
        crate::SqliteStore::open(exchange.a.database())
            .unwrap()
            .task_sync_note_was_admitted(&crate::ProjectId("folder-counts".into()), first, &note,)
            .unwrap()
    );
    assert_eq!(
        crate::SqliteStore::open(exchange.a.database())
            .unwrap()
            .get_work_item(second)
            .unwrap()
            .title,
        "Peer title on first parent"
    );
}

#[test]
fn witness_commit_limit_is_treated_as_unavailable_witness_on_explicit_basis_recovery() {
    struct ResetLimit;
    impl Drop for ResetLimit {
        fn drop(&mut self) {
            super::task_sync_folder_export::WITNESS_COMMIT_LIMIT_OVERRIDE
                .with(|limit| limit.set(None));
        }
    }

    let exchange = Exchange::new(1);
    let service = &exchange.a.service;
    let first = exchange.a.add("First task");
    let second = exchange.a.add("Second task");
    service
        .export_task_sync_data_folder(&exchange.data(), &profile(), false, None, now())
        .unwrap();
    exchange.commit("Initial published export");

    // Export a new change so a retained journal exists at `parent_commit`, then advance
    // the branch by 3 peer commits (> injected limit of 2).
    let parent_commit = exchange.data().head_commit().unwrap().to_owned();
    let _third = exchange.a.add("Third task");
    service
        .export_task_sync_data_folder(&exchange.data(), &profile(), false, None, now())
        .unwrap();
    assert!(owned_write(service, &exchange.data()).is_some());
    let basis = crate::task_sync::directory::read_folder_basis(
        &exchange.checkout.join(".engram/project.json"),
    )
    .unwrap();
    exchange.commit("Export third task");

    for step in 1..=3 {
        let peer_path = exchange
            .data()
            .checkout
            .join(format!(".engram/tasks/{}.json", second.0));
        let mut peer_task: crate::task_sync::TaskDocument =
            crate::task_sync::parse(&fs::read(&peer_path).unwrap()).unwrap();
        peer_task.title = format!("Peer edit {step}");
        fs::write(&peer_path, crate::task_sync::pretty(&peer_task).unwrap()).unwrap();
        exchange.commit(&format!("Peer commit {step}"));
    }
    let tip = exchange.data().head_commit().unwrap().to_owned();

    let _guard = ResetLimit;
    super::task_sync_folder_export::WITNESS_COMMIT_LIMIT_OVERRIDE.with(|limit| limit.set(Some(2)));

    // Direct bounded witness query returns typed QueryFailure::OutputLimit instead of silently
    // returning an empty candidate list.
    let witness_err = super::task_sync_folder_export::commits_after_parent(
        &exchange.data().checkout,
        &tip,
        Some(&parent_commit),
    )
    .unwrap_err();
    assert!(
        matches!(
            witness_err.downcast_ref::<crate::task_sync::git::QueryFailure>(),
            Some(crate::task_sync::git::QueryFailure::OutputLimit)
        ),
        "expected QueryFailure::OutputLimit, got {witness_err:#}"
    );

    // Explicit `import --rebuild --basis` absorbs QueryFailure::OutputLimit via optional_git_witness
    // as an unavailable witness and reconciles cleanly instead of failing with a loop message.
    let receipt = service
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
    assert_eq!(
        crate::SqliteStore::open(exchange.a.database())
            .unwrap()
            .get_work_item(second)
            .unwrap()
            .title,
        "Peer edit 3"
    );
    assert_eq!(
        crate::SqliteStore::open(exchange.a.database())
            .unwrap()
            .get_work_item(first)
            .unwrap()
            .title,
        "First task"
    );
    assert!(receipt.result.changed);
}

#[test]
fn incremental_scalar_folder_import_skips_outgoing_activity_recapture() {
    use crate::task_sync::progress::ExportProfile;

    let (exchange, peer) = Exchange::with_peer(1);
    let task = exchange.ids()[0];
    let peer_alias = ExportProfile {
        include_notes: false,
        origin_machine: Some("host-peer".into()),
    };

    // Phase 1: consecutive scalar title-only edits on peer without claims or
    // native notes must skip outgoing recapture (delta_import_recaptures() == 0).
    crate::SqliteStore::reset_delta_import_recaptures();
    for i in 1..=2usize {
        peer.rename(&[task], &format!("Scalar title {i}"));
        peer.service
            .export_task_sync_data_folder(&exchange.data(), &peer_alias, false, None, now())
            .unwrap();
        exchange.commit(&format!("Scalar edit {i}"));
        let receipt = exchange
            .a
            .service
            .import_task_sync_data_folder(&exchange.data(), None, false, false, None, now())
            .unwrap();
        assert_eq!(receipt.route, "incremental");
        assert!(receipt.result.changed);
    }
    let recaptures = crate::SqliteStore::delta_import_recaptures();
    assert_eq!(
        recaptures, 0,
        "scalar-only incremental folder imports must not recapture outgoing documents (got {recaptures})"
    );
    assert!(
        crate::SqliteStore::open(exchange.a.database())
            .unwrap()
            .get_work_item(task)
            .unwrap()
            .title
            .ends_with("Scalar title 2")
    );

    // Phase 2: peer claims the task so the shared document carries a peer
    // activity notice, then performs consecutive scalar title edits while
    // keeping that same live claim. Receiver has never claimed the task and
    // has no native notes, so post-admission recapture must stay at 0.
    let claim = peer.claim(task, now());
    peer.service
        .export_task_sync_data_folder(&exchange.data(), &peer_alias, false, None, now())
        .unwrap();
    exchange.commit("Publish peer activity notice");
    let first = exchange
        .a
        .service
        .import_task_sync_data_folder(&exchange.data(), None, false, false, None, now())
        .unwrap();
    assert!(first.result.changed);

    crate::SqliteStore::reset_delta_import_recaptures();
    for i in 1..=2usize {
        {
            let mut store = crate::SqliteStore::open(peer.database()).unwrap();
            let current = store.get_work_item(task).unwrap();
            store
                .revise_work(
                    &crate::ReviseWorkRequest {
                        work_id: task,
                        expected_revision: current.revision,
                        patch: crate::WorkRevisionPatch {
                            title: Some(format!("{} Peer activity title {i}", current.title)),
                            ..Default::default()
                        },
                        authority: crate::WorkPlanningAuthority::Claim {
                            run_id: claim.run_id,
                            holder: claim.holder.clone(),
                            claim_id: claim.claim_id,
                            claim_fence: claim.fence,
                        },
                        actor: crate::ActorContext {
                            actor_id: "planner".into(),
                            actor_kind: "test_agent".into(),
                            assurance: crate::domain::AssuranceLevel::Asserted,
                            run_id: Some(claim.run_id.0.to_string()),
                            session_id: Some(claim.holder.clone()),
                            source_tool: None,
                            source_skill: None,
                            provenance_chain: Vec::new(),
                            reason: "holder scalar edit with live peer activity".into(),
                        },
                        idempotency_key: format!("peer-activity-title-{i}"),
                        updated_at: now(),
                    },
                    &crate::DevelopmentNoopRedactor,
                )
                .unwrap();
        }
        peer.service
            .export_task_sync_data_folder(&exchange.data(), &peer_alias, false, None, now())
            .unwrap();
        exchange.commit(&format!("Peer activity scalar edit {i}"));
        let receipt = exchange
            .a
            .service
            .import_task_sync_data_folder(&exchange.data(), None, false, false, None, now())
            .unwrap();
        assert_eq!(receipt.route, "incremental");
        assert!(receipt.result.changed);
    }
    assert_eq!(
        crate::SqliteStore::delta_import_recaptures(),
        0,
        "unchanged peer activity notice on a never-claimed task must not trigger post-admission recapture"
    );
}

#[test]
fn incremental_folder_import_recaptures_restored_evidence_native_notes() {
    use crate::task_sync::{directory, progress::ExportProfile};

    // Enrol both hosts onto a reported-completed task with notes enabled so each
    // host can record a non-gate `work_restored_evidence` late note without any
    // `work_run_evidence` or `work_observations` rows.
    let late_actor = |name: &str| crate::ActorContext {
        actor_id: name.into(),
        actor_kind: "test_agent".into(),
        assurance: crate::domain::AssuranceLevel::Asserted,
        run_id: None,
        session_id: Some(crate::SessionId(name.into())),
        source_tool: None,
        source_skill: None,
        provenance_chain: vec![crate::domain::ProvenanceLink {
            relation: crate::domain::ProvenanceRelation::DerivedFrom,
            source: crate::domain::POST_COMPLETION_EVIDENCE_PROVENANCE_SOURCE.into(),
            reference: Some(crate::domain::POST_COMPLETION_EVIDENCE_PROVENANCE_REFERENCE.into()),
        }],
        reason: "restored evidence recapture test".into(),
    };

    let peer_notes_on = ExportProfile {
        include_notes: true,
        origin_machine: Some("host-peer".into()),
    };
    let a_notes_on = ExportProfile {
        include_notes: true,
        origin_machine: Some("host-a".into()),
    };

    let mut exchange = Exchange::unborn(1);
    let peer = exchange.new_peer();
    let orig_task = exchange.ids()[0];
    exchange.tree.project.notes_included = true;
    exchange.tree.tasks[0].lifecycle = crate::WorkLifecycle::Completed;
    exchange.tree.tasks[0].completion = Some(crate::task_sync::SharedCompletion {
        summary: "Completed remotely".into(),
        completed_at: now(),
        actor: crate::task_sync::SharedActor::from_actor(&late_actor("origin")),
    });
    directory::write_data_folder(&exchange.data(), &exchange.tree, &peer_notes_on).unwrap();
    exchange.commit("Publish completed task with notes enabled");
    for host in [&exchange.a, &peer] {
        let receipt = host
            .service
            .import_task_sync_data_folder(
                &exchange.data(),
                Some(&directory::DestinationBasis::Empty),
                false,
                false,
                None,
                now(),
            )
            .unwrap();
        assert_eq!(receipt.route, "enrol");
    }

    // Host A records a non-gate `work_restored_evidence` late note (not yet exported).
    {
        let mut store_a = crate::SqliteStore::open(exchange.a.database()).unwrap();
        let item = store_a.get_work_item(orig_task).unwrap();
        store_a
            .record_restored_work_evidence(
                &crate::domain::RecordRestoredWorkEvidenceRequest {
                    work_id: orig_task,
                    expected_work_revision: item.revision,
                    holder: crate::SessionId("host-a".into()),
                    input: crate::domain::RestoredWorkEvidenceInput::Note {
                        summary: "Restored evidence native note".into(),
                        refs: Vec::new(),
                        status: false,
                    },
                    actor: late_actor("host-a"),
                    idempotency_key: "host-a-restored-note-1".into(),
                    recorded_at: now(),
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
        let conn = rusqlite::Connection::open(exchange.a.database()).unwrap();
        let (re_count, run_ev_count, obs_count): (i64, i64, i64) = (
            conn.query_row(
                "SELECT count(*) FROM work_restored_evidence WHERE work_id = ?1 AND gate_name IS NULL",
                [orig_task.0.to_string()],
                |row| row.get(0),
            )
            .unwrap(),
            conn.query_row(
                "SELECT count(*) FROM work_run_evidence WHERE work_id = ?1",
                [orig_task.0.to_string()],
                |row| row.get(0),
            )
            .unwrap(),
            conn.query_row(
                "SELECT count(*) FROM work_observations WHERE work_id = ?1",
                [orig_task.0.to_string()],
                |row| row.get(0),
            )
            .unwrap(),
        );
        assert_eq!((re_count, run_ev_count, obs_count), (1, 0, 0));
    }

    // Peer records a separate late note and publishes it (omitting host A's unshared note).
    {
        let mut store_peer = crate::SqliteStore::open(peer.database()).unwrap();
        let item = store_peer.get_work_item(orig_task).unwrap();
        store_peer
            .record_restored_work_evidence(
                &crate::domain::RecordRestoredWorkEvidenceRequest {
                    work_id: orig_task,
                    expected_work_revision: item.revision,
                    holder: crate::SessionId("host-peer".into()),
                    input: crate::domain::RestoredWorkEvidenceInput::Note {
                        summary: "Peer late restored note".into(),
                        refs: Vec::new(),
                        status: false,
                    },
                    actor: late_actor("host-peer"),
                    idempotency_key: "peer-restored-note-1".into(),
                    recorded_at: now(),
                },
                &crate::DevelopmentNoopRedactor,
            )
            .unwrap();
    }
    peer.service
        .export_task_sync_data_folder(&exchange.data(), &peer_notes_on, false, None, now())
        .unwrap();
    exchange.commit("Peer publishes late restored note");

    // Host A imports incrementally (`rebuild: false`) against the `notes_included: true`
    // folder: recapture MUST fire for the non-gate `work_restored_evidence` row so the
    // task stays dirty and the next incremental export carries host A's note forward.
    crate::SqliteStore::reset_delta_import_recaptures();
    let imported = exchange
        .a
        .service
        .import_task_sync_data_folder(&exchange.data(), None, false, false, None, now())
        .unwrap();
    assert_eq!(imported.route, "incremental");
    assert!(imported.result.changed);
    assert!(
        crate::SqliteStore::delta_import_recaptures() >= 1,
        "incremental import with include_notes=true must recapture task with non-gate work_restored_evidence"
    );
    let exported = exchange
        .a
        .service
        .export_task_sync_data_folder(&exchange.data(), &a_notes_on, false, None, now())
        .unwrap();
    assert_eq!(exported.written, 1);
    let loaded = directory::read_folder(&exchange.checkout.join(".engram")).unwrap();
    assert!(
        loaded.tree.tasks[0]
            .notes
            .iter()
            .any(|n| n.body == "Restored evidence native note"),
        "subsequent export must preserve the non-gate work_restored_evidence native note: {:?}",
        loaded.tree.tasks[0].notes
    );
    assert!(
        loaded.tree.tasks[0]
            .notes
            .iter()
            .any(|n| n.body == "Peer late restored note"),
        "subsequent export must also keep peer's late restored note: {:?}",
        loaded.tree.tasks[0].notes
    );
}

#[test]
fn discarded_writes_with_peer_note_history_avoids_per_peer_note_lookups_when_local_unadmitted_empty()
 {
    // Regression test for `discarded_writes` bounded local-note checking:
    // When host A has an uncommitted discarded export for task `id` and peer B
    // publishes many disjoint note commits for `id` in Git history, host A has
    // zero locally owned unadmitted native notes for `id` — so `discarded_writes`
    // must check local unadmitted notes once and perform zero historical task JSON
    // parses across all peer commits.
    let mut exchange = Exchange::unborn(2);
    let peer = exchange.new_peer();
    let ids = exchange.ids();
    let target = ids[0];
    let a_notes_on = crate::task_sync::progress::ExportProfile {
        include_notes: true,
        origin_machine: Some("host-a".into()),
    };
    let peer_notes_on = crate::task_sync::progress::ExportProfile {
        include_notes: true,
        origin_machine: Some("host-peer".into()),
    };
    // Establish a notes-included shared baseline on both hosts.
    exchange.tree.project.notes_included = true;
    crate::task_sync::directory::write_data_folder(&exchange.data(), &exchange.tree, &a_notes_on)
        .unwrap();
    exchange.commit("Notes-included baseline");
    for host in [&exchange.a, &peer] {
        let receipt = host
            .service
            .import_task_sync_data_folder(
                &exchange.data(),
                Some(&crate::task_sync::directory::DestinationBasis::Empty),
                false,
                false,
                None,
                now(),
            )
            .unwrap();
        assert_eq!(receipt.route, "enrol");
    }

    // Host A exports a title edit without committing, then discards the folder edit.
    exchange.a.rename(&[target], "Discarded edit on A");
    let exported = exchange
        .a
        .service
        .export_task_sync_data_folder(&exchange.data(), &a_notes_on, false, None, now())
        .unwrap();
    assert_eq!((exported.route, exported.written), ("incremental", 1));
    exchange.git(&["checkout", "--", ".engram"]);
    discard_journal_for_legacy_fixture(&exchange, &exchange.a.service);

    // Peer publishes 6 separate commits, each adding a distinct peer note to `target`.
    for idx in 0..6 {
        peer.service
            .work_note_on(
                Some(&target.0.to_string()),
                &format!("Disjoint peer note {idx}"),
                &[],
                now(),
            )
            .unwrap();
        peer.service
            .export_task_sync_data_folder(&exchange.data(), &peer_notes_on, false, None, now())
            .unwrap();
        exchange.commit(&format!("Peer adds note {idx}"));
    }

    // Host A has ZERO unadmitted native notes on `target`. Importing against the
    // 6 peer-note commits runs `discarded_writes` (which refuses with
    // `DivergentPlanning` because peer edited `target` after host A's discarded
    // export) while scanning host A's local unadmitted notes once and performing
    // ZERO historical JSON parses across all 6 peer commits.
    crate::SqliteStore::reset_local_unadmitted_note_scans();
    super::task_sync_folder_import::DISCARDED_WRITE_HISTORICAL_PARSES.with(|c| c.set(0));
    let refused = exchange
        .a
        .service
        .import_task_sync_data_folder(&exchange.data(), None, false, false, None, now())
        .unwrap_err();
    assert_refused(
        &refused,
        crate::task_sync::TaskSyncRefusal::DivergentPlanning,
        "nothing is overwritten",
    );
    let scans = crate::SqliteStore::local_unadmitted_note_scans();
    let historical_parses = super::task_sync_folder_import::DISCARDED_WRITE_HISTORICAL_PARSES
        .with(std::cell::Cell::get);
    assert_eq!(
        scans, 1,
        "discarded_writes must query local unadmitted native notes once per unresolved task"
    );
    assert_eq!(
        historical_parses, 0,
        "discarded_writes must not parse historical peer note blobs when local unadmitted native notes are empty"
    );
}

#[test]
fn saved_basis_preview_of_first_exact_published_export_matches_apply_changed_flag() {
    use crate::task_sync::directory::{DestinationBasis, read_folder_basis};
    // Regression test: when a host previews (`dry_run: true`) its first exact
    // published export confirmation (no prior baseline head, proven export, no
    // uncertain notes), preview must report `changed == true` matching apply
    // while rolling back all writes.
    let exchange = Exchange::unborn(0);
    exchange.a.add("First exact published task");
    let exported = exchange
        .a
        .service
        .export_task_sync_data_folder(&exchange.data(), &profile(), false, None, now())
        .unwrap();
    assert_eq!(exported.route, "bootstrap");
    exchange.commit("Publish first exact export");
    let data = exchange.data();
    let basis = DestinationBasis::Recorded(Box::new(
        read_folder_basis(&data.checkout.join(".engram/project.json")).unwrap(),
    ));
    let preview = exchange
        .a
        .service
        .import_task_sync_data_folder(&data, Some(&basis), true, true, None, now())
        .unwrap();
    assert!(preview.result.dry_run);
    assert!(
        preview.result.changed,
        "saved-basis preview of first exact published export must match apply changed=true: {preview:?}"
    );
    // Preview must have rolled back cleanly so the journal is still unconfirmed.
    assert!(owned_write(&exchange.a.service, &data).is_some());

    let applied = exchange
        .a
        .service
        .import_task_sync_data_folder(&data, Some(&basis), true, false, None, now())
        .unwrap();
    assert!(!applied.result.dry_run);
    assert_eq!(
        preview.result.changed, applied.result.changed,
        "preview and apply must agree on changed for first exact export confirmation"
    );
    assert!(owned_write(&exchange.a.service, &data).is_none());
}

#[test]
fn successive_exact_exports_confirm_the_predecessors_task_baseline() {
    let exchange = Exchange::new(2);
    let host = &exchange.a;
    let id = host.add("Own publication");
    let export = || {
        host.service
            .export_task_sync_data_folder(&exchange.data(), &profile(), false, None, now())
            .unwrap()
    };
    assert_eq!(export().written, 1);
    exchange.commit("Publish the fresh task");
    host.rename(&[id], "edited before confirming");
    assert_eq!(export().written, 1);
    exchange.commit("Publish the next edit");

    let imported_tip = exchange.data().head_commit().unwrap().to_owned();
    let receipt = host
        .service
        .import_task_sync_data_folder(&exchange.data(), None, false, false, None, now())
        .unwrap();
    assert_eq!(
        (receipt.route, receipt.result.changed),
        ("unchanged", false)
    );
    let (_, head) = host
        .service
        .task_sync_folder_head(&profile(), now())
        .unwrap()
        .unwrap();
    assert_eq!(head.import_basis().unwrap().commit, imported_tip);
    assert!(host.title(id).ends_with("edited before confirming"));
    assert_eq!(export().written, 0);
}

#[test]
fn a_legacy_discarded_edit_does_not_hide_a_published_tasks_removal() {
    use crate::storage::{FolderDisk, FolderSource};
    use crate::task_sync::TaskDocument;

    let exchange = Exchange::new(2);
    let host = &exchange.a;
    let service = &host.service;
    let id = host.add("Published on A");
    service
        .export_task_sync_data_folder(&exchange.data(), &profile(), false, None, now())
        .unwrap();
    exchange.commit("Publish a task without advancing the import basis");
    discard_journal_for_legacy_fixture(&exchange, service);
    let first_commit = exchange.data().head_commit().unwrap().to_owned();
    let (previous, mut head) = service
        .task_sync_folder_head(&profile(), now())
        .unwrap()
        .unwrap();
    assert_ne!(head.source.as_ref().unwrap().commit, first_commit);
    let from = FolderSource {
        commit: first_commit.clone(),
        inventory_root: head.inventory_root,
        task_count: head.task_count,
        task_bytes: head.task_bytes,
    };

    // An older writer planned a second export based on the published folder
    // without adding those bytes to the admitted import baseline.
    host.rename(&[id], "discarded edit");
    let plan = service
        .plan_task_sync_folder_export(&profile(), false, now())
        .unwrap();
    let edited = plan.changes[&id].as_ref().unwrap();
    let path = exchange
        .checkout
        .join(".engram/tasks")
        .join(format!("{}.json", id.0));
    let published_bytes = fs::read(&path).unwrap();
    let published: TaskDocument = crate::task_sync::parse(&published_bytes).unwrap();
    let edited_bytes = crate::task_sync::pretty(edited).unwrap();
    let fingerprint = super::task_sync_folder_export::written_fingerprint(edited).unwrap();
    head.previous = Some(previous);
    head.cut = plan.cut;
    head.inventory_root = from
        .inventory_root
        .excluding(&published)
        .unwrap()
        .including(edited)
        .unwrap();
    head.task_bytes = from.task_bytes - u64::try_from(published_bytes.len()).unwrap()
        + u64::try_from(edited_bytes.len()).unwrap();
    head.exported.insert(id, Some(fingerprint.clone()));
    head.disk = FolderDisk::Written {
        from,
        files: BTreeMap::from([(id, Some(fingerprint))]),
    };
    service.record_task_sync_folder_head(&head, now()).unwrap();

    fs::remove_file(&path).unwrap();
    exchange.commit("Remove the published task after discarding the edit");
    let refusal = service
        .import_task_sync_data_folder(&exchange.data(), None, false, false, None, now())
        .unwrap_err();
    assert_refused(
        &refusal,
        crate::task_sync::TaskSyncRefusal::DivergentPlanning,
        &first_commit,
    );
    assert!(refusal.to_string().contains(&id.0.to_string()));
    assert_eq!(
        service
            .task_sync_folder_head(&profile(), now())
            .unwrap()
            .unwrap()
            .1,
        head
    );
    assert!(host.title(id).ends_with("discarded edit"));
}

#[test]
fn first_import_after_own_bootstrap_refuses_invalid_inherited_policy() {
    use crate::task_sync::{
        TaskSyncRefusal::{DestinationFileLimit, DestinationNotFile},
        directory::MAX_FILE_BYTES,
    };

    enum Policy {
        Executable,
        Directory,
        Oversized,
    }

    for (name, policy) in [
        (".gitignore", Policy::Executable),
        (".gitattributes", Policy::Executable),
        (".gitignore", Policy::Directory),
        (".gitattributes", Policy::Oversized),
    ] {
        let exchange = Exchange::unborn(0);
        let a = &exchange.a;
        let path = format!(".engram/{name}");
        let file = exchange.checkout.join(&path);
        fs::create_dir(exchange.checkout.join(".engram")).unwrap();
        let expected = match policy {
            Policy::Executable => {
                fs::write(file, "# Task sync policy\n").unwrap();
                DestinationNotFile
            }
            Policy::Directory => {
                fs::create_dir(&file).unwrap();
                fs::write(file.join("README"), "Not a policy file\n").unwrap();
                DestinationNotFile
            }
            Policy::Oversized => {
                let mut comments = b"#\n".repeat(usize::try_from(MAX_FILE_BYTES / 2).unwrap());
                comments.push(b'#');
                fs::write(file, comments).unwrap();
                DestinationFileLimit
            }
        };
        exchange.git(&["config", "core.filemode", "false"]);
        exchange.git(&["add", "--", &path]);
        if matches!(policy, Policy::Executable) {
            exchange.git(&["update-index", "--chmod=+x", "--", &path]);
        }
        exchange.git(&["commit", "-m", "Publish only the invalid policy entry"]);

        a.add("authored after the policy commit");
        let publication = a
            .service
            .export_task_sync_data_folder(&exchange.data(), &profile(), false, None, now())
            .unwrap();
        assert_eq!((publication.route, publication.written), ("bootstrap", 1));
        exchange.commit("Publish the exact first export");

        let data = exchange.data();
        let before = a.service.task_sync_folder_head(&profile(), now()).unwrap();
        let journal = owned_write(&a.service, &data).unwrap();
        let refused = a
            .service
            .import_task_sync_data_folder(&data, None, false, false, None, now())
            .unwrap_err();
        assert_refused(&refused, expected, &path);
        assert_eq!(
            a.service.task_sync_folder_head(&profile(), now()).unwrap(),
            before
        );
        assert_eq!(owned_write(&a.service, &data).as_ref(), Some(&journal));
    }
}

#[test]
fn bound_rebuild_confirmation_refuses_an_ignored_held_task_copy() {
    let exchange = Exchange::new(2);
    let host = &exchange.a;
    let service = &host.service;
    let held = exchange.ids()[0];
    let relative = format!("tasks/{}.json", held.0);
    let path = exchange.checkout.join(".engram").join(&relative);
    let previous = fs::read(&path).unwrap();
    host.claim(held, now());
    fs::remove_file(&path).unwrap();
    fs::write(
        exchange.checkout.join(".engram/.gitignore"),
        format!("/{relative}\n"),
    )
    .unwrap();
    exchange.commit("Remove the held task and ignore its restored copy");
    let imported = service
        .import_task_sync_data_folder(&exchange.data(), None, false, false, None, now())
        .unwrap();
    assert!(
        imported.result.tasks.iter().any(|entry| entry.task == held
            && entry.status == crate::storage::TaskSyncTaskStatus::Held
            && entry.reason.as_deref() == Some("active_run")),
        "{:?}",
        imported.result
    );
    assert!(
        service
            .task_sync_folder_head(&profile(), now())
            .unwrap()
            .unwrap()
            .1
            .pending
            .contains_key(&held)
    );
    fs::write(&path, previous).unwrap();
    host.add("Independent planning for the rebuild");
    let rebuilt = service
        .export_task_sync_data_folder(&exchange.data(), &profile(), true, None, now())
        .unwrap();
    assert_eq!((rebuilt.route, rebuilt.task_count), ("rebuild", 3));
    exchange.commit("Publish the exact rebuild without the ignored copy");
    let data = exchange.data();
    let before = service.task_sync_folder_head(&profile(), now()).unwrap();
    let journal = owned_write(service, &data).unwrap();
    let _ = crate::task_sync::git::take_blob_reads();
    let refused = service
        .import_task_sync_data_folder(&data, None, false, false, None, now())
        .unwrap_err();
    assert_basis_refusal(&refused, "--rebuild --basis");
    assert_eq!(crate::task_sync::git::take_blob_reads(), [] as [String; 0]);
    let refused = service
        .export_task_sync_data_folder(&data, &profile(), false, None, now())
        .unwrap_err();
    assert_basis_refusal(&refused, "--rebuild --basis");
    assert_eq!(crate::task_sync::git::take_blob_reads(), [] as [String; 0]);
    assert_eq!(
        service.task_sync_folder_head(&profile(), now()).unwrap(),
        before
    );
    assert_eq!(owned_write(service, &data), Some(journal));
}

#[test]
fn saved_basis_rebuild_keeps_matching_existing_members_beside_held_edits() {
    let exchange = Exchange::new(2);
    let host = &exchange.a;
    let service = &host.service;
    let ids = exchange.ids();
    let held = ids[0];
    let matching = ids[1];
    let write_incoming = |id, title: &str| {
        let path = exchange.checkout.join(format!(".engram/tasks/{id}.json"));
        let mut document: crate::task_sync::TaskDocument =
            crate::task_sync::parse(&fs::read(&path).unwrap()).unwrap();
        document.title = title.into();
        fs::write(path, crate::task_sync::pretty(&document).unwrap()).unwrap();
        exchange.commit(title);
    };
    let import = |basis, rebuild| {
        service.import_task_sync_data_folder(&exchange.data(), basis, rebuild, false, None, now())
    };

    host.claim(held, now());
    write_incoming(held.0, "Hold the peer edit during a local claim");
    let partial = import(None, false).unwrap();
    assert!(
        partial.result.tasks.iter().any(
            |task| task.task == held && task.status == crate::storage::TaskSyncTaskStatus::Held
        )
    );

    host.rename(&[matching], "renamed locally");
    let rebuilt = service
        .export_task_sync_data_folder(&exchange.data(), &profile(), true, None, now())
        .unwrap();
    assert_eq!((rebuilt.route, rebuilt.task_count), ("rebuild", 2));
    let basis = saved_export_basis(&exchange);
    exchange.commit("Publish the rebuild beside the held edit");
    let recovered = import(Some(&basis), true).unwrap();
    assert_eq!(recovered.route, "rebuild");
    // The rebuild updated the comparison baseline without applying a task edit.
    assert!(recovered.result.changed);
    assert_eq!(recovered.result.tasks.len(), 1);
    let task = &recovered.result.tasks[0];
    assert_eq!(
        (task.task, task.status),
        (held, crate::storage::TaskSyncTaskStatus::Held)
    );

    write_incoming(matching.0, "Peer edits the matching task after the rebuild");
    let result = import(None, false).unwrap();
    assert_eq!(result.route, "incremental");
    assert_eq!(
        host.title(matching),
        "Peer edits the matching task after the rebuild"
    );
}

#[test]
fn saved_basis_rebuild_imports_a_clean_ident_checkout_with_a_held_task() {
    use crate::task_sync::{
        directory::{self, DestinationBasis},
        memories,
    };

    let mut exchange = Exchange::unborn(2);
    let disclosed = crate::task_sync::progress::ExportProfile {
        include_notes: true,
        origin_machine: Some("fixture".into()),
    };
    exchange.tree.project.notes_included = true;
    directory::write_data_folder(&exchange.data(), &exchange.tree, &disclosed).unwrap();
    exchange.commit("Publish the shared planning with notes");
    let host = &exchange.a;
    let service = &host.service;
    service
        .import_task_sync_data_folder(
            &exchange.data(),
            Some(&DestinationBasis::Empty),
            false,
            false,
            None,
            now(),
        )
        .unwrap();
    let held = exchange.ids()[0];
    let relative = format!(".engram/tasks/{}.json", held.0);
    let path = exchange.checkout.join(&relative);
    host.claim(held, now());

    publish_ident_peer_edit(&exchange, &path);
    let receipt = service
        .import_task_sync_data_folder(&exchange.data(), None, false, false, None, now())
        .unwrap();
    assert!(receipt.result.tasks.iter().any(
        |entry| entry.task == held && entry.status == crate::storage::TaskSyncTaskStatus::Held
    ));

    host.add("Independent planning for the rebuild");
    let rebuilt = service
        .export_task_sync_data_folder(
            &exchange.data(),
            &disclosed,
            true,
            Some(combined_export()),
            now(),
        )
        .unwrap();
    assert_eq!(rebuilt.route, "rebuild");
    let basis = saved_export_basis(&exchange);
    exchange.commit("Publish the rebuild while retaining the held peer edit");
    fs::remove_file(&path).unwrap();
    exchange.git(&["checkout", "--", &relative]);
    assert!(
        fs::read_to_string(&path)
            .unwrap()
            .contains("Git expands $Id: ")
    );
    let data = exchange.data();
    let fence = memories::directory::publication_lock(&data).unwrap();
    let options = BTreeMap::new();
    let import = |basis, rebuild| {
        service.import_task_sync_data_folder_with_memory_options(
            &data,
            basis,
            rebuild,
            false,
            &fence,
            &options,
            now(),
        )
    };
    let refused = import(None, false).unwrap_err();
    assert_basis_refusal(&refused, "--rebuild --basis");
    assert!(owned_write(service, &data).is_some());

    let loose = add_ignored_rebuild_memory(&exchange);
    assert_rebuild_basis_required(&import(Some(&basis), true).unwrap_err());
    assert!(owned_write(service, &data).is_some());
    fs::remove_file(loose.join("head.json")).unwrap();
    fs::remove_dir(loose).unwrap();
    let recovered = import(Some(&basis), true).unwrap();
    assert_eq!(
        (recovered.route, recovered.result.task_count),
        ("rebuild", 3)
    );
    let (_, recorded) = service
        .task_sync_folder_head(&disclosed, now())
        .unwrap()
        .unwrap();
    assert_eq!(
        recorded.import_basis().unwrap().commit,
        data.head_commit().unwrap()
    );
    assert!(recorded.pending.contains_key(&held));
    assert!(owned_write(service, &data).is_none());
}

fn publish_ident_peer_edit(exchange: &Exchange, path: &std::path::Path) {
    use crate::task_sync::{
        SharedActor, TaskDocument,
        notes::{SharedNote, SharedNoteKind},
        pretty,
    };

    let mut document: TaskDocument = crate::task_sync::parse(&fs::read(path).unwrap()).unwrap();
    document.title = "Peer edit with $Id$".into();
    document.notes.push(SharedNote {
        id: crate::ObjectId::mint(),
        kind: SharedNoteKind::Generic,
        body: "Git expands $Id$ here".into(),
        author: SharedActor {
            actor_id: "peer".into(),
            actor_kind: "planner".into(),
        },
        recorded_at: now(),
        origin_machine: "peer".into(),
    });
    fs::write(path, pretty(&document).unwrap()).unwrap();
    fs::write(
        exchange.checkout.join(".engram/.gitattributes"),
        "tasks/*.json ident\n",
    )
    .unwrap();
    exchange.commit("Publish a held peer edit and its checkout rule");
}

fn add_ignored_rebuild_memory(exchange: &Exchange) -> std::path::PathBuf {
    use crate::task_sync::memories;

    let loose = exchange.checkout.join(".engram/memories/second");
    fs::create_dir_all(&loose).unwrap();
    let selection = serde_json::json!({
        "format": memories::FORMAT,
        "project_id": exchange.tree.project.project_id,
        "key": "second",
        "head": {
            "state": "tombstone",
            "source": {
                "actor_id": "peer", "actor_kind": "planner",
                "reason": "Retire a shared key", "remembered_at": now(),
            },
        },
    });
    fs::write(
        loose.join("head.json"),
        serde_json::to_vec(&selection).unwrap(),
    )
    .unwrap();
    let excludes = exchange
        .checkout
        .parent()
        .unwrap()
        .join("ignore-rebuild-memory");
    fs::write(&excludes, "/.engram/memories/second/\n").unwrap();
    exchange.git(&["config", "core.excludesFile", &git_path(&excludes)]);
    exchange.git(&["check-ignore", "--", ".engram/memories/second/head.json"]);
    loose
}

#[test]
fn inexact_continued_export_requires_a_rebuild_even_after_confirmed_bootstrap() {
    let exchange = Exchange::unborn(0);
    let a = &exchange.a;
    let task = a.add("authored here");
    let export = || {
        a.service
            .export_task_sync_data_folder(&exchange.data(), &profile(), false, None, now())
            .unwrap()
    };
    export();
    exchange.commit("Publish the bootstrap");
    let import = || {
        a.service
            .import_task_sync_data_folder(&exchange.data(), None, false, false, None, now())
    };
    assert_eq!(import().unwrap().route, "unchanged");
    assert!(
        a.service
            .task_sync_folder_head(&profile(), now())
            .unwrap()
            .unwrap()
            .1
            .source
            .is_none()
    );
    a.rename(&[task], "first edit");
    a.rename(&[task], "second edit");
    assert_eq!(export().written, 1);
    let basis = saved_export_basis(&exchange);
    let path = exchange
        .checkout
        .join(format!(".engram/tasks/{}.json", task.0));
    let saved_task = fs::read(&path).unwrap();
    exchange.git(&["restore", "--worktree", "--", ".engram"]);
    assert_basis_refusal(&import().unwrap_err(), "--rebuild --basis");
    assert!(owned_write(&a.service, &exchange.data()).is_some());
    assert!(a.title(task).ends_with("second edit"));

    // An operator commits the merged planning, preserving the saved edit.
    exchange.git(&[
        "commit",
        "--allow-empty",
        "-m",
        "Advance past the export parent",
    ]);
    fs::write(path, saved_task).unwrap();
    exchange.commit("Keep the saved edit in the merged folder");
    let refusal = import().unwrap_err();
    assert_basis_refusal(&refusal, "--rebuild --basis");
    assert!(refusal.to_string().contains("local edits you want to keep"));
    let receipt = a
        .service
        .import_task_sync_data_folder(&exchange.data(), Some(&basis), true, false, None, now())
        .unwrap();
    assert_eq!(receipt.route, "rebuild");
    assert!(a.title(task).ends_with("second edit"));
    assert!(owned_write(&a.service, &exchange.data()).is_some());
    assert_eq!(
        a.service
            .task_sync_folder_head(&profile(), now())
            .unwrap()
            .unwrap()
            .1
            .import_basis()
            .unwrap()
            .commit,
        exchange.data().head_commit().unwrap()
    );
    assert_eq!(export().route, "unchanged");
}

#[test]
fn saved_basis_rebuild_guards_published_note_withdrawal_after_separate_baseline_advance() {
    use crate::task_sync::{
        directory::{self, DestinationBasis},
        progress::ExportProfile,
    };

    let temp = tempfile::tempdir().unwrap();

    let exchange = Exchange::unborn(0);
    let task_a = exchange.a.add("task with published note");
    let task_b = exchange.a.add("independent task");
    let service = &exchange.a.service;
    let notes_profile = ExportProfile {
        include_notes: true,
        origin_machine: Some("host-a".into()),
    };
    service
        .export_task_sync_data_folder(&exchange.data(), &notes_profile, false, None, now())
        .unwrap();
    exchange.commit("Publish initial notes-enabled folder");
    service
        .import_task_sync_data_folder(&exchange.data(), None, false, false, None, now())
        .unwrap();

    // Add a local native note on task_a, export and commit the exact own write
    // so the retained confirmation witness holds task_a's published note.
    let note = add_local_observation(
        &exchange,
        task_a,
        "published-note",
        "Note published by exact export",
    );
    service
        .export_task_sync_data_folder(&exchange.data(), &notes_profile, false, None, now())
        .unwrap();
    exchange.commit("Commit exact own export publishing native note");
    let task_a_path = exchange
        .data()
        .checkout
        .join(format!(".engram/tasks/{}.json", task_a.0));
    let published_bytes = fs::read(&task_a_path).unwrap();

    // A separate folder import advances SQLite's planning baseline on task_b
    // without admitting task_a's newly published note.
    let local_before = service
        .export_task_sync_folder(&notes_profile, now())
        .unwrap();
    let sep_basis_dir = temp.path().join("sep-basis-notes");
    directory::write_folder(&sep_basis_dir, &local_before.tree, &notes_profile).unwrap();
    let sep_basis = DestinationBasis::Recorded(Box::new(
        directory::read_folder_basis(&sep_basis_dir.join("project.json")).unwrap(),
    ));
    let mut sep_tree = local_before.tree.clone();
    sep_tree
        .tasks
        .iter_mut()
        .find(|task| task.id == task_b)
        .unwrap()
        .title = "Separate baseline advance on task_b".into();
    // Keep task_a without the new note so the separate import does not admit it.
    sep_tree
        .tasks
        .iter_mut()
        .find(|task| task.id == task_a)
        .unwrap()
        .notes
        .retain(|candidate| candidate.id != note);
    let sep_dir = temp.path().join("sep-import-notes");
    directory::write_folder(&sep_dir, &sep_tree, &notes_profile).unwrap();
    let sep_folder = directory::read_folder(&sep_dir).unwrap();
    service
        .import_task_sync_folder(&sep_folder, &sep_basis, false, now())
        .unwrap();

    // A descendant Git commit withdraws the published note from task_a.
    let mut withdrawn: crate::task_sync::TaskDocument =
        crate::task_sync::parse(&published_bytes).unwrap();
    withdrawn.notes.retain(|candidate| candidate.id != note);
    fs::write(&task_a_path, crate::task_sync::pretty(&withdrawn).unwrap()).unwrap();
    exchange.commit("Descendant commit withdraws published note");

    // Prepare a saved basis from the post-separate-import store and attempt
    // explicit `--rebuild --basis`. Dropping the stale confirmation must still
    // guard the witness's published unadmitted native note and refuse.
    let local_after = service
        .export_task_sync_folder(&notes_profile, now())
        .unwrap();
    let recovery_basis_dir = temp.path().join("recovery-basis-notes");
    directory::write_folder(&recovery_basis_dir, &local_after.tree, &notes_profile).unwrap();
    let recovery_basis = DestinationBasis::Recorded(Box::new(
        directory::read_folder_basis(&recovery_basis_dir.join("project.json")).unwrap(),
    ));
    let head_before = service
        .task_sync_folder_head(&notes_profile, now())
        .unwrap();
    let refused = service
        .import_task_sync_data_folder(
            &exchange.data(),
            Some(&recovery_basis),
            true,
            false,
            None,
            now(),
        )
        .unwrap_err();
    assert!(
        matches!(
            refused.downcast_ref::<crate::storage::StoreError>(),
            Some(crate::storage::StoreError::TaskSyncRefused {
                refusal: crate::task_sync::TaskSyncRefusal::DivergentPlanning,
                ..
            })
        ),
        "{refused:#}"
    );
    assert!(
        refused
            .to_string()
            .contains("unconfirmed published note that was not admitted"),
        "{refused:#}"
    );
    assert_eq!(
        service
            .task_sync_folder_head(&notes_profile, now())
            .unwrap(),
        head_before
    );

    // Restoring the published note in Git lets the saved-basis rebuild succeed
    // and admit the note cleanly.
    fs::write(&task_a_path, &published_bytes).unwrap();
    exchange.commit("Restore published note for safe saved-basis rebuild");
    let rebuilt = service
        .import_task_sync_data_folder(
            &exchange.data(),
            Some(&recovery_basis),
            true,
            false,
            None,
            now(),
        )
        .unwrap();
    assert_eq!(rebuilt.route, "rebuild");
}

#[test]
fn a_competing_data_commit_during_memory_preflight_leaves_no_export_to_replay() {
    use crate::task_sync::{
        data_worktree::{CommandRead, ReadSelection},
        memories,
    };

    let exchange = Exchange::new(2);
    let project = &exchange.tree.project.project_id;
    let marker = exchange.data().code_checkout.join(".engram-project");
    fs::write(&marker, &project.0).unwrap();
    let selection = CommandRead::observe_project(&marker, project, "engram-data").unwrap();
    let data = selection.worktree();
    let held = memories::directory::publication_lock(data).unwrap();
    let basis = memories::directory::committed(&selection, project).unwrap();
    let basis = &basis;
    let folder_head = || {
        exchange
            .a
            .service
            .task_sync_folder_head(&profile(), now())
            .unwrap()
    };
    let enrolled = folder_head();
    let ids = exchange.ids();
    exchange.a.rename(&ids[..1], "edited on A");
    let paths = ids
        .iter()
        .map(|id| format!("tasks/{}.json", id.0))
        .chain(["project.json".into()])
        .collect::<Vec<_>>();
    let folder = exchange.checkout.join(".engram");
    let before = preimages(&folder, paths.iter());
    assert!(owned_write(&exchange.a.service, data).is_none());

    let resolutions = BTreeMap::new();
    let memory_export = super::FolderMemoryExport {
        selected: basis,
        resolutions: &resolutions,
        recovery_basis_matches: None,
        admit: Box::new(|captured| {
            // A native Git commit changes the selected HEAD without changing any files.
            exchange.git(&["commit", "--allow-empty", "-m", "Competing data commit"]);
            let mut complete = basis.clone();
            complete.extend(captured.keys.clone());
            let bytes = memories::directory::preflight_component(
                &selection, basis, &complete, false, project, None,
            )?;
            let files = memories::directory::publication_changes(data, basis, &complete, false)?;
            Ok(super::FolderMemoryAdmission {
                bytes,
                files,
                clear_capability_staging: None,
                publish: Box::new(move |task_bytes| {
                    memories::directory::write_admitted(
                        data,
                        basis,
                        &complete,
                        false,
                        &held,
                        project,
                        usize::try_from(task_bytes)?,
                    )
                }),
            })
        }),
    };
    let refusal = exchange
        .a
        .service
        .export_task_sync_data_folder(data, &profile(), true, Some(memory_export), now())
        .unwrap_err();
    let message = format!("{refusal:#}");
    assert!(
        message.contains("HEAD changed since observation")
            || message.contains("data worktree changed since observation"),
        "{message}"
    );
    assert_ne!(exchange.data().head_commit(), data.head_commit());
    assert_eq!(folder_head(), enrolled);
    assert!(owned_write(&exchange.a.service, data).is_none());
    assert_eq!(preimages(&folder, paths.iter()), before);
    assert!(!folder.join("memories").exists());
}

#[test]
fn committed_rebuild_basis_import_handles_dry_run_replay_and_held_tasks_with_post_rebuild_edits() {
    use crate::{
        storage::TaskSyncTaskStatus,
        task_sync::{
            TaskSyncRefusal::DivergentPlanning,
            directory::{DestinationBasis, read_folder_basis, write_data_folder},
        },
    };

    // Part 1: dry-run parity, real apply, and idempotent repeat on a first-store
    // unbound rebuild with post-rebuild local edits.
    {
        let exchange = Exchange::unborn(1);
        let service = &exchange.a.service;
        write_data_folder(&exchange.data(), &exchange.tree, &profile()).unwrap();
        exchange.commit("Seed prior branch commit");
        let task = exchange.a.add("First-store rebuilt task");
        let rebuilt = service
            .export_task_sync_data_folder(&exchange.data(), &profile(), true, None, now())
            .unwrap();
        assert_eq!(rebuilt.route, "rebuild");
        let basis = DestinationBasis::Recorded(Box::new(
            read_folder_basis(&exchange.checkout.join(".engram/project.json")).unwrap(),
        ));
        exchange.commit("Commit first-store rebuild");
        exchange.a.rename(&[task], "edited locally after rebuild");

        let preview = service
            .import_task_sync_data_folder(&exchange.data(), Some(&basis), true, true, None, now())
            .unwrap();
        assert!(preview.result.dry_run);
        assert!(preview.result.changed);
        assert!(owned_write(service, &exchange.data()).is_some());

        let applied = service
            .import_task_sync_data_folder(&exchange.data(), Some(&basis), true, false, None, now())
            .unwrap();
        assert!(!applied.result.dry_run);
        assert_eq!(applied.result.changed, preview.result.changed);
        assert!(owned_write(service, &exchange.data()).is_none());

        let replayed = service
            .import_task_sync_data_folder(&exchange.data(), Some(&basis), true, false, None, now())
            .unwrap();
        assert_eq!(replayed.result, applied.result);
        assert!(
            exchange
                .a
                .title(task)
                .ends_with("edited locally after rebuild")
        );

        let next = service
            .export_task_sync_data_folder(&exchange.data(), &profile(), false, None, now())
            .unwrap();
        assert_eq!((next.route, next.written), ("incremental", 1));
    }

    // Part 2: a held task kept during rebuild stays held (never dropped) when a
    // different task is edited locally after rebuild; editing the held task
    // itself still refuses as DivergentPlanning.
    {
        let (exchange, peer) = Exchange::with_peer(2);
        let ids = exchange.ids();
        let held = ids[0];
        let other = ids[1];
        let claim = exchange.a.claim(held, now());
        peer.rename(&[held], "peer edit while held");
        peer.service
            .export_task_sync_data_folder(&exchange.data(), &profile(), false, None, now())
            .unwrap();
        exchange.commit("Peer edits held task");
        peer.service
            .import_task_sync_data_folder(&exchange.data(), None, false, false, None, now())
            .unwrap();
        let partial = exchange
            .a
            .service
            .import_task_sync_data_folder(&exchange.data(), None, false, false, None, now())
            .unwrap();
        assert_eq!(
            partial
                .result
                .tasks
                .iter()
                .find(|task| task.task == held)
                .unwrap()
                .status,
            TaskSyncTaskStatus::Held
        );

        let rebuilt = exchange
            .a
            .service
            .export_task_sync_data_folder(&exchange.data(), &profile(), true, None, now())
            .unwrap();
        assert_eq!(rebuilt.route, "rebuild");
        let basis = DestinationBasis::Recorded(Box::new(
            read_folder_basis(&exchange.checkout.join(".engram/project.json")).unwrap(),
        ));
        exchange.commit("Commit rebuild with held task");

        // Edit the non-held task after rebuild: basis import succeeds, keeps
        // the held task Held, and queues only `other` for incremental export.
        exchange.a.rename(&[other], "edited other after rebuild");
        let preview_ok = exchange
            .a
            .service
            .import_task_sync_data_folder(&exchange.data(), Some(&basis), true, true, None, now())
            .unwrap();
        assert_eq!(
            preview_ok
                .result
                .tasks
                .iter()
                .find(|task| task.task == held)
                .unwrap()
                .status,
            TaskSyncTaskStatus::Held
        );

        // Editing the held task locally after rebuild MUST still refuse as
        // DivergentPlanning on dry-run and real import.
        let held_title_before = exchange.a.title(held);
        let revise_held = |title: String, key: &str| {
            let mut store = crate::SqliteStore::open(exchange.a.database()).unwrap();
            let current = store.get_work_item(held).unwrap();
            store
                .revise_work(
                    &crate::ReviseWorkRequest {
                        work_id: held,
                        expected_revision: current.revision,
                        patch: crate::WorkRevisionPatch {
                            title: Some(title),
                            ..Default::default()
                        },
                        authority: crate::WorkPlanningAuthority::Claim {
                            run_id: claim.run_id,
                            holder: claim.holder.clone(),
                            claim_id: claim.claim_id,
                            claim_fence: claim.fence,
                        },
                        actor: crate::ActorContext {
                            actor_id: "planner".into(),
                            actor_kind: "test_agent".into(),
                            assurance: crate::domain::AssuranceLevel::Asserted,
                            run_id: Some(claim.run_id.0.to_string()),
                            session_id: Some(claim.holder.clone()),
                            source_tool: None,
                            source_skill: None,
                            provenance_chain: Vec::new(),
                            reason: "holder planning revision on held task".into(),
                        },
                        idempotency_key: key.into(),
                        updated_at: now(),
                    },
                    &crate::DevelopmentNoopRedactor,
                )
                .unwrap();
        };
        revise_held(
            format!("{held_title_before} conflicting local edit on held"),
            "edit-held-title",
        );
        let refused = exchange
            .a
            .service
            .import_task_sync_data_folder(&exchange.data(), Some(&basis), true, false, None, now())
            .unwrap_err();
        assert_refused(&refused, DivergentPlanning, &held.0.to_string());
        // Restore held task's title to verify the held-task preservation path
        // commits cleanly and exports only `other` incrementally.
        revise_held(held_title_before, "restore-held-title");

        let imported = exchange
            .a
            .service
            .import_task_sync_data_folder(&exchange.data(), Some(&basis), true, false, None, now())
            .unwrap();
        assert_eq!(imported.route, "rebuild");
        assert_eq!(
            imported
                .result
                .tasks
                .iter()
                .find(|task| task.task == held)
                .unwrap()
                .status,
            TaskSyncTaskStatus::Held
        );
        let next = exchange
            .a
            .service
            .export_task_sync_data_folder(&exchange.data(), &profile(), false, None, now())
            .unwrap();
        assert_eq!((next.route, next.written), ("incremental", 1));
        assert!(
            exchange
                .a
                .title(other)
                .ends_with("edited other after rebuild")
        );
    }

    // Part 3: an uncommitted (discarded) rebuild NEVER supplies an owned
    // rebuild basis: an unpublished local edit on task A must not be
    // overwritten by a peer edit on A when task B also changed locally.
    {
        let (exchange, peer) = Exchange::with_peer(2);
        let ids = exchange.ids();
        let task_a = ids[0];
        let task_b = ids[1];
        exchange.a.rename(&[task_a], "unpublished local edit on A");
        let rebuilt = exchange
            .a
            .service
            .export_task_sync_data_folder(&exchange.data(), &profile(), true, None, now())
            .unwrap();
        assert_eq!(rebuilt.route, "rebuild");
        let saved = exchange.root().join("discarded-rebuild-basis.json");
        fs::copy(exchange.checkout.join(".engram/project.json"), &saved).unwrap();
        let basis = DestinationBasis::Recorded(Box::new(read_folder_basis(&saved).unwrap()));

        // Discard the rebuild files without committing, advance the data branch
        // with a peer commit that edits A only, and edit B locally.
        exchange.git(&["checkout", "--", ".engram"]);
        peer.rename(&[task_a], "peer edit on A");
        peer.service
            .export_task_sync_data_folder(&exchange.data(), &profile(), false, None, now())
            .unwrap();
        exchange.commit("Peer edits A while A's rebuild was discarded");
        exchange.a.rename(&[task_b], "local edit on B");

        let refused = exchange
            .a
            .service
            .import_task_sync_data_folder(&exchange.data(), Some(&basis), true, false, None, now())
            .unwrap_err();
        assert_refused(&refused, DivergentPlanning, "locally changed planning");
        assert!(
            exchange
                .a
                .title(task_a)
                .ends_with("unpublished local edit on A")
        );
        assert!(exchange.a.title(task_b).ends_with("local edit on B"));
    }

    // Part 4: an ordinary bootstrap export (without --rebuild) does NOT gain
    // the rebuild-basis exception via `import --rebuild --basis`.
    {
        let exchange = Exchange::unborn(0);
        let task = exchange.a.add("Bootstrap task");
        let exported = exchange
            .a
            .service
            .export_task_sync_data_folder(&exchange.data(), &profile(), false, None, now())
            .unwrap();
        assert_eq!(exported.route, "bootstrap");
        let basis = DestinationBasis::Recorded(Box::new(
            read_folder_basis(&exchange.checkout.join(".engram/project.json")).unwrap(),
        ));
        exchange.commit("Commit ordinary bootstrap export");
        exchange.a.rename(&[task], "edited after bootstrap");

        let refused = exchange
            .a
            .service
            .import_task_sync_data_folder(&exchange.data(), Some(&basis), true, false, None, now())
            .unwrap_err();
        assert_refused(&refused, DivergentPlanning, "locally changed planning");
        assert!(exchange.a.title(task).ends_with("edited after bootstrap"));
    }
}

#[test]
fn committed_rebuild_basis_import_enforces_git_provenance_for_held_and_unborn_rebuilds() {
    use crate::{
        storage::TaskSyncTaskStatus,
        task_sync::{
            TaskSyncRefusal::DivergentPlanning,
            directory::{DestinationBasis, read_folder_basis},
        },
    };

    // Part 5: a held-task rebuild that changed only project.json and was
    // discarded without committing (leaving HEAD at the original parent with
    // the same task tree) MUST refuse as DivergentPlanning.
    {
        let (exchange, peer) = Exchange::with_peer(2);
        let ids = exchange.ids();
        let held = ids[0];
        let other = ids[1];
        let _claim = exchange.a.claim(held, now());
        peer.rename(&[held], "peer edit while held");
        peer.service
            .export_task_sync_data_folder(&exchange.data(), &profile(), false, None, now())
            .unwrap();
        exchange.commit("Peer edits held task");
        peer.service
            .import_task_sync_data_folder(&exchange.data(), None, false, false, None, now())
            .unwrap();
        let partial = exchange
            .a
            .service
            .import_task_sync_data_folder(&exchange.data(), None, false, false, None, now())
            .unwrap();
        assert_eq!(
            partial
                .result
                .tasks
                .iter()
                .find(|task| task.task == held)
                .unwrap()
                .status,
            TaskSyncTaskStatus::Held
        );

        let rebuilt = exchange
            .a
            .service
            .export_task_sync_data_folder(&exchange.data(), &profile(), true, None, now())
            .unwrap();
        assert_eq!(rebuilt.route, "rebuild");
        let saved = exchange.root().join("discarded-held-rebuild-basis.json");
        fs::copy(exchange.checkout.join(".engram/project.json"), &saved).unwrap();
        let basis = DestinationBasis::Recorded(Box::new(read_folder_basis(&saved).unwrap()));

        // Discard the rebuild envelope without committing, then edit `other`.
        exchange.git(&["checkout", "--", ".engram"]);
        exchange
            .a
            .rename(&[other], "edited after discarded held rebuild");
        let refused = exchange
            .a
            .service
            .import_task_sync_data_folder(&exchange.data(), Some(&basis), true, false, None, now())
            .unwrap_err();
        assert_refused(&refused, DivergentPlanning, "locally changed planning");
        assert!(
            exchange
                .a
                .title(other)
                .ends_with("edited after discarded held rebuild")
        );
    }

    // Part 6: a committed held-task rebuild followed by a descendant peer
    // commit touching a third unrelated task admits the peer edit, keeps the
    // held task Held, and keeps this store's post-rebuild edit owed to the
    // next incremental export.
    {
        let (exchange, peer) = Exchange::with_peer(3);
        let ids = exchange.ids();
        let held = ids[0];
        let local_edited = ids[1];
        let peer_only = ids[2];
        let _claim = exchange.a.claim(held, now());
        peer.rename(&[held], "peer edit while held");
        peer.service
            .export_task_sync_data_folder(&exchange.data(), &profile(), false, None, now())
            .unwrap();
        exchange.commit("Peer edits held task");
        peer.service
            .import_task_sync_data_folder(&exchange.data(), None, false, false, None, now())
            .unwrap();
        let partial = exchange
            .a
            .service
            .import_task_sync_data_folder(&exchange.data(), None, false, false, None, now())
            .unwrap();
        assert_eq!(
            partial
                .result
                .tasks
                .iter()
                .find(|task| task.task == held)
                .unwrap()
                .status,
            TaskSyncTaskStatus::Held
        );

        let rebuilt = exchange
            .a
            .service
            .export_task_sync_data_folder(&exchange.data(), &profile(), true, None, now())
            .unwrap();
        assert_eq!(rebuilt.route, "rebuild");
        let saved = exchange.root().join("committed-held-rebuild-basis.json");
        fs::copy(exchange.checkout.join(".engram/project.json"), &saved).unwrap();
        let basis = DestinationBasis::Recorded(Box::new(read_folder_basis(&saved).unwrap()));
        exchange.commit("Commit held-task rebuild");

        // Peer imports the rebuild commit and publishes a disjoint edit on
        // `peer_only` on top of it, while host A edits `local_edited`.
        peer.service
            .import_task_sync_data_folder(&exchange.data(), None, false, false, None, now())
            .unwrap();
        peer.rename(&[peer_only], "peer edit on third task");
        peer.service
            .export_task_sync_data_folder(&exchange.data(), &profile(), false, None, now())
            .unwrap();
        exchange.commit("Peer edits unrelated third task on top of held rebuild");
        exchange
            .a
            .rename(&[local_edited], "local edit after held rebuild");

        let imported = exchange
            .a
            .service
            .import_task_sync_data_folder(&exchange.data(), Some(&basis), true, false, None, now())
            .unwrap();
        assert_eq!(imported.route, "rebuild");
        assert_eq!(
            imported
                .result
                .tasks
                .iter()
                .find(|task| task.task == held)
                .unwrap()
                .status,
            TaskSyncTaskStatus::Held
        );
        assert!(
            exchange
                .a
                .title(peer_only)
                .ends_with("peer edit on third task")
        );
        assert!(
            exchange
                .a
                .title(local_edited)
                .ends_with("local edit after held rebuild")
        );
        let next = exchange
            .a
            .service
            .export_task_sync_data_folder(&exchange.data(), &profile(), false, None, now())
            .unwrap();
        assert_eq!((next.route, next.written), ("incremental", 1));
    }

    // Part 7: an explicit `export --rebuild` on an unborn data branch preserves
    // explicit rebuild provenance even though its first head is recorded as
    // `bootstrap`, so post-rebuild local edits still succeed on basis import.
    {
        let exchange = Exchange::unborn(0);
        let task = exchange.a.add("Unborn explicit rebuild task");
        let exported = exchange
            .a
            .service
            .export_task_sync_data_folder(&exchange.data(), &profile(), true, None, now())
            .unwrap();
        assert_eq!(exported.route, "bootstrap");
        let basis = DestinationBasis::Recorded(Box::new(
            read_folder_basis(&exchange.checkout.join(".engram/project.json")).unwrap(),
        ));
        exchange.commit("Commit explicit rebuild on unborn branch");
        exchange
            .a
            .rename(&[task], "edited after unborn explicit rebuild");

        let imported = exchange
            .a
            .service
            .import_task_sync_data_folder(&exchange.data(), Some(&basis), true, false, None, now())
            .unwrap();
        assert_eq!(imported.route, "rebuild");
        assert!(
            exchange
                .a
                .title(task)
                .ends_with("edited after unborn explicit rebuild")
        );
        let next = exchange
            .a
            .service
            .export_task_sync_data_folder(&exchange.data(), &profile(), false, None, now())
            .unwrap();
        assert_eq!((next.route, next.written), ("incremental", 1));
    }

    // Part 8: locally renaming a held task to match the carried peer document
    // B1 and releasing the claim MUST still fail held_changed as
    // DivergentPlanning even when the live full-folder fingerprint matches B1
    // and a peer publishes B2 as a descendant.
    {
        let (exchange, peer) = Exchange::with_peer(2);
        let ids = exchange.ids();
        let held = ids[0];
        let claim = exchange.a.claim(held, now());
        peer.rename(&[held], "B1");
        let peer_b1_title = peer.title(held);
        peer.service
            .export_task_sync_data_folder(&exchange.data(), &profile(), false, None, now())
            .unwrap();
        exchange.commit("Peer publishes B1 while held");
        peer.service
            .import_task_sync_data_folder(&exchange.data(), None, false, false, None, now())
            .unwrap();
        let partial = exchange
            .a
            .service
            .import_task_sync_data_folder(&exchange.data(), None, false, false, None, now())
            .unwrap();
        assert_eq!(
            partial
                .result
                .tasks
                .iter()
                .find(|task| task.task == held)
                .unwrap()
                .status,
            TaskSyncTaskStatus::Held
        );

        let rebuilt = exchange
            .a
            .service
            .export_task_sync_data_folder(&exchange.data(), &profile(), true, None, now())
            .unwrap();
        assert_eq!(rebuilt.route, "rebuild");
        let saved = exchange.root().join("held-b1-match-basis.json");
        fs::copy(exchange.checkout.join(".engram/project.json"), &saved).unwrap();
        let basis = DestinationBasis::Recorded(Box::new(read_folder_basis(&saved).unwrap()));
        exchange.commit("Commit held rebuild carrying B1");

        // Peer imports the rebuild and publishes B2 on the same held task.
        peer.service
            .import_task_sync_data_folder(&exchange.data(), None, false, false, None, now())
            .unwrap();
        peer.rename(&[held], "B2");
        peer.service
            .export_task_sync_data_folder(&exchange.data(), &profile(), false, None, now())
            .unwrap();
        exchange.commit("Peer publishes B2 descendant on held task");

        // Local claim holder renames `held` to match B1, then releases the claim.
        {
            let mut store = crate::SqliteStore::open(exchange.a.database()).unwrap();
            let current = store.get_work_item(held).unwrap();
            store
                .revise_work(
                    &crate::ReviseWorkRequest {
                        work_id: held,
                        expected_revision: current.revision,
                        patch: crate::WorkRevisionPatch {
                            title: Some(peer_b1_title.clone()),
                            ..Default::default()
                        },
                        authority: crate::WorkPlanningAuthority::Claim {
                            run_id: claim.run_id,
                            holder: claim.holder.clone(),
                            claim_id: claim.claim_id,
                            claim_fence: claim.fence,
                        },
                        actor: crate::ActorContext {
                            actor_id: "planner".into(),
                            actor_kind: "test_agent".into(),
                            assurance: crate::domain::AssuranceLevel::Asserted,
                            run_id: Some(claim.run_id.0.to_string()),
                            session_id: Some(claim.holder.clone()),
                            source_tool: None,
                            source_skill: None,
                            provenance_chain: Vec::new(),
                            reason: "match carried held title locally".into(),
                        },
                        idempotency_key: "rename-held-to-b1".into(),
                        updated_at: now(),
                    },
                    &crate::DevelopmentNoopRedactor,
                )
                .unwrap();
        }
        exchange.a.release(&claim, now());

        let refused = exchange
            .a
            .service
            .import_task_sync_data_folder(&exchange.data(), Some(&basis), true, false, None, now())
            .unwrap_err();
        assert_refused(&refused, DivergentPlanning, &held.0.to_string());
        assert_eq!(exchange.a.title(held), peer_b1_title);
    }
}

#[test]
fn interrupted_notes_off_export_refuses_dropping_unadmitted_native_decision() {
    let exchange = Exchange::new(1);
    let service = &exchange.a.service;
    let first = exchange.a.add("Task with native decision for recovery");
    // Initial baseline export with notes OFF (`profile()` has include_notes = false).
    service
        .export_task_sync_data_folder(&exchange.data(), &profile(), false, None, now())
        .unwrap();
    exchange.commit("Initial published export");

    // Record a native portable planning decision, then run an interrupted notes-off export
    // (written to the data checkout and journal, NOT committed yet).
    let mut store = crate::SqliteStore::open(exchange.a.database()).unwrap();
    let item = store.get_work_item(first).unwrap();
    let dec_id = store
        .record_work_planning_decision(
            &crate::domain::RecordWorkPlanningDecisionRequest {
                project_id: service.project_id.clone(),
                work_id: first,
                expected_work_revision: item.revision,
                session_id: crate::SessionId("architect/main".into()),
                body: "Decision written to interrupted notes-off export".into(),
                actor: crate::ActorContext {
                    actor_id: "architect/main".into(),
                    actor_kind: "agent".into(),
                    assurance: crate::domain::AssuranceLevel::Asserted,
                    run_id: None,
                    session_id: Some(crate::SessionId("architect/main".into())),
                    source_tool: None,
                    source_skill: None,
                    provenance_chain: Vec::new(),
                    reason: "test decision".into(),
                },
                idempotency_key: "dec-interrupted-notes-off".into(),
                recorded_at: now(),
            },
            &crate::DevelopmentNoopRedactor,
        )
        .unwrap()
        .evidence;
    drop(store);

    service
        .export_task_sync_data_folder(&exchange.data(), &profile(), false, None, now())
        .unwrap();
    let basis = crate::task_sync::directory::DestinationBasis::Recorded(Box::new(
        crate::task_sync::directory::read_folder_basis(
            &exchange.checkout.join(".engram/project.json"),
        )
        .unwrap(),
    ));
    let write = owned_write(service, &exchange.data()).expect("retained export write");
    assert!(
        !super::task_sync_folder_export::unconfirmed_note_removal(
            &exchange.data(),
            &write,
            |work, id| Ok(service.read_store_at(now())?.task_sync_note_was_admitted(
                &service.project_id,
                work,
                id
            )?),
        )
        .unwrap(),
        "while the exported file retains the decision, no removal is detected"
    );

    // Drop the decision from the checkout file, commit that changed tree, and invoke
    // the actual service-level recovery entry point (`import_task_sync_data_folder`)
    // with `notes_included: false` — proving the service caller refuses dropping
    // an unadmitted native decision!
    let task_path = exchange
        .data()
        .checkout
        .join(format!(".engram/tasks/{}.json", first.0));
    let mut doc: crate::task_sync::TaskDocument =
        crate::task_sync::parse(&fs::read(&task_path).unwrap()).unwrap();
    assert_eq!(doc.decisions.len(), 1);
    assert_eq!(doc.decisions[0].id, dec_id);
    doc.decisions.clear();
    fs::write(&task_path, crate::task_sync::pretty(&doc).unwrap()).unwrap();
    exchange.commit("Commit folder with unadmitted native decision dropped");

    let refused = service
        .import_task_sync_data_folder(&exchange.data(), Some(&basis), false, false, None, now())
        .unwrap_err();
    assert!(
        refused
            .to_string()
            .contains("cannot verify whether removed notes were published by this host"),
        "service-level notes-off recovery must refuse dropping an unadmitted native decision, got: {refused:#}"
    );
}
