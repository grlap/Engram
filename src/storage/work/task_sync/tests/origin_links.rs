use super::*;

#[test]
fn task_sync_origin_link_is_local_provenance_and_other_markers_ignore_it() {
    let tree = candidate();
    let mut store = SqliteStore::open_in_memory().unwrap();
    import(&mut store, &tree);
    let expected = tree.documents().unwrap();
    for task in &tree.tasks {
        let item = store.get_work_item(task.id).unwrap();
        let id = origin_reference(&item.created_by).unwrap();
        let origin: ImportOrigin =
            SqliteStore::get_canonical_object_on(&store.connection, &id, ORIGIN_KIND)
                .unwrap()
                .unwrap()
                .decode()
                .unwrap();
        assert_eq!(item.created_by, linked_actor(&origin.actor, &id));
        assert_eq!(origin.task.id, task.id);
        assert_eq!(item.created_by.actor_id, origin.actor.actor_id);
        assert_eq!(store.detached_work_origin(&item).unwrap(), None);
        assert!(!item.created_by.actor_defaulted());
        assert_eq!(item.created_by.attribution_context(), None);
        assert_eq!(crate::domain::status_note_role(&item.created_by), None);
        assert_eq!(item.created_by.retry_stable(), item.created_by);
        let link = item
            .created_by
            .provenance_chain
            .iter()
            .find(|link| link.source == ORIGIN_KIND)
            .unwrap();
        assert!(!crate::domain::is_non_holder_note_marker(link));
        assert!(!crate::domain::is_peer_child_proposal_marker(link));
    }
    let actual = store
        .export_task_tree(&tree.project.project_id)
        .unwrap()
        .documents()
        .unwrap();
    assert_eq!(actual, expected);
    for bytes in actual.values() {
        let value: serde_json::Value = serde_json::from_slice(bytes).unwrap();
        assert!(!serde_json::to_string(&value).unwrap().contains(ORIGIN_KIND));
        assert!(
            !serde_json::to_string(&value)
                .unwrap()
                .contains("provenance_chain")
        );
    }
}

#[test]
fn task_sync_primary_key_lookup_refuses_wrong_missing_and_duplicate_links() {
    let tree = candidate();
    let mut store = SqliteStore::open_in_memory().unwrap();
    import(&mut store, &tree);
    // A valid child must retain a reference to the corrupted endpoint, so
    // doctor's native-endpoint expansion also encounters the bad binding.
    let child = tree
        .tasks
        .iter()
        .find(|task| task.parent_id.is_some())
        .unwrap();
    let item = store.get_work_item(child.parent_id.unwrap()).unwrap();
    let other = store.get_work_item(child.id).unwrap();
    let original = CanonicalObject::freeze(&item).unwrap();
    for case in ["other", "missing", "duplicate", "relation"] {
        let mut tampered = item.clone();
        let link = tampered
            .created_by
            .provenance_chain
            .iter_mut()
            .find(|link| link.source == ORIGIN_KIND)
            .unwrap();
        match case {
            "other" => {
                link.reference = Some(origin_reference(&other.created_by).unwrap().as_str().into());
            }
            "missing" => {
                link.reference = Some(
                    CanonicalObject::mint(&serde_json::json!({}))
                        .unwrap()
                        .key()
                        .as_str()
                        .into(),
                );
            }
            "relation" => link.relation = crate::domain::ProvenanceRelation::RelayedBy,
            _ => {
                let duplicate = link.clone();
                tampered.created_by.provenance_chain.push(duplicate);
            }
        }
        store
            .connection
            .execute(
                "UPDATE work_items SET item_json=?1 WHERE work_id=?2",
                params![
                    CanonicalObject::freeze(&tampered).unwrap().bytes(),
                    item.work_id.0.to_string()
                ],
            )
            .unwrap();
        // Export reaches the binding refusal through its origin checks
        // and reports it as an origin mismatch, and doctor flags the graph.
        let error = store
            .export_task_tree(&tree.project.project_id)
            .unwrap_err();
        assert_eq!(
            crate::store_error_value(&error)["error"]["code"],
            "task_sync_origin_mismatch",
            "{case}: {error}"
        );
        let report = store.verify_all().unwrap();
        assert!(!report.is_healthy(), "{case}");
        assert!(
            format!("{report:?}").contains("task_sync_import_graph"),
            "{case}: {report:?}"
        );
        store
            .connection
            .execute(
                "UPDATE work_items SET item_json=?1 WHERE work_id=?2",
                params![original.bytes(), item.work_id.0.to_string()],
            )
            .unwrap();
    }
    // The exact object-id probe uses SQLite's existing primary-key search.
    let plan: String = store.connection.query_row(
        "EXPLAIN QUERY PLAN SELECT canonical_json FROM objects WHERE object_id=?1 AND object_kind=?2",
        params![origin_reference(&item.created_by).unwrap().as_str(), ORIGIN_KIND], |row| row.get(3)).unwrap();
    assert!(plan.contains("SEARCH objects"), "{plan}");
    assert!(!plan.contains("SCAN objects"), "{plan}");
}

#[test]
fn task_sync_global_origin_audit_runs_in_doctor_while_import_stays_project_scoped() {
    for case in ["duplicate", "closure"] {
        let mut store = SqliteStore::open_in_memory().unwrap();
        let tree = candidate();
        import(&mut store, &tree);
        if case == "duplicate" {
            let id = origin_reference(&store.get_work_item(tree.tasks[0].id).unwrap().created_by)
                .unwrap();
            let origin = SqliteStore::get_canonical_object_on(&store.connection, &id, ORIGIN_KIND)
                .unwrap()
                .unwrap();
            let duplicate =
                CanonicalObject::mint(&origin.decode::<ImportOrigin>().unwrap()).unwrap();
            SqliteStore::insert_object(&store.connection, ORIGIN_KIND, &duplicate).unwrap();
        } else {
            let child = tree
                .tasks
                .iter()
                .find(|task| task.parent_id.is_some())
                .unwrap();
            let parent = store.get_work_item(child.parent_id.unwrap()).unwrap();
            let id = origin_reference(&parent.created_by).unwrap();
            let refused = store
                .connection
                .execute("DELETE FROM objects WHERE object_id=?1", [id.as_str()])
                .unwrap_err();
            assert!(matches!(refused, rusqlite::Error::SqliteFailure(error, _)
                if error.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_FOREIGNKEY));
            // Remove the durable head first to construct this deliberately
            // broken history without disabling the foreign-key guard.
            store
                .connection
                .execute(
                    "DELETE FROM work_task_sync_import_heads WHERE head_id=?1",
                    [id.as_str()],
                )
                .unwrap();
            store
                .connection
                .execute("DELETE FROM objects WHERE object_id=?1", [id.as_str()])
                .unwrap();
        }
        // Doctor catches both store-wide duplicate origins and broken origin graphs.
        origin::ENUMERATIONS.with(|count| count.set(0));
        let health = store.verify_all().unwrap();
        assert!(!health.is_healthy(), "{case}: {health:?}");
        assert_eq!(origin::ENUMERATIONS.with(std::cell::Cell::get), 1, "{case}");

        // Inject an undecodable unrelated origin row in `objects` so any
        // store-wide `ORIGIN_KIND` scan during note/activity refusal fails
        // immediately rather than slipping past the origin::DECODES counter.
        let poison_origin_id = ObjectId::mint();
        store
            .connection
            .execute(
                "INSERT INTO objects (object_id, object_kind, canonical_json) VALUES (?1, ?2, ?3)",
                params![poison_origin_id.as_str(), ORIGIN_KIND, b"{".as_slice()],
            )
            .unwrap();

        // Importing an unrelated project (including multiple shared notes and
        // activity notices on one task) stays project-scoped: zero store-wide
        // origin audits, zero reads of the poisoned unrelated origin, and O(1)
        // witness decode per distinct (record_id, work_id) on exact replay.
        let mut fresh = candidate();
        fresh.project.project_id = ProjectId("fresh-project".into());
        fresh.project.notes_included = true;
        let fresh_task_id = fresh.tasks[0].id;
        let mut fresh_activity_ids = Vec::new();
        for idx in 0..3 {
            let note_id = ObjectId::mint();
            fresh.tasks[0]
                .notes
                .push(crate::task_sync::notes::SharedNote {
                    id: note_id,
                    kind: crate::task_sync::notes::SharedNoteKind::Generic,
                    body: format!("Fresh project note {idx}"),
                    author: crate::task_sync::SharedActor::from_actor(&actor("fresh-author")),
                    recorded_at: at(6 + idx),
                    origin_machine: "host-fresh".into(),
                });
            let activity_id = ObjectId::mint();
            fresh_activity_ids.push(activity_id.clone());
            fresh.tasks[0]
                .activity
                .entry("host-fresh".into())
                .or_default()
                .insert(
                    activity_id.clone(),
                    crate::task_sync::activity::ActivityNotice {
                        activity_id: activity_id.clone(),
                        task_id: fresh_task_id,
                        event_id: activity_id,
                        state: crate::task_sync::activity::ActivityState::Started,
                        state_revision: 1,
                        actor: crate::task_sync::SharedActor::from_actor(&actor("fresh-author")),
                        origin_machine: "host-fresh".into(),
                    },
                );
        }
        fresh.tasks[0].notes.sort_by(|a, b| a.id.cmp(&b.id));
        let fresh_activity_id = fresh_activity_ids[0].clone();
        origin::ENUMERATIONS.with(|count| count.set(0));
        origin::DECODES.with(|count| count.set(0));
        crate::storage::work::task_sync::notes::KNOWN_CHANGE_WITNESS_DECODES
            .with(|count| count.set(0));
        crate::storage::work::task_sync::activity::KNOWN_CHANGE_WITNESS_DECODES
            .with(|count| count.set(0));
        let dry = store
            .import_task_tree(
                &fresh.project.project_id,
                &actor("importer"),
                &fresh,
                true,
                at(6),
            )
            .unwrap();
        assert!(dry.changed && dry.dry_run, "{case}");
        let live = store
            .import_task_tree(
                &fresh.project.project_id,
                &actor("importer"),
                &fresh,
                false,
                at(6),
            )
            .unwrap();
        assert!(live.changed && !live.dry_run, "{case}");
        assert_eq!(origin::ENUMERATIONS.with(std::cell::Cell::get), 0, "{case}");
        assert_eq!(
            crate::storage::work::task_sync::notes::KNOWN_CHANGE_WITNESS_DECODES
                .with(std::cell::Cell::get),
            0,
            "{case}"
        );
        assert_eq!(
            crate::storage::work::task_sync::activity::KNOWN_CHANGE_WITNESS_DECODES
                .with(std::cell::Cell::get),
            0,
            "{case}"
        );
        // Only `fresh`'s own newly inserted origins are decoded in post-insert
        // admit_origins (once during dry-run, once during live import).
        assert_eq!(
            origin::DECODES.with(std::cell::Cell::get),
            fresh.tasks.len() * 2,
            "{case}"
        );

        // Exact replay of a task carrying 3 shared notes and 3 activity notices
        // decodes the matching origin witness document once per family (not N times).
        crate::storage::work::task_sync::notes::KNOWN_CHANGE_WITNESS_DECODES
            .with(|count| count.set(0));
        crate::storage::work::task_sync::activity::KNOWN_CHANGE_WITNESS_DECODES
            .with(|count| count.set(0));
        let replay = store
            .import_task_tree(
                &fresh.project.project_id,
                &actor("importer"),
                &fresh,
                false,
                at(10),
            )
            .unwrap();
        assert!(!replay.changed, "{case}");
        assert_eq!(
            crate::storage::work::task_sync::notes::KNOWN_CHANGE_WITNESS_DECODES
                .with(std::cell::Cell::get),
            1,
            "{case}: repeated notes on one origin witness must decode the document once"
        );
        assert_eq!(
            crate::storage::work::task_sync::activity::KNOWN_CHANGE_WITNESS_DECODES
                .with(std::cell::Cell::get),
            1,
            "{case}: repeated activity on one origin witness must decode the document once"
        );

        // Cross-project note and activity id collisions are still refused via
        // indexed identity lookups without enumerating unrelated origins.
        let mut colliding_note = candidate();
        colliding_note.project.project_id = ProjectId("colliding-note-project".into());
        colliding_note.project.notes_included = true;
        colliding_note.tasks[0]
            .notes
            .push(fresh.tasks[0].notes[0].clone());
        let note_err = store
            .import_task_tree(
                &colliding_note.project.project_id,
                &actor("importer"),
                &colliding_note,
                true,
                at(6),
            )
            .unwrap_err();
        assert_eq!(
            crate::store_error_value(&note_err)["error"]["code"],
            "task_sync_id_collision",
            "{case}: {note_err}"
        );

        let mut colliding_activity = candidate();
        colliding_activity.project.project_id = ProjectId("colliding-activity-project".into());
        let mut collided_notice = fresh.tasks[0].activity["host-fresh"][&fresh_activity_id].clone();
        collided_notice.task_id = colliding_activity.tasks[0].id;
        colliding_activity.tasks[0]
            .activity
            .entry("host-fresh".into())
            .or_default()
            .insert(fresh_activity_id, collided_notice);
        let activity_err = store
            .import_task_tree(
                &colliding_activity.project.project_id,
                &actor("importer"),
                &colliding_activity,
                true,
                at(6),
            )
            .unwrap_err();
        assert_eq!(
            crate::store_error_value(&activity_err)["error"]["code"],
            "task_sync_id_collision",
            "{case}: {activity_err}"
        );

        // Re-importing the corrupted closure project itself still refuses operationally.
        if case == "closure" {
            let err = store
                .import_task_tree(
                    &tree.project.project_id,
                    &actor("importer"),
                    &tree,
                    true,
                    at(7),
                )
                .unwrap_err();
            assert!(
                err.to_string().contains("origin audit failed"),
                "{case}: {err}"
            );
            assert_eq!(
                crate::store_error_value(&err)["error"]["code"],
                "task_sync_origin_mismatch",
                "{case}"
            );
        }
    }
}

#[test]
fn task_sync_misordered_scope_drop_cannot_remove_a_fresh_transaction_scope() {
    let mut first = SqliteStore::open_in_memory().unwrap();
    let tree = candidate();
    import(&mut first, &tree);
    let second = SqliteStore::open_in_memory().unwrap();
    first.connection.execute_batch("BEGIN").unwrap();
    second.connection.execute_batch("BEGIN").unwrap();
    let outer = origin::enter_origin_scope(&first.connection).unwrap();
    let stale = origin::enter_origin_scope(&second.connection).unwrap();
    drop(outer);
    first.connection.execute_batch("ROLLBACK; BEGIN").unwrap();
    let item = first.get_work_item(tree.tasks[0].id).unwrap();
    let fresh = origin::enter_origin_scope(&first.connection).unwrap();
    origin::DECODES.with(|count| count.set(0));
    origin::for_item(&first.connection, &item).unwrap();
    drop(stale);
    origin::for_item(&first.connection, &item).unwrap();
    assert_eq!(origin::DECODES.with(std::cell::Cell::get), 1);
    drop(fresh);
    first.connection.execute_batch("ROLLBACK").unwrap();
    second.connection.execute_batch("ROLLBACK").unwrap();
    // Requiring a real transaction stays enforced after misordered cleanup.
    assert!(origin::enter_origin_scope(&first.connection).is_err());
}

#[test]
fn doctor_detects_imported_item_timestamp_and_acceptance_binding_drift() {
    for case in ["submillisecond_timestamp", "acceptance_bindings"] {
        let tree = candidate();
        let mut store = SqliteStore::open_in_memory().unwrap();
        import(&mut store, &tree);
        assert!(store.verify_all().unwrap().is_healthy(), "{case}");
        let work_id = tree.tasks[0].id;
        let mut item = store.get_work_item(work_id).unwrap();
        match case {
            "submillisecond_timestamp" => {
                // Shift sub-millisecond nanoseconds so created_at_ms stays equal
                // while item.created_at disagrees with origin.imported_at.
                item.created_at += chrono::Duration::nanoseconds(123);
            }
            "acceptance_bindings" => {
                item.acceptance_bindings
                    .push(crate::domain::AcceptanceBinding {
                        criterion: 1,
                        requirement: crate::domain::VerificationRequirement {
                            check_kind: crate::domain::VerificationKind::Test,
                            check_fingerprint: None,
                        },
                    });
            }
            _ => unreachable!(),
        }
        let mutated = serde_json::to_vec(&item).unwrap();
        store
            .connection
            .execute(
                "UPDATE work_items SET item_json = ?2 WHERE work_id = ?1",
                rusqlite::params![work_id.0.to_string(), mutated],
            )
            .unwrap();
        let report = store.verify_all().unwrap();
        assert!(!report.is_healthy(), "{case}");
        assert!(
            report
                .invalid_work_records
                .iter()
                .any(|entry| entry == &format!("work_restored_record:{work_id:?}:import_origin")),
            "{case}: expected import_origin finding, got {:?}",
            report.invalid_work_records
        );
    }
}
