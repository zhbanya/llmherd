//! The lease lifecycle: the state machine transitions, the slot finding
//! order, the steal test, borrowed leases and the anti-thrash guards
//! (spec `slot-leases`).
//!
//! Everything here is a pure function over [`Engine`] state plus a `now` —
//! no I/O, no timers. The dispatcher (slice 2.5) calls these from the stream
//! lifecycle; the per-engine timer calls [`expire_leases`] at
//! [`Engine::time_to_next_expiry`]. The `park grace` of a parked lease is held
//! in `Slot::hard_deadline`, so finding and expiry read the same clock.

use std::time::{Duration, Instant};

use crate::scheduler::config::SchedulerSettings;
use crate::scheduler::engine::{Class, Engine, LeaseState, SessionId};
use crate::scheduler::policy::{self, Capability};

/// Park grace for a class: how long a parked lease is reserved for its
/// holder's return. `top` reserves `top_park_s`; `low`/`background` park
/// without grace by default.
pub fn park_grace_s(settings: &SchedulerSettings, class: Class) -> u64 {
    match class {
        Class::Top => settings.top_park_s,
        Class::High => settings.park_grace_s.high,
        Class::Normal => settings.park_grace_s.normal,
        Class::Low => settings.park_grace_s.low,
        Class::Background => settings.park_grace_s.background,
    }
}

/// The session's class, `Normal` for a session the engine has not filed yet.
/// The level a slot's holder protects it at.
pub fn slot_level(engine: &Engine, slot: &crate::scheduler::engine::Slot) -> i32 {
    engine.decision_level(slot.session.as_deref().unwrap_or_default())
}

/// Whether a request at `level` may take this `PARKED` lease: past its grace,
/// or within grace of a strictly lower LEVEL.
pub fn parked_takeable(
    engine: &Engine,
    slot: &crate::scheduler::engine::Slot,
    level: i32,
    now: Instant,
) -> bool {
    slot.state == LeaseState::Parked
        && (slot.hard_deadline.is_none_or(|d| d <= now) || slot_level(engine, slot) < level)
}

fn class_of(engine: &Engine, session: &str) -> Class {
    engine
        .sessions
        .get(session)
        .map(|s| s.class)
        .unwrap_or(Class::Normal)
}

/// Grant `session` the slot and start a turn on it (`ACTIVE`). Works from
/// `FREE`, from the holder's own `PARKED` lease (parked-holder rule) and from
/// the holder's `HELD` lease (tool-wait return). Sets the slot's resident KV
/// owner to the new holder — a previous resident's warmth dies here.
///
/// At most one lease per session: any other slot this session still holds
/// (e.g. an orphaned `ACTIVE` lease whose stream died without a disconnect
/// notice) is released first, so one run can never hold two slots.
pub fn dispatch_turn(engine: &mut Engine, slot: usize, session: &str, now: Instant) {
    let orphans: Vec<usize> = engine
        .slots
        .iter()
        .filter(|s| s.index != slot && s.session.as_deref() == Some(session))
        .map(|s| s.index)
        .collect();
    for idx in orphans {
        release_slot(engine, idx, now);
    }
    // Whoever held this slot before holds no lease any more.
    clear_holder(engine, slot, session);
    // A lender that got a slot has its capacity back: the borrow is settled.
    for s in engine.slots.iter_mut() {
        if s.index != slot && s.borrowed_from.as_deref() == Some(session) {
            s.borrowed_from = None;
            s.reclaim_marked = false;
        }
    }
    let ctx = engine
        .sessions
        .get(session)
        .map(|s| s.ctx_tokens)
        .unwrap_or(0);
    {
        let s = &mut engine.slots[slot];
        // The borrower's own next turn keeps the borrow; a new holder ends it.
        if s.session.as_deref() != Some(session) {
            s.borrowed_from = None;
        }
        s.state = LeaseState::Active;
        s.session = Some(session.to_string());
        s.state_since = Some(now);
        s.expected_return = None;
        s.expected_wait_s = None;
        s.hard_deadline = None;
        s.resident = Some(session.to_string());
        s.ctx_tokens = ctx;
        s.evict_marked = false;
        s.preempt_marked = false;
        s.reclaim_marked = false;
        s.top_reserved = false;
        s.produced = false;
    }
    if let Some(sess) = engine.sessions.get_mut(session) {
        sess.state = crate::scheduler::engine::SessionState::Active;
        sess.slot = Some(slot);
    }
    engine.note_lease_change(now);
}

/// Drop the `slot` pointer of a session whose lease on `slot` ends because
/// `next` takes it over (or nobody does, `""`).
fn clear_holder(engine: &mut Engine, slot: usize, next: &str) {
    let Some(prev) = engine.slots[slot].session.clone() else {
        return;
    };
    if prev != next
        && let Some(sess) = engine.sessions.get_mut(&prev)
        && sess.slot == Some(slot)
    {
        sess.slot = None;
    }
}

/// A turn of the holder ended with tool calls: the lease becomes `HELD`.
/// `timeout_s` is the tool-wait bound (the request's `X-Tool-Timeout`, else
/// `default_tool_timeout_s` — `predict.rs` later), `pred_wait_s` the predicted
/// wait (`T_pred`). The hard deadline is `now + timeout + network_grace_s`, so
/// a dead harness cannot pin the slot forever.
pub fn hold_for_tools(
    engine: &mut Engine,
    slot: usize,
    now: Instant,
    timeout_s: f64,
    pred_wait_s: f64,
) {
    let grace = engine.settings.network_grace_s as f64;
    {
        let s = &mut engine.slots[slot];
        s.state = LeaseState::Held;
        s.state_since = Some(now);
        s.expected_return = Some(now + Duration::from_secs_f64(pred_wait_s.max(0.0)));
        s.expected_wait_s = Some(pred_wait_s.max(0.0));
        s.hard_deadline = Some(now + Duration::from_secs_f64(timeout_s.max(0.0) + grace));
    }
    if let Some(sess) = s_session_mut(engine, slot) {
        sess.state = crate::scheduler::engine::SessionState::ToolWait;
    }
    engine.note_lease_change(now);
}

/// Park the slot's lease: run end or deadline pass. The park starts now and is
/// protected for `park_grace_s[class]` (spec "Park grace per class"); the
/// grace end rides in `hard_deadline` so the engine timer wakes on it.
pub fn park(engine: &mut Engine, slot: usize, now: Instant) {
    let class = match engine.slots[slot].session.as_deref() {
        Some(id) => class_of(engine, id),
        None => Class::Normal,
    };
    let grace = park_grace_s(&engine.settings, class);
    {
        let s = &mut engine.slots[slot];
        s.state = LeaseState::Parked;
        s.state_since = Some(now);
        s.expected_return = None;
        s.expected_wait_s = None;
        s.hard_deadline = Some(now + Duration::from_secs(grace));
        s.borrowed_from = None;
        s.evict_marked = false;
        s.preempt_marked = false;
        s.reclaim_marked = false;
    }
    engine.note_lease_change(now);
}

/// The holder's run ended (a response with no tool calls): its lease parks. A
/// borrowed slot whose lender waits for it goes back instead — the run end is
/// the borrower's turn boundary, and a park grace would hold the lender out.
pub fn end_run(engine: &mut Engine, slot: usize, now: Instant) {
    if engine.slots[slot].reclaim_marked {
        release_slot(engine, slot, now);
        return;
    }
    park(engine, slot, now);
}

/// Move every `HELD` lease past its hard deadline to `PARKED` (spec "Hard
/// deadline parks the lease"). The timer pass calls this before finding, so a
/// park fires without traffic. Returns the slots that changed.
pub fn expire_leases(engine: &mut Engine, now: Instant) -> Vec<usize> {
    let expired: Vec<usize> = engine
        .slots
        .iter()
        .filter(|s| s.state == LeaseState::Held)
        .filter(|s| s.hard_deadline.is_some_and(|d| d <= now))
        .map(|s| s.index)
        .collect();
    for idx in expired.iter() {
        park(engine, *idx, now);
    }
    expired
}

/// Mark the slot's `ACTIVE` turn as having produced upstream bytes (response
/// head or first token): the stale-run safety net never touches it again.
pub fn note_produced(engine: &mut Engine, session: &str) {
    if let Some(s) = engine
        .slots
        .iter_mut()
        .find(|s| s.state == LeaseState::Active && s.session.as_deref() == Some(session))
    {
        s.produced = true;
    }
}

/// Safety net for orphaned `ACTIVE` leases: a granted turn that produced
/// nothing (no response head, no first token) for `stale_run_timeout_s` is a
/// stream whose client or upstream died without the disconnect path firing —
/// a `top` one would throttle the engine forever. Park it (resident KV kept).
/// A turn that produced output, or one still inside the window, is untouched:
/// while ACTIVE leases are healthy this never fires. The bound covers a turn
/// that never answered at all: the first upstream byte stands it down for
/// good — a stream that goes silent mid-response is the stream read's timeout,
/// not this net's case (spec "Stale run bound covers silence only").
pub fn expire_stale_runs(engine: &mut Engine, now: Instant) -> Vec<usize> {
    let bound = engine.settings.stale_run_timeout_s;
    let stale: Vec<usize> = engine
        .slots
        .iter()
        .filter(|s| s.state == LeaseState::Active && !s.produced)
        .filter(|s| {
            s.state_since
                .is_some_and(|t| now.saturating_duration_since(t) >= Duration::from_secs(bound))
        })
        .map(|s| s.index)
        .collect();
    for idx in stale.iter() {
        park(engine, *idx, now);
    }
    stale
}

/// Release a slot to `FREE`. The holder's KV stays resident (`resident`) until
/// another session leases the slot or the warm estimate marks it cold.
pub fn release_slot(engine: &mut Engine, slot: usize, now: Instant) {
    clear_holder(engine, slot, "");
    {
        let s = &mut engine.slots[slot];
        s.resident = s.session.clone();
        s.session = None;
        s.state = LeaseState::Free;
        s.state_since = Some(now);
        s.expected_return = None;
        s.expected_wait_s = None;
        s.hard_deadline = None;
        s.borrowed_from = None;
        s.evict_marked = false;
        s.preempt_marked = false;
        s.reclaim_marked = false;
    }
    engine.note_lease_change(now);
}

/// The harness of a leased session disconnected: the lease becomes `FREE`, the
/// resident KV stays (spec "Disconnect frees the lease"). Returns the slot it
/// held. A session with no lease is a no-op returning `None`.
pub fn disconnect(engine: &mut Engine, session: &str, now: Instant) -> Option<usize> {
    let slot = engine
        .slots
        .iter()
        .find(|s| s.session.as_deref() == Some(session))
        .map(|s| s.index);
    if let Some(idx) = slot {
        release_slot(engine, idx, now);
    }
    if let Some(sess) = engine.sessions.get_mut(session) {
        sess.note_disconnect(now);
    }
    slot
}

/// The session's own `PARKED`, not-yet-taken slot: under the parked-holder
/// rule its next turn re-leases it without queueing. A slot reserved for a
/// waiting `top` request is not the holder's any more (`top.rs`).
pub fn parked_holder(engine: &Engine, session: &str) -> Option<usize> {
    engine
        .slots
        .iter()
        .find(|s| {
            s.state == LeaseState::Parked
                && s.session.as_deref() == Some(session)
                && !s.top_reserved
        })
        .map(|s| s.index)
}

/// The slot's holder is returning from a tool wait (`HELD`): re-lease it.
/// A convenience over [`dispatch_turn`] for the returning-holder dispatch.
pub fn held_holder(engine: &Engine, session: &str) -> Option<usize> {
    engine
        .slots
        .iter()
        .find(|s| s.state == LeaseState::Held && s.session.as_deref() == Some(session))
        .map(|s| s.index)
}

fn s_session_mut(engine: &mut Engine, slot: usize) -> Option<&mut crate::scheduler::engine::Session> {
    let id = engine.slots[slot].session.clone()?;
    engine.sessions.get_mut(&id)
}

/// Remaining tool-wait time `T_rem` of a `HELD` lease at `now`, with Lindy
/// growth: `min(deadline - now, max(T_pred - elapsed, lindy_factor × elapsed))`.
/// A wait older than its prediction keeps growing (a 5 s prediction running
/// 40 s reads 40 s), capped at the hard deadline.
pub fn t_rem(engine: &Engine, slot: usize, now: Instant) -> Option<f64> {
    let s = engine.slots.get(slot)?;
    if s.state != LeaseState::Held {
        return None;
    }
    let since = s.state_since?;
    let elapsed = now.saturating_duration_since(since).as_secs_f64();
    let pred = s.expected_wait_s.unwrap_or(0.0);
    let lindy = engine.settings.lindy_factor;
    let grown = (pred - elapsed).max(lindy * elapsed);
    Some(match s.hard_deadline {
        Some(d) => d.saturating_duration_since(now)
            .as_secs_f64()
            .min(grown),
        None => grown,
    })
}

/// Why a steal was refused. `ClassBar` = class rule forbids it (victim at or
/// above the requester, or `top` victim); `BackgroundNever` = a background
/// requester never steals; `TooShort` = the steal test does not pay;
/// `VictimImmune` = the victim is inside `evict_immunity_s`; `Budget` = the
/// engine's eviction/steal budget is spent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StealBlock {
    ClassBar,
    BackgroundNever,
    TooShort,
    VictimImmune,
    Budget,
}

/// The steal factor `k` for `requester` taking a hold of `victim`, `None` when
/// the pair may never steal. Runs compare by policy LEVEL and the `steal_held`
/// grant, never by bare class (spec "Pluggable priority policy"): the run's own
/// `steal_k` (`k_same`) against an equal level, `k_high` against a lower one,
/// and k = 0 against a lower level that yields (`low`/`background`). `top`
/// leases are never stolen; `top` itself takes HELD leases through `top.rs`.
pub fn steal_k(engine: &Engine, requester: &str, victim: &str) -> Option<u64> {
    if !policy::capabilities_of(engine, requester).has(Capability::StealHeld)
        || policy::is_top_work(engine, victim)
    {
        return None;
    }
    let (r, v) = (engine.decision_level(requester), engine.decision_level(victim));
    match v.cmp(&r) {
        std::cmp::Ordering::Greater => None,
        std::cmp::Ordering::Equal => Some(
            policy::decision_of(engine, requester)
                .map_or(engine.settings.k_same as u64, |d| d.steal_k),
        ),
        std::cmp::Ordering::Less if engine.effective_class(victim).is_yielding() => Some(0),
        std::cmp::Ordering::Less => Some(engine.settings.k_high as u64),
    }
}

/// The steal test: a request may take session v's `HELD` lease only when
/// `T_rem(v) ≥ k · T_stall(ctx_v) + min_steal_s`. `stall(tokens)` is
/// `T_stall` (from `EngineRates::t_stall` or any measured-rate closure).
/// Checks run in the spec's fixed finding order: value, budget, immunity.
pub fn steal_test(
    engine: &Engine,
    requester: &str,
    victim_slot: usize,
    now: Instant,
    stall: &dyn Fn(f64) -> f64,
) -> Result<(), StealBlock> {
    let slot = engine.slots.get(victim_slot).ok_or(StealBlock::ClassBar)?;
    if slot.state != LeaseState::Held {
        return Err(StealBlock::ClassBar);
    }
    let victim = slot.session.clone().unwrap_or_default();
    if !policy::capabilities_of(engine, requester).has(Capability::StealHeld) {
        return Err(StealBlock::BackgroundNever);
    }
    let k = steal_k(engine, requester, &victim).ok_or(StealBlock::ClassBar)?;
    // Value first: a hold that is not worth stealing reads `slot_held_for_return`.
    let t_rem = t_rem(engine, victim_slot, now).unwrap_or(0.0);
    let ctx = engine
        .sessions
        .get(&victim)
        .map(|s| s.ctx_tokens)
        .unwrap_or(slot.ctx_tokens);
    let need = k as f64 * stall(ctx as f64) + engine.settings.min_steal_s as f64;
    if t_rem < need {
        return Err(StealBlock::TooShort);
    }
    if !policy::is_top_work(engine, requester) && !engine.eviction_budget_left(now) {
        return Err(StealBlock::Budget);
    }
    if engine
        .sessions
        .get(&victim)
        .and_then(|s| s.immune_until)
        .is_some_and(|u| u > now)
    {
        return Err(StealBlock::VictimImmune);
    }
    Ok(())
}

/// Take a `HELD` lease after the steal test passes: the requester becomes the
/// holder, the slot is marked `borrowed_from = victim`, and a non-top steal
/// spends one eviction-budget unit. Returns the victim session. It is NOT
/// queued here: it is still in its tool wait, and it enters the queue when its
/// own request arrives (a placeholder could be granted a slot nobody uses).
pub fn steal_lease(
    engine: &mut Engine,
    requester: &str,
    victim_slot: usize,
    now: Instant,
    stall: &dyn Fn(f64) -> f64,
) -> Result<SessionId, StealBlock> {
    let victim = engine.slots[victim_slot]
        .session
        .clone()
        .unwrap_or_default();
    let exempt = policy::is_top_work(engine, requester);
    steal_test(engine, requester, victim_slot, now, stall)?;
    dispatch_turn(engine, victim_slot, requester, now);
    engine.slots[victim_slot].borrowed_from = Some(victim.clone());
    if !exempt {
        engine.spend_eviction(now);
    }
    Ok(victim)
}

/// The slot `lender`'s lease was stolen from under, while the borrower still
/// holds it (`ACTIVE` or `HELD`).
pub fn borrowed_slot(engine: &Engine, lender: &str) -> Option<usize> {
    engine
        .slots
        .iter()
        .find(|s| s.borrowed_from.as_deref() == Some(lender) && s.state.is_busy())
        .map(|s| s.index)
}

/// Re-decide the reclaim marks for this pass (spec "Borrowed leases return the
/// slot"): a lender waiting in the queue marks the slot it lent, and gets it at
/// the borrower's next turn boundary. A lender that left the queue marks
/// nothing, so a borrower never loses its slot for nobody.
pub fn mark_reclaims(engine: &mut Engine) {
    for s in engine.slots.iter_mut() {
        s.reclaim_marked = false;
    }
    let lenders: Vec<SessionId> = engine
        .queue
        .iter()
        .filter(|q| q.reclaim)
        .map(|q| q.session.clone())
        .collect();
    for lender in lenders {
        if let Some(idx) = borrowed_slot(engine, &lender) {
            engine.slots[idx].reclaim_marked = true;
        }
    }
}

/// Give a borrowed slot back at the borrower's turn boundary: the borrower
/// loses the lease (it goes cold and queues mid-run with its next request) and
/// the slot is `FREE` for the lender, which ranks first in its class.
pub fn release_borrower(engine: &mut Engine, slot: usize, now: Instant) {
    release_slot(engine, slot, now);
}

/// What a turn-boundary mark did when it took effect.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MarkEffect {
    /// The evicted session: the caller re-queues it (cold resume is decided
    /// by the warm estimate in `admit.rs`, slice 6).
    Evicted(SessionId),
    /// The borrower gave the borrowed slot back; the next pass grants it to the
    /// lender, which ranks first in its class.
    Reclaimed {
        slot: usize,
        lender: SessionId,
        borrower: SessionId,
    },
    /// A marked preemption released the slot at the boundary (`top.rs` later
    /// fills in the new holder).
    Preempted(SessionId),
}

/// Apply the turn-boundary marks of one slot. Call this when the slot's turn
/// ends, after the response decided HELD/PARKED — never mid-generation
/// (spec "Turn-boundary discipline"). Reclaim applies before eviction: the
/// lender's claim is the whole reason the borrow existed.
pub fn apply_turn_marks(engine: &mut Engine, slot: usize, now: Instant) -> Vec<MarkEffect> {
    let mut effects = Vec::new();
    {
        let s = &engine.slots[slot];
        if s.reclaim_marked {
            if let (Some(lender), Some(borrower)) = (s.borrowed_from.clone(), s.session.clone()) {
                release_borrower(engine, slot, now);
                effects.push(MarkEffect::Reclaimed {
                    slot,
                    lender,
                    borrower,
                });
                return effects;
            }
            engine.slots[slot].reclaim_marked = false;
        }
    }
    let (evict, preempt) = {
        let s = &engine.slots[slot];
        (s.evict_marked, s.preempt_marked)
    };
    if evict {
        let holder = engine.slots[slot].session.clone();
        if let Some(h) = holder {
            evict_now(engine, slot, &h, now);
            effects.push(MarkEffect::Evicted(h));
        }
    }
    if preempt && engine.slots[slot].state != LeaseState::Free {
        let holder = engine.slots[slot].session.clone();
        if let Some(h) = holder {
            note_evicted(engine, &h, now);
            release_slot(engine, slot, now);
            effects.push(MarkEffect::Preempted(h));
        }
    }
    effects
}

/// Evict `session` from `slot` now (its turn boundary): spend the budget, stamp
/// the session and free the slot. The cache stays resident.
pub fn evict_now(engine: &mut Engine, slot: usize, session: &str, now: Instant) {
    engine.spend_eviction(now);
    note_evicted(engine, session, now);
    release_slot(engine, slot, now);
}

/// `session` just lost its lease to an eviction or a preemption: stamp
/// `evicted_at` and make its next grant a resumption. Its immunity starts only
/// on re-admission ([`note_readmitted`]) — before that it is not a steal target
/// anyway.
pub fn note_evicted(engine: &mut Engine, session: &str, now: Instant) {
    if let Some(s) = engine.sessions.get_mut(session) {
        s.evicted_at = Some(now);
        s.resume_pending = true;
    }
}

/// `session` was re-admitted after an eviction: it is immune from *steal* for
/// `evict_immunity_s` (never from `low`/`background` eviction — that path
/// ignores this mark).
pub fn note_readmitted(engine: &mut Engine, session: &str, now: Instant) {
    let immunity = engine.settings.evict_immunity_s;
    if let Some(s) = engine.sessions.get_mut(session) {
        s.resume_pending = false;
        s.immune_until = Some(now + Duration::from_secs(immunity));
    }
}

/// A stage of the finding order that refused the request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FindingBlock {
    /// Nothing leaseable exists (no slots at all, or only `ACTIVE` turns that
    /// non-top work may not touch).
    NoSlot,
    /// Every `HELD` candidate is worth more than the steal pays.
    SlotHeldForReturn,
    /// A `PARKED` lease is still inside its grace and not of a lower class.
    SlotParked,
    /// The steal would fit but the eviction/steal budget is spent.
    EvictionBudget,
    /// The only stealable victim is inside its re-admission immunity.
    VictimImmune,
    /// A marked eviction/preempt/reclaim will free a slot at its turn
    /// boundary — the request waits for that boundary.
    WaitingTurnEnd,
}

impl FindingBlock {
    /// Code as the dashboard API reports it (spec "Stall reasons").
    pub fn code(self) -> &'static str {
        match self {
            FindingBlock::NoSlot => "no_slot",
            FindingBlock::SlotHeldForReturn => "slot_held_for_return",
            FindingBlock::SlotParked => "slot_parked",
            FindingBlock::EvictionBudget => "eviction_budget",
            FindingBlock::VictimImmune => "victim_immune",
            FindingBlock::WaitingTurnEnd => "waiting_turn_end",
        }
    }

    /// Human label for the stall badge.
    pub fn label(self) -> &'static str {
        match self {
            FindingBlock::NoSlot => "no slot free",
            FindingBlock::SlotHeldForReturn => "slot held for its return",
            FindingBlock::SlotParked => "slot parked for its holder",
            FindingBlock::EvictionBudget => "eviction budget spent",
            FindingBlock::VictimImmune => "victim is eviction-immune",
            FindingBlock::WaitingTurnEnd => "waiting for a turn end",
        }
    }
}

/// The refusal plus the numbers behind it, ready for the stall payload.
#[derive(Clone, Debug, PartialEq)]
pub struct BlockInfo {
    /// Which stage refused.
    pub kind: FindingBlock,
    /// Tooltip numbers, label → value.
    pub nums: Vec<(&'static str, String)>,
}

impl BlockInfo {
    fn new(kind: FindingBlock) -> Self {
        BlockInfo {
            kind,
            nums: Vec::new(),
        }
    }
    fn num(mut self, label: &'static str, value: String) -> Self {
        self.nums.push((label, value));
        self
    }
}

/// Fixed priority among simultaneous finding refusals (spec "The fixed check
/// order", finding tier).
fn block_priority(kind: FindingBlock) -> u8 {
    match kind {
        FindingBlock::NoSlot => 0,
        FindingBlock::SlotHeldForReturn => 1,
        FindingBlock::SlotParked => 2,
        FindingBlock::EvictionBudget => 3,
        FindingBlock::VictimImmune => 4,
        FindingBlock::WaitingTurnEnd => 5,
    }
}

/// Walk the finding order for a queued request needing a slot: a `FREE` slot
/// (own resident KV first, else the oldest resident KV, else any free); a
/// `PARKED` lease past its grace or within grace of a lower class (lowest
/// class, then oldest park); a `HELD` lease that passes the steal test; else
/// stay queued with the first failing block. The request's own parked lease
/// is not a finding candidate — the caller handles it with
/// [`parked_holder`] before queueing logic applies.
pub fn find_slot(
    engine: &Engine,
    requester: &str,
    now: Instant,
    stall: &dyn Fn(f64) -> f64,
) -> Result<usize, BlockInfo> {
    if engine.slots.is_empty() {
        return Err(BlockInfo::new(FindingBlock::NoSlot));
    }
    // A slot reserved for a waiting `top` request is out of every other reach,
    // and so is one a gate-blocked request already holds its place on.
    let is_top = policy::is_top_work(engine, requester);
    let reserved = |s: &crate::scheduler::engine::Slot| {
        !is_top
            && (s.top_reserved
                || s.gate_held_for.as_deref().is_some_and(|id| id != requester))
    };

    // 1. FREE slots: own resident KV, else the oldest resident KV, else any.
    let free: Vec<usize> = engine
        .slots
        .iter()
        .filter(|s| s.state == LeaseState::Free && !reserved(s))
        .map(|s| s.index)
        .collect();
    if let Some(&pick) = free.iter().find(|i| {
        engine.slots[**i]
            .resident
            .as_deref()
            .is_some_and(|r| r == requester)
    }) {
        return Ok(pick);
    }
    if let Some((pick, _)) = free
        .iter()
        .filter_map(|i| {
            let s = &engine.slots[*i];
            s.resident.as_ref()?;
            Some((s.index, s.state_since.unwrap_or(now)))
        })
        .min_by_key(|(idx, since)| {
            (
                *since,
                engine.slots[*idx].resident.as_deref().unwrap_or("").to_string(),
            )
        })
    {
        return Ok(pick);
    }
    if let Some(&pick) = free.first() {
        return Ok(pick);
    }

    // 2. PARKED leases: past their grace, or within grace of a lower class.
    let mut parked_seen = false;
    let mut parked: Vec<(i32, Instant, usize)> = Vec::new();
    for s in engine.slots.iter().filter(|s| s.state == LeaseState::Parked) {
        if s.session.as_deref() == Some(requester) || reserved(s) {
            continue;
        }
        parked_seen = true;
        if parked_takeable(engine, s, engine.decision_level(requester), now) {
            parked.push((slot_level(engine, s), s.state_since.unwrap_or(now), s.index));
        }
    }
    if let Some(idx) = parked
        .iter()
        .min_by_key(|(level, since, idx)| (*level, *since, *idx))
        .map(|(_, _, idx)| *idx)
    {
        return Ok(idx);
    }

    // 3. HELD leases passing the steal test.
    let mut steal_blocks: Vec<BlockInfo> = Vec::new();
    let mut stealable: Vec<(u64, usize)> = Vec::new();
    for s in engine.slots.iter().filter(|s| s.state == LeaseState::Held) {
        if s.session.as_deref() == Some(requester) || reserved(s) {
            continue;
        }
        match steal_test(engine, requester, s.index, now, stall) {
            Ok(()) => stealable.push((s.ctx_tokens, s.index)),
            Err(b) => {
                let info = match b {
                    StealBlock::ClassBar | StealBlock::BackgroundNever => continue,
                    StealBlock::TooShort => BlockInfo::new(FindingBlock::SlotHeldForReturn)
                        .num(
                            "T_rem_s",
                            format!("{:.0}", t_rem(engine, s.index, now).unwrap_or(0.0)),
                        )
                        .num(
                            "need_s",
                            format!("{:.0}", steal_need(engine, s, requester, stall)),
                        ),
                    StealBlock::Budget => BlockInfo::new(FindingBlock::EvictionBudget)
                        .num(
                            "spent",
                            engine.evictions_in_window(now).to_string(),
                        )
                        .num("max", engine.settings.max_evictions_per_10min.to_string()),
                    StealBlock::VictimImmune => {
                        BlockInfo::new(FindingBlock::VictimImmune).num(
                            "immune_s",
                            format!(
                                "{:.0}",
                                engine
                                    .sessions
                                    .get(s.session.as_deref().unwrap_or_default())
                                    .and_then(|v| v.immune_until)
                                    .map(|u| u.saturating_duration_since(now).as_secs_f64())
                                    .unwrap_or(0.0)
                            ),
                        )
                    }
                };
                steal_blocks.push(info);
            }
        }
    }
    if let Some((_, idx)) = stealable.into_iter().min_by_key(|(ctx, idx)| (*ctx, *idx)) {
        return Ok(idx);
    }

    // 4. Refusal: the first failing check in the spec's fixed order. A
    //    parked candidate that survived filtering already returned above,
    //    so a seen-and-unclaimed park here means "inside grace, not lower".
    let mut blocks: Vec<BlockInfo> = steal_blocks;
    if parked_seen {
        let grace = engine
            .slots
            .iter()
            .filter(|s| s.state == LeaseState::Parked && s.session.as_deref() != Some(requester))
            .filter_map(|s| s.hard_deadline)
            .min();
        blocks.push(
            BlockInfo::new(FindingBlock::SlotParked).num(
                "grace_left_s",
                grace.map(|d| format!("{:.0}", d.saturating_duration_since(now).as_secs_f64()))
                    .unwrap_or_else(|| "0".to_string()),
            ),
        );
    }
    if engine
        .slots
        .iter()
        .any(|s| s.evict_marked || s.preempt_marked || s.reclaim_marked)
    {
        blocks.push(BlockInfo::new(FindingBlock::WaitingTurnEnd));
    }
    if blocks.is_empty() {
        return Err(BlockInfo::new(FindingBlock::NoSlot));
    }
    blocks.sort_by_key(|b| block_priority(b.kind));
    Err(blocks.into_iter().next().unwrap())
}

/// The `k · T_stall + min_steal_s` bar for tooltip numbers.
fn steal_need(
    engine: &Engine,
    slot: &crate::scheduler::engine::Slot,
    requester: &str,
    stall: &dyn Fn(f64) -> f64,
) -> f64 {
    let k = steal_k(engine, requester, slot.session.as_deref().unwrap_or_default()).unwrap_or(0);
    let ctx = slot
        .session
        .as_deref()
        .and_then(|id| engine.sessions.get(id))
        .map(|s| s.ctx_tokens)
        .unwrap_or(slot.ctx_tokens);
    k as f64 * stall(ctx as f64) + engine.settings.min_steal_s as f64
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scheduler::engine::SessionState;
    use crate::scheduler::pass::{self, Admit, PassHooks, PassSink, QueuedRequest, Stall, StallReason};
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
    fn add(engine: &mut Engine, id: &str, class: Class, ctx: u64) {
        let s = engine.session_mut(id, class);
        s.ctx_tokens = ctx;
    }
    /// Steal test's `T_stall`: 1000 tok/s, so a 60k context stalls 60 s —
    /// the spec scenario's number.
    fn stall(t: f64) -> f64 {
        t / 1000.0
    }
    /// Lease `id` onto `slot` and put it in a tool wait with `pred` predicted
    /// and `timeout` bound, starting at `now`.
    fn hold(engine: &mut Engine, slot: usize, id: &str, class: Class, ctx: u64, waits: (f64, f64), now: Instant) {
        let (pred, timeout) = waits;
        add(engine, id, class, ctx);
        dispatch_turn(engine, slot, id, now);
        hold_for_tools(engine, slot, now, timeout, pred);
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

    #[test]
    fn state() {
        let t = t0();
        let mut engine = eng(2);
        add(&mut engine, "s1", Class::Normal, 900);
        add(&mut engine, "s2", Class::Low, 500);
        add(&mut engine, "stop", Class::Top, 700);

        // dispatch → ACTIVE.
        dispatch_turn(&mut engine, 0, "s1", t);
        assert_eq!(engine.slots[0].state, LeaseState::Active);
        assert_eq!(engine.slots[0].session.as_deref(), Some("s1"));
        assert_eq!(engine.slots[0].resident.as_deref(), Some("s1"));
        assert_eq!(engine.sessions["s1"].state, SessionState::Active);
        assert_eq!(engine.b(), 1);

        // tool-call turn end → HELD with predicted return and hard deadline.
        hold_for_tools(&mut engine, 0, t, 300.0, 5.0);
        let s = &engine.slots[0];
        assert_eq!(s.state, LeaseState::Held);
        assert_eq!(s.expected_return, Some(at(t, 5)));
        // deadline = now + timeout + network_grace_s (300 + 15 default).
        assert_eq!(s.hard_deadline, Some(at(t, 315)));
        assert_eq!(s.expected_wait_s, Some(5.0));
        assert_eq!(engine.sessions["s1"].state, SessionState::ToolWait);
        assert_eq!(engine.b(), 1, "HELD counts busy for other admissions");

        // HELD past the hard deadline → PARKED with a fresh park start/grace.
        assert!(expire_leases(&mut engine, at(t, 314)).is_empty());
        let parked = expire_leases(&mut engine, at(t, 316));
        assert_eq!(parked, vec![0]);
        assert_eq!(engine.slots[0].state, LeaseState::Parked);
        assert_eq!(engine.slots[0].state_since, Some(at(t, 316)));
        // normal park grace default 60 s.
        assert_eq!(engine.slots[0].hard_deadline, Some(at(t, 376)));

        // run end → PARKED, protected per class: low parks without grace, top
        // reserves top_park_s.
        assert_eq!(park_grace_s(&engine.settings, Class::Normal), 60);
        assert_eq!(park_grace_s(&engine.settings, Class::Top), 900);
        dispatch_turn(&mut engine, 1, "s2", t);
        end_run(&mut engine, 1, t);
        assert_eq!(engine.slots[1].state, LeaseState::Parked);
        assert_eq!(engine.slots[1].hard_deadline, Some(t), "low parks with no grace");
        dispatch_turn(&mut engine, 0, "stop", t);
        end_run(&mut engine, 0, t);
        assert_eq!(engine.slots[0].hard_deadline, Some(at(t, 900)));

        // Disconnect frees the lease but keeps the resident KV.
        let mut engine = eng(1);
        add(&mut engine, "s1", Class::Normal, 900);
        dispatch_turn(&mut engine, 0, "s1", t);
        assert_eq!(disconnect(&mut engine, "s1", t), Some(0));
        assert_eq!(engine.slots[0].state, LeaseState::Free);
        assert_eq!(engine.slots[0].session, None);
        assert_eq!(
            engine.slots[0].resident.as_deref(),
            Some("s1"),
            "resident_session stays set after a disconnect"
        );
        assert_eq!(engine.sessions["s1"].state, SessionState::Idle);
        assert!(disconnect(&mut engine, "nobody", t).is_none());
        // A new holder overwrites the residency.
        add(&mut engine, "s2", Class::Normal, 100);
        dispatch_turn(&mut engine, 0, "s2", t);
        assert_eq!(engine.slots[0].resident.as_deref(), Some("s2"));
    }

    #[test]
    fn single_lease_and_stale_run() {
        let t = t0();
        // At most one lease per session: granting a session a second slot
        // releases its own first one (the orphan-lease case: a stream died
        // without a disconnect, and a run start must not hold two slots).
        let mut engine = eng(2);
        add(&mut engine, "s1", Class::Normal, 900);
        dispatch_turn(&mut engine, 0, "s1", t);
        dispatch_turn(&mut engine, 1, "s1", at(t, 5));
        assert_eq!(engine.slots[0].state, LeaseState::Free, "own orphan lease released");
        assert_eq!(engine.slots[0].resident.as_deref(), Some("s1"), "warmth kept");
        assert_eq!(engine.slots[1].state, LeaseState::Active);
        assert_eq!(engine.b(), 1, "one busy slot, not two");
        // Same from a HELD lease: the run start re-leases one slot only.
        let mut engine = eng(2);
        add(&mut engine, "s1", Class::Normal, 900);
        dispatch_turn(&mut engine, 0, "s1", t);
        hold_for_tools(&mut engine, 0, t, 300.0, 5.0);
        dispatch_turn(&mut engine, 1, "s1", at(t, 1));
        assert_eq!(engine.slots[0].state, LeaseState::Free);
        assert_eq!(engine.slots[1].state, LeaseState::Active);

        // The stale-run safety net: an ACTIVE lease that never produced
        // output and sits past `stale_run_timeout_s` parks; a fresh one or
        // one that produced (a live stream) never does.
        let mut engine = eng(3);
        let bound = engine.settings.stale_run_timeout_s;
        add(&mut engine, "orphan", Class::Top, 900);
        add(&mut engine, "live", Class::Normal, 900);
        add(&mut engine, "fresh", Class::Normal, 900);
        dispatch_turn(&mut engine, 0, "orphan", t);
        dispatch_turn(&mut engine, 1, "live", t);
        note_produced(&mut engine, "live");
        dispatch_turn(&mut engine, 2, "fresh", at(t, bound - 1));
        assert!(expire_stale_runs(&mut engine, at(t, bound - 1)).is_empty());
        let stale = expire_stale_runs(&mut engine, at(t, bound));
        assert_eq!(stale, vec![0], "only the silent orphan parks");
        assert_eq!(engine.slots[0].state, LeaseState::Parked);
        assert_eq!(engine.slots[0].resident.as_deref(), Some("orphan"));
        assert_eq!(engine.slots[1].state, LeaseState::Active, "a produced stream is never touched");
        assert_eq!(engine.slots[2].state, LeaseState::Active, "inside the window: untouched");
    }

    #[test]
    fn long_nonstream_keeps_lease() {
        // Spec "Stale run bound covers silence only": the bound fires while
        // NO upstream bytes have arrived. A non-streaming turn whose head
        // arrived (the dispatcher marks `note_run_live` on it) keeps its
        // lease through any generation time — it is producing, not silent.
        // Only the never-answered stream parks at `stale_run_timeout_s`.
        let t = t0();
        let mut engine = eng(2);
        let bound = engine.settings.stale_run_timeout_s;
        add(&mut engine, "slow", Class::Normal, 900);
        add(&mut engine, "dead", Class::Normal, 900);
        dispatch_turn(&mut engine, 0, "slow", t);
        dispatch_turn(&mut engine, 1, "dead", t);
        // The response head of `slow` arrived: bytes are flowing upstream.
        note_produced(&mut engine, "slow");
        // Long past the bound: the answering turn holds; the silent one parks.
        let stale = expire_stale_runs(&mut engine, t + Duration::from_secs(bound * 20));
        assert_eq!(stale, vec![1], "only the silent stream is stale");
        assert_eq!(
            engine.slots[0].state,
            LeaseState::Active,
            "a long non-streaming turn is not stale"
        );
    }

    #[test]
    fn boundary() {
        let t = t0();
        let mut engine = eng(1);
        add(&mut engine, "s1", Class::Normal, 900);
        dispatch_turn(&mut engine, 0, "s1", t);

        // A mark mid-generation does nothing until the boundary.
        engine.slots[0].evict_marked = true;
        assert_eq!(engine.slots[0].state, LeaseState::Active);
        assert_eq!(engine.evictions_in_window(t), 0);

        // Cleared conditions cancel the eviction.
        engine.slots[0].evict_marked = false;
        assert!(apply_turn_marks(&mut engine, 0, t).is_empty());
        assert_eq!(engine.slots[0].state, LeaseState::Active);

        // Marked again: it takes effect at the turn end, not before.
        engine.slots[0].evict_marked = true;
        engine.sessions.get_mut("s1").unwrap().note_response(t, true, 900);
        let effects = apply_turn_marks(&mut engine, 0, t);
        assert_eq!(effects, vec![MarkEffect::Evicted("s1".to_string())]);
        assert_eq!(engine.slots[0].state, LeaseState::Free);
        assert_eq!(engine.slots[0].resident.as_deref(), Some("s1"), "cache not evicted");
        assert_eq!(engine.sessions["s1"].evicted_at, Some(t));
        assert_eq!(engine.evictions_in_window(t), 1, "eviction spends budget");

        // Preempt releases the slot at the boundary without spending budget.
        let mut engine = eng(1);
        add(&mut engine, "s1", Class::Normal, 900);
        dispatch_turn(&mut engine, 0, "s1", t);
        engine.slots[0].preempt_marked = true;
        let effects = apply_turn_marks(&mut engine, 0, t);
        assert_eq!(effects, vec![MarkEffect::Preempted("s1".to_string())]);
        assert_eq!(engine.slots[0].state, LeaseState::Free);
        assert_eq!(engine.evictions_in_window(t), 0);

        // A reclaim frees the borrowed slot at the borrower's boundary; the
        // next pass grants it to the waiting lender.
        let mut engine = eng(1);
        add(&mut engine, "v", Class::Normal, 900);
        add(&mut engine, "r", Class::High, 700);
        hold(&mut engine, 0, "v", Class::Normal, 900, (600.0, 600.0), t);
        steal_lease(&mut engine, "r", 0, t, &stall).unwrap();
        engine.slots[0].reclaim_marked = true;
        let effects = apply_turn_marks(&mut engine, 0, t);
        assert_eq!(
            effects,
            vec![MarkEffect::Reclaimed {
                slot: 0,
                lender: "v".to_string(),
                borrower: "r".to_string(),
            }]
        );
        assert_eq!(engine.slots[0].state, LeaseState::Free);
        assert_eq!(engine.slots[0].borrowed_from, None);
        assert_eq!(engine.sessions["r"].slot, None);
    }

    #[test]
    fn finding() {
        let t = t0();
        // FREE preference: own resident KV, else the oldest resident KV, else any.
        let mut engine = eng(2);
        add(&mut engine, "s1", Class::Normal, 900);
        add(&mut engine, "s2", Class::Normal, 900);
        add(&mut engine, "s3", Class::Normal, 900);
        engine.slots[0].resident = Some("s2".to_string());
        engine.slots[0].state_since = Some(at(t, 10));
        engine.slots[1].resident = Some("s1".to_string());
        engine.slots[1].state_since = Some(at(t, 20));
        assert_eq!(find_slot(&engine, "s1", t, &stall), Ok(1), "warm resident wins the free slot");
        assert_eq!(find_slot(&engine, "s3", t, &stall), Ok(0), "else the oldest resident KV");
        let mut cold = eng(2);
        add(&mut cold, "s1", Class::Normal, 900);
        assert_eq!(find_slot(&cold, "s1", t, &stall), Ok(0));

        // PARKED order: lowest class, then oldest park; grace shields the
        // same-or-higher class, and the holder's own query skips it.
        let mut engine = eng(3);
        add(&mut engine, "plow", Class::Low, 10);
        add(&mut engine, "pbg", Class::Background, 10);
        add(&mut engine, "pnorm", Class::Normal, 10);
        add(&mut engine, "asker", Class::Normal, 10);
        park(&mut engine, 0, at(t, 5)); // low, grace 0 → past
        park(&mut engine, 1, at(t, 9)); // background, grace 0 → past
        let mut engine2 = eng(1);
        add(&mut engine2, "pnorm", Class::Normal, 10);
        add(&mut engine2, "asker", Class::Normal, 10);
        dispatch_turn(&mut engine2, 0, "pnorm", t);
        end_run(&mut engine2, 0, t); // normal park, grace 60
        assert_eq!(find_slot(&engine2, "asker", t, &stall).unwrap_err().kind, FindingBlock::SlotParked);
        // A high requester may take it: normal is lower than high.
        add(&mut engine2, "hi", Class::High, 10);
        assert_eq!(find_slot(&engine2, "hi", t, &stall), Ok(0));
        // The holder's own parked slot is not a finding candidate.
        assert_eq!(find_slot(&engine2, "pnorm", t, &stall).unwrap_err().kind, FindingBlock::NoSlot);
        // In grace but lower class: low parked within a stretched grace, for a
        // normal requester.
        let mut engine3 = eng(1);
        add(&mut engine3, "plow", Class::Low, 10);
        add(&mut engine3, "asker", Class::Normal, 10);
        dispatch_turn(&mut engine3, 0, "plow", t);
        end_run(&mut engine3, 0, t);
        engine3.slots[0].hard_deadline = Some(at(t, 60)); // stretch low's grace
        assert_eq!(find_slot(&engine3, "asker", t, &stall), Ok(0));

        // HELD: "Short wait is not stealable" — normal vs normal, expected
        // back in 60 s with a 60k context: 60 s < 5 × 60 + 30 s.
        let mut engine = eng(1);
        hold(&mut engine, 0, "v", Class::Normal, 60_000, (60.0, 600.0), t);
        add(&mut engine, "asker", Class::Normal, 900);
        let block = find_slot(&engine, "asker", t, &stall).unwrap_err();
        assert_eq!(block.kind, FindingBlock::SlotHeldForReturn);
        assert_eq!(block.kind.code(), "slot_held_for_return");
        // A cheaper request fits while a pricier one waits: a low taker of a
        // background hold (k = 0) succeeds where the normal above cannot.
        add(&mut engine, "plow", Class::Low, 10);
        park(&mut engine, 0, t);
        let _ = engine.slots[0].state;
        let mut engine = eng(1);
        hold(&mut engine, 0, "vbg", Class::Background, 60_000, (60.0, 600.0), t);
        add(&mut engine, "taker", Class::Low, 900);
        assert_eq!(find_slot(&engine, "taker", t, &stall), Ok(0), "k=0 over a low/bg hold");

        // A marked boundary that will free a slot reads waiting_turn_end; with
        // no marks and nothing leaseable it is no_slot; zero slots too.
        let mut engine = eng(1);
        add(&mut engine, "act", Class::Normal, 100);
        add(&mut engine, "asker", Class::Normal, 100);
        dispatch_turn(&mut engine, 0, "act", t);
        assert_eq!(find_slot(&engine, "asker", t, &stall).unwrap_err().kind, FindingBlock::NoSlot);
        engine.slots[0].evict_marked = true;
        assert_eq!(
            find_slot(&engine, "asker", t, &stall).unwrap_err().kind,
            FindingBlock::WaitingTurnEnd
        );
        let empty = eng(0);
        assert_eq!(find_slot(&empty, "x", t, &stall).unwrap_err().kind, FindingBlock::NoSlot);

        // The finding blocks the anti-thrash guards raise.
        let mut engine = eng(1);
        hold(&mut engine, 0, "v", Class::Normal, 1000, (600.0, 600.0), t);
        add(&mut engine, "asker", Class::Normal, 900);
        for _ in 0..engine.settings.max_evictions_per_10min {
            engine.spend_eviction(t);
        }
        assert_eq!(find_slot(&engine, "asker", t, &stall).unwrap_err().kind, FindingBlock::EvictionBudget);
        let mut engine = eng(1);
        hold(&mut engine, 0, "v", Class::Normal, 1000, (600.0, 600.0), t);
        add(&mut engine, "asker", Class::Normal, 900);
        note_readmitted(&mut engine, "v", t);
        assert_eq!(find_slot(&engine, "asker", t, &stall).unwrap_err().kind, FindingBlock::VictimImmune);
    }

    #[test]
    fn steal_k_table() {
        // k table: an equal level pays k_same (low→low included); k = 0 only
        // for a strictly lower level that yields.
        let mut e = eng(1);
        for c in [Class::Background, Class::Low, Class::Normal, Class::High, Class::Top] {
            add(&mut e, &format!("r-{}", c.label()), c, 0);
            add(&mut e, &format!("v-{}", c.label()), c, 0);
        }
        let k = |r: Class, v: Class| {
            steal_k(&e, &format!("r-{}", r.label()), &format!("v-{}", v.label()))
        };
        assert_eq!(k(Class::Normal, Class::Low), Some(0));
        assert_eq!(k(Class::Normal, Class::Background), Some(0));
        assert_eq!(k(Class::High, Class::Low), Some(0));
        assert_eq!(k(Class::High, Class::Normal), Some(2));
        assert_eq!(k(Class::Normal, Class::Normal), Some(5));
        assert_eq!(k(Class::High, Class::High), Some(5));
        assert_eq!(k(Class::Low, Class::Low), Some(5));
        assert_eq!(k(Class::Low, Class::Background), Some(0));
        assert_eq!(k(Class::Low, Class::Normal), None);
        assert_eq!(k(Class::Normal, Class::High), None);
        assert_eq!(k(Class::Normal, Class::Top), None);
        assert_eq!(k(Class::High, Class::Top), None);
        assert_eq!(k(Class::Top, Class::Top), None);
        assert_eq!(k(Class::Background, Class::Background), None, "background never steals");
    }

    /// A starved `low` boosted for its run is protected as `normal`: another
    /// `normal` pays k_same for its hold, and a `low` may not take it at all.
    #[test]
    fn boosted_low_is_protected_as_normal() {
        let t = t0();
        let mut e = eng(1);
        add(&mut e, "n", Class::Normal, 0);
        add(&mut e, "l", Class::Low, 0);
        add(&mut e, "b", Class::Low, 0);
        assert_eq!(steal_k(&e, "n", "b"), Some(0));
        let b = e.sessions.get_mut("b").unwrap();
        b.note_request(t, 0.0, false);
        b.run.as_mut().unwrap().boosted = true;
        assert_eq!(steal_k(&e, "n", "b"), Some(5));
        assert_eq!(steal_k(&e, "l", "b"), None);
    }

    #[test]
    fn steal() {
        let t = t0();
        // The spec scenario: expected back in 60 s, 60k context, same class.
        let mut engine = eng(1);
        hold(&mut engine, 0, "v", Class::Normal, 60_000, (60.0, 600.0), t);
        add(&mut engine, "r", Class::Normal, 900);
        assert_eq!(steal_test(&engine, "r", 0, t, &stall), Err(StealBlock::TooShort));
        // high against the same normal hold: 60 s < 2 × 60 + 30 s still.
        add(&mut engine, "rh", Class::High, 900);
        assert_eq!(steal_test(&engine, "rh", 0, t, &stall), Err(StealBlock::TooShort));
        // A long hold pays: expected back in 600 s with a small context.
        let mut engine = eng(1);
        hold(&mut engine, 0, "v", Class::Normal, 1_000, (600.0, 900.0), t);
        add(&mut engine, "r", Class::Normal, 900);
        assert_eq!(steal_test(&engine, "r", 0, t, &stall), Ok(()));
        // min_steal_s floor: even a zero-stall victim needs 30 s.
        let mut engine = eng(1);
        hold(&mut engine, 0, "v", Class::Normal, 0, (10.0, 600.0), t);
        assert_eq!(steal_test(&engine, "r", 0, t, &stall), Err(StealBlock::TooShort));

        // Background never steals, even over a background peer's long hold.
        let mut engine = eng(1);
        hold(&mut engine, 0, "vbg", Class::Background, 1_000, (600.0, 900.0), t);
        add(&mut engine, "rbg", Class::Background, 900);
        assert_eq!(steal_test(&engine, "rbg", 0, t, &stall), Err(StealBlock::BackgroundNever));
        let block = find_slot(&engine, "rbg", t, &stall).unwrap_err();
        assert_eq!(block.kind, FindingBlock::NoSlot, "background stays queued");

        // Never a top victim, never an ACTIVE lease.
        let mut engine = eng(1);
        hold(&mut engine, 0, "v", Class::Top, 1_000, (600.0, 900.0), t);
        add(&mut engine, "r", Class::Normal, 900);
        assert_eq!(steal_test(&engine, "r", 0, t, &stall), Err(StealBlock::ClassBar));
        let mut engine = eng(1);
        add(&mut engine, "act", Class::Normal, 1_000);
        dispatch_turn(&mut engine, 0, "act", t);
        assert_eq!(steal_test(&engine, "r", 0, t, &stall), Err(StealBlock::ClassBar));

        // Lindy growth: the spec's example — a predicted 5 s wait running
        // 40 s under a 300 s timeout reads T_rem = 40 s.
        let mut engine = eng(1);
        hold(&mut engine, 0, "v", Class::Normal, 1_000, (5.0, 300.0), t);
        let grown = t_rem(&engine, 0, at(t, 40)).unwrap();
        assert!((grown - 40.0).abs() < 0.001, "Lindy growth: got {grown}");
        assert_eq!(t_rem(&engine, 0, t), Some(5.0));
        // Free/parked leases have no T_rem.
        assert_eq!(t_rem(&engine, 1, t), None);

        // steal_lease transfers the lease, marks the borrow and spends budget.
        let mut engine = eng(1);
        hold(&mut engine, 0, "v", Class::Normal, 1_000, (600.0, 900.0), t);
        add(&mut engine, "r", Class::Normal, 900);
        assert_eq!(steal_lease(&mut engine, "r", 0, t, &stall), Ok("v".to_string()));
        assert_eq!(engine.slots[0].session.as_deref(), Some("r"));
        assert_eq!(engine.slots[0].borrowed_from.as_deref(), Some("v"));
        assert_eq!(engine.sessions["v"].slot, None);
        assert_eq!(engine.evictions_in_window(t), 1);
        // An immune victim declines; the budget blocks a fourth steal.
        let mut engine = eng(1);
        hold(&mut engine, 0, "v", Class::Normal, 1_000, (600.0, 900.0), t);
        add(&mut engine, "r", Class::Normal, 900);
        note_readmitted(&mut engine, "v", t);
        assert_eq!(steal_test(&engine, "r", 0, t, &stall), Err(StealBlock::VictimImmune));
        let mut engine = eng(1);
        hold(&mut engine, 0, "v", Class::Normal, 1_000, (600.0, 900.0), t);
        add(&mut engine, "r", Class::Normal, 900);
        for _ in 0..3 {
            engine.spend_eviction(t);
        }
        assert_eq!(steal_test(&engine, "r", 0, t, &stall), Err(StealBlock::Budget));
    }

    #[test]
    fn borrowed() {
        let t = t0();
        let lent = |slots: usize| {
            let mut engine = eng(slots);
            hold(&mut engine, 0, "v", Class::Normal, 900, (600.0, 900.0), t);
            add(&mut engine, "r", Class::High, 700);
            steal_lease(&mut engine, "r", 0, t, &stall).unwrap();
            engine
        };
        // The steal itself queues nobody: the lender is still in its tool wait.
        let mut engine = lent(1);
        assert!(engine.queue.is_empty());
        assert_eq!(borrowed_slot(&engine, "v"), Some(0));
        mark_reclaims(&mut engine);
        assert!(!engine.slots[0].reclaim_marked, "nobody is waiting for it");

        // A lender that got a FREE slot settles the borrow; the borrower keeps
        // its slot.
        let mut engine = lent(2);
        dispatch_turn(&mut engine, 1, "v", t);
        assert_eq!(engine.slots[0].session.as_deref(), Some("r"));
        assert_eq!(engine.slots[0].borrowed_from, None, "borrow settled");

        // No slot: the waiting lender marks the borrower. The borrower's own
        // tool wait keeps the borrow, and a run end gives the slot up at once.
        let mut engine = lent(1);
        let mut v = req("v", t);
        v.reclaim = true;
        engine.queue.push_back(v);
        mark_reclaims(&mut engine);
        assert!(engine.slots[0].reclaim_marked);
        end_run(&mut engine, 0, t);
        assert_eq!(engine.slots[0].state, LeaseState::Free, "no park grace against the lender");

        // The borrower's next turn keeps the borrow on record.
        let mut engine = lent(1);
        hold_for_tools(&mut engine, 0, t, 600.0, 5.0);
        dispatch_turn(&mut engine, 0, "r", t);
        assert_eq!(borrowed_slot(&engine, "v"), Some(0));

        // A lender that left the queue reclaims nothing.
        engine.slots[0].reclaim_marked = true;
        mark_reclaims(&mut engine);
        assert!(apply_turn_marks(&mut engine, 0, t).is_empty());
        assert_eq!(engine.slots[0].session.as_deref(), Some("r"));
    }

    /// The whole return inside one pass: the lender's request takes the slot
    /// back from a borrower in a tool wait, with no steal test and no budget.
    #[test]
    fn lender_takes_its_slot_back() {
        let t = t0();
        let mut engine = eng(1);
        hold(&mut engine, 0, "v", Class::Normal, 900, (600.0, 900.0), t);
        add(&mut engine, "r", Class::High, 700);
        steal_lease(&mut engine, "r", 0, t, &stall).unwrap();
        hold_for_tools(&mut engine, 0, t, 600.0, 5.0);
        let spent = engine.evictions_in_window(t);
        let mut v = req("v", t);
        v.reclaim = true;
        engine.queue.push_back(v);
        let mut sink = VecSink::default();
        let mut ledger = pass::FairnessLedger::new();
        pass::schedule(&mut engine, &mut ledger, &mut pass::AllowAll, at(t, 1), &mut sink);
        assert_eq!(sink.dispatched, vec![("v".to_string(), 0)]);
        assert_eq!(engine.sessions["r"].slot, None);
        assert_eq!(engine.evictions_in_window(at(t, 1)), spent);
    }

    /// A taken park leaves no stale slot on the session that had it.
    #[test]
    fn taken_park_clears_its_old_holder() {
        let t = t0();
        let mut engine = eng(1);
        add(&mut engine, "old", Class::Low, 0);
        add(&mut engine, "new", Class::Normal, 0);
        dispatch_turn(&mut engine, 0, "old", t);
        end_run(&mut engine, 0, t);
        dispatch_turn(&mut engine, 0, "new", t);
        assert_eq!(engine.sessions["old"].slot, None);
        assert_eq!(engine.sessions["new"].slot, Some(0));
    }

    #[test]
    fn anti_thrash() {
        let t = t0();
        // Budget: 3 spends per 10 min window, then it takes a window roll.
        let mut engine = eng(2);
        assert!(engine.eviction_budget_left(t));
        for i in 0..3 {
            engine.spend_eviction(at(t, i));
        }
        assert!(!engine.eviction_budget_left(at(t, 3)));
        assert_eq!(engine.evictions_in_window(at(t, 3)), 3);
        assert!(engine.eviction_budget_left(at(t, 601)), "the window rolls on");

        // Immunity guards steal only: a re-admitted background is still a
        // fair eviction victim at its turn boundary.
        let mut engine = eng(1);
        hold(&mut engine, 0, "bg", Class::Background, 1_000, (600.0, 900.0), t);
        add(&mut engine, "r", Class::Normal, 900);
        note_readmitted(&mut engine, "bg", t);
        assert_eq!(steal_test(&engine, "r", 0, t, &stall), Err(StealBlock::VictimImmune));
        let mut engine = eng(1);
        add(&mut engine, "bg", Class::Background, 900);
        dispatch_turn(&mut engine, 0, "bg", t);
        note_readmitted(&mut engine, "bg", t);
        engine.slots[0].evict_marked = true;
        let effects = apply_turn_marks(&mut engine, 0, t);
        assert_eq!(effects, vec![MarkEffect::Evicted("bg".to_string())], "immunity does not cover eviction");
        assert_eq!(engine.sessions["bg"].evicted_at, Some(t));

        // Top work is exempt from the budget and never spends it.
        let mut engine = eng(1);
        hold(&mut engine, 0, "v", Class::Normal, 1_000, (600.0, 900.0), t);
        add(&mut engine, "t", Class::Top, 900);
        for _ in 0..3 {
            engine.spend_eviction(t);
        }
        assert!(!engine.eviction_budget_left(t));
        assert_eq!(steal_test(&engine, "t", 0, t, &stall), Ok(()));
        assert_eq!(steal_lease(&mut engine, "t", 0, t, &stall), Ok("v".to_string()));
        assert_eq!(engine.evictions_in_window(t), 3, "top steals spend nothing");
    }

    #[test]
    fn parked_holder() {
        let t = t0();
        // Run end parks the lease; its holder takes it back without queueing.
        let mut engine = eng(1);
        add(&mut engine, "s1", Class::Normal, 900);
        dispatch_turn(&mut engine, 0, "s1", t);
        end_run(&mut engine, 0, t);
        assert_eq!(super::parked_holder(&engine, "s1"), Some(0));
        assert_eq!(super::parked_holder(&engine, "other"), None);
        // Even a grace-expired park is the holder's until someone takes it.
        assert_eq!(super::parked_holder(&engine, "s1"), Some(0));
        dispatch_turn(&mut engine, 0, "s1", t);
        assert_eq!(engine.slots[0].state, LeaseState::Active);
        assert_eq!(engine.sessions["s1"].slot, Some(0));
        assert_eq!(super::parked_holder(&engine, "s1"), None, "leased again, no longer parked");

        // Another request may take a grace-expired park; then the holder has
        // to queue like anyone else.
        let mut engine = eng(1);
        add(&mut engine, "s1", Class::Low, 900);
        add(&mut engine, "taker", Class::Normal, 900);
        dispatch_turn(&mut engine, 0, "s1", t);
        end_run(&mut engine, 0, t); // low: grace 0, already past
        assert_eq!(find_slot(&engine, "taker", t, &stall), Ok(0));
        dispatch_turn(&mut engine, 0, "taker", t);
        assert_eq!(super::parked_holder(&engine, "s1"), None, "park taken: holder queues normally");

        // Pass level: "Return inside grace skips the queue".
        let mut engine = eng(1);
        add(&mut engine, "s1", Class::Normal, 900);
        add(&mut engine, "s2", Class::Normal, 900);
        dispatch_turn(&mut engine, 0, "s1", t);
        hold_for_tools(&mut engine, 0, t, 10.0, 600.0); // deadline t + 25
        engine.queue.push_back(req("s2", at(t, 1)));
        // s1's new run arrives after the park fires: it is a run start facing
        // its parked lease.
        engine.sessions.get_mut("s1").unwrap().note_response(at(t, 26), false, 900);
        let mut s1 = req("s1", at(t, 26));
        s1.run_start = true;
        s1.mid_run = false;
        engine.queue.push_back(s1);
        let mut sink = VecSink::default();
        let mut ledger = pass::FairnessLedger::new();
        let out = pass::schedule(&mut engine, &mut ledger, &mut pass::AllowAll, at(t, 26), &mut sink);
        assert_eq!(out.dispatched, vec![("s1".to_string(), 0)], "holder takes its own slot");
        assert_eq!(sink.dispatched, vec![("s1".to_string(), 0)]);
        assert_eq!(engine.queue.len(), 1, "the queued request stays waiting");
        assert_eq!(engine.queue[0].session, "s2");

        // Pass level: "Parked low run still passes admission" — the parked
        // lease stays untouched while the run waits at its throttle boundary.
        let mut engine = eng(1);
        add(&mut engine, "s1", Class::Low, 900);
        dispatch_turn(&mut engine, 0, "s1", t);
        end_run(&mut engine, 0, t);
        let mut s1 = req("s1", at(t, 5));
        s1.run_start = true;
        s1.mid_run = false;
        engine.queue.push_back(s1);
        let mut sink = VecSink::default();
        let mut ledger = pass::FairnessLedger::new();
        pass::schedule(&mut engine, &mut ledger, &mut DenyLowRunStart, at(t, 5), &mut sink);
        assert!(sink.dispatched.is_empty());
        assert_eq!(sink.stalls, vec![("s1".to_string(), "load_high".to_string())]);
        assert_eq!(engine.slots[0].state, LeaseState::Parked, "park untouched");
    }
}
