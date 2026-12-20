//! The prefill gate (spec `slot-leases`, "Prefill gate"; design D12): a
//! dispatch whose uncached prompt exceeds `prefill_small_tokens` passes a
//! per-engine gate before its prefill may start.
//!
//! Rules, checked in this order:
//!
//! 1. Small prefills (`P ≤ prefill_small_tokens`) bypass the gate entirely.
//! 2. A `top` prefill, or one whose decision carries `bypass_prefill_gate`,
//!    never waits here: nothing the scheduler controls may hold `top` up. It
//!    still occupies an idle gate, so lower prefills queue behind it.
//! 3. **Top rule** — blocked while a `top` turn is `ACTIVE`; during a `top`
//!    tool wait a lower prefill passes only when
//!    `T_stall(P) ≤ T_rem(top) − top_prefill_margin_s`. Never force-passes.
//! 4. **One at a time** per engine, ordered by rank: the pass visits requests
//!    in queue-rank order, and the first eligible one takes the gate; the
//!    rest wait. After `prefill_gate_max_wait_s` waiting, a request passes
//!    anyway (except under the top rule).
//! 5. **Low/background bound** — unboosted `low`/`background` pass only when
//!    no `normal`-or-higher turn is `ACTIVE`, or their stall is under
//!    `low_prefill_max_stall_s`.
//!
//! A gated request keeps its slot assignment: a block leaves the lease state
//! untouched, and the pass holds the slot for it (`Slot::gate_held_for`) so no
//! lower-ranked request is assigned it. The gate frees on the first generated
//! output, the end of the turn or a disconnect; [`PrefillGate::reconcile`]
//! catches any other way a holder can lose its turn.

use std::collections::HashMap;
use std::time::Instant;

use crate::scheduler::engine::{Class, Engine, LeaseState, SessionId};
use crate::scheduler::lease;
use crate::scheduler::pass::{Gate, PassHooks, QueuedRequest, StallReason};

/// One per-engine gate object (see [`PrefillGate::check`]): which session's big prefill is in flight, and
/// since when each request waits at the gate.
#[derive(Clone, Debug, Default)]
pub struct PrefillGate {
    /// The session whose gated prefill is running, with its start time.
    busy: Option<(SessionId, Instant)>,
    /// Requests waiting at the gate, keyed by session: when each first
    /// blocked (the `prefill_gate_max_wait_s` clock).
    waiting: HashMap<SessionId, Instant>,
}

/// The class of a slot's holder, `Normal` when unknown.
fn slot_class(engine: &Engine, slot: &crate::scheduler::engine::Slot) -> Class {
    slot.session
        .as_deref()
        .and_then(|id| engine.sessions.get(id))
        .map(|s| s.class)
        .unwrap_or(Class::Normal)
}

impl PrefillGate {
    /// An idle gate: no prefill in flight, nobody waiting.
    pub fn new() -> Self {
        Self::default()
    }

    /// The session currently holding the gate, if any.
    pub fn busy_session(&self) -> Option<&str> {
        self.busy.as_ref().map(|(s, _)| s.as_str())
    }

    /// Since when this session waits at the gate (dashboard numbers/tests).
    pub fn waited_s(&self, session: &str, now: Instant) -> Option<f64> {
        self.waiting
            .get(session)
            .map(|since| now.saturating_duration_since(*since).as_secs_f64())
    }

    /// Mark a big prefill started out of band (dispatcher wiring, when the
    /// dispatch did not come through [`PrefillGate::check`]).
    pub fn note_prefill_started(&mut self, session: &str, now: Instant) {
        self.busy = Some((session.to_string(), now));
        self.waiting.remove(session);
    }

    /// The first token arrived (or the stream ended): the gate frees up and
    /// the next ranked waiter passes on its next check. Only clears the gate
    /// when the named session holds it.
    pub fn note_prefill_done(&mut self, session: &str) {
        if self.busy.as_ref().is_some_and(|(s, _)| s == session) {
            self.busy = None;
        }
        self.waiting.remove(session);
    }

    /// Free the gate when its holder has no turn in flight any more (a stale
    /// run, a removed slot): the pass calls this before it dispatches, so a
    /// lost holder can never keep every other prefill waiting.
    pub fn reconcile(&mut self, engine: &Engine) {
        let gone = self.busy.as_ref().is_some_and(|(s, _)| {
            !engine
                .slots
                .iter()
                .any(|sl| sl.state == LeaseState::Active && sl.session.as_deref() == Some(s))
        });
        if gone {
            self.busy = None;
        }
        self.waiting
            .retain(|s, _| engine.queue.iter().any(|q| q.session == *s));
    }

    /// May this dispatch's prefill start? `stall` is `T_stall` (tokens over
    /// the measured prefill rate, as in the steal test). Passes record the
    /// gate as busy (big prefills only) and clear the session's wait; blocks
    /// start/keep the `prefill_gate_max_wait_s` clock. A blocked verdict
    /// changes nothing in `engine` — the request keeps its slot assignment.
    pub fn check(
        &mut self,
        engine: &Engine,
        req: &QueuedRequest,
        class: Class,
        now: Instant,
        stall: &dyn Fn(f64) -> f64,
    ) -> Gate {
        let s = &engine.settings;
        if req.uncached_tokens <= s.prefill_small_tokens as u64 {
            self.waiting.remove(&req.session);
            return Gate::Pass;
        }
        let stall_s = stall(req.uncached_tokens as f64);

        // Rule 2: `top` never waits at the gate.
        if class == Class::Top || req.bypass_prefill_gate {
            self.waiting.remove(&req.session);
            if self.busy.is_none() {
                self.busy = Some((req.session.clone(), now));
            }
            return Gate::Pass;
        }

        // Rule 3: top. Every block here is `prefill_gate_top` and never
        // force-passes.
        {
            if engine
                .slots
                .iter()
                .any(|sl| sl.state == LeaseState::Active && slot_class(engine, sl) == Class::Top)
            {
                return Gate::Block(
                    StallReason::PrefillGateTop,
                    vec![
                        ("stall_s", format!("{stall_s:.1}")),
                        ("top", "turn active".to_string()),
                    ],
                );
            }
            if let Some(held) = engine
                .slots
                .iter()
                .find(|sl| sl.state == LeaseState::Held && slot_class(engine, sl) == Class::Top)
            {
                let t_rem = lease::t_rem(engine, held.index, now).unwrap_or(0.0);
                let margin = s.top_prefill_margin_s as f64;
                if stall_s > t_rem - margin {
                    return Gate::Block(
                        StallReason::PrefillGateTop,
                        vec![
                            ("stall_s", format!("{stall_s:.1}")),
                            ("top_t_rem_s", format!("{t_rem:.1}")),
                            ("top_prefill_margin_s", format!("{margin:.0}")),
                        ],
                    );
                }
            }
        }

        // Rules 4 + 5, both reporting `prefill_gate`.
        let mut block = None;
        if let Some((busy, started)) = &self.busy {
            if busy != &req.session {
                block = Some(vec![
                    ("stall_s", format!("{stall_s:.1}")),
                    ("gate_busy_s", format!("{:.0}", now.saturating_duration_since(*started).as_secs_f64())),
                    ("max_wait_s", s.prefill_gate_max_wait_s.to_string()),
                ]);
            }
        } else if class.is_yielding()
            && !req.boosted
            && engine.b_hi() > 0
            && stall_s > s.low_prefill_max_stall_s as f64
        {
            block = Some(vec![
                ("stall_s", format!("{stall_s:.1}")),
                ("low_prefill_max_stall_s", s.low_prefill_max_stall_s.to_string()),
            ]);
        }
        let Some(nums) = block else {
            self.waiting.remove(&req.session);
            self.busy = Some((req.session.clone(), now));
            return Gate::Pass;
        };

        // Forced pass after prefill_gate_max_wait_s waiting (not under the
        // top rule — that returned above).
        let waited = self
            .waiting
            .get(&req.session)
            .map(|since| now.saturating_duration_since(*since).as_secs_f64())
            .unwrap_or(0.0);
        if waited >= s.prefill_gate_max_wait_s as f64 {
            self.waiting.remove(&req.session);
            self.busy = Some((req.session.clone(), now));
            return Gate::Pass;
        }
        self.waiting
            .entry(req.session.clone())
            .or_insert(now);
        Gate::Block(StallReason::PrefillGate, nums)
    }
}

impl PassHooks for PrefillGate {
    fn reconcile_gate(&mut self, engine: &Engine) {
        self.reconcile(engine);
    }

    fn prefill_gate(
        &mut self,
        engine: &Engine,
        req: &QueuedRequest,
        class: Class,
    ) -> Gate {
        self.check(
            engine,
            req,
            class,
            Instant::now(),
            &crate::scheduler::pass::default_stall,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scheduler::config::SchedulerSettings;
    use crate::scheduler::engine::Engine;
    use crate::scheduler::lease;
    use crate::scheduler::pass::{AllowAll, FairnessLedger, PassOutcome, PassSink, Stall, schedule};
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
    fn req(session: &str, arrived: Instant, tokens: u64) -> QueuedRequest {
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
            uncached_tokens: tokens,
            reserve_tokens: 0,
            no_kv_guard: false,
            bypass_prefill_gate: false,
            boosted: false,
        }
    }
    fn stall(_: f64) -> f64 {
        10.0
    }

    #[derive(Default)]
    struct VecSink {
        dispatched: Vec<(String, usize)>,
        stalls: Vec<(String, String)>,
    }
    impl PassSink for VecSink {
        fn dispatch(&mut self, session: &str, slot: usize) {
            self.dispatched.push((session.to_string(), slot));
        }
        fn stall(&mut self, session: &str, stall: Stall) {
            self.stalls.push((session.to_string(), stall.reason.code().to_string()));
        }
    }

    #[test]
    fn small_prefills_skip_the_gate() {
        let t = t0();
        let mut g = PrefillGate::new();
        let engine = eng(2);
        // prefill_small_tokens default 2000: at and under pass, even while
        // the gate is busy with someone else's big prefill.
        g.note_prefill_started("other", t);
        assert_eq!(g.check(&engine, &req("a", t, 2000), Class::Normal, t, &stall), Gate::Pass);
        assert_eq!(g.check(&engine, &req("b", t, 10), Class::Normal, t, &stall), Gate::Pass);
        assert_eq!(g.busy_session(), Some("other"), "small prefills never take the gate");
        // One over the threshold waits behind "other".
        assert_eq!(
            code_of(&g.check(&engine, &req("c", t, 2001), Class::Normal, t, &stall)),
            Some(StallReason::PrefillGate)
        );
    }

    // Helper: compare only the code of a Gate::Block.
    fn code_of(g: &Gate) -> Option<StallReason> {
        match g {
            Gate::Pass => None,
            Gate::Block(code, _) => Some(*code),
        }
    }

    #[test]
    fn serialization_by_rank() {
        // "Big prefill serialized": two cold 100k sessions admitted together
        // prefill one at a time, higher rank first.
        let t = t0();
        let mut engine = eng(2);
        add(&mut engine, "a", Class::Normal);
        add(&mut engine, "b", Class::Normal);
        engine.queue.push_back(req("a", t, 100_000));
        let mut late = req("b", at(t, 1), 100_000);
        late.arrived_at = at(t, 1);
        engine.queue.push_back(late);
        let mut gate = PrefillGate::new();
        let mut sink = VecSink::default();
        let mut ledger = FairnessLedger::new();
        let out = schedule(&mut engine, &mut ledger, &mut gate, t, &mut sink);
        assert_eq!(out.dispatched, vec![("a".to_string(), 0)], "rank first takes the gate");
        assert_eq!(gate.busy_session(), Some("a"));
        assert_eq!(
            crate::scheduler::pass::stall_codes(&out),
            vec![("b", "prefill_gate")],
            "the second waits at the gate"
        );
        // b found a slot (1) but keeps only its queue place; the slot is untouched.
        assert_eq!(engine.slots[1].state, LeaseState::Free, "a gate hold does not claim the slot");

        // A second pass while a's prefill runs: b still waits.
        let mut sink = VecSink::default();
        let out = schedule(&mut engine, &mut ledger, &mut gate, at(t, 3), &mut sink);
        assert!(out.dispatched.is_empty());
        assert_eq!(crate::scheduler::pass::stall_codes(&out), vec![("b", "prefill_gate")]);

        // a's first token arrives: b's prefill starts on the next pass.
        gate.note_prefill_done("a");
        let mut sink = VecSink::default();
        let out = schedule(&mut engine, &mut ledger, &mut gate, at(t, 6), &mut sink);
        assert_eq!(out.dispatched, vec![("b".to_string(), 1)]);
        assert_eq!(gate.busy_session(), Some("b"));
        assert!(out.stalls.is_empty());
    }

    #[test]
    fn top_blocks_lower_prefills() {
        let t = t0();
        // A top turn ACTIVE: any lower prefill reports prefill_gate_top.
        let mut engine = eng(2);
        add(&mut engine, "boss", Class::Top);
        add(&mut engine, "q", Class::High);
        lease::dispatch_turn(&mut engine, 0, "boss", t);
        let mut g = PrefillGate::new();
        let gate = g.check(&engine, &req("q", t, 50_000), Class::High, t, &stall);
        assert_eq!(code_of(&gate), Some(StallReason::PrefillGateTop));

        // A top prefill is not blocked by its own rule.
        add(&mut engine, "boss2", Class::Top);
        assert_eq!(
            g.check(&engine, &req("boss2", t, 50_000), Class::Top, t, &stall),
            Gate::Pass
        );

        // During a top tool wait: the margin rule. stall 10 s, margin 5 s ⇒
        // passes while T_rem(top) ≥ 15 s, blocks below.
        let mut engine = eng(2);
        add(&mut engine, "boss", Class::Top);
        add(&mut engine, "q", Class::Normal);
        lease::dispatch_turn(&mut engine, 0, "boss", t);
        lease::hold_for_tools(&mut engine, 0, t, 100.0, 30.0);
        let mut g2 = PrefillGate::new();
        let stall25 = |_: f64| 25.0;
        assert_eq!(
            code_of(&g2.check(&engine, &req("q", t, 50_000), Class::Normal, t, &stall25)),
            None,
            "T_rem 30 s leaves room for a 25 s stall with 5 s margin"
        );
        g2.note_prefill_done("q");
        let late = at(t, 10); // Lindy T_rem now 20 s: 25 > 20 − 5
        assert_eq!(
            code_of(&g2.check(&engine, &req("q", late, 50_000), Class::Normal, late, &stall25)),
            Some(StallReason::PrefillGateTop),
            "stall does not fit inside T_rem − margin"
        );
    }

    #[test]
    fn bypass_skips_the_whole_gate() {
        let t = t0();
        let mut engine = eng(3);
        add(&mut engine, "boss", Class::Top);
        add(&mut engine, "q", Class::Normal);
        lease::dispatch_turn(&mut engine, 0, "boss", t);
        let mut q = req("q", t, 50_000);
        q.bypass_prefill_gate = true;
        let mut g = PrefillGate::new();
        // Skips the top block...
        assert_eq!(g.check(&engine, &q, Class::Normal, t, &stall), Gate::Pass);
        // ...and one-at-a-time: neither a bypasser nor `top` waits behind q.
        let mut r = req("r", at(t, 1), 50_000);
        r.bypass_prefill_gate = true;
        assert_eq!(g.check(&engine, &r, Class::Normal, t, &stall), Gate::Pass);
        assert_eq!(g.check(&engine, &req("boss2", t, 50_000), Class::Top, t, &stall), Gate::Pass);
        // A holder with no turn in flight frees the gate by itself.
        g.reconcile(&engine);
        assert!(g.busy.is_none(), "q never got a lease");
        // A plain wait never force-passes under the top rule: even past
        // prefill_gate_max_wait_s a plain request under an ACTIVE top stays.
        let mut plain = PrefillGate::new();
        plain.waiting.insert("q".to_string(), t);
        assert_eq!(
            code_of(&plain.check(&engine, &req("q", t, 50_000), Class::Normal, at(t, 500), &stall)),
            Some(StallReason::PrefillGateTop)
        );
    }

    #[test]
    fn low_background_bound() {
        let t = t0();
        let s = SchedulerSettings::default(); // low_prefill_max_stall_s 5
        assert_eq!(s.low_prefill_max_stall_s, 5);
        let mut engine = eng(3);
        add(&mut engine, "normal", Class::Normal);
        lease::dispatch_turn(&mut engine, 0, "normal", t);
        let mut g = PrefillGate::new();
        // low, normal turn ACTIVE, stall 10 > 5: blocked.
        assert_eq!(
            code_of(&g.check(&engine, &req("lo", t, 50_000), Class::Low, t, &stall)),
            Some(StallReason::PrefillGate)
        );
        // background likewise (D12: both yielding classes take this bound).
        assert_eq!(
            code_of(&g.check(&engine, &req("bg", t, 50_000), Class::Background, t, &stall)),
            Some(StallReason::PrefillGate)
        );
        // A boosted low run is not "unboosted" any more: it passes.
        let mut boosted = req("lo", t, 50_000);
        boosted.boosted = true;
        let mut g2 = PrefillGate::new();
        assert_eq!(g2.check(&engine, &boosted, Class::Low, t, &stall), Gate::Pass);
        g2.note_prefill_done("lo");
        // No normal-or-higher turn ACTIVE: the bound lifts.
        let mut quiet = eng(2);
        add(&mut quiet, "idle", Class::Low);
        assert_eq!(
            g2.check(&quiet, &req("lo2", t, 50_000), Class::Low, t, &stall),
            Gate::Pass
        );
        // Stall under the bound passes even beside a normal turn.
        let small_stall = |_: f64| 3.0;
        let mut g3 = PrefillGate::new();
        assert_eq!(
            g3.check(&engine, &req("lo3", t, 50_000), Class::Low, t, &small_stall),
            Gate::Pass
        );
    }

    #[test]
    fn forced_pass_after_max_wait() {
        let t = t0();
        let s = SchedulerSettings::default(); // prefill_gate_max_wait_s 120
        assert_eq!(s.prefill_gate_max_wait_s, 120);
        let engine = eng(2);
        let mut g = PrefillGate::new();
        g.note_prefill_started("hog", t);
        // First block starts the clock.
        assert_eq!(
            code_of(&g.check(&engine, &req("q", t, 50_000), Class::Normal, t, &stall)),
            Some(StallReason::PrefillGate)
        );
        // At 119 s it still waits.
        assert_eq!(
            code_of(&g.check(&engine, &req("q", t, 50_000), Class::Normal, at(t, 119), &stall)),
            Some(StallReason::PrefillGate)
        );
        // At 120 s it passes anyway, hog still holding its own stream.
        assert_eq!(g.check(&engine, &req("q", t, 50_000), Class::Normal, at(t, 120), &stall), Gate::Pass);
        assert_eq!(g.busy_session(), Some("q"), "the forced pass takes the gate");
        assert_eq!(g.waited_s("q", at(t, 121)), None);
    }

    #[test]
    fn gated_keeps_slot_and_engine_untouched() {
        // A block leaves engine state exactly as it was — the pass's slot
        // finding ran on &Engine and nothing here mutates it.
        let t = t0();
        let mut g = PrefillGate::new();
        g.note_prefill_started("hog", t);
        let mut engine2 = eng(2);
        add(&mut engine2, "hog", Class::Normal);
        lease::dispatch_turn(&mut engine2, 0, "hog", t);
        let out: PassOutcome = {
            let mut sink = VecSink::default();
            let mut ledger = FairnessLedger::new();
            engine2.queue.push_back(req("q", t, 50_000));
            schedule(&mut engine2, &mut ledger, &mut g, t, &mut sink)
        };
        assert!(out.dispatched.is_empty());
        assert_eq!(crate::scheduler::pass::stall_codes(&out), vec![("q", "prefill_gate")]);
        // q found slot 1, then the gate held it: the pass never claimed the
        // slot, so the assignment (and hog's lease) are intact.
        assert_eq!(engine2.slots[0].state, LeaseState::Active);
        assert_eq!(engine2.slots[0].session.as_deref(), Some("hog"));
        assert_eq!(engine2.slots[1].state, LeaseState::Free, "a gate hold claims nothing");
        assert_eq!(engine2.queue.len(), 1, "q stays queued with its place");
        let _ = AllowAll;
    }
}
