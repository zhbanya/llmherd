# slot-leases Specification

## Purpose

When a turn may run on a lease-scheduled engine: a slot is leased to a session for a whole run, survives tool waits, and is taken back only when the gain beats the re-prefill cost. Five priority classes interact through lease finding, throttling, and eviction; every queued request can say why it waits.

Class names in this capability name the policy decision fields, never a bare label: "class ≤ requester" means the victim's `level` ≤ the requester's `level`; "never `top`" means no victim at or above the requester's level or holding the matching capability.

## Where it lives

`src/scheduler/` (engine and lease state, ranking, finding, policy application, prediction, prefill gate) driven from the dispatch loop in `src/dispatcher.rs`; turn-boundary events arrive from the response stream handling there. Fair-mode backends stay under `queue-scheduling`; the `queue-scheduling` mechanisms never gate a lease-mode engine (see "Lease mode replaces fair eligibility").

## Requirements

### Requirement: Slot lease state machine

Every slot of a lease engine SHALL hold one lease in one of four states: `FREE` (resident KV may be warm), `ACTIVE` (holder generating), `HELD` (tool wait, carrying `expected_return_at` and a hard deadline), or `PARKED` (run ended or deadline passed; protected for `park_grace_s[class]`). A turn ends in a tool wait when its response carries a non-empty `tool_calls` list; `finish_reason` is the fallback. Normal transitions keep the KV warm; steal, preemption, eviction and disconnect end the lease.

#### Scenario: Tool wait keeps the lease

- **WHEN** a turn of a leased session completes with tool calls
- **THEN** the lease becomes `HELD` with `expected_return_at` and `hard_deadline = started_at + timeout + network_grace_s`, the single turn timeout from the tool-wait prediction, and the slot counts as busy for other admissions

#### Scenario: Hard deadline parks the lease

- **WHEN** a `HELD` lease passes its hard deadline
- **THEN** the lease becomes `PARKED`: the holder's next turn takes it back under the parked-holder rule, and once its grace passes a queued request may take the slot

#### Scenario: Disconnect frees the lease

- **WHEN** the harness of a leased session disconnects
- **THEN** the lease becomes `FREE`; `resident_session` stays set until another session leases the slot or the warm estimate marks it cold

#### Scenario: Tool calls decide over the finish reason

- **WHEN** a response carries `finish_reason: "stop"` with a non-empty `tool_calls` list
- **THEN** the turn ends in a tool wait and the lease `HELD`s

#### Scenario: The finish reason is the fallback

- **WHEN** a response's tool-call list cannot be read at all and its `finish_reason` is `"tool_calls"`
- **THEN** the lease `HELD`s on the finish reason alone — the fallback only, never over a readable non-empty list

### Requirement: Parked holder takes back its own lease

A session whose lease is `PARKED` and not yet taken SHALL be treated as a lease holder: its next turn re-leases that slot without queueing, subject only to top throttling, the prefill gate, and — when the turn is a run start of a yielding class (`low`, `background`) — its admission rules. After the park grace passes, the slot may be taken by another request under the finding order.

#### Scenario: Return inside grace skips the queue

- **WHEN** a normal session sends its new run while its lease is PARKED within grace and another request is queued for that slot
- **THEN** the holder's turn takes its own slot and the queued request stays waiting

#### Scenario: Parked low run still passes admission

- **WHEN** a parked `low` session sends a new run start while its engine fails low's admission
- **THEN** the run waits at its throttle boundary even though its parked lease is untouched

### Requirement: Session states

Each session SHALL be tracked in one of four states: `ACTIVE` (a turn is in flight on the engine), `TOOL_WAIT` (the last response had tool calls; the next turn returns with results), `IDLE` (the last turn had none; the run ended), `QUEUED` (a request arrived and waits at the proxy). Run-start detection SHALL use `IDLE`. When the last `messages` element of the request body disagrees with the session state, the body SHALL be authoritative and the mismatch logged.

#### Scenario: Idle means the next prompt starts a run

- **WHEN** a session in `IDLE` sends a request
- **THEN** it is a run start, whatever lease state its slot holds

#### Scenario: The body's last message decides the cross-check

- **WHEN** a proxy-restarted scheduler asks a request whose earlier turns include a tool result older than the last message, or a tool result longer than 4 KB
- **THEN** run-start detection reads the role of the last element of `messages`, not any earlier tool role

### Requirement: Event-driven scheduling pass

After every engine event (request, response, streaming progress, disconnect) the scheduler SHALL run one pass, and a timer SHALL fire at the nearest deadline or grace expiry. Each pass updates load signals, expires leases, applies top handling, marks evictions, dispatches lease holders, ranks and dispatches the queue, then runs the give-up paths. Pass decisions SHALL use measured rates, real KV and warmth inputs, and each run's stored policy decision — never seed or zero placeholders.

#### Scenario: Expiry without traffic

- **WHEN** a `HELD` lease's deadline passes while no request arrives
- **THEN** the park timer fires, the lease becomes `PARKED`, and a queued request may take the slot

#### Scenario: An expired grace fires once

- **WHEN** a `PARKED` lease passes its grace and no request takes the slot
- **THEN** the lease stays `PARKED` for its holder and the past expiry schedules no further pass

#### Scenario: Every pass judges a request by its own numbers

- **WHEN** a run start was refused and a later pass is caused by the timer, another request, a turn end or a disconnect
- **THEN** it is judged by its own context, `max_tokens`, expected growth and `X-No-Kv-Guard`, never by another request's and never by zeros

#### Scenario: Completion feeds the rates

- **WHEN** a completion reports prompt tokens, prompt seconds and generated tokens
- **THEN** the engine's measured prefill and decode rates move from those numbers, and the steal test and the prefill gate price stalls at the measured rate

### Requirement: Queue ranking

Queued requests without a lease SHALL be ranked by, in order: higher policy `level` first; a mid-run continuation before a run start within a class; warm before cold; lower weighted tenant usage (`tenant_usage / fairness_weight` within the request's `fairness_group`) first; then arrival time. A run start is a request from a new session or one whose previous response had no tool calls — including when the session still holds a `PARKED` lease.

#### Scenario: Mid-run ranks above new run

- **WHEN** a mid-run turn and a new-run turn of the same class wait for one slot
- **THEN** the mid-run turn takes the slot

#### Scenario: Warm beats fairness

- **WHEN** a cold request of a tenant with less usage and a warm request of a busier tenant of the same class contend for one slot
- **THEN** the warm request dispatches first

#### Scenario: New prompt after run end is a run start

- **WHEN** a session whose last response had no tool calls sends a new prompt while holding a PARKED lease
- **THEN** the request is a run start: it faces admission and yields to mid-run turns of its class; a request whose body answers a tool call (last message a tool result) is instead mid-run

### Requirement: Slot finding order

A queued request needing a slot SHALL take the first acceptable candidate: a `FREE` slot (preferring one whose resident KV is the requester's, else the oldest resident KV); a `PARKED` lease past its grace or within grace of a lower class (lowest class, then oldest park); a `HELD` lease that passes the steal test; otherwise it stays queued and a lower-ranked request MAY still take a slot this one may not.

#### Scenario: Warm resident wins the free slot

- **WHEN** two `FREE` slots exist and one still holds the requester's KV
- **THEN** the requester leases that slot instead of a cold one

#### Scenario: A cheaper request fits while a pricier one waits

- **WHEN** the top-ranked request may not steal any `HELD` lease but a lower-ranked one may
- **THEN** the lower-ranked request is granted the slot

### Requirement: Steal test bounds lease taking

A request SHALL take a `HELD` lease of session v (never `top`, class ≤ requester) only when `T_rem(v) ≥ k · T_stall(ctx_v) + T_min_steal`, with k = `k_same` (5) within a class — including `low` taking a `low` hold, k = 0 only for a strictly higher class taking a `low` or `background` hold, and k = `k_high` (2) for `high` against `normal`. `background` SHALL never take a `HELD` lease. `T_stall(P) = P / measured prefill rate`.

#### Scenario: Short wait is not stealable

- **WHEN** a `normal` session in a tool wait is expected back in 60 s with a 60k context and another `normal` waits
- **THEN** the waiting request keeps its place because 60 s < 5 × 60 + 30 s

#### Scenario: Background never steals

- **WHEN** a background request waits and a background peer's HELD lease looks long enough
- **THEN** the lease is not stolen and the request stays queued

#### Scenario: Same class pays the same factor

- **WHEN** a `low` request waits and another `low` session holds a lease
- **THEN** the steal test runs at k = `k_same`, not k = 0, so a short wait is not stolen

#### Scenario: Levels decide, not classes

- **WHEN** a boosted `low` run holds a lease through a tool wait
- **THEN** it is protected at the level it runs at: a `normal` request pays `k_same` and a `low` request may not take it

### Requirement: Borrowed leases return the slot

A stolen lease SHALL be marked `borrowed_from = v`. When v returns: if any engine slot is `FREE` or reclaimable by v's class, v SHALL take it and the borrower keeps its slot; otherwise v SHALL rank first among queued requests of its class and reclaim the borrowed slot at the borrower's next turn boundary, the borrower going cold and re-queued mid-run. The lender enters the queue only when its own request arrives: a steal SHALL queue nothing on its behalf. The slot goes back only to a lender that is waiting; a borrower in a tool wait or at its run end is at a turn boundary, so it gives the slot up at once, without a park grace. Returning a borrowed slot spends no eviction budget. The lender's penalty SHALL be capped at one re-prefill plus at most the remainder of one borrower turn.

#### Scenario: Lender reclaims at the turn boundary

- **WHEN** v returns with no free slot and the borrower's turn is generating
- **THEN** v is first in its class queue and takes the slot when that turn ends; the borrower's next request queues mid-run and cold

#### Scenario: A stolen session that is still in its tool wait

- **WHEN** a session's `HELD` lease is stolen and its tool has not answered yet
- **THEN** no queue entry exists for it and no slot is granted on its behalf

### Requirement: Anti-thrash guards

A session re-admitted after an eviction SHALL be immune from steal for `evict_immunity_s` (600 s), counted from the grant that restored it; the immunity does not exempt it from `low`/`background` eviction. Each engine SHALL keep an eviction budget of `max_evictions_per_10min` (3) counted over scheduler evictions and steals alike, not applied to `top`; while exhausted, contending requests wait instead of evicting.

#### Scenario: Budget blocks a fourth eviction

- **WHEN** an engine already evicted 3 non-top sessions within 10 minutes and one more slot contention appears
- **THEN** the contending request stays queued with stall reason `eviction_budget`

#### Scenario: Immunity covers steal only

- **WHEN** a recently re-admitted `background` session is a cheap eviction victim for a normal contender
- **THEN** it is evicted normally; only steal requests decline it with `victim_immune`

### Requirement: Top takes any slot

A `top` session without a lease SHALL take the first available: a `FREE` slot; any lower-class `PARKED` (grace ignored); a lower-class `HELD` (background, low, normal, high; holder evicted at once); a lower-class `ACTIVE` (preempted at the end of its turn, top waits). Within a tier the smallest `ctx_tokens` goes first. `top` SHALL never preempt an equal or higher level, its `HELD` lease SHALL never be stolen, and after run end its slot stays reserved for `top_park_s`.

#### Scenario: Top preempts at the turn boundary

- **WHEN** all slots are `ACTIVE` with lower-class turns and a top request arrives
- **THEN** the chosen holder finishes its current turn and the top request leases the slot; no generation is cut mid-turn

#### Scenario: Top park holds the slot

- **WHEN** a top session's run ends
- **THEN** its lease stays reserved for `top_park_s` (900 s) against every lower-class request

#### Scenario: All slots at top level

- **WHEN** every slot is leased at `top` level or above
- **THEN** the new top request queues, ranked by tenant fairness within the level

### Requirement: Top throttles lower levels at the turn boundary

While any `top` turn is `ACTIVE` on the engine, every lower-level session's next turn SHALL wait at the proxy and no lower-level prefill SHALL start; `top_throttle` applies as `exclusive` (default) or `cap:n`. Turns already running finish; leases and caches stay. During a `top` tool wait lower work may run when `T_rem(top) ≥ top_release_min_s`, and a lower prefill only when `T_stall(P) ≤ T_rem(top) − top_prefill_margin_s`. Several top sessions share the engine normally.

#### Scenario: Engine goes quiet for top

- **WHEN** a top turn is generating and lower sessions' turns finish
- **THEN** their following turns wait at the proxy until the top turn ends or its tool wait releases the engine

### Requirement: Low and background admission

`low` and `background` runs SHALL start or resume only while their admission holds, checked at every run start and at the first request of a run that lost its lease to an eviction or preemption: `low` — B ≤ H, L_short < S/2, L_long(τ) < S/2; `background` — no `normal`-or-higher turn ACTIVE, B ≤ H and both averages < S/4; `H = floor(S/2)`. Cold adds the class stall bound (`background_prefill_max_stall_s`; for `low`, `low_prefill_max_stall_s` unless no `normal`-or-higher turn is ACTIVE). Throttled means no new run and no resumption; turns of a run that kept its lease continue.

#### Scenario: An evicted run resumes through admission

- **WHEN** an evicted `low` session's tool answers while its engine fails low's admission
- **THEN** the request waits with the admission's stall reason, and once granted the rest of the run continues without further admission

#### Scenario: Low reports the load

- **WHEN** a `low` run is over its load limit, whoever causes the load
- **THEN** it reports `load_high`; `higher_active` is the reason of `background` blocked by a `normal`-or-higher turn

#### Scenario: Load signals

- **WHEN** an admission check runs
- **THEN** B counts ACTIVE and HELD leases; L_short is a 60 s EWMA of B; L_long is a bank of 5–60 min EWMAs; τ is the smallest bank value ≥ clamp(2 × typical run duration, class range) — typical duration an EWMA of the session's past runs, `default_run_s` when unknown (low 5–30 min, background 10–60 min); a `low` contender counts in B and L and so can throttle background at the run boundary

#### Scenario: H is half the slots

- **WHEN** a 4-slot engine admits `low` runs
- **THEN** H = 2, and background compute-contention eviction looks for B_act > 2

#### Scenario: τ follows the typical run

- **WHEN** a low session's typical run duration is 4 minutes
- **THEN** τ = 10 min (the smallest bank value ≥ 8 min)

#### Scenario: Busy engine shuts background out

- **WHEN** a `normal` turn is generating and a background run tries to start
- **THEN** the run stays at its throttle boundary with stall reason `higher_active`

#### Scenario: Burst of short sessions does not lock the gate

- **WHEN** ten 5 s runs pass through an idle engine in an hour
- **THEN** L_long barely moves and background admissions remain allowed

#### Scenario: One-slot engine

- **WHEN** an engine has a single slot (H = 0)
- **THEN** `low` runs only when the engine is empty and was busy less than half the time, and `background` only below a quarter

### Requirement: KV headroom margin

A `low` or `background` run SHALL be admitted only when its new reservation (cold: context plus max_tokens; warm: expected growth) fits the engine's KV headroom minus the class margin `max(floor, (1 + slack) × Σ expected growth of warm normal-or-higher sessions)`, or every conversation the LRU model would forget is permitted. Headroom is measured from `/cache` as positions − used; the `kv_cache_usage` gauge is not an admission bound. Expected growth is an EWMA of the session's per-turn prompt increase (after the first turn, that turn's completion tokens; a prompt that shrank is not a sample). `X-No-Kv-Guard` waives this rule for the request that carries it and nothing else. Fallback mode skips the KV rule.

#### Scenario: One request's waiver is its own

- **WHEN** an authenticated request with `X-No-Kv-Guard` and another `low` run start wait on the same engine
- **THEN** only the first skips the KV rule; neither skips the load rule or the cold-prefill cap

#### Scenario: Margin protects warm normal growth

- **WHEN** a background run's reservation would eat the headroom reserved for warm higher sessions' expected growth
- **THEN** the run waits with stall reason `kv_headroom` unless only background conversations would be forgotten

#### Scenario: Low may forget background

- **WHEN** a low run fits only if a warm background conversation is forgotten
- **THEN** the run is admitted; if the model would forget a warm normal conversation instead, it waits

#### Scenario: Warm reservations do not lock the gate

- **WHEN** warm conversations hold most of the KV so `kv_cache_usage` reads high, and `/cache` still shows free positions
- **THEN** `low` and `background` admissions are judged on those free positions, not on the gauge

### Requirement: Eviction conditions, victim and resume

`low` SHALL be evicted on slot contention with a normal-or-higher request; `background` also on compute contention (a normal-or-higher turn ACTIVE and B_act > H). A victim in a tool wait is at a turn boundary and SHALL be evicted at once; an `ACTIVE` one at the end of its turn, where the conditions are rechecked and, if cleared, nothing happens. A `PARKED` lease the contender may take serves it as a `FREE` slot does: no eviction and no budget spent. One victim per contending request, lowest class first, at most as many as evictable. A `low` contender never triggers `background`'s eviction. Eviction keeps the cache: a session resumes warm while the warm estimate holds, else cold.

#### Scenario: Exactly one victim per contender

- **WHEN** a third normal request arrives to an engine holding two normal and two low sessions on 4 slots
- **THEN** exactly one low session is evicted at its turn boundary and the other keeps its lease

#### Scenario: A victim in a tool wait goes at once

- **WHEN** the chosen victim is `HELD`
- **THEN** its slot is `FREE` in the same pass and the contender may lease it without waiting for the victim's next turn

#### Scenario: What slot contention means

- **WHEN** eviction conditions are checked
- **THEN** slot contention is a queued request finding no `FREE` slot and no `PARKED` lease it may take while some slot is leased to a session of lower level

#### Scenario: Victims include background under traffic

- **WHEN** a fourth normal request contends with three normal and one background lease on 4 slots
- **THEN** the background session is the first victim at its turn boundary

#### Scenario: Compute contention evicts background

- **WHEN** normal-or-higher turns are ACTIVE and B_act exceeds H while a background lease holds a slot
- **THEN** the background session is marked for eviction at its turn boundary

#### Scenario: A queued lease holder is not a contender

- **WHEN** a normal request waits behind top throttling while still holding its lease
- **THEN** it triggers no eviction

#### Scenario: Fewer victims than contenders still evicts what it can

- **WHEN** three normal contenders need victims and only one evictable low session holds a lease
- **THEN** that one session is evicted and the eviction is not cancelled for want of three victims

#### Scenario: Victim order

- **WHEN** a contender must evict and candidates span classes and states
- **THEN** the victim is the lowest class, preferring one in a tool wait, then the smallest context, then the latest run start

#### Scenario: Cleared conditions cancel eviction

- **WHEN** a session marked for eviction reaches its turn boundary after the contention ended
- **THEN** the eviction is dropped and the session keeps its lease

### Requirement: Tool-wait prediction

At a response with tool calls the proxy SHALL predict the wait: timeout = the `X-Tool-Timeout` of the request that produced this response, else `default_tool_timeout_s` (600 s); base = a per-(session, tool) median with ≥3 samples, else the per-tool global median, else `default_short_s`; `T_pred = min(timeout, base)`; T_rem grows with elapsed time (Lindy, `lindy_factor`) capped at the deadline. A wait ends when the answering request arrives at the proxy, not when it is served. Completed waits are recorded per session and per tool; disconnects, waits interrupted by a new prompt and deadline passes are not.

#### Scenario: Long-tool-prone session raises the base

- **WHEN** a session has any past wait over `long_threshold_s` (120 s) and the timeout reaches it
- **THEN** base rises to `ratio × timeout` when that is above it (the rule never lowers a base), ratio the session's median observed-over-timeout share of its long waits (0.5 default)

#### Scenario: Unknown tool gets the short default

- **WHEN** a session runs a tool with no history and no timeout header
- **THEN** the prediction is 5 s and the hard deadline comes from `default_tool_timeout_s`, so a dead harness cannot pin a slot forever

#### Scenario: Long wait grows its estimate

- **WHEN** a predicted 5 s wait has been running 40 s within a 300 s timeout
- **THEN** T_rem is 40 s (Lindy growth over the elapsed time, under the deadline cap) so the lease can be judged for stealing

### Requirement: Prefill gate

Dispatches whose uncached prompt exceeds `prefill_small_tokens` SHALL pass a per-engine gate: one prefill at a time, ordered by rank; blocked while a `top` turn is ACTIVE (during a top tool wait only within its margin rule); for unboosted `low`/`background` only when no normal-or-higher turn is ACTIVE or the stall is under `low_prefill_max_stall_s`. A `top` prefill, or one whose decision grants `bypass_prefill_gate`, SHALL never wait at the gate. The gate frees at the first generated output of any kind (text, thinking, tool call), at the turn's end, on an upstream error and on a disconnect. A gated request keeps its slot assignment, so no other request below `top` is given that slot; after `prefill_gate_max_wait_s` it passes anyway, except under the top rule.

#### Scenario: Big prefill serialized

- **WHEN** two cold sessions with 100k prompts are admitted together
- **THEN** their prefills run one at a time on that engine, ordered by rank

#### Scenario: A non-streaming answer frees the gate

- **WHEN** the prefilling turn answers without streaming, or streams only a tool call, or its client disconnects
- **THEN** the next large prefill starts in the following pass, not after `prefill_gate_max_wait_s`

#### Scenario: Top does not queue behind a prefill

- **WHEN** a `top` request's large prefill arrives while another prefill runs
- **THEN** it is dispatched at once

### Requirement: Low boost when starved

A `low` session SHALL be boosted to `normal` for exactly one run when its last run started more than `low_boost_after_s` (4 h) ago and a run-start request is queued; the clock measures since the last run start, never since queue arrival. The boost is decided at run start, stored on the run, dropped at run end, and resets the clock. A boosted run is still preempted by `top` and ignores `X-Max-Queue-Seconds`. `background` is never boosted. While the run lasts the session is treated as `normal` in ranking, steals, evictions and the load signals. The boost clock survives idle pruning, and a run start that is refused or leaves the queue without a slot does not restart it (for a session that never ran, the first attempt starts it). Tenant usage charges the group of the unboosted decision.

#### Scenario: Starved low gets one normal run

- **WHEN** a low session whose last run began 5 h ago queues a new run
- **THEN** that run ranks and is protected as `normal`, and the next boost needs another full period

#### Scenario: Queue time alone never boosts

- **WHEN** a `low` run start waits two hours in the queue behind normal traffic and the session ran an hour ago
- **THEN** it stays `low` and keeps its `X-Max-Queue-Seconds` behavior

### Requirement: Stall reasons on queued requests

Every queued request SHALL carry exactly one stall reason — the first check that kept it from dispatch in the latest pass, under the fixed check order of the scenario below — with the numbers behind it. A previously evicted request additionally carries `evicted_at`. The dashboard API SHALL expose code, label and numbers per waiting request.

#### Scenario: One reason with numbers

- **WHEN** a low request waits because the busy-slot average exceeds its limit
- **THEN** it reports `load_high` with B, L_short, L_long(τ) and the limit, and no second reason

#### Scenario: The fixed check order

- **WHEN** a pass declines to dispatch a queued request
- **THEN** the reason is the first failing check in: `engine_unavailable`; `top_throttle`; admission (`load_high`, `higher_active`, `cold_prefill_too_long`, `kv_headroom`); finding (`no_slot`, `slot_held_for_return`, `slot_parked`, `eviction_budget`, `victim_immune`, `waiting_turn_end`); prefill gate (`prefill_gate_top`, `prefill_gate`); `queued_behind`

#### Scenario: Fixed order decides between checks

- **WHEN** a request is blocked by both a running top turn and a failing admission
- **THEN** it reports `top_throttle`, the earlier check, and not the admission reason

### Requirement: Turn-boundary discipline

No scheduler action SHALL interrupt a turn mid-generation: eviction, preemption, steal reclaims and throttling take effect at turn boundaries. A turn of a lease holder SHALL be forwarded immediately, subject only to top throttling, the prefill gate, and — when the turn is a run start of a `low` or `background` session — its admission rules.

#### Scenario: Running turn finishes first

- **WHEN** a lower session is marked for eviction while its turn is generating
- **THEN** the generation completes and only then is the lease released

### Requirement: Lease mode replaces fair eligibility

A lease-mode backend SHALL be gated by the lease scheduler alone. Fair-mode eligibility mechanisms — per-backend capacity against detected slots, warm-session slot holds, the fair low-priority gate, cache-aware hold-back and large-first-prompt ordering — SHALL not decide a lease engine's eligibility, and a request waiting for a lease SHALL not occupy fair capacity on any backend. A hard engine pin (design D6) SHALL route the turn to its engine regardless of that engine's fair capacity.

#### Scenario: A HELD holder's return is not head-of-line blocked

- **WHEN** every slot of a lease engine is HELD and other sessions' turns queue behind those holds
- **THEN** a holder's tool-result turn reaches its lease as soon as it arrives, without waiting for the lease to park or be stolen

#### Scenario: Leased queueing costs no fair capacity

- **WHEN** ten turns wait for leases on one lease engine while a fair backend idles
- **THEN** the fair backend's capacity and queue are untouched, and no fair mechanism reports the waiting turns as busy work

#### Scenario: Pinned session returns cold-blocked or not at all

- **WHEN** a session's pinned engine is full and another engine is idle
- **THEN** the turn waits at the proxy for its pinned engine and never routes to the other engine

### Requirement: Top waiting bound

While a `top` request waits without a slot, the engine SHALL hold lower-class turns for `throttle_top_for_ms`, renewed each pass while the top request still waits. A `top` run start that has waited `top_run_bound_s` without a slot SHALL be answered `429`; a retry starts with a fresh clock, and a run that got its slot is never bounded. These two values bound top's own wait; they do not change how `top` takes an ACTIVE slot.

#### Scenario: Lower turns resume when the top wait ends

- **WHEN** a top request's throttle hold is renewed while it waits, then top is dispatched
- **THEN** lower-class turns resume on the next pass

#### Scenario: A top run that waits too long is refused

- **WHEN** a top request waits `top_run_bound_s` without a slot
- **THEN** it is answered `429` and leaves the queue

### Requirement: Bounded yielding queue

At most `queue_max` yielding (`low`/`background`) run starts SHALL wait in a lease engine's queue while admission denies them; a further yielding run start SHALL be answered `429` under the give-up rules instead of queueing without bound.

#### Scenario: Queue overflow answers immediately

- **WHEN** `queue_max` yielding run starts already wait on an overloaded engine and one more arrives
- **THEN** the new request is answered `429` with `Retry-After` and never joins the queue

### Requirement: Stale run bound covers silence only

A granted ACTIVE lease whose turn has received no bytes from upstream for `stale_run_timeout_s` SHALL be parked as a stale run. Once upstream bytes of the response have begun arriving, the bound SHALL stand down — a non-streaming generation longer than the bound keeps its slot.

#### Scenario: Long non-streaming generation keeps its slot

- **WHEN** a granted turn's upstream connection is open and has produced bytes but not yet completed a turn longer than `stale_run_timeout_s`
- **THEN** the lease stays ACTIVE and no other request receives its slot mid-turn

#### Scenario: Silent upstream parks the run

- **WHEN** a granted turn's upstream sends nothing for `stale_run_timeout_s`
- **THEN** the lease parks and the queued work can take the slot
