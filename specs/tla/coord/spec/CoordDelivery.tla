--------------------------- MODULE CoordDelivery ---------------------------
EXTENDS Coord

-----------------------------------------------------------------------------
(* Coder-owned author review and Merger integration. The P/S review path
   and W/S run path below are the same named-slot protocol as above. In this
   profile P acts as Coder, and W runs the Merger's final gate. READY and final failure reports use the mailbox, wake, read and ACK
   steps. A pre-gate handback is abstracted as atomic delivery. *)

VARIABLE delivery

NoDeliveryInput == <<0, "none">>

RequiredManifest == {"criteria", "focused check", "original pair",
                     "finding disposition", "source"}
CompleteReady == delivery.manifest = RequiredManifest
NoAuthorPair == [owner |-> "none", spawner |-> "none"]
GateRequests == {WorkerRequest(r) : r \in Rounds}
GateEnds == {WorkerEnd(r) : r \in Rounds}
FailureReturn(r) == <<"W", "P", "FINAL_GATE_FAILED", r>>
ReadyKey(r, full) == <<"P", "W", IF full THEN "READY" ELSE "PARTIAL_READY", r>>
CurrentReady == ReadyKey(round, CompleteReady)
DeliveryKeys == Keys \cup GateRequests \cup GateEnds
                \cup {ReadyKey(r, full) : r \in Rounds, full \in BOOLEAN}
                \cup {WorkerLaunch(r) : r \in Rounds}
                \cup {FailureReturn(r) : r \in Rounds}
NoGateReceipt == [input |-> NoDeliveryInput, result |-> "none",
                  defect |-> "none", executions |-> 0]
deliveryVars == <<vars, delivery>>

DeliveryInit ==
  /\ InitFor(DeliveryKeys)
  /\ delivery = [focused |-> {},
                 pairs |-> [r \in Rounds |-> NoAuthorPair],
                 manifest |-> {},
                 readyRound |-> 0,
                 verifiedRound |-> 0,
                 candidate |-> NoDeliveryInput,
                 gateInput |-> NoDeliveryInput,
                 gateResult |-> "none",
                 gates |-> [r \in Rounds |-> NoGateReceipt],
                 landed |-> FALSE]

CoderFocused ==
  /\ pP = "start" /\ awake["P"] /\ round \notin delivery.focused
  /\ delivery' = [delivery EXCEPT !.focused = @ \cup {round}]
  /\ UNCHANGED vars

CoderRequestReview ==
  /\ round \in delivery.focused
  /\ PRequest
  /\ UNCHANGED delivery

SpawnAuthorPair(actor) ==
  /\ round \in delivery.focused
  /\ \/ actor = "Coder"
     \/ Fault = "mergerPairTakeover" /\ actor = "Merger"
  /\ PSpawn
  /\ delivery' = [delivery EXCEPT !.pairs[round] = [owner |-> actor, spawner |-> actor]]

AuthorEvidence(r) ==
  IF r \in Rounds
  THEN /\ r \in delivery.focused
       /\ delivery.pairs[r] = [owner |-> "Coder", spawner |-> "Coder"]
       /\ spawned[r] /\ PairDone(r) /\ fanin[r] = "read"
       /\ believedPair[r] /\ verdict[r] = "none"
  ELSE FALSE

CoderPublishReady(fields) ==
  /\ pP = "done" /\ awake["P"] /\ delivery.manifest = {}
  /\ AuthorEvidence(round)
  (* The partial packet is exposed to the Merger as a negative input and
     has no acceptance path in the ordinary profile. *)
  /\ delivery' = [delivery EXCEPT !.manifest = fields, !.readyRound = round]
  /\ LET k == ReadyKey(round, fields = RequiredManifest)
     IN mst[k] = "none" /\ Send(k)
  /\ UNCHANGED <<awake, pP, round, waitOf, gap, spawned, revExec, evalExec,
                 verdict, fanin, believedPair, believedEval, dNotified, holder,
                 queue, handedOff, wP, wExec, wBelieved, runOwner, fence, wCrashed,
                 lost, crashes, ackd, recovered, ruledBelief, grantedKey, expectedNext,
                 nudged, lostKeys, opened>>

MergerVerifyOriginalResults ==
  /\ delivery.manifest # {} /\ delivery.verifiedRound = 0
  /\ CanRead(CurrentReady)
  /\ mst' = [mst EXCEPT ![CurrentReady] = "read"]
  /\ delivery.readyRound = round /\ AuthorEvidence(delivery.readyRound)
  /\ delivery' = [delivery EXCEPT !.verifiedRound = delivery.readyRound]
  /\ UNCHANGED <<awake, pP, round, waitOf, gap, spawned, revExec, evalExec,
                 verdict, fanin, believedPair, believedEval, dNotified, holder,
                 queue, handedOff, wP, wExec, wBelieved, runOwner, fence, wCrashed,
                 lost, crashes, ackd, recovered, ruledBelief, grantedKey, expectedNext,
                 nudged, lostKeys, opened>>

MergerDeclinePartialReady ==
  /\ awake["W"] /\ delivery.verifiedRound = round
  /\ delivery.manifest # {} /\ ~CompleteReady /\ delivery.candidate = NoDeliveryInput
  /\ delivery' = [delivery EXCEPT !.manifest = {}, !.readyRound = 0, !.verifiedRound = 0]
  /\ UNCHANGED vars

MergerCanCarry ==
  /\ awake["W"]
  /\ delivery.candidate = NoDeliveryInput
  /\ delivery.verifiedRound = round /\ delivery.readyRound = round
  /\ wP = "start"

MergerAdoptCarry ==
  /\ MergerCanCarry
  /\ \/ CompleteReady
     \/ Fault = "acceptPartialReady" /\ delivery.manifest # {}
  /\ delivery' = [delivery EXCEPT !.candidate = <<round, "carried">>]
  /\ UNCHANGED vars

MergerReturnChanged ==
  /\ MergerCanCarry /\ CompleteReady
  /\ pP = "done" /\ awake["P"] /\ round < MaxRounds
  /\ round' = round + 1
  /\ pP' = "start"
  /\ delivery' = [delivery EXCEPT !.manifest = {}, !.readyRound = 0, !.verifiedRound = 0]
  /\ UNCHANGED <<mst, awake, waitOf, gap, spawned, revExec, evalExec,
                 verdict, fanin, believedPair, believedEval, dNotified, holder,
                 queue, handedOff, wP, wExec, wBelieved, runOwner, fence, wCrashed,
                 lost, crashes, ackd, recovered, ruledBelief, grantedKey, expectedNext,
                 nudged, lostKeys, opened>>

\* Fault: an unchecked change moves the contribution to the next author
\* revision while the adopted original reviewer results still name this one.
MergerAdoptChangedWithoutReview ==
  /\ Fault = "adoptChangedCarry"
  /\ MergerCanCarry /\ CompleteReady /\ round < MaxRounds
  /\ delivery' = [delivery EXCEPT !.candidate = <<round + 1, "carried">>]
  /\ UNCHANGED vars

MergerRequestGate ==
  /\ delivery.candidate # NoDeliveryInput /\ delivery.gateInput = NoDeliveryInput
  /\ delivery.gates[round] = NoGateReceipt /\ mst[WorkerRequest(round)] = "none"
  /\ WRequestFor(WorkerRequest(round))
  /\ delivery' = [delivery EXCEPT !.gateInput = delivery.candidate]

MergerGateReport(result) ==
  /\ delivery.gateInput # NoDeliveryInput /\ delivery.gateResult = "none"
  /\ delivery.gates[round] = NoGateReceipt /\ wExec = 1
  /\ RunReportFor("W", WorkerEnd(round))
  /\ LET receipt == [input |-> delivery.gateInput, result |-> result,
                      defect |-> IF result = "fail" THEN "final gate defect" ELSE "none",
                      executions |-> wExec]
     IN delivery' = [delivery EXCEPT !.gateResult = result, !.gates[round] = receipt]

\* Release this attempt's existing scheduler reservation before rearming W.
\* The separate return message refers to the original receipt by its round.
FailureOwed == wP = "done" /\ delivery.gates[round].result = "fail"
LandingOwed == delivery.gateResult = "pass" /\ ~delivery.landed
ReadyOwed == pP = "done" /\ AuthorEvidence(round) /\ ~CompleteReady

MergerReturnFailedGate ==
  /\ FailureOwed /\ awake["W"] /\ mst[FailureReturn(round)] = "none"
  /\ ackd[WorkerRequest(round)] /\ ackd[WorkerLaunch(round)] /\ ackd[WorkerEnd(round)]
  /\ Send(FailureReturn(round))
  /\ UNCHANGED <<awake, pP, round, waitOf, gap, spawned, revExec, evalExec,
                 verdict, fanin, believedPair, believedEval, dNotified, holder,
                 queue, handedOff, wP, wExec, wBelieved, runOwner, fence, wCrashed,
                 lost, crashes, ackd, recovered, ruledBelief, grantedKey, expectedNext,
                 nudged, lostKeys, opened, delivery>>

CoderReadFailedGate ==
  /\ FailureOwed /\ CanRead(FailureReturn(round))
  /\ mst' = [mst EXCEPT ![FailureReturn(round)] = "read"]
  /\ UNCHANGED <<awake, pP, round, waitOf, gap, spawned, revExec, evalExec,
                 verdict, fanin, believedPair, believedEval, dNotified, holder,
                 queue, handedOff, wP, wExec, wBelieved, runOwner, fence, wCrashed,
                 lost, crashes, ackd, recovered, ruledBelief, grantedKey, expectedNext,
                 nudged, lostKeys, opened, delivery>>

CoderStartSuccessor ==
  /\ round < MaxRounds
  /\ FailureOwed /\ awake["P"] /\ ackd[FailureReturn(round)]
  /\ round' = round + 1 /\ pP' = "start"
  /\ wP' = "start" /\ wExec' = 0 /\ wBelieved' = FALSE
  /\ delivery' = [delivery EXCEPT !.manifest = {}, !.readyRound = 0,
                    !.verifiedRound = 0, !.candidate = NoDeliveryInput,
                    !.gateInput = NoDeliveryInput, !.gateResult = "none"]
  /\ UNCHANGED <<mst, awake, waitOf, gap, spawned, revExec, evalExec, verdict,
                 fanin, believedPair, believedEval, dNotified, holder, queue,
                 handedOff, runOwner, fence, wCrashed, lost, crashes, ackd,
                 recovered, ruledBelief, grantedKey, expectedNext, nudged, lostKeys, opened>>

DeliveryScheduler ==
  \/ SReadReqFor(GateRequests)
  \/ SReadEndFor(GateEnds)
  \/ SGrantFor(GateRequests)
  \/ SReadNudge

DeliverySleep(s) ==
  /\ PageDoneFor(s, DeliveryKeys)
  /\ CASE s = "P" -> PSleep /\ ~ReadyOwed
                         /\ ~(FailureOwed /\ round < MaxRounds /\ ackd[FailureReturn(round)])
       [] s = "W" -> WSleep /\ ~LandingOwed /\ ~(FailureOwed /\ mst[FailureReturn(round)] = "none")
       [] OTHER -> ServerSleep(s)

MergerLand ==
  /\ awake["W"]
  /\ ~delivery.landed /\ delivery.candidate # NoDeliveryInput
  /\ wP = "done" /\ wBelieved /\ wExec = 1
  /\ delivery.gateResult = "pass" /\ delivery.gateInput = delivery.candidate
  /\ delivery.gates[round].input = delivery.candidate
  /\ delivery.gates[round].result = "pass"
  /\ delivery' = [delivery EXCEPT !.landed = TRUE]
  /\ UNCHANGED vars

DeliveryNext ==
  \/ CoderFocused
  \/ CoderRequestReview
  \/ \E actor \in {"Coder", "Merger"} : SpawnAuthorPair(actor)
  \/ \E fields \in {RequiredManifest, RequiredManifest \ {"criteria"}} :
       CoderPublishReady(fields)
  \/ MergerVerifyOriginalResults
  \/ MergerDeclinePartialReady
  \/ MergerReturnChanged
  \/ MergerAdoptCarry
  \/ MergerAdoptChangedWithoutReview
  \/ MergerRequestGate
  \/ \E result \in {"pass", "fail"} : MergerGateReport(result)
  \/ MergerReturnFailedGate
  \/ CoderReadFailedGate
  \/ CoderStartSuccessor
  \/ MergerLand
  \/ /\ \/ \E v \in Revs : RevRun(v)
        \/ \E k \in DeliveryKeys : Deliver(k) \/ AckMsg(k)
        \/ FanInFor(FALSE)
        \/ ReadResultsFor(FALSE)
        \/ PConsolidate
        \/ WLaunchFor(WorkerLaunch(round))
        \/ RunExec("W")
        \/ DeliveryScheduler
        \/ \E s \in {"P", "W", "S", "D"} : DeliverySleep(s)
     /\ UNCHANGED delivery

DeliverySpec == DeliveryInit /\ [][DeliveryNext]_deliveryVars

(* With bounded rounds each packet can be sent once. Weak fairness of the
   whole next step excludes an indefinite pause while work is enabled. *)
FairDeliverySpec == DeliverySpec /\ WF_deliveryVars(DeliveryNext)
ReadyProgress == \A r \in Rounds :
  (round = r /\ ReadyOwed) ~> (delivery.readyRound = r /\ CompleteReady)
LandingProgress == LandingOwed ~> delivery.landed
FailureProgress == \A r \in Rounds :
  (delivery.gates[r].result = "fail") ~> ackd[FailureReturn(r)]
ActiveLanding == [][(~delivery.landed /\ delivery.landed') => awake["W"]]_deliveryVars

NoMergerAuthorPair ==
  \A r \in Rounds : spawned[r] =>
      delivery.pairs[r] = [owner |-> "Coder", spawner |-> "Coder"]

NoIncompleteReadyAcceptance ==
  delivery.candidate # NoDeliveryInput =>
      CompleteReady /\ AuthorEvidence(delivery.readyRound)

CarryNeedsCurrentReview ==
  delivery.candidate # NoDeliveryInput =>
      /\ delivery.candidate[1] = delivery.verifiedRound
      /\ delivery.verifiedRound = delivery.readyRound
      /\ AuthorEvidence(delivery.verifiedRound)

LandingNeedsApplicableFinalGate ==
  delivery.landed =>
      /\ delivery.candidate # NoDeliveryInput
      /\ delivery.gateInput = delivery.candidate
      /\ delivery.gateResult = "pass"
      /\ wP = "done" /\ wExec = 1 /\ wBelieved
      /\ delivery.gates[round].input = delivery.candidate
      /\ delivery.gates[round].result = "pass"

DeliveryValidWait(s) ==
  IF s = "W" /\ wP = "waitLaunch"
  THEN /\ waitOf["W"] = W1("LAUNCH", round, "S") /\ mst[WorkerRequest(round)] # "none"
  ELSE ValidWait(s)

DeliveryNoUnnamedWait ==
  \A s \in {"P", "W"} : (~awake[s] /\ Waiting(s)) => (DeliveryValidWait(s) \/ gap[s])

GateHistoryIsExact ==
  /\ \A r \in Rounds :
       LET receipt == delivery.gates[r]
       IN /\ ((receipt # NoGateReceipt) =>
               /\ receipt.input = <<r, "carried">> /\ receipt.executions = 1
               /\ receipt.result \in {"pass", "fail"}
               /\ receipt.defect = IF receipt.result = "fail" THEN "final gate defect" ELSE "none"
               /\ mst[WorkerRequest(r)] = "read" /\ mst[WorkerLaunch(r)] = "read"
               /\ mst[WorkerEnd(r)] # "none")
           /\ ((mst[FailureReturn(r)] # "none") => (receipt.result = "fail"))
           /\ ((r < round /\ receipt # NoGateReceipt) =>
               (receipt.result = "fail" /\ ackd[FailureReturn(r)]))
  /\ ((wExec > 0) => (delivery.gateInput = <<round, "carried">>))

DeliveryPreservesCoordSafety ==
  /\ DeliveryNoUnnamedWait /\ NoDuplicateExecution /\ OneOwnerPerRun
  /\ NoLaunchBeforeRelease /\ SendOrAckIsNotExecution
  /\ SlotEndIsNotFinding /\ ResumeOnlyOnRuling /\ NextWaiterGetsSlot


=============================================================================
