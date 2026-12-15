use super::{
    ActorContext, AssuranceLevel, BackupManifest, CONTROL_POLICY_AUTHORITY_SCHEMA_VERSION,
    CONTROL_POLICY_SCHEMA_VERSION, CONTROL_POLICY_STATE_SCHEMA_VERSION, CONTROL_SCHEMA_VERSION,
    CORE_REBUILDABLE_SCHEMA_OBJECTS, CanonicalObject, Connection, ControlPolicy,
    ControlPolicyRecoveryFinding, ControlPolicyRecoveryReport, Duration, HashMap, HashSet,
    HostPathPolicy, IntegrityReport, MAX_CONTROL_POLICY_AUTHORITY_BYTES, MemoryAssertionEvent,
    MemoryHeadProjectionRow, MemoryStatus, MemoryVersion, OBLIGATION_RULE_SET_SCHEMA_VERSION,
    ObjectId, ObligationRuleSet, OpenWriteNeed, OptionalExtension, Path,
    ProjectPolicyAuthorityDecision, ProjectPolicyEpoch, ProjectPolicyOperation, SCHEMA_VERSION,
    SchemaComparison, SchemaDurability, SchemaOwner, Scope, SqliteStore, StoreError,
    TransactionBehavior, Utc, current_schema_definition_issue, derived_project_memory_head_rows_on,
    derived_project_memory_state_rows_on, describe_host_path_policy, different_build_store_error,
    drop_schema_object, enum_name, load_project_memory_head_rows_on, open_sqlite_file, params,
    publish_without_replacing, remove_store_files, require_current_schema_marker, schema_cookie,
    store_sidecars, unique_sibling_path, validate_keyed_project_memory_shape, work,
};

#[cfg(test)]
use super::{
    building_schema_reference, cold_open_rendezvous, fail_cold_schema_after_ddl,
    fail_cold_schema_before_commit,
};

/// Why an open refuses when, twice running, another opener initialized the
/// store between its probe and its write lock: a store is initialized once,
/// so the second time cannot happen; the refusal stops rather than loop.
const COLD_OPEN_RESTART_REFUSAL: &str =
    "the store was initialized by another opener twice while this one opened it; open it again";

/// That refusal, typed at its source as SQLite's busy refusal: a race with
/// another opener is transient, so it is classified as a busy store to open
/// again, never as a corrupt one.
fn cold_open_restart_refusal() -> StoreError {
    StoreError::Sqlite(rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
        Some(COLD_OPEN_RESTART_REFUSAL.into()),
    ))
}

/// What one attempt to open a store found.
enum OpenAttempt {
    /// The store is open, with this active work schema.
    Opened { work_schema_version: i64 },
    /// Another opener initialized the store between this attempt's probe and
    /// its write lock; nothing was written, and the open starts again.
    InitializedMeanwhile,
}

mod lock_wait;
mod note_search_index;
mod open_guard;
mod protocol_retry;
mod restore_copy;
mod store_copy;
mod verification_applicability;
use lock_wait::LockWait;
#[cfg(test)]
pub(crate) use lock_wait::{copy_scope_depth, with_store_lock_wait};
pub(in crate::storage) use lock_wait::{
    in_copy_scope_for, install_copy_deadline_for, saved_ordinary_timeout_for,
    wait_until as wait_for_lock_until,
};
use open_guard::OpenGuard;
#[cfg(test)]
pub(crate) use open_guard::again_while_another_opens;
#[cfg(test)]
pub(crate) use open_guard::overlap as open_lock_overlap;
#[cfg(not(test))]
use protocol_retry::OpenPhase;
use protocol_retry::ProtocolRetry;
#[cfg(test)]
pub(crate) use protocol_retry::{OpenPhase, inject_locking_protocol};
pub use restore_copy::{LiveAuthority, RestoreCopyReport, installed_sidecar_problem};
pub(crate) use store_copy::CopyProbePoint;
pub use store_copy::{CopyInterrupt, VerifiedStoreCopy};

/// Token returned by [`SqliteStore::enter_operation_deadline_wait`] to restore
/// the connection's ordinary busy timeout when the lock guard drops.
pub(crate) struct OperationWaitToken {
    ordinary_timeout: std::time::Duration,
    scope: lock_wait::CopyWaitScope,
}

#[cfg(test)]
thread_local! {
    static IN_MEMORY_TEMPLATE_HITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
mod cold_open_tests;
#[cfg(test)]
mod tests;

impl SqliteStore {
    /// Opens or creates a local database and applies idempotent schema setup
    /// under the running target's conservative path policy. Embedding hosts
    /// and the CLI should prefer [`Self::open_with_host_path_identity`] with
    /// the project root's probed or host-supplied identity.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when SQLite cannot open or initialize the store.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        Self::open_with_host_path_identity(path, Some(HostPathPolicy::host_default()))
    }

    /// Times this connection's profiled statements, with separate summaries
    /// for `BEGIN IMMEDIATE` and `COMMIT`, into the running call's trace.
    /// Only an open inside a traced MCP call registers it; it records a statement
    /// category and its duration, never the statement.
    fn enable_phase_profile(&self) {
        let events = rusqlite::trace::TraceEventCodes::SQLITE_TRACE_PROFILE;
        #[cfg(test)]
        let events = events | rusqlite::trace::TraceEventCodes::SQLITE_TRACE_STMT;
        self.connection
            .trace_v2(events, Some(crate::phase_trace::sql_profile));
    }

    /// Opens a local database without asserting the project root's filesystem
    /// identity: work and memory operations proceed against any persisted
    /// policy, and path-bearing control requests fail closed. Agent-facing services
    /// that do not submit path intents open this way so they cannot disagree with the
    /// resolved policy the host bound.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when SQLite cannot open or initialize the store.
    pub fn open_unresolved(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        let started = crate::phase_trace::start();
        let opened = Self::open_with_host_path_identity(path, None);
        Self::traced_open(started, opened)
    }

    /// Records an open inside a traced MCP call, schema checks included, and
    /// times that connection's statements from then on. Outside a traced
    /// call it does nothing.
    fn traced_open(
        started: Option<std::time::Instant>,
        opened: Result<Self, StoreError>,
    ) -> Result<Self, StoreError> {
        crate::phase_trace::finish(crate::phase_trace::Phase::StoreOpen, started);
        if let Ok(store) = &opened
            && crate::phase_trace::active()
        {
            store.enable_phase_profile();
        }
        opened
    }

    /// Opens an existing current store for advisory reads only. The ordinary
    /// complete schema/policy preflight still applies; initialization and repair
    /// are impossible on this connection. Never cache it as a writable service.
    /// Never retry a refusal with a writable connection. SQLite may recreate
    /// a shared-memory coordination sidecar, but not write database/WAL bytes.
    pub(crate) fn open_existing_read_only(path: &Path) -> Result<Self, StoreError> {
        // A read-only open can wait a minute for a writer, as a writable one can.
        let _warning = crate::operation_time::Warning::start("store read-only open");
        let started = crate::phase_trace::start();
        let opened = Self::open_existing_read_only_untraced(path);
        Self::traced_open(started, opened)
    }

    /// Opens an existing store for inspection against the caller's host path policy.
    ///
    /// # Errors
    /// Returns the read-only open error or a host path policy mismatch.
    pub fn open_read_only_with_host_path_identity(
        path: &Path,
        identity: Option<HostPathPolicy>,
    ) -> Result<Self, StoreError> {
        let store = Self::open_existing_read_only(path)?;
        Self::preflight_host_path_policy(&store.connection, identity)?;
        Ok(store)
    }

    fn open_existing_read_only_untraced(path: &Path) -> Result<Self, StoreError> {
        Self::open_existing_read_only_with(path, ProtocolRetry::UntilWaitEnds)
    }

    fn open_existing_read_only_with(path: &Path, retry: ProtocolRetry) -> Result<Self, StoreError> {
        let connection = Self::open_existing_read_only_connection(path)?;
        connection.pragma_update(None, "query_only", true)?;
        // Inside an operation's deadline the open's waits end at it, as a
        // writable open's do; the store keeps its own wait afterwards.
        let deadline = super::operation_deadline::current();
        let _deadline = deadline.map(|deadline| lock_wait::CopyWaitScope::enter(Some(deadline)));
        let ordinary = lock_wait::store_lock_wait();
        let store = Self::from_connection_with_lock_wait(
            connection,
            None,
            if deadline.is_some() {
                LockWait::CopyDeadline
            } else {
                LockWait::Timeout(ordinary)
            },
            retry,
        )?;
        if deadline.is_some() {
            store.connection.busy_timeout(ordinary)?;
        }
        Ok(store)
    }

    /// A read-only SQLite connection to an existing store file, not yet
    /// admitted. A missing file is an uninitialized store.
    fn open_existing_read_only_connection(path: &Path) -> Result<Connection, StoreError> {
        open_sqlite_file(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(
            |error| {
                // Only a proved absent path is initialization, not permissions,
                // recovery, or another CANTOPEN cause. Never create a directory.
                if matches!(std::fs::metadata(path), Err(ref io) if io.kind() == std::io::ErrorKind::NotFound) {
                    StoreError::StoreNotInitialized
                } else {
                    error
                }
            },
        )
    }

    /// Checks existing-store admission and current policy for host enablement.
    /// Never initializes, repairs, binds paths, or audits work history. This
    /// receipt confers neither full-store health nor execution authority.
    ///
    /// # Errors
    /// Refuses missing stores, incompatible schemas, invalid policy/authority
    /// bindings and a resolved host-path policy that disagrees with the store.
    pub fn readiness(
        path: &Path,
        host_path_policy: Option<HostPathPolicy>,
    ) -> Result<super::StoreReadiness, StoreError> {
        let store = Self::open_existing_read_only(path)?;
        // The open names its own wait. Verifying a long policy history after
        // it is a separate step that can pass ten seconds.
        let _warning = crate::operation_time::Warning::start("store readiness verification");
        let snapshot = store.connection.unchecked_transaction()?;
        Self::preflight_host_path_policy(&snapshot, host_path_policy)?;
        let (policy, active_policy) = Self::load_verified_control_policy(&snapshot)?;
        Self::load_obligation_rule_set_on(&snapshot, &policy.obligation_rule_set)?;
        let acceptance_evaluation = active_policy.acceptance_evaluation.normalized();
        let result = super::StoreReadiness {
            work_schema_version: work::schema_version(&snapshot)?,
            stored_host_path_policy: Self::stored_host_path_policy_on(&snapshot)?,
            control: super::ReadinessControlPolicy {
                schema_version: CONTROL_SCHEMA_VERSION,
                policy: policy.policy_id,
                epoch: policy.epoch.0,
                obligation_rules: policy.obligation_rule_set,
                acceptance_evaluation,
            },
        };
        snapshot.commit()?;
        Ok(result)
    }

    /// Inspects only the control-policy family through a read-only connection.
    ///
    /// This entry point intentionally returns a report rather than a
    /// [`SqliteStore`]. It cannot enable MCP, control, work, grants, schema
    /// initialization, or any other mutation surface, and it never chooses or
    /// rewrites an active policy. Ordinary store open remains fail-closed.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the database cannot be opened read-only or
    /// SQLite cannot enumerate its schema.
    pub fn diagnose_control_policy_recovery(
        path: &Path,
    ) -> Result<ControlPolicyRecoveryReport, StoreError> {
        let _warning = crate::operation_time::Warning::start("control policy recovery read");
        if !path.is_file() {
            return Err(StoreError::InvalidControlProjection(format!(
                "control-policy recovery target {} is not an existing file",
                path.display()
            )));
        }
        let connection = open_sqlite_file(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        connection.busy_timeout(lock_wait::store_lock_wait())?;
        connection.pragma_update(None, "query_only", true)?;
        Self::diagnose_control_policy_records_on(&connection)
    }

    /// Rebuilds declared indexes, triggers, full-text projections, and derived tables.
    /// Project-memory state and restored-work projections are reconstructed from
    /// verified retained state; disposable project-memory advertisement bookkeeping
    /// is recreated empty.
    ///
    /// Ordinary open never invokes this path. The existing store must already
    /// have the exact current durable schema and policy bindings before the
    /// single repair transaction begins. Full integrity verification follows
    /// the rebuild and never rewrites durable state.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the target is absent, durable state is not
    /// current and valid, repair cannot commit, or post-repair verification
    /// fails.
    pub fn repair_rebuildable_projections(path: &Path) -> Result<IntegrityReport, StoreError> {
        Self::repair_rebuildable_projections_with_verify(path, true)
    }

    /// Rebuilds every declared rebuildable projection from durable rows in one
    /// writer transaction. When `verify_all` is `true`, also runs exhaustive
    /// full-store verification before committing; when `false`, skips the
    /// full-store audit (still running the verification-evidence compatibility
    /// census when first establishing the applicability barrier) and reports
    /// the post-repair snapshot directly.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the target is absent, durable state is not
    /// current and valid, restored records cannot be projected, repair cannot
    /// commit, or post-repair verification (when requested) fails.
    pub fn repair_rebuildable_projections_with_verify(
        path: &Path,
        verify_all: bool,
    ) -> Result<IntegrityReport, StoreError> {
        // Covers the open, the writer wait, the rebuild and verification alike.
        let _warning = crate::operation_time::Warning::start("projection repair");
        let connection = Self::open_projection_maintenance(path, false)?;

        let work_schema_version = work::schema_version(&connection)?;
        // Keep repair and optional exhaustive verification in one writer
        // transaction. Owning the connection through `SqliteStore` lets
        // `verify_all` reuse the active snapshot; any error drops the
        // connection and rolls back.
        connection.execute_batch("BEGIN IMMEDIATE;")?;
        let had_verification_barrier = Self::verification_applicability_available_on(&connection)?;
        Self::prepare_core_rebuildable_schema_on(&connection)?;
        // Restored records, restored evidence and observations that cannot be
        // projected are left out and named; the repair still checks everything
        // else when `verify_all` is requested so the refusal is complete.
        let restored_findings = work::repair_rebuildable_schema_on(&connection)?;
        // Native-object reads validate the imported-evidence partition. Work
        // repair must rebuild that partition before durable memory-head reads.
        Self::repair_core_rebuildable_content_on(&connection)?;
        let store = Self {
            connection,
            connection_id: super::next_connection_id(),
            writer_admission: None,
            work_schema_version,
            host_path_policy: None,
        };
        let after = if verify_all {
            store.verify_all()?
        } else {
            let mut report = IntegrityReport::default();
            if !had_verification_barrier {
                let (checked, census_invalid) =
                    super::doctor::collect_verification_evidence_census_on(&store.connection)?;
                report.checked_control_records += checked;
                report.invalid_control_records.extend(census_invalid);
            }
            report.snapshot = Self::read_integrity_snapshot_on(&store.connection, None)?;
            report
        };
        if !restored_findings.is_empty() || !after.is_healthy() {
            // Verification may repeat a semantic failure or report a missing
            // projection for a record already named above. Drop either echo
            // while preserving other, independently labelled findings.
            let named = |label: &String| {
                let record = label.strip_suffix(":missing_projection").unwrap_or(label);
                restored_findings
                    .iter()
                    .any(|finding| finding == label || finding.starts_with(&format!("{record}:")))
            };
            let work_records = restored_findings
                .iter()
                .chain(
                    after
                        .invalid_work_records
                        .iter()
                        .filter(|label| !named(label)),
                )
                .cloned()
                .collect::<Vec<_>>();
            // Dropping the connection without COMMIT rolls back every
            // projection this repair wrote.
            return Err(StoreError::InvalidControlProjection(format!(
                "projection repair refused because verification found {} invalid object(s), {} invalid graph snapshot audit(s), {} invalid control record(s), and {} invalid work record(s); invalid labels: {}",
                after.invalid_objects.len(),
                after.invalid_graph_snapshot_audits.len(),
                after.invalid_control_records.len(),
                work_records.len(),
                after
                    .invalid_objects
                    .iter()
                    .chain(&after.invalid_graph_snapshot_audits)
                    .chain(&after.invalid_control_records)
                    .chain(&work_records)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            )));
        }
        store.connection.execute_batch("COMMIT;")?;
        Ok(after)
    }

    /// The refusal for an obligation rule set the active policy selects but
    /// that does not decode, named with its reason as the doctor names it.
    /// Repair reads that rule set before the doctor runs, so without this the
    /// refusal would not name the record. `None` when the rule set reads, the
    /// policy itself cannot be read, or the failure is not a decoding one.
    fn unreadable_active_rule_set_refusal(connection: &Connection) -> Option<StoreError> {
        let policy = Self::verify_control_policy_history(connection).ok()?;
        let error =
            Self::load_obligation_rule_set_on(connection, &policy.obligation_rule_set).err()?;
        let reason = super::undecodable_record_reason(&error)?;
        Some(StoreError::InvalidControlProjection(format!(
            "projection repair refused because the active policy's obligation rule set does not decode; invalid labels: obligation_rule_set:{}:{reason}",
            policy.obligation_rule_set
        )))
    }

    /// Writes a consistent copy of this store to `path` through SQLite's own
    /// online backup (`VACUUM INTO`), then opens the copy and checks that every
    /// stored record decodes and agrees with its projections. The copy is a full store:
    /// it carries host-private state and private scratch and must be kept where the
    /// store itself may be kept.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the copy cannot be written, opened, or
    /// fails verification; a failed copy is removed.
    pub fn backup_to(&self, path: &Path) -> Result<BackupManifest, StoreError> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).map_err(|error| {
                StoreError::InvalidWork(format!(
                    "cannot create backup directory {}: {error}",
                    parent.display()
                ))
            })?;
        }
        // The copy is written to a path only this invocation knows, verified
        // and hashed there, and then published under the requested name
        // without ever replacing an existing file.
        let staged = unique_sibling_path(path, "backup");
        if let Err(error) = super::sqlite_path::vacuum_into(&self.connection, &staged) {
            let _ = std::fs::remove_file(&staged);
            return Err(error);
        }
        // The staged copy is ours: one ordinary open settles its journal mode
        // so the copy verifies and restores through read-only opens later.
        // Closing that connection folds and removes its log; any sidecar left
        // behind is empty and must not travel with the copy.
        if let Err(error) = Self::open_private_unresolved(&staged) {
            let _ = remove_store_files(&staged);
            return Err(error);
        }
        for sidecar in store_sidecars(&staged) {
            if sidecar.exists()
                && let Err(error) = std::fs::remove_file(&sidecar)
            {
                let _ = remove_store_files(&staged);
                return Err(StoreError::InvalidWork(format!(
                    "cannot remove {}: {error}",
                    sidecar.display()
                )));
            }
        }
        let manifest = match Self::verify_backup(&staged) {
            Ok(manifest) => manifest,
            Err(error) => {
                let _ = std::fs::remove_file(&staged);
                return Err(error);
            }
        };
        if let Err(error) = publish_without_replacing(&staged, path) {
            let _ = std::fs::remove_file(&staged);
            return Err(error);
        }
        Ok(BackupManifest {
            path: path.to_path_buf(),
            ..manifest
        })
    }

    /// Verifies an existing backup file without creating, transforming, or
    /// modifying anything. The file's bytes are fingerprinted first, for the
    /// manifest, then the file is opened read-only and every stored record is
    /// checked to decode and agree with its projections. Only the current store
    /// schema is accepted.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the path is not an existing regular file,
    /// cannot be opened read-only as a current store, or fails verification.
    pub fn verify_backup(path: &Path) -> Result<BackupManifest, StoreError> {
        Self::verify_copy_file(path, None).map(|(manifest, _)| manifest)
    }

    /// Checks one copy file as [`Self::verify_backup`] describes and returns
    /// the immutable store it was checked through, so the caller can read
    /// more from exactly those bytes. `interrupt` bounds the hashing and
    /// every SQLite step of the check.
    fn verify_copy_file(
        path: &Path,
        interrupt: Option<&CopyInterrupt>,
    ) -> Result<(BackupManifest, Self), StoreError> {
        Self::verify_copy_file_with_hash(path, interrupt, None)
    }

    fn verify_copy_file_with_hash(
        path: &Path,
        interrupt: Option<&CopyInterrupt>,
        hashed: Option<(String, u64)>,
    ) -> Result<(BackupManifest, Self), StoreError> {
        Self::require_copy_file(path)?;
        // A backup is one self-contained file. Log sidecars beside it mean it
        // was opened read-write after it was written, so its main file may
        // not hold everything; refuse rather than verify a stale picture.
        for sidecar in store_sidecars(path) {
            if sidecar.exists() {
                return Err(StoreError::InvalidWork(format!(
                    "backup {} has a log sidecar {}; it was opened after it was written",
                    path.display(),
                    sidecar.display()
                )));
            }
        }
        Self::verify_copy_bytes_with_hash(path, interrupt, hashed)
    }

    /// The SHA-256, in lowercase hex, and the length of the file at `path`,
    /// read in chunks with `interrupt` checked between them.
    pub(super) fn hash_copy_file(
        path: &Path,
        interrupt: Option<&CopyInterrupt>,
    ) -> Result<(String, u64), StoreError> {
        let unreadable = |source: std::io::Error| super::sqlite_path::file_io_error(path, source);
        let mut file = std::fs::File::open(path).map_err(unreadable)?;
        let mut digest = <sha2::Sha256 as sha2::Digest>::new();
        let mut buffer = vec![0_u8; 1 << 20];
        let mut file_bytes = 0_u64;
        loop {
            if interrupt.is_some_and(CopyInterrupt::hash_chunk_expired) {
                return Err(StoreError::InvalidWork(format!(
                    "the check of {} passed its deadline",
                    path.display()
                )));
            }
            let read = match std::io::Read::read(&mut file, &mut buffer) {
                Ok(read) => read,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(unreadable(error)),
            };
            if read == 0 {
                break;
            }
            sha2::Digest::update(&mut digest, &buffer[..read]);
            file_bytes += read as u64;
        }
        drop(file);
        Ok((format!("{:x}", sha2::Digest::finalize(digest)), file_bytes))
    }

    fn require_copy_file(path: &Path) -> Result<(), StoreError> {
        let metadata = std::fs::metadata(path).map_err(|source| {
            if source.kind() == std::io::ErrorKind::NotFound {
                StoreError::InvalidWork(format!(
                    "backup {} is not an existing file",
                    path.display()
                ))
            } else {
                super::sqlite_path::file_io_error(path, source)
            }
        })?;
        if !metadata.is_file() {
            return Err(StoreError::InvalidWork(format!(
                "backup {} is not a regular file",
                path.display()
            )));
        }
        Ok(())
    }

    /// Hashes the file at `path` and checks the store its bytes hold, opened
    /// immutable, so only the main file is read.
    fn verify_copy_bytes(
        path: &Path,
        interrupt: Option<&CopyInterrupt>,
    ) -> Result<(BackupManifest, Self), StoreError> {
        Self::verify_copy_bytes_with_hash(path, interrupt, None)
    }

    fn verify_copy_bytes_with_hash(
        path: &Path,
        interrupt: Option<&CopyInterrupt>,
        hashed: Option<(String, u64)>,
    ) -> Result<(BackupManifest, Self), StoreError> {
        let (file_sha256, file_bytes) = match hashed {
            Some(hashed) => hashed,
            None => Self::hash_copy_file(path, interrupt)?,
        };
        // `immutable=1` reads exactly the hashed bytes: no shared-memory or log
        // file is consulted or created, so a read-only directory works too.
        let connection = super::sqlite_path::open_immutable(path)?;
        if let Some(interrupt) = interrupt {
            interrupt.install(&connection, CopyProbePoint::Admit)?;
        }
        // A backup's verification never starts again: an immutable open never
        // reads a write-ahead log, and a copy runs under its own deadline.
        let store = Self::from_connection_with_lock_wait(
            connection,
            None,
            LockWait::Timeout(lock_wait::store_lock_wait()),
            ProtocolRetry::Never,
        )?;
        if let Some(interrupt) = interrupt {
            interrupt.install(&store.connection, CopyProbePoint::Scan)?;
        }
        let report = store.verify_all()?;
        if !report.is_healthy() {
            return Err(StoreError::InvalidWork(format!(
                "backup {} failed verification: {} object(s), {} graph snapshot audit(s), {} control record(s), {} work record(s) invalid",
                path.display(),
                report.invalid_objects.len(),
                report.invalid_graph_snapshot_audits.len(),
                report.invalid_control_records.len(),
                report.invalid_work_records.len()
            )));
        }
        let manifest = BackupManifest {
            path: path.to_path_buf(),
            file_sha256,
            file_bytes,
            checked_objects: report.checked_objects,
            checked_control_records: report.checked_control_records,
            checked_work_records: report.checked_work_records,
            created_at: Utc::now(),
        };
        Ok((manifest, store))
    }

    /// Opens or creates a local database with the project root's resolved
    /// filesystem identity, probed or host-supplied, or `None` when it could
    /// not be resolved. The first resolved opener persists the policy; later
    /// resolved openers must present the same one.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when SQLite cannot open or initialize the store
    /// or the persisted policy differs from the resolved one.
    pub fn open_with_host_path_identity(
        path: impl AsRef<Path>,
        identity: Option<HostPathPolicy>,
    ) -> Result<Self, StoreError> {
        Self::open_path_with_identity(path.as_ref(), identity, ProtocolRetry::UntilWaitEnds)
    }

    /// Opens a store as [`Self::open_with_host_path_identity`] does, for a
    /// control host's call, which its host bounds by a deadline. After
    /// SQLite's locking-protocol refusal the open starts again while the
    /// call's allowance lasts, as an ordinary open does for its minute. Once
    /// the allowance has ended, the refusal names its phase and is classified
    /// as a busy store; the host opens again on a later call.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when SQLite cannot open or initialize the store
    /// or the persisted policy differs from the resolved one.
    pub(crate) fn open_for_control_host(
        path: impl AsRef<Path>,
        identity: Option<HostPathPolicy>,
    ) -> Result<Self, StoreError> {
        Self::open_path_with_identity(path.as_ref(), identity, ProtocolRetry::UntilWaitEnds)
    }

    /// Opens a store file only this process can reach, such as a staged
    /// copy or import under a name it just made up, as
    /// [`Self::open_unresolved`] does but without the store's open lock: no
    /// other opener can race it, and a lock file would be left beside a file
    /// that is about to be published or removed.
    pub(crate) fn open_private_unresolved(path: &Path) -> Result<Self, StoreError> {
        let connection = open_sqlite_file(path, rusqlite::OpenFlags::default())?;
        Self::from_connection_with_lock_wait(
            connection,
            None,
            LockWait::Timeout(lock_wait::store_lock_wait()),
            ProtocolRetry::UntilWaitEnds,
        )
    }

    fn open_path_with_identity(
        path: &Path,
        identity: Option<HostPathPolicy>,
        retry: ProtocolRetry,
    ) -> Result<Self, StoreError> {
        crate::phase_trace::control::enter(
            crate::phase_trace::control::ControlPhase::ConnectionOpen,
        );
        let ordinary = lock_wait::store_lock_wait();
        // Inside a control allowance, such as a control host's startup, every
        // lock wait of the open, for the open lock, each statement and each
        // retry, ends when the allowance does: the clock-read wait a copy uses
        // keeps that one expiry, so a busy store is refused while the host
        // still waits for the answer. Inside an operation's deadline, such as
        // an evaluation's, the open's waits end at that deadline, so the open
        // and the operation's later write share one budget.
        let expiry = super::operation_deadline::earliest(
            super::control_runtime::request_budget::expiry(),
            super::operation_deadline::current(),
        );
        // An open can wait a minute for another opener or writer. It is its
        // own operation, named even inside a control startup or request.
        let _warning = crate::operation_time::Warning::start("store open");
        let _expiry = expiry.map(|expiry| lock_wait::CopyWaitScope::enter(Some(expiry)));
        let lock_wait = if expiry.is_some() {
            LockWait::CopyDeadline
        } else {
            LockWait::Timeout(ordinary)
        };
        // Before SQLite opens the file: see `open_guard`.
        let mut guard = OpenGuard::acquire(path, lock_wait)?;
        let connection = open_sqlite_file(path, rusqlite::OpenFlags::default())?;
        // A traced control process notes when each BEGIN IMMEDIATE and
        // COMMIT starts and how long it ran, from its first statement on.
        if crate::phase_trace::control::active() {
            connection.trace_v2(
                rusqlite::trace::TraceEventCodes::SQLITE_TRACE_STMT
                    | rusqlite::trace::TraceEventCodes::SQLITE_TRACE_PROFILE,
                Some(crate::phase_trace::control::sql_event),
            );
        }
        let store = Self::admit(connection, identity, lock_wait, retry, &mut guard)?;
        if expiry.is_some() {
            // The allowance bounded the open; the store keeps its own wait.
            store.connection.busy_timeout(ordinary)?;
        }
        Ok(store)
    }

    /// Bounds SQLite lock waits on this already-open connection to the active
    /// operation's deadline; pass the returned token to
    /// [`Self::leave_operation_deadline_wait`] before releasing the connection.
    pub(crate) fn enter_operation_deadline_wait(
        &self,
    ) -> Result<Option<OperationWaitToken>, StoreError> {
        let Some(deadline) = crate::storage::operation_deadline::current() else {
            return Ok(None);
        };
        let pragma_timeout = std::time::Duration::from_millis(u64::from(
            self.connection
                .query_row("PRAGMA busy_timeout", [], |row| row.get::<_, u32>(0))?,
        ));
        let ordinary_timeout =
            lock_wait::saved_ordinary_timeout_for(self.connection_id).unwrap_or(pragma_timeout);
        let scope = lock_wait::wait_until_saving_timeout(
            &self.connection,
            self.connection_id,
            deadline,
            ordinary_timeout,
        )?;
        Ok(Some(OperationWaitToken {
            ordinary_timeout,
            scope,
        }))
    }

    /// Restores the connection's ordinary busy timeout when no enclosing
    /// clock-read wait scope remains for this connection.
    pub(crate) fn leave_operation_deadline_wait(&self, token: OperationWaitToken) {
        let OperationWaitToken {
            ordinary_timeout,
            scope,
        } = token;
        drop(scope);
        if !lock_wait::in_copy_scope_for(self.connection_id) {
            let _ = self.connection.busy_timeout(ordinary_timeout);
        }
    }

    /// Current `PRAGMA busy_timeout` in milliseconds on this connection.
    #[cfg(test)]
    pub(crate) fn busy_timeout_ms(&self) -> Result<u32, StoreError> {
        Ok(self
            .connection
            .query_row("PRAGMA busy_timeout", [], |row| row.get::<_, u32>(0))?)
    }

    /// The filesystem identity this opener resolved, if any.
    #[must_use]
    pub const fn host_path_identity(&self) -> Option<HostPathPolicy> {
        self.host_path_policy
    }

    /// Active local-work projection schema verified when this store opened.
    #[must_use]
    pub const fn work_schema_version(&self) -> i64 {
        self.work_schema_version
    }

    /// Reads the policy persisted by the first resolved opener, if any.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the policy row cannot be read.
    pub fn stored_host_path_policy(&self) -> Result<Option<HostPathPolicy>, StoreError> {
        Self::stored_host_path_policy_on(&self.connection)
    }

    fn stored_host_path_policy_on(
        connection: &Connection,
    ) -> Result<Option<HostPathPolicy>, StoreError> {
        if !Self::sqlite_table_exists(connection, "control_host_path_policy")? {
            return Ok(None);
        }
        Ok(connection
            .query_row(
                "SELECT case_fold_paths, windows_alias_rules
                 FROM control_host_path_policy WHERE singleton = 1",
                [],
                |row| {
                    Ok(HostPathPolicy {
                        case_fold_paths: row.get::<_, bool>(0)?,
                        windows_alias_rules: row.get::<_, bool>(1)?,
                    })
                },
            )
            .optional()?)
    }

    /// The policy that normalizes one resource intent: logical subjects never
    /// need one, path subjects need the resolved identity.
    #[cfg(test)]
    pub(super) fn path_policy_for(
        &self,
        subject: &crate::domain::ResourceSubject,
    ) -> Result<HostPathPolicy, StoreError> {
        match subject {
            crate::domain::ResourceSubject::Logical { .. } => Ok(HostPathPolicy {
                case_fold_paths: false,
                windows_alias_rules: false,
            }),
            crate::domain::ResourceSubject::Path { .. } => self
                .host_path_policy
                .ok_or(StoreError::HostPathIdentityUnresolved),
        }
    }

    /// Opens a store with an explicit embedding-host filesystem identity policy.
    ///
    /// The first opener persists the policy. Later openers must present the
    /// same policy so resource intent identities cannot drift between hosts.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when initialization fails or the stored policy differs.
    pub fn open_with_host_path_policy(
        path: impl AsRef<Path>,
        policy: HostPathPolicy,
    ) -> Result<Self, StoreError> {
        Self::open_with_host_path_identity(path, Some(policy))
    }

    /// Creates an isolated store for tests or ephemeral runs under the running
    /// target's conservative path policy.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when SQLite cannot initialize the schema.
    pub fn open_in_memory() -> Result<Self, StoreError> {
        Self::open_in_memory_with_host_path_identity(Some(HostPathPolicy::host_default()))
    }

    /// Creates an isolated store with an explicit or unresolved filesystem
    /// identity.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when SQLite cannot initialize the schema.
    pub fn open_in_memory_with_host_path_identity(
        identity: Option<HostPathPolicy>,
    ) -> Result<Self, StoreError> {
        #[cfg(test)]
        if !Self::has_in_memory_open_hooks() {
            return Self::open_in_memory_from_template(identity);
        }
        Self::open_in_memory_cold(identity)
    }

    fn open_in_memory_cold(identity: Option<HostPathPolicy>) -> Result<Self, StoreError> {
        #[cfg(test)]
        super::IN_MEMORY_COLD_OPEN_COUNT.set(super::IN_MEMORY_COLD_OPEN_COUNT.get() + 1);
        let connection = Connection::open_in_memory()?;
        #[cfg(test)]
        super::work_cost::sqlite::install(&connection);
        Self::from_connection(connection, identity)
    }

    #[cfg(test)]
    fn has_in_memory_open_hooks() -> bool {
        building_schema_reference()
            || super::copy_trace::recording()
            || super::has_cold_open_test_hooks()
            || super::work_cost::sqlite::is_active()
            || crate::phase_trace::active()
            || crate::phase_trace::control::active()
            || protocol_retry::has_injected()
            || super::operation_deadline::current().is_some()
            || super::control_runtime::request_budget::expiry().is_some()
    }

    #[cfg(test)]
    const fn in_memory_template_slot(identity: Option<HostPathPolicy>) -> usize {
        match identity {
            None => 0,
            Some(HostPathPolicy {
                case_fold_paths: false,
                windows_alias_rules: false,
            }) => 1,
            Some(HostPathPolicy {
                case_fold_paths: false,
                windows_alias_rules: true,
            }) => 2,
            Some(HostPathPolicy {
                case_fold_paths: true,
                windows_alias_rules: false,
            }) => 3,
            Some(HostPathPolicy {
                case_fold_paths: true,
                windows_alias_rules: true,
            }) => 4,
        }
    }

    #[cfg(test)]
    fn in_memory_template_hits() -> usize {
        IN_MEMORY_TEMPLATE_HITS.with(std::cell::Cell::get)
    }

    #[cfg(test)]
    fn open_in_memory_from_template(identity: Option<HostPathPolicy>) -> Result<Self, StoreError> {
        static TEMPLATES: [std::sync::OnceLock<Vec<u8>>; 5] =
            [const { std::sync::OnceLock::new() }; 5];
        IN_MEMORY_TEMPLATE_HITS.with(|hits| hits.set(hits.get() + 1));
        let slot = &TEMPLATES[Self::in_memory_template_slot(identity)];
        let template = if let Some(bytes) = slot.get() {
            bytes.as_slice()
        } else {
            let guard = super::enter_schema_reference_build_guard()?;
            let seed = Self::open_in_memory_cold(identity)?;
            // Strip minted initial policy/authority records before caching the
            // schema image so every cloned in-memory store mints its own
            // distinct policy and authority ObjectIds and timestamp.
            seed.connection.execute_batch(
                "DELETE FROM control_policy_state;
                 DELETE FROM control_policy_versions;
                 DELETE FROM objects;",
            )?;
            let bytes = seed.connection.serialize(rusqlite::MAIN_DB)?.to_vec();
            drop(seed);
            drop(guard);
            let _ = slot.set(bytes);
            slot.get()
                .ok_or_else(|| {
                    StoreError::InvalidControlProjection(
                        "in-memory store template was not initialized".into(),
                    )
                })?
                .as_slice()
        };
        let mut connection = Connection::open_in_memory()?;
        let mut cursor = std::io::Cursor::new(template);
        connection.deserialize_read_exact(rusqlite::MAIN_DB, &mut cursor, template.len(), false)?;
        LockWait::Timeout(lock_wait::store_lock_wait()).install(&connection)?;
        connection.execute_batch("PRAGMA foreign_keys = ON;")?;
        connection.pragma_update(Some("main"), "cache_size", -32_768_i64)?;
        connection.execute_batch(crate::durability::sqlite_synchronous_normal())?;
        connection.execute_batch("BEGIN IMMEDIATE;")?;
        Self::initialize_control_policy_on(&connection)?;
        connection.execute_batch("COMMIT;")?;
        super::work_cost::sqlite::install(&connection);
        Ok(Self {
            connection,
            connection_id: super::next_connection_id(),
            writer_admission: None,
            work_schema_version: crate::schema::WORK_SCHEMA_VERSION,
            host_path_policy: identity,
        })
    }

    fn from_connection(
        connection: Connection,
        host_path_policy: Option<HostPathPolicy>,
    ) -> Result<Self, StoreError> {
        Self::from_connection_with_lock_wait(
            connection,
            host_path_policy,
            LockWait::Timeout(lock_wait::store_lock_wait()),
            ProtocolRetry::UntilWaitEnds,
        )
    }

    /// Opens the store on `connection`, waiting for locks as `lock_wait`
    /// says. Openers of a new store decide that it
    /// is new before they take its write lock, so one may find under the lock
    /// that another has initialized it meanwhile; that opener starts again
    /// once, from the top, against the initialized store. An attempt ended by
    /// SQLite's locking-protocol refusal also starts again from the top, until
    /// the lock wait ends when `retry` allows it; the two allowances are
    /// separate.
    fn from_connection_with_lock_wait(
        connection: Connection,
        host_path_policy: Option<HostPathPolicy>,
        lock_wait: LockWait,
        retry: ProtocolRetry,
    ) -> Result<Self, StoreError> {
        Self::admit(
            connection,
            host_path_policy,
            lock_wait,
            retry,
            &mut OpenGuard::none(),
        )
    }

    /// [`Self::from_connection_with_lock_wait`] for a writable open that
    /// holds its store's open lock in `guard`; the open releases it once the
    /// store is in write-ahead-log mode and initialized.
    fn admit(
        mut connection: Connection,
        host_path_policy: Option<HostPathPolicy>,
        lock_wait: LockWait,
        retry: ProtocolRetry,
        guard: &mut OpenGuard,
    ) -> Result<Self, StoreError> {
        #[cfg(test)]
        super::copy_trace::admission_entered();
        let mut restarted = false;
        // Where the refusal ended the first attempt, once the open retried.
        let mut retried_after: Option<OpenPhase> = None;
        // SQLite's internal WAL-index recovery retry (`walTryBeginRead`) sleeps
        // outside the busy handler (~10 s worst case) if entered before expiry;
        // re-entering the open loop is gated by `retry_until` on the shared
        // deadline clock.
        let retry_until = match retry {
            ProtocolRetry::UntilWaitEnds => {
                lock_wait.retry_limit(crate::storage::operation_deadline::now())
            }
            ProtocolRetry::Never => None,
        };
        loop {
            let mut phase = OpenPhase::ProbeSnapshot;
            let attempt = Self::open_attempt(
                &mut connection,
                &mut phase,
                host_path_policy,
                lock_wait,
                guard,
            );
            #[cfg(test)]
            if let Err(error) = &attempt {
                super::copy_trace::mark(|| {
                    format!(
                        "open: admission error produced: {} (in {})",
                        super::copy_trace::store_error(error),
                        phase.label()
                    )
                });
            }
            match attempt {
                Ok(OpenAttempt::Opened {
                    work_schema_version,
                }) => {
                    return Ok(Self {
                        connection,
                        connection_id: super::next_connection_id(),
                        writer_admission: None,
                        work_schema_version,
                        host_path_policy,
                    });
                }
                Ok(OpenAttempt::InitializedMeanwhile) if restarted => {
                    return Err(cold_open_restart_refusal());
                }
                Ok(OpenAttempt::InitializedMeanwhile) => restarted = true,
                Err(error) if protocol_retry::is_locking_protocol(&error) => {
                    protocol_retry::end_attempt(&connection, phase)?;
                    if retry_until
                        .is_none_or(|until| crate::storage::operation_deadline::now() >= until)
                    {
                        #[cfg(test)]
                        super::copy_trace::dispose(connection, "open admission failure");
                        return Err(protocol_retry::locking_protocol_refusal(
                            phase,
                            retried_after,
                        ));
                    }
                    retried_after = retried_after.or(Some(phase));
                }
                // Dropping the connection ends any transaction the attempt
                // began.
                Err(error) => {
                    #[cfg(test)]
                    super::copy_trace::dispose(connection, "open admission failure");
                    return Err(error);
                }
            }
        }
    }

    #[allow(
        clippy::if_not_else,
        clippy::too_many_lines,
        reason = "the cold-schema branch stays adjacent to the complete idempotent DDL for auditability"
    )]
    fn open_attempt(
        connection: &mut Connection,
        phase: &mut OpenPhase,
        host_path_policy: Option<HostPathPolicy>,
        lock_wait: LockWait,
        guard: &mut OpenGuard,
    ) -> Result<OpenAttempt, StoreError> {
        use crate::phase_trace::control::{ControlPhase, enter};
        enter(ControlPhase::SchemaCheck);
        lock_wait.install(connection)?;
        #[cfg(test)]
        super::copy_trace::mark(|| format!("open: lock wait {lock_wait:?} set"));
        let read_only = connection.is_readonly("main")?;
        // Every probe below reads one snapshot, so another opener committing
        // a new store meanwhile cannot make two of them disagree. An error
        // ends the read: the caller rolls it back or drops the connection.
        connection.execute_batch("BEGIN DEFERRED;")?;
        #[cfg(test)]
        super::copy_trace::mark(|| "open: read transaction begun".into());
        let store_has_schema = Self::sqlite_user_schema_exists(connection);
        #[cfg(test)]
        super::copy_trace::mark(|| {
            format!(
                "open: first read {}",
                super::copy_trace::outcome(&store_has_schema)
            )
        });
        let store_has_schema = store_has_schema?;
        protocol_retry::enter_phase(phase, OpenPhase::ProbeSnapshot)?;
        if read_only && !store_has_schema {
            return Err(StoreError::StoreNotInitialized);
        }
        let core_store_exists = Self::sqlite_table_exists(connection, "objects")?;
        if store_has_schema && !core_store_exists {
            return Err(different_build_store_error());
        }
        let actual_schema = if core_store_exists {
            Some(SchemaComparison::read(connection)?)
        } else {
            None
        };
        if let Some(actual) = &actual_schema
            && actual
                .issue(SchemaOwner::Core, SchemaDurability::Durable)
                .is_some()
        {
            return Err(different_build_store_error());
        }
        work::preflight_schema_with_comparison(
            connection,
            !store_has_schema,
            actual_schema.as_ref(),
        )?;
        if Self::sqlite_table_exists(connection, "control_changes")? {
            Self::require_task_local_cursor_schema(connection)?;
        }
        enter(ControlPhase::HostPathPolicy);
        Self::preflight_host_path_policy(connection, host_path_policy)?;
        enter(ControlPhase::PolicyHistoryVerify);
        Self::preflight_control_policy_schema(connection)?;
        let control_policy_preexisted = Self::control_policy_preexisted(connection)?;
        enter(ControlPhase::SchemaInit);
        let core_rebuildable_issue = actual_schema
            .as_ref()
            .and_then(|actual| actual.issue(SchemaOwner::Core, SchemaDurability::Rebuildable));
        let core_schema_complete = if core_store_exists && core_rebuildable_issue.is_none() {
            connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM control_policy_state WHERE singleton = 1)",
                [],
                |row| row.get::<_, bool>(0),
            )?
        } else {
            false
        };
        if core_store_exists && !core_schema_complete {
            let issue = core_rebuildable_issue
                .unwrap_or_else(|| "the current schema inventory is incomplete".into());
            return Err(StoreError::InvalidControlProjection(format!(
                "{}{issue}; run `engram doctor --repair-projections` explicitly",
                super::schema_diagnostics::CORE_PROJECTION_REFUSAL_PREFIX
            )));
        }
        // Refuse damaged projections before changing journal mode or binding
        // a host. Only reuse an exact match from this attempt's snapshot.
        let matched_cookie = match &actual_schema {
            Some(SchemaComparison::Current) => Some(schema_cookie(connection)?),
            Some(actual) => {
                work::require_work_projections(actual)?;
                None
            }
            None => None,
        };
        // The snapshot ends before the connection settings, which do not
        // apply inside a transaction, and before any write lock.
        connection.execute_batch("COMMIT;")?;
        protocol_retry::enter_phase(phase, OpenPhase::ConnectionSettings)?;
        connection.execute_batch("PRAGMA foreign_keys = ON;")?;
        // Raise SQLite's 2 MiB default cache to 32 MiB so multi-GB stores do
        // not evict hot B-tree pages on every read; mmap_size stays untouched
        // so damaged-file I/O errors remain catchable.
        connection.pragma_update(Some("main"), "cache_size", -32_768_i64)?;
        connection.execute_batch(crate::durability::sqlite_synchronous_normal())?;
        if !read_only {
            Self::use_write_ahead_log(connection, phase, lock_wait)?;
        }
        if core_schema_complete {
            // In write-ahead-log mode with its schema: the rest of the open
            // waits on SQLite's own locks, not on other openers.
            guard.release();
        }
        if !read_only && !core_schema_complete {
            #[cfg(test)]
            if !building_schema_reference() {
                cold_open_rendezvous();
            }
            if lock_wait == LockWait::CopyDeadline
                && lock_wait
                    .retry_limit(crate::storage::operation_deadline::now())
                    .is_some_and(|limit| crate::storage::operation_deadline::now() >= limit)
            {
                return Err(rusqlite::Error::SqliteFailure(
                    rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
                    Some("store open deadline passed before cold initialization".into()),
                )
                .into());
            }
            *phase = OpenPhase::ColdInitialization;
            connection.execute_batch("BEGIN IMMEDIATE;")?;
            // The probes above ran before this lock; another opener may have
            // initialized the store since. Every check then runs again on
            // what it committed.
            if Self::sqlite_user_schema_exists(connection)? {
                connection.execute_batch("ROLLBACK;")?;
                return Ok(OpenAttempt::InitializedMeanwhile);
            }
            // `project_context_revisions` and `agent_context_revisions` once
            // fenced the turn grant's context packet. Nothing reads or updates
            // them now. They stay, with any rows a store already holds, only
            // so the schema is unchanged until the next planned migration
            // drops them.
            connection.execute_batch(
                "CREATE TABLE IF NOT EXISTS objects (
                 object_id TEXT PRIMARY KEY,
                 object_kind TEXT NOT NULL,
                 canonical_json BLOB NOT NULL,
                 created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
             ) STRICT;
             CREATE VIRTUAL TABLE IF NOT EXISTS object_fts USING fts5(
                 object_id UNINDEXED,
                 title,
                 body
             );
             CREATE INDEX IF NOT EXISTS objects_memory_assertion_version
                 ON objects(json_extract(canonical_json, '$.version'))
                 WHERE object_kind = 'memory_assertion_event';
             CREATE UNIQUE INDEX IF NOT EXISTS objects_project_memory_root
                 ON objects (
                     json_extract(canonical_json, '$.scope.project'),
                     json_extract(canonical_json, '$.project_key')
                 )
                 WHERE object_kind = 'memory_version'
                   AND json_extract(canonical_json, '$.scope.kind') = 'project'
                   AND json_type(canonical_json, '$.project_key') = 'text'
                   AND json_array_length(canonical_json, '$.parents') = 0;
             CREATE INDEX IF NOT EXISTS objects_project_memory_key
                 ON objects(
                     json_extract(canonical_json, '$.scope.project'),
                     json_extract(canonical_json, '$.project_key')
                 )
                 WHERE object_kind = 'memory_version'
                   AND json_extract(canonical_json, '$.scope.kind') = 'project'
                   AND json_type(canonical_json, '$.project_key') = 'text';
             CREATE INDEX IF NOT EXISTS objects_graph_snapshot_audit
                 ON objects(
                     json_extract(canonical_json, '$.project_id'),
                     json_extract(canonical_json, '$.attempt_id'),
                     object_id
                 )
                 WHERE object_kind = 'work_graph_snapshot_saved';
             CREATE INDEX IF NOT EXISTS objects_graph_snapshot_load_audit
                 ON objects(
                     json_extract(canonical_json, '$.project_id'),
                     json_extract(canonical_json, '$.attempt_id'),
                     object_id
                 )
                 WHERE object_kind = 'work_graph_snapshot_loaded';
             CREATE TABLE IF NOT EXISTS memory_heads (
                 memory_id TEXT PRIMARY KEY,
                 version_id TEXT NOT NULL REFERENCES objects(object_id),
                 assertion_id TEXT NOT NULL REFERENCES objects(object_id),
                 schema_version INTEGER NOT NULL,
                 status TEXT NOT NULL,
                 scope_kind TEXT NOT NULL,
                 project_id TEXT NOT NULL,
                 task_id TEXT,
                 work_id TEXT,
                 agent_id TEXT,
                 memory_kind TEXT NOT NULL,
                 authority TEXT NOT NULL,
                 delivery TEXT NOT NULL,
                 sensitivity TEXT NOT NULL,
                 title TEXT NOT NULL,
                 body TEXT NOT NULL,
                 created_at_ms INTEGER NOT NULL
             ) STRICT;
             CREATE INDEX IF NOT EXISTS memory_heads_scope
                 ON memory_heads(project_id, task_id, work_id, agent_id, status);
             CREATE TABLE IF NOT EXISTS note_intents (
                 idempotency_key TEXT PRIMARY KEY,
                 request_hash TEXT NOT NULL,
                 receipt_json BLOB NOT NULL
             ) STRICT;
             CREATE TABLE IF NOT EXISTS project_context_revisions (
                 project_id TEXT PRIMARY KEY,
                 revision INTEGER NOT NULL CHECK(revision >= 0)
             ) STRICT;
             CREATE TABLE IF NOT EXISTS agent_context_revisions (
                 project_id TEXT NOT NULL,
                 agent_id TEXT NOT NULL,
                 revision INTEGER NOT NULL CHECK(revision >= 0),
                 PRIMARY KEY(project_id, agent_id)
             ) STRICT;
             CREATE TABLE IF NOT EXISTS project_memory_advertisements (
                 project_id TEXT NOT NULL,
                 session_id TEXT NOT NULL,
                 context_generation_digest TEXT,
                 memory_position INTEGER NOT NULL CHECK(memory_position >= 0),
                 PRIMARY KEY(project_id, session_id)
             ) STRICT;
             CREATE TABLE IF NOT EXISTS project_memory_state (
                 project_id TEXT PRIMARY KEY,
                 active_count INTEGER NOT NULL CHECK(active_count >= 0),
                 change_position INTEGER NOT NULL CHECK(change_position >= 0)
             ) STRICT;
             CREATE TABLE IF NOT EXISTS control_anchors (
                 task_id TEXT PRIMARY KEY,
                 project_id TEXT NOT NULL,
                 external_ref TEXT NOT NULL,
                 title TEXT NOT NULL,
                 admission_epoch INTEGER NOT NULL DEFAULT 1,
                 UNIQUE(project_id, external_ref)
             ) STRICT;
              CREATE TABLE IF NOT EXISTS control_changes (
                  sequence INTEGER PRIMARY KEY AUTOINCREMENT,
                  task_id TEXT NOT NULL,
                  task_cursor INTEGER NOT NULL CHECK(task_cursor > 0),
                  object_kind TEXT NOT NULL,
                  object_id TEXT NOT NULL REFERENCES objects(object_id),
                  UNIQUE(task_id, task_cursor),
                  UNIQUE(task_id, object_id)
              ) STRICT;
             CREATE TABLE IF NOT EXISTS control_policy_state (
                 singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
                 schema_version INTEGER NOT NULL,
                 policy_epoch INTEGER NOT NULL,
                 policy_id TEXT REFERENCES objects(object_id)
             ) STRICT;
             CREATE TABLE IF NOT EXISTS control_policy_versions (
                 policy_id TEXT PRIMARY KEY REFERENCES objects(object_id),
                 policy_epoch INTEGER NOT NULL UNIQUE CHECK(policy_epoch > 0),
                 authority_id TEXT NOT NULL REFERENCES objects(object_id),
                 policy_json BLOB NOT NULL
             ) STRICT;
             CREATE TABLE IF NOT EXISTS control_policy_operation_results (
                 sequence INTEGER PRIMARY KEY AUTOINCREMENT,
                 operation TEXT NOT NULL,
                 idempotency_key TEXT NOT NULL,
                 intent_hash TEXT NOT NULL,
                 intent_json BLOB NOT NULL,
                 result_json BLOB NOT NULL,
                 created_at_ms INTEGER NOT NULL,
                 UNIQUE(operation, idempotency_key)
             ) STRICT;
             CREATE TABLE IF NOT EXISTS control_connections (
                 session_id TEXT PRIMARY KEY,
                 connection_token TEXT NOT NULL,
                 opened_at_ms INTEGER NOT NULL
             ) STRICT;
             CREATE TABLE IF NOT EXISTS control_host_path_policy (
                 singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
                 case_fold_paths INTEGER NOT NULL CHECK(case_fold_paths IN (0, 1)),
                 windows_alias_rules INTEGER NOT NULL CHECK(windows_alias_rules IN (0, 1))
             ) STRICT;
             CREATE TABLE IF NOT EXISTS control_operation_results (
                 sequence INTEGER PRIMARY KEY AUTOINCREMENT,
                 session_id TEXT NOT NULL,
                 operation TEXT NOT NULL,
                 idempotency_key TEXT NOT NULL,
                 intent_hash TEXT NOT NULL,
                 intent_json BLOB NOT NULL,
                 result_json BLOB NOT NULL,
                 created_at_ms INTEGER NOT NULL,
                 UNIQUE(session_id, operation, idempotency_key)
             ) STRICT;",
            )?;
            connection.execute_batch(super::PROJECT_MEMORY_HEADS_DDL)?;
            connection.execute_batch(super::VERIFICATION_APPLICABILITY_DDL)?;
            #[cfg(test)]
            if fail_cold_schema_after_ddl() && !building_schema_reference() {
                return Err(StoreError::InvalidControlProjection(
                    "injected cold-schema failure after DDL".into(),
                ));
            }
            protocol_retry::enter_phase(phase, OpenPhase::ColdInitialization)?;
        } else {
            protocol_retry::enter_phase(phase, OpenPhase::StoreSetup)?;
        }
        if !core_schema_complete {
            if let Some(policy) = host_path_policy {
                Self::bind_host_path_policy_on(connection, policy)?;
            } else {
                Self::preflight_host_path_policy(connection, None)?;
            }
            connection.execute(
                "CREATE INDEX IF NOT EXISTS memory_heads_work_scope
                 ON memory_heads(project_id, work_id, agent_id, status)",
                [],
            )?;
        }
        Self::require_task_local_cursor_schema(connection)?;
        if !core_schema_complete {
            connection.execute(
                "CREATE UNIQUE INDEX IF NOT EXISTS control_changes_task_cursor
                 ON control_changes(task_id, task_cursor)",
                [],
            )?;
        }
        let work_schema_version = if core_schema_complete {
            Self::initialize_control_policy(connection, control_policy_preexisted)?;
            Self::finish_existing_open(connection, host_path_policy, matched_cookie)?
        } else {
            work::task_sync::evidence::create_schema(connection)?;
            Self::initialize_control_policy_on(connection)?;
            // The work schema commits with the core schema, so no opener
            // ever sees a store that has one without the other.
            work::create_schema_on(connection)?;
            #[cfg(test)]
            if fail_cold_schema_before_commit() {
                return Err(StoreError::InvalidControlProjection(
                    "injected cold-schema failure before commit".into(),
                ));
            }
            if lock_wait == LockWait::CopyDeadline
                && lock_wait
                    .retry_limit(crate::storage::operation_deadline::now())
                    .is_some_and(|limit| crate::storage::operation_deadline::now() >= limit)
            {
                let _ = connection.execute_batch("ROLLBACK;");
                return Err(rusqlite::Error::SqliteFailure(
                    rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
                    Some("store open deadline passed before cold initialization committed".into()),
                )
                .into());
            }
            let version = work::schema_version(connection)?;
            connection.execute_batch("COMMIT;")?;
            guard.release();
            protocol_retry::enter_phase(phase, OpenPhase::StoreSetup)?;
            version
        };
        Ok(OpenAttempt::Opened {
            work_schema_version,
        })
    }

    /// Puts the store in write-ahead-log mode, outside any transaction, as
    /// every writable open does. Switching a new file's journal mode needs
    /// an exclusive lock, and SQLite refuses the switch at once, without its
    /// busy wait, while another opener of the same new file holds a lock. The
    /// switch is retried until `lock_wait` ends, reading the mode again first,
    /// since another opener may have switched it meanwhile.
    fn use_write_ahead_log(
        connection: &Connection,
        phase: &mut OpenPhase,
        lock_wait: LockWait,
    ) -> Result<(), StoreError> {
        let limit = lock_wait.retry_limit(crate::storage::operation_deadline::now());
        loop {
            protocol_retry::enter_phase(phase, OpenPhase::JournalQuery)?;
            let mode =
                connection.query_row("PRAGMA journal_mode", [], |row| row.get::<_, String>(0))?;
            if matches!(mode.as_str(), "wal" | "memory") {
                return Ok(());
            }
            if lock_wait == LockWait::CopyDeadline
                && limit.is_some_and(|limit| crate::storage::operation_deadline::now() >= limit)
            {
                return Err(rusqlite::Error::SqliteFailure(
                    rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
                    Some("store open deadline passed before WAL journal switch".into()),
                )
                .into());
            }
            protocol_retry::enter_phase(phase, OpenPhase::JournalSwitch)?;
            match connection.execute_batch("PRAGMA journal_mode = WAL;") {
                Ok(()) => return Ok(()),
                Err(rusqlite::Error::SqliteFailure(error, message))
                    if error.code == rusqlite::ErrorCode::DatabaseBusy =>
                {
                    #[cfg(test)]
                    super::copy_trace::mark(|| {
                        format!(
                            "open: journal switch busy (mode {mode}, extended {})",
                            error.extended_code
                        )
                    });
                    match lock_wait.retry_pause(limit, crate::storage::operation_deadline::now()) {
                        Some(pause) => crate::storage::operation_deadline::wait_pause(pause),
                        None => return Err(rusqlite::Error::SqliteFailure(error, message).into()),
                    }
                    // Inside a clock-read deadline (a copy's, a control
                    // allowance's or an operation's), read the clock again
                    // after the pause, so no try comes after the deadline.
                    if lock_wait == LockWait::CopyDeadline
                        && limit
                            .is_some_and(|limit| crate::storage::operation_deadline::now() >= limit)
                    {
                        return Err(rusqlite::Error::SqliteFailure(error, message).into());
                    }
                }
                Err(error) => return Err(error.into()),
            }
        }
    }

    fn control_policy_row_exists(connection: &Connection) -> Result<bool, StoreError> {
        if !Self::sqlite_table_exists(connection, "control_policy_state")? {
            return Ok(false);
        }
        connection
            .query_row(
                "SELECT EXISTS(
                     SELECT 1 FROM control_policy_state WHERE singleton = 1
                 )",
                [],
                |row| row.get::<_, bool>(0),
            )
            .map_err(StoreError::from)
    }

    pub(super) fn sqlite_table_exists(
        connection: &Connection,
        table: &str,
    ) -> Result<bool, StoreError> {
        connection
            .query_row(
                "SELECT EXISTS(
                 SELECT 1 FROM sqlite_master
                 WHERE type = 'table' AND name = ?1
             )",
                [table],
                |row| row.get::<_, bool>(0),
            )
            .map_err(StoreError::from)
    }

    fn sqlite_user_schema_exists(connection: &Connection) -> Result<bool, StoreError> {
        connection
            .query_row(
                "SELECT EXISTS(
                     SELECT 1 FROM sqlite_schema
                     WHERE substr(name, 1, 7) COLLATE NOCASE != 'sqlite_'
                 )",
                [],
                |row| row.get::<_, bool>(0),
            )
            .map_err(StoreError::from)
    }

    fn control_policy_family_exists(connection: &Connection) -> Result<bool, StoreError> {
        for table in [
            "control_policy_state",
            "control_policy_versions",
            "control_policy_operation_results",
        ] {
            if Self::sqlite_table_exists(connection, table)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn canonical_control_policy_objects_exist(connection: &Connection) -> Result<bool, StoreError> {
        if !Self::sqlite_table_exists(connection, "objects")? {
            return Ok(false);
        }
        connection
            .query_row(
                "SELECT EXISTS(
                     SELECT 1 FROM objects
                     WHERE object_kind IN (
                         'control_policy', 'project_policy_authority_decision'
                     )
                 )",
                [],
                |row| row.get::<_, bool>(0),
            )
            .map_err(StoreError::from)
    }

    fn control_policy_preexisted(connection: &Connection) -> Result<bool, StoreError> {
        Self::control_policy_row_exists(connection)
    }

    fn control_policy_state_columns(
        connection: &Connection,
    ) -> Result<HashSet<String>, StoreError> {
        let mut statement = connection.prepare("PRAGMA table_info('control_policy_state')")?;
        let rows = statement.query_map([], |row| row.get::<_, String>(1))?;
        Ok(rows.collect::<Result<HashSet<_>, _>>()?)
    }

    fn sqlite_table_column_types(
        connection: &Connection,
        table: &str,
    ) -> Result<HashMap<String, String>, StoreError> {
        let quoted = table.replace('"', "\"\"");
        let mut statement = connection.prepare(&format!("PRAGMA table_info(\"{quoted}\")"))?;
        let rows = statement.query_map([], |row| {
            Ok((row.get::<_, String>(1)?, row.get::<_, String>(2)?))
        })?;
        Ok(rows
            .map(|row| {
                row.map(|(name, declared_type)| (name, declared_type.trim().to_ascii_uppercase()))
            })
            .collect::<Result<HashMap<_, _>, _>>()?)
    }

    pub(super) fn diagnose_control_policy_table_shape(
        connection: &Connection,
        table: &str,
        required: &[(&str, &str)],
        report: &mut ControlPolicyRecoveryReport,
    ) -> Result<bool, StoreError> {
        let columns = Self::sqlite_table_column_types(connection, table)?;
        let mut valid = true;
        for (column, expected_type) in required {
            let detail = match columns.get(*column) {
                None => Some(format!("required column {column:?} is missing")),
                Some(stored_type) if stored_type != expected_type => Some(format!(
                    "column {column:?} has declared type {stored_type:?}; expected {expected_type}"
                )),
                Some(_) => None,
            };
            if let Some(detail) = detail {
                valid = false;
                report
                    .invalid_control_records
                    .push(ControlPolicyRecoveryFinding {
                        record: format!("{table}:schema"),
                        detail,
                    });
            }
        }
        Ok(valid)
    }

    fn control_policy_operation_results_table_is_complete(
        connection: &Connection,
    ) -> Result<bool, StoreError> {
        if !Self::sqlite_table_exists(connection, "control_policy_operation_results")? {
            return Ok(false);
        }
        let mut statement =
            connection.prepare("PRAGMA table_info('control_policy_operation_results')")?;
        let columns = statement
            .query_map([], |row| row.get::<_, String>(1))?
            .collect::<Result<HashSet<_>, _>>()?;
        Ok([
            "sequence",
            "operation",
            "idempotency_key",
            "intent_hash",
            "intent_json",
            "result_json",
            "created_at_ms",
        ]
        .iter()
        .all(|column| columns.contains(*column)))
    }

    pub(super) fn preflight_control_policy_schema(
        connection: &Connection,
    ) -> Result<(), StoreError> {
        Self::preflight_control_policy_schema_inner(connection, false)
    }

    pub(super) fn preflight_control_policy_schema_with_full_history(
        connection: &Connection,
    ) -> Result<(), StoreError> {
        Self::preflight_control_policy_schema_inner(connection, true)
    }

    fn preflight_control_policy_schema_inner(
        connection: &Connection,
        verify_history: bool,
    ) -> Result<(), StoreError> {
        if !Self::sqlite_table_exists(connection, "control_policy_state")? {
            if Self::control_policy_family_exists(connection)?
                || Self::canonical_control_policy_objects_exist(connection)?
            {
                return Err(StoreError::InvalidControlProjection(
                    "control policy state is missing from an established store".into(),
                ));
            }
            return Ok(());
        }
        if !Self::control_policy_row_exists(connection)? {
            return Err(StoreError::InvalidControlProjection(
                "control policy singleton is missing from an established store".into(),
            ));
        }
        let columns = Self::control_policy_state_columns(connection)?;
        for required in ["singleton", "schema_version", "policy_epoch", "policy_id"] {
            if !columns.contains(required) {
                return Err(StoreError::InvalidControlProjection(format!(
                    "control policy state is missing required column {required:?}"
                )));
            }
        }
        let schema_version = connection.query_row(
            "SELECT schema_version FROM control_policy_state WHERE singleton = 1",
            [],
            |row| row.get::<_, i64>(0),
        )?;
        require_current_schema_marker(schema_version, CONTROL_POLICY_STATE_SCHEMA_VERSION)?;
        if !Self::sqlite_table_exists(connection, "control_policy_versions")? {
            return Err(StoreError::InvalidControlProjection(
                "current control policy version table is missing".into(),
            ));
        }
        if !Self::control_policy_operation_results_table_is_complete(connection)? {
            return Err(StoreError::InvalidControlProjection(
                "current control policy operation-result table is missing".into(),
            ));
        }
        // An open's probes already read one snapshot, which these reads join;
        // a caller outside a transaction takes its own. Steady-state opens load
        // only the active head in O(1); projection maintenance, doctor,
        // readiness, and policy admin walk the full history chain.
        if verify_history {
            work::on_one_snapshot(connection, |connection| {
                let policy = Self::verify_control_policy_history(connection)?;
                Self::load_obligation_rule_set_on(connection, &policy.obligation_rule_set)?;
                Ok(())
            })
        } else {
            Self::load_active_control_policy(connection)?;
            Ok(())
        }
    }

    fn initialize_control_policy(
        connection: &mut Connection,
        policy_preexisted: bool,
    ) -> Result<(), StoreError> {
        if policy_preexisted {
            return Ok(());
        }
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if Self::control_policy_row_exists(&transaction)? {
            Self::load_active_control_policy(&transaction)?;
        } else {
            Self::initialize_control_policy_on(&transaction)?;
        }
        transaction.commit()?;
        Ok(())
    }

    fn initialize_control_policy_on(connection: &Connection) -> Result<(), StoreError> {
        if !Self::control_policy_operation_results_table_is_complete(connection)? {
            return Err(StoreError::InvalidControlProjection(
                "current control policy operation-result table is missing".into(),
            ));
        }
        let now = Utc::now();
        let source = "engram:init";
        let authorized_by = ActorContext {
            actor_id: source.into(),
            actor_kind: "system".into(),
            assurance: AssuranceLevel::Asserted,
            run_id: None,
            session_id: None,
            source_tool: Some(source.into()),
            source_skill: None,
            provenance_chain: Vec::new(),
            reason: "install the default project policy".into(),
        };
        let obligation_rule_set = Self::insert_builtin_obligation_rule_set(connection)?;
        let authority = ProjectPolicyAuthorityDecision {
            schema_version: CONTROL_POLICY_AUTHORITY_SCHEMA_VERSION,
            operation: ProjectPolicyOperation::InitializeProjectPolicy,
            policy_epoch: ProjectPolicyEpoch(1),
            previous_policy: None,
            required_assurance: None,
            obligation_rule_set: obligation_rule_set.clone(),
            acceptance_evaluation: crate::domain::AcceptanceEvaluationPolicy::default(),
            authorized_by,
            decided_at: now,
        };
        let authority_object = CanonicalObject::mint(&authority)?;
        if authority_object.bytes().len() > MAX_CONTROL_POLICY_AUTHORITY_BYTES {
            return Err(StoreError::InvalidControlProjection(format!(
                "control policy authority exceeds the {MAX_CONTROL_POLICY_AUTHORITY_BYTES}-byte canonical limit"
            )));
        }
        Self::insert_object(
            connection,
            "project_policy_authority_decision",
            &authority_object,
        )?;
        let policy = ControlPolicy {
            schema_version: CONTROL_POLICY_SCHEMA_VERSION,
            control_schema_version: CONTROL_SCHEMA_VERSION,
            policy_epoch: ProjectPolicyEpoch(1),
            previous_policy: None,
            required_assurance: None,
            supported_effects: None,
            grant_ttl_seconds: None,
            obligation_rule_set,
            acceptance_evaluation: crate::domain::AcceptanceEvaluationPolicy::default(),
            authority: authority_object.key().clone(),
            activated_at: now,
        };
        let policy_object = CanonicalObject::mint(&policy)?;
        Self::insert_object(connection, "control_policy", &policy_object)?;
        connection.execute(
            "INSERT INTO control_policy_versions (
                 policy_id, policy_epoch, authority_id, policy_json
             ) VALUES (?1, ?2, ?3, ?4)",
            params![
                policy_object.key().as_str(),
                policy.policy_epoch.0,
                authority_object.key().as_str(),
                policy_object.bytes(),
            ],
        )?;
        connection.execute(
            "INSERT INTO control_policy_state (
                 singleton, schema_version, policy_epoch, policy_id
             ) VALUES (1, ?1, ?2, ?3)",
            params![
                CONTROL_POLICY_STATE_SCHEMA_VERSION,
                policy.policy_epoch.0,
                policy_object.key().as_str(),
            ],
        )?;
        Self::verify_control_policy_history(connection)?;
        Ok(())
    }

    fn insert_builtin_obligation_rule_set(connection: &Connection) -> Result<ObjectId, StoreError> {
        let rule_set = crate::control::builtin_obligation_rule_set();
        Self::validate_obligation_rule_set(&rule_set)?;
        let object = CanonicalObject::mint(&rule_set)?;
        Self::insert_object(connection, "obligation_rule_set", &object)?;
        Ok(object.key().clone())
    }

    pub(crate) fn load_obligation_rule_set_on(
        connection: &Connection,
        rule_set_id: &ObjectId,
    ) -> Result<ObligationRuleSet, StoreError> {
        let rule_set_bytes =
            Self::load_control_object_bytes(connection, rule_set_id, "obligation_rule_set")?;
        let rule_set: ObligationRuleSet =
            CanonicalObject::decode_bytes_syntax_first(rule_set_id, &rule_set_bytes)?;
        Self::validate_obligation_rule_set(&rule_set)?;
        Ok(rule_set)
    }

    #[cfg(test)]
    pub(crate) fn obligation_rule_set_for_policy_on(
        connection: &Connection,
        policy_id: &ObjectId,
    ) -> Result<(ObjectId, ObligationRuleSet), StoreError> {
        let (policy, _) = Self::load_control_policy_version(connection, policy_id)?;
        let rule_set_id = policy.obligation_rule_set;
        let rule_set = Self::load_obligation_rule_set_on(connection, &rule_set_id)?;
        Ok((rule_set_id, rule_set))
    }

    pub(super) fn validate_obligation_rule_set(
        rule_set: &ObligationRuleSet,
    ) -> Result<(), StoreError> {
        const MAX_RULES: usize = 64;
        let mut identities = HashSet::new();
        let valid = rule_set.schema_version == OBLIGATION_RULE_SET_SCHEMA_VERSION
            && rule_set.rules.len() <= MAX_RULES
            && rule_set.rules.iter().all(|definition| {
                let id = definition.rule.rule_id.as_str();
                crate::domain::BuiltinObligationRuleRef::admits_rule_id(id)
                    && definition.rule.rule_version > 0
                    && !matches!(
                        definition.trigger,
                        crate::domain::BuiltinObligationTrigger::Unknown
                    )
                    && identities.insert((id.to_owned(), definition.rule.rule_version))
            });
        if !valid {
            return Err(StoreError::InvalidControlProjection(
                "canonical obligation rule set has an unsupported or ambiguous shape".into(),
            ));
        }
        Ok(())
    }

    fn current_core_durable_schema_issue(
        connection: &Connection,
    ) -> Result<Option<String>, StoreError> {
        current_schema_definition_issue(connection, SchemaOwner::Core, SchemaDurability::Durable)
    }

    fn current_core_rebuildable_schema_issue(
        connection: &Connection,
    ) -> Result<Option<String>, StoreError> {
        current_schema_definition_issue(
            connection,
            SchemaOwner::Core,
            SchemaDurability::Rebuildable,
        )
    }

    fn prepare_core_rebuildable_schema_on(connection: &Connection) -> Result<(), StoreError> {
        // The caller owns one repair transaction. Restore disposable indexes
        // before validation uses INDEXED BY; invalid durable heads still roll
        // back all schema changes, and are never rewritten by this repair.
        for (_, object) in CORE_REBUILDABLE_SCHEMA_OBJECTS {
            drop_schema_object(connection, object)?;
        }
        connection.execute_batch(
            "CREATE VIRTUAL TABLE IF NOT EXISTS object_fts USING fts5(
                 object_id UNINDEXED,
                 title,
                 body
             );
             CREATE INDEX IF NOT EXISTS objects_memory_assertion_version
                 ON objects(json_extract(canonical_json, '$.version'))
                 WHERE object_kind = 'memory_assertion_event';
             CREATE UNIQUE INDEX IF NOT EXISTS objects_project_memory_root
                 ON objects (
                     json_extract(canonical_json, '$.scope.project'),
                     json_extract(canonical_json, '$.project_key')
                 )
                 WHERE object_kind = 'memory_version'
                   AND json_extract(canonical_json, '$.scope.kind') = 'project'
                   AND json_type(canonical_json, '$.project_key') = 'text'
                   AND json_array_length(canonical_json, '$.parents') = 0;
             CREATE INDEX IF NOT EXISTS objects_project_memory_key
                 ON objects(
                     json_extract(canonical_json, '$.scope.project'),
                     json_extract(canonical_json, '$.project_key')
                 )
                 WHERE object_kind = 'memory_version'
                   AND json_extract(canonical_json, '$.scope.kind') = 'project'
                   AND json_type(canonical_json, '$.project_key') = 'text';
             CREATE INDEX IF NOT EXISTS objects_graph_snapshot_audit
                 ON objects(
                     json_extract(canonical_json, '$.project_id'),
                     json_extract(canonical_json, '$.attempt_id'),
                     object_id
                 )
                 WHERE object_kind = 'work_graph_snapshot_saved';
             CREATE INDEX IF NOT EXISTS objects_graph_snapshot_load_audit
                 ON objects(
                     json_extract(canonical_json, '$.project_id'),
                     json_extract(canonical_json, '$.attempt_id'),
                     object_id
                 )
                 WHERE object_kind = 'work_graph_snapshot_loaded';
             CREATE INDEX IF NOT EXISTS memory_heads_scope
                 ON memory_heads(project_id, task_id, work_id, agent_id, status);
             CREATE INDEX IF NOT EXISTS memory_heads_work_scope
                 ON memory_heads(project_id, work_id, agent_id, status);
             CREATE UNIQUE INDEX IF NOT EXISTS control_changes_task_cursor
                 ON control_changes(task_id, task_cursor);
             CREATE TABLE IF NOT EXISTS project_memory_advertisements (
                 project_id TEXT NOT NULL,
                 session_id TEXT NOT NULL,
                 context_generation_digest TEXT,
                 memory_position INTEGER NOT NULL CHECK(memory_position >= 0),
                 PRIMARY KEY(project_id, session_id)
             ) STRICT;
             CREATE TABLE IF NOT EXISTS project_memory_state (
                 project_id TEXT PRIMARY KEY,
                 active_count INTEGER NOT NULL CHECK(active_count >= 0),
                 change_position INTEGER NOT NULL CHECK(change_position >= 0)
             ) STRICT;",
        )?;
        connection.execute_batch(super::PROJECT_MEMORY_HEADS_DDL)?;
        connection.execute_batch(super::VERIFICATION_APPLICABILITY_DDL)?;
        Ok(())
    }

    fn repair_core_rebuildable_content_on(connection: &Connection) -> Result<(), StoreError> {
        let mut checked_heads = 0;
        let mut invalid_heads = Vec::new();
        Self::verify_memory_head_projections_on(
            connection,
            &mut checked_heads,
            &mut invalid_heads,
        )?;
        if !invalid_heads.is_empty() {
            return Err(StoreError::InvalidMemoryProjection(format!(
                "projection repair refused because durable memory heads are invalid: {}",
                invalid_heads.join(", ")
            )));
        }
        Self::rebuild_object_fts_from_heads_on(connection)?;
        Self::rebuild_project_memory_heads_on(connection)?;
        Self::rebuild_project_memory_state_on(connection)?;
        let mut checked = 0;
        let mut invalid = Vec::new();
        Self::verify_object_fts_on(connection, &mut checked, &mut invalid)?;
        Self::verify_project_memory_heads_on(connection, &mut checked, &mut invalid)?;
        Self::verify_project_memory_state_on(connection, &mut checked, &mut invalid)?;
        if !invalid.is_empty() {
            return Err(StoreError::InvalidMemoryProjection(format!(
                "explicit projection repair did not rebuild: {}",
                invalid.join(", ")
            )));
        }
        if Self::current_core_rebuildable_schema_issue(connection)?.is_some() {
            return Err(StoreError::InvalidControlProjection(
                "explicit core projection repair did not restore the current schema".into(),
            ));
        }
        Ok(())
    }

    pub(super) fn verify_memory_head_projections_on(
        connection: &Connection,
        checked: &mut usize,
        invalid: &mut Vec<String>,
    ) -> Result<(), StoreError> {
        let mut statement = connection.prepare(
            "SELECT memory_id, version_id, assertion_id, schema_version,
                    status, scope_kind, project_id, task_id, work_id, agent_id,
                    memory_kind, authority, delivery, sensitivity, title, body,
                    created_at_ms
             FROM memory_heads ORDER BY memory_id",
        )?;
        let rows = statement
            .query_map([], |row| {
                Ok(MemoryHeadProjectionRow {
                    memory_id: row.get(0)?,
                    version_id: row.get(1)?,
                    assertion_id: row.get(2)?,
                    schema_version: row.get(3)?,
                    status: row.get(4)?,
                    scope_kind: row.get(5)?,
                    project_id: row.get(6)?,
                    task_id: row.get(7)?,
                    work_id: row.get(8)?,
                    agent_id: row.get(9)?,
                    memory_kind: row.get(10)?,
                    authority: row.get(11)?,
                    delivery: row.get(12)?,
                    sensitivity: row.get(13)?,
                    title: row.get(14)?,
                    body: row.get(15)?,
                    created_at_ms: row.get(16)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        drop(statement);

        let mut seen_project_keys = std::collections::BTreeSet::new();
        for stored in rows {
            *checked += 1;
            let record = format!("memory_head:{}", stored.memory_id);
            let valid = (|| {
                let version_id = ObjectId::from_stored(stored.version_id.clone())
                    .ok_or_else(|| StoreError::InvalidStoredKey(stored.version_id.clone()))?;
                let assertion_id = ObjectId::from_stored(stored.assertion_id.clone())
                    .ok_or_else(|| StoreError::InvalidStoredKey(stored.assertion_id.clone()))?;
                let version: MemoryVersion =
                    Self::get_typed_object_on(connection, &version_id, "memory_version")?
                        .ok_or_else(|| {
                            StoreError::InvalidMemoryProjection(format!(
                                "memory head {} references missing version {}",
                                stored.memory_id, version_id
                            ))
                        })?;
                // Record presence of the durable head row as soon as its
                // canonical version decodes, so a drifted head reports only
                // its own `memory_head:<id>` finding rather than a false
                // `memory_head:missing:<project>:<key>`.
                if let (Some(key), Scope::Project { project }) =
                    (&version.project_key, &version.scope)
                {
                    seen_project_keys.insert((project.0.clone(), key.clone()));
                }
                let assertion: MemoryAssertionEvent =
                    Self::get_typed_object_on(connection, &assertion_id, "memory_assertion_event")?
                        .ok_or_else(|| {
                            StoreError::InvalidMemoryProjection(format!(
                                "memory head {} references missing assertion {}",
                                stored.memory_id, assertion_id
                            ))
                        })?;
                let expected = Self::expected_memory_head_projection(
                    &version_id,
                    &assertion_id,
                    &version,
                    &assertion,
                    assertion.status,
                )?;
                if stored != expected {
                    return Err(StoreError::InvalidMemoryProjection(format!(
                        "memory head {} does not match its canonical version and assertion",
                        stored.memory_id
                    )));
                }
                if let (Some(key), Scope::Project { project }) =
                    (&version.project_key, &version.scope)
                {
                    let history =
                        super::project_memory::project_memory_history_on(connection, project, key)?;
                    if history.last().is_none_or(|entry| {
                        entry.version_id != version_id
                            || entry.assertion_id != assertion_id
                            || entry.assertion != assertion
                    }) {
                        return Err(StoreError::InvalidMemoryProjection(
                            "project memory head is not the current canonical revision".into(),
                        ));
                    }
                }
                Ok(())
            })();
            if valid.is_err() {
                invalid.push(record);
            }
        }
        let canonical_keys = connection
            .prepare(
                "SELECT DISTINCT
                     json_extract(canonical_json, '$.scope.project'),
                     json_extract(canonical_json, '$.project_key')
                 FROM objects INDEXED BY objects_project_memory_key
                 WHERE object_kind = 'memory_version'
                   AND json_extract(canonical_json, '$.scope.kind') = 'project'
                   AND json_type(canonical_json, '$.project_key') = 'text'
                 ORDER BY 1, 2",
            )?
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        for (project_id, key) in canonical_keys {
            if !seen_project_keys.contains(&(project_id.clone(), key.clone())) {
                *checked += 1;
                invalid.push(format!("memory_head:missing:{project_id}:{key}"));
            }
        }
        Ok(())
    }

    pub(super) fn expected_memory_head_projection(
        version_id: &ObjectId,
        assertion_id: &ObjectId,
        version: &MemoryVersion,
        assertion: &MemoryAssertionEvent,
        status: MemoryStatus,
    ) -> Result<MemoryHeadProjectionRow, StoreError> {
        validate_keyed_project_memory_shape(version, assertion)?;
        Self::expected_memory_head_projection_from_canonical(
            version_id,
            assertion_id,
            version,
            assertion,
            status,
        )
    }

    pub(super) fn expected_memory_head_projection_from_canonical(
        version_id: &ObjectId,
        assertion_id: &ObjectId,
        version: &MemoryVersion,
        assertion: &MemoryAssertionEvent,
        status: MemoryStatus,
    ) -> Result<MemoryHeadProjectionRow, StoreError> {
        if version.schema_version != SCHEMA_VERSION
            || assertion.schema_version != SCHEMA_VERSION
            || version.memory_id != assertion.memory_id
            || &assertion.version != version_id
        {
            return Err(StoreError::InvalidMemoryProjection(
                "version and assertion identities do not agree".into(),
            ));
        }
        let (scope_kind, project_id, task_id, work_id, agent_id) = match &version.scope {
            Scope::Project { project } => ("project", project.0.clone(), None, None, None),
            Scope::Task { project, task } => (
                "task",
                project.0.clone(),
                Some(task.0.to_string()),
                None,
                None,
            ),
            Scope::Work { project, work } => (
                "work",
                project.0.clone(),
                None,
                Some(work.0.to_string()),
                None,
            ),
            Scope::Agent {
                project,
                task,
                work,
                agent,
            } => (
                "agent",
                project.0.clone(),
                task.map(|value| value.0.to_string()),
                work.map(|value| value.0.to_string()),
                Some(agent.clone()),
            ),
        };
        Ok(MemoryHeadProjectionRow {
            memory_id: version.memory_id.0.to_string(),
            version_id: version_id.as_str().to_owned(),
            assertion_id: assertion_id.as_str().to_owned(),
            schema_version: i64::from(version.schema_version),
            status: enum_name(status)?,
            scope_kind: scope_kind.into(),
            project_id,
            task_id,
            work_id,
            agent_id,
            memory_kind: enum_name(version.kind)?,
            authority: enum_name(version.authority)?,
            delivery: enum_name(version.delivery)?,
            sensitivity: enum_name(version.sensitivity)?,
            title: version.title.clone(),
            body: version.body.clone(),
            created_at_ms: version.created_at.timestamp_millis(),
        })
    }

    pub(super) fn rebuild_object_fts_from_heads_on(
        connection: &Connection,
    ) -> Result<(), StoreError> {
        connection.execute("DELETE FROM object_fts", [])?;
        connection.execute(
            "INSERT INTO object_fts (object_id, title, body)
             SELECT version_id, title, body FROM memory_heads ORDER BY version_id",
            [],
        )?;
        Ok(())
    }

    pub(super) fn rebuild_project_memory_heads_on(
        connection: &Connection,
    ) -> Result<(), StoreError> {
        connection.execute("DELETE FROM project_memory_heads", [])?;
        for row in derived_project_memory_head_rows_on(connection)? {
            connection.execute(
                "INSERT INTO project_memory_heads (
                     project_id, project_key, memory_id, version_id, assertion_id,
                     status, revision, first_line, remembered_at, actor_id,
                     actor_context, retiring_target_json, retiring_target_dropped_json
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
                params![
                    row.project_id,
                    row.project_key,
                    row.memory_id,
                    row.version_id,
                    row.assertion_id,
                    row.status,
                    row.revision,
                    row.first_line,
                    row.remembered_at,
                    row.actor_id,
                    row.actor_context,
                    row.retiring_target_json,
                    row.retiring_target_dropped_json,
                ],
            )?;
        }
        Ok(())
    }

    pub(super) fn verify_project_memory_heads_on(
        connection: &Connection,
        checked: &mut usize,
        invalid: &mut Vec<String>,
    ) -> Result<(), StoreError> {
        let keys = connection
            .prepare(
                "SELECT DISTINCT
                     json_extract(canonical_json, '$.scope.project'),
                     json_extract(canonical_json, '$.project_key')
                 FROM objects INDEXED BY objects_project_memory_key
                 WHERE object_kind = 'memory_version'
                   AND json_extract(canonical_json, '$.scope.kind') = 'project'
                   AND json_type(canonical_json, '$.project_key') = 'text'
                 ORDER BY 1, 2",
            )?
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        let mut expected = Vec::with_capacity(keys.len());
        let mut canonical_valid = true;
        for (project_raw, key) in keys {
            let project_id = crate::domain::ProjectId(project_raw.clone());
            if let Ok(row) = (|| -> Result<super::ProjectMemoryHeadRow, StoreError> {
                let history = super::project_memory::project_memory_history_on(
                    connection,
                    &project_id,
                    &key,
                )?;
                let head = history.last().ok_or_else(|| {
                    StoreError::InvalidMemoryProjection(format!(
                        "project memory {key:?} has no canonical head"
                    ))
                })?;
                let meta = super::ProjectMemoryHeadMeta {
                    revision: super::project_memory::history_revision(&history)?,
                    retiring_target_dropped: super::project_memory::retiring_target_dropped(
                        &history,
                        history.len() - 1,
                    ),
                };
                super::project_memory::project_memory_head_row_from_parts(
                    &project_id,
                    &key,
                    &head.version_id,
                    &head.assertion_id,
                    &head.version,
                    &head.assertion,
                    &meta,
                )
            })() {
                expected.push(row);
            } else {
                canonical_valid = false;
                *checked += 1;
                invalid.push(format!("project_memory_head:{project_raw}:{key}"));
            }
        }
        let actual = load_project_memory_head_rows_on(connection)?;
        *checked += expected.len().max(actual.len());
        if canonical_valid && actual != expected {
            invalid.push("project_memory_heads:projection_binding".into());
        }
        Ok(())
    }

    pub(super) fn rebuild_project_memory_state_on(
        connection: &Connection,
    ) -> Result<(), StoreError> {
        connection.execute("DELETE FROM project_memory_state", [])?;
        // A rebuild follows assertions stored out of change order (a graph
        // restore, a replay), so the sessions' recorded positions no longer
        // name a point in that order: each session starts over, as after a
        // projection repair or an import.
        connection.execute("DELETE FROM project_memory_advertisements", [])?;
        for (project_id, active_count, change_position) in
            derived_project_memory_state_rows_on(connection)?
        {
            connection.execute(
                "INSERT INTO project_memory_state (
                     project_id, active_count, change_position
                 ) VALUES (?1, ?2, ?3)",
                params![project_id, active_count, change_position],
            )?;
        }
        Ok(())
    }

    pub(super) fn verify_project_memory_state_on(
        connection: &Connection,
        checked: &mut usize,
        invalid: &mut Vec<String>,
    ) -> Result<(), StoreError> {
        let expected = derived_project_memory_state_rows_on(connection)?;
        let actual = connection
            .prepare(
                "SELECT project_id, active_count, change_position
                 FROM project_memory_state ORDER BY project_id",
            )?
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        *checked += expected.len().max(actual.len());
        if actual != expected {
            invalid.push("project_memory_state:projection_binding".into());
        }
        Ok(())
    }

    pub(super) fn verify_object_fts_on(
        connection: &Connection,
        checked: &mut usize,
        invalid: &mut Vec<String>,
    ) -> Result<(), StoreError> {
        // Every stored row is read once, kept with its repeats, rather than
        // looked up per memory head through the unindexed object id.
        let content = super::fts_verification::fts_content(
            connection,
            "SELECT object_id, title, body FROM object_fts",
            |row| {
                Ok((
                    super::fts_verification::text(row, 1)?,
                    super::fts_verification::text(row, 2)?,
                ))
            },
        )?;
        let mut heads = HashSet::new();
        let mut statement = connection
            .prepare("SELECT version_id, title, body FROM memory_heads ORDER BY version_id")?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;
        for row in rows {
            let (version_id, title, body) = row?;
            *checked += 1;
            // An unreadable table is reported once below, never as every
            // memory's row gone missing.
            if let Ok(content) = &content
                && content.get(&Some(version_id.clone())).map(Vec::as_slice)
                    != Some(&[(Some(title), Some(body))][..])
            {
                invalid.push(format!("object_fts:{version_id}:projection_binding"));
            }
            heads.insert(version_id);
        }
        drop(statement);
        match &content {
            Ok(content) => {
                if content
                    .keys()
                    .any(|object_id| object_id.as_ref().is_none_or(|id| !heads.contains(id)))
                {
                    invalid.push("object_fts:orphaned_rows".into());
                }
            }
            Err(detail) => invalid.push(super::fts_verification::bounded_finding(
                "object_fts:fts_content",
                detail,
            )),
        }
        // SQLite's FTS5 integrity check compares every posting with the
        // stored text in one read-only pass, bounded by the index's size,
        // where a full-text query per memory head grew with the memories and
        // their text.
        if let Some(finding) = super::fts_verification::fts_index_finding(
            connection,
            "object_fts",
            "object_fts:fts_index",
        )? {
            invalid.push(finding);
        }
        Ok(())
    }

    fn preflight_host_path_policy(
        connection: &Connection,
        expected: Option<HostPathPolicy>,
    ) -> Result<OpenWriteNeed, StoreError> {
        let stored = Self::stored_host_path_policy_on(connection)?;
        let Some(stored) = stored else {
            return Ok(if expected.is_some() {
                OpenWriteNeed::NeedsWrite
            } else {
                OpenWriteNeed::Current
            });
        };
        // An unresolved opener asserts nothing and may read; only a resolved
        // opener that disagrees with the persisted identity is refused.
        if let Some(expected) = expected
            && stored != expected
        {
            let advice = if stored.windows_alias_rules == expected.windows_alias_rules {
                let flag = if stored.case_fold_paths {
                    "case_fold"
                } else {
                    "case_sensitive"
                };
                format!("use --host-path-policy {flag}")
            } else {
                "use a host compatible with the recorded alias rules, or initialize a fresh store at a new location"
                    .to_owned()
            };
            return Err(StoreError::InvalidHostContext(format!(
                "the store's persisted host path policy ({}) differs from this opener's ({}); if the project moved to a different filesystem, {advice}",
                describe_host_path_policy(stored),
                describe_host_path_policy(expected)
            )));
        }
        Ok(OpenWriteNeed::Current)
    }

    fn finish_existing_open(
        connection: &mut Connection,
        expected: Option<HostPathPolicy>,
        matched_cookie: Option<i64>,
    ) -> Result<i64, StoreError> {
        let snapshot = connection.transaction()?;
        let need = Self::preflight_host_path_policy(&snapshot, expected)?;
        if let Some(policy) = expected
            && need == OpenWriteNeed::NeedsWrite
        {
            snapshot.commit()?;
            // Another opener may have bound the store or changed the schema
            // while we waited. Check both under the lock before writing.
            let binding = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let need = Self::preflight_host_path_policy(&binding, expected)?;
            let version = work::validate_existing_schema_on(&binding, matched_cookie)?;
            if need == OpenWriteNeed::NeedsWrite {
                Self::bind_host_path_policy_on(&binding, policy)?;
            }
            binding.commit()?;
            return Ok(version);
        }
        let version = work::validate_existing_schema_on(&snapshot, matched_cookie)?;
        snapshot.commit()?;
        Ok(version)
    }

    fn bind_host_path_policy_on(
        connection: &Connection,
        expected: HostPathPolicy,
    ) -> Result<(), StoreError> {
        if Self::stored_host_path_policy_on(connection)? == Some(expected) {
            return Ok(());
        }
        connection.execute_batch(
            "CREATE TABLE IF NOT EXISTS control_host_path_policy (
                 singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
                 case_fold_paths INTEGER NOT NULL CHECK(case_fold_paths IN (0, 1)),
                 windows_alias_rules INTEGER NOT NULL CHECK(windows_alias_rules IN (0, 1))
             ) STRICT;",
        )?;
        connection.execute(
            "INSERT OR IGNORE INTO control_host_path_policy (
                 singleton, case_fold_paths, windows_alias_rules
             ) VALUES (1, ?1, ?2)",
            params![
                i64::from(expected.case_fold_paths),
                i64::from(expected.windows_alias_rules)
            ],
        )?;
        Self::preflight_host_path_policy(connection, Some(expected))?;
        Ok(())
    }

    fn require_task_local_cursor_schema(connection: &Connection) -> Result<(), StoreError> {
        let has_task_cursor = connection.query_row(
            "SELECT EXISTS(
                 SELECT 1 FROM pragma_table_info('control_changes')
                 WHERE name = 'task_cursor'
             )",
            [],
            |row| row.get::<_, bool>(0),
        )?;
        if has_task_cursor {
            return Ok(());
        }
        Err(StoreError::InvalidTaskProjection(
            "control_changes does not match the current task-local cursor schema".into(),
        ))
    }
}
