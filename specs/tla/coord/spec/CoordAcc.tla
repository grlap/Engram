------------------------------ MODULE CoordAcc ------------------------------
(***************************************************************************)
(* Acceptance-after-credit seam for Coord v9 (Coord.tla unchanged).        *)
(* From the acceptance-wake stall incident: the                            *)
(* owner's last required verification (its credit) settles; the owner must *)
(* then request the acceptance evaluation in a later turn.  It may end its *)
(* turn only with a real wake for that request: the host's event-driven    *)
(* acceptance (HEVAL) or a named coordinator wake after it sent            *)
(* READY: evaluation to D (READY, then D's EVALWAKE).  The evaluation      *)
(* reuses the settled evidence: the run is never executed again.           *)
(* The worker W is the owner here.  CreditSettles replaces W's RunReport   *)
(* (it also sends W's END to S), and W waits in the new phase              *)
(* awaitEvalRequest until RequestEvaluation.  NEGATIVE CONTROL             *)
(* sleepWithoutReady (SleepWithoutReady) is the incident: credit settles,  *)
(* the owner writes "next turn" and ends its turn with no READY, no wait   *)
(* and no waker.  The three new messages are modelled without              *)
(* acknowledgement or per-pair mailboxes.                                  *)
(***************************************************************************)
EXTENDS Coord

CONSTANTS
  AccWake,     \* "ready": READY to D, D wakes the owner; "host": the host's event-driven acceptance
  AccFault     \* "none" or "sleepWithoutReady" (NEGATIVE CONTROL)
ASSUME AccWake \in {"ready", "host"} /\ AccFault \in {"none", "sleepWithoutReady"}

VARIABLES acc    \* status of READY (W to D), EVALWAKE (D to W) and HEVAL (host to W)

AccMsgs == {"READY", "EVALWAKE", "HEVAL"}
AccTo(m) == IF m = "READY" THEN "D" ELSE "W"
AccVars == <<vars, acc>>

FixP == <<pP, round, spawned, revExec, evalExec, verdict, fanin, believedPair,
          believedEval, dNotified, ruledBelief, recovered>>
FixS == <<holder, queue, handedOff, grantedKey, expectedNext, nudged>>
FixMisc == <<gap, lost, crashes, ackd, lostKeys, runOwner, fence, wCrashed, wExec>>

AccInit == Init /\ acc = [m \in AccMsgs |-> "none"]

\* The owner's last required check reports and its credit settles: the run
\* result is reported (END to S, as RunReport) and the owner now owes the
\* acceptance evaluation request.  In "host" mode the host arms its
\* event-driven acceptance (HEVAL) and the owner's wait names the host.
CreditSettles ==
  /\ wP = "running" /\ "W" \in runOwner /\ wExec >= 1 /\ awake["W"] /\ ~wCrashed
  /\ wBelieved' = TRUE
  /\ Send(WEND)
  /\ wP' = "awaitEvalRequest"
  /\ waitOf' = [waitOf EXCEPT !["W"] = IF AccWake = "host" THEN W1("EVAL", 0, "H") ELSE NoWait]
  /\ acc' = IF AccWake = "host" THEN [acc EXCEPT !["HEVAL"] = "stored"] ELSE acc
  /\ UNCHANGED <<awake, opened, FixP, FixS, FixMisc>>

\* READY: evaluation to the coordinator, naming the wait on D's wake
SendReady ==
  /\ AccWake = "ready" /\ awake["W"] /\ wP = "awaitEvalRequest" /\ acc["READY"] = "none"
  /\ acc' = [acc EXCEPT !["READY"] = "stored"]
  /\ waitOf' = [waitOf EXCEPT !["W"] = W1("EVAL", 0, "D")]
  /\ UNCHANGED <<mst, awake, wP, wBelieved, opened, FixP, FixS, FixMisc>>

\* A separate host wake delivers a stored seam message
AccDeliver(m) ==
  /\ acc[m] = "stored"
  /\ acc' = [acc EXCEPT ![m] = "woken"]
  /\ awake' = [awake EXCEPT ![AccTo(m)] = TRUE]
  /\ UNCHANGED <<mst, waitOf, wP, wBelieved, opened, FixP, FixS, FixMisc>>

\* The coordinator, woken by READY, wakes the owner for the request
DWakeOwner ==
  /\ awake["D"] /\ acc["READY"] = "woken"
  /\ acc' = [acc EXCEPT !["READY"] = "read", !["EVALWAKE"] = "stored"]
  /\ UNCHANGED vars

\* The owner requests the acceptance evaluation on the wake it named; the
\* evaluation reuses the settled evidence (wExec is unchanged: no rerun)
RequestEvaluation ==
  /\ awake["W"] /\ wP = "awaitEvalRequest"
  /\ \E m \in {"EVALWAKE", "HEVAL"} : acc[m] = "woken" /\ acc' = [acc EXCEPT ![m] = "read"]
  /\ wP' = "done"
  /\ waitOf' = [waitOf EXCEPT !["W"] = NoWait]
  /\ UNCHANGED <<mst, awake, wBelieved, opened, FixP, FixS, FixMisc>>

\* The owner ends its turn while it owes the request, only with a named wait
\* for that wake and no seam message woken but unread
AccWSleep ==
  /\ awake["W"] /\ wP = "awaitEvalRequest" /\ waitOf["W"].on = "EVAL"
  /\ PageDone("W")
  /\ acc["EVALWAKE"] # "woken" /\ acc["HEVAL"] # "woken"
  /\ awake' = [awake EXCEPT !["W"] = FALSE]
  /\ Close("W")
  /\ UNCHANGED <<mst, waitOf, wP, wBelieved, acc, FixP, FixS, FixMisc>>

\* NEGATIVE CONTROL sleepWithoutReady: the owner writes "next turn" and ends
\* its turn with no READY, no wait and no waker (acceptance-wake stall)
SleepWithoutReady ==
  /\ AccFault = "sleepWithoutReady"
  /\ awake["W"] /\ wP = "awaitEvalRequest" /\ waitOf["W"] = NoWait
  /\ PageDone("W")
  /\ awake' = [awake EXCEPT !["W"] = FALSE]
  /\ Close("W")
  /\ UNCHANGED <<mst, waitOf, wP, wBelieved, acc, FixP, FixS, FixMisc>>

\* D does not end its turn with READY woken but unread
AccServerSleep(s) ==
  /\ ServerSleep(s)
  /\ (s = "D" => acc["READY"] # "woken")
  /\ UNCHANGED acc

-----------------------------------------------------------------------------
\* Coord's steps, with RunReport("W") replaced by CreditSettles
AccWStep ==
  \/ /\ \/ WRequest \/ WLaunch \/ (\E o \in {"W", "X"} : RunExec(o))
        \/ RunReport("X") \/ WSleep \/ XTakeover
     /\ UNCHANGED acc
  \/ CreditSettles \/ SendReady \/ AccWSleep \/ RequestEvaluation
AccDStep == (DStep /\ UNCHANGED acc) \/ DWakeOwner
AccEnvStep ==
  \/ ((\E k \in Keys : LoseWake(k)) \/ PCrash \/ WCrash) /\ UNCHANGED acc
  \/ \E s \in {"S", "D"} : AccServerSleep(s)
  \/ SleepWithoutReady

AccNext ==
  \/ (PStep \/ HostStep \/ SStep \/ AckStep) /\ UNCHANGED acc
  \/ AccDStep \/ AccWStep \/ (\E m \in AccMsgs : AccDeliver(m)) \/ AccEnvStep

AccSpec == AccInit /\ [][AccNext]_AccVars

\* As Coord's Fairness, over the seam's steps; the fault is not fair
AccFairness ==
  /\ WF_AccVars(PStep /\ UNCHANGED acc) /\ WF_AccVars(SStep /\ UNCHANGED acc)
  /\ WF_AccVars(AccDStep) /\ WF_AccVars(AccWStep)
  /\ WF_AccVars(AckStep /\ UNCHANGED acc)
  /\ \A v \in Revs : WF_AccVars(RevRun(v) /\ UNCHANGED acc)
  /\ WF_AccVars(EvalRun /\ UNCHANGED acc) /\ WF_AccVars(FanIn /\ UNCHANGED acc)
  /\ \A k \in Keys : WF_AccVars(Deliver(k) /\ UNCHANGED acc)
  /\ \A m \in AccMsgs : WF_AccVars(AccDeliver(m))
AccLiveSpec == AccSpec /\ AccFairness

-----------------------------------------------------------------------------
\* Coord's NoUnnamedWait and StallIsExplicit, with awaitEvalRequest as a wait
AccWaiting(s) == Waiting(s) \/ (s = "W" /\ wP = "awaitEvalRequest")
AccValidWait(s) ==
  IF s = "W" /\ wP = "awaitEvalRequest"
  THEN \/ waitOf["W"] = W1("EVAL", 0, "D") /\ acc["READY"] # "none"
       \/ waitOf["W"] = W1("EVAL", 0, "H") /\ acc["HEVAL"] # "none"
  ELSE ValidWait(s)
AccNoUnnamedWait ==
  \A s \in {"P", "W"} : (~awake[s] /\ AccWaiting(s)) => (AccValidWait(s) \/ gap[s])
AccStallIsExplicit ==
  \A s \in {"P", "W"} : AccWaiting(s) ~> (~AccWaiting(s) \/ BlockingGap(s))

\* The evaluation reuses the settled evidence: the run was executed once
EvalReusesEvidence == wP = "done" => wExec = 1

\* Witnesses, EXPECTED to be violated: the owner completed on the named wake
NoAccReadyWake == ~(acc["READY"] = "read" /\ acc["EVALWAKE"] = "read" /\ wP = "done")
NoAccHostWake == ~(acc["HEVAL"] = "read" /\ wP = "done")
=============================================================================
