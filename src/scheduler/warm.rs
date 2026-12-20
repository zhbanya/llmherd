//! The warm estimate: which sessions an engine still has in cache, the
//! self-calibration that keeps that belief honest, and the fallback for engines
//! without halogen telemetry.
//!
//! A session is believed warm only when all three conditions hold (spec
//! `engine-telemetry`, "Self-calibrating warm estimate"): its last request
//! ended with a cache hit; the sessions served since then, plus this one, fit
//! the assumed capacity; and — on halogen — the growth of `evicted` leaves it
//! inside the warm window the cache model counts. Every guess is scored against
//! the next request, and the assumed capacity moves one conversation at a time
//! toward 90 % accuracy, never below one context and never above the measured
//! `min(W_pool, W_entries)`.
//!
//! Startup-script values the proxy cannot read (`HALOGEN_PROMPT_CACHE`,
//! `HALOGEN_CACHE_EVICT`) are not assumed silently: when their symptom shows up,
//! the engine card says so.

use crate::scheduler::config::SchedulerSettings;
use crate::scheduler::telemetry::{PREFILL_CHUNK_TOKENS, parse_kv_free_pct};

/// Guess accuracy the calibration aims for.
pub const WARM_TARGET_ACCURACY: f64 = 0.9;
/// Scores collected before the calibration is allowed to move capacity.
pub const CALIB_MIN_SAMPLES: u32 = 10;
/// Repeated chunk-aligned hits before the prompt-cache warning fires.
pub const PROMPT_CACHE_SYMPTOM_REPEATS: u32 = 3;
/// Shrinks after which a persistent miss rate becomes an evict-rule warning.
pub const EVICT_RULE_SYMPTOM_SHRINKS: u32 = 3;

/// Warm or cold, as the scheduler believes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Warmth {
    /// The engine still has the conversation's KV; the next turn is cheap.
    Warm,
    /// Expect a cold prefill.
    Cold,
}

impl Warmth {
    /// Name for logs and the UI payload.
    pub fn label(self) -> &'static str {
        match self {
            Warmth::Warm => "warm",
            Warmth::Cold => "cold",
        }
    }

    /// Whether it is the warm belief.
    pub fn is_warm(self) -> bool {
        self == Warmth::Warm
    }
}

/// A deployment assumption the proxy could not read and now doubts, with the
/// sentence the engine card shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AssumptionWarning {
    /// `cache_n` keeps landing on prefill-chunk multiples instead of the
    /// previous prompt's end.
    PromptCacheMismatch,
    /// Warm accuracy stays below target even after capacity shrinks.
    CacheEvictMismatch,
    /// The engine has no halogen telemetry; warm comes from timing only.
    NoCacheEndpoint,
}

impl AssumptionWarning {
    /// The card text: what is probably wrong, in one line.
    pub fn message(self) -> &'static str {
        match self {
            AssumptionWarning::PromptCacheMismatch => {
                "HALOGEN_PROMPT_CACHE may not be 2 (hits land on prefill-chunk boundaries)"
            }
            AssumptionWarning::CacheEvictMismatch => {
                "HALOGEN_CACHE_EVICT may not be 2 (warm accuracy stays low despite shrinks)"
            }
            AssumptionWarning::NoCacheEndpoint => {
                "no /cache on this engine: KV rules pass, warmth comes from timing"
            }
        }
    }
}

/// The `evicted` cross-check for one session, gathered by the caller from the
/// cache model and the telemetry counters.
#[derive(Clone, Copy, Debug)]
pub struct EvictedCheck {
    /// `evicted` grew since this session's last turn.
    pub evicted_grew: bool,
    /// Its position in the cache model's warm list, newest first; `None` when
    /// the model does not list it at all.
    pub rank: Option<usize>,
    /// How many of the most recently used regions the model counts as warm
    /// (`pool.held_regions`).
    pub warm_regions: usize,
    /// How many conversations the model still lists as warm.
    pub model_len: usize,
}

impl EvictedCheck {
    /// The double check: nothing was evicted since the session's turn, or the
    /// session is still inside the window — not among the model's oldest
    /// conversations and among the most recently used `warm_regions`.
    pub fn passes(&self) -> bool {
        if !self.evicted_grew {
            return true;
        }
        let Some(rank) = self.rank else {
            return false;
        };
        let window = self.warm_regions.min(self.model_len);
        rank < window
    }
}

/// Everything one warm/cold decision rests on, gathered by the caller.
#[derive(Clone, Copy, Debug)]
pub struct WarmEvidence {
    /// Condition 1: the session's last request ended with a cache hit.
    pub last_request_hit: bool,
    /// Condition 2: how many conversations were served on the engine since the
    /// session's last turn.
    pub served_since: usize,
    /// Condition 2: the capacity the estimate currently assumes (conversations).
    pub assumed_capacity: usize,
    /// Condition 3: the halogen cross-check, `None` in fallback mode (no
    /// halogen counters), where the rule is skipped.
    pub evicted: Option<EvictedCheck>,
}

/// One warm/cold guess: the verdict plus the condition that failed, for the
/// engine card and the waste ledger.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WarmGuess {
    /// The belief itself.
    pub warmth: Warmth,
    /// Which condition decided, `None` when all held.
    pub failed: Option<&'static str>,
}

/// A warm/cold estimate: all three conditions must hold (`warm_all_hold`) and the
/// caller's own fallback rules may replace it.
pub trait WarmEstimate {
    /// Judge one session.
    fn estimate(&self, ev: &WarmEvidence) -> WarmGuess;
}

/// The default estimate: the three conditions, nothing else.
#[derive(Clone, Copy, Debug, Default)]
pub struct Rules;

impl WarmEstimate for Rules {
    fn estimate(&self, ev: &WarmEvidence) -> WarmGuess {
        warm_all_hold(ev)
    }
}

/// The three warm conditions, applied in order so the answer names the first
/// failure.
pub fn warm_all_hold(ev: &WarmEvidence) -> WarmGuess {
    if !ev.last_request_hit {
        return WarmGuess {
            warmth: Warmth::Cold,
            failed: Some("no_last_hit"),
        };
    }
    if ev.served_since.saturating_add(1) > ev.assumed_capacity {
        return WarmGuess {
            warmth: Warmth::Cold,
            failed: Some("capacity"),
        };
    }
    if let Some(check) = ev.evicted
        && !check.passes()
    {
        return WarmGuess {
            warmth: Warmth::Cold,
            failed: Some("evicted"),
        };
    }
    WarmGuess {
        warmth: Warmth::Warm,
        failed: None,
    }
}

/// Timing evidence for an engine without halogen counters: was the prompt
/// mostly already in cache? A prefill that ran far faster than the prompt needs
/// was served from cache.
///
/// `hit_tokens` is the proxy's measurement (`cache_n` when the engine reports
/// timings, else inferred from the time to first token and the measured prefill
/// rate).
pub fn warm_from_hits(hit_tokens: u64, prompt_tokens: u64) -> WarmGuess {
    if prompt_tokens == 0 {
        return WarmGuess {
            warmth: Warmth::Cold,
            failed: Some("no_prompt"),
        };
    }
    let ratio = hit_tokens as f64 / prompt_tokens as f64;
    WarmGuess {
        warmth: if ratio >= 0.5 { Warmth::Warm } else { Warmth::Cold },
        failed: if ratio >= 0.5 { None } else { Some("timing") },
    }
}

/// Fallback warmth from timing alone: how much of the prompt the engine had to
/// prefill, read off the measured time to first token and the engine's
/// prefill rate. What it did not prefill was already in cache.
///
/// Chunked prefills make the first token arrive after the whole prompt was
/// read, so this over-estimates warmth at the margins; that is why the halogen
/// counters are preferred whenever an engine has them.
pub fn warm_from_timing(prompt_tokens: u64, first_token_s: f64, prefill_rate: f64) -> WarmGuess {
    let per_token = 1.0 / prefill_rate.max(1.0);
    let prefilled = (first_token_s / per_token).round().max(0.0) as u64;
    let hit_tokens = prompt_tokens.saturating_sub(prefilled);
    warm_from_hits(hit_tokens, prompt_tokens)
}

/// Fallback slot count: the configured value, else one.
pub fn fallback_slots(configured: Option<u32>) -> usize {
    configured.filter(|n| *n > 0).map_or(1, |n| n as usize)
}

/// The KV rule for one admission. In fallback mode the check is skipped and
/// counted as passing; otherwise the caller's headroom answer stands.
pub fn kv_rule_passes(fallback: bool, headroom_fits: bool) -> bool {
    fallback || headroom_fits
}

/// Percent KV free from the llama.cpp gauge, when an engine has no `/cache`.
/// Re-exported so the fallback path reads one helper.
pub fn kv_free_pct(body: &str) -> Option<u8> {
    parse_kv_free_pct(body)
}

/// The warm estimator for one engine: the three-condition rules plus the
/// continuous calibration and the assumption warnings.
#[derive(Clone, Debug)]
pub struct WarmCalibration {
    /// Conversations the estimate currently believes are warm.
    assumed: usize,
    /// The measured ceiling, `min(W_pool, W_entries)`; 0 until known.
    measured_max: usize,
    /// Scores collected since the last move.
    scored: u32,
    /// Correct scores since the last move.
    correct: u32,
    /// Consecutive correct scores (the grow-back streak).
    streak: u32,
    /// How many times capacity has been shrunk.
    shrinks: u32,
    /// Warm guesses scored so far.
    warm_guesses: u32,
    /// Warm guesses that came true.
    warm_hits: u32,
    /// `cache_n` observations that landed on a prefill-chunk multiple.
    chunk_hits: u32,
    /// Consecutive chunk-multiple misses of the previous prompt end.
    chunk_streak: u32,
    /// Streak of correct guesses that grows capacity back
    /// (`warm_calib_streak`).
    calib_streak: u32,
}

impl WarmCalibration {
    /// Start from `assumed` conversations (usually the measured ceiling).
    pub fn new(settings: &SchedulerSettings, assumed: usize, measured_max: usize) -> Self {
        WarmCalibration {
            assumed: assumed.max(1),
            measured_max: measured_max.max(1),
            scored: 0,
            correct: 0,
            streak: 0,
            shrinks: 0,
            warm_guesses: 0,
            warm_hits: 0,
            chunk_hits: 0,
            chunk_streak: 0,
            calib_streak: settings.warm_calib_streak.max(1),
        }
    }

    /// Record the measured `min(W_pool, W_entries)`. Capacity never exceeds it
    /// and follows it both ways, keeping the distance the misses put between
    /// them: a ceiling that dips and recovers does not undo a shrink.
    pub fn set_measured_max(&mut self, measured_max: usize) {
        let below = self.measured_max.saturating_sub(self.assumed);
        self.measured_max = measured_max.max(1);
        self.assumed = self.measured_max.saturating_sub(below).max(1);
    }

    /// The capacity the warm estimate should use.
    pub fn capacity(&self) -> usize {
        self.assumed
    }

    /// How many times capacity has been shrunk.
    pub fn shrinks(&self) -> u32 {
        self.shrinks
    }

    /// Guess accuracy so far, `None` until anything has been scored.
    pub fn accuracy(&self) -> Option<f64> {
        if self.warm_guesses == 0 {
            return None;
        }
        Some(self.warm_hits as f64 / self.warm_guesses as f64)
    }

    /// Score a guess against what the next request actually did, and move the
    /// assumed capacity one conversation at a time toward the target accuracy.
    ///
    /// `guessed_warm` is what the scheduler believed; `actual_hit` is whether
    /// the engine really served the prompt from cache. Only a WARM guess that
    /// missed says the capacity is too large; a cold guess that hit says the
    /// opposite, so it never counts toward a shrink.
    pub fn score(&mut self, guessed_warm: bool, actual_hit: bool) {
        if !guessed_warm && actual_hit {
            return;
        }
        let correct = guessed_warm == actual_hit;
        if guessed_warm {
            self.warm_guesses += 1;
            if actual_hit {
                self.warm_hits += 1;
            }
        }
        self.scored += 1;
        if correct {
            self.correct += 1;
            self.streak += 1;
        } else {
            self.streak = 0;
        }

        if self.scored >= CALIB_MIN_SAMPLES {
            let accuracy = self.correct as f64 / self.scored as f64;
            if accuracy < WARM_TARGET_ACCURACY && self.assumed > 1 {
                // Misses above the target: shrink one conversation, start the
                // window again so the shrink gets judged on fresh traffic.
                self.assumed -= 1;
                self.shrinks += 1;
                self.reset_window();
                return;
            }
            if self.streak >= self.calib_streak && self.assumed < self.measured_max {
                // A full streak of correct guesses: grow back one conversation,
                // never past the measured ceiling.
                self.assumed += 1;
                self.reset_window();
            }
        }
    }

    fn reset_window(&mut self) {
        self.scored = 0;
        self.correct = 0;
        self.streak = 0;
    }

    /// Record one `cache_n` observation. A hit that lands on a multiple of the
    /// prefill chunk instead of the previous prompt's end is the symptom of
    /// `HALOGEN_PROMPT_CACHE` not being 2 (the engine saved at a chunk boundary,
    /// not at the end of the last request).
    pub fn note_cache_n(&mut self, cache_n: u64, prev_prompt_end: u64) {
        if cache_n == 0 || cache_n == prev_prompt_end {
            self.chunk_streak = 0;
            return;
        }
        if cache_n.is_multiple_of(PREFILL_CHUNK_TOKENS) {
            self.chunk_hits += 1;
            self.chunk_streak += 1;
        } else {
            self.chunk_streak = 0;
        }
    }

    /// How many chunk-boundary hits have been seen.
    pub fn chunk_boundary_hits(&self) -> u32 {
        self.chunk_hits
    }

    /// The assumption warnings the engine card should show, given whether the
    /// engine has halogen telemetry at all.
    pub fn warnings(&self) -> Vec<AssumptionWarning> {
        let mut out = Vec::new();
        if self.chunk_streak >= PROMPT_CACHE_SYMPTOM_REPEATS {
            out.push(AssumptionWarning::PromptCacheMismatch);
        }
        if self.shrinks >= EVICT_RULE_SYMPTOM_SHRINKS
            && self.accuracy().is_some_and(|a| a < WARM_TARGET_ACCURACY)
        {
            out.push(AssumptionWarning::CacheEvictMismatch);
        }
        out
    }
}

/// The fallback estimator for an engine with no halogen telemetry: KV rules
/// pass, warmth comes from the cache model and timing alone.
#[derive(Clone, Copy, Debug)]
pub struct Fallback {
    /// Slot count from config, else 1.
    pub slots: usize,
}

impl Fallback {
    /// A fallback engine with `configured` slots (0 or none means 1).
    pub fn new(configured: Option<u32>) -> Self {
        Fallback {
            slots: fallback_slots(configured),
        }
    }

    /// The KV rule always passes in fallback mode.
    pub fn kv_rule(&self) -> bool {
        true
    }
}

impl WarmEstimate for Fallback {
    /// Fallback warmth: conditions 1 and 2 only. The engine told us nothing
    /// about its cache, so the halogen cross-check is skipped along with the
    /// KV rules, and warmth rests on the timing evidence the caller measured.
    fn estimate(&self, ev: &WarmEvidence) -> WarmGuess {
        warm_all_hold(&WarmEvidence {
            evicted: None,
            ..*ev
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings() -> SchedulerSettings {
        SchedulerSettings::default()
    }

    fn ev(last_hit: bool, served_since: usize, capacity: usize, evicted: Option<EvictedCheck>) -> WarmEvidence {
        WarmEvidence {
            last_request_hit: last_hit,
            served_since,
            assumed_capacity: capacity,
            evicted,
        }
    }

    #[test]
    fn estimate() {
        // All three conditions hold → warm.
        let all_ok = ev(true, 1, 4, Some(EvictedCheck {
            evicted_grew: false,
            rank: Some(1),
            warm_regions: 4,
            model_len: 4,
        }));
        assert_eq!(
            Rules.estimate(&all_ok),
            WarmGuess {
                warmth: Warmth::Warm,
                failed: None
            }
        );

        // Condition 1: the last request ended with a miss → cold.
        assert_eq!(
            Rules.estimate(&ev(false, 0, 4, None)).failed,
            Some("no_last_hit")
        );
        // Condition 2: the sessions served since then, plus this one, no longer
        // fit the assumed capacity.
        assert_eq!(
            Rules.estimate(&ev(true, 4, 4, None)).failed,
            Some("capacity"),
            "4 served + this one > 4 assumed"
        );
        assert_eq!(Rules.estimate(&ev(true, 3, 4, None)).warmth, Warmth::Warm);

        // Condition 3: evicted growth leaves it warm only inside the window.
        let in_window = EvictedCheck {
            evicted_grew: true,
            rank: Some(1),
            warm_regions: 3,
            model_len: 5,
        };
        assert!(in_window.passes(), "rank 1 of a 3-region window is warm");
        assert_eq!(Rules.estimate(&ev(true, 0, 4, Some(in_window))).warmth, Warmth::Warm);
        let past_window = EvictedCheck {
            evicted_grew: true,
            rank: Some(3),
            warm_regions: 3,
            model_len: 5,
        };
        assert!(!past_window.passes(), "older than the counted regions is cold");
        assert_eq!(
            Rules.estimate(&ev(true, 0, 4, Some(past_window))).failed,
            Some("evicted")
        );
        // Not in the model at all → cold.
        let gone = EvictedCheck {
            evicted_grew: true,
            rank: None,
            warm_regions: 3,
            model_len: 5,
        };
        assert!(!gone.passes());
        // Nothing evicted since its turn: the rank does not matter.
        assert!(EvictedCheck {
            evicted_grew: false,
            rank: None,
            warm_regions: 0,
            model_len: 0,
        }
        .passes());
    }

    #[test]
    fn calibrate() {
        let s = settings();
        // Start at the measured ceiling of 4 conversations.
        let mut cal = WarmCalibration::new(&s, 4, 4);
        assert_eq!(cal.capacity(), 4);
        assert!(cal.accuracy().is_none());

        // Misses above 10% of requests shrink capacity one conversation at a
        // time: 3 misses in a window of 10 is 70% accuracy.
        for _ in 0..3 {
            cal.score(true, false);
        }
        for _ in 3..CALIB_MIN_SAMPLES {
            cal.score(true, true);
        }
        assert_eq!(cal.capacity(), 3, "one conversation off after a bad window");
        assert_eq!(cal.shrinks(), 1);
        assert!(cal.warnings().is_empty(), "one shrink is not a misfit yet");

        // Keep missing and it walks down to one context and stops there.
        for _ in 0..4 {
            for i in 0..CALIB_MIN_SAMPLES {
                cal.score(true, i == 0);
            }
        }
        assert_eq!(cal.capacity(), 1, "never below one context");

        // Grow back: a full warm_calib_streak of correct guesses adds one back,
        // and never past the measured min(W_pool, W_entries).
        let mut cal = WarmCalibration::new(&s, 2, 4);
        for _ in 0..s.warm_calib_streak {
            cal.score(false, false);
        }
        assert_eq!(cal.capacity(), 3, "one conversation back after the streak");
        for _ in 0..(s.warm_calib_streak * 5) {
            cal.score(true, true);
        }
        assert_eq!(cal.capacity(), 4, "capped at the measured ceiling");
        // A measured ceiling that drops pulls the assumption down with it.
        cal.set_measured_max(2);
        assert_eq!(cal.capacity(), 2);
        // A shrink survives a ceiling that moves.
        let mut shrunk = WarmCalibration::new(&s, 5, 6);
        shrunk.set_measured_max(5);
        shrunk.set_measured_max(6);
        assert_eq!(shrunk.capacity(), 5);
        assert!(cal.accuracy().is_some_and(|a| a > 0.0));

    }

    #[test]
    fn assumptions() {
        let s = settings();
        // HALOGEN_PROMPT_CACHE ≠ 2: hits repeatedly land on prefill-chunk
        // multiples instead of the previous prompt's end.
        let mut cal = WarmCalibration::new(&s, 4, 4);
        assert!(!cal
            .warnings()
            .contains(&AssumptionWarning::PromptCacheMismatch));
        for i in 1..=PROMPT_CACHE_SYMPTOM_REPEATS {
            cal.note_cache_n(PREFILL_CHUNK_TOKENS * i as u64, 12_345);
        }
        assert_eq!(cal.chunk_boundary_hits(), PROMPT_CACHE_SYMPTOM_REPEATS);
        assert!(cal
            .warnings()
            .contains(&AssumptionWarning::PromptCacheMismatch));
        assert_eq!(
            AssumptionWarning::PromptCacheMismatch
                .message()
                .split_whitespace()
                .next(),
            Some("HALOGEN_PROMPT_CACHE")
        );
        // A hit that ends where the previous prompt ended clears the symptom.
        let mut cal = WarmCalibration::new(&s, 4, 4);
        for i in 1..=PROMPT_CACHE_SYMPTOM_REPEATS {
            cal.note_cache_n(PREFILL_CHUNK_TOKENS * i as u64, 12_345);
        }
        cal.note_cache_n(12_345, 12_345);
        assert!(!cal
            .warnings()
            .contains(&AssumptionWarning::PromptCacheMismatch));
        // A hit that lands off the chunk grid is not the symptom either.
        let mut cal = WarmCalibration::new(&s, 4, 4);
        for _ in 0..5 {
            cal.note_cache_n(12_000, 9_000);
        }
        assert_eq!(cal.chunk_boundary_hits(), 0);

        // HALOGEN_CACHE_EVICT ≠ 2: accuracy stays below target after repeated
        // shrinks.
        let mut cal = WarmCalibration::new(&s, 4, 4);
        for round in 0..(EVICT_RULE_SYMPTOM_SHRINKS + 1) {
            for i in 0..CALIB_MIN_SAMPLES {
                // Mostly misses: accuracy well under 90% every window.
                cal.score(true, i == 0 && round % 2 == 0);
            }
        }
        assert!(cal.shrinks() >= EVICT_RULE_SYMPTOM_SHRINKS);
        assert!(cal.accuracy().unwrap() < WARM_TARGET_ACCURACY);
        assert!(cal
            .warnings()
            .contains(&AssumptionWarning::CacheEvictMismatch));
        assert_eq!(
            AssumptionWarning::CacheEvictMismatch
                .message()
                .split_whitespace()
                .next(),
            Some("HALOGEN_CACHE_EVICT")
        );

        // The fallback warning is what an engine without /cache shows.
        assert!(AssumptionWarning::NoCacheEndpoint.message().contains("/cache"));
    }

    #[test]
    fn fallback() {
        let s = settings();
        // Slot count: config else one.
        assert_eq!(fallback_slots(Some(4)), 4);
        assert_eq!(fallback_slots(Some(0)), 1);
        assert_eq!(fallback_slots(None), 1);
        let fb = Fallback::new(Some(2));
        assert_eq!(fb.slots, 2);
        assert!(fb.kv_rule(), "the KV rule is skipped and counts as passing");
        assert!(kv_rule_passes(true, false), "fallback passes even a headroom that does not fit");
        assert!(kv_rule_passes(false, true));
        assert!(!kv_rule_passes(false, false));

        // Warmth from timing evidence alone: a prompt mostly served from cache
        // (fast first token / a big measured hit) is warm.
        // The same belief from the clock: 1k of a 21k prompt prefilled at
        // 1000 tok/s is 1 s to first token; a full prefill is 21 s.
        assert_eq!(
            warm_from_timing(21_000, 1.0, 1000.0).warmth,
            Warmth::Warm,
            "first token far sooner than the prompt needs: cache served it"
        );
        assert_eq!(
            warm_from_timing(21_000, 21.0, 1000.0).warmth,
            Warmth::Cold,
            "the whole prompt had to be prefilled"
        );
        assert_eq!(warm_from_hits(20_000, 21_000).warmth, Warmth::Warm);
        assert_eq!(warm_from_hits(1_000, 21_000).warmth, Warmth::Cold);
        assert_eq!(warm_from_hits(0, 0).failed, Some("no_prompt"));

        // In fallback mode the halogen cross-check is skipped: conditions 1 and
        // 2 alone decide, and KV rules pass.
        let ok = ev(true, 0, 3, None);
        assert_eq!(fb.estimate(&ok).warmth, Warmth::Warm);
        assert_eq!(Rules.estimate(&ok).warmth, Warmth::Warm);
        assert_eq!(
            fb.estimate(&ev(false, 0, 3, None)).failed,
            Some("no_last_hit")
        );
        assert_eq!(
            Fallback::new(None).estimate(&ev(true, 5, 3, None)).failed,
            Some("capacity")
        );
        // Halogen evidence is ignored: an uninstrumented engine never produces
        // any, so the cross-check must not turn it cold.
        assert_eq!(
            fb.estimate(&ev(true, 0, 3, Some(EvictedCheck {
                evicted_grew: true,
                rank: None,
                warm_regions: 0,
                model_len: 0,
            })))
            .warmth,
            Warmth::Warm
        );
        // The KV gauge still reads, so an uninstrumented engine has a number.
        assert_eq!(kv_free_pct("llamacpp:kv_cache_usage 0.5"), Some(50));
        let _ = s.default_run_s;
    }
}
