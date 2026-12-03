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
        (
            0,
            "SEARCH entry USING INDEX sqlite_autoindex_work_feed_entries_2",
        ),
        (1, "SEARCH note USING COVERING INDEX work_run_evidence_work"),
        (
            2,
            "SEARCH note USING INDEX sqlite_autoindex_work_restored_evidence_1",
        ),
        (
            3,
            "SEARCH note USING INDEX sqlite_autoindex_work_observations_1",
        ),
    ] {
        let (family, sql) = ANCHOR_FAMILIES[index];
        let plan = store
            .connection
            .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
            .unwrap()
            .query_map(params!["w", "p", "s"], |row| row.get::<_, String>(3))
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

    // Drop the rebuildable index and verify read-only admission refuses until
    // repair rebuilds it, even when unrelated malformed JSON objects exist for
    // kinds covered by objects_work_actor_session.
    let connection = Connection::open(&database).unwrap();
    connection
        .execute_batch("DROP INDEX objects_work_actor_session")
        .unwrap();
    connection.close().unwrap();

    assert!(SqliteStore::open_existing_read_only(&database).is_err());

    let connection = Connection::open(&database).unwrap();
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
    let parent_id: String = store
        .connection
        .query_row(
            "SELECT work_id FROM work_items WHERE lifecycle = 'completed'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let run_id: String = store
        .connection
        .query_row(
            "SELECT run_id FROM work_runs WHERE work_id = ?1 LIMIT 1",
            [&parent_id],
            |row| row.get(0),
        )
        .unwrap();

    for (fill, kind, session, payload) in [
        (
            'a',
            "verification_evidence",
            "verifier-session",
            serde_json::json!({
                "binding": { "work_id": parent_id },
                "actor": { "session_id": "verifier-session" }
            }),
        ),
        (
            'b',
            "environment_evidence",
            "env-session",
            serde_json::json!({
                "binding": { "work_id": parent_id },
                "actor": { "session_id": "env-session" }
            }),
        ),
        (
            'c',
            "imported_evidence_consumption",
            "import-session",
            serde_json::json!({
                "request": { "binding": { "work_id": parent_id } },
                "actor": { "session_id": "import-session" }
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
                params![id, parent_id, run_id],
            )
            .unwrap();
        let matched: (String, String) = store
            .connection
            .query_row(
                RUN_ANCHOR,
                params![parent_id, "stranded-cost", session],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(matched, (id, kind.to_owned()));
    }
}
