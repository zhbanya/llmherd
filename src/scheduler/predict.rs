//! Tool-wait prediction (spec `slot-leases`, "Tool-wait prediction"; design
//! D4): at a response with tool calls the proxy predicts how long the tool
//! wait runs, so the `HELD` lease carries a sensible `expected_return_at` and
//! the steal test can judge `T_rem`.
//!
//! The prediction:
//!
//! * `timeout` — the `X-Tool-Timeout` of the request that produced this
//!   response ([`turn_timeout`]), else `default_tool_timeout_s`.
//! * `base` — the per-(session, tool) median with ≥3 samples, else the
//!   per-tool global median, else `default_short_s`; a long-tool-prone
//!   session (any past wait over `long_threshold_s`) whose timeout reaches
//!   the threshold lifts the base to `ratio × timeout`, the ratio being the
//!   session's median observed-over-timeout share of its long waits
//!   (0.5 default).
//! * `T_pred = min(timeout, base)`.
//!
//! `T_rem` growth (Lindy) lives with the lease itself —
//! [`crate::scheduler::lease::t_rem`] grows the stored `T_pred` with elapsed
//! time capped at the hard deadline; this module does not duplicate it.
//!
//! Recording rules: only *completed* waits enter the history. Waits ended by
//! a disconnect or by passing the deadline measure the harness dying, not the
//! tool, so they are excluded — the caller passes the end reason to
//! [`ToolWaitHistory::note_wait_end`] and non-`Completed` reasons are
//! recorded nowhere.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use crate::scheduler::config::SchedulerSettings;
use crate::scheduler::engine::Engine;
use crate::scheduler::lease;

/// The upper bound the `X-Tool-Timeout` contract accepts, in seconds (24 h).
pub const MAX_TOOL_TIMEOUT_S: u64 = 86_400;

/// Default long-tool-prone ratio: the share of the timeout a long-prone
/// session's base is raised to when it has no observed long waits to average.
pub const DEFAULT_LONG_RATIO: f64 = 0.5;

/// Samples with the ≥3 median rule at the per-(session, tool) level.
pub const MIN_SESSION_SAMPLES: usize = 3;

/// How a tool wait ended. Only [`WaitEnd::Completed`] enters the history: a
/// wait cut short by a disconnect or by its deadline says nothing about how
/// long the tool takes (spec: "disconnects and deadline passes are not"
/// recorded).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitEnd {
    /// The harness came back with tool results before the deadline.
    Completed,
    /// The harness disconnected while the wait ran.
    Disconnect,
    /// The hard deadline passed; the lease parked with the wait unfinished.
    Deadline,
}

/// One observed tool wait: how long it actually took under the timeout that
/// bounded it. The timeout is kept so long waits can be scored as a share of
/// their own timeout (the long-tool-prone ratio).
#[derive(Clone, Copy, Debug)]
pub struct WaitSample {
    /// Actual wall-clock length of the wait, seconds.
    pub actual_s: f64,
    /// The timeout that bounded the wait, seconds.
    pub timeout_s: f64,
}

/// The planned tool wait for a `HELD` lease: feed both numbers to
/// [`lease::hold_for_tools`] (or use [`hold_with_prediction`] which does the
/// whole HELD creation in one call).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ToolWaitPlan {
    /// The bound: `X-Tool-Timeout` or `default_tool_timeout_s`, seconds.
    pub timeout_s: u64,
    /// The raw base estimate before the timeout clamp, seconds.
    pub base_s: f64,
    /// `min(timeout, base)` — the `expected_return_at` offset.
    pub t_pred_s: f64,
}

/// Per-(session, tool) and per-tool history of completed tool waits
/// ([`WaitSample`]s). One instance per proxy process is enough (the medians
/// are global per tool); the session buckets are keyed by session id.
#[derive(Clone, Debug, Default)]
pub struct ToolWaitHistory {
    /// Samples per (session, tool).
    by_session_tool: HashMap<(String, String), Vec<WaitSample>>,
    /// Samples per tool, across all sessions.
    by_tool: HashMap<String, Vec<WaitSample>>,
    /// All of a session's samples, for the long-tool-prone rule.
    by_session: HashMap<String, Vec<WaitSample>>,
}

impl ToolWaitHistory {
    /// An empty history.
    pub fn new() -> Self {
        Self::default()
    }

    /// Record the end of a tool wait. `tools` are the tool names from the
    /// response's tool_calls; an empty slice records under the unnamed tool
    /// `""`. Only [`WaitEnd::Completed`] stores anything — a `Disconnect` or
    /// `Deadline` end is the harness dying, not the tool taking long, and is
    /// excluded per the spec's recording rule.
    pub fn note_wait_end(
        &mut self,
        session: &str,
        tools: &[&str],
        timeout_s: f64,
        actual_s: f64,
        end: WaitEnd,
    ) {
        if end != WaitEnd::Completed || !actual_s.is_finite() || actual_s < 0.0 {
            return;
        }
        let sample = WaitSample {
            actual_s,
            timeout_s: timeout_s.max(0.0),
        };
        let names: Vec<&str> = if tools.is_empty() {
            vec![""]
        } else {
            tools.to_vec()
        };
        for tool in names {
            self.by_session_tool
                .entry((session.to_string(), tool.to_string()))
                .or_default()
                .push(sample);
            self.by_tool
                .entry(tool.to_string())
                .or_default()
                .push(sample);
        }
        self.by_session
            .entry(session.to_string())
            .or_default()
            .push(sample);
    }

    /// Samples recorded for a (session, tool) — tests and the dashboard.
    pub fn session_samples(&self, session: &str, tool: &str) -> &[WaitSample] {
        self.by_session_tool
            .get(&(session.to_string(), tool.to_string()))
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    /// Samples recorded for a tool across all sessions.
    pub fn tool_samples(&self, tool: &str) -> &[WaitSample] {
        self.by_tool.get(tool).map(Vec::as_slice).unwrap_or(&[])
    }

    /// Whether the session ever completed a wait longer than
    /// `long_threshold_s` — the long-tool-prone marker.
    pub fn long_tool_prone(&self, session: &str, settings: &SchedulerSettings) -> bool {
        let threshold = settings.long_threshold_s as f64;
        self.by_session
            .get(session)
            .is_some_and(|v| v.iter().any(|s| s.actual_s > threshold))
    }

    /// The long-tool-prone ratio: the median `actual / timeout` share over
    /// the session's long waits (those over `long_threshold_s`), falling back
    /// to [`DEFAULT_LONG_RATIO`] when no long wait carries a usable timeout.
    pub fn long_ratio(&self, session: &str, settings: &SchedulerSettings) -> f64 {
        let threshold = settings.long_threshold_s as f64;
        let shares: Vec<f64> = self
            .by_session
            .get(session)
            .into_iter()
            .flatten()
            .filter(|s| s.actual_s > threshold && s.timeout_s > 0.0)
            .map(|s| (s.actual_s / s.timeout_s).min(1.0))
            .collect();
        median(&shares).unwrap_or(DEFAULT_LONG_RATIO)
    }

    /// The base estimate for this tool batch at the given timeout: the
    /// per-(session, tool) median (≥3 samples), else the per-tool global
    /// median, else `default_short_s`; a long-prone session whose timeout
    /// reaches `long_threshold_s` lifts it to `ratio × timeout`. With several tools in the batch each
    /// tool is estimated separately and the batch takes the maximum — the
    /// wait cannot end before its slowest tool.
    pub fn base_wait_s(
        &self,
        session: &str,
        tools: &[&str],
        timeout_s: f64,
        settings: &SchedulerSettings,
    ) -> f64 {
        let base = self.median_wait_s(session, tools, settings);
        // A long-tool-prone session RAISES the base, never lowers it.
        if self.long_tool_prone(session, settings) && timeout_s >= settings.long_threshold_s as f64
        {
            return base.max(self.long_ratio(session, settings) * timeout_s);
        }
        base
    }

    /// The history-only base: medians, else `default_short_s`.
    fn median_wait_s(&self, session: &str, tools: &[&str], settings: &SchedulerSettings) -> f64 {
        let names: Vec<&str> = if tools.is_empty() {
            vec![""]
        } else {
            tools.to_vec()
        };
        // Per-(session, tool) medians with >= MIN_SESSION_SAMPLES samples.
        let session_medians: Vec<f64> = names
            .iter()
            .filter_map(|t| {
                let v = self.session_samples(session, t);
                if v.len() >= MIN_SESSION_SAMPLES {
                    median(&v.iter().map(|s| s.actual_s).collect::<Vec<f64>>())
                } else {
                    None
                }
            })
            .collect();
        if let Some(base) = session_medians.iter().fold(None, |acc: Option<f64>, m| {
            Some(acc.map_or(*m, |a| a.max(*m)))
        }) {
            return base;
        }
        // Global per-tool medians, any sample count.
        let global_medians: Vec<f64> = names
            .iter()
            .filter_map(|t| {
                let v = self.tool_samples(t);
                if v.is_empty() {
                    None
                } else {
                    median(&v.iter().map(|s| s.actual_s).collect::<Vec<f64>>())
                }
            })
            .collect();
        if let Some(base) = global_medians.iter().fold(None, |acc: Option<f64>, m| {
            Some(acc.map_or(*m, |a| a.max(*m)))
        }) {
            return base;
        }
        settings.default_short_s as f64
    }

    /// Full prediction for a response with tool calls: the timeout from the
    /// producing request's `X-Tool-Timeout` header (`header_value`), the base
    /// from history, `T_pred = min(timeout, base)`.
    pub fn plan_tool_wait(
        &self,
        session: &str,
        tools: &[&str],
        header_value: Option<&str>,
        settings: &SchedulerSettings,
    ) -> ToolWaitPlan {
        let timeout_s = turn_timeout(header_value, settings);
        let base_s = self.base_wait_s(session, tools, timeout_s as f64, settings);
        ToolWaitPlan {
            timeout_s,
            base_s,
            t_pred_s: (timeout_s as f64).min(base_s),
        }
    }
}

/// `expected_return_at` for a plan: `now + T_pred`. The HELD lease stores it;
/// the engine timer wakes on it.
pub fn expected_return_at(now: Instant, plan: &ToolWaitPlan) -> Instant {
    now + Duration::from_secs_f64(plan.t_pred_s.max(0.0))
}

/// Create the `HELD` lease from the prediction: computes the plan for the
/// session's tool batch and hands `(timeout, T_pred)` to
/// [`lease::hold_for_tools`]. This is the intended HELD-creation entry for
/// the dispatcher wiring.
pub fn hold_with_prediction(
    engine: &mut Engine,
    history: &ToolWaitHistory,
    slot: usize,
    session: &str,
    tools: &[&str],
    header_value: Option<&str>,
    now: Instant,
) -> ToolWaitPlan {
    let plan = history.plan_tool_wait(session, tools, header_value, &engine.settings);
    lease::hold_for_tools(engine, slot, now, plan.timeout_s as f64, plan.t_pred_s);
    plan
}

/// The `X-Tool-Timeout` contract: a valid value is an integer in
/// `1..=86_400` seconds; missing, malformed, zero or out-of-range values fall
/// back to `default_tool_timeout_s`. The header rides the request that
/// PRODUCED the tool-call response, not the answering request — the caller
/// reads it there and passes the raw value here.
pub fn turn_timeout(header_value: Option<&str>, settings: &SchedulerSettings) -> u64 {
    match header_value {
        Some(v) => match v.trim().parse::<u64>() {
            Ok(v) if (1..=MAX_TOOL_TIMEOUT_S).contains(&v) => v,
            _ => settings.default_tool_timeout_s,
        },
        None => settings.default_tool_timeout_s,
    }
}

/// Median of a non-empty slice; `None` for an empty one. Even counts take the
/// mean of the two middle values.
pub fn median(values: &[f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    let mut v = values.to_vec();
    v.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let mid = v.len() / 2;
    if v.len() % 2 == 1 {
        Some(v[mid])
    } else {
        Some((v[mid - 1] + v[mid]) / 2.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scheduler::engine::Class;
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
    fn stall(_: f64) -> f64 {
        0.0
    }

    #[test]
    fn header_parse() {
        let s = SchedulerSettings::default();
        // Valid values pass through, edges included.
        assert_eq!(turn_timeout(Some("300"), &s), 300);
        assert_eq!(turn_timeout(Some("1"), &s), 1);
        assert_eq!(turn_timeout(Some(" 45 "), &s), 45);
        assert_eq!(turn_timeout(Some("86400"), &s), 86_400);
        // Missing, malformed, zero, out-of-range fall back to the default.
        assert_eq!(turn_timeout(None, &s), s.default_tool_timeout_s);
        assert_eq!(turn_timeout(Some(""), &s), s.default_tool_timeout_s);
        assert_eq!(turn_timeout(Some("soon"), &s), s.default_tool_timeout_s);
        assert_eq!(turn_timeout(Some("0"), &s), s.default_tool_timeout_s);
        assert_eq!(turn_timeout(Some("-5"), &s), s.default_tool_timeout_s);
        assert_eq!(turn_timeout(Some("86401"), &s), s.default_tool_timeout_s);
        assert_eq!(turn_timeout(Some("99999999999999999999"), &s), s.default_tool_timeout_s);
        assert_eq!(turn_timeout(Some("3.5"), &s), s.default_tool_timeout_s);
        // A harness profile that overrides the default is read through settings.
        let s2 = SchedulerSettings {
            default_tool_timeout_s: 120,
            ..Default::default()
        };
        assert_eq!(turn_timeout(Some("junk"), &s2), 120);
    }

    #[test]
    fn medians() {
        let s = SchedulerSettings::default();
        let mut h = ToolWaitHistory::new();
        // Unknown tool, no header: the short default (5 s), timeout 600 s.
        let plan = h.plan_tool_wait("s", &["grep"], None, &s);
        assert_eq!(plan.timeout_s, 600);
        assert_eq!(plan.base_s, 5.0);
        assert_eq!(plan.t_pred_s, 5.0);

        // Two samples are not enough for the session median: the global
        // median (same samples here) is used, then ≥3 confirms the session.
        for _ in 0..2 {
            h.note_wait_end("s", &["grep"], 600.0, 20.0, WaitEnd::Completed);
        }
        assert!((h.base_wait_s("s", &["grep"], 600.0, &s) - 20.0).abs() < 1e-9, "global median");
        assert!(h.session_samples("s", "grep").len() == 2);

        h.note_wait_end("s", &["grep"], 600.0, 30.0, WaitEnd::Completed);
        h.note_wait_end("s", &["grep"], 600.0, 90.0, WaitEnd::Completed);
        // Session samples {20, 20, 30, 90} → median 25 beats another
        // session's global pool.
        h.note_wait_end("other", &["grep"], 600.0, 300.0, WaitEnd::Completed);
        h.note_wait_end("other", &["grep"], 600.0, 300.0, WaitEnd::Completed);
        h.note_wait_end("other", &["grep"], 600.0, 300.0, WaitEnd::Completed);
        let med = h.base_wait_s("s", &["grep"], 600.0, &s);
        assert!((med - 25.0).abs() < 1e-9, "session median with >=3 samples: got {med}");
        // other now has 3 session samples {300,300,300} → 300 for its own batch.
        assert!((h.base_wait_s("other", &["grep"], 600.0, &s) - 300.0).abs() < 1e-9);

        // T_pred clamps at the timeout.
        let plan = h.plan_tool_wait("s", &["grep"], Some("10"), &s);
        assert_eq!(plan.timeout_s, 10);
        assert!((plan.t_pred_s - 10.0).abs() < 1e-9, "min(timeout, base)");

        // A batch takes the slowest tool; even medians take the middle mean.
        let mut h2 = ToolWaitHistory::new();
        let batches: [(&str, &[f64]); 2] = [("a", &[2.0, 4.0]), ("b", &[7.0, 9.0, 11.0])];
        for (t, v) in batches {
            for x in v {
                h2.note_wait_end("s", &[t], 600.0, *x, WaitEnd::Completed);
            }
        }
        // "a" has 2 samples → global median 3; "b" has 3 → session median 9.
        assert!((h2.base_wait_s("s", &["a", "b"], 600.0, &s) - 9.0).abs() < 1e-9);
        assert_eq!(median(&[3.0, 1.0, 2.0]), Some(2.0));
        assert_eq!(median(&[4.0, 1.0]), Some(2.5));
        assert_eq!(median(&[]), None);
    }

    #[test]
    fn recording_excludes_unfinished_waits() {
        let s = SchedulerSettings::default();
        let mut h = ToolWaitHistory::new();
        h.note_wait_end("s", &["build"], 600.0, 50.0, WaitEnd::Disconnect);
        h.note_wait_end("s", &["build"], 600.0, 400.0, WaitEnd::Deadline);
        assert!(h.session_samples("s", "build").is_empty(), "disconnect/deadline are not recorded");
        assert!(h.tool_samples("build").is_empty());
        // Only the completed wait counts.
        h.note_wait_end("s", &["build"], 600.0, 50.0, WaitEnd::Completed);
        assert_eq!(h.session_samples("s", "build").len(), 1);
        assert!((h.base_wait_s("s", &["build"], 600.0, &s) - 50.0).abs() < 1e-9);
        // A disconnect-end does not mark the session long-tool-prone either.
        h.note_wait_end("s", &["build"], 600.0, 900.0, WaitEnd::Deadline);
        assert!(!h.long_tool_prone("s", &s));
    }

    #[test]
    fn long_tool_prone() {
        let s = SchedulerSettings::default(); // long_threshold_s 120
        let mut h = ToolWaitHistory::new();
        // Three long waits with timeouts 600 s: shares 0.5, 0.4, 0.6 → median 0.5.
        for actual in [300.0, 240.0, 360.0] {
            h.note_wait_end("s", &["agent"], 600.0, actual, WaitEnd::Completed);
        }
        assert!(h.long_tool_prone("s", &s));
        assert!((h.long_ratio("s", &s) - 0.5).abs() < 1e-9);
        // Timeout reaches the threshold: base = ratio × timeout.
        let plan = h.plan_tool_wait("s", &["agent"], Some("600"), &s);
        assert!((plan.base_s - 300.0).abs() < 1e-9, "0.5 × 600");
        assert!((plan.t_pred_s - 300.0).abs() < 1e-9);
        // A ratio away from 0.5 follows the session's own history.
        let mut h2 = ToolWaitHistory::new();
        for actual in [200.0, 130.0, 150.0] {
            h2.note_wait_end("s", &["agent"], 600.0, actual, WaitEnd::Completed);
        }
        // shares 1/3, 0.21667, 0.25 → median 0.25 → base 150 for timeout 600.
        let plan = h2.plan_tool_wait("s", &["agent"], Some("600"), &s);
        assert!((plan.base_s - 150.0).abs() < 1e-9, "0.25 × 600: got {}", plan.base_s);

        // A timeout below the threshold keeps the normal rules (no lift):
        // timeout 60 < 120 → session median of the actuals, clamped.
        let plan = h.plan_tool_wait("s", &["agent"], Some("60"), &s);
        assert_eq!(plan.timeout_s, 60);
        assert!(plan.base_s <= 120.0 || plan.t_pred_s == 60.0);
        assert!((plan.t_pred_s - 60.0).abs() < 1e-9, "T_pred stays min(timeout, base)");

        // Long-prone with no usable long samples falls back to ratio 0.5.
        let mut h3 = ToolWaitHistory::new();
        h3.note_wait_end("s", &["agent"], 0.0, 200.0, WaitEnd::Completed);
        assert!(h3.long_tool_prone("s", &s));
        assert!((h3.long_ratio("s", &s) - DEFAULT_LONG_RATIO).abs() < 1e-9);
        let plan = h3.plan_tool_wait("s", &["agent"], Some("400"), &s);
        assert!((plan.base_s - 200.0).abs() < 1e-9, "0.5 default × 400");
    }

    #[test]
    fn lindy_growth_on_the_lease() {
        // Tasks 4.1 numbers: predicted 5 s, elapsed 40 s, timeout 300 s ⇒
        // T_rem = min(315 − 40 deadline, max(5 − 40, 1.0 × 40)) = 40 s
        // exactly. T_rem itself lives in lease::t_rem — reuse, never a copy.
        let s = SchedulerSettings::default();
        assert_eq!(s.default_short_s, 5);
        assert_eq!(s.network_grace_s, 15);
        let t = t0();
        let mut engine = eng(1);
        add(&mut engine, "v", Class::Normal);
        let mut h = ToolWaitHistory::new();
        h.note_wait_end("v", &["sleep"], 300.0, 5.0, WaitEnd::Completed);
        h.note_wait_end("v", &["sleep"], 300.0, 5.0, WaitEnd::Completed);
        h.note_wait_end("v", &["sleep"], 300.0, 5.0, WaitEnd::Completed);
        lease::dispatch_turn(&mut engine, 0, "v", t);
        let plan = hold_with_prediction(&mut engine, &h, 0, "v", &["sleep"], Some("300"), t);
        assert_eq!(plan.timeout_s, 300);
        assert_eq!(plan.t_pred_s, 5.0);
        assert_eq!(engine.slots[0].expected_wait_s, Some(5.0));
        assert_eq!(expected_return_at(t, &plan), t + Duration::from_secs(5));

        // Fresh: T_rem is the prediction. At 40 s: Lindy growth to 40 exactly.
        assert!((lease::t_rem(&engine, 0, t).unwrap() - 5.0).abs() < 1e-9);
        let grown = lease::t_rem(&engine, 0, at(t, 40)).unwrap();
        assert!((grown - 40.0).abs() < 1e-9, "the 40 s scenario, exactly: got {grown}");
        // Capped at the deadline: at 310 s only 5 s of deadline remain.
        let capped = lease::t_rem(&engine, 0, at(t, 310)).unwrap();
        assert!((capped - 5.0).abs() < 1e-9, "deadline cap 315 − 310");
    }

    #[test]
    fn hold_wiring_uses_the_header_and_default() {
        // "Unknown tool gets the short default": no history, no header ⇒
        // T_pred 5 s, hard deadline from default_tool_timeout_s (600+15).
        let t = t0();
        let mut engine = eng(1);
        add(&mut engine, "v", Class::Normal);
        let h = ToolWaitHistory::new();
        lease::dispatch_turn(&mut engine, 0, "v", t);
        let plan = hold_with_prediction(&mut engine, &h, 0, "v", &["mystery"], None, t);
        assert_eq!(plan.timeout_s, 600);
        assert_eq!(plan.t_pred_s, 5.0);
        assert_eq!(engine.slots[0].hard_deadline, Some(t + Duration::from_secs(615)));
        // Junk header falls back too, and the lease is HELD with the plan.
        let plan = hold_with_prediction(&mut engine, &h, 0, "v", &["mystery"], Some("soon"), t);
        assert_eq!(plan.timeout_s, 600);
        // A valid header bounds the hard deadline (spec: response time + 300 + grace).
        let plan = hold_with_prediction(&mut engine, &h, 0, "v", &["mystery"], Some("300"), t);
        assert_eq!(plan.timeout_s, 300);
        assert_eq!(engine.slots[0].hard_deadline, Some(t + Duration::from_secs(315)));
        // The steal-relevant T_rem follows the plan from the header: a fresh
        // 5 s prediction under a 300 s timeout is not stealable at 40 s.
        let grown = lease::t_rem(&engine, 0, at(t, 40)).unwrap();
        assert!((grown - 40.0).abs() < 1e-9);
        let _ = stall(0.0);
    }
}
