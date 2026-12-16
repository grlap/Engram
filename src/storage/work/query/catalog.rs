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
pub(crate) use listing::{ListingExpectation, WorkCatalogContinuation};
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
                let lookahead = query
                    .after
                    .map(|_| (query.limit.clamp(1, 1_000) as usize).saturating_add(1));
                let matches = store.catalog_note_matches(project_id, now, query, lookahead)?;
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
            .map(|result| (result.page, result.first_page_total, result.claims))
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
enum PageDrive<'a> {
    Probe,
    LabelIndex {
        max_work_id: Option<&'a str>,
    },
    ProjectScoped,
    CatalogAfterWindow {
        min_work_id: Option<&'a str>,
        max_work_id: Option<&'a str>,
        exact_priority: Option<i32>,
        remaining_limit: usize,
    },
    ReadyExactPriority {
        min_work_id: Option<&'a str>,
        exact_priority: i32,
        remaining_limit: usize,
    },
    NonTerminalFallbackAfter {
        min_work_id: &'a str,
        remaining_limit: usize,
    },
    ParentFallbackAfter {
        min_work_id: Option<&'a str>,
        exact_priority: Option<i32>,
        remaining_limit: usize,
    },
}

enum WindowBound {
    Exhausted,
    Bounded(String),
}

#[derive(Clone, Copy)]
enum CapFallback {
    Ready,
    Parent,
    CatalogAfter,
}

enum WindowScanOutcome {
    Complete,
    Capped {
        cursor: String,
        fallback: CapFallback,
    },
}

#[derive(Clone, Copy)]
enum BandProbe<'a> {
    NonTerminal {
        lifecycles: &'a [WorkLifecycle],
        exact_priority: Option<i32>,
    },
    Parent {
        parent_id: WorkId,
        lifecycles: &'a [WorkLifecycle],
    },
    ParentReady {
        parent_id: WorkId,
        lifecycles: &'a [WorkLifecycle],
        exact_priority: i32,
    },
}

pub(super) fn effective_non_terminal_lifecycles(
    query: &WorkCatalogQuery,
) -> Option<Vec<WorkLifecycle>> {
    if !query.lifecycles.is_empty() {
        return query
            .lifecycles
            .iter()
            .all(|lifecycle| matches!(lifecycle, WorkLifecycle::Proposed | WorkLifecycle::Open))
            .then(|| query.lifecycles.clone());
    }
    if !query.availabilities.is_empty() && !query.availabilities.contains(&WorkAvailability::Closed)
    {
        return Some(vec![WorkLifecycle::Open]);
    }
    None
}

fn catalog_after_window_bound(
    connection: &Connection,
    project_id: &crate::domain::ProjectId,
    min_work_id: Option<&str>,
    window_size: usize,
) -> Result<WindowBound, StoreError> {
    let offset = i64::try_from(window_size.saturating_sub(1)).unwrap_or(i64::MAX);
    let rows: Vec<String> = if let Some(min_work_id) = min_work_id {
        let mut statement = connection.prepare(
            "SELECT work_id FROM work_items INDEXED BY work_items_catalog_after
             WHERE project_id = ?1 AND work_id > ?2
             ORDER BY work_id LIMIT 2 OFFSET ?3",
        )?;
        statement
            .query_map(params![project_id.0.as_str(), min_work_id, offset], |row| {
                row.get(0)
            })?
            .collect::<Result<Vec<String>, _>>()?
    } else {
        let mut statement = connection.prepare(
            "SELECT work_id FROM work_items INDEXED BY work_items_catalog_after
             WHERE project_id = ?1
             ORDER BY work_id LIMIT 2 OFFSET ?2",
        )?;
        statement
            .query_map(params![project_id.0.as_str(), offset], |row| row.get(0))?
            .collect::<Result<Vec<String>, _>>()?
    };
    let mut iter = rows.into_iter();
    match (iter.next(), iter.next()) {
        (Some(first), Some(_)) => Ok(WindowBound::Bounded(first)),
        _ => Ok(WindowBound::Exhausted),
    }
}

fn non_terminal_band_exceeds_rows(
    connection: &Connection,
    project_id: &crate::domain::ProjectId,
    lifecycles: &[WorkLifecycle],
    exact_priority: Option<i32>,
    threshold: usize,
) -> Result<bool, StoreError> {
    let offset = i64::try_from(threshold).unwrap_or(i64::MAX);
    for lifecycle in lifecycles {
        let encoded = encode_state(*lifecycle)?;
        let exceeds = if let Some(priority) = exact_priority {
            connection
                .query_row(
                    "SELECT 1 FROM work_items INDEXED BY work_items_ready
                     WHERE project_id = ?1 AND lifecycle = ?2 AND priority = ?3
                     LIMIT 1 OFFSET ?4",
                    params![project_id.0.as_str(), encoded, priority, offset],
                    |_| Ok(true),
                )
                .optional()?
                .unwrap_or(false)
        } else {
            connection
                .query_row(
                    "SELECT 1 FROM work_items INDEXED BY work_items_ready
                     WHERE project_id = ?1 AND lifecycle = ?2
                     LIMIT 1 OFFSET ?3",
                    params![project_id.0.as_str(), encoded, offset],
                    |_| Ok(true),
                )
                .optional()?
                .unwrap_or(false)
        };
        if exceeds {
            return Ok(true);
        }
    }
    Ok(false)
}

fn parent_band_exceeds_rows(
    connection: &Connection,
    parent_id: WorkId,
    lifecycles: &[WorkLifecycle],
    threshold: usize,
) -> Result<bool, StoreError> {
    let offset = i64::try_from(threshold).unwrap_or(i64::MAX);
    let parent_text = parent_id.0.to_string();
    if lifecycles.is_empty() {
        return Ok(connection
            .query_row(
                "SELECT 1 FROM work_items INDEXED BY work_items_parent
                 WHERE parent_id = ?1
                 LIMIT 1 OFFSET ?2",
                params![parent_text.as_str(), offset],
                |_| Ok(true),
            )
            .optional()?
            .unwrap_or(false));
    }
    for lifecycle in lifecycles {
        let encoded = encode_state(*lifecycle)?;
        let exceeds = connection
            .query_row(
                "SELECT 1 FROM work_items INDEXED BY work_items_parent
                 WHERE parent_id = ?1 AND lifecycle = ?2
                 LIMIT 1 OFFSET ?3",
                params![parent_text.as_str(), encoded, offset],
                |_| Ok(true),
            )
            .optional()?
            .unwrap_or(false);
        if exceeds {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Returns `Some(fallback)` when the candidate band is small enough to switch
/// directly to its narrow fallback index, or `None` to keep stepping bounded
/// `work_items_catalog_after` windows.
fn band_probe_fallback(
    connection: &Connection,
    project_id: &crate::domain::ProjectId,
    probe: BandProbe<'_>,
    threshold: usize,
) -> Result<Option<CapFallback>, StoreError> {
    match probe {
        BandProbe::NonTerminal {
            lifecycles,
            exact_priority,
        } => {
            if non_terminal_band_exceeds_rows(
                connection,
                project_id,
                lifecycles,
                exact_priority,
                threshold,
            )? {
                Ok(None)
            } else {
                Ok(Some(CapFallback::Ready))
            }
        }
        BandProbe::Parent {
            parent_id,
            lifecycles,
        } => {
            if parent_band_exceeds_rows(connection, parent_id, lifecycles, threshold)? {
                Ok(None)
            } else {
                Ok(Some(CapFallback::Parent))
            }
        }
        BandProbe::ParentReady {
            parent_id,
            lifecycles,
            exact_priority,
        } => {
            if !non_terminal_band_exceeds_rows(
                connection,
                project_id,
                lifecycles,
                Some(exact_priority),
                threshold,
            )? {
                return Ok(Some(CapFallback::Ready));
            }
            if !parent_band_exceeds_rows(connection, parent_id, lifecycles, threshold)? {
                return Ok(Some(CapFallback::Parent));
            }
            Ok(None)
        }
    }
}

fn ready_index_probe_sql(
    project_id: &crate::domain::ProjectId,
    lifecycles: &[WorkLifecycle],
    exact_priority: Option<i32>,
) -> Result<(String, Vec<Value>), StoreError> {
    let mut params = vec![Value::Text(project_id.0.clone())];
    let mut filters = vec!["project_id = ?1".to_owned()];
    if let Some(priority) = exact_priority {
        params.push(Value::Integer(i64::from(priority)));
        filters.push(format!("priority = ?{}", params.len()));
    }
    let mut placeholders = Vec::with_capacity(lifecycles.len());
    for lifecycle in lifecycles {
        params.push(Value::Text(encode_state(*lifecycle)?));
        placeholders.push(format!("?{}", params.len()));
    }
    filters.push(format!("lifecycle IN ({})", placeholders.join(", ")));
    let sql = format!(
        "SELECT 1 FROM work_items INDEXED BY work_items_ready WHERE {}",
        filters.join(" AND ")
    );
    Ok((sql, params))
}

fn parent_index_probe_sql(
    parent_id: WorkId,
    lifecycles: &[WorkLifecycle],
) -> Result<(String, Vec<Value>), StoreError> {
    let mut params = vec![Value::Text(parent_id.0.to_string())];
    let sql = if lifecycles.is_empty() {
        "SELECT 1 FROM work_items INDEXED BY work_items_parent WHERE parent_id = ?1".to_owned()
    } else {
        let mut placeholders = Vec::with_capacity(lifecycles.len());
        for lifecycle in lifecycles {
            params.push(Value::Text(encode_state(*lifecycle)?));
            placeholders.push(format!("?{}", params.len()));
        }
        format!(
            "SELECT 1 FROM work_items INDEXED BY work_items_parent
             WHERE parent_id = ?1 AND lifecycle IN ({})",
            placeholders.join(", ")
        )
    };
    Ok((sql, params))
}

/// Steps the candidate fallback index(es) and the remaining
/// `work_items_catalog_after` suffix in lockstep to pick the narrowest existing
/// index at the window cap in `O(min(|band|, |post_anchor_suffix|))` (or
/// `O(min(|ready_band|, |parent_children|, |post_anchor_suffix|))`).
fn narrowest_cap_fallback(
    connection: &Connection,
    project_id: &crate::domain::ProjectId,
    probe: BandProbe<'_>,
    min_work_id: &str,
) -> Result<CapFallback, StoreError> {
    let mut after_statement = connection.prepare(
        "SELECT 1 FROM work_items INDEXED BY work_items_catalog_after
         WHERE project_id = ?1 AND work_id > ?2",
    )?;
    let mut after_rows = after_statement.query(params![project_id.0.as_str(), min_work_id])?;
    match probe {
        BandProbe::NonTerminal {
            lifecycles,
            exact_priority,
        } => {
            let (ready_sql, ready_params) =
                ready_index_probe_sql(project_id, lifecycles, exact_priority)?;
            let mut ready_statement = connection.prepare(&ready_sql)?;
            let mut ready_rows =
                ready_statement.query(rusqlite::params_from_iter(ready_params.iter()))?;
            loop {
                if after_rows.next()?.is_none() {
                    return Ok(CapFallback::CatalogAfter);
                }
                if ready_rows.next()?.is_none() {
                    return Ok(CapFallback::Ready);
                }
            }
        }
        BandProbe::Parent {
            parent_id,
            lifecycles,
        } => {
            let (parent_sql, parent_params) = parent_index_probe_sql(parent_id, lifecycles)?;
            let mut parent_statement = connection.prepare(&parent_sql)?;
            let mut parent_rows =
                parent_statement.query(rusqlite::params_from_iter(parent_params.iter()))?;
            loop {
                if after_rows.next()?.is_none() {
                    return Ok(CapFallback::CatalogAfter);
                }
                if parent_rows.next()?.is_none() {
                    return Ok(CapFallback::Parent);
                }
            }
        }
        BandProbe::ParentReady {
            parent_id,
            lifecycles,
            exact_priority,
        } => {
            let (ready_sql, ready_params) =
                ready_index_probe_sql(project_id, lifecycles, Some(exact_priority))?;
            let (parent_sql, parent_params) = parent_index_probe_sql(parent_id, lifecycles)?;
            let mut ready_statement = connection.prepare(&ready_sql)?;
            let mut parent_statement = connection.prepare(&parent_sql)?;
            let mut ready_rows =
                ready_statement.query(rusqlite::params_from_iter(ready_params.iter()))?;
            let mut parent_rows =
                parent_statement.query(rusqlite::params_from_iter(parent_params.iter()))?;
            loop {
                if after_rows.next()?.is_none() {
                    return Ok(CapFallback::CatalogAfter);
                }
                if ready_rows.next()?.is_none() {
                    return Ok(CapFallback::Ready);
                }
                if parent_rows.next()?.is_none() {
                    return Ok(CapFallback::Parent);
                }
            }
        }
    }
}

fn next_non_terminal_priority(
    connection: &Connection,
    project_id: &crate::domain::ProjectId,
    lifecycles: &[WorkLifecycle],
    min_priority: i32,
) -> Result<Option<i32>, StoreError> {
    let mut best: Option<i32> = None;
    for lifecycle in lifecycles {
        let encoded = encode_state(*lifecycle)?;
        let candidate: Option<i32> = connection
            .query_row(
                "SELECT priority FROM work_items INDEXED BY work_items_ready
                 WHERE project_id = ?1 AND lifecycle = ?2 AND priority > ?3
                 ORDER BY priority ASC LIMIT 1",
                params![project_id.0.as_str(), encoded, min_priority],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(priority) = candidate {
            best = Some(best.map_or(priority, |current| current.min(priority)));
        }
    }
    Ok(best)
}

#[allow(
    clippy::too_many_arguments,
    reason = "internal window collector threads snapshot connection, filter query, and page budget"
)]
fn collect_catalog_after_windows(
    connection: &Connection,
    project_id: &crate::domain::ProjectId,
    now: DateTime<Utc>,
    query: &WorkCatalogQuery,
    note_matches: Option<&str>,
    probe: BandProbe<'_>,
    initial_min_work_id: Option<String>,
    exact_priority: Option<i32>,
    ids: &mut Vec<WorkId>,
    needed: usize,
) -> Result<WindowScanOutcome, StoreError> {
    let mut cursor = initial_min_work_id;
    let initial_window = needed.saturating_mul(4).max(64);
    let mut window_size = initial_window;
    let max_scan = needed.saturating_mul(32).max(4_096);
    let mut scanned = 0usize;
    while ids.len() < needed {
        if scanned >= max_scan {
            if let Some(last) = cursor {
                let fallback = narrowest_cap_fallback(connection, project_id, probe, &last)?;
                return Ok(WindowScanOutcome::Capped {
                    cursor: last,
                    fallback,
                });
            }
            return Ok(WindowScanOutcome::Complete);
        }
        let bound =
            catalog_after_window_bound(connection, project_id, cursor.as_deref(), window_size)?;
        let max_work_id = match &bound {
            WindowBound::Bounded(id) => Some(id.as_str()),
            WindowBound::Exhausted => None,
        };
        let remaining_limit = needed.saturating_sub(ids.len());
        let batch = execute_catalog_page_sql(
            connection,
            project_id,
            now,
            query,
            note_matches,
            PageDrive::CatalogAfterWindow {
                min_work_id: cursor.as_deref(),
                max_work_id,
                exact_priority,
                remaining_limit,
            },
        )?;
        ids.extend(batch);
        if ids.len() >= needed {
            return Ok(WindowScanOutcome::Complete);
        }
        let WindowBound::Bounded(next_cursor) = bound else {
            return Ok(WindowScanOutcome::Complete);
        };
        scanned = scanned.saturating_add(window_size);
        if let Some(fallback) = band_probe_fallback(connection, project_id, probe, window_size)? {
            return Ok(WindowScanOutcome::Capped {
                cursor: next_cursor,
                fallback,
            });
        }
        cursor = Some(next_cursor);
        window_size = window_size
            .saturating_mul(2)
            .min(max_scan.saturating_sub(scanned).max(64));
    }
    Ok(WindowScanOutcome::Complete)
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
    page_drive: PageDrive<'_>,
) -> Result<Vec<WorkId>, StoreError> {
    let (sql, parameters) = work_catalog_sql_with(
        connection,
        project_id,
        now,
        query,
        true,
        note_matches,
        false,
        page_drive,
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
    let non_terminal_lifecycles = effective_non_terminal_lifecycles(query).is_some();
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
    let ready_seek = validate_catalog_query(query)?;
    let (access, label_key) = catalog_candidate_access(query, false);
    if access == CatalogCandidateAccess::NonTerminalLifecycles
        && let Some(after) = query.after
        && let Some(effective_lifecycles) = effective_non_terminal_lifecycles(query)
    {
        let limit = query.limit.clamp(1, 1_000) as usize;
        let needed = limit.saturating_add(1);
        let after_text = after.0.to_string();
        let mut ids = Vec::with_capacity(needed);
        if let Some((after_priority, _)) = ready_seek {
            let mut current_priority = after_priority;
            let mut band_min = Some(after_text);
            loop {
                match collect_catalog_after_windows(
                    connection,
                    project_id,
                    now,
                    query,
                    note_matches,
                    BandProbe::NonTerminal {
                        lifecycles: &effective_lifecycles,
                        exact_priority: Some(current_priority),
                    },
                    band_min,
                    Some(current_priority),
                    &mut ids,
                    needed,
                )? {
                    WindowScanOutcome::Complete => {}
                    WindowScanOutcome::Capped {
                        cursor: last_cursor,
                        fallback,
                    } => {
                        let remaining_limit = needed.saturating_sub(ids.len());
                        if remaining_limit > 0 {
                            let drive = match fallback {
                                CapFallback::CatalogAfter => PageDrive::CatalogAfterWindow {
                                    min_work_id: Some(last_cursor.as_str()),
                                    max_work_id: None,
                                    exact_priority: Some(current_priority),
                                    remaining_limit,
                                },
                                CapFallback::Ready | CapFallback::Parent => {
                                    PageDrive::ReadyExactPriority {
                                        min_work_id: Some(last_cursor.as_str()),
                                        exact_priority: current_priority,
                                        remaining_limit,
                                    }
                                }
                            };
                            let rest = execute_catalog_page_sql(
                                connection,
                                project_id,
                                now,
                                query,
                                note_matches,
                                drive,
                            )?;
                            ids.extend(rest);
                        }
                    }
                }
                if ids.len() >= needed {
                    return Ok(ids);
                }
                let Some(next_priority) = next_non_terminal_priority(
                    connection,
                    project_id,
                    &effective_lifecycles,
                    current_priority,
                )?
                else {
                    return Ok(ids);
                };
                current_priority = next_priority;
                band_min = None;
            }
        }
        match collect_catalog_after_windows(
            connection,
            project_id,
            now,
            query,
            note_matches,
            BandProbe::NonTerminal {
                lifecycles: &effective_lifecycles,
                exact_priority: None,
            },
            Some(after_text),
            None,
            &mut ids,
            needed,
        )? {
            WindowScanOutcome::Complete => return Ok(ids),
            WindowScanOutcome::Capped {
                cursor: last_cursor,
                fallback,
            } => {
                let remaining_limit = needed.saturating_sub(ids.len());
                if remaining_limit > 0 {
                    let drive = match fallback {
                        CapFallback::CatalogAfter => PageDrive::CatalogAfterWindow {
                            min_work_id: Some(last_cursor.as_str()),
                            max_work_id: None,
                            exact_priority: None,
                            remaining_limit,
                        },
                        CapFallback::Ready | CapFallback::Parent => {
                            PageDrive::NonTerminalFallbackAfter {
                                min_work_id: last_cursor.as_str(),
                                remaining_limit,
                            }
                        }
                    };
                    let rest = execute_catalog_page_sql(
                        connection,
                        project_id,
                        now,
                        query,
                        note_matches,
                        drive,
                    )?;
                    ids.extend(rest);
                }
                return Ok(ids);
            }
        }
    }
    if access == CatalogCandidateAccess::Parent
        && let Some(after) = query.after
        && let Some(parent_id) = query.parent_id
    {
        let limit = query.limit.clamp(1, 1_000) as usize;
        let needed = limit.saturating_add(1);
        let after_text = after.0.to_string();
        let effective_lifecycles = effective_non_terminal_lifecycles(query);
        let probe_lifecycles: &[WorkLifecycle] =
            effective_lifecycles.as_deref().unwrap_or(&query.lifecycles);
        if let Some((after_priority, _)) = ready_seek {
            if let Some(non_terminal) = effective_lifecycles.as_deref() {
                let mut ids = Vec::with_capacity(needed);
                let mut current_priority = after_priority;
                let mut band_min = Some(after_text);
                loop {
                    match collect_catalog_after_windows(
                        connection,
                        project_id,
                        now,
                        query,
                        note_matches,
                        BandProbe::ParentReady {
                            parent_id,
                            lifecycles: non_terminal,
                            exact_priority: current_priority,
                        },
                        band_min,
                        Some(current_priority),
                        &mut ids,
                        needed,
                    )? {
                        WindowScanOutcome::Complete => {}
                        WindowScanOutcome::Capped {
                            cursor: last_cursor,
                            fallback,
                        } => {
                            let remaining_limit = needed.saturating_sub(ids.len());
                            if remaining_limit > 0 {
                                let drive = match fallback {
                                    CapFallback::CatalogAfter => PageDrive::CatalogAfterWindow {
                                        min_work_id: Some(last_cursor.as_str()),
                                        max_work_id: None,
                                        exact_priority: Some(current_priority),
                                        remaining_limit,
                                    },
                                    CapFallback::Ready => PageDrive::ReadyExactPriority {
                                        min_work_id: Some(last_cursor.as_str()),
                                        exact_priority: current_priority,
                                        remaining_limit,
                                    },
                                    CapFallback::Parent => PageDrive::ParentFallbackAfter {
                                        min_work_id: Some(last_cursor.as_str()),
                                        exact_priority: Some(current_priority),
                                        remaining_limit,
                                    },
                                };
                                let rest = execute_catalog_page_sql(
                                    connection,
                                    project_id,
                                    now,
                                    query,
                                    note_matches,
                                    drive,
                                )?;
                                ids.extend(rest);
                            }
                        }
                    }
                    if ids.len() >= needed {
                        return Ok(ids);
                    }
                    let Some(next_priority) = next_non_terminal_priority(
                        connection,
                        project_id,
                        non_terminal,
                        current_priority,
                    )?
                    else {
                        return Ok(ids);
                    };
                    current_priority = next_priority;
                    band_min = None;
                }
            }
        } else {
            let mut ids = Vec::with_capacity(needed);
            match collect_catalog_after_windows(
                connection,
                project_id,
                now,
                query,
                note_matches,
                BandProbe::Parent {
                    parent_id,
                    lifecycles: probe_lifecycles,
                },
                Some(after_text),
                None,
                &mut ids,
                needed,
            )? {
                WindowScanOutcome::Complete => return Ok(ids),
                WindowScanOutcome::Capped {
                    cursor: last_cursor,
                    fallback,
                } => {
                    let remaining_limit = needed.saturating_sub(ids.len());
                    if remaining_limit > 0 {
                        let drive = match fallback {
                            CapFallback::CatalogAfter => PageDrive::CatalogAfterWindow {
                                min_work_id: Some(last_cursor.as_str()),
                                max_work_id: None,
                                exact_priority: None,
                                remaining_limit,
                            },
                            CapFallback::Parent | CapFallback::Ready => {
                                PageDrive::ParentFallbackAfter {
                                    min_work_id: Some(last_cursor.as_str()),
                                    exact_priority: None,
                                    remaining_limit,
                                }
                            }
                        };
                        let rest = execute_catalog_page_sql(
                            connection,
                            project_id,
                            now,
                            query,
                            note_matches,
                            drive,
                        )?;
                        ids.extend(rest);
                    }
                    return Ok(ids);
                }
            }
        }
    }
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
                PageDrive::LabelIndex { max_work_id: None },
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
            PageDrive::LabelIndex { max_work_id },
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
            PageDrive::ProjectScoped,
        );
    }
    execute_catalog_page_sql(
        connection,
        project_id,
        now,
        query,
        note_matches,
        PageDrive::Probe,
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
        PageDrive::Probe,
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
        PageDrive::Probe,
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
    page_drive: PageDrive<'_>,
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
        match page_drive {
            PageDrive::Probe => (
                label_index_narrower_than_project(connection, project_id, label_key)?,
                None,
            ),
            PageDrive::LabelIndex { max_work_id } => (true, max_work_id),
            PageDrive::ProjectScoped
            | PageDrive::CatalogAfterWindow { .. }
            | PageDrive::ReadyExactPriority { .. }
            | PageDrive::NonTerminalFallbackAfter { .. }
            | PageDrive::ParentFallbackAfter { .. } => (false, None),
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
    } else if !query.availabilities.is_empty()
        && !query.availabilities.contains(&WorkAvailability::Closed)
    {
        let open = push_catalog_parameter(
            &mut parameters,
            Value::Text(encode_state(WorkLifecycle::Open)?),
        );
        candidate_filters.push(format!("candidate.lifecycle = {open}"));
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
    if page {
        match page_drive {
            PageDrive::CatalogAfterWindow {
                min_work_id,
                max_work_id,
                exact_priority,
                ..
            } => {
                if let Some(min_work_id) = min_work_id {
                    let after_id = push_catalog_parameter(
                        &mut parameters,
                        Value::Text(min_work_id.to_owned()),
                    );
                    candidate_filters.push(format!("candidate.work_id > {after_id}"));
                }
                if let Some(max_work_id) = max_work_id {
                    let bound = push_catalog_parameter(
                        &mut parameters,
                        Value::Text(max_work_id.to_owned()),
                    );
                    candidate_filters.push(format!("candidate.work_id <= {bound}"));
                }
                if let Some(priority) = exact_priority {
                    let priority_param = push_catalog_parameter(
                        &mut parameters,
                        Value::Integer(i64::from(priority)),
                    );
                    candidate_filters.push(format!("candidate.priority = {priority_param}"));
                }
            }
            PageDrive::ReadyExactPriority {
                min_work_id,
                exact_priority,
                ..
            } => {
                let priority_param = push_catalog_parameter(
                    &mut parameters,
                    Value::Integer(i64::from(exact_priority)),
                );
                candidate_filters.push(format!("candidate.priority = {priority_param}"));
                if let Some(min_work_id) = min_work_id {
                    let after_id = push_catalog_parameter(
                        &mut parameters,
                        Value::Text(min_work_id.to_owned()),
                    );
                    candidate_filters.push(format!("candidate.work_id > {after_id}"));
                }
            }
            PageDrive::NonTerminalFallbackAfter { min_work_id, .. } => {
                let after_id =
                    push_catalog_parameter(&mut parameters, Value::Text(min_work_id.to_owned()));
                candidate_filters.push(format!("candidate.work_id > {after_id}"));
            }
            PageDrive::ParentFallbackAfter {
                min_work_id,
                exact_priority,
                ..
            } => {
                if let Some(priority) = exact_priority {
                    let priority_param = push_catalog_parameter(
                        &mut parameters,
                        Value::Integer(i64::from(priority)),
                    );
                    candidate_filters.push(format!("candidate.priority = {priority_param}"));
                }
                if let Some(min_work_id) = min_work_id {
                    let after_id = push_catalog_parameter(
                        &mut parameters,
                        Value::Text(min_work_id.to_owned()),
                    );
                    candidate_filters.push(format!("candidate.work_id > {after_id}"));
                }
            }
            PageDrive::Probe | PageDrive::LabelIndex { .. } | PageDrive::ProjectScoped => {
                if let Some(after) = query.after {
                    let after_id =
                        push_catalog_parameter(&mut parameters, Value::Text(after.0.to_string()));
                    if let Some((priority, _)) = ready_seek {
                        let after_priority = push_catalog_parameter(
                            &mut parameters,
                            Value::Integer(i64::from(priority)),
                        );
                        candidate_filters.push(format!(
                            "candidate.priority >= {after_priority} AND (candidate.priority > {after_priority} OR (candidate.priority = {after_priority} AND candidate.work_id > {after_id}))"
                        ));
                    } else if drive_from_label {
                        candidate_filters.push(format!("label.work_id > {after_id}"));
                    } else {
                        candidate_filters.push(format!("candidate.work_id > {after_id}"));
                    }
                }
            }
        }
    }
    let classified_where = if classified_filters.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", classified_filters.join(" AND "))
    };
    let order = if matches!(
        page_drive,
        PageDrive::CatalogAfterWindow { .. }
            | PageDrive::ReadyExactPriority { .. }
            | PageDrive::NonTerminalFallbackAfter { .. }
            | PageDrive::ParentFallbackAfter { .. }
    ) {
        "work_id"
    } else if ready_listing_order(query) {
        "priority, work_id"
    } else {
        "work_id"
    };
    let selection = if page {
        let limit = match page_drive {
            PageDrive::CatalogAfterWindow {
                remaining_limit, ..
            }
            | PageDrive::ReadyExactPriority {
                remaining_limit, ..
            }
            | PageDrive::NonTerminalFallbackAfter {
                remaining_limit, ..
            }
            | PageDrive::ParentFallbackAfter {
                remaining_limit, ..
            } => i64::try_from(remaining_limit).unwrap_or(i64::MAX),
            _ => i64::from(query.limit.clamp(1, 1_000)).saturating_add(1),
        };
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
    let candidates = match page_drive {
        PageDrive::CatalogAfterWindow { .. } => {
            "work_items candidate INDEXED BY work_items_catalog_after"
        }
        PageDrive::ReadyExactPriority { .. } | PageDrive::NonTerminalFallbackAfter { .. } => {
            "work_items candidate INDEXED BY work_items_ready"
        }
        PageDrive::ParentFallbackAfter { .. } => {
            "work_items candidate INDEXED BY work_items_parent"
        }
        _ => match access {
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
        },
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
