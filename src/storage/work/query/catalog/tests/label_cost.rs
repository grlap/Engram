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
            let result = store
                .query_work_catalog_continuation(&ProjectId(PROJECT.into()), at(10), &query, None)
                .unwrap();
            assert_eq!(result.first_page_total, 1);
            assert_eq!(result.page.items.len(), 1);
            assert_eq!(result.page.items[0].work.work_id, expected_id);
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
        let result = store
            .query_work_catalog_continuation(&ProjectId(PROJECT.into()), at(10), &miss, None)
            .unwrap();
        assert_eq!(result.first_page_total, 0);
        assert_eq!(result.page.items.len(), 0);

        let hit = WorkCatalogQuery {
            label: Some("ready-to-land".into()),
            search: Some("uniquenotevalue".into()),
            limit: 20,
            ..WorkCatalogQuery::default()
        };
        let result = store
            .query_work_catalog_continuation(&ProjectId(PROJECT.into()), at(10), &hit, None)
            .unwrap();
        assert_eq!(result.first_page_total, 1);
        assert_eq!(result.page.items.len(), 1);
        assert_eq!(result.page.items[0].work.work_id, note_hit.work_id);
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
        let result = store
            .query_work_catalog_continuation(&ProjectId(PROJECT.into()), at(10), &other_only, None)
            .unwrap();
        assert_eq!(result.first_page_total, 0);
        assert_eq!(result.page.items.len(), 0);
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
        let result = store
            .query_work_catalog_continuation(&ProjectId(PROJECT.into()), at(10), &query, None)
            .unwrap();
        assert_eq!(result.first_page_total, 1);
        assert_eq!(result.page.items.len(), 1);
        assert_eq!(result.page.items[0].work.work_id, item.work_id);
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

fn seed_priority_projection_rows(
    store: &SqliteStore,
    template: &WorkItem,
    ids: std::ops::Range<u128>,
    lifecycle: &str,
    priority: i32,
    labelled: bool,
) {
    let transaction = store.connection.unchecked_transaction().unwrap();
    {
        let mut item = transaction
            .prepare(
                "INSERT INTO work_items (
                     work_id, project_id, short_ref, root_id, child_requirement,
                     lifecycle, priority, revision, created_at_ms, updated_at_ms, item_json
                 ) VALUES (?1, ?2, ?3, ?1, 'required', ?4, ?5, 1, 0, 0, ?6)",
            )
            .unwrap();
        let mut label = transaction
            .prepare("INSERT INTO work_item_labels VALUES (?1, 'ready-to-land')")
            .unwrap();
        let labels = if labelled {
            vec!["ready-to-land".into()]
        } else {
            Vec::new()
        };
        let work_lifecycle = match lifecycle {
            "open" => WorkLifecycle::Open,
            "completed" => WorkLifecycle::Completed,
            _ => WorkLifecycle::Cancelled,
        };
        for id in ids {
            let work_id = WorkId(uuid::Uuid::from_u128(id));
            let short_ref = format!("w-{id:012x}");
            let mut work = template.clone();
            work.work_id = work_id;
            work.project_id = ProjectId(PROJECT.into());
            work.short_ref = short_ref.clone();
            work.root_id = work_id;
            work.title = format!("Item {id}");
            work.priority = priority;
            work.labels = labels.clone();
            work.lifecycle = work_lifecycle;
            work.active_run_id = None;
            work.restored = lifecycle == "open";
            let json = serde_json::to_vec(&work).unwrap();
            item.execute(params![
                work_id.0.to_string(),
                PROJECT,
                short_ref,
                lifecycle,
                priority,
                json
            ])
            .unwrap();
            if labelled {
                label.execute([work_id.0.to_string()]).unwrap();
            }
        }
    }
    transaction.commit().unwrap();
}

#[test]
fn exploratory_continuation_pages_stay_proportional_to_page_size_across_large_sets() {
    let mut template_store = SqliteStore::open_in_memory().unwrap();
    let template = template_store
        .create_work(
            &root_request(PROJECT, "Template", 0),
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    drop(template_store);

    let store = SqliteStore::open_in_memory().unwrap();
    let project = ProjectId(PROJECT.into());
    // Seed a fixed window of target items right after the anchor, all open at
    // priority 2 (default-like equal-priority queue):
    // - Anchor: PENDING_START, followed by 5 items at PENDING_START + 1..=5.
    // Growing batches add thousands of earlier AND later matching open items
    // AT THE SAME PRIORITY (priority 2), exercising equal-priority ready
    // continuations alongside default open `ls`, `ls --all`, and labelled `ls`.
    seed_priority_projection_rows(
        &store,
        &template,
        PENDING_START..PENDING_START + 6,
        "open",
        2,
        true,
    );
    let anchor = WorkId(uuid::Uuid::from_u128(PENDING_START));
    let expected: Vec<WorkId> = (PENDING_START + 1..PENDING_START + 5)
        .map(|id| WorkId(uuid::Uuid::from_u128(id)))
        .collect();

    let default_open_query = WorkCatalogQuery {
        lifecycles: vec![WorkLifecycle::Open],
        after: Some(anchor),
        limit: 4,
        ..WorkCatalogQuery::default()
    };
    let all_id_query = WorkCatalogQuery {
        after: Some(anchor),
        limit: 4,
        ..WorkCatalogQuery::default()
    };
    let labelled_id_query = WorkCatalogQuery {
        label: Some("ready-to-land".into()),
        after: Some(anchor),
        limit: 4,
        ..WorkCatalogQuery::default()
    };
    let ready_query = WorkCatalogQuery {
        lifecycles: vec![WorkLifecycle::Open],
        availabilities: vec![WorkAvailability::Ready],
        ready_priority_order: true,
        after: Some(anchor),
        after_priority: Some(2),
        limit: 4,
        ..WorkCatalogQuery::default()
    };

    let measure_continuation = |query: &WorkCatalogQuery, total: usize| -> (Vec<WorkId>, i32) {
        crate::storage::reset_work_catalog_count_queries();
        crate::storage::work::reset_work_item_projection_decode_count();
        let vm_steps = std::sync::Arc::new(std::sync::atomic::AtomicI32::new(0));
        let counter = std::sync::Arc::clone(&vm_steps);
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
        let continuation = store
            .query_work_catalog_continuation(
                &project,
                at(10),
                query,
                Some(ListingExpectation::Live {
                    observed_at: at(10),
                    project_position: 0,
                    first_page_total: total,
                    shown_before: 1,
                }),
            )
            .unwrap();
        store
            .connection
            .progress_handler(0, None::<fn() -> bool>)
            .unwrap();
        assert_eq!(
            crate::storage::work_catalog_count_queries(),
            0,
            "exploratory continuation must not run a count/membership scan"
        );
        assert_eq!(
            crate::storage::work_catalog_classified_queries(),
            1,
            "exploratory continuation must run only the bounded page query"
        );
        assert_eq!(
            crate::storage::work::work_item_projection_decode_count(),
            continuation.page.items.len(),
            "continuation must decode only the selected page rows"
        );
        assert!(continuation.page.next_after.is_some());
        (
            continuation
                .page
                .items
                .into_iter()
                .map(|row| row.work.work_id)
                .collect(),
            vm_steps.load(std::sync::atomic::Ordering::Relaxed),
        )
    };

    let mut observations = Vec::new();
    let mut previous = 0u128;
    for batch in [100u128, 2_000, 10_000] {
        // Equal-priority (priority 2) open ready items BEFORE the anchor and
        // AFTER the window, plus higher/lower priority items.
        seed_priority_projection_rows(&store, &template, previous + 1..batch + 1, "open", 2, true);
        seed_priority_projection_rows(
            &store,
            &template,
            PENDING_START + 100 + previous..PENDING_START + 100 + batch,
            "open",
            2,
            true,
        );
        let total = usize::try_from(batch * 2 + 6).unwrap();
        let mut costs = Vec::new();
        for query in [
            &default_open_query,
            &all_id_query,
            &labelled_id_query,
            &ready_query,
        ] {
            let (ids, steps) = measure_continuation(query, total);
            assert_eq!(ids, expected);
            costs.push(steps);
        }
        println!("live_continuation equal_priority total={total} page=4 vm_steps={costs:?}");
        observations.push(costs);
        previous = batch;
    }
    // Scaling equal-priority matching rows 100x must keep continuation VM steps
    // bounded to O(page size) across default open ls, ls --all, labelled ls,
    // and equal-priority ls --ready.
    for mode in 0..4 {
        let small = observations[0][mode];
        let large = observations[2][mode];
        assert!(
            large <= small * 2,
            "continuation mode {mode} grew disproportionately across 100x equal-priority set: {observations:?}"
        );
    }

    // Reprioritizing or removing the anchor itself still seeks cleanly after
    // the carried (priority, ID) or ID tuple with the same bounded work.
    store
        .connection
        .execute(
            "UPDATE work_items SET priority = 0 WHERE work_id = ?1",
            params![anchor.0.to_string()],
        )
        .unwrap();
    let (ready_ids, ready_steps_reprioritized) = measure_continuation(&ready_query, 20_006);
    assert_eq!(ready_ids, expected);
    assert!(ready_steps_reprioritized <= observations[0][3] * 2);

    store
        .connection
        .execute(
            "DELETE FROM work_item_labels WHERE work_id = ?1",
            params![anchor.0.to_string()],
        )
        .unwrap();
    store
        .connection
        .execute(
            "DELETE FROM work_items WHERE work_id = ?1",
            params![anchor.0.to_string()],
        )
        .unwrap();
    for (mode, query) in [
        &default_open_query,
        &all_id_query,
        &labelled_id_query,
        &ready_query,
    ]
    .into_iter()
    .enumerate()
    {
        let (ids, steps) = measure_continuation(query, 20_006);
        assert_eq!(ids, expected);
        assert!(
            steps <= observations[0][mode] * 2,
            "removed-anchor continuation mode {mode} exceeded page-proportional bound: {steps} vs {}",
            observations[0][mode]
        );
    }
}

#[test]
fn ready_continuation_crossing_into_large_priority_band_stays_page_proportional() {
    let mut template_store = SqliteStore::open_in_memory().unwrap();
    let template = template_store
        .create_work(
            &root_request(PROJECT, "Template", 0),
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    drop(template_store);

    let store = SqliteStore::open_in_memory().unwrap();
    let project = ProjectId(PROJECT.into());
    // One older p1 anchor (before all p2 IDs) and one newer p1 anchor (after all
    // p2 IDs): both cross into the large p2 band and must return the smallest p2
    // work_ids in O(page) SQLite VM steps without sorting the whole p2 tier.
    let older_p1 = WorkId(uuid::Uuid::from_u128(1));
    let newer_p1 = WorkId(uuid::Uuid::from_u128(PENDING_START + 500_000));
    seed_priority_projection_rows(&store, &template, 1..2, "open", 1, false);
    seed_priority_projection_rows(
        &store,
        &template,
        PENDING_START + 500_000..PENDING_START + 500_001,
        "open",
        1,
        false,
    );
    seed_priority_projection_rows(
        &store,
        &template,
        PENDING_START..PENDING_START + 6,
        "open",
        2,
        false,
    );
    let expected_p2: Vec<WorkId> = (PENDING_START..PENDING_START + 4)
        .map(|id| WorkId(uuid::Uuid::from_u128(id)))
        .collect();

    let measure = |after: WorkId, total: usize| -> (Vec<WorkId>, i32) {
        let query = WorkCatalogQuery {
            lifecycles: vec![WorkLifecycle::Open],
            availabilities: vec![WorkAvailability::Ready],
            ready_priority_order: true,
            after: Some(after),
            after_priority: Some(1),
            limit: 4,
            ..WorkCatalogQuery::default()
        };
        crate::storage::reset_work_catalog_count_queries();
        let vm_steps = std::sync::Arc::new(std::sync::atomic::AtomicI32::new(0));
        let counter = std::sync::Arc::clone(&vm_steps);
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
        let continuation = store
            .query_work_catalog_continuation(
                &project,
                at(10),
                &query,
                Some(ListingExpectation::Live {
                    observed_at: at(10),
                    project_position: 0,
                    first_page_total: total,
                    shown_before: 1,
                }),
            )
            .unwrap();
        store
            .connection
            .progress_handler(0, None::<fn() -> bool>)
            .unwrap();
        assert_eq!(crate::storage::work_catalog_count_queries(), 0);
        assert!(continuation.page.next_after.is_some());
        (
            continuation
                .page
                .items
                .into_iter()
                .map(|row| row.work.work_id)
                .collect(),
            vm_steps.load(std::sync::atomic::Ordering::Relaxed),
        )
    };

    let mut observations = Vec::new();
    let mut previous = 0u128;
    for batch in [200u128, 4_000, 20_000] {
        seed_priority_projection_rows(
            &store,
            &template,
            PENDING_START + 100 + previous..PENDING_START + 100 + batch,
            "open",
            2,
            false,
        );
        let total = usize::try_from(batch + 8).unwrap();
        let (ids_newer, steps_newer) = measure(newer_p1, total);
        assert_eq!(ids_newer, expected_p2);
        // From older_p1, newer_p1 is still at p1 so the page yields [newer_p1, p2[0..3]].
        let (ids_older, steps_older) = measure(older_p1, total);
        assert_eq!(
            ids_older,
            vec![newer_p1, expected_p2[0], expected_p2[1], expected_p2[2]]
        );
        println!(
            "live_continuation priority_crossing p2_count={batch} newer_p1_steps={steps_newer} older_p1_steps={steps_older}"
        );
        observations.push((steps_newer, steps_older));
        previous = batch;
    }
    assert!(
        observations[2].0 <= observations[0].0 * 2,
        "newer p1 crossing into large p2 band grew disproportionately: {observations:?}"
    );
    assert!(
        observations[2].1 <= observations[0].1 * 2,
        "older p1 crossing into large p2 band grew disproportionately: {observations:?}"
    );

    // Growing the already-emitted source priority band (p2: 5,000 -> 12,000 ->
    // 25,000 items before the anchor) while crossing into a post-cap p3 suffix
    // (4,500 items > 4,096 cap) must pick the narrower work_items_catalog_after
    // suffix in lockstep rather than rereading the entire emitted p2 band.
    let source_band_store = SqliteStore::open_in_memory().unwrap();
    let p2_end: u128 = 100_000;
    let p3_start: u128 = 200_000;
    let p2_anchor = WorkId(uuid::Uuid::from_u128(p2_end));
    seed_priority_projection_rows(
        &source_band_store,
        &template,
        p2_end..p2_end + 1,
        "open",
        2,
        false,
    );
    seed_priority_projection_rows(
        &source_band_store,
        &template,
        p3_start..p3_start + 4_500,
        "open",
        3,
        false,
    );
    let expected_p3: Vec<WorkId> = (p3_start..p3_start + 4)
        .map(|id| WorkId(uuid::Uuid::from_u128(id)))
        .collect();
    let mut source_band_steps = Vec::new();
    let mut seeded_p2 = 0u128;
    for source_count in [5_000u128, 12_000, 25_000] {
        seed_priority_projection_rows(
            &source_band_store,
            &template,
            p2_end - source_count..p2_end - seeded_p2,
            "open",
            2,
            false,
        );
        seeded_p2 = source_count;
        let query = WorkCatalogQuery {
            lifecycles: vec![WorkLifecycle::Open],
            availabilities: vec![WorkAvailability::Ready],
            ready_priority_order: true,
            after: Some(p2_anchor),
            after_priority: Some(2),
            limit: 4,
            ..WorkCatalogQuery::default()
        };
        crate::storage::reset_work_catalog_count_queries();
        let vm_steps = std::sync::Arc::new(std::sync::atomic::AtomicI32::new(0));
        let counter = std::sync::Arc::clone(&vm_steps);
        source_band_store
            .connection
            .progress_handler(
                1,
                Some(move || {
                    counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    false
                }),
            )
            .unwrap();
        let continuation = source_band_store
            .query_work_catalog_continuation(
                &project,
                at(10),
                &query,
                Some(ListingExpectation::Live {
                    observed_at: at(10),
                    project_position: 0,
                    first_page_total: usize::try_from(source_count + 4_501).unwrap(),
                    shown_before: usize::try_from(source_count + 1).unwrap(),
                }),
            )
            .unwrap();
        source_band_store
            .connection
            .progress_handler(0, None::<fn() -> bool>)
            .unwrap();
        assert_eq!(crate::storage::work_catalog_count_queries(), 0);
        assert!(continuation.page.next_after.is_some());
        let ids: Vec<WorkId> = continuation
            .page
            .items
            .into_iter()
            .map(|row| row.work.work_id)
            .collect();
        assert_eq!(ids, expected_p3);
        let steps = vm_steps.load(std::sync::atomic::Ordering::Relaxed);
        println!(
            "live_continuation priority_crossing_growing_source p2_emitted={source_count} steps={steps}"
        );
        source_band_steps.push(steps);
    }
    assert!(
        source_band_steps[2] <= source_band_steps[0] * 2,
        "crossing from a growing emitted p2 band into a fixed post-cap p3 suffix must not reread p2: {source_band_steps:?}"
    );
}

#[test]
fn sparse_interleaved_continuations_stay_page_proportional() {
    let mut template_store = SqliteStore::open_in_memory().unwrap();
    let template = template_store
        .create_work(
            &root_request(PROJECT, "Template", 0),
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    drop(template_store);

    let store = SqliteStore::open_in_memory().unwrap();
    let project = ProjectId(PROJECT.into());
    // Seed 1 matching open p2 anchor, then interleaved batches where 1 in 16
    // (~6.25%) rows is an open p2 item and the rest alternate completed p2 and
    // open p3 rows. With limit = 20, finding 21 matching rows requires stepping
    // across multiple bounded windows rather than falling back to a full scan.
    let anchor = WorkId(uuid::Uuid::from_u128(1));
    seed_priority_projection_rows(&store, &template, 1..2, "open", 2, false);

    let seed_interleaved = |range: std::ops::Range<u128>| {
        let transaction = store.connection.unchecked_transaction().unwrap();
        {
            let mut item = transaction
                .prepare(
                    "INSERT INTO work_items (
                         work_id, project_id, short_ref, root_id, child_requirement,
                         lifecycle, priority, revision, created_at_ms, updated_at_ms, item_json
                     ) VALUES (?1, ?2, ?3, ?1, 'required', ?4, ?5, 1, 0, 0, ?6)",
                )
                .unwrap();
            for id in range {
                let work_id = WorkId(uuid::Uuid::from_u128(id));
                let short_ref = format!("w-{id:012x}");
                let (lifecycle_str, lifecycle, priority) = if id % 16 == 0 {
                    ("open", WorkLifecycle::Open, 2)
                } else if id % 2 == 0 {
                    ("completed", WorkLifecycle::Completed, 2)
                } else {
                    ("open", WorkLifecycle::Open, 3)
                };
                let mut work = template.clone();
                work.work_id = work_id;
                work.project_id = ProjectId(PROJECT.into());
                work.short_ref = short_ref.clone();
                work.root_id = work_id;
                work.title = format!("Interleaved {id}");
                work.priority = priority;
                work.lifecycle = lifecycle;
                work.active_run_id = None;
                work.restored = lifecycle == WorkLifecycle::Open;
                let json = serde_json::to_vec(&work).unwrap();
                item.execute(params![
                    work_id.0.to_string(),
                    PROJECT,
                    short_ref,
                    lifecycle_str,
                    priority,
                    json
                ])
                .unwrap();
            }
        }
        transaction.commit().unwrap();
    };

    let open_query = WorkCatalogQuery {
        lifecycles: vec![WorkLifecycle::Open],
        after: Some(anchor),
        limit: 20,
        ..WorkCatalogQuery::default()
    };
    let ready_query = WorkCatalogQuery {
        lifecycles: vec![WorkLifecycle::Open],
        availabilities: vec![WorkAvailability::Ready],
        ready_priority_order: true,
        after: Some(anchor),
        after_priority: Some(2),
        limit: 20,
        ..WorkCatalogQuery::default()
    };

    let expected_ready: Vec<WorkId> = (1..=20)
        .map(|k| WorkId(uuid::Uuid::from_u128(k * 16)))
        .collect();

    let measure = |query: &WorkCatalogQuery, total: usize| -> (Vec<WorkId>, i32) {
        crate::storage::reset_work_catalog_count_queries();
        let vm_steps = std::sync::Arc::new(std::sync::atomic::AtomicI32::new(0));
        let counter = std::sync::Arc::clone(&vm_steps);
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
        let continuation = store
            .query_work_catalog_continuation(
                &project,
                at(10),
                query,
                Some(ListingExpectation::Live {
                    observed_at: at(10),
                    project_position: 0,
                    first_page_total: total,
                    shown_before: 1,
                }),
            )
            .unwrap();
        store
            .connection
            .progress_handler(0, None::<fn() -> bool>)
            .unwrap();
        assert_eq!(crate::storage::work_catalog_count_queries(), 0);
        assert!(continuation.page.next_after.is_some());
        (
            continuation
                .page
                .items
                .into_iter()
                .map(|row| row.work.work_id)
                .collect(),
            vm_steps.load(std::sync::atomic::Ordering::Relaxed),
        )
    };

    let mut observations = Vec::new();
    let mut previous = 2u128;
    for end in [402u128, 4_002, 20_002] {
        seed_interleaved(previous..end);
        let total = usize::try_from(end).unwrap();
        let (open_ids, open_steps) = measure(&open_query, total);
        assert_eq!(open_ids.len(), 20);
        let (ready_ids, ready_steps) = measure(&ready_query, total);
        assert_eq!(ready_ids, expected_ready);
        println!(
            "live_continuation sparse_interleaved rows={total} open_steps={open_steps} ready_steps={ready_steps}"
        );
        observations.push((open_steps, ready_steps));
        previous = end;
    }
    assert!(
        observations[2].0 <= observations[0].0 * 2,
        "sparse interleaved open ls grew disproportionately: {observations:?}"
    );
    assert!(
        observations[2].1 <= observations[0].1 * 2,
        "sparse interleaved ready ls grew disproportionately: {observations:?}"
    );
}

#[test]
fn live_note_search_continuation_skips_prior_items_and_bounds_suffix_payloads() {
    let mut store = SqliteStore::open_in_memory().unwrap();
    let project = ProjectId(PROJECT.into());
    // Seed 28 open items at priority 2 with unrelated titles (matched only in notes).
    let mut created = Vec::new();
    for i in 0..28 {
        let mut req = root_request(PROJECT, &format!("Search item {i:02}"), i64::from(i + 1));
        req.priority = 2;
        created.push(store.create_work(&req, &DevelopmentNoopRedactor).unwrap());
    }
    created.sort_by_key(|work| work.work_id.0);
    let anchor = created[5].work_id;
    let target_first = created[6].work_id;
    let target_second = created[7].work_id;

    // Seed matching notes directly in work_note_fts:
    // - Earlier items 0..=5 get huge 32 KiB matching notes (must be skipped by seek).
    // - Targets 6 and 7 get TWO small matching notes each (earliest position must win).
    // - Lookahead item 8 gets a small matching note.
    // - Suffix items 9..28 get huge 32 KiB matching notes (must not be loaded past lookahead).
    let huge = "z".repeat(32 * 1024);
    {
        let tx = store.connection.unchecked_transaction().unwrap();
        {
            let mut insert = tx
                .prepare(
                    "INSERT INTO work_note_fts
                     (work_id, locator, family, layer, generation, position, fields_json, search_text)
                     VALUES (?1, ?2, 'notes', 2, 1, ?3, ?4, ?5)",
                )
                .unwrap();
            for (idx, item) in created.iter().enumerate() {
                if idx <= 5 || idx >= 9 {
                    let text = format!("continueneedle zz prior-or-tail-{idx:02} {huge}");
                    let fields_json = serde_json::to_string(&vec![&text]).unwrap();
                    insert
                        .execute(params![
                            item.work_id.0.to_string(),
                            format!("wide-loc-{idx:02}"),
                            i64::try_from(idx + 1).unwrap(),
                            fields_json,
                            text,
                        ])
                        .unwrap();
                } else {
                    // Insert later position first so ordering by (layer, generation, position) is proven.
                    for (pos, suffix) in [(20i64, "later"), (10i64, "earliest")] {
                        let text = format!("continueneedle zz target-{idx:02}-{suffix}");
                        let fields_json = serde_json::to_string(&vec![&text]).unwrap();
                        insert
                            .execute(params![
                                item.work_id.0.to_string(),
                                format!("target-{idx:02}-{suffix}"),
                                pos,
                                fields_json,
                                text,
                            ])
                            .unwrap();
                    }
                    // On target_first (idx == 6), also append:
                    // - An earlier FTS false-positive row (pos=5) to prove the
                    //   note_count > 1 fallback advances to pos=10.
                    // - 24 huge 32 KiB matching notes AFTER pos=10 (~768 KiB) to
                    //   prove payload loading stops at the item's earliest match.
                    if idx == 6 {
                        let fp_fields = serde_json::to_string(&vec!["unrelated"]).unwrap();
                        insert
                            .execute(params![
                                item.work_id.0.to_string(),
                                "target-06-false-positive",
                                5i64,
                                fp_fields,
                                "continueneedle false positive",
                            ])
                            .unwrap();
                        for extra in 0..24i64 {
                            let text =
                                format!("continueneedle zz target-06-wide-{extra:02} {huge}");
                            let fields_json = serde_json::to_string(&vec![&text]).unwrap();
                            insert
                                .execute(params![
                                    item.work_id.0.to_string(),
                                    format!("target-06-wide-{extra:02}"),
                                    30 + extra,
                                    fields_json,
                                    text,
                                ])
                                .unwrap();
                        }
                    }
                }
            }
        }
        tx.commit().unwrap();
    }

    // Over 1.6 MiB of huge matching notes across prior items, tail items, AND
    // 24 later matching notes on target_first itself. A tight byte AND record
    // allowance fails if prior items, tail items past lookahead, OR later notes
    // after target_first's earliest match have their payloads loaded.
    let tight_fts = crate::storage::work::search_budget::Limits {
        bytes: 64 * 1024,
        records: 64,
        ..Default::default()
    };
    crate::storage::work::search_budget::with_limits(tight_fts, || {
        for ready in [false, true] {
            let query = WorkCatalogQuery {
                lifecycles: vec![WorkLifecycle::Open],
                availabilities: if ready {
                    vec![WorkAvailability::Ready]
                } else {
                    Vec::new()
                },
                ready_priority_order: ready,
                search: Some("continueneedle".into()),
                after: Some(anchor),
                after_priority: ready.then_some(2),
                limit: 2,
                ..WorkCatalogQuery::default()
            };
            let result = store
                .query_work_catalog_continuation(
                    &project,
                    at(100),
                    &query,
                    Some(ListingExpectation::Live {
                        observed_at: at(100),
                        project_position: 0,
                        first_page_total: 28,
                        shown_before: 6,
                    }),
                )
                .unwrap();
            let ids: Vec<WorkId> = result
                .page
                .items
                .iter()
                .map(|row| row.work.work_id)
                .collect();
            assert_eq!(ids, vec![target_first, target_second], "ready={ready}");
            assert!(result.page.next_after.is_some(), "ready={ready}");
            assert_eq!(
                result.note_matches.len(),
                3,
                "only limit+1 lookahead note matches should be materialized (ready={ready})"
            );
            assert_eq!(
                result.note_matches[&target_first.0].locator,
                "target-06-earliest"
            );
            assert_eq!(
                result.note_matches[&target_second.0].locator,
                "target-07-earliest"
            );
        }

        // Unindexed 2-char literal search also applies the seek bound and stops
        // at page lookahead without charging prior or tail payloads.
        let short_query = WorkCatalogQuery {
            lifecycles: vec![WorkLifecycle::Open],
            search: Some("zz".into()),
            after: Some(anchor),
            limit: 2,
            ..WorkCatalogQuery::default()
        };
        let short = store
            .query_work_catalog_continuation(
                &project,
                at(100),
                &short_query,
                Some(ListingExpectation::Live {
                    observed_at: at(100),
                    project_position: 0,
                    first_page_total: 28,
                    shown_before: 6,
                }),
            )
            .unwrap();
        let short_ids: Vec<WorkId> = short
            .page
            .items
            .iter()
            .map(|row| row.work.work_id)
            .collect();
        assert_eq!(short_ids, vec![target_first, target_second]);
        assert!(short.page.next_after.is_some());
        assert_eq!(short.note_matches.len(), 3);
        assert_eq!(
            short.note_matches[&target_first.0].locator,
            "target-06-earliest"
        );
        assert_eq!(
            short.note_matches[&target_second.0].locator,
            "target-07-earliest"
        );
    });

    // Verify the live FTS note-search stream executes work_note_fts MATCH once
    // and reads narrow metadata columns from work_note_fts_content by INTEGER
    // PRIMARY KEY rather than looking up full FTS5 rows (which load fields_json
    // and search_text).
    let plan_query = WorkCatalogQuery {
        lifecycles: vec![WorkLifecycle::Open],
        search: Some("continueneedle".into()),
        after: Some(anchor),
        limit: 2,
        ..WorkCatalogQuery::default()
    };
    let (stream_sql, stream_params) = super::super::note_search::live_note_search_item_stream_sql(
        &store.connection,
        &project,
        at(100),
        &plan_query,
        Some("\"continueneedle\"".into()),
    )
    .unwrap();
    let explain = format!("EXPLAIN QUERY PLAN {stream_sql}");
    let mut plan_stmt = store.connection.prepare(&explain).unwrap();
    let plan = plan_stmt
        .query_map(rusqlite::params_from_iter(stream_params.iter()), |row| {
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
        "live note-search stream must run work_note_fts MATCH once: {plan:?}"
    );
    let fts_rowid_lookups = plan
        .iter()
        .filter(|line| line.contains("VIRTUAL TABLE INDEX 0:="))
        .count();
    assert_eq!(
        fts_rowid_lookups, 0,
        "live note-search stream must not reload full rows through the FTS5 virtual table: {plan:?}"
    );
    assert!(
        plan.iter()
            .any(|line| line.contains("SEARCH content USING INTEGER PRIMARY KEY")),
        "live note-search stream must read narrow metadata from work_note_fts_content by rowid PK: {plan:?}"
    );
    assert!(
        plan.iter()
            .any(|line| { line.contains("SEARCH item USING") && line.contains("work_id=?") }),
        "live note-search stream must look up each hit item by work_id key: {plan:?}"
    );
    let fts_scan_pos = plan.iter().position(|line| line == "SCAN fts_rowids");
    let item_search_pos = plan
        .iter()
        .position(|line| line.contains("SEARCH item USING"));
    assert!(
        fts_scan_pos.is_some() && item_search_pos.is_some() && fts_scan_pos < item_search_pos,
        "live note-search stream must drive from fts_rowids before work_items lookup: {plan:?}"
    );

    // Common-term + rare-label continuation: 1 labeled anchor, 4,000 unlabeled
    // matching hits, and 2 labeled matching hits after them. Must run MATCH
    // once (not once per batch) and finish well within search VM-step budget.
    let rare_store = SqliteStore::open_in_memory().unwrap();
    let mut template_store = SqliteStore::open_in_memory().unwrap();
    let template = template_store
        .create_work(
            &root_request(PROJECT, "Template", 0),
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    drop(template_store);
    seed_priority_projection_rows(&rare_store, &template, 1..2, "open", 2, true);
    seed_priority_projection_rows(&rare_store, &template, 2..4_002, "open", 2, false);
    seed_priority_projection_rows(&rare_store, &template, 4_002..4_004, "open", 2, true);
    {
        let tx = rare_store.connection.unchecked_transaction().unwrap();
        {
            let mut insert = tx
                .prepare(
                    "INSERT INTO work_note_fts
                     (work_id, locator, family, layer, generation, position, fields_json, search_text)
                     VALUES (?1, ?2, 'notes', 2, 1, ?3, ?4, ?5)",
                )
                .unwrap();
            for id in 1u128..4_004 {
                let text = format!("commonrareterm hit {id}");
                let fields_json = serde_json::to_string(&vec![&text]).unwrap();
                insert
                    .execute(params![
                        uuid::Uuid::from_u128(id).to_string(),
                        format!("rare-loc-{id:04}"),
                        i64::try_from(id).unwrap(),
                        fields_json,
                        text,
                    ])
                    .unwrap();
            }
        }
        tx.commit().unwrap();
    }
    let rare_query = WorkCatalogQuery {
        lifecycles: vec![WorkLifecycle::Open],
        label: Some("ready-to-land".into()),
        search: Some("commonrareterm".into()),
        after: Some(WorkId(uuid::Uuid::from_u128(1))),
        limit: 1,
        ..WorkCatalogQuery::default()
    };
    // Post-filter rejection (label/ready/blocked/assignee/holder) happens
    // inside the single SQL scan before rows reach Rust, so 4,000 unlabeled
    // posting hits do not consume Rust's returned-row record allowance even
    // under a tight 50-record cap, while MATCH still runs once with narrow
    // content-table lookups.
    let (rare_sql, rare_params) = super::super::note_search::live_note_search_item_stream_sql(
        &rare_store.connection,
        &project,
        at(100),
        &rare_query,
        Some("\"commonrareterm\"".into()),
    )
    .unwrap();
    let rare_explain = format!("EXPLAIN QUERY PLAN {rare_sql}");
    let mut rare_plan_stmt = rare_store.connection.prepare(&rare_explain).unwrap();
    let rare_plan = rare_plan_stmt
        .query_map(rusqlite::params_from_iter(rare_params.iter()), |row| {
            row.get::<_, String>(3)
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(
        rare_plan
            .iter()
            .filter(|line| line.contains("VIRTUAL TABLE INDEX") && line.contains(":M"))
            .count(),
        1,
        "post-filtered live note-search stream must run work_note_fts MATCH once: {rare_plan:?}"
    );
    assert_eq!(
        rare_plan
            .iter()
            .filter(|line| line.contains("VIRTUAL TABLE INDEX 0:="))
            .count(),
        0,
        "post-filtered live note-search stream must not reload full FTS5 rows: {rare_plan:?}"
    );
    assert!(
        rare_plan
            .iter()
            .any(|line| line.contains("SEARCH content USING INTEGER PRIMARY KEY")),
        "post-filtered live note-search stream must read narrow metadata by rowid PK: {rare_plan:?}"
    );

    let rare_budget = crate::storage::work::search_budget::Limits {
        vm_steps: 2_000_000,
        records: 50,
        ..Default::default()
    };
    crate::storage::work::search_budget::with_limits(rare_budget, || {
        let result = rare_store
            .query_work_catalog_continuation(
                &project,
                at(100),
                &rare_query,
                Some(ListingExpectation::Live {
                    observed_at: at(100),
                    project_position: 0,
                    first_page_total: 3,
                    shown_before: 1,
                }),
            )
            .unwrap();
        assert_eq!(result.page.items.len(), 1);
        assert_eq!(
            result.page.items[0].work.work_id,
            WorkId(uuid::Uuid::from_u128(4_002))
        );
        assert!(result.page.next_after.is_some());
        assert_eq!(
            result.note_matches[&uuid::Uuid::from_u128(4_002)].locator,
            "rare-loc-4002"
        );
    });

    // Unindexed short-text (`zz`) ready continuation drives from narrow note
    // keys rather than classifying all note-free ready items after the anchor:
    // adding 200 -> 4,000 -> 20,000 note-free ready items keeps VM work flat.
    let short_ready_store = SqliteStore::open_in_memory().unwrap();
    seed_priority_projection_rows(&short_ready_store, &template, 1..4, "open", 2, false);
    {
        let tx = short_ready_store
            .connection
            .unchecked_transaction()
            .unwrap();
        {
            let mut insert = tx
                .prepare(
                    "INSERT INTO work_note_fts
                     (work_id, locator, family, layer, generation, position, fields_json, search_text)
                     VALUES (?1, ?2, 'notes', 2, 1, ?3, ?4, ?5)",
                )
                .unwrap();
            for id in 1u128..4 {
                let text = format!("zz ready short hit {id}");
                let fields_json = serde_json::to_string(&vec![&text]).unwrap();
                insert
                    .execute(params![
                        uuid::Uuid::from_u128(id).to_string(),
                        format!("zz-loc-{id}"),
                        i64::try_from(id).unwrap(),
                        fields_json,
                        text,
                    ])
                    .unwrap();
            }
        }
        tx.commit().unwrap();
    }
    let short_ready_query = WorkCatalogQuery {
        lifecycles: vec![WorkLifecycle::Open],
        availabilities: vec![WorkAvailability::Ready],
        ready_priority_order: true,
        search: Some("zz".into()),
        after: Some(WorkId(uuid::Uuid::from_u128(1))),
        after_priority: Some(2),
        limit: 1,
        ..WorkCatalogQuery::default()
    };
    let mut short_stream_steps = Vec::new();
    let mut prev_tail = 0u128;
    let tight_short_vm = crate::storage::work::search_budget::Limits {
        vm_steps: 25_000,
        ..Default::default()
    };
    for tail in [200u128, 4_000, 20_000] {
        seed_priority_projection_rows(
            &short_ready_store,
            &template,
            100 + prev_tail..100 + tail,
            "open",
            2,
            false,
        );
        prev_tail = tail;
        // Full continuation (note search + page query) must stay within a tight
        // 25k VM-step allowance even with 20,000 note-free ready items in the tail.
        crate::storage::work::search_budget::with_limits(tight_short_vm, || {
            let res = short_ready_store
                .query_work_catalog_continuation(
                    &project,
                    at(100),
                    &short_ready_query,
                    Some(ListingExpectation::Live {
                        observed_at: at(100),
                        project_position: 0,
                        first_page_total: 3,
                        shown_before: 1,
                    }),
                )
                .unwrap();
            assert_eq!(res.page.items.len(), 1);
            assert_eq!(
                res.page.items[0].work.work_id,
                WorkId(uuid::Uuid::from_u128(2))
            );
            assert!(res.page.next_after.is_some());
            assert_eq!(
                res.note_matches[&uuid::Uuid::from_u128(2)].locator,
                "zz-loc-2"
            );
        });
        // Directly measure the unindexed note-key stream SQL VM steps outside
        // search_budget::run's progress handler to confirm non-zero flat cost.
        let (stream_sql, stream_params) =
            super::super::note_search::live_note_search_item_stream_sql(
                &short_ready_store.connection,
                &project,
                at(100),
                &short_ready_query,
                None,
            )
            .unwrap();
        let vm_steps = std::sync::Arc::new(std::sync::atomic::AtomicI32::new(0));
        let counter = std::sync::Arc::clone(&vm_steps);
        short_ready_store
            .connection
            .progress_handler(
                1,
                Some(move || {
                    counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    false
                }),
            )
            .unwrap();
        let mut stmt = short_ready_store.connection.prepare(&stream_sql).unwrap();
        let ids: Vec<String> = stmt
            .query_map(rusqlite::params_from_iter(stream_params.iter()), |row| {
                row.get(0)
            })
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        drop(stmt);
        short_ready_store
            .connection
            .progress_handler(0, None::<fn() -> bool>)
            .unwrap();
        assert_eq!(ids.len(), 2);
        short_stream_steps.push(vm_steps.load(std::sync::atomic::Ordering::Relaxed));
    }
    println!(
        "live_continuation short_ready_note_search note_free_tail_steps={short_stream_steps:?}"
    );
    assert!(
        short_stream_steps[0] > 0,
        "VM-step probe must observe non-zero SQLite work: {short_stream_steps:?}"
    );
    assert!(
        short_stream_steps[2] <= short_stream_steps[0] * 2,
        "unindexed short-text ready continuation must not scan note-free suffix items: {short_stream_steps:?}"
    );

    // Multi-note non-matching intervening items on unindexed short search (`zz`):
    // 1 matching anchor, 600 intervening items with 2 non-matching notes each
    // (1,200 notes), and 2 matching items at the end. Single-pass narrow key
    // streaming avoids quadratic rescans of work_note_fts_content and completes
    // well inside a tight 250k VM-step allowance.
    let multi_note_store = SqliteStore::open_in_memory().unwrap();
    seed_priority_projection_rows(&multi_note_store, &template, 1..604, "open", 2, false);
    {
        let tx = multi_note_store.connection.unchecked_transaction().unwrap();
        {
            let mut insert = tx
                .prepare(
                    "INSERT INTO work_note_fts
                     (work_id, locator, family, layer, generation, position, fields_json, search_text)
                     VALUES (?1, ?2, 'notes', 2, 1, ?3, ?4, ?5)",
                )
                .unwrap();
            for id in [1u128, 602, 603] {
                let text = format!("zz multi target {id}");
                let fields_json = serde_json::to_string(&vec![&text]).unwrap();
                insert
                    .execute(params![
                        uuid::Uuid::from_u128(id).to_string(),
                        format!("multi-zz-{id}"),
                        10i64,
                        fields_json,
                        text,
                    ])
                    .unwrap();
            }
            for id in 2u128..602 {
                for pos in [10i64, 20] {
                    let text = format!("ordinary note {id}-{pos}");
                    let fields_json = serde_json::to_string(&vec![&text]).unwrap();
                    insert
                        .execute(params![
                            uuid::Uuid::from_u128(id).to_string(),
                            format!("ordinary-{id}-{pos}"),
                            pos,
                            fields_json,
                            text,
                        ])
                        .unwrap();
                }
            }
        }
        tx.commit().unwrap();
    }
    let multi_note_query = WorkCatalogQuery {
        lifecycles: vec![WorkLifecycle::Open],
        search: Some("zz".into()),
        after: Some(WorkId(uuid::Uuid::from_u128(1))),
        limit: 1,
        ..WorkCatalogQuery::default()
    };
    let linear_vm_budget = crate::storage::work::search_budget::Limits {
        vm_steps: 250_000,
        ..Default::default()
    };
    crate::storage::work::search_budget::with_limits(linear_vm_budget, || {
        let res = multi_note_store
            .query_work_catalog_continuation(
                &project,
                at(100),
                &multi_note_query,
                Some(ListingExpectation::Live {
                    observed_at: at(100),
                    project_position: 0,
                    first_page_total: 3,
                    shown_before: 1,
                }),
            )
            .unwrap();
        assert_eq!(res.page.items.len(), 1);
        assert_eq!(
            res.page.items[0].work.work_id,
            WorkId(uuid::Uuid::from_u128(602))
        );
        assert!(res.page.next_after.is_some());
        assert_eq!(
            res.note_matches[&uuid::Uuid::from_u128(602)].locator,
            "multi-zz-602"
        );
    });
    // Every eligible note-key row actually returned to Rust still counts
    // toward the visited-record allowance.
    let eligible_record_cap = crate::storage::work::search_budget::Limits {
        records: 50,
        ..Default::default()
    };
    crate::storage::work::search_budget::with_limits(eligible_record_cap, || {
        let err = multi_note_store
            .query_work_catalog_continuation(
                &project,
                at(100),
                &multi_note_query,
                Some(ListingExpectation::Live {
                    observed_at: at(100),
                    project_position: 0,
                    first_page_total: 3,
                    shown_before: 1,
                }),
            )
            .err()
            .expect("eligible streamed note-key rows must be charged against record_visits");
        assert!(
            matches!(
                err,
                StoreError::SearchBudgetExhausted {
                    dimension: "record_visits",
                    ..
                }
            ),
            "{err:?}"
        );
    });
}

#[test]
fn dense_parent_and_ready_all_continuations_stay_page_proportional() {
    let mut template_store = SqliteStore::open_in_memory().unwrap();
    let template = template_store
        .create_work(
            &root_request(PROJECT, "Template", 0),
            &DevelopmentNoopRedactor,
        )
        .unwrap();
    drop(template_store);

    let store = SqliteStore::open_in_memory().unwrap();
    let project = ProjectId(PROJECT.into());
    let parent_id = WorkId(uuid::Uuid::from_u128(1));
    seed_priority_projection_rows(&store, &template, 1..2, "open", 1, false);

    let seed_children = |range: std::ops::Range<u128>, priority: i32| {
        let transaction = store.connection.unchecked_transaction().unwrap();
        {
            let mut item = transaction
                .prepare(
                    "INSERT INTO work_items (
                         work_id, project_id, short_ref, parent_id, root_id, child_requirement,
                         lifecycle, priority, revision, created_at_ms, updated_at_ms, item_json
                     ) VALUES (?1, ?2, ?3, ?4, ?4, 'required', 'open', ?5, 1, 0, 0, ?6)",
                )
                .unwrap();
            let parent_text = parent_id.0.to_string();
            for id in range {
                let work_id = WorkId(uuid::Uuid::from_u128(id));
                let short_ref = format!("w-{id:012x}");
                let mut work = template.clone();
                work.work_id = work_id;
                work.project_id = ProjectId(PROJECT.into());
                work.short_ref = short_ref.clone();
                work.parent_id = Some(parent_id);
                work.root_id = parent_id;
                work.title = format!("Child {id}");
                work.priority = priority;
                work.lifecycle = WorkLifecycle::Open;
                work.active_run_id = None;
                work.restored = true;
                let json = serde_json::to_vec(&work).unwrap();
                item.execute(params![
                    work_id.0.to_string(),
                    PROJECT,
                    short_ref,
                    parent_text.as_str(),
                    priority,
                    json
                ])
                .unwrap();
            }
        }
        transaction.commit().unwrap();
    };

    seed_children(PENDING_START..PENDING_START + 6, 2);
    let anchor = WorkId(uuid::Uuid::from_u128(PENDING_START));
    let expected: Vec<WorkId> = (PENDING_START + 1..PENDING_START + 5)
        .map(|id| WorkId(uuid::Uuid::from_u128(id)))
        .collect();

    // Separate store with a parent holding 4 P2 children followed immediately
    // by a growing dense run of P3 children, PLUS 100 unrelated open P2 items
    // before the anchor so both initial 64-row probes exceed 64 and force the
    // window cap comparative fallback. Continuing from the 4th P2 child must
    // still pick work_items_ready for the exhausted P2 band and stay flat as
    // P3 children grow past 4,096 to 20,000.
    let cross_store = SqliteStore::open_in_memory().unwrap();
    let cross_parent = WorkId(uuid::Uuid::from_u128(2));
    seed_priority_projection_rows(&cross_store, &template, 2..3, "open", 1, false);
    seed_priority_projection_rows(&cross_store, &template, 10..110, "open", 2, false);
    let seed_cross_children = |range: std::ops::Range<u128>, priority: i32| {
        let transaction = cross_store.connection.unchecked_transaction().unwrap();
        {
            let mut item = transaction
                .prepare(
                    "INSERT INTO work_items (
                         work_id, project_id, short_ref, parent_id, root_id, child_requirement,
                         lifecycle, priority, revision, created_at_ms, updated_at_ms, item_json
                     ) VALUES (?1, ?2, ?3, ?4, ?4, 'required', 'open', ?5, 1, 0, 0, ?6)",
                )
                .unwrap();
            let parent_text = cross_parent.0.to_string();
            for id in range {
                let work_id = WorkId(uuid::Uuid::from_u128(id));
                let short_ref = format!("w-{id:012x}");
                let mut work = template.clone();
                work.work_id = work_id;
                work.project_id = ProjectId(PROJECT.into());
                work.short_ref = short_ref.clone();
                work.parent_id = Some(cross_parent);
                work.root_id = cross_parent;
                work.title = format!("CrossChild {id}");
                work.priority = priority;
                work.lifecycle = WorkLifecycle::Open;
                work.active_run_id = None;
                work.restored = true;
                let json = serde_json::to_vec(&work).unwrap();
                item.execute(params![
                    work_id.0.to_string(),
                    PROJECT,
                    short_ref,
                    parent_text.as_str(),
                    priority,
                    json
                ])
                .unwrap();
            }
        }
        transaction.commit().unwrap();
    };
    let cross_base = PENDING_START + 200_000;
    seed_cross_children(cross_base..cross_base + 4, 2);
    seed_cross_children(cross_base + 4..cross_base + 9, 3);
    let cross_anchor = WorkId(uuid::Uuid::from_u128(cross_base + 3));
    let expected_cross_p3: Vec<WorkId> = (cross_base + 4..cross_base + 8)
        .map(|id| WorkId(uuid::Uuid::from_u128(id)))
        .collect();
    let parent_cross_query = WorkCatalogQuery {
        parent_id: Some(cross_parent),
        lifecycles: vec![WorkLifecycle::Open],
        availabilities: vec![WorkAvailability::Ready],
        ready_priority_order: true,
        after: Some(cross_anchor),
        after_priority: Some(2),
        limit: 4,
        ..WorkCatalogQuery::default()
    };

    let parent_open_query = WorkCatalogQuery {
        parent_id: Some(parent_id),
        lifecycles: vec![WorkLifecycle::Open],
        after: Some(anchor),
        limit: 4,
        ..WorkCatalogQuery::default()
    };
    let parent_ready_query = WorkCatalogQuery {
        parent_id: Some(parent_id),
        lifecycles: vec![WorkLifecycle::Open],
        availabilities: vec![WorkAvailability::Ready],
        ready_priority_order: true,
        after: Some(anchor),
        after_priority: Some(2),
        limit: 4,
        ..WorkCatalogQuery::default()
    };
    // Public `ls --ready --all`: lifecycles is empty, availabilities is [Ready].
    let ready_all_query = WorkCatalogQuery {
        lifecycles: Vec::new(),
        availabilities: vec![WorkAvailability::Ready],
        ready_priority_order: true,
        after: Some(anchor),
        after_priority: Some(2),
        limit: 4,
        ..WorkCatalogQuery::default()
    };

    let measure = |target_store: &SqliteStore,
                   query: &WorkCatalogQuery,
                   total: usize|
     -> (Vec<WorkId>, i32) {
        crate::storage::reset_work_catalog_count_queries();
        let vm_steps = std::sync::Arc::new(std::sync::atomic::AtomicI32::new(0));
        let counter = std::sync::Arc::clone(&vm_steps);
        target_store
            .connection
            .progress_handler(
                1,
                Some(move || {
                    counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    false
                }),
            )
            .unwrap();
        let continuation = target_store
            .query_work_catalog_continuation(
                &project,
                at(10),
                query,
                Some(ListingExpectation::Live {
                    observed_at: at(10),
                    project_position: 0,
                    first_page_total: total,
                    shown_before: 1,
                }),
            )
            .unwrap();
        target_store
            .connection
            .progress_handler(0, None::<fn() -> bool>)
            .unwrap();
        assert_eq!(crate::storage::work_catalog_count_queries(), 0);
        assert!(continuation.page.next_after.is_some());
        (
            continuation
                .page
                .items
                .into_iter()
                .map(|row| row.work.work_id)
                .collect(),
            vm_steps.load(std::sync::atomic::Ordering::Relaxed),
        )
    };

    let mut observations = Vec::new();
    let mut previous = 0u128;
    for batch in [200u128, 4_000, 20_000] {
        seed_children(
            PENDING_START + 100 + previous..PENDING_START + 100 + batch,
            2,
        );
        seed_cross_children(cross_base + 100 + previous..cross_base + 100 + batch, 3);
        let total = usize::try_from(batch + 7).unwrap();
        let mut costs = Vec::new();
        for query in [&parent_open_query, &parent_ready_query, &ready_all_query] {
            let (ids, steps) = measure(&store, query, total);
            assert_eq!(ids, expected);
            costs.push(steps);
        }
        let (cross_ids, cross_steps) = measure(&cross_store, &parent_cross_query, total);
        assert_eq!(cross_ids, expected_cross_p3);
        costs.push(cross_steps);
        println!("live_continuation parent_and_ready_all children={batch} vm_steps={costs:?}");
        observations.push(costs);
        previous = batch;
    }
    for mode in 0..4 {
        assert!(
            observations[2][mode] <= observations[0][mode] * 2,
            "dense parent/ready-all mode {mode} grew disproportionately across 100x children: {observations:?}"
        );
    }
}
