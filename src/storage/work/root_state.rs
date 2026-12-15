//! Incremental canonical root state and its exact current projection.
//!
//! Heads are real objects. Full-state checksums bind every projected member,
//! including absence; they are never passed to the object resolver as addresses.
use std::collections::{BTreeMap, HashMap, HashSet};

use rusqlite::{Connection, OptionalExtension, Transaction, params};

use crate::domain::{
    RootExecutionDelta, RootExecutionHeader, RootExecutionMember, RootExecutionRef,
};
use crate::{CanonicalObject, ObjectId, RootExecution, RootExecutionId, SqliteStore, StoreError};

use super::feeds::load_typed_work_object;
use crate::domain::{
    CompletionWaiver, RequiredChildWaiver, RootContribution, SessionId, WorkId, WorkRunId,
};
use std::cmp::Ordering;

pub(in crate::storage) const KIND: &str = "work_root_delta";

#[cfg(test)]
mod tests;

#[cfg(test)]
#[derive(Clone, Copy, Debug, Default, serde::Serialize)]
pub(super) struct Cost {
    pub(super) member_hashes: usize,
    member_bytes: usize,
    pub(super) checksums: usize,
    checksum_bytes: usize,
    assemblies: usize,
    resolves: usize,
    pub(super) head_loads: usize,
    pub(super) projected_read_calls: usize,
    materialized_rows: usize,
    materialized_bytes: usize,
    typed_member_decodes: usize,
    pub(super) generic_member_decodes: usize,
}

#[cfg(test)]
thread_local! {
    static COST: std::cell::RefCell<Cost> = const { std::cell::RefCell::new(Cost {
        member_hashes: 0, member_bytes: 0, checksums: 0, checksum_bytes: 0,
        assemblies: 0, resolves: 0, head_loads: 0,
        projected_read_calls: 0, materialized_rows: 0, materialized_bytes: 0,
        typed_member_decodes: 0, generic_member_decodes: 0,
    }) };
}

#[cfg(test)]
pub(super) fn reset_cost() {
    COST.with_borrow_mut(|cost| *cost = Cost::default());
}

#[cfg(test)]
pub(super) fn cost_snapshot() -> Cost {
    COST.with_borrow(|cost| *cost)
}

fn invalid(message: &str) -> StoreError {
    StoreError::InvalidWorkProjection(format!("root state: {message}"))
}

fn header(value: &RootExecution) -> RootExecutionHeader {
    RootExecutionHeader {
        schema_version: value.schema_version,
        root_execution_id: value.root_execution_id,
        project_id: value.project_id.clone(),
        root_id: value.root_id,
        generation: value.generation,
        state: value.state,
        revision: value.revision,
        created_at: value.created_at,
        updated_at: value.updated_at,
    }
}

fn empty(value: &RootExecutionHeader) -> RootExecution {
    RootExecution {
        schema_version: value.schema_version,
        root_execution_id: value.root_execution_id,
        project_id: value.project_id.clone(),
        root_id: value.root_id,
        generation: value.generation,
        state: value.state,
        revision: value.revision,
        created_at: value.created_at,
        updated_at: value.updated_at,
        run_ids: Vec::new(),
        required_child_seals: Vec::new(),
        required_child_waivers: Vec::new(),
        expected_contributors: Vec::new(),
        contributions: Vec::new(),
        waivers: Vec::new(),
    }
}

fn member_hash(value: &RootExecutionMember) -> Result<ObjectId, StoreError> {
    let object = CanonicalObject::freeze(value)?;
    #[cfg(test)]
    COST.with_borrow_mut(|cost| {
        cost.member_hashes += 1;
        cost.member_bytes += object.bytes().len();
    });
    Ok(object.key().clone())
}

pub(in crate::storage::work) fn has_root_contributor_on(
    connection: &Connection,
    root_execution_id: RootExecutionId,
    participant: &SessionId,
) -> Result<bool, StoreError> {
    let hash = member_hash(&RootExecutionMember::Contributor(participant.clone()))?;
    let present: Option<i64> = connection
        .query_row(
            "SELECT 1 FROM work_root_members
             WHERE root_execution_id = ?1 AND member_hash = ?2",
            params![root_execution_id.0.to_string(), hash.as_str()],
            |row| row.get(0),
        )
        .optional()?;
    Ok(present.is_some())
}

fn checksum(value: &RootExecution) -> Result<ObjectId, StoreError> {
    let object = CanonicalObject::freeze(value)?;
    #[cfg(test)]
    COST.with_borrow_mut(|cost| {
        cost.checksums += 1;
        cost.checksum_bytes += object.bytes().len();
    });
    Ok(object.key().clone())
}

fn members(value: &RootExecution) -> Result<BTreeMap<ObjectId, RootExecutionMember>, StoreError> {
    let values = value
        .run_ids
        .iter()
        .copied()
        .map(RootExecutionMember::Run)
        .chain(
            value
                .required_child_seals
                .iter()
                .cloned()
                .map(RootExecutionMember::ChildSeal),
        )
        .chain(
            value
                .required_child_waivers
                .iter()
                .cloned()
                .map(RootExecutionMember::ChildWaiver),
        )
        .chain(
            value
                .expected_contributors
                .iter()
                .cloned()
                .map(RootExecutionMember::Contributor),
        )
        .chain(
            value
                .contributions
                .iter()
                .cloned()
                .map(RootExecutionMember::Contribution),
        )
        .chain(
            value
                .waivers
                .iter()
                .cloned()
                .map(RootExecutionMember::Waiver),
        );
    let mut result = BTreeMap::new();
    for member in values {
        if result.insert(member_hash(&member)?, member).is_some() {
            return Err(invalid("duplicate member"));
        }
    }
    Ok(result)
}

pub(super) fn compare_runs(a: &WorkRunId, b: &WorkRunId) -> Ordering {
    a.0.cmp(&b.0)
}
pub(super) fn compare_seals(a: &ObjectId, b: &ObjectId) -> Ordering {
    a.cmp(b)
}
pub(super) fn compare_child_waivers(a: &RequiredChildWaiver, b: &RequiredChildWaiver) -> Ordering {
    a.work_id.0.cmp(&b.work_id.0)
}
pub(super) fn compare_contributors(a: &SessionId, b: &SessionId) -> Ordering {
    a.0.cmp(&b.0)
}
pub(super) fn compare_contributions(a: &RootContribution, b: &RootContribution) -> Ordering {
    a.participant
        .0
        .cmp(&b.participant.0)
        .then_with(|| a.object.cmp(&b.object))
}
pub(super) fn compare_waivers(a: &CompletionWaiver, b: &CompletionWaiver) -> Ordering {
    a.participant.0.cmp(&b.participant.0)
}

fn require_order(value: &RootExecution) -> Result<(), StoreError> {
    let checks = [
        (
            "run_ids",
            value
                .run_ids
                .is_sorted_by(|a, b| compare_runs(a, b).is_le()),
        ),
        (
            "required_child_seals",
            value
                .required_child_seals
                .is_sorted_by(|a, b| compare_seals(a, b).is_le()),
        ),
        (
            "required_child_waivers",
            value
                .required_child_waivers
                .is_sorted_by(|a, b| compare_child_waivers(a, b).is_le()),
        ),
        (
            "expected_contributors",
            value
                .expected_contributors
                .is_sorted_by(|a, b| compare_contributors(a, b).is_le()),
        ),
        (
            "contributions",
            value
                .contributions
                .is_sorted_by(|a, b| compare_contributions(a, b).is_le()),
        ),
        (
            "waivers",
            value
                .waivers
                .is_sorted_by(|a, b| compare_waivers(a, b).is_le()),
        ),
    ];
    for (collection, ordered) in checks {
        if !ordered {
            return Err(invalid(&format!(
                "noncanonical collection order: {collection}"
            )));
        }
    }
    if value
        .required_child_waivers
        .windows(2)
        .any(|pair| pair[0].work_id == pair[1].work_id)
        || value
            .waivers
            .windows(2)
            .any(|pair| pair[0].participant == pair[1].participant)
    {
        return Err(invalid("conflicting member identities"));
    }
    Ok(())
}

fn assemble(
    metadata: &RootExecutionHeader,
    values: &BTreeMap<ObjectId, RootExecutionMember>,
) -> Result<RootExecution, StoreError> {
    #[cfg(test)]
    COST.with_borrow_mut(|cost| cost.assemblies += 1);
    let mut result = empty(metadata);
    for member in values.values() {
        match member {
            RootExecutionMember::Run(value) => result.run_ids.push(*value),
            RootExecutionMember::ChildSeal(value) => {
                result.required_child_seals.push(value.clone());
            }
            RootExecutionMember::ChildWaiver(value) => {
                result.required_child_waivers.push(value.clone());
            }
            RootExecutionMember::Contributor(value) => {
                result.expected_contributors.push(value.clone());
            }
            RootExecutionMember::Contribution(value) => result.contributions.push(value.clone()),
            RootExecutionMember::Waiver(value) => result.waivers.push(value.clone()),
        }
    }
    result.run_ids.sort_by(compare_runs);
    result.required_child_seals.sort_by(compare_seals);
    result.required_child_waivers.sort_by(compare_child_waivers);
    result.expected_contributors.sort_by(compare_contributors);
    result.contributions.sort_by(compare_contributions);
    result.waivers.sort_by(compare_waivers);
    require_order(&result)?;
    Ok(result)
}

fn reference(value: &RootExecutionHeader, hash: ObjectId) -> RootExecutionRef {
    RootExecutionRef {
        root_execution_id: value.root_execution_id,
        project_id: value.project_id.clone(),
        root_id: value.root_id,
        generation: value.generation,
        head: hash,
    }
}

fn load_head(
    connection: &Connection,
    value: &RootExecutionRef,
) -> Result<RootExecutionDelta, StoreError> {
    #[cfg(test)]
    COST.with_borrow_mut(|cost| cost.head_loads += 1);
    let json: serde_json::Value = load_typed_work_object(connection, &value.head, KIND)?;
    decode_head(value, &json)
}

fn decode_head(
    value: &RootExecutionRef,
    json: &serde_json::Value,
) -> Result<RootExecutionDelta, StoreError> {
    let head: RootExecutionDelta = serde_json::from_value(json.clone())?;
    if &serde_json::to_value(&head)? != json {
        return Err(invalid("unexpected canonical head fields"));
    }
    if head.header.schema_version != crate::domain::SCHEMA_VERSION
        || head.header.root_execution_id != value.root_execution_id
        || head.header.project_id != value.project_id
        || head.header.root_id != value.root_id
        || head.header.generation != value.generation
        || head.header.generation < 1
        || head.header.revision < 1
    {
        return Err(invalid("head identity or generation mismatch"));
    }
    Ok(head)
}

fn load_head_typed(
    connection: &Connection,
    value: &RootExecutionRef,
) -> Result<RootExecutionDelta, StoreError> {
    #[cfg(test)]
    COST.with_borrow_mut(|cost| cost.head_loads += 1);
    let head: RootExecutionDelta = load_typed_work_object(connection, &value.head, KIND)?;
    if head.header.schema_version != crate::domain::SCHEMA_VERSION
        || head.header.root_execution_id != value.root_execution_id
        || head.header.project_id != value.project_id
        || head.header.root_id != value.root_id
        || head.header.generation != value.generation
        || head.header.generation < 1
        || head.header.revision < 1
    {
        return Err(invalid("head identity or generation mismatch"));
    }
    Ok(head)
}

/// Reads the current root projection directly without double JSON decodes,
/// canonical head re-loads, or per-read member/state SHA-256 re-hashing.
/// Exhaustive delta-chain and full-state checksum checks live in `doctor`.
pub(super) fn projected(
    connection: &Connection,
    id: RootExecutionId,
) -> Result<(RootExecution, RootExecutionRef), StoreError> {
    let (value, address, _) = projected_operational(connection, id)?;
    Ok((value, address))
}

struct LoadedRoot {
    value: RootExecution,
    address: RootExecutionRef,
    head: RootExecutionDelta,
    members: BTreeMap<ObjectId, RootExecutionMember>,
}

/// A validated, persisted head borrowed from its writer connection.
/// Event append checks the same connection and event state, then queries the
/// stored head again to reject a stale proof. Connection pointer equality does
/// not establish transaction identity. Fields are private; this is not a cache.
pub(super) struct WrittenRoot<'a> {
    connection: &'a Connection,
    value: RootExecution,
    address: RootExecutionRef,
}

impl WrittenRoot<'_> {
    pub(super) fn value(&self) -> &RootExecution {
        &self.value
    }

    pub(super) fn event_ref(
        &self,
        connection: &Connection,
        value: Option<&RootExecution>,
    ) -> Result<RootExecutionRef, StoreError> {
        if !std::ptr::eq(self.connection, connection) || value != Some(&self.value) {
            return Err(invalid(
                "written head belongs to another transaction or event state",
            ));
        }
        let current: Option<String> = connection
            .query_row(
                "SELECT head_id FROM work_root_executions WHERE root_execution_id = ?1",
                [self.address.root_execution_id.0.to_string()],
                |row| row.get(0),
            )
            .optional()?;
        if current.as_deref() != Some(self.address.head.as_str()) {
            return Err(invalid("written head is no longer current"));
        }
        Ok(self.address.clone())
    }
}

fn projected_operational(
    connection: &Connection,
    id: RootExecutionId,
) -> Result<
    (
        RootExecution,
        RootExecutionRef,
        BTreeMap<ObjectId, RootExecutionMember>,
    ),
    StoreError,
> {
    #[cfg(test)]
    COST.with_borrow_mut(|cost| cost.projected_read_calls += 1);
    let (bytes, stored_hash): (Vec<u8>, String) = connection
        .query_row(
            "SELECT header_json, head_id
             FROM work_root_executions WHERE root_execution_id = ?1",
            [id.0.to_string()],
            |row| {
                super::search_budget::record_row(connection, row)?;
                Ok((row.get(0)?, row.get(1)?))
            },
        )
        .optional()?
        .ok_or_else(|| invalid("current projection is missing"))?;
    let metadata: RootExecutionHeader = serde_json::from_slice(&bytes)?;
    if metadata.root_execution_id != id || metadata.schema_version != crate::domain::SCHEMA_VERSION
    {
        return Err(invalid("header differs from projection identity"));
    }
    let hash = ObjectId::from_stored(stored_hash.clone())
        .ok_or(StoreError::InvalidStoredKey(stored_hash))?;
    let address = reference(&metadata, hash);
    let mut statement = connection.prepare(
        "SELECT member_hash, member_json FROM work_root_members WHERE root_execution_id = ?1 ORDER BY member_hash",
    )?;
    let mut values = BTreeMap::new();
    for row in statement.query_map([id.0.to_string()], |row| {
        super::search_budget::record_row(connection, row)?;
        Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?))
    })? {
        let (stored_hash, bytes) = row?;
        #[cfg(test)]
        COST.with_borrow_mut(|cost| {
            cost.materialized_rows += 1;
            cost.materialized_bytes += bytes.len();
        });
        let value: RootExecutionMember = serde_json::from_slice(&bytes)?;
        #[cfg(test)]
        COST.with_borrow_mut(|cost| cost.typed_member_decodes += 1);
        let key = ObjectId::from_stored(stored_hash.clone())
            .ok_or(StoreError::InvalidStoredKey(stored_hash))?;
        if values.insert(key, value).is_some() {
            return Err(invalid("duplicate member key"));
        }
    }
    let result = assemble(&metadata, &values)?;
    Ok((result, address, values))
}

fn projected_for_write(
    connection: &Connection,
    id: RootExecutionId,
) -> Result<LoadedRoot, StoreError> {
    let (value, address, members) = projected_operational(connection, id)?;
    let head = load_head_typed(connection, &address)?;
    Ok(LoadedRoot {
        value,
        address,
        head,
        members,
    })
}

fn projected_with_head(
    connection: &Connection,
    id: RootExecutionId,
) -> Result<LoadedRoot, StoreError> {
    #[cfg(test)]
    COST.with_borrow_mut(|cost| cost.projected_read_calls += 1);
    let (bytes, stored_hash, scalars): (Vec<u8>, String, bool) = connection
        .query_row(
            "SELECT header_json, head_id,
             root_execution_id = json_extract(header_json, '$.root_execution_id') AND
             project_id = json_extract(header_json, '$.project_id') AND
             root_id = json_extract(header_json, '$.root_id') AND
             generation = json_extract(header_json, '$.generation') AND
             state = json_extract(header_json, '$.state') AND
             revision = json_extract(header_json, '$.revision')
         FROM work_root_executions WHERE root_execution_id = ?1",
            [id.0.to_string()],
            |row| {
                super::search_budget::record_row(connection, row)?;
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            },
        )
        .optional()?
        .ok_or_else(|| invalid("current projection is missing"))?;
    let metadata: RootExecutionHeader = serde_json::from_slice(&bytes)?;
    if serde_json::to_value(&metadata)? != serde_json::from_slice::<serde_json::Value>(&bytes)? {
        return Err(invalid("unexpected header fields"));
    }
    let hash = ObjectId::from_stored(stored_hash.clone())
        .ok_or(StoreError::InvalidStoredKey(stored_hash))?;
    let address = reference(&metadata, hash);
    let head = load_head(connection, &address)?;
    if !scalars || metadata.root_execution_id != id || head.header != metadata {
        return Err(invalid("header differs from canonical head"));
    }
    let mut statement = connection.prepare(
        "SELECT member_hash, member_json FROM work_root_members WHERE root_execution_id = ?1 ORDER BY member_hash",
    )?;
    let mut values = BTreeMap::new();
    for row in statement.query_map([id.0.to_string()], |row| {
        super::search_budget::record_row(connection, row)?;
        Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?))
    })? {
        let (stored_hash, bytes) = row?;
        #[cfg(test)]
        COST.with_borrow_mut(|cost| {
            cost.materialized_rows += 1;
            cost.materialized_bytes += bytes.len();
        });
        let value: RootExecutionMember = serde_json::from_slice(&bytes)?;
        #[cfg(test)]
        COST.with_borrow_mut(|cost| cost.typed_member_decodes += 1);
        let generic = serde_json::from_slice::<serde_json::Value>(&bytes)?;
        #[cfg(test)]
        COST.with_borrow_mut(|cost| cost.generic_member_decodes += 1);
        if serde_json::to_value(&value)? != generic {
            return Err(invalid("unexpected member fields"));
        }
        let hash = member_hash(&value)?;
        if hash.as_str() != stored_hash || values.insert(hash, value).is_some() {
            return Err(invalid("member key mismatch"));
        }
    }
    let result = assemble(&metadata, &values)?;
    if checksum(&result)? != head.state_checksum {
        return Err(invalid("current members differ from full-state checksum"));
    }
    Ok(LoadedRoot {
        value: result,
        address,
        head,
        members: values,
    })
}

pub(super) fn current_ref(
    connection: &Connection,
    value: &RootExecution,
) -> Result<RootExecutionRef, StoreError> {
    let (head_id, project_id, root_id, generation, revision): (String, String, String, i64, i64) =
        connection
            .query_row(
                "SELECT head_id, project_id, root_id, generation, revision
                 FROM work_root_executions WHERE root_execution_id = ?1",
                [value.root_execution_id.0.to_string()],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .optional()?
            .ok_or_else(|| invalid("current projection is missing"))?;
    if project_id != value.project_id.0
        || root_id != value.root_id.0.to_string()
        || generation != value.generation
        || revision != value.revision
    {
        return Err(invalid("event state differs from persisted head"));
    }
    let head =
        ObjectId::from_stored(head_id.clone()).ok_or(StoreError::InvalidStoredKey(head_id))?;
    Ok(RootExecutionRef {
        root_execution_id: value.root_execution_id,
        project_id: value.project_id.clone(),
        root_id: value.root_id,
        generation: value.generation,
        head,
    })
}

pub(super) fn require_latest_generation(
    connection: &Connection,
    root_id: WorkId,
    generation: i64,
) -> Result<(), StoreError> {
    let has_newer: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM work_root_executions WHERE root_id = ?1 AND generation > ?2)",
        rusqlite::params![root_id.0.to_string(), generation],
        |row| row.get(0),
    )?;
    if has_newer {
        return Err(invalid(
            "root execution is superseded by a newer generation",
        ));
    }
    Ok(())
}

/// Live completion proves only the requested waiver facts, not historical
/// full-state checksums. Start at a fully verified current projection, undo
/// each canonical delta to the empty origin, and require each cited addition
/// on that exact path with no subsequent removal (even followed by re-add).
/// Doctor and export replay each generation through [`Audit`].
///
/// One head load per delta, one current-state checksum, and member hashing
/// proportional to current members, requested facts, and actual delta payloads.
/// No collection of historical full states or per-witness chain replay.
pub(super) fn verify_waiver_witnesses(
    connection: &Connection,
    execution: &RootExecution,
    witnesses: &[(RootExecutionRef, RequiredChildWaiver)],
) -> Result<(), StoreError> {
    if witnesses.is_empty() {
        return Ok(());
    }
    let LoadedRoot {
        value,
        mut address,
        mut head,
        mut members,
    } = projected_with_head(connection, execution.root_execution_id)?;
    if value != *execution {
        return Err(invalid("waiver proof differs from current root state"));
    }
    super::query::verify_root_execution_reference_on(connection, &address)?;
    let mut pending = HashMap::<_, Vec<_>>::new();
    let mut pending_members = HashSet::new();
    for (target, waiver) in witnesses {
        if reference(&head.header, target.head.clone()) != *target {
            return Err(invalid(
                "waiver witness belongs to another root or generation",
            ));
        }
        let member = RootExecutionMember::ChildWaiver(waiver.clone());
        let hash = member_hash(&member)?;
        if members.get(&hash) != Some(&member) || !pending_members.insert(hash.clone()) {
            return Err(invalid(
                "waiver witness is absent or duplicated in current state",
            ));
        }
        pending
            .entry(target.head.clone())
            .or_default()
            .push((hash, member));
    }
    loop {
        let mut added = HashMap::new();
        // Reverse the forward application order: undo additions, then removals.
        for member in &head.added {
            let hash = member_hash(member)?;
            if members.remove(&hash).as_ref() != Some(member)
                || added.insert(hash, member).is_some()
            {
                return Err(invalid(
                    "waiver chain adds an absent or duplicate result member",
                ));
            }
        }
        for member in &head.removed {
            let hash = member_hash(member)?;
            if pending_members.contains(&hash) {
                return Err(invalid("waiver witness was removed on the current chain"));
            }
            if members.insert(hash, member.clone()).is_some() {
                return Err(invalid(
                    "waiver chain removes a member still present in the result",
                ));
            }
        }
        if let Some(requests) = pending.remove(&address.head) {
            for (hash, member) in requests {
                if added.get(&hash).copied() != Some(&member) {
                    return Err(invalid("waiver witness head does not add the exact fact"));
                }
                pending_members.remove(&hash);
            }
        }
        let Some(predecessor) = head.predecessor.clone() else {
            if head.sequence != 0
                || head.previous_revision.is_some()
                || !head.added.is_empty()
                || !head.removed.is_empty()
                || !members.is_empty()
            {
                return Err(invalid("waiver chain does not end at an empty origin"));
            }
            break;
        };
        address.head = predecessor;
        let prior = load_head(connection, &address)?;
        if prior.sequence.checked_add(1) != Some(head.sequence)
            || head.previous_revision != Some(prior.header.revision)
            || head.header.revision < prior.header.revision
            || head.header.created_at != prior.header.created_at
        {
            return Err(invalid(
                "waiver chain sequence, revision or origin discontinuity",
            ));
        }
        head = prior;
    }
    if !pending.is_empty() {
        return Err(invalid(
            "waiver witness is not an ancestor of the current head",
        ));
    }
    Ok(())
}

/// Which heads of a generation a replay compares with their stored full-state
/// checksum.
#[derive(Clone, Copy, Eq, PartialEq)]
enum Checksums {
    EveryHead,
    FinalHead,
}

enum ReplayFailure {
    Store(StoreError),
    Checksum { head: ObjectId, sequence: u64 },
}

impl From<StoreError> for ReplayFailure {
    fn from(error: StoreError) -> Self {
        Self::Store(error)
    }
}

struct WaiverSpan {
    waiver: RequiredChildWaiver,
    added: u64,
    removed: Option<u64>,
}

/// One generation replayed from its empty origin to the addressed head: the
/// state at that head, the sequence of every head on the chain, and when each
/// required-child waiver was a member. It holds no intermediate state.
pub(super) struct History {
    address: RootExecutionRef,
    state: RootExecution,
    sequences: HashMap<ObjectId, u64>,
    child_waivers: HashMap<WorkId, Vec<WaiverSpan>>,
}

impl History {
    /// `None` when the address names another root or generation, or a head
    /// that is not on this chain.
    fn sequence(&self, address: &RootExecutionRef) -> Option<u64> {
        let mut same_generation = self.address.clone();
        same_generation.head = address.head.clone();
        if same_generation != *address {
            return None;
        }
        self.sequences.get(&address.head).copied()
    }

    /// The waiver of `child` that was a member of the state at `address`.
    pub(super) fn child_waiver_at(
        &self,
        address: &RootExecutionRef,
        child: WorkId,
    ) -> Option<&RequiredChildWaiver> {
        let sequence = self.sequence(address)?;
        self.child_waivers.get(&child)?.iter().find_map(|span| {
            (span.added <= sequence && span.removed.is_none_or(|removed| sequence < removed))
                .then_some(&span.waiver)
        })
    }
}

/// Replay only the addressed generation, never a project-feed prefix or a newer
/// generation. Every predecessor is a real object, every delta has to continue
/// the one before it, remove only present members, add only absent ones, and
/// leave no two members with the same waiver identity. Work is linear in the
/// generation's deltas and their members, plus one full-state checksum for
/// each head that `checksums` selects.
fn replay(
    connection: &Connection,
    address: &RootExecutionRef,
    checksums: Checksums,
) -> Result<History, ReplayFailure> {
    replay_with(address, checksums, |address| load_head(connection, address))
}

fn replay_with(
    address: &RootExecutionRef,
    checksums: Checksums,
    mut load: impl FnMut(&RootExecutionRef) -> Result<RootExecutionDelta, StoreError>,
) -> Result<History, ReplayFailure> {
    // The backward walk keeps each decoded delta, so that a delta is loaded
    // once. Memory is therefore linear in the generation's delta payloads
    // until the forward walk has applied them, not in the current state only.
    let mut chain = Vec::new();
    let mut cursor = address.clone();
    let mut expected_sequence = None;
    loop {
        let head = load(&cursor)?;
        if expected_sequence.is_some_and(|expected| expected != head.sequence) {
            return Err(invalid("noncontiguous delta sequence").into());
        }
        let hash = cursor.head.clone();
        match head.predecessor.clone() {
            Some(predecessor) => {
                expected_sequence = Some(
                    head.sequence
                        .checked_sub(1)
                        .ok_or_else(|| invalid("origin has a predecessor"))?,
                );
                cursor.head = predecessor;
                chain.push((hash, head));
            }
            None if head.sequence == 0 => {
                chain.push((hash, head));
                break;
            }
            None => return Err(invalid("missing generation origin").into()),
        }
    }
    let final_sequence = chain.first().map(|(_, head)| head.sequence);
    let mut values = BTreeMap::new();
    let mut sequences = HashMap::with_capacity(chain.len());
    let mut child_waivers = HashMap::<WorkId, Vec<WaiverSpan>>::new();
    let mut waived_participants = HashSet::new();
    let mut previous: Option<RootExecutionHeader> = None;
    let mut result = None;
    for (hash, head) in chain.into_iter().rev() {
        if let Some(prior) = &previous {
            if head.previous_revision != Some(prior.revision)
                || head.header.revision < prior.revision
                || head.header.created_at != prior.created_at
            {
                return Err(invalid("delta revision or origin discontinuity").into());
            }
        } else if head.previous_revision.is_some()
            || !head.added.is_empty()
            || !head.removed.is_empty()
        {
            return Err(invalid("origin is not empty").into());
        }
        for member in &head.removed {
            if values.remove(&member_hash(member)?).as_ref() != Some(member) {
                return Err(invalid("delta removes an absent member").into());
            }
            match member {
                RootExecutionMember::ChildWaiver(waiver) => {
                    let open = child_waivers
                        .get_mut(&waiver.work_id)
                        .and_then(|spans| spans.last_mut())
                        .filter(|span| span.removed.is_none() && span.waiver == *waiver)
                        .ok_or_else(|| invalid("delta removes an absent member"))?;
                    open.removed = Some(head.sequence);
                }
                RootExecutionMember::Waiver(waiver) => {
                    waived_participants.remove(&waiver.participant);
                }
                _ => {}
            }
        }
        for member in &head.added {
            if values
                .insert(member_hash(member)?, member.clone())
                .is_some()
            {
                return Err(invalid("delta adds an existing member").into());
            }
            let unique = match member {
                RootExecutionMember::ChildWaiver(waiver) => {
                    let spans = child_waivers.entry(waiver.work_id).or_default();
                    let unique = spans.last().is_none_or(|span| span.removed.is_some());
                    spans.push(WaiverSpan {
                        waiver: waiver.clone(),
                        added: head.sequence,
                        removed: None,
                    });
                    unique
                }
                RootExecutionMember::Waiver(waiver) => {
                    waived_participants.insert(waiver.participant.clone())
                }
                _ => true,
            };
            if !unique {
                return Err(invalid("conflicting member identities").into());
            }
        }
        sequences.insert(hash.clone(), head.sequence);
        if checksums == Checksums::EveryHead || Some(head.sequence) == final_sequence {
            let state = assemble(&head.header, &values)?;
            if checksum(&state)? != head.state_checksum {
                return Err(ReplayFailure::Checksum {
                    head: hash,
                    sequence: head.sequence,
                });
            }
            result = Some(state);
        }
        previous = Some(head.header);
    }
    Ok(History {
        address: address.clone(),
        state: result.ok_or_else(|| invalid("empty history"))?,
        sequences,
        child_waivers,
    })
}

/// The strict historical read: the state at the addressed head, with the
/// full-state checksum of every head up to it compared. Hashing the whole
/// state at each step is quadratic when history and membership grow together,
/// so the full audit uses [`Audit`] instead and keeps this replay for naming
/// the first head that disagrees.
pub(super) fn resolve(
    connection: &Connection,
    address: &RootExecutionRef,
) -> Result<RootExecution, StoreError> {
    #[cfg(test)]
    COST.with_borrow_mut(|cost| cost.resolves += 1);
    match replay(connection, address, Checksums::EveryHead) {
        Ok(history) => Ok(history.state),
        Err(ReplayFailure::Store(error)) => Err(error),
        Err(ReplayFailure::Checksum { .. }) => Err(invalid("replayed state checksum mismatch")),
    }
}

/// The same root replay over qualified retained bytes, without native indexes.
pub(crate) fn resolve_retained(
    address: &RootExecutionRef,
    mut load: impl FnMut(&ObjectId) -> Result<serde_json::Value, StoreError>,
) -> Result<RootExecution, StoreError> {
    match replay_with(address, Checksums::EveryHead, |address| {
        decode_head(address, &load(&address.head)?)
    }) {
        Ok(history) => Ok(history.state),
        Err(ReplayFailure::Store(error)) => Err(error),
        Err(ReplayFailure::Checksum { .. }) => Err(invalid("replayed state checksum mismatch")),
    }
}

enum Audited {
    Valid(Box<History>),
    Invalid {
        first_checksum_mismatch: Option<(ObjectId, u64)>,
    },
}

/// The generations one full audit has replayed, each at most once for the
/// address it was asked about. It keeps every replayed generation's sequence
/// index, waiver spans and final state until the audit ends. A replay compares the full-state checksum of the
/// addressed head only: the state there is the result of every delta before
/// it, so a delta that changes that result is caught there. A stored checksum
/// of an earlier head that disagrees with its own state is not detected while
/// the addressed head agrees. When the addressed head disagrees, a second,
/// strict replay names the first head whose checksum does.
#[derive(Default)]
pub(super) struct Audit {
    // By head, then by the whole address: the same head asked about under
    // another root identity or generation is another question.
    generations: HashMap<ObjectId, Vec<(RootExecutionRef, Audited)>>,
}

impl Audit {
    fn audited(&mut self, connection: &Connection, address: &RootExecutionRef) -> &Audited {
        let asked = self.generations.entry(address.head.clone()).or_default();
        let known = asked.iter().position(|(known, _)| known == address);
        let index = known.unwrap_or_else(|| {
            asked.push((address.clone(), Self::replay(connection, address)));
            asked.len() - 1
        });
        &asked[index].1
    }

    fn replay(connection: &Connection, address: &RootExecutionRef) -> Audited {
        match replay(connection, address, Checksums::FinalHead) {
            Ok(history) => Audited::Valid(Box::new(history)),
            Err(ReplayFailure::Store(_)) => Audited::Invalid {
                first_checksum_mismatch: None,
            },
            Err(ReplayFailure::Checksum { .. }) => {
                #[cfg(test)]
                COST.with_borrow_mut(|cost| cost.resolves += 1);
                let strict = replay(connection, address, Checksums::EveryHead);
                Audited::Invalid {
                    first_checksum_mismatch: match strict {
                        Err(ReplayFailure::Checksum { head, sequence }) => Some((head, sequence)),
                        _ => None,
                    },
                }
            }
        }
    }

    pub(super) fn history(
        &mut self,
        connection: &Connection,
        address: &RootExecutionRef,
    ) -> Option<&History> {
        match self.audited(connection, address) {
            Audited::Valid(history) => Some(history),
            Audited::Invalid { .. } => None,
        }
    }

    fn first_checksum_mismatch(
        &mut self,
        connection: &Connection,
        address: &RootExecutionRef,
    ) -> Option<(ObjectId, u64)> {
        match self.audited(connection, address) {
            Audited::Invalid {
                first_checksum_mismatch,
            } => first_checksum_mismatch.clone(),
            Audited::Valid(_) => None,
        }
    }
}

pub(super) fn initialize(
    transaction: &Transaction<'_>,
    value: &RootExecution,
) -> Result<(), StoreError> {
    let metadata = header(value);
    let origin = RootExecutionDelta {
        state_checksum: checksum(&empty(&metadata))?,
        header: metadata.clone(),
        sequence: 0,
        predecessor: None,
        previous_revision: None,
        removed: Vec::new(),
        added: Vec::new(),
    };
    let object = CanonicalObject::mint(&origin)?;
    SqliteStore::insert_object(transaction, KIND, &object)?;
    transaction.execute(
        "INSERT INTO work_root_executions (
             root_execution_id, project_id, root_id, generation, state, revision,
             created_at_ms, updated_at_ms, header_json, head_id
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![
            value.root_execution_id.0.to_string(),
            value.project_id.0,
            value.root_id.0.to_string(),
            value.generation,
            super::planning::encode_state(value.state)?,
            value.revision,
            value.created_at.timestamp_millis(),
            value.updated_at.timestamp_millis(),
            serde_json::to_vec(&metadata)?,
            object.key().as_str()
        ],
    )?;
    persist(transaction, value)
}

pub(super) fn persist(
    transaction: &Transaction<'_>,
    value: &RootExecution,
) -> Result<(), StoreError> {
    let prior = projected_for_write(transaction, value.root_execution_id)?;
    persist_loaded(transaction, value, prior).map(|_| ())
}

/// The completion head must directly extend the exact state named by its
/// seal. Reuse the persistence read; do not add another full-state checksum.
pub(super) fn persist_completion(
    transaction: &Transaction<'_>,
    value: &RootExecution,
    pre_seal: &RootExecutionRef,
) -> Result<(), StoreError> {
    let prior = projected_for_write(transaction, value.root_execution_id)?;
    if prior.address != *pre_seal || prior.value.revision.checked_add(1) != Some(value.revision) {
        return Err(invalid(
            "completion does not extend its exact pre-seal state",
        ));
    }
    persist_loaded(transaction, value, prior).map(|_| ())
}

/// Check the canonical pair without replaying historical full states on a
/// live child-seal read.
pub(super) fn verify_completion_predecessor(
    connection: &Connection,
    pre_seal: &RootExecutionRef,
    completed: &RootExecutionRef,
) -> Result<(), StoreError> {
    let before = load_head(connection, pre_seal)?;
    let after = load_head(connection, completed)?;
    verify_completion_heads(pre_seal, completed, &before, &after)
}

pub(crate) fn verify_retained_completion_predecessor(
    pre_seal: &RootExecutionRef,
    completed: &RootExecutionRef,
    before: &serde_json::Value,
    after: &serde_json::Value,
) -> Result<(), StoreError> {
    verify_completion_heads(
        pre_seal,
        completed,
        &decode_head(pre_seal, before)?,
        &decode_head(completed, after)?,
    )
}

fn verify_completion_heads(
    pre_seal: &RootExecutionRef,
    completed: &RootExecutionRef,
    before: &RootExecutionDelta,
    after: &RootExecutionDelta,
) -> Result<(), StoreError> {
    let mut same_generation = pre_seal.clone();
    same_generation.head = completed.head.clone();
    if same_generation != *completed
        || after.predecessor.as_ref() != Some(&pre_seal.head)
        || before.sequence.checked_add(1) != Some(after.sequence)
        || after.previous_revision != Some(before.header.revision)
        || before.header.revision.checked_add(1) != Some(after.header.revision)
        || before.header.created_at != after.header.created_at
    {
        return Err(invalid(
            "completion does not bind its exact pre-seal predecessor",
        ));
    }
    Ok(())
}

/// Read and validate once, change only the in-memory value, then persist in
/// this same writer transaction. The returned proof is borrowed from that
/// transaction and event append refuses it if the stored head has advanced.
pub(super) fn update<'a>(
    transaction: &'a Transaction<'_>,
    id: RootExecutionId,
    change: impl FnOnce(&mut RootExecution),
) -> Result<WrittenRoot<'a>, StoreError> {
    try_update(transaction, id, |root| {
        change(root);
        Ok(())
    })
}

pub(super) fn try_update<'a>(
    transaction: &'a Transaction<'_>,
    id: RootExecutionId,
    change: impl FnOnce(&mut RootExecution) -> Result<(), StoreError>,
) -> Result<WrittenRoot<'a>, StoreError> {
    let prior = projected_for_write(transaction, id)?;
    let mut value = prior.value.clone();
    change(&mut value)?;
    let address = persist_loaded(transaction, &value, prior)?;
    Ok(WrittenRoot {
        connection: transaction,
        value,
        address,
    })
}

fn persist_loaded(
    transaction: &Transaction<'_>,
    value: &RootExecution,
    LoadedRoot {
        value: prior,
        address,
        head: prior_head,
        members: old,
    }: LoadedRoot,
) -> Result<RootExecutionRef, StoreError> {
    if prior == *value {
        return Ok(address);
    }
    let metadata = header(value);
    if reference(&metadata, address.head.clone()) != address
        || metadata.schema_version != prior.schema_version
    {
        return Err(invalid("root identity, schema or generation changed"));
    }
    if metadata.created_at != prior.created_at {
        return Err(invalid("root origin created_at changed"));
    }
    if metadata.revision < prior.revision {
        return Err(invalid("root revision moved backwards"));
    }
    require_order(value)?;
    let new = members(value)?;
    let removed = old
        .iter()
        .filter(|(hash, _)| !new.contains_key(*hash))
        .map(|(hash, member)| (hash.clone(), member.clone()))
        .collect::<Vec<_>>();
    let added = new
        .iter()
        .filter(|(hash, _)| !old.contains_key(*hash))
        .map(|(hash, member)| (hash.clone(), member.clone()))
        .collect::<Vec<_>>();
    let head = RootExecutionDelta {
        header: metadata.clone(),
        sequence: prior_head
            .sequence
            .checked_add(1)
            .ok_or_else(|| invalid("state sequence overflow"))?,
        predecessor: Some(address.head),
        previous_revision: Some(prior.revision),
        removed: removed.iter().map(|(_, member)| member.clone()).collect(),
        added: added.iter().map(|(_, member)| member.clone()).collect(),
        state_checksum: checksum(value)?,
    };
    let object = CanonicalObject::mint(&head)?;
    SqliteStore::insert_object(transaction, KIND, &object)?;
    for (hash, _) in &removed {
        let changed = transaction.execute(
            "DELETE FROM work_root_members WHERE root_execution_id = ?1 AND member_hash = ?2",
            params![value.root_execution_id.0.to_string(), hash.as_str()],
        )?;
        if changed != 1 {
            return Err(invalid("member removal lost its row"));
        }
    }
    for (hash, member) in &added {
        transaction.execute("INSERT INTO work_root_members (root_execution_id, member_hash, member_json) VALUES (?1, ?2, ?3)",
            params![value.root_execution_id.0.to_string(), hash.as_str(), serde_json::to_vec(member)?])?;
    }
    let changed = transaction.execute(
        "UPDATE work_root_executions SET state = ?2, revision = ?3, updated_at_ms = ?4, header_json = ?5, head_id = ?6 WHERE root_execution_id = ?1",
        params![value.root_execution_id.0.to_string(), super::planning::encode_state(value.state)?, value.revision,
            value.updated_at.timestamp_millis(), serde_json::to_vec(&metadata)?, object.key().as_str()],
    )?;
    if changed != 1 {
        return Err(invalid("head update lost its row"));
    }
    Ok(reference(&metadata, object.key().clone()))
}

/// The full audit uses canonical history, never the projection as its
/// expected state. A missing or extra generation is also an integrity failure.
pub(super) fn verify_projections(
    connection: &Connection,
    audit: &mut Audit,
    expected: &std::collections::HashMap<String, RootExecutionRef>,
    event_heads: &[RootExecutionRef],
    checked: &mut usize,
    failures: &mut Vec<String>,
) -> Result<(), StoreError> {
    // Canonical history is replayed for every generation the events name,
    // whether or not its projection row exists.
    let mut reachable = std::collections::HashSet::new();
    let mut generations = expected.values().collect::<Vec<_>>();
    generations.sort_by_key(|address| address.root_execution_id.0);
    for address in generations {
        if let Some(history) = audit.history(connection, address) {
            reachable.extend(history.sequences.keys().cloned());
        }
        if let Some((head, sequence)) = audit.first_checksum_mismatch(connection, address) {
            failures.push(format!(
                "work_root_delta:{head}:first_checksum_mismatch:{sequence}"
            ));
        }
    }
    let mut unseen = expected.clone();
    let mut statement = connection
        .prepare("SELECT root_execution_id FROM work_root_executions ORDER BY root_execution_id")?;
    for row in statement.query_map([], |row| row.get::<_, String>(0))? {
        let id = row?;
        *checked += 1;
        let valid = unseen.remove(&id).is_some_and(|address| {
            audit.history(connection, &address).is_some_and(|history| {
                projected_with_head(connection, address.root_execution_id)
                    .is_ok_and(|loaded| loaded.address == address && history.state == loaded.value)
            })
        });
        if !valid {
            failures.push(format!("work_root_execution:{id}"));
        }
    }
    for id in unseen.keys() {
        failures.push(format!("work_root_execution:{id}:missing_projection"));
    }
    let mut statement = connection.prepare(
        "SELECT member.root_execution_id, member.member_hash FROM work_root_members member
         LEFT JOIN work_root_executions root ON root.root_execution_id = member.root_execution_id
         WHERE root.root_execution_id IS NULL",
    )?;
    for row in statement.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })? {
        let (id, hash) = row?;
        *checked += 1;
        failures.push(format!("work_root_member:{id}:{hash}:missing_generation"));
    }
    // Every historical event must address this generation's verified chain,
    // not merely carry a plausible root id. Project-feed order may reuse a
    // head, but cannot move backwards through root-state sequence numbers.
    let mut sequences = std::collections::HashMap::new();
    for address in event_heads {
        *checked += 1;
        let valid = reachable.contains(&address.head)
            && expected
                .get(&address.root_execution_id.0.to_string())
                .and_then(|last| audit.history(connection, last))
                .and_then(|history| history.sequence(address))
                .is_some_and(|sequence| {
                    let prior = sequences.insert(address.root_execution_id, sequence);
                    prior.is_none_or(|prior| prior <= sequence)
                });
        if !valid {
            failures.push(format!(
                "work_root_event_head:{}:invalid_history",
                address.head
            ));
        }
    }
    let mut statement = connection
        .prepare("SELECT object_id FROM objects WHERE object_kind = 'work_root_delta' AND NOT EXISTS(SELECT 1 FROM work_task_sync_evidence_imported foreign_record WHERE foreign_record.object_id=objects.object_id)")?;
    for row in statement.query_map([], |row| row.get::<_, String>(0))? {
        let stored = row?;
        *checked += 1;
        if !ObjectId::from_stored(stored.clone()).is_some_and(|hash| reachable.contains(&hash)) {
            failures.push(format!("work_root_delta:{stored}:unbound_history"));
        }
    }
    Ok(())
}
