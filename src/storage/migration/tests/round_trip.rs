//! Export format and round trip: every row arrives, values keep their
//! storage class and bytes, and the report counts what the store holds.

use super::*;

/// `populated`, plus the derived state repair builds again: a project memory
/// (the memory-state projection), one session's advertisement of it (delivery
/// bookkeeping) and an observation on the work (the observation projection).
/// Returns the source row count of each of those tables.
fn with_derived_projections(path: &Path) -> BTreeMap<String, u64> {
    populated(path);
    let project = ProjectId("project-json-transfer".into());
    let at = |second: i64| {
        chrono::DateTime::parse_from_rfc3339("2026-09-17T10:00:00Z")
            .expect("time")
            .with_timezone(&Utc)
            + chrono::Duration::seconds(second)
    };
    {
        let mut store = SqliteStore::open_unresolved(path).expect("store");
        store
            .remember_project_memory(
                &crate::domain::RememberProjectMemoryRequest {
                    project_id: project.clone(),
                    session_id: crate::SessionId("author".into()),
                    key: Some("transfer-note".into()),
                    revise: false,
                    expected_revision: None,
                    retiring_target: crate::domain::ProjectMemoryRetiringTargetChange::Keep,
                    body: "a project note that travels".into(),
                    actor: actor("author"),
                    created_at: at(1),
                },
                &DevelopmentNoopRedactor,
            )
            .expect("a project memory");
    }
    let short_ref: String = Connection::open(path)
        .expect("open")
        .query_row("SELECT short_ref FROM work_items LIMIT 1", [], |row| {
            row.get(0)
        })
        .expect("the work item");
    let observer = crate::work_service::LocalWorkService::new(
        path.to_path_buf(),
        project,
        "observer".into(),
        crate::SessionId("observer-session".into()),
        None,
    );
    observer
        .work_note_on(
            Some(&short_ref),
            "seen while the transfer fixture was built",
            &[],
            at(2),
        )
        .expect("an observation");
    observer
        .work_next(20, crate::work_service::WorkNextQuery::default(), at(3))
        .expect("an advertisement of the memory");
    let connection = Connection::open(path).expect("open");
    [
        "project_memory_state",
        "project_memory_advertisements",
        "work_observations",
    ]
    .into_iter()
    .map(|table| {
        let count: i64 = connection
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .expect("count");
        (table.to_owned(), u64::try_from(count).expect("count"))
    })
    .collect()
}

#[test]
fn a_store_round_trips_row_for_row_and_is_healthy() {
    let directory = crate::test_support::temp_home().expect("directory");
    let source = directory.path().join("source.db");
    with_derived_projections(&source);
    let file = directory.path().join("export.jsonl");
    let exported = export_json(&source, &file).expect("export");
    assert!(exported.rows > 0);
    assert!(
        exported.left_out.iter().all(|left| {
            left.reason == SEARCH_INDEX
                || left.reason == REBUILT_PROJECTION
                || left.reason == DELIVERY_BOOKKEEPING
        }),
        "{:?}",
        exported.left_out
    );

    let target = directory.path().join("target.db");
    import_json(&file, &target).expect("import");

    let before = rows(&source);
    let after = rows(&target);
    // Delivery bookkeeping is derived state: left out by name, and started
    // empty by the import rather than carried.
    let mut expected = before.clone();
    expected.insert("project_memory_advertisements".into(), Vec::new());
    assert_eq!(after, expected);
    assert!(before["objects"].len() > 3, "the fixture wrote records");

    let store = SqliteStore::open_unresolved(&target).expect("imported store opens");
    assert!(store.verify_all().expect("doctor").is_healthy());
    // The source was only read.
    assert_eq!(rows(&source), before);
}

#[test]
fn pre_fence_store_refuses_open_until_migrated_to_current_format() {
    let directory = crate::test_support::temp_home().expect("directory");
    let legacy = directory.path().join("legacy.db");
    populated(&legacy);
    // Admit a real task_sync_import_planning record carrying a shared note so
    // pre-fence migration exercises backfilling BOTH durable tables and
    // reporting their exact counts in ImportReport.backfilled_tables.
    {
        let project = ProjectId("project-json-transfer".into());
        let profile = crate::task_sync::progress::ExportProfile {
            include_notes: true,
            origin_machine: Some("legacy-host".into()),
        };
        let mut store = SqliteStore::open_unresolved(&legacy).expect("open store");
        let base = store
            .export_task_sync_folder(&project, &profile)
            .expect("export base");
        let mut edited = base.tree.clone();
        edited.tasks[0].title = "Pre-fence migrated title".into();
        let now = chrono::DateTime::parse_from_rfc3339("2026-09-17T10:05:00Z")
            .expect("time")
            .with_timezone(&Utc);
        edited.tasks[0]
            .notes
            .push(crate::task_sync::notes::SharedNote {
                id: crate::ObjectId::mint(),
                kind: crate::task_sync::notes::SharedNoteKind::Generic,
                body: "Pre-fence admitted shared note".into(),
                author: crate::task_sync::SharedActor::from_actor(&actor("migrator")),
                recorded_at: now,
                origin_machine: "peer-host".into(),
            });
        edited.tasks[0].notes.sort_by(|a, b| a.id.cmp(&b.id));
        store
            .apply_task_sync_folder(
                crate::storage::TaskSyncFolderApply {
                    project: &project,
                    actor: &actor("migrator"),
                    tree: &edited,
                    export_basis: &base.export_basis,
                    profile: &profile,
                    complete: true,
                    now,
                },
                "pre-fence-planning",
            )
            .expect("apply planning");
    }
    let expected_objects = rows(&legacy)["objects"].clone();
    let expected_planning_members = rows(&legacy)["work_task_sync_planning_members"].clone();
    let expected_admitted_notes = rows(&legacy)["work_task_sync_admitted_notes"].clone();
    let expected_episode_bounds = rows(&legacy)["work_completion_episode_bounds"].clone();
    assert!(
        !expected_planning_members.is_empty(),
        "fixture must populate work_task_sync_planning_members before simulating pre-fence DDL"
    );
    assert!(
        !expected_admitted_notes.is_empty(),
        "fixture must populate work_task_sync_admitted_notes before simulating pre-fence DDL"
    );
    // Rewrite work_schema_metadata to the pre-fence durable DDL (no task_sync_durable_format column)
    // and drop work_task_sync_planning_members, work_task_sync_admitted_notes, and
    // work_completion_episode_bounds as absent in pre-fence stores.
    {
        let connection = Connection::open(&legacy).expect("open legacy");
        connection
            .execute_batch(
                "DROP TABLE work_completion_episode_bounds;
                 DROP TABLE work_task_sync_admitted_notes;
                 DROP TABLE work_task_sync_planning_members;
                 DROP TABLE work_schema_metadata;
                 CREATE TABLE work_schema_metadata (
                     singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
                     schema_version INTEGER NOT NULL CHECK(schema_version > 0)
                 ) STRICT;
                 INSERT INTO work_schema_metadata (singleton, schema_version) VALUES (1, 1);",
            )
            .expect("rewrite legacy metadata");
    }

    let Err(err) = SqliteStore::open_unresolved(&legacy) else {
        panic!("pre-fence store must refuse open");
    };
    assert!(
        matches!(err, crate::StoreError::DifferentBuildSchema),
        "pre-fence store must refuse with DifferentBuildSchema, got: {err:?}"
    );

    let file = directory.path().join("legacy-export.jsonl");
    export_json(&legacy, &file).expect("export pre-fence store");
    let migrated = directory.path().join("migrated.db");
    let report = import_json(&file, &migrated).expect("import into current schema");
    assert_eq!(
        report
            .backfilled_tables
            .get("work_task_sync_planning_members")
            .copied(),
        Some(u64::try_from(expected_planning_members.len()).unwrap())
    );
    assert_eq!(
        report
            .backfilled_tables
            .get("work_task_sync_admitted_notes")
            .copied(),
        Some(u64::try_from(expected_admitted_notes.len()).unwrap())
    );
    assert_eq!(
        report
            .backfilled_tables
            .get("work_completion_episode_bounds")
            .copied(),
        Some(u64::try_from(expected_episode_bounds.len()).unwrap())
    );

    let store = SqliteStore::open_unresolved(&migrated).expect("migrated store opens");
    let health = store.verify_all().expect("doctor");
    assert!(health.is_healthy(), "{health:?}");
    let migrated_rows = rows(&migrated);
    assert_eq!(migrated_rows["objects"], expected_objects);
    assert_eq!(
        migrated_rows["work_task_sync_planning_members"],
        expected_planning_members
    );
    assert_eq!(
        migrated_rows["work_task_sync_admitted_notes"],
        expected_admitted_notes
    );
    assert_eq!(
        migrated_rows["work_completion_episode_bounds"],
        expected_episode_bounds
    );
}

#[test]
fn every_line_of_the_file_is_plain_json_with_nested_records() {
    let directory = crate::test_support::temp_home().expect("directory");
    let source = directory.path().join("source.db");
    populated(&source);
    let file = directory.path().join("export.jsonl");
    export_json(&source, &file).expect("export");
    let text = fs::read_to_string(&file).expect("file");
    let parsed = text
        .lines()
        .map(|line| serde_json::from_str::<Json>(line).expect("each line is JSON"))
        .collect::<Vec<_>>();
    assert_eq!(parsed[0]["engram_export"]["format"], FORMAT);
    assert!(parsed.last().expect("end")["end"]["rows"].is_u64());
    let event = parsed
        .iter()
        .find(|line| line["row"]["values"]["object_kind"] == "work_event")
        .expect("a work event row");
    // A record is readable where it sits: nested JSON, not an escaped string.
    assert_eq!(
        event["row"]["values"]["canonical_json"]["json"]["project_id"],
        "project-json-transfer"
    );
}

#[test]
fn values_keep_their_storage_class_and_bytes() {
    for (stored, written) in [
        (Value::Null, serde_json::json!(null)),
        (Value::Integer(i64::MIN), serde_json::json!(i64::MIN)),
        (Value::Real(1.5), serde_json::json!(1.5)),
        (
            Value::Text("{\"a\":1}".into()),
            serde_json::json!("{\"a\":1}"),
        ),
        (
            Value::Blob(b"{\"a\":1,\"b\":[true,null]}".to_vec()),
            serde_json::json!({"json": {"a": 1, "b": [true, null]}}),
        ),
        // Valid JSON that is not in canonical form keeps its exact text.
        (
            Value::Blob(b"{\"b\": 1, \"a\": 2}".to_vec()),
            serde_json::json!({"text": "{\"b\": 1, \"a\": 2}"}),
        ),
        (
            Value::Blob(vec![0xff, 0x00, 0x7f]),
            serde_json::json!({"hex": "ff007f"}),
        ),
    ] {
        let encoded = encode((&stored).into()).expect("encode");
        assert_eq!(encoded, written);
        assert_eq!(decode(encoded).expect("decode"), stored);
    }
    assert!(decode(serde_json::json!(true)).is_err());
    assert!(decode(serde_json::json!({"hex": "f"})).is_err());
    assert!(decode(serde_json::json!(18_446_744_073_709_551_615_u64)).is_err());
}

#[test]
fn a_hex_blob_is_read_from_an_explicit_alphabet_only() {
    // A numeric sign is not a hex digit, even where a number parser would take
    // one; nor is anything outside the alphabet, an odd length, or non-ASCII.
    for malformed in ["+f", "-f", "zz", "0g", "f", "abc", "é0", "0x", " 0"] {
        assert!(
            decode(serde_json::json!({ "hex": malformed })).is_err(),
            "{malformed:?} must be refused"
        );
    }
    // Both cases of the alphabet are accepted, deliberately, and the bytes are
    // exactly the bytes written.
    for (written, bytes) in [
        ("ff007f", vec![0xff, 0x00, 0x7f]),
        ("FF007F", vec![0xff, 0x00, 0x7f]),
        ("aBcD", vec![0xab, 0xcd]),
        ("", Vec::new()),
    ] {
        assert_eq!(
            decode(serde_json::json!({ "hex": written })).expect("valid hex"),
            Value::Blob(bytes),
            "{written}"
        );
    }
    // Export writes the alphabet's lowercase form, and it reads back.
    let round = encode((&Value::Blob(vec![0xde, 0xad, 0xbe, 0xef])).into()).expect("encode");
    assert_eq!(round, serde_json::json!({ "hex": "deadbeef" }));
    assert_eq!(
        decode(round).expect("decode"),
        Value::Blob(vec![0xde, 0xad, 0xbe, 0xef])
    );
}

/// Rewrites the first stored record's blob in an export file as `{"hex": …}`.
fn with_first_record_blob_as_hex(file: &Path, hex: &str) {
    with_row_cell(
        file,
        "objects",
        |_| true,
        "canonical_json",
        serde_json::json!({ "hex": hex }),
    );
}

#[test]
fn a_malformed_hex_blob_refuses_the_import_and_a_valid_one_is_the_same_bytes() {
    let directory = crate::test_support::temp_home().expect("directory");
    let source = directory.path().join("source.db");
    populated(&source);
    let file = directory.path().join("export.jsonl");
    export_json(&source, &file).expect("export");
    let source_bytes = fs::read(&source).expect("source bytes");

    // Valid control: the first record's canonical bytes written as hex decode
    // to the identical bytes, so the store round-trips row for row.
    let (first_id, first_bytes): (String, Vec<u8>) = Connection::open(&source)
        .expect("source")
        .query_row(
            "SELECT object_id, canonical_json FROM objects ORDER BY rowid LIMIT 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("first record");
    let hex = first_bytes.iter().fold(String::new(), |mut hex, byte| {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
        hex
    });
    let valid = directory.path().join("valid.jsonl");
    fs::copy(&file, &valid).expect("copy");
    with_first_record_blob_as_hex(&valid, &hex);
    let target = directory.path().join("valid-target.db");
    import_json(&valid, &target).expect("valid hex imports");
    let stored: Vec<u8> = Connection::open(&target)
        .expect("target")
        .query_row(
            "SELECT canonical_json FROM objects WHERE object_id = ?1",
            [&first_id],
            |row| row.get(0),
        )
        .expect("the record");
    assert_eq!(stored, first_bytes, "the same bytes arrived through hex");
    assert_eq!(
        rows(&target),
        rows(&source)
            .into_iter()
            .map(|(name, rows)| {
                if name == "project_memory_advertisements" {
                    (name, Vec::new())
                } else {
                    (name, rows)
                }
            })
            .collect()
    );

    // Malformed: the same slot with a sign the alphabet excludes. Import must
    // reach the decoder and refuse there, publishing nothing and leaving
    // nothing behind.
    let malformed = directory.path().join("malformed.jsonl");
    fs::copy(&file, &malformed).expect("copy");
    with_first_record_blob_as_hex(&malformed, "+f");
    let input_bytes = fs::read(&malformed).expect("input bytes");
    let refused_target = directory.path().join("malformed-target.db");
    let error = import_json(&malformed, &refused_target).expect_err("malformed hex");
    assert!(
        matches!(&error, MigrationError::Refused(reason) if reason.contains("hex blob")),
        "{error}"
    );
    assert!(!refused_target.exists(), "nothing was published");
    let leftovers = fs::read_dir(directory.path())
        .expect("directory")
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .contains(".engram-migration-")
        })
        .count();
    assert_eq!(leftovers, 0, "no staging file was left");
    assert_eq!(
        fs::read(&malformed).expect("input bytes"),
        input_bytes,
        "the input was only read"
    );
    assert_eq!(
        fs::read(&source).expect("source bytes"),
        source_bytes,
        "the source was only read"
    );
}

#[test]
fn the_report_counts_only_rows_the_published_store_holds() {
    let directory = crate::test_support::temp_home().expect("directory");
    let source = directory.path().join("source.db");
    let derived = with_derived_projections(&source);
    for (table, rows) in &derived {
        assert!(*rows > 0, "the fixture needs rows in {table}");
    }
    let file = directory.path().join("export.jsonl");
    let exported = export_json(&source, &file).expect("export");
    let target = directory.path().join("target.db");
    let imported = import_json(&file, &target).expect("import");
    // A derived table is named with the rows it held, never counted, on both
    // sides of the transfer.
    for (table, rows) in &derived {
        for (report, named) in [
            ("export", &exported.left_out),
            ("import", &imported.left_out),
        ] {
            assert!(
                named
                    .iter()
                    .any(|left| &left.name == table && left.rows == *rows),
                "{report} does not name {table} with its {rows} rows: {named:?}"
            );
        }
        assert!(
            imported.tables.iter().all(|counted| &counted.name != table),
            "{table} was counted as imported"
        );
    }
    let published = rows(&target);
    for table in &imported.tables {
        let held = u64::try_from(published.get(&table.name).map_or(0, Vec::len)).expect("count");
        assert_eq!(
            held, table.rows,
            "{} is reported with rows the published store does not hold",
            table.name
        );
    }
    assert_eq!(
        imported.rows,
        imported.tables.iter().map(|table| table.rows).sum::<u64>()
    );
    // Repair derived the projections again from the records that arrived; the
    // delivery bookkeeping starts empty.
    let source_rows = rows(&source);
    assert_eq!(
        published["project_memory_state"],
        source_rows["project_memory_state"]
    );
    assert_eq!(
        published["work_observations"],
        source_rows["work_observations"]
    );
    let observed = &published["project_memory_advertisements"];
    assert!(observed.is_empty(), "{observed:?}");
}

#[test]
fn an_autoincrement_mark_above_the_surviving_rows_is_carried_across() {
    let directory = crate::test_support::temp_home().expect("directory");
    let source = directory.path().join("source.db");
    populated(&source);
    // A dense cursor table whose highest rows were deleted keeps its mark, so
    // that no later row takes a sequence a session already confirmed.
    Connection::open(&source)
        .expect("source")
        .execute_batch(
            "DELETE FROM sqlite_sequence WHERE name = 'control_changes';
             INSERT INTO sqlite_sequence (name, seq) VALUES ('control_changes', 1000);",
        )
        .expect("a mark above every surviving row");
    let file = directory.path().join("export.jsonl");
    export_json(&source, &file).expect("export");
    let target = directory.path().join("target.db");
    import_json(&file, &target).expect("import");
    let mark: i64 = Connection::open(&target)
        .expect("target")
        .query_row(
            "SELECT seq FROM sqlite_sequence WHERE name = 'control_changes'",
            [],
            |row| row.get(0),
        )
        .expect("the mark travelled");
    assert_eq!(mark, 1000);
}

#[test]
fn an_export_reads_the_source_wal_and_reports_it() {
    let directory = crate::test_support::temp_home().expect("directory");
    let source = directory.path().join("source.db");
    populated(&source);
    {
        // A consumer that stopped without a checkpoint leaves committed rows in
        // the write-ahead log. Export reads them, and says the log is there.
        let connection = Connection::open(&source).expect("source");
        connection
            .set_db_config(
                rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
                true,
            )
            .expect("no checkpoint on close");
        connection
            .execute(
                "INSERT INTO agent_context_revisions (project_id, agent_id, revision)
                 VALUES ('wal-project', 'wal-agent', 7)",
                [],
            )
            .expect("a row committed to the log");
    }
    let wal = {
        let mut name = source.as_os_str().to_os_string();
        name.push("-wal");
        std::path::PathBuf::from(name)
    };
    assert!(
        fs::metadata(&wal).is_ok_and(|log| log.len() > 0),
        "the fixture needs a log with frames in it"
    );
    let file = directory.path().join("export.jsonl");
    let exported = export_json(&source, &file).expect("export");
    assert!(exported.wal_bytes > 0, "the report names the log");
    let target = directory.path().join("target.db");
    import_json(&file, &target).expect("import");
    let revision: i64 = Connection::open(&target)
        .expect("target")
        .query_row(
            "SELECT revision FROM agent_context_revisions WHERE project_id = 'wal-project'",
            [],
            |row| row.get(0),
        )
        .expect("the row that was only in the log");
    assert_eq!(revision, 7);
}

#[test]
fn pre_fence_migration_backfill_excludes_retained_foreign_completions_and_restored_records() {
    use crate::task_sync::{
        evidence::{EvidencePack, RecordEnvelope, RecordKind},
        origin::Enrollment,
    };

    let directory = crate::test_support::temp_home().expect("directory");
    let legacy = directory.path().join("legacy-foreign.db");
    let project = ProjectId("project-legacy-foreign".into());
    let now = chrono::DateTime::parse_from_rfc3339("2026-09-17T10:05:00Z")
        .expect("time")
        .with_timezone(&Utc);

    let create_and_complete = |store: &mut SqliteStore, title: &str, key_prefix: &str| {
        let item = store
            .create_work(
                &CreateWorkRequest {
                    acceptance_bindings: Vec::new(),
                    evaluation_mode: None,
                    project_id: project.clone(),
                    parent_id: None,
                    child_requirement: crate::domain::ChildRequirement::Required,
                    title: title.into(),
                    outcome: "Done".into(),
                    acceptance: vec!["Done".into()],
                    kind: crate::domain::WorkItemKind::Task,
                    priority: 1,
                    labels: Vec::new(),
                    assigned_to: None,
                    deferred_until: None,
                    external_ref: None,
                    notes: Vec::new(),
                    origin: crate::domain::WorkOrigin::Local,
                    source_snapshot_id: None,
                    actor: actor("author"),
                    idempotency_key: format!("{key_prefix}-create"),
                    created_at: now,
                },
                &DevelopmentNoopRedactor,
            )
            .expect("create work");
        let held = store
            .claim_work(
                &crate::ClaimWorkRequest {
                    work_id: item.work_id,
                    expected_work_revision: item.revision,
                    expected_run_id: Some(item.active_run_id.expect("active run")),
                    holder: crate::SessionId(key_prefix.into()),
                    ttl_seconds: 300,
                    recovery_reason: Some("test claim".into()),
                    actor: actor(key_prefix),
                    idempotency_key: format!("{key_prefix}-claim"),
                    claimed_at: now,
                },
                &DevelopmentNoopRedactor,
            )
            .expect("claim work");
        let ev = store
            .record_work_evidence(
                &crate::RecordWorkEvidenceRequest {
                    work_id: item.work_id,
                    run_id: held.run_id,
                    expected_work_revision: item.revision,
                    holder: crate::SessionId(key_prefix.into()),
                    claim_id: held.claim_id,
                    claim_fence: held.fence,
                    summary: "verified".into(),
                    refs: vec!["cargo:test".into()],
                    actor: actor(key_prefix),
                    idempotency_key: format!("{key_prefix}-ev"),
                    recorded_at: now,
                },
                &DevelopmentNoopRedactor,
            )
            .expect("record evidence");
        store
            .checkpoint_work(
                &crate::CheckpointWorkRequest {
                    work_id: item.work_id,
                    run_id: held.run_id,
                    expected_work_revision: item.revision,
                    holder: crate::SessionId(key_prefix.into()),
                    claim_id: held.claim_id,
                    claim_fence: held.fence,
                    summary: "ready to complete".into(),
                    evidence: Some(vec![ev.clone()]),
                    actor: actor(key_prefix),
                    idempotency_key: format!("{key_prefix}-cp"),
                    checkpointed_at: now,
                },
                &DevelopmentNoopRedactor,
            )
            .expect("checkpoint work");
        store
            .complete_work(
                &crate::CompleteWorkRequest {
                    work_id: item.work_id,
                    run_id: held.run_id,
                    holder: crate::SessionId(key_prefix.into()),
                    expected_work_revision: item.revision,
                    claim_id: held.claim_id,
                    claim_fence: held.fence,
                    evidence: vec![ev.clone()],
                    acceptance: item
                        .acceptance
                        .iter()
                        .map(|criterion| crate::AcceptanceResult {
                            criterion: criterion.clone(),
                            satisfied: true,
                            evidence: vec![ev.clone()],
                            assurance: AssuranceLevel::Asserted,
                            note: "verified".into(),
                        })
                        .collect(),
                    drain: crate::domain::CompletionDrainAttestation {
                        reconciled_action_outcomes: Vec::new(),
                        released_resource_leases: Vec::new(),
                    },
                    source_fingerprint: None,
                    source_id: None,
                    landing: None,
                    actor: actor(key_prefix),
                    idempotency_key: format!("{key_prefix}-done"),
                    completed_at: now,
                },
                &DevelopmentNoopRedactor,
            )
            .expect("complete work");
        item
    };

    let local_work_id;
    let foreign_only_work_id;
    {
        let mut store = SqliteStore::open_unresolved(&legacy).expect("open store");
        let local_item = create_and_complete(&mut store, "Local completed task", "local");
        local_work_id = local_item.work_id;

        // Build canonical foreign evidence records from a peer store:
        // 1. A retained foreign Completed work_event for the SAME local_work_id.
        // 2. A retained foreign Completed work_event + RestoredRecord for a
        //    foreign_only_work_id that does NOT exist in local work_items.
        let mut peer_store = SqliteStore::open_in_memory().expect("peer store");
        let peer_foreign =
            create_and_complete(&mut peer_store, "Foreign-only completed task", "peer");
        foreign_only_work_id = peer_foreign.work_id;

        let raw_peer_completed_bytes: Vec<u8> = peer_store
            .connection
            .query_row(
                "SELECT canonical_json FROM objects
                 WHERE object_kind = 'work_event'
                   AND json_extract(canonical_json, '$.transition.kind') = 'completed'",
                [],
                |row| row.get(0),
            )
            .expect("peer completed event");
        let base_completed: crate::WorkEvent =
            serde_json::from_slice(&raw_peer_completed_bytes).expect("decode peer event");

        let mut same_work_foreign = base_completed.clone();
        same_work_foreign.work_id = local_work_id;
        same_work_foreign.root_id = local_work_id;
        same_work_foreign.work.work_id = local_work_id;
        same_work_foreign.work.root_id = local_work_id;
        same_work_foreign.revision = 9;
        same_work_foreign.work.revision = 9;
        let same_work_foreign_obj =
            crate::CanonicalObject::mint(&same_work_foreign).expect("mint same-work foreign");

        let absent_work_foreign_obj =
            crate::CanonicalObject::mint(&base_completed).expect("mint absent-work foreign");

        // Produce a genuine canonical RestoredRecord for foreign_only_work_id
        // via snapshot save/load into a scratch store.
        let snap = peer_store
            .save_work_graph_snapshot(
                &project,
                &actor("peer-saver"),
                None,
                crate::WorkGraphSnapshotDestinationKind::Stdout,
                now,
                &DevelopmentNoopRedactor,
            )
            .expect("save peer snapshot");
        let mut peer_restored_store = SqliteStore::open_in_memory().expect("peer restored store");
        peer_restored_store
            .load_work_graph_snapshot(
                &project,
                &actor("peer-loader"),
                &serde_json::to_vec(&snap.document).expect("encode snap"),
                false,
                now,
                &DevelopmentNoopRedactor,
            )
            .expect("load peer snapshot");
        let (foreign_restored_raw_id, foreign_restored_bytes): (String, Vec<u8>) =
            peer_restored_store
                .connection
                .query_row(
                    "SELECT object_id, canonical_json FROM objects
                     WHERE object_kind = 'work_restored_record' LIMIT 1",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .expect("peer restored record");
        let foreign_restored_id =
            crate::ObjectId::from_stored(foreign_restored_raw_id).expect("restored id");

        let origin_id = crate::ObjectId::mint();
        let enrollment = Enrollment {
            project_id: project.clone(),
            predecessor_origin_id: None,
            enrollment_operation_id: uuid::Uuid::new_v4(),
            actor: actor("peer"),
            enrolled_at: now,
        };
        let env = |id: &crate::ObjectId, kind: RecordKind, bytes: Vec<u8>| {
            RecordEnvelope::from_canonical(origin_id.clone(), id.clone(), kind.as_str(), bytes)
                .expect("envelope")
        };
        let pack = EvidencePack::prepare(
            crate::ObjectId::mint(),
            project.clone(),
            origin_id.clone(),
            vec![
                env(
                    &origin_id,
                    RecordKind::ProducingOrigin,
                    serde_json_canonicalizer::to_vec(&enrollment).expect("encode enrollment"),
                ),
                env(
                    same_work_foreign_obj.key(),
                    RecordKind::WorkEvent,
                    same_work_foreign_obj.bytes().to_vec(),
                ),
                env(
                    absent_work_foreign_obj.key(),
                    RecordKind::WorkEvent,
                    absent_work_foreign_obj.bytes().to_vec(),
                ),
                env(
                    &foreign_restored_id,
                    RecordKind::WorkRestoredRecord,
                    foreign_restored_bytes,
                ),
            ],
        )
        .expect("prepare pack");
        store
            .retain_evidence_pack(&project, &pack, &crate::ObjectId::mint())
            .expect("retain foreign pack");
        assert!(
            store
                .verify_all()
                .expect("healthy before legacy sim")
                .is_healthy()
        );
    }

    let expected_episode_bounds = rows(&legacy)["work_completion_episode_bounds"].clone();
    assert_eq!(expected_episode_bounds.len(), 1);
    {
        let connection = Connection::open(&legacy).expect("open legacy");
        connection
            .execute_batch(
                "DROP TABLE work_completion_episode_bounds;
                 DROP TABLE work_task_sync_admitted_notes;
                 DROP TABLE work_task_sync_planning_members;
                 DROP TABLE work_schema_metadata;
                 CREATE TABLE work_schema_metadata (
                     singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
                     schema_version INTEGER NOT NULL CHECK(schema_version > 0)
                 ) STRICT;
                 INSERT INTO work_schema_metadata (singleton, schema_version) VALUES (1, 1);",
            )
            .expect("simulate pre-fence legacy DDL");
    }

    let file = directory.path().join("legacy-foreign-export.jsonl");
    export_json(&legacy, &file).expect("export legacy store");
    let migrated = directory.path().join("migrated-foreign.db");
    let report = import_json(&file, &migrated)
        .expect("pre-fence import with foreign retained completions must succeed");
    assert_eq!(
        report
            .backfilled_tables
            .get("work_completion_episode_bounds")
            .copied(),
        Some(1),
        "only the local task must receive a durable bounds row"
    );

    let store = SqliteStore::open_unresolved(&migrated).expect("open migrated store");
    let health = store.verify_all().expect("doctor on migrated store");
    assert!(health.is_healthy(), "{health:?}");
    let migrated_bounds = rows(&migrated)["work_completion_episode_bounds"].clone();
    assert_eq!(migrated_bounds, expected_episode_bounds);
    let local_native_count: i64 = store
        .connection
        .query_row(
            "SELECT native_completed FROM work_completion_episode_bounds WHERE work_id = ?1",
            [local_work_id.0.to_string()],
            |row| row.get(0),
        )
        .expect("local bounds row");
    assert_eq!(local_native_count, 1);
    let foreign_present: bool = store
        .connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM work_completion_episode_bounds WHERE work_id = ?1)",
            [foreign_only_work_id.0.to_string()],
            |row| row.get(0),
        )
        .expect("check foreign absent");
    assert!(!foreign_present);
}
