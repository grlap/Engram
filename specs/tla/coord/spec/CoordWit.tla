------------------------------ MODULE CoordWit ------------------------------
(* Extra reachability witness for Coord (spec v2 unchanged).  Coord's       *)
(* NoRecoveredCrash is satisfied by ANY crash once W is done (round 2 found *)
(* it met by a parent crash), so it does not show a crashed run recovered  *)
(* by its named owner.  This witness does.                                 *)
EXTENDS Coord

\* EXPECTED to be violated: W crashed, the run was handed to X, and the run
\* completed (with NoDuplicateExecution checked beside it).
NoRecoveredRun == ~(wCrashed /\ runOwner = {"X"} /\ wP = "done")
=============================================================================
