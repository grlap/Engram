# Upgrading Engram across a host

> **Design only.** These `engram upgrade` invocations are planned. For a
> cutover today, use the [host checklist](../host-checklist.md#before-upgrading-cut-over-each-store).
> [Spec §8](../spec.md#8-interfaces) governs the interfaces. Related procedures
> cover [readiness](host-readiness.md), [full store migration](full-store-migration.md)
> and [offline cutover](offline-store-cutover.md).

A successful probe from a login shell can miss the entire running workload.
On DL560 the shell found the new Engram while TermAl's MCP and control
processes used another executable and a separate home containing four stores.
The operator needs to see both installations, preserve the chosen stores
and verify the clients that actually reopened them.

## Operator contract

| Proposed invocation | What the operator gets | When to run it |
| --- | --- | --- |
| `engram upgrade` | Inventory of stores, clients, executable paths and unresolved mappings | During normal operation, read-only |
| `engram upgrade --candidate <release>` | Target checks, per-store decisions, space estimate and required interruptions | During normal operation, read-only |
| `engram upgrade --candidate <release> --prepare` | Rehearsal results and a private receipt | On explicit request, while clients continue working |
| `engram upgrade --apply <receipt>` | Revalidated plan, operator stop points and journal location | In the agreed window for live changes |
| `engram upgrade --recover <journal>` | Verified progress per store and executable, next safe step or refusal | After a pause or interruption, using the printed journal |

Dispatch `upgrade` before ordinary project resolution and store admission.
Inventory needs neither a project marker in scope nor a preselected home.
It can locate installations from a login shell even when the current
work store is missing or refuses the login build. Resolve each discovered
project separately for the checks that need it.
Inventory and planning create no home, database, binding, session, journal
or backup. They never repair, perform a writable audit or retry writable.
SQLite may coordinate through shared memory and create an empty WAL on an
existing database. The read path writes no database or WAL bytes.

### Find the stores and the clients

1. Start with configured homes and project markers, default locations,
   launcher settings and the host's running client records. Enumerate every
   store in each home, including ones with no current consumer. Reconcile
   this list with the operator's expected projects and any additional homes.
   Report inaccessible locations and unrecognized stores. A process listing
   alone cannot establish complete coverage.
2. For each CLI route, MCP server, control process, agent and background
   launcher, show the configured executable and home, the executable and
   build actually loaded where running, and the home, project and database
   actually selected. Show unknowns explicitly. Running a new process at
   the same path only checks the next launch.
3. Match canonical paths and physical file identities. Count one physical
   store once and retain all routes to it. Keep distinct stores with the
   same project ID in different homes separate. Flag conflicting aliases,
   path policies and links unsafe for replacement. Never pick the newest
   store, combine histories or redirect a client to resolve ambiguity.
4. Use the global `--home` option before `upgrade` to select a home
   explicitly. Keep the other routes visible. Include every store sharing
   an affected install or restart in the plan. If any are missing, stop
   until the operator separates the routes or supplies the complete scope.
   Require a unique, confirmed mapping before preparation.
   On DL560, check all four TermAl stores even if the shell's project passes.

**Required host interface.** On Linux, macOS and Windows, the launcher
supplies its configured routes. For each running MCP or control client,
TermAl must expose a read-only record of the process instance, launch
path, build reported by that process, resolved home, project, database
and current readiness. Other supervisors must supply equivalent facts.
Bind readback to the same instance or report a restart and refresh the
inventory. This is a host integration prerequisite. A project's last
writer cannot supply these facts.

Use Linux `/proc`, macOS process APIs or Windows process enumeration
to cross-check process identity and executable location where available.
The Windows cutover census supplies a stop check only. The operator can
add missing homes and configured routes. Neither a process name nor an
operator's expected route proves what a live client loaded. Leave an
unverified client visible as unknown and block the affected plan until
the host can confirm it or the operator resolves the discrepancy.

**Check each launch before it can write.** Bind the expected executable,
build, home, project, path policy and physical database to the launch.
The host must start that exact executable. Before any writable open,
the process must check its effective selection against the binding using
read-only operations. Hold the route stable through admission. This
includes control startup, which can replace a session's connection token before
its first reply. A later status check cannot undo that write.

Require this guarantee for new CLI, MCP and control launches throughout
the upgrade, including interim and restored routes. An existing reader
can use a host-enforced equivalent only if it binds the same facts before
any write. Check support during planning. On mismatch or missing support,
keep the route disabled, report the discrepancy and correct the launch
configuration or obtain compatible client support before retrying.

### Choose a path before taking downtime

Use a trusted, already built release. Read `source_id` from the release
record supplied alongside the artifact. Check the target platform,
expected build diagnostics, paired client protocol, install destinations
and availability of the working old executables. For the Windows plan,
record each artifact's reported `source_revision`, `build_fingerprint`
and `schema_reference`. An unstamped build can legitimately report
`source_revision` as `unavailable`. Its release record still supplies
provenance. Never stamp a binary or hash an executable or store file.
Identify the reviewed change class for each source-to-target transition.
Unknown provenance, class or required client support blocks the plan.
Keep staging separate from every executable clients can launch.
Only probe builds known to support read-only readiness.

Read each existing store's normalized schema reference with the read-only
schema probe. Report the source reference, the owning build, the target
build's schema reference and the applicable durable format markers. Run
both owning and candidate builds' `readiness --json` with each exact home,
project marker and path policy. Check receipt version, exit, identities,
policy and refusal code. Use the candidate's top-level result. Its build
reference describes that executable even on refusal. A schema marker of
`1`, an equal reference or a successful readiness check alone cannot tell
whether row meaning or a projection derivation changed.

Require the retained source reader to admit the store. A missing or
ambiguous change classification stops planning. Resolve the whole
set before acting. An unresolved store blocks live changes across the plan.
Report the affected store, failed check and remedy. Apply the first
matching rule across all candidate results.

| Observation | Decision |
| --- | --- |
| Incomplete inventory, missing schema reference, unexpected identity, unsupported receipt or any refusal except `different_build_schema` and `projection_repair_required` | Stop. Restore the correct route or reader, resolve access or health first and plan again. Retry a busy store after contention clears. Never initialize a missing store as an upgrade remedy. |
| Durable row change or retirement, any candidate `different_build_schema`, or mixed durable formats | Require the existing full migration procedure for every live store in scope. Establish explicit conversion support for every source format before proceeding. |
| Only `ready` and `projection_repair_required`, with a declared projection change | Rebuild projections on **every** store, including those already reporting ready. |
| Only `ready` and `projection_repair_required`, no declared change to rows or projections | Repair only the stores reporting `projection_repair_required`. If all are ready, use the binary-only path. |

A mixture of ready and repairable stores is safe only when durable
compatibility is established for all of them. For example, with three
ready stores, one repair refusal and no declared change, only the fourth
needs repair. A declared change to projection derivation requires all four.

For mixed durable formats require a supported exporter and target import
conversion for **each** format, including any unchanged pass-through.
Identify an unsupported pair by its source and target references.
Retain the working build and obtain the matching converter before retrying.
Report `unsupported_conversion`
even if a generic export would succeed. Never infer a chain of releases or
substitute projection repair for conversion.

**macOS example.** If the candidate reports `different_build_schema`, keep
the executable that still opens the store. Show the observed and requested
schema references and the available conversion, or name the missing one.
For a supported pair, rehearse export with the source reader and import
with the target into a separate destination. Require a supported macOS
activation and recovery path as well. If only conversion is supported,
report that limit and leave the original installation in service. The
Windows cutover script cannot activate a macOS installation.

**Qualify activation separately.** During planning, match the exact
homes, install paths, source and target artifacts, conversion and rollback
requirements to a supported platform procedure. If conversion alone
is available, report `conversion_only`. A private conversion may be
rehearsed but its receipt cannot authorize a live switch.

For Windows migration, the existing offline engine accepts one live home
and one installation, the current user's `.engram` and
`.cargo/bin/engram.exe`. It requires the exact store census, a compatible
paired TermAl build, one source and one target release artifact, and a
conversion its version 2 plan and preservation checks support. Require a
local repository checkout with the PowerShell entry point and its helpers,
Node 24 or newer and a fresh short work path under **that checkout's**
`target/`. Check volume and link restrictions and version 2 recovery.
Include all Engram processes on that machine in the stop requirement.
Do not split a multi-home switch into independent calls to this engine.
An alternate home or a conversion outside its rules needs a different
qualified procedure even if rehearsal under `target/` succeeds.

**Check the installed Windows executable separately.** The engine's
rehearsal puts the old artifact at a private install path. Live cutover
probes the executable already at `install_path`, which may differ from
both the retained reader and the candidate. For example, the login CLI
may already have been upgraded while the stores still need the old reader.

During planning, fix the order of `projects` and the expected installed
fingerprint from the verified installation record. Run the installed
executable's read-only `readiness --json` against
the **first** source store with its live home, project marker and
`host_path_policy`. Require exit 0, `ready: true`, the expected project
and database, and a top-level `build_fingerprint` matching the plan's
`installed_build_fingerprint`. To qualify live activation, repeat this
probe on that project's private source capture during `--prepare`, using the capture
home and expecting the copied database path. The native live check
still runs against its fresh stopped capture.

If the installed probe is unsupported, refuses or disagrees, report the
failed check, expected identity and available observations. Where conversion
is supported, mark the route `conversion_only`. Keep clients in service
and re-plan once a compatible installation or another qualified procedure
is available. A passing rehearsal with the old artifact cannot clear
this refusal.

## Rehearse without stopping clients

On `--prepare`, repeat read-only checks for every store. Rehearse
replacement and restoration using private binaries. Only exercise the
store operations the plan calls for, in isolation.

| Path | Store copies and rehearsal |
| --- | --- |
| Binary only | No store copies or database-sized scratch. Record each readiness result and the executable rehearsal. |
| Projection repair | Capture only the stores selected for repair. Exercise rebuild, readback and restoration on the copies. |
| Migration | Capture every store in scope. Exercise export, conversion, validation and, where supported, activation and rollback in the private rehearsal area. |

Before writing, show peak space by volume for the selected path. Include
retained binaries and, where applicable, snapshots, private exports,
staged databases, temporary files, WAL growth and rollback material.
Account for overlapping jobs and files retained by rename. Stop if space
or a safe destination cannot be established.

Before creating sensitive files, restrict the rehearsal area, captures,
exports, pre-repair backups, receipts, journals and retained rollback
material to the operator's account. On Windows grant access only to that
user and SYSTEM. Verify permissions on creation and after moves. Refuse
an unsafe destination before placing data there.

To rehearse repair or migration while clients work, use a reader that
admits the **source** store and offers local read-only capture.
Qualify and release this capability for
each supported source format first. For an older installation that
lacks it, supply a separate compatible reader alongside the running
build, with the same source schema, admission rules and path policy.
Verify it read-only against each selected store and name it in the
receipt. Keep the installed build serving clients. A candidate that
refuses the old store cannot capture it.

Use the [read-only SQLite capture](off-host-backup.md#what-a-capture-does-to-the-live-store)
underlying `backup push`. Its `VACUUM INTO` reads one coherent snapshot,
including committed WAL data. Settle and check the private copy locally.
Do not run a backup push, use plain `engram backup` with its writable
opener, or copy a changing packet file by file. If the reader is missing,
report the required source release during planning and block data
rehearsal and apply. Each store has its own capture point.
Never attach a copy as a second live instance.

Give the operator the exact receipt path for `--apply`. A refusal identifies
the failed stage, whether anything changed and the next safe action.
The receipt binds the candidate and retained readers, selected stores,
client routes, path policies, source and target formats, change classes,
conversion support, activation procedure and per-store results. For
Windows migration include the ordered projects, install path, expected
installed fingerprint and results of the live-store and private-copy
probes. Mark any skipped probe and its reason. Include
capture points where applicable, space used, validation results,
outstanding stops and any refusal. Only a complete successful rehearsal
of the selected live path qualifies for apply. Keep the small receipt for
revalidation. Release rehearsal scratch after results are recorded and
diagnostic holds clear. **No rehearsal database is an activation input.**

## Apply from fresh state

1. **Recheck before interruption.** Serialize live upgrades and recovery
   across affected installations. Route an unfinished operation to
   `--recover` before starting another. Check the receipt against the
   release, inventory, source readers, client routes, platform support,
   free space and readiness again. For Windows migration repeat the
   installed executable check on the same first live store with the
   recorded policy and fingerprint before asking anyone to stop.
   Block cutover on failure. Changes to membership, Windows project order,
   binaries, format or required steps invalidate the plan.
   Re-plan and rehearse those changes. Ordinary work since capture is
   expected. Never require the live rows to match the rehearsal snapshot.
2. **Use the existing cutover window.** Display affected clients, expected
   interruption and the steps the operator must perform. For a compatible
   binary-only replacement retain the old executable and use the normal
   install path without stopping stores. Report old processes still
   running. Skip steps 3–5 and continue at step 6.
   For repair or migration, keep old routes available until the agreed
   window. For repair, only plan a pre-restart install if the candidate
   demonstrably refuses unconverted stores without writing. Otherwise
   require the agreed cutover plan before proceeding. Restore the old
   executable if the agreed restart is postponed. For migration wait for
   the approved offline window and keep the working installation until
   every conversion has passed. Route interim launches, including CLI
   hooks and new MCP children, explicitly to the retained old executable
   for each unconverted store. If that is impossible, refuse those launches
   and report the access gap. A same-schema change can pass ordinary open.
3. **Quiesce before changing stores.** Require the operator to stop all
   affected consumers and prevent reconnects and outside writers. Include
   every client sharing the restart. Confirm this exclusion before fresh
   capture and through verification. Recheck the actual stores, artifacts
   and plan under exclusion. If a writer remains, stop before modifying
   data. Use read-only checks here. If SQLite needs crash recovery, stop
   and preserve a byte-consistent main file and all sidecars under
   exclusion before retrying inspection. Resolve recovery separately and
   re-plan. Never escalate a refused read to a writable audit. Take the
   repair or migration branch below.
4. **For projection repair**, retain the old readers. Under continuous
   exclusion, take a fresh consistent backup of each selected store.
   Use the source-compatible read-only capture or copy the stopped main
   file and all its sidecars together. Keep each packet separate. Verify
   restorability with the old build on an isolated working copy, leaving
   the backup intact. Include that scratch in the space estimate.
   Finish all backups **before** any writable open of a live store,
   including the old build's `doctor --json`. Record fresh old-build
   readiness, audit and semantic baselines. Stop on a failed baseline.
   Run the candidate's `doctor --repair-projections` for each
   selected store with its explicit home and marker. Compare retained
   work and memory identities, attribution, positions and content
   privately, allowing only documented resets.
   Repair skips the exhaustive audit by default. Use `--verify-all` when
   required. Never run an old build's repair to undo a rebuild. Ensure
   the selected candidate is installed before reconnecting clients.
   Continue at step 6.
5. **For migration**, proceed only through a qualified platform procedure.
   The existing Windows route uses the handoff below. A conversion-only
   result stops before live apply. Capture fresh complete packets from
   the stopped stores. Use these captures, including committed WAL frames, for
   `migration export`. Run the supported `migration import`
   into new private destinations. Check import integrity, doctor and
   pending delivery results, preserved IDs and links, row and sequence
   comparisons, declared conversions and omissions, and target readiness.
   Finish every store before switching any. Preserve each original main
   file with its own `-wal`, `-shm` and `-journal` when present. Move the
   entire old packet aside before installing the new file at that path.
   Switch to the candidate and preserve the old binary. Use journaled
   same-volume moves with private permissions. A failed move never falls
   back to deletion.
6. **Verify before release.** Check installed executable identities, exact
   project routes, all-store target readiness and the procedure's semantic
   checks. Bind launches to the verified destinations, including the new
   physical files after a switch. A mismatch blocks release. Print the verified
   count over the expected count and the recovery location. TermAl restart
   remains an explicit operator action. The command never kills or
   restarts clients. At a handoff it prints the next operator action and
   the exact `--recover` invocation to continue from the journal.
7. **Verify the running system.** On the binary-only path, check new
   launches immediately. Report installation with clients pending while
   older processes keep working. After the operator's scheduled restart,
   continue verification with `--recover`. On all paths enforce the
   pre-write launch check and then read back the running build, home,
   project, database and readiness from the same process instance.
   Check MCP and control separately and verify the next CLI launch.
   Keep ordinary writes gated until acceptance where the
   cutover requires it. Report pending clients, mismatches or unavailable
   readback as incomplete. Completion requires all expected routes and
   stores to agree.

### Windows migration handoff

The offline engine performs step 5 and journals every store and
executable move. This design also requires a launcher outside Engram
that coordinates with `--recover` through the same upgrade lock and
private upgrade journal. Check this prerequisite during planning.
The existing PowerShell script alone cannot track an unissued action.

After quiescence, the upgrade command saves a unique handoff ID, the
exact private plan, fresh work path, home, install path, original file
identities and store census. Flush the handoff as **unissued** before
displaying the operator's launcher action and exiting. Displaying the
action never starts it. Only the designated launcher may issue it.

When the operator confirms that action, the launcher takes the upgrade
lock and checks the ID, unissued state, plan, window and continued
exclusion. Reject a stale, cancelled or already claimed action. Before
starting PowerShell, durably change the state to **launch attempted**.
If that write fails, do not start. The launcher runs the following
command once from the qualified checkout after every Engram process
exits. A waiting `engram.exe` would fail the live census.

```text
pwsh -NoProfile -File scripts/eo-cutover.ps1 -Plan <live-plan> -WorkDirectory <work> -Apply
```

Record the invocation, engine stage, refusal or interruption and any
native journal location against the handoff. Keep the lock through
exit and result recording. To resume after a pause or interruption,
use the retained tool's printed `--recover` command. First confirm the
launcher, PowerShell and any surviving engine have stopped. Keep clients
excluded while reconciling the result under the upgrade lock.

Before moving any live file the engine publishes a journal at
`backups/eo-<id>/journal.json` under the home. Look for the unique
operation matching the work path, home, install path and store list,
even if console output was lost. Resolve the `-Apply` handoff as follows.

* **Unissued.** An intact unissued record under exclusive launcher
  control proves the action never started, even if the tool stopped
  before displaying it. Require no conflicting invocation evidence,
  native journal or maintenance lock. Recheck the original executable,
  all store packets, routes and readiness. To continue, revalidate the
  receipt, window, fresh work path and continuous exclusion, then
  display the same launcher action and ID and exit. To abandon it,
  durably cancel the ID under the lock before returning the verified
  original routes to service. A subsequent attempt needs a fresh plan
  and ID.
* **Launch attempted, stopped before activation.** With no native
  journal, require positive evidence that this invocation stopped before
  publishing one. Examples include a confirmed failure to start the
  engine or a recorded export refusal on a private copy. Verify
  no pending native lock, continuous exclusion, unchanged original
  executable and complete store packets, and old-route readiness. Mark
  the outer attempt ended without activation. Return the original routes
  to service under the launch checks and re-plan after fixing the cause.
  A missing journal or a nonzero exit alone proves nothing.
* **Native journal present.** Match its state to the files even if the
  final console message was lost. For `activating` or `rolling_back`,
  hand off `-RecoverJournal`. Use it also to clear a retained maintenance
  lock on `complete` or `rolled_back` before proceeding.
  For `complete`, verify the new installation
  at step 6. For `rolled_back`, verify the original routes and close the
  attempt as restored. For `rollback_failed`, keep clients stopped for
  manual recovery.
* **Uncertain outcome.** Keep clients stopped for manual recovery if
  evidence conflicts, a required record is missing or issuance cannot
  be established. A launch attempt with neither a proven stop nor a
  matching journal is uncertain. Never retry `-Apply` to discover what
  happened.

Give each native recovery or rollback action its own ID bound to the
matched native journal and requested operation. Use the same exclusive
launcher and issuance checks. Revalidate that journal, its files and
continued exclusion before presenting an unissued action again.
Cancelling it leaves the underlying cutover pending. After an attempt,
reconcile the native state again before allowing clients back.

## Recover without guessing

Print the private journal location and recovery invocation before the first
live change, including a pre-restart install. Keep the recovery tool and
journal accessible independently of the executable being replaced. Flush
the versioned plan, original and destination paths, rollback material and
expected identities. For each store, sidecar, repair, executable and
handoff, persist intent before action and the verified result afterward.
Bind each native handoff to its recovery evidence. Mark the
consumer release boundary durably **before** allowing reconnection.

On `--recover`, take the same upgrade lock and reconcile the journal with
actual files, backups and clients. Show each completed, pending and
uncertain step. Verify continuous writer exclusion for any rollback of
store data. An interrupted write without a recorded result requires
readback before retry. Never repeat a completed move or infer success from
a missing file.

For a binary-only switch with active clients, record the release boundary
before installation. Recovery must allow for clients already using the new
build. A release blocks automatic store rollback. It still permits the
following executable-only recovery.

**Interrupted executable replacement.** For a compatible install or a
pre-restart repair install, record both moves and retain a working tool
outside the install path. Compare the install, retained and staged files
with the recorded identities under the install lock. If the old binary
has moved aside and the install slot is empty, finish the candidate move
only if it is verified and the planned launch conditions still hold.
Otherwise restore the verified old executable to the empty slot. If the
intended executable is already in place, verify it and record the result
without repeating the move. Stop for manual recovery on any unexpected
occupant or unverifiable state. This transition never restores stores.
Resume at step 6 for a compatible install or at the operator stop for
repair. A restored old installation ends that attempt after route
verification. For migration use the native journal instead.

| Last provable state | Next safe action |
| --- | --- |
| Before any switch or repair | If the old setup is intact, leave it usable. Revalidate before continuing. Discard stale staged data and recapture after any gap in writer exclusion. |
| Repair binary installed, waiting for the operator | If the window proceeds, verify the installed candidate and resume at quiescence. If postponed, restore the retained executable. Never swap stores from this state. |
| Interrupted store switch or repair, consumers still excluded | Use the underlying recovery procedure. Validate the entire reverse path before moving anything. Restore every affected old packet and binary together, using the pre-repair backup for a repaired store. Verify the old routes before returning to service. |
| Activation complete, no client resumed | Resume verification. If rollback is needed, use the recorded rollback procedure only while exclusion and unchanged files are proven. Preserve evidence of a failed repair first. |
| Clients released, later writes possible, or state uncertain | Block automatic store restoration. Finish outstanding client checks if activation is verified. Reconcile running clients and later data. Preserve all files and report the affected step for manual recovery if the state cannot be proved. |

For Windows migration use `-RecoverJournal` for interrupted activation.
It restores the old files unless activation was recorded complete. Use
`-RollbackJournal` for a deliberate rollback of a completed activation
only before release under the same exclusion. Keep unsupported
journal versions for their owning tool. Changed backups, unexplained file
changes, new WAL frames or an unsafe path block automatic rollback. Keep
consumers stopped if recovery cannot finish. If a required journal is
missing or damaged, recover manually. Process interruption recovery cannot guarantee
survival of disk failure. Keep live rollback material
and journals through readback and the required retention period. Remove
private exports, temporary stores and obsolete artifacts only after their
recovery and evidence obligations end. Report retained locations privately.
Routine output uses aliases, identifiers, counts, stages and remedies,
without row contents, raw child output or credentials.

## Implementation plan

1. **Inventory, planning and rehearsal receipt.** Establish the read-only
   host and client interface on each platform. Prove inventory works
   outside a project with no home selected. Implement discovery and
   the decision table, then class-specific rehearsal. Release and
   qualify the local capture
   reader for each source version before enabling online data rehearsal,
   including a companion reader for installations without that entry
   point. Prove the split CLI and four-store TermAl case, aliases,
   an unknown consumer, mixed readiness, an invalid
   candidate, a binary-only rehearsal without store copies and a
   refused conversion with no live changes. Cover a Windows rehearsal
   where the retained reader succeeds but the installed CLI refuses
   the first store. In a separate case, change the installed CLI after
   successful preparation and verify the recheck stops the cutover
   before any client is interrupted.
2. **Conversion support.** Qualify the macOS mismatch through the same
   planner. Demonstrate both a named refusal and conversion into a
   validated fresh destination with the original packet and executable
   still usable. Expose support per platform and format pair.
3. **Apply and recovery.** Consume the receipt, integrate the existing
   platform procedures and client readback. Prove a wrong-home control
   launch leaves the other store's connection token unchanged. Exercise
   interruption before and after each switch, including an empty install
   slot, a Windows refusal before journal creation and lost terminal
   output after activation. Pause before display and before launch.
   Prove that an unused action can resume or be cancelled, a stale
   action cannot run and uncertain issuance cannot trigger a second
   launch. Prove a write between rehearsal and
   quiescence survives, a failed multi-store switch restores the complete
   old setup, and recovery refuses to overwrite later work. Keep live
   modes unavailable wherever these guarantees are missing.
