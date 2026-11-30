---------------------------- MODULE TaskSync ----------------------------
(***************************************************************************)
(* Bounded model of Engram's ordinary task-sync folder exchange, as in    *)
(* pre-landing Rust candidate dc092ddce7706e39ae7afaeae98b7bef50131bf0    *)
(* (tree 7d056f880b9be57b1b348b5f0d2b937fc2696810, later superseded).     *)
(*                                                                         *)
(* Per host: a SQLite store (planning db, project feed, keyed baseline,    *)
(* folder-head chain), a data worktree (files, HEAD, fetched remote tip)  *)
(* and the one owned journal slot in the worktree's Git directory.         *)
(* Globally: the Git object graph and the remote branch tip.               *)
(*                                                                         *)
(* Engram operations are split at the Rust durability boundaries:         *)
(*   export: admit+plan (one read) | retain journal inside the open SQL    *)
(*   txn | SQL commit (or failed commit and journal restore) | one step    *)
(*   per published file (preimage check, then rename) | completion mark.   *)
(*   import: admit+Git reads | one SQL txn | journal discard.              *)
(* A crash can hit between any two steps.  Agents run Git and edit files   *)
(* only while no Engram operation runs on that host, unless RaceWriter.   *)
(*                                                                         *)
(* Abstractions: a task file's content is a token (0 = absent); fresh      *)
(* tokens model local edits and hand edits; project.json, memories,        *)
(* notes, graph edges, removals, rebuild and the complete import with a   *)
(* saved basis are out of scope (see README).  v8 adds tasks created     *)
(* after enrollment, explicit local record ids, and claims that hold an    *)
(* import's change (the head's pending set).  v9 makes record identity an  *)
(* explicit value and adds a negative control (FaultyReplace).  v10 makes *)
(* each import's outcome explicit, so a refused conflict is observable;   *)
(* v11 clears it when an import starts and adds FaultySilent.              *)
(***************************************************************************)
EXTENDS Naturals, Integers, Sequences, FiniteSets, TLC

CONSTANTS
  Hosts,        \* e.g. {"A","B"}
  Tasks,        \* e.g. {"t1"} or {"t1","t2"}
  Publisher,    \* the host that bootstraps when Bootstrap = TRUE
  Bootstrap,    \* TRUE: start from empty stores and an unborn data branch
  MaxEdits,     \* local planning edits, all hosts together
  MaxOutside,   \* hand edits of task files in a data worktree
  MaxCrash,     \* process crashes
  MaxCommits,   \* Git commits (including merges)
  MaxCommitFail,\* failed SQL commits after the journal was retained
  RaceWriter,   \* TRUE: Git/file actions may interleave with a running op
  Scripted,     \* TRUE: agents follow the documented order (see README)
  AllowPartialCommit, \* TRUE: agents may commit a subset of dirty paths
  AllowRestore, \* TRUE: agents may discard loose files (git restore)
  AllowDryRun,  \* TRUE: dry-run imports are explored
  SlotCrash,    \* TRUE: a crash may hit the journal-slot window (rec2)
  MaxOps,       \* Engram exports and imports started (refusals excluded)
  CountOps,     \* FALSE for liveness: no operation budget (v2)
  OrderCommitAfterSuccess,  \* v6: the v3 Scripted assumption as a switch
  OrderConfirmFirst,        \* v6: the v4 Scripted assumption as a switch
  FreshTasks,   \* v8: tasks no host holds at the start (created later)
  MaxClaims,    \* v8: ordinary local claims taken, all hosts together
  FaultyReplace,\* v9 NEGATIVE CONTROL: TRUE only in NegReplace (a deliberately
                \* faulty import that replaces an existing task's record)
  FaultySilent  \* v11 NEGATIVE CONTROL: TRUE only in NegSilent (after the first
                \* explicit conflict, later divergent refusals report nothing)

NoVal == -1
Absent == 0
Empty == [t \in Tasks |-> NoVal]
NoRid == <<>>   \* v9: no local record
\* v10: the outcome an import's transaction reports (its receipt or refusal)
NoResult == [kind |-> "none", tasks |-> {}]
\* v8: a task's starting folder/baseline value (fresh tasks start absent)
InitAt(t) == IF Bootstrap \/ t \in FreshTasks THEN Absent ELSE 1

VARIABLES
  db, feed, baseline, head, headLog, nextId, journal, basisAfter,
  wt, HEADc, fetched, commits, remote,
  pc, loc,
  nextVal, localTok, userTok, edits, outsides, crashes, commitFails,
  events, flags, ops, recs, imported, claim, rid, nextRid, heldBase, result

vars == <<db, feed, baseline, head, headLog, nextId, journal, basisAfter,
          wt, HEADc, fetched, commits, remote, pc, loc,
          nextVal, localTok, userTok, edits, outsides, crashes, commitFails,
          events, flags, ops, recs, imported, claim, rid, nextRid, heldBase, result>>

durable == <<db, feed, baseline, head, headLog, journal, wt, HEADc,
             fetched, commits, remote>>

-----------------------------------------------------------------------------
(* Records *)

NullDisk == [k |-> "N", c |-> 0, files |-> Empty]
NullHead == [id |-> 0, cut |-> 0, disk |-> NullDisk, source |-> 0,
             exported |-> Empty, unexported |-> {}, rewritten |-> FALSE,
             reason |-> "none", pending |-> Empty]
NoJournal == [present |-> FALSE, head |-> NullHead, files |-> Empty,
              before |-> Empty, parent |-> 0, cpaths |-> {},
              published |-> FALSE]
Idle == [op |-> "none"]

FlagNames == {"userEditLost", "foreignOverwrite", "localEditLost", "remintedTask",
              "journalDroppedEarly", "proofLostInSlotWindow",
              "adoptedInexact", "duplicateVersion", "dryRunEffect",
              "unmodeledRoute", "confirmApplyReached", "freshImported",
              "confirmApplyNonEmpty", "postCommitRetry", "conflictOnce"}
              \cup {"crashAfterImportCommit" \o h : h \in Hosts}

-----------------------------------------------------------------------------
(* Git helpers *)

Range(s) == {s[i] : i \in DOMAIN s}
Tree(c) == IF c = 0 THEN [t \in Tasks |-> Absent] ELSE commits[c].tree
Parents(c) == IF c = 0 THEN <<>> ELSE commits[c].parents

RECURSIVE Anc(_)
Anc(c) == IF c = 0 THEN {}
          ELSE {c} \cup UNION {Anc(p) : p \in Range(commits[c].parents)}

IsAnc(a, c) == a = 0 \/ a \in Anc(c)
CommitVals(t) == {commits[i].tree[t] : i \in DOMAIN commits}
Dirty(h) == {t \in Tasks : wt[h][t] # Tree(HEADc[h])[t]}
Changed(a, b) == {t \in Tasks : Tree(a)[t] # Tree(b)[t]}

MergeBases(a, b) ==
  LET common == Anc(a) \cap Anc(b)
  IN  {x \in common : ~\E y \in common : y # x /\ x \in Anc(y)}

-----------------------------------------------------------------------------
(* Store helpers *)

FeedSince(h, cut) == {feed[h][i] : i \in (cut + 1)..Len(feed[h])}
WrittenTasks(d) == IF d.k = "W" THEN {t \in Tasks : d.files[t] # NoVal} ELSE {}
\* An unbound complete export (bootstrap) records no file list: its folder is
\* the store's complete export, and recovery re-derives it from the store
\* (`export --rebuild`), so every task the store holds stays owed until a
\* committed comparison basis is recorded.  (v2: v1 omitted this case.)
Owed(h) == FeedSince(h, head[h].cut) \cup head[h].unexported
           \cup WrittenTasks(head[h].disk)
           \cup (IF head[h].disk.k = "U"
                 THEN {t \in Tasks : db[h][t] # Absent} ELSE {})

ImportBasis(hd) == IF hd.disk.k \in {"C", "W"} THEN hd.disk.c ELSE hd.source

Overlay(m, upd) == [t \in Tasks |-> IF upd[t] # NoVal THEN upd[t] ELSE m[t]]

\* owned_export_slot
Slot(h) ==
  IF ~journal[h].present THEN "inactive"
  ELSE IF head[h] = journal[h].head THEN "current"
  ELSE IF journal[h].head.id \in headLog[h] THEN "inactive"
  ELSE "rebuild"

SameParent(h) == HEADc[h] = journal[h].parent

\* matches_export_commit plus prove_export_commit's clean-worktree guard
Exact(h) ==
  LET J == journal[h]  c == HEADc[h] IN
  /\ Dirty(h) = {}
  /\ c # 0
  /\ c # J.parent
  /\ Parents(c) = (IF J.parent = 0 THEN <<>> ELSE <<J.parent>>)
  /\ Changed(J.parent, c) = J.cpaths
  /\ \A t \in J.cpaths : Tree(c)[t] = J.files[t]

\* FolderExportConfirmation::comparison_head
CompHead(h) ==
  [journal[h].head EXCEPT !.disk = [k |-> "C", c |-> HEADc[h], files |-> Empty],
                          !.exported = Empty, !.rewritten = FALSE]

\* confirm_folder_export_on, as the state it leaves (inside a transaction)
ConfirmHead(h, id) ==
  LET old == journal[h].head IN
  [CompHead(h) EXCEPT !.id = id, !.cut = Len(feed[h]), !.reason = "export",
                      !.unexported = old.unexported \cup FeedSince(h, old.cut)]
ConfirmBaseline(h) == Overlay(baseline[h], journal[h].files)

SetFlag(f, name) == [f EXCEPT ![name] = TRUE]

\* Semantic exactness of an adopted own commit, independent of the
\* path/blob mechanism: a published proof, a single parent equal to the
\* recorded one, and a tree that is the parent's with the export's files
\* written over it.
AdoptCheck(f, J, c) ==
  IF /\ J.present /\ J.published
     /\ Parents(c) = (IF J.parent = 0 THEN <<>> ELSE <<J.parent>>)
     /\ \A t \in Tasks : Tree(c)[t] =
            (IF J.files[t] # NoVal THEN J.files[t] ELSE Tree(J.parent)[t])
  THEN f ELSE SetFlag(f, "adoptedInexact")

-----------------------------------------------------------------------------
Init ==
  /\ db = [h \in Hosts |-> [t \in Tasks |->
             IF (Bootstrap /\ h # Publisher) \/ t \in FreshTasks THEN Absent ELSE 1]]
  /\ feed = [h \in Hosts |-> <<>>]
  /\ baseline = [h \in Hosts |-> [t \in Tasks |-> InitAt(t)]]
  /\ head = [h \in Hosts |-> IF Bootstrap THEN NullHead
               ELSE [NullHead EXCEPT !.id = 1, !.reason = "import", !.source = 1,
                       !.disk = [k |-> "C", c |-> 1, files |-> Empty]]]
  /\ headLog = [h \in Hosts |-> IF Bootstrap THEN {} ELSE {1}]
  /\ nextId = 2
  /\ journal = [h \in Hosts |-> NoJournal]
  /\ basisAfter = [h \in Hosts |-> TRUE]
  /\ commits = IF Bootstrap THEN <<>>
               ELSE <<[parents |-> <<>>, tree |-> [t \in Tasks |-> InitAt(t)], author |-> "seed"]>>
  /\ remote = IF Bootstrap THEN 0 ELSE 1
  /\ HEADc = [h \in Hosts |-> remote]
  /\ fetched = [h \in Hosts |-> remote]
  /\ wt = [h \in Hosts |-> [t \in Tasks |-> InitAt(t)]]
  /\ pc = [h \in Hosts |-> "idle"]
  /\ loc = [h \in Hosts |-> Idle]
  /\ nextVal = 2
  /\ localTok = [h \in Hosts |-> {}]
  /\ userTok = [h \in Hosts |-> {}]
  /\ edits = 0 /\ outsides = 0 /\ crashes = 0 /\ commitFails = 0
  /\ events = [h \in Hosts |-> {}]
  /\ flags = [n \in FlagNames |-> FALSE]
  /\ ops = 0
  \* v7: the commits whose content an import actually applied on each host
  \* (ghost); a head's source must name one of them.
  /\ imported = [h \in Hosts |-> IF Bootstrap THEN {} ELSE {1}]
  \* v8: each host's local work-item records per task id, as the number of
  \* records minted for that id; the record id is <<h, t, n>>. A record is
  \* minted when the task first exists here (initially, by a local creation,
  \* or by an import that creates it). A task id travels unchanged; a retry
  \* must never mint a second record (n = 2) or replace the first.
  /\ recs = [h \in Hosts |-> [t \in Tasks |-> IF db[h][t] # Absent THEN 1 ELSE 0]]
  \* v8: ordinary local claims (claim.held) and the claims taken so far
  /\ claim = [held |-> [h \in Hosts |-> {}], used |-> 0]
  \* v9: each host's current record per task id, an explicit identity value
  \* <<h, t, k>> minted once from the counter nextRid (NoRid = no record).
  \* A replacement under the same id would change the value even when no
  \* second mint is counted.
  /\ rid = [h \in Hosts |-> [t \in Tasks |->
             IF db[h][t] # Absent THEN <<h, t, 0>> ELSE NoRid]]
  /\ nextRid = 1
  \* v9 ghost: each pending task's baseline as recorded by the import that held it
  /\ heldBase = [h \in Hosts |-> [t \in Tasks |-> NoVal]]
  \* v10: each host's last import outcome; every ImportApply step sets it, so
  \* an explicit conflict (DivergentPlanning naming its tasks) is observable
  /\ result = [h \in Hosts |-> NoResult]

Refuse(h) == /\ pc' = [pc EXCEPT ![h] = "idle"]
             /\ loc' = [loc EXCEPT ![h] = Idle]

GitFree(h) == pc[h] = "idle" \/ RaceWriter

-----------------------------------------------------------------------------
(* Environment: local planning edits (any session, any time) *)

\* In Scripted mode an agent does not edit planning while its data worktree
\* holds another host's commits it has not imported (merge before import).
UnimportedForeign(h) ==
  \E c \in Anc(HEADc[h]) \ Anc(ImportBasis(head[h])) : commits[c].author # h

LocalEdit(h, t) ==
  /\ edits < MaxEdits
  /\ ~(Bootstrap /\ h # Publisher /\ head[h].id = 0)
  /\ Scripted => ~UnimportedForeign(h)
  \* v8: a task id is minted by the one host that creates it (Publisher);
  \* another host gets it only by import.
  /\ db[h][t] = Absent => h = Publisher
  /\ db' = [db EXCEPT ![h][t] = nextVal]
  /\ feed' = [feed EXCEPT ![h] = Append(@, t)]
  /\ localTok' = [localTok EXCEPT ![h] = @ \cup {nextVal}]
  /\ nextVal' = nextVal + 1
  /\ edits' = edits + 1
  \* v8: editing a task this host does not hold creates it and mints its record
  /\ recs' = IF db[h][t] = Absent THEN [recs EXCEPT ![h][t] = @ + 1] ELSE recs
  /\ flags' = IF db[h][t] = Absent /\ recs[h][t] >= 1
              THEN SetFlag(flags, "remintedTask") ELSE flags
  /\ IF db[h][t] = Absent
     THEN /\ rid' = [rid EXCEPT ![h][t] = <<h, t, nextRid>>]
          /\ nextRid' = nextRid + 1
     ELSE UNCHANGED <<rid, nextRid>>
  /\ UNCHANGED <<baseline, head, headLog, nextId, journal, basisAfter, wt, HEADc,
                 fetched, commits, remote, pc, loc, userTok, outsides, crashes,
                 commitFails, events, imported, claim, heldBase, result>>

\* v8: an ordinary claim on a task. Admission holds another host's incoming
\* change to a claimed task; the hold is read again at every later import.
\* A claim changes no planning (its fingerprint), so it is not a local edit.
Claim(h, t) ==
  /\ claim.used < MaxClaims /\ t \notin claim.held[h] /\ db[h][t] # Absent
  /\ claim' = [claim EXCEPT !.held[h] = @ \cup {t}, !.used = @ + 1]
  /\ UNCHANGED <<db, feed, baseline, head, headLog, nextId, journal, basisAfter,
                 wt, HEADc, fetched, commits, remote, pc, loc, nextVal, localTok,
                 userTok, edits, outsides, crashes, commitFails, events, flags,
                 recs, imported, rid, nextRid, heldBase, result>>

Release(h, t) ==
  /\ t \in claim.held[h]
  /\ claim' = [claim EXCEPT !.held[h] = @ \ {t}]
  /\ UNCHANGED <<db, feed, baseline, head, headLog, nextId, journal, basisAfter,
                 wt, HEADc, fetched, commits, remote, pc, loc, nextVal, localTok,
                 userTok, edits, outsides, crashes, commitFails, events, flags,
                 recs, imported, rid, nextRid, heldBase, result>>

(* Environment: hand edit of a task file in the data worktree *)
OutsideEdit(h, t) ==
  /\ GitFree(h) /\ ~Scripted
  /\ outsides < MaxOutside
  /\ wt' = [wt EXCEPT ![h][t] = nextVal]
  /\ userTok' = [userTok EXCEPT ![h] = @ \cup {nextVal}]
  /\ nextVal' = nextVal + 1
  /\ outsides' = outsides + 1
  /\ UNCHANGED <<db, feed, baseline, head, headLog, nextId, journal, basisAfter,
                 HEADc, fetched, commits, remote, pc, loc, localTok, edits,
                 crashes, commitFails, events, flags, recs, imported, claim, rid, nextRid, heldBase, result>>

(* Environment: ordinary Git in the data worktree *)
NewCommit(h, ps, tree) ==
  /\ Len(commits) < MaxCommits
  /\ commits' = Append(commits, [parents |-> ps, tree |-> tree, author |-> h])
  /\ HEADc' = [HEADc EXCEPT ![h] = Len(commits) + 1]

GitCommit(h, S) ==   \* commit the dirty paths S (all, or a subset)
  /\ GitFree(h)
  /\ S # {} /\ S \subseteq Dirty(h)
  /\ AllowPartialCommit \/ S = Dirty(h)
  \* v3, Scripted only: an agent commits an export's files only after the
  \* export reported success (its journal is complete), as the CLI's next
  \* step says; an interrupted export is finished by running export again.
  /\ (Scripted /\ OrderCommitAfterSuccess) => ~(journal[h].present /\ ~journal[h].published)
  /\ NewCommit(h, IF HEADc[h] = 0 THEN <<>> ELSE <<HEADc[h]>>,
               [t \in Tasks |-> IF t \in S THEN wt[h][t] ELSE Tree(HEADc[h])[t]])
  /\ UNCHANGED <<db, feed, baseline, head, headLog, nextId, journal, basisAfter,
                 wt, fetched, remote, pc, loc, nextVal, localTok, userTok, edits,
                 outsides, crashes, commitFails, events, flags, recs, imported, claim, rid, nextRid, heldBase, result>>

GitRestore(h) ==      \* discard loose files: git restore --staged --worktree
  /\ GitFree(h) /\ AllowRestore /\ ~Scripted
  /\ Dirty(h) # {}
  /\ wt' = [wt EXCEPT ![h] = Tree(HEADc[h])]
  /\ UNCHANGED <<db, feed, baseline, head, headLog, nextId, journal, basisAfter,
                 HEADc, fetched, commits, remote, pc, loc, nextVal, localTok,
                 userTok, edits, outsides, crashes, commitFails, events, flags, recs, imported, claim, rid, nextRid, heldBase, result>>

GitPush(h) ==         \* fast-forward only; a non-fast-forward push is refused
  /\ GitFree(h)
  /\ HEADc[h] # 0 /\ HEADc[h] # remote
  /\ IsAnc(remote, HEADc[h])
  /\ remote' = HEADc[h]
  /\ fetched' = [fetched EXCEPT ![h] = HEADc[h]]
  /\ UNCHANGED <<db, feed, baseline, head, headLog, nextId, journal, basisAfter,
                 wt, HEADc, commits, pc, loc, nextVal, localTok, userTok, edits,
                 outsides, crashes, commitFails, events, flags, recs, imported, claim, rid, nextRid, heldBase, result>>

\* In Scripted mode an agent exports and commits its own planning before it
\* integrates another host's commits.
ReadyToIntegrate(h) ==
  Scripted => (/\ FeedSince(h, head[h].cut) \cup head[h].unexported = {}
               /\ Dirty(h) = {}
               /\ ~(journal[h].present /\ ~journal[h].published)
               \* v4: a store with no committed comparison basis yet (the
               \* first publisher after its bootstrap) confirms its exact
               \* export commit by an ordinary import before it integrates
               \* other hosts' commits, as the documented first-publisher
               \* order says.
               /\ (OrderConfirmFirst => head[h].disk.k # "U"))

GitFetch(h) ==
  /\ GitFree(h) /\ fetched[h] # remote
  /\ fetched' = [fetched EXCEPT ![h] = remote]
  /\ UNCHANGED <<db, feed, baseline, head, headLog, nextId, journal, basisAfter,
                 wt, HEADc, commits, remote, pc, loc, nextVal, localTok, userTok,
                 edits, outsides, crashes, commitFails, events, flags, recs, imported, claim, rid, nextRid, heldBase, result>>

GitMergeFF(h) ==
  /\ GitFree(h) /\ Dirty(h) = {} /\ ReadyToIntegrate(h)
  /\ fetched[h] # HEADc[h] /\ IsAnc(HEADc[h], fetched[h])
  /\ HEADc' = [HEADc EXCEPT ![h] = fetched[h]]
  /\ wt' = [wt EXCEPT ![h] = Tree(fetched[h])]
  /\ UNCHANGED <<db, feed, baseline, head, headLog, nextId, journal, basisAfter,
                 fetched, commits, remote, pc, loc, nextVal, localTok, userTok,
                 edits, outsides, crashes, commitFails, events, flags, recs, imported, claim, rid, nextRid, heldBase, result>>

\* Three-way merge; the agent resolves each conflicting path with either side.
GitMerge3(h, pick) ==
  LET a == HEADc[h]  b == fetched[h] IN
  /\ GitFree(h) /\ Dirty(h) = {} /\ ReadyToIntegrate(h)
  /\ a # 0 /\ b # 0 /\ ~IsAnc(b, a) /\ ~IsAnc(a, b)
  /\ MergeBases(a, b) # {}
  /\ LET base == CHOOSE x \in MergeBases(a, b) : TRUE
         merged == [t \in Tasks |->
           IF Tree(a)[t] = Tree(b)[t] THEN Tree(a)[t]
           ELSE IF Tree(a)[t] = Tree(base)[t] THEN Tree(b)[t]
           ELSE IF Tree(b)[t] = Tree(base)[t] THEN Tree(a)[t]
           ELSE IF pick[t] THEN Tree(a)[t] ELSE Tree(b)[t]]
     IN /\ NewCommit(h, <<a, b>>, merged)
        /\ wt' = [wt EXCEPT ![h] = merged]
  /\ UNCHANGED <<db, feed, baseline, head, headLog, nextId, journal, basisAfter,
                 fetched, remote, pc, loc, nextVal, localTok, userTok, edits,
                 outsides, crashes, commitFails, events, flags, recs, imported, claim, rid, nextRid, heldBase, result>>

Picks == [Tasks -> BOOLEAN]

-----------------------------------------------------------------------------
(* Crash: process state is lost; SQLite, files and the journal persist. *)

Crash(h) ==
  /\ pc[h] # "idle" /\ crashes < MaxCrash
  /\ SlotCrash \/ pc[h] # "rec2"
  /\ crashes' = crashes + 1
  /\ pc' = [pc EXCEPT ![h] = "idle"]
  /\ loc' = [loc EXCEPT ![h] = Idle]
  \* The one-slot window: the new journal replaced a proven, unconfirmed
  \* proof and the SQL transaction that would have confirmed it is lost.
  /\ flags' = IF pc[h] = "rec2" /\ loc[h].conf
              THEN SetFlag(flags, "proofLostInSlotWindow")
              \* v9: a crash after a live import's transaction committed
              ELSE IF pc[h] = "imp3" /\ ~loc[h].dry /\ (~loc[h].unchanged \/ loc[h].conf)
              THEN SetFlag(flags, "crashAfterImportCommit" \o h) ELSE flags
  /\ UNCHANGED <<db, feed, baseline, head, headLog, nextId, journal, basisAfter,
                 wt, HEADc, fetched, commits, remote, nextVal, localTok, userTok,
                 edits, outsides, commitFails, events, recs, imported, claim, rid, nextRid, heldBase, result>>

-----------------------------------------------------------------------------
(* EXPORT *)

\* export_base for the route that writes (no pending journal reaches it).
BaseOK(h, hd) ==
  \/ /\ hd.disk.k = "C" /\ HEADc[h] = hd.disk.c /\ Dirty(h) = {}

\* An export whose plan is non-empty writes onto HEAD; record it.
StartWrite(h, hd, conf, F) ==
  LET files == [t \in Tasks |-> IF t \in F THEN db[h][t] ELSE NoVal]
      next == [id |-> 0, cut |-> Len(feed[h]),
               disk |-> IF hd.id = 0 THEN [k |-> "U", c |-> 0, files |-> Empty]
                        ELSE [k |-> "W", c |-> hd.disk.c, files |-> files],
               source |-> hd.source,
               exported |-> IF hd.id = 0 THEN Empty ELSE Overlay(hd.exported, files),
               \* v8: held_owed: a held task's local change stays owed
               unexported |-> IF hd.id = 0 THEN {}
                              ELSE {t \in FeedSince(h, hd.cut) \cup hd.unexported :
                                      hd.pending[t] # NoVal},
               rewritten |-> hd.id = 0 \/ hd.rewritten,
               reason |-> IF hd.id = 0 THEN "bootstrap" ELSE "export",
               pending |-> hd.pending]
      J == [present |-> TRUE, head |-> next, files |-> files,
            before |-> [t \in Tasks |-> IF t \in F THEN wt[h][t] ELSE NoVal],
            parent |-> HEADc[h],
            cpaths |-> {t \in F : files[t] # Tree(HEADc[h])[t]},
            published |-> FALSE]
  IN /\ pc' = [pc EXCEPT ![h] = "rec1"]
     /\ loc' = [loc EXCEPT ![h] = [op |-> "export", conf |-> conf,
                    expect |-> head[h], J |-> J, prev |-> journal[h],
                    at |-> HEADc[h], remaining |-> F, checked |-> "none",
                    dry |-> FALSE, ids |-> <<0, 0>>]]

ExportBegin(h) ==
  /\ pc[h] = "idle"
  /\ head[h].id # 0 \/ (Bootstrap /\ h = Publisher)
  /\ LET slot == Slot(h)  J == journal[h] IN
     IF slot = "rebuild" THEN Refuse(h) /\ UNCHANGED <<flags, recs, imported, claim, rid, nextRid, heldBase, result>>
     ELSE IF slot = "current" /\ ~J.published THEN
       \* Replay at the original parent, after checking every preimage.
       IF SameParent(h) /\ \A t \in Tasks : J.files[t] # NoVal =>
                              wt[h][t] \in {J.before[t], J.files[t]}
       THEN /\ pc' = [pc EXCEPT ![h] = "pubstart"]
            /\ loc' = [loc EXCEPT ![h] = [op |-> "export", conf |-> FALSE,
                         expect |-> head[h], J |-> J, prev |-> J, at |-> HEADc[h],
                         remaining |-> {t \in Tasks : J.files[t] # NoVal},
                         checked |-> "none", dry |-> FALSE, ids |-> <<0, 0>>]]
            /\ UNCHANGED flags
       ELSE Refuse(h) /\ UNCHANGED flags
     ELSE IF slot = "current" /\ J.published /\ SameParent(h)
       THEN Refuse(h) /\ UNCHANGED flags     \* commit the export first
     ELSE IF slot = "current" /\ J.published /\ ~Exact(h)
       THEN Refuse(h) /\ UNCHANGED flags     \* pending: branch moved, import first
     ELSE
       LET conf == slot = "current" /\ J.published
           hd == IF conf THEN CompHead(h) ELSE head[h]
           changed == IF hd.id = 0 THEN {t \in Tasks : db[h][t] # Absent}
                      ELSE FeedSince(h, hd.cut) \cup hd.unexported
           heldT == {t \in Tasks : hd.pending[t] # NoVal}
           F == {t \in changed \ heldT : db[h][t] # wt[h][t]}
       IN
       \* v8: a held task whose planning changed here conflicts (ImportConflict)
       IF \E t \in changed \cap heldT : db[h][t] # hd.pending[t]
         THEN Refuse(h) /\ UNCHANGED flags
       ELSE IF hd.id = 0 THEN
         \* bootstrap: complete export into an unoccupied folder
         IF /\ \A t \in Tasks : wt[h][t] \in {Absent, db[h][t]}
            /\ {t \in F : db[h][t] # Tree(HEADc[h])[t]} # {}
         THEN StartWrite(h, hd, FALSE, F) /\ UNCHANGED flags
         ELSE Refuse(h) /\ UNCHANGED flags
       ELSE IF hd.rewritten /\ hd.disk.k = "U"
         THEN Refuse(h) /\ UNCHANGED flags   \* no committed comparison basis
       ELSE IF ~BaseOK(h, hd) THEN Refuse(h) /\ UNCHANGED flags
       ELSE IF F = {} THEN
         IF conf
         THEN /\ pc' = [pc EXCEPT ![h] = "conf1"]
              /\ loc' = [loc EXCEPT ![h] = [op |-> "export", conf |-> TRUE,
                           expect |-> head[h], J |-> J, prev |-> J, at |-> HEADc[h],
                           remaining |-> {}, checked |-> "none", dry |-> FALSE,
                           ids |-> <<0, 0>>]]
              /\ UNCHANGED flags
         ELSE Refuse(h) /\ UNCHANGED flags   \* unchanged, nothing written
       ELSE StartWrite(h, hd, conf, F) /\ UNCHANGED flags
  /\ UNCHANGED <<db, feed, baseline, head, headLog, nextId, journal, basisAfter,
                 wt, HEADc, fetched, commits, remote, nextVal, localTok, userTok,
                 edits, outsides, crashes, commitFails, events, recs, imported, claim, rid, nextRid, heldBase, result>>

\* Inside record_task_sync_folder_publication's open transaction: CAS checks,
\* check_head, then the new journal replaces the slot on disk.
ExportRetain(h) ==
  /\ pc[h] = "rec1"
  /\ LET L == loc[h] IN
     IF head[h] # L.expect \/ HEADc[h] # L.at
     THEN Refuse(h) /\ UNCHANGED <<journal, basisAfter, nextId, recs, imported, claim, rid, nextRid, heldBase, result>>
     ELSE LET ids == IF L.conf THEN <<nextId, nextId + 1>> ELSE <<0, nextId>>
              nxt == [L.J.head EXCEPT !.id = ids[2]]
              J2 == [L.J EXCEPT !.head = nxt]
          IN /\ journal' = [journal EXCEPT ![h] = J2]
             /\ basisAfter' = [basisAfter EXCEPT ![h] = FALSE]
             /\ nextId' = nextId + 2
             /\ pc' = [pc EXCEPT ![h] = "rec2"]
             /\ loc' = [loc EXCEPT ![h] = [L EXCEPT !.J = J2, !.ids = ids]]
  /\ UNCHANGED <<db, feed, baseline, head, headLog, wt, HEADc, fetched, commits,
                 remote, nextVal, localTok, userTok, edits, outsides, crashes,
                 commitFails, events, flags, recs, imported, claim, rid, nextRid, heldBase, result>>

\* SQL commit of the confirmation (if any) and the new head.
ExportCommit(h) ==
  /\ pc[h] = "rec2"
  /\ LET L == loc[h]
         cid == L.ids[1]
         nid == L.ids[2]
         prevHead == IF L.conf THEN cid ELSE head[h].id
         nxt == L.J.head
     IN /\ head' = [head EXCEPT ![h] = nxt]
        /\ UNCHANGED journal
        /\ headLog' = [headLog EXCEPT ![h] = @ \cup {nid} \cup
                                               (IF L.conf THEN {cid} ELSE {})]
        /\ baseline' = IF L.conf
                       THEN [baseline EXCEPT ![h] = Overlay(@, L.prev.files)]
                       ELSE baseline
        /\ flags' = IF L.conf THEN AdoptCheck(flags, L.prev, HEADc[h]) ELSE flags
        /\ pc' = [pc EXCEPT ![h] = "pubstart"]
        /\ UNCHANGED loc
  /\ UNCHANGED <<db, feed, nextId, basisAfter, wt, HEADc, fetched, commits, remote,
                 nextVal, localTok, userTok, edits, outsides, crashes, commitFails,
                 events, recs, imported, claim, rid, nextRid, heldBase, result>>

\* The SQL commit fails after the journal was retained: restore the slot.
ExportCommitFails(h) ==
  /\ pc[h] = "rec2" /\ commitFails < MaxCommitFail
  /\ commitFails' = commitFails + 1
  /\ journal' = [journal EXCEPT ![h] = loc[h].prev]
  /\ Refuse(h)
  /\ UNCHANGED <<db, feed, baseline, head, headLog, nextId, basisAfter, wt, HEADc,
                 fetched, commits, remote, nextVal, localTok, userTok, edits,
                 outsides, crashes, events, flags, recs, imported, claim, rid, nextRid, heldBase, result>>

\* v5: publish_files' data.check_head() runs once, at publication start
\* (directory/incremental.rs publish_files), not per path.
PubStart(h) ==
  /\ pc[h] = "pubstart"
  /\ IF HEADc[h] = loc[h].J.parent
     THEN pc' = [pc EXCEPT ![h] = "pub"] /\ UNCHANGED loc
     ELSE Refuse(h)
  /\ UNCHANGED <<db, feed, baseline, head, headLog, nextId, journal, basisAfter, wt,
                 HEADc, fetched, commits, remote, nextVal, localTok, userTok, edits,
                 outsides, crashes, commitFails, events, flags, recs, imported, claim, rid, nextRid, heldBase, result>>

\* check_preimage for one path, then (separately) the rename.
PubCheck(h, t) ==
  /\ pc[h] = "pub" /\ loc[h].checked = "none" /\ t \in loc[h].remaining
  /\ LET J == loc[h].J IN
     IF wt[h][t] \in {J.before[t], J.files[t]}
     THEN /\ loc' = [loc EXCEPT ![h].checked = t]
          /\ UNCHANGED pc
     ELSE Refuse(h)
  /\ UNCHANGED <<db, feed, baseline, head, headLog, nextId, journal, basisAfter, wt,
                 HEADc, fetched, commits, remote, nextVal, localTok, userTok, edits,
                 outsides, crashes, commitFails, events, flags, recs, imported, claim, rid, nextRid, heldBase, result>>

PubWrite(h) ==
  /\ pc[h] = "pub" /\ loc[h].checked # "none"
  /\ LET t == loc[h].checked  J == loc[h].J  cur == wt[h][t] IN
     /\ wt' = [wt EXCEPT ![h][t] = J.files[t]]
     /\ flags' =
          LET f1 == IF cur \in userTok[h] /\ cur \notin CommitVals(t)
                       /\ cur # J.files[t]
                    THEN SetFlag(flags, "userEditLost") ELSE flags
          IN IF cur \notin {Tree(J.parent)[t], J.files[t]}
             THEN SetFlag(f1, "foreignOverwrite") ELSE f1
     /\ loc' = [loc EXCEPT ![h].checked = "none", ![h].remaining = @ \ {t}]
  /\ UNCHANGED <<db, feed, baseline, head, headLog, nextId, journal, basisAfter,
                 HEADc, fetched, commits, remote, pc, nextVal, localTok, userTok,
                 edits, outsides, crashes, commitFails, events, recs, imported, claim, rid, nextRid, heldBase, result>>

\* publication_tip_matches, then the journal is kept, marked published.
PubDone(h) ==
  /\ pc[h] = "pub" /\ loc[h].checked = "none" /\ loc[h].remaining = {}
  /\ IF HEADc[h] = loc[h].J.parent
     THEN journal' = [journal EXCEPT ![h].published = TRUE]
     ELSE UNCHANGED journal
  /\ Refuse(h)
  /\ UNCHANGED <<db, feed, baseline, head, headLog, nextId, basisAfter, wt, HEADc,
                 fetched, commits, remote, nextVal, localTok, userTok, edits,
                 outsides, crashes, commitFails, events, flags, recs, imported, claim, rid, nextRid, heldBase, result>>

\* finish_unchanged_export with a proof: SQL confirmation, then discard.
ConfirmOnly(h) ==
  /\ pc[h] = "conf1"
  /\ IF head[h] # loc[h].expect \/ HEADc[h] # loc[h].at
     THEN Refuse(h) /\ UNCHANGED <<head, headLog, baseline, nextId, basisAfter, recs, imported, claim, rid, nextRid, heldBase, result>>
     ELSE /\ head' = [head EXCEPT ![h] = ConfirmHead(h, nextId)]
          /\ headLog' = [headLog EXCEPT ![h] = @ \cup {nextId}]
          /\ baseline' = [baseline EXCEPT ![h] = ConfirmBaseline(h)]
          /\ nextId' = nextId + 1
          /\ basisAfter' = [basisAfter EXCEPT ![h] = TRUE]
          /\ pc' = [pc EXCEPT ![h] = "conf2"]
          /\ UNCHANGED loc
  /\ flags' = IF head[h] = loc[h].expect /\ HEADc[h] = loc[h].at
              THEN AdoptCheck(flags, journal[h], HEADc[h]) ELSE flags
  /\ UNCHANGED <<db, feed, journal, wt, HEADc, fetched, commits, remote, nextVal,
                 localTok, userTok, edits, outsides, crashes, commitFails, events, recs, imported, claim, rid, nextRid, heldBase, result>>

DropJournal(h) ==
  /\ journal' = [journal EXCEPT ![h] = NoJournal]
  /\ flags' = IF journal[h].present
                 /\ (journal[h].published \/ journal[h].head.id \in headLog[h])
                 /\ ~basisAfter[h]
              THEN SetFlag(flags, "journalDroppedEarly") ELSE flags

ConfirmDiscard(h) ==
  /\ pc[h] = "conf2"
  /\ DropJournal(h)
  /\ Refuse(h)
  /\ UNCHANGED <<db, feed, baseline, head, headLog, nextId, basisAfter, wt, HEADc,
                 fetched, commits, remote, nextVal, localTok, userTok, edits,
                 outsides, crashes, commitFails, events, recs, imported, claim, rid, nextRid, heldBase, result>>

-----------------------------------------------------------------------------
(* IMPORT (ordinary, no explicit basis), optionally --dry-run *)

\* v9 ghost: an import started on h after a crash that followed an import's
\* SQL commit on h (the retry), so the retry is observable even when, as in
\* Rust, it returns the unchanged receipt.
Retried(h) == IF flags["crashAfterImportCommit" \o h]
              THEN SetFlag(flags, "postCommitRetry") ELSE flags

ImportBegin(h, dry) ==
  /\ pc[h] = "idle" /\ head[h].id # 0
  /\ LET slot == Slot(h)  J == journal[h]
         conf == slot = "current" /\ J.published /\ Exact(h)
         owner == slot = "current" /\ ~dry
         hd == IF conf THEN CompHead(h) ELSE head[h]
         ib == ImportBasis(hd)
         inc == HEADc[h]
     IN
     IF slot = "rebuild" \/ (slot = "current" /\ ~J.published)
       THEN Refuse(h) /\ UNCHANGED result /\ UNCHANGED flags          \* interrupted: finish via export
     ELSE IF hd.rewritten /\ ib # 0
       THEN Refuse(h) /\ UNCHANGED result /\ flags' = SetFlag(flags, "unmodeledRoute")
     ELSE IF ib = 0 THEN Refuse(h) /\ UNCHANGED result /\ UNCHANGED flags  \* needs --basis
     ELSE IF Dirty(h) # {} THEN Refuse(h) /\ UNCHANGED result /\ UNCHANGED flags \* commit first
     \* v2: an import with nothing to read, confirm or discard returns the
     \* unchanged receipt with no durable effect: a stutter, as in Rust.
     ELSE IF inc = ib /\ hd.disk.k # "W" /\ ~conf /\ ~owner
             /\ \A t \in Tasks : hd.pending[t] = NoVal
       THEN Refuse(h) /\ UNCHANGED result /\ flags' = Retried(h)
     ELSE
       LET W == hd.disk.k = "W"
           from == hd.disk.c
           files == hd.disk.files
           rng == {from} \cup (Anc(inc) \ Anc(from))
           pub(t) == \E x \in rng : Tree(x)[t] = files[t]
           discarded == IF W THEN {t \in Tasks : files[t] # NoVal /\ ~pub(t)} ELSE {}
           delta == Changed(ib, inc)
           ch1 == [t \in Tasks |->
                    IF t \in discarded
                    THEN IF Tree(inc)[t] = Tree(from)[t] THEN NoVal ELSE Tree(inc)[t]
                    ELSE IF t \in delta THEN Tree(inc)[t] ELSE NoVal]
           written1 == [t \in Tasks |->
                    IF W /\ files[t] # NoVal /\ t \notin discarded THEN files[t]
                    ELSE IF W /\ (hd.exported[t] # NoVal \/ t \in discarded)
                            /\ (t \in discarded \/ Tree(from)[t] = hd.exported[t])
                    THEN Tree(from)[t] ELSE NoVal]
           reread == {t \in Tasks : hd.disk.k # "U" /\ hd.exported[t] # NoVal
                                    /\ ch1[t] = NoVal /\ t \notin discarded}
           heldT == {t \in Tasks : hd.pending[t] # NoVal}
           changes == [t \in Tasks |->
                    IF t \in reread /\ Tree(inc)[t] # hd.exported[t]
                    THEN Tree(inc)[t]
                    \* v8: the tasks the last import held are read again
                    ELSE IF t \in heldT THEN Tree(inc)[t]
                    ELSE ch1[t]]
           shared == [t \in Tasks |->
                    IF t \in discarded /\ ch1[t] = NoVal THEN Tree(from)[t]
                    ELSE IF t \in reread /\ Tree(inc)[t] = hd.exported[t]
                    THEN Tree(inc)[t] ELSE NoVal]
       IN /\ pc' = [pc EXCEPT ![h] = "imp2"]
          \* v8: with held tasks the import that confirms also applies
          /\ flags' = Retried(h)
          \* v11: a started import clears the outcome, so its transaction
          \* must report afresh (no stale refusal can stand for it)
          /\ result' = [result EXCEPT ![h] = NoResult]
          /\ loc' = [loc EXCEPT ![h] = [op |-> "import", conf |-> conf,
                       owner |-> owner, dry |-> dry, expect |-> head[h],
                       at |-> inc, hd |-> hd, discarded |-> discarded,
                       changes |-> changes, written |-> written1,
                       shared |-> shared,
                       unchanged |-> (inc = ib /\ ~W /\ heldT = {})]]
  /\ UNCHANGED <<db, feed, baseline, head, headLog, nextId, journal, basisAfter,
                 wt, HEADc, fetched, commits, remote, nextVal, localTok, userTok,
                 edits, outsides, crashes, commitFails, events, recs, imported, claim, rid, nextRid, heldBase>>

\* The one import transaction: confirmation (if proven), admission, head.
ImportApply(h) ==
  /\ pc[h] = "imp2"
  /\ LET L == loc[h]
         okCAS == head[h] = L.expect /\ HEADc[h] = L.at
         \* state after the confirmation, inside the same transaction
         b0 == IF L.conf THEN ConfirmBaseline(h) ELSE baseline[h]
         h0 == IF L.conf THEN ConfirmHead(h, nextId) ELSE head[h]
         local == FeedSince(h, h0.cut) \cup h0.unexported \cup L.discarded
         pendT == {t \in Tasks : h0.pending[t] # NoVal}
         \* v8: held_changed: a held task whose planning changed here stays
         \* held at its old fingerprint; a claimed task's change is held.
         changedHeld == {t \in pendT : db[h][t] # h0.pending[t]}
         touchedAll == {t \in Tasks : L.changes[t] # NoVal}
         claimHeld == {t \in touchedAll \ changedHeld :
                         t \in claim.held[h] /\ db[h][t] # L.changes[t]}
         held == changedHeld \cup claimHeld
         \* a task the last import held keeps the baseline it was held at
         joined == Overlay(b0, [t \in Tasks |->
                     IF t \in pendT THEN NoVal
                     ELSE IF L.shared[t] # NoVal THEN L.shared[t] ELSE L.written[t]])
         agreed(t) == IF L.written[t] # NoVal THEN L.written[t] ELSE joined[t]
         refusing == {t \in local \ pendT : ~(db[h][t] = agreed(t)
                         \/ (L.changes[t] # NoVal /\ db[h][t] = L.changes[t]))}
         touched == touchedAll \ held
         apply == {t \in touched : db[h][t] # L.changes[t]}
         applied == [t \in Tasks |-> IF t \in touched THEN L.changes[t] ELSE NoVal]
         newDb == [t \in Tasks |-> IF t \in touched THEN L.changes[t] ELSE db[h][t]]
         order == CHOOSE s \in [1..Cardinality(apply) -> apply] :
                    Range(s) = apply
         newHead == [id |-> nextId + 1, cut |-> Len(feed[h]) + Cardinality(apply),
                     disk |-> [k |-> "C", c |-> L.at, files |-> Empty],
                     source |-> L.at, exported |-> Empty, unexported |-> local,
                     rewritten |-> FALSE, reason |-> "import",
                     pending |-> [t \in Tasks |->
                        IF t \in changedHeld THEN h0.pending[t]
                        ELSE IF t \in claimHeld THEN db[h][t] ELSE NoVal]]
         newEvents == {<<L.at, t, L.changes[t]>> : t \in apply}
         lost == \E t \in apply : db[h][t] \in localTok[h]
                                  /\ db[h][t] \notin CommitVals(t)
         created == {t \in apply : db[h][t] = Absent /\ L.changes[t] # Absent}
     IN
     IF ~okCAS THEN /\ Refuse(h)
                    /\ result' = [result EXCEPT ![h] = [kind |-> "moved", tasks |-> {}]]
                    /\ UNCHANGED <<db, feed, baseline, head, headLog,
                                   nextId, basisAfter, events, flags, recs, imported, claim, rid, nextRid, heldBase>>
     ELSE IF L.unchanged THEN
       \* unchanged route: only the confirmation, if any, is recorded
       /\ IF L.conf /\ ~L.dry
          THEN /\ head' = [head EXCEPT ![h] = h0]
               /\ headLog' = [headLog EXCEPT ![h] = @ \cup {nextId}]
               /\ baseline' = [baseline EXCEPT ![h] = b0]
               /\ nextId' = nextId + 2
               /\ basisAfter' = [basisAfter EXCEPT ![h] = TRUE]
               /\ flags' = AdoptCheck(flags, journal[h], HEADc[h])
          ELSE UNCHANGED <<head, headLog, baseline, nextId, basisAfter, flags>>
       /\ pc' = [pc EXCEPT ![h] = "imp3"]
       /\ result' = [result EXCEPT ![h] = [kind |-> "unchanged", tasks |-> {}]]
       /\ UNCHANGED <<db, feed, events, loc, recs, imported, claim, rid, nextRid, heldBase>>
     ELSE IF touchedAll \cap refusing # {} THEN
       \* divergent planning: the whole transaction rolls back, and the
       \* refusal (DivergentPlanning) names every task it refuses (v10)
       /\ Refuse(h)
       \* v11 NEGATIVE CONTROL (FaultySilent): after the first explicit
       \* conflict, a later divergent refusal leaves the outcome untouched
       /\ result' = IF FaultySilent /\ flags["conflictOnce"] THEN result
                    ELSE [result EXCEPT ![h] = [kind |-> "conflict",
                                                tasks |-> touchedAll \cap refusing]]
       /\ flags' = IF FaultySilent THEN SetFlag(flags, "conflictOnce") ELSE flags
       /\ UNCHANGED <<db, feed, baseline, head, headLog, nextId,
                      basisAfter, events, recs, imported, claim, rid, nextRid, heldBase>>
     ELSE IF L.dry THEN
       /\ pc' = [pc EXCEPT ![h] = "imp3"]
       /\ result' = [result EXCEPT ![h] = [kind |-> "dryrun", tasks |-> {}]]
       /\ UNCHANGED <<db, feed, baseline, head, headLog, nextId, basisAfter,
                      events, flags, loc, recs, imported, claim, rid, nextRid, heldBase>>
     ELSE
       /\ db' = [db EXCEPT ![h] = newDb]
       /\ feed' = [feed EXCEPT ![h] = @ \o order]
       /\ baseline' = [baseline EXCEPT ![h] = Overlay(joined, applied)]
       /\ head' = [head EXCEPT ![h] = newHead]
       /\ headLog' = [headLog EXCEPT ![h] = @ \cup {nextId + 1} \cup
                                              (IF L.conf THEN {nextId} ELSE {})]
       /\ nextId' = nextId + 2
       /\ basisAfter' = [basisAfter EXCEPT ![h] = TRUE]
       /\ events' = [events EXCEPT ![h] = @ \cup newEvents]
       /\ flags' = LET f1 == IF lost THEN SetFlag(flags, "localEditLost") ELSE flags
                       f2 == IF newEvents \cap events[h] # {}
                             THEN SetFlag(f1, "duplicateVersion") ELSE f1
                       f3 == IF L.conf
                             THEN SetFlag(AdoptCheck(f2, journal[h], HEADc[h]),
                                          "confirmApplyReached")
                             ELSE f2
                       f4 == IF \E t \in created : recs[h][t] >= 1
                             THEN SetFlag(f3, "remintedTask") ELSE f3
                       f5 == IF L.conf /\ apply # {}
                             THEN SetFlag(f4, "confirmApplyNonEmpty") ELSE f4
                   IN IF created # {} THEN SetFlag(f5, "freshImported") ELSE f5
       /\ recs' = [recs EXCEPT ![h] = [t \in Tasks |->
                      IF t \in created THEN recs[h][t] + 1 ELSE recs[h][t]]]
       /\ imported' = [imported EXCEPT ![h] = @ \cup {L.at}]
       \* v9: an import mints a record only for a task it creates; the
       \* NEGATIVE CONTROL also replaces the record of an existing task
       /\ rid' = [rid EXCEPT ![h] = [t \in Tasks |->
                    IF t \in created \/ (FaultyReplace /\ t \in apply)
                    THEN <<h, t, nextRid>> ELSE rid[h][t]]]
       /\ nextRid' = IF created # {} \/ (FaultyReplace /\ apply # {})
                     THEN nextRid + 1 ELSE nextRid
       /\ heldBase' = [heldBase EXCEPT ![h] = [t \in Tasks |->
                        IF t \in claimHeld \ pendT THEN Overlay(joined, applied)[t]
                        ELSE IF t \in held THEN heldBase[h][t] ELSE NoVal]]
       /\ pc' = [pc EXCEPT ![h] = "imp3"]
       \* v10: the receipt names the tasks this import holds
       /\ result' = [result EXCEPT ![h] = [kind |-> "applied", tasks |-> held]]
       /\ UNCHANGED loc
  /\ UNCHANGED <<journal, wt, HEADc, fetched, commits, remote, nextVal, localTok,
                 userTok, edits, outsides, crashes, commitFails, claim>>

\* recovery.finish: the owned slot is dropped after a live import.
ImportFinish(h) ==
  /\ pc[h] = "imp3"
  /\ IF loc[h].owner THEN DropJournal(h) ELSE UNCHANGED <<journal, flags, recs, imported, claim, rid, nextRid, heldBase, result>>
  /\ Refuse(h)
  /\ UNCHANGED <<db, feed, baseline, head, headLog, nextId, basisAfter, wt, HEADc,
                 fetched, commits, remote, nextVal, localTok, userTok, edits,
                 outsides, crashes, commitFails, events, recs, imported, claim, rid, nextRid, heldBase, result>>

\* First import of an empty store with --empty-basis (complete route).
ImportEmpty(h) ==
  /\ Bootstrap /\ h # Publisher
  /\ pc[h] = "idle" /\ head[h].id = 0
  /\ HEADc[h] # 0 /\ Dirty(h) = {}
  /\ \A t \in Tasks : db[h][t] = Absent
  /\ LET tr == Tree(HEADc[h])
         apply == {t \in Tasks : tr[t] # Absent}
         order == CHOOSE s \in [1..Cardinality(apply) -> apply] : Range(s) = apply
     IN /\ db' = [db EXCEPT ![h] = tr]
        /\ feed' = [feed EXCEPT ![h] = @ \o order]
        /\ baseline' = [baseline EXCEPT ![h] = tr]
        /\ head' = [head EXCEPT ![h] =
             [id |-> nextId, cut |-> Len(feed[h]) + Cardinality(apply),
              disk |-> [k |-> "C", c |-> HEADc[h], files |-> Empty],
              source |-> HEADc[h], exported |-> Empty, unexported |-> {},
              rewritten |-> FALSE, reason |-> "import", pending |-> Empty]]
        /\ events' = [events EXCEPT ![h] = @ \cup {<<HEADc[h], t, tr[t]>> : t \in apply}]
        /\ recs' = [recs EXCEPT ![h] = [t \in Tasks |->
                       IF t \in apply THEN recs[h][t] + 1 ELSE recs[h][t]]]
        /\ imported' = [imported EXCEPT ![h] = @ \cup {HEADc[h]}]
        /\ rid' = [rid EXCEPT ![h] = [t \in Tasks |->
                     IF t \in apply THEN <<h, t, nextRid>> ELSE rid[h][t]]]
        /\ nextRid' = nextRid + 1
        /\ flags' = IF \E t \in apply : recs[h][t] >= 1
                    THEN SetFlag(flags, "remintedTask") ELSE flags
  /\ headLog' = [headLog EXCEPT ![h] = @ \cup {nextId}]
  /\ nextId' = nextId + 1
  /\ UNCHANGED <<journal, basisAfter, wt, HEADc, fetched, commits, remote, pc, loc,
                 nextVal, localTok, userTok, edits, outsides, crashes, commitFails, claim,
                 heldBase, result>>

-----------------------------------------------------------------------------
\* Starting an operation counts against MaxOps only when it proceeds.
Counted(A, h) == /\ ops < MaxOps /\ A
                 /\ ops' = IF CountOps /\ pc'[h] # "idle" THEN ops + 1 ELSE ops
XBegin(h) == Counted(ExportBegin(h), h)
IBegin(h, dry) == Counted(ImportBegin(h, dry), h)

Steps(h) ==
  \/ ExportRetain(h) \/ ExportCommit(h) \/ ExportCommitFails(h)
  \/ PubStart(h) \/ \E t \in Tasks : PubCheck(h, t)
  \/ PubWrite(h) \/ PubDone(h) \/ ConfirmOnly(h) \/ ConfirmDiscard(h)
  \/ ImportApply(h) \/ ImportFinish(h) \/ ImportEmpty(h)

EngramStep(h) ==
  \/ XBegin(h) \/ IBegin(h, FALSE) \/ (AllowDryRun /\ IBegin(h, TRUE))
  \/ (Steps(h) /\ UNCHANGED ops)

GitStep(h) ==
  \/ \E S \in SUBSET Tasks : GitCommit(h, S)
  \/ GitRestore(h) \/ GitPush(h) \/ GitFetch(h) \/ GitMergeFF(h)
  \/ \E p \in Picks : GitMerge3(h, p)

EnvStep(h) ==
  \/ \E t \in Tasks : LocalEdit(h, t)
  \/ \E t \in Tasks : Claim(h, t)
  \/ \E t \in Tasks : Release(h, t)
  \/ \E t \in Tasks : OutsideEdit(h, t)
  \/ Crash(h)

Next == \E h \in Hosts : EngramStep(h) \/ ((GitStep(h) \/ EnvStep(h)) /\ UNCHANGED ops)

Fairness == \A h \in Hosts :
  LET F(A) == A /\ UNCHANGED ops IN
  /\ WF_vars(XBegin(h)) /\ WF_vars(F(ExportRetain(h))) /\ WF_vars(F(ExportCommit(h)))
  /\ WF_vars(F(PubStart(h))) /\ WF_vars(F(\E t \in Tasks : PubCheck(h, t)))
  /\ WF_vars(F(PubWrite(h)))
  /\ WF_vars(F(PubDone(h))) /\ WF_vars(F(ConfirmOnly(h))) /\ WF_vars(F(ConfirmDiscard(h)))
  /\ WF_vars(IBegin(h, FALSE)) /\ WF_vars(F(ImportApply(h)))
  /\ WF_vars(F(ImportFinish(h))) /\ WF_vars(F(ImportEmpty(h)))
  /\ WF_vars(F(GitCommit(h, Dirty(h)))) /\ WF_vars(F(GitPush(h)))
  /\ WF_vars(F(GitFetch(h))) /\ WF_vars(F(GitMergeFF(h)))
  /\ WF_vars(F(\E p \in Picks : GitMerge3(h, p)))

Spec == Init /\ [][Next]_vars
LiveSpec == Init /\ [][Next]_vars /\ Fairness

-----------------------------------------------------------------------------
(* Safety *)

NoUserEditLost == ~flags["userEditLost"]
NoForeignOverwrite == ~flags["foreignOverwrite"]
NoLocalEditLost == ~flags["localEditLost"]
JournalKeptUntilBasis == ~flags["journalDroppedEarly"]
ProofKeptInSlotWindow == ~flags["proofLostInSlotWindow"]
NoInexactAdoption == ~flags["adoptedInexact"]
NoDuplicateVersion == ~flags["duplicateVersion"]
\* v6: no retry or repeated import creates a second local record for a task id.
NoRemintedTask == ~flags["remintedTask"]
\* v8: at most one record was ever minted per (host, task id)
TaskRecordsUnique ==
  \A h \in Hosts : \A t \in Tasks : recs[h][t] <= 1
\* every task the store holds has exactly its one record, and no other exists
RecordsMatchStore ==
  \A h \in Hosts : \A t \in Tasks :
     /\ (recs[h][t] = 1) <=> (db[h][t] # Absent)
     /\ (rid[h][t] # NoRid) <=> (db[h][t] # Absent)
\* v9: a record's identity, once minted, never changes: no replacement of the
\* record under an existing task id, even one-for-one (no second mint counted)
NoReplacedRecord ==
  [][\A h \in Hosts : \A t \in Tasks :
       rid[h][t] # NoRid => rid'[h][t] = rid[h][t]]_vars
\* v9: a pending task keeps the baseline recorded by the import that held it
PendingKeepsBaseline ==
  \A h \in Hosts : \A t \in Tasks :
     head[h].pending[t] # NoVal => baseline[h][t] = heldBase[h][t]
\* v8 reachability witnesses, each EXPECTED to be violated in its own
\* configuration: TLC's trace shows the route is reached, not excluded.
NoConfirmApply == ~flags["confirmApplyReached"]
NoFreshImport == ~flags["freshImported"]
\* v9 witnesses: the confirm-and-apply import applies a non-empty set (a task
\* released before it), and an import is retried after a crash that followed
\* an import's SQL commit
NoConfirmApplyNonEmpty == ~flags["confirmApplyNonEmpty"]
NoPostCommitRetry == ~flags["postCommitRetry"]
\* v10 witness: an import reports an explicit conflict (EXPECTED violated in
\* ConflictReach)
NoConflictReported == \A h \in Hosts : result[h].kind # "conflict"

\* v10: explicit conflict rather than silent reset or merge. A task DIVERGES
\* in an import when its incoming change differs from a local planning edit
\* that no commit holds (defined from the edit history, independently of the
\* import's own refusal rule). Every import transaction (ImportApply; a crash
\* is excluded) that meets a diverging task must refuse as an explicit
\* conflict naming it, and change neither the store, its baseline nor its head.
Diverges(h, t) ==
  /\ loc[h].op = "import" /\ loc[h].changes[t] # NoVal
  /\ head[h].pending[t] = NoVal
  /\ db[h][t] \in localTok[h] /\ db[h][t] \notin CommitVals(t)
  /\ db[h][t] # loc[h].changes[t]
ExplicitConflict ==
  [][\A h \in Hosts :
       ( /\ pc[h] = "imp2" /\ pc'[h] # "imp2" /\ crashes' = crashes
         /\ head[h] = loc[h].expect /\ HEADc[h] = loc[h].at
         /\ \E t \in Tasks : Diverges(h, t) )
       => /\ result'[h].kind = "conflict"
          /\ {t \in Tasks : Diverges(h, t)} \subseteq result'[h].tasks
          /\ db'[h] = db[h] /\ baseline'[h] = baseline[h] /\ head'[h] = head[h]]_vars
\* v10: no silent merge: an import writes a task only with a document some
\* commit holds (one side's bytes), never an invented combination
NoInventedValue ==
  [][\A h \in Hosts : \A t \in Tasks :
       (edits' = edits /\ db'[h][t] # db[h][t]) => db'[h][t] \in CommitVals(t)]_vars
ModeledRoutesOnly == ~flags["unmodeledRoute"]

\* A committed comparison basis is exactly the commit's content.
BasisIsCommit ==
  \A h \in Hosts : head[h].disk.k = "C" =>
     \A t \in Tasks : head[h].pending[t] = NoVal =>
        baseline[h][t] = Tree(head[h].disk.c)[t]

\* No source head for content not imported: the store holds the commit's
\* content for every task except local changes still owed to an export.
SourceImported ==
  \A h \in Hosts : head[h].disk.k = "C" =>
     \A t \in Tasks \ Owed(h) : head[h].pending[t] = NoVal =>
        db[h][t] = Tree(head[h].disk.c)[t]

\* v7: Rust's FolderHead.source names the data commit the last import read
\* (folder_head.rs). It may only name a commit whose content an import of
\* this host actually applied (or the seed both hosts start from).
SourceIsImported ==
  \A h \in Hosts : head[h].source = 0 \/ head[h].source \in imported[h]

\* Every local planning edit that no commit holds yet is still owed.
LocalEditOwed ==
  \A h \in Hosts : \A t \in Tasks :
     (db[h][t] \in localTok[h] /\ db[h][t] \notin CommitVals(t)) =>
        t \in Owed(h)

\* Own-export adoption only at the exact parent with exactly its paths:
\* whenever a head records commit c as its export's confirmed basis, c's
\* tree is the parent's tree with the export's files over it.
\* (Checked through BasisIsCommit together with the adoptedInexact flag.)

\* A dry-run import leaves every durable variable unchanged.
DryRunHarmless ==
  [][\A h \in Hosts :
       ( \* the dry run's first step, ImportBegin(h, TRUE) ...
         (pc[h] = "idle" /\ pc'[h] = "imp2" /\ loc'[h].op = "import" /\ loc'[h].dry)
         \* ... and every later step of that dry run, through ImportFinish
       \/ (pc[h] \in {"imp2", "imp3"} /\ loc[h].op = "import" /\ loc[h].dry
           /\ pc'[h] # pc[h]) )
       => UNCHANGED <<db, feed, baseline, head, headLog, journal, basisAfter,
                      events, recs, imported, wt, HEADc, fetched, commits, remote, claim, rid, nextRid, heldBase>>]_vars

Inv == /\ NoUserEditLost /\ NoForeignOverwrite /\ NoLocalEditLost
       /\ JournalKeptUntilBasis /\ ProofKeptInSlotWindow /\ NoInexactAdoption
       /\ NoDuplicateVersion /\ ModeledRoutesOnly /\ BasisIsCommit
       /\ SourceImported /\ LocalEditOwed

-----------------------------------------------------------------------------
(* Bounded convergence under quiescence (Scripted configurations) *)

Converged ==
  /\ \A h \in Hosts : /\ pc[h] = "idle" /\ Dirty(h) = {}
                      /\ HEADc[h] = remote /\ db[h] = Tree(remote)
                      /\ head[h].disk.k = "C" /\ head[h].disk.c = remote
                      /\ Owed(h) = {}
                      /\ \A t \in Tasks : head[h].pending[t] = NoVal

EventuallyConverged == <>[]Converged

\* State constraint
Bounds == Len(commits) <= MaxCommits /\ \A h \in Hosts : Len(feed[h]) <= MaxEdits + 4
=============================================================================
