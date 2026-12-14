use super::super::test_support::*;
use super::super::*;

#[test]
fn fts_integrity_failure_label_bounds_and_sanitizes_sqlite_detail() {
    let diagnostic = format!("malformed\n\u{1b}[31m\u{e9}{}", "x".repeat(300));
    let label =
        crate::storage::fts_verification::bounded_finding("work_catalog:fts_index", &diagnostic);
    let detail = label
        .strip_prefix("work_catalog:fts_index:")
        .expect("catalog integrity family");
    assert_eq!(detail.chars().count(), 160);
    assert!(detail.starts_with("malformed  [31m "));
    assert!(detail.is_ascii());
    assert!(!detail.chars().any(char::is_control));
    assert_eq!(
        crate::storage::fts_verification::bounded_finding("work_catalog:fts_index", "\r\n"),
        "work_catalog:fts_index:unknown"
    );
}

#[test]
fn doctor_detects_corrupt_work_item_while_scoped_mutation_on_healthy_item_succeeds() {
    let mut store = SqliteStore::open_in_memory().expect("store");
    let healthy = store
        .create_work(
            &root_request("project-scoped-integrity", "healthy", 0),
            &DevelopmentNoopRedactor,
        )
        .expect("healthy root");
    let unrelated = store
        .create_work(
            &root_request("project-scoped-integrity", "unrelated", 1),
            &DevelopmentNoopRedactor,
        )
        .expect("unrelated root");
    assert!(store.verify_all().expect("healthy baseline").is_healthy());
    store
        .connection
        .execute(
            "UPDATE work_items
             SET item_json = CAST(json_set(item_json, '$.title', 'corrupt unrelated') AS BLOB)
             WHERE work_id = ?1",
            [unrelated.work_id.0.to_string()],
        )
        .expect("corrupt unrelated projection");

    let revised = store
        .revise_work(
            &ReviseWorkRequest {
                work_id: healthy.work_id,
                expected_revision: healthy.revision,
                patch: WorkRevisionPatch {
                    title: Some("healthy revision".into()),
                    ..WorkRevisionPatch::default()
                },
                authority: delegated(&healthy.project_id.0, "planner"),
                actor: actor("planner"),
                idempotency_key: "healthy-revision".into(),
                updated_at: at(2),
            },
            &DevelopmentNoopRedactor,
        )
        .expect("healthy scoped mutation");
    assert_eq!(revised.title, "healthy revision");
    let observed = store.verify_all().expect("doctor").invalid_work_records;
    assert!(
        observed
            .iter()
            .any(|record| record.contains(&unrelated.work_id.0.to_string())),
        "doctor must flag corrupt unrelated work item: {observed:?}"
    );
}

#[test]
fn doctor_detects_stale_self_consistent_work_item_projection() {
    let mut store = SqliteStore::open_in_memory().expect("store");
    let original = store
        .create_work(
            &root_request("project-stale-projection", "root", 0),
            &DevelopmentNoopRedactor,
        )
        .expect("root");
    let revised = store
        .revise_work(
            &ReviseWorkRequest {
                work_id: original.work_id,
                expected_revision: original.revision,
                patch: WorkRevisionPatch {
                    title: Some("canonical revision two".into()),
                    ..WorkRevisionPatch::default()
                },
                authority: delegated("project-stale-projection", "planner"),
                actor: actor("planner"),
                idempotency_key: "revision-two".into(),
                updated_at: at(1),
            },
            &DevelopmentNoopRedactor,
        )
        .expect("revision two");
    assert_eq!(revised.revision, original.revision + 1);
    assert!(store.verify_all().expect("healthy baseline").is_healthy());

    store
        .connection
        .execute(
            "UPDATE work_items SET revision = ?2, updated_at_ms = ?3, item_json = ?4
             WHERE work_id = ?1",
            params![
                original.work_id.0.to_string(),
                original.revision,
                original.updated_at.timestamp_millis(),
                serde_json::to_vec(&original).expect("original projection")
            ],
        )
        .expect("restore stale but internally consistent projection");

    let report = store.verify_all().expect("stale projection report");
    assert!(!report.is_healthy());
    assert!(
        report
            .invalid_work_records
            .iter()
            .any(|record| record.starts_with("work_item:")),
        "doctor must detect stale self-consistent work_items projection: {:?}",
        report.invalid_work_records
    );
}

#[test]
fn doctor_detects_omitted_prerequisite_projection_drift() {
    let mut store = SqliteStore::open_in_memory().expect("store");
    let root = store
        .create_work(
            &root_request("project-relation-fingerprint", "root", 0),
            &DevelopmentNoopRedactor,
        )
        .expect("root");
    let decomposition = store
        .decompose_work(
            &DecomposeWorkRequest {
                parent_id: root.work_id,
                expected_parent_revision: root.revision,
                children: vec![
                    child("first", ChildRequirement::Required, "First"),
                    child("second", ChildRequirement::Required, "Second"),
                ],
                prerequisites: vec![ChildWorkPrerequisite {
                    work_key: "second".into(),
                    prerequisite: WorkDependencyRef::Proposed("first".into()),
                }],
                authority: delegated(&root.project_id.0, "planner"),
                actor: actor("planner"),
                idempotency_key: "decompose-relation-fingerprint".into(),
                created_at: at(1),
            },
            &DevelopmentNoopRedactor,
        )
        .expect("decompose");
    let first = &decomposition.children[0];
    let second = &decomposition.children[1];
    assert!(store.verify_all().expect("healthy baseline").is_healthy());
    store
        .connection
        .execute(
            "DELETE FROM work_prerequisites
             WHERE work_id = ?1 AND prerequisite_id = ?2",
            params![second.work_id.0.to_string(), first.work_id.0.to_string()],
        )
        .expect("omit prerequisite projection");

    let report = store.verify_all().expect("relation report");
    assert!(!report.is_healthy());
    assert!(
        report
            .invalid_work_records
            .iter()
            .any(|record| record.contains("prerequisite") || record.starts_with("work_item:")),
        "doctor must flag omitted prerequisite row: {:?}",
        report.invalid_work_records
    );
}

#[test]
fn work_event_trigger_rejects_null_work_binding() {
    let mut store = SqliteStore::open_in_memory().expect("store");
    let root = store
        .create_work(
            &root_request("project-trigger", "root", 0),
            &DevelopmentNoopRedactor,
        )
        .expect("root");
    store
        .connection
        .execute(
            "INSERT INTO work_feed_heads (feed_kind, feed_id, position)
             VALUES ('project', 'trigger-probe', 0)",
            [],
        )
        .expect("trigger probe feed");
    let event_id = store
        .connection
        .query_row(
            "SELECT latest_event_id FROM work_items WHERE work_id = ?1",
            [root.work_id.0.to_string()],
            |row| row.get::<_, String>(0),
        )
        .expect("root latest event");
    assert!(
        store
            .connection
            .execute(
                "INSERT INTO work_feed_entries (
                     feed_kind, feed_id, position, object_kind, object_id, work_id
                 ) VALUES ('project', 'trigger-probe', 1, 'work_event', ?1, NULL)",
                [event_id],
            )
            .is_err(),
        "schema trigger must reject a work event without work_id"
    );
}
