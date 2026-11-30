------------------------------ MODULE CoordF2 -------------------------------
(* Two-fault liveness for Coord v9 (Coord.tla unchanged).  Under the state *)
(* constraint FaultsInRound2, round 1 runs without faults and the one lost *)
(* wake and the one crash of P both happen in round 2.  Round-1 faults are *)
(* checked one at a time by LiveLostExplicit and LiveCrashExplicit.        *)
EXTENDS Coord

FaultsInRound2 == round = 1 => (lost = 0 /\ crashes = 0)
=============================================================================
