//! `low`/`background` admission, the queue starvation boost and eviction
//! marking (spec `slot-leases`: "Low and background admission", "KV headroom
//! margin", "Eviction conditions, victim and resume"; tasks 6.1–6.2).
//!
//! Admission is checked ONLY at run start, and only for the yielding classes:
//! `high` and `top` never wait for the engine, and a `normal` run starts
//! freely. The rules apply in this order, and the first failing one is the
//! stall reason (its numbers travel with the verdict):
//!
//! 0. **Bypass** — a decision with `bypass_admission` (the policy grants it to
//!    `high`/`normal`) or the `X-No-Kv-Guard` header skips rules 1–2 only;
//!    the cold-prefill cap still applies.
//! 1. **KV rules** — the engine free-% must reach the class bound
//!    (`kv_margin_pct_low` for `low`, `kv_free_pct_min` for `background`);
//!    then the reservation must fit: after `ctx + max_tokens` the free percent
//!    left must reach the class reserve bound (`kv_margin_struct_*` warm,
//!    `kv_margin_ctx_*` cold) plus the growth margin
//!    `max(floor, (1 + slack) × Σ expected growth of warm normal-or-higher
//!    sessions)`. When it does not fit, the LRU-model escape admits the run
//!    only if every conversation it would forget is permitted: `low` may
//!    forget `low`/`background`, `background` only `background`. Fallback
//!    mode (no KV telemetry) skips the KV rules
//!    ([`crate::scheduler::warm::kv_rule_passes`]).
//! 2. **Load rule** — the load `L = max(L_short, L_long(τ))` is judged against
//!    the class targets (fractions of the slot count `S`): the stricter
//!    `l_target_high_*` while the engine has non-background work, else the
//!    own `l_target_low_*`. `background` additionally never starts while a
//!    `normal`-or-higher turn is ACTIVE (`higher_active`). When the load is
//!    over the own target (or every slot is busy) a rescue still admits the
//!    run when no `normal`-or-higher work is ACTIVE (`background`: none at
//!    all, parked included), no more than `queue_max` yielding run starts are
//!    queued, the load is under the hard cap `l_high_limit_*`, and a slot
//!    would free up. Otherwise: `higher_active` when higher work decodes,
//!    `load_high` when not. The one-slot engine falls out of this directly:
//!    `H = 0`, so `low` needs the engine empty and below half busy.
//! 3. **Cold-prefill cap** — a cold run start whose uncached prompt exceeds
//!    `prefill_rate × class bound × cold_prefill_fill` waits with
//!    `cold_prefill_too_long`. `background` uses `background_prefill_max_stall_s`;
//!    `low` uses `low_prefill_max_stall_s` and only while normal-or-higher work
//!    is ACTIVE (the spec's waived-cold condition).
//!
//! **Starvation boost**: a `low` run start is treated one level higher when
//! the session's last run started more than `low_boost_after_s` ago (and no
//! longer "unboosted" for the prefill gate) — see
//! [`pass::apply_starvation_boost`]. The session keeps its class label
//! everywhere else.
//!
//! **Eviction marking** ([`mark_evictions`]): when queued contenders need slots
//! the engine cannot give, the pass marks evictions before dispatch. A
//! contender may only evict a strictly lower class: a `low` contender never
//! evicts `low`, only `background`; a `background` contender never evicts
//! anything; `background` victims exist only when the engine carries no other
//! traffic. Victims go lowest class first, then oldest state; if fewer are
//! evictable than needed, none are evicted — the contenders wait. PARKED
//! victims are released at once, HELD/ACTIVE victims wait their turn boundary
//! (D3), and the anti-thrash budget (`max_evictions_per_10min`) caps the whole
//! exercise. Steal immunity does NOT exempt an eviction (spec "Immunity covers
//! steal only").

use std::time::Instant;

use crate::scheduler::engine::{Class, Engine, LeaseState};
use crate::scheduler::lease::{self, park_grace_s};
use crate::scheduler::pass::{Admit, PassHooks, QueuedRequest, StallReason};

/// The KV and rate readings one admission decision needs — everything that
/// lives in telemetry and the warm estimate rather than in [`Engine`]. The
/// dispatcher refreshes it from `EngineTelemetry` and the cache model before
/// each pass; warmth itself (`req.warm`) is resolved per `kv_mode` there
/// (shared pool: anywhere; slot-bound: only on its own slot).
#[derive(Clone, Debug)]
pub struct AdmissionView {
    /// Fallback mode (no `/cache`): the KV rules pass.
    pub fallback: bool,
    /// `X-No-Kv-Guard` on this request: skips rules 1–2 like `bypass_admission`.
    pub no_kv_guard: bool,
    /// Telemetry headroom is tight (stale counters or the pool is waiting for
    /// room): treat the KV rules as failing.
    pub headroom_tight: bool,
    /// Engine free KV percent, when measured.
    pub kv_free_pct: Option<f64>,
    /// KV capacity in tokens (0 = unknown → the reservation rule skips).
    pub capacity_tokens: u64,
    /// Context tokens this run will occupy.
    pub ctx_tokens: u64,
    /// Requested `max_tokens` of the run start.
    pub max_tokens: u64,
    /// Σ expected growth of the warm `normal`-or-higher conversations the
    /// margin must protect (tokens).
    pub warm_growth_high: f64,
    /// The conversations the LRU model would forget to admit this run, by
    /// class (empty = the model forgets nothing).
    pub forget_classes: Vec<Class>,
    /// Measured prefill rate, tokens/s (seeded until measured).
    pub prefill_tok_s: f64,
}

impl AdmissionView {
    /// A fallback engine: KV rules pass, the seeded prefill rate stands in.
    pub fn fallback(prefill_tok_s: f64) -> Self {
        AdmissionView {
            fallback: true,
            no_kv_guard: false,
            headroom_tight: false,
            kv_free_pct: None,
            capacity_tokens: 0,
            ctx_tokens: 0,
            max_tokens: 0,
            warm_growth_high: 0.0,
            forget_classes: Vec::new(),
            prefill_tok_s,
        }
    }
}

/// The class after the starvation boost: one level up for the yielding
/// classes only. This class is used for the admission decision ONLY — labels,
/// queue ranking and steal masks keep the decided class.
pub fn boosted_class(class: Class, boosted: bool) -> Class {
    if !boosted {
        return class;
    }
    match class {
        Class::Background => Class::Low,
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
    let bypass = view.no_kv_guard || decision_bypasses_admission(engine, &req.session);
    if !bypass {
        if let Some(deny) = kv_rule(engine, view, req, eff) {
            return deny;
        }
        if let Some(deny) = load_rule(engine, &req.session, eff) {
            return deny;
        }
    }
    if let Some(deny) = cold_prefill_rule(engine, view, req, eff) {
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

/// Rule 1: KV bound, reservation fit and the LRU escape. `None` = passes.
fn kv_rule(
    engine: &Engine,
    view: &AdmissionView,
    req: &QueuedRequest,
    eff: Class,
) -> Option<Admit> {
    let s = &engine.settings;
    // Fallback mode and an engine with nothing measured skip the KV rules
    // (warm::kv_rule_passes: fallback passes whatever headroom says).
    if view.fallback || (view.kv_free_pct.is_none() && view.capacity_tokens == 0) {
        return None;
    }
    if view.headroom_tight {
        return Some(Admit::Deny(
            StallReason::KvHeadroom,
            vec![("kv_free_pct", "stale or waiting for room".to_string())],
        ));
    }
    let bound = match eff {
        Class::Background => s.kv_free_pct_min,
        _ => s.kv_margin_pct_low,
    };
    if let Some(free) = view.kv_free_pct
        && free < bound
    {
        return Some(Admit::Deny(
            StallReason::KvHeadroom,
            vec![
                ("kv_free_pct", format!("{free:.1}")),
                ("bound_pct", format!("{bound:.1}")),
            ],
        ));
    }
    if view.capacity_tokens == 0 {
        return None;
    }
    let cap = view.capacity_tokens as f64;
    let reserve = view.ctx_tokens as f64 + view.max_tokens as f64;
    let room_pct = ((cap - reserve) / cap * 100.0).max(0.0);
    let base = match (eff, req.warm) {
        (Class::Background, true) => s.kv_margin_struct_bg,
        (Class::Background, false) => s.kv_margin_ctx_bg,
        (_, true) => s.kv_margin_struct_low,
        (_, false) => s.kv_margin_ctx_low,
    };
    let (floor, slack) = match eff {
        Class::Background => (
            s.kv_margin_floor.background as f64,
            s.kv_margin_slack.background,
        ),
        _ => (s.kv_margin_floor.low as f64, s.kv_margin_slack.low),
    };
    let margin_pct = floor.max((1.0 + slack) * view.warm_growth_high) / cap * 100.0;
    let need_pct = base + margin_pct;
    if room_pct >= need_pct {
        return None;
    }
    // The LRU escape: allowed when every conversation the model would forget
    // is one this class may forget (spec "KV headroom margin").
    let may_forget = |v: Class| match eff {
        Class::Background => v == Class::Background,
        _ => v == Class::Background || v == Class::Low,
    };
    if view.forget_classes.iter().all(|c| may_forget(*c)) {
        return None;
    }
    Some(Admit::Deny(
        StallReason::KvHeadroom,
        vec![
            ("room_pct", format!("{room_pct:.1}")),
            ("need_pct", format!("{need_pct:.1}")),
            (
                "would_forget",
                view.forget_classes
                    .iter()
                    .map(|c| c.label())
                    .collect::<Vec<_>>()
                    .join(","),
            ),
        ],
    ))
}

/// Rule 2: the load rule (module docs, rule 2). `None` = passes.
fn load_rule(engine: &Engine, session: &str, eff: Class) -> Option<Admit> {
    let s = &engine.settings;
    let sess = engine.sessions.get(session);
    let is_bg = eff == Class::Background;
    // `background` never starts while normal-or-higher work is ACTIVE
    // (spec scenario "Busy engine shuts background out").
    if is_bg && engine.b_hi() > 0 {
        return Some(Admit::Deny(
            StallReason::HigherActive,
            load_nums(engine, sess, eff, engine.b_hi() as f64),
        ));
    }
    let tau = tau_for(engine, sess, eff);
    let load = engine.l_short().max(engine.l_long(tau));
    let (own, busy_t, hard) = if is_bg {
        (
            s.l_target_low_bg * engine.s() as f64,
            s.l_target_high_bg * engine.s() as f64,
            s.l_high_limit_bg * engine.s() as f64,
        )
    } else {
        (
            s.l_target_low_low * engine.s() as f64,
            s.l_target_high_low * engine.s() as f64,
            s.l_high_limit_low * engine.s() as f64,
        )
    };
    let target = if has_nonbg_lease(engine) { busy_t } else { own };
    let full = engine.b() > engine.h();
    if !full && load < target {
        return None;
    }
    if !full && load <= own {
        return None;
    }
    // Rescue: the contender's own target is below the load — still admit when
    // no higher work is in the way and the queue is not heaped up.
    let quiet = if is_bg {
        engine.b_hi() == 0 && !has_lease_normal_or_higher(engine)
    } else {
        engine.b_hi() == 0
    };
    let queued = engine
        .queue
        .iter()
        .filter(|r| {
            engine
                .sessions
                .get(&r.session)
                .is_some_and(|x| x.class.is_yielding())
        })
        .count();
    if !full && quiet && load < hard && queued <= s.queue_max as usize {
        return None;
    }
    let reason = if engine.b_hi() > 0 {
        StallReason::HigherActive
    } else {
        StallReason::LoadHigh
    };
    Some(Admit::Deny(reason, load_nums(engine, sess, eff, own)))
}

/// The τ to read `L_long` at: the run's stored τ, else the class choice from
/// the session's typical run.
fn tau_for(engine: &Engine, sess: Option<&crate::scheduler::engine::Session>, eff: Class) -> f64 {
    match sess.and_then(|x| x.run.as_ref()).map(|r| r.tau_s) {
        Some(t) if t > 0.0 => t,
        _ => engine.select_tau(eff, sess.map(|x| x.typical_run_s()).unwrap_or(0.0)),
    }
}

/// The tooltip numbers a load reason carries: B, H, both averages, the target
/// and S (spec "One reason with numbers").
fn load_nums(
    engine: &Engine,
    sess: Option<&crate::scheduler::engine::Session>,
    eff: Class,
    target: f64,
) -> Vec<(&'static str, String)> {
    let tau = tau_for(engine, sess, eff);
    vec![
        ("B", engine.b().to_string()),
        ("H", engine.h().to_string()),
        ("L_short", format!("{:.2}", engine.l_short())),
        ("L_long_tau", format!("{:.2}", engine.l_long(tau))),
        ("target", format!("{target:.2}")),
        ("S", engine.s().to_string()),
    ]
}

/// Rule 3: the cold-prefill cap. `None` = passes.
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
    let cap_tokens = view.prefill_tok_s * bound as f64 * s.cold_prefill_fill;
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

/// Whether any lease (busy or parked) belongs to a class above `background`.
fn has_nonbg_lease(engine: &Engine) -> bool {
    engine.slots.iter().any(|sl| {
        sl.state != LeaseState::Free
            && sl.session
                .as_ref()
                .and_then(|id| engine.sessions.get(id))
                .is_some_and(|x| x.class != Class::Background)
    })
}

/// Whether any lease (busy or parked) belongs to `normal` or higher.
fn has_lease_normal_or_higher(engine: &Engine) -> bool {
    engine.slots.iter().any(|sl| {
        sl.state != LeaseState::Free
            && sl.session
                .as_ref()
                .and_then(|id| engine.sessions.get(id))
                .is_some_and(|x| x.class.is_normal_or_higher())
    })
}

/// Mark evictions for the queued contenders (spec "Eviction conditions,
/// victim and resume"). One pass of the scheduler runs this before dispatch:
/// every previous mark is cleared first (contention that ended cancels the
/// eviction), then each contender group that the free slots cannot serve
/// marks its victims. PARKED victims are released at once; HELD/ACTIVE
/// victims carry the mark to their turn boundary ([`lease::apply_turn_marks`],
/// which spends the budget and stamps `evicted_at`).
pub fn mark_evictions(engine: &mut Engine, now: Instant) {
    for slot in engine.slots.iter_mut() {
        slot.evict_marked = false;
    }
    let mut hi_need = 0usize; // queued normal/high run requests
    let mut low_need = 0usize; // queued low run requests
    for r in engine.queue.iter() {
        match engine.sessions.get(&r.session).map(|s| s.class) {
            Some(Class::Normal) | Some(Class::High) => hi_need += 1,
            Some(Class::Low) => low_need += 1,
            _ => {}
        }
    }
    let open = engine
        .slots
        .iter()
        .filter(|sl| sl.state == LeaseState::Free && !sl.top_reserved)
        .count();
    let hi = hi_need.saturating_sub(open);
    let low = low_need.saturating_sub(open.saturating_sub(hi_need));
    // Marks + immediate releases may not outspend the eviction budget.
    let mut budget = engine
        .settings
        .max_evictions_per_10min
        .saturating_sub(engine.evictions_in_window(now) as u32) as usize;
    if hi > 0 {
        select_and_evict(engine, now, hi, &[Class::Low, Class::Background], &mut budget);
    }
    if low > 0 && budget > 0 {
        select_and_evict(engine, now, low, &[Class::Background], &mut budget);
    }
}

fn holder_class(engine: &Engine, slot: &crate::scheduler::engine::Slot) -> Option<Class> {
    slot.session
        .as_ref()
        .and_then(|id| engine.sessions.get(id))
        .map(|s| s.class)
}

/// Evict exactly `need` victims from `allowed`, in the spec's victim order:
/// lowest class first, within a class preferring one in a tool wait, then the
/// smallest context, then the latest run start. When fewer are evictable than
/// needed, nothing is evicted — the contenders wait. `budget` caps how many
/// this pass may spend.
fn select_and_evict(
    engine: &mut Engine,
    now: Instant,
    need: usize,
    allowed: &[Class],
    budget: &mut usize,
) {
    if need == 0 || *budget == 0 || !engine.eviction_budget_left(now) {
        return;
    }
    // A background victim exists only while the engine carries no other
    // traffic at all.
    let nonbg_present = has_nonbg_lease(engine);
    // (slot, class, in tool wait, ctx tokens, last run start, state age)
    let mut victims: Vec<(usize, Class, bool, u64, Instant, Instant)> = Vec::new();
    for sl in engine.slots.iter() {
        if sl.state == LeaseState::Free {
            continue;
        }
        let Some(class) = holder_class(engine, sl) else {
            continue;
        };
        if !allowed.contains(&class) {
            continue;
        }
        if class == Class::Background && nonbg_present {
            continue;
        }
        // A PARKED lease inside its class' grace is protected.
        if sl.state == LeaseState::Parked {
            let grace = park_grace_s(&engine.settings, class);
            if sl.state_since.is_some_and(|t| {
                now.saturating_duration_since(t) < std::time::Duration::from_secs(grace)
            }) {
                continue;
            }
        }
        let state_since = sl.state_since.unwrap_or(now);
        let run_start = sl
            .session
            .as_ref()
            .and_then(|id| engine.sessions.get(id))
            .and_then(|s| s.run.as_ref())
            .map(|r| r.started)
            .unwrap_or(state_since);
        victims.push((
            sl.index,
            class,
            sl.state == LeaseState::Held,
            sl.ctx_tokens,
            run_start,
            state_since,
        ));
    }
    if victims.len() < need {
        return; // fewer evictable than needed: evict none, they wait
    }
    // Spec "Victim order": lowest class; within a class prefer a tool wait,
    // then the smallest context, then the latest run start.
    victims.sort_by(|a, b| {
        a.1.level()
            .cmp(&b.1.level())
            .then(b.2.cmp(&a.2))
            .then(a.3.cmp(&b.3))
            .then(b.4.cmp(&a.4))
            .then(b.5.cmp(&a.5))
    });
    for &(slot, _class, _, _, _, _) in victims.iter().take(need) {
        if *budget == 0 {
            break;
        }
        *budget -= 1;
        if engine.slots[slot].state == LeaseState::Parked {
            // A parked lease is released at once — nobody is generating.
            if let Some(id) = engine.slots[slot].session.clone() {
                lease::note_evicted(engine, &id, now);
                if let Some(sess) = engine.sessions.get_mut(&id) {
                    sess.slot = None;
                }
            }
            engine.spend_eviction(now);
            lease::release_slot(engine, slot, now);
        } else {
            // HELD/ACTIVE: apply at the turn boundary (D3), never mid-turn.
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
    fn mark_evictions(&self, engine: &mut Engine, now: Instant) {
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
            bypass_prefill_gate: false,
            boosted: false,
        }
    }
    /// A fallback view: KV rules off, seeded 1000 tok/s prefill.
    fn view() -> AdmissionView {
        AdmissionView::fallback(1000.0)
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

    #[test]
    fn admission() {
        let t = t0();
        // Rule 1, KV bound: low reads kv_margin_pct_low (20), background
        // reads kv_free_pct_min (10). Free 15 denies low, admits background.
        let mut e = eng(4);
        add(&mut e, "lo", Class::Low);
        add(&mut e, "bg", Class::Background);
        let mut v = view();
        v.fallback = false;
        v.kv_free_pct = Some(15.0);
        let d = run_start_admission(&e, &v, &qreq("lo", t));
        assert_eq!(code(d.clone()), "kv_headroom", "low needs 20% free: {d:?}");
        assert_eq!(num(&d, "kv_free_pct"), "15.0");
        assert_eq!(num(&d, "bound_pct"), "20.0");
        assert_eq!(run_start_admission(&e, &v, &qreq("bg", t)), Admit::Allow);
        v.kv_free_pct = Some(5.0);
        let d = run_start_admission(&e, &v, &qreq("bg", t));
        assert_eq!(code(d.clone()), "kv_headroom");
        assert_eq!(num(&d, "bound_pct"), "10.0", "background bound is kv_free_pct_min");

        // X-No-Kv-Guard skips rules 1–2, never the cold-prefill cap.
        let mut e = eng(4);
        busy(&mut e, 4, Class::Normal, t);
        add(&mut e, "bg", Class::Background);
        let mut v = view();
        v.fallback = false;
        v.kv_free_pct = Some(0.0);
        assert_eq!(code(run_start_admission(&e, &v, &qreq("bg", t))), "kv_headroom");
        v.no_kv_guard = true;
        assert_eq!(run_start_admission(&e, &v, &qreq("bg", t)), Admit::Allow);
        let mut big = qreq("bg", t);
        big.uncached_tokens = 60_001;
        assert_eq!(
            code(run_start_admission(&e, &v, &big)),
            "cold_prefill_too_long",
            "the bypass skips rules 1-2 only"
        );

        // Rule 2, load: `higher_active` outranks `load_high` when higher
        // work decodes (4× normal ACTIVE, low contender: over its own 2,
        // rescue blocked by b_hi).
        let mut e = eng(4);
        busy(&mut e, 4, Class::Normal, t);
        add(&mut e, "lo", Class::Low);
        let d = run_start_admission(&e, &view(), &qreq("lo", t));
        assert_eq!(code(d.clone()), "higher_active");
        assert_eq!(num(&d, "B"), "4");
        assert_eq!(num(&d, "H"), "3");
        assert_eq!(num(&d, "target"), "2.00");
        assert_eq!(num(&d, "S"), "4");

        // load_high: all-low engine at full occupancy, nothing higher to
        // blame (B > H blocks the rescue).
        let mut e = eng(4);
        busy(&mut e, 4, Class::Low, t);
        add(&mut e, "lo", Class::Low);
        let d = run_start_admission(&e, &view(), &qreq("lo", t));
        assert_eq!(code(d.clone()), "load_high");
        assert_eq!(num(&d, "B"), "4");
        assert_eq!(num(&d, "L_short"), "4.00");

        // Under the busy target low passes (1 normal on 8 slots: target 2).
        let mut e = eng(8);
        busy(&mut e, 1, Class::Normal, t);
        add(&mut e, "lo", Class::Low);
        assert_eq!(run_start_admission(&e, &view(), &qreq("lo", t)), Admit::Allow);

        // Rescue: above its own target but nothing normal-or-higher is on
        // the engine and the queue is short → low still starts.
        let mut e = eng(8);
        busy(&mut e, 5, Class::Low, t);
        add(&mut e, "lo", Class::Low);
        assert_eq!(run_start_admission(&e, &view(), &qreq("lo", t)), Admit::Allow);

        // "Busy engine shuts background out": one normal ACTIVE denies a
        // background run with higher_active, however low the load reads.
        let mut e = eng(8);
        busy(&mut e, 1, Class::Normal, t);
        add(&mut e, "bg", Class::Background);
        let d = run_start_admission(&e, &view(), &qreq("bg", t));
        assert_eq!(code(d), "higher_active");
        // Background keeps its own S/4 bar among background holds (spec:
        // both averages < S/4): one hold passes, five deny load_high.
        let mut e = eng(8);
        busy(&mut e, 1, Class::Background, t);
        add(&mut e, "bg", Class::Background);
        assert_eq!(run_start_admission(&e, &view(), &qreq("bg", t)), Admit::Allow);
        let mut e = eng(8);
        busy(&mut e, 5, Class::Background, t);
        add(&mut e, "bg", Class::Background);
        assert_eq!(code(run_start_admission(&e, &view(), &qreq("bg", t))), "load_high");
        // Background rescue above its own target needs no normal-or-higher
        // lease AT ALL: three tool-wait holds pass while background, and the
        // same picture with a normal lender denies.
        let mut e = eng(8);
        busy(&mut e, 3, Class::Background, t);
        for i in 0..3 {
            lease::hold_for_tools(&mut e, i, at(t, 30 * 60), 600.0, 600.0);
        }
        add(&mut e, "bg", Class::Background);
        assert_eq!(run_start_admission(&e, &view(), &qreq("bg", t)), Admit::Allow);
        add(&mut e, "nl", Class::Normal);
        let tw = at(t, 30 * 60);
        lease::release_slot(&mut e, 0, tw); // drop the first background hold
        lease::dispatch_turn(&mut e, 0, "nl", tw);
        lease::hold_for_tools(&mut e, 0, tw, 600.0, 600.0); // normal HELD
        e.note_lease_change(at(t, 31 * 60));
        assert_eq!(
            code(run_start_admission(&e, &view(), &qreq("bg", t))),
            "load_high",
            "a normal HELD lease blocks the background rescue"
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
        v.kv_free_pct = Some(60.0);
        v.capacity_tokens = 100_000;
        v.ctx_tokens = 40_000;
        v.max_tokens = 8_000;
        // Warm low: room after the reservation is (100k-48k)/100k = 52 %;
        // the bound is 5 % plus the floor margin 2048 tokens (2.048 %).
        let mut warm = qreq("lo", t);
        warm.warm = true;
        assert_eq!(run_start_admission(&e, &v, &warm), Admit::Allow);
        // "Margin protects warm normal growth": Σ growth 60k → slack 0.25
        // lifts the margin to 75 % → need 80 % of room the engine does not
        // have, and the model would forget a normal conversation.
        v.warm_growth_high = 60_000.0;
        v.forget_classes = vec![Class::Normal];
        let d = run_start_admission(&e, &v, &warm);
        assert_eq!(code(d.clone()), "kv_headroom");
        assert_eq!(num(&d, "room_pct"), "52.0");
        assert_eq!(num(&d, "need_pct"), "80.0");
        assert_eq!(num(&d, "would_forget"), "normal");
        // LRU escape: low may forget low/background conversations.
        v.forget_classes = vec![Class::Background, Class::Low];
        assert_eq!(run_start_admission(&e, &v, &warm), Admit::Allow);
        // Background may forget only background.
        v.forget_classes = vec![Class::Low];
        let mut bgr = qreq("bg", t);
        bgr.warm = true;
        assert_eq!(code(run_start_admission(&e, &v, &bgr)), "kv_headroom");
        v.forget_classes = vec![Class::Background];
        assert_eq!(run_start_admission(&e, &v, &bgr), Admit::Allow);
        // The floor covers tiny growth: max(2048, 1.25 × 1000).
        v.warm_growth_high = 1_000.0;
        v.forget_classes = Vec::new();
        assert_eq!(run_start_admission(&e, &v, &warm), Admit::Allow);

        // Cold uses the ctx bound (low 10 %): room 7 % < 12.048 %.
        let cold = qreq("lo", t);
        v.warm_growth_high = 0.0;
        v.ctx_tokens = 85_000;
        v.forget_classes = vec![Class::Normal];
        let d = run_start_admission(&e, &v, &cold);
        assert_eq!(code(d.clone()), "kv_headroom", "room 7 % under the cold bound");
        assert_eq!(num(&d, "need_pct"), "12.0");
        v.forget_classes = vec![Class::Background];
        assert_eq!(run_start_admission(&e, &v, &cold), Admit::Allow);
        // Background cold bound is its own 20 %: room 52 % − floor margin
        // max(8192, 1.5 × 40k) = 60 % does not fit.
        v.ctx_tokens = 40_000;
        v.forget_classes = vec![Class::Normal];
        v.warm_growth_high = 40_000.0;
        assert_eq!(code(run_start_admission(&e, &v, &qreq("bg", t))), "kv_headroom");
        v.warm_growth_high = 0.0;
        assert_eq!(run_start_admission(&e, &v, &qreq("bg", t)), Admit::Allow);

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
        // "Exactly one victim per contender": a third normal on an engine
        // with 2 normal and 2 low marks exactly one low at its boundary.
        let mut e = eng(4);
        busy(&mut e, 2, Class::Normal, t);
        lease::hold_for_tools(&mut e, 2, t, 300.0, 600.0); // l0 held
        add(&mut e, "l0", Class::Low);
        e.slots[2].session = Some("l0".to_string());
        lease::hold_for_tools(&mut e, 3, t, 300.0, 600.0);
        add(&mut e, "l1", Class::Low);
        e.slots[3].session = Some("l1".to_string());
        contender(&mut e, "n3", Class::Normal, t);
        mark_evictions(&mut e, t);
        assert_eq!(marked(&e), vec![2], "one victim for one contender");
        assert!(!marked(&e).contains(&3));

        // A background park is released immediately; HELD victims wait.
        let mut e = eng(1);
        parked(&mut e, 0, "bg", Class::Background, t);
        contender(&mut e, "n1", Class::Normal, t);
        mark_evictions(&mut e, t);
        assert_eq!(e.slots[0].state, LeaseState::Free, "parked evictions are immediate");
        assert_eq!(e.slots[0].resident.as_deref(), Some("bg"), "the cache stays resident");
        assert!(e.sessions["bg"].evicted_at.is_some());
        assert_eq!(e.evictions_in_window(t), 1, "the budget paid for it");

        // Background victims exist only while the engine carries no other
        // traffic: with a low in the way, the low takes the eviction.
        let mut e = eng(2);
        parked(&mut e, 0, "bg", Class::Background, t);
        parked(&mut e, 1, "l", Class::Low, t);
        contender(&mut e, "n1", Class::Normal, t);
        mark_evictions(&mut e, t);
        assert_eq!(e.slots[1].state, LeaseState::Free, "lowest class first");
        assert_eq!(e.slots[0].state, LeaseState::Parked, "bg has other traffic on the engine");

        // A low contender never evicts low — only background, and only on an
        // otherwise empty engine.
        let mut e = eng(1);
        parked(&mut e, 0, "l", Class::Low, t);
        contender(&mut e, "lo", Class::Low, t);
        mark_evictions(&mut e, t);
        assert_eq!(e.slots[0].state, LeaseState::Parked, "low never evicts low");
        // A background contender never evicts anything.
        let mut e = eng(1);
        parked(&mut e, 0, "l", Class::Low, t);
        contender(&mut e, "bg", Class::Background, t);
        mark_evictions(&mut e, t);
        assert_eq!(e.slots[0].state, LeaseState::Parked, "background never evicts");
        // ... not even a background victim.
        let mut e = eng(1);
        parked(&mut e, 0, "bg2", Class::Background, t);
        contender(&mut e, "bg", Class::Background, t);
        mark_evictions(&mut e, t);
        assert_eq!(e.slots[0].state, LeaseState::Parked, "background never evicts");

        // The eviction budget closes the exercise: 3 in 10 min, no more.
        let mut e = eng(1);
        parked(&mut e, 0, "bg", Class::Background, t);
        contender(&mut e, "n1", Class::Normal, t);
        for _ in 0..3 {
            e.spend_eviction(t);
        }
        mark_evictions(&mut e, t);
        assert_eq!(e.slots[0].state, LeaseState::Parked, "budget spent: they wait");

        // Steal immunity does NOT exempt an eviction ("Immunity covers steal
        // only"): the immune low is still a cheap victim.
        let mut e = eng(1);
        busy(&mut e, 1, Class::Low, t);
        e.sessions.values_mut().for_each(|s| s.immune_until = Some(at(t, 3600)));
        contender(&mut e, "n1", Class::Normal, t);
        mark_evictions(&mut e, t);
        assert_eq!(marked(&e), vec![0], "immunity guards steal, not eviction");

        // Park grace protects a parked lease; raising it saves the victim.
        let mut e = eng(1);
        e.settings.park_grace_s.background = 600;
        parked(&mut e, 0, "bg", Class::Background, t);
        contender(&mut e, "n1", Class::Normal, t);
        mark_evictions(&mut e, t);
        assert_eq!(e.slots[0].state, LeaseState::Parked, "inside park grace");

        // Fewer evictable than needed → evict none, they wait.
        let mut e = eng(1);
        busy(&mut e, 1, Class::Low, t);
        contender(&mut e, "n1", Class::Normal, t);
        contender(&mut e, "n2", Class::Normal, t);
        mark_evictions(&mut e, t);
        assert!(marked(&e).is_empty(), "1 evictable for 2 needed: nobody burns");
        // ... and a freed contention clears previous marks.
        e.slots[0].evict_marked = true;
        e.queue.clear();
        mark_evictions(&mut e, t);
        assert!(marked(&e).is_empty(), "cleared conditions cancel eviction");

        // Free capacity serves contenders first — no eviction needed.
        let mut e = eng(3);
        parked(&mut e, 0, "bg", Class::Background, t);
        contender(&mut e, "n1", Class::Normal, t);
        mark_evictions(&mut e, t);
        assert_eq!(e.slots[0].state, LeaseState::Parked, "two free slots cover it");
    }

    #[test]
    fn evict_boost() {
        let t = t0();
        // Direct: a boosted background reads the low rules — the normal
        // turn that denies it unboosted only gives low its busy target.
        let mut e = eng(8);
        busy(&mut e, 1, Class::Normal, t);
        add(&mut e, "bg", Class::Background);
        assert_eq!(code(run_start_admission(&e, &view(), &qreq("bg", t))), "higher_active");
        let mut r = qreq("bg", t);
        r.boosted = true;
        assert_eq!(run_start_admission(&e, &view(), &r), Admit::Allow);
        assert_eq!(e.sessions["bg"].class, Class::Background, "the label stays background");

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
            fn mark_evictions(&self, e: &mut Engine, now: Instant) {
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
        assert_eq!(marked(&e), vec![1], "tool wait goes first even at 900 ctx");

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
        assert_eq!(marked(&e), vec![1], "smallest context goes first");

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
        e.sessions.get_mut("lo").unwrap().last_run_start = Some(t - Duration::from_secs(14_400));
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
        // A stored decision with bypass_admission skips rules 1–2 like the
        // header (it still eats the cold-prefill cap).
        let mut e = eng(4);
        busy(&mut e, 4, Class::Normal, t);
        add(&mut e, "vip", Class::Background);
        let mut v = view();
        v.fallback = false;
        v.kv_free_pct = Some(0.0);
        assert_eq!(code(run_start_admission(&e, &v, &qreq("vip", t))), "kv_headroom");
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
            "the decision's bypass skips rules 1-2"
        );
        let mut big = qreq("vip", t);
        big.uncached_tokens = 60_001;
        assert_eq!(
            code(run_start_admission(&e, &v, &big)),
            "cold_prefill_too_long",
            "the cap still stands"
        );
    }
}
