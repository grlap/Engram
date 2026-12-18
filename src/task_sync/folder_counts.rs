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

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct GitVisits {
    pub(crate) task_entries: usize,
    pub(crate) object_metadata: usize,
}

thread_local! {
    static GIT_COUNTS: RefCell<Option<[GitVisits; 2]>> = const { RefCell::new(None) };
    static GIT_PHASE: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

pub(crate) fn start_git() {
    GIT_COUNTS.set(Some([GitVisits::default(); 2]));
}

pub(crate) fn finish_git() -> [GitVisits; 2] {
    GIT_COUNTS.take().expect("Git measurement started")
}

pub(crate) struct GitPhase(Option<usize>);

impl GitPhase {
    pub(crate) fn preparation() -> Self {
        Self(GIT_PHASE.replace(Some(0)))
    }

    pub(crate) fn admission() -> Self {
        Self(GIT_PHASE.replace(Some(1)))
    }
}

impl Drop for GitPhase {
    fn drop(&mut self) {
        GIT_PHASE.set(self.0);
    }
}

fn record_git(visit: impl FnOnce(&mut GitVisits)) {
    GIT_PHASE.with(|phase| {
        if let Some(index) = phase.get() {
            GIT_COUNTS.with_borrow_mut(|counts| {
                if let Some(counts) = counts {
                    visit(&mut counts[index]);
                }
            });
        }
    });
}

pub(crate) fn git_task_entry() {
    record_git(|visits| visits.task_entries += 1);
}

pub(crate) fn git_object_metadata(count: usize) {
    record_git(|visits| visits.object_metadata += count);
}

pub(crate) fn git_batch_metadata(input: &[u8]) {
    record_git(|visits| {
        visits.object_metadata += input.split_inclusive(|&byte| byte == b'\n').count();
    });
}
