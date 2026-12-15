use super::{
    Connection, DateTime, ReadyWork, SqliteStore, StoreError, Utc, Value, WorkAvailability,
    WorkCatalogPage, WorkCatalogQuery, WorkClaim, WorkId, WorkItem, WorkLifecycle, encode_state,
    live_handoff_on, normalize_work_catalog_key, params, parse_work_id,
};
use crate::storage::work::search_budget;
use rusqlite::OptionalExtension;

#[cfg(test)]
mod tests;

mod listing;
mod note_search;
mod page;
pub(crate) use listing::ListingExpectation;
pub(crate) use note_search::WorkNoteSearchMatch;

/// A child-requirement filter without its parent; the listing words refuse
/// the same combination first.
pub(crate) const CHILD_REQUIREMENT_NEEDS_PARENT_REFUSAL: crate::argument_names::Twin =
    crate::argument_names::Twin {
        cli: "optional/required listing needs --under PARENT",
        mcp: "optional/required listing needs under",
    };

const PROJECTED_WORK_AVAILABILITY_SQL: &str = r"
    CASE
        WHEN candidate.lifecycle != 'open' THEN 'closed'
        WHEN candidate.active_run_id IS NULL AND EXISTS (
            SELECT 1 FROM work_runs retired
            WHERE retired.work_id = candidate.work_id
              AND retired.state = 'superseded_by_import'
              AND retired.completion_seal_id IS NULL
              AND retired.generation = (
                  SELECT MAX(latest.generation) FROM work_runs latest
                  WHERE latest.work_id = candidate.work_id
              )
        ) THEN 'waiting'
        WHEN (candidate.active_run_id IS NOT NULL AND NOT EXISTS (
            SELECT 1
            FROM work_runs run
            JOIN work_root_executions execution
              ON execution.root_execution_id = run.root_execution_id
            WHERE run.run_id = candidate.active_run_id
              AND run.work_id = candidate.work_id
              AND execution.project_id = candidate.project_id
              AND execution.root_id = candidate.root_id
              AND execution.state = 'active'
        )) OR (candidate.active_run_id IS NULL
               AND COALESCE(CASE WHEN octet_length(candidate.item_json) <= UNIT_BYTES
                                 THEN json_extract(candidate.item_json, '$.restored')
                                 ELSE 1 END, 0) != 1)
          OR EXISTS (
            WITH RECURSIVE ancestors(work_id, parent_id, lifecycle) AS (
                SELECT parent.work_id, parent.parent_id, parent.lifecycle
                FROM work_items parent
                WHERE parent.work_id = candidate.parent_id
                UNION ALL
                SELECT parent.work_id, parent.parent_id, parent.lifecycle
                FROM work_items parent
                JOIN ancestors ON parent.work_id = ancestors.parent_id
            )
            SELECT 1 FROM ancestors WHERE lifecycle != 'open'
        ) THEN 'blocked'
        WHEN candidate.deferred_until_ms IS NOT NULL
          AND candidate.deferred_until_ms > ?2 THEN 'deferred'
        WHEN EXISTS (
            SELECT 1 FROM work_blockers blocker
            WHERE blocker.work_id = candidate.work_id AND blocker.state = 'active'
        ) OR EXISTS (
            SELECT 1
            FROM work_prerequisites edge
            LEFT JOIN work_items prerequisite
              ON prerequisite.work_id = edge.prerequisite_id
            LEFT JOIN work_items replacement
              ON replacement.work_id = prerequisite.superseded_by
            WHERE edge.work_id = candidate.work_id
              AND (
                  prerequisite.work_id IS NULL
                  OR NOT (
                      prerequisite.lifecycle = 'completed'
                      OR (
                          prerequisite.lifecycle = 'superseded'
                          AND replacement.lifecycle = 'completed'
                      )
                  )
              )
        ) THEN 'blocked'
        WHEN EXISTS (
            SELECT 1 FROM work_claims claim
            WHERE claim.run_id = candidate.active_run_id
              AND claim.state = 'active'
              AND claim.expires_at_ms > ?2
        ) THEN CASE WHEN EXISTS (
            SELECT 1 FROM work_runs run
            WHERE run.run_id = candidate.active_run_id
              AND run.last_checkpoint_id IS NOT NULL
        ) THEN 'active' ELSE 'claimed' END
        ELSE 'ready'
    END
";
const PROJECTED_WORK_HAS_BLOCKER_SQL: &str = r"
    EXISTS (
        SELECT 1 FROM work_blockers blocker
        WHERE blocker.work_id = candidate.work_id AND blocker.state = 'active'
    ) OR EXISTS (
        SELECT 1
        FROM work_prerequisites edge
        LEFT JOIN work_items prerequisite
          ON prerequisite.work_id = edge.prerequisite_id
        LEFT JOIN work_items replacement
          ON replacement.work_id = prerequisite.superseded_by
        WHERE edge.work_id = candidate.work_id
          AND (
              prerequisite.work_id IS NULL
              OR NOT (
                  prerequisite.lifecycle = 'completed'
                  OR (
                      prerequisite.lifecycle = 'superseded'
                      AND replacement.lifecycle = 'completed'
                  )
              )
          )
    )
";

/// Advisory only, after the caller finds a terminal ancestor and no independent
/// blockers/prerequisites. Detach rechecks the full canonical basis under its lock.
pub(super) fn projected_detach_admitted(
    connection: &Connection,
    item: &WorkItem,
    now: DateTime<Utc>,
) -> Result<bool, StoreError> {
    if item.lifecycle != WorkLifecycle::Open
        || item.parent_id.is_none()
        || item.deferred_until.is_some_and(|until| until > now)
    {
        return Ok(false);
    }
    if let Some(run_id) = item.active_run_id
        && live_handoff_on(connection, run_id, now)?.is_some()
    {
        return Ok(false);
    }
    connection
        .query_row(
            "SELECT NOT EXISTS (
             WITH RECURSIVE descendants(work_id, lifecycle) AS (
                 SELECT work_id, lifecycle FROM work_items WHERE parent_id = ?1
                 UNION SELECT child.work_id, child.lifecycle FROM work_items child
                 JOIN descendants parent ON child.parent_id = parent.work_id
             ) SELECT 1 FROM descendants WHERE lifecycle IN ('open', 'proposed')
         ) AND NOT EXISTS (
             SELECT 1 FROM work_claims WHERE run_id = ?2 AND state = 'active' AND expires_at_ms > ?3
         )",
            params![
                item.work_id.0.to_string(),
                item.active_run_id.map(|id| id.0.to_string()),
                now.timestamp_millis()
            ],
            |row| row.get(0),
        )
        .map_err(StoreError::from)
}

/// The open direct child of `parent_id` on which `holder` has a live claim,
/// first in the `ls --ready` order. Read from claim metadata alone, so no
/// sibling's stored body is touched; the claim path revalidates the child.
pub(in crate::storage::work) fn held_open_child_on(
    connection: &Connection,
    parent_id: WorkId,
    holder: &crate::domain::SessionId,
    now: DateTime<Utc>,
) -> Result<Option<WorkId>, StoreError> {
    connection
        .query_row(
            "SELECT candidate.work_id
             FROM work_items candidate
             JOIN work_claims claim ON claim.run_id = candidate.active_run_id
             WHERE candidate.parent_id = ?1 AND candidate.lifecycle = 'open'
               AND claim.holder_session_id = ?2
               AND claim.state = 'active' AND claim.expires_at_ms > ?3
             ORDER BY candidate.priority, candidate.work_id
             LIMIT 1",
            params![
                parent_id.0.to_string(),
                holder.0.as_str(),
                now.timestamp_millis()
            ],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .map(|work_id| parse_work_id(&work_id))
        .transpose()
}

/// Open direct children of one parent in the `ls --ready` order, each with
/// its projected availability word. Advisory like every projection: a claim
/// path rechecks the canonical basis of the child it selects.
pub(in crate::storage::work) fn open_children_by_ready_order_on(
    connection: &Connection,
    parent_id: WorkId,
    now: DateTime<Utc>,
) -> Result<Vec<(WorkId, String)>, StoreError> {
    let availability = projected_work_availability_sql();
    let sql = format!(
        "WITH classified AS (
             SELECT candidate.work_id, candidate.priority,
                    ({availability}) AS availability
             FROM work_items candidate
             WHERE candidate.parent_id = ?1 AND candidate.lifecycle = 'open'
         )
         SELECT work_id, availability FROM classified ORDER BY priority, work_id"
    );
    let mut statement = connection.prepare(&sql)?;
    let rows = statement
        .query_map(
            params![parent_id.0.to_string(), now.timestamp_millis()],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )?
        .map(|row| {
            let (work_id, availability) = row?;
            Ok((parse_work_id(&work_id)?, availability))
        })
        .collect::<Result<Vec<_>, StoreError>>()?;
    Ok(rows)
}

impl SqliteStore {
    /// Returns ready work ordered by priority, unblocking value, age, and stable id.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when readiness projections cannot be read or verified.
    pub fn ready_work(
        &self,
        project_id: &crate::domain::ProjectId,
        now: DateTime<Utc>,
        limit: u32,
    ) -> Result<Vec<ReadyWork>, StoreError> {
        let availability = projected_work_availability_sql();
        let sql = format!(
            "WITH classified AS (
                 SELECT candidate.work_id, candidate.priority,
                        candidate.created_at_ms,
                        ({availability}) AS availability
                 FROM work_items candidate
                 WHERE candidate.project_id = ?1
                   AND candidate.lifecycle = 'open'
             )
             SELECT work_id FROM classified
             WHERE availability = 'ready'
             ORDER BY priority,
                      (SELECT COUNT(*)
                       FROM work_prerequisites dependency
                       JOIN work_items dependant
                         ON dependant.work_id = dependency.work_id
                       WHERE dependency.prerequisite_id = classified.work_id
                         AND dependant.lifecycle = 'open') DESC,
                      created_at_ms, work_id
             LIMIT ?3"
        );
        self.work_read_snapshot(|store| {
            let mut statement = store.connection.prepare(&sql)?;
            let ids = statement
                .query_map(
                    params![
                        project_id.0.as_str(),
                        now.timestamp_millis(),
                        i64::from(limit.clamp(1, 1_000))
                    ],
                    |row| row.get::<_, String>(0),
                )?
                .map(|row| parse_work_id(&row?))
                .collect::<Result<Vec<_>, _>>()?;
            let mut ready = page::load(&store.connection, &ids, now, None)?;
            ready.retain(|view| view.availability == WorkAvailability::Ready);
            Ok(ready)
        })
    }

    /// Queries every lifecycle/availability class without mutating focus.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when canonical work projections cannot be read.
    pub fn query_work_catalog(
        &self,
        project_id: &crate::domain::ProjectId,
        now: DateTime<Utc>,
        query: &WorkCatalogQuery,
    ) -> Result<WorkCatalogPage, StoreError> {
        search_budget::run(&self.connection, query.search.as_deref(), || {
            self.work_read_snapshot(|store| {
                let matches = store.catalog_note_matches(project_id, now, query)?;
                let ids = note_search::matching_ids(&matches)?;
                work_catalog_page_on(
                    &store.connection,
                    project_id,
                    now,
                    query,
                    ids.as_deref(),
                    None,
                )
            })
        })
    }

    // Test adapter keeps existing count/snapshot assertions on the same reader.
    #[cfg(test)]
    pub(crate) fn query_work_catalog_listing(
        &self,
        project_id: &crate::domain::ProjectId,
        now: DateTime<Utc>,
        query: &WorkCatalogQuery,
    ) -> Result<(WorkCatalogPage, usize, Vec<WorkClaim>), StoreError> {
        self.query_work_catalog_continuation(project_id, now, query, None)
            .map(|(page, total, _, claims, _, _)| (page, total, claims))
    }
}

/// A run-free item whose stored form a search can't read counts as restored,
/// as any run-free item in practice is, so a search that wouldn't select it
/// doesn't read it.
fn projected_work_availability_sql() -> String {
    PROJECTED_WORK_AVAILABILITY_SQL
        .replace("UNIT_BYTES", &search_budget::unit_bytes_limit().to_string())
}

fn push_catalog_parameter(parameters: &mut Vec<Value>, value: Value) -> String {
    parameters.push(value);
    format!("?{}", parameters.len())
}

fn catalog_literal_fts_query(value: &str) -> String {
    format!("\"{}\"", value.replace('"', "\"\""))
}

fn catalog_uses_fts(value: &str) -> bool {
    value.chars().count() >= 3 && !value.contains('\0')
}

pub(super) fn ready_listing_order(query: &WorkCatalogQuery) -> bool {
    query.ready_priority_order
}

pub(super) fn current_work_priority(
    connection: &Connection,
    work_id: WorkId,
) -> Result<Option<i32>, StoreError> {
    let Some(priority) = connection
        .query_row(
            "SELECT priority FROM work_items WHERE work_id = ?1",
            params![work_id.0.to_string()],
            |row| row.get::<_, i64>(0),
        )
        .optional()?
    else {
        return Ok(None);
    };
    i32::try_from(priority).map(Some).map_err(|_| {
        StoreError::InvalidWorkProjection("work priority is outside the supported range".into())
    })
}

pub(super) fn ready_seek_key(
    query: &WorkCatalogQuery,
) -> Result<Option<(i32, WorkId)>, StoreError> {
    if !ready_listing_order(query) {
        return Ok(None);
    }
    let Some(after) = query.after else {
        return Ok(None);
    };
    let priority = query
        .after_priority
        .ok_or_else(|| StoreError::WorkCatalogCursorInvalid {
            reason: "ready listing continuation requires after_priority".into(),
        })?;
    Ok(Some((priority, after)))
}

#[derive(Clone, Copy)]
enum LabelDrive<'a> {
    Probe,
    LabelIndex { max_work_id: Option<&'a str> },
    ProjectScoped,
}

fn validate_catalog_query(query: &WorkCatalogQuery) -> Result<Option<(i32, WorkId)>, StoreError> {
    if let Some(session) = &query.held_by {
        crate::storage::admit_session_id(session)?;
    }
    if query.child_requirement.is_some() && query.parent_id.is_none() {
        return Err(StoreError::InvalidWork(
            CHILD_REQUIREMENT_NEEDS_PARENT_REFUSAL.cli.into(),
        ));
    }
    ready_seek_key(query)
}

fn store_has_other_projects(
    connection: &Connection,
    project_id: &crate::domain::ProjectId,
) -> Result<bool, StoreError> {
    connection
        .query_row(
            "SELECT EXISTS (
                 SELECT 1 FROM work_items INDEXED BY work_items_catalog_after
                 WHERE project_id < ?1 LIMIT 1
             ) OR EXISTS (
                 SELECT 1 FROM work_items INDEXED BY work_items_catalog_after
                 WHERE project_id > ?1 LIMIT 1
             )",
            params![project_id.0.as_str()],
            |row| row.get(0),
        )
        .map_err(StoreError::from)
}

fn execute_catalog_page_sql(
    connection: &Connection,
    project_id: &crate::domain::ProjectId,
    now: DateTime<Utc>,
    query: &WorkCatalogQuery,
    note_matches: Option<&str>,
    label_drive: LabelDrive<'_>,
) -> Result<Vec<WorkId>, StoreError> {
    let (sql, parameters) = work_catalog_sql_with(
        connection,
        project_id,
        now,
        query,
        true,
        note_matches,
        false,
        label_drive,
    )?;
    #[cfg(test)]
    crate::storage::work::WORK_CATALOG_CLASSIFIED_QUERIES.with(|count| count.set(count.get() + 1));
    let mut statement = connection.prepare(&sql)?;
    statement
        .query_map(rusqlite::params_from_iter(parameters.iter()), |row| {
            search_budget::record_row(connection, row)?;
            row.get::<_, String>(0)
        })?
        .map(|row| parse_work_id(&row?))
        .collect::<Result<Vec<_>, StoreError>>()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CatalogCandidateAccess {
    KeyedText,
    Parent,
    StandaloneAssignee,
    NonTerminalLifecycles,
    LabelOrProject,
}

fn catalog_candidate_access(
    query: &WorkCatalogQuery,
    correlated_note_match: bool,
) -> (CatalogCandidateAccess, Option<String>) {
    let indexed_text_search = query
        .search
        .as_deref()
        .map(normalize_work_catalog_key)
        .is_some_and(|text| catalog_uses_fts(&text));
    let assigned_to = query
        .assigned_to
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let standalone_assignee = assigned_to.is_some() && query.held_by.is_none();
    let non_terminal_lifecycles = !query.lifecycles.is_empty()
        && query
            .lifecycles
            .iter()
            .all(|lifecycle| matches!(lifecycle, WorkLifecycle::Proposed | WorkLifecycle::Open));
    let label_key = query
        .label
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(normalize_work_catalog_key);
    let access = if indexed_text_search || correlated_note_match {
        CatalogCandidateAccess::KeyedText
    } else if query.parent_id.is_some() {
        CatalogCandidateAccess::Parent
    } else if standalone_assignee {
        CatalogCandidateAccess::StandaloneAssignee
    } else if non_terminal_lifecycles {
        CatalogCandidateAccess::NonTerminalLifecycles
    } else {
        CatalogCandidateAccess::LabelOrProject
    };
    (access, label_key)
}

fn select_catalog_page_ids(
    connection: &Connection,
    project_id: &crate::domain::ProjectId,
    now: DateTime<Utc>,
    query: &WorkCatalogQuery,
    note_matches: Option<&str>,
) -> Result<Vec<WorkId>, StoreError> {
    validate_catalog_query(query)?;
    let (access, label_key) = catalog_candidate_access(query, false);
    if let (true, Some(label_key)) = (
        access == CatalogCandidateAccess::LabelOrProject && !ready_listing_order(query),
        label_key.as_deref(),
    ) {
        if !store_has_other_projects(connection, project_id)? {
            return execute_catalog_page_sql(
                connection,
                project_id,
                now,
                query,
                note_matches,
                LabelDrive::LabelIndex { max_work_id: None },
            );
        }
        let limit = query.limit.clamp(1, 1_000) as usize;
        let window_size = limit.saturating_add(1).saturating_mul(4).max(64);
        let window_limit = i64::try_from(window_size.saturating_add(1)).unwrap_or(i64::MAX);
        let after = query.after.map(|id| id.0.to_string());
        let window: Vec<String> = if let Some(after) = after.as_deref() {
            let mut statement = connection.prepare(
                "SELECT work_id FROM work_item_labels INDEXED BY work_item_labels_lookup
                 WHERE label_key = ?1 AND work_id > ?2
                 ORDER BY work_id LIMIT ?3",
            )?;
            let rows = statement
                .query_map(params![label_key, after, window_limit], |row| row.get(0))?
                .collect::<Result<Vec<String>, _>>();
            rows?
        } else {
            let mut statement = connection.prepare(
                "SELECT work_id FROM work_item_labels INDEXED BY work_item_labels_lookup
                 WHERE label_key = ?1
                 ORDER BY work_id LIMIT ?2",
            )?;
            let rows = statement
                .query_map(params![label_key, window_limit], |row| row.get(0))?
                .collect::<Result<Vec<String>, _>>();
            rows?
        };
        if window.is_empty() {
            return Ok(Vec::new());
        }
        let exhausted = window.len() <= window_size;
        let max_work_id = (!exhausted).then(|| window[window_size - 1].as_str());
        let ids = execute_catalog_page_sql(
            connection,
            project_id,
            now,
            query,
            note_matches,
            LabelDrive::LabelIndex { max_work_id },
        )?;
        if exhausted || ids.len() > limit {
            return Ok(ids);
        }
        return execute_catalog_page_sql(
            connection,
            project_id,
            now,
            query,
            note_matches,
            LabelDrive::ProjectScoped,
        );
    }
    execute_catalog_page_sql(
        connection,
        project_id,
        now,
        query,
        note_matches,
        LabelDrive::Probe,
    )
}

fn work_catalog_page_on(
    connection: &Connection,
    project_id: &crate::domain::ProjectId,
    now: DateTime<Utc>,
    query: &WorkCatalogQuery,
    note_matches: Option<&str>,
    holders: Option<&mut Vec<WorkClaim>>,
) -> Result<WorkCatalogPage, StoreError> {
    let ids = select_catalog_page_ids(connection, project_id, now, query, note_matches)?;
    let limit = query.limit.clamp(1, 1_000) as usize;
    let next_after = (ids.len() > limit).then(|| ids[limit - 1]);
    let items = page::load(connection, &ids[..limit.min(ids.len())], now, holders)?;
    Ok(WorkCatalogPage { items, next_after })
}

/// Chooses between `work_item_labels_lookup(label_key, work_id)` and
/// `work_items_catalog_after(project_id, work_id)` when no narrower project
/// index applies. `work_item_labels_lookup` spans every project in the store:
/// when no other project has items, every label entry belongs to `project_id`;
/// in a shared store, stepping both covering indexes in lockstep picks the
/// narrower range in `O(min(|label|, |project|))` steps.
fn label_index_narrower_than_project(
    connection: &Connection,
    project_id: &crate::domain::ProjectId,
    label_key: &str,
) -> Result<bool, StoreError> {
    if !store_has_other_projects(connection, project_id)? {
        return Ok(true);
    }
    let mut label_statement = connection.prepare(
        "SELECT 1 FROM work_item_labels INDEXED BY work_item_labels_lookup
         WHERE label_key = ?1",
    )?;
    let mut project_statement = connection.prepare(
        "SELECT 1 FROM work_items INDEXED BY work_items_catalog_after
         WHERE project_id = ?1",
    )?;
    let mut label_rows = label_statement.query(params![label_key])?;
    let mut project_rows = project_statement.query(params![project_id.0.as_str()])?;
    loop {
        if project_rows.next()?.is_none() {
            return Ok(false);
        }
        if label_rows.next()?.is_none() {
            return Ok(true);
        }
    }
}

fn work_catalog_sql(
    connection: &Connection,
    project_id: &crate::domain::ProjectId,
    now: DateTime<Utc>,
    query: &WorkCatalogQuery,
    page: bool,
    note_matches: Option<&str>,
) -> Result<(String, Vec<Value>), StoreError> {
    work_catalog_sql_with(
        connection,
        project_id,
        now,
        query,
        page,
        note_matches,
        false,
        LabelDrive::Probe,
    )
}

/// Builds the eligibility `WITH classified AS (...) SELECT COUNT(*) FROM classified`
/// SQL for note search. When `correlated_note_match` is true, the query correlates
/// `candidate.work_id = distinct_hit_work_ids.work_id` and is valid only when
/// embedded inside `note_search`'s `EXISTS (...)` subquery over the deduplicated
/// `distinct_hit_work_ids` CTE.
pub(super) fn work_catalog_sql_for_notes(
    connection: &Connection,
    project_id: &crate::domain::ProjectId,
    now: DateTime<Utc>,
    query: &WorkCatalogQuery,
    correlated_note_match: bool,
) -> Result<(String, Vec<Value>), StoreError> {
    work_catalog_sql_with(
        connection,
        project_id,
        now,
        query,
        false,
        None,
        correlated_note_match,
        LabelDrive::Probe,
    )
}

#[allow(
    clippy::too_many_arguments,
    reason = "internal SQL builder threads snapshot connection and caller plan bounds"
)]
fn work_catalog_sql_with(
    connection: &Connection,
    project_id: &crate::domain::ProjectId,
    now: DateTime<Utc>,
    query: &WorkCatalogQuery,
    page: bool,
    note_matches: Option<&str>,
    correlated_note_match: bool,
    label_drive: LabelDrive<'_>,
) -> Result<(String, Vec<Value>), StoreError> {
    let ready_seek = validate_catalog_query(query)?;
    // Indexed text searches (including FTS-led note eligibility correlated on
    // distinct_hit_work_ids.work_id) already supply keyed candidates. Otherwise prefer
    // the narrowest existing index before ordering: parent-scoped queries use
    // work_items_parent, standalone exact-assignee queries use
    // work_items_assigned, and non-terminal lifecycle queries use
    // work_items_ready so open listings do not walk completed project history.
    let (access, label_key) = catalog_candidate_access(query, correlated_note_match);
    let assigned_to = query
        .assigned_to
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let (drive_from_label, label_max_work_id) = if let (true, Some(label_key)) = (
        access == CatalogCandidateAccess::LabelOrProject,
        label_key.as_deref(),
    ) {
        match label_drive {
            LabelDrive::Probe => (
                label_index_narrower_than_project(connection, project_id, label_key)?,
                None,
            ),
            LabelDrive::LabelIndex { max_work_id } => (true, max_work_id),
            LabelDrive::ProjectScoped => (false, None),
        }
    } else {
        (false, None)
    };
    let mut parameters = vec![
        Value::Text(project_id.0.clone()),
        Value::Integer(now.timestamp_millis()),
    ];
    let mut candidate_filters = vec!["candidate.project_id = ?1".to_owned()];
    if correlated_note_match {
        candidate_filters.push("candidate.work_id = distinct_hit_work_ids.work_id".into());
    }
    if let Some(parent) = query.parent_id {
        let parameter = push_catalog_parameter(&mut parameters, Value::Text(parent.0.to_string()));
        candidate_filters.push(format!("candidate.parent_id = {parameter}"));
    }
    if let Some(requirement) = query.child_requirement {
        let parameter =
            push_catalog_parameter(&mut parameters, Value::Text(encode_state(requirement)?));
        candidate_filters.push(format!("candidate.child_requirement = {parameter}"));
    }
    if !query.lifecycles.is_empty() {
        let placeholders = query
            .lifecycles
            .iter()
            .map(|lifecycle| {
                Ok(push_catalog_parameter(
                    &mut parameters,
                    Value::Text(encode_state(*lifecycle)?),
                ))
            })
            .collect::<Result<Vec<_>, StoreError>>()?;
        candidate_filters.push(format!(
            "candidate.lifecycle IN ({})",
            placeholders.join(", ")
        ));
    }
    let mut ownership_filters = Vec::new();
    if let Some(assigned_to) = assigned_to {
        let parameter = push_catalog_parameter(
            &mut parameters,
            Value::Text(normalize_work_catalog_key(assigned_to)),
        );
        // A key search can't read is skipped, not compared. Beside a holder
        // test the equality is checked on every candidate; alone (outside
        // parent or indexed text searches) it is sought through
        // work_items_assigned, and the length test comes first should the
        // planner scan instead.
        let unit_bytes = search_budget::unit_bytes_limit();
        ownership_filters.push(if query.held_by.is_some() {
            format!(
                "CASE WHEN octet_length(candidate.assigned_to_key) <= {unit_bytes}
                      THEN candidate.assigned_to_key = {parameter} ELSE 0 END"
            )
        } else {
            format!(
                "(octet_length(candidate.assigned_to_key) <= {unit_bytes}
                  AND candidate.assigned_to_key = {parameter})"
            )
        });
    }
    if let Some(session) = &query.held_by {
        let parameter = push_catalog_parameter(&mut parameters, Value::Text(session.0.clone()));
        ownership_filters.push(format!(
            "EXISTS (SELECT 1 FROM work_claims claim
                     WHERE claim.run_id = candidate.active_run_id
                       AND claim.holder_session_id = {parameter}
                       AND claim.state = 'active' AND claim.expires_at_ms > ?2)"
        ));
    }
    if !ownership_filters.is_empty() {
        candidate_filters.push(format!("({})", ownership_filters.join(" OR ")));
    }
    if let Some(label_key) = label_key {
        let parameter = push_catalog_parameter(&mut parameters, Value::Text(label_key));
        if drive_from_label {
            // With no narrower lifecycle, parent, assignee, or indexed text
            // candidate set, drive from work_item_labels_lookup in work-id
            // order so work-id pages can stop at LIMIT and unlabelled history
            // is never scanned.
            candidate_filters.push(format!("label.label_key = {parameter}"));
            if let Some(max_work_id) = label_max_work_id {
                let bound =
                    push_catalog_parameter(&mut parameters, Value::Text(max_work_id.to_owned()));
                candidate_filters.push(format!("label.work_id <= {bound}"));
            }
            candidate_filters.push("candidate.work_id = label.work_id".into());
        } else {
            // Probe membership only for the selected candidates;
            // materializing a label's history would re-read closed or
            // unrelated members.
            candidate_filters.push(format!(
                "EXISTS (
                 SELECT 1 FROM work_item_labels label
                 WHERE label.work_id = candidate.work_id
                   AND label.label_key = {parameter}
                 )"
            ));
        }
    }
    if let Some(search) = query
        .search
        .as_deref()
        .map(normalize_work_catalog_key)
        .filter(|value| !value.is_empty())
    {
        let use_fts = catalog_uses_fts(&search);
        // A key over the limit fails a search that reads it, whichever item it
        // belongs to, so these scans skip it.
        let unit_bytes = search_budget::unit_bytes_limit();
        let text = push_catalog_parameter(
            &mut parameters,
            Value::Text(if use_fts {
                catalog_literal_fts_query(&search)
            } else {
                search.clone()
            }),
        );
        // One IN over the union keeps an indexed search a seek; an OR beside
        // it would scan every candidate in the project.
        let mut listed = Vec::new();
        // Reading any column of the FTS table loads its whole row, long text
        // included, so the id is read from FTS5's content table by rowid.
        if use_fts {
            listed.push(format!(
                "SELECT content.c0 FROM work_catalog_fts_content content
                 WHERE content.id IN (
                     SELECT rowid FROM work_catalog_fts WHERE work_catalog_fts MATCH {text}
                 )"
            ));
        }
        // Stored ids are hyphenated, so a complete id in any accepted spelling
        // is compared in that form, beside its literal text matches.
        if let Ok(work_id) = uuid::Uuid::parse_str(&search) {
            let parameter =
                push_catalog_parameter(&mut parameters, Value::Text(work_id.to_string()));
            listed.push(format!("SELECT {parameter}"));
        }
        let parameter = push_catalog_parameter(&mut parameters, Value::Text(search));
        if use_fts {
            // Indexed text searches still collect their assignment candidates.
            // The range skips unassigned items.
            listed.push(format!(
                "SELECT assignee.work_id FROM work_items assignee
                 WHERE assignee.project_id = ?1
                   AND assignee.assigned_to_key > ''
                   AND CASE WHEN octet_length(assignee.assigned_to_key) <= {unit_bytes}
                            THEN instr(assignee.assigned_to_key, {parameter}) ELSE 0 END > 0"
            ));
        }
        if let Some(ids) = note_matches {
            let parameter = push_catalog_parameter(&mut parameters, Value::Text(ids.into()));
            listed.push(format!("SELECT value FROM json_each({parameter})"));
        }
        let listed = if listed.is_empty() {
            "0".to_owned()
        } else {
            format!("candidate.work_id IN ({})", listed.join(" UNION ALL "))
        };
        candidate_filters.push(if use_fts {
            listed
        } else {
            format!(
                "(CASE WHEN octet_length(candidate.search_text_key) <= {unit_bytes}
                       THEN instr(candidate.search_text_key, {text}) ELSE 0 END > 0
                  OR CASE WHEN octet_length(candidate.assigned_to_key) <= {unit_bytes}
                          THEN instr(candidate.assigned_to_key, {parameter}) ELSE 0 END > 0
                  OR {listed})"
            )
        });
    }

    let mut classified_filters = Vec::new();
    if !query.availabilities.is_empty() {
        let placeholders = query
            .availabilities
            .iter()
            .map(|availability| {
                Ok(push_catalog_parameter(
                    &mut parameters,
                    Value::Text(encode_state(*availability)?),
                ))
            })
            .collect::<Result<Vec<_>, StoreError>>()?;
        classified_filters.push(format!("availability IN ({})", placeholders.join(", ")));
    }
    if query.blocked_only {
        candidate_filters
            .push("candidate.lifecycle NOT IN ('completed', 'cancelled', 'superseded')".into());
        classified_filters.push("(has_blocker OR availability = 'blocked')".into());
    }
    if page && let Some(after) = query.after {
        let after_id = push_catalog_parameter(&mut parameters, Value::Text(after.0.to_string()));
        if let Some((priority, _)) = ready_seek {
            let after_priority =
                push_catalog_parameter(&mut parameters, Value::Integer(i64::from(priority)));
            candidate_filters.push(format!(
                "(candidate.priority > {after_priority} OR (candidate.priority = {after_priority} AND candidate.work_id > {after_id}))"
            ));
        } else if drive_from_label {
            candidate_filters.push(format!("label.work_id > {after_id}"));
        } else {
            candidate_filters.push(format!("candidate.work_id > {after_id}"));
        }
    }
    let classified_where = if classified_filters.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", classified_filters.join(" AND "))
    };
    let order = if ready_listing_order(query) {
        "priority, work_id"
    } else {
        "work_id"
    };
    let selection = if page {
        let limit = i64::from(query.limit.clamp(1, 1_000)).saturating_add(1);
        let parameter = push_catalog_parameter(&mut parameters, Value::Integer(limit));
        format!("work_id FROM classified {classified_where} ORDER BY {order} LIMIT {parameter}")
    } else {
        format!("COUNT(*) FROM classified {classified_where}")
    };
    let availability = projected_work_availability_sql();
    let candidate_work_id = if drive_from_label {
        "label.work_id AS work_id"
    } else {
        "candidate.work_id"
    };
    let candidates = match access {
        CatalogCandidateAccess::Parent => "work_items candidate INDEXED BY work_items_parent",
        CatalogCandidateAccess::StandaloneAssignee => {
            "work_items candidate INDEXED BY work_items_assigned"
        }
        CatalogCandidateAccess::NonTerminalLifecycles => {
            "work_items candidate INDEXED BY work_items_ready"
        }
        CatalogCandidateAccess::LabelOrProject if drive_from_label => {
            "work_item_labels label INDEXED BY work_item_labels_lookup CROSS JOIN work_items candidate"
        }
        CatalogCandidateAccess::KeyedText | CatalogCandidateAccess::LabelOrProject => {
            "work_items candidate"
        }
    };
    let sql = format!(
        "WITH classified AS (
             SELECT {candidate_work_id},
                    candidate.priority,
                    ({availability}) AS availability,
                    ({PROJECTED_WORK_HAS_BLOCKER_SQL}) AS has_blocker
             FROM {candidates}
             WHERE {}
         )
         SELECT {selection}",
        candidate_filters.join(" AND ")
    );
    Ok((sql, parameters))
}
