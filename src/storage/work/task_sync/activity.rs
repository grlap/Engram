//! Same-snapshot activity projection; no notice is restored into runtime state.

use super::{
    Connection, ORIGIN_KIND, ObjectId, StoreError, TaskDocument, TaskSyncRefusal, TaskTree,
    WorkItem, invalid,
};
use crate::task_sync::{
    SharedActor,
    activity::{ActivityMap, ActivityNotice, ActivityState, exclusion},
    notes::NoteOmissions,
};
use crate::{WorkClaim, WorkEvent, WorkTransition};

#[cfg(test)]
thread_local! {
    pub(crate) static ACTIVITY_EVENT_VISITS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

pub(super) fn capture(
    connection: &Connection,
    item: &WorkItem,
    records: &[(ObjectId, WorkEvent)],
    machine: Option<&str>,
    comparison: bool,
    omissions: &mut NoteOmissions,
) -> Result<ActivityMap, StoreError> {
    let mut activity = super::shared::retained_for_activity_capture(connection, item)?
        .map_or_else(ActivityMap::new, |task| task.activity);
    if !comparison {
        // Previously retained native episodes keep their original aliases even
        // in a planning-only export. An unwitnessed episode stays private.
        let mut published_alias_by_id = std::collections::HashMap::<ObjectId, String>::new();
        for (alias, entries) in &activity {
            for id in entries.keys() {
                published_alias_by_id
                    .entry(id.clone())
                    .or_insert_with(|| alias.clone());
            }
        }
        let local_episodes = native(item, records, "")?;
        for (id, base_notice) in local_episodes {
            let published_alias = published_alias_by_id.get(&id);
            if let Some(previous) = published_alias
                && machine.is_some_and(|requested| requested != previous)
            {
                return Err(TaskSyncRefusal::DivergentPlanning.invalid("shared_identity: a retained native episode cannot change its origin-machine alias"));
            }
            let Some(alias) = published_alias.map(String::as_str).or(machine) else {
                continue;
            };
            let mut notice = base_notice;
            alias.clone_into(&mut notice.origin_machine);
            let entries = activity.entry(alias.to_owned()).or_default();
            if let Some(retained) = entries.get(&id) {
                crate::task_sync::shared::advance(retained, &notice)
                    .map_err(super::shared::refusal)?;
            }
            entries.insert(id, notice);
        }
        for entries in activity.values_mut() {
            entries.retain(|_, notice| {
                if let Some(reason) = exclusion(notice, &item.labels) {
                    omissions.omit(reason);
                    false
                } else {
                    true
                }
            });
        }
        activity.retain(|_, entries| !entries.is_empty());
    }
    Ok(activity)
}

fn operator_acquisition(event: &WorkEvent) -> bool {
    event.actor.source_tool.as_deref() == Some(crate::domain::CLAIM_TRANSFER_SOURCE_TOOL)
        && event.actor.actor_kind == "host_operator"
}

pub(super) fn successor_action(transition: &WorkTransition) -> bool {
    matches!(
        transition,
        WorkTransition::ClaimRenewed { .. }
            | WorkTransition::Checkpointed { .. }
            | WorkTransition::EvidenceAdded { .. }
            | WorkTransition::TypedEvidenceAdded { .. }
    )
}

/// Both local publication and the foreign witness use the first worker-authored
/// action at the transferred fence to identify the start.
#[derive(Default)]
pub(super) struct PendingSuccessor(Option<WorkClaim>);

impl PendingSuccessor {
    pub(super) fn waiting_claim(&self) -> Option<&WorkClaim> {
        self.0.as_ref()
    }

    pub(super) fn observe(&mut self, event: &WorkEvent) -> Option<WorkClaim> {
        match &event.transition {
            WorkTransition::Claimed { claim, .. } => {
                self.0 = operator_acquisition(event).then(|| claim.clone());
            }
            transition
                if successor_action(transition)
                    && self.0.as_ref().is_some_and(|pending| {
                        pending.work_id == event.work_id
                            && Some(pending.run_id) == event.run_id
                            && event.actor.session_id.as_ref() == Some(&pending.holder)
                            && event.claim.as_ref().is_some_and(|claim| {
                                claim.claim_id == pending.claim_id
                                    && claim.fence == pending.fence
                                    && claim.holder == pending.holder
                            })
                    }) =>
            {
                return self.0.take();
            }
            WorkTransition::HandedOff { .. }
            | WorkTransition::Released { .. }
            | WorkTransition::Completed { .. }
            | WorkTransition::CompletionReported { .. }
            | WorkTransition::Disposed { .. }
            | WorkTransition::SupersededByImport { .. } => self.0 = None,
            _ => {}
        }
        None
    }
}

struct NativeReplay<'a> {
    item: &'a WorkItem,
    machine: &'a str,
    entries: std::collections::BTreeMap<ObjectId, ActivityNotice>,
    current: Option<(ObjectId, WorkClaim)>,
    pending: PendingSuccessor,
    history: Option<std::collections::HashMap<(ObjectId, ObjectId), ActivityNotice>>,
}

impl<'a> NativeReplay<'a> {
    fn new(item: &'a WorkItem, machine: &'a str, record_history: bool) -> Self {
        Self {
            item,
            machine,
            entries: std::collections::BTreeMap::new(),
            current: None,
            pending: PendingSuccessor::default(),
            history: record_history.then(std::collections::HashMap::new),
        }
    }

    fn step(&mut self, id: &ObjectId, event: &WorkEvent) -> Result<(), StoreError> {
        #[cfg(test)]
        ACTIVITY_EVENT_VISITS.with(|count| count.set(count.get().saturating_add(1)));
        if event.project_id != self.item.project_id || event.work_id != self.item.work_id {
            return Err(invalid("activity event belongs to another task"));
        }
        if let Some(claim) = self.pending.observe(event) {
            start(
                &mut self.entries,
                &mut self.current,
                id,
                event,
                &claim,
                self.machine,
                self.history.as_mut(),
            )?;
        }
        match &event.transition {
            WorkTransition::Claimed { claim, .. } => {
                if operator_acquisition(event) {
                    // The operator chose the successor. Only the successor's
                    // own event supplies the worker attribution for export.
                    self.current = None;
                } else {
                    start(
                        &mut self.entries,
                        &mut self.current,
                        id,
                        event,
                        claim,
                        self.machine,
                        self.history.as_mut(),
                    )?;
                }
            }
            WorkTransition::HandedOff { from, claim_id, .. } => {
                if let Some((activity_id, claim)) = self.current.as_ref()
                    && &claim.holder == from
                    && &claim.claim_id == claim_id
                    && Some(claim.run_id) == event.run_id
                {
                    close(
                        &mut self.entries,
                        activity_id,
                        id,
                        ActivityState::Released,
                        self.history.as_mut(),
                    )?;
                }
                let claim = event
                    .claim
                    .as_ref()
                    .ok_or_else(|| invalid("activity handoff lacks claim"))?;
                start(
                    &mut self.entries,
                    &mut self.current,
                    id,
                    event,
                    claim,
                    self.machine,
                    self.history.as_mut(),
                )?;
            }
            WorkTransition::Released { claim_id, .. } => {
                if let Some((activity_id, claim)) = self.current.as_ref()
                    && &claim.claim_id == claim_id
                    && Some(claim.run_id) == event.run_id
                {
                    close(
                        &mut self.entries,
                        activity_id,
                        id,
                        ActivityState::Released,
                        self.history.as_mut(),
                    )?;
                    self.current = None;
                }
            }
            WorkTransition::Completed { .. }
            | WorkTransition::CompletionReported { .. }
            | WorkTransition::Disposed { .. }
            | WorkTransition::SupersededByImport { .. } => {
                if let Some((activity_id, claim)) = self.current.as_ref()
                    && Some(claim.run_id) == event.run_id
                {
                    let state = if matches!(event.transition, WorkTransition::Completed { .. }) {
                        ActivityState::Finished
                    } else {
                        ActivityState::Abandoned
                    };
                    close(
                        &mut self.entries,
                        activity_id,
                        id,
                        state,
                        self.history.as_mut(),
                    )?;
                    self.current = None;
                }
            }
            // These transitions carry no shared activity change.
            WorkTransition::ClaimRenewed { .. }
            | WorkTransition::EvidenceAdded { .. }
            | WorkTransition::Created { .. }
            | WorkTransition::Decomposed { .. }
            | WorkTransition::Revised { .. }
            | WorkTransition::PrerequisiteAdded { .. }
            | WorkTransition::PrerequisiteRemoved { .. }
            | WorkTransition::Blocked { .. }
            | WorkTransition::Unblocked { .. }
            | WorkTransition::Checkpointed { .. }
            | WorkTransition::HandoffOffered { .. }
            | WorkTransition::HandoffExpired { .. }
            | WorkTransition::HandoffCancelled { .. }
            | WorkTransition::MemoryCaptured { .. }
            | WorkTransition::TypedEvidenceAdded { .. }
            | WorkTransition::RequiredChildWaived { .. }
            | WorkTransition::Reopened { .. }
            | WorkTransition::ReconciliationHoldAbandoned { .. } => {}
        }
        Ok(())
    }
}

pub(super) fn native(
    item: &WorkItem,
    records: &[(ObjectId, WorkEvent)],
    machine: &str,
) -> Result<std::collections::BTreeMap<ObjectId, ActivityNotice>, StoreError> {
    let mut replay = NativeReplay::new(item, machine, false);
    for (id, event) in records {
        replay.step(id, event)?;
    }
    Ok(replay.entries)
}

pub(super) type NativeActivityWithHistory = (
    std::collections::BTreeMap<ObjectId, ActivityNotice>,
    std::collections::HashMap<(ObjectId, ObjectId), ActivityNotice>,
);

pub(super) fn native_with_history(
    item: &WorkItem,
    records: &[(ObjectId, WorkEvent)],
    machine: &str,
) -> Result<NativeActivityWithHistory, StoreError> {
    let mut replay = NativeReplay::new(item, machine, true);
    for (id, event) in records {
        replay.step(id, event)?;
    }
    Ok((replay.entries, replay.history.unwrap_or_default()))
}

/// Account for already published native episodes that advanced locally.
pub(super) fn advance_known_native(
    connection: &Connection,
    task: &mut crate::task_sync::TaskDocument,
) -> Result<(), StoreError> {
    if task.activity.is_empty() {
        return Ok(());
    }
    let item = super::super::query::load_work_item(connection, task.id)?;
    let records = super::super::query::canonical_work_event_records_for_item(connection, task.id)?;
    let local_episodes = native(&item, &records, "")?;
    for (alias, entries) in &mut task.activity {
        for (id, retained) in entries.iter_mut() {
            if let Some(base) = local_episodes.get(id) {
                let mut notice = base.clone();
                notice.origin_machine.clone_from(alias);
                crate::task_sync::shared::advance(retained, &notice)
                    .map_err(super::shared::refusal)?;
                *retained = notice;
            }
        }
    }
    Ok(())
}

/// A reported completion, cancellation or supersession can abandon this
/// host's expired claim episode. Carry only that locally recorded transition
/// into the expected export; every other incoming notice must still match the
/// exported document exactly.
pub(super) fn after_reported_outcome(
    connection: &Connection,
    task: &mut crate::task_sync::TaskDocument,
) -> Result<(), StoreError> {
    if task.activity.is_empty() {
        return Ok(());
    }
    let item = super::super::query::load_work_item(connection, task.id)?;
    let records = super::super::query::canonical_work_event_records_for_item(connection, task.id)?;
    let Some(((last_id, last_event), preceding)) = records.split_last() else {
        return Err(invalid("reported activity lacks its outcome event"));
    };
    if !matches!(
        last_event.transition,
        WorkTransition::CompletionReported { .. } | WorkTransition::Disposed { .. }
    ) {
        return Err(invalid("reported activity lacks its outcome event"));
    }
    let mut replay = NativeReplay::new(&item, "", false);
    for (id, event) in preceding {
        replay.step(id, event)?;
    }
    let before = replay.entries.clone();
    replay.step(last_id, last_event)?;
    let after = replay.entries;
    let changed: Vec<(ObjectId, ActivityNotice, ActivityNotice)> = after
        .into_iter()
        .filter_map(|(id, notice)| {
            let previous = before.get(&id)?;
            (previous != &notice).then(|| (id, previous.clone(), notice))
        })
        .collect();
    if changed.is_empty() {
        return Ok(());
    }
    for (alias, entries) in &mut task.activity {
        for (id, previous_base, notice_base) in &changed {
            let mut previous = previous_base.clone();
            previous.origin_machine.clone_from(alias);
            if entries.get(id) == Some(&previous) {
                let mut notice = notice_base.clone();
                notice.origin_machine.clone_from(alias);
                entries.insert(id.clone(), notice);
            }
        }
    }
    Ok(())
}

fn start(
    entries: &mut std::collections::BTreeMap<ObjectId, ActivityNotice>,
    current: &mut Option<(ObjectId, WorkClaim)>,
    id: &ObjectId,
    event: &WorkEvent,
    claim: &WorkClaim,
    machine: &str,
    history: Option<&mut std::collections::HashMap<(ObjectId, ObjectId), ActivityNotice>>,
) -> Result<(), StoreError> {
    if claim.work_id != event.work_id || Some(claim.run_id) != event.run_id {
        return Err(invalid("activity start claim binding differs"));
    }
    let notice = started_notice(id, event, machine);
    if let Some(history) = history {
        history.insert((id.clone(), id.clone()), notice.clone());
    }
    if entries.insert(id.clone(), notice).is_some() {
        return Err(invalid("duplicate activity start event"));
    }
    // Recovery records a new start, never an inferred end to the old episode.
    *current = Some((id.clone(), claim.clone()));
    Ok(())
}

pub(super) fn started_notice(id: &ObjectId, event: &WorkEvent, machine: &str) -> ActivityNotice {
    ActivityNotice {
        activity_id: id.clone(),
        task_id: event.work_id,
        origin_machine: machine.into(),
        actor: SharedActor::from_actor(&event.actor),
        state: ActivityState::Started,
        state_revision: 1,
        event_id: id.clone(),
    }
}

fn close(
    entries: &mut std::collections::BTreeMap<ObjectId, ActivityNotice>,
    activity_id: &ObjectId,
    event_id: &ObjectId,
    state: ActivityState,
    history: Option<&mut std::collections::HashMap<(ObjectId, ObjectId), ActivityNotice>>,
) -> Result<(), StoreError> {
    let notice = entries
        .get_mut(activity_id)
        .ok_or_else(|| invalid("activity start missing"))?;
    notice.state = state;
    notice.state_revision += 1;
    notice.event_id.clone_from(event_id);
    if let Some(history) = history {
        history.insert((activity_id.clone(), event_id.clone()), notice.clone());
    }
    Ok(())
}

#[cfg(test)]
thread_local! {
    pub(crate) static KNOWN_CHANGE_WITNESS_DECODES: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

/// Compare incoming shared activity against indexed origin witnesses in O(incoming)
/// keyed lookups; original ids cannot silently move across projects/tasks or change retained bodies.
pub(super) fn refuse_known_changes(
    connection: &Connection,
    tree: &TaskTree,
) -> Result<(), StoreError> {
    let incoming = tree
        .tasks
        .iter()
        .flat_map(|task| task.activity.iter())
        .flat_map(|(machine, entries)| {
            entries
                .iter()
                .map(move |(id, notice)| ((machine, id), notice))
        })
        .collect::<std::collections::BTreeMap<_, _>>();
    if incoming.is_empty() {
        return Ok(());
    }
    let mut lookup = connection.prepare_cached(
        "SELECT member.record_id, member.project_id, member.work_id
         FROM work_task_sync_shared_identity_members AS identity
         JOIN work_task_sync_document_members AS member
           ON member.record_id = identity.record_id
          AND member.work_id = identity.work_id
         JOIN objects AS obj
           ON obj.object_id = member.record_id
         WHERE identity.family = 'activity'
           AND identity.machine = ?1
           AND identity.value = ?2
           AND obj.object_kind = ?3",
    )?;
    let mut doc_stmt = connection.prepare_cached(
        "SELECT document_json FROM work_task_sync_document_members
         WHERE record_id = ?1 AND work_id = ?2",
    )?;
    let mut cached_activity: std::collections::HashMap<(String, String), ActivityMap> =
        std::collections::HashMap::new();
    for ((machine, id), candidate) in incoming {
        let task_id_str = candidate.task_id.0.to_string();
        let witnesses = lookup
            .query_map(
                rusqlite::params![machine.as_str(), id.as_str(), ORIGIN_KIND],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                },
            )?
            .collect::<Result<Vec<_>, _>>()?;
        for (record_id, owner_project, owner_work) in witnesses {
            if owner_project != tree.project.project_id.0 || owner_work != task_id_str {
                return Err(TaskSyncRefusal::IdCollision
                    .invalid("known activity differs from its project or shared fields"));
            }
            let cache_key = (record_id, owner_work);
            if !cached_activity.contains_key(&cache_key) {
                #[cfg(test)]
                KNOWN_CHANGE_WITNESS_DECODES.with(|count| count.set(count.get().saturating_add(1)));
                let doc_bytes: Option<Vec<u8>> = doc_stmt.query_row(
                    rusqlite::params![cache_key.0.as_str(), cache_key.1.as_str()],
                    |row| row.get(0),
                )?;
                let bytes = doc_bytes.ok_or_else(|| {
                    StoreError::InvalidWorkProjection(
                        "historical witness member is missing from projection".into(),
                    )
                })?;
                let held: TaskDocument = serde_json::from_slice(&bytes)?;
                cached_activity.insert(cache_key.clone(), held.activity);
            }
            let old = cached_activity[&cache_key]
                .get(machine)
                .and_then(|entries| entries.get(id));
            if old != Some(candidate) {
                return Err(TaskSyncRefusal::DivergentPlanning
                    .invalid("known activity differs from its project or shared fields"));
            }
        }
    }
    Ok(())
}
