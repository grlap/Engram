# RecordBinding TLA+ Suite

Bounded TLA+ model comparing `current` vs `proposed` verification record-binding rules across benign same-holder claim recovery, claim renewal, relabelling, root re-naming, host restarts, and unsafe holder takeover or source changes.

**This is a bounded model check, not an unbounded proof.**

## Model (`spec/RecordBinding.tla`)

Tracks claim `(holder, active, fence, revision, generation, source)`, test run `(runState, runHolder, runSource, runWork)`, and verification record binding `(recordFence, recordRevision, recordGeneration, recordState)`:
- **`Safety`:** an accepted record always belongs to `owner` on work `W` with `acceptedSource = runSource`.
- **`Live`:** under `AllowUnsafe = FALSE` and fairness, a passed run by `owner` on source `S` eventually reaches `recordState = "accepted"`.

## Configurations (`cfg/`, 4 configs total)

| Config | Rule | `AllowUnsafe` | Checks | Expected outcome |
| --- | --- | --- | --- | --- |
| `current-safety.cfg` | `"current"` | `TRUE` | `TypeInvariant`, `Safety` | **Pass** |
| `current-live.cfg` | `"current"` | `FALSE` | `TypeInvariant`, `Safety`, `Live` | **Expected violation of `Live`** (reproduces terminal rejection after benign binding changes under the `"current"` rule) |
| `proposed-safety.cfg` | `"proposed"` | `TRUE` | `TypeInvariant`, `Safety` | **Pass** |
| `proposed-live.cfg` | `"proposed"` | `FALSE` | `TypeInvariant`, `Safety`, `Live` | **Pass** |

## Running

From `specs/tla/record-binding/spec/` (keeps JVM temp files and TLC metadata under `target/`, and suppresses tracked `*_TTrace_*` generation):

```powershell
$repo = (git rev-parse --show-toplevel)
$jar  = if ($env:TLA2TOOLS_JAR) { $env:TLA2TOOLS_JAR } else { "$repo/target/tools/tla2tools.jar" }
$tmp  = "$repo/target/tla-runs/record-binding-proposed-live"
New-Item -ItemType Directory -Force -Path $tmp | Out-Null
java -Xmx1g "-Djava.io.tmpdir=$tmp" -cp $jar `
  tlc2.TLC -noGenerateSpecTE -workers 2 `
  -metadir $tmp -config ../cfg/proposed-live.cfg RecordBinding
```
