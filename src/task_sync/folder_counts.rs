//! Per-phase observations for the ordinary folder exchange fixture.

use std::cell::RefCell;

use serde::Deserialize;

use crate::WorkId;

#[derive(Debug, Default)]
pub(crate) struct Visits {
    pub(crate) decoded: Vec<WorkId>,
    pub(crate) edges_examined: Vec<WorkId>,
    pub(crate) validated: Vec<WorkId>,
}

thread_local! {
    static PHASE: RefCell<Option<Visits>> = const { RefCell::new(None) };
}

pub(crate) fn start() {
    PHASE.set(Some(Visits::default()));
}

pub(crate) fn finish() -> Visits {
    PHASE.take().expect("measurement started")
}

fn record(visit: impl FnOnce(&mut Visits)) {
    PHASE.with_borrow_mut(|phase| {
        if let Some(visits) = phase {
            visit(visits);
        }
    });
}

// Count every typed task, including documents nested in retained SQLite
// records. The fixture uses valid documents, each with exactly one id.
pub(super) fn document_id<'de, D: serde::Deserializer<'de>>(d: D) -> Result<WorkId, D::Error> {
    let id = WorkId::deserialize(d)?;
    record(|visits| visits.decoded.push(id));
    Ok(id)
}

pub(crate) fn examine_edges(id: WorkId) {
    record(|visits| visits.edges_examined.push(id));
}

pub(crate) fn validate_node(id: WorkId) {
    record(|visits| visits.validated.push(id));
}
