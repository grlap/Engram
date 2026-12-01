//! The provenance record both supported restore commands leave under the Engram
//! home: a typed backup-copy or local-file source and its installed SHA-256.
//! Only a backup-copy source carries an origin-retirement statement. It is
//! written pending before the store is moved into place and marked completed
//! after the installed store is checked, so a restore that stopped between the
//! two stays visible.
//!
//! The record is host-local and asserted context. It is no backup receipt and
//! qualifies no copy; `backup target clear` leaves it in place. `backup status`
//! and `doctor` read it without contacting any target.
//!
//! A pending restore the operator abandons is archived whole, beside the
//! active record, in an envelope that names who abandoned it and when. A local
//! replacement cancelled before installation can reinstate its earlier completed
//! record; otherwise the active record is cleared.

use std::{
    fs, io,
    path::{Path, PathBuf},
};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::{
    CopyKind,
    target::{PushLock, RECORD_FORMAT_VERSION, RecordPaths, Statement, TargetError},
};
use crate::ProjectId;

/// Where a restore stands.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RestoreState {
    /// Recorded before the move; the store may not be in place.
    Pending,
    /// The store was moved into place and checked.
    Completed,
}

/// The source and installation policy of one supported restore.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum RestoreSource {
    /// A configured backup copy, with the operator's retirement statement.
    Copy {
        copy: String,
        origin_host: Option<String>,
        origin_retired: Statement,
    },
    /// A local file; this operation makes no origin-retirement assertion.
    LocalFile { path: String, replace: bool },
}

impl RestoreSource {
    /// The configured copy name, when the restore came from a backup target.
    #[must_use]
    pub fn copy(&self) -> Option<&str> {
        match self {
            Self::Copy { copy, .. } => Some(copy),
            Self::LocalFile { .. } => None,
        }
    }

    /// How to retry this exact source and installation policy.
    #[must_use]
    pub fn ways_on(&self) -> String {
        match self {
            Self::Copy {
                copy,
                origin_retired,
                ..
            } => pending_ways_on(copy, Some(&origin_retired.by)),
            Self::LocalFile { path, replace } => format!(
                "run `engram restore --from={}{}` again to finish it, or `engram restore --from={} --abandon-pending --abandoned-by=NAME` to abandon an occurrence that has not installed; keep destination consumers stopped",
                crate::shell::argument(path),
                if *replace { " --replace" } else { "" },
                crate::shell::argument(path)
            ),
        }
    }
}

/// The completed occurrence a pending restore kept aside before replacement.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PreviousRestore {
    /// The unchanged occurrence kept aside before this pending restore.
    pub occurrence_id: uuid::Uuid,
    /// Its filename within this project's existing backup-record directory.
    pub file: String,
}

/// One restore occurrence into this home, independent of source acquisition.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RestoreRecord {
    pub format_version: u32,
    /// One restore occurrence, preserved through retries; never a copy identity.
    pub occurrence_id: uuid::Uuid,
    pub project: String,
    pub source: RestoreSource,
    /// The SHA-256 of the copy's bytes, which the installed store keeps.
    pub sha256: String,
    /// The fetched copy, beside the store, until it is moved into place.
    pub staging: String,
    pub state: RestoreState,
    pub pending_at: DateTime<Utc>,
    pub completed_at: Option<DateTime<Utc>>,
    /// Only pending records can refer to the completed occurrence they replaced.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_completed: Option<PreviousRestore>,
}

/// An abandoned pending restore, as its archive keeps it: who abandoned it and
/// when, and the pending record as it was parsed, every field kept.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AbandonedRestore {
    pub format_version: u32,
    pub abandoned: Statement,
    pub pending: serde_json::Value,
}

/// An archived abandoned restore, and what the operator should know about it.
#[derive(Debug)]
pub struct Archived {
    pub archive: PathBuf,
    /// A temporary file the move left behind that could not be removed.
    pub warnings: Vec<String>,
}

/// Why archiving an abandoned pending restore stopped.
#[derive(Debug)]
pub enum AbandonError {
    /// No archive was written; the pending record stays active.
    Archive(TargetError),
    /// The archive was written, but the active record could not be cleared,
    /// so it stays pending.
    Clear {
        archive: PathBuf,
        error: TargetError,
    },
}

/// What the home records about a restore.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RestoreRecords {
    None,
    Recorded(Box<RestoreRecord>),
    Unreadable { path: PathBuf, reason: String },
}

/// The file that holds the project's restore record.
#[must_use]
pub fn restore_record_path(home: &Path, project: &ProjectId) -> PathBuf {
    RecordPaths::new(home, project, CopyKind::Store)
        .directory
        .join(super::target::RESTORE_RECORD)
}

/// Reads the project's restore record without taking a lock. A record that
/// exists but cannot be used is reported as unreadable, never as an error.
#[must_use]
pub fn read_restore_record(home: &Path, project: &ProjectId) -> RestoreRecords {
    let path = restore_record_path(home, project);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return RestoreRecords::None,
        Err(error) => {
            return RestoreRecords::Unreadable {
                path,
                reason: format!("it cannot be read: {error}"),
            };
        }
    };
    match parse(&bytes, project) {
        Ok(record) => RestoreRecords::Recorded(Box::new(record)),
        Err(reason) => RestoreRecords::Unreadable { path, reason },
    }
}

fn parse(bytes: &[u8], project: &ProjectId) -> Result<RestoreRecord, String> {
    let value: serde_json::Value =
        serde_json::from_slice(bytes).map_err(|error| format!("it is not JSON: {error}"))?;
    match value
        .get("format_version")
        .and_then(serde_json::Value::as_u64)
    {
        Some(version) if version == u64::from(RECORD_FORMAT_VERSION) => {}
        Some(version) => {
            return Err(format!(
                "its format version {version} is not one this build knows"
            ));
        }
        None => return Err("it has no format version".into()),
    }
    if value.get("occurrence_id").is_none() {
        return Err(
            "legacy restore record has no occurrence_id; consumer admission must stay closed"
                .into(),
        );
    }
    let record: RestoreRecord = serde_json::from_value(value)
        .map_err(|error| format!("its fields do not match its format version: {error}"))?;
    if record.occurrence_id.is_nil() {
        return Err("its occurrence_id is nil; consumer admission must stay closed".into());
    }
    if record.project != project.0 {
        return Err("it names another project".into());
    }
    if record.previous_completed.is_some() && record.state != RestoreState::Pending {
        return Err("a completed restore retains a predecessor binding".into());
    }
    match (record.state, record.completed_at) {
        (RestoreState::Pending, None) | (RestoreState::Completed, Some(_)) => Ok(record),
        (RestoreState::Pending, Some(_)) => Err("a pending restore names a completion time".into()),
        (RestoreState::Completed, None) => {
            Err("a completed restore names no completion time".into())
        }
    }
}

/// Replaces the project's restore record whole, for a restore that holds the
/// push lock: a new file is written and renamed into place.
///
/// # Errors
///
/// Refuses a lock taken for another kind or project, and reports a failed
/// write; the earlier record then stays as it was.
pub fn write_restore_record(
    home: &Path,
    project: &ProjectId,
    lock: &PushLock,
    record: &RestoreRecord,
) -> Result<(), TargetError> {
    let paths = RecordPaths::new(home, project, CopyKind::Store);
    super::target::held(&paths, lock)?;
    if record.occurrence_id.is_nil() {
        return Err(TargetError::Invalid {
            reason: "a restore occurrence_id must not be nil".into(),
        });
    }
    let path = restore_record_path(home, project);
    super::target::write_record(&path, record).map_err(|source| TargetError::Io { path, source })
}

/// Keeps an earlier completed record under a name stamped with its completion
/// time in UTC, `store.restore-<YYYYMMDDTHHMMSSZ>.json`, before a new restore
/// writes its own; an existing kept record is never replaced, so a second one
/// in the same second takes the next free `-N` suffix. Returns where it was
/// kept.
///
/// # Errors
///
/// Refuses a lock taken for another kind or project, a record that is not a
/// completed one, and a failed write. The active record stays visible until
/// its successor is published atomically.
pub fn keep_completed_record(
    home: &Path,
    project: &ProjectId,
    lock: &PushLock,
    record: &RestoreRecord,
) -> Result<PathBuf, TargetError> {
    let paths = RecordPaths::new(home, project, CopyKind::Store);
    super::target::held(&paths, lock)?;
    let Some(completed_at) = record
        .completed_at
        .filter(|_| record.state == RestoreState::Completed)
    else {
        return Err(TargetError::Invalid {
            reason: "only a completed restore record is kept aside".into(),
        });
    };
    let current = restore_record_path(home, project);
    let bytes = fs::read(&current).map_err(|source| TargetError::Io {
        path: current,
        source,
    })?;
    let stored = parse(&bytes, project).map_err(|reason| TargetError::Invalid { reason })?;
    if &stored != record {
        return Err(TargetError::Invalid {
            reason: "the completed record no longer matches the occurrence being kept".into(),
        });
    }
    let stamp = completed_at.format("%Y%m%dT%H%M%SZ");
    let mut suffix = 0_u32;
    loop {
        let name = if suffix == 0 {
            format!("store.restore-{stamp}.json")
        } else {
            format!("store.restore-{stamp}-{suffix}.json")
        };
        let kept = paths.directory.join(name);
        match fs::symlink_metadata(&kept) {
            Ok(_) => suffix += 1,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                // Reuse the atomic record writer without removing the active
                // observation before its pending successor can be published.
                super::target::write_record(&kept, record).map_err(|source| TargetError::Io {
                    path: kept.clone(),
                    source,
                })?;
                return Ok(kept);
            }
            Err(source) => return Err(TargetError::Io { path: kept, source }),
        }
    }
}

/// The name of the archive of a pending restore abandoned at `at`, or of the
/// `suffix`th one abandoned in the same second.
fn abandoned_name(at: DateTime<Utc>, suffix: u32) -> String {
    let stamp = at.format("%Y%m%dT%H%M%SZ");
    if suffix == 0 {
        format!("store.restore-abandoned-{stamp}.json")
    } else {
        format!("store.restore-abandoned-{stamp}-{suffix}.json")
    }
}

/// Archives the project's pending restore record, abandoned by `by` at `at`,
/// and then clears the active record, or atomically reinstates its explicitly
/// bound completed predecessor when `restore_previous` is true. The caller
/// must prove that installation has not happened and the destination is retained.
/// The archive is written whole to a
/// temporary file beside the record and then moved, without replacing
/// anything, to a name stamped with `at` in UTC,
/// `store.restore-abandoned-<YYYYMMDDTHHMMSSZ>.json`; a name already taken
/// moves on to the next free `-N` suffix. So a process that ends midway leaves
/// at most a temporary file, never a partial archive. Returns where it was
/// archived. When the active record cannot be cleared after that, a later
/// abandonment archives the record again under the next name.
///
/// # Errors
///
/// [`AbandonError::Archive`] for a lock taken for another kind or project, an
/// active record that is not a readable pending one, or an archive that could
/// not be written; the pending record then stays active.
/// [`AbandonError::Clear`] when the archive was written but the active record
/// could not be removed.
pub fn archive_abandoned_pending(
    home: &Path,
    project: &ProjectId,
    lock: &PushLock,
    by: &str,
    at: DateTime<Utc>,
    restore_previous: bool,
) -> Result<Archived, AbandonError> {
    let paths = RecordPaths::new(home, project, CopyKind::Store);
    super::target::held(&paths, lock).map_err(AbandonError::Archive)?;
    let current = restore_record_path(home, project);
    let io_at = |path: &Path| {
        let path = path.to_path_buf();
        move |source| TargetError::Io { path, source }
    };
    let bytes = fs::read(&current)
        .map_err(io_at(&current))
        .map_err(AbandonError::Archive)?;
    let invalid = |reason: String| {
        AbandonError::Archive(TargetError::Invalid {
            reason: format!("{} cannot be abandoned: {reason}", current.display()),
        })
    };
    let record = parse(&bytes, project).map_err(invalid)?;
    if record.state != RestoreState::Pending {
        return Err(invalid("it is not a pending restore".into()));
    }
    // Resolve the explicit binding before writing the archive. Never guess the
    // newest kept file, and never clear pending if that binding cannot be read.
    let previous = if restore_previous {
        record
            .previous_completed
            .as_ref()
            .map(|previous| {
                let file = &previous.file;
                let Some(stamp) = file
                    .strip_prefix("store.restore-")
                    .and_then(|name| name.strip_suffix(".json"))
                else {
                    return Err(invalid("its previous completed filename is invalid".into()));
                };
                if stamp.is_empty()
                    || !stamp
                        .bytes()
                        .all(|byte| byte.is_ascii_digit() || matches!(byte, b'T' | b'Z' | b'-'))
                {
                    return Err(invalid("its previous completed filename is invalid".into()));
                }
                let path = paths.directory.join(file);
                let bytes = fs::read(&path)
                    .map_err(io_at(&path))
                    .map_err(AbandonError::Archive)?;
                let prior = parse(&bytes, project).map_err(invalid)?;
                if prior.state != RestoreState::Completed
                    || prior.occurrence_id != previous.occurrence_id
                {
                    return Err(invalid(
                        "its previous completed occurrence does not match".into(),
                    ));
                }
                Ok(prior)
            })
            .transpose()?
    } else {
        None
    };
    let pending: serde_json::Value =
        serde_json::from_slice(&bytes).map_err(|error| invalid(error.to_string()))?;
    let envelope = AbandonedRestore {
        format_version: RECORD_FORMAT_VERSION,
        abandoned: Statement {
            by: by.to_owned(),
            at,
        },
        pending,
    };
    let mut body = serde_json::to_vec_pretty(&envelope)
        .map_err(|error| invalid(format!("its archive cannot be encoded: {error}")))?;
    body.push(b'\n');
    // A temporary file that cannot be removed after a failure is named with
    // that failure.
    let failed = |path: PathBuf, source: io::Error, left: Option<(PathBuf, io::Error)>| {
        let source = match left {
            None => source,
            Some((temporary, error)) => io::Error::new(
                source.kind(),
                format!(
                    "{source}; its temporary file {} could not be removed: {error}",
                    temporary.display()
                ),
            ),
        };
        AbandonError::Archive(TargetError::Io { path, source })
    };
    // tempfile's Windows rename uses native paths for both ends. The lock
    // and readable pending record already require this directory to exist.
    #[cfg(windows)]
    let native_directory = fs::canonicalize(&paths.directory)
        .map_err(|source| failed(paths.directory.clone(), source, None))?;
    #[cfg(not(windows))]
    let native_directory = paths.directory.clone();
    let mut temporary = tempfile::Builder::new()
        .prefix("store.restore-abandoned.")
        .suffix(".tmp")
        .tempfile_in(&native_directory)
        .map_err(|source| failed(paths.directory.clone(), source, None))?;
    let logical_temporary = paths.directory.join(
        temporary
            .path()
            .file_name()
            .unwrap_or_else(|| temporary.path().as_os_str()),
    );
    if let Err(source) = io::Write::write_all(&mut temporary, &body)
        .and_then(|()| crate::durability::sync_file(temporary.as_file()))
    {
        let path = logical_temporary.clone();
        let left = temporary.close().err().map(|error| (path.clone(), error));
        return Err(failed(path, source, left));
    }
    let mut pending_archive = temporary.into_temp_path();
    let temporary = pending_archive.to_path_buf();
    let mut suffix = 0_u32;
    let archive = loop {
        let archive = paths.directory.join(abandoned_name(at, suffix));
        let destination = native_directory.join(abandoned_name(at, suffix));
        match pending_archive.persist_noclobber(&destination) {
            Ok(()) => break archive,
            Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
                pending_archive = error.path;
                suffix += 1;
            }
            Err(error) => {
                let left = error
                    .path
                    .close()
                    .err()
                    .map(|left| (logical_temporary.clone(), left));
                return Err(failed(archive, error.error, left));
            }
        }
    };
    // Outside Windows the move can be a hard link whose unlink failed, which
    // leaves the temporary file beside the archive; it is removed or named.
    #[cfg(test)]
    tests::after_archive_move(&archive, &temporary);
    let mut warnings = Vec::new();
    if fs::symlink_metadata(&temporary).is_ok() {
        #[cfg(test)]
        let removed = tests::remove_temporary(&temporary);
        #[cfg(not(test))]
        let removed = fs::remove_file(&temporary);
        if let Err(error) = removed {
            warnings.push(format!(
                "the archive's temporary file {} could not be removed: {error}",
                logical_temporary.display()
            ));
        }
    }
    #[cfg(test)]
    tests::active_record_change().map_err(|source| AbandonError::Clear {
        archive: archive.clone(),
        error: TargetError::Io {
            path: current.clone(),
            source,
        },
    })?;
    let replace = match previous {
        Some(previous) => super::target::write_record(&current, &previous),
        None => fs::remove_file(&current),
    };
    replace.map_err(|source| AbandonError::Clear {
        archive: archive.clone(),
        error: TargetError::Io {
            path: current.clone(),
            source,
        },
    })?;
    Ok(Archived { archive, warnings })
}

/// The commands that go on from a pending restore of `copy`: run it again
/// with the operator's statement, or abandon it, bound to that copy. A name is
/// given as `--option=value`, whose quoting both POSIX shells and PowerShell
/// read as one argument; a copy name holds only letters, digits and hyphens,
/// so it stays bare.
#[must_use]
pub fn pending_ways_on(copy: &str, retired_by: Option<&str>) -> String {
    let [retry, abandon] = pending_commands(copy, retired_by);
    format!("run `{retry}` again to finish it, or `{abandon}` to abandon it")
}

/// The two commands [`pending_ways_on`] names: the retry and the abandonment.
#[must_use]
pub fn pending_commands(copy: &str, retired_by: Option<&str>) -> [String; 2] {
    let copy = crate::shell::argument(copy);
    let by = retired_by.map_or_else(|| "NAME".to_owned(), crate::shell::argument);
    [
        format!("engram backup restore {copy} --origin-retired-by={by}"),
        format!("engram backup restore {copy} --abandon-pending --abandoned-by=NAME"),
    ]
}

#[cfg(test)]
mod tests;
