//! Project-memory text exchange through the ordinary local write invariants.

use std::collections::BTreeMap;
use std::ops::ControlFlow;

use super::{
    ActorContext, CanonicalObject, ForgetProjectMemoryRequest,
    MAX_PROJECT_MEMORY_ATTRIBUTION_TEXT_BYTES, MemoryProjectionMode, MemoryStatus, ObjectId,
    RememberProjectMemoryRequest, Sensitivity, SqliteStore, StoreError, StoredProjectMemory,
    history, lookup_project_memory_history_on, prepare_project_memory, project_memory_history_on,
    project_memory_state_on, resolve_retiring_target_on, state,
    validate_project_memory_actor_shape, validate_project_memory_authorization,
    validated_project_memory_actor,
};
use crate::{
    DevelopmentNoopRedactor,
    task_sync::memories::{
        self, ExportOutcome, Head, ImportOutcome, ImportProvenance, ImportRequest, KeyHistory,
        Revision, Source, WithheldKey,
    },
};

fn invalid(text: &str) -> StoreError {
    StoreError::InvalidProjectMemory(text.into())
}

fn revision(
    entry: &StoredProjectMemory,
    project: &crate::ProjectId,
    key: &str,
    previous: Option<ObjectId>,
) -> Result<Revision, StoreError> {
    if entry.version.sensitivity != Sensitivity::Internal {
        return Err(invalid(
            "unsupported memory sensitivity: only Internal history is exchangeable",
        ));
    }
    let provenance = if let Some(tag) = ImportProvenance::from_actor(&entry.version.actor)? {
        tag.validate_capture(project, Some(key), &entry.version.body)?;
        if tag.retiring_target != entry.version.retiring_target {
            return Err(invalid("stored import target differs from source tag"));
        }
        tag
    } else {
        ImportProvenance {
            format: memories::FORMAT.into(),
            project_id: project.clone(),
            key: key.into(),
            revision_id: entry.version_id.clone(),
            previous,
            body_sha256: memories::body_sha256(&entry.version.body),
            retiring_target: entry.version.retiring_target.clone(),
            source_clear: entry.version.retiring_target_cleared,
            source: Source::from_actor(&entry.version.actor, entry.version.created_at),
        }
    };
    provenance.marked()?;
    Ok(Revision {
        provenance,
        body: entry.version.body.clone(),
    })
}

fn same_value(local: &Revision, shared: &Revision) -> bool {
    local.body == shared.body
        && local.provenance.source == shared.provenance.source
        && local.provenance.retiring_target == shared.provenance.retiring_target
        && local.provenance.source_clear == shared.provenance.source_clear
}

fn shared_local(local: &Revision, shared: &Revision, imported: bool) -> bool {
    same_value(local, shared) && (!imported || local.provenance == shared.provenance)
}

fn entry_matches_shared(
    entry: &StoredProjectMemory,
    project: &crate::ProjectId,
    key: &str,
    tag: Option<&ImportProvenance>,
    shared: &Revision,
) -> Result<bool, StoreError> {
    if entry.version.sensitivity != Sensitivity::Internal {
        return Err(invalid(
            "unsupported memory sensitivity: only Internal history is exchangeable",
        ));
    }
    if let Some(tag) = tag {
        tag.validate_capture(project, Some(key), &entry.version.body)?;
        if tag.retiring_target != entry.version.retiring_target {
            return Err(invalid("stored import target differs from source tag"));
        }
        tag.marked()?;
        return Ok(entry.version.body == shared.body && *tag == shared.provenance);
    }
    Ok(entry.version.body == shared.body
        && Source::from_actor(&entry.version.actor, entry.version.created_at)
            == shared.provenance.source
        && entry.version.retiring_target == shared.provenance.retiring_target
        && entry.version.retiring_target_cleared == shared.provenance.source_clear)
}

// Value equality can enroll an untagged native version, but a learned shared
// identity must retain its complete portable provenance on every fallback.
fn shared_prefix(
    history: &[StoredProjectMemory],
    project: &crate::ProjectId,
    key: &str,
    chain: &[ObjectId],
    revisions: &BTreeMap<ObjectId, Revision>,
) -> Result<(usize, bool), StoreError> {
    let mut prefix = 0;
    for (entry, id) in history.iter().zip(chain) {
        let tag = ImportProvenance::from_actor(&entry.version.actor)?;
        let shared = revisions
            .get(id)
            .ok_or_else(|| invalid("shared prefix file missing"))?;
        if !entry_matches_shared(entry, project, key, tag.as_ref(), shared)? {
            return Ok((prefix, tag.is_some()));
        }
        prefix += 1;
    }
    Ok((prefix, false))
}

struct SharedAnchor {
    local: usize,
    shared: usize,
}

fn find_shared_anchor(
    history: &[StoredProjectMemory],
    selected: &KeyHistory,
    chain: &[ObjectId],
) -> Result<Option<SharedAnchor>, StoreError> {
    let mut matched: Option<(usize, ObjectId)> = None;
    for (local, entry) in history.iter().enumerate() {
        let tag = ImportProvenance::from_actor(&entry.version.actor)?;
        let rev_id = tag
            .as_ref()
            .map_or(&entry.version_id, |provenance| &provenance.revision_id);
        if let Some(shared) = selected.revisions.get(rev_id) {
            if !entry_matches_shared(
                entry,
                &selected.project_id,
                &selected.key,
                tag.as_ref(),
                shared,
            )? {
                return Err(invalid("selected shared identity has different content"));
            }
            matched = Some((local, rev_id.clone()));
        }
    }
    Ok(matched.and_then(|(local, rev_id)| {
        chain
            .iter()
            .position(|id| id == &rev_id)
            .map(|shared| SharedAnchor { local, shared })
    }))
}

fn local_suffix_extends_anchor(
    history: &[StoredProjectMemory],
    local_anchor: usize,
    anchor_id: &ObjectId,
) -> Result<bool, StoreError> {
    let mut shared_descendants = std::collections::BTreeSet::from([anchor_id.clone()]);
    let mut expected_native_parent = &history[local_anchor].version_id;
    for entry in history.iter().skip(local_anchor + 1) {
        if entry.version.parents.as_slice() != std::slice::from_ref(expected_native_parent) {
            return Ok(false);
        }
        if let Some(tag) = ImportProvenance::from_actor(&entry.version.actor)? {
            if !tag
                .previous
                .as_ref()
                .is_some_and(|prev| shared_descendants.contains(prev))
            {
                return Ok(false);
            }
            shared_descendants.insert(tag.revision_id);
        } else {
            shared_descendants.insert(entry.version_id.clone());
        }
        expected_native_parent = &entry.version_id;
    }
    Ok(true)
}

const INCOMPATIBLE_IMPORTED_CHAIN: &str = "memory_imported_chain_incompatible: learned shared identity differs; explicit compared-input merge or rebaseline required";
const DIVERGED_IMPORT_HISTORY: &str = "memory_history_diverged: memory histories diverge; explicit compared-input agent merge required";

fn import_history_refusal(reason: &str, local: &ObjectId, incoming: &ObjectId) -> StoreError {
    StoreError::InvalidProjectMemory(format!(
        "{reason}; local native revision {local}; incoming shared revision {incoming}"
    ))
}

fn export_key(
    project: &crate::ProjectId,
    key: &str,
    history: &[StoredProjectMemory],
    selected: Option<&KeyHistory>,
) -> Result<KeyHistory, StoreError> {
    export_key_for_comparison(project, key, history, selected, false, false)
}

fn unseen_shared_revisions(
    project: &crate::ProjectId,
    key: &str,
    history: &[StoredProjectMemory],
    selected: &KeyHistory,
) -> Result<Vec<ObjectId>, StoreError> {
    let Head::Active { chain } = &selected.head else {
        return Ok(Vec::new());
    };
    let mut local = Vec::new();
    let mut previous = None;
    for entry in history {
        let value = revision(entry, project, key, previous)?;
        previous = Some(value.provenance.revision_id.clone());
        let imported = ImportProvenance::from_actor(&entry.version.actor)?.is_some();
        local.push((value, imported));
    }
    Ok(chain
        .iter()
        .filter(|id| {
            !local
                .iter()
                .any(|(value, imported)| shared_local(value, &selected.revisions[*id], *imported))
        })
        .cloned()
        .collect())
}

fn require_seen_shared_revisions(
    project: &crate::ProjectId,
    key: &str,
    history: &[StoredProjectMemory],
    selected: &KeyHistory,
) -> Result<(), StoreError> {
    let unseen = unseen_shared_revisions(project, key, history, selected)?;
    if !unseen.is_empty() {
        return Err(invalid(&format!(
            "memory_retirement_import_required: selected shared suffix must be imported before tombstone export; unseen revisions {unseen:?}; {}",
            memories::retirement_remedy(key),
        )));
    }
    Ok(())
}

fn export_key_for_comparison(
    project: &crate::ProjectId,
    key: &str,
    history: &[StoredProjectMemory],
    selected: Option<&KeyHistory>,
    imported_suffix: bool,
    retire_unseen: bool,
) -> Result<KeyHistory, StoreError> {
    memories::validate_key(key)?;
    let head = history
        .last()
        .ok_or_else(|| invalid("memory history is empty"))?;
    if let Some(selected) = selected {
        selected.validate()?;
        if &selected.project_id != project || selected.key != key {
            return Err(invalid("selected memory belongs to another project/key"));
        }
    }
    if history
        .iter()
        .any(|entry| entry.version.sensitivity != Sensitivity::Internal)
    {
        return Err(invalid(
            "unsupported memory sensitivity: whole key withheld",
        ));
    }
    if retire_unseen && head.assertion.status != MemoryStatus::Tombstoned {
        return Err(invalid("--retire-unseen requires a locally retired key"));
    }
    if head.assertion.status == MemoryStatus::Tombstoned {
        if let Some(selected) = selected
            && let Head::Tombstone { source } = &selected.head
        {
            retirement_reference(source)?;
            return Ok(selected.clone());
        }
        if let Some(selected) = selected
            && !retire_unseen
        {
            require_seen_shared_revisions(project, key, history, selected)?;
        }
        let source = retirement_source(&head.assertion.actor)?.unwrap_or_else(|| {
            Source::from_actor(&head.assertion.actor, head.assertion.created_at)
        });
        retirement_reference(&source)?;
        let result = KeyHistory {
            format: memories::FORMAT.into(),
            project_id: project.clone(),
            key: key.into(),
            head: Head::Tombstone { source },
            revisions: BTreeMap::new(),
        };
        result.validate()?;
        return Ok(result);
    }
    if selected.is_some_and(|s| matches!(s.head, Head::Tombstone { .. })) {
        return Err(invalid(
            "cannot export active memory over a selected permanent tombstone",
        ));
    }
    let mut result = selected.cloned().unwrap_or_else(|| KeyHistory {
        format: memories::FORMAT.into(),
        project_id: project.clone(),
        key: key.into(),
        head: Head::Active { chain: Vec::new() },
        revisions: BTreeMap::new(),
    });
    let mut native = Vec::new();
    let mut previous = None;
    for entry in history {
        let value = revision(entry, project, key, previous)?;
        previous = Some(value.provenance.revision_id.clone());
        native.push(value);
    }
    let Head::Active { chain } = &mut result.head else {
        unreachable!()
    };
    let mut anchor = None;
    for (index, value) in native.iter().enumerate() {
        if let Some(position) = chain
            .iter()
            .position(|id| id == &value.provenance.revision_id)
        {
            let shared = result
                .revisions
                .get(&chain[position])
                .ok_or_else(|| invalid("shared anchor file missing"))?;
            if !shared_local(
                value,
                shared,
                ImportProvenance::from_actor(&history[index].version.actor)?.is_some(),
            ) {
                return Err(invalid(
                    "shared anchor identity has different immutable content",
                ));
            }
            anchor = Some((index, position));
        }
    }
    let start = if let Some((index, position)) = anchor {
        if position + 1 != chain.len() {
            return Err(invalid(
                "selected shared suffix must be imported before export",
            ));
        }
        index + 1
    } else if chain.is_empty() {
        0
    } else {
        let (prefix, incompatible) =
            shared_prefix(history, project, key, chain, &result.revisions)?;
        if prefix != chain.len() {
            if incompatible {
                return Err(invalid(INCOMPATIBLE_IMPORTED_CHAIN));
            }
            return Err(invalid(
                "memory histories diverge; explicit agent merge required",
            ));
        }
        prefix
    };
    for (index, mut value) in native.into_iter().enumerate().skip(start) {
        if ImportProvenance::from_actor(&history[index].version.actor)?.is_some() {
            if !imported_suffix || value.provenance.previous != chain.last().cloned() {
                return Err(invalid(
                    "imported suffix is outside the compared predecessor chain",
                ));
            }
        } else {
            value.provenance.previous = chain.last().cloned();
        }
        chain.push(value.provenance.revision_id.clone());
        result
            .revisions
            .insert(value.provenance.revision_id.clone(), value);
    }
    result.validate()?;
    Ok(result)
}

fn export_authored_merge(
    project: &crate::ProjectId,
    key: &str,
    history: &[StoredProjectMemory],
    inputs: &memories::MergeInputs,
    current_selection: Option<&KeyHistory>,
) -> Result<KeyHistory, StoreError> {
    let (head, earlier) = history
        .split_last()
        .ok_or_else(|| invalid("authored memory merge has no local result"))?;
    if head.assertion.status != MemoryStatus::Active
        || ImportProvenance::from_actor(&head.version.actor)?.is_some()
    {
        return Err(invalid(
            "memory merge result must be a newly authored active local revision",
        ));
    }
    let compared =
        export_key_for_comparison(project, key, earlier, inputs.common.as_ref(), true, false)?;
    if compared != inputs.local {
        return Err(invalid(
            "authored memory merge local compared input is stale",
        ));
    }
    let mut selected = inputs.common.clone().unwrap_or_else(|| KeyHistory {
        format: memories::FORMAT.into(),
        project_id: project.clone(),
        key: key.into(),
        head: Head::Active { chain: Vec::new() },
        revisions: BTreeMap::new(),
    });
    let Head::Active { chain } = &mut selected.head else {
        return Err(invalid("authored memory merge cannot replace retirement"));
    };
    let result = revision(head, project, key, chain.last().cloned())?;
    chain.push(result.provenance.revision_id.clone());
    selected
        .revisions
        .insert(result.provenance.revision_id.clone(), result);
    inputs.validate_selection(&selected)?;
    if !current_selection.is_some_and(|current| {
        current == &inputs.local || current == &inputs.incoming || current == &selected
    }) {
        return Err(invalid("authored memory merge selected input changed"));
    }
    Ok(selected)
}

fn retirement_source(actor: &ActorContext) -> Result<Option<Source>, StoreError> {
    let mut source = None;
    for link in &actor.provenance_chain {
        if link.source != memories::RETIREMENT_MARKER {
            continue;
        }
        if source.is_some() || link.relation != crate::domain::ProvenanceRelation::DerivedFrom {
            return Err(invalid("invalid retirement source tag"));
        }
        source = Some(serde_json::from_str(
            link.reference
                .as_deref()
                .ok_or_else(|| invalid("retirement source missing"))?,
        )?);
    }
    Ok(source)
}

fn retirement_actor(actor: &ActorContext, source: &Source) -> Result<ActorContext, StoreError> {
    let mut actor = actor.clone();
    actor.provenance_chain.push(crate::domain::ProvenanceLink {
        relation: crate::domain::ProvenanceRelation::DerivedFrom,
        source: memories::RETIREMENT_MARKER.into(),
        reference: Some(retirement_reference(source)?),
    });
    validate_project_memory_actor_shape(&actor)?;
    Ok(actor)
}

fn retirement_reference(source: &Source) -> Result<String, StoreError> {
    let reference = serde_json::to_string(source)?;
    if reference.len() > MAX_PROJECT_MEMORY_ATTRIBUTION_TEXT_BYTES {
        return Err(invalid(
            "memory_retirement_attribution_unrepresentable: serialized source exceeds the local provenance reference bound",
        ));
    }
    Ok(reference)
}

fn retiring_target_error(error: StoreError) -> StoreError {
    match error {
        StoreError::InvalidWork(_) => invalid(&format!("memory_retiring_target_missing: {error}")),
        StoreError::WorkReferenceAmbiguous { .. } => {
            invalid(&format!("memory_retiring_target_ambiguous: {error}"))
        }
        other => other,
    }
}

fn apply_revision(
    transaction: &rusqlite::Transaction<'_>,
    request: &ImportRequest<'_>,
    revision: &Revision,
    current: u64,
) -> Result<(), StoreError> {
    use crate::domain::{
        ProjectMemoryRetiringTarget as Target, ProjectMemoryRetiringTargetChange as Change,
        ProjectMemoryRetiringTargetInput as Input,
    };
    let project = &request.selected.project_id;
    let key = &request.selected.key;
    let history = lookup_project_memory_history_on(transaction, project, key)?;
    let retiring_target = match &revision.provenance.retiring_target {
        Some(Target::Local { work_id, .. }) => Change::Set {
            target: Input::Local {
                work_ref: work_id.0.to_string(),
            },
        },
        Some(Target::External { project, reference }) => Change::Set {
            target: Input::External {
                project: project.clone(),
                reference: reference.clone(),
            },
        },
        None if history::has_clearable_retiring_target(&history) => Change::Clear,
        None => Change::Keep,
    };
    let mut actor = request.actor.clone();
    revision.provenance.attach(&mut actor)?;
    SqliteStore::remember_project_memory_on(
        transaction,
        &RememberProjectMemoryRequest {
            project_id: project.clone(),
            session_id: request.session_id.clone(),
            key: Some(key.clone()),
            revise: current != 0,
            expected_revision: (current != 0).then_some(current),
            body: revision.body.clone(),
            retiring_target,
            actor,
            created_at: request.now,
        },
        &crate::domain::ProjectMemoryEdit::Whole,
        &DevelopmentNoopRedactor,
        crate::work_service::ensure_project_memory_full_is_admissible,
    )
    .map_err(retiring_target_error)?;
    Ok(())
}

impl SqliteStore {
    pub(crate) fn require_known_memory_retirements(
        &self,
        project: &crate::ProjectId,
        selected: &BTreeMap<String, KeyHistory>,
    ) -> Result<(), StoreError> {
        self.work_read_snapshot(|store| {
            for (key, shared) in selected {
                let history = project_memory_history_on(&store.connection, project, key)?;
                require_seen_shared_revisions(project, key, &history, shared)?;
            }
            Ok(())
        })
    }

    /// Reads the immutable local head used as the per-key import fence.
    ///
    /// # Errors
    /// Refuses an invalid canonical memory history.
    pub fn project_memory_sync_head(
        &self,
        project: &crate::ProjectId,
        key: &str,
    ) -> Result<Option<ObjectId>, StoreError> {
        Ok(project_memory_history_on(&self.connection, project, key)?
            .last()
            .map(|entry| entry.version_id.clone()))
    }
    /// Captures whole memory histories from one read transaction. A failure to
    /// disclose any local revision withholds its whole key with a visible reason.
    ///
    /// # Errors
    /// Refuses a broken store/query; individual key refusals are reported.
    pub fn export_project_memory_sync(
        &self,
        project: &crate::ProjectId,
        selected: &BTreeMap<String, KeyHistory>,
    ) -> Result<ExportOutcome, StoreError> {
        self.export_project_memory_sync_with_resolutions(project, selected, &BTreeMap::new())
    }

    pub(crate) fn export_project_memory_sync_with_resolutions(
        &self,
        project: &crate::ProjectId,
        selected: &BTreeMap<String, KeyHistory>,
        resolutions: &BTreeMap<String, memories::ImportOptions>,
    ) -> Result<ExportOutcome, StoreError> {
        if self.connection.is_autocommit() {
            let transaction = self.connection.unchecked_transaction()?;
            let result =
                self.export_project_memory_sync_with_resolutions(project, selected, resolutions)?;
            transaction.commit()?;
            return Ok(result);
        }
        let transaction = &self.connection;
        let keys = transaction.prepare("SELECT DISTINCT json_extract(canonical_json, '$.project_key') FROM objects INDEXED BY objects_project_memory_key WHERE object_kind = 'memory_version' AND json_extract(canonical_json, '$.scope.kind') = 'project' AND json_extract(canonical_json, '$.scope.project') = ?1 AND json_type(canonical_json, '$.project_key') = 'text'")?
            .query_map([&project.0], |row| row.get::<_,String>(0))?.collect::<Result<Vec<_>,_>>()?;
        let mut result = ExportOutcome::default();
        for key in keys {
            let captured =
                project_memory_history_on(transaction, project, &key).and_then(|history| {
                    let options = resolutions.get(&key);
                    if options
                        .is_some_and(|options| options.retire_unseen && options.merge.is_some())
                    {
                        return Err(invalid(
                            "--retire-unseen cannot be combined with a memory merge",
                        ));
                    }
                    let exported = match options {
                        Some(options) if options.seed.is_some() || options.mark_untagged_seed => {
                            Err(invalid("seed resolution is import-only"))
                        }
                        Some(memories::ImportOptions {
                            merge: Some(inputs),
                            ..
                        }) => export_authored_merge(
                            project,
                            &key,
                            &history,
                            inputs,
                            selected.get(&key),
                        ),
                        Some(options) if options.retire_unseen => export_key_for_comparison(
                            project,
                            &key,
                            &history,
                            selected.get(&key),
                            false,
                            true,
                        ),
                        _ => export_key(project, &key, &history, selected.get(&key)),
                    }?;
                    let retired_unseen = if options.is_some_and(|options| options.retire_unseen) {
                        selected
                            .get(&key)
                            .map(|shared| unseen_shared_revisions(project, &key, &history, shared))
                            .transpose()?
                            .unwrap_or_default()
                    } else {
                        Vec::new()
                    };
                    Ok((exported, retired_unseen))
                });
            match captured {
                Ok((history, retired_unseen)) => {
                    if !retired_unseen.is_empty() {
                        result.retired_unseen.push(memories::RetiredUnseen {
                            key: key.clone(),
                            revisions: retired_unseen,
                        });
                    }
                    result.keys.insert(key, history);
                }
                Err(error)
                    if matches!(
                        error,
                        StoreError::InvalidProjectMemory(_)
                            | StoreError::ProjectMemoryRetired(_)
                            | StoreError::ProjectMemoryRevisionConflict { .. }
                            | StoreError::ProjectMemoryBindingInvalid
                    ) =>
                {
                    result.withheld.push(WithheldKey {
                        key,
                        reason: error.to_string(),
                    });
                }
                Err(error) => return Err(error),
            }
        }
        if resolutions.keys().any(|key| {
            !result.keys.contains_key(key) && !result.withheld.iter().any(|held| &held.key == key)
        }) {
            return Err(invalid("memory resolution names an absent local key"));
        }
        Ok(result)
    }

    /// Applies one complete selected memory key under an exact local-head fence.
    /// Targets are checked before any write; dry runs roll back the same path.
    /// A retired local prefix with an unseen selected suffix returns an explicit
    /// pending retirement outcome without changing memory history.
    ///
    /// # Errors
    /// Refuses stale local heads, divergence without compared merge inputs,
    /// missing historical targets, terminal resurrection and malformed text.
    pub fn import_project_memory_sync(
        &mut self,
        request: &ImportRequest<'_>,
    ) -> Result<ImportOutcome, StoreError> {
        let (_warning, transaction) = crate::storage::begin_immediate(
            &mut self.connection,
            "project memory write admission",
        )?;
        let ControlFlow::Continue(outcome) =
            Self::import_project_memory_sync_on(&transaction, request, &BTreeMap::new())?
        else {
            return Err(invalid(
                "standalone memory import cannot defer a task target",
            ));
        };
        if request.dry_run {
            transaction.rollback()?;
        } else {
            transaction.commit()?;
        }
        Ok(outcome)
    }

    /// The same admission/writer inside a caller-owned transaction. The caller
    /// rolls back the whole key on error, and owns final commit or dry-run rollback.
    pub(crate) fn import_project_memory_sync_on(
        transaction: &rusqlite::Transaction<'_>,
        request: &ImportRequest<'_>,
        pending_targets: &BTreeMap<crate::WorkId, String>,
    ) -> Result<ControlFlow<crate::WorkId, ImportOutcome>, StoreError> {
        request.selected.validate()?;
        let selected = request.selected;
        validate_project_memory_authorization(request.session_id, request.actor)?;
        validated_project_memory_actor(request.actor, &DevelopmentNoopRedactor)?;
        let history =
            lookup_project_memory_history_on(transaction, &selected.project_id, &selected.key)?;
        if history.last().map(|e| &e.version_id) != request.expected_local_head {
            return Err(invalid("memory import local head changed"));
        }
        let mut outcome = ImportOutcome {
            key: selected.key.clone(),
            appended_revisions: 0,
            retired: false,
            retired_local_revisions: Vec::new(),
            concurrent_local_revisions: Vec::new(),
            concurrent_retirement: None,
            duplicate: false,
            dry_run: request.dry_run,
        };
        if let Head::Tombstone { source } = &selected.head {
            let actor = retirement_actor(request.actor, source)?;
            if let Some(head) = history.last() {
                let receipt = Self::forget_project_memory_on(
                    transaction,
                    &ForgetProjectMemoryRequest {
                        project_id: selected.project_id.clone(),
                        session_id: request.session_id.clone(),
                        key: selected.key.clone(),
                        actor,
                        created_at: request.now,
                    },
                    &DevelopmentNoopRedactor,
                )?;
                outcome.duplicate = receipt.duplicate;
                outcome.retired = head.assertion.status != MemoryStatus::Tombstoned;
                if outcome.retired {
                    outcome.retired_local_revisions = history
                        .iter()
                        .map(|entry| entry.version_id.clone())
                        .collect();
                    for entry in &history {
                        let authored = ImportProvenance::from_actor(&entry.version.actor)?
                            .map_or(entry.version.created_at, |tag| tag.source.remembered_at);
                        if authored > source.remembered_at {
                            outcome
                                .concurrent_local_revisions
                                .push(entry.version_id.clone());
                        }
                    }
                }
            } else {
                let before = project_memory_state_on(transaction, &selected.project_id)?;
                let ordinary = RememberProjectMemoryRequest {
                    project_id: selected.project_id.clone(),
                    session_id: request.session_id.clone(),
                    key: Some(selected.key.clone()),
                    body: "[retired project memory]".into(),
                    actor,
                    created_at: request.now,
                    revise: false,
                    expected_revision: None,
                    retiring_target: crate::domain::ProjectMemoryRetiringTargetChange::Keep,
                };
                let mut prepared =
                    prepare_project_memory(&ordinary, &selected.key, None, None, false)?;
                prepared.version.source_snapshot = Some(crate::domain::SourceSnapshot {
                    source_ref: memories::TERMINAL_SOURCE.into(),
                    fingerprint: CanonicalObject::freeze(&selected.head)?.key().to_string(),
                    observed_at: request.now,
                });
                prepared.version.classification_reason = "restored project episode".into();
                prepared.version_object = CanonicalObject::mint(&prepared.version)?;
                prepared.assertion.version = prepared.version_object.key().clone();
                prepared.assertion.status = MemoryStatus::Tombstoned;
                prepared.assertion.policy_reason = "restored project-memory tombstone".into();
                prepared.assertion_object = CanonicalObject::mint(&prepared.assertion)?;
                Self::insert_project_memory_version_object(
                    transaction,
                    &prepared.version_object,
                    &selected.project_id,
                    &selected.key,
                )?;
                Self::insert_object(
                    transaction,
                    "memory_assertion_event",
                    &prepared.assertion_object,
                )?;
                Self::apply_memory_projection(
                    transaction,
                    prepared.version_object.key(),
                    prepared.assertion_object.key(),
                    &prepared.version,
                    &prepared.assertion,
                    MemoryProjectionMode::Live,
                )?;
                state::record_project_memory_retirement_on(
                    transaction,
                    &selected.project_id,
                    before,
                )?;
                outcome.retired = true;
            }
        } else {
            if history
                .last()
                .is_some_and(|e| e.assertion.status == MemoryStatus::Tombstoned)
            {
                if request.merge.is_some() {
                    return Err(StoreError::ProjectMemoryRetired(selected.key.clone()));
                }
                let Head::Active { chain } = &selected.head else {
                    unreachable!()
                };
                let anchor = find_shared_anchor(&history, selected, chain)?;
                if let Some(SharedAnchor { local, shared }) = anchor {
                    if shared + 1 == chain.len() {
                        if local_suffix_extends_anchor(&history, local, &chain[shared])? {
                            outcome.duplicate = true;
                            return Ok(ControlFlow::Continue(outcome));
                        }
                        return Err(StoreError::ProjectMemoryRetired(selected.key.clone()));
                    }
                    if local + 1 == history.len() && shared + 1 < chain.len() {
                        outcome.concurrent_retirement = Some(memories::ConcurrentRetirement {
                            unseen_revisions: chain[shared + 1..].to_vec(),
                            remedy: memories::retirement_remedy(&selected.key),
                        });
                        return Ok(ControlFlow::Continue(outcome));
                    }
                }
                let (prefix, _) = shared_prefix(
                    &history,
                    &selected.project_id,
                    &selected.key,
                    chain,
                    &selected.revisions,
                )?;
                if prefix == chain.len() {
                    if let Some(last_shared) = chain.last()
                        && !local_suffix_extends_anchor(&history, prefix - 1, last_shared)?
                    {
                        return Err(StoreError::ProjectMemoryRetired(selected.key.clone()));
                    }
                    outcome.duplicate = true;
                    return Ok(ControlFlow::Continue(outcome));
                }
                if prefix == history.len() && prefix < chain.len() {
                    outcome.concurrent_retirement = Some(memories::ConcurrentRetirement {
                        unseen_revisions: chain[prefix..].to_vec(),
                        remedy: memories::retirement_remedy(&selected.key),
                    });
                    return Ok(ControlFlow::Continue(outcome));
                }
                return Err(StoreError::ProjectMemoryRetired(selected.key.clone()));
            }
            // Every target must still validate. Only a missing local task
            // proved present and deferred by this same import may wait.
            let waiting = validate_targets(transaction, selected, pending_targets)?;
            let Head::Active { chain } = &selected.head else {
                unreachable!()
            };
            let mut current = history.len() as u64;
            let start = import_start(transaction, request, &history, &mut current)?;
            // Compare histories before deferring. A conflicting key must
            // still refuse even when one of its targets is waiting.
            if let Some(target) = waiting {
                return Ok(ControlFlow::Break(target));
            }
            for id in &chain[start..] {
                apply_revision(transaction, request, &selected.revisions[id], current)?;
                current += 1;
                outcome.appended_revisions += 1;
            }
            outcome.appended_revisions = usize::try_from(current)
                .map_err(|_| invalid("memory history exceeds addressable range"))?
                - history.len();
            outcome.duplicate = outcome.appended_revisions == 0;
        }
        Ok(ControlFlow::Continue(outcome))
    }
}

fn validate_targets(
    transaction: &rusqlite::Transaction<'_>,
    selected: &KeyHistory,
    pending_targets: &BTreeMap<crate::WorkId, String>,
) -> Result<Option<crate::WorkId>, StoreError> {
    use crate::domain::{
        ProjectMemoryRetiringTarget as Target, ProjectMemoryRetiringTargetInput as Input,
    };
    let mut waiting = None;
    for value in selected.revisions.values() {
        let Some(target) = &value.provenance.retiring_target else {
            continue;
        };
        if let Target::Local { work_id, work_ref } = target
            && pending_targets.get(work_id) == Some(work_ref)
        {
            waiting = Some(*work_id);
            continue;
        }
        let input = match target {
            Target::Local { work_id, .. } => Input::Local {
                work_ref: work_id.0.to_string(),
            },
            Target::External { project, reference } => Input::External {
                project: project.clone(),
                reference: reference.clone(),
            },
        };
        if resolve_retiring_target_on(transaction, &selected.project_id, &input)
            .map_err(retiring_target_error)?
            != *target
        {
            return Err(invalid(
                "shared historical target UUID/ref identity mismatch",
            ));
        }
    }
    Ok(waiting)
}

fn import_start(
    transaction: &rusqlite::Transaction<'_>,
    request: &ImportRequest<'_>,
    history: &[StoredProjectMemory],
    current: &mut u64,
) -> Result<usize, StoreError> {
    let selected = request.selected;
    let Head::Active { chain } = &selected.head else {
        unreachable!()
    };
    if let Some(seed) = request.seed {
        let index = history
            .iter()
            .position(|entry| entry.version_id == seed.local_version_id)
            .ok_or_else(|| invalid("recorded seed local version is absent"))?;
        let original = &history[index];
        let tag = ImportProvenance::from_actor(&original.version.actor)?;
        if let Some(tag) = tag {
            seed.validate_anchor(
                selected,
                &original.version_id,
                &original.version.body,
                Some(&tag),
            )?;
        } else if let Some(marked) = history.get(index + 1) {
            // A repeated explicit fallback proves its immutable same-body child
            // against the original recorded seed; it does not append again.
            let tag = ImportProvenance::from_actor(&marked.version.actor)?
                .ok_or_else(|| invalid("seed local head changed without an admitted rebaseline"))?;
            if marked.version.body != original.version.body
                || marked.version.parents.as_slice() != [original.version_id.clone()]
            {
                return Err(invalid("seed fallback is not the recorded same-body child"));
            }
            seed.validate_anchor(
                selected,
                &original.version_id,
                &original.version.body,
                Some(&tag),
            )?;
        } else {
            if !request.mark_untagged_seed {
                return Err(invalid(
                    "untagged seed requires explicit operator rebaseline",
                ));
            }
            let shared = selected
                .revisions
                .get(&seed.shared_revision_id)
                .ok_or_else(|| invalid("seed anchor id absent from selected chain"))?;
            let anchor = seed.validate_anchor(
                selected,
                &original.version_id,
                &original.version.body,
                Some(&shared.provenance),
            )?;
            apply_revision(transaction, request, shared, *current)?;
            *current += 1;
            return Ok(anchor + 1);
        }
    }
    let anchor = find_shared_anchor(history, selected, chain)?;
    let Some(local_head) = history.last() else {
        return Ok(0);
    };
    let incoming_head = chain
        .last()
        .ok_or_else(|| invalid("selected active memory history is empty"))?;
    if let Some(SharedAnchor { local, shared }) = anchor {
        if local + 1 == history.len() {
            return Ok(shared + 1);
        }
        if request.merge.is_none() && shared + 1 == chain.len() {
            if local_suffix_extends_anchor(history, local, &chain[shared])? {
                return Ok(chain.len());
            }
            return Err(import_history_refusal(
                DIVERGED_IMPORT_HISTORY,
                &local_head.version_id,
                incoming_head,
            ));
        }
    }
    let (prefix, incompatible) = shared_prefix(
        history,
        &selected.project_id,
        &selected.key,
        chain,
        &selected.revisions,
    )?;
    if prefix == chain.len()
        && chain
            .last()
            .map(|last_shared| local_suffix_extends_anchor(history, prefix - 1, last_shared))
            .transpose()?
            .unwrap_or(true)
    {
        return Ok(chain.len());
    }
    if prefix == history.len() {
        return Ok(prefix);
    }
    let merge = request.merge.ok_or_else(|| {
        let reason = if incompatible {
            INCOMPATIBLE_IMPORTED_CHAIN
        } else {
            DIVERGED_IMPORT_HISTORY
        };
        import_history_refusal(reason, &local_head.version_id, incoming_head)
    })?;
    let start = merge.validate_selection(selected)?;
    let exported = export_key_for_comparison(
        &selected.project_id,
        &selected.key,
        history,
        merge.common.as_ref(),
        true,
        false,
    )?;
    if exported != merge.local {
        return Err(invalid("agent merge local compared input is stale"));
    }
    Ok(start)
}

#[cfg(test)]
mod tests;
