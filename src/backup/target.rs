//! A project's backup targets: the operator's configuration and the recorded
//! state for each copy kind, kept as files under the Engram home, and the
//! push lock that serializes every write to them.
//!
//! These records are host-local operational files. They hold no secret, are
//! not canonical work state, are part of no copy, and never authorize a
//! restore. A clean home has no target and no state.

use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use thiserror::Error;

use super::{
    CopyKind,
    record::{Attempt, BackupReceipt, CopyConfirmed, CopyMissing, CopyRef, LastAttempt},
};
use crate::{CanonicalObject, ObjectId, ProjectId};

/// The directory below the Engram home that holds every project's records.
pub const RECORDS_DIRECTORY: &str = "backup-records";

/// The record format this build writes and reads; any other is refused.
pub const RECORD_FORMAT_VERSION: u32 = 1;

/// How long a copy keeps a kind qualified when no window is given, in hours.
pub const DEFAULT_WINDOW_HOURS: u32 = 24;

/// How many copies a target keeps when no count is given.
pub const DEFAULT_KEEP: u32 = 3;

/// How a target is reached.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AdapterKind {
    /// An absolute path on this host: a share, a removable disk or a folder
    /// a sync client replicates.
    Directory,
}

impl AdapterKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Directory => "directory",
        }
    }
}

impl CopyKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Store => "store",
        }
    }

    /// Every kind this build can configure.
    pub const ALL: [Self; 1] = [Self::Store];
}

/// One statement by the operator, recorded as asserted context: who said it
/// and when. Engram records it and never makes it.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Statement {
    pub by: String,
    pub at: DateTime<Utc>,
}

/// One configured target for one project and kind. Its identity is not
/// stored: it is derived from these fields whenever it is needed.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TargetConfig {
    pub format_version: u32,
    pub project: String,
    pub kind: CopyKind,
    pub adapter: AdapterKind,
    /// The absolute directory, as the operator spelled it.
    pub dir: String,
    pub window_hours: u32,
    pub keep: u32,
    /// The destination may hold everything the kind carries.
    pub disclosure_authorized: Statement,
    /// The destination leaves the machine; required for a directory.
    pub off_host_asserted: Option<Statement>,
}

impl TargetConfig {
    /// The target's identity, derived from the project, kind, adapter,
    /// location and both statements.
    ///
    /// # Errors
    ///
    /// Returns [`TargetError::Identity`] when the input cannot be canonicalized.
    pub fn identity(&self) -> Result<ObjectId, TargetError> {
        target_identity(&IdentityInput {
            project: &self.project,
            kind: self.kind.as_str(),
            adapter: self.adapter.as_str(),
            location: &self.dir,
            disclosure_authorized: &self.disclosure_authorized,
            off_host_asserted: self.off_host_asserted.as_ref(),
        })
    }
}

/// What this host recorded about a kind's copies. Pushes fill it in. A first
/// target starts from the empty state; `target set` keeps a readable earlier
/// state, whose receipts and pending attempt keep naming the identity they
/// were made for and so qualify nothing for the new target.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TargetState {
    pub format_version: u32,
    /// The identity of the configured target this state belongs to, compared
    /// with the configured target's to tell whether the state is its own.
    pub target_identity: ObjectId,
    /// The newest receipt, for whichever target identity issued it. Each
    /// optional field must be present, as null when empty: a state missing one
    /// is refused rather than read as empty.
    #[serde(deserialize_with = "Option::deserialize")]
    pub newest_receipt: Option<BackupReceipt>,
    /// When the store's content was last observed in the newest receipt's
    /// copy: that copy's capture start, or the start of a later capture that
    /// produced the same bytes.
    #[serde(deserialize_with = "Option::deserialize")]
    pub observed_equal_at: Option<DateTime<Utc>>,
    /// The attempt recorded before its put and not yet resolved.
    #[serde(deserialize_with = "Option::deserialize")]
    pub pending: Option<Attempt>,
    /// The last push, with its outcome.
    #[serde(deserialize_with = "Option::deserialize")]
    pub last_attempt: Option<LastAttempt>,
    /// When the target last confirmed the newest receipt's copy, by reading
    /// it back in full. It names that copy.
    #[serde(deserialize_with = "Option::deserialize")]
    pub last_confirmation: Option<CopyConfirmed>,
    /// A finding that the target no longer holds the newest receipt's copy,
    /// recorded until a later confirmation or a new receipt. It names that
    /// copy.
    #[serde(deserialize_with = "Option::deserialize")]
    pub missing_copy: Option<CopyMissing>,
    /// The receipts this home recorded whose copies it has not removed,
    /// oldest first, each naming the target identity that issued it.
    pub receipts: Vec<BackupReceipt>,
    /// Pending attempts set aside because they were recorded for another
    /// target identity, kept as history that does not qualify.
    pub set_aside: Vec<Attempt>,
}

impl TargetState {
    /// The state of a target with nothing recorded yet.
    #[must_use]
    pub const fn empty(target_identity: ObjectId) -> Self {
        Self {
            format_version: RECORD_FORMAT_VERSION,
            target_identity,
            newest_receipt: None,
            observed_equal_at: None,
            pending: None,
            last_attempt: None,
            last_confirmation: None,
            missing_copy: None,
            receipts: Vec::new(),
            set_aside: Vec::new(),
        }
    }

    /// Records `receipt` as the newest: the copy the target just confirmed,
    /// at the receipt's time, whose content the store was observed to hold at
    /// `observed_at`. It joins the ledger, and any missing finding, which
    /// named an earlier copy, is cleared.
    pub fn record_receipt(&mut self, receipt: BackupReceipt, observed_at: DateTime<Utc>) {
        self.last_confirmation = Some(CopyConfirmed {
            copy: CopyRef::of(&receipt),
            at: receipt.at,
        });
        self.missing_copy = None;
        self.observed_equal_at = Some(observed_at);
        self.receipts.push(receipt.clone());
        self.newest_receipt = Some(receipt);
    }

    /// Records that the target confirmed the newest receipt's copy at `at`,
    /// which ends any missing finding about it. Does nothing without a newest
    /// receipt.
    pub fn confirm_newest(&mut self, at: DateTime<Utc>) {
        if let Some(newest) = &self.newest_receipt {
            self.last_confirmation = Some(CopyConfirmed {
                copy: CopyRef::of(newest),
                at,
            });
            self.missing_copy = None;
        }
    }

    /// Records that the target no longer holds the newest receipt's copy. The
    /// last confirmation stays as recorded. Does nothing without a newest
    /// receipt.
    pub fn mark_newest_missing(&mut self, at: DateTime<Utc>, reason: String) {
        if let Some(newest) = &self.newest_receipt {
            self.missing_copy = Some(CopyMissing {
                copy: CopyRef::of(newest),
                at,
                reason,
            });
        }
    }

    /// Why the confirmation or missing finding does not belong to the newest
    /// receipt, if it does not: each may only name that receipt's copy.
    fn evidence_problem(&self) -> Option<String> {
        // A store's positions are never negative: a recorded cut that has
        // one is not a copy this home made.
        let negative = self
            .newest_receipt
            .iter()
            .chain(&self.receipts)
            .map(|receipt| (&receipt.manifest.copy, &receipt.manifest.capture.cut))
            .chain(
                self.pending
                    .iter()
                    .chain(&self.set_aside)
                    .map(|attempt| (&attempt.manifest.copy, &attempt.manifest.capture.cut)),
            )
            .find(|(_, cut)| cut.work_feed < 0 || cut.project_memory < 0);
        if let Some((copy, _)) = negative {
            return Some(format!(
                "the recorded cut of the copy {copy} has a negative position"
            ));
        }
        let newest = self.newest_receipt.as_ref().map(CopyRef::of);
        let names_newest = |copy: &CopyRef| newest.as_ref() == Some(copy);
        if let Some(confirmed) = &self.last_confirmation
            && !names_newest(&confirmed.copy)
        {
            return Some(format!(
                "its last confirmation names the copy {}, which is not the newest receipt's",
                confirmed.copy.copy
            ));
        }
        if let Some(missing) = &self.missing_copy
            && !names_newest(&missing.copy)
        {
            return Some(format!(
                "its missing finding names the copy {}, which is not the newest receipt's",
                missing.copy.copy
            ));
        }
        None
    }
}

/// A configured kind's records as a push reads them under its lock.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PushRecords {
    pub config: TargetConfig,
    pub identity: ObjectId,
    pub state: TargetState,
}

/// What `target set` is asked to record.
#[derive(Clone, Debug)]
pub struct TargetRequest {
    pub kind: CopyKind,
    pub adapter: AdapterKind,
    pub dir: PathBuf,
    pub disclosure_authorized_by: String,
    pub off_host_asserted_by: Option<String>,
    pub window_hours: u32,
    pub keep: u32,
}

/// A configured kind as the target words report it.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct TargetView {
    pub config: TargetConfig,
    pub identity: ObjectId,
    /// Whether this target's state file exists.
    pub state_recorded: bool,
}

/// Why a target word refused or failed. Each case has a stable code.
#[derive(Debug, Error)]
pub enum TargetError {
    #[error("{reason}")]
    Invalid { reason: String },
    #[error("{} cannot be used: {reason}", path.display())]
    Unreadable { path: PathBuf, reason: String },
    #[error("another process holds the push lock {}; try again when it ends", path.display())]
    PushRunning { path: PathBuf },
    #[error("{} could not be read or written: {source}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error(
        "{} was written but {} could not be: {source}; run `engram backup target set` again",
        written.display(),
        path.display()
    )]
    Partial {
        written: PathBuf,
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("the backup target identity could not be derived: {0}")]
    Identity(String),
}

impl TargetError {
    /// The stable code of this failure.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Invalid { .. } => "backup_target_invalid",
            Self::Unreadable { .. } => "backup_record_unreadable",
            Self::PushRunning { .. } => "backup_push_running",
            Self::Io { .. } | Self::Identity(_) => "backup_io",
            Self::Partial { .. } => "backup_record_partial",
        }
    }
}

/// The files that hold one project's records for one kind.
#[derive(Clone, Debug)]
pub struct RecordPaths {
    pub directory: PathBuf,
    pub config: PathBuf,
    pub state: PathBuf,
    pub lock: PathBuf,
}

impl RecordPaths {
    #[must_use]
    pub fn new(home: &Path, project: &ProjectId, kind: CopyKind) -> Self {
        let directory = home
            .join(RECORDS_DIRECTORY)
            .join(crate::project_digest(project));
        let name = kind.as_str();
        Self {
            config: directory.join(format!("{name}.target.json")),
            state: directory.join(format!("{name}.state.json")),
            lock: directory.join(format!("{name}.lock")),
            directory,
        }
    }
}

/// The exclusive push lock for one project and kind. Dropping the guard
/// releases it: the file is unlocked explicitly before it closes, so once the
/// unlock succeeds a child process that inherited the file before it executed
/// another program does not keep the lock. An unlock that fails is reported
/// on standard error; closing the file is then the only cleanup, and the lock
/// stays held until every inherited reference to it closes too. A holder that
/// ends abnormally before that release, killed or aborted, leaves the lock to
/// the operating system in the same way: it may stay held while an inherited
/// reference remains, in a child that has not yet executed another program or
/// exited. There is no takeover by age. The lock file itself is never
/// removed, so every process locks the same file.
#[derive(Debug)]
pub struct PushLock {
    file: File,
    path: PathBuf,
}

impl Drop for PushLock {
    fn drop(&mut self) {
        // Closing alone would leave the lock to any child that inherited the
        // file and has not yet executed another program.
        if let Err(error) = self.file.unlock() {
            // Reporting must not panic while the guard drops.
            let _ = writeln!(
                std::io::stderr().lock(),
                "warning: the push lock {} could not be unlocked: {error}",
                self.path.display()
            );
        }
    }
}

impl PushLock {
    /// Takes the lock without waiting.
    ///
    /// # Errors
    ///
    /// [`TargetError::PushRunning`] when another holder has it, and
    /// [`TargetError::Io`] when the lock file cannot be opened or locked.
    pub fn try_acquire(paths: &RecordPaths) -> Result<Self, TargetError> {
        fs::create_dir_all(&paths.directory).map_err(|source| TargetError::Io {
            path: paths.directory.clone(),
            source,
        })?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&paths.lock)
            .map_err(|source| TargetError::Io {
                path: paths.lock.clone(),
                source,
            })?;
        match file.try_lock() {
            Ok(()) => Ok(Self {
                file,
                path: paths.lock.clone(),
            }),
            Err(fs::TryLockError::WouldBlock) => Err(TargetError::PushRunning {
                path: paths.lock.clone(),
            }),
            Err(fs::TryLockError::Error(source)) => Err(TargetError::Io {
                path: paths.lock.clone(),
                source,
            }),
        }
    }
}

/// What a target's identity is derived from. Changing any part gives a new
/// identity, which ends the qualification of receipts issued for the old one.
#[derive(Clone, Copy, Debug, Serialize)]
pub struct IdentityInput<'a> {
    pub project: &'a str,
    pub kind: &'a str,
    pub adapter: &'a str,
    pub location: &'a str,
    pub disclosure_authorized: &'a Statement,
    pub off_host_asserted: Option<&'a Statement>,
}

/// The content fingerprint that names a target, compared to tell whether a
/// target changed.
///
/// # Errors
///
/// Returns [`TargetError::Identity`] when the input cannot be canonicalized.
pub fn target_identity(input: &IdentityInput<'_>) -> Result<ObjectId, TargetError> {
    CanonicalObject::freeze(input)
        .map(|object| object.key().clone())
        .map_err(|error| TargetError::Identity(error.to_string()))
}

/// Records a target for `project`, replacing any earlier one for its kind.
/// A readable earlier state is kept with the new identity as its own; one
/// whose content this build cannot use is started anew. This is the way on
/// from a record whose content this build cannot use: both files for the kind
/// are written in the current format.
///
/// # Errors
///
/// Refuses an invalid request, a held push lock, or a failed write. A state
/// file that cannot be read at all is refused with [`TargetError::Io`], and
/// nothing is changed.
pub fn set_target(
    home: &Path,
    project: &ProjectId,
    request: &TargetRequest,
    now: DateTime<Utc>,
) -> Result<TargetView, TargetError> {
    let dir = request
        .dir
        .to_str()
        .map(str::to_owned)
        .ok_or_else(|| TargetError::Invalid {
            reason: "--dir must be valid Unicode".into(),
        })?;
    let config = TargetConfig {
        format_version: RECORD_FORMAT_VERSION,
        project: project.0.clone(),
        kind: request.kind,
        adapter: request.adapter,
        dir,
        window_hours: request.window_hours,
        keep: request.keep,
        disclosure_authorized: Statement {
            by: request.disclosure_authorized_by.clone(),
            at: now,
        },
        off_host_asserted: request.off_host_asserted_by.as_ref().map(|by| Statement {
            by: by.clone(),
            at: now,
        }),
    };
    config_problem(&config, project, request.kind)
        .map_or(Ok(()), |reason| Err(TargetError::Invalid { reason }))?;
    let identity = config.identity()?;
    let paths = RecordPaths::new(home, project, request.kind);
    let _lock = PushLock::try_acquire(&paths)?;
    // A readable earlier state is kept: its receipts and pending attempt name
    // the identity they were made for, so they qualify nothing for this
    // target and stay as history. One this build cannot use starts anew,
    // which is the stated way on from it. A file that cannot be read at this
    // moment, as when another program holds it, is not discarded: set
    // refuses and changes nothing.
    let state = match fs::read(&paths.state) {
        Ok(bytes) => match parse_record::<TargetState>(&paths.state, &bytes) {
            Ok(earlier) if earlier.evidence_problem().is_none() => TargetState {
                target_identity: identity.clone(),
                ..earlier
            },
            Ok(_) | Err(_) => TargetState::empty(identity.clone()),
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            TargetState::empty(identity.clone())
        }
        Err(source) => {
            return Err(TargetError::Io {
                path: paths.state.clone(),
                source,
            });
        }
    };
    // The state goes first, so a new configuration never stands beside the
    // state of the target it replaced; target words recheck the opposite
    // pairing under this lock before diagnosing a persistent mismatch.
    write_record(&paths.state, &state).map_err(|source| TargetError::Io {
        path: paths.state.clone(),
        source,
    })?;
    write_record(&paths.config, &config).map_err(|source| TargetError::Partial {
        written: paths.state.clone(),
        path: paths.config.clone(),
        source,
    })?;
    Ok(TargetView {
        config,
        identity,
        state_recorded: true,
    })
}

/// The configured targets of `project`, one per configured kind.
///
/// # Errors
///
/// Refuses with [`TargetError::Unreadable`] when a configuration or state file
/// exists but this build cannot use it. An identity mismatch is reread under
/// the push lock, refusing with [`TargetError::PushRunning`] if it is held.
/// Records are never changed.
pub fn show_targets(home: &Path, project: &ProjectId) -> Result<Vec<TargetView>, TargetError> {
    let mut views = Vec::new();
    for kind in CopyKind::ALL {
        let paths = RecordPaths::new(home, project, kind);
        let (config, state) =
            read_records(&paths, project, kind, ReadConsistency::RecheckMismatch)?;
        if let Some((config, identity)) = config {
            views.push(TargetView {
                config,
                identity,
                state_recorded: state.is_some(),
            });
        }
    }
    Ok(views)
}

/// Removes the target and state of `kind` for `project`. The lock file stays.
/// Returns whether a target was configured.
///
/// # Errors
///
/// Refuses a held push lock, a record this build cannot use (nothing is then
/// removed), or a failed removal.
pub fn clear_target(home: &Path, project: &ProjectId, kind: CopyKind) -> Result<bool, TargetError> {
    let paths = RecordPaths::new(home, project, kind);
    // A first read refuses a record that exists but cannot be read or used,
    // whatever stands in the way of reading it. An identity mismatch is
    // rechecked under the lock, or refuses its current holder. Only a missing
    // file counts as absent. A kind with no records and no lock file has
    // nothing to clear and nobody holding its lock, so nothing is created.
    // Otherwise the lock is taken, and a holder makes clear refuse even with
    // no records.
    let (config, state) = read_records(&paths, project, kind, ReadConsistency::RecheckMismatch)?;
    if config.is_none() && state.is_none() {
        match fs::metadata(&paths.lock) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(source) => {
                return Err(TargetError::Io {
                    path: paths.lock.clone(),
                    source,
                });
            }
            Ok(_) => {}
        }
    }
    let _lock = PushLock::try_acquire(&paths)?;
    let (config, _state) = read_records(&paths, project, kind, ReadConsistency::Strict)?;
    for path in [&paths.config, &paths.state] {
        match fs::remove_file(path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(source) => {
                return Err(TargetError::Io {
                    path: path.clone(),
                    source,
                });
            }
        }
    }
    Ok(config.is_some())
}

/// Reads the records of one kind for a push that holds its lock. Without a
/// configured target there is nothing to push, and the answer is `None`; a
/// configured target without a state file has nothing recorded yet.
///
/// # Errors
///
/// Refuses a lock taken for another kind or project, and a record this build
/// cannot use, as the target words do: a state is refused when its own
/// identity is not the configured target's, while the receipts and pending
/// attempt inside it may name earlier identities.
pub fn read_for_push(
    paths: &RecordPaths,
    project: &ProjectId,
    kind: CopyKind,
    lock: &PushLock,
) -> Result<Option<PushRecords>, TargetError> {
    held(paths, lock)?;
    let (config, state) = read_records(paths, project, kind, ReadConsistency::Strict)?;
    Ok(config.map(|(config, identity)| PushRecords {
        state: state.unwrap_or_else(|| TargetState::empty(identity.clone())),
        config,
        identity,
    }))
}

/// Replaces the state of one kind whole, for a push that holds its lock: a
/// new file is written and renamed into place.
///
/// # Errors
///
/// Refuses a lock taken for another kind or project, and reports a failed
/// write; the earlier state then stays as it was.
pub fn write_state(
    paths: &RecordPaths,
    lock: &PushLock,
    state: &TargetState,
) -> Result<(), TargetError> {
    held(paths, lock)?;
    write_record(&paths.state, state).map_err(|source| TargetError::Io {
        path: paths.state.clone(),
        source,
    })
}

/// The file below a project's records directory that holds its restore
/// record.
pub(super) const RESTORE_RECORD: &str = "store.restore.json";

/// Removes the temporary files that a record write left in the records
/// directory of `paths` when its process ended before the rename. Every
/// writer of these records writes under the lock of the kind it belongs to,
/// so a temporary file of this kind's records found while holding its lock
/// is a leftover. Only a regular file named exactly `<record>.<uuid>.tmp` is
/// removed, for `kind`'s target and state records and, for the `store` kind,
/// whose lock a restore takes, the project's restore record; anything else
/// stays. Returns the files removed.
///
/// # Errors
///
/// Refuses a lock taken for another kind or project, and reports the first
/// read or removal that failed.
pub fn remove_leftover_record_files(
    paths: &RecordPaths,
    kind: CopyKind,
    lock: &PushLock,
) -> Result<Vec<PathBuf>, TargetError> {
    held(paths, lock)?;
    let restore = (kind == CopyKind::Store).then_some(RESTORE_RECORD);
    let records: Vec<_> = [&paths.config, &paths.state]
        .into_iter()
        .filter_map(|path| path.file_name())
        .filter_map(|name| name.to_str())
        .chain(restore)
        .collect();
    let io_at = |path: &Path| {
        let path = path.to_path_buf();
        move |source| TargetError::Io { path, source }
    };
    let entries = match fs::read_dir(&paths.directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(source) => return Err(io_at(&paths.directory)(source)),
    };
    let mut removed = Vec::new();
    for entry in entries {
        let entry = entry.map_err(io_at(&paths.directory))?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !records
            .iter()
            .any(|record| is_record_leftover(name, record))
        {
            continue;
        }
        let path = entry.path();
        if !entry.file_type().map_err(io_at(&path))?.is_file() {
            continue;
        }
        match fs::remove_file(&path) {
            Ok(()) => removed.push(path),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(source) => return Err(io_at(&path)(source)),
        }
    }
    Ok(removed)
}

/// The name [`write_record`] gives the temporary file it writes `record`
/// to.
fn record_temporary_name(record: &str, id: uuid::Uuid) -> String {
    format!("{record}.{}.tmp", id.hyphenated())
}

/// Whether `name` is a temporary file of `record` as
/// [`record_temporary_name`] names it.
fn is_record_leftover(name: &str, record: &str) -> bool {
    name.strip_prefix(record)
        .and_then(|rest| rest.strip_prefix('.'))
        .and_then(|rest| rest.strip_suffix(".tmp"))
        .and_then(|id| uuid::Uuid::parse_str(id).ok())
        .is_some_and(|id| record_temporary_name(record, id) == name)
}

/// Checks that `lock` is the push lock of the kind `paths` name.
pub(super) fn held(paths: &RecordPaths, lock: &PushLock) -> Result<(), TargetError> {
    if lock.path == paths.lock {
        Ok(())
    } else {
        Err(TargetError::Invalid {
            reason: format!(
                "the push lock held is {}, not {}",
                lock.path.display(),
                paths.lock.display()
            ),
        })
    }
}

/// Reads one kind's configuration, its derived identity and its state
/// without taking the lock, for a reader that records nothing. Without a
/// configured target the answer is `None`.
///
/// # Errors
///
/// Refuses a record this build cannot use. On an identity mismatch, rereads
/// both records once without taking the lock and validates the new pair.
/// Publication still in flight, or another change during that reread, may
/// leave a mismatch; the refusal then suggests retrying the read.
pub fn read_kind_records(
    paths: &RecordPaths,
    project: &ProjectId,
    kind: CopyKind,
) -> Result<Option<(TargetConfig, ObjectId, Option<TargetState>)>, TargetError> {
    let (config, state) = read_records(
        paths,
        project,
        kind,
        ReadConsistency::RereadMismatchUnlocked,
    )?;
    Ok(config.map(|(config, identity)| (config, identity, state)))
}

/// A kind's usable configuration with its derived identity, and its state.
type Records = (Option<(TargetConfig, ObjectId)>, Option<TargetState>);

#[derive(Clone, Copy)]
enum ReadConsistency {
    Strict,
    RecheckMismatch,
    RereadMismatchUnlocked,
    /// Strict validation of the unlocked retry, with a hint only on mismatch.
    RefuseMismatchWithRetryHint,
}

/// Reads both records of one kind, refusing either when it exists but cannot
/// be used: a configuration `set` would have refused, or a state recorded
/// for another target than the configured one.
fn read_records(
    paths: &RecordPaths,
    project: &ProjectId,
    kind: CopyKind,
    consistency: ReadConsistency,
) -> Result<Records, TargetError> {
    let config = read_record::<TargetConfig>(&paths.config)?;
    #[cfg(test)]
    tests::after_config_read(paths);
    let state = read_record::<TargetState>(&paths.state)?;
    validate_records(paths, project, kind, config, state, consistency)
}

fn validate_records(
    paths: &RecordPaths,
    project: &ProjectId,
    kind: CopyKind,
    config: Option<TargetConfig>,
    state: Option<TargetState>,
    consistency: ReadConsistency,
) -> Result<Records, TargetError> {
    let Some(config) = config else {
        return Ok((None, state));
    };
    if let Some(reason) = config_problem(&config, project, kind) {
        return Err(TargetError::Unreadable {
            path: paths.config.clone(),
            reason: format!("{reason}; `engram backup target set` writes it anew"),
        });
    }
    let identity = config.identity()?;
    if let Some(state) = &state
        && state.target_identity != identity
    {
        if matches!(consistency, ReadConsistency::RereadMismatchUnlocked) {
            // These readers must not lock: restore can already hold the push
            // lock when fetch selects its target. Discard BOTH earlier reads.
            // One fresh pair can recover a completed set, but cannot wait for
            // an in-flight publication or guarantee an atomic snapshot.
            return read_records(
                paths,
                project,
                kind,
                ReadConsistency::RefuseMismatchWithRetryHint,
            );
        }
        if matches!(consistency, ReadConsistency::RecheckMismatch) {
            // Set publishes state before config. It may still hold the lock,
            // or may have completed between our two reads. Discard BOTH old
            // records and reread once under the lock; a lock probe alone would
            // still misdiagnose the latter case. Held-lock callers stay strict.
            match PushLock::try_acquire(paths) {
                Ok(_lock) => {
                    return read_records(paths, project, kind, ReadConsistency::Strict);
                }
                Err(error @ TargetError::PushRunning { .. }) => return Err(error),
                // An unusable lock cannot resolve the mismatch. Keep the
                // original record diagnosis instead of a lock-file I/O error.
                Err(_) => {}
            }
        }
        return Err(TargetError::Unreadable {
            path: paths.state.clone(),
            reason: if matches!(consistency, ReadConsistency::RefuseMismatchWithRetryHint) {
                "it was recorded for another target than the configured one after one reread; a target set may be in progress; retry the read; if the mismatch persists, `engram backup target set` writes both anew"
            } else {
                "it was recorded for another target than the configured one; `engram backup target set` writes both anew"
            }
            .into(),
        });
    }
    if let Some(problem) = state.as_ref().and_then(TargetState::evidence_problem) {
        return Err(TargetError::Unreadable {
            path: paths.state.clone(),
            reason: format!("{problem}; `engram backup target set` writes it anew"),
        });
    }
    Ok((Some((config, identity)), state))
}

/// What makes a configuration one `set` refuses to record, if anything. The
/// same rules decide whether a stored one can be used.
fn config_problem(config: &TargetConfig, project: &ProjectId, kind: CopyKind) -> Option<String> {
    if config.format_version != RECORD_FORMAT_VERSION {
        return Some(format!(
            "its format version {} is not one this build knows",
            config.format_version
        ));
    }
    if config.project != project.0 {
        return Some("it names another project".into());
    }
    if config.kind != kind {
        return Some("it names another kind".into());
    }
    if !Path::new(&config.dir).is_absolute() {
        return Some(format!(
            "--dir must be an absolute path, not {}",
            config.dir
        ));
    }
    if let Some(problem) = statement_problem(
        "--disclosure-authorized-by",
        &config.disclosure_authorized.by,
    ) {
        return Some(problem);
    }
    match (&config.off_host_asserted, config.adapter) {
        (Some(statement), _) => {
            if let Some(problem) = statement_problem("--off-host-asserted-by", &statement.by) {
                return Some(problem);
            }
        }
        (None, AdapterKind::Directory) => {
            return Some(
                "a directory target needs --off-host-asserted-by: the operator's statement that the directory leaves this machine".into(),
            );
        }
    }
    if config.window_hours == 0 {
        return Some("--window-hours must be at least 1".into());
    }
    if config.keep == 0 {
        return Some("--keep must be at least 1".into());
    }
    None
}

fn statement_problem(flag: &str, name: &str) -> Option<String> {
    (name.trim().is_empty() || name.chars().any(char::is_control))
        .then(|| format!("{flag} must name the operator, without control characters"))
}

fn read_record<T: DeserializeOwned>(path: &Path) -> Result<Option<T>, TargetError> {
    match fs::read(path) {
        Ok(bytes) => parse_record(path, &bytes).map(Some),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(TargetError::Unreadable {
            path: path.to_path_buf(),
            reason: format!("it cannot be read: {error}"),
        }),
    }
}

/// Parses a record read from `path`, refusing one of another format version
/// or with fields that do not match its version.
fn parse_record<T: DeserializeOwned>(path: &Path, bytes: &[u8]) -> Result<T, TargetError> {
    let unreadable = |reason: String| TargetError::Unreadable {
        path: path.to_path_buf(),
        reason,
    };
    let value: serde_json::Value = serde_json::from_slice(bytes)
        .map_err(|error| unreadable(format!("it is not JSON: {error}")))?;
    match value
        .get("format_version")
        .and_then(serde_json::Value::as_u64)
    {
        Some(version) if version == u64::from(RECORD_FORMAT_VERSION) => {}
        Some(version) => {
            return Err(unreadable(format!(
                "its format version {version} is not one this build knows; `engram backup target set` writes it anew"
            )));
        }
        None => return Err(unreadable("it has no format version".into())),
    }
    serde_json::from_value(value).map_err(|error| {
        unreadable(format!(
            "its fields do not match its format version: {error}"
        ))
    })
}

/// Replaces `path` whole: a new sibling file is written, synced and closed,
/// then renamed over it.
pub(super) fn write_record<T: Serialize>(path: &Path, record: &T) -> io::Result<()> {
    let mut bytes = serde_json::to_vec_pretty(record).map_err(io::Error::other)?;
    bytes.push(b'\n');
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| io::Error::other("a record path has no file name"))?;
    let temporary = path.with_file_name(record_temporary_name(name, uuid::Uuid::now_v7()));
    let written = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        file.write_all(&bytes)?;
        crate::durability::sync_file(&file)?;
        drop(file);
        fs::rename(&temporary, path)
    })();
    if written.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    written
}

#[cfg(test)]
mod tests;
