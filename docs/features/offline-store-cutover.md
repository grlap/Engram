# Offline store cutover

The Windows cutover command prepares every store before replacing any active
store file or the installed binary. It supports the explicit conversion in
[full store migration](full-store-migration.md). It does not stop consumers,
restart TermAl, approve a migration, or enable execution policy.

The operator runs it only after migration approval, with TermAl closed and all
Engram consumers stopped. The coordinator must confirm that other hosts do not
write these stores. Keep consumers stopped until the command completes or
recovery finishes. A process census cannot prevent a new process from starting.

The [host upgrade design](host-upgrade.md) proposes one operator command
that reuses this procedure for supported Windows migrations.

## Paired TermAl build

The paired TermAl build comes first. Before this build lands, is installed or
is cut over, the TermAl build that will drive it must already:

- start the host channel only as `engram control --work-session`. The flag
  is mandatory, and there is no fallback: no other `engram control` form is
  served, and a host must not retry without the flag;
- never send `routing_token`: every work-session request is strict, so a
  frame that carries it is refused as `invalid_request`;
- not require any field that `readiness`, `doctor`, `control-policy` or
  restore output no longer carries, such as the removed turn, grant and
  assurance fields.

An older TermAl build fails against this build. This page does not record
whether such a TermAl build exists or is installed: the coordinators confirm
that from TermAl's own evidence before landing.

The integration owner supplies a private JSON plan (`engram-cutover-plan-2`)
and two immutable release artifacts: the existing build for export and the
final gated build for import. The plan records the build fingerprint, source
revision (`"unavailable"` on unstamped builds) and schema reference of each
artifact from readiness output — never on-disk file or executable SHA-256
hashes. The release profile and commit provenance must be supported by the
host build evidence (`source_id`); a plan field alone does not prove them.
Legacy `engram-cutover-plan-1` plans and `engram-cutover-journal-1` journals
are refused explicitly; recover any interrupted v1 journal with the v1 script
before upgrading.

## Rehearse on copies

Rehearsal is the default. Its source home must be beneath this repository's
`target/` and contain coherent copies of all stores, including existing WAL,
SHM and journal files. The command clones them into a fresh rehearsal home and
installs the old binary there before exercising the same activation and
rollback machinery. Operational files are never rehearsal destinations.

```powershell
pwsh -NoProfile -File scripts/eo-cutover.ps1 -Plan target/cutover/rehearsal.json
```

The plan has this shape; bracketed values are placeholders:

```json
{
  "format": "engram-cutover-plan-2",
  "home": "C:/github/Personal/Engram/target/cutover/copied-home",
  "install_path": "C:/Users/grzeg/.cargo/bin/engram.exe",
  "installed_build_fingerprint": "<installed build fingerprint>",
  "old": {
    "binary": "C:/github/Personal/Engram/target/cutover/old/engram.exe",
    "profile": "release",
    "build_fingerprint": "<build fingerprint>",
    "source_revision": "<source revision or unavailable>",
    "schema_reference": "<schema reference>"
  },
  "final": {
    "binary": "C:/github/Personal/Engram/target/cutover/final/engram.exe",
    "profile": "release",
    "build_fingerprint": "<build fingerprint>",
    "source_revision": "unavailable",
    "schema_reference": "<schema reference>"
  },
  "projects": [
    {"name": "Engram", "id": "github.com/grlap/Engram", "host_path_policy": "case_fold"}
  ]
}
```

Include every store in the selected home, with a distinct public alias. The
example's single project is illustrative; the actual manifest must pass an
exact store census. `host_path_policy` must match each store. Project ids select
the normal home-relative store directory; they never identify records.
For `old.source_revision`, copy the exact value reported by the old artifact's
`readiness --json` (older stamped builds report a 40-character commit; current
un-stamped builds report `"unavailable"`). In live mode, preflight runs
`readiness --json` with the currently installed binary against the first
private captured copy and refuses if its `build_fingerprint` differs from
`installed_build_fingerprint` (in rehearsal, it checks against
`old.build_fingerprint`). Staged artifact copies preserve modification
timestamps (`mtime`) so `executable_modified` and `build_fingerprint` stay
consistent without hashing any binary on disk.

The default short working directory is `target/e-<random>`. An explicit
`-WorkDirectory` must be fresh and beneath this repository's `target/`. Long
Windows paths are refused before import because import creates a temporary
store beside its destination.

## Approved live command

The live plan names the current user's `.engram` home and
`.cargo/bin/engram.exe`. The `-Apply` switch activates that plan:

```powershell
pwsh -NoProfile -File scripts/eo-cutover.ps1 -Plan target/cutover/live.json -Apply
```

The script refuses any running Engram executable before capture and checks
again before activation, between moves and before completion. A named Windows
mutex serializes supported cutover and recovery commands. The Node engine and
host helper are internal; use the PowerShell entry point with Node 24 or newer.
The census also refuses another cutover Node engine, including an engine whose
PowerShell wrapper exited unexpectedly.

Preparation makes private copies of each complete SQLite file packet and
exports those copies with the old artifact. It counts former complete-tree
`task_sync_import_planning` objects before any import. A nonzero count refuses
activation and reports counts using known public project aliases; unknown
project ids are labelled `unlisted`. It does not guess a conversion.

Independent store imports run in parallel. Every child finishes before any
failure returns or activation begins. Import itself performs its full
integrity, control, work and pending-delivery checks; the offline path does not
run a duplicate doctor. The script exports each new file and compares every
surviving column, row, value, storage class, blob representation, row order and
sequence high-water mark. It checks named retirement counts and reasons
and verifies readiness with the exact final artifact.

Both exports must contain a single `work_schema_metadata` row. The new export
must have exactly `singleton`, `schema_version` and `task_sync_durable_format`,
each set to the integer `1`. The old export may use the same format or the
legacy two-column marker without `task_sync_durable_format`.

With a legacy marker, the old export must omit `work_task_sync_planning_members`,
`work_task_sync_admitted_notes` and `work_completion_episode_bounds`. Import
reconstructs these three tables from retained history. The script checks
their column names in the new export and matches each row count, including
zero, against `ImportReport.backfilled_tables`. With a current marker, the
usual preservation checks apply to all three tables.

The only other permitted additions are `work_task_sync_import_heads` and
`work_task_sync_reconciliation_holds`, which must be empty when newly added.

The source packets and installed binary must still match their captured
`size:mtimeNs` metadata stamps. This check uses no on-disk file hashing
and cannot detect same-size rewrites that preserve timestamps, so consumers
must remain stopped throughout.

Console output contains fixed stages, public aliases, counts, artifact
identities and timings. Child stdout/stderr, SQL, row bodies and arbitrary
error messages are never printed or logged. Exports, prepared files and the
journal are private to the current Windows user and SYSTEM. They contain
sensitive data and must be retained through recovery, then removed according
to repository evidence-retention rules.

## Activation and recovery

All stores must pass before the first rename. Each original main file and
existing sidecar moves to `.engram/backups/eo-<random>/stores/<alias>/`; all old
sidecars leave before the new main file is installed. The old executable moves
to the same backup's `binary/` directory. Moves require the same volume and
never fall back to copy-and-delete.

The new main file and the new executable are prepared inside the private
work directory, whose protected access list grants only the current Windows
user and SYSTEM. A same-volume rename keeps a file's own access list, so the
activated main file and the installed executable keep that private,
protected access list too: they do not take on the permissions of the store
home or the install directory. This is deliberate: activation grants no
other account access to them.

Several files cannot be replaced by one filesystem transaction. Activation is
a journaled sequence while consumers remain stopped. A handled failure restores
every original packet and the old binary. A process interruption leaves a
flushed journal and a printed recovery command. This is process-interruption
recovery, not a guarantee against power loss or filesystem failure. If recovery
is refused or cannot finish, keep consumers stopped and preserve every file;
the command reports `manual_recovery_required` and the failing stage.

Completion prints the ready/total count, whole-command wall time and a one-line
rollback command. To roll back before any consumer has resumed:

```powershell
pwsh -NoProfile -File scripts/eo-cutover.ps1 -RollbackJournal '<printed journal path>'
```

To recover an interrupted activation, use `-RecoverJournal` with that same
path. Recovery restores the old files unless activation was already recorded
complete. It validates the whole reverse move sequence before restoring the
first file and can be retried after interruption. Empty new WAL/journal and
new SHM files are kept separately in the backup, never mixed with old packets.
Changed managed files, changed backups, nonempty new WAL/journal files, linked
paths or running consumers refuse automatic rollback. The command never
discards work produced after a restart. After consumers resume, use an
explicitly planned migration instead of this rollback.

After successful live activation, Greg restarts TermAl at the coordinated
moment. Run any separately requested post-resume doctor/canary through the
integration owner. Nothing in this command touches `.termal`.
