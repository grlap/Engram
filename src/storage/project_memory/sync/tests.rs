use super::super::{SessionId, advance_project_memory_state_on, derived_project_memory_state_on};
use super::*;
use crate::task_sync::memories::{MergeInputs, SeedManifestEntry};
use chrono::{TimeZone, Utc};

fn actor() -> ActorContext {
    ActorContext {
        actor_id: "memory-sync-recorder".into(),
        actor_kind: "agent".into(),
        assurance: crate::domain::AssuranceLevel::Asserted,
        run_id: None,
        session_id: Some(SessionId("memory-sync-session".into())),
        source_tool: Some("task-sync".into()),
        source_skill: None,
        provenance_chain: Vec::new(),
        reason: "test explicit memory exchange".into(),
    }
}

fn forget(store: &mut SqliteStore, recorder: ActorContext) {
    store
        .forget_project_memory(
            &ForgetProjectMemoryRequest {
                project_id: crate::ProjectId("sync-project".into()),
                session_id: recorder.session_id.clone().unwrap(),
                key: "rule".into(),
                actor: recorder,
                created_at: Utc.timestamp_millis_opt(20000).unwrap(),
            },
            &DevelopmentNoopRedactor,
        )
        .unwrap();
}

#[test]
fn memory_sync_tombstone_export_requires_every_selected_revision_locally() {
    let mut a = SqliteStore::open_in_memory().unwrap();
    let mut b = SqliteStore::open_in_memory().unwrap();
    remember(&mut a, "a1", false);
    let first = capture(&a, None);
    import(&mut b, &first, false, None).unwrap();
    remember(&mut b, "b2", true);
    let newer = capture(&b, Some(&first));
    forget(&mut a, actor());
    let local_tombstone = capture(&a, Some(&first));
    assert!(matches!(local_tombstone.head, Head::Tombstone { .. }));
    let mut independent = SqliteStore::open_in_memory().unwrap();
    remember(&mut independent, "independently created", false);
    let independent = capture(&independent, None);
    for unseen in [&newer, &independent] {
        let result = a
            .export_project_memory_sync(
                &first.project_id,
                &BTreeMap::from([("rule".into(), unseen.clone())]),
            )
            .unwrap();
        assert!(result.keys.is_empty());
        assert_eq!(result.withheld.len(), 1);
        assert!(
            result.withheld[0]
                .reason
                .contains("memory_retirement_import_required:")
        );
    }
    // A forgetting host that did import the entire selected suffix can publish.
    forget(&mut b, actor());
    assert!(matches!(
        capture(&b, Some(&newer)).head,
        Head::Tombstone { .. }
    ));
}

#[test]
fn memory_sync_concurrent_tombstone_reports_all_retired_local_revisions() {
    let mut a = SqliteStore::open_in_memory().unwrap();
    let mut b = SqliteStore::open_in_memory().unwrap();
    remember(&mut a, "a1", false);
    let first = capture(&a, None);
    import(&mut b, &first, false, None).unwrap();
    remember(&mut b, "unexported b2", true);
    let before = history(&b);
    let retired = before
        .iter()
        .map(|entry| entry.version_id.clone())
        .collect::<Vec<_>>();
    forget(&mut a, actor());
    let tombstone = capture(&a, Some(&first));
    let dry = import(&mut b, &tombstone, true, None).unwrap();
    assert!(dry.retired && dry.dry_run);
    assert_eq!(dry.retired_local_revisions, retired);
    assert_eq!(
        history(&b).last().unwrap().assertion.status,
        MemoryStatus::Active
    );
    let applied = import(&mut b, &tombstone, false, None).unwrap();
    assert!(applied.retired);
    assert_eq!(applied.retired_local_revisions, retired);
    let retained = history(&b);
    assert_eq!(retained.len(), before.len());
    assert_eq!(retained.last().unwrap().version.body, "unexported b2");
    assert_eq!(
        retained.last().unwrap().assertion.status,
        MemoryStatus::Tombstoned
    );
    assert_eq!(
        import(&mut b, &tombstone, false, None)
            .unwrap()
            .retired_local_revisions
            .len(),
        0
    );
}

#[test]
fn memory_sync_explicit_retirement_resolves_a_forgotten_key_with_unseen_suffix() {
    let mut author = SqliteStore::open_in_memory().unwrap();
    let mut peer = SqliteStore::open_in_memory().unwrap();
    remember(&mut author, "r1", false);
    let common = capture(&author, None);
    import(&mut peer, &common, false, None).unwrap();
    remember(&mut peer, "r2", true);
    let incoming = capture(&peer, Some(&common));
    let Head::Active { chain } = &incoming.head else {
        unreachable!()
    };
    let unseen = vec![chain[1].clone()];
    let recorder = actor();
    author
        .forget_project_memory(
            &ForgetProjectMemoryRequest {
                project_id: common.project_id.clone(),
                session_id: recorder.session_id.clone().unwrap(),
                key: "rule".into(),
                actor: recorder,
                created_at: Utc.timestamp_millis_opt(2000).unwrap(),
            },
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    let before = crate::storage::test_database_shape_snapshot(&author.connection);
    for dry_run in [true, false] {
        let outcome = import(&mut author, &incoming, dry_run, None).unwrap();
        let conflict = outcome.concurrent_retirement.unwrap();
        assert_eq!(conflict.unseen_revisions, unseen);
        assert!(conflict.remedy.contains("--retire-unseen rule"));
        assert_eq!(
            crate::storage::test_database_shape_snapshot(&author.connection),
            before
        );
    }
    let basis = BTreeMap::from([("rule".into(), incoming)]);
    let blocked = author
        .export_project_memory_sync(&common.project_id, &basis)
        .unwrap();
    assert_eq!(blocked.keys.len(), 0);
    assert!(blocked.withheld[0].reason.contains("--retire-unseen rule"));
    let options = BTreeMap::from([(
        "rule".into(),
        memories::ImportOptions {
            retire_unseen: true,
            ..memories::ImportOptions::default()
        },
    )]);
    let resolved = author
        .export_project_memory_sync_with_resolutions(&common.project_id, &basis, &options)
        .unwrap();
    assert_eq!(resolved.withheld.len(), 0);
    assert_eq!(resolved.retired_unseen.len(), 1);
    assert_eq!(resolved.retired_unseen[0].revisions, unseen);
    assert_eq!(
        crate::storage::test_database_shape_snapshot(&author.connection),
        before
    );
    let native_peer = history(&peer);
    let newest = native_peer.last().unwrap().version_id.clone();
    let tombstone = &resolved.keys["rule"];
    for dry_run in [true, false] {
        let receipt = import(&mut peer, tombstone, dry_run, None).unwrap();
        assert!(receipt.retired);
        assert_eq!(
            receipt.retired_local_revisions,
            native_peer
                .iter()
                .map(|entry| entry.version_id.clone())
                .collect::<Vec<_>>()
        );
        assert_eq!(receipt.concurrent_local_revisions, vec![newest.clone()]);
    }
    let repeated = import(&mut peer, tombstone, false, None).unwrap();
    assert!(repeated.duplicate);
    assert_eq!(repeated.concurrent_local_revisions.len(), 0);
    assert_eq!(capture(&author, Some(tombstone)), *tombstone);
    let later = capture(&peer, Some(tombstone));
    assert_eq!(later, *tombstone);
}

#[test]
fn memory_sync_explicit_unseen_retirement_requires_a_local_tombstone() {
    let mut store = SqliteStore::open_in_memory().unwrap();
    remember(&mut store, "active", false);
    let selected = capture(&store, None);
    let result = store
        .export_project_memory_sync_with_resolutions(
            &selected.project_id,
            &BTreeMap::from([("rule".into(), selected.clone())]),
            &BTreeMap::from([(
                "rule".into(),
                memories::ImportOptions {
                    retire_unseen: true,
                    ..memories::ImportOptions::default()
                },
            )]),
        )
        .unwrap();
    assert_eq!(result.keys.len(), 0);
    assert!(
        result.withheld[0]
            .reason
            .contains("requires a locally retired key")
    );
}

#[test]
fn memory_sync_tombstone_source_boundary_is_withheld_before_publication() {
    let time = Utc.timestamp_millis_opt(20000).unwrap();
    let mut recorder = actor();
    recorder.reason.clear();
    let overhead = serde_json::to_vec(&Source::from_actor(&recorder, time))
        .unwrap()
        .len();
    let admissible = MAX_PROJECT_MEMORY_ATTRIBUTION_TEXT_BYTES - overhead;
    for length in [
        admissible,
        admissible + 1,
        MAX_PROJECT_MEMORY_ATTRIBUTION_TEXT_BYTES,
    ] {
        let mut store = SqliteStore::open_in_memory().unwrap();
        remember(&mut store, "active", false);
        recorder.reason = "r".repeat(length);
        forget(&mut store, recorder.clone());
        let result = store
            .export_project_memory_sync(&crate::ProjectId("sync-project".into()), &BTreeMap::new())
            .unwrap();
        if length == admissible {
            assert!(result.withheld.is_empty());
            let selected = &result.keys["rule"];
            let mut destination = SqliteStore::open_in_memory().unwrap();
            assert!(
                import(&mut destination, selected, false, None)
                    .unwrap()
                    .retired
            );
            assert_eq!(capture(&destination, Some(selected)), *selected);
            let Head::Tombstone { source } = &selected.head else {
                unreachable!()
            };
            assert_eq!(source.reason, recorder.reason);
        } else {
            assert!(result.keys.is_empty());
            assert_eq!(result.withheld.len(), 1);
            assert!(
                result.withheld[0]
                    .reason
                    .contains("memory_retirement_attribution_unrepresentable:")
            );
        }
    }
}

#[test]
fn memory_sync_export_propagates_broken_store_errors_instead_of_withholding() {
    let mut store = SqliteStore::open_in_memory().unwrap();
    remember(&mut store, "active", false);
    store
        .connection
        .execute_batch("DROP INDEX objects_memory_assertion_version")
        .unwrap();
    let result = store
        .export_project_memory_sync(&crate::ProjectId("sync-project".into()), &BTreeMap::new());
    assert!(matches!(result, Err(StoreError::Sqlite(_))));
    assert!(store.connection.is_autocommit());
}

#[test]
fn memory_sync_withholds_whole_mixed_sensitivity_history_without_body_echo() {
    for sensitivity in [
        Sensitivity::Public,
        Sensitivity::Restricted,
        Sensitivity::SecretRef,
    ] {
        let mut store = SqliteStore::open_in_memory().unwrap();
        remember(&mut store, "shareable earlier body", false);
        let history = history(&store);
        let request = RememberProjectMemoryRequest {
            project_id: crate::ProjectId("sync-project".into()),
            session_id: actor().session_id.unwrap(),
            key: Some("rule".into()),
            body: "withheld fixture body".into(),
            actor: actor(),
            created_at: Utc.timestamp_millis_opt(2000).unwrap(),
            revise: true,
            expected_revision: Some(1),
            retiring_target: crate::domain::ProjectMemoryRetiringTargetChange::Keep,
        };
        let mut prepared =
            prepare_project_memory(&request, "rule", history.last(), None, false).unwrap();
        prepared.version.sensitivity = sensitivity;
        prepared.version.source_snapshot = Some(crate::domain::SourceSnapshot {
            source_ref: crate::storage::graph_snapshot::RESTORED_MEMORY_SOURCE.into(),
            fingerprint: memories::body_sha256(&request.body),
            observed_at: request.created_at,
        });
        prepared.version.classification_reason = "restored project episode".into();
        prepared.version_object = CanonicalObject::mint(&prepared.version).unwrap();
        prepared.assertion.version = prepared.version_object.key().clone();
        prepared.assertion.policy_reason = "restored project episode is active immediately".into();
        prepared.assertion_object = CanonicalObject::mint(&prepared.assertion).unwrap();
        let transaction = store.connection.transaction().unwrap();
        SqliteStore::insert_project_memory_version_object(
            &transaction,
            &prepared.version_object,
            &request.project_id,
            "rule",
        )
        .unwrap();
        SqliteStore::insert_object(
            &transaction,
            "memory_assertion_event",
            &prepared.assertion_object,
        )
        .unwrap();
        SqliteStore::apply_memory_projection(
            &transaction,
            prepared.version_object.key(),
            prepared.assertion_object.key(),
            &prepared.version,
            &prepared.assertion,
            MemoryProjectionMode::Live,
        )
        .unwrap();
        advance_project_memory_state_on(&transaction, &request.project_id, 0).unwrap();
        transaction.commit().unwrap();
        let result = store
            .export_project_memory_sync(&request.project_id, &BTreeMap::new())
            .unwrap();
        assert!(result.keys.is_empty());
        assert_eq!(result.withheld.len(), 1);
        assert!(result.withheld[0].reason.contains("sensitivity"));
        assert!(
            !serde_json::to_string(&result)
                .unwrap()
                .contains("withheld fixture body")
        );
        store
            .forget_project_memory(
                &ForgetProjectMemoryRequest {
                    project_id: request.project_id.clone(),
                    session_id: request.session_id.clone(),
                    key: "rule".into(),
                    actor: actor(),
                    created_at: Utc.timestamp_millis_opt(3000).unwrap(),
                },
                &DevelopmentNoopRedactor,
            )
            .unwrap();
        let terminal = store
            .export_project_memory_sync(&request.project_id, &BTreeMap::new())
            .unwrap();
        assert!(terminal.keys.is_empty());
        assert!(terminal.withheld[0].reason.contains("sensitivity"));
    }
}

#[test]
fn memory_sync_older_selection_keeps_local_revise_and_forget() {
    let mut a = SqliteStore::open_in_memory().unwrap();
    remember(&mut a, "first", false);
    let first = capture(&a, None);
    remember(&mut a, "local second", true);
    let before = crate::storage::test_database_shape_snapshot(&a.connection);
    let result = import(&mut a, &first, false, None).unwrap();
    assert!(result.duplicate && result.appended_revisions == 0);
    assert_eq!(
        crate::storage::test_database_shape_snapshot(&a.connection),
        before
    );
    let recorder = actor();
    a.forget_project_memory(
        &ForgetProjectMemoryRequest {
            project_id: first.project_id.clone(),
            session_id: recorder.session_id.clone().unwrap(),
            key: "rule".into(),
            actor: recorder,
            created_at: Utc.timestamp_millis_opt(20000).unwrap(),
        },
        &DevelopmentNoopRedactor,
    )
    .unwrap();
    let before = crate::storage::test_database_shape_snapshot(&a.connection);
    assert!(import(&mut a, &first, false, None).unwrap().duplicate);
    assert_eq!(
        crate::storage::test_database_shape_snapshot(&a.connection),
        before
    );
    assert!(matches!(
        history(&a).last().unwrap().assertion.status,
        MemoryStatus::Tombstoned
    ));
}

#[test]
fn memory_sync_historical_stored_object_id_is_preserved() {
    let mut store = SqliteStore::open_in_memory().unwrap();
    let recorder = actor();
    let request = RememberProjectMemoryRequest {
        project_id: crate::ProjectId("sync-project".into()),
        session_id: recorder.session_id.clone().unwrap(),
        key: Some("rule".into()),
        body: "historical version".into(),
        actor: recorder,
        created_at: Utc.timestamp_millis_opt(1000).unwrap(),
        revise: false,
        expected_revision: None,
        retiring_target: crate::domain::ProjectMemoryRetiringTargetChange::Keep,
    };
    let mut prepared = prepare_project_memory(&request, "rule", None, None, false).unwrap();
    prepared.version_object = CanonicalObject::freeze(&prepared.version).unwrap();
    let legacy_id = prepared.version_object.key().clone();
    assert_eq!(legacy_id.as_str().len(), 64);
    prepared.assertion.version = legacy_id.clone();
    prepared.assertion_object = CanonicalObject::mint(&prepared.assertion).unwrap();
    let transaction = store.connection.transaction().unwrap();
    SqliteStore::insert_project_memory_version_object(
        &transaction,
        &prepared.version_object,
        &request.project_id,
        "rule",
    )
    .unwrap();
    SqliteStore::insert_object(
        &transaction,
        "memory_assertion_event",
        &prepared.assertion_object,
    )
    .unwrap();
    SqliteStore::apply_memory_projection(
        &transaction,
        &legacy_id,
        prepared.assertion_object.key(),
        &prepared.version,
        &prepared.assertion,
        MemoryProjectionMode::Live,
    )
    .unwrap();
    advance_project_memory_state_on(&transaction, &request.project_id, 1).unwrap();
    transaction.commit().unwrap();
    let selected = capture(&store, None);
    assert!(selected.revisions.contains_key(&legacy_id));
    let mut receiver = SqliteStore::open_in_memory().unwrap();
    import(&mut receiver, &selected, false, None).unwrap();
    assert_eq!(capture(&receiver, Some(&selected)), selected);
    assert!(
        import(&mut store, &selected, false, None)
            .unwrap()
            .duplicate
    );
}

#[test]
fn memory_sync_windows_unsafe_local_key_is_visibly_withheld() {
    let mut store = SqliteStore::open_in_memory().unwrap();
    let recorder = actor();
    let request = RememberProjectMemoryRequest {
        project_id: crate::ProjectId("sync-project".into()),
        session_id: recorder.session_id.clone().unwrap(),
        key: Some("con.txt".into()),
        body: "local-only key".into(),
        actor: recorder,
        created_at: Utc.timestamp_millis_opt(1000).unwrap(),
        revise: false,
        expected_revision: None,
        retiring_target: crate::domain::ProjectMemoryRetiringTargetChange::Keep,
    };
    store
        .remember_project_memory(&request, &DevelopmentNoopRedactor)
        .unwrap();
    let exported = store
        .export_project_memory_sync(&request.project_id, &BTreeMap::new())
        .unwrap();
    assert!(exported.keys.is_empty());
    assert!(exported.withheld[0].reason.contains("unsafe on Windows"));
}

#[test]
fn memory_sync_source_clear_on_fresh_host_does_not_invent_native_target() {
    let mut source = SqliteStore::open_in_memory().unwrap();
    remember(&mut source, "merged rule with no target", false);
    let mut selected = capture(&source, None);
    for value in selected.revisions.values_mut() {
        value.provenance.source_clear = true;
    }
    let mut destination = SqliteStore::open_in_memory().unwrap();
    import(&mut destination, &selected, false, None).unwrap();
    let stored = history(&destination);
    assert!(!stored[0].version.retiring_target_cleared);
    assert!(stored[0].version.retiring_target.is_none());
    assert_eq!(capture(&destination, Some(&selected)), selected);
}

fn remember(store: &mut SqliteStore, body: &str, revise: bool) {
    store
        .remember_project_memory(
            &RememberProjectMemoryRequest {
                project_id: crate::ProjectId("sync-project".into()),
                session_id: actor().session_id.unwrap(),
                key: Some("rule".into()),
                body: body.into(),
                actor: actor(),
                created_at: Utc
                    .timestamp_millis_opt(history(store).last().map_or(1000, |entry| {
                        entry.version.created_at.timestamp_millis() + 1000
                    }))
                    .unwrap(),
                revise,
                expected_revision: None,
                retiring_target: crate::domain::ProjectMemoryRetiringTargetChange::Keep,
            },
            &DevelopmentNoopRedactor,
        )
        .unwrap();
}

fn capture(store: &SqliteStore, selected: Option<&KeyHistory>) -> KeyHistory {
    let basis = selected.map_or_else(BTreeMap::new, |s| {
        BTreeMap::from([(s.key.clone(), s.clone())])
    });
    let result = store
        .export_project_memory_sync(&crate::ProjectId("sync-project".into()), &basis)
        .unwrap();
    assert!(result.withheld.is_empty(), "{:?}", result.withheld);
    result.keys["rule"].clone()
}

fn history(store: &SqliteStore) -> Vec<StoredProjectMemory> {
    project_memory_history_on(
        &store.connection,
        &crate::ProjectId("sync-project".into()),
        "rule",
    )
    .unwrap()
}

fn import(
    store: &mut SqliteStore,
    selected: &KeyHistory,
    dry_run: bool,
    merge: Option<&MergeInputs>,
) -> Result<ImportOutcome, StoreError> {
    let local = history(store);
    let actor = actor();
    store.import_project_memory_sync(&ImportRequest {
        selected,
        expected_local_head: local.last().map(|e| &e.version_id),
        actor: &actor,
        session_id: actor.session_id.as_ref().unwrap(),
        now: Utc
            .timestamp_millis_opt(local.last().map_or(10000, |entry| {
                entry.version.created_at.timestamp_millis() + 1000
            }))
            .unwrap(),
        dry_run,
        merge,
        seed: None,
        mark_untagged_seed: false,
    })
}

fn reidentified(shared: &KeyHistory) -> KeyHistory {
    let mut selected = shared.clone();
    let Head::Active { chain } = &shared.head else {
        unreachable!()
    };
    let mut previous = None;
    let mut ids = Vec::new();
    selected.revisions.clear();
    for id in chain {
        let mut value = shared.revisions[id].clone();
        let replacement = ObjectId::mint();
        value.provenance.revision_id = replacement.clone();
        value.provenance.previous = previous;
        previous = Some(replacement.clone());
        ids.push(replacement.clone());
        selected.revisions.insert(replacement, value);
    }
    selected.head = Head::Active { chain: ids };
    selected.validate().unwrap();
    selected
}

#[test]
fn memory_sync_import_refuses_equal_values_with_different_learned_shared_ids() {
    let mut author = SqliteStore::open_in_memory().unwrap();
    remember(&mut author, "original", false);
    let original = capture(&author, None);
    let mut receiver = SqliteStore::open_in_memory().unwrap();
    import(&mut receiver, &original, false, None).unwrap();
    remember(&mut author, "new suffix", true);
    let extended = capture(&author, Some(&original));
    let before = crate::storage::test_database_shape_snapshot(&receiver.connection);
    // Neither a false duplicate nor an appended suffix may remap the learned id.
    for shared in [&original, &extended] {
        let foreign = reidentified(shared);
        let refusal = import(&mut receiver, &foreign, false, None).unwrap_err();
        assert!(
            refusal
                .to_string()
                .contains("memory_imported_chain_incompatible")
        );
        assert_eq!(
            crate::storage::test_database_shape_snapshot(&receiver.connection),
            before
        );
    }
    assert_eq!(capture(&receiver, Some(&original)), original);
}

#[test]
fn memory_sync_export_refuses_equal_values_with_different_learned_shared_ids() {
    let mut author = SqliteStore::open_in_memory().unwrap();
    remember(&mut author, "original", false);
    let original = capture(&author, None);
    let mut relay = SqliteStore::open_in_memory().unwrap();
    import(&mut relay, &original, false, None).unwrap();
    let foreign = reidentified(&original);
    let before = crate::storage::test_database_shape_snapshot(&relay.connection);
    let result = relay
        .export_project_memory_sync(
            &original.project_id,
            &BTreeMap::from([("rule".into(), foreign)]),
        )
        .unwrap();
    assert!(result.keys.is_empty());
    assert_eq!(result.withheld.len(), 1);
    assert!(
        result.withheld[0]
            .reason
            .contains("memory_imported_chain_incompatible")
    );
    assert_eq!(
        crate::storage::test_database_shape_snapshot(&relay.connection),
        before
    );
}

#[test]
fn memory_sync_untagged_enrollment_still_matches_equal_portable_values() {
    let mut native = SqliteStore::open_in_memory().unwrap();
    remember(&mut native, "original", false);
    let original = capture(&native, None);
    let selected = reidentified(&original);
    assert_ne!(original.head, selected.head);
    assert!(same_value(
        original.revisions.values().next().unwrap(),
        selected.revisions.values().next().unwrap()
    ));
    assert!(
        ImportProvenance::from_actor(&history(&native)[0].version.actor)
            .unwrap()
            .is_none()
    );
    let before = crate::storage::test_database_shape_snapshot(&native.connection);
    let result = import(&mut native, &selected, false, None).unwrap();
    assert!(result.duplicate && result.appended_revisions == 0);
    assert_eq!(capture(&native, Some(&selected)), selected);
    assert_eq!(
        crate::storage::test_database_shape_snapshot(&native.connection),
        before
    );
    remember(&mut native, "local suffix", true);
    let exported = capture(&native, Some(&selected));
    let Head::Active { chain: first } = &selected.head else {
        unreachable!()
    };
    let Head::Active { chain } = &exported.head else {
        unreachable!()
    };
    assert_eq!(chain.len(), first.len() + 1);
    assert_eq!(&chain[..first.len()], first);
}

#[test]
fn memory_sync_prefix_import_and_three_host_relay_do_not_bounce() {
    let mut a = SqliteStore::open_in_memory().unwrap();
    let mut b = SqliteStore::open_in_memory().unwrap();
    let mut c = SqliteStore::open_in_memory().unwrap();
    remember(&mut a, "first", false);
    let prefix = capture(&a, None);
    assert_eq!(
        import(&mut b, &prefix, false, None)
            .unwrap()
            .appended_revisions,
        1
    );
    remember(&mut a, "second", true);
    remember(&mut a, "third", true);
    let shared = capture(&a, Some(&prefix));
    assert_eq!(
        import(&mut b, &shared, false, None)
            .unwrap()
            .appended_revisions,
        2
    );
    assert_eq!(
        history(&b)
            .iter()
            .map(|e| e.version.body.as_str())
            .collect::<Vec<_>>(),
        ["first", "second", "third"]
    );
    let relay = capture(&b, Some(&shared));
    assert_eq!(relay, shared);
    assert_eq!(
        import(&mut c, &relay, false, None)
            .unwrap()
            .appended_revisions,
        3
    );
    assert_eq!(capture(&c, Some(&shared)), shared);
    let changes = a.connection.total_changes();
    assert!(import(&mut a, &shared, false, None).unwrap().duplicate);
    assert_eq!(a.connection.total_changes(), changes);
    assert!(import(&mut b, &shared, false, None).unwrap().duplicate);
    assert_eq!(capture(&b, Some(&shared)), shared);
}

#[test]
fn memory_sync_dry_run_and_stale_head_preserve_the_store() {
    let mut a = SqliteStore::open_in_memory().unwrap();
    remember(&mut a, "first", false);
    remember(&mut a, "second", true);
    let shared = capture(&a, None);
    let mut b = SqliteStore::open_in_memory().unwrap();
    let before = crate::storage::test_database_shape_snapshot(&b.connection);
    assert_eq!(
        import(&mut b, &shared, true, None)
            .unwrap()
            .appended_revisions,
        2
    );
    assert_eq!(
        crate::storage::test_database_shape_snapshot(&b.connection),
        before
    );
    import(&mut b, &shared, false, None).unwrap();
    let before = crate::storage::test_database_shape_snapshot(&b.connection);
    let actor = actor();
    assert!(
        b.import_project_memory_sync(&ImportRequest {
            selected: &shared,
            expected_local_head: None,
            actor: &actor,
            session_id: actor.session_id.as_ref().unwrap(),
            now: Utc.timestamp_millis_opt(2000).unwrap(),
            dry_run: false,
            merge: None,
            seed: None,
            mark_untagged_seed: false
        })
        .is_err()
    );
    assert_eq!(
        crate::storage::test_database_shape_snapshot(&b.connection),
        before
    );
}

#[test]
fn memory_sync_unknown_tombstone_reserves_key_and_relays_without_bodies() {
    let mut a = SqliteStore::open_in_memory().unwrap();
    remember(&mut a, "old body", false);
    let recorder = actor();
    a.forget_project_memory(
        &ForgetProjectMemoryRequest {
            project_id: crate::ProjectId("sync-project".into()),
            session_id: recorder.session_id.clone().unwrap(),
            key: "rule".into(),
            actor: recorder,
            created_at: Utc.timestamp_millis_opt(2000).unwrap(),
        },
        &DevelopmentNoopRedactor,
    )
    .unwrap();
    let tombstone = capture(&a, None);
    assert!(tombstone.revisions.is_empty());
    let mut b = SqliteStore::open_in_memory().unwrap();
    assert!(import(&mut b, &tombstone, false, None).unwrap().retired);
    assert_eq!(
        project_memory_state_on(&b.connection, &tombstone.project_id).unwrap(),
        (0, 1)
    );
    assert_eq!(
        derived_project_memory_state_on(&b.connection, &tombstone.project_id).unwrap(),
        (0, 1)
    );
    assert_eq!(capture(&b, Some(&tombstone)), tombstone);
    assert!(import(&mut b, &tombstone, false, None).unwrap().duplicate);
    assert_eq!(
        project_memory_state_on(&b.connection, &tombstone.project_id).unwrap(),
        (0, 1)
    );
    let raw = history(&b);
    assert_eq!(raw.len(), 1);
    assert_eq!(raw[0].assertion.status, MemoryStatus::Tombstoned);
    assert_eq!(raw[0].version.body, "[retired project memory]");
    assert!(matches!(
        b.remember_project_memory(
            &RememberProjectMemoryRequest {
                project_id: crate::ProjectId("sync-project".into()),
                session_id: actor().session_id.unwrap(),
                key: Some("rule".into()),
                body: "revive".into(),
                actor: actor(),
                created_at: Utc.timestamp_millis_opt(3000).unwrap(),
                revise: false,
                expected_revision: None,
                retiring_target: crate::domain::ProjectMemoryRetiringTargetChange::Keep
            },
            &DevelopmentNoopRedactor
        ),
        Err(StoreError::ProjectMemoryRetired(_))
    ));
}

#[test]
fn memory_sync_unknown_retirement_updates_empty_and_active_project_state_atomically() {
    let mut source = SqliteStore::open_in_memory().unwrap();
    remember(&mut source, "source", false);
    let mut tombstone = capture(&source, None);
    tombstone.head = Head::Tombstone {
        source: Source::from_actor(&actor(), Utc.timestamp_millis_opt(2000).unwrap()),
    };
    tombstone.revisions.clear();
    for active in [false, true] {
        let mut store = SqliteStore::open_in_memory().unwrap();
        if active {
            remember(&mut store, "existing", false);
            tombstone.key = "retired-other".into();
        } else {
            tombstone.key = "rule".into();
        }
        let before = crate::storage::test_database_shape_snapshot(&store.connection);
        // Inject a late state-write failure after canonical/projection writes.
        store.connection.execute_batch("CREATE TEMP TRIGGER refuse_terminal_state BEFORE INSERT ON project_memory_state BEGIN SELECT RAISE(ABORT, 'terminal state test refusal'); END;").unwrap();
        let with_trigger = crate::storage::test_database_shape_snapshot(&store.connection);
        let recorder = actor();
        let request = ImportRequest {
            selected: &tombstone,
            expected_local_head: None,
            actor: &recorder,
            session_id: recorder.session_id.as_ref().unwrap(),
            now: Utc.timestamp_millis_opt(3000).unwrap(),
            dry_run: false,
            merge: None,
            seed: None,
            mark_untagged_seed: false,
        };
        assert!(store.import_project_memory_sync(&request).is_err());
        assert_eq!(
            crate::storage::test_database_shape_snapshot(&store.connection),
            with_trigger
        );
        store
            .connection
            .execute_batch("DROP TRIGGER refuse_terminal_state")
            .unwrap();
        assert_eq!(
            crate::storage::test_database_shape_snapshot(&store.connection),
            before
        );
        store.import_project_memory_sync(&request).unwrap();
        let expected = (i64::from(active), if active { 2 } else { 1 });
        assert_eq!(
            derived_project_memory_state_on(&store.connection, &tombstone.project_id).unwrap(),
            expected
        );
        assert_eq!(
            project_memory_state_on(&store.connection, &tombstone.project_id).unwrap(),
            (usize::from(active), expected.1)
        );
        let mut another = tombstone.clone();
        another.key = "another-retirement".into();
        store
            .import_project_memory_sync(&ImportRequest {
                selected: &another,
                ..request
            })
            .unwrap();
        assert_eq!(
            derived_project_memory_state_on(&store.connection, &tombstone.project_id).unwrap(),
            (expected.0, expected.1 + 1)
        );
    }
}

#[test]
fn memory_sync_concurrent_forgets_keep_selected_terminal_without_native_rewrite() {
    let mut a = SqliteStore::open_in_memory().unwrap();
    let mut b = SqliteStore::open_in_memory().unwrap();
    remember(&mut a, "shared", false);
    let active = capture(&a, None);
    import(&mut b, &active, false, None).unwrap();
    for (store, millis, reason) in [
        (&mut a, 20000, "retire on A"),
        (&mut b, 21000, "retire on B"),
    ] {
        let mut recorder = actor();
        recorder.reason = reason.into();
        store
            .forget_project_memory(
                &ForgetProjectMemoryRequest {
                    project_id: active.project_id.clone(),
                    session_id: recorder.session_id.clone().unwrap(),
                    key: "rule".into(),
                    actor: recorder,
                    created_at: Utc.timestamp_millis_opt(millis).unwrap(),
                },
                &DevelopmentNoopRedactor,
            )
            .unwrap();
    }
    let selected = capture(&a, None);
    assert_ne!(capture(&b, None), selected);
    let before = crate::storage::test_database_shape_snapshot(&b.connection);
    for _ in 0..2 {
        assert!(import(&mut b, &selected, false, None).unwrap().duplicate);
        assert_eq!(capture(&b, Some(&selected)), selected);
        assert_eq!(
            crate::storage::test_database_shape_snapshot(&b.connection),
            before
        );
    }
}

#[test]
fn memory_sync_known_retirement_blocks_active_import_and_export() {
    let mut a = SqliteStore::open_in_memory().unwrap();
    remember(&mut a, "live", false);
    let active = capture(&a, None);
    let mut b = SqliteStore::open_in_memory().unwrap();
    import(&mut b, &active, false, None).unwrap();
    let mut tombstone = active.clone();
    tombstone.head = Head::Tombstone {
        source: Source::from_actor(&actor(), Utc.timestamp_millis_opt(2000).unwrap()),
    };
    tombstone.revisions.clear();
    assert!(import(&mut b, &tombstone, false, None).unwrap().retired);
    assert!(import(&mut b, &active, false, None).unwrap().duplicate);
    let exported = a
        .export_project_memory_sync(
            &active.project_id,
            &BTreeMap::from([("rule".into(), tombstone)]),
        )
        .unwrap();
    assert!(exported.keys.is_empty());
    assert_eq!(exported.withheld.len(), 1);
    assert!(exported.withheld[0].reason.contains("tombstone"));
}

#[test]
fn memory_sync_missing_historical_target_refuses_before_any_revision() {
    let mut a = SqliteStore::open_in_memory().unwrap();
    remember(&mut a, "targeted", false);
    remember(&mut a, "cleared", true);
    let mut selected = capture(&a, None);
    let ids = match &selected.head {
        Head::Active { chain } => chain.clone(),
        Head::Tombstone { .. } => unreachable!(),
    };
    selected
        .revisions
        .get_mut(&ids[0])
        .unwrap()
        .provenance
        .retiring_target = Some(crate::domain::ProjectMemoryRetiringTarget::Local {
        work_id: crate::WorkId::new(),
        work_ref: "w-000000000001".into(),
    });
    selected
        .revisions
        .get_mut(&ids[1])
        .unwrap()
        .provenance
        .source_clear = true;
    let mut b = SqliteStore::open_in_memory().unwrap();
    let before = crate::storage::test_database_shape_snapshot(&b.connection);
    assert!(import(&mut b, &selected, false, None).is_err());
    assert_eq!(
        crate::storage::test_database_shape_snapshot(&b.connection),
        before
    );
}

#[test]
fn memory_sync_three_host_losing_relay_accepts_compared_merge_and_protects_local_edits() {
    let mut a = SqliteStore::open_in_memory().unwrap();
    let mut b = SqliteStore::open_in_memory().unwrap();
    let mut relay = SqliteStore::open_in_memory().unwrap();
    remember(&mut a, "original", false);
    let common = capture(&a, None);
    import(&mut b, &common, false, None).unwrap();
    remember(&mut a, "side A", true);
    remember(&mut b, "side B", true);
    let side_a = capture(&a, Some(&common));
    let side_b = capture(&b, Some(&common));
    import(&mut relay, &side_a, false, None).unwrap();
    remember(&mut b, "merged result", true);
    let author = MergeInputs {
        common: Some(common.clone()),
        local: side_b.clone(),
        incoming: side_a.clone(),
    };
    let exported = b
        .export_project_memory_sync_with_resolutions(
            &common.project_id,
            &BTreeMap::from([("rule".into(), side_a.clone())]),
            &BTreeMap::from([(
                "rule".into(),
                memories::ImportOptions {
                    merge: Some(author),
                    ..memories::ImportOptions::default()
                },
            )]),
        )
        .unwrap();
    assert!(exported.withheld.is_empty());
    let selected = exported.keys["rule"].clone();
    let proof = MergeInputs {
        common: Some(common),
        local: side_a,
        incoming: side_b,
    };
    assert_eq!(
        import(&mut relay, &selected, false, Some(&proof))
            .unwrap()
            .appended_revisions,
        1
    );
    assert_eq!(
        history(&relay)
            .iter()
            .map(|entry| entry.version.body.as_str())
            .collect::<Vec<_>>(),
        ["original", "side A", "merged result"]
    );
    assert_eq!(capture(&relay, Some(&selected)), selected);
    remember(&mut relay, "unreviewed local edit", true);
    let before = crate::storage::test_database_shape_snapshot(&relay.connection);
    assert!(import(&mut relay, &selected, false, Some(&proof)).is_err());
    assert_eq!(
        crate::storage::test_database_shape_snapshot(&relay.connection),
        before
    );
}

#[test]
fn memory_sync_divergent_merge_keeps_native_histories_and_later_suffix() {
    let mut a = SqliteStore::open_in_memory().unwrap();
    let mut b = SqliteStore::open_in_memory().unwrap();
    remember(&mut a, "original", false);
    let common = capture(&a, None);
    import(&mut b, &common, false, None).unwrap();
    remember(&mut a, "side A", true);
    remember(&mut b, "side B", true);
    let side_a = capture(&a, Some(&common));
    let side_b = capture(&b, Some(&common));
    assert!(import(&mut b, &side_a, false, None).is_err());
    // The author captures an ordinary new revision before materializing the
    // agent's selected shared common-prefix-plus-result tree.
    remember(&mut a, "merged A and B", true);
    let native = history(&a);
    let common_id = match &common.head {
        Head::Active { chain } => chain[0].clone(),
        Head::Tombstone { .. } => unreachable!(),
    };
    let merged = revision(
        native.last().unwrap(),
        &common.project_id,
        "rule",
        Some(common_id.clone()),
    )
    .unwrap();
    let merged_id = merged.provenance.revision_id.clone();
    let selected = KeyHistory {
        format: memories::FORMAT.into(),
        project_id: common.project_id.clone(),
        key: "rule".into(),
        head: Head::Active {
            chain: vec![common_id, merged_id.clone()],
        },
        revisions: common
            .revisions
            .clone()
            .into_iter()
            .chain([(merged_id, merged)])
            .collect(),
    };
    let proof = MergeInputs {
        common: Some(common),
        local: side_b,
        incoming: side_a,
    };
    let author_proof = MergeInputs {
        common: proof.common.clone(),
        local: proof.incoming.clone(),
        incoming: proof.local.clone(),
    };
    let author_export = a
        .export_project_memory_sync_with_resolutions(
            &selected.project_id,
            &BTreeMap::from([("rule".into(), author_proof.local.clone())]),
            &BTreeMap::from([(
                "rule".into(),
                memories::ImportOptions {
                    merge: Some(author_proof.clone()),
                    ..memories::ImportOptions::default()
                },
            )]),
        )
        .unwrap();
    assert!(author_export.withheld.is_empty());
    assert_eq!(author_export.keys["rule"], selected);
    // A retry may see the already-published result, but a new incoming edit
    // was not reviewed and must never be replaced by the stale merge.
    let options = BTreeMap::from([(
        "rule".into(),
        memories::ImportOptions {
            merge: Some(author_proof.clone()),
            ..memories::ImportOptions::default()
        },
    )]);
    let retry = a
        .export_project_memory_sync_with_resolutions(
            &selected.project_id,
            &BTreeMap::from([("rule".into(), selected.clone())]),
            &options,
        )
        .unwrap();
    assert_eq!(retry.keys["rule"], selected);
    let mut incoming_editor = SqliteStore::open_in_memory().unwrap();
    import(&mut incoming_editor, &author_proof.incoming, false, None).unwrap();
    remember(&mut incoming_editor, "unreviewed incoming suffix", true);
    let changed_incoming = capture(&incoming_editor, Some(&author_proof.incoming));
    let refused = a
        .export_project_memory_sync_with_resolutions(
            &selected.project_id,
            &BTreeMap::from([("rule".into(), changed_incoming)]),
            &options,
        )
        .unwrap();
    assert!(refused.keys.is_empty());
    assert!(
        refused.withheld[0]
            .reason
            .contains("selected input changed")
    );
    assert_eq!(
        import(&mut b, &selected, false, Some(&proof))
            .unwrap()
            .appended_revisions,
        1
    );
    assert_eq!(
        history(&b)
            .iter()
            .map(|e| e.version.body.as_str())
            .collect::<Vec<_>>(),
        ["original", "side B", "merged A and B"]
    );
    assert_eq!(capture(&b, Some(&selected)), selected);
    assert_eq!(capture(&a, Some(&selected)), selected);
    remember(&mut b, "later", true);
    let later = capture(&b, Some(&selected));
    assert!(import(&mut b, &later, false, None).unwrap().duplicate);
    assert_eq!(capture(&b, Some(&later)), later);
}

#[test]
fn memory_sync_untagged_seed_is_marked_only_on_explicit_request() {
    let mut a = SqliteStore::open_in_memory().unwrap();
    remember(&mut a, "earlier", false);
    remember(&mut a, "seed", true);
    let selected = capture(&a, None);
    let mut b = SqliteStore::open_in_memory().unwrap();
    remember(&mut b, "seed", false);
    let local = history(&b);
    let shared_id = match &selected.head {
        Head::Active { chain } => chain.last().unwrap().clone(),
        Head::Tombstone { .. } => unreachable!(),
    };
    let manifest = SeedManifestEntry {
        project_id: selected.project_id.clone(),
        key: "rule".into(),
        local_version_id: local[0].version_id.clone(),
        shared_revision_id: shared_id,
        body_sha256: memories::body_sha256("seed"),
    };
    let actor = actor();
    let mut request = ImportRequest {
        selected: &selected,
        expected_local_head: Some(&local[0].version_id),
        actor: &actor,
        session_id: actor.session_id.as_ref().unwrap(),
        now: Utc.timestamp_millis_opt(2000).unwrap(),
        dry_run: false,
        merge: None,
        seed: Some(&manifest),
        mark_untagged_seed: false,
    };
    assert!(b.import_project_memory_sync(&request).is_err());
    assert_eq!(history(&b).len(), 1);
    request.mark_untagged_seed = true;
    assert_eq!(
        b.import_project_memory_sync(&request)
            .unwrap()
            .appended_revisions,
        1
    );
    assert_eq!(
        history(&b)
            .iter()
            .map(|e| e.version.body.as_str())
            .collect::<Vec<_>>(),
        ["seed", "seed"]
    );
    assert_eq!(capture(&b, Some(&selected)), selected);
    let current = history(&b);
    request.expected_local_head = Some(&current.last().unwrap().version_id);
    assert!(b.import_project_memory_sync(&request).unwrap().duplicate);
    assert_eq!(history(&b).len(), 2);
}

#[test]
fn memory_sync_reconciled_head_allows_subsequent_local_revision_and_refuses_concurrent_edit() {
    // Three independent stores with differing native revision numbers after a compared merge:
    // - A (author of merge): [r1, a2, M] -> native rev 3
    // - B (importer of merge): [r1, b2, b3, M] -> native rev 4
    // - C (fast-forward receiver): [r1, M] -> native rev 2
    let mut a = SqliteStore::open_in_memory().unwrap();
    let mut b = SqliteStore::open_in_memory().unwrap();
    let mut c = SqliteStore::open_in_memory().unwrap();

    remember(&mut a, "shared base", false);
    let common = capture(&a, None);
    import(&mut b, &common, false, None).unwrap();
    import(&mut c, &common, false, None).unwrap();

    remember(&mut a, "side A", true);
    remember(&mut b, "side B draft", true);
    remember(&mut b, "side B final", true);
    let side_a = capture(&a, Some(&common));
    let side_b = capture(&b, Some(&common));

    // A authors the compared merge result M over common=[r1], local=side_a, incoming=side_b.
    remember(&mut a, "merged A and B", true);
    let author_merge = MergeInputs {
        common: Some(common.clone()),
        local: side_a.clone(),
        incoming: side_b.clone(),
    };
    let exported = a
        .export_project_memory_sync_with_resolutions(
            &common.project_id,
            &BTreeMap::from([("rule".into(), side_a.clone())]),
            &BTreeMap::from([(
                "rule".into(),
                memories::ImportOptions {
                    merge: Some(author_merge),
                    ..memories::ImportOptions::default()
                },
            )]),
        )
        .unwrap();
    assert!(exported.withheld.is_empty(), "{:?}", exported.withheld);
    let reconciled = exported.keys["rule"].clone();

    // B imports reconciled with compared MergeInputs; C fast-forwards from common.
    let peer_merge = MergeInputs {
        common: Some(common.clone()),
        local: side_b,
        incoming: side_a,
    };
    assert_eq!(
        import(&mut b, &reconciled, false, Some(&peer_merge))
            .unwrap()
            .appended_revisions,
        1
    );
    assert_eq!(
        import(&mut c, &reconciled, false, None)
            .unwrap()
            .appended_revisions,
        1
    );
    assert_eq!(history(&a).len(), 3);
    assert_eq!(history(&b).len(), 4);
    assert_eq!(history(&c).len(), 2);

    // Now B (native rev 4, imported merge head) adds ONE strictly subsequent local revision.
    remember(&mut b, "subsequent local edit from B", true);
    assert_eq!(history(&b).len(), 5);

    // Ordinary sync imports the confirmed shared head `reconciled` BEFORE exporting local edits.
    // That ordinary import (merge=None) MUST recognize `reconciled` as already confirmed and
    // preserve the strictly subsequent local revision without modifying the store.
    let before_b = crate::storage::test_database_shape_snapshot(&b.connection);
    let b_reimport = import(&mut b, &reconciled, false, None)
        .expect("importer host with strictly subsequent local edit should accept confirmed shared head as duplicate");
    assert!(b_reimport.duplicate && b_reimport.appended_revisions == 0);
    assert_eq!(
        crate::storage::test_database_shape_snapshot(&b.connection),
        before_b
    );

    // Explicit stale merge proof MUST still refuse after the subsequent local edit.
    assert!(import(&mut b, &reconciled, false, Some(&peer_merge)).is_err());

    // Exporting from B prepares the new revision as the sole new head preserving [r1, M].
    let published = capture(&b, Some(&reconciled));
    let (Head::Active { chain: base_chain }, Head::Active { chain: next_chain }) =
        (&reconciled.head, &published.head)
    else {
        unreachable!()
    };
    assert_eq!(next_chain.len(), base_chain.len() + 1);
    assert_eq!(&next_chain[..base_chain.len()], base_chain.as_slice());

    // Confirming import on B (and retry) neither erases nor duplicates the new revision.
    let before_b_confirm = crate::storage::test_database_shape_snapshot(&b.connection);
    for _ in 0..2 {
        assert!(import(&mut b, &published, false, None).unwrap().duplicate);
        assert_eq!(capture(&b, Some(&published)), published);
    }
    assert_eq!(
        crate::storage::test_database_shape_snapshot(&b.connection),
        before_b_confirm
    );

    // A (native rev 3, untagged merge author) and C (native rev 2) both fast-forward cleanly.
    assert_eq!(
        import(&mut a, &published, false, None)
            .unwrap()
            .appended_revisions,
        1
    );
    assert_eq!(
        import(&mut c, &published, false, None)
            .unwrap()
            .appended_revisions,
        1
    );
    assert_eq!(history(&a).len(), 4);
    assert_eq!(history(&b).len(), 5);
    assert_eq!(history(&c).len(), 3);
    for store in [&a, &b, &c] {
        assert_eq!(
            history(store).last().unwrap().version.body,
            "subsequent local edit from B"
        );
        assert_eq!(capture(store, Some(&published)), published);
    }

    // Also prove the author host A (untagged merge head) can publish a strictly subsequent edit,
    // while a true concurrent edit on C still requires comparison.
    remember(&mut a, "concurrent edit on A", true);
    let before_a = crate::storage::test_database_shape_snapshot(&a.connection);
    let a_reimport = import(&mut a, &published, false, None)
        .expect("author host with strictly subsequent local edit should accept confirmed shared head as duplicate");
    assert!(a_reimport.duplicate && a_reimport.appended_revisions == 0);
    assert_eq!(
        crate::storage::test_database_shape_snapshot(&a.connection),
        before_a
    );
    let from_a = capture(&a, Some(&published));

    remember(&mut c, "concurrent edit on C", true);
    let before_c = crate::storage::test_database_shape_snapshot(&c.connection);
    for _ in 0..2 {
        let conflict = import(&mut c, &from_a, false, None).unwrap_err();
        assert!(
            conflict.to_string().contains("memory histories diverge"),
            "expected divergence refusal, got: {conflict}"
        );
        assert_eq!(
            crate::storage::test_database_shape_snapshot(&c.connection),
            before_c
        );
    }
    assert_eq!(history(&c).len(), 4);
    assert_eq!(
        history(&c).last().unwrap().version.body,
        "concurrent edit on C"
    );
}

#[test]
fn memory_sync_reconciled_head_allows_local_retirement_and_detects_concurrent_retirement() {
    let mut a = SqliteStore::open_in_memory().unwrap();
    let mut b = SqliteStore::open_in_memory().unwrap();
    remember(&mut a, "base", false);
    let common = capture(&a, None);
    import(&mut b, &common, false, None).unwrap();
    remember(&mut a, "side A", true);
    remember(&mut b, "side B", true);
    let side_a = capture(&a, Some(&common));
    let side_b = capture(&b, Some(&common));
    remember(&mut a, "merged", true);
    let exported = a
        .export_project_memory_sync_with_resolutions(
            &common.project_id,
            &BTreeMap::from([("rule".into(), side_a.clone())]),
            &BTreeMap::from([(
                "rule".into(),
                memories::ImportOptions {
                    merge: Some(MergeInputs {
                        common: Some(common.clone()),
                        local: side_a.clone(),
                        incoming: side_b.clone(),
                    }),
                    ..memories::ImportOptions::default()
                },
            )]),
        )
        .unwrap();
    let reconciled = exported.keys["rule"].clone();
    let peer_merge = MergeInputs {
        common: Some(common),
        local: side_b,
        incoming: side_a,
    };
    import(&mut b, &reconciled, false, Some(&peer_merge)).unwrap();

    // A retires locally after confirming `reconciled`, while B concurrently publishes `later`.
    forget(&mut a, actor());
    assert!(
        import(&mut a, &reconciled, false, None)
            .expect(
                "locally retired reconciled head should accept confirmed shared head as duplicate"
            )
            .duplicate
    );
    remember(&mut b, "peer edit after merge", true);
    let later = capture(&b, Some(&reconciled));
    let Head::Active { chain } = &later.head else {
        unreachable!()
    };
    let outcome = import(&mut a, &later, false, None)
        .expect("concurrent retirement after reconciled head should report unseen suffix");
    let conflict = outcome
        .concurrent_retirement
        .expect("expected concurrent_retirement outcome");
    assert_eq!(
        conflict.unseen_revisions,
        vec![chain.last().unwrap().clone()]
    );
    assert!(matches!(
        import(&mut a, &later, false, Some(&peer_merge)),
        Err(StoreError::ProjectMemoryRetired(ref key)) if key == "rule"
    ));

    // Diverged peer B forgets after its local revision: ordinary reimport of `reconciled`
    // is a duplicate, while reimporting with the stale explicit MergeInputs must still refuse.
    forget(&mut b, actor());
    assert!(import(&mut b, &reconciled, false, None).unwrap().duplicate);
    assert!(matches!(
        import(&mut b, &reconciled, false, Some(&peer_merge)),
        Err(StoreError::ProjectMemoryRetired(ref key)) if key == "rule"
    ));

    // A positional receiver that imported `reconciled` from its exact common prefix,
    // added a local revision, and forgot the key must also refuse stale explicit MergeInputs
    // while still accepting ordinary older-prefix retries.
    let mut positional = SqliteStore::open_in_memory().unwrap();
    import(
        &mut positional,
        peer_merge.common.as_ref().unwrap(),
        false,
        None,
    )
    .unwrap();
    import(&mut positional, &reconciled, false, None).unwrap();
    remember(&mut positional, "positional local edit before forget", true);
    forget(&mut positional, actor());
    assert!(
        import(&mut positional, &reconciled, false, None)
            .unwrap()
            .duplicate
    );
    assert!(matches!(
        import(&mut positional, &reconciled, false, Some(&peer_merge)),
        Err(StoreError::ProjectMemoryRetired(ref key)) if key == "rule"
    ));
}

#[test]
fn memory_sync_retired_prefix_import_allows_unexchangeable_later_local_revision() {
    let mut long_actor = actor();
    long_actor.actor_id = "a".repeat(MAX_PROJECT_MEMORY_ATTRIBUTION_TEXT_BYTES);

    // 1. Ordinary published prefix followed by an unexchangeable local revision and forget.
    let mut store = SqliteStore::open_in_memory().unwrap();
    remember(&mut store, "shared first", false);
    let first = capture(&store, None);
    store
        .remember_project_memory(
            &RememberProjectMemoryRequest {
                project_id: first.project_id.clone(),
                session_id: long_actor.session_id.clone().unwrap(),
                key: Some("rule".into()),
                body: "private local revision with max-length actor".into(),
                actor: long_actor.clone(),
                created_at: Utc.timestamp_millis_opt(15000).unwrap(),
                revise: true,
                expected_revision: None,
                retiring_target: crate::domain::ProjectMemoryRetiringTargetChange::Keep,
            },
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    forget(&mut store, actor());
    assert!(
        import(&mut store, &first, false, None)
            .expect("retired key should treat known older prefix as duplicate despite unexchangeable tail")
            .duplicate
    );

    // 2. Post-merge reconciled head followed by an unexchangeable local revision and forget.
    let mut a = SqliteStore::open_in_memory().unwrap();
    let mut b = SqliteStore::open_in_memory().unwrap();
    remember(&mut a, "base", false);
    let common = capture(&a, None);
    import(&mut b, &common, false, None).unwrap();
    remember(&mut a, "side A", true);
    remember(&mut b, "side B", true);
    let side_a = capture(&a, Some(&common));
    let side_b = capture(&b, Some(&common));
    remember(&mut a, "merged", true);
    let reconciled = a
        .export_project_memory_sync_with_resolutions(
            &common.project_id,
            &BTreeMap::from([("rule".into(), side_a.clone())]),
            &BTreeMap::from([(
                "rule".into(),
                memories::ImportOptions {
                    merge: Some(MergeInputs {
                        common: Some(common.clone()),
                        local: side_a.clone(),
                        incoming: side_b.clone(),
                    }),
                    ..memories::ImportOptions::default()
                },
            )]),
        )
        .unwrap()
        .keys["rule"]
        .clone();
    import(
        &mut b,
        &reconciled,
        false,
        Some(&MergeInputs {
            common: Some(common),
            local: side_b,
            incoming: side_a,
        }),
    )
    .unwrap();
    b.remember_project_memory(
        &RememberProjectMemoryRequest {
            project_id: reconciled.project_id.clone(),
            session_id: long_actor.session_id.clone().unwrap(),
            key: Some("rule".into()),
            body: "post-merge private revision with max-length actor".into(),
            actor: long_actor,
            created_at: Utc.timestamp_millis_opt(15000).unwrap(),
            revise: true,
            expected_revision: None,
            retiring_target: crate::domain::ProjectMemoryRetiringTargetChange::Keep,
        },
        &DevelopmentNoopRedactor,
    )
    .unwrap();
    forget(&mut b, actor());
    assert!(
        import(&mut b, &reconciled, false, None)
            .expect("retired reconciled head should ignore unexchangeable tail on duplicate import")
            .duplicate
    );
}

#[test]
fn memory_sync_reconciled_common_none_and_forked_imported_suffix_boundaries() {
    // 1. Reconciled head with common = None (two stores created `rule` independently).
    let mut a = SqliteStore::open_in_memory().unwrap();
    let mut b = SqliteStore::open_in_memory().unwrap();
    remember(&mut a, "independent A", false);
    remember(&mut b, "independent B", false);
    let side_a = capture(&a, None);
    let side_b = capture(&b, None);
    remember(&mut a, "merged from scratch", true);
    let exported = a
        .export_project_memory_sync_with_resolutions(
            &side_a.project_id,
            &BTreeMap::from([("rule".into(), side_a.clone())]),
            &BTreeMap::from([(
                "rule".into(),
                memories::ImportOptions {
                    merge: Some(MergeInputs {
                        common: None,
                        local: side_a.clone(),
                        incoming: side_b.clone(),
                    }),
                    ..memories::ImportOptions::default()
                },
            )]),
        )
        .unwrap();
    assert!(exported.withheld.is_empty(), "{:?}", exported.withheld);
    let reconciled = exported.keys["rule"].clone();
    import(
        &mut b,
        &reconciled,
        false,
        Some(&MergeInputs {
            common: None,
            local: side_b,
            incoming: side_a,
        }),
    )
    .unwrap();

    // Subsequent local edit on importer B is preserved on ordinary import of `reconciled`.
    remember(&mut b, "later after common-none merge", true);
    assert!(import(&mut b, &reconciled, false, None).unwrap().duplicate);
    let published = capture(&b, Some(&reconciled));
    assert_eq!(
        import(&mut a, &published, false, None)
            .unwrap()
            .appended_revisions,
        1
    );
    assert_eq!(
        history(&a).last().unwrap().version.body,
        "later after common-none merge"
    );

    // 2. If a later imported merge M2 replaced M1 from an earlier common ancestor r1
    // (so M2.previous = Some(r1), not M1), importing the superseded [r1, M1] MUST refuse
    // instead of treating M2 as a descendant of M1.
    let mut host1 = SqliteStore::open_in_memory().unwrap();
    let mut host2 = SqliteStore::open_in_memory().unwrap();
    let mut host3 = SqliteStore::open_in_memory().unwrap();
    remember(&mut host1, "r1", false);
    let r1 = capture(&host1, None);
    import(&mut host2, &r1, false, None).unwrap();
    import(&mut host3, &r1, false, None).unwrap();
    remember(&mut host1, "h1", true);
    remember(&mut host2, "h2", true);
    remember(&mut host3, "h3", true);
    let s1 = capture(&host1, Some(&r1));
    let s2 = capture(&host2, Some(&r1));
    let s3 = capture(&host3, Some(&r1));
    remember(&mut host1, "M1", true);
    let m1 = host1
        .export_project_memory_sync_with_resolutions(
            &r1.project_id,
            &BTreeMap::from([("rule".into(), s1.clone())]),
            &BTreeMap::from([(
                "rule".into(),
                memories::ImportOptions {
                    merge: Some(MergeInputs {
                        common: Some(r1.clone()),
                        local: s1.clone(),
                        incoming: s2.clone(),
                    }),
                    ..memories::ImportOptions::default()
                },
            )]),
        )
        .unwrap()
        .keys["rule"]
        .clone();
    // Host3 merges [r1, h3] with [r1, M1] over common=[r1], producing M2 with previous=Some(r1).
    remember(&mut host3, "M2", true);
    let m2 = host3
        .export_project_memory_sync_with_resolutions(
            &r1.project_id,
            &BTreeMap::from([("rule".into(), s3.clone())]),
            &BTreeMap::from([(
                "rule".into(),
                memories::ImportOptions {
                    merge: Some(MergeInputs {
                        common: Some(r1.clone()),
                        local: s3.clone(),
                        incoming: m1.clone(),
                    }),
                    ..memories::ImportOptions::default()
                },
            )]),
        )
        .unwrap()
        .keys["rule"]
        .clone();
    // A peer that had fast-forwarded `m1` ([r1, M1]) adopts `m2` ([r1, M2]) via compared merge
    // over common=[r1], local=m1, incoming=s3 -> history becomes [r1, M1(tagged), M2(tagged, prev=r1)].
    let mut peer_m1 = SqliteStore::open_in_memory().unwrap();
    import(&mut peer_m1, &m1, false, None).unwrap();
    import(
        &mut peer_m1,
        &m2,
        false,
        Some(&MergeInputs {
            common: Some(r1.clone()),
            local: m1.clone(),
            incoming: s3,
        }),
    )
    .unwrap();
    // Common ancestor `r1` is still an ancestor of M2 (duplicate), while superseded `m1`
    // (not an ancestor of M2 since M2.previous = r1) MUST refuse.
    assert!(import(&mut peer_m1, &r1, false, None).unwrap().duplicate);
    assert!(import(&mut peer_m1, &m1, false, None).is_err());
}
