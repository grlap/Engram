use super::*;
use crate::storage::work::test_support::*;
use crate::{ChildRequirement, DecomposeWorkRequest, WorkPlanningAuthority};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

fn completed(store: &mut SqliteStore, key: &str, open_child: bool) {
    let request = root_request("stranded-cost", key, 0);
    let parent = store
        .create_work(&request, &DevelopmentNoopRedactor)
        .unwrap();
    if open_child {
        store
            .decompose_work(
                &DecomposeWorkRequest {
                    parent_id: parent.work_id,
                    expected_parent_revision: parent.revision,
                    children: vec![child(
                        &format!("{key}-child"),
                        ChildRequirement::Optional,
                        "Follow-up",
                    )],
                    prerequisites: vec![],
                    authority: WorkPlanningAuthority::Project,
                    actor: actor("planner"),
                    idempotency_key: format!("{key}-plan"),
                    created_at: at(1),
                },
                &DevelopmentNoopRedactor,
            )
            .unwrap();
    }
    let parent = store.get_work_item(parent.work_id).unwrap();
    let held = claim(store, &parent, "planner", &format!("{key}-claim"), 2, 3600);
    let parent = store.get_work_item(parent.work_id).unwrap();
    let proof = evidence(store, &parent, &held, "planner", &format!("{key}-proof"), 3);
    checkpoint(
        store,
        &parent,
        &held,
        "planner",
        &format!("{key}-checkpoint"),
        4,
        std::slice::from_ref(&proof),
    );
    complete(
        store,
        &parent,
        &held,
        "planner",
        &proof,
        &format!("{key}-done"),
        5,
    )
    .unwrap();
}

fn measure(store: &SqliteStore, session: &str) -> (usize, usize) {
    // Count every VM instruction in production discovery, including canonical
    // item/anchor loads and snapshot statements, not just the candidate SQL.
    let steps = Arc::new(AtomicUsize::new(0));
    let counter = steps.clone();
    store
        .connection
        .progress_handler(
            1,
            Some(move || {
                counter.fetch_add(1, Ordering::Relaxed);
                false
            }),
        )
        .unwrap();
    let page = store
        .stranded_work_children(
            &ProjectId("stranded-cost".into()),
            &SessionId(session.into()),
        )
        .unwrap();
    store
        .connection
        .progress_handler(0, None::<fn() -> bool>)
        .unwrap();
    (
        page.items.len() + page.omitted,
        steps.load(Ordering::Relaxed),
    )
}

#[test]
fn stranded_discovery_vm_work_does_not_grow_with_unrelated_completed_history() {
    let mut store = SqliteStore::open_in_memory().unwrap();
    completed(&mut store, "candidate", true);
    completed(&mut store, "seed-closed", false);
    let before = [measure(&store, "planner"), measure(&store, "stranger")];
    for index in 0..32 {
        completed(&mut store, &format!("unrelated-{index}"), false);
    }
    for (baseline, after) in before
        .into_iter()
        .zip([measure(&store, "planner"), measure(&store, "stranger")])
    {
        assert_eq!(after.0, baseline.0);
        assert!(
            after.1 <= baseline.1,
            "unrelated Completed history increased VM steps: {baseline:?} -> {after:?}"
        );
    }
}

#[test]
fn stranded_participation_stops_before_later_families_after_a_valid_event() {
    let mut store = SqliteStore::open_in_memory().unwrap();
    completed(&mut store, "candidate", true);
    let before = measure(&store, "planner");
    // Breaking a later family's query is a discriminator: an eager UNION or
    // continued probe would fail, whereas a valid native anchor already suffices.
    store
        .connection
        .execute_batch("ALTER TABLE work_restored_records RENAME TO hidden_history")
        .unwrap();
    assert_eq!(measure(&store, "planner"), before);
    assert!(
        store
            .stranded_work_children(
                &ProjectId("stranded-cost".into()),
                &SessionId("stranger".into())
            )
            .is_err()
    );
}

#[test]
fn stranded_anchor_queries_use_objects_work_actor_session_index() {
    let store = SqliteStore::open_in_memory().unwrap();
    for (index, expected_binding) in [
        (0, "SEARCH entry USING INDEX"),
        (1, "SEARCH note USING COVERING INDEX work_run_evidence_work"),
        (2, "SEARCH note USING INDEX"),
        (3, "SEARCH note USING INDEX"),
    ] {
        let (family, sql) = ANCHOR_FAMILIES[index];
        let plan = store
            .connection
            .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
            .unwrap()
            .query_map(params!["w", "p", "s", "wsimple"], |row| {
                row.get::<_, String>(3)
            })
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
            .join(" | ");
        assert!(
            plan.contains("SEARCH object USING INDEX objects_work_actor_session"),
            "family {family} must drive from objects_work_actor_session: {plan}"
        );
        assert!(
            plan.contains(expected_binding),
            "family {family} must probe its binding table by key: {plan}"
        );
    }
}

fn completed_with_observations(store: &mut SqliteStore, key: &str, observation_count: i32) {
    let request = root_request("stranded-cost", key, 0);
    let parent = store
        .create_work(&request, &DevelopmentNoopRedactor)
        .unwrap();
    store
        .decompose_work(
            &DecomposeWorkRequest {
                parent_id: parent.work_id,
                expected_parent_revision: parent.revision,
                children: vec![child(
                    &format!("{key}-child"),
                    ChildRequirement::Optional,
                    "Follow-up",
                )],
                prerequisites: vec![],
                authority: WorkPlanningAuthority::Project,
                actor: actor("planner"),
                idempotency_key: format!("{key}-plan"),
                created_at: at(1),
            },
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    let parent = store.get_work_item(parent.work_id).unwrap();
    let held = claim(store, &parent, "planner", &format!("{key}-claim"), 2, 3600);
    let parent = store.get_work_item(parent.work_id).unwrap();
    for index in 0..observation_count {
        let session_id = SessionId(format!("observer-{index}"));
        let observer = crate::domain::non_holder_note_actor(actor(&format!("observer-{index}")));
        store
            .record_work_observation(
                &crate::domain::RecordWorkObservationRequest {
                    status: false,
                    project_id: ProjectId("stranded-cost".into()),
                    work_id: parent.work_id,
                    expected_work_revision: parent.revision,
                    session_id,
                    summary: format!("observation {index}"),
                    refs: vec![],
                    actor: observer,
                    idempotency_key: format!("{key}-obs-{index}"),
                    recorded_at: at(10 + i64::from(index)),
                },
                &DevelopmentNoopRedactor,
            )
            .unwrap();
    }
    let proof = evidence(
        store,
        &parent,
        &held,
        "planner",
        &format!("{key}-proof"),
        100,
    );
    checkpoint(
        store,
        &parent,
        &held,
        "planner",
        &format!("{key}-checkpoint"),
        101,
        std::slice::from_ref(&proof),
    );
    complete(
        store,
        &parent,
        &held,
        "planner",
        &proof,
        &format!("{key}-done"),
        102,
    )
    .unwrap();
}

#[test]
fn stranded_discovery_vm_work_stays_bounded_as_parent_history_grows() {
    let mut small = SqliteStore::open_in_memory().unwrap();
    completed_with_observations(&mut small, "parent", 1);
    let baseline = measure(&small, "stranger");
    assert_eq!(baseline.0, 0);

    let mut heavy = SqliteStore::open_in_memory().unwrap();
    completed_with_observations(&mut heavy, "parent", 32);
    let after = measure(&heavy, "stranger");
    assert_eq!(after.0, 0);
    assert!(
        after.1 <= baseline.1,
        "growing unrelated parent history increased stranger VM steps: {baseline:?} -> {after:?}"
    );
    // An observer who recorded an observation on the completed parent is
    // still found via the indexed observation family.
    let observer_hit = measure(&heavy, "observer-15");
    assert_eq!(observer_hit.0, 1);
}

#[test]
fn stranded_index_rebuilds_cleanly_with_malformed_json_and_missing_index_repair() {
    let directory = crate::test_support::temp_home().unwrap();
    let database = directory.path().join("stranded-rebuild.db");
    let mut store = SqliteStore::open(&database).unwrap();
    completed(&mut store, "healthy-parent", true);
    assert_eq!(
        store
            .stranded_work_children(
                &ProjectId("stranded-cost".into()),
                &SessionId("planner".into()),
            )
            .unwrap()
            .items
            .len(),
        1
    );
    drop(store);

    // Drop the rebuildable index and verify read-only open and readiness both
    // report ProjectionRepairRequired until public transactional repair runs.
    let connection = Connection::open(&database).unwrap();
    connection
        .execute_batch("DROP INDEX objects_work_actor_session")
        .unwrap();
    connection.close().unwrap();

    for error in [
        SqliteStore::open_existing_read_only(&database)
            .err()
            .expect("read-only open must refuse"),
        SqliteStore::readiness(&database, None).unwrap_err(),
    ] {
        assert_eq!(
            crate::storage::store_open_refusal_kind(&error),
            crate::storage::StoreOpenRefusalKind::ProjectionRepairRequired,
            "missing objects_work_actor_session must request projection repair: {error}"
        );
    }

    assert!(
        SqliteStore::repair_rebuildable_projections(&database)
            .unwrap()
            .is_healthy()
    );
    SqliteStore::readiness(&database, None).unwrap();

    // Also verify index rebuild itself tolerates malformed JSON for kinds
    // covered by objects_work_actor_session without aborting CREATE INDEX.
    let connection = Connection::open(&database).unwrap();
    connection
        .execute_batch("DROP INDEX objects_work_actor_session")
        .unwrap();
    for (fill, kind) in [('e', "work_observation"), ('f', "verification_evidence")] {
        connection
            .execute(
                "INSERT INTO objects (object_id, object_kind, canonical_json)
                 VALUES (?1, ?2, ?3)",
                params![
                    fill.to_string().repeat(64),
                    kind,
                    b"{malformed json".as_slice()
                ],
            )
            .unwrap();
    }
    let findings = crate::storage::work::schema::repair_rebuildable_schema_on(&connection).unwrap();
    assert_eq!(
        findings.len(),
        1,
        "expected only the malformed observation finding: {findings:?}"
    );
    assert!(
        findings[0].starts_with(&format!(
            "work_observation:{}:unprojectable:",
            "e".repeat(64)
        )),
        "unexpected repair finding: {findings:?}"
    );
    connection.close().unwrap();

    // After repair, read-only open succeeds and returns the stranded child.
    let readonly = SqliteStore::open_existing_read_only(&database).unwrap();
    let page = readonly
        .stranded_work_children(
            &ProjectId("stranded-cost".into()),
            &SessionId("planner".into()),
        )
        .unwrap();
    assert_eq!(page.items.len(), 1);
}

#[test]
fn stranded_run_anchor_index_matches_nested_binding_work_id_kinds() {
    let mut store = SqliteStore::open_in_memory().unwrap();
    completed(&mut store, "nested-binding", true);
    let parent_id_str: String = store
        .connection
        .query_row(
            "SELECT work_id FROM work_items WHERE lifecycle = 'completed'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let parent_work_id = parse_work_id(&parent_id_str).unwrap();
    let parent_simple = parent_work_id.0.simple().to_string();
    let other_id_str = crate::WorkId::new().0.to_string();
    let run_id: String = store
        .connection
        .query_row(
            "SELECT run_id FROM work_runs WHERE work_id = ?1 LIMIT 1",
            [&parent_id_str],
            |row| row.get(0),
        )
        .unwrap();

    // Positive cases across nested binding paths and alternate UUID spellings.
    for (fill, kind, session, payload) in [
        (
            'a',
            "verification_evidence",
            "verifier-session",
            serde_json::json!({
                "binding": { "work_id": parent_id_str.to_uppercase() },
                "actor": { "session_id": "verifier-session" }
            }),
        ),
        (
            'b',
            "environment_evidence",
            "env-session",
            serde_json::json!({
                "binding": { "work_id": format!("{{{}}}", parent_id_str.to_uppercase()) },
                "actor": { "session_id": "env-session" }
            }),
        ),
        (
            'c',
            "imported_evidence_consumption",
            "import-session",
            serde_json::json!({
                "request": { "binding": { "work_id": format!("urn:uuid:{parent_id_str}") } },
                "actor": { "session_id": "import-session" }
            }),
        ),
        (
            'd',
            "work_evidence",
            "simple-uuid-session",
            serde_json::json!({
                "work_id": parent_simple.to_uppercase(),
                "actor": { "session_id": "simple-uuid-session" }
            }),
        ),
    ] {
        let id = fill.to_string().repeat(64);
        store
            .connection
            .execute(
                "INSERT INTO objects (object_id, object_kind, canonical_json)
                 VALUES (?1, ?2, ?3)",
                params![id, kind, serde_json::to_vec(&payload).unwrap()],
            )
            .unwrap();
        store
            .connection
            .execute(
                "INSERT INTO work_run_evidence (evidence_id, work_id, run_id, evidence_kind)
                 VALUES (?1, ?2, ?3, 'generic')",
                params![id, parent_id_str, run_id],
            )
            .unwrap();
        let matched: (String, String) = store
            .connection
            .query_row(
                RUN_ANCHOR,
                params![parent_id_str, "stranded-cost", session, parent_simple],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(matched, (id, kind.to_owned()));
    }

    // Negative cases: top-level work_id must not spoof binding.work_id on
    // verification_evidence, and non-string actor.session_id must not match.
    for (fill, kind, session, payload) in [
        (
            '1',
            "verification_evidence",
            "spoof-session",
            serde_json::json!({
                "work_id": parent_id_str,
                "binding": { "work_id": other_id_str },
                "actor": { "session_id": "spoof-session" }
            }),
        ),
        (
            '2',
            "work_evidence",
            "12345",
            serde_json::json!({
                "work_id": parent_id_str,
                "actor": { "session_id": 12345 }
            }),
        ),
    ] {
        let id = fill.to_string().repeat(64);
        store
            .connection
            .execute(
                "INSERT INTO objects (object_id, object_kind, canonical_json)
                 VALUES (?1, ?2, ?3)",
                params![id, kind, serde_json::to_vec(&payload).unwrap()],
            )
            .unwrap();
        store
            .connection
            .execute(
                "INSERT INTO work_run_evidence (evidence_id, work_id, run_id, evidence_kind)
                 VALUES (?1, ?2, ?3, 'generic')",
                params![id, parent_id_str, run_id],
            )
            .unwrap();
        let matched: Option<String> = store
            .connection
            .query_row(
                RUN_ANCHOR,
                params![parent_id_str, "stranded-cost", session, parent_simple],
                |row| row.get(0),
            )
            .optional()
            .unwrap();
        assert_eq!(
            matched, None,
            "negative case {kind}/{session} must not match"
        );
    }
}

#[test]
fn stranded_uppercase_uuid_anchor_matches_and_mismatched_work_id_is_caught_by_doctor() {
    let mut store = SqliteStore::open_in_memory().unwrap();
    completed_with_observations(&mut store, "uuid-contract", 1);
    let (obs_id, parent_id_str, raw_json): (String, String, Vec<u8>) = store
        .connection
        .query_row(
            "SELECT o.observation_id, o.work_id, obj.canonical_json
             FROM work_observations o
             JOIN objects obj ON obj.object_id = o.observation_id
             LIMIT 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();

    // Rewrite the stored observation JSON with an uppercase hyphenated UUID
    // and matching content hash across all referencing tables: typed decoding
    // and indexed stranded discovery must both continue to match it.
    let mut value: serde_json::Value = serde_json::from_slice(&raw_json).unwrap();
    value["work_id"] = serde_json::Value::String(parent_id_str.to_uppercase());
    let upper_bytes = serde_json_canonicalizer::to_vec(&value).unwrap();
    let upper_hash = ObjectId::from_canonical_bytes(&upper_bytes)
        .as_str()
        .to_owned();
    store
        .connection
        .execute_batch("PRAGMA foreign_keys = OFF;")
        .unwrap();
    store
        .connection
        .execute(
            "UPDATE objects SET object_id = ?1, canonical_json = ?2 WHERE object_id = ?3",
            params![upper_hash, upper_bytes, obs_id],
        )
        .unwrap();
    store
        .connection
        .execute(
            "UPDATE work_observations SET observation_id = ?1 WHERE observation_id = ?2",
            params![upper_hash, obs_id],
        )
        .unwrap();
    store
        .connection
        .execute(
            "UPDATE work_feed_entries SET object_id = ?1 WHERE object_id = ?2",
            params![upper_hash, obs_id],
        )
        .unwrap();
    store
        .connection
        .execute_batch("PRAGMA foreign_keys = ON;")
        .unwrap();

    let page = store
        .stranded_work_children(
            &ProjectId("stranded-cost".into()),
            &SessionId("observer-0".into()),
        )
        .unwrap();
    assert_eq!(page.items.len(), 1);

    // Explicit contract: if an observation's canonical work_id drifts away from
    // its projection row's work_id, the indexed advisory skips it and doctor
    // reports the corruption.
    let other_work_id = crate::WorkId::new().0.to_string();
    value["work_id"] = serde_json::Value::String(other_work_id);
    let mismatched_bytes = serde_json_canonicalizer::to_vec(&value).unwrap();
    let mismatched_hash = ObjectId::from_canonical_bytes(&mismatched_bytes)
        .as_str()
        .to_owned();
    store
        .connection
        .execute_batch("PRAGMA foreign_keys = OFF;")
        .unwrap();
    store
        .connection
        .execute(
            "UPDATE objects SET object_id = ?1, canonical_json = ?2 WHERE object_id = ?3",
            params![mismatched_hash, mismatched_bytes, upper_hash],
        )
        .unwrap();
    store
        .connection
        .execute(
            "UPDATE work_observations SET observation_id = ?1 WHERE observation_id = ?2",
            params![mismatched_hash, upper_hash],
        )
        .unwrap();
    store
        .connection
        .execute(
            "UPDATE work_feed_entries SET object_id = ?1 WHERE object_id = ?2",
            params![mismatched_hash, upper_hash],
        )
        .unwrap();
    store
        .connection
        .execute_batch("PRAGMA foreign_keys = ON;")
        .unwrap();

    let skipped = store
        .stranded_work_children(
            &ProjectId("stranded-cost".into()),
            &SessionId("observer-0".into()),
        )
        .unwrap();
    assert_eq!(skipped.items.len(), 0);
    assert_eq!(skipped.omitted, 0);

    let report = store.verify_all().unwrap();
    assert!(!report.is_healthy());
    assert!(
        report
            .invalid_work_records
            .iter()
            .any(|entry| entry.contains(&mismatched_hash)),
        "doctor must report the mismatched observation anchor: {:?}",
        report.invalid_work_records
    );
}

#[test]
fn stranded_end_to_end_matches_sole_run_work_evidence_and_restored_evidence_anchors() {
    let mut store = SqliteStore::open_in_memory().unwrap();
    completed(&mut store, "end-to-end-families", true);
    let (parent_id_str, run_id_str): (String, String) = store
        .connection
        .query_row(
            "SELECT wi.work_id, wr.run_id
             FROM work_items wi
             JOIN work_runs wr ON wr.work_id = wi.work_id
             WHERE wi.lifecycle = 'completed'
             LIMIT 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    let parent_id = parse_work_id(&parent_id_str).unwrap();
    let run_id = crate::WorkRunId(uuid::Uuid::parse_str(&run_id_str).unwrap());
    let claim_id_str: String = store
        .connection
        .query_row(
            "SELECT claim_id FROM work_claims WHERE run_id = ?1 LIMIT 1",
            [&run_id_str],
            |row| row.get(0),
        )
        .unwrap();
    let claim_id = crate::WorkClaimId(uuid::Uuid::parse_str(&claim_id_str).unwrap());

    // 1. End-to-end hit via the `run` family (ordinary `work_evidence` ELSE branch)
    // for a session that has no `work_event` on the parent.
    let mut run_actor = actor("run-only");
    run_actor.session_id = Some(SessionId("run-only".into()));
    let run_evidence = crate::WorkEvidence {
        schema_version: crate::storage::SCHEMA_VERSION,
        work_id: parent_id,
        run_id,
        claim_id,
        claim_fence: 1,
        summary: "run-only evidence".into(),
        refs: vec![],
        gate: None,
        actor: run_actor,
        created_at: at(3),
    };
    let run_object = crate::CanonicalObject::freeze(&run_evidence).unwrap();
    store
        .connection
        .execute(
            "INSERT INTO objects (object_id, object_kind, canonical_json)
             VALUES (?1, 'work_evidence', ?2)",
            params![run_object.key().as_str(), run_object.bytes()],
        )
        .unwrap();
    store
        .connection
        .execute(
            "INSERT INTO work_run_evidence (evidence_id, work_id, run_id, evidence_kind)
             VALUES (?1, ?2, ?3, 'generic')",
            params![run_object.key().as_str(), parent_id_str, run_id_str],
        )
        .unwrap();

    let run_page = store
        .stranded_work_children(
            &ProjectId("stranded-cost".into()),
            &SessionId("run-only".into()),
        )
        .unwrap();
    assert_eq!(run_page.items.len(), 1);

    // 2. End-to-end hit via the `restored` family (`work_restored_evidence`)
    // for a session that has no event or run evidence on the parent.
    let restored_record_id = "9".repeat(64);
    store
        .connection
        .execute(
            "INSERT INTO objects (object_id, object_kind, canonical_json)
             VALUES (?1, 'work_restored_record', ?2)",
            params![restored_record_id, b"{}".as_slice()],
        )
        .unwrap();
    store
        .connection
        .execute(
            "INSERT INTO work_restored_records (work_id, generation_index, record_id)
             VALUES (?1, 0, ?2)",
            params![parent_id_str, restored_record_id],
        )
        .unwrap();
    let mut restored_actor = actor("restored-only");
    restored_actor.session_id = Some(SessionId("restored-only".into()));
    let restored_evidence = crate::RestoredWorkEvidence {
        schema_version: crate::storage::SCHEMA_VERSION,
        work_id: parent_id,
        restored_record: ObjectId::from_stored(restored_record_id.clone()).unwrap(),
        sequence: 1,
        summary: "restored-only evidence".into(),
        refs: vec![],
        gate: None,
        actor: restored_actor,
        created_at: at(4),
    };
    let restored_object = crate::CanonicalObject::freeze(&restored_evidence).unwrap();
    store
        .connection
        .execute(
            "INSERT INTO objects (object_id, object_kind, canonical_json)
             VALUES (?1, 'work_restored_evidence', ?2)",
            params![restored_object.key().as_str(), restored_object.bytes()],
        )
        .unwrap();
    store
        .connection
        .execute(
            "INSERT INTO work_restored_evidence (evidence_id, work_id, record_id, sequence, gate_name, created_at_ms)
             VALUES (?1, ?2, ?3, 1, NULL, ?4)",
            params![
                restored_object.key().as_str(),
                parent_id_str,
                restored_record_id,
                at(4).timestamp_millis()
            ],
        )
        .unwrap();

    let restored_page = store
        .stranded_work_children(
            &ProjectId("stranded-cost".into()),
            &SessionId("restored-only".into()),
        )
        .unwrap();
    assert_eq!(restored_page.items.len(), 1);
}
