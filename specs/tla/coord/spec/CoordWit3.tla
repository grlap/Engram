------------------------------ MODULE CoordWit3 -----------------------------
(* Strict NUDGE witness for Coord v6 (Coord.tla unchanged).  Coord's       *)
(* NoNudgedGrant is also met when S is woken by some OTHER message (e.g.  *)
(* P's earlier END) and reads the lost REQ on that wake; it does not show *)
(* that D's NUDGE is what recovers the handoff.  Under the state          *)
(* constraint OnlyNudgeWakesS, nothing but the NUDGE may wake S while a   *)
(* REQ is lost (S cannot be awake then: the loss needs S asleep, and S    *)
(* cannot sleep with unread mail), so reaching NoNudgeWake's violation    *)
(* shows the NUDGE alone waking S, S reading the original REQ once, and   *)
(* P receiving its GO.                                                     *)
EXTENDS Coord

OnlyNudgeWakesS ==
  \A r \in Rounds :
     mst[REQ(r)] = "lost" =>
        \A k \in Keys : (To(k) = "S" /\ k # NUDGE /\ k # REQ(r)) => mst[k] # "woken"

\* EXPECTED to be violated: a REQ whose wake was lost, named by D's NUDGE;
\* the NUDGE read by S; the original REQ read once; P received its GO.
NoNudgeWake ==
  ~(\E r \in Rounds : REQ(r) \in nudged /\ mst[NUDGE] = "read"
                      /\ mst[REQ(r)] = "read" /\ mst[GO(r)] = "read")
=============================================================================
