//! Waste accounting (spec `waste-metrics`, design D10): what share of engine
//! time the scheduler lost — to avoidable re-prefills (E) and to reservations
//! nobody used (R) — measured from timings and lease events only, kept in a
//! ring of 60 one-minute buckets per component plus EWMA pairs for windows
//! longer than the ring.
//!
//! Two separable accounts, never mixed:
//!
//! * **Re-prefill waste E** — a session's previous prompt was partly resident;
//!   the re-read of the seen prefix (`previous prompt − measured cache hit`)
//!   times the share of measured prefill seconds is waste. A request counts
//!   only when the previous turn ended within `waste_horizon_s`; the first
//!   prefill and genuinely new tokens never count. When the engine reports no
//!   cache-hit counter the hit is estimated as `prompt − prefill_secs ×
//!   prefill_rate`; the seen prefix is the previous prompt length, a safe
//!   lower bound of what the engine saw, so reasoning-token truncation can
//!   only under-count, never charge what the engine never held.
//! * **Reservation waste R** — seconds a slot stayed `HELD` or protected
//!   `PARKED` while another request waited for a slot, charged at 1/S of the
//!   engine. Seconds the holder DID use report as `reservation_cost`, kept
//!   separate from waste (spec "Unused park is waste": 40 s unused park on a
//!   4-slot engine = 10 engine-seconds).
//!
//! `throttle_cost` (slot-seconds left idle by top's turn-boundary throttling)
//! is policy, not waste, and lives in its own bucket. `waste_of_busy` divides
//! the same numerator by the seconds at least one request was in flight.
//!
//! The registry folds [`Waste`] on every scheduler event; [`Waste::observe_turn`]
//! is fed from the completion path with the usage the engine measured. Fair
//! mode never builds a `Waste` — fair backends answer waste as not-collected.

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use crate::scheduler::config::SchedulerSettings;
use crate::scheduler::engine::{Class, Engine, LeaseState, SessionId};
use crate::scheduler::warm::WarmCalibration;

/// Ring size: 60 one-minute buckets (spec "Windowed waste export").
pub const RING_MINUTES: usize = 60;
/// Queue-wait samples kept per class for the p50/p95 read.
const WAIT_SAMPLES: usize = 512;
/// A steal watch older than this is dropped without a verdict.
const STEAL_WATCH_TTL: Duration = Duration::from_secs(2 * 3600);

/// What displaced a session whose re-prefill is being counted (spec "Waste
/// companions": cause split). `Lru` is engine LRU pressure with no scheduler
/// action — capacity pressure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cause {
    /// A lease was stolen from this session (`lease::steal_lease`).
    Steal,
    /// Top preempted this session at a turn boundary.
    Preempt,
    /// A `low`/`background` eviction mark released this session.
    Evict,
    /// No scheduler action: the engine's own cache pressure dropped the prefix.
    Lru,
}

impl Cause {
    /// Label for the export and the payload.
    pub fn label(self) -> &'static str {
        match self {
            Cause::Steal => "steal",
            Cause::Preempt => "preempt",
            Cause::Evict => "evict",
            Cause::Lru => "lru",
        }
    }

    fn comp(self) -> Comp {
        match self {
            Cause::Steal => Comp::CauseSteal,
            Cause::Preempt => Comp::CausePreempt,
            Cause::Evict => Comp::CauseEvict,
            Cause::Lru => Comp::CauseLru,
        }
    }
}

/// One ring-bucketed component. Class-scoped components key by class; engine
/// components key by [`ENGINE`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Comp {
    /// Re-prefill waste tokens.
    ReprefillTokens,
    /// Re-prefill waste seconds (whole-engine seconds).
    ReprefillSecs,
    /// Reservation waste, engine-seconds (already divided by S).
    ReservationSecs,
    /// Reservation cost: reserved seconds the holder used (never waste).
    CostSecs,
    /// Seconds with at least one request in flight (`B_act > 0`).
    BusySecs,
    /// Slot-seconds left idle by top throttling — policy, not waste.
    ThrottleSecs,
    /// Slot-seconds by slot state, for slot utilisation.
    ActiveSecs,
    HeldSecs,
    ParkedSecs,
    FreeSecs,
    /// Re-prefill waste seconds per cause.
    CauseSteal,
    CausePreempt,
    CauseEvict,
    CauseLru,
}

/// Engine-level key for class-scoped maps.
pub const ENGINE: u8 = u8::MAX;

/// Exact minute ring: value per minute slot plus the minute it holds, so a
/// stale slot reads as zero.
#[derive(Clone)]
struct Ring {
    chunks: [f64; RING_MINUTES],
    stamps: [u64; RING_MINUTES],
}

impl Ring {
    fn new() -> Self {
        Ring {
            chunks: [0.0; RING_MINUTES],
            stamps: [0; RING_MINUTES],
        }
    }

    fn add(&mut self, minute: u64, v: f64) {
        let i = (minute % RING_MINUTES as u64) as usize;
        if self.stamps[i] != minute {
            self.stamps[i] = minute;
            self.chunks[i] = 0.0;
        }
        self.chunks[i] += v;
    }

    /// Exact sum over the last `window` minute buckets (the current, partially
    /// filled minute included).
    fn sum(&self, minute: u64, window: u64) -> f64 {
        let window = window.min(RING_MINUTES as u64);
        let mut s = 0.0;
        for k in 0..window {
            // Before the first minute there is nothing to sum — clamping
            // would re-count minute 0 once per missing minute.
            let m = match minute.checked_sub(k) {
                Some(m) => m,
                None => break,
            };
            let i = (m % RING_MINUTES as u64) as usize;
            if self.stamps[i] == m {
                s += self.chunks[i];
            }
        }
        s
    }
}

/// Decayed numerator/time pair for windows longer than the ring: `rate` is
/// the exponentially decayed value per second, with idle time kept in the
/// denominator so an idle stretch lowers the share.
#[derive(Clone)]
struct EwmaPair {
    tau_s: f64,
    num: f64,
    den: f64,
    last: Instant,
}

impl EwmaPair {
    fn new(tau_s: f64, now: Instant) -> Self {
        EwmaPair {
            tau_s: tau_s.max(1.0),
            num: 0.0,
            den: 0.0,
            last: now,
        }
    }

    fn fold(&mut self, now: Instant) {
        let dt = now.saturating_duration_since(self.last).as_secs_f64();
        if dt > 0.0 {
            let f = (-dt / self.tau_s).exp();
            self.num *= f;
            self.den = self.den * f + dt;
            self.last = now;
        }
    }

    fn add(&mut self, now: Instant, v: f64) {
        self.fold(now);
        self.num += v;
    }

    fn rate(&mut self, now: Instant) -> f64 {
        self.fold(now);
        if self.den > 0.0 {
            self.num / self.den
        } else {
            0.0
        }
    }
}

/// The running reservation of one slot: who reserved it and the contended
/// seconds held so far, pending a used/unused verdict.
#[derive(Clone, Debug)]
struct ResMeter {
    session: SessionId,
    pending_s: f64,
}

/// What one completion's re-prefill accounted (returned for tests and logs).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ReprefillNote {
    /// Tokens of the seen prefix that were re-read.
    pub waste_tokens: u64,
    /// Their share of the measured prefill seconds (0 when unmeasured).
    pub waste_secs: f64,
    /// The cause the waste was attributed to.
    pub cause: Cause,
}

/// One measured completion, as the dispatcher's completion path knows it.
#[derive(Clone, Copy, Debug)]
pub struct TurnFacts<'a> {
    /// Event clock.
    pub now: Instant,
    /// Scheduler session id.
    pub session: &'a str,
    /// The class this turn ran at.
    pub class: Class,
    /// Prompt tokens the engine reported.
    pub prompt: u64,
    /// Measured cached hit (prompt tokens skipped), `None` unreported.
    pub cached_hit: Option<u64>,
    /// Measured prefill seconds, `None` unreported.
    pub prompt_secs: Option<f64>,
    /// The engine's measured prefill rate (fallback hit estimate).
    pub prefill_rate: f64,
    /// Decode tokens/s of this turn, when it can be computed.
    pub decode_rate: Option<f64>,
}

/// One exported number: a family, its label pairs and its value. `metrics.rs`
/// prepends the engine label and renders.
#[derive(Clone, Debug)]
pub struct Metric {
    /// Prometheus family name.
    pub family: &'static str,
    /// Label name/value pairs (the engine label is added by the registry).
    pub labels: Vec<(&'static str, String)>,
    /// The value.
    pub value: f64,
}

/// Everything the waste account keeps for one engine.
pub struct Waste {
    settings: SchedulerSettings,
    /// Configured windows beyond the ring (minutes), from `waste_windows`.
    long_windows: Vec<u64>,
    /// Clock base for minute buckets (the engine's first event).
    base: Instant,
    /// Last fold instant.
    last: Option<Instant>,
    rings: HashMap<(u8, Comp), Ring>,
    /// Decayed pairs for the beyond-ring windows, keyed (key, window index).
    pairs: HashMap<((u8, Comp), usize), EwmaPair>,
    /// Seen prefix per session: previous prompt length and its end instant.
    seen: HashMap<SessionId, (u64, Instant)>,
    /// Warm guess recorded at grant, scored at the next completion.
    guesses: HashMap<SessionId, bool>,
    /// The warm-guess scorer: its capacity bounds the cache model's window
    /// (`registry` carries it over after every completion).
    calib: WarmCalibration,
    /// Cause tags set by scheduler displacements, consumed at the next turn.
    tags: HashMap<SessionId, (Cause, Instant)>,
    /// Per-slot reservation meters.
    res: HashMap<usize, ResMeter>,
    /// Stolen sessions watched for a return earlier than predicted.
    steal_watch: HashMap<SessionId, Instant>,
    /// Queue-wait samples per class for the quantiles.
    waits: HashMap<u8, VecDeque<f64>>,
    /// Cumulative counters (evictions per cause, steals, misses, stall secs).
    counters: HashMap<&'static str, f64>,
    /// Top decode rate, EWMA of `top` completions' tokens/s.
    top_rate: Option<crate::scheduler::engine::Ewma>,
}

impl Waste {
    /// A fresh account for an engine whose first event is `base`.
    pub fn new(settings: &SchedulerSettings, base: Instant) -> Self {
        Waste {
            settings: settings.clone(),
            long_windows: settings
                .waste_windows
                .iter()
                .filter(|m| **m > RING_MINUTES as u64)
                .copied()
                .collect(),
            base,
            last: None,
            rings: HashMap::new(),
            pairs: HashMap::new(),
            seen: HashMap::new(),
            guesses: HashMap::new(),
            calib: WarmCalibration::new(settings, 1, 1),
            tags: HashMap::new(),
            res: HashMap::new(),
            steal_watch: HashMap::new(),
            waits: HashMap::new(),
            counters: HashMap::new(),
            top_rate: None,
        }
    }

    fn minute(&self, now: Instant) -> u64 {
        now.saturating_duration_since(self.base).as_secs() / 60
    }

    /// The configured windows in minutes (settings `waste_windows`).
    pub fn windows_min(&self) -> Vec<u64> {
        self.settings.waste_windows.clone()
    }

    /// Record a value for a component: exact into the ring, and into the
    /// decayed pairs when the window set reaches beyond the ring.
    fn note(&mut self, now: Instant, key: (u8, Comp), v: f64) {
        if v <= 0.0 {
            return;
        }
        let minute = self.minute(now);
        self.rings
            .entry(key)
            .or_insert_with(Ring::new)
            .add(minute, v);
        for (i, m) in self.long_windows.iter().enumerate() {
            let p = self
                .pairs
                .entry((key, i))
                .or_insert_with(|| EwmaPair::new(*m as f64 * 60.0, now));
            p.add(now, v);
        }
    }

    fn bump(&mut self, name: &'static str, by: f64) {
        *self.counters.entry(name).or_insert(0.0) += by;
    }

    // ------------------------------------------------------------------ feed

    /// Fold the engine state forward to `now`: charge elapsed seconds into
    /// busy / utilisation / throttle / reservation meters and settle
    /// reservations whose lease state moved. Call before and after every
    /// state mutation (the pre-fold charges the elapsed seconds under the
    /// old state; the post-fold — `dt = 0` — settles the transitions taken
    /// at `now`).
    ///
    /// `throttle_waiters` is how many queued requests currently carry the
    /// `top_throttle` stall — free slots held idle by top's policy.
    pub fn fold(&mut self, engine: &Engine, throttle_waiters: usize, now: Instant) {
        let dt = self
            .last
            .map_or(0.0, |prev| now.saturating_duration_since(prev).as_secs_f64());
        self.last = Some(self.last.map_or(now, |l| l.max(now)));
        let s = engine.s().max(1);
        let contended = !engine.queue.is_empty();

        if dt > 0.0 {
            if engine.b_act() > 0 {
                self.note(now, (ENGINE, Comp::BusySecs), dt);
            }
            let mut counts = [0usize; 4];
            for slot in &engine.slots {
                let i = match slot.state {
                    LeaseState::Active => 0,
                    LeaseState::Held => 1,
                    LeaseState::Parked => 2,
                    LeaseState::Free => 3,
                };
                counts[i] += 1;
            }
            for (i, comp) in [
                (0, Comp::ActiveSecs),
                (1, Comp::HeldSecs),
                (2, Comp::ParkedSecs),
                (3, Comp::FreeSecs),
            ] {
                if counts[i] > 0 {
                    self.note(now, (ENGINE, comp), counts[i] as f64 * dt);
                }
            }
            let idle = counts[3].min(throttle_waiters);
            if idle > 0 {
                self.note(now, (ENGINE, Comp::ThrottleSecs), idle as f64 * dt);
            }
        }

        // Reservation meters: HELD / protected PARKED seconds while a queue
        // waits accumulate as pending; the holder's return settles them to
        // reservation_cost, a lease end settles them to waste at 1/S.
        for slot in &engine.slots {
            let holding = matches!(slot.state, LeaseState::Held | LeaseState::Parked);
            match (holding, slot.session.clone()) {
                (true, Some(session)) => {
                    let expired_park = slot.state == LeaseState::Parked
                        && slot.hard_deadline.is_some_and(|d| d <= now);
                    let same = self
                        .res
                        .get(&slot.index)
                        .is_some_and(|m| m.session == session);
                    if expired_park {
                        // Past the grace the slot is held for nobody: charge
                        // what was pending as waste and keep charging every
                        // contended second as waste directly.
                        let pending = self
                            .res
                            .get(&slot.index)
                            .map(|m| m.pending_s)
                            .unwrap_or(0.0);
                        if pending > 0.0 {
                            self.note(now, (ENGINE, Comp::ReservationSecs), pending / s as f64);
                        }
                        if contended && dt > 0.0 {
                            self.note(
                                now,
                                (ENGINE, Comp::ReservationSecs),
                                dt / s as f64,
                            );
                        }
                        self.res.insert(
                            slot.index,
                            ResMeter {
                                session,
                                pending_s: 0.0,
                            },
                        );
                    } else if same {
                        if contended && dt > 0.0 && let Some(m) = self.res.get_mut(&slot.index) {
                            m.pending_s += dt;
                        }
                    } else {
                        // A new (or different) holder entered HELD/PARKED
                        // now: its meter starts here.
                        self.res.insert(
                            slot.index,
                            ResMeter {
                                session,
                                pending_s: 0.0,
                            },
                        );
                    }
                }
                _ => {
                    // Slot FREE, or ACTIVE: settle the pending reservation.
                    // ACTIVE with the same session = the holder returned
                    // (used → cost); anything else = unused → waste.
                    if let Some(m) = self.res.remove(&slot.index) {
                        let used = slot.state == LeaseState::Active
                            && slot.session.as_deref() == Some(m.session.as_str());
                        if m.pending_s > 0.0 {
                            let comp = if used { Comp::CostSecs } else { Comp::ReservationSecs };
                            let secs = if used {
                                m.pending_s
                            } else {
                                m.pending_s / s as f64
                            };
                            self.note(now, (ENGINE, comp), secs);
                        }
                    }
                }
            }
        }

        self.steal_watch
            .retain(|_, ret| now.saturating_duration_since(*ret) < STEAL_WATCH_TTL);
    }

    /// Record the warm guess made for a session at grant time; the next
    /// completion scores it (feeds warm accuracy).
    pub fn note_guess(&mut self, session: &str, guessed_warm: bool) {
        self.guesses.insert(session.to_string(), guessed_warm);
    }

    /// A scheduler action displaced `session` (steal / preempt / eviction):
    /// the next re-prefill it pays is attributed to this cause, and the
    /// displacement counts as one eviction for the export.
    pub fn note_cause(&mut self, session: &str, cause: Cause, now: Instant) {
        self.tags.insert(session.to_string(), (cause, now));
        self.bump(
            match cause {
                Cause::Steal => "steals",
                Cause::Preempt => "evictions_preempt",
                Cause::Evict => "evictions_evict",
                Cause::Lru => "evictions_lru",
            },
            1.0,
        );
    }

    /// A lease was stolen from `victim` whose hold predicted a return at
    /// `expected_return` (when known): a return before that instant is a
    /// prediction miss on the export.
    pub fn note_steal(&mut self, victim: &str, expected_return: Option<Instant>) {
        if let Some(ret) = expected_return {
            self.steal_watch.insert(victim.to_string(), ret);
        }
    }

    /// A session's next request arrived: if it is a watched steal victim
    /// returning before its predicted return, that is one prediction miss.
    pub fn note_return(&mut self, session: &str, now: Instant) {
        if let Some(ret) = self.steal_watch.remove(session)
            && now < ret
        {
            self.bump("pred_misses", 1.0);
        }
    }

    /// A queued request got its slot after `secs` of waiting.
    pub fn note_queue_wait(&mut self, class: Class, secs: f64) {
        self.bump("stalled_secs", secs.max(0.0));
        let q = self.waits.entry(class.level()).or_default();
        q.push_back(secs.max(0.0));
        while q.len() > WAIT_SAMPLES {
            q.pop_front();
        }
    }

    /// Account one measured completion: the re-prefill of the seen prefix
    /// (within the horizon), the warm-guess score and the top decode rate.
    /// Returns the accounting when re-prefill waste was charged.
    pub fn observe_turn(&mut self, f: &TurnFacts<'_>) -> Option<ReprefillNote> {
        if let Some(rate) = f.decode_rate
            && rate > 0.0
            && f.class == Class::Top
        {
            let e = self
                .top_rate
                .get_or_insert_with(|| crate::scheduler::engine::Ewma::new(300.0));
            e.update(f.now, rate);
        }
        if let Some(guessed) = self.guesses.remove(f.session) {
            // Scoring needs a measured hit: "served from cache" = at least
            // half the prompt came from cache (a growing prompt hits on
            // everything but its new tail; a cold one hits on nothing).
            if let Some(hit) = f.cached_hit {
                let actual_hit = hit.saturating_mul(2) >= f.prompt.max(1);
                self.calib.score(guessed, actual_hit);
            }
        }
        let horizon = Duration::from_secs(self.settings.waste_horizon_s);
        let prev = self.seen.get(f.session).copied();
        // The seen prefix updates whatever else happens: the next turn's
        // baseline is this turn's prompt.
        self.seen
            .insert(f.session.to_string(), (f.prompt, f.now));
        let Some((prev_prompt, prev_end)) = prev else {
            // First prefill of the session: never waste.
            return None;
        };
        if f.now.saturating_duration_since(prev_end) > horizon {
            // Long pause: not waste (spec "Long pause is not waste").
            return None;
        }
        if f.prompt == 0 || prev_prompt == 0 {
            return None;
        }
        let hit = match f.cached_hit {
            Some(h) => h.min(f.prompt),
            // Fallback estimate (spec "Fallback hit estimate"): prompt tokens
            // minus prefill seconds times the measured prefill rate.
            None => match f.prompt_secs {
                Some(ps) if f.prefill_rate > 0.0 => {
                    let evaluated = (ps * f.prefill_rate).max(0.0) as u64;
                    f.prompt.saturating_sub(evaluated)
                }
                _ => 0,
            },
        };
        // The seen prefix is the previous prompt length: a lower bound of
        // what the engine had seen, so a reasoning-truncated history can only
        // under-count — nothing unseen is charged (spec "Seen-prefix is a
        // lower bound").
        let waste_tokens = prev_prompt.min(f.prompt).saturating_sub(hit);
        if waste_tokens == 0 {
            return None;
        }
        let waste_secs = f
            .prompt_secs
            // The measured seconds bought the tokens actually processed, not the
            // cached part of the prompt.
            .map(|ps| ps * waste_tokens as f64 / f.prompt.saturating_sub(hit).max(1) as f64)
            .unwrap_or(0.0);
        let cause = match self.tags.remove(f.session) {
            Some((c, at)) if f.now.saturating_duration_since(at) <= horizon => c,
            _ => Cause::Lru,
        };
        let ck = f.class.level();
        self.note(f.now, (ck, Comp::ReprefillTokens), waste_tokens as f64);
        if waste_secs > 0.0 {
            self.note(f.now, (ck, Comp::ReprefillSecs), waste_secs);
            self.note(f.now, (ENGINE, cause.comp()), waste_secs);
        }
        Some(ReprefillNote {
            waste_tokens,
            waste_secs,
            cause,
        })
    }

    // ----------------------------------------------------------------- reads

    /// Window sum for one component: exact over the ring for windows at or
    /// below 60 minutes; the decayed pair's rate scaled by the window beyond.
    pub fn window(&mut self, now: Instant, key: (u8, Comp), window_min: u64) -> f64 {
        if window_min <= RING_MINUTES as u64 {
            self.rings
                .get(&key)
                .map(|r| r.sum(self.minute(now), window_min))
                .unwrap_or(0.0)
        } else if let Some(i) = self.long_windows.iter().position(|m| *m == window_min) {
            match self.pairs.get_mut(&(key, i)) {
                Some(p) => p.rate(now) * (window_min as f64 * 60.0),
                None => 0.0,
            }
        } else {
            0.0
        }
    }

    /// The warm calibration: scored here, read by the cache model.
    pub fn calib(&self) -> &WarmCalibration {
        &self.calib
    }

    /// The warm calibration, to feed it the measured ceiling and cache hits.
    pub fn calib_mut(&mut self) -> &mut WarmCalibration {
        &mut self.calib
    }

    /// Warm-guess accuracy so far (`None` until anything was scored).
    pub fn warm_accuracy(&self) -> Option<f64> {
        self.calib.accuracy()
    }

    /// Top decode tokens/s EWMA (`None` until a top turn was measured).
    pub fn top_decode_rate(&self) -> Option<f64> {
        self.top_rate.as_ref().map(|e| e.value())
    }

    /// Queue-wait quantile (0.0..=1.0) for a class, `None` with no samples.
    pub fn queue_wait_quantile(&self, class: Class, q: f64) -> Option<f64> {
        let samples = self.waits.get(&class.level())?;
        if samples.is_empty() {
            return None;
        }
        let mut v: Vec<f64> = samples.iter().copied().collect();
        v.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let idx = (((v.len() - 1) as f64) * q.clamp(0.0, 1.0)).round() as usize;
        Some(v[idx])
    }

    fn counter(&self, name: &str) -> f64 {
        self.counters.get(name).copied().unwrap_or(0.0)
    }

    fn numerator(&mut self, now: Instant, class: Option<Class>, window_min: u64) -> f64 {
        let mut num = match class {
            Some(c) => self.window(now, (c.level(), Comp::ReprefillSecs), window_min),
            None => {
                let mut n = 0.0;
                for l in 0..5u8 {
                    n += self.window(now, (l, Comp::ReprefillSecs), window_min);
                }
                n
            }
        };
        num += self.window(now, (ENGINE, Comp::ReservationSecs), window_min);
        num
    }

    /// The waste share: `min(1, (Σ re-prefill seconds + reservation
    /// engine-seconds) / window)` (spec "Windowed waste export").
    pub fn share(&mut self, now: Instant, class: Option<Class>, window_min: u64) -> f64 {
        (self.numerator(now, class, window_min) / (window_min as f64 * 60.0))
            .clamp(0.0, 1.0)
    }

    /// `waste_of_busy`: the same numerator over the seconds at least one
    /// request was in flight (spec "Waste companions").
    pub fn waste_of_busy(&mut self, now: Instant, class: Option<Class>, window_min: u64) -> f64 {
        let busy = self.window(now, (ENGINE, Comp::BusySecs), window_min);
        if busy <= 0.0 {
            return 0.0;
        }
        (self.numerator(now, class, window_min) / busy).clamp(0.0, 1.0)
    }

    fn push(out: &mut Vec<Metric>, family: &'static str, labels: Vec<(&'static str, String)>, value: f64) {
        out.push(Metric {
            family,
            labels,
            value,
        });
    }

    /// All export numbers (the Prometheus delta). The registry prepends the
    /// engine label.
    pub fn export(&mut self, engine_s: usize, now: Instant) -> Vec<Metric> {
        let windows = self.windows_min();
        let mut out = Vec::new();
        let wlabel = |m: u64| format!("{m}m");
        for class in [
            Class::Background,
            Class::Low,
            Class::Normal,
            Class::High,
            Class::Top,
        ] {
            let cl = || class.label().to_string();
            for w in &windows {
                let toks = self.window(now, (class.level(), Comp::ReprefillTokens), *w);
                Self::push(
                    &mut out,
                    "llmherd_waste_tokens",
                    vec![
                        ("class", cl()),
                        ("kind", "reprefill".to_string()),
                        ("window", wlabel(*w)),
                    ],
                    toks,
                );
                let secs = self.window(now, (class.level(), Comp::ReprefillSecs), *w);
                Self::push(
                    &mut out,
                    "llmherd_waste_seconds",
                    vec![
                        ("class", cl()),
                        ("kind", "reprefill".to_string()),
                        ("window", wlabel(*w)),
                    ],
                    secs,
                );
                Self::push(
                    &mut out,
                    "llmherd_waste_share",
                    vec![("class", cl()), ("window", wlabel(*w))],
                    self.share(now, Some(class), *w),
                );
                Self::push(
                    &mut out,
                    "llmherd_waste_of_busy",
                    vec![("class", cl()), ("window", wlabel(*w))],
                    self.waste_of_busy(now, Some(class), *w),
                );
            }
            for (q, label) in [(0.5, "p50"), (0.95, "p95")] {
                if let Some(v) = self.queue_wait_quantile(class, q) {
                    Self::push(
                        &mut out,
                        "llmherd_scheduler_queue_wait_seconds",
                        vec![("class", cl()), ("quantile", label.to_string())],
                        v,
                    );
                }
            }
        }
        // Reservation waste (engine-seconds) and reservation cost — separate
        // accounts, separate families.
        for w in &windows {
            let res = self.window(now, (ENGINE, Comp::ReservationSecs), *w);
            Self::push(
                &mut out,
                "llmherd_waste_seconds",
                vec![
                    ("class", "all".to_string()),
                    ("kind", "reservation".to_string()),
                    ("window", wlabel(*w)),
                ],
                res,
            );
        }
        let cost_w = *windows.last().unwrap_or(&15);
        let cost = self.window(now, (ENGINE, Comp::CostSecs), cost_w);
        Self::push(
            &mut out,
            "llmherd_reservation_cost_seconds",
            vec![("window", wlabel(cost_w))],
            cost,
        );
        // Cause split and throttle — the waste companions.
        for cause in [Cause::Steal, Cause::Preempt, Cause::Evict, Cause::Lru] {
            let secs = self.window(now, (ENGINE, cause.comp()), 60);
            Self::push(
                &mut out,
                "llmherd_waste_cause_seconds_total",
                vec![("cause", cause.label().to_string())],
                secs,
            );
        }
        let throttle = self.window(now, (ENGINE, Comp::ThrottleSecs), 60);
        Self::push(&mut out, "llmherd_throttle_cost_seconds_total", vec![], throttle);
        // Scheduler observability delta.
        let steals = self.counter("steals");
        let misses = self.counter("pred_misses");
        Self::push(&mut out, "llmherd_scheduler_steals_total", vec![], steals);
        Self::push(
            &mut out,
            "llmherd_scheduler_prediction_miss_ratio",
            vec![],
            if steals > 0.0 { misses / steals } else { 0.0 },
        );
        for (label, value) in [
            ("steal", steals),
            ("evict", self.counter("evictions_evict")),
            ("preempt", self.counter("evictions_preempt")),
        ] {
            Self::push(
                &mut out,
                "llmherd_scheduler_evictions_total",
                vec![("cause", label.to_string())],
                value,
            );
        }
        Self::push(
            &mut out,
            "llmherd_scheduler_stalled_seconds_total",
            vec![],
            self.counter("stalled_secs"),
        );
        if let Some(a) = self.warm_accuracy() {
            Self::push(&mut out, "llmherd_scheduler_warm_accuracy", vec![], a);
        }
        if let Some(r) = self.top_decode_rate() {
            Self::push(
                &mut out,
                "llmherd_scheduler_top_toks_per_second",
                vec![],
                r,
            );
        }
        // Slot utilisation by state over the longest window the ring sums
        // exactly.
        let util_window = *windows
            .iter()
            .filter(|w| **w <= RING_MINUTES as u64)
            .max()
            .unwrap_or(&15);
        let denom = (util_window as f64 * 60.0 * engine_s.max(1) as f64).max(1.0);
        for (comp, label) in [
            (Comp::ActiveSecs, "active"),
            (Comp::HeldSecs, "held"),
            (Comp::ParkedSecs, "parked"),
            (Comp::FreeSecs, "free"),
        ] {
            let secs = self.window(now, (ENGINE, comp), util_window);
            Self::push(
                &mut out,
                "llmherd_scheduler_slot_utilisation",
                vec![("state", label.to_string()), ("window", wlabel(util_window))],
                (secs / denom).min(1.0),
            );
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scheduler::engine::Engine;
    use crate::scheduler::pass::QueuedRequest;

    fn settings() -> SchedulerSettings {
        SchedulerSettings::default()
    }

    fn engine(slots: usize) -> Engine {
        Engine::new("http://e", slots, &settings())
    }

    fn queued(session: &str, at: Instant) -> QueuedRequest {
        QueuedRequest {
            session: session.to_string(),
            tenant: session.to_string(),
            fairness_group: "default".to_string(),
            arrived_at: at,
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

    fn facts<'a>(
        now: Instant,
        session: &'a str,
        prompt: u64,
        hit: Option<u64>,
        ps: Option<f64>,
    ) -> TurnFacts<'a> {
        TurnFacts {
            now,
            session,
            class: Class::Normal,
            prompt,
            cached_hit: hit,
            prompt_secs: ps,
            prefill_rate: 1000.0,
            decode_rate: None,
        }
    }

    #[test]
    fn reprefill() {
        // Spec scenario "Evicted prefix is waste": a session whose 60k-token
        // previous prompt hit only 30k cache re-reads the lost 30k, and that
        // share of the measured prefill seconds is waste.
        let t0 = Instant::now();
        let mut w = Waste::new(&settings(), t0);
        let none = w.observe_turn(&facts(t0, "s", 60_000, Some(60_000), Some(10.0)));
        assert!(none.is_none(), "first prefill is never waste");
        // Next turn: 60k seen, new prompt 61k hits only 30k → 30k re-read of
        // the seen prefix; the genuinely new 1k never counts.
        let note = w
            .observe_turn(&facts(
                t0 + Duration::from_secs(30),
                "s",
                61_000,
                Some(30_000),
                Some(46.0),
            ))
            .expect("waste charged");
        assert_eq!(note.waste_tokens, 30_000);
        assert!((note.waste_secs - 46.0 * 30_000.0 / 31_000.0).abs() < 1e-6);
        assert_eq!(note.cause, Cause::Lru, "no scheduler action: engine pressure");
        // A full hit re-reads nothing: no waste.
        assert!(w
            .observe_turn(&facts(t0 + Duration::from_secs(31), "s", 61_000, Some(61_000), Some(1.0)))
            .is_none());
    }

    #[test]
    fn long_pause() {
        // Spec scenario "Long pause is not waste": a session returns after an
        // idle hour (beyond waste_horizon_s) — none of its prefill counts.
        let t0 = Instant::now();
        let mut w = Waste::new(&settings(), t0);
        w.observe_turn(&facts(t0, "s", 60_000, Some(60_000), Some(5.0)));
        let later = t0 + Duration::from_secs(settings().waste_horizon_s + 60);
        assert!(
            w.observe_turn(&facts(later, "s", 60_000, Some(0), Some(60.0)))
                .is_none(),
            "return after the horizon is not waste"
        );
        // Inside the horizon the same miss DOES count (baseline: the turn
        // that ended after the pause).
        let note = w
            .observe_turn(&facts(
                later + Duration::from_secs(10),
                "s",
                60_000,
                Some(0),
                Some(60.0),
            ))
            .expect("inside the horizon counts");
        assert_eq!(note.waste_tokens, 60_000);
    }

    #[test]
    fn fallback() {
        // Spec scenario "Fallback hit estimate": no cache counter — the hit
        // is prompt − prefill_secs × prefill rate. 60k seen; the engine
        // evaluated 30k tokens' worth of seconds → 30k stayed cached → 30k
        // of the seen prefix was re-read.
        let t0 = Instant::now();
        let mut w = Waste::new(&settings(), t0);
        w.observe_turn(&facts(t0, "s", 60_000, Some(60_000), Some(10.0)));
        let note = w
            .observe_turn(&facts(
                t0 + Duration::from_secs(5),
                "s",
                60_000,
                None,
                Some(30.0),
            ))
            .expect("fallback charges");
        assert_eq!(note.waste_tokens, 30_000);
        assert!((note.waste_secs - 30.0).abs() < 1e-9, "every processed token was a re-read");
    }

    #[test]
    fn seen_prefix_is_a_lower_bound() {
        // Spec scenario "Seen-prefix is a lower bound": the harness dropped
        // reasoning tokens between turns, so the engine had actually seen
        // MORE than the previous prompt (its own generations). E is the
        // previous prompt length minus the measured hit — a safe lower
        // bound: nothing beyond the previous prompt is ever charged.
        let t0 = Instant::now();
        let mut w = Waste::new(&settings(), t0);
        // Turn 1: 60k prompt; the engine also held reasoning tokens we never
        // learn about.
        w.observe_turn(&facts(t0, "s", 60_000, Some(60_000), Some(10.0)));
        // Turn 2 (reasoning truncated): 50k prompt, estimated 40k cached →
        // waste = min(60k, 50k) − 40k = 10k: what was cut off cannot be re-read.
        let note = w
            .observe_turn(&facts(
                t0 + Duration::from_secs(20),
                "s",
                50_000,
                Some(40_000),
                Some(10.0),
            ))
            .expect("lower bound charged");
        assert!(
            note.waste_tokens <= 60_000,
            "E can never exceed the previous prompt: {}",
            note.waste_tokens
        );
        assert_eq!(note.waste_tokens, 10_000);
    }

    #[test]
    fn unused_park() {
        // Spec scenario "Unused park is waste": a parked normal lease expires
        // unused while one request waited 40 s on a 4-slot engine → 10
        // engine-seconds of reservation waste.
        let t0 = Instant::now();
        let mut w = Waste::new(&settings(), t0);
        let mut e = engine(4);
        // a runs on slot 0 while b waits in the queue: the park starts at t0.
        e.slots[0].state = LeaseState::Parked;
        e.slots[0].session = Some("a".to_string());
        e.slots[0].hard_deadline = Some(t0 + Duration::from_secs(60));
        e.queue.push_back(queued("b", t0));
        w.fold(&e, 0, t0); // meter starts here
        // 40 contended seconds pass, then the park ends unused: the slot frees.
        w.fold(&e, 0, t0 + Duration::from_secs(40));
        e.slots[0].state = LeaseState::Free;
        e.slots[0].session = None;
        w.fold(&e, 0, t0 + Duration::from_secs(40));
        let later = t0 + Duration::from_secs(40);
        let secs = w.window(later, (ENGINE, Comp::ReservationSecs), 15);
        assert!(
            (secs - 10.0).abs() < 1e-9,
            "40 s / 4 slots = 10 engine-seconds: {secs}"
        );
        // The windowed share is nonzero and tiny (15 m window): 10 / 900.
        let share = w.share(later, None, 15);
        assert!((share - 10.0 / 900.0).abs() < 1e-6, "share is tiny: {share}");
    }

    #[test]
    fn used_hold_is_cost_not_waste() {
        // The holder returns from a tool wait: those seconds are
        // reservation_cost, never waste (kept separate from lease lifecycle).
        let t0 = Instant::now();
        let mut w = Waste::new(&settings(), t0);
        let mut e = engine(2);
        e.slots[0].state = LeaseState::Held;
        e.slots[0].session = Some("a".to_string());
        e.queue.push_back(queued("b", t0));
        w.fold(&e, 0, t0);
        w.fold(&e, 0, t0 + Duration::from_secs(30));
        // a returns: slot ACTIVE with the same session.
        e.slots[0].state = LeaseState::Active;
        w.fold(&e, 0, t0 + Duration::from_secs(30));
        let later = t0 + Duration::from_secs(30);
        assert!(
            w.window(later, (ENGINE, Comp::ReservationSecs), 15) < 1e-9,
            "a used hold is not waste"
        );
        assert!(
            (w.window(later, (ENGINE, Comp::CostSecs), 15) - 30.0).abs() < 1e-9,
            "the used seconds land in reservation_cost"
        );
    }

    #[test]
    fn throttle_is_policy_not_waste() {
        // Spec scenario "Throttle is policy not waste": top throttling leaves
        // a slot idle 30 s while a lower request waits → throttle_cost,
        // nothing of it inside waste.
        let t0 = Instant::now();
        let mut w = Waste::new(&settings(), t0);
        let mut e = engine(1);
        e.queue.push_back(queued("b", t0));
        w.fold(&e, 1, t0);
        w.fold(&e, 1, t0 + Duration::from_secs(30));
        let later = t0 + Duration::from_secs(30);
        assert!((w.window(later, (ENGINE, Comp::ThrottleSecs), 15) - 30.0).abs() < 1e-9);
        assert!(w.window(later, (ENGINE, Comp::ReservationSecs), 15) < 1e-9);
        assert!(w.share(later, None, 15) < 1e-9, "throttle never enters the waste share");
    }

    #[test]
    fn ring_sums_are_exact() {
        // Spec scenario "Exact short windows": the 15-minute window is the
        // exact sum of the last 15 one-minute buckets; older minutes drop out.
        let t0 = Instant::now();
        let mut w = Waste::new(&settings(), t0);
        for m in 0..70u64 {
            let at = t0 + Duration::from_secs(m * 60 + 5);
            w.note(at, (Class::Normal.level(), Comp::ReprefillSecs), 1.0);
        }
        let now = t0 + Duration::from_secs(69 * 60 + 30);
        assert!((w.window(now, (Class::Normal.level(), Comp::ReprefillSecs), 1) - 1.0).abs() < 1e-9);
        assert!((w.window(now, (Class::Normal.level(), Comp::ReprefillSecs), 15) - 15.0).abs() < 1e-9);
        assert!((w.window(now, (Class::Normal.level(), Comp::ReprefillSecs), 60) - 60.0).abs() < 1e-9);
        // A window beyond the ring rides on the decayed pair: near-saturated
        // but decayed below the exact sum (spec: longer windows use EWMA pairs).
        let big = SchedulerSettings {
            waste_windows: vec![1, 15, 60, 120],
            ..SchedulerSettings::default()
        };
        let mut w2 = Waste::new(&big, t0);
        for m in 0..130u64 {
            let at = t0 + Duration::from_secs(m * 60 + 5);
            w2.note(at, (Class::Normal.level(), Comp::ReprefillSecs), 60.0);
        }
        let now = t0 + Duration::from_secs(129 * 60 + 30);
        let decayed = w2.window(now, (Class::Normal.level(), Comp::ReprefillSecs), 120);
        assert!(
            decayed > 60.0 * 60.0 && decayed < 60.0 * 120.0,
            "the decayed 120 m window sits below the exact saturation: {decayed}"
        );
    }

    #[test]
    fn causes_and_counters() {
        // Steal / evict tags steer the cause split; an untagged miss is engine
        // pressure (lru). Steal counters and the prediction-miss watch ride
        // along.
        let t0 = Instant::now();
        let mut w = Waste::new(&settings(), t0);
        w.observe_turn(&facts(t0, "s", 60_000, Some(60_000), Some(10.0)));
        w.note_cause("s", Cause::Steal, t0 + Duration::from_secs(1));
        w.note_steal("s", Some(t0 + Duration::from_secs(300)));
        let note = w
            .observe_turn(&facts(
                t0 + Duration::from_secs(5),
                "s",
                60_000,
                Some(0),
                Some(60.0),
            ))
            .expect("charged");
        assert_eq!(note.cause, Cause::Steal);
        let now = t0 + Duration::from_secs(5);
        assert!(w.window(now, (ENGINE, Comp::CauseSteal), 15) > 0.0);
        assert!(w.window(now, (ENGINE, Comp::CauseLru), 15) < 1e-9);
        // The victim returns before its predicted return: one prediction miss.
        w.note_return("s", t0 + Duration::from_secs(10));
        // A late return is not a miss.
        w.note_steal("t", Some(t0 + Duration::from_secs(50)));
        w.note_return("t", t0 + Duration::from_secs(60));
        let out = w.export(4, now);
        let find = |fam: &str| -> f64 {
            out.iter()
                .find(|m| m.family == fam)
                .map(|m| m.value)
                .unwrap_or(-1.0)
        };
        assert!((find("llmherd_scheduler_steals_total") - 1.0).abs() < 1e-9);
        assert!(
            (find("llmherd_scheduler_prediction_miss_ratio") - 1.0).abs() < 1e-9,
            "one steal, one early return"
        );
        assert!(find("llmherd_waste_tokens") >= 0.0);
    }

    #[test]
    fn warm_and_top_feeds() {
        // Warm accuracy scores grant-time guesses against measured hits; a
        // top turn feeds the top throughput gauge.
        let t0 = Instant::now();
        let mut w = Waste::new(&settings(), t0);
        assert!(w.warm_accuracy().is_none());
        w.note_guess("s", true);
        let mut f = facts(t0 + Duration::from_secs(5), "s", 1000, Some(950), Some(0.5));
        f.class = Class::Top;
        f.decode_rate = Some(40.0);
        w.observe_turn(&f);
        assert!(w.warm_accuracy().is_some_and(|a| (a - 1.0).abs() < 1e-9));
        assert!(w.top_decode_rate().is_some_and(|r| (r - 40.0).abs() < 1e-9));
        // A wrong guess (cold claimed, engine really missed) lowers accuracy.
        w.note_guess("s", true);
        let f2 = facts(t0 + Duration::from_secs(10), "s", 1000, Some(100), Some(2.0));
        w.observe_turn(&f2);
        assert!(w.warm_accuracy().is_some_and(|a| a < 1.0));
    }

    #[test]
    fn export_shape() {
        // Export emits the spec delta families with engine-facing labels;
        // busy and utilisation ride the same rings.
        let t0 = Instant::now();
        let mut w = Waste::new(&settings(), t0);
        let mut e = engine(2);
        e.slots[0].state = LeaseState::Active;
        e.slots[0].session = Some("a".to_string());
        w.fold(&e, 0, t0);
        w.fold(&e, 0, t0 + Duration::from_secs(60));
        w.note_queue_wait(Class::Normal, 12.0);
        w.note_queue_wait(Class::Normal, 2.0);
        let out = w.export(2, t0 + Duration::from_secs(60));
        let fams: std::collections::HashSet<&str> =
            out.iter().map(|m| m.family).collect();
        for fam in [
            "llmherd_waste_tokens",
            "llmherd_waste_seconds",
            "llmherd_waste_share",
            "llmherd_waste_of_busy",
            "llmherd_waste_cause_seconds_total",
            "llmherd_throttle_cost_seconds_total",
            "llmherd_reservation_cost_seconds",
            "llmherd_scheduler_steals_total",
            "llmherd_scheduler_prediction_miss_ratio",
            "llmherd_scheduler_evictions_total",
            "llmherd_scheduler_stalled_seconds_total",
            "llmherd_scheduler_slot_utilisation",
            "llmherd_scheduler_queue_wait_seconds",
        ] {
            assert!(fams.contains(fam), "missing {fam}");
        }
        // Queue p50/p95 came from the samples.
        assert!(w.queue_wait_quantile(Class::Normal, 0.5).is_some());
        assert!(w.queue_wait_quantile(Class::Top, 0.95).is_none(), "no top samples");
    }
}
