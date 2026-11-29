//! Managed delta import, replay and recovery with unrelated history.

use super::*;
use crate::task_sync::{retention::audit::journal, setup::DIRECTORY_LISTINGS};

fn changes(
    tree: &crate::task_sync::TaskTree,
) -> BTreeMap<crate::WorkId, Option<crate::task_sync::TaskDocument>> {
    let mut result = BTreeMap::new();
    for task in &tree.tasks[..5] {
        let mut task = task.clone();
        task.title.push_str(" edited");
        result.insert(task.id, Some(task));
    }
    result.insert(tree.tasks[5].id, None);
    let mut added = tree.tasks[6].clone();
    added.id = crate::WorkId::new();
    added.title = "Incoming addition".into();
    result.insert(added.id, Some(added));
    result
}

fn reset() {
    MEMBER_DECODES.with(|count| count.set(0));
    DIRECTORY_LISTINGS.with(|count| count.set((0, 0)));
}

#[test]
fn managed_delta_replay_and_recovery_skip_unrelated_history() {
    let tree = independent_tree(7);
    let mut f = Fixture::with_store_changes_mode(
        &tree,
        |_, tree| changes(tree),
        |_, _| {},
        |_, _, _| {},
        true,
    );
    let first = f.apply().unwrap();
    assert!(
        journal::observe(&f.input.binding.repository.git_directory)
            .unwrap()
            .unwrap()
            .writes
            .is_empty()
    );
    reset();
    let repeated = f.apply().unwrap();
    assert_eq!(repeated, first);
    assert_eq!(MEMBER_DECODES.with(std::cell::Cell::get), 0);
    assert_eq!(DIRECTORY_LISTINGS.with(std::cell::Cell::get), (0, 0));
    reset();
    f.store
        .recover_task_sync_delta_import(&f.input.binding_id, &f.input.intent)
        .unwrap();
    let recovery_cost = DIRECTORY_LISTINGS.with(std::cell::Cell::get);
    // Recovery skips the unrelated file, while a full audit detects it.
    let commits = f
        .input
        .binding
        .repository
        .git_directory
        .join("engram-task-sync-commits");
    std::fs::write(
        commits.join(format!("{}.json", uuid::Uuid::new_v4())),
        b"unrelated partial selection",
    )
    .unwrap();
    reset();
    f.store
        .recover_task_sync_delta_import(&f.input.binding_id, &f.input.intent)
        .unwrap();
    assert_eq!(DIRECTORY_LISTINGS.with(std::cell::Cell::get), recovery_cost);
    assert!(retention::inventory(&f.input.binding.repository.git_directory).is_err());
}
