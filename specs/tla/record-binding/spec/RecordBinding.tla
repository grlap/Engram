---- MODULE RecordBinding ----
EXTENDS Naturals, TLC

CONSTANTS Rule, AllowUnsafe, MaxFence, MaxRevision, MaxGeneration
ASSUME Rule \in {"current", "proposed"}
ASSUME AllowUnsafe \in BOOLEAN
ASSUME MaxFence \in 1..3 /\ MaxRevision \in 1..2 /\ MaxGeneration \in 1..2

VARIABLES
  holder, active, fence, revision, generation, source,
  runState, runHolder, runSource, runWork,
  recordFence, recordRevision, recordGeneration, recordState,
  acceptedHolder, acceptedSource

vars == <<holder, active, fence, revision, generation, source,
          runState, runHolder, runSource, runWork,
          recordFence, recordRevision, recordGeneration, recordState,
          acceptedHolder, acceptedSource>>

BindingCurrent ==
  /\ recordFence = fence
  /\ recordRevision = revision
  /\ recordGeneration = generation

Init ==
  /\ holder = "owner" /\ active = TRUE
  /\ fence = 0 /\ revision = 0 /\ generation = 0 /\ source = "S"
  /\ runState = "idle" /\ runHolder = "owner" /\ runSource = "S" /\ runWork = "W"
  /\ recordFence = 0 /\ recordRevision = 0 /\ recordGeneration = 0
  /\ recordState = "none"
  /\ acceptedHolder = "none" /\ acceptedSource = "none"

StartRun ==
  /\ holder = "owner" /\ active /\ runState = "idle"
  /\ runState' = "running"
  /\ runHolder' = holder /\ runSource' = source /\ runWork' = "W"
  /\ recordFence' = fence /\ recordRevision' = revision /\ recordGeneration' = generation
  /\ UNCHANGED <<holder, active, fence, revision, generation, source,
                 recordState, acceptedHolder, acceptedSource>>

Renew ==
  /\ holder = "owner" /\ active
  /\ UNCHANGED vars

Lapse ==
  /\ holder = "owner" /\ active
  /\ active' = FALSE
  /\ UNCHANGED <<holder, fence, revision, generation, source,
                 runState, runHolder, runSource, runWork,
                 recordFence, recordRevision, recordGeneration, recordState,
                 acceptedHolder, acceptedSource>>

RecoverSame ==
  /\ holder = "owner" /\ ~active
  /\ active' = TRUE
  /\ fence' = IF fence < MaxFence THEN fence + 1 ELSE fence
  /\ UNCHANGED <<holder, revision, generation, source,
                 runState, runHolder, runSource, runWork,
                 recordFence, recordRevision, recordGeneration, recordState,
                 acceptedHolder, acceptedSource>>

Restart ==
  /\ holder = "owner" /\ active /\ fence < MaxFence
  /\ fence' = fence + 1
  /\ UNCHANGED <<holder, active, revision, generation, source,
                 runState, runHolder, runSource, runWork,
                 recordFence, recordRevision, recordGeneration, recordState,
                 acceptedHolder, acceptedSource>>

Relabel ==
  /\ revision < MaxRevision
  /\ revision' = revision + 1
  /\ UNCHANGED <<holder, active, fence, generation, source,
                 runState, runHolder, runSource, runWork,
                 recordFence, recordRevision, recordGeneration, recordState,
                 acceptedHolder, acceptedSource>>

Rename ==
  /\ generation < MaxGeneration
  /\ generation' = generation + 1
  /\ UNCHANGED <<holder, active, fence, revision, source,
                 runState, runHolder, runSource, runWork,
                 recordFence, recordRevision, recordGeneration, recordState,
                 acceptedHolder, acceptedSource>>

RunEnd ==
  /\ runState = "running"
  /\ runState' = "passed"
  /\ UNCHANGED <<holder, active, fence, revision, generation, source,
                 runHolder, runSource, runWork,
                 recordFence, recordRevision, recordGeneration, recordState,
                 acceptedHolder, acceptedSource>>

ReAttest ==
  /\ Rule = "proposed" /\ runState = "passed" /\ recordState = "none"
  /\ holder = runHolder /\ active /\ source = runSource
  /\ ~BindingCurrent
  /\ recordFence' = fence /\ recordRevision' = revision /\ recordGeneration' = generation
  /\ UNCHANGED <<holder, active, fence, revision, generation, source,
                 runState, runHolder, runSource, runWork, recordState,
                 acceptedHolder, acceptedSource>>

AttemptRecord ==
  /\ runState = "passed" /\ recordState = "none" /\ active
  /\ (Rule = "current" \/ BindingCurrent)
  /\ IF holder = runHolder /\ active /\ source = runSource /\ BindingCurrent
       THEN /\ recordState' = "accepted"
            /\ acceptedHolder' = holder /\ acceptedSource' = source
       ELSE /\ recordState' = "rejected"
            /\ UNCHANGED <<acceptedHolder, acceptedSource>>
  /\ UNCHANGED <<holder, active, fence, revision, generation, source,
                 runState, runHolder, runSource, runWork,
                 recordFence, recordRevision, recordGeneration>>

Takeover ==
  /\ AllowUnsafe /\ holder = "owner"
  /\ holder' = "other" /\ active' = TRUE
  /\ UNCHANGED <<fence, revision, generation, source,
                 runState, runHolder, runSource, runWork,
                 recordFence, recordRevision, recordGeneration, recordState,
                 acceptedHolder, acceptedSource>>

ChangeSource ==
  /\ AllowUnsafe /\ source = "S"
  /\ source' = "S2"
  /\ UNCHANGED <<holder, active, fence, revision, generation,
                 runState, runHolder, runSource, runWork,
                 recordFence, recordRevision, recordGeneration, recordState,
                 acceptedHolder, acceptedSource>>

Stutter == UNCHANGED vars

Next ==
  \/ StartRun \/ Renew \/ Lapse \/ RecoverSame \/ Restart \/ Relabel \/ Rename
  \/ RunEnd \/ ReAttest \/ AttemptRecord \/ Takeover \/ ChangeSource \/ Stutter

Spec ==
  /\ Init
  /\ [][Next]_vars
  /\ WF_vars(StartRun) /\ WF_vars(RunEnd)
  /\ SF_vars(AttemptRecord) /\ SF_vars(ReAttest)
  /\ SF_vars(RecoverSame) /\ WF_vars(Restart)
  /\ WF_vars(Relabel) /\ WF_vars(Rename) /\ WF_vars(Renew)

TypeInvariant ==
  /\ holder \in {"owner", "other"} /\ active \in BOOLEAN
  /\ runState \in {"idle", "running", "passed"}
  /\ recordState \in {"none", "accepted", "rejected"}

Safety ==
  recordState = "accepted" =>
    /\ acceptedHolder = "owner"
    /\ acceptedSource = runSource
    /\ runWork = "W"
    /\ runHolder = "owner"

Live ==
  (runState = "passed" /\ runHolder = "owner" /\ runSource = "S")
    ~> (recordState = "accepted")
====
