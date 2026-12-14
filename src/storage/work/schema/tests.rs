use super::super::test_support::*;
use super::super::*;

#[test]
fn declared_work_rebuildable_schema_pairs_match_runtime_reference() {
    let reference = crate::storage::current_schema_reference();
    for &(object_type, name) in super::REBUILDABLE_WORK_SCHEMA_OBJECTS {
        assert!(
            reference.iter().any(|definition| {
                definition.object_type == object_type && definition.name == name
            }),
            "declared rebuildable {object_type} {name} must exist in the compiled schema",
        );
    }
}

#[test]
fn doctor_binds_work_projections_to_canonical_events_and_scalar_columns() {
    let mut store = SqliteStore::open_in_memory().expect("store");
    let root = store
        .create_work(
            &root_request("project-integrity", "root", 0),
            &DevelopmentNoopRedactor,
        )
        .expect("root");
    let healthy = store.verify_all().expect("healthy work integrity report");
    assert!(healthy.is_healthy(), "{healthy:?}");
    assert!(healthy.checked_work_records > 1);

    store
        .connection
        .execute(
            "UPDATE work_items SET priority = 4 WHERE work_id = ?1",
            [root.work_id.0.to_string()],
        )
        .expect("corrupt scalar projection");
    let scalar_corruption = store.verify_all().expect("scalar corruption report");
    assert!(
        scalar_corruption
            .invalid_work_records
            .iter()
            .any(|record| record.contains("scalar_binding"))
    );

    store
        .connection
        .execute(
            "UPDATE work_items SET priority = ?2,
                 item_json = CAST(json_set(item_json, '$.title', 'tampered') AS BLOB)
             WHERE work_id = ?1",
            params![root.work_id.0.to_string(), root.priority],
        )
        .expect("corrupt JSON projection");
    let json_corruption = store.verify_all().expect("JSON corruption report");
    assert!(
        json_corruption
            .invalid_work_records
            .iter()
            .any(|record| record.starts_with("work_item:"))
    );
}

#[test]
fn current_schema_missing_state_tables_is_refused_before_repair_ddl() {
    for table in ["work_claims", "work_feed_entries"] {
        let directory = crate::test_support::temp_home().expect("temp directory");
        let database = directory.path().join(format!("missing-{table}.sqlite3"));
        let mut store = SqliteStore::open(&database).expect("initialize current schema");
        let root = store
            .create_work(
                &root_request("missing-current-table", "root", 0),
                &DevelopmentNoopRedactor,
            )
            .expect("nonempty work state");
        store
            .claim_work(
                &ClaimWorkRequest {
                    work_id: root.work_id,
                    expected_work_revision: root.revision,
                    expected_run_id: Some(root.active_run_id.expect("active run")),
                    holder: SessionId("planner".into()),
                    ttl_seconds: 60,
                    recovery_reason: None,
                    actor: actor("planner"),
                    idempotency_key: format!("claim-before-dropping-{table}"),
                    claimed_at: at(1),
                },
                &DevelopmentNoopRedactor,
            )
            .expect("live claim fixture");
        drop(store);

        let connection = Connection::open(&database).expect("damage fixture");
        match table {
            "work_claims" => connection
                .execute_batch("DROP TABLE work_claims")
                .expect("drop claims table"),
            "work_feed_entries" => connection
                .execute_batch("DROP TABLE work_feed_entries")
                .expect("drop feed entries table"),
            _ => unreachable!("fixed test table"),
        }
        let before = connection
            .prepare("SELECT name, type, sql FROM sqlite_master ORDER BY name")
            .expect("schema query")
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            })
            .expect("schema rows")
            .collect::<Result<Vec<_>, _>>()
            .expect("schema snapshot");
        drop(connection);

        let Err(error) = SqliteStore::open(&database) else {
            panic!("damaged current schema was accepted");
        };
        assert!(
            matches!(&error, StoreError::DifferentBuildSchema),
            "unexpected error for {table}: {error}"
        );
        let connection = Connection::open(&database).expect("inspect refused schema");
        let after = connection
            .prepare("SELECT name, type, sql FROM sqlite_master ORDER BY name")
            .expect("schema query")
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            })
            .expect("schema rows")
            .collect::<Result<Vec<_>, _>>()
            .expect("schema snapshot");
        assert_eq!(after, before, "reopen must not recreate {table}");
    }
}

#[test]
fn explicit_projection_repair_rebuilds_missing_work_indexes_and_fts() {
    let directory = crate::test_support::temp_home().expect("temp directory");
    let database = directory.path().join("missing-indexes.sqlite3");
    let mut store = SqliteStore::open_unresolved(&database).expect("initialize unbound store");
    let root = store
        .create_work(
            &root_request("missing-current-index", "root", 0),
            &DevelopmentNoopRedactor,
        )
        .expect("nonempty work state");
    drop(store);
    let connection = Connection::open(&database).expect("index fixture");
    connection
        .execute_batch(
            "DROP INDEX work_items_ready;
             CREATE INDEX work_items_ready ON work_items(work_id);
             DROP INDEX work_run_active;
             CREATE UNIQUE INDEX work_run_active ON work_runs(run_id);
             DROP INDEX work_items_replacement_reverse;
             CREATE INDEX work_items_replacement_reverse ON work_items(work_id);
             DROP INDEX work_completion_seals_work;
             CREATE INDEX work_completion_seals_work ON work_completion_seals(seal_id);
             DROP INDEX objects_work_remote_association_item;
             DROP INDEX objects_task_sync_membership_checkpoint;
             CREATE INDEX objects_task_sync_membership_checkpoint ON objects(object_id);
             DROP TABLE work_catalog_fts;
             CREATE TABLE work_catalog_fts (
                 work_id TEXT,
                 search_text TEXT
             ) STRICT;",
        )
        .expect("replace rebuildable projections with wrong definitions");
    drop(connection);

    let Err(error) = SqliteStore::open(&database) else {
        panic!("ordinary open must not repair");
    };
    assert!(
        matches!(error, StoreError::InvalidWorkProjection(message) if message.contains("--repair-projections")),
        "ordinary open should direct the operator to explicit repair"
    );
    let refused = Connection::open(&database).expect("inspect refused repair fixture");
    assert!(
        !refused
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM control_host_path_policy)",
                [],
                |row| row.get::<_, bool>(0)
            )
            .unwrap(),
        "a refused open must not choose the store's first path policy"
    );
    assert_eq!(
        refused
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE name IN ('work_items_ready', 'work_run_active', 'work_catalog_fts',
                     'work_items_replacement_reverse', 'work_completion_seals_work',
                     'objects_task_sync_membership_checkpoint', 'objects_work_remote_association_item')",
                [],
                |row| row.get::<_, i64>(0),
            )
            .expect("count missing projections"),
        6,
        "ordinary open must preserve wrong definitions and leave the missing index absent"
    );
    drop(refused);

    let report = SqliteStore::repair_rebuildable_projections(&database)
        .expect("explicitly rebuild work projections");
    assert!(report.is_healthy(), "{report:?}");
    let reopened = SqliteStore::open(&database).expect("open repaired schema");
    assert_eq!(
        reopened.get_work_item(root.work_id).expect("work survives"),
        root
    );
    for index in [
        "work_items_ready",
        "work_run_active",
        "work_items_replacement_reverse",
        "work_completion_seals_work",
        "objects_task_sync_membership_checkpoint",
        "objects_work_remote_association_item",
    ] {
        assert_eq!(
            reopened
                .connection
                .query_row(
                    "SELECT type FROM sqlite_master WHERE name = ?1",
                    [index],
                    |row| row.get::<_, String>(0),
                )
                .expect("rebuilt index"),
            "index"
        );
    }
    assert_eq!(
        reopened
            .connection
            .query_row(
                "SELECT COUNT(*) FROM work_catalog_fts WHERE work_id = ?1",
                [root.work_id.0.to_string()],
                |row| row.get::<_, i64>(0),
            )
            .expect("rebuilt catalog row"),
        1
    );
    reopened
        .connection
        .execute("DELETE FROM work_catalog_fts", [])
        .expect("drift existing work FTS content");
    let corrupt = reopened.verify_all().expect("diagnose work FTS drift");
    assert!(
        corrupt
            .invalid_work_records
            .iter()
            .any(|record| record.starts_with("work_catalog:")),
        "work FTS drift should be visible: {corrupt:?}"
    );
    drop(reopened);
    let repaired = SqliteStore::repair_rebuildable_projections(&database)
        .expect("repair existing work FTS content");
    assert!(repaired.is_healthy(), "{repaired:?}");
}

#[test]
fn projection_repair_rolls_back_when_durable_work_state_is_corrupt() {
    let directory = crate::test_support::temp_home().expect("temp directory");
    let database = directory.path().join("corrupt-work-repair.sqlite3");
    let mut store = SqliteStore::open(&database).expect("initialize current schema");
    let root = store
        .create_work(
            &root_request("corrupt-work-repair", "root", 0),
            &DevelopmentNoopRedactor,
        )
        .expect("create work fixture");
    store
        .connection
        .execute(
            "UPDATE work_items SET priority = priority + 1 WHERE work_id = ?1",
            [root.work_id.0.to_string()],
        )
        .expect("corrupt durable work scalar projection");
    store
        .connection
        .execute("DELETE FROM work_catalog_fts", [])
        .expect("drift rebuildable work projection");
    let before =
        test_database_shape_snapshot(&store.connection).expect("snapshot corrupt work state");
    drop(store);

    let error = SqliteStore::repair_rebuildable_projections(&database)
        .expect_err("repair must refuse corrupt durable work state");
    assert!(
        matches!(&error, StoreError::InvalidControlProjection(message) if message.contains("verification found")),
        "unexpected repair refusal: {error}"
    );
    let after = Connection::open(&database).expect("inspect rolled-back repair");
    assert_eq!(
        test_database_shape_snapshot(&after).expect("snapshot rolled-back repair"),
        before,
        "repair must roll back every projection change when durable work verification fails"
    );
}

#[test]
fn same_name_wrong_work_table_definition_is_refused_without_mutation() {
    let directory = crate::test_support::temp_home().expect("temp directory");
    let database = directory.path().join("wrong-work-table.sqlite3");
    drop(SqliteStore::open(&database).expect("initialize current schema"));
    let fixture = Connection::open(&database).expect("open work definition fixture");
    fixture
        .execute_batch(
            "PRAGMA foreign_keys = OFF;
             ALTER TABLE work_item_labels RENAME TO work_item_labels_old;
             CREATE TABLE work_item_labels (
                 work_id TEXT NOT NULL REFERENCES work_items(work_id) ON DELETE CASCADE,
                 label_key TEXT,
                 PRIMARY KEY(work_id, label_key)
             ) STRICT;
             DROP TABLE work_item_labels_old;
             PRAGMA foreign_keys = ON;",
        )
        .expect("replace work table with a weaker same-name definition");
    let before = test_database_shape_snapshot(&fixture).expect("snapshot malformed work schema");
    drop(fixture);

    for operation in [
        SqliteStore::open(&database).map(|_| ()),
        SqliteStore::repair_rebuildable_projections(&database).map(|_| ()),
    ] {
        let error = operation.expect_err("wrong durable work definition must be refused");
        assert!(
            matches!(&error, StoreError::DifferentBuildSchema),
            "unexpected exact work-schema diagnostic: {error}"
        );
    }
    let after = Connection::open(&database).expect("inspect refused work schema");
    assert_eq!(
        test_database_shape_snapshot(&after).expect("snapshot refused work schema"),
        before,
        "open and projection repair must not rewrite durable work definitions"
    );
}

#[test]
fn doctor_reconstructs_safety_rows_and_typed_feed_membership() {
    let mut store = SqliteStore::open_in_memory().expect("store");
    let root = store
        .create_work(
            &root_request("project-safety-integrity", "root", 0),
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
                idempotency_key: "decompose".into(),
                created_at: at(1),
            },
            &DevelopmentNoopRedactor,
        )
        .expect("decompose");
    let root = decomposition.parent;
    let first = decomposition.children[0].clone();
    let second = decomposition.children[1].clone();
    let blocker = store
        .add_work_blocker(
            &AddWorkBlockerRequest {
                work_id: root.work_id,
                expected_work_revision: root.revision,
                kind: crate::domain::WorkBlockerKind::Manual,
                detail: "exercise blocker projection".into(),
                authority: delegated(&root.project_id.0, "planner"),
                actor: actor("planner"),
                idempotency_key: "block".into(),
                blocked_at: at(2),
            },
            &DevelopmentNoopRedactor,
        )
        .expect("block root");
    let blocked_root = store.get_work_item(root.work_id).expect("blocked root");
    store
        .clear_work_blocker(
            &ClearWorkBlockerRequest {
                work_id: root.work_id,
                expected_work_revision: blocked_root.revision,
                blocker_id: blocker.blocker_id.clone(),
                authority: delegated(&root.project_id.0, "planner"),
                actor: actor("planner"),
                idempotency_key: "clear".into(),
                cleared_at: at(3),
            },
            &DevelopmentNoopRedactor,
        )
        .expect("clear root blocker");
    let claim = claim(&mut store, &first, "worker", "claim", 4, 100);
    let evidence = evidence(&mut store, &first, &claim, "worker", "evidence", 5);
    checkpoint(
        &mut store,
        &first,
        &claim,
        "worker",
        "checkpoint",
        6,
        std::slice::from_ref(&evidence),
    );
    complete(
        &mut store, &first, &claim, "worker", &evidence, "complete", 7,
    )
    .expect("complete first child");
    let healthy = store
        .verify_all()
        .expect("healthy safety projection report");
    assert!(healthy.is_healthy(), "{healthy:?}");

    let prerequisite_event = store
        .connection
        .query_row(
            "SELECT event_id FROM work_prerequisites
             WHERE work_id = ?1 AND prerequisite_id = ?2",
            params![second.work_id.0.to_string(), first.work_id.0.to_string()],
            |row| row.get::<_, String>(0),
        )
        .expect("prerequisite event");
    let other_event = store
        .connection
        .query_row(
            "SELECT object_id FROM objects
             WHERE object_kind = 'work_event' AND object_id != ?1 LIMIT 1",
            [&prerequisite_event],
            |row| row.get::<_, String>(0),
        )
        .expect("other event");
    store
        .connection
        .execute_batch("SAVEPOINT corrupt")
        .expect("savepoint");
    store
        .connection
        .execute(
            "UPDATE work_prerequisites SET event_id = ?3
             WHERE work_id = ?1 AND prerequisite_id = ?2",
            params![
                second.work_id.0.to_string(),
                first.work_id.0.to_string(),
                other_event
            ],
        )
        .expect("corrupt prerequisite binding");
    let report = store.verify_all().expect("prerequisite corruption report");
    assert!(
        report
            .invalid_work_records
            .iter()
            .any(|record| record.starts_with("work_prerequisite:"))
    );
    restore_savepoint(&store);

    store
        .connection
        .execute_batch("SAVEPOINT corrupt")
        .expect("savepoint");
    store
        .connection
        .execute(
            "UPDATE work_blockers SET state = 'active' WHERE blocker_id = ?1",
            [&blocker.blocker_id],
        )
        .expect("corrupt blocker state");
    let report = store.verify_all().expect("blocker corruption report");
    assert!(
        report
            .invalid_work_records
            .iter()
            .any(|record| record.contains("event_binding"))
    );
    restore_savepoint(&store);

    store
        .connection
        .execute_batch("SAVEPOINT corrupt")
        .expect("savepoint");
    store
        .connection
        .execute(
            "UPDATE work_run_evidence SET work_id = ?2, run_id = ?3
             WHERE evidence_id = ?1",
            params![
                evidence.as_str(),
                root.work_id.0.to_string(),
                root.active_run_id.expect("root run").0.to_string()
            ],
        )
        .expect("move evidence binding");
    let report = store.verify_all().expect("evidence corruption report");
    assert!(
        report
            .invalid_work_records
            .iter()
            .any(|record| record.contains("run_binding"))
    );
    restore_savepoint(&store);

    store
        .connection
        .execute_batch("SAVEPOINT corrupt")
        .expect("savepoint");
    store
        .connection
        .execute(
            "DELETE FROM work_completion_seals WHERE run_id = ?1",
            [claim.run_id.0.to_string()],
        )
        .expect("delete expected seal");
    let report = store.verify_all().expect("seal corruption report");
    assert!(
        report
            .invalid_work_records
            .iter()
            .any(|record| record.starts_with("completion_seal:") && record.ends_with(":missing"))
    );
    restore_savepoint(&store);

    let moved_root = WorkId::new();
    store
        .connection
        .execute_batch("SAVEPOINT corrupt")
        .expect("savepoint");
    store
        .connection
        .execute(
            "INSERT INTO work_feed_heads (feed_kind, feed_id, position)
             SELECT feed_kind, ?2, position FROM work_feed_heads
             WHERE feed_kind = 'root_work' AND feed_id = ?1",
            params![root.root_id.0.to_string(), moved_root.0.to_string()],
        )
        .expect("copy root feed head");
    store
        .connection
        .execute(
            "UPDATE work_feed_entries SET feed_id = ?2
             WHERE feed_kind = 'root_work' AND feed_id = ?1",
            params![root.root_id.0.to_string(), moved_root.0.to_string()],
        )
        .expect("move root feed entries");
    store
        .connection
        .execute(
            "DELETE FROM work_feed_heads
             WHERE feed_kind = 'root_work' AND feed_id = ?1",
            [root.root_id.0.to_string()],
        )
        .expect("delete original root feed head");
    let report = store.verify_all().expect("feed corruption report");
    assert!(
        report.invalid_work_records.iter().any(|record| {
            record.contains("wrong_membership") || record.contains("occurrences")
        })
    );
    restore_savepoint(&store);
    assert!(store.verify_all().expect("restored report").is_healthy());
}

fn seed_two_generation_restored_store(database: &std::path::Path) -> (crate::ProjectId, WorkId) {
    let project = crate::ProjectId("restored-cov-retirement".into());
    let mut source = SqliteStore::open_in_memory().expect("source store");
    let item = source
        .create_work(
            &root_request(&project.0, "Restored task", 1),
            &DevelopmentNoopRedactor,
        )
        .expect("create work");
    let snap0 = source
        .save_work_graph_snapshot(
            &project,
            &actor("saver"),
            None,
            crate::WorkGraphSnapshotDestinationKind::Stdout,
            at(1),
            &DevelopmentNoopRedactor,
        )
        .expect("save snapshot 0");
    let snap0_bytes = serde_json::to_vec(&snap0.document).expect("encode snapshot 0");

    let mut stage = SqliteStore::open_in_memory().expect("stage store");
    stage
        .load_work_graph_snapshot(
            &project,
            &actor("loader-0"),
            &snap0_bytes,
            false,
            at(2),
            &DevelopmentNoopRedactor,
        )
        .expect("load snapshot 0 into stage");
    let stage_item = stage.get_work_item(item.work_id).expect("stage item");
    stage
        .revise_work(
            &ReviseWorkRequest {
                work_id: item.work_id,
                expected_revision: stage_item.revision,
                patch: WorkRevisionPatch {
                    title: Some("Restored task rev 2".into()),
                    ..WorkRevisionPatch::default()
                },
                authority: delegated(&project.0, "saver"),
                actor: actor("saver"),
                idempotency_key: "revise-before-snap-1".into(),
                updated_at: at(3),
            },
            &DevelopmentNoopRedactor,
        )
        .expect("revise work");
    let snap1 = stage
        .save_work_graph_snapshot(
            &project,
            &actor("saver"),
            None,
            crate::WorkGraphSnapshotDestinationKind::Stdout,
            at(4),
            &DevelopmentNoopRedactor,
        )
        .expect("save snapshot 1");
    let snap1_bytes = serde_json::to_vec(&snap1.document).expect("encode snapshot 1");

    let mut store = SqliteStore::open(database).expect("open target store");
    store
        .load_work_graph_snapshot(
            &project,
            &actor("loader-1"),
            &snap1_bytes,
            false,
            at(5),
            &DevelopmentNoopRedactor,
        )
        .expect("load snapshot 1");
    assert!(
        store
            .verify_all()
            .expect("healthy seeded store")
            .is_healthy(),
        "seeded two-generation restored store must start healthy"
    );
    (project, item.work_id)
}

#[test]
fn retired_restored_coverage_objects_are_absent_and_dropped_by_projection_repair() {
    let directory = crate::test_support::temp_home().expect("temp directory");
    let database = directory.path().join("retired-restored-cov.sqlite3");
    let (_project, work_id) = seed_two_generation_restored_store(&database);

    let retired_names = [
        "work_restored_coverage",
        "work_restored_binding_state",
        "work_restored_records_cov_insert",
        "work_restored_records_cov_delete",
        "work_restored_records_cov_update",
        "work_restored_objects_cov_after_insert",
        "work_restored_objects_cov_after_update",
        "work_restored_objects_cov_after_delete",
    ];
    let count_retired = |conn: &Connection| -> i64 {
        conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master
             WHERE name IN (
                 'work_restored_coverage',
                 'work_restored_binding_state',
                 'work_restored_records_cov_insert',
                 'work_restored_records_cov_delete',
                 'work_restored_records_cov_update',
                 'work_restored_objects_cov_after_insert',
                 'work_restored_objects_cov_after_update',
                 'work_restored_objects_cov_after_delete'
             )",
            [],
            |row| row.get(0),
        )
        .expect("count retired objects")
    };
    {
        let conn = Connection::open(&database).expect("inspect fresh store");
        assert_eq!(
            count_retired(&conn),
            0,
            "fresh schema must not create retired restored-coverage tables or triggers"
        );

        // Simulate a pre-retirement store that still carries the retired tables (populated)
        // and all 6 retired triggers.
        let record_ids: Vec<(i64, String)> = conn
            .prepare(
                "SELECT generation_index, record_id FROM work_restored_records
                 WHERE work_id = ?1 ORDER BY generation_index",
            )
            .expect("prepare restored records")
            .query_map([work_id.0.to_string()], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .expect("query restored records")
            .collect::<Result<Vec<_>, _>>()
            .expect("collect restored records");
        assert_eq!(record_ids.len(), 2);
        conn.execute_batch(
            "CREATE TABLE work_restored_coverage (
                 work_id TEXT PRIMARY KEY REFERENCES work_items(work_id) ON DELETE CASCADE,
                 row_count INTEGER NOT NULL CHECK(row_count >= 0),
                 valid_binding_count INTEGER NOT NULL CHECK(valid_binding_count >= 0)
             ) STRICT, WITHOUT ROWID;
             CREATE TABLE work_restored_binding_state (
                 work_id TEXT NOT NULL REFERENCES work_items(work_id) ON DELETE CASCADE,
                 generation_index INTEGER NOT NULL CHECK(generation_index >= 0),
                 record_id TEXT NOT NULL UNIQUE,
                 is_valid INTEGER NOT NULL CHECK(is_valid IN (0, 1)),
                 PRIMARY KEY(work_id, generation_index)
             ) STRICT, WITHOUT ROWID;
             CREATE TRIGGER work_restored_records_cov_insert AFTER INSERT ON work_restored_records BEGIN SELECT 1; END;
             CREATE TRIGGER work_restored_records_cov_delete AFTER DELETE ON work_restored_records BEGIN SELECT 1; END;
             CREATE TRIGGER work_restored_records_cov_update AFTER UPDATE ON work_restored_records BEGIN SELECT 1; END;
             CREATE TRIGGER work_restored_objects_cov_after_insert AFTER INSERT ON objects BEGIN SELECT 1; END;
             CREATE TRIGGER work_restored_objects_cov_after_update AFTER UPDATE ON objects BEGIN SELECT 1; END;
             CREATE TRIGGER work_restored_objects_cov_after_delete AFTER DELETE ON objects BEGIN SELECT 1; END;",
        )
        .expect("inject legacy retired restored-coverage objects");
        conn.execute(
            "INSERT INTO work_restored_coverage(work_id, row_count, valid_binding_count)
             VALUES (?1, 2, 2)",
            [work_id.0.to_string()],
        )
        .expect("seed legacy work_restored_coverage row");
        for (gen_idx, record_id) in &record_ids {
            conn.execute(
                "INSERT INTO work_restored_binding_state(work_id, generation_index, record_id, is_valid)
                 VALUES (?1, ?2, ?3, 1)",
                params![work_id.0.to_string(), gen_idx, record_id],
            )
            .expect("seed legacy work_restored_binding_state row");
        }
        assert_eq!(
            count_retired(&conn),
            i64::try_from(retired_names.len()).expect("retired count fits i64")
        );
    }

    let before = {
        let conn = Connection::open(&database).expect("snapshot pre-repair store");
        test_database_shape_snapshot(&conn).expect("snapshot")
    };
    let open_err = SqliteStore::open(&database)
        .err()
        .expect("ordinary open must refuse store with retired coverage objects");
    assert!(
        matches!(&open_err, StoreError::InvalidWorkProjection(msg) if msg.contains("--repair-projections")),
        "expected projection-repair refusal on open, got: {open_err}"
    );
    let readiness_err = SqliteStore::readiness(&database, None)
        .expect_err("readiness must refuse store with retired coverage objects");
    assert!(
        matches!(&readiness_err, StoreError::InvalidWorkProjection(msg) if msg.contains("--repair-projections")),
        "expected projection-repair refusal on readiness, got: {readiness_err}"
    );
    {
        let conn = Connection::open(&database).expect("verify unmutated after refusal");
        assert_eq!(
            test_database_shape_snapshot(&conn).expect("after snapshot"),
            before,
            "refused open/readiness must not mutate the database"
        );
    }

    // Migration export/import must succeed directly from an unrepaired pre-retirement store.
    let pre_repair_bundle = directory.path().join("pre-repair-migration.json");
    let imported_from_legacy_db = directory.path().join("imported-from-legacy.sqlite3");
    let legacy_export = crate::storage::migration::export_json(&database, &pre_repair_bundle)
        .expect("migration export must accept pre-retirement tables and triggers");
    for name in retired_names {
        assert!(
            legacy_export
                .left_out
                .iter()
                .any(|entry| entry.name == name),
            "pre-retirement export must classify {name} as left_out: {:?}",
            legacy_export.left_out
        );
    }
    crate::storage::migration::import_json(&pre_repair_bundle, &imported_from_legacy_db)
        .expect("migration import must accept pre-retirement export bundle");
    let imported_from_legacy =
        SqliteStore::open(&imported_from_legacy_db).expect("open store imported from legacy");
    assert_eq!(count_retired(&imported_from_legacy.connection), 0);
    assert!(
        imported_from_legacy
            .verify_all()
            .expect("doctor on store imported from legacy")
            .is_healthy()
    );
    assert_eq!(
        imported_from_legacy
            .work_restored_records(work_id)
            .expect("restored records imported from legacy")
            .len(),
        2
    );
    drop(imported_from_legacy);

    // Migration import must also accept a bundle exported by the parent build where the retired
    // tables appeared in `left_out` with the ordinary rebuilt-projection reason.
    let parent_bundle = directory.path().join("parent-build-migration.json");
    let raw_bundle = std::fs::read_to_string(&pre_repair_bundle).expect("read pre-repair bundle");
    let (header_line, rest) = raw_bundle
        .split_once('\n')
        .expect("NDJSON migration bundle has header line");
    let mut header_json: serde_json::Value =
        serde_json::from_str(header_line).expect("parse migration export header");
    if let Some(left_out) = header_json
        .get_mut("engram_export")
        .and_then(|header| header.get_mut("left_out"))
        .and_then(serde_json::Value::as_array_mut)
    {
        left_out.retain(|entry| {
            let name = entry
                .get("name")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            !name.starts_with("work_restored_records_cov_")
                && !name.starts_with("work_restored_objects_cov_")
        });
        for entry in left_out.iter_mut() {
            let name = entry
                .get("name")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            if name == "work_restored_coverage" || name == "work_restored_binding_state" {
                entry["reason"] = serde_json::Value::String(
                    "rebuilt projection; import starts it empty and repair derives it again".into(),
                );
            }
        }
    }
    let parent_header =
        serde_json::to_string(&header_json).expect("serialize parent-shaped header");
    std::fs::write(&parent_bundle, format!("{parent_header}\n{rest}"))
        .expect("write parent-shaped bundle");
    let imported_from_parent_db = directory.path().join("imported-from-parent.sqlite3");
    crate::storage::migration::import_json(&parent_bundle, &imported_from_parent_db)
        .expect("migration import must accept parent-build export bundle");
    let imported_from_parent =
        SqliteStore::open(&imported_from_parent_db).expect("open store imported from parent");
    assert_eq!(count_retired(&imported_from_parent.connection), 0);
    assert!(
        imported_from_parent
            .verify_all()
            .expect("doctor on store imported from parent")
            .is_healthy()
    );
    assert_eq!(
        imported_from_parent
            .work_restored_records(work_id)
            .expect("restored records imported from parent")
            .len(),
        2
    );
    drop(imported_from_parent);

    // Explicit projection repair must drop all 8 retired objects and restore health.
    let repaired = SqliteStore::repair_rebuildable_projections(&database)
        .expect("projection repair must drop retired tables and triggers");
    assert!(repaired.is_healthy(), "{repaired:?}");
    SqliteStore::readiness(&database, None).expect("repaired store must be ready");

    let reopened = SqliteStore::open(&database).expect("open repaired store");
    assert_eq!(count_retired(&reopened.connection), 0);
    assert!(reopened.verify_all().expect("reopened doctor").is_healthy());
    assert_eq!(
        reopened
            .work_restored_records(work_id)
            .expect("rebuilt restored records")
            .len(),
        2
    );
}

#[test]
fn doctor_verifies_work_restored_records_against_objects_and_projection_repair_rebuilds() {
    let directory = crate::test_support::temp_home().expect("temp directory");
    let database = directory.path().join("restored-doctor-repair.sqlite3");
    let (project, work_id) = seed_two_generation_restored_store(&database);

    // Case 1: Delete generation 0 from work_restored_records (creating a generation gap).
    {
        let store = SqliteStore::open(&database).expect("open store");
        assert_eq!(
            store
                .connection
                .execute(
                    "DELETE FROM work_restored_records WHERE work_id = ?1 AND generation_index = 0",
                    [work_id.0.to_string()],
                )
                .expect("delete generation 0"),
            1
        );
        let report = store.verify_all().expect("doctor gap report");
        assert!(
            !report.is_healthy(),
            "doctor must catch deleted generation 0"
        );
        assert!(
            report
                .invalid_work_records
                .iter()
                .any(|entry| entry.starts_with("work_restored_record:")),
            "expected work_restored_record finding on gap, got: {:?}",
            report.invalid_work_records
        );
    }
    let repaired = SqliteStore::repair_rebuildable_projections(&database)
        .expect("repair deleted generation 0");
    assert!(repaired.is_healthy(), "{repaired:?}");

    // Case 2: Point generation 0 at a non-restored canonical object id in objects.
    {
        let store = SqliteStore::open(&database).expect("open repaired store");
        assert_eq!(
            store
                .work_restored_records(work_id)
                .expect("restored records after gap repair")
                .len(),
            2
        );
        let non_restored_id: String = store
            .connection
            .query_row(
                "SELECT object_id FROM objects WHERE object_kind != 'work_restored_record' LIMIT 1",
                [],
                |row| row.get(0),
            )
            .expect("find non-restored object");
        assert_eq!(
            store
                .connection
                .execute(
                    "UPDATE work_restored_records SET record_id = ?1
                     WHERE work_id = ?2 AND generation_index = 0",
                    params![non_restored_id, work_id.0.to_string()],
                )
                .expect("corrupt record_id binding"),
            1
        );
        let report = store.verify_all().expect("doctor bad-binding report");
        assert!(
            !report.is_healthy(),
            "doctor must catch work_restored_records row bound to non-restored object"
        );
        assert!(
            report
                .invalid_work_records
                .iter()
                .any(|entry| entry.starts_with("work_restored_record:")),
            "expected work_restored_record finding on bad binding, got: {:?}",
            report.invalid_work_records
        );
    }
    let repaired = SqliteStore::repair_rebuildable_projections(&database)
        .expect("repair mismatched record_id binding");
    assert!(repaired.is_healthy(), "{repaired:?}");

    let reopened = SqliteStore::open(&database).expect("reopen after binding repair");
    assert!(reopened.verify_all().expect("final doctor").is_healthy());
    assert_eq!(
        reopened
            .work_restored_records(work_id)
            .expect("restored records after binding repair")
            .len(),
        2
    );
    let exported = reopened
        .export_task_sync_folder(
            &project,
            &crate::task_sync::progress::ExportProfile {
                include_notes: false,
                origin_machine: None,
            },
        )
        .expect("folder capture succeeds without coverage shadow tables");
    assert_eq!(exported.tree.tasks.len(), 1);
    assert_eq!(exported.tree.tasks[0].id, work_id);
    assert_eq!(exported.tree.tasks[0].title, "Restored task rev 2");
}
