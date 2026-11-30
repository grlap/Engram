# TaskSync TLA+ Suite

Bounded TLA+ model of Engram's ordinary Git-backed task-sync folder exchange across two independently writable hosts.

**This is a bounded model check, not an unbounded proof.**

## What Is Modelled (`spec/TaskSync.tla`)

Each host owns a SQLite store (planning database, project feed, keyed baseline, folder-head chain), a data worktree, and one owned journal slot. Globally, the model tracks the Git object graph and the remote branch tip.

Operations split at Rust durability boundaries so a crash can strike between any two steps:
- **Export:** admit + plan -> retain journal in open SQLite transaction -> SQLite commit (or failed commit + journal restore) -> per-file preimage check and atomic rename -> completion mark.
- **Import:** admit + Git reads -> single SQLite transaction -> journal discard.

**Documented `Scripted` agent order (`TaskSync.tla` `Scripted = TRUE`):**
1. No local planning edits while the data worktree holds unimported foreign commits (`~UnimportedForeign(h)`), and no out-of-band hand edits (`OutsideEdit`) or `git restore` discards (`GitRestore`).
2. `OrderCommitAfterSuccess = TRUE`: an agent commits exported task files only after the export reports success (its journal is published); an interrupted export is finished by rerunning export.
3. `ReadyToIntegrate`: before fetching/merging foreign commits, the agent exports and commits its own local planning so no unexported changes or dirty worktree files remain.
4. `OrderConfirmFirst = TRUE`: a host confirms its own unconfirmed export commit (`head[h].disk.k # "U"`) before integrating foreign commits.

**Out of scope:** task file contents are abstracted as opaque tokens (`0` = absent); `project.json`, project memories, notes, graph edges, task removals, store rebuilds, and complete import with a saved basis are outside this bounded model.

## Configurations (`cfg/`, 25 configs total)

| Group | Configs | Expected outcome |
| --- | --- | --- |
| Safety & durability (clean) | `Bootstrap.cfg`, `CrashRetry.cfg`, `FolderEdits.cfg`, `FreshTask.cfg`, `HoldConfirm.cfg`, `TwoHost.cfg`, `TwoTasks.cfg`, `SlotWindowRest.cfg`, `RaceRest.cfg` | **Pass** (all listed safety invariants hold; `*Rest` checks all invariants other than the known boundary/race ones below) |
| Convergence under `Scripted` order (clean) | `Converge.cfg`, `ConvergeBootstrap.cfg` | **Pass** (`LiveSpec`: `EventuallyConverged`, `NoReplacedRecord`, `ExplicitConflict`, `NoInventedValue` and safety invariants) |
| Counts-only control (clean) | `NegReplaceCount.cfg` | **Pass** (deliberately stays clean under `FaultyReplace = TRUE` to demonstrate count-only invariants miss 1-for-1 record replacement) |
| Known boundary, race & relaxed-order counterexamples | `SlotWindow.cfg`, `Race.cfg`, `MergeFirst.cfg`, `F3Min.cfg`, `F4Min.cfg`, `F5Min.cfg` | **Expected violation** (`SlotWindow`: `ProofKeptInSlotWindow`; `Race`: folder-race invariants; `MergeFirst` / `F5Min`: convergence without `Scripted` order; `F3Min`: `OrderCommitAfterSuccess = FALSE`; `F4Min`: `OrderConfirmFirst = FALSE`). Run `F3Min`, `F4Min`, and `F5Min` with `-workers 1` for deterministic minimal counterexamples |
| Negative controls (faulty) | `NegReplace.cfg`, `NegSilent.cfg` | **Expected violation** (`NegReplace`: `NoReplacedRecord`; `NegSilent`: `ExplicitConflict`) |
| Reachability witnesses | `ConflictReach.cfg`, `FreshReach.cfg`, `FreshRetryReach.cfg`, `HoldReach.cfg`, `HoldApplyReach.cfg` | **Expected witness violation** (`NoConflictReported`, `NoFreshImport`, `NoPostCommitRetry`, `NoConfirmApply`, `NoConfirmApplyNonEmpty`) |

## Running

From `specs/tla/task-sync/spec/` (keeps JVM temp files and TLC metadata under `target/`, and suppresses tracked `*_TTrace_*` generation; pass `-workers 1` for `F3Min`, `F4Min`, `F5Min`):

```powershell
$repo = (git rev-parse --show-toplevel)
$jar  = if ($env:TLA2TOOLS_JAR) { $env:TLA2TOOLS_JAR } else { "$repo/target/tools/tla2tools.jar" }
$tmp  = "$repo/target/tla-runs/tasksync-crashretry"
New-Item -ItemType Directory -Force -Path $tmp | Out-Null
java -Xmx2g "-Djava.io.tmpdir=$tmp" -cp $jar `
  tlc2.TLC -noGenerateSpecTE -workers 2 `
  -metadir $tmp -config ../cfg/CrashRetry.cfg TaskSync
```
