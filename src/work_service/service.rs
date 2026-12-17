use super::{
    ACTOR_CONTEXT_NORMALIZED_REFERENCE, ACTOR_CONTEXT_PROVENANCE_REFERENCE, ActorContext,
    AllowedNextContext, AssuranceLevel, CanonicalObject, DateTime, LocalWorkService,
    MAX_FOCUS_HISTORY, MAX_FOCUS_MEMORIES, MAX_FOCUS_RELATIONS, Mutex, MutexGuard, OnceLock,
    POST_COMPLETION_EVIDENCE_PROVENANCE_REFERENCE, POST_COMPLETION_EVIDENCE_PROVENANCE_SOURCE,
    PROCESS_DEFAULT_WORK_SESSION_NAMESPACE, PathBuf, ProjectId, ProvenanceLink, ProvenanceRelation,
    REJECT_PROTOCOL_OPERATION, RestoredHistoryEntry, RestoredHistoryView, Serialize, SessionId,
    SqliteStore, StoreError, Utc, WorkActorDefaultSource, WorkAttributionDefaults,
    WorkBlockerSummary, WorkChange, WorkChangeProjection, WorkClaim, WorkClaimState,
    WorkCoreOperationKey, WorkDerivedKey, WorkFocusView, WorkGraphSnapshotDestinationKind,
    WorkGraphSnapshotExport, WorkGraphSnapshotLoadResult, WorkGuidance, WorkHistoryView, WorkId,
    WorkItem, WorkNextSection, WorkPlanningAuthority, WorkProtocolBasis, WorkProtocolIntent,
    WorkSectionOmission, WorkSectionOmissionReason, agent_work_session, allowed_next,
    bounded_prerequisite_summaries, child_lifecycle_is_unfinished, child_lifecycle_priority,
    compact_text, count_omission, disclosed_work_obligation_page, ensure_agent_response_budget,
    fit_focus_response, normalize_actor_context, prioritized_focus_evidence, ready_work_summary,
    required_child_waiver_candidate, restored_work_evidence_summary,
    validate_process_default_work_session, work_evidence_kind_word, work_evidence_summary,
    work_handoff_summary, work_item_summary, work_lifecycle_word, work_memory_index,
    work_observation_summary, work_run_summary,
};

use std::cell::RefCell;
use std::rc::Rc;

/// The pause between two tries for the service's store connection while an
/// operation's deadline bounds the wait.
const CONNECTION_POLL: std::time::Duration = std::time::Duration::from_millis(2);

/// Bounded SQLite page-cache budget (in KiB) for a long-lived MCP service's
/// single idle read-only connection: 4 MiB retains a hot working set across
/// repeated reads without holding the 32 MiB per-connection budget while idle.
const MCP_IDLE_READ_CACHE_KIB: i64 = 4_096;

/// Lock-safe filesystem identity of the opened SQLite store file.
///
/// On Unix, identity is captured exclusively with `stat(2)` (`std::fs::metadata`)
/// so this process never opens and closes an auxiliary descriptor that could
/// drop SQLite's POSIX `fcntl` locks. While the parked `SqliteStore` keeps its
/// own descriptor open, the kernel cannot reuse `(dev, ino)` for a replacement.
///
/// On Windows, `same_file::Handle::from_path` opens a read handle via
/// `winapi-util` (`FILE_FLAG_BACKUP_SEMANTICS`, default `READ|WRITE|DELETE`
/// share mode) to query volume serial and file index; Windows byte-range locks
/// are per-handle, and the handle is dropped atomically with `IdleReadStore`.
///
/// On any other platform, probing returns `None` and reads stay on fresh opens.
#[derive(Debug)]
struct StoreFileIdentity {
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    #[cfg(windows)]
    handle: same_file::Handle,
}

impl PartialEq for StoreFileIdentity {
    fn eq(&self, other: &Self) -> bool {
        #[cfg(unix)]
        {
            self.dev == other.dev && self.ino == other.ino
        }
        #[cfg(windows)]
        {
            self.handle == other.handle
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = other;
            false
        }
    }
}

impl Eq for StoreFileIdentity {}

fn probe_store_file_identity(path: &std::path::Path) -> Option<StoreFileIdentity> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = std::fs::metadata(path).ok()?;
        Some(StoreFileIdentity {
            dev: meta.dev(),
            ino: meta.ino(),
        })
    }
    #[cfg(windows)]
    {
        same_file::Handle::from_path(path)
            .ok()
            .map(|handle| StoreFileIdentity { handle })
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        None
    }
}

/// One parked, clean, idle read-only connection owned by a single MCP
/// [`LocalWorkService`]. Holds no open transaction or active search hook.
pub(super) struct IdleReadStore {
    store: SqliteStore,
    file_identity: StoreFileIdentity,
    schema_cookie: i64,
    phase_profile_enabled: bool,
}

impl std::fmt::Debug for IdleReadStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IdleReadStore")
            .field("file_identity", &self.file_identity)
            .field("schema_cookie", &self.schema_cookie)
            .field("phase_profile_enabled", &self.phase_profile_enabled)
            .finish_non_exhaustive()
    }
}

/// Private to a single search until its caller accepts the joined result.
/// Dropping the caller and worker discards the handle even if the server
/// retains the finished job until the next search.
#[derive(Default)]
pub(crate) struct PendingReadStore(Mutex<Option<IdleReadStore>>);

struct ReadCacheMeta {
    file_identity: StoreFileIdentity,
    schema_cookie: i64,
    phase_profile_enabled: bool,
}

enum IdleCheckout {
    Reused {
        store: Rc<SqliteStore>,
        origin_scope: crate::storage::WorkReadOriginScope,
        deadline_wait: Option<crate::storage::OperationWaitToken>,
        cache_meta: ReadCacheMeta,
    },
    Fresh,
}

/// Guard over the service's cached [`SqliteStore`] that also keeps its SQLite
/// busy handler bounded to any active [`crate::storage::OperationDeadlineScope`]
/// and restores its ordinary busy timeout before releasing the mutex.
pub(super) struct LockedStore<'a> {
    guard: MutexGuard<'a, SqliteStore>,
    wait: Option<crate::storage::OperationWaitToken>,
}

impl std::ops::Deref for LockedStore<'_> {
    type Target = SqliteStore;

    fn deref(&self) -> &Self::Target {
        &self.guard
    }
}

impl std::ops::DerefMut for LockedStore<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.guard
    }
}

impl Drop for LockedStore<'_> {
    fn drop(&mut self) {
        if let Some(token) = self.wait.take() {
            self.guard.leave_operation_deadline_wait(token);
        }
    }
}

/// The refusal when another call held the service's store connection until
/// the operation's deadline: a structured pre-write deadline refusal.
fn connection_busy_past_deadline() -> StoreError {
    crate::storage::deadline_passed_for(crate::storage::WorkWriterAdmissionPhase::StoreOpen)
}

thread_local! {
    /// One read word's read-only connection, while that word runs on this
    /// thread; see [`LocalWorkService::one_read_connection`].
    static READ_SCOPE: RefCell<Option<ReadScope>> = const { RefCell::new(None) };
}

struct ReadScope {
    /// The service whose word opened the scope; another service's reads on
    /// this thread, such as a test's second session, keep their own.
    owner: usize,
    allow_reuse: bool,
    origin_scope: Option<crate::storage::WorkReadOriginScope>,
    deadline_wait: Option<crate::storage::OperationWaitToken>,
    store: Option<Rc<SqliteStore>>,
    cache_meta: Option<ReadCacheMeta>,
    tainted: bool,
}

/// A read-only store connection, shared by the reads of one read word.
pub(crate) struct ReadStore(Rc<SqliteStore>);

impl std::ops::Deref for ReadStore {
    type Target = SqliteStore;

    fn deref(&self) -> &SqliteStore {
        &self.0
    }
}

/// Only safe agent detail requests full contract text. Core/list projections
/// retain their existing summary shape and field bounds.
#[derive(Clone, Copy)]
pub(super) enum FocusText {
    Summary,
    Full,
}

/// Marks any active thread-local read scope tainted when an advisory read
/// converts a [`StoreError`] into an informational field instead of failing
/// the enclosing word.
pub(super) fn taint_active_read_connection() {
    let _ = READ_SCOPE.try_with(|scope| {
        if let Some(scope) = scope.borrow_mut().as_mut() {
            scope.tainted = true;
        }
    });
}

impl LocalWorkService {
    /// Prepare local task text without registering a runtime session or Git state.
    ///
    /// # Errors
    /// Refuses unsafe progress paths, contention, source errors and overwrite.
    pub fn prepare_task_tree(
        &self,
        destination: &std::path::Path,
        progress: &std::path::Path,
        profile: &crate::task_sync::progress::ExportProfile,
        rebaseline: bool,
        now: DateTime<Utc>,
    ) -> anyhow::Result<crate::task_sync::progress::PrepareReceipt> {
        self.require_task_sync_writer()?;
        self.validate_read_attribution(now)?;
        if self.require_task_sync_enabled().is_err() {
            return crate::task_sync::progress::resume_pending(
                destination,
                progress,
                &self.database,
                &self.project_id,
                profile,
                rebaseline,
            );
        }
        crate::task_sync::progress::prepare(
            destination,
            progress,
            &self.database,
            &self.project_id,
            profile,
            rebaseline,
            |previous| {
                Ok(self.read_store_at(now)?.capture_task_prepare(
                    &self.project_id,
                    profile,
                    previous,
                )?)
            },
        )
    }

    /// Validates and optionally recreates a saved planning/history graph.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the file or destination violates the graph
    /// snapshot contract.
    pub fn load_work_graph_snapshot(
        &self,
        bytes: &[u8],
        dry_run: bool,
        loaded_at: DateTime<Utc>,
    ) -> Result<WorkGraphSnapshotLoadResult, StoreError> {
        let mut store = self.lock_store_at(loaded_at)?;
        store.load_work_graph_snapshot(
            &self.project_id,
            &self.actor("graph:load", "recreate the project work graph"),
            bytes,
            dry_run,
            loaded_at,
            &crate::DevelopmentNoopRedactor,
        )
    }

    /// Saves one deterministic planning/history snapshot and returns only
    /// after its source-store disclosure audit has committed.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the store, canonical snapshot, redactor, or
    /// audit transaction is invalid.
    pub fn save_work_graph_snapshot(
        &self,
        widening_reason: Option<&str>,
        destination_kind: WorkGraphSnapshotDestinationKind,
        exported_at: DateTime<Utc>,
    ) -> Result<WorkGraphSnapshotExport, StoreError> {
        let mut store = self.lock_store_at(exported_at)?;
        store.save_work_graph_snapshot(
            &self.project_id,
            &self.actor("graph:save", "save the project work graph"),
            widening_reason,
            destination_kind,
            exported_at,
            &crate::DevelopmentNoopRedactor,
        )
    }

    /// Constructs a project-bound local-work service.
    #[must_use]
    pub fn new(
        database: PathBuf,
        project_id: ProjectId,
        actor_id: String,
        session_id: SessionId,
        source_skill: Option<String>,
    ) -> Self {
        Self::new_with_attribution(
            database,
            project_id,
            actor_id,
            session_id,
            source_skill,
            None,
            WorkAttributionDefaults::default(),
        )
    }

    /// Constructs a project-bound service with optional host-asserted actor
    /// context and explicit local-attribution defaults.
    #[must_use]
    pub fn new_with_attribution(
        database: PathBuf,
        project_id: ProjectId,
        actor_id: String,
        session_id: SessionId,
        source_skill: Option<String>,
        actor_context: Option<String>,
        attribution_defaults: WorkAttributionDefaults,
    ) -> Self {
        let setup_actor_context = actor_context.clone().filter(|context| !context.is_empty());
        let (actor_context, actor_context_normalized) = normalize_actor_context(actor_context);
        Self {
            database,
            project_id,
            actor_id,
            actor_context,
            actor_context_normalized,
            setup_actor_context,
            session_id,
            attribution_defaults,
            source_skill,
            last_background_lapse: Mutex::default(),
            cached_store: OnceLock::new(),
            idle_read_store: None,
            process_default_session_initialized: OnceLock::new(),
            read_only: false,
            #[cfg(test)]
            delivery_stage_hook: None,
            #[cfg(test)]
            advisory_read_hook: None,
            #[cfg(test)]
            advisory_read_pause: None,
            #[cfg(test)]
            focus_children_hook: None,
        }
    }
    /// The same service in read-only mode, for a connection that must not
    /// write: it never opens or returns the writable connection. Made from a
    /// service that has not yet opened one.
    #[must_use]
    pub fn into_read_only(mut self) -> Self {
        self.read_only = true;
        self
    }

    /// Enables the single bounded idle read-only connection slot for a
    /// long-lived MCP service. CLI and ordinary services keep this disabled.
    #[must_use]
    pub(crate) fn with_idle_read_cache(mut self) -> Self {
        self.idle_read_store = Some(Mutex::new(None));
        self
    }

    #[cfg(test)]
    pub(crate) fn has_idle_read_store(&self) -> bool {
        self.idle_read_store
            .as_ref()
            .and_then(|slot| slot.lock().ok())
            .is_some_and(|guard| guard.is_some())
    }

    #[cfg(test)]
    pub(crate) fn try_has_idle_read_store(&self) -> Result<bool, &'static str> {
        let Some(slot) = self.idle_read_store.as_ref() else {
            return Err("idle read slot disabled");
        };
        match slot.try_lock() {
            Ok(guard) => Ok(guard.is_some()),
            Err(std::sync::TryLockError::WouldBlock) => Err("idle read slot mutex contended"),
            Err(std::sync::TryLockError::Poisoned(_)) => Err("idle read slot mutex poisoned"),
        }
    }

    #[cfg(test)]
    pub(crate) fn idle_read_cache_size(&self) -> Option<i64> {
        let slot = self.idle_read_store.as_ref()?;
        let guard = slot.lock().ok()?;
        let idle = guard.as_ref()?;
        idle.store.read_cache_size().ok()
    }

    #[cfg(test)]
    pub(crate) fn idle_read_busy_timeout_ms(&self) -> Option<u32> {
        let slot = self.idle_read_store.as_ref()?;
        let guard = slot.lock().ok()?;
        let idle = guard.as_ref()?;
        idle.store.busy_timeout_ms().ok()
    }

    /// Marks the active thread-local read scope tainted so its read-only
    /// connection is discarded on exit rather than parked in the idle slot.
    pub(crate) fn taint_read_connection(&self) {
        let owner = self.read_scope_owner();
        READ_SCOPE.with(|scope| {
            if let Some(scope) = scope
                .borrow_mut()
                .as_mut()
                .filter(|scope| scope.owner == owner)
            {
                scope.tainted = true;
            }
        });
    }

    /// Refuses bindings that pin a stored record's id, by a read alone, so a
    /// word that navigates before it proposes can refuse them first.
    pub(crate) fn refuse_record_id_pins(
        &self,
        bindings: &[crate::domain::AcceptanceBinding],
        now: DateTime<Utc>,
    ) -> Result<(), StoreError> {
        self.lock_store_at(now)?.refuse_record_id_pins(bindings)
    }

    /// The writable store with this session registered: the composition of
    /// [`Self::lock_store_at`] and [`Self::register_on`], for a path whose
    /// request checks all come before it.
    pub(super) fn store_at(&self, now: DateTime<Utc>) -> Result<LockedStore<'_>, StoreError> {
        let mut store = self.lock_store_at(now)?;
        self.register_on(&mut store, now)?;
        Ok(store)
    }

    /// Registers a process-default session on the guard the word already
    /// holds, once, inside the note word's writer-admission window when one
    /// is open. A word calls it immediately before its first write, after its
    /// request checks, so a request refused for its own input leaves no
    /// session behind.
    pub(super) fn register_on(
        &self,
        store: &mut SqliteStore,
        now: DateTime<Utc>,
    ) -> Result<(), StoreError> {
        if let Some(window) = self.note_word_window() {
            let mut scoped = store.note_writer_admission_with_window(window);
            self.initialize_process_default_session_on(&mut scoped, now)
        } else {
            self.initialize_process_default_session_on(store, now)
        }
    }

    /// The note word's store, inside its writer-admission window. The capture
    /// registers the session itself, after its request checks.
    pub(super) fn with_note_store_at<T>(
        &self,
        now: DateTime<Utc>,
        capture: impl FnOnce(&mut SqliteStore) -> Result<T, StoreError>,
    ) -> Result<T, StoreError> {
        let mut store = self.lock_store_at(now)?;
        let mut store = match self.note_word_window() {
            Some(window) => store.note_writer_admission_with_window(window),
            None => store.note_writer_admission(),
        };
        capture(&mut store)
    }

    /// The time a write that registers this session inside its own
    /// transaction must register it at, while a fresh process-default session
    /// is still unregistered; `None` once nothing is owed. The caller records
    /// the registration with [`Self::process_default_registered`] only after
    /// that write succeeds.
    pub(super) fn process_default_registration_due(
        &self,
        now: DateTime<Utc>,
    ) -> Option<DateTime<Utc>> {
        (self
            .session_id
            .0
            .starts_with(PROCESS_DEFAULT_WORK_SESSION_NAMESPACE)
            && self.process_default_session_initialized.get().is_none())
        .then_some(now)
    }

    /// Records that a write registered this session in its own transaction
    /// and committed.
    pub(super) fn process_default_registered(&self) {
        let _ = self.process_default_session_initialized.set(());
    }

    pub(super) fn initialize_process_default_session_on(
        &self,
        store: &mut SqliteStore,
        now: DateTime<Utc>,
    ) -> Result<(), StoreError> {
        if self
            .session_id
            .0
            .starts_with(PROCESS_DEFAULT_WORK_SESSION_NAMESPACE)
            && self.process_default_session_initialized.get().is_none()
        {
            store.initialize_process_default_work_session(
                &self.project_id,
                &self.session_id,
                now,
            )?;
            let _ = self.process_default_session_initialized.set(());
        }
        Ok(())
    }

    /// Checks out and revalidates this service's single idle read-only
    /// connection, falling back to a fresh open (or refusing if the active
    /// operation deadline has already expired) when the slot is empty, busy,
    /// stale, or fails validation.
    fn try_checkout_idle_read_store(&self) -> Result<IdleCheckout, StoreError> {
        let Some(slot) = &self.idle_read_store else {
            return Ok(IdleCheckout::Fresh);
        };
        let idle = {
            let Ok(mut guard) = slot.lock() else {
                return Ok(IdleCheckout::Fresh);
            };
            guard.take()
        };
        let Some(mut idle) = idle else {
            return Ok(IdleCheckout::Fresh);
        };
        let fallback_or_expired = || {
            if crate::storage::operation_deadline::is_expired() {
                Err(crate::storage::deadline_passed_for(
                    crate::storage::WorkWriterAdmissionPhase::StoreOpen,
                ))
            } else {
                Ok(IdleCheckout::Fresh)
            }
        };
        let _validate = crate::phase_trace::span(crate::phase_trace::Phase::ReadReuseValidate);
        if probe_store_file_identity(&self.database).as_ref() != Some(&idle.file_identity) {
            return fallback_or_expired();
        }
        let traced = crate::phase_trace::active();
        if idle.phase_profile_enabled != traced {
            idle.store.sync_phase_profile(traced);
            idle.phase_profile_enabled = traced;
        }
        // Place the store in its stable `Rc` allocation before opening the
        // held read so `WorkReadOriginScope` keys on the same `Connection`
        // address that nested snapshots will observe.
        let store = Rc::new(idle.store);
        let mut deadline_wait = match store.enter_operation_deadline_wait() {
            Ok(wait) => wait,
            Err(error) => {
                let mapped = crate::storage::map_expired_phase_error(
                    crate::storage::WorkWriterAdmissionPhase::StoreOpen,
                    error,
                );
                if matches!(mapped, StoreError::WorkWriterAdmissionRefused { .. }) {
                    return Err(mapped);
                }
                return fallback_or_expired();
            }
        };
        // With no active operation deadline, probe reuse with a zero busy
        // timeout so lock contention falls straight to one ordinary fresh open
        // instead of stacking two 60-second SQLite busy waits.
        let saved_timeout = if deadline_wait.is_none() {
            let Ok(ordinary) = store.busy_timeout_duration() else {
                return fallback_or_expired();
            };
            if store.set_busy_timeout(std::time::Duration::ZERO).is_err() {
                return fallback_or_expired();
            }
            Some(ordinary)
        } else {
            None
        };
        let origin_scope = match store.begin_held_read() {
            Ok(scope) => scope,
            Err(error) => {
                if let Some(wait) = deadline_wait.take() {
                    store.leave_operation_deadline_wait(wait);
                }
                let mapped = crate::storage::map_expired_phase_error(
                    crate::storage::WorkWriterAdmissionPhase::StoreOpen,
                    error,
                );
                if matches!(mapped, StoreError::WorkWriterAdmissionRefused { .. }) {
                    return Err(mapped);
                }
                return fallback_or_expired();
            }
        };
        match store.revalidate_reused_read_only(idle.schema_cookie) {
            Ok(true) => {
                if let Some(ordinary) = saved_timeout
                    && store.set_busy_timeout(ordinary).is_err()
                {
                    drop(origin_scope);
                    let _ = store.end_held_read();
                    return fallback_or_expired();
                }
                Ok(IdleCheckout::Reused {
                    store,
                    origin_scope,
                    deadline_wait,
                    cache_meta: ReadCacheMeta {
                        file_identity: idle.file_identity,
                        schema_cookie: idle.schema_cookie,
                        phase_profile_enabled: idle.phase_profile_enabled,
                    },
                })
            }
            Ok(false) => {
                drop(origin_scope);
                let _ = store.end_held_read();
                if let Some(wait) = deadline_wait.take() {
                    store.leave_operation_deadline_wait(wait);
                }
                fallback_or_expired()
            }
            Err(error) => {
                drop(origin_scope);
                let _ = store.end_held_read();
                if let Some(wait) = deadline_wait.take() {
                    store.leave_operation_deadline_wait(wait);
                }
                let mapped = crate::storage::map_expired_phase_error(
                    crate::storage::WorkWriterAdmissionPhase::StoreOpen,
                    error,
                );
                if matches!(mapped, StoreError::WorkWriterAdmissionRefused { .. }) {
                    return Err(mapped);
                }
                fallback_or_expired()
            }
        }
    }

    /// Read words validate attribution, then acquire the existing store
    /// read-only for this one call (reusing the MCP service's single bounded
    /// idle read-only slot when enabled and valid, or opening fresh otherwise):
    /// they record nothing, never register a process-default session (a
    /// stateful word registers it with `register_on`, on its own guard, just
    /// before its first write), and never create or initialize a store; a path
    /// without one refuses with `store_not_initialized`. A refusal is never
    /// retried through the writable connection.
    pub(super) fn read_store_at(&self, now: DateTime<Utc>) -> Result<ReadStore, StoreError> {
        self.validate_read_attribution(now)?;
        let owner = self.read_scope_owner();
        let scoped = READ_SCOPE.with(|scope| -> Result<_, StoreError> {
            let mut scope = scope.borrow_mut();
            let Some(scope) = scope.as_mut().filter(|scope| scope.owner == owner) else {
                return Ok(None);
            };
            if scope.store.is_none() {
                let use_idle_cache = scope.allow_reuse && self.idle_read_store.is_some();
                if use_idle_cache
                    && let IdleCheckout::Reused {
                        store,
                        origin_scope,
                        deadline_wait,
                        cache_meta,
                    } = self.try_checkout_idle_read_store()?
                {
                    scope.origin_scope = Some(origin_scope);
                    scope.deadline_wait = deadline_wait;
                    scope.cache_meta = Some(cache_meta);
                    scope.store = Some(store);
                    return Ok(scope.store.clone());
                }
                if use_idle_cache && crate::storage::operation_deadline::is_expired() {
                    return Err(crate::storage::deadline_passed_for(
                        crate::storage::WorkWriterAdmissionPhase::StoreOpen,
                    ));
                }
                let before_id = use_idle_cache
                    .then(|| probe_store_file_identity(&self.database))
                    .flatten();
                let opened = if use_idle_cache {
                    SqliteStore::open_existing_read_only_with_cache_kib(
                        &self.database,
                        MCP_IDLE_READ_CACHE_KIB,
                    )
                } else {
                    SqliteStore::open_existing_read_only(&self.database)
                }
                .map_err(|error| {
                    crate::storage::map_expired_phase_error(
                        crate::storage::WorkWriterAdmissionPhase::StoreOpen,
                        error,
                    )
                })?;
                let after_id = use_idle_cache
                    .then(|| probe_store_file_identity(&self.database))
                    .flatten();
                let store = Rc::new(opened);
                let mut deadline_wait = store.enter_operation_deadline_wait().map_err(|error| {
                    crate::storage::map_expired_phase_error(
                        crate::storage::WorkWriterAdmissionPhase::StoreOpen,
                        error,
                    )
                })?;
                // Every read of this word joins one transaction, so the
                // word's parts share a single snapshot.
                let origin_scope = match store.begin_held_read() {
                    Ok(origin_scope) => origin_scope,
                    Err(error) => {
                        if let Some(wait) = deadline_wait.take() {
                            store.leave_operation_deadline_wait(wait);
                        }
                        return Err(crate::storage::map_expired_phase_error(
                            crate::storage::WorkWriterAdmissionPhase::StoreOpen,
                            error,
                        ));
                    }
                };
                let cache_meta = if let (Some(before), Some(after), Some(admitted_cookie)) =
                    (before_id, after_id, store.admitted_schema_cookie())
                    && before == after
                {
                    match store.schema_cookie() {
                        Ok(snapshot_cookie) if snapshot_cookie == admitted_cookie => {
                            Some(ReadCacheMeta {
                                file_identity: after,
                                schema_cookie: admitted_cookie,
                                phase_profile_enabled: crate::phase_trace::active(),
                            })
                        }
                        Ok(_) => None,
                        Err(error) => {
                            drop(origin_scope);
                            let _ = store.end_held_read();
                            if let Some(wait) = deadline_wait.take() {
                                store.leave_operation_deadline_wait(wait);
                            }
                            return Err(crate::storage::map_expired_phase_error(
                                crate::storage::WorkWriterAdmissionPhase::StoreOpen,
                                error,
                            ));
                        }
                    }
                } else {
                    None
                };
                scope.origin_scope = Some(origin_scope);
                scope.deadline_wait = deadline_wait;
                scope.cache_meta = cache_meta;
                scope.store = Some(store);
            }
            Ok(scope.store.clone())
        })?;
        match scoped {
            Some(store) => Ok(ReadStore(store)),
            None => Ok(ReadStore(Rc::new(
                SqliteStore::open_existing_read_only(&self.database).map_err(|error| {
                    crate::storage::map_expired_phase_error(
                        crate::storage::WorkWriterAdmissionPhase::StoreOpen,
                        error,
                    )
                })?,
            ))),
        }
    }

    fn read_scope_owner(&self) -> usize {
        std::ptr::from_ref(self) as usize
    }

    /// Runs one read word so that every read it makes on this thread shares
    /// a single read-only connection and one read transaction, opened by its
    /// first read and ended when the word returns: a word opens its store
    /// once and sees one snapshot, however many reads it makes. A word
    /// already inside such a scope keeps it. This non-`Result` wrapper stays
    /// on the fresh read-only path (never checking out or parking the MCP
    /// idle slot); `Result`-returning MCP reads use
    /// [`Self::one_read_connection_result`].
    pub(crate) fn one_read_connection<T>(&self, read: impl FnOnce() -> T) -> T {
        self.one_read_connection_inner(read, None)
    }

    /// Runs a read word on one snapshot and marks the scope tainted whenever
    /// `read` returns `Err(_)`, so any refused, cancelled, or failed read
    /// discards its read-only connection rather than parking it in the idle slot.
    pub(crate) fn one_read_connection_result<T, E>(
        &self,
        read: impl FnOnce() -> Result<T, E>,
    ) -> Result<T, E> {
        self.read_with_return_slot(read, self.idle_read_store.as_ref())
    }

    pub(crate) fn pending_search_result<T, E>(
        &self,
        pending: &PendingReadStore,
        read: impl FnOnce() -> Result<T, E>,
    ) -> Result<T, E> {
        self.read_with_return_slot(read, Some(&pending.0))
    }

    pub(crate) fn accept_search_store(&self, pending: &PendingReadStore) {
        let store = pending.0.lock().ok().and_then(|mut slot| slot.take());
        if let Some(store) = store
            && let Some(slot) = &self.idle_read_store
            && let Ok(mut idle) = slot.lock()
            && idle.is_none()
        {
            *idle = Some(store);
        }
    }

    fn read_with_return_slot<T, E>(
        &self,
        read: impl FnOnce() -> Result<T, E>,
        return_slot: Option<&Mutex<Option<IdleReadStore>>>,
    ) -> Result<T, E> {
        self.one_read_connection_inner(
            || {
                let result = read();
                if result.is_err() {
                    self.taint_read_connection();
                }
                result
            },
            return_slot,
        )
    }

    fn one_read_connection_inner<T>(
        &self,
        read: impl FnOnce() -> T,
        return_slot: Option<&Mutex<Option<IdleReadStore>>>,
    ) -> T {
        struct Restore<'a> {
            service: &'a LocalWorkService,
            return_slot: Option<&'a Mutex<Option<IdleReadStore>>>,
            previous: Option<ReadScope>,
        }
        impl Drop for Restore<'_> {
            fn drop(&mut self) {
                let ended = READ_SCOPE.with(|scope| {
                    std::mem::replace(&mut *scope.borrow_mut(), self.previous.take())
                });
                if let Some(mut ended) = ended {
                    drop(ended.origin_scope.take());
                    if let Some(store_rc) = ended.store.take() {
                        // A read-only transaction holds nothing to keep; ending
                        // it under the active operation deadline releases the
                        // snapshot before restoring the ordinary busy timeout.
                        let end_ok = store_rc.end_held_read().is_ok();
                        let wait_ok = ended.deadline_wait.take().is_none_or(|wait| {
                            store_rc.leave_operation_deadline_wait_checked(wait).is_ok()
                        });
                        let can_reuse = ended.allow_reuse
                            && !ended.tainted
                            && !std::thread::panicking()
                            && end_ok
                            && wait_ok
                            && self.service.idle_read_store.is_some();
                        if can_reuse
                            && store_rc.is_clean_idle_read_only()
                            && let Some(meta) = ended.cache_meta.take()
                            && let Ok(store) = Rc::try_unwrap(store_rc)
                            && probe_store_file_identity(&self.service.database).as_ref()
                                == Some(&meta.file_identity)
                            && let Some(slot) = self.return_slot
                            && let Ok(mut guard) = slot.lock()
                            && guard.is_none()
                        {
                            *guard = Some(IdleReadStore {
                                store,
                                file_identity: meta.file_identity,
                                schema_cookie: meta.schema_cookie,
                                phase_profile_enabled: meta.phase_profile_enabled,
                            });
                        }
                    }
                }
            }
        }
        let owner = self.read_scope_owner();
        let nested = READ_SCOPE.with(|scope| {
            scope
                .borrow()
                .as_ref()
                .is_some_and(|scope| scope.owner == owner)
        });
        if nested {
            return read();
        }
        let outer = READ_SCOPE.with(|scope| {
            scope.borrow_mut().replace(ReadScope {
                owner,
                allow_reuse: return_slot.is_some(),
                origin_scope: None,
                deadline_wait: None,
                store: None,
                cache_meta: None,
                tainted: false,
            })
        });
        let _restore = Restore {
            service: self,
            return_slot,
            previous: outer,
        };
        read()
    }

    /// The cached writable connection for the one advisory record a read
    /// word makes: the memories listing that carries a context generation.
    /// Like a read, it does not register a process-default session.
    pub(super) fn record_store_at(
        &self,
        now: DateTime<Utc>,
    ) -> Result<LockedStore<'_>, StoreError> {
        self.lock_store_at(now)
    }

    /// The writable store without registering a process-default session:
    /// for reads a word makes before it knows its request is admitted, and
    /// for request checks that need the store. A word registers on this same
    /// guard with [`Self::register_on`] before its first write.
    pub(super) fn lock_store_at(&self, now: DateTime<Utc>) -> Result<LockedStore<'_>, StoreError> {
        self.validate_read_attribution(now)?;
        self.lock_validated_store()
    }

    /// Shared admission for both cached work calls and non-registering peek.
    pub(super) fn validate_read_attribution(&self, now: DateTime<Utc>) -> Result<(), StoreError> {
        if self.actor_id.trim().is_empty() || self.session_id.0.trim().is_empty() {
            return Err(StoreError::InvalidWork(
                crate::storage::refusal_labels::UNBOUND_LOCAL_ACTOR.into(),
            ));
        }
        crate::storage::admit_session_id(&self.session_id)?;
        validate_process_default_work_session(
            &self.session_id,
            self.attribution_defaults.session,
            now,
        )
    }

    fn lock_validated_store(&self) -> Result<LockedStore<'_>, StoreError> {
        // Before opening, and before returning one already open.
        if self.read_only {
            return Err(StoreError::InvalidWork(
                "this connection is read-only and never opens the store for writing".into(),
            ));
        }
        if self.cached_store.get().is_none() {
            let opened = SqliteStore::open_unresolved(&self.database).map_err(|error| {
                crate::storage::map_expired_phase_error(
                    crate::storage::WorkWriterAdmissionPhase::StoreOpen,
                    error,
                )
            })?;
            // A simultaneous first call may win initialization. Dropping this
            // redundant opener is safe; both opened the same canonical store.
            let _ = self.cached_store.set(Mutex::new(opened));
        }
        let cached = self.cached_store.get().ok_or_else(|| {
            StoreError::InvalidWorkProjection(
                "local work service could not initialize its SQLite connection".into(),
            )
        })?;
        let started = crate::phase_trace::start();
        let mutex_started = crate::diagnostics::transaction::mutex_start();
        let store = match crate::storage::operation_deadline::current() {
            None => cached.lock(),
            // Another call on this service, such as a concurrent MCP word,
            // may hold the connection; an operation's deadline ends this wait
            // as it ends the waits for SQLite's own locks.
            Some(deadline) => {
                let mut warning = None;
                loop {
                    match cached.try_lock() {
                        Ok(store) => break Ok(store),
                        Err(std::sync::TryLockError::Poisoned(poisoned)) => break Err(poisoned),
                        Err(std::sync::TryLockError::WouldBlock) => {
                            warning.get_or_insert_with(|| {
                                crate::operation_time::Warning::start("store connection wait")
                            });
                            // Never sleep past the deadline, and read the clock
                            // again before the next try, so no try comes after it.
                            let left = deadline.saturating_duration_since(
                                crate::storage::operation_deadline::now(),
                            );
                            if !left.is_zero() {
                                crate::storage::operation_deadline::wait_pause(
                                    left.min(CONNECTION_POLL),
                                );
                            }
                            if crate::storage::operation_deadline::now() >= deadline {
                                crate::diagnostics::transaction::mutex_finished(mutex_started);
                                crate::phase_trace::finish(
                                    crate::phase_trace::Phase::StoreMutexWait,
                                    started,
                                );
                                return Err(connection_busy_past_deadline());
                            }
                        }
                    }
                }
            }
        };
        crate::diagnostics::transaction::mutex_finished(mutex_started);
        crate::phase_trace::finish(crate::phase_trace::Phase::StoreMutexWait, started);
        let guard = store.map_err(|_| {
            StoreError::InvalidWorkProjection(
                "local work service SQLite connection lock is poisoned".into(),
            )
        })?;
        // When an operation deadline is active, bound SQLite lock waits on the
        // cached connection for the full duration this guard is held (covering
        // target resolution, preflight reads, writes, and post-commit reads).
        let wait = guard.enter_operation_deadline_wait()?;
        Ok(LockedStore { guard, wait })
    }

    pub(crate) fn diagnostic_store_fingerprint(&self) -> crate::diagnostics::Fingerprint {
        crate::diagnostics::Fingerprint::store(&self.database)
    }

    #[cfg(test)]
    pub(super) fn store(&self) -> Result<LockedStore<'_>, StoreError> {
        self.store_at(Utc::now())
    }

    pub(super) fn protocol_intent<'a, T>(&'a self, input: &'a T) -> WorkProtocolIntent<'a, T> {
        WorkProtocolIntent {
            project_id: &self.project_id,
            session_id: &self.session_id,
            actor_id: &self.actor_id,
            source_skill: self.source_skill.as_deref(),
            input,
        }
    }

    pub(super) fn protocol_basis(
        &self,
        store: &SqliteStore,
        bind_focus: bool,
        include_handoffs: bool,
        target: Option<WorkId>,
        now: DateTime<Utc>,
    ) -> Result<WorkProtocolBasis, StoreError> {
        if !bind_focus {
            return Ok(WorkProtocolBasis {
                focused_work: None,
                claim: None,
                handoffs: Vec::new(),
            });
        }
        // The item, its claim and its handoff offers are compared as one
        // basis, so they come from one commit even before a write opens.
        store.work_read_snapshot(|store| {
            let work = self.focused_item(store, target, now)?;
            Ok(WorkProtocolBasis {
                claim: store.current_work_claim(work.work_id)?,
                handoffs: if include_handoffs {
                    store.work_handoff_offers(work.work_id)?
                } else {
                    Vec::new()
                },
                focused_work: Some(work),
            })
        })
    }

    /// The protocol basis of a core operation that may act on the ambient
    /// focus: [`Self::protocol_basis`] for a named target. With none, the
    /// operation follows the agent words' implicit-target rule: when the
    /// focus is not an item this session holds while it holds other live
    /// claims in the project, it is refused with
    /// [`StoreError::WorkImplicitTargetConflict`] and nothing is recorded.
    /// The focus, its claim and the session's held claims come from one
    /// snapshot, and the basis returned is the one checked, so a concurrent
    /// focus change cannot pass the check and then redirect the write.
    ///
    /// A retry of an act already admitted is exempt, so a lost response is
    /// answered even after the focus moved: a caller key under which this
    /// session began an attempt of the same intent that finished, or whose
    /// core write `core_operation` committed before the attempt could finish.
    /// Any other request with that key, and an attempt that wrote nothing,
    /// is checked like a new act.
    #[allow(
        clippy::too_many_arguments,
        reason = "the retry exemption needs the operation, its key, its intent and its core write"
    )]
    pub(super) fn ambient_protocol_basis<T: Serialize>(
        &self,
        store: &SqliteStore,
        target: Option<WorkId>,
        operation: &str,
        core_operation: &str,
        caller_key: &str,
        intent: &WorkProtocolIntent<'_, T>,
        now: DateTime<Utc>,
    ) -> Result<WorkProtocolBasis, StoreError> {
        if target.is_some()
            || self.admitted_retry(store, operation, core_operation, caller_key, intent)?
        {
            return self.protocol_basis(store, true, false, target, now);
        }
        store.work_read_snapshot(|store| {
            let work = self.focused_item(store, None, now)?;
            let claim = store.current_work_claim(work.work_id)?;
            let held = store.work_held_refs_in_project(&self.project_id, &self.session_id, now)?;
            match self.implicit_target_refusal(
                operation,
                ImplicitTargetRule::FocusHeld,
                &work,
                claim.as_ref(),
                held,
                now,
            ) {
                Some(refusal) => Err(refusal),
                None => Ok(WorkProtocolBasis {
                    focused_work: Some(work),
                    claim,
                    handoffs: Vec::new(),
                }),
            }
        })
    }

    /// The refusal a core `operation` that named no item meets on the focus
    /// `work`, read with its `claim` and this session's live claims `held`
    /// (in ref order) in one snapshot, or `None` when it acts on the focus.
    /// A focus the session does not hold is refused while it holds other
    /// work, as the agent words refuse it; a held focus is refused only under
    /// [`ImplicitTargetRule::SoleClaim`] while another claim is live beside
    /// it, as a bare `done` or `evaluate` is.
    pub(super) fn implicit_target_refusal(
        &self,
        operation: &str,
        rule: ImplicitTargetRule,
        work: &WorkItem,
        claim: Option<&WorkClaim>,
        held: Vec<(WorkId, String)>,
        now: DateTime<Utc>,
    ) -> Option<StoreError> {
        if held.iter().any(|(work_id, _)| *work_id == work.work_id) {
            if rule == ImplicitTargetRule::SoleClaim && held.len() > 1 {
                let held: Vec<String> = held.into_iter().map(|(_, short_ref)| short_ref).collect();
                return Some(StoreError::WorkBareTargetAmbiguous(Box::new(
                    crate::storage::BareTargetAmbiguity::new(operation, &work.short_ref, &held),
                )));
            }
            return None;
        }
        let others: Vec<String> = held
            .into_iter()
            .filter(|(work_id, _)| *work_id != work.work_id)
            .map(|(_, short_ref)| short_ref)
            .collect();
        if others.is_empty() {
            return None;
        }
        let held_elsewhere = claim.is_some_and(|claim| {
            claim.state == crate::domain::WorkClaimState::Active
                && claim.expires_at > now
                && claim.holder != self.session_id
        });
        let focus_state = if held_elsewhere {
            crate::storage::ImplicitFocusState::HeldElsewhere
        } else if work.lifecycle != crate::domain::WorkLifecycle::Open {
            crate::storage::ImplicitFocusState::NotOpen
        } else {
            crate::storage::ImplicitFocusState::Unclaimed
        };
        let more = others
            .len()
            .saturating_sub(crate::storage::IMPLICIT_TARGET_HELD_SHOWN);
        Some(StoreError::WorkImplicitTargetConflict(Box::new(
            crate::storage::ImplicitTargetConflict {
                operation: operation.to_owned(),
                focus: work.short_ref.clone(),
                focus_state,
                focus_lifecycle: work.lifecycle,
                held: others
                    .into_iter()
                    .take(crate::storage::IMPLICIT_TARGET_HELD_SHOWN)
                    .collect(),
                more,
            },
        )))
    }

    /// Whether a keyed request repeats an act this session already admitted:
    /// its attempt for the same intent finished, or its core write committed.
    fn admitted_retry<T: Serialize>(
        &self,
        store: &SqliteStore,
        operation: &str,
        core_operation: &str,
        caller_key: &str,
        intent: &WorkProtocolIntent<'_, T>,
    ) -> Result<bool, StoreError> {
        let caller_key = caller_key.trim();
        if caller_key.is_empty() {
            return Ok(false);
        }
        Ok(
            match store.work_protocol_attempt_finished(
                &self.project_id,
                &self.session_id,
                operation,
                caller_key,
                CanonicalObject::freeze(intent)?.key(),
            )? {
                None => false,
                Some(true) => true,
                Some(false) => store
                    .work_operation_result_value(
                        core_operation,
                        &self.core_operation_key(operation, caller_key, core_operation)?,
                    )?
                    .is_some(),
            },
        )
    }

    /// The core idempotency key of every service operation except a plan:
    /// proposals of a root or a decomposition, updates, completion and
    /// handoff. Plans never use it: storage derives a plan's key itself, from
    /// a different tuple with no `work:` prefix (see `plan_operation_key`),
    /// and the two must stay apart or stored plans stop replaying.
    pub(super) fn core_operation_key(
        &self,
        protocol_operation: &str,
        caller_key: &str,
        core_operation: &str,
    ) -> Result<String, StoreError> {
        let object = CanonicalObject::freeze(&WorkCoreOperationKey {
            project_id: &self.project_id,
            session_id: &self.session_id,
            protocol_operation,
            caller_key,
            core_operation,
        })?;
        Ok(format!("work:{}", object.key().as_str()))
    }

    /// Uses the caller's key when one was supplied; otherwise derives one from
    /// the session, operation, focused work, and canonical intent, so an
    /// identical call replays and a different call is a new attempt.
    pub(super) fn effective_idempotency_key<T: Serialize>(
        &self,
        caller_key: &str,
        protocol_operation: &str,
        basis: &WorkProtocolBasis,
        intent: &WorkProtocolIntent<'_, T>,
        now: DateTime<Utc>,
    ) -> Result<String, StoreError> {
        let caller_key = caller_key.trim();
        if !caller_key.is_empty() {
            return Ok(caller_key.to_owned());
        }
        let intent = CanonicalObject::freeze(intent)?;
        if protocol_operation == crate::storage::DECOMPOSE_PROTOCOL_OPERATION {
            return self.decomposition_idempotency_key(basis, intent.key());
        }
        if protocol_operation == REJECT_PROTOCOL_OPERATION {
            return self.rejection_idempotency_key(basis, intent.key());
        }
        if protocol_operation == "work_complete" {
            // Unlinked keyless completion belongs to one run: sealing keeps
            // its identity, while reopen/new run makes the same intent fresh.
            // A runless restored item uses None until a claim bootstraps it.
            let identity = CanonicalObject::freeze(&serde_json::json!({
                "project": self.project_id,
                "session": self.session_id,
                "operation": protocol_operation,
                "work": basis.focused_work.as_ref().map(|work| work.work_id),
                "run": basis.completion_run_id(),
                "intent": intent.key(),
            }))?;
            return Ok(format!("completion:{}", identity.key()));
        }
        let basis_object = CanonicalObject::freeze(&basis.retry_stable())?;
        let object = CanonicalObject::freeze(&WorkDerivedKey {
            project_id: &self.project_id,
            session_id: &self.session_id,
            protocol_operation,
            focused_work_id: basis.focused_work.as_ref().map(|work| work.work_id),
            basis: basis_object.key(),
            claim_live: basis
                .claim
                .as_ref()
                .map(|claim| claim.state == WorkClaimState::Active && claim.expires_at > now),
            intent: intent.key(),
        })?;
        Ok(format!("auto:{}", object.key().as_str()))
    }

    /// Starts a journal of this connection's focus moves for one word; the
    /// word takes the net change when it finishes.
    pub(crate) fn focus_journal(&self) -> crate::storage::FocusJournal {
        crate::storage::FocusJournal::begin(&self.project_id, &self.session_id)
    }

    /// The project's active acceptance-evaluation policy.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the store or its control policy cannot be
    /// read.
    pub(crate) fn acceptance_evaluation_policy(
        &self,
        now: DateTime<Utc>,
    ) -> Result<crate::domain::AcceptanceEvaluationPolicy, StoreError> {
        self.lock_store_at(now)?.acceptance_evaluation_policy()
    }

    /// The keyless attempt identity of clearing one named blocker: this
    /// session's clear of that blocker on that item, with the same canonical
    /// intent. It leaves out the item's revision, which the clear itself
    /// bumps, so repeating the call finds the attempt it made. The attempt's
    /// recorded basis still refuses an unfinished retry after the item
    /// changed.
    pub(super) fn selected_unblock_idempotency_key<T: Serialize>(
        &self,
        basis: &WorkProtocolBasis,
        blocker_id: &str,
        intent: &WorkProtocolIntent<'_, T>,
    ) -> Result<String, StoreError> {
        let work = basis.focused_work.as_ref().ok_or_else(|| {
            StoreError::InvalidWorkProjection("a selected unblock has no bound item".into())
        })?;
        let intent = CanonicalObject::freeze(intent)?;
        let key = CanonicalObject::freeze(&serde_json::json!({
            "project": self.project_id,
            "session": self.session_id,
            "operation": "work_update:unblock",
            "work": work.work_id,
            "blocker": blocker_id,
            "intent": intent.key(),
        }))?;
        Ok(format!("auto:{}", key.key().as_str()))
    }

    /// Resolves and selects an optional target for explicit navigation.
    /// The session registers after the named target resolves, even when no
    /// target is named. Mutations use `prepare_target` to defer navigation
    /// until success instead.
    pub(super) fn bind_target(
        &self,
        store: &mut SqliteStore,
        work_ref: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<Option<WorkId>, StoreError> {
        let target = self.prepare_target(store, work_ref, now)?;
        if let Some(target) = target {
            store.focus_work_session(&self.project_id, &self.session_id, target, now)?;
        }
        Ok(target)
    }

    /// Resolves and registers at the existing admission boundary without
    /// navigating. A mutation retains this pinned target through its refusal
    /// and replay paths, then selects it only on success.
    pub(super) fn prepare_target(
        &self,
        store: &mut SqliteStore,
        work_ref: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<Option<WorkId>, StoreError> {
        let target = self.resolve_target(store, work_ref)?;
        self.register_on(store, now)?;
        Ok(target)
    }

    /// Navigation is a separate transaction after the service result is
    /// ready. A refusal neither selects focus nor discards staged delivery.
    /// The focus journal records the binding from this actual transaction.
    pub(super) fn focus_result<T>(
        &self,
        store: &mut SqliteStore,
        target: Option<WorkId>,
        result: Result<T, StoreError>,
        now: DateTime<Utc>,
    ) -> Result<T, StoreError> {
        let result = result?;
        if let Some(target) = target {
            store.focus_work_session(&self.project_id, &self.session_id, target, now)?;
        }
        Ok(result)
    }

    /// Peer and late evidence retain the admission-basis navigation policy.
    pub(super) fn focus_held_result<T>(
        &self,
        store: &mut SqliteStore,
        target: Option<WorkId>,
        claim: Option<&WorkClaim>,
        result: Result<T, StoreError>,
        now: DateTime<Utc>,
    ) -> Result<T, StoreError> {
        let result = result?;
        self.focus_if_held(store, target, claim, now)?;
        Ok(result)
    }

    /// The item a request acts on, read without navigating: the named item,
    /// or the session's current focus when none is named. A request can then
    /// be refused for a relation it has with its own target before focus
    /// moves or an attempt is written.
    pub(super) fn preview_target(
        &self,
        store: &SqliteStore,
        work_ref: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<Option<WorkItem>, StoreError> {
        if let Some(reference) = work_ref {
            return store
                .resolve_work_ref(&self.project_id, reference)
                .map(Some);
        }
        store
            .work_session_state(&self.project_id, &self.session_id, now)?
            .focused_work_id
            .map(|work| store.resolve_work_ref(&self.project_id, &work.0.to_string()))
            .transpose()
    }

    /// The item a request's own refs are compared with before focus moves or
    /// an attempt is written: the item it names, or else the current focus.
    /// A request naming no item that repeats an act this session already
    /// admitted gets none, since the focus may have moved since then and the
    /// comparison must not stand in front of its replay.
    #[allow(
        clippy::too_many_arguments,
        reason = "the retry exemption needs the operation, its key, its intent and its core write"
    )]
    pub(super) fn preflight_target<T: Serialize>(
        &self,
        store: &SqliteStore,
        work_ref: Option<&str>,
        operation: &str,
        core_operation: &str,
        caller_key: &str,
        intent: &WorkProtocolIntent<'_, T>,
        now: DateTime<Utc>,
    ) -> Result<Option<WorkItem>, StoreError> {
        if work_ref.is_none()
            && self.admitted_retry(store, operation, core_operation, caller_key, intent)?
        {
            return Ok(None);
        }
        self.preview_target(store, work_ref, now)
    }

    /// Resolves an optional caller-supplied target without moving focus.
    pub(super) fn resolve_target(
        &self,
        store: &SqliteStore,
        work_ref: Option<&str>,
    ) -> Result<Option<WorkId>, StoreError> {
        work_ref
            .map(|work_ref| {
                store
                    .resolve_work_ref(&self.project_id, work_ref)
                    .map(|work| work.work_id)
            })
            .transpose()
    }

    /// Makes `target` the ambient focus only when this session holds its live
    /// claim. A word acting on someone else's item (a peer's note, a late
    /// gate, an independent evaluation) leaves focus, and so the claim the
    /// session's next host turn binds, where it was.
    pub(super) fn focus_if_held(
        &self,
        store: &mut SqliteStore,
        target: Option<WorkId>,
        claim: Option<&WorkClaim>,
        now: DateTime<Utc>,
    ) -> Result<(), StoreError> {
        if let Some(target) = target
            && claim.is_some_and(|claim| {
                claim.holder == self.session_id
                    && claim.state == WorkClaimState::Active
                    && claim.expires_at > now
            })
        {
            store.focus_work_session(&self.project_id, &self.session_id, target, now)?;
        }
        Ok(())
    }

    /// Whether a record was made by this reader's own actor in another
    /// session, with both sides asserted rather than defaulted: the same
    /// byte-exact actor id, recorded as the agent words record, at asserted
    /// assurance, with no shell-default marker on either side. A defaulted
    /// actor id names a machine user, not an agent, so it never relates
    /// sessions. The relation is for navigation and display only; it grants
    /// nothing.
    pub(crate) fn same_asserted_actor_elsewhere(&self, actor: &ActorContext) -> bool {
        self.attribution_defaults.actor.is_none()
            && actor.actor_id == self.actor_id
            && actor.actor_kind == super::WORD_ACTOR_KIND
            && actor.assurance == AssuranceLevel::Asserted
            && !actor.actor_defaulted()
            && actor
                .session_id
                .as_ref()
                .is_some_and(|session| *session != self.session_id)
    }

    pub(super) fn actor(&self, tool_name: &str, reason: &str) -> ActorContext {
        let mut provenance_chain = vec![ProvenanceLink {
            relation: ProvenanceRelation::AssertedBy,
            source: self.actor_id.clone(),
            reference: Some(self.session_id.0.clone()),
        }];
        if let Some(source) = self.attribution_defaults.actor {
            provenance_chain.push(ProvenanceLink {
                relation: ProvenanceRelation::DerivedFrom,
                source: match source {
                    WorkActorDefaultSource::OsUserEnvironment => {
                        crate::domain::DEFAULTED_OS_USER_ACTOR_SOURCE
                    }
                    WorkActorDefaultSource::ProcessFallback => {
                        crate::domain::DEFAULTED_PROCESS_ACTOR_SOURCE
                    }
                }
                .into(),
                reference: Some(crate::domain::DEFAULTED_ACTOR_REFERENCE.into()),
            });
        }
        if self.attribution_defaults.session {
            provenance_chain.push(ProvenanceLink {
                relation: ProvenanceRelation::DerivedFrom,
                source: crate::domain::DEFAULTED_PROCESS_SESSION_SOURCE.into(),
                reference: Some(crate::domain::DEFAULTED_SESSION_REFERENCE.into()),
            });
        }
        if let Some(actor_context) = &self.actor_context {
            provenance_chain.push(ProvenanceLink {
                relation: ProvenanceRelation::DerivedFrom,
                source: actor_context.clone(),
                reference: Some(ACTOR_CONTEXT_PROVENANCE_REFERENCE.into()),
            });
        }
        if self.actor_context_normalized {
            provenance_chain.push(ProvenanceLink {
                relation: ProvenanceRelation::DerivedFrom,
                source: "actor_context:normalized".into(),
                reference: Some(ACTOR_CONTEXT_NORMALIZED_REFERENCE.into()),
            });
        }
        ActorContext {
            actor_id: self.actor_id.clone(),
            actor_kind: super::WORD_ACTOR_KIND.into(),
            assurance: AssuranceLevel::Asserted,
            run_id: None,
            session_id: Some(self.session_id.clone()),
            source_tool: Some(tool_name.into()),
            source_skill: self.source_skill.clone(),
            provenance_chain,
            reason: reason.into(),
        }
    }

    pub(super) fn post_completion_actor(&self, tool_name: &str, reason: &str) -> ActorContext {
        let mut actor = self.actor(tool_name, reason);
        actor.provenance_chain.push(ProvenanceLink {
            relation: ProvenanceRelation::DerivedFrom,
            source: POST_COMPLETION_EVIDENCE_PROVENANCE_SOURCE.into(),
            reference: Some(POST_COMPLETION_EVIDENCE_PROVENANCE_REFERENCE.into()),
        });
        actor
    }

    pub(super) fn non_holder_note_actor(&self) -> ActorContext {
        crate::domain::non_holder_note_actor(
            self.actor("work_update", "record a non-holder work observation"),
        )
    }

    pub(super) fn focused_item(
        &self,
        store: &SqliteStore,
        target: Option<WorkId>,
        now: DateTime<Utc>,
    ) -> Result<WorkItem, StoreError> {
        let focused = match target {
            Some(work_id) => Some(work_id),
            None => {
                store
                    .work_session_state(&self.project_id, &self.session_id, now)?
                    .focused_work_id
            }
        };
        focused
            .map(|work_id| store.get_work_item(work_id))
            .transpose()?
            .ok_or_else(|| {
                StoreError::InvalidWork(
                    "this session has no focused work; call work_focus first".into(),
                )
            })
    }

    pub(super) fn require_protocol_claim(
        &self,
        store: &SqliteStore,
        basis: &WorkProtocolBasis,
        work: &WorkItem,
        now: DateTime<Utc>,
    ) -> Result<WorkClaim, StoreError> {
        let claim = self.protocol_holder_claim(store, basis, work)?;
        if claim.expires_at <= now {
            return Err(StoreError::WorkClaimLapsed {
                work: work.work_id,
                expired_at: claim.expires_at,
            });
        }
        Ok(claim.clone())
    }

    pub(super) fn refuse_pending_holder_transfer(
        &self,
        store: &SqliteStore,
        retained_basis: Option<&serde_json::Value>,
    ) -> Result<(), StoreError> {
        let Some(basis) = retained_basis else {
            return Ok(());
        };
        let basis: WorkProtocolBasis = serde_json::from_value(basis.clone())?;
        if let Some(claim) = basis.claim.filter(|claim| claim.holder == self.session_id)
            && let Some(error) = store.claim_transfer_refusal(
                claim.work_id,
                claim.run_id,
                &claim.holder,
                Some(claim.fence),
            )?
        {
            return Err(error);
        }
        Ok(())
    }

    pub(super) fn protocol_holder_claim<'a>(
        &self,
        store: &SqliteStore,
        basis: &'a WorkProtocolBasis,
        work: &WorkItem,
    ) -> Result<&'a WorkClaim, StoreError> {
        if let Some(claim) = &basis.claim
            && claim.work_id == work.work_id
            && claim.state == WorkClaimState::Active
            && claim.holder == self.session_id
        {
            return Ok(claim);
        }
        if let Some(run) = work.active_run_id
            && let Some(error) =
                store.claim_transfer_refusal(work.work_id, run, &self.session_id, None)?
        {
            return Err(error);
        }
        Err(StoreError::WorkClaimMismatch { work: work.work_id })
    }

    pub(super) fn planning_authority(
        &self,
        claim: Option<&WorkClaim>,
        work: &WorkItem,
        now: DateTime<Utc>,
    ) -> WorkPlanningAuthority {
        if let Some(claim) = claim
            && claim.work_id == work.work_id
            && claim.state == WorkClaimState::Active
            && claim.holder == self.session_id
            && claim.expires_at > now
        {
            return WorkPlanningAuthority::Claim {
                run_id: claim.run_id,
                holder: claim.holder.clone(),
                claim_id: claim.claim_id,
                claim_fence: claim.fence,
            };
        }
        WorkPlanningAuthority::Project
    }

    pub(super) fn focus_view(
        &self,
        store: &SqliteStore,
        work_id: WorkId,
        with_memories: bool,
        with_latest_evidence: bool,
        now: DateTime<Utc>,
    ) -> Result<WorkFocusView, StoreError> {
        // One view, one commit: its rows are cross-checked against each other.
        let mut view = store.work_read_snapshot(|store| {
            self.focus_view_for_projection(
                store,
                work_id,
                with_memories,
                with_latest_evidence,
                FocusText::Summary,
                now,
            )
        })?;
        fit_focus_response(&mut view)?;
        ensure_agent_response_budget(&view, "work_focus")?;
        Ok(view)
    }

    pub(super) fn focus_view_settled_in_scope(
        &self,
        store: &SqliteStore,
        work_id: WorkId,
        with_memories: bool,
        with_latest_evidence: bool,
        now: DateTime<Utc>,
        scope: &crate::storage::RootReadScope<'_>,
    ) -> Result<WorkFocusView, StoreError> {
        let mut view = self.focus_view_in_scope(
            store,
            work_id,
            with_memories,
            with_latest_evidence,
            FocusText::Summary,
            now,
            scope,
        )?;
        fit_focus_response(&mut view)?;
        ensure_agent_response_budget(&view, "work_focus")?;
        Ok(view)
    }

    // Count and field bounds apply here; only the emitted representation may
    // decide whether whole rows need shedding for bytes.
    #[allow(
        clippy::too_many_lines,
        reason = "the bounded focus packet is assembled in one place so every relation and omission limit is visible"
    )]
    pub(super) fn focus_view_for_projection(
        &self,
        store: &SqliteStore,
        work_id: WorkId,
        with_memories: bool,
        with_latest_evidence: bool,
        text: FocusText,
        now: DateTime<Utc>,
    ) -> Result<WorkFocusView, StoreError> {
        store.work_root_read_snapshot(|scope| {
            self.focus_view_in_scope(
                store,
                work_id,
                with_memories,
                with_latest_evidence,
                text,
                now,
                scope,
            )
        })
    }

    #[allow(
        clippy::too_many_lines,
        clippy::too_many_arguments,
        reason = "the bounded focus packet and explicit read scope stay contiguous"
    )]
    fn focus_view_in_scope(
        &self,
        store: &SqliteStore,
        work_id: WorkId,
        with_memories: bool,
        with_latest_evidence: bool,
        text: FocusText,
        now: DateTime<Utc>,
        scope: &crate::storage::RootReadScope<'_>,
    ) -> Result<WorkFocusView, StoreError> {
        let session = store.work_session_state(&self.project_id, &self.session_id, now)?;
        let WorkGuidance {
            status,
            allowed_next,
            waivable_required_children,
            claim,
            handoffs,
        } = self.work_guidance_in_scope(store, work_id, now, scope)?;
        // These summaries describe the current run; raw offer history remains
        // available to protocol validation and canonical inspection.
        let handoffs = handoffs
            .into_iter()
            .filter(|offer| {
                status.work.lifecycle == crate::WorkLifecycle::Open
                    && status.work.active_run_id == Some(offer.run_id)
            })
            .collect::<Vec<_>>();
        let run = if let Some(run_id) = status.work.active_run_id {
            Some(store.get_work_run(run_id)?)
        } else {
            store.latest_work_run(work_id)?
        };
        let (completed_by_record, completion_origin_error_class) =
            match store.work_completed_by_restored_record(work_id) {
                Ok(restored) => (restored, None),
                Err(error) => (false, Some(super::advisory_error_class(&error))),
            };
        let (acceptance_evidence, acceptance_evidence_error_class) =
            if matches!(text, FocusText::Full)
                && status.work.lifecycle == crate::WorkLifecycle::Completed
                && !completed_by_record
                && completion_origin_error_class.is_none()
            {
                match super::acceptance::for_completed_run(store, run.as_ref(), work_id) {
                    Ok(facts) => (Some(facts), None),
                    Err(error) => (None, Some(super::advisory_error_class(&error))),
                }
            } else {
                (None, completion_origin_error_class)
            };
        let obligation_records = run
            .as_ref()
            .map(|run| store.work_run_obligations(run.run_id))
            .transpose()?
            .unwrap_or_default();
        let obligation_page = disclosed_work_obligation_page(
            store,
            &obligation_records,
            run.as_ref()
                .is_some_and(super::projection::obligations_are_historical),
        )?;
        // A historical page owes nothing, so it shows no evaluation rows.
        let evaluation_obligation_rows_visible = obligation_page
            .items
            .iter()
            .filter(|item| {
                !obligation_page.historical && item.state == crate::WorkObligationState::Open
            })
            .count();
        let mut evidence_count = run
            .as_ref()
            .map(|run| store.work_run_evidence_count(run.run_id))
            .transpose()?
            .unwrap_or_default();
        let evidence_candidates = run
            .as_ref()
            .map(|run| store.work_run_evidence_projection(run.run_id, MAX_FOCUS_RELATIONS))
            .transpose()?
            .unwrap_or_default();
        let evidence = prioritized_focus_evidence(evidence_candidates);
        let native_evidence_items = run
            .as_ref()
            .map(|run| {
                evidence
                    .iter()
                    .map(|evidence_id| work_evidence_summary(store, run.run_id, evidence_id))
                    .collect::<Result<Vec<_>, _>>()
            })
            .transpose()?
            .unwrap_or_default();
        let native_latest_evidence_item = if with_latest_evidence {
            run.as_ref()
                .map(|run| {
                    store
                        .latest_work_run_evidence(run.run_id)?
                        .map(|evidence_id| work_evidence_summary(store, run.run_id, &evidence_id))
                        .transpose()
                })
                .transpose()?
                .flatten()
        } else {
            None
        };
        let restored_evidence = store.restored_work_evidence(work_id)?;
        evidence_count = evidence_count.saturating_add(restored_evidence.len());
        let mut evidence_items = Vec::with_capacity(
            restored_evidence
                .len()
                .saturating_add(native_evidence_items.len()),
        );
        for (evidence_id, evidence) in restored_evidence {
            evidence_items.push(restored_work_evidence_summary(evidence_id, &evidence)?);
        }
        let restored_latest_evidence_item = with_latest_evidence
            .then(|| evidence_items.last().cloned())
            .flatten();
        evidence_items.extend(native_evidence_items);
        if evidence_items.len() > MAX_FOCUS_RELATIONS {
            evidence_items.drain(..evidence_items.len() - MAX_FOCUS_RELATIONS);
        }
        let mut latest_evidence_item = if completed_by_record {
            restored_latest_evidence_item.or(native_latest_evidence_item)
        } else {
            native_latest_evidence_item.or(restored_latest_evidence_item)
        };
        let (observation_count, observations) =
            store.work_observation_tail(work_id, MAX_FOCUS_RELATIONS)?;
        evidence_count = evidence_count.saturating_add(observation_count);
        let mut latest_position = if with_latest_evidence && !observations.is_empty() {
            latest_evidence_item
                .as_ref()
                .map(|latest| {
                    store.work_root_object_position(status.work.root_id, &latest.evidence)
                })
                .transpose()?
        } else {
            None
        };
        let observation_slots = MAX_FOCUS_RELATIONS.saturating_sub(evidence_items.len());
        let omitted_observations = observations.len().saturating_sub(observation_slots);
        for (index, (observation_id, observation)) in observations.into_iter().enumerate() {
            let summary = work_observation_summary(observation_id, &observation);
            if with_latest_evidence {
                let position =
                    store.work_root_object_position(status.work.root_id, &summary.evidence)?;
                if latest_position.is_none_or(|latest| latest < position) {
                    latest_evidence_item = Some(summary.clone());
                    latest_position = Some(position);
                }
            }
            // Keep the existing native/restored evidence priority. Peer notes
            // fill spare slots; the latest note is also exposed separately.
            if index >= omitted_observations {
                evidence_items.push(summary);
            }
        }
        if with_latest_evidence {
            // Show emits its page in the item's dense root-work feed order,
            // which every row has; asserted timestamps stay metadata. Only the
            // position is recorded here, so selection and priority are unchanged.
            for item in evidence_items
                .iter_mut()
                .chain(latest_evidence_item.as_mut())
            {
                item.root_position =
                    Some(store.work_root_object_position(status.work.root_id, &item.evidence)?);
            }
        }
        let history_total = store.work_event_count(work_id)?;
        let mut history = Vec::new();
        for entry in store.work_event_tail(work_id, MAX_FOCUS_HISTORY)? {
            let event = store
                .get::<crate::WorkEvent>(&entry.object_id)?
                .ok_or_else(|| {
                    StoreError::InvalidWorkProjection(format!(
                        "root-work feed object {} is missing",
                        entry.object_id
                    ))
                })?;
            if event.work_id != work_id {
                return Err(StoreError::InvalidWorkProjection(format!(
                    "targeted history returned event for {} while loading {}",
                    event.work_id.0, work_id.0
                )));
            }
            // One read of the event's facts serves the stored summary and the
            // transient display.
            let display =
                super::history_display::HistoryDisplay::load(store, &event, &entry.position)?;
            let summary = display.stored_summary();
            history.push(WorkChange {
                sealed_source: None,
                history_display: Some(display),
                capture: None,
                completion_checkpoint: None,
                display_producer: Some(super::views::DisplayProducer::of(&event.actor)),
                from_current_session: event.actor.session_id.as_ref() == Some(&self.session_id),
                entry,
                delivery: WorkChangeProjection::Visible(summary),
            });
        }
        // A correction is advisory: damaged proof must not hide intact work.
        // Strict capture and audit paths still validate the same proof.
        let (restored_records, restored_layer_error) =
            store.work_restored_records_advisory(work_id)?;
        let completion_view = store.task_sync_completion_projection_view(
            work_id,
            status.work.lifecycle == crate::WorkLifecycle::Completed,
            !restored_records.is_empty(),
        )?;
        let (correction, mut revised_completion_text_error_class) = match completion_view.correction
        {
            Ok(correction) => (correction, None),
            Err(error) => (None, Some(super::advisory_error_class(&error).to_owned())),
        };
        if let Some(error) = restored_layer_error {
            revised_completion_text_error_class
                .get_or_insert_with(|| super::advisory_error_class(&error).to_owned());
        }
        let superseded_sets = match completion_view.superseded {
            Ok(sets) => sets,
            Err(error) => {
                revised_completion_text_error_class
                    .get_or_insert_with(|| super::advisory_error_class(&error).to_owned());
                crate::storage::SupersededCompletionSets::default()
            }
        };
        let revised_completion_text = correction
            .as_ref()
            .map(|(_, current)| compact_text(current));
        let revised_completion_text_bytes = correction.as_ref().map(|(_, current)| current.len());
        let restored_history = restored_history_view(
            restored_records,
            &superseded_sets,
            revised_completion_text_error_class.is_some(),
        );
        #[cfg(test)]
        if matches!(text, FocusText::Full)
            && let Some(hook) = &self.focus_children_hook
        {
            hook.entered.wait();
            hook.release.wait();
        }
        let mut children = store.work_children(work_id)?;
        let child_obligations = if matches!(text, FocusText::Full) && !children.is_empty() {
            Some(super::focus::child_obligations(
                store,
                &status.work,
                run.as_ref(),
                &children,
                scope,
            )?)
        } else {
            None
        };
        // Put unfinished children first inside the bounded relation prefix so
        // terminal history cannot hide work that still needs attention.
        // Stable sorting retains the store's stable id order within each
        // lifecycle group.
        children.sort_by_key(|child| child_lifecycle_priority(child.lifecycle));
        let child_count = children.len();
        let unfinished_child_count = children
            .iter()
            .take_while(|child| child_lifecycle_is_unfinished(child.lifecycle))
            .count();
        let visible_child_count = child_count.min(MAX_FOCUS_RELATIONS);
        let visible_unfinished_child_count = unfinished_child_count.min(visible_child_count);
        let terminal_child_count = child_count - unfinished_child_count;
        let visible_terminal_child_count = visible_child_count - visible_unfinished_child_count;
        let prerequisite_page =
            store.work_prerequisites_with_state(work_id, MAX_FOCUS_RELATIONS)?;
        // The work-memory index is bound to the session's persisted focus; an
        // inspection of another item carries no memory index.
        let memories = if with_memories {
            store.search_work_memories(
                &self.project_id,
                work_id,
                &self.session_id,
                &self.actor_id,
                None,
                Some(MAX_FOCUS_MEMORIES + 1),
            )?
        } else {
            Vec::new()
        };
        let mut omissions = Vec::new();
        let blockers = status.blockers.clone();
        if unfinished_child_count > visible_unfinished_child_count {
            omissions.push(WorkSectionOmission {
                section: WorkNextSection::Focus,
                reason: WorkSectionOmissionReason::UnfinishedChildCountLimit,
                omitted_count: unfinished_child_count - visible_unfinished_child_count,
            });
        }
        if terminal_child_count > visible_terminal_child_count {
            omissions.push(WorkSectionOmission {
                section: WorkNextSection::Focus,
                reason: WorkSectionOmissionReason::TerminalChildCountLimit,
                omitted_count: terminal_child_count - visible_terminal_child_count,
            });
        }
        if handoffs.len() > MAX_FOCUS_RELATIONS {
            omissions.push(count_omission(
                WorkNextSection::Focus,
                handoffs.len() - MAX_FOCUS_RELATIONS,
            ));
        }
        if blockers.len() > MAX_FOCUS_RELATIONS {
            omissions.push(count_omission(
                WorkNextSection::Focus,
                blockers.len() - MAX_FOCUS_RELATIONS,
            ));
        }
        if evidence_count > evidence_items.len() {
            omissions.push(WorkSectionOmission {
                section: WorkNextSection::Focus,
                reason: WorkSectionOmissionReason::EvidenceCountLimit,
                omitted_count: evidence_count - evidence_items.len(),
            });
        }
        if memories.len() > usize::try_from(MAX_FOCUS_MEMORIES).unwrap_or(usize::MAX) {
            omissions.push(count_omission(
                WorkNextSection::Focus,
                memories.len() - usize::try_from(MAX_FOCUS_MEMORIES).unwrap_or(usize::MAX),
            ));
        }
        let control_binding = run
            .as_ref()
            .map(|run| {
                super::projection::bindable_control_work_binding_in_scope(
                    store,
                    &self.project_id,
                    &self.session_id,
                    &status.work,
                    run,
                    claim.as_ref(),
                    now,
                    Some(scope),
                )
            })
            .transpose()?
            .flatten();
        let outcome = match text {
            FocusText::Summary => compact_text(&status.work.outcome),
            FocusText::Full => status.work.outcome.clone(),
        };
        let (prerequisites, prerequisite_omissions) = bounded_prerequisite_summaries(
            prerequisite_page.items,
            prerequisite_page.omitted_by_state,
        );
        omissions.extend(prerequisite_omissions);
        let full_acceptance =
            matches!(text, FocusText::Full).then(|| status.work.acceptance.clone());
        let detached_from = store
            .detached_work_origin(&status.work)?
            .map(|(source, reason)| {
                let bounded = match text {
                    FocusText::Summary => compact_text(&reason),
                    FocusText::Full => reason.clone(),
                };
                super::WorkDetachedFrom {
                    work_ref: source,
                    reason_truncated: bounded != reason,
                    reason: bounded,
                }
            });
        let successor = if matches!(text, FocusText::Full) {
            store.required_child_successor_in_scope(&status.work, Some(scope))?
        } else {
            None
        };
        let parent = if matches!(text, FocusText::Full) {
            status
                .work
                .parent_id
                .map(|parent_id| {
                    let parent = store.get_work_item(parent_id)?;
                    if parent.project_id != status.work.project_id
                        || parent.root_id != status.work.root_id
                    {
                        return Err(StoreError::InvalidWorkProjection(
                            "focused work parent crosses its project or root boundary".into(),
                        ));
                    }
                    Ok(super::WorkParentSummary {
                        short_ref: parent.short_ref,
                        title: compact_text(&parent.title),
                        lifecycle: parent.lifecycle,
                    })
                })
                .transpose()?
        } else {
            None
        };
        // Degrade only advisory fields whose absence can be stated truthfully;
        // unreadable item/history context must refuse, not imply completeness.
        let (source, source_error_class) = if matches!(text, FocusText::Full) {
            match store.work_source_for_item(status.work.work_id) {
                Ok(source) => (source, None),
                Err(error) => (None, Some(super::advisory_error_class(&error))),
            }
        } else {
            (None, None)
        };
        // The newest evaluation is agent-show detail for open items; it is
        // read with its historical staleness. Committed-input currency is
        // explicitly unmeasured here and checked at evaluate and done.
        // A completed item discloses where its sealed acceptance came from,
        // read from the frozen seal through the shared binding check.
        // A readable seal whose evaluation binding fails that check is
        // disclosed by class rather than swallowed, so a broken evaluated
        // binding never reads like self-assertion. Missing provenance is
        // reported as unavailable; the evidence read supplies diagnostics.
        // The landing the seal records is read from the same bound seal.
        let (mut acceptance_provenance, mut acceptance_provenance_error_class) = (None, None);
        let (mut landing, mut landing_unavailable) = (None, None);
        if matches!(text, FocusText::Full)
            && status.work.lifecycle == crate::WorkLifecycle::Completed
        {
            let sealed = run
                .as_ref()
                .and_then(|run| {
                    run.completion_seal
                        .as_ref()
                        .map(|seal_id| (run.run_id, seal_id))
                })
                .filter(|_| !completed_by_record && completion_origin_error_class.is_none())
                .map(|(run_id, seal_id)| {
                    super::acceptance::bound_seal(store, seal_id, work_id, run_id)
                });
            // A seal the run names but that cannot be read or bound is
            // classed too, so it never reads like an item with no seal.
            match &sealed {
                Some(Ok(seal)) => match super::acceptance::provenance(store, seal) {
                    Ok(provenance) => acceptance_provenance = Some(provenance),
                    Err(error) => {
                        acceptance_provenance_error_class =
                            Some(super::advisory_error_class(&error));
                    }
                },
                Some(Err(error)) => {
                    acceptance_provenance_error_class = Some(super::advisory_error_class(error));
                }
                None => {}
            }
            (landing, landing_unavailable) = if let Some(class) = completion_origin_error_class {
                (None, Some(class))
            } else {
                completed_landing(completed_by_record, sealed.as_ref())
            };
            if acceptance_provenance_error_class.is_none() {
                acceptance_provenance_error_class = completion_origin_error_class;
            }
        }
        // Agent detail for an open item under an evaluated policy: the
        // evidence basis an evaluator passes back, and the newest record with
        // its historical staleness; current Git currency is checked at done.
        // Self-asserted projects keep their
        // unchanged show shape.
        let evaluated_policy = status.work.lifecycle == crate::domain::WorkLifecycle::Open
            && store.acceptance_evaluation_policy()?.is_evaluated();
        let (acceptance_evaluation, evidence_basis) = if evaluated_policy {
            let evidence_basis = status
                .work
                .active_run_id
                .map(|run_id| store.work_feed_head(&crate::domain::FeedId::RunExecution(run_id)))
                .transpose()?;
            (
                store.acceptance_evaluation_status(status.work.work_id)?,
                evidence_basis,
            )
        } else {
            (None, None)
        };
        let acceptance_placeholder = acceptance_placeholder(store, &status.work)?;
        // Under an evaluated policy the seal cites the evaluation's citations,
        // and a pass cannot cite nothing, so only self-asserted work asks.
        // An open item without an active run, such as one restored and not
        // yet claimed, has no obligation that could link a criterion.
        let unlinked_records: &[_] = if status.work.active_run_id.is_some() {
            obligation_records.as_slice()
        } else {
            &[]
        };
        let unlinked_criteria = (status.work.lifecycle == crate::domain::WorkLifecycle::Open
            && !evaluated_policy)
            .then(|| {
                let positions =
                    crate::storage::criteria_without_evidence_link(&status.work, unlinked_records);
                super::views::UnlinkedCriteriaView {
                    bound_check_open: crate::storage::unlinked_criteria_owe_bound_check(
                        &status.work,
                        unlinked_records,
                        &positions,
                    ),
                    positions,
                }
            });
        let title_stored_bytes = status.work.title.len();
        let title_truncated = matches!(text, FocusText::Full)
            && compact_text(&status.work.title) != status.work.title;
        let outcome_stored_bytes = status.work.outcome.len();
        let acceptance_basis = (status.work.lifecycle == crate::WorkLifecycle::Open
            && !status.work.acceptance.is_empty())
        .then(|| store.acceptance_basis(&status.work))
        .transpose()?;
        let mut status = ready_work_summary(status);
        if matches!(text, FocusText::Full) {
            let (current_status, status_observation, status_layer_error) =
                self.status_for_item_advisory(store, status.work.work_id, now)?;
            status.work.current_status = current_status;
            status.work.status_observation = status_observation;
            if let Some(error) = status_layer_error {
                revised_completion_text_error_class
                    .get_or_insert_with(|| super::advisory_error_class(&error).to_owned());
            }
        }
        status.work.required_child_successor = successor;
        if let Some(acceptance) = full_acceptance {
            status.work.acceptance = acceptance;
        }
        let view = WorkFocusView {
            acceptance_basis,
            completion_origin_error_class: completion_origin_error_class.map(str::to_owned),
            revised_completion_text,
            revised_completion_text_error_class,
            revised_completion_text_bytes,
            sealed_source: (status.work.lifecycle == crate::WorkLifecycle::Completed
                && !completed_by_record
                && completion_origin_error_class.is_none())
            .then(|| run.as_ref().and_then(|run| run.completion_seal.as_ref()))
            .flatten()
            .map(|seal| {
                super::sealed_source::view(
                    store,
                    seal,
                    &self.project_id,
                    run.as_ref().map(|run| (work_id, run.run_id)),
                )
            }),
            session_focus: None,
            source,
            source_error_class,
            acceptance_evidence,
            acceptance_evidence_error_class,
            acceptance_provenance_error_class,
            evaluation_rows_visible: acceptance_evaluation
                .as_ref()
                .map_or(0, |status| status.record.verdicts.len()),
            acceptance_evaluation,
            evaluated_policy,
            acceptance_placeholder,
            unlinked_criteria,
            evaluation_obligation_rows_visible,
            evidence_basis,
            acceptance_provenance,
            landing,
            landing_unavailable,
            session: agent_work_session(&session),
            detached_from,
            status,
            parent,
            completed_by_record,
            outcome,
            title_stored_bytes,
            title_truncated,
            outcome_stored_bytes,
            outcome_omitted_bytes: None,
            run: run.as_ref().map(work_run_summary),
            claim,
            control_binding,
            children: children
                .into_iter()
                .take(visible_child_count)
                .map(|work| {
                    let mut summary = work_item_summary(&work);
                    if matches!(text, FocusText::Full) {
                        summary.required_child_successor =
                            store.required_child_successor_in_scope(&work, Some(scope))?;
                    }
                    Ok(summary)
                })
                .collect::<Result<_, StoreError>>()?,
            child_count,
            child_obligations,
            prerequisites,
            handoffs: handoffs
                .iter()
                .take(MAX_FOCUS_RELATIONS)
                .map(work_handoff_summary)
                .collect(),
            blocker_count: blockers.len(),
            blockers: blockers
                .into_iter()
                .take(MAX_FOCUS_RELATIONS)
                .map(|blocker| WorkBlockerSummary {
                    blocker_id: blocker.blocker_id,
                    kind: blocker.kind,
                    detail: compact_text(&blocker.detail),
                })
                .collect(),
            evidence,
            evidence_items,
            evidence_count,
            latest_evidence_item,
            obligation_page,
            memories: memories
                .into_iter()
                .take(usize::try_from(MAX_FOCUS_MEMORIES).unwrap_or(usize::MAX))
                .map(work_memory_index)
                .collect(),
            history: WorkHistoryView {
                total: history_total,
                omitted: history_total.saturating_sub(history.len()),
                items: history,
            },
            restored_history,
            waivable_required_children,
            allowed_next,
            omissions,
        };
        Ok(view)
    }

    /// The item's status, claim, handoff offers and next moves, read from one
    /// commit so the rows compared among them cannot straddle another
    /// connection's write.
    pub(super) fn work_guidance(
        &self,
        store: &SqliteStore,
        work_id: WorkId,
        now: DateTime<Utc>,
    ) -> Result<WorkGuidance, StoreError> {
        store.work_root_read_snapshot(|scope| {
            self.work_guidance_in_scope(store, work_id, now, scope)
        })
    }

    pub(super) fn work_guidance_in_scope(
        &self,
        store: &SqliteStore,
        work_id: WorkId,
        now: DateTime<Utc>,
        scope: &crate::storage::RootReadScope<'_>,
    ) -> Result<WorkGuidance, StoreError> {
        let status = store.inspect_work(work_id, now)?;
        let claim = store.current_work_claim_for_item(&status.work)?;
        let handoffs = store.work_handoff_offers(work_id)?;
        let waivable_required_children = store
            .waivable_required_children_in_scope(&status.work, MAX_FOCUS_RELATIONS, Some(scope))?
            .into_iter()
            .map(required_child_waiver_candidate)
            .collect::<Vec<_>>();
        let (completion_capture_ready, completion_preflight_ready) = store
            .work_completion_readiness_in_scope(
                &status.work,
                claim.as_ref(),
                &self.session_id,
                now,
                Some(scope),
            )?;
        let claim_recovery_required = store.work_claim_recovery_required_in_scope(
            &status.work,
            claim.as_ref(),
            &self.session_id,
            Some(scope),
        )?;
        let mut next = allowed_next(
            &status,
            AllowedNextContext {
                claim: claim.as_ref(),
                handoffs: &handoffs,
                session: &self.session_id,
                now,
                can_waive_required_child: !waivable_required_children.is_empty(),
                claim_recovery_required,
                completion_capture_ready,
                completion_preflight_ready,
            },
        );
        if status
            .reason_codes
            .contains(&crate::WorkReadinessReason::DetachAvailable)
        {
            next.push("work_update:detach".into());
        }
        Ok(WorkGuidance {
            status,
            allowed_next: next,
            waivable_required_children,
            claim,
            handoffs,
        })
    }
}

fn restored_history_view(
    records: Vec<crate::RestoredRecord>,
    superseded_sets: &crate::storage::SupersededCompletionSets,
    completion_text_unavailable: bool,
) -> RestoredHistoryView {
    let mut entries = Vec::new();
    let carried_disposals = crate::graph_snapshot::carried_disposal_layers(&records);
    let shared_revisions = crate::graph_snapshot::shared_completion_revision_layers(&records);
    let mut previous_uncorrected_completion: Option<(
        Option<usize>,
        chrono::DateTime<chrono::Utc>,
        crate::task_sync::SharedActor,
        String,
    )> = None;
    for ((record, carried_disposal), shared_revision) in records
        .into_iter()
        .zip(carried_disposals)
        .zip(shared_revisions)
    {
        let generation_index = record.generation_index;
        let generation_superseded = superseded_sets.generations.contains(&generation_index);
        let events_empty = record.history.events.is_empty();
        let record_marker_keys: std::collections::BTreeSet<(
            Option<usize>,
            chrono::DateTime<chrono::Utc>,
            crate::task_sync::SharedActor,
        )> = record
            .history
            .events
            .iter()
            .filter(|event| event.kind == "shared_completion_text")
            .map(|event| {
                (
                    event.completion_episode,
                    event.occurred_at,
                    crate::task_sync::SharedActor::from_actor(&event.actor),
                )
            })
            .collect();
        entries.extend(record.history.notes.into_iter().map(|note| {
            RestoredHistoryEntry {
                generation_index,
                kind: if note
                    .actor
                    .provenance_chain
                    .iter()
                    .any(crate::domain::is_non_holder_note_marker)
                {
                    "non_holder_note".to_owned()
                } else {
                    work_evidence_kind_word(note.evidence_kind).to_owned()
                },
                summary: compact_text(&note.summary),
                actor: note.actor,
                created_at: note.recorded_at,
            }
        }));
        let event_segments =
            crate::storage::restored_event_lifecycle_segments(&record.history.events);
        entries.extend(
            record
                .history
                .events
                .into_iter()
                .zip(event_segments)
                .enumerate()
                .filter(|(_, (event, _))| !carried_disposal && event.kind != "shared_completion_proof")
                .map(|(event_idx, (event, event_segment))| {
                    if completion_text_unavailable
                        && (event.completion_checkpoint
                            || matches!(
                                event.kind.as_str(),
                                "shared_completion_text" | "completed" | "completion_reported"
                            ))
                    {
                        return RestoredHistoryEntry {
                            generation_index,
                            kind: "completion_text_unavailable".into(),
                            summary: "Completion text unavailable; shared correction could not be verified".into(),
                            actor: event.actor,
                            created_at: event.occurred_at,
                        };
                    }
                    if crate::storage::is_superseded_restored_checkpoint(
                        &event,
                        generation_index,
                        event_segment,
                        superseded_sets,
                    ) {
                        return RestoredHistoryEntry {
                            generation_index,
                            kind: event.kind,
                            summary: "Historical completion checkpoint superseded by shared task text".into(),
                            actor: event.actor,
                            created_at: event.occurred_at,
                        };
                    }
                    if event.kind == "shared_completion_text" {
                        let class = superseded_sets
                            .marker_classifications
                            .get(&(generation_index, event_idx))
                            .copied()
                            .unwrap_or(crate::storage::RestoredMarkerClassification::SharedEdit);
                        let unrecorded = || {
                            crate::task_sync::SharedActor {
                                actor_id: "unrecorded".into(),
                                actor_kind: "unrecorded".into(),
                            }
                            .reported()
                        };
                        return match class {
                            crate::storage::RestoredMarkerClassification::SupersededOriginal => {
                                RestoredHistoryEntry {
                                    generation_index,
                                    kind: "completed_superseded".into(),
                                    summary: "Historical completion text superseded by shared task text".into(),
                                    actor: event.actor,
                                    created_at: event.occurred_at,
                                }
                            }
                            crate::storage::RestoredMarkerClassification::SupersededEdit => {
                                RestoredHistoryEntry {
                                    generation_index,
                                    kind: "completed_superseded".into(),
                                    summary: "Historical completion text superseded by shared task text".into(),
                                    actor: unrecorded(),
                                    created_at: event.occurred_at,
                                }
                            }
                            crate::storage::RestoredMarkerClassification::Original => {
                                RestoredHistoryEntry {
                                    generation_index,
                                    kind: "original_completion_text".into(),
                                    summary: compact_text(event.reason.as_deref().unwrap_or("")),
                                    actor: event.actor,
                                    created_at: event.occurred_at,
                                }
                            }
                            crate::storage::RestoredMarkerClassification::SharedEdit => {
                                RestoredHistoryEntry {
                                    generation_index,
                                    kind: "shared_completion_text".into(),
                                    summary: format!(
                                        "Shared completion text (editor not recorded): {}",
                                        compact_text(event.reason.as_deref().unwrap_or(""))
                                    ),
                                    actor: unrecorded(),
                                    created_at: event.occurred_at,
                                }
                            }
                        };
                    }
                    let summary = event.reason.unwrap_or_else(|| {
                        event.lifecycle.map_or_else(
                            || event.kind.clone(),
                            |lifecycle| work_lifecycle_word(lifecycle).to_owned(),
                        )
                    });
                    RestoredHistoryEntry {
                        generation_index,
                        kind: if event.kind == "disposed" && event.actor.is_task_sync_reported() {
                            "disposal_reported".into()
                        } else {
                            event.kind
                        },
                        summary: compact_text(&summary),
                        actor: event.actor,
                        created_at: event.occurred_at,
                    }
                }),
        );
        if let Some(completion) = record.history.completion {
            let actor_key = crate::task_sync::SharedActor::from_actor(&completion.actor);
            let comp_tuple = (
                completion.completion_episode,
                completion.completed_at,
                actor_key.clone(),
                completion.summary.clone(),
            );
            let duplicate_clean_carrier = shared_revision
                && events_empty
                && !generation_superseded
                && !completion_text_unavailable
                && previous_uncorrected_completion.as_ref() == Some(&comp_tuple);
            if !duplicate_clean_carrier {
                entries.push(RestoredHistoryEntry {
                    generation_index,
                    kind: if completion_text_unavailable {
                        "completion_text_unavailable"
                    } else if generation_superseded {
                        "completed_superseded"
                    } else if shared_revision {
                        "shared_completion_text"
                    } else {
                        "completed"
                    }
                    .into(),
                    summary: if completion_text_unavailable {
                        "Completion text unavailable; shared correction could not be verified"
                            .into()
                    } else if generation_superseded {
                        "Historical completion text superseded by shared task text".into()
                    } else if shared_revision {
                        format!(
                            "Shared completion text (editor not recorded): {}",
                            compact_text(&completion.summary)
                        )
                    } else {
                        compact_text(&completion.summary)
                    },
                    actor: if shared_revision {
                        crate::task_sync::SharedActor {
                            actor_id: "unrecorded".into(),
                            actor_kind: "unrecorded".into(),
                        }
                        .reported()
                    } else {
                        completion.actor
                    },
                    created_at: completion.completed_at,
                });
            }
            let has_matching_marker = record_marker_keys.contains(&(
                completion.completion_episode,
                completion.completed_at,
                actor_key,
            ));
            if !shared_revision && !generation_superseded && !has_matching_marker {
                previous_uncorrected_completion = Some(comp_tuple);
            } else {
                previous_uncorrected_completion = None;
            }
        } else {
            previous_uncorrected_completion = None;
        }
    }
    // A deterministic presentation order, not a chronology: by generation,
    // then notes, events and completion in the order each record stores
    // them. The stable sort keeps that order; carried timestamps are shown
    // as data and never reorder entries.
    entries.sort_by_key(|entry| entry.generation_index);
    let total = entries.len();
    let keep = usize::try_from(MAX_FOCUS_HISTORY).unwrap_or(usize::MAX);
    let omitted = total.saturating_sub(keep);
    if omitted > 0 {
        entries.drain(..omitted);
    }
    RestoredHistoryView {
        total,
        items: entries,
        omitted,
    }
}

/// The landing a completed item's `show` discloses: the record its native
/// seal holds, or why none can be read. A completion restored from history,
/// or a run without a seal, has no native seal to read, and a seal that
/// cannot be read is named by class; either way the landing is unavailable,
/// never "no landing recorded".
pub(super) fn completed_landing(
    completed_by_record: bool,
    sealed: Option<&Result<crate::CompletionSeal, StoreError>>,
) -> (
    Option<crate::domain::CompletionLanding>,
    Option<&'static str>,
) {
    match (completed_by_record, sealed) {
        (true, _) => (None, Some("restored completion")),
        (false, None) => (None, Some("no completion seal")),
        (false, Some(Ok(seal))) => (seal.landing.clone(), None),
        (false, Some(Err(error))) => (None, Some(super::advisory_error_class(error))),
    }
}

/// The open item's only criterion while it is still the placeholder the item
/// was created with, `"<creation title> is done"`, and its list has never
/// been revised to anything else. A title revision keeps it; a revision of
/// the list to other criteria drops it for good, even if a later revision
/// restores the sentence. A replacement with the identical text leaves no
/// trace in the store, so it reads like no revision.
pub(super) fn acceptance_placeholder(
    store: &SqliteStore,
    work: &crate::WorkItem,
) -> Result<Option<String>, StoreError> {
    let [criterion] = work.acceptance.as_slice() else {
        return Ok(None);
    };
    // Every placeholder ends so; this keeps real criteria off the store.
    if work.lifecycle != crate::WorkLifecycle::Open || !criterion.ends_with(" is done") {
        return Ok(None);
    }
    Ok(store
        .work_creation_placeholder(work.work_id)?
        .filter(|placeholder| placeholder == criterion))
}

/// What a core operation that named no item may do on a focus this session
/// holds, under the agent words' implicit-target rule.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ImplicitTargetRule {
    /// It acts on a held focus whatever else the session holds: decomposition
    /// and every update form.
    FocusHeld,
    /// It acts on a held focus only while no other claim is live beside it:
    /// completion records a verdict on one item, so the item must be certain.
    SoleClaim,
}

#[cfg(test)]
mod tests;
