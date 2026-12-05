use super::super::load::HIERARCHY_PASS_VISITS;
use super::*;
use crate::WorkGraphSnapshotLoadResult;

const OPEN_LIMIT: usize = super::super::super::work::MAX_OPEN_WORK_DESCENDANTS as usize;
const OPEN_LIMIT_REFUSAL: &str = "open descendant count exceeds the work limit";

fn short_ref_of(work_id: WorkId) -> String {
    let simple = work_id.0.simple().to_string();
    format!("w-{}", simple.get(20..).unwrap_or(&simple))
}

struct ShapeTemplate {
    base: WorkGraphSnapshotDocument,
    root_item: crate::WorkGraphSnapshotItem,
    root_record: crate::WorkGraphSnapshotRecord,
    open_child_item: crate::WorkGraphSnapshotItem,
    open_child_record: crate::WorkGraphSnapshotRecord,
    cancelled_child_item: crate::WorkGraphSnapshotItem,
    cancelled_child_record: crate::WorkGraphSnapshotRecord,
}

fn shape_template() -> &'static ShapeTemplate {
    static TEMPLATE: std::sync::OnceLock<ShapeTemplate> = std::sync::OnceLock::new();
    TEMPLATE.get_or_init(|| {
        let project = ProjectId("snapshot-hierarchy-template".into());
        let mut source = SqliteStore::open_in_memory().expect("template store");
        let plain_root = create_root(&mut source, &project, "Template root", "template-root");
        let parent = create_root(&mut source, &project, "Template parent", "template-parent");
        let decomposition = source
            .decompose_work(
                &DecomposeWorkRequest {
                    parent_id: parent.work_id,
                    expected_parent_revision: parent.revision,
                    children: [
                        ("template-open", "Template open child"),
                        ("template-closed", "Template closed child"),
                    ]
                    .into_iter()
                    .map(|(local_key, title)| ChildWorkDraft {
                        acceptance_bindings: Vec::new(),
                        evaluation_mode: None,
                        external_ref: None,
                        notes: Vec::new(),
                        local_key: local_key.into(),
                        child_requirement: ChildRequirement::Optional,
                        title: title.into(),
                        outcome: "restore validation stays linear".into(),
                        acceptance: Vec::new(),
                        kind: WorkItemKind::Task,
                        priority: 2,
                        labels: Vec::new(),
                        assigned_to: None,
                        deferred_until: None,
                    })
                    .collect(),
                    prerequisites: Vec::new(),
                    authority: WorkPlanningAuthority::Project,
                    actor: actor("planner-session"),
                    idempotency_key: "template-children".into(),
                    created_at: at(2),
                },
                &DevelopmentNoopRedactor,
            )
            .expect("decompose template children");
        let open_child = &decomposition.children[0];
        let closed_child = &decomposition.children[1];
        source
            .dispose_work(
                &DisposeWorkRequest {
                    work_id: closed_child.work_id,
                    expected_work_revision: closed_child.revision,
                    disposition: WorkDisposition::Cancelled,
                    replacement_id: None,
                    reason: "closed history".into(),
                    actor: actor("planner-session"),
                    idempotency_key: "cancel-template-closed".into(),
                    disposed_at: at(30),
                },
                &DevelopmentNoopRedactor,
            )
            .expect("cancel template child");
        let mut base = save(&mut source, &project, 200);
        let pick = |work_id: WorkId| {
            let item = base
                .body
                .items
                .iter()
                .find(|item| item.work_id == work_id)
                .expect("template item")
                .clone();
            let record = base
                .body
                .records
                .iter()
                .find(|record| record.work_id == work_id)
                .expect("template record")
                .clone();
            (item, record)
        };
        let (root_item, root_record) = pick(plain_root.work_id);
        let (open_child_item, open_child_record) = pick(open_child.work_id);
        let (cancelled_child_item, cancelled_child_record) = pick(closed_child.work_id);
        base.body.items.clear();
        base.body.records.clear();
        ShapeTemplate {
            base,
            root_item,
            root_record,
            open_child_item,
            open_child_record,
            cancelled_child_item,
            cancelled_child_record,
        }
    })
}

fn fresh_work_id(
    seen_ids: &mut std::collections::HashSet<WorkId>,
    seen_refs: &mut std::collections::HashSet<String>,
) -> (WorkId, String) {
    loop {
        let id = WorkId::new();
        let short_ref = short_ref_of(id);
        if !seen_ids.contains(&id) && seen_refs.insert(short_ref.clone()) {
            seen_ids.insert(id);
            return (id, short_ref);
        }
    }
}

/// Builds a loader-valid synthesized snapshot document for `root_specs`
/// `(open_children, cancelled_children)` by instantiating the saved `ShapeTemplate`,
/// keeping restore validation identical without repeating hundreds of source-store
/// planning transactions.
fn build_forest_document(
    project: &ProjectId,
    name: &str,
    root_specs: &[(usize, usize)],
) -> (WorkGraphSnapshotDocument, Vec<WorkId>, Vec<WorkId>) {
    let template = shape_template();
    let total_items: usize = root_specs
        .iter()
        .map(|(open, cancelled)| 1 + open + cancelled)
        .sum();
    let mut seen_ids = std::collections::HashSet::with_capacity(total_items);
    let mut seen_refs = std::collections::HashSet::with_capacity(total_items);
    let mut items = Vec::with_capacity(total_items);
    let mut records = Vec::with_capacity(total_items);
    let mut root_ids = Vec::with_capacity(root_specs.len());
    let mut first_root_open_children = Vec::new();
    let mut ref_by_id = std::collections::HashMap::with_capacity(total_items);

    for (root_index, &(open_count, cancelled_count)) in root_specs.iter().enumerate() {
        let (root_id, root_ref) = fresh_work_id(&mut seen_ids, &mut seen_refs);
        root_ids.push(root_id);
        ref_by_id.insert(root_id, root_ref.clone());

        let mut root_item = template.root_item.clone();
        root_item.work_id = root_id;
        root_item.short_ref = root_ref;
        root_item.root_id = root_id;
        root_item.title = format!("{name} root {root_index:03}");
        items.push(root_item);

        let mut root_record = template.root_record.clone();
        root_record.work_id = root_id;
        records.push(root_record);

        for child_index in 0..open_count {
            let (child_id, child_ref) = fresh_work_id(&mut seen_ids, &mut seen_refs);
            if root_index == 0 {
                first_root_open_children.push(child_id);
            }
            ref_by_id.insert(child_id, child_ref.clone());

            let mut item = template.open_child_item.clone();
            item.work_id = child_id;
            item.short_ref = child_ref;
            item.root_id = root_id;
            item.parent_id = Some(root_id);
            item.title = format!("{name} open child {root_index:03}-{child_index:03}");
            items.push(item);

            let mut record = template.open_child_record.clone();
            record.work_id = child_id;
            records.push(record);
        }

        for child_index in 0..cancelled_count {
            let (child_id, child_ref) = fresh_work_id(&mut seen_ids, &mut seen_refs);
            ref_by_id.insert(child_id, child_ref.clone());

            let mut item = template.cancelled_child_item.clone();
            item.work_id = child_id;
            item.short_ref = child_ref;
            item.root_id = root_id;
            item.parent_id = Some(root_id);
            item.title = format!("{name} closed child {root_index:03}-{child_index:03}");
            items.push(item);

            let mut record = template.cancelled_child_record.clone();
            record.work_id = child_id;
            records.push(record);
        }
    }

    items.sort_by(|left, right| left.short_ref.cmp(&right.short_ref));
    records.sort_by(|left, right| {
        ref_by_id[&left.work_id]
            .cmp(&ref_by_id[&right.work_id])
            .then(left.generation_index.cmp(&right.generation_index))
    });

    let mut document = template.base.clone();
    document.body.summary.project_id = project.clone();
    document.body.items = items;
    document.body.records = records;
    document.body.summary.section_counts.items = document.body.items.len();
    document.body.summary.section_counts.records = document.body.records.len();
    rebind_snapshot_body(&mut document);
    (document, root_ids, first_root_open_children)
}

fn save(store: &mut SqliteStore, project: &ProjectId, second: i64) -> WorkGraphSnapshotDocument {
    store
        .save_work_graph_snapshot(
            project,
            &actor("save-session"),
            None,
            WorkGraphSnapshotDestinationKind::Stdout,
            at(second),
            &DevelopmentNoopRedactor,
        )
        .expect("save graph")
        .document
}

fn load_counting_visits_on(
    destination: &mut SqliteStore,
    project: &ProjectId,
    document: &WorkGraphSnapshotDocument,
) -> (Result<WorkGraphSnapshotLoadResult, StoreError>, usize) {
    let bytes = serde_json::to_vec(document).expect("serialize snapshot");
    HIERARCHY_PASS_VISITS.with(|visits| visits.set(0));
    let result = destination.load_work_graph_snapshot(
        project,
        &actor("load-session"),
        &bytes,
        false,
        at(900),
        &DevelopmentNoopRedactor,
    );
    let visits = HIERARCHY_PASS_VISITS.with(std::cell::Cell::get);
    (result, visits)
}

/// Loads one document into a fresh store and reports how many snapshot items
/// the open-descendant pass visited; the counter is reset right before the
/// load and read right after, so nothing else on this thread is measured.
fn load_counting_visits(
    project: &ProjectId,
    document: &WorkGraphSnapshotDocument,
) -> (
    Result<WorkGraphSnapshotLoadResult, StoreError>,
    usize,
    SqliteStore,
) {
    let mut destination = SqliteStore::open_in_memory().expect("destination");
    let (result, visits) = load_counting_visits_on(&mut destination, project, document);
    (result, visits, destination)
}

fn destination_work_count(store: &SqliteStore) -> i64 {
    store
        .connection
        .query_row("SELECT COUNT(*) FROM work_items", [], |row| row.get(0))
        .expect("count destination work")
}

fn injected_child(
    template: &crate::WorkGraphSnapshotItem,
    parent: &crate::WorkGraphSnapshotItem,
    title: &str,
) -> crate::WorkGraphSnapshotItem {
    let work_id = WorkId::new();
    crate::WorkGraphSnapshotItem {
        external_ref: None,
        work_id,
        short_ref: short_ref_of(work_id),
        root_id: parent.root_id,
        parent_id: Some(parent.work_id),
        child_requirement: ChildRequirement::Optional,
        title: title.into(),
        outcome: template.outcome.clone(),
        acceptance: Vec::new(),
        kind: WorkItemKind::Task,
        priority: 2,
        labels: Vec::new(),
        origin: WorkOrigin::Local,
        source_snapshot_id: None,
        lifecycle: WorkLifecycle::Open,
        prerequisites: Vec::new(),
        superseded_by: None,
        assigned_to: None,
        deferred_until: None,
        evaluation_mode: None,
        disposal_reason: None,
    }
}

/// Appends items to a saved document the way a hand-edited snapshot would
/// have to: in ref order, with the section count and the digest rebound.
fn inject(document: &mut WorkGraphSnapshotDocument, items: Vec<crate::WorkGraphSnapshotItem>) {
    document.body.summary.section_counts.items += items.len();
    document.body.items.extend(items);
    document
        .body
        .items
        .sort_by(|left, right| left.short_ref.cmp(&right.short_ref));
    rebind_snapshot_body(document);
}

fn assert_refused_on(
    destination: &mut SqliteStore,
    name: &str,
    project: &ProjectId,
    document: &WorkGraphSnapshotDocument,
    message: &str,
) -> usize {
    let (result, visits) = load_counting_visits_on(destination, project, document);
    match result {
        Err(StoreError::InvalidGraphSnapshot(actual)) => {
            assert_eq!(actual, message, "{name}: refusal text");
        }
        other => panic!("{name}: expected the refusal {message:?}, got {other:?}"),
    }
    assert_eq!(
        destination_work_count(destination),
        0,
        "{name}: a refused load left partial work"
    );
    visits
}

struct Shape {
    name: &'static str,
    roots: usize,
    open_per_root: usize,
    cancelled_per_root: usize,
}

// The bound: the open-descendant pass of restore validation visits each
// snapshot item exactly once, whatever the number of roots and whatever the
// items' lifecycles, so every shape below reads exactly its item count.
#[test]
fn restore_validation_visits_each_item_once_whatever_the_root_count() {
    assert_restore_visits(&[
        Shape {
            name: "wide-forest",
            roots: 8,
            open_per_root: 3,
            cancelled_per_root: 0,
        },
        Shape {
            name: "single-root",
            roots: 1,
            open_per_root: 12,
            cancelled_per_root: 0,
        },
        Shape {
            name: "roots-only",
            roots: 16,
            open_per_root: 0,
            cancelled_per_root: 0,
        },
        Shape {
            name: "closed-history",
            roots: 1,
            open_per_root: 0,
            cancelled_per_root: 12,
        },
        Shape {
            name: "wide-forest-half",
            roots: 4,
            open_per_root: 3,
            cancelled_per_root: 0,
        },
        Shape {
            name: "single-root-half",
            roots: 1,
            open_per_root: 6,
            cancelled_per_root: 0,
        },
    ]);
}

mod benchmarks {
    use super::*;
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/benches/scenarios/restore_hierarchy_visits.rs"
    ));
}

fn assert_restore_visits(shapes: &[Shape]) {
    for shape in shapes {
        let project = ProjectId(format!("snapshot-shape-{}", shape.name));
        let root_specs = vec![(shape.open_per_root, shape.cancelled_per_root); shape.roots];
        let (document, _, _) = build_forest_document(&project, shape.name, &root_specs);
        let items = document.body.items.len();
        let expected_items = shape.roots * (1 + shape.open_per_root + shape.cancelled_per_root);
        assert_eq!(items, expected_items, "{}: fixture size", shape.name);

        let (result, visits, _destination) = load_counting_visits(&project, &document);
        let preview = result.expect("every shape loads").preview;
        assert_eq!(
            preview.lifecycle_counts.cancelled,
            shape.roots * shape.cancelled_per_root,
            "{}: cancelled rows restored",
            shape.name
        );
        assert_eq!(
            preview.lifecycle_counts.open + preview.lifecycle_counts.proposed,
            shape.roots * (1 + shape.open_per_root),
            "{}: live rows restored",
            shape.name
        );
        // A scan per root would visit roots times items.
        assert_eq!(
            visits, items,
            "{}: the open-descendant pass visits each snapshot item exactly once",
            shape.name
        );
    }
}

// Restore still refuses a root over the open-descendant limit, counts
// proposed items with open ones, leaves closed items out of the count while
// still visiting them, and leaves no partial state behind a refusal.
#[test]
fn restore_refuses_a_root_over_the_open_descendant_limit_and_admits_the_limit() {
    let project = ProjectId("snapshot-open-limit".into());
    let (document, roots, _) = build_forest_document(&project, "full", &[(OPEN_LIMIT, 16)]);
    let root_id = roots[0];
    assert_eq!(document.body.items.len(), 1 + 16 + OPEN_LIMIT);

    let (result, visits, destination) = load_counting_visits(&project, &document);
    let preview = result.expect("exactly the limit is admitted").preview;
    assert_eq!(preview.lifecycle_counts.cancelled, 16);
    assert_eq!(
        preview.lifecycle_counts.open + preview.lifecycle_counts.proposed,
        1 + OPEN_LIMIT
    );
    assert_eq!(
        visits,
        1 + 16 + OPEN_LIMIT,
        "closed items are visited once, like every other item"
    );
    assert_eq!(
        destination
            .work_children(root_id)
            .expect("restored children")
            .len(),
        16 + OPEN_LIMIT
    );

    let root_item = document
        .body
        .items
        .iter()
        .find(|item| item.work_id == root_id)
        .expect("root is in the snapshot")
        .clone();
    let template = document
        .body
        .items
        .iter()
        .find(|item| item.parent_id == Some(root_id) && item.lifecycle == WorkLifecycle::Open)
        .expect("an open child is in the snapshot")
        .clone();

    let mut refusal_destination = SqliteStore::open_in_memory().expect("refusal destination");
    let mut one_over = document.clone();
    let extra = injected_child(&template, &root_item, "Injected open child over the limit");
    inject(&mut one_over, vec![extra.clone()]);
    let visits = assert_refused_on(
        &mut refusal_destination,
        "open-over-limit",
        &project,
        &one_over,
        OPEN_LIMIT_REFUSAL,
    );
    assert_eq!(visits, one_over.body.items.len());

    let mut proposed_over = document.clone();
    let mut proposed = extra;
    proposed.lifecycle = WorkLifecycle::Proposed;
    proposed.title = "Injected proposed child over the limit".into();
    inject(&mut proposed_over, vec![proposed]);
    assert_refused_on(
        &mut refusal_destination,
        "proposed-over-limit",
        &project,
        &proposed_over,
        OPEN_LIMIT_REFUSAL,
    );
}

// The earlier validation phases keep their refusals: a document that is both
// too deep and over the open-descendant limit is refused for its depth, a
// malformed root binding is refused by the item's shape check, and a child
// whose root differs from its parent's by the relation pass, each before the
// count runs.
#[test]
fn restore_keeps_the_earlier_refusal_when_a_document_has_several_defects() {
    let project = ProjectId("snapshot-defect-order".into());
    let (document, roots, live) =
        build_forest_document(&project, "ordered", &[(OPEN_LIMIT, 0), (0, 0)]);
    let root_id = roots[0];
    let other_id = roots[1];
    assert_eq!(live.len(), OPEN_LIMIT);
    let item = |work_id: WorkId| {
        document
            .body
            .items
            .iter()
            .find(|item| item.work_id == work_id)
            .expect("item is in the snapshot")
            .clone()
    };
    let root_item = item(root_id);
    let other_item = item(other_id);
    let first_child = item(live[0]);

    let mut refusal_destination = SqliteStore::open_in_memory().expect("refusal destination");
    let mut too_deep_and_over = document.clone();
    let mut chain = Vec::new();
    let mut parent = first_child.clone();
    for depth in 2..=5 {
        let next = injected_child(&first_child, &parent, &format!("Depth {depth}"));
        parent = next.clone();
        chain.push(next);
    }
    chain.push(injected_child(
        &first_child,
        &root_item,
        "The 256th open child",
    ));
    inject(&mut too_deep_and_over, chain);
    assert_refused_on(
        &mut refusal_destination,
        "depth-before-count",
        &project,
        &too_deep_and_over,
        "parent hierarchy exceeds the work depth limit",
    );

    let mut malformed_root = document.clone();
    let mut self_rooted = injected_child(&first_child, &root_item, "Self-rooted child");
    self_rooted.root_id = self_rooted.work_id;
    inject(&mut malformed_root, vec![self_rooted]);
    assert_refused_on(
        &mut refusal_destination,
        "malformed-root-binding",
        &project,
        &malformed_root,
        "work root and parent bindings disagree",
    );

    let mut crossing = document.clone();
    let mut crossed = injected_child(&first_child, &root_item, "Child bound to another root");
    crossed.root_id = other_item.work_id;
    inject(&mut crossing, vec![crossed]);
    assert_refused_on(
        &mut refusal_destination,
        "crossing-root",
        &project,
        &crossing,
        "child crosses its root binding",
    );
}

// A project with no work saves and restores an empty item section; the pass
// visits nothing.
#[test]
fn an_empty_graph_restores_without_a_hierarchy_visit() {
    let project = ProjectId("snapshot-empty-graph".into());
    let mut source = SqliteStore::open_in_memory().expect("source store");
    let document = save(&mut source, &project, 2);
    assert_eq!(document.body.items.len(), 0);
    let (result, visits, _destination) = load_counting_visits(&project, &document);
    result.expect("an empty graph loads");
    assert_eq!(visits, 0);
}
