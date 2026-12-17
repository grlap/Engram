use super::{
    DateTime, FeedId, LocalWorkService, MAX_CATALOG_SECTION_BYTES, MAX_CHANGE_SECTION_BYTES,
    MAX_DELIVERY_STAGE_RETRIES, MAX_READY_SECTION_BYTES, ProjectMemorySignal, ReadyWorkSummary,
    SCHEMA_VERSION, SqliteStore, StageWorkSessionDelivery, StagedWorkChangePage, StoreError, Utc,
    WorkAgentNextLists, WorkAvailability, WorkCatalogQuery, WorkCatalogSummaryPage, WorkChange,
    WorkClaimState, WorkDiscoverySummary, WorkDiscoveryView, WorkFocusView, WorkLifecycle,
    WorkNextPeek, WorkNextQuery, WorkNextReadCut, WorkNextSection, WorkNextView,
    WorkReadyContinuation, WorkReadyNavigation, WorkSectionOmission, WorkSectionOmissionReason,
    WorkSessionState, acknowledge_project_memory_advertisement_best_effort, advisory_error_class,
    agent_work_session, bounded_ready_prefix, compact_text, compact_text_to,
    decode_staged_work_change_page, ensure_agent_response_budget, fit_work_next_response,
    ready_work_summary, selected_work_next_sections, verified_bounded_work_changes,
    work_delivery_boundary,
};

#[derive(Clone, Copy)]
struct AgentNextOptions {
    list_limit: u32,
    peek: bool,
    verbose: bool,
}

struct NextAdvisory {
    read_cut: WorkNextReadCut,
    focus: Option<WorkFocusView>,
    ready: Option<Vec<ReadyWorkSummary>>,
    catalog: Option<WorkCatalogSummaryPage>,
    discovery: WorkDiscoveryView,
    agent_lists: Option<WorkAgentNextLists>,
    claim_lapse_reminder: Option<ClaimLapseReminder>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct LapseKey {
    claim: crate::WorkClaimId,
    fence: i64,
    expiry: DateTime<Utc>,
}

#[derive(Clone, Debug)]
pub(crate) struct ClaimLapseReminder {
    pub(crate) text: String,
    background: Option<LapseKey>,
}

impl ClaimLapseReminder {
    pub(crate) fn unavailable() -> Self {
        Self {
            text: CLAIM_LAPSE_UNAVAILABLE.into(),
            background: None,
        }
    }
}

mod peek;
mod stranded;

/// The reminder a read carries when its own-claim lapse check failed with a
/// non-deadline error; deadline/admission refusals refuse the word, while
/// other lookup failures stay advisory so the read still answers.
pub(crate) const CLAIM_LAPSE_UNAVAILABLE: &str =
    "could not check whether your own claims lapsed; reads never renew a claim";

/// The reminder a read carries when the reader's own claim on `work_ref`
/// lapsed: the lapse and the renewal command, and nothing else.
pub(crate) fn own_claim_lapse_reminder(work_ref: &str) -> String {
    format!(
        "your claim on {work_ref} lapsed; reads never renew it; renew it with engram work claim {work_ref}"
    )
}

impl LocalWorkService {
    /// The agent reminder about this project's backups, read from the records
    /// under the Engram home that holds this store; `None` when the store is
    /// not in a home layout, no target is configured or all is well.
    pub(crate) fn backup_reminder(&self) -> Option<String> {
        let _phase = crate::phase_trace::span(crate::phase_trace::Phase::BackupReminder);
        let home = crate::project_home_of(&self.database, &self.project_id)?;
        crate::backup::reminder::backup_reminder(&home, &self.project_id)
    }

    /// The read reminder that this session's own claim lapsed, naming the item
    /// and the renewal command. It is read on a read-only connection and
    /// changes nothing: no claim, fence, expiry or focus moves, and only a
    /// `claim` renews.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the store or its claim projection cannot
    /// be read.
    pub(crate) fn own_claim_lapse_reminder(
        &self,
        target: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<Option<ClaimLapseReminder>, StoreError> {
        let store = self.read_store_at(now)?;
        self.lapse_in_snapshot(&store, target, false, now)
    }

    fn lapse_in_snapshot(
        &self,
        store: &SqliteStore,
        target: Option<&str>,
        rediscover: bool,
        now: DateTime<Utc>,
    ) -> Result<Option<ClaimLapseReminder>, StoreError> {
        let Some(lapse) =
            store.own_lapsed_claim(&self.project_id, &self.session_id, target, now)?
        else {
            return Ok(None);
        };
        let background = (!lapse.current).then_some(LapseKey {
            claim: lapse.claim.claim_id,
            fence: lapse.claim.fence,
            expiry: lapse.claim.expires_at,
        });
        if !rediscover
            && let Some(key) = background
            && *self.background_lapse() == Some(key)
        {
            return Ok(None);
        }
        Ok(Some(ClaimLapseReminder {
            text: own_claim_lapse_reminder(&lapse.work_ref),
            background,
        }))
    }

    fn background_lapse(&self) -> std::sync::MutexGuard<'_, Option<LapseKey>> {
        self.last_background_lapse
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Another successful read may have returned the warning while this
    /// one was fitting its receipt. Decide and remember under one lock.
    pub(crate) fn accept_lapse(&self, reminder: &ClaimLapseReminder, rediscover: bool) -> bool {
        let Some(key) = reminder.background else {
            return true;
        };
        let mut last = self.background_lapse();
        let changed = *last != Some(key);
        *last = Some(key);
        changed || rediscover
    }

    /// Returns current focus, ready candidates, and the next bounded project delta.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when work projections cannot be read or the
    /// ambient cursor cannot be advanced.
    pub fn work_next(
        &self,
        limit: u32,
        query: WorkNextQuery,
        now: DateTime<Utc>,
    ) -> Result<WorkNextView, StoreError> {
        self.work_next_with_delivery_token(limit, None, None, query, now)
    }

    /// Executes `work_next` with an explicit acknowledgement: `acknowledge_through`
    /// with the opaque token returned by a prior staged page confirms exactly
    /// that page, and nothing else can be acknowledged explicitly. Without
    /// `acknowledge_through`, a call that selects changes instead confirms
    /// whatever page is pending, as [`Self::work_next`] does.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] under the same conditions as [`Self::work_next`],
    /// or when the acknowledgement capability does not bind the pending page.
    pub fn work_next_with_delivery_token(
        &self,
        limit: u32,
        acknowledge_through: Option<i64>,
        acknowledge_token: Option<&str>,
        query: WorkNextQuery,
        now: DateTime<Utc>,
    ) -> Result<WorkNextView, StoreError> {
        self.work_next_internal(
            limit,
            acknowledge_through,
            acknowledge_token,
            query,
            now,
            None,
        )
    }

    /// Builds an agent-rendered view while deferring the memory-signal
    /// acknowledgement until the outer renderer proves that it was delivered.
    pub(crate) fn work_next_for_agent(
        &self,
        limit: u32,
        list_limit: u32,
        verbose: bool,
        query: WorkNextQuery,
        now: DateTime<Utc>,
    ) -> Result<WorkNextView, StoreError> {
        self.work_next_internal(
            limit,
            None,
            None,
            query,
            now,
            Some(AgentNextOptions {
                list_limit,
                peek: false,
                verbose,
            }),
        )
    }

    #[allow(
        clippy::too_many_lines,
        reason = "section selection, exact delivery staging, and final byte fitting stay together so cursor advancement is auditable"
    )]
    fn work_next_internal(
        &self,
        limit: u32,
        acknowledge_through: Option<i64>,
        acknowledge_token: Option<&str>,
        query: WorkNextQuery,
        now: DateTime<Utc>,
        agent_options: Option<AgentNextOptions>,
    ) -> Result<WorkNextView, StoreError> {
        crate::storage::validate_context_generation(query.context_generation.as_deref())?;
        let fit_core = agent_options.is_none_or(|options| options.verbose);
        // The acknowledgement's own shape is refused before the session
        // registers, after the caller's attribution, as before; whether it
        // matches the staged page is checked by storage.
        self.validate_read_attribution(now)?;
        if acknowledge_through.is_some_and(|through| through < 0) {
            return Err(StoreError::InvalidWork(
                crate::storage::refusal_labels::NEGATIVE_ACK_CURSOR.into(),
            ));
        }
        if acknowledge_through.is_none() && acknowledge_token.is_some() {
            return Err(StoreError::InvalidWork(
                "work delivery token requires acknowledge_through".into(),
            ));
        }
        let mut store = self.store_at(now)?;
        if let Some(through) = acknowledge_through {
            store.acknowledge_work_session_delivery(
                &self.project_id,
                &self.session_id,
                through,
                acknowledge_token,
                now,
            )?;
        }
        let sections = selected_work_next_sections(&query.sections);
        let wants_changes = sections.contains(&WorkNextSection::Changes);
        let wants_memories = sections.contains(&WorkNextSection::Memories);
        // Validate and read the advisory memory signal before changing the
        // exact work-change delivery state. An advisory refusal must not make
        // an unseen tentative page look delivered on the caller's next try.
        let memory_advertisement = if wants_memories {
            Some(store.project_memory_advertisement_candidate(
                &self.project_id,
                &self.session_id,
                query.context_generation.as_deref(),
            )?)
        } else {
            None
        };
        let project_feed = FeedId::Project(self.project_id.clone());
        if acknowledge_through.is_none() && wants_changes {
            self.confirm_previous_page(&mut store, now)?;
        }
        let mut omissions = Vec::new();
        let (session, changes, delivered_through) = if wants_changes {
            let mut stage_retries = 0;
            #[cfg(test)]
            let mut stage_hook_used = false;
            loop {
                let (delivery_session, staged_page) = self.delivery_state(&store, now)?;
                if let Some((through, page)) = staged_page {
                    if page.omitted_count > 0 {
                        omissions.push(WorkSectionOmission {
                            section: WorkNextSection::Changes,
                            reason: WorkSectionOmissionReason::Staged,
                            omitted_count: page.omitted_count,
                        });
                    }
                    break (delivery_session, Some(page.changes), through);
                }
                let focused_root_id = work_delivery_boundary(
                    &store,
                    &self.project_id,
                    &self.session_id,
                    delivery_session.focused_work_id,
                )?;
                let entries =
                    store.work_feed_after(&project_feed, delivery_session.project_cursor, limit)?;
                let candidate_count = entries.len();
                let changes = verified_bounded_work_changes(
                    &store,
                    &self.project_id,
                    &self.session_id,
                    focused_root_id,
                    entries,
                    delivery_session.project_cursor,
                    MAX_CHANGE_SECTION_BYTES,
                )?;
                let selected_through = changes
                    .last()
                    .map_or(delivery_session.project_cursor, |change| {
                        change.entry.position.position
                    });
                let omitted_count = candidate_count - changes.len();
                let payload = serde_json_canonicalizer::to_vec(&StagedWorkChangePage {
                    schema_version: SCHEMA_VERSION,
                    changes: changes.clone(),
                    omitted_count,
                })?;
                let delivered_entries = changes
                    .iter()
                    .map(|change| change.entry.clone())
                    .collect::<Vec<_>>();
                #[cfg(test)]
                if !stage_hook_used && let Some(hook) = &self.delivery_stage_hook {
                    hook.entered.wait();
                    hook.release.wait();
                    stage_hook_used = true;
                }
                let staged = store.stage_work_session_delivery(
                    &self.project_id,
                    &self.session_id,
                    StageWorkSessionDelivery {
                        expected_confirmed_through: delivery_session.project_cursor,
                        expected_focused_work_id: delivery_session.focused_work_id,
                        delivered_through: selected_through,
                        delivered_entries: &delivered_entries,
                        delivery_payload: &payload,
                        now,
                    },
                )?;
                if let Some(staged) = staged {
                    if omitted_count > 0 {
                        omissions.push(WorkSectionOmission {
                            section: WorkNextSection::Changes,
                            reason: WorkSectionOmissionReason::Staged,
                            omitted_count,
                        });
                    }
                    break (staged, Some(changes), selected_through);
                }
                stage_retries += 1;
                if stage_retries >= MAX_DELIVERY_STAGE_RETRIES {
                    return Err(StoreError::InvalidWork(
                        "work delivery basis changed repeatedly; retry work_next".into(),
                    ));
                }
            }
        } else {
            let session = store.work_session_state(&self.project_id, &self.session_id, now)?;
            let confirmed = session.project_cursor;
            (session, None, confirmed)
        };
        #[cfg(test)]
        if let Some(hook) = &self.advisory_read_hook {
            hook.entered.wait();
            hook.release.wait();
        }
        let NextAdvisory {
            read_cut,
            focus,
            ready,
            catalog,
            discovery,
            agent_lists,
            claim_lapse_reminder,
        } = store.work_read_snapshot(|store| {
            self.next_advisory(store, limit, &query, now, agent_options, &mut omissions)
        })?;
        let memories = memory_advertisement
            .as_ref()
            .map(|advertisement| ProjectMemorySignal {
                count: advertisement.count,
                changed: advertisement.changed,
                changes: advertisement.changes.clone(),
            });
        let mut response = WorkNextView {
            build_fingerprint: crate::build_identity::current().build_fingerprint.clone(),
            read_cut,
            context_generation: query.context_generation,
            session: agent_work_session(&session),
            discovery,
            agent_lists,
            focus,
            ready,
            catalog,
            changes,
            memories,
            delivered_through: wants_changes.then_some(delivered_through),
            delivery_token: wants_changes
                .then(|| session.tentative_delivery_token.clone())
                .flatten(),
            omissions,
            memory_advertisement: None,
            backup_reminder: None,
            claim_lapse_reminder,
            peek: None,
        };
        if fit_core {
            fit_work_next_response(&mut response)?;
            ensure_agent_response_budget(&response, "work_next")?;
        }
        if response.memories.is_some()
            && let Some(advertisement) = memory_advertisement
            && advertisement.changed
        {
            if agent_options.is_some() {
                response.memory_advertisement = Some(advertisement);
            } else {
                acknowledge_project_memory_advertisement_best_effort(
                    &mut store,
                    &self.project_id,
                    &self.session_id,
                    &advertisement,
                );
            }
        }
        Ok(response)
    }

    /// Counts the page returned by this session's previous call as delivered,
    /// now that the session asks for the next one; an agent never
    /// acknowledges. The read only skips the write when nothing is pending.
    /// The confirmation itself does not depend on what the read saw, so
    /// another process advancing this session in between cannot make it fail.
    fn confirm_previous_page(
        &self,
        store: &mut SqliteStore,
        now: DateTime<Utc>,
    ) -> Result<(), StoreError> {
        let previous = store.work_session_state(&self.project_id, &self.session_id, now)?;
        if previous.tentative_project_cursor.is_some() {
            store.confirm_pending_work_session_delivery(&self.project_id, &self.session_id, now)?;
        }
        Ok(())
    }

    /// This session's delivery state and, when a page is staged, that page
    /// with its last position, read from one commit. Another process using
    /// the same session may confirm or re-stage the page at any moment. Read
    /// apart, the row could name a page whose payload is already gone or has
    /// been replaced, and that would be reported as a broken projection.
    fn delivery_state(
        &self,
        store: &SqliteStore,
        now: DateTime<Utc>,
    ) -> Result<(WorkSessionState, Option<(i64, StagedWorkChangePage)>), StoreError> {
        store.work_read_snapshot(|store| {
            let session = store.work_session_state(&self.project_id, &self.session_id, now)?;
            let Some(through) = session.tentative_project_cursor else {
                return Ok((session, None));
            };
            let payload = store
                .staged_work_session_delivery_payload(&self.project_id, &self.session_id)?
                .ok_or_else(|| {
                    StoreError::InvalidWorkProjection(
                        "pending work delivery has no exact staged payload".into(),
                    )
                })?;
            let page = decode_staged_work_change_page(
                store,
                &self.session_id,
                &self.project_id,
                session.project_cursor,
                through,
                &payload,
            )?;
            Ok((session, Some((through, page))))
        })
    }

    /// Reads projections only; the caller owns the advisory snapshot.
    #[allow(
        clippy::too_many_lines,
        reason = "selected advisory sections share one read cut"
    )]
    fn next_advisory(
        &self,
        store: &SqliteStore,
        limit: u32,
        query: &WorkNextQuery,
        now: DateTime<Utc>,
        agent_options: Option<AgentNextOptions>,
        omissions: &mut Vec<WorkSectionOmission>,
    ) -> Result<NextAdvisory, StoreError> {
        let sections = selected_work_next_sections(&query.sections);
        let wants_focus = sections.contains(&WorkNextSection::Focus);
        let wants_ready = sections.contains(&WorkNextSection::Ready);
        let wants_catalog = sections.contains(&WorkNextSection::Catalog);
        let fit_core = agent_options.is_none_or(|options| options.verbose);
        let project_feed = FeedId::Project(self.project_id.clone());
        // This first read pins the same snapshot as the advisory
        // sections below, independently of the earlier staged page.
        let read_cut = WorkNextReadCut {
            project_position: store.work_feed_head(&project_feed)?,
            observed_at: now,
        };
        let focus = if wants_focus {
            // The staged session remains the delivery basis; advisory
            // focus must bind the session visible inside this read cut.
            store
                .work_session_state(&self.project_id, &self.session_id, now)?
                .focused_work_id
                .map(|work_id| {
                    if fit_core {
                        self.focus_view(store, work_id, true, false, now)
                    } else {
                        self.focus_view_for_projection(
                            store,
                            work_id,
                            true,
                            false,
                            super::service::FocusText::Summary,
                            now,
                        )
                    }
                })
                .transpose()?
        } else {
            None
        };
        let ready = if wants_ready {
            let source = store.ready_work(&self.project_id, now, limit)?;
            let source_count = source.len();
            let bounded = bounded_ready_prefix(
                source.into_iter().map(ready_work_summary).collect(),
                MAX_READY_SECTION_BYTES,
            )?;
            if source_count > bounded.len() {
                omissions.push(WorkSectionOmission {
                    section: WorkNextSection::Ready,
                    reason: WorkSectionOmissionReason::ByteBudget,
                    omitted_count: source_count - bounded.len(),
                });
            }
            Some(bounded)
        } else {
            None
        };
        let after = query
            .after
            .as_deref()
            .map(|work_ref| store.resolve_work_ref(&self.project_id, work_ref))
            .transpose()?
            .map(|work| work.work_id);
        let catalog = if wants_catalog {
            let source = store.query_work_catalog(
                &self.project_id,
                now,
                &WorkCatalogQuery {
                    search: query.search.clone(),
                    lifecycles: query.lifecycles.clone(),
                    availabilities: query.availabilities.clone(),
                    blocked_only: query.blocked_only,
                    assigned_to: query.assigned_to.clone(),
                    held_by: None,
                    label: query.label.clone(),
                    parent_id: None,
                    child_requirement: None,
                    after,
                    after_priority: None,
                    ready_priority_order: false,
                    limit,
                },
            )?;
            let source_count = source.items.len();
            let source_next_after = source.next_after;
            let items = bounded_ready_prefix(
                source.items.into_iter().map(ready_work_summary).collect(),
                MAX_CATALOG_SECTION_BYTES,
            )?;
            if source_count > items.len() {
                omissions.push(WorkSectionOmission {
                    section: WorkNextSection::Catalog,
                    reason: WorkSectionOmissionReason::ByteBudget,
                    omitted_count: source_count - items.len(),
                });
            }
            let next_after = if source_count > items.len() {
                items.last().map(|item| item.work.work_id)
            } else {
                source_next_after
            };
            Some(WorkCatalogSummaryPage { items, next_after })
        } else {
            None
        };
        let mut discovery = WorkDiscoveryView::default();
        for (section, assigned) in [
            (WorkNextSection::Assigned, true),
            (WorkNextSection::Participated, false),
        ] {
            if sections.contains(&section) {
                let page = store.work_discovery(
                    &self.project_id,
                    &self.session_id,
                    &self.actor_id,
                    assigned,
                    now,
                )?;
                let rows = page
                    .items
                    .into_iter()
                    .map(|row| {
                        let statuses = if assigned {
                            self.status_for_item(store, row.work.work_id, now)?
                        } else {
                            (None, None)
                        };
                        let mut summary = discovery_summary(row, self.display_identity(), now);
                        summary.current_status = statuses.0;
                        summary.status_observation = statuses.1;
                        Ok(summary)
                    })
                    .collect::<Result<Vec<_>, StoreError>>()?;
                if assigned {
                    discovery.assigned = rows;
                    discovery.assigned_omitted = page.omitted;
                } else {
                    discovery.participated = rows;
                    discovery.participated_omitted = page.omitted;
                }
            }
        }
        if sections.contains(&WorkNextSection::Participated)
            && self.attribution_defaults.actor.is_none()
        {
            // Same-actor continuity follows the session's own rows within the
            // same budget; it is navigation only and inherits nothing.
            let page = store.work_discovery_same_actor(
                &self.project_id,
                &self.session_id,
                &self.actor_id,
                now,
            )?;
            let room = crate::storage::DISCOVERY_ROWS.saturating_sub(discovery.participated.len());
            let shown = page.items.len().min(room);
            discovery.participated_omitted += page.omitted + (page.items.len() - shown);
            discovery
                .participated
                .extend(page.items.into_iter().take(shown).map(|row| {
                    let mut summary = discovery_summary(row, self.display_identity(), now);
                    // The note is by another session; never call it this one's.
                    summary.note_session_id = None;
                    summary.continuity = Some(super::SAME_ACTOR_OTHER_SESSION.to_owned());
                    summary
                }));
        }
        if sections.contains(&WorkNextSection::Participated) {
            match self.stranded_children_advice(store, now) {
                Ok((rows, omitted)) => {
                    discovery.stranded_children = rows;
                    discovery.stranded_children_omitted = omitted;
                    discovery.stranded_children_next =
                        (omitted > 0).then(|| "engram work ls --blocked".into());
                }
                Err(error) => {
                    discovery.stranded_children_unavailable = true;
                    discovery.stranded_children_error_class = Some(advisory_error_class(&error));
                }
            }
        }
        let agent_lists = agent_options
            .map(|options| self.agent_next_lists(store, options.list_limit, options.verbose, now))
            .transpose()?;
        // The agent words also say when this session's own claim lapsed,
        // read in this cut on this connection; nothing is renewed.
        let claim_lapse_reminder = agent_options.and_then(|options| {
            self.lapse_in_snapshot(store, None, options.peek || options.verbose, now)
                .unwrap_or_else(|_| {
                    self.taint_read_connection();
                    Some(ClaimLapseReminder::unavailable())
                })
        });

        Ok(NextAdvisory {
            read_cut,
            focus,
            ready,
            catalog,
            discovery,
            agent_lists,
            claim_lapse_reminder,
        })
    }

    fn agent_next_lists(
        &self,
        store: &SqliteStore,
        limit: u32,
        verbose: bool,
        now: DateTime<Utc>,
    ) -> Result<WorkAgentNextLists, StoreError> {
        let claims = store.live_work_claims(&self.project_id, now)?;
        let mine = claims
            .iter()
            .filter(|(_, holder, _)| *holder == self.session_id)
            .map(|(id, _, expiry)| (*id, *expiry))
            .collect::<std::collections::HashMap<_, _>>();
        let mut held: Vec<_> = if mine.is_empty() {
            Vec::new()
        } else {
            store
                .query_work_catalog(
                    &self.project_id,
                    now,
                    &WorkCatalogQuery {
                        held_by: Some(self.session_id.clone()),
                        lifecycles: vec![WorkLifecycle::Open],
                        limit: u32::try_from(mine.len()).unwrap_or(u32::MAX),
                        ..WorkCatalogQuery::default()
                    },
                )?
                .items
                .into_iter()
                .map(ready_work_summary)
                .filter_map(|item| mine.get(&item.work.work_id).map(|expiry| (item, *expiry)))
                .collect()
        };
        for (item, _) in &mut held {
            (item.work.current_status, item.work.status_observation) =
                self.status_for_item(store, item.work.work_id, now)?;
        }
        let mut ready = self.agent_catalog(
            store,
            if verbose {
                limit
            } else {
                limit.saturating_add(1)
            },
            vec![WorkAvailability::Ready],
            !verbose,
            now,
        )?;
        let ready_navigation = if verbose {
            None
        } else {
            let more = ready.len() > limit as usize;
            ready.truncate(limit as usize);
            let cut = store.work_read_cut(&self.project_id, now)?;
            let mut filters = WorkCatalogQuery {
                lifecycles: vec![WorkLifecycle::Open],
                availabilities: vec![WorkAvailability::Ready],
                ready_priority_order: true,
                ..WorkCatalogQuery::default()
            };
            SqliteStore::normalize_catalog_filters(&mut filters);
            let mut continuations =
                vec![(more || !ready.is_empty()).then_some(WorkReadyContinuation::Fresh)];
            for (index, row) in ready.iter().enumerate() {
                continuations.push(if more || index + 1 < ready.len() {
                    Some(WorkReadyContinuation::After(
                        super::catalog::listing_continuation(
                            &self.project_id,
                            &filters,
                            row.work.work_id,
                            row.work.priority,
                            super::catalog::ListingBasis::ProjectCut { cut: cut.clone() },
                        )?,
                    ))
                } else {
                    None
                });
            }
            Some(WorkReadyNavigation {
                limit,
                continuations,
            })
        };
        Ok(WorkAgentNextLists {
            held,
            ready,
            ready_navigation,
            claims,
        })
    }

    fn agent_catalog(
        &self,
        store: &SqliteStore,
        limit: u32,
        availabilities: Vec<WorkAvailability>,
        ready_priority_order: bool,
        now: DateTime<Utc>,
    ) -> Result<Vec<ReadyWorkSummary>, StoreError> {
        let wanted = usize::try_from(limit).unwrap_or(usize::MAX).max(1);
        let mut items = Vec::new();
        let mut query = WorkCatalogQuery {
            lifecycles: vec![WorkLifecycle::Open],
            availabilities,
            ready_priority_order,
            ..WorkCatalogQuery::default()
        };
        loop {
            query.limit = u32::try_from(wanted - items.len()).unwrap_or(u32::MAX);
            let page = store.query_work_catalog(&self.project_id, now, &query)?;
            let page_len = page.items.len();
            items.extend(page.items.into_iter().map(ready_work_summary));
            match page.next_after {
                Some(next) if page_len > 0 && items.len() < wanted => {
                    query.after = Some(next);
                    query.after_priority = items.last().map(|item| item.work.priority);
                }
                _ => break,
            }
        }
        items.truncate(wanted);
        Ok(items)
    }

    /// Acknowledges the exact project-memory advisory candidate retained in an
    /// agent response after its final byte shedding and rendering pass.
    pub(crate) fn acknowledge_work_next_memories(&self, view: &WorkNextView, now: DateTime<Utc>) {
        let Some(advertisement) = &view.memory_advertisement else {
            return;
        };
        let Ok(mut store) = self.store_at(now) else {
            return;
        };
        acknowledge_project_memory_advertisement_best_effort(
            &mut store,
            &self.project_id,
            &self.session_id,
            advertisement,
        );
    }
}

fn discovery_summary(
    row: crate::storage::WorkDiscoveryRow,
    identity: super::identity::DisplayIdentity<'_>,
    now: DateTime<Utc>,
) -> WorkDiscoverySummary {
    let holder = row
        .claim
        .as_ref()
        .filter(|claim| claim.state == WorkClaimState::Active && claim.expires_at > now)
        .map_or_else(
            || "unclaimed".into(),
            |claim| identity.session(&claim.holder),
        );
    WorkDiscoverySummary {
        note_identity: row.note_identity,
        current_status: None,
        status_observation: None,
        external_ref: row.work.external_ref,
        work_ref: row.work.short_ref,
        title: compact_text(&row.work.title),
        holder,
        // Storage verifies the selected note's session. Raw session detail is
        // own-actor-only; a shared session spelling does not identify an actor,
        // and a note this actor made as another kind of actor is not its own.
        note_session_id: (row.note_actor_id.as_deref() == Some(identity.actor)
            && row.note_actor_kind.as_deref() == Some(super::WORD_ACTOR_KIND))
        .then(|| identity.session.clone()),
        note: row.note.map(|note| compact_text(&note)),
        continuity: None,
    }
}

#[cfg(test)]
mod tests;
