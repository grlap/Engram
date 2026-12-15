# Development & Review Workflow

How work happens in this repository. Concise, identical entry-point rules live
in `CLAUDE.md` / `AGENTS.md` and route to the canonical repository skills under
`.agents/skills/` (and `docs/skills/engram-use/SKILL.md`), with Claude discovery
pointers under `.claude/skills/`.
This document is the human-readable overview and documentation conventions.

The [adopted coordination rules](agent-pair-workflow.md#adopted-coordination-rules-2026-09-13-revision-1)
govern review ownership, revalidation, communication, and durable recovery.
The remaining [Fable and Codex pilot proposal](agent-pair-workflow.md#pilot-proposal-fable-and-codex-working-as-a-pair)
is a proposal, not a change to standing instructions.

The [team strategy](team-strategy.md) records package ownership, root
capacity, and reassessment.

## Task tracking

This project tracks its work in Engram — the fourteen agent words, documented in
[CLI & MCP](features/cli-and-mcp.md#using-engram-as-an-agent).

- `engram work next` — what you hold, what is ready, what others changed;
  `engram work show REF` — detail; `engram work claim REF` — claim before
  changing anything.
- Implementers `note` decisions and validation evidence once and `done` the
  item they hold; `done` says what is still owed instead of closing anyway.
- No TODO lists in markdown; no ad hoc memory files — durable rules live in
  the instruction files, while attributed changing observations use
  `remember` and are retrieved through `memories`.
- Agent-facing local work is project-bound and has no grant token or grant
  expiry. Stores created by the prerelease grant-bearing build must be
  recreated; schema marker 1 intentionally has no migration chain. Today
  recreation is archive + `engram init` + re-adding open items with the
  words for stores that predate snapshots. The shipped
  [work-graph snapshot](features/work-graph-snapshot.md) replaces that path
  with `graph save`, then `engram init` and `graph load FILE` into an empty
  project store on the destination build. The two builds must share the
  runtime-derived snapshot format fingerprint; a format change or an older
  store keeps the manual re-add path.
  Either way that file carries no project policy: run `engram init` on the
  new build and re-apply any obligation rule set by hand.
  Those bootstrap steps belong to graph and manual reconstruction only. A
  [whole-store transfer](features/full-store-migration.md) is the other route
  and carries the store's policy, authority and rule-set rows with everything
  else, so nothing is re-applied by hand after one.
- Every `HostControlRequest` variant is strict: the paired TermAl consumer must
  send exactly the current field set for every operation, with no additive or
  legacy fields. This cleanup is paired with the coordinated
  TermAl update that removes the `obligation_waive` operation; do not land either side alone and
  do not add a legacy-frame compatibility shim.

## Read-only committed-input command

`engram source --root <absolute-worktree> --json` observes the shared
source state without selecting a project, opening a store or creating a
session. It reads Git's root HEAD, status and selected deltas. It neither lists
the whole index nor fetches, initializes or repairs repositories.

The JSON v1 envelope contains `version`, `status`, `root`, `source`, `tree`,
`entries`, `refusal` and `source_id`. Status is `clean`, `not_clean` or
`unavailable`. The plain absolute root and `git-commit:<full-SHA-1>` identify
the worktree and its commit. The entries project observed changed paths and
rename origins. Unavailable results have null `source_id`, no usable
source/tree, empty entries and a bounded refusal.

New `source_id` objects contain `commit`, `tree` and `git_delta`. The nested
object contains `sha256`, `dirty` and a path-ordered `gitlinks` array. A link
records `path`, `head_pin`, `index_pin` and `checkout_head` independently.
Absent pins are null for additions or removals. A checkout that differs from its
pin makes the identity dirty. A clean on-pin child's commit is bound by its
parent tree. Parent queries skip dirt inside child checkouts. Engram uses the
committed and changed staged or worktree versions of `.gitmodules` to select
declared checkouts. Each initialized declared child gets its own Git status
and filter safeguards. Only dirty or off-pin declared children contribute a
gitlink entry. A missing or uninitialized declared checkout with an index pin
makes the observation unavailable.

The digest uses a version marker and unsigned 64-bit big-endian length frames.
The commit in each observation comes from the same Git status that reports its
changed paths. That commit anchors the staged diff and the root tree lookup.
Within a repository's path domain the digest includes the staged raw diff from
HEAD to index, the binary-capable unstaged diff from index to worktree, and the path,
mode and bytes of each Git-reported non-ignored untracked addition. Symlink
additions include link text. Git supplies tracked modes, object identities and
normalization. The patch is streamed in fixed 16 KiB frames with an empty frame
at its end. Relative paths are UTF-8. Unmerged entries, untracked embedded
repositories and unsupported file types make the observation unavailable.
The producer does not hash unchanged
files, write Git objects or configuration, or capture a second endpoint.

Historical `{commit, tree, submodules, changes}` objects remain readable as
stored. Different representations are incomparable, with no new verification
credit. Existing evidence keeps its recorded identity.

The closed v1 refusal-code set is `input_unavailable`, `deadline`,
`output_limit`. The bounded message names the root, child, configured filter,
Git or pathname problem for `input_unavailable`; consumers never derive
eligibility by parsing that text. A new code requires a new version or an
explicitly agreed additive rule. Consumers fail closed on unknown codes.

Clean and not-clean measurements exit 0; unavailable exits 1; invalid invocation
exits 2. Consumers validate version, status and canonical root identity: exit 0
alone is never credit. The reader has a sixty-second budget and a one-MiB
bound on Git metadata output and diagnostics. Patch bytes go directly to the
digest within the same deadline. `--timeout-ms` still accepts `1..60000`, but a shorter value
is raised to sixty seconds: no public override may end the read sooner. JSON
expansion beyond one MiB refuses rather than truncating usable entries; the bound excludes
the final newline. The same absolute deadline is checked after Git queries,
final parsing and JSON serialization: an overdue result is unavailable, never
usable source credit. Filesystem and OS scheduling delays can postpone the
refusal itself; this is not a hard real-time process termination guarantee. Non-UTF-8 or
malformed path records refuse without lossy conversion. Git resolves to an
absolute executable outside the inspected tree, with inherited Git redirection
removed and the existing isolated settings retained.
On Windows every reader query sets `core.longpaths=true` for that invocation,
including queries issued for child worktrees. This fixes refusal of otherwise clean
deep worktrees such as Phoenix's Roslyn child, without writing user or repository
configuration.
The reader requires Git's output to parse and refuses stderr diagnostics,
including an unreadable directory reported with a successful exit. Setting
`core.safecrlf=false` for source queries suppresses conversion diagnostics while
keeping Git's effective line-ending normalization. Failed queries retain a
bounded diagnostic, and the byte and deadline refusals remain distinct.
Source queries use the default stat comparison, trust ctime, disable
`core.ignoreStat`, and bypass Git's untracked-file cache. Git's effective
line-ending, attribute, and ignore settings still apply.

This captures source state at an endpoint. Git-ignored output and changes hidden
by index flags can be missed, as can transient change-and-restore. For a gitlink
without a declaration, the parent commit and its Git diffs describe the pointer.
The contents and initialization of the separate checkout are outside that
observation. The launcher uses the complete shared value at each execution
boundary. Evaluation and completion each use a single live source observation
per bound root. Checks already recorded with a commit-only basis use the clean
status and commit ID from that same observation.

The shared real-Git constructor and expected table are
`scripts/source-input-fixtures.mjs`; `scripts/source-input.test.mjs` exercises
them through the command. Launcher conformance uses the same cases. Fixture IDs and
commit/tree values are created at runtime under the caller's owned test root.

## Quality gates

For [Markdown only](../.agents/skills/engram-integration/references/gates-and-review.md#required-landing-validation-by-changed-surface),
two independent reviews suffice. Reviewers inspect changed links and anchors.
The Coder can use `node scripts/check-doc-links.mjs` for diagnosis.
For other changes the Coder runs focused checks on the committed input
and the Merger queues `node scripts/test-launcher.mjs full --input commit`
on the clean landing candidate. Markdown adds no separate run.
Full mode preserves these gates in order:

```bash
cargo fmt --check
cargo check --all-targets --all-features
cargo clippy --all-targets --all-features --message-format=json -- --cap-lints warn
scripts/test-rust.sh --phase ordinary
scripts/test-rust.sh --phase scale
node --test scripts/test-launcher-tests/launcher-registration.test.mjs scripts/test-launcher-tests/launcher-execution.test.mjs scripts/test-launcher-tests/launcher-completion.test.mjs scripts/test-launcher-tests/launcher-recovery.test.mjs scripts/test-launcher-tests/launcher-stop-commit.test.mjs scripts/eo-cutover-values.test.mjs scripts/eo-cutover.test.mjs scripts/source-input.test.mjs
node --test scripts/mcp-dogfood.test.mjs
node --test scripts/control-dogfood.test.mjs
node --test scripts/parity.test.mjs
node scripts/check-doc-links.mjs
```

Run cargo check --all-targets --all-features early as a blocking check. Run Clippy early on each affected platform without promoting warnings to errors. Report its findings with file and line locations, assign their fixes, and fix them next round; Clippy warnings do not block a check-in or landing. Compile errors, nonzero tool failures, builds and tests still block. The Clippy step preserves its actual exit and the run continues after warnings.

The MCP dogfood close check waits for a cleanly exiting process and its stdio to
close after stdin ends (logging a non-failing slow-close diagnostic notice after
60 s); when the process exits nonzero or by signal, it fails promptly after a
best-effort stderr flush and releases stdio handles so an inherited pipe cannot
hang shutdown. Shutdown diagnostics distinguish
exit from stdio close using monotonic callback observation times, and report
interval host CPU activity sampled before EOF; these samples do not establish
the cause of a shutdown delay. Missing load evidence is reported as unknown.
With the opt-in MCP phase trace enabled, the diagnostic also retains fixed
shutdown milestones, their server monotonic times and their client receipt
times; missing milestones remain unknown. See the
[trace contract](features/cli-and-mcp.md#host-and-operator-cli).

On Windows the full clap command graph exceeds the default main-thread stack.
The CLI therefore parses and drives `run_cli` on a named 8 MiB thread; Tokio
worker stacks remain unchanged because only parsing and the top-level
`block_on` need the larger stack. A command-graph construction test pins the
workaround and panics are resumed so the standard panic payload and exit
semantics are preserved.

On Windows, run `pwsh -NoProfile -File scripts/test-rust.ps1` in place of
`scripts/test-rust.sh`. Both entry points run the ordinary Rust suite with
bounded test concurrency, then separate ignored claim-mutation,
`root_delta_scale_` and `planning_scale_` phases, each selected by name so
that a long fixture (a thousand-checkpoint history, a thousand sequential
prerequisite adds) stays out of the ordinary run and still runs in every full
gate. The shell entry point also raises the Unix
file-descriptor soft limit when the host permits it; that step is not
applicable on Windows.

On Windows the ordinary phase, run without Cargo arguments, ends with an
isolated pass: the real-HTTPS data-branch workflow tests are ignored in the
ordinary run and then selected by name with `--ignored`, so that their
supervised children never share the host with the rest of the suite; the pass
fails if its filter selects no test. Each isolated workflow runs without a wall-clock deadline; the supervisor prints
its `elapsed_ms` after collecting child output, and the child's exit status and
workflow assertions determine the result. Because of that pass the Windows `rust` stage reports filtered-out
tests, and those workflow tests count once as ignored and once as passed; on
that stage `filtered=yes` is therefore the normal outcome, not a sign of an
accidental selection. A run with Cargo arguments selects its own tests and
skips the isolated pass, saying so; select the workflows explicitly with
`cargo test --lib data_branch::task_exchange_windows_ -- --ignored --test-threads=1`.

The claim-mutation scale phase also reports executing-thread SQLite statement,
fullscan-step, sort and VM-step totals, p95 and maxima beside the existing decode
budgets. A calibration first checks a drained, unindexed 128-row sort (127 scan
steps and one sort), including cached reuse. Samples cover retained and newly
opened store connections; fixture setup and target selection are excluded.
Trigger subprograms belong to their parent statement, and a dropped iterator
is counted when SQLite resets it. A statement that outlives a sample, or an
unattributable counter observation, fails the collector instead of producing
partial numbers. The collector exists only in library test builds and shares
the phase-trace callback; it changes no live-store schema or durability setting.

Each of two 500-item fixtures reports the same eleven operations: twenty samples
each of claim, evidence, checkpoint, revise, block, unblock, handoff, completion
and `work_next`, plus 128 gate transitions and one gate-heavy note. Histories
contain 5,000 events with a deepest history of 500, then 10,000 with a deepest
history of 1,000. Decode limits remain unchanged. Reports identify statement
categories and flag a scan-step p95 increase above 64, an additional sort at p95,
or larger-fixture elapsed p95 above 500 ms for investigation; these are not new
failure budgets or evidence that a slower operation is defective. The services are retained,
but the reader's first call may open its connection. These instrumented times
are not an OS-cold benchmark or a claim about an unloaded host.

The Windows task-sync refusal tests create a real file symbolic link. Their
host must have Developer Mode enabled or grant the test process symbolic-link
creation privilege. A directory junction cannot substitute for this file
fixture; unavailable privilege fails setup explicitly. The non-Unicode
filename producer fixture runs on Windows and non-Apple Unix targets; APFS
requires valid UTF-8 filenames, so that fixture is not built on Apple targets.

The default is eight test threads, or the number of available processors on a
host with fewer, or four on a host that reports no usable count. That default
came from an earlier measurement of the unit-test binary on a quiet 24-core
Windows host: 68 s at four threads, 42 s at eight, 59 s at twelve and 119 s at
twenty-four, while total processor time rose from 242 s to 2210 s; rebuilding
bundled SQLite without memory-status tracking then removed that rise in
processor time and part of the extra wall time (38 s at eight threads, 66 s at
twenty-four), leaving wall time still rising past eight threads for reasons
only partly isolated. `.cargo/config.toml` now sets
`LIBSQLITE3_FLAGS = "-DSQLITE_DEFAULT_MEMSTATUS=0 -USQLITE_ENABLE_MEMORY_MANAGEMENT"`
so bundled SQLite removes the global `SQLITE_MUTEX_STATIC_MEM` and
`SQLITE_MUTEX_STATIC_LRU` mutexes across concurrent connections (verified by
the `PRAGMA compile_options` unit test), while keeping the default of eight
test threads to avoid unmeasured regressions past eight. Set
`ENGRAM_TEST_THREADS` or `RUST_TEST_THREADS` to use another count. On Windows,
both `scripts/test-launcher.mjs` and `scripts/test-rust.ps1` also cap
`CARGO_BUILD_JOBS` to `min(2, CPU)` by default so parallel `rustc`/`link.exe`
invocations stay within commit memory limits; set the `CARGO_BUILD_JOBS`
environment variable explicitly (a non-zero integer or `default`) to override
(Cargo config `build.jobs` is superseded by the env var). Windows launcher runs
record the resolved effective numeric parallelism counts (including Cargo's
`default` and negative `-N` directives alongside the forwarded directive, plus
focused Cargo/`test-rust.ps1` CLI overrides) in `results.json`, `timings.json`,
and the run summary, and `scripts/test-rust.ps1` prints the same effective
counts in its banner; job-supervised `full --detach` runs additionally record
kernel-measured peak commit. Linux and macOS defaults remain unchanged.

The shell entry point tries to raise the file-descriptor soft limit to 16384,
or to the hard limit when that is lower. When the host refuses, it asks for
smaller limits, largest first: the per-process maximum the host reports and
4096, the previous target. It stops at the first of them that the host accepts
or that the inherited limit already reaches, so an inherited limit that is
already higher is kept. Only when neither holds for any of them does it warn
and run with the inherited limit. The target itself was not measured. Set
`ENGRAM_TEST_FD_LIMIT` to use another.

The gate's Node tests run the thread default and this step-down against
stubbed hosts, so they need a POSIX `sh` on every host: on Windows the one
installed with Git or, without one, one on `PATH`.

The test profile inherits the dev profile. Both omit debug information
(`debug = 0`) for Engram and its dependencies to reduce linker input and
artifact size. Debug assertions and overflow checks stay enabled. Engram
keeps incremental compilation and `opt-level = 0`. Its `codegen-units = 1024`
setting lets rustc split each crate into smaller units without changing
the number of Cargo jobs or test threads.

Cargo builds third-party dependencies with `opt-level = 3` and reuses
their artifacts across runs. This includes `libsqlite3-sys`, which builds
bundled SQLite through the `cc` crate. On MSVC, `cc` maps Cargo's
`OPT_LEVEL=3` to `-O2`. The SQLite compile definitions in
`.cargo/config.toml` still apply.

The root-delta phase builds long-history fixtures, 500 steps by default. Each
scale test prints the size it builds and where the size came from. Set
`ENGRAM_ROOT_DELTA_SCALE` to a whole number from 500 to 1000, for example
1000, to run the fixtures at that size. Other values fail the test: the
ordinary tests already cover smaller histories, and the fixtures' timestamps
and claim lifetimes are laid out for at most 1,000 steps. The review
fingerprint does not record the variable, so unset it after a deliberate run.
Every root mutation reads the whole root state, so each fixture's build time
grows with the square of its size; the waiver fixture dominates. On a Windows
debug build the phase took about 2 minutes at 500 steps and about 7 minutes at
1,000; this is an observation, not a timeout or a performance limit. The test harness
can print "running for over 60 seconds" while a fixture is still working.
Measurements appear when each fixture reaches its reporting point, not as a
periodic heartbeat. Do not stop the gate just because it is quiet or passes
that warning threshold. Check process activity and possible lock contention
when investigating a suspected hang. The root-delta checks assert byte and
operation bounds; elapsed time is diagnostic only.

### Doctor performance measurements

Compare `doctor --json` on two stores using one binary for both stores in each
measurement round. Make consistent SQLite online backups from read-only
connections into separate homes under this checkout's `target/`; never copy
an open database file directly or modify a live store for a benchmark. Keep
the same backup files for the before and after builds. Point `--home` at each
backup home and `--project-file` at that store's real project-id file, using
absolute paths. Time the complete command, record its exit code and health,
and repeat it to expose host-load variation. Record each binary's build
identity, SQLite version, backup time, and relevant row counts beside the
elapsed times. This makes differences between the two stores comparable
within each build and differences between builds comparable on fixed data.

The catalog FTS integrity regression test runs `verify_all` with SQLite
`query_only=ON` on a healthy index and after removing its structure and
segment records without changing the content row. It verifies that this
query-only connection still reports corruption; the timing procedure above
measures the real doctor path on realistic stores.
Another regression changes FTS content without rebuilding its intact index
and confirms that the read-only check detects the posting mismatch.

### Rust benchmarks

Run the opt-in Rust benchmarks on one worker with the normal test build.
The runner reports each scenario's elapsed time and keeps its assertions
active. The cases live under `benches/scenarios/` and share fixture helpers
with the ordinary Rust tests.

```bash
node scripts/test-temp.mjs -- cargo bench --locked --profile test --lib -- benchmarks:: --test --ignored --nocapture --test-threads=1
```

Replace the `benchmarks::` filter with a scenario name to time just that
case. Add `--list` to inspect the selected cases without executing them.
The full collection exercises production-size limits and can take a long
time. The ordinary gate runs the smaller regressions on its normal schedule.

### Test launcher

One entrypoint handles full validation and focused checks:

```bash
node scripts/test-launcher.mjs full
node scripts/test-launcher.mjs focused -- node --test scripts/test-launcher.test.mjs
node scripts/test-launcher.mjs focused -- cargo test --lib control_runtime
```

To select the ordinary committed-input lane explicitly, use
`node scripts/test-launcher.mjs focused --input commit -- COMMAND ARGS...`
or `node scripts/test-launcher.mjs full --input commit`. The request names
`input: "commit"`. Request and result records display the commit and tree from
the shared source observation. The host obtains any work binding from its current
claim and named root. Without the flag, the CLI selects the input mode before
registration using the same observation it saves for admission. A clean supported
root uses commit input, and a dirty root uses a plain run. An unavailable or
unsupported capture refuses the request. The saved selection is immutable
through worker execution and retry.
Programmatic callers omitting `input` retain the plain request shape.

This lane requires a clean Git checkout before capture and worker execution.
Its input checks call `engram source --root ABS --json`, using the same reader
as evaluate and done. The launcher validates the JSON v1 envelope, canonical
root, status and exit-code pairing; it has no fallback Git predicate. Initialized,
clean submodules at their pins are supported, including nested submodules.
Each declared, initialized child runs its own Git status with its own filter
safeguards. Git can miss edits hidden by assume-unchanged or skip-worktree flags.
Git's effective ignore and attribute settings apply. The automatic run-input
check uses only the complete shared `source_id`.
Every run also records the complete owner value in `request.sourceId` and the
frozen completion request, with `results.sourceIdBefore` and `sourceIdAfter`.
The adapter validates the closed additive v1 shape and compares the entire
object structurally at capture, worker admission and completion. An unchanged
dirty plain run is supported; a changed or unavailable source value refuses
eligibility while preserving the actual stage results. This adds no consumer
filesystem traversal or second source hash.

The owner executable defaults to `$CARGO_HOME/bin/engram` (`engram.exe` on
Windows). Only when `CARGO_HOME` is unset does it use `~/.cargo/bin`. Set
`ENGRAM_SOURCE_BINARY` to one absolute executable path to override it, for example
a repository-local runner pin. The launcher neither searches PATH nor builds an
owner during input capture. A missing executable, an older build without `source`,
invalid output, timeout or unavailable observation refuses input; it never selects
a plain run. The selected path is recorded as `request.sourceBinary`, retained in
the completion request and used by detached workers even if their environment
offers a different override. Stage processes inherit that selected override too.
A supported owner must be prepared before launching.

Launcher conformance tests always select this checkout's built
`$CARGO_TARGET_DIR/debug/engram` (or `target/debug/engram` when unset), never an
installed binary. A standalone focused Node test therefore needs a prior
`cargo build --bin engram` on the same input. The full gate's ordinary Rust phase
already builds that executable before the Node suites. Questly and Phoenix use
TermAl's launcher; their switch to this owner is validated separately.

Git applies each repository's effective line-ending, attribute and ignore
configuration, including global settings, when it reports changed paths and
emits patches. The reader creates no scratch or configuration files. It
disables configured filesystem monitor commands for source queries.
The reader neutralizes clean, smudge and process drivers it discovers before
a repository's status and patch reads. A filter needed for a path makes
capture return `input_unavailable` and name the driver. Inactive drivers leave
the source identity available. Git queries share the caller's deadline and
the existing metadata and stderr limits.

Compare dirty identities within the same checkout on the same host, where
Git's effective configuration governs what it sees as a change. Cross-host
equality is defined for clean committed input. The CLI conformance fixtures
exercise actual checkouts with CRLF, local overrides and conditional includes
using isolated Git configuration under `target/`.

After execution, the commit lane's `results.input` keeps stage outcome separate
from input eligibility. The outcome is `clean`, `input_changed` or
`input_unverified`. Only complete source identity
equality and passing stages set `eligible: true`; unavailable post-run input
never does. An ineligible run exits nonzero and its machine record says
`overall=failed`, even when every stage passed. The reason is `input-changed`,
or `input-unverified` when capture was unavailable. A newly created non-ignored
untracked file is an ordinary source identity mismatch. The automatic check has
no separate debris disposition. Before/after identities remain complete in
`results.json`. For the new format, a digest mismatch is reported as a Git delta
change.

Eligibility is not host verification or landing approval.
The host reads the shared committed-input shape; the additional tree field
is launcher provenance, not an independent host tree validation. Detached
workers, recovery and notification retries retain the admitted input lane.

The extended JSON v1 contract requires a coordinated owner/launcher cutover.
For this change's gate, first use a clean checkout of the last shipped launcher
with its compatible owner to build the candidate binary by absolute
`--manifest-path`, writing the build target outside the inspected source root.
This bootstrap is operational setup, not candidate validation. Then run the
candidate's own launcher with an absolute `ENGRAM_SOURCE_BINARY` pointing to
that exact candidate build. Tests select that candidate build too. Admission
never builds an owner or searches PATH; unavailable source observations refuse
focused as well as full runs.

Land and install the new owner in the agreed window with the TermAl consumer
change. Refresh each remote runner's repository-local pin to the landed owner
and record its build and executable identity. Preserve the previous compatible
pin for already admitted runs and older seven-field launchers/test refs: those
launchers reject the added field, while this launcher requires it. Give each
such run its explicit compatible immutable owner path through completion;
finish or stop any run using a mutable installed path before replacing that
binary. Do not change an admitted run's saved owner path. No compatibility shim
or automatic fallback is provided. The landing record names the install order,
runner pin updates and remaining older candidates; retire each old pin when its
last recorded run or consumer need ends.

`node scripts/test-launcher.mjs full --request-message-id MESSAGE_ID` or
`node scripts/test-launcher.mjs focused --request-message-id MESSAGE_ID -- COMMAND ARGS...`
selects one retained native or relayed request of the matching mode under TermAl. Native
`mailbox-message-...` and opaque `relay-message-...` spellings are accepted
without rewriting the selector. The host validates the retained request;
the launcher requires the existing exact GET to echo the same
`run.requestMessageId` before capture and again at execution admission,
including detached workers. A missing or different echo, an unconfirmed host,
standalone execution or a changed admitted selector refuses execution. The
flag is immutable in registration only when present, so
ordinary request identities and their fallback behavior stay unchanged.

This selector depends on TermAl's retained-request (K3) producer. Fixture and
parity checks establish the launcher's refusals and confirmation behavior;
they do not establish end-to-end remote verification or host credit before
that producer ships and a real run demonstrates it.

Use full mode with `--input commit` for landing except for Markdown-only
changes, which need only the independent reviews. Staged inputs are for
focused correction checks. See [Required Quality Gates](../.agents/skills/engram-integration/references/gates-and-review.md#required-quality-gates).

Commands are argument arrays, not shell strings. Name `pwsh -NoProfile -File`
or `sh` explicitly for shell scripts. Full mode chooses the correct Rust runner,
as two test stages: `rust` and `rust-scale` (which runs the claim, root-delta
and planning scale families in parallel in one `--lib` pass), then the Node
integration gates. Each Rust phase saves
its own terminal exit, timestamps, counts and log before the next phase starts.
A later failure or interruption preserves earlier results and leaves later
phases unrun; recovery settles the existing run without executing phases again.
The Rust wrappers accept a leading `--phase NAME` selector (`ordinary`, `scale`,
`scale-claims`, `scale-roots` or `scale-planning`). Missing, unknown or extra
selector arguments exit 2 before the harness runs. With no arguments they
run `ordinary` and `scale`; other Cargo arguments still run once.
Both full and focused modes clear inherited `RUSTUP_TOOLCHAIN` overrides,
leaving selection to Rustup. A directory override at the repository root still
takes precedence over `rust-toolchain.toml`; `rustup show active-toolchain`
reports the selection. Removed names and values
are recorded in `results.json` as `clearedToolchainOverrides`. To intentionally
use another toolchain for a focused check,
pass it explicitly, e.g. `focused -- cargo +nightly test ...`.
On Windows, the launcher sets `PSModuleAnalysisCachePath` to a full filename
under the worktree's `target/tmp/launcher-powershell/<run-id>/` before starting
PowerShell. Identity queries, ordinary stages and the detached full-run job
helper receive that setting, replacing inherited spellings case-insensitively.
Queries outside an executing run use their own query scratch directory.
The cache stays enabled; AppData, HOME and the caller's environment are unchanged.
A linked or non-directory cache path refuses any Windows run before PowerShell
starts, retaining its saved registration and planned unrun stages. Contained
runs report `helper-start-failed`; other runs report `launcher-error`.
Full mode probes Cargo components; both modes check required executables before
expensive stages. For a focused external
integration requiring a supplied binary, add `--require-binary-env VARIABLE`
before `--`; the variable must contain an absolute executable path that passes
`--version`. No test command formats source, installs binaries or restarts a host.

Each invocation creates a unique directory below Git's `review-runs` metadata
directory (also works with linked worktrees). `request.json` identifies commands,
owner, absolute root, the `full` and `detached` flags, and the admitted complete
`sourceId`. `detached` defaults to `false`; `--detach` records `true`, while
`--notify` alone leaves it `false`. The module's `startDetached` requires a request
created with `detached: true` and refuses a foreground request before starting a
worker or changing its files. `input.json` contains `{root, sourceId}`.
The existing `completion.request.json` retains the same admitted value. The worker
compares it with its actual before/after observations; it does not make a second
content fingerprint. Retain the launch receipt and manifest locator before
yielding. Source and index must stay unchanged.
`results.json` records stage exits, timestamps, full log paths and bounded
diagnostics. The Clippy stage also records its JSON warning count and bounded
findings with diagnostic codes, messages and file/line/column locations. The full
JSON output stays in the stage log; an incomplete or truncated warning report is
explicit. This report never changes the native process exit or the stage's
pass/fail result.
Every stage records `cwd`, the absolute request root, from its initial
`unrun` state through running and completed states; stages left unrun retain it.
A completed test stage records its parsed counts under `tests`. Known counts for
a focused direct `node --test` command also carry `tests.runner: "node-test"`.
Unknown counts omit that runner field and the `passed`, `failed`, and `ignored`
fields. Full-mode stages omit `tests.runner`, including direct Node stages with
known counts, and retain their stage-kind contract. Stdout/stderr
go directly to logs, never through a terminal stream. Automatic completion,
notification, default `summary` and `recover` print metadata only, followed
by the executor's closing record where applicable. Warnings, errors, stack
traces and saved diagnostic excerpts stay in the artifacts. Failed-stage
excerpts enter context only through explicit bounded failure inspection;
warnings from successful stages are available in their saved logs.
For directly launched `cargo test` and the exact repository Rust phase commands,
counts sum outer Cargo runners identified by `Running … (executable)` or
`Doc-tests …` boundaries. A `Running` frame keeps its first libtest announcement;
unequal child announcements without summaries are excluded from the total.
It needs one matching outer summary; equal-count child announcements or extra
summaries make attribution unknown.
A `Doc-tests` frame may contain sequential complete announcement/summary pairs,
as edition-2024 rustdoc runs merged and standalone doctests separately. Each
pair's total must match its own announcement, and no pair may open before the
previous one closes. At the next Cargo boundary or EOF, at least one pair must
be complete and none left open. Any overlap or invalid pair discards the whole
frame's numeric count. Missing, malformed or overflowing evidence also stays
unknown. Other commands use the conservative generic summary parser even
when their output resembles Cargo. Every readable complete summary still
contributes its failed count, including a child whose numeric attribution is
unknown.
Filtering does not decide success: actual process exits do, with one addition.
A test stage whose runners' complete summaries count failed tests is failed
even when its command exited 0.
A failed command stops subsequent stages, which stay explicitly unrun. A stage
name consists of lowercase letters, digits and hyphens. Exceptions fail the
run;
a killed process writes no terminal result, and its run is never a pass.

`results.json` also carries `heartbeat: { at, everyMs }`. The launcher writes
it when it creates the run and again when the run is admitted, then refreshes
`at` every `everyMs` milliseconds, during a long stage too. The default is
10 000; `ENGRAM_LAUNCHER_HEARTBEAT_MS` sets another cadence from 1 000 to
600 000. A reader tells running from interrupted without trusting the recorded
`pid`, which a killed launcher leaves behind and the system may give to another
process. A run with no terminal result is running while `heartbeat.at` is at
most three intervals old, and never less than one minute plus two intervals,
so a launcher blocked for up to a minute without a beat, in an identity
query, still reads as running. While the terminal save waits for the stop
lock and the last stop check, the saved running record's heartbeat keeps
moving; the terminal save stops it. Once it is older the run is interrupted: the launcher
has most likely stopped. A system sleep or clock change can also age a
heartbeat, and a later beat then shows the run running again. `summary`
reports a fresh heartbeat as `RUNNING` with reason `no-terminal-result`, and a
stale heartbeat as `INTERRUPTED` with reason `heartbeat-stale`, distinct from a
confirmed recovery's reason `interrupted`. For a stale heartbeat, the
blocker, with reason `interrupted`, names the recorded running stage when that
name is valid. A run with no terminal result and no valid heartbeat is
reported as `UNKNOWN` with reason `no-terminal-result`. `summary` shows a
`BLOCKER` line only when the launch declared a next transition
(`--next-owner` with `--next-action`) and the verdict is not `PASS`. Saves of
`results.json` retry a refused rename for up to a minute, with one `warning:`
line after ten seconds, as Windows can refuse one while another process holds
the file open; a heartbeat save tries only briefly, since the next beat
repeats it. That retry is file I/O and never reruns a test. A stage still
running after ten seconds writes one `warning: stage run` line to stderr;
nothing stops a stage for its time.
The snapshot checks are boundary checks, not proof against transient edits.
Automatic runs report the source owner's ordinary Git normalization and
ignored-path limits. Line-ending-only changes erased by Git normalization
can be invisible. A filter that Git needs to apply makes the source
observation unavailable. Known intervening edits still invalidate a run.
Artifacts use owner-only POSIX modes (0700 run directory, 0600 files).
Windows uses its ACLs.
Long launcher errors keep a bounded excerpt in the result and attempt to retain
the full diagnostic in an exclusively created `worker-error-<uuid>.log` file.
The excerpt names that file, or explicitly reports that its write failed.
Diagnostic retention never prevents saving terminal stage facts and never
appends to a stage's output log.

A run whose launcher ended without saving a result can be recovered, which
saves for it the terminal result of an interrupted run:

```bash
node scripts/test-launcher.mjs recover RUN_DIRECTORY
```

Before it reports ready, the process that executes the stages records itself in
`results.json` as `executor: { pid, created }`: its process id and the creation
time the operating system gives for it. On Windows that comes from the system's
own `powershell.exe` under `SystemRoot`, never a copy found by name; on Linux
from `/proc`; on macOS from `/bin/ps`, never one found on PATH, run in UTC and
the C locale so that every query gives the same text. Other systems give a start
time that moves when the clock is set, so there an existing process reads as
unknown, and a run is recovered only once no process has its executor's id. The
executor also records `host`: its platform, host name and, on Linux, its process
namespace. When that query fails, the executor records `created: null` with the
reason in `unidentified`. `recover` asks the system for that process by id,
never by command line. Only the system's own answer that no such process exists
counts as gone: on Windows the query's, and elsewhere signal 0, which sends
nothing; a process that has ended but is still held, a Linux zombie or a Windows
process some handle keeps open, is gone too. A status or `ps` query that fails
for an existing process leaves it unknown. On Windows a process the query may
not open, such as a system service that took a dead launcher's id, is asked of
WMI through .NET, with no module loaded by name. WMI gives its creation time to
the microsecond, in local time with its offset, which the launcher applies
itself. That process is the recorded executor only when the recorded time cut to
the microsecond equals it, and an executor records only an exact time of its
own. When the process is alive with the same creation time, `recover` refuses,
whatever the heartbeat says. It refuses too when the query cannot answer, when
the run has not yet published its executor, when that record or its creation
time is malformed, when `results.json` describes another run, and when the
executor ran on another system or in another process namespace, or recorded a
creation time this system does not give, since its id means nothing to a query
made here. A refusal changes no file and exits 1. When no process has that id,
or the id now names a later process, the run is settled with the result TermAl's
launcher writes for an interrupted run and its reader already reads: `state:
"failed"`, `exitCode: 1`, `interrupted: true`, `ended` at the time of recovery,
and an `error` that begins `interrupted:`. The stage that was running is failed
with `outcome: "unknown"` and an `error` that begins `interrupted:`; it gets no
exit code, signal, end time or test count. Finished stages keep their fields and
logs, and unrun stages stay unrun. A `recovered` record adds where the run
stopped (`stage`, `startup`, `between-stages` or `finishing`), the stage, when
it was recovered and what the system answered. A run recorded before executors
were recorded names its id alone, with no host, so its id is asked of the system
running `recover` unguarded; it is recovered only when no process has that id.
An executor that could not ask for its own creation time records `created: null`
and is likewise recovered only when no process has its id. A terminal run is
left as it is, so recovering twice changes nothing. `recovery.lock` in the run
directory serialises recoveries and is released after every attempt, a failed
write included; a lock left by a killed recovery makes the next one refuse and
name the file. Under that lock `recover` reads the result again after the system
has said the executor is gone, so a result the executor saved just before it
ended is kept. `recover` never kills, reruns or notifies, and prints no record
line. `summary` shows a recovered run as `INTERRUPTED`, never as a pass or an
ordinary failure. Its elapsed time is unknown: recovery's end timestamp is
not the time its executor finished.
Refusals print closed cause tokens (`executor-alive`, `executor-unknown`,
`executor-unpublished`, `executor-unidentifiable`, `executor-elsewhere`,
`results-mismatch`, `results-unreadable` or `recovery-lock-held`) and the results locator. The lock
case also prints the lock's locator; no system-query diagnostic prose is echoed.
`results-unreadable` means the result file is missing, unreadable or invalid
JSON. `summary` and explicit inspection report the same condition as
`FAIL launcher: results-unreadable`, with the results locator.

Foreground and detached launch receipts both print the run directory, manifest
path and `basis=source_id` before waiting for completion, without dumping the
complete identity into context. Foreground mode
prints this after execution admission and before running stages, so the parent
can retain recovery details while using its host's process-completion wait.

Under TermAl, both full and focused runs register through the host's existing
test-run endpoint before publishing the admitted input. Implicit input selection
reuses the same capture for admission. The worker checks it again before running
stages. The initiating session
owns the registration; a different `--notify` recipient does not change its
project. Registration and a detached worker's confirmation share a one-minute
budget, and one still waiting after ten seconds writes a `warning:` line. For foreground and different-session notification runs, outside TermAl
or when that handshake is unavailable or unconfirmed,
the command still executes and retains its ordinary result and notification
retry behavior, unless it selected a retained request with
`--request-message-id`. Selected runs require confirmed registration and
matching selection at both launch and execution; they never use standalone
or unconfirmed fallback. Durable registration need not yet be indexed.

`results.json`, the launch receipt, `summary` and the notification disclose the
registration disposition. `registered-but-not-indexed` means durable registration
was confirmed but the host index was not; TermAl can admit a wait from that
durable registration. An ambiguous registration reply stays unconfirmed even
if the host indexes the run later. Registration, indexing, completion delivery
and host check credit are separate; a registration receipt promises no credit.

For a TermAl root session starting its own run, the first example runs a
Coder's focused check and the second runs the Merger's queued landing gate.

```bash
node scripts/test-launcher.mjs focused --input commit --detach -- node --test scripts/test-launcher.test.mjs
node scripts/test-launcher.mjs full --input commit --detach
```

The worker confirms registration, then registers exactly one wait through
`POST /api/sessions/{TERMAL_SESSION_ID}/test-run-waits` before announcing
readiness or running stages. It saves the acknowledgement as `results.json`
`hostWait`. Both indexed and registration-only runs use this route. The
receipt says `completion=host-test-run-wait` and names the wait. During
[/review-changes](../.claude/commands/review-changes.md#2-launch-focused-checks-for-review),
register the independent review pair's wait as well before ending the turn.
The host resumes the initiating session with the result. Do not also call
`termal_resume_after_test_runs`, mail yourself, relay through a peer, or poll.
Pending waits survive host restart; Stop and archive still consume them.
This route requires the genuine inherited `TERMAL_SESSION_ID` and
`TERMAL_BASE_URL`, but no mailbox executable. Delegation children cannot use
host run waits; they run checks in the foreground.

Own-run detachment refuses before stages when registration is unavailable
(`own-run-registration-unconfirmed`), the wait is refused
(`test-run-wait-refused`), or its acknowledgement is uncertain
(`test-run-wait-unconfirmed`). The receipt retains result/log paths and any
bounded HTTP refusal diagnostic instead of claiming a completion wake.
The wait request has its own one-minute budget and a 65,536-byte response
limit. A timeout or lost response may mean the wait was persisted. Wait POSTs
have no deduplication contract: do not retry them automatically or rerun tests
to repair delivery. Retain the original run and report the uncertain outcome.
`summary`, `recover` and `notify` never register another wait.

An existing root worker can deliver a focused check to another session.

```bash
node scripts/test-launcher.mjs focused --input commit --detach --notify COORDINATOR_SESSION_ID -- node --test scripts/test-launcher.test.mjs
```

The worker must inherit its genuine `TERMAL_SESSION_ID`, `TERMAL_CLI` and host
connection configuration. Never supply someone else's identity; self-send is
refused before detachment. On Windows `TERMAL_CLI` must be an absolute `.exe`
path, not a `.cmd` or `.bat` shim. `STARTED` is emitted only after the child
has acquired its execution lock and read its run files; failures of those
admission steps return to the caller before it is told to yield. Subsequent
command validation and preflight failures arrive in the terminal completion
message. A duplicate execution never overwrites
the original owner's results. The detached process has no terminal handles and
saves results before
sending a stable-key mailbox message through `--message-file`. End the agent
turn after the launch receipt. No sleep/status/log-tail loop or watcher agent.
If admission fails after the request can be read, the caller can receive an
error without `STARTED` while the coordinator also receives the saved `FAIL`.
These describe the same run, not two executions; use its run directory to
inspect the failure before deciding what needs correction.
Actual survival after turn end and wake delivery must be verified on the host;
`STARTED` alone is not proof of either. User Stop and host dispatch restrictions
still apply. For one's own detached run, use the host-wait route above.
Foreground mode remains available for a blocking process-completion wait.
Where no completion wake exists, disclose that limitation.

Stop a superseded detached run from the worktree that launched it:

```bash
node scripts/test-launcher.mjs stop RUN_ID --actor SESSION_ID --reason "input superseded"
```

On Windows, stop requires a newly launched full gate whose request declares
`windows-job-v1`. Each command starts suspended, joins an owned Windows
Job Object without breakaway permission, then runs. The supervisor retains the
job through parent exit and confirms that no members remain before returning.
On macOS and Linux, new detached focused and full runs declare `posix-group-v1`.
Each command has a living helper that leads its own process group; ordinary
children inherit that group. Only that helper sends terminating signals, to
its own group. A stop sends TERM, then KILL after a one-second grace. Normal
command exit instead initiates immediate residual-group cleanup. Worker loss
closes the private control channel and initiates the same cleanup. After the
helper exits, the worker only observes the group until it is absent; it never
signals a recovered numeric PID or group. Darwin EPERM alone is not success:
helper exit/reaping and a group probe returning ESRCH are both required.
Workloads receive no private helper IPC descriptor. A helper-initiated stop
without a controller request fails the stage even if the workload exits zero.
POSIX containment covers only this group. Descendants that deliberately leave
it with `setsid` or another group are not chased, and forced death of both
worker and helper cannot guarantee descendant cleanup. Windows retains its
stronger detached-descendant containment. Legacy runs, foreground runs and
unsupported platforms refuse stop requests.

The POSIX stop fixtures use a broker outside the helper's group as a surviving
witness. The fixture owns that broker and awaits its exit during cleanup;
helper exit is awaited separately from IPC closure.

The stop command accepts a run id, never a PID or directory. It retains the
first actor, reason and request time. These are asserted attribution, not
authenticated identity. A receipt means **requested**, not stopped. Only the
owning worker stops its current command, including preflight commands; it waits
for job or group cleanup and saves a nonpassing terminal result through its ordinary
completion and notification path. No later stage starts. Completed stages and
logs remain intact. A stop accepted before the final terminal save wins even
if the final command just exited zero. A completed run is a no-op with a clear
message, and a repeated pending request returns its original intent.

The existing wire classification is retained: `state: "failed"`,
`interrupted: true`, `reason: "stopped"`, a nonzero integer `exitCode`, and
`ended`, with attribution in `stop`. The summary begins `INTERRUPTED`; the v1
machine record reports `overall=interrupted reason=stopped`, never a pass. The
stop command emits no execution record. On Windows, a stopped result records
the accepted stop intent. Read `runCleanup.confirmed` for the state of cleanup.
`results.json` also records cleanup on the affected command when the job was
interrupted or its cleanup could not be confirmed. Earlier receipts confirm
only their own commands. Historical stopped results with no `runCleanup`
are shown with unconfirmed cleanup. The summary and notification retain the stop
and show whether cleanup is confirmed, the
last observed process count when available, and the disposition. For unconfirmed
cleanup, retain the run evidence and contact the run owner. The terminal stop
command still only reads the saved result.
An invalid stop request reports `stop-request-invalid`; one that stays
unreadable through a minute of transient read refusals, with one `warning:`
line after ten seconds, reports `stop-request-unreadable`. A requester whose post-publication temporary-file
cleanup remains refused receives a `warning:` line, while the published stop
intent remains available to the worker.
Outside an accepted Windows stop, unconfirmed cleanup reports
`process-cleanup-unconfirmed` in the result, summary and notification. On
Windows, after a normal stage exit whose `TerminateJobObject`
succeeded, cleanup observation warns once after ten seconds in the stage log
and waits for the OS to finish job rundown rather than failing an otherwise
completed run on a real one-minute cutoff (a failed `QueryInformationJobObject`
call still reports `process-cleanup-unconfirmed` immediately); an operator stop
(including one arriving during cleanup) or a launch/assignment failure keeps
the one-minute confirmation allowance and reports the residual count on expiry.
On POSIX, helper receipt validation runs before any group wait so a missing or
invalid receipt reports `process-cleanup-unconfirmed` immediately, and group
disappearance observation keeps its one-minute confirmation allowance with one
`warning:` line after ten seconds, rather than waiting forever. A POSIX helper
that does not close within a minute and a second of a stop, warned after ten
seconds, is also unconfirmed.
Missing helper outcome or cleanup-initiation proof remains uncertainty even
if the group is absent. This does not
promise that an OS call itself can be interrupted. A helper startup failure
before any workload launch attempt instead reports `helper-start-failed`.
The inbox PowerShell helper uses fixed inline command text, with paths and
arguments passed as data, so loading it does not require changing execution
policy for script files. A policy that forbids compilation can still refuse
startup. Compiler scratch uses the worktree's `target/tmp/launcher-jobs/` and
is removed after helper exit; the workload receives the prepared stage
environment, including its TEMP, TMP and PSModulePath.

Stop-lock removal retries transient file-sharing refusals for a minute, with
one `warning:` line after ten seconds, as do the removal of a stop request's
temporary file and of the Windows helper's compiler scratch. A stop or terminal
save still waiting for the stop lock after ten seconds writes one `warning:`
line to stderr. A worker that cannot
acquire the stop lock within one minute rechecks the latest retained intent
and saves its terminal result with a warning; a leftover caller lock cannot
silently discard completion or notification. It never deletes that lock on a
guess about its owner. This fallback does not certify an intent that another
caller has not yet published.
A dead worker is not killed or declared stopped from stale disk PIDs; use the
existing recovery procedure. Synchronous source identity reads may
delay stop consumption, so there is no immediate-stop latency promise.

When an interrupted detached Windows `windows-job-v1` full run is missing its
cleanup receipt (before or after `recover`), inspect whether the original
command owner could still be running without creating launcher scratch or
mutating any file:

```bash
node scripts/test-launcher.mjs inspect-supervisor RUN_DIRECTORY
```

`recover` writes an interrupted result and is not a read-only inspection.
`inspect-supervisor` performs a single write-free, side-effect-free check on
the recorded Windows host (using `SystemRoot` PowerShell with
`PSModuleAnalysisCachePath=NUL` and empty `PSModulePath` so no scratch or
module-cache file is created even on a read-only checkout), with no polling,
process termination, or gate start/retry.
Because the fixed PowerShell job bootstrap receives the job specification
through environment variables rather than command-line arguments, the absence
of a run ID, worktree path, or stage name in a command line proves nothing.
For a negative result, query ordering is mandatory: `inspect-supervisor` first
confirms on the recorded host that the original executor cannot still spawn a
supervisor (using the existing executor creation-time identity semantics,
including coarse WMI microsecond precision), and only then issues one
unfiltered WMI query for all direct children of the original executor PID
(`Win32_Process WHERE ParentProcessId = <pid>`, with no process-name or
command-line filter). Checking children first can miss a supervisor spawned
before executor exit. A reused PID alone does not exclude a surviving child of
the older executor; a live `powershell.exe` or other direct child candidate,
ambiguous child ownership under PID reuse, a failed/partial/inaccessible read,
a clock anomaly, or an unidentifiable/cross-host record prints
`WINDOWS_SUPERVISOR HOLD` with closed cause tokens and retains the hold.
When the original executor is gone (or its PID was strictly reused by a later
process) and the subsequent unfiltered direct-child query completes with zero
rows, `inspect-supervisor` prints `WINDOWS_SUPERVISOR ABSENT_OWNER` with
`scope: original-executor-and-direct-children-only` and
`scheduler-action: check-resource-overlap-before-scheduling`. That scoped
negative finding covers the original executor and its direct children rather
than indirect descendants or unnamed kernel job handles; together with the
private non-inheritable kill-on-close job and separate workload and
resource-overlap checks, it can support scheduling independent work without
defaulting to a host reboot while the scheduler retains the release decision.
In all cases, the runner preserves every original file unmodified, keeps a
missing stage/MCP verdict, cleanup receipt, and `sourceIdAfter` unknown, never
treats an empty active run index alone as sufficient to release a hold, and
never grants gate credit or alters host restart verification or stop authority.

Recover an existing run at completion, without rerunning its tests:

```bash
node scripts/test-launcher.mjs summary RUN_DIRECTORY
node scripts/test-launcher.mjs notify RUN_DIRECTORY
```

`notify` is only for a recorded notification target, using the original root
identity. It resends the same saved body and idempotency key, not the tests.
The metadata-only sign-off keeps the host's exact `PASS RUN exit=0` verdict
line and unquoted `results: PATH` locator. Immediately after those two lines,
each stage has a metadata-only `<name>: <state> exit=<code> log=<absolute path>`
line in stage order. The log locator is derived from the run directory and
validated stage name; no log contents or saved diagnostic text are copied.
An invalid name yields `unknown-stage: unknown exit=unknown log=unknown`.
Missing or unsafe integer exits are `unknown`; states use the closed summary
vocabulary. A saved stage marked `passed` needs a zero exit, no error and no
counted test failures to retain that state. A safe nonzero exit, error or positive
`tests.failed` or `tests.failures` makes it `failed`; a missing, invalid or
unsafe exit makes it `unknown`. A signal still takes precedence as
`interrupted`, followed by an unknown outcome and an unrun stage.
This classification is a read-only projection; it does not rewrite `results.json`.
An unrun stage's locator may name a log that does not exist yet.
A stage's success describes that stage alone. Its `passed` line can appear
beneath an overall `FAIL` when the input changed after the command succeeded.
The overall verdict decides whether the run passed; no successful stage
overrides it. Host validation of source identity and test credit is a separate
requirement, not a property established by the printed stage line.
The supported focused (one stage) and full (twelve stages) modes put every
stage within the first 32 physical lines. Larger saved runs retain every
stage in order, without that placement guarantee. TermAl's text recognizer
accepts lowercase letters and hyphens in stage names and `passed` or `failed`
states; digit-containing names remain valid launcher metadata but do not
promise host recognition. Text alone never establishes test credit.
Separate lines give numeric stage
and recorded-preflight counts, the `source_id` basis and its
`matched`, `mismatch` or `unknown` boundary comparison, a fixed reason code,
and launch-to-terminal wall-clock elapsed time when its timestamps are valid.
Missing, invalid or reversed timestamps give unknown elapsed time; a recovered
interruption gives unknown elapsed time with a recovery-end basis. Stage counts
are not test counts. Test-count evidence remains in `results.json` and the
executor's machine record. A known source identity mismatch or contradictory
saved success never renders PASS. These boundary comparisons cannot detect
transient edits or establish host test credit.

Every source identity difference, including a newly untracked path, is
`input-changed`. The complete admitted `request.sourceId`, actual
`results.sourceIdBefore` and actual `results.sourceIdAfter` must all validate
and be structurally equal for a matched comparison. Missing, malformed or
unavailable values cannot produce PASS. Stage results remain the observed
results even when the source check fails. The comparison uses the admitted
value held in memory during execution, never a stage-rewritten `input.json`.
Ignored files are excluded by the shared owner. Changes to ignored files or
Git administrative rules that leave the complete `source_id` unchanged are
outside this equality check. A rule change that exposes a non-ignored delta
changes the value and fails the check.

Activate this launcher only after TermAl's sourceId-aware readers are running
following its restart; hold landing until then. Registration retains its existing
request shape. Source IDs are complete objects, not digest substitutes. Existing
host record and response bounds still apply: an owner observation fitting its
1 MiB envelope does not promise that duplicated before/after identities and stage
metadata fit a host's total record limit. Oversized evidence stays unavailable
or ineligible; no identity is truncated to manufacture equality.

Supply optional `--item TEXT` and paired `--next-owner SESSION --next-action
TEXT` before the command separator. The item is an opaque display string;
the transition names its next owner and exact pending action. Both flags are
required together. Their strings are stored unchanged in optional
`request.item` and `request.nextTransition: {owner, action}`; the existing
`request.owner` still names the launching session. Item and owner are limited
to 256 UTF-8 bytes, action to 2000, all nonblank without CR/LF. Owner addresses
cannot start with `-` or have outer whitespace. Duplicate or invalid flags
are refused before a run is created. CLI metadata flags consume the next
argument as their value but refuse values beginning with `--`. The launcher
publishes `request.json` once before execution, including when input capture
fails. It also saves the admitted display metadata in
`completion.request.json` before execution. All subsequent summaries,
recovery summaries and first notification publications use that snapshot,
so rewriting or breaking `request.json` cannot change the displayed transition.
The single launcher publishes its complete snapshots by rename before worker
admission; creating a run does not require hard-link support. A publication
failure saves a terminal failure where possible and prints its results locator.
These files are retry material, not filesystem protection against another
process writing the run directory.

`ITEM`, `NEXT OWNER` and `NEXT ACTION` lines use JSON-quoted strings, escaping
Unicode line separators too. A declared action is echoed on every verdict;
it is a pending transition, not permission to execute past a failed gate.
Non-PASS verdicts with a declared transition also include a `BLOCKER` JSON object with a closed reason
(`stage-failed`, `runner-failed`, `interrupted` or `no-terminal-result`), stage
identity where relevant and numeric exit or null. It contains no diagnostic
text. An absent transition produces no invented owner or action.
An absent item is printed as `item: undeclared`.
A terminal passed result with an unverified input comparison stays `UNKNOWN`
with reason `input-unverified`. Its blocker uses `no-terminal-result` with
`basis: "input-unverified"`: there is no verified terminal verdict to act on,
even though a result file exists. It does not report a runner failure.
An inconsistent saved success stays `FAIL`. A stage with definite failure
evidence selects a `stage-failed` blocker. Otherwise its `runner-failed`
blocker carries `basis: "input-changed"` for conflicting source identities or
`basis: "contradictory-result"` for a contradictory result, even with exit zero.

When `--notify` is supplied, the launcher sends the same frozen body to its target and also to
a declared next owner distinct from both that target and the launching
session. The target uses `engram-tests:RUN_ID`; the second recipient uses
`engram-tests:RUN_ID:next-owner`. Retries keep both intents unchanged and
attempt both recipients even when one send fails. Duplicate targets and
self-sends are suppressed. A launching holder that names itself registers
the existing `termal_resume_after_test_runs` route for the run; until persisted
host waking is implemented, the coordinator relays the frozen sign-off to
a launching holder that is neither recipient, with a stable per-run key.
Persisted host waking of the declared next owner is pending a separate host
implementation; it is not shipped by this launcher change.
The agreed host UI contract distinguishes an active detached runner using
its existing run id, launch timestamp and running stage, and shows the pending
transition from the request. Host support and actual continuation must be established on
that host; neither a launch receipt nor a mailbox receipt proves execution.
Self-mailbox delivery remains refused. No polling or new scheduler is added.

Explicit failure investigation selects one failed stage or preflight probe:

```bash
node scripts/test-launcher.mjs summary RUN_DIRECTORY --stage rust --max-chars 2400
node scripts/test-launcher.mjs summary RUN_DIRECTORY --stage preflight:cargo-version --max-chars 1000
```

The excerpt comes from saved diagnostic/error fields, not a fresh test run.
Its text is bounded by `--max-chars` (1–6000 characters, default 2400), with
results and log locators; a missing excerpt is stated explicitly. A saved stage
whose contradictions project as failed can also be inspected. Stages that remain
successful or unrun cannot be inspected this way. Inspection changes no file and
emits no machine record. Excerpts are not redacted. Do not put secrets in gate
output.

Previously frozen detailed messages retain their original bytes and key on
retry; presentation changes never rerun tests. A historical run without a
target snapshot pins its then-recorded single target before its first resend;
later request rewrites cannot retarget it, and no next-owner send is added.
New runs pin the original
notification recipients in `notification.target.json` before execution, so
a later request rewrite cannot retarget a retry. The body uses launch metadata
captured before stages run. Sender equality checks asserted session context,
not authenticated identity.
Notification errors do not erase test results. `notification.json` retains the
latest attempt's receipt, including per-recipient deliveries for two targets
and aggregate `ok` (false if any send fails). The top-level `code` still
describes the original target's send, so use `ok` for the whole attempt;
each send's separate log remains available.
The notification body is written to a unique temporary file, then published
without replacement through a hard link. Filesystems without hard-link support
refuse notification publication; test results remain available. An interrupted
write leaves a temporary artifact rather than a partial retry body. This does
not add a power-loss durability guarantee.
An unreadable request cannot supply a notification target, so it fails startup
without a `STARTED` receipt. A killed process or unwritable results directory
cannot guarantee completion delivery; a run without terminal results reads as
interrupted once its heartbeat is stale and never as a pass. `recover` can settle
it as failed and interrupted only when its recorded executor is confirmed gone.
`execution.lock` prevents a second execution of the same run directory, not
separate launches; the caller owns repository-level serialization. After a
crash, recover its artifacts and classify
the failure before choosing a new run. Diagnose actual failures and repair them
within the authorized scope, then validate the changed input; never retry blindly.

A detached worker (`--detach`) refused because `execution.lock` already exists
reports
`FAIL launcher: execution-lock-held`; other failures to create that lock report
`FAIL launcher: execution-admission-failed`. Any other error escaping the worker
boundary reports `FAIL launcher: worker-runtime-failed`. For all three failures,
the worker attempts to save its stack and cause in a separate, exclusively
created `worker-error-<UUID>.log` in the run directory, without replacing the
admitted owner's artifacts. Its stderr prints `worker-diagnostics: PATH`, or
`worker-diagnostics: unavailable` if the file cannot be written. Worker-error
logs and `launcher.log` are not redacted; do not put secrets in gate output.

With `--detach`, the worker's stdout and stderr go to `launcher.log`; inspect
that file for the failure token and diagnostic locator. If the spawned worker
fails before the startup handshake, the caller gets
`FAIL launcher: worker-startup-failed` and a `launcher.log:` locator, without a
`STARTED` receipt. The escaping-error handler
does not send a completion notification or update `results.json`. Results may
therefore remain `running`; once the heartbeat is stale, `summary` reports the
run as interrupted. For a nonterminal run, `recover` requires a published executor
confirmed gone and otherwise follows the refusal rules above. A failure before
executor publication leaves `recover` refusing with `executor-unpublished`, even
after the heartbeat is stale; retain the startup failure and diagnostic artifacts
as failure evidence. An `execution-lock-held` refusal leaves the admitted owner's
run to be read or recovered on its own terms. Any already saved terminal results
remain available. Inspect the worker-error file explicitly for the stack and cause.
These separate diagnostic files are specific to the detached worker boundary:
an error escaping foreground execution instead reports
`FAIL launcher: request-or-runtime-failed` without saving a worker-error log.

If Git cannot resolve the run directory, the launcher reports
`git-run-directory-unavailable` with guidance to run from a repository worktree
with Git available. This refusal happens before a run directory is created,
so there is no run artifact to inspect.

#### Record for the host

A process that executed the stages and waited for them ends its stdout with a
record of what ran: one line per stage in stage order, then one overall line.
The human summary above it is metadata-only. The detached parent prints no record,
because its run has not finished; `summary`, `recover` and `notify` never print
one, so a saved run cannot be replayed as a new one. A detached worker writes
its record into `launcher.log`, which is a file like `results.json`.

```text
test-launcher/v1 run=ID stage=NAME kind=KIND state=STATE exit=EXIT
test-launcher/v1 run=ID stage=NAME kind=test state=STATE exit=EXIT executed=N passed=N failed=N ignored=N runners=N filtered=yes|no
test-launcher/v1 run=ID stage=NAME kind=test state=STATE exit=EXIT executed=unknown why=TOKEN runners=N filtered=yes|no
test-launcher/v1 run=ID overall=passed|failed|interrupted scope=full|focused stages=N [reason=TOKEN]
```

Fields are separated by single spaces, in this order, and no value contains a
space. `ID` is the run id, the name of the run directory. `NAME` and `TOKEN`
match `[a-z0-9][a-z0-9-]*`. `stages` is the number of stage lines, and every
line carries the same run. The format is agreed with TermAl, which reads it;
change it only together with that reader.

The record supports little, and that correctly. It gives test counts for
runners whose exit the launcher can rely on: `cargo test` and `node --test`
started by the launcher itself, and the stages of full mode, whose wrappers
are this repository's own and pass their runners' exits on. It reads runner
summaries and nothing else: no line of a log is taken for a test or for a
failure. A summary is known by its shape alone. Text of that shape which a
test prints at the start of a line, such as the forwarded output of a runner
it started itself, cannot be told from the stage's own summary. The generic
parser counts it with the stage: it can add to the counts and fail a stage.
Direct `cargo test` and the repository Cargo phases use the attribution
described above: an extra complete summary in a `Running` frame makes the numeric
count unknown instead of adding to it. `Doc-tests` frames accept only complete
sequential pairs and reject observable nesting or interleaving. Text parsing
cannot prove that a byte-identical forwarded transcript is the frame's own
output; Cargo markers and rustdoc's timing epilogue are printable text too.
In either mode, a forwarded summary cannot hide a failure, because the stage's
exit and every readable complete summary's failed count still count. Verbose
Cargo output or test output resembling a Cargo boundary or libtest announcement
can also leave a framed stage without a known count.
Quiet Cargo (`-q`, `--quiet`, or `CARGO_TERM_QUIET`)
omits frame markers, so a direct `cargo test` stage has no known count and reports
`incomplete-summary`. A framed refusal never falls back to generic parsing.
Text that begins like a summary line but does not read as one makes the count
unknown. Node's TAP reporter prints every line a test writes, and every
diagnostic, behind `# `, and its default reporter prints a top-level
diagnostic behind `ℹ `; so a test that prints a line beginning with `tests`
under TAP, or gives such a diagnostic, leaves its stage without a count. So
does a coverage run: with `--experimental-test-coverage` Node prints its
coverage table behind the same mark, one row per directory, and a covered
directory named `tests` gives a row that begins like a summary line.
A wrapper that may run anything and end as it likes, `npm test` included, is
not a test stage; it runs as before and the record claims nothing about its
tests.

- `kind` is `test`, `build`, `lint`, `typecheck` or `other`. Full mode assigns
  it per stage: `fmt` and `clippy` are `lint`, `check` is `build`, `rust`,
  `rust-scale`, `freeze`,
  `mcp`, `control` and `parity` are `test`, `docs` is `other`.
  Focused mode takes it from the command: `cargo test` and `node --test` are
  `test`; `cargo clippy` and `cargo fmt` are `lint`; `cargo check` and
  `cargo build` are `build`; anything else is `other`. A `node` command
  that names more than one `--test-reporter` is `other`: each reporter
  prints a summary, and the log would count the tests once for each. For
  `node`, `--test`
  counts only among Node's own options, before `--` and before the script,
  and only after options the launcher knows; after one it does not know the
  command is `other`, because `--test` could be that option's value. Only a
  `test` stage carries counts.
- `state` is `passed`, `failed`, `skipped` or `interrupted`, and comes from
  the stage's process: it passed when the process exited 0. `exit` is the
  number the process exited with, or `none` when there is no exit code: the
  stage was skipped after an earlier failure or never started, the command
  could not be spawned (`failed`), or a signal that the launcher observed
  ended it (`interrupted`). One thing besides its exit fails a stage: its
  runners' complete summaries counting failed tests. Such a stage is `failed`
  and keeps the exit it had, so `state=failed exit=0` is possible. A child
  ended by a signal behind a wrapper that turns it into an exit code, such as
  `scripts/test-temp.mjs`, is `failed` with that code.
- Counts are read from the stage's complete log after it closed and are sums
  over the stage. `runners` is the number of complete runner summaries summed:
  one libtest `test result:` line per test binary and doctest run, one summary
  block per `node --test` process, from its TAP or its default reporter.
  `executed` is `passed` plus `failed`; ignored, skipped and todo tests are
  `ignored`. A failing test marked todo is todo to its runner, which counts
  it so whatever mark its reporter prints.
- `executed=unknown` means the log gave no complete count, and `why` names
  the first reason met: `not-run`, the stage was skipped or never started;
  `no-summary`, as when compilation fails, the reporter is one the launcher
  does not read, or the log could not be read; `incomplete-summary`, a
  libtest runner that announced its tests and printed no result, a TAP
  stream that started and printed no summary, or a summary cut short; in Cargo
  mode, also a frame without an announced and summarized runner or a
  `Doc-tests` frame with an open pair at its end;
  `malformed-summary`, a summary line that does not read, its first line
  included, or one longer than 16,384 characters; `inconsistent-summary`,
  totals that do not add up or, in the generic parser, a result that does not
  account for the tests announced; `ambiguous-summary`, in a `Running` frame,
  an equal-count child announcement, an extra complete summary, or an
  announcement after a result; in a `Doc-tests` frame, overlapping
  announcements or a duplicate result; in either frame, a Node summary or a
  result whose total differs from its announcement. That last case stays
  ambiguous even when no child output was observed; `cancelled-tests`;
  `benchmarks`, a nonzero
  libtest `measured` count. A line longer than 16,384 characters is known by
  its beginning: it is a summary line when it lies inside a Node summary or
  begins as a summary line does, and any other is passed over like any other line of
  the log. A later complete summary does not take a reason back. Complete
  summaries found beside an incomplete one still count in `runners` when
  their attribution is valid (Cargo frames whose attribution became uncertain
  are excluded), and never stand for the stage. An unknown count by itself
  fails nothing: the stage's state is still its exit; an unreadable log does
  not fail the run.
  The failed tests of every complete summary whose failed count reads are
  kept, whatever its other numbers say, so a stage whose count is unknown
  still fails on them, as when a summary counts both cancelled and failed
  tests. It is the reader that asks every test stage for a
  complete count. The log is read in bounded memory. Node's default reporter
  prints no line when a runner starts, so a Node runner that ended without a
  summary is visible only through its exit.
- `filtered=yes` means a part of the tests was selected: a runner reported
  filtered-out tests, or the stage's own command line names a selection. For
  `cargo test` that is a test name, a target or package option (`--lib`,
  `--bin`, `--test`, `--doc`, `-p` and the like, `-pNAME` included, and
  `--all-targets`, which runs every target but not the doctests),
  `--ignored`, `--skip` or `--exact`; for `node --test` a test file,
  `--test-name-pattern`, `--test-skip-pattern`, `--test-only` or
  `--test-shard`. Other options, with their values, change how tests run and
  not which. The command line is known before a stage runs, so a skipped
  stage says it too. A selection made through the environment, such as
  `NODE_OPTIONS`, is not visible. The ordinary `rust` stage of a full run
  selects no tests by name or target, though on Windows its isolated
  data-branch pass reports filtered-out tests and so makes it
  `filtered=yes`; the `rust-scale` stage
  selects by target and name, and the four Node stages each name their test files. The
  stage list records those selections whether or not the stages ran; a
  runner's reported filtered-out count also makes `filtered=yes`. `scope=full` says the
  prescribed stage list ran, not that no runner filtered.
- `overall` covers validation only: the stages and the complete source identity check.
  A failed completion notification changes the process's exit status, not the
  record. `reason` is given when the run did not pass: `stage-failed`,
  `stage-interrupted`, `preflight-failed`, `spawn-failed`, `input-not-clean`
  (the commit lane refused before execution), `input-unverified` (no safe
  after-run capture), `input-changed`,
  `request-selection-unconfirmed` (a selected request lacks the exact host
  confirmation), `request-selection-changed` (the admitted selection changed),
  or `launcher-error` when no more specific refusal was recorded. A
  prerequisite probe that fails or cannot be started, and a stage's command
  that cannot be found, are `preflight-failed`: every command is looked up
  before any stage runs, so every stage is `skipped`. `spawn-failed` is a
  command that was found and that the system refused to start; its stage is
  `failed`.

The machine record carries no source identity value; the launcher's complete
`source_id` observations remain in its JSON records. Its boundary check alone
does not grant host execution credit. A killed launcher prints
no record. Neither does a run whose id or whose stage name is not a token of
the grammar; the command line cannot produce one, only a caller of the
module. Each stage's kind and selection, the scope, and whether to notify
are the ones read before the first stage ran; a stage that rewrites or
breaks `request.json` changes neither what the record says of it nor
whether the record is printed. New runs pin the notification's target before
execution. A stage that removes the run directory or makes `results.json`
unwritable leaves the run without saved results, like any unwritable
results directory, and then no record is printed: a host reads its absence
as unknown. The lines are text that any command
could print, so they are not evidence by themselves: a host may treat them
as such only for a command it recognised as this launcher at its path
inside the checked root, from the output of that process, and it records
test evidence under its own name. TermAl's reader counts a run as passed
tests only when `overall=passed`, no stage is `failed` or `interrupted`,
every `test` stage is `passed` with a numeric `executed` and `failed=0`, and
at least one of them has `executed` of one or more. Any `reason` means the
run did not pass, and any `why` that there is no count. A record that does
not parse means unknown.

A run directory is a live worktree's file: it stays in that worktree's Git
admin directory and leaves only when the worktree is removed; nothing prunes
it, and no sweep touches it. Before the worktree goes, a run must have
terminal results, its outcome must have been recovered and recorded, and any
pending notification or review use must be resolved. A run that an open task
still needs is copied first, into the main checkout's Git-ignored
`.evidence/<landed commit>/<worktree name>/review-runs/<run id>/`, with its
bytes verified; that retained copy is governed by the repository rule in
[Work only in the repository folder](../.agents/skills/engram-workspace/references/cleanup.md#work-only-in-the-repository-folder): it is removed once every
task it serves has closed, unless an open task records a concrete need and
its end. Never remove a worktree with a running or unrecovered run, pending
notification or review use, or still-needed evidence that has not been
copied and verified; inspect these conditions first. A run's
notification-retry data lives in its directory and goes with it. Do not
remove the whole `review-runs` directory as a shortcut.

### Test temporary files

Rust and Node fixtures live in this repository's own `target/tmp/engram`,
never in the operating system's Temp folder: test homes stay inside the
repository. Node derives the repository from the location of
`scripts/test-temp.mjs` and Rust from `CARGO_MANIFEST_DIR`, so each checkout or
worktree keeps its own fixtures, whatever `CARGO_TARGET_DIR` says. A launcher
chooses the run root once; Rust accepts that root only when it is this
repository's own `target/tmp/engram` child. Every run owns a unique
`run-<pid>-<random>` subtree beneath it. Rust tests use the shared
`test_support::temp_home` guard; Node gates use `scripts/test-temp.mjs`. Each
owns and removes only the unique fixture it created. Rust launchers pass their
owned `ENGRAM_TEST_RUN_ROOT` to child test processes; direct Cargo tests choose
a process-unique run root and remove it when the last fixture closes. Close
database handles and child processes first. Struct fields drop in declaration
order, so a fixture directory must follow its store fields.

Every recursive delete in test support goes through one guard per runtime,
`test_support::remove_fixture_dir` and `removeFixturePath`. The guard is
anchored to this repository's `target/tmp/engram`, whatever root its caller
passes. Before deleting anything it refuses a root that does not resolve below
that anchor, a path that is not strictly below its root (compared by path
component, so `root-evil` is not below `root`), and any symlink or junction on
the way from `target/` down to the path, including one above the root. It
checks again before every attempt; what remains is the moment between the last
check and the delete itself. Neither guard creates anything before checking
that `target/` and `target/tmp` are not links. The final removal of an empty
run directory is not recursive and is checked the same way: the run directory
must be a direct child of the anchor, and neither it nor any step from
`target/` down may be a link. After a refused fixture removal, Rust leaves the
run directory alone. On Windows a test keeps each
runtime's run root short enough that the deepest SQLite files stay under the
260-character path limit. Git run by Node tests, or by a run launched through
`scripts/test-temp.mjs`, stops at the run root (`GIT_CEILING_DIRECTORIES`), so
a fixture without its own repository never resolves to this checkout; a direct
`cargo test` sets no ceiling, and no Rust test runs Git.
Each guard retries transient removal failures within a bounded budget: Rust
waits 10, 25, 50 and 100 ms (185 ms), and Node retries `EBUSY`, `EMFILE`,
`ENFILE`, `ENOTEMPTY` and `EPERM` up to five times, waiting 25 to 125 ms
(375 ms). A refusal is not retried. Each reports the path and OS error if
cleanup still fails. This does
not close another owner's SQLite handle or excuse a broken lifetime.
The open-handle and field-order regressions prove the sharing-violation cause
on Windows only; POSIX permits removal while a SQLite handle is still open.

Rust wrappers (`scripts/test-temp.mjs`) and Node fixture gates do not snapshot,
compare, or audit temporary directory entries for the run verdict: `source_id`
before and after is the only comparison of the source input. Each test removes
only its own owned fixtures after child processes settle, and at exit
`cleanupRunRoot()` removes the run directory non-recursively only while it is
empty and link-free. A nonempty run directory (for example, holding harmless
residual entries) is left alone without failing a passing command or masking a
real failure, launch error, or interruption. Sibling runs and any other entries
under `target/tmp/engram` are never swept, and there is no age-based sweep.
Fingerprint test repositories use this same fixture ownership, including
cleanup when repository initialization fails.

Build artifacts are separate: leave `CARGO_TARGET_DIR` unset to use the
worktree's `target`, or select another non-Temp build directory. Never put a
dogfood build target under user Temp. Use the repository's stable toolchain;
an inherited `RUSTUP_TOOLCHAIN` can override `rust-toolchain.toml`.

Fixtures from builds before this layout may remain under the system Temp
folder's `engram` directory, and a checkout still on such a build keeps adding
them. No gate cleans them, and agents never delete outside the repository. A
person may delete an old `run-*` directory there by hand once no test run uses
it. This guide deliberately gives no command for that: a pasted directory name
is parsed as code, and path checks can be led out of the folder. Builds from
before that `engram` directory left unnamed `.tmp*` folders directly in Temp;
they cannot be told apart safely from other programs' folders, so leave them.

After updating to a build that adds a rebuildable projection, an existing
development store can refuse until `engram doctor --repair-projections` is run
once. The Cut A gate lookup adds the rebuildable
`objects_work_evidence_gate_name` expression index, and Cut B adds the
rebuildable `objects_project_memory_key` expression index plus its advisory
advertisement table. Project-memory revisions make that lookup nonunique and
add the rebuildable unique `objects_project_memory_root` index, reserving each
key only at its canonical root. Repairing them does not rewrite canonical objects.
The advertisement table is discardable delivery bookkeeping rather than
canonical memory state: repair drops its acknowledgements, so each session may
receive one harmless content-free memory-count reannouncement afterward, and a
session whose host supplies a context generation is directed once more to
list its memories.

Every gate must pass. A failure is investigated and classified as a product,
test, or environment defect; it is never normalized by retrying until green.

The claim-mutation scale test asserts maximum canonical, work-event, and item
decode budgets per operation. Those counters bound Engram's canonical and
projection materialization work and remain stable under foreign host load.
The test prints p95 wall-clock latency as diagnostic evidence but does not
assert it; the separate `work_next` scale test also asserts its decode and
response-size budgets.
These deterministic counters do not bound every possible SQLite query-plan
regression; p95 remains visible until a portable SQL-work counter can replace
that remaining diagnostic gap.
This contention-robust contract is recorded in the
[roadmap](roadmap.md#v1--close-the-loop).

Documentation-only changes: verify all relative links resolve and that docs
stay consistent with the [specification](spec.md) — the spec is normative;
briefs explain.

## Git policy

Conservative by default: **no commits or pushes without explicit
authorization**, which is Greg's word or, for commit, push and install, the
standing approval in [Authority and Git](../.agents/skills/engram-integration/references/landing-authority.md#authority-and-git), or, for a
candidate commit only, its candidate-commits bullet, or, for a test ref or the
data branch only, [remote test refs and data sync](../.agents/skills/engram-integration/references/test-refs.md). Without any of these, at
handoff report changed files, validation performed, and proposed next
commands, then wait.

For a remote landing gate, follow the Test refs bullet in
[remote test refs](../.agents/skills/engram-integration/references/test-refs.md#test-refs-for-remote-runs). The Merger records the
eligible candidate's complete `source_id` before pushing the exact commit as
`refs/heads/test/<item>-<commit8>`. The first eight hex digits of the commit id
supply `<commit8>`. Use the ordinary commit message format. The Merger compares
the runner's admitted, before and after `source_id` values with the pre-push
record.

## Review cadence

Before proposing a landing, run the delegated review workflow on the clean
candidate commit. Use two independent reviews, Codex and Claude, with at most
one Kimi stand-in for an unavailable reviewer. Review findings that warrant follow-up work
become Engram items, not inline TODOs.

## Documentation conventions

- The [specification](spec.md) is normative. Feature briefs under
  [`docs/features/`](features/README.md) explain single pillars and defer to
  the spec on conflict.
- Cross-link documents both ways when one references another.
- Never put work refs in source-code comments, identifiers, or user-facing
  copy — code comments explain the invariant in self-contained language.
  Work refs live in Engram, commits, and review notes.
- Deferred capabilities (see [roadmap](roadmap.md)) are documented where they
  belong and clearly marked deferred — never silently omitted, never
  presented as shipping.

## Terminology

Use the spec's vocabulary consistently: *memory* (identity), *version*
(immutable record), *packet* (delivery unit), *task* (local operational
unit), *work claim* (fenced execution responsibility), *cursor* (ordered task-feed
position), *contribution* (one participant's finalization input), *report*
(frozen publication artifact), *receipt* (adapter's durable publication
acknowledgment). Don't introduce synonyms.
