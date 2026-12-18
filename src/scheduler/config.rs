//! Scheduler settings parse and `scheduler` mode resolution (design D1, D2).
//!
//! [`SchedulerSettings`] holds every tunable parameter of the approved plan's
//! settings table, read from the `settings.scheduler` section of
//! `appconf.yaml`. Invalid values fail config parsing: shapes and enum
//! choices fail at the serde level, and [`SchedulerSettings::validate`]
//! rejects nonsense numbers; `config::load_config` runs both.
//!
//! [`resolve_scheduler`] decides which scheduler actually runs on a backend
//! from its configured [`SchedulerMode`] and the slot probe result (D2).
//!
//! This module is the config scaffolding: the scheduler itself lands in the
//! sibling modules slice by slice.

use serde::de::{self, Deserializer};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::fmt;
use std::str::FromStr;

use crate::config::SchedulerMode;

/// The scheduler actually running on one backend, after
/// [`resolve_scheduler`] folds the configured mode and the probe together.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SchedulerKind {
    /// The lease scheduler; the engine's slots are its capacity.
    Lease,
    /// Today's fair-share scheduler, untouched.
    Fair,
}

/// Decide which scheduler runs on a backend (D2). `lease` and `fair` force
/// their mode whatever the probe found; `auto` (the default) resolves to
/// `lease` once the slot probe reports slots (`BackendStatus::detected_slots`:
/// llama.cpp `/props total_slots`, else halogen `/health slots`) and to
/// `fair` otherwise. A mixed fleet therefore keeps a plain Ollama backend on
/// the old rules with zero config.
pub fn resolve_scheduler(configured: Option<SchedulerMode>, detected_slots: Option<u32>) -> SchedulerKind {
    match configured.unwrap_or_default() {
        SchedulerMode::Lease => SchedulerKind::Lease,
        SchedulerMode::Fair => SchedulerKind::Fair,
        SchedulerMode::Auto => {
            if detected_slots.is_some_and(|n| n > 0) {
                SchedulerKind::Lease
            } else {
                SchedulerKind::Fair
            }
        }
    }
}

/// `settings.scheduler`: every tunable of the lease scheduler, with the
/// default the plan's settings table records. A partial section overrides
/// only what it names; a value outside its sensible range fails config
/// parsing (see [`Self::validate`]).
///
/// ```yaml
/// settings:
///   scheduler:
///     k_same: 5                  # steal factor for an equal-class victim
///     k_high: 2                  # steal factor for a higher-class victim
///     min_steal_s: 30            # never steal a lease younger than this
///     network_grace_s: 15        # grace for a client on the network
///     default_tool_timeout_s: 600
///     retry_place_grace_s: 30    # a retried request keeps its queue place
///     park_grace_s:              # per class; how long a parked lease is held
///       low: 0
///       background: 0
///       normal: 60
///       high: 300
///     top_park_s: 900            # top's reservation after its run
///     evict_immunity_s: 600      # anti-thrash: a fresh lease is not stolen
///     max_evictions_per_10min: 3 # per-engine eviction budget
///     default_short_s: 5         # expected length of a short turn
///     long_threshold_s: 120      # a turn past this counts as long
///     lindy_factor: 1.0          # Lindy growth of an over-long tool wait
///     top_throttle: exclusive    # exclusive | cap:n lower turns beside top
///     top_release_min_s: 10      # min hold of top's slot during a tool wait
///     top_prefill_margin_s: 5    # top prefill margin rule
///     prefill_small_tokens: 2000 # prefills under this bypass the gate
///     low_prefill_max_stall_s: 5
///     background_prefill_max_stall_s: 60
///     prefill_gate_max_wait_s: 120
///     ewma_short_s: 60           # short load-signal window
///     ewma_long_bank: [5, 10, 20, 30, 60]   # minutes
///     tau_range:                 # expected lease lifetime, minutes, per class
///       low: { min: 5, max: 30 }
///       background: { min: 10, max: 60 }
///     default_run_s: 300         # assumed run length with no history
///     kv_margin_floor: { low: 2048, background: 8192 }   # tokens
///     kv_margin_slack: { low: 0.25, background: 0.5 }    # fraction
///     warm_window_s: 1800        # window of the warm estimate's hit ratio
///     warm_calib_streak: 20      # correct guesses that grow capacity back
///     telemetry_poll_s: 2
///     fair_half_life_s: 1800     # lease-seconds fairness decay
///     policy: default            # the priority policy (the only one: default)
///     top_run_bound_s: 7200      # how long a top run may wait before a 429
///     throttle_top_for_ms: 5000  # engine hold for a top request without a slot
///     low_boost_after_s: 14400   # the 4 h starvation boost (since the last
///                                # run started — queue time alone never boosts)
///     queue_max: 8               # yielding run starts queued while overloaded
///     cold_prefill_fill: 1.0     # cold-prefill cap fill factor
///     kv_free_pct_min: 10        # background KV free-% bound
///     kv_margin_pct_low: 20      # low KV free-% bound
///     kv_margin_struct_low: 5    # warm-start reserve bounds, free %
///     kv_margin_struct_bg: 10
///     kv_margin_ctx_low: 10      # cold-start reserve bounds, free %
///     kv_margin_ctx_bg: 20
///     l_target_low_low: 0.5      # load targets as fractions of the slot count
///     l_target_low_bg: 0.25
///     l_target_high_low: 0.25    # the same targets while real work is on
///     l_target_high_bg: 0.25     # the engine
///     l_high_limit_low: 1.0      # hard load caps: above them no rescue
///     l_high_limit_bg: 0.5
///     keepalive_s: 15            # SSE keepalive comments while queued
///     waste_horizon_s: 1800      # how far re-prefill waste is attributed
///     waste_windows: [1, 15, 60] # minutes
///     harness_profiles: []       # see HarnessProfile; the built-in `pi`
///                                # profile is the fallback
/// ```
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SchedulerSettings {
    /// Steal factor for an equal-class victim: stealing must save
    /// `k_same ×` the eviction cost.
    #[serde(default = "d_k_same")]
    pub k_same: u32,
    /// Steal factor for a higher-class victim (lower than `k_same`: the
    /// higher class' own edge is its rank).
    #[serde(default = "d_k_high")]
    pub k_high: u32,
    /// Seconds a lease must be held before it may be stolen at all.
    #[serde(default = "d_min_steal_s")]
    pub min_steal_s: u64,
    /// Seconds of grace for a client that vanished mid-stream (network, not a
    /// tool wait, is the likely reason).
    #[serde(default = "d_network_grace_s")]
    pub network_grace_s: u64,
    /// Tool-wait bound when neither the harness header nor a profile timeout
    /// gives one.
    #[serde(default = "d_default_tool_timeout_s")]
    pub default_tool_timeout_s: u64,
    /// Seconds a retried request keeps its queue place after reconnecting.
    #[serde(default = "d_retry_place_grace_s")]
    pub retry_place_grace_s: u64,
    /// How long each class' parked lease is held for its return.
    #[serde(default)]
    pub park_grace_s: ParkGrace,
    /// Reservation kept for `top` after its run ends, before a lower class
    /// may take the slot.
    #[serde(default = "d_top_park_s")]
    pub top_park_s: u64,
    /// A lease younger than this is never stolen (anti-thrash immunity).
    #[serde(default = "d_evict_immunity_s")]
    pub evict_immunity_s: u64,
    /// Scheduler evictions + steals an engine may spend per 10 min window
    /// (`top` is exempt).
    #[serde(default = "d_max_evictions_per_10min")]
    pub max_evictions_per_10min: u32,
    /// Expected length of a short turn, before history says otherwise.
    #[serde(default = "d_default_short_s")]
    pub default_short_s: u64,
    /// A turn expected past this counts as long for the L_long bank.
    #[serde(default = "d_long_threshold_s")]
    pub long_threshold_s: u64,
    /// Lindy growth: an tool wait already older than its prediction grows by
    /// this factor per elapsed doubling of expectation.
    #[serde(default = "d_lindy_factor")]
    pub lindy_factor: f64,
    /// How much lower-class work runs beside a `top` run.
    #[serde(default)]
    pub top_throttle: TopThrottle,
    /// Shortest time `top` keeps its slot while it waits on a tool.
    #[serde(default = "d_top_release_min_s")]
    pub top_release_min_s: u64,
    /// Margin added to a `top` prefill when deciding a tool-wait release.
    #[serde(default = "d_top_prefill_margin_s")]
    pub top_prefill_margin_s: u64,
    /// A cold prefill under this many tokens is small: it bypasses the gate.
    #[serde(default = "d_prefill_small_tokens")]
    pub prefill_small_tokens: u32,
    /// A `low` prefill may stall the engine at most this long.
    #[serde(default = "d_low_prefill_max_stall_s")]
    pub low_prefill_max_stall_s: u64,
    /// A `background` prefill may stall the engine at most this long.
    #[serde(default = "d_background_prefill_max_stall_s")]
    pub background_prefill_max_stall_s: u64,
    /// Even a gated prefill is forced through after waiting this long.
    #[serde(default = "d_prefill_gate_max_wait_s")]
    pub prefill_gate_max_wait_s: u64,
    /// Window of the short load EWMA, seconds.
    #[serde(default = "d_ewma_short_s")]
    pub ewma_short_s: u64,
    /// The long load bank's windows, minutes.
    #[serde(default = "d_ewma_long_bank")]
    pub ewma_long_bank: Vec<u64>,
    /// Expected lease lifetime per admitted class, minutes.
    #[serde(default)]
    pub tau_range: TauRanges,
    /// Assumed run length when nothing is known about the session.
    #[serde(default = "d_default_run_s")]
    pub default_run_s: u64,
    /// KV headroom floors per class, tokens.
    #[serde(default)]
    pub kv_margin_floor: KvMarginFloor,
    /// KV headroom slack per class, fraction of the victim's expected use.
    #[serde(default)]
    pub kv_margin_slack: KvMarginSlack,
    /// Window of the warm estimate's hit ratio, seconds.
    #[serde(default = "d_warm_window_s")]
    pub warm_window_s: u64,
    /// Consecutive correct guesses that grow a shrunk capacity back.
    #[serde(default = "d_warm_calib_streak")]
    pub warm_calib_streak: u32,
    /// Engine telemetry poll interval, seconds.
    #[serde(default = "d_telemetry_poll_s")]
    pub telemetry_poll_s: u64,
    /// Health-round interval, seconds: how often every backend is probed and
    /// the scheduler re-resolves each engine's mode (and releases the engine
    /// pins of backends that fell offline). Sims shorten it to run fast; the
    /// default keeps the historical 10 s cadence.
    #[serde(default = "d_health_round_s")]
    pub health_round_s: u64,
    /// How long a granted `ACTIVE` lease that produced nothing (no response
    /// head, no first token) may hold its slot before the pass parks it — the
    /// orphan-lease safety net (`lease::expire_stale_runs`). A healthy stream
    /// produces output and is never touched.
    #[serde(default = "d_stale_run_timeout_s")]
    pub stale_run_timeout_s: u64,
    /// Half-life of the lease-seconds fairness decay, seconds.
    #[serde(default = "d_fair_half_life_s")]
    pub fair_half_life_s: u64,
    /// Starvation that earns `low` its one-run boost, seconds, measured since
    /// the session's last run started (never since the request queued).
    #[serde(default = "d_low_boost_after_s")]
    pub low_boost_after_s: u64,
    /// How many yielding run starts may sit queued while the engine is
    /// overloaded before the admission rescue closes.
    #[serde(default = "d_queue_max")]
    pub queue_max: u32,
    /// Cold-prefill cap fill: the largest uncached prompt a cold run start
    /// may bring is `prefill_rate × the class stall bound × cold_prefill_fill`.
    #[serde(default = "d_cold_prefill_fill")]
    pub cold_prefill_fill: f64,
    /// `background` KV bound: the engine free-% it requires (default also
    /// stands in as the `low` bound when `kv_margin_pct_low` is untouched).
    #[serde(default = "d_kv_free_pct_min")]
    pub kv_free_pct_min: f64,
    /// `low` KV bound: the engine free-% it requires.
    #[serde(default = "d_kv_margin_pct_low")]
    pub kv_margin_pct_low: f64,
    /// Warm-start reserve bound, `low`: free % left after the reservation.
    #[serde(default = "d_kv_margin_struct_low")]
    pub kv_margin_struct_low: f64,
    /// Warm-start reserve bound, `background`.
    #[serde(default = "d_kv_margin_struct_bg")]
    pub kv_margin_struct_bg: f64,
    /// Cold-start reserve bound, `low`: free % left after the reservation.
    #[serde(default = "d_kv_margin_ctx_low")]
    pub kv_margin_ctx_low: f64,
    /// Cold-start reserve bound, `background`.
    #[serde(default = "d_kv_margin_ctx_bg")]
    pub kv_margin_ctx_bg: f64,
    /// `low` load target (fraction of slots) on an engine without
    /// non-background work.
    #[serde(default = "d_l_target_low_low")]
    pub l_target_low_low: f64,
    /// `background` load target (fraction of slots) on a quiet engine.
    #[serde(default = "d_l_target_low_bg")]
    pub l_target_low_bg: f64,
    /// `low` load target while the engine has non-background work.
    #[serde(default = "d_l_target_high_low")]
    pub l_target_high_low: f64,
    /// `background` load target while the engine has non-background work.
    #[serde(default = "d_l_target_high_bg")]
    pub l_target_high_bg: f64,
    /// `low` hard load cap (fraction of slots): above it no rescue applies.
    #[serde(default = "d_l_high_limit_low")]
    pub l_high_limit_low: f64,
    /// `background` hard load cap (fraction of slots).
    #[serde(default = "d_l_high_limit_bg")]
    pub l_high_limit_bg: f64,
    /// Which [`crate::scheduler::policy::PriorityPolicy`] decides run priorities.
    /// `default` is the only policy that ships; any other name fails parsing.
    #[serde(default = "d_policy")]
    pub policy: String,
    /// How long a `top` run may wait for a slot before the scheduler answers it
    /// a `429` (its run-duration bound), seconds.
    #[serde(default = "d_top_run_bound_s")]
    pub top_run_bound_s: u64,
    /// How long the engine holds lower work when a `top` request arrives with no
    /// free slot, before it retries the take, milliseconds.
    #[serde(default = "d_throttle_top_for_ms")]
    pub throttle_top_for_ms: u64,
    /// SSE keepalive comment interval while a request waits queued, seconds.
    #[serde(default = "d_keepalive_s")]
    pub keepalive_s: u64,
    /// How far back a re-prefill may be attributed to a stall, seconds.
    #[serde(default = "d_waste_horizon_s")]
    pub waste_horizon_s: u64,
    /// Waste reporting windows, minutes.
    #[serde(default = "d_waste_windows")]
    pub waste_windows: Vec<u64>,
    /// Operator harness profiles; the built-in `pi` profile is the fallback
    /// (see [`pi_profile`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub harness_profiles: Vec<HarnessProfile>,
}

fn d_k_same() -> u32 {
    5
}
fn d_k_high() -> u32 {
    2
}
fn d_min_steal_s() -> u64 {
    30
}
fn d_network_grace_s() -> u64 {
    15
}
fn d_default_tool_timeout_s() -> u64 {
    600
}
fn d_retry_place_grace_s() -> u64 {
    30
}
fn d_top_park_s() -> u64 {
    900
}
fn d_evict_immunity_s() -> u64 {
    600
}
fn d_max_evictions_per_10min() -> u32 {
    3
}
fn d_default_short_s() -> u64 {
    5
}
fn d_long_threshold_s() -> u64 {
    120
}
fn d_lindy_factor() -> f64 {
    1.0
}
fn d_top_release_min_s() -> u64 {
    10
}
fn d_top_prefill_margin_s() -> u64 {
    5
}
fn d_prefill_small_tokens() -> u32 {
    2000
}
fn d_low_prefill_max_stall_s() -> u64 {
    5
}
fn d_background_prefill_max_stall_s() -> u64 {
    60
}
fn d_prefill_gate_max_wait_s() -> u64 {
    120
}
fn d_ewma_short_s() -> u64 {
    60
}
fn d_ewma_long_bank() -> Vec<u64> {
    vec![5, 10, 20, 30, 60]
}
fn d_default_run_s() -> u64 {
    300
}
fn d_warm_window_s() -> u64 {
    1800
}
fn d_warm_calib_streak() -> u32 {
    20
}
fn d_telemetry_poll_s() -> u64 {
    2
}
fn d_health_round_s() -> u64 {
    10
}
fn d_stale_run_timeout_s() -> u64 {
    600
}
fn d_fair_half_life_s() -> u64 {
    1800
}
fn d_low_boost_after_s() -> u64 {
    14_400
}
fn d_queue_max() -> u32 {
    8
}
fn d_cold_prefill_fill() -> f64 {
    1.0
}
fn d_kv_free_pct_min() -> f64 {
    10.0
}
fn d_kv_margin_pct_low() -> f64 {
    20.0
}
fn d_kv_margin_struct_low() -> f64 {
    5.0
}
fn d_kv_margin_struct_bg() -> f64 {
    10.0
}
fn d_kv_margin_ctx_low() -> f64 {
    10.0
}
fn d_kv_margin_ctx_bg() -> f64 {
    20.0
}
fn d_l_target_low_low() -> f64 {
    0.5
}
fn d_l_target_low_bg() -> f64 {
    0.25
}
fn d_l_target_high_low() -> f64 {
    0.25
}
fn d_l_target_high_bg() -> f64 {
    0.25
}
fn d_l_high_limit_low() -> f64 {
    1.0
}
fn d_l_high_limit_bg() -> f64 {
    0.5
}
fn d_policy() -> String {
    "default".to_string()
}
fn d_top_run_bound_s() -> u64 {
    7200
}
fn d_throttle_top_for_ms() -> u64 {
    5000
}
fn d_keepalive_s() -> u64 {
    15
}
fn d_waste_horizon_s() -> u64 {
    1800
}
fn d_waste_windows() -> Vec<u64> {
    vec![1, 15, 60]
}

impl Default for SchedulerSettings {
    fn default() -> Self {
        Self {
            k_same: d_k_same(),
            k_high: d_k_high(),
            min_steal_s: d_min_steal_s(),
            network_grace_s: d_network_grace_s(),
            default_tool_timeout_s: d_default_tool_timeout_s(),
            retry_place_grace_s: d_retry_place_grace_s(),
            park_grace_s: ParkGrace::default(),
            top_park_s: d_top_park_s(),
            evict_immunity_s: d_evict_immunity_s(),
            max_evictions_per_10min: d_max_evictions_per_10min(),
            default_short_s: d_default_short_s(),
            long_threshold_s: d_long_threshold_s(),
            lindy_factor: d_lindy_factor(),
            top_throttle: TopThrottle::default(),
            top_release_min_s: d_top_release_min_s(),
            top_prefill_margin_s: d_top_prefill_margin_s(),
            prefill_small_tokens: d_prefill_small_tokens(),
            low_prefill_max_stall_s: d_low_prefill_max_stall_s(),
            background_prefill_max_stall_s: d_background_prefill_max_stall_s(),
            prefill_gate_max_wait_s: d_prefill_gate_max_wait_s(),
            ewma_short_s: d_ewma_short_s(),
            ewma_long_bank: d_ewma_long_bank(),
            tau_range: TauRanges::default(),
            default_run_s: d_default_run_s(),
            kv_margin_floor: KvMarginFloor::default(),
            kv_margin_slack: KvMarginSlack::default(),
            warm_window_s: d_warm_window_s(),
            warm_calib_streak: d_warm_calib_streak(),
            telemetry_poll_s: d_telemetry_poll_s(),
            health_round_s: d_health_round_s(),
            stale_run_timeout_s: d_stale_run_timeout_s(),
            fair_half_life_s: d_fair_half_life_s(),
            low_boost_after_s: d_low_boost_after_s(),
            queue_max: d_queue_max(),
            cold_prefill_fill: d_cold_prefill_fill(),
            kv_free_pct_min: d_kv_free_pct_min(),
            kv_margin_pct_low: d_kv_margin_pct_low(),
            kv_margin_struct_low: d_kv_margin_struct_low(),
            kv_margin_struct_bg: d_kv_margin_struct_bg(),
            kv_margin_ctx_low: d_kv_margin_ctx_low(),
            kv_margin_ctx_bg: d_kv_margin_ctx_bg(),
            l_target_low_low: d_l_target_low_low(),
            l_target_low_bg: d_l_target_low_bg(),
            l_target_high_low: d_l_target_high_low(),
            l_target_high_bg: d_l_target_high_bg(),
            l_high_limit_low: d_l_high_limit_low(),
            l_high_limit_bg: d_l_high_limit_bg(),
            policy: d_policy(),
            top_run_bound_s: d_top_run_bound_s(),
            throttle_top_for_ms: d_throttle_top_for_ms(),
            keepalive_s: d_keepalive_s(),
            waste_horizon_s: d_waste_horizon_s(),
            waste_windows: d_waste_windows(),
            harness_profiles: Vec::new(),
        }
    }
}

fn positive(v: u64, what: &str) -> Result<(), String> {
    if v == 0 {
        return Err(format!("{what} must be at least 1"));
    }
    Ok(())
}

fn ratio(v: f64, what: &str) -> Result<(), String> {
    if (0.0..=1.0).contains(&v) {
        Ok(())
    } else {
        Err(format!("{what} is a fraction between 0 and 1"))
    }
}

fn minutes(v: u64, what: &str) -> Result<(), String> {
    if (1..=1440).contains(&v) {
        Ok(())
    } else {
        Err(format!("{what} is between 1 and 1440 minutes"))
    }
}

impl SchedulerSettings {
    /// Values that would make the scheduler misbehave rather than tune it.
    /// Returns the first violation; `load_config` turns it into a config
    /// parse failure, and `Settings::validate` re-checks merged layers.
    pub fn validate(&self) -> Result<(), String> {
        positive(self.k_same as u64, "scheduler.k_same")?;
        positive(self.k_high as u64, "scheduler.k_high")?;
        positive(self.default_tool_timeout_s, "scheduler.default_tool_timeout_s")?;
        positive(self.default_short_s, "scheduler.default_short_s")?;
        positive(self.long_threshold_s, "scheduler.long_threshold_s")?;
        positive(self.prefill_small_tokens as u64, "scheduler.prefill_small_tokens")?;
        positive(self.ewma_short_s, "scheduler.ewma_short_s")?;
        positive(self.default_run_s, "scheduler.default_run_s")?;
        positive(self.warm_window_s, "scheduler.warm_window_s")?;
        positive(self.warm_calib_streak as u64, "scheduler.warm_calib_streak")?;
        positive(self.telemetry_poll_s, "scheduler.telemetry_poll_s")?;
        positive(self.fair_half_life_s, "scheduler.fair_half_life_s")?;
        positive(self.low_boost_after_s, "scheduler.low_boost_after_s")?;
        positive(self.queue_max as u64, "scheduler.queue_max")?;
        if !(0.1..=2.0).contains(&self.cold_prefill_fill) {
            return Err("scheduler.cold_prefill_fill is between 0.1 and 2".into());
        }
        for (what, v) in [
            ("kv_free_pct_min", self.kv_free_pct_min),
            ("kv_margin_pct_low", self.kv_margin_pct_low),
            ("kv_margin_struct_low", self.kv_margin_struct_low),
            ("kv_margin_struct_bg", self.kv_margin_struct_bg),
            ("kv_margin_ctx_low", self.kv_margin_ctx_low),
            ("kv_margin_ctx_bg", self.kv_margin_ctx_bg),
        ] {
            if !(0.0..=100.0).contains(&v) {
                return Err(format!("scheduler.{what} is a percent between 0 and 100"));
            }
        }
        for (what, v) in [
            ("l_target_low_low", self.l_target_low_low),
            ("l_target_low_bg", self.l_target_low_bg),
            ("l_target_high_low", self.l_target_high_low),
            ("l_target_high_bg", self.l_target_high_bg),
            ("l_high_limit_low", self.l_high_limit_low),
            ("l_high_limit_bg", self.l_high_limit_bg),
        ] {
            ratio(v, &format!("scheduler.{what}"))?;
        }
        positive(self.top_run_bound_s, "scheduler.top_run_bound_s")?;
        positive(self.throttle_top_for_ms, "scheduler.throttle_top_for_ms")?;
        // The only policy that exists; an unknown name is a configuration error.
        crate::scheduler::policy::policy_by_name(&self.policy, self)?;
        positive(self.keepalive_s, "scheduler.keepalive_s")?;
        positive(self.waste_horizon_s, "scheduler.waste_horizon_s")?;
        if !(0.0..=10.0).contains(&self.lindy_factor) {
            return Err("scheduler.lindy_factor is between 0 and 10".into());
        }
        let day = 86_400;
        if self.park_grace_s.low > day
            || self.park_grace_s.background > day
            || self.park_grace_s.normal > day
            || self.park_grace_s.high > day
        {
            return Err("scheduler.park_grace_s values are at most a day (86400 s)".into());
        }
        if self.ewma_long_bank.is_empty() {
            return Err("scheduler.ewma_long_bank names at least one window".into());
        }
        for w in &self.ewma_long_bank {
            minutes(*w, "scheduler.ewma_long_bank entry")?;
        }
        if self.waste_windows.is_empty() {
            return Err("scheduler.waste_windows names at least one window".into());
        }
        for w in &self.waste_windows {
            minutes(*w, "scheduler.waste_windows entry")?;
        }
        for (name, r) in [
            ("low", &self.tau_range.low),
            ("background", &self.tau_range.background),
        ] {
            minutes(r.min, &format!("scheduler.tau_range.{name}.min"))?;
            minutes(r.max, &format!("scheduler.tau_range.{name}.max"))?;
            if r.min > r.max {
                return Err(format!("scheduler.tau_range.{name}.min is above .max"));
            }
        }
        ratio(self.kv_margin_slack.low, "scheduler.kv_margin_slack.low")?;
        ratio(
            self.kv_margin_slack.background,
            "scheduler.kv_margin_slack.background",
        )?;
        for p in &self.harness_profiles {
            if p.name.trim().is_empty() || p.name == "pi" {
                return Err(
                    "scheduler.harness_profiles names are non-blank and not `pi` (built in)"
                        .into(),
                );
            }
            if p.match_label.is_none() && p.match_user_agent.is_none() {
                return Err(format!(
                    "harness profile '{}' needs match_label or match_user_agent to match on",
                    p.name
                ));
            }
            positive(p.keepalive_s, &format!("profile {}/keepalive_s", p.name))?;
            positive(p.max_hold_s, &format!("profile {}/max_hold_s", p.name))?;
            positive(
                p.retry_backoff_s,
                &format!("profile {}/retry_backoff_s", p.name),
            )?;
            if p.retries > 10 {
                return Err(format!("harness profile '{}' retries is at most 10", p.name));
            }
            if let Some(t) = p.default_tool_timeout_s {
                positive(t, &format!("profile {}/default_tool_timeout_s", p.name))?;
            }
        }
        Ok(())
    }
}

/// `park_grace_s`: how long a parked lease is held for its return, per class.
/// `low` and `background` park without grace; `top` uses `top_park_s`.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct ParkGrace {
    #[serde(default = "d_park_low")]
    pub low: u64,
    #[serde(default = "d_park_background")]
    pub background: u64,
    #[serde(default = "d_park_normal")]
    pub normal: u64,
    #[serde(default = "d_park_high")]
    pub high: u64,
}

fn d_park_low() -> u64 {
    0
}
fn d_park_background() -> u64 {
    0
}
fn d_park_normal() -> u64 {
    60
}
fn d_park_high() -> u64 {
    300
}

impl Default for ParkGrace {
    fn default() -> Self {
        Self {
            low: d_park_low(),
            background: d_park_background(),
            normal: d_park_normal(),
            high: d_park_high(),
        }
    }
}

/// One τ window: the expected lease lifetime range for an admitted class.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct TauRange {
    #[serde(default = "d_tau_low_min")]
    pub min: u64,
    #[serde(default = "d_tau_low_max")]
    pub max: u64,
}

fn d_tau_low_min() -> u64 {
    5
}
fn d_tau_low_max() -> u64 {
    30
}

impl Default for TauRange {
    fn default() -> Self {
        Self {
            min: d_tau_low_min(),
            max: d_tau_low_max(),
        }
    }
}

/// `tau_range`: τ bounds per admitted class, minutes.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct TauRanges {
    /// min 5–30 min.
    #[serde(default)]
    pub low: TauRange,
    /// min 10–60 min.
    #[serde(default = "tau_range_background")]
    pub background: TauRange,
}

fn tau_range_background() -> TauRange {
    TauRange { min: 10, max: 60 }
}

impl Default for TauRanges {
    fn default() -> Self {
        Self {
            low: TauRange::default(),
            background: tau_range_background(),
        }
    }
}

/// `kv_margin_floor`: headroom tokens per class.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct KvMarginFloor {
    #[serde(default = "d_floor_low")]
    pub low: u32,
    #[serde(default = "d_floor_background")]
    pub background: u32,
}

fn d_floor_low() -> u32 {
    2048
}
fn d_floor_background() -> u32 {
    8192
}

impl Default for KvMarginFloor {
    fn default() -> Self {
        Self {
            low: d_floor_low(),
            background: d_floor_background(),
        }
    }
}

/// `kv_margin_slack`: headroom slack fraction of a victim's expected use,
/// per class.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct KvMarginSlack {
    #[serde(default = "d_slack_low")]
    pub low: f64,
    #[serde(default = "d_slack_background")]
    pub background: f64,
}

fn d_slack_low() -> f64 {
    0.25
}
fn d_slack_background() -> f64 {
    0.5
}

impl Default for KvMarginSlack {
    fn default() -> Self {
        Self {
            low: d_slack_low(),
            background: d_slack_background(),
        }
    }
}

/// `top_throttle`: how much lower-class work runs beside a `top` run.
/// Written `exclusive`, or `cap:n` to allow at most `n` lower leases.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum TopThrottle {
    /// No lower-class turn starts while a `top` run holds the engine.
    #[default]
    Exclusive,
    /// At most this many lower-class leases at once beside top.
    Cap(u32),
}

impl FromStr for TopThrottle {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let s = s.trim().to_ascii_lowercase();
        if s == "exclusive" {
            return Ok(TopThrottle::Exclusive);
        }
        if let Some(n) = s.strip_prefix("cap:") {
            let n: u32 = n.trim().parse().map_err(|_| format!("top_throttle cap needs a number: '{s}'"))?;
            if n >= 1 {
                return Ok(TopThrottle::Cap(n));
            }
            return Err(format!("top_throttle cap:n needs n >= 1: '{s}'"));
        }
        Err(format!("top_throttle is 'exclusive' or 'cap:n': '{s}'"))
    }
}

impl fmt::Display for TopThrottle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TopThrottle::Exclusive => f.write_str("exclusive"),
            TopThrottle::Cap(n) => write!(f, "cap:{n}"),
        }
    }
}

impl<'de> Deserialize<'de> for TopThrottle {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        s.parse().map_err(de::Error::custom)
    }
}

impl Serialize for TopThrottle {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.to_string())
    }
}

/// How a harness receives a queued request. `stream_aware` (the pi default):
/// streaming requests get the 200 header early and SSE keepalive comments
/// while they wait; non-streaming ones get nothing until dispatch, and a
/// `429` if the hold gives up.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HoldMode {
    /// Answer the 200 header at once and hold the stream open with keepalive
    /// comments.
    EarlyHeaders,
    /// Answer nothing while queued; `429 + Retry-After` if the hold gives up.
    LateHeaders,
    /// Early headers for a streaming request, late headers otherwise
    /// (default; what the pi harness needs).
    #[default]
    StreamAware,
}

impl HoldMode {
    /// The mode decided for one request: `StreamAware` resolves by whether
    /// the request streams.
    pub fn resolve(self, streaming: bool) -> HoldMode {
        match self {
            HoldMode::StreamAware => {
                if streaming {
                    HoldMode::EarlyHeaders
                } else {
                    HoldMode::LateHeaders
                }
            }
            m => m,
        }
    }
}

/// One harness profile: how a matched harness waits in the queue, and what
/// it retries. Matched to a request by tenant label or `User-Agent`; the
/// first matching profile wins, and the built-in `pi` profile is the
/// fallback ([`pi_profile`]).
///
/// ```yaml
/// settings:
///   scheduler:
///     harness_profiles:
///       - name: ci-bot                 # label for the profile itself
///         match_user_agent: "cibot/1"  # User-Agent substring (case-insensitive)
///         match_label: ci              # or the tenant label, exact
///         max_hold_s: 60
///         hold_mode: late_headers      # early_headers | late_headers | stream_aware
///         keepalive_s: 15
///         retries: 3
///         retry_backoff_s: 2
///         provider_retries: false
///         default_tool_timeout_s: 120  # overrides the global default for this harness
/// ```
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HarnessProfile {
    /// Profile name, shown in the UI and logs.
    pub name: String,
    /// Tenant label this profile matches (exact, case-insensitive).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub match_label: Option<String>,
    /// `User-Agent` substring this profile matches (case-insensitive).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub match_user_agent: Option<String>,
    /// How a queued request from this harness is answered.
    #[serde(default)]
    pub hold_mode: HoldMode,
    /// SSE keepalive comment interval while queued, seconds.
    #[serde(default = "d_profile_keepalive_s")]
    pub keepalive_s: u64,
    /// Longest the proxy holds a queued request for this harness, seconds;
    /// past it a late-headers request is answered `429`.
    #[serde(default = "d_profile_max_hold_s")]
    pub max_hold_s: u64,
    /// Agent-level retries the harness is told it may make.
    #[serde(default = "d_profile_retries")]
    pub retries: u32,
    /// First retry backoff; later retries double from it, seconds.
    #[serde(default = "d_profile_retry_backoff_s")]
    pub retry_backoff_s: u64,
    /// Whether the provider (the proxy) retries on this harness's behalf.
    /// Off: the harness owns retries.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub provider_retries: bool,
    /// Tool-wait bound for this harness, overriding the global
    /// `default_tool_timeout_s`. Absent: the global applies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_tool_timeout_s: Option<u64>,
}

fn d_profile_keepalive_s() -> u64 {
    15
}
fn d_profile_max_hold_s() -> u64 {
    270
}
fn d_profile_retries() -> u32 {
    3
}
fn d_profile_retry_backoff_s() -> u64 {
    2
}

impl HarnessProfile {
    /// True when this profile claims the request: the tenant label matches
    /// exactly (case-insensitive), or the `User-Agent` contains the profile's
    /// substring (case-insensitive).
    pub fn matches(&self, tenant_label: Option<&str>, user_agent: Option<&str>) -> bool {
        let label_hit = match (tenant_label, &self.match_label) {
            (Some(l), Some(m)) => l.eq_ignore_ascii_case(m),
            _ => false,
        };
        let ua_hit = match (user_agent, &self.match_user_agent) {
            (Some(ua), Some(m)) => ua.to_ascii_lowercase().contains(&m.to_ascii_lowercase()),
            _ => false,
        };
        label_hit || ua_hit
    }
}

/// The built-in `pi` profile: the fallback for every unmatched request —
/// streaming requests wait with early headers and keepalive comments, the
/// rest with late headers; 15 s keepalive, 270 s max hold, 3 agent-level
/// retries with backoff from 2 s, provider-level retries off, and no
/// tool-timeout override (the global setting applies).
pub fn pi_profile() -> HarnessProfile {
    HarnessProfile {
        name: "pi".into(),
        match_label: Some("pi".into()),
        match_user_agent: Some("pi".into()),
        hold_mode: HoldMode::StreamAware,
        keepalive_s: d_profile_keepalive_s(),
        max_hold_s: d_profile_max_hold_s(),
        retries: d_profile_retries(),
        retry_backoff_s: d_profile_retry_backoff_s(),
        provider_retries: false,
        default_tool_timeout_s: None,
    }
}

/// The profile that governs a request: the first operator profile that
/// matches, else the built-in `pi` profile.
pub fn resolve_profile<'a>(
    profiles: &'a [HarnessProfile],
    tenant_label: Option<&str>,
    user_agent: Option<&str>,
) -> Cow<'a, HarnessProfile> {
    profiles
        .iter()
        .find(|p| p.matches(tenant_label, user_agent))
        .map(Cow::Borrowed)
        .unwrap_or_else(|| Cow::Owned(pi_profile()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::load_config;

    /// Parse a config from a scratch file under the OS temp dir.
    fn parse(yaml: &str, name: &str) -> Result<crate::config::AppConfig, String> {
        let path = std::env::temp_dir().join(name);
        std::fs::write(&path, yaml).unwrap();
        load_config(path.to_str().unwrap())
    }

    fn sched(yaml: &str, name: &str) -> SchedulerSettings {
        parse(yaml, name)
            .expect("parses")
            .settings
            .scheduler
            .expect("scheduler section")
    }

    /// D2 mode resolution: auto follows the slot probe, lease/fair force.
    #[test]
    fn mode() {
        // auto (absent key = auto): lease once the probe reports slots.
        assert_eq!(resolve_scheduler(None, Some(4)), SchedulerKind::Lease);
        assert_eq!(
            resolve_scheduler(Some(SchedulerMode::Auto), Some(4)),
            SchedulerKind::Lease
        );
        // auto with no probe result (Ollama): fair.
        assert_eq!(resolve_scheduler(None, None), SchedulerKind::Fair);
        assert_eq!(
            resolve_scheduler(Some(SchedulerMode::Auto), None),
            SchedulerKind::Fair
        );
        // lease and fair force regardless of the probe.
        assert_eq!(
            resolve_scheduler(Some(SchedulerMode::Lease), None),
            SchedulerKind::Lease
        );
        assert_eq!(
            resolve_scheduler(Some(SchedulerMode::Fair), Some(8)),
            SchedulerKind::Fair
        );

        // Both backend entry forms parse the key; a bare URL keeps auto (None).
        let cfg = parse(
            r#"
backends:
  - http://127.0.0.1:11434
  - url: http://127.0.0.1:8080
    scheduler: lease
  - url: http://127.0.0.1:8081
    scheduler: fair
"#,
            "llmherd_sched_mode.yaml",
        )
        .unwrap();
        assert_eq!(cfg.backends[0].scheduler, None);
        assert_eq!(cfg.backends[1].scheduler, Some(SchedulerMode::Lease));
        assert_eq!(cfg.backends[2].scheduler, Some(SchedulerMode::Fair));
        // Unset (auto) is not serialised, so config files round-trip unchanged.
        assert!(!serde_yaml::to_string(&cfg.backends[0])
            .unwrap()
            .contains("scheduler"));

        // A junk mode fails config parsing.
        assert!(parse(
            "backends:\n  - url: http://127.0.0.1:11434\n    scheduler: sometimes\n",
            "llmherd_sched_mode_bad.yaml",
        )
        .is_err());
    }

    /// Every parameter defaults to the plan's settings table; a per-class
    /// override leaves the other classes alone; junk fails parsing.
    #[test]
    fn defaults() {
        // No section at all: settings carry none, and the defaults apply.
        let cfg = parse("backends: []\n", "llmherd_sched_none.yaml").unwrap();
        assert_eq!(cfg.settings.scheduler, None);

        let s = sched("settings:\n  scheduler: {}\n", "llmherd_sched_empty.yaml");
        assert_eq!(s, SchedulerSettings::default());
        assert_eq!((s.k_same, s.k_high), (5, 2));
        assert_eq!((s.min_steal_s, s.network_grace_s), (30, 15));
        assert_eq!((s.default_tool_timeout_s, s.retry_place_grace_s), (600, 30));
        assert_eq!(
            (
                s.park_grace_s.low,
                s.park_grace_s.background,
                s.park_grace_s.normal,
                s.park_grace_s.high
            ),
            (0, 0, 60, 300)
        );
        assert_eq!((s.top_park_s, s.evict_immunity_s, s.max_evictions_per_10min), (900, 600, 3));
        assert_eq!((s.default_short_s, s.long_threshold_s), (5, 120));
        assert_eq!(s.lindy_factor, 1.0);
        assert_eq!(s.top_throttle, TopThrottle::Exclusive);
        assert_eq!((s.top_release_min_s, s.top_prefill_margin_s), (10, 5));
        assert_eq!(s.prefill_small_tokens, 2000);
        assert_eq!((s.low_prefill_max_stall_s, s.background_prefill_max_stall_s), (5, 60));
        assert_eq!(s.prefill_gate_max_wait_s, 120);
        assert_eq!(s.ewma_short_s, 60);
        assert_eq!(s.ewma_long_bank, vec![5u64, 10, 20, 30, 60]);
        assert_eq!(s.tau_range.low, TauRange { min: 5, max: 30 });
        assert_eq!(s.tau_range.background, TauRange { min: 10, max: 60 });
        assert_eq!(s.default_run_s, 300);
        assert_eq!(
            (s.kv_margin_floor.low, s.kv_margin_floor.background),
            (2048, 8192)
        );
        assert_eq!((s.kv_margin_slack.low, s.kv_margin_slack.background), (0.25, 0.5));
        assert_eq!((s.warm_window_s, s.warm_calib_streak), (1800, 20));
        assert_eq!((s.telemetry_poll_s, s.fair_half_life_s), (2, 1800));
        assert_eq!(s.low_boost_after_s, 14_400);
        assert_eq!(s.queue_max, 8);
        assert_eq!(s.cold_prefill_fill, 1.0);
        assert_eq!((s.kv_free_pct_min, s.kv_margin_pct_low), (10.0, 20.0));
        assert_eq!((s.kv_margin_struct_low, s.kv_margin_struct_bg), (5.0, 10.0));
        assert_eq!((s.kv_margin_ctx_low, s.kv_margin_ctx_bg), (10.0, 20.0));
        assert_eq!((s.l_target_low_low, s.l_target_low_bg), (0.5, 0.25));
        assert_eq!((s.l_target_high_low, s.l_target_high_bg), (0.25, 0.25));
        assert_eq!((s.l_high_limit_low, s.l_high_limit_bg), (1.0, 0.5));
        assert_eq!((s.keepalive_s, s.waste_horizon_s), (15, 1800));
        assert_eq!(s.waste_windows, vec![1u64, 15, 60]);
        assert!(s.harness_profiles.is_empty());
        s.validate().expect("the defaults validate");

        // A partial section overrides exactly what it names.
        let s = sched(
            "settings:\n  scheduler:\n    k_same: 4\n    top_throttle: cap:2\n",
            "llmherd_sched_partial.yaml",
        );
        assert_eq!(s.k_same, 4);
        assert_eq!(s.top_throttle, TopThrottle::Cap(2));
        assert_eq!(s.k_high, 2); // untouched

        // Park grace tuned per class: normal 90, the rest keep defaults.
        let s = sched(
            "settings:\n  scheduler:\n    park_grace_s:\n      normal: 90\n",
            "llmherd_sched_park.yaml",
        );
        assert_eq!(s.park_grace_s.normal, 90);
        assert_eq!(s.park_grace_s.high, 300);
        assert_eq!(s.park_grace_s.low, 0);
        assert_eq!(s.park_grace_s.background, 0);

        // Junk fails config parsing: bad enum, bad shape, bad number, a
        // nonsense fraction, a zero where a duration is required.
        for bad in [
            "settings:\n  scheduler:\n    top_throttle: cap:0\n",
            "settings:\n  scheduler:\n    top_throttle: sideways\n",
            "settings:\n  scheduler:\n    park_grace_s: 90\n",
            "settings:\n  scheduler:\n    keepalive_s: zero\n",
            "settings:\n  scheduler:\n    lindy_factor: -1\n",
            "settings:\n  scheduler:\n    kv_margin_slack:\n      low: 2\n",
            "settings:\n  scheduler:\n    telemetry_poll_s: 0\n",
            "settings:\n  scheduler:\n    low_boost_after_s: 0\n",
            "settings:\n  scheduler:\n    kv_margin_pct_low: 120\n",
            "settings:\n  scheduler:\n    l_target_low_low: 2\n",
            "settings:\n  scheduler:\n    waste_windows: []\n",
        ] {
            assert!(
                parse(bad, "llmherd_sched_junk.yaml").is_err(),
                "must fail config parsing: {bad}"
            );
        }
    }

    /// Harness profiles parse and match; the built-in pi profile is the
    /// fallback with its shipped numbers.
    #[test]
    fn profiles() {
        let s = sched(
            r#"
settings:
  scheduler:
    default_tool_timeout_s: 900
    harness_profiles:
      - name: ci-bot
        match_user_agent: "cibot/1"
        max_hold_s: 60
      - name: pi-team
        match_label: pi
        hold_mode: late_headers
        default_tool_timeout_s: 120
"#,
            "llmherd_sched_profiles.yaml",
        );
        assert_eq!(s.harness_profiles.len(), 2);
        s.validate().expect("profiles validate");
        // A partial profile fills the pi numbers around what it names.
        let ci = &s.harness_profiles[0];
        assert_eq!(ci.max_hold_s, 60);
        assert_eq!(ci.keepalive_s, 15);
        assert_eq!((ci.retries, ci.retry_backoff_s), (3, 2));
        assert_eq!(ci.hold_mode, HoldMode::StreamAware);
        assert!(!ci.provider_retries);
        assert_eq!(ci.default_tool_timeout_s, None); // the global 900 applies
        assert_eq!(s.harness_profiles[1].default_tool_timeout_s, Some(120));

        // Match by User-Agent substring (case-insensitive) and by label.
        let hit = resolve_profile(&s.harness_profiles, None, Some("CIBot/1.9"));
        assert_eq!(hit.name, "ci-bot");
        let hit = resolve_profile(&s.harness_profiles, Some("Pi"), None);
        assert_eq!(hit.name, "pi-team");
        assert_eq!(hit.hold_mode.resolve(true), HoldMode::LateHeaders); // forced, streaming or not
        // First match wins over a later one.
        let hit = resolve_profile(&s.harness_profiles, Some("pi"), Some("cibot/1"));
        assert_eq!(hit.name, "ci-bot");

        // Nothing matches: the built-in pi profile governs.
        let pi = resolve_profile(&s.harness_profiles, Some("other"), Some("curl/8"));
        assert_eq!(pi.name, "pi");
        assert_eq!(pi.hold_mode.resolve(true), HoldMode::EarlyHeaders); // streaming: early headers
        assert_eq!(pi.hold_mode.resolve(false), HoldMode::LateHeaders); // the rest: late
        assert_eq!(pi.keepalive_s, 15);
        assert_eq!(pi.max_hold_s, 270);
        assert_eq!((pi.retries, pi.retry_backoff_s), (3, 2));
        assert!(!pi.provider_retries);
        assert_eq!(pi.default_tool_timeout_s, None);
        assert_eq!(pi.keepalive_s, s.keepalive_s); // both 15 s

        // Junk profiles fail config parsing: the reserved name and a profile
        // nothing can match on.
        for bad in [
            "settings:\n  scheduler:\n    harness_profiles:\n      - name: pi\n        match_label: x\n",
            "settings:\n  scheduler:\n    harness_profiles:\n      - name: ghost\n",
        ] {
            assert!(
                parse(bad, "llmherd_sched_profiles_bad.yaml").is_err(),
                "must fail config parsing: {bad}"
            );
        }
    }
}
