mod evidence_partition;
mod verification_applicability;

#[test]
fn cold_schema_failure_after_ddl_rolls_back_before_retry() {
    let directory = crate::test_support::temp_home().unwrap();
    let database = directory.path().join("interrupted-cold-schema.db");
    crate::storage::FAIL_COLD_SCHEMA_AFTER_DDL.set(true);
    assert!(matches!(
        SqliteStore::open(&database),
        Err(StoreError::InvalidControlProjection(reason))
            if reason.contains("injected cold-schema failure")
    ));
    let raw = Connection::open(&database).unwrap();
    let tables: i64 = raw
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(tables, 0, "cold schema DDL escaped its transaction");
    drop(raw);
    let retried = SqliteStore::open(&database).unwrap();
    assert!(retried.verify_all().unwrap().is_healthy());
}

use super::*;
use crate::storage::{
    normalized_schema_definition, schema_object_matches_owner, stored_schema_definitions,
    test_database_shape_snapshot, test_support::*,
};
use crate::*;

use crate::{
    DevelopmentNoopRedactor,
    domain::{NoteVisibility, ProjectId},
};

fn remove_schema_family(connection: &Connection, owner: SchemaOwner, fts_table: &str) {
    connection
        .pragma_update(None, "foreign_keys", false)
        .expect("disable fixture foreign keys");
    drop_schema_object(connection, fts_table).expect("drop family FTS table");
    let mut definitions = stored_schema_definitions(connection)
        .expect("enumerate family schema")
        .into_iter()
        .filter(|definition| schema_object_matches_owner(definition, owner))
        .collect::<Vec<_>>();
    definitions.sort_by_key(|definition| definition.object_type == "table");
    for definition in definitions {
        drop_schema_object(connection, &definition.name).expect("drop family schema object");
    }
    connection
        .pragma_update(None, "foreign_keys", true)
        .expect("restore fixture foreign keys");
}

#[test]
fn schema_reference_normalization_is_whitespace_stable_and_sorted() {
    assert_eq!(
        normalized_schema_definition("CREATE  TABLE sample (\n value TEXT\t)"),
        "CREATE TABLE sample ( value TEXT )"
    );
    let store = SqliteStore::open_in_memory().expect("fresh store");
    let definitions = stored_schema_definitions(&store.connection).expect("schema definitions");
    assert!(definitions.windows(2).all(|pair| {
        (&pair[0].object_type, &pair[0].name) <= (&pair[1].object_type, &pair[1].name)
    }));
}

#[test]
fn centralized_schema_versions_match_fresh_store_projections_and_policy_objects() {
    let mut store = SqliteStore::open_in_memory().expect("fresh store");
    let work_schema: i64 = store
        .connection
        .query_row(
            "SELECT schema_version FROM work_schema_metadata WHERE singleton = 1",
            [],
            |row| row.get(0),
        )
        .expect("work schema projection");
    let control_state_schema: i64 = store
        .connection
        .query_row(
            "SELECT schema_version FROM control_policy_state WHERE singleton = 1",
            [],
            |row| row.get(0),
        )
        .expect("control policy state projection");
    let (_, policy, authority) =
        SqliteStore::load_control_policy_head(&store.connection).expect("active policy");

    assert_eq!(work_schema, crate::schema::WORK_SCHEMA_VERSION);
    assert_eq!(
        control_state_schema,
        crate::schema::CONTROL_POLICY_STATE_SCHEMA_VERSION
    );
    assert_eq!(
        policy.schema_version,
        crate::schema::CONTROL_POLICY_SCHEMA_VERSION
    );
    assert_eq!(
        policy.control_schema_version,
        crate::schema::CONTROL_SCHEMA_VERSION
    );
    assert_eq!(
        authority.schema_version,
        crate::schema::CONTROL_POLICY_AUTHORITY_SCHEMA_VERSION
    );
    let rule_set_column = store
        .connection
        .query_row(
            "SELECT type, \"notnull\" FROM pragma_table_info('work_run_obligations')
             WHERE name = 'rule_set_id'",
            [],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?)),
        )
        .expect("required obligation rule-set column");
    assert_eq!(rule_set_column, ("TEXT".into(), true));
    let rule_set_id = &policy.obligation_rule_set;
    let rule_set = SqliteStore::load_obligation_rule_set_on(&store.connection, rule_set_id)
        .expect("live obligation rule set");
    assert_eq!(
        rule_set.schema_version,
        crate::schema::OBLIGATION_RULE_SET_SCHEMA_VERSION
    );

    let task_id = TaskId::new();
    install_memory_task(&mut store, task_id, &["schema-agent"]);
    let receipt = store
        .insert_historical_memory_fixture(
            &note_request(
                task_id,
                "schema-agent",
                "Fact: live memory schema marker",
                "schema-memory",
                NoteVisibility::Shared,
            ),
            &DevelopmentNoopRedactor,
        )
        .expect("capture live memory");
    let version: MemoryVersion = store
        .get(&receipt.version)
        .expect("load live memory")
        .expect("memory object exists");
    assert_eq!(version.schema_version, crate::schema::SCHEMA_VERSION);
}

#[test]
fn unrecognized_schema_and_corrupt_records_remain_distinct_on_open_and_repair() {
    use crate::storage::StoreOpenRefusalKind;

    for (fixture_sql, expected_kind) in [
        (
            "CREATE INDEX extra_objects_index ON objects(object_kind)",
            StoreOpenRefusalKind::DifferentBuildSchema,
        ),
        (
            "CREATE INDEX work_extra_index ON work_items(priority)",
            StoreOpenRefusalKind::DifferentBuildSchema,
        ),
        (
            "CREATE INDEX object_fts_extra ON objects(object_kind)",
            StoreOpenRefusalKind::DifferentBuildSchema,
        ),
        (
            "CREATE INDEX work_catalog_fts_extra ON work_items(priority)",
            StoreOpenRefusalKind::DifferentBuildSchema,
        ),
        (
            "CREATE TRIGGER object_fts_extra_trigger AFTER INSERT ON objects BEGIN SELECT 1; END",
            StoreOpenRefusalKind::DifferentBuildSchema,
        ),
        (
            "CREATE TABLE work_catalog_fts_extra_table(value TEXT)",
            StoreOpenRefusalKind::DifferentBuildSchema,
        ),
        (
            "UPDATE control_policy_versions SET policy_json = X'7B7D'",
            StoreOpenRefusalKind::CorruptStore,
        ),
    ] {
        assert_open_schema_refusal_without_mutation(fixture_sql, &expected_kind);
    }
}

fn assert_open_schema_refusal_without_mutation(
    fixture_sql: &str,
    expected_kind: &crate::storage::StoreOpenRefusalKind,
) {
    use crate::storage::{StoreOpenRefusalKind, store_open_refusal_kind};

    let directory = crate::test_support::temp_home().unwrap();
    let database = directory.path().join("refusal.db");
    drop(SqliteStore::open(&database).unwrap());
    let connection = Connection::open(&database).unwrap();
    connection.execute_batch(fixture_sql).unwrap();
    let before_shape = test_database_shape_snapshot(&connection).unwrap();
    drop(connection);
    let before_bytes = std::fs::read(&database).unwrap();

    for mode in ["open", "unresolved", "read_only", "repair"] {
        let result = match mode {
            "open" => SqliteStore::open(&database).map(|_| ()),
            "unresolved" => SqliteStore::open_unresolved(&database).map(|_| ()),
            "read_only" => SqliteStore::open_existing_read_only(&database).map(|_| ()),
            "repair" => SqliteStore::repair_rebuildable_projections(&database).map(|_| ()),
            _ => unreachable!(),
        };
        let error = result.expect_err("the fixture must remain refused");
        assert_eq!(
            &store_open_refusal_kind(&error),
            expected_kind,
            "{mode}: {error}"
        );
        if expected_kind == &StoreOpenRefusalKind::DifferentBuildSchema {
            let message = error.to_string();
            assert!(
                message.contains("use the Engram build that owns this store"),
                "{message}"
            );
            for unsafe_advice in [
                "restore",
                "re-initialize",
                "durable state is invalid",
                "invalid data",
            ] {
                assert!(!message.contains(unsafe_advice), "{mode}: {message}");
            }
        }
        assert_eq!(std::fs::read(&database).unwrap(), before_bytes, "{mode}");
        let connection = Connection::open(&database).unwrap();
        assert_eq!(
            test_database_shape_snapshot(&connection).unwrap(),
            before_shape,
            "{mode}"
        );
    }
}

fn schema_object_namespace_collision_fixtures() -> [&'static str; 6] {
    [
        "CREATE TRIGGER object_fts_data AFTER INSERT ON objects BEGIN SELECT 1; END",
        "CREATE TRIGGER work_catalog_fts_data AFTER INSERT ON work_items BEGIN SELECT 1; END",
        "CREATE TRIGGER objects_memory_assertion_version AFTER INSERT ON objects BEGIN SELECT 1; END",
        "CREATE TRIGGER objects_work_event_work_id AFTER INSERT ON objects BEGIN SELECT 1; END",
        "CREATE TRIGGER project_memory_state AFTER INSERT ON objects BEGIN SELECT 1; END",
        "CREATE INDEX work_feed_entries_require_work_id ON work_items(priority)",
    ]
}

#[test]
fn schema_object_namespace_collisions_refuse_on_open_and_repair() {
    for sql in schema_object_namespace_collision_fixtures() {
        assert_open_schema_refusal_without_mutation(
            sql,
            &crate::storage::StoreOpenRefusalKind::DifferentBuildSchema,
        );
    }
}

#[test]
fn missing_work_schema_metadata_refuses_on_open_and_repair() {
    assert_open_schema_refusal_without_mutation(
        "DROP TABLE work_schema_metadata",
        &crate::storage::StoreOpenRefusalKind::DifferentBuildSchema,
    );
}

#[test]
fn orphan_fts_schema_shadows_refuse_on_open_and_repair() {
    for table in ["object_fts", "work_catalog_fts"] {
        for suffix in ["_data", "_idx", "_content", "_docsize", "_config"] {
            for parent in [
                String::new(),
                format!("CREATE TABLE {table}(value TEXT);"),
                format!("CREATE VIEW {table} AS SELECT 'preserved' AS value;"),
            ] {
                let sql = format!(
                    "DROP TABLE {table}; {parent}
                     CREATE TABLE {table}{suffix}(value TEXT);
                     INSERT INTO {table}{suffix} VALUES ('preserved');"
                );
                assert_open_schema_refusal_without_mutation(
                    &sql,
                    &crate::storage::StoreOpenRefusalKind::DifferentBuildSchema,
                );
            }
        }
        assert_open_schema_refusal_without_mutation(
            &format!("DROP TABLE {table}; CREATE VIRTUAL TABLE {table} USING fts5(value);"),
            &crate::storage::StoreOpenRefusalKind::DifferentBuildSchema,
        );
    }
}

#[test]
fn non_table_fts_schema_shadows_refuse_on_open_and_repair() {
    for table in ["object_fts", "work_catalog_fts"] {
        for object in [
            format!("CREATE INDEX {table}_data ON objects(object_kind);"),
            format!("CREATE TRIGGER {table}_data AFTER INSERT ON objects BEGIN SELECT 1; END;"),
            format!("CREATE VIEW {table}_data AS SELECT 'preserved' AS value;"),
        ] {
            assert_open_schema_refusal_without_mutation(
                &format!("DROP TABLE {table}; {object}"),
                &crate::storage::StoreOpenRefusalKind::DifferentBuildSchema,
            );
        }
    }
}

#[test]
fn fts_schema_repair_preserves_owned_rebuild_paths() {
    use crate::storage::{StoreOpenRefusalKind, store_open_refusal_kind};

    for table in ["object_fts", "work_catalog_fts"] {
        for sql in [
            format!("DROP TABLE {table};"),
            format!("DROP TABLE {table}; CREATE TABLE {table}(value TEXT);"),
            format!("ALTER TABLE {table}_content ADD COLUMN unexpected TEXT;"),
        ] {
            let directory = crate::test_support::temp_home().unwrap();
            let database = directory.path().join("repair.db");
            drop(SqliteStore::open(&database).unwrap());
            let connection = Connection::open(&database).unwrap();
            connection.execute_batch(&sql).unwrap();
            let before_shape = test_database_shape_snapshot(&connection).unwrap();
            drop(connection);
            let before_bytes = std::fs::read(&database).unwrap();
            let error = SqliteStore::open(&database)
                .err()
                .expect("explicit repair required");
            assert_eq!(
                store_open_refusal_kind(&error),
                StoreOpenRefusalKind::ProjectionRepairRequired,
                "{sql}: {error}",
            );
            assert_eq!(std::fs::read(&database).unwrap(), before_bytes);
            let connection = Connection::open(&database).unwrap();
            assert_eq!(
                test_database_shape_snapshot(&connection).unwrap(),
                before_shape
            );
            drop(connection);
            let report = SqliteStore::repair_rebuildable_projections(&database).unwrap();
            assert!(report.is_healthy(), "{sql}: {report:?}");
            let store = SqliteStore::open(&database).unwrap();
            assert!(store.verify_all().unwrap().is_healthy());
        }
    }
}

#[test]
fn missing_project_memory_heads_refuses_without_mutation_and_rebuilds_on_repair() {
    use crate::domain::{ActorContext, ProjectId, RememberProjectMemoryRequest, SessionId};
    use crate::storage::{StoreOpenRefusalKind, store_open_refusal_kind};
    use chrono::TimeZone;

    let directory = crate::test_support::temp_home().unwrap();
    let database = directory.path().join("project-memory-cutover.db");
    let project = ProjectId("project-memory-cutover".into());
    let session = SessionId("cutover-session".into());
    let actor = ActorContext {
        actor_id: "cutover-actor".into(),
        actor_kind: "agent".into(),
        reason: "cutover test".into(),
        run_id: None,
        session_id: Some(session.clone()),
        source_tool: None,
        source_skill: None,
        assurance: crate::domain::AssuranceLevel::Asserted,
        provenance_chain: Vec::new(),
    };
    {
        let mut store = SqliteStore::open(&database).unwrap();
        store
            .remember_project_memory(
                &RememberProjectMemoryRequest {
                    project_id: project.clone(),
                    session_id: session.clone(),
                    key: Some("cutover-key".into()),
                    body: "cutover body".into(),
                    actor: actor.clone(),
                    created_at: chrono::Utc.timestamp_millis_opt(1_700_000_000_000).unwrap(),
                    revise: false,
                    expected_revision: None,
                    retiring_target: crate::domain::ProjectMemoryRetiringTargetChange::Keep,
                },
                &crate::DevelopmentNoopRedactor,
            )
            .expect("remember memory before cutover");
    }

    let connection = Connection::open(&database).unwrap();
    connection
        .execute_batch("DROP TABLE project_memory_heads;")
        .unwrap();
    let before_shape = test_database_shape_snapshot(&connection).unwrap();
    drop(connection);
    let before_bytes = std::fs::read(&database).unwrap();

    let error = SqliteStore::open(&database)
        .err()
        .expect("missing project_memory_heads requires explicit repair");
    assert_eq!(
        store_open_refusal_kind(&error),
        StoreOpenRefusalKind::ProjectionRepairRequired,
        "{error}",
    );
    assert_eq!(std::fs::read(&database).unwrap(), before_bytes);
    let connection = Connection::open(&database).unwrap();
    assert_eq!(
        test_database_shape_snapshot(&connection).unwrap(),
        before_shape
    );
    drop(connection);

    let report = SqliteStore::repair_rebuildable_projections(&database).unwrap();
    assert!(report.is_healthy(), "{report:?}");
    let store = SqliteStore::open(&database).unwrap();
    assert!(store.verify_all().unwrap().is_healthy());
    let listed = store
        .project_memories(&project, &session, &actor, None, None)
        .expect("list memories after projection repair");
    assert_eq!(listed.memories.len(), 1);
    assert_eq!(listed.memories[0].key, "cutover-key");
    assert_eq!(listed.memories[0].revision, 1);
    assert_eq!(listed.memories[0].first_line, "cutover body");
}

#[test]
fn declared_core_rebuildable_schema_pairs_match_runtime_reference() {
    let reference = crate::storage::current_schema_reference();
    for &(object_type, name) in crate::storage::CORE_REBUILDABLE_SCHEMA_OBJECTS {
        assert!(
            reference.iter().any(|definition| {
                definition.object_type == object_type && definition.name == name
            }),
            "declared rebuildable {object_type} {name} must exist in the compiled schema",
        );
    }
}

#[test]
fn rebuildable_schema_classification_requires_the_declared_object_type() {
    use crate::storage::{
        SchemaDurability, current_schema_reference, schema_object_matches_durability,
    };

    for definition in current_schema_reference() {
        if !schema_object_matches_durability(definition, SchemaDurability::Rebuildable) {
            continue;
        }
        for other_type in ["table", "index", "trigger", "view"] {
            if other_type == definition.object_type {
                continue;
            }
            let mut collision = definition.clone();
            collision.object_type = other_type.into();
            assert!(
                schema_object_matches_durability(&collision, SchemaDurability::Durable),
                "{} {} must not inherit {} repair eligibility",
                other_type,
                definition.name,
                definition.object_type,
            );
        }
    }
}

#[test]
fn prefixed_unknown_schema_objects_refuse_before_projection_repair() {
    for sql in [
        "CREATE INDEX object_fts_datax ON objects(object_kind)",
        "CREATE INDEX object_ftsx_data ON objects(object_kind)",
        "CREATE INDEX object_fts__data ON objects(object_kind)",
        "CREATE INDEX work_catalog_fts_datax ON work_items(priority)",
        "CREATE INDEX work_catalog_ftsx_data ON work_items(priority)",
        "CREATE INDEX work_catalog_fts__data ON work_items(priority)",
    ] {
        let directory = crate::test_support::temp_home().unwrap();
        let path = directory.path().join("prefixed.db");
        drop(SqliteStore::open(&path).unwrap());
        let connection = Connection::open(&path).unwrap();
        connection.execute_batch(sql).unwrap();
        drop(connection);
        let before = std::fs::read(&path).unwrap();
        let error = SqliteStore::repair_rebuildable_projections(&path).unwrap_err();
        assert_eq!(
            crate::storage::store_open_refusal_kind(&error),
            crate::storage::StoreOpenRefusalKind::DifferentBuildSchema,
            "{sql}: {error}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }
}

#[test]
fn fts_schema_object_matching_accepts_only_declared_shadow_names() {
    for table in ["object_fts", "work_catalog_fts"] {
        for suffix in ["", "_data", "_idx", "_content", "_docsize", "_config"] {
            let name = format!("{table}{suffix}");
            assert!(crate::storage::is_fts_schema_object(&name, table), "{name}");
        }
        for suffix in ["_datax", "x_data", "__data", "_", "_extra"] {
            let name = format!("{table}{suffix}");
            assert!(
                !crate::storage::is_fts_schema_object(&name, table),
                "{name}"
            );
        }
        assert!(!crate::storage::is_fts_schema_object("unrelated", table));
    }
}

#[test]
fn sqlite_name_lookalikes_remain_user_schema_on_open_and_repair() {
    for name in ["sqliteX_extra", "SQLITEX_extra", "sqlite"] {
        for foreign_only in [true, false] {
            let directory = crate::test_support::temp_home().unwrap();
            let path = directory.path().join("lookalike.db");
            if !foreign_only {
                drop(SqliteStore::open(&path).unwrap());
            }
            let connection = Connection::open(&path).unwrap();
            let sql = if foreign_only {
                format!("CREATE TABLE {name}(value TEXT); INSERT INTO {name} VALUES ('preserved')")
            } else {
                format!("CREATE INDEX {name} ON objects(object_kind)")
            };
            connection.execute_batch(&sql).unwrap();
            let before_shape = test_database_shape_snapshot(&connection).unwrap();
            drop(connection);
            let before = std::fs::read(&path).unwrap();
            for mode in ["repair", "read_only", "unresolved", "open"] {
                let result = match mode {
                    "repair" => SqliteStore::repair_rebuildable_projections(&path).map(|_| ()),
                    "read_only" => SqliteStore::open_existing_read_only(&path).map(|_| ()),
                    "unresolved" => SqliteStore::open_unresolved(&path).map(|_| ()),
                    "open" => SqliteStore::open(&path).map(|_| ()),
                    _ => unreachable!(),
                };
                let error = result.expect_err("a user schema name must not be hidden");
                assert!(
                    matches!(error, StoreError::DifferentBuildSchema),
                    "{name}, {mode}, foreign_only={foreign_only}: {error}"
                );
                assert_eq!(std::fs::read(&path).unwrap(), before);
                let connection = Connection::open(&path).unwrap();
                assert_eq!(
                    test_database_shape_snapshot(&connection).unwrap(),
                    before_shape
                );
            }
        }
    }
}

#[test]
fn empty_schema_repair_refuses_without_initialization() {
    for empty_sqlite in [false, true] {
        let directory = crate::test_support::temp_home().unwrap();
        let path = directory.path().join("empty.db");
        std::fs::write(&path, []).unwrap();
        if empty_sqlite {
            let connection = Connection::open(&path).unwrap();
            connection
                .execute_batch("CREATE TABLE transient(value TEXT); DROP TABLE transient;")
                .unwrap();
        }
        let before = std::fs::read(&path).unwrap();
        let error = SqliteStore::repair_rebuildable_projections(&path).unwrap_err();
        assert!(matches!(error, StoreError::StoreNotInitialized), "{error}");
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }
}

#[test]
fn different_build_marker_refuses_without_mutation() {
    let directory = crate::test_support::temp_home().expect("temporary store directory");
    let database = directory.path().join("different-build.db");
    drop(SqliteStore::open(&database).expect("initialize current store"));
    let fixture = Connection::open(&database).expect("open fixture");
    fixture
        .execute(
            "UPDATE work_schema_metadata SET schema_version = ?1 WHERE singleton = 1",
            [crate::schema::WORK_SCHEMA_VERSION + 1],
        )
        .expect("install different-build marker");
    fixture
        .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
        .expect("checkpoint fixture");
    drop(fixture);
    for sidecar in store_sidecars(&database) {
        let _ = std::fs::remove_file(sidecar);
    }

    let before = Connection::open(&database).expect("inspect fixture");
    let before_shape = test_database_shape_snapshot(&before).expect("capture database shape");
    drop(before);
    let before_bytes = std::fs::read(&database).expect("read database bytes");

    let Err(error) = SqliteStore::open(&database) else {
        panic!("different-build marker must refuse");
    };
    assert!(matches!(error, StoreError::DifferentBuildSchema));

    let after = Connection::open(&database).expect("inspect refused fixture");
    let after_shape = test_database_shape_snapshot(&after).expect("capture refused database shape");
    drop(after);
    assert_eq!(after_shape, before_shape);
    assert_eq!(
        std::fs::read(&database).expect("read refused database bytes"),
        before_bytes
    );
}
#[test]
fn store_persists_and_enforces_one_host_path_identity_policy() {
    let directory = crate::test_support::temp_home().expect("temp directory");
    let database = directory.path().join("path-policy.sqlite3");
    let policy = HostPathPolicy {
        case_fold_paths: false,
        windows_alias_rules: false,
    };
    drop(
        SqliteStore::open_with_host_path_policy(&database, policy)
            .expect("bind explicit path policy"),
    );
    drop(SqliteStore::open_with_host_path_policy(&database, policy).expect("same policy reopens"));
    let mismatch = SqliteStore::open_with_host_path_policy(
        &database,
        HostPathPolicy {
            case_fold_paths: true,
            windows_alias_rules: true,
        },
    );
    assert!(matches!(mismatch, Err(StoreError::InvalidHostContext(_))));

    let recovery_database = directory.path().join("path-policy-recovery.sqlite3");
    drop(
        SqliteStore::open_with_host_path_policy(&recovery_database, policy)
            .expect("initialize recoverable policy store"),
    );
    let recovery = Connection::open(&recovery_database).expect("recovery connection");
    recovery
        .execute("DELETE FROM control_host_path_policy", [])
        .expect("simulate crash after table creation");
    drop(recovery);
    drop(
        SqliteStore::open_with_host_path_policy(&recovery_database, policy)
            .expect("empty policy table is rebound atomically"),
    );
}

#[test]
fn host_path_policy_open_refusal_never_advises_reinitializing_in_place() {
    use crate::storage::{StoreOpenRefusalKind, store_open_refusal_kind};

    let directory = crate::test_support::temp_home().expect("temp directory");

    for recorded_case_fold in [false, true] {
        let recorded = HostPathPolicy {
            case_fold_paths: recorded_case_fold,
            windows_alias_rules: false,
        };
        let requested = HostPathPolicy {
            case_fold_paths: !recorded_case_fold,
            windows_alias_rules: false,
        };
        let stored_flag = if recorded_case_fold {
            "case_fold"
        } else {
            "case_sensitive"
        };
        let case_database = directory
            .path()
            .join(format!("case-mismatch-{stored_flag}.sqlite3"));
        drop(
            SqliteStore::open_with_host_path_policy(&case_database, recorded)
                .expect("bind recorded case policy"),
        );
        let case_before = std::fs::read(&case_database).expect("case bytes before");
        let case_error = SqliteStore::open_with_host_path_policy(&case_database, requested)
            .err()
            .expect("case-only mismatch");
        let case_message = case_error.to_string();
        assert_eq!(
            store_open_refusal_kind(&case_error),
            StoreOpenRefusalKind::PathPolicy {
                recorded: describe_host_path_policy(recorded),
                requested: describe_host_path_policy(requested),
            }
        );
        assert!(
            case_message.contains("); if the project moved "),
            "{stored_flag}: {case_message}"
        );
        assert!(
            case_message.contains(&format!("use --host-path-policy {stored_flag}")),
            "{stored_flag}: {case_message}"
        );
        assert!(
            !case_message.contains("re-initialize") && !case_message.contains("reinitialize"),
            "{stored_flag}: {case_message}"
        );
        assert!(
            !case_message.contains("new location"),
            "{stored_flag}: {case_message}"
        );
        assert_eq!(
            std::fs::read(&case_database).expect("case bytes after"),
            case_before
        );
    }

    let recorded = HostPathPolicy {
        case_fold_paths: false,
        windows_alias_rules: false,
    };
    let alias_database = directory.path().join("alias-mismatch.sqlite3");
    drop(
        SqliteStore::open_with_host_path_policy(&alias_database, recorded)
            .expect("bind recorded alias policy"),
    );
    let alias_before = std::fs::read(&alias_database).expect("alias bytes before");
    let alias_requested = HostPathPolicy {
        case_fold_paths: false,
        windows_alias_rules: true,
    };
    let alias_error = SqliteStore::open_with_host_path_policy(&alias_database, alias_requested)
        .err()
        .expect("alias mismatch");
    let alias_message = alias_error.to_string();
    assert_eq!(
        store_open_refusal_kind(&alias_error),
        StoreOpenRefusalKind::PathPolicy {
            recorded: describe_host_path_policy(recorded),
            requested: describe_host_path_policy(alias_requested),
        }
    );
    assert!(
        alias_message.contains("); if the project moved "),
        "{alias_message}"
    );
    assert!(
        alias_message.contains("host compatible with the recorded alias rules"),
        "{alias_message}"
    );
    assert!(
        alias_message.contains("fresh store at a new location"),
        "{alias_message}"
    );
    assert!(
        !alias_message.contains("--host-path-policy"),
        "{alias_message}"
    );
    assert!(
        !alias_message.contains("re-initialize") && !alias_message.contains("reinitialize"),
        "{alias_message}"
    );
    assert_eq!(
        std::fs::read(&alias_database).expect("alias bytes after"),
        alias_before
    );
}

#[test]
fn backup_copies_a_live_store_and_verifies_the_copy() {
    let directory = crate::test_support::temp_home().expect("temp directory");
    let database = directory.path().join("live.sqlite3");
    let mut store = SqliteStore::open(&database).expect("live store");
    let project = ProjectId("backup-project".into());
    let session = SessionId("backup-session".into());
    let task = store
        .historical_task_scope(&project, "dummy:BACKUP-1", "Backup fixture", &session)
        .expect("fixture task")
        .task_id;
    let copy = directory.path().join("backups").join("copy.sqlite3");
    let manifest = store.backup_to(&copy).expect("backup");
    assert_eq!(manifest.path, copy);
    assert!(manifest.checked_objects > 0);
    assert_eq!(manifest.file_sha256.len(), 64);
    assert_eq!(
        manifest.file_bytes,
        std::fs::metadata(&copy).expect("copy metadata").len()
    );
    let reverified = SqliteStore::verify_backup(&copy).expect("verify the copy again");
    assert_eq!(reverified.file_sha256, manifest.file_sha256);
    assert_eq!(reverified.checked_objects, manifest.checked_objects);
    // The copy is a complete store: it opens and answers on its own.
    let restored = SqliteStore::open(&copy).expect("open the copy");
    let copied: (String, String, String) = restored
        .connection
        .query_row(
            "SELECT project_id, external_ref, title FROM control_anchors WHERE task_id = ?1",
            [task.0.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        copied,
        (project.0, "dummy:BACKUP-1".into(), "Backup fixture".into())
    );
    // An existing target is never overwritten.
    assert!(matches!(
        store.backup_to(&copy),
        Err(StoreError::InvalidWork(_))
    ));
}

#[test]
fn unresolved_path_identity_refuses_paths_but_not_logical_subjects() {
    let store =
        SqliteStore::open_in_memory_with_host_path_identity(None).expect("unresolved store");
    assert_eq!(store.host_path_identity(), None);
    let path = crate::domain::ResourceSubject::Path {
        project_id: ProjectId("project-a".into()),
        segments: vec!["src".into()],
        coverage: crate::domain::ResourceCoverage::Tree,
    };
    assert!(matches!(
        store.path_policy_for(&path),
        Err(StoreError::HostPathIdentityUnresolved)
    ));
    let logical = crate::domain::ResourceSubject::Logical {
        namespace: "engram".into(),
        segments: vec!["report".into()],
        coverage: crate::domain::ResourceCoverage::Exact,
    };
    assert!(store.path_policy_for(&logical).is_ok());
    // A persisted policy is still binding for a later resolved opener,
    // while an unresolved opener may read the same store.
    let directory = crate::test_support::temp_home().expect("temp directory");
    let database = directory.path().join("identity.sqlite3");
    let folded = HostPathPolicy {
        case_fold_paths: true,
        windows_alias_rules: false,
    };
    drop(SqliteStore::open_with_host_path_policy(&database, folded).expect("bind folded"));
    let reader = SqliteStore::open_unresolved(&database).expect("unresolved opener reads");
    assert_eq!(
        reader.stored_host_path_policy().expect("stored policy"),
        Some(folded)
    );
    assert!(matches!(
        SqliteStore::open_with_host_path_policy(
            &database,
            HostPathPolicy {
                case_fold_paths: false,
                windows_alias_rules: false,
            },
        ),
        Err(StoreError::InvalidHostContext(_))
    ));
}

#[test]
fn case_aliases_normalize_only_under_a_folding_policy() {
    for case_fold_paths in [true, false] {
        let policy = HostPathPolicy {
            case_fold_paths,
            windows_alias_rules: false,
        };
        let lower = crate::domain::ResourceSubject::Path {
            project_id: ProjectId("project-a".into()),
            segments: vec!["src".into(), "Main.rs".into()],
            coverage: crate::domain::ResourceCoverage::Exact,
        };
        let upper = crate::domain::ResourceSubject::Path {
            project_id: ProjectId("project-a".into()),
            segments: vec!["SRC".into(), "main.RS".into()],
            coverage: crate::domain::ResourceCoverage::Exact,
        };
        let project = ProjectId("project-a".into());
        assert_eq!(
            lower.normalized_for_project_with_policy(&project, policy)
                == upper.normalized_for_project_with_policy(&project, policy),
            case_fold_paths
        );
    }
}

#[test]
fn verify_backup_touches_nothing_and_backups_never_replace() {
    let directory = crate::test_support::temp_home().expect("temp directory");
    let missing = directory.path().join("absent.sqlite3");
    assert!(matches!(
        SqliteStore::verify_backup(&missing),
        Err(StoreError::InvalidWork(_))
    ));
    assert!(!missing.exists(), "verification must not create a store");

    let database = directory.path().join("live.sqlite3");
    let store = SqliteStore::open(&database).expect("live store");
    let target = directory.path().join("copies").join("one.sqlite3");
    let first = store.backup_to(&target).expect("first backup");
    let second = store.backup_to(&target);
    assert!(matches!(second, Err(StoreError::InvalidWork(_))));
    assert_eq!(
        SqliteStore::verify_backup(&target)
            .expect("the published copy is untouched")
            .file_sha256,
        first.file_sha256
    );
    let leftovers = std::fs::read_dir(target.parent().expect("copies directory"))
        .expect("list copies")
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
        .count();
    assert_eq!(leftovers, 0, "staged files never survive a refusal");
}

fn take_schema_inventory_counts() -> (usize, usize) {
    (
        crate::storage::SCHEMA_INVENTORY_READS.replace(0),
        crate::storage::SCHEMA_INVENTORY_COMPARISONS.replace(0),
    )
}

#[test]
fn current_store_reopens_through_a_read_only_connection() {
    let directory = crate::test_support::temp_home().expect("temporary store directory");
    let database = directory.path().join("engram.db");
    drop(SqliteStore::open(&database).expect("initialize current store"));
    let connection =
        Connection::open_with_flags(&database, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .expect("open read-only SQLite connection");
    take_schema_inventory_counts();
    SqliteStore::from_connection(connection, Some(HostPathPolicy::host_default()))
        .expect("current schema opens without a write transaction");
    assert_eq!(take_schema_inventory_counts(), (1, 1));
}

#[test]
fn work_schema_recheck_observes_marker_and_ddl_changes_between_snapshots() {
    let mut store = SqliteStore::open_in_memory_with_host_path_identity(None).unwrap();
    let connection = &mut store.connection;
    let cookie = schema_cookie(connection).unwrap();
    let version = crate::schema::WORK_SCHEMA_VERSION;
    let policy = Some(HostPathPolicy::host_default());
    let set_marker = |connection: &Connection, value: i64| {
        connection
            .execute(
                "UPDATE work_schema_metadata SET schema_version = ?1 WHERE singleton = 1",
                [value],
            )
            .unwrap();
    };

    set_marker(connection, version + 1);
    assert_eq!(schema_cookie(connection).unwrap(), cookie);
    assert!(matches!(
        SqliteStore::finish_existing_open(connection, policy, Some(cookie)),
        Err(StoreError::DifferentBuildSchema)
    ));
    assert_eq!(
        SqliteStore::stored_host_path_policy_on(connection).unwrap(),
        None
    );

    set_marker(connection, version);
    connection
        .execute_batch("DROP INDEX work_items_ready")
        .unwrap();
    assert!(matches!(
        SqliteStore::finish_existing_open(connection, policy, Some(cookie)),
        Err(StoreError::InvalidWorkProjection(_))
    ));
    assert_eq!(
        SqliteStore::stored_host_path_policy_on(connection).unwrap(),
        None
    );
}

#[test]
fn explicit_projection_repair_rebuilds_missing_core_index_and_fts() {
    let directory = crate::test_support::temp_home().expect("temporary store directory");
    let database = directory.path().join("engram.db");
    drop(SqliteStore::open(&database).expect("initialize current store"));
    let fixture = Connection::open(&database).expect("open projection fixture");
    fixture
        .execute_batch(
            "DROP INDEX memory_heads_scope;
             CREATE INDEX memory_heads_scope ON memory_heads(memory_id);
             DROP INDEX objects_project_memory_key;
             CREATE INDEX objects_project_memory_key ON objects(object_id);
             DROP TABLE project_memory_advertisements;
             CREATE TABLE project_memory_advertisements (
                 project_id TEXT PRIMARY KEY
             ) STRICT;
             INSERT INTO project_memory_advertisements (project_id)
             VALUES ('discarded-advisory-ack');
             DROP TABLE project_memory_state;
             CREATE TABLE project_memory_state (
                 project_id TEXT PRIMARY KEY
             ) STRICT;
             DROP TABLE object_fts;
             CREATE TABLE object_fts (
                 object_id TEXT,
                 title TEXT,
                 body TEXT
             ) STRICT;",
        )
        .expect("replace rebuildable core projections with wrong definitions");
    drop(fixture);

    let Err(error) = SqliteStore::open(&database) else {
        panic!("ordinary open must refuse");
    };
    assert!(
        matches!(error, StoreError::InvalidControlProjection(message) if message.contains("--repair-projections")),
        "ordinary open should direct the operator to explicit repair"
    );
    let refused = Connection::open(&database).expect("inspect refused schema");
    assert_eq!(
        refused
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE name IN (
                     'memory_heads_scope', 'objects_project_memory_key',
                     'project_memory_advertisements', 'project_memory_state',
                     'object_fts'
                 )",
                [],
                |row| row.get::<_, i64>(0),
            )
            .expect("count missing projections"),
        5,
        "ordinary open must preserve the wrong definitions"
    );
    drop(refused);

    let report = SqliteStore::repair_rebuildable_projections(&database)
        .expect("explicitly repair core projections");
    assert!(report.is_healthy(), "{report:?}");
    let reopened = SqliteStore::open(&database).expect("open repaired schema");
    for object in [
        "memory_heads_scope",
        "objects_project_memory_key",
        "project_memory_advertisements",
        "project_memory_state",
        "object_fts",
    ] {
        assert!(
            reopened
                .connection
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name = ?1)",
                    [object],
                    |row| row.get::<_, bool>(0),
                )
                .expect("inspect repaired object"),
            "missing repaired object {object}"
        );
    }
    assert_eq!(
        reopened
            .connection
            .query_row(
                "SELECT COUNT(*) FROM project_memory_advertisements",
                [],
                |row| row.get::<_, i64>(0),
            )
            .expect("count discarded advertisement acknowledgements"),
        0,
        "explicit repair intentionally permits one advisory reannouncement"
    );
}

#[test]
fn missing_core_durable_table_is_named_and_never_recreated() {
    let directory = crate::test_support::temp_home().expect("temporary store directory");
    let database = directory.path().join("engram.db");
    drop(SqliteStore::open(&database).expect("initialize current store"));
    let fixture = Connection::open(&database).expect("open durable corruption fixture");
    fixture
        .execute_batch("DROP TABLE control_connections")
        .expect("drop durable host-connection table");
    let before = test_database_shape_snapshot(&fixture).expect("snapshot damaged store");
    drop(fixture);

    for operation in [
        SqliteStore::open(&database).map(|_| ()),
        SqliteStore::repair_rebuildable_projections(&database).map(|_| ()),
    ] {
        let error = operation.expect_err("durable corruption must be refused");
        assert!(
            matches!(&error, StoreError::DifferentBuildSchema),
            "unexpected durable-schema diagnostic: {error}"
        );
    }
    let after = Connection::open(&database).expect("inspect refused durable corruption");
    assert_eq!(
        test_database_shape_snapshot(&after).expect("snapshot refused store"),
        before,
        "open and explicit projection repair must leave durable corruption unchanged"
    );
}

#[test]
fn complete_schema_family_loss_is_refused_without_mutation() {
    for (owner, fts_table) in [
        (SchemaOwner::Core, "object_fts"),
        (SchemaOwner::Work, "work_catalog_fts"),
    ] {
        let directory = crate::test_support::temp_home().expect("temporary store directory");
        let database = directory.path().join("engram.db");
        drop(SqliteStore::open(&database).expect("initialize current store"));
        let fixture = Connection::open(&database).expect("open family-loss fixture");
        remove_schema_family(&fixture, owner, fts_table);
        let before = test_database_shape_snapshot(&fixture).expect("snapshot damaged store");
        drop(fixture);

        for operation in [
            SqliteStore::open(&database).map(|_| ()),
            SqliteStore::repair_rebuildable_projections(&database).map(|_| ()),
        ] {
            let error = operation.expect_err("complete schema-family loss must be refused");
            assert!(
                matches!(&error, StoreError::DifferentBuildSchema),
                "unexpected family-loss diagnostic: {error}"
            );
        }
        let after = Connection::open(&database).expect("inspect refused family loss");
        assert_eq!(
            test_database_shape_snapshot(&after).expect("snapshot refused family loss"),
            before,
            "ordinary open and repair must not recreate a lost schema family"
        );
    }
}

#[test]
fn same_name_wrong_core_table_definition_is_refused_without_mutation() {
    let directory = crate::test_support::temp_home().expect("temporary store directory");
    let database = directory.path().join("engram.db");
    drop(SqliteStore::open(&database).expect("initialize current store"));
    let fixture = Connection::open(&database).expect("open durable definition fixture");
    fixture
        .execute_batch(
            "PRAGMA foreign_keys = OFF;
             ALTER TABLE note_intents RENAME TO note_intents_old;
             CREATE TABLE note_intents (
                 idempotency_key TEXT PRIMARY KEY,
                 request_hash TEXT NOT NULL,
                 receipt_json BLOB
             ) STRICT;
             DROP TABLE note_intents_old;
             PRAGMA foreign_keys = ON;",
        )
        .expect("replace durable table with a weaker same-name definition");
    let before = test_database_shape_snapshot(&fixture).expect("snapshot malformed schema");
    drop(fixture);

    for operation in [
        SqliteStore::open(&database).map(|_| ()),
        SqliteStore::repair_rebuildable_projections(&database).map(|_| ()),
    ] {
        let error = operation.expect_err("wrong durable definition must be refused");
        assert!(
            matches!(&error, StoreError::DifferentBuildSchema),
            "unexpected exact-schema diagnostic: {error}"
        );
    }
    let after = Connection::open(&database).expect("inspect refused schema");
    assert_eq!(
        test_database_shape_snapshot(&after).expect("snapshot refused schema"),
        before,
        "open and explicit projection repair must not rewrite durable definitions"
    );
}

#[test]
fn explicit_projection_repair_rebuilds_existing_object_fts_content() {
    let directory = crate::test_support::temp_home().expect("temporary store directory");
    let database = directory.path().join("engram.db");
    let mut store = SqliteStore::open(&database).expect("initialize current store");
    let task_id = TaskId::new();
    install_memory_task(&mut store, task_id, &["fts-agent"]);
    let receipt = store
        .insert_historical_memory_fixture(
            &note_request(
                task_id,
                "fts-agent",
                "Fact: repairable memory full text content",
                "fts-content",
                NoteVisibility::Shared,
            ),
            &DevelopmentNoopRedactor,
        )
        .expect("capture indexed memory");
    store
        .connection
        .execute("DELETE FROM object_fts", [])
        .expect("drift existing object FTS content");
    let corrupt = store.verify_all().expect("diagnose drifted object FTS");
    assert!(
        corrupt
            .invalid_objects
            .iter()
            .any(|record| record.starts_with("object_fts:")),
        "object FTS drift should be visible: {corrupt:?}"
    );
    drop(store);

    let repaired = SqliteStore::repair_rebuildable_projections(&database)
        .expect("repair existing object FTS content");
    assert!(repaired.is_healthy(), "{repaired:?}");
    let reopened = SqliteStore::open(&database).expect("reopen repaired store");
    assert_eq!(
        reopened
            .connection
            .query_row(
                "SELECT COUNT(*) FROM object_fts WHERE object_id = ?1",
                [receipt.version.as_str()],
                |row| row.get::<_, i64>(0),
            )
            .expect("repaired object FTS row"),
        1
    );
    reopened
        .connection
        .execute(
            "UPDATE memory_heads SET title = 'tampered durable title'
             WHERE version_id = ?1",
            [receipt.version.as_str()],
        )
        .expect("corrupt durable memory-head projection");
    let corrupt_head = reopened.verify_all().expect("diagnose durable head drift");
    assert!(
        corrupt_head
            .invalid_objects
            .iter()
            .any(|record| record.starts_with("memory_head:")),
        "durable memory-head drift should be visible: {corrupt_head:?}"
    );
    let before = test_database_shape_snapshot(&reopened.connection)
        .expect("snapshot corrupt durable memory head");
    drop(reopened);
    let error = SqliteStore::repair_rebuildable_projections(&database)
        .expect_err("repair must refuse an unverified durable memory head");
    assert!(
        matches!(&error, StoreError::InvalidMemoryProjection(message) if message.contains("durable memory heads are invalid")),
        "unexpected durable-head refusal: {error}"
    );
    let after = Connection::open(&database).expect("inspect refused durable memory head");
    assert_eq!(
        test_database_shape_snapshot(&after).expect("snapshot after durable-head refusal"),
        before,
        "projection repair must not mutate a corrupt durable memory head"
    );
}

#[test]
fn warm_open_skips_the_writer_lock_but_a_needed_binding_escalates() {
    let directory = crate::test_support::temp_home().expect("temporary store directory");
    let database = directory.path().join("engram.db");
    drop(SqliteStore::open(&database).expect("initialize current store"));

    let mut blocker = Connection::open(&database).expect("open blocking connection");
    let blocking_transaction = blocker
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .expect("hold the SQLite writer slot");
    let current = Connection::open(&database).expect("open current-store connection");
    take_schema_inventory_counts();
    drop(
        SqliteStore::from_connection_with_lock_wait(
            current,
            Some(HostPathPolicy::host_default()),
            super::LockWait::Timeout(Duration::from_millis(25)),
            super::ProtocolRetry::UntilWaitEnds,
        )
        .expect("a current warm open remains read-only while another writer is active"),
    );
    assert_eq!(take_schema_inventory_counts(), (1, 1));
    blocking_transaction
        .rollback()
        .expect("release the SQLite writer slot");

    let repair = Connection::open(&database).expect("open repair fixture connection");
    repair
        .execute("DELETE FROM control_host_path_policy", [])
        .expect("remove the recoverable empty-store path binding");
    drop(repair);

    let mut blocker = Connection::open(&database).expect("reopen blocking connection");
    let blocking_transaction = blocker
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .expect("hold the writer slot across the repair attempt");
    let candidate = Connection::open(&database).expect("open repair candidate connection");
    let result = SqliteStore::from_connection_with_lock_wait(
        candidate,
        Some(HostPathPolicy::host_default()),
        super::LockWait::Timeout(Duration::from_millis(25)),
        super::ProtocolRetry::UntilWaitEnds,
    );
    let Err(StoreError::Sqlite(error)) = result else {
        panic!("a required path-policy binding must contend for the writer slot");
    };
    assert!(matches!(
        error.sqlite_error_code(),
        Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked)
    ));
    blocking_transaction
        .rollback()
        .expect("release the writer slot after the negative probe");
    drop(blocker);

    drop(SqliteStore::open(&database).expect("retry and persist the required binding"));
}

#[test]
fn in_memory_template_matches_cold_open_and_mints_distinct_policy_identities() {
    let identities = [
        None,
        Some(HostPathPolicy {
            case_fold_paths: false,
            windows_alias_rules: false,
        }),
        Some(HostPathPolicy {
            case_fold_paths: true,
            windows_alias_rules: true,
        }),
    ];
    for identity in identities {
        let hits_before_cold = SqliteStore::in_memory_template_hits();
        let cold = SqliteStore::open_in_memory_cold(identity).expect("cold in-memory store");
        assert_eq!(
            SqliteStore::in_memory_template_hits(),
            hits_before_cold,
            "cold open must not use the in-memory template path"
        );
        let first = SqliteStore::open_in_memory_with_host_path_identity(identity)
            .expect("first templated in-memory store");
        assert_eq!(
            SqliteStore::in_memory_template_hits(),
            hits_before_cold + 1,
            "first public in-memory open must take the template fast path"
        );
        let second = SqliteStore::open_in_memory_with_host_path_identity(identity)
            .expect("second templated in-memory store");
        assert_eq!(
            SqliteStore::in_memory_template_hits(),
            hits_before_cold + 2,
            "second public in-memory open must take the template fast path"
        );

        assert_eq!(
            stored_schema_definitions(&first.connection).unwrap(),
            stored_schema_definitions(&cold.connection).unwrap()
        );
        assert_eq!(first.host_path_identity(), cold.host_path_identity());
        assert_eq!(
            first.stored_host_path_policy().unwrap(),
            cold.stored_host_path_policy().unwrap()
        );
        assert_eq!(first.work_schema_version(), cold.work_schema_version());
        for pragma in [
            "PRAGMA foreign_keys",
            "PRAGMA main.cache_size",
            "PRAGMA synchronous",
        ] {
            let actual: i64 = first
                .connection
                .query_row(pragma, [], |row| row.get(0))
                .unwrap();
            let expected: i64 = cold
                .connection
                .query_row(pragma, [], |row| row.get(0))
                .unwrap();
            assert_eq!(actual, expected, "{pragma} differs from cold open");
        }
        let actual_journal: String = first
            .connection
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .unwrap();
        let expected_journal: String = cold
            .connection
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .unwrap();
        assert_eq!(actual_journal, expected_journal);
        let non_minted_shape = |connection: &Connection| {
            let mut snapshot = test_database_shape_snapshot(connection).unwrap();
            snapshot.rows.retain(|(table, _)| {
                !matches!(
                    table.as_str(),
                    "objects" | "control_policy_versions" | "control_policy_state"
                )
            });
            snapshot
        };
        assert_eq!(
            non_minted_shape(&first.connection),
            non_minted_shape(&cold.connection),
            "templated store non-policy table state differs from cold open"
        );
        assert!(first.verify_all().unwrap().is_healthy());
        assert!(second.verify_all().unwrap().is_healthy());

        let (first_head, _, _) = SqliteStore::load_control_policy_head(&first.connection).unwrap();
        let (second_head, _, _) =
            SqliteStore::load_control_policy_head(&second.connection).unwrap();
        assert_ne!(
            first_head.policy_id, second_head.policy_id,
            "cloned in-memory stores must mint distinct initial policy ObjectIds"
        );
        assert_ne!(
            first_head.authority_id, second_head.authority_id,
            "cloned in-memory stores must mint distinct initial authority ObjectIds"
        );
    }

    // Active cold-open hooks must bypass the template fast path.
    let hits_before_hook = SqliteStore::in_memory_template_hits();
    crate::storage::FAIL_COLD_SCHEMA_AFTER_DDL.set(true);
    assert!(matches!(
        SqliteStore::open_in_memory(),
        Err(StoreError::InvalidControlProjection(reason))
            if reason.contains("injected cold-schema failure")
    ));
    assert_eq!(
        SqliteStore::in_memory_template_hits(),
        hits_before_hook,
        "injected cold-open hook must bypass the template fast path"
    );
}

#[test]
fn bundled_sqlite_disables_global_memstatus_and_memory_management_mutexes() {
    let connection = Connection::open_in_memory().expect("in-memory connection");
    let mut statement = connection
        .prepare("PRAGMA compile_options")
        .expect("prepare compile_options");
    let options: Vec<String> = statement
        .query_map([], |row| row.get::<_, String>(0))
        .expect("query compile_options")
        .collect::<Result<Vec<_>, _>>()
        .expect("collect compile_options");
    assert!(
        options.iter().any(|option| option == "DEFAULT_MEMSTATUS=0"),
        "expected DEFAULT_MEMSTATUS=0 in SQLite compile_options; got {options:?}"
    );
    assert!(
        !options
            .iter()
            .any(|option| option == "ENABLE_MEMORY_MANAGEMENT"),
        "expected ENABLE_MEMORY_MANAGEMENT to be disabled in SQLite compile_options; got {options:?}"
    );
    assert!(
        options.iter().any(|option| option == "THREADSAFE=1"),
        "expected THREADSAFE=1 in SQLite compile_options; got {options:?}"
    );
}

#[test]
fn static_schema_reference_matches_fresh_store_without_in_memory_open() {
    let directory = crate::test_support::temp_home().expect("temp directory");
    let database = directory.path().join("static-schema-ref.db");
    drop(SqliteStore::open(&database).expect("initialize store"));

    // Exercise the `OnceLock::get_or_init` initializer (`from_static`) directly
    // so this assertion does not depend on process-wide cache initialization
    // order, alongside warm on-disk opens.
    crate::storage::reset_in_memory_cold_open_count();
    let built = crate::storage::SchemaReference::from_static();
    let current = crate::storage::current_schema_reference();
    let running = crate::storage::running_schema_reference().expect("running schema reference");
    drop(SqliteStore::open(&database).expect("reopen existing store"));
    drop(SqliteStore::open_existing_read_only(&database).expect("reopen existing store read-only"));
    assert_eq!(
        crate::storage::in_memory_cold_open_count(),
        0,
        "static schema reference builder and existing-store opens must not compile an in-memory SQLite store"
    );

    let fresh = SqliteStore::open_in_memory_cold(None).expect("fresh in-memory store");
    let actual = stored_schema_definitions(&fresh.connection).expect("fresh schema definitions");
    if let Some((index, (expected, observed))) = built
        .all
        .iter()
        .zip(actual.iter())
        .enumerate()
        .find(|(_, (expected, observed))| expected != observed)
    {
        panic!(
            "CURRENT_SCHEMA_DEFINITIONS drifted at index {index}: expected ({:?}, {:?}), observed ({:?}, {:?})\nexpected sql: {}\nobserved sql: {}",
            expected.object_type,
            expected.name,
            observed.object_type,
            observed.name,
            expected.sql,
            observed.sql,
        );
    }
    assert_eq!(
        built.all.len(),
        actual.len(),
        "CURRENT_SCHEMA_DEFINITIONS count drifted from a freshly initialized store"
    );
    assert_eq!(
        current,
        actual.as_slice(),
        "static CURRENT_SCHEMA_DEFINITIONS must match a freshly initialized store exactly"
    );
    assert_eq!(
        running,
        CanonicalObject::freeze(&actual)
            .expect("freeze fresh schema")
            .key()
            .clone()
    );
}

#[test]
fn ordinary_open_loads_active_policy_head_in_o1_while_doctor_and_recovery_verify_full_history() {
    let directory = crate::test_support::temp_home().expect("temp directory");
    let database = directory.path().join("policy-open-o1.db");
    let now = chrono::DateTime::from_timestamp_millis(1_700_000_000_000).unwrap();
    let mut store = SqliteStore::open(&database).expect("initialize store");
    let initial = store
        .control_diagnostics()
        .expect("initial diagnostics")
        .active_policy;
    let mut active = initial.clone();
    for epoch in 2_i64..=6 {
        let rules = if epoch % 2 == 0 {
            crate::domain::ObligationRuleSet {
                schema_version: crate::OBLIGATION_RULE_SET_SCHEMA_VERSION,
                rules: Vec::new(),
            }
        } else {
            crate::control::builtin_obligation_rule_set()
        };
        let receipt = store
            .set_obligation_rule_set(
                &rules,
                &actor("open-o1-admin"),
                &format!("open-o1-{epoch}"),
                Some(&active),
                now + chrono::TimeDelta::milliseconds(epoch),
                &DevelopmentNoopRedactor,
            )
            .expect("advance policy epoch");
        assert_eq!(
            receipt.policy_epoch,
            crate::domain::ProjectPolicyEpoch(epoch)
        );
        active = receipt.active_policy;
    }
    drop(store);

    crate::storage::reset_control_policy_version_load_count();
    let reopened = SqliteStore::open(&database).expect("ordinary reopen");
    assert_eq!(
        crate::storage::control_policy_version_load_count(),
        1,
        "ordinary SqliteStore::open must load only the active policy head"
    );
    drop(reopened);

    crate::storage::reset_control_policy_version_load_count();
    let reopened_ro = SqliteStore::open_existing_read_only(&database).expect("read-only reopen");
    assert_eq!(
        crate::storage::control_policy_version_load_count(),
        1,
        "read-only SqliteStore::open_existing_read_only must load only the active policy head"
    );
    drop(reopened_ro);

    crate::storage::reset_control_policy_version_load_count();
    let readiness = SqliteStore::readiness(&database, None).expect("readiness");
    assert_eq!(readiness.control.policy, active);
    assert_eq!(
        crate::storage::control_policy_version_load_count(),
        7,
        "readiness loads head on open (1) plus full history chain (6)"
    );

    // Corrupting a historical predecessor epoch leaves steady-state open
    // unaffected (O(1) head check) while doctor and --recover-policy still
    // walk and flag the full history chain.
    let raw = Connection::open(&database).expect("raw connection");
    let updated = raw
        .execute(
            "UPDATE control_policy_versions SET policy_json = X'7B7D' WHERE policy_id = ?1",
            [initial.as_str()],
        )
        .expect("corrupt historical policy epoch");
    assert_eq!(updated, 1);
    drop(raw);

    crate::storage::reset_control_policy_version_load_count();
    let open_with_broken_history =
        SqliteStore::open(&database).expect("steady-state open validates only active head");
    assert_eq!(crate::storage::control_policy_version_load_count(), 1);
    let doctor = open_with_broken_history
        .verify_all()
        .expect("doctor full-history check");
    assert!(
        !doctor.is_healthy(),
        "doctor must detect corrupted historical policy epoch"
    );
    assert!(
        doctor
            .invalid_control_records
            .contains(&"control_policy_state:active".to_owned()),
        "doctor full-chain verifier must flag the active chain: {:?}",
        doctor.invalid_control_records
    );
    assert!(
        doctor
            .invalid_control_records
            .contains(&format!("control_policy_version:{initial}")),
        "doctor must flag the corrupted historical epoch: {:?}",
        doctor.invalid_control_records
    );
    drop(open_with_broken_history);

    let recovery =
        SqliteStore::diagnose_control_policy_recovery(&database).expect("recover-policy diagnosis");
    assert!(
        recovery
            .invalid_control_records
            .iter()
            .any(|finding| finding.record == "control_policy_state:active"),
        "--recover-policy full-chain verifier must flag the active chain: {:?}",
        recovery.invalid_control_records
    );
    assert!(
        recovery
            .invalid_control_records
            .iter()
            .any(|finding| finding.record == format!("control_policy_version:{initial}")),
        "--recover-policy diagnosis must flag the corrupted historical epoch: {:?}",
        recovery.invalid_control_records
    );

    let maintenance_refusal = SqliteStore::repair_rebuildable_projections(&database)
        .expect_err("projection maintenance must refuse a store with a corrupt policy chain");
    assert!(
        matches!(maintenance_refusal, StoreError::InvalidControlProjection(_)),
        "expected InvalidControlProjection from projection maintenance, got {maintenance_refusal:?}"
    );
}
