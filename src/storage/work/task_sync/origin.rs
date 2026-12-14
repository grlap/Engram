//! Read and integrity validation for the new import origin only.

use super::{
    Connection, FORMAT, ImportOrigin, ORIGIN_KIND, ObjectId, ProjectDocument, SqliteStore,
    StoreError, TaskSyncRefusal, TaskTree, WorkItem, history, invalid,
};
use crate::RestoredRecord;
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};

mod native;
pub(super) use native::{native_endpoint, native_endpoints, references as native_references};

// Refusals that a task's import origin binding does not hold. The shared
// validators return them as plain invalid input to every caller; task
// export and import classify them as origin mismatches.
pub(super) const ITEM_BINDING_DIFFERS: &str = "task import origin item binding differs";
pub(super) const RECORD_BINDING_DIFFERS: &str = "task import origin record binding differs";
pub(super) const PROJECTION_DIFFERS: &str = "task projection differs from canonical import origin";
pub(super) const ORIGIN_ID_INVALID: &str = "invalid import origin id";
pub(super) const ORIGIN_MISSING: &str = "task import origin missing";
pub(super) const RECORD_MISSING: &str = "import origin restored record missing";
pub(super) const BINDING_INVALID: &str = "invalid task import origin binding";
pub(super) const TASK_MISSING: &str = "import origin task missing";
pub(super) const REFERENCE_MISSING: &str = "task import origin reference missing";
pub(super) const REFERENCE_INVALID: &str = "invalid task import origin reference";
const BINDING_REFUSALS: [&str; 10] = [
    ITEM_BINDING_DIFFERS,
    RECORD_BINDING_DIFFERS,
    PROJECTION_DIFFERS,
    ORIGIN_ID_INVALID,
    ORIGIN_MISSING,
    RECORD_MISSING,
    BINDING_INVALID,
    TASK_MISSING,
    REFERENCE_MISSING,
    REFERENCE_INVALID,
];

/// Classify one of the origin binding refusals above as an origin mismatch
/// at a task export or import boundary. Any other error, including the
/// scope errors below, passes through unchanged.
pub(super) fn classify_binding(error: StoreError) -> StoreError {
    match &error {
        StoreError::InvalidWork(message) if BINDING_REFUSALS.contains(&message.as_str()) => {
            TaskSyncRefusal::OriginMismatch.classify(error)
        }
        _ => error,
    }
}

type WitnessMemberMap = BTreeMap<crate::WorkId, crate::task_sync::TaskDocument>;
type CachedWitnessEntry = (crate::ProjectId, std::rc::Rc<WitnessMemberMap>);

struct OriginScope {
    owner: std::rc::Rc<()>,
    connection: usize,
    changes: u64,
    origins: HashMap<ObjectId, ImportOrigin>,
    planning: HashMap<ObjectId, std::rc::Rc<PlanningRecord>>,
    witness_members: HashMap<ObjectId, CachedWitnessEntry>,
    withdrawals: HashMap<crate::WorkId, std::collections::BTreeSet<ObjectId>>,
    publications: HashMap<crate::WorkId, Vec<crate::task_sync::TaskDocument>>,
    publication_snapshots: HashMap<(ObjectId, String), std::rc::Rc<PublicationSnapshot>>,
    evidence_admissions: super::evidence::BoundedAdmissionCache,
    publication_started: std::time::Instant,
}

impl OriginScope {
    fn sync_changes(&mut self, connection: &Connection) {
        let changes = connection.total_changes();
        if self.changes != changes {
            self.origins.clear();
            self.planning.clear();
            self.witness_members.clear();
            self.withdrawals.clear();
            self.publications.clear();
            self.evidence_admissions.clear();
            self.changes = changes;
        }
    }
}

pub(super) struct PlanningRecord {
    pub record: super::baseline::TaskSyncImportPlanning,
    pub notes: HashMap<(crate::WorkId, ObjectId), usize>,
}

struct PublicationSnapshot {
    commit: crate::task_sync::git::CommitObject,
    documents: BTreeMap<crate::WorkId, crate::task_sync::TaskDocument>,
}

pub(super) fn withdrawn_notes(
    connection: &Connection,
    work: crate::WorkId,
    load: impl FnOnce() -> Result<std::collections::BTreeSet<ObjectId>, StoreError>,
) -> Result<std::collections::BTreeSet<ObjectId>, StoreError> {
    let cached = ORIGIN_SCOPES.with(|scopes| {
        let mut scopes = scopes.borrow_mut();
        let scope = scopes
            .last_mut()
            .ok_or_else(|| invalid("withdrawal read outside snapshot scope"))?;
        if scope.connection != std::ptr::from_ref(connection) as usize {
            return Err(invalid("withdrawal read on a different connection"));
        }
        scope.sync_changes(connection);
        Ok(scope.withdrawals.get(&work).cloned())
    })?;
    if let Some(cached) = cached {
        return Ok(cached);
    }
    let result = load()?;
    ORIGIN_SCOPES.with(|scopes| {
        if let Some(scope) = scopes.borrow_mut().last_mut() {
            scope.withdrawals.insert(work, result.clone());
        }
    });
    Ok(result)
}

#[derive(Debug)]
pub(crate) struct OriginScopeGuard {
    owner: Option<std::rc::Rc<()>>,
}

impl Drop for OriginScopeGuard {
    fn drop(&mut self) {
        if let Some(owner) = &self.owner {
            ORIGIN_SCOPES.with(|scopes| {
                let mut scopes = scopes.borrow_mut();
                if let Some(depth) = scopes
                    .iter()
                    .position(|s| std::rc::Rc::ptr_eq(&s.owner, owner))
                {
                    // A misordered owner drop discards dependent scopes too;
                    // their later drops cannot remove a new transaction's scope.
                    scopes.truncate(depth);
                }
            });
        }
    }
}

thread_local! {
    static ORIGIN_SCOPES: RefCell<Vec<OriginScope>> = const { RefCell::new(Vec::new()) };
    #[cfg(test)]
    pub(super) static ENUMERATIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    #[cfg(test)]
    pub(super) static DECODES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    #[cfg(test)]
    pub(super) static PLANNING_DECODES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    #[cfg(test)]
    pub(super) static WITNESS_OBJECT_READS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
    #[cfg(test)]
    pub(super) static PUBLICATION_SNAPSHOT_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// A transient decoded-object cache lives within one transaction's read call.
/// Nested reads of that connection share it; the guard drops it before return,
/// including errors and unwinds, and before an owned read transaction ends.
/// Own writes invalidate it within that call; the next call always starts empty
/// so commits from other connections are observed in its new snapshot.
pub(in crate::storage) fn with_origin_scope<T>(
    connection: &Connection,
    read: impl FnOnce() -> Result<T, StoreError>,
) -> Result<T, StoreError> {
    let _scope = enter_origin_scope(connection)?;
    read()
}

/// The transaction owner drops this guard before committing or rolling back.
pub(in crate::storage) fn enter_origin_scope(
    connection: &Connection,
) -> Result<OriginScopeGuard, StoreError> {
    if connection.is_autocommit() {
        return Err(invalid("task origin scope requires a transaction"));
    }
    let key = std::ptr::from_ref(connection) as usize;
    let nested =
        ORIGIN_SCOPES.with(|scopes| scopes.borrow().last().is_some_and(|s| s.connection == key));
    if nested {
        return Ok(OriginScopeGuard { owner: None });
    }
    let owner = std::rc::Rc::new(());
    ORIGIN_SCOPES.with(|scopes| {
        scopes.borrow_mut().push(OriginScope {
            owner: std::rc::Rc::clone(&owner),
            connection: key,
            changes: connection.total_changes(),
            origins: HashMap::new(),
            planning: HashMap::new(),
            witness_members: HashMap::new(),
            withdrawals: HashMap::new(),
            publications: HashMap::new(),
            publication_snapshots: HashMap::new(),
            evidence_admissions: super::evidence::BoundedAdmissionCache::default(),
            publication_started: std::time::Instant::now(),
        });
    });
    Ok(OriginScopeGuard { owner: Some(owner) })
}

fn lookup(connection: &Connection, id: &ObjectId) -> Result<ImportOrigin, StoreError> {
    ORIGIN_SCOPES.with(|scopes| {
        let mut scopes = scopes.borrow_mut();
        let scope = scopes
            .last_mut()
            .ok_or_else(|| invalid("task origin read outside snapshot scope"))?;
        if scope.connection != std::ptr::from_ref(connection) as usize {
            return Err(invalid("task origin read on a different connection"));
        }
        scope.sync_changes(connection);
        if let Some(origin) = scope.origins.get(id) {
            return Ok(origin.clone());
        }
        let origin = read_origin(connection, id.as_str())?;
        scope.origins.insert(id.clone(), origin.clone());
        Ok(origin)
    })
}

/// Shared history borrows one verified immutable record per read snapshot.
pub(super) fn planning_record(
    connection: &Connection,
    id: &ObjectId,
    project: &crate::ProjectId,
) -> Result<std::rc::Rc<PlanningRecord>, StoreError> {
    ORIGIN_SCOPES.with(|scopes| {
        let mut scopes = scopes.borrow_mut();
        let scope = scopes
            .last_mut()
            .ok_or_else(|| invalid("planning read outside snapshot scope"))?;
        if scope.connection != std::ptr::from_ref(connection) as usize {
            return Err(invalid("planning read on a different connection"));
        }
        scope.sync_changes(connection);
        if let Some(cached) = scope.planning.get(id) {
            if cached.record.project_id != *project {
                return Err(invalid("shared planning belongs to another project"));
            }
            return Ok(std::rc::Rc::clone(cached));
        }
        #[cfg(test)]
        PLANNING_DECODES.with(|count| count.set(count.get() + 1));
        let record = super::folder::retained_planning_on(connection, id, project)?;
        let notes = record
            .changes
            .iter()
            .filter_map(|(work, task)| task.as_ref().map(|task| (work, task)))
            .flat_map(|(work, task)| {
                task.notes
                    .iter()
                    .enumerate()
                    .map(move |(index, note)| ((*work, note.id.clone()), index))
            })
            .collect();
        let record = std::rc::Rc::new(PlanningRecord { record, notes });
        scope
            .planning
            .insert(id.clone(), std::rc::Rc::clone(&record));
        Ok(record)
    })
}

pub(in crate::storage) enum ScopedAdmissionLookup {
    NoScope,
    Miss,
    Hit(std::rc::Rc<HashSet<ObjectId>>),
}

/// Looks up a cached canonical `task_sync_evidence_admission` imported-object
/// set inside an active `OriginScope` for `connection`.
pub(in crate::storage) fn evidence_admission_lookup_in_scope(
    connection: &Connection,
    admission_id: &str,
) -> ScopedAdmissionLookup {
    let key = std::ptr::from_ref(connection) as usize;
    ORIGIN_SCOPES.with(|scopes| {
        let mut scopes = scopes.borrow_mut();
        let Some(scope) = scopes.last_mut().filter(|s| s.connection == key) else {
            return ScopedAdmissionLookup::NoScope;
        };
        scope.sync_changes(connection);
        match scope.evidence_admissions.get(admission_id) {
            Some(hit) => ScopedAdmissionLookup::Hit(hit),
            None => ScopedAdmissionLookup::Miss,
        }
    })
}

/// Inserts a decoded canonical `task_sync_evidence_admission` imported-object
/// set into the active `OriginScope`'s bounded FIFO cache.
pub(in crate::storage) fn evidence_admission_store_in_scope(
    connection: &Connection,
    admission_id: String,
    members: std::rc::Rc<HashSet<ObjectId>>,
) {
    let key = std::ptr::from_ref(connection) as usize;
    ORIGIN_SCOPES.with(|scopes| {
        let mut scopes = scopes.borrow_mut();
        if let Some(scope) = scopes.last_mut().filter(|s| s.connection == key) {
            scope.evidence_admissions.insert(admission_id, members);
        }
    });
}

/// Uses the snapshot-scoped planning cache when `connection` has an active
/// `OriginScope`, otherwise falls back to direct canonical decoding.
pub(super) fn planning_record_cached_or_direct(
    connection: &Connection,
    id: &ObjectId,
    project: &crate::ProjectId,
) -> Result<std::rc::Rc<PlanningRecord>, StoreError> {
    let has_scope = ORIGIN_SCOPES.with(|scopes| {
        scopes
            .borrow()
            .last()
            .is_some_and(|scope| scope.connection == std::ptr::from_ref(connection) as usize)
    });
    if has_scope {
        return planning_record(connection, id, project);
    }
    #[cfg(test)]
    PLANNING_DECODES.with(|count| count.set(count.get() + 1));
    let record = super::folder::retained_planning_on(connection, id, project)?;
    let notes = record
        .changes
        .iter()
        .filter_map(|(work, task)| task.as_ref().map(|task| (work, task)))
        .flat_map(|(work, task)| {
            task.notes
                .iter()
                .enumerate()
                .map(move |(index, note)| ((*work, note.id.clone()), index))
        })
        .collect();
    Ok(std::rc::Rc::new(PlanningRecord { record, notes }))
}

/// Resolves one canonical task document from an immutable historical witness
/// record, sharing decoded batch objects across all tasks in the current
/// `OriginScope` without re-reading or re-validating `objects.canonical_json`.
pub(super) fn canonical_witness_document(
    connection: &Connection,
    record_id: &ObjectId,
    project: &crate::ProjectId,
    work_id: crate::WorkId,
) -> Result<Option<crate::task_sync::TaskDocument>, StoreError> {
    let has_scope = ORIGIN_SCOPES.with(|scopes| {
        let mut scopes = scopes.borrow_mut();
        let Some(scope) = scopes.last_mut() else {
            return false;
        };
        if scope.connection != std::ptr::from_ref(connection) as usize {
            return false;
        }
        scope.sync_changes(connection);
        true
    });
    if has_scope {
        let cached = ORIGIN_SCOPES.with(|scopes| {
            let scopes = scopes.borrow();
            let scope = scopes.last()?;
            if let Some(plan) = scope.planning.get(record_id) {
                return Some(if plan.record.project_id == *project {
                    Ok(plan
                        .record
                        .changes
                        .get(&work_id)
                        .and_then(Option::as_ref)
                        .cloned())
                } else {
                    Err(invalid("shared planning belongs to another project"))
                });
            }
            if let Some((cached_project, members)) = scope.witness_members.get(record_id) {
                return Some(if cached_project == project {
                    Ok(members.get(&work_id).cloned())
                } else {
                    Err(StoreError::InvalidWorkProjection(
                        "canonical source member belongs to another project".into(),
                    ))
                });
            }
            None
        });
        if let Some(result) = cached {
            return result;
        }
    }
    #[cfg(test)]
    WITNESS_OBJECT_READS.with(|count| count.set(count.get().saturating_add(1)));
    let object_kind: String = rusqlite::OptionalExtension::optional(
        connection
            .prepare_cached("SELECT object_kind FROM objects WHERE object_id=?1")?
            .query_row([record_id.as_str()], |row| row.get(0)),
    )?
    .ok_or_else(|| {
        StoreError::InvalidWorkProjection(
            "historical witness record is missing from canonical objects".into(),
        )
    })?;
    if object_kind == super::folder::IMPORT_PLANNING_KIND {
        let plan = planning_record_cached_or_direct(connection, record_id, project)?;
        return Ok(plan
            .record
            .changes
            .get(&work_id)
            .and_then(Option::as_ref)
            .cloned());
    }
    let canonical_bytes: Vec<u8> = rusqlite::OptionalExtension::optional(
        connection
            .prepare_cached("SELECT canonical_json FROM objects WHERE object_id=?1")?
            .query_row([record_id.as_str()], |row| row.get(0)),
    )?
    .ok_or_else(|| {
        StoreError::InvalidWorkProjection(
            "historical witness record is missing from canonical objects".into(),
        )
    })?;
    let canonical = crate::CanonicalObject::stored(record_id, canonical_bytes)?;
    let members = std::rc::Rc::new(super::closure::documents::canonical_members(
        &object_kind,
        &canonical,
        project,
    )?);
    let doc = members.get(&work_id).cloned();
    if has_scope {
        ORIGIN_SCOPES.with(|scopes| {
            if let Some(scope) = scopes.borrow_mut().last_mut()
                && scope.connection == std::ptr::from_ref(connection) as usize
            {
                scope
                    .witness_members
                    .insert(record_id.clone(), (project.clone(), members));
            }
        });
    }
    Ok(doc)
}

pub(super) fn published_members(
    connection: &Connection,
    item: &WorkItem,
) -> Result<Vec<crate::task_sync::TaskDocument>, StoreError> {
    let cached = ORIGIN_SCOPES.with(|scopes| {
        let mut scopes = scopes.borrow_mut();
        let scope = scopes
            .last_mut()
            .ok_or_else(|| invalid("publication read outside snapshot scope"))?;
        if scope.connection != std::ptr::from_ref(connection) as usize {
            return Err(invalid("publication read on a different connection"));
        }
        scope.sync_changes(connection);
        Ok(scope.publications.get(&item.work_id).cloned())
    })?;
    if let Some(cached) = cached {
        return Ok(cached);
    }
    let documents = super::ledger::publication_members_on(connection, item)?;
    ORIGIN_SCOPES.with(|scopes| {
        if let Some(scope) = scopes.borrow_mut().last_mut() {
            scope.publications.insert(item.work_id, documents.clone());
        }
    });
    Ok(documents)
}

/// One exact complete-folder publication is read at most once per exchange
/// capture. Its immutable Git bytes survive local SQL writes in this scope;
/// bindings and confirmed outcomes are still checked afresh by their owner.
pub(super) fn published_snapshot_member(
    connection: &Connection,
    binding_id: &ObjectId,
    binding: &crate::task_sync::ledger::Binding,
    expected: &crate::task_sync::ledger::RetainedCommit,
    work: crate::WorkId,
) -> Result<Option<crate::task_sync::TaskDocument>, StoreError> {
    let key = (binding_id.clone(), expected.oid.clone());
    let (cached, remaining) = ORIGIN_SCOPES.with(|scopes| {
        let scopes = scopes.borrow();
        let scope = scopes
            .last()
            .ok_or_else(|| invalid("publication read outside snapshot scope"))?;
        if scope.connection != std::ptr::from_ref(connection) as usize {
            return Err(invalid("publication read on a different connection"));
        }
        Ok((
            scope.publication_snapshots.get(&key).cloned(),
            crate::operation_time::MINIMUM.saturating_sub(scope.publication_started.elapsed()),
        ))
    })?;
    let snapshot = if let Some(cached) = cached {
        cached
    } else {
        #[cfg(test)]
        PUBLICATION_SNAPSHOT_READS.with(|count| count.set(count.get() + 1));
        let snapshot = crate::task_sync::git::read_task_snapshot_bounded(
            &binding.repository.git_directory, &binding.project, &expected.oid, remaining,
        ).map_err(|error| TaskSyncRefusal::IncrementalBasisUnavailable.invalid(format!(
            "confirmed publication {} in {} cannot be read within the exchange deadline: {error}; restore this repository and retained commit before retrying, preserving the incoming edits",
            expected.oid, binding.repository.git_directory.display(),
        )))?;
        let snapshot = std::rc::Rc::new(PublicationSnapshot {
            commit: snapshot.commit,
            documents: snapshot
                .tree
                .tasks
                .into_iter()
                .map(|task| (task.id, task))
                .collect(),
        });
        ORIGIN_SCOPES.with(|scopes| {
            if let Some(scope) = scopes.borrow_mut().last_mut() {
                scope
                    .publication_snapshots
                    .insert(key, std::rc::Rc::clone(&snapshot));
            }
        });
        snapshot
    };
    if snapshot.commit.tree != expected.tree
        || snapshot.commit.raw_bytes_fingerprint != expected.raw_bytes_fingerprint
    {
        return Err(invalid(
            "confirmed publication commit differs from retained bytes",
        ));
    }
    Ok(snapshot.documents.get(&work).cloned())
}

pub(super) fn for_item(
    connection: &Connection,
    item: &WorkItem,
) -> Result<Option<ImportOrigin>, StoreError> {
    if item.created_by.source_tool.as_deref() != Some(super::IMPORT_TOOL) {
        return Ok(None);
    }
    let id = super::origin_reference(&item.created_by)?;
    let origin = lookup(connection, &id)?;
    validate_record(connection, &origin)?;
    if origin.project_id != item.project_id
        || origin.task.id != item.work_id
        || item.created_by != super::linked_actor(&origin.actor, &id)
    {
        return Err(invalid(ITEM_BINDING_DIFFERS));
    }
    Ok(Some(origin))
}

/// The immutable local revision-one bindings; later shared heads are not
/// the baseline against which native acceptance changes are compared.
pub(in crate::storage::work) fn original_acceptance_bindings(
    connection: &Connection,
    item: &WorkItem,
    record_id: &ObjectId,
) -> Result<Vec<crate::domain::AcceptanceBinding>, StoreError> {
    let Some(origin) = for_item(connection, item)? else {
        return Ok(Vec::new());
    };
    if &origin.record_id != record_id {
        let record: Option<RestoredRecord> = super::SqliteStore::get_canonical_object_on(
            connection,
            record_id,
            "work_restored_record",
        )?
        .map(|object| object.decode())
        .transpose()?;
        let valid_correction = match record {
            Some(record) if record.work_id == item.work_id => {
                super::reported::is_linked_correction_proof(connection, &record)?
            }
            _ => false,
        };
        if !valid_correction {
            return Err(invalid(RECORD_BINDING_DIFFERS));
        }
    }
    Ok(origin.task.acceptance_bindings)
}

/// A selected addition was already admitted from a committed document even
/// when no ordinary baseline has recorded the task yet.
pub(super) fn selected_addition_on(
    connection: &Connection,
    project: &crate::ProjectId,
    task: crate::WorkId,
) -> Result<bool, StoreError> {
    let item = match super::super::query::load_work_item(connection, task) {
        Ok(item) => item,
        Err(StoreError::WorkNotFound(_)) => return Ok(false),
        Err(error) => return Err(error),
    };
    if item.project_id != *project
        || item.created_by.source_tool.as_deref() != Some(super::IMPORT_TOOL)
    {
        return Ok(false);
    }
    let origin = lookup(connection, &super::origin_reference(&item.created_by)?)?;
    let selected = origin.actor.provenance_chain.iter().any(|link| {
        link.source == crate::task_sync::SELECTED_COMMIT_PROVENANCE
            && link.relation == crate::domain::ProvenanceRelation::DerivedFrom
            && link.reference.is_some()
    });
    if selected {
        return Ok(validate_record(connection, &origin)? == task && origin.project_id == *project);
    }
    Ok(false)
}

/// Doctor-only verification of a restored imported item projection against its
/// canonical `task_sync_import_origin` record (including linked-correction proofs).
pub(in crate::storage::work) fn validate_item_origin(
    connection: &Connection,
    record_id: &ObjectId,
    record: &RestoredRecord,
    item: &WorkItem,
) -> Result<bool, StoreError> {
    if item.created_by.source_tool.as_deref() != Some(super::IMPORT_TOOL) {
        return Ok(false);
    }
    let id = super::origin_reference(&item.created_by)?;
    let origin = lookup(connection, &id)?;
    validate_record(connection, &origin)?;
    if &origin.record_id != record_id {
        let original = origin.task.completion.as_ref();
        let current = record.history.completion.as_ref();
        if record.generation_index == 0
            || record.project_id != item.project_id
            || record.work_id != item.work_id
            || record.relations.prerequisites != origin.task.prerequisites
            || record.relations.blockers != origin.task.snapshot_blockers()
            || !record.history.notes.is_empty()
            || !matches!((original, current), (Some(before), Some(after))
                if before.completed_at == after.completed_at
                    && before.actor == crate::task_sync::SharedActor::from_actor(&after.actor))
            || !super::reported::is_linked_correction_proof(connection, record)?
        {
            return Err(invalid(RECORD_BINDING_DIFFERS));
        }
    }
    if origin.project_id != item.project_id
        || origin.task.id != item.work_id
        || item.created_by != super::linked_actor(&origin.actor, &id)
        || item.created_at != origin.imported_at
        || item.updated_at != origin.imported_at
        || item.acceptance_bindings != origin.task.acceptance_bindings
        || origin.task.snapshot_with_root(record.item.root_id) != record.item
    {
        return Err(invalid(PROJECTION_DIFFERS));
    }
    Ok(true)
}

pub(in crate::storage) fn verify_origins(
    connection: &Connection,
    inventory: Option<&crate::storage::doctor::DoctorObjectInventory>,
    checked: &mut usize,
    invalid_records: &mut Vec<String>,
) -> Result<(), StoreError> {
    super::producing_origin::verify_on(connection, inventory, checked, invalid_records)?;
    #[cfg(test)]
    ENUMERATIONS.with(|count| count.set(count.get() + 1));
    let ids = if let Some(inventory) = inventory {
        inventory.ids_by_kind(ORIGIN_KIND).to_vec()
    } else {
        connection
            .prepare("SELECT object_id FROM objects WHERE object_kind = ?1 ORDER BY object_id")?
            .query_map([ORIGIN_KIND], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?
    };
    let mut projects = BTreeMap::<String, (bool, Vec<crate::task_sync::TaskDocument>)>::new();
    let mut records = HashSet::new();
    let mut note_ids = HashSet::new();
    let mut roots = HashMap::new();
    for id in ids {
        *checked += 1;
        match read_origin(connection, &id).and_then(|origin| {
            let root = validate_record(connection, &origin)?;
            let bytes: Vec<u8> = connection.query_row(
                "SELECT item_json FROM work_items WHERE work_id = ?1",
                [origin.task.id.0.to_string()],
                |row| row.get(0),
            )?;
            let item: WorkItem = serde_json::from_slice(&bytes)?;
            if super::origin_reference(&item.created_by)?.as_str() != id
                || item.created_by
                    != super::linked_actor(
                        &origin.actor,
                        &ObjectId::from_stored(id.clone())
                            .ok_or_else(|| invalid(ORIGIN_ID_INVALID))?,
                    )
            {
                return Err(invalid("import origin projection reference differs"));
            }
            if !records.insert(origin.record_id.clone()) {
                return Err(invalid("duplicate import record binding"));
            }
            crate::task_sync::notes::validate_note_structure(&origin.task.notes)?;
            if !origin.notes_included && !origin.task.notes.is_empty() {
                return Err(invalid("import origin notes inclusion differs"));
            }
            for note in &origin.task.notes {
                if !note_ids.insert(note.id.clone()) {
                    return Err(invalid("duplicate shared note id across import origins"));
                }
            }
            roots.insert((origin.project_id.0.clone(), origin.task.id), root);
            Ok(origin)
        }) {
            Ok(origin) => {
                let project = projects.entry(origin.project_id.0).or_default();
                project.0 |= origin.notes_included;
                project.1.push(origin.task);
            }
            Err(_) => invalid_records.push(format!("task_sync_import_origin:{id}")),
        }
    }
    for (project, (notes_included, mut tasks)) in projects {
        // A rejected imported origin can still be referenced by a valid one.
        // Loading that endpoint validates its binding again. Doctor records
        // such corrupt data as an invalid graph; admission keeps its strict
        // endpoint refusal. Database access errors still fail the audit.
        let endpoints =
            match native_endpoints(connection, &crate::ProjectId(project.clone()), &tasks) {
                Ok(endpoints) => endpoints,
                Err(
                    StoreError::InvalidWork(_)
                    | StoreError::InvalidWorkProjection(_)
                    | StoreError::InvalidStoredKey(_)
                    | StoreError::ObjectKindMismatch { .. }
                    | StoreError::Json(_),
                ) => {
                    invalid_records.push(format!("task_sync_import_graph:{project}"));
                    continue;
                }
                Err(error) => return Err(error),
            };
        for endpoint in endpoints {
            roots.insert((project.clone(), endpoint.task.id), endpoint.root);
            tasks.push(endpoint.task);
        }
        let tree = TaskTree {
            project: ProjectDocument {
                format: FORMAT.into(),
                project_id: crate::ProjectId(project.clone()),
                notes_included,
            },
            tasks,
        };
        let valid = tree.validate_stored().is_ok()
            && tree.snapshots().is_ok_and(|items| {
                items
                    .iter()
                    .all(|item| roots.get(&(project.clone(), item.work_id)) == Some(&item.root_id))
            });
        if !valid {
            invalid_records.push(format!("task_sync_import_graph:{project}"));
        }
    }
    Ok(())
}

/// Every import origin the store holds, in object-id order. Folder admission
/// judges an addition against the whole origin history this audit validates.
pub(super) fn all_origins(connection: &Connection) -> Result<Vec<ImportOrigin>, StoreError> {
    connection
        .prepare("SELECT object_id FROM objects WHERE object_kind = ?1 ORDER BY object_id")?
        .query_map([ORIGIN_KIND], |row| row.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .map(|id| read_origin(connection, &id))
        .collect()
}

fn read_origin(connection: &Connection, id: &str) -> Result<ImportOrigin, StoreError> {
    #[cfg(test)]
    DECODES.with(|count| count.set(count.get() + 1));
    let key = ObjectId::from_stored(id.to_owned()).ok_or_else(|| invalid(ORIGIN_ID_INVALID))?;
    SqliteStore::get_canonical_object_on(connection, &key, ORIGIN_KIND)?
        .ok_or_else(|| invalid(ORIGIN_MISSING))?
        .decode()
}

pub(super) fn validate_record(
    connection: &Connection,
    origin: &ImportOrigin,
) -> Result<crate::WorkId, StoreError> {
    origin
        .actor
        .validate_attribution_context()
        .map_err(invalid)?;
    let record: RestoredRecord = SqliteStore::get_canonical_object_on(
        connection,
        &origin.record_id,
        "work_restored_record",
    )?
    .ok_or_else(|| invalid(RECORD_MISSING))?
    .decode()?;
    if record.schema_version != crate::WORK_GRAPH_SNAPSHOT_SCHEMA_VERSION
        || origin
            .actor
            .provenance_chain
            .iter()
            .any(|link| link.source == ORIGIN_KIND)
        || record.generation_index != 0
        || record.project_id != origin.project_id
        || record.work_id != origin.task.id
        || record.item != origin.task.snapshot_with_root(record.item.root_id)
        || record.relations.prerequisites != origin.task.prerequisites
        || record.relations.blockers != origin.task.snapshot_blockers()
        || record.history != history(&origin.task, &origin.actor, origin.imported_at)
        || origin.actor.actor_id.trim().is_empty()
        || origin.actor.actor_id.trim() != origin.actor.actor_id
        || origin.actor.actor_kind.trim().is_empty()
        || origin.actor.actor_kind.trim() != origin.actor.actor_kind
        || origin
            .actor
            .session_id
            .as_ref()
            .is_none_or(|id| id.0.trim().is_empty())
    {
        return Err(invalid(BINDING_INVALID));
    }
    let exists: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM work_items WHERE work_id = ?1 AND project_id = ?2)",
        [&origin.task.id.0.to_string(), &origin.project_id.0],
        |row| row.get(0),
    )?;
    if !exists {
        return Err(invalid(TASK_MISSING));
    }
    Ok(record.item.root_id)
}
