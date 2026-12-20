//! What the proxy learns about an engine, and what it believes from that.
//!
//! Three parts, all pure state plus one HTTP refresh:
//!
//! * [`EngineTelemetry`] — the polling client: slot count (`GET /props`
//!   `total_slots`, else `GET /health` `slots`), per-slot progress
//!   (`GET /slots`), halogen KV counters (`GET /cache`) and the llama.cpp
//!   `llamacpp:kv_cache_usage` gauge as the fallback when `/cache` is
//!   unreachable. A `/cache` answer with `stale_s` keeps the last good counters
//!   and marks the KV picture uncertain.
//! * [`EngineRates`] — moving averages of the measured prefill and decode
//!   rates, seeded from the spec's table; `T_stall(P) = P / prefill_rate`.
//! * [`CacheModel`] — the LRU model of warm sessions against
//!   `kv_capacity_tokens`, its warm capacity `min(W_pool, W_entries)` and the
//!   `kv_mode` split (shared pool vs slot-bound warmth).
//!
//! Production wiring (the periodic task and the dispatcher's use of it) lands
//! in a later slice; the `refresh` calls here are the seam, tested against a
//! mock engine. Spec: `engine-telemetry`.

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::scheduler::config::SchedulerSettings;
use crate::scheduler::warm::EvictedCheck;

/// Halogen's prefill chunk (`HALOGEN_PREFILL_CHUNK`): long prompts are read in
/// pieces of this size, and a `cache_n` that keeps landing on a multiple of it
/// is the symptom of `HALOGEN_PROMPT_CACHE` not being 2.
pub const PREFILL_CHUNK_TOKENS: u64 = 32_768;

/// Default poll cadence when nothing is configured (`telemetry_poll_s`).
pub const DEFAULT_POLL_S: u64 = 2;

/// Seeded prefill rate, tokens/s (the spec's table).
pub const SEED_PREFILL_TOK_S: f64 = 1000.0;
/// Assumed entries per conversation until the engine says otherwise
/// (`HALOGEN_CACHE_BRANCHES`, 7).
pub const DEFAULT_ENTRIES_PER_CONV: f64 = 7.0;
/// How long of R̄ history the entry-limit suggestion looks back (one day).
pub const RESERVATION_HISTORY_S: u64 = 86_400;

/// Per-slot progress from halogen `GET /slots`. Fields are read defensively:
/// an engine that names them differently still yields a usable row per slot.
#[derive(Clone, Debug, PartialEq)]
pub struct SlotProgress {
    /// Slot index (from the payload, else its position in the array).
    pub index: usize,
    /// Whether the slot has a turn in flight.
    pub busy: bool,
    /// The engine's own state word, when it reports one.
    pub state: Option<String>,
    /// Context tokens resident in the slot.
    pub ctx_tokens: u64,
}

/// halogen `GET /cache` counters (the ones the scheduler uses).
///
/// `pool.dropped` and `pool.cold_resorts` are deliberately not modelled: the
/// spec rules them out.
#[derive(Clone, Debug, PartialEq)]
pub struct CacheCounters {
    /// `pool.positions` — the KV pool size in tokens.
    pub pool_positions: u64,
    /// `pool.used` — positions in use.
    pub pool_used: u64,
    /// `pool.held_regions` — cached regions held.
    pub held_regions: Option<u64>,
    /// `pool.waiting_for_room` — requests waiting for KV room.
    pub waiting_for_room: u64,
    /// `pool.waiting_s` — how long they have waited, seconds.
    pub waiting_s: f64,
    /// `evicted` — cumulative evictions (monotonic).
    pub evicted: u64,
    /// `entries` — live prompt-cache entries.
    pub entries: Option<u64>,
    /// `max_entries` — `HALOGEN_CACHE_ENTRIES`.
    pub max_entries: Option<u64>,
    /// `stale_s` — the counters are this many seconds behind (a long prefill is
    /// running); the scheduler keeps the last good values instead.
    pub stale_s: Option<f64>,
}

impl CacheCounters {
    /// Entries per conversation, measured as `entries / held_regions`; `None`
    /// until both are known, where the caller assumes
    /// [`DEFAULT_ENTRIES_PER_CONV`].
    pub fn entries_per_conversation(&self) -> Option<f64> {
        match (self.entries, self.held_regions) {
            (Some(e), Some(r)) if r > 0 => Some(e as f64 / r as f64),
            _ => None,
        }
    }
}

/// Parse a halogen `/cache` body. `None` when the pool is not described at all
/// (that engine runs in fallback mode).
pub fn parse_cache_counters(body: &Value) -> Option<CacheCounters> {
    let pool = body.get("pool")?;
    let positions = pool.get("positions").and_then(Value::as_u64)?;
    let num = |obj: &Value, key: &str| obj.get(key).and_then(Value::as_u64);
    let real = |obj: &Value, key: &str| {
        obj.get(key)
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite())
    };
    Some(CacheCounters {
        pool_positions: positions,
        pool_used: num(pool, "used").unwrap_or(0),
        held_regions: num(pool, "held_regions"),
        waiting_for_room: num(pool, "waiting_for_room").unwrap_or(0),
        waiting_s: real(pool, "waiting_s").unwrap_or(0.0),
        evicted: num(body, "evicted").unwrap_or(0),
        entries: num(body, "entries"),
        max_entries: num(body, "max_entries"),
        stale_s: real(body, "stale_s"),
    })
}

/// Per-engine moving average of one rate, fed by `(tokens, seconds)`
/// observations and seeded so the first estimate is already sane.
#[derive(Clone, Debug)]
pub struct RateMeter {
    seed: f64,
    value: f64,
    samples: u32,
    alpha: f64,
}

impl RateMeter {
    /// A meter starting from `seed`, smoothing new samples with weight `alpha`.
    pub fn new(seed: f64, alpha: f64) -> Self {
        RateMeter {
            seed,
            value: seed,
            samples: 0,
            alpha: alpha.clamp(0.01, 1.0),
        }
    }

    /// Fold one `(tokens, seconds)` observation in; a non-positive span is
    /// ignored rather than poisoning the average.
    pub fn observe_tokens(&mut self, tokens: f64, secs: f64) {
        if tokens <= 0.0 || secs <= 0.0 {
            return;
        }
        self.observe(tokens / secs);
    }

    /// Fold one rate sample (tokens/s) in.
    pub fn observe(&mut self, rate: f64) {
        if !rate.is_finite() || rate <= 0.0 {
            return;
        }
        self.value += self.alpha * (rate - self.value);
        self.samples += 1;
    }

    /// The current estimate.
    pub fn rate(&self) -> f64 {
        self.value
    }

    /// Whether anything has been measured yet.
    pub fn measured(&self) -> bool {
        self.samples > 0
    }

    /// The seed this meter started from.
    pub fn seed(&self) -> f64 {
        self.seed
    }
}

/// Engine total tokens/s with `n` active decode streams, from the spec's table
/// (1 stream ≈67, 2 ≈74, 4 ≈90 tok/s). Known points are interpolated; past the
/// table the last segment's slope carries on, and `n = 0` decodes nothing.
pub fn seed_decode_rate(streams: usize) -> f64 {
    const TABLE: [(f64, f64); 3] = [(1.0, 67.0), (2.0, 74.0), (4.0, 90.0)];
    if streams == 0 {
        return 0.0;
    }
    let n = streams as f64;
    if n >= TABLE[TABLE.len() - 1].0 {
        let (x0, y0) = TABLE[TABLE.len() - 2];
        let (x1, y1) = TABLE[TABLE.len() - 1];
        return y1 + (n - x1) * (y1 - y0) / (x1 - x0);
    }
    for w in TABLE.windows(2) {
        let (x0, y0) = w[0];
        let (x1, y1) = w[1];
        if n <= x1 {
            return y0 + (n - x0) * (y1 - y0) / (x1 - x0);
        }
    }
    TABLE[TABLE.len() - 1].1
}

/// The measured rates of one engine: what every stall and cost computation
/// should use instead of the seeded defaults.
#[derive(Clone, Debug)]
pub struct EngineRates {
    prefill: RateMeter,
    decode: HashMap<usize, RateMeter>,
    decode_alpha: f64,
}

impl Default for EngineRates {
    fn default() -> Self {
        EngineRates {
            prefill: RateMeter::new(SEED_PREFILL_TOK_S, 0.2),
            decode: HashMap::new(),
            decode_alpha: 0.2,
        }
    }
}

impl EngineRates {
    /// Rates seeded from the spec's table, nothing measured yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// Measured prefill rate, tokens/s (the seed until first observed).
    pub fn prefill_rate(&self) -> f64 {
        self.prefill.rate()
    }

    /// Whether `prefill_rate()` comes from measurements.
    pub fn prefill_measured(&self) -> bool {
        self.prefill.measured()
    }

    /// Engine total tokens/s at `n` active decode streams: the measured
    /// average once observed, else the table value.
    pub fn decode_rate(&self, streams: usize) -> f64 {
        self.decode
            .get(&streams)
            .map_or_else(|| seed_decode_rate(streams), |m| m.rate())
    }

    /// Whether `decode_rate(n)` comes from measurements.
    pub fn decode_measured(&self, streams: usize) -> bool {
        self.decode.get(&streams).is_some_and(|m| m.measured())
    }

    /// Record a prefill: `tokens` newly evaluated in `secs`.
    pub fn observe_prefill(&mut self, tokens: f64, secs: f64) {
        self.prefill.observe_tokens(tokens, secs);
    }

    /// Record a decode window: the engine produced `tokens` in `secs` with
    /// `streams` streams active.
    pub fn observe_decode(&mut self, streams: usize, tokens: f64, secs: f64) {
        if streams == 0 {
            return;
        }
        let alpha = self.decode_alpha;
        let meter = self
            .decode
            .entry(streams)
            .or_insert_with(|| RateMeter::new(seed_decode_rate(streams), alpha));
        meter.observe_tokens(tokens, secs);
    }

    /// `T_stall(P)`: how long a cold prefill of `tokens` blocks the engine,
    /// seconds, from the measured prefill rate.
    pub fn t_stall(&self, tokens: f64) -> f64 {
        let rate = self.prefill.rate().max(1.0);
        tokens / rate
    }
}

/// Where the cache model's `kv_capacity_tokens` came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CapacitySource {
    /// halogen `pool.positions` (read, never assumed).
    PoolPositions,
    /// The operator's configured value.
    Configured,
    /// One context per slot (uninstrumented engine).
    OneContextPerSlot,
}

/// Which limit binds the warm capacity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WarmLimit {
    /// The KV pool is the tighter limit.
    Pool,
    /// The prompt-cache entry count is the tighter limit.
    Entries,
}

/// One warm conversation in the model.
#[derive(Clone, Debug)]
pub struct WarmEntry {
    /// Session it belongs to.
    pub session: String,
    /// Context tokens of its newest prompt.
    pub ctx_tokens: u64,
    /// `max_tokens` it asks for; the reservation is context plus this.
    pub max_tokens: u64,
    /// When it was last served.
    pub last_used: Instant,
    /// The engine's cumulative `evicted` counter when it was last served.
    pub evicted_mark: u64,
    /// Slot it owns, on a `slot_bound` engine.
    pub owner_slot: Option<usize>,
}

impl WarmEntry {
    /// Its reservation: context plus `max_tokens`.
    pub fn reservation(&self) -> u64 {
        self.ctx_tokens.saturating_add(self.max_tokens)
    }
}

/// Which forgetting rule the cache model mimics.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EvictRule {
    /// `HALOGEN_CACHE_EVICT=2`: a conversation's newest entry stays until about
    /// its own length of other prompt tokens have been read.
    HalogenKeepNewest,
    /// Plain LRU (fallback engines): the oldest goes first, whatever its length.
    PlainLru,
}

/// How KV warmth is attached to a session.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum KvMode {
    /// One pool shared by all slots (halogen): warmth follows the LRU window.
    #[default]
    SharedPool,
    /// Warm only while the owning slot is unchanged and not re-leased.
    SlotBound,
}

/// The LRU model of one engine's warm sessions, its capacity and its limits.
#[derive(Clone, Debug)]
pub struct CacheModel {
    /// Shared pool or per-slot warmth.
    pub kv_mode: KvMode,
    /// Which forgetting rule the model mimics.
    pub evict_rule: EvictRule,
    /// `kv_capacity_tokens`: what the pool can hold warm.
    pub kv_capacity_tokens: u64,
    /// Where that number came from.
    pub capacity_source: CapacitySource,
    /// `max_entries` from the engine, when it reports one.
    pub max_entries: Option<u64>,
    /// Entries per conversation: measured, else 7 until measured.
    pub entries_per_conv: f64,
    /// Window the average reservation is taken over (`warm_window_s`).
    pub warm_window_s: u64,
    /// How many conversations the calibrated estimate trusts to be warm
    /// (`None` until measured). Never above `min(W_pool, W_entries)`.
    warm_limit: Option<usize>,
    /// The latest `evicted` counter and `pool.held_regions` from `/cache`.
    evicted: u64,
    held_regions: Option<u64>,
    /// Whether any `/cache` counters arrived yet: the first reading is the
    /// baseline, not growth.
    counted: bool,
    /// Warm conversations, most recently used first.
    warm: VecDeque<WarmEntry>,
    /// `(when, reservation)` of turns inside `warm_window_s`, oldest first.
    reservations: VecDeque<(Instant, u64)>,
    /// `(when, R̄)` samples, for the entry-limit suggestion.
    rbar_history: VecDeque<(Instant, f64)>,
    /// The smallest R̄ of the last day, when any sample exists.
    rbar_min_day: Option<f64>,
}

impl CacheModel {
    /// A model with a resolved capacity; see [`CacheModel::resolve_capacity`]
    /// for where the number normally comes from.
    pub fn new(
        kv_mode: KvMode,
        evict_rule: EvictRule,
        kv_capacity_tokens: u64,
        capacity_source: CapacitySource,
        settings: &SchedulerSettings,
    ) -> Self {
        CacheModel {
            kv_mode,
            evict_rule,
            kv_capacity_tokens,
            capacity_source,
            max_entries: None,
            entries_per_conv: DEFAULT_ENTRIES_PER_CONV,
            warm_window_s: settings.warm_window_s,
            warm_limit: None,
            evicted: 0,
            held_regions: None,
            counted: false,
            warm: VecDeque::new(),
            reservations: VecDeque::new(),
            rbar_history: VecDeque::new(),
            rbar_min_day: None,
        }
    }

    /// `kv_capacity_tokens`: halogen `pool.positions`, else the configured
    /// value, else one context per slot.
    pub fn resolve_capacity(
        pool_positions: Option<u64>,
        configured: Option<u64>,
        slot_count: usize,
        ctx_per_slot: u64,
    ) -> (u64, CapacitySource) {
        if let Some(p) = pool_positions.filter(|p| *p > 0) {
            return (p, CapacitySource::PoolPositions);
        }
        if let Some(c) = configured.filter(|c| *c > 0) {
            return (c, CapacitySource::Configured);
        }
        (
            ctx_per_slot.saturating_mul(slot_count.max(1) as u64),
            CapacitySource::OneContextPerSlot,
        )
    }

    /// Take the engine's mode and capacity from a later poll: `/cache` may only
    /// start answering after the model was built. What is known warm stays.
    pub fn reconfigure(
        &mut self,
        kv_mode: KvMode,
        evict_rule: EvictRule,
        kv_capacity_tokens: u64,
        capacity_source: CapacitySource,
    ) {
        self.kv_mode = kv_mode;
        self.evict_rule = evict_rule;
        self.kv_capacity_tokens = kv_capacity_tokens;
        self.capacity_source = capacity_source;
    }

    /// The calibrated capacity, in conversations.
    pub fn set_warm_limit(&mut self, limit: usize) {
        self.warm_limit = Some(limit.max(1));
        self.prune();
    }

    /// A conversation was served on this engine: it becomes the newest warm one.
    /// On a `slot_bound` engine taking a slot from someone else makes that one
    /// cold.
    pub fn note_turn(&mut self, session: &str, ctx_tokens: u64, max_tokens: u64, slot: Option<usize>, now: Instant) {
        if let Some(slot) = slot && self.kv_mode == KvMode::SlotBound {
                let stale: Vec<String> = self
                    .warm
                    .iter()
                    .filter(|w| w.owner_slot == Some(slot) && w.session != session)
                    .map(|w| w.session.clone())
                    .collect();
                for id in stale {
                    self.forget(&id);
                }
            }
        if let Some(pos) = self.warm.iter().position(|w| w.session == session) {
            if let Some(mut entry) = self.warm.remove(pos) {
                entry.ctx_tokens = ctx_tokens;
                entry.max_tokens = max_tokens;
                entry.last_used = now;
                entry.evicted_mark = self.evicted;
                entry.owner_slot = slot;
                self.warm.push_front(entry);
            }
        } else {
            self.warm.push_front(WarmEntry {
                session: session.to_string(),
                ctx_tokens,
                max_tokens,
                last_used: now,
                evicted_mark: self.evicted,
                owner_slot: slot,
            });
        }
        self.reservations.push_back((now, ctx_tokens.saturating_add(max_tokens)));
        while self
            .reservations
            .front()
            .is_some_and(|(t, _)| now.saturating_duration_since(*t) > Duration::from_secs(self.warm_window_s))
        {
            self.reservations.pop_front();
        }
        let rbar = self.avg_reservation();
        if rbar > 0.0 {
            self.rbar_history.push_back((now, rbar));
            while self
                .rbar_history
                .front()
                .is_some_and(|(t, _)| now.saturating_duration_since(*t) > Duration::from_secs(RESERVATION_HISTORY_S))
            {
                self.rbar_history.pop_front();
            }
            self.rbar_min_day = self
                .rbar_history
                .iter()
                .map(|(_, v)| *v)
                .fold(self.rbar_min_day, |min: Option<f64>, v| {
                    Some(min.map_or(v, |m| m.min(v)))
                });
        }
        self.prune();
    }

    /// Forget one conversation (its lease died, or the engine evicted it).
    pub fn forget(&mut self, session: &str) {
        if let Some(pos) = self.warm.iter().position(|w| w.session == session) {
            self.warm.remove(pos);
        }
    }

    /// Trim the warm list back to capacity, mimicking the engine's forgetting
    /// rule. Under `HalogenKeepNewest` the oldest conversation's newest entry
    /// survives until about its own length of other prompt tokens have been
    /// read, so the window can sit a little over capacity instead of clipping
    /// every conversation that does not fit.
    pub fn prune(&mut self) {
        // The entry limit and the calibration cap the COUNT, whatever the pool
        // still holds in tokens.
        if self.kv_mode == KvMode::SharedPool {
            let limit = self.warm_limit.unwrap_or(usize::MAX).min(self.w_entries());
            self.warm.truncate(limit.max(1));
        }
        loop {
            let total: u64 = self.warm.iter().map(WarmEntry::reservation).sum();
            if total <= self.kv_capacity_tokens || self.warm.is_empty() {
                break;
            }
            let Some(oldest) = self.warm.back() else { break };
            if self.evict_rule == EvictRule::HalogenKeepNewest {
                let read_after: u64 = self
                    .warm
                    .iter()
                    .take(self.warm.len() - 1)
                    .map(WarmEntry::reservation)
                    .sum();
                if read_after < oldest.ctx_tokens.max(1) {
                    // Its newest entry still fits inside what has been read
                    // since: the engine would keep it, so nothing more goes.
                    break;
                }
            }
            self.warm.pop_back();
        }
    }

    /// Is this session believed warm? On a shared pool it must be inside the
    /// LRU window, and — when the engine forgot anything since its last turn —
    /// among the `held_regions` most recently used conversations. On a
    /// `slot_bound` engine its owning slot must be the slot it is asking about;
    /// the shared-pool window does not apply.
    pub fn is_warm(&self, session: &str, slot: Option<usize>) -> bool {
        self.warm
            .iter()
            .enumerate()
            .find(|(_, w)| w.session == session)
            .is_some_and(|(rank, w)| match self.kv_mode {
                KvMode::SharedPool => EvictedCheck {
                    evicted_grew: self.evicted > w.evicted_mark,
                    rank: Some(rank),
                    warm_regions: self.held_regions.map_or(usize::MAX, |r| r as usize),
                    model_len: self.warm.len(),
                }
                .passes(),
                KvMode::SlotBound => match (w.owner_slot, slot) {
                    (Some(owned), Some(asked)) => owned == asked,
                    (Some(_), None) => false,
                    (None, _) => true,
                },
            })
    }

    /// The warm conversations, most recently used first.
    pub fn warm(&self) -> impl Iterator<Item = &WarmEntry> {
        self.warm.iter()
    }

    /// How many conversations the model counts as warm.
    pub fn warm_len(&self) -> usize {
        self.warm.len()
    }

    /// Position in the LRU list, `Some(0)` for the newest. `None` when cold.
    pub fn rank(&self, session: &str) -> Option<usize> {
        self.warm.iter().position(|w| w.session == session)
    }

    /// Total reservation of the conversations newer than `session`, plus `None`
    /// when the session is not warm. Lets an admission check ask whether the
    /// sessions served since a session's last turn, plus this one, fit the pool.
    pub fn tokens_since(&self, session: &str) -> Option<u64> {
        let rank = self.rank(session)?;
        Some(self.warm.iter().take(rank).map(WarmEntry::reservation).sum())
    }

    /// R̄ — the average reservation (context plus `max_tokens`) of the
    /// conversations held inside `warm_window_s`.
    pub fn avg_reservation(&self) -> f64 {
        if self.reservations.is_empty() {
            return 0.0;
        }
        let sum: u64 = self.reservations.iter().map(|(_, r)| *r).sum();
        sum as f64 / self.reservations.len() as f64
    }

    /// The smallest R̄ seen in the last day, for the entry-limit suggestion.
    pub fn smallest_reservation_last_day(&self) -> Option<f64> {
        self.rbar_min_day
    }

    /// `W_pool`: the KV pool over the average reservation in `warm_window_s`.
    pub fn w_pool(&self) -> usize {
        let rbar = self.avg_reservation();
        if rbar <= 0.0 {
            return 0;
        }
        (self.kv_capacity_tokens as f64 / rbar).floor() as usize
    }

    /// `W_entries`: the entry cap over the entries per conversation (measured,
    /// else 7 until measured). Unlimited when the engine reports no cap.
    pub fn w_entries(&self) -> usize {
        match self.max_entries {
            Some(m) if self.entries_per_conv > 0.0 => {
                (m as f64 / self.entries_per_conv).floor() as usize
            }
            _ => usize::MAX,
        }
    }

    /// Warm capacity: the tighter of `W_pool` and `W_entries`.
    pub fn warm_capacity(&self) -> usize {
        self.w_pool().min(self.w_entries())
    }

    /// Which limit binds, for the engine card.
    pub fn binding_limit(&self) -> WarmLimit {
        if self.w_entries() < self.w_pool() {
            WarmLimit::Entries
        } else {
            WarmLimit::Pool
        }
    }

    /// What `HALOGEN_CACHE_ENTRIES` should be to lift the entry limit: `e × W_pool`,
    /// sized with the smallest R̄ of the last day so the suggestion does not
    /// bounce. `None` when the entry limit does not bind.
    pub fn entry_limit_suggestion(&self) -> Option<u64> {
        if self.binding_limit() != WarmLimit::Entries {
            return None;
        }
        let rbar = self
            .smallest_reservation_last_day()
            .filter(|v| *v > 0.0)
            .unwrap_or_else(|| self.avg_reservation().max(1.0));
        let w_pool = (self.kv_capacity_tokens as f64 / rbar).floor() as u64;
        Some(((self.entries_per_conv * w_pool as f64).ceil() as u64).max(1))
    }

    /// Take the measured entry cap and the measured entries-per-conversation
    /// from fresh cache counters.
    pub fn note_cache_counters(&mut self, counters: &CacheCounters) {
        if let Some(m) = counters.max_entries {
            self.max_entries = Some(m);
        }
        if let Some(e) = counters.entries_per_conversation() {
            self.entries_per_conv = e;
        }
        // The first reading, and one after an engine restart, is a baseline.
        if !self.counted || counters.evicted < self.evicted {
            for w in self.warm.iter_mut() {
                w.evicted_mark = counters.evicted;
            }
        }
        self.counted = true;
        self.evicted = counters.evicted;
        self.held_regions = counters.held_regions;
    }
}

/// Everything the proxy knows about one engine right now.
#[derive(Clone, Debug)]
pub struct EngineTelemetry {
    /// Slot count from `/props total_slots`, else `/health slots`.
    pub slots: Option<u32>,
    /// Per-slot progress from `/slots`.
    pub slot_progress: Vec<SlotProgress>,
    /// The last good `/cache` counters (kept while the engine says `stale_s`).
    pub cache: Option<CacheCounters>,
    /// The KV picture is behind (a long prefill runs): the warm estimate is
    /// uncertain and admission treats headroom as tight.
    pub uncertain: bool,
    /// `llamacpp:kv_cache_usage` as percent free — only used while `/cache`
    /// cannot be reached.
    pub kv_free_pct: Option<u8>,
    /// Whether the last `/cache` request failed outright (fallback mode).
    pub cache_unreachable: bool,
    /// When the engine last answered any telemetry request.
    pub last_good_at: Option<Instant>,
    /// Measured rates.
    pub rates: EngineRates,
    /// Poll cadence from `telemetry_poll_s`.
    pub poll_s: u64,
    /// When the last poll ran.
    last_poll: Option<Instant>,
}

impl EngineTelemetry {
    /// Empty telemetry for an engine with `slots` slots, cadence from settings.
    pub fn new(settings: &SchedulerSettings) -> Self {
        EngineTelemetry {
            slots: None,
            slot_progress: Vec::new(),
            cache: None,
            uncertain: false,
            kv_free_pct: None,
            cache_unreachable: false,
            last_good_at: None,
            rates: EngineRates::new(),
            poll_s: match settings.telemetry_poll_s {
                0 => DEFAULT_POLL_S,
                n => n,
            },
            last_poll: None,
        }
    }

    /// The poll interval, from `telemetry_poll_s`.
    pub fn poll_interval(&self) -> Duration {
        Duration::from_secs(self.poll_s.max(1))
    }

    /// Whether a poll is due (the caller drives the cadence; the timer in the
    /// scheduler pass asks this before calling [`Self::refresh`]).
    pub fn poll_due(&self, now: Instant) -> bool {
        self.last_poll
            .is_none_or(|t| now.saturating_duration_since(t) >= self.poll_interval())
    }

    /// Whether halogen KV counters are in play (`Some` while `/cache` answers).
    pub fn halogen(&self) -> bool {
        self.cache.is_some() && !self.cache_unreachable
    }

    /// Headroom is tight: the counters are stale or the pool is waiting for
    /// room, so `low`/`background` admissions fail their KV rule.
    pub fn headroom_tight(&self) -> bool {
        if self.uncertain || self.cache_unreachable {
            return true;
        }
        self.cache
            .as_ref()
            .is_some_and(|c| c.waiting_for_room > 0 || c.pool_used >= c.pool_positions)
    }

    /// Poll one engine: slots, per-slot progress, the KV counters (or the
    /// metrics gauge fallback) and, on `stale_s`, the uncertain flag.
    ///
    /// Returns whether anything was fetched (`false` when the cadence said
    /// "not yet").
    pub async fn refresh(
        &mut self,
        client: &reqwest::Client,
        url: &str,
        token: Option<&str>,
        now: Instant,
    ) -> bool {
        if !self.poll_due(now) {
            return false;
        }
        self.last_poll = Some(now);
        let slots = fetch_slot_count(client, url, token).await;
        if slots.is_some() {
            self.slots = slots;
            self.last_good_at = Some(now);
        }
        if let Some(progress) = fetch_slot_progress(client, url, token).await {
            self.slot_progress = progress;
            self.last_good_at = Some(now);
        }
        match fetch_cache_counters(client, url, token).await {
            Some(counters) => {
                self.cache_unreachable = false;
                match counters.stale_s {
                    // Counters are behind: keep the last good ones and mark the
                    // warm estimate uncertain instead of trusting them.
                    Some(_) => self.uncertain = true,
                    None => {
                        self.uncertain = false;
                        self.cache = Some(counters);
                        self.last_good_at = Some(now);
                    }
                }
            }
            None => {
                self.cache_unreachable = true;
                self.uncertain = true;
                // Fallback KV signal: the llama.cpp usage gauge, when present.
                self.kv_free_pct = fetch_kv_free_pct(client, url, token).await;
            }
        }
        true
    }
}

/// `GET /props` `total_slots`, else `GET /health` `slots` — the same order the
/// existing slot probe uses (`src/control.rs`).
pub async fn fetch_slot_count(client: &reqwest::Client, url: &str, token: Option<&str>) -> Option<u32> {
    for (endpoint, field) in [("/props", "total_slots"), ("/health", "slots")] {
        if let Some(body) = get_json(client, url, endpoint, token).await
            && let Some(n) = body
                .get(field)
                .and_then(Value::as_u64)
                .filter(|n| (1..=1024).contains(n))
        {
            return Some(n as u32);
        }
    }
    None
}

/// `GET /slots` — one row per slot. Accepts either a top-level array or an
/// object wrapping one under `slots`, and reads the usual field spellings.
pub async fn fetch_slot_progress(
    client: &reqwest::Client,
    url: &str,
    token: Option<&str>,
) -> Option<Vec<SlotProgress>> {
    let body = get_json(client, url, "/slots", token).await?;
    let arr = match &body {
        Value::Array(a) => a.clone(),
        Value::Object(_) => body.get("slots").and_then(Value::as_array).cloned()?,
        _ => return None,
    };
    let mut out = Vec::with_capacity(arr.len());
    for (pos, item) in arr.iter().enumerate() {
        let index = item
            .get("slot")
            .or_else(|| item.get("index"))
            .or_else(|| item.get("id"))
            .and_then(Value::as_u64)
            .map(|n| n as usize)
            .unwrap_or(pos);
        let state = item
            .get("state")
            .or_else(|| item.get("status"))
            .and_then(Value::as_str)
            .map(|s| s.to_string());
        let busy = item
            .get("busy")
            .and_then(Value::as_bool)
            .unwrap_or_else(|| match state.as_deref() {
                Some(s) => !matches!(s.to_ascii_lowercase().as_str(), "idle" | "free" | "" ),
                None => false,
            });
        let ctx_tokens = item
            .get("ctx_tokens")
            .or_else(|| item.get("ctx"))
            .or_else(|| item.get("prompt_cache_tokens"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        out.push(SlotProgress {
            index,
            busy,
            state,
            ctx_tokens,
        });
    }
    Some(out)
}

/// `GET /cache` — halogen's KV counters. `None` when the engine does not answer
/// it or does not describe a pool.
pub async fn fetch_cache_counters(
    client: &reqwest::Client,
    url: &str,
    token: Option<&str>,
) -> Option<CacheCounters> {
    let body = get_json(client, url, "/cache", token).await?;
    parse_cache_counters(&body)
}

/// `GET /metrics` → percent KV free from the `llamacpp:kv_cache_usage` gauge.
pub async fn fetch_kv_free_pct(
    client: &reqwest::Client,
    url: &str,
    token: Option<&str>,
) -> Option<u8> {
    let res = send(get_client(client, &format!("{url}/metrics"), token)).await;
    match res {
        Ok(res) if res.status().is_success() => res.text().await.ok().as_deref().and_then(parse_kv_free_pct),
        _ => None,
    }
}

/// Percent of KV free from a llama.cpp Prometheus body. The probe in
/// `src/control.rs` keeps its own copy for the health round; this is the
/// scheduler's, so telemetry stays self-contained.
pub fn parse_kv_free_pct(body: &str) -> Option<u8> {
    for line in body.lines() {
        if line.starts_with('#') {
            continue;
        }
        let mut it = line.split_whitespace();
        let (Some(name), Some(value)) = (it.next(), it.next()) else {
            continue;
        };
        if name.split('{').next() == Some("llamacpp:kv_cache_usage") {
            let used: f64 = value.parse().ok()?;
            return (0.0..=1.0)
                .contains(&used)
                .then(|| ((1.0 - used) * 100.0).round() as u8);
        }
    }
    None
}

/// Build a GET request, adding the backend's bearer token when it has one.
fn get_client(client: &reqwest::Client, url: &str, token: Option<&str>) -> reqwest::RequestBuilder {
    let token = token.filter(|t| !t.is_empty());
    let mut req = client.get(url).timeout(Duration::from_secs(5));
    if let Some(t) = token {
        req = req.bearer_auth(t);
    }
    req
}

/// Send a prepared GET.
async fn send(req: reqwest::RequestBuilder) -> Result<reqwest::Response, reqwest::Error> {
    req.send().await
}

/// GET and parse JSON; `None` on any failure or non-success status.
async fn get_json(
    client: &reqwest::Client,
    url: &str,
    endpoint: &str,
    token: Option<&str>,
) -> Option<Value> {
    let res = send(get_client(client, &format!("{url}{endpoint}"), token)).await.ok()?;
    if !res.status().is_success() {
        return None;
    }
    res.json::<Value>().await.ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    use axum::{Json, Router, routing::get};
    use serde_json::json;
    use std::sync::Mutex;
    use std::sync::Arc;

    fn settings() -> SchedulerSettings {
        SchedulerSettings::default()
    }

    #[test]
    fn completion_observed_moves_prefill_rate() {
        // Task 2.1: a completion's timing pair feeds the meter directly —
        // 50k tokens over 25 s pulls the rate off the seed toward 2000/s,
        // and the meter now answers as measured.
        let mut rates = EngineRates::new();
        assert!(!rates.prefill_measured());
        assert_eq!(rates.prefill_rate(), SEED_PREFILL_TOK_S);
        rates.observe_prefill(50_000.0, 25.0);
        assert!(rates.prefill_measured());
        let r = rates.prefill_rate();
        assert!(r > SEED_PREFILL_TOK_S && r < 2000.0, "moved toward 2000: {r}");
        // Decode meters learn per stream count: one stream, 500 tok in 2.5 s.
        rates.observe_decode(1, 500.0, 2.5);
        assert!(rates.decode_measured(1), "the decode meter turned measured");
    }

    /// The body a halogen engine answers `/cache` with, including the two
    /// counters the scheduler must ignore (`dropped`, `cold_resorts`).
    fn halogen_cache() -> Value {
        json!({
            "pool": {
                "positions": 1_572_864u64,
                "used": 120_000u64,
                "held_regions": 4u64,
                "waiting_for_room": 0u64,
                "waiting_s": 0.0,
                "dropped": 99u64,
                "cold_resorts": 7u64
            },
            "evicted": 12u64,
            "entries": 28u64,
            "max_entries": 28u64
        })
    }

    /// One mock engine. Every endpoint answers from `answers`; a path that is
    /// not in the map answers 404, exactly like an engine without it. Requests
    /// are recorded so a test can count polls.
    async fn start_mock(answers: Vec<(&str, Value)>) -> (String, Arc<Mutex<Vec<String>>>) {
        let hits: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let map: Arc<Mutex<std::collections::HashMap<String, Value>>> = Arc::new(Mutex::new(
            answers
                .into_iter()
                .map(|(path, body)| (path.to_string(), body))
                .collect(),
        ));

        let mut app = Router::new();
        for path in ["/props", "/health", "/cache", "/slots", "/metrics"] {
            let hits = hits.clone();
            let map = map.clone();
            app = app.route(
                path,
                get(move || {
                    let hits = hits.clone();
                    let map = map.clone();
                    async move {
                        hits.lock().unwrap().push(path.to_string());
                        match map.lock().unwrap().get(path) {
                            Some(body) if path == "/metrics" => (
                                StatusCode::OK,
                                body.as_str().unwrap_or_default().to_string(),
                            )
                                .into_response(),
                            Some(body) => (StatusCode::OK, Json(body.clone())).into_response(),
                            None => StatusCode::NOT_FOUND.into_response(),
                        }
                    }
                }),
            );
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{addr}"), hits)
    }

    #[tokio::test]
    async fn poll() {
        let now = Instant::now();
        let client = reqwest::Client::new();

        // A halogen engine: slots from /props (not /health), /slots rows,
        // /cache counters.
        let (url, hits) = start_mock(vec![
            ("/props", json!({"total_slots": 4})),
            ("/health", json!({"slots": 8})),
            ("/cache", halogen_cache()),
            (
                "/slots",
                json!([
                    {"slot": 0, "busy": true, "state": "generating", "ctx_tokens": 900},
                    {"slot": 1, "busy": false, "state": "idle", "ctx_tokens": 300},
                    {"slot": 2},
                    {"slot": 3, "state": "waiting"}
                ]),
            ),
        ])
        .await;
        let mut tele = EngineTelemetry::new(&settings());
        assert!(tele.poll_due(now));
        assert!(tele.refresh(&client, &url, None, now).await);
        assert_eq!(tele.slots, Some(4), "/props wins over /health");
        assert_eq!(tele.slot_progress.len(), 4);
        assert_eq!(tele.slot_progress[0].ctx_tokens, 900);
        assert!(tele.slot_progress[0].busy);
        assert!(!tele.slot_progress[1].busy);
        assert_eq!(tele.slot_progress[3].state.as_deref(), Some("waiting"));
        assert!(tele.slot_progress[2].state.is_none());
        let counters = tele.cache.clone().expect("halogen counters");
        assert_eq!(counters.pool_positions, 1_572_864);
        assert_eq!(counters.pool_used, 120_000);
        assert_eq!(counters.held_regions, Some(4));
        assert_eq!(counters.evicted, 12);
        assert_eq!(counters.max_entries, Some(28));
        assert_eq!(counters.entries_per_conversation(), Some(7.0));
        assert_eq!(counters.waiting_for_room, 0);
        assert!(!tele.uncertain);
        assert!(!tele.headroom_tight());
        assert!(tele.halogen());
        // pool.dropped and pool.cold_resorts are never stored: the struct has no
        // field for them even though the engine sent both.
        let dumped = format!("{:?}", tele.cache);
        assert!(!dumped.contains("dropped") && !dumped.contains("cold_resorts"));

        // The poll cadence is telemetry_poll_s (2 s): a round early is refused,
        // the next one runs.
        assert!(!tele.poll_due(now + Duration::from_secs(1)));
        assert!(
            !tele
                .refresh(&client, &url, None, now + Duration::from_secs(1))
                .await
        );
        assert!(tele.poll_due(now + Duration::from_secs(2)));
        assert!(
            tele.refresh(&client, &url, None, now + Duration::from_secs(2))
                .await
        );
        assert_eq!(
            hits.lock()
                .unwrap()
                .iter()
                .filter(|p| p.as_str() == "/props")
                .count(),
            2,
            "exactly one round per poll"
        );

        // stale_s: keep the last good counters, mark the warm estimate
        // uncertain, and tell admission that headroom is tight.
        let mut stale = halogen_cache();
        stale["stale_s"] = json!(41.0);
        stale["pool"]["positions"] = json!(1_000u64);
        stale["evicted"] = json!(999u64);
        let (url, _) = start_mock(vec![("/props", json!({"total_slots": 4})), ("/cache", stale)]).await;
        tele.refresh(&client, &url, None, now + Duration::from_secs(60))
            .await;
        assert_eq!(tele.cache.as_ref().unwrap().pool_positions, 1_572_864);
        assert_eq!(tele.cache.as_ref().unwrap().evicted, 12, "last good kept");
        assert!(tele.uncertain, "the warm estimate is uncertain while stale");
        assert!(tele.headroom_tight(), "admission must fail the KV rule");

        // A fresh answer clears the flag again.
        let (url, _) = start_mock(vec![
            ("/props", json!({"total_slots": 4})),
            ("/cache", halogen_cache()),
        ])
        .await;
        tele.refresh(&client, &url, None, now + Duration::from_secs(180))
            .await;
        assert!(!tele.uncertain);
        assert!(!tele.headroom_tight());

        // A pool waiting for room also reads as tight headroom.
        let mut tight = halogen_cache();
        tight["pool"]["waiting_for_room"] = json!(2u64);
        let (url, _) = start_mock(vec![
            ("/props", json!({"total_slots": 4})),
            ("/cache", tight),
        ])
        .await;
        let mut tele = EngineTelemetry::new(&settings());
        tele.refresh(&client, &url, None, now + Duration::from_secs(240))
            .await;
        assert!(tele.headroom_tight());

        // No /cache at all: fallback signals. Slots fall back to /health, the
        // llama.cpp gauge gives kv_free_pct, halogen() is false and headroom
        // reads tight, so admissions fail their KV rule.
        let (url, _) = start_mock(vec![
            ("/health", json!({"slots": 2})),
            (
                "/metrics",
                json!("# HELP llamacpp:kv_cache_usage Used\nllamacpp:kv_cache_usage 0.25\n"),
            ),
        ])
        .await;
        let mut tele = EngineTelemetry::new(&settings());
        tele.refresh(&client, &url, None, now + Duration::from_secs(300))
            .await;
        assert_eq!(tele.slots, Some(2), "/health slots fallback");
        assert!(tele.cache.is_none());
        assert!(tele.cache_unreachable);
        assert!(!tele.halogen());
        assert_eq!(tele.kv_free_pct, Some(75));
        assert!(tele.headroom_tight());

        // An engine that says nothing about slots keeps slots = None.
        let (url, _) = start_mock(vec![("/nothing", json!(1))]).await;
        let mut tele = EngineTelemetry::new(&settings());
        tele.refresh(&client, &url, None, now + Duration::from_secs(360))
            .await;
        assert_eq!(tele.slots, None);
        assert_eq!(tele.kv_free_pct, None);
    }

    #[test]
    fn rates() {
        let mut rates = EngineRates::new();
        // Seeded from the spec's table.
        assert_eq!(rates.prefill_rate(), SEED_PREFILL_TOK_S);
        assert!((rates.decode_rate(1) - 67.0).abs() < 0.01);
        assert!((rates.decode_rate(2) - 74.0).abs() < 0.01);
        assert!((rates.decode_rate(4) - 90.0).abs() < 0.01);
        assert!(!rates.decode_measured(4));
        // T_stall from the seeded prefill rate: 5k tokens at 1000 tok/s = 5 s.
        assert!((rates.t_stall(5000.0) - 5.0).abs() < 0.01);

        // The scenario: an engine that consistently decodes 4 streams at
        // 76 tok/s total reads 76, not the seeded 90.
        for _ in 0..40 {
            rates.observe_decode(4, 760.0, 10.0);
        }
        assert!((rates.decode_rate(4) - 76.0).abs() < 1.0);
        assert!(rates.decode_measured(4));
        // A stream count nobody measured still reads its seed (3 interpolates).
        assert!((rates.decode_rate(3) - 82.0).abs() < 0.01);

        // A measured prefill rate drives T_stall: 500 tokens in 2 s pulls the
        // average down, so the same prompt stalls longer.
        let mut rates = EngineRates::new();
        rates.observe_prefill(500.0, 2.0);
        assert!(rates.prefill_rate() < 1000.0);
        assert!(rates.t_stall(10_000.0) > 10.0);

        // Junk observations are ignored rather than averaged in.
        let mut rates = EngineRates::new();
        rates.observe_prefill(1000.0, 0.0);
        rates.observe_prefill(0.0, 1.0);
        rates.observe_decode(0, 100.0, 1.0);
        assert_eq!(rates.prefill_rate(), SEED_PREFILL_TOK_S);
        assert!(!rates.decode_measured(0));
    }

    /// A cache model with a `cap`-token pool and the 7-entries-per-conversation
    /// assumption.
    fn model(cap: u64, max_entries: Option<u64>) -> CacheModel {
        let s = settings();
        let mut m = CacheModel::new(
            KvMode::SharedPool,
            EvictRule::HalogenKeepNewest,
            cap,
            CapacitySource::PoolPositions,
            &s,
        );
        m.max_entries = max_entries;
        m
    }

    #[test]
    fn capacity() {
        let now = Instant::now();
        // Reservation = context + max_tokens, averaged over the warm window:
        // four conversations of (20k ctx + 4k max).
        let mut m = model(96_000, Some(28));
        for i in 0..4 {
            m.note_turn(&format!("c{i}"), 20_000, 4_000, None, now + Duration::from_secs(i));
        }
        assert!((m.avg_reservation() - 24_000.0).abs() < 1.0);
        assert_eq!(m.w_pool(), 4);
        // W_entries = max_entries / e = 28 / 7 = 4: both limits read 4.
        assert_eq!(m.w_entries(), 4);
        assert_eq!(m.warm_capacity(), 4);
        assert_eq!(m.binding_limit(), WarmLimit::Pool);
        assert_eq!(m.entry_limit_suggestion(), None);

        // The tighter limit binds: an entry cap of 14 warms only 2 conversations,
        // the warm list is trimmed to it, and the card reports the entry limit
        // with its suggestion (e × W_pool, sized on the smallest R̄ of the day).
        let mut m = model(96_000, Some(14));
        for i in 0..4 {
            m.note_turn(&format!("c{i}"), 20_000, 4_000, None, now + Duration::from_secs(i));
        }
        assert_eq!(m.w_pool(), 4);
        assert_eq!(m.w_entries(), 2);
        assert_eq!(m.warm_capacity(), 2);
        assert_eq!(m.binding_limit(), WarmLimit::Entries);
        assert_eq!(m.warm_len(), 2, "the entry limit caps the warm window");
        assert!(!m.is_warm("c0", None));
        assert_eq!(m.rank("c3"), Some(0), "the newest stays");
        assert_eq!(m.entry_limit_suggestion(), Some(28), "e × W_pool = 7 × 4");

        // Measured entries per conversation replace the assumed 7: 6 per
        // conversation and a 28-entry cap warm 4 conversations.
        let counters = CacheCounters {
            pool_positions: 1_572_864,
            pool_used: 0,
            held_regions: Some(4),
            waiting_for_room: 0,
            waiting_s: 0.0,
            evicted: 0,
            entries: Some(24),
            max_entries: Some(28),
            stale_s: None,
        };
        let mut m = model(96_000, Some(28));
        m.note_cache_counters(&counters);
        assert_eq!(m.entries_per_conv, 6.0);
        assert_eq!(m.w_entries(), 4);
        // With no entry cap reported, W_entries never binds.
        let m = model(96_000, None);
        assert_eq!(m.binding_limit(), WarmLimit::Pool);

        // Capacity source: pool.positions beats config, config beats one
        // context per slot.
        assert_eq!(
            CacheModel::resolve_capacity(Some(1_572_864), Some(1000), 4, 262_144),
            (1_572_864, CapacitySource::PoolPositions)
        );
        assert_eq!(
            CacheModel::resolve_capacity(None, Some(1000), 4, 262_144),
            (1000, CapacitySource::Configured)
        );
        assert_eq!(
            CacheModel::resolve_capacity(None, None, 4, 262_144),
            (1_048_576, CapacitySource::OneContextPerSlot)
        );
        assert_eq!(
            CacheModel::resolve_capacity(Some(0), Some(0), 1, 262_144),
            (262_144, CapacitySource::OneContextPerSlot)
        );

        // Forgetting order, HALOGEN_CACHE_EVICT=2: a conversation's newest entry
        // stays until about its own length of other prompt tokens have been
        // read — where plain LRU forgets it at once.
        let s = settings();
        let mut halogen = CacheModel::new(
            KvMode::SharedPool,
            EvictRule::HalogenKeepNewest,
            28_000,
            CapacitySource::PoolPositions,
            &s,
        );
        let mut plain = CacheModel::new(
            KvMode::SharedPool,
            EvictRule::PlainLru,
            28_000,
            CapacitySource::PoolPositions,
            &s,
        );
        for m in [&mut halogen, &mut plain] {
            m.note_turn("old", 20_000, 0, None, now);
            m.note_turn("mid", 5_000, 0, None, now + Duration::from_secs(1));
            m.note_turn("new", 5_000, 0, None, now + Duration::from_secs(2));
        }
        assert_eq!(halogen.rank("old"), Some(2), "newest entry still held");
        assert_eq!(plain.rank("old"), None, "plain LRU forgets it first");
        // Once about its own length of other tokens has been read, it goes.
        halogen.note_turn("newer", 20_000, 0, None, now + Duration::from_secs(3));
        assert_eq!(halogen.rank("old"), None);

        // Warm-window bookkeeping: rank, tokens_since, forgetting.
        let mut m = model(60_000, None);
        m.note_turn("a", 10_000, 1_000, None, now);
        m.note_turn("b", 10_000, 1_000, None, now + Duration::from_secs(1));
        m.note_turn("c", 10_000, 1_000, None, now + Duration::from_secs(2));
        assert_eq!(m.rank("a"), Some(2));
        assert_eq!(m.tokens_since("a"), Some(22_000));
        assert_eq!(m.tokens_since("cold"), None);
        assert!(m.is_warm("a", None));
        m.forget("b");
        assert!(!m.is_warm("b", None));
        // The R̄ history keeps a smallest-of-the-day for the suggestion.
        assert!(m.smallest_reservation_last_day().is_some());

        // kv_mode: slot-bound warmth lives and dies with its own slot, while the
        // shared-pool window still covers everyone else's.
        let mut m = CacheModel::new(
            KvMode::SlotBound,
            EvictRule::PlainLru,
            60_000,
            CapacitySource::OneContextPerSlot,
            &s,
        );
        m.note_turn("a", 10_000, 1_000, Some(0), now);
        m.note_turn("b", 10_000, 1_000, Some(1), now + Duration::from_secs(1));
        assert!(m.is_warm("a", Some(0)));
        assert!(!m.is_warm("a", Some(1)), "warmth belongs to its own slot");
        // Slot 0 is re-leased to someone else: a is cold whatever it asks for.
        m.note_turn("c", 10_000, 1_000, Some(0), now + Duration::from_secs(2));
        assert!(!m.is_warm("a", Some(0)), "a re-leased slot kills its owner");
        assert!(m.is_warm("c", Some(0)));
        assert!(m.is_warm("b", Some(1)), "other slots keep their warmth");
    }
}
