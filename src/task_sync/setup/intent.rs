//! One immutable private intent with immediate lock refusal and no-clobber publication.

use std::{
    io::{Read, Write},
    path::Path,
};

use anyhow::{Result, ensure};

use super::{Attribution, Basis, Intent, Receipt, files::Directory};
use crate::task_sync::file_lock::HeldLock;

const FORMAT: &str = "engram-task-sync-setup-v2";
const LOCK: &[u8] = b"engram-task-sync-setup-lock-v1\n";

pub(super) fn record(basis: Basis, attribution: Attribution) -> Result<Receipt> {
    let directory = &basis.git_directory;
    let bound = Directory::open(directory)?;
    let lock = acquire_lock(&bound)?;
    let path = directory.join("engram-task-sync-setup.json");
    let current = super::repository::inspect(
        &basis.project_file,
        &basis.project_id,
        &basis.repository,
        &basis.branch,
        basis.assertions.clone(),
    )?;
    ensure!(
        basis == current,
        "repository basis changed during setup preparation"
    );
    if let Some(bytes) = bound.read(Path::new("engram-task-sync-setup.json"))? {
        let old: Intent = serde_json::from_slice(&bytes)?;
        ensure!(
            old.format == FORMAT && old.basis == basis,
            "existing setup intent has a different basis or assertion; preserve it and inspect before preparing again"
        );
        return Ok(receipt(path, old.operation, true));
    }
    let intent = Intent {
        format: FORMAT.into(),
        operation: uuid::Uuid::now_v7(),
        prepared_at: chrono::Utc::now(),
        basis,
        attribution,
    };
    // Compact arrays keep maximal admitted raw edits within the reader's bound.
    let mut bytes = serde_json::to_vec(&intent)?;
    bytes.push(b'\n');
    ensure!(
        bytes.len() <= super::files::MAX_PRIVATE_BYTES,
        "prepared intent exceeded private reader bound"
    );
    let pending_name = format!("engram-task-sync-setup-{}.pending", intent.operation);
    let mut pending = bound.open_file(Path::new(&pending_name), true, true)?;
    pending.write_all(&bytes)?;
    crate::durability::sync_file(&pending)?;
    drop(pending);
    // A hard link publishes the complete file without replacing any entry.
    // Unsupported filesystems fail closed; a crash can leave only our named pending file.
    let published =
        bound
            .dir()
            .hard_link(&pending_name, bound.dir(), "engram-task-sync-setup.json");
    let cleanup = bound.dir().remove_file(&pending_name);
    published?;
    cleanup?;
    drop(lock);
    Ok(receipt(path, intent.operation, false))
}

fn acquire_lock(bound: &Directory) -> Result<HeldLock> {
    let lock_name = Path::new("engram-task-sync-setup.lock");
    match bound.dir().symlink_metadata(lock_name) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            // Publish only complete ownership bytes. A crash or competing first
            // caller cannot strand a zero-length file at the lock's final name.
            let pending_name = format!("engram-task-sync-lock-{}.pending", uuid::Uuid::now_v7());
            let mut pending = bound.open_file(Path::new(&pending_name), true, true)?;
            pending.write_all(LOCK)?;
            crate::durability::sync_file(&pending)?;
            drop(pending);
            let result = bound.dir().hard_link(&pending_name, bound.dir(), lock_name);
            let cleanup = bound.dir().remove_file(&pending_name);
            if let Err(error) = result
                && error.kind() != std::io::ErrorKind::AlreadyExists
            {
                return Err(error.into());
            }
            cleanup?;
        }
        Err(error) => return Err(error.into()),
        Ok(_) => (),
    }
    acquire_existing_lock(bound)
}

pub(super) fn acquire_existing_lock(bound: &Directory) -> Result<HeldLock> {
    let lock_name = Path::new("engram-task-sync-setup.lock");
    // Windows byte-range locks can prevent a contended read. Acquire first and
    // validate ownership on that same handle without changing its bytes.
    // Released by an explicit unlock when dropped; see `HeldLock`.
    let held = HeldLock::try_acquire(bound.open_file(lock_name, true, false)?)
        .map_err(|error| anyhow::anyhow!("setup preparation busy: {error}"))?;
    let mut actual = Vec::new();
    held.file()
        .try_clone()?
        .take(LOCK.len() as u64 + 1)
        .read_to_end(&mut actual)?;
    ensure!(
        actual == LOCK,
        "unowned setup lock path or changed lock; preserve it"
    );
    Ok(held)
}

pub(super) fn read(bound: &Directory, operation: uuid::Uuid) -> Result<Intent> {
    let bytes = bound
        .read(Path::new("engram-task-sync-setup.json"))?
        .ok_or_else(|| anyhow::anyhow!("selected setup intent is missing"))?;
    let intent: Intent = crate::task_sync::parse(&bytes)?;
    ensure!(
        intent.format == FORMAT && intent.operation == operation,
        "setup intent differs from selected operation"
    );
    intent.basis.assertions.validate()?;
    ensure!(
        intent.basis.edits.len() == 2
            && intent.basis.edits[0].path == ".gitignore"
            && intent.basis.edits[1].path == ".gitattributes",
        "invalid prepared setup edits"
    );
    for edit in &intent.basis.edits {
        ensure!(
            super::policy::validate_recorded(edit)?,
            crate::task_sync::TaskSyncRefusal::SetupIntentPolicyObsolete.invalid("prepared policy differs from the current proposal; re-prepare setup with the current build")
        );
    }
    Ok(intent)
}

fn receipt(path: std::path::PathBuf, operation: uuid::Uuid, repeated: bool) -> Receipt {
    Receipt {
        intent: path,
        operation,
        repeated,
        prepared: true,
        enabled: false,
        assurance: "operator assertions only; repository visibility/readership are not authenticated",
        redactor: "development no-op; preparation does not approve task-field disclosure",
    }
}
