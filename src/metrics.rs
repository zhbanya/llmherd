//! Prometheus metrics at `GET /metrics` (text exposition format 0.0.4).
//!
//! Counters and histograms are recorded as requests flow through the proxy;
//! gauges (queues, backends, tenants, model policy) are computed from live
//! state at scrape time. A small hand-rolled registry rather than a client
//! crate: the metric set is fixed, and owning the label handling lets us cap
//! cardinality — `tenant` and `model` values come from requests, so a caller
//! inventing ids or model names must not grow the series set without bound.

use std::collections::{BTreeMap, HashSet};
use std::fmt::Write as _;
use std::sync::{Arc, Mutex};

use crate::dispatcher::AppState;
use crate::lock::LockExt;

/// Distinct values kept per capped label; further values report as `other`.
const MAX_LABEL_VALUES: usize = 200;

/// Tail of a response kept to find its token usage (it comes last).
pub const USAGE_TAIL_BYTES: usize = 16 * 1024;

pub struct CounterDef {
    pub name: &'static str,
    pub help: &'static str,
    pub labels: &'static [&'static str],
}

pub struct HistogramDef {
    pub name: &'static str,
    pub help: &'static str,
    pub labels: &'static [&'static str],
    pub buckets: &'static [f64],
}

pub const REQUESTS: CounterDef = CounterDef {
    name: "llmherd_requests_total",
    help: "Requests by final outcome: ok, tenant_gone, backend_error, timeout, blocked, hidden_model, queue_full, overloaded.",
    labels: &["tenant", "model", "endpoint", "outcome"],
};
pub const BACKEND_RESPONSES: CounterDef = CounterDef {
    name: "llmherd_backend_responses_total",
    help: "HTTP status codes returned by backends.",
    labels: &["tenant", "model", "backend", "code"],
};
pub const TOKENS: CounterDef = CounterDef {
    name: "llmherd_tokens_total",
    help: "Tokens reported by backends in response usage (prompt / completion).",
    labels: &["tenant", "model", "backend", "kind"],
};
pub const REQUEST_BYTES: CounterDef = CounterDef {
    name: "llmherd_request_bytes_total",
    help: "Request body bytes accepted into the queues.",
    labels: &["tenant", "model"],
};
pub const RESPONSE_BYTES: CounterDef = CounterDef {
    name: "llmherd_response_bytes_total",
    help: "Response body bytes streamed back to clients.",
    labels: &["tenant", "model", "backend"],
};
pub const KEY_REQUESTS: CounterDef = CounterDef {
    name: "llmherd_tenant_key_requests_total",
    help: "Requests authenticated by each tenant API key (id and label, never the key).",
    labels: &["tenant", "key_id", "key_label"],
};
pub const KEY_TOKENS: CounterDef = CounterDef {
    name: "llmherd_tenant_key_tokens_total",
    help: "Tokens used through each tenant API key (key label, or id when unlabelled).",
    labels: &["tenant", "key", "kind"],
};
pub const GEN_SECONDS: CounterDef = CounterDef {
    name: "llmherd_generation_seconds_total",
    help: "Time spent generating (decoding), from backend timings or first token to end. Per-stream speed = rate(generation_tokens_total) / rate(this).",
    labels: &["tenant", "model", "backend"],
};
pub const GEN_TOKENS: CounterDef = CounterDef {
    name: "llmherd_generation_tokens_total",
    help: "Generated tokens of requests whose generation time was measured (pairs with generation_seconds_total).",
    labels: &["tenant", "model", "backend"],
};
pub const PROMPT_SECONDS: CounterDef = CounterDef {
    name: "llmherd_prompt_seconds_total",
    help: "Prompt evaluation (prefill) time reported by backends.",
    labels: &["tenant", "model", "backend"],
};
pub const PROMPT_EVAL_TOKENS: CounterDef = CounterDef {
    name: "llmherd_prompt_eval_tokens_total",
    help: "Prompt tokens evaluated (not served from cache), pairs with prompt_seconds_total.",
    labels: &["tenant", "model", "backend"],
};
pub const CACHE_WASTE_SECONDS: CounterDef = CounterDef {
    name: "llmherd_cache_waste_seconds_total",
    help: "Prefill time lost re-evaluating context a backend already had before it was evicted (estimated; only backends reporting per-request prefill telemetry contribute). Waste share = rate(this) / rate(llmherd_prompt_seconds_total).",
    labels: &["tenant", "model", "backend"],
};
pub const CACHE_WASTE_EVENTS: CounterDef = CounterDef {
    name: "llmherd_cache_waste_events_total",
    help: "Turns that lost time to a cache eviction (cache_waste_seconds_total > 0).",
    labels: &["backend"],
};
pub const AFFINITY_DECISIONS: CounterDef = CounterDef {
    name: "llmherd_affinity_decisions_total",
    help: "Sticky routing outcomes: hit = the conversation stayed on its backend, moved = it went elsewhere (no memory, busy, or off).",
    labels: &["result"],
};
pub const CONTROL_OPS: CounterDef = CounterDef {
    name: "llmherd_model_control_operations_total",
    help: "Model load/unload operations by result.",
    labels: &["backend", "model", "action", "result"],
};
pub const AUDIT_SCANNED: CounterDef = CounterDef {
    name: "llmherd_audit_scanned_total",
    help: "Turns the security audit judged (all modes: scanner-only and full both count).",
    labels: &[],
};
pub const AUDIT_FLAGS: CounterDef = CounterDef {
    name: "llmherd_audit_flags_total",
    help: "Suspicious-activity flags raised, by kind (injection, exfil, recon, privesc, harm). Mark-only: a flag records what the audit saw, it never blocked anything.",
    labels: &["kind"],
};
pub const AUDIT_DROPPED: CounterDef = CounterDef {
    name: "llmherd_audit_dropped_total",
    help: "Audit jobs the queue had no room for — the audit fell behind and gave up on them rather than hold serving.",
    labels: &[],
};
pub const AUDIT_BACKEND_DOWN_SECONDS: CounterDef = CounterDef {
    name: "llmherd_audit_backend_down_seconds_total",
    help: "Seconds the audit backend was not answering; during those the audit ran scanner-only.",
    labels: &[],
};
pub const CACHE_SCHEDULING: CounterDef = CounterDef {
    name: "llmherd_cache_scheduling_total",
    help: "Cache-aware dispatch decisions: held_back = a conversation that recently missed the KV prefix cache gave way to a cache-hot one (bounded by a per-request yield budget); reserved_first = a session's own follow-up went ahead of other waiting users inside its slot-reservation window; slot_held = a finished turn kept its backend slot free for the session's follow-up; hold_used = the follow-up arrived and took its held slot; hold_expired = the hold ran out before the follow-up came; new_deferred = a large first prompt gave way to a cache-hot turn.",
    labels: &["action"],
};

pub const LOW_SESSIONS: CounterDef = CounterDef {
    name: "llmherd_low_sessions_total",
    help: "Low-priority session gate: admitted = a low session got the backend (it was quiet enough); denied = a low request was parked because the backend was too busy or the session was evicted recently; evicted = a waiting normal-or-above request evicted a running low session (it finishes its current answer, then waits).",
    labels: &["action"],
};

pub const QUEUE_WAIT: HistogramDef = HistogramDef {
    name: "llmherd_queue_wait_seconds",
    help: "Time requests waited in the queue before dispatch.",
    labels: &["tenant", "model"],
    buckets: &[
        0.01, 0.05, 0.1, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0, 120.0, 300.0,
    ],
};
pub const TTFB: HistogramDef = HistogramDef {
    name: "llmherd_time_to_first_byte_seconds",
    help: "Time from dispatch to the first response byte from the backend.",
    labels: &["model", "backend"],
    buckets: &[0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0],
};
pub const DURATION: HistogramDef = HistogramDef {
    name: "llmherd_request_duration_seconds",
    help: "Time from dispatch to the end of the response.",
    labels: &["model", "backend"],
    buckets: &[
        0.1, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0, 120.0, 300.0, 600.0,
    ],
};

pub const TTFT: HistogramDef = HistogramDef {
    name: "llmherd_time_to_first_token_seconds",
    help: "Time from dispatch to the first generated token (streams), or the backend's prompt time (non-streamed responses that report it).",
    labels: &["tenant", "model", "backend"],
    buckets: &[0.1, 0.25, 0.5, 1.0, 2.0, 4.0, 8.0, 15.0, 30.0, 60.0, 120.0],
};
pub const GEN_SPEED: HistogramDef = HistogramDef {
    name: "llmherd_generation_speed_tokens_per_second",
    help: "Generation speed of each finished request.",
    labels: &["model", "backend"],
    buckets: &[2.0, 5.0, 10.0, 20.0, 30.0, 50.0, 75.0, 100.0, 150.0, 250.0],
};

const COUNTERS: &[&CounterDef] = &[
    &REQUESTS,
    &BACKEND_RESPONSES,
    &TOKENS,
    &REQUEST_BYTES,
    &RESPONSE_BYTES,
    &KEY_REQUESTS,
    &KEY_TOKENS,
    &GEN_SECONDS,
    &GEN_TOKENS,
    &PROMPT_SECONDS,
    &PROMPT_EVAL_TOKENS,
    &CACHE_WASTE_SECONDS,
    &CACHE_WASTE_EVENTS,
    &AFFINITY_DECISIONS,
    &CONTROL_OPS,
    &CACHE_SCHEDULING,
    &LOW_SESSIONS,
    &AUDIT_SCANNED,
    &AUDIT_FLAGS,
    &AUDIT_DROPPED,
    &AUDIT_BACKEND_DOWN_SECONDS,
];
const HISTOGRAMS: &[&HistogramDef] = &[&QUEUE_WAIT, &TTFB, &TTFT, &DURATION, &GEN_SPEED];

#[derive(Default)]
struct HistValue {
    /// Per-bucket (non-cumulative) counts; one extra slot for +Inf.
    counts: Vec<u64>,
    sum: f64,
    count: u64,
}

#[derive(Default)]
struct Inner {
    counters: BTreeMap<&'static str, BTreeMap<Vec<String>, f64>>,
    histograms: BTreeMap<&'static str, BTreeMap<Vec<String>, HistValue>>,
    seen: BTreeMap<&'static str, HashSet<String>>,
    warned: HashSet<&'static str>,
}

impl Inner {
    /// Apply the cardinality cap to `tenant` and `model` label values.
    fn cap(&mut self, label: &'static str, value: &str) -> String {
        if !matches!(label, "tenant" | "model") {
            return value.to_string();
        }
        let seen = self.seen.entry(label).or_default();
        if seen.contains(value) {
            return value.to_string();
        }
        if seen.len() < MAX_LABEL_VALUES {
            seen.insert(value.to_string());
            return value.to_string();
        }
        if self.warned.insert(label) {
            tracing::warn!(
                "metrics: more than {} distinct '{}' values; further ones are reported as 'other'",
                MAX_LABEL_VALUES,
                label
            );
        }
        "other".to_string()
    }

    fn key(&mut self, labels: &'static [&'static str], values: &[&str]) -> Vec<String> {
        labels
            .iter()
            .zip(values)
            .map(|(l, v)| self.cap(l, v))
            .collect()
    }
}

/// The recorded (counter and histogram) metrics. A leaf lock: nothing else
/// is acquired while it is held, so it is safe to record under any state lock.
pub struct Metrics {
    inner: Mutex<Inner>,
    start_time: f64,
}

impl Default for Metrics {
    fn default() -> Self {
        Self::new()
    }
}

impl Metrics {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(Inner::default()),
            start_time: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs_f64())
                .unwrap_or(0.0),
        }
    }

    pub fn inc(&self, def: &'static CounterDef, values: &[&str], by: f64) {
        debug_assert_eq!(def.labels.len(), values.len(), "{}", def.name);
        let mut inner = self.inner.lock_or_recover();
        let key = inner.key(def.labels, values);
        *inner
            .counters
            .entry(def.name)
            .or_default()
            .entry(key)
            .or_insert(0.0) += by;
    }

    /// Create the series at zero without counting anything.
    ///
    /// `rate()`/`increase()` only see growth between scraped samples, so a
    /// series born already holding a value hides that first value. Series
    /// that a request will update when it *finishes* (tokens, duration, ok
    /// count) are touched when it is accepted or dispatched instead, so a
    /// long request's numbers are measured from a zero Prometheus has seen.
    pub fn touch(&self, def: &'static CounterDef, values: &[&str]) {
        self.inc(def, values, 0.0);
    }

    /// [`Self::touch`] for a histogram: buckets, sum and count at zero.
    pub fn touch_histogram(&self, def: &'static HistogramDef, values: &[&str]) {
        self.histogram(def, values, |_| {});
    }

    pub fn observe(&self, def: &'static HistogramDef, values: &[&str], v: f64) {
        self.histogram(def, values, |h| {
            let slot = def
                .buckets
                .iter()
                .position(|b| v <= *b)
                .unwrap_or(def.buckets.len());
            h.counts[slot] += 1;
            h.sum += v;
            h.count += 1;
        });
    }

    fn histogram(
        &self,
        def: &'static HistogramDef,
        values: &[&str],
        update: impl FnOnce(&mut HistValue),
    ) {
        debug_assert_eq!(def.labels.len(), values.len(), "{}", def.name);
        let mut inner = self.inner.lock_or_recover();
        let key = inner.key(def.labels, values);
        let h = inner
            .histograms
            .entry(def.name)
            .or_default()
            .entry(key)
            .or_default();
        if h.counts.is_empty() {
            h.counts = vec![0; def.buckets.len() + 1];
        }
        update(h);
    }

    fn render_recorded(&self, out: &mut String) {
        let inner = self.inner.lock_or_recover();
        for def in COUNTERS {
            header(out, def.name, def.help, "counter");
            if let Some(series) = inner.counters.get(def.name) {
                for (vals, v) in series {
                    sample(out, def.name, def.labels, vals, &[], *v);
                }
            }
        }
        for def in HISTOGRAMS {
            header(out, def.name, def.help, "histogram");
            let Some(series) = inner.histograms.get(def.name) else {
                continue;
            };
            let bucket = format!("{}_bucket", def.name);
            for (vals, h) in series {
                let mut cum = 0;
                for (i, b) in def.buckets.iter().enumerate() {
                    cum += h.counts[i];
                    sample(
                        out,
                        &bucket,
                        def.labels,
                        vals,
                        &[("le", fmt_f64(*b))],
                        cum as f64,
                    );
                }
                sample(
                    out,
                    &bucket,
                    def.labels,
                    vals,
                    &[("le", "+Inf".into())],
                    h.count as f64,
                );
                sample(
                    out,
                    &format!("{}_sum", def.name),
                    def.labels,
                    vals,
                    &[],
                    h.sum,
                );
                sample(
                    out,
                    &format!("{}_count", def.name),
                    def.labels,
                    vals,
                    &[],
                    h.count as f64,
                );
            }
        }
    }
}

// ---------------------------------------------------------------- exposition

fn header(out: &mut String, name: &str, help: &str, kind: &str) {
    let _ = writeln!(
        out,
        "# HELP {name} {}",
        help.replace('\\', "\\\\").replace('\n', "\\n")
    );
    let _ = writeln!(out, "# TYPE {name} {kind}");
}

fn escape(v: &str) -> String {
    v.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

fn fmt_f64(v: f64) -> String {
    if v.is_finite() && v.fract() == 0.0 && v.abs() < 1e15 {
        format!("{}", v as i64)
    } else {
        format!("{v}")
    }
}

fn sample(
    out: &mut String,
    name: &str,
    labels: &[&str],
    values: &[String],
    extra: &[(&str, String)],
    v: f64,
) {
    out.push_str(name);
    let pairs: Vec<String> = labels
        .iter()
        .zip(values)
        .map(|(l, v)| format!("{l}=\"{}\"", escape(v)))
        .chain(extra.iter().map(|(l, v)| format!("{l}=\"{}\"", escape(v))))
        .collect();
    if !pairs.is_empty() {
        let _ = write!(out, "{{{}}}", pairs.join(","));
    }
    let _ = writeln!(out, " {}", fmt_f64(v));
}

/// One gauge family computed at scrape time.
fn gauge(out: &mut String, name: &str, help: &str, labels: &[&str], rows: Vec<(Vec<String>, f64)>) {
    header(out, name, help, "gauge");
    for (vals, v) in rows {
        sample(out, name, labels, &vals, &[], v);
    }
}

/// `host:port` of a backend URL, the `backend` label.
pub fn backend_label(url: &str) -> String {
    url.trim_start_matches("http://")
        .trim_start_matches("https://")
        .to_string()
}

/// Help text for the lease-scheduler export families (the `waste-metrics`
/// delta, spec `metrics`): fixed set, fixed label sets — the engine, class,
/// window, kind, cause and state values all come from config-sized enums, so
/// cardinality is capped by construction.
fn sched_help(family: &str) -> &'static str {
    match family {
        "llmherd_waste_tokens" => {
            "Waste tokens per window: kind=reprefill is the seen-prefix re-read; kind=reservation is reserved slot-seconds nobody used."
        }
        "llmherd_waste_seconds" => {
            "Waste seconds per window: kind=reprefill (engine seconds re-prefilling) and kind=reservation (unused reservations at 1/S)."
        }
        "llmherd_waste_share" => {
            "Waste share per window: (re-prefill seconds + unused reservation seconds) / window, capped at 1."
        }
        "llmherd_waste_of_busy" => {
            "The waste numerator over the seconds with at least one request in flight, per window."
        }
        "llmherd_waste_cause_seconds_total" => {
            "Re-prefill waste seconds by cause: steal, preempt, evict (low/background) or lru (engine pressure, no scheduler action). Last 60 minutes."
        }
        "llmherd_throttle_cost_seconds_total" => {
            "Slot-seconds left idle by top's turn-boundary throttling — policy, not waste. Last 60 minutes."
        }
        "llmherd_reservation_cost_seconds" => {
            "Reserved seconds the holder DID use (separate from waste), over the longest window."
        }
        "llmherd_scheduler_steals_total" => "Leases stolen on this engine (scheduler action).",
        "llmherd_scheduler_prediction_miss_ratio" => {
            "Share of steals whose lender returned before its predicted return (tool-wait prediction misses)."
        }
        "llmherd_scheduler_evictions_total" => "Scheduler displacements by cause: steal, evict, preempt.",
        "llmherd_scheduler_stalled_seconds_total" => {
            "Cumulative seconds lease-mode requests waited in the scheduler queue."
        }
        "llmherd_scheduler_warm_accuracy" => {
            "Warm-estimate guess accuracy (scored warm guesses that came true / all scored)."
        }
        "llmherd_scheduler_top_toks_per_second" => "Top-class decode tokens/s (recent EWMA).",
        "llmherd_scheduler_slot_utilisation" => {
            "Slot-seconds by state (active, held, parked, free) over the window, divided by slots."
        }
        "llmherd_scheduler_queue_wait_seconds" => {
            "Scheduler queue wait p50/p95 per engine and class, seconds."
        }
        _ => "Lease scheduler export.",
    }
}

/// The lease-scheduler export rows grouped by family: label name/value pairs
/// and the value.
type SchedRows = Vec<(Vec<(&'static str, String)>, f64)>;

/// The lease scheduler's gauges for one scrape: one row per exported metric
/// of every lease-mode engine, labelled `engine=host:port`. Fair backends
/// carry no runtime and export nothing — fair-mode waste is not collected.
fn render_scheduler(state: &Arc<AppState>, out: &mut String) {
    let mut families: BTreeMap<&'static str, SchedRows> = BTreeMap::new();
    for url in state.scheduler.urls() {
        let label = backend_label(&url);
        for m in state.scheduler.waste_rows(&url) {
            let mut labels = vec![("engine", label.clone())];
            labels.extend(m.labels.iter().map(|(k, v)| (*k, v.clone())));
            families.entry(m.family).or_default().push((labels, m.value));
        }
    }
    for (family, rows) in families {
        header(out, family, sched_help(family), "gauge");
        for (labels, v) in rows {
            sample(out, family, &[], &[], &labels, v);
        }
    }
}

/// The whole `/metrics` body.
pub fn render(state: &Arc<AppState>) -> String {
    let mut out = String::with_capacity(16 * 1024);
    state.metrics.render_recorded(&mut out);
    render_scheduler(state, &mut out);

    let snap = crate::snapshot::capture(state, 0);
    let policy = state.model_policy();
    let tenants = state.tenants.lock_or_recover().list();
    let fair: Vec<(String, f64)> = {
        let now = std::time::Instant::now();
        state
            .fair_share
            .lock_or_recover()
            .iter()
            .map(|(u, s)| (u.clone(), s.value_at(now)))
            .collect()
    };
    let b = |v: bool| if v { "true" } else { "false" }.to_string();

    // Waiting requests by tenant and model. Copied out under the queues lock,
    // labelled afterwards (that takes the backends lock).
    let waiting: Vec<(String, Option<String>, f64)> = state
        .queues
        .lock_or_recover()
        .iter()
        .flat_map(|(tenant, q)| {
            q.iter().map(move |t| {
                (
                    tenant.clone(),
                    t.requested_model.clone(),
                    t.queued_at.elapsed().as_secs_f64(),
                )
            })
        })
        .collect();
    let mut queued: BTreeMap<Vec<String>, (f64, f64)> = BTreeMap::new();
    {
        let backends = state.backends.lock_or_recover();
        for (tenant, model, age) in waiting {
            let model = crate::dispatcher::model_label_in(&backends, model.as_deref());
            let e = queued.entry(vec![tenant, model]).or_insert((0.0, 0.0));
            e.0 += 1.0;
            e.1 = e.1.max(age);
        }
    }
    gauge(
        &mut out,
        "llmherd_queue_depth",
        "Requests waiting in the queue, by tenant and model.",
        &["tenant", "model"],
        queued.iter().map(|(k, v)| (k.clone(), v.0)).collect(),
    );
    gauge(
        &mut out,
        "llmherd_queue_oldest_seconds",
        "How long the oldest waiting request has been queued, by tenant and model.",
        &["tenant", "model"],
        queued.iter().map(|(k, v)| (k.clone(), v.1)).collect(),
    );
    gauge(
        &mut out,
        "llmherd_requests_in_flight",
        "Requests being served for each tenant.",
        &["tenant"],
        snap.users
            .iter()
            .map(|u| (vec![u.id.clone()], u.processing as f64))
            .collect(),
    );
    // Runs in progress, grouped so each label set is one series.
    #[derive(Default)]
    struct Active {
        n: f64,
        oldest: f64,
        tokens: f64,
        prefilling: f64,
        gen_secs: f64,
    }
    let mut active: BTreeMap<Vec<String>, Active> = BTreeMap::new();
    for r in state.runs.list() {
        let e = active
            .entry(vec![r.tenant, r.key, r.model, r.backend])
            .or_default();
        e.n += 1.0;
        e.oldest = e.oldest.max(r.started.elapsed().as_secs_f64());
        e.tokens += r.tokens as f64;
        match r.first_token {
            Some(t) => e.gen_secs += t.elapsed().as_secs_f64(),
            None => e.prefilling += 1.0,
        }
    }
    let labels = ["tenant", "key", "model", "backend"];
    gauge(
        &mut out,
        "llmherd_active_requests",
        "Requests being served right now.",
        &labels,
        active.iter().map(|(k, v)| (k.clone(), v.n)).collect(),
    );
    gauge(
        &mut out,
        "llmherd_active_oldest_seconds",
        "How long the oldest request in progress has been running.",
        &labels,
        active.iter().map(|(k, v)| (k.clone(), v.oldest)).collect(),
    );
    gauge(
        &mut out,
        "llmherd_active_generated_tokens",
        "Tokens generated so far by requests in progress (estimated from the stream).",
        &labels,
        active.iter().map(|(k, v)| (k.clone(), v.tokens)).collect(),
    );
    gauge(
        &mut out,
        "llmherd_active_prefilling",
        "Requests in progress still waiting for their first token.",
        &labels,
        active.iter().map(|(k, v)| (k.clone(), v.prefilling)).collect(),
    );
    gauge(
        &mut out,
        "llmherd_active_generation_seconds",
        "Time since the first token, summed over requests in progress. Live speed = active_generated_tokens / this.",
        &labels,
        active.iter().map(|(k, v)| (k.clone(), v.gen_secs)).collect(),
    );
    gauge(
        &mut out,
        "llmherd_queued_bytes",
        "Request body bytes waiting in all queues.",
        &[],
        vec![(
            vec![],
            state
                .queued_bytes
                .load(std::sync::atomic::Ordering::Relaxed) as f64,
        )],
    );

    let busy_with_control: HashSet<usize> = snap.active_ops.iter().map(|o| o.backend_idx).collect();
    let mut free = Vec::new();
    let mut up = Vec::new();
    let mut in_flight = Vec::new();
    let mut max_conc = Vec::new();
    let mut per_model = Vec::new();
    let mut model_counts = Vec::new();
    let mut loaded = Vec::new();
    for bk in &snap.backends {
        let label = backend_label(&bk.url);
        up.push((
            vec![label.clone(), bk.api_type.display().to_string()],
            if bk.is_online { 1.0 } else { 0.0 },
        ));
        in_flight.push((vec![label.clone()], bk.active_requests as f64));
        let (cap, detected) = state.backend_capacity(bk);
        max_conc.push((
            vec![
                label.clone(),
                if detected { "detected" } else { "config" }.to_string(),
            ],
            cap as f64,
        ));
        let idx = snap
            .backends
            .iter()
            .position(|x| x.url == bk.url)
            .unwrap_or(usize::MAX);
        let slots = state.free_slots(bk, busy_with_control.contains(&idx));
        free.push((vec![label.clone()], slots as f64));
        let mut models: Vec<_> = bk.active_by_model.iter().collect();
        models.sort();
        for (m, n) in models {
            per_model.push((vec![label.clone(), m.clone()], *n as f64));
        }
        let hidden = bk
            .available_models
            .iter()
            .filter(|m| !policy.served(m, &bk.url))
            .count();
        for (st, n) in [
            ("available", bk.available_models.len()),
            ("loaded", bk.loaded_models.len()),
            ("hidden", hidden),
        ] {
            model_counts.push((vec![label.clone(), st.to_string()], n as f64));
        }
        let mut res: Vec<_> = bk.loaded_models.iter().cloned().collect();
        res.sort();
        for m in res {
            loaded.push((vec![label.clone(), m], 1.0));
        }
    }
    gauge(
        &mut out,
        "llmherd_backend_info",
        "1 per backend, with the display name set in the settings (empty when none). Join on backend.",
        &["backend", "name"],
        snap.backends
            .iter()
            .map(|b| (vec![backend_label(&b.url), b.name.clone().unwrap_or_default()], 1.0))
            .collect(),
    );
    gauge(
        &mut out,
        "llmherd_backend_up",
        "1 when the backend answered its last health probe.",
        &["backend", "api_type"],
        up,
    );
    gauge(
        &mut out,
        "llmherd_backend_requests_in_flight",
        "Requests a backend is serving now.",
        &["backend"],
        in_flight,
    );
    gauge(
        &mut out,
        "llmherd_backend_free_slots",
        "Requests a backend could start now: capacity minus in-flight, 0 while offline or loading/unloading a model.",
        &["backend"],
        free,
    );
    let mut limits: Vec<(Vec<String>, f64)> = state
        .model_limits
        .lock_or_recover()
        .iter()
        .map(|(m, n)| (vec![m.clone()], *n as f64))
        .collect();
    limits.sort_by(|a, b| a.0.cmp(&b.0));
    gauge(
        &mut out,
        "llmherd_model_max_concurrency",
        "Per-model in-flight cap per backend (models[].max_concurrent_requests).",
        &["model"],
        limits,
    );
    gauge(
        &mut out,
        "llmherd_backend_max_concurrency",
        "In-flight request cap per backend; source = detected (slots the backend reports) or config (max_concurrent_per_backend).",
        &["backend", "source"],
        max_conc,
    );
    gauge(
        &mut out,
        "llmherd_backend_model_requests_in_flight",
        "In-flight requests per backend and model.",
        &["backend", "model"],
        per_model,
    );
    gauge(
        &mut out,
        "llmherd_backend_models",
        "Models per backend: available, loaded (resident), hidden (by the model policy).",
        &["backend", "state"],
        model_counts,
    );
    gauge(
        &mut out,
        "llmherd_model_loaded",
        "1 for each model resident on a backend.",
        &["backend", "model"],
        loaded,
    );

    // tenant_info: registered tenants (even idle) plus active unregistered ids.
    let registered: HashSet<&str> = tenants.iter().map(|c| c.name.as_str()).collect();
    let mut info: Vec<(Vec<String>, f64)> = tenants
        .iter()
        .map(|c| {
            (
                vec![
                    c.name.clone(),
                    b(true),
                    b(c.disabled),
                ],
                1.0,
            )
        })
        .collect();
    let mut unregistered_active = 0;
    for u in &snap.users {
        if registered.contains(u.id.as_str()) {
            continue;
        }
        unregistered_active += 1;
        info.push((
            vec![
                u.id.clone(),
                b(false),
                b(snap.blocked_users.contains(&u.id)),
            ],
            1.0,
        ));
    }
    gauge(
        &mut out,
        "llmherd_tenant_info",
        "Always 1; labels describe each tenant (join on tenant).",
        &["tenant", "registered", "disabled"],
        info,
    );
    let mut fair = fair;
    fair.sort_by(|a, b| a.0.cmp(&b.0));
    gauge(
        &mut out,
        "llmherd_tenant_fair_share_score",
        "Scheduler fair-share score (recent dispatched load, half-life 5 min).",
        &["tenant"],
        fair.into_iter().map(|(u, v)| (vec![u], v)).collect(),
    );
    let disabled = tenants.iter().filter(|c| c.disabled).count();
    gauge(
        &mut out,
        "llmherd_tenants",
        "Tenants by state.",
        &["state"],
        vec![
            (vec!["registered".into()], tenants.len() as f64),
            (vec!["disabled".into()], disabled as f64),
            (
                vec!["unregistered_active".into()],
                unregistered_active as f64,
            ),
        ],
    );
    let blocked_ids = snap
        .blocked_users
        .difference(&snap.disabled_tenants)
        .count();
    gauge(
        &mut out,
        "llmherd_blocked",
        "Blocked IP addresses and ids.",
        &["kind"],
        vec![
            (vec!["ip".into()], snap.blocked_ips.len() as f64),
            (vec!["id".into()], blocked_ids as f64),
        ],
    );
    let count_rules = |a| policy.rules.iter().filter(|r| r.action == a).count() as f64;
    gauge(
        &mut out,
        "llmherd_model_policy_rules",
        "Model filter rules by action.",
        &["action"],
        vec![
            (
                vec!["hide".into()],
                count_rules(crate::model_policy::Action::Hide),
            ),
            (
                vec!["allow".into()],
                count_rules(crate::model_policy::Action::Allow),
            ),
        ],
    );
    let allow = policy.mode == crate::model_policy::Mode::Allow;
    gauge(
        &mut out,
        "llmherd_model_policy_mode",
        "1 for the active model policy mode.",
        &["mode"],
        vec![
            (vec!["deny".into()], if allow { 0.0 } else { 1.0 }),
            (vec!["allow".into()], if allow { 1.0 } else { 0.0 }),
        ],
    );

    header(
        &mut out,
        "llmherd_request_log_dropped_total",
        "Request-log records dropped because the log writer fell behind.",
        "counter",
    );
    sample(
        &mut out,
        "llmherd_request_log_dropped_total",
        &[],
        &[],
        &[],
        snap.reqlog_dropped as f64,
    );
    gauge(
        &mut out,
        "llmherd_build_info",
        "Always 1; the version label is the running build.",
        &["version"],
        vec![(vec![env!("CARGO_PKG_VERSION").to_string()], 1.0)],
    );
    gauge(
        &mut out,
        "llmherd_start_time_seconds",
        "Process start time, Unix seconds.",
        &[],
        vec![(vec![], state.metrics.start_time)],
    );
    out
}

// ------------------------------------------------------------------ tokens

/// Token usage and timings at the end of a response body.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Usage {
    pub prompt: u64,
    pub completion: u64,
    /// Prompt evaluation (prefill) time, when the backend reports it.
    pub prompt_secs: Option<f64>,
    /// Prompt tokens actually evaluated (not served from cache).
    pub prompt_eval: Option<u64>,
    /// Generation (decode) time, when the backend reports it.
    pub gen_secs: Option<f64>,
}

/// Token usage at the end of a response body.
///
/// Understands a single JSON body (OpenAI `usage`, Ollama
/// `prompt_eval_count`/`eval_count`), Ollama's NDJSON stream (the final line
/// carries the counts) and OpenAI-style SSE (`data:` lines; usage is in the
/// last chunk when the backend sends it). Timings come from llama.cpp's
/// `timings` and Ollama's `*_duration` fields. `tail` is the end of the body,
/// so its first line may be cut — only complete lines are parsed.
pub fn parse_usage(tail: &[u8]) -> Option<Usage> {
    let text = String::from_utf8_lossy(tail);
    let from = |v: &serde_json::Value| -> Option<Usage> {
        let num = |o: &serde_json::Value, k: &str| o.get(k).and_then(|x| x.as_u64());
        let secs = |o: &serde_json::Value, k: &str, scale: f64| {
            o.get(k).and_then(|x| x.as_f64()).filter(|x| *x > 0.0).map(|x| x / scale)
        };
        let tm = v.get("timings").filter(|t| t.is_object());
        let mut u = Usage::default();
        let mut found = false;
        if let Some(us) = v.get("usage").filter(|u| u.is_object()) {
            let (p, c) = (num(us, "prompt_tokens"), num(us, "completion_tokens"));
            if p.is_some() || c.is_some() {
                (u.prompt, u.completion, found) = (p.unwrap_or(0), c.unwrap_or(0), true);
            }
        }
        if !found {
            let (p, c) = (num(v, "prompt_eval_count"), num(v, "eval_count"));
            if p.is_some() || c.is_some() {
                (u.prompt, u.completion, found) = (p.unwrap_or(0), c.unwrap_or(0), true);
                // Ollama: durations in nanoseconds; prefill includes loading.
                u.gen_secs = secs(v, "eval_duration", 1e9);
                u.prompt_eval = p;
                u.prompt_secs = secs(v, "prompt_eval_duration", 1e9)
                    .map(|s| s + secs(v, "load_duration", 1e9).unwrap_or(0.0));
            }
        }
        // llama.cpp streams carry no `usage` (unless asked), but the last
        // chunk has `timings`: prompt = cached + newly evaluated tokens.
        if let Some(tm) = tm {
            let (prompt_n, predicted_n) = (num(tm, "prompt_n"), num(tm, "predicted_n"));
            if !found && (prompt_n.is_some() || predicted_n.is_some()) {
                u.prompt = prompt_n.unwrap_or(0) + num(tm, "cache_n").unwrap_or(0);
                u.completion = predicted_n.unwrap_or(0);
                found = true;
            }
            u.prompt_eval = prompt_n;
            u.prompt_secs = secs(tm, "prompt_ms", 1e3);
            u.gen_secs = secs(tm, "predicted_ms", 1e3);
        }
        found.then_some(u)
    };
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(text.trim())
        && let Some(u) = from(&v)
    {
        return Some(u);
    }
    // Last line first: usage arrives at the end of a stream.
    for line in text.lines().rev() {
        let line = line.trim();
        let json = line.strip_prefix("data:").map(str::trim).unwrap_or(line);
        if json.is_empty() || json == "[DONE]" {
            continue;
        }
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(json)
            && let Some(u) = from(&v)
        {
            return Some(u);
        }
    }
    None
}

/// How a response ended, as far as the scheduler cares: did the model ask the
/// client to run tools (a follow-up request is coming in seconds) or did it
/// finish its answer (the conversation now waits on a human)?
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Finish {
    /// `finish_reason: "tool_calls"`, or tool calls seen in the tail.
    ToolCalls,
    /// The answer is complete (`stop`, `length`, Ollama's `done_reason`) and
    /// no tool call was seen.
    Stop,
}

/// How the response whose body ends in `tail` finished — `None` when the tail
/// carries no verdict (unknown is never treated as [`Finish::Stop`]).
///
/// OpenAI-style bodies and SSE chunks carry `choices[].finish_reason`;
/// Ollama's native API carries `done_reason` and puts tool calls in
/// `message.tool_calls`, so any non-empty `tool_calls` array in the tail also
/// counts: some servers report `stop` on a turn that did call tools.
pub fn parse_finish(tail: &[u8]) -> Option<Finish> {
    let text = String::from_utf8_lossy(tail);
    let mut reason: Option<String> = None;
    let mut tools = false;
    let has_tools = |o: Option<&serde_json::Value>| {
        o.and_then(|m| m.get("tool_calls"))
            .and_then(|t| t.as_array())
            .is_some_and(|a| !a.is_empty())
    };
    let mut scan = |v: &serde_json::Value| {
        if let Some(choices) = v.get("choices").and_then(|c| c.as_array()) {
            for c in choices {
                if let Some(r) = c.get("finish_reason").and_then(|r| r.as_str()) {
                    reason = Some(r.to_string());
                }
                tools |= has_tools(c.get("delta")) || has_tools(c.get("message"));
            }
        }
        if let Some(r) = v.get("done_reason").and_then(|r| r.as_str()) {
            reason = Some(r.to_string());
        }
        tools |= has_tools(v.get("message"));
    };
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(text.trim()) {
        scan(&v);
    } else {
        for line in text.lines() {
            let line = line.trim();
            let json = line.strip_prefix("data:").map(str::trim).unwrap_or(line);
            if json.is_empty() || json == "[DONE]" {
                continue;
            }
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(json) {
                scan(&v);
            }
        }
    }
    if tools || reason.as_deref() == Some("tool_calls") {
        Some(Finish::ToolCalls)
    } else {
        reason.map(|_| Finish::Stop)
    }
}

// ------------------------------------------------------------- live runs

/// One request being served right now.
#[derive(Clone, Debug)]
pub struct Run {
    pub tenant: String,
    /// API key label (or id); `none` for requests without a tenant key.
    pub key: String,
    pub model: String,
    pub backend: String,
    pub started: std::time::Instant,
    /// Absolute dispatch and first-token times (unix ms), captured where they
    /// happen. The live Overview prints these instead of back-computing stage
    /// times from elapsed seconds, so a stage line in the UI is a measured fact.
    pub dispatch_ms: u64,
    pub first_token_ms: Option<u64>,
    /// Seconds it waited in the queue before dispatch.
    pub waited_secs: f64,
    pub first_byte: Option<std::time::Instant>,
    /// First generated token (streams only); `None` while prefilling.
    pub first_token: Option<std::time::Instant>,
    /// Generated tokens so far, estimated from the stream (see
    /// [`estimate_stream_tokens`]).
    pub tokens: u64,
    /// Prompt tokens the request probably carries, estimated from the request
    /// body size (bytes ÷ 4) at dispatch — the real count only arrives with
    /// the response usage. Used to size capacity segments.
    pub est_prompt_tokens: u64,
    /// Conversation tag for the session views (see [`crate::dispatcher::SessionKey::tag`]).
    pub session: Option<String>,
    /// Human label the client sent for that conversation; display only.
    pub session_label: Option<String>,
    /// Scheduling level this request is being served at.
    pub priority: &'static str,
    /// Correlation id of the request (see [`crate::dispatcher::LogEvent::rid`]),
    /// so the live Overview row can jump to the request's log round.
    pub rid: u64,
}

/// Requests in progress, for the live views (`/metrics` gauges, the web
/// UI's "Running now"). A leaf lock.
#[derive(Default)]
pub struct Runs {
    inner: Mutex<BTreeMap<u64, Run>>,
    seq: std::sync::atomic::AtomicU64,
}

impl Runs {
    /// Register a run; it is removed when the returned guard drops, so every
    /// exit path (finished, tenant gone, backend error, panic) clears it.
    ///
    /// Eleven arguments is a lot, and they are all one thing: the labels the run
    /// is published under. Bundling them would mean the caller building a struct
    /// at the same distance from the same eleven fields, so they stay as they
    /// are and the count is stated rather than hidden.
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        &self,
        tenant: &str,
        key: &str,
        model: &str,
        backend: &str,
        waited_secs: f64,
        est_prompt_tokens: u64,
        session: Option<&str>,
        session_label: Option<String>,
        priority: &'static str,
        rid: u64,
        dispatch_ms: u64,
    ) -> RunGuard<'_> {
        let id = self.seq.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.inner.lock_or_recover().insert(
            id,
            Run {
                tenant: tenant.to_string(),
                key: key.to_string(),
                model: model.to_string(),
                backend: backend.to_string(),
                started: std::time::Instant::now(),
                dispatch_ms,
                first_token_ms: None,
                waited_secs,
                first_byte: None,
                first_token: None,
                tokens: 0,
                est_prompt_tokens,
                session: session.map(str::to_string),
                session_label,
                priority,
                rid,
            },
        );
        RunGuard { runs: self, id }
    }

    /// Oldest first.
    pub fn list(&self) -> Vec<Run> {
        self.inner.lock_or_recover().values().cloned().collect()
    }
}

pub struct RunGuard<'a> {
    runs: &'a Runs,
    id: u64,
}

impl RunGuard<'_> {
    pub fn update(&self, f: impl FnOnce(&mut Run)) {
        if let Some(r) = self.runs.inner.lock_or_recover().get_mut(&self.id) {
            f(r);
        }
    }
}

impl Drop for RunGuard<'_> {
    fn drop(&mut self) {
        self.runs.inner.lock_or_recover().remove(&self.id);
    }
}

/// Generated tokens in a streamed chunk, estimated as the number of
/// non-empty text fields it carries: OpenAI `content` / `reasoning_content`
/// deltas and `text` (completions), Ollama `content` / `response`. Streaming
/// servers send about one token per event, so this tracks a run while it is
/// going; the exact count from the final usage tops it up when it ends.
pub fn estimate_stream_tokens(chunk: &[u8]) -> u64 {
    // `content"` also matches `reasoning_content`.
    const KEYS: &[&[u8]] = &[b"content\"", b"\"response\"", b"\"text\""];
    let skip_ws = |mut i: usize| {
        while chunk.get(i).is_some_and(|b| b.is_ascii_whitespace()) {
            i += 1;
        }
        i
    };
    let mut n = 0;
    for key in KEYS {
        let mut from = 0;
        while let Some(pos) = chunk[from..].windows(key.len()).position(|w| w == *key) {
            from += pos + key.len();
            // A string value (`"key": "…"`, with or without spaces); an
            // empty one (`"content":""`) is not a token.
            let colon = skip_ws(from);
            if chunk.get(colon) != Some(&b':') {
                continue;
            }
            let quote = skip_ws(colon + 1);
            if chunk.get(quote) == Some(&b'"') && chunk.get(quote + 1) != Some(&b'"') {
                n += 1;
            }
        }
    }
    n
}

/// Whether a streamed chunk carries generated output of ANY kind: text, a
/// thinking delta, or a tool call. The prefill is over when the first one
/// arrives; the role-only opening chunk some engines send at once is not output.
pub fn is_generated_output(chunk: &[u8]) -> bool {
    if estimate_stream_tokens(chunk) > 0 {
        return true;
    }
    // `"key": <value>` where the value opens with `open` and is not empty.
    let has = |key: &[u8], open: u8, close: u8| {
        let mut from = 0;
        while let Some(pos) = chunk[from..].windows(key.len()).position(|w| w == key) {
            from += pos + key.len();
            let mut rest = chunk[from..]
                .iter()
                .copied()
                .filter(|b| !b.is_ascii_whitespace());
            if rest.next() == Some(b':')
                && rest.next() == Some(open)
                && rest.next().is_some_and(|b| b != close)
            {
                return true;
            }
        }
        false
    };
    has(b"\"tool_calls\"", b'[', b']')
        || has(b"\"thinking\"", b'"', b'"')
        || has(b"\"reasoning\"", b'"', b'"')
        || has(b"\"partial_json\"", b'"', b'"')
        || chunk.windows(10).any(|w| w == b"\"tool_use\"")
}

/// Keep the last [`USAGE_TAIL_BYTES`] of a streamed body. Trims in batches so
/// a stream of small chunks does not shift the buffer on every chunk.
pub fn push_tail(tail: &mut Vec<u8>, chunk: &[u8]) {
    tail.extend_from_slice(chunk);
    if tail.len() > 2 * USAGE_TAIL_BYTES {
        let cut = tail.len() - USAGE_TAIL_BYTES;
        tail.drain(..cut);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_output_is_text_thinking_or_a_tool_call() {
        for out in [
            r#"data: {"choices":[{"delta":{"content":"hi"}}]}"#,
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0}]}}]}"#,
            r#"{"message":{"role":"assistant","content":"","tool_calls":[{"function":{}}]}}"#,
            r#"{"message":{"content":"","thinking":"hm"}}"#,
            r#"data: {"type":"content_block_start","content_block":{"type":"tool_use"}}"#,
        ] {
            assert!(is_generated_output(out.as_bytes()), "{out}");
        }
        for not in [
            r#"data: {"choices":[{"delta":{"role":"assistant","content":""}}]}"#,
            r#"{"message":{"content":"","thinking":"","tool_calls":[]}}"#,
            r#"data: {"type":"message_start","message":{"content":[]}}"#,
        ] {
            assert!(!is_generated_output(not.as_bytes()), "{not}");
        }
    }

    #[test]
    fn parse_finish_reads_the_end_of_a_turn() {
        // OpenAI / llama.cpp SSE: the verdict is in the last choice chunk.
        let sse_tools = b"data: {\"choices\":[{\"delta\":{\"content\":\"x\"}}]}\n\ndata: {\"choices\":[{\"finish_reason\":\"tool_calls\",\"delta\":{}}]}\n\ndata: [DONE]\n\n";
        assert_eq!(parse_finish(sse_tools), Some(Finish::ToolCalls));
        let sse_stop = b"data: {\"choices\":[{\"finish_reason\":\"stop\",\"delta\":{}}],\"timings\":{\"prompt_n\":5}}\n\ndata: [DONE]\n\n";
        assert_eq!(parse_finish(sse_stop), Some(Finish::Stop));
        // A server that says `stop` but did stream a tool call: tools win.
        let mixed = b"data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0}]}}]}\n\ndata: {\"choices\":[{\"finish_reason\":\"stop\",\"delta\":{}}]}\n\n";
        assert_eq!(parse_finish(mixed), Some(Finish::ToolCalls));
        // Non-streamed OpenAI body.
        let body = br#"{"choices":[{"message":{"role":"assistant","content":"hi"},"finish_reason":"length"}]}"#;
        assert_eq!(parse_finish(body), Some(Finish::Stop));
        // Ollama native NDJSON: tool calls in `message`, verdict in `done_reason`.
        let ollama = b"{\"message\":{\"role\":\"assistant\",\"tool_calls\":[{\"function\":{\"name\":\"bash\"}}]},\"done\":false}\n{\"message\":{\"content\":\"\"},\"done\":true,\"done_reason\":\"stop\"}\n";
        assert_eq!(parse_finish(ollama), Some(Finish::ToolCalls));
        let ollama_stop = b"{\"message\":{\"content\":\"\"},\"done\":true,\"done_reason\":\"stop\"}\n";
        assert_eq!(parse_finish(ollama_stop), Some(Finish::Stop));
        // Nothing to go on (cut tail, empty tool list): unknown, never Stop.
        assert_eq!(parse_finish(b"data: {\"choices\":[{\"delta\":{\"content\":\"x\"}}]}\n"), None);
        assert_eq!(parse_finish(b""), None);
    }

    #[test]
    fn counters_and_histograms_render() {
        let m = Metrics::new();
        m.inc(&REQUESTS, &["alice", "llama3", "/api/chat", "ok"], 1.0);
        m.inc(&REQUESTS, &["alice", "llama3", "/api/chat", "ok"], 2.0);
        m.observe(&TTFB, &["llama3", "a:1"], 0.07);
        m.observe(&TTFB, &["llama3", "a:1"], 99.0);
        let mut out = String::new();
        m.render_recorded(&mut out);
        assert!(out.contains("# TYPE llmherd_requests_total counter"));
        assert!(out.contains(
            "llmherd_requests_total{tenant=\"alice\",model=\"llama3\",endpoint=\"/api/chat\",outcome=\"ok\"} 3"
        ));
        assert!(out.contains("llmherd_time_to_first_byte_seconds_bucket{model=\"llama3\",backend=\"a:1\",le=\"0.05\"} 0"));
        assert!(out.contains("llmherd_time_to_first_byte_seconds_bucket{model=\"llama3\",backend=\"a:1\",le=\"0.1\"} 1"));
        assert!(out.contains("llmherd_time_to_first_byte_seconds_bucket{model=\"llama3\",backend=\"a:1\",le=\"+Inf\"} 2"));
        assert!(out.contains(
            "llmherd_time_to_first_byte_seconds_sum{model=\"llama3\",backend=\"a:1\"} 99.07"
        ));
        assert!(out.contains(
            "llmherd_time_to_first_byte_seconds_count{model=\"llama3\",backend=\"a:1\"} 2"
        ));
        // Families with no data still declare themselves.
        assert!(out.contains("# TYPE llmherd_tokens_total counter"));
    }

    #[test]
    fn touch_creates_zero_series() {
        let m = Metrics::new();
        m.touch(&TOKENS, &["dm", "qwen", "b:1", "completion"]);
        m.touch_histogram(&DURATION, &["qwen", "b:1"]);
        let mut out = String::new();
        m.render_recorded(&mut out);
        assert!(out.contains(
            r#"llmherd_tokens_total{tenant="dm",model="qwen",backend="b:1",kind="completion"} 0"#
        ));
        assert!(
            out.contains(
                r#"llmherd_request_duration_seconds_count{model="qwen",backend="b:1"} 0"#
            )
        );
        assert!(out.contains(
            r#"llmherd_request_duration_seconds_bucket{model="qwen",backend="b:1",le="+Inf"} 0"#
        ));
    }

    #[test]
    fn stream_token_estimate() {
        let sse = b"data: {\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":\"\"}}]}\n\ndata: {\"choices\":[{\"delta\":{\"reasoning_content\":\"Let\"}}]}\n\ndata: {\"choices\":[{\"delta\":{\"content\":\"Hi\"}}]}\n\n";
        assert_eq!(
            estimate_stream_tokens(sse),
            2,
            "empty role delta does not count"
        );
        let ollama = b"{\"message\":{\"role\":\"assistant\",\"content\":\"He\"},\"done\":false}\n{\"response\":\"llo\",\"done\":false}\n";
        assert_eq!(estimate_stream_tokens(ollama), 2);
        assert_eq!(estimate_stream_tokens(b"{\"error\":\"x\"}"), 0);
        // Python servers put a space after the colon.
        let spaced = b"data: {\"choices\": [{\"delta\": {\"role\": \"assistant\", \"content\": \"\"}}]}\n\ndata: {\"choices\": [{\"delta\": {\"reasoning_content\": \" request\"}}]}\n\ndata: {\"choices\": [{\"delta\": {\"content\": \"Hi\"}}]}\n\n";
        assert_eq!(estimate_stream_tokens(spaced), 2);
        // A content-parts array is not generated text.
        assert_eq!(estimate_stream_tokens(br#"{"content": [{"type": "text"}]}"#), 0);
    }

    #[test]
    fn runs_clear_on_drop_and_show_as_gauges() {
        let runs = Runs::default();
        {
            let g = runs.start("dm", "laptop", "qwen", "b:1", 0.5, 1_000, None, None, "normal", 1, 1_700_000_000_000);
            g.update(|r| r.tokens += 5);
            let l = runs.list();
            assert_eq!((l.len(), l[0].tokens), (1, 5));
        }
        assert!(runs.list().is_empty());
    }

    #[test]
    fn label_values_are_escaped() {
        let m = Metrics::new();
        m.inc(&REQUEST_BYTES, &["we\"ird\\id\n", "m"], 5.0);
        let mut out = String::new();
        m.render_recorded(&mut out);
        assert!(out.contains(r#"tenant="we\"ird\\id\n""#), "{out}");
    }

    #[test]
    fn tenant_and_model_labels_are_capped() {
        let m = Metrics::new();
        for i in 0..MAX_LABEL_VALUES + 5 {
            m.inc(&REQUEST_BYTES, &[&format!("c{i}"), "m"], 1.0);
        }
        let mut out = String::new();
        m.render_recorded(&mut out);
        assert!(out.contains("llmherd_request_bytes_total{tenant=\"other\",model=\"m\"} 5"));
        // A value seen before the cap keeps its own series.
        m.inc(&REQUEST_BYTES, &["c0", "m"], 1.0);
        let mut out = String::new();
        m.render_recorded(&mut out);
        assert!(out.contains("llmherd_request_bytes_total{tenant=\"c0\",model=\"m\"} 2"));
    }

    #[test]
    fn usage_from_each_response_shape() {
        let tokens = |b: &[u8]| parse_usage(b).map(|u| (u.prompt, u.completion));
        // OpenAI / llama.cpp, non-streaming.
        let openai = br#"{"id":"x","choices":[],"usage":{"prompt_tokens":12,"completion_tokens":34,"total_tokens":46}}"#;
        assert_eq!(tokens(openai), Some((12, 34)));
        // Ollama, non-streaming.
        let ollama = br#"{"model":"llama3","done":true,"prompt_eval_count":7,"eval_count":9}"#;
        assert_eq!(tokens(ollama), Some((7, 9)));
        // Ollama NDJSON stream; the tail starts mid-line.
        let ndjson = b"ent\":\"Hi\"},\"done\":false}\n{\"message\":{\"content\":\"!\"},\"done\":false}\n{\"done\":true,\"prompt_eval_count\":3,\"eval_count\":5}\n";
        assert_eq!(tokens(ndjson), Some((3, 5)));
        // OpenAI SSE with usage in the last chunk.
        let sse = b"data: {\"choices\":[{\"delta\":{\"content\":\"a\"}}]}\n\ndata: {\"choices\":[],\"usage\":{\"prompt_tokens\":4,\"completion_tokens\":6}}\n\ndata: [DONE]\n\n";
        assert_eq!(tokens(sse), Some((4, 6)));
        // llama.cpp stream: no usage, but `timings` in the last chunk
        // (captured from a real llama.cpp b11347 server).
        let llama = b"data: {\"choices\":[{\"delta\":{\"content\":\"!\"}}]}\n\ndata: {\"choices\":[{\"finish_reason\":\"stop\",\"delta\":{}}],\"timings\":{\"cache_n\":13,\"prompt_n\":5,\"prompt_ms\":63.5,\"predicted_n\":4,\"predicted_ms\":36.9}}\n\ndata: [DONE]\n\n";
        assert_eq!(tokens(llama), Some((18, 4)));
        // SSE without usage: unknown, not zero.
        let bare = b"data: {\"choices\":[{\"delta\":{\"content\":\"a\"}}]}\n\ndata: [DONE]\n\n";
        assert_eq!(parse_usage(bare), None);
    }

    #[test]
    fn usage_timings() {
        // llama.cpp: prefill = prompt_ms over newly evaluated prompt_n.
        let llama = b"data: {\"choices\":[],\"timings\":{\"cache_n\":13,\"prompt_n\":5,\"prompt_ms\":63.5,\"predicted_n\":4,\"predicted_ms\":40.0}}\n\ndata: [DONE]\n\n";
        let u = parse_usage(llama).unwrap();
        assert_eq!((u.prompt_eval, u.prompt_secs, u.gen_secs), (Some(5), Some(0.0635), Some(0.04)));
        // llama.cpp non-streamed: usage and timings side by side.
        let both = br#"{"usage":{"prompt_tokens":18,"completion_tokens":4},"timings":{"prompt_n":5,"prompt_ms":50,"predicted_ms":80}}"#;
        let u = parse_usage(both).unwrap();
        assert_eq!((u.prompt, u.completion, u.gen_secs), (18, 4, Some(0.08)));
        // Ollama: nanoseconds; loading counts towards prefill.
        let ollama = br#"{"done":true,"prompt_eval_count":7,"eval_count":9,"prompt_eval_duration":200000000,"load_duration":100000000,"eval_duration":300000000}"#;
        let u = parse_usage(ollama).unwrap();
        assert_eq!(u.prompt_eval, Some(7));
        assert!((u.prompt_secs.unwrap() - 0.3).abs() < 1e-9);
        assert_eq!(u.gen_secs, Some(0.3));
        // OpenAI usage only: no timings.
        let openai = br#"{"usage":{"prompt_tokens":1,"completion_tokens":2}}"#;
        let u = parse_usage(openai).unwrap();
        assert_eq!((u.prompt_secs, u.gen_secs, u.prompt_eval), (None, None, None));
    }

    #[test]
    fn cache_waste_counters_render() {
        let m = Metrics::new();
        m.inc(&CACHE_WASTE_SECONDS, &["alice", "llama3", "b:1"], 42.5);
        m.inc(&CACHE_WASTE_EVENTS, &["b:1"], 1.0);
        let mut out = String::new();
        m.render_recorded(&mut out);
        assert!(out.contains(
            "llmherd_cache_waste_seconds_total{tenant=\"alice\",model=\"llama3\",backend=\"b:1\"} 42.5"
        ));
        assert!(out.contains("llmherd_cache_waste_events_total{backend=\"b:1\"} 1"));
    }

    #[test]
    fn tail_keeps_the_end() {
        let mut t = Vec::new();
        for _ in 0..100 {
            push_tail(&mut t, &[b'x'; 1000]);
        }
        push_tail(&mut t, b"END");
        assert!(t.len() <= 2 * USAGE_TAIL_BYTES);
        assert!(t.len() >= USAGE_TAIL_BYTES);
        assert!(t.ends_with(b"END"));
    }
}
