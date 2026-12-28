--------------------------- MODULE UpstreamSwitch ---------------------------
(* A model of upstream rotation in src/upstream/mod.rs: which upstream a query goes to, how  *)
(* failures move an upstream to the back, how the background probe brings it forward again, *)
(* and when the service records that only the cache is holding (src/bin/phylode/service.rs, *)
(* the `spawn_reprobe` callback writing `UpstreamsDown` and `UpstreamsRecovered`).           *)
(*                                                                                            *)
(* Several queries run at once and share each upstream's failure count with the background   *)
(* probe. Each step is one indivisible piece of the code: one atomic load, store or          *)
(* fetch_add, or one answer coming back. An upstream answers or not by its state at the       *)
(* moment it handles the request, and that answer reaches Phylode in a later step, so an      *)
(* answer can arrive after the upstream has gone down or come back.                           *)
(*                                                                                            *)
(* The failure count is kept at most DEMOTE_AFTER_FAILURES. Every reader only asks whether it *)
(* has reached that value, and a store of 0 or an increment gives the same answer to that     *)
(* question whether the count stops there or keeps rising, so nothing the code decides is     *)
(* lost.                                                                                      *)
(*                                                                                            *)
(* Not modelled: the in-flight limit (`Outcome::Busy` touches no count), duplicate queries    *)
(* waiting on one another (`Coalescer`; one resolve_once runs for them all), the half-second  *)
(* sleep (any order of steps is allowed, so every timing is covered), and the count wrapping  *)
(* past u32::MAX, which takes about four billion failed queries.                             *)

EXTENDS Naturals, Sequences, FiniteSets

CONSTANTS
    Upstreams,     \* the configured upstreams, 1..N in configuration order
    Queries,       \* queries that can be resolving at the same time
    SkipDemoted,   \* TRUE: order() leaves demoted upstreams out (the broken order P1 guards)
    Reprobe,       \* "asks": reprobe_demoted as written; "off": no background probe;
                   \* "resets": a demoted upstream is restored without asking it
    AskBeforeRecovery  \* TRUE: reprobe() as written; FALSE: the end of an outage is recorded
                       \* from the counts alone (the broken order P4 guards)

DemoteAfterFailures == 2   \* DEMOTE_AFTER_FAILURES
N == Cardinality(Upstreams)
Demoted(count) == count >= DemoteAfterFailures
Increment(count) == IF count + 1 > DemoteAfterFailures THEN DemoteAfterFailures ELSE count + 1

VARIABLES
    up,         \* whether each upstream answers right now (the outside world)
    silent,     \* whether every upstream has been down since the background task last woke
    failures,   \* Member::consecutive_failures
    qpc,        \* each query's place in resolve(): "idle", "order", "ask", "reply", "probe",
                \* "probeReply", "answered" or "allDown"
    healthy,    \* order(): the healthy upstreams found so far
    demoted,    \* order(): the demoted upstreams found so far
    route,      \* the order the query walks, fixed when order() returns
    next,       \* order(): the member being loaded; resolve_once: the position in `route`
    heard,      \* the answer on its way back to the query: TRUE when the upstream answered
    stayedUp,   \* upstreams that have answered every moment since the query started
    rpc,        \* spawn_reprobe's place: "sleep", "load", "probe", "store", "check",
                \* "confirm", "confirmProbe", "confirmReply" or "notify"
    member,     \* the member the probe loop is on
    rheard,     \* the liveness answer on its way back to the probe loop
    down,       \* what reprobe() returns, once it is known
    wasDown,    \* `was_down` in spawn_reprobe
    recorded    \* the last event written to the journal: "none", "down" or "up"

queryVars == <<qpc, healthy, demoted, route, next, heard, stayedUp>>
probeVars == <<rpc, member, rheard, down, wasDown, recorded>>
outside == <<up, silent>>
vars == <<outside, failures, queryVars, probeVars>>

Init ==
    /\ up \in [Upstreams -> BOOLEAN]
    /\ silent = FALSE
    /\ failures = [m \in Upstreams |-> 0]
    /\ qpc = [q \in Queries |-> "idle"]
    /\ healthy = [q \in Queries |-> <<>>]
    /\ demoted = [q \in Queries |-> <<>>]
    /\ route = [q \in Queries |-> <<>>]
    /\ next = [q \in Queries |-> 1]
    /\ heard = [q \in Queries |-> FALSE]
    /\ stayedUp = [q \in Queries |-> {}]
    /\ rpc = "sleep"
    /\ member = 1
    /\ rheard = FALSE
    /\ down = FALSE
    /\ wasDown = FALSE
    /\ recorded = "none"

-----------------------------------------------------------------------------
(* The outside world: an upstream goes down or comes back at any moment.                     *)

GoDown(m) ==
    /\ up[m]
    /\ up' = [up EXCEPT ![m] = FALSE]
    /\ stayedUp' = [q \in Queries |-> stayedUp[q] \ {m}]
    /\ UNCHANGED <<silent, failures, qpc, healthy, demoted, route, next, heard, probeVars>>

ComeBack(m) ==
    /\ ~up[m]
    /\ up' = [up EXCEPT ![m] = TRUE]
    /\ silent' = FALSE
    /\ UNCHANGED <<failures, queryVars, probeVars>>

-----------------------------------------------------------------------------
(* One query: Conductor::resolve, then resolve_once. *)

SetQuery(q, pc) == qpc' = [qpc EXCEPT ![q] = pc]

(* A device asks a name nothing has cached. *)
Start(q) ==
    /\ qpc[q] = "idle"
    /\ SetQuery(q, "order")
    /\ healthy' = [healthy EXCEPT ![q] = <<>>]
    /\ demoted' = [demoted EXCEPT ![q] = <<>>]
    /\ next' = [next EXCEPT ![q] = 1]
    /\ stayedUp' = [stayedUp EXCEPT ![q] = {m \in Upstreams: up[m]}]
    /\ UNCHANGED <<outside, failures, route, heard, probeVars>>

(* order(): one consecutive_failures.load per member, in configuration order. After the     *)
(* last one the route is fixed: healthy first, then demoted.                                 *)
OrderLoad(q) ==
    /\ qpc[q] = "order"
    /\ LET m == next[q]
           h == IF Demoted(failures[m]) THEN healthy[q] ELSE Append(healthy[q], m)
           d == IF Demoted(failures[m]) THEN Append(demoted[q], m) ELSE demoted[q]
           r == IF SkipDemoted THEN h ELSE h \o d
       IN IF m < N
            THEN /\ healthy' = [healthy EXCEPT ![q] = h]
                 /\ demoted' = [demoted EXCEPT ![q] = d]
                 /\ next' = [next EXCEPT ![q] = m + 1]
                 /\ UNCHANGED <<qpc, route>>
            ELSE /\ route' = [route EXCEPT ![q] = r]
                 /\ healthy' = [healthy EXCEPT ![q] = <<>>]
                 /\ demoted' = [demoted EXCEPT ![q] = <<>>]
                 /\ next' = [next EXCEPT ![q] = 1]
                 /\ SetQuery(q, IF r = <<>> THEN "allDown" ELSE "ask")
    /\ UNCHANGED <<outside, failures, heard, stayedUp, probeVars>>

At(q) == route[q][next[q]]

(* member.exchange.query(query): the upstream handles it. A working upstream may still fail  *)
(* this one name (its own servers are slow or broken); one that is down never answers.       *)
Ask(q) ==
    /\ qpc[q] = "ask"
    /\ heard' \in {[heard EXCEPT ![q] = FALSE]} \cup
                  (IF up[At(q)] THEN {[heard EXCEPT ![q] = TRUE]} ELSE {})
    /\ SetQuery(q, "reply")
    /\ UNCHANGED <<outside, failures, healthy, demoted, route, next, stayedUp, probeVars>>

(* The answer arrives: an answer stores 0 and is returned; otherwise ask whether the upstream *)
(* is alive.                                                                                  *)
Reply(q) ==
    /\ qpc[q] = "reply"
    /\ IF heard[q]
         THEN /\ failures' = [failures EXCEPT ![At(q)] = 0]
              /\ SetQuery(q, "answered")
         ELSE /\ SetQuery(q, "probe")
              /\ UNCHANGED failures
    /\ heard' = [heard EXCEPT ![q] = FALSE]
    /\ UNCHANGED <<outside, healthy, demoted, route, next, stayedUp, probeVars>>

(* member.alive(): the upstream handles Query::liveness, which it answers whenever it is up.  *)
Probe(q) ==
    /\ qpc[q] = "probe"
    /\ heard' = [heard EXCEPT ![q] = up[At(q)]]
    /\ SetQuery(q, "probeReply")
    /\ UNCHANGED <<outside, failures, healthy, demoted, route, next, stayedUp, probeVars>>

(* The liveness answer arrives: alive stores 0 and returns SERVFAIL as an answer; not alive  *)
(* does fetch_add(1) and moves to the next upstream, or returns AllDown after the last.       *)
ProbeReply(q) ==
    /\ qpc[q] = "probeReply"
    /\ IF heard[q]
         THEN /\ failures' = [failures EXCEPT ![At(q)] = 0]
              /\ SetQuery(q, "answered")
              /\ UNCHANGED next
         ELSE /\ failures' = [failures EXCEPT ![At(q)] = Increment(@)]
              /\ IF next[q] = Len(route[q])
                   THEN SetQuery(q, "allDown") /\ UNCHANGED next
                   ELSE SetQuery(q, "ask") /\ next' = [next EXCEPT ![q] = @ + 1]
    /\ heard' = [heard EXCEPT ![q] = FALSE]
    /\ UNCHANGED <<outside, healthy, demoted, route, stayedUp, probeVars>>

(* The outcome goes back to the gatekeeper and the query ends; what it held is dropped.     *)
Finish(q) ==
    /\ qpc[q] \in {"answered", "allDown"}
    /\ SetQuery(q, "idle")
    /\ route' = [route EXCEPT ![q] = <<>>]
    /\ next' = [next EXCEPT ![q] = 1]
    /\ heard' = [heard EXCEPT ![q] = FALSE]
    /\ stayedUp' = [stayedUp EXCEPT ![q] = {}]
    /\ UNCHANGED <<outside, failures, healthy, demoted, probeVars>>

QueryStep(q) == Start(q) \/ OrderLoad(q) \/ Ask(q) \/ Reply(q) \/ Probe(q) \/ ProbeReply(q)
                \/ Finish(q)

-----------------------------------------------------------------------------
(* The background task: spawn_reprobe's loop, reprobe (reprobe_demoted, all_demoted and       *)
(* any_answers) and on_change.                                                                *)

(* Past `member` in the probe loop: the next member, or all_demoted() once every one is done. *)
AfterMember ==
    IF member < N THEN /\ member' = member + 1 /\ rpc' = "load"
                  ELSE /\ member' = 1 /\ rpc' = "check"

(* tokio::time::sleep(REPROBE_INTERVAL) returns. *)
Wake ==
    /\ rpc = "sleep"
    /\ rpc' = IF Reprobe = "off" THEN "check" ELSE "load"
    /\ member' = 1
    /\ silent' = (\A m \in Upstreams: ~up[m])
    /\ UNCHANGED <<up, failures, queryVars, rheard, down, wasDown, recorded>>

(* reprobe_demoted: consecutive_failures.load; a healthy member is skipped. *)
Load ==
    /\ rpc = "load"
    /\ IF ~Demoted(failures[member])
         THEN AfterMember /\ UNCHANGED failures
         ELSE IF Reprobe = "resets"
           THEN /\ failures' = [failures EXCEPT ![member] = 0]
                /\ AfterMember
           ELSE /\ rpc' = "probe"
                /\ UNCHANGED <<failures, member>>
    /\ UNCHANGED <<outside, queryVars, rheard, down, wasDown, recorded>>

(* member.alive(): the upstream handles Query::liveness. *)
ProbeDemoted ==
    /\ rpc = "probe"
    /\ rheard' = up[member]
    /\ rpc' = "store"
    /\ UNCHANGED <<outside, failures, queryVars, member, down, wasDown, recorded>>

(* The liveness answer arrives: alive stores 0; still down leaves the count alone. *)
Restore ==
    /\ rpc = "store"
    /\ failures' = IF rheard THEN [failures EXCEPT ![member] = 0] ELSE failures
    /\ rheard' = FALSE
    /\ AfterMember
    /\ UNCHANGED <<outside, queryVars, down, wasDown, recorded>>

(* all_demoted(): one load per member, stopping at the first that is not demoted. That ends   *)
(* the round, unless an outage was recorded: then its end has to be confirmed first.           *)
Check ==
    /\ rpc = "check"
    /\ IF ~Demoted(failures[member])
         THEN /\ down' = FALSE /\ member' = 1
              /\ rpc' = IF AskBeforeRecovery /\ wasDown THEN "confirm" ELSE "notify"
         ELSE IF member = N
           THEN /\ down' = TRUE /\ rpc' = "notify" /\ member' = 1
           ELSE /\ member' = member + 1 /\ UNCHANGED <<rpc, down>>
    /\ UNCHANGED <<outside, failures, queryVars, rheard, wasDown, recorded>>

(* Past `member` in any_answers: the next member, or still down once none has answered.       *)
AfterSilentMember ==
    IF member < N THEN /\ member' = member + 1 /\ rpc' = "confirm" /\ UNCHANGED down
                  ELSE /\ member' = 1 /\ rpc' = "notify" /\ down' = TRUE

(* any_answers(): consecutive_failures.load; a demoted member is skipped. *)
Confirm ==
    /\ rpc = "confirm"
    /\ IF Demoted(failures[member])
         THEN AfterSilentMember
         ELSE rpc' = "confirmProbe" /\ UNCHANGED <<member, down>>
    /\ UNCHANGED <<outside, failures, queryVars, rheard, wasDown, recorded>>

(* member.alive(): the upstream handles Query::liveness. *)
ConfirmProbe ==
    /\ rpc = "confirmProbe"
    /\ rheard' = up[member]
    /\ rpc' = "confirmReply"
    /\ UNCHANGED <<outside, failures, queryVars, member, down, wasDown, recorded>>

(* The liveness answer arrives: the first one ends the outage and no other member is asked.   *)
ConfirmReply ==
    /\ rpc = "confirmReply"
    /\ IF rheard
         THEN /\ down' = FALSE /\ rpc' = "notify" /\ member' = 1
         ELSE AfterSilentMember
    /\ rheard' = FALSE
    /\ UNCHANGED <<outside, failures, queryVars, wasDown, recorded>>

(* `if down != was_down { was_down = down; on_change(down) }`, then back to sleep. on_change *)
(* writes UpstreamsDown or UpstreamsRecovered to the journal.                                 *)
Notify ==
    /\ rpc = "notify"
    /\ IF down /= wasDown
         THEN /\ wasDown' = down
              /\ recorded' = IF down THEN "down" ELSE "up"
         ELSE UNCHANGED <<wasDown, recorded>>
    /\ rpc' = "sleep"
    /\ down' = FALSE
    /\ silent' = FALSE
    /\ UNCHANGED <<up, failures, queryVars, member, rheard>>

ProbeStep == Wake \/ Load \/ ProbeDemoted \/ Restore \/ Check
             \/ Confirm \/ ConfirmProbe \/ ConfirmReply \/ Notify

-----------------------------------------------------------------------------

Next ==
    \/ \E m \in Upstreams: GoDown(m) \/ ComeBack(m)
    \/ \E q \in Queries: QueryStep(q)
    \/ ProbeStep

(* Devices keep asking and the background task keeps running; the upstreams owe nothing. *)
Spec == Init /\ [][Next]_vars /\ (\A q \in Queries: WF_vars(QueryStep(q))) /\ WF_vars(ProbeStep)

-----------------------------------------------------------------------------
(* The promises. *)

TypeOK ==
    /\ failures \in [Upstreams -> 0..DemoteAfterFailures]
    /\ recorded \in {"none", "down", "up"}
    /\ silent \in BOOLEAN

(* 1. While one upstream keeps working, a query is answered: however the shared counts move, *)
(*    AllDown only comes back when every upstream went down while the query ran.             *)
AnsweredWhileOneStaysUp == \A q \in Queries: qpc[q] = "allDown" => stayedUp[q] = {}

(* 2. A repaired upstream that stays up stops being demoted for good, so it is back in front *)
(*    instead of waiting until everything ahead of it fails.                                  *)
RepairedUpstreamComesBack ==
    \A m \in Upstreams: <>[]up[m] => <>[](~Demoted(failures[m]))

(* 3. The journal records the window when only the cache is holding: an outage of every     *)
(*    upstream that lasts is recorded as UpstreamsDown, and an upstream back for good is      *)
(*    recorded as UpstreamsRecovered.                                                         *)
OutageIsRecorded == <>[](\A m \in Upstreams: ~up[m]) => <>[](recorded = "down")
RecoveryIsRecorded == \A m \in Upstreams: <>[]up[m] => <>[](recorded /= "down")

(* 4. One outage is recorded once: its end is not recorded in a round of the background task  *)
(*    during which every upstream was down from beginning to end.                             *)
NoRecoveryDuringAnOutage ==
    [][~(recorded = "down" /\ recorded' = "up" /\ silent)]_vars
=============================================================================
