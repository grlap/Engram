//! One source-owner measurement outside the writer for explicit native uses.

use rusqlite::{Connection, params};

use super::super::verification::applicability::measure_binding_destination_reusing;
use super::{
    ConsumedProof, ImportedEvidenceConsumption, MeasuredDestination, ObjectId, Result, current_on,
    invalid, load_on, object_on, store_error,
};
use crate::domain::{AcceptanceResult, ControlWorkBinding, WorkId, WorkRunId};
use crate::storage::work::registered_commit_currency::LiveCurrency;
use crate::task_sync::evidence::consumption::CONSUMPTION_KIND;

#[derive(Clone, Copy)]
pub(crate) enum ProofSelection<'a> {
    Completion,
    Evaluation,
    EvaluatedCompletion(&'a [AcceptanceResult]),
}

pub(crate) struct LiveUses {
    measured: Result<Option<MeasuredDestination>>,
    records: Vec<ImportedEvidenceConsumption>,
}

#[derive(Default)]
pub(crate) struct SelectedUses {
    pub acceptance: Option<SelectedAcceptance>,
    pub current_verifications: Vec<ImportedEvidenceConsumption>,
    pub retired_imports: Vec<ObjectId>,
    replacements: Option<ReplacementCandidates>,
}

/// Included checks that supplied no verdict or original obligation. Consult
/// them only when an obligation actually needs a replacement.
struct ReplacementCandidates {
    records: Vec<ImportedEvidenceConsumption>,
    binding: ControlWorkBinding,
    measured: MeasuredDestination,
    now: chrono::DateTime<chrono::Utc>,
}

impl SelectedUses {
    pub(crate) fn has_replacement_on(
        &self,
        connection: &Connection,
        included: &[ObjectId],
        matches: impl Fn(&ImportedEvidenceConsumption) -> Result<bool>,
    ) -> Result<bool> {
        // The seal retains this order. Pick the first structurally eligible
        // import, then qualify that exact producer without switching on conflict.
        for id in included {
            let locate = |records: &[ImportedEvidenceConsumption]| {
                records
                    .binary_search_by(|record| record.request.consumption.cmp(id))
                    .ok()
            };
            if let Some(index) = locate(&self.current_verifications) {
                if matches(&self.current_verifications[index])? {
                    return Ok(true);
                }
                continue;
            }
            let Some(candidates) = &self.replacements else {
                continue;
            };
            let Some(index) = locate(&candidates.records) else {
                continue;
            };
            let record = &candidates.records[index];
            if matches(record)?
                && super::destination_current_on(
                    connection,
                    record,
                    &candidates.binding,
                    &candidates.measured,
                    true,
                )?
            {
                current_on(
                    connection,
                    record,
                    &candidates.binding,
                    &candidates.measured,
                    candidates.now,
                    true,
                )?;
                return Ok(true);
            }
        }
        Ok(false)
    }
}

pub(crate) struct SelectedAcceptance {
    pub results: Vec<AcceptanceResult>,
}

fn selected_records_on(
    connection: &Connection,
    work: WorkId,
    run: WorkRunId,
    citations: &[ObjectId],
    include_satisfied: bool,
) -> Result<Vec<ImportedEvidenceConsumption>> {
    let mut ids = citations.to_vec();
    if include_satisfied {
        let mut statement = connection.prepare(
            "SELECT evidence_id FROM work_run_obligations
             WHERE run_id=?1 AND state='satisfied' AND evidence_id IS NOT NULL",
        )?;
        for row in statement.query_map([run.0.to_string()], |row| row.get::<_, String>(0))? {
            ids.push(super::super::stored_id(row?).map_err(store_error)?);
        }
    }
    ids.sort();
    ids.dedup();
    let mut records = Vec::new();
    for id in ids {
        if object_on(connection, &id)?.is_some_and(|(kind, _)| kind == CONSUMPTION_KIND) {
            let record = load_on(connection, &id)?;
            if record.request.binding.work_id != work || record.request.binding.run_id != run {
                return Err(invalid("selected imported use belongs to another run"));
            }
            let native: bool = connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM work_run_evidence WHERE evidence_id=?1 AND run_id=?2 AND evidence_kind='imported')",
                params![id.as_str(),run.0.to_string()], |row| row.get(0),
            )?;
            if !native {
                return Err(invalid("foreign consumption is inert, not a local use"));
            }
            records.push(record);
        }
    }
    Ok(records)
}

pub(crate) fn measure_selected_on(
    connection: &Connection,
    work: WorkId,
    run: WorkRunId,
    citations: &[ObjectId],
    include_satisfied: bool,
    currency: &LiveCurrency,
) -> Result<Option<LiveUses>> {
    // Capture the database selection together. Source-owner I/O must run only
    // after this snapshot ends; measurement requires an autocommit connection.
    let captured = crate::storage::work::query::on_one_snapshot(connection, |connection| {
        let records = selected_records_on(connection, work, run, citations, include_satisfied)?;
        let Some(first) = records.first() else {
            return Ok(None);
        };
        let binding = if include_satisfied {
            let item = crate::storage::work::query::load_work_item(connection, work)?;
            let current_run = crate::storage::work::query::load_work_run(connection, run)?;
            let claim = crate::storage::work::query::load_work_claim_optional(connection, run)?
                .ok_or_else(|| invalid("imported use requires a current claim"))?;
            ControlWorkBinding {
                root_execution_id: current_run.root_execution_id,
                work_id: work,
                run_id: run,
                work_revision: item.revision,
                claim_id: claim.claim_id,
                claim_fence: claim.fence,
            }
        } else {
            first.request.binding.clone()
        };
        let root = crate::storage::work::feeds::latest_named_root_binding_on(
            connection,
            run,
            binding.claim_id,
            i64::MAX,
        )?;
        let bound = root
            .is_some_and(|(_, _, event)| event.kind == crate::domain::NamedRootBindingKind::Bound);
        Ok(Some((records, bound.then_some(binding))))
    })?;
    let Some((records, binding)) = captured else {
        return Ok(None);
    };
    let measured = binding
        .as_ref()
        .map(|binding| {
            measure_binding_destination_reusing(connection, binding, Some(currency))
                .map_err(store_error)
        })
        .transpose();
    settle_measured_destination(measured, records)
}

fn settle_measured_destination(
    measured: Result<Option<MeasuredDestination>>,
    records: Vec<ImportedEvidenceConsumption>,
) -> Result<Option<LiveUses>> {
    match measured {
        Err(error) if crate::storage::is_expired_phase_error(&error) => Err(error),
        other => Ok(Some(LiveUses {
            measured: other,
            records,
        })),
    }
}

/// Recheck selection completeness at the caller's writer snapshot, including
/// an initially empty selection, before qualifying any captured use.
pub(crate) fn reselect_on(
    connection: &Connection,
    work: WorkId,
    run: WorkRunId,
    citations: &[ObjectId],
    include_satisfied: bool,
    measured: Option<LiveUses>,
) -> Result<Option<LiveUses>> {
    let records = selected_records_on(connection, work, run, citations, include_satisfied)?;
    let captured = measured
        .as_ref()
        .map_or(&[][..], |uses| uses.records.as_slice());
    if records != captured {
        return Err(invalid(
            "selected imported uses changed; read the current evidence and retry",
        ));
    }
    Ok(measured)
}

/// Evidence supplying current obligation credit for the native evaluation.
fn obligation_evidence_on(
    connection: &Connection,
    binding: &ControlWorkBinding,
) -> Result<std::collections::BTreeSet<ObjectId>> {
    use crate::storage::work::completion::{
        binding_obligation, load_complete_work_obligation_records_on,
    };
    let item = crate::storage::work::query::load_work_item(connection, binding.work_id)?;
    let records = load_complete_work_obligation_records_on(connection, binding.run_id)?;
    let bound = item
        .acceptance_bindings
        .iter()
        .filter_map(|binding| binding_obligation(&records, binding));
    let stock = records
        .iter()
        .filter(|r| crate::control::acceptance_binding_criterion(&r.obligation.rule).is_none());
    Ok(stock
        .chain(bound)
        .filter_map(|record| match &record.resolution.as_ref()?.resolution {
            crate::domain::WorkObligationResolution::Satisfied { evidence, .. } => {
                Some(evidence.clone())
            }
            _ => None,
        })
        .collect())
}

impl LiveUses {
    pub(crate) fn has_selected_acceptance(&self, selected: &[ObjectId]) -> bool {
        self.records.iter().any(|record| {
            matches!(record.proof, ConsumedProof::Acceptance { .. })
                && selected.contains(&record.request.consumption)
        })
    }

    pub(crate) fn validate_on(
        self,
        connection: &Connection,
        binding: &ControlWorkBinding,
        selected: &[ObjectId],
        declared: Option<&crate::source::SourceId>,
        now: chrono::DateTime<chrono::Utc>,
        selection: ProofSelection<'_>,
    ) -> Result<SelectedUses> {
        let mut selected_uses = SelectedUses::default();
        let mut credit = Vec::new();
        let mut replacements = Vec::new();
        let obligation_evidence = if matches!(selection, ProofSelection::EvaluatedCompletion(_))
            && !self.records.is_empty()
        {
            obligation_evidence_on(connection, binding)?
        } else {
            std::collections::BTreeSet::new()
        };
        for record in self.records {
            let id = &record.request.consumption;
            let verification = matches!(record.proof, ConsumedProof::Verification { .. });
            let cited = match selection {
                ProofSelection::EvaluatedCompletion(results) => {
                    results.iter().any(|result| result.evidence.contains(id))
                }
                _ => selected.contains(id),
            };
            // Default done retains all run evidence. For native evaluated work,
            // only the verdict citations and satisfied obligations use verification credit.
            if matches!(selection, ProofSelection::EvaluatedCompletion(_))
                && !cited
                && !obligation_evidence.contains(id)
            {
                if verification && selected.contains(id) {
                    replacements.push(record);
                }
                continue;
            }
            let use_contract_basis =
                !matches!(selection, ProofSelection::Completion) && (verification || cited);
            credit.push((record, cited, use_contract_basis));
        }
        if credit.is_empty() {
            return Ok(selected_uses);
        }
        // Measurement precedes the writer. Its result governs only the proof
        // that contributes credit at the writer's snapshot.
        let measured = self.measured?;
        for (record, explicitly_selected, use_contract_basis) in credit {
            let current = match measured.as_ref() {
                Some(measured) => super::destination_current_on(
                    connection,
                    &record,
                    binding,
                    measured,
                    use_contract_basis,
                )?,
                None => false,
            };
            // The binding writer will qualify the later check. A conflicting
            // original cannot supply a verdict, stock obligation or replacement.
            if let ConsumedProof::Verification {
                execution: Some(key),
                ..
            } = &record.proof
                && super::super::verification::union_on(connection, key)
                    .map_err(store_error)?
                    .conflicted
            {
                if !explicitly_selected
                    && matches!(selection, ProofSelection::EvaluatedCompletion(_))
                    && crate::storage::work::completion::bound_import_superseded_on(
                        connection,
                        binding,
                        &record.request.consumption,
                    )?
                {
                    if !current {
                        selected_uses
                            .retired_imports
                            .push(record.request.consumption.clone());
                    }
                    continue;
                }
                return Err(invalid("imported verification terminal facts conflict"));
            }
            if !explicitly_selected && !current {
                if matches!(record.proof, ConsumedProof::Acceptance { .. }) {
                    super::super::acceptance::validate_retirement_on(connection, &record)
                        .map_err(store_error)?;
                }
                selected_uses
                    .retired_imports
                    .push(record.request.consumption.clone());
                continue;
            }
            let measured = measured
                .as_ref()
                .ok_or_else(|| invalid("selected imported use has no current named root"))?;
            if declared.is_some_and(|declared| declared != &measured.source) {
                return Err(invalid(
                    "completion declaration differs from its imported proof source",
                ));
            }
            let results = current_on(
                connection,
                &record,
                binding,
                measured,
                now,
                use_contract_basis,
            )?;

            if let Some(mut results) = results
                && explicitly_selected
                && matches!(selection, ProofSelection::Completion)
            {
                if selected_uses.acceptance.is_some() {
                    return Err(invalid("select only one imported acceptance proof"));
                }
                for result in &mut results {
                    result.evidence = vec![record.request.consumption.clone()];
                }
                selected_uses.acceptance = Some(SelectedAcceptance { results });
            }
            if matches!(record.proof, ConsumedProof::Verification { .. }) {
                selected_uses.current_verifications.push(record);
            }
        }
        if !selected_uses.retired_imports.is_empty()
            && !replacements.is_empty()
            && let Some(measured) = measured
            && declared.is_none_or(|source| source == &measured.source)
        {
            selected_uses.replacements = Some(ReplacementCandidates {
                records: replacements,
                binding: binding.clone(),
                measured,
                now,
            });
        }
        Ok(selected_uses)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::{
        StoreError, WorkWriterAdmissionPhase, WorkWriterAdmissionReason,
        operation_deadline::{OperationDeadlineScope, advance_test_clock, with_test_clock},
    };
    use std::time::Duration;

    #[test]
    fn expired_destination_busy_surfaces_for_source_read_mapping() {
        let busy_recovery = || {
            StoreError::Sqlite(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error {
                    code: rusqlite::ErrorCode::DatabaseBusy,
                    extended_code: rusqlite::ffi::SQLITE_BUSY_RECOVERY,
                },
                Some("database is locked (recovery)".into()),
            ))
        };
        with_test_clock(|_| {
            let deadline = Duration::from_secs(6);
            let scope = OperationDeadlineScope::lasting(deadline);
            // Before expiry, measurement errors stay deferred inside LiveUses.
            let deferred = settle_measured_destination(Err(busy_recovery()), Vec::new())
                .expect("non-expired busy error stays deferred");
            assert!(deferred.expect("some live uses").measured.is_err());

            // Once expired, a transient busy error surfaces directly so the
            // caller's SourceRead mapper preserves SQLITE_BUSY_RECOVERY.
            advance_test_clock(deadline + Duration::from_millis(250));
            let surfaced = settle_measured_destination(Err(busy_recovery()), Vec::new())
                .err()
                .expect("expired busy error must surface");
            let mapped = crate::storage::map_expired_phase_error(
                WorkWriterAdmissionPhase::SourceRead,
                surfaced,
            );
            assert!(
                matches!(
                    &mapped,
                    StoreError::WorkWriterAdmissionRefused {
                        reason: WorkWriterAdmissionReason::BusyBudgetExhausted,
                        phase: WorkWriterAdmissionPhase::SourceRead,
                        elapsed_ms: 6_250,
                        budget_ms: 6_000,
                        sqlite_primary_code: Some(rusqlite::ffi::SQLITE_BUSY),
                        sqlite_extended_code: Some(rusqlite::ffi::SQLITE_BUSY_RECOVERY),
                        ..
                    }
                ),
                "{mapped:?}"
            );
            // Non-busy measurement errors remain deferred even after expiry.
            let non_busy = settle_measured_destination(Err(invalid("no named root")), Vec::new())
                .expect("non-busy error stays deferred");
            assert!(non_busy.expect("some live uses").measured.is_err());
            drop(scope);

            // SQLITE_PROTOCOL (15) also stays deferred before expiry and
            // surfaces once expired so SourceRead preserves primary/extended 15.
            let protocol = || {
                StoreError::Sqlite(rusqlite::Error::SqliteFailure(
                    rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_PROTOCOL),
                    Some("locking protocol".into()),
                ))
            };
            let _fresh_scope = OperationDeadlineScope::lasting(deadline);
            let deferred_protocol = settle_measured_destination(Err(protocol()), Vec::new())
                .expect("non-expired protocol error stays deferred");
            assert!(deferred_protocol.expect("some live uses").measured.is_err());

            advance_test_clock(deadline + Duration::from_millis(250));
            let surfaced_protocol = settle_measured_destination(Err(protocol()), Vec::new())
                .err()
                .expect("expired protocol error must surface");
            let mapped_protocol = crate::storage::map_expired_phase_error(
                WorkWriterAdmissionPhase::SourceRead,
                surfaced_protocol,
            );
            assert!(
                matches!(
                    &mapped_protocol,
                    StoreError::WorkWriterAdmissionRefused {
                        reason: WorkWriterAdmissionReason::BusyBudgetExhausted,
                        phase: WorkWriterAdmissionPhase::SourceRead,
                        elapsed_ms: 6_250,
                        budget_ms: 6_000,
                        sqlite_primary_code: Some(rusqlite::ffi::SQLITE_PROTOCOL),
                        sqlite_extended_code: Some(rusqlite::ffi::SQLITE_PROTOCOL),
                        ..
                    }
                ),
                "{mapped_protocol:?}"
            );
        });
    }
}
