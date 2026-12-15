use super::*;

const PROJECT: &str = "catalog-label-cost";
const OTHER_PROJECT: &str = "catalog-label-noise";
const EMPTY_PROJECT: &str = "catalog-label-empty";
const PENDING_START: u128 = 1_000_000;

// These are SQL projection fixtures, not imported canonical work. The test
// exercises candidate selection before Rust decodes selected work records.
fn seed_projection_rows(
    store: &SqliteStore,
    ids: std::ops::Range<u128>,
    lifecycle: &str,
    labelled: bool,
) {
    seed_project_rows(store, PROJECT, ids, lifecycle, labelled);
}

fn seed_project_rows(
    store: &SqliteStore,
    project: &str,
    ids: std::ops::Range<u128>,
    lifecycle: &str,
    labelled: bool,
) {
    let transaction = store.connection.unchecked_transaction().unwrap();
    {
        let mut item = transaction
            .prepare(
                "INSERT INTO work_items (
                     work_id, project_id, short_ref, root_id, child_requirement,
                     lifecycle, priority, revision, created_at_ms, updated_at_ms, item_json
                 ) VALUES (?1, ?2, ?1, ?1, 'required', ?3, 2, 1, 0, 0, X'7B7D')",
            )
            .unwrap();
        let mut label = transaction
            .prepare("INSERT INTO work_item_labels VALUES (?1, 'ready-to-land')")
            .unwrap();
        for id in ids {
            let id = uuid::Uuid::from_u128(id).to_string();
            item.execute(params![id, project, lifecycle]).unwrap();
            if labelled {
                label.execute([id]).unwrap();
            }
        }
    }
    transaction.commit().unwrap();
}

fn selected_ids_and_steps(
    store: &SqliteStore,
    query: &WorkCatalogQuery,
    page: bool,
) -> (Vec<String>, i32) {
    selected_ids_and_steps_for(store, PROJECT, query, page)
}

fn selected_ids_and_steps_for(
    store: &SqliteStore,
    project: &str,
    query: &WorkCatalogQuery,
    page: bool,
) -> (Vec<String>, i32) {
    let total_steps = std::sync::Arc::new(std::sync::atomic::AtomicI32::new(0));
    let counter = std::sync::Arc::clone(&total_steps);
    store
        .connection
        .progress_handler(
            1,
            Some(move || {
                counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                false
            }),
        )
        .unwrap();
    let result = if page {
        select_catalog_page_ids(
            &store.connection,
            &ProjectId(project.into()),
            at(1),
            query,
            None,
        )
        .unwrap()
        .into_iter()
        .map(|id| id.0.to_string())
        .collect()
    } else {
        let (sql, parameters) = work_catalog_sql(
            &store.connection,
            &ProjectId(project.into()),
            at(1),
            query,
            false,
            None,
        )
        .unwrap();
        // Match catalog_membership's ordered selected-id pass without hashing or
        // decoding; returned-row counters alone miss rejected candidate scans.
        assert!(sql.contains("SELECT COUNT(*) FROM classified"));
        let sql = format!(
            "{} ORDER BY work_id",
            sql.replace(
                "SELECT COUNT(*) FROM classified",
                "SELECT work_id, priority FROM classified"
            )
        );
        let mut statement = store.connection.prepare(&sql).unwrap();
        statement
            .query_map(rusqlite::params_from_iter(parameters.iter()), |row| {
                row.get(0)
            })
            .unwrap()
            .collect::<Result<Vec<String>, _>>()
            .unwrap()
    };
    store
        .connection
        .progress_handler(0, None::<fn() -> bool>)
        .unwrap();
    (
        result,
        total_steps.load(std::sync::atomic::Ordering::Relaxed),
    )
}

fn assert_cost_stays_flat(completed_history: bool) {
    let store = SqliteStore::open_in_memory().unwrap();
    seed_projection_rows(&store, PENDING_START..PENDING_START + 3, "open", true);
    let expected = (PENDING_START..PENDING_START + 3)
        .map(|id| uuid::Uuid::from_u128(id).to_string())
        .collect::<Vec<_>>();
    let queries = if completed_history {
        vec![
            WorkCatalogQuery {
                lifecycles: vec![WorkLifecycle::Open],
                limit: 20,
                ..WorkCatalogQuery::default()
            },
            WorkCatalogQuery {
                lifecycles: vec![WorkLifecycle::Open],
                label: Some("ready-to-land".into()),
                limit: 20,
                ..WorkCatalogQuery::default()
            },
        ]
    } else {
        vec![WorkCatalogQuery {
            label: Some("ready-to-land".into()),
            limit: 20,
            ..WorkCatalogQuery::default()
        }]
    };
    let mut observations = Vec::new();
    let mut previous = 0;
    for count in [100, 10_000, 100_000] {
        seed_projection_rows(
            &store,
            previous + 1..count + 1,
            if completed_history {
                "completed"
            } else {
                "open"
            },
            completed_history,
        );
        let mut costs = Vec::new();
        for query in &queries {
            for page in [false, true] {
                let (ids, steps) = selected_ids_and_steps(&store, query, page);
                assert_eq!(ids, expected);
                costs.push(steps);
            }
        }
        println!(
            "completed_history={completed_history} nonpending={count} selected=3 vm_steps={costs:?}"
        );
        observations.push(costs);
        previous = count;
    }
    assert!(
        observations.windows(2).all(|pair| pair[0] == pair[1]),
        "selection must not walk growing nonmatching work: {observations:?}"
    );
}

#[test]
fn open_catalog_and_label_queue_do_not_walk_completed_history() {
    assert_cost_stays_flat(true);
}

#[test]
fn label_catalog_does_not_walk_unlabelled_work() {
    assert_cost_stays_flat(false);
}

fn assert_filtered_cost_stays_flat(
    query: &WorkCatalogQuery,
    lifecycle: &str,
    labelled: bool,
    configure: impl Fn(&SqliteStore),
) {
    let store = SqliteStore::open_in_memory().unwrap();
    seed_projection_rows(&store, PENDING_START..PENDING_START + 3, "open", labelled);
    let expected = (PENDING_START..PENDING_START + 3)
        .map(|id| uuid::Uuid::from_u128(id).to_string())
        .collect::<Vec<_>>();
    let mut observations = Vec::new();
    let mut previous = 0;
    for count in [100, 10_000, 100_000] {
        seed_projection_rows(&store, previous + 1..count + 1, lifecycle, labelled);
        configure(&store);
        let mut costs = Vec::new();
        for page in [false, true] {
            let (ids, steps) = selected_ids_and_steps(&store, query, page);
            assert_eq!(ids, expected);
            costs.push(steps);
        }
        println!("filtered nonpending={count} selected=3 vm_steps={costs:?}");
        observations.push(costs);
        previous = count;
    }
    assert!(
        observations.windows(2).all(|pair| pair[0] == pair[1]),
        "filtered selection must not walk unrelated work: {observations:?}"
    );
}

#[test]
fn short_text_lifecycle_search_does_not_walk_completed_assignments() {
    let query = WorkCatalogQuery {
        lifecycles: vec![WorkLifecycle::Open],
        search: Some("zz".into()),
        limit: 20,
        ..WorkCatalogQuery::default()
    };
    assert_filtered_cost_stays_flat(&query, "completed", false, |store| {
        store
            .connection
            .execute(
                "UPDATE work_items SET assigned_to_key = 'zz-owner',
                                       search_text_key = 'unrelated'",
                [],
            )
            .unwrap();
    });
}

#[test]
fn parent_scoped_catalog_does_not_walk_other_open_items() {
    let parent = WorkId(uuid::Uuid::from_u128(1));
    let query = WorkCatalogQuery {
        lifecycles: vec![WorkLifecycle::Open],
        parent_id: Some(parent),
        limit: 20,
        ..WorkCatalogQuery::default()
    };
    assert_filtered_cost_stays_flat(&query, "open", false, |store| {
        store
            .connection
            .execute(
                "UPDATE work_items SET parent_id = ?1 WHERE work_id >= ?2",
                params![
                    parent.0.to_string(),
                    uuid::Uuid::from_u128(PENDING_START).to_string()
                ],
            )
            .unwrap();
    });
}

#[test]
fn all_state_parent_label_catalog_does_not_walk_unrelated_label_history() {
    let parent = WorkId(uuid::Uuid::from_u128(1));
    let query = WorkCatalogQuery {
        parent_id: Some(parent),
        label: Some("ready-to-land".into()),
        limit: 20,
        ..WorkCatalogQuery::default()
    };
    assert_filtered_cost_stays_flat(&query, "completed", true, |store| {
        store
            .connection
            .execute(
                "UPDATE work_items SET parent_id = ?1 WHERE work_id >= ?2",
                params![
                    parent.0.to_string(),
                    uuid::Uuid::from_u128(PENDING_START).to_string()
                ],
            )
            .unwrap();
    });
}

#[test]
fn standalone_assignee_lifecycle_catalog_does_not_walk_other_open_items() {
    let query = WorkCatalogQuery {
        lifecycles: vec![WorkLifecycle::Open],
        assigned_to: Some("target-owner".into()),
        limit: 20,
        ..WorkCatalogQuery::default()
    };
    let pending_start = uuid::Uuid::from_u128(PENDING_START).to_string();
    assert_filtered_cost_stays_flat(&query, "open", false, |store| {
        store
            .connection
            .execute(
                "UPDATE work_items SET assigned_to_key = 'target-owner' WHERE work_id >= ?1",
                params![pending_start],
            )
            .unwrap();
        store
            .connection
            .execute(
                "UPDATE work_items
                 SET assigned_to_key = 'other-owner'
                 WHERE work_id < ?1 AND assigned_to_key IS NULL",
                params![pending_start],
            )
            .unwrap();
    });
}

#[test]
fn terminal_lifecycle_page_does_not_walk_full_completed_history() {
    let store = SqliteStore::open_in_memory().unwrap();
    let expected = (1u128..=4)
        .map(|id| uuid::Uuid::from_u128(id).to_string())
        .collect::<Vec<_>>();
    let query = WorkCatalogQuery {
        lifecycles: vec![WorkLifecycle::Completed],
        limit: 3,
        ..WorkCatalogQuery::default()
    };
    let mut observations = Vec::new();
    let mut previous = 0;
    for count in [100, 10_000, 100_000] {
        seed_projection_rows(&store, previous + 1..count + 1, "completed", false);
        let (ids, steps) = selected_ids_and_steps(&store, &query, true);
        assert_eq!(ids, expected);
        println!("terminal_page nonpending={count} selected=4 vm_steps={steps}");
        observations.push(steps);
        previous = count;
    }
    assert!(
        observations.windows(2).all(|pair| pair[0] == pair[1]),
        "terminal lifecycle page must not walk full completed history: {observations:?}"
    );
}

#[test]
fn labelled_page_does_not_walk_full_label_history() {
    let store = SqliteStore::open_in_memory().unwrap();
    let expected = (1u128..=4)
        .map(|id| uuid::Uuid::from_u128(id).to_string())
        .collect::<Vec<_>>();
    let queries = [
        WorkCatalogQuery {
            lifecycles: vec![WorkLifecycle::Completed],
            label: Some("ready-to-land".into()),
            limit: 3,
            ..WorkCatalogQuery::default()
        },
        WorkCatalogQuery {
            label: Some("ready-to-land".into()),
            limit: 3,
            ..WorkCatalogQuery::default()
        },
    ];
    let mut observations = Vec::new();
    let mut previous = 0;
    for count in [100, 10_000, 100_000] {
        seed_projection_rows(&store, previous + 1..count + 1, "completed", true);
        let mut costs = Vec::new();
        for query in &queries {
            let (ids, steps) = selected_ids_and_steps(&store, query, true);
            assert_eq!(ids, expected);
            costs.push(steps);
        }
        println!("labelled_page nonpending={count} selected=4 vm_steps={costs:?}");
        observations.push(costs);
        previous = count;
    }
    assert!(
        observations.windows(2).all(|pair| pair[0] == pair[1]),
        "labelled page must not walk full label history: {observations:?}"
    );
}

#[test]
fn shared_store_all_state_label_catalog_does_not_walk_other_project_labels() {
    let store = SqliteStore::open_in_memory().unwrap();
    seed_projection_rows(&store, PENDING_START..PENDING_START + 3, "open", true);
    let expected = (PENDING_START..PENDING_START + 3)
        .map(|id| uuid::Uuid::from_u128(id).to_string())
        .collect::<Vec<_>>();
    let query = WorkCatalogQuery {
        label: Some("ready-to-land".into()),
        limit: 20,
        ..WorkCatalogQuery::default()
    };
    let mut observations = Vec::new();
    let mut previous = 0;
    for count in [100, 10_000, 100_000] {
        seed_project_rows(
            &store,
            OTHER_PROJECT,
            previous + 1..count + 1,
            "completed",
            true,
        );
        let mut costs = Vec::new();
        for (project, expected_ids) in [(PROJECT, expected.as_slice()), (EMPTY_PROJECT, &[][..])] {
            for page in [false, true] {
                let (ids, steps) = selected_ids_and_steps_for(&store, project, &query, page);
                assert_eq!(ids, expected_ids);
                costs.push(steps);
            }
        }
        println!("shared_store_noise other_labelled={count} vm_steps={costs:?}");
        observations.push(costs);
        previous = count;
    }
    assert!(
        observations.windows(2).all(|pair| pair[0] == pair[1]),
        "shared-store label listing must not walk matching labels in other projects: {observations:?}"
    );
}

#[test]
fn shared_store_sparse_label_still_skips_unlabelled_project_history() {
    let store = SqliteStore::open_in_memory().unwrap();
    seed_projection_rows(&store, PENDING_START..PENDING_START + 3, "open", true);
    seed_project_rows(
        &store,
        OTHER_PROJECT,
        PENDING_START + 10..PENDING_START + 20,
        "completed",
        false,
    );
    seed_project_rows(
        &store,
        OTHER_PROJECT,
        PENDING_START + 20..PENDING_START + 22,
        "completed",
        true,
    );
    let expected = (PENDING_START..PENDING_START + 3)
        .map(|id| uuid::Uuid::from_u128(id).to_string())
        .collect::<Vec<_>>();
    let query = WorkCatalogQuery {
        label: Some("ready-to-land".into()),
        limit: 20,
        ..WorkCatalogQuery::default()
    };
    let mut observations = Vec::new();
    let mut previous = 0;
    for count in [100, 10_000, 100_000] {
        seed_projection_rows(&store, previous + 1..count + 1, "open", false);
        let mut costs = Vec::new();
        for page in [false, true] {
            let (ids, steps) = selected_ids_and_steps(&store, &query, page);
            assert_eq!(ids, expected);
            costs.push(steps);
        }
        println!("shared_store_sparse unlabelled={count} vm_steps={costs:?}");
        observations.push(costs);
        previous = count;
    }
    assert!(
        observations.windows(2).all(|pair| pair[0] == pair[1]),
        "shared-store sparse label must still skip unlabelled project history: {observations:?}"
    );
}

#[test]
fn shared_store_labelled_text_search_stays_within_budget_despite_other_project_labels() {
    let mut store = SqliteStore::open_in_memory().unwrap();
    let mut request = root_request(PROJECT, "labelled-needle", 1);
    request.title = "labelled needle target".into();
    request.labels = vec!["ready-to-land".into()];
    let target = store
        .create_work(&request, &DevelopmentNoopRedactor)
        .unwrap();
    let mut other = root_request(PROJECT, "zz-short", 2);
    other.title = "zz short target".into();
    other.labels = vec!["ready-to-land".into()];
    let short_target = store.create_work(&other, &DevelopmentNoopRedactor).unwrap();
    seed_project_rows(&store, OTHER_PROJECT, 1..20_001, "completed", true);
    let tight = crate::storage::work::search_budget::Limits {
        vm_steps: 25_000,
        ..Default::default()
    };
    crate::storage::work::search_budget::with_limits(tight, || {
        for (needle, expected_id) in [("needle", target.work_id), ("zz", short_target.work_id)] {
            let query = WorkCatalogQuery {
                label: Some("ready-to-land".into()),
                search: Some(needle.into()),
                limit: 20,
                ..WorkCatalogQuery::default()
            };
            let (page, total, ..) = store
                .query_work_catalog_continuation(&ProjectId(PROJECT.into()), at(10), &query, None)
                .unwrap();
            assert_eq!(total, 1);
            assert_eq!(page.items.len(), 1);
            assert_eq!(page.items[0].work.work_id, expected_id);
        }
    });
}

#[test]
fn shared_store_sparse_label_page_above_probe_cap_skips_unlabelled_history() {
    let store = SqliteStore::open_in_memory().unwrap();
    // One unrelated item in another project forces shared-store page handling,
    // while 128 later labelled items exceed the old 64-step probe cap.
    seed_project_rows(
        &store,
        OTHER_PROJECT,
        PENDING_START + 10_000..PENDING_START + 10_001,
        "completed",
        false,
    );
    seed_projection_rows(&store, PENDING_START..PENDING_START + 128, "open", true);
    let expected = (PENDING_START..PENDING_START + 21)
        .map(|id| uuid::Uuid::from_u128(id).to_string())
        .collect::<Vec<_>>();
    let query = WorkCatalogQuery {
        label: Some("ready-to-land".into()),
        limit: 20,
        ..WorkCatalogQuery::default()
    };
    let mut observations = Vec::new();
    let mut previous = 0;
    for count in [100, 10_000, 100_000] {
        seed_projection_rows(&store, previous + 1..count + 1, "open", false);
        let (ids, steps) = selected_ids_and_steps(&store, &query, true);
        assert_eq!(ids, expected);
        println!("shared_store_sparse_page unlabelled={count} vm_steps={steps}");
        observations.push(steps);
        previous = count;
    }
    assert!(
        observations.windows(2).all(|pair| pair[0] == pair[1]),
        "shared-store sparse label page above cap must not walk unlabelled history: {observations:?}"
    );
}

#[test]
fn shared_store_indexed_labelled_search_stays_fts_led_on_large_projects() {
    let mut store = SqliteStore::open_in_memory().unwrap();
    let mut request = root_request(PROJECT, "unique-note-hit", 1);
    request.title = "ordinary title".into();
    request.labels = vec!["ready-to-land".into()];
    request.notes = vec!["uniquenotevalue inside note".into()];
    let note_hit = store
        .create_work(&request, &DevelopmentNoopRedactor)
        .unwrap();
    seed_projection_rows(&store, 1..20_001, "completed", true);
    seed_project_rows(&store, OTHER_PROJECT, 100_001..120_001, "completed", true);
    let tight = crate::storage::work::search_budget::Limits {
        vm_steps: 25_000,
        ..Default::default()
    };
    crate::storage::work::search_budget::with_limits(tight, || {
        let miss = WorkCatalogQuery {
            label: Some("ready-to-land".into()),
            search: Some("unmatchedneedle".into()),
            limit: 20,
            ..WorkCatalogQuery::default()
        };
        let (page, total, ..) = store
            .query_work_catalog_continuation(&ProjectId(PROJECT.into()), at(10), &miss, None)
            .unwrap();
        assert_eq!(total, 0);
        assert!(page.items.is_empty());

        let hit = WorkCatalogQuery {
            label: Some("ready-to-land".into()),
            search: Some("uniquenotevalue".into()),
            limit: 20,
            ..WorkCatalogQuery::default()
        };
        let (page, total, ..) = store
            .query_work_catalog_continuation(&ProjectId(PROJECT.into()), at(10), &hit, None)
            .unwrap();
        assert_eq!(total, 1);
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].work.work_id, note_hit.work_id);
    });

    // Seed wide matching notes in another project: narrow-key materialization
    // must not stage or fetch their payloads when filtering for PROJECT.
    {
        let tx = store.connection.unchecked_transaction().unwrap();
        {
            let mut insert = tx
                .prepare(
                    "INSERT INTO work_note_fts
                     (work_id, locator, family, layer, generation, position, fields_json, search_text)
                     VALUES (?1, ?2, 'observations', 2, 1, ?3, ?4, ?5)",
                )
                .unwrap();
            let padding = "x".repeat(16 * 1024);
            for i in 0..16_u128 {
                let text = format!("otherprojectwide {i} {padding}");
                let fields_json = serde_json::to_string(&vec![&text]).unwrap();
                insert
                    .execute(params![
                        uuid::Uuid::from_u128(100_001 + i).to_string(),
                        format!("other-wide-{i:02}"),
                        i64::try_from(i + 1).unwrap(),
                        fields_json,
                        text,
                    ])
                    .unwrap();
            }
        }
        tx.commit().unwrap();
    }
    crate::storage::work::search_budget::with_limits(tight, || {
        let other_only = WorkCatalogQuery {
            label: Some("ready-to-land".into()),
            search: Some("otherprojectwide".into()),
            limit: 20,
            ..WorkCatalogQuery::default()
        };
        let (page, total, ..) = store
            .query_work_catalog_continuation(&ProjectId(PROJECT.into()), at(10), &other_only, None)
            .unwrap();
        assert_eq!(total, 0);
        assert!(page.items.is_empty());
    });

    // Verify the production note-search SQL runs work_note_fts MATCH once and
    // fetches note payloads by rowid only after eligibility filtering.
    let hit = WorkCatalogQuery {
        label: Some("ready-to-land".into()),
        search: Some("uniquenotevalue".into()),
        limit: 20,
        ..WorkCatalogQuery::default()
    };
    let (sql, parameters) = super::super::note_search::note_search_sql(
        &store.connection,
        &ProjectId(PROJECT.into()),
        at(10),
        &hit,
        "uniquenotevalue",
    )
    .unwrap();
    let explain = format!("EXPLAIN QUERY PLAN {sql}");
    let mut statement = store.connection.prepare(&explain).unwrap();
    let plan = statement
        .query_map(rusqlite::params_from_iter(parameters.iter()), |row| {
            row.get::<_, String>(3)
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    let fts_match_scans = plan
        .iter()
        .filter(|line| line.contains("VIRTUAL TABLE INDEX") && line.contains(":M"))
        .count();
    assert_eq!(
        fts_match_scans, 1,
        "indexed note eligibility must run work_note_fts MATCH once: {plan:?}"
    );
    let rowid_fetches = plan
        .iter()
        .filter(|line| line.contains("note VIRTUAL TABLE INDEX 0:="))
        .count();
    assert_eq!(
        rowid_fetches, 1,
        "eligible note payloads must be fetched by rowid lookup: {plan:?}"
    );
}

#[test]
fn indexed_ready_note_search_classifies_repeated_hits_on_one_item_once() {
    fn measure_vm_steps(prerequisite_count: u128, extra_matching_notes: usize) -> usize {
        let mut store = SqliteStore::open_in_memory().unwrap();
        let mut request = root_request(PROJECT, "repeated-note-hit", 1);
        request.title = "ordinary ready title".into();
        request.notes = vec!["repeatedneedle initial note".into()];
        let item = store
            .create_work(&request, &DevelopmentNoopRedactor)
            .unwrap();
        if prerequisite_count > 0 {
            seed_projection_rows(&store, 1..prerequisite_count + 1, "completed", false);
            let event_id: String = store
                .connection
                .query_row(
                    "SELECT latest_event_id FROM work_items WHERE work_id = ?1",
                    params![item.work_id.0.to_string()],
                    |row| row.get(0),
                )
                .unwrap();
            let tx = store.connection.unchecked_transaction().unwrap();
            {
                let mut insert = tx
                    .prepare(
                        "INSERT INTO work_prerequisites (work_id, prerequisite_id, event_id) VALUES (?1, ?2, ?3)",
                    )
                    .unwrap();
                for n in 1..=prerequisite_count {
                    insert
                        .execute(params![
                            item.work_id.0.to_string(),
                            uuid::Uuid::from_u128(n).to_string(),
                            event_id.as_str(),
                        ])
                        .unwrap();
                }
            }
            tx.commit().unwrap();
        }
        if extra_matching_notes > 0 {
            let tx = store.connection.unchecked_transaction().unwrap();
            {
                let mut insert = tx
                    .prepare(
                        "INSERT INTO work_note_fts
                         (work_id, locator, family, layer, generation, position, fields_json, search_text)
                         VALUES (?1, ?2, 'observations', 2, 1, ?3, ?4, ?5)",
                    )
                    .unwrap();
                for i in 0..extra_matching_notes {
                    let text = format!("repeatedneedle observation {i}");
                    let fields_json = serde_json::to_string(&vec![&text]).unwrap();
                    insert
                        .execute(params![
                            item.work_id.0.to_string(),
                            format!("obs-{i:04}"),
                            i64::try_from(100 + i).unwrap(),
                            fields_json,
                            text,
                        ])
                        .unwrap();
                }
            }
            tx.commit().unwrap();
        }
        let query = WorkCatalogQuery {
            availabilities: vec![WorkAvailability::Ready],
            search: Some("repeatedneedle".into()),
            limit: 20,
            ..WorkCatalogQuery::default()
        };
        let (page, total, ..) = store
            .query_work_catalog_continuation(&ProjectId(PROJECT.into()), at(10), &query, None)
            .unwrap();
        assert_eq!(total, 1);
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].work.work_id, item.work_id);
        let (sql, parameters) = super::super::note_search::note_search_sql(
            &store.connection,
            &ProjectId(PROJECT.into()),
            at(10),
            &query,
            "repeatedneedle",
        )
        .unwrap();
        let total_steps = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = std::sync::Arc::clone(&total_steps);
        store
            .connection
            .progress_handler(
                1,
                Some(move || {
                    counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    false
                }),
            )
            .unwrap();
        let mut stmt = store.connection.prepare(&sql).unwrap();
        let rows = stmt
            .query_map(rusqlite::params_from_iter(parameters.iter()), |row| {
                row.get::<_, String>(0)
            })
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        drop(stmt);
        store
            .connection
            .progress_handler(0, None::<fn() -> bool>)
            .unwrap();
        assert_eq!(rows.len(), 1 + extra_matching_notes);
        total_steps.load(std::sync::atomic::Ordering::Relaxed)
    }

    let delta_no_prereqs = measure_vm_steps(0, 40) - measure_vm_steps(0, 0);
    let delta_with_80_prereqs = measure_vm_steps(80, 40) - measure_vm_steps(80, 0);
    assert!(
        delta_with_80_prereqs <= delta_no_prereqs + 2_000,
        "repeated matching notes on one ready item must not multiply prerequisite checks: delta_no_prereqs={delta_no_prereqs}, delta_with_80_prereqs={delta_with_80_prereqs}"
    );
}

#[test]
fn child_requirement_without_parent_refuses_before_label_probe() {
    let store = SqliteStore::open_in_memory().unwrap();
    seed_projection_rows(&store, 1..101, "open", true);
    seed_project_rows(&store, OTHER_PROJECT, 1_001..1_101, "completed", true);
    let steps = std::sync::Arc::new(std::sync::atomic::AtomicI32::new(0));
    let counter = std::sync::Arc::clone(&steps);
    store
        .connection
        .progress_handler(
            1,
            Some(move || {
                counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                false
            }),
        )
        .unwrap();
    let query = WorkCatalogQuery {
        child_requirement: Some(ChildRequirement::Required),
        label: Some("ready-to-land".into()),
        limit: 20,
        ..WorkCatalogQuery::default()
    };
    let page_err = select_catalog_page_ids(
        &store.connection,
        &ProjectId(PROJECT.into()),
        at(1),
        &query,
        None,
    )
    .unwrap_err();
    let sql_err = work_catalog_sql(
        &store.connection,
        &ProjectId(PROJECT.into()),
        at(1),
        &query,
        false,
        None,
    )
    .unwrap_err();
    store
        .connection
        .progress_handler(0, None::<fn() -> bool>)
        .unwrap();
    assert!(
        matches!(page_err, StoreError::InvalidWork(_)),
        "{page_err:?}"
    );
    assert!(matches!(sql_err, StoreError::InvalidWork(_)), "{sql_err:?}");
    assert_eq!(
        steps.load(std::sync::atomic::Ordering::Relaxed),
        0,
        "invalid child_requirement without parent must fail before any SQL read"
    );
}
