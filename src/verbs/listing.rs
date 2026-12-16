use std::collections::HashMap;

use super::receipts::{compact_row_for_display, compact_row_line};
use super::{DEFAULT_LIMIT, Guidance, LsInput, Receipt, StoreError, VerbError, json};
use crate::storage::WorkRecordFamily;
use crate::work_service::WorkListingPage;

/// Verbose agent rows retain the core fields while adding a typed, safe overlay.
/// Destructuring the complete source row keeps this mapping explicit at compile time.
#[derive(serde::Serialize)]
struct VerboseRow<'a> {
    work: super::child_obligations::WithChildSuccessor<&'a super::WorkItemSummary>,
    availability: super::WorkAvailability,
    #[serde(skip_serializing_if = "Option::is_none")]
    blocking_parent: Option<super::WorkLifecycle>,
    #[serde(skip_serializing_if = "Option::is_none")]
    blocking_ancestor: Option<super::receipts::ShownBlockingAncestor>,
    reason_codes: &'a [crate::WorkReadinessReason],
    why: &'a [String],
    blocked_by: &'a [crate::WorkId],
    blocker_count: usize,
}

impl<'a> From<&'a super::ReadyWorkSummary> for VerboseRow<'a> {
    fn from(row: &'a super::ReadyWorkSummary) -> Self {
        let super::ReadyWorkSummary {
            work,
            availability,
            blocking_parent,
            blocking_ancestor,
            reason_codes,
            why,
            blocked_by,
            blocker_count,
        } = row;
        Self {
            work: super::child_obligations::WithChildSuccessor {
                value: work,
                child_resolution: super::child_obligations::ShowChildSuccessor::for_work(work),
            },
            availability: *availability,
            blocking_parent: *blocking_parent,
            blocking_ancestor: blocking_ancestor
                .as_ref()
                .map(super::receipts::ShownBlockingAncestor::from),
            reason_codes,
            why,
            blocked_by,
            blocker_count: *blocker_count,
        }
    }
}

impl LsInput {
    pub(super) fn navigation_command(&self, after: Option<&str>) -> String {
        let command = self.list_command();
        match after {
            Some(after) => format!("{command} --after {after}"),
            None => command,
        }
    }

    pub(super) fn validate_listing(&self) -> Result<(), VerbError> {
        if self.ready && self.blocked {
            return Err(StoreError::InvalidWork(
                super::argument_wording::READY_WITH_BLOCKED_REFUSAL
                    .cli
                    .into(),
            )
            .into());
        }
        if (self.optional || self.required) && self.under.is_none()
            || self.optional && self.required
        {
            return Err(StoreError::InvalidWork(
                super::argument_wording::CHILD_FILTER_REFUSAL.cli.into(),
            )
            .into());
        }
        for value in [&self.search, &self.label, &self.under]
            .into_iter()
            .flatten()
        {
            if value
                .chars()
                .any(crate::domain::is_unsafe_rendered_text_char)
            {
                return Err(StoreError::InvalidWork(
                    "listing filters must be single-line text without terminal controls".into(),
                )
                .into());
            }
        }
        Ok(())
    }

    /// Reproduce the query in PowerShell or POSIX shells; data is not syntax.
    pub(super) fn list_command(&self) -> String {
        let mut parts = vec!["engram work ls".to_owned()];
        for (name, value) in [
            ("search", &self.search),
            ("label", &self.label),
            ("under", &self.under),
        ] {
            if let Some(value) = value {
                parts.push(format!("--{name}={}", shell_quote(value)));
            }
        }
        for (name, enabled) in [
            ("blocked", self.blocked),
            ("ready", self.ready),
            ("mine", self.mine),
            ("all", self.all),
            ("optional", self.optional),
            ("required", self.required),
            ("verbose", self.verbose),
        ] {
            if enabled {
                parts.push(format!("--{name}"));
            }
        }
        parts.push(format!(
            "--limit {}",
            self.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, 1000)
        ));
        parts.join(" ")
    }
}

pub(super) fn ready_navigation_command(
    continuation: &crate::work_service::WorkReadyContinuation,
) -> String {
    use crate::work_service::WorkReadyContinuation;
    LsInput {
        ready: true,
        ..LsInput::default()
    }
    .navigation_command(match continuation {
        WorkReadyContinuation::Fresh => None,
        WorkReadyContinuation::After(cursor) => Some(cursor),
    })
}

pub(super) use crate::shell::quote as shell_quote;

const TOTAL_BASIS_FIRST_PAGE_HISTORICAL: &str = "first_page_historical";
const PROJECT_MOVED_NOTICE: &str = "project head moved since the first page; pages may differ and a fresh listing gives a newer view";

/// Fits rows, footer, and the last-emitted-key continuation as one receipt.
pub(super) fn fit_list_receipt(
    input: &LsInput,
    page: &WorkListingPage,
    identity: crate::work_service::identity::DisplayIdentity<'_>,
    budget: usize,
) -> Result<Receipt, VerbError> {
    let claims = page
        .claims
        .iter()
        .map(|claim| {
            (
                claim.work_id,
                (identity.session(&claim.holder), claim.expires_at),
            )
        })
        .collect::<HashMap<_, _>>();
    let first_ref = page.items.first().map(|item| item.work.short_ref.clone());
    let mut byte_limited = false;
    let (mut lower, mut upper) = (0, page.items.len());
    let mut visible = upper;
    let mut best = None;
    loop {
        let items = &page.items[..visible];
        let compact = items
            .iter()
            .map(|item| compact_row_for_display(item, &claims, input.verbose))
            .collect::<Vec<_>>();
        let has_more = visible < page.items.len() || page.has_more;
        let min_remaining = (page.items.len() - visible) + usize::from(page.has_more);
        let omitted = if has_more {
            page.total
                .saturating_sub(page.preceding.saturating_add(visible))
                .max(min_remaining)
        } else {
            0
        };
        let after = if has_more {
            items
                .last()
                .map(|item| page.continuation(item.work.work_id, item.work.priority, visible))
                .transpose()?
        } else {
            None
        };
        let continuation = after
            .as_ref()
            .map(|after| input.navigation_command(Some(after)));
        let hint = if !has_more {
            None
        } else if visible == 0 {
            first_ref.as_ref().map(|work_ref| format!("page is byte-bounded; first remaining match is {work_ref}; its row exceeds the page budget; use show for detail"))
        } else if byte_limited {
            Some("page is byte-bounded; continue with the same filters and ordering".to_owned())
        } else {
            Some(super::argument_wording::PAGE_LIMIT_HINT.cli.to_owned())
        };
        let header = if page.continued {
            format!(
                "showing {visible} of {} item(s) (first-page total, historical):",
                page.total
            )
        } else {
            format!("showing {visible} of {} item(s):", page.total)
        };
        let mut lines = vec![header];
        for (row, item) in compact.iter().zip(items) {
            lines.push(format!("  {}", compact_row_line(row)));
            if let Some(matched) = page.note_matches.get(&item.work.work_id.0) {
                let family = match matched.family {
                    WorkRecordFamily::Notes => "note",
                    WorkRecordFamily::Observations => "observation",
                    WorkRecordFamily::Gates => "gate",
                    WorkRecordFamily::History => "history",
                };
                lines.push(format!(
                    "  {}: matching {family} {}",
                    item.work.short_ref, matched.locator
                ));
            }
        }
        let limit = input.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, 1000);
        lines.push(format!(
            "page: {visible} shown, {} previously shown, {omitted} remaining (first-page total {}, historical); --limit {limit}; byte budget {budget}{}",
            page.preceding,
            page.total,
            if byte_limited { " (byte-bounded)" } else { "" }
        ));
        if let Some(hint) = &hint {
            lines.push(format!("  ({hint})"));
        }
        let fresh = input.list_command();
        let mut next = vec![continuation.unwrap_or_else(|| {
            first_ref.as_ref().map_or_else(
                || {
                    if page.project_moved {
                        fresh.clone()
                    } else {
                        "engram work add \"…\"".into()
                    }
                },
                |work_ref| format!("engram work show {work_ref}"),
            )
        })];
        if page.project_moved && !next.contains(&fresh) {
            next.push(fresh.clone());
        }
        let reminders = if page.project_moved {
            vec![PROJECT_MOVED_NOTICE.to_owned()]
        } else {
            Vec::new()
        };
        let mut value = json!({
            "items": if input.verbose { serde_json::to_value(items.iter().map(VerboseRow::from).collect::<Vec<_>>())? } else { serde_json::to_value(compact)? },
            "total": page.total,
            "total_basis": TOTAL_BASIS_FIRST_PAGE_HISTORICAL,
            "omitted": omitted,
            "more": has_more,
            "shown_before": page.preceding,
            "limit": limit,
            "byte_budget": budget,
        });
        if page.project_moved {
            value["project_moved"] = json!(true);
        }
        // Both branches above serialize a Vec with one row per visible item,
        // so items is an array and this zip preserves its source-row identity.
        for (row, item) in value["items"]
            .as_array_mut()
            .expect("listing rows")
            .iter_mut()
            .zip(items)
        {
            if let Some(matched) = page.note_matches.get(&item.work.work_id.0) {
                row["note_match"] = serde_json::to_value(matched)?;
            }
        }
        if let Some(after) = after {
            value["after"] = json!(after);
        }
        if let Some(hint) = hint {
            value["hint"] = json!(hint);
        }
        let receipt = Receipt::assemble(lines, Guidance { reminders, next }, value, false);
        // Leave room for the CLI's final newline in either representation.
        if list_fits(&receipt, budget)? {
            lower = visible;
            best = Some(receipt);
        } else {
            if visible == 1 && has_more {
                // Check the same row and envelope without continuation before
                // blaming the row. Filter/identity bytes can dominate a token.
                let mut without_continuation = receipt.clone();
                without_continuation
                    .value
                    .as_object_mut()
                    .ok_or_else(|| {
                        StoreError::InvalidWorkProjection("list receipt must be an object".into())
                    })?
                    .remove("after");
                without_continuation.next =
                    vec![format!("engram work show {}", items[0].work.short_ref)];
                if page.project_moved {
                    without_continuation.next.push(fresh);
                }
                without_continuation.value["next"] = json!(without_continuation.next);
                if list_fits(&without_continuation, budget)? {
                    return Err(StoreError::WorkCatalogCursorInvalid {
                        reason: "listing continuation metadata exceeds the response budget; shorten search, label or parent scope before listing again".into(),
                    }.into());
                }
            }
            if visible == 0 {
                return Err(StoreError::InvalidWorkProjection(
                    "list metadata exceeds the response budget".into(),
                )
                .into());
            }
            upper = visible - 1;
            byte_limited = true;
        }
        if lower >= upper
            && let Some(receipt) = best.take()
        {
            return Ok(receipt);
        }
        visible = lower + (upper - lower).div_ceil(2);
    }
}

fn list_fits(receipt: &Receipt, budget: usize) -> Result<bool, VerbError> {
    super::receipts::agent_receipt_fits(receipt, budget)
}
