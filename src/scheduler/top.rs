//! `top` priority: slot taking, turn-boundary throttling and the park
//! reservation (spec `slot-leases`, "Top takes any slot", "Top throttles lower
//! levels at the turn boundary"; design D8).
//!
//! A `top` session gets a slot as soon as any lower-level one can be had, keeps
//! it through tool waits and between runs, and runs alone while it decodes. No
//! scheduler action cuts a turn mid-generation. A `HELD` lease sits at a turn
//! boundary already, so `top` takes it at once — the one immediate preemption in
//! the model, mirroring the eviction-at-boundary rule in D3: `HELD` is between
//! turns, so parking it interrupts no generation. An `ACTIVE` turn is only
//! marked and surrenders the slot at its own end. The slot a `top` request is
//! waiting for is marked `Slot::top_reserved`, so no lower request can take what
//! waits for `top`.
//!
//! [`TopControl`] carries the throttle instant across passes and drives the two
//! pass hooks `top_handling` / `top_throttle`. A `top` request never shows a
//! stall badge; the only give-up it takes is its own run-duration bound
//! (`settings.scheduler.top_run_bound_s`, default 2 h) answered `429`.

use std::time::{Duration, Instant};

use crate::scheduler::config::TopThrottle;
use crate::scheduler::engine::{Engine, LeaseState, SessionId};
use crate::scheduler::lease;
use crate::scheduler::pass::{PassHooks, QueuedRequest};
use crate::scheduler::policy::{self, Capability, RunDecision};

/// What a `top` request got when it reached for a slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TopTake {
    /// A `FREE` slot or a lower-class `PARKED` lease: leasable right now.
    Ready(usize),
    /// A lower-class `HELD` lease parked at once for the top (the holder is
    /// between turns), protected for `top_park_s`.
    Parked(usize),
    /// A lower-class `ACTIVE` turn marked: the slot comes at its end and the top
    /// waits for that turn.
    WaitingTurnEnd(usize),
    /// Every lease is at or above the top's level: nothing may be taken, so the
    /// top queues and is ranked by tenant fairness within the level.
    Blocked,
}

impl TopTake {
    /// The slot this take claimed, `None` when nothing could be had.
    pub fn slot(self) -> Option<usize> {
        match self {
            TopTake::Ready(i) | TopTake::Parked(i) | TopTake::WaitingTurnEnd(i) => Some(i),
            TopTake::Blocked => None,
        }
    }
}

pub use crate::scheduler::policy::{is_top_work, level_of};

/// Whether `session` holds no lease, so it needs a slot from this module.
fn needs_slot(engine: &Engine, session: &str) -> bool {
    !engine.slots.iter().any(|s| {
        s.session.as_deref() == Some(session) && s.state != LeaseState::Free
    })
}

/// The candidate slots of one tier for a `top` request at `top_level`: strictly
/// lower levels only (`top` never preempts an equal or higher level), ordered
/// lowest level first, then smallest `ctx_tokens` (cheapest to resume), then
/// slot index. A slot already reserved for another waiting `top` is taken.
fn candidates(engine: &Engine, state: LeaseState, top_level: i32) -> Vec<usize> {
    let mut v: Vec<(i32, u64, usize)> = engine
        .slots
        .iter()
        .filter(|s| s.state == state && !s.top_reserved)
        .filter(|s| {
            s.session
                .as_ref()
                .is_some_and(|id| level_of(engine, id) < top_level)
        })
        .map(|s| (lease::slot_level(engine, s), s.ctx_tokens, s.index))
        .collect();
    v.sort_unstable();
    v.into_iter().map(|(_, _, idx)| idx).collect()
}

/// Reach for a slot for `session`: the spec's four tiers — `FREE`; lower-class
/// `PARKED` (grace ignored); lower-class `HELD` (parked at once, its park
/// protected for `top_park_s`); lower-class `ACTIVE` (marked, the top waits for
/// that turn). Every taken slot is marked `top_reserved`.
pub fn take_slot(engine: &mut Engine, session: &str, now: Instant) -> TopTake {
    // Only `preempt` may reach for another run's lease: a tenant tier above
    // `top`'s level outranks everything yet touches nothing it was not granted.
    if !policy::capabilities_of(engine, session).has(Capability::Preempt) {
        return TopTake::Blocked;
    }
    let top_level = level_of(engine, session);
    // 1. FREE: the requester's own resident KV first, then the smallest ctx.
    if let Some(idx) = engine
        .slots
        .iter()
        .filter(|s| s.state == LeaseState::Free && !s.top_reserved)
        .min_by_key(|s| {
            (
                if s.resident.as_deref() == Some(session) {
                    0
                } else {
                    1
                },
                s.ctx_tokens,
                s.index,
            )
        })
        .map(|s| s.index)
    {
        engine.slots[idx].top_reserved = true;
        return TopTake::Ready(idx);
    }
    // 2. Lower-class PARKED, grace ignored.
    if let Some(idx) = candidates(engine, LeaseState::Parked, top_level).into_iter().next() {
        engine.slots[idx].top_reserved = true;
        return TopTake::Ready(idx);
    }
    // 3. Lower-class HELD: between turns, so it gives the slot at once. The
    //    holder loses the lease; its park waits under top_park_s protection.
    if let Some(idx) = candidates(engine, LeaseState::Held, top_level).into_iter().next() {
        let victim = engine.slots[idx].session.clone();
        if let Some(id) = victim.as_deref() {
            lease::note_evicted(engine, id, now);
        }
        lease::park(engine, idx, now);
        let grace = engine.settings.top_park_s;
        let s = &mut engine.slots[idx];
        s.hard_deadline = Some(now + Duration::from_secs(grace));
        s.top_reserved = true;
        if let Some(id) = victim
            && let Some(sess) = engine.sessions.get_mut(&id)
        {
            sess.slot = None;
        }
        return TopTake::Parked(idx);
    }
    // 4. Lower-class ACTIVE: mark it; the turn finishes and surrenders the slot.
    if let Some(idx) = candidates(engine, LeaseState::Active, top_level).into_iter().next() {
        engine.slots[idx].preempt_marked = true;
        engine.slots[idx].top_reserved = true;
        return TopTake::WaitingTurnEnd(idx);
    }
    TopTake::Blocked
}

/// The `top` give-up: a run-start request whose stored decision's run-duration
/// bound has elapsed. The numbers ride the `429` payload.
pub fn run_bound_expired(
    engine: &Engine,
    req: &QueuedRequest,
    now: Instant,
) -> Option<Vec<(&'static str, String)>> {
    if !req.run_start {
        return None;
    }
    let run = engine.sessions.get(&req.session)?.run.as_ref()?;
    let bound = run.decision.as_ref()?.duration_bound;
    if bound == policy::UNBOUNDED {
        return None;
    }
    let waited = now.saturating_duration_since(run.started);
    if waited < bound {
        return None;
    }
    Some(vec![
        ("waited_s", format!("{}", waited.as_secs())),
        ("bound_s", format!("{}", bound.as_secs())),
    ])
}

/// Whether `session` may disturb `victim` with `cap` — the policy bar every top
/// action clears (`preempt` at a strictly higher level). Without stored
/// decisions the levels alone decide, which is the same bar.
pub fn may_disturb(engine: &Engine, session: &str, victim: &str, cap: Capability) -> bool {
    match (
        policy::decision_of(engine, session),
        policy::decision_of(engine, victim),
    ) {
        (Some(a), Some(b)) => a.may_disturb(b, cap),
        _ => level_of(engine, session) > level_of(engine, victim),
    }
}

/// The engine's `top` state across passes: the shared throttle instant lower
/// work waits for, which slots are reserved for `top`, and whether a run-bound
/// `429` has been answered before.
#[derive(Clone, Debug, Default)]
pub struct TopControl {
    /// While `now < top_free_at` no lower-class turn dispatches: the engine
    /// keeps capacity for the `top` request still waiting for one.
    top_free_at: Option<Instant>,
    /// The first run-bound give-up answered; later ones follow it.
    pub precedent: Option<(SessionId, Instant)>,
    /// Slots parked or marked for a waiting `top` request.
    reserved: Vec<usize>,
}

impl TopControl {
    /// No `top` work seen on this engine yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// Until when lower work waits (`top_free_at`) — tests and the dashboard.
    pub fn top_free_at(&self) -> Option<Instant> {
        self.top_free_at
    }

    /// The slots currently reserved for a waiting `top` request.
    pub fn reserved(&self) -> &[usize] {
        &self.reserved
    }

    /// Whether lower work waits at `now`: the throttle window, a `top` turn
    /// `ACTIVE`, or a `top` tool wait shorter than `top_release_min_s`.
    fn lower_waits(&self, engine: &Engine, now: Instant) -> bool {
        if self.top_free_at.is_some_and(|t| now < t) {
            return true;
        }
        let top_slot = |s: &crate::scheduler::engine::Slot| {
            s.session
                .as_ref()
                .is_some_and(|id| is_top_work(engine, id))
        };
        if engine
            .slots
            .iter()
            .any(|s| s.state == LeaseState::Active && top_slot(s))
        {
            return true;
        }
        engine
            .slots
            .iter()
            .filter(|s| s.state == LeaseState::Held && top_slot(s))
            .any(|s| {
                lease::t_rem(engine, s.index, now)
                    .is_some_and(|r| r < engine.settings.top_release_min_s as f64)
            })
    }

    /// How many lower turns may run beside a `top` run: `exclusive` none,
    /// `cap:n` n of them.
    fn lower_cap(engine: &Engine) -> usize {
        match engine.settings.top_throttle {
            TopThrottle::Exclusive => 0,
            TopThrottle::Cap(n) => n as usize,
        }
    }

    /// Give every waiting `top` request a slot, or hold the engine for it.
    /// Returns what each request got, in queue order.
    pub fn handle(&mut self, engine: &mut Engine, now: Instant) -> Vec<TopTake> {
        // Reservations are re-decided every pass: drop last pass's marks first.
        for idx in std::mem::take(&mut self.reserved) {
            if let Some(s) = engine.slots.get_mut(idx) {
                s.top_reserved = false;
            }
        }
        // So are the preemption marks: a `top` that got another slot, or left,
        // must not cost the marked holder its lease.
        for s in engine.slots.iter_mut() {
            s.preempt_marked = false;
        }
        let waiting: Vec<SessionId> = engine
            .queue
            .iter()
            .filter(|r| is_top_work(engine, &r.session) && needs_slot(engine, &r.session))
            .map(|r| r.session.clone())
            .collect();
        if waiting.is_empty() {
            // Nothing waits for the engine any more: lower work resumes.
            self.top_free_at = None;
            return Vec::new();
        }
        // One shared instant for all top requests of this pass.
        self.top_free_at = Some(now + Duration::from_millis(engine.settings.throttle_top_for_ms));
        let mut out = Vec::new();
        for session in waiting {
            let request = engine
                .queue
                .iter()
                .find(|r| r.session == session)
                .cloned();
            // Past its run bound the request gets its 429 (the pass answers the
            // give-up); before it, every earlier top just waits.
            if request
                .as_ref()
                .is_some_and(|r| run_bound_expired(engine, r, now).is_some())
            {
                self.precedent.get_or_insert((session, now));
                continue;
            }
            let take = take_slot(engine, &session, now);
            if let Some(idx) = take.slot()
                && !self.reserved.contains(&idx)
            {
                self.reserved.push(idx);
            }
            out.push(take);
        }
        out
    }
}

impl PassHooks for TopControl {
    fn top_handling(&mut self, engine: &mut Engine, now: Instant) {
        self.handle(engine, now);
    }

    fn top_throttle(&self, engine: &Engine, req: &QueuedRequest, now: Instant) -> bool {
        if is_top_work(engine, &req.session) {
            // Top never waits, and never throttles itself or another top.
            return false;
        }
        if !self.lower_waits(engine, now) {
            return false;
        }
        let running = engine
            .slots
            .iter()
            .filter(|s| {
                s.state == LeaseState::Active
                    && !s
                        .session
                        .as_ref()
                        .is_some_and(|id| is_top_work(engine, id))
            })
            .count();
        running >= Self::lower_cap(engine)
    }
}

/// Decide one session's run start with the default policy — what the dispatcher
/// does at intake; the tests use it to put real decisions on runs.
pub fn decide_run_start(engine: &mut Engine, session: &str) -> RunDecision {
    let p = policy::DefaultPolicy::new(&engine.settings);
    policy::apply_run_start(engine, &p, session, &policy::RunStartInput::default())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scheduler::engine::Class;
    use crate::scheduler::config::SchedulerSettings;
    use crate::scheduler::lease;
    use crate::scheduler::pass::{
        FairnessLedger, PassSink, QueuedRequest, Stall, StallReason, schedule,
        stall_codes,
    };
    use crate::scheduler::policy::{
        self, DefaultPolicy, LevelOverride, RunStartInput, apply_run_start,
    };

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

    #[derive(Default)]
    struct Sink {
        dispatched: Vec<(String, usize)>,
        stalls: Vec<(String, String)>,
        giveups: Vec<(String, u16)>,
    }
    impl PassSink for Sink {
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

    fn pass(engine: &mut Engine, hooks: &mut dyn PassHooks, now: Instant, sink: &mut Sink) {
        let mut ledger = FairnessLedger::new();
        schedule(engine, &mut ledger, hooks, now, sink);
    }

    /// Put a stored default decision on each session's run, as a run start does.
    fn decide(engine: &mut Engine, ids: &[&str], now: Instant) {
        for id in ids {
            engine
                .sessions
                .get_mut(*id)
                .unwrap()
                .note_request(now, 0.0, false);
            decide_run_start(engine, id);
        }
    }

    /// "Top takes any slot": the tier order, the smallest context within a tier,
    /// and never an equal or higher level.
    #[test]
    fn takes_any_slot() {
        let t = t0();
        // Tier 1: a FREE slot, the requester's own resident KV first.
        let mut engine = eng(3);
        add(&mut engine, "top", Class::Top);
        engine.slots[0].state = LeaseState::Free;
        engine.slots[1].state = LeaseState::Free;
        engine.slots[1].resident = Some("top".to_string());
        assert_eq!(take_slot(&mut engine, "top", t), TopTake::Ready(1));

        // Tier 2: a lower-class PARKED lease, grace ignored.
        let mut engine = eng(1);
        add(&mut engine, "top", Class::Top);
        add(&mut engine, "n", Class::Normal);
        lease::dispatch_turn(&mut engine, 0, "n", t);
        lease::park(&mut engine, 0, t);
        assert_eq!(take_slot(&mut engine, "top", t), TopTake::Ready(0));

        // Tier 3: a lower-class HELD lease parks at once, protected for
        // top_park_s, and its holder loses the lease.
        let mut engine = eng(1);
        add(&mut engine, "top", Class::Top);
        add(&mut engine, "n", Class::Normal);
        lease::dispatch_turn(&mut engine, 0, "n", t);
        lease::hold_for_tools(&mut engine, 0, t, 600.0, 600.0);
        assert_eq!(take_slot(&mut engine, "top", t), TopTake::Parked(0));
        assert_eq!(engine.slots[0].state, LeaseState::Parked);
        assert!(engine.slots[0].top_reserved, "reserved for top");
        assert_eq!(
            engine.slots[0].hard_deadline,
            Some(t + Duration::from_secs(900)),
            "top_park_s protection"
        );
        assert_eq!(engine.sessions["n"].slot, None);

        // Tier 4: an ACTIVE turn is marked, not cut.
        let mut engine = eng(1);
        add(&mut engine, "top", Class::Top);
        add(&mut engine, "n", Class::Normal);
        lease::dispatch_turn(&mut engine, 0, "n", t);
        assert_eq!(take_slot(&mut engine, "top", t), TopTake::WaitingTurnEnd(0));
        assert!(engine.slots[0].preempt_marked);
        assert_eq!(engine.slots[0].state, LeaseState::Active, "no generation cut");

        // Within a tier: the lowest class first, then the smallest ctx.
        let mut engine = eng(3);
        add(&mut engine, "top", Class::Top);
        for (id, class, ctx) in [
            ("h", Class::High, 100u64),
            ("b", Class::Background, 900),
            ("l", Class::Low, 100),
        ] {
            add(&mut engine, id, class);
            engine.sessions.get_mut(id).unwrap().ctx_tokens = ctx;
        }
        for (i, id) in ["h", "b", "l"].iter().enumerate() {
            engine.slots[i].state = LeaseState::Parked;
            engine.slots[i].session = Some((*id).to_string());
            engine.slots[i].ctx_tokens = ctx_of(&engine, id);
        }
        assert_eq!(
            take_slot(&mut engine, "top", t),
            TopTake::Ready(1),
            "background first, whatever its ctx"
        );
        // Take the background's class off the table: only strictly lower levels
        // are candidates, so the next pick is the tier's smallest context.
        engine.sessions.get_mut("b").unwrap().class = Class::Top;
        assert_eq!(
            take_slot(&mut engine, "top", t),
            TopTake::Ready(2),
            "then `low`, the smallest ctx of the rest"
        );

        // "All slots at top level": nothing may be taken, so the request queues.
        // (Two top holders: one session holds one lease.)
        let mut engine = eng(2);
        add(&mut engine, "top", Class::Top);
        add(&mut engine, "other", Class::Top);
        add(&mut engine, "other2", Class::Top);
        lease::dispatch_turn(&mut engine, 0, "other", t);
        lease::dispatch_turn(&mut engine, 1, "other2", t);
        assert_eq!(take_slot(&mut engine, "top", t), TopTake::Blocked);
    }

    fn ctx_of(engine: &Engine, id: &str) -> u64 {
        engine.sessions[id].ctx_tokens
    }

    /// Full-engine preemption ordering: the marked turn ends and the top takes
    /// the slot; the park reservation beats queued lower classes.
    #[test]
    fn preempts_at_the_turn_boundary() {
        let t = t0();
        // All slots ACTIVE with lower-class turns, and a top request arrives.
        let mut engine = eng(2);
        add(&mut engine, "top", Class::Top);
        add(&mut engine, "n1", Class::Normal);
        add(&mut engine, "n2", Class::Normal);
        lease::dispatch_turn(&mut engine, 0, "n1", t);
        lease::dispatch_turn(&mut engine, 1, "n2", t);
        engine.queue.push_back(run_start(req("top", t)));
        let mut top = TopControl::new();
        let takes = top.handle(&mut engine, t);
        assert_eq!(takes, vec![TopTake::WaitingTurnEnd(0)]);
        assert!(engine.slots[0].preempt_marked);
        // Meanwhile the engine is held: no lower turn dispatches.
        assert!(top.top_throttle(&engine, &req("late", t), t));

        // The marked turn ends: the boundary releases the slot, and the top —
        // ranked first — leases it in the same pass.
        lease::apply_turn_marks(&mut engine, 0, at(t, 5));
        assert_eq!(engine.slots[0].state, LeaseState::Free);
        let mut sink = Sink::default();
        let mut ledger = FairnessLedger::new();
        let out = schedule(&mut engine, &mut ledger, &mut top, at(t, 5), &mut sink);
        assert!(
            out.dispatched.iter().any(|(s, _)| s == "top"),
            "the top leases the freed slot: {:?}",
            out.dispatched
        );
        assert!(sink.stalls.iter().all(|(s, c)| !(s == "top" && c == "top_throttle")));
    }

    /// The park reservation and `top_park_s`: a top lease stays reserved for
    /// 900 s against every lower-class request.
    #[test]
    fn top_park_holds_the_slot() {
        let t = t0();
        // A top run ends: its lease parks for top_park_s.
        let mut engine = eng(1);
        add(&mut engine, "top", Class::Top);
        lease::dispatch_turn(&mut engine, 0, "top", t);
        lease::end_run(&mut engine, 0, t);
        assert_eq!(engine.slots[0].state, LeaseState::Parked);
        add(&mut engine, "n", Class::Normal);
        let err = lease::find_slot(&engine, "n", t, &|_| 1.0).unwrap_err();
        assert_eq!(err.kind, lease::FindingBlock::SlotParked);
        assert!(lease::find_slot(&engine, "n", at(t, 901), &|_| 1.0).is_ok());

        // A HELD lease taken by top: the reservation blocks other finders.
        let mut engine = eng(1);
        add(&mut engine, "top", Class::Top);
        add(&mut engine, "n", Class::Normal);
        lease::dispatch_turn(&mut engine, 0, "n", t);
        lease::hold_for_tools(&mut engine, 0, t, 600.0, 600.0);
        assert_eq!(take_slot(&mut engine, "top", t), TopTake::Parked(0));
        let err = lease::find_slot(&engine, "n", t, &|_| 1.0).unwrap_err();
        assert_eq!(err.kind, lease::FindingBlock::NoSlot, "the slot waits for top");
        // The top itself still finds it.
        assert_eq!(lease::find_slot(&engine, "top", t, &|_| 1.0), Ok(0));
    }

    /// "Top throttles lower levels at the turn boundary": lower turns wait while
    /// top work holds the engine, `cap:n` lets n run, a long top tool wait
    /// opens the engine, and several tops share it normally.
    #[test]
    fn throttles_lower_levels() {
        let t = t0();
        // An ACTIVE top turn: every lower turn waits at the proxy; top does not.
        let mut engine = eng(2);
        add(&mut engine, "top", Class::Top);
        add(&mut engine, "n", Class::Normal);
        lease::dispatch_turn(&mut engine, 0, "top", t);
        let top = TopControl::new();
        assert!(top.top_throttle(&engine, &req("n", t), t));
        assert!(!top.top_throttle(&engine, &req("top", t), t));
        assert_eq!(StallReason::TopThrottle.code(), "top_throttle");

        // `cap:2` lets two lower turns run beside the top.
        let s = SchedulerSettings {
            top_throttle: TopThrottle::Cap(2),
            ..Default::default()
        };
        let mut engine = Engine::new("http://e", 3, &s);
        add(&mut engine, "top", Class::Top);
        for id in ["a", "b", "c"] {
            add(&mut engine, id, Class::Normal);
        }
        lease::dispatch_turn(&mut engine, 0, "top", t);
        let top = TopControl::new();
        assert!(!top.top_throttle(&engine, &req("a", t), t), "0 of 2 running");
        lease::dispatch_turn(&mut engine, 1, "a", t);
        assert!(!top.top_throttle(&engine, &req("b", t), t), "1 of 2 running");
        lease::dispatch_turn(&mut engine, 2, "b", t);
        assert!(top.top_throttle(&engine, &req("c", t), t), "cap spent");

        // A top tool wait opens the engine at top_release_min_s (10 s) and
        // closes it again below.
        let mut engine = eng(2);
        add(&mut engine, "top", Class::Top);
        add(&mut engine, "n", Class::Normal);
        lease::dispatch_turn(&mut engine, 0, "top", t);
        lease::hold_for_tools(&mut engine, 0, t, 600.0, 60.0);
        let top = TopControl::new();
        assert!(!top.top_throttle(&engine, &req("n", t), t), "T_rem 60 s opens it");
        // A wait predicted under the release minimum keeps the engine closed.
        lease::hold_for_tools(&mut engine, 0, t, 600.0, 5.0);
        assert!(
            top.top_throttle(&engine, &req("n", t), t),
            "T_rem 5 s is under the 10 s release minimum"
        );

        // Several top sessions share the engine normally among themselves.
        let mut engine = eng(2);
        add(&mut engine, "t1", Class::Top);
        add(&mut engine, "t2", Class::Top);
        lease::dispatch_turn(&mut engine, 0, "t1", t);
        assert!(!top.top_throttle(&engine, &req("t2", t), t));
    }

    /// The hold while a top waits for a slot, and the run-duration give-up.
    #[test]
    fn waits_and_gives_up() {
        let t = t0();
        let s = SchedulerSettings::default();
        assert_eq!((s.top_run_bound_s, s.throttle_top_for_ms), (7200, 5000));

        // A top request arrives while a lower turn is ACTIVE: lower work is held
        // for throttle_top_for_ms and the top shows no stall at all.
        let mut engine = eng(1);
        add(&mut engine, "top", Class::Top);
        add(&mut engine, "n", Class::Normal);
        lease::dispatch_turn(&mut engine, 0, "n", t);
        decide(&mut engine, &["top"], t);
        engine.queue.push_back(run_start(req("top", t)));
        let mut top = TopControl::new();
        let mut sink = Sink::default();
        pass(&mut engine, &mut top, t, &mut sink);
        assert_eq!(top.top_free_at(), Some(at(t, 5)), "shared 5 s hold");
        assert!(sink.stalls.is_empty(), "a top request never stalls");
        assert!(sink.dispatched.is_empty());

        // A lower request waits with top_throttle through the window; the top
        // reports nothing.
        add(&mut engine, "later", Class::Normal);
        engine.queue.push_back(req("later", at(t, 1)));
        let mut sink = Sink::default();
        let mut ledger = FairnessLedger::new();
        let out = schedule(&mut engine, &mut ledger, &mut top, at(t, 1), &mut sink);
        assert!(stall_codes(&out).contains(&("later", "top_throttle")));
        assert!(!stall_codes(&out).iter().any(|(s, _)| *s == "top"));

        // The marked turn ends: the top takes the slot inside the window, and
        // once nothing waits for the engine the hold is gone.
        lease::apply_turn_marks(&mut engine, 0, at(t, 2));
        let mut sink = Sink::default();
        let mut ledger = FairnessLedger::new();
        let out = schedule(&mut engine, &mut ledger, &mut top, at(t, 2), &mut sink);
        assert!(
            out.dispatched.iter().any(|(s, _)| s == "top"),
            "the top takes the freed slot: {:?}",
            out.dispatched
        );
        let mut sink = Sink::default();
        pass(&mut engine, &mut top, at(t, 3), &mut sink);
        assert_eq!(top.top_free_at(), None);

        // The duration bound: an all-top engine keeps a top waiting. At 1 s
        // short of 2 h it just waits; at the bound it is answered a 429 and the
        // precedent is set.
        let mut engine = eng(1);
        add(&mut engine, "top", Class::Top);
        add(&mut engine, "keeper", Class::Top);
        lease::dispatch_turn(&mut engine, 0, "keeper", t);
        decide(&mut engine, &["top"], t);
        engine.queue.push_back(run_start(req("top", t)));
        let mut top = TopControl::new();
        let mut sink = Sink::default();
        pass(&mut engine, &mut top, at(t, 7199), &mut sink);
        assert!(sink.giveups.is_empty(), "short of the bound: it waits");
        assert!(top.precedent.is_none());
        pass(&mut engine, &mut top, at(t, 7200), &mut sink);
        assert_eq!(sink.giveups, vec![("top".to_string(), 429)]);
        assert!(top.precedent.is_some(), "the first answer sets the precedent");
    }

    /// Spec "Top waiting bound": the throttle hold is renewed every pass
    /// while the top request still waits, lower turns resume once it gets
    /// its slot, and a top that waited `top_run_bound_s` is answered 429.
    #[test]
    fn top_wait_bounds() {
        let t = t0();
        // Renewal: a waiting top re-arms the hold each pass; it is not a
        // one-shot 5 s window that expires under a long lower turn.
        let mut engine = eng(1);
        add(&mut engine, "top", Class::Top);
        add(&mut engine, "n", Class::Normal);
        lease::dispatch_turn(&mut engine, 0, "n", t);
        decide(&mut engine, &["top"], t);
        engine.queue.push_back(run_start(req("top", t)));
        let mut top = TopControl::new();
        let mut sink = Sink::default();
        pass(&mut engine, &mut top, t, &mut sink);
        assert_eq!(top.top_free_at(), Some(at(t, 5)));
        pass(&mut engine, &mut top, at(t, 4), &mut sink);
        assert_eq!(top.top_free_at(), Some(at(t, 9)), "renewed while it waits");
        // The top gets the slot (the lower turn ends): the hold is gone and
        // lower work resumes on the next pass.
        lease::apply_turn_marks(&mut engine, 0, at(t, 5));
        let mut ledger = FairnessLedger::new();
        let mut sink = Sink::default();
        let out = schedule(&mut engine, &mut ledger, &mut top, at(t, 5), &mut sink);
        assert!(out.dispatched.iter().any(|(s, _)| s == "top"));
        pass(&mut engine, &mut top, at(t, 6), &mut sink);
        assert_eq!(top.top_free_at(), None, "nothing waits any more");
        // The wait bound: `top_run_bound_s` without a slot answers 429.
        let bound = engine.settings.top_run_bound_s;
        let mut engine = eng(1);
        add(&mut engine, "top", Class::Top);
        add(&mut engine, "keeper", Class::Top);
        lease::dispatch_turn(&mut engine, 0, "keeper", t);
        decide(&mut engine, &["top"], t);
        engine.queue.push_back(run_start(req("top", t)));
        let mut top = TopControl::new();
        let mut sink = Sink::default();
        pass(&mut engine, &mut top, at(t, bound - 1), &mut sink);
        assert!(sink.giveups.is_empty(), "one second short: still waiting");
        pass(&mut engine, &mut top, at(t, bound), &mut sink);
        assert_eq!(sink.giveups, vec![("top".to_string(), 429)]);
    }

    /// Decisions gate the take: `preempt` needs a strictly higher level, and a
    /// tenant tier at 450 outranks `top` without acting like it.
    #[test]
    fn decisions_gate_the_take() {
        let t = t0();
        let mut engine = eng(1);
        add(&mut engine, "top", Class::Top);
        add(&mut engine, "n", Class::Normal);
        decide(&mut engine, &["top", "n"], t);
        lease::dispatch_turn(&mut engine, 0, "n", t);
        assert!(may_disturb(&engine, "top", "n", Capability::Preempt));
        assert!(!may_disturb(&engine, "n", "top", Capability::Preempt));
        assert_eq!(level_of(&engine, "top"), policy::LEVEL_TOP);
        assert!(is_top_work(&engine, "top"));

        // A VIP tier at normal+250: above `top` in order and protection, with no
        // `preempt` grant of its own.
        let p = DefaultPolicy::default();
        engine.session_mut("vip", Class::Normal);
        engine
            .sessions
            .get_mut("vip")
            .unwrap()
            .note_request(t, 0.0, false);
        let d = apply_run_start(
            &mut engine,
            &p,
            "vip",
            &RunStartInput {
                force_priority: Some(LevelOverride::Adjust(250)),
                fairness_weight: 1.0,
                ..Default::default()
            },
        );
        assert_eq!(d.level, policy::LEVEL_NORMAL + 250);
        assert!(!d.is_top() && !is_top_work(&engine, "vip"));
        // It may not park the top's own lease either: nothing is strictly above
        // it in this engine except itself.
        assert_eq!(take_slot(&mut engine, "vip", t), TopTake::Blocked);
    }

    /// A top request whose session already leases a slot needs nothing: its turn
    /// runs straight through, gate aside.
    #[test]
    fn leased_top_is_left_alone() {
        let t = t0();
        let mut engine = eng(1);
        add(&mut engine, "top", Class::Top);
        lease::dispatch_turn(&mut engine, 0, "top", t);
        lease::end_run(&mut engine, 0, t);
        engine.queue.push_back(req("top", t));
        let mut top = TopControl::new();
        assert!(top.handle(&mut engine, t).is_empty());
        assert_eq!(top.top_free_at(), None);
        let mut sink = Sink::default();
        pass(&mut engine, &mut top, t, &mut sink);
        assert_eq!(sink.dispatched, vec![("top".to_string(), 0)]);
        assert_eq!(top.reserved(), &[] as &[usize]);
    }

    /// Two waiting `top` requests never count on the same slot, and a
    /// preemption mark goes once the `top` it was set for got another slot.
    #[test]
    fn two_tops_reserve_two_slots_and_marks_are_re_decided() {
        let t = t0();
        let mut engine = eng(2);
        for id in ["t1", "t2"] {
            add(&mut engine, id, Class::Top);
        }
        for (i, id) in ["n1", "n2"].iter().enumerate() {
            add(&mut engine, id, Class::Normal);
            lease::dispatch_turn(&mut engine, i, id, t);
            lease::hold_for_tools(&mut engine, i, t, 600.0, 600.0);
        }
        engine.queue.push_back(run_start(req("t1", t)));
        engine.queue.push_back(run_start(req("t2", t)));
        let mut top = TopControl::new();
        assert_eq!(
            top.handle(&mut engine, t),
            vec![TopTake::Parked(0), TopTake::Parked(1)]
        );

        let mut engine = eng(1);
        add(&mut engine, "t1", Class::Top);
        add(&mut engine, "n1", Class::Normal);
        lease::dispatch_turn(&mut engine, 0, "n1", t);
        engine.queue.push_back(run_start(req("t1", t)));
        let mut top = TopControl::new();
        top.handle(&mut engine, t);
        assert!(engine.slots[0].preempt_marked);
        engine.queue.clear();
        top.handle(&mut engine, at(t, 1));
        assert!(!engine.slots[0].preempt_marked, "nobody waits for it any more");
    }
}
