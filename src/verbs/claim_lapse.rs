//! The reminder a read word carries when the reader's own claim lapsed.
//!
//! A read finds it before it fits its receipt, fits its own content within
//! the budget less the reminder's cost, then puts the reminder first. The
//! reminder only states the lapse and the renewal command: a read never
//! renews, reclaims or changes any claim.

use super::{AgentVerbs, DateTime, Receipt, Utc, VerbError, json};
use crate::work_service::ClaimLapseReminder;

/// Bytes the reminder can add to a receipt's JSON or terminal text: the
/// reminder itself, its quotes and separator, and a reminders header.
pub(super) fn reserve(reminder: Option<&String>) -> usize {
    reminder.map_or(0, |reminder| reminder.len() + 32)
}

/// MCP searches can still be refused after fitting. Keep the warning
/// pending until the caller accepts the worker's result.
#[derive(Debug)]
pub(crate) struct PreparedRead {
    receipt: Receipt,
    reminder: Option<ClaimLapseReminder>,
}

impl PreparedRead {
    pub(crate) fn finish(mut self, service: &crate::LocalWorkService) -> Receipt {
        if let Some(reminder) = self.reminder
            && service.accept_lapse(&reminder, false)
        {
            self.receipt.reminders.insert(0, reminder.text);
            self.receipt.value["reminders"] = json!(self.receipt.reminders);
        }
        self.receipt
    }
}

impl AgentVerbs {
    /// Runs a read that fits its receipt to `budget`, within the protocol
    /// budget less the reminder's cost, and puts the reminder first. The
    /// lookup and the read share one read-only connection and one snapshot.
    /// A deadline or writer-admission refusal of the lookup refuses the word
    /// immediately rather than starting another open past the deadline; other
    /// lookup failures are advisory, so the read still answers with a reminder
    /// that the check was unavailable, and a refusal of the read itself is
    /// what the caller sees.
    pub(super) fn with_claim_lapse(
        &self,
        now: DateTime<Utc>,
        target: Option<&str>,
        budget: usize,
        read: impl FnOnce(usize) -> Result<Receipt, VerbError>,
    ) -> Result<Receipt, VerbError> {
        self.prepare_read(now, target, budget, read)
            .map(|prepared| prepared.finish(&self.service))
    }

    pub(super) fn prepare_read(
        &self,
        now: DateTime<Utc>,
        target: Option<&str>,
        budget: usize,
        read: impl FnOnce(usize) -> Result<Receipt, VerbError>,
    ) -> Result<PreparedRead, VerbError> {
        self.service.one_read_connection_result(|| {
            let reminder = match self.service.own_claim_lapse_reminder(target, now) {
                Ok(reminder) => reminder,
                Err(err) => {
                    self.service.taint_read_connection();
                    if matches!(err, crate::StoreError::WorkWriterAdmissionRefused { .. }) {
                        return Err(err.into());
                    }
                    Some(ClaimLapseReminder::unavailable())
                }
            };
            // Fitted reads make room only for a visible reminder;
            // a full memory stored before the reserve may run past the
            // protocol ceiling by at most READ_REMINDER_RESERVE; the explicit
            // complete reads stay unbounded, as before.
            let cost = reserve(reminder.as_ref().map(|r| &r.text));
            let receipt = read(budget.saturating_sub(cost))?;
            Ok(PreparedRead { receipt, reminder })
        })
    }
}
