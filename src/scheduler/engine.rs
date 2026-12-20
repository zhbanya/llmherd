//! Engine state: the slots a lease runs on, the sessions that hold them, and
//! the load signals admission reads (`B`, `B_act`, `B_hi`, `L_short`, the
//! `L_long` bank and the per-run τ).
//!
//! This is plain state plus the bookkeeping that keeps it honest — no
//! scheduling decisions live here. The pass (slice 2, `pass.rs`) drives the
//! transitions, and [`Engine::note_lease_change`] is the single place the load
//! signals move, so every lease change updates each average exactly once.
//!
//! Spec: `slot-leases` — "Session states", "Load signals", "τ follows the
//! typical run".

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use crate::scheduler::config::{SchedulerSettings, TauRange};
use crate::scheduler::pass::QueuedRequest;
use crate::scheduler::policy::RunDecision;

/// The session key as the scheduler stores it. The dispatcher derives its own
/// key type and hands the string form over when it wires the scheduler in.
pub type SessionId = String;

/// Which priority class a session or run belongs to. `Background` is the new
/// fifth class of the lease scheduler (`slot-leases`); the fair path keeps its
/// four-level ladder untouched.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Class {
    /// Batch work: only runs when the engine is nearly idle.
    Background,
    /// Interactive but yieldable.
    Low,
    /// The default class.
    Normal,
    /// Same rights as `Normal` plus a cheaper steal test.
    High,
    /// Never waits for anything the scheduler controls.
    Top,
}

impl Class {
    /// Rank as a number, `background` = 0 … `top` = 4.
    pub fn level(self) -> u8 {
        match self {
            Class::Background => 0,
            Class::Low => 1,
            Class::Normal => 2,
            Class::High => 3,
            Class::Top => 4,
        }
    }

    /// Name as it travels in headers and the UI payload.
    pub fn label(self) -> &'static str {
        match self {
            Class::Background => "background",
            Class::Low => "low",
            Class::Normal => "normal",
            Class::High => "high",
            Class::Top => "top",
        }
    }

    /// Parse a class name; anything unrecognised is `Normal`, matching how
    /// `X-Session-Priority` behaves today.
    pub fn parse(v: Option<&str>) -> Self {
        match v.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
            Some("background") => Class::Background,
            Some("low") => Class::Low,
            Some("high") => Class::High,
            Some("top") => Class::Top,
            _ => Class::Normal,
        }
    }

    /// `normal` or above — the bar the background rules look over.
    pub fn is_normal_or_higher(self) -> bool {
        self.level() >= Class::Normal.level()
    }

    /// `low` or `background`: the classes whose run starts face admission.
    pub fn is_yielding(self) -> bool {
        matches!(self, Class::Low | Class::Background)
    }

    /// The class' τ window in seconds, for `low` and `background` only; the
    /// other classes have no admission τ. Reads `settings.tau_range` (minutes).
    pub fn tau_range(self, settings: &SchedulerSettings) -> Option<(f64, f64)> {
        let range: &TauRange = match self {
            Class::Low => &settings.tau_range.low,
            Class::Background => &settings.tau_range.background,
            _ => return None,
        };
        Some((range.min as f64 * 60.0, range.max as f64 * 60.0))
    }
}

/// Where a slot's lease stands. Plain state: the lease slice owns the
/// transitions, this enum only names them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LeaseState {
    /// Nobody holds it; KV may still be resident from the last tenant.
    Free,
    /// A turn is in flight on the engine.
    Active,
    /// The session is in a tool wait and keeps the slot.
    Held,
    /// The session gave the slot up for a while and may take it back.
    Parked,
}

impl LeaseState {
    /// Name for logs and the UI payload.
    pub fn label(self) -> &'static str {
        match self {
            LeaseState::Free => "free",
            LeaseState::Active => "active",
            LeaseState::Held => "held",
            LeaseState::Parked => "parked",
        }
    }

    /// `ACTIVE` or `HELD`: the slot is occupied and counts in `B`.
    pub fn is_busy(self) -> bool {
        matches!(self, LeaseState::Active | LeaseState::Held)
    }
}

/// One engine slot and its lease.
#[derive(Clone, Debug)]
pub struct Slot {
    /// Slot index on the engine (0-based).
    pub index: usize,
    /// Current lease state.
    pub state: LeaseState,
    /// Who holds the lease, when anything does.
    pub session: Option<SessionId>,
    /// Context tokens resident in this slot's KV.
    pub ctx_tokens: u64,
    /// When the slot entered `state`.
    pub state_since: Option<Instant>,
    /// Predicted return of the tool wait (HELD), from `predict.rs` later.
    pub expected_return: Option<Instant>,
    /// Hard deadline of the current hold or park.
    pub hard_deadline: Option<Instant>,
    /// Session whose KV is resident, kept across a disconnect → FREE.
    pub resident: Option<SessionId>,
    /// Predicted tool-wait seconds at the start of the current hold — the
    /// Lindy base `T_rem` grows from (`lease::t_rem`).
    pub expected_wait_s: Option<f64>,
    /// Session this lease was stolen from (`lease::steal_lease`): the slot is
    /// borrowed and its lender may reclaim it.
    pub borrowed_from: Option<SessionId>,
    /// Eviction mark: applies at this slot's next turn boundary, never
    /// mid-generation (spec "Turn-boundary discipline").
    pub evict_marked: bool,
    /// Preemption mark (top takes the slot at the boundary; `top.rs` later).
    pub preempt_marked: bool,
    /// Lender-reclaim mark: the borrowed slot returns to its lender at this
    /// slot's next turn boundary (`lease::lender_returns`).
    pub reclaim_marked: bool,
    /// Reserved for a waiting `top` request (`top.rs`): lower-class finding
    /// skips the slot while the mark stands; `top` work still finds it.
    pub top_reserved: bool,
    /// Whether this turn has produced upstream bytes (response head or first
    /// token). Stale-run expiry (`lease::expire_stale_runs`) only ever parks
    /// an `ACTIVE` lease that never produced anything — a live stream is
    /// never touched.
    pub produced: bool,
    /// A request blocked at the prefill gate keeps this slot for the rest of
    /// the pass: no other request may be assigned it (spec "Prefill gate").
    /// Re-decided every pass.
    pub gate_held_for: Option<SessionId>,
}

impl Slot {
    /// An unleased slot with no KV resident.
    pub fn free(index: usize) -> Self {
        Slot {
            index,
            state: LeaseState::Free,
            session: None,
            ctx_tokens: 0,
            state_since: None,
            expected_return: None,
            hard_deadline: None,
            resident: None,
            expected_wait_s: None,
            borrowed_from: None,
            evict_marked: false,
            preempt_marked: false,
            reclaim_marked: false,
            top_reserved: false,
            produced: false,
            gate_held_for: None,
        }
    }

    /// Whether this slot counts as busy for `B`.
    pub fn busy(&self) -> bool {
        self.state.is_busy()
    }
}

/// Where a session stands in its run (`slot-leases`, "Session states").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionState {
    /// A turn is in flight on the engine.
    Active,
    /// The last response had tool calls; the next turn returns with results.
    ToolWait,
    /// The last turn had no tool calls; the run ended.
    Idle,
    /// A request arrived and waits at the proxy.
    Queued,
}

impl SessionState {
    /// Name for logs and the UI payload.
    pub fn label(self) -> &'static str {
        match self {
            SessionState::Active => "ACTIVE",
            SessionState::ToolWait => "TOOL_WAIT",
            SessionState::Idle => "IDLE",
            SessionState::Queued => "QUEUED",
        }
    }
}

/// Is this request the start of a run? A new session (no previous state) or one
/// whose previous response had no tool calls (`IDLE`) starts a run whatever
/// lease state its slot holds — a session with a `PARKED` lease still starts a
/// run and faces admission again. A session in `TOOL_WAIT` is mid-run.
pub fn is_run_start(prev: Option<SessionState>) -> bool {
    prev.is_none_or(|s| s == SessionState::Idle)
}

/// [`is_run_start`] with the body cross-check: the role of the last `messages`
/// element is authoritative both ways — a tool result answers a tool call
/// (mid-run) whatever the session state says, and any other role starts a new
/// run even when the session looks mid-run. `None` (the body does not say)
/// falls back to the session state.
pub fn is_run_start_with_body(prev: Option<SessionState>, body_tool: Option<bool>) -> bool {
    match body_tool {
        Some(true) => false,
        Some(false) => true,
        None => is_run_start(prev),
    }
}

/// EWMA of a session's past run durations, `default_run_s` until the first run
/// ends. Feeds the τ choice of `low`/`background` admissions.
#[derive(Clone, Copy, Debug)]
pub struct TypicalRun {
    value: f64,
    runs: u32,
    alpha: f64,
}

impl TypicalRun {
    /// Unknown typical: [`SchedulerSettings::default_run_s`].
    pub fn unknown(default_run_s: f64) -> Self {
        TypicalRun {
            value: default_run_s,
            runs: 0,
            alpha: 0.3,
        }
    }

    /// The current estimate in seconds.
    pub fn seconds(&self) -> f64 {
        self.value
    }

    /// How many runs it has seen; 0 means "unknown, using the default".
    pub fn runs(&self) -> u32 {
        self.runs
    }

    /// Record a finished run of `secs`.
    pub fn note_run(&mut self, secs: f64) {
        self.value += self.alpha * (secs - self.value);
        self.runs += 1;
    }
}

/// One run of a session: from a run start until the first response without tool
/// calls.
#[derive(Clone, Debug)]
pub struct Run {
    /// When the run's first request arrived.
    pub started: Instant,
    /// τ chosen at the run start, seconds (0 for classes without an admission τ).
    pub tau_s: f64,
    /// Whether the session was believed warm when the run started.
    pub started_warm: bool,
    /// Turns taken so far.
    pub turns: u32,
    /// The `low` starvation boost (`pass::apply_starvation_boost`): decided at
    /// run start from the session's last-run-start clock, held until the run
    /// ends. A boosted run ranks and is admitted as `normal`.
    pub boosted: bool,
    /// The priority decision stored at the run start, fixed until run end
    /// (`policy.rs`). `None` until the policy has decided this run.
    pub decision: Option<RunDecision>,
}

impl Run {
    /// A fresh run starting now; the policy fills `decision` at the run start.
    pub fn new(now: Instant, tau_s: f64, started_warm: bool) -> Self {
        Run {
            started: now,
            tau_s,
            started_warm,
            turns: 0,
            boosted: false,
            decision: None,
        }
    }
}

/// A session the engine serves: its lease state, its run and its history.
#[derive(Clone, Debug)]
pub struct Session {
    /// Stable session key.
    pub id: SessionId,
    /// Priority class.
    pub class: Class,
    /// Where it stands in its run.
    pub state: SessionState,
    /// Context tokens of the last prompt it sent.
    pub ctx_tokens: u64,
    /// Slot it holds a lease on, if any.
    pub slot: Option<usize>,
    /// The live run, `None` between runs.
    pub run: Option<Run>,
    /// EWMA of this session's past run durations.
    typical: TypicalRun,
    /// When the last response completed.
    pub last_turn_end: Option<Instant>,
    /// When the last completed run started (`Run::started` of the run that
    /// last ended) — the `low` starvation-boost clock. Updated as a run ends,
    /// so a boosted run resets the clock for the next period.
    pub last_run_start: Option<Instant>,
    /// Steal immunity until this instant, set on re-admission after an
    /// eviction (`evict_immunity_s`). Guards steal only, never eviction.
    pub immune_until: Option<Instant>,
    /// When this session's lease was last evicted; clears nothing by itself —
    /// the dashboard shows it as the `evicted_at` marker.
    pub evicted_at: Option<Instant>,
    /// The session lost its lease to an eviction or a preemption: its next
    /// grant is a resumption, so `low`/`background` face admission again and
    /// the grant starts the steal immunity (`lease::note_readmitted`).
    pub resume_pending: bool,
    /// Prompt tokens of the last completed turn (0 until one completed).
    pub last_prompt: u64,
    /// `g_s`: EWMA of the per-turn prompt increase, the session's expected
    /// growth at its next turn (spec "KV headroom margin").
    growth: Option<f64>,
    /// Tenant this session belongs to, for the lease-seconds fairness ledger.
    pub tenant: String,
    /// Fairness group within the tenant: the `X-Fairness-Group` claim, else
    /// the group of the run's unboosted decision (its level).
    pub fairness_group: String,
}

impl Session {
    /// A session first seen now: no run in progress yet, so its first request
    /// starts one.
    pub fn new(id: SessionId, class: Class, default_run_s: f64) -> Self {
        Session {
            id,
            class,
            state: SessionState::Idle,
            ctx_tokens: 0,
            slot: None,
            run: None,
            typical: TypicalRun::unknown(default_run_s),
            last_turn_end: None,
            last_run_start: None,
            immune_until: None,
            evicted_at: None,
            resume_pending: false,
            last_prompt: 0,
            growth: None,
            tenant: String::new(),
            fairness_group: "default".to_string(),
        }
    }

    /// The typical run duration used for τ: the session's own history, else the
    /// configured default.
    pub fn typical_run_s(&self) -> f64 {
        self.typical.seconds()
    }

    /// Whether the typical run is known from history.
    pub fn typical_known(&self) -> bool {
        self.typical.runs() > 0
    }

    /// The class the session is treated as: a starved `low` boosted for this
    /// run counts as `normal` until the run ends, in ranking, steals,
    /// evictions and load signals alike (spec "Low boost when starved").
    pub fn effective_class(&self) -> Class {
        if self.class == Class::Low && self.run.as_ref().is_some_and(|r| r.boosted) {
            Class::Normal
        } else {
            self.class
        }
    }

    /// A turn completed with `prompt` tokens in and `completion` out: move the
    /// expected growth. The first turn has no increase to measure, so its
    /// answer stands in (the next prompt carries at least that). A prompt that
    /// shrank was compacted and says nothing about growth.
    pub fn note_prompt(&mut self, prompt: u64, completion: u64) {
        if self.last_prompt == 0 {
            self.growth = Some(completion as f64);
        } else if prompt >= self.last_prompt {
            let inc = (prompt - self.last_prompt) as f64;
            let prev = self.growth.unwrap_or(inc);
            self.growth = Some(prev + 0.3 * (inc - prev));
        }
        self.last_prompt = prompt;
    }

    /// `g_s`, tokens: 0 until a turn completed.
    pub fn expected_growth(&self) -> f64 {
        self.growth.unwrap_or(0.0)
    }

    /// Close the live run, when there is one: its start becomes the boost
    /// clock and its length a sample of the typical run.
    pub fn finish_run(&mut self, now: Instant) {
        self.state = SessionState::Idle;
        if let Some(run) = self.run.take() {
            self.last_run_start = Some(run.started);
            self.typical.note_run(now.saturating_duration_since(run.started).as_secs_f64());
        }
    }

    /// A queued run start left without ever getting a slot: the run never
    /// happened, so a retry starts a fresh one with its own clock.
    ///
    /// The starvation clock keeps running: an earlier run start stands, and a
    /// session that never ran at all counts from its first refused attempt, or
    /// its retries could never earn the boost.
    pub fn abandon_run_start(&mut self, now: Instant) {
        self.state = SessionState::Idle;
        if let Some(run) = self.run.take() {
            self.last_run_start.get_or_insert(run.started);
        }
        // Idle pruning counts from here.
        self.last_turn_end.get_or_insert(now);
    }

    /// A request from this session arrived. Returns whether it started a run
    /// (so the caller can run admission and ranking for it).
    pub fn note_request(&mut self, now: Instant, tau_s: f64, warm: bool) -> bool {
        let start = is_run_start(Some(self.state));
        self.state = SessionState::Queued;
        if start {
            self.run = Some(Run::new(now, tau_s, warm));
        }
        if let Some(run) = self.run.as_mut() {
            run.turns += 1;
        }
        start
    }

    /// A response completed. Tool calls keep the run alive and put the session
    /// in `TOOL_WAIT`; none end the run and leave it `IDLE`.
    pub fn note_response(&mut self, now: Instant, had_tool_calls: bool, ctx_tokens: u64) {
        self.ctx_tokens = ctx_tokens;
        self.last_turn_end = Some(now);
        if had_tool_calls {
            self.state = SessionState::ToolWait;
            return;
        }
        self.finish_run(now);
    }

    /// The session lost its connection: it is idle again, its run is over.
    pub fn note_disconnect(&mut self, now: Instant) {
        self.state = SessionState::Idle;
        self.last_turn_end = Some(now);
        if let Some(run) = self.run.take() {
            self.last_run_start = Some(run.started);
        }
        self.slot = None;
    }
}

/// A time-weighted exponential moving average of one number.
///
/// One update covers the whole span since the last one, so the value is the
/// time-weighted mean of the sample over `window_s`, whatever the event rhythm.
/// The first sample seeds the average (an engine that starts idle reads 0, it
/// does not decay up from nothing).
#[derive(Clone, Copy, Debug)]
pub struct Ewma {
    window_s: f64,
    value: f64,
    last: Option<Instant>,
}

impl Ewma {
    /// An average with a `window_s` window, not yet seeded.
    pub fn new(window_s: f64) -> Self {
        Ewma {
            window_s: window_s.max(1.0),
            value: 0.0,
            last: None,
        }
    }

    /// Fold the sample observed from `last_update` until `now` into the average.
    pub fn update(&mut self, now: Instant, sample: f64) {
        match self.last {
            None => {
                self.value = sample;
            }
            Some(prev) => {
                let dt = now.saturating_duration_since(prev).as_secs_f64();
                if dt <= 0.0 {
                    return;
                }
                let a = 1.0 - (-dt / self.window_s).exp();
                self.value += a * (sample - self.value);
            }
        }
        self.last = Some(now);
    }

    /// The value the sample would read now, without folding anything in.
    pub fn value(&self) -> f64 {
        self.value
    }

    /// The window this average smooths over, seconds.
    pub fn window_s(&self) -> f64 {
        self.window_s
    }
}

/// The load signals of one engine: the busy counts and the averages built from
/// them.
#[derive(Clone, Debug)]
pub struct LoadSignals {
    /// Busy slots: `ACTIVE` + `HELD` leases.
    pub b: usize,
    /// Slots with a turn actually in flight (`ACTIVE`).
    pub b_act: usize,
    /// `ACTIVE` leases of `normal` or higher.
    pub b_hi: usize,
    short: Ewma,
    /// `(window minutes, EWMA)`, in the configured order.
    long: Vec<(u64, Ewma)>,
    last: Option<Instant>,
}

impl LoadSignals {
    /// Signals for an idle engine, windows from the settings table.
    pub fn new(settings: &SchedulerSettings) -> Self {
        LoadSignals {
            b: 0,
            b_act: 0,
            b_hi: 0,
            short: Ewma::new(settings.ewma_short_s as f64),
            long: settings
                .ewma_long_bank
                .iter()
                .map(|m| (*m, Ewma::new(*m as f64 * 60.0)))
                .collect(),
            last: None,
        }
    }

    /// `L_short`: the short busy-slot average.
    pub fn l_short(&self) -> f64 {
        self.short.value()
    }

    /// `L_long(τ)`: the bank average whose window is `tau_s`. With the τ the
    /// selector returns this is always an exact bank window; a τ between bank
    /// values falls back to the nearest one.
    pub fn l_long(&self, tau_s: f64) -> f64 {
        self.long
            .iter()
            .min_by_key(|(m, _)| ((*m as f64 * 60.0 - tau_s).abs() * 1000.0) as i64)
            .map(|(_, e)| e.value())
            .unwrap_or(0.0)
    }

    /// The bank windows in minutes, for display and tests.
    pub fn bank_minutes(&self) -> Vec<u64> {
        self.long.iter().map(|(m, _)| *m).collect()
    }

    /// Fold the busy count that was in force since the last change into every
    /// average (one number each), then re-read the counts from the slots. Call
    /// this once per lease change.
    pub fn note_lease_change(&mut self, now: Instant, slots: &[Slot], sessions: &HashMap<SessionId, Session>) {
        if let Some(last) = self.last {
            let sample = self.b as f64;
            if now > last {
                self.short.update(now, sample);
                for (_, e) in &mut self.long {
                    e.update(now, sample);
                }
            }
        }
        self.b = slots.iter().filter(|s| s.busy()).count();
        self.b_act = slots.iter().filter(|s| s.state == LeaseState::Active).count();
        self.b_hi = slots
            .iter()
            .filter(|s| {
                s.state == LeaseState::Active
                    && s.session
                        .as_ref()
                        .and_then(|id| sessions.get(id))
                        .is_some_and(|sess| sess.effective_class().is_normal_or_higher())
            })
            .count();

        if self.last.is_none() {
            // First sight of the engine: seed every average with the count it
            // starts at, so an idle engine reads 0 rather than decaying up.
            let sample = self.b as f64;
            self.short.update(now, sample);
            for (_, e) in &mut self.long {
                e.update(now, sample);
            }
        }
        // Never walk the clock back: an out-of-order call must not rewind the
        // averages' own notion of now.
        self.last = Some(self.last.map_or(now, |l| l.max(now)));
    }
}

/// Pick τ for a `low`/`background` admission: the smallest bank window at or
/// above `clamp(2 × typical run duration, class range)`.
///
/// `bank_minutes` are the `ewma_long_bank` windows (minutes); `range` is the
/// class' `tau_range` in seconds. With no bank window big enough the largest
/// window wins.
pub fn select_tau_s(bank_minutes: &[u64], range: Option<(f64, f64)>, typical_run_s: f64) -> f64 {
    let Some((min_s, max_s)) = range else {
        return 0.0;
    };
    if bank_minutes.is_empty() {
        return 0.0;
    }
    let target = (typical_run_s * 2.0).clamp(min_s, max_s);
    let mut best: Option<f64> = None;
    let mut largest = 0.0_f64;
    for m in bank_minutes {
        let secs = *m as f64 * 60.0;
        largest = largest.max(secs);
        if secs >= target && best.is_none_or(|b| secs < b) {
            best = Some(secs);
        }
    }
    best.unwrap_or(largest)
}

/// One engine: its slots, the sessions that use them and the load signals
/// derived from both.
#[derive(Clone, Debug)]
pub struct Engine {
    /// Backend URL — the engine's identity.
    pub url: String,
    /// The engine's slots, index = slot number.
    pub slots: Vec<Slot>,
    /// Sessions seen on this engine.
    pub sessions: HashMap<SessionId, Session>,
    /// Load signals derived from `slots` and `sessions`.
    pub signals: LoadSignals,
    /// Tunables this engine was created with.
    pub settings: SchedulerSettings,
    /// The engine reports its slots (a real lease engine) rather than running
    /// in fallback mode.
    pub reports_slots: bool,
    /// Requests waiting for a slot, arrival order. The pass (`pass.rs`) drains
    /// and re-ranks it every run.
    pub queue: VecDeque<QueuedRequest>,
    /// Instants of scheduler evictions and steals this engine spent (both
    /// cost a re-prefill and both spend the budget; `top` is exempt).
    evictions: VecDeque<Instant>,
}

impl Engine {
    /// An engine with `slot_count` free slots and no sessions yet.
    pub fn new(url: impl Into<String>, slot_count: usize, settings: &SchedulerSettings) -> Self {
        Engine {
            url: url.into(),
            slots: (0..slot_count).map(Slot::free).collect(),
            sessions: HashMap::new(),
            signals: LoadSignals::new(settings),
            settings: settings.clone(),
            reports_slots: true,
            queue: VecDeque::new(),
            evictions: VecDeque::new(),
        }
    }

    /// Evictions + steals spent inside the current 10 min budget window.
    pub fn evictions_in_window(&self, now: Instant) -> usize {
        self.evictions
            .iter()
            .filter(|t| now.saturating_duration_since(**t) < Self::EVICTION_WINDOW_S)
            .count()
    }

    /// Whether the engine may still evict or steal (`top` work is exempt and
    /// never consults this).
    pub fn eviction_budget_left(&self, now: Instant) -> bool {
        self.evictions_in_window(now) < self.settings.max_evictions_per_10min as usize
    }

    /// Spend one eviction/steal from the budget.
    pub fn spend_eviction(&mut self, now: Instant) {
        self.evictions.push_back(now);
        while self
            .evictions
            .front()
            .is_some_and(|t| now.saturating_duration_since(*t) >= Self::EVICTION_WINDOW_S)
        {
            self.evictions.pop_front();
        }
    }

    /// The eviction-budget window: `max_evictions_per_10min` counts 10 minutes.
    pub const EVICTION_WINDOW_S: Duration = Duration::from_secs(600);

    /// Slot count `S`.
    pub fn s(&self) -> usize {
        self.slots.len()
    }

    /// Admission headroom `H = floor(S / 2)` (spec "Low and background
    /// admission": a one-slot engine has `H = 0`, a 4-slot engine `H = 2`).
    pub fn h(&self) -> usize {
        self.s() / 2
    }

    /// `B`: busy (`ACTIVE` + `HELD`) leases.
    pub fn b(&self) -> usize {
        self.signals.b
    }

    /// `B_act`: leases with a turn in flight.
    pub fn b_act(&self) -> usize {
        self.signals.b_act
    }

    /// `B_hi`: `ACTIVE` leases of `normal` or higher.
    pub fn b_hi(&self) -> usize {
        self.signals.b_hi
    }

    /// The level a comparison for this session uses: its run's stored policy
    /// decision level — decisions, not raw classes, are what rank, evict and
    /// take (spec "Rules that make the policy authoritative") — falling back
    /// to the class table when no decision stands.
    pub fn decision_level(&self, session: &str) -> i32 {
        self.sessions
            .get(session)
            .map(|s| {
                let run = s.run.as_ref();
                // The decision is made before the boost is known; a boosted
                // run stands one step higher until it ends.
                let boost = if s.effective_class() != s.class {
                    crate::scheduler::policy::LEVEL_STEP
                } else {
                    0
                };
                run.and_then(|r| r.decision.as_ref())
                    .map(|d| d.level)
                    .unwrap_or_else(|| crate::scheduler::policy::class_level(s.class))
                    + boost
            })
            .unwrap_or_else(|| crate::scheduler::policy::class_level(Class::Normal))
    }

    /// The class `session` is treated as right now (`normal` when unknown):
    /// see [`Session::effective_class`].
    pub fn effective_class(&self, session: &str) -> Class {
        self.sessions
            .get(session)
            .map(Session::effective_class)
            .unwrap_or(Class::Normal)
    }

    /// `L_short`.
    pub fn l_short(&self) -> f64 {
        self.signals.l_short()
    }

    /// `L_long(τ)`.
    pub fn l_long(&self, tau_s: f64) -> f64 {
        self.signals.l_long(tau_s)
    }

    /// τ for `class` given a session's typical run: smallest bank window at or
    /// above `clamp(2 × typical, class range)` seconds.
    pub fn select_tau(&self, class: Class, typical_run_s: f64) -> f64 {
        select_tau_s(&self.settings.ewma_long_bank, class.tau_range(&self.settings), typical_run_s)
    }

    /// Fold every load signal forward after a lease change. One number per
    /// average, exactly once per call.
    pub fn note_lease_change(&mut self, now: Instant) {
        self.signals.note_lease_change(now, &self.slots, &self.sessions);
    }

    /// How long past the boost period a `low` session is remembered: its boost
    /// clock must still be there when a starved session comes back.
    pub const BOOST_MEMORY_S: u64 = 86_400;

    /// Drop sessions that are IDLE, hold no lease, keep no residency, have
    /// no queue entry, and last completed a turn more than `waste_horizon_s`
    /// ago (spec "Session states": the map must not grow forever — one-turn
    /// `anon-{rid}` sessions self-clean). A named `low` session stays for the
    /// boost period plus a day, or its starvation clock would be lost before
    /// it could fire. Returns the dropped ids.
    pub fn prune_idle(&mut self, now: Instant) -> Vec<String> {
        let horizon = Duration::from_secs(self.settings.waste_horizon_s);
        let low_horizon = horizon.max(Duration::from_secs(
            self.settings.low_boost_after_s.saturating_add(Self::BOOST_MEMORY_S),
        ));
        let gone: Vec<String> = self
            .sessions
            .iter()
            .filter(|(id, s)| {
                let keep = if s.class == Class::Low && !id.starts_with("anon-") {
                    low_horizon
                } else {
                    horizon
                };
                s.state == SessionState::Idle
                    && s.last_turn_end.is_some_and(|t| now.saturating_duration_since(t) > keep)
            })
            .filter(|(id, _)| {
                !self.slots.iter().any(|sl| {
                    sl.session.as_deref() == Some(id.as_str())
                        || sl.resident.as_deref() == Some(id.as_str())
                })
            })
            .filter(|(id, _)| {
                !self.queue.iter().any(|q| q.session.as_str() == id.as_str())
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in &gone {
            self.sessions.remove(id);
        }
        gone
    }

    /// Look a session up, creating it on first sight with its default typical.
    pub fn session_mut(&mut self, id: &str, class: Class) -> &mut Session {
        let default_run_s = self.settings.default_run_s as f64;
        let id = id.to_string();
        self.sessions
            .entry(id.clone())
            .or_insert_with(|| Session::new(id, class, default_run_s))
    }

    /// Slots past their hard deadline: the ones a timer pass must expire.
    pub fn expired_leases(&self, now: Instant) -> Vec<usize> {
        self.slots
            .iter()
            .filter(|s| s.state != LeaseState::Free)
            .filter(|s| s.hard_deadline.is_some_and(|d| d <= now))
            .map(|s| s.index)
            .collect()
    }

    /// When the next deadline or grace expiry falls due, `None` when nothing is
    /// timed. The per-engine timer sleeps until this. A `PARKED` lease past its
    /// grace stays `PARKED` until someone takes the slot, so its old deadline is
    /// no longer an event: counting it would make the timer fire without pause.
    pub fn next_expiry(&self, now: Instant) -> Option<Instant> {
        self.slots
            .iter()
            .filter(|s| s.state != LeaseState::Free)
            .filter_map(|s| s.hard_deadline.map(|d| (s.state, d)))
            .filter(|(state, d)| *state != LeaseState::Parked || *d > now)
            .map(|(_, d)| d)
            .min()
    }

    /// Sleep duration until [`Self::next_expiry`].
    pub fn time_to_next_expiry(&self, now: Instant) -> Option<Duration> {
        self.next_expiry(now)
            .map(|d| d.saturating_duration_since(now))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings() -> SchedulerSettings {
        SchedulerSettings::default()
    }

    /// Base clock for the state tests; everything is offset from it.
    fn t0() -> Instant {
        Instant::now()
    }

    #[test]
    fn states() {
        // Run-start rule: a new session, or one whose previous response had no
        // tool calls, starts a run. A tool wait is mid-run.
        assert!(is_run_start(None));
        assert!(is_run_start(Some(SessionState::Idle)));
        assert!(!is_run_start(Some(SessionState::ToolWait)));
        assert!(!is_run_start(Some(SessionState::Active)));
        assert!(!is_run_start(Some(SessionState::Queued)));

        let s = settings();
        let mut engine = Engine::new("http://e", 2, &s);
        let now = t0();
        // A session arrives: unseen before, so it is a run start.
        let sess = engine.session_mut("s1", Class::Normal);
        assert_eq!(sess.state, SessionState::Idle, "new session has no run");
        assert!(sess.note_request(now, 0.0, false));
        assert_eq!(sess.run.as_ref().map(|r| r.turns), Some(1));
        // The turn runs, then answers a tool call: TOOL_WAIT, still mid-run.
        let sess = engine.sessions.get_mut("s1").unwrap();
        sess.state = SessionState::Active;
        sess.note_response(now + Duration::from_secs(3), true, 900);
        assert_eq!(sess.state, SessionState::ToolWait);
        assert!(sess.run.is_some());
        // The tool result comes back: same run, its turn counts.
        let start = sess.note_request(now + Duration::from_secs(20), 0.0, false);
        assert!(!start, "a tool-wait continuation is not a run start");
        assert_eq!(sess.run.as_ref().map(|r| r.turns), Some(2));
        // A response with no tool calls ends the run and lands IDLE.
        sess.state = SessionState::Active;
        sess.note_response(now + Duration::from_secs(40), false, 1200);
        assert_eq!(sess.state, SessionState::Idle);
        assert!(sess.run.is_none());
        // The next prompt starts a run whatever its slot holds: a PARKED lease
        // does not make it a continuation.
        engine.slots[0].state = LeaseState::Parked;
        engine.slots[0].session = Some("s1".to_string());
        let sess = engine.sessions.get_mut("s1").unwrap();
        assert!(sess.note_request(now + Duration::from_secs(50), 0.0, false));
        assert_eq!(sess.run.as_ref().map(|r| r.turns), Some(1));

        // Body cross-check: the last message role is authoritative both
        // ways; an unreadable body falls back to the session state.
        assert!(!is_run_start_with_body(Some(SessionState::Idle), Some(true)));
        assert!(is_run_start_with_body(Some(SessionState::Idle), Some(false)));
        assert!(is_run_start_with_body(Some(SessionState::ToolWait), Some(false)), "body wins");
        assert!(!is_run_start_with_body(Some(SessionState::ToolWait), None));
        assert!(!is_run_start(Some(SessionState::ToolWait)));
        assert!(is_run_start_with_body(None, None));
        // Typical run: unknown until a run ends, then history drives it.
        let mut sess = Session::new("s2".to_string(), Class::Low, 300.0);
        assert!(!sess.typical_known());
        assert_eq!(sess.typical_run_s(), 300.0);
        let now = t0();
        sess.note_request(now, 0.0, false);
        sess.note_response(now + Duration::from_secs(120), false, 500);
        assert!(sess.typical_known());
        assert!((sess.typical_run_s() - 246.0).abs() < 0.01);
    }

    #[test]
    fn idle_sessions_pruned() {
        // Task 9.2 (D9): IDLE + no lease + no residency + no queue entry,
        // past `waste_horizon_s` — only then does a session leave the map.
        let t = Instant::now();
        let mut engine = Engine::new("http://e", 2, &Default::default());
        let old = t - Duration::from_secs(engine.settings.waste_horizon_s + 60);
        fn mk_idle(engine: &mut Engine, id: &str, old: Instant) {
            let s = engine.session_mut(id, Class::Normal);
            s.state = SessionState::Idle;
            s.last_turn_end = Some(old);
        }
        mk_idle(&mut engine, "gone", old); // idle, unclaimed, past the horizon: pruned
        mk_idle(&mut engine, "warm", old); // idle but its KV is resident: kept
        engine.slots[0].resident = Some("warm".to_string());
        mk_idle(&mut engine, "busy", old); // idle but a lease still names it: kept
        engine.slots[1].session = Some("busy".to_string());
        mk_idle(&mut engine, "waiting", old); // idle past the horizon but queued: kept
        engine.queue.push_back(crate::scheduler::pass::QueuedRequest {
            session: "waiting".to_string(),
            tenant: "waiting".to_string(),
            fairness_group: "default".to_string(),
            arrived_at: t,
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
        });
        mk_idle(&mut engine, "recent", old); // idle but inside the horizon: kept
        engine
            .sessions
            .get_mut("recent")
            .unwrap()
            .last_turn_end = Some(t - Duration::from_secs(engine.settings.waste_horizon_s / 2));
        let pruned = engine.prune_idle(t);
        assert_eq!(pruned, vec!["gone".to_string()]);
        for keep in ["warm", "busy", "waiting", "recent"] {
            assert!(engine.sessions.contains_key(keep), "{keep} must survive");
        }
    }

    #[test]
    fn h_is_half_slots() {
        // Admission headroom H = floor(S/2) (spec "Low and background
        // admission"), not S − 1: a 4-slot engine has H = 2, a 1-slot
        // engine H = 0, a 7-slot engine H = 3.
        let s = settings();
        assert_eq!(Engine::new("http://e", 1, &s).h(), 0);
        assert_eq!(Engine::new("http://e", 2, &s).h(), 1);
        assert_eq!(Engine::new("http://e", 4, &s).h(), 2);
        assert_eq!(Engine::new("http://e", 7, &s).h(), 3);
    }

    #[test]
    fn ewma_tracks_time_weight() {
        let t0 = t0();
        // Idle engine, then ten 5 s runs: the short average rises to ~1 and the
        // long bank barely moves — the "burst of short sessions" path.
        let s = settings();
        let mut engine = Engine::new("http://e", 4, &s);
        engine.note_lease_change(t0);
        assert_eq!(engine.b(), 0);
        assert!(engine.l_short() < 1e-9);
        assert!(engine.l_long(600.0) < 1e-9);

        for i in 0..10u64 {
            let at = t0 + Duration::from_secs(i * 360 + 60);
            engine.slots[0].state = LeaseState::Active;
            engine.slots[0].session = Some("x".to_string());
            engine.sessions.insert(
                "x".to_string(),
                Session::new("x".to_string(), Class::Normal, 300.0),
            );
            engine.note_lease_change(at);
            let back = at + Duration::from_secs(5);
            engine.slots[0].state = LeaseState::Free;
            engine.slots[0].session = None;
            engine.note_lease_change(back);
            let _ = i;
        }
        assert!(
            engine.l_long(600.0) < 0.5,
            "L_long must barely move: {}",
            engine.l_long(600.0)
        );
        assert!(engine.l_short() < 1.0);

        // Held steady at 2 busy for far longer than the short window, the
        // average converges to 2.
        let mut engine = Engine::new("http://e", 4, &s);
        engine.note_lease_change(t0);
        engine.slots[0].state = LeaseState::Active;
        engine.slots[1].state = LeaseState::Held;
        for step in 1..=60u64 {
            engine.note_lease_change(t0 + Duration::from_secs(step * 30));
        }
        assert!((engine.l_short() - 2.0).abs() < 0.01);

        // B / B_act / B_hi: HELD counts in B only, ACTIVE counts in B_act, and
        // only normal-or-higher ACTIVE counts in B_hi.
        let mut engine = Engine::new("http://e", 4, &s);
        for (id, class) in [("n", Class::Normal), ("b", Class::Background)] {
            engine
                .sessions
                .insert(id.to_string(), Session::new(id.to_string(), class, 300.0));
        }
        engine.slots[0].state = LeaseState::Active;
        engine.slots[0].session = Some("n".to_string());
        engine.slots[1].state = LeaseState::Active;
        engine.slots[1].session = Some("b".to_string());
        engine.slots[2].state = LeaseState::Held;
        engine.slots[2].session = Some("b".to_string());
        engine.slots[3].state = LeaseState::Parked;
        engine.slots[3].session = Some("n".to_string());
        engine.note_lease_change(t0);
        assert_eq!(engine.b(), 3, "ACTIVE + HELD, parked excluded");
        assert_eq!(engine.b_act(), 2, "turns in flight");
        assert_eq!(engine.b_hi(), 1, "only the normal ACTIVE counts");
        assert_eq!(engine.h(), 2, "H = floor(S/2)");
        // A one-slot engine has H = 0.
        let one = Engine::new("http://e", 1, &s);
        assert_eq!(one.h(), 0);
    }

    #[test]
    fn tau() {
        let s = settings();
        assert_eq!(s.ewma_long_bank, vec![5, 10, 20, 30, 60]);
        // The spec's example: a low session with a 4-minute typical run gets
        // τ = 10 min (2 × 4 = 8 min, smallest bank window at or above it).
        let tau = engine_tau(&s, Class::Low, 240.0);
        assert_eq!(tau, 600.0);
        // Clamped at the class floor: a 1-minute typical still reads 5 min.
        assert_eq!(engine_tau(&s, Class::Low, 60.0), 300.0);
        // Clamped at the class ceiling: low never reads past 30 min.
        assert_eq!(engine_tau(&s, Class::Low, 3600.0), 1800.0);
        // Background keeps its own 10–60 min window.
        assert_eq!(engine_tau(&s, Class::Background, 240.0), 600.0);
        assert_eq!(engine_tau(&s, Class::Background, 3600.0), 3600.0);
        // Unknown typical uses default_run_s (300 s → 600 s target → 10 min).
        assert_eq!(engine_tau(&s, Class::Low, s.default_run_s as f64), 600.0);
        // Classes without an admission τ get 0.
        assert_eq!(engine_tau(&s, Class::Normal, 600.0), 0.0);
        assert_eq!(engine_tau(&s, Class::Top, 600.0), 0.0);
        // A bank with no window big enough falls back to its largest.
        assert_eq!(
            select_tau_s(&[5, 10], Some((0.0, 7200.0)), 3600.0),
            600.0,
            "target 7200 s: largest bank window wins"
        );
        // L_long picks the bank average at τ.
        let engine = Engine::new("http://e", 2, &s);
        assert!((engine.l_long(600.0) - engine.signals.l_long(600.0)).abs() < 1e-9);
    }

    /// τ through a real engine, so the settings wiring is covered too.
    fn engine_tau(settings: &SchedulerSettings, class: Class, typical_run_s: f64) -> f64 {
        let engine = Engine::new("http://e", 2, settings);
        engine.select_tau(class, typical_run_s)
    }

    #[test]
    fn expiries() {
        let s = settings();
        let mut engine = Engine::new("http://e", 2, &s);
        let now = t0();
        assert_eq!(engine.next_expiry(now), None);
        assert!(engine.expired_leases(now).is_empty());
        engine.slots[0].state = LeaseState::Held;
        engine.slots[0].hard_deadline = Some(now + Duration::from_secs(600));
        engine.slots[1].state = LeaseState::Parked;
        engine.slots[1].hard_deadline = Some(now + Duration::from_secs(60));
        assert_eq!(engine.next_expiry(now), Some(now + Duration::from_secs(60)));
        assert_eq!(
            engine.time_to_next_expiry(now),
            Some(Duration::from_secs(60))
        );
        assert!(engine.expired_leases(now + Duration::from_secs(61)).contains(&1));
        assert!(!engine.expired_leases(now).contains(&1));
        // A park past its grace is no event any more (the timer would spin on
        // it); a HELD lease past its deadline still is.
        let late = now + Duration::from_secs(61);
        assert_eq!(engine.next_expiry(late), Some(now + Duration::from_secs(600)));
        engine.slots[0].state = LeaseState::Free;
        assert_eq!(engine.time_to_next_expiry(late), None);
    }

    #[test]
    fn growth_is_an_ewma_of_the_prompt_increase() {
        let mut s = Session::new("s".to_string(), Class::Normal, 600.0);
        assert_eq!(s.expected_growth(), 0.0);
        s.note_prompt(50_000, 800);
        assert_eq!(s.expected_growth(), 800.0, "first turn: its answer stands in");
        s.note_prompt(52_000, 100);
        assert!((s.expected_growth() - 1_160.0).abs() < 1e-6);
        // A compacted conversation says nothing about growth.
        s.note_prompt(10_000, 100);
        assert!((s.expected_growth() - 1_160.0).abs() < 1e-6);
    }
}
