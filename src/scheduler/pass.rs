//! The event-driven scheduling pass: one `schedule` run per engine event
//! (request, response, streaming progress, disconnect) and per timer expiry
//! (spec `slot-leases`, "Event-driven scheduling pass").
//!
//! Order of one pass: update load signals → expire leases → top handling →
//! mark evictions → dispatch lease holders' turns → rank and dispatch the
//! queue → give-up answers. Stages that land in later slices sit behind hooks
//! that allow by default; the dispatcher wiring (slice 2.5) owns the tokio
//! timer and sleeps until [`next_wakeup`].

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use crate::scheduler::engine::{Class, Engine, LeaseState, SessionId};
use crate::scheduler::lease::{self, FindingBlock};
use crate::scheduler::policy;
use crate::scheduler::top;
use crate::scheduler::telemetry::SEED_PREFILL_TOK_S;

/// One request waiting for a slot. The dispatcher builds it when a request
/// arrives (`run_start` from `is_run_start_with_body`, `warm` from the warm
/// estimate) and pushes it onto [`Engine::queue`].
#[derive(Clone, Debug)]
pub struct QueuedRequest {
    /// Session the request belongs to.
    pub session: SessionId,
    /// Tenant the request is billed to (fairness ledger key).
    pub tenant: String,
    /// Fairness group inside the tenant.
    pub fairness_group: String,
    /// When the request arrived at the proxy.
    pub arrived_at: Instant,
    /// A continuation of a live run (answers a tool call).
    pub mid_run: bool,
    /// A run start: new session, or the previous response had no tool calls —
    /// even when the session still holds a `PARKED` lease.
    pub run_start: bool,
    /// Whether the warm estimate believes the prompt is cached.
    pub warm: bool,
    /// `X-Max-Queue-Seconds` give-up bound, when the harness sent one.
    pub max_queue_s: Option<Duration>,
    /// Lender reclaim: ranks first within its class (spec "Borrowed leases
    /// return the slot", path 2).
    pub reclaim: bool,
    /// Uncached prompt tokens `P` of this request — the prefill gate's size
    /// input (`gate.rs`). 0 until the dispatcher measures it.
    pub uncached_tokens: u64,
    /// KV positions this request newly reserves: context plus `max_tokens` for
    /// a cold start, its own expected growth for a warm one. The KV headroom
    /// rule judges each queued request by its OWN number.
    pub reserve_tokens: u64,
    /// `X-No-Kv-Guard` on this request: it alone skips the KV headroom rule.
    pub no_kv_guard: bool,
    /// The decision's `bypass_prefill_gate` grant: never waits at the gate.
    pub bypass_prefill_gate: bool,
    /// The `low` starvation boost (slice 6): a boosted run is no longer
    /// "unboosted" for the gate's low/background bound.
    pub boosted: bool,
}

/// Every stall code of the spec's fixed check order. `engine_unavailable`,
/// `top_throttle`, admission codes, the finding codes, the prefill-gate codes
/// and the `queued_behind` catch-all.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StallReason {
    EngineUnavailable,
    TopThrottle,
    LoadHigh,
    HigherActive,
    ColdPrefillTooLong,
    KvHeadroom,
    NoSlot,
    SlotHeldForReturn,
    SlotParked,
    EvictionBudget,
    VictimImmune,
    WaitingTurnEnd,
    PrefillGateTop,
    PrefillGate,
    QueuedBehind,
}

impl StallReason {
    /// Code as the dashboard API reports it.
    pub fn code(self) -> &'static str {
        match self {
            StallReason::EngineUnavailable => "engine_unavailable",
            StallReason::TopThrottle => "top_throttle",
            StallReason::LoadHigh => "load_high",
            StallReason::HigherActive => "higher_active",
            StallReason::ColdPrefillTooLong => "cold_prefill_too_long",
            StallReason::KvHeadroom => "kv_headroom",
            StallReason::NoSlot => "no_slot",
            StallReason::SlotHeldForReturn => "slot_held_for_return",
            StallReason::SlotParked => "slot_parked",
            StallReason::EvictionBudget => "eviction_budget",
            StallReason::VictimImmune => "victim_immune",
            StallReason::WaitingTurnEnd => "waiting_turn_end",
            StallReason::PrefillGateTop => "prefill_gate_top",
            StallReason::PrefillGate => "prefill_gate",
            StallReason::QueuedBehind => "queued_behind",
        }
    }

    /// Human label for the stall badge.
    pub fn label(self) -> &'static str {
        match self {
            StallReason::EngineUnavailable => "Engine offline",
            StallReason::TopThrottle => "Paused for top priority",
            StallReason::LoadHigh => "Engine busy",
            StallReason::HigherActive => "Normal work running",
            StallReason::ColdPrefillTooLong => "Prefill too long for now",
            StallReason::KvHeadroom => "Not enough cache room",
            StallReason::NoSlot => "All slots busy",
            StallReason::SlotHeldForReturn => "Slot held for a tool call",
            StallReason::SlotParked => "Slot kept for a follow-up",
            StallReason::EvictionBudget => "Eviction limit reached",
            StallReason::VictimImmune => "Recently restored session",
            StallReason::WaitingTurnEnd => "Waiting for a turn to finish",
            StallReason::PrefillGateTop => "Prefill held for top priority",
            StallReason::PrefillGate => "Waiting for another prefill",
            StallReason::QueuedBehind => "Waiting in line",
        }
    }
}

/// The one stall a queued request carries after a pass: first failing check,
/// with the numbers behind it.
#[derive(Clone, Debug)]
pub struct Stall {
    /// The first failing check.
    pub reason: StallReason,
    /// Tooltip numbers, label → value.
    pub nums: Vec<(&'static str, String)>,
}

/// Verdict of the admission hook for a yielding-class run start.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Admit {
    /// The run may start.
    Allow,
    /// The run waits, with this admission code and the numbers behind it.
    /// An empty `nums` falls back to the engine's load signals.
    Deny(StallReason, Vec<(&'static str, String)>),
}

/// Verdict of the prefill-gate hook.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Gate {
    /// The prefill may start.
    Pass,
    /// The prefill waits, with this gate code and its numbers (empty nums
    /// fall back to the load signals).
    Block(StallReason, Vec<(&'static str, String)>),
}

/// Hooks for stages that land in later slices. Every default allows, so the
/// pass is complete for this slice's scope.
pub trait PassHooks {
    /// Top slot taking and park reservation — [`crate::scheduler::top`]: give
    /// every waiting `top` request a slot, or hold the engine for it.
    fn top_handling(&mut self, _engine: &mut Engine, _now: Instant) {}

    /// Mark evictions for contending requests — `admit.rs`, slice 6.
    fn mark_evictions(&mut self, _engine: &mut Engine, _now: Instant) {}

    /// Drop gate state whose holder no longer has a turn in flight —
    /// [`crate::scheduler::gate::PrefillGate::reconcile`].
    fn reconcile_gate(&mut self, _engine: &Engine) {}

    /// Top throttling — [`crate::scheduler::top`]: must this request's next turn
    /// wait while `top` work is on the engine? `true` = it waits.
    fn top_throttle(&self, _engine: &Engine, _req: &QueuedRequest, _now: Instant) -> bool {
        false
    }

    /// `low`/`background` admission, asked when a run starts and when an
    /// evicted run resumes — `admit.rs`. A boosted `low` counts as `normal`.
    fn admit_run_start(
        &self,
        _engine: &Engine,
        _req: &QueuedRequest,
        _class: Class,
    ) -> Admit {
        Admit::Allow
    }

    /// Prefill gate — `gate.rs`, slice 7: may this dispatch's prefill start?
    /// `&mut self` so a [`crate::scheduler::gate::PrefillGate`] can carry its
    /// busy/waiting state in the hooks object itself.
    fn prefill_gate(&mut self, _engine: &Engine, _req: &QueuedRequest, _class: Class) -> Gate {
        Gate::Pass
    }

    /// The prefill rate in tokens/s that `T_stall` costs tokens at: the
    /// engine's measured rate once the completion path has fed one, the seed
    /// otherwise (spec "Event-driven scheduling pass").
    fn prefill_rate(&self) -> f64 {
        SEED_PREFILL_TOK_S
    }
}

/// All hooks at their defaults: top/admission/gate stages not built yet allow.
pub struct AllowAll;

impl PassHooks for AllowAll {}

/// What the pass did, and the sink it did it to. The dispatcher (slice 2.5)
/// implements this over its SSE sessions; tests collect into a vec.
pub trait PassSink {
    /// Forward the session's turn to `slot` now.
    fn dispatch(&mut self, session: &str, slot: usize);

    /// The request waits with exactly this one stall reason.
    fn stall(&mut self, session: &str, stall: Stall);

    /// Give-up answer for a request past `max_queue_s` — the 429 + `Retry-After`
    /// and give-up error events land with `harness.rs`, slice 8. The stub only
    /// reports the intent; the request stays queued until then.
    fn give_up(&mut self, session: &str, status: u16, nums: Vec<(&'static str, String)>) {
        let _ = (session, status, nums);
    }
}

/// Decayed lease-seconds of one (tenant, fairness_group). Half-life decay means a
/// tenant that has been busy lately pays for it, and an idle tenant is back at
/// zero after a few half-lives.
#[derive(Clone, Debug)]
pub struct LeaseUsage {
    /// Decayed lease-seconds held so far.
    pub seconds: f64,
    /// When the value was last folded forward.
    pub last: Instant,
}

impl LeaseUsage {
    /// A tenant-group that has not leased yet.
    pub fn new(now: Instant) -> Self {
        LeaseUsage {
            seconds: 0.0,
            last: now,
        }
    }

    /// Fold the clock forward: `seconds ×= 0.5^(dt / half_life)`.
    pub fn decay_to(&mut self, now: Instant, half_life_s: f64) {
        let dt = now.saturating_duration_since(self.last).as_secs_f64();
        if dt > 0.0 && half_life_s > 0.0 {
            self.seconds *= 0.5f64.powf(dt / half_life_s);
            self.last = now;
        }
    }
}

/// Lease-seconds per (tenant, fairness_group) with a half-life decay
/// (`fair_half_life_s`). Per engine *pool* per the design (D3); one engine's
/// pass reads and charges it.
#[derive(Clone, Debug, Default)]
pub struct FairnessLedger {
    entries: HashMap<(String, String), LeaseUsage>,
    /// When each engine (by url) last charged. One clock per engine: the
    /// engines of a pool pass at different times, and each charges the seconds
    /// its OWN leases were busy since its own last pass.
    clocks: HashMap<String, Instant>,
}

impl FairnessLedger {
    /// An empty ledger.
    pub fn new() -> Self {
        FairnessLedger::default()
    }

    /// Seen entries, for tests and the dashboard.
    pub fn entries(&self) -> &HashMap<(String, String), LeaseUsage> {
        &self.entries
    }

    /// Charge the seconds since `engine`'s last charge to every busy (tenant,
    /// group) on it: the ACTIVE + HELD holders. half_life_s is
    /// `fair_half_life_s`.
    pub fn charge_busy(
        &mut self,
        engine: &str,
        busy: &[(String, String)],
        now: Instant,
        half_life_s: f64,
    ) {
        let last = self.clocks.get(engine).copied();
        let dt = last
            .map(|c| now.saturating_duration_since(c).as_secs_f64())
            .unwrap_or(0.0);
        self.clocks
            .insert(engine.to_string(), last.map_or(now, |c| c.max(now)));
        if dt <= 0.0 {
            return;
        }
        for key in busy {
            let e = self
                .entries
                .entry(key.clone())
                .or_insert_with(|| LeaseUsage::new(now));
            e.decay_to(now, half_life_s);
            e.seconds += dt;
        }
    }

    /// The (tenant, group)'s decayed lease-seconds at `now`.
    pub fn usage(&mut self, tenant: &str, group: &str, now: Instant, half_life_s: f64) -> f64 {
        let e = self
            .entries
            .entry((tenant.to_string(), group.to_string()))
            .or_insert_with(|| LeaseUsage::new(now));
        e.decay_to(now, half_life_s);
        e.seconds
    }
}

/// The queue ranking key: higher `level` first, lender reclaims first in
/// class, a mid-run continuation before a run start, warm before cold, lower
/// weighted tenant usage first, then arrival. `rank_key` is exposed so the
/// dashboard and tests can reproduce the order.
pub fn rank_key(
    ledger: &mut FairnessLedger,
    engine: &Engine,
    req: &QueuedRequest,
    now: Instant,
) -> (i32, bool, bool, bool, u64, Instant) {
    // The level term is the run's stored decision — a decision above the class
    // table ranks above it, one below ranks under it — plus the starvation
    // boost while it lasts (the level table's "boosted low 200"). The ledger
    // still charges the unboosted group (spec "Fairness among lease-mode
    // tenants"), and the decision's weight is the tenant's share inside it.
    let level = engine.decision_level(&req.session);
    let weight = policy::decision_of(engine, &req.session)
        .map_or(1.0, |d| d.fairness_weight)
        .max(1e-9);
    let half = engine.settings.fair_half_life_s as f64;
    let usage = (ledger.usage(&req.tenant, &req.fairness_group, now, half) / weight * 1_000_000.0)
        .clamp(0.0, u64::MAX as f64) as u64;
    (
        -level,
        !req.reclaim,
        !req.mid_run,
        !req.warm,
        usage,
        req.arrived_at,
    )
}

/// Outcomes of one pass.
#[derive(Clone, Debug, Default)]
pub struct PassOutcome {
    /// Session → slot leases granted this pass.
    pub dispatched: Vec<(SessionId, usize)>,
    /// Sessions whose HELD lease was stolen this pass, with the return the
    /// hold had predicted (`None` when unpredicted) — the waste account's
    /// prediction-miss watch (`waste.rs`).
    pub stolen: Vec<(SessionId, Option<Instant>)>,
    /// The one stall assigned to each request left queued, in queue order.
    pub stalls: Vec<(SessionId, Stall)>,
    /// Sleep this long to the next lease/grace expiry (engine timer).
    pub wake_after: Option<Duration>,
}

/// Sleep until the nearest deadline or grace expiry — the per-engine timer's
/// wake-up (no tokio task yet; slice 2.5 wires it).
pub fn next_wakeup(engine: &Engine, now: Instant) -> Option<Duration> {
    engine.time_to_next_expiry(now)
}

/// `T_stall` for finding and the steal test: tokens over the measured prefill
/// rate. The dispatcher passes `EngineRates::t_stall` once wired; until then
/// the seeded rate (1000 tok/s) is the number the spec's examples assume.
pub fn default_stall(tokens: f64) -> f64 {
    tokens / SEED_PREFILL_TOK_S
}

/// Run one scheduling pass on `engine` at `now`. See the module docs for the
/// order; every declined request gets exactly one stall reason.
pub fn schedule(
    engine: &mut Engine,
    ledger: &mut FairnessLedger,
    hooks: &mut dyn PassHooks,
    now: Instant,
    sink: &mut dyn PassSink,
) -> PassOutcome {
    let mut out = PassOutcome::default();
    // 0. Lease-seconds fairness: every busy (tenant, group) pays for the time
    //    since the last pass (spec "Fairness among lease-mode tenants").
    charge_lease_seconds(engine, ledger, now);
    // 1. Load signals forward.
    engine.note_lease_change(now);
    // 2. Time-based transitions: HELD past deadline → PARKED, and the
    //    orphan-lease safety net: an ACTIVE lease that produced nothing for
    //    `stale_run_timeout_s` parks too (a dead top stream must not
    //    throttle the engine forever).
    lease::expire_leases(engine, now);
    lease::expire_stale_runs(engine, now);
    // Pass-local state is re-decided from scratch: the slots gate-blocked
    // requests hold, the reclaim marks of waiting lenders, and a gate whose
    // holder lost its turn.
    for s in engine.slots.iter_mut() {
        s.gate_held_for = None;
    }
    lease::mark_reclaims(engine);
    hooks.reconcile_gate(engine);
    // 3. Top handling (`top.rs`): take slots for `top`, or hold the engine.
    hooks.top_handling(engine, now);
    // 4. Mark evictions for contending requests (admit.rs, slice 6).
    hooks.mark_evictions(engine, now);

    if engine.s() == 0 {
        for req in engine.queue.iter() {
            stall(
                sink,
                &mut out,
                &req.session,
                StallReason::EngineUnavailable,
                vec![("slots", "0".to_string())],
            );
        }
        drop_top_stalls(engine, &mut out);
        emit_stalls(sink, &out);
        out.wake_after = next_wakeup(engine, now);
        return out;
    }

    // T_stall costs tokens at the engine's prefill rate: the measured one
    // once observed, the seed until then (hooks::prefill_rate).
    let stall_rate = hooks.prefill_rate().max(1.0);
    let stall_fn = |tokens: f64| tokens / stall_rate;
    let mut queue: Vec<QueuedRequest> = engine.queue.drain(..).collect();

    // 5. Lease holders' turns go straight through, subject only to top
    //    throttling, the prefill gate, and — for a yielding-class run start —
    //    admission (spec "Turn-boundary discipline"). Parked holders take
    //    their own slot without queueing.
    let mut rest: Vec<QueuedRequest> = Vec::with_capacity(queue.len());
    let mut holders: Vec<QueuedRequest> = Vec::new();
    let mut requeue: VecDeque<QueuedRequest> = VecDeque::new();
    for req in queue.drain(..) {
        let held_or_parked = lease::parked_holder(engine, &req.session)
            .or_else(|| lease::held_holder(engine, &req.session));
        if held_or_parked.is_some() {
            holders.push(req);
        } else {
            rest.push(req);
        }
    }
    for mut req in holders.drain(..) {
        let slot = lease::parked_holder(engine, &req.session)
            .or_else(|| lease::held_holder(engine, &req.session))
            .expect("holder slot chosen above");
        match grant(engine, hooks, &mut req, slot, now, sink, &mut out) {
            // It owns its slot: it waits there, it does not look for another.
            Grant::Stalled => requeue.push_back(req),
            Grant::Done => {}
        }
    }

    // 6. Rank the remaining queue and walk it in order: a cheaper request may
    //    take a slot the pricier one may not.
    let mut keyed: Vec<(i32, bool, bool, bool, u64, Instant, QueuedRequest)> = rest
        .drain(..)
        .map(|mut req| {
            // The starvation boost is decided before ranking: a starved run
            // start ranks as its boosted class (spec "Low boost when starved").
            let class = engine
                .sessions
                .get(&req.session)
                .map(|s| s.class)
                .unwrap_or(Class::Normal);
            if req.run_start && class.is_yielding() {
                apply_starvation_boost(engine, &mut req, class, now);
            }
            let (a, b, c, d, e, f) = rank_key(ledger, engine, &req, now);
            (a, b, c, d, e, f, req)
        })
        .collect();
    keyed.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then(a.1.cmp(&b.1))
            .then(a.2.cmp(&b.2))
            .then(a.3.cmp(&b.3))
            .then(a.4.cmp(&b.4))
            .then(a.5.cmp(&b.5))
    });

    let mut dispatched_now = false;
    for (_a, _b, _c, _d, _e, _f, mut req) in keyed.drain(..) {
        let class = engine
            .sessions
            .get(&req.session)
            .map(|s| s.class)
            .unwrap_or(Class::Normal);
        // Fixed check order: top_throttle → admission → finding → gate. A `top`
        // request never shows a stall (spec goal 1: top never waits visibly).
        if hooks.top_throttle(engine, &req, now) {
            stall(
                sink,
                &mut out,
                &req.session,
                StallReason::TopThrottle,
                vec![("class", class.label().to_string())],
            );
            requeue.push_back(req);
            continue;
        }
        if needs_admission(engine, &req, class) {
            apply_starvation_boost(engine, &mut req, class, now);
            if let Admit::Deny(code, nums) = hooks.admit_run_start(engine, &req, class) {
                let nums = if nums.is_empty() {
                    signal_nums(engine, &req.session)
                } else {
                    nums
                };
                stall(sink, &mut out, &req.session, code, nums);
                requeue.push_back(req);
                continue;
            }
        }
        // A lender with no slot to take reclaims the one it lent when the
        // borrower sits at a turn boundary (a tool wait is one); an ACTIVE
        // borrower carries the reclaim mark to its turn end instead.
        let found = lease::find_slot(engine, &req.session, now, &stall_fn).or_else(|block| {
            lease::borrowed_slot(engine, &req.session)
                .filter(|idx| req.reclaim && engine.slots[*idx].state == LeaseState::Held)
                .ok_or(block)
        });
        match found {
            Err(block) => {
                let reason = if block.kind == FindingBlock::NoSlot && dispatched_now {
                    StallReason::QueuedBehind
                } else {
                    match block.kind {
                        FindingBlock::NoSlot => StallReason::NoSlot,
                        FindingBlock::SlotHeldForReturn => StallReason::SlotHeldForReturn,
                        FindingBlock::SlotParked => StallReason::SlotParked,
                        FindingBlock::EvictionBudget => StallReason::EvictionBudget,
                        FindingBlock::VictimImmune => StallReason::VictimImmune,
                        FindingBlock::WaitingTurnEnd => StallReason::WaitingTurnEnd,
                    }
                };
                stall(sink, &mut out, &req.session, reason, block.nums);
                requeue.push_back(req);
            }
            Ok(slot) => {
                match grant(engine, hooks, &mut req, slot, now, sink, &mut out) {
                    Grant::Stalled => requeue.push_back(req),
                    Grant::Done => {
                        dispatched_now = true;
                    }
                }
            }
        }
    }

    engine.queue = requeue;
    // 7. Give-up answers (harness.rs, slice 8 for the queue hold): 429 +
    //    Retry-After and give-up error events. A `top` run answers 429 when its
    //    own run-duration bound elapsed (`top::run_bound_expired`). A boosted
    //    run IGNORES `X-Max-Queue-Seconds` (spec "Low boost when starved").
    for req in engine.queue.iter() {
        if let Some(bound) = req.max_queue_s
            .filter(|_| !req.boosted)
            && now.saturating_duration_since(req.arrived_at) >= bound
        {
            sink.give_up(
                &req.session,
                429,
                vec![
                    ("waited_s", format!("{:.0}", now.duration_since(req.arrived_at).as_secs())),
                    ("max_queue_s", format!("{}", bound.as_secs())),
                ],
            );
        }
        if let Some(nums) = top::run_bound_expired(engine, req, now) {
            sink.give_up(&req.session, 429, nums);
        }
    }
    // A `top` request never shows a stall: it waits for nothing the scheduler
    // controls (spec goals, goal 1), so any record it picked up is dropped.
    drop_top_stalls(engine, &mut out);
    emit_stalls(sink, &out);
    out.wake_after = next_wakeup(engine, now);
    out
}

/// Drop the stalls a `top` request picked up on the way: top work never
/// advertises a wait, so it never appears in the queue badges.
fn drop_top_stalls(engine: &Engine, out: &mut PassOutcome) {
    out.stalls.retain(|(s, _)| !policy::is_top_work(engine, s));
}

/// Send each session's final stall to the sink — one call per request.
fn emit_stalls(sink: &mut dyn PassSink, out: &PassOutcome) {
    for (session, st) in &out.stalls {
        sink.stall(session, st.clone());
    }
}

/// Record the one stall of a session: a later check in the same pass replaces
/// an earlier record, so each request leaves the pass with exactly one reason.
/// A `top` request never gets one — top work does not advertise a wait.
fn stall(
    _sink: &mut dyn PassSink,
    out: &mut PassOutcome,
    session: &str,
    reason: StallReason,
    nums: Vec<(&'static str, String)>,
) {
    out.stalls.retain(|(s, _)| s != session);
    out.stalls.push((session.to_string(), Stall { reason, nums }));
}

/// Charge the lease-seconds of every busy (`ACTIVE`/`HELD`) lease to its
/// (tenant, fairness group): the fairness ledger's only input. Half-life
/// `fair_half_life_s`; new groups start at zero.
fn charge_lease_seconds(engine: &Engine, ledger: &mut FairnessLedger, now: Instant) {
    let half = engine.settings.fair_half_life_s as f64;
    let busy: Vec<(String, String)> = engine
        .slots
        .iter()
        .filter(|s| s.busy())
        .filter_map(|s| s.session.as_ref())
        .filter_map(|id| engine.sessions.get(id))
        .map(|sess| (sess.tenant.clone(), sess.fairness_group.clone()))
        .collect();
    ledger.charge_busy(&engine.url, &busy, now, half);
}

/// Whether this request faces `low`/`background` admission: a run start, or the
/// resumption of a run that lost its lease to an eviction (spec "Low and
/// background admission": runs start OR RESUME only while admission holds).
/// The other turns of a running run never do.
fn needs_admission(engine: &Engine, req: &QueuedRequest, class: Class) -> bool {
    class.is_yielding()
        && (req.run_start
            || engine
                .sessions
                .get(&req.session)
                .is_some_and(|s| s.resume_pending))
}

enum Grant {
    Done,
    Stalled,
}

/// The `low` starvation boost (`admit.rs`, slice 6): a `low` run start is
/// treated one level higher when the session's LAST RUN started more than
/// `low_boost_after_s` ago and a run start is queued — time spent in the
/// queue never boosts. It sets [`QueuedRequest::boosted`] (which admission
/// and the prefill gate read) and stores the boost on the run, so the whole run
/// ranks, steals and is protected as `normal` (`Session::effective_class`). The
/// clock resets when the boosted run ends (`Session::last_run_start`). The
/// session's class and label do not change. `background` is never boosted (spec "Low boost when starved")
/// — it keeps its `X-Max-Queue-Seconds` give-up instead of waiting forever.
pub fn apply_starvation_boost(engine: &mut Engine, req: &mut QueuedRequest, class: Class, now: Instant) {
    if req.boosted || !req.run_start || class != Class::Low {
        return;
    }
    let starved = engine
        .sessions
        .get(&req.session)
        .and_then(|s| s.last_run_start)
        .is_some_and(|t| {
            now.saturating_duration_since(t) >= Duration::from_secs(engine.settings.low_boost_after_s)
        });
    if starved {
        req.boosted = true;
        if let Some(run) = engine.sessions.get_mut(&req.session).and_then(|s| s.run.as_mut()) {
            run.boosted = true;
        }
    }
}

/// Throttle → gate → dispatch checks for one grant attempt, on the holder
/// path and the queue path alike.
fn grant(
    engine: &mut Engine,
    hooks: &mut dyn PassHooks,
    req: &mut QueuedRequest,
    slot: usize,
    now: Instant,
    sink: &mut dyn PassSink,
    out: &mut PassOutcome,
) -> Grant {
    let class = engine
        .sessions
        .get(&req.session)
        .map(|s| s.class)
        .unwrap_or(Class::Normal);
    if hooks.top_throttle(engine, req, now) {
        stall(sink, out, &req.session, StallReason::TopThrottle, vec![("class", class.label().to_string())]);
        return Grant::Stalled;
    }
    if needs_admission(engine, req, class) {
        apply_starvation_boost(engine, req, class, now);
        if let Admit::Deny(code, nums) = hooks.admit_run_start(engine, req, class) {
            let nums = if nums.is_empty() {
                signal_nums(engine, &req.session)
            } else {
                nums
            };
            stall(sink, out, &req.session, code, nums);
            return Grant::Stalled;
        }
    }
    if let Gate::Block(code, nums) = hooks.prefill_gate(engine, req, class) {
        let nums = if nums.is_empty() {
            signal_nums(engine, &req.session)
        } else {
            nums
        };
        stall(sink, out, &req.session, code, nums);
        // The gate delays the prefill, not the assignment: nobody else gets
        // this slot for the rest of the pass.
        engine.slots[slot].gate_held_for = Some(req.session.clone());
        return Grant::Stalled;
    }
    let others_hold = engine.slots[slot].state == LeaseState::Held
        && engine.slots[slot].session.as_deref() != Some(req.session.as_str());
    if others_hold && engine.slots[slot].borrowed_from.as_deref() == Some(req.session.as_str()) {
        // The lender takes its own slot back: no steal test, no budget.
        lease::release_borrower(engine, slot, now);
        lease::dispatch_turn(engine, slot, &req.session, now);
    } else if others_hold {
        let stall_rate = hooks.prefill_rate().max(1.0);
        let stall_fn = move |tokens: f64| tokens / stall_rate;
        // The queue path reached here through finding, which already ran the
        // steal test; re-running it only settles the borrow bookkeeping. A
        // holder returning to its own HELD lease takes it directly.
        let predicted_return = engine.slots[slot].expected_return;
        match lease::steal_lease(engine, &req.session, slot, now, &stall_fn) {
            Ok(victim) => out.stolen.push((victim, predicted_return)),
            Err(_) => {
                stall(
                    sink,
                    out,
                    &req.session,
                    StallReason::SlotHeldForReturn,
                    Vec::new(),
                );
                return Grant::Stalled;
            }
        }
    } else {
        lease::dispatch_turn(engine, slot, &req.session, now);
    }
    if engine
        .sessions
        .get(&req.session)
        .is_some_and(|s| s.resume_pending)
    {
        lease::note_readmitted(engine, &req.session, now);
    }
    out.stalls.retain(|(s, _)| s != &req.session);
    sink.dispatch(&req.session, slot);
    out.dispatched.push((req.session.clone(), slot));
    Grant::Done
}

/// The admission numbers a load reason carries: B, the two averages at the
/// session's τ and the limit (spec "One reason with numbers").
fn signal_nums(engine: &Engine, session: &str) -> Vec<(&'static str, String)> {
    let tau = engine
        .sessions
        .get(session)
        .and_then(|s| s.run.as_ref())
        .map(|r| r.tau_s)
        .unwrap_or(0.0);
    vec![
        ("B", engine.b().to_string()),
        ("H", engine.h().to_string()),
        ("L_short", format!("{:.2}", engine.l_short())),
        (
            "L_long_tau",
            if tau > 0.0 {
                format!("{:.2}", engine.l_long(tau))
            } else {
                "-".to_string()
            },
        ),
        ("limit_s_over_2", format!("{:.1}", engine.s() as f64 / 2.0)),
        ("S", engine.s().to_string()),
    ]
}

/// Convenience: the codes of a stall vector, for tests and the API layer.
pub fn stall_codes(out: &PassOutcome) -> Vec<(&str, &str)> {
    out.stalls
        .iter()
        .map(|(s, st)| (s.as_str(), st.reason.code()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scheduler::engine::Class;
    use crate::scheduler::lease;
    use std::cell::RefCell;
    use std::time::Duration;

    fn t0() -> Instant {
        Instant::now()
    }
    fn at(base: Instant, secs: u64) -> Instant {
        base + Duration::from_secs(secs)
    }
    fn eng(n: usize) -> Engine {
        Engine::new("http://e", n, &Default::default())
    }
    fn add(engine: &mut Engine, id: &str, class: Class) {
        engine.session_mut(id, class);
    }
    fn req(session: &str, arrived: Instant) -> QueuedRequest {
        QueuedRequest {
            session: session.to_string(),
            tenant: session.to_string(),
            fairness_group: "default".to_string(),
            arrived_at: arrived,
            mid_run: true,
            run_start: false,
            warm: false,
            max_queue_s: None,
            reclaim: false,
            uncached_tokens: 0,
            reserve_tokens: 0,
            no_kv_guard: false,
            bypass_prefill_gate: false,
            boosted: false,
        }
    }
    fn run_start(mut r: QueuedRequest) -> QueuedRequest {
        r.run_start = true;
        r.mid_run = false;
        r
    }
    /// slot0 is ACTIVE with a turn that cannot be touched; the queue fights
    /// over what is left.
    fn busy_one(mut engine: Engine, t: Instant) -> Engine {
        add(&mut engine, "owner", Class::Normal);
        lease::dispatch_turn(&mut engine, 0, "owner", t);
        engine
    }

    #[derive(Default, Debug)]
    struct VecSink {
        dispatched: Vec<(String, usize)>,
        stalls: Vec<(String, String)>,
        giveups: Vec<(String, u16)>,
    }
    impl PassSink for VecSink {
        fn dispatch(&mut self, session: &str, slot: usize) {
            self.dispatched.push((session.to_string(), slot));
        }
        fn stall(&mut self, session: &str, stall: Stall) {
            self.stalls.push((session.to_string(), stall.reason.code().to_string()));
        }
        fn give_up(&mut self, session: &str, status: u16, _nums: Vec<(&'static str, String)>) {
            self.giveups.push((session.to_string(), status));
        }
    }

    fn run(
        engine: &mut Engine,
        hooks: &mut dyn PassHooks,
        now: Instant,
        sink: &mut VecSink,
    ) -> PassOutcome {
        let mut ledger = FairnessLedger::new();
        schedule(engine, &mut ledger, hooks, now, sink)
    }

    struct OrderHooks {
        log: RefCell<Vec<&'static str>>,
    }
    impl PassHooks for OrderHooks {
        fn top_handling(&mut self, _e: &mut Engine, _n: Instant) {
            self.log.borrow_mut().push("top");
        }
        fn mark_evictions(&mut self, _e: &mut Engine, _n: Instant) {
            self.log.borrow_mut().push("mark");
        }
    }

    struct ThrottleAll;
    impl PassHooks for ThrottleAll {
        fn top_throttle(&self, _e: &Engine, r: &QueuedRequest, _now: Instant) -> bool {
            // Stand in for a running top turn: everything but top waits.
            r.session != "top"
        }
        fn admit_run_start(&self, _e: &Engine, _r: &QueuedRequest, _c: Class) -> Admit {
            Admit::Deny(StallReason::LoadHigh, Vec::new())
        }
    }

    struct DenyLowRunStart;
    impl PassHooks for DenyLowRunStart {
        fn admit_run_start(&self, _e: &Engine, _r: &QueuedRequest, class: Class) -> Admit {
            if class == Class::Low {
                Admit::Deny(StallReason::LoadHigh, Vec::new())
            } else {
                Admit::Allow
            }
        }
    }

    struct GateBlock;
    impl PassHooks for GateBlock {
        fn prefill_gate(&mut self, _e: &Engine, _r: &QueuedRequest, _c: Class) -> Gate {
            Gate::Block(StallReason::PrefillGate, Vec::new())
        }
    }

    #[test]
    fn event() {
        let t = t0();
        // Hook order: top handling before eviction marking.
        let mut hooks = OrderHooks {
            log: RefCell::new(Vec::new()),
        };
        let mut engine = eng(1);
        let mut sink = VecSink::default();
        let mut ledger = FairnessLedger::new();
        schedule(&mut engine, &mut ledger, &mut hooks, t, &mut sink);
        assert_eq!(*hooks.log.borrow(), vec!["top", "mark"]);

        // "Expiry without traffic": the pass at the timer wake parks the HELD
        // lease, and a queued request takes the slot (high may take a normal's
        // park inside grace).
        let mut engine = eng(2);
        add(&mut engine, "s1", Class::Normal);
        add(&mut engine, "s2", Class::High);
        lease::dispatch_turn(&mut engine, 0, "s1", t);
        lease::hold_for_tools(&mut engine, 0, t, 10.0, 600.0); // deadline t+25
        assert_eq!(
            next_wakeup(&engine, t),
            Some(Duration::from_secs(25)),
            "the timer wakes at the deadline"
        );
        engine.queue.push_back(req("s2", at(t, 1)));
        let mut sink = VecSink::default();
        let out = run(&mut engine, &mut AllowAll, at(t, 26), &mut sink);
        assert_eq!(out.dispatched, vec![("s2".to_string(), 1)]);
        assert_eq!(sink.dispatched, vec![("s2".to_string(), 1)]);
        assert!(out.stalls.is_empty());
        assert_eq!(engine.slots[0].state, LeaseState::Parked, "expired without traffic");
        // Timer now wakes at the park grace end: parked at t+26, +60.
        assert_eq!(out.wake_after, Some(Duration::from_secs(60)));

        // Engine without slots: everything stalls engine_unavailable.
        let mut engine = eng(0);
        engine.queue.push_back(req("q", t));
        let mut sink = VecSink::default();
        let out = run(&mut engine, &mut AllowAll, t, &mut sink);
        assert_eq!(stall_codes(&out), vec![("q", "engine_unavailable")]);
        assert_eq!(sink.stalls, vec![("q".to_string(), "engine_unavailable".to_string())]);

        // Give-up answers (stub): a request past max_queue_s reports 429 and
        // keeps its queue place until the hold lands (slice 8).
        let mut engine = busy_one(eng(1), t);
        add(&mut engine, "q", Class::Normal);
        let mut r = req("q", t - Duration::from_secs(20));
        r.max_queue_s = Some(Duration::from_secs(10));
        engine.queue.push_back(r);
        let mut sink = VecSink::default();
        run(&mut engine, &mut AllowAll, t, &mut sink);
        assert_eq!(sink.giveups, vec![("q".to_string(), 429)]);
        assert_eq!(engine.queue.len(), 1, "stays queued until slice 8 answers it");
        assert_eq!(sink.stalls.len(), 1, "exactly one stall reason");

        // Orphan-lease safety net: a granted ACTIVE lease that never
        // produced output and sits past `stale_run_timeout_s` parks in the
        // pass — a `top` one throttling the engine forever is exactly this
        // shape. A lease inside the window, or one that produced (a live
        // stream), is never touched.
        let bound = Duration::from_secs(eng(0).settings.stale_run_timeout_s);
        let mut engine = eng(1);
        add(&mut engine, "orphan", Class::Top);
        lease::dispatch_turn(&mut engine, 0, "orphan", t);
        let mut sink = VecSink::default();
        run(&mut engine, &mut AllowAll, t + bound - Duration::from_secs(1), &mut sink);
        assert_eq!(engine.slots[0].state, LeaseState::Active, "inside the window");
        let mut sink = VecSink::default();
        run(&mut engine, &mut AllowAll, t + bound, &mut sink);
        assert_eq!(engine.slots[0].state, LeaseState::Parked, "silent past the bound");
        assert_eq!(engine.slots[0].resident.as_deref(), Some("orphan"));
        let mut engine = eng(1);
        add(&mut engine, "live", Class::Normal);
        lease::dispatch_turn(&mut engine, 0, "live", t);
        lease::note_produced(&mut engine, "live");
        let mut sink = VecSink::default();
        run(&mut engine, &mut AllowAll, t + bound + Duration::from_secs(60), &mut sink);
        assert_eq!(engine.slots[0].state, LeaseState::Active, "a producing stream is healthy");
    }

    #[test]
    fn rank() {
        let t = t0();
        // Mid-run ranks above a new run of the same class.
        let mut engine = busy_one(eng(2), t);
        add(&mut engine, "a", Class::Normal);
        add(&mut engine, "b", Class::Normal);
        engine.queue.push_back(run_start(req("a", t)));
        engine.queue.push_back(req("b", at(t, 1)));
        let mut sink = VecSink::default();
        let out = run(&mut engine, &mut AllowAll, t, &mut sink);
        assert_eq!(out.dispatched, vec![("b".to_string(), 1)], "mid-run takes the slot");
        assert_eq!(stall_codes(&out), vec![("a", "queued_behind")]);

        // Warm beats fairness: the busy tenant's warm request dispatches
        // before a cold request of an idle tenant.
        let mut engine = busy_one(eng(2), t);
        add(&mut engine, "cold", Class::Normal);
        add(&mut engine, "busy", Class::Normal);
        let mut sink = VecSink::default();
        let mut ledger = FairnessLedger::new();
        ledger.charge_busy("http://e", &[("busy".to_string(), "default".to_string())], t, 1800.0);
        ledger.charge_busy("http://e", &[("busy".to_string(), "default".to_string())], at(t, 600), 1800.0);
        let mut warm = req("busy", at(t, 5));
        warm.warm = true;
        engine.queue.push_back(req("cold", t)); // cold, idle tenant, first in
        engine.queue.push_back(warm);
        schedule(&mut engine, &mut ledger, &mut AllowAll, at(t, 5), &mut sink);
        assert_eq!(sink.dispatched, vec![("busy".to_string(), 1)], "warm beats fairness");

        // Within the same warmth the busier tenant waits; a heavier fairness
        // weight buys it back.
        let mut engine = busy_one(eng(2), t);
        add(&mut engine, "x", Class::Normal);
        add(&mut engine, "y", Class::Normal);
        let mut ledger = FairnessLedger::new();
        ledger.charge_busy("http://e", &[("x".to_string(), "default".to_string())], t, 1800.0);
        ledger.charge_busy("http://e", &[("x".to_string(), "default".to_string())], at(t, 500), 1800.0);
        engine.queue.push_back(req("x", t));
        engine.queue.push_back(req("y", at(t, 1)));
        let mut sink = VecSink::default();
        schedule(&mut engine, &mut ledger, &mut AllowAll, at(t, 500), &mut sink);
        assert_eq!(sink.dispatched, vec![("y".to_string(), 1)], "lower weighted usage first");

        let mut engine = busy_one(eng(2), t);
        add(&mut engine, "x", Class::Normal);
        let mut x = req("x", t);
        x.fairness_group = "slow".to_string();
        add(&mut engine, "z", Class::Normal);
        let mut z = req("z", at(t, 1));
        z.fairness_group = "slow".to_string();
        engine.queue.push_back(x);
        engine.queue.push_back(z);
        let mut ledger = FairnessLedger::new();
        ledger.charge_busy("http://e", &[("x".to_string(), "slow".to_string())], t, 1800.0);
        ledger.charge_busy("http://e", &[("x".to_string(), "slow".to_string())], at(t, 600), 1800.0);
        // Its own engine, its own clock.
        ledger.charge_busy("http://f", &[("z".to_string(), "slow".to_string())], t, 1800.0);
        ledger.charge_busy("http://f", &[("z".to_string(), "slow".to_string())], at(t, 1000), 1800.0);
        assert!(ledger.usage("z", "slow", at(t, 1000), 1800.0) > 999.0, "engine f kept its time");
        // z used 1000 s against x's 600 s, but its run weighs 4.
        let decision = |weight: f64| {
            use crate::scheduler::policy::{DefaultPolicy, PolicyContext, PriorityPolicy};
            let mut d = DefaultPolicy::new(&crate::scheduler::config::SchedulerSettings::default())
                .decide(&PolicyContext::for_class(Class::Normal));
            d.fairness_weight = weight;
            d
        };
        for (id, weight) in [("x", 1.0), ("z", 4.0)] {
            let s = engine.sessions.get_mut(id).unwrap();
            s.note_request(t, 0.0, false);
            s.run.as_mut().unwrap().decision = Some(decision(weight));
        }
        let mut sink = VecSink::default();
        schedule(&mut engine, &mut ledger, &mut AllowAll, at(t, 1000), &mut sink);
        assert_eq!(
            sink.dispatched,
            vec![("z".to_string(), 1)],
            "usage / fairness_weight decides"
        );

        // Level outranks arrival; a lender reclaim ranks first within its class.
        let mut engine = busy_one(eng(2), t);
        add(&mut engine, "lo", Class::Low);
        add(&mut engine, "hi", Class::Normal);
        engine.queue.push_back(req("lo", t));
        engine.queue.push_back(req("hi", at(t, 1)));
        let mut sink = VecSink::default();
        run(&mut engine, &mut AllowAll, t, &mut sink);
        assert_eq!(sink.dispatched, vec![("hi".to_string(), 1)], "higher class first");

        let mut engine = busy_one(eng(2), t);
        add(&mut engine, "p", Class::Normal);
        add(&mut engine, "lender", Class::Normal);
        engine.queue.push_back(req("p", t));
        let mut lend = req("lender", at(t, 2));
        lend.reclaim = true;
        engine.queue.push_back(lend);
        let mut sink = VecSink::default();
        run(&mut engine, &mut AllowAll, t, &mut sink);
        assert_eq!(sink.dispatched, vec![("lender".to_string(), 1)], "reclaim leads its class");

        // Decay math: half-life decay halves the charge.
        let mut ledger = FairnessLedger::new();
        ledger.charge_busy("http://e", &[("t".to_string(), "g".to_string())], t, 1800.0);
        ledger.charge_busy("http://e", &[("t".to_string(), "g".to_string())], at(t, 600), 1800.0);
        assert!((ledger.usage("t", "g", at(t, 600), 1800.0) - 600.0).abs() < 0.01);
        assert!((ledger.usage("t", "g", at(t, 2400), 1800.0) - 300.0).abs() < 0.01);

        // "New prompt after run end is a run start": s1 (PARKED lease, IDLE
        // session) sends a new prompt — it faces admission and yields its
        // class' slot to the mid-run turn.
        let mut engine = eng(2);
        add(&mut engine, "owner", Class::Normal);
        lease::dispatch_turn(&mut engine, 0, "owner", t);
        add(&mut engine, "s1", Class::Low);
        lease::dispatch_turn(&mut engine, 1, "s1", t);
        lease::end_run(&mut engine, 1, t); // parked (low grace 0)
        add(&mut engine, "s2", Class::Low);
        engine.queue.push_back(run_start(req("s1", t)));
        engine.queue.push_back(req("s2", at(t, 1)));
        let mut sink = VecSink::default();
        let out = run(&mut engine, &mut DenyLowRunStart, t, &mut sink);
        assert_eq!(out.dispatched, vec![("s2".to_string(), 1)], "mid-run of the class goes first");
        assert_eq!(stall_codes(&out), vec![("s1", "load_high")], "the run start faces admission");
        assert_eq!(engine.queue.len(), 1);
    }

    #[test]
    fn stall() {
        let t = t0();
        // "The fixed check order": a request blocked by a running top turn
        // AND a failing admission reports top_throttle, not the admission.
        let mut engine = eng(1);
        add(&mut engine, "holder", Class::Normal);
        lease::dispatch_turn(&mut engine, 0, "holder", t);
        lease::hold_for_tools(&mut engine, 0, t, 600.0, 600.0); // not stealable-short
        add(&mut engine, "q", Class::Low);
        engine.queue.push_back(run_start(req("q", t)));
        let mut sink = VecSink::default();
        let out = run(&mut engine, &mut ThrottleAll, t, &mut sink);
        assert_eq!(stall_codes(&out), vec![("q", "top_throttle")]);
        assert_eq!(sink.stalls.len(), 1, "exactly one reason, the first failing check");

        // engine_unavailable still comes first: it precedes everything.
        let mut engine = eng(0);
        engine.queue.push_back(req("q", t));
        let mut sink = VecSink::default();
        let out = run(&mut engine, &mut ThrottleAll, t, &mut sink);
        assert_eq!(stall_codes(&out), vec![("q", "engine_unavailable")]);

        // "One reason with numbers": a denied run start carries the load
        // signals with the code.
        let mut engine = eng(1);
        add(&mut engine, "holder", Class::Normal);
        lease::dispatch_turn(&mut engine, 0, "holder", t);
        add(&mut engine, "q", Class::Low);
        let mut q = run_start(req("q", t));
        q.fairness_group = "default".to_string();
        engine.queue.push_back(q);
        let mut sink = VecSink::default();
        let out = run(&mut engine, &mut DenyLowRunStart, t, &mut sink);
        assert_eq!(stall_codes(&out), vec![("q", "load_high")]);
        let labels: Vec<&str> = out.stalls[0].1.nums.iter().map(|(l, _)| *l).collect();
        assert!(labels.contains(&"B"), "load numbers travel with the reason: {labels:?}");
        assert!(labels.contains(&"L_short"));
        // A normal run start is not touched by the low admission.
        let mut engine = eng(1);
        add(&mut engine, "holder", Class::Normal);
        lease::dispatch_turn(&mut engine, 0, "holder", t);
        let free = eng(1);
        let _ = free;
        add(&mut engine, "n", Class::Normal);
        engine.queue.push_back(run_start(req("n", t)));
        let mut engine = eng(2);
        add(&mut engine, "holder", Class::Normal);
        lease::dispatch_turn(&mut engine, 0, "holder", t);
        add(&mut engine, "n", Class::Normal);
        engine.queue.push_back(run_start(req("n", t)));
        let mut sink = VecSink::default();
        let out = run(&mut engine, &mut DenyLowRunStart, t, &mut sink);
        assert_eq!(out.dispatched, vec![("n".to_string(), 1)], "admission gates yielding classes only");

        // The prefill gate keeps its later codes: a blocked prefill waits
        // with prefill_gate, its slot assignment untouched.
        let mut engine = eng(2);
        add(&mut engine, "owner", Class::Normal);
        lease::dispatch_turn(&mut engine, 0, "owner", t);
        add(&mut engine, "q", Class::Normal);
        engine.queue.push_back(req("q", t));
        let mut sink = VecSink::default();
        let out = run(&mut engine, &mut GateBlock, t, &mut sink);
        assert!(out.dispatched.is_empty(), "a gated prefill does not dispatch");
        assert_eq!(stall_codes(&out), vec![("q", "prefill_gate")]);
        assert_eq!(engine.slots[1].state, LeaseState::Free);

        // Every code of the spec's fixed order exists, in order.
        let want = [
            "engine_unavailable",
            "top_throttle",
            "load_high",
            "higher_active",
            "cold_prefill_too_long",
            "kv_headroom",
            "no_slot",
            "slot_held_for_return",
            "slot_parked",
            "eviction_budget",
            "victim_immune",
            "waiting_turn_end",
            "prefill_gate_top",
            "prefill_gate",
            "queued_behind",
        ];
        let have = [
            StallReason::EngineUnavailable,
            StallReason::TopThrottle,
            StallReason::LoadHigh,
            StallReason::HigherActive,
            StallReason::ColdPrefillTooLong,
            StallReason::KvHeadroom,
            StallReason::NoSlot,
            StallReason::SlotHeldForReturn,
            StallReason::SlotParked,
            StallReason::EvictionBudget,
            StallReason::VictimImmune,
            StallReason::WaitingTurnEnd,
            StallReason::PrefillGateTop,
            StallReason::PrefillGate,
            StallReason::QueuedBehind,
        ];
        let codes: Vec<&str> = have.iter().map(|r| r.code()).collect();
        assert_eq!(codes, want);
        assert!(have.iter().all(|r| !r.label().is_empty()));
    }

    #[test]
    fn boost_after_four_hours_since_run() {
        let t = t0();
        // The boost clock runs since the session's LAST RUN started: a low
        // session whose last run began 5 h ago earns its one normal run when
        // a run start queues, and the run carries the boost.
        let mut engine = eng(2);
        add(&mut engine, "lo", Class::Low);
        // The session's first request starts this (the boostable) run; the
        // clock below stands for the PREVIOUS run's start.
        engine.sessions.get_mut("lo").unwrap().note_request(t, 0.0, false);
        engine.sessions.get_mut("lo").unwrap().last_run_start =
            Some(at(t, 0) - Duration::from_secs(5 * 3600));
        let mut q = run_start(req("lo", t));
        apply_starvation_boost(&mut engine, &mut q, Class::Low, t);
        assert!(q.boosted, "starved by the run clock");
        assert!(
            engine.sessions["lo"].run.as_ref().is_some_and(|r| r.boosted),
            "the boost is stored on the run"
        );
        assert_eq!(engine.sessions["lo"].class, Class::Low, "the label stays low");
    }

    #[test]
    fn queue_time_alone_never_boosts() {
        let t = t0();
        // Two hours waiting in the queue is not starvation: the session ran
        // an hour ago, so the run stays low and keeps its give-up behavior.
        // A session with no finished run has no clock and is never boosted.
        let mut engine = eng(2);
        add(&mut engine, "lo", Class::Low);
        engine.sessions.get_mut("lo").unwrap().note_request(t, 0.0, false);
        engine.sessions.get_mut("lo").unwrap().last_run_start =
            Some(t - Duration::from_secs(3600));
        let mut q = run_start(req("lo", t - Duration::from_secs(7200)));
        apply_starvation_boost(&mut engine, &mut q, Class::Low, t);
        assert!(!q.boosted, "queue age does not boost");
        let mut fresh = run_start(req("lo", t));
        engine.sessions.get_mut("lo").unwrap().last_run_start = None;
        apply_starvation_boost(&mut engine, &mut fresh, Class::Low, t);
        assert!(!fresh.boosted, "a first run is not boosted");
    }

    #[test]
    fn steal_test_uses_measured_rate() {
        // Task 2.2: the steal test costs the victim's re-prefill at the
        // engine's prefill rate. A slow measured rate makes the 5k-token
        // re-prefill (50 s) outgrow the hold's 30 s predicted return — the
        // lease stands. The seed rate (1000) reads 5 s, and the steal passes.
        struct RateHooks(f64);
        impl PassHooks for RateHooks {
            fn prefill_rate(&self) -> f64 {
                self.0
            }
        }
        let t = t0();
        let build = || {
            let s = crate::scheduler::config::SchedulerSettings {
                k_same: 5,
                min_steal_s: 1,
                ..Default::default()
            };
            let mut engine = Engine::new("http://e", 1, &s);
            add(&mut engine, "v", Class::Normal);
            add(&mut engine, "n", Class::Normal);
            lease::dispatch_turn(&mut engine, 0, "v", t);
            lease::hold_for_tools(&mut engine, 0, t, 600.0, 30.0);
            engine.sessions.get_mut("v").unwrap().ctx_tokens = 5_000;
            engine.queue.push_back(req("n", t));
            engine
        };
        // Measured slow rate: 5000 / 100 = 50 s stall > the 30 s hold back.
        let mut engine = build();
        let mut sink = VecSink::default();
        run(&mut engine, &mut RateHooks(100.0), t, &mut sink);
        assert!(sink.dispatched.is_empty(), "a slow rate protects the hold: {sink:?}");
        assert_eq!(sink.stalls.first().map(|(_, c)| c.as_str()), Some("slot_held_for_return"));
        // Seed rate: 5000 / 1000 = 5 s; 5·5 + 1 < 30, so the steal fires.
        let mut engine = build();
        let mut sink = VecSink::default();
        run(&mut engine, &mut RateHooks(1000.0), t, &mut sink);
        assert_eq!(sink.dispatched, vec![("n".to_string(), 0)], "the steal used the rate");
    }

    #[test]
    fn ranking_uses_decision_level() {
        // Task 2.5: the rank key's level term is the run's stored decision,
        // not the class field — a decision above `top`'s table ranks ahead
        // of a `top` request; the bare class cannot do that.
        let s = crate::scheduler::config::SchedulerSettings::default();
        use crate::scheduler::policy::PriorityPolicy;
        let mut engine = eng(4);
        add(&mut engine, "t", Class::Top);
        add(&mut engine, "v", Class::Normal);
        let policy = crate::scheduler::policy::DefaultPolicy::new(&s);
        let mut d =
            policy.decide(&crate::scheduler::policy::PolicyContext::for_class(Class::Normal));
        d.level = 450; // a tenant tier between `high` and `top`
        let mut run = crate::scheduler::engine::Run::new(t0(), 0.0, false);
        run.decision = Some(d);
        engine.sessions.get_mut("v").unwrap().run = Some(run);
        let now = t0();
        let mut ledger = FairnessLedger::new();
        let v = rank_key(&mut ledger, &engine, &req("v", now), now).0;
        let t = rank_key(&mut ledger, &engine, &req("t", now), now).0;
        assert!(
            v < t,
            "the VIP decision ranks ahead of the bare `top` class: {v} vs {t}"
        );
    }
}
