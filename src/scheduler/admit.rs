//! `low`/`background` admission, the queue starvation boost and eviction
//! marking (spec `slot-leases`: "Low and background admission", "KV headroom
//! margin", "Eviction conditions, victim and resume"; tasks 6.1–6.2).
//!
//! Admission is checked ONLY at run start, and only for the yielding classes:
//! `high` and `top` never wait for the engine, and a `normal` run starts
//! freely. The rules apply in this order, and the first failing one is the
//! stall reason (its numbers travel with the verdict):
//!
//! 1. **Load rule** — `low` needs B ≤ H, L_short < S/2 and L_long(τ) < S/2;
//!    `background` needs no `normal`-or-higher turn ACTIVE, B ≤ H and both
//!    averages < S/4 (`H = floor(S/2)`). The one-slot engine falls out of this
//!    directly: `H = 0`, so `low` needs the engine empty and below half busy.
//! 2. **Cold-prefill cap** — a cold start whose uncached prompt exceeds
//!    `prefill_rate × class bound` waits with `cold_prefill_too_long`.
//!    `background` uses `background_prefill_max_stall_s`; `low` uses
//!    `low_prefill_max_stall_s` and only while normal-or-higher work is ACTIVE.
//! 3. **KV rule** — the request's own reservation (cold: context plus
//!    `max_tokens`; warm: its expected growth) must fit the headroom measured
//!    from `/cache` (positions − used, never the `kv_cache_usage` gauge) minus
//!    the class margin `max(floor, (1 + slack) × Σ expected growth of warm
//!    normal-or-higher sessions)`. When it does not fit, the LRU model names
//!    the conversations that would be forgotten to make the room, and the run
//!    is admitted only if this class may forget every one of them: `low` may
//!    forget `low`/`background`, `background` only `background`. Fallback mode
//!    (no KV telemetry) skips this rule. `X-No-Kv-Guard` skips it for its own
//!    request, and nothing else.
//!
//! A decision with `bypass_admission` skips the load and KV rules.
//!
//! Admission runs at a run start and at the resumption of an evicted run. A
//! starved `low` boosted for its run counts as `normal` and passes
//! ([`crate::scheduler::pass::apply_starvation_boost`]).
//!
//! **Eviction marking** ([`mark_evictions`]): a contender is a queued
//! `normal`-or-higher request WITHOUT a lease that finds no `FREE` slot and no
//! `PARKED` lease it may take. Each one costs one yielding victim of a lower
//! level; `background` additionally gives slots back on compute contention
//! (normal-or-higher turns ACTIVE and B_act > H). Victims go lowest level
//! first, then tool wait, smallest context, latest run start; when fewer are
//! evictable than needed, as many as available go. A HELD victim sits at a turn
//! boundary and is evicted at once, an ACTIVE one at the end of its turn, and
//! the anti-thrash budget (`max_evictions_per_10min`) caps the whole exercise.
//! Steal immunity does NOT exempt an eviction.

use std::time::Instant;

use crate::scheduler::engine::{Class, Engine, LeaseState};
use crate::scheduler::lease;
use crate::scheduler::policy;
use crate::scheduler::pass::{Admit, PassHooks, QueuedRequest, StallReason};

/// One conversation the cache model believes warm, as the KV rule sees it.
#[derive(Clone, Debug)]
pub struct WarmPeer {
    /// Session it belongs to.
    pub session: String,
    /// The class it is treated as (`normal` when the engine forgot it: never
    /// assume an unknown conversation may be thrown away).
    pub class: Class,
    /// KV positions forgetting it would free.
    pub reservation: u64,
}

/// The engine-wide KV and rate readings admission runs on — everything that
/// lives in telemetry and the warm estimate rather than in [`Engine`]. The
/// dispatcher refreshes it from `EngineTelemetry` and the cache model before
/// each pass; warmth itself (`req.warm`) is resolved per `kv_mode` there
/// (shared pool: anywhere; slot-bound: only on its own slot).
#[derive(Clone, Debug)]
pub struct AdmissionView {
    /// Fallback mode (no `/cache`): the KV rules pass.
    pub fallback: bool,
    /// Telemetry headroom is tight (stale counters or the pool is waiting for
    /// room): treat the KV rules as failing.
    pub headroom_tight: bool,
    /// Engine free KV percent, when measured. Display only — the admission
    /// rule reads [`Self::kv_headroom_tokens`], not this gauge.
    pub kv_free_pct: Option<f64>,
    /// KV headroom in tokens from `/cache` (pool positions − used); `None`
    /// when the pool counters are missing (the KV rules then skip).
    pub kv_headroom_tokens: Option<u64>,
    /// KV capacity in tokens (0 = unknown → the reservation rule skips).
    pub capacity_tokens: u64,
    /// Σ expected growth of the warm `normal`-or-higher conversations the
    /// margin must protect (tokens).
    pub warm_growth_high: f64,
    /// The warm conversations in the order the LRU model forgets them (least
    /// recently used first).
    pub warm: Vec<WarmPeer>,
    /// Measured prefill rate, tokens/s (seeded until measured).
    pub prefill_tok_s: f64,
}

impl AdmissionView {
    /// A fallback engine: KV rules pass, the seeded prefill rate stands in.
    pub fn fallback(prefill_tok_s: f64) -> Self {
        AdmissionView {
            fallback: true,
            headroom_tight: false,
            kv_free_pct: None,
            kv_headroom_tokens: None,
            capacity_tokens: 0,
            warm_growth_high: 0.0,
            warm: Vec::new(),
            prefill_tok_s,
        }
    }
}

/// The class after the starvation boost: `low` counts as `normal`.
/// `background` is never boosted.
pub fn boosted_class(class: Class, boosted: bool) -> Class {
    if !boosted {
        return class;
    }
    match class {
        Class::Low => Class::Normal,
        other => other,
    }
}

/// `low`/`background` run-start admission (spec "Low and background
/// admission"). Returns [`Admit::Allow`] or [`Admit::Deny`] with the first
/// failing rule's stall code and its numbers. Non-yielding classes always
/// pass: only `low` and `background` run starts face admission (a boosted
/// `low` counts as `normal` and passes too).
pub fn run_start_admission(engine: &Engine, view: &AdmissionView, req: &QueuedRequest) -> Admit {
    let class = engine
        .sessions
        .get(&req.session)
        .map(|s| s.class)
        .unwrap_or(Class::Normal);
    let eff = boosted_class(class, req.boosted);
    if !eff.is_yielding() {
        return Admit::Allow;
    }
    let bypass = decision_bypasses_admission(engine, &req.session);
    if !bypass && let Some(deny) = load_rule(engine, &req.session, eff) {
        return deny;
    }
    if let Some(deny) = cold_prefill_rule(engine, view, req, eff) {
        return deny;
    }
    if !bypass
        && !req.no_kv_guard
        && let Some(deny) = kv_rule(engine, view, req, eff)
    {
        return deny;
    }
    Admit::Allow
}

/// Whether the run's stored policy decision carries `bypass_admission`.
fn decision_bypasses_admission(engine: &Engine, session: &str) -> bool {
    engine
        .sessions
        .get(session)
        .and_then(|s| s.run.as_ref())
        .and_then(|r| r.decision.as_ref())
        .is_some_and(|d| d.capabilities.bypass_admission)
}

/// Rule 3: KV headroom, reservation fit and the LRU escape. `None` = passes.
/// Headroom is measured from `/cache` as positions − used; the
/// `kv_cache_usage` gauge is NOT an admission bound — warm conversations hold
/// their reservations, so it reads high without meaning pressure (PR !82
/// review H4).
fn kv_rule(
    engine: &Engine,
    view: &AdmissionView,
    req: &QueuedRequest,
    eff: Class,
) -> Option<Admit> {
    let s = &engine.settings;
    // Fallback mode and an engine whose `/cache` pool counters are missing
    // skip the KV rules (warm::kv_rule_passes: fallback passes whatever
    // headroom says).
    if view.fallback || view.kv_headroom_tokens.is_none() || view.capacity_tokens == 0 {
        return None;
    }
    if view.headroom_tight {
        return Some(Admit::Deny(
            StallReason::KvHeadroom,
            vec![("headroom", "stale or waiting for room".to_string())],
        ));
    }
    let cap = view.capacity_tokens as f64;
    let headroom = view.kv_headroom_tokens.unwrap_or(0) as f64;
    let reserve = req.reserve_tokens as f64;
    let room_pct = ((headroom - reserve) / cap * 100.0).max(0.0);
    // The per-class margin: max(floor, (1 + slack) × Σ expected growth of
    // warm normal-or-higher sessions).
    let (floor, slack) = match eff {
        Class::Background => (
            s.kv_margin_floor.background as f64,
            s.kv_margin_slack.background,
        ),
        _ => (s.kv_margin_floor.low as f64, s.kv_margin_slack.low),
    };
    let margin = floor.max((1.0 + slack) * view.warm_growth_high);
    let margin_pct = margin / cap * 100.0;
    if headroom - reserve >= margin {
        return None;
    }
    // The LRU escape: the model forgets its oldest conversations until the
    // reservation and the margin fit, and every one of them must be one this
    // class may forget (spec "KV headroom margin"). Forgetting them all may
    // still not cover the margin (a pool smaller than the class floor): the run
    // is admitted then too, since nothing it must protect is left. With nothing
    // warm to forget there is no room to be made and the margin stands.
    let mut deficit = reserve + margin - headroom;
    let mut forget: Vec<Class> = Vec::new();
    for peer in view.warm.iter().filter(|p| p.session != req.session) {
        if deficit <= 0.0 {
            break;
        }
        forget.push(peer.class);
        deficit -= peer.reservation as f64;
    }
    let may_forget = |v: Class| match eff {
        Class::Background => v == Class::Background,
        _ => v == Class::Background || v == Class::Low,
    };
    if !forget.is_empty() && forget.iter().all(|c| may_forget(*c)) {
        return None;
    }
    Some(Admit::Deny(
        StallReason::KvHeadroom,
        vec![
            ("room_pct", format!("{room_pct:.1}")),
            ("margin_pct", format!("{margin_pct:.1}")),
            ("need_tokens", req.reserve_tokens.to_string()),
            ("free_after_margin", format!("{:.0}", (headroom - margin).max(0.0))),
            (
                "would_forget",
                forget
                    .iter()
                    .map(|c| c.label())
                    .collect::<Vec<_>>()
                    .join(","),
            ),
        ],
    ))
}

/// Rule 1: the load rule — the whole spec rule, no rescue and no extra
/// targets: `low` — B ≤ H, L_short < S/2, L_long(τ) < S/2; `background` — no
/// `normal`-or-higher turn ACTIVE, B ≤ H and both averages < S/4. `None` =
/// passes.
fn load_rule(engine: &Engine, session: &str, eff: Class) -> Option<Admit> {
    let sess = engine.sessions.get(session);
    let is_bg = eff == Class::Background;
    // `background` never starts while normal-or-higher work is ACTIVE
    // (spec scenario "Busy engine shuts background out").
    if is_bg && engine.b_hi() > 0 {
        return Some(Admit::Deny(
            StallReason::HigherActive,
            load_nums(engine, sess, eff),
        ));
    }
    let tau = tau_for(engine, sess, eff);
    let cap = if is_bg {
        engine.s() as f64 / 4.0
    } else {
        engine.s() as f64 / 2.0
    };
    let over_b = engine.b() > engine.h();
    let over_l = engine.l_short() >= cap || engine.l_long(tau) >= cap;
    if !over_b && !over_l {
        return None;
    }
    Some(Admit::Deny(
        StallReason::LoadHigh,
        load_nums(engine, sess, eff),
    ))
}

/// The τ to read `L_long` at: the run's stored τ, else the class choice from
/// the session's typical run.
fn tau_for(engine: &Engine, sess: Option<&crate::scheduler::engine::Session>, eff: Class) -> f64 {
    match sess.and_then(|x| x.run.as_ref()).map(|r| r.tau_s) {
        Some(t) if t > 0.0 => t,
        _ => engine.select_tau(eff, sess.map(|x| x.typical_run_s()).unwrap_or(0.0)),
    }
}

/// The tooltip numbers a load reason carries: B, H, both averages, the class
/// cap and S (spec "One reason with numbers").
fn load_nums(
    engine: &Engine,
    sess: Option<&crate::scheduler::engine::Session>,
    eff: Class,
) -> Vec<(&'static str, String)> {
    let tau = tau_for(engine, sess, eff);
    let cap = if eff == Class::Background {
        engine.s() as f64 / 4.0
    } else {
        engine.s() as f64 / 2.0
    };
    vec![
        ("B", engine.b().to_string()),
        ("H", engine.h().to_string()),
        ("L_short", format!("{:.2}", engine.l_short())),
        ("L_long_tau", format!("{:.2}", engine.l_long(tau))),
        ("cap", format!("{cap:.2}")),
        ("S", engine.s().to_string()),
    ]
}

/// Rule 2: the cold-prefill cap. `None` = passes.
fn cold_prefill_rule(
    engine: &Engine,
    view: &AdmissionView,
    req: &QueuedRequest,
    eff: Class,
) -> Option<Admit> {
    if req.warm {
        return None;
    }
    let s = &engine.settings;
    let bound_s: Option<u64> = match eff {
        Class::Background => Some(s.background_prefill_max_stall_s),
        // `low`: bound only while normal-or-higher work is ACTIVE (the spec's
        // waived-cold condition).
        _ if engine.b_hi() == 0 => None,
        _ => Some(s.low_prefill_max_stall_s),
    };
    let bound = bound_s?;
    let cap_tokens = view.prefill_tok_s * bound as f64;
    if (req.uncached_tokens as f64) <= cap_tokens {
        return None;
    }
    Some(Admit::Deny(
        StallReason::ColdPrefillTooLong,
        vec![
            ("uncached_tokens", req.uncached_tokens.to_string()),
            ("cap_tokens", format!("{cap_tokens:.0}")),
            ("bound_s", bound.to_string()),
            ("prefill_tok_s", format!("{:.0}", view.prefill_tok_s)),
        ],
    ))
}

/// Mark evictions for the queued contenders (spec "Eviction conditions, victim
/// and resume"). One pass of the scheduler runs this before dispatch: every
/// previous mark is cleared first (contention that ended cancels the eviction),
/// then each contender nothing else can serve costs one victim.
///
/// A contender is a queued request that does not yield and is not `top` work
/// (that has its own path), WITHOUT a lease. Takeable `PARKED` leases serve
/// contenders like `FREE` slots do: they cost no eviction and no budget.
pub fn mark_evictions(engine: &mut Engine, now: Instant) {
    for slot in engine.slots.iter_mut() {
        slot.evict_marked = false;
    }
    let mut contenders: Vec<i32> = engine
        .queue
        .iter()
        .filter(|r| {
            engine
                .sessions
                .get(&r.session)
                .is_some_and(|s| s.slot.is_none() && !s.effective_class().is_yielding())
                && !policy::is_top_work(engine, &r.session)
        })
        .map(|r| engine.decision_level(&r.session))
        .collect();
    // Lowest level first: whatever it may take, every higher one may too.
    contenders.sort_unstable();
    let mut open: Vec<&crate::scheduler::engine::Slot> = engine
        .slots
        .iter()
        .filter(|sl| {
            !sl.top_reserved && matches!(sl.state, LeaseState::Free | LeaseState::Parked)
        })
        .collect();
    let unserved: Vec<i32> = contenders
        .into_iter()
        .filter(|level| {
            let pick = open.iter().position(|sl| {
                sl.state == LeaseState::Free || lease::parked_takeable(engine, sl, *level, now)
            });
            match pick {
                Some(i) => {
                    open.swap_remove(i);
                    false
                }
                None => true,
            }
        })
        .collect();
    // Marks + immediate releases may not outspend the eviction budget.
    let mut budget = engine
        .settings
        .max_evictions_per_10min
        .saturating_sub(engine.evictions_in_window(now) as u32) as usize;
    if let Some(level) = unserved.iter().max() {
        let allowed = [Class::Low, Class::Background];
        select_and_evict(engine, now, unserved.len(), &allowed, *level, &mut budget);
    }
    // Compute contention: background gives slots back while normal-or-higher
    // turns crowd the engine past its admission headroom.
    if engine.b_hi() > 0 && engine.b_act() > engine.h() {
        let want = engine.b_act() - engine.h();
        let level = policy::class_level(Class::Normal);
        select_and_evict(engine, now, want, &[Class::Background], level, &mut budget);
    }
}

/// Evict up to `need` victims of the `allowed` classes below `level`, in the
/// spec's victim order: lowest level first, within a level preferring one in a
/// tool wait, then the smallest context, then the latest run start. When fewer
/// are evictable than needed, the evictable ones are still taken. `budget` caps
/// how many this pass may spend. `PARKED` leases are no victims: they are
/// takeable as they are.
fn select_and_evict(
    engine: &mut Engine,
    now: Instant,
    need: usize,
    allowed: &[Class],
    level: i32,
    budget: &mut usize,
) {
    // (slot, level, in tool wait, ctx tokens, run start)
    let mut victims: Vec<(usize, i32, bool, u64, Instant)> = engine
        .slots
        .iter()
        .filter(|sl| sl.state.is_busy() && !sl.evict_marked && !sl.top_reserved)
        .filter_map(|sl| {
            let id = sl.session.as_deref()?;
            let v_level = engine.decision_level(id);
            if !allowed.contains(&engine.effective_class(id)) || v_level >= level {
                return None;
            }
            let run_start = engine
                .sessions
                .get(id)
                .and_then(|s| s.run.as_ref())
                .map(|r| r.started)
                .or(sl.state_since)
                .unwrap_or(now);
            Some((
                sl.index,
                v_level,
                sl.state == LeaseState::Held,
                sl.ctx_tokens,
                run_start,
            ))
        })
        .collect();
    victims.sort_by(|a, b| {
        a.1.cmp(&b.1)
            .then(b.2.cmp(&a.2))
            .then(a.3.cmp(&b.3))
            .then(b.4.cmp(&a.4))
    });
    for (slot, _, held, _, _) in victims.into_iter().take(need) {
        if *budget == 0 {
            break;
        }
        *budget -= 1;
        if held {
            // A tool wait is a turn boundary: the eviction takes effect now.
            if let Some(id) = engine.slots[slot].session.clone() {
                lease::evict_now(engine, slot, &id, now);
            }
        } else {
            // ACTIVE: applied when the turn ends, never mid-generation.
            engine.slots[slot].evict_marked = true;
        }
    }
}

/// The scheduler's admission stage as pass hooks: carries the per-engine KV
/// view, answers `admit_run_start` with [`run_start_admission`] and marks
/// evictions with [`mark_evictions`].
pub struct Admission {
    /// The KV/rate readings admission runs on (refreshed from telemetry).
    pub view: AdmissionView,
}

impl Admission {
    /// Admission with the given view.
    pub fn new(view: AdmissionView) -> Self {
        Admission { view }
    }
}

impl PassHooks for Admission {
    fn mark_evictions(&mut self, engine: &mut Engine, now: Instant) {
        mark_evictions(engine, now);
    }

    fn admit_run_start(
        &self,
        engine: &Engine,
        req: &QueuedRequest,
        _class: Class,
    ) -> Admit {
        run_start_admission(engine, &self.view, req)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scheduler::config::SchedulerSettings;
    use crate::scheduler::engine::LeaseState;
    use crate::scheduler::gate::PrefillGate;
    use crate::scheduler::policy::PriorityPolicy;
    use crate::scheduler::pass::{
        default_stall, schedule, AllowAll, FairnessLedger, Gate, PassSink, Stall,
    };
    use std::time::Duration;

    fn t0() -> Instant {
        Instant::now()
    }
    fn at(base: Instant, secs: u64) -> Instant {
        base + Duration::from_secs(secs)
    }
    fn eng(n: usize) -> Engine {
        Engine::new("http://e", n, &SchedulerSettings::default())
    }
    fn add(engine: &mut Engine, id: &str, class: Class) {
        engine.session_mut(id, class);
    }
    /// A yielding run start: nothing measured beyond arrival, so only the
    /// rule under test can deny it.
    fn qreq(session: &str, arrived: Instant) -> QueuedRequest {
        QueuedRequest {
            session: session.to_string(),
            tenant: session.to_string(),
            fairness_group: "default".to_string(),
            arrived_at: arrived,
            mid_run: false,
            run_start: true,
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
    /// A fallback view: KV rules off, seeded 1000 tok/s prefill.
    fn view() -> AdmissionView {
        AdmissionView::fallback(1000.0)
    }
    /// Warm conversations, the oldest first, 100k tokens each.
    fn peers(classes: &[Class]) -> Vec<WarmPeer> {
        classes
            .iter()
            .enumerate()
            .map(|(i, c)| WarmPeer {
                session: format!("warm{i}"),
                class: *c,
                reservation: 100_000,
            })
            .collect()
    }
    fn code(a: Admit) -> String {
        match a {
            Admit::Allow => "allow".to_string(),
            Admit::Deny(r, _) => r.code().to_string(),
        }
    }
    fn nums(a: &Admit) -> Vec<(&'static str, String)> {
        match a {
            Admit::Deny(_, n) => n.clone(),
            Admit::Allow => Vec::new(),
        }
    }
    fn num(a: &Admit, label: &str) -> String {
        nums(a)
            .into_iter()
            .find(|(l, _)| *l == label)
            .map(|(_, v)| v)
            .unwrap_or_default()
    }
    /// Lease `n` slots to fresh sessions of `class` and settle the load
    /// averages: every signal then reads ≈ n.
    fn busy(engine: &mut Engine, n: usize, class: Class, now: Instant) {
        for i in 0..n {
            let id = format!("{}-busy{}", class.label(), i);
            add(engine, &id, class);
            lease::dispatch_turn(engine, i, &id, now);
        }
        for step in 1..=30u64 {
            engine.note_lease_change(at(now, step * 60));
        }
    }
    /// Park a class' lease on a slot (run ended, parked at `now`).
    fn parked(engine: &mut Engine, slot: usize, id: &str, class: Class, now: Instant) {
        add(engine, id, class);
        lease::dispatch_turn(engine, slot, id, now);
        lease::end_run(engine, slot, now);
    }

    /// Lease a slot to a session of `class` and put it in a tool wait.
    fn held(engine: &mut Engine, slot: usize, id: &str, class: Class, now: Instant) {
        add(engine, id, class);
        lease::dispatch_turn(engine, slot, id, now);
        lease::hold_for_tools(engine, slot, now, 600.0, 300.0);
    }

    #[test]
    fn admission() {
        let t = t0();
        // Rule 1, KV headroom from `/cache` (positions − used): the per-class
        // margin floor is 2048 tokens for low, 8192 for background. Headroom
        // 5000 on a 100k pool admits low (5 % room ≥ 2.048 %) and denies
        // background (floor 8.192 %); headroom 1000 denies low too.
        let mut e = eng(4);
        add(&mut e, "lo", Class::Low);
        add(&mut e, "bg", Class::Background);
        let mut v = view();
        v.fallback = false;
        v.capacity_tokens = 100_000;
        v.kv_headroom_tokens = Some(5_000);
        assert_eq!(run_start_admission(&e, &v, &qreq("lo", t)), Admit::Allow);
        let d = run_start_admission(&e, &v, &qreq("bg", t));
        assert_eq!(code(d.clone()), "kv_headroom", "background floor 8192: {d:?}");
        assert_eq!(num(&d, "room_pct"), "5.0");
        assert_eq!(num(&d, "margin_pct"), "8.2");
        v.kv_headroom_tokens = Some(1_000);
        let d = run_start_admission(&e, &v, &qreq("lo", t));
        assert_eq!(code(d.clone()), "kv_headroom");
        assert_eq!(num(&d, "room_pct"), "1.0");

        // X-No-Kv-Guard skips the KV rule, never the cold-prefill cap.
        let mut e = eng(4);
        busy(&mut e, 4, Class::Normal, t);
        add(&mut e, "bg", Class::Background);
        let mut v = view();
        v.fallback = false;
        v.capacity_tokens = 100_000;
        v.kv_headroom_tokens = Some(0);
        v.warm = peers(&[Class::Normal]);
        let mut e = eng(4); // an idle engine: only the KV rule speaks
        add(&mut e, "bg", Class::Background);
        assert_eq!(code(run_start_admission(&e, &v, &qreq("bg", t))), "kv_headroom");
        let mut big = qreq("bg", t);
        big.no_kv_guard = true;
        assert_eq!(run_start_admission(&e, &v, &big), Admit::Allow);
        // It belongs to that request only.
        assert_eq!(code(run_start_admission(&e, &v, &qreq("bg", t))), "kv_headroom");
        big.uncached_tokens = 60_001;
        assert_eq!(
            code(run_start_admission(&e, &v, &big)),
            "cold_prefill_too_long",
            "the header skips the KV rule only"
        );

        // Rule 2, load (the spec rule, no rescue): 4 normal ACTIVE on 4
        // slots — B_act (4) > H (2). `low` reports the load, whoever made it;
        // `higher_active` is background's reason.
        let mut e = eng(4);
        busy(&mut e, 4, Class::Normal, t);
        add(&mut e, "lo", Class::Low);
        let d = run_start_admission(&e, &view(), &qreq("lo", t));
        assert_eq!(code(d.clone()), "load_high");
        assert_eq!(num(&d, "B"), "4");
        assert_eq!(num(&d, "H"), "2");
        assert_eq!(num(&d, "S"), "4");

        // load_high: all-low engine at full occupancy, nothing higher to
        // blame (B (4) > H (2) with no normal-or-higher active).
        let mut e = eng(4);
        busy(&mut e, 4, Class::Low, t);
        add(&mut e, "lo", Class::Low);
        let d = run_start_admission(&e, &view(), &qreq("lo", t));
        assert_eq!(code(d.clone()), "load_high");
        assert_eq!(num(&d, "B"), "4");
        assert_eq!(num(&d, "L_short"), "4.00");

        // Under the bar low passes (1 normal on 8 slots: B ≤ H = 4 and
        // L settles to 1 < S/2).
        let mut e = eng(8);
        busy(&mut e, 1, Class::Normal, t);
        add(&mut e, "lo", Class::Low);
        assert_eq!(run_start_admission(&e, &view(), &qreq("lo", t)), Admit::Allow);

        // There is no rescue: five low on 8 slots read B (5) > H (4) and
        // deny, even with nothing higher on the engine and a short queue.
        let mut e = eng(8);
        busy(&mut e, 5, Class::Low, t);
        add(&mut e, "lo", Class::Low);
        let d = run_start_admission(&e, &view(), &qreq("lo", t));
        assert_eq!(code(d), "load_high");

        // "Busy engine shuts background out": one normal ACTIVE denies a
        // background run with higher_active, however low the load reads.
        let mut e = eng(8);
        busy(&mut e, 1, Class::Normal, t);
        add(&mut e, "bg", Class::Background);
        let d = run_start_admission(&e, &view(), &qreq("bg", t));
        assert_eq!(code(d), "higher_active");
        // Background keeps its own S/4 bar among background holds (spec:
        // both averages < S/4 = 2): one hold passes, five deny load_high.
        let mut e = eng(8);
        busy(&mut e, 1, Class::Background, t);
        add(&mut e, "bg", Class::Background);
        assert_eq!(run_start_admission(&e, &view(), &qreq("bg", t)), Admit::Allow);
        let mut e = eng(8);
        busy(&mut e, 5, Class::Background, t);
        add(&mut e, "bg", Class::Background);
        assert_eq!(code(run_start_admission(&e, &view(), &qreq("bg", t))), "load_high");
        // Background has no rescue either: three busy turns plus three
        // tool-wait holds read B = 6 > H = 4 and deny; the same picture with
        // a normal lease stays denied the same way.
        let mut e = eng(8);
        busy(&mut e, 3, Class::Background, t);
        for i in 0..3 {
            lease::hold_for_tools(&mut e, i, at(t, 30 * 60), 600.0, 600.0);
        }
        add(&mut e, "bg", Class::Background);
        assert_eq!(
            code(run_start_admission(&e, &view(), &qreq("bg", t))),
            "load_high",
            "B (6) > H (4): no rescue"
        );
        add(&mut e, "nl", Class::Normal);
        let tw = at(t, 30 * 60);
        lease::release_slot(&mut e, 0, tw); // drop the first background hold
        lease::dispatch_turn(&mut e, 0, "nl", tw);
        lease::hold_for_tools(&mut e, 0, tw, 600.0, 600.0); // normal HELD
        e.note_lease_change(at(t, 31 * 60));
        assert_eq!(
            code(run_start_admission(&e, &view(), &qreq("bg", t))),
            "load_high",
            "the same picture with a normal lease stays denied"
        );

        // "One-slot engine": H = 0 — low needs the engine empty.
        let mut e = eng(1);
        add(&mut e, "lo", Class::Low);
        assert_eq!(run_start_admission(&e, &view(), &qreq("lo", t)), Admit::Allow);
        busy(&mut e, 1, Class::Low, t);
        let d = run_start_admission(&e, &view(), &qreq("lo", t));
        assert_eq!(code(d), "load_high", "one busy slot already fills H = 0");

        // Rule 3, cold prefill cap: background bound 60 s × 1000 tok/s.
        let mut e = eng(4);
        add(&mut e, "bg", Class::Background);
        let mut r = qreq("bg", t);
        r.uncached_tokens = 60_001;
        assert_eq!(code(run_start_admission(&e, &view(), &r)), "cold_prefill_too_long");
        r.uncached_tokens = 59_999;
        assert_eq!(run_start_admission(&e, &view(), &r), Admit::Allow);
        r.uncached_tokens = 60_001;
        r.warm = true;
        assert_eq!(run_start_admission(&e, &view(), &r), Admit::Allow, "warm needs no cap");
        // `low`: waived while no normal-or-higher turn is ACTIVE.
        let mut e = eng(4);
        add(&mut e, "lo", Class::Low);
        let mut r = qreq("lo", t);
        r.uncached_tokens = 500_000;
        assert_eq!(run_start_admission(&e, &view(), &r), Admit::Allow, "low bound waived here");
        let mut e = eng(8);
        busy(&mut e, 1, Class::Normal, t);
        add(&mut e, "lo", Class::Low);
        let mut r = qreq("lo", t);
        r.uncached_tokens = 6_000;
        let d = run_start_admission(&e, &view(), &r);
        assert_eq!(code(d.clone()), "cold_prefill_too_long");
        assert_eq!(num(&d, "cap_tokens"), "5000", "low bound 5 s × 1000 tok/s");
        r.warm = true;
        assert_eq!(run_start_admission(&e, &view(), &r), Admit::Allow);

        // Classes above the yielding bar never wait.
        let mut e = eng(4);
        busy(&mut e, 4, Class::Normal, t);
        for (id, class) in [("n", Class::Normal), ("h", Class::High), ("p", Class::Top)] {
            add(&mut e, id, class);
            assert_eq!(run_start_admission(&e, &view(), &qreq(id, t)), Admit::Allow);
        }
    }

    #[test]
    fn margin() {
        let t = t0();
        let mut e = eng(4);
        add(&mut e, "lo", Class::Low);
        add(&mut e, "bg", Class::Background);
        let mut v = view();
        v.fallback = false;
        v.capacity_tokens = 100_000;
        v.kv_headroom_tokens = Some(60_000);
        // Room after the reservation is (60k − 48k)/100k = 12 %; the low
        // margin is the floor 2048 tokens (2.048 %) → passes.
        let mut warm = qreq("lo", t);
        warm.warm = true;
        warm.reserve_tokens = 48_000;
        assert_eq!(run_start_admission(&e, &v, &warm), Admit::Allow);
        // "Margin protects warm normal growth": Σ growth 60k → slack 0.25
        // lifts the margin to 75 % over 12 % of room, and the model would
        // forget a normal conversation.
        v.warm_growth_high = 60_000.0;
        v.warm = peers(&[Class::Normal]);
        let d = run_start_admission(&e, &v, &warm);
        assert_eq!(code(d.clone()), "kv_headroom");
        assert_eq!(num(&d, "room_pct"), "12.0");
        assert_eq!(num(&d, "margin_pct"), "75.0");
        assert_eq!(num(&d, "would_forget"), "normal");
        // LRU escape: low may forget low/background conversations.
        v.warm = peers(&[Class::Background, Class::Low]);
        assert_eq!(run_start_admission(&e, &v, &warm), Admit::Allow);
        // Background may forget only background.
        v.warm = peers(&[Class::Low]);
        let mut bgr = qreq("bg", t);
        bgr.warm = true;
        bgr.reserve_tokens = 48_000;
        assert_eq!(code(run_start_admission(&e, &v, &bgr)), "kv_headroom");
        v.warm = peers(&[Class::Background]);
        assert_eq!(run_start_admission(&e, &v, &bgr), Admit::Allow);
        // A pool smaller than the class floor does not lock the class out when
        // everything warm is its own to forget; one normal conversation does.
        let mut small = v.clone();
        small.capacity_tokens = 4_000;
        small.kv_headroom_tokens = Some(500);
        small.warm_growth_high = 0.0;
        small.warm = peers(&[Class::Background]);
        small.warm[0].reservation = 2_000;
        let mut r = qreq("bg", t);
        r.reserve_tokens = 1_000;
        assert_eq!(run_start_admission(&e, &small, &r), Admit::Allow);
        small.warm.push(WarmPeer {
            session: "n".to_string(),
            class: Class::Normal,
            reservation: 1_000,
        });
        assert_eq!(code(run_start_admission(&e, &small, &r)), "kv_headroom");
        // The floor covers tiny growth: max(2048, 1.25 × 1000).
        v.warm_growth_high = 1_000.0;
        v.warm = Vec::new();
        assert_eq!(run_start_admission(&e, &v, &warm), Admit::Allow);

        // A fat reservation eats the room regardless of warmth: ctx 85k +
        // max 8k leaves (60k − 93k) → 0 % room, under the floor margin.
        let mut cold = qreq("lo", t);
        cold.reserve_tokens = 93_000;
        v.warm_growth_high = 0.0;
        v.warm = peers(&[Class::Normal]);
        let d = run_start_admission(&e, &v, &cold);
        assert_eq!(code(d.clone()), "kv_headroom", "room 0 % under the floor margin");
        assert_eq!(num(&d, "room_pct"), "0.0");
        v.warm = peers(&[Class::Background]);
        assert_eq!(run_start_admission(&e, &v, &cold), Admit::Allow);
        // Background's margin is max(8192, 1.5 × 40k) = 60 % of the pool:
        // 12 % room does not fit; with no growth its floor (8.2 %) fits.
        let mut bgr = qreq("bg", t);
        bgr.reserve_tokens = 48_000;
        v.warm = peers(&[Class::Normal]);
        v.warm_growth_high = 40_000.0;
        assert_eq!(code(run_start_admission(&e, &v, &bgr)), "kv_headroom");
        v.warm_growth_high = 0.0;
        assert_eq!(run_start_admission(&e, &v, &bgr), Admit::Allow);

        // Tight headroom denies outright; stale counters are treated as tight.
        v.headroom_tight = true;
        assert_eq!(code(run_start_admission(&e, &v, &qreq("lo", t))), "kv_headroom");
        // Fallback mode skips every KV rule, tight readings included.
        let fb = AdmissionView { headroom_tight: true, ..view() };
        assert_eq!(run_start_admission(&e, &fb, &qreq("lo", t)), Admit::Allow);
    }

    /// Queue a mid-run contender request (no run start: admission stays out).
    fn contender(engine: &mut Engine, id: &str, class: Class, now: Instant) {
        add(engine, id, class);
        let mut r = qreq(id, now);
        r.run_start = false;
        r.mid_run = true;
        engine.queue.push_back(r);
    }
    fn marked(engine: &Engine) -> Vec<usize> {
        engine
            .slots
            .iter()
            .filter(|s| s.evict_marked)
            .map(|s| s.index)
            .collect()
    }

    #[test]
    fn evict() {
        let t = t0();
        let held_at = |e: &Engine, i: usize| e.slots[i].state == LeaseState::Held;
        // "Exactly one victim per contender": a third normal on an engine with
        // 2 normal and 2 low in tool waits evicts exactly one low, at once.
        let mut e = eng(4);
        busy(&mut e, 2, Class::Normal, t);
        held(&mut e, 2, "l0", Class::Low, t);
        held(&mut e, 3, "l1", Class::Low, t);
        contender(&mut e, "n3", Class::Normal, t);
        mark_evictions(&mut e, t);
        assert_eq!(e.slots[2].state, LeaseState::Free, "a tool wait is a boundary");
        assert!(held_at(&e, 3), "one victim for one contender");
        assert_eq!(e.slots[2].resident.as_deref(), Some("l0"), "the cache stays resident");
        assert!(e.sessions["l0"].resume_pending && e.sessions["l0"].slot.is_none());
        assert_eq!(e.evictions_in_window(t), 1, "the budget paid for it");

        // A takeable park serves the contender as it is: no victim, no budget.
        let mut e = eng(2);
        parked(&mut e, 0, "bg", Class::Background, t);
        held(&mut e, 1, "l", Class::Low, t);
        contender(&mut e, "n1", Class::Normal, t);
        mark_evictions(&mut e, t);
        assert_eq!(e.slots[0].state, LeaseState::Parked);
        assert!(held_at(&e, 1));
        assert_eq!(e.evictions_in_window(t), 0);
        // Inside its grace too: a lower level may be taken over.
        let mut e = eng(1);
        e.settings.park_grace_s.background = 600;
        parked(&mut e, 0, "bg", Class::Background, t);
        contender(&mut e, "n1", Class::Normal, t);
        mark_evictions(&mut e, t);
        assert_eq!(e.evictions_in_window(t), 0);
        // One park serves one contender; the second still needs a victim.
        let mut e = eng(2);
        parked(&mut e, 0, "bg", Class::Background, t);
        held(&mut e, 1, "l", Class::Low, t);
        contender(&mut e, "n1", Class::Normal, t);
        contender(&mut e, "n2", Class::Normal, t);
        mark_evictions(&mut e, t);
        assert_eq!(e.slots[1].state, LeaseState::Free);

        // "Victims include background under traffic": lowest level first.
        let mut e = eng(2);
        held(&mut e, 0, "l", Class::Low, t);
        held(&mut e, 1, "bg", Class::Background, t);
        contender(&mut e, "n1", Class::Normal, t);
        mark_evictions(&mut e, t);
        assert_eq!(e.slots[1].state, LeaseState::Free, "lowest class first");
        assert!(held_at(&e, 0), "one victim per contender");

        // low and background contenders never evict anything.
        for (contending, victim) in [
            (Class::Low, Class::Low),
            (Class::Background, Class::Low),
            (Class::Background, Class::Background),
        ] {
            let mut e = eng(1);
            held(&mut e, 0, "v", victim, t);
            contender(&mut e, "c", contending, t);
            mark_evictions(&mut e, t);
            assert!(held_at(&e, 0), "{contending:?} never evicts {victim:?}");
        }

        // The eviction budget closes the exercise: 3 in 10 min, no more.
        let mut e = eng(1);
        held(&mut e, 0, "bg", Class::Background, t);
        contender(&mut e, "n1", Class::Normal, t);
        for _ in 0..3 {
            e.spend_eviction(t);
        }
        mark_evictions(&mut e, t);
        assert!(held_at(&e, 0), "budget spent: they wait");

        // Steal immunity does NOT exempt an eviction ("Immunity covers steal
        // only"): the immune low is still a cheap victim.
        let mut e = eng(1);
        busy(&mut e, 1, Class::Low, t);
        e.sessions.values_mut().for_each(|s| s.immune_until = Some(at(t, 3600)));
        contender(&mut e, "n1", Class::Normal, t);
        mark_evictions(&mut e, t);
        assert_eq!(marked(&e), vec![0], "immunity guards steal, not eviction");

        // A boosted low is protected as `normal` until its run ends.
        let mut e = eng(1);
        add(&mut e, "lo", Class::Low);
        e.sessions.get_mut("lo").unwrap().note_request(t, 0.0, false);
        lease::dispatch_turn(&mut e, 0, "lo", t);
        contender(&mut e, "n1", Class::Normal, t);
        e.sessions.get_mut("lo").unwrap().run.as_mut().unwrap().boosted = true;
        mark_evictions(&mut e, t);
        assert!(marked(&e).is_empty(), "boosted low is no victim");
        e.sessions.get_mut("lo").unwrap().run.as_mut().unwrap().boosted = false;
        mark_evictions(&mut e, t);
        assert_eq!(marked(&e), vec![0]);

        // Fewer evictable than needed → evict what is evictable, never none.
        let mut e = eng(1);
        busy(&mut e, 1, Class::Low, t);
        contender(&mut e, "n1", Class::Normal, t);
        contender(&mut e, "n2", Class::Normal, t);
        mark_evictions(&mut e, t);
        assert_eq!(marked(&e), vec![0], "2 contenders, 1 evictable: the victim goes");
        // ... and a freed contention clears previous marks.
        e.queue.clear();
        mark_evictions(&mut e, t);
        assert!(marked(&e).is_empty(), "cleared conditions cancel eviction");

        // Free capacity serves contenders first — no eviction needed.
        let mut e = eng(3);
        held(&mut e, 0, "bg", Class::Background, t);
        contender(&mut e, "n1", Class::Normal, t);
        mark_evictions(&mut e, t);
        assert!(held_at(&e, 0), "two free slots cover it");

        // Nothing queued and no compute contention: nothing is evicted.
        let mut e = eng(2);
        busy(&mut e, 1, Class::Normal, t);
        held(&mut e, 1, "l", Class::Low, t);
        mark_evictions(&mut e, t);
        assert!(held_at(&e, 1), "nothing is queued");
    }

    #[test]
    fn evict_boost() {
        let t = t0();
        // "`background` is never boosted": the flag changes nothing for it.
        let mut e = eng(8);
        busy(&mut e, 1, Class::Normal, t);
        add(&mut e, "bg", Class::Background);
        assert_eq!(code(run_start_admission(&e, &view(), &qreq("bg", t))), "higher_active");
        let mut r = qreq("bg", t);
        r.boosted = true;
        assert_eq!(code(run_start_admission(&e, &view(), &r)), "higher_active");

        // The pass wires it: a low run start whose last run started past
        // low_boost_after_s is admitted as normal and the gate stops calling
        // it "unboosted"; before that it waits with its own reason.
        let mut engine = eng(8);
        busy(&mut engine, 1, Class::Normal, t);
        add(&mut engine, "lo", Class::Low);
        // The clock sits 30 s short of the 4 h threshold at t + 60.
        engine.sessions.get_mut("lo").unwrap().last_run_start =
            Some(at(t, 60) - Duration::from_secs(14_400 - 30));
        let mut q = qreq("lo", t);
        q.uncached_tokens = 50_000;
        engine.queue.push_back(q);

        struct Hooks {
            adm: Admission,
            gate: PrefillGate,
        }
        impl PassHooks for Hooks {
            fn mark_evictions(&mut self, e: &mut Engine, now: Instant) {
                mark_evictions(e, now);
            }
            fn admit_run_start(&self, e: &Engine, r: &QueuedRequest, c: Class) -> Admit {
                self.adm.admit_run_start(e, r, c)
            }
            fn prefill_gate(&mut self, e: &Engine, r: &QueuedRequest, c: Class) -> Gate {
                self.gate.check(e, r, c, Instant::now(), &default_stall)
            }
        }
        #[derive(Default)]
        struct Sink {
            dispatched: Vec<String>,
            stalls: Vec<(String, String)>,
        }
        impl PassSink for Sink {
            fn dispatch(&mut self, session: &str, _slot: usize) {
                self.dispatched.push(session.to_string());
            }
            fn stall(&mut self, session: &str, stall: Stall) {
                self.stalls.push((session.to_string(), stall.reason.code().to_string()));
            }
        }
        let mut hooks = Hooks {
            adm: Admission::new(view()),
            gate: PrefillGate::new(),
        };
        let mut ledger = FairnessLedger::new();
        let mut sink = Sink::default();
        // 60 s of queueing: the last run is not yet 4 h old — the low
        // cold-prefill bound (5 s × 1000 tok/s) denies the 50k prompt.
        let out = schedule(&mut engine, &mut ledger, &mut hooks, at(t, 60), &mut sink);
        assert_eq!(out.stalls[0].1.reason, StallReason::ColdPrefillTooLong);
        assert_eq!(engine.queue.len(), 1, "waits at its throttle boundary");
        // t + 121: the last run passed the 4 h mark → treated one level
        // higher → admission passes and
        // the gate no longer applies the unboosted bound; the run dispatches
        // while the session stays labelled low.
        let out = schedule(&mut engine, &mut ledger, &mut hooks, at(t, 121), &mut sink);
        assert!(out.stalls.is_empty(), "the boosted run starts");
        assert_eq!(sink.dispatched, vec!["lo".to_string()]);
        assert_eq!(engine.sessions["lo"].class, Class::Low, "label unchanged");
    }

    #[test]
    fn evict_victim_order() {
        let t = t0();
        // Spec "Victim order": lowest class first; within a class prefer the
        // one in a tool wait, then the smallest context, then the latest run
        // start. A single normal contender needs one victim per pass.
        //
        // Tool wait beats a smaller ACTIVE context.
        let mut e = eng(2);
        busy(&mut e, 1, Class::Low, t);
        e.slots[0].ctx_tokens = 10;
        add(&mut e, "held", Class::Low);
        lease::dispatch_turn(&mut e, 1, "held", t);
        lease::hold_for_tools(&mut e, 1, t, 300.0, 600.0);
        e.slots[1].ctx_tokens = 900;
        contender(&mut e, "n1", Class::Normal, t);
        mark_evictions(&mut e, t);
        assert_eq!(e.slots[1].state, LeaseState::Free, "tool wait goes first even at 900 ctx");
        assert!(marked(&e).is_empty());

        // Two tool waits: the smaller context loses.
        let mut e = eng(2);
        for (i, id) in [(0, "big"), (1, "small")].iter() {
            add(&mut e, id, Class::Low);
            lease::dispatch_turn(&mut e, *i, id, t);
            lease::hold_for_tools(&mut e, *i, t, 300.0, 600.0);
        }
        e.slots[0].ctx_tokens = 900;
        e.slots[1].ctx_tokens = 100;
        contender(&mut e, "n1", Class::Normal, t);
        mark_evictions(&mut e, t);
        assert_eq!(e.slots[1].state, LeaseState::Free, "smallest context goes first");
        assert_eq!(e.slots[0].state, LeaseState::Held);

        // Equal state and ctx: the latest run start goes first.
        let mut e = eng(2);
        for (i, id) in [(0, "older"), (1, "newer")].iter() {
            add(&mut e, id, Class::Low);
            lease::dispatch_turn(&mut e, *i, id, t);
        }
        e.slots[0].state_since = Some(t);
        e.slots[1].state_since = Some(at(t, 60));
        contender(&mut e, "n1", Class::Normal, t);
        mark_evictions(&mut e, t);
        assert_eq!(marked(&e), vec![1], "latest run start goes first");
    }

    #[test]
    fn evict_max_queue() {
        let t = t0();
        // "X-Max-Queue-Seconds 429 + skip": a low run start past its bound
        // gets the give-up answer; a boosted one ignores the header (spec
        // "Low boost when starved").
        let mk = |arrived_offset: u64| {
            let mut e = eng(1);
            busy(&mut e, 1, Class::Normal, t);
            add(&mut e, "lo", Class::Low);
            // The run clock passes the 4 h mark at t + 120 — before that the
            // give-up rule owns the request, after it the boost does.
            e.sessions.get_mut("lo").unwrap().last_run_start =
                Some(at(t, 120) - Duration::from_secs(14_400));
            let mut q = qreq("lo", at(t, arrived_offset));
            q.max_queue_s = Some(Duration::from_secs(100));
            e.queue.push_back(q);
            e
        };
        #[derive(Default)]
        struct Sink {
            giveups: Vec<(String, u16)>,
        }
        impl PassSink for Sink {
            fn dispatch(&mut self, _s: &str, _slot: usize) {}
            fn stall(&mut self, _s: &str, _st: Stall) {}
            fn give_up(&mut self, session: &str, status: u16, _n: Vec<(&'static str, String)>) {
                self.giveups.push((session.to_string(), status));
            }
        }
        // Not boosted: the pass at +110 has the 100 s max_queue_s elapsed
        // but the last run is not yet 4 h old.
        let mut e = mk(0);
        let mut sink = Sink::default();
        let mut ledger = FairnessLedger::new();
        schedule(&mut e, &mut ledger, &mut AllowAll, at(t, 110), &mut sink);
        assert_eq!(
            sink.giveups,
            vec![("lo".to_string(), 429)],
            "past max_queue_s the run is answered 429"
        );
        let mut e = mk(0);
        let mut sink = Sink::default();
        let mut ledger = FairnessLedger::new();
        schedule(&mut e, &mut ledger, &mut AllowAll, at(t, 130), &mut sink);
        assert!(sink.giveups.is_empty(), "a boosted run ignores X-Max-Queue-Seconds");
        assert!(
            e.queue.front().is_some_and(|q| q.boosted),
            "the starved run start carries the boost"
        );

        // Boosted (pass at +130: past both the 100 s bound and the 120 s
        // boost): the header is ignored while boosted.
        // "Boosted run ranks as normal": a starved low run start outranks a
        // normal run start that arrived later.
        let mut e = eng(2);
        busy(&mut e, 1, Class::Normal, t);
        add(&mut e, "lo", Class::Low);
        add(&mut e, "nn", Class::Normal);
        let s = e.sessions.get_mut("lo").unwrap();
        s.last_run_start = Some(t - Duration::from_secs(14_400));
        s.note_request(t, 0.0, false);
        let lo = qreq("lo", t);
        let nn = qreq("nn", at(t, 5));
        e.queue.push_back(nn);
        e.queue.push_back(lo);
        let mut sink = Sink::default();
        let mut ledger = FairnessLedger::new();
        let out = schedule(&mut e, &mut ledger, &mut AllowAll, at(t, 125), &mut sink);
        assert_eq!(
            out.dispatched.iter().map(|(s, _)| s.as_str()).collect::<Vec<_>>(),
            vec!["lo"],
            "the boosted low run start ranks as normal and leads arrival"
        );
    }

    #[test]
    fn background_never_boosted() {
        let t = t0();
        // "`background` is never boosted": a background run start starved by
        // the same clock still honours its `X-Max-Queue-Seconds` — it
        // gives up with a 429 instead of riding a boost forever.
        let mut e = eng(1);
        busy(&mut e, 1, Class::Normal, t);
        add(&mut e, "bg", Class::Background);
        e.sessions.get_mut("bg").unwrap().last_run_start = Some(t - Duration::from_secs(20_000));
        let mut q = qreq("bg", t);
        q.max_queue_s = Some(Duration::from_secs(100));
        e.queue.push_back(q);
        #[derive(Default)]
        struct Sink {
            giveups: Vec<(String, u16)>,
        }
        impl PassSink for Sink {
            fn dispatch(&mut self, _s: &str, _slot: usize) {}
            fn stall(&mut self, _s: &str, _st: Stall) {}
            fn give_up(&mut self, session: &str, status: u16, _n: Vec<(&'static str, String)>) {
                self.giveups.push((session.to_string(), status));
            }
        }
        // Past the 100 s bound, and the last run is past the 4 h clock: the
        // boost never fires for background, so the give-up answer does.
        let mut sink = Sink::default();
        let mut ledger = FairnessLedger::new();
        schedule(&mut e, &mut ledger, &mut AllowAll, at(t, 130), &mut sink);
        assert_eq!(sink.giveups, vec![("bg".to_string(), 429)]);
        assert!(
            e.queue.front().is_none_or(|q| !q.boosted),
            "background carries no boost"
        );
    }

    #[test]
    fn admission_bypass() {
        let t = t0();
        // A stored decision with bypass_admission skips the load and KV
        // rules (it still eats the cold-prefill cap).
        let mut e = eng(4);
        busy(&mut e, 4, Class::Normal, t);
        add(&mut e, "vip", Class::Background);
        let mut v = view();
        v.fallback = false;
        v.capacity_tokens = 100_000;
        v.kv_headroom_tokens = Some(0);
        v.warm = peers(&[Class::Normal]);
        assert_eq!(code(run_start_admission(&e, &v, &qreq("vip", t))), "higher_active");
        let policy = crate::scheduler::policy::policy_by_name("default", &e.settings)
            .expect("the default policy exists");
        let mut d = policy.decide(&crate::scheduler::policy::PolicyContext::for_class(Class::Normal));
        d.capabilities.bypass_admission = true;
        let mut run = crate::scheduler::engine::Run::new(t, 0.0, false);
        run.decision = Some(d);
        e.sessions.get_mut("vip").unwrap().run = Some(run);
        assert_eq!(
            run_start_admission(&e, &v, &qreq("vip", t)),
            Admit::Allow,
            "the decision's bypass skips load and KV"
        );
        let mut big = qreq("vip", t);
        big.uncached_tokens = 60_001;
        assert_eq!(
            code(run_start_admission(&e, &v, &big)),
            "cold_prefill_too_long",
            "the cap still stands"
        );
    }

    #[test]
    fn load_rule_matches_spec() {
        // The whole rule, one bar each: low needs B ≤ H, L_short < S/2 and
        // L_long(τ) < S/2; background needs no normal-or-higher ACTIVE, B ≤ H
        // and both averages < S/4. No rescue paths exist.
        let t = t0();
        // low: one busy of four passes (B 1 ≤ H 2, L settles to 1 < 2);
        // three deny over both bars (B 3 > H 2 and L 3 ≥ S/2).
        let mut e = eng(4);
        busy(&mut e, 1, Class::Low, t);
        add(&mut e, "lo", Class::Low);
        assert_eq!(run_start_admission(&e, &view(), &qreq("lo", t)), Admit::Allow);
        let mut e = eng(4);
        busy(&mut e, 3, Class::Low, t);
        add(&mut e, "lo", Class::Low);
        assert_eq!(code(run_start_admission(&e, &view(), &qreq("lo", t))), "load_high");
        // background: one low on 8 slots reads B (1) ≤ H (4) and L (1) < S/4 (2);
        // three lows clear the H bar but breach the S/4 average.
        let mut e = eng(8);
        busy(&mut e, 1, Class::Low, t);
        add(&mut e, "bg", Class::Background);
        assert_eq!(run_start_admission(&e, &view(), &qreq("bg", t)), Admit::Allow);
        let mut e = eng(8);
        busy(&mut e, 3, Class::Low, t);
        add(&mut e, "bg", Class::Background);
        assert_eq!(code(run_start_admission(&e, &view(), &qreq("bg", t))), "load_high");
    }

    #[test]
    fn warm_reservations_do_not_lock_low() {
        // Spec scenario "Warm reservations do not lock low": warm
        // conversations hold `kv_cache_usage` high, so the gauge would deny —
        // but `/cache` headroom covers the growth and low starts.
        let t = t0();
        let mut e = eng(4);
        add(&mut e, "lo", Class::Low);
        let mut v = view();
        v.fallback = false;
        v.capacity_tokens = 100_000;
        v.kv_headroom_tokens = Some(50_000);
        v.kv_free_pct = Some(3.0); // the old free-% gate would have denied
        v.warm_growth_high = 40_000.0;
        assert_eq!(run_start_admission(&e, &v, &qreq("lo", t)), Admit::Allow);
    }

    #[test]
    fn background_evicted_on_compute_contention() {
        // Spec scenario "Compute contention evicts background": normal turns
        // ACTIVE beyond H with a background lease — background gives the slot
        // back with nothing queued; below the bar it stands.
        let t = t0();
        let mut e = eng(4);
        busy(&mut e, 3, Class::Normal, t);
        held(&mut e, 3, "bg", Class::Background, t);
        mark_evictions(&mut e, t);
        assert_eq!(e.slots[3].state, LeaseState::Free);
        let mut e = eng(4);
        busy(&mut e, 2, Class::Normal, t);
        held(&mut e, 3, "bg", Class::Background, t);
        mark_evictions(&mut e, t);
        assert_eq!(e.slots[3].state, LeaseState::Held, "B_act = H is no contention");
    }

    #[test]
    fn background_victim_with_normal_traffic() {
        // Spec scenario "Victims include background under traffic": a fourth
        // normal on an engine with three normal and one background lease
        // takes the background session first.
        let t = t0();
        let mut e = eng(4);
        busy(&mut e, 3, Class::Normal, t);
        held(&mut e, 3, "bg", Class::Background, t);
        contender(&mut e, "n4", Class::Normal, t);
        mark_evictions(&mut e, t);
        assert_eq!(e.slots[3].state, LeaseState::Free);
        assert!(e.sessions["bg"].evicted_at.is_some());
    }

    #[test]
    fn partial_eviction_allowed() {
        // Spec: "at most as many as evictable" — two contenders and one
        // evictable victim still burns the one, not none.
        let t = t0();
        let mut e = eng(2);
        busy(&mut e, 1, Class::Low, t);
        e.slots[1].state = LeaseState::Free;
        contender(&mut e, "n1", Class::Normal, t);
        contender(&mut e, "n2", Class::Normal, t);
        mark_evictions(&mut e, t);
        assert_eq!(marked(&e), vec![0]);
    }

    #[test]
    fn lease_holders_are_not_contenders() {
        // A queued request whose session already owns a lease (a parked
        // normal waiting to resume) contends for nothing: the low park on
        // the last slot stands.
        let t = t0();
        let mut e = eng(2);
        parked(&mut e, 0, "p", Class::Normal, t);
        held(&mut e, 1, "l", Class::Low, t);
        let mut r = qreq("p", t);
        r.run_start = false;
        r.mid_run = true;
        e.queue.push_back(r);
        mark_evictions(&mut e, t);
        assert_eq!(e.slots[1].state, LeaseState::Held, "the holder owns a slot already");
    }
    #[test]
    fn admission_view_carries_ctx_and_growth() {
        use crate::lock::LockExt;
        use std::time::Instant;

        // Task 2.4: the grant path fills the KV inputs — the warm growth of
        // normal-or-higher conversations — so the KV margin denies a low run
        // start that no measured headroom protects. Σ growth 90k over a
        // 100k pool puts the low margin at 112 % of the pool: nothing fits.
        use crate::scheduler::telemetry::{CacheModel, CapacitySource, EvictRule, KvMode};
        let r = crate::scheduler::registry::SchedulerRegistry::new();
        r.set_enabled(true);
        assert_eq!(
            r.sync_backend("http://e", Some(crate::config::SchedulerMode::Lease), Some(2)),
            crate::scheduler::config::SchedulerKind::Lease
        );
        let rt = r.get("http://e").unwrap();
        {
            let mut v = rt.view.lock_or_recover();
            v.fallback = false;
            v.capacity_tokens = 100_000;
            v.kv_headroom_tokens = Some(100_000);
        }
        let mut model = CacheModel::new(
            KvMode::SharedPool,
            EvictRule::HalogenKeepNewest,
            200_000,
            CapacitySource::PoolPositions,
            &r.settings(),
        );
        model.note_turn("w", 60_000, 0, None, Instant::now());
        *rt.warm_model.lock_or_recover() = Some(model);
        drop(rt);
        // The warm conversation is on the engine now: its lease takes a slot.
        assert_eq!(
            r.grant(
                "http://e",
                &crate::scheduler::registry::GrantReq {
                    session: "w",
                    class: Class::Normal,
                    run_start: true,
                    warm: true,
                    uncached_tokens: 0,
                    max_queue_s: None,
                    run_id: "",
                    fairness_group: "",
                    tenant: "",

                    no_kv_guard: false,
                    max_tokens: 40_000,
                }
            ),
            Some(true)
        );
        // Its first turn grew the conversation by 90k.
        r.note_completion("http://e", "w", 60_000, None, None, 90_000, None, 0);
        assert_eq!(
            r.grant(
                "http://e",
                &crate::scheduler::registry::GrantReq {
                    session: "lo",
                    class: Class::Low,
                    run_start: true,
                    warm: false,
                    uncached_tokens: 100,
                    max_queue_s: None,
                    run_id: "",
                    fairness_group: "",
                    tenant: "",

                    no_kv_guard: false,
                    max_tokens: 0,
                }
            ),
            Some(false)
        );
        let stalls = r.stalls("http://e");
        assert!(
            stalls
                .iter()
                .any(|(s, code, _)| s == "lo" && code == "kv_headroom"),
            "the growth reached the KV rule: {stalls:?}"
        );
    }
}
