# TLA+ Formal Models

Bounded TLA+ specifications and TLC configurations for Engram's storage, record-binding, and multi-agent coordination protocols.

**Bounded model checks are not unbounded proofs.** Each model checks its stated properties only within the bounds and abstractions documented in its suite README and `.cfg` files.

## Suites

| Suite | Entry modules | Scope |
| --- | --- | --- |
| [coord/](coord/README.md) | `Coord.tla`, `CoordAcc.tla`, `CoordDelivery.tla` | Named waits, per-pair mailboxes, slot handoffs, acceptance-after-credit seam, and Coder-to-Merger delivery & final-gate return |
| [task-sync/](task-sync/README.md) | `TaskSync.tla` | Two-host Git folder exchange, crash/retry durability boundaries, journal retention, and convergence |
| [record-binding/](record-binding/README.md) | `RecordBinding.tla` | Verification record binding across claim fence, revision, and root-generation transitions |

## Running TLC

Provision `tla2tools.jar` (v1.8.0 or compatible, from the TLA+ Tools release) under a Git-ignored path such as `<repo>/target/tools/tla2tools.jar` and point `$jar` (or `$env:TLA2TOOLS_JAR`) at it.

Keep `tla2tools.jar`, JVM temp files, TLC `states/` directories, `*_TTrace_*` files, and run logs under Git-ignored `target/` — never commit run artifacts or traces. Always pass `-noGenerateSpecTE` when running directly from a tracked `spec/` directory so expected violations (witnesses and negative controls) do not write `<Module>_TTrace_*.tla`/`.bin` files into tracked paths. If you want TLC trace-exploration specs, copy the suite's `spec/` and `cfg/` directories into a scratch folder under `target/` and run TLC there.

Run TLC from the suite's `spec/` directory (so `EXTENDS` resolves sibling modules):

```powershell
# Example: check CoordDelivery safety and liveness from specs/tla/coord/spec/
$repo = (git rev-parse --show-toplevel)
$jar  = if ($env:TLA2TOOLS_JAR) { $env:TLA2TOOLS_JAR } else { "$repo/target/tools/tla2tools.jar" }
$tmp  = "$repo/target/tla-runs/coord-delivery"
New-Item -ItemType Directory -Force -Path $tmp | Out-Null
java -Xmx2g "-Djava.io.tmpdir=$tmp" -cp $jar `
  tlc2.TLC -noGenerateSpecTE -lncheck final -workers 2 `
  -metadir $tmp -config ../cfg/DeliverySafety.cfg CoordDelivery
```

Syntax / semantic check only (SANY):

```powershell
$repo = (git rev-parse --show-toplevel)
$jar  = if ($env:TLA2TOOLS_JAR) { $env:TLA2TOOLS_JAR } else { "$repo/target/tools/tla2tools.jar" }
$tmp  = "$repo/target/tla-runs/sany"
New-Item -ItemType Directory -Force -Path $tmp | Out-Null
java "-Djava.io.tmpdir=$tmp" -cp $jar `
  tla2sany.SANY Coord.tla CoordAcc.tla CoordDelivery.tla
```
