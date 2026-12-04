//! Match legacy Written fingerprints against committed regular task files.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    time::Duration,
};

use anyhow::{Context, Result, ensure};

use super::{Entry, Reader, nul_records, parse_entries, verified::document};
use crate::{
    ObjectId, ProjectId, WorkId,
    task_sync::{TaskDocument, TaskSyncRefusal, ledger},
};

type Documents = BTreeMap<WorkId, Option<TaskDocument>>;

pub(crate) struct LegacyWrites {
    pub(crate) published: Documents,
    pub(crate) from: Documents,
    pub(crate) incoming: Documents,
    pub(crate) resolved_parent: Documents,
    /// Raw deduplicated blobs observed in the compared history for unpublished
    /// tasks in `files`, retained only when the caller checks local unadmitted
    /// notes against historical commits.
    pub(crate) historical: BTreeMap<WorkId, Vec<Vec<u8>>>,
}

/// Read only selected versions. The base and tip are listed as metadata, and
/// one raw history stream supplies intermediate modes and object IDs, comparing
/// merges against every parent. Deduplicated bodies share one bounded reader.
///
/// When `resolved` is present, its `(parent, tasks)` names the resolved
/// commit's sole parent and the tasks covered by explicit resolutions: those
/// tasks compare history through `parent` so the resolved commit itself never
/// retroactively publishes an earlier write.
#[allow(
    clippy::too_many_arguments,
    reason = "exact legacy Written recovery inputs including optional resolution parent and note history collection"
)]
pub(crate) fn read_legacy_writes(
    repository: &Path,
    project: &ProjectId,
    from: &str,
    incoming: &str,
    files: &BTreeMap<WorkId, Option<String>>,
    selected: &BTreeSet<WorkId>,
    resolved: Option<(&str, &BTreeSet<WorkId>)>,
    collect_historical: bool,
    deadline: Duration,
) -> Result<LegacyWrites> {
    let reader = Reader::bounded(repository, project, deadline)?;
    let from_tree = reader.commit_tree(from, "written base")?;
    ledger::oid(incoming)?;
    if let Some((parent, _)) = resolved {
        ledger::oid(parent)?;
    }
    let paths = selected
        .iter()
        .map(|id| (format!(".engram/tasks/{}.json", id.0), *id))
        .collect::<BTreeMap<_, _>>();
    let base = selected_entries(&reader, &from_tree, &paths)?;
    let tip = selected_entries(&reader, incoming, &paths)?;
    let resolved_parent_entries = match resolved {
        Some((parent, ids)) => {
            let resolved_paths = ids
                .iter()
                .map(|id| (format!(".engram/tasks/{}.json", id.0), *id))
                .collect::<BTreeMap<_, _>>();
            selected_entries(&reader, parent, &resolved_paths)?
        }
        None => BTreeMap::new(),
    };

    let is_resolved = |id: &WorkId| resolved.is_some_and(|(_, tasks)| tasks.contains(id));
    let mut absent = files
        .iter()
        .filter(|(id, expected)| {
            expected.is_none()
                && (!base.contains_key(id) || (!is_resolved(id) && !tip.contains_key(id)))
        })
        .map(|(id, _)| *id)
        .collect::<BTreeSet<_>>();
    let mut wanted = BTreeMap::<(WorkId, String), &str>::new();
    let mut in_compared_history = BTreeSet::<(WorkId, String)>::new();
    for (path, id) in &paths {
        if let Some(entry) = base.get(id).filter(|entry| ordinary(entry)) {
            wanted.insert((*id, entry.oid.clone()), path);
            in_compared_history.insert((*id, entry.oid.clone()));
        }
        if let Some(entry) = tip.get(id).filter(|entry| ordinary(entry)) {
            wanted.insert((*id, entry.oid.clone()), path);
            if !is_resolved(id) {
                in_compared_history.insert((*id, entry.oid.clone()));
            }
        }
        if let Some(entry) = resolved_parent_entries
            .get(id)
            .filter(|entry| ordinary(entry))
        {
            wanted.insert((*id, entry.oid.clone()), path);
        }
    }
    let history_end = resolved.map_or(incoming, |(parent, _)| parent);
    let range = format!("{from}..{history_end}");
    let raw = reader.listing(&[
        "log",
        "--diff-merges=separate",
        "--full-history",
        "--format=",
        "--raw",
        "-r",
        "-z",
        "--no-abbrev",
        "--no-renames",
        "--no-ext-diff",
        "--no-textconv",
        "--no-show-signature",
        "--end-of-options",
        &range,
        "--",
        ".engram/tasks",
    ])?;
    for (path, state) in history(&raw)? {
        let Some(id) = paths.get(path) else { continue };
        match (files.get(id), state) {
            (Some(None), HistoryState::Absent) => {
                absent.insert(*id);
            }
            (Some(expected), HistoryState::Ordinary(oid))
                if expected.is_some() || collect_historical =>
            {
                wanted.insert((*id, oid.to_owned()), path);
                in_compared_history.insert((*id, oid.to_owned()));
            }
            _ => {}
        }
    }

    let requests = wanted
        .iter()
        .map(|((_, oid), path)| (oid.as_str(), *path))
        .collect::<Vec<_>>();
    let bodies = reader.blobs(&requests).context(
        "reading legacy Written task history; if recovery exceeds the read bound, preserve the data branch and import with `--rebuild --basis OWN_EXPORT/project.json`",
    )?;
    let mut published = absent
        .into_iter()
        .map(|id| (id, None))
        .collect::<Documents>();
    let mut from_docs = selected.iter().map(|id| (*id, None)).collect::<Documents>();
    let mut incoming_docs = from_docs.clone();
    let mut resolved_parent_docs = resolved
        .map(|(_, ids)| ids.iter().map(|id| (*id, None)).collect::<Documents>())
        .unwrap_or_default();
    let mut historical = BTreeMap::<WorkId, Vec<Vec<u8>>>::new();
    for (((id, oid), _), bytes) in wanted.into_iter().zip(bodies) {
        let at_base = base
            .get(&id)
            .is_some_and(|entry| ordinary(entry) && entry.oid == oid);
        let at_tip = tip
            .get(&id)
            .is_some_and(|entry| ordinary(entry) && entry.oid == oid);
        let at_resolved_parent = resolved_parent_entries
            .get(&id)
            .is_some_and(|entry| ordinary(entry) && entry.oid == oid);
        let in_history = in_compared_history.contains(&(id, oid));
        let matches = in_history
            && !published.contains_key(&id)
            && files
                .get(&id)
                .and_then(Option::as_deref)
                .is_some_and(|expected| {
                    ObjectId::from_canonical_bytes(&bytes).as_str() == expected
                });
        if at_base || at_tip || at_resolved_parent || matches {
            let task = document(&bytes, id)?;
            if at_base {
                from_docs.insert(id, Some(task.clone()));
            }
            if at_tip {
                incoming_docs.insert(id, Some(task.clone()));
            }
            if at_resolved_parent {
                resolved_parent_docs.insert(id, Some(task.clone()));
            }
            if matches {
                published.insert(id, Some(task));
            }
        }
        if collect_historical && in_history && !matches && files.contains_key(&id) {
            historical.entry(id).or_default().push(bytes);
        }
    }
    for id in published.keys() {
        historical.remove(id);
    }
    ensure!(
        tip.values().all(ordinary)
            && base.values().all(ordinary)
            && resolved_parent_entries.values().all(ordinary),
        TaskSyncRefusal::DestinationNotFile
            .invalid("legacy Written task paths require ordinary committed blobs")
    );
    Ok(LegacyWrites {
        published,
        from: from_docs,
        incoming: incoming_docs,
        resolved_parent: resolved_parent_docs,
        historical,
    })
}

fn ordinary(entry: &Entry) -> bool {
    entry.kind == "blob" && entry.mode == "100644"
}

fn selected_entries(
    reader: &Reader<'_>,
    tree: &str,
    paths: &BTreeMap<String, WorkId>,
) -> Result<BTreeMap<WorkId, Entry>> {
    let raw = reader.listing(&["ls-tree", "-r", "-t", "-z", tree, "--", ".engram/tasks"])?;
    let entries = parse_entries(&raw)?;
    Ok(entries
        .into_iter()
        .filter_map(|entry| {
            let id = *paths.get(&entry.name)?;
            Some((id, entry))
        })
        .collect())
}

enum HistoryState<'a> {
    Absent,
    Ordinary(&'a str),
    Other,
}

fn history(raw: &[u8]) -> Result<Vec<(&str, HistoryState<'_>)>> {
    let records = nul_records(raw)?;
    let (pairs, rest) = records.as_chunks::<2>();
    ensure!(rest.is_empty(), "invalid NUL task history records");
    pairs
        .iter()
        .map(|[header, path]| {
            let fields = header.split(' ').collect::<Vec<_>>();
            let [old_mode, new_mode, old_oid, new_oid, status] = fields.as_slice() else {
                anyhow::bail!("invalid Git task history header");
            };
            ensure!(
                old_mode.starts_with(':')
                    && matches!(*status, "A" | "D" | "M" | "T")
                    && matches!(new_oid.len(), 40 | 64)
                    && old_oid.len() == new_oid.len(),
                "invalid Git task history header"
            );
            let state = match *new_mode {
                "000000" if new_oid.bytes().all(|byte| byte == b'0') => HistoryState::Absent,
                "100644" => {
                    ledger::oid(new_oid)?;
                    HistoryState::Ordinary(new_oid)
                }
                _ => HistoryState::Other,
            };
            Ok((*path, state))
        })
        .collect()
}
