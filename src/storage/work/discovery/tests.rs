use super::*;
use crate::storage::work::test_support::*;
use crate::{DisposeWorkRequest, WorkDisposition};

#[test]
fn discovery_orders_nested_binding_observations_by_run_head() {
    let mut store = SqliteStore::open_in_memory().unwrap();
    let project = ProjectId("context-discovery".into());
    let session = SessionId("coordinator".into());
    let mut items = Vec::new();
    let mut claims = Vec::new();
    for index in 0..2 {
        let mut request = root_request(&project.0, &format!("context-{index}"), index);
        request.actor = actor(&session.0);
        request.notes = vec![format!("Own note {index}")];
        request.assigned_to = Some(session.0.clone());
        let item = store
            .create_work(&request, &DevelopmentNoopRedactor)
            .unwrap();
        claims.push(claim(
            &mut store,
            &item,
            "runner",
            &format!("claim-{index}"),
            index + 2,
            300,
        ));
        items.push(item);
    }
    assert_eq!(
        store
            .work_discovery(&project, &session, &session.0, false, at(4))
            .unwrap()
            .items[0]
            .work
            .work_id,
        items[1].work_id
    );
    let work = &items[0];
    let claim = &claims[0];
    let run = crate::storage::work::query::load_work_run(&store.connection, claim.run_id).unwrap();
    let event_position = |connection: &Connection| {
        connection.query_row(
        "SELECT MAX(position) FROM work_feed_entries WHERE feed_kind = 'project' AND work_id = ?1 AND object_kind = 'work_event'",
        [work.work_id.0.to_string()], |row| row.get::<_, i64>(0),
    ).unwrap()
    };
    let before = event_position(&store.connection);
    let mut observer = actor("runner");
    observer.run_id = Some(run.run_id.0.to_string());
    let observation = crate::ExecutionObservation {
        schema_version: crate::domain::SCHEMA_VERSION,
        project_id: project.clone(),
        binding: crate::ControlWorkBinding {
            root_execution_id: run.root_execution_id,
            work_id: work.work_id,
            run_id: run.run_id,
            work_revision: claim.accepted_work_revision,
            claim_id: claim.claim_id,
            claim_fence: claim.fence,
        },
        session_id: SessionId("runner".into()),
        grant_id: "context-read".into(),
        observation_id: "standalone-read".into(),
        action_fingerprint: ObjectId::from_canonical_bytes(b"read workspace"),
        effect: EffectClass::Observe,
        outcome: ExecutionOutcome::Succeeded,
        source_changed: false,
        reported_source_change: None,
        obligation_rule_set: active_rule_set_id(&store.connection),
        source_basis: None,
        observed_at: Some(at(0)),
        actor: observer,
        recorded_at: at(0),
    };
    let transaction = store.connection.transaction().unwrap();
    crate::storage::work::completion::append_control_execution_observation_on(
        &transaction,
        &observation,
    )
    .unwrap();
    transaction.commit().unwrap();
    // This real observation has binding.work_id, no top-level work_id and no
    // companion work event. Its asserted timestamp is deliberately older.
    assert_eq!(event_position(&store.connection), before);
    for assigned in [true, false] {
        let page = store
            .work_discovery(&project, &session, &session.0, assigned, at(4))
            .unwrap();
        assert_eq!(page.items[0].work.work_id, work.work_id);
        assert_eq!(page.items[0].note.as_deref(), Some("Own note 0"));
    }
    assert!(store.verify_all().unwrap().is_healthy());
}

/// The same actor id, recorded as the agent words record it, in `session`.
fn as_agent(session: &str) -> crate::ActorContext {
    let mut by = actor(session);
    by.actor_id = "coordinator".into();
    by.actor_kind = crate::work_service::WORD_ACTOR_KIND.into();
    by
}

#[test]
fn continuity_treats_typed_host_evidence_as_no_participation_of_its_own() {
    let mut store = SqliteStore::open_in_memory().unwrap();
    let project = ProjectId("continuity-typed-evidence".into());
    let replacement = SessionId("replacement".into());
    let mut request = root_request(&project.0, "earlier-note", 0);
    request.actor = as_agent("earlier");
    request.notes = vec!["Earlier session's note".into()];
    let item = store
        .create_work(&request, &DevelopmentNoopRedactor)
        .unwrap();
    // The replacement session records only typed host evidence under a claim
    // that then lapses: no note, observation or gate of its own. As in the
    // status tests, the real typed evidence persistence helper writes the
    // rows this read selects from, without driving a host control turn.
    let claim = claim(&mut store, &item, &replacement.0, "claim-new", 1, 5);
    let run = crate::storage::work::query::load_work_run(&store.connection, claim.run_id).unwrap();
    let evidence = crate::EnvironmentEvidence {
        schema_version: crate::domain::SCHEMA_VERSION,
        project_id: project.clone(),
        binding: crate::ControlWorkBinding {
            root_execution_id: run.root_execution_id,
            work_id: item.work_id,
            run_id: run.run_id,
            work_revision: claim.accepted_work_revision,
            claim_id: claim.claim_id,
            claim_fence: claim.fence,
        },
        session_id: replacement.clone(),
        source_basis: crate::ExecutionSourceBasis {
            git_tree: None,
            workspace_id: "workspace".into(),
            source_revision: "revision-1".into(),
            source_root_generation: None,
            source_root_state: None,
        },
        environment_fingerprint: ObjectId::from_canonical_bytes(b"environment"),
        components: None,
        observed_at: at(2),
        actor: as_agent(&replacement.0),
        recorded_at: at(2),
    };
    let transaction = store.connection.transaction().unwrap();
    crate::storage::work::completion::append_control_environment_evidence_on(
        &transaction,
        &evidence,
    )
    .unwrap();
    transaction.commit().unwrap();
    let own = store
        .work_discovery(&project, &replacement, "coordinator", false, at(10))
        .unwrap();
    assert_eq!(own.items.len(), 0, "typed evidence is not an own row");
    // So it does not hide the earlier session's participation either.
    let continuity = store
        .work_discovery_same_actor(&project, &replacement, "coordinator", at(10))
        .unwrap();
    assert_eq!(continuity.items.len(), 1);
    assert_eq!(continuity.items[0].work.work_id, item.work_id);
    assert_eq!(
        continuity.items[0].note.as_deref(),
        Some("Earlier session's note")
    );
}

#[test]
fn continuity_excludes_every_shell_default_actor_marker() {
    for source in [
        crate::domain::DEFAULTED_OS_USER_ACTOR_SOURCE,
        crate::domain::DEFAULTED_PROCESS_ACTOR_SOURCE,
    ] {
        let mut store = SqliteStore::open_in_memory().unwrap();
        let project = ProjectId("defaulted-continuity".into());
        let mut defaulted = as_agent("earlier");
        defaulted
            .provenance_chain
            .push(crate::domain::ProvenanceLink {
                relation: crate::domain::ProvenanceRelation::DerivedFrom,
                source: source.into(),
                reference: Some(crate::domain::DEFAULTED_ACTOR_REFERENCE.into()),
            });
        let mut request = root_request(&project.0, "defaulted-note", 0);
        request.actor = defaulted;
        request.notes = vec!["Defaulted actor note".into()];
        let item = store
            .create_work(&request, &DevelopmentNoopRedactor)
            .unwrap();
        let continuity = store
            .work_discovery_same_actor(
                &project,
                &SessionId("replacement".into()),
                "coordinator",
                at(2),
            )
            .unwrap();
        assert_eq!(
            continuity.items.len(),
            0,
            "defaulted actor marker {source} must not appear in same-actor continuity"
        );
        // The earlier session itself still sees its own participation.
        let own = store
            .work_discovery(
                &project,
                &SessionId("earlier".into()),
                "coordinator",
                false,
                at(2),
            )
            .unwrap();
        assert_eq!(own.items.len(), 1);
        assert_eq!(own.items[0].work.work_id, item.work_id);
        assert!(store.verify_all().unwrap().is_healthy());
    }
}

#[test]
fn discovery_and_continuity_plans_use_open_participation_without_touching_objects() {
    let store = SqliteStore::open_in_memory().unwrap();
    let explain = |sql: &str, params: &[&dyn rusqlite::ToSql]| -> Vec<String> {
        let mut stmt = store
            .connection
            .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
            .unwrap();
        stmt.query_map(params, |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    };

    let participated = explain(
        discovery_sql(false),
        &[&"p", &"s1", &0_i64, &DISCOVERY_LIMIT],
    );
    assert!(
        participated
            .iter()
            .any(|line| line.contains("work_open_participation_session")),
        "participated discovery must use work_open_participation_session: {participated:?}"
    );
    assert!(
        !participated.iter().any(|line| line.contains("objects")),
        "participated discovery must not read objects in SQL: {participated:?}"
    );

    let continuity = explain(
        ACTOR_CONTINUITY_SQL,
        &[
            &"p",
            &"s2",
            &0_i64,
            &DISCOVERY_LIMIT,
            &"actor",
            &crate::work_service::WORD_ACTOR_KIND,
        ],
    );
    assert!(
        continuity
            .iter()
            .any(|line| line.contains("work_open_participation_actor")),
        "continuity discovery must use work_open_participation_actor: {continuity:?}"
    );
    assert!(
        !continuity.iter().any(|line| line.contains("objects")),
        "continuity discovery must not read objects in SQL: {continuity:?}"
    );

    let named_root = explain(
        crate::storage::control_runtime::NAMED_ROOT_BOUND_LOOKUP_SQL,
        &[&"claim-1", &1_i64],
    );
    assert!(
        named_root.iter().any(|line| line
            .contains("SEARCH objects USING INDEX objects_work_named_root_binding_bound")),
        "named-root bound lookup must use partial index: {named_root:?}"
    );
    assert!(
        !named_root.iter().any(|line| line.contains("SCAN objects")),
        "named-root bound lookup must never SCAN objects: {named_root:?}"
    );
}

#[test]
fn named_root_index_repair_tolerates_malformed_json_and_lookup_uses_index() {
    let store = SqliteStore::open_in_memory().unwrap();
    let valid_payload = br#"{"claim_id":"claim-valid","generation":7,"kind":"bound"}"#;
    store
        .connection
        .execute(
            "INSERT INTO objects (object_id, object_kind, canonical_json)
             VALUES (?1, 'named_root_binding', ?2)",
            params!["nrb-valid", valid_payload.as_slice()],
        )
        .unwrap();
    // Inject a malformed non-JSON named_root_binding blob: index rebuild must
    // still complete without a SQLite malformed-JSON error, and the valid row
    // must remain discoverable through the forced index.
    store
        .connection
        .execute(
            "INSERT INTO objects (object_id, object_kind, canonical_json)
             VALUES (?1, 'named_root_binding', ?2)",
            params!["nrb-corrupt", b"{not-json".as_slice()],
        )
        .unwrap();
    let findings =
        crate::storage::work::schema::repair_rebuildable_schema_on(&store.connection).unwrap();
    assert!(findings.is_empty(), "unexpected findings: {findings:?}");

    let found: Option<String> = store
        .connection
        .query_row(
            crate::storage::control_runtime::NAMED_ROOT_BOUND_LOOKUP_SQL,
            params!["claim-valid", 7_i64],
            |row| row.get(0),
        )
        .optional()
        .unwrap();
    assert_eq!(found.as_deref(), Some("nrb-valid"));
}

#[test]
fn open_participation_rebuild_verify_and_reopen_tolerate_malformed_handoff_blob() {
    let mut store = SqliteStore::open_in_memory().unwrap();
    let project = ProjectId("corrupt-event-tolerance".into());
    let session = SessionId("owner".into());
    let mut request = root_request(&project.0, "corrupt-event-item", 0);
    request.actor = as_agent(&session.0);
    request.notes = vec!["Healthy note".into()];
    let item = store
        .create_work(&request, &DevelopmentNoopRedactor)
        .unwrap();
    let held = claim(&mut store, &item, &session.0, "claim-corrupt-test", 1, 300);
    let ev = evidence(&mut store, &item, &held, &session.0, "ev-corrupt-test", 2);
    let _cp = checkpoint(
        &mut store,
        &item,
        &held,
        &session.0,
        "cp-corrupt-test",
        3,
        std::slice::from_ref(&ev),
    );
    let _seal = complete(
        &mut store,
        &item,
        &held,
        &session.0,
        &ev,
        "complete-corrupt-test",
        4,
    )
    .expect("complete item");

    // Corrupt a non-work_event object with a valid 64-hex ObjectId and attach
    // it as a work_event project feed entry so SQLite does not reject the write
    // via objects_work_event_work_id, and collect_derived reaches the JSON
    // decode path rather than invalid_id.
    let bad_event_id = "000000000000000000000000000000000000000000000000000000000000bad1";
    store
        .connection
        .execute(
            "INSERT INTO objects (object_id, object_kind, canonical_json)
             VALUES (?1, 'corrupt_kind', ?2)",
            params![bad_event_id, b"{not-json".as_slice()],
        )
        .unwrap();
    let next_pos: i64 = store
        .connection
        .query_row(
            "SELECT MAX(position) + 1 FROM work_feed_entries
             WHERE feed_kind = 'project' AND feed_id = ?1",
            [&project.0],
            |row| row.get(0),
        )
        .unwrap();
    store
        .connection
        .execute(
            "UPDATE work_feed_heads SET position = ?2
             WHERE feed_kind = 'project' AND feed_id = ?1",
            params![&project.0, next_pos],
        )
        .unwrap();
    store
        .connection
        .execute(
            "INSERT INTO work_feed_entries (feed_kind, feed_id, position, object_kind, object_id, work_id)
             VALUES ('project', ?1, ?2, 'work_event', ?3, ?4)",
            params![&project.0, next_pos, bad_event_id, item.work_id.0.to_string()],
        )
        .unwrap();

    // Reopen must still succeed and restore the healthy participation rows
    // before any explicit rebuild runs.
    let closed = store.get_work_item(item.work_id).expect("completed item");
    store
        .reopen_work(
            &crate::ReopenWorkRequest {
                work_id: closed.work_id,
                expected_work_revision: closed.revision,
                reason: "Reopen despite corrupt historical blob".into(),
                actor: as_agent(&session.0),
                idempotency_key: "reopen-corrupt-test".into(),
                reopened_at: at(5),
            },
            &DevelopmentNoopRedactor,
        )
        .expect("reopen should skip unreadable historical record");
    let restored_count: i64 = store
        .connection
        .query_row(
            "SELECT COUNT(*) FROM work_open_participation WHERE work_id = ?1",
            [item.work_id.0.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        restored_count, 2,
        "reopen must restore healthy participation rows"
    );

    // Verify before rebuild: healthy rows match, and the corrupt blob produces
    // a JSON/decode finding (never invalid_id, never a raw SQLite error).
    let mut checked = 0;
    let mut invalid = Vec::new();
    crate::storage::work::open_participation::verify(&store.connection, &mut checked, &mut invalid)
        .expect("verify must not abort with malformed JSON error");
    assert!(
        invalid
            .iter()
            .any(|f| f.contains(bad_event_id) && !f.ends_with(":invalid_id")),
        "expected JSON decode finding for {bad_event_id}, got: {invalid:?}"
    );

    // Rebuild must produce the same structured finding without aborting.
    let rebuild_findings = crate::storage::work::open_participation::rebuild(&store.connection)
        .expect("rebuild must not abort with malformed JSON error");
    assert!(
        rebuild_findings
            .iter()
            .any(|f| f.contains(bad_event_id) && !f.ends_with(":invalid_id")),
        "expected structured decode finding for {bad_event_id}, got: {rebuild_findings:?}"
    );
}

#[test]
fn discovery_sql_work_does_not_grow_with_unrelated_open_items() {
    let mut store = SqliteStore::open_in_memory().unwrap();
    let project = ProjectId("open-scale-project".into());
    let own_session = SessionId("own-session".into());
    let replacement = SessionId("replacement-session".into());

    let mut target_req = root_request(&project.0, "target-open", 0);
    target_req.actor = as_agent(&own_session.0);
    target_req.notes = vec!["Own target note".into()];
    store
        .create_work(&target_req, &DevelopmentNoopRedactor)
        .unwrap();

    let measure = |store: &SqliteStore| {
        let own = store
            .work_discovery(&project, &own_session, "coordinator", false, at(5))
            .unwrap();
        assert_eq!(own.items.len(), 1);
        let cont = store
            .work_discovery_same_actor(&project, &replacement, "coordinator", at(5))
            .unwrap();
        assert_eq!(cont.items.len(), 1);
        (own.vm_steps, cont.vm_steps)
    };

    let mut before = None;
    for index in 0..=32 {
        let mut other = root_request(&project.0, &format!("other-open-{index}"), 0);
        let mut other_actor = actor(&format!("other-session-{index}"));
        other_actor.actor_id = format!("other-actor-{index}");
        other_actor.actor_kind = crate::work_service::WORD_ACTOR_KIND.into();
        other.actor = other_actor;
        other.notes = (0..8)
            .map(|n| format!("Unrelated open note {index}/{n}"))
            .collect();
        store.create_work(&other, &DevelopmentNoopRedactor).unwrap();
        if index == 0 {
            before = Some(measure(&store));
        }
    }
    let (own_before, cont_before) = before.unwrap();
    let (own_after, cont_after) = measure(&store);
    assert!(
        own_after <= own_before,
        "unrelated open items increased participated discovery VM work: {own_before} -> {own_after}"
    );
    assert!(
        cont_after <= cont_before,
        "unrelated open items increased continuity discovery VM work: {cont_before} -> {cont_after}"
    );
    assert!(store.verify_all().unwrap().is_healthy());
}

#[test]
fn open_participation_prunes_on_close_restores_on_reopen_and_survives_repair() {
    let mut store = SqliteStore::open_in_memory().unwrap();
    let project = ProjectId("reopen-participation".into());
    let session = SessionId("owner".into());
    let mut request = root_request(&project.0, "reopen-item", 0);
    request.actor = as_agent(&session.0);
    request.notes = vec!["Initial note".into()];
    let item = store
        .create_work(&request, &DevelopmentNoopRedactor)
        .unwrap();

    let count_rows = |store: &SqliteStore| -> i64 {
        store
            .connection
            .query_row(
                "SELECT COUNT(*) FROM work_open_participation WHERE work_id = ?1",
                [item.work_id.0.to_string()],
                |row| row.get(0),
            )
            .unwrap()
    };
    assert_eq!(count_rows(&store), 1);

    // Claim, record run evidence, and complete the item: trigger must prune its
    // open-participation rows once it leaves `open`.
    let held = claim(&mut store, &item, &session.0, "claim-for-complete", 1, 300);
    let ev = evidence(&mut store, &item, &held, &session.0, "ev-for-complete", 2);
    let _cp = checkpoint(
        &mut store,
        &item,
        &held,
        &session.0,
        "cp-for-complete",
        3,
        std::slice::from_ref(&ev),
    );
    assert_eq!(count_rows(&store), 2);
    let _seal = complete(
        &mut store,
        &item,
        &held,
        &session.0,
        &ev,
        "complete-for-prune",
        4,
    )
    .expect("complete item");
    assert_eq!(count_rows(&store), 0);
    assert!(store.verify_all().unwrap().is_healthy());

    // Reopen the item: sync_work_on must repopulate its participation rows.
    let closed = store.get_work_item(item.work_id).expect("completed item");
    store
        .reopen_work(
            &crate::ReopenWorkRequest {
                work_id: closed.work_id,
                expected_work_revision: closed.revision,
                reason: "Reopening to test restore".into(),
                actor: as_agent(&session.0),
                idempotency_key: "reopen-for-restore".into(),
                reopened_at: at(4),
            },
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    assert_eq!(count_rows(&store), 2);
    let own = store
        .work_discovery(&project, &session, "coordinator", false, at(5))
        .unwrap();
    assert_eq!(own.items.len(), 1);
    assert_eq!(own.items[0].work.work_id, item.work_id);
    assert!(store.verify_all().unwrap().is_healthy());

    // Explicit projection repair rebuilds the exact same rows cleanly.
    let findings =
        crate::storage::work::schema::repair_rebuildable_schema_on(&store.connection).unwrap();
    assert!(findings.is_empty(), "unexpected findings: {findings:?}");
    assert_eq!(count_rows(&store), 2);
    assert!(store.verify_all().unwrap().is_healthy());
}

#[test]
fn ordinary_and_read_only_opens_configure_32_mib_sqlite_cache_without_mmap() {
    let directory = crate::test_support::temp_home().expect("temp dir");
    let database = directory.path().join("cache-check.db");
    {
        let rw = SqliteStore::open(&database).expect("open rw");
        let cache: i64 = rw
            .connection
            .pragma_query_value(Some("main"), "cache_size", |row| row.get(0))
            .unwrap();
        let mmap: i64 = rw
            .connection
            .pragma_query_value(Some("main"), "mmap_size", |row| row.get(0))
            .unwrap();
        assert_eq!(cache, -32_768);
        assert_eq!(mmap, 0);
    }
    let ro = SqliteStore::open_existing_read_only(&database).expect("open ro");
    let cache: i64 = ro
        .connection
        .pragma_query_value(Some("main"), "cache_size", |row| row.get(0))
        .unwrap();
    let mmap: i64 = ro
        .connection
        .pragma_query_value(Some("main"), "mmap_size", |row| row.get(0))
        .unwrap();
    assert_eq!(cache, -32_768);
    assert_eq!(mmap, 0);
}

#[test]
fn continuity_sql_work_does_not_grow_with_unrelated_closed_history() {
    let mut store = SqliteStore::open_in_memory().unwrap();
    let project = ProjectId("continuity-project".into());
    let replacement = SessionId("replacement".into());
    for index in 0..2 {
        let mut request = root_request(&project.0, &format!("candidate-{index}"), index);
        request.actor = as_agent("earlier");
        request.notes = vec![format!("Earlier note {index}")];
        store
            .create_work(&request, &DevelopmentNoopRedactor)
            .unwrap();
    }
    let measure = |store: &SqliteStore| {
        let page = store
            .work_discovery_same_actor(&project, &replacement, "coordinator", at(3))
            .unwrap();
        assert_eq!(page.items.len(), 2);
        assert_eq!(page.omitted, 0);
        page.vm_steps
    };
    let mut before = None;
    for index in 0..=32 {
        let mut request = root_request(&project.0, &format!("closed-{index}"), 0);
        // Closed history by the very same actor, which must not be read.
        request.actor = as_agent("earlier");
        request.notes = (0..16)
            .map(|n| format!("Closed note {index}/{n}"))
            .collect();
        let item = store
            .create_work(&request, &DevelopmentNoopRedactor)
            .unwrap();
        store
            .dispose_work(
                &DisposeWorkRequest {
                    work_id: item.work_id,
                    expected_work_revision: item.revision,
                    replacement_id: None,
                    disposition: WorkDisposition::Cancelled,
                    reason: "Unrelated retained history".into(),
                    actor: actor("planner"),
                    idempotency_key: format!("close-{index}"),
                    disposed_at: at(1),
                },
                &DevelopmentNoopRedactor,
            )
            .unwrap();
        if index == 0 {
            // As below: seed a trailing key before measuring.
            before = Some(measure(&store));
        }
    }
    let (before, after) = (before.unwrap(), measure(&store));
    assert!(
        after <= before,
        "closed history increased SQLite VM work: {before} -> {after}"
    );
    assert!(store.verify_all().unwrap().is_healthy());
}

#[test]
fn discovery_sql_work_does_not_grow_with_unrelated_closed_history() {
    let mut store = SqliteStore::open_in_memory().unwrap();
    let project = ProjectId("discovery-project".into());
    let session = SessionId("coordinator".into());
    for index in 0..2 {
        let mut request = root_request(&project.0, &format!("candidate-{index}"), index);
        request.actor = actor(&session.0);
        request.notes = vec![format!("Own note {index}")];
        request.assigned_to = Some(session.0.clone());
        store
            .create_work(&request, &DevelopmentNoopRedactor)
            .unwrap();
    }
    let measure = |store: &SqliteStore| {
        [true, false].map(|assigned| {
            let page = store
                .work_discovery(&project, &session, &session.0, assigned, at(3))
                .unwrap();
            assert_eq!(page.items.len(), 2);
            assert_eq!(page.omitted, 0);
            page.vm_steps
        })
    };
    let mut before = None;
    for index in 0..=32 {
        let mut request = root_request(&project.0, &format!("closed-{index}"), 0);
        request.notes = (0..16)
            .map(|n| format!("Unrelated closed note {index}/{n}"))
            .collect();
        let item = store
            .create_work(&request, &DevelopmentNoopRedactor)
            .unwrap();
        store
            .dispose_work(
                &DisposeWorkRequest {
                    work_id: item.work_id,
                    expected_work_revision: item.revision,
                    replacement_id: None,
                    disposition: WorkDisposition::Cancelled,
                    reason: "Unrelated retained history".into(),
                    actor: actor("planner"),
                    idempotency_key: format!("close-{index}"),
                    disposed_at: at(1),
                },
                &DevelopmentNoopRedactor,
            )
            .unwrap();
        if index == 0 {
            // Seed a nonmatching trailing key before measuring: an indexed
            // end-of-range probe takes two more VM steps than end-of-table.
            // The assertion then isolates history growth, not that boundary.
            before = Some(measure(&store));
        }
    }
    let after = measure(&store);
    let mut plan = store
        .connection
        .prepare(&format!("EXPLAIN QUERY PLAN {}", discovery_sql(true)))
        .unwrap();
    let lines = plan
        .query_map(
            rusqlite::params![project.0, session.0, session.0, DISCOVERY_LIMIT],
            |row| row.get::<_, String>(3),
        )
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert!(
        lines
            .iter()
            .any(|line| line.contains("work_items_assigned"))
    );
    for (before, after) in before.unwrap().into_iter().zip(after) {
        assert!(
            after <= before,
            "unrelated history increased SQLite VM work: {before} -> {after}"
        );
    }
    assert!(store.verify_all().unwrap().is_healthy());
}
