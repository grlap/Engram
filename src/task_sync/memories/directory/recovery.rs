//! Stateless, explicitly selected recovery; no accepted-input checkpoint exists.
use super::{
    ENTRY_LIMIT, FILE_LIMIT, FORMAT, HeadDocument, KeyHistory, ObjectId, TREE_LIMIT, validate_key,
};
use crate::task_sync::setup::PrivateDirectory;
use anyhow::{Context, Result, ensure};
use std::{collections::BTreeMap, path::Path};

// A stopped publication can still hold both admitted trees and its staged
// revision/head. Recovery streams this bounded union; final admission is 128 MiB.
const RECOVERY_LIMIT: usize = TREE_LIMIT * 2 + FILE_LIMIT * 2;

fn head_bytes(history: &KeyHistory) -> Result<Vec<u8>> {
    Ok(serde_json::to_vec_pretty(&HeadDocument {
        format: FORMAT.into(),
        project_id: history.project_id.clone(),
        key: history.key.clone(),
        head: history.head.clone(),
    })?)
}

pub(super) fn validate(
    root: &PrivateDirectory,
    basis: &BTreeMap<String, KeyHistory>,
    committed_blobs: Option<&BTreeMap<String, BTreeMap<String, Vec<u8>>>>,
    selected: &BTreeMap<String, KeyHistory>,
) -> Result<Vec<(String, String)>> {
    let memories = match root.child(Path::new("memories")) {
        Ok(directory) => directory,
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound)
                && basis.is_empty() =>
        {
            return Ok(Vec::new());
        }
        Err(error) => {
            return Err(error.context(
                "failed to read memory recovery directory .engram/memories/; preserve any loose files outside .engram/memories/, restore the committed memory component from data HEAD, and retry",
            ));
        }
    };
    let names = memories.names(ENTRY_LIMIT).context(
        "failed to list memory recovery directory .engram/memories/; preserve any loose files outside .engram/memories/, restore the committed memory component from data HEAD, and retry",
    )?;
    let mut cleanup = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    let mut total = 0usize;
    for key in names {
        let key = key.to_str().context(
            "non-UTF8 memory key under .engram/memories/; preserve any loose edits outside .engram/memories/, restore the committed memory component from data HEAD, and retry",
        )?;
        validate_key(key).map_err(|error| {
            super::augment_memory_store_error(error.into(), |reason| {
                format!(
                    "{reason} (at .engram/memories/{key}; preserve any loose files outside .engram/memories/, restore the committed memory component from data HEAD, and retry)"
                )
            })
        })?;
        let new = selected.get(key).with_context(|| {
            format!(
                "recovery contains an unrelated memory key (.engram/memories/{key}); preserve any loose files outside .engram/memories/, restore the committed memory component from data HEAD or pass the matching --memory-recovery-basis, and retry"
            )
        })?;
        new.validate().map_err(|error| {
            super::augment_memory_store_error(error.into(), |reason| {
                format!(
                    "{reason} (for recovery key .engram/memories/{key}; verify the local memory history and retry recovery)"
                )
            })
        })?;
        let old = basis.get(key);
        if let Some(old) = old {
            ensure!(
                old.project_id == new.project_id,
                "recovery project mismatch for .engram/memories/{key}; pass the matching --memory-recovery-basis for this project or restore the committed memory component from data HEAD before retrying"
            );
        }
        let desired_head = head_bytes(new)?;
        let before_head = old.map(head_bytes).transpose()?;
        let directory = memories.child(Path::new(key)).with_context(|| {
            format!(
                "failed to open memory recovery key directory .engram/memories/{key}/; preserve any loose files outside .engram/memories/, restore the committed memory component from data HEAD, and retry"
            )
        })?;
        let mut has_head = false;
        for name in directory.names(ENTRY_LIMIT).with_context(|| {
            format!(
                "failed to list memory recovery key directory .engram/memories/{key}/; preserve any loose files outside .engram/memories/, restore the committed memory component from data HEAD, and retry"
            )
        })? {
            let name = name.to_str().with_context(|| {
                format!(
                    "non-UTF8 recovery filename under .engram/memories/{key}/; preserve any loose files outside .engram/memories/, restore the committed memory component from data HEAD, and retry"
                )
            })?;
            let bytes = directory
                .read_bounded(Path::new(name), FILE_LIMIT)
                .with_context(|| {
                    format!(
                        "failed to read memory recovery file .engram/memories/{key}/{name} (limit {FILE_LIMIT} bytes); preserve the file outside .engram/memories/, restore the committed memory component from data HEAD (or retry recovery with a valid staging state), and retry"
                    )
                })?
                .with_context(|| {
                    format!(
                        "recovery file disappeared: .engram/memories/{key}/{name}; wait for concurrent changes to finish and retry recovery"
                    )
                })?;
            total = total
                .checked_add(bytes.len())
                .context("recovery tree byte overflow")?;
            ensure!(
                total <= RECOVERY_LIMIT,
                "recovery input exceeds retained/selected staging bound ({RECOVERY_LIMIT} bytes); preserve any loose edits outside .engram/memories/, restore the committed memory component from data HEAD, and retry"
            );
            if name == "head.json" {
                has_head = true;
                let value: serde_json::Value = serde_json::from_slice(&bytes).with_context(|| {
                    format!(
                        "invalid JSON in recovery head .engram/memories/{key}/head.json; preserve the file outside .engram/memories/, restore the committed memory component from data HEAD, and retry"
                    )
                })?;
                ensure!(
                    value == serde_json::from_slice::<serde_json::Value>(&desired_head)?
                        || before_head
                            .as_ref()
                            .is_some_and(|old| serde_json::from_slice::<serde_json::Value>(old)
                                .ok()
                                .as_ref()
                                == Some(&value)),
                    "memory recovery selected head changed at .engram/memories/{key}/head.json; preserve the file outside .engram/memories/, restore the committed memory component from data HEAD (or match the interrupted publication selection), and retry"
                );
                continue;
            }
            if let Some(id) = name
                .strip_prefix("head-")
                .and_then(|v| v.strip_suffix(".pending"))
            {
                uuid::Uuid::parse_str(id).with_context(|| {
                    format!(
                        "invalid pending memory head filename .engram/memories/{key}/{name}; preserve the file outside .engram/memories/, restore the committed memory component from data HEAD, and retry"
                    )
                })?;
                ensure!(
                    desired_head.starts_with(&bytes),
                    "pending memory head differs from recovery selection at .engram/memories/{key}/{name}; preserve the staged file outside .engram/memories/, restore the committed memory component from data HEAD (or retry with the same local selection as the interrupted publication), and retry"
                );
                cleanup.push((key.to_owned(), name.to_owned()));
                continue;
            }
            let pending = name
                .strip_prefix("revision-")
                .and_then(|v| v.strip_suffix(".pending"));
            let raw_id = pending
                .or_else(|| name.strip_suffix(".json"))
                .with_context(|| {
                    format!(
                        "unknown memory recovery entry .engram/memories/{key}/{name}; preserve the file outside .engram/memories/, restore the committed memory component from data HEAD, and retry"
                    )
                })?;
            let id: ObjectId = raw_id
                .parse()
                .map_err(anyhow::Error::msg)
                .with_context(|| {
                    format!(
                        "invalid recovery revision id in .engram/memories/{key}/{name}; preserve the file outside .engram/memories/, restore the committed memory component from data HEAD, and retry"
                    )
                })?;
            crate::task_sync::memories::validate_id(&id).map_err(|error| {
                super::augment_memory_store_error(error.into(), |reason| {
                    format!(
                        "{reason} (at .engram/memories/{key}/{name}; preserve the file outside .engram/memories/, restore the committed memory component from data HEAD, and retry)"
                    )
                })
            })?;
            let old_revision = old.and_then(|history| history.revisions.get(&id));
            let new_revision = new.revisions.get(&id);
            let new_bytes = new_revision.map(serde_json::to_vec_pretty).transpose()?;
            let committed_old = committed_blobs
                .and_then(|blobs| blobs.get(key))
                .and_then(|files| files.get(&format!("{id}.json")));
            if pending.is_some() {
                let matches_pending = if let Some(committed) = committed_old {
                    new_revision.is_some() && committed.starts_with(&bytes)
                } else {
                    new_bytes
                        .as_ref()
                        .is_some_and(|expected| expected.starts_with(&bytes))
                };
                ensure!(
                    matches_pending,
                    "pending revision differs from canonical recovery input at .engram/memories/{key}/{name}; preserve the staged file outside .engram/memories/, restore the committed memory component from data HEAD (or retry with the same local selection as the interrupted publication), and retry"
                );
                cleanup.push((key.to_owned(), name.to_owned()));
            } else if let Some(old_rev) = old_revision {
                let matches_old = match committed_old {
                    Some(committed) => bytes == *committed,
                    None => bytes == serde_json::to_vec_pretty(old_rev)?,
                };
                ensure!(
                    matches_old,
                    "immutable selected revision bytes changed at .engram/memories/{key}/{name}; preserve any loose edits outside .engram/memories/, restore the committed memory component from data HEAD, and retry"
                );
                if let Some(new_rev) = new_revision {
                    ensure!(
                        old_rev == new_rev,
                        "recovery rewrites immutable UUID at .engram/memories/{key}/{name}; restore the committed memory component from data HEAD and publish any update as a new revision before retrying"
                    );
                }
            } else {
                let expected = new_bytes.with_context(|| {
                    format!(
                        "unreferenced recovery revision is not in selected output (.engram/memories/{key}/{name}); preserve the file outside the shared memory tree, compare it with the intended canonical history, then explicitly restore the committed component or resolve and commit the intended chain before retrying"
                    )
                })?;
                ensure!(
                    expected.starts_with(&bytes),
                    "uncommitted revision differs from canonical recovery input at .engram/memories/{key}/{name}; preserve the file outside .engram/memories/, restore the committed memory component from data HEAD (or retry with the matching local selection), and retry"
                );
                if expected != bytes {
                    cleanup.push((key.to_owned(), name.to_owned()));
                }
            }
        }
        ensure!(
            has_head || old.is_none(),
            "retained memory head missing during recovery at .engram/memories/{key}/head.json; preserve any loose edits outside .engram/memories/, restore the committed memory component from data HEAD, and retry"
        );
        seen.insert(key.to_owned());
    }
    if let Some(missing) = basis.keys().find(|key| !seen.contains(*key)) {
        anyhow::bail!(
            "retained memory key missing during recovery (.engram/memories/{missing}); preserve any loose edits outside .engram/memories/, restore the committed memory component from data HEAD, and retry"
        );
    }
    // Validate the whole interrupted selection before removing any owned,
    // content-confirmed transient or torn newly created file.
    Ok(cleanup)
}

pub(super) fn remove_staging(
    root: &PrivateDirectory,
    cleanup: Vec<(String, String)>,
) -> Result<()> {
    use anyhow::Context;

    if cleanup.is_empty() {
        return Ok(());
    }
    let remedy = super::INTERRUPTED_PUBLICATION_REMEDY;
    let memories = root.child(Path::new("memories")).with_context(|| {
        format!(
            "failed to open .engram/memories/ while removing admitted memory staging files; {remedy}"
        )
    })?;
    for (key, name) in cleanup {
        memories
            .child(Path::new(&key))
            .with_context(|| {
                format!(
                    "failed to open .engram/memories/{key}/ while removing admitted staging file .engram/memories/{key}/{name}; {remedy}"
                )
            })?
            .dir()
            .remove_file(&name)
            .with_context(|| {
                format!(
                    "failed to remove admitted staging file .engram/memories/{key}/{name}; {remedy}"
                )
            })?;
    }
    Ok(())
}
