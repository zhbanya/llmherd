//! The production scheduler state (design D3): one [`EngineRuntime`] per
//! lease-mode engine, keyed by engine url, fed from `src/control.rs` (slot
//! probe → [`SchedulerRegistry::sync_backend`], telemetry poll and the
//! per-engine timer in the engine loop) and consulted by `src/dispatcher.rs`
//! before a request may occupy a lease-mode slot.
//!
//! One `std::sync::Mutex` per engine (the codebase's lock style), and the
//! scheduling pass runs to completion inside it. Fair-mode backends never
//! appear here: [`SchedulerRegistry::kind_of`] answers `Fair` for them and
//! their dispatch keeps the old scheduling exactly.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::lock::LockExt;
use crate::scheduler::admit::{Admission, AdmissionView};
use crate::config::SchedulerMode;
use crate::scheduler::config::{resolve_scheduler, SchedulerKind, SchedulerSettings};
use crate::scheduler::engine::{Engine, LeaseState, SessionId};
use crate::scheduler::gate::PrefillGate;
use crate::scheduler::harness::PlaceBook;
use crate::scheduler::lease;
use crate::scheduler::pass::{
    schedule, FairnessLedger, PassHooks, PassOutcome, PassSink, QueuedRequest, Stall, StallReason,
};
use crate::scheduler::predict::{self, ToolWaitHistory, WaitEnd};
use crate::scheduler::telemetry::{
    CacheModel, EngineTelemetry, EvictRule, KvMode, SEED_PREFILL_TOK_S,
};
use crate::scheduler::top::TopControl;
use crate::scheduler::waste::{self, Cause, TurnFacts, Waste};

/// One queued request's stall: the code and the numbers behind it.
type StallEntry = (StallReason, Vec<(&'static str, String)>);

/// A stall as the dashboard reads it: session, code, numbers.
pub type StallRow = (String, String, Vec<(&'static str, String)>);

/// Everything one lease-mode engine carries between events. All of it is
/// touched only under the one mutex.
pub struct SchedulerState {
    /// The engine's lease state (slots, sessions, queue).
    pub engine: Engine,
    /// Lease-seconds fairness ledger (per engine pool).
    pub ledger: FairnessLedger,
    /// The prefill gate for this engine.
    pub gate: PrefillGate,
    /// Top handling state.
    pub top: TopControl,
    /// Queue-place memory for retried skips (`Retry-After` + grace).
    pub places: PlaceBook,
    /// The queue arrival a skip remembers, so a claimed retry keeps its
    /// place: `(session, run identity) → arrived_at`.
    pub skip_positions: HashMap<(String, String), Instant>,
    /// Completed tool waits per session and tool (the prediction's memory).
    pub waits: ToolWaitHistory,
    /// The open tool wait of a session: the tool names from the response
    /// that started the wait, its bound, and when it started. Cleared when
    /// the answering request completes (`note_wait_end`) — the only path
    /// that records a `Completed` sample.
    pub wait_pending: HashMap<SessionId, (Vec<String>, f64, Instant)>,
    /// The one stall each queued request carries after the latest pass.
    pub stalls: HashMap<SessionId, StallEntry>,
    /// Waste accounting (spec `waste-metrics`): re-prefill and reservation
    /// waste, companions and export numbers.
    pub waste: Waste,
}

impl SchedulerState {
    fn new(url: &str, slots: usize, settings: &SchedulerSettings) -> Self {
        SchedulerState {
            engine: Engine::new(url, slots, settings),
            ledger: FairnessLedger::new(),
            gate: PrefillGate::new(),
            top: TopControl::new(),
            places: PlaceBook::new(Duration::from_secs(settings.retry_place_grace_s)),
            skip_positions: HashMap::new(),
            waits: ToolWaitHistory::new(),
            wait_pending: HashMap::new(),
            stalls: HashMap::new(),
            waste: Waste::new(settings, Instant::now()),
        }
    }
}

/// The pass hooks for production: top handling, admission with the current
/// KV view, and the prefill gate — the stages the library built behind hooks,
/// assembled for the live pass.
struct ProdHooks<'a> {
    top: &'a mut TopControl,
    waste: &'a mut Waste,
    adm: Admission,
    gate: &'a mut PrefillGate,
}

impl PassHooks for ProdHooks<'_> {
    fn top_handling(&mut self, engine: &mut Engine, now: Instant) {
        // A `HELD` lease that turns `PARKED` inside this call was parked by
        // `top`: the holder lost its slot between turns, so the displacement
        // enters the cause split as a preemption (top is budget-exempt).
        let held: Vec<(usize, SessionId)> = engine
            .slots
            .iter()
            .enumerate()
            .filter_map(|(i, s)| {
                (s.state == LeaseState::Held)
                    .then(|| s.session.clone())
                    .map(|sess| (i, sess.unwrap_or_default()))
            })
            .collect();
        <TopControl as PassHooks>::top_handling(self.top, engine, now);
        for (i, sess) in held {
            if sess.is_empty() {
                continue;
            }
            let parked_by_top = engine.slots.get(i).is_some_and(|sl| {
                sl.state == LeaseState::Parked && sl.session.as_deref() == Some(sess.as_str())
            });
            if parked_by_top {
                self.waste.note_cause(&sess, Cause::Preempt, now);
            }
        }
    }

    fn mark_evictions(&self, engine: &mut Engine, now: Instant) {
        self.adm.mark_evictions(engine, now);
    }

    fn top_throttle(
        &self,
        engine: &Engine,
        req: &QueuedRequest,
        now: Instant,
    ) -> bool {
        <TopControl as PassHooks>::top_throttle(self.top, engine, req, now)
    }

    fn admit_run_start(
        &self,
        engine: &Engine,
        req: &QueuedRequest,
        class: crate::scheduler::engine::Class,
    ) -> crate::scheduler::pass::Admit {
        self.adm.admit_run_start(engine, req, class)
    }

    fn prefill_gate(
        &mut self,
        engine: &Engine,
        req: &QueuedRequest,
        class: crate::scheduler::engine::Class,
    ) -> crate::scheduler::pass::Gate {
        let rate = SEED_PREFILL_TOK_S;
        self.gate
            .check(engine, req, class, Instant::now(), &|t| t / rate)
    }
}

/// The KV/rate reading admission runs on, refreshed from telemetry.
fn admission_view(telemetry: &EngineTelemetry) -> AdmissionView {
    AdmissionView {
        fallback: !telemetry.halogen(),
        no_kv_guard: false,
        headroom_tight: telemetry.headroom_tight(),
        kv_free_pct: telemetry.kv_free_pct.map(|p| p as f64),
        kv_headroom_tokens: telemetry
            .cache
            .as_ref()
            .map(|c| c.pool_positions.saturating_sub(c.pool_used)),
        capacity_tokens: telemetry
            .cache
            .as_ref()
            .map(|c| c.pool_positions)
            .unwrap_or(0),
        ctx_tokens: 0,
        max_tokens: 0,
        warm_growth_high: 0.0,
        forget_classes: Vec::new(),
        prefill_tok_s: telemetry.rates.prefill_rate(),
    }
}

/// A pass run collected through a sink: grants and give-ups for the sessions
/// the callers watch.
#[derive(Default)]
struct SinkRun {
    grants: HashSet<SessionId>,
    give_ups: Vec<(SessionId, u16)>,
}

impl PassSink for SinkRun {
    fn dispatch(&mut self, session: &str, _slot: usize) {
        self.grants.insert(session.to_string());
    }
    fn stall(&mut self, _session: &str, _stall: Stall) {}
    fn give_up(&mut self, session: &str, status: u16, _nums: Vec<(&'static str, String)>) {
        self.give_ups.push((session.to_string(), status));
    }
}

/// How many queued requests currently wait under top's turn-boundary
/// throttling — the idle slots `throttle_cost` charges (policy, not waste).
fn throttle_waiters(stalls: &HashMap<SessionId, StallEntry>) -> usize {
    stalls
        .values()
        .filter(|(r, _)| *r == StallReason::TopThrottle)
        .count()
}

/// One scheduling pass on one engine state: run it, refresh the stall map,
/// feed the waste account across it, and report the outcome (grants are
/// collected per caller around the call).
fn run_pass_state(
    st: &mut SchedulerState,
    view: &AdmissionView,
    now: Instant,
    sink: &mut SinkRun,
) -> PassOutcome {
    // Pre-fold: the elapsed seconds belong to the state before the pass.
    st.waste
        .fold(&st.engine, throttle_waiters(&st.stalls), now);
    // Arrivals before the pass: a grant of one of these is one queue wait.
    let pre: HashMap<String, (crate::scheduler::engine::Class, Instant)> = st
        .engine
        .queue
        .iter()
        .map(|q| {
            (
                q.session.clone(),
                (
                    st.engine
                        .sessions
                        .get(&q.session)
                        .map(|s| s.class)
                        .unwrap_or(crate::scheduler::engine::Class::Normal),
                    q.arrived_at,
                ),
            )
        })
        .collect();
    let mut hooks = ProdHooks {
        top: &mut st.top,
        waste: &mut st.waste,
        adm: Admission::new(view.clone()),
        gate: &mut st.gate,
    };
    let out = schedule(&mut st.engine, &mut st.ledger, &mut hooks, now, sink);
    st.stalls = out
        .stalls
        .iter()
        .map(|(s, stl)| (s.clone(), (stl.reason, stl.nums.clone())))
        .collect();
    // Waste feeds the pass produced: steals (cause + prediction-miss watch),
    // queue waits, and the dispatch watch.
    for (victim, predicted) in &out.stolen {
        st.waste.note_cause(victim, Cause::Steal, now);
        st.waste.note_steal(victim, *predicted);
    }
    for (session, _) in &out.dispatched {
        st.waste.note_dispatch(session, now);
        if let Some((class, arrived)) = pre.get(session) {
            st.waste
                .note_queue_wait(*class, now.saturating_duration_since(*arrived).as_secs_f64());
        }
    }
    // Post-fold at the same instant: settles the transitions the pass took.
    let throttled = out
        .stalls
        .iter()
        .filter(|(_, s)| s.reason == StallReason::TopThrottle)
        .count();
    st.waste.fold(&st.engine, throttled, now);
    out
}

/// One lease-mode engine and its driver state.
pub struct EngineRuntime {
    /// The engine url (stable map key).
    pub url: String,
    /// The scheduler state behind the one mutex (codebase lock style).
    pub state: Mutex<SchedulerState>,
    /// The admission KV/rate view, refreshed by the engine loop's telemetry
    /// poll; passes read the last good copy, never a half-polled one.
    pub view: Mutex<AdmissionView>,
    /// The polled telemetry, owned by the engine loop task (awaited behind
    /// its own lock so the request path never blocks on a poll).
    pub telemetry: tokio::sync::Mutex<EngineTelemetry>,
    /// Whether the per-engine timer task has been spawned (spawn-once).
    timer_running: AtomicBool,
    /// Notified on every event so the engine timer wakes and re-arms.
    pub kicked: tokio::sync::Notify,
    /// The tunables this engine was created with (warm model sizing).
    settings: SchedulerSettings,
    /// The LRU warm model refreshed from telemetry polls: the dashboard's
    /// entry-limit suggestion reads it, so it lives with the runtime.
    warm_model: Mutex<Option<CacheModel>>,
}

impl EngineRuntime {
    fn new(url: &str, slots: usize, settings: &SchedulerSettings) -> Self {
        EngineRuntime {
            url: url.to_string(),
            state: Mutex::new(SchedulerState::new(url, slots, settings)),
            view: Mutex::new(AdmissionView::fallback(SEED_PREFILL_TOK_S)),
            telemetry: tokio::sync::Mutex::new(EngineTelemetry::new(settings)),
            timer_running: AtomicBool::new(false),
            kicked: tokio::sync::Notify::new(),
            settings: settings.clone(),
            warm_model: Mutex::new(None),
        }
    }

    /// Poll one engine's telemetry (`/props`, `/slots`, `/cache` at the
    /// `telemetry_poll_s` cadence) and refresh the admission view. Called
    /// from the engine loop task; awaiting here never blocks the request
    /// path, which reads the last good view instead.
    pub async fn poll_telemetry(&self, client: &reqwest::Client, token: Option<&str>) {
        let now = Instant::now();
        let view = {
            let mut tel = self.telemetry.lock().await;
            let _ = tel.refresh(client, &self.url, token, now).await;
            // Keep the dashboard's warm model current: capacity from the pool,
            // entry caps and entries-per-conversation from the counters.
            {
                let mut wm = self.warm_model.lock_or_recover();
                let (cap, source) = CacheModel::resolve_capacity(
                    tel.cache.as_ref().map(|c| c.pool_positions),
                    None,
                    tel.slots.unwrap_or(1) as usize,
                    0,
                );
                let model = wm.get_or_insert_with(|| {
                    CacheModel::new(
                        KvMode::SharedPool,
                        EvictRule::HalogenKeepNewest,
                        cap,
                        source,
                        &self.settings,
                    )
                });
                if let Some(c) = &tel.cache {
                    model.note_cache_counters(c);
                }
            }
            admission_view(&tel)
        };
        *self.view.lock_or_recover() = view;
    }

    /// The warm fields of the overview payload (task 2.5): the entry-limit
    /// suggestion from the warm model, and the warm-guess accuracy — fed from
    /// the waste account's WarmCalibration once completions score their warm
    /// guesses (task 9.x); `null` until the first score.
    pub fn warm_summary(&self) -> serde_json::Value {
        let wm = self.warm_model.lock_or_recover();
        let entry = wm.as_ref().and_then(|m| m.entry_limit_suggestion());
        drop(wm);
        let accuracy = self.state.lock_or_recover().waste.warm_accuracy();
        serde_json::json!({
            "entry_limit_suggestion": entry,
            "warm_accuracy": accuracy,
        })
    }

    /// The waste fields of the overview payload (task 9.5): the windowed
    /// waste shares, `waste_of_busy`, the warm accuracy and the KV headroom
    /// the admission last saw — engine totals.
    pub fn waste_summary(&self) -> serde_json::Value {
        let now = Instant::now();
        let mut st = self.state.lock_or_recover();
        let mut obj = serde_json::Map::new();
        let windows = st.waste.windows_min();
        for w in &windows {
            obj.insert(
                format!("waste_{w}m"),
                serde_json::json!(st.waste.share(now, None, *w)),
            );
        }
        let busy_w = *windows
            .iter()
            .filter(|w| **w <= waste::RING_MINUTES as u64)
            .max()
            .unwrap_or(&15);
        obj.insert(
            "waste_of_busy".to_string(),
            serde_json::json!(st.waste.waste_of_busy(now, None, busy_w)),
        );
        obj.insert(
            "warm_accuracy".to_string(),
            serde_json::json!(st.waste.warm_accuracy()),
        );
        drop(st);
        let view = self.view.lock_or_recover();
        obj.insert("kv_free_pct".to_string(), serde_json::json!(view.kv_free_pct));
        serde_json::Value::Object(obj)
    }

    /// Run one scheduling pass with the last good view and a throwaway sink.
    pub fn run_pass(&self, now: Instant) -> PassOutcome {
        let view = self.view.lock_or_recover().clone();
        let mut st = self.state.lock_or_recover();
        run_pass_state(&mut st, &view, now, &mut SinkRun::default())
    }

    /// Sleep this long to the nearest lease/grace expiry (at most 5 s so the
    /// loop still refreshes telemetry on quiet engines).
    pub fn wake_after(&self) -> Duration {
        let st = self.state.lock_or_recover();
        st.engine
            .time_to_next_expiry(Instant::now())
            .unwrap_or(Duration::from_secs(2))
            .min(Duration::from_secs(2))
    }
}

/// One lease-mode request to admit for a pass: what the dispatcher knows
/// about it when its backend runs in lease mode.
#[derive(Clone, Debug)]
pub struct GrantReq<'a> {
    /// Scheduler session identity (the proxy's session tag).
    pub session: &'a str,
    /// The priority class decided for this run.
    pub class: crate::scheduler::engine::Class,
    /// Whether this request starts a run (else it continues one).
    pub run_start: bool,
    /// Whether the warm estimate believes the prompt is cached.
    pub warm: bool,
    /// Uncached prompt tokens `P` (0 until measured).
    pub uncached_tokens: u64,
    /// `X-Max-Queue-Seconds` bound for a yielding run start.
    pub max_queue_s: Option<Duration>,
    /// The run identity a skipped retry claims its place with (see
    /// [`PlaceBook`]); empty means no place memory for this request.
    pub run_id: &'a str,
    /// The `X-Fairness-Group` claim (empty = the default group).
    pub fairness_group: &'a str,
    /// `X-No-Kv-Guard`: this pass skips the KV headroom rule for the request.
    pub no_kv_guard: bool,
}

/// The scheduler registry: lease-mode engines keyed by url, owned by
/// `AppState`. `sync_backend` is the control loop's entry (slot probe →
/// `resolve_scheduler`); `kind_of` answers the dispatcher's per-backend
/// branch; [`Self::grant`] is the lease-mode admission seam for one request.
#[derive(Default)]
pub struct SchedulerRegistry {
    engines: Mutex<HashMap<String, Arc<EngineRuntime>>>,
    settings: Mutex<SchedulerSettings>,
    /// Off until the config carries scheduler settings; with it off every
    /// backend resolves `Fair` and dispatch schedules exactly as before the
    /// scheduler existed.
    enabled: AtomicBool,
}

impl SchedulerRegistry {
    /// A registry with default settings, disabled until switched on.
    pub fn new() -> Self {
        Self::default()
    }

    /// Switch lease mode on/off as a whole (config reload). Turning it off
    /// drops every engine so the fair path serves everything.
    pub fn set_enabled(&self, on: bool) {
        self.enabled.store(on, Ordering::Relaxed);
        if !on {
            self.engines.lock_or_recover().clear();
        }
    }

    /// Whether lease mode is active anywhere.
    pub fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    /// Replace the settings (config reload). Existing engines keep their
    /// lease state; new passes read the new tunables.
    pub fn set_settings(&self, settings: SchedulerSettings) {
        *self.settings.lock_or_recover() = settings;
    }

    /// A settings snapshot.
    pub fn settings(&self) -> SchedulerSettings {
        self.settings.lock_or_recover().clone()
    }

    /// The mode one backend resolves: `Fair` when the registry is off;
    /// else `resolve_scheduler(configured, detected_slots)`.
    pub fn kind_of(
        &self,
        configured: Option<SchedulerMode>,
        slots: Option<u32>,
    ) -> SchedulerKind {
        if !self.enabled() {
            return SchedulerKind::Fair;
        }
        resolve_scheduler(configured, slots)
    }

    /// The slot probe's hook (control health round): keep or create the
    /// engine for `url` when it resolves to lease mode, drop it otherwise.
    /// Returns the resolved kind.
    pub fn sync_backend(
        &self,
        url: &str,
        configured: Option<SchedulerMode>,
        slots: Option<u32>,
    ) -> SchedulerKind {
        let kind = self.kind_of(configured, slots);
        let mut map = self.engines.lock_or_recover();
        match kind {
            SchedulerKind::Fair => {
                map.remove(url);
            }
            SchedulerKind::Lease => {
                let n = slots.unwrap_or(1) as usize;
                let settings = self.settings();
                if let Some(rt) = map.get(url) {
                    let mut st = rt.state.lock_or_recover();
                    if st.engine.s() != n {
                        // The slot count moved: the lease matrix is rebuilt
                        // fresh (same semantics as a proxy restart).
                        st.engine = Engine::new(url, n, &st.engine.settings);
                    }
                } else {
                    map.insert(
                        url.to_string(),
                        Arc::new(EngineRuntime::new(url, n, &settings)),
                    );
                }
            }
        }
        kind
    }

    /// The runtime for an engine, when it is in lease mode.
    pub fn get(&self, url: &str) -> Option<Arc<EngineRuntime>> {
        self.engines.lock_or_recover().get(url).cloned()
    }

    /// Whether this scheduler has state for the engine (lease mode or not).
    pub fn has(&self, url: &str) -> bool {
        self.engines.lock_or_recover().contains_key(url)
    }

    /// Lease-mode urls currently registered (engine timer loops, dashboard).
    pub fn urls(&self) -> Vec<String> {
        let mut v: Vec<String> = self.engines.lock_or_recover().keys().cloned().collect();
        v.sort();
        v
    }

    /// Queued requests per lease engine. The dispatcher counts a lease queue
    /// as occupied capacity when it picks where the next request goes: the
    /// engine owns the wait, but the work is already assigned there
    /// (design D1). The runtime arcs are cloned out of the map before their
    /// state locks, so no registry lock is held across them.
    pub fn pending_map(&self) -> std::collections::HashMap<String, usize> {
        let rts: Vec<Arc<EngineRuntime>> =
            self.engines.lock_or_recover().values().cloned().collect();
        rts.iter()
            .map(|rt| {
                let n = rt.state.lock_or_recover().engine.queue.len();
                (rt.url.clone(), n)
            })
            .collect()
    }

    /// The dispatcher's per-request seam: register the session, run a pass,
    /// and answer whether this session may occupy a slot now. `Some(true)`
    /// means the scheduler leased a slot and dispatched the turn — the
    /// dispatcher forwards the request; `Some(false)` means it stays queued
    /// at the proxy (the stall map carries its one reason); `None` means the
    /// engine is not in lease mode (the fair path stays in charge).
    pub fn grant(&self, url: &str, req: &GrantReq<'_>) -> Option<bool> {
        let session = req.session;
        let rt = self.get(url)?;
        let now = Instant::now();
        let view = rt.view.lock_or_recover().clone();
        let granted = {
            let st = &mut *rt.state.lock_or_recover();
            // Resume path: a pass this seam ran earlier — or the engine
            // timer's pass — already leased this session a slot. The
            // dispatcher learns of grants only through here, so an ACTIVE
            // lease of this session answers as granted (at most one lease
            // per session, so this is never a double dispatch).
            if st
                .engine
                .slots
                .iter()
                .any(|s| s.state == LeaseState::Active && s.session.as_deref() == Some(session))
            {
                st.engine.queue.retain(|q| q.session != session);
                st.stalls.remove(session);
                true
            } else {
            st.waste
                .fold(&st.engine, throttle_waiters(&st.stalls), now);
            // The warm guess rides with the request: the completion scores it.
            st.waste.note_guess(session, req.warm);
            let mut view = view;
            view.no_kv_guard = req.no_kv_guard;
            st.engine.session_mut(session, req.class);
            let sid = session.to_string();
            {
                let sess = st.engine.sessions.get_mut(&sid).expect("session exists");
                sess.tenant = sid.clone();
                if !req.fairness_group.is_empty() {
                    sess.fairness_group = req.fairness_group.to_string();
                }
            }
            // A retry inside `Retry-After` + grace keeps its queue place:
            // the claimed place hands back the arrival the skip remembered.
            let arrived = if !req.run_id.is_empty() && st.places.claim(session, req.run_id, now) {
                st.skip_positions
                    .remove(&(sid.clone(), req.run_id.to_string()))
                    .unwrap_or(now)
            } else {
                now
            };
            st.engine
                .sessions
                .get_mut(&sid)
                .expect("session exists")
                .note_request(now, 0.0, req.warm);
            if !st.engine.queue.iter().any(|q| q.session == sid) {
                st.engine.queue.push_back(QueuedRequest {
                    session: sid.clone(),
                    tenant: sid.clone(),
                    fairness_group: if req.fairness_group.is_empty() {
                        "default".to_string()
                    } else {
                        req.fairness_group.to_string()
                    },
                    arrived_at: arrived,
                    mid_run: !req.run_start,
                    run_start: req.run_start,
                    warm: req.warm,
                    max_queue_s: req.max_queue_s,
                    reclaim: false,
                    uncached_tokens: req.uncached_tokens,
                    bypass_prefill_gate: req.class == crate::scheduler::engine::Class::Top,
                    boosted: false,
                });
            }
            let mut sink = SinkRun::default();
            run_pass_state(st, &view, now, &mut sink);
            sink.grants.contains(session)
            }
        };
        rt.kicked.notify_waiters();
        Some(granted)
    }

    /// Response-complete event from the stream pump: tool calls hold the slot
    /// across the tool wait, none end the run. The pass runs right after.
    /// `tool_timeout_s` is the producing request's effective tool timeout
    /// (header or default); the prediction falls back to `default_short_s`
    /// with no tool history. Kept for the plain event shape — the dispatcher
    /// drives [`Self::note_turn_end_pred`] with the real header and names.
    pub fn note_turn_end(
        &self,
        url: &str,
        session: &str,
        had_tool_calls: bool,
        ctx_tokens: u64,
        tool_timeout_s: u64,
    ) {
        self.note_turn_end_pred(
            url,
            session,
            had_tool_calls,
            ctx_tokens,
            Some(&tool_timeout_s.to_string()),
            &[],
        );
    }

    /// The full turn-end event (task 2.5): first close any open tool wait
    /// (a `Completed` sample enters the history), then hold with the REAL
    /// prediction ([`predict::hold_with_prediction`]: `X-Tool-Timeout` and
    /// the per-tool medians, no timeout/2 placeholder) or park on run end,
    /// then apply the turn-boundary marks (evict / preempt / reclaim) — a
    /// marked lease is released only now, never mid-generation — and pass.
    pub fn note_turn_end_pred(
        &self,
        url: &str,
        session: &str,
        had_tool_calls: bool,
        ctx_tokens: u64,
        tool_timeout_header: Option<&str>,
        tools: &[&str],
    ) {
        let Some(rt) = self.get(url) else {
            return;
        };
        let now = Instant::now();
        let view = rt.view.lock_or_recover().clone();
        {
            let st = &mut *rt.state.lock_or_recover();
            st.waste
                .fold(&st.engine, throttle_waiters(&st.stalls), now);
            // The answering request completed: its tool wait is over, and it
            // was long enough to sample (a Completed end only).
            if let Some((wait_tools, timeout_s, started)) = st.wait_pending.remove(session) {
                let names: Vec<&str> = wait_tools.iter().map(String::as_str).collect();
                st.waits.note_wait_end(
                    session,
                    &names,
                    timeout_s,
                    now.saturating_duration_since(started).as_secs_f64(),
                    WaitEnd::Completed,
                );
            }
            if let Some(s) = st.engine.sessions.get_mut(session) {
                s.note_response(now, had_tool_calls, ctx_tokens);
            }
            if let Some(slot) = st
                .engine
                .slots
                .iter()
                .find(|sl| sl.session.as_deref() == Some(session))
                .map(|sl| sl.index)
            {
                if had_tool_calls {
                    let plan = predict::hold_with_prediction(
                        &mut st.engine,
                        &st.waits,
                        slot,
                        session,
                        tools,
                        tool_timeout_header,
                        now,
                    );
                    st.wait_pending.insert(
                        session.to_string(),
                        (tools.iter().map(|t| t.to_string()).collect(), plan.timeout_s as f64, now),
                    );
                } else {
                    lease::end_run(&mut st.engine, slot, now);
                }
                // Turn-boundary discipline: marks set while the turn ran take
                // effect now (evict/preempt release the lease; a reclaim
                // hands the slot back to its lender).
                let effects = lease::apply_turn_marks(&mut st.engine, slot, now);
                // Displacement causes for the waste cause split.
                for eff in effects {
                    match eff {
                        lease::MarkEffect::Evicted(s) => {
                            st.waste.note_cause(&s, Cause::Evict, now)
                        }
                        lease::MarkEffect::Preempted(s) => {
                            st.waste.note_cause(&s, Cause::Preempt, now)
                        }
                        lease::MarkEffect::Reclaimed { .. } => {}
                    }
                }
            }
            run_pass_state(st, &view, now, &mut SinkRun::default());
        }
        rt.kicked.notify_waiters();
    }

    /// The first token arrived: the prefill gate's busy holder is done
    /// (gate rule: one prefill at a time), and the lease has produced output
    /// — the stale-run safety net stands down. Safe to call for any session.
    pub fn note_prefill_done(&self, url: &str, session: &str) {
        let Some(rt) = self.get(url) else {
            return;
        };
        {
            let mut st = rt.state.lock_or_recover();
            st.gate.note_prefill_done(session);
            lease::note_produced(&mut st.engine, session);
        }
        rt.kicked.notify_waiters();
    }

    /// The upstream response head arrived for a granted turn: the turn is
    /// live (it produced), so the stale-run safety net stands down. Safe to
    /// call for any session.
    pub fn note_run_live(&self, url: &str, session: &str) {
        let Some(rt) = self.get(url) else {
            return;
        };
        lease::note_produced(&mut rt.state.lock_or_recover().engine, session);
    }

    /// The client disconnected: the lease frees (resident KV kept), a queued
    /// request leaves the queue, and an open tool wait is NOT recorded — a
    /// disconnect measures the harness dying, not the tool.
    pub fn note_disconnect(&self, url: &str, session: &str) {
        let Some(rt) = self.get(url) else {
            return;
        };
        let now = Instant::now();
        let view = rt.view.lock_or_recover().clone();
        {
            let st = &mut *rt.state.lock_or_recover();
            st.waste
                .fold(&st.engine, throttle_waiters(&st.stalls), now);
            if let Some((wait_tools, timeout_s, started)) = st.wait_pending.remove(session) {
                let names: Vec<&str> = wait_tools.iter().map(String::as_str).collect();
                st.waits.note_wait_end(
                    session,
                    &names,
                    timeout_s,
                    now.saturating_duration_since(started).as_secs_f64(),
                    WaitEnd::Disconnect,
                );
            }
            let _ = lease::disconnect(&mut st.engine, session, now);
            if let Some(s) = st.engine.sessions.get_mut(session) {
                s.note_disconnect(now);
            }
            st.engine.queue.retain(|q| q.session != session);
            st.stalls.remove(session);
            run_pass_state(st, &view, now, &mut SinkRun::default());
        }
        rt.kicked.notify_waiters();
    }

    /// A queued request was answered `429` (its `X-Max-Queue-Seconds` or the
    /// harness hold ended): remember its place for a retry inside
    /// `Retry-After` + grace and take it out of the queue — the harness's
    /// retry re-enters through [`Self::grant`] with the same run identity.
    pub fn note_skip(
        &self,
        url: &str,
        session: &str,
        run_id: &str,
        retry_after: Duration,
        stall_code: &str,
    ) {
        let Some(rt) = self.get(url) else {
            return;
        };
        let now = Instant::now();
        {
            let st = &mut *rt.state.lock_or_recover();
            st.waste
                .fold(&st.engine, throttle_waiters(&st.stalls), now);
            let arrived = st
                .engine
                .queue
                .iter()
                .find(|q| q.session == session)
                .map(|q| q.arrived_at)
                .unwrap_or(now);
            st.engine.queue.retain(|q| q.session != session);
            st.stalls.remove(session);
            if !run_id.is_empty() {
                st.places.note_skipped(session, run_id, now, retry_after);
                st.skip_positions
                    .insert((session.to_string(), run_id.to_string()), arrived);
            }
            st.places.prune(now);
            let _ = stall_code;
        }
        rt.kicked.notify_waiters();
    }

    /// Whether a queued request is past its `X-Max-Queue-Seconds` and not
    /// boosted — the dispatcher's cue to answer it (harness give-up rule;
    /// the pass only reports the intent, the dispatcher delivers the answer).
    pub fn give_up_ready(&self, url: &str, session: &str) -> bool {
        self.get(url).is_some_and(|rt| {
            let st = rt.state.lock_or_recover();
            let now = Instant::now();
            st.engine.queue.iter().any(|q| {
                q.session == session
                    && !q.boosted
                    && q.max_queue_s
                        .is_some_and(|b| now.saturating_duration_since(q.arrived_at) >= b)
            })
        })
    }

    /// The session's scheduler state before this request (run-start
    /// detection input); `None` for a session the engine has not seen.
    pub fn prev_state(&self, url: &str, session: &str) -> Option<crate::scheduler::engine::SessionState> {
        self.get(url).and_then(|rt| {
            rt.state
                .lock_or_recover()
                .engine
                .sessions
                .get(session)
                .map(|s| s.state)
        })
    }

    /// Warm by the lease board's own memory: some slot still holds this
    /// session's KV as its resident (the warm estimate's cheap form at the
    /// dispatcher seam).
    pub fn is_warm(&self, url: &str, session: &str) -> bool {
        self.get(url).is_some_and(|rt| {
            rt.state
                .lock_or_recover()
                .engine
                .slots
                .iter()
                .any(|s| s.resident.as_deref() == Some(session))
        })
    }

    /// The stall map snapshot for the dashboard: session → (code, numbers).
    pub fn stalls(&self, url: &str) -> Vec<StallRow> {
        let Some(rt) = self.get(url) else {
            return Vec::new();
        };
        let st = rt.state.lock_or_recover();
        let mut v: Vec<StallRow> = st
            .stalls
            .iter()
            .map(|(s, (r, n))| (s.clone(), r.code().to_string(), n.clone()))
            .collect();
        v.sort();
        v
    }

    /// Mark the timer task for `url` as started (spawn-once guard: `true`
    /// the first time, `false` afterwards).
    pub fn claim_timer(&self, url: &str) -> bool {
        self.get(url)
            .is_some_and(|rt| !rt.timer_running.swap(true, Ordering::SeqCst))
    }

    /// Run one pass on every engine and return the nearest wake-up across
    /// engines (a caller without per-engine loops can drive all of them).
    pub fn tick(&self) -> Option<Duration> {
        let now = Instant::now();
        let mut next: Option<Duration> = None;
        for rt in self.engines.lock_or_recover().values() {
            rt.run_pass(now);
            rt.kicked.notify_waiters();
            next = Some(next.map_or(rt.wake_after(), |n| n.min(rt.wake_after())));
        }
        next
    }

    /// Evictions spent from the budget on one engine (dashboard counter).
    pub fn evictions_in_window(&self, url: &str) -> usize {
        self.get(url)
            .map(|rt| {
                let st = rt.state.lock_or_recover();
                st.engine.evictions_in_window(Instant::now())
            })
            .unwrap_or(0)
    }

    /// The warm overview fields of one lease engine (entry-limit suggestion,
    /// warm accuracy); null when the engine has no runtime.
    pub fn warm_summary(&self, url: &str) -> serde_json::Value {
        self.get(url)
            .map(|rt| rt.warm_summary())
            .unwrap_or_else(|| serde_json::Value::Null)
    }

    /// The waste overview fields of one lease engine; null when the engine
    /// has no runtime — a fair backend answers waste as not-collected.
    pub fn waste_summary(&self, url: &str) -> serde_json::Value {
        self.get(url)
            .map(|rt| rt.waste_summary())
            .unwrap_or_else(|| serde_json::Value::Null)
    }

    /// The Prometheus export rows of one lease engine (the `waste-metrics`
    /// delta); empty when the engine has no runtime. The caller adds the
    /// engine label.
    pub fn waste_rows(&self, url: &str) -> Vec<waste::Metric> {
        let Some(rt) = self.get(url) else {
            return Vec::new();
        };
        let now = Instant::now();
        let mut st = rt.state.lock_or_recover();
        let slots = st.engine.s();
        st.waste.export(slots, now)
    }

    /// A measured completion from the dispatcher's completion path (the
    /// task 9.1 feed): prompt tokens, the measured cached hit (`None` when
    /// the engine reports none — the fallback estimate applies), the measured
    /// prefill seconds and this turn's decode rate. No-op for unknown engines
    /// and for turns with no prompt count.
    pub fn note_completion(
        &self,
        url: &str,
        session: &str,
        prompt: u64,
        cached_hit: Option<u64>,
        prompt_secs: Option<f64>,
        decode_rate: Option<f64>,
    ) {
        if prompt == 0 {
            return;
        }
        let Some(rt) = self.get(url) else {
            return;
        };
        let rate = rt.view.lock_or_recover().prefill_tok_s;
        let now = Instant::now();
        let mut st = rt.state.lock_or_recover();
        let class = st
            .engine
            .sessions
            .get(session)
            .map(|s| s.class)
            .unwrap_or(crate::scheduler::engine::Class::Normal);
        st.waste.observe_turn(&TurnFacts {
            now,
            session,
            class,
            prompt,
            cached_hit,
            prompt_secs,
            prefill_rate: rate,
            decode_rate,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::SchedulerMode;
    use crate::scheduler::engine::{Class, LeaseState};

    fn reg() -> SchedulerRegistry {
        let r = SchedulerRegistry::new();
        r.set_enabled(true);
        r
    }

    #[test]
    fn scheduler_fair_unchanged() {
        // Same backends, `scheduler: fair` config: the registry keeps its
        // hands off — kind_of says Fair, no runtime exists, and grant is a
        // no-op (`None`), so the fair dispatch path runs exactly as before.
        let r = reg();
        assert_eq!(
            r.sync_backend("http://fair", Some(SchedulerMode::Fair), Some(4)),
            SchedulerKind::Fair
        );
        assert!(!r.has("http://fair"));
        assert_eq!(r.grant("http://fair", &GrantReq { session: "s1", class: Class::Normal, run_start: true, warm: false, uncached_tokens: 0, max_queue_s: None, run_id: "", fairness_group: "", no_kv_guard: false }), None);
        assert!(r.urls().is_empty());
        // With the registry off entirely (no scheduler settings in the
        // config), even a slot-reporting engine reads Fair.
        let off = SchedulerRegistry::new();
        assert_eq!(off.kind_of(None, Some(4)), SchedulerKind::Fair);
        assert_eq!(off.sync_backend("http://e", None, Some(4)), SchedulerKind::Fair);
        assert!(!off.has("http://e"));
    }

    #[test]
    fn lease_admission_and_hold() {
        // Lease mode on a 1-slot engine: the first request is granted, the
        // second waits while the slot is ACTIVE, and a tool wait HELDS the
        // slot so its own session keeps it across the wait.
        let r = reg();
        assert_eq!(
            r.sync_backend("http://e", Some(SchedulerMode::Lease), Some(1)),
            SchedulerKind::Lease
        );
        assert!(r.has("http://e"));
        assert_eq!(r.grant("http://e", &GrantReq { session: "a", class: Class::Normal, run_start: true, warm: false, uncached_tokens: 0, max_queue_s: None, run_id: "", fairness_group: "", no_kv_guard: false }), Some(true));
        // a's turn is ACTIVE; b queues with a stall, no slot.
        assert_eq!(r.grant("http://e", &GrantReq { session: "b", class: Class::Normal, run_start: true, warm: false, uncached_tokens: 0, max_queue_s: None, run_id: "", fairness_group: "", no_kv_guard: false }), Some(false));
        let stalls = r.stalls("http://e");
        assert!(stalls.iter().any(|(s, _, _)| s == "b"), "b carries its stall");
        // a finishes its turn with tool calls: the slot HELDS; b still waits
        // (a tool wait keeps the lease), a's follow-up is granted directly.
        r.note_turn_end("http://e", "a", true, 600_000, 30);
        assert_eq!(r.grant("http://e", &GrantReq { session: "b", class: Class::Normal, run_start: false, warm: false, uncached_tokens: 0, max_queue_s: None, run_id: "", fairness_group: "", no_kv_guard: false }), Some(false));
        assert_eq!(r.grant("http://e", &GrantReq { session: "a", class: Class::Normal, run_start: false, warm: true, uncached_tokens: 0, max_queue_s: None, run_id: "", fairness_group: "", no_kv_guard: false }), Some(true));
        // a ends its run clean: the lease parks; the parked holder takes it
        // back within grace, and b waits for the park grace to pass.
        r.note_turn_end("http://e", "a", false, 1200, 600);
        assert_eq!(r.grant("http://e", &GrantReq { session: "a", class: Class::Normal, run_start: true, warm: true, uncached_tokens: 0, max_queue_s: None, run_id: "", fairness_group: "", no_kv_guard: false }), Some(true), "parked holder");
        assert_eq!(r.grant("http://e", &GrantReq { session: "b", class: Class::Normal, run_start: false, warm: false, uncached_tokens: 0, max_queue_s: None, run_id: "", fairness_group: "", no_kv_guard: false }), Some(false), "park grace");
        // The timer wake is a real duration, and tick runs every engine.
        let rt = r.get("http://e").unwrap();
        assert!(rt.wake_after() <= Duration::from_secs(5));
        assert!(r.tick().is_some() || r.urls().is_empty());
    }

    #[test]
    fn lease_resume_and_single_slot() {
        // The dispatcher learns of a lease only through this seam. A pass
        // (the engine timer's, or an earlier grant of this same request)
        // that already leased the session's slot therefore answers the next
        // grant as granted — and a session never ends up holding two slots.
        let r = reg();
        assert_eq!(
            r.sync_backend("http://e", Some(SchedulerMode::Lease), Some(2)),
            SchedulerKind::Lease
        );
        let g = GrantReq {
            session: "a",
            class: Class::Normal,
            run_start: true,
            warm: false,
            uncached_tokens: 0,
            max_queue_s: None,
            run_id: "",
            fairness_group: "",
            no_kv_guard: false,
        };
        assert_eq!(r.grant("http://e", &g), Some(true));
        // The repeat grant (the lease is already ACTIVE for this session)
        // resumes as granted and does not re-queue or take a second slot.
        assert_eq!(r.grant("http://e", &g), Some(true));
        let rt = r.get("http://e").unwrap();
        let st = rt.state.lock_or_recover();
        assert_eq!(
            st.engine
                .slots
                .iter()
                .filter(|s| s.session.as_deref() == Some("a"))
                .count(),
            1,
            "at most one lease per session"
        );
        assert!(
            st.engine.queue.iter().all(|q| q.session != "a"),
            "the resume path does not re-queue"
        );
    }

    #[test]
    fn drive() {
        // The drive-path seams task 2.5 wires into the dispatcher: skip
        // place memory, the real tool-wait prediction, the prefill note and
        // the disconnect that frees the lease but keeps the resident KV.
        let r = reg();
        assert_eq!(
            r.sync_backend("http://e", Some(SchedulerMode::Lease), Some(1)),
            SchedulerKind::Lease
        );
        fn g(s: &str, run_start: bool, mq: Option<Duration>) -> GrantReq<'_> {
            GrantReq {
                session: s,
                class: Class::Low,
                run_start,
                warm: false,
                uncached_tokens: 50,
                max_queue_s: mq,
                run_id: "r1",
                fairness_group: "team",
                no_kv_guard: true,
            }
        }
        assert_eq!(r.grant("http://e", &g("a", true, None)), Some(true));
        r.note_prefill_done("http://e", "a");
        // Real prediction: no history, `X-Tool-Timeout: 300` → T_pred is the
        // short default, the hard deadline the full timeout plus grace.
        r.note_turn_end_pred("http://e", "a", true, 1200, Some("300"), &["grep"]);
        {
            let rt = r.get("http://e").unwrap();
            let st = rt.state.lock_or_recover();
            let slot = &st.engine.slots[0];
            assert_eq!(slot.state, LeaseState::Held);
            let ret = slot
                .expected_return
                .unwrap()
                .saturating_duration_since(Instant::now());
            assert!(
                ret <= Duration::from_secs(6),
                "T_pred = min(300, default_short): {ret:?}"
            );
            assert!(slot.hard_deadline.unwrap() > Instant::now() + Duration::from_secs(300));
        }
        // A low run start with X-Max-Queue-Seconds: still queued, not yet
        // due; a skip answers it and remembers its place for the retry.
        assert_eq!(
            r.grant("http://e", &g("b", true, Some(Duration::from_secs(60)))),
            Some(false)
        );
        assert!(!r.give_up_ready("http://e", "b"), "inside the bound");
        r.note_skip("http://e", "b", "r1", Duration::from_secs(30), "no_slot");
        {
            let rt = r.get("http://e").unwrap();
            let mut st = rt.state.lock_or_recover();
            assert!(
                st.engine.queue.iter().all(|q| q.session != "b"),
                "the skip takes it out of the queue"
            );
            assert!(
                st.places.claim("b", "r1", Instant::now()),
                "a retry inside Retry-After + grace claims its place"
            );
        }
        // Disconnect: the lease frees, the resident session still marks the
        // warm KV (until another session leases the slot).
        r.note_disconnect("http://e", "a");
        {
            let rt = r.get("http://e").unwrap();
            let st = rt.state.lock_or_recover();
            assert_eq!(st.engine.slots[0].state, LeaseState::Free);
            assert_eq!(st.engine.slots[0].resident.as_deref(), Some("a"));
        }
    }
}
