use super::*;
use crate::storage::test_support::*;
use crate::*;

use crate::{
    DevelopmentNoopRedactor,
    domain::{
        ActorContext, AssuranceLevel, ForgetProjectMemoryRequest, NoteVisibility, ProjectId,
        ProjectMemoryRetiringTargetChange, ProvenanceLink, RememberProjectMemoryRequest,
    },
};
use chrono::{TimeZone, Utc};
use rusqlite::trace::{TraceEvent, TraceEventCodes};
use std::cell::RefCell;

thread_local! {
    static OBJECT_SQL: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

fn trace_objects_sql(event: &TraceEvent<'_>) {
    let TraceEvent::Stmt(_, sql) = event else {
        return;
    };
    if !sql.starts_with("-- ") && sql.contains("objects") {
        OBJECT_SQL.with(|statements| statements.borrow_mut().push((*sql).to_owned()));
    }
}

fn capture_objects_sql<T>(connection: &Connection, run: impl FnOnce() -> T) -> (T, Vec<String>) {
    OBJECT_SQL.with(|statements| statements.borrow_mut().clear());
    connection.trace_v2(
        TraceEventCodes::SQLITE_TRACE_STMT,
        Some(|event| trace_objects_sql(&event)),
    );
    let outcome = run();
    connection.trace_v2(TraceEventCodes::empty(), None);
    let statements = OBJECT_SQL.with(|statements| std::mem::take(&mut *statements.borrow_mut()));
    (outcome, statements)
}

#[test]
fn task_cursor_arithmetic_refuses_overflow() {
    let mut store = SqliteStore::open_in_memory().expect("store");
    let binding = historical_default_task(&mut store);
    let (object_kind, object_id) = store
        .connection
        .query_row(
            "SELECT object_kind, object_id FROM objects ORDER BY object_id LIMIT 1",
            [],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .expect("existing canonical object");
    store
        .connection
        .execute(
            "DELETE FROM control_changes WHERE task_id = ?1",
            [binding.task_id.0.to_string()],
        )
        .expect("clear task feed fixture");
    store
        .connection
        .execute(
            "INSERT INTO control_changes (task_id, task_cursor, object_kind, object_id)
             VALUES (?1, ?2, ?3, ?4)",
            params![
                binding.task_id.0.to_string(),
                i64::MAX,
                object_kind,
                object_id
            ],
        )
        .expect("install maximum cursor");
    assert!(matches!(
        store.append_task_object(
            binding.task_id,
            "cursor_overflow_event",
            &Example {
                title: "overflow".into(),
                body: "must refuse".into(),
            },
        ),
        Err(StoreError::InvalidTaskProjection(reason))
            if reason.contains("cursor overflowed")
    ));
}

#[test]
fn append_mints_a_record_per_call_and_round_trips_content() {
    let mut store = SqliteStore::open_in_memory().unwrap();
    let value = Example {
        title: "Decision".into(),
        body: "Freeze reports before publishing.".into(),
    };

    let first = store.append("memory_version", &value).unwrap();
    let second = store.append("memory_version", &value).unwrap();
    let loaded: Example = store.get(first.key()).unwrap().unwrap();

    assert_ne!(first.key(), second.key());
    assert_eq!(first.bytes(), second.bytes());
    assert_eq!(loaded, value);
    assert_eq!(
        store.verify_all().unwrap(),
        IntegrityReport {
            snapshot: crate::storage::IntegritySnapshot {
                object_count: 5,
                project_feed_heads: Vec::new(),
            },
            checked_objects: 5,
            invalid_objects: Vec::new(),
            checked_graph_snapshot_audits: 0,
            invalid_graph_snapshot_audits: Vec::new(),
            checked_control_records: 3,
            invalid_control_records: Vec::new(),
            // Includes the producing-origin head projection consistency check.
            checked_work_records: 3,
            invalid_work_records: Vec::new(),
        }
    );
}

#[test]
fn a_stored_id_keeps_its_kind_and_bytes() {
    let mut store = SqliteStore::open_in_memory().unwrap();
    let value = Example {
        title: "Decision".into(),
        body: "Task memory is shared by default.".into(),
    };

    let stored = store.append("memory_version", &value).unwrap();
    SqliteStore::insert_object(&store.connection, "memory_version", &stored)
        .expect("the same record under its own id is a replay");
    assert!(matches!(
        SqliteStore::insert_object(&store.connection, "report", &stored),
        Err(StoreError::ObjectKindMismatch { .. })
    ));
    let other = CanonicalObject::identified(
        stored.key(),
        &Example {
            title: "Decision".into(),
            body: "Different content under a taken id.".into(),
        },
    )
    .unwrap();
    assert!(matches!(
        SqliteStore::insert_object(&store.connection, "memory_version", &other),
        Err(StoreError::ImmutableCollision(_))
    ));
}

#[test]
fn control_changes_are_ordered() {
    let mut store = SqliteStore::open_in_memory().unwrap();
    let task_id = TaskId::new();
    let first = Example {
        title: "Decision".into(),
        body: "Task memory is shared by default.".into(),
    };
    let second = Example {
        title: "Evidence".into(),
        body: "A peer confirmed the decision.".into(),
    };

    let (first_object, first_cursor) = store
        .append_task_object(task_id, "memory_version", &first)
        .unwrap();
    let (second_object, second_cursor) = store
        .append_task_object(task_id, "memory_version", &second)
        .unwrap();

    assert!(second_cursor > first_cursor);
    assert_eq!(
        store
            .control_changes_since(task_id, first_cursor, 100)
            .unwrap(),
        vec![TaskChange {
            cursor: second_cursor,
            task_id,
            object_kind: "memory_version".into(),
            object_id: second_object.key().clone(),
        }]
    );
    assert_ne!(first_object.key(), second_object.key());
}

#[test]
fn task_local_cursors_stay_dense_across_interleaved_tasks() {
    let mut store = SqliteStore::open_in_memory().expect("store");
    let binding = historical_default_task(&mut store);
    let task_a = binding.task_id;
    let task_b = store
        .historical_task_scope(
            &ProjectId("project-a".into()),
            "dummy:CONTROL-HOST-2",
            "Interleave another task",
            &SessionId("other-session".into()),
        )
        .expect("second task")
        .task_id;
    store
        .insert_historical_memory_fixture(
            &note_request(
                task_b,
                "other-session",
                "Decision: task B advances independently.",
                "interleaved-b",
                NoteVisibility::Shared,
            ),
            &DevelopmentNoopRedactor,
        )
        .expect("task B note");
    store
        .insert_historical_memory_fixture(
            &note_request(
                task_a,
                "control-session",
                "Decision: task A stays dense.",
                "interleaved-a",
                NoteVisibility::Shared,
            ),
            &DevelopmentNoopRedactor,
        )
        .expect("task A note");

    for task_id in [task_a, task_b] {
        let changes = store
            .control_changes_since(task_id, ChangeCursor(0), 100)
            .expect("task-local changes");
        assert!(!changes.is_empty(), "{changes:?}");
        assert!(changes.iter().enumerate().all(|(offset, change)| {
            change.cursor.0 == i64::try_from(offset).expect("small test offset") + 1
        }));
    }
}

// The task's change index is an audit trail no grant delivers, so a backlog
// of any length leaves an ordinary turn free to go at once.
#[test]
fn an_oversized_task_event_is_refused() {
    let mut store = SqliteStore::open_in_memory().expect("store");
    let binding = historical_default_task(&mut store);
    let oversized = store.append_task_object(
        binding.task_id,
        "oversized_test_event",
        &Example {
            title: "oversized".into(),
            body: "x".repeat(MAX_TASK_CHANGE_OBJECT_BYTES + 1),
        },
    );
    assert!(matches!(
        oversized,
        Err(StoreError::InvalidTaskProjection(_))
    ));
}

#[test]
fn fresh_insert_object_executes_one_objects_statement_without_lookup() {
    let mut store = SqliteStore::open_in_memory().expect("store");
    let fresh = CanonicalObject::mint(&Example {
        title: "Fresh".into(),
        body: "Insert without preliminary lookup.".into(),
    })
    .expect("mint canonical object");

    let (result, statements) = capture_objects_sql(&store.connection, || {
        SqliteStore::insert_object(&store.connection, "memory_version", &fresh)
    });
    result.expect("fresh insert should succeed");
    assert_eq!(
        statements.len(),
        1,
        "fresh insert must execute a single SQL statement on objects, saw: {statements:?}"
    );
    assert!(
        statements[0].starts_with("INSERT INTO objects"),
        "expected INSERT without preliminary SELECT, saw: {statements:?}"
    );

    let (stored_kind, stored_bytes, created_at): (String, Vec<u8>, String) = store
        .connection
        .query_row(
            "SELECT object_kind, canonical_json, created_at FROM objects WHERE object_id = ?1",
            [fresh.key().as_str()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("stored object row");
    assert_eq!(stored_kind, "memory_version");
    assert_eq!(stored_bytes, fresh.bytes());

    let (replay_result, replay_statements) = capture_objects_sql(&store.connection, || {
        SqliteStore::insert_object(&store.connection, "memory_version", &fresh)
    });
    replay_result.expect("identical replay should succeed");
    assert_eq!(
        replay_statements.len(),
        2,
        "replay should fall back to lookup only after INSERT conflict, saw: {replay_statements:?}"
    );
    assert!(replay_statements[0].starts_with("INSERT INTO objects"));
    assert!(replay_statements[1].starts_with("SELECT object_kind, canonical_json FROM objects"));

    let (after_kind, after_bytes, after_created_at): (String, Vec<u8>, String) = store
        .connection
        .query_row(
            "SELECT object_kind, canonical_json, created_at FROM objects WHERE object_id = ?1",
            [fresh.key().as_str()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("stored object row after replay");
    assert_eq!(
        (after_kind, after_bytes, after_created_at),
        (stored_kind, stored_bytes, created_at)
    );

    // An identical replay inside an explicit transaction keeps prior writes intact.
    let second = CanonicalObject::mint(&Example {
        title: "Prior".into(),
        body: "Written before replay in the same transaction.".into(),
    })
    .expect("mint second object");
    let transaction = store.connection.transaction().expect("transaction");
    SqliteStore::insert_object(&transaction, "memory_version", &second)
        .expect("fresh insert inside transaction");
    SqliteStore::insert_object(&transaction, "memory_version", &fresh)
        .expect("identical replay inside transaction");
    transaction
        .commit()
        .expect("transaction should commit cleanly after replay conflict");
    let loaded: Example = store.get(second.key()).expect("get second").expect("row");
    assert_eq!(loaded.title, "Prior");
}

#[test]
fn insert_object_preserves_conflict_precedence_and_propagates_unrelated_errors() {
    let mut store = SqliteStore::open_in_memory().expect("store");
    let original = store
        .append(
            "memory_version",
            &Example {
                title: "Original".into(),
                body: "Canonical bytes.".into(),
            },
        )
        .expect("append original");

    assert!(matches!(
        SqliteStore::insert_object(&store.connection, "report", &original),
        Err(StoreError::ObjectKindMismatch {
            hash,
            stored,
            requested,
        }) if hash == *original.key() && stored == "memory_version" && requested == "report"
    ));

    let different_bytes = CanonicalObject::identified(
        original.key(),
        &Example {
            title: "Original".into(),
            body: "Conflicting bytes under the same id.".into(),
        },
    )
    .expect("identified collision");
    assert!(matches!(
        SqliteStore::insert_object(&store.connection, "memory_version", &different_bytes),
        Err(StoreError::ImmutableCollision(id)) if id == *original.key()
    ));
    // Different-byte collision takes precedence over kind mismatch.
    assert!(matches!(
        SqliteStore::insert_object(&store.connection, "report", &different_bytes),
        Err(StoreError::ImmutableCollision(id)) if id == *original.key()
    ));

    // Unrelated trigger constraint propagates directly without a fallback lookup.
    store
        .connection
        .execute_batch(
            "CREATE TEMP TRIGGER block_test_kind BEFORE INSERT ON objects
             WHEN NEW.object_kind = 'blocked_kind'
             BEGIN
                 SELECT RAISE(ABORT, 'blocked by test trigger');
             END;",
        )
        .expect("install temp trigger");
    let blocked = CanonicalObject::mint(&Example {
        title: "Blocked".into(),
        body: "Trigger failure must propagate.".into(),
    })
    .expect("mint blocked");
    let (trigger_err, trigger_sql) = capture_objects_sql(&store.connection, || {
        SqliteStore::insert_object(&store.connection, "blocked_kind", &blocked)
    });
    assert!(matches!(
        trigger_err,
        Err(StoreError::Sqlite(rusqlite::Error::SqliteFailure(failure, _)))
            if failure.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_TRIGGER
    ));
    assert_eq!(trigger_sql.len(), 1, "saw: {trigger_sql:?}");

    // Storage errors (such as query_only / SQLITE_READONLY) propagate directly.
    store
        .connection
        .pragma_update(None, "query_only", true)
        .expect("enable query_only");
    let readonly_obj = CanonicalObject::mint(&Example {
        title: "ReadOnly".into(),
        body: "Read-only storage error must propagate.".into(),
    })
    .expect("mint readonly");
    let (readonly_err, readonly_sql) = capture_objects_sql(&store.connection, || {
        SqliteStore::insert_object(&store.connection, "memory_version", &readonly_obj)
    });
    assert!(matches!(
        readonly_err,
        Err(StoreError::Sqlite(rusqlite::Error::SqliteFailure(failure, _)))
            if failure.code == rusqlite::ErrorCode::ReadOnly
    ));
    assert_eq!(readonly_sql.len(), 1, "saw: {readonly_sql:?}");
}

#[test]
fn insert_project_memory_version_object_preserves_uniqueness_and_replay_precedence() {
    let mut store = SqliteStore::open_in_memory().expect("store");
    let project_id = ProjectId("project-insert-object-uniqueness".into());
    let key = "unique-root-key";
    let actor = ActorContext {
        actor_id: "insert-object-agent".into(),
        actor_kind: "agent".into(),
        assurance: AssuranceLevel::Asserted,
        run_id: None,
        session_id: Some(SessionId("insert-object-session".into())),
        source_tool: Some("remember".into()),
        source_skill: None,
        provenance_chain: Vec::<ProvenanceLink>::new(),
        reason: "test project-memory uniqueness with insert_object".into(),
    };
    let _created = store
        .remember_project_memory(
            &RememberProjectMemoryRequest {
                revise: false,
                expected_revision: None,
                retiring_target: ProjectMemoryRetiringTargetChange::Keep,
                project_id: project_id.clone(),
                session_id: SessionId("insert-object-session".into()),
                key: Some(key.into()),
                body: "First root memory body.".into(),
                actor: actor.clone(),
                created_at: Utc.timestamp_millis_opt(1_700_000_000_000).unwrap(),
            },
            &DevelopmentNoopRedactor,
        )
        .expect("create initial project memory");

    let (stored_root_id, stored_root_bytes): (String, Vec<u8>) = store
        .connection
        .query_row(
            "SELECT object_id, canonical_json FROM objects
             WHERE object_kind = 'memory_version'
               AND json_extract(canonical_json, '$.project_key') = ?1",
            [key],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("stored root memory bytes");
    let stored_root_id = ObjectId::from_stored(stored_root_id).expect("root object id");
    let stored_root = CanonicalObject::stored(&stored_root_id, stored_root_bytes.clone())
        .expect("canonical stored root");

    // Replaying the exact same root object succeeds rather than triggering ProjectMemoryExists.
    SqliteStore::insert_project_memory_version_object(
        &store.connection,
        &stored_root,
        &project_id,
        key,
    )
    .expect("identical project-memory root replay should succeed");

    // Same-byte kind mismatch still beats uniqueness conflicts.
    assert!(matches!(
        SqliteStore::insert_object(&store.connection, "report", &stored_root),
        Err(StoreError::ObjectKindMismatch { .. })
    ));

    // Different bytes with the same object_id AND same root unique key keep ImmutableCollision precedence.
    let mut conflicting_json: serde_json::Value =
        serde_json::from_slice(&stored_root_bytes).expect("decode root json");
    conflicting_json["body"] = serde_json::Value::String("Mutated body under same id.".into());
    let same_id_conflict = CanonicalObject::identified(&stored_root_id, &conflicting_json)
        .expect("build same-id root conflict");
    assert!(matches!(
        SqliteStore::insert_project_memory_version_object(
            &store.connection,
            &same_id_conflict,
            &project_id,
            key,
        ),
        Err(StoreError::ImmutableCollision(id)) if id == stored_root_id
    ));

    // A distinct object_id targeting the same active root key still propagates SQLITE_CONSTRAINT_UNIQUE
    // to insert_project_memory_version_object -> ProjectMemoryExists.
    let distinct_id_conflict =
        CanonicalObject::mint(&conflicting_json).expect("mint distinct-id root conflict");
    assert!(matches!(
        SqliteStore::insert_project_memory_version_object(
            &store.connection,
            &distinct_id_conflict,
            &project_id,
            key,
        ),
        Err(StoreError::ProjectMemoryExists(existing_key)) if existing_key == key
    ));

    // After forgetting the memory, a distinct object_id targeting the retired root key still returns ProjectMemoryRetired.
    store
        .forget_project_memory(
            &ForgetProjectMemoryRequest {
                project_id: project_id.clone(),
                session_id: SessionId("insert-object-session".into()),
                key: key.into(),
                actor,
                created_at: Utc.timestamp_millis_opt(1_700_000_005_000).unwrap(),
            },
            &DevelopmentNoopRedactor,
        )
        .expect("forget project memory");
    assert!(matches!(
        SqliteStore::insert_project_memory_version_object(
            &store.connection,
            &distinct_id_conflict,
            &project_id,
            key,
        ),
        Err(StoreError::ProjectMemoryRetired(retired_key)) if retired_key == key
    ));
}

#[test]
fn typed_and_raw_object_loads_decode_once_and_preserve_kind_and_json_errors() {
    let store = SqliteStore::open_in_memory().expect("open store");
    let payload = serde_json::json!({ "kind": "sample", "value": 42 });
    let object = CanonicalObject::mint(&payload).expect("mint object");
    SqliteStore::insert_object(&store.connection, "report", &object).expect("insert report");

    // Byte-only lookup performs zero JSON decodes/parses and still enforces object_kind.
    crate::canonical::reset_canonical_decode_count();
    crate::canonical::reset_canonical_parse_count();
    let raw = SqliteStore::get_object_bytes_on(&store.connection, object.key(), "report")
        .expect("raw lookup")
        .expect("present");
    assert_eq!(crate::canonical::canonical_decode_count(), 0);
    assert_eq!(crate::canonical::canonical_parse_count(), 0);
    assert_eq!(raw, object.bytes());
    assert!(matches!(
        SqliteStore::get_object_bytes_on(&store.connection, object.key(), "memory_version"),
        Err(StoreError::ObjectKindMismatch { .. })
    ));

    // Typed loads decode directly in one pass without an IgnoredAny pre-parse.
    crate::canonical::reset_canonical_decode_count();
    crate::canonical::reset_canonical_parse_count();
    let typed = SqliteStore::get_typed_object_on::<serde_json::Value>(
        &store.connection,
        object.key(),
        "report",
    )
    .expect("typed lookup")
    .expect("present");
    assert_eq!(crate::canonical::canonical_decode_count(), 1);
    assert_eq!(crate::canonical::canonical_parse_count(), 1);
    assert_eq!(typed, payload);

    crate::canonical::reset_canonical_decode_count();
    crate::canonical::reset_canonical_parse_count();
    let direct = store
        .get::<serde_json::Value>(object.key())
        .expect("direct get")
        .expect("present");
    assert_eq!(crate::canonical::canonical_decode_count(), 1);
    assert_eq!(crate::canonical::canonical_parse_count(), 1);
    assert_eq!(direct, payload);

    // Invalid JSON bytes still fail typed decoding cleanly.
    let broken_id = ObjectId::mint();
    store
        .connection
        .execute(
            "INSERT INTO objects (object_id, object_kind, canonical_json)
             VALUES (?1, 'report', CAST('not json' AS BLOB))",
            [broken_id.as_str()],
        )
        .expect("insert malformed object");
    assert!(matches!(
        SqliteStore::get_typed_object_on::<serde_json::Value>(
            &store.connection,
            &broken_id,
            "report"
        ),
        Err(StoreError::Json(_))
    ));
    assert!(matches!(
        store.get::<serde_json::Value>(&broken_id),
        Err(StoreError::Json(_))
    ));
}
