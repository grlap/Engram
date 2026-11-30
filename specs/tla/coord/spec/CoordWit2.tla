------------------------------ MODULE CoordWit2 -----------------------------
(* Strict ruling witness for Coord v3 (Coord.tla unchanged).  Coord's      *)
(* NoRulingResume (round = 1) is met in v3 by the rule-7 rev-5 direct-fix  *)
(* path, which advances the round with no ruling; this witness requires   *)
(* the full needs-ruling round trip.                                       *)
EXTENDS Coord

\* EXPECTED to be violated: a needs-ruling Medium went to D, D ruled, and P
\* resumed into round 2 on reading that ruling.
NoRulingRoundTrip ==
  ~(round = 2 /\ verdict[1] = "medium" /\ mst[FIND(1)] = "read"
    /\ mst[RUL(1)] = "read" /\ ruledBelief[1])
=============================================================================
