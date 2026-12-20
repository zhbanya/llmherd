# queue-scheduling Specification

## Purpose

Who runs next: caller identity and per-client queues, fair-share dispatch, priority levels, memory and concurrency bounds, cache-aware ordering, and recognition of context-compaction calls. Lease-mode engines get their order from `slot-leases`; the mechanisms here keep fair-mode backends exactly as before, scoped explicitly.

## Where it lives

`src/dispatcher.rs` (tenant identity into the grant seam), `src/scheduler/registry.rs` and `src/scheduler/pass.rs` (the lease-seconds ledger and the pool-level structure it ranks in).

## Requirements

### Requirement: Fair-share dispatch

A tenant's turn SHALL be decided by a recent-load score that every dispatch adds to and that halves every 5 minutes; requests SHALL be charged at dispatch regardless of outcome, so a tenant whose requests always fail cannot keep jumping the queue.

#### Scenario: Idle user returns on fair terms

- **WHEN** a previously heavy user has been idle long enough for its score to decay
- **THEN** it re-enters the rotation without paying for its past traffic

### Requirement: Bounded queue memory

Request bodies SHALL be capped per request by `settings.max_body_bytes` (default 64 MiB, `413` beyond it; `/api/blobs/{digest}` keeps its own 1 GiB allowance) and across all queues by `settings.max_queued_bytes` (default 512 MiB, `503` beyond it). A request SHALL always be admitted when the queues are empty, so an oversized body cannot lock the proxy out of progress.

#### Scenario: Oversized body refused at admission

- **WHEN** a request body exceeds `max_body_bytes`
- **THEN** the proxy answers `413` and nothing enters a queue

### Requirement: Session priority levels

`X-Session-Priority` SHALL accept `low`, `normal`, `high`, `top` and `background`. On fair-mode backends behavior is unchanged: `high` first inside its own client, `top` first on the whole board, `low` last and deferred; `background` behaves as `low` and sits below it. Claims SHALL count only for authenticated requests, SHALL be clamped by `settings.client_priority`, and an operator priority pin SHALL beat the claim both ways. On lease-mode backends the level drives `slot-leases` ordering.

#### Scenario: high stays inside its own queue

- **WHEN** a session claims `high`
- **THEN** it jumps its own client's queue but no other client moves

#### Scenario: Keyless claim ignored

- **WHEN** a keyless (`ip-` identity) request sends `X-Session-Priority`
- **THEN** the claim has no effect on the order others wait in

#### Scenario: low lines up behind normal inside its client

- **WHEN** one client queues a `low` task ahead of a normal task
- **THEN** the normal task dispatches first

#### Scenario: background is accepted

- **WHEN** a request sends `X-Session-Priority: background`
- **THEN** it is scheduled as the lowest class, not treated as low or rejected

#### Scenario: background defers to low on fair mode

- **WHEN** one client queues a `background` task ahead of a `low` task on a fair-mode backend
- **THEN** the `low` task dispatches first

#### Scenario: Existing levels map unchanged

- **WHEN** a client sends `low`, `normal`, `high` or `top`, or an operator priority pin holds one of the four existing values
- **THEN** it maps to the class of the same name (policy level 100/200/300/400) with unchanged claim and pin rules; `background` is new and follows `low`'s claim rule (never clamped down, claims count only for authenticated requests)

### Requirement: Fail-fast for unsatisfiable requests

If no online backend can ever serve a queued request (wrong API family everywhere, or the model absent from all), the proxy SHALL answer `503` after `settings.stuck_timeout` seconds instead of queueing forever. Requests merely waiting for a busy or loading backend SHALL be unaffected.

#### Scenario: Impossible model dies quickly

- **WHEN** a request names a model no online backend serves and `stuck_timeout` elapses
- **THEN** the proxy answers `503` and frees the queue slot

### Requirement: Per-backend and per-model concurrency caps

On fair-mode backends, in-flight requests per backend SHALL be bounded by `settings.max_concurrent_per_backend` (default 1) and, per model, by `models[].max_concurrent_requests`; the per-model budget SHALL be keyed on the model's base name so publisher- or quant-suffixed spellings draw on the same budget. On lease-mode backends the engine's slot count alone bounds concurrency — one turn per slot, held through tool waits; per-model caps do not apply, model entries still route.

#### Scenario: Spelling cannot double the budget

- **WHEN** the same model is requested as `x`, `org/x` and `org/x@q8_0`
- **THEN** all three share the configured per-model limit

### Requirement: Cache-aware hold-back

On fair-mode backends that report KV-cache telemetry, a conversation whose last prefill hit below 50% and whose estimated next-turn increment does not fit the free KV SHALL queue behind the conversations that backend served most recently; a held request SHALL yield at most 16 times. Anything unmeasured SHALL fall back to the plain fair order, leaving an uninstrumented fleet scheduled as before. Lease-mode backends use `slot-leases` instead.

#### Scenario: Cold conversation gives way

- **WHEN** a cold conversation's next prefill would evict a hot resident context
- **THEN** it lines up behind the recently served conversations instead of forcing a re-prefill swap

### Requirement: Warm-session reservation

On fair-mode backends, a session that just finished a turn SHALL keep queue priority for its follow-up over an adaptive window (1.5x its worst recent pause, clamped 2–30 s), for at most 64 reserved dispatches in a row. When the finished prompt was at least 8k tokens, the finish reason was not a plain `stop`, and the session is not `low`, the proxy SHALL also keep the slot free for 1.5x the p80 of the session's last 20 pauses, clamped 1–10 s, until the follow-up dispatches or the window runs out.

#### Scenario: Agent keeps its backend

- **WHEN** a session sends its next request within its turnaround window
- **THEN** its follow-up is dispatched ahead of other waiting users' work on that backend

#### Scenario: Freed slot waits for the follow-up

- **WHEN** a session's turn ends while another session's request is queued and the client is still running its tools
- **THEN** the freed slot is not given to the other request until the follow-up arrives or the hold runs out

#### Scenario: Slow tool call does not idle a slot

- **WHEN** the follow-up comes later than the hold window (a build, a test run, a human)
- **THEN** the slot went to the queue when the hold expired, and the follow-up keeps only its queue priority

#### Scenario: Lease mode replaces the reservation

- **WHEN** a backend runs lease mode
- **THEN** the HELD/PARKED slot lease replaces these queue reservations

### Requirement: Large first prompts give way to warm turns

On fair-mode backends, a request of at least 32k estimated prompt tokens (body bytes / 4) from a conversation with no cache record SHALL be ordered after cache-hot turns — between clients and inside one client's queue — for at most 16 dispatches, the same yield budget as the cold hold-back. A `top` request never waits. On lease-mode backends the prefill gate plays this role.

#### Scenario: New session does not evict the working set

- **WHEN** a new session's 150k-token first prompt and a running agent's follow-up are both queued
- **THEN** the follow-up dispatches first; the new session runs after at most 16 such dispatches

### Requirement: Compaction recognition and attachment

The proxy SHALL recognize context-summarization calls by known client prompt sentences or the explicit `X-Compaction: 1` marker, and attach each summary to its parent conversation — via `X-Compaction-Of: <tag>` or a clear recency winner — inheriting that conversation's affinity, priority and log row; an unattachable summary SHALL stay an explicitly unlinked row.

#### Scenario: Quoted marker is ordinary traffic

- **WHEN** a request merely quotes a summarization sentence inside message text
- **THEN** it is not labeled a compaction

#### Scenario: Header settles the link

- **WHEN** a compaction carries `X-Compaction-Of` naming a live session tag
- **THEN** it takes that conversation's affinity and priority; a tag matching nothing is dropped rather than guessed around

#### Scenario: Bounded scan ignores lookalikes

- **WHEN** a summarization sentence appears beyond the head window or JSON-escaped inside message text
- **THEN** the request is not recognized as a compaction

#### Scenario: Summary prefill is not cache waste

- **WHEN** an attached compaction cold-prefills on a warm backend
- **THEN** its prefill is excluded from that backend's cache-waste accounting

### Requirement: Low priority defers to normal work

A tenant whose next queued task is `low` SHALL be dispatched only when no other tenant waits with a normal-or-above task, or none of those can route at the moment. A `low` claim SHALL survive every `settings.tenant_priority` mode — it is deference, not privilege — and SHALL buy none of `top`'s privileges. A session-less `low` task that has waited 30 minutes SHALL be scheduled as `normal`, so it can never starve; a `low` task that belongs to a session never ages — the session gate decides when it runs.

A `low` session SHALL be gated as a whole:

- it is **admitted** only on a backend that averaged fewer than 2 busy slots (in-flight requests plus slot holds) over the last 30 minutes, has fewer than 2 busy now, and the session was not evicted in the last 30 minutes; once admitted, its follow-ups run on that backend without re-checking until it has been idle 15 minutes;
- it never gets a slot hold or the warm-session queue priority: its slot is free the moment its answer ends;
- it is **evicted** when a normal-or-above request is left waiting for its backend: the answer in progress finishes, and its later requests stay parked until the gate admits it again.

#### Scenario: scheduled work costs no one a turn

- **WHEN** one tenant waits with `low` while another tenant waits with a normal task
- **THEN** the normal tenant is dispatched first and the `low` task keeps waiting

#### Scenario: low takes the free capacity

- **WHEN** every waiting task of every other tenant cannot currently be routed (no eligible backend), and the backend is quiet enough for the low gate
- **THEN** the `low` task dispatches instead of leaving capacity idle

#### Scenario: aged session-less low takes a normal turn

- **WHEN** a `low` task without a session has been queued for 30 minutes
- **THEN** it is scheduled as a `normal` task

#### Scenario: busy backend keeps a new low session out

- **WHEN** a low session's first request arrives while its backend averaged 2 or more busy slots over the last 30 minutes, or has 2 busy now
- **THEN** the request stays parked and the backend keeps serving the other sessions

#### Scenario: waiting normal work evicts a running low session

- **WHEN** a normal request waits for a backend on which an admitted low session is running
- **THEN** the low session's current answer finishes, and its next requests wait at least 30 minutes and until the backend is quiet again

### Requirement: Per-tenant queues with identity fallback

Each caller SHALL be identified by tenant API key, else `X-User-ID`, else the source address as `ip-<address>` (`settings.ip_identity`; with it off, keyless callers share `anonymous`). Each identity SHALL have its own FIFO queue capped at 100 waiting requests; beyond the cap the proxy SHALL answer `429`.

#### Scenario: Queue overflow refuses

- **WHEN** more than 100 requests from one identity are waiting in its queue
- **THEN** further requests are answered `429` instead of growing the queue

#### Scenario: Keyless callers queue by address

- **WHEN** requests arrive with no key and no `X-User-ID` and `ip_identity` is on
- **THEN** each source address gets its own queue keyed `ip-<address>`

### Requirement: Pluggable priority policy

One policy function SHALL decide each run's priority at run start and store the decision on the run until run end. A decision carries `level` (higher wins), `capabilities`, `yields`, `steal_k`, `fairness_group` and `fairness_weight`. The scheduler SHALL compare only decision fields, never classes directly, and a session may disturb another only at a strictly higher level with the matching capability.

#### Scenario: Policy decides at run start

- **WHEN** a session's priority pin changes mid-run
- **THEN** the running run keeps the decision stored at its start until run end

#### Scenario: Default level table

- **WHEN** the default policy decides a class
- **THEN** levels are `top` 400, `high` 300, `normal` 200, `low` 100 (boosted `low` 200), `background` 0, spaced 100 apart so tenant adjustments fit between classes

#### Scenario: Tenant tier inserts between classes

- **WHEN** a policy adds 250 to a VIP tenant's normal runs
- **THEN** those runs outrank a regular `top` (400) in queue order and protection, yet gain no capability they were not granted

#### Scenario: Default capability grants

- **WHEN** the default policy decides a class
- **THEN** `top` gets `preempt`, `throttle_at_turn`, `steal_held`, `reserve_idle`, `bypass_prefill_gate`; `high` and `normal` get `steal_held` and `reserve_idle`; `low` gets `steal_held` alone (background and same-class by the steal test); `background` gets none — `preempt` takes any lower lease at a turn boundary, `throttle_at_turn` pauses lower levels while its turn decodes, `steal_held` may take HELD leases under the steal test, `reserve_idle` keeps a parked lease during its grace, `bypass_prefill_gate` skips the whole prefill gate

#### Scenario: bypass_prefill_gate scope

- **WHEN** a `top` request's large prefill arrives while another prefill runs on the engine
- **THEN** no gate rule holds it, one-prefill-at-a-time included: nothing the scheduler controls may delay `top`

### Requirement: Fairness among lease-mode tenants

In lease-mode engines, equal-cost requests SHALL rank by a decayed lease-seconds sum per (tenant, fairness group) divided by `fairness_weight` (ACTIVE and HELD time count, half-life `fair_half_life_s`, new tenants start at zero). The tenant key is the authenticated tenant that sent the request, never the session id. The fairness group is the request's `X-Fairness-Group` (authenticated requests only), else the level of the run's unboosted decision. The ledger lives at pool level — one ledger per engine pool, each engine charging the time since its own last pass — taking the engine's lock before the pool's. Fairness only orders queued requests; it never preempts, steals or evicts.

#### Scenario: Held time spends the tenant's share

- **WHEN** a tenant holds three slots through long tool waits
- **THEN** its queued requests rank behind a tenant with less recent lease-time in the same class

#### Scenario: One tenant's sessions are one share

- **WHEN** one tenant queues requests from ten sessions while a second tenant sends one request
- **THEN** the ten sessions draw on the tenant's single ledger entry, and the second tenant ranks ahead on total lease-seconds

#### Scenario: Engines of one pool charge independently

- **WHEN** a tenant holds one lease on each of two engines whose passes interleave
- **THEN** it is charged the full held time of both leases
