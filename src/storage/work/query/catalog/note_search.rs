//! Literal public-note matching from the incrementally maintained projection.

use super::{
    DateTime, SqliteStore, StoreError, Utc, WorkCatalogQuery, effective_non_terminal_lifecycles,
    encode_state, normalize_work_catalog_key, parse_work_id, ready_listing_order, ready_seek_key,
    work_catalog_sql_for_notes,
};
use crate::storage::work::record_windows::WorkRecordFamily;
use crate::storage::work::search_budget;
use std::collections::BTreeMap;

#[derive(Clone, Debug, serde::Serialize)]
pub(crate) struct WorkNoteSearchMatch {
    pub locator: String,
    pub family: WorkRecordFamily,
}

pub(super) fn matching_ids(
    matches: &BTreeMap<uuid::Uuid, WorkNoteSearchMatch>,
) -> Result<Option<String>, StoreError> {
    if matches.is_empty() {
        return Ok(None);
    }
    Ok(Some(serde_json::to_string(
        &matches.keys().map(ToString::to_string).collect::<Vec<_>>(),
    )?))
}

fn select_eligible_ids(sql: &str) -> Result<String, StoreError> {
    const COUNT_SELECTION: &str = "SELECT COUNT(*) FROM classified";
    if !sql.contains(COUNT_SELECTION) {
        return Err(StoreError::InvalidWorkProjection(
            "note search query lost its classified count selection".into(),
        ));
    }
    Ok(sql.replace(COUNT_SELECTION, "SELECT work_id FROM classified"))
}

pub(super) fn note_search_sql(
    connection: &rusqlite::Connection,
    project: &crate::ProjectId,
    now: DateTime<Utc>,
    query: &WorkCatalogQuery,
    search: &str,
) -> Result<(String, Vec<rusqlite::types::Value>), StoreError> {
    // Complete eligible set, independent of page or seek suffix.
    let mut eligible = query.clone();
    eligible.search = None;
    eligible.after = None;
    eligible.after_priority = None;
    eligible.limit = 0;
    let fts_query =
        super::catalog_uses_fts(search).then(|| super::catalog_literal_fts_query(search));
    let (sql, mut parameters) =
        work_catalog_sql_for_notes(connection, project, now, &eligible, fts_query.is_some())?;
    let selected = select_eligible_ids(&sql)?;
    // MATCH parsing is NUL-terminated; short/NUL literals use the same exact
    // normalized projection fields instead. No canonical scan survives.
    // On the indexed path, materialize only narrow hit keys (rowid, work_id)
    // from the single MATCH scan, deduplicate hit work IDs so eligibility runs
    // once per item, and fetch note payloads by rowid only for eligible hits.
    let sql = if let Some(fts_query) = fts_query {
        parameters.push(rusqlite::types::Value::Text(fts_query));
        format!(
            "WITH fts_hits AS MATERIALIZED (
                 SELECT rowid AS note_rowid, work_id
                 FROM work_note_fts
                 WHERE work_note_fts MATCH ?{}
             ),
             distinct_hit_work_ids AS MATERIALIZED (
                 SELECT DISTINCT work_id FROM fts_hits
             ),
             eligible_work_ids AS MATERIALIZED (
                 SELECT work_id FROM distinct_hit_work_ids
                 WHERE EXISTS ({selected})
             )
             SELECT note.work_id, note.locator, note.family, note.fields_json
             FROM fts_hits
             JOIN work_note_fts AS note ON note.rowid = fts_hits.note_rowid
             WHERE fts_hits.work_id IN (SELECT work_id FROM eligible_work_ids)
             ORDER BY CAST(note.layer AS INTEGER), CAST(note.generation AS INTEGER), CAST(note.position AS INTEGER)",
            parameters.len()
        )
    } else {
        format!(
            "SELECT work_id, locator, family, fields_json FROM work_note_fts
             WHERE work_id IN ({selected})
             ORDER BY CAST(layer AS INTEGER), CAST(generation AS INTEGER), CAST(position AS INTEGER)"
        )
    };
    Ok((sql, parameters))
}

fn live_note_search_has_post_filters(query: &WorkCatalogQuery) -> bool {
    !query.availabilities.is_empty()
        || query.blocked_only
        || query
            .label
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty())
        || query
            .assigned_to
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty())
        || query.held_by.is_some()
}

/// Streams narrow note keys `(work_id, note_rowid)` for eligible post-anchor
/// items in exact catalog and deterministic `(layer, generation, position)`
/// order in a single pass, reading only leading metadata columns
/// (`c1=work_id`, `c3=layer`, `c4=generation`, `c5=position`) from
/// `work_note_fts_content` so SQLite skips payload columns (`c6=fields_json`,
/// `c7=search_text`) until `verify_note_rowid` inspects an eligible candidate.
///
/// When `fts_query` is `Some`, drives from a single `work_note_fts MATCH` scan;
/// when `None` (short/NUL literal search), drives directly from
/// `work_note_fts_content` so note-free work items are never scanned or
/// classified. When post-filters (`--ready`, `--blocked`, `--label`,
/// `--assigned-to`, `--held-by`) are active, deduplicated eligibility runs once
/// per distinct post-anchor hit item inside SQLite so rejected hits never reach
/// Rust or consume its returned-row record budget.
pub(super) fn live_note_search_item_stream_sql(
    connection: &rusqlite::Connection,
    project: &crate::ProjectId,
    now: DateTime<Utc>,
    query: &WorkCatalogQuery,
    fts_query: Option<String>,
) -> Result<(String, Vec<rusqlite::types::Value>), StoreError> {
    let ready_seek = ready_seek_key(query)?;
    let has_post_filters = live_note_search_has_post_filters(query);
    let (selected, mut parameters) = if has_post_filters {
        let mut eligible = query.clone();
        eligible.search = None;
        eligible.after = None;
        eligible.after_priority = None;
        eligible.limit = 0;
        let (sql, params) = work_catalog_sql_for_notes(connection, project, now, &eligible, true)?;
        (Some(select_eligible_ids(&sql)?), params)
    } else {
        (None, vec![rusqlite::types::Value::Text(project.0.clone())])
    };
    let mut item_filters = vec!["item.project_id = ?1".to_owned()];
    if let Some(parent) = query.parent_id {
        parameters.push(rusqlite::types::Value::Text(parent.0.to_string()));
        item_filters.push(format!("item.parent_id = ?{}", parameters.len()));
    }
    if let Some(requirement) = query.child_requirement {
        parameters.push(rusqlite::types::Value::Text(encode_state(requirement)?));
        item_filters.push(format!("item.child_requirement = ?{}", parameters.len()));
    }
    if !query.lifecycles.is_empty() {
        let mut placeholders = Vec::with_capacity(query.lifecycles.len());
        for lifecycle in &query.lifecycles {
            parameters.push(rusqlite::types::Value::Text(encode_state(*lifecycle)?));
            placeholders.push(format!("?{}", parameters.len()));
        }
        item_filters.push(format!("item.lifecycle IN ({})", placeholders.join(", ")));
    } else if effective_non_terminal_lifecycles(query).is_some() {
        parameters.push(rusqlite::types::Value::Text(encode_state(
            crate::domain::WorkLifecycle::Open,
        )?));
        item_filters.push(format!("item.lifecycle = ?{}", parameters.len()));
    }
    if let Some(after) = query.after {
        parameters.push(rusqlite::types::Value::Text(after.0.to_string()));
        let after_param = format!("?{}", parameters.len());
        if let Some((priority, _)) = ready_seek {
            parameters.push(rusqlite::types::Value::Integer(i64::from(priority)));
            let priority_param = format!("?{}", parameters.len());
            item_filters.push(format!(
                "item.priority >= {priority_param} AND (item.priority > {priority_param} OR (item.priority = {priority_param} AND item.work_id > {after_param}))"
            ));
        } else {
            item_filters.push(format!("item.work_id > {after_param}"));
        }
    }
    let filters_sql = item_filters.join(" AND ");
    let sql = if let Some(selected) = selected {
        let hit_order = if ready_listing_order(query) {
            "hit.priority, hit.work_id"
        } else {
            "hit.work_id"
        };
        if let Some(fts_query) = fts_query {
            parameters.push(rusqlite::types::Value::Text(fts_query));
            let match_param = parameters.len();
            format!(
                "WITH fts_rowids AS MATERIALIZED (
                     SELECT rowid AS note_rowid
                     FROM work_note_fts
                     WHERE work_note_fts MATCH ?{match_param}
                 ),
                 post_anchor_hits AS MATERIALIZED (
                     SELECT item.work_id,
                            item.priority,
                            content.id AS note_rowid,
                            CAST(content.c3 AS INTEGER) AS note_layer,
                            CAST(content.c4 AS INTEGER) AS note_generation,
                            CAST(content.c5 AS INTEGER) AS note_position
                     FROM fts_rowids
                     CROSS JOIN work_note_fts_content AS content ON content.id = fts_rowids.note_rowid
                     CROSS JOIN work_items AS item INDEXED BY work_items_catalog_after
                       ON item.work_id = CAST(content.c1 AS TEXT)
                     WHERE {filters_sql}
                 ),
                 distinct_hit_work_ids AS MATERIALIZED (
                     SELECT DISTINCT work_id FROM post_anchor_hits
                 ),
                 eligible_work_ids AS MATERIALIZED (
                     SELECT work_id FROM distinct_hit_work_ids
                     WHERE EXISTS ({selected})
                 )
                 SELECT hit.work_id, hit.note_rowid
                 FROM post_anchor_hits AS hit
                 WHERE hit.work_id IN (SELECT work_id FROM eligible_work_ids)
                 ORDER BY {hit_order}, hit.note_layer, hit.note_generation, hit.note_position"
            )
        } else {
            format!(
                "WITH post_anchor_hits AS MATERIALIZED (
                     SELECT item.work_id,
                            item.priority,
                            content.id AS note_rowid,
                            CAST(content.c3 AS INTEGER) AS note_layer,
                            CAST(content.c4 AS INTEGER) AS note_generation,
                            CAST(content.c5 AS INTEGER) AS note_position
                     FROM work_note_fts_content AS content
                     CROSS JOIN work_items AS item INDEXED BY work_items_catalog_after
                       ON item.work_id = CAST(content.c1 AS TEXT)
                     WHERE {filters_sql}
                 ),
                 distinct_hit_work_ids AS MATERIALIZED (
                     SELECT DISTINCT work_id FROM post_anchor_hits
                 ),
                 eligible_work_ids AS MATERIALIZED (
                     SELECT work_id FROM distinct_hit_work_ids
                     WHERE EXISTS ({selected})
                 )
                 SELECT hit.work_id, hit.note_rowid
                 FROM post_anchor_hits AS hit
                 WHERE hit.work_id IN (SELECT work_id FROM eligible_work_ids)
                 ORDER BY {hit_order}, hit.note_layer, hit.note_generation, hit.note_position"
            )
        }
    } else {
        let item_order = if ready_listing_order(query) {
            "item.priority, item.work_id"
        } else {
            "item.work_id"
        };
        if let Some(fts_query) = fts_query {
            parameters.push(rusqlite::types::Value::Text(fts_query));
            let match_param = parameters.len();
            format!(
                "WITH fts_rowids AS MATERIALIZED (
                     SELECT rowid AS note_rowid
                     FROM work_note_fts
                     WHERE work_note_fts MATCH ?{match_param}
                 )
                 SELECT item.work_id, content.id
                 FROM fts_rowids
                 CROSS JOIN work_note_fts_content AS content ON content.id = fts_rowids.note_rowid
                 CROSS JOIN work_items AS item INDEXED BY work_items_catalog_after
                   ON item.work_id = CAST(content.c1 AS TEXT)
                 WHERE {filters_sql}
                 ORDER BY {item_order}, CAST(content.c3 AS INTEGER), CAST(content.c4 AS INTEGER), CAST(content.c5 AS INTEGER)"
            )
        } else {
            format!(
                "SELECT item.work_id, content.id
                 FROM work_note_fts_content AS content
                 CROSS JOIN work_items AS item INDEXED BY work_items_catalog_after
                   ON item.work_id = CAST(content.c1 AS TEXT)
                 WHERE {filters_sql}
                 ORDER BY {item_order}, CAST(content.c3 AS INTEGER), CAST(content.c4 AS INTEGER), CAST(content.c5 AS INTEGER)"
            )
        }
    };
    Ok((sql, parameters))
}

fn verify_note_rowid(
    connection: &rusqlite::Connection,
    statement: &mut rusqlite::Statement<'_>,
    note_rowid: i64,
    search: &str,
) -> Result<Option<WorkNoteSearchMatch>, StoreError> {
    let mut rows = statement.query(rusqlite::params![note_rowid])?;
    let Some(row) = rows.next()? else {
        return Ok(None);
    };
    search_budget::record_row(connection, row)?;
    let fields: Vec<String> = serde_json::from_str(&row.get::<_, String>(2)?)?;
    for field in fields {
        if search_budget::contains_normalized(connection, &field, search)? {
            let family = match row.get::<_, String>(1)?.as_str() {
                "notes" => WorkRecordFamily::Notes,
                "observations" => WorkRecordFamily::Observations,
                "gates" => WorkRecordFamily::Gates,
                _ => {
                    return Err(StoreError::InvalidWorkProjection(
                        "unknown note search family".into(),
                    ));
                }
            };
            search_budget::record(connection)?;
            return Ok(Some(WorkNoteSearchMatch {
                locator: row.get(0)?,
                family,
            }));
        }
    }
    Ok(None)
}

fn collect_note_match_rows(
    connection: &rusqlite::Connection,
    rows: &mut rusqlite::Rows<'_>,
    search: &str,
    matches: &mut BTreeMap<uuid::Uuid, WorkNoteSearchMatch>,
    stop_at_matches: Option<usize>,
) -> Result<(), StoreError> {
    while let Some(row) = rows.next()? {
        search_budget::record_row(connection, row)?;
        let id = parse_work_id(&row.get::<_, String>(0)?)?;
        if matches.contains_key(&id.0) {
            continue;
        }
        let fields: Vec<String> = serde_json::from_str(&row.get::<_, String>(3)?)?;
        let mut found = false;
        for field in fields {
            if search_budget::contains_normalized(connection, &field, search)? {
                found = true;
                break;
            }
        }
        if found {
            let family = match row.get::<_, String>(2)?.as_str() {
                "notes" => WorkRecordFamily::Notes,
                "observations" => WorkRecordFamily::Observations,
                "gates" => WorkRecordFamily::Gates,
                _ => {
                    return Err(StoreError::InvalidWorkProjection(
                        "unknown note search family".into(),
                    ));
                }
            };
            search_budget::record(connection)?;
            matches.insert(
                id.0,
                WorkNoteSearchMatch {
                    locator: row.get(1)?,
                    family,
                },
            );
            if stop_at_matches.is_some_and(|limit| matches.len() >= limit) {
                break;
            }
        }
    }
    Ok(())
}

impl SqliteStore {
    /// Caller holds the snapshot shared by matching, membership and page reads.
    ///
    /// When `live_lookahead` is `Some(lookahead)` (for exploratory `ls` live
    /// continuations), the carried keyset seek bound is pushed into eligibility
    /// before reading note payloads and payload verification stops once
    /// `lookahead` matching items in catalog order are confirmed.
    pub(super) fn catalog_note_matches(
        &self,
        project: &crate::ProjectId,
        now: DateTime<Utc>,
        query: &WorkCatalogQuery,
        live_lookahead: Option<usize>,
    ) -> Result<BTreeMap<uuid::Uuid, WorkNoteSearchMatch>, StoreError> {
        let mut matches = BTreeMap::new();
        let Some(search) = query
            .search
            .as_deref()
            .map(normalize_work_catalog_key)
            .filter(|text| !text.is_empty())
        else {
            return Ok(matches);
        };
        #[cfg(test)]
        search_budget::pause(&self.connection)?;
        if let Some(lookahead) = live_lookahead {
            let fts_query =
                super::catalog_uses_fts(&search).then(|| super::catalog_literal_fts_query(&search));
            let (sql, parameters) =
                live_note_search_item_stream_sql(&self.connection, project, now, query, fts_query)?;
            let mut note_payload_stmt = self
                .connection
                .prepare("SELECT c0, c2, c6 FROM work_note_fts_content WHERE id = ?1")?;
            let mut statement = self.connection.prepare(&sql)?;
            {
                let mut rows = statement.query(rusqlite::params_from_iter(parameters.iter()))?;
                while let Some(row) = rows.next()? {
                    search_budget::record_row(&self.connection, row)?;
                    let work_id_str: String = row.get(0)?;
                    let id = parse_work_id(&work_id_str)?;
                    if matches.contains_key(&id.0) {
                        continue;
                    }
                    let note_rowid: i64 = row.get(1)?;
                    if let Some(matched) = verify_note_rowid(
                        &self.connection,
                        &mut note_payload_stmt,
                        note_rowid,
                        &search,
                    )? {
                        matches.insert(id.0, matched);
                        if matches.len() >= lookahead {
                            break;
                        }
                    }
                }
            }
            #[cfg(test)]
            crate::storage::work::cost::sql("note_search_candidates", &statement);
            return Ok(matches);
        }
        let (sql, parameters) = note_search_sql(&self.connection, project, now, query, &search)?;
        let mut statement = self.connection.prepare(&sql)?;
        let mut rows = statement.query(rusqlite::params_from_iter(parameters.iter()))?;
        collect_note_match_rows(&self.connection, &mut rows, &search, &mut matches, None)?;
        drop(rows);
        #[cfg(test)]
        crate::storage::work::cost::sql("note_search_candidates", &statement);
        Ok(matches)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn note_search_selection_preserves_filters_and_refuses_a_lost_shape() {
        let sql = "WITH classified AS (SELECT work_id FROM work_items WHERE project_id = ?1) SELECT COUNT(*) FROM classified WHERE priority = ?2";
        assert_eq!(
            select_eligible_ids(sql).unwrap(),
            "WITH classified AS (SELECT work_id FROM work_items WHERE project_id = ?1) SELECT work_id FROM classified WHERE priority = ?2"
        );
        assert!(
            matches!(select_eligible_ids("SELECT total FROM classified"),
            Err(StoreError::InvalidWorkProjection(message)) if message == "note search query lost its classified count selection")
        );
    }
}
