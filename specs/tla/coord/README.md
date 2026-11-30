# Coord TLA+ Suite

Bounded TLA+ models for multi-agent coordination around Engram: named waits, per-pair mailboxes, scheduler slot handoffs, acceptance-after-credit wakes, and Coder-to-Merger package delivery with final-gate return.

**This is a bounded model check, not an unbounded proof.** Every verdict holds only within the modelled host semantics, bounds, and fairness assumptions.

## Modules (`spec/`)

| Module | Extends | Role |
| --- | --- | --- |
| `Coord.tla` | — | Core coordination model: review parent `P`, scheduler `S`, decision/recovery owner `D`, worker `W`, handoff owner `X`; per-pair mailboxes, `PageDone` voluntary-sleep guard, slot queue, finding routing, and crash recovery |
| `CoordAcc.tla` | `Coord` | Acceptance-after-credit seam: after the last required check settles, the owner must establish a host or coordinator wake (`HEVAL` or `READY` -> `EVALWAKE`) before sleeping |
| `CoordDelivery.tla` | `Coord` | Coder-owned author review and Merger integration: complete `READY` mailbox delivery/read, original-result verification, unchanged-contribution carry, final-gate execution, active-actor landing, and failure handback before successor rounds |
| `CoordF2.tla` | `Coord` | Two-fault state constraint (`FaultsInRound2`) for `LiveLostCrashExplicit2f` and `NegNoWaitReopen2f` |
| `CoordWit.tla`, `CoordWit2.tla`, `CoordWit3.tla` | `Coord` | Strict reachability witnesses (`NoRecoveredRun`, `NoRulingRoundTrip`, `NoNudgeWake`) |

## Model Notes and Host Semantics Pin

- **Pinned TermAl host semantics (`Coord.tla` header pin):** Modelled against TermAl `c4a26109eee818bf323174eeaeecfdd8ca498054`: (a) a mailbox send receipt proves durable storage only, never a wake (`durableButNotWoken`, `queuedBehindActiveTurn`, `deliveredToIdleSession`); (b) an acknowledgement proves only cursor advance, not processing or execution, and a message can be acknowledged without any wake; (c) delegation fan-in and test-run waits are host wakes separate from mail; (d) mailboxes are per participant pair, and reading/acknowledging the whole opened page before ending a turn (`PageDone`) is an agent protocol obligation, not host enforcement.
- **Identity and keys:** Review-round messages (`REQ`, `GO`, `ENDP`, `FIND`, `RUL`) are keyed by review round; recovery and baseline worker messages (`CONT`, `HANDOFF`, `NUDGE`, `XEND`, `WREQ`, `LAUNCH`, `WEND`) use fixed round `0` (while `CoordDelivery` parameterizes per-round worker gate keys via `WorkerRequest(r)`, `WorkerLaunch(r)`, `WorkerEnd(r)`, `ReadyKey(r, full)`, and `FailureReturn(r)`).
- **Recovery and gap clearing:** Only `PContinue` checks `LostFor` before clearing `P`'s gap; `SReadReq` and `SReadEnd` do not clear a waiter's gap directly—gaps clear when the awaited progress completes (e.g. `PReadResults`, `PContinue`, or slot receipt) or when recovery finishes.
- **Delivery repair (`CoordDelivery.tla`):** Preserves the active turn when `ReadyOwed` or `LandingOwed` holds, requires `awake["W"]` for Merger actions including `MergerLand`, routes `READY`/`PARTIAL_READY` through mailbox storage/wake/read steps, and separates final-gate failure delivery from `CoderStartSuccessor`.

## Configuration-to-Module Map (`cfg/`, 48 configs total)

| Module | Configs (count) | Expected outcomes |
| --- | --- | --- |
| `CoordDelivery.tla` | 4: `DeliverySafety.cfg`; `NegMergerPairTakeover.cfg`, `NegIncompleteReady.cfg`, `NegChangedCarry.cfg` | `DeliverySafety`: **pass** (`FairDeliverySpec`, `ReadyProgress`, `LandingProgress`, `FailureProgress`, `ActiveLanding`); 3 `Neg*`: **expected violation** (`NoMergerAuthorPair`, `NoIncompleteReadyAcceptance`, `CarryNeedsCurrentReview`) |
| `CoordAcc.tla` | 5: `AccReady.cfg`, `AccHost.cfg`; `NegSleepWithoutReady.cfg`; `WitAccReady.cfg`, `WitAccHost.cfg` | `AccReady`, `AccHost`: **pass**; `NegSleepWithoutReady`: **expected violation** (`AccNoUnnamedWait`); `WitAcc*`: **witness violations** (`NoAccReadyWake`, `NoAccHostWake`) |
| `CoordF2.tla` | 2: `LiveLostCrashExplicit2f.cfg`; `NegNoWaitReopen2f.cfg` | `LiveLostCrashExplicit2f`: **pass** (`StallIsExplicit` under `FaultsInRound2`); `NegNoWaitReopen2f`: **expected violation** (`StallIsExplicit`) |
| `CoordWit.tla` | 1: `WitCrashRun.cfg` | **witness violation** (`NoRecoveredRun`: worker crash handed off to `X`, executed once) |
| `CoordWit2.tla` | 1: `WitRulingStrict.cfg` | **witness violation** (`NoRulingRoundTrip`: full needs-ruling round trip) |
| `CoordWit3.tla` | 1: `WitNudgeStrict.cfg` | **witness violation** (`NoNudgeWake` under `OnlyNudgeWakesS`) |
| `Coord.tla` | 34 (every remaining config in `cfg/`): | See breakdown below |

Breakdown of the **34 `Coord.tla` configs**:
- **Expected pass (5):** `Safety.cfg`, `Live.cfg`, `LiveLostExplicit.cfg`, `LiveCrashExplicit.cfg`, `LiveLostCrashExplicit.cfg` (note: unconstrained two-fault `LiveLostCrashExplicit.cfg` is large; `LiveLostCrashExplicit2f.cfg` on `CoordF2.tla` bounds both faults to round 2).
- **Expected liveness / regression violations (5):** `LiveLost.cfg`, `LiveCrash.cfg`, `LiveCrashW.cfg` (explicit recovery-gap stalls without a woken recovery owner), `R30.cfg` (`NoUnnamedWait` violated), `R30Live.cfg` (`RulingReachesParent` violated while `SlotEndIsNotFinding` and `ResumeOnlyOnRuling` hold).
- **Negative controls — expected invariant/property violations (14):** `NegAckAsDone.cfg`, `NegAckAsProcessed.cfg`, `NegDoubleOwner.cfg`, `NegEarlyLaunch.cfg`, `NegEndAsFinding.cfg`, `NegGrantOrder.cfg`, `NegNoFence.cfg`, `NegNoWaitReopen.cfg`, `NegRespawn.cfg`, `NegResumeOnFinding.cfg`, `NegSilentRecovery.cfg`, `NegSilentWait.cfg`, `NegSleepUnacked.cfg`, `NegStaleEval.cfg`.
- **Witnesses — expected invariant violations proving reachability (10):** `WitAck.cfg`, `WitAckSleep.cfg`, `WitComplete.cfg`, `WitCrash.cfg` (weak; use `WitCrashRun.cfg` on `CoordWit.tla` for worker crash handoff), `WitDirectFix.cfg`, `WitHandoff.cfg`, `WitNudge.cfg` (weak; use `WitNudgeStrict.cfg` on `CoordWit3.tla`), `WitRecover.cfg`, `WitRecoverWake.cfg`, `WitRuling.cfg` (weak; use `WitRulingStrict.cfg` on `CoordWit2.tla`).

## Running

From `specs/tla/coord/spec/` (keeps JVM temp files and TLC metadata under `target/`, and suppresses tracked `*_TTrace_*` generation):

```powershell
$repo = (git rev-parse --show-toplevel)
$jar  = if ($env:TLA2TOOLS_JAR) { $env:TLA2TOOLS_JAR } else { "$repo/target/tools/tla2tools.jar" }
$tmp  = "$repo/target/tla-runs/coord-delivery"
New-Item -ItemType Directory -Force -Path $tmp | Out-Null
java -Xmx2g "-Djava.io.tmpdir=$tmp" -cp $jar `
  tlc2.TLC -noGenerateSpecTE -lncheck final -workers 2 `
  -metadir $tmp -config ../cfg/DeliverySafety.cfg CoordDelivery
```
