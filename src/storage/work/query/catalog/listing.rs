use super::{
    Connection, DateTime, SqliteStore, StoreError, Utc, Value, WorkCatalogPage, WorkCatalogQuery,
    WorkClaim, current_work_priority, normalize_work_catalog_key, params, ready_listing_order,
    ready_seek_key, work_catalog_page_on, work_catalog_sql,
};
use crate::domain::{FeedId, ProjectId, WorkCatalogReadCut};
use crate::storage::work::search_budget;

/// What a listing continuation is checked against.
#[derive(Clone, Copy, Debug)]
pub(crate) enum ListingExpectation<'a> {
    /// Exploratory `ls` live keyset pagination: checked only against clock
    /// reversal; project-head movement is reported as a notice rather than
    /// refused, and continuation pages run no full membership or count scan.
    Live {
        observed_at: DateTime<Utc>,
        project_position: i64,
        first_page_total: usize,
        shown_before: usize,
    },
    /// Compact `next`'s ready navigation, which reads no complete sequence:
    /// its project cut, refused by any project write or the next time
    /// transition.
    ProjectCut(&'a WorkCatalogReadCut),
}

/// One counted or continued catalog page and its snapshot metadata.
pub(crate) struct WorkCatalogContinuation {
    pub(crate) page: WorkCatalogPage,
    pub(crate) first_page_total: usize,
    pub(crate) preceding: usize,
    pub(crate) claims: Vec<WorkClaim>,
    pub(crate) project_position: i64,
    pub(crate) project_moved: bool,
    pub(crate) note_matches: std::collections::BTreeMap<uuid::Uuid, super::WorkNoteSearchMatch>,
}

impl SqliteStore {
    /// Shared transient cut for explicit listing and record-window readers.
    /// Call inside the same snapshot as the corresponding projection.
    pub(crate) fn work_read_cut(
        &self,
        project: &ProjectId,
        now: DateTime<Utc>,
    ) -> Result<WorkCatalogReadCut, StoreError> {
        catalog_cut(self, project, now)
    }
    /// Canonicalize filter identity with exactly the catalog's matching rules.
    pub(crate) fn normalize_catalog_filters(query: &mut WorkCatalogQuery) {
        for field in [&mut query.search, &mut query.label, &mut query.assigned_to] {
            *field = field
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(normalize_work_catalog_key);
        }
        query.after = None;
        query.after_priority = None;
        query.limit = 0;
    }

    /// Reads one `ls` page and its continuation metadata in a single snapshot.
    /// Ambient catalogs never enter this reader.
    ///
    /// - First page (`expected == None`): runs one count query (for the
    ///   first-page historical total) plus the page query, and records the
    ///   project-feed head.
    /// - Exploratory `ls` continuation (`ListingExpectation::Live`): checks
    ///   only clock reversal (`now >= observed_at`), compares the current
    ///   project-feed head against the first page's head for an honest
    ///   movement notice, and runs only the keyset-seeked page query (no full
    ///   membership/count scan, even when the anchor was removed or
    ///   reprioritized).
    /// - Compact `next` ready navigation (`ListingExpectation::ProjectCut`):
    ///   retains exact project-cut invalidation (any project write, crossed
    ///   time boundary, or clock reversal refuses) and anchor validation.
    pub(crate) fn query_work_catalog_continuation(
        &self,
        project: &ProjectId,
        now: DateTime<Utc>,
        query: &WorkCatalogQuery,
        expected: Option<ListingExpectation<'_>>,
    ) -> Result<WorkCatalogContinuation, StoreError> {
        search_budget::run(&self.connection, query.search.as_deref(), || {
            self.work_read_snapshot(|store| match expected {
                Some(ListingExpectation::Live {
                    observed_at,
                    project_position,
                    first_page_total,
                    shown_before,
                }) => {
                    if now < observed_at {
                        return Err(cursor_invalid(
                            "catalog clock moved backward; start a fresh listing",
                        ));
                    }
                    let current_head = store.work_feed_head(&FeedId::Project(project.clone()))?;
                    let project_moved = current_head != project_position;
                    let lookahead = (query.limit.clamp(1, 1_000) as usize).saturating_add(1);
                    let matches =
                        store.catalog_note_matches(project, now, query, Some(lookahead))?;
                    let ids = super::note_search::matching_ids(&matches)?;
                    let mut claims = Vec::new();
                    let page = work_catalog_page_on(
                        &store.connection,
                        project,
                        now,
                        query,
                        ids.as_deref(),
                        Some(&mut claims),
                    )?;
                    Ok(WorkCatalogContinuation {
                        page,
                        first_page_total,
                        preceding: shown_before,
                        claims,
                        project_position,
                        project_moved,
                        note_matches: matches,
                    })
                }
                Some(ListingExpectation::ProjectCut(cut)) => {
                    let current_head = store.work_feed_head(&FeedId::Project(project.clone()))?;
                    let changed = now < cut.observed_at
                        || current_head != cut.project_position
                        || cut
                            .valid_until_ms
                            .is_some_and(|until| now.timestamp_millis() >= until);
                    if changed {
                        return Err(cursor_invalid("catalog changed; start a fresh listing"));
                    }
                    if let Some((encoded, after)) = ready_seek_key(query)?
                        && current_work_priority(&store.connection, after)? != Some(encoded)
                    {
                        return Err(cursor_invalid(
                            "continuation item no longer matches this listing",
                        ));
                    }
                    let matches = store.catalog_note_matches(project, now, query, None)?;
                    let ids = super::note_search::matching_ids(&matches)?;
                    let (total, preceding, anchor) = catalog_count_and_prefix(
                        &store.connection,
                        project,
                        now,
                        query,
                        ids.as_deref(),
                    )?;
                    if query.after.is_some() && !anchor {
                        return Err(cursor_invalid(
                            "continuation item no longer matches this listing",
                        ));
                    }
                    #[cfg(test)]
                    super::tests::after_catalog_count();
                    let mut claims = Vec::new();
                    let page = work_catalog_page_on(
                        &store.connection,
                        project,
                        now,
                        query,
                        ids.as_deref(),
                        Some(&mut claims),
                    )?;
                    Ok(WorkCatalogContinuation {
                        page,
                        first_page_total: total,
                        preceding,
                        claims,
                        project_position: current_head,
                        project_moved: false,
                        note_matches: matches,
                    })
                }
                None => {
                    let current_head = store.work_feed_head(&FeedId::Project(project.clone()))?;
                    let matches = store.catalog_note_matches(project, now, query, None)?;
                    let ids = super::note_search::matching_ids(&matches)?;
                    let total =
                        catalog_count(&store.connection, project, now, query, ids.as_deref())?;
                    #[cfg(test)]
                    super::tests::after_catalog_count();
                    let mut claims = Vec::new();
                    let page = work_catalog_page_on(
                        &store.connection,
                        project,
                        now,
                        query,
                        ids.as_deref(),
                        Some(&mut claims),
                    )?;
                    Ok(WorkCatalogContinuation {
                        page,
                        first_page_total: total,
                        preceding: 0,
                        claims,
                        project_position: current_head,
                        project_moved: false,
                        note_matches: matches,
                    })
                }
            })
        })
    }
}

/// Counts all matching items for the first page's historical total without
/// sorting or hashing the full sequence.
fn catalog_count(
    connection: &Connection,
    project: &ProjectId,
    now: DateTime<Utc>,
    query: &WorkCatalogQuery,
    note_matches: Option<&str>,
) -> Result<usize, StoreError> {
    let (sql, parameters) = work_catalog_sql(connection, project, now, query, false, note_matches)?;
    #[cfg(test)]
    {
        crate::storage::work::WORK_CATALOG_COUNT_QUERIES.with(|count| count.set(count.get() + 1));
        crate::storage::work::WORK_CATALOG_CLASSIFIED_QUERIES
            .with(|count| count.set(count.get() + 1));
    }
    let mut statement = connection.prepare(&sql)?;
    let count: i64 = statement.query_row(rusqlite::params_from_iter(parameters.iter()), |row| {
        search_budget::record_row(connection, row)?;
        row.get(0)
    })?;
    usize::try_from(count).map_err(|_| {
        StoreError::InvalidWorkProjection("catalog count is outside the supported range".into())
    })
}

/// Counts total matches, prefix items at or before `query.after`, and anchor
/// membership for compact `next`'s `ProjectCut` continuation without sorting
/// or hashing.
fn catalog_count_and_prefix(
    connection: &Connection,
    project: &ProjectId,
    now: DateTime<Utc>,
    query: &WorkCatalogQuery,
    note_matches: Option<&str>,
) -> Result<(usize, usize, bool), StoreError> {
    let Some(after) = query.after else {
        let total = catalog_count(connection, project, now, query, note_matches)?;
        return Ok((total, 0, false));
    };
    let (sql, mut parameters) =
        work_catalog_sql(connection, project, now, query, false, note_matches)?;
    let count = "SELECT COUNT(*) FROM classified";
    if !sql.contains(count) {
        return Err(StoreError::InvalidWorkProjection(
            "catalog query lost its count selection; the prefix count cannot be derived".into(),
        ));
    }
    parameters.push(Value::Text(after.0.to_string()));
    let after_param = format!("?{}", parameters.len());
    let at_or_before = if ready_listing_order(query) {
        let priority = query
            .after_priority
            .ok_or_else(|| cursor_invalid("ready listing continuation requires after_priority"))?;
        parameters.push(Value::Integer(i64::from(priority)));
        let priority_param = format!("?{}", parameters.len());
        format!(
            "(priority < {priority_param} OR (priority = {priority_param} AND work_id <= {after_param}))"
        )
    } else {
        format!("work_id <= {after_param}")
    };
    let replacement = format!(
        "SELECT COUNT(*), COALESCE(SUM(CASE WHEN {at_or_before} THEN 1 ELSE 0 END), 0), COALESCE(MAX(CASE WHEN work_id = {after_param} THEN 1 ELSE 0 END), 0) FROM classified"
    );
    let sql = sql.replace(count, &replacement);
    #[cfg(test)]
    {
        crate::storage::work::WORK_CATALOG_COUNT_QUERIES.with(|count| count.set(count.get() + 1));
        crate::storage::work::WORK_CATALOG_CLASSIFIED_QUERIES
            .with(|count| count.set(count.get() + 1));
    }
    let mut statement = connection.prepare(&sql)?;
    let (total, preceding, anchor): (i64, i64, i64) =
        statement.query_row(rusqlite::params_from_iter(parameters.iter()), |row| {
            search_budget::record_row(connection, row)?;
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })?;
    let total = usize::try_from(total).map_err(|_| {
        StoreError::InvalidWorkProjection("catalog count is outside the supported range".into())
    })?;
    let preceding = usize::try_from(preceding).map_err(|_| {
        StoreError::InvalidWorkProjection(
            "catalog preceding count is outside the supported range".into(),
        )
    })?;
    Ok((total, preceding, anchor != 0))
}

fn catalog_cut(
    store: &SqliteStore,
    project: &ProjectId,
    now: DateTime<Utc>,
) -> Result<WorkCatalogReadCut, StoreError> {
    let project_position = store.work_feed_head(&FeedId::Project(project.clone()))?;
    // Read-only time transitions can alter matching, holder words or detach
    // advice even when no new project event is appended. Projection columns
    // truncate to milliseconds while canonical holders retain finer precision.
    // Include the current millisecond conservatively: a cut observed during a
    // boundary millisecond cannot be continued; a fresh later listing can.
    #[cfg(test)]
    crate::storage::work::WORK_CATALOG_EXPIRY_QUERIES.with(|count| count.set(count.get() + 1));
    let valid_until_ms = store.connection.query_row(
        "SELECT MIN(wake) FROM (
             SELECT deferred_until_ms AS wake FROM work_items
             WHERE project_id = ?1 AND lifecycle = 'open' AND deferred_until_ms >= ?2
             UNION ALL
             SELECT claim.expires_at_ms FROM work_claims claim
             JOIN work_items item ON item.active_run_id = claim.run_id
             WHERE item.project_id = ?1 AND claim.state = 'active' AND claim.expires_at_ms >= ?2
             UNION ALL
             SELECT offer.expires_at_ms FROM work_handoff_offers offer
             JOIN work_items item ON item.active_run_id = offer.run_id
             WHERE item.project_id = ?1 AND offer.state = 'offered' AND offer.expires_at_ms >= ?2
         )",
        params![project.0, now.timestamp_millis()],
        |row| row.get(0),
    )?;
    Ok(WorkCatalogReadCut {
        project_position,
        observed_at: now,
        valid_until_ms,
    })
}

fn cursor_invalid(reason: &str) -> StoreError {
    StoreError::WorkCatalogCursorInvalid {
        reason: reason.into(),
    }
}
