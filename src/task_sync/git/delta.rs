//! Read selected Git blobs between exact commits; graph admission stays with the caller.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
    path::{Component, Path},
    time::{Duration, Instant},
};

use crate::{
    ProjectId, WorkId,
    storage::{FolderSource, StoreError},
    task_sync::{
        self, TaskDocument, TaskSyncRefusal,
        directory::{self, FolderBasis},
        memories::{Head, KeyHistory, directory as memory_directory},
    },
};
use anyhow::{Context, Result, bail, ensure};
use sha2::Digest;

mod verified;
mod written;

#[cfg(test)]
pub(crate) use verified::with_choice_batch_chunk_limit;
pub use verified::{
    ChangedTask, VerifiedTaskDelta, read_rooted_task_diff, read_tasks_at, read_verified_task_delta,
};
pub(crate) use verified::{
    ChoiceAcceptanceSummary, ImportTaskSelection, ResolutionMergeTasks,
    read_choice_acceptance_batch_until, read_choice_tasks_at, read_import_task_selection,
    read_resolution_merge_tasks, read_resolution_task_proof_at, read_tasks_with_sizes_at,
};
pub(crate) use verified::{
    FolderTaskSelection, GitTaskConflict, absent_task_ids, read_folder_task_delta,
    read_unmerged_task_text_in_env, require_sole_parent,
};
pub(crate) use written::read_legacy_writes;

const BOUND: Duration = crate::operation_time::MINIMUM;
pub(super) const MAX_DELTA_BYTES: usize = 128 * 1024 * 1024;
// The largest raw diff listing a delta between two admitted folders can
// produce: every task path on both sides, each record well under 512 bytes
// with the longest object ids, plus the tree entries.
use super::query::MAX_LISTING_BYTES;

pub(crate) type TaskLink = (&'static str, WorkId);
pub(crate) type TaskLinks = BTreeMap<WorkId, Vec<TaskLink>>;

pub(crate) fn task_links(task: &TaskDocument) -> Vec<TaskLink> {
    task.parent_id
        .map(|id| ("parent", id))
        .into_iter()
        .chain(task.prerequisites.iter().map(|&id| ("prerequisite", id)))
        .chain(task.superseded_by.map(|id| ("replacement", id)))
        .collect()
}

/// Serve the caller's directed walk on demand from one admitted tree.
/// Admission has checked file modes. Every removal is an endpoint, so a
/// missing intermediate must fail closed.
pub(crate) fn with_task_links<T: Send + 'static>(
    repo: &Path,
    project: &ProjectId,
    commit: &str,
    walk: impl FnOnce(&mut dyn FnMut(WorkId) -> Result<Vec<TaskLink>>) -> Result<T> + Send + 'static,
) -> Result<T> {
    use std::io::{BufRead, BufReader, Read, Write};

    let reader = Reader::new(repo, project)?;
    let tree = reader.commit_tree(commit, "admitted task graph")?;
    let bound = reader.batch_time(&["cat-file", "--batch"])?;
    let batch = super::query::batch_task_paths(repo, bound, move |mut input, output| {
        let mut stream = BufReader::new(output);
        let mut reads = 0;
        let mut remaining = MAX_DELTA_BYTES;
        let result = walk(&mut |id| {
            reads += 1;
            if reads > directory::MAX_TASKS {
                return Err(TaskSyncRefusal::DestinationTreeLimit
                    .invalid("task graph exceeds folder count limit")
                    .into());
            }
            let path = format!(".engram/tasks/{}.json", id.0);
            writeln!(input, "{tree}:{path}")?;
            let mut header = String::new();
            stream.by_ref().take(64).read_line(&mut header)?;
            let size = header
                .strip_prefix("blob ")
                .and_then(|s| s.strip_suffix('\n'))
                .and_then(|s| s.parse::<usize>().ok())
                .ok_or_else(|| malformed_batch(&path))?;
            if size as u64 > directory::MAX_FILE_BYTES {
                return Err(TaskSyncRefusal::DestinationFileLimit
                    .invalid(format!("linked task {path} exceeds the file limit"))
                    .into());
            }
            remaining = remaining.checked_sub(size).ok_or_else(|| {
                TaskSyncRefusal::DestinationTreeLimit
                    .invalid("linked tasks exceed folder byte limit")
            })?;
            let mut bytes = vec![0; size + 1];
            stream.read_exact(&mut bytes)?;
            if bytes.pop() != Some(b'\n') {
                return Err(malformed_batch(&path).into());
            }
            Ok(task_links(&verified::document(&bytes, id)?))
        })?;
        drop(input);
        ensure!(
            stream.fill_buf()?.is_empty(),
            "unexpected extra Git batch output"
        );
        Ok((result, reads))
    })?;
    #[cfg(test)]
    task_sync::folder_counts::git_object_metadata(batch.1);
    Ok(batch.0)
}

/// Reject an edited shared revision before a resolved commit is imported.
pub(crate) fn require_immutable_memory_revisions(
    repository: &Path,
    project: &ProjectId,
    fetched: &str,
    local: &str,
) -> Result<()> {
    let reader = Reader::new(repository, project)?;
    memory_publication_changes(&reader, fetched, local)?;
    Ok(())
}

fn memory_publication_changes(
    reader: &Reader<'_>,
    fetched: &str,
    outgoing: &str,
) -> Result<Vec<Change>> {
    task_sync::ledger::oid(fetched)?;
    task_sync::ledger::oid(outgoing)?;
    let raw = reader.listing(&[
        "diff-tree",
        "-r",
        "--raw",
        "-z",
        "--no-commit-id",
        "--no-renames",
        "--no-abbrev",
        "--diff-filter=a",
        fetched,
        outgoing,
        "--",
        ".engram/memories",
    ])?;
    let changes = parse_changes(&raw)?;
    for change in &changes {
        if change.status == "M" && !change.path.ends_with("/head.json") {
            bail!(
                "the local data commit changes the immutable memory revision {} from {fetched}. Restore its committed bytes before syncing",
                change.path
            );
        }
    }
    Ok(changes)
}

#[derive(Clone, Copy)]
enum TombstoneTransitionPolicy<'a> {
    /// Strict endpoint check: never allow changing a committed tombstone.
    Strict,
    /// Direct two-parent merge check: allow replacing `local_parent`'s
    /// tombstone with `incoming_parent`'s exact tombstone.
    DirectMergeParent(&'a str),
    /// Ancestor-to-descendant fast-forward history check: allow a tombstone
    /// replacement only when the exact two-parent merge history in
    /// `older..newer` proves every commit touching that key's `head.json`
    /// preserved a `Head::Tombstone` adopted from a parent not strictly
    /// ancestral to `older`.
    VerifiedMergeHistory,
}

/// Check the exact fetched and outgoing commits before ordinary publication.
/// Return the fetched active histories for keys the outgoing commit retires.
pub(crate) fn memory_publication_retirements(
    repository: &Path,
    project: &ProjectId,
    fetched: &str,
    outgoing: &str,
) -> Result<BTreeMap<String, KeyHistory>> {
    memory_publication_retirements_with(
        repository,
        project,
        fetched,
        outgoing,
        TombstoneTransitionPolicy::Strict,
    )
}

/// Check the exact local parent against a 2-parent merge commit while allowing
/// competing permanent retirements (`Tombstone(local)` vs `Tombstone(incoming)`)
/// to reconcile by adopting `incoming_parent`'s exact tombstone. Every other
/// mutation of a local tombstone (resurrection, forged tombstone, or replacing
/// a local tombstone when `incoming_parent` does not hold that exact tombstone)
/// is rejected.
pub(crate) fn memory_merge_local_parent_retirements(
    repository: &Path,
    project: &ProjectId,
    local_parent: &str,
    incoming_parent: &str,
    outgoing: &str,
) -> Result<BTreeMap<String, KeyHistory>> {
    task_sync::ledger::oid(incoming_parent)?;
    memory_publication_retirements_with(
        repository,
        project,
        local_parent,
        outgoing,
        TombstoneTransitionPolicy::DirectMergeParent(incoming_parent),
    )
}

/// Check an ancestor-to-descendant fast-forward (or legacy adoption) transition
/// from `previous_tip` to `incoming`. Preserves strict tombstone immutability
/// for unsupported replacements while admitting a competing-tombstone
/// resolution whose exact two-parent merge transition is verified in
/// `previous_tip..incoming`.
pub(crate) fn memory_fast_forward_retirements(
    repository: &Path,
    project: &ProjectId,
    previous_tip: &str,
    incoming: &str,
) -> Result<BTreeMap<String, KeyHistory>> {
    memory_publication_retirements_with(
        repository,
        project,
        previous_tip,
        incoming,
        TombstoneTransitionPolicy::VerifiedMergeHistory,
    )
}

fn memory_publication_retirements_with(
    repository: &Path,
    project: &ProjectId,
    fetched: &str,
    outgoing: &str,
    tombstone_policy: TombstoneTransitionPolicy<'_>,
) -> Result<BTreeMap<String, KeyHistory>> {
    let reader = Reader::new(repository, project)?;
    let changes = memory_publication_changes(&reader, fetched, outgoing)?;
    let mut heads = Vec::new();
    let mut deleted = Vec::new();
    let mut wanted = Vec::with_capacity(changes.len() * 2);
    for change in &changes {
        let (key, file) = change
            .path
            .strip_prefix(".engram/memories/")
            .and_then(|path| path.split_once('/'))
            .context("invalid memory file path in Git delta")?;
        if file == "head.json" {
            if change.status == "D" {
                bail!(
                    "the outgoing data commit drops memory keys from {fetched}, including {}. Restore the committed memory files before syncing. Use an explicit retirement to remove a shared memory",
                    change.path
                );
            }
            heads.push(key);
            wanted.push((change.old_oid.as_str(), change.path.as_str()));
            wanted.push((change.new_oid.as_str(), change.path.as_str()));
        } else {
            deleted.push((key, file, change));
        }
    }
    wanted.extend(
        deleted
            .iter()
            .map(|(_, _, change)| (change.old_oid.as_str(), change.path.as_str())),
    );
    if wanted.is_empty() {
        return Ok(BTreeMap::new());
    }
    // Both sides have a 128 MiB memory component limit. Read changed heads
    // and fetched revisions removed by the outgoing commit in bounded chunks.
    let bodies = reader.batch(
        &wanted,
        directory::MAX_FILE_BYTES,
        MAX_DELTA_BYTES * 2,
        super::QueryStderrPolicy::RequireEmpty,
        &|refusal| match refusal {
            BatchRefusal::Output | BatchRefusal::Total => {
                anyhow::anyhow!("changed memory files exceed the byte bound")
            }
            BatchRefusal::Missing(path) => {
                anyhow::anyhow!("the Git object of memory file {path} is unavailable")
            }
            BatchRefusal::File(path) => {
                anyhow::anyhow!("memory file {path} exceeds the per-file limit")
            }
        },
    )?;
    admit_memory_publication(
        &reader,
        project,
        fetched,
        outgoing,
        tombstone_policy,
        &heads,
        &deleted,
        bodies,
    )
}

fn read_memory_head_at(
    reader: &Reader<'_>,
    project: &ProjectId,
    commit: &str,
    key: &str,
    blob_cache: &mut BTreeMap<String, Option<Head>>,
) -> Result<Option<Head>> {
    let path = format!(".engram/memories/{key}/head.json");
    let raw = reader.query(&["ls-tree", "-r", "-z", "--long", commit, "--", &path])?;
    let entries = parse_entries(&raw)?;
    let Some(entry) = entries.first().filter(|entry| {
        entries.len() == 1 && entry.name == path && entry.mode == "100644" && entry.kind == "blob"
    }) else {
        return Ok(None);
    };
    if entry
        .size
        .is_none_or(|size| size > directory::MAX_FILE_BYTES)
    {
        return Ok(None);
    }
    if let Some(cached) = blob_cache.get(&entry.oid) {
        return Ok(cached.clone());
    }
    let bodies = reader.batch(
        &[(entry.oid.as_str(), path.as_str())],
        directory::MAX_FILE_BYTES,
        MAX_DELTA_BYTES,
        super::QueryStderrPolicy::RequireEmpty,
        &|refusal| match refusal {
            BatchRefusal::Output | BatchRefusal::Total => {
                anyhow::anyhow!("incoming memory head exceeds the byte bound")
            }
            BatchRefusal::Missing(path) => {
                anyhow::anyhow!("the Git object of memory file {path} is unavailable")
            }
            BatchRefusal::File(path) => {
                anyhow::anyhow!("memory file {path} exceeds the per-file limit")
            }
        },
    )?;
    let Some(bytes) = bodies.first() else {
        return Ok(None);
    };
    let (decoded_project, decoded_head) = memory_directory::decode_head(key, bytes)?;
    let resolved = (&decoded_project == project).then_some(decoded_head);
    blob_cache.insert(entry.oid.clone(), resolved.clone());
    Ok(resolved)
}

const MAX_TOMBSTONE_HISTORY_COMMITS: usize = 256;
const MAX_TOMBSTONE_VERIFY_DEPTH: usize = 16;
const MAX_TOMBSTONE_VERIFY_STEPS: usize = 512;

struct TombstoneVerifyState {
    heads: BTreeMap<String, Option<Head>>,
    blobs: BTreeMap<String, Option<Head>>,
    verified_adoptions: BTreeSet<(String, String)>,
    remaining_steps: usize,
}

impl TombstoneVerifyState {
    fn new() -> Self {
        Self {
            heads: BTreeMap::new(),
            blobs: BTreeMap::new(),
            verified_adoptions: BTreeSet::new(),
            remaining_steps: MAX_TOMBSTONE_VERIFY_STEPS,
        }
    }

    fn consume_step(&mut self) -> bool {
        if let Some(left) = self.remaining_steps.checked_sub(1) {
            self.remaining_steps = left;
            true
        } else {
            false
        }
    }
}

/// List commits in `exclude..tip` in oldest-first topological order whose
/// `.engram/memories/<key>/head.json` actually differs from at least one real
/// commit-object parent (`%P`). Uses `--diff-merges=separate` (immune to
/// `log.diffMerges=combined` config) with `--raw` so unrelated merges that
/// preserve the exact same `head.json` blob as all of their parents produce no
/// output and consume no budget, and reads exact commit-object parents (`%P`)
/// rather than rewritten rev-list `--parents`.
fn changed_memory_head_commits(
    reader: &Reader<'_>,
    project: &ProjectId,
    exclude: &str,
    tip: &str,
    key: &str,
    ancestry_path: bool,
    state: &mut TombstoneVerifyState,
) -> Result<Vec<(String, Vec<String>)>> {
    let range = format!("{exclude}..{tip}");
    let path = format!(".engram/memories/{key}/head.json");
    let mut args = vec![
        "-c",
        "log.follow=false",
        "-c",
        "log.showRoot=true",
        "log",
        "--root",
        "--full-history",
    ];
    if ancestry_path {
        args.push("--ancestry-path");
    }
    args.extend([
        "--topo-order",
        "--reverse",
        "--diff-merges=separate",
        "--no-renames",
        "--no-abbrev",
        "--raw",
        "--format=COMMIT %H %P",
        &range,
        "--",
        &path,
    ]);
    let raw = reader.listing(&args)?;
    let text = std::str::from_utf8(&raw).context("git log output was not UTF-8")?;
    let mut commits = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut current: Option<(String, Vec<String>)> = None;
    let mut commit_raw_oids: Vec<(String, String, String)> = Vec::new();
    for line in text.lines() {
        let line = line.trim_end_matches('\r');
        if let Some(rest) = line.strip_prefix("COMMIT ") {
            let mut parts = rest.split_ascii_whitespace();
            let Some(commit) = parts.next() else {
                current = None;
                continue;
            };
            let parents = parts.map(str::to_owned).collect::<Vec<_>>();
            current = Some((commit.to_owned(), parents));
        } else if let Some(raw_rest) = line.strip_prefix(':')
            && let Some((commit, parents)) = current.take()
            && seen.insert(commit.clone())
        {
            if let Some((meta, raw_path)) = raw_rest.split_once('\t')
                && raw_path == path
            {
                let mut fields = meta.split_ascii_whitespace();
                if let (Some(old_mode), Some(new_mode), Some(old_oid), Some(new_oid)) =
                    (fields.next(), fields.next(), fields.next(), fields.next())
                {
                    if !state.heads.contains_key(&commit) {
                        commit_raw_oids.push((
                            commit.clone(),
                            new_mode.to_owned(),
                            new_oid.to_owned(),
                        ));
                    }
                    if parents.len() == 1 && !state.heads.contains_key(&parents[0]) {
                        commit_raw_oids.push((
                            parents[0].clone(),
                            old_mode.to_owned(),
                            old_oid.to_owned(),
                        ));
                    }
                }
            }
            commits.push((commit, parents));
            if commits.len() > MAX_TOMBSTONE_HISTORY_COMMITS {
                break;
            }
        }
    }
    if commits.len() <= MAX_TOMBSTONE_HISTORY_COMMITS && !commit_raw_oids.is_empty() {
        let mut unique_oids: Vec<String> = Vec::new();
        let mut unique_set: BTreeSet<String> = BTreeSet::new();
        for (_, mode, oid) in &commit_raw_oids {
            if mode == "100644"
                && !oid.bytes().all(|b| b == b'0')
                && !state.blobs.contains_key(oid)
                && task_sync::ledger::oid(oid).is_ok()
                && unique_set.insert(oid.clone())
            {
                unique_oids.push(oid.clone());
            }
        }
        let mut batch_ok = true;
        if !unique_oids.is_empty() {
            let wanted: Vec<(&str, &str)> = unique_oids
                .iter()
                .map(|oid| (oid.as_str(), path.as_str()))
                .collect();
            match reader.batch(
                &wanted,
                directory::MAX_FILE_BYTES,
                MAX_DELTA_BYTES,
                super::QueryStderrPolicy::RequireEmpty,
                &|refusal| match refusal {
                    BatchRefusal::Output | BatchRefusal::Total => {
                        anyhow::anyhow!("incoming memory head exceeds the byte bound")
                    }
                    BatchRefusal::Missing(path) => {
                        anyhow::anyhow!("the Git object of memory file {path} is unavailable")
                    }
                    BatchRefusal::File(path) => {
                        anyhow::anyhow!("memory file {path} exceeds the per-file limit")
                    }
                },
            ) {
                Ok(bodies) if bodies.len() == unique_oids.len() => {
                    for (oid, bytes) in unique_oids.into_iter().zip(bodies) {
                        if let Ok((decoded_project, decoded_head)) =
                            memory_directory::decode_head(key, &bytes)
                        {
                            let resolved = (&decoded_project == project).then_some(decoded_head);
                            state.blobs.insert(oid, resolved);
                        }
                    }
                }
                Ok(_) | Err(_) => {
                    batch_ok = false;
                }
            }
        }
        if batch_ok {
            for (commit, mode, oid) in commit_raw_oids {
                if state.heads.contains_key(&commit) {
                    continue;
                }
                if mode != "100644" || oid.bytes().all(|b| b == b'0') {
                    state.heads.insert(commit, None);
                } else if let Some(cached) = state.blobs.get(&oid) {
                    state.heads.insert(commit, cached.clone());
                }
            }
        }
    }
    Ok(commits)
}

fn cached_memory_head(
    reader: &Reader<'_>,
    project: &ProjectId,
    key: &str,
    commit: &str,
    state: &mut TombstoneVerifyState,
) -> Result<Option<Head>> {
    if let Some(cached) = state.heads.get(commit) {
        return Ok(cached.clone());
    }
    let head = read_memory_head_at(reader, project, commit, key, &mut state.blobs)?;
    state.heads.insert(commit.to_owned(), head.clone());
    Ok(head)
}

#[allow(clippy::too_many_arguments)]
fn verify_tombstone_adoption(
    reader: &Reader<'_>,
    project: &ProjectId,
    key: &str,
    losing_parent: &str,
    adopted_parent: &str,
    losing_head: &Head,
    adopted_head: &Head,
    state: &mut TombstoneVerifyState,
    depth: usize,
) -> Result<bool> {
    if depth >= MAX_TOMBSTONE_VERIFY_DEPTH || losing_head == adopted_head || !state.consume_step() {
        return Ok(false);
    }
    let pair = (losing_parent.to_owned(), adopted_parent.to_owned());
    if state.verified_adoptions.contains(&pair) {
        return Ok(true);
    }
    if cached_memory_head(reader, project, key, adopted_parent, state)?.as_ref()
        != Some(adopted_head)
    {
        return Ok(false);
    }
    let bases = reader.merge_bases(losing_parent, adopted_parent)?;
    if bases.is_empty() {
        return Ok(false);
    }
    for base in &bases {
        let base_head = cached_memory_head(reader, project, key, base, state)?;
        match base_head.as_ref() {
            None | Some(Head::Active { .. }) => {
                // Reject replaying an earlier tombstone that already existed on
                // `losing_parent`'s side since this merge-base (e.g. re-writing
                // byte-identical T_A off an Active base to roll back T_B -> T_A).
                let losing_side = changed_memory_head_commits(
                    reader,
                    project,
                    base,
                    losing_parent,
                    key,
                    false,
                    state,
                )?;
                if losing_side.len() > MAX_TOMBSTONE_HISTORY_COMMITS {
                    return Ok(false);
                }
                for (losing_commit, _) in losing_side {
                    if !state.consume_step() {
                        return Ok(false);
                    }
                    if cached_memory_head(reader, project, key, &losing_commit, state)?.as_ref()
                        == Some(adopted_head)
                    {
                        return Ok(false);
                    }
                }
            }
            Some(Head::Tombstone { .. }) if base_head.as_ref() == Some(losing_head) => {
                // `adopted_parent` descended from a base that already held
                // `losing_head` (e.g. a peer on the losing lineage merging a
                // previously resolved competing-tombstone merge): require the
                // exact fast-forward provenance from `base` to `adopted_parent`.
                if !verify_competing_tombstone_history_inner(
                    reader,
                    project,
                    base,
                    adopted_parent,
                    key,
                    losing_head,
                    adopted_head,
                    state,
                    depth + 1,
                )? {
                    return Ok(false);
                }
            }
            Some(Head::Tombstone { .. }) => {
                // Reject rolling back to a tombstone already held at the
                // merge-base (or any other tombstoned merge-base).
                return Ok(false);
            }
        }
    }
    if !verify_adopted_tombstone_side_commits(
        reader,
        project,
        key,
        losing_parent,
        adopted_parent,
        state,
        depth,
    )? {
        return Ok(false);
    }
    state.verified_adoptions.insert(pair);
    Ok(true)
}

fn verify_adopted_tombstone_side_commits(
    reader: &Reader<'_>,
    project: &ProjectId,
    key: &str,
    losing_parent: &str,
    adopted_parent: &str,
    state: &mut TombstoneVerifyState,
    depth: usize,
) -> Result<bool> {
    let side_commits = changed_memory_head_commits(
        reader,
        project,
        losing_parent,
        adopted_parent,
        key,
        false,
        state,
    )?;
    if side_commits.is_empty() || side_commits.len() > MAX_TOMBSTONE_HISTORY_COMMITS {
        return Ok(false);
    }
    for (commit, parents) in side_commits {
        if !state.consume_step() {
            return Ok(false);
        }
        let commit_head = cached_memory_head(reader, project, key, &commit, state)?;
        match parents.as_slice() {
            [only_parent] => {
                let parent_head = cached_memory_head(reader, project, key, only_parent, state)?;
                if matches!(parent_head, Some(Head::Tombstone { .. })) && commit_head != parent_head
                {
                    return Ok(false);
                }
            }
            [parent0, parent1] => {
                let head0 = cached_memory_head(reader, project, key, parent0, state)?;
                let head1 = cached_memory_head(reader, project, key, parent1, state)?;
                let tomb0 = matches!(head0, Some(Head::Tombstone { .. }));
                let tomb1 = matches!(head1, Some(Head::Tombstone { .. }));
                if tomb0 || tomb1 {
                    let Some(ref merged_tomb) = commit_head else {
                        return Ok(false);
                    };
                    if !matches!(merged_tomb, Head::Tombstone { .. }) {
                        return Ok(false);
                    }
                    if commit_head != head0 && commit_head != head1 {
                        return Ok(false);
                    }
                    if tomb0 && tomb1 && head0 != head1 {
                        let (side_losing, side_adopted, side_losing_head) =
                            if head0.as_ref() == Some(merged_tomb) {
                                (parent1.as_str(), parent0.as_str(), head1.as_ref())
                            } else {
                                (parent0.as_str(), parent1.as_str(), head0.as_ref())
                            };
                        let Some(side_losing_head) = side_losing_head else {
                            return Ok(false);
                        };
                        if !verify_tombstone_adoption(
                            reader,
                            project,
                            key,
                            side_losing,
                            side_adopted,
                            side_losing_head,
                            merged_tomb,
                            state,
                            depth + 1,
                        )? {
                            return Ok(false);
                        }
                    }
                }
            }
            _ => {
                // Refuse root commits creating a tombstone or octopus merges
                // touching `head.json` whenever the commit or any parent holds
                // a tombstone (preventing octopus-merge resurrections as well).
                if matches!(commit_head, Some(Head::Tombstone { .. })) {
                    return Ok(false);
                }
                for parent in &parents {
                    if matches!(
                        cached_memory_head(reader, project, key, parent, state)?,
                        Some(Head::Tombstone { .. })
                    ) {
                        return Ok(false);
                    }
                }
            }
        }
    }
    Ok(true)
}

fn verify_competing_tombstone_history(
    reader: &Reader<'_>,
    project: &ProjectId,
    older: &str,
    newer: &str,
    key: &str,
    prior: &Head,
    expected_next: &Head,
) -> Result<bool> {
    let mut state = TombstoneVerifyState::new();
    verify_competing_tombstone_history_inner(
        reader,
        project,
        older,
        newer,
        key,
        prior,
        expected_next,
        &mut state,
        0,
    )
}

#[allow(clippy::too_many_arguments)]
fn verify_competing_tombstone_history_inner(
    reader: &Reader<'_>,
    project: &ProjectId,
    older: &str,
    newer: &str,
    key: &str,
    prior: &Head,
    expected_next: &Head,
    state: &mut TombstoneVerifyState,
    depth: usize,
) -> Result<bool> {
    if depth >= MAX_TOMBSTONE_VERIFY_DEPTH
        || older == newer
        || !state.consume_step()
        || !reader.is_ancestor(older, newer)?
    {
        return Ok(false);
    }
    let commits = changed_memory_head_commits(reader, project, older, newer, key, true, state)?;
    if commits.is_empty() || commits.len() > MAX_TOMBSTONE_HISTORY_COMMITS {
        return Ok(false);
    }
    state.heads.insert(older.to_owned(), Some(prior.clone()));
    // Record `(commit_oid, tombstone)` for `older` and every `older`-lineage
    // parent examined along the oldest-first topological walk; rollback checks
    // match only entries that are actual ancestors of each merge's losing
    // parent, so successive valid adoptions (A -> B -> C) and parallel merges
    // never poison earlier merges.
    let mut older_lineage_heads: Vec<(String, Head)> = vec![(older.to_owned(), prior.clone())];
    let mut saw_expected_next = false;
    for (commit, parents) in commits {
        if !state.consume_step() {
            return Ok(false);
        }
        let Some(commit_head) = cached_memory_head(reader, project, key, &commit, state)? else {
            return Ok(false);
        };
        if !matches!(commit_head, Head::Tombstone { .. }) {
            return Ok(false);
        }
        if &commit_head == expected_next {
            saw_expected_next = true;
        }
        match parents.as_slice() {
            [only_parent] => {
                // Allow a formatting-only single-parent edit whose decoded
                // `Head::Tombstone` is identical to its sole parent's head,
                // while rejecting any deletion, resurrection, or semantic rewrite.
                let parent_head = cached_memory_head(reader, project, key, only_parent, state)?;
                if parent_head.as_ref() != Some(&commit_head) {
                    return Ok(false);
                }
            }
            [parent0, parent1] => {
                let head0 = cached_memory_head(reader, project, key, parent0, state)?;
                let head1 = cached_memory_head(reader, project, key, parent1, state)?;
                let on_older0 = parent0 == older || reader.is_ancestor(older, parent0)?;
                let on_older1 = parent1 == older || reader.is_ancestor(older, parent1)?;
                if !on_older0 && !on_older1 {
                    return Ok(false);
                }
                if on_older0 {
                    let Some(ref h0) = head0 else {
                        return Ok(false);
                    };
                    if !matches!(h0, Head::Tombstone { .. }) {
                        return Ok(false);
                    }
                    if !older_lineage_heads.iter().any(|(oid, _)| oid == parent0) {
                        older_lineage_heads.push((parent0.clone(), h0.clone()));
                    }
                }
                if on_older1 {
                    let Some(ref h1) = head1 else {
                        return Ok(false);
                    };
                    if !matches!(h1, Head::Tombstone { .. }) {
                        return Ok(false);
                    }
                    if !older_lineage_heads.iter().any(|(oid, _)| oid == parent1) {
                        older_lineage_heads.push((parent1.clone(), h1.clone()));
                    }
                }
                let tomb0 = matches!(head0, Some(Head::Tombstone { .. }));
                let tomb1 = matches!(head1, Some(Head::Tombstone { .. }));
                // Whenever two parents carry differing tombstones—even when
                // BOTH descend from `older`—identify the losing parent and run
                // the shared adoption provenance proof so an intermediate
                // rollback between two `older`-lineage branches is rejected.
                if tomb0 && tomb1 && head0 != head1 {
                    let (losing_parent, adopted_parent, losing_head) =
                        if head1.as_ref() == Some(&commit_head) {
                            (parent0.as_str(), parent1.as_str(), head0.as_ref())
                        } else if head0.as_ref() == Some(&commit_head) {
                            (parent1.as_str(), parent0.as_str(), head1.as_ref())
                        } else {
                            return Ok(false);
                        };
                    let Some(losing_head) = losing_head else {
                        return Ok(false);
                    };
                    for (anc_oid, anc_head) in &older_lineage_heads {
                        if anc_head == &commit_head
                            && (anc_oid == losing_parent
                                || reader.is_ancestor(anc_oid, losing_parent)?)
                        {
                            return Ok(false);
                        }
                    }
                    if !verify_tombstone_adoption(
                        reader,
                        project,
                        key,
                        losing_parent,
                        adopted_parent,
                        losing_head,
                        &commit_head,
                        state,
                        depth,
                    )? {
                        return Ok(false);
                    }
                } else {
                    let preserved_from_older_lineage = (on_older0
                        && head0.as_ref() == Some(&commit_head))
                        || (on_older1 && head1.as_ref() == Some(&commit_head));
                    if !preserved_from_older_lineage {
                        return Ok(false);
                    }
                }
            }
            _ => return Ok(false),
        }
    }
    Ok(saw_expected_next)
}

#[allow(clippy::too_many_arguments)]
fn admit_memory_publication(
    reader: &Reader<'_>,
    project: &ProjectId,
    fetched: &str,
    outgoing: &str,
    tombstone_policy: TombstoneTransitionPolicy<'_>,
    heads: &[&str],
    deleted: &[(&str, &str, &Change)],
    mut bodies: Vec<Vec<u8>>,
) -> Result<BTreeMap<String, KeyHistory>> {
    let mut revisions: BTreeMap<_, BTreeMap<_, _>> = BTreeMap::new();
    for ((key, file, _), bytes) in deleted.iter().zip(bodies.drain(heads.len() * 2..)) {
        revisions
            .entry(*key)
            .or_default()
            .insert((*file).to_owned(), bytes);
    }
    let mut retired = BTreeMap::new();
    for (key, [prior_bytes, next_bytes]) in heads.iter().copied().zip(bodies.as_chunks::<2>().0) {
        let (prior_project, prior) = memory_directory::decode_head(key, prior_bytes)?;
        let (next_project, next) = memory_directory::decode_head(key, next_bytes)?;
        ensure!(
            &prior_project == project && &next_project == project,
            "memory head belongs to another project"
        );
        match (&prior, &next) {
            (Head::Tombstone { .. }, Head::Tombstone { .. }) if prior != next => {
                let transition_admitted = match tombstone_policy {
                    TombstoneTransitionPolicy::Strict => false,
                    TombstoneTransitionPolicy::DirectMergeParent(incoming_parent) => {
                        let mut state = TombstoneVerifyState::new();
                        state.heads.insert(fetched.to_owned(), Some(prior.clone()));
                        verify_tombstone_adoption(
                            reader,
                            project,
                            key,
                            fetched,
                            incoming_parent,
                            &prior,
                            &next,
                            &mut state,
                            0,
                        )?
                    }
                    TombstoneTransitionPolicy::VerifiedMergeHistory => {
                        verify_competing_tombstone_history(
                            reader, project, fetched, outgoing, key, &prior, &next,
                        )?
                    }
                };
                if !transition_admitted {
                    bail!(
                        "the outgoing data commit changes the permanent retirement of memory `{key}` from {fetched}. Restore its committed tombstone before syncing"
                    );
                }
            }
            (Head::Tombstone { .. }, _) if prior != next => bail!(
                "the outgoing data commit changes the permanent retirement of memory `{key}` from {fetched}. Restore its committed tombstone before syncing"
            ),
            (Head::Active { chain: prior }, Head::Active { chain: next })
                if !next.starts_with(prior) =>
            {
                bail!(
                    "the outgoing data commit does not preserve the fetched revision history of memory `{key}` from {fetched}. Restore the fetched history before syncing, or use the explicit memory merge workflow"
                )
            }
            (Head::Active { .. }, Head::Tombstone { .. }) => {
                let mut selected = revisions.remove(key).unwrap_or_default();
                selected.insert("head.json".to_owned(), prior_bytes.clone());
                retired.insert(
                    key.to_owned(),
                    memory_directory::decode_key(key, &selected)?,
                );
            }
            _ => {}
        }
    }
    if let Some((key, _)) = revisions.first_key_value() {
        bail!(
            "the outgoing data commit removes immutable revisions of memory `{key}` from {fetched}. Restore its committed files before syncing"
        );
    }
    Ok(retired)
}

/// Check a divergent candidate against `fetched`: reject modified immutable
/// revision files and differing competing tombstones for the same key, and
/// return the complete fetched active histories for any keys that `candidate`
/// retires (`Active` in `fetched` -> `Tombstone` in `candidate`) so the caller
/// can verify every fetched revision was seen before admitting the retirement.
/// Peer-only retirements (`Tombstone` in `fetched` beside `Active` in
/// `candidate`), identical tombstones, unrelated additions, and active edits
/// on `fetched` are allowed on divergent tips.
pub(crate) fn divergent_memory_retirements(
    repository: &Path,
    project: &ProjectId,
    fetched: &str,
    candidate: &str,
) -> Result<BTreeMap<String, KeyHistory>> {
    let reader = Reader::new(repository, project)?;
    let changes = memory_publication_changes(&reader, fetched, candidate)?;
    let mut heads = Vec::new();
    let mut deleted = Vec::new();
    let mut head_wanted = Vec::new();
    for change in &changes {
        let (key, file) = change
            .path
            .strip_prefix(".engram/memories/")
            .and_then(|path| path.split_once('/'))
            .context("invalid memory file path in Git delta")?;
        if file == "head.json" {
            // A key added only on the divergent fetched tip appears as `D`
            // against `candidate`; unrelated divergent additions are allowed.
            if change.status == "D" {
                continue;
            }
            heads.push(key);
            head_wanted.push((change.old_oid.as_str(), change.path.as_str()));
            head_wanted.push((change.new_oid.as_str(), change.path.as_str()));
        } else if change.status == "D" {
            deleted.push((key, file, change));
        }
    }
    if head_wanted.is_empty() {
        return Ok(BTreeMap::new());
    }
    let batch_error = |refusal: BatchRefusal| match refusal {
        BatchRefusal::Output | BatchRefusal::Total => {
            anyhow::anyhow!("changed memory files exceed the byte bound")
        }
        BatchRefusal::Missing(path) => {
            anyhow::anyhow!("the Git object of memory file {path} is unavailable")
        }
        BatchRefusal::File(path) => {
            anyhow::anyhow!("memory file {path} exceeds the per-file limit")
        }
    };
    let head_bodies = reader.batch(
        &head_wanted,
        directory::MAX_FILE_BYTES,
        MAX_DELTA_BYTES * 2,
        super::QueryStderrPolicy::RequireEmpty,
        &batch_error,
    )?;
    let mut retired_heads: BTreeMap<&str, Vec<u8>> = BTreeMap::new();
    for (key, [prior_bytes, next_bytes]) in
        heads.iter().copied().zip(head_bodies.as_chunks::<2>().0)
    {
        let (prior_project, prior) = memory_directory::decode_head(key, prior_bytes)?;
        let (next_project, next) = memory_directory::decode_head(key, next_bytes)?;
        ensure!(
            &prior_project == project && &next_project == project,
            "memory head belongs to another project"
        );
        match (&prior, &next) {
            (Head::Tombstone { .. }, Head::Tombstone { .. }) if prior != next => bail!(
                "the outgoing data commit has a different permanent retirement of memory `{key}` than {fetched}; adopt the remote tombstone before retrying"
            ),
            (Head::Active { .. }, Head::Tombstone { .. }) => {
                retired_heads.insert(key, prior_bytes.clone());
            }
            _ => {}
        }
    }
    if retired_heads.is_empty() {
        return Ok(BTreeMap::new());
    }
    let retired_deleted: Vec<_> = deleted
        .into_iter()
        .filter(|(key, _, _)| retired_heads.contains_key(key))
        .collect();
    let rev_wanted: Vec<_> = retired_deleted
        .iter()
        .map(|(_, _, change)| (change.old_oid.as_str(), change.path.as_str()))
        .collect();
    let rev_bodies = if rev_wanted.is_empty() {
        Vec::new()
    } else {
        reader.batch(
            &rev_wanted,
            directory::MAX_FILE_BYTES,
            MAX_DELTA_BYTES * 2,
            super::QueryStderrPolicy::RequireEmpty,
            &batch_error,
        )?
    };
    let mut revisions: BTreeMap<&str, BTreeMap<String, Vec<u8>>> = BTreeMap::new();
    for ((key, file, _), bytes) in retired_deleted.into_iter().zip(rev_bodies) {
        revisions
            .entry(key)
            .or_default()
            .insert(file.to_owned(), bytes);
    }
    let mut retired = BTreeMap::new();
    for (key, prior_bytes) in retired_heads {
        let mut selected = revisions.remove(key).unwrap_or_default();
        selected.insert("head.json".to_owned(), prior_bytes);
        retired.insert(
            key.to_owned(),
            memory_directory::decode_key(key, &selected)?,
        );
    }
    Ok(retired)
}

/// Compare one commit with an export's exact paths and postimages. The raw
/// delta supplies blob identities without opening any task document in Git.
pub(crate) fn matches_export_commit(
    repository: &Path,
    project: &ProjectId,
    parent: Option<&str>,
    commit: &str,
    expected: &BTreeMap<&str, Option<&str>>,
    deadline: Duration,
) -> Result<bool> {
    task_sync::ledger::oid(commit)?;
    if let Some(parent) = parent {
        task_sync::ledger::oid(parent)?;
    }
    if parent == Some(commit) {
        return Ok(false);
    }
    let reader = Reader::bounded(repository, project, deadline)?;
    let bytes = reader.query(&["cat-file", "commit", commit])?;
    let object = super::observe_commit(commit, &bytes)?;
    if !object.parents.iter().map(String::as_str).eq(parent) {
        return Ok(false);
    }
    let mut args = vec![
        "diff-tree",
        "-r",
        "--raw",
        "-z",
        "--no-commit-id",
        "--no-renames",
        "--no-ext-diff",
        "--no-textconv",
        "--no-abbrev",
    ];
    if let Some(parent) = parent {
        args.push(parent);
    } else {
        args.push("--root");
    }
    args.extend([commit, "--"]);
    let raw = reader.listing(&args)?;
    let changes = match parse_changes(&raw) {
        Err(error)
            if matches!(
                error.downcast_ref::<StoreError>(),
                Some(StoreError::TaskSyncRefused {
                    refusal: TaskSyncRefusal::DestinationUnknownEntry
                        | TaskSyncRefusal::DestinationNotFile,
                    ..
                })
            ) =>
        {
            return Ok(false);
        }
        result => result?,
    };
    Ok(changes.len() == expected.len()
        && changes.iter().all(|change| {
            let Some(bytes) = change
                .path
                .strip_prefix(".engram/")
                .and_then(|path| expected.get(path))
            else {
                return false;
            };
            match bytes {
                None => change.status == "D",
                Some(bytes) => {
                    change.status != "D"
                        && blob_id(bytes.as_bytes(), commit.len()) == change.new_oid
                }
            }
        }))
}

/// Blob identities at the admitted parent, for selected export paths only.
pub(crate) struct ExportParentPaths {
    oid_length: usize,
    blobs: BTreeMap<String, Option<String>>,
}

impl ExportParentPaths {
    pub(crate) fn read(
        repository: &Path,
        project: &ProjectId,
        parent: Option<&str>,
        paths: BTreeSet<String>,
        deadline: Duration,
    ) -> Result<Self> {
        let Some(commit) = parent else {
            return Ok(Self {
                oid_length: 0,
                blobs: paths.into_iter().map(|path| (path, None)).collect(),
            });
        };
        if paths.is_empty() {
            return Ok(Self {
                oid_length: commit.len(),
                blobs: BTreeMap::new(),
            });
        }
        task_sync::ledger::oid(commit)?;
        let reader = Reader::bounded(repository, project, deadline)?;
        let mut input = String::new();
        for path in &paths {
            anyhow::ensure!(
                !path.contains(['\n', '\r', '\0']),
                "invalid path in retained export proof"
            );
            writeln!(input, "{commit}:.engram/{path}")?;
        }
        let args = ["cat-file", "--batch-check"];
        let remaining = reader
            .remaining_budget()
            .ok_or(super::QueryFailure::Deadline)
            .map_err(|error| query_error(&args, &error.into(), None))?;
        #[cfg(test)]
        let _unbounded = reader.query_scope();
        let output = super::query::batch_path_metadata(
            reader.repository,
            input.as_bytes(),
            remaining.min(BOUND),
            u64::try_from(input.len() + 96 * paths.len())?,
        )
        .map_err(|error| query_error(&args, &error, None))?;
        let mut rows = std::str::from_utf8(&output)?.lines();
        let mut blobs = BTreeMap::new();
        for (path, expression) in paths.into_iter().zip(input.lines()) {
            let row = rows.next().ok_or_else(|| malformed_batch(&path))?;
            let before = if row.strip_suffix(" missing") == Some(expression) {
                None
            } else {
                let mut fields = row.split(' ');
                let oid = fields.next().ok_or_else(|| malformed_batch(&path))?;
                if task_sync::ledger::oid(oid).is_err()
                    || fields.next() != Some("blob")
                    || fields
                        .next()
                        .and_then(|value| value.parse::<u64>().ok())
                        .is_none()
                    || fields.next().is_some()
                {
                    return Err(malformed_batch(&path).into());
                }
                Some(oid.to_owned())
            };
            blobs.insert(path, before);
        }
        if rows.next().is_some() {
            return Err(TaskSyncRefusal::GitQueryFailed
                .invalid("local Git cat-file returned more export paths than asked")
                .into());
        }
        Ok(Self {
            oid_length: commit.len(),
            blobs,
        })
    }

    /// Compare either a disk preimage or a proposed postimage to the parent.
    pub(crate) fn matches(&self, path: &str, bytes: Option<&[u8]>) -> Result<bool> {
        let parent = self
            .blobs
            .get(path)
            .context("export path metadata missing")?;
        Ok(match (parent, bytes) {
            (None, None) => true,
            (Some(parent), Some(bytes)) => *parent == blob_id(bytes, self.oid_length),
            _ => false,
        })
    }
}

fn blob_id(bytes: &[u8], oid_length: usize) -> String {
    let header = format!("blob {}\0", bytes.len());
    if oid_length == 40 {
        let mut hash = sha1::Sha1::new();
        hash.update(header.as_bytes());
        hash.update(bytes);
        format!("{:x}", hash.finalize())
    } else {
        let mut hash = sha2::Sha256::new();
        hash.update(header.as_bytes());
        hash.update(bytes);
        format!("{:x}", hash.finalize())
    }
}

/// Typed changed documents, not a complete admitted tree or a stored record.
/// The caller supplies an already-admitted prior commit and validates the
/// touched graph and retained identities before importing anything.
#[derive(Clone, Debug)]
pub struct CommitTaskDelta {
    pub prior_commit: String,
    pub incoming_commit: String,
    /// Embedded envelope text, not a recomputed inventory or recorded baseline.
    pub prior: FolderBasis,
    /// May be stale after a task-text merge; never use it as verified inventory.
    pub incoming: FolderBasis,
    pub upserts: BTreeMap<WorkId, TaskDocument>,
    pub removed: BTreeSet<WorkId>,
}

/// Read an exact old-to-new `.engram` tree delta, including intervening merges.
/// Only changed task blobs and the two project documents are opened. Renames
/// are removals plus additions. No worktree file, ref, index or store is changed.
///
/// # Errors
/// Refuses missing commit bases, unsafe paths/modes, invalid changed JSON or
/// document fields, profile/project mismatches, and bounded Git failures.
/// Graph relationships and collisions with unchanged records are not admitted.
pub fn read_task_delta(
    repository: &Path,
    project: &ProjectId,
    prior: &str,
    incoming: &str,
) -> Result<CommitTaskDelta> {
    let _warning = crate::operation_time::Warning::start("Git task delta read");
    let reader = Reader::new(repository, project)?;
    let prior_tree = reader.commit_tree(prior, "prior")?;
    let incoming_tree = reader.commit_tree(incoming, "incoming")?;
    let (old, _, old_memories) = reader.metadata_with_size(&prior_tree, project)?;
    let (new, _, new_memories) = reader.metadata_with_size(&incoming_tree, project)?;
    if old_memories || new_memories {
        return Err(TaskSyncRefusal::MemoryProfileRequiresOptIn
            .invalid("memory-capable commit delta requires explicit folder import --include-memories; delta import cannot consume memories")
            .into());
    }
    if old.profile.include_notes != new.profile.include_notes {
        return Err(TaskSyncRefusal::DivergentPlanning
            .invalid(
                "task commit delta note selection differs from its prior basis; rebuild explicitly",
            )
            .into());
    }
    let raw = reader.listing(&[
        "diff-tree",
        "-r",
        "-t",
        "--raw",
        "-z",
        "--no-commit-id",
        "--no-renames",
        "--no-ext-diff",
        "--no-textconv",
        "--no-abbrev",
        prior,
        incoming,
        "--",
        ".engram",
    ])?;
    let changes = parse_changes(&raw)?;
    let (upserts, removed) = read_documents(
        &reader,
        &changes,
        project,
        new.profile.include_notes,
        MAX_DELTA_BYTES,
    )?;
    Ok(CommitTaskDelta {
        prior_commit: prior.into(),
        incoming_commit: incoming.into(),
        prior: old,
        incoming: new,
        upserts,
        removed,
    })
}

pub(super) fn read_documents(
    reader: &Reader<'_>,
    changes: &[Change],
    project: &ProjectId,
    include_notes: bool,
    byte_limit: usize,
) -> Result<(BTreeMap<WorkId, TaskDocument>, BTreeSet<WorkId>)> {
    let mut upserts = BTreeMap::new();
    let mut removed = BTreeSet::new();
    let mut wanted = Vec::new();
    let mut ids = Vec::new();
    for change in changes {
        if change.path == ".engram/project.json"
            || policy_path(&change.path)
            || evidence_path(&change.path)
            || memory_path(&change.path, false)
        {
            continue;
        }
        let id = task_path(&change.path)?;
        if change.status == "D" {
            removed.insert(id);
        } else {
            wanted.push((change.new_oid.as_str(), change.path.as_str()));
            ids.push(id);
        }
    }
    // Every document through one Git process per batch, so the number of
    // processes does not grow with the number of tasks.
    let blobs = reader.batch(
        &wanted,
        directory::MAX_FILE_BYTES,
        byte_limit,
        super::QueryStderrPolicy::ErrorOnly,
        &|refusal| match refusal {
            BatchRefusal::Output | BatchRefusal::Total => anyhow::Error::new(super::QueryFailure::OutputLimit)
                .context(TaskSyncRefusal::DestinationTreeLimit.invalid("task documents exceed byte bound")),
            BatchRefusal::Missing(path) => TaskSyncRefusal::GitQueryFailed
                .invalid(format!(
                    "local Git cat-file document {path} read failed: its object is not in the local repository"
                ))
                .into(),
            BatchRefusal::File(path) => TaskSyncRefusal::DestinationFileLimit
                .invalid(format!(
                    "local Git cat-file document {path} read failed: it exceeds the per-file limit"
                ))
                .into(),
        },
    )?;
    for (id, bytes) in ids.into_iter().zip(blobs) {
        let task: TaskDocument = task_sync::parse(&bytes)
            .map_err(|error| TaskSyncRefusal::InvalidGraph.classify(error))?;
        if task.id != id {
            return Err(TaskSyncRefusal::InvalidGraph
                .invalid("task filename/id mismatch")
                .into());
        }
        upserts.insert(id, task);
    }
    let document = task_sync::ProjectDocument {
        format: task_sync::FORMAT.into(),
        project_id: project.clone(),
        notes_included: include_notes,
    };
    task_sync::validate_selected_documents(&document, upserts.values())
        .map_err(|error| TaskSyncRefusal::InvalidGraph.classify(error))?;
    Ok((upserts, removed))
}

pub(super) struct Reader<'a> {
    repository: &'a Path,
    started: Instant,
    total_bound: Duration,
}

impl<'a> Reader<'a> {
    pub(super) fn new(repository: &'a Path, project: &ProjectId) -> Result<Self> {
        if !repository.is_absolute()
            || repository
                .components()
                .any(|part| matches!(part, Component::ParentDir))
            || project.0.trim().is_empty()
        {
            return Err(TaskSyncRefusal::InvalidGraph
                .invalid("task Git read requires an absolute repository and nonblank project")
                .into());
        }
        Ok(Self {
            repository,
            started: crate::storage::operation_deadline::now(),
            total_bound: BOUND,
        })
    }

    pub(super) fn cold(repository: &'a Path, project: &ProjectId) -> Result<Self> {
        let mut reader = Self::new(repository, project)?;
        reader.total_bound = Duration::from_secs(600);
        Ok(reader)
    }

    pub(super) fn bounded(
        repository: &'a Path,
        project: &ProjectId,
        deadline: Duration,
    ) -> Result<Self> {
        anyhow::ensure!(!deadline.is_zero(), "task Git read deadline is exhausted");
        let mut reader = Self::new(repository, project)?;
        reader.total_bound = deadline;
        Ok(reader)
    }

    fn query(&self, args: &[&str]) -> Result<Vec<u8>> {
        self.raw_query(args)
            .map_err(|error| query_error(args, &error, None))
    }

    fn remaining_budget(&self) -> Option<Duration> {
        #[cfg(test)]
        if task_sync::exchange::test_support::wall_clock_deadlines_disabled() {
            return Some(self.total_bound);
        }
        self.total_bound
            .checked_sub(
                crate::storage::operation_deadline::now().saturating_duration_since(self.started),
            )
            .filter(|left| !left.is_zero())
    }

    #[cfg(test)]
    fn query_scope(&self) -> Option<task_sync::exchange::test_support::DisableWallClockDeadlines> {
        (self.total_bound == Duration::MAX)
            .then(task_sync::exchange::test_support::DisableWallClockDeadlines::enter)
    }

    /// A path listing that can grow with the size of the folder, bounded
    /// for every task the folder limits allow on both sides of a diff.
    fn listing(&self, args: &[&str]) -> Result<Vec<u8>> {
        let remaining = self
            .remaining_budget()
            .ok_or(super::QueryFailure::Deadline)
            .map_err(|error| query_error(args, &anyhow::Error::from(error), None))?;
        #[cfg(test)]
        let _unbounded = self.query_scope();
        super::query::run_listing_observed(
            self.repository,
            args,
            remaining.min(BOUND),
            MAX_LISTING_BYTES,
        )
        .map_err(|error| query_error(args, &error, None))
    }

    fn raw_query(&self, args: &[&str]) -> Result<Vec<u8>> {
        let remaining = self
            .remaining_budget()
            .ok_or(super::QueryFailure::Deadline)?;
        #[cfg(test)]
        let _unbounded = self.query_scope();
        super::query::run_observed(self.repository, args, false, None, remaining.min(BOUND))
    }

    fn is_ancestor(&self, ancestor: &str, descendant: &str) -> Result<bool> {
        if ancestor == descendant {
            return Ok(true);
        }
        let args = ["merge-base", ancestor, descendant];
        let remaining = self
            .remaining_budget()
            .ok_or(super::QueryFailure::Deadline)
            .map_err(|error| query_error(&args, &anyhow::Error::from(error), None))?;
        #[cfg(test)]
        let _unbounded = self.query_scope();
        let out =
            super::query::run_observed(self.repository, &args, true, None, remaining.min(BOUND))
                .map_err(|error| query_error(&args, &error, None))?;
        if out.is_empty() {
            return Ok(false);
        }
        let line = std::str::from_utf8(&out)
            .context("merge-base output was not UTF-8")?
            .trim_end_matches(['\r', '\n']);
        Ok(line == ancestor)
    }

    fn merge_bases(&self, left: &str, right: &str) -> Result<Vec<String>> {
        let args = ["merge-base", "--all", left, right];
        let remaining = self
            .remaining_budget()
            .ok_or(super::QueryFailure::Deadline)
            .map_err(|error| query_error(&args, &anyhow::Error::from(error), None))?;
        #[cfg(test)]
        let _unbounded = self.query_scope();
        let out =
            super::query::run_observed(self.repository, &args, true, None, remaining.min(BOUND))
                .map_err(|error| query_error(&args, &error, None))?;
        if out.is_empty() {
            return Ok(Vec::new());
        }
        let text = std::str::from_utf8(&out).context("merge-base --all output was not UTF-8")?;
        let mut bases = Vec::new();
        for line in text.lines().filter(|line| !line.is_empty()) {
            let oid = line.trim_end_matches('\r');
            task_sync::ledger::oid(oid)?;
            bases.push(oid.to_owned());
        }
        Ok(bases)
    }

    fn commit_tree(&self, commit: &str, selection: &str) -> Result<String> {
        Ok(self.commit_object(commit, selection)?.tree)
    }

    pub(super) fn commit_object(
        &self,
        commit: &str,
        selection: &str,
    ) -> Result<super::CommitObject> {
        self.commit_object_with_recovery(commit, selection, None)
    }

    pub(super) fn commit_object_with_recovery(
        &self,
        commit: &str,
        selection: &str,
        recovery: Option<&str>,
    ) -> Result<super::CommitObject> {
        task_sync::ledger::oid(commit)
            .map_err(|error| TaskSyncRefusal::InvalidGraph.classify(error))?;
        let expression = format!("{commit}^{{commit}}");
        let args = [
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            &expression,
        ];
        let resolved = match self.raw_query(&args) {
            Ok(bytes) => bytes,
            Err(error)
                if matches!(
                    error.downcast_ref::<super::QueryFailure>(),
                    Some(super::QueryFailure::Nonzero { code: Some(1), .. })
                ) =>
            {
                return Err(missing_commit(commit, selection, recovery).into());
            }
            Err(error) => return Err(query_error(&args, &error, None)),
        };
        if resolved != format!("{commit}\n").as_bytes() {
            return Err(TaskSyncRefusal::InvalidGraph
                .invalid(
                    "source commit must be a full exact object id, not a ref, tag or abbreviation",
                )
                .into());
        }
        let bytes = self.query(&["cat-file", "commit", commit])?;
        super::observe_commit(commit, &bytes).map_err(|error| {
            TaskSyncRefusal::InvalidGraph
                .invalid(error.to_string())
                .into()
        })
    }

    pub(super) fn entries(&self, tree: &str, names: &[&str]) -> Result<Vec<Entry>> {
        self.tree_entries(tree, names, false)
    }

    fn tree_entries(&self, tree: &str, names: &[&str], with_sizes: bool) -> Result<Vec<Entry>> {
        let mut args = vec!["ls-tree", "-z"];
        if with_sizes {
            args.push("--long");
        }
        args.extend([tree, "--"]);
        args.extend_from_slice(names);
        let bytes = if names.is_empty() {
            self.listing(&args)?
        } else {
            self.query(&args)?
        };
        parse_entries(&bytes)
    }

    pub(super) fn metadata_with_size(
        &self,
        tree: &str,
        expected: &ProjectId,
    ) -> Result<(FolderBasis, usize, bool)> {
        let entry = self.folder_envelope(tree)?;
        let bytes = self.blob(&entry.oid, ".engram/project.json")?;
        let basis = decode_folder_basis(&bytes, expected)?;
        let memory_profile = basis.memory_capable;
        Ok((basis, bytes.len(), memory_profile))
    }

    /// Locate the envelope and optional tasks tree without reading any file.
    pub(super) fn folder_envelope(&self, tree: &str) -> Result<Entry> {
        self.folder_metadata(tree, false, false)
            .map(|(envelope, _, _)| envelope)
    }

    fn folder_metadata(
        &self,
        tree: &str,
        include_memories: bool,
        count_metadata_bytes: bool,
    ) -> Result<(Entry, Option<Entry>, u64)> {
        let root = self.entries(tree, &[".engram"])?;
        let root = root
            .first()
            .filter(|entry| {
                root.len() == 1
                    && entry.name == ".engram"
                    && entry.mode == "040000"
                    && entry.kind == "tree"
            })
            .ok_or_else(|| {
                TaskSyncRefusal::InvalidGraph
                    .invalid("task commit basis requires an ordinary .engram tree")
            })?;
        let mut names = vec!["project.json", "tasks"];
        if include_memories {
            names.push("memories");
        }
        if count_metadata_bytes {
            names.extend([".gitignore", ".gitattributes"]);
        }
        let mut entries = self.tree_entries(&root.oid, &names, count_metadata_bytes)?;
        let project = entries
            .iter()
            .position(|entry| {
                entry.name == "project.json" && entry.mode == "100644" && entry.kind == "blob"
            })
            .ok_or_else(|| {
                TaskSyncRefusal::DestinationNotFile
                    .invalid("task commit basis requires an ordinary project.json blob")
            })?;
        let project = entries.swap_remove(project);
        if entries
            .iter()
            .any(|entry| entry.name == "tasks" && (entry.mode != "040000" || entry.kind != "tree"))
        {
            return Err(TaskSyncRefusal::DestinationNotDirectory
                .invalid("task commit tasks entry must be a tree")
                .into());
        }
        let mut metadata_bytes = 0;
        if count_metadata_bytes {
            let policies = entries
                .iter()
                .filter(|entry| matches!(entry.name.as_str(), ".gitignore" | ".gitattributes"));
            for entry in std::iter::once(&project).chain(policies) {
                if entry.mode != "100644" || entry.kind != "blob" {
                    return Err(TaskSyncRefusal::DestinationNotFile
                        .invalid(format!(
                            "committed folder file .engram/{} must be an ordinary blob",
                            entry.name
                        ))
                        .into());
                }
                let size = entry
                    .size
                    .context("committed folder metadata blob is missing its size")?;
                if size > directory::MAX_FILE_BYTES {
                    return Err(TaskSyncRefusal::DestinationFileLimit
                        .invalid(format!(
                            "committed folder file .engram/{} exceeds the per-file limit",
                            entry.name
                        ))
                        .into());
                }
                metadata_bytes += size;
            }
        }
        let memories = entries.into_iter().find(|entry| entry.name == "memories");
        Ok((project, memories, metadata_bytes))
    }

    fn blob(&self, oid: &str, path: &str) -> Result<Vec<u8>> {
        #[cfg(test)]
        BLOB_READS.with(|reads| reads.borrow_mut().push(path.to_owned()));
        let args = ["cat-file", "blob", oid];
        self.raw_query(&args)
            .map_err(|error| query_error(&args, &error, Some(path)))
    }

    /// All requested task blobs through one Git process, under the per-file
    /// and aggregate task-delta bounds.
    pub(super) fn blobs(&self, wanted: &[(&str, &str)]) -> Result<Vec<Vec<u8>>> {
        self.blobs_with_limit(
            wanted,
            MAX_DELTA_BYTES,
            task_sync::data_worktree::saved_basis_import_command(false),
        )
    }

    pub(super) fn blobs_with_limit(
        &self,
        wanted: &[(&str, &str)],
        limit: usize,
        recovery: &str,
    ) -> Result<Vec<Vec<u8>>> {
        self.blobs_with_limit_and_stderr(
            wanted,
            limit,
            recovery,
            super::QueryStderrPolicy::ErrorOnly,
        )
    }

    pub(super) fn blobs_with_limit_and_stderr(
        &self,
        wanted: &[(&str, &str)],
        limit: usize,
        recovery: &str,
        stderr_policy: super::QueryStderrPolicy,
    ) -> Result<Vec<Vec<u8>>> {
        self.batch(
            wanted,
            directory::MAX_FILE_BYTES,
            limit,
            stderr_policy,
            &|refusal| match refusal {
                BatchRefusal::Output => TaskSyncRefusal::DestinationTreeLimit
                    .invalid(format!(
                        "the selected folder files exceed their byte bound of {limit} bytes, or one of them exceeds the per-file limit of {} bytes; run `{recovery}` with your saved envelope",
                        directory::MAX_FILE_BYTES
                    ))
                    .into(),
                BatchRefusal::Missing(path) => TaskSyncRefusal::GitQueryFailed
                    .invalid(format!(
                        "the object of folder file {path} is not in the local repository: fetch the data branch completely, or run `{recovery}` with your saved envelope"
                    ))
                    .into(),
                BatchRefusal::File(path) => TaskSyncRefusal::DestinationFileLimit
                    .invalid(format!("folder file {path} exceeds the per-file limit"))
                    .into(),
                BatchRefusal::Total => TaskSyncRefusal::DestinationTreeLimit
                    .invalid(format!(
                        "the changed folder files of this commit delta, old and new together, exceed its byte bound; run `{recovery}` with your saved envelope",
                    ))
                    .into(),
            },
        )
    }

    /// Memory files through one size check and one body stream,
    /// each within `per_file` bytes and all of them within `total`. Every size
    /// is checked before any body is read, so an oversized file is refused
    /// without Git streaming it, as the single-file read it replaces bounded
    /// each file. Like that read, any Git diagnostic on stderr refuses the
    /// batch even when Git succeeds.
    pub(super) fn memory_blobs(
        &self,
        wanted: &[(&str, &str)],
        per_file: u64,
        total: usize,
    ) -> Result<Vec<Vec<u8>>> {
        let policy = super::QueryStderrPolicy::RequireEmpty;
        let refuse: &dyn Fn(BatchRefusal<'_>) -> anyhow::Error = &|refusal| match refusal {
            BatchRefusal::Output | BatchRefusal::Total => {
                let max_mib = total / (1024 * 1024);
                anyhow::anyhow!(
                    "memory snapshot exceeds {max_mib} MiB; reduce the committed memory component on the data branch so it fits within {max_mib} MiB, commit the reduction, then retry"
                )
            }
            BatchRefusal::Missing(path) => anyhow::anyhow!(
                "the object of memory file {path} is not in the local repository: fetch the data branch completely"
            ),
            BatchRefusal::File(path) => anyhow::anyhow!(
                "memory file {path} exceeds the per-file limit of {per_file} bytes; reduce or replace that committed memory document on the data branch (or restore a valid prior commit), commit the repair, then retry"
            ),
        };
        self.check_sizes(wanted, per_file, total, policy, refuse)?;
        self.batch(wanted, per_file, total, policy, refuse)
    }

    /// Total raw size from one `cat-file --batch-check` process.
    fn check_sizes(
        &self,
        wanted: &[(&str, &str)],
        per_file: u64,
        total_limit: usize,
        stderr_policy: super::QueryStderrPolicy,
        refuse: &dyn Fn(BatchRefusal<'_>) -> anyhow::Error,
    ) -> Result<usize> {
        if wanted.is_empty() {
            return Ok(0);
        }
        let mut total = 0_usize;
        let input = blob_input(wanted)?;
        let args = ["cat-file", "--batch-check"];
        let remaining = self.batch_time(&args)?;
        #[cfg(test)]
        let _unbounded = self.query_scope();
        let output = super::query::batch_blobs_observed(
            self.repository,
            &input,
            remaining,
            u64::try_from(wanted.len() * 128)?,
            stderr_policy,
            true,
        )
        .map_err(|error| query_error(&args, &error, None))?;
        let mut rest = output.as_slice();
        for &(oid, path) in wanted {
            let end = rest
                .iter()
                .position(|byte| *byte == b'\n')
                .ok_or_else(|| malformed_batch(path))?;
            let size = blob_size(&rest[..end], oid, path, refuse)?;
            if size as u64 > per_file {
                return Err(refuse(BatchRefusal::File(path)));
            }
            total = total.saturating_add(size);
            if total > total_limit {
                return Err(refuse(BatchRefusal::Total));
            }
            rest = &rest[end + 1..];
        }
        if !rest.is_empty() {
            return Err(TaskSyncRefusal::GitQueryFailed
                .invalid("local Git cat-file returned more batch records than asked")
                .into());
        }
        Ok(total)
    }

    /// Blobs through one `cat-file --batch` process, refused as
    /// `refuse` names when a blob is missing, one exceeds `per_file` bytes or
    /// all of them together exceed `total_limit`.
    fn batch(
        &self,
        wanted: &[(&str, &str)],
        per_file: u64,
        total_limit: usize,
        stderr_policy: super::QueryStderrPolicy,
        refuse: &dyn Fn(BatchRefusal<'_>) -> anyhow::Error,
    ) -> Result<Vec<Vec<u8>>> {
        if wanted.is_empty() {
            return Ok(Vec::new());
        }
        let mut blobs = Vec::with_capacity(wanted.len());
        let mut total = 0_usize;
        let input = blob_input(wanted)?;
        #[cfg(test)]
        for &(_, path) in wanted {
            BLOB_READS.with(|reads| reads.borrow_mut().push(path.to_owned()));
        }
        let args = ["cat-file", "--batch"];
        let remaining = self.batch_time(&args)?;
        // The remaining byte budget and a header per object.
        let limit = u64::try_from(total_limit + wanted.len() * 128)?;
        #[cfg(test)]
        let _unbounded = self.query_scope();
        let output = match super::query::batch_blobs_observed(
            self.repository,
            &input,
            remaining,
            limit,
            stderr_policy,
            false,
        ) {
            Ok(output) => output,
            Err(error)
                if matches!(
                    error.downcast_ref::<super::QueryFailure>(),
                    Some(super::QueryFailure::OutputLimit)
                ) =>
            {
                // Name an oversized file when the body stream reached its
                // output limit before its individual headers could be read.
                self.check_sizes(wanted, per_file, total_limit, stderr_policy, refuse)?;
                return Err(refuse(BatchRefusal::Output));
            }
            Err(error) => return Err(query_error(&args, &error, None)),
        };
        let mut rest = output.as_slice();
        for &(oid, path) in wanted {
            let malformed = || malformed_batch(path);
            let end = rest
                .iter()
                .position(|byte| *byte == b'\n')
                .ok_or_else(malformed)?;
            let size = blob_size(&rest[..end], oid, path, refuse)?;
            if size as u64 > per_file {
                return Err(refuse(BatchRefusal::File(path)));
            }
            total = total.saturating_add(size);
            if total > total_limit {
                return Err(refuse(BatchRefusal::Total));
            }
            let body = rest.get(end + 1..end + 1 + size).ok_or_else(malformed)?;
            if rest.get(end + 1 + size) != Some(&b'\n') {
                return Err(malformed().into());
            }
            blobs.push(body.to_vec());
            rest = &rest[end + 2 + size..];
        }
        if !rest.is_empty() {
            return Err(TaskSyncRefusal::GitQueryFailed
                .invalid("local Git cat-file returned more batch records than asked")
                .into());
        }
        Ok(blobs)
    }

    /// The time one batch process may take: what the reader has left, at most
    /// the one-process bound every Git query has, refused as a failed Git
    /// query when nothing is left.
    fn batch_time(&self, args: &[&str]) -> Result<Duration> {
        self.remaining_budget()
            .map(|left| left.min(BOUND))
            .ok_or_else(|| query_error(args, &super::QueryFailure::Deadline.into(), None))
    }

    /// Every entry below `tree`, trees included, through one Git process:
    /// each name is its path relative to `tree`.
    pub(super) fn recursive_entries(&self, tree: &str) -> Result<Vec<Entry>> {
        task_sync::ledger::oid(tree)
            .map_err(|error| TaskSyncRefusal::InvalidGraph.classify(error))?;
        parse_entries(&self.listing(&["ls-tree", "-r", "-t", "-l", "-z", tree])?)
    }

    pub(super) fn evidence_blob(&self, oid: &str, limit: usize) -> Result<Vec<u8>> {
        let remaining = self
            .remaining_budget()
            .ok_or(super::QueryFailure::Deadline)?;
        #[cfg(test)]
        let _unbounded = self.query_scope();
        super::query::evidence_blob_observed(self.repository, oid, remaining.min(BOUND), limit)
    }
}

fn blob_input(wanted: &[(&str, &str)]) -> Result<Vec<u8>> {
    // Each selected oid and LF is smaller than the listing record naming
    // it, including on the larger memory snapshot route.
    let mut input = Vec::new();
    for &(oid, _) in wanted {
        task_sync::ledger::oid(oid)
            .map_err(|error| TaskSyncRefusal::InvalidGraph.classify(error))?;
        anyhow::ensure!(
            (input.len() + oid.len() + 1) as u64 <= MAX_LISTING_BYTES,
            "Git blob request exceeds the folder listing byte limit"
        );
        input.extend_from_slice(oid.as_bytes());
        input.push(b'\n');
    }
    Ok(input)
}

fn query_error(args: &[&str], error: &anyhow::Error, document: Option<&str>) -> anyhow::Error {
    let refusal = if matches!(
        error.downcast_ref::<super::QueryFailure>(),
        Some(super::QueryFailure::OutputLimit)
    ) {
        if args.starts_with(&["cat-file", "blob"]) {
            TaskSyncRefusal::DestinationFileLimit
        } else {
            TaskSyncRefusal::DestinationTreeLimit
        }
    } else {
        TaskSyncRefusal::GitQueryFailed
    };
    let target = document.map_or(String::new(), |path| format!(" document {path}"));
    let detail = refusal.invalid(format!(
        "local Git {}{target} read failed: {error}",
        args[0]
    ));
    match error.downcast_ref::<super::QueryFailure>() {
        Some(super::QueryFailure::OutputLimit) if !args.starts_with(&["cat-file", "blob"]) => {
            anyhow::Error::new(super::QueryFailure::OutputLimit).context(detail)
        }
        Some(super::QueryFailure::Deadline) => {
            anyhow::Error::new(super::QueryFailure::Deadline).context(detail)
        }
        _ => detail.into(),
    }
}

fn missing_commit(commit: &str, selection: &str, recovery: Option<&str>) -> StoreError {
    let remedy = recovery.map_or_else(
        || "rebuild explicitly".to_owned(),
        |command| format!("fetch the missing commit, or run `{command}` with your saved envelope"),
    );
    TaskSyncRefusal::IncrementalBasisUnavailable.invalid(format!(
        "{selection} commit {commit} is missing or is not an exact commit; {remedy}"
    ))
}

fn malformed_batch(path: &str) -> StoreError {
    TaskSyncRefusal::GitQueryFailed.invalid(format!(
        "local Git cat-file returned a malformed batch record for {path}"
    ))
}

/// Decode the committed folder envelope and check its project identity.
fn decode_folder_basis(bytes: &[u8], expected: &ProjectId) -> Result<FolderBasis> {
    let basis = directory::folder_basis_from_bytes(bytes)?;
    if basis.project_id != *expected {
        return Err(TaskSyncRefusal::OriginMismatch
            .invalid("task commit project differs from selected project")
            .into());
    }
    Ok(basis)
}

/// The size a `cat-file` batch header gives for blob `oid`, or `refuse`'s
/// refusal when Git reports it missing.
fn blob_size(
    header: &[u8],
    oid: &str,
    path: &str,
    refuse: &dyn Fn(BatchRefusal<'_>) -> anyhow::Error,
) -> Result<usize> {
    let header = std::str::from_utf8(header).map_err(|_| malformed_batch(path))?;
    if header.strip_prefix(oid) == Some(" missing") {
        return Err(refuse(BatchRefusal::Missing(path)));
    }
    header
        .strip_prefix(oid)
        .and_then(|tail| tail.strip_prefix(" blob "))
        .and_then(|size| size.parse::<usize>().ok())
        .ok_or_else(|| malformed_batch(path).into())
}

/// Why a blob batch is refused: its output outgrew the remaining bound, a
/// named blob is missing or too large, or the blobs together are too large.
enum BatchRefusal<'a> {
    Output,
    Missing(&'a str),
    File(&'a str),
    Total,
}

pub(super) struct Entry {
    pub(super) mode: String,
    pub(super) kind: String,
    pub(super) oid: String,
    pub(super) name: String,
    pub(super) size: Option<u64>,
}

fn parse_entries(bytes: &[u8]) -> Result<Vec<Entry>> {
    let mut entries = Vec::new();
    let mut names = BTreeSet::new();
    for record in nul_records(bytes)? {
        let (header, name) = record.split_once('\t').context("invalid Git tree entry")?;
        let fields = header.split_ascii_whitespace().collect::<Vec<_>>();
        if !(3..=4).contains(&fields.len()) {
            return Err(TaskSyncRefusal::InvalidGraph
                .invalid("invalid Git tree entry")
                .into());
        }
        task_sync::ledger::oid(fields[2])?;
        if !names.insert(name) {
            return Err(TaskSyncRefusal::InvalidGraph
                .invalid("duplicate Git metadata entry")
                .into());
        }
        #[cfg(test)]
        {
            if task_path(&format!(".engram/tasks/{name}")).is_ok() {
                task_sync::folder_counts::git_task_entry();
            }
            if fields.get(3).is_some_and(|&value| value != "-") {
                task_sync::folder_counts::git_object_metadata(1);
            }
        }
        entries.push(Entry {
            mode: fields[0].into(),
            kind: fields[1].into(),
            oid: fields[2].into(),
            name: name.into(),
            size: fields
                .get(3)
                .filter(|&&value| value != "-")
                .map(|value| value.parse())
                .transpose()?,
        });
    }
    Ok(entries)
}

pub(super) struct Change {
    pub(super) path: String,
    pub(super) status: String,
    /// The base blob, so a verified delta can remove the old member exactly.
    pub(super) old_oid: String,
    pub(super) new_oid: String,
}

fn parse_changes(bytes: &[u8]) -> Result<Vec<Change>> {
    parse_prefixed_changes(bytes, "")
}

fn parse_prefixed_changes(bytes: &[u8], prefix: &str) -> Result<Vec<Change>> {
    let records = nul_records(bytes)?;
    if !records.len().is_multiple_of(2) {
        return Err(TaskSyncRefusal::InvalidGraph
            .invalid("invalid NUL Git delta records")
            .into());
    }
    let mut changes = Vec::new();
    let mut seen = BTreeSet::new();
    for pair in records.as_chunks::<2>().0 {
        let fields = pair[0]
            .strip_prefix(':')
            .context("invalid Git delta header")?
            .split(' ')
            .collect::<Vec<_>>();
        if fields.len() != 5 {
            return Err(TaskSyncRefusal::InvalidGraph
                .invalid("invalid Git delta header")
                .into());
        }
        if !matches!(fields[2].len(), 40 | 64) || fields[2].len() != fields[3].len() {
            return Err(TaskSyncRefusal::InvalidGraph
                .invalid("invalid Git delta object ids")
                .into());
        }
        let full_path;
        let path = if prefix.is_empty() {
            pair[1]
        } else {
            full_path = format!("{prefix}{}", pair[1]);
            &full_path
        };
        if path != ".engram/project.json"
            && !policy_path(path)
            && !evidence_path(path)
            && !memory_path(path, false)
            && !directory_path(path)
        {
            task_path(path)?;
        }
        let mode = if directory_path(path) {
            "040000"
        } else {
            "100644"
        };
        let valid = match fields[4] {
            "A" => {
                fields[0] == "000000"
                    && fields[1] == mode
                    && fields[2].bytes().all(|byte| byte == b'0')
            }
            "D" => {
                fields[0] == mode
                    && fields[1] == "000000"
                    && fields[3].bytes().all(|byte| byte == b'0')
            }
            "M" => fields[0] == mode && fields[1] == mode,
            _ => false,
        };
        if !valid {
            return Err(TaskSyncRefusal::DestinationNotFile
                .invalid(
                    "task commit delta refuses non-ordinary modes or unsupported change status",
                )
                .into());
        }
        if fields[4] != "A" {
            task_sync::ledger::oid(fields[2])?;
        }
        if fields[4] != "D" {
            task_sync::ledger::oid(fields[3])?;
        }
        if !seen.insert(pair[1]) {
            return Err(TaskSyncRefusal::InvalidGraph
                .invalid("duplicate Git delta path")
                .into());
        }
        if directory_path(path) {
            continue;
        }
        #[cfg(test)]
        if path.starts_with(".engram/tasks/") {
            task_sync::folder_counts::git_task_entry();
        }
        changes.push(Change {
            path: path.into(),
            status: fields[4].into(),
            old_oid: fields[2].into(),
            new_oid: fields[3].into(),
        });
    }
    Ok(changes)
}

/// The exact committed paths and modes a task-only merge can reuse. The
/// ordinary importer still admits the merged task documents and their graph.
pub(crate) struct TaskMergeDelta {
    pub(crate) tree: String,
    changes: Vec<Change>,
}

impl TaskMergeDelta {
    pub(crate) fn changes_tasks(&self) -> bool {
        self.changes
            .iter()
            .any(|change| change.path.starts_with(".engram/tasks/"))
    }

    /// Apply the exact object IDs to a private index, without opening blobs.
    /// The reverse stream reconstructs the recorded side of the same diff.
    pub(crate) fn index_updates(&self, reverse: bool) -> Vec<u8> {
        let mut updates = Vec::new();
        for change in &self.changes {
            let oid = if reverse {
                &change.old_oid
            } else {
                &change.new_oid
            };
            let mode = if oid.bytes().all(|byte| byte == b'0') {
                "0"
            } else {
                "100644"
            };
            updates.extend_from_slice(format!("{mode} {oid}\t{}\0", change.path).as_bytes());
        }
        updates
    }
}

/// Check the raw-size budget of an exact task-only commit relative to an
/// admitted local folder head. A caller falls back to full admission if it
/// cannot prove this shape or reproduce the exact target tree.
pub(crate) fn task_merge_delta(
    repository: &Path,
    project: &ProjectId,
    source: &FolderSource,
    target: &str,
) -> Result<TaskMergeDelta> {
    let reader = Reader::new(repository, project)?;
    let tree = reader.commit_tree(target, "task-only merge target")?;
    task_sync::data_worktree::check_root_tree_in(repository, &tree)?;
    let folder = format!("{tree}:.engram");
    let entries = parse_entries(&reader.query(&["ls-tree", "-z", "--long", &folder])?)?;
    let mut metadata_bytes = 0_u64;
    let mut has_project = false;
    let mut tasks_tree_bytes = 0_u64;
    // Raw Git entries use a mode, space, canonical UUID filename, NUL,
    // and binary OID. Bound this one flat tree before asking Git to diff it.
    let task_entry_bytes =
        u64::try_from("100644 ".len() + 36 + ".json".len() + 1 + tree.len() / 2)?;
    for entry in entries {
        match (
            entry.name.as_str(),
            entry.mode.as_str(),
            entry.kind.as_str(),
        ) {
            ("tasks", "040000", "tree") => {
                let bytes = reader.query(&["cat-file", "-s", &entry.oid])?;
                tasks_tree_bytes = std::str::from_utf8(&bytes)?.trim().parse()?;
                ensure!(
                    tasks_tree_bytes <= directory::MAX_TASKS as u64 * task_entry_bytes,
                    "task merge tree exceeds the flat task entry bound"
                );
            }
            ("project.json" | ".gitignore" | ".gitattributes", "100644", "blob") => {
                has_project |= entry.name == "project.json";
                let size = entry.size.context("missing merge policy blob size")?;
                ensure!(
                    size <= directory::MAX_FILE_BYTES,
                    "oversized merge policy blob"
                );
                metadata_bytes += size;
            }
            _ => bail!("merge has entries outside the task-only layout"),
        }
    }
    ensure!(has_project, "task-only merge has no project envelope");

    let changes = if source.commit == target {
        Vec::new()
    } else {
        // The exact recorded local folder has no task subdirectories. Compare
        // only immediate entries so a new directory is rejected as an invalid
        // task mode without asking Git to open any of its descendants.
        let mut changes = reader.flat_tree_changes(
            &format!("{}:.engram/tasks", source.commit),
            &format!("{folder}/tasks"),
            ".engram/tasks/",
        )?;
        changes.extend(reader.flat_tree_changes(
            &format!("{}:.engram", source.commit),
            &folder,
            ".engram/",
        )?);
        changes
    };
    let mut before = Vec::new();
    let mut after = Vec::new();
    let mut added = 0;
    let mut removed = 0;
    for change in &changes {
        if !change.path.starts_with(".engram/tasks/") {
            continue;
        }
        if change.status == "A" {
            added += 1;
        } else {
            before.push((change.old_oid.as_str(), change.path.as_str()));
        }
        if change.status == "D" {
            removed += 1;
        } else {
            after.push((change.new_oid.as_str(), change.path.as_str()));
        }
    }
    let count = source
        .task_count
        .checked_sub(removed)
        .and_then(|count| count.checked_add(added))
        .context("merge delta does not fit the recorded task count")?;
    ensure!(
        count.checked_mul(task_entry_bytes) == Some(tasks_tree_bytes),
        "task merge tree does not fit the recorded task count"
    );
    let sizes = |wanted: &[(&str, &str)]| {
        reader.check_sizes(
            wanted,
            directory::MAX_FILE_BYTES,
            directory::MAX_TREE_BYTES,
            super::QueryStderrPolicy::RequireEmpty,
            &|_| anyhow::anyhow!("task merge blob is missing or exceeds its size bound"),
        )
    };
    let prior_bytes = sizes(&before)? as u64;
    let next_bytes = sizes(&after)? as u64;
    let total = source
        .task_bytes
        .checked_sub(prior_bytes)
        .and_then(|bytes| bytes.checked_add(next_bytes))
        .and_then(|bytes| bytes.checked_add(metadata_bytes))
        .context("merge delta does not fit the recorded task bytes")?;
    directory::admit_folder_size(count, total)?;
    Ok(TaskMergeDelta { tree, changes })
}

impl Reader<'_> {
    fn flat_tree_changes(&self, base: &str, incoming: &str, prefix: &str) -> Result<Vec<Change>> {
        parse_prefixed_changes(
            &self.listing(&[
                "diff-tree",
                "--raw",
                "-z",
                "--no-commit-id",
                "--no-renames",
                "--no-ext-diff",
                "--no-textconv",
                "--no-abbrev",
                base,
                incoming,
                "--",
            ])?,
            prefix,
        )
    }

    fn folder_changes(&self, base: &str, incoming: &str) -> Result<Vec<Change>> {
        if base == incoming {
            return Ok(Vec::new());
        }
        parse_changes(&self.listing(&[
            "diff-tree",
            "-r",
            "-t",
            "--raw",
            "-z",
            "--no-commit-id",
            "--no-renames",
            "--no-ext-diff",
            "--no-textconv",
            "--no-abbrev",
            base,
            incoming,
            "--",
            ".engram",
        ])?)
    }
}

fn policy_path(path: &str) -> bool {
    matches!(path, ".engram/.gitignore" | ".engram/.gitattributes")
}

fn evidence_path(path: &str) -> bool {
    crate::task_sync::evidence::path::kind(path)
        == Some(crate::task_sync::evidence::path::Kind::Pack)
}

fn directory_path(path: &str) -> bool {
    matches!(path, ".engram" | ".engram/tasks")
        || memory_path(path, true)
        || crate::task_sync::evidence::path::kind(path)
            == Some(crate::task_sync::evidence::path::Kind::Directory)
}

fn memory_path(path: &str, directory: bool) -> bool {
    if path == ".engram/memories" {
        return directory;
    }
    let Some(rest) = path.strip_prefix(".engram/memories/") else {
        return false;
    };
    let mut parts = rest.split('/');
    let Some(key) = parts.next() else {
        return false;
    };
    if crate::task_sync::memories::validate_key(key).is_err() {
        return false;
    }
    match (parts.next(), parts.next()) {
        (None, None) => directory,
        (Some("head.json"), None) => !directory,
        (Some(file), None) => {
            !directory
                && file
                    .strip_suffix(".json")
                    .is_some_and(|id| crate::ObjectId::from_stored(id.to_owned()).is_some())
        }
        _ => false,
    }
}

pub(crate) fn task_path(path: &str) -> Result<WorkId> {
    let id = path
        .strip_prefix(".engram/tasks/")
        .and_then(|tail| tail.strip_suffix(".json"))
        .and_then(|value| uuid::Uuid::parse_str(value).ok());
    match id {
        Some(id) if path == format!(".engram/tasks/{id}.json") => Ok(WorkId(id)),
        _ => Err(TaskSyncRefusal::DestinationUnknownEntry
            .invalid("task commit delta path is not a canonical task document")
            .into()),
    }
}

fn nul_records(bytes: &[u8]) -> Result<Vec<&str>> {
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    let bytes = bytes
        .strip_suffix(&[0])
        .ok_or_else(|| TaskSyncRefusal::InvalidGraph.invalid("Git records must end with NUL"))?;
    bytes
        .split(|byte| *byte == 0)
        .map(|part| {
            std::str::from_utf8(part).map_err(|_| {
                TaskSyncRefusal::DestinationNonUtf8Name
                    .invalid("Git task path is not UTF-8")
                    .into()
            })
        })
        .collect()
}

#[cfg(test)]
thread_local! { static BLOB_READS: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) }; }

/// The paths of the blobs this thread read since the last call.
#[cfg(test)]
pub(crate) fn take_blob_reads() -> Vec<String> {
    BLOB_READS.with(|reads| std::mem::take(&mut *reads.borrow_mut()))
}

#[cfg(test)]
mod tests;
