//! Every row here is derived from immutable local admissions and originals.

use rusqlite::OptionalExtension as _;

use super::{
    ADMISSION_KIND, Admission, Connection, MANIFEST_KIND, Manifest, ObjectId, PersistenceError,
    Result, StoreError, invalid, params, records, store_error, stored_id, witnesses,
};

/// Collects the canonical set of imported foreign object IDs directly from
/// immutable `task_sync_evidence_admission` objects, without consulting the
/// rebuildable `work_task_sync_evidence_imported` projection.
pub(in crate::storage) fn canonical_imported_object_ids_on(
    connection: &Connection,
) -> std::result::Result<std::collections::HashSet<ObjectId>, StoreError> {
    let mut statement = connection.prepare(
        "SELECT object_id, canonical_json FROM objects WHERE object_kind = ?1 ORDER BY object_id",
    )?;
    let mut imported = std::collections::HashSet::new();
    for row in statement.query_map([ADMISSION_KIND], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?))
    })? {
        let (raw_id, bytes) = row?;
        let id = ObjectId::from_stored(raw_id.clone())
            .ok_or_else(|| StoreError::InvalidStoredKey(raw_id))?;
        let admission: Admission = crate::CanonicalObject::stored(&id, bytes)?.decode()?;
        imported.extend(admission.imported_objects);
    }
    Ok(imported)
}

/// Maximum total `imported_objects` entries retained across all cached
/// `task_sync_evidence_admission` receipts in either an `OriginScope` or a
/// per-call fallback cache, and maximum pending object IDs buffered per
/// batched custody flush. Matches `MAX_PACK_RECORDS` so any single valid
/// admitted pack fits in cache while bounding peak receipt-membership memory
/// across many wide admissions.
pub(in crate::storage) const EVIDENCE_ADMISSION_CACHE_MEMBER_CAP: usize =
    crate::task_sync::evidence::limits::MAX_PACK_RECORDS;

#[cfg(test)]
thread_local! {
    pub(in crate::storage) static EVIDENCE_ADMISSION_DECODES: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
    pub(in crate::storage) static EVIDENCE_ADMISSION_CACHE_PEAK_MEMBERS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
    pub(in crate::storage) static EVIDENCE_ADMISSION_CACHE_EVICTIONS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

/// FIFO cache of decoded `task_sync_evidence_admission` imported-object sets
/// bounded by `EVIDENCE_ADMISSION_CACHE_MEMBER_CAP` retained membership entries.
#[derive(Default)]
pub(in crate::storage) struct BoundedAdmissionCache {
    entries: std::collections::HashMap<String, std::rc::Rc<std::collections::HashSet<ObjectId>>>,
    order: std::collections::VecDeque<String>,
    retained_members: usize,
}

impl BoundedAdmissionCache {
    pub(in crate::storage) fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
        self.retained_members = 0;
    }

    pub(in crate::storage) fn get(
        &self,
        admission_id: &str,
    ) -> Option<std::rc::Rc<std::collections::HashSet<ObjectId>>> {
        self.entries.get(admission_id).cloned()
    }

    pub(in crate::storage) fn insert(
        &mut self,
        admission_id: String,
        members: std::rc::Rc<std::collections::HashSet<ObjectId>>,
    ) {
        let weight = members.len().max(1);
        if weight > EVIDENCE_ADMISSION_CACHE_MEMBER_CAP || self.entries.contains_key(&admission_id)
        {
            return;
        }
        while self.retained_members.saturating_add(weight) > EVIDENCE_ADMISSION_CACHE_MEMBER_CAP {
            let Some(evict_id) = self.order.pop_front() else {
                break;
            };
            if let Some(old) = self.entries.remove(&evict_id) {
                self.retained_members = self.retained_members.saturating_sub(old.len().max(1));
                #[cfg(test)]
                EVIDENCE_ADMISSION_CACHE_EVICTIONS
                    .with(|count| count.set(count.get().saturating_add(1)));
            }
        }
        self.entries.insert(admission_id.clone(), members);
        self.order.push_back(admission_id);
        self.retained_members = self.retained_members.saturating_add(weight);
        #[cfg(test)]
        EVIDENCE_ADMISSION_CACHE_PEAK_MEMBERS
            .with(|peak| peak.set(peak.get().max(self.retained_members)));
    }
}

/// Checks one `(object_id, admission_id)` against the active `OriginScope` or
/// fallback cache without decoding from SQLite. Returns `Ok(true)` if the
/// receipt was cached and contained `object_id`, `Ok(false)` on cache miss, or
/// `Err` if the cached receipt did not contain `object_id`.
pub(in crate::storage) fn verify_imported_custody_if_cached(
    connection: &Connection,
    object_id: &ObjectId,
    admission_id: &str,
    cache: &BoundedAdmissionCache,
) -> std::result::Result<bool, StoreError> {
    let cached =
        match super::super::origin::evidence_admission_lookup_in_scope(connection, admission_id) {
            super::super::origin::ScopedAdmissionLookup::Hit(members) => Some(members),
            super::super::origin::ScopedAdmissionLookup::Miss => None,
            super::super::origin::ScopedAdmissionLookup::NoScope => cache.get(admission_id),
        };
    let Some(members) = cached else {
        return Ok(false);
    };
    if members.contains(object_id) {
        Ok(true)
    } else {
        Err(StoreError::InvalidWorkProjection(
            "imported-evidence custody projection disagrees with canonical admission receipt"
                .into(),
        ))
    }
}

/// Decodes one canonical `task_sync_evidence_admission` receipt once, verifies
/// that every requested `object_id` is listed in `imported_objects`, and
/// returns a cacheable `Rc<HashSet<ObjectId>>` only when its member count fits
/// within `EVIDENCE_ADMISSION_CACHE_MEMBER_CAP`. Above-cap receipts are
/// checked in a single linear pass over `imported_objects` against the bounded
/// requested batch without retaining the receipt set.
fn verify_batch_and_optionally_cache_admission(
    connection: &Connection,
    admission_id: &str,
    object_ids: &[ObjectId],
) -> std::result::Result<Option<std::rc::Rc<std::collections::HashSet<ObjectId>>>, StoreError> {
    #[cfg(test)]
    EVIDENCE_ADMISSION_DECODES.with(|count| count.set(count.get().saturating_add(1)));
    let parsed_admission_id = ObjectId::from_stored(admission_id.to_owned())
        .ok_or_else(|| StoreError::InvalidStoredKey(admission_id.to_owned()))?;
    let Some(bytes): Option<Vec<u8>> = connection
        .prepare_cached(
            "SELECT canonical_json FROM objects WHERE object_id = ?1 AND object_kind = ?2",
        )?
        .query_row(params![admission_id, ADMISSION_KIND], |row| row.get(0))
        .optional()?
    else {
        return Err(StoreError::InvalidWorkProjection(
            "imported-evidence custody projection disagrees with canonical admission receipt"
                .into(),
        ));
    };
    let admission: Admission =
        crate::CanonicalObject::stored(&parsed_admission_id, bytes)?.decode()?;
    if admission.imported_objects.len() > EVIDENCE_ADMISSION_CACHE_MEMBER_CAP {
        let mut remaining: std::collections::HashSet<&ObjectId> = object_ids.iter().collect();
        for member in &admission.imported_objects {
            remaining.remove(member);
            if remaining.is_empty() {
                break;
            }
        }
        return if remaining.is_empty() {
            Ok(None)
        } else {
            Err(StoreError::InvalidWorkProjection(
                "imported-evidence custody projection disagrees with canonical admission receipt"
                    .into(),
            ))
        };
    }
    let members: std::collections::HashSet<ObjectId> =
        admission.imported_objects.into_iter().collect();
    if object_ids.iter().all(|id| members.contains(id)) {
        Ok(Some(std::rc::Rc::new(members)))
    } else {
        Err(StoreError::InvalidWorkProjection(
            "imported-evidence custody projection disagrees with canonical admission receipt"
                .into(),
        ))
    }
}

/// Verifies a batch of objects referencing the same immutable canonical
/// `task_sync_evidence_admission` receipt in a single decode, reusing the
/// bounded snapshot-scoped `OriginScope` cache (or bounded per-call fallback
/// cache outside an `OriginScope`) when the receipt fits within
/// `EVIDENCE_ADMISSION_CACHE_MEMBER_CAP`.
pub(in crate::storage) fn verify_imported_custody_admission_batch(
    connection: &Connection,
    admission_id: &str,
    object_ids: &[ObjectId],
    cache: &mut BoundedAdmissionCache,
) -> std::result::Result<(), StoreError> {
    if object_ids.is_empty() {
        return Ok(());
    }
    match super::super::origin::evidence_admission_lookup_in_scope(connection, admission_id) {
        super::super::origin::ScopedAdmissionLookup::Hit(members) => {
            return if object_ids.iter().all(|id| members.contains(id)) {
                Ok(())
            } else {
                Err(StoreError::InvalidWorkProjection(
                    "imported-evidence custody projection disagrees with canonical admission receipt"
                        .into(),
                ))
            };
        }
        super::super::origin::ScopedAdmissionLookup::Miss => {
            if let Some(cacheable) =
                verify_batch_and_optionally_cache_admission(connection, admission_id, object_ids)?
            {
                super::super::origin::evidence_admission_store_in_scope(
                    connection,
                    admission_id.to_owned(),
                    cacheable,
                );
            }
            return Ok(());
        }
        super::super::origin::ScopedAdmissionLookup::NoScope => {}
    }
    if let Some(members) = cache.get(admission_id) {
        return if object_ids.iter().all(|id| members.contains(id)) {
            Ok(())
        } else {
            Err(StoreError::InvalidWorkProjection(
                "imported-evidence custody projection disagrees with canonical admission receipt"
                    .into(),
            ))
        };
    }
    if let Some(cacheable) =
        verify_batch_and_optionally_cache_admission(connection, admission_id, object_ids)?
    {
        cache.insert(admission_id.to_owned(), cacheable);
    }
    Ok(())
}

pub(in crate::storage) fn create_schema(
    connection: &Connection,
) -> std::result::Result<(), StoreError> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS work_task_sync_evidence_packs (
             pack_id TEXT PRIMARY KEY REFERENCES objects(object_id),
             project_id TEXT NOT NULL,
             admission_id TEXT NOT NULL UNIQUE REFERENCES objects(object_id),
             publishing_origin TEXT NOT NULL REFERENCES objects(object_id),
             position INTEGER NOT NULL CHECK(position>0),
             UNIQUE(project_id,position)
         ) STRICT;
         CREATE TABLE IF NOT EXISTS work_task_sync_evidence_members (
             pack_id TEXT NOT NULL REFERENCES work_task_sync_evidence_packs(pack_id),
             ordinal INTEGER NOT NULL CHECK(ordinal>=0),
             object_id TEXT NOT NULL REFERENCES objects(object_id),
             object_kind TEXT NOT NULL,
             origin_id TEXT NOT NULL REFERENCES objects(object_id),
             PRIMARY KEY(pack_id,ordinal), UNIQUE(pack_id,object_id)
         ) STRICT;
         CREATE INDEX IF NOT EXISTS work_task_sync_evidence_members_original
             ON work_task_sync_evidence_members(object_id,origin_id);
         CREATE TABLE IF NOT EXISTS work_task_sync_evidence_imported (
             object_id TEXT PRIMARY KEY REFERENCES objects(object_id),
             admission_id TEXT NOT NULL REFERENCES objects(object_id),
             lifecycle_work_id TEXT
         ) STRICT;
         CREATE INDEX IF NOT EXISTS work_task_sync_evidence_imported_lifecycle
             ON work_task_sync_evidence_imported(lifecycle_work_id, admission_id, object_id)
             WHERE lifecycle_work_id IS NOT NULL;
         CREATE TABLE IF NOT EXISTS work_task_sync_evidence_origins (
             origin_id TEXT PRIMARY KEY REFERENCES objects(object_id),
             project_id TEXT NOT NULL,
             predecessor_id TEXT REFERENCES objects(object_id)
         ) STRICT;",
    )?;
    witnesses::create_schema(connection)?;
    super::verification::create_schema(connection)?;
    super::acceptance::create_schema(connection)?;
    Ok(())
}

pub(super) fn append_on(
    connection: &Connection,
    id: &ObjectId,
    admission: &Admission,
    manifest: &Manifest,
) -> Result<()> {
    if admission.position <= 0 || admission.project_id != manifest.project_id {
        return Err(invalid("invalid evidence admission position or scope"));
    }
    connection.execute(
        "INSERT INTO work_task_sync_evidence_packs(pack_id,project_id,admission_id,publishing_origin,position)
         VALUES (?1,?2,?3,?4,?5)",
        params![admission.pack_id.as_str(), admission.project_id.0, id.as_str(), manifest.publishing_origin.as_str(), admission.position],
    )?;
    for (ordinal, member) in manifest.members.iter().enumerate() {
        let ordinal = i64::try_from(ordinal)
            .map_err(|_| invalid("evidence member ordinal exceeds SQLite range"))?;
        connection.execute(
            "INSERT INTO work_task_sync_evidence_members(pack_id,ordinal,object_id,object_kind,origin_id) VALUES (?1,?2,?3,?4,?5)",
            params![admission.pack_id.as_str(), ordinal, member.object_id.as_str(), member.object_kind.as_str(), member.origin.as_str()],
        )?;
    }
    let mut seen = std::collections::BTreeSet::new();
    for original in &admission.imported_objects {
        if !seen.insert(original)
            || !manifest
                .members
                .iter()
                .any(|member| &member.object_id == original)
        {
            return Err(invalid(
                "evidence admission contains a duplicate or unrelated original",
            ));
        }
        connection.execute(
            "INSERT INTO work_task_sync_evidence_imported(object_id, admission_id, lifecycle_work_id)
             VALUES (
                 ?1,
                 ?2,
                 (
                     SELECT CASE
                         WHEN object_kind = 'work_event'
                          AND json_extract(canonical_json, '$.transition.kind')
                              IN ('completed', 'completion_reported', 'reopened')
                         THEN json_extract(canonical_json, '$.work_id')
                         ELSE NULL
                     END
                     FROM objects
                     WHERE object_id = ?1
                 )
             )",
            params![original.as_str(), id.as_str()],
        )?;
    }
    Ok(())
}

fn admissions(
    connection: &Connection,
    inventory: Option<&crate::storage::doctor::DoctorObjectInventory>,
) -> Result<Vec<(ObjectId, Admission)>> {
    if let Some(inventory) = inventory {
        use crate::storage::doctor::json_wire;

        let ids = inventory.ids_by_kind(ADMISSION_KIND);
        let mut result: Vec<(ObjectId, Admission)> = Vec::with_capacity(ids.len());
        let mut faithful = true;
        if !ids.is_empty() {
            let mut lookup =
                connection.prepare("SELECT canonical_json FROM objects WHERE object_id=?1")?;
            for id in ids {
                let bytes: Vec<u8> = lookup.query_row([id.as_str()], |row| row.get(0))?;
                if !json_wire::depth_within_sqlite_limit(&bytes)
                    || json_wire::has_ambiguous_json_escape_or_nul(&bytes)
                {
                    faithful = false;
                    break;
                }
                let (Ok(obj_id), Ok(admission)) = (
                    stored_id(id.clone()),
                    serde_json::from_slice::<Admission>(&bytes),
                ) else {
                    faithful = false;
                    break;
                };
                if !json_wire::raw_decoded_string_equals(
                    &bytes,
                    &["project_id"],
                    &admission.project_id.0,
                ) || !json_wire::raw_i64_equals(&bytes, &["position"], admission.position)
                {
                    faithful = false;
                    break;
                }
                result.push((obj_id, admission));
            }
        }
        if faithful {
            result.sort_by(|(_, a), (_, b)| {
                a.project_id
                    .0
                    .cmp(&b.project_id.0)
                    .then_with(|| a.position.cmp(&b.position))
            });
            let has_tied_keys = result.windows(2).any(|pair| {
                pair[0].1.project_id.0 == pair[1].1.project_id.0
                    && pair[0].1.position == pair[1].1.position
            });
            if !has_tied_keys {
                return Ok(result);
            }
        }
    }
    let mut statement = connection.prepare("SELECT object_id,canonical_json FROM objects WHERE object_kind=?1 ORDER BY json_extract(canonical_json,'$.project_id'),json_extract(canonical_json,'$.position')")?;
    let mut result = Vec::new();
    for row in statement.query_map([ADMISSION_KIND], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?))
    })? {
        let (id, bytes) = row?;
        result.push((stored_id(id)?, serde_json::from_slice(&bytes)?));
    }
    Ok(result)
}

pub(in crate::storage) fn rebuild(connection: &Connection) -> std::result::Result<(), StoreError> {
    rebuild_on(connection).map_err(store_error)
}

fn rebuild_on(connection: &Connection) -> Result<()> {
    super::acceptance::rebuild(connection)?;
    super::verification::rebuild_on(connection)?;
    witnesses::clear(connection)?;
    connection.execute_batch(
        "DELETE FROM work_task_sync_evidence_members;
        DELETE FROM work_task_sync_evidence_imported;
        DELETE FROM work_task_sync_evidence_origins;
        DELETE FROM work_task_sync_evidence_packs;",
    )?;
    let mut positions = std::collections::BTreeMap::new();
    let admissions = admissions(connection, None)?;
    for (id, admission) in &admissions {
        let next = positions
            .entry(admission.project_id.0.clone())
            .or_insert(0_i64);
        *next += 1;
        if admission.position != *next {
            return Err(invalid("evidence admission history contains a gap"));
        }
        let pack =
            super::load_retained_pack_on(connection, &admission.project_id, &admission.pack_id)?;
        append_on(connection, id, admission, &Manifest::from_pack(&pack))?;
    }
    // Membership is complete across every retained pack before any dependency
    // check. No transport ordering is an origin or feed ordering guarantee.
    for (_, admission) in &admissions {
        let pack =
            super::load_retained_pack_on(connection, &admission.project_id, &admission.pack_id)?;
        records::validate_origins(connection, &pack)?;
        records::validate_profile(connection, &pack)?;
    }
    for (_, admission) in &admissions {
        let pack =
            super::load_retained_pack_on(connection, &admission.project_id, &admission.pack_id)?;
        records::index_origins(connection, &pack)?;
    }
    witnesses::rebuild_on(connection)?;
    super::consumption::rebuild(connection)?;
    Ok(())
}

/// Exhaustive verification belongs to doctor, never a hot delta or replay.
pub(in crate::storage) fn verify(
    connection: &Connection,
    inventory: Option<&crate::storage::doctor::DoctorObjectInventory>,
    checked: &mut usize,
    findings: &mut Vec<String>,
) -> std::result::Result<(), StoreError> {
    if let Err(error) = verify_on(connection, inventory, checked) {
        match error {
            PersistenceError::Storage(StoreError::Sqlite(rusqlite::Error::QueryReturnedNoRows)) => {
                findings.push("task_sync_evidence:required projection row is missing".into());
            }
            PersistenceError::Storage(StoreError::Sqlite(error)) => return Err(error.into()),
            error => findings.push(format!("task_sync_evidence:{}", store_error(error))),
        }
    }
    Ok(())
}

fn native_imported_ids_on(
    connection: &Connection,
    inventory: Option<&crate::storage::doctor::DoctorObjectInventory>,
) -> Result<std::collections::HashSet<String>> {
    let fallback_imported;
    let imported = if let Some(inventory) = inventory {
        &inventory.imported_evidence_ids
    } else {
        let mut stmt =
            connection.prepare("SELECT object_id FROM work_task_sync_evidence_imported")?;
        let mut rows = stmt.query([])?;
        let mut set = std::collections::HashSet::new();
        while let Some(row) = rows.next()? {
            if let rusqlite::types::ValueRef::Text(bytes) = row.get_ref(0)?
                && let Ok(text) = std::str::from_utf8(bytes)
            {
                set.insert(text.to_owned());
            }
        }
        fallback_imported = set;
        &fallback_imported
    };
    let mut native_imported = std::collections::HashSet::new();
    if imported.is_empty() {
        return Ok(native_imported);
    }
    let mut statement = connection.prepare("SELECT object_id FROM work_feed_entries")?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        if let rusqlite::types::ValueRef::Text(bytes) = row.get_ref(0)?
            && let Ok(text) = std::str::from_utf8(bytes)
            && imported.contains(text)
        {
            native_imported.insert(text.to_owned());
        }
    }
    Ok(native_imported)
}

fn verify_on(
    connection: &Connection,
    inventory: Option<&crate::storage::doctor::DoctorObjectInventory>,
    checked: &mut usize,
) -> Result<()> {
    let (mut packs, mut members, mut imported) = (0_i64, 0_i64, 0_i64);
    let mut positions = std::collections::BTreeMap::new();
    let mut native_imported: Option<std::collections::HashSet<String>> = None;
    for (id, admission) in admissions(connection, inventory)? {
        *checked += 1;
        let next = positions
            .entry(admission.project_id.0.clone())
            .or_insert(0_i64);
        *next += 1;
        if admission.position != *next {
            return Err(invalid("evidence admission history contains a gap"));
        }
        let pack =
            super::load_retained_pack_on(connection, &admission.project_id, &admission.pack_id)?;
        let actual: (String,String,String,i64) = connection.query_row(
            "SELECT project_id,admission_id,publishing_origin,position FROM work_task_sync_evidence_packs WHERE pack_id=?1",
            [admission.pack_id.as_str()], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?)))?;
        if actual
            != (
                admission.project_id.0.clone(),
                id.to_string(),
                pack.publishing_origin().to_string(),
                admission.position,
            )
        {
            return Err(invalid("evidence pack projection differs"));
        }
        for (ordinal, member) in pack.records().iter().enumerate() {
            let ordinal = i64::try_from(ordinal)
                .map_err(|_| invalid("evidence member ordinal exceeds SQLite range"))?;
            let actual: (String,String,String) = connection.query_row(
                "SELECT object_id,object_kind,origin_id FROM work_task_sync_evidence_members WHERE pack_id=?1 AND ordinal=?2",
                params![pack.pack_id().as_str(),ordinal], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?)))?;
            if actual
                != (
                    member.object_id().to_string(),
                    member.kind().as_str().to_string(),
                    member.origin().to_string(),
                )
            {
                return Err(invalid("evidence membership projection differs"));
            }
            members += 1;
        }
        let pack_member_ids: std::collections::HashSet<&ObjectId> = pack
            .records()
            .iter()
            .map(crate::task_sync::evidence::RecordEnvelope::object_id)
            .collect();
        let mut seen = std::collections::BTreeSet::new();
        for original in &admission.imported_objects {
            if !seen.insert(original) || !pack_member_ids.contains(original) {
                return Err(invalid("invalid imported original partition"));
            }
            let (owner, actual_lifecycle_work_id, expected_lifecycle_work_id): (
                String,
                Option<String>,
                Option<String>,
            ) = connection.query_row(
                "SELECT imported.admission_id,
                        imported.lifecycle_work_id,
                        CASE
                            WHEN obj.object_kind = 'work_event'
                             AND json_extract(obj.canonical_json, '$.transition.kind')
                                 IN ('completed', 'completion_reported', 'reopened')
                            THEN json_extract(obj.canonical_json, '$.work_id')
                            ELSE NULL
                        END
                 FROM work_task_sync_evidence_imported AS imported
                 JOIN objects AS obj ON obj.object_id = imported.object_id
                 WHERE imported.object_id = ?1",
                [original.as_str()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )?;
            if owner != id.as_str() || actual_lifecycle_work_id != expected_lifecycle_work_id {
                return Err(invalid("imported original partition differs"));
            }
            let native_set = match &native_imported {
                Some(set) => set,
                None => native_imported.insert(native_imported_ids_on(connection, inventory)?),
            };
            if native_set.contains(original.as_str()) {
                return Err(invalid("foreign original appears in a native feed"));
            }
            imported += 1;
        }
        records::validate_origins(connection, &pack)?;
        records::validate_profile(connection, &pack)?;
        witnesses::verify_pack(connection, &pack)?;
        packs += 1;
    }
    for (table, expected) in [
        ("work_task_sync_evidence_packs", packs),
        ("work_task_sync_evidence_members", members),
        ("work_task_sync_evidence_imported", imported),
    ] {
        let count: i64 =
            connection.query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                row.get(0)
            })?;
        if count != expected {
            return Err(invalid(
                "evidence projection contains missing or extra rows",
            ));
        }
    }
    let manifests: i64 = if let Some(inventory) = inventory {
        i64::try_from(inventory.evidence_manifest_count)
            .map_err(|_| invalid("evidence manifest count exceeds SQLite range"))?
    } else {
        connection.query_row(
            "SELECT count(*) FROM objects WHERE object_kind=?1",
            [MANIFEST_KIND],
            |row| row.get(0),
        )?
    };
    if manifests != packs {
        return Err(invalid("evidence manifest lacks a local admission"));
    }
    let origin_difference: bool = connection.query_row("SELECT EXISTS(SELECT 1 FROM work_task_sync_evidence_origins origin LEFT JOIN objects original ON original.object_id=origin.origin_id WHERE original.object_kind IS NOT 'task_sync_producing_origin' OR origin.project_id IS NOT json_extract(original.canonical_json,'$.project_id') OR origin.predecessor_id IS NOT json_extract(original.canonical_json,'$.predecessor_origin_id') OR NOT EXISTS(SELECT 1 FROM work_task_sync_evidence_members member WHERE member.object_id=origin.origin_id AND member.object_kind='task_sync_producing_origin')) OR EXISTS(SELECT 1 FROM work_task_sync_evidence_members member WHERE member.object_kind='task_sync_producing_origin' AND NOT EXISTS(SELECT 1 FROM work_task_sync_evidence_origins origin WHERE origin.origin_id=member.object_id))",[],|row| row.get(0))?;
    if origin_difference {
        return Err(invalid("foreign origin projection differs"));
    }
    witnesses::verify_counts(connection)?;
    super::verification::verify_on(connection, inventory)?;
    super::acceptance::verify(connection, inventory)?;
    super::consumption::verify(connection, inventory)?;
    Ok(())
}
