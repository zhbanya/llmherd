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
use crate::scheduler::admit::{Admission, AdmissionView, WarmPeer};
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
    CacheModel, EngineRates, EngineTelemetry, EvictRule, KvMode, SEED_PREFILL_TOK_S,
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
    /// Lease-seconds fairness ledger shared by every engine of the
    /// registry's one default pool (design D3): lease seconds spend against
    /// a tenant's whole pool, not one engine. Lock order: engine first,
    /// then the pool.
    pub pool: Arc<Mutex<FairnessLedger>>,
    /// The prefill gate for this engine.
    pub gate: PrefillGate,
    /// Top handling state.
    pub top: TopControl,
    /// Queue-place memory for retried skips (`Retry-After` + grace).
    pub places: PlaceBook,
    /// The queue arrival a skip remembers, so a claimed retry keeps its
    /// place: `(session, run identity) → arrived_at`.
    pub skip_positions: HashMap<(String, String), Instant>,
    /// The last queue-overflow session (`queue_max` bound, spec "Bounded
    /// yielding queue"): the give-up answer reads this to label its stall
    /// `queue_full` instead of the generic `engine_unavailable`.
    pub queue_full: Option<String>,
    /// Completed tool waits per session and tool (the prediction's memory).
    pub waits: ToolWaitHistory,
    /// The open tool wait of a session: the tool names from the response
    /// that started the wait, its bound, and when it started. Closed when
    /// the answering request ARRIVES: the wait is what the tool took, not the
    /// queueing and generation that follow.
    pub wait_pending: HashMap<SessionId, (Vec<String>, f64, Instant)>,
    /// The one stall each queued request carries after the latest pass.
    pub stalls: HashMap<SessionId, StallEntry>,
    /// Waste accounting (spec `waste-metrics`): re-prefill and reservation
    /// waste, companions and export numbers.
    pub waste: Waste,
    /// Rates measured by the completion path (spec "Event-driven scheduling
    /// pass"): prefill from prompt tokens over prompt seconds, decode from
    /// generated tokens over generation seconds. They take precedence over
    /// the polled view's rate once anything has been observed.
    pub measured: EngineRates,
}

impl SchedulerState {
    fn new(
        url: &str,
        slots: usize,
        settings: &SchedulerSettings,
        pool: Arc<Mutex<FairnessLedger>>,
    ) -> Self {
        SchedulerState {
            engine: Engine::new(url, slots, settings),
            pool,
            gate: PrefillGate::new(),
            top: TopControl::new(),
            places: PlaceBook::new(Duration::from_secs(settings.retry_place_grace_s)),
            skip_positions: HashMap::new(),
            waits: ToolWaitHistory::new(),
            wait_pending: HashMap::new(),
            stalls: HashMap::new(),
            queue_full: None,
            waste: Waste::new(settings, Instant::now()),
            measured: EngineRates::new(),
        }
    }

    /// Close `session`'s open tool wait, if any: its answer arrived, or it
    /// never will (`end`). An answer after the hard deadline counts as a
    /// deadline pass, whatever the caller saw.
    fn close_wait(&mut self, session: &str, end: WaitEnd, now: Instant) {
        let Some((tools, timeout_s, started)) = self.wait_pending.remove(session) else {
            return;
        };
        let actual = now.saturating_duration_since(started).as_secs_f64();
        let deadline = timeout_s + self.engine.settings.network_grace_s as f64;
        let end = if end == WaitEnd::Completed && actual > deadline {
            WaitEnd::Deadline
        } else {
            end
        };
        let names: Vec<&str> = tools.iter().map(String::as_str).collect();
        self.waits
            .note_wait_end(session, &names, timeout_s, actual, end);
    }

    /// The prefill rate every cost is computed at: measured by completions
    /// once any was observed, the polled view's (seeded) rate until then.
    fn prefill_rate(&self, view: &AdmissionView) -> f64 {
        if self.measured.prefill_measured() {
            self.measured.prefill_rate()
        } else {
            view.prefill_tok_s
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
    /// The engine's prefill rate for gate stall costs: measured first.
    prefill_rate: f64,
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

    fn mark_evictions(&mut self, engine: &mut Engine, now: Instant) {
        // A HELD victim is evicted on the spot: attribute its next re-prefill.
        let held: Vec<(usize, SessionId)> = engine
            .slots
            .iter()
            .filter(|s| s.state == LeaseState::Held)
            .filter_map(|s| s.session.clone().map(|id| (s.index, id)))
            .collect();
        self.adm.mark_evictions(engine, now);
        for (i, sess) in held {
            if engine.slots[i].state == LeaseState::Free {
                self.waste.note_cause(&sess, Cause::Evict, now);
            }
        }
    }

    fn reconcile_gate(&mut self, engine: &Engine) {
        self.gate.reconcile(engine);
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
        let rate = self.prefill_rate;
        self.gate
            .check(engine, req, class, Instant::now(), &|t| t / rate)
    }

    fn prefill_rate(&self) -> f64 {
        self.prefill_rate
    }
}

/// The KV/rate reading admission runs on, refreshed from telemetry.
fn admission_view(telemetry: &EngineTelemetry) -> AdmissionView {
    AdmissionView {
        fallback: !telemetry.halogen(),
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
        warm_growth_high: 0.0,
        warm: Vec::new(),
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

/// The engine-wide admission view of one pass: the last polled counters, the
/// measured prefill rate, and what the cache model says about the warm
/// conversations. Every pass builds it, whichever event ran the pass, and each
/// queued request brings its own reservation — so a run refused on arrival is
/// judged by the same numbers when the timer asks again.
fn pass_view(rt: &EngineRuntime, st: &SchedulerState) -> AdmissionView {
    let mut view = rt.view.lock_or_recover().clone();
    view.prefill_tok_s = st.prefill_rate(&view);
    if let Some(model) = rt.warm_model.lock_or_recover().as_ref() {
        // `warm()` lists most-recently-used first; the model forgets at the tail.
        view.warm = model
            .warm()
            .map(|e| WarmPeer {
                session: e.session.clone(),
                class: st.engine.effective_class(&e.session),
                reservation: e.reservation(),
            })
            .collect();
        view.warm.reverse();
        view.warm_growth_high = view
            .warm
            .iter()
            .filter(|p| p.class.is_normal_or_higher())
            .filter_map(|p| st.engine.sessions.get(&p.session))
            .map(|s| s.expected_growth())
            .sum();
    }
    view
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
    let prefill_rate = st.prefill_rate(view);
    let mut hooks = ProdHooks {
        top: &mut st.top,
        waste: &mut st.waste,
        adm: Admission::new(view.clone()),
        gate: &mut st.gate,
        prefill_rate,
    };
    // The pool ledger locks after the engine (design D3's lock order).
    let pool = Arc::clone(&st.pool);
    let mut ledger = pool.lock_or_recover();
    let out = schedule(&mut st.engine, &mut ledger, &mut hooks, now, sink);
    drop(ledger);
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
    settings: Mutex<SchedulerSettings>,
    /// The LRU warm model refreshed from telemetry polls: the dashboard's
    /// entry-limit suggestion reads it, so it lives with the runtime.
    pub warm_model: Mutex<Option<CacheModel>>,
}

impl EngineRuntime {
    fn new(
        url: &str,
        slots: usize,
        settings: &SchedulerSettings,
        pool: Arc<Mutex<FairnessLedger>>,
    ) -> Self {
        EngineRuntime {
            url: url.to_string(),
            state: Mutex::new(SchedulerState::new(url, slots, settings, pool)),
            view: Mutex::new(AdmissionView::fallback(SEED_PREFILL_TOK_S)),
            telemetry: tokio::sync::Mutex::new(EngineTelemetry::new(settings)),
            timer_running: AtomicBool::new(false),
            kicked: tokio::sync::Notify::new(),
            settings: Mutex::new(settings.clone()),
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
                let sched_settings = self.settings.lock_or_recover();
                let mut wm = self.warm_model.lock_or_recover();
                let (cap, source) = CacheModel::resolve_capacity(
                    tel.cache.as_ref().map(|c| c.pool_positions),
                    None,
                    tel.slots.unwrap_or(1) as usize,
                    0,
                );
                let model = wm.get_or_insert_with(|| {
                    // The mode comes from the polled engine (design D10):
                    // a halogen pool is shared and forgets keep-newest;
                    // a fallback engine is slot-bound plain LRU.
                    let (mode, rule) = if tel.halogen() {
                        (KvMode::SharedPool, EvictRule::HalogenKeepNewest)
                    } else {
                        (KvMode::SlotBound, EvictRule::PlainLru)
                    };
                    CacheModel::new(mode, rule, cap, source, &sched_settings)
                });
                // `/cache` can start answering after the model was built, and
                // the engine can come back with another pool size. A missed
                // poll changes nothing: the last good shape stands.
                if tel.halogen() {
                    model.reconfigure(
                        KvMode::SharedPool,
                        EvictRule::HalogenKeepNewest,
                        cap,
                        source,
                    );
                }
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
        let halogen = !self.view.lock_or_recover().fallback;
        let st = self.state.lock_or_recover();
        // Startup values the proxy cannot read, doubted only where the engine
        // reports the counters that show the symptom.
        let warnings: Vec<&'static str> = if halogen {
            st.waste
                .calib()
                .warnings()
                .into_iter()
                .map(|w| w.message())
                .collect()
        } else {
            Vec::new()
        };
        serde_json::json!({
            "entry_limit_suggestion": entry,
            "warm_accuracy": st.waste.warm_accuracy(),
            "warnings": warnings,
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
        let mut st = self.state.lock_or_recover();
        let view = pass_view(self, &st);
        let out = run_pass_state(&mut st, &view, now, &mut SinkRun::default());
        // Housekeeping on the way out (task 9.2, D9): finished one-turn
        // sessions leave the map once nobody could come back for them.
        st.engine.prune_idle(now);
        out
    }

    /// Sleep this long to the nearest lease/grace expiry — at most 2 s, so
    /// the loop still refreshes telemetry on quiet engines.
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
    /// The authenticated tenant identity (the queue's user key; the `ip-`
    /// address fallback when no key). Fairness and the pool ledger charge
    /// this, never the session tag (design D3). Empty falls back to the
    /// session id (tests and custom callers).
    pub tenant: &'a str,
    /// The priority class decided for this run.
    pub class: crate::scheduler::engine::Class,
    /// Whether this request starts a run (else it continues one).
    pub run_start: bool,
    /// Whether the warm estimate believes the prompt is cached.
    pub warm: bool,
    /// Uncached prompt tokens `P`: the whole prompt for a cold request.
    pub uncached_tokens: u64,
    /// `X-Max-Queue-Seconds` bound for a yielding run start.
    pub max_queue_s: Option<Duration>,
    /// The run identity a skipped retry claims its place with (see
    /// [`PlaceBook`]); empty means no place memory for this request.
    pub run_id: &'a str,
    /// The `X-Fairness-Group` claim (empty = the default group).
    pub fairness_group: &'a str,
    /// The request's `max_tokens` reservation, 0 when unstated.
    pub max_tokens: u64,
    /// `X-No-Kv-Guard`: this pass skips the KV headroom rule for the request.
    pub no_kv_guard: bool,
}

/// A request arrived: file its session, close the tool wait it answers, fix the
/// run's policy decision at a run start, and queue it.
fn enqueue(st: &mut SchedulerState, req: &GrantReq<'_>, now: Instant) {
    let session = req.session;
    // A tool result ends the wait it answers; a new prompt in the middle of one
    // says nothing about how long the tool takes.
    st.close_wait(
        session,
        if req.run_start {
            WaitEnd::Disconnect
        } else {
            WaitEnd::Completed
        },
        now,
    );
    st.waste.note_return(session, now);
    let tenant = if req.tenant.is_empty() {
        session
    } else {
        req.tenant
    };
    // A retry inside `Retry-After` + grace keeps its queue place: the claimed
    // place hands back the arrival the skip remembered.
    let arrived_at = if !req.run_id.is_empty() && st.places.claim(session, req.run_id, now) {
        st.skip_positions
            .remove(&(session.to_string(), req.run_id.to_string()))
            .unwrap_or(now)
    } else {
        now
    };
    // The lease this session lost to a steal, if the borrower still has it: the
    // lender ranks first in its class and may claim it back.
    let reclaim = lease::borrowed_slot(&st.engine, session).is_some();
    let policy = crate::scheduler::policy::policy_by_name(
        &st.engine.settings.policy,
        &st.engine.settings,
    )
    .unwrap_or_else(|_| crate::scheduler::policy::DefaultPolicy::new(&st.engine.settings));
    let sess = st.engine.session_mut(session, req.class);
    sess.tenant = tenant.to_string();
    if req.run_start {
        // The body says a new run starts even when the last one never closed
        // (an interrupted tool wait): close it, so the new run gets its own
        // class, decision, clock and boost.
        if sess.state != crate::scheduler::engine::SessionState::Idle {
            sess.finish_run(now);
        }
        sess.class = req.class;
    }
    sess.note_request(now, 0.0, req.warm);
    // The run's policy decision is fixed at run start: rank, eviction, steal and
    // gate bypass compare its fields from here on, not the bare class.
    if let Some(run) = sess.run.as_mut()
        && run.decision.is_none()
    {
        use crate::scheduler::policy::{PolicyContext, PriorityPolicy};
        let d = policy.decide(&PolicyContext {
            tenant,
            fairness_group: req.fairness_group,
            ..PolicyContext::for_class(sess.class)
        });
        sess.fairness_group = d.fairness_group.clone();
        run.decision = Some(d);
    }
    let run = sess.run.as_ref();
    // What this request newly reserves in the pool (spec "KV headroom margin"):
    // a cold start its context plus `max_tokens`, a warm one its expected
    // growth, never less than the new prompt tokens it is known to bring.
    let reserve_tokens = if req.warm {
        (sess.expected_growth().ceil() as u64).max(req.uncached_tokens)
    } else {
        sess.ctx_tokens
            .max(req.uncached_tokens)
            .saturating_add(req.max_tokens)
    };
    let queued = QueuedRequest {
        session: session.to_string(),
        tenant: tenant.to_string(),
        fairness_group: sess.fairness_group.clone(),
        arrived_at,
        mid_run: !req.run_start,
        run_start: req.run_start,
        warm: req.warm,
        max_queue_s: req.max_queue_s,
        reclaim,
        uncached_tokens: req.uncached_tokens,
        reserve_tokens,
        no_kv_guard: req.no_kv_guard,
        bypass_prefill_gate: run
            .and_then(|r| r.decision.as_ref())
            .map_or(sess.class == crate::scheduler::engine::Class::Top, |d| {
                d.capabilities.bypass_prefill_gate
            }),
        boosted: !req.run_start && run.is_some_and(|r| r.boosted),
    };
    st.queue_full = None;
    st.engine.queue.push_back(queued);
}

/// The scheduler registry: lease-mode engines keyed by url, owned by
/// `AppState`. `sync_backend` is the control loop's entry (slot probe →
/// `resolve_scheduler`); `kind_of` answers the dispatcher's per-backend
/// branch; [`Self::grant`] is the lease-mode admission seam for one request.
#[derive(Default)]
pub struct SchedulerRegistry {
    engines: Mutex<HashMap<String, Arc<EngineRuntime>>>,
    settings: Mutex<SchedulerSettings>,
    /// Whether lease mode is available at all. `main` switches it on at
    /// startup, with default settings when the config carries none; off (a
    /// bare registry, tests) every backend resolves `Fair`.
    enabled: AtomicBool,
    /// The one default pool's fairness ledger (D3): every engine of this
    /// registry shares it; a second pool would carry its own.
    pool: Arc<Mutex<FairnessLedger>>,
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

    /// Replace the settings (config reload). The push reaches every live
    /// engine (design D7): the engine's own copy for the next pass, the
    /// place-book grace, and the copy the telemetry poll builds its warm
    /// model from. Lease state itself survives; only the knobs move.
    pub fn set_settings(&self, settings: SchedulerSettings) {
        *self.settings.lock_or_recover() = settings.clone();
        for rt in self.engines.lock_or_recover().values() {
            *rt.settings.lock_or_recover() = settings.clone();
            let mut st = rt.state.lock_or_recover();
            st.engine.settings = settings.clone();
            st.places = PlaceBook::new(Duration::from_secs(settings.retry_place_grace_s));
        }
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
                        Arc::new(EngineRuntime::new(url, n, &settings, self.pool.clone())),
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
            // The dispatcher asks again on every scheduler event while the
            // request waits; only its first ask is an arrival.
            if let Some(q) = st.engine.queue.iter_mut().find(|q| q.session == session) {
                q.warm = req.warm;
            } else {
                enqueue(st, req, now);
            }
            let view = pass_view(&rt, st);
            let mut sink = SinkRun::default();
            run_pass_state(st, &view, now, &mut sink);
            if sink.grants.contains(session) {
                true
            } else {
                // The bounded yielding queue (spec "Bounded yielding
                // queue"): the bound applies to what the pass could not
                // dispatch — at most `queue_max` yielding run starts wait
                // while admission denies them. The overflow leaves the queue
                // again and answers 429 under the give-up rules; enforcing
                // after the pass keeps a just-freed slot honest.
                if req.run_start && req.class <= crate::scheduler::engine::Class::Low {
                    let waiting = st
                        .engine
                        .queue
                        .iter()
                        .filter(|q| {
                            q.run_start
                                && st.engine.sessions.get(&q.session).is_some_and(|s| {
                                    s.class <= crate::scheduler::engine::Class::Low
                                })
                        })
                        .count();
                    if waiting > st.engine.settings.queue_max as usize {
                        st.engine.queue.retain(|q| q.session != session);
                        st.stalls.remove(session);
                        // The overflow session leaves no trace behind: drop
                        // the map entry this grant created unless a lease,
                        // a residency or another queue entry claims it.
                        let claimed = st.engine.slots.iter().any(|sl| {
                            sl.session.as_deref() == Some(session)
                                || sl.resident.as_deref() == Some(session)
                        }) || st.engine.queue.iter().any(|q| q.session == session);
                        if !claimed {
                            st.engine.sessions.remove(session);
                        }
                        st.queue_full = Some(session.to_string());
                        // The pass above may have granted OTHER sessions
                        // inside this call — wake their holds before the
                        // early return skips the tail's notify.
                        rt.kicked.notify_waiters();
                        return None;
                    }
                }
                false
            }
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

    /// The full turn-end event (task 2.5): free the prefill gate, then hold with the REAL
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
        {
            let st = &mut *rt.state.lock_or_recover();
            st.waste
                .fold(&st.engine, throttle_waiters(&st.stalls), now);
            // Whatever the response looked like — streamed, whole, an upstream
            // error — its prefill is over.
            st.gate.note_prefill_done(session);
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
            let view = pass_view(&rt, st);
            run_pass_state(st, &view, now, &mut SinkRun::default());
        }
        rt.kicked.notify_waiters();
    }

    /// The first output arrived: the prefill gate's busy holder is done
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
        {
            let st = &mut *rt.state.lock_or_recover();
            st.waste
                .fold(&st.engine, throttle_waiters(&st.stalls), now);
            st.close_wait(session, WaitEnd::Disconnect, now);
            st.gate.note_prefill_done(session);
            // A client that left the queue before its run got a slot did not
            // run: its starvation clock must not restart.
            let never_ran = st
                .engine
                .queue
                .iter()
                .any(|q| q.session == session && q.run_start);
            if never_ran && let Some(s) = st.engine.sessions.get_mut(session) {
                s.abandon_run_start(now);
            }
            let _ = lease::disconnect(&mut st.engine, session, now);
            if let Some(s) = st.engine.sessions.get_mut(session) {
                s.note_disconnect(now);
            }
            st.engine.queue.retain(|q| q.session != session);
            st.stalls.remove(session);
            let view = pass_view(&rt, st);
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
            let (arrived, run_start) = st
                .engine
                .queue
                .iter()
                .find(|q| q.session == session)
                .map_or((now, false), |q| (q.arrived_at, q.run_start));
            st.engine.queue.retain(|q| q.session != session);
            // The run never started: a retry starts it afresh, with its own
            // clock (a `top` run's bound would otherwise refuse every retry).
            if run_start && let Some(s) = st.engine.sessions.get_mut(session) {
                s.abandon_run_start(now);
            }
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

    /// Whether a queued request is past its `X-Max-Queue-Seconds` (and not
    /// boosted), or a `top` run start past its `top_run_bound_s` — the dispatcher's cue to answer it (harness give-up rule;
    /// the pass only reports the intent, the dispatcher delivers the answer).
    pub fn give_up_ready(&self, url: &str, session: &str) -> bool {
        self.get(url).is_some_and(|rt| {
            let st = rt.state.lock_or_recover();
            let now = Instant::now();
            st.engine.queue.iter().any(|q| {
                q.session == session
                    && ((!q.boosted
                        && q.max_queue_s
                            .is_some_and(|b| now.saturating_duration_since(q.arrived_at) >= b))
                        || crate::scheduler::top::run_bound_expired(&st.engine, q, now).is_some())
            })
        })
    }

    /// Estimated seconds until this session gets its turn: its queue
    /// position plus the busy slots' predicted returns (design D10 — the
    /// give-up `Retry-After` input; `wake_after` caps at 2 s for timer
    /// accuracy and would always read as the 5 s floor). Requests fill the
    /// slots in waves: the one at queue position `p` waits for the `p`-th
    /// predicted slot free-up, cycling the slot list at the average turn.
    pub fn estimated_wait_s(&self, url: &str, session: &str) -> f64 {
        let Some(rt) = self.get(url) else {
            return 0.0;
        };
        let st = rt.state.lock_or_recover();
        let now = Instant::now();
        let pos = st
            .engine
            .queue
            .iter()
            .position(|q| q.session == session)
            .unwrap_or(0);
        let mut frees: Vec<f64> = st
            .engine
            .slots
            .iter()
            .map(|sl| match sl.state {
                LeaseState::Held => {
                    crate::scheduler::lease::t_rem(&st.engine, sl.index, now).unwrap_or(0.0)
                }
                LeaseState::Active => sl
                    .session
                    .as_deref()
                    .and_then(|id| st.engine.sessions.get(id))
                    .and_then(|s| s.run.as_ref())
                    .map(|r| {
                        let budget = r.tau_s.max(st.engine.settings.default_run_s as f64);
                        let elapsed =
                            now.saturating_duration_since(r.started).as_secs_f64();
                        (budget - elapsed).max(0.0)
                    })
                    .unwrap_or(0.0),
                _ => 0.0,
            })
            .collect();
        frees.sort_by(|a, b| a.total_cmp(b));
        let n = frees.len().max(1);
        let avg = frees.iter().sum::<f64>() / n as f64;
        frees[pos % n] + (pos / n) as f64 * avg
    }

    /// Context tokens of the session's last prompt (`0` for a stranger).
    /// The warm prefill delta subtracts it from the prompt estimate
    /// (design D9).
    pub fn last_ctx_tokens(&self, url: &str, session: &str) -> u64 {
        self.get(url)
            .map(|rt| {
                rt.state
                    .lock_or_recover()
                    .engine
                    .sessions
                    .get(session)
                    .map(|s| s.ctx_tokens)
                    .unwrap_or(0)
            })
            .unwrap_or(0)
    }

    /// Whether this session is the engine's last queue overflow — the input
    /// for the give-up answer's `queue_full` stall label.
    pub fn queue_full(&self, url: &str, session: &str) -> bool {
        self.get(url).is_some_and(|rt| {
            rt.state.lock_or_recover().queue_full.as_deref() == Some(session)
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
            let st = rt.state.lock_or_recover();
            let slot = st
                .engine
                .sessions
                .get(session)
                .and_then(|s| s.slot);
            // Cache telemetry answers first (task 2.3): the LRU warm model
            // knows what the shared pool actually holds. Slot residency is
            // the fallback where no cache telemetry exists (no `/cache`, so
            // the fallback view stands).
            let warm = rt.warm_model.lock_or_recover();
            if !rt.view.lock_or_recover().fallback
                && let Some(m) = warm.as_ref()
            {
                return m.is_warm(session, slot);
            }
            drop(warm);
            st.engine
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
    #[allow(clippy::too_many_arguments)] // one completion's fact sheet
    pub fn note_completion(
        &self,
        url: &str,
        session: &str,
        prompt: u64,
        cached_hit: Option<u64>,
        prompt_secs: Option<f64>,
        completion: u64,
        gen_secs: Option<f64>,
        max_tokens: u64,
    ) {
        if prompt == 0 {
            return;
        }
        let Some(rt) = self.get(url) else {
            return;
        };
        let now = Instant::now();
        let mut st = rt.state.lock_or_recover();
        let rate = st.prefill_rate(&rt.view.lock_or_recover());
        let decode_rate = gen_secs
            .filter(|g| *g > 0.0)
            .map(|g| completion as f64 / g);
        let class = st
            .engine
            .sessions
            .get(session)
            .map(|s| s.class)
            .unwrap_or(crate::scheduler::engine::Class::Normal);
        // Rates (task 2.1, spec "Event-driven scheduling pass"): prefill
        // from the uncached prompt over its seconds, decode from the
        // generated tokens over the generation seconds at the turn's stream
        // count. A turn without the timing pair teaches nothing.
        let uncached = prompt.saturating_sub(cached_hit.unwrap_or(0));
        if uncached > 0
            && let Some(ps) = prompt_secs.filter(|s| *s > 0.0)
        {
            st.measured.observe_prefill(uncached as f64, ps);
        }
        if completion > 0
            && let Some(gs) = gen_secs.filter(|g| *g > 0.0)
        {
            let streams = st.engine.b_act().max(1);
            // The meter holds the ENGINE's total at this stream count; one turn
            // measured its own share of it.
            st.measured
                .observe_decode(streams, completion as f64 * streams as f64, gs);
        }
        // Where the cache hit ended, against where the last prompt ended.
        let prev_prompt = st.engine.sessions.get(session).map_or(0, |s| s.last_prompt);
        if prev_prompt > 0
            && let Some(hit) = cached_hit
        {
            st.waste.calib_mut().note_cache_n(hit, prev_prompt);
        }
        if let Some(s) = st.engine.sessions.get_mut(session) {
            s.note_prompt(prompt, completion);
        }
        // Warm model (task 2.3): the completion teaches the cache model the
        // turn's context and its asked-for reservation.
        {
            let slot = st.engine.sessions.get(session).and_then(|s| s.slot);
            let mut wm = rt.warm_model.lock_or_recover();
            if let Some(m) = wm.as_mut() {
                m.note_turn(session, prompt.saturating_add(completion), max_tokens, slot, now);
            }
        }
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
        // The score just taken may have moved the trusted capacity, and the
        // turn moved the measured ceiling: both bound the warm window.
        if let Some(m) = rt.warm_model.lock_or_recover().as_mut() {
            let ceiling = m.warm_capacity();
            if m.kv_mode == KvMode::SharedPool && ceiling > 0 {
                st.waste.calib_mut().set_measured_max(ceiling);
                m.set_warm_limit(st.waste.calib().capacity());
            }
        }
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
    fn note_completion_feeds_engine_rates() {
        // Task 2.1: the completion path feeds the engine's rate meters —
        // prefill from the uncached prompt over its seconds, decode from the
        // generated pair at the turn's stream count.
        use crate::scheduler::telemetry::SEED_PREFILL_TOK_S;
        let r = reg();
        assert_eq!(
            r.sync_backend("http://e", Some(SchedulerMode::Lease), Some(2)),
            SchedulerKind::Lease
        );
        r.note_completion(
            "http://e",
            "s",
            50_000,
            Some(10_000),
            Some(25.0),
            500,
            Some(2.5),
            4096,
        );
        let rt = r.get("http://e").unwrap();
        let st = rt.state.lock_or_recover();
        assert!(st.measured.prefill_measured());
        // 40k uncached over 25 s is 1600 tok/s; one EMA step above the seed.
        let p = st.measured.prefill_rate();
        assert!(p > SEED_PREFILL_TOK_S && p < 1600.0, "prefill moved: {p}");
        assert!(st.measured.decode_measured(1), "the decode meter turned measured");
    }

    #[test]
    fn warm_from_cache_model_not_residency() {
        // Task 2.3: with cache telemetry the LRU warm model answers warmth;
        // slot residency is only the fallback without cache telemetry.
        use crate::scheduler::telemetry::{CapacitySource, CacheModel, EvictRule, KvMode};
        let r = reg();
        assert_eq!(
            r.sync_backend("http://e", Some(SchedulerMode::Lease), Some(2)),
            SchedulerKind::Lease
        );
        let rt = r.get("http://e").unwrap();
        // No cache telemetry (the fallback view stands): residency answers.
        rt.state.lock_or_recover().engine.slots[0].resident = Some("s".to_string());
        assert!(r.is_warm("http://e", "s"), "the residency fallback stands");
        // Cache telemetry arrives (a halogen engine): the model decides now.
        // `s` is resident nowhere, but its last turn is inside the window.
        rt.view.lock_or_recover().fallback = false;
        let mut model = CacheModel::new(
            KvMode::SharedPool,
            EvictRule::HalogenKeepNewest,
            200_000,
            CapacitySource::PoolPositions,
            &r.settings(),
        );
        model.note_turn("s", 30_000, 4096, None, Instant::now());
        *rt.warm_model.lock_or_recover() = Some(model);
        assert!(r.is_warm("http://e", "s"), "warm from the cache model");
        assert!(!r.is_warm("http://e", "other"), "nothing warm for `other`");
    }

    #[test]
    fn grant_charges_the_real_tenant() {
        // Task 3.1: fairness charges the authenticated tenant, not the
        // session tag copied onto itself. Two sessions of one tenant share
        // the tenant's ledger row; the session id only answers when the
        // caller has no tenant to name.
        let r = reg();
        assert_eq!(
            r.sync_backend("http://e", Some(SchedulerMode::Lease), Some(2)),
            SchedulerKind::Lease
        );
        fn greq<'a>(session: &'a str, tenant: &'a str) -> GrantReq<'a> {
            GrantReq {
                session,
                tenant,
                class: Class::Normal,
                run_start: true,
                warm: false,
                uncached_tokens: 0,
                max_queue_s: None,
                run_id: "",
                fairness_group: "",
                no_kv_guard: false,
                max_tokens: 0,
            }
        }
        assert_eq!(r.grant("http://e", &greq("s1", "alice")), Some(true));
        assert_eq!(r.grant("http://e", &greq("s2", "alice")), Some(true));
        // The engine has two slots: `s3` queues, and its queued row still
        // carries its tenant for ranking and charge.
        assert_eq!(r.grant("http://e", &greq("s3", "")), Some(false));
        let rt = r.get("http://e").unwrap();
        let st = rt.state.lock_or_recover();
        assert_eq!(st.engine.sessions["s1"].tenant, "alice");
        assert_eq!(st.engine.sessions["s2"].tenant, "alice");
        assert_eq!(st.engine.sessions["s3"].tenant, "s3", "the session fallback");
        // The queued rows carry the tenant too — ranking and charge read them.
        for q in st.engine.queue.iter() {
            match q.session.as_str() {
                "s1" | "s2" => assert_eq!(q.tenant, "alice"),
                "s3" => assert_eq!(q.tenant, "s3"),
                other => panic!("{other}"),
            }
        }
    }

    #[test]
    fn ledger_shared_across_pool_engines() {
        // Task 3.2: one default pool, one ledger (design D3): a tenant's
        // lease seconds on one engine show in the pool the next engine
        // charges against.
        let r = reg();
        for url in ["http://e1", "http://e2"] {
            assert_eq!(
                r.sync_backend(url, Some(SchedulerMode::Lease), Some(1)),
                SchedulerKind::Lease
            );
        }
        let rt1 = r.get("http://e1").unwrap();
        let rt2 = r.get("http://e2").unwrap();
        assert!(
            Arc::ptr_eq(&rt1.state.lock_or_recover().pool, &rt2.state.lock_or_recover().pool),
            "both engines hold the one pool ledger"
        );
        // A turn on e1 charges the ledger through the pass; e2's ledger view
        // is the same row: read usage from either side and it agrees.
        let g = GrantReq {
            session: "s",
            tenant: "alice",
            class: Class::Normal,
            run_start: true,
            warm: false,
            uncached_tokens: 0,
            max_queue_s: None,
            run_id: "",
            fairness_group: "",
            no_kv_guard: false,
            max_tokens: 0,
        };
        assert_eq!(r.grant("http://e1", &g), Some(true));
        // The pass charges lease seconds for the busy span it sees; a pass
        // two seconds later writes the first row for `alice`.
        rt1.run_pass(Instant::now() + std::time::Duration::from_secs(2));
        let u1 = rt1.state.lock_or_recover().pool.lock_or_recover().usage(
            "alice",
            "level-200",
            Instant::now(),
            3600.0,
        );
        let u2 = rt2.state.lock_or_recover().pool.lock_or_recover().usage(
            "alice",
            "level-200",
            Instant::now(),
            3600.0,
        );
        assert!(u1 > 0.0, "the active lease charged the pool");
        assert_eq!(u1, u2, "both engines read the one row");
    }

    #[test]
    fn tool_calls_list_decides_hold() {
        // Design D6: a non-empty tool_calls list holds the lease even when
        // the finish reason says stop; the finish reason only decides when
        // no list could be read; a plain stop body ends the run.
        let stop_with_calls = br#"{"choices":[{"finish_reason":"stop","message":{"tool_calls":[{"function":{"name":"grep"}}]}}]}"#;
        let (had, names) = crate::dispatcher::turn_had_tool_calls(stop_with_calls);
        assert!(had && names == vec!["grep".to_string()]);
        let finish_only = br#"{"choices":[{"finish_reason":"tool_calls","message":{"content":"x"}}]}"#;
        let (had, names) = crate::dispatcher::turn_had_tool_calls(finish_only);
        assert!(had && names.is_empty(), "the finish reason is the fallback");
        let plain_stop = br#"{"choices":[{"finish_reason":"stop","message":{"content":"done"}}]}"#;
        let (had, _) = crate::dispatcher::turn_had_tool_calls(plain_stop);
        assert!(!had, "run end");
    }

    #[test]
    fn queue_max_overflows_to_429() {
        // Spec "Bounded yielding queue": while admission denies them, at most
        // `queue_max` yielding run starts wait; the overflow answers 429
        // (the give-up signal) after the pass had its chance to dispatch.
        let r = reg();
        let mut s = r.settings();
        s.queue_max = 2;
        r.set_settings(s);
        assert_eq!(
            r.sync_backend("http://e", Some(SchedulerMode::Lease), Some(2)),
            SchedulerKind::Lease
        );
        fn req<'a>(session: &'a str, class: Class) -> GrantReq<'a> {
            GrantReq {
                session,
                tenant: "",
                class,
                run_start: true,
                warm: false,
                uncached_tokens: 0,
                max_queue_s: None,
                run_id: "",
                fairness_group: "",
                no_kv_guard: false,
                max_tokens: 0,
            }
        }
        let lo = |session| req(session, Class::Low);
        // Both slots are held busy: every low run start queues — until the
        // bound is reached.
        assert_eq!(r.grant("http://e", &req("busy", Class::Normal)), Some(true));
        assert_eq!(r.grant("http://e", &req("busy2", Class::Normal)), Some(true));
        assert_eq!(r.grant("http://e", &lo("l1")), Some(false));
        assert_eq!(r.grant("http://e", &lo("l2")), Some(false));
        // The queue holds the two yielding waits; the third is the overflow.
        assert_eq!(r.grant("http://e", &lo("l3")), None, "overflow gives up");
        let rt = r.get("http://e").unwrap();
        {
            let st = rt.state.lock_or_recover();
            assert_eq!(st.engine.queue.len(), 2, "l3 left the queue again");
            assert!(!st.engine.sessions.contains_key("l3"), "l3 leaves no trace");
        }
        assert!(r.queue_full("http://e", "l3"), "the answer reads queue_full");
        // The bound only bounds what the pass cannot dispatch: free both
        // slots and the next low queues as a WAITER (the pass runs first and
        // moves `l1`/`l2` onto the engine) — under the old pre-pass check it
        // would have been answered 429 on arrival.
        {
            let mut st = rt.state.lock_or_recover();
            for sl in st.engine.slots.iter_mut() {
                sl.session = None;
                sl.state = LeaseState::Free;
            }
        }
        assert_eq!(r.grant("http://e", &lo("l4")), Some(false), "queued, not overflowed");
        let st = rt.state.lock_or_recover();
        assert_eq!(st.engine.queue.len(), 1, "the pass dispatched l1 and l2 first");
        assert_eq!(st.engine.queue[0].session, "l4");
        assert!(st.queue_full.is_none(), "a fresh queueing clears the marker");
    }

    #[test]
    fn reload_updates_live_engines() {
        // Task 7.1 (D7): a config reload pushes the new tunables into every
        // live engine — the engine's own copy, the place-book grace, and the
        // runtime copy the telemetry poll sizes from — while lease state
        // survives.
        let r = reg();
        assert_eq!(
            r.sync_backend("http://e", Some(SchedulerMode::Lease), Some(2)),
            SchedulerKind::Lease
        );
        let rt = r.get("http://e").unwrap();
        let before = r.settings();
        let mut next = before.clone();
        next.park_grace_s.normal = before.park_grace_s.normal + 30;
        next.retry_place_grace_s = before.retry_place_grace_s + 5;
        r.set_settings(next.clone());
        let st = rt.state.lock_or_recover();
        assert_eq!(
            st.engine.settings.park_grace_s.normal,
            next.park_grace_s.normal,
            "the live engine reads the new park grace"
        );
        drop(st);
        assert_eq!(
            rt.settings.lock_or_recover().retry_place_grace_s,
            next.retry_place_grace_s,
            "the runtime copy moved too"
        );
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
        assert_eq!(r.grant("http://fair", &GrantReq { session: "s1", class: Class::Normal, run_start: true, warm: false, uncached_tokens: 0, max_queue_s: None, run_id: "", fairness_group: "", tenant: "",
 no_kv_guard: false, max_tokens: 0 }), None);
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
        assert_eq!(r.grant("http://e", &GrantReq { session: "a", class: Class::Normal, run_start: true, warm: false, uncached_tokens: 0, max_queue_s: None, run_id: "", fairness_group: "", tenant: "",
 no_kv_guard: false, max_tokens: 0 }), Some(true));
        // a's turn is ACTIVE; b queues with a stall, no slot.
        assert_eq!(r.grant("http://e", &GrantReq { session: "b", class: Class::Normal, run_start: true, warm: false, uncached_tokens: 0, max_queue_s: None, run_id: "", fairness_group: "", tenant: "",
 no_kv_guard: false, max_tokens: 0 }), Some(false));
        let stalls = r.stalls("http://e");
        assert!(stalls.iter().any(|(s, _, _)| s == "b"), "b carries its stall");
        // a finishes its turn with tool calls: the slot HELDS; b still waits
        // (a tool wait keeps the lease), a's follow-up is granted directly.
        r.note_turn_end("http://e", "a", true, 600_000, 30);
        assert_eq!(r.grant("http://e", &GrantReq { session: "b", class: Class::Normal, run_start: false, warm: false, uncached_tokens: 0, max_queue_s: None, run_id: "", fairness_group: "", tenant: "",
 no_kv_guard: false, max_tokens: 0 }), Some(false));
        assert_eq!(r.grant("http://e", &GrantReq { session: "a", class: Class::Normal, run_start: false, warm: true, uncached_tokens: 0, max_queue_s: None, run_id: "", fairness_group: "", tenant: "",
 no_kv_guard: false, max_tokens: 0 }), Some(true));
        // a ends its run clean: the lease parks; the parked holder takes it
        // back within grace, and b waits for the park grace to pass.
        r.note_turn_end("http://e", "a", false, 1200, 600);
        assert_eq!(r.grant("http://e", &GrantReq { session: "a", class: Class::Normal, run_start: true, warm: true, uncached_tokens: 0, max_queue_s: None, run_id: "", fairness_group: "", tenant: "",
 no_kv_guard: false, max_tokens: 0 }), Some(true), "parked holder");
        assert_eq!(r.grant("http://e", &GrantReq { session: "b", class: Class::Normal, run_start: false, warm: false, uncached_tokens: 0, max_queue_s: None, run_id: "", fairness_group: "", tenant: "",
 no_kv_guard: false, max_tokens: 0 }), Some(false), "park grace");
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
            tenant: "",

            no_kv_guard: false,
            max_tokens: 0, };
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
                tenant: "",

                no_kv_guard: true,
                max_tokens: 0,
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

    // ---- the production path, end to end through the registry ----

    const E: &str = "http://e";

    fn lease_reg(slots: u32) -> SchedulerRegistry {
        let r = reg();
        r.sync_backend(E, Some(SchedulerMode::Lease), Some(slots));
        r
    }
    fn ask(session: &str, class: Class, run_start: bool, tokens: u64) -> GrantReq<'_> {
        GrantReq {
            session,
            tenant: session,
            class,
            run_start,
            warm: false,
            uncached_tokens: tokens,
            max_queue_s: None,
            run_id: "",
            fairness_group: "",
            no_kv_guard: false,
            max_tokens: 0,
        }
    }
    fn with_state<T>(r: &SchedulerRegistry, f: impl FnOnce(&mut SchedulerState) -> T) -> T {
        f(&mut r.get(E).unwrap().state.lock_or_recover())
    }
    fn kv(r: &SchedulerRegistry, headroom: u64) {
        let rt = r.get(E).unwrap();
        let mut v = rt.view.lock_or_recover();
        v.fallback = false;
        v.capacity_tokens = 100_000;
        v.kv_headroom_tokens = Some(headroom);
    }
    fn stall_of(r: &SchedulerRegistry, session: &str) -> Option<String> {
        r.stalls(E)
            .into_iter()
            .find(|(s, _, _)| s == session)
            .map(|(_, code, _)| code.to_string())
    }

    /// A1: a finished `low` run parks with no grace; the timer must not fire on
    /// that old deadline without pause.
    #[test]
    fn an_expired_park_does_not_spin_the_timer() {
        let r = lease_reg(1);
        assert_eq!(r.grant(E, &ask("lo", Class::Low, true, 10)), Some(true));
        r.note_turn_end_pred(E, "lo", false, 100, None, &[]);
        with_state(&r, |st| assert_eq!(st.engine.slots[0].state, LeaseState::Parked));
        assert_eq!(r.get(E).unwrap().wake_after(), Duration::from_secs(2));
    }

    /// A2: whatever ends a turn frees the prefill gate, not only a text token.
    #[test]
    fn turn_end_and_disconnect_free_the_gate() {
        for disconnect in [false, true] {
            let r = lease_reg(3);
            assert_eq!(r.grant(E, &ask("a", Class::Normal, true, 50_000)), Some(true));
            let b = ask("b", Class::Normal, true, 50_000);
            assert_eq!(r.grant(E, &b), Some(false));
            assert_eq!(stall_of(&r, "b").as_deref(), Some("prefill_gate"));
            if disconnect {
                r.note_disconnect(E, "a");
            } else {
                r.note_turn_end_pred(E, "a", false, 50_000, None, &[]);
            }
            assert_eq!(r.grant(E, &b), Some(true), "disconnect: {disconnect}");
        }
    }

    /// `top` never waits behind somebody else's prefill.
    #[test]
    fn top_skips_a_busy_gate() {
        let r = lease_reg(2);
        assert_eq!(r.grant(E, &ask("a", Class::Normal, true, 50_000)), Some(true));
        assert_eq!(r.grant(E, &ask("t", Class::Top, true, 50_000)), Some(true));
    }

    /// B9: a gate-blocked request keeps its slot; a smaller, lower-ranked one
    /// cannot slip into it.
    #[test]
    fn a_gated_request_keeps_its_slot() {
        let r = lease_reg(2);
        assert_eq!(r.grant(E, &ask("a", Class::Normal, true, 50_000)), Some(true));
        assert_eq!(r.grant(E, &ask("b", Class::High, true, 50_000)), Some(false));
        assert_eq!(r.grant(E, &ask("small", Class::Normal, true, 10)), Some(false));
        r.note_prefill_done(E, "a");
        assert_eq!(r.grant(E, &ask("b", Class::High, true, 50_000)), Some(true));
    }

    /// A3 + A4: a steal queues nobody, and the lender gets its slot back when
    /// its own request arrives.
    #[test]
    fn a_steal_leaves_no_ghost_and_the_lender_returns() {
        let r = lease_reg(1);
        assert_eq!(r.grant(E, &ask("lender", Class::Normal, true, 10)), Some(true));
        r.note_turn_end_pred(E, "lender", true, 1_000, Some("3600"), &["build"]);
        with_state(&r, |st| st.engine.slots[0].expected_wait_s = Some(3_000.0));
        assert_eq!(r.grant(E, &ask("thief", Class::High, true, 10)), Some(true));
        with_state(&r, |st| {
            assert!(st.engine.queue.is_empty(), "no request stands behind the victim");
            assert_eq!(st.engine.slots[0].borrowed_from.as_deref(), Some("lender"));
        });
        // The tool answered while the borrower is still generating: it waits.
        let back = ask("lender", Class::Normal, false, 10);
        assert_eq!(r.grant(E, &back), Some(false));
        // The borrower's run ends; no park grace stands in the lender's way.
        r.note_turn_end_pred(E, "thief", false, 1_000, None, &[]);
        assert_eq!(r.grant(E, &back), Some(true));
    }

    /// A5 + B3 + B4: an evicted `low` run in a tool wait loses its slot at once,
    /// faces admission when it resumes, and is immune to steals afterwards.
    #[test]
    fn an_evicted_run_resumes_through_admission() {
        let r = lease_reg(2);
        assert_eq!(r.grant(E, &ask("lo", Class::Low, true, 10)), Some(true));
        r.note_turn_end_pred(E, "lo", true, 1_000, Some("600"), &["t"]);
        assert_eq!(r.grant(E, &ask("n1", Class::Normal, true, 10)), Some(true));
        assert_eq!(r.grant(E, &ask("n2", Class::Normal, true, 10)), Some(true));
        with_state(&r, |st| assert!(st.engine.sessions["lo"].resume_pending));
        // Both normal turns ACTIVE: a mid-run request of a run that kept its
        // lease would pass, this one is refused by the load rule.
        let back = ask("lo", Class::Low, false, 10);
        assert_eq!(r.grant(E, &back), Some(false));
        assert_eq!(stall_of(&r, "lo").as_deref(), Some("load_high"));
        r.note_disconnect(E, "n1");
        r.note_disconnect(E, "n2");
        assert_eq!(r.grant(E, &back), Some(true));
        with_state(&r, |st| {
            let s = &st.engine.sessions["lo"];
            assert!(!s.resume_pending);
            assert!(s.immune_until.is_some_and(|u| u > Instant::now()));
        });
    }

    /// A6: `X-No-Kv-Guard` waives the KV rule for its own request only, and a
    /// refused run is judged by the same numbers on every later pass.
    #[test]
    fn kv_admission_is_per_request_and_stable() {
        let r = lease_reg(4);
        kv(&r, 5_000);
        let refused = ask("a", Class::Low, true, 50_000);
        assert_eq!(r.grant(E, &refused), Some(false));
        assert_eq!(stall_of(&r, "a").as_deref(), Some("kv_headroom"));
        // The timer pass asks again without any request in hand.
        r.get(E).unwrap().run_pass(Instant::now());
        assert_eq!(stall_of(&r, "a").as_deref(), Some("kv_headroom"));
        let mut waived = ask("b", Class::Low, true, 100);
        waived.max_tokens = 50_000;
        waived.no_kv_guard = true;
        assert_eq!(r.grant(E, &waived), Some(true));
        assert_eq!(stall_of(&r, "a").as_deref(), Some("kv_headroom"), "still its own rule");
    }

    /// A7: past `top_run_bound_s` the dispatcher is told to answer the 429, and
    /// a retry starts with a fresh clock.
    #[test]
    fn a_top_run_start_past_its_bound_gives_up() {
        let r = lease_reg(1);
        assert_eq!(r.grant(E, &ask("keeper", Class::Top, true, 10)), Some(true));
        with_state(&r, |st| st.engine.settings.top_run_bound_s = 0);
        assert_eq!(r.grant(E, &ask("t", Class::Top, true, 10)), Some(false));
        assert!(r.give_up_ready(E, "t"));
        r.note_skip(E, "t", "", Duration::from_secs(1), "no_slot");
        with_state(&r, |st| {
            assert!(st.engine.sessions["t"].run.is_none(), "the run never happened");
            st.engine.settings.top_run_bound_s = 7200;
        });
        assert_eq!(r.grant(E, &ask("t", Class::Top, true, 10)), Some(false));
        assert!(!r.give_up_ready(E, "t"));
    }

    /// A `low` run start that is refused, or whose client leaves the queue, did
    /// not run: neither restarts the starvation clock, so a session that keeps
    /// retrying does get its boost.
    #[test]
    fn refused_low_attempts_still_earn_the_boost() {
        for disconnect in [false, true] {
            let r = lease_reg(1);
            with_state(&r, |st| st.engine.settings.low_boost_after_s = 3_600);
            assert_eq!(r.grant(E, &ask("n", Class::Normal, true, 10)), Some(true));
            let lo = ask("lo", Class::Low, true, 10);
            let refuse = || {
                assert_eq!(r.grant(E, &lo), Some(false));
                if disconnect {
                    r.note_disconnect(E, "lo");
                } else {
                    r.note_skip(E, "lo", "", Duration::from_secs(1), "load_high");
                }
            };
            refuse();
            let first = with_state(&r, |st| st.engine.sessions["lo"].last_run_start);
            assert!(first.is_some(), "the first attempt starts the clock");
            refuse();
            with_state(&r, |st| {
                let s = &st.engine.sessions["lo"];
                assert_eq!(s.last_run_start, first, "a retry does not restart it");
                assert!(s.last_turn_end.is_some(), "the session can still be pruned");
                st.engine.settings.low_boost_after_s = 0;
            });
            assert_eq!(r.grant(E, &lo), Some(false));
            with_state(&r, |st| assert!(st.engine.queue[0].boosted));
        }
    }

    /// B2: the tool wait ends when the answer arrives, not when the turn that
    /// answers it completes; one past the deadline is no sample.
    #[test]
    fn a_tool_wait_is_sampled_at_arrival() {
        let r = lease_reg(1);
        assert_eq!(r.grant(E, &ask("s", Class::Normal, true, 10)), Some(true));
        r.note_turn_end_pred(E, "s", true, 1_000, Some("600"), &["t"]);
        with_state(&r, |st| assert!(st.wait_pending.contains_key("s")));
        assert_eq!(r.grant(E, &ask("s", Class::Normal, false, 10)), Some(true));
        with_state(&r, |st| assert!(!st.wait_pending.contains_key("s")));
    }

    /// A new prompt in the middle of a tool wait opens a new run with its own
    /// class; the old run's decision does not carry over.
    #[test]
    fn a_run_start_after_an_interrupted_wait_is_a_new_run() {
        let r = lease_reg(1);
        assert_eq!(r.grant(E, &ask("s", Class::Low, true, 10)), Some(true));
        r.note_turn_end_pred(E, "s", true, 1_000, Some("600"), &["t"]);
        assert_eq!(r.grant(E, &ask("s", Class::High, true, 10)), Some(true));
        with_state(&r, |st| {
            assert_eq!(st.engine.decision_level("s"), 300);
            assert_eq!(st.engine.sessions["s"].fairness_group, "level-300");
        });
    }

    /// B12: warm guesses that keep missing shrink what the model trusts.
    #[test]
    fn missed_warm_guesses_shrink_the_warm_window() {
        use crate::scheduler::telemetry::CapacitySource;
        let r = lease_reg(1);
        let rt = r.get(E).unwrap();
        *rt.warm_model.lock_or_recover() = Some(CacheModel::new(
            KvMode::SharedPool,
            EvictRule::HalogenKeepNewest,
            70_000,
            CapacitySource::PoolPositions,
            &r.settings(),
        ));
        let sessions = ["a", "b", "c", "d", "e", "f"];
        for s in sessions {
            r.note_completion(E, s, 10_000, Some(0), None, 10, None, 0);
        }
        let warm = || rt.warm_model.lock_or_recover().as_ref().unwrap().warm_len();
        assert_eq!(warm(), 6);
        for _ in 0..10 {
            for s in sessions {
                with_state(&r, |st| st.waste.note_guess(s, true));
                r.note_completion(E, s, 10_000, Some(0), None, 10, None, 0);
            }
        }
        assert!(warm() < 6, "still trusting {} conversations", warm());
    }
}
