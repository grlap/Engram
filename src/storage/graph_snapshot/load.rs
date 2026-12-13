use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use rusqlite::{Connection, Transaction, TransactionBehavior, params};

use super::{
    REDACTED_MEMORY_PLACEHOLDER, RESTORED_MEMORY_SOURCE, RESTORED_REDACTED_MEMORY_SOURCE,
    SqliteStore, StoreError, inspect_serialized_strings, validate_snapshot_audit_actor_shape,
};
use crate::{
    ActorContext, Authority, CanonicalObject, Delivery, MemoryId, MemoryKind, MemoryStatus,
    MemoryVersion, ObjectId, ProjectId, Redactor, RestoredRecord, RestoredRelationBasis, Scope,
    Sensitivity, WorkBlocker, WorkGraphSnapshotDocument, WorkGraphSnapshotHistory,
    WorkGraphSnapshotLifecycleCounts, WorkGraphSnapshotLoadPreview, WorkGraphSnapshotLoadResult,
    WorkGraphSnapshotLoadedEvent, WorkGraphSnapshotMemoryState, WorkGraphSnapshotRecordPayload,
    WorkGraphSnapshotRedactedCounts, WorkGraphSnapshotText, WorkId, WorkItem, WorkLifecycle,
    WorkOrigin, WorkSourceSnapshot,
    domain::{MAX_PROJECT_MEMORY_BODY_BYTES, MemoryAssertionEvent, SourceSnapshot},
    graph_snapshot::preflight_work_graph_snapshot_build,
    parse_work_graph_snapshot_document, work_graph_snapshot_format_fingerprint,
};

#[cfg(test)]
thread_local! {
    /// Counts the snapshot items the open-descendant pass of restore
    /// validation visits, closed ones included, so a test can show that its
    /// work grows with the snapshot's items and not with roots times items.
    /// Thread-local rather than global: save validates every generated
    /// document through the same path, and tests run concurrently.
    pub(super) static HIERARCHY_PASS_VISITS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
    /// Counts the work of building restored relation bases: one per item
    /// indexed, one per blocker grouped, one per basis built. It excludes
    /// sorting and payload copies, and a memo hit adds nothing, so for the
    /// same items and blockers it reads the same whatever the record count.
    pub(super) static RELATION_BASIS_WORK: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
    /// Counts the records the newest-record lookup of the lifecycle check
    /// examines: exactly the snapshot's records, never items times records.
    pub(super) static NEWEST_RECORD_VISITS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
    /// Counts rows and relation endpoints visited in graph validation. The
    /// bound excludes sorting comparisons, text bytes, parsing, canonical
    /// encoding, source/memory validation, and payload/equality copies.
    pub(super) static GRAPH_VALIDATION_WORK: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

fn count_hierarchy_pass_visit() {
    #[cfg(test)]
    HIERARCHY_PASS_VISITS.with(|visits| visits.set(visits.get() + 1));
}

fn count_relation_basis_work(units: usize) {
    #[cfg(not(test))]
    let _ = units;
    #[cfg(test)]
    RELATION_BASIS_WORK.with(|work| work.set(work.get() + units));
}

fn count_newest_record_visit() {
    #[cfg(test)]
    NEWEST_RECORD_VISITS.with(|visits| visits.set(visits.get() + 1));
}

fn count_graph_validation_work(units: usize) {
    #[cfg(not(test))]
    let _ = units;
    #[cfg(test)]
    GRAPH_VALIDATION_WORK.with(|work| work.set(work.get().saturating_add(units)));
}

fn validation_presence(present: bool) -> usize {
    usize::from(present)
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LoadStage {
    PrepareValidation,
    TransactionBegin,
    InsertBeforeCatalog,
    ProjectionCatalogFts,
    InsertAfterCatalog,
    Commit,
}

#[cfg(test)]
#[derive(Default)]
pub(super) struct LoadStageTimings {
    pub(super) elapsed: [Option<std::time::Duration>; 6],
    pub(super) completed: [bool; 6],
    pub(super) total: std::time::Duration,
    pub(super) catalog_items: usize,
    pub(super) item_insert_sql: Option<crate::storage::work_cost::sqlite::Metrics>,
    capture_item_sql: bool,
    next_stage: usize,
    active: Option<LoadStage>,
}

#[cfg(test)]
impl LoadStageTimings {
    pub(super) fn residual(&self) -> std::time::Duration {
        let measured: std::time::Duration = self.elapsed.iter().flatten().copied().sum();
        self.total
            .checked_sub(measured)
            .expect("load stages exceed the instrumented call elapsed time")
    }
}

#[cfg(test)]
thread_local! {
    static LOAD_STAGE_TIMINGS: std::cell::RefCell<Option<LoadStageTimings>> =
        const { std::cell::RefCell::new(None) };
}

/// Captures one load on this thread, clearing state even on unwind. Total time
/// includes the closure's argument construction and collector extraction; its
/// residual also includes destruction and error rollback outside named stages.
#[cfg(test)]
pub(super) fn capture_load_stages<T>(operation: impl FnOnce() -> T) -> (T, LoadStageTimings) {
    capture_load_stages_with_sql(operation, false)
}

/// Opt-in SQL observation of only the physical item insertion loop. Existing
/// timing samples do not start a SQL scope or change their tracing behavior.
#[cfg(test)]
pub(super) fn capture_load_item_sql<T>(operation: impl FnOnce() -> T) -> (T, LoadStageTimings) {
    capture_load_stages_with_sql(operation, true)
}

#[cfg(test)]
fn capture_load_stages_with_sql<T>(
    operation: impl FnOnce() -> T,
    capture_item_sql: bool,
) -> (T, LoadStageTimings) {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            LOAD_STAGE_TIMINGS.with(|slot| {
                *slot.borrow_mut() = None;
            });
        }
    }

    LOAD_STAGE_TIMINGS.with(|slot| {
        let mut slot = slot.borrow_mut();
        assert!(slot.is_none(), "nested load timing capture");
        *slot = Some(LoadStageTimings {
            capture_item_sql,
            ..LoadStageTimings::default()
        });
    });
    let reset = Reset;
    let started = std::time::Instant::now();
    let result = operation();
    let mut timings = LOAD_STAGE_TIMINGS.with(|slot| slot.borrow_mut().take().unwrap());
    timings.total = started.elapsed();
    assert!(timings.active.is_none(), "load stage escaped its capture");
    drop(reset);
    (result, timings)
}

#[cfg(test)]
struct LoadStageTimer {
    stage: LoadStage,
    started: std::time::Instant,
    completed: bool,
    items: usize,
}

#[cfg(test)]
impl LoadStageTimer {
    fn start(stage: LoadStage) -> Option<Self> {
        LOAD_STAGE_TIMINGS.with(|slot| {
            slot.borrow_mut().as_mut().map(|timings| {
                assert!(timings.active.is_none(), "overlapping load timing stages");
                assert_eq!(
                    stage as usize, timings.next_stage,
                    "load stages must be visited once in order"
                );
                timings.next_stage += 1;
                timings.active = Some(stage);
                Self {
                    stage,
                    started: std::time::Instant::now(),
                    completed: false,
                    items: 0,
                }
            })
        })
    }

    fn complete(mut self) {
        self.completed = true;
    }
}

#[cfg(test)]
impl Drop for LoadStageTimer {
    fn drop(&mut self) {
        LOAD_STAGE_TIMINGS.with(|slot| {
            if let Some(timings) = slot.borrow_mut().as_mut() {
                let index = self.stage as usize;
                assert_eq!(timings.active, Some(self.stage));
                timings.elapsed[index] = Some(self.started.elapsed());
                timings.completed[index] = self.completed;
                if self.stage == LoadStage::ProjectionCatalogFts {
                    timings.catalog_items = self.items;
                }
                timings.active = None;
            }
        });
    }
}

/// Each item's relation basis (prerequisites sorted by id, blockers in
/// blocker-id order), built once on first demand from the item and blocker
/// sections. A native record is minted from it, and the lifecycle check
/// compares the item's newest record against it; a carried record keeps the
/// relations it was recorded with.
///
/// The item index and blocker groups are pure constructions over the input;
/// building them before the checks moves no refusal. A basis is built only
/// when a native record or lifecycle check first asks for it, so each refusal
/// fires at that call site and in that order, and only a successful basis is
/// kept. Blockers keep their document order before the stable sort, so basis
/// contents do not depend on which call site first requested them.
struct GraphValidationIndexes<'a> {
    items: HashMap<WorkId, &'a crate::WorkGraphSnapshotItem>,
    blockers_by_item: HashMap<WorkId, Vec<&'a crate::WorkGraphSnapshotBlocker>>,
    relation_bases: HashMap<WorkId, RestoredRelationBasis>,
    newest_records: HashMap<WorkId, (usize, usize)>,
}

impl<'a> GraphValidationIndexes<'a> {
    fn new(
        items: &'a [crate::WorkGraphSnapshotItem],
        blockers: &'a [crate::WorkGraphSnapshotBlocker],
    ) -> Self {
        let items = items
            .iter()
            .map(|item| (item.work_id, item))
            .collect::<HashMap<_, _>>();
        count_relation_basis_work(items.len());
        count_graph_validation_work(items.len());
        let mut blockers_by_item = HashMap::<WorkId, Vec<_>>::new();
        for blocker in blockers {
            blockers_by_item
                .entry(blocker.work_id)
                .or_default()
                .push(blocker);
        }
        count_relation_basis_work(blockers.len());
        count_graph_validation_work(blockers.len());
        Self {
            items,
            blockers_by_item,
            relation_bases: HashMap::new(),
            newest_records: HashMap::new(),
        }
    }

    fn basis(&mut self, work_id: WorkId) -> Result<&RestoredRelationBasis, StoreError> {
        if !self.relation_bases.contains_key(&work_id) {
            let basis = self.build(work_id)?;
            self.relation_bases.insert(work_id, basis);
        }
        Ok(&self.relation_bases[&work_id])
    }

    fn build(&self, work_id: WorkId) -> Result<RestoredRelationBasis, StoreError> {
        count_relation_basis_work(1);
        let item = self
            .items
            .get(&work_id)
            .ok_or_else(|| corrupt("restored record names an unknown work item"))?;
        let mut prerequisites = item.prerequisites.clone();
        count_graph_validation_work(prerequisites.len());
        prerequisites.sort_by_key(|id| id.0);
        prerequisites.dedup();
        if prerequisites.len() != item.prerequisites.len() {
            return Err(corrupt("work item duplicates a prerequisite"));
        }
        let mut blockers: Vec<crate::WorkGraphSnapshotBlocker> = self
            .blockers_by_item
            .get(&work_id)
            .map_or_else(Vec::new, |group| {
                group.iter().map(|blocker| (*blocker).clone()).collect()
            });
        count_graph_validation_work(blockers.len());
        blockers.sort_by(|left, right| left.blocker_id.cmp(&right.blocker_id));
        if blockers
            .windows(2)
            .any(|pair| pair[0].blocker_id == pair[1].blocker_id)
        {
            return Err(corrupt("work item duplicates a blocker"));
        }
        Ok(RestoredRelationBasis {
            prerequisites,
            blockers,
        })
    }
}

struct PreparedLoad {
    document: WorkGraphSnapshotDocument,
    body_object: CanonicalObject,
    records: Vec<(RestoredRecord, CanonicalObject)>,
    preview: WorkGraphSnapshotLoadPreview,
    item_insert_order: Option<Vec<usize>>,
}

/// Plan physical writes only after the existing validation has succeeded.
/// With no supersession references, ancestors first keeps deferred item FKs
/// satisfied throughout insertion and avoids SQLite's reverse-reference scans.
/// Supersession can form valid FK insertion cycles with optional parent edges;
/// those snapshots retain their entire original order and deferred behavior.
fn validated_item_insert_order(
    items: &[crate::WorkGraphSnapshotItem],
    by_id: &HashMap<WorkId, &crate::WorkGraphSnapshotItem>,
) -> Result<Option<Vec<usize>>, StoreError> {
    if items.iter().any(|item| item.superseded_by.is_some()) {
        return Ok(None);
    }
    let mut by_depth: [Vec<usize>; super::super::work::MAX_WORK_DEPTH as usize + 1] =
        std::array::from_fn(|_| Vec::new());
    for (index, item) in items.iter().enumerate() {
        let mut depth = 0;
        let mut parent = item.parent_id;
        while let Some(id) = parent {
            depth += 1;
            if depth >= by_depth.len() {
                return Err(corrupt("parent hierarchy exceeds the work depth limit"));
            }
            parent = by_id
                .get(&id)
                .ok_or_else(|| corrupt("dangling parent"))?
                .parent_id;
        }
        by_depth[depth].push(index);
    }
    Ok(Some(by_depth.into_iter().flatten().collect()))
}

pub(super) fn validate_generated_snapshot_document(
    document: &WorkGraphSnapshotDocument,
) -> Result<(), StoreError> {
    prepare_load(document.clone(), &document.body.summary.project_id).map(drop)
}

#[cfg(test)]
pub(super) fn prepare_snapshot_for_scale_test(
    document: WorkGraphSnapshotDocument,
    project_id: &ProjectId,
) -> Result<(), StoreError> {
    prepare_load(document, project_id).map(drop)
}

impl SqliteStore {
    /// Validates and optionally atomically recreates one work-graph snapshot.
    ///
    /// # Errors
    ///
    /// Returns a typed graph refusal when the destination is nonempty, the
    /// file belongs to another project/build, or any carried relation,
    /// history layer, source, memory, or manifest binding is invalid. Reports
    /// destination catalog inconsistencies as projection faults.
    pub fn load_work_graph_snapshot<R: Redactor>(
        &mut self,
        project_id: &ProjectId,
        actor: &ActorContext,
        bytes: &[u8],
        dry_run: bool,
        loaded_at: DateTime<Utc>,
        redactor: &R,
    ) -> Result<WorkGraphSnapshotLoadResult, StoreError> {
        // Parsing, validating and recreating a large snapshot can pass ten
        // seconds, a dry run included.
        let _warning = crate::operation_time::Warning::start("graph snapshot load");
        #[cfg(test)]
        let preparation_timer = LoadStageTimer::start(LoadStage::PrepareValidation);
        crate::storage::admit_live_actor_session(actor)?;
        if !graph_destination_is_empty_on(&self.connection, project_id)? {
            return Err(StoreError::GraphDestinationNotEmpty);
        }
        validate_snapshot_audit_actor_shape(actor).map_err(StoreError::InvalidGraphSnapshot)?;
        preflight_work_graph_snapshot_build(bytes)?;
        let raw_document: serde_json::Value = serde_json::from_slice(bytes)?;
        inspect_serialized_strings(redactor, &raw_document)?;
        inspect_serialized_strings(redactor, &serde_json::to_value(actor)?)?;
        let document = parse_work_graph_snapshot_document(bytes)
            .map_err(|error| StoreError::InvalidGraphSnapshot(error.to_string()))?;
        let prepared = prepare_load(document, project_id)?;
        ensure_restore_catalog_slots_empty(&self.connection, &prepared)?;
        #[cfg(test)]
        if let Some(timer) = preparation_timer {
            timer.complete();
        }
        if dry_run {
            return Ok(WorkGraphSnapshotLoadResult {
                loaded: false,
                preview: prepared.preview,
            });
        }

        #[cfg(test)]
        let begin_timer = LoadStageTimer::start(LoadStage::TransactionBegin);
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        #[cfg(test)]
        if let Some(timer) = begin_timer {
            timer.complete();
        }
        insert_prepared_load_on(&transaction, project_id, actor, loaded_at, &prepared)?;
        #[cfg(test)]
        let commit_timer = LoadStageTimer::start(LoadStage::Commit);
        transaction.commit()?;
        #[cfg(test)]
        if let Some(timer) = commit_timer {
            timer.complete();
        }
        Ok(WorkGraphSnapshotLoadResult {
            loaded: true,
            preview: prepared.preview,
        })
    }
}

fn prepare_load(
    document: WorkGraphSnapshotDocument,
    project_id: &ProjectId,
) -> Result<PreparedLoad, StoreError> {
    if &document.body.summary.project_id != project_id {
        return Err(StoreError::GraphProjectMismatch {
            snapshot: document.body.summary.project_id.clone(),
            destination: project_id.clone(),
        });
    }
    if document.body.summary.schema_version != crate::WORK_GRAPH_SNAPSHOT_SCHEMA_VERSION
        || document.body.summary.format_fingerprint != work_graph_snapshot_format_fingerprint()?
    {
        return Err(StoreError::GraphDifferentBuild);
    }
    if document.manifest.summary != document.body.summary {
        return Err(corrupt("manifest summary differs from the canonical body"));
    }
    validate_summary(&document)?;
    if document.body.summary.widened != document.body.summary.widening_reason.is_some() {
        return Err(corrupt("widening flag and reason disagree"));
    }
    let body_object = CanonicalObject::freeze(&document.body)?;
    if document.manifest.body_sha256 != *body_object.key() {
        return Err(corrupt(
            "manifest body digest differs from the canonical body",
        ));
    }
    let counts = &document.body.summary.section_counts;
    if counts.items != document.body.items.len()
        || counts.blockers != document.body.blockers.len()
        || counts.sources != document.body.sources.len()
        || counts.records != document.body.records.len()
        || counts.memories != document.body.memories.len()
    {
        return Err(corrupt("manifest section counts differ from the body"));
    }
    let mut indexes = GraphValidationIndexes::new(&document.body.items, &document.body.blockers);
    validate_section_order(&document, &indexes)?;
    validate_items_and_relations(&document, &mut indexes)?;
    let records = validate_and_materialize_records(&document, &mut indexes)?;
    validate_sources(&document, &records, &indexes)?;
    validate_lifecycle_proofs(&document, &records, &mut indexes)?;
    validate_memories(&document)?;
    let item_insert_order = validated_item_insert_order(&document.body.items, &indexes.items)?;

    let mut lifecycle_counts = WorkGraphSnapshotLifecycleCounts::default();
    for item in &document.body.items {
        match item.lifecycle {
            WorkLifecycle::Proposed => lifecycle_counts.proposed += 1,
            WorkLifecycle::Open => lifecycle_counts.open += 1,
            WorkLifecycle::Completed => lifecycle_counts.completed += 1,
            WorkLifecycle::Cancelled => lifecycle_counts.cancelled += 1,
            WorkLifecycle::Superseded => lifecycle_counts.superseded += 1,
        }
    }
    let refs = document
        .body
        .items
        .iter()
        .map(|item| item.short_ref.clone())
        .collect();
    let placeholder_memories = document
        .body
        .memories
        .iter()
        .filter_map(|memory| match &memory.state {
            WorkGraphSnapshotMemoryState::Active {
                sensitivity: Sensitivity::Restricted,
                ..
            } => Some(memory.key.clone()),
            _ if memory
                .history
                .iter()
                .any(|entry| entry.sensitivity == Sensitivity::Restricted) =>
            {
                Some(memory.key.clone())
            }
            _ => None,
        })
        .collect();
    let completed_by_record = document
        .body
        .items
        .iter()
        .filter(|item| item.lifecycle == WorkLifecycle::Completed)
        .map(|item| item.short_ref.clone())
        .collect();
    let preview = WorkGraphSnapshotLoadPreview {
        body_sha256: body_object.key().clone(),
        summary: document.body.summary.clone(),
        lifecycle_counts,
        refs,
        placeholder_memories,
        completed_by_record,
    };
    Ok(PreparedLoad {
        document,
        body_object,
        records,
        preview,
        item_insert_order,
    })
}

fn validate_summary(document: &WorkGraphSnapshotDocument) -> Result<(), StoreError> {
    if document.body.summary.as_of.work_feed < 0 || document.body.summary.as_of.project_memory < 0 {
        return Err(corrupt("snapshot cut contains a negative position"));
    }
    let widening_reason =
        super::validate_widening_reason(document.body.summary.widening_reason.as_deref())
            .map_err(|_| corrupt("snapshot widening reason is invalid"))?;
    if widening_reason != document.body.summary.widening_reason {
        return Err(corrupt("snapshot widening reason is not canonical"));
    }
    super::validate_snapshot_audit_text(
        &document.body.summary.redactor_status,
        "snapshot redactor status",
    )
    .map_err(corrupt)?;
    super::validate_snapshot_audit_text(
        &document.manifest.exporting_build,
        "snapshot exporting build",
    )
    .map_err(corrupt)?;
    let memory_redactions = document
        .body
        .memories
        .iter()
        .filter(|memory| {
            memory
                .history
                .iter()
                .any(|entry| matches!(entry.body, WorkGraphSnapshotText::Redacted { .. }))
                || matches!(
                    memory.state,
                    WorkGraphSnapshotMemoryState::Active {
                        body: WorkGraphSnapshotText::Redacted { .. },
                        ..
                    }
                )
        })
        .count();
    let actual_redactions = WorkGraphSnapshotRedactedCounts {
        memories: memory_redactions,
        ..WorkGraphSnapshotRedactedCounts::default()
    };
    if document.body.summary.redacted != actual_redactions {
        return Err(corrupt(
            "snapshot redacted counts differ from the typed placeholders",
        ));
    }
    if document.body.summary.secret_ref_bodies
        != super::secret_ref_body_count(&document.body.memories)
    {
        return Err(corrupt(
            "snapshot secret-ref body count differs from the carried bodies",
        ));
    }
    Ok(())
}

fn validate_section_order(
    document: &WorkGraphSnapshotDocument,
    indexes: &GraphValidationIndexes<'_>,
) -> Result<(), StoreError> {
    count_graph_validation_work(
        document.body.items.len() + document.body.blockers.len() + document.body.records.len(),
    );
    if document
        .body
        .items
        .windows(2)
        .any(|pair| pair[0].short_ref >= pair[1].short_ref)
    {
        return Err(corrupt("work items are not strictly ordered by ref"));
    }
    let refs = &indexes.items;
    if document.body.blockers.windows(2).any(|pair| {
        let left_ref = refs
            .get(&pair[0].work_id)
            .map_or("", |item| item.short_ref.as_str());
        let right_ref = refs
            .get(&pair[1].work_id)
            .map_or("", |item| item.short_ref.as_str());
        (left_ref, pair[0].blocker_id.as_str()) >= (right_ref, pair[1].blocker_id.as_str())
    }) {
        return Err(corrupt(
            "work blockers are not strictly ordered by item ref and blocker id",
        ));
    }
    if document
        .body
        .sources
        .windows(2)
        .any(|pair| pair[0].hash.as_str() >= pair[1].hash.as_str())
    {
        return Err(corrupt("source snapshots are not strictly ordered by hash"));
    }
    let record_key = |record: &crate::WorkGraphSnapshotRecord| {
        (
            refs.get(&record.work_id)
                .map_or("", |item| item.short_ref.as_str()),
            record.generation_index,
        )
    };
    if document
        .body
        .records
        .windows(2)
        .any(|pair| record_key(&pair[0]) >= record_key(&pair[1]))
    {
        return Err(corrupt(
            "restored records are not strictly ordered by item ref and generation",
        ));
    }
    if document
        .body
        .memories
        .windows(2)
        .any(|pair| pair[0].key >= pair[1].key)
    {
        return Err(corrupt("project memories are not strictly ordered by key"));
    }
    Ok(())
}

fn validate_items_and_relations(
    document: &WorkGraphSnapshotDocument,
    indexes: &mut GraphValidationIndexes<'_>,
) -> Result<(), StoreError> {
    validate_planning_graph_indexed(&document.body.items, &document.body.blockers, indexes)
}

pub(crate) fn validate_planning_graph(
    items: &[crate::WorkGraphSnapshotItem],
    blockers: &[crate::WorkGraphSnapshotBlocker],
) -> Result<(), StoreError> {
    let mut indexes = GraphValidationIndexes::new(items, blockers);
    validate_planning_graph_indexed(items, blockers, &mut indexes)
}

fn validate_planning_graph_indexed(
    items: &[crate::WorkGraphSnapshotItem],
    blockers: &[crate::WorkGraphSnapshotBlocker],
    indexes: &mut GraphValidationIndexes<'_>,
) -> Result<(), StoreError> {
    let mut ids = HashSet::with_capacity(items.len());
    let mut refs = HashSet::with_capacity(items.len());
    for item in items {
        #[cfg(test)]
        crate::task_sync::folder_counts::validate_node(item.work_id);
        count_graph_validation_work(1);
        if !ids.insert(item.work_id) {
            return Err(corrupt("duplicate work id"));
        }
        if !refs.insert(item.short_ref.as_str()) {
            return Err(corrupt("duplicate work ref"));
        }
        validate_snapshot_item_shape(item)?;
    }
    let mut blocker_ids = HashSet::new();
    for blocker in blockers {
        count_graph_validation_work(1);
        if !ids.contains(&blocker.work_id) || !blocker_ids.insert(blocker.blocker_id.as_str()) {
            return Err(corrupt("duplicate or dangling blocker"));
        }
        validate_snapshot_blocker_shape(blocker)?;
    }
    for item in items {
        count_graph_validation_work(
            1 + item.prerequisites.len()
                + 1
                + validation_presence(item.parent_id.is_some())
                + validation_presence(item.superseded_by.is_some()),
        );
        if !indexes.items.contains_key(&item.root_id)
            || item
                .parent_id
                .is_some_and(|id| !indexes.items.contains_key(&id))
            || item
                .prerequisites
                .iter()
                .any(|id| !indexes.items.contains_key(id))
            || item
                .superseded_by
                .is_some_and(|id| !indexes.items.contains_key(&id))
        {
            return Err(corrupt("dangling work relation"));
        }
        if let Some(parent) = item.parent_id {
            let parent = indexes
                .items
                .get(&parent)
                .ok_or_else(|| corrupt("dangling parent"))?;
            if parent.root_id != item.root_id {
                return Err(corrupt("child crosses its root binding"));
            }
        }
    }
    validate_hierarchy_limits(items, &indexes.items)?;
    validate_combined_graph(items)
}

pub(crate) fn validate_snapshot_blocker_shape(
    blocker: &crate::WorkGraphSnapshotBlocker,
) -> Result<(), StoreError> {
    validate_text(&blocker.blocker_id, "blocker id")?;
    validate_text(&blocker.detail, "blocker detail")?;
    validate_actor(&blocker.created_by)
}

pub(crate) fn validate_snapshot_item_shape(
    item: &crate::WorkGraphSnapshotItem,
) -> Result<(), StoreError> {
    let external = crate::domain::normalize_external_reference(item.external_ref.as_deref())
        .map_err(|message| corrupt(&message))?;
    if external != item.external_ref {
        return Err(corrupt("external reference is not normalized"));
    }
    validate_text(&item.short_ref, "work ref")?;
    let simple = item.work_id.0.simple().to_string();
    let expected_ref = format!("w-{}", simple.get(20..).unwrap_or(&simple));
    if item.short_ref != expected_ref {
        return Err(corrupt("work ref does not match its work id"));
    }
    validate_text(&item.title, "work title")?;
    validate_text(&item.outcome, "work outcome")?;
    validate_acceptance(&item.acceptance)?;
    validate_string_set(&item.labels, "labels")?;
    if !(0..=4).contains(&item.priority) {
        return Err(corrupt("work priority is outside 0 through 4"));
    }
    if item.parent_id.is_none() != (item.work_id == item.root_id) {
        return Err(corrupt("work root and parent bindings disagree"));
    }
    if matches!(item.origin, WorkOrigin::Local) != item.source_snapshot_id.is_none() {
        return Err(corrupt("work origin and source binding disagree"));
    }
    if let Some(value) = item.assigned_to.as_deref() {
        validate_text(value, "assignee")?;
    }
    match item.lifecycle {
        WorkLifecycle::Cancelled => {
            if item.disposal_reason.is_none() || item.superseded_by.is_some() {
                return Err(corrupt("cancelled work has invalid disposal proof"));
            }
        }
        WorkLifecycle::Superseded => {
            if item.disposal_reason.is_none() || item.superseded_by.is_none() {
                return Err(corrupt("superseded work has invalid disposal proof"));
            }
        }
        WorkLifecycle::Proposed | WorkLifecycle::Open | WorkLifecycle::Completed => {
            if item.disposal_reason.is_some() || item.superseded_by.is_some() {
                return Err(corrupt("non-disposed work carries disposal proof"));
            }
        }
    }
    if let Some(reason) = item.disposal_reason.as_deref() {
        validate_text(reason, "disposal reason")?;
    }
    Ok(())
}

/// Refuses a parent chain that cycles or exceeds the depth limit, then a root
/// whose proposed and open descendants exceed the open-descendant limit.
///
/// The count is one pass over the items grouped by `root_id`, so its work
/// grows with the snapshot's items, closed ones included, and not with roots
/// times items. Grouping by `root_id` counts exactly what a scan per root
/// counted because this runs after the relation pass refused a dangling root
/// and a child whose root differs from its parent's, and after the chain walk
/// below refused a chain that does not terminate: along a validated chain
/// every item shares the root id of its top ancestor, whose shape check pins
/// `work_id == root_id`. A document with both defects keeps the depth
/// refusal, since the chains are walked first.
fn validate_hierarchy_limits(
    items: &[crate::WorkGraphSnapshotItem],
    by_id: &HashMap<WorkId, &crate::WorkGraphSnapshotItem>,
) -> Result<(), StoreError> {
    for item in items {
        count_graph_validation_work(1);
        let mut depth = 0_u32;
        let mut cursor = item.parent_id;
        let mut visited = HashSet::new();
        while let Some(parent) = cursor {
            count_graph_validation_work(1);
            if !visited.insert(parent) {
                return Err(corrupt("parent hierarchy contains a cycle"));
            }
            depth += 1;
            if depth > super::super::work::MAX_WORK_DEPTH {
                return Err(corrupt("parent hierarchy exceeds the work depth limit"));
            }
            cursor = by_id.get(&parent).and_then(|parent| parent.parent_id);
        }
    }
    let mut open_descendants = HashMap::<WorkId, usize>::new();
    for item in items {
        count_hierarchy_pass_visit();
        count_graph_validation_work(1);
        if item.work_id != item.root_id
            && matches!(
                item.lifecycle,
                WorkLifecycle::Open | WorkLifecycle::Proposed
            )
        {
            *open_descendants.entry(item.root_id).or_insert(0) += 1;
        }
    }
    if open_descendants
        .values()
        .any(|&count| count > super::super::work::MAX_OPEN_WORK_DESCENDANTS as usize)
    {
        return Err(corrupt("open descendant count exceeds the work limit"));
    }
    count_graph_validation_work(open_descendants.len());
    Ok(())
}

fn validate_combined_graph(items: &[crate::WorkGraphSnapshotItem]) -> Result<(), StoreError> {
    let mut graph = HashMap::<WorkId, Vec<WorkId>>::new();
    for item in items {
        count_graph_validation_work(
            1 + item.prerequisites.len()
                + validation_presence(
                    item.child_requirement == crate::ChildRequirement::Required
                        && item.parent_id.is_some(),
                )
                + validation_presence(item.superseded_by.is_some()),
        );
        graph.entry(item.work_id).or_default();
        if item.child_requirement == crate::ChildRequirement::Required
            && let Some(parent) = item.parent_id
        {
            graph.entry(parent).or_default().push(item.work_id);
        }
        graph
            .entry(item.work_id)
            .or_default()
            .extend(item.prerequisites.iter().copied());
        if let Some(successor) = item.superseded_by {
            graph.entry(item.work_id).or_default().push(successor);
        }
    }
    let mut incoming = graph
        .keys()
        .copied()
        .map(|id| (id, 0_usize))
        .collect::<HashMap<_, _>>();
    for targets in graph.values() {
        count_graph_validation_work(targets.len());
        for target in targets {
            *incoming.entry(*target).or_default() += 1;
        }
    }
    let mut ready = incoming
        .iter()
        .filter_map(|(id, count)| (*count == 0).then_some(*id))
        .collect::<Vec<_>>();
    let mut removed = 0;
    while let Some(id) = ready.pop() {
        count_graph_validation_work(1);
        removed += 1;
        for target in graph.get(&id).into_iter().flatten() {
            count_graph_validation_work(1);
            let count = incoming
                .get_mut(target)
                .ok_or_else(|| corrupt("graph target has no node"))?;
            *count -= 1;
            if *count == 0 {
                ready.push(*target);
            }
        }
    }
    if removed != incoming.len() {
        return Err(corrupt("combined work graph contains a cycle"));
    }
    Ok(())
}

fn validate_sources(
    document: &WorkGraphSnapshotDocument,
    records: &[(RestoredRecord, CanonicalObject)],
    indexes: &GraphValidationIndexes<'_>,
) -> Result<(), StoreError> {
    // Decode each source once and reuse the already materialized histories.
    // Hash and exact typed-byte checks still precede notice binding checks.
    let mut sources = HashMap::new();
    for source in &document.body.sources {
        if sources.contains_key(&source.hash) {
            return Err(corrupt("duplicate source hash"));
        }
        // The file names each record by its id; an id is not derived from the
        // record's content, so only the typed shape is compared with the bytes.
        let object = CanonicalObject::identified(&source.hash, &source.canonical_json)?;
        let snapshot: WorkSourceSnapshot = object
            .decode()
            .map_err(|_| corrupt("source canonical JSON has an invalid shape"))?;
        let typed = CanonicalObject::freeze(&snapshot)?;
        if typed.bytes() != object.bytes() {
            return Err(corrupt(
                "source canonical JSON is not exactly preserved by its typed shape",
            ));
        }
        super::super::work::validate_work_source_snapshot_for_restore(&snapshot)?;
        sources.insert(&source.hash, snapshot);
    }
    let mut expected = document
        .body
        .items
        .iter()
        .filter_map(|item| item.source_snapshot_id.clone())
        .collect::<HashSet<_>>();
    let mut notice_bindings = HashSet::new();
    for (record, _) in records {
        let item = indexes
            .items
            .get(&record.work_id)
            .ok_or_else(|| corrupt("source notice has no work item"))?;
        for notice in &record.history.source_notices {
            if !notice_bindings.insert((record.work_id, notice.proposed_snapshot.clone())) {
                return Err(corrupt(
                    "duplicate source-change notice across history layers",
                ));
            }
            if item.source_snapshot_id.as_ref() != Some(&notice.cited_snapshot)
                || notice.cited_snapshot == notice.proposed_snapshot
                || notice.work_revision < 1
            {
                return Err(corrupt("source notice disagrees with its cited item"));
            }
            let cited = sources
                .get(&notice.cited_snapshot)
                .ok_or_else(|| corrupt("source notice has a missing snapshot"))?;
            let proposed = sources
                .get(&notice.proposed_snapshot)
                .ok_or_else(|| corrupt("source notice has a missing snapshot"))?;
            if cited.adapter_kind != proposed.adapter_kind
                || cited.canonical_ref != proposed.canonical_ref
                || cited.captured_at > notice.recorded_at
                || proposed.captured_at > notice.recorded_at
            {
                return Err(corrupt(
                    "source notice changes source identity or predates capture",
                ));
            }
            expected.insert(notice.cited_snapshot.clone());
            expected.insert(notice.proposed_snapshot.clone());
        }
    }
    if expected.len() != sources.len() || expected.iter().any(|hash| !sources.contains_key(hash)) {
        return Err(corrupt("source section differs from item source bindings"));
    }
    Ok(())
}

fn validate_and_materialize_records(
    document: &WorkGraphSnapshotDocument,
    indexes: &mut GraphValidationIndexes<'_>,
) -> Result<Vec<(RestoredRecord, CanonicalObject)>, StoreError> {
    let mut keys = HashSet::new();
    let mut records = Vec::with_capacity(document.body.records.len());
    for record in &document.body.records {
        count_graph_validation_work(1);
        if !indexes.items.contains_key(&record.work_id)
            || !keys.insert((record.work_id, record.generation_index))
        {
            return Err(corrupt("duplicate or dangling restored record"));
        }
        let (restored, object) = match &record.payload {
            WorkGraphSnapshotRecordPayload::Restored {
                object_id,
                canonical_json,
            } => {
                let object = CanonicalObject::identified(object_id, canonical_json)?;
                let restored: RestoredRecord = object
                    .decode()
                    .map_err(|_| corrupt("restored record canonical JSON has an invalid shape"))?;
                let typed = CanonicalObject::freeze(&restored)?;
                if typed.bytes() != object.bytes() {
                    return Err(corrupt(
                        "restored record canonical JSON is not exactly preserved by its typed shape",
                    ));
                }
                (restored, object)
            }
            WorkGraphSnapshotRecordPayload::Native { history } => {
                let item = indexes
                    .items
                    .get(&record.work_id)
                    .copied()
                    .cloned()
                    .ok_or_else(|| corrupt("restored record names an unknown work item"))?;
                let relations = indexes.basis(record.work_id)?;
                count_graph_validation_work(
                    1 + validation_presence(item.parent_id.is_some())
                        + validation_presence(item.superseded_by.is_some())
                        + item.prerequisites.len()
                        + relations.prerequisites.len()
                        + relations.blockers.len(),
                );
                let restored = RestoredRecord {
                    schema_version: crate::WORK_GRAPH_SNAPSHOT_SCHEMA_VERSION,
                    project_id: document.body.summary.project_id.clone(),
                    work_id: record.work_id,
                    generation_index: record.generation_index,
                    item,
                    relations: relations.clone(),
                    history: (**history).clone(),
                };
                let object = CanonicalObject::mint(&restored)?;
                (restored, object)
            }
        };
        if restored.schema_version != crate::WORK_GRAPH_SNAPSHOT_SCHEMA_VERSION
            || restored.project_id != document.body.summary.project_id
            || restored.work_id != record.work_id
            || restored.generation_index != record.generation_index
            || restored.item.work_id != record.work_id
        {
            return Err(corrupt(
                "restored record disagrees with its section binding",
            ));
        }
        validate_history(&restored.history, &indexes.items)?;
        validate_restored_relation_basis(&restored.relations, restored.work_id, &indexes.items)?;
        validate_inherited_record(&restored, &indexes.items)?;
        let record_index = records.len();
        let generation_index = restored.generation_index;
        records.push((restored, object));
        indexes
            .newest_records
            .entry(record.work_id)
            .and_modify(|(current_generation, current_index)| {
                if generation_index >= *current_generation {
                    *current_generation = generation_index;
                    *current_index = record_index;
                }
            })
            .or_insert((generation_index, record_index));
        count_newest_record_visit();
        count_graph_validation_work(1);
    }
    let mut per_item = HashMap::<WorkId, Vec<(usize, usize)>>::new();
    for (record_index, (record, _)) in records.iter().enumerate() {
        count_graph_validation_work(1);
        per_item
            .entry(record.work_id)
            .or_default()
            .push((record.generation_index, record_index));
    }
    for item_id in indexes.items.keys() {
        count_graph_validation_work(1);
        let generations = per_item
            .get_mut(item_id)
            .ok_or_else(|| corrupt("work item has no restored history record"))?;
        generations.sort_unstable_by_key(|(generation, _)| *generation);
        if generations
            .iter()
            .enumerate()
            .any(|(expected, (actual, _))| expected != *actual)
        {
            return Err(corrupt(
                "restored record generations are not dense from zero",
            ));
        }
        count_graph_validation_work(generations.len());
        let has_completion_episode_data = generations.iter().any(|(_, idx)| {
            let history = &records[*idx].0.history;
            history.completion.is_some()
                || history.events.iter().any(|event| {
                    event.kind == "shared_completion_text"
                        || event.kind == "shared_completion_proof"
                        || event.completion_episode.is_some()
                })
        });
        if has_completion_episode_data {
            let item_records: Vec<(&ObjectId, &RestoredRecord)> = generations
                .iter()
                .map(|(_, idx)| (records[*idx].1.key(), &records[*idx].0))
                .collect();
            let episode_work =
                crate::storage::work::task_sync::shared::validate_restored_completion_episodes(
                    &item_records,
                )
                .map_err(|error| corrupt(error.to_string()))?;
            count_graph_validation_work(episode_work);
        }
    }
    Ok(records)
}

fn validate_inherited_record(
    record: &RestoredRecord,
    current_items: &HashMap<WorkId, &crate::WorkGraphSnapshotItem>,
) -> Result<(), StoreError> {
    count_graph_validation_work(
        1 + record.item.prerequisites.len()
            + record.relations.prerequisites.len()
            + 1
            + validation_presence(record.item.parent_id.is_some())
            + validation_presence(record.item.superseded_by.is_some()),
    );
    validate_snapshot_item_shape(&record.item)?;
    let current = current_items
        .get(&record.work_id)
        .ok_or_else(|| corrupt("restored record names an unknown work item"))?;
    if record.item.short_ref != current.short_ref
        || record.item.root_id != current.root_id
        || record.item.parent_id != current.parent_id
        || record.item.child_requirement != current.child_requirement
        || record.item.origin != current.origin
        || record.item.source_snapshot_id != current.source_snapshot_id
    {
        return Err(corrupt(
            "restored record changes immutable work planning identity",
        ));
    }
    if !current_items.contains_key(&record.item.root_id)
        || record
            .item
            .parent_id
            .is_some_and(|id| !current_items.contains_key(&id))
        || record
            .item
            .prerequisites
            .iter()
            .any(|id| !current_items.contains_key(id))
        || record
            .item
            .superseded_by
            .is_some_and(|id| !current_items.contains_key(&id))
    {
        return Err(corrupt("restored record item has a dangling relation"));
    }
    let mut prerequisites = record.item.prerequisites.clone();
    prerequisites.sort_by_key(|id| id.0);
    prerequisites.dedup();
    let mut relation_prerequisites = record.relations.prerequisites.clone();
    relation_prerequisites.sort_by_key(|id| id.0);
    relation_prerequisites.dedup();
    if prerequisites != record.item.prerequisites
        || relation_prerequisites != record.relations.prerequisites
        || prerequisites != relation_prerequisites
    {
        return Err(corrupt(
            "restored record item and relation prerequisites disagree",
        ));
    }
    if record.history.completion.is_some() != (record.item.lifecycle == WorkLifecycle::Completed) {
        return Err(corrupt(
            "restored record lifecycle disagrees with its completion proof",
        ));
    }
    validate_disposal_proof(&record.item, &record.history)?;
    Ok(())
}

fn validate_disposal_proof(
    item: &crate::WorkGraphSnapshotItem,
    history: &WorkGraphSnapshotHistory,
) -> Result<(), StoreError> {
    let terminal = matches!(
        item.lifecycle,
        WorkLifecycle::Cancelled | WorkLifecycle::Superseded
    );
    // Check both directions. An earlier disposal cannot describe this layer
    // after a later lifecycle transition, nor can a trailing disposal coexist
    // with a live/completed item. Empty layers may carry restored late notes.
    let latest_lifecycle_event = history.events.iter().rev().find(|event| {
        matches!(
            event.kind.as_str(),
            "created" | "reopened" | "completed" | "completion_reported" | "disposed"
        )
    });
    if !terminal {
        if latest_lifecycle_event.is_some_and(|event| event.kind == "disposed") {
            return Err(corrupt(
                "disposal history disagrees with a non-terminal layer",
            ));
        }
        return Ok(());
    }
    let disposal = history
        .events
        .last()
        .filter(|event| event.kind == "disposed")
        .ok_or_else(|| corrupt("terminal history layer has no final disposal event"))?;
    if disposal.lifecycle != Some(item.lifecycle)
        || disposal.reason != item.disposal_reason
        || disposal.related_work_id != item.superseded_by
    {
        return Err(corrupt(
            "terminal history layer disagrees with its latest disposal event",
        ));
    }
    Ok(())
}

fn validate_restored_relation_basis(
    relations: &RestoredRelationBasis,
    work_id: WorkId,
    items: &HashMap<WorkId, &crate::WorkGraphSnapshotItem>,
) -> Result<(), StoreError> {
    let mut prerequisites = HashSet::new();
    for prerequisite in &relations.prerequisites {
        count_graph_validation_work(1);
        if prerequisite == &work_id
            || !items.contains_key(prerequisite)
            || !prerequisites.insert(*prerequisite)
        {
            return Err(corrupt(
                "restored relation basis has a duplicate, self, or dangling prerequisite",
            ));
        }
    }
    let mut blocker_ids = HashSet::new();
    for blocker in &relations.blockers {
        count_graph_validation_work(1);
        if blocker.work_id != work_id || !blocker_ids.insert(blocker.blocker_id.as_str()) {
            return Err(corrupt(
                "restored relation basis has a duplicate or cross-item blocker",
            ));
        }
        validate_text(&blocker.blocker_id, "restored blocker id")?;
        validate_text(&blocker.detail, "restored blocker detail")?;
        validate_actor(&blocker.created_by)?;
    }
    Ok(())
}

fn validate_history(
    history: &WorkGraphSnapshotHistory,
    items: &HashMap<WorkId, &crate::WorkGraphSnapshotItem>,
) -> Result<(), StoreError> {
    for notice in &history.source_notices {
        validate_actor(&notice.actor)?;
        if notice.work_revision < 1 || notice.cited_snapshot == notice.proposed_snapshot {
            return Err(corrupt("invalid source-change notice"));
        }
    }
    for note in &history.notes {
        validate_text(&note.summary, "history note")?;
        validate_string_set(&note.refs, "history refs")?;
        validate_actor(&note.actor)?;
        if let Some(gate) = &note.gate {
            if note.evidence_kind != crate::WorkEvidenceKind::Generic {
                return Err(corrupt("typed gate is not generic work evidence"));
            }
            // A stored gate is checked against the stored-gate contract, not
            // re-normalized as live input: an older build stored what it
            // stored.
            crate::domain::validate_stored_gate_evidence_fields(
                &gate.name,
                &gate.failed,
                gate.evidence_ref.as_deref(),
            )
            .map_err(corrupt)?;
            if gate.passed != gate.failed.is_empty() {
                return Err(corrupt("gate fields are not consistent"));
            }
            // The store holds a gate's evidence reference as the note's only
            // ref, and a save carries exactly that, so refs that say anything
            // else would not survive a save of the loaded store unchanged.
            let refs_match = match gate.evidence_ref.as_deref() {
                None => note.refs.is_empty(),
                Some(reference) => note.refs.len() == 1 && note.refs[0] == reference,
            };
            if !refs_match {
                return Err(corrupt(
                    "gate note refs disagree with its evidence reference",
                ));
            }
        }
    }
    for event in &history.events {
        count_graph_validation_work(
            1 + validation_presence(event.related_work_id.is_some())
                + validation_presence(event.related_work_revision.is_some()),
        );
        if event.work_revision <= 0 {
            return Err(corrupt("history event revision must be positive"));
        }
        if let Some(reason) = event.reason.as_deref() {
            validate_text(reason, "history event reason")?;
        }
        if event
            .related_work_id
            .is_some_and(|id| !items.contains_key(&id))
            || event
                .related_work_revision
                .is_some_and(|revision| revision <= 0)
        {
            return Err(corrupt("history event has a dangling or invalid relation"));
        }
        validate_event_shape(event)?;
        validate_actor(&event.actor)?;
    }
    if let Some(completion) = &history.completion {
        validate_text(&completion.summary, "completion summary")?;
        validate_actor(&completion.actor)?;
        if completion
            .completion_episode
            .is_some_and(|ep| ep > crate::graph_snapshot::MAX_COMPLETION_EPISODE_ORDINAL)
        {
            return Err(corrupt(
                "completion episode ordinal exceeds supported range",
            ));
        }
    }
    Ok(())
}

fn validate_event_shape(event: &crate::WorkGraphSnapshotEvent) -> Result<(), StoreError> {
    let no_relation = || {
        event.lifecycle.is_none()
            && event.related_work_id.is_none()
            && event.related_work_revision.is_none()
    };
    let valid = (!event.completion_checkpoint
        || matches!(
            event.kind.as_str(),
            "checkpointed" | "handoff_offered" | "handed_off"
        ))
        && (event.completion_episode.is_none()
            || ((event.completion_checkpoint
                || event.kind == "shared_completion_text"
                || event.kind == "completed")
                && event
                    .completion_episode
                    .is_none_or(|ep| ep <= crate::graph_snapshot::MAX_COMPLETION_EPISODE_ORDINAL)))
        && match event.kind.as_str() {
            "created"
            | "decomposed"
            | "revised"
            | "handoff_expired"
            | "evidence_added"
            | "memory_captured"
            | "typed_evidence_added"
            | "completed"
            | "completion_reported" => event.reason.is_none() && no_relation(),
            "claimed" => no_relation(),
            "blocked"
            | "unblocked"
            | "released"
            | "checkpointed"
            | "shared_completion_text"
            | "handoff_offered"
            | "handoff_cancelled"
            | "handed_off"
            | "reopened"
            | "superseded_by_import"
            | "reconciliation_hold_abandoned" => event.reason.is_some() && no_relation(),
            "shared_completion_proof" => {
                no_relation()
                    && event
                        .reason
                        .as_deref()
                        .and_then(crate::graph_snapshot::shared_completion_proof_links)
                        .is_some()
            }
            "prerequisite_added" | "prerequisite_removed" => {
                event.reason.is_none()
                    && event.lifecycle.is_none()
                    && event.related_work_id.is_some()
                    && event.related_work_revision.is_none()
            }
            "disposed" => {
                event.reason.is_some()
                    && event.related_work_revision.is_none()
                    && matches!(
                        (event.lifecycle, event.related_work_id),
                        (Some(WorkLifecycle::Cancelled), None)
                            | (Some(WorkLifecycle::Superseded), Some(_))
                    )
            }
            "required_child_waived" => {
                event.reason.is_some()
                    && event.lifecycle.is_none()
                    && event.related_work_id.is_some()
                    && event.related_work_revision.is_some()
            }
            _ => false,
        };
    if valid {
        Ok(())
    } else {
        Err(corrupt(
            "history event has an unknown or inconsistent shape",
        ))
    }
}

/// Checks every item against the newest restored record indexed while the
/// records were validated and materialized. Items remain in their original
/// order so each refusal keeps its place.
fn validate_lifecycle_proofs(
    document: &WorkGraphSnapshotDocument,
    records: &[(RestoredRecord, CanonicalObject)],
    indexes: &mut GraphValidationIndexes<'_>,
) -> Result<(), StoreError> {
    for item in &document.body.items {
        count_graph_validation_work(1);
        let (_, newest_index) = indexes
            .newest_records
            .get(&item.work_id)
            .ok_or_else(|| corrupt("work item has no newest restored record"))?;
        let newest = &records[*newest_index].0;
        let completed = newest.history.completion.is_some();
        if completed != (item.lifecycle == WorkLifecycle::Completed) {
            return Err(corrupt(
                "work lifecycle disagrees with restored completion proof",
            ));
        }
        if newest.relations != *indexes.basis(item.work_id)? {
            return Err(corrupt(
                "work relations disagree with the newest restored record",
            ));
        }
        if newest.project_id != document.body.summary.project_id || newest.item != *item {
            return Err(corrupt(
                "work item planning state disagrees with the newest restored record",
            ));
        }
        count_graph_validation_work(
            newest.relations.prerequisites.len() + newest.relations.blockers.len(),
        );
    }
    Ok(())
}

fn validate_memories(document: &WorkGraphSnapshotDocument) -> Result<(), StoreError> {
    let mut keys = HashSet::new();
    for memory in &document.body.memories {
        if !keys.insert(memory.key.as_str()) {
            return Err(corrupt("duplicate project-memory key"));
        }
        super::super::validate_stored_project_memory_key(&memory.key)
            .map_err(|_| corrupt("project-memory key is invalid"))?;
        let mut prior_at = None;
        // Whether a target is in force before this revision: set by a
        // target, ended by a clear, kept by a revision with neither (a drop).
        let mut prior_target = false;
        for (index, prior) in memory.history.iter().enumerate() {
            if prior.revision != index as u64 + 1
                || prior_at.is_some_and(|at| prior.remembered_at < at)
            {
                return Err(corrupt(
                    "project-memory history is not a dense ordered revision chain",
                ));
            }
            validate_memory_body(
                &prior.body,
                prior.sensitivity,
                &prior.actor,
                document.body.summary.widened,
            )?;
            validate_memory_retiring_target(prior.retiring_target.as_ref(), document)?;
            validate_memory_retiring_clear(
                prior.retiring_target_cleared,
                prior.retiring_target.as_ref(),
                prior_target,
            )?;
            prior_at = Some(prior.remembered_at);
            if prior.retiring_target.is_some() {
                prior_target = true;
            } else if prior.retiring_target_cleared {
                prior_target = false;
            }
        }
        match &memory.state {
            WorkGraphSnapshotMemoryState::Active {
                body,
                retiring_target,
                retiring_target_cleared,
                sensitivity,
                actor,
                remembered_at,
            } => {
                if prior_at.is_some_and(|at| *remembered_at < at) {
                    return Err(corrupt("current project memory precedes its history"));
                }
                validate_memory_body(body, *sensitivity, actor, document.body.summary.widened)?;
                validate_memory_retiring_target(retiring_target.as_ref(), document)?;
                validate_memory_retiring_clear(
                    *retiring_target_cleared,
                    retiring_target.as_ref(),
                    prior_target,
                )?;
            }
            WorkGraphSnapshotMemoryState::Tombstone { actor, .. } => {
                if !memory.history.is_empty() {
                    return Err(corrupt(
                        "retired project memory must carry no version bodies",
                    ));
                }
                validate_memory_actor(actor)?;
            }
        }
    }
    Ok(())
}

/// A project-memory record's actor, held to the attribution remember and
/// forget admit, so a dry run refuses whatever the real load would.
fn validate_memory_actor(actor: &ActorContext) -> Result<(), StoreError> {
    super::super::project_memory::validate_project_memory_actor_shape(actor)
        .map_err(|error| corrupt(error.to_string()))
}

/// A clear marker records the removal of a target in force, as the live store
/// admits it: the previous revision's own, or one a revision dropped. It
/// carries no target, and a first revision cannot carry it.
fn validate_memory_retiring_clear(
    cleared: bool,
    target: Option<&crate::domain::ProjectMemoryRetiringTarget>,
    prior_target: bool,
) -> Result<(), StoreError> {
    if cleared && (target.is_some() || !prior_target) {
        return Err(corrupt(
            "project-memory retirement-target clear does not follow a targeted revision",
        ));
    }
    Ok(())
}

fn validate_memory_retiring_target(
    target: Option<&crate::domain::ProjectMemoryRetiringTarget>,
    document: &WorkGraphSnapshotDocument,
) -> Result<(), StoreError> {
    let Some(target) = target else { return Ok(()) };
    super::super::project_memory::validate_retiring_target_shape(target)
        .map_err(|_| corrupt("project-memory retirement target is invalid"))?;
    if let crate::domain::ProjectMemoryRetiringTarget::Local { work_id, work_ref } = target
        && !document
            .body
            .items
            .iter()
            .any(|item| item.work_id == *work_id && item.short_ref == *work_ref)
    {
        return Err(corrupt(
            "project-memory local retirement target is absent from the snapshot",
        ));
    }
    Ok(())
}

fn validate_memory_body(
    body: &WorkGraphSnapshotText,
    sensitivity: Sensitivity,
    actor: &ActorContext,
    widened: bool,
) -> Result<(), StoreError> {
    validate_memory_actor(actor)?;
    match body {
        WorkGraphSnapshotText::Present { value } => {
            if sensitivity == Sensitivity::Restricted && !widened {
                return Err(corrupt(
                    "restricted memory plaintext requires a widened snapshot",
                ));
            }
            // A memory body keeps the whitespace its author wrote; the writer
            // refuses only a blank one.
            if value.trim().is_empty() {
                return Err(corrupt("project-memory body is blank"));
            }
            if value.len() > MAX_PROJECT_MEMORY_BODY_BYTES {
                return Err(corrupt("project-memory body exceeds the live limit"));
            }
        }
        WorkGraphSnapshotText::Redacted {
            sensitivity: redacted,
        } if *redacted == sensitivity && sensitivity == Sensitivity::Restricted => {}
        WorkGraphSnapshotText::Redacted { .. } => {
            return Err(corrupt("memory placeholder sensitivity is invalid"));
        }
    }
    Ok(())
}

/// A historical record's actor, checked for the shape the store guarantees.
fn validate_actor(actor: &ActorContext) -> Result<(), StoreError> {
    super::validate_historical_actor_shape(actor).map_err(corrupt)
}

/// Persisted prose as every writer of these fields stores it: trimmed and
/// non-empty. The bytes are carried exactly as stored, controls included;
/// terminal safety belongs to rendering, which escapes them on every read,
/// so a snapshot never refuses text the store already holds.
fn validate_text(value: &str, label: &str) -> Result<(), StoreError> {
    if value.is_empty() || value.trim() != value {
        return Err(corrupt(format!("{label} is empty or unnormalized")));
    }
    Ok(())
}

fn validate_string_set(values: &[String], label: &str) -> Result<(), StoreError> {
    for value in values {
        validate_text(value, label)?;
    }
    let mut normalized = values.to_vec();
    normalized.sort();
    normalized.dedup();
    if normalized != values {
        return Err(corrupt(format!("{label} are not sorted and unique")));
    }
    Ok(())
}

/// Acceptance keeps the order its author typed, so only uniqueness is
/// checked; a list stored sorted by an earlier build passes too.
fn validate_acceptance(values: &[String]) -> Result<(), StoreError> {
    let mut seen = std::collections::HashSet::with_capacity(values.len());
    for value in values {
        validate_text(value, "acceptance")?;
        if !seen.insert(value.as_str()) {
            return Err(corrupt("acceptance repeats a criterion".to_owned()));
        }
    }
    Ok(())
}

#[allow(
    clippy::too_many_lines,
    reason = "one transaction inserts every validated snapshot section and its load audit"
)]
fn insert_prepared_load_on(
    transaction: &Transaction<'_>,
    project_id: &ProjectId,
    actor: &ActorContext,
    loaded_at: DateTime<Utc>,
    prepared: &PreparedLoad,
) -> Result<(), StoreError> {
    #[cfg(test)]
    let before_catalog_timer = LoadStageTimer::start(LoadStage::InsertBeforeCatalog);
    if !graph_destination_is_empty_on(transaction, project_id)? {
        return Err(StoreError::GraphDestinationNotEmpty);
    }
    ensure_restore_catalog_slots_empty(transaction, prepared)?;
    transaction.execute_batch("PRAGMA defer_foreign_keys = ON")?;
    for source in &prepared.document.body.sources {
        let object = CanonicalObject::identified(&source.hash, &source.canonical_json)?;
        SqliteStore::insert_object(transaction, "work_source_snapshot", &object)?;
    }
    #[cfg(test)]
    let item_sql_scope = LOAD_STAGE_TIMINGS.with_borrow(|timings| {
        timings
            .as_ref()
            .filter(|timings| timings.capture_item_sql)
            .map(|_| crate::storage::work_cost::sqlite::start())
    });
    for position in 0..prepared.document.body.items.len() {
        let index = prepared
            .item_insert_order
            .as_ref()
            .map_or(position, |order| order[position]);
        let snapshot = &prepared.document.body.items[index];
        let item = WorkItem {
            external_ref: snapshot.external_ref.clone(),
            schema_version: crate::schema::SCHEMA_VERSION,
            project_id: project_id.clone(),
            work_id: snapshot.work_id,
            short_ref: snapshot.short_ref.clone(),
            root_id: snapshot.root_id,
            parent_id: snapshot.parent_id,
            child_requirement: snapshot.child_requirement,
            title: snapshot.title.clone(),
            outcome: snapshot.outcome.clone(),
            acceptance: snapshot.acceptance.clone(),
            kind: snapshot.kind,
            priority: snapshot.priority,
            labels: snapshot.labels.clone(),
            assigned_to: snapshot.assigned_to.clone(),
            deferred_until: snapshot.deferred_until,
            origin: snapshot.origin,
            source_snapshot_id: snapshot.source_snapshot_id.clone(),
            lifecycle: snapshot.lifecycle,
            revision: 1,
            active_run_id: None,
            restored: true,
            superseded_by: snapshot.superseded_by,
            evaluation_mode: snapshot.evaluation_mode,
            // An inert planning snapshot carries no verification bindings; a
            // restored item's criteria are judged as authored.
            acceptance_bindings: Vec::new(),
            created_by: actor.clone(),
            created_at: loaded_at,
            updated_at: loaded_at,
        };
        transaction.execute(
            "INSERT INTO work_items (
                 work_id, project_id, short_ref, root_id, parent_id,
                 child_requirement, lifecycle, priority, assigned_to,
                 deferred_until_ms, revision, active_run_id, superseded_by,
                 source_snapshot_id, latest_event_id, created_at_ms,
                 updated_at_ms, item_json
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 1, NULL,
                       ?11, ?12, NULL, ?13, ?13, ?14)",
            params![
                item.work_id.0.to_string(),
                item.project_id.0,
                item.short_ref,
                item.root_id.0.to_string(),
                item.parent_id.map(|id| id.0.to_string()),
                super::super::work::encode_state_for_restore(item.child_requirement)?,
                super::super::work::encode_state_for_restore(item.lifecycle)?,
                item.priority,
                item.assigned_to,
                item.deferred_until.map(|value| value.timestamp_millis()),
                item.superseded_by.map(|id| id.0.to_string()),
                item.source_snapshot_id.as_ref().map(ObjectId::as_str),
                loaded_at.timestamp_millis(),
                serde_json::to_vec(&item)?,
            ],
        )?;
    }
    #[cfg(test)]
    if let Some(scope) = item_sql_scope {
        let metrics = scope.finish();
        LOAD_STAGE_TIMINGS.with_borrow_mut(|timings| {
            timings.as_mut().unwrap().item_insert_sql = Some(metrics);
        });
    }
    let mut newest_record = HashMap::<WorkId, ObjectId>::new();
    let mut prev_episode_stats = HashMap::<
        WorkId,
        (
            usize,
            ObjectId,
            super::super::work::RestoredEpisodeStats,
            usize,
        ),
    >::new();
    for (record, object) in &prepared.records {
        SqliteStore::insert_object(transaction, "work_restored_record", object)?;
        let (prev, prev_notes) = prev_episode_stats.get(&record.work_id).map_or_else(
            || (super::super::work::RestoredEpisodeStats::initial(), 0usize),
            |(_, _, stats, notes)| (*stats, *notes),
        );
        let stats = super::super::work::next_restored_episode_stats(prev, record);
        let total_notes = prev_notes
            .checked_add(record.history.notes.len())
            .ok_or_else(|| corrupt("record note total exceeds bounds"))?;
        prev_episode_stats.insert(
            record.work_id,
            (
                record.generation_index,
                object.key().clone(),
                stats,
                total_notes,
            ),
        );
        let (disposal_lifecycle, disposal_superseded_by, disposal_reason) =
            super::super::work::task_sync::shared_disposal::restored_disposal_summary(record);
        transaction.execute(
            "INSERT INTO work_restored_records
                 (work_id, generation_index, record_id, max_explicit_episode, untagged_episode_slots, note_count, disposal_lifecycle, disposal_superseded_by, disposal_reason)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                record.work_id.0.to_string(),
                i64::try_from(record.generation_index)
                    .map_err(|_| corrupt("record generation exceeds SQLite range"))?,
                object.key().as_str(),
                stats.max_explicit_episode,
                stats.untagged_episode_slots,
                i64::try_from(record.history.notes.len())
                    .map_err(|_| corrupt("record note count exceeds SQLite range"))?,
                disposal_lifecycle,
                disposal_superseded_by,
                disposal_reason,
            ],
        )?;
        super::super::work::note_index::append_inherited(transaction, object.key(), record)?;
        newest_record.insert(record.work_id, object.key().clone());
    }
    for (work_id, (generation_index, record_id, stats, total_notes)) in &prev_episode_stats {
        super::super::work::upsert_durable_restored_episode_bounds(
            transaction,
            *work_id,
            *generation_index,
            record_id,
            *stats,
            *total_notes,
            generation_index.saturating_add(1),
        )?;
    }
    for item in &prepared.document.body.items {
        let anchor = newest_record
            .get(&item.work_id)
            .ok_or_else(|| corrupt("work item has no restored-record anchor"))?;
        for prerequisite in &item.prerequisites {
            transaction.execute(
                "INSERT INTO work_prerequisites (work_id, prerequisite_id, event_id)
                 VALUES (?1, ?2, ?3)",
                params![
                    item.work_id.0.to_string(),
                    prerequisite.0.to_string(),
                    anchor.as_str(),
                ],
            )?;
        }
    }
    for blocker in &prepared.document.body.blockers {
        let anchor = newest_record
            .get(&blocker.work_id)
            .ok_or_else(|| corrupt("blocker work has no restored-record anchor"))?;
        let restored = WorkBlocker {
            blocker_id: blocker.blocker_id.clone(),
            work_id: blocker.work_id,
            kind: blocker.kind,
            detail: blocker.detail.clone(),
            created_by: blocker.created_by.clone(),
            created_at: blocker.created_at,
        };
        transaction.execute(
            "INSERT INTO work_blockers (
                 blocker_id, work_id, state, blocker_json,
                 created_event_id, cleared_event_id
             ) VALUES (?1, ?2, 'active', ?3, ?4, NULL)",
            params![
                restored.blocker_id,
                restored.work_id.0.to_string(),
                serde_json::to_vec(&restored)?,
                anchor.as_str(),
            ],
        )?;
    }
    #[cfg(test)]
    if let Some(timer) = before_catalog_timer {
        timer.complete();
    }
    #[cfg(test)]
    let mut catalog_timer = LoadStageTimer::start(LoadStage::ProjectionCatalogFts);
    for snapshot in &prepared.document.body.items {
        let item = super::super::work::load_work_item_projection_for_restore(
            transaction,
            snapshot.work_id,
        )?;
        super::super::work::initialize_work_catalog_for_restore(transaction, &item)?;
        #[cfg(test)]
        if let Some(timer) = catalog_timer.as_mut() {
            timer.items += 1;
        }
    }
    #[cfg(test)]
    if let Some(timer) = catalog_timer {
        timer.complete();
    }
    #[cfg(test)]
    let after_catalog_timer = LoadStageTimer::start(LoadStage::InsertAfterCatalog);

    for memory in &prepared.document.body.memories {
        insert_memory_on(
            transaction,
            project_id,
            prepared.body_object.key(),
            memory,
            loaded_at,
        )?;
    }
    SqliteStore::rebuild_project_memory_state_on(transaction)?;

    let loaded = WorkGraphSnapshotLoadedEvent {
        attempt_id: uuid::Uuid::now_v7().to_string(),
        schema_version: crate::WORK_GRAPH_SNAPSHOT_SCHEMA_VERSION,
        project_id: project_id.clone(),
        as_of: prepared.document.body.summary.as_of.clone(),
        exporting_build: prepared.document.manifest.exporting_build.clone(),
        widened: prepared.document.body.summary.widened,
        widening_reason: prepared.document.body.summary.widening_reason.clone(),
        redacted: WorkGraphSnapshotRedactedCounts {
            memories: prepared.preview.placeholder_memories.len(),
            ..WorkGraphSnapshotRedactedCounts::default()
        },
        body_sha256: prepared.body_object.key().clone(),
        actor: actor.clone(),
        loaded_at,
    };
    let object = CanonicalObject::mint(&loaded)?;
    SqliteStore::insert_object(transaction, "work_graph_snapshot_loaded", &object)?;
    #[cfg(test)]
    if let Some(timer) = after_catalog_timer {
        timer.complete();
    }
    Ok(())
}

/// A destination may contain other projects, so check the incoming work ids
/// against the FTS content in one pass. `work_id` is UNINDEXED in FTS5; a
/// per-item existence query here would reintroduce quadratic restore work.
fn ensure_restore_catalog_slots_empty(
    connection: &Connection,
    prepared: &PreparedLoad,
) -> Result<(), StoreError> {
    let incoming = prepared
        .document
        .body
        .items
        .iter()
        .map(|item| item.work_id.0.to_string())
        .collect::<HashSet<_>>();
    for table in ["work_catalog_fts", "work_note_fts"] {
        let mut statement = connection.prepare(&format!("SELECT work_id FROM {table}"))?;
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            let work_id: String = row.get(0)?;
            if incoming.contains(&work_id) {
                // A real item in another project is an ID conflict, not damage
                // that projection repair can resolve. Only the refusal path needs
                // this indexed lookup; healthy restores retain one FTS pass.
                let item_exists: bool = connection.query_row(
                    "SELECT EXISTS(SELECT 1 FROM work_items WHERE work_id = ?1)",
                    [work_id],
                    |row| row.get(0),
                )?;
                if !item_exists {
                    return Err(StoreError::InvalidWorkProjection(format!(
                        "destination {table} projection contains an orphan row for an incoming work item; run `engram doctor --repair-projections` on the destination store before retrying"
                    )));
                }
                return Err(corrupt(
                    "snapshot work item already has a catalog FTS row in the destination",
                ));
            }
        }
    }
    Ok(())
}

fn restored_memory_body(
    body: &WorkGraphSnapshotText,
    sensitivity: Sensitivity,
) -> (String, &'static str) {
    match body {
        WorkGraphSnapshotText::Present { value } if sensitivity != Sensitivity::Restricted => {
            (value.clone(), RESTORED_MEMORY_SOURCE)
        }
        WorkGraphSnapshotText::Present { .. } | WorkGraphSnapshotText::Redacted { .. } => (
            REDACTED_MEMORY_PLACEHOLDER.into(),
            RESTORED_REDACTED_MEMORY_SOURCE,
        ),
    }
}

fn insert_memory_on(
    transaction: &Transaction<'_>,
    project_id: &ProjectId,
    body_hash: &ObjectId,
    memory: &crate::WorkGraphSnapshotMemory,
    loaded_at: DateTime<Utc>,
) -> Result<(), StoreError> {
    // The snapshot carries no memory id, so the restored chain is a new
    // record: one id, minted here and shared by every version and assertion
    // of the chain. The snapshot's fingerprint stays provenance only.
    let memory_id = MemoryId::new();
    let mut previous = None;
    for revision in &memory.history {
        let prior = crate::WorkGraphSnapshotMemory {
            key: memory.key.clone(),
            history: Vec::new(),
            state: WorkGraphSnapshotMemoryState::Active {
                body: revision.body.clone(),
                retiring_target: revision.retiring_target.clone(),
                retiring_target_cleared: revision.retiring_target_cleared,
                sensitivity: revision.sensitivity,
                remembered_at: revision.remembered_at,
                actor: revision.actor.clone(),
            },
        };
        previous = Some(insert_memory_version_on(
            transaction,
            project_id,
            body_hash,
            memory_id,
            &prior,
            loaded_at,
            previous.as_ref(),
            false,
        )?);
    }
    insert_memory_version_on(
        transaction,
        project_id,
        body_hash,
        memory_id,
        memory,
        loaded_at,
        previous.as_ref(),
        true,
    )?;
    Ok(())
}

#[allow(
    clippy::too_many_arguments,
    reason = "one restored version binds its project, provenance, chain id, content, time, parent and head role"
)]
fn insert_memory_version_on(
    transaction: &Transaction<'_>,
    project_id: &ProjectId,
    body_hash: &ObjectId,
    memory_id: MemoryId,
    memory: &crate::WorkGraphSnapshotMemory,
    loaded_at: DateTime<Utc>,
    previous: Option<&ObjectId>,
    project_head: bool,
) -> Result<ObjectId, StoreError> {
    let (
        body,
        (retiring_target, retiring_target_cleared),
        sensitivity,
        remembered_at,
        actor,
        status,
        assertion_at,
        source_ref,
    ) = match &memory.state {
        WorkGraphSnapshotMemoryState::Active {
            body,
            retiring_target,
            retiring_target_cleared,
            sensitivity,
            remembered_at,
            actor,
        } => {
            let (body, source_ref) = restored_memory_body(body, *sensitivity);
            (
                body,
                (retiring_target.clone(), *retiring_target_cleared),
                *sensitivity,
                *remembered_at,
                actor.clone(),
                MemoryStatus::Active,
                *remembered_at,
                source_ref,
            )
        }
        WorkGraphSnapshotMemoryState::Tombstone { retired_at, actor } => (
            REDACTED_MEMORY_PLACEHOLDER.into(),
            (None, false),
            Sensitivity::Internal,
            *retired_at,
            actor.clone(),
            MemoryStatus::Tombstoned,
            *retired_at,
            RESTORED_MEMORY_SOURCE,
        ),
    };
    let version = MemoryVersion {
        schema_version: crate::schema::SCHEMA_VERSION,
        memory_id,
        project_key: Some(memory.key.clone()),
        retiring_target,
        retiring_target_cleared,
        parents: previous.cloned().into_iter().collect(),
        kind: MemoryKind::Episode,
        authority: Authority::Soft,
        delivery: Delivery::OnDemand,
        scope: Scope::Project {
            project: project_id.clone(),
        },
        title: format!("Project memory {}", memory.key),
        body,
        structured_value: None,
        tags: vec!["project-memory".into()],
        evidence: Vec::new(),
        refs: Vec::new(),
        source_snapshot: Some(SourceSnapshot {
            source_ref: source_ref.into(),
            fingerprint: body_hash.to_string(),
            observed_at: loaded_at,
        }),
        confidence: None,
        sensitivity,
        classification_reason: "restored project episode".into(),
        delivery_override_reason: None,
        valid_from: None,
        valid_until: None,
        review_by: None,
        last_verified: None,
        actor: actor.clone(),
        created_at: remembered_at,
    };
    let version_object = CanonicalObject::mint(&version)?;
    let assertion = MemoryAssertionEvent {
        schema_version: crate::schema::SCHEMA_VERSION,
        memory_id,
        version: version_object.key().clone(),
        status,
        policy_reason: match status {
            MemoryStatus::Active => "restored project episode is active immediately",
            MemoryStatus::Tombstoned => "restored project-memory tombstone",
            _ => unreachable!("load emits only active or tombstoned memory"),
        }
        .into(),
        actor,
        created_at: assertion_at,
    };
    let assertion_object = CanonicalObject::mint(&assertion)?;
    SqliteStore::insert_project_memory_version_object(
        transaction,
        &version_object,
        project_id,
        &memory.key,
    )?;
    SqliteStore::insert_object(transaction, "memory_assertion_event", &assertion_object)?;
    // Retain all canonical versions first. The final application validates the
    // complete chain once and projects only its head, within the load transaction.
    if project_head {
        SqliteStore::apply_memory_projection(
            transaction,
            version_object.key(),
            assertion_object.key(),
            &version,
            &assertion,
            super::super::MemoryProjectionMode::Live,
        )?;
    }
    Ok(version_object.key().clone())
}

fn graph_destination_is_empty_on(
    connection: &Connection,
    project_id: &ProjectId,
) -> Result<bool, StoreError> {
    let has_work = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM work_items WHERE project_id = ?1 LIMIT 1)",
        [project_id.0.as_str()],
        |row| row.get::<_, bool>(0),
    )?;
    let has_memory = connection.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM memory_heads INDEXED BY memory_heads_scope
             WHERE project_id = ?1 AND scope_kind = 'project'
             LIMIT 1
         )",
        [project_id.0.as_str()],
        |row| row.get::<_, bool>(0),
    )?;
    let has_work_events = connection.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM objects
             WHERE object_kind = 'work_event'
               AND NOT EXISTS(SELECT 1 FROM work_task_sync_evidence_imported foreign_record WHERE foreign_record.object_id=objects.object_id)
               AND json_extract(canonical_json, '$.project_id') = ?1
             LIMIT 1
         )",
        [project_id.0.as_str()],
        |row| row.get::<_, bool>(0),
    )?;
    // A load writes no project-feed entry, so a project whose feed has begun
    // (a task-sync exchange baseline among others) is never empty: change
    // capture names its changed tasks from that feed, and the loaded tasks
    // would be invisible to it.
    let has_started_feed = connection.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM work_feed_heads
             WHERE feed_kind = 'project' AND feed_id = ?1 AND position > 0
         )",
        [project_id.0.as_str()],
        |row| row.get::<_, bool>(0),
    )?;
    Ok(!has_work && !has_memory && !has_work_events && !has_started_feed)
}

fn corrupt(detail: impl Into<String>) -> StoreError {
    StoreError::InvalidGraphSnapshot(detail.into())
}

#[cfg(test)]
mod load_timing_tests {
    use super::*;

    #[test]
    fn captures_are_thread_local_and_nested_capture_preserves_outer_state() {
        let ((), timings) = capture_load_stages(|| {
            assert!(std::panic::catch_unwind(|| capture_load_stages(|| ())).is_err());
            std::thread::spawn(|| {
                assert!(LoadStageTimer::start(LoadStage::PrepareValidation).is_none());
                let ((), timings) = capture_load_stages(|| {
                    LoadStageTimer::start(LoadStage::PrepareValidation)
                        .unwrap()
                        .complete();
                });
                assert_eq!(timings.next_stage, 1);
            })
            .join()
            .unwrap();
            LoadStageTimer::start(LoadStage::PrepareValidation)
                .unwrap()
                .complete();
        });
        assert_eq!(timings.next_stage, 1);
        assert!(timings.completed[0]);
        assert!(timings.elapsed[1..].iter().all(Option::is_none));
        assert!(LoadStageTimer::start(LoadStage::PrepareValidation).is_none());
    }

    #[test]
    fn active_stage_unwind_and_invalid_sequences_leave_no_capture() {
        for failure in 0..4 {
            let panicked = std::panic::catch_unwind(|| {
                capture_load_stages(|| {
                    let timer = LoadStageTimer::start(LoadStage::PrepareValidation).unwrap();
                    match failure {
                        0 => panic!("active load stage unwind"),
                        1 => {
                            let _overlap = LoadStageTimer::start(LoadStage::TransactionBegin);
                        }
                        2 => {
                            timer.complete();
                            let _repeated_load =
                                LoadStageTimer::start(LoadStage::PrepareValidation);
                        }
                        _ => {
                            timer.complete();
                            let _skipped_stage =
                                LoadStageTimer::start(LoadStage::ProjectionCatalogFts);
                        }
                    }
                });
            });
            assert!(panicked.is_err());
            assert!(LoadStageTimer::start(LoadStage::PrepareValidation).is_none());
        }
    }
}
