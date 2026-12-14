use chrono::{TimeZone, Utc};
use rusqlite::Connection;

use super::*;
use crate::storage::{store_sidecars, test_database_shape_snapshot, test_support::*};
use crate::*;

use crate::DevelopmentNoopRedactor;

#[test]
fn diagnostics_only_policy_recovery_names_every_invalid_binding_without_mutation() {
    let directory = crate::test_support::temp_home().expect("temporary store directory");
    let database = directory.path().join("corrupt-policy.db");
    let now = Utc.timestamp_millis_opt(1_700_000_000_000).unwrap();
    let mut store = SqliteStore::open(&database).expect("initialize policy fixture");
    let initial = store.control_diagnostics().expect("initial policy");
    let changed = store
        .set_obligation_rule_set(
            &ObligationRuleSet {
                schema_version: OBLIGATION_RULE_SET_SCHEMA_VERSION,
                rules: Vec::new(),
            },
            &actor("recovery-test-admin"),
            "recovery-test-policy-update",
            Some(&initial.active_policy),
            now,
            &DevelopmentNoopRedactor,
        )
        .expect("activate second policy version");
    store
        .connection
        .execute(
            "UPDATE control_policy_versions SET policy_json = X'7B7D'",
            [],
        )
        .expect("corrupt both policy projections");
    drop(store);

    assert!(matches!(
        SqliteStore::open(&database),
        Err(StoreError::InvalidControlProjection(_))
    ));
    let before = Connection::open(&database).expect("inspect corrupt store");
    let before_shape = test_database_shape_snapshot(&before)
        .expect("capture corrupt store before recovery diagnostics");
    drop(before);
    let before_bytes = std::fs::read(&database).expect("capture corrupt database bytes");

    let report = SqliteStore::diagnose_control_policy_recovery(&database)
        .expect("read-only recovery diagnostics");
    assert!(!report.is_healthy());
    assert_eq!(report.checked_control_records, 3);
    for record in [
        "control_policy_state:active".to_owned(),
        format!("control_policy_version:{}", initial.active_policy),
        format!("control_policy_version:{}", changed.active_policy),
    ] {
        assert!(
            report
                .invalid_control_records
                .iter()
                .any(|finding| finding.record == record),
            "missing recovery finding for {record}"
        );
    }
    assert!(
        report
            .guidance
            .contains("did not select, rewrite, or activate")
    );

    let after = Connection::open(&database).expect("inspect diagnosed store");
    let after_shape = test_database_shape_snapshot(&after)
        .expect("capture corrupt store after recovery diagnostics");
    drop(after);
    let after_bytes = std::fs::read(&database).expect("capture diagnosed database bytes");
    assert_eq!(after_shape, before_shape);
    assert_eq!(after_bytes, before_bytes);
    assert!(matches!(
        SqliteStore::open(&database),
        Err(StoreError::InvalidControlProjection(_))
    ));
}

#[test]
fn diagnostics_only_policy_recovery_reports_missing_and_malformed_columns_without_mutation() {
    let directory = crate::test_support::temp_home().expect("temporary store directory");
    for (name, policy_epoch_definition, policy_epoch_projection, expected_detail) in [
        (
            "missing-column",
            None,
            None,
            "required column \"policy_epoch\" is missing",
        ),
        (
            "malformed-column",
            Some("policy_epoch TEXT NOT NULL"),
            Some("CAST(policy_epoch AS TEXT)"),
            "declared type \"TEXT\"; expected INTEGER",
        ),
    ] {
        let database = directory.path().join(format!("{name}.db"));
        drop(SqliteStore::open(&database).expect("initialize recovery fixture"));
        let fixture = Connection::open(&database).expect("open recovery fixture");
        fixture
            .execute_batch("PRAGMA foreign_keys = OFF; BEGIN IMMEDIATE;")
            .expect("begin schema corruption fixture");
        fixture
            .execute_batch("ALTER TABLE control_policy_state RENAME TO old_policy_state;")
            .expect("rename current policy state");
        let epoch_column =
            policy_epoch_definition.map_or_else(String::new, |definition| format!("{definition},"));
        fixture
            .execute_batch(&format!(
                "CREATE TABLE control_policy_state (
                     singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
                     schema_version INTEGER NOT NULL,
                     {epoch_column}
                     policy_id TEXT REFERENCES objects(object_id)
                 ) STRICT;"
            ))
            .expect("create malformed policy state");
        let (insert_columns, select_columns) = policy_epoch_projection.map_or_else(
            || {
                (
                    "singleton, schema_version, policy_id".to_owned(),
                    "singleton, schema_version, policy_id".to_owned(),
                )
            },
            |projection| {
                (
                    "singleton, schema_version, policy_epoch, policy_id".to_owned(),
                    format!("singleton, schema_version, {projection}, policy_id"),
                )
            },
        );
        fixture
            .execute_batch(&format!(
                "INSERT INTO control_policy_state ({insert_columns})
                 SELECT {select_columns} FROM old_policy_state;
                 DROP TABLE old_policy_state;
                 COMMIT;
                 PRAGMA foreign_keys = ON;
                 PRAGMA wal_checkpoint(TRUNCATE);"
            ))
            .expect("finish schema corruption fixture");
        drop(fixture);
        for sidecar in store_sidecars(&database) {
            let _ = std::fs::remove_file(sidecar);
        }

        let before = Connection::open(&database).expect("inspect malformed recovery store");
        let before_shape =
            test_database_shape_snapshot(&before).expect("capture malformed recovery shape");
        drop(before);
        let before_bytes = std::fs::read(&database).expect("capture malformed recovery bytes");

        let report = SqliteStore::diagnose_control_policy_recovery(&database)
            .expect("malformed schema returns typed recovery findings");
        assert!(report.invalid_control_records.iter().any(|finding| {
            finding.record == "control_policy_state:schema"
                && finding.detail.contains(expected_detail)
        }));

        let after = Connection::open(&database).expect("inspect diagnosed recovery store");
        let after_shape =
            test_database_shape_snapshot(&after).expect("capture diagnosed recovery shape");
        drop(after);
        assert_eq!(after_shape, before_shape);
        assert_eq!(
            std::fs::read(&database).expect("read diagnosed recovery bytes"),
            before_bytes
        );
    }
}

#[test]
fn missing_policy_rows_are_reported_as_integrity_records() {
    let version_store = SqliteStore::open_in_memory().expect("version fixture");
    let active = version_store
        .control_diagnostics()
        .expect("version diagnostics")
        .active_policy;
    version_store
        .connection
        .execute(
            "DELETE FROM control_policy_versions WHERE policy_id = ?1",
            [active.as_str()],
        )
        .expect("delete projected version row");
    let report = version_store
        .verify_all()
        .expect("scan missing version row");
    assert!(
        report
            .invalid_control_records
            .contains(&"control_policy_state:active".into())
    );

    let object_store = SqliteStore::open_in_memory().expect("object fixture");
    let active = object_store
        .control_diagnostics()
        .expect("object diagnostics")
        .active_policy;
    object_store
        .connection
        .execute_batch("PRAGMA foreign_keys = OFF;")
        .expect("disable fixture foreign keys");
    object_store
        .connection
        .execute(
            "DELETE FROM objects WHERE object_id = ?1",
            [active.as_str()],
        )
        .expect("delete canonical policy object");
    let report = object_store.verify_all().expect("scan missing object row");
    assert!(
        report
            .invalid_control_records
            .contains(&"control_policy_state:active".into())
    );
    assert!(
        report
            .invalid_control_records
            .contains(&format!("control_policy_version:{active}"))
    );
}

#[test]
fn verify_all_applies_maintenance_cache_and_restores_connection_pragmas() {
    use rusqlite::trace::{TraceEvent, TraceEventCodes};
    use std::cell::RefCell;

    thread_local! {
        static TRACE_SQL: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    }

    let directory = crate::test_support::temp_home().expect("temporary store directory");
    let database = directory.path().join("maintenance-cache.db");
    let store = SqliteStore::open(&database).expect("open file-backed store");

    let initial_cache: i64 = store
        .connection
        .pragma_query_value(None, "cache_size", |row| row.get(0))
        .expect("read initial cache_size");
    let initial_mmap: i64 = store
        .connection
        .pragma_query_value(None, "mmap_size", |row| row.get(0))
        .expect("read initial mmap_size");

    TRACE_SQL.with(|sql| sql.borrow_mut().clear());
    store.connection.trace_v2(
        TraceEventCodes::SQLITE_TRACE_STMT,
        Some(|event| {
            if let TraceEvent::Stmt(_, sql) = event {
                TRACE_SQL.with(|statements| statements.borrow_mut().push(sql.to_owned()));
            }
        }),
    );
    let report = store
        .verify_all()
        .expect("verify_all with maintenance cache");
    store.connection.trace_v2(TraceEventCodes::empty(), None);
    assert!(report.is_healthy(), "expected healthy report: {report:?}");

    let traced = TRACE_SQL.with(RefCell::take);
    let expected_cache_stmt = format!("cache_size={DOCTOR_VERIFY_CACHE_SIZE_KIB}");
    assert!(
        traced.iter().any(|sql| sql.contains(&expected_cache_stmt)),
        "verify_all should raise SQLite cache_size during audit; traced={traced:?}"
    );
    assert!(
        !traced.iter().any(|sql| sql.contains("mmap_size")),
        "verify_all must not enable mmap_size so damaged-file I/O errors stay catchable; traced={traced:?}"
    );
    assert!(
        traced.first().is_some_and(|sql| sql.starts_with("BEGIN")),
        "maintenance pragmas must execute inside the read snapshot transaction"
    );

    let after_cache: i64 = store
        .connection
        .pragma_query_value(None, "cache_size", |row| row.get(0))
        .expect("read restored cache_size");
    let after_mmap: i64 = store
        .connection
        .pragma_query_value(None, "mmap_size", |row| row.get(0))
        .expect("read restored mmap_size");
    assert_eq!(after_cache, initial_cache);
    assert_eq!(after_mmap, initial_mmap);

    // A caller that already configured a larger cache must not be downgraded.
    let larger_cache_kib = DOCTOR_VERIFY_CACHE_SIZE_KIB * 2;
    store
        .connection
        .pragma_update(None, "cache_size", larger_cache_kib)
        .expect("set larger caller cache");
    let report = store
        .verify_all()
        .expect("verify_all with larger caller cache");
    assert!(report.is_healthy());
    let preserved_cache: i64 = store
        .connection
        .pragma_query_value(None, "cache_size", |row| row.get(0))
        .expect("read preserved cache_size");
    assert_eq!(preserved_cache, larger_cache_kib);
}

#[test]
fn source_changed_index_matches_sqlite_json_extract_edge_cases() {
    let store = SqliteStore::open_in_memory().expect("open in-memory store");
    let cases: &[(&str, &str, &str, &[u8], bool)] = &[
        (
            "exec-true",
            "execution_observation",
            "execution_observation",
            br#"{"source_changed":true}"#,
            true,
        ),
        (
            "exec-int-1",
            "execution_observation",
            "execution_observation",
            br#"{"source_changed":1}"#,
            true,
        ),
        (
            "exec-real-1",
            "execution_observation",
            "execution_observation",
            br#"{"source_changed":1.0}"#,
            true,
        ),
        (
            "exec-str-1",
            "execution_observation",
            "execution_observation",
            br#"{"source_changed":"1"}"#,
            false,
        ),
        (
            "exec-dup-false-first",
            "execution_observation",
            "execution_observation",
            br#"{"source_changed":false,"source_changed":true}"#,
            false,
        ),
        (
            "exec-dup-true-first",
            "execution_observation",
            "execution_observation",
            br#"{"source_changed":true,"source_changed":false}"#,
            true,
        ),
        (
            "exec-escaped-key",
            "execution_observation",
            "execution_observation",
            br#"{"source\u005fchanged":true}"#,
            true,
        ),
        (
            "exec-nul-truncated-key",
            "execution_observation",
            "execution_observation",
            br#"{"source_changed\u0000suffix":true,"source_changed":false}"#,
            true,
        ),
        (
            "unadmitted-nul-truncated-key",
            "unadmitted_execution_observation",
            "unadmitted_execution_observation",
            br#"{"accounting":{"kind\u0000suffix":"source_change","kind":"no_source_change"}}"#,
            true,
        ),
        (
            "exec-non-object-fallback",
            "execution_observation",
            "execution_observation",
            br"[1,2,3]",
            false,
        ),
        (
            "exec-kind-mismatch-fallback",
            "unadmitted_execution_observation",
            "execution_observation",
            br#"{"source_changed":true}"#,
            true,
        ),
        (
            "unadmitted-match",
            "unadmitted_execution_observation",
            "unadmitted_execution_observation",
            br#"{"accounting":{"kind":"source_change"}}"#,
            true,
        ),
        (
            "unadmitted-dup-accounting-null-first",
            "unadmitted_execution_observation",
            "unadmitted_execution_observation",
            br#"{"accounting":null,"accounting":{"kind":"source_change"}}"#,
            false,
        ),
        (
            "unadmitted-dup-kind-other-first",
            "unadmitted_execution_observation",
            "unadmitted_execution_observation",
            br#"{"accounting":{"kind":"no_source_change","kind":"source_change"}}"#,
            false,
        ),
        (
            "unadmitted-dup-kind-source-change-first",
            "unadmitted_execution_observation",
            "unadmitted_execution_observation",
            br#"{"accounting":{"kind":"source_change","kind":"no_source_change"}}"#,
            true,
        ),
        (
            "unadmitted-non-object-fallback",
            "unadmitted_execution_observation",
            "unadmitted_execution_observation",
            br"[]",
            false,
        ),
    ];

    let mut index = SourceChangedIndex::default();
    let sql_query = format!(
        "SELECT EXISTS(
             SELECT 1
             FROM (SELECT ?1 AS object_kind) entry
             JOIN objects object ON object.object_id = ?2
             WHERE {} AND {}
         )",
        crate::storage::work::SOURCE_RECORD_SQL,
        crate::storage::work::SOURCE_CHANGED_SQL
    );
    for (id, stored_kind, entry_kind, payload, expected) in cases {
        store
            .connection
            .execute(
                "INSERT INTO objects (object_id, object_kind, canonical_json, created_at)
                 VALUES (?1, ?2, ?3, '2026-11-30T00:00:00Z')",
                params![id, stored_kind, payload],
            )
            .expect("insert edge-case object");
        match *stored_kind {
            "execution_observation" => index.record_execution_observation(id, payload),
            "unadmitted_execution_observation" => index.record_unadmitted_observation(id, payload),
            _ => {}
        }
        let sql_result: bool = store
            .connection
            .query_row(&sql_query, params![entry_kind, id], |row| row.get(0))
            .expect("evaluate SQL predicate");
        let idx_result = index
            .matches_feed_entry(&store.connection, entry_kind, id)
            .expect("evaluate SourceChangedIndex");
        assert_eq!(sql_result, *expected, "SQL expectation mismatch for {id}");
        assert_eq!(
            idx_result, sql_result,
            "SourceChangedIndex diverged from SQL for {id}"
        );
    }
}

#[test]
fn source_changed_index_matches_sqlite_depth_limit_1000_vs_1001_errors_and_values() {
    let store = SqliteStore::open_in_memory().expect("open in-memory store");
    let sql_query = format!(
        "SELECT EXISTS(
             SELECT 1
             FROM (SELECT ?1 AS object_kind) entry
             JOIN objects object ON object.object_id = ?2
             WHERE {} AND {}
         )",
        crate::storage::work::SOURCE_RECORD_SQL,
        crate::storage::work::SOURCE_CHANGED_SQL
    );
    let mut index = SourceChangedIndex::default();

    // 999 nested arrays inside the outer object => depth 1,000 (accepted by SQLite JSON1).
    let depth_1000 = format!(
        "{{\"source_changed\":true,\"pad\":{}{}}}",
        "[".repeat(999),
        "]".repeat(999)
    );
    store
        .connection
        .execute(
            "INSERT INTO objects (object_id, object_kind, canonical_json, created_at)
             VALUES ('depth-1000', 'execution_observation', ?1, '2026-11-30T00:00:00Z')",
            params![depth_1000.as_bytes()],
        )
        .expect("insert depth-1000 object");
    index.record_execution_observation("depth-1000", depth_1000.as_bytes());
    let sql_1000: Result<bool, _> = store.connection.query_row(
        &sql_query,
        params!["execution_observation", "depth-1000"],
        |row| row.get(0),
    );
    let idx_1000 =
        index.matches_feed_entry(&store.connection, "execution_observation", "depth-1000");
    assert!(sql_1000.expect("SQL depth 1000"));
    assert!(idx_1000.expect("Index depth 1000"));

    // 1,000 nested arrays inside the outer object => depth 1,001 (rejected by SQLite JSON1).
    let depth_1001 = format!(
        "{{\"source_changed\":true,\"pad\":{}{}}}",
        "[".repeat(1_000),
        "]".repeat(1_000)
    );
    store
        .connection
        .execute(
            "INSERT INTO objects (object_id, object_kind, canonical_json, created_at)
             VALUES ('depth-1001', 'execution_observation', ?1, '2026-11-30T00:00:00Z')",
            params![depth_1001.as_bytes()],
        )
        .expect("insert depth-1001 object");
    index.record_execution_observation("depth-1001", depth_1001.as_bytes());
    let sql_1001: Result<bool, _> = store.connection.query_row(
        &sql_query,
        params!["execution_observation", "depth-1001"],
        |row| row.get(0),
    );
    let idx_1001 =
        index.matches_feed_entry(&store.connection, "execution_observation", "depth-1001");
    assert!(sql_1001.is_err(), "SQLite must reject depth 1001");
    assert!(
        idx_1001.is_err(),
        "SourceChangedIndex must fall back and reject depth 1001 identically to SQLite"
    );
}

#[test]
fn completion_reported_duplicate_key_and_json5_with_null_record_match_sql() {
    for (label, payload) in [
        (
            "dup-completion-event",
            br#"{"transition":{"kind":"completion_reported","record":null},"transition":{"kind":"created"}}"#
                .as_slice(),
        ),
        (
            "json5-hex-completion-event",
            br#"{"transition":{"kind":"\x63ompletion_reported","record":null}}"#.as_slice(),
        ),
    ] {
        let store = SqliteStore::open_in_memory().expect("open in-memory store");
        let valid_id = ObjectId::mint().to_string();
        store
            .connection
            .execute(
                "INSERT INTO objects (object_id, object_kind, canonical_json, created_at)
                 VALUES (?1, 'work_event', ?2, '2026-11-30T00:00:00Z')",
                params![valid_id, payload],
            )
            .expect("insert edge-case work_event");

        let all_res = store.verify_all();
        let sql_res = store.verify_work_projections();
        assert!(
            matches!(sql_res, Err(StoreError::Sqlite(_))),
            "SQL path must refuse NULL transition.record with Sqlite error for {label}: {sql_res:?}"
        );
        assert!(
            matches!(all_res, Err(StoreError::Sqlite(_))),
            "verify_all inventory must match SQLite refusal for {label}: {all_res:?}"
        );
        assert_eq!(
            format!("{all_res:?}"),
            format!("{sql_res:?}"),
            "verify_all inventory must return the exact same SQLite error for {label}"
        );
    }
}

#[test]
fn malformed_admission_and_nul_terminated_event_match_sql_errors_and_findings() {
    // Mixed admissions: lower object_id is valid JSON but schema-invalid `{}`;
    // higher object_id is malformed JSON. Base `ORDER BY json_extract(...)` evaluates
    // the later BLOB first and raises StoreError::Sqlite — inventory must match.
    let bad_admission = SqliteStore::open_in_memory().expect("open admission fixture");
    bad_admission
        .connection
        .execute(
            "INSERT INTO objects (object_id, object_kind, canonical_json, created_at)
             VALUES ('00000000000000000000000000000001', 'task_sync_evidence_admission', ?1, '2026-11-30T00:00:00Z')",
            params![b"{}".as_slice()],
        )
        .expect("insert lower schema-invalid admission");
    bad_admission
        .connection
        .execute(
            "INSERT INTO objects (object_id, object_kind, canonical_json, created_at)
             VALUES ('ffffffffffffffffffffffffffffffff', 'task_sync_evidence_admission', ?1, '2026-11-30T00:00:00Z')",
            params![br#"{"imported_objects":"#.as_slice()],
        )
        .expect("insert higher malformed admission");
    let all_res = bad_admission.verify_all();
    let sql_res = bad_admission.verify_work_projections();
    assert!(
        matches!(sql_res, Err(StoreError::Sqlite(_))),
        "base SQL path must raise SQLite malformed JSON error: {sql_res:?}"
    );
    assert!(
        matches!(all_res, Err(StoreError::Sqlite(_))),
        "inventory path must propagate the same SQLite error on mixed admissions: {all_res:?}"
    );
    assert_eq!(
        format!("{all_res:?}"),
        format!("{sql_res:?}"),
        "inventory path must return the exact same SQLite error on mixed admissions"
    );

    // Mixed object/array admissions: position 1 is a normal JSON object while
    // position 2 is a positional JSON array [project_id, pack_id, position, imported_objects]
    // that serde decodes into Admission, whereas SQLite extracts NULL for both
    // sort keys and sorts position 2 first (causing an admission-history gap).
    let mixed_array_admission = SqliteStore::open_in_memory().expect("open mixed array fixture");
    let adm1_id = ObjectId::mint().to_string();
    let adm2_id = ObjectId::mint().to_string();
    let pack1_id = ObjectId::mint().to_string();
    let pack2_id = ObjectId::mint().to_string();
    let adm1_json = format!(
        r#"{{"project_id":"demo","pack_id":"{pack1_id}","position":1,"imported_objects":[]}}"#
    );
    let adm2_array_json = format!(r#"["demo","{pack2_id}",2,[]]"#);
    mixed_array_admission
        .connection
        .execute(
            "INSERT INTO objects (object_id, object_kind, canonical_json, created_at)
             VALUES (?1, 'task_sync_evidence_admission', ?2, '2026-11-30T00:00:00Z')",
            params![adm1_id, adm1_json.as_bytes()],
        )
        .expect("insert object admission position 1");
    mixed_array_admission
        .connection
        .execute(
            "INSERT INTO objects (object_id, object_kind, canonical_json, created_at)
             VALUES (?1, 'task_sync_evidence_admission', ?2, '2026-11-30T00:00:00Z')",
            params![adm2_id, adm2_array_json.as_bytes()],
        )
        .expect("insert positional-array admission position 2");
    let mut mixed_all = mixed_array_admission
        .verify_all()
        .expect("verify_all on mixed object/array admissions")
        .invalid_work_records;
    let mut mixed_sql = mixed_array_admission
        .verify_work_projections()
        .expect("verify_work_projections on mixed object/array admissions")
        .1;
    mixed_all.sort();
    mixed_sql.sort();
    assert!(
        mixed_all
            .iter()
            .any(|finding| finding.contains("evidence admission history contains a gap")),
        "positional-array admission must trigger SQLite sort-key gap finding, got {mixed_all:?}"
    );
    assert_eq!(
        mixed_all, mixed_sql,
        "inventory path must match base SQLite ORDER BY on mixed object/array admissions"
    );

    // Tied (project_id, position) admissions inserted in reverse object_id order:
    // high-ID admission (inserted first) cites a missing pack, low-ID admission
    // (inserted second) cites a wrong-kind object. Inventory must fall back to
    // the base SQLite query so refusal ordering matches exactly.
    let tied_admission = SqliteStore::open_in_memory().expect("open tied admission fixture");
    let wrong_kind_pack_id = ObjectId::mint().to_string();
    let missing_pack_id = ObjectId::mint().to_string();
    tied_admission
        .connection
        .execute(
            "INSERT INTO objects (object_id, object_kind, canonical_json, created_at)
             VALUES (?1, 'work_event', ?2, '2026-11-30T00:00:00Z')",
            params![wrong_kind_pack_id, b"{}".as_slice()],
        )
        .expect("insert wrong-kind pack placeholder");
    let high_adm_json = format!(
        r#"{{"project_id":"demo","pack_id":"{missing_pack_id}","position":1,"imported_objects":[]}}"#
    );
    let low_adm_json = format!(
        r#"{{"project_id":"demo","pack_id":"{wrong_kind_pack_id}","position":1,"imported_objects":[]}}"#
    );
    tied_admission
        .connection
        .execute(
            "INSERT INTO objects (object_id, object_kind, canonical_json, created_at)
             VALUES ('ffffffffffffffffffffffffffffffff', 'task_sync_evidence_admission', ?1, '2026-11-30T00:00:00Z')",
            params![high_adm_json.as_bytes()],
        )
        .expect("insert high-id admission first");
    tied_admission
        .connection
        .execute(
            "INSERT INTO objects (object_id, object_kind, canonical_json, created_at)
             VALUES ('00000000000000000000000000000001', 'task_sync_evidence_admission', ?1, '2026-11-30T00:00:00Z')",
            params![low_adm_json.as_bytes()],
        )
        .expect("insert low-id admission second");
    let mut tied_all = tied_admission
        .verify_all()
        .expect("verify_all on tied admissions")
        .invalid_work_records;
    let mut tied_sql = tied_admission
        .verify_work_projections()
        .expect("verify_work_projections on tied admissions")
        .1;
    tied_all.sort();
    tied_sql.sort();
    assert!(
        !tied_all.is_empty(),
        "tied admissions fixture must produce a task_sync_evidence refusal"
    );
    assert_eq!(
        tied_all, tied_sql,
        "inventory path must match base SQLite tie-break refusal order on duplicate (project_id, position)"
    );

    // SQLite accepts a NUL-terminated JSON BLOB with trailing bytes as json_valid=1.
    // documents.rs selects EVENT_KIND = 'task_sync_exchange_event'.
    let nul_event = SqliteStore::open_in_memory().expect("open nul-event fixture");
    let valid_event_id = ObjectId::mint().to_string();
    let nul_payload = b"{\"transition\":{\"checkpoint\":{}}}\0trailing";
    nul_event
        .connection
        .execute(
            "INSERT INTO objects (object_id, object_kind, canonical_json, created_at)
             VALUES (?1, 'task_sync_exchange_event', ?2, '2026-11-30T00:00:00Z')",
            params![valid_event_id, nul_payload.as_slice()],
        )
        .expect("insert NUL-terminated task_sync_exchange_event");
    let mut all_findings = nul_event
        .verify_all()
        .expect("verify_all on NUL-terminated event")
        .invalid_work_records;
    let mut sql_findings = nul_event
        .verify_work_projections()
        .expect("verify_work_projections on NUL-terminated event")
        .1;
    all_findings.sort();
    sql_findings.sort();
    assert!(
        all_findings
            .iter()
            .any(|finding| finding.contains("work_task_sync_document_members:underivable")),
        "expected document closure underivable finding, got {all_findings:?}"
    );
    assert_eq!(
        all_findings, sql_findings,
        "inventory path must match SQL findings on NUL-terminated checkpoint task_sync_exchange_event"
    );
}

#[test]
fn non_utf8_imported_row_ledger_order_and_non_string_use_project_match_sql() {
    // 1. Unrelated extra non-UTF-8 row in work_task_sync_evidence_imported:
    //    verify_all must not abort with FromSqlConversionFailure before scanning objects,
    //    and must report the same count finding as verify_work_projections.
    let non_utf8_store = SqliteStore::open_in_memory().expect("open non-utf8 fixture");
    non_utf8_store
        .connection
        .execute_batch(
            "PRAGMA foreign_keys = OFF;
             INSERT INTO work_task_sync_evidence_imported (object_id, admission_id)
             VALUES (CAST(x'ff' AS TEXT), '00000000000000000000000000000001');
             PRAGMA foreign_keys = ON;",
        )
        .expect("insert non-UTF-8 extra imported projection row");
    let mut non_utf8_all = non_utf8_store
        .verify_all()
        .expect("verify_all must not abort on non-UTF-8 imported row")
        .invalid_work_records;
    let mut non_utf8_sql = non_utf8_store
        .verify_work_projections()
        .expect("verify_work_projections on non-UTF-8 imported row")
        .1;
    non_utf8_all.sort();
    non_utf8_sql.sort();
    assert!(
        non_utf8_all
            .iter()
            .any(|f| f.contains("evidence projection contains missing or extra rows")),
        "expected missing/extra rows finding, got {non_utf8_all:?}"
    );
    assert_eq!(non_utf8_all, non_utf8_sql);

    // 2. Exchange ledger ordering parity: an invalid-ID event inserted first and a valid-ID
    //    schema-invalid binding inserted second must report the same first error on both paths.
    let ledger_store = SqliteStore::open_in_memory().expect("open ledger order fixture");
    let valid_binding_id = ObjectId::mint().to_string();
    ledger_store
        .connection
        .execute(
            "INSERT INTO objects (object_id, object_kind, canonical_json, created_at)
             VALUES ('not-an-object-id', 'task_sync_exchange_event', ?1, '2026-11-30T00:00:00Z')",
            params![b"{}".as_slice()],
        )
        .expect("insert invalid-id exchange event first");
    ledger_store
        .connection
        .execute(
            "INSERT INTO objects (object_id, object_kind, canonical_json, created_at)
             VALUES (?1, 'task_sync_exchange_binding', ?2, '2026-11-30T00:00:00Z')",
            params![valid_binding_id, b"{}".as_slice()],
        )
        .expect("insert schema-invalid exchange binding second");
    let mut ledger_all = ledger_store
        .verify_all()
        .expect("verify_all on ledger order fixture")
        .invalid_work_records;
    let mut ledger_sql = ledger_store
        .verify_work_projections()
        .expect("verify_work_projections on ledger order fixture")
        .1;
    ledger_all.sort();
    ledger_sql.sort();
    assert!(
        ledger_all
            .iter()
            .any(|f| f.contains("invalid exchange object id")),
        "expected invalid exchange object id finding first, got {ledger_all:?}"
    );
    assert_eq!(ledger_all, ledger_sql);

    // 3. Non-string JSON value in acceptance use decision `$.project`:
    //    SQLite json_extract('{"project":{}}', '$.project') equals TEXT '{}' — inventory
    //    must fall back to the per-row SQL check instead of rejecting it falsely.
    let use_store = SqliteStore::open_in_memory().expect("open non-string project fixture");
    let decision_id = ObjectId::mint().to_string();
    use_store
        .connection
        .execute(
            "INSERT INTO objects (object_id, object_kind, canonical_json, created_at)
             VALUES (?1, 'task_sync_acceptance_use', ?2, '2026-11-30T00:00:00Z')",
            params![decision_id, br#"{"project":{}}"#.as_slice()],
        )
        .expect("insert acceptance use decision with object $.project");
    use_store
        .connection
        .execute(
            "INSERT INTO work_task_sync_acceptance_uses (decision_id, project_id, eligible)
             VALUES (?1, '{}', 1)",
            params![decision_id],
        )
        .expect("insert matching acceptance use projection row");
    let mut use_all = use_store
        .verify_all()
        .expect("verify_all on non-string use project")
        .invalid_work_records;
    let mut use_sql = use_store
        .verify_work_projections()
        .expect("verify_work_projections on non-string use project")
        .1;
    use_all.sort();
    use_sql.sort();
    assert!(
        !use_all
            .iter()
            .any(|f| f.contains("acceptance use projection differs")),
        "verify_all must match SQLite json_extract parity for object $.project, got {use_all:?}"
    );
    assert_eq!(use_all, use_sql);

    // 4. Non-UTF-8 projection TEXT in work_task_sync_acceptance_uses.project_id:
    //    verify_all must fall back to base SQL and report 'acceptance use projection differs'
    //    instead of aborting with FromSqlConversionFailure.
    use_store
        .connection
        .execute(
            "UPDATE work_task_sync_acceptance_uses SET project_id = CAST(x'ff' AS TEXT) WHERE decision_id = ?1",
            params![decision_id],
        )
        .expect("corrupt acceptance use project_id to non-UTF-8 TEXT");
    let mut use_non_utf8_all = use_store
        .verify_all()
        .expect("verify_all must not abort on non-UTF-8 acceptance use project_id")
        .invalid_work_records;
    let mut use_non_utf8_sql = use_store
        .verify_work_projections()
        .expect("verify_work_projections on non-UTF-8 acceptance use project_id")
        .1;
    use_non_utf8_all.sort();
    use_non_utf8_sql.sort();
    assert!(
        use_non_utf8_all
            .iter()
            .any(|f| f.contains("acceptance use projection differs")),
        "expected acceptance use projection differs finding, got {use_non_utf8_all:?}"
    );
    assert_eq!(use_non_utf8_all, use_non_utf8_sql);

    // 5. Reconciliation loader first-error order parity: invalid-ID shared-import-version
    //    inserted first and valid-ID schema-invalid hold inserted second must report the
    //    same first error (`invalid reconciliation record id`) on both paths.
    let rec_store = SqliteStore::open_in_memory().expect("open reconciliation order fixture");
    let valid_hold_id = ObjectId::mint().to_string();
    rec_store
        .connection
        .execute(
            "INSERT INTO objects (object_id, object_kind, canonical_json, created_at)
             VALUES ('not-a-valid-rec-id', 'task_sync_shared_import_version', ?1, '2026-11-30T00:00:00Z')",
            params![b"{}".as_slice()],
        )
        .expect("insert invalid-id shared import version first");
    rec_store
        .connection
        .execute(
            "INSERT INTO objects (object_id, object_kind, canonical_json, created_at)
             VALUES (?1, 'task_sync_reconciliation_hold', ?2, '2026-11-30T00:00:00Z')",
            params![valid_hold_id, b"{}".as_slice()],
        )
        .expect("insert valid-id schema-invalid hold second");
    let rec_all = rec_store
        .verify_all()
        .expect_err("verify_all must refuse invalid reconciliation record id first");
    let rec_sql = rec_store
        .verify_work_projections()
        .expect_err("verify_work_projections must refuse invalid reconciliation record id first");
    assert!(
        rec_all
            .to_string()
            .contains("invalid reconciliation record id"),
        "expected invalid reconciliation record id error first, got {rec_all:?}"
    );
    assert_eq!(format!("{rec_all:?}"), format!("{rec_sql:?}"));

    // 6. Acceptance-use mixed malformed-JSON (high ID inserted first with projection) vs
    //    missing-projection (low ID inserted second with valid JSON): base SQLite scan
    //    evaluates json_extract on the first row and raises StoreError::Sqlite; inventory
    //    replays base SQL on discrepancy so refusal matches identically.
    let use_order_store = SqliteStore::open_in_memory().expect("open use_decision order fixture");
    use_order_store
        .connection
        .execute(
            "INSERT INTO objects (object_id, object_kind, canonical_json, created_at)
             VALUES ('ffffffffffffffffffffffffffffffff', 'task_sync_acceptance_use', ?1, '2026-11-30T00:00:00Z')",
            params![b"!".as_slice()],
        )
        .expect("insert high-id malformed acceptance use first");
    use_order_store
        .connection
        .execute(
            "INSERT INTO work_task_sync_acceptance_uses (decision_id, project_id, eligible)
             VALUES ('ffffffffffffffffffffffffffffffff', 'demo', 1)",
            [],
        )
        .expect("insert projection for high-id malformed acceptance use");
    use_order_store
        .connection
        .execute(
            "INSERT INTO objects (object_id, object_kind, canonical_json, created_at)
             VALUES ('00000000000000000000000000000001', 'task_sync_acceptance_use', ?1, '2026-11-30T00:00:00Z')",
            params![br#"{"project":"demo"}"#.as_slice()],
        )
        .expect("insert low-id valid acceptance use without projection second");
    // Also add an unrelated non-UTF-8 work_obligation feed_id: DoctorObjectInventory::finish
    // must treat the unreadable feed key as an unusable obligation index rather than aborting
    // with FromSqlConversionFailure before task_sync evidence verification runs.
    use_order_store
        .connection
        .execute_batch(
            "PRAGMA foreign_keys = OFF;
             INSERT INTO work_feed_entries (feed_kind, feed_id, position, object_kind, object_id, work_id)
             VALUES ('run_execution', CAST(x'ff' AS TEXT), 1, 'work_obligation', '00000000000000000000000000000002', NULL);
             PRAGMA foreign_keys = ON;",
        )
        .expect("insert non-UTF-8 work_obligation feed_id");
    let use_order_all = use_order_store.verify_all();
    let use_order_sql = use_order_store.verify_work_projections();
    assert!(
        matches!(use_order_sql, Err(StoreError::Sqlite(_)))
            && format!("{use_order_sql:?}").contains("malformed JSON"),
        "base SQL must raise SQLite malformed JSON error first: {use_order_sql:?}"
    );
    assert_eq!(
        format!("{use_order_all:?}"),
        format!("{use_order_sql:?}"),
        "inventory acceptance-use verifier must replay base SQL on failure for exact refusal parity"
    );

    // 7. Terminal contributor verification first-error order parity: invalid-ID
    //    remote_verification_association inserted first + valid-ID schema-invalid
    //    remote_terminal_origin inserted second must report the exact same first finding.
    let term_store = SqliteStore::open_in_memory().expect("open terminal order fixture");
    let valid_origin_id = ObjectId::mint().to_string();
    term_store
        .connection
        .execute(
            "INSERT INTO objects (object_id, object_kind, canonical_json, created_at)
             VALUES ('not-a-valid-term-id', 'remote_verification_association', ?1, '2026-11-30T00:00:00Z')",
            params![b"{}".as_slice()],
        )
        .expect("insert invalid-id remote_verification_association first");
    term_store
        .connection
        .execute(
            "INSERT INTO objects (object_id, object_kind, canonical_json, created_at)
             VALUES (?1, 'remote_terminal_origin', ?2, '2026-11-30T00:00:00Z')",
            params![valid_origin_id, b"{}".as_slice()],
        )
        .expect("insert valid-id schema-invalid remote_terminal_origin second");
    let mut term_all = term_store
        .verify_all()
        .expect("verify_all on terminal order fixture")
        .invalid_work_records;
    let mut term_sql = term_store
        .verify_work_projections()
        .expect("verify_work_projections on terminal order fixture")
        .1;
    term_all.sort();
    term_sql.sort();
    assert!(
        term_all.iter().any(
            |f| f.contains("task_sync_evidence:") && f.contains("invalid retained evidence id")
        ),
        "terminal order fixture must report first association's invalid retained evidence id, got {term_all:?}"
    );
    assert_eq!(
        term_all, term_sql,
        "terminal contributor replay must preserve exact base first-error order"
    );
}

#[test]
fn maintenance_cache_size_scales_with_db_bytes_and_clamps() {
    assert_eq!(
        maintenance_cache_size_kib_for_db_bytes(0),
        DOCTOR_VERIFY_CACHE_SIZE_KIB
    );
    assert_eq!(
        maintenance_cache_size_kib_for_db_bytes(-4096),
        DOCTOR_VERIFY_CACHE_SIZE_KIB
    );
    assert_eq!(
        maintenance_cache_size_kib_for_db_bytes(i64::MIN),
        DOCTOR_VERIFY_CACHE_SIZE_KIB
    );
    assert_eq!(
        maintenance_cache_size_kib_for_db_bytes(100 * 1024 * 1024),
        DOCTOR_VERIFY_CACHE_SIZE_KIB
    );
    assert_eq!(
        maintenance_cache_size_kib_for_db_bytes(i64::MAX),
        DOCTOR_VERIFY_CACHE_MAX_KIB
    );
    #[cfg(target_pointer_width = "64")]
    {
        assert_eq!(
            maintenance_cache_size_kib_for_db_bytes(512 * 1024 * 1024),
            -524_288
        );
        assert_eq!(
            maintenance_cache_size_kib_for_db_bytes(512 * 1024 * 1024 + 1),
            -524_289
        );
        assert_eq!(
            maintenance_cache_size_kib_for_db_bytes(3 * 1024 * 1024 * 1024),
            DOCTOR_VERIFY_CACHE_MAX_KIB
        );
        // Positive caller page counts near an adaptive threshold must be raised
        // using a positive page count (never switched to a negative KiB value
        // that SQLite divides by page_size + per-page metadata).
        assert_eq!(
            maintenance_cache_target(131_071, 4096, 131_072),
            Some(131_072)
        );
        assert_eq!(maintenance_cache_target(131_072, 4096, 131_072), None);
        assert_eq!(maintenance_cache_target(200_000, 4096, 131_072), None);
        assert_eq!(
            maintenance_cache_target(-2_000, 4096, 131_072),
            Some(-524_288)
        );
        assert_eq!(maintenance_cache_target(-524_288, 4096, 131_072), None);
        assert_eq!(maintenance_cache_target(-600_000, 4096, 131_072), None);
    }

    // Live connection check: positive page-count setting below target raises in
    // positive page units and restores cleanly when MaintenanceCacheGuard drops;
    // a positive setting at or above target is left untouched.
    let store = SqliteStore::open_in_memory().expect("open cache target fixture");
    let page_size: i64 = store
        .connection
        .pragma_query_value(Some("main"), "page_size", |row| row.get(0))
        .expect("read page_size");
    let expected_pages = (DOCTOR_VERIFY_CACHE_SIZE_KIB
        .saturating_neg()
        .saturating_mul(1024)
        / page_size)
        .max(1);
    store
        .connection
        .pragma_update(Some("main"), "cache_size", expected_pages - 1)
        .expect("set positive caller cache below threshold");
    {
        let _guard = MaintenanceCacheGuard::enter(&store.connection).expect("enter guard");
        let active: i64 = store
            .connection
            .pragma_query_value(Some("main"), "cache_size", |row| row.get(0))
            .expect("read active cache_size");
        assert_eq!(
            active, expected_pages,
            "positive caller cache below target must raise in positive page units"
        );
    }
    let restored: i64 = store
        .connection
        .pragma_query_value(Some("main"), "cache_size", |row| row.get(0))
        .expect("read restored positive cache_size");
    assert_eq!(restored, expected_pages - 1);

    store
        .connection
        .pragma_update(Some("main"), "cache_size", expected_pages)
        .expect("set positive caller cache at threshold");
    assert_eq!(
        apply_maintenance_cache_size(&store.connection).expect("no-op at threshold"),
        None
    );
    let unchanged: i64 = store
        .connection
        .pragma_query_value(Some("main"), "cache_size", |row| row.get(0))
        .expect("read unchanged cache_size");
    assert_eq!(unchanged, expected_pages);
}

#[test]
fn work_observation_inventory_matches_sql_for_imported_non_utf8_and_utf16_stores() {
    use rusqlite::trace::{TraceEvent, TraceEventCodes};
    use std::cell::RefCell;

    thread_local! {
        static OBS_TRACE_SQL: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    }

    let store = SqliteStore::open_in_memory().expect("open observation parity fixture");
    let imported_obs = ObjectId::mint().to_string();
    let native_obs = ObjectId::mint().to_string();
    store
        .connection
        .execute_batch("PRAGMA foreign_keys = OFF;")
        .expect("disable fk for fixture");
    store
        .connection
        .execute(
            "INSERT INTO objects (object_id, object_kind, canonical_json, created_at)
             VALUES (?1, 'work_observation', ?2, '2026-11-30T00:00:00Z')",
            params![imported_obs, b"{}".as_slice()],
        )
        .expect("insert imported work_observation");
    store
        .connection
        .execute(
            "INSERT INTO work_task_sync_evidence_imported (object_id, admission_id)
             VALUES (?1, '00000000000000000000000000000001')",
            params![imported_obs],
        )
        .expect("mark work_observation imported");
    store
        .connection
        .execute(
            "INSERT INTO objects (object_id, object_kind, canonical_json, created_at)
             VALUES (?1, 'work_observation', ?2, '2026-11-30T00:00:00Z')",
            params![native_obs, b"{}".as_slice()],
        )
        .expect("insert native work_observation");
    store
        .connection
        .execute_batch("PRAGMA foreign_keys = ON;")
        .expect("restore fk");

    OBS_TRACE_SQL.with(|sql| sql.borrow_mut().clear());
    store.connection.trace_v2(
        TraceEventCodes::SQLITE_TRACE_STMT,
        Some(|event| {
            if let TraceEvent::Stmt(_, sql) = event {
                OBS_TRACE_SQL.with(|statements| statements.borrow_mut().push(sql.to_owned()));
            }
        }),
    );
    let all_findings = store
        .verify_all()
        .expect("verify_all on observation fixture")
        .invalid_work_records;
    store.connection.trace_v2(TraceEventCodes::empty(), None);
    let traced = OBS_TRACE_SQL.with(RefCell::take);
    assert!(
        !traced
            .iter()
            .any(|sql| sql.contains("WHERE object_kind = 'work_observation'")),
        "UTF-8 verify_all must use inventory fast path instead of rescanning objects for work_observation; traced={traced:?}"
    );
    let sql_findings = store
        .verify_work_projections()
        .expect("verify_work_projections on observation fixture")
        .1;
    assert!(
        all_findings.contains(&format!("work_observation:{native_obs}")),
        "native invalid work_observation must be flagged, got {all_findings:?}"
    );
    assert!(
        !all_findings.contains(&format!("work_observation:{imported_obs}")),
        "imported work_observation must be excluded, got {all_findings:?}"
    );
    assert_eq!(
        all_findings, sql_findings,
        "inventory path must preserve exact unsorted finding order"
    );

    // Non-UTF-8 observation_id in work_observations must fall back to base SQL
    // and produce the exact same conversion error.
    store
        .connection
        .execute_batch(
            "PRAGMA foreign_keys = OFF;
             INSERT INTO work_observations (observation_id, work_id, sequence, created_at_ms)
             VALUES (CAST(x'ff' AS TEXT), '00000000-0000-0000-0000-000000000001', 1, 1);
             PRAGMA foreign_keys = ON;",
        )
        .expect("insert non-UTF-8 observation_id");
    let non_utf8_all = store.verify_all();
    let non_utf8_sql = store.verify_work_projections();
    assert!(
        matches!(non_utf8_sql, Err(StoreError::Sqlite(_))),
        "base SQL must fail on non-UTF-8 observation_id: {non_utf8_sql:?}"
    );
    assert_eq!(format!("{non_utf8_all:?}"), format!("{non_utf8_sql:?}"));

    // UTF-16le database: Rust UTF-8 byte order differs from SQLite's UTF-16le
    // BINARY collation for 'a' (0x61 0x00) vs U+0100 (0x00 0x01). Verify
    // fallback to base SQL preserves exact unsorted finding order.
    let directory = crate::test_support::temp_home().expect("utf16 temp dir");
    let utf16_path = directory.path().join("utf16-obs.db");
    {
        let setup = Connection::open(&utf16_path).expect("create utf16 db");
        setup
            .execute_batch(
                "PRAGMA encoding = 'UTF-16le'; CREATE TABLE __init (x INTEGER); DROP TABLE __init;",
            )
            .expect("initialize UTF-16le encoding");
    }
    let utf16_store = SqliteStore::open(&utf16_path).expect("open UTF-16le store");
    let encoding: String = utf16_store
        .connection
        .pragma_query_value(None, "encoding", |row| row.get(0))
        .expect("read encoding");
    assert_eq!(encoding, "UTF-16le");
    utf16_store
        .connection
        .execute(
            "INSERT INTO objects (object_id, object_kind, canonical_json, created_at)
             VALUES ('a', 'work_observation', ?1, '2026-11-30T00:00:00Z')",
            params![b"{}".as_slice()],
        )
        .expect("insert 'a' observation");
    utf16_store
        .connection
        .execute(
            "INSERT INTO objects (object_id, object_kind, canonical_json, created_at)
             VALUES ('\u{0100}', 'work_observation', ?1, '2026-11-30T00:00:00Z')",
            params![b"{}".as_slice()],
        )
        .expect("insert U+0100 observation");
    let utf16_obs_all: Vec<_> = utf16_store
        .verify_all()
        .expect("verify_all on UTF-16le store")
        .invalid_work_records
        .into_iter()
        .filter(|finding| !finding.ends_with(":missing_work_feeds"))
        .collect();
    let utf16_obs_sql: Vec<_> = utf16_store
        .verify_work_projections()
        .expect("verify_work_projections on UTF-16le store")
        .1
        .into_iter()
        .filter(|finding| !finding.ends_with(":missing_work_feeds"))
        .collect();
    assert_eq!(
        utf16_obs_all,
        vec![
            "work_observation:\u{0100}".to_owned(),
            "work_observation:a".to_owned(),
        ],
        "UTF-16le store must preserve SQLite UTF-16le BINARY order (U+0100 before 'a')"
    );
    assert_eq!(
        utf16_obs_all, utf16_obs_sql,
        "UTF-16le store must fall back to SQL and preserve exact unsorted observation finding order"
    );
}

#[test]
fn doctor_reports_malformed_imported_evidence_consumption_feed_row_as_invalid_base() {
    let dir = crate::test_support::temp_home().expect("create temp dir");
    let store = SqliteStore::open(dir.path().join("engram.db")).expect("open store");
    let corrupt_id = ObjectId::mint();
    store
        .connection
        .execute(
            "INSERT INTO objects (object_id, object_kind, canonical_json, created_at)
             VALUES (?1, 'imported_evidence_consumption', ?2, '2026-12-14T00:00:00Z')",
            params![corrupt_id.as_str(), b"{not-json".as_slice()],
        )
        .expect("insert corrupt imported_evidence_consumption object");
    store
        .connection
        .execute(
            "INSERT INTO work_feed_heads (feed_kind, feed_id, position)
             VALUES ('project', 'test-project', 1)",
            [],
        )
        .expect("insert work_feed_heads row for corrupt imported_evidence_consumption");
    store
        .connection
        .execute(
            "INSERT INTO work_feed_entries (feed_kind, feed_id, position, object_kind, object_id)
             VALUES ('project', 'test-project', 1, 'imported_evidence_consumption', ?1)",
            params![corrupt_id.as_str()],
        )
        .expect("insert work_feed_entries row for corrupt imported_evidence_consumption");

    let (_, invalid_work) = store
        .verify_work_projections()
        .expect("malformed imported_evidence_consumption must produce an InvalidBase finding instead of aborting doctor");
    assert!(
        invalid_work.contains(&"work_feed:project:test-project:1".to_owned()),
        "expected InvalidBase feed finding, got {invalid_work:?}"
    );
}
