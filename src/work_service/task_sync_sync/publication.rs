//! Strict publication is a durable obligation, never a durable permission.
//! Only this invocation's importer and final export plan can authorize launch.
use super::{
    BTreeSet, Context, Deserialize, ExportProfile, FolderSyncOptions, ImportJournal,
    LocalWorkService, Path, Result, Serialize, SyncConflictAction, Utc, bail, check_commit_in,
    check_ref_at, commit_exists_in, data_worktree, ensure, fetch, git, is_ancestor_in, ordinary,
    push_command, resolve_ref_oid, retryable_push_cause, sync_push_refspec, sync_ref_name,
};
use crate::work_service::task_sync_conflict::HeldSyncRefGuard;
use crate::{ObjectId, ProjectId, task_sync::progress::ExportCut};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncApplication {
    #[default]
    Unknown,
    Partial,
    Complete,
}

impl std::fmt::Display for SyncApplication {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Unknown => "unknown",
            Self::Partial => "partial",
            Self::Complete => "complete",
        })
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncPublication {
    #[default]
    Blocked,
    NoPush,
    AlreadyEqual,
    Pushed,
    Indeterminate,
}

impl std::fmt::Display for SyncPublication {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Blocked => "blocked",
            Self::NoPush => "no_push",
            Self::AlreadyEqual => "already_equal",
            Self::Pushed => "pushed",
            Self::Indeterminate => "indeterminate",
        })
    }
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct PublicationStatus {
    pub application: SyncApplication,
    pub publication: SyncPublication,
    pub push_attempts: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attempted_commit: Option<String>,
}

impl std::fmt::Display for PublicationStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "application={} publication={} push_attempts={}",
            self.application, self.publication, self.push_attempts
        )?;
        if let Some(commit) = &self.attempted_commit {
            write!(f, " attempted_commit={commit}")?;
        }
        Ok(())
    }
}

impl std::error::Error for PublicationStatus {}

impl PublicationStatus {
    fn indeterminate(&mut self, candidate: &str) {
        self.publication = SyncPublication::Indeterminate;
        self.attempted_commit = Some(candidate.to_owned());
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Intent {
    project: ProjectId,
    owner: ObjectId,
    branch: String,
    target: ObjectId,
    profile: ExportProfile,
    // Fixed at entry. A peer can enable memories on the shared branch,
    // but a later local flag cannot grant this obligation a wider scope.
    include_memories: bool,
    legacy: Option<String>,
    // A retry may follow a peer advance but must not recreate a deleted
    // branch or restore commits after an unexpected rewind.
    observed: Option<String>,
    selections: BTreeSet<String>,
    // Written before launch. Recovery observes this destination before
    // admitting another attempt, even when the conflict ticket is gone.
    dispatch: Dispatch,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
enum Dispatch {
    Idle,
    Started { candidate: String },
}

// Keep the address in memory only. A conflict can retain its fingerprint
// for a later switch from ordinary to strict sync.
pub(super) struct Route<'a> {
    name: &'a str,
    strict: Option<&'a mut Guard>,
}

impl<'a> Route<'a> {
    pub(super) fn new(name: &'a str, strict: Option<&'a mut Guard>) -> Self {
        Self { name, strict }
    }

    // The first tip needs no ancestry check. Retain it even if the
    // transfer fails. Later advances require the fetched parent graph.
    pub(super) fn record_first(&mut self, tip: &str) -> Result<()> {
        if let Some(guard) = &mut self.strict
            && guard.intent.observed.is_none()
        {
            guard.intent.observed = Some(tip.to_owned());
            guard.file.write_record(&guard.intent)?;
        }
        Ok(())
    }

    pub(super) async fn record(self, repo: &Path, tip: Option<&str>) -> Result<()> {
        if let Some(guard) = self.strict {
            guard.record_observation(repo, tip).await?;
        }
        Ok(())
    }

    // Bind both directions inside the Git child. The complete, fresh token
    // wins Git's longest-prefix comparison even if a rewrite is configured
    // after our check. Git expands it once, and an explicit pushurl also
    // excludes pushInsteadOf. Never interpret the address as a remote name.
    pub(super) fn network(
        &self,
        repo: &Path,
        args: &[&str],
        tail: &[&str],
    ) -> ordinary::NetworkCommand {
        let mut words = args.to_vec();
        if let Some(guard) = &self.strict {
            let token = format!("engram-{}", uuid::Uuid::new_v4());
            words.push(&token);
            words.extend_from_slice(tail);
            ordinary::network(repo, &words).bind_destination(&token, &guard.address)
        } else {
            words.push(self.name);
            words.extend_from_slice(tail);
            ordinary::network(repo, &words)
        }
    }

    fn target(name: &str, address: &str) -> Result<ObjectId> {
        Ok(crate::CanonicalObject::freeze(&(name, address))?
            .key()
            .clone())
    }

    // Reuse ordinary sync's preflight. A configured remote is mandatory,
    // but only a later strict continuation needs a supported address.
    pub(super) async fn initial_target(repo: &Path, name: &str) -> Result<Option<ObjectId>> {
        let fetch = ordinary::checked(
            git::command(repo, &["remote", "get-url", "--", name]),
            "read the configured data remote",
        )
        .await?;
        Ok(Self::address(&fetch)
            .and_then(|address| Self::target(name, &address))
            .ok())
    }

    pub(super) async fn configured_target(repo: &Path, name: &str) -> Result<ObjectId> {
        Self::target(name, &Self::capture(repo, name).await?)
    }

    async fn capture(repo: &Path, name: &str) -> Result<String> {
        ensure!(
            !name.is_empty()
                && name
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c)),
            "strict sync requires a named remote"
        );
        let fetch = ordinary::checked(
            git::command(repo, &["remote", "get-url", "--all", "--", name]),
            "resolve sync destination",
        )
        .await?;
        let push = ordinary::checked(
            git::command(repo, &["remote", "get-url", "--push", "--all", "--", name]),
            "resolve sync push destination",
        )
        .await?;
        ensure!(
            fetch == push,
            "strict sync requires one matching fetch and push destination"
        );
        let config = ordinary::run(
            git::command(
                repo,
                &[
                    "config",
                    "--name-only",
                    "--get-regexp",
                    r"^(url\.|fetch\.bundleuri$|push\.pushoption$)",
                ],
            ),
            "verify sync destination configuration",
        )
        .await?;
        ensure!(
            config.status.code() == Some(1) && config.stdout.is_empty(),
            "strict sync does not support URL rewrites, bundle sources or push options"
        );
        Self::address(&fetch)
    }

    fn address(fetch: &[u8]) -> Result<String> {
        let raw = std::str::from_utf8(fetch)
            .context("strict sync destination check failed: address is not UTF-8")?
            .strip_suffix('\n')
            .context("strict sync destination check failed: incomplete Git address output")?;
        ensure!(
            !raw.chars().any(char::is_control) && raw.len() <= 4096,
            "strict sync destination check failed: expected one address without control characters, at most 4096 bytes"
        );
        if Path::new(raw).is_absolute() {
            let path = std::fs::canonicalize(raw)
                .map_err(|_| anyhow::anyhow!("unavailable sync destination"))?;
            return git::plain_path(&path)
                .and_then(|p| p.into_os_string().into_string().ok())
                .filter(|text| !text.chars().any(char::is_control))
                .context("invalid local sync destination");
        }
        if raw.starts_with("https://") {
            return crate::task_sync::exchange::single_url(fetch).map_err(|_| {
                anyhow::anyhow!("strict sync destination check failed: unsupported HTTPS address, expected a credential-free repository URL")
            });
        }
        if raw.starts_with("ssh://") {
            bail!(
                "strict sync destination check failed: SSH URL syntax is unsupported, only SCP-style SSH is accepted"
            );
        }
        // Git uses the colon before the first slash to recognize SCP syntax.
        // Keep the original spelling for both the fingerprint and Git. In
        // particular, a relative SSH path is relative to the remote user.
        if let Some((peer, path)) = raw.split_once(':')
            && !peer.contains(['/', '\\'])
            && !path.starts_with(':')
            && !path.starts_with("//")
        {
            let valid_name = |name: &str| {
                !name.is_empty()
                    && !name.starts_with('-')
                    && name
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            };
            let valid_peer = match peer.split_once('@') {
                Some((user, host)) => valid_name(user) && valid_name(host),
                // A drive-relative Windows path must never become SSH.
                None => peer.len() > 1 && valid_name(peer),
            };
            ensure!(
                valid_peer
                    && !path.is_empty()
                    && !path.starts_with('-')
                    && path
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"._~+/-%".contains(&b)),
                "strict sync destination check failed: unsupported SCP-style SSH address, expected [user@]host:repository"
            );
            return Ok(raw.to_owned());
        }
        bail!(
            "strict sync destination check failed: unsupported format, expected SCP-style SSH, credential-free HTTPS or an absolute local path"
        )
    }

    pub(super) fn transport(&self) -> &'static str {
        match self.strict.as_deref() {
            None => "configured remote",
            Some(guard) if Path::new(&guard.address).is_absolute() => "local path",
            Some(guard) if guard.address.starts_with("https://") => "HTTPS",
            Some(_) => "SCP-style SSH",
        }
    }

    pub(super) async fn verify(&self, repo: &Path) -> Result<()> {
        if let Some(guard) = &self.strict {
            ensure!(
                Self::capture(repo, self.name).await? == guard.address,
                "sync destination changed, restore the original remote and retry"
            );
        }
        Ok(())
    }
}

pub(super) struct Guard {
    file: ImportJournal,
    intent: Intent,
    fresh: bool,
    address: String,
    pub(super) export: Option<(ExportCut, Option<i64>)>,
}

#[cfg(test)]
type Hook = Box<dyn FnOnce() -> Result<()>>;
#[cfg(test)]
thread_local! {
    pub(super) static INTERRUPT_DISPATCH: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    pub(super) static BEFORE_ADMISSION: std::cell::Cell<Option<Hook>> = const { std::cell::Cell::new(None) };
    pub(super) static BEFORE_LAUNCH: std::cell::Cell<Option<Hook>> = const { std::cell::Cell::new(None) };
    pub(super) static AFTER_TRANSPORT: std::cell::Cell<Option<Hook>> = const { std::cell::Cell::new(None) };
}

pub(super) enum Decision {
    Stop,
    Retry(&'static str),
    Published,
}

pub(super) fn push_record<'a>(
    text: &'a str,
    spec: &str,
    code: Option<i32>,
) -> Result<(&'a str, &'a str, Option<&'static str>)> {
    ensure!(text.ends_with('\n'), "incomplete sync publication result");
    // The bound Git child was asked to update exactly one ref. An
    // excerpt among unrelated or malformed records proves nothing.
    let mut records = text.lines().filter(|line| line.contains('\t'));
    let mut fields = records
        .next()
        .context("missing sync publication result")?
        .split('\t');
    let (Some(flag), Some(reference), Some(detail), None) =
        (fields.next(), fields.next(), fields.next(), fields.next())
    else {
        bail!("invalid sync publication result");
    };
    ensure!(
        reference == spec && records.next().is_none(),
        "ambiguous sync publication result"
    );
    let summary = match detail.split_once(" (") {
        Some((kind, reason)) if reason.ends_with(')') => kind,
        _ => detail,
    };
    // The reason can contain server-supplied text. Report only the
    // side identified by Git's porcelain status.
    let rejected_by = match (code, flag, summary) {
        (Some(1), "!", "[rejected]") => Some("local Git"),
        (Some(1), "!", "[remote rejected]") => Some("the remote"),
        _ => None,
    };
    Ok((flag, detail, rejected_by))
}

impl Guard {
    pub(super) async fn open(
        service: &LocalWorkService,
        repo: &Path,
        common: &Path,
        options: &FolderSyncOptions<'_>,
        status: &mut Option<PublicationStatus>,
    ) -> Result<Option<Self>> {
        let file = ImportJournal::publication(common, &service.project_id, options.branch);
        let prior = file.read_record::<Intent>().inspect_err(|_| {
            status.get_or_insert_with(PublicationStatus::default);
        })?;
        if prior.is_none() && !options.require_full_apply {
            return Ok(None);
        }
        let report = status.get_or_insert_with(PublicationStatus::default);
        let owner = service.folder_write_owner()?;
        if let Some(intent) = prior.as_ref() {
            ensure!(
                intent.owner == owner
                    && intent.project == service.project_id
                    && intent.branch == options.branch,
                "another store owns this branch's strict sync, retry from the original store"
            );
            if let Dispatch::Started { candidate } = &intent.dispatch {
                crate::task_sync::ledger::oid(candidate)?;
                report.indeterminate(candidate);
            }
        }
        // Cancellation can preserve files offline. It never discharges an
        // existing obligation, even after the private ref has advanced.
        if matches!(options.conflict_action, SyncConflictAction::Abort { .. }) {
            ensure!(
                prior.is_some(),
                "cannot start --require-full-apply with --abort-conflict. Cancel separately and start recovery with --require-full-apply"
            );
            return Ok(None);
        }
        let legacy = resolve_ref_oid(repo, &format!("refs/heads/{}", options.branch)).await?;
        let tip = resolve_ref_oid(repo, &sync_ref_name(options.branch)).await?;
        let base = tip
            .as_deref()
            .or(legacy.as_deref())
            .context("no enrolled sync branch")?;
        let enrollment =
            service.validate_sync_enrollment_and_profile(repo, base, options.origin_machine)
                .map_err(|_| anyhow::anyhow!("cannot verify strict sync enrollment at {base}, check the original store and export profile"))?;
        let profile = enrollment.profile;
        let include_memories = enrollment.basis.memory_capable || options.include_memories;
        let address = Route::capture(repo, options.remote).await?;
        let target = Route::target(options.remote, &address)?;
        let fresh = prior.is_none();
        let mut intent = if let Some(old) = prior {
            ensure!(
                old.target == target,
                "strict sync destination changed, restore the original remote name and address before retrying"
            );
            ensure!(
                old.profile == profile && (!old.include_memories || include_memories),
                "strict sync profile changed, restore the original profile before retrying"
            );
            ensure!(
                old.include_memories || !options.include_memories,
                "retry this task-only strict sync without --include-memories. Finish recovery before opting in locally"
            );
            old
        } else {
            Intent {
                project: service.project_id.clone(),
                owner,
                branch: options.branch.to_owned(),
                target,
                profile,
                include_memories,
                legacy,
                observed: None,
                selections: BTreeSet::new(),
                dispatch: Dispatch::Idle,
            }
        };
        let selected = service
            .read_store_at(Utc::now())?
            .pending_selection_commits(&service.project_id, &enrollment.recorded.pending)?;
        intent.selections.extend(selected.into_keys());
        for oid in intent
            .selections
            .iter()
            .chain(&intent.legacy)
            .chain(&intent.observed)
        {
            crate::task_sync::ledger::oid(oid)?;
        }
        Ok(Some(Self {
            file,
            intent,
            fresh,
            address,
            export: None,
        }))
    }

    // Only a validated conflict continuation can bind a new destination or
    // memory scope. Persist before recovery, export or import can mutate state.
    pub(super) async fn activate(
        &mut self,
        repo: &Path,
        common: &Path,
        options: &FolderSyncOptions<'_>,
        conflict: Option<&super::SyncConflictState>,
        report: &mut PublicationStatus,
    ) -> Result<()> {
        if self.fresh
            && let Some(state) = conflict
        {
            // Another repository can have identical history. Check the
            // original address before fetching or saving a new obligation.
            let target = state.opening.target.as_ref().with_context(|| {
                let abort = state.abort_command(false);
                format!(
                    "conflict {} has no verified destination for strict recovery. Preserve edits with `{abort}`, then reopen with --require-full-apply",
                    state.conflict_id
                )
            })?;
            ensure!(
                *target == self.intent.target,
                "sync conflict destination changed, restore the original remote and retry"
            );
            // Independently reject deletion or rewind at the same address.
            let parent = &state.incoming_parent;
            crate::task_sync::ledger::oid(parent)?;
            self.intent.observed = Some(parent.clone());
            let route = Route::new(options.remote, Some(self));
            fetch(repo, common, route, options.branch, parent)
                .await
                .context(
                    "verify the original sync conflict destination before starting strict recovery",
                )?;
        }
        self.file.write_record(&self.intent)?;
        if let Some(candidate) = &report.attempted_commit {
            let route = Route::new(options.remote, Some(self));
            let current = fetch(repo, common, route, options.branch, candidate).await?;
            // A receiver may still be processing an attempt whose response
            // was lost. Even an unchanged or absent tip proves no rejection.
            let confirmed = if let Some(tip) = current {
                check_commit_in(repo, &tip)?;
                is_ancestor_in(repo, candidate, &tip).await?
            } else {
                false
            };
            if !confirmed {
                ensure!(
                    options.no_push,
                    "publication of {candidate} is still indeterminate. Use --no-push to reconcile locally and ask the exchange owner to verify the destination"
                );
                return Ok(());
            }
            self.intent.dispatch = Dispatch::Idle;
            self.file.write_record(&self.intent)?;
            report.publication = SyncPublication::Blocked;
            report.attempted_commit = None;
        }
        Ok(())
    }

    async fn lineage(
        &self,
        repo: &Path,
        common: &Path,
        candidate: &str,
        incoming: Option<&str>,
    ) -> Result<Option<String>> {
        let legacy = resolve_ref_oid(repo, &format!("refs/heads/{}", self.intent.branch)).await?;
        for parent in [self.intent.legacy.as_deref(), legacy.as_deref(), incoming]
            .into_iter()
            .flatten()
        {
            ensure!(
                is_ancestor_in(repo, parent, candidate).await?,
                "sync candidate does not include the admitted branch history"
            );
        }
        if !self.intent.selections.is_empty() {
            let mut missing = false;
            for source in &self.intent.selections {
                // A positive path to the observed peer proves this selection
                // is shared even if unrelated history is shallow. Only a
                // negative ancestry result needs a complete parent walk.
                if incoming == Some(source.as_str()) {
                    continue;
                }
                let present = commit_exists_in(repo, source).await?;
                if present
                    && let Some(peer) = incoming
                    && is_ancestor_in(repo, source, peer).await?
                {
                    continue;
                }
                ensure!(
                    !common.join("shallow").try_exists()?,
                    "cannot prove private selection exclusion in shallow history"
                );
                if present {
                    ensure!(
                        !is_ancestor_in(repo, source, candidate).await?,
                        "sync would introduce a private selection into the publication history"
                    );
                } else {
                    missing = true;
                }
            }
            if missing && incoming != Some(candidate) {
                // Only newly introduced commits could disclose a private
                // selection. Walk their parents to prove none are missing,
                // stopping at the history already shared by the destination.
                let mut walk = git::command(repo, &["rev-list", "--count", candidate]);
                if let Some(peer) = incoming {
                    walk.args(["--not", peer]);
                }
                walk.arg("--");
                ordinary::checked(walk, "verify newly published sync ancestry").await?;
            }
        }
        Ok(legacy)
    }

    async fn record_observation(&mut self, repo: &Path, incoming: Option<&str>) -> Result<()> {
        if self.intent.observed.as_deref() != incoming {
            if let Some(previous) = &self.intent.observed {
                let tip = incoming.context(
                    "sync branch disappeared. Ask the exchange owner to verify the destination",
                )?;
                ensure!(
                    is_ancestor_in(repo, previous, tip).await?,
                    "sync branch history changed. Ask the exchange owner to verify the destination"
                );
            }
            self.intent.observed = incoming.map(str::to_owned);
            self.file.write_record(&self.intent)?;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn decide(
        &mut self,
        service: &LocalWorkService,
        repo: &Path,
        common: &Path,
        options: &FolderSyncOptions<'_>,
        candidate: &str,
        incoming: Option<&str>,
        profile: &ExportProfile,
        memories: bool,
        partial: bool,
        application: Option<&(String, ObjectId, bool)>,
        status: &mut PublicationStatus,
    ) -> Result<Decision> {
        status.application = SyncApplication::Unknown;
        let unsettled = matches!(self.intent.dispatch, Dispatch::Started { .. });
        ensure!(
            !unsettled || options.no_push,
            "previous publication remains indeterminate"
        );
        ensure!(
            self.intent.observed.as_deref() == incoming,
            "the observed sync tip changed during preparation"
        );
        let (commit, head, complete) = application.context("no confirmed sync import")?;
        ensure!(
            commit == candidate
                && profile == &self.intent.profile
                && (!self.intent.include_memories || memories),
            "sync candidate or profile changed after import"
        );
        if partial || !complete {
            status.application = SyncApplication::Partial;
            return Ok(Decision::Stop);
        }
        if memories && !self.intent.include_memories {
            // A locally prepared tip alone cannot establish peer opt-in.
            let peer = incoming.context("no shared sync memory profile")?;
            let shared = crate::task_sync::directory::committed_folder_basis_in(repo, peer)
                .map_err(|_| {
                    anyhow::anyhow!("cannot verify shared sync memory profile at {peer}")
                })?;
            ensure!(
                shared.is_some_and(|basis| basis.memory_capable
                    && basis.project_id == self.intent.project
                    && basis.profile.include_notes == profile.include_notes),
                "the destination has not enabled memories for this task-only strict sync"
            );
        }
        let legacy = self.lineage(repo, common, candidate, incoming).await?;
        let route = Route::new(options.remote, Some(self));
        if fetch(
            repo,
            common,
            route,
            options.branch,
            incoming.unwrap_or(candidate),
        )
        .await?
        .as_deref()
            != incoming
        {
            return Ok(Decision::Retry(
                "the destination branch changed during the pre-push fetch",
            ));
        }
        let route = Route::new(options.remote, Some(self));
        let equal = incoming == Some(candidate);
        let spec = sync_push_refspec(candidate, options.branch);
        route.verify(repo).await?;
        // lineage() proved this exact pair is a fast-forward or creation.
        // Bind Git's compare-and-swap to that same old ID (empty for an
        // unborn branch). Never infer an expectation from a tracking ref.
        let expected = format!(
            "--force-with-lease=refs/heads/{}:{}",
            options.branch,
            incoming.unwrap_or_default()
        );
        let transport = route.transport();
        let command = push_command(repo, &route, &spec, Some(&expected));
        let (cut, position) = self.export.as_ref().context("no final export plan")?;
        ensure!(
            position.is_some() == memories,
            "memory profile changed after sync preparation"
        );
        #[cfg(test)]
        if let Some(hook) = BEFORE_ADMISSION.take() {
            hook()?;
        }
        let sync_ref = sync_ref_name(options.branch);
        let legacy_ref = format!("refs/heads/{}", options.branch);
        // The SQLite writer cannot stop a Git commit in the attached
        // checkout. Lock both refs before admission through native spawn.
        let mut refs = if equal || options.no_push {
            None
        } else {
            Some(
                HeldSyncRefGuard::acquire_with_legacy(
                    repo,
                    common,
                    &sync_ref,
                    candidate,
                    Some((&legacy_ref, legacy.as_deref())),
                )
                .await?,
            )
        };
        let file = &self.file;
        let intent = &mut self.intent;
        let mut admit = |launch: &mut dyn FnMut() -> Result<()>| {
            ensure!(
                service.folder_write_owner()? == intent.owner,
                "sync store changed"
            );
            service.lock_store_at(Utc::now())?.dispatch_applied_sync(
                crate::storage::AppliedSync {
                    project: &service.project_id,
                    profile,
                    expected: head,
                    candidate,
                    planned: cut,
                    memory_position: *position,
                },
                || {
                    check_ref_at(repo, &sync_ref, candidate)?;
                    ensure!(
                        data_worktree::resolve_ref_oid_sync(repo, &legacy_ref)? == legacy,
                        "legacy branch changed during publication"
                    );
                    status.application = SyncApplication::Complete;
                    if let Some(guard) = &mut refs {
                        intent.dispatch = Dispatch::Started {
                            candidate: candidate.to_owned(),
                        };
                        // The rename can succeed before a durability flush
                        // fails. In either case Git has not launched yet.
                        status.indeterminate(candidate);
                        let recorded = file.write_record(intent)
                            .context("recording sync publication before launch");
                        #[cfg(test)]
                        if recorded.is_ok() && INTERRUPT_DISPATCH.take() {
                            bail!("interrupted with a recorded attempt");
                        }
                        let admitted = recorded.and_then(|()| guard.assert_alive()).and_then(|()| {
                            #[cfg(test)]
                            if let Some(hook) = BEFORE_LAUNCH.take() {
                                hook()?;
                            }
                            launch()
                        });
                        if let Err(error) = admitted {
                            // The launcher returns errors here only before Git
                            // starts. All later failures retain Started.
                            intent.dispatch = Dispatch::Idle;
                            if let Err(repair) = file.write_record(intent) {
                                return Err(error.context(format!(
                                    "Git did not launch for {candidate}. Could not durably restore the sync publication journal: {repair:#}. Check storage before retrying"
                                )));
                            }
                            status.publication = SyncPublication::Blocked;
                            status.attempted_commit = None;
                            return Err(error);
                        }
                        status.push_attempts += 1;
                    }
                    Ok(())
                },
            )
        };
        if equal || options.no_push {
            admit(&mut || Ok(()))?;
            // Preparation can proceed during uncertainty, but no local
            // result can settle or replace a previous dispatch.
            if unsettled {
                return Ok(Decision::Stop);
            }
            if equal {
                status.publication = SyncPublication::AlreadyEqual;
                file.clear()?;
            } else {
                status.publication = SyncPublication::NoPush;
            }
            return Ok(Decision::Stop);
        }
        let dispatch = ordinary::dispatch_network(command, "push the data branch", admit);
        let release = match refs {
            Some(guard) if guard.is_active() => guard.release().await,
            _ => Ok(()),
        };
        // Even if local cleanup failed, settle any definitive response
        // from a child that was already launched.
        let result = async {
            let output = dispatch?.finish().await?;
            #[cfg(test)]
            if let Some(hook) = AFTER_TRANSPORT.take() {
                hook()?;
            }
            self.finish_push(&output, &spec, status).with_context(|| {
                format!(
                    "strict sync Git push over {transport} returned {}",
                    output.status
                )
            })
        }
        .await;
        match (result, release) {
            (Err(error), Err(cleanup)) => {
                Err(error.context(format!("Git ref lock cleanup also failed: {cleanup:#}")))
            }
            (Ok(_), Err(cleanup)) => Err(cleanup),
            (result, Ok(())) => result,
        }
    }

    fn finish_push(
        &mut self,
        output: &ordinary::Output,
        spec: &str,
        status: &mut PublicationStatus,
    ) -> Result<Decision> {
        let text = std::str::from_utf8(&output.stdout)?;
        let (flag, detail, rejected_by) = push_record(text, spec, output.status.code())?;
        if let Some(side) = rejected_by {
            self.intent.dispatch = Dispatch::Idle;
            self.file.write_record(&self.intent)?;
            status.publication = SyncPublication::Blocked;
            status.attempted_commit = None;
            let retry = match detail {
                "[rejected] (stale info)" => {
                    Some("local Git rejected the push because the lease was stale")
                }
                _ => retryable_push_cause(detail),
            };
            if let Some(cause) = retry {
                status.application = SyncApplication::Unknown;
                return Ok(Decision::Retry(cause));
            }
            bail!(
                "publication rejected by {side}. Check the destination with the exchange owner before retrying"
            );
        }
        ensure!(
            output.status.success(),
            "unconfirmed sync publication. Rerun sync to verify the original destination or add --no-push to prepare locally"
        );
        let advanced = match flag {
            " " | "*" => true,
            "=" => false,
            _ => bail!("unconfirmed sync publication result"),
        };
        status.attempted_commit = None;
        status.publication = if advanced {
            SyncPublication::Pushed
        } else {
            SyncPublication::AlreadyEqual
        };
        self.file.clear()?;
        Ok(if advanced {
            Decision::Published
        } else {
            Decision::Stop
        })
    }
}

#[cfg(test)]
mod tests {
    use super::Route;

    #[test]
    fn strict_sync_preserves_scp_spelling_and_refuses_ambiguous_addresses() {
        for address in [
            "git@Host-A:Team/Data.git",
            "alias:/srv/repo.git",
            "git@host:~/data",
        ] {
            let output = format!("{address}\n");
            assert_eq!(Route::address(output.as_bytes()).unwrap(), address);
        }
        for address in [
            "ssh://git@host/path",
            "https://user:secret@host/path",
            "ext::helper",
            "host::other",
            "-option:path",
            "user@-option:path",
            "empty-path.invalid:",
            "host:-option",
            "C:relative",
            "local/path:repo",
            "git@host:path\nsecond:path",
        ] {
            let output = format!("{address}\n");
            let error = Route::address(output.as_bytes()).unwrap_err().to_string();
            assert!(error.contains("destination check failed"), "{error}");
            assert!(!error.contains(address), "{error}");
        }
    }
}
