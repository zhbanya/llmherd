//! `GET /ui/api/overview?window=Nm|Nh&tenants=a,b&backends=..&models=..&mode=key`:
//! the Overview page's numbers, computed from the rolling history in
//! [`crate::stats`] plus the live state, narrowed by the filter modal's scope.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use axum::{
    Json,
    extract::{Query, State},
};
use serde::{Deserialize, Serialize};

use crate::dispatcher::{AppState, model_label_in, model_routable};
use crate::lock::LockExt;
use crate::metrics::backend_label;
use crate::snapshot;
use crate::stats::{self, Agg, SPARK_BUCKETS, Summary, buckets, group_by};

/// Rows of the tenants table and markers on the activity chart.
const MAX_TENANTS: usize = 50;
const MAX_MARKERS: usize = 100;
const MAX_QUEUE: usize = 100;
/// Conversations the Requests table's finished list carries, newest first.
/// The cap is on conversations, not requests: a request cap cut a busy
/// conversation at whichever request happened to be the hundredth, so the
/// Activity panel showed a fragment of what the Logs page showed whole.
const MAX_RECENT_CONVS: usize = 30;
/// Row budget for that list (it is polled every second). A conversation that
/// would overflow it is left out whole rather than cut; the newest one is
/// always sent whole.
const MAX_RECENT_ROWS: usize = 1500;

/// The finished requests the Requests table shows, newest first: every row of
/// the newest conversations (by latest activity) in the window. A conversation
/// is one tenant + session tag; a request without a tag stands alone.
fn pick_recent(finished: &[stats::Finished]) -> Vec<&stats::Finished> {
    let conv = |i: usize| -> (&str, Option<&str>, usize) {
        let f = &finished[i];
        match f.session.as_deref() {
            Some(s) => (f.tenant.as_str(), Some(s), 0),
            None => (f.tenant.as_str(), None, i),
        }
    };
    let mut sizes: HashMap<(&str, Option<&str>, usize), usize> = HashMap::new();
    for i in 0..finished.len() {
        *sizes.entry(conv(i)).or_default() += 1;
    }
    let mut admitted: HashSet<(&str, Option<&str>, usize)> = HashSet::new();
    let mut rows = 0;
    for i in (0..finished.len()).rev() {
        if admitted.len() >= MAX_RECENT_CONVS {
            break;
        }
        let k = conv(i);
        if admitted.contains(&k) {
            continue;
        }
        let n = sizes[&k];
        if !admitted.is_empty() && rows + n > MAX_RECENT_ROWS {
            break;
        }
        rows += n;
        admitted.insert(k);
    }
    (0..finished.len())
        .rev()
        .filter(|&i| admitted.contains(&conv(i)))
        .map(|i| &finished[i])
        .collect()
}
/// Fixed lane bucket widths, chosen so the bar count stays ~30–60 and edges
/// land on round multiples: 5 min→10 s, 15 min→30 s, 1 h→60 s; longer
/// windows widen the bucket to keep the count near 30.
fn lane_bucket_secs(window_secs: u64) -> u64 {
    match window_secs {
        300 => 10,
        3600 => 60,
        w if w > 3600 => w.div_ceil(SPARK_BUCKETS as u64).max(60),
        _ => 30,
    }
}

/// Overview never draws more than this, however long the retention is —
/// the window the (rolling or custom) interval is capped at.
const MAX_WINDOW_MS: u64 = 24 * 3_600_000;

#[derive(Deserialize, Default)]
pub struct OverviewQuery {
    /// `5m`, `15m`, `1h`, or any `Nm`/`Nh` up to 24 h (the retention window).
    window: Option<String>,
    /// Custom interval start (epoch ms). With `to`, answers that span
    /// instead of a rolling `window` (see [`resolve_span`]).
    from: Option<u64>,
    /// Custom interval end (epoch ms), clamped to now.
    to: Option<u64>,
    /// Legacy single-tenant filter (kept: `tenants` supersedes it).
    tenant: Option<String>,
    /// Comma-separated tenant selection. A bare name matches every key of
    /// that tenant; `name\tkeylabel` matches one key (label mode).
    tenants: Option<String>,
    /// Comma-separated backend labels.
    backends: Option<String>,
    /// Comma-separated model names.
    models: Option<String>,
    /// `key` groups the tenant table and lane segments by tenant + key label.
    mode: Option<String>,
}

/// The Overview filter selection: `None` on every axis means "everything".
#[derive(Default)]
struct Scope {
    tenants: Option<HashSet<String>>,
    backends: Option<HashSet<String>>,
    models: Option<HashSet<String>>,
}

impl Scope {
    /// `entry` is a bare tenant name (matches any key) or `name\tkeylabel`.
    fn tenant_ok(&self, tenant: &str, key: &str) -> bool {
        self.tenants.as_ref().is_none_or(|s| {
            s.contains(tenant) || s.contains(&format!("{tenant}\t{key}"))
        })
    }
    /// Whether the tenant name (any key) is in scope — for per-user gauges
    /// that cannot be split per key.
    fn tenant_name_ok(&self, tenant: &str) -> bool {
        self.tenants.as_ref().is_none_or(|s| {
            s.contains(tenant) || s.iter().any(|e| e.starts_with(&format!("{tenant}\t")))
        })
    }
    fn model_ok(&self, m: &str) -> bool {
        self.models.as_ref().is_none_or(|s| s.contains(m))
    }
    fn backend_ok(&self, b: &str) -> bool {
        self.backends.as_ref().is_none_or(|s| s.contains(b))
    }
}

fn csv(v: Option<&str>) -> Option<HashSet<String>> {
    v.map(|s| s.split(',').filter(|x| !x.is_empty()).map(str::to_string).collect())
}

#[derive(Serialize)]
pub struct OverviewView {
    window_secs: u64,
    /// The window actually answered: its ends (epoch ms). A rolling window
    /// runs `now − window_secs` → `now`; a custom `from`/`to` request gets
    /// the clamped span back, so a label can name what was drawn.
    from_ms: u64,
    to_ms: u64,
    /// The configured Activity retention (`settings.history_hours`) — what
    /// the UI's window picker caps its presets and hint text at.
    history_hours: u64,
    now_ms: u64,
    /// Aligned start / width of the activity lane scale (bucket edges are
    /// multiples of the width since the epoch, so bars do not slide). Lanes
    /// and markers are placed on this scale.
    lane_from_ms: u64,
    lane_span_ms: u64,
    status: StatusView,
    backends: Vec<BackendStats>,
    tenants: Vec<TenantStats>,
    queue: Vec<Waiting>,
    /// One swimlane per backend with activity in the window.
    lanes: Vec<Lane>,
    /// Finished requests, newest first — the "All" mode of the Requests table.
    recent: Vec<Recent>,
    /// The reviews running on the backends right now. A review is not proxy
    /// traffic and never reaches the request log; Overview sees it here and
    /// draws it as its own pill, graph row and Details unit.
    reviewing: Vec<Reviewing>,
}

#[derive(Serialize)]
struct StatusView {
    backends_total: usize,
    backends_online: usize,
    /// Slots of the online backends.
    capacity: u32,
    running: usize,
    free: usize,
    queued: usize,
    oldest_wait_secs: Option<f64>,
    /// Model loads/unloads in progress.
    loading: Vec<LoadingView>,
    /// Finished requests that count as proxy/backend errors.
    errors: u64,
    error_pct: Option<f64>,
    /// Requests that completed in the window (the top bar's windowed `Done`).
    done: u64,
    /// Requests dropped in the window — same outcomes as the lifetime `Drop`
    /// counter: timeout, blocked, tenant gone, backend error (not 429s).
    dropped: u64,
    /// Conversations that compacted in the window. Counted per conversation, not
    /// per summarization request: pi (and OpenClaw) send a second one for a split
    /// turn seconds later, and that is still one compaction of one thread.
    compactions: usize,
    /// Conversations currently running or waiting above `normal` priority.
    priority_sessions: usize,
    /// Operator pins as `(session tag, level)`. The UI shows a session's pin
    /// rather than the level the request in that row happened to run at, so a
    /// click visibly sticks — the level on a finished row is history.
    pins: Vec<(String, &'static str)>,
}

#[derive(Serialize)]
struct LoadingView {
    backend: String,
    verb: String,
    model: String,
}

/// One running review job, as Overview draws it. `backend` carries what
/// [`crate::review`] claimed the job on — the backend name when it has one,
/// else its label — the same handle the Capacity rows and graph groups go by.
#[derive(Serialize)]
struct Reviewing {
    id: String,
    backend: String,
    model: String,
    prompt_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    rule_name: Option<String>,
    auto: bool,
    /// The conversation's own label (`X-Session-Name`) when it sent one.
    #[serde(skip_serializing_if = "Option::is_none")]
    label: Option<String>,
    /// Conversation identity (`user#session-tag`); the UI names the review
    /// from `label` or the tag out of this when the label is absent.
    conv_key: String,
    user: String,
    started_ms: u64,
}

#[derive(Serialize)]
struct BackendStats {
    idx: usize,
    label: String,
    name: Option<String>,
    online: bool,
    api_type: &'static str,
    running: usize,
    max: u32,
    free: usize,
    /// Percent of the KV cache free, when the server reports it — the free
    /// segments of the capacity row scale by it (uniform split otherwise).
    kv_free_pct: Option<u8>,
    /// Scheduler serving this backend: `fair` (today's path) or `lease`.
    scheduler: &'static str,
    /// Lease board (lease mode only): one chip per slot — its state, holder
    /// label, predicted return or remaining park grace in seconds. The
    /// rendering lands with the UI slice; the payload is additive.
    slots: Vec<serde_json::Value>,
    /// Stall badges of waiting lease requests: session, code and numbers.
    stalls: Vec<serde_json::Value>,
    /// Scheduler evictions spent from the anti-thrash budget in the last
    /// 10 minutes.
    evictions_10m: usize,
    /// Warm overview fields (lease mode): the entry-limit suggestion and the
    /// warm accuracy — fed from the warm-guess scoring once scored.
    warm: serde_json::Value,
    /// Waste fields (lease mode): the windowed shares (`waste_1m`, `waste_15m`,
    /// `waste_60m`), `waste_of_busy`, the warm accuracy and the KV headroom —
    /// null for fair backends (waste is not collected there).
    waste: serde_json::Value,
    loading: Option<LoadingView>,
    #[serde(flatten)]
    stats: Summary,
    /// Generated tokens per second of requests finished in each bucket.
    spark: Vec<Option<f64>>,
}

#[derive(Serialize)]
struct TenantStats {
    id: String,
    registered: bool,
    running: usize,
    queued: usize,
    #[serde(flatten)]
    stats: Summary,
    /// Share of the slot time used in the window (running requests included).
    share: f64,
}

#[derive(Serialize)]
struct Waiting {
    tenant: String,
    /// API key label (or id), `none` when keyless — the label mode suffix.
    key: String,
    model: String,
    waited_secs: f64,
    /// 1-based position in the tenant's own queue.
    pos: usize,
    /// Backends that list the model and serve it under the model policy.
    backends: Vec<usize>,
    /// Prompt tokens estimated from the request body (bytes ÷ 4).
    est_prompt_tokens: u64,
    /// Conversation tag for the session views; `None` when there is none.
    session: Option<String>,
    /// Human label the client sent for that conversation; display only.
    session_label: Option<String>,
    /// Scheduling level this request waits at.
    priority: &'static str,
    /// Log correlation id, so the row can jump to the request's log round.
    rid: u64,
}

/// One backend's swimlane: occupancy per time bucket, plus what to flag.
#[derive(Serialize)]
struct Lane {
    idx: usize,
    label: String,
    online: bool,
    free: usize,
    max: u32,
    /// Requests served or attempted in the window.
    requests: u64,
    /// Highest number of requests running at the same instant in the window.
    peak_run: u32,
    /// Highest number waiting at the same instant (0 most of the time).
    peak_wait: u32,
    /// One bucket per [`lane_bucket_secs`] width, oldest first; each holds the
    /// tenant segments to stack bottom-up as they were at the bucket's busiest
    /// instant (empty bucket = `[]`, so the axis stays full width).
    buckets: Vec<Vec<LaneSeg>>,
    markers: Vec<Marker>,
}

/// One tenant's contribution to one bucket; `running` stacks below `waiting`.
#[derive(Serialize, Debug, PartialEq)]
struct LaneSeg {
    tenant: String,
    running: u32,
    waiting: u32,
}

#[derive(Clone, Serialize)]
struct Marker {
    at_ms: u64,
    outcome: &'static str,
    /// Backend HTTP status, for errors the backend answered with a 5xx.
    status: Option<u16>,
    tenant: String,
    model: String,
}

/// One finished request for the Requests table's "All" mode.
#[derive(Serialize)]
struct Recent {
    at_ms: u64,
    tenant: String,
    model: String,
    backend: Option<String>,
    outcome: &'static str,
    /// [`Finished::is_error`] — the badge call, decided once server-side.
    error: bool,
    status: Option<u16>,
    waited_secs: Option<f64>,
    /// API key label (or id), `none` when keyless — the label mode suffix.
    key: String,
    prompt_tokens: u64,
    prefill_secs: Option<f64>,
    prefill_tokens: Option<u64>,
    /// Seconds spent generating (decode) — the Gen time column.
    gen_secs: Option<f64>,
    /// Conversation tag of the finished request; `None` when there was none.
    session: Option<String>,
    /// Human label the client sent for that conversation; display only.
    session_label: Option<String>,
    /// Scheduling level the request was served at.
    priority: &'static str,
    /// What this request was: `Some("compaction")` for a client's summarization
    /// call, `Some("post-compact")` for the turn right after one; `None` for
    /// ordinary traffic (see [`crate::classify`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    kind: Option<&'static str>,
    /// How a compaction was attached to this conversation (`recency`,
    /// `recency, clear among 3`, `client header`); `None` when unlinked, so the
    /// UI can say so instead of implying certainty.
    #[serde(skip_serializing_if = "Option::is_none")]
    link: Option<String>,
    /// Log correlation id, so the row can jump to the request's log round.
    /// `None` for model-load records, which were never proxied requests.
    #[serde(skip_serializing_if = "Option::is_none")]
    rid: Option<u64>,
    /// Absolute stage times (unix ms) as they were measured. The Details
    /// timeline and the log viewer draw from these and only fall back to
    /// duration maths when a half is missing.
    stage: crate::convlog::StageMs,
    /// Tools the request's messages named; names the idle line before it.
    tools: Vec<String>,
    /// Share of the prompt served from the prefix cache, 0–100.
    cache_pct: Option<u8>,
    /// Prefill seconds lost to cache eviction; `None` when unmeasurable.
    waste_secs: Option<f64>,
    ttft_secs: Option<f64>,
    completion_tokens: u64,
    gen_tps: Option<f64>,
    /// Security-audit flags this request earned, worst first (absent = clean).
    /// A verdict arrives after the request is finished, which is exactly why
    /// the Activity panel is where a flag appears.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    flags: Vec<crate::audit::Flag>,
}

/// Items the scope selects on the tenant axis (per-request precision).
fn keep<T>(items: Vec<T>, scope: &Scope, ident: impl Fn(&T) -> (&str, &str)) -> Vec<T> {
    items
        .into_iter()
        .filter(|it| {
            let (c, k) = ident(it);
            scope.tenant_ok(c, k)
        })
        .collect()
}

fn window_secs(w: Option<&str>, max_secs: u64) -> u64 {
    let s = match w {
        Some(s) => s.trim().to_ascii_lowercase(),
        None => return 900.min(max_secs),
    };
    let (num, mult) = match s.strip_suffix('h') {
        Some(n) => (n, 3600),
        None => match s.strip_suffix('m') {
            Some(n) => (n, 60),
            None => (s.as_str(), 60), // a bare number reads as minutes
        },
    };
    num
        .parse::<u64>()
        .ok()
        .filter(|v| *v > 0)
        .map(|v| (v * mult).min(max_secs)) // nothing is kept longer than the history
        .unwrap_or(900.min(max_secs))
}

/// Resolve a custom `from`/`to` request to the span Overview can draw:
/// `to` never after now, `from` never before retention nor more than
/// 24 h behind `to`. `None` (no custom pair, a torn or backwards one, or a
/// span the clamping left empty) means "fall back to the rolling window".
fn resolve_span(
    from: Option<u64>,
    to: Option<u64>,
    now_ms: u64,
    history_ms: u64,
) -> Option<(u64, u64)> {
    let (f, t) = (from?, to?);
    if t <= f {
        return None;
    }
    let t = t.min(now_ms);
    let f = f.max(t.saturating_sub(MAX_WINDOW_MS)).max(now_ms.saturating_sub(history_ms));
    (f < t).then_some((f, t))
}

/// Percent of the prompt that did not need prefill (prefix-cache hit).
/// `None` when the backend reported no usage at all.
fn cache_pct(prompt_tokens: u64, prefill_tokens: Option<u64>) -> Option<u8> {
    let evaluated = prefill_tokens?;
    (prompt_tokens > 0)
        .then(|| (100.0 * (1.0 - evaluated.min(prompt_tokens) as f64 / prompt_tokens as f64)).round() as u8)
}

/// One tenant occupying one backend between two moments.
#[derive(Clone, Debug)]
struct Occ {
    tenant: String,
    from_ms: u64,
    to_ms: u64,
    waiting: bool,
}

/// How many requests were active at one instant, per bucket: the busiest
/// moment inside the bucket (peak concurrency always happens at an interval
/// start or at the bucket's own start), counted per tenant as running and
/// waiting. Bucket edges are multiples of `w_ms` since the epoch so they do
/// not slide between polls. A bucket never shows more running than the
/// backend ever held at one time — sequential requests do not stack.
fn stack_buckets(from_ms: u64, w_ms: u64, n: usize, occ: &[Occ]) -> (Vec<Vec<LaneSeg>>, u32, u32) {
    // Sorted endpoints: the number active at t is starts≤t minus ends≤t, so
    // the candidate scan costs a binary search per start instead of a rescan
    // of every interval (a busy hour here holds tens of thousands).
    let mut starts: Vec<u64> = occ.iter().map(|o| o.from_ms).collect();
    let mut ends: Vec<u64> = occ.iter().map(|o| o.to_ms).collect();
    starts.sort_unstable();
    ends.sort_unstable();
    let active = |t: u64| starts.partition_point(|f| *f <= t) - ends.partition_point(|e| *e <= t);
    let mut peak_run = 0;
    let mut peak_wait = 0;
    let buckets = (0..n)
        .map(|i| {
            let t0 = from_ms + i as u64 * w_ms;
            let t1 = t0 + w_ms;
            // Peak concurrency happens when an interval starts (or at t0).
            let mut best_t = t0;
            let mut best = active(t0);
            let cs = starts.partition_point(|f| *f < t0);
            let ce = starts.partition_point(|f| *f < t1);
            for &f in &starts[cs..ce] {
                let x = active(f);
                if x > best {
                    best = x;
                    best_t = f;
                }
            }
            let mut per: BTreeMap<&str, (u32, u32)> = BTreeMap::new();
            for o in occ {
                if o.from_ms <= best_t && best_t < o.to_ms {
                    let e = per.entry(o.tenant.as_str()).or_default();
                    if o.waiting {
                        e.1 += 1
                    } else {
                        e.0 += 1
                    }
                }
            }
            let bucket: Vec<LaneSeg> = per
                .iter()
                .map(|(tenant, (running, waiting))| LaneSeg {
                    tenant: (*tenant).to_string(),
                    running: *running,
                    waiting: *waiting,
                })
                .collect();
            peak_run = peak_run.max(bucket.iter().map(|s| s.running).sum());
            peak_wait = peak_wait.max(bucket.iter().map(|s| s.waiting).sum());
            bucket
        })
        .collect();
    (buckets, peak_run, peak_wait)
}

/// Finish one lane: `None` when the backend did nothing in the window.
/// `from_ms` is the aligned start of the first bucket; buckets are `w_ms` wide.
/// The wide argument list is the lane's own shape — backend identity, capacity,
/// activity and the window it is drawn over — so it is allowed to stay flat.
#[allow(clippy::too_many_arguments)]
fn build_lane(
    idx: usize,
    label: &str,
    online: bool,
    free: usize,
    max: u32,
    requests: u64,
    occ: &[Occ],
    mut markers: Vec<Marker>,
    from_ms: u64,
    w_ms: u64,
    n: usize,
) -> Option<Lane> {
    markers.sort_by_key(|m| m.at_ms);
    if occ.is_empty() && markers.is_empty() {
        return None;
    }
    let (buckets, peak_run, peak_wait) = stack_buckets(from_ms, w_ms, n, occ);
    Some(Lane {
        idx,
        label: label.to_string(),
        online,
        free,
        max,
        requests,
        peak_run,
        peak_wait,
        buckets,
        markers,
    })
}

/// One waiting request as the overview shows it: tenant, the model it asked for
/// and the one it will get, how long it has waited, its position and the queue
/// length, its session, and its priority with the moment it was queued.
type WaitingRow = (
    String,
    Option<String>,
    Option<String>,
    f64,
    usize,
    usize,
    Option<String>,
    Option<String>,
    &'static str,
    u64,
);

pub async fn get_overview(
    State(state): State<Arc<AppState>>,
    Query(q): Query<OverviewQuery>,
) -> Json<OverviewView> {
    let window = window_secs(q.window.as_deref(), state.stats.history_ms().min(MAX_WINDOW_MS) / 1000);
    let key_mode = q.mode.as_deref() == Some("key");
    let mut tenants = csv(q.tenants.as_deref());
    if tenants.is_none()
        && let Some(c) = q.tenant.as_deref().filter(|c| !c.is_empty())
    {
        tenants = Some(HashSet::from([c.to_string()]));
    }
    let scope = Scope { tenants, backends: csv(q.backends.as_deref()), models: csv(q.models.as_deref()) };
    // Display identity: in key mode a tenant is shown as `tenant:keylabel`.
    let disp = |tenant: &str, key: &str| -> String {
        if key_mode && key != "none" { format!("{tenant}:{key}") } else { tenant.to_string() }
    };
    let now = stats::now_ms();
    // A custom `from`/`to` answers its (clamped) span; otherwise the rolling
    // window runs `now − window` → `now`.
    let custom = resolve_span(q.from, q.to, now, state.stats.history_ms());
    let (from, to) = custom.unwrap_or((now.saturating_sub(window * 1000), now));
    let span_secs = ((to - from) / 1000).max(1);
    let bucket_secs = span_secs as f64 / SPARK_BUCKETS as f64;
    // Lane buckets are wall-clock aligned: fixed width per span, edges at
    // multiples of it. A rolling window ends in the bucket containing `now`;
    // a custom span anchors at its clamped `from`.
    let w_ms = lane_bucket_secs(span_secs) * 1000;
    let n = ((to - from) / w_ms).max(1) as usize;
    let lane_from = match custom {
        Some((f, _)) => f / w_ms * w_ms,
        None => now / w_ms * w_ms - (n as u64 - 1) * w_ms,
    };
    let finished = state
        .stats
        .finished_since(from)
        .into_iter()
        .filter(|f| {
            f.at_ms <= to
                && scope.tenant_ok(&f.tenant, &f.key)
                && scope.model_ok(&f.model)
                && f.backend.as_deref().is_none_or(|b| scope.backend_ok(b))
        })
        .collect::<Vec<_>>();
    let mut snap = snapshot::capture(&state, 0);
    // The per-user rows carry the live Queue/Running gauges, so they filter too
    // (by tenant name — a user row cannot be split per key).
    snap.users.retain(|u| scope.tenant_name_ok(&u.id));
    let runs = keep(state.runs.list(), &scope, |r| (&r.tenant, r.key.as_str()))
        .into_iter()
        .filter(|r| scope.model_ok(&r.model) && scope.backend_ok(&r.backend))
        .collect::<Vec<_>>();

    // Waiting requests, copied out under the queues lock and labelled
    // afterwards (that takes the backends lock).
    let waiting: Vec<WaitingRow> = state
        .queues
        .lock_or_recover()
        .iter()
        .filter(|(id, _)| scope.tenant_name_ok(id))
        .flat_map(|(tenant, q)| {
            q.iter().enumerate().map(move |(i, t)| {
                (
                    tenant.clone(),
                    t.requested_model.clone(),
                    t.key_label.clone(),
                    t.queued_at.elapsed().as_secs_f64(),
                    i + 1,
                    t.body.len(),
                    t.session_key.as_ref().map(|k| k.tag()),
                    t.session_label.clone(),
                    t.priority.as_str(),
                    t.rid,
                )
            })
        })
        .collect();
    let policy = state.model_policy();
    let mut queue: Vec<Waiting> = {
        let backends = state.backends.lock_or_recover();
        waiting
            .into_iter()
            .map(|(tenant, model, key_label, waited_secs, pos, body_len, session, session_label, priority, rid)| Waiting {
                backends: model
                    .as_deref()
                    .map(|m| {
                        backends
                            .iter()
                            .enumerate()
                            .filter(|(_, b)| model_routable(m, &b.available_models) && policy.served(m, &b.url))
                            .map(|(i, _)| i)
                            .collect()
                    })
                    .unwrap_or_default(),
                model: model_label_in(&backends, model.as_deref()),
                est_prompt_tokens: (body_len / 4) as u64,
                session,
                session_label,
                priority,
                key: crate::stats::key_or_none(&key_label),
                tenant,
                waited_secs,
                pos,
                rid,
            })
            .filter(|w| {
                scope.tenant_ok(&w.tenant, &w.key)
                    && scope.model_ok(&w.model)
                    // A waiting request belongs to a selected backend when any
                    // backend that could take it is selected.
                    && (scope.backends.is_none()
                        || w.backends.iter().any(|i| scope.backend_ok(&backend_label(&backends[*i].url))))
            })
            .collect()
    };
    queue.sort_by(|a, b| b.waited_secs.total_cmp(&a.waited_secs));
    let oldest_wait_secs = queue.first().map(|w| w.waited_secs);
    let queued_total = queue.len();
    queue.truncate(MAX_QUEUE);

    // --- backends
    let by_backend = group_by(&finished, |f| f.backend.clone());
    let loading_at = |idx: usize| {
        snap.active_ops.iter().find(|op| op.backend_idx == idx).map(|op| LoadingView {
            backend: backend_label(&snap.backends[idx].url),
            verb: op.verb.clone(),
            model: op.model.clone(),
        })
    };
    let backends: Vec<BackendStats> = snap
        .backends
        .iter()
        .enumerate()
        .map(|(idx, b)| {
            let label = backend_label(&b.url);
            let spark = buckets(
                from,
                to,
                finished
                    .iter()
                    .filter(|f| f.backend.as_deref() == Some(label.as_str()))
                    .map(|f| (f.at_ms, f.timing.completion_tokens)),
            )
            .iter()
            .map(|v| Some(v.iter().sum::<u64>() as f64 / bucket_secs))
            .collect();
            let (sched_mode, sched_slots, sched_stalls, sched_evictions, sched_warm) =
                scheduler_payload(&state, b);
            BackendStats {
                idx,
                name: b.name.clone(),
                online: b.is_online,
                api_type: b.api_type.display(),
                // Backend-wide when unfiltered; the tenant's own requests when
                // a tenant filter is on (free slots stay the backend's).
                running: if scope.tenants.is_some() {
                    runs.iter().filter(|r| r.backend == label).count()
                } else {
                    b.active_requests
                },
                max: state.backend_capacity(b).0,
                free: state.free_slots(b, loading_at(idx).is_some()),
                kv_free_pct: b.kv_free_pct,
                scheduler: sched_mode,
                slots: sched_slots,
                stalls: sched_stalls,
                evictions_10m: sched_evictions,
                warm: sched_warm,
                waste: state.scheduler.waste_summary(&b.url),
                loading: loading_at(idx),
                stats: by_backend.get(&label).cloned().unwrap_or_default().summary(),
                spark,
                label,
            }
        })
        // The backend filter hides whole backends (their lanes and capacity
        // rows go too); indices stay the originals.
        .filter(|b| scope.backend_ok(&b.label))
        .collect();

    // --- activity swimlanes
    // One occurrence list per backend index.
    let mut occ: Vec<Vec<Occ>> = vec![Vec::new(); snap.backends.len()];
    let mut markers: Vec<Vec<Marker>> = vec![Vec::new(); snap.backends.len()];
    let mut requests: Vec<u64> = vec![0; snap.backends.len()];
    let idx_of_label: HashMap<&str, usize> = backends.iter().map(|b| (b.label.as_str(), b.idx)).collect();
    for f in &finished {
        let Some(idx) = f.backend.as_deref().and_then(|l| idx_of_label.get(l).copied()) else {
            continue;
        };
        requests[idx] += 1;
        if let Some(dur) = f.timing.duration {
            let run_end = f.at_ms;
            let run_start = run_end.saturating_sub((dur * 1000.0) as u64);
            let wait_ms = (f.queue_wait.unwrap_or(0.0) * 1000.0) as u64;
            if wait_ms > 0 {
                occ[idx].push(Occ {
                    tenant: disp(&f.tenant, &f.key),
                    from_ms: run_start.saturating_sub(wait_ms),
                    to_ms: run_start,
                    waiting: true,
                });
            }
            occ[idx].push(Occ {
                tenant: disp(&f.tenant, &f.key),
                from_ms: run_start,
                to_ms: run_end,
                waiting: false,
            });
        }
        if f.is_error() && markers[idx].len() < MAX_MARKERS {
            markers[idx].push(Marker {
                at_ms: f.at_ms,
                outcome: f.outcome,
                status: f.timing.status.filter(|s| *s >= 500),
                tenant: f.tenant.clone(),
                model: f.model.clone(),
            });
        }
    }
    for r in &runs {
        let Some(&idx) = idx_of_label.get(r.backend.as_str()) else {
            continue;
        };
        requests[idx] += 1;
        let start = now.saturating_sub((r.started.elapsed().as_secs_f64() * 1000.0) as u64);
        occ[idx].push(Occ {
            tenant: disp(&r.tenant, &r.key),
            from_ms: start,
            to_ms: now,
            waiting: false,
        });
        let wait_ms = (r.waited_secs * 1000.0) as u64;
        if wait_ms > 0 {
            occ[idx].push(Occ {
                tenant: disp(&r.tenant, &r.key),
                from_ms: start.saturating_sub(wait_ms),
                to_ms: start,
                waiting: true,
            });
        }
    }
    // Waiting now: shown on the one backend that could take it (requests any
    // backend could take stay in the Capacity panel only).
    for w in &queue {
        if w.backends.len() == 1 {
            let idx = w.backends[0];
            occ[idx].push(Occ {
                tenant: disp(&w.tenant, &w.key),
                from_ms: now.saturating_sub((w.waited_secs * 1000.0) as u64),
                to_ms: now,
                waiting: true,
            });
        }
    }
    let lanes: Vec<Lane> = backends
        .iter()
        .filter_map(|b| {
            build_lane(
                b.idx,
                &b.label,
                b.online,
                b.free,
                b.max,
                requests[b.idx],
                &occ[b.idx],
                std::mem::take(&mut markers[b.idx]),
                lane_from,
                w_ms,
                n,
            )
        })
        .collect();

    // --- requests: recently finished, newest first
    let recent: Vec<Recent> = pick_recent(&finished)
        .into_iter()
        .map(|f| Recent {
            at_ms: f.at_ms,
            error: f.is_error(),
            status: f.timing.status,
            waited_secs: f.queue_wait,
            prompt_tokens: f.timing.prompt_tokens,
            prefill_secs: f.timing.prefill.map(|(s, _)| s),
            prefill_tokens: f.timing.prefill.map(|(_, t)| t),
            gen_secs: f.timing.decode.map(|(s, _)| s),
            session: f.session.clone(),
            session_label: f.session_label.clone(),
            priority: f.priority,
            kind: f.kind,
            link: f.link.clone(),
            rid: f.rid,
            stage: f.stage.clone(),
            tools: f.tools.clone(),
            key: f.key.clone(),
            cache_pct: cache_pct(f.timing.prompt_tokens, f.timing.prefill.map(|(_, t)| t)),
            waste_secs: f.timing.waste_secs,
            ttft_secs: f.timing.ttft,
            completion_tokens: f.timing.completion_tokens,
            gen_tps: f.gen_speed(),
            tenant: f.tenant.clone(),
            model: f.model.clone(),
            backend: f.backend.clone(),
            outcome: f.outcome,
            flags: f
                .rid
                .and_then(|rid| state.audit.flags_for(rid))
                .unwrap_or_default(),
        })
        .collect();

    // --- tenants: slot time of finished requests plus, for those still
    // running, the part of their run inside the window. In key mode the rows
    // are per tenant + key pair (`tenant:keylabel`); the live per-user gauges
    // (running/queued) cannot be split per key, so keyed rows carry finished
    // traffic and their own running seconds only.
    let mut by_tenant: BTreeMap<String, Agg> = group_by(&finished, |f| Some(disp(&f.tenant, &f.key)));
    let mut running_secs: HashMap<String, f64> = HashMap::new();
    for r in &runs {
        let secs = r.started.elapsed().as_secs_f64().min(span_secs as f64);
        *running_secs.entry(disp(&r.tenant, &r.key)).or_default() += secs;
    }
    if !key_mode {
        for u in snap.users.iter().filter(|u| u.outstanding() > 0) {
            by_tenant.entry(u.id.clone()).or_default();
        }
    }
    let mut tenants: Vec<TenantStats> = by_tenant
        .into_iter()
        .map(|(id, agg)| {
            let mut stats = agg.summary();
            stats.busy_secs += running_secs.get(&id).copied().unwrap_or(0.0);
            let uname = id.split(':').next().unwrap_or(id.as_str());
            let user = snap.users.iter().find(|u| u.id == uname);
            TenantStats {
                registered: user.is_some_and(|u| u.registered),
                running: if key_mode { 0 } else { user.map_or(0, |u| u.processing) },
                queued: if key_mode { 0 } else { user.map_or(0, |u| u.queued) },
                share: 0.0,
                stats,
                id,
            }
        })
        .collect();
    let total_busy: f64 = tenants.iter().map(|c| c.stats.busy_secs).sum();
    for c in &mut tenants {
        c.share = if total_busy > 0.0 { c.stats.busy_secs / total_busy } else { 0.0 };
    }
    tenants.sort_by(|a, b| {
        b.stats
            .busy_secs
            .total_cmp(&a.stats.busy_secs)
            .then((b.running + b.queued).cmp(&(a.running + a.queued)))
            .then(b.stats.requests.cmp(&a.stats.requests))
            .then(a.id.cmp(&b.id))
    });
    tenants.truncate(MAX_TENANTS);

    // --- totals
    let mut all = Agg::default();
    finished.iter().for_each(|f| all.add(f));
    let totals = all.summary();
    let done_window = finished.iter().filter(|f| f.outcome == "ok").count() as u64;
    // One per conversation that compacted (see `StatusView::compactions`): the
    // session tag is what identifies it, and an unlinked summary has its own.
    let compactions = {
        let mut seen: std::collections::HashSet<String> = Default::default();
        for f in &finished {
            if f.kind == Some(crate::classify::KIND_COMPACTION) {
                seen.insert(
                    f.session
                        .clone()
                        .unwrap_or_else(|| format!("rid:{}", f.rid.unwrap_or_default())),
                );
            }
        }
        seen.len()
    };
    // Mirrors the lifetime Drop counter (dropped_counts in the dispatcher):
    // dropped requests, not 429 refusals.
    let dropped_window = finished
        .iter()
        .filter(|f| matches!(f.outcome, "timeout" | "blocked" | "tenant_gone" | "backend_error"))
        .count() as u64;

    let online: Vec<_> = backends.iter().filter(|b| b.online).collect();
    // Conversations running or waiting above `normal`, counted once each (by
    // session tag, or by tenant when the request carries no session): the
    // status line's "N priority" counter. `low` is deliberately not counted —
    // scheduled work deferred to free capacity is the opposite of priority.
    let priority_sessions = {
        let mut conv: std::collections::HashSet<String> = Default::default();
        for r in &runs {
            if matches!(r.priority, "high" | "top") {
                conv.insert(
                    r.session
                        .clone()
                        .unwrap_or_else(|| format!("tenant:{}", r.tenant)),
                );
            }
        }
        for w in &queue {
            if matches!(w.priority, "high" | "top") {
                conv.insert(
                    w.session
                        .clone()
                        .unwrap_or_else(|| format!("tenant:{}", w.tenant)),
                );
            }
        }
        conv.len()
    };
    let mut status = StatusView {
        backends_total: backends.len(),
        backends_online: online.len(),
        capacity: online.iter().map(|b| b.max).sum(),
        running: snap.users.iter().map(|u| u.processing).sum(),
        free: online.iter().map(|b| b.free).sum(),
        queued: queued_total,
        oldest_wait_secs,
        loading: snap.backends.iter().enumerate().filter_map(|(i, _)| loading_at(i)).collect(),
        errors: totals.errors,
        error_pct: (totals.requests > 0)
            .then(|| totals.errors as f64 * 100.0 / totals.requests as f64),
        done: done_window,
        dropped: dropped_window,
        compactions,
        priority_sessions,
        pins: state.session_pins(),
    };

    // --- running reviews: the worker claimed a backend for each one (see
    // `claim` in src/review.rs); the review bypasses the dispatcher, so this
    // is the only place its slot is counted. Dashboard accounting only: a
    // user request still dispatches beside a running review.
    let (reviewing, review_slots) = running_reviews(&state, &snap, &scope, now);
    status.free = status.free.saturating_sub(review_slots);

    Json(OverviewView {
        window_secs: span_secs,
        from_ms: from,
        to_ms: to,
        history_hours: state.stats.history_hours(),
        now_ms: now,
        lane_from_ms: lane_from,
        lane_span_ms: n as u64 * w_ms,
        status,
        backends,
        tenants,
        queue,
        lanes,
        recent,
        reviewing,
    })
}

/// The reviews running now, for the overview payload: one entry per job the
/// worker claimed on a visible, online backend — scoped on every axis the
/// other sources honour (tenant, model, backend), so a filtered board neither
/// draws the review nor gives up its slot. A running review occupies one free
/// slot for the dashboard (the second half of the pair); dispatch never
/// consults this — a user request still starts beside a running review.
fn running_reviews(
    state: &AppState,
    snap: &snapshot::StateSnapshot,
    scope: &Scope,
    now: u64,
) -> (Vec<Reviewing>, usize) {
    let mut reviewing: Vec<Reviewing> = Vec::new();
    for j in state.review.running() {
        let Some(b) = j.backend.as_deref() else { continue };
        let Some(sb) = snap
            .backends
            .iter()
            .find(|sb| sb.name.as_deref() == Some(b) || backend_label(&sb.url) == b)
        else {
            continue;
        };
        if !sb.is_online
            || !scope.backend_ok(b)
            || !scope.tenant_name_ok(&j.user)
            || !scope.model_ok(&j.model)
        {
            continue;
        }
        reviewing.push(Reviewing {
            id: j.id,
            backend: b.to_string(),
            model: j.model,
            prompt_name: j.prompt_name,
            rule_name: j.rule_name,
            auto: j.auto,
            label: j.label,
            conv_key: j.conv_key,
            user: j.user,
            started_ms: j.started_ms.unwrap_or(now),
        });
    }
    let slots = reviewing.len();
    (reviewing, slots)
}

/// The scheduler view of one backend for the overview payload (task: status
/// hooks the UI slice renders): the resolved mode, the lease board's slot
/// chips (state, holder, predicted return or remaining park grace), the stall
/// badges of waiting lease requests and the eviction counter. Fair backends —
/// and every backend while the scheduler registry is off — carry no lease
/// state: `fair` and empty vectors.
fn scheduler_payload(
    state: &AppState,
    b: &crate::dispatcher::BackendStatus,
) -> (
    &'static str,
    Vec<serde_json::Value>,
    Vec<serde_json::Value>,
    usize,
    serde_json::Value,
) {
    use crate::scheduler::config::SchedulerKind;
    use crate::scheduler::engine::LeaseState;
    let kind = state.scheduler.kind_of(b.scheduler_mode, b.detected_slots);
    let mode = kind.name();
    if kind != SchedulerKind::Lease {
        return (mode, Vec::new(), Vec::new(), 0, serde_json::Value::Null);
    }
    let now = std::time::Instant::now();
    let secs_left = |t: Option<std::time::Instant>| {
        t.map(|t| {
            t.checked_duration_since(now)
                .map(|d| d.as_secs_f64())
                .unwrap_or(0.0)
        })
    };
    let slots = state
        .scheduler
        .get(&b.url)
        .map(|rt| {
            let st = rt.state.lock_or_recover();
            st.engine
                .slots
                .iter()
                .map(|s| {
                    let state_name = match s.state {
                        LeaseState::Free => "FREE",
                        LeaseState::Active => "ACTIVE",
                        LeaseState::Held => "HELD",
                        LeaseState::Parked => "PARKED",
                    };
                    serde_json::json!({
                        "slot": s.index,
                        "state": state_name,
                        "holder": s.session,
                        "resident": s.resident,
                        "ctx_tokens": s.ctx_tokens,
                        "return_in_s": secs_left(s.expected_return),
                        "deadline_in_s": secs_left(s.hard_deadline),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let stalls = state
        .scheduler
        .stalls(&b.url)
        .into_iter()
        .map(|(session, code, nums)| {
            // A previously evicted session carries its marker (task 11.1): the
            // seconds since the eviction, so the row can say "evicted 18m ago".
            let evicted_s = state
                .scheduler
                .get(&b.url)
                .and_then(|rt| {
                    rt.state
                        .lock_or_recover()
                        .engine
                        .sessions
                        .get(&session)
                        .and_then(|s| s.evicted_at)
                        .map(|t| {
                            now.checked_duration_since(t)
                                .map(|d| d.as_secs_f64())
                                .unwrap_or(0.0)
                        })
                });
            serde_json::json!({
                "session": session,
                "code": code,
                "evicted_s": evicted_s,
                "nums": nums.into_iter().map(|(l, v)| [l.to_string(), v]).collect::<Vec<_>>(),
            })
        })
        .collect();
    (
        mode,
        slots,
        stalls,
        state.scheduler.evictions_in_window(&b.url),
        state.scheduler.warm_summary(&b.url),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_names() {
        assert_eq!(window_secs(Some("5m"), 24 * 3600), 300);
        assert_eq!(window_secs(Some("15m"), 24 * 3600), 900);
        assert_eq!(window_secs(Some("1h"), 24 * 3600), 3600);
        assert_eq!(window_secs(Some("90m"), 24 * 3600), 5400);
        assert_eq!(window_secs(Some("6h"), 24 * 3600), 21600);
        assert_eq!(window_secs(Some("30h"), 24 * 3600), 24 * 3600); // clamped to retention
        assert_eq!(window_secs(Some("60h"), 48 * 3600), 48 * 3600); // follows the setting
        assert_eq!(window_secs(Some("bogus"), 24 * 3600), 900);
        assert_eq!(window_secs(None, 24 * 3600), 900);
    }

    #[test]
    fn scope_matches_names_and_key_pairs() {
        let scope = Scope {
            tenants: csv(Some("alice,bob\tgen")),
            backends: csv(Some("b1")),
            models: None,
        };
        assert!(scope.tenant_ok("alice", "anykey")); // bare name: every key
        assert!(scope.tenant_ok("bob", "gen"));
        assert!(!scope.tenant_ok("bob", "dev"));
        assert!(!scope.tenant_ok("carol", "gen"));
        assert!(scope.tenant_name_ok("bob")); // user gauges see the name
        assert!(scope.backend_ok("b1") && !scope.backend_ok("b2"));
        assert!(scope.model_ok("anything")); // unlisted axis = everything
        let all = Scope::default();
        assert!(all.tenant_ok("whoever", "whatever") && all.backend_ok("x"));
    }

    fn occ(tenant: &str, from_ms: u64, to_ms: u64, waiting: bool) -> Occ {
        Occ { tenant: tenant.into(), from_ms, to_ms, waiting }
    }

    #[test]
    fn lane_buckets_stack_running_below_waiting_per_tenant() {
        // 1 s buckets.
        let occ = vec![
            occ("a", 0, 32_000, false),      // running all window
            occ("b", 16_000, 32_000, false), // running second half
            occ("c", 0, 4_000, true),        // waiting first buckets only
        ];
        let (buckets, peak_run, peak_wait) = stack_buckets(0, 1_000, 32, &occ);
        assert_eq!(buckets.len(), 32);
        assert_eq!(
            buckets[0],
            vec![
                LaneSeg { tenant: "a".into(), running: 1, waiting: 0 },
                LaneSeg { tenant: "c".into(), running: 0, waiting: 1 },
            ]
        );
        assert_eq!(buckets[20], vec![
            LaneSeg { tenant: "a".into(), running: 1, waiting: 0 },
            LaneSeg { tenant: "b".into(), running: 1, waiting: 0 },
        ]);
        assert_eq!(peak_run, 2);
        assert_eq!(peak_wait, 1);
    }

    #[test]
    fn sequential_requests_do_not_stack_in_one_bucket() {
        // Five short requests back-to-back inside one 10 s bucket: they were
        // never running together, so the bar stays at 1.
        let occ = (0..5).map(|i| occ("a", 100 + i * 2_000, 1_100 + i * 2_000, false)).collect::<Vec<_>>();
        let (buckets, peak_run, _) = stack_buckets(0, 10_000, 3, &occ);
        assert_eq!(buckets[0], vec![LaneSeg { tenant: "a".into(), running: 1, waiting: 0 }]);
        assert_eq!(peak_run, 1);
    }

    #[test]
    fn waiting_stacks_above_running_at_the_busiest_instant() {
        let occ = vec![
            occ("a", 5_000, 6_000, false), // running in bucket 1
            occ("b", 5_500, 9_000, true),  // waiting longer, overlaps the run
        ];
        let (buckets, peak_run, peak_wait) = stack_buckets(0, 5_000, 2, &occ);
        assert_eq!(
            buckets[1],
            vec![
                LaneSeg { tenant: "a".into(), running: 1, waiting: 0 },
                LaneSeg { tenant: "b".into(), running: 0, waiting: 1 },
            ]
        );
        assert_eq!((peak_run, peak_wait), (1, 1));
    }

    #[test]
    fn lane_hidden_without_activity() {
        let no = build_lane(0, "b", true, 2, 4, 0, &[], Vec::new(), 0, 1000, 30);
        assert!(no.is_none());
        let with_marker = build_lane(
            0,
            "b",
            true,
            2,
            4,
            1,
            &[],
            vec![Marker {
                at_ms: 500,
                outcome: "timeout",
                status: None,
                tenant: "c".into(),
                model: "m".into(),
            }],
            0,
            1000,
            30,
        );
        assert!(with_marker.is_some_and(|l| l.peak_run == 0));
    }

    #[test]
    fn cache_pct_is_the_non_prefilled_share() {
        assert_eq!(cache_pct(100, Some(25)), Some(75));
        assert_eq!(cache_pct(100, Some(0)), Some(100));
        assert_eq!(cache_pct(100, Some(100)), Some(0));
        assert_eq!(cache_pct(100, Some(150)), Some(0)); // clamped, never negative
        assert_eq!(cache_pct(0, Some(0)), None);
        assert_eq!(cache_pct(100, None), None);
    }

    /// One backend, one finished request per tenant, all inside the window.
    fn fin(at_ms: u64, tenant: &str, session: Option<&str>) -> crate::stats::Finished {
        crate::stats::Finished {
            session_key: None,
            kind: None,
            link: None,
            at_ms,
            tenant: tenant.to_string(),
            key: "none".into(),
            model: "m".into(),
            backend: None,
            outcome: "ok",
            session: session.map(str::to_string),
            session_label: None,
            priority: "normal",
            rid: None,
            queue_wait: None,
            tools: vec![],
            stage: Default::default(),
            timing: Default::default(),
        }
    }

    #[test]
    fn recent_keeps_whole_conversations() {
        // A long conversation whose start is far older than 100 requests ago,
        // interleaved with two short ones that ran later.
        let mut f: Vec<_> = (0..250).map(|i| fin(i, "dm", Some("long"))).collect();
        f.extend((250..290).map(|i| fin(i, "dm", Some(if i % 2 == 0 { "a" } else { "b" }))));
        let got = pick_recent(&f);
        assert_eq!(got.len(), 290, "no conversation is cut");
        assert!(got.windows(2).all(|w| w[0].at_ms >= w[1].at_ms), "newest first");
        assert_eq!(got.iter().filter(|x| x.session.as_deref() == Some("long")).count(), 250);
    }

    #[test]
    fn recent_caps_conversations_not_requests() {
        // Untagged requests are a conversation each.
        let f: Vec<_> = (0..(MAX_RECENT_CONVS as u64 + 10)).map(|i| fin(i, "x", None)).collect();
        let got = pick_recent(&f);
        assert_eq!(got.len(), MAX_RECENT_CONVS);
        assert_eq!(got[0].at_ms, MAX_RECENT_CONVS as u64 + 9);
        // Same tag under another tenant is another conversation.
        let f = vec![fin(0, "a", Some("s")), fin(1, "b", Some("s"))];
        assert_eq!(pick_recent(&f).len(), 2);
    }

    #[test]
    fn recent_row_budget_drops_whole_conversations() {
        // The newest conversation goes whole even past the budget; the next
        // one, which would overflow it, is left out rather than cut.
        let mut f: Vec<_> = (0..10).map(|i| fin(i, "dm", Some("old"))).collect();
        f.extend((10..10 + MAX_RECENT_ROWS as u64 + 5).map(|i| fin(i, "dm", Some("big"))));
        let got = pick_recent(&f);
        assert_eq!(got.len(), MAX_RECENT_ROWS + 5);
        assert!(got.iter().all(|x| x.session.as_deref() == Some("big")));
    }

    fn state_with(tenants: &[&str]) -> Arc<AppState> {
        let conf = std::env::temp_dir().join(format!("omq-overview-{}.yaml", std::process::id()));
        let url = "http://127.0.0.1:9";
        let state = Arc::new(AppState::new(
            vec![(url.to_string(), None)],
            5,
            86400,
            1,
            1,
            conf.to_string_lossy().into_owned(),
            Vec::new(),
            crate::convlog::ConvLogger::disabled(),
            65_536,
            512 * 1024 * 1024,
        ));
        let label = backend_label(url);
        for tenant in tenants {
            state.stats.record(crate::stats::Finished {
                session_key: None,
                kind: None,
                link: None,
                at_ms: stats::now_ms(),
                tenant: (*tenant).to_string(),
                key: "none".into(),
                model: "m".into(),
                backend: Some(label.clone()),
                outcome: "ok",
                session: None,
                session_label: None,
                priority: "normal",
                rid: None,
                queue_wait: Some(0.0),
                tools: vec![],
                stage: Default::default(),
                timing: crate::stats::Timing {
                    duration: Some(1.0),
                    completion_tokens: 10,
                    ..Default::default()
                },
            });
        }
        state
    }

    async fn overview(state: &Arc<AppState>, tenant: Option<&str>) -> OverviewView {
        get_overview(
            State(state.clone()),
            Query(OverviewQuery { window: None, tenant: tenant.map(str::to_string), ..Default::default() }),
        )
        .await
        .0
    }

    async fn overview_span(state: &Arc<AppState>, from: u64, to: u64) -> OverviewView {
        get_overview(
            State(state.clone()),
            Query(OverviewQuery { from: Some(from), to: Some(to), ..Default::default() }),
        )
        .await
        .0
    }

    #[tokio::test]
    async fn custom_interval_is_clamped_to_24h_and_retention() {
        let hour = 3_600_000u64;
        let now = 1_750_000_000_000u64;
        let hist = 48 * hour;
        // A 30 h request keeps its last 24 h: the Overview cap.
        assert_eq!(resolve_span(Some(now - 30 * hour), Some(now), now, hist), Some((now - 24 * hour, now)));
        // Retention shorter than the cap wins.
        assert_eq!(resolve_span(Some(now - 30 * hour), Some(now), now, 6 * hour), Some((now - 6 * hour, now)));
        // A future end clamps to now; the start keeps its place.
        assert_eq!(resolve_span(Some(now - 2 * hour), Some(now + hour), now, hist), Some((now - 2 * hour, now)));
        // A range entirely older than retention clamps to an empty span, and
        // so do torn or backwards asks — all fall back to the rolling window.
        assert_eq!(resolve_span(Some(now - 100 * hour), Some(now - 60 * hour), now, hist), None);
        assert_eq!(resolve_span(Some(now), Some(now), now, hist), None);
        assert_eq!(resolve_span(Some(now), Some(now - hour), now, hist), None);
        assert_eq!(resolve_span(None, Some(now), now, hist), None);
        assert_eq!(resolve_span(Some(now), None, now, hist), None);

        // Handler level: the echo names the span actually drawn. The test
        // state retains 24 h, so a week back clamps to exactly the cap.
        let state = state_with(&["alice"]);
        let now_ms = stats::now_ms();
        let clamped = overview_span(&state, now_ms - 7 * 24 * hour, now_ms + 60_000).await;
        assert_eq!(clamped.to_ms, clamped.now_ms, "a future end answers now");
        assert_eq!(clamped.from_ms, clamped.now_ms - 24 * hour, "a week back answers the 24 h cap");
        assert_eq!(clamped.window_secs, 24 * 3600);
        assert_eq!(clamped.status.done, 1, "the recorded request is inside the drawn span");

        // A past hour inside retention draws only that hour: the request that
        // finished just now falls outside it.
        let past = overview_span(&state, now_ms - 3 * hour, now_ms - hour).await;
        assert_eq!(past.from_ms, now_ms - 3 * hour);
        assert_eq!(past.to_ms, now_ms - hour);
        assert_eq!(past.status.done, 0, "rows after the custom end are out");
        // The clamped span is what the lanes are drawn over.
        assert!(past.lane_span_ms <= 2 * hour && past.lane_span_ms > 0);
    }

    #[tokio::test]
    async fn running_review_occupies_a_slot() {
        let state = state_with(&["alice"]);
        let label = backend_label("http://127.0.0.1:9");
        state.review.seed_job(crate::review::Job {
            id: "rv-test-1".into(),
            conv_key: "alice#cafe17".into(),
            user: "alice".into(),
            label: Some("nightly-scan".into()),
            rid_from: 1,
            rid_to: 9,
            turns: 4,
            prompt_id: None,
            prompt_name: "Daily triage".into(),
            prompt_text: "p".into(),
            custom: false,
            model: "m".into(),
            status: crate::review::Status::Running,
            wait_reason: None,
            backend: Some(label.clone()),
            created_ms: stats::now_ms() - 200_000,
            started_ms: Some(stats::now_ms() - 180_000),
            finished_ms: None,
            input_chars: None,
            truncated: false,
            result: None,
            error: None,
            prompt_tokens: None,
            completion_tokens: None,
            attempts: 1,
            run_now: false,
            auto: true,
            rule_id: Some("r1".into()),
            rule_name: Some("Nightly digest".into()),
            attention: None,
            attention_note: None,
            parts: vec![],
        });

        let view = overview(&state, None).await;
        assert_eq!(view.reviewing.len(), 1, "the running review is in the payload");
        let rv = &view.reviewing[0];
        assert_eq!(rv.id, "rv-test-1");
        assert_eq!(rv.backend, label, "it names the backend it claimed");
        assert_eq!((rv.user.as_str(), rv.prompt_name.as_str()), ("alice", "Daily triage"));
        assert_eq!(rv.rule_name.as_deref(), Some("Nightly digest"));
        assert!(rv.auto);

        // The dispatch free count never changes — a review never holds a user
        // request back; only the dashboard's status line gives the slot up.
        let dispatch_free = state.free_slots(&state.backends.lock_or_recover()[0], false);
        assert_eq!(view.backends[0].free, dispatch_free, "the backend row keeps the dispatch count");
        assert_eq!(view.status.free, dispatch_free - 1, "the status line counts the review slot as used");

        // A board scoped to another tenant neither draws the review nor gives
        // up the slot: the review belongs to no one else's Capacity row.
        let scoped = overview(&state, Some("bob")).await;
        assert!(
            scoped.reviewing.is_empty(),
            "a foreign tenant's board leaves the review out"
        );
        assert_eq!(scoped.status.free, dispatch_free, "and subtracts nothing from its free slots");
    }

    #[tokio::test]
    async fn tenant_filter_narrows_every_source() {
        let state = state_with(&["alice", "bob", "alice"]);

        let all = overview(&state, None).await;
        assert_eq!(all.recent.len(), 3);
        assert_eq!(all.status.done, 3);
        assert_eq!(all.tenants.len(), 2);

        let alice = overview(&state, Some("alice")).await;
        assert!(alice.recent.iter().all(|r| r.tenant == "alice"));
        assert_eq!(alice.recent.len(), 2);
        assert_eq!(alice.status.done, 2);
        assert_eq!(alice.tenants.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(), vec!["alice"]);
        // The swimlanes carry her occupancy only, not Bob's.
        assert!(alice.lanes.iter().flat_map(|l| l.buckets.iter().flatten()).all(|s| s.tenant == "alice"));
        assert!(alice.lanes.iter().all(|l| l.requests == 2));

        // An unknown tenant is an empty Overview, never a full one.
        let nobody = overview(&state, Some("nobody")).await;
        assert!(nobody.recent.is_empty() && nobody.tenants.is_empty() && nobody.status.done == 0);
        assert!(nobody.lanes.iter().all(|l| l.requests == 0));
    }
}
