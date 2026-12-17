use axum::{
    body::{Body, Bytes},
    extract::{ConnectInfo, State},
    http::{HeaderMap, Method, StatusCode},
    response::IntoResponse,
};
use crate::config::{TenantPriority, StickyMode};
use crate::classify;
use serde::Deserializer as _;
use std::hash::Hasher;
use crate::lock::LockExt;
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs,
    net::{IpAddr, SocketAddr},
    sync::{Arc, Mutex},
};
use tokio::sync::{Notify, mpsc};
use tokio_stream::wrappers::ReceiverStream;
use tracing::{debug, info, warn};

const BLOCKED_FILE: &str = "blocked_items.json";

#[derive(Serialize, Deserialize, Default)]
struct BlockedConfig {
    ips: HashSet<IpAddr>,
    users: HashSet<String>,
}

/// Minimal view of a request body used to pull out the requested model.
/// Deserializing into this instead of `serde_json::Value` lets serde skip
/// every other field (`IgnoredAny`) rather than allocating the whole tree —
/// request bodies routinely carry hundreds of KB of chat history.
#[derive(Deserialize)]
struct ModelField {
    #[serde(default)]
    model: Option<String>,
}

/// Pull the requested model name out of a request body.
///
/// Only JSON *objects* are considered: serde deserializes a top-level array
/// into `ModelField` positionally (`["llama3"]` would yield `llama3`), so the
/// leading byte is checked first. That also means non-JSON bodies — an
/// `/api/blobs` layer upload, say — are rejected without entering the parser.
fn extract_requested_model(body: &[u8]) -> Option<String> {
    if body
        .iter()
        .find(|b| !b.is_ascii_whitespace())
        .is_none_or(|b| *b != b'{')
    {
        return None;
    }
    serde_json::from_slice::<ModelField>(body)
        .ok()
        .and_then(|m| m.model)
}

/// The body with its `model` set to `target`. A body that is not a JSON
/// object passes through untouched (the caller's bytes stay as they were).
fn body_with_model(body: Bytes, target: &str) -> Bytes {
    let Ok(mut json) = serde_json::from_slice::<serde_json::Value>(&body) else {
        return body;
    };
    let Some(obj) = json.as_object_mut() else {
        return body;
    };
    obj.insert("model".to_string(), serde_json::Value::String(target.to_string()));
    serde_json::to_vec(&json).map(Bytes::from).unwrap_or(body)
}

pub enum ResponsePart {
    Status(StatusCode, HeaderMap),
    Chunk(Bytes),
    Error(reqwest::Error),
}

pub struct Task {
    pub method: Method,
    pub path: String,
    pub headers: HeaderMap,
    pub body: Bytes,
    pub responder: mpsc::Sender<ResponsePart>,
    pub requested_model: Option<String>,
    /// When the fallback model rewrote the request, the name the client asked
    /// for: metric labels and the request's log rows keep it, while
    /// `requested_model` carries the name that actually routes. `None` when
    /// nothing was rewritten.
    pub asked_model: Option<String>,
    /// Set once a "no backend available" warning has been logged for this
    /// task, so stuck requests are visible without spamming the log.
    pub stuck_warned: bool,
    /// When the request was queued; used to fail fast (503) when no backend
    /// can ever serve it instead of letting the client hang forever.
    pub queued_at: std::time::Instant,
    /// Queue-entry time (unix ms), recorded where it happens so the log and the
    /// Overview print real clock times instead of back-computing them.
    pub queue_ms: u64,
    /// Conversation log key of this request (see [`crate::convlog::key_for`]).
    pub conv_key: String,
    /// How many cache-hot dispatches this request was held behind by
    /// [`cold_hold`]; bounds the hold-back's delay.
    pub cache_passes: u8,
    /// Label (or id) of the tenant API key that sent it, for per-key metrics.
    pub key_label: Option<String>,
    /// Sticky-routing key for this request (see [`derive_session_key`]): the
    /// conversation it belongs to, and the backend that should serve it. `None`
    /// means no affinity — the request is placed by load alone.
    pub session_key: Option<SessionKey>,
    /// Human label for the session (`X-Session-name`), display only.
    pub session_label: Option<String>,
    /// Resolved scheduling level of this request (operator pin, else what the
    /// tenant claimed, capped by `settings.tenant_priority`).
    pub priority: Priority,
    /// Correlation id shared by this request's IN and OUT log events
    /// (see [`LogEvent::rid`]).
    pub rid: u64,
    /// True when body-text capture is switched off for this request: its
    /// tenant or key does, or the request itself carries `X-Redact-Log`
    /// (see [`redact_log_header`]). Log entries keep their metadata and
    /// carry no content.
    pub redact_text: bool,
    /// Tools the request's messages name — what the agent did between the
    /// previous turn and this one. Names the idle line in the Overview.
    pub tools: Vec<String>,
    /// `Some("compaction")` when this is a client's summarization request, or
    /// `Some("post-compact")` when it is the thread resuming right after one
    /// (see [`classify`]); `None` for ordinary traffic. Carried to the stats
    /// record and the log, and it exempts the turn from cache-waste accounting.
    pub kind: Option<&'static str>,
    /// How a compaction was attached to its conversation (`recency`,
    /// `client header`, …) — display provenance, `None` when unlinked.
    pub link: Option<String>,
}

/// Which API flavours a backend speaks — and, on the route side of the
/// scheduler, which flavours a route is allowed to be served by.
///
/// This replaced the enum `BackendApiType { Unknown, Ollama, OpenAi, Both }`.
/// Three families need 2³ subsets, so an enum runs out of variants at the very
/// moment a third family (`SystemOne`, the decision-model servers) is added;
/// a bitset accepts whatever combination results from probing and needs no new
/// plumbing per family. `EMPTY` is the old `Unknown`: nothing detected (yet),
/// which keeps a backend eligible for every family until a probe or real
/// traffic classifies it.
#[derive(Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct ApiSet(u8);

impl ApiSet {
    /// Nothing known about this backend (the old `BackendApiType::Unknown`).
    pub const EMPTY: ApiSet = ApiSet(0);
    /// Ollama's native `/api/*` API.
    pub const OLLAMA: ApiSet = ApiSet(1 << 0);
    /// OpenAI's `/v1/*` API as served by LM Studio, vLLM and friends.
    pub const OPENAI: ApiSet = ApiSet(1 << 1);
    /// "System One" decision-model servers (CLM, Laya, Kev): `POST
    /// /v1/systemone`, plus a `{"models":[{"name":…}]}` model list on all of
    /// them except Laya. No `/api/*` route at all.
    pub const SYSTEMONE: ApiSet = ApiSet(1 << 2);
    /// Ollama + OpenAI: the set a backend serving both flavours is tagged with.
    /// Test-only since the terminal dashboard went: the proxy builds this set by
    /// merging probe results and never needed to name it, and the dashboard that
    /// used to spell it out in a legend is gone.
    #[cfg(test)]
    pub const BOTH: ApiSet = ApiSet(1 << 0 | 1 << 1);
    /// Every known family — the set of a route that any backend may serve.
    pub const ALL: ApiSet = ApiSet(1 << 0 | 1 << 1 | 1 << 2);

    /// One entry per bit, in `members()` order.
    const FAMILIES: [ApiFamily; 3] =
        [ApiFamily::Ollama, ApiFamily::OpenAi, ApiFamily::SystemOne];

    /// Short labels for the dashboard and log lines, indexed by bit pattern.
    const NAMES: [&'static str; 8] = [
        "???",
        "Ollama",
        "OpenAI",
        "O+OA",
        "SystemOne",
        "O+SO",
        "OA+SO",
        "O+OA+SO",
    ];

    const fn bit(family: ApiFamily) -> u8 {
        match family {
            ApiFamily::Ollama => 1 << 0,
            ApiFamily::OpenAi => 1 << 1,
            ApiFamily::SystemOne => 1 << 2,
        }
    }

    pub const fn contains(self, family: ApiFamily) -> bool {
        self.0 & Self::bit(family) != 0
    }

    pub const fn union(self, other: ApiSet) -> ApiSet {
        ApiSet(self.0 | other.0)
    }

    pub const fn intersection(self, other: ApiSet) -> ApiSet {
        ApiSet(self.0 & other.0)
    }

    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// The families in this set, in declaration order.
    pub fn members(self) -> impl Iterator<Item = ApiFamily> {
        Self::FAMILIES.into_iter().filter(move |f| self.contains(*f))
    }

    /// The one family in this set, or `None` when it holds none or several.
    pub fn single(self) -> Option<ApiFamily> {
        let mut members = self.members();
        let one = members.next()?;
        if members.next().is_some() {
            None
        } else {
            Some(one)
        }
    }

    /// Probe-side merge: a probe only ever *adds* flavours it observed.
    pub const fn merge(self, other: ApiSet) -> ApiSet {
        self.union(other)
    }

    pub const fn display(self) -> &'static str {
        Self::NAMES[(self.0 & 0b0111) as usize]
    }

    /// The family pinned by a backend's `kind:` config key (see
    /// [`crate::config::Backend::kind`]). Case/separator insensitive
    /// (`systemone`, `SystemOne`, `system-one` all pin the same family).
    ///
    /// `None` for absent AND for unrecognised values: a key this build doesn't
    /// know must leave the backend to probe classification like any other,
    /// not disable it. Spelling is matched leniently on purpose — a typo here
    /// is invisible in the config file, so an unknown value is logged by the
    /// caller rather than silently pinned to something else.
    pub fn from_kind(kind: Option<&str>) -> Option<ApiSet> {
        let normalised: String = kind?
            .trim()
            .to_lowercase()
            .chars()
            .filter(|c| !matches!(c, '-' | '_' | ' '))
            .collect();
        match normalised.as_str() {
            "systemone" => Some(ApiSet::SYSTEMONE),
            _ => None,
        }
    }
}

/// Old variant spellings of the enum this replaced, so the probe / model-control
/// code (`control.rs`) and its tests keep speaking in flavour names. Note that
/// `supports_control` is now a *containment* test (`api_type.contains(ApiFamily::
/// Ollama)`) rather than `matches!(…, Ollama | Both)`: exact set equality would
/// drop model control from any backend whose merged set grew a second family.
/// These aliases stay for the sites where a whole set is named, not tested.
#[allow(non_upper_case_globals)]
impl ApiSet {
    pub const Unknown: ApiSet = ApiSet::EMPTY;
    pub const Ollama: ApiSet = ApiSet::OLLAMA;
    pub const OpenAi: ApiSet = ApiSet::OPENAI;
    #[cfg(test)]
    pub const Both: ApiSet = ApiSet::BOTH;
}

/// The backend-side set keeps its historical name across the crate.
pub type BackendApiType = ApiSet;

impl std::fmt::Debug for ApiSet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.display())
    }
}

/// Which API family a request belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ApiFamily {
    Ollama,
    OpenAi,
    /// Decision-model servers (CLM, Laya, Kev): `POST /v1/systemone`.
    SystemOne,
}

impl ApiFamily {
    pub fn display(self) -> &'static str {
        match self {
            ApiFamily::Ollama => "Ollama",
            ApiFamily::OpenAi => "OpenAI",
            ApiFamily::SystemOne => "SystemOne",
        }
    }
}

/// Which backend families may serve `(method, path)`.
///
/// Replaces the prefix rule (`/api/*` → Ollama, `/v1/*` → OpenAI), which sent
/// `/v1/systemone` to LM Studio / vLLM backends that answer it with a 404: a
/// route's family is now looked up rather than guessed from its prefix. Every
/// pre-existing route keeps the family it had — only `/v1/models` (now shared
/// with System One servers, which answer it with a different envelope) and the
/// new `/v1/systemone` differ, and `route_table_keeps_every_registered_routes_family`
/// guards the whole table against accidental changes.
///
/// `ApiSet::ALL` means "any backend may answer", the old `ApiFamily::Unknown`.
/// The method is part of the signature because the route table is keyed by
/// method; no route currently discriminates on it.
pub fn families_for_route(_method: &Method, path: &str) -> ApiSet {
    // Exact routes whose family the old prefix rule got wrong.
    if path == "/v1/systemone" {
        return ApiSet::SYSTEMONE;
    }
    if path.starts_with("/api/") {
        ApiSet::OLLAMA
    } else if path == "/v1/models" || path.starts_with("/v1/models/") {
        // Same endpoint name, two envelopes (see `aggregate_model_list`).
        ApiSet::OPENAI.union(ApiSet::SYSTEMONE)
    } else if path.starts_with("/v1/") {
        // Chat, completions, embeddings — and anything else under `/v1/` that
        // a fallback-routed client sends: unchanged from the prefix rule.
        ApiSet::OPENAI
    } else {
        // `/` and anything unrecognized: unchanged, any backend may answer.
        ApiSet::ALL
    }
}

/// `/api/tags`: Ollama's model list.
const OLLAMA_LIST_SHAPES: &[(&str, &str)] = &[("models", "name")];
/// `/v1/models` is shared by two families with two different envelopes:
/// OpenAI's `{"data":[{"id":…}]}` and the System One servers'
/// `{"models":[{"name":…}]}`. Both are *read*, but the answer is written in the
/// FIRST shape listed — the route's own envelope — and `data`/`id` is first
/// because this route is advertised as OpenAI-compatible and OpenAI SDK clients
/// require `data`. A System One backend ordered first must not re-key it.
const V1_MODELS_SHAPES: &[(&str, &str)] = &[("data", "id"), ("models", "name")];

/// The entry shape(s) of a model-listing endpoint: `(array key, name field)`,
/// **first = the envelope that route answers in**, the rest accepted on input
/// only, or `None` for any path that is not a listing.
fn model_list_shapes(path: &str) -> Option<&'static [(&'static str, &'static str)]> {
    match path {
        "/api/tags" => Some(OLLAMA_LIST_SHAPES),
        "/v1/models" => Some(V1_MODELS_SHAPES),
        _ => None,
    }
}

/// Re-key one listing entry to the envelope's name field (`id` ⇄ `name`),
/// leaving every other field exactly as that backend reported it. Only needed
/// when a `/v1/models` answer arrives in the other family's envelope.
fn retitled_entry(entry: &serde_json::Value, from: &str, to: &str) -> serde_json::Value {
    if from == to {
        return entry.clone();
    }
    let serde_json::Value::Object(map) = entry else {
        return entry.clone();
    };
    let mut map = map.clone();
    if let Some(value) = map.remove(from) {
        map.insert(to.to_string(), value);
    }
    serde_json::Value::Object(map)
}

/// Answer a model listing from EVERY compatible backend at once.
///
/// `/api/tags` and `/v1/models` used to be proxied like any other request, so
/// a client saw whichever single backend the scheduler happened to pick: with
/// several backends holding different models the advertised list changed from
/// one poll to the next, and no client could see everything the proxy is able
/// to route to. Each backend is asked for its own listing and the entries are
/// merged, so per-model metadata (size, digest, details, ...) stays exactly as
/// that backend reported it instead of being synthesized here.
///
/// Entries are deduped by name/id with the first backend winning, and the first
/// answering body is reused so its extra top-level fields survive. Returns
/// `None` when no compatible backend produced a listing AND none of them knows
/// a single model name — the caller then falls back to the normal queued proxy
/// path.
///
/// A backend that cannot answer its listing route at all still contributes. Laya
/// has no `/v1/models` and no `/api/tags` (both are its own 404), so a Laya-only
/// deployment advertised *nothing* and a client — which discovers models by
/// listing them — never sent a request for a model the proxy routes perfectly
/// well. The names such a backend already reports in `available_models` (what
/// the probe discovered plus what `appconf.yaml` declared) are contributed as
/// minimal entries carrying only this route's name field. They are appended
/// after every live entry, and a name some backend did list keeps that backend's
/// rich entry — synthesised entries never shadow size/digest/description.
///
/// A System One backend contributes to `/api/tags` too, a route its family does
/// not serve. It is *not asked* anything there — `/api/*` requests must never
/// reach a System One server — only its known names are listed, on the grounds
/// that this route advertises what the proxy can route to and those models are
/// routable (through `/v1/systemone`). No other family works that way: a backend
/// that cannot serve the route's family contributes nothing, which is what keeps
/// an existing Ollama / LM Studio / OpenAI deployment's listings exactly as they
/// were — they answer their listing route and take the live-body path.
///
/// Both listing envelopes are *read*, but only one is ever *answered*, and which
/// one is decided by the ROUTE, never by whichever backend happens to answer
/// first (that ordering was a real regression: with a System One backend
/// configured first, `GET /v1/models` answered `{"models":[{"name":…}]}` and
/// broke OpenAI SDK clients on a route the README advertises as
/// OpenAI-compatible). So `/v1/models` always emits `{"data":[{"id":…}]}` and
/// `/api/tags` always `{"models":[{"name":…}]}`; an entry read through the other
/// envelope is re-keyed to the answer's name field, and the first answerer's own
/// foreign array key is dropped so the reply is one envelope, not two.
///
/// Backends are queried without the client's headers (as health probes are),
/// so a backend that demands its own credentials on this endpoint contributes
/// nothing to the merge — except via its own configured `token`, which is
/// attached like everywhere else.
async fn aggregate_model_list(
    state: &AppState,
    endpoint: &str,
) -> Option<axum::response::Response> {
    let shapes = model_list_shapes(endpoint)?;
    // The envelope this route answers in: the first declared shape, fixed by
    // the route itself (`/v1/models` → OpenAI's `data`/`id`, `/api/tags` →
    // Ollama's `models`/`name`). Everything after `shapes[0]` is accepted on
    // input only.
    let (out_key, out_field) = *shapes
        .first()
        .expect("a listing endpoint declares at least one shape");
    let route = families_for_route(&Method::GET, endpoint);
    // Hidden models are dropped per backend, before de-duplication, so one
    // hidden on one backend still lists when another serves it. Taken before
    // the cache lookup: a cached listing is only valid under the policy it was
    // merged with.
    let policy = state.model_policy();

    // Client apps poll these routes on a timer, and one poll used to fan out to
    // every online backend again — polling clients times backends, forever, for
    // a list that changes when a model is added. The merged answer is therefore
    // kept briefly; anything the scheduler learns in between (a health round
    // that changed a backend, a policy edit) clears or invalidates it.
    if let Some(hit) = state.listing_cache.lock_or_recover().get(endpoint)
        && hit.at.elapsed() < LISTING_CACHE_TTL
        && Arc::ptr_eq(&hit.policy, &policy)
    {
        debug!("{endpoint} answered from the listing cache");
        return Some((StatusCode::OK, axum::Json(hit.body.clone())).into_response());
    }

    /// The model names we know a backend serves even if it cannot list them,
    /// sorted because `available_models` is a `HashSet` whose iteration order
    /// changes every process run and a listing route must not shuffle.
    fn sorted_names(models: &std::sync::Arc<HashSet<String>>) -> Vec<String> {
        let mut names: Vec<String> = models.iter().cloned().collect();
        names.sort();
        names
    }

    // Backends that get asked for their own listing, and the names of those
    // that must not be asked but have models to advertise anyway (below).
    let mut probed: Vec<(String, Option<String>, Vec<String>)> = Vec::new();
    let mut state_only: Vec<(String, Vec<String>)> = Vec::new();
    {
        let backends = state.backends.lock_or_recover();
        for b in backends.iter() {
            if !b.is_online {
                continue;
            }
            let names = sorted_names(&b.available_models);
            if family_compatible(b, route) {
                probed.push((b.url.clone(), b.token.clone(), names));
            } else if b.api_type.contains(ApiFamily::SystemOne) && !names.is_empty() {
                // A System One server has no listing route outside `/v1/models`
                // at all — `/api/*` requests must never reach one, so asking it
                // for `/api/tags` is both pointless and forbidden. Its models
                // are still routable and their names are known (declared in
                // `appconf.yaml`, kept in `available_models`), and the point of
                // the merged listing is that a client sees everything this proxy
                // can route to. Names only, and only for this family: a backend
                // of any other family that cannot serve this route contributes
                // nothing here, exactly as before.
                state_only.push((b.url.clone(), names));
            }
        }
    }
    if probed.is_empty() && state_only.is_empty() {
        return None;
    }

    // Bounded fan-out: the listing routes take no backend slot, so without a
    // limit a few slow backends and a room full of polling clients would leave
    // an unbounded number of these requests in flight at once. `buffered`
    // rather than `buffer_unordered`: the merged list's order (and which
    // backend's envelope wins) is backend order on purpose, and a completion-
    // ordered fan-out would reshuffle it between two polls.
    let bodies: Vec<(Option<serde_json::Value>, Vec<String>, String)> =
        futures_util::stream::iter(probed.into_iter().map(|(base, token, names)| {
            let client = state.client.clone();
            let url = format!("{}{}", base, endpoint);
            async move {
                let body = async {
                    let mut req = client.get(&url).timeout(crate::control::PROBE_TIMEOUT);
                    if let Some(t) = &token {
                        req = req.header("Authorization", format!("Bearer {}", t));
                    }
                    let res = req.send().await.ok()?;
                    if !res.status().is_success() {
                        return None;
                    }
                    res.json::<serde_json::Value>().await.ok()
                }
                .await;
                // The names travel with the answer so a backend that says
                // nothing still gets to contribute its own models.
                (body, names, base)
            }
        }))
        .buffered(LISTING_FANOUT)
        .collect()
        .await;

    // The first answering body, with the array key *it* reported its listing
    // under — on a route shared by two families that is not the key the merged
    // answer is written in.
    let mut envelope: Option<(serde_json::Value, &'static str)> = None;
    let mut merged: Vec<serde_json::Value> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut answered = 0usize;
    // Backends that gave no parseable listing, plus the names of backends that
    // were never asked at all: they are contributed in a second pass below,
    // once every live entry is in, so a bare synthesised entry can never take a
    // rich one's place whatever the backend order is.
    for (body, names, base) in bodies {
        // A backend that answers 200 with an error object (LM Studio does this
        // for foreign endpoints) has no listing to contribute. Likewise one
        // whose listing uses a shape this endpoint does not recognise, one that
        // answers the listing route with its own 404 and one that never
        // answers at all — all of them fall back to what we know about them.
        let shape = body.as_ref().and_then(|body| {
            shapes
                .iter()
                .copied()
                .find(|(key, _)| body.get(*key).is_some_and(|v| v.is_array()))
        });
        let (Some(body), Some((array_key, name_field))) = (body, shape) else {
            if !names.is_empty() {
                state_only.push((base, names));
            }
            continue;
        };
        let entries = body
            .get(array_key)
            .and_then(|m| m.as_array())
            .expect("array shape was just checked");
        // The merged list is always written in the route's own envelope, so an
        // entry read through the other one is re-keyed on the way in.
        for entry in entries {
            let name = entry.get(name_field).and_then(|v| v.as_str());
            if name.is_some_and(|id| !policy.served(id, &base)) {
                continue;
            }
            match name {
                // Already listed by an earlier backend.
                Some(id) if !seen.insert(id.to_string()) => continue,
                Some(_) => merged.push(retitled_entry(entry, name_field, out_field)),
                // Unnamed entry: pass it through rather than dropping it.
                None => merged.push(entry.clone()),
            }
        }
        answered += 1;
        if envelope.is_none() {
            envelope = Some((body, array_key));
        }
    }

    // The backends that could not list themselves, in backend order: one entry
    // per known name, written in this route's own envelope, skipping any name a
    // live entry already carried (first writer wins, and live writers went first).
    let mut from_state = 0usize;
    for (base, names) in state_only {
        for name in names {
            if !policy.served(&name, &base) || !seen.insert(name.clone()) {
                continue;
            }
            from_state += 1;
            let mut entry = serde_json::Map::new();
            entry.insert(out_field.to_string(), serde_json::Value::String(name));
            merged.push(serde_json::Value::Object(entry));
        }
    }

    // `array_key` is the key the first answering backend reported its listing
    // under — on a shared route that is not the key the answer uses, in which
    // case that array must not survive alongside the merged one. When nobody
    // answered but somebody has names, a fresh envelope is synthesised: the
    // names are routable and the client must learn them, rather than receiving
    // the backend's own 404 through the normal proxy path. `out_key` as the
    // consumed key makes the foreign-key removal below a no-op for it.
    let (mut envelope, consumed_key) = match envelope {
        Some(pair) => pair,
        None if merged.is_empty() => return None,
        None => (serde_json::Value::Object(serde_json::Map::new()), out_key),
    };
    debug!(
        "aggregated {} at {} model(s) from {} backend(s)",
        endpoint,
        merged.len(),
        answered
    );
    if from_state > 0 {
        debug!(
            "{} model(s) in the {} answer came from backend state: those backend(s) \
             do not answer their listing route",
            from_state, endpoint
        );
    }
    if consumed_key != out_key
        && let Some(map) = envelope.as_object_mut()
    {
        map.remove(consumed_key);
    }
    envelope[out_key] = serde_json::Value::Array(merged);
    state.listing_cache.lock_or_recover().insert(
        endpoint.to_string(),
        ListingEntry {
            at: std::time::Instant::now(),
            policy,
            body: envelope.clone(),
        },
    );
    Some((StatusCode::OK, axum::Json(envelope)).into_response())
}

/// One merged model listing, kept for [`LISTING_CACHE_TTL`] under its route.
pub struct ListingEntry {
    at: std::time::Instant,
    /// The policy this listing was merged with. Hiding a model must be visible
    /// on the next request, so an entry built under a different policy is
    /// never served — compared by pointer, because the store swaps the `Arc`
    /// instead of mutating the policy in place.
    policy: Arc<crate::model_policy::Policy>,
    body: serde_json::Value,
}

/// How long a merged model listing is reused.
const LISTING_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(2);
/// Concurrent listing probes across all backends in one merged listing.
const LISTING_FANOUT: usize = 8;

/// Forget every cached model listing (backend state changed underneath it).
pub fn clear_listing_cache(state: &AppState) {
    state.listing_cache.lock_or_recover().clear();
}

/// Insert the backend's configured auth token into `headers` unless the
/// client already presented its own credentials (`Authorization` or
/// `X-Api-Key`). Client-supplied headers are never overridden; a token that
/// cannot be encoded as an HTTP header value is skipped rather than failing
/// the request.
pub(crate) fn attach_backend_token(headers: &mut HeaderMap, token: Option<&str>) {
    let t = match token {
        Some(t)
            if !headers.contains_key(axum::http::header::AUTHORIZATION)
                && !headers.contains_key("x-api-key") =>
        {
            t
        }
        _ => return,
    };
    if let Ok(v) = format!("Bearer {}", t).parse() {
        headers.insert(axum::http::header::AUTHORIZATION, v);
    }
}

/// True for endpoints that only read backend metadata — no inference.
///
/// These neither wait for a free slot nor occupy one: they don't touch the
/// model runner, so a `/api/tags` poll (the kind chat UIs issue on a timer)
/// must not queue behind a multi-minute generation under the default
/// `max_concurrent_per_backend: 1`, nor behind a model load/unload. Everything
/// else — generate, chat, embeddings, blob uploads, pulls — is scheduled
/// normally.
pub fn is_metadata_path(path: &str) -> bool {
    matches!(
        path,
        "/" | "/api/tags" | "/api/ps" | "/api/version" | "/api/show" | "/v1/models"
    ) || path.starts_with("/v1/models/")
}

/// One entry from LM Studio's native model list (`GET /api/v1/models`):
/// the model key, optional display name, and ids of currently loaded instances
/// (used by model control to resolve the `instance_id` for unloading).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LmModelInfo {
    pub key: String,
    pub display_name: Option<String>,
    pub loaded_instance_ids: Vec<String>,
}

#[derive(Clone, PartialEq, Eq)]
pub struct BackendStatus {
    pub url: String,
    /// Optional API key for this backend (from appconf.yaml), sent as
    /// `Authorization: Bearer <token>` on every request the proxy makes to
    /// it — proxied inference, metadata reads, health probes and model
    /// control ops. A client's own auth header is never overridden.
    pub token: Option<String>,
    /// From `Backend::redact_log`: no response text is stored for requests this
    /// backend served.
    pub redact_log: bool,
    pub active_requests: usize,
    pub processed_count: usize,
    pub is_online: bool,
    pub api_type: BackendApiType,
    /// Reference-counted: replaced wholesale by each probe, but cloned by
    /// the dashboard on every refresh (a backend can list hundreds of models).
    pub available_models: Arc<HashSet<String>>,
    pub loaded_models: Arc<HashSet<String>>,
    /// True when the backend reported loaded-model data in its latest probe
    /// (Ollama `/api/ps` or LM Studio `/api/v1/models`). `false` means the
    /// loaded state is UNKNOWN (no such endpoint, or it is skipped as bad) —
    /// for such backends (e.g. vLLM) "available" implies "ready to serve".
    pub loaded_state_known: bool,
    /// Actual context window of each resident model, keyed by model name/key
    /// (Ollama `/api/ps` `context_length`; LM Studio loaded instance
    /// `config.context_length`). Used to detect resident models whose
    /// context doesn't match the configured `max_ctx`.
    pub loaded_ctx: HashMap<String, u64>,
    pub current_model: Option<String>,
    /// In-flight request count keyed by `model_concurrency_key`. Only
    /// populated for requests that carry a model; enforces the per-model
    /// `max_concurrent_requests` limits from appconf.yaml (Plan D).
    pub active_by_model: HashMap<String, u32>,
    /// True when the backend speaks the LM Studio native REST API
    /// (`/api/v1/models*`), which enables model load/unload control.
    pub lmstudio: bool,
    /// LM Studio native model list (empty for other backend types).
    /// Reference-counted for the same reason as `available_models`.
    pub native_models: Arc<Vec<LmModelInfo>>,
    /// Endpoints this backend is known to reject (remembered from probes);
    /// the health loop skips them until a full re-probe.
    pub known_bad_endpoints: HashSet<String>,
    /// API families learned (from real traffic) to be rejected by this
    /// backend, e.g. Ollama-family requests answered with an endpoint error
    /// by an LM Studio server. The scheduler excludes such backends for that
    /// family until a request of the family succeeds or the backend restarts.
    pub rejected_families: HashSet<ApiFamily>,
    /// Consecutive endpoint-rejection responses per API family; at 2 the
    /// family moves into `rejected_families`. Cleared on any success.
    pub family_fail_counts: HashMap<ApiFamily, u8>,
    /// API family pinned by this backend's `kind:` config key, empty when the
    /// family is to be learned from probes (see [`crate::config::Backend::kind`]).
    /// Configuration, not an observation: `apply_probe` keeps this value instead
    /// of the probe's, because a Laya-style backend answers nothing that
    /// identifies it and would otherwise be classified `???` forever.
    pub forced_api: ApiSet,
    /// Model names declared for this backend in `appconf.yaml` `models:`,
    /// resolved with the same selector that decides where models get loaded
    /// (`control::config_targets`). Admitted into `available_models` by
    /// `apply_probe` alongside whatever the probe discovered, because a name the
    /// operator wrote down is a name they will send requests for — and
    /// `model_routable` rejects any backend that does not list it.
    ///
    /// Only meaningful for backends that cannot list their own models (Laya has
    /// no listing endpoint); for backends that can, the union is a no-op in
    /// practice because the declared names are also the discovered ones.
    pub declared_models: Vec<String>,
    /// Parallel request slots the server reports (see `BackendProbe::slots`).
    pub detected_slots: Option<u32>,
    /// Which scheduler this backend's appconf entry asks for
    /// (`backends[].scheduler`); `None` is `auto`: lease once the slot probe
    /// reports slots, fair otherwise (see `resolve_scheduler`).
    pub scheduler_mode: Option<crate::config::SchedulerMode>,
    /// Percent of the KV cache free (0–100), when the server reports it (see
    /// `BackendProbe::kv_free_pct`). Sizes the free capacity on the Overview.
    pub kv_free_pct: Option<u8>,
    /// Display name (`backends[].name`), shown instead of `host:port`.
    pub name: Option<String>,
    /// Turned off in the settings: never probed, kept offline, never routed to.
    pub disabled: bool,
    /// Unix ms of the last user request dispatched here or finished here (boot
    /// time before the first). A review waits for `review.quiet_secs` of this.
    pub last_user_ms: u64,
    /// A conversation review is running here (see [`crate::review`]). It does
    /// not count against `active_requests`: a review never holds a user back,
    /// the scheduler only prefers a backend without one.
    pub review_running: bool,
}

impl BackendStatus {
    /// A backend nothing is known about yet; the health loop fills it in.
    pub fn new(url: String, token: Option<String>, declared_models: Vec<String>) -> Self {
        BackendStatus {
            url,
            token,
            redact_log: false,
            active_requests: 0,
            processed_count: 0,
            is_online: true,
            api_type: BackendApiType::Unknown,
            available_models: Arc::default(),
            loaded_models: Arc::default(),
            loaded_state_known: false,
            loaded_ctx: HashMap::new(),
            current_model: None,
            active_by_model: HashMap::new(),
            lmstudio: false,
            native_models: Arc::default(),
            known_bad_endpoints: HashSet::new(),
            rejected_families: HashSet::new(),
            family_fail_counts: HashMap::new(),
            forced_api: ApiSet::EMPTY,
            declared_models,
            detected_slots: None,
            scheduler_mode: None,
            kv_free_pct: None,
            name: None,
            disabled: false,
            last_user_ms: crate::tenants::now_ms(),
            review_running: false,
        }
    }
}

pub struct AppState {
    pub queues: Mutex<HashMap<String, VecDeque<Task>>>,
    pub processing_counts: Mutex<HashMap<String, usize>>,
    pub processed_counts: Mutex<HashMap<String, usize>>,
    pub dropped_counts: Mutex<HashMap<String, usize>>,
    pub user_ips: Mutex<HashMap<String, IpAddr>>,
    pub blocked_ips: Mutex<HashSet<IpAddr>>,
    pub blocked_users: Mutex<HashSet<String>>,
    /// Fair-share scheduling scores, keyed by user. See [`FairShare`].
    pub fair_share: Mutex<HashMap<String, FairShare>>,
    /// Which backend each conversation was last served by, for sticky routing
    /// (see [`Affinity`] and `settings.sticky_routing`).
    pub affinity: Mutex<HashMap<SessionKey, Affinity>>,
    /// Last measured prefix-cache hit of each conversation on each backend,
    /// keyed by (session, backend url). See [`ConvCache`] and [`cold_hold`].
    pub conv_cache: Mutex<HashMap<(SessionKey, String), ConvCache>>,
    /// When each session last finished a turn — the slot-reservation window
    /// for its follow-up request, and the backend slot held for it. See
    /// [`SLOT_RESERVE`] and [`SlotHold`].
    pub slot_reserve: Mutex<HashMap<SessionKey, SlotReserve>>,
    /// Gate state of every `low` session seen recently (see [`LowSession`]).
    /// A leaf lock.
    pub low_sessions: Mutex<HashMap<SessionKey, LowSession>>,
    /// Time-weighted count of busy slots per backend url, for the low gate's
    /// 30-minute average (see [`LoadTracker`]). A leaf lock.
    pub backend_load: Mutex<HashMap<String, LoadTracker>>,
    /// `settings.sticky_routing` as a [`StickyMode`] disc; atomic so the
    /// scheduler reads it without another lock.
    pub sticky_mode: std::sync::atomic::AtomicU8,
    /// `settings.sticky_ttl` (seconds).
    pub sticky_ttl: std::sync::atomic::AtomicU64,
    /// `settings.sticky_lag`.
    pub sticky_lag: std::sync::atomic::AtomicU64,
    /// `settings.sticky_max_entries`.
    pub sticky_max_entries: std::sync::atomic::AtomicU64,
    /// `settings.tenant_priority` as a [`crate::config::TenantPriority`] disc.
    pub tenant_priority: std::sync::atomic::AtomicU8,
    /// Operator-set priority pins, keyed by the six-hex **tag** the UI shows.
    /// Keyed by the tag and not by the conversation behind it on purpose: a tag
    /// is what an operator can see, and the conversation carrying it may not be
    /// resolvable yet (during its first request there is no affinity entry and
    /// the request has left the queue). An operator pin wins over what the
    /// tenant claims, including pinning a session *down* to `Normal` so a noisy
    /// tenant cannot lift itself. In memory only; the stale ones are pruned.
    pub session_pins: Mutex<HashMap<String, SessionPin>>,
    pub notify: Notify,
    pub backend_freed: Notify,
    pub backends: Mutex<Vec<BackendStatus>>,
    /// Last backend index handed a request, for round-robin among equally
    /// loaded backends. Atomic rather than a `Mutex` so it is not part of the
    /// lock stack the scheduler already holds while choosing a task.
    pub last_backend_idx: std::sync::atomic::AtomicUsize,
    /// Request timeout in seconds (`settings.timeout`), live-editable.
    pub timeout: std::sync::atomic::AtomicU64,
    /// How long a request may wait when no backend can *ever* serve it
    /// (all offline / wrong API family / model absent everywhere) before the
    /// proxy answers 503 instead of letting the client hang. Requests that
    /// are merely waiting for a busy or loading backend are exempt.
    pub stuck_timeout_secs: std::sync::atomic::AtomicU64,
    /// Shared HTTP client for proxying and backend control probes.
    pub client: reqwest::Client,
    /// In-flight model control operations, keyed by backend index
    /// (at most one per backend). Backends with an entry are treated as busy
    /// by the scheduler.
    pub control_ops: Mutex<HashMap<usize, crate::control::ControlOp>>,
    /// Recent finished control operations (bounded), for dashboard feedback.
    pub control_history: Mutex<VecDeque<crate::control::ControlResult>>,
    /// `keep_alive` (seconds) sent with control "load" requests so explicitly
    /// loaded models stay resident (Ollama's own default is only 5 minutes).
    pub load_keep_alive: std::sync::atomic::AtomicI64,
    /// Max simultaneous in-flight requests per backend (default 1 — the
    /// historical behavior). Per-model sub-limits come from `model_limits`.
    pub max_concurrent_per_backend: std::sync::atomic::AtomicU32,
    /// Use the slot count a backend reports as its capacity
    /// (`settings.detect_backend_slots`, default on).
    pub detect_slots: std::sync::atomic::AtomicBool,
    /// Model aliases, keyed by lowercase alias (`settings.model_aliases`); each
    /// value is the alias's targets ordered by tier.
    pub model_aliases: Mutex<HashMap<String, Vec<(String, u8)>>>,
    /// The fallback model or alias (`settings.fallback_model`); `None` = off.
    pub fallback_model: Mutex<Option<String>>,
    /// Keyless requests without `X-User-ID` queue as `ip-<address>`
    /// (`settings.ip_identity`, default on).
    pub ip_identity: std::sync::atomic::AtomicBool,
    /// Per-model concurrency limits keyed by `model_concurrency_key`; rebuilt
    /// whenever the model config changes. Unlisted models default to 1.
    pub model_limits: Mutex<HashMap<String, u32>>,
    /// Model configuration from `appconf.yaml` (models to load on backends,
    /// with load settings). Re-read with **Reload config** in the web UI.
    pub model_config: Mutex<Vec<crate::config::ModelConfig>>,
    /// Path of the model config file.
    pub model_config_path: String,
    /// Ring buffer of recent request/control events for the Logs panel.
    pub logs: Mutex<VecDeque<LogEvent>>,
    /// Merged model listings, per listing route, for [`LISTING_CACHE_TTL`]
    /// (see `aggregate_model_list`). A leaf lock.
    pub listing_cache: Mutex<HashMap<String, ListingEntry>>,
    /// Conversation log: one line per conversation, written when it goes quiet
    /// (no-op when disabled).
    pub convlog: crate::convlog::ConvLogger,
    /// Max bytes of body content captured per record in the request log.
    pub log_content_limit: std::sync::atomic::AtomicUsize,
    /// Ceiling on `queued_bytes` (`settings.max_queued_bytes`).
    pub max_queued_bytes: std::sync::atomic::AtomicU64,
    /// Proxy routes the proxy does not know (`settings.allow_all_routes`).
    pub allow_all_routes: std::sync::atomic::AtomicBool,
    /// Bearer token `GET /metrics` requires; `None` leaves it open.
    pub metrics_token: Mutex<Option<String>>,
    /// Where each setting comes from: appconf.yaml, the web UI's overlay,
    /// and the CLI/env values that pin some of them.
    pub config: Mutex<crate::settings::Layers>,
    /// Bytes of request bodies currently waiting in the queues. Queued tasks
    /// own their whole body, so the per-user request cap alone still allowed
    /// gigabytes to pile up; this bounds it in bytes. Read and updated only
    /// under the `queues` lock, so the checks are atomic with the push/pop.
    pub queued_bytes: std::sync::atomic::AtomicU64,
    /// Tenants and their API keys (see [`crate::tenants`]). Starts empty and
    /// in memory; `main` swaps in the store loaded from `tenants_file`.
    pub tenants: Mutex<crate::tenants::TenantStore>,
    /// Which models are served (see [`crate::model_policy`]). Starts open and
    /// in memory; `main` swaps in the store loaded from `models_file`. A leaf
    /// lock: nothing is acquired while it is held.
    pub model_policy: Mutex<crate::model_policy::ModelPolicyStore>,
    /// Prometheus counters and histograms (see [`crate::metrics`]).
    pub metrics: crate::metrics::Metrics,
    /// Requests being served right now (live views).
    pub runs: crate::metrics::Runs,
    /// The last hour of finished requests and activity, for the Overview.
    pub stats: crate::stats::Stats,
    /// Durable token totals per user × key × model × backend
    /// (see [`crate::usage`]).
    pub usage: crate::usage::UsageLedger,
    /// Events evicted from the front of `logs` so far. The event at index `i`
    /// of the ring has the stable sequence number `logs_evicted + i`, which
    /// the web UI uses to fetch one event's full content.
    pub logs_evicted: std::sync::atomic::AtomicU64,
    /// Assigns per-request log correlation ids (see [`LogEvent::rid`]).
    pub rid_seq: std::sync::atomic::AtomicU64,
    /// The security audit: its runtime switches, its queue, and the verdicts the
    /// live views still show (see [`crate::audit`]).
    pub audit: crate::audit::Audit,
    /// Conversation reviews: their queue, prompt library and worker switches
    /// (see [`crate::review`]).
    pub review: crate::review::Review,
    /// The lease scheduler registry (see [`crate::scheduler::registry`]):
    /// one runtime per lease-mode engine, keyed by url. Off until the config
    /// carries scheduler settings; the fair path ignores it entirely.
    pub scheduler: Arc<crate::scheduler::registry::SchedulerRegistry>,
}

/// One line of the Logs panel: a request entering ("IN") or leaving
/// ("OUT") the proxy, or a model-control action ("CTL").
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogEvent {
    pub at: std::time::SystemTime,
    /// "IN" | "OUT" | "CTL"
    pub dir: &'static str,
    pub user: String,
    pub model: Option<String>,
    pub backend: Option<String>,
    /// Status code or short note ("queued", "dropped", …).
    pub info: String,
    /// Optional body/response content preview (truncated to the configured
    /// limit) for IN/OUT events; None for drops and control actions.
    /// Reference-counted: the dashboard snapshots the newest events on every
    /// refresh, and these strings run to `log_content_limit` (1 MiB by default).
    pub content: Option<Arc<String>>,
    /// Correlation id of the proxied request this event belongs to: the IN and
    /// OUT events of one request share it, which is how the web UI pairs them
    /// into a round. `None` for control actions and refused-before-dispatch
    /// events that have no matching twin.
    pub rid: Option<u64>,
    /// Conversation tag (`SessionKey::tag`) of the request; `None` for
    /// sticky-less traffic and control actions.
    pub session: Option<String>,
    /// True when `content` is absent because body-text capture is switched off
    /// for this request's tenant, key or backend — not because there was none.
    pub redacted: bool,
}

/// Half-life of a user's fair-share score: load older than this counts half
/// as much when deciding whose turn it is.
const FAIR_SHARE_HALF_LIFE: std::time::Duration = std::time::Duration::from_secs(300);

/// Recent scheduling load for one user, as an exponentially decaying score.
///
/// Ordering used to be by `processed_counts`, which is cumulative since
/// startup and only counts fully delivered responses. Two things went wrong
/// with that: a tenant whose requests always failed or disconnected never
/// incremented it and so kept permanent priority over everyone else, and on a
/// long-lived proxy a newcomer started thousands of requests "behind" an
/// incumbent and monopolized every backend until it caught up. This score is
/// charged when a request is DISPATCHED — whatever the outcome — and halves
/// every [`FAIR_SHARE_HALF_LIFE`], so the order reflects recent load only.
#[derive(Clone, Copy, Debug)]
pub struct FairShare {
    score: f64,
    /// Both the decay reference point and the user's last-seen time.
    updated: std::time::Instant,
}

impl FairShare {
    fn new(now: std::time::Instant) -> Self {
        Self {
            score: 0.0,
            updated: now,
        }
    }

    /// The score as of `now`, after decay. Cheap and side-effect free.
    pub(crate) fn value_at(&self, now: std::time::Instant) -> f64 {
        let elapsed = now.saturating_duration_since(self.updated).as_secs_f64();
        self.score * 0.5f64.powf(elapsed / FAIR_SHARE_HALF_LIFE.as_secs_f64())
    }

    /// Roll the decay forward to `now` without adding load — marks the user
    /// as seen while keeping the decay maths exact.
    fn touch(&mut self, now: std::time::Instant) {
        self.score = self.value_at(now);
        self.updated = now;
    }

    /// Roll forward and charge one dispatched request.
    fn charge(&mut self, now: std::time::Instant) {
        self.touch(now);
        self.score += 1.0;
    }

    /// When this user was last seen (request arrived or was dispatched).
    fn last_seen(&self) -> std::time::Instant {
        self.updated
    }
}

/// What identifies a conversation for sticky routing. A model is part of the
/// key because a different model is a different KV cache: moving between models
/// is not "staying put".
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct SessionKey {
    pub conversation: String,
    pub model: String,
}

impl SessionKey {
    /// Stable short tag for the UI's session views: six hex digits of the
    /// conversation. Collision across sessions at 16M in 24 bits is ~0% for any
    /// realistic number of live conversations.
    pub fn tag(&self) -> String {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        self.conversation.hash(&mut h);
        format!("{:06x}", h.finish() & 0x00ff_ffff)
    }
}

/// How far a session jumps the queue. `Normal` is the fair order everything
/// else follows; `High` is first inside its own tenant and cannot affect anyone
/// else's place; `Top` is first on the whole board, is never held back by the
/// cache hold-back and may run one request over a backend's slot count to stay
/// on the backend that holds its context. `Low` is the mirror of `High`: last
/// inside its own tenant, and between tenants it takes a turn only once no
/// other tenant waits with a normal-or-above task that can route — scheduled
/// work fills free capacity, it never costs anyone a turn. After [`LOW_AGING`]
/// of waiting a low task is scheduled as `Normal`, so it cannot starve.
/// Ordering follows declaration order.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum Priority {
    /// The batch class: below `low`, and otherwise deferred like it. Claims
    /// follow `low`'s rule (deference, never clamped down).
    Background,
    Low,
    #[default]
    Normal,
    High,
    Top,
}

impl Priority {
    /// The level a tenant's `X-Session-Priority` asks for; anything unrecognised
    /// (including an absent header) is `Normal`.
    fn parse(v: Option<&str>) -> Self {
        match v.map(str::trim).map(str::to_ascii_lowercase) {
            Some(s) if s == "top" => Priority::Top,
            Some(s) if s == "high" => Priority::High,
            Some(s) if s == "low" => Priority::Low,
            Some(s) if s == "background" => Priority::Background,
            _ => Priority::Normal,
        }
    }

    /// Name as it travels in the API and the UI payload.
    pub fn as_str(&self) -> &'static str {
        match self {
            Priority::Background => "background",
            Priority::Low => "low",
            Priority::Normal => "normal",
            Priority::High => "high",
            Priority::Top => "top",
        }
    }

    pub fn from_name(v: &str) -> Option<Self> {
        match v.trim().to_ascii_lowercase().as_str() {
            "background" => Some(Priority::Background),
            "low" => Some(Priority::Low),
            "normal" => Some(Priority::Normal),
            "high" => Some(Priority::High),
            "top" => Some(Priority::Top),
            _ => None,
        }
    }
}

/// A conversation's human label and scheduling level, as resolved for one
/// request. The label is display-only: it is never part of `SessionKey`, so
/// renaming a session cannot re-key it and lose its affinity mid-thread.
pub fn sanitize_label(raw: Option<&str>) -> Option<String> {
    let mut out = String::new();
    for ch in raw?.chars() {
        if out.len() >= 64 {
            break;
        }
        if ch.is_control() || ch.is_whitespace() {
            if !out.ends_with('-') && !out.is_empty() {
                out.push('-');
            }
            continue;
        }
        if !(ch.is_ascii_graphic() || ch.is_alphabetic() || ch.is_numeric()) {
            continue;
        }
        out.extend(ch.to_lowercase());
    }
    let trimmed = out.trim_matches('-');
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// How many characters a tenant may claim as its identity.
const MAX_IDENTITY_LEN: usize = 64;

/// The queue/stats/blocking identity a keyless request claims with `X-User-ID`.
///
/// The header is unauthenticated, so it is treated as hostile input rather than
/// as a name: it is the key of every per-user map and the string written into
/// the request log and the dashboard, so an unbounded or control-character-laden value
/// is an unbounded, terminal-poisoning one. Whitespace and control characters
/// collapse to `-` (as session labels do), non-printing and symbolic characters
/// outside ASCII (emoji, combining marks) are dropped, `:` is dropped — tenant
/// names cannot contain one, so this is also what keeps the reserved
/// `unverified:<name>` namespace unforgable from a header — and an empty result
/// is `anonymous`. Case is preserved: identity equality is what it always was.
pub fn sanitize_identity(raw: &str) -> String {
    let mut out = String::new();
    for ch in raw.chars() {
        if out.chars().count() >= MAX_IDENTITY_LEN {
            break;
        }
        if ch.is_control() || ch.is_whitespace() {
            if !out.ends_with('-') && !out.is_empty() {
                out.push('-');
            }
            continue;
        }
        if ch == ':' || (!ch.is_ascii_graphic() && !ch.is_alphabetic() && !ch.is_numeric()) {
            continue;
        }
        out.push(ch);
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() {
        "anonymous".to_string()
    } else {
        trimmed.to_string()
    }
}


/// The backend a conversation was last served by.
#[derive(Clone, Debug)]
pub struct Affinity {
    pub backend_url: String,
    last_use: std::time::Instant,
    /// Hard engine pin (design D6): the session leases (or warm-resides) on
    /// a lease-mode engine, so its turns come back to this engine even when
    /// another one idles — `sticky_lag` never moves it. The health round
    /// drops the pin when the engine falls offline, and the session then
    /// routes normally, pays one cold prefill and pins to its new engine.
    hard: bool,
}

/// An operator's priority pin on one conversation, with when it was set (idle
/// pins are pruned like the other per-session tables).
#[derive(Clone, Copy, Debug)]
pub struct SessionPin {
    pub level: Priority,
    pub since: std::time::Instant,
}

/// A conversation the backend served this many times more recently than its
/// last own service is treated as cache-resident and never held back: those
/// are the turns the cache still holds.
const CACHE_GRACE: usize = 2;

/// A cache-cold front request yields at most this many cache-hot dispatches
/// before it goes regardless — the fairness bound on [`cold_hold`].
const CACHE_HOLD_PASSES: u8 = 16;

/// A `low` task that has waited this long is scheduled as `Normal`: the
/// starvation guard on [`Priority::Low`]'s between-tenant deference, bounding
/// the worst-case wait for scheduled work under sustained normal traffic.
const LOW_AGING: std::time::Duration = std::time::Duration::from_secs(30 * 60);

/// The last measured prefill hit at or above this keeps a conversation in
/// front: its prefix is resident and its next turn is nearly free.
const CACHE_HOT_HIT_PCT: u8 = 50;

/// The longest a measured cache hit is trusted. Older than this the conversation
/// is simply unknown (an idle eviction may have flushed it), and unknown is
/// never treated as cold.
const CACHE_STATE_TTL: std::time::Duration = std::time::Duration::from_secs(300);

/// How long a conversation's row (hit measurement + turn history) is kept
/// before prune drops it. Longer than [`CACHE_STATE_TTL`] on purpose: under
/// saturation a conversation may only get served every few minutes, and the
/// turn count — the evidence that a miss is cache contention rather than a
/// first turn — must survive that.
const CACHE_HISTORY_MAX_AGE: std::time::Duration = std::time::Duration::from_secs(4 * 3600);

/// How long a session's follow-up request outranks every other user's queue
/// (and how long its slot is held, see [`hold_window`]) when nothing is
/// measured about that session yet: the client's local tool time between
/// receiving an answer and sending the next request. Measured on the
/// reference deployment's request log — median 0.5 s, p99 4.1 s, max 4.3 s
/// over 595 turn-to-turn continuations.
const SLOT_RESERVE: std::time::Duration = std::time::Duration::from_secs(5);

/// Bounds on the adaptive queue-priority window (see [`reorder_window`]).
const SLOT_RESERVE_MIN: std::time::Duration = std::time::Duration::from_secs(2);
const SLOT_RESERVE_MAX: std::time::Duration = std::time::Duration::from_secs(30);

/// Bounds on how long a freed slot is kept idle for the session's follow-up
/// (see [`hold_window`]). The cap is the point of the whole design: turn gaps
/// are bimodal — on the 2026-12-10 production log 68% were under 1 s, 90%
/// under 5 s, 92% under 10 s, and the rest were builds, test runs or a human
/// typing (20–600 s). An idle slot held through one of those costs more than
/// the 90–120 s re-prefill it would save, so the hold covers the fast mode
/// only; a slow follow-up still gets queue priority ([`reorder_window`]).
const SLOT_HOLD_MIN: std::time::Duration = std::time::Duration::from_secs(1);
const SLOT_HOLD_MAX: std::time::Duration = std::time::Duration::from_secs(10);

/// A turn whose prompt was smaller than this is cheap to re-prefill (about
/// 5 s at the ~1.7k tok/s measured on the reference backend): its slot is not
/// worth keeping idle.
const SLOT_HOLD_MIN_PROMPT_TOKENS: u64 = 8_000;

/// How many recent turn-to-turn gaps a session's reservation remembers.
const SLOT_GAP_RING: usize = 20;

/// How many consecutive dispatches a session may win on its reservation
/// before it must stand in the ordinary fair order for one round. Without it
/// a never-quiet agent keeps the slot indefinitely — fine for its cache, not
/// for the queue behind it.
const SLOT_RESERVE_CHAIN: u16 = 64;

/// A follow-up observed this far after the previous completion is a new
/// engagement, not a tool turnaround: it never feeds the gap history.
const SLOT_GAP_IGNORE: std::time::Duration = std::time::Duration::from_secs(900);

/// One backend slot kept free for a session's follow-up: until `until`, the
/// backend counts as full for every other session (see [`live_holds`]).
#[derive(Clone, Debug)]
pub struct SlotHold {
    backend_url: String,
    /// [`model_concurrency_key`] of the turn that finished, so the hold also
    /// counts against that model's per-backend limit.
    model_key: Option<String>,
    until: std::time::Instant,
}

/// What the reservation knows about one session: when its last turn
/// completed, its recent turn-to-turn gaps (ms, a ring of
/// [`SLOT_GAP_RING`]), how many reserved dispatches it has won in a row, and
/// the slot it holds right now, if any.
#[derive(Clone, Debug)]
pub struct SlotReserve {
    at: std::time::Instant,
    gaps_ms: [u32; SLOT_GAP_RING],
    /// Valid entries in `gaps_ms` (the ring fills before it wraps).
    gaps_len: u8,
    /// Next write position in `gaps_ms`.
    gaps_next: u8,
    chain: u16,
    hold: Option<SlotHold>,
}

impl SlotReserve {
    fn new(at: std::time::Instant) -> Self {
        SlotReserve {
            at,
            gaps_ms: [0; SLOT_GAP_RING],
            gaps_len: 0,
            gaps_next: 0,
            chain: 0,
            hold: None,
        }
    }

    fn push_gap(&mut self, gap: std::time::Duration) {
        let ms = gap.as_millis().min(u32::MAX as u128) as u32;
        self.gaps_ms[self.gaps_next as usize] = ms;
        self.gaps_next = ((self.gaps_next as usize + 1) % SLOT_GAP_RING) as u8;
        self.gaps_len = (self.gaps_len as usize + 1).min(SLOT_GAP_RING) as u8;
    }

    /// The `pct`-th percentile (nearest rank) of the remembered gaps;
    /// `None` before the first one.
    fn gap_pct(&self, pct: usize) -> Option<std::time::Duration> {
        let n = self.gaps_len as usize;
        if n == 0 {
            return None;
        }
        let mut g: Vec<u32> = self.gaps_ms[..n].to_vec();
        g.sort_unstable();
        let rank = (pct * n).div_ceil(100).clamp(1, n);
        Some(std::time::Duration::from_millis(g[rank - 1] as u64))
    }
}

/// How long a session's follow-up keeps queue priority after its last turn:
/// 1.5x its worst remembered pause — a session keeps its place at least as
/// long as it recently hesitated, so a fleet with slow tools is not scheduled
/// by one deployment's median — clamped to
/// [`SLOT_RESERVE_MIN`]..=[`SLOT_RESERVE_MAX`]. Costs nothing when the
/// session does not come back: it only reorders a request already queued.
fn reorder_window(e: &SlotReserve) -> std::time::Duration {
    match e.gap_pct(100) {
        None => SLOT_RESERVE,
        Some(worst) => worst.mul_f64(1.5).clamp(SLOT_RESERVE_MIN, SLOT_RESERVE_MAX),
    }
}

/// How long a finished turn's slot is kept idle for the session's follow-up:
/// 1.5x the session's TYPICAL pause (p80 of the last [`SLOT_GAP_RING`] gaps,
/// not the worst — one 3-minute build must not idle a slot for dozens of
/// turns), clamped to [`SLOT_HOLD_MIN`]..=[`SLOT_HOLD_MAX`]. The hold ends
/// early the moment the follow-up dispatches.
fn hold_window(e: &SlotReserve) -> std::time::Duration {
    match e.gap_pct(80) {
        None => SLOT_RESERVE,
        Some(typical) => typical.mul_f64(1.5).clamp(SLOT_HOLD_MIN, SLOT_HOLD_MAX),
    }
}

/// The last measured prefix-cache hit of one conversation on one backend,
/// taken from the backend's own usage stats. This is what tells the scheduler
/// whose context is currently resident where.
#[derive(Clone, Copy, Debug)]
pub struct ConvCache {
    hit_pct: u8,
    at: std::time::Instant,
    /// Completed turns of this conversation on this backend. A first-turn
    /// miss is not evidence of cache contention — the context was simply
    /// never there — so it never holds.
    turns: u32,
    /// Tokens the backend evaluated last turn plus what it decoded since —
    /// the estimated incremental prefill work of the next turn if the cache
    /// kept everything else. `None` for servers that report no `prompt_eval`.
    inc_tok: Option<u64>,
    /// Cumulative prefill seconds this conversation lost to cache evictions
    /// on this backend (see [`estimate_cache_waste`]); `None` = unmeasurable.
    waste_secs: f64,
    /// Turns on this backend where the estimate was above zero.
    waste_events: u32,
}

/// The share of a prompt the backend served from its prefix cache, percent
/// 0–100 — the same accounting as the activity view's `cache %` column.
/// `None` when the server reported no prompt counts at all.
fn cache_hit_pct(prompt: u64, evaluated: Option<u64>) -> Option<u8> {
    let evaluated = evaluated?;
    if prompt == 0 {
        return None;
    }
    Some(100u8.saturating_sub((evaluated.min(prompt) * 100 / prompt) as u8))
}

/// Remember how much of this conversation's prompt the backend skipped, and
/// add what this turn lost to an eviction (`waste`, see [`estimate_cache_waste`]).
fn record_conv_cache(
    state: &AppState,
    key: &SessionKey,
    backend_url: &str,
    hit_pct: u8,
    inc_tok: Option<u64>,
    waste: f64,
) {
    let mut table = state.conv_cache.lock_or_recover();
    let entry = table.entry((key.clone(), backend_url.to_string())).or_insert(ConvCache {
        hit_pct: 0,
        at: std::time::Instant::now(),
        turns: 0,
        inc_tok: None,
        waste_secs: 0.0,
        waste_events: 0,
    });
    entry.turns = entry.turns.saturating_add(1);
    entry.hit_pct = hit_pct;
    entry.inc_tok = inc_tok;
    entry.waste_secs += waste;
    if waste > 0.0 {
        entry.waste_events += 1;
    }
    entry.at = std::time::Instant::now();
}

/// What the previous turn left behind in the KV cache for this conversation
/// on this backend, before the current turn overwrites the entry.
fn conv_cache_prior(state: &AppState, key: &SessionKey, backend_url: &str) -> Option<ConvCache> {
    state
        .conv_cache
        .lock_or_recover()
        .get(&(key.clone(), backend_url.to_string()))
        .copied()
}

/// Prefill seconds this turn burned re-evaluating context the backend already
/// had before an eviction forced a full re-prefill.
///
/// Even a perfect cache must re-evaluate `prompt - prev_inc` tokens: the
/// previous answer re-enters the prompt and was only ever *decoded*, and any
/// new user/tool content is genuinely new. Everything evaluated beyond that
/// floor had been prefilled here before and was evicted in between; its share
/// of the measured prefill time is the waste.
///
/// `None` (never zero) when the numbers say nothing: no prior turn on this
/// backend (a first turn's miss is not eviction — the context was simply
/// never there), a backend that reports no eval counts, or a prompt that was
/// essentially all cache hit. `prev` must be this conversation's own entry
/// from before this turn; `turns == 0` (never completed a turn here) is
/// never waste. Ollama folds model loading into its `prompt_eval_duration`,
/// so its numbers are an upper bound.
/// `shortcut: assumes one live conversation per session key per backend; a
/// tenant whose turns interleave two models never accumulates two turns under
/// one key here (the model is part of the key), so nothing is misattributed.`
fn estimate_cache_waste(prompt: u64, prompt_secs: f64, prev: Option<&ConvCache>) -> Option<f64> {
    let prev = prev.filter(|p| p.turns >= 1)?;
    let inc = prev.inc_tok?;
    if prev.hit_pct >= 95 {
        return None;
    }
    let refeed_floor = prompt.saturating_sub(inc);
    // A prompt no larger than the previous increment gives no evidence of an
    // eviction: a shrinking (truncated) context is not the scheduler's problem.
    if refeed_floor == 0 {
        return None;
    }
    let evicted = prompt.saturating_sub(refeed_floor); // = min(prompt, inc)
    if evicted == 0 {
        return None;
    }
    // A turn that hit almost everything had nothing evicted.
    let hit_now = 100u64.saturating_sub(evicted * 100 / prompt);
    if hit_now >= 95 {
        return None;
    }
    Some(prompt_secs * evicted as f64 / prompt as f64)
}

/// Note a finished turn so the session's follow-up keeps queue priority
/// (see [`slot_reserved`]) and, when `hold` names the backend and model the
/// turn ran on, keep that slot free for the follow-up for [`hold_window`]
/// (see [`live_holds`]). Returns whether a hold was placed. No hold past the
/// consecutive-win cap: that round belongs to the ordinary fair order.
fn reserve_slot(
    state: &AppState,
    key: &SessionKey,
    hold: Option<(String, Option<String>)>,
) -> bool {
    let now = std::time::Instant::now();
    let mut table = state.slot_reserve.lock_or_recover();
    let entry = table.entry(key.clone()).or_insert_with(|| SlotReserve::new(now));
    entry.at = now;
    entry.hold = hold
        .filter(|_| entry.chain < SLOT_RESERVE_CHAIN)
        .map(|(backend_url, model_key)| SlotHold {
            backend_url,
            model_key,
            until: now + hold_window(entry),
        });
    entry.hold.is_some()
}

/// Whether a finished turn's slot is worth keeping idle for the follow-up:
/// the session is not `low` (low sessions free their slot at once), the
/// prompt was big enough that a re-prefill would hurt, and the response did
/// not end the conversation's work — a `tool_calls` finish means the client
/// is about to send its next turn; a plain `stop` means it waits on a human.
/// Unknown finishes hold: that is the agent case, and the hold is short.
fn hold_worthwhile(
    priority: Priority,
    prompt_tokens: u64,
    finish: Option<crate::metrics::Finish>,
) -> bool {
    priority > Priority::Low
        && prompt_tokens >= SLOT_HOLD_MIN_PROMPT_TOKENS
        && finish != Some(crate::metrics::Finish::Stop)
}

/// Feed the observed client turnaround of a dispatching follow-up into the
/// session's reservation: `arrived` is when the request entered the queue, so
/// the gap since the last completion is exactly the tool time the reservation
/// exists to cover. Also tracks the chain of consecutive reserved wins: a win
/// at the cap resets it, forcing exactly one ordinary fair round every
/// [`SLOT_RESERVE_CHAIN`] turns, and any dispatch that came in outside the
/// window resets it too. Releases the session's slot hold (the follow-up is
/// taking a slot now) and returns whether one was still live.
fn note_follow_up(state: &AppState, key: &SessionKey, arrived: std::time::Instant) -> bool {
    let mut table = state.slot_reserve.lock_or_recover();
    let Some(entry) = table.get_mut(key) else {
        return false;
    };
    let now = std::time::Instant::now();
    let held = entry.hold.take().is_some_and(|h| h.until > now);
    let Some(gap) = arrived.checked_duration_since(entry.at) else {
        entry.chain = 0; // queued during its own previous turn: not a turnaround
        return held;
    };
    if gap >= SLOT_GAP_IGNORE {
        entry.chain = 0; // a new engagement, not a running cycle
        return held;
    }
    entry.chain = if gap < reorder_window(entry) {
        if entry.chain >= SLOT_RESERVE_CHAIN {
            0
        } else {
            entry.chain.saturating_add(1)
        }
    } else {
        0
    };
    entry.push_gap(gap);
    held
}

/// The slot holds in force at `now`, as `(session, hold)`; expired holds are
/// dropped from the table on the way and counted in the return's second
/// field.
fn live_holds(
    table: &mut HashMap<SessionKey, SlotReserve>,
    now: std::time::Instant,
) -> (Vec<(SessionKey, SlotHold)>, usize) {
    let mut live = Vec::new();
    let mut expired = 0;
    for (k, e) in table.iter_mut() {
        match &e.hold {
            Some(h) if h.until > now => live.push((k.clone(), h.clone())),
            Some(_) => {
                e.hold = None;
                expired += 1;
            }
            None => {}
        }
    }
    (live, expired)
}

/// Slots on `backend_url` held for sessions other than `session` — what a
/// task of `session` must count as occupied — overall and for `model_key`.
fn held_for_others(
    holds: &[(SessionKey, SlotHold)],
    backend_url: &str,
    session: Option<&SessionKey>,
    model_key: Option<&str>,
) -> (usize, usize) {
    let mut all = 0;
    let mut model = 0;
    for (k, h) in holds {
        if h.backend_url != backend_url || Some(k) == session {
            continue;
        }
        all += 1;
        if model_key.is_some() && h.model_key.as_deref() == model_key {
            model += 1;
        }
    }
    (all, model)
}

/// Live slot holds on `backend_url` (all sessions).
fn holds_on(state: &AppState, backend_url: &str) -> usize {
    let now = std::time::Instant::now();
    state
        .slot_reserve
        .lock_or_recover()
        .values()
        .filter(|e| e.hold.as_ref().is_some_and(|h| h.backend_url == backend_url && h.until > now))
        .count()
}

/// The earliest moment a live hold runs out, so an idle dispatcher wakes to
/// hand the slot on instead of sleeping a full tick past it.
fn next_hold_expiry(state: &AppState) -> Option<std::time::Instant> {
    state
        .slot_reserve
        .lock_or_recover()
        .values()
        .filter_map(|e| e.hold.as_ref().map(|h| h.until))
        .min()
}

/// Decide whether a user's front request should wait this selection round.
/// Its conversation last MISSED the prefix cache on the backend that last
/// served it, that backend reports its KV cache (halogen with metrics — a
/// plain Ollama reports nothing and is never held) and the conversation's
/// estimated next-turn increment does not fit the free KV (or the backend
/// cannot size it and the cache is simply not empty), more recently served
/// conversations may still own that cache (the grace window), and the request
/// has not yet spent [`CACHE_HOLD_PASSES`] yields.
///
/// Why a yield budget instead of a wait bound: under a saturated backlog every
/// request has already waited longer than any sane time valve, so a time bound
/// disarms exactly when the hold-back matters; a per-request yield budget
/// bounds the hold itself whatever the queue depth.
///
/// Every unknown counts as not cold: no session identity, no fresh
/// measurement, or a backend that reports no KV usage.
fn cold_hold(
    session_key: Option<&SessionKey>,
    passes: u8,
    affinity: &HashMap<SessionKey, Affinity>,
    conv_cache: &HashMap<(SessionKey, String), ConvCache>,
    backends: &[BackendStatus],
    now: std::time::Instant,
) -> bool {
    if passes >= CACHE_HOLD_PASSES {
        return false;
    }
    let Some(key) = session_key else {
        return false;
    };
    let Some(aff) = affinity.get(key) else {
        return false;
    };
    let Some(entry) = conv_cache.get(&(key.clone(), aff.backend_url.clone())) else {
        return false;
    };
    if now.saturating_duration_since(entry.at) >= CACHE_STATE_TTL {
        return false;
    }
    if entry.hit_pct >= CACHE_HOT_HIT_PCT || entry.turns < 2 {
        return false;
    }
    // The conversations served most recently still own the cache: their turns
    // are the cheap ones; this one would only evict them.
    let fresher = conv_cache
        .iter()
        .filter(|((k, url), c)| {
            url == &aff.backend_url
                && k != key
                && now.saturating_duration_since(c.at) < CACHE_STATE_TTL
                && c.at > entry.at
        })
        .count();
    if fresher < CACHE_GRACE {
        return false;
    }
    // The budget rule, when both sides are measured: the next turn's
    // incremental prefill (what the backend evaluated and decoded last turn)
    // against the free KV it reports. A conversation whose increment does not
    // fit evicts the resident set however it is ordered: send it to the back.
    // When either side is unmeasured (no `prompt_eval`, no reported context
    // size) fall back to the pressure signal alone: a not-empty cache means
    // somebody could be evicted.
    let Some(b) = backends.iter().find(|b| b.url == aff.backend_url) else {
        return false;
    };
    // shortcut: sums resident model contexts as the KV pool; if a multi-model
    // backend turns out to keep per-model pools, size it from that instead.
    match (entry.inc_tok, b.kv_free_pct, b.loaded_ctx.values().sum::<u64>()) {
        (Some(inc), Some(free_pct), total) if total > 0 && free_pct < 100 => {
            inc > total.saturating_mul(free_pct as u64) / 100
        }
        (_, Some(free_pct), _) => free_pct < 100,
        _ => false,
    }
}

/// A first prompt at least this large (estimated as body bytes / 4) is a
/// multi-minute prefill on the reference backend: 100–200k-token new sessions
/// took 74–127 s in the 2026-12-10 incident.
const NEW_BIG_PROMPT_TOKENS: u64 = 32_000;

/// Whether this request should give way to cache-hot turns: a large prompt
/// from a conversation the proxy has no cache record of anywhere (a new
/// session, or one with no session identity). Its prefill evicts the working
/// set of the sessions mid-cycle, so it lines up behind them — for at most
/// [`CACHE_HOLD_PASSES`] dispatches, the same yield budget [`cold_hold`] has.
/// A `top` request never waits.
fn defer_new_big(t: &Task, conv_cache: &HashMap<(SessionKey, String), ConvCache>) -> bool {
    t.priority != Priority::Top
        && t.cache_passes < CACHE_HOLD_PASSES
        && t.body.len() as u64 / 4 >= NEW_BIG_PROMPT_TOKENS
        && t.session_key
            .as_ref()
            .is_none_or(|k| !conv_cache.keys().any(|(ck, _)| ck == k))
}

/// Whether this session finished a turn recently enough that its queued
/// follow-up goes first this round: inside its adaptive reservation window
/// (see [`reorder_window`]) and under the consecutive-win cap
/// ([`SLOT_RESERVE_CHAIN`]). Fail-open: an unknown session or no reservation
/// is never privileged.
fn slot_reserved(
    session_key: Option<&SessionKey>,
    reserved: &HashMap<SessionKey, SlotReserve>,
    now: std::time::Instant,
) -> bool {
    session_key.is_some_and(|key| {
        reserved.get(key).is_some_and(|e| {
            e.chain < SLOT_RESERVE_CHAIN
                && now.saturating_duration_since(e.at) < reorder_window(e)
        })
    })
}

/// Bytes of a prompt's canonical form fed into the fingerprint. The leading
/// turns are what identifies a thread, so a bounded prefix is enough and a
/// 200k-token body never has to be hashed whole.
const FINGERPRINT_BYTES: usize = 16 * 1024;

/// True for routes that carry a conversation, the only ones worth fingerprinting.
pub fn is_conversation_path(path: &str) -> bool {
    matches!(
        path,
        "/api/chat" | "/api/generate" | "/v1/chat/completions" | "/v1/completions"
    )
}

/// The sticky-routing key for a request, or `None` for no affinity.
///
/// Explicit session ids always win when present, whatever the mode: a client
/// that tells us which thread a request belongs to is more reliable than any
/// guess we can make from the prompt. Otherwise `prompt` mode fingerprints the
/// conversation (chat clients resend the whole history every turn, so two turns
/// of one thread share a prefix) and `identity` mode falls back to the tenant
/// id, which is right for one-session-per-user setups and wrong for a tenant
/// running several conversations at once.
///
/// Only completion routes are keyed; a metadata read or a pull has no cache to
/// stay near.
pub fn derive_session_key(
    mode: StickyMode,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    model: Option<&str>,
    user: &str,
) -> Option<SessionKey> {
    if mode == StickyMode::Off || !is_conversation_path(path) {
        return None;
    }
    let conversation = session_id_header(headers).or_else(|| match mode {
        // One pass over the body: an explicit `prompt_cache_key` if the client
        // sent one, else the fingerprint of the prompt.
        StickyMode::Prompt => {
            let fp = parse_prompt(body)?;
            fp.prompt_cache_key
                .clone()
                .or_else(|| prompt_fingerprint(&fp).map(|fp| format!("p:{fp:016x}")))
        }
        StickyMode::Header => body_cache_key(body),
        StickyMode::Identity => Some(format!("u:{user}")),
        StickyMode::Off => None,
    })?;
    Some(SessionKey {
        conversation,
        model: model.unwrap_or("-").to_string(),
    })
}

/// An explicit conversation id: the `X-Session-Id` request header, or
/// OpenAI / Ollama's own `prompt_cache_key` body field.
fn session_id_header(headers: &HeaderMap) -> Option<String> {
    headers
        .get("x-session-id")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_string)
}

/// Run `get` over a JSON object body without buffering fields it never asks
/// for, mirroring [`extract_requested_model`]'s no-parse-into-Value approach.
/// Non-object bodies (and any parse error) yield `None`.
fn json_object_get<T>(body: &[u8], get: impl FnOnce(T) -> Option<String>) -> Option<String>
where
    T: serde::de::DeserializeOwned,
{
    if body
        .iter()
        .find(|b| !b.is_ascii_whitespace())
        .is_none_or(|b| *b != b'{')
    {
        return None;
    }
    serde_json::from_slice::<T>(body).ok().and_then(get)
}

/// A client-supplied `prompt_cache_key` in the body, if it has one.
fn body_cache_key(body: &[u8]) -> Option<String> {
    #[derive(Deserialize)]
    struct CacheKey {
        #[serde(default)]
        prompt_cache_key: Option<String>,
    }
    json_object_get(body, |v: CacheKey| v.prompt_cache_key)
}

/// The conversation-defining fields of a completion body.
#[derive(Deserialize)]
struct Fp {
    #[serde(default)]
    prompt_cache_key: Option<String>,
    #[serde(default)]
    prompt: Option<serde_json::Value>,
    #[serde(default)]
    messages: Option<Vec<serde_json::Value>>,
}

/// The body as an [`Fp`], or `None` for a body that is not a JSON object.
fn parse_prompt(body: &[u8]) -> Option<Fp> {
    // The visitor pulls just the conversation fields out of the object and
    // ignores the rest (sampling params, tools, the whole tool schema ...).
    struct FpVisitor;
    impl<'de> serde::de::Visitor<'de> for FpVisitor {
        type Value = Fp;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("a JSON object")
        }
        fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Fp, A::Error> {
            let mut prompt = None;
            let mut messages = None;
            let mut prompt_cache_key = None;
            while let Some(key) = map.next_key::<String>()? {
                match key.as_str() {
                    "prompt" => prompt = Some(map.next_value()?),
                    "messages" => messages = Some(map.next_value()?),
                    "prompt_cache_key" => prompt_cache_key = Some(map.next_value()?),
                    _ => {
                        let _ = map.next_value::<serde::de::IgnoredAny>()?;
                    }
                }
            }
            Ok(Fp {
                prompt_cache_key,
                prompt,
                messages,
            })
        }
    }
    <serde_json::Deserializer<serde_json::de::SliceRead>>::from_slice(body)
        .deserialize_any(FpVisitor)
        .ok()
}

/// A stable hash of what identifies a conversation: its first non-system turn.
///
/// That turn is the one part of the request that never changes — every later turn
/// appends to the history and rewrites everything after it, so anything derived
/// from the tail (or from the whole history) gives a different key each turn and
/// the conversation is treated as new on every request. Hashing the opening turn
/// instead keeps one thread on one backend for its whole life, whatever its
/// length. Canonicalised (map keys in sorted order) so whitespace and field order
/// do not change it, capped at [`FINGERPRINT_BYTES`], and a leading `system` turn
/// is skipped so the identity comes from the conversation, not the app's
/// boilerplate. A parse problem means no fingerprint, never a wrong one.
///
/// Two threads that open with the same words (say "hello") collide onto one
/// preference. That is harmless: the key is per tenant and per model, and a
/// preference the scheduler may still override, so the worst case is that one
/// tenant's conversations queue together — which is what they do anyway.
///
/// Cost: one more pass over an already-buffered body per completion request, with
/// the conversation fields held as a tree while they are hashed. That is
/// deliberate: a prefix of the raw bytes would break on whitespace and field
/// order, which is exactly what the fingerprint has to be blind to.
/// shortcut: those fields are parsed whole even though only the opening turn is
/// hashed; replace the parse with a streaming visitor that stops at the first
/// message if chat bodies routinely reach tens of MB.
fn prompt_fingerprint(fp: &Fp) -> Option<u64> {
    let mut h = BudgetHasher::default();
    match (&fp.prompt, &fp.messages) {
        (_, Some(msgs)) => {
            let opening = msgs
                .iter()
                .find(|m| m.get("role").and_then(|r| r.as_str()) != Some("system"))?;
            write_canonical(opening, &mut h);
        }
        (Some(serde_json::Value::String(s)), None) => {
            h.write(&s.as_bytes()[..s.len().min(FINGERPRINT_BYTES)]);
        }
        (Some(v), None) => write_canonical(v, &mut h),
        (None, None) => return None,
    }
    (h.bytes > 0).then(|| h.finish())
}

/// A hasher that counts the bytes fed to it, so the fingerprint can stop early.
#[derive(Default)]
struct BudgetHasher {
    inner: std::collections::hash_map::DefaultHasher,
    bytes: usize,
}

impl std::hash::Hasher for BudgetHasher {
    fn write(&mut self, bytes: &[u8]) {
        self.bytes += bytes.len();
        self.inner.write(bytes);
    }
    fn finish(&self) -> u64 {
        self.inner.finish()
    }
}

/// Hash the canonical form of one JSON value: object keys in sorted order, so
/// two serializations of the same content hash the same.
fn write_canonical(v: &serde_json::Value, h: &mut BudgetHasher) {
    use std::hash::Hash;
    if h.bytes >= FINGERPRINT_BYTES {
        return;
    }
    match v {
        serde_json::Value::Null => h.write(b"n"),
        serde_json::Value::Bool(b) => b.hash(h),
        serde_json::Value::Number(n) => n.to_string().hash(h),
        serde_json::Value::String(s) => {
            h.write(s.as_bytes());
        }
        serde_json::Value::Array(xs) => {
            h.write_u8(b'[');
            for x in xs {
                write_canonical(x, h);
            }
            h.write_u8(b']');
        }
        serde_json::Value::Object(m) => {
            let mut keys: Vec<&String> = m.keys().collect();
            keys.sort();
            h.write_u8(b'{');
            for k in keys {
                h.write(k.as_bytes());
                h.write_u8(b'=');
                write_canonical(&m[k], h);
            }
            h.write_u8(b'}');
        }
    }
}

/// The backend a conversation should prefer, if any, chosen by the scheduler
/// BEFORE the usual least-connections pick.
///
/// A preference, never a pin: if the remembered backend cannot take the request
/// now, or is running more than `sticky_lag` more than the lightest eligible
/// backend, the conversation moves and the mapping follows. A hard pin would
/// stall the user's own queue — the scheduler takes the first ROUTABLE task per
/// user, so tasks pinned to a busy backend all sit unroutable while other
/// backends idle. Moving costs one re-prefill; stalling costs everything behind
/// it in that queue.
/// The backend a conversation should come back to, when the remembered one is
/// still fresh (`sticky_ttl`). Used where the caller only needs the URL — the
/// overbook test above — before the full eligibility check in
/// [`pick_sticky_backend`].
fn sticky_url_within_ttl(state: &AppState, key: &SessionKey) -> Option<String> {
    let ttl = std::time::Duration::from_secs(
        state
            .sticky_ttl
            .load(std::sync::atomic::Ordering::Relaxed),
    );
    let now = std::time::Instant::now();
    state.affinity.lock_or_recover().get(key).and_then(|a| {
        (now.saturating_duration_since(a.last_use) <= ttl).then(|| a.backend_url.clone())
    })
}

fn pick_sticky_backend(
    state: &AppState,
    key: &SessionKey,
    eligible: &[usize],
    backends: &[BackendStatus],
    min_conns: usize,
    top: bool,
    occ: &dyn Fn(usize) -> usize,
) -> Option<usize> {
    let ttl = std::time::Duration::from_secs(
        state
            .sticky_ttl
            .load(std::sync::atomic::Ordering::Relaxed),
    );
    let lag = state
        .sticky_lag
        .load(std::sync::atomic::Ordering::Relaxed);
    let now = std::time::Instant::now();
    let mut table = state.affinity.lock_or_recover();
    // A lease-mode engine pin is hard: while the remembered backend is
    // eligible (online and serving the model — offline pins were released
    // with the health round anyway) the conversation stays there even
    // over the lag bar; the turn queues behind its own engine's work.
    let hard = table.get(key).is_some_and(|a| a.hard);
    let idx = table.get(key).and_then(|a| {
        // Fresh = remembered no longer ago than the TTL.
        if now.saturating_duration_since(a.last_use) > ttl {
            return None;
        }
        eligible
            .iter()
            .copied()
            .find(|&i| backends[i].url == a.backend_url)
    })?;
    if !top && !hard && occ(idx) > min_conns + lag as usize {
        state
            .metrics
            .inc(&crate::metrics::AFFINITY_DECISIONS, &["moved"], 1.0);
        return None;
    }
    table.get_mut(key).unwrap().last_use = now;
    state
        .metrics
        .inc(&crate::metrics::AFFINITY_DECISIONS, &["hit"], 1.0);
    Some(idx)
}

/// Remember where a conversation went, so its next turn can come back here.
fn record_affinity(state: &AppState, key: &SessionKey, backend_url: &str) {
    let mut table = state.affinity.lock_or_recover();
    match table.get_mut(key) {
        Some(a) => {
            // A move to another backend drops a hard pin that was never
            // released with the engine (e.g. the engine left lease mode).
            a.hard = a.hard && a.backend_url == backend_url;
            a.backend_url = backend_url.to_string();
            a.last_use = std::time::Instant::now();
        }
        None => {
            table.insert(
                key.clone(),
                Affinity {
                    backend_url: backend_url.to_string(),
                    last_use: std::time::Instant::now(),
                    hard: false,
                },
            );
        }
    }
}

/// Hard-pin a session to its lease-mode engine (design D6): called when the
/// lease scheduler granted this session a slot, so its next turns keep the
/// warm KV there instead of drifting to an emptier engine.
fn pin_engine(state: &AppState, key: &SessionKey, backend_url: &str) {
    let mut table = state.affinity.lock_or_recover();
    match table.get_mut(key) {
        Some(a) => {
            a.backend_url = backend_url.to_string();
            a.last_use = std::time::Instant::now();
            a.hard = true;
        }
        None => {
            table.insert(
                key.clone(),
                Affinity {
                    backend_url: backend_url.to_string(),
                    last_use: std::time::Instant::now(),
                    hard: true,
                },
            );
        }
    }
}

/// Drop the engine pins of backends that are offline (called from the health
/// round): the pinned sessions' next turns route by normal eligibility,
/// pay one cold prefill, and pin to whichever engine serves them. When the
/// old engine returns they stay put — spec "Engine return causes no move".
fn release_offline_engine_pins(state: &AppState, offline: &[String]) {
    if offline.is_empty() {
        return;
    }
    let mut table = state.affinity.lock_or_recover();
    table.retain(|_, a| !(a.hard && offline.iter().any(|u| u == &a.backend_url)));
}

/// Drop conversations idle for longer than `sticky_ttl`, then the idlest past
/// `sticky_max_entries`, plus anything pointing at a backend the proxy no longer
/// has. Runs from the same loop that prunes idle users.
fn prune_affinity(state: &AppState) {
    let ttl = std::time::Duration::from_secs(
        state
            .sticky_ttl
            .load(std::sync::atomic::Ordering::Relaxed),
    );
    let max = state
        .sticky_max_entries
        .load(std::sync::atomic::Ordering::Relaxed) as usize;
    let now = std::time::Instant::now();
    let urls: HashSet<String> = state
        .backends
        .lock_or_recover()
        .iter()
        .map(|b| b.url.clone())
        .collect();
    let mut table = state.affinity.lock_or_recover();
    table.retain(|_, a| {
        now.saturating_duration_since(a.last_use) < ttl && urls.contains(&a.backend_url)
    });
    if table.len() > max {
        let mut idle: Vec<(SessionKey, std::time::Instant)> = table
            .iter()
            .map(|(k, a)| (k.clone(), a.last_use))
            .collect();
        idle.sort_by_key(|(_, seen)| *seen);
        for (k, _) in idle.into_iter().take(table.len() - max) {
            table.remove(&k);
        }
    }
    // Pins live off the tag, so they outlive the conversation that was pinned
    // only as long as something still carries it; a pin on a tag nothing carries
    // (a first request still in flight, a session that has gone) is dropped once
    // past the same idle limit.
    let live: HashSet<String> = table.keys().map(|k| k.tag()).collect();
    state
        .session_pins
        .lock_or_recover()
        .retain(|tag, p| live.contains(tag) || p.since.elapsed() < ttl);
}

/// The conversation label a client sent (`X-Session-Name`), sanitized for the
/// UI. Display only: it never takes part in the session key.
fn session_label_header(headers: &HeaderMap) -> Option<String> {
    sanitize_label(
        headers
            .get("x-session-name")
            .and_then(|v| v.to_str().ok()),
    )
}

/// Whether the client asked to keep this request's body text out of the log:
/// the `X-Redact-Log` header, whose *presence* is the whole flag — the value
/// is ignored. One-way by construction: a client can only ever reduce what is
/// stored about its own request; clearing a tenant/key/backend `redact_log`
/// from the request side is not possible.
fn redact_log_header(headers: &HeaderMap) -> bool {
    headers.contains_key("x-redact-log")
}

/// The level a request goes out at: the operator's pin if there is one (a pin
/// can also hold a session down at `Normal`), else what the tenant claimed
/// (`X-Session-Priority`), capped by `settings.tenant_priority` and refused
/// outright for unauthenticated traffic — a keyless tenant gets no say in the
/// order everyone else queues in. The cap only strips *jumping* privileges, so
/// a `low` claim — deference, not privilege — passes every mode untouched.
pub fn resolve_priority(
    state: &AppState,
    headers: &HeaderMap,
    authenticated: bool,
    key: Option<&SessionKey>,
) -> Priority {
    if let Some(pin) =
        key.and_then(|k| state.session_pins.lock_or_recover().get(&k.tag()).map(|p| p.level))
    {
        return pin;
    }
    if !authenticated {
        return Priority::Normal;
    }
    let claimed = Priority::parse(
        headers
            .get("x-session-priority")
            .and_then(|v| v.to_str().ok()),
    );
    // Neither ordinary traffic nor a request to be *last* needs the cap: the
    // cap exists to stop a tenant jumping the order, and `low` never jumps.
    if claimed <= Priority::Low {
        return claimed;
    }
    match crate::config::TenantPriority::from_u8(
        state.tenant_priority.load(std::sync::atomic::Ordering::Relaxed),
    ) {
        TenantPriority::Off => Priority::Normal,
        // `top` asks to jump other tenants; `self` only allows the intra-tenant
        // jump, so the claim is clamped rather than ignored.
        TenantPriority::Intra => Priority::High,
        TenantPriority::Global => claimed,
    }
}

/// The request a tenant would actually run next: the highest-priority queued
/// one, and the earliest of those. Priority reorders **inside** a tenant only —
/// between tenants the fair order is untouched (the one exception: a tenant
/// whose next task is effectively `low` waits behind the whole fair rotation,
/// see [`low_tier_split`]), which is what keeps one loud tenant's `high`
/// session from costing anyone else a turn.
fn next_pos(q: &VecDeque<Task>) -> Option<usize> {
    (0..q.len()).max_by_key(|&p| (q[p].priority, std::cmp::Reverse(p)))
}

/// The priority a task is **scheduled** at: `low` until [`LOW_AGING`] has passed
/// since it was queued, then `Normal` again. Only order comparisons use this;
/// display, logs and the API keep the declared level. A low request that
/// belongs to a session never ages: the session gate (see [`LowSession`])
/// decides when it runs, and aging would let a parked session walk around it.
fn effective_priority(t: &Task, now: std::time::Instant) -> Priority {
    if t.priority <= Priority::Low
        && t.session_key.is_none()
        && now.duration_since(t.queued_at) >= LOW_AGING
    {
        Priority::Normal
    } else {
        t.priority
    }
}

/// Window of the backend load average the low gate looks at, and how long an
/// evicted low session stays out.
const LOW_LOAD_WINDOW: std::time::Duration = std::time::Duration::from_secs(30 * 60);
const LOW_EVICT_COOLDOWN: std::time::Duration = std::time::Duration::from_secs(30 * 60);

/// A low session starts only while its backend averaged fewer busy slots than
/// this over [`LOW_LOAD_WINDOW`] ...
const LOW_MAX_AVG_LOAD: f64 = 2.0;
/// ... and has fewer than this busy right now (in-flight requests plus slot
/// holds).
const LOW_MAX_ACTIVE: usize = 2;

/// An admitted low session that sends nothing for this long has finished its
/// engagement: its next request goes through the gate again.
const LOW_ADMIT_IDLE: std::time::Duration = SLOT_GAP_IGNORE;

/// Where a `low` session stands with the gate. A low session is decided as a
/// whole, not request by request: per-request deference let a low agent slip
/// into every momentarily free slot mid-cycle and churn the KV cache of the
/// sessions it was supposed to yield to.
///
/// - **Admitted**: the backend was quiet when it started (see [`low_gate_open`]);
///   its follow-ups run without re-checking — its own load must not count
///   against it — until it idles out ([`LOW_ADMIT_IDLE`]) or is evicted.
/// - **Evicted**: a normal-or-above request was left waiting for its backend.
///   The answer in progress finishes; later requests are parked until the
///   cooldown ([`LOW_EVICT_COOLDOWN`]) has passed and the gate opens again.
/// - **Waiting**: parked at the gate, never admitted yet.
///
/// Low sessions never get a slot hold (see [`hold_worthwhile`]).
#[derive(Clone, Debug)]
pub enum LowSession {
    Admitted {
        backend_url: String,
        last_seen: std::time::Instant,
    },
    Evicted {
        at: std::time::Instant,
    },
    Waiting {
        since: std::time::Instant,
    },
}

/// Time-weighted number of busy slots on one backend (in-flight requests plus
/// slot holds), kept as one-minute integrals so the average over the last
/// [`LOW_LOAD_WINDOW`] is exact to the minute.
#[derive(Clone, Debug)]
pub struct LoadTracker {
    started: std::time::Instant,
    last: std::time::Instant,
    current: usize,
    /// `(minute since started, busy-slot seconds in it)`, oldest first.
    buckets: VecDeque<(u64, f64)>,
}

impl LoadTracker {
    pub fn new(now: std::time::Instant) -> Self {
        LoadTracker {
            started: now,
            last: now,
            current: 0,
            buckets: VecDeque::new(),
        }
    }

    fn minute(&self, t: std::time::Instant) -> u64 {
        t.saturating_duration_since(self.started).as_secs() / 60
    }

    /// Integrate the current count up to `now`.
    fn advance(&mut self, now: std::time::Instant) {
        let mut t = self.last;
        while t < now {
            let m = self.minute(t);
            let boundary = self.started + std::time::Duration::from_secs((m + 1) * 60);
            let seg_end = boundary.min(now);
            let secs = seg_end.saturating_duration_since(t).as_secs_f64() * self.current as f64;
            match self.buckets.back_mut() {
                Some((bm, v)) if *bm == m => *v += secs,
                _ => self.buckets.push_back((m, secs)),
            }
            t = seg_end;
        }
        self.last = self.last.max(now);
        let keep_from = self.minute(now).saturating_sub(LOW_LOAD_WINDOW.as_secs() / 60);
        while self.buckets.front().is_some_and(|(m, _)| *m < keep_from) {
            self.buckets.pop_front();
        }
    }

    /// The busy-slot count changed to `count` at `now`.
    pub fn set(&mut self, now: std::time::Instant, count: usize) {
        self.advance(now);
        self.current = count;
    }

    /// Average busy slots over the last [`LOW_LOAD_WINDOW`] (or since the
    /// tracker started, for a younger one — at least a minute, so a restart
    /// does not read one busy second as a busy half hour).
    pub fn avg(&mut self, now: std::time::Instant) -> f64 {
        self.advance(now);
        // The window [now - 30 min, now] covers the current (partial) minute,
        // the 29 before it in full, and the part of the minute 30 back that
        // the current one has not yet replaced.
        let window_min = LOW_LOAD_WINDOW.as_secs() / 60;
        let cur = self.minute(now);
        let age = now.saturating_duration_since(self.started).as_secs_f64();
        let frac = (age - (cur * 60) as f64) / 60.0;
        let total: f64 = self
            .buckets
            .iter()
            .filter_map(|(m, v)| {
                if *m + window_min < cur {
                    None
                } else if *m + window_min == cur {
                    Some(v * (1.0 - frac))
                } else {
                    Some(*v)
                }
            })
            .sum();
        let span = now
            .saturating_duration_since(self.started)
            .clamp(std::time::Duration::from_secs(60), LOW_LOAD_WINDOW);
        total / span.as_secs_f64()
    }
}

/// Record that `url` now has `busy` slots taken (in-flight requests plus slot
/// holds), for the low gate's load average.
fn note_backend_load(state: &AppState, url: &str, busy: usize) {
    let now = std::time::Instant::now();
    state
        .backend_load
        .lock_or_recover()
        .entry(url.to_string())
        .or_insert_with(|| LoadTracker::new(now))
        .set(now, busy);
}

/// Whether a not-yet-admitted low session may start on this backend: its
/// 30-minute average load is under [`LOW_MAX_AVG_LOAD`] and it has fewer than
/// [`LOW_MAX_ACTIVE`] slots busy right now. (The third condition — not
/// evicted recently — is the session's own, see [`low_admission`].)
fn low_gate_open(state: &AppState, url: &str, busy_now: usize) -> bool {
    if busy_now >= LOW_MAX_ACTIVE {
        return false;
    }
    let now = std::time::Instant::now();
    let avg = state
        .backend_load
        .lock_or_recover()
        .get_mut(url)
        .map_or(0.0, |t| t.avg(now));
    avg < LOW_MAX_AVG_LOAD
}

/// What the gate says about a low session's next request.
#[derive(Clone, Debug, PartialEq, Eq)]
enum LowAdmission {
    /// Admitted earlier and still live: it may run, on this backend only.
    Admitted(String),
    /// Evicted inside the cooldown: parked whatever the load.
    Parked,
    /// Not admitted: it may start on a backend whose gate is open.
    Gate,
}

fn low_admission(
    table: &HashMap<SessionKey, LowSession>,
    key: &SessionKey,
    now: std::time::Instant,
) -> LowAdmission {
    match table.get(key) {
        Some(LowSession::Admitted { backend_url, last_seen })
            if now.saturating_duration_since(*last_seen) < LOW_ADMIT_IDLE =>
        {
            LowAdmission::Admitted(backend_url.clone())
        }
        Some(LowSession::Evicted { at })
            if now.saturating_duration_since(*at) < LOW_EVICT_COOLDOWN =>
        {
            LowAdmission::Parked
        }
        _ => LowAdmission::Gate,
    }
}

/// Evict every admitted low session placed on one of `urls`: a normal-or-above
/// request is waiting for those backends. What they are generating now
/// finishes; nothing more of theirs is dispatched until the gate readmits
/// them. Returns how many were evicted.
fn evict_low_sessions(state: &AppState, urls: &[&str]) -> usize {
    let now = std::time::Instant::now();
    let mut evicted = 0;
    for v in state.low_sessions.lock_or_recover().values_mut() {
        if let LowSession::Admitted { backend_url, .. } = v
            && urls.contains(&backend_url.as_str())
        {
            *v = LowSession::Evicted { at: now };
            evicted += 1;
        }
    }
    evicted
}

/// Forget gate state nobody can act on any more: idle admissions, evictions
/// past their cooldown, sessions that stopped waiting.
fn prune_low_sessions(state: &AppState) {
    let now = std::time::Instant::now();
    state.low_sessions.lock_or_recover().retain(|_, v| match v {
        LowSession::Admitted { last_seen, .. } => {
            now.saturating_duration_since(*last_seen) < LOW_ADMIT_IDLE
        }
        LowSession::Evicted { at } => now.saturating_duration_since(*at) < LOW_EVICT_COOLDOWN,
        LowSession::Waiting { since } => now.saturating_duration_since(*since) < LOW_AGING,
    });
}

/// True when the tenant's next task runs at `low` and has not aged into a
/// normal turn yet (see [`LOW_AGING`]).
fn front_is_low(
    user: &str,
    queues: &HashMap<String, VecDeque<Task>>,
    now: std::time::Instant,
) -> bool {
    next_task(queues.get(user)).is_some_and(|t| effective_priority(t, now) <= Priority::Low)
}

/// Split the not-yet-placed tenants of the fair rotation into the fair tier and
/// the `low` tier: a tenant sits in the low tier while its next task is
/// effectively `low`, and is dispatched only after every fair-tier candidate
/// had (and lost) its turn this round — free capacity it soaks up, never a
/// normal task's turn. Input order stands within each tier, so the caller's
/// load-sorted fairness carries into both.
fn low_tier_split(
    active_users: &[String],
    queues: &HashMap<String, VecDeque<Task>>,
    placed: &[usize],
    now: std::time::Instant,
) -> (Vec<usize>, Vec<usize>) {
    let pending = (0..active_users.len()).filter(|&i| !placed.contains(&i));
    let (low, fair): (Vec<usize>, Vec<usize>) =
        pending.partition(|&i| front_is_low(&active_users[i], queues, now));
    (fair, low)
}

/// [`next_pos`] as the task itself.
fn next_task(q: Option<&VecDeque<Task>>) -> Option<&Task> {
    q.and_then(|q| next_pos(q).map(|p| &q[p]))
}

/// Forget cache measurements idle for [`CACHE_HISTORY_MAX_AGE`], the idlest past
/// `sticky_max_entries` (the table tracks the same live conversations as the
/// affinity table does), and anything pointing at a removed backend.
fn prune_conv_cache(state: &AppState) {
    let max = state
        .sticky_max_entries
        .load(std::sync::atomic::Ordering::Relaxed) as usize;
    let now = std::time::Instant::now();
    let urls: HashSet<String> = state
        .backends
        .lock_or_recover()
        .iter()
        .map(|b| b.url.clone())
        .collect();
    let mut table = state.conv_cache.lock_or_recover();
    table.retain(|(_, url), c| {
        now.saturating_duration_since(c.at) < CACHE_HISTORY_MAX_AGE && urls.contains(url)
    });
    if table.len() > max {
        let mut idle: Vec<((SessionKey, String), std::time::Instant)> = table
            .iter()
            .map(|(k, c)| (k.clone(), c.at))
            .collect();
        idle.sort_by_key(|(_, at)| *at);
        for (k, _) in idle.into_iter().take(table.len() - max) {
            table.remove(&k);
        }
    }
    drop(table);
    state
        .slot_reserve
        .lock_or_recover()
        // The gap history must outlive a slow tool call (it is what sizes
        // the next hold), so entries live as long as a gap still counts.
        .retain(|_, e| now.saturating_duration_since(e.at) < SLOT_GAP_IGNORE);
}

/// Backends come and go: forget every remembered placement.
pub fn clear_affinity(state: &AppState) {
    state.affinity.lock_or_recover().clear();
}

/// Longest a user with nothing queued and nothing in flight is kept in the
/// per-user bookkeeping.
const USER_RETENTION: std::time::Duration = std::time::Duration::from_secs(3600);

/// Hard ceiling on tracked users; the least recently seen idle ones are
/// dropped beyond it, whatever their retention.
const MAX_TRACKED_USERS: usize = 10_000;

/// How often idle users are pruned.
const USER_PRUNE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

/// Most requests one user may have waiting before further ones are refused.
const MAX_QUEUED_PER_USER: usize = 100;

/// Body limit for `/api/blobs/{digest}`, which carries raw model layers rather
/// than JSON. Every other route uses `settings.max_body_bytes`.
pub const BLOB_BODY_LIMIT: usize = 1024 * 1024 * 1024;

/// How many log events to keep in the ring buffer.
const MAX_LOG_EVENTS: usize = 300;
/// How many of the newest events may keep their (potentially large) content; older ones have it stripped to bound memory.
const MAX_LOG_CONTENT_EVENTS: usize = 100;

impl AppState {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        backends: Vec<(String, Option<String>)>,
        timeout: u64,
        load_keep_alive: i64,
        stuck_timeout_secs: u64,
        max_concurrent_per_backend: u32,
        model_config_path: String,
        model_config: Vec<crate::config::ModelConfig>,
        convlog: crate::convlog::ConvLogger,
        log_content_limit: usize,
        max_queued_bytes: u64,
    ) -> Self {
        let (blocked_ips, blocked_users) = Self::load_blocked_items();
        // Which declared `models:` entries belong to which backend, resolved
        // once here with the same selector the loader uses. The names are not
        // put into `available_models` here: `apply_probe` stays the single
        // admission rule (see `BackendStatus::declared_models`), and the health
        // loop's first round runs immediately at startup.
        let urls: Vec<String> = backends.iter().map(|(u, _)| u.clone()).collect();
        let declared = crate::control::declared_models_for(&urls, &model_config);
        let backends = backends
            .into_iter()
            .enumerate()
            .map(|(i, (url, token))| {
                BackendStatus::new(url, token, declared.get(i).cloned().unwrap_or_default())
            })
            .collect();

        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(timeout))
            .build()
            .unwrap();

        Self {
            queues: Mutex::new(HashMap::new()),
            listing_cache: Mutex::new(HashMap::new()),
            processing_counts: Mutex::new(HashMap::new()),
            processed_counts: Mutex::new(HashMap::new()),
            dropped_counts: Mutex::new(HashMap::new()),
            user_ips: Mutex::new(HashMap::new()),
            blocked_ips: Mutex::new(blocked_ips),
            blocked_users: Mutex::new(blocked_users),
            fair_share: Mutex::new(HashMap::new()),
            affinity: Mutex::new(HashMap::new()),
            conv_cache: Mutex::new(HashMap::new()),
            slot_reserve: Mutex::new(HashMap::new()),
            low_sessions: Mutex::new(HashMap::new()),
            backend_load: Mutex::new(HashMap::new()),
            sticky_mode: std::sync::atomic::AtomicU8::new(
                crate::config::StickyMode::default() as u8,
            ),
            sticky_ttl: std::sync::atomic::AtomicU64::new(1800),
            sticky_lag: std::sync::atomic::AtomicU64::new(0),
            sticky_max_entries: std::sync::atomic::AtomicU64::new(10_000),
            tenant_priority: std::sync::atomic::AtomicU8::new(
                crate::config::TenantPriority::Global as u8,
            ),
            session_pins: Mutex::new(HashMap::new()),
            notify: Notify::new(),
            backend_freed: Notify::new(),
            backends: Mutex::new(backends),
            last_backend_idx: std::sync::atomic::AtomicUsize::new(0),
            timeout: std::sync::atomic::AtomicU64::new(timeout),
            stuck_timeout_secs: std::sync::atomic::AtomicU64::new(stuck_timeout_secs),
            client,
            control_ops: Mutex::new(HashMap::new()),
            control_history: Mutex::new(VecDeque::new()),
            load_keep_alive: std::sync::atomic::AtomicI64::new(load_keep_alive),
            max_concurrent_per_backend: std::sync::atomic::AtomicU32::new(max_concurrent_per_backend),
            detect_slots: std::sync::atomic::AtomicBool::new(true),
            model_aliases: Mutex::new(HashMap::new()),
            fallback_model: Mutex::new(None),
            ip_identity: std::sync::atomic::AtomicBool::new(true),
            model_limits: Mutex::new(build_model_limits(&model_config)),
            model_config: Mutex::new(model_config),
            model_config_path,
            logs: Mutex::new(VecDeque::new()),
            convlog,
            log_content_limit: std::sync::atomic::AtomicUsize::new(log_content_limit),
            max_queued_bytes: std::sync::atomic::AtomicU64::new(max_queued_bytes),
            allow_all_routes: std::sync::atomic::AtomicBool::new(false),
            metrics_token: Mutex::new(None),
            config: Mutex::new(crate::settings::Layers::default()),
            audit: crate::audit::Audit::new(),
            review: crate::review::Review::new(),
            scheduler: Arc::new(crate::scheduler::registry::SchedulerRegistry::new()),
            queued_bytes: std::sync::atomic::AtomicU64::new(0),
            tenants: Mutex::new(crate::tenants::TenantStore::in_memory()),
            model_policy: Mutex::new(crate::model_policy::ModelPolicyStore::in_memory()),
            metrics: crate::metrics::Metrics::new(),
            runs: crate::metrics::Runs::default(),
            stats: crate::stats::Stats::default(),
            usage: crate::usage::UsageLedger::default(),
            logs_evicted: std::sync::atomic::AtomicU64::new(0),
            rid_seq: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// Next per-request log correlation id. Starts at 1 so 0 never appears.
    pub fn next_rid(&self) -> u64 {
        self.rid_seq.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1
    }

    /// Raise the rid counter to at least `floor` before serving. Ids restart
    /// at 1 every boot while the retained journal and conversation log still
    /// carry ids from earlier boots; without this, a click on restored
    /// history would open whatever new request borrowed the id. Call once at
    /// startup with [`crate::stats::Stats::replayed_rid_floor`] and the
    /// conversation log's max — never later, live ids are already out.
    pub fn seed_rid_floor(&self, floor: u64) {
        self.rid_seq.fetch_max(floor, std::sync::atomic::Ordering::Relaxed);
    }

    /// Pin the API family of backends whose `appconf.yaml` entry carried a
    /// `kind:` (`[(url, token)]` order is the config order — the caller passes
    /// one entry per backend, in the same order, empty when the backends came
    /// from `--backend-urls`). An empty/unknown `kind:` leaves that backend to
    /// probe classification.
    ///
    /// Must run BEFORE the health loop starts: the pin is what makes an
    /// undetectable backend routable from the first probe round, and applying it
    /// later would let a round classify it as `???` in between.
    pub fn apply_backend_kinds(&self, kinds: &[Option<String>]) {
        let mut backends = self.backends.lock_or_recover();
        for (b, kind) in backends.iter_mut().zip(kinds) {
            let Some(pinned) = ApiSet::from_kind(kind.as_deref()) else {
                if let Some(k) = kind.as_deref().filter(|k| !k.trim().is_empty()) {
                    warn!(
                        "Backend {} has unknown kind '{}' — classifying it from probes instead",
                        b.url, k
                    );
                }
                continue;
            };
            b.forced_api = pinned;
            b.api_type = pinned;
            info!(
                "Backend {} kind pinned to {} (probes will not override it)",
                b.url,
                pinned.display()
            );
        }
    }

    fn load_blocked_items() -> (HashSet<IpAddr>, HashSet<String>) {
        if let Ok(content) = fs::read_to_string(BLOCKED_FILE)
            && let Ok(config) = serde_json::from_str::<BlockedConfig>(&content)
        {
            return (config.ips, config.users);
        }
        (HashSet::new(), HashSet::new())
    }

    fn save_blocked_items(&self) {
        // The file lives in the working directory: tests must not write it
        // into the source tree.
        if cfg!(test) {
            return;
        }
        let config = BlockedConfig {
            ips: self.blocked_ips.lock_or_recover().clone(),
            users: self.blocked_users.lock_or_recover().clone(),
        };
        if let Ok(content) = serde_json::to_string_pretty(&config) {
            let _ = fs::write(BLOCKED_FILE, content);
        }
    }

    pub fn block_ip(&self, ip: IpAddr) {
        {
            let mut ips = self.blocked_ips.lock_or_recover();
            ips.insert(ip);
        }
        self.save_blocked_items();
        warn!("IP blocked: {}", ip);
    }

    /// Block a queue identity. A registered tenant is blocked by disabling
    /// it (saved with the tenant), so there is one switch per tenant rather
    /// than a user block and a tenant flag that can disagree.
    pub fn block_user(&self, user_id: String) {
        {
            let mut tenants = self.tenants.lock_or_recover();
            if tenants.is_registered(&user_id) {
                match tenants.set_disabled(&user_id, true) {
                    Ok(()) => warn!("Tenant disabled: {}", user_id),
                    Err(e) => warn!("Cannot disable tenant {}: {}", user_id, e),
                }
                return;
            }
        }
        {
            let mut users = self.blocked_users.lock_or_recover();
            users.insert(user_id.clone());
        }
        self.save_blocked_items();
        warn!("User blocked: {}", user_id);
    }

    #[allow(dead_code)]
    pub fn unblock_ip(&self, ip: IpAddr) {
        {
            let mut ips = self.blocked_ips.lock_or_recover();
            ips.remove(&ip);
        }
        self.save_blocked_items();
        info!("IP unblocked: {}", ip);
    }

    /// Lift a block; for a registered tenant this enables it again.
    pub fn unblock_user(&self, user_id: &str) {
        {
            let mut tenants = self.tenants.lock_or_recover();
            if tenants.is_disabled(user_id) {
                match tenants.set_disabled(user_id, false) {
                    Ok(()) => info!("Tenant enabled: {}", user_id),
                    Err(e) => warn!("Cannot enable tenant {}: {}", user_id, e),
                }
            }
        }
        let removed = self.blocked_users.lock_or_recover().remove(user_id);
        if removed {
            self.save_blocked_items();
            info!("User unblocked: {}", user_id);
        }
    }

    /// Pin the level of the conversation carrying the UI tag `tag` (six hex
    /// digits). Returns how many pins are live afterwards, which is what the
    /// caller can actually compare against: pinning always succeeds, because
    /// the key is the tag itself and not something that has to be looked up.
    pub fn pin_session(&self, tag: &str, level: Priority) -> usize {
        let want = tag.trim().to_ascii_lowercase();
        let mut pins = self.session_pins.lock_or_recover();
        pins.insert(want, SessionPin { level, since: std::time::Instant::now() });
        pins.len()
    }

    /// Live pins as `(tag, level)` — what the Overview shows, so the icon beside
    /// a session can read as the pin the operator set rather than the level the
    /// request in that row happened to run at.
    pub fn session_pins(&self) -> Vec<(String, &'static str)> {
        self.session_pins
            .lock_or_recover()
            .iter()
            .map(|(tag, p)| (tag.clone(), p.level.as_str()))
            .collect()
    }

    pub fn is_ip_blocked(&self, ip: &IpAddr) -> bool {
        self.blocked_ips.lock_or_recover().contains(ip)
    }

    /// How many requests this backend may run at once, and whether that came
    /// from the backend itself: the slots it reports (llama.cpp, halogen)
    /// when detection is on, else `settings.max_concurrent_per_backend`.
    pub fn backend_capacity(&self, b: &BackendStatus) -> (u32, bool) {
        match b.detected_slots {
            Some(n) if self.detect_slots.load(std::sync::atomic::Ordering::Relaxed) => (n, true),
            _ => (self.max_concurrent_per_backend.load(std::sync::atomic::Ordering::Relaxed), false),
        }
    }

    /// How long a request may wait when no backend can ever serve it.
    pub fn stuck_timeout(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.stuck_timeout_secs.load(std::sync::atomic::Ordering::Relaxed))
    }

    /// Requests a backend could start now: capacity minus in-flight, none
    /// while offline or while a model load/unload runs on it (the scheduler
    /// treats that backend as busy).
    pub fn free_slots(&self, b: &BackendStatus, control_busy: bool) -> usize {
        if !b.is_online || control_busy {
            return 0;
        }
        (self.backend_capacity(b).0 as usize).saturating_sub(b.active_requests)
    }

    /// Replace the model aliases (keys matched case-insensitively). A value is
    /// stored as its targets ordered by tier: a flat alias is one tier-1 target.
    pub fn set_model_aliases(
        &self,
        aliases: Option<&std::collections::BTreeMap<String, crate::config::AliasTargets>>,
    ) {
        *self.model_aliases.lock_or_recover() = aliases
            .map(|a| {
                a.iter()
                    .map(|(k, v)| (k.trim().to_lowercase(), v.targets()))
                    .filter(|(k, v)| !k.is_empty() && !v.is_empty())
                    .collect()
            })
            .unwrap_or_default();
    }

    /// The alias resolution for one requested name (`None` when it names no
    /// alias). A single target answers directly. Ranked targets are filtered to
    /// those that can serve now — an enabled online backend lists the name, no
    /// hide rule blocks it everywhere, and a slot is free — and the lowest tier
    /// among them wins, ties going to the target whose serving backends are
    /// emptiest. A hidden target cannot serve now and drops like a full one;
    /// when none can serve now, the first-ranked target answers and the request
    /// queues (or is refused) as usual.
    pub fn alias_target(&self, requested: &str) -> Option<String> {
        let targets = {
            let aliases = self.model_aliases.lock_or_recover();
            aliases.get(&requested.trim().to_lowercase()).cloned()
        }?;
        if targets.len() == 1 {
            return Some(targets[0].0.clone());
        }
        let backends = self.backends.lock_or_recover();
        let policy = self.model_policy();
        // The most free slots any enabled online backend has for this model;
        // `None` when nothing lists it — the normal path owns that case.
        let idle = |model: &str| -> Option<usize> {
            backends
                .iter()
                .filter(|b| {
                    b.is_online
                        && !b.disabled
                        && b.available_models
                            .iter()
                            .any(|m| name_matches_listed(model, m))
                        && policy_allows(&policy, model, &b.url, &b.available_models)
                })
                .map(|b| self.free_slots(b, false))
                .max()
        };
        let mut best: Option<(u8, usize, &str)> = None;
        for (model, tier) in &targets {
            if let Some(slots) = idle(model)
                && slots > 0
                && best.is_none_or(|(t, i, _)| *tier < t || (*tier == t && slots > i))
            {
                best = Some((*tier, slots, model));
            }
        }
        Some(best.map_or_else(|| targets[0].0.clone(), |(_, _, m)| m.to_string()))
    }

    /// The body with its `model` resolved through the aliases, when the request
    /// names an alias; otherwise the body untouched (no re-encoding).
    pub fn apply_model_alias(&self, body: Bytes) -> Bytes {
        let target = match extract_requested_model(&body).and_then(|m| self.alias_target(&m)) {
            Some(t) => t,
            None => return body,
        };
        // A flat alias whose target already matches the request needs no swap.
        if extract_requested_model(&body).is_some_and(|m| m == target) {
            return body;
        }
        debug!("model alias: {:?} -> {}", extract_requested_model(&body), target);
        body_with_model(body, &target)
    }

    /// The `model` metric label for a request (see [`model_label_in`]).
    pub fn model_label(&self, requested: Option<&str>) -> String {
        model_label_in(&self.backends.lock_or_recover(), requested)
    }

    /// Replace the fallback model (`settings.fallback_model`); blank reads as
    /// off (`None`).
    pub fn set_fallback_model(&self, fb: Option<&str>) {
        *self.fallback_model.lock_or_recover() =
            fb.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    }

    /// True when at least one enabled backend is online and none of the online
    /// enabled backends lists `requested` — the case the fallback exists for.
    /// Zero online backends is *not* unserved: then the proxy itself is down
    /// and the queue still waits out `stuck_timeout` for it.
    pub fn model_unserved(&self, requested: &str) -> bool {
        let backends = self.backends.lock_or_recover();
        let able = |b: &BackendStatus| b.is_online && !b.disabled;
        backends.iter().any(able)
            && !backends.iter().any(|b| {
                able(b)
                    && b.available_models
                        .iter()
                        .any(|m| name_matches_listed(requested, m))
            })
    }

    /// The fallback answer for a request that names `requested`: the configured
    /// fallback when one is set and nothing online serves the request. A
    /// fallback that names an alias resolves once through the alias table; a
    /// fallback the policy hides everywhere is refused — a hide rule is an
    /// explicit "no", a fallback is not. `None` when off, when the request is
    /// served, when the proxy has nothing online at all, or when the answer
    /// would equal the ask (the no-loop rule: a fallback is applied once,
    /// never twice).
    pub fn fallback_target(&self, requested: &str) -> Option<String> {
        let fb = self.fallback_model.lock_or_recover().clone()?;
        let asked = requested.trim();
        if fb.eq_ignore_ascii_case(asked) || !self.model_unserved(asked) {
            return None;
        }
        let target = self.alias_target(&fb).unwrap_or(fb);
        let target = target.trim().to_string();
        if self.model_blocked(&target) {
            return None;
        }
        (!target.eq_ignore_ascii_case(asked)).then_some(target)
    }

    /// The current model policy, without holding its lock afterwards.
    pub fn model_policy(&self) -> Arc<crate::model_policy::Policy> {
        self.model_policy.lock_or_recover().snapshot()
    }

    /// True when the policy keeps every backend from serving `requested`, so
    /// the request can be answered `404` before it is queued. A model no
    /// backend lists at all is left to the normal path unless a rule names
    /// it directly.
    pub fn model_blocked(&self, requested: &str) -> bool {
        let policy = self.model_policy();
        if policy.is_open() {
            return false;
        }
        let backends: Vec<(String, Arc<HashSet<String>>)> = self
            .backends
            .lock_or_recover()
            .iter()
            .map(|b| (b.url.clone(), b.available_models.clone()))
            .collect();
        let mut listed = false;
        for (url, available) in &backends {
            if available.iter().any(|m| name_matches_listed(requested, m)) {
                listed = true;
                if policy_allows(&policy, requested, url, available) {
                    return false;
                }
            }
        }
        if listed {
            return true;
        }
        !backends.is_empty() && !backends.iter().any(|(url, _)| policy.served(requested, url))
    }

    /// Blocked user id, or disabled registered tenant.
    pub fn is_user_blocked(&self, user_id: &str) -> bool {
        // Separate statements: the two locks are never held together.
        let blocked = self.blocked_users.lock_or_recover().contains(user_id);
        blocked || self.tenants.lock_or_recover().is_disabled(user_id)
    }

    /// The queue identity for a request without a tenant key, from its
    /// `X-User-ID`. Registered tenant names are reserved for requests that
    /// present that tenant's key: a keyless claim of one is queued apart, as
    /// `unverified:<name>`, so it gets none of the tenant's queue position,
    /// priority or stats (tenant names cannot contain ':', so this never
    /// collides with a real tenant).
    pub fn unkeyed_identity(&self, claimed: &str) -> String {
        let claimed = sanitize_identity(claimed);
        if self.tenants.lock_or_recover().is_registered(&claimed) {
            format!("unverified:{claimed}")
        } else {
            claimed
        }
    }

    /// Startup: turn user blocks on registered names (from before blocking a
    /// tenant meant disabling it) into disabled tenants.
    pub fn apply_tenant_store(&self) {
        let names = self.tenants.lock_or_recover().names();
        let migrate: Vec<String> = {
            let blocked = self.blocked_users.lock_or_recover();
            names.into_iter().filter(|n| blocked.contains(n)).collect()
        };
        if migrate.is_empty() {
            return;
        }
        for name in &migrate {
            if let Err(e) = self.tenants.lock_or_recover().set_disabled(name, true) {
                warn!("Cannot disable tenant {}: {}", name, e);
                continue;
            }
            self.blocked_users.lock_or_recover().remove(name);
            info!("User block on tenant {} converted to disabled tenant", name);
        }
        self.save_blocked_items();
    }

    /// Move a renamed tenant's live state to its new name: queued requests,
    /// counters, last IP, fair-share score. Requests already in
    /// flight finish under the old name (their accounting holds that key).
    pub fn rename_identity(&self, old: &str, new: &str) {
        fn move_key<V>(map: &mut HashMap<String, V>, old: &str, new: &str) {
            if let Some(v) = map.remove(old) {
                map.insert(new.to_string(), v);
            }
        }
        {
            let mut queues = self.queues.lock_or_recover();
            if let Some(mut q) = queues.remove(old) {
                // Keep anything that raced in under the new name behind it.
                if let Some(newer) = queues.remove(new) {
                    q.extend(newer);
                }
                queues.insert(new.to_string(), q);
            }
        }
        move_key(&mut self.processed_counts.lock_or_recover(), old, new);
        move_key(&mut self.dropped_counts.lock_or_recover(), old, new);
        move_key(&mut self.user_ips.lock_or_recover(), old, new);
        move_key(&mut self.fair_share.lock_or_recover(), old, new);
        self.notify.notify_one();
    }

    /// A tenant was just created. If its name was already in use as a plain
    /// id, carry that id's settings over: a user block becomes "disabled".
    pub fn tenant_registered(&self, name: &str) {
        let was_blocked = self.blocked_users.lock_or_recover().remove(name);
        if was_blocked {
            self.save_blocked_items();
            if let Err(e) = self.tenants.lock_or_recover().set_disabled(name, true) {
                warn!("Cannot disable tenant {}: {}", name, e);
            }
        }
    }

    /// Append an event to the logs ring buffer (bounded).
    pub fn log_event(&self, ev: LogEvent) {
        let mut logs = self.logs.lock_or_recover();
        logs.push_back(ev);
        while logs.len() > MAX_LOG_EVENTS {
            logs.pop_front();
            // Only ever changed under the `logs` lock, so it is consistent
            // with the ring whenever the ring is read.
            self.logs_evicted
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        // Bound memory: only the newest MAX_LOG_CONTENT_EVENTS may keep
        // their (potentially large) content — strip it from older events,
        // walking the ring from the front (oldest first).
        let mut content_events = logs.iter().filter(|e| e.content.is_some()).count();
        let mut i = 0;
        while content_events > MAX_LOG_CONTENT_EVENTS {
            if let Some(e) = logs.get_mut(i).filter(|e| e.content.is_some()) {
                e.content = None;
                content_events -= 1;
            }
            i += 1;
        }
    }
}

/// Per-pair normalization used by both the set-level matcher and model-name
/// resolution in `control.rs`: compares names ignoring the `:tag` suffix and
/// case (so `llama3` matches `llama3:latest`).
pub fn smart_model_match_one(requested: &str, model: &str) -> bool {
    let requested_low = requested.to_lowercase();
    let requested_no_tag = requested_low.split(':').next().unwrap_or(&requested_low);
    let model_low = model.to_lowercase();
    let model_no_tag = model_low.split(':').next().unwrap_or(&model_low);
    requested_no_tag == model_no_tag
}

/// Bounded normalization for model-name comparison: lowercase, drop the
/// `:tag` suffix and any LM Studio-style `@quant` suffix.
fn normalize_model_id(id: &str) -> String {
    let low = id.to_lowercase();
    let no_tag = low.split(':').next().unwrap_or(&low);
    no_tag.split('@').next().unwrap_or(no_tag).to_string()
}

/// If a model config entry pins `requested` (by normalized name or identifier)
/// to a non-empty backend list, return that list. First matching entry wins
/// (config file order). Returns None when the model is not pinned.
fn model_pin_for(requested: &str, configs: &[crate::config::ModelConfig]) -> Option<Vec<String>> {
    let requested_norm = normalize_model_id(requested);
    configs
        .iter()
        .find(|c| {
            !c.backends.is_empty()
                && (requested_norm == normalize_model_id(&c.name)
                    || c.identifier
                        .as_deref()
                        .map(|id| !id.is_empty() && requested_norm == normalize_model_id(id))
                        .unwrap_or(false))
        })
        .map(|c| c.backends.clone())
}

/// Case-insensitive substring backend URL match for pin routing: the pin
/// URL is normalized with `trim_end_matches('/')` + `to_lowercase()`, and a
/// backend matches when its (lowercased) URL contains it — consistent with
/// `control::config_targets` load targeting, so the same `backends:` entry
/// that loads a model also routes requests for it.
fn pin_url_matches(pin_url: &str, backend_url: &str) -> bool {
    let pin_low = pin_url.trim_end_matches('/').to_lowercase();
    backend_url.to_lowercase().contains(&pin_low)
}

/// Publisher-agnostic part of a normalized id (`owner/model` -> `model`).
fn model_base(id: &str) -> String {
    let n = normalize_model_id(id);
    match n.rsplit_once('/') {
        Some((_, m)) => m.to_string(),
        None => n,
    }
}

/// Key under which per-model concurrency is both limited and counted.
///
/// Every site that reads `models[].max_concurrent_requests` or touches
/// `active_by_model` MUST use this one function. Keying the limits by one
/// normalization and the in-flight counters by another meant a config entry
/// `qwen/qwen3.8-27b` never matched a tenant asking for `qwen3.8-27b`: the
/// limit silently fell back to 1, and the two spellings accumulated in
/// separate counters, so the cap could be exceeded on a single backend.
///
/// It is the publisher-stripped base name — the same normalization the routing
/// rules apply to bare requests — so two publishers' builds of one model share
/// a budget. That errs toward protecting the backend.
fn model_concurrency_key(id: &str) -> String {
    model_base(id)
}

/// True when `requested` matches `listed` under the bounded rules shared by
/// `model_routable`: tag/case-insensitive equality (`smart_model_match_one`),
/// or equality after full normalization (lowercase, strip `:tag` and `@quant`),
/// or — for bare requested names only — publisher-stripped base equality.
fn name_matches_listed(requested: &str, listed: &str) -> bool {
    if smart_model_match_one(requested, listed)
        || normalize_model_id(listed) == normalize_model_id(requested)
    {
        return true;
    }
    if !requested.contains('/') {
        return model_base(requested) == model_base(listed);
    }
    false
}

/// Scheduler-side routability check. Deterministic and bounded — no arbitrary
/// substring matching (which could route `qwen3.8-27b` to an unrelated
/// `huihui-qwen3.8-27b-abliterated`). A backend is eligible when any listed id
/// matches via `name_matches_listed`:
/// - equals the request after tag/case normalization (`smart_model_match_one`), or
/// - equals it after full normalization (handles `@quant` suffixes on either side), or,
/// - for bare requested names only — equals its publisher-stripped base, so a
///   tenant asking `llama3` can reach `meta-llama/llama3:latest`.
///
/// Owner-prefixed requests are strict: the backend must list that exact id up to
/// tag/quant normalization.
pub(crate) fn model_routable(requested: &str, available: &HashSet<String>) -> bool {
    available.iter().any(|m| name_matches_listed(requested, m))
}

/// The route behind an Olla-style path: `/olla/openai/...` and
/// `/olla/proxy/...` map to `/...`; anything else is unchanged.
pub fn strip_olla_prefix(path: &str) -> &str {
    for prefix in ["/olla/openai", "/olla/proxy"] {
        if let Some(rest) = path.strip_prefix(prefix)
            && rest.starts_with('/')
        {
            return rest;
        }
    }
    path
}

/// TTFT for non-streamed responses, and generation / prefill speed, once a
/// response has finished; also noted in `timing` for the Overview. Backend timings win; for streams without them,
/// generation time is measured from the first token to the end.
fn record_speed(
    metrics: &crate::metrics::Metrics,
    [tenant, model, backend]: [&str; 3],
    usage: Option<crate::metrics::Usage>,
    first_token: Option<std::time::Instant>,
    live_tokens: u64,
    timing: &mut crate::stats::Timing,
) {
    use crate::metrics::{GEN_SECONDS, GEN_SPEED, GEN_TOKENS, PROMPT_EVAL_TOKENS, PROMPT_SECONDS, TTFT};
    let labels = [tenant, model, backend];
    let u = usage.unwrap_or_default();
    if first_token.is_none()
        && let Some(p) = u.prompt_secs
    {
        metrics.observe(&TTFT, &labels, p);
        timing.ttft = Some(p);
    }
    if let (Some(secs), Some(n)) = (u.prompt_secs, u.prompt_eval)
        && n > 0
    {
        metrics.inc(&PROMPT_SECONDS, &labels, secs);
        metrics.inc(&PROMPT_EVAL_TOKENS, &labels, n as f64);
        timing.prefill = Some((secs, n));
    }
    let tokens = if usage.is_some() { u.completion } else { live_tokens };
    let secs = u
        .gen_secs
        .or_else(|| first_token.map(|t| t.elapsed().as_secs_f64()));
    // One token has no measurable rate.
    if let Some(secs) = secs.filter(|s| *s > 0.0)
        && tokens >= 2
    {
        metrics.inc(&GEN_SECONDS, &labels, secs);
        metrics.inc(&GEN_TOKENS, &labels, tokens as f64);
        metrics.observe(&GEN_SPEED, &[model, backend], tokens as f64 / secs);
        timing.decode = Some((secs, tokens));
    }
}

/// The `endpoint` metric label: the route template `path` belongs to, so
/// path parameters (blob digests, model ids) never become label values.
pub fn route_template(path: &str) -> &'static str {
    const ROUTES: &[&str] = &[
        "/",
        "/api/generate",
        "/api/chat",
        "/api/embed",
        "/api/embeddings",
        "/api/tags",
        "/api/show",
        "/api/create",
        "/api/copy",
        "/api/delete",
        "/api/pull",
        "/api/push",
        "/api/ps",
        "/api/version",
        "/v1/chat/completions",
        "/v1/completions",
        "/v1/embeddings",
        "/v1/models",
        "/v1/systemone",
    ];
    if let Some(r) = ROUTES.iter().find(|r| **r == path) {
        return r;
    }
    if path.starts_with("/api/blobs/") {
        return "/api/blobs/{digest}";
    }
    if path.starts_with("/v1/models/") {
        return "/v1/models/{model}";
    }
    "other"
}

/// The `model` metric label: the requested name when some backend lists it,
/// `unknown` for names none does (typos, probes — clients choose these, so
/// they must not become label values), `none` for model-less requests.
/// Takes the backend list so callers already holding its lock can use it.
pub fn model_label_in(backends: &[BackendStatus], requested: Option<&str>) -> String {
    match requested {
        None => "none".to_string(),
        Some(m) if backends.iter().any(|b| model_routable(m, &b.available_models)) => m.to_string(),
        Some(_) => "unknown".to_string(),
    }
}

/// `404` for a hidden model, in the error shape of the API family the path
/// belongs to, so clients treat it like any model the server does not have.
fn model_not_found(path: &str, model: &str) -> axum::response::Response {
    let message = format!("model '{model}' not found");
    let body = if path.starts_with("/v1/") {
        serde_json::json!({ "error": {
            "message": message,
            "type": "invalid_request_error",
            "param": "model",
            "code": "model_not_found",
        }})
    } else {
        serde_json::json!({ "error": message })
    };
    (StatusCode::NOT_FOUND, axum::Json(body)).into_response()
}

/// Whether the model policy lets the backend at `url` serve `requested`.
///
/// Rules are written against the names backends list, so the check runs on
/// the listed names the request resolves to (with the same matching as
/// routing): a request for `llama3` is refused when the listed
/// `llama3:latest` is hidden. A hide rule naming the requested spelling
/// itself also refuses it. A backend that lists nothing matching is judged
/// on the requested name.
fn policy_allows(
    policy: &crate::model_policy::Policy,
    requested: &str,
    url: &str,
    available: &HashSet<String>,
) -> bool {
    if policy.is_open() {
        return true;
    }
    if policy.hidden(requested, url) {
        return false;
    }
    let mut matched = false;
    for m in available.iter().filter(|m| name_matches_listed(requested, m)) {
        matched = true;
        if policy.served(m, url) {
            return true;
        }
    }
    !matched && policy.served(requested, url)
}

/// The operator's preference tier for serving `requested` on this backend:
/// the stored value under any listed name the request matches (missing = 1,
/// so an unranked model is served as before). See `ModelPolicyStore::set_priority`.
fn priority_tier(policy: &crate::model_policy::Policy, requested: &str, b: &BackendStatus) -> u8 {
    if policy.priorities.is_empty() {
        return 1;
    }
    b.available_models
        .iter()
        .filter(|m| name_matches_listed(requested, m))
        .filter_map(|m| policy.priorities.get(m).and_then(|p| p.get(&b.url)))
        .min()
        .copied()
        .unwrap_or(1)
}

/// True when the requested model is resident on this backend per its latest
/// probe: either in `loaded_models` (Ollama `/api/ps`, LM Studio loaded
/// instance keys/ids) or — for LM Studio — a native-list entry with loaded
/// instances whose key or display name matches the request.
pub fn model_loaded_on(b: &BackendStatus, requested: &str) -> bool {
    if model_routable(requested, &b.loaded_models) {
        return true;
    }
    if b.lmstudio {
        return b.native_models.iter().any(|m| {
            !m.loaded_instance_ids.is_empty()
                && (name_matches_listed(requested, &m.key)
                    || m.display_name
                        .as_deref()
                        .map(|d| name_matches_listed(requested, d))
                        .unwrap_or(false))
        });
    }
    false
}

/// Per-model concurrency limits keyed by `model_concurrency_key`, from the
/// `models:` section of appconf.yaml. Unlisted models default to 1 at lookup.
pub fn build_model_limits(configs: &[crate::config::ModelConfig]) -> HashMap<String, u32> {
    configs
        .iter()
        .map(|c| (model_concurrency_key(&c.name), c.max_concurrent_requests))
        .collect()
}

/// True when the backend has room for one more in-flight request: under the
/// global per-backend cap, and — for model requests — under that model's limit.
#[cfg(test)]
fn backend_has_capacity(
    b: &BackendStatus,
    model_key: Option<&str>,
    model_limit: u32,
    cap: u32,
) -> bool {
    backend_has_capacity_held(b, model_key, model_limit, cap, 0, 0)
}

/// [`backend_has_capacity`] with `held` slots of the backend — `held_model`
/// of them for this model — kept free for other sessions' follow-ups (see
/// [`SlotHold`]): to this request they are as taken as running ones.
fn backend_has_capacity_held(
    b: &BackendStatus,
    model_key: Option<&str>,
    model_limit: u32,
    cap: u32,
    held: usize,
    held_model: usize,
) -> bool {
    if b.active_requests + held >= cap as usize {
        return false;
    }
    match model_key {
        Some(k) => *b.active_by_model.get(k).unwrap_or(&0) as usize + held_model < model_limit as usize,
        None => true,
    }
}

/// Which families this backend could serve `route` with: what it speaks ∩ what
/// the route accepts. A backend that has not been classified yet (`api_type`
/// empty) is a candidate for every family the route accepts, exactly as the old
/// `Unknown` variant was.
fn route_candidates(b: &BackendStatus, route: ApiSet) -> ApiSet {
    if b.api_type.is_empty() {
        route
    } else {
        b.api_type.intersection(route)
    }
}

/// True when the backend can speak the request's API dialect. Unknown-type
/// backends are allowed until the health check classifies them; families this
/// backend has been observed rejecting in real traffic (see
/// `apply_family_learning`) are excluded until a request of that family
/// succeeds or the backend restarts.
fn family_compatible(b: &BackendStatus, route: ApiSet) -> bool {
    let candidates = route_candidates(b, route);
    if candidates.is_empty() {
        return false;
    }
    // Excluded only when the backend has been seen rejecting *every* family
    // this route could be served by — a `/v1/models` request is answered by
    // OpenAI and System One backends alike, so one rejecting family must not
    // disqualify a backend that still serves the other.
    !candidates
        .members()
        .all(|family| b.rejected_families.contains(&family))
}

/// Which single family a response on `route` teaches something about, if any.
///
/// For every route that existed before the System One family this is exactly
/// the family the old prefix rule named, so learning behaviour is unchanged.
/// A multi-family route (`GET /v1/models`) is only attributable when the
/// backend's own detected type pins it to one of the two, and a catch-all route
/// (`/`) or an unclassified backend teaches nothing — a wrong strike removes a
/// healthy backend from rotation for that family.
fn learnable_family(b: &BackendStatus, route: ApiSet) -> Option<ApiFamily> {
    if let Some(family) = route.single() {
        return Some(family);
    }
    if route == ApiSet::ALL || b.api_type.is_empty() {
        return None;
    }
    b.api_type.intersection(route).single()
}

/// Heuristic: did this response reject the request's API *dialect* (as opposed
/// to a normal application error like model-not-found)? Conservative on purpose
/// — only structural endpoint/method rejections count, so ordinary errors never
/// poison the scheduler.
fn is_endpoint_rejection(status: StatusCode, body_prefix: &str) -> bool {
    // 405 Method Not Allowed is always structural.
    if status.as_u16() == 405 {
        return true;
    }
    let text = body_prefix.trim();
    if !text.starts_with('{') {
        return false;
    }
    // The body must parse as JSON *in this prefix*. A dialect rejection is a
    // short error object, so it always fits; a prefix that is truncated
    // mid-JSON therefore belongs to some long body — a streaming completion,
    // say — and must not be scanned for "endpoint"/"method" as raw text. Doing
    // so let an assistant reply that happened to be cut mid-sentence while
    // discussing HTTP methods count as a strike against the backend, and two
    // strikes drop it from rotation for that API family.
    let Some(value) = serde_json::from_str::<serde_json::Value>(text).ok() else {
        return false;
    };
    let Some(error_text) = value.get("error").and_then(|e| e.as_str()) else {
        return false;
    };
    let error_text = error_text.to_lowercase();
    error_text.contains("endpoint") || error_text.contains("method")
}

/// Record a traffic observation for one backend + API family. Two consecutive
/// endpoint rejections mark the family as rejected (the scheduler then excludes
/// this backend for that family); any non-rejection response clears the memory.
fn apply_family_learning(state: &AppState, backend_idx: usize, route: ApiSet, rejected: bool) {
    let mut backends = state.backends.lock_or_recover();
    let Some(b) = backends.get_mut(backend_idx) else {
        return;
    };
    // Nothing to learn from a path no family owns, or one the answer is
    // ambiguous about (see `learnable_family`).
    let Some(family) = learnable_family(b, route) else {
        return;
    };
    if rejected {
        let count = b.family_fail_counts.entry(family).or_insert(0);
        *count += 1;
        if *count >= 2 && !b.rejected_families.contains(&family) {
            b.rejected_families.insert(family);
            info!(
                "Backend {} learned: rejecting {}-family requests ({} consecutive endpoint errors)",
                b.url,
                family.display(),
                count
            );
        }
    } else if b.family_fail_counts.remove(&family).is_some()
        || b.rejected_families.remove(&family)
    {
        debug!(
            "Backend {} serves {}-family requests again; cleared rejection memory",
            b.url,
            family.display()
        );
    }
}

/// Give back the queue-memory budget held by a task that has left a queue.
/// Saturating, so a task queued outside the normal enqueue path can never wrap
/// the counter and lock out every later request.
fn release_queued_bytes(state: &AppState, bytes: u64) {
    let _ = state.queued_bytes.try_update(
        std::sync::atomic::Ordering::Relaxed,
        std::sync::atomic::Ordering::Relaxed,
        |held| Some(held.saturating_sub(bytes)),
    );
}

/// Drop per-user bookkeeping for users that are gone.
///
/// Every one of these maps is keyed by the client-supplied `X-User-ID` header
/// and nothing ever removed from them, so a client could grow them without
/// bound just by varying the header. A user is prunable only while nothing of
/// theirs is queued or in flight; beyond that they are kept for
/// [`USER_RETENTION`] so the dashboard still shows recent activity, and the
/// least recently seen are dropped early once more than [`MAX_TRACKED_USERS`]
/// are tracked.
fn prune_idle_users(state: &AppState, retention: std::time::Duration) {
    let now = std::time::Instant::now();

    // Candidates: nothing queued, nothing being served.
    let mut idle: Vec<(String, std::time::Instant)> = {
        let queues = state.queues.lock_or_recover();
        let processing = state.processing_counts.lock_or_recover();
        let scores = state.fair_share.lock_or_recover();
        scores
            .iter()
            .filter(|(u, _)| {
                queues.get(*u).is_none_or(|q| q.is_empty())
                    && processing.get(*u).copied().unwrap_or(0) == 0
            })
            .map(|(u, s)| (u.clone(), s.last_seen()))
            .collect()
    };
    if idle.is_empty() {
        return;
    }

    // Stalest first, so an over-cap trim drops the least recently seen.
    idle.sort_by_key(|(_, seen)| *seen);
    let tracked = state.fair_share.lock_or_recover().len();
    let over_cap = tracked.saturating_sub(MAX_TRACKED_USERS);

    let mut remove: Vec<String> = idle
        .iter()
        .enumerate()
        .filter(|(i, (_, seen))| *i < over_cap || now.saturating_duration_since(*seen) > retention)
        .map(|(_, (user, _))| user.clone())
        .collect();
    if remove.is_empty() {
        return;
    }

    // Re-check emptiness while removing: a request may have arrived since the
    // candidate list was built, and dropping a queue with a task still in it
    // would lose that request.
    {
        let mut queues = state.queues.lock_or_recover();
        remove.retain(|u| queues.get(u).is_none_or(|q| q.is_empty()));
        for u in &remove {
            queues.remove(u);
        }
    }
    for u in &remove {
        state.processing_counts.lock_or_recover().remove(u);
        state.processed_counts.lock_or_recover().remove(u);
        state.dropped_counts.lock_or_recover().remove(u);
        state.user_ips.lock_or_recover().remove(u);
        state.fair_share.lock_or_recover().remove(u);
    }
    debug!("pruned {} idle user(s) from per-user state", remove.len());
}

/// One pass of the background health check: probe every backend and merge the
/// results into `state`.
///
/// Backends are probed CONCURRENTLY. Probing them one after another let a
/// single unresponsive backend hold up everyone else's status for the whole
/// round — combined with the probe timeout (see [`crate::control::PROBE_TIMEOUT`])
/// that could stall the loop for minutes while the scheduler routed on stale
/// online/loaded state.
/// One backend to probe in a health round: (index, url, token,
/// was_online, known-bad endpoints to skip).
type ProbeTarget = (usize, String, Option<String>, bool, HashSet<String>);

async fn health_check_round(
    state: &Arc<AppState>,
    client: &reqwest::Client,
    full_reprobe: bool,
    probe_timeout: std::time::Duration,
) {
    // Snapshot what to probe, and which endpoints to skip, in one lock pass.
    let to_check: Vec<ProbeTarget> = {
        let backends = state.backends.lock_or_recover();
        backends
            .iter()
            .enumerate()
            // Disabled backends stay offline and unprobed.
            .filter(|(_, b)| !b.disabled)
            .map(|(i, b)| {
                // Skip endpoints this backend is known to reject — except on a
                // full re-probe or right after recovery from offline (memory
                // may be stale after a restart). Never skip both primary API
                // probes: online status must stay re-establishable.
                let skip = if full_reprobe || !b.is_online {
                    HashSet::new()
                } else {
                    let mut s = b.known_bad_endpoints.clone();
                    if s.contains("/api/tags") && s.contains("/v1/models") {
                        s.clear();
                    }
                    s
                };
                (i, b.url.clone(), b.token.clone(), b.is_online, skip)
            })
            .collect()
    };

    let probes = futures_util::future::join_all(to_check.into_iter().map(
        |(idx, url, token, was_online, skip)| {
            let client = client.clone();
            async move {
                let probe = crate::control::probe_backend(
                    &client,
                    &url,
                    token.as_deref(),
                    &skip,
                    probe_timeout,
                )
                .await;
                (idx, url, was_online, probe)
            }
        },
    ))
    .await;

    let mut any_changed = false;
    for (idx, url, was_online, probe) in probes {
        let mut backends = state.backends.lock_or_recover();
        let Some(b) = backends.get_mut(idx) else {
            continue;
        };

        // A backend that just recovered from offline may have been
        // restarted: clear learned endpoint/family memory so it is
        // re-learned from scratch.
        if !was_online && probe.is_online {
            b.known_bad_endpoints.clear();
            b.rejected_families.clear();
            b.family_fail_counts.clear();
        }

        let newly_bad: Vec<String> = probe
            .bad_endpoints
            .iter()
            .filter(|e| !b.known_bad_endpoints.contains(*e))
            .cloned()
            .collect();

        // What the round actually CHANGED: compare the merged state with the
        // state it replaced, not with the raw probe. `apply_probe` unions
        // declared model names into `available_models` and keeps a `kind:`-pinned
        // family, neither of which ever equals the probe's own values, so a
        // state-vs-probe comparison would flag a change on every single round
        // and wake the dispatcher every 10 s for nothing.
        let was_api_type = b.api_type;
        let now_online = probe.is_online;
        let prev_available = b.available_models.clone();
        let prev_loaded = b.loaded_models.clone();
        crate::control::apply_probe(b, probe);
        let changed = b.is_online != now_online
            || b.api_type != was_api_type
            || b.available_models != prev_available
            || b.loaded_models != prev_loaded;

        if !was_online && now_online {
            info!("Backend {} status changed to: ONLINE", url);
        } else if was_online && !now_online {
            info!("Backend {} status changed to: OFFLINE", url);
        }
        if b.api_type != was_api_type {
            info!("Backend {} API type detected: {}", url, b.api_type.display());
        }
        for e in &newly_bad {
            info!(
                "Backend {} does not serve {} — remembered, will skip it until re-check",
                url, e
            );
        }

        any_changed |= changed;
    }

    // Wake the dispatcher if anything relevant to scheduling changed (model
    // finished loading, backend came online, etc.) so queued requests are
    // re-evaluated immediately.
    if any_changed {
        // A backend that came and went or changed its model list makes every
        // cached merged listing wrong; say so instead of serving it for another
        // couple of seconds.
        clear_listing_cache(state);
        state.notify.notify_one();
    }
}

/// One dispatch decision: user id, the task, the index it was taken from in
/// that user's queue, the backend that will serve it and its token, whether
/// that backend's traffic is kept out of the log, and the session metadata
/// collected on the way.
type Selection = (
    String,
    Task,
    usize,
    String,
    Option<String>,
    bool,
    bool,
);

/// Resolve each online backend's scheduler mode from the fresh slot probe
/// and spawn the per-engine scheduler loops for engines that just entered
/// lease mode (design D2/D3). Called from the health loop after every round.
pub async fn scheduler_sync_round(state: &Arc<AppState>) {
    type Row = (String, Option<crate::config::SchedulerMode>, Option<u32>, Option<String>);
    let snapshot: Vec<Row> = {
        let bs = state.backends.lock_or_recover();
        bs.iter()
            .filter(|b| b.is_online && !b.disabled)
            .map(|b| (b.url.clone(), b.scheduler_mode, b.detected_slots, b.token.clone()))
            .collect()
    };
    // Engine-pin failover (D6): backends this round found offline lose their
    // hard pins, so those sessions route by normal eligibility from now on.
    let offline: Vec<String> = {
        let bs = state.backends.lock_or_recover();
        bs.iter()
            .filter(|b| !b.is_online || b.disabled)
            .map(|b| b.url.clone())
            .collect()
    };
    release_offline_engine_pins(state, &offline);
    for (url, mode, slots, token) in snapshot {
        state.scheduler.sync_backend(&url, mode, slots);
        if state.scheduler.claim_timer(&url) {
            let st = state.clone();
            tokio::spawn(async move { run_engine_scheduler(st, url, token).await });
        }
    }
}

/// One lease-mode engine's loop: poll telemetry at its cadence, run a pass,
/// and park until the nearest lease/grace expiry or the next proxy event
/// (`kicked`). Retires when the engine leaves lease mode or disappears.
async fn run_engine_scheduler(state: Arc<AppState>, url: String, token: Option<String>) {
    let client = state.client.clone();
    // The loop retires when the engine leaves lease mode (runtime gone).
    while let Some(rt) = state.scheduler.get(&url) {
        rt.poll_telemetry(&client, token.as_deref()).await;
        rt.run_pass(std::time::Instant::now());
        // The pass can lease a queued request (a steal it decides becomes
        // visible only in the state). Wake every queue hold parked on
        // `kicked` so it re-asks its grant and learns about it — the hold
        // would otherwise sleep until its own deadline with the lease held.
        rt.kicked.notify_waiters();
        let wake = rt.wake_after();
        tokio::select! {
            _ = rt.kicked.notified() => {}
            _ = tokio::time::sleep(wake) => {}
        }
    }
}

/// Whether the request body asks for a streaming answer (`"stream":true`).
/// A bounded byte scan: the field can sit anywhere in a big JSON body, and
/// parsing the whole body here is not worth it on the hot path.
fn body_streams(body: &[u8]) -> bool {
    let pat = br#""stream""#;
    let mut at = 0;
    while let Some(i) = find_bytes(&body[at..], pat) {
        let rest = &body[at + i + pat.len()..];
        let rest = rest.iter().position(|&c| c != b' ').map(|j| &rest[j..]).unwrap_or(rest);
        if rest.starts_with(b":true") || rest.starts_with(b": true") {
            return true;
        }
        at += i + pat.len();
    }
    false
}

fn find_bytes(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || hay.len() < needle.len() {
        return None;
    }
    (0..=hay.len() - needle.len()).find(|&i| &hay[i..i + needle.len()] == needle)
}

/// Whether the request's last message answers a tool call (a tool result).
/// The cross-check for [`crate::scheduler::engine::is_run_start_with_body`]:
/// the role of the LAST `messages` element decides — a scan for any earlier
/// tool role misclassifies `[.., tool, assistant, user]` bodies, and a tool
/// result larger than any fixed tail window hides its role key. A byte-level
/// walker finds the last element of the top-level `messages` array without
/// materializing the body. `None` (fall back to session state) for bodies
/// that are not a chat request, carry no `messages` array, or do not parse.
fn last_message_is_tool_result(body: &[u8]) -> Option<bool> {
    last_message_role(body)
        .map(|r| matches!(r.as_str(), "tool" | "toolResult" | "tool_result"))
}

/// The `role` string of the last element of the body's `messages` array.
fn last_message_role(body: &[u8]) -> Option<String> {
    // Forward scan tracking string state and container depth; `arr_depth`
    // is the depth inside the messages array, `elem` the byte range of the
    // last direct element object of that array.
    let n = body.len();
    let mut i = 0usize;
    let mut depth = 0usize;
    let mut in_str = false;
    let mut esc = false;
    let mut arr_depth: Option<usize> = None;
    let mut elem: Option<(usize, usize)> = None;
    while i < n {
        let c = body[i];
        if in_str {
            if esc {
                esc = false;
            } else if c == b'\\' {
                esc = true;
            } else if c == b'\"' {
                in_str = false;
            }
            i += 1;
            continue;
        }
        match c {
            b'\"' => {
                // The `messages` key of the top-level object, when its value
                // is the array we are looking for.
                if arr_depth.is_none()
                    && depth == 1
                    && body[i..].starts_with(b"\"messages\"")
                {
                    let mut j = i + b"\"messages\"".len();
                    let ws = |b: u8| matches!(b, b' ' | b'\t' | b'\n' | b'\r');
                    while j < n && ws(body[j]) {
                        j += 1;
                    }
                    if body.get(j) == Some(&b':') {
                        j += 1;
                        while j < n && ws(body[j]) {
                            j += 1;
                        }
                        if body.get(j) == Some(&b'[') {
                            arr_depth = Some(depth + 1);
                        }
                    }
                }
                in_str = true;
                i += 1;
            }
            b'{' | b'[' => {
                if arr_depth.is_some_and(|d| c == b'{' && depth == d) {
                    elem = Some((i, n));
                }
                depth += 1;
                i += 1;
            }
            b'}' | b']' => {
                depth = depth.saturating_sub(1);
                if let Some((s, _)) = elem {
                    if Some(depth) == arr_depth {
                        if c == b'}' {
                            elem = Some((s, i + 1));
                        } else {
                            break; // the messages array closed
                        }
                    }
                } else if arr_depth.is_some_and(|d| c == b']' && depth < d) {
                    break;
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    let (s, e) = elem?;
    message_role(&body[s..e])
}

/// The `role` of one message object: `role` is the first key in every
/// shape the proxy serves (OpenAI, Ollama, Anthropic `toolResult`); fall
/// back to the first `"role":"…"` in the object when it is not first.
fn message_role(obj: &[u8]) -> Option<String> {
    let pat = b"\"role\"";
    let ws = |b: u8| matches!(b, b' ' | b'\t' | b'\n' | b'\r');
    let p = obj.iter().position(|&b| !ws(b)).unwrap_or(0);
    if obj.get(p..p + pat.len()) == Some(&pat[..])
        && let Some(r) = role_value(&obj[p + pat.len()..])
    {
        return Some(r);
    }
    obj.windows(pat.len())
        .position(|w| w == pat)
        .and_then(|k| role_value(&obj[k + pat.len()..]))
}

/// After a `"role"` key: skip to `:` and read the quoted value.
fn role_value(rest: &[u8]) -> Option<String> {
    let ws = |b: u8| matches!(b, b' ' | b'\t' | b'\n' | b'\r');
    let mut i = rest.iter().position(|&b| !ws(b))?;
    if rest.get(i) != Some(&b':') {
        return None;
    }
    i += 1;
    while i < rest.len() && ws(rest[i]) {
        i += 1;
    }
    if rest.get(i) != Some(&b'\"') {
        return None;
    }
    i += 1;
    let start = i;
    while i < rest.len() && rest[i] != b'\"' {
        i += 1;
    }
    if i >= rest.len() {
        return None;
    }
    String::from_utf8(rest[start..i].to_vec()).ok()
}

/// The tool names a response's tool_calls carry, read from the tail bytes the
/// pump already keeps (SSE `data:` lines or a whole JSON body). Best effort:
/// an empty vector records the wait under the unnamed tool.
fn response_tool_names(tail: &[u8]) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for line in String::from_utf8_lossy(tail).lines() {
        // SSE `data:` lines or a whole (non-stream) JSON body — same rule
        // `metrics::parse_finish` applies to the same tail bytes.
        let json = line.trim().strip_prefix("data:").map(str::trim).unwrap_or(line.trim());
        if json.is_empty() || json == "[DONE]" {
            continue;
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(json) else {
            continue;
        };
        let Some(choices) = v.get("choices").and_then(|c| c.as_array()) else {
            continue;
        };
        for c in choices {
            for holder in ["delta", "message"] {
                if let Some(calls) = c
                    .get(holder)
                    .and_then(|m| m.get("tool_calls"))
                    .and_then(|t| t.as_array())
                {
                    for call in calls {
                        if let Some(n) = call
                            .get("function")
                            .and_then(|f| f.get("name"))
                            .and_then(|n| n.as_str())
                            && !n.is_empty()
                            && !names.iter().any(|e| e == n)
                        {
                            names.push(n.to_string());
                        }
                    }
                }
            }
        }
    }
    names
}

/// The request's asked-for output bound: `max_tokens`, the OpenAI alias
/// `max_completion_tokens`, or Ollama's `num_predict` — whichever key the
/// body carries first. Absent or negative (`-1` = unlimited) reads 0: an
/// unstated bound reserves nothing.
fn request_max_tokens(body: &[u8]) -> u64 {
    for key in [
        b"\"max_tokens\"".as_slice(),
        b"\"max_completion_tokens\"".as_slice(),
        b"\"num_predict\"".as_slice(),
    ] {
        let Some(k) = body.windows(key.len()).position(|w| w == key) else {
            continue;
        };
        let mut rest = &body[k + key.len()..];
        let Some(colon) = rest.iter().position(|&b| b == b':') else {
            continue;
        };
        rest = &rest[colon + 1..];
        rest = &rest[..rest.iter().position(|&b| !matches!(b, b' ' | b'\t')).unwrap_or(0)];
        let negative = rest.first() == Some(&b'-');
        if negative {
            rest = &rest[1..];
        }
        let end = rest.iter().position(|&b| !b.is_ascii_digit()).unwrap_or(rest.len());
        if end == 0 || negative {
            continue;
        }
        if let Ok(s) = std::str::from_utf8(&rest[..end])
            && let Ok(n) = s.parse::<u64>()
        {
            return n;
        }
    }
    0
}

/// Whether a turn ends in a tool wait (design D4, spec "Slot lease state
/// machine"): a non-empty `tool_calls` list decides; `finish_reason:
/// "tool_calls"` is the fallback only when no list was read (a readable
/// empty list with `finish_reason: "stop"` ends the run — and one with
/// `tool_calls` still holds, the engine announced tools).
pub(crate) fn turn_had_tool_calls(tail: &[u8]) -> (bool, Vec<String>) {
    let names = response_tool_names(tail);
    let had = !names.is_empty()
        || crate::metrics::parse_finish(tail) == Some(crate::metrics::Finish::ToolCalls);
    (had, names)
}

/// What the lease-mode queue hold decided for one request.
enum LeaseHold {
    /// The scheduler leased the slot: dispatch upstream. `early` = the
    /// response head (200 + SSE) already went out with keepalives, so the
    /// answer streams into the same response.
    Granted { early: bool },
    /// The wait ended and the client was answered (429, or the SSE error
    /// event ending an early-headers hold). Nothing goes upstream.
    Answered,
    /// The client disconnected while queued (the registry was told).
    Gone,
}

/// The lease-mode queue hold (task 2.5, spec `request-api`): keep asking the
/// registry for a grant while the harness profile's hold says wait — early
/// headers send `200` + a `: ka` comment every `keepalive_s`, late headers
/// stay silent until `max_hold_s` turns into a `429`. Give-ups (an expired
/// `X-Max-Queue-Seconds` the registry reports, the late hold ending, the
/// engine leaving lease mode) answer through [`crate::scheduler::harness`]
/// and mark the queue place for a retry inside `Retry-After` + grace.
/// The uncached prompt estimate the prefill gate costs (design D9): the
/// whole body for a cold request; for a warm one, only what the engine
/// cannot already hold — body/4 minus its last context, saturating. A
/// warm mid-run turn with a big jump reaches the gate this way; the
/// already-cached prefix does not count against it twice.
fn uncached_estimate(warm: bool, body_len: usize, last_ctx_tokens: u64) -> u64 {
    let est = (body_len / 4) as u64;
    if warm {
        est.saturating_sub(last_ctx_tokens)
    } else {
        est
    }
}

/// The queue-control header claims after the tenant test (design D8): an
/// unauthenticated request's `X-No-Kv-Guard` / `X-Fairness-Group` count as
/// absent — only an authenticated tenant may name its fairness group or
/// waive the KV guard for itself.
fn queue_control_claims(
    authed: bool,
    no_kv_guard: bool,
    fairness_group: &str,
) -> (bool, &str) {
    if authed {
        (no_kv_guard, fairness_group)
    } else {
        (false, "")
    }
}

#[allow(clippy::too_many_arguments)] // one queued lease request's fact sheet
async fn lease_queue_hold(
    state: &Arc<AppState>,
    rt: &Arc<crate::scheduler::registry::EngineRuntime>,
    url: &str,
    task: &Task,
    session: &str,
    run_id: &str,
    run_start: bool,
    tenant: &str,
) -> LeaseHold {
    use crate::scheduler::harness::{
        self, Hold, HoldStep, KEEPALIVE_FRAME,
    };
    use axum::http::header::CONTENT_TYPE;

    let settings = state.scheduler.settings();
    let profile = crate::scheduler::config::resolve_profile(
        &settings.harness_profiles,
        task.session_label.as_deref(),
        task.headers
            .get("user-agent")
            .and_then(|v| v.to_str().ok()),
    );
    let hdr = |n: &str| task.headers.get(n).and_then(|v| v.to_str().ok());
    let class = crate::scheduler::engine::Class::parse(Some(task.priority.as_str()));
    let max_queue_s = harness::max_queue_bound(
        harness::parse_max_queue_seconds(hdr("x-max-queue-seconds")),
        class,
        run_start,
        false,
    );
    let uncached = uncached_estimate(
        state.scheduler.is_warm(url, session),
        task.body.len(),
        state.scheduler.last_ctx_tokens(url, session),
    );
    // Queue-control headers need an authenticated tenant (design D8, same
    // rule as `X-Session-Priority` claims): a keyless request's claims are
    // ignored as absent — it gets no say in the order everyone else queues in.
    let (no_kv_guard, fairness_group) = queue_control_claims(
        task.key_label.is_some(),
        hdr("x-no-kv-guard").is_some(),
        hdr("x-fairness-group").unwrap_or(""),
    );
    let mut hold = Hold::new(&profile, body_streams(&task.body));
    let started = std::time::Instant::now();
    let mut early = false;
    loop {
        if task.responder.is_closed() {
            state.scheduler.note_disconnect(url, session);
            return LeaseHold::Gone;
        }
        let grant = state.scheduler.grant(url, &crate::scheduler::registry::GrantReq {
            session,
            tenant,
            class,
            run_start,
            warm: state.scheduler.is_warm(url, session),
            uncached_tokens: uncached,
            max_queue_s,
            run_id,
            fairness_group,
            no_kv_guard,
            max_tokens: request_max_tokens(&task.body),
        });
        // Give-up inputs: the registry says the request is past its own
        // `X-Max-Queue-Seconds` (unboosted), or the engine left lease mode.
        let given_up = grant.is_none()
            || state.scheduler.give_up_ready(url, session);
        let step = hold.advance(started.elapsed(), grant == Some(true), given_up);
        match step {
            HoldStep::Dispatch => return LeaseHold::Granted { early },
            HoldStep::SendHeaders => {
                let mut hm = HeaderMap::new();
                hm.insert(CONTENT_TYPE, axum::http::HeaderValue::from_static("text/event-stream"));
                hm.insert(
                    axum::http::header::CACHE_CONTROL,
                    axum::http::HeaderValue::from_static("no-cache"),
                );
                if task
                    .responder
                    .send(ResponsePart::Status(StatusCode::OK, hm))
                    .await
                    .is_err()
                {
                    state.scheduler.note_disconnect(url, session);
                    return LeaseHold::Gone;
                }
                early = true;
            }
            HoldStep::Keepalive => {
                if task
                    .responder
                    .send(ResponsePart::Chunk(Bytes::from_static(KEEPALIVE_FRAME)))
                    .await
                    .is_err()
                {
                    state.scheduler.note_disconnect(url, session);
                    return LeaseHold::Gone;
                }
            }
            HoldStep::Wait => {}
            HoldStep::Answer429 | HoldStep::ErrorEvent => {
                let stall = state
                    .scheduler
                    .stalls(url)
                    .into_iter()
                    .find(|(s, _, _)| s == session)
                    .map(|(_, code, _)| code)
                    .unwrap_or_else(|| {
                        if grant.is_some() {
                            "max_queue".to_string()
                        } else if state.scheduler.queue_full(url, session) {
                            "queue_full".to_string()
                        } else {
                            "engine_unavailable".to_string()
                        }
                    });
                // `Retry-After` from the queue math: position plus the busy
                // slots' predicted returns (design D10) — the timer's
                // `wake_after` caps at 2 s and always read as the floor.
                let retry = harness::retry_after_s(state.scheduler.estimated_wait_s(url, session));
                if step == HoldStep::Answer429 {
                    let (status, headers, body) = harness::answer_429(retry, &stall);
                    let mut hm = HeaderMap::new();
                    for (k, v) in headers {
                        if let (Ok(kk), Ok(vv)) = (
                            axum::http::HeaderName::from_bytes(k.as_bytes()),
                            axum::http::HeaderValue::from_str(&v),
                        ) {
                            hm.insert(kk, vv);
                        }
                    }
                    hm.insert(
                        axum::http::header::CONTENT_TYPE,
                        axum::http::HeaderValue::from_static("application/json"),
                    );
                    let _ = task
                        .responder
                        .send(ResponsePart::Status(
                            StatusCode::from_u16(status).unwrap_or(StatusCode::TOO_MANY_REQUESTS),
                            hm,
                        ))
                        .await;
                    let _ = task
                        .responder
                        .send(ResponsePart::Chunk(Bytes::from(body.to_string())))
                        .await;
                } else {
                    let _ = task
                        .responder
                        .send(ResponsePart::Chunk(Bytes::from(harness::error_event(
                            &stall, retry,
                        ))))
                        .await;
                }
                state
                    .scheduler
                    .note_skip(url, session, run_id, std::time::Duration::from_secs(retry), &stall);
                return LeaseHold::Answered;
            }
        }
        // Sleep to the hold's next internal deadline (keepalive tick or the
        // late-hold deadline), waking early on any scheduler event.
        match hold.next_timer(started.elapsed()) {
            Some(t) => tokio::select! {
                _ = rt.kicked.notified() => {}
                _ = tokio::time::sleep(t) => {}
            },
            None => rt.kicked.notified().await,
        }
    }
}

pub async fn run_worker(state: Arc<AppState>) {
    let client = state.client.clone();
    let mut current_idx = 0;

    // Background Health Check
    let health_state = state.clone();
    let health_client = client.clone();
    tokio::spawn(async move {
        let mut cycle: u32 = 0;
        loop {
            // Every ~1 min do a full re-probe of all endpoints so remembered
            // "bad" ones are re-verified (the backend may have been upgraded).
            let full_reprobe = cycle.is_multiple_of(6);
            cycle += 1;
            health_check_round(
                &health_state,
                &health_client,
                full_reprobe,
                crate::control::PROBE_TIMEOUT,
            )
            .await;
            // Lease scheduler: the fresh slot probe resolves each backend's
            // mode, and engines that just entered lease mode get their loop.
            scheduler_sync_round(&health_state).await;
            let round = std::time::Duration::from_secs(
                health_state
                    .scheduler
                    .settings()
                    .health_round_s
                    .max(1),
            );
            tokio::time::sleep(round).await;
        }
    });

    // Bound the per-user bookkeeping (see `prune_idle_users`).
    let prune_state = state.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(USER_PRUNE_INTERVAL).await;
            prune_idle_users(&prune_state, USER_RETENTION);
            prune_affinity(&prune_state);
            prune_conv_cache(&prune_state);
            prune_low_sessions(&prune_state);
        }
    });

    loop {
        // Cache-aware hold-back bookkeeping for this selection round (see
        // `cold_hold` and the ordering block below).
        let mut cold_present = false;
        let mut first_hot_user: Option<String> = None;
        let mut first_reserved_user: Option<String> = None;
        let mut cold_users: Vec<String> = Vec::new();
        let selection_opt = {
            // Snapshot the model config once, before the queues lock, so the
            // per-task pin lookup below never takes model_config (lock order:
            // model_config -> queues -> backends).
            let configs = state.model_config.lock_or_recover().clone();
            let mut queues = state.queues.lock_or_recover();
            // Backends with a model control op (load/unload) in flight are treated as
            // busy: loading a new model can evict whatever is currently running.
            let control_busy: HashSet<usize> =
                state.control_ops.lock_or_recover().keys().copied().collect();
            // Model pins for every queued task, computed BEFORE taking the
            // backends lock (the model_config lock must not nest under it —
            // config reloads run concurrently). A pin restricts a model's
            // requests to the backends listed in appconf.yaml (strict).
            let task_pins: HashMap<(String, usize), Vec<String>> = queues
                .iter()
                .flat_map(|(user, q)| {
                    q.iter().enumerate().filter_map(|(pos, t)| match &t.requested_model {
                        Some(model) => {
                            model_pin_for(model, &configs).map(|pin| ((user.clone(), pos), pin))
                        }
                        None => None,
                    })
                })
                .collect();
            // Taken before the backends lock: the policy lock is a leaf.
            let policy = state.model_policy();
            // Lease mode replaces fair eligibility (design D1): a registered
            // lease engine gates its work on its own pass alone — fair
            // capacity, slot holds and the low gate never apply to it. The
            // engine's queue counts as its occupancy for the round-robin.
            let lease_occ: std::collections::HashMap<String, usize> =
                state.scheduler.pending_map();
            let mut backends = state.backends.lock_or_recover();
            // Slots kept free for sessions mid-cycle (see `SlotHold`): for
            // every other session the backend is that much fuller this round.
            let holds = {
                let (live, expired) = live_holds(
                    &mut state.slot_reserve.lock_or_recover(),
                    std::time::Instant::now(),
                );
                if expired > 0 {
                    state.metrics.inc(
                        &crate::metrics::CACHE_SCHEDULING,
                        &["hold_expired"],
                        expired as f64,
                    );
                }
                live
            };
            let mut last_idx = state
                .last_backend_idx
                .load(std::sync::atomic::Ordering::Relaxed);

            // 1. Pick a user and peek at their front task to know required API family

            let mut active_users: Vec<String> = queues
                .iter()
                .filter(|(_, q)| !q.is_empty())
                .map(|(u, _)| u.clone())
                .collect();

            if active_users.is_empty() {
                None
            } else {
                {
                    // Least recent load first. One acquisition for the whole
                    // sort: the comparator used to lock and release the counts
                    // twice per comparison — O(n log n) acquisitions, nested
                    // inside the four locks already held here.
                    let now = std::time::Instant::now();
                    let scores = state.fair_share.lock_or_recover();
                    active_users.sort_by(|a, b| {
                        let a_load = scores.get(a).map_or(0.0, |s| s.value_at(now));
                        let b_load = scores.get(b).map_or(0.0, |s| s.value_at(now));
                        a_load
                            .partial_cmp(&b_load)
                            .unwrap_or(std::cmp::Ordering::Equal)
                            .then_with(|| a.cmp(b))
                    });
                }

                // Build candidate order: a `top` session first on the whole
                // board (that is the point of `top`), then
                // fair-share round-robin over the rest, and behind all of it
                // the tenants whose next turn is `low` (see [`low_tier_split`]).
                // The order is
                // a permutation of `active_users` held as indices — it used to
                // be built by cloning the user ids into two more Vec<String>
                // and de-duplicating with O(n) string comparisons.
                let mut order: Vec<usize> = Vec::with_capacity(active_users.len());
                let eff_now = std::time::Instant::now();
                for ui in (0..active_users.len()).filter(|&i| {
                    next_task(queues.get(&active_users[i])).is_some_and(|t| t.priority == Priority::Top)
                }) {
                    order.push(ui);
                }
                if current_idx >= active_users.len() {
                    current_idx = 0;
                }
                let (rest, low_tail) = low_tier_split(&active_users, &queues, &order, eff_now);
                current_idx += 1;
                if !rest.is_empty() {
                    let start = current_idx % rest.len();
                    let rotated: Vec<usize> = rest[start..]
                        .iter()
                        .copied()
                        .chain(rest[..start].iter().copied())
                        .collect();
                    // Cache-aware hold-back: a conversation whose last
                    // prefill missed the cache of the backend that last
                    // served it lines up behind the recently served (likely
                    // still resident) ones, instead of forcing a context
                    // switch and a full re-prefill every round (see
                    // `cold_hold`). Where the signal is absent this is the
                    // plain fair order, unchanged.
                    let now = std::time::Instant::now();
                    let affinity = state.affinity.lock_or_recover();
                    let conv_cache = state.conv_cache.lock_or_recover();
                    let reserve = state.slot_reserve.lock_or_recover();
                    let is_reserved = |ui: usize| {
                        slot_reserved(
                            next_task(queues.get(&active_users[ui])).and_then(|t| t.session_key.as_ref()),
                            &reserve,
                            now,
                        )
                    };
                    let is_cold = |ui: usize| {
                        next_task(queues.get(&active_users[ui])).is_some_and(|t| {
                            // A `top` session is never held back: it asked to
                            // pay the re-prefill rather than wait behind the
                            // cache-hot ones (see [`Priority::Top`]).
                            t.priority == Priority::Top
                                || cold_hold(
                                    t.session_key.as_ref(),
                                    t.cache_passes,
                                    &affinity,
                                    &conv_cache,
                                    &backends,
                                    now,
                                )
                                || defer_new_big(t, &conv_cache)
                        })
                    };
                    // Slot reservation first: a session that finished a turn
                    // within SLOT_RESERVE keeps the queue head for its own
                    // follow-up, so an agent can run a whole cycle without
                    // another session touching its backend mid-cycle.
                    let (reserved, rest_rot): (Vec<usize>, Vec<usize>) =
                        rotated.into_iter().partition(|&ui| is_reserved(ui));
                    let (hot, cold): (Vec<usize>, Vec<usize>) =
                        rest_rot.into_iter().partition(|&ui| !is_cold(ui));
                    cold_present = !cold.is_empty();
                    first_hot_user = reserved
                        .first()
                        .or(hot.first())
                        .map(|&ui| active_users[ui].clone());
                    first_reserved_user = if order.len() + reserved.len() + hot.len() + cold.len()
                        > 1
                    {
                        reserved.first().map(|&ui| active_users[ui].clone())
                    } else {
                        None
                    };
                    cold_users = cold.iter().map(|&ui| active_users[ui].clone()).collect();
                    order.extend(reserved);
                    order.extend(hot);
                    order.extend(cold);
                }
                // The `low` tier goes last — it takes a turn only when every
                // fair-tier candidate above produced nothing routable this
                // round — rotated among itself so low tenants stay fair to
                // each other.
                if !low_tail.is_empty() {
                    let start = current_idx % low_tail.len();
                    order.extend(
                        low_tail[start..]
                            .iter()
                            .copied()
                            .chain(low_tail[..start].iter().copied()),
                    );
                }

                let limits = state.model_limits.lock_or_recover();

                // Try users in candidate order. Within a user's queue, pick
                // the FIRST routable task (not just the front) so an
                // unroutable request — e.g. an Ollama-family call with every
                // Ollama backend offline — can't starve everything behind it.
                let mut selection: Option<Selection> = None;
                'users: for &ui in &order {
                    let user_id = &active_users[ui];
                    let queue_len = queues.get(user_id).map(|q| q.len()).unwrap_or(0);
                    // Inside one tenant the highest-priority request goes
                    // first (an aged `low` counts as normal here, see
                    // [`effective_priority`]); among equals the queue order
                    // stands (the sort is stable). `pos` stays the queue index,
                    // so the pin lookup above and the removal below still line
                    // up with it.
                    let mut positions: Vec<usize> = (0..queue_len).collect();
                    // Among equals, a large first prompt goes after the
                    // turns whose context is resident (see `defer_new_big`):
                    // most agents share one tenant queue, so this is where a
                    // new session would otherwise evict the working set.
                    if queue_len > 1
                        && let Some(q) = queues.get(user_id)
                    {
                        let conv_cache = state.conv_cache.lock_or_recover();
                        positions.sort_by_key(|&p| {
                            (
                                std::cmp::Reverse(effective_priority(&q[p], eff_now)),
                                defer_new_big(&q[p], &conv_cache),
                            )
                        });
                    }
                    for pos in positions {
                        let task_ref = match queues.get(user_id).and_then(|q| q.get(pos)) {
                            Some(t) => t,
                            None => continue,
                        };
                        // Cloned before the task is removed below: `task_ref`
                        // borrows `queues` and cannot outlive the removal.
                        let pending_session_key = task_ref.session_key.clone();
                        // Cloned for the same reason: needed again after the
                        // task is removed from the queue below.
                        let task_prio = task_ref.priority;
                        let route_families =
                            families_for_route(&task_ref.method, &task_ref.path);
                        // Metadata reads are cheap and don't use the model
                        // runner: they ignore backend capacity and in-flight
                        // control ops, and are not accounted against either.
                        let metadata = is_metadata_path(&task_ref.path);
                        debug!(
                            "Request for user {}: pos={} path={} family={:?}",
                            user_id, pos, task_ref.path, route_families
                        );

                        // Backend pin for this task (pre-computed above, before
                        // the backends lock): Some(urls) restricts routing to
                        // exactly those backends; None = no restriction.
                        let pin = task_pins.get(&(user_id.clone(), pos)).cloned();

                        // Find eligible backends: online, has capacity (global per-backend
                        // cap + per-model limit), and support the required API + Model.
                        // `limits` is taken once per selection round, above —
                        // it used to be locked and dropped for every task examined.
                        let model_key =
                            task_ref.requested_model.as_deref().map(model_concurrency_key);
                        // A `top` request may run one over a backend's slot count
                        // when that backend is the one holding its context: the
                        // overbook is cheaper than the cold re-prefill anywhere
                        // else. Exactly one — once this request is in, the backend
                        // sits at cap+1 and the equality below stops matching.
                        let over_cap = pending_session_key
                            .as_ref()
                            .filter(|_| task_ref.priority == Priority::Top)
                            .and_then(|k| sticky_url_within_ttl(state.as_ref(), k));
                        // Per-model limit on a given backend: the configured
                        // `max_concurrent_requests`, else 1 — or, on a backend that
                        // reports its slots, all of them (the server runs its own
                        // model in parallel on those slots).
                        let model_limit_on = |cap: u32, detected: bool| match &model_key {
                            Some(k) => limits
                                .get(k)
                                .copied()
                                .unwrap_or(if detected { cap } else { 1 }),
                            None => 0, // unused for model-less requests
                        };
                        let mut eligible_indices: Vec<usize> = backends.iter()
                            .enumerate()
                            .filter(|(i, b)| {
                                let online = b.is_online;
                                let lease_engine = lease_occ.contains_key(&b.url);
                                let (cap, detected) = state.backend_capacity(b);
                                // `top` outranks every hold: it is first on
                                // the whole board. A lease engine answers with
                                // its lease pass, so fair holds never apply.
                                let (held, held_model) =
                                    if task_ref.priority == Priority::Top || lease_engine {
                                        (0, 0)
                                    } else {
                                        held_for_others(
                                            &holds,
                                            &b.url,
                                            pending_session_key.as_ref(),
                                            model_key.as_deref(),
                                        )
                                    };
                                let free = metadata
                                    || lease_engine
                                    || (over_cap.as_deref() == Some(b.url.as_str())
                                        && b.active_requests == cap as usize)
                                    || backend_has_capacity_held(
                                        b,
                                        model_key.as_deref(),
                                        model_limit_on(cap, detected),
                                        cap,
                                        held,
                                        held_model,
                                    );
                                let no_op = metadata || !control_busy.contains(i);
                                if !online || !free || !no_op {
                                    debug!(
                                        "Backend {} rejected: online={}, active={}/{}, control_op={}",
                                        b.url,
                                        online,
                                        b.active_requests,
                                        cap,
                                        !no_op
                                    );
                                }
                                online && free && no_op
                            })
                            .filter(|(_, b)| {
                                // The backend must speak the request's API dialect — ALWAYS,
                                // even when a specific model is requested. (Previously this was
                                // only checked in the no-model case, which let Ollama-family
                                // requests reach LM Studio backends that merely listed a
                                // matching model.) Unknown-type backends are allowed until the
                                // health check classifies them; families observed rejecting
                                // real traffic are excluded (see apply_family_learning).
                                if !family_compatible(b, route_families) {
                                    debug!(
                                        "Backend {} rejected: route families {:?} not supported by {:?}",
                                        b.url, route_families, b.api_type
                                    );
                                    return false;
                                }

                                // If a specific model is requested, backend MUST also have it.
                                match &task_ref.requested_model {
                                    Some(model) => {
                                        let has_model = model_routable(model, &b.available_models)
                                            && policy_allows(&policy, model, &b.url, &b.available_models);
                                        if !has_model {
                                            debug!(
                                                "Backend {} rejected: model '{}' not found. Available: {:?}",
                                                b.url, model, b.available_models
                                            );
                                        }
                                        has_model
                                    }
                                    None => true,
                                }
                            })
                            .map(|(i, _)| i)
                            .collect();

                        // Apply the pin filter upstream of tiering/selection: a
                        // pinned model may only be served by its listed backends.
                        if let Some(ref pins) = pin {
                            eligible_indices.retain(|&i| {
                                pins.iter().any(|p| pin_url_matches(p, &backends[i].url))
                            });
                        }

                        // The per-model operator preference first (Models tab):
                        // keep only the lowest tier among the backends that can
                        // serve right now — offline or full backends already left
                        // the eligible set, so a busy tier-1 box drops the request
                        // to tier 2. Unranked backends tie at tier 1; the
                        // load-aware layer below chooses within the kept tier.
                        if let Some(ref model) = task_ref.requested_model
                            && !eligible_indices.is_empty()
                        {
                            let tier_of = |&i: &usize| priority_tier(&policy, model, &backends[i]);
                            let min_tier = eligible_indices.iter().map(tier_of).min().unwrap_or(1);
                            let before = eligible_indices.len();
                            eligible_indices.retain(|&i| tier_of(&i) == min_tier);
                            if eligible_indices.len() < before {
                                debug!(
                                    "model '{}' preference: keeping tier {min_tier} of {before} eligible backend(s)",
                                    model
                                );
                            }
                        }

                        // Model-load-aware selection among eligible backends (see model_loaded_on):
                        //   tier 1 — the requested model is confirmed loaded on the backend, or the
                        //            backend doesn't report loaded state at all (e.g. vLLM: "available"
                        //            means "ready to serve");
                        //   tier 2 — the backend reports loaded state but has nothing loaded (cold
                        //            start; loading the requested model evicts nothing);
                        //   tier 3 — last resort: the backend has a DIFFERENT model loaded; on-demand
                        //            loading would evict it (slow, and may fail).
                        let eligible_indices = if let Some(ref model) = task_ref.requested_model {
                            let tier1: Vec<usize> = eligible_indices
                                .iter()
                                .cloned()
                                .filter(|&i| {
                                    let b = &backends[i];
                                    model_loaded_on(b, model) || !b.loaded_state_known
                                })
                                .collect();
                            if !tier1.is_empty() {
                                if tier1.len() < eligible_indices.len() {
                                    debug!(
                                        "model '{}' ready on {} of {} eligible backend(s) — routing to loaded backend(s)",
                                        model,
                                        tier1.len(),
                                        eligible_indices.len()
                                    );
                                }
                                tier1
                            } else {
                                let tier2: Vec<usize> = eligible_indices
                                    .iter()
                                    .cloned()
                                    .filter(|&i| {
                                        let b = &backends[i];
                                        b.loaded_state_known && b.loaded_models.is_empty()
                                    })
                                    .collect();
                                if !tier2.is_empty() {
                                    debug!(
                                        "no backend has model '{}' loaded; using cold backend(s) (nothing loaded to evict)",
                                        model
                                    );
                                    tier2
                                } else {
                                    warn!(
                                        "no backend has model '{}' loaded and every eligible backend has a different model loaded; falling back to on-demand load (may evict a loaded model)",
                                        model
                                    );
                                    eligible_indices
                                }
                            }
                        } else {
                            eligible_indices
                        };

                        if eligible_indices.is_empty() {
                            // Can this request EVER be served in the current known state? If
                            // some backend is family-compatible and (has the model / needs no
                            // model), it may just be busy or loading — keep waiting. Otherwise
                            // nothing will ever pick it up: warn once, then fail fast with 503
                            // after stuck_timeout instead of letting the client hang forever.
                            // A disabled backend never comes back by itself.
                            let able: Vec<&str> = backends
                                .iter()
                                .filter(|b| {
                                    !b.disabled
                                        && family_compatible(b, route_families)
                                        && match &task_ref.requested_model {
                                            // A pinned model is only satisfiable by a backend
                                            // that also passes the pin filter — strict pinning
                                            // fails with 503 instead of routing elsewhere.
                                            Some(model) => {
                                                model_routable(model, &b.available_models)
                                                    && policy_allows(&policy, model, &b.url, &b.available_models)
                                                    && pin.as_ref().is_none_or(|pins| {
                                                        pins.iter()
                                                            .any(|p| pin_url_matches(p, &b.url))
                                                    })
                                            }
                                            None => true,
                                        }
                                })
                                .map(|b| b.url.as_str())
                                .collect();
                            let satisfiable = !able.is_empty();
                            // A normal-or-above request is left waiting for
                            // these backends: every low session running on
                            // them is evicted (see [`LowSession`]).
                            if satisfiable
                                && !metadata
                                && effective_priority(task_ref, eff_now) >= Priority::Normal
                            {
                                let n = evict_low_sessions(state.as_ref(), &able);
                                if n > 0 {
                                    info!(
                                        "evicted {} low session(s): a {} request of {} is waiting",
                                        n,
                                        task_prio.as_str(),
                                        user_id
                                    );
                                    state.metrics.inc(
                                        &crate::metrics::LOW_SESSIONS,
                                        &["evicted"],
                                        n as f64,
                                    );
                                }
                            }

                            if !satisfiable
                                && task_ref.queued_at.elapsed() >= state.stuck_timeout()
                            {
                                let dropped = queues
                                    .get_mut(user_id)
                                    .unwrap()
                                    .remove(pos)
                                    .unwrap();
                                release_queued_bytes(&state, dropped.body.len() as u64);
                                let waited = dropped.queued_at.elapsed().as_secs();
                                // Pinned models get a distinct, user-diagnosable message.
                                let (log_info, error_msg) = match &pin {
                                    Some(_) => {
                                        let model =
                                            dropped.requested_model.clone().unwrap_or_default();
                                        (
                                            format!(
                                                "503 no pinned backend can serve model '{}' (waited {}s)",
                                                model, waited
                                            ),
                                            format!(
                                                "no configured backend available for model '{}'",
                                                model
                                            ),
                                        )
                                    }
                                    None => (
                                        format!("503 no backend can serve (waited {}s)", waited),
                                        "no backend available to serve this request".to_string(),
                                    ),
                                };
                                let mut dropped_counts = state.dropped_counts.lock_or_recover();
                                *dropped_counts.entry(user_id.clone()).or_insert(0) += 1;
                                drop(dropped_counts);
                                let model =
                                    model_label_in(&backends, dropped.requested_model.as_deref());
                                state.metrics.inc(
                                    &crate::metrics::REQUESTS,
                                    &[user_id, &model, route_template(&dropped.path), "timeout"],
                                    1.0,
                                );
                                state.stats.record(crate::stats::Finished {
                                    at_ms: crate::stats::now_ms(),
                                    tenant: user_id.clone(),
                                    key: crate::stats::key_or_none(&dropped.key_label),
                                    model,
                                    backend: None,
                                    outcome: "timeout",
                                    session: dropped.session_key.as_ref().map(SessionKey::tag),
                                    session_label: dropped.session_label.clone(),
                                    priority: dropped.priority.as_str(),
                                    rid: Some(dropped.rid),
                                    queue_wait: Some(dropped.queued_at.elapsed().as_secs_f64()),
                                    tools: dropped.tools.clone(),
                                    session_key: dropped.session_key.clone(),
                                    kind: dropped.kind,
                                    link: dropped.link.clone(),
                                    stage: crate::convlog::StageMs {
                                        queue: Some(dropped.queue_ms),
                                        dispatch: None,
                                        first_token: None,
                                        end: Some(crate::convlog::now_unix_millis()),
                                    },
                                    timing: Default::default(),
                                });
                                // The turn was opened at arrival; close it here so
                                // the conversation log never holds a stuck turn.
                                state.convlog.note(crate::convlog::Note::Resp(Box::new(
                                    crate::convlog::Resp {
                                        key: dropped.conv_key.clone(),
                                        rid: dropped.rid,
                                        end_ms: crate::convlog::now_unix_millis(),
                                        status: Some(503),
                                        resp_bytes: None,
                                        backend: None,
                                        outcome: "timeout".into(),
                                        prompt_tokens: None,
                                        completion_tokens: None,
                                        waste_secs: None,
                                        first_token: None,
                                        redacted: dropped.redact_text,
                                    },
                                )));
                                state.log_event(LogEvent {
                                    at: std::time::SystemTime::now(),
                                    dir: "OUT",
                                    user: user_id.clone(),
                                    model: dropped.requested_model.clone(),
                                    backend: None,
                                    info: log_info,
                                    content: None,
                                    rid: Some(dropped.rid),
                                    session: dropped.session_key.as_ref().map(SessionKey::tag),
                                    redacted: false,
                                });
                                let responder = dropped.responder;
                                tokio::spawn(async move {
                                    let body =
                                        serde_json::json!({ "error": error_msg }).to_string();
                                    let mut headers = HeaderMap::new();
                                    headers.insert(
                                        axum::http::header::CONTENT_TYPE,
                                        axum::http::HeaderValue::from_static("application/json"),
                                    );
                                    let _ = responder
                                        .send(ResponsePart::Status(
                                            StatusCode::SERVICE_UNAVAILABLE,
                                            headers,
                                        ))
                                        .await;
                                    let _ = responder
                                        .send(ResponsePart::Chunk(Bytes::from(body)))
                                        .await;
                                });
                                continue 'users;
                            }

                            if !task_ref.stuck_warned {
                                let msg_prefix = if satisfiable {
                                    match &pin {
                                        // Satisfiable: some pinned backend may still serve
                                        // the request, so there is no 503 to promise — we
                                        // are merely waiting for it.
                                        Some(pins) => format!(
                                            "model '{}' is pinned to backend(s) {} which are not currently eligible; waiting for a pinned backend to become eligible",
                                            task_ref.requested_model.as_deref().unwrap_or("-"),
                                            pins.join(", ")
                                        ),
                                        None => "No backend free".to_string(),
                                    }
                                } else {
                                    match &pin {
                                        Some(pins) => format!(
                                            "no backend can serve model '{}' (pinned to: {}); will fail with 503 after {}s",
                                            task_ref.requested_model.as_deref().unwrap_or("-"),
                                            pins.join(", "),
                                            state.stuck_timeout().as_secs()
                                        ),
                                        None => format!(
                                            "No backend can serve; will fail with 503 after {}s",
                                            state.stuck_timeout().as_secs()
                                        ),
                                    }
                                };
                                warn!(
                                    "{} for {} {} (model: {}, family: {:?}) for user {}",
                                    msg_prefix,
                                    task_ref.method,
                                    task_ref.path,
                                    task_ref.requested_model.as_deref().unwrap_or("-"),
                                    route_families,
                                    user_id
                                );
                                if let Some(task_mut) =
                                    queues.get_mut(user_id).and_then(|q| q.get_mut(pos))
                                {
                                    task_mut.stuck_warned = true;
                                }
                            }
                            continue;
                        }

                        // The low-session gate (see [`LowSession`]): an
                        // admitted session runs on its backend only; a new one
                        // only where the backend is quiet; an evicted one not
                        // at all until its cooldown has passed.
                        let low_session = (task_prio <= Priority::Low && !metadata)
                            .then_some(pending_session_key.as_ref())
                            .flatten();
                        let mut low_admits = false;
                        let eligible_indices = match low_session {
                            None => eligible_indices,
                            Some(k) => {
                                let now = std::time::Instant::now();
                                let mut low = state.low_sessions.lock_or_recover();
                                let verdict = low_admission(&low, k, now);
                                let allowed: Vec<usize> = match &verdict {
                                    LowAdmission::Admitted(url)
                                        if backends.iter().any(|b| b.is_online && &b.url == url) =>
                                    {
                                        eligible_indices
                                            .iter()
                                            .copied()
                                            .filter(|&i| {
                                                backends[i].url == *url
                                                    || lease_occ.contains_key(&backends[i].url)
                                            })
                                            .collect()
                                    }
                                    // A fair-mode park never bars a lease
                                    // engine: that engine admits low on its
                                    // own load rule.
                                    LowAdmission::Parked => eligible_indices
                                        .iter()
                                        .copied()
                                        .filter(|&i| lease_occ.contains_key(&backends[i].url))
                                        .collect(),
                                    // Not admitted (or its backend is gone):
                                    // the gate decides, backend by backend —
                                    // and only for fair backends.
                                    _ => {
                                        low_admits = true;
                                        eligible_indices
                                            .iter()
                                            .copied()
                                            .filter(|&i| {
                                                let b = &backends[i];
                                                if lease_occ.contains_key(&b.url) {
                                                    return true;
                                                }
                                                let (held, _) =
                                                    held_for_others(&holds, &b.url, None, None);
                                                low_gate_open(
                                                    state.as_ref(),
                                                    &b.url,
                                                    b.active_requests + held,
                                                )
                                            })
                                            .collect()
                                    }
                                };
                                if allowed.is_empty() {
                                    // Count a parked session once, not once
                                    // per selection round.
                                    if low_admits
                                        && !matches!(low.get(k), Some(LowSession::Waiting { .. }))
                                    {
                                        low.insert(k.clone(), LowSession::Waiting { since: now });
                                        state.metrics.inc(
                                            &crate::metrics::LOW_SESSIONS,
                                            &["denied"],
                                            1.0,
                                        );
                                    }
                                    continue;
                                }
                                allowed
                            }
                        };

                        let task = queues.get_mut(user_id).unwrap().remove(pos).unwrap();
                        // Observe this follow-up's client turnaround to adapt
                        // the session's reservation window and chain (see
                        // [`note_follow_up`]); its slot hold, if any, is
                        // released — it is taking a slot now.
                        if let Some(key) = task.session_key.as_ref()
                            && note_follow_up(state.as_ref(), key, task.queued_at)
                        {
                            state
                                .metrics
                                .inc(&crate::metrics::CACHE_SCHEDULING, &["hold_used"], 1.0);
                        }
                        // Large first prompts that this dispatch went ahead
                        // of spend one yield each (see `defer_new_big`), so
                        // their wait stays bounded.
                        {
                            let conv_cache = state.conv_cache.lock_or_recover();
                            let mut deferred = 0u32;
                            // The front task of a held-back user is charged
                            // by the `cold_hold` accounting below already.
                            let cold_charged = !cold_users.is_empty() && !cold_users.contains(user_id);
                            for (u, q) in queues.iter_mut() {
                                let front = (cold_charged && cold_users.contains(u))
                                    .then(|| next_pos(q))
                                    .flatten();
                                for (i, t) in q.iter_mut().enumerate() {
                                    if Some(i) != front
                                        && t.queued_at <= task.queued_at
                                        && defer_new_big(t, &conv_cache)
                                    {
                                        t.cache_passes = t.cache_passes.saturating_add(1);
                                        deferred += 1;
                                    }
                                }
                            }
                            if deferred > 0 {
                                state.metrics.inc(
                                    &crate::metrics::CACHE_SCHEDULING,
                                    &["new_deferred"],
                                    deferred as f64,
                                );
                            }
                        }
                        // A cache-hot turn went ahead of the held
                        // conversations: charge each of them a yield, so
                        // being held back stays bounded (see `cold_hold`).
                        if !cold_users.is_empty() && !cold_users.contains(user_id) {
                            for cu in &cold_users {
                                if let Some(q) = queues.get_mut(cu)
                                    && let Some(p) = next_pos(q)
                                {
                                    q[p].cache_passes = q[p].cache_passes.saturating_add(1);
                                }
                            }
                        }
                        release_queued_bytes(&state, task.body.len() as u64);
                        // Charge the user for the work now, not on success:
                        // a request that fails or is abandoned still consumed
                        // a backend, and must not buy priority for the next.
                        {
                            let now = std::time::Instant::now();
                            state
                                .fair_share
                                .lock_or_recover()
                                .entry(user_id.clone())
                                .or_insert_with(|| FairShare::new(now))
                                .charge(now);
                        }

                        // Round-Robin among eligible backends with min
                        // connections. A lease engine's occupancy is its lease
                        // queue, not `active_requests` (design D1).
                        let occ_at = |i: usize| -> usize {
                            backends[i].active_requests
                                + lease_occ.get(&backends[i].url).copied().unwrap_or(0)
                        };
                        let min_conns = eligible_indices
                            .iter()
                            .map(|&i| occ_at(i))
                            .min()
                            .unwrap();
                        // Sticky routing: keep a conversation on the backend that
                        // served its previous turn when that backend can take it
                        // at reasonable load. See [`pick_sticky_backend`].
                        let sticky = pending_session_key.as_ref().and_then(|key| {
                            pick_sticky_backend(
                                state.as_ref(),
                                key,
                                &eligible_indices,
                                &backends,
                                min_conns,
                                task_prio == Priority::Top,
                                &occ_at,
                            )
                        });
                        let mut candidates_backends: Vec<usize> = eligible_indices
                            .iter()
                            .cloned()
                            .filter(|&i| occ_at(i) == min_conns)
                            .collect();
                        // Among equals, keep away from a backend busy with a
                        // review: it would share the GPU with it.
                        if candidates_backends.iter().any(|&i| !backends[i].review_running) {
                            candidates_backends.retain(|&i| !backends[i].review_running);
                        }
                        let candidate_pos = candidates_backends
                            .iter()
                            .position(|&i| i > last_idx)
                            .unwrap_or(0);
                        let selected_backend_idx =
                            sticky.unwrap_or(candidates_backends[candidate_pos]);

                        last_idx = selected_backend_idx;
                        state
                            .last_backend_idx
                            .store(last_idx, std::sync::atomic::Ordering::Relaxed);
                        if !metadata {
                            let bs = &mut backends[selected_backend_idx];
                            bs.last_user_ms = crate::tenants::now_ms();
                            bs.current_model = task.requested_model.clone();
                            // A request queued on the lease path does not own
                            // a backend yet: the lease hold charges capacity
                            // when the grant opens (design D1). Fair backends
                            // pay at selection, as always.
                            if !lease_occ.contains_key(&bs.url) {
                                bs.active_requests += 1;
                                if let Some(ref m) = task.requested_model {
                                    let k = model_concurrency_key(m);
                                    *bs.active_by_model.entry(k).or_insert(0) += 1;
                                }
                                let busy =
                                    bs.active_requests + holds_on(state.as_ref(), &bs.url);
                                note_backend_load(state.as_ref(), &bs.url, busy);
                            }
                        }
                        if let Some(k) = task.session_key.as_ref().filter(|_| low_session.is_some()) {
                            state.low_sessions.lock_or_recover().insert(
                                k.clone(),
                                LowSession::Admitted {
                                    backend_url: backends[selected_backend_idx].url.clone(),
                                    last_seen: std::time::Instant::now(),
                                },
                            );
                            if low_admits {
                                info!(
                                    "admitted low session {} on {}",
                                    k.tag(),
                                    backends[selected_backend_idx].url
                                );
                                state.metrics.inc(&crate::metrics::LOW_SESSIONS, &["admitted"], 1.0);
                            }
                        }

                        selection = Some((
                            user_id.clone(),
                            task,
                            selected_backend_idx,
                            backends[selected_backend_idx].url.clone(),
                            backends[selected_backend_idx].token.clone(),
                            backends[selected_backend_idx].redact_log,
                            metadata,
                        ));
                        if let Some(key) = pending_session_key {
                            record_affinity(
                                state.as_ref(),
                                &key,
                                &backends[selected_backend_idx].url,
                            );
                        }
                        break 'users;
                    }
                }

                selection
            }
        };

        match selection_opt {
            Some((user_id, task, backend_idx, backend_url, backend_token, backend_redact, metadata)) => {
                // A cache-cold user waited while this cache-hot dispatch ran
                // ahead of it (see `cold_hold`); its release is the same wait
                // visible as queue time in the activity view.
                if cold_present && first_hot_user.as_deref() == Some(user_id.as_str()) {
                    state
                        .metrics
                        .inc(&crate::metrics::CACHE_SCHEDULING, &["held_back"], 1.0);
                }
                if first_reserved_user.as_deref() == Some(user_id.as_str()) {
                    state
                        .metrics
                        .inc(&crate::metrics::CACHE_SCHEDULING, &["reserved_first"], 1.0);
                }
                let state_clone = state.clone();
                let client_clone = client.clone();
                let url = format!("{}{}", backend_url, task.path);

                tokio::spawn(async move {
                    // A fallback rewrite keeps the client's name in the labels
                    // and the log rows; the task routes under the served name.
                    let log_model = task.asked_model.clone().or_else(|| task.requested_model.clone());
                    let route_families = families_for_route(&task.method, &task.path);
                    // Metric labels, fixed for the request's lifetime.
                    let m_model = state_clone
                        .model_label(task.asked_model.as_deref().or(task.requested_model.as_deref()));
                    let m_endpoint = route_template(&task.path);
                    let m_backend = crate::metrics::backend_label(&backend_url);
                    let m_key = task.key_label.clone();
                    let metrics = &state_clone.metrics;
                    // Tokens go to the per-request counter and, for requests
                    // sent with a tenant key, the per-key one.
                    let count_tokens = |kind: &str, n: u64| {
                        metrics.inc(
                            &crate::metrics::TOKENS,
                            &[&user_id, &m_model, &m_backend, kind],
                            n as f64,
                        );
                        if let Some(key) = &m_key {
                            metrics.inc(&crate::metrics::KEY_TOKENS, &[&user_id, key, kind], n as f64);
                        }
                    };
                    let queue_wait = task.queued_at.elapsed().as_secs_f64();
                    let session_tag = task.session_key.as_ref().map(SessionKey::tag);
                    let session_label = task.session_label.clone();
                    let prio = task.priority.as_str();
                    let rid = task.rid;
                    // The turn's timeline, stamped as each stage really happens
                    // (never reconstructed from durations afterwards).
                    let conv_key = task.conv_key.clone();
                    let tools = task.tools.clone();
                    let session_key = task.session_key.clone();
                    let kind = task.kind;
                    let comp_link = task.link.clone();
                    let queue_ms = task.queue_ms;
                    let dispatch_ms = crate::convlog::now_unix_millis();
                    state_clone.convlog.note(crate::convlog::Note::Stage {
                        key: conv_key.clone(),
                        rid,
                        queue: Some(queue_ms),
                        dispatch: Some(dispatch_ms),
                        first_token: None,
                    });
                    // Written by the stream loop, read by `outcome` below: an
                    // atomic (0 = never measured) because both need it and this
                    // future has to stay `Send`.
                    let first_token_ms = std::sync::atomic::AtomicU64::new(0);
                    let first_token_ms_at = || match first_token_ms
                        .load(std::sync::atomic::Ordering::Relaxed)
                    {
                        0 => None,
                        ms => Some(ms),
                    };
                    // Either side can switch body text off: the tenant/key that
                    // sent it, or the backend serving it (a backend cannot reach
                    // back into the IN record, already written at arrival).
                    let redact = task.redact_text || backend_redact;
                    // Counted for Prometheus and kept for the Overview.
                    // `reported` says whether the backend actually reported
                    // token figures: without them the Timing fields carry
                    // byte-based estimates, and an estimate must never be
                    // written into a file that outlives the process.
                    let outcome = |o: &'static str, timing: crate::stats::Timing, reported: bool| {
                        metrics.inc(
                            &crate::metrics::REQUESTS,
                            &[&user_id, &m_model, m_endpoint, o],
                            1.0,
                        );
                        // The durable token ledger counts exact figures only;
                        // refused, failed or unreported responses add nothing.
                        if reported {
                            state_clone.usage.record(
                                crate::stats::now_ms(),
                                &user_id,
                                &crate::stats::key_or_none(&m_key),
                                &m_model,
                                &m_backend,
                                crate::usage::counts_from(&timing),
                            );
                        }
                        state_clone.stats.record(crate::stats::Finished {
                            at_ms: crate::stats::now_ms(),
                            tenant: user_id.clone(),
                            key: crate::stats::key_or_none(&m_key),
                            model: m_model.clone(),
                            backend: Some(m_backend.clone()),
                            outcome: o,
                            session: session_tag.clone(),
                            session_label: session_label.clone(),
                            priority: prio,
                            rid: Some(rid),
                            queue_wait: Some(queue_wait),
                            tools: tools.clone(),
                            session_key: session_key.clone(),
                            kind,
                            link: comp_link.clone(),
                            stage: crate::convlog::StageMs {
                                queue: Some(queue_ms),
                                dispatch: Some(dispatch_ms),
                                first_token: first_token_ms_at(),
                                end: Some(crate::convlog::now_unix_millis()),
                            },
                            timing,
                        });
                    };
                    metrics.observe(&crate::metrics::QUEUE_WAIT, &[&user_id, &m_model], queue_wait);
                    // Updated when the response ends; start them at zero so a
                    // long request's tokens are not lost (see `Metrics::touch`).
                    for kind in ["prompt", "completion"] {
                        metrics.touch(&crate::metrics::TOKENS, &[&user_id, &m_model, &m_backend, kind]);
                        if let Some(key) = &m_key {
                            metrics.touch(&crate::metrics::KEY_TOKENS, &[&user_id, key, kind]);
                        }
                    }
                    metrics.touch(&crate::metrics::RESPONSE_BYTES, &[&user_id, &m_model, &m_backend]);
                    metrics.touch_histogram(&crate::metrics::TTFB, &[&m_model, &m_backend]);
                    metrics.touch_histogram(&crate::metrics::TTFT, &[&user_id, &m_model, &m_backend]);
                    metrics.touch_histogram(&crate::metrics::GEN_SPEED, &[&m_model, &m_backend]);
                    for def in [
                        &crate::metrics::GEN_SECONDS,
                        &crate::metrics::GEN_TOKENS,
                        &crate::metrics::PROMPT_SECONDS,
                        &crate::metrics::PROMPT_EVAL_TOKENS,
                    ] {
                        metrics.touch(def, &[&user_id, &m_model, &m_backend]);
                    }
                    metrics.touch_histogram(&crate::metrics::DURATION, &[&m_model, &m_backend]);
                    let log_out = |info: String,
                                   backend: Option<String>,
                                   content: Option<Arc<String>>| {
                        state_clone.log_event(LogEvent {
                            at: std::time::SystemTime::now(),
                            dir: "OUT",
                            user: user_id.clone(),
                            model: log_model.clone(),
                            backend,
                            info,
                            content,
                            rid: Some(rid),
                            session: session_tag.clone(),
                            redacted: redact,
                        });
                    };

                    // Set only when a response was delivered to the client in
                    // full; `processed_count` used to be bumped on every exit
                    // path, so the dashboard counted blocked, abandoned and errored
                    // requests as throughput.
                    let mut delivered = false;

                    // Lease mode (task 2.5): when the selected backend runs on
                    // the scheduler, this request waits for its slot there —
                    // harness hold, keepalives, give-up answers and lease
                    // events all drive the registry seam. A fair-mode backend
                    // has no runtime here and the block below never runs.
                    let lease_rt = state_clone.scheduler.get(&backend_url);
                    let lease_engine = lease_rt.is_some();
                    let mut lease_early = false;
                    // A lease request is charged only when its grant opens;
                    // until then it owns no backend (design D1).
                    let mut lease_charged = false;
                    let mut lease_answered = false;
                    let mut lease_session: Option<String> = None;
                    if let Some(rt) = &lease_rt {
                        let sess = session_tag
                            .clone()
                            .unwrap_or_else(|| format!("anon-{rid}"));
                        let prev = state_clone.scheduler.prev_state(&backend_url, &sess);
                        let body_tool = last_message_is_tool_result(&task.body);
                        let run_start = crate::scheduler::engine::is_run_start_with_body(
                            prev,
                            body_tool,
                        );
                        // The body is authoritative both ways; when it
                        // disagrees with the session state, say so.
                        if body_tool.is_some()
                            && run_start
                                != crate::scheduler::engine::is_run_start(prev)
                        {
                            debug!(
                                session = %sess,
                                ?prev,
                                ?body_tool,
                                "run-start cross-check: the last message role overrides the session state"
                            );
                        }
                        let run_id = if run_start {
                            use std::hash::{Hash, Hasher};
                            let mut h = std::collections::hash_map::DefaultHasher::new();
                            task.body.hash(&mut h);
                            format!("{:016x}", h.finish())
                        } else {
                            String::new()
                        };
                        match lease_queue_hold(
                            &state_clone, rt, &backend_url, &task, &sess, &run_id, run_start,
                            user_id.as_str(),
                        )
                            .await
                        {
                            LeaseHold::Granted { early } => {
                                lease_early = early;
                                // The lease opened: the request now occupies
                                // the backend, so capacity and the load signal
                                // are charged here — not at selection.
                                lease_charged = true;
                                if !metadata {
                                    let busy = {
                                        let mut bs =
                                            state_clone.backends.lock_or_recover();
                                        match bs.iter_mut().find(|b| b.url == backend_url) {
                                            Some(b) => {
                                                b.active_requests += 1;
                                                if let Some(ref m) = task.requested_model {
                                                    let k = model_concurrency_key(m);
                                                    *b.active_by_model.entry(k).or_insert(0) += 1;
                                                }
                                                b.active_requests
                                                    + holds_on(&state_clone, &b.url)
                                            }
                                            None => 0,
                                        }
                                    };
                                    if busy > 0 {
                                        note_backend_load(&state_clone, &backend_url, busy);
                                    }
                                }
                                // Design D6: the session now leases a slot
                                // here — pin its turns to this engine while
                                // the engine is online (sticky lag no longer
                                // moves it).
                                if let Some(key) = task.session_key.as_ref() {
                                    pin_engine(&state_clone, key, &backend_url);
                                }
                            }
                            LeaseHold::Answered => lease_answered = true,
                            LeaseHold::Gone => lease_answered = true,
                        }
                        // The lease session id the pump reports events for.
                        lease_session = Some(sess);
                    }

                    let is_blocked = {
                        let user_ips = state_clone.user_ips.lock_or_recover();
                        let blocked_ips = state_clone.blocked_ips.lock_or_recover();
                        let blocked_users = state_clone.blocked_users.lock_or_recover();
                        blocked_users.contains(&user_id)
                            || user_ips
                                .get(&user_id)
                                .map(|ip| blocked_ips.contains(ip))
                                .unwrap_or(false)
                    } || state_clone.tenants.lock_or_recover().is_disabled(&user_id);

                    if is_blocked || task.responder.is_closed() {
                        let mut dropped = state_clone.dropped_counts.lock_or_recover();
                        *dropped.entry(user_id.clone()).or_insert(0) += 1;
                        log_out("dropped (blocked)".into(), Some(backend_url.clone()), None);
                        outcome("blocked", Default::default(), false);
                        if let Some(sess) = lease_session.as_deref() {
                            state_clone.scheduler.note_disconnect(&backend_url, sess);
                        }
                    } else if lease_answered {
                        // The lease hold already answered the client (a queue
                        // give-up) or the client was gone; nothing goes
                        // upstream, and the round is closed with this label.
                        outcome("queue_give_up", Default::default(), false);
                        log_out(
                            "queue hold ended (answered)".into(),
                            Some(backend_url.clone()),
                            None,
                        );
                    } else {
                        {
                            let mut processing = state_clone.processing_counts.lock_or_recover();
                            *processing.entry(user_id.clone()).or_insert(0) += 1;
                        }

                        // Response size + bounded content prefix for the
                        // request log (appends stop at log_content_limit, but
                        // total_bytes keeps counting).
                        let mut total_bytes: u64 = 0;
                        let mut content_acc: Vec<u8> = Vec::new();
                        // The reply half of a **redacted** turn, for the audit
                        // alone. When text is not stored `content_acc` stays
                        // empty, so the judge was handed empty bytes: the
                        // reply-scoped rules (the transfer, the credential path,
                        // the sandbox push) never read a word of a redacted turn,
                        // and neither did the guard. `scan_redacted` promises
                        // in-memory judging, so the audit gets its own copy of
                        // the same bounded bytes — the same
                        // `log_content_limit`, never written anywhere, freed when
                        // the job is judged. A reply nobody read is a reply no
                        // rule can flag.
                        let mut audit_acc: Vec<u8> = Vec::new();
                        // The end of the body, where token usage is reported.
                        let mut tail: Vec<u8> = Vec::new();
                        let started = std::time::Instant::now();
                        // `task.method`/`task.path` are moved into the request
                        // builder below; capture strings for log records.
                        let method_str = task.method.to_string();
                        let path_str = task.path.clone();

                        // Shown as running until this block ends, on any path.
                        // The real prompt count arrives with the response usage;
                        // this rough estimate is what capacity can size by now.
                        let est_prompt_tokens = (task.body.len() / 4) as u64;
                        // The asked-for output bound travels to the lease
                        // scheduler at completion: capture it before the
                        // body moves into the upstream request.
                        let max_tokens_bound = request_max_tokens(&task.body);
                        // The audit gets this round once it is over. Cloning the
                        // body is a refcount bump (it goes to the backend whole);
                        // judging it happens later, off this task.
                        let audit_body = task.body.clone();
                        let run = state_clone.runs.start(
                            &user_id,
                            m_key.as_deref().unwrap_or("none"),
                            &m_model,
                            &m_backend,
                            queue_wait,
                            est_prompt_tokens,
                            session_tag.as_deref(),
                            session_label.clone(),
                            prio,
                            rid,
                            dispatch_ms,
                        );
                        // Completion tokens already counted from the stream.
                        let mut live_tokens: u64 = 0;

                        // Attach this backend's configured auth token unless the
                        // client already presented its own credentials.
                        let mut headers = task.headers.clone();
                        attach_backend_token(&mut headers, backend_token.as_deref());

                        let res_fut = client_clone
                            .request(task.method, &url)
                            .timeout(std::time::Duration::from_secs(
                                state_clone.timeout.load(std::sync::atomic::Ordering::Relaxed),
                            ))
                            .headers(headers)
                            .body(task.body)
                            .send();

                        match res_fut.await {
                            Ok(response) => {
                                let status = response.status();
                                // The upstream answered: this turn produced.
                                // The stale-run safety net stands down.
                                if let Some(sess) = lease_session.as_deref() {
                                    state_clone.scheduler.note_run_live(&backend_url, sess);
                                }
                                let mut headers = response.headers().clone();
                                headers.remove(axum::http::header::TRANSFER_ENCODING);
                                headers.remove(axum::http::header::CONTENT_LENGTH);
                                let resp_content_type = headers
                                    .get(axum::http::header::CONTENT_TYPE)
                                    .and_then(|v| v.to_str().ok())
                                    .map(str::to_string);

                                let head_ok = lease_early
                                    || task
                                        .responder
                                        .send(ResponsePart::Status(status, headers))
                                        .await
                                        .is_ok();
                                if head_ok {
                                    let mut stream = response.bytes_stream();
                                    let mut client_disconnected = false;
                                    // Keep a short prefix of the first body chunk so we can
                                    // tell "endpoint rejected" error bodies apart from normal
                                    // application errors (learning hook below).
                                    let mut first_prefix: Option<String> = None;
                                    // Streams (SSE / NDJSON) show their first token as it
                                    // is generated; a plain JSON body arrives all at once.
                                    let streaming = resp_content_type.as_deref().is_some_and(|c| {
                                        c.starts_with("text/event-stream") || c.contains("ndjson")
                                    });
                                    let mut first_token: Option<std::time::Instant> = None;
                                    // Lease mode: whether this turn may still
                                    // hold the prefill gate.
                                    let mut prefilling = lease_session.is_some() && streaming;
                                    while let Some(chunk_res) = stream.next().await {
                                        match chunk_res {
                                            Ok(chunk) => {
                                                if first_prefix.is_none() {
                                                    metrics.observe(
                                                        &crate::metrics::TTFB,
                                                        &[&m_model, &m_backend],
                                                        started.elapsed().as_secs_f64(),
                                                    );
                                                    run.update(|r| {
                                                        r.first_byte = Some(std::time::Instant::now())
                                                    });
                                                    let n = chunk.len().min(512);
                                                    first_prefix = Some(
                                                        String::from_utf8_lossy(&chunk[..n])
                                                            .into_owned(),
                                                    );
                                                }
                                                let n = chunk.len();
                                                total_bytes += n as u64;
                                                crate::metrics::push_tail(&mut tail, &chunk);
                                                // Count generated tokens as they stream, so
                                                // runs in progress show up live.
                                                let est = crate::metrics::estimate_stream_tokens(&chunk);
                                                if est > 0 && streaming && first_token.is_none() {
                                                    let now = std::time::Instant::now();
                                                    first_token = Some(now);
                                                    first_token_ms.store(
                                                        crate::convlog::now_unix_millis(),
                                                        std::sync::atomic::Ordering::Relaxed,
                                                    );
                                                    metrics.observe(
                                                        &crate::metrics::TTFT,
                                                        &[&user_id, &m_model, &m_backend],
                                                        (now - started).as_secs_f64(),
                                                    );
                                                    run.update(|r| r.first_token = Some(now));
                                                }
                                                // The first output of any kind —
                                                // a tool call counts as much as
                                                // text — ends the prefill: free
                                                // the gate. A whole (non-stream)
                                                // answer frees it at turn end.
                                                if prefilling
                                                    && crate::metrics::is_generated_output(&chunk)
                                                    && let Some(sess) = lease_session.as_deref()
                                                {
                                                    prefilling = false;
                                                    state_clone
                                                        .scheduler
                                                        .note_prefill_done(&backend_url, sess);
                                                }
                                                if est > 0 {
                                                    live_tokens += est;
                                                    count_tokens("completion", est);
                                                    run.update(|r| r.tokens += est);
                                                }
                                                if !redact
                                                    && content_acc.len() < state_clone.log_content_limit.load(std::sync::atomic::Ordering::Relaxed)
                                                {
                                                    let room = state_clone.log_content_limit.load(std::sync::atomic::Ordering::Relaxed)
                                                        - content_acc.len();
                                                    content_acc
                                                        .extend_from_slice(&chunk[..n.min(room)]);
                                                }
                                                // The audit's own copy, for the
                                                // turns the log keeps no text of
                                                // (see `audit_acc`). Bounded
                                                // exactly like the log's buffer,
                                                // held in memory only, and only
                                                // filled while the audit says it
                                                // will judge redacted traffic:
                                                // what `strip_text` drops in
                                                // `judge` is what keeps it out of
                                                // the record.
                                                if redact
                                                    && state_clone.audit.wants_redacted()
                                                    && audit_acc.len() < state_clone.log_content_limit.load(std::sync::atomic::Ordering::Relaxed)
                                                {
                                                    let room = state_clone.log_content_limit.load(std::sync::atomic::Ordering::Relaxed)
                                                        - audit_acc.len();
                                                    audit_acc
                                                        .extend_from_slice(&chunk[..n.min(room)]);
                                                }
                                                if task
                                                    .responder
                                                    .send(ResponsePart::Chunk(chunk))
                                                    .await
                                                    .is_err()
                                                {
                                                    client_disconnected = true;
                                                    break;
                                                }
                                            }
                                            Err(_) => break,
                                        }
                                    }

                                    // Learn from the response: endpoint rejections (405 /
                                    // "Unexpected endpoint or method") mark this backend as
                                    // incompatible with the request's API family after two
                                    // strikes; any other response clears that memory.
                                    let prefix = first_prefix.unwrap_or_default();
                                    apply_family_learning(
                                        &state_clone,
                                        backend_idx,
                                        route_families,
                                        is_endpoint_rejection(status, &prefix),
                                    );

                                    metrics.inc(
                                        &crate::metrics::BACKEND_RESPONSES,
                                        &[&user_id, &m_model, &m_backend, status.as_str()],
                                        1.0,
                                    );
                                    metrics.inc(
                                        &crate::metrics::RESPONSE_BYTES,
                                        &[&user_id, &m_model, &m_backend],
                                        total_bytes as f64,
                                    );
                                    metrics.observe(
                                        &crate::metrics::DURATION,
                                        &[&m_model, &m_backend],
                                        started.elapsed().as_secs_f64(),
                                    );
                                    // The exact usage replaces the stream estimate: only
                                    // the difference is added (a counter cannot go down).
                                    let usage = crate::metrics::parse_usage(&tail);
                                    // Time this turn lost re-prefilling context
                                    // this backend already had (see
                                    // `estimate_cache_waste`). Read before the
                                    // entry below overwrites it.
                                    let served = status.is_success() && !client_disconnected;
                                    // A compaction shares no prefix with the thread it
                                    // summarizes — its body starts with its own
                                    // summarization prompt — so its cold prefill is
                                    // neither a cache loss nor cache state: charging it
                                    // would blame the thread's backend for evicting
                                    // context the summary never re-fed, and recording it
                                    // would overwrite what that thread's next turn may
                                    // still expect from its own prefix.
                                    let cache_watched =
                                        served && task.kind != Some(classify::KIND_COMPACTION);
                                    let prior = cache_watched
                                        .then_some(task.session_key.as_ref())
                                        .flatten()
                                        .and_then(|k| conv_cache_prior(&state_clone, k, &backend_url));
                                    let waste_secs = cache_watched
                                        .then(|| {
                                            let u = usage?;
                                            let ps = u.prompt_secs?;
                                            if u.prompt == 0 || prior.is_none() {
                                                return None;
                                            }
                                            estimate_cache_waste(u.prompt, ps, prior.as_ref())
                                        })
                                        .flatten();
                                    if let Some(w) = waste_secs.filter(|w| *w > 0.0) {
                                        metrics.inc(
                                            &crate::metrics::CACHE_WASTE_SECONDS,
                                            &[&user_id, &m_model, &m_backend],
                                            w,
                                        );
                                        metrics.inc(&crate::metrics::CACHE_WASTE_EVENTS, &[&m_backend], 1.0);
                                    }
                                    // How much of a served conversation's
                                    // prompt the backend skipped from its KV
                                    // cache — the scheduler's view of who is
                                    // cache-hot where (see `cold_hold`).
                                    if status.is_success()
                                        && !client_disconnected
                                        && let Some(key) = task.session_key.as_ref()
                                    {
                                        if task.priority <= Priority::Low {
                                            // A low session gets no reservation
                                            // and no hold: its slot is free the
                                            // moment the answer ends. It only
                                            // keeps its admission alive.
                                            if let Some(LowSession::Admitted { last_seen, .. }) =
                                                state_clone.low_sessions.lock_or_recover().get_mut(key)
                                            {
                                                *last_seen = std::time::Instant::now();
                                            }
                                        } else {
                                            // The follow-up (the client's next
                                            // tool call) keeps queue priority
                                            // and, when worth it, this very
                                            // slot (see `SlotHold`) — placed
                                            // before the slot is released below,
                                            // so no other session can slip in.
                                            let prompt = usage
                                                .map(|u| u.prompt)
                                                .filter(|&p| p > 0)
                                                .unwrap_or(est_prompt_tokens);
                                            let hold = (!metadata
                                                && hold_worthwhile(
                                                    task.priority,
                                                    prompt,
                                                    crate::metrics::parse_finish(&tail),
                                                ))
                                            .then(|| {
                                                (
                                                    backend_url.clone(),
                                                    task.requested_model
                                                        .as_deref()
                                                        .map(model_concurrency_key),
                                                )
                                            });
                                            if reserve_slot(&state_clone, key, hold) {
                                                metrics.inc(
                                                    &crate::metrics::CACHE_SCHEDULING,
                                                    &["slot_held"],
                                                    1.0,
                                                );
                                            }
                                        }
                                        if cache_watched
                                            && let Some(hit) =
                                                usage.and_then(|u| cache_hit_pct(u.prompt, u.prompt_eval))
                                        {
                                            // What the next turn must re-feed
                                            // if the cache keeps nothing of
                                            // this one: what was evaluated
                                            // plus what was decoded.
                                            let inc = usage
                                                .and_then(|u| u.prompt_eval)
                                                .map(|pe| pe.saturating_add(usage.map_or(0, |u| u.completion)));
                                            record_conv_cache(
                                                &state_clone, key, &backend_url, hit, inc,
                                                waste_secs.unwrap_or(0.0),
                                            );
                                        }
                                    }
                                    if let Some(u) = usage {
                                        count_tokens("prompt", u.prompt);
                                        count_tokens(
                                            "completion",
                                            u.completion.saturating_sub(live_tokens),
                                        );
                                    }
                                    let mut timing = crate::stats::Timing {
                                        status: Some(status.as_u16()),
                                        duration: Some(started.elapsed().as_secs_f64()),
                                        ttft: first_token.map(|t| (t - started).as_secs_f64()),
                                        prompt_tokens: usage.map_or(0, |u| u.prompt),
                                        completion_tokens: usage.map_or(live_tokens, |u| u.completion),
                                        waste_secs,
                                        ..Default::default()
                                    };
                                    if status.is_success() && !client_disconnected {
                                        record_speed(
                                            metrics,
                                            [&user_id, &m_model, &m_backend],
                                            usage,
                                            first_token,
                                            live_tokens,
                                            &mut timing,
                                        );
                                    }
                                    let prompt_tokens = timing.prompt_tokens;
                                    let completion_tokens = timing.completion_tokens;
                                    // Lease events at the turn boundary
                                    // (task 2.5): the first token already
                                    // freed the prefill gate; now the lease
                                    // learns how the turn ended.
                                    if let Some(sess) = lease_session.as_deref() {
                                        if status.is_success() && !client_disconnected {
                                            // Waste accounting feed (task 9.1):
                                            // the engine's own usage — cached
                                            // hit `prompt − prompt_eval` where
                                            // reported — plus prefill seconds
                                            // and this turn's decode rate.
                                            let cached = usage
                                                .and_then(|u| u.prompt_eval.map(|pe| u.prompt.saturating_sub(pe)));
                                            let gen_tokens =
                                                usage.map_or(live_tokens, |u| u.completion);
                                            let gen_secs = usage
                                                .and_then(|u| u.gen_secs)
                                                .filter(|g| *g > 0.0);
                                            state_clone.scheduler.note_completion(
                                                &backend_url,
                                                sess,
                                                usage.map_or(0, |u| u.prompt),
                                                cached,
                                                usage.and_then(|u| u.prompt_secs),
                                                gen_tokens,
                                                gen_secs,
                                                max_tokens_bound,
                                            );
                                        }
                                        if client_disconnected {
                                            state_clone.scheduler.note_disconnect(&backend_url, sess);
                                        } else {
                                            // Design D4: a non-empty tool_calls
                                            // list decides the tool wait; the
                                            // finish reason is the fallback.
                                            let (had_tools, names) =
                                                turn_had_tool_calls(&tail);
                                            let ctx = usage
                                                .map(|u| u.prompt + u.completion)
                                                .unwrap_or(est_prompt_tokens);
                                            let hdr = task
                                                .headers
                                                .get("x-tool-timeout")
                                                .and_then(|v| v.to_str().ok());
                                            let refs: Vec<&str> =
                                                names.iter().map(String::as_str).collect();
                                            state_clone.scheduler.note_turn_end_pred(
                                                &backend_url, sess, had_tools, ctx, hdr, &refs,
                                            );
                                        }
                                    }
                                    let turn_end_ms = crate::convlog::now_unix_millis();
                                    outcome(
                                        if client_disconnected { "tenant_gone" } else { "ok" },
                                        timing,
                                        usage.is_some(),
                                    );

                                    if !client_disconnected {
                                        delivered = true;
                                        let mut counts =
                                            state_clone.processed_counts.lock_or_recover();
                                        *counts.entry(user_id.clone()).or_insert(0) += 1;
                                        drop(counts);
                                        let content_str = (!redact).then(|| {
                                            Arc::new(crate::convlog::truncate_utf8(
                                                &content_acc,
                                                state_clone.log_content_limit.load(std::sync::atomic::Ordering::Relaxed),
                                            ))
                                        });
                                        state_clone.convlog.note(crate::convlog::Note::Resp(
                                            Box::new(crate::convlog::Resp {
                                                key: conv_key.clone(),
                                                rid,
                                                end_ms: turn_end_ms,
                                                first_token: first_token_ms_at(),
                                                status: Some(status.as_u16()),
                                                resp_bytes: Some(total_bytes),
                                                backend: Some(backend_url.clone()),
                                                outcome: "ok".into(),
                                                prompt_tokens: Some(prompt_tokens),
                                                completion_tokens: Some(completion_tokens),
                                                waste_secs,
                                                redacted: redact,
                                            }),
                                        ));
                                        if let Some(text) = content_str.clone() {
                                            state_clone.convlog.note(crate::convlog::Note::RespText {
                                                key: conv_key.clone(),
                                                rid,
                                                bytes: Some(total_bytes),
                                                text,
                                            });
                                        }
                                        log_out(
                                            format!(
                                                "{} {} -> {} resp={}B",
                                                method_str, path_str, status.as_u16(), total_bytes
                                            ),
                                            Some(backend_url.clone()),
                                            content_str,
                                        );
                                    } else {
                                        let mut dropped =
                                            state_clone.dropped_counts.lock_or_recover();
                                        *dropped.entry(user_id.clone()).or_insert(0) += 1;
                                        // The turn is over even though nothing was
                                        // delivered: close it with what is known.
                                        state_clone.convlog.note(crate::convlog::Note::Resp(
                                            Box::new(crate::convlog::Resp {
                                                key: conv_key.clone(),
                                                rid,
                                                end_ms: turn_end_ms,
                                                first_token: first_token_ms_at(),
                                                status: Some(status.as_u16()),
                                                resp_bytes: Some(total_bytes),
                                                backend: Some(backend_url.clone()),
                                                outcome: "tenant_gone".into(),
                                                prompt_tokens: Some(prompt_tokens),
                                                completion_tokens: Some(completion_tokens),
                                                waste_secs,
                                                redacted: redact,
                                            }),
                                        ));
                                        log_out(
                                            "dropped (tenant gone)".into(),
                                            Some(backend_url.clone()),
                                            None,
                                        );
                                    }
                                } else {
                                    // The client vanished before the response
                                    // head: the turn it waited for will never
                                    // reach it — free the lease (resident KV
                                    // kept) instead of holding the slot.
                                    if let Some(sess) = lease_session.as_deref() {
                                        state_clone.scheduler.note_disconnect(&backend_url, sess);
                                    }
                                    outcome("tenant_gone", Default::default(), false);
                                }
                                // Mark-only, and after the fact on purpose: the
                                // client already has its answer. The audit judges
                                // this round — including a redacted one, in memory
                                // — and records what it saw seconds later, never
                                // holding anything up.
                                if state_clone.audit.mode() != crate::audit::Mode::Off {
                                    crate::audit::submit(
                                        &state_clone,
                                        crate::audit::Job {
                                            key: conv_key.clone(),
                                            rid,
                                            redacted: redact,
                                            body: audit_body.clone(),
                                            // Whole, not its head:
                                            // `content_acc` is already bounded by
                                            // `log_content_limit`, and a tool call
                                            // is the last thing a stream carries —
                                            // cutting the raw SSE here threw away
                                            // exactly what the audit needed. The
                                            // clamp happens in `judge`, after the
                                            // reply has been parsed out.
                                            // Whichever buffer holds the
                                            // reply: the log's when text is
                                            // stored, the audit's copy when it
                                            // is not — one of the two is always
                                            // empty, so this is never a third
                                            // copy of the stream.
                                            resp: (total_bytes > 0).then(|| {
                                                Bytes::copy_from_slice(if redact {
                                                    &audit_acc
                                                } else {
                                                    &content_acc
                                                })
                                            }),
                                        },
                                    );
                                }
                            }
                            Err(e) => {
                                let err_msg = Arc::new(format!("upstream error: {}", e));
                                // The upstream call failed before or at stream
                                // start: nothing was produced. This is the
                                // disconnect path — free the lease (resident
                                // KV kept), never hold a dead stream's slot.
                                if let Some(sess) = lease_session.as_deref() {
                                    state_clone.scheduler.note_disconnect(&backend_url, sess);
                                }
                                state_clone.convlog.note(crate::convlog::Note::Resp(Box::new(
                                    crate::convlog::Resp {
                                        key: conv_key.clone(),
                                        rid,
                                        end_ms: crate::convlog::now_unix_millis(),
                                        first_token: None,
                                        status: None,
                                        resp_bytes: Some(total_bytes),
                                        backend: Some(backend_url.clone()),
                                        outcome: "backend_error".into(),
                                        prompt_tokens: None,
                                        completion_tokens: None,
                                        waste_secs: None,
                                        redacted: redact,
                                    },
                                )));
                                if !redact {
                                    state_clone.convlog.note(crate::convlog::Note::RespText {
                                        key: conv_key.clone(),
                                        rid,
                                        bytes: Some(total_bytes),
                                        text: err_msg.clone(),
                                    });
                                }
                                let _ = task.responder.send(ResponsePart::Error(e)).await;
                                let mut dropped = state_clone.dropped_counts.lock_or_recover();
                                *dropped.entry(user_id.clone()).or_insert(0) += 1;
                                log_out(
                                    "dropped (backend error)".into(),
                                    Some(backend_url.clone()),
                                    Some(err_msg),
                                );
                                outcome(
                                    "backend_error",
                                    crate::stats::Timing {
                                        duration: Some(started.elapsed().as_secs_f64()),
                                        ..Default::default()
                                    },
                                    false,
                                );
                            }
                        }

                        {
                            let mut processing = state_clone.processing_counts.lock_or_recover();
                            if let Some(count) = processing.get_mut(&user_id) {
                                *count = count.saturating_sub(1);
                            }
                        }
                    }

                    {
                        let mut backends = state_clone.backends.lock_or_recover();
                        let b = &mut backends[backend_idx];
                        // Metadata reads were never accounted at dispatch, and
                        // a lease-held request that never got its grant never
                        // owned the backend (design D1).
                        if !metadata && (!lease_engine || lease_charged) {
                            // A long request ending starts the review's quiet
                            // window, not the moment it began.
                            b.last_user_ms = crate::tenants::now_ms();
                            b.active_requests = b.active_requests.saturating_sub(1);
                            if let Some(ref m) = task.requested_model {
                                let k = model_concurrency_key(m);
                                if let Some(c) = b.active_by_model.get_mut(&k) {
                                    *c = c.saturating_sub(1);
                                    if *c == 0 {
                                        b.active_by_model.remove(&k);
                                    }
                                }
                            }
                            // Nothing of ours is running here any more, so the
                            // backend has no current model. It used to keep
                            // showing the last model it ever touched.
                            if b.active_requests == 0 {
                                b.current_model = None;
                            }
                            let busy = b.active_requests + holds_on(&state_clone, &b.url);
                            note_backend_load(&state_clone, &b.url, busy);
                        }
                        if delivered {
                            b.processed_count += 1;
                        }
                    }
                    state_clone.backend_freed.notify_one();
                });
            }
            None => {
                // Tick at least once per second so stuck-timeout drops are
                // enforced even when no new events arrive — sooner when a slot
                // hold runs out first, so its slot is handed on at once.
                let tick = next_hold_expiry(&state)
                    .map(|t| t.saturating_duration_since(std::time::Instant::now()))
                    .unwrap_or(std::time::Duration::from_secs(1))
                    .clamp(
                        std::time::Duration::from_millis(5),
                        std::time::Duration::from_secs(1),
                    );
                tokio::select! {
                    _ = state.notify.notified() => {},
                    _ = state.backend_freed.notified() => {},
                    _ = tokio::time::sleep(tick) => {},
                }
            }
        }
    }
}

pub async fn proxy_handler(
    State(state): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    method: Method,
    mut headers: HeaderMap,
    axum::extract::OriginalUri(uri): axum::extract::OriginalUri,
    body: Bytes,
) -> impl IntoResponse {
    // Olla-style paths (`/olla/openai/v1/...`, `/olla/proxy/api/...`) are the
    // plain routes under a prefix, so clients set up for Olla only change port.
    let path = strip_olla_prefix(uri.path()).to_string();
    // The clock starts here: every stage timestamp the log and the Overview
    // print is measured from a moment like this one, not back-computed.
    let arrived_ms = crate::convlog::now_unix_millis();
    // Only known routes behind the prefix: the catch-all Olla routes must not
    // open what the explicit route list (allow_all_routes off) keeps closed.
    if path.len() != uri.path().len() && route_template(&path) == "other" {
        return (StatusCode::NOT_FOUND, "Not Found").into_response();
    }
    let ip = addr.ip();
    let mut body = state.apply_model_alias(body);
    // A tenant key decides the queue identity and beats `X-User-ID`, so a key
    // holder cannot hop queues. No key, or one no tenant owns, falls back to
    // `X-User-ID` as before.
    let tenant = crate::auth::extract_api_key(&headers)
        .and_then(|key| state.tenants.lock_or_recover().resolve(&key));
    let user_id = match &tenant {
        Some(c) => c.tenant.clone(),
        None => match headers.get("X-User-ID").and_then(|h| h.to_str().ok()) {
            Some(claimed) => state.unkeyed_identity(claimed),
            None if state.ip_identity.load(std::sync::atomic::Ordering::Relaxed) => {
                format!("ip-{ip}")
            }
            None => state.unkeyed_identity("anonymous"),
        },
    };
    // Metrics for requests refused before they are queued.
    let endpoint = route_template(&path);
    let refused = |outcome: &str| {
        let model = state.model_label(extract_requested_model(&body).as_deref());
        state.metrics.inc(
            &crate::metrics::REQUESTS,
            &[&user_id, &model, endpoint, outcome],
            1.0,
        );
    };
    if let Some(c) = &tenant {
        state.metrics.inc(
            &crate::metrics::KEY_REQUESTS,
            &[&c.tenant, &c.key_id, &c.key_label],
            1.0,
        );
        if c.disabled {
            warn!("Request with a key of disabled tenant: {} (IP: {})", user_id, ip);
            refused("blocked");
            return (StatusCode::FORBIDDEN, "Tenant disabled").into_response();
        }
        // The key is a credential for llmherd, not for the backend: drop it
        // so it never leaves the proxy and the backend's own token applies.
        headers.remove(axum::http::header::AUTHORIZATION);
        headers.remove("x-api-key");
    }

    if state.is_ip_blocked(&ip) {
        warn!("Blocked request from IP: {} for user: {}", ip, user_id);
        refused("blocked");
        return (StatusCode::FORBIDDEN, "IP blocked").into_response();
    }

    if state.is_user_blocked(&user_id) {
        warn!("Blocked request from user: {} (IP: {})", user_id, ip);
        refused("blocked");
        return (StatusCode::FORBIDDEN, "User blocked").into_response();
    }

    {
        let mut ips = state.user_ips.lock_or_recover();
        ips.insert(user_id.clone(), ip);
    }

    // Mark the user as seen (without charging them) so idle-user pruning has
    // an accurate last-seen even for requests that never get dispatched.
    {
        let now = std::time::Instant::now();
        state
            .fair_share
            .lock_or_recover()
            .entry(user_id.clone())
            .or_insert_with(|| FairShare::new(now))
            .touch(now);
    }

    // Model listings are answered from every backend at once instead of being
    // routed to one of them (see `aggregate_model_list`). If nothing can be
    // merged, fall through to the normal queued path.
    if method == Method::GET
        && model_list_shapes(&path).is_some()
        && let Some(response) = aggregate_model_list(&state, &path).await
    {
        let ts = crate::convlog::now_unix_millis();
        let agg_rid = state.next_rid();
        // An aggregated listing is a conversation of one turn, so the log holds
        // it the same way as everything else: open it, close it, one line.
        let agg_key = crate::convlog::key_for(&user_id, None, agg_rid);
        state.convlog.note(crate::convlog::Note::Begin(Box::new(
            crate::convlog::Begin {
                key: agg_key.clone(),
                rid: agg_rid,
                user: user_id.clone(),
                session_label: None,
                model: None,
                method: "GET".into(),
                path: path.clone(),
                bytes: Some(0),
                priority: "normal".into(),
                at_ms: ts,
                queue_ms: None,
                redacted: false,
                msgs: vec![],
                kind: None,
                link: None,
            },
        )));
        state.convlog.note(crate::convlog::Note::Resp(Box::new(
            crate::convlog::Resp {
                key: agg_key,
                rid: agg_rid,
                end_ms: ts,
                first_token: None,
                status: Some(200),
                resp_bytes: Some(0),
                backend: Some("<all backends>".into()),
                outcome: "ok".into(),
                prompt_tokens: None,
                completion_tokens: None,
                waste_secs: None,
                redacted: false,
            },
        )));
        for (dir, info) in [
            ("IN", format!("GET {} body=0B", path)),
            ("OUT", format!("GET {} -> 200 aggregated", path)),
        ] {
            state.log_event(LogEvent {
                at: std::time::SystemTime::now(),
                dir,
                user: user_id.clone(),
                model: None,
                backend: Some("<all backends>".to_string()),
                info,
                content: None,
                rid: Some(agg_rid),
                session: None,
                redacted: false,
            });
        }
        state.metrics.inc(
            &crate::metrics::REQUESTS,
            &[&user_id, "none", endpoint, "ok"],
            1.0,
        );
        return response;
    }

    let (tx, rx) = mpsc::channel(32);
    let mut task_headers = headers.clone();
    task_headers.remove(axum::http::header::HOST);
    // The body may have been rewritten (model alias); the HTTP client sets
    // the length of the body actually sent.
    task_headers.remove(axum::http::header::CONTENT_LENGTH);
    task_headers.remove(axum::http::header::TRANSFER_ENCODING);

    let requested_model = extract_requested_model(&body);

    // A hidden model (see `crate::model_policy`) is answered 404 at once
    // instead of waiting out stuck_timeout. `/v1/models/{id}` names its model
    // in the path rather than the body.
    let policy_model = requested_model.clone().or_else(|| {
        path.strip_prefix("/v1/models/")
            .filter(|m| !m.is_empty())
            .map(str::to_string)
    });
    if let Some(model) = policy_model.as_deref()
        && state.model_blocked(model)
    {
        info!("Request for hidden model '{}' from {} refused", model, user_id);
        state.log_event(LogEvent {
            at: std::time::SystemTime::now(),
            dir: "OUT",
            user: user_id.clone(),
            model: Some(model.to_string()),
            backend: None,
            info: "404 model hidden".to_string(),
            content: None,
            rid: None,
            session: None,
            redacted: false,
        });
        let label = state.model_label(Some(model));
        state.metrics.inc(
            &crate::metrics::REQUESTS,
            &[&user_id, &label, endpoint, "hidden_model"],
            1.0,
        );
        return model_not_found(&path, model);
    }

    // Fallback model (`settings.fallback_model`, off by default): a request
    // whose (alias-resolved) name no online backend serves is answered under
    // the fallback instead of waiting out stuck_timeout. The swap runs once,
    // here, and a note beside the request records it; metrics and this
    // request's log rows keep the name that was asked for. A hidden name was
    // answered 404 above — a hide rule is an explicit "no", a fallback is not.
    let mut served_model = requested_model.clone();
    if let Some(asked) = requested_model.as_deref()
        && let Some(target) = state.fallback_target(asked)
    {
        info!("model '{}' is served by no backend; the fallback answers as '{}'", asked, target);
        body = body_with_model(body, &target);
        served_model = Some(target.clone());
        state.log_event(LogEvent {
            at: std::time::SystemTime::now(),
            dir: "CTL",
            user: user_id.clone(),
            model: Some(asked.to_string()),
            backend: None,
            info: format!("fallback '{asked}' -> '{target}'"),
            content: None,
            rid: None,
            session: None,
            redacted: false,
        });
    }

    let task_method = method.as_str().to_string();
    // When the fallback rewrote the ask, the task carries both names: routing
    // uses the served one, labels and logs keep the asked one.
    let asked_model =
        if served_model != requested_model { requested_model.clone() } else { None };
    let sticky = StickyMode::from_u8(
        state
            .sticky_mode
            .load(std::sync::atomic::Ordering::Relaxed),
    );
    // Sticky routing needs to know which conversation this request belongs to,
    // and that can only be answered while the body is here (see
    // [`derive_session_key`]).
    let session_key = derive_session_key(
        sticky,
        &path,
        &headers,
        &body,
        requested_model.as_deref(),
        &user_id,
    );
    // Before the queues lock below: this takes the backends lock.
    let model_label = state.model_label(requested_model.as_deref());
    // Which API key sent it, resolved once: the same string the stats ring and
    // the per-key metrics label carry, so it is also what a compaction links
    // its candidate parents on.
    let key_label = tenant.as_ref().map(|c| {
        if c.key_label.is_empty() {
            c.key_id.clone()
        } else {
            c.key_label.clone()
        }
    });
    // A client that ran out of context does not say so: it sends an ordinary
    // completion with its own summarization prompt and a fresh conversation id,
    // which would otherwise appear as a brand-new conversation with an enormous
    // prompt and a cold prefill. Recognize it here — while the body is in hand —
    // and attach it to the thread it summarizes, so it reads as one conversation
    // and is served at that thread's level (see [`crate::classify`],
    // [`crate::link`]). The scan is a bounded prefix of bytes we already hash.
    let mut kind: Option<&'static str> = None;
    let mut compaction_link: Option<String> = None;
    let mut inherited: Option<&str> = None;
    let mut inherited_label: Option<String> = None;
    let mut session_key = session_key;
    if classify::header_flag(&headers) || classify::is_compaction(&body) {
        kind = Some(classify::KIND_COMPACTION);
        let named = classify::header_of(&headers);
        let cands = state.stats.compaction_candidates(
            &user_id,
            &crate::stats::key_or_none(&key_label),
            &model_label,
            session_key.as_ref().map(|k| k.conversation.as_str()),
            named.as_deref(),
        );
        if let Some(att) = crate::link::resolve(&cands, named.is_some()) {
            // The attachment replaces the summary's own identity: the parent's
            // affinity (the model is already loaded there), its scheduling level,
            // and its conversation row and log. Unlinked stays exactly as it was.
            compaction_link = Some(att.provenance);
            inherited = Some(att.priority);
            inherited_label = att.label;
            if sticky != StickyMode::Off {
                session_key = Some(att.key);
            }
        }
    } else if let Some(key) = session_key.as_ref()
        && state.stats.last_kind(key) == Some(classify::KIND_COMPACTION)
    {
        // The turn right after a summary: its cold prefill now says why.
        kind = Some(classify::KIND_POST_COMPACT);
    }
    // Kept copy of the conversation tag: `session_key` moves into the task.
    let session_tag = session_key.as_ref().map(SessionKey::tag);
    // The label is display-only and the priority is resolved here, once: the
    // pin can also come from the operator, and the tenant's claim is capped by
    // `settings.tenant_priority`. A linked compaction goes out at the level its
    // thread is being served at — so an inherited `top` also takes the one extra
    // overbook slot that level buys, which is what "same priority as the parent"
    // means taken literally.
    // A summary carries no name of its own (the client sends its summarization
    // prompt with a fresh id and nothing else), so it wears the thread's — the
    // one row should not read as a hex tag beside the conversation it names.
    let session_label = session_label_header(&headers).or(inherited_label);
    let priority = match inherited.and_then(Priority::from_name) {
        Some(level) => level,
        None => resolve_priority(
            state.as_ref(),
            &headers,
            tenant.is_some(),
            session_key.as_ref(),
        ),
    };
    // Correlation id shared by this request's IN/OUT log events (the web UI
    // pairs the two records with it).
    let rid = state.next_rid();
    // Request-log content is captured before `body` moves into the Task.
    let body_len = body.len() as u64;
    let redact_text =
        tenant.as_ref().is_some_and(|c| c.redact_log) || redact_log_header(&headers);
    let content = (!redact_text).then(|| {
        Arc::new(crate::convlog::truncate_utf8(
            &body,
            state.log_content_limit.load(std::sync::atomic::Ordering::Relaxed),
        ))
    });
    // Message roles and sizes are read once here and shared by the log record
    // and the Overview's idle line (which names the tools the agent ran).
    let msgs = content
        .as_ref()
        .map(|c| crate::convlog::msg_meta(c))
        .unwrap_or_default();
    let tools = crate::convlog::tool_names(&msgs);
    let task = Task {
        path: path.clone(),
        method,
        headers: task_headers,
        responder: tx,
        body,
        requested_model: served_model,
        asked_model,
        stuck_warned: false,
        cache_passes: 0,
        queued_at: std::time::Instant::now(),
        queue_ms: crate::convlog::now_unix_millis(),
        conv_key: crate::convlog::key_for(&user_id, session_tag.as_deref(), rid),
        key_label: key_label.clone(),
        session_key,
        session_label: session_label.clone(),
        priority,
        rid,
        redact_text,
        tools,
        kind,
        link: compaction_link.clone(),
    };
    // `task` moves into the queue below; the log needs its key afterwards too.
    let conv_key = task.conv_key.clone();
    let queue_ms = task.queue_ms;

    {
        let mut queues = state.queues.lock_or_recover();
        let queue = queues.entry(user_id.clone()).or_default();
        // A per-user ceiling: queued tasks hold their whole request body, so
        // an unbounded queue is an unbounded memory commitment.
        if queue.len() >= MAX_QUEUED_PER_USER {
            drop(queues);
            warn!(
                "User {} already has {} requests queued; refusing this one",
                user_id, MAX_QUEUED_PER_USER
            );
            *state
                .dropped_counts
                .lock_or_recover()
                .entry(user_id.clone())
                .or_insert(0) += 1;
            state.log_event(LogEvent {
                at: std::time::SystemTime::now(),
                dir: "OUT",
                user: user_id.clone(),
                model: requested_model.clone(),
                backend: None,
                info: format!("429 queue full ({} waiting)", MAX_QUEUED_PER_USER),
                content: None,
                // No IN was logged for this request (it was refused before
                // reaching the IN site), so it stays an unpaired OUT.
                rid: None,
                session: session_tag.clone(),
                redacted: false,
            });
            state.metrics.inc(
                &crate::metrics::REQUESTS,
                &[&user_id, &model_label, endpoint, "queue_full"],
                1.0,
            );
            state.stats.record(crate::stats::Finished {
                at_ms: crate::stats::now_ms(),
                tenant: user_id.clone(),
                key: crate::stats::key_or_none(&task.key_label),
                model: model_label.clone(),
                backend: None,
                outcome: "queue_full",
                session: session_tag.clone(),
                session_label: session_label.clone(),
                priority: priority.as_str(),
                rid: Some(task.rid),
                tools: task.tools.clone(),
                session_key: task.session_key.clone(),
                kind: task.kind,
                link: task.link.clone(),
                queue_wait: None,
                stage: crate::convlog::StageMs::default(),
                timing: Default::default(),
            });
            return (
                StatusCode::TOO_MANY_REQUESTS,
                axum::Json(serde_json::json!({
                    "error": "too many queued requests for this user"
                })),
            )
                .into_response();
        }
        // Bodies are held for as long as the request waits, so the request
        // count alone did not bound the memory: 100 queued requests at the
        // maximum body size is gigabytes. A request is always admitted when
        // the queues are empty, so an oversized body can never lock the proxy
        // out of making progress.
        let queued_now = state
            .queued_bytes
            .load(std::sync::atomic::Ordering::Relaxed);
        let max_queued = state.max_queued_bytes.load(std::sync::atomic::Ordering::Relaxed);
        if queued_now > 0 && queued_now + body_len > max_queued {
            drop(queues);
            warn!(
                "queued bodies at {} B (limit {}); refusing a {} B request from {}",
                queued_now, max_queued, body_len, user_id
            );
            *state
                .dropped_counts
                .lock_or_recover()
                .entry(user_id.clone())
                .or_insert(0) += 1;
            state.log_event(LogEvent {
                at: std::time::SystemTime::now(),
                dir: "OUT",
                user: user_id.clone(),
                model: requested_model.clone(),
                backend: None,
                info: format!("503 queue memory full ({} B waiting)", queued_now),
                content: None,
                rid: None,
                session: session_tag.clone(),
                redacted: false,
            });
            state.metrics.inc(
                &crate::metrics::REQUESTS,
                &[&user_id, &model_label, endpoint, "overloaded"],
                1.0,
            );
            state.stats.record(crate::stats::Finished {
                at_ms: crate::stats::now_ms(),
                tenant: user_id.clone(),
                key: crate::stats::key_or_none(&task.key_label),
                model: model_label.clone(),
                backend: None,
                outcome: "overloaded",
                session: session_tag.clone(),
                session_label: session_label.clone(),
                priority: priority.as_str(),
                rid: Some(task.rid),
                tools: task.tools.clone(),
                session_key: task.session_key.clone(),
                kind: task.kind,
                link: task.link.clone(),
                queue_wait: None,
                stage: crate::convlog::StageMs::default(),
                timing: Default::default(),
            });
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                axum::Json(serde_json::json!({
                    "error": "proxy queue is full; retry shortly"
                })),
            )
                .into_response();
        }
        queue.push_back(task);
        state
            .queued_bytes
            .fetch_add(body_len, std::sync::atomic::Ordering::Relaxed);
    }
    state.metrics.inc(
        &crate::metrics::REQUEST_BYTES,
        &[&user_id, &model_label],
        body_len as f64,
    );
    // Series this request updates only when it finishes start at zero now
    // (see `Metrics::touch`).
    state
        .metrics
        .touch(&crate::metrics::REQUESTS, &[&user_id, &model_label, endpoint, "ok"]);
    state
        .metrics
        .touch_histogram(&crate::metrics::QUEUE_WAIT, &[&user_id, &model_label]);

    // Conversation log: open the turn (carrying the request's message roles and
    // sizes, which survive even when text capture is off), then hand over the
    // captured body text. Both notes only touch memory.
    state.convlog.note(crate::convlog::Note::Begin(Box::new(
        crate::convlog::Begin {
            key: conv_key.clone(),
            rid,
            user: user_id.clone(),
            session_label: session_label.clone(),
            model: requested_model.clone(),
            method: task_method.clone(),
            path: path.clone(),
            bytes: Some(body_len),
            priority: priority.as_str().to_string(),
            at_ms: arrived_ms,
            queue_ms: Some(queue_ms),
            redacted: redact_text,
            msgs,
            kind: kind.map(str::to_string),
            link: compaction_link.clone(),
        },
    )));
    if let Some(text) = content.clone() {
        state.convlog.note(crate::convlog::Note::ReqText {
            key: conv_key.clone(),
            rid,
            bytes: Some(body_len),
            text,
        });
    }

    state.log_event(crate::dispatcher::LogEvent {
        at: std::time::SystemTime::now(),
        dir: "IN",
        user: user_id.clone(),
        model: requested_model.clone(),
        backend: None,
        info: format!("{} {} body={}B{}", task_method, path, body_len,
            // The request log is read as text, so what the request turned out to
            // be belongs on its own line: whoever is reading the log should not
            // have to recognize a summarization call again by eye.
            match kind {
                Some(classify::KIND_COMPACTION) => " \u{b7} compaction",
                Some(classify::KIND_POST_COMPACT) => " \u{b7} post-compact",
                _ => "",
            }),
        content,
        rid: Some(rid),
        session: session_tag.clone(),
        redacted: redact_text,
    });

    state.notify.notify_one();

    let mut rx = rx;
    match rx.recv().await {
        Some(ResponsePart::Status(status, headers)) => {
            let stream = ReceiverStream::new(rx).map(|part| match part {
                ResponsePart::Chunk(chunk) => Ok(chunk),
                ResponsePart::Error(e) => Err(e),
                _ => Ok(Bytes::new()),
            });

            let mut res = Body::from_stream(stream).into_response();
            *res.status_mut() = status;
            *res.headers_mut() = headers;
            res
        }
        Some(ResponsePart::Error(e)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Backend error: {}", e),
        )
            .into_response(),
        _ => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Worker failed to respond",
        )
            .into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::StickyMode;

    fn set(items: &[&str]) -> HashSet<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn metadata_paths_are_classified() {
        for p in [
            "/",
            "/api/tags",
            "/api/ps",
            "/api/version",
            "/api/show",
            "/v1/models",
            "/v1/models/llama3",
        ] {
            assert!(is_metadata_path(p), "{p} should be a metadata read");
        }
        // Anything that can run inference, transfer a model or mutate state
        // is scheduled normally.
        for p in [
            "/api/generate",
            "/api/chat",
            "/api/embed",
            "/api/embeddings",
            "/v1/chat/completions",
            "/v1/completions",
            "/v1/embeddings",
            "/api/pull",
            "/api/push",
            "/api/create",
            "/api/copy",
            "/api/delete",
            "/api/blobs/sha256:abc",
        ] {
            assert!(!is_metadata_path(p), "{p} must not bypass scheduling");
        }
    }

    #[test]
    fn model_field_extracts_the_requested_model() {
        let parse = |b: &str| extract_requested_model(b.as_bytes());
        assert_eq!(
            parse(r#"{"model":"llama3","stream":true}"#).as_deref(),
            Some("llama3")
        );
        // Everything but `model` is skipped by the deserializer rather than
        // allocated — a big ignored field must not change the outcome.
        let big = format!(
            r#"{{"messages":[{{"role":"user","content":"{}"}}],"model":"qwen3"}}"#,
            "x".repeat(10_000)
        );
        assert_eq!(parse(&big).as_deref(), Some("qwen3"));
        // Field order must not matter either.
        assert_eq!(parse(r#"{"model":"a","options":{"num_ctx":8}}"#).as_deref(), Some("a"));

        // Leading whitespace is fine.
        assert_eq!(parse("  \n\t{\"model\":\"b\"}").as_deref(), Some("b"));

        // No model, not an object, not JSON, empty → None, as before.
        assert_eq!(parse(r#"{"stream":true}"#), None);
        // A top-level array must NOT be read positionally into `model`.
        assert_eq!(parse(r#"["llama3"]"#), None);
        assert_eq!(parse(r#""llama3""#), None);
        assert_eq!(parse("not json at all"), None);
        assert_eq!(parse(""), None);
        // A non-string `model` is not a usable name.
        assert_eq!(parse(r#"{"model":123}"#), None);
        assert_eq!(parse(r#"{"model":null}"#), None);
    }

    #[test]
    fn pair_matching_handles_tags_and_case() {
        // Case-insensitive, tag-stripped — but publisher-strict at pair level;
        // cross-publisher matching happens in model_routable via base compare.
        assert!(smart_model_match_one("qwen3.8-27b", "QWEN3.8-27B"));
        assert!(smart_model_match_one("llama3:latest", "llama3"));
        assert!(!smart_model_match_one("mistral", "llama3:latest"));
    }

    #[test]
    fn normalized_matching_strips_owner_and_quant() {
        // Client asks "qwen3.8-27b"; server lists publisher/quant variants of it.
        assert!(model_routable("qwen3.8-27b", &set(&["unsloth/qwen3.8-27b@q8_0"])));
        assert!(model_routable("qwen3.8-27b", &set(&["qwen/qwen3.8-27b"])));
        // Quant suffixes on either side are normalized away (same model family).
        assert!(model_routable(
            "unsloth/qwen3.8-27b@q8_0",
            &set(&["unsloth/qwen3.8-27b@q4_k_m"])
        ));
    }

    #[test]
    fn matching_rejects_substring_lookalikes() {
        // No arbitrary substring matching: these share name fragments but are
        // different models and must NOT be routable for "qwen3.8-27b".
        let lookalikes = set(&[
            "huihui-qwen3.8-27b-abliterated",
            "ovisocr2@q8_0",
            "llama3:latest",
            "mistral-7b",
            "text-embedding-nomic",
        ]);
        assert!(!model_routable("qwen3.8-27b", &lookalikes));
    }

    #[test]
    fn owner_prefixed_requests_are_strict() {
        // A request that names a publisher must reach a backend listing that
        // exact id (up to tag/quant normalization), not just the same base name.
        let avail = set(&["qwen/qwen3.8-27b", "unsloth/qwen3.8-27b@q8_0"]);
        assert!(model_routable("unsloth/qwen3.8-27b@q8_0", &avail));
        assert!(!model_routable(
            "unsloth/qwen3.8-27b@q4_k_m",
            &set(&["qwen/qwen3.8-27b"])
        ));
    }

    #[test]
    fn bare_names_match_across_publishers() {
        // "llama3" reaches meta-llama/llama3:latest (publisher stripped), but a
        // different base name does not match on prefix alone.
        assert!(model_routable("llama3", &set(&["meta-llama/llama3:latest"])));
        assert!(!model_routable("llama3", &set(&["meta-llama/llama3.1:latest"])));
    }

    fn backend_with(api_type: BackendApiType, rejected: &[ApiFamily]) -> BackendStatus {
        BackendStatus {
            url: "http://test".into(),
            token: None,
            active_requests: 0,
            processed_count: 0,
            is_online: true,
            api_type,
            available_models: Arc::default(),
            loaded_models: Arc::default(),
            loaded_state_known: false,
            loaded_ctx: HashMap::new(),
            current_model: None,
            active_by_model: HashMap::new(),
            lmstudio: false,
            native_models: Arc::default(),
            known_bad_endpoints: HashSet::new(),
            rejected_families: rejected.iter().copied().collect(),
            family_fail_counts: HashMap::new(),
            forced_api: BackendApiType::EMPTY,
            declared_models: Vec::new(),
            detected_slots: None,
            scheduler_mode: None,
            kv_free_pct: None,
            name: None,
            disabled: false,
            redact_log: false,
            last_user_ms: 0,
            review_running: false,
        }
    }

    #[test]
    fn model_loaded_on_matches_ollama_ps() {
        let mut b = backend_with(BackendApiType::Ollama, &[]);
        b.loaded_state_known = true;
        b.loaded_models = Arc::new(set(&["qwen3.8-27b:latest"]));
        assert!(model_loaded_on(&b, "qwen3.8-27b"));
        assert!(!model_loaded_on(&b, "other-model"));
    }

    #[test]
    fn model_loaded_on_matches_lmstudio_key_with_quant() {
        let mut b = backend_with(BackendApiType::OpenAi, &[]);
        b.lmstudio = true;
        b.loaded_state_known = true;
        b.loaded_models = Arc::new(set(&["unsloth/qwen3.8-27b@q8_0"]));
        // Bare request name reaches the publisher/quant-prefixed loaded key.
        assert!(model_loaded_on(&b, "qwen3.8-27b"));
    }

    #[test]
    fn model_loaded_on_matches_lmstudio_display_name() {
        let mut b = backend_with(BackendApiType::OpenAi, &[]);
        b.lmstudio = true;
        b.loaded_state_known = true;
        b.native_models = Arc::new(vec![LmModelInfo {
            key: "unsloth/qwen3.8-27b@q8_0".into(),
            display_name: Some("Qwen3.8 27B".into()),
            loaded_instance_ids: vec!["unsloth/qwen3.8-27b@q8_0".into()],
        }]);
        // The display name matches directly (no `:tag`/`@quant` on either side).
        assert!(model_loaded_on(&b, "Qwen3.8 27B"));
        // The key matches via the shared bounded rules (bare-name base compare).
        assert!(model_loaded_on(&b, "qwen3.8-27b"));
    }

    #[test]
    fn model_loaded_on_ignores_unloaded_native_entries() {
        let mut b = backend_with(BackendApiType::OpenAi, &[]);
        b.lmstudio = true;
        b.loaded_state_known = true;
        b.native_models = Arc::new(vec![LmModelInfo {
            key: "unsloth/qwen3.8-27b@q8_0".into(),
            display_name: Some("Qwen3.8 27B".into()),
            loaded_instance_ids: Vec::new(),
        }]);
        // Listed but with no loaded instances: not resident.
        assert!(!model_loaded_on(&b, "qwen3.8-27b"));
        assert!(!model_loaded_on(&b, "Qwen3.8 27B"));
    }

    #[test]
    fn model_loaded_on_no_match() {
        let mut b = backend_with(BackendApiType::OpenAi, &[]);
        b.lmstudio = true;
        b.loaded_state_known = true;
        b.loaded_models = Arc::new(set(&["ovisocr2@q4_k_m"]));
        assert!(!model_loaded_on(&b, "qwen3.8-27b"));
    }

    #[test]
    fn endpoint_rejection_heuristic() {
        // 405 is always structural, regardless of the body.
        assert!(is_endpoint_rejection(StatusCode::METHOD_NOT_ALLOWED, ""));
        assert!(is_endpoint_rejection(
            StatusCode::METHOD_NOT_ALLOWED,
            "whatever"
        ));
        // LM Studio's signature: 200 + error JSON mentioning endpoint/method.
        let lm = r#"{"error":"Unexpected endpoint or method. (GET /api/tags)"}"#;
        assert!(is_endpoint_rejection(StatusCode::OK, lm));
        // Normal application errors are not dialect rejections.
        assert!(!is_endpoint_rejection(
            StatusCode::NOT_FOUND,
            r#"{"error":"model 'x' not found"}"#
        ));
        assert!(!is_endpoint_rejection(
            StatusCode::INTERNAL_SERVER_ERROR,
            "boom"
        ));
        assert!(!is_endpoint_rejection(StatusCode::OK, r#"{"message":"ok"}"#));

        // A body prefix truncated mid-JSON is NOT evidence either way: real
        // rejections are short and parse whole. This is the first 512 bytes of
        // a streaming answer that happens to discuss HTTP methods.
        let truncated = r#"{"model":"llama3","created_at":"2026-01-01T00:00:00Z","response":"The endpoint you want depends on the request method"#;
        assert!(!is_endpoint_rejection(StatusCode::OK, truncated));
        // Same shape, but complete and with no error field: still not one.
        let complete = r#"{"model":"llama3","response":"use the POST method on that endpoint"}"#;
        assert!(!is_endpoint_rejection(StatusCode::OK, complete));
        // A non-string error field is not a message to match on.
        assert!(!is_endpoint_rejection(StatusCode::OK, r#"{"error":{"code":42}}"#));
    }

    #[test]
    fn family_compatibility_rules() {
        // Unknown type is allowed until the health check classifies it.
        assert!(family_compatible(
            &backend_with(BackendApiType::Unknown, &[]),
            ApiSet::OLLAMA
        ));
        // Ollama-only backend cannot serve OpenAI-family requests (and vice versa).
        assert!(!family_compatible(
            &backend_with(BackendApiType::Ollama, &[]),
            ApiSet::OPENAI
        ));
        assert!(family_compatible(
            &backend_with(BackendApiType::Ollama, &[]),
            ApiSet::OLLAMA
        ));
        // Both = Ollama + OpenAI: everything the two-family world had.
        assert!(family_compatible(
            &backend_with(BackendApiType::Both, &[]),
            ApiSet::OPENAI
        ));
        assert!(family_compatible(
            &backend_with(BackendApiType::Both, &[]),
            ApiSet::OLLAMA
        ));
        // …but it does not include the new family: that needs its own bit.
        assert!(!family_compatible(
            &backend_with(BackendApiType::Both, &[]),
            ApiSet::SYSTEMONE
        ));
        assert!(family_compatible(
            &backend_with(ApiSet::ALL, &[]),
            ApiSet::SYSTEMONE
        ));
        // Learned rejections override the detected type.
        let b = backend_with(BackendApiType::Both, &[ApiFamily::Ollama]);
        assert!(!family_compatible(&b, ApiSet::OLLAMA));
        assert!(family_compatible(&b, ApiSet::OPENAI));
    }

    #[test]
    fn api_set_is_a_bitset() {
        let both = ApiSet::OLLAMA.union(ApiSet::OPENAI);
        assert_eq!(both, ApiSet::BOTH);
        assert!(both.contains(ApiFamily::Ollama) && both.contains(ApiFamily::OpenAi));
        assert!(!both.contains(ApiFamily::SystemOne));
        assert!(ApiSet::EMPTY.is_empty());
        assert!(!both.is_empty());
        assert_eq!(ApiSet::OLLAMA.intersection(ApiSet::OPENAI), ApiSet::EMPTY);
        assert_eq!(ApiSet::OLLAMA.intersection(ApiSet::BOTH), ApiSet::OLLAMA);
        // A probe only ever adds flavours, and a set no enum variant could have
        // named is representable: Ollama + OpenAI + System One.
        assert_eq!(ApiSet::Unknown.merge(ApiSet::Ollama), ApiSet::Ollama);
        assert_eq!(ApiSet::Ollama.merge(ApiSet::OpenAi), ApiSet::BOTH);
        let everything = ApiSet::BOTH.merge(ApiSet::SYSTEMONE);
        assert_eq!(everything, ApiSet::ALL);
        // Only a single-family set names one family; mixed and empty sets do not.
        assert_eq!(ApiSet::SYSTEMONE.single(), Some(ApiFamily::SystemOne));
        assert_eq!(ApiSet::BOTH.single(), None);
        assert_eq!(ApiSet::EMPTY.single(), None);
        assert_eq!(ApiSet::SYSTEMONE.display(), "SystemOne");
        assert_eq!(ApiSet::EMPTY.display(), "???");
        assert_eq!(format!("{:?}", ApiSet::BOTH), "O+OA");
        assert_eq!(format!("{:?}", everything), "O+OA+SO");
    }

    /// The `kind:` config key resolves leniently (a typo in a config file is
    /// invisible) but never guesses: anything that is not a known family name —
    /// including an empty value — pins nothing, leaving the backend to probe
    /// classification.
    #[test]
    fn api_set_from_kind() {
        assert_eq!(
            ApiSet::from_kind(Some("systemone")),
            Some(ApiSet::SYSTEMONE)
        );
        assert_eq!(
            ApiSet::from_kind(Some("SystemOne")),
            Some(ApiSet::SYSTEMONE)
        );
        assert_eq!(
            ApiSet::from_kind(Some(" system-one ")),
            Some(ApiSet::SYSTEMONE)
        );
        assert_eq!(
            ApiSet::from_kind(Some("SYSTEM_ONE")),
            Some(ApiSet::SYSTEMONE)
        );
        assert_eq!(ApiSet::from_kind(Some("ollama")), None);
        assert_eq!(ApiSet::from_kind(Some("")), None);
        assert_eq!(ApiSet::from_kind(Some("   ")), None);
        assert_eq!(ApiSet::from_kind(None), None);
    }

    /// The prefix rule that decided routing before the System One family
    /// existed, reproduced verbatim from the old `detect_api_family` (including
    /// its `ApiFamily::Unknown`, now `ApiSet::ALL`), so the route table below
    /// is checked against the *behaviour being preserved* rather than against
    /// the new implementation.
    fn legacy_route_families(path: &str) -> ApiSet {
        if path.starts_with("/api/") {
            ApiSet::OLLAMA
        } else if path.starts_with("/v1/") {
            ApiSet::OPENAI
        } else {
            ApiSet::ALL
        }
    }

    /// THE REGRESSION GUARD. Every proxy route registered in `main.rs`
    /// (each is `any(proxy_handler)`; the method column records how clients
    /// actually use it) with the family set it must be routed with. A row that
    /// changes family means existing Ollama / LM Studio / OpenAI traffic
    /// changes which backends it can reach.
    /// The route's own answer envelope is the FIRST declared listing shape (see
    /// `aggregate_model_list`); the remaining shapes are accepted on input only.
    /// `/v1/models` therefore always answers OpenAI's `data`/`id` and `/api/tags`
    /// always Ollama's `models`/`name`, whatever the backends answer with.
    #[test]
    fn each_listing_route_answers_in_its_own_envelope() {
        assert_eq!(
            model_list_shapes("/v1/models").expect("v1 models is a listing")[0],
            ("data", "id")
        );
        assert_eq!(
            model_list_shapes("/api/tags").expect("api tags is a listing")[0],
            ("models", "name")
        );
        assert!(model_list_shapes("/v1/chat/completions").is_none());
    }

    #[test]
    fn route_table_keeps_every_registered_routes_family() {
        let models_pair = ApiSet::OPENAI.union(ApiSet::SYSTEMONE);
        let table: Vec<(Method, &str, ApiSet)> = vec![
            // Root: "Ollama is running" — any backend may answer, as before.
            (Method::GET, "/", ApiSet::ALL),
            // Ollama API endpoints.
            (Method::POST, "/api/generate", ApiSet::OLLAMA),
            (Method::POST, "/api/chat", ApiSet::OLLAMA),
            (Method::POST, "/api/embed", ApiSet::OLLAMA),
            (Method::POST, "/api/embeddings", ApiSet::OLLAMA),
            (Method::GET, "/api/tags", ApiSet::OLLAMA),
            (Method::POST, "/api/show", ApiSet::OLLAMA),
            (Method::POST, "/api/create", ApiSet::OLLAMA),
            (Method::POST, "/api/copy", ApiSet::OLLAMA),
            (Method::POST, "/api/delete", ApiSet::OLLAMA),
            (Method::POST, "/api/pull", ApiSet::OLLAMA),
            (Method::POST, "/api/push", ApiSet::OLLAMA),
            (Method::PUT, "/api/blobs/sha256:aaaa", ApiSet::OLLAMA),
            (Method::GET, "/api/ps", ApiSet::OLLAMA),
            (Method::GET, "/api/version", ApiSet::OLLAMA),
            // OpenAI-compatible endpoints.
            (Method::POST, "/v1/chat/completions", ApiSet::OPENAI),
            (Method::POST, "/v1/completions", ApiSet::OPENAI),
            (Method::POST, "/v1/embeddings", ApiSet::OPENAI),
            // Listing endpoints. `/v1/models` (and `/v1/models/{model}`) is now
            // shared with the System One servers, which answer it with
            // `{"models":[{"name":…}]}` instead of OpenAI's envelope.
            (Method::GET, "/v1/models", models_pair),
            (Method::GET, "/v1/models/clm-latest", models_pair),
            // NEW in P1: the decision-model route. The old prefix rule handed
            // it to OpenAI backends, which 404 it — it must reach System One
            // backends and nothing else.
            (Method::POST, "/v1/systemone", ApiSet::SYSTEMONE),
        ];

        for (method, path, expected) in &table {
            let got = families_for_route(method, path);
            assert_eq!(&got, expected, "family set of {} changed", path);
            // `any(proxy_handler)` means the family may not depend on method.
            assert_eq!(
                families_for_route(&Method::GET, path),
                got,
                "{}: family must not depend on the method",
                path
            );
        }

        // Every row except the deliberately changed ones must be exactly what
        // the old prefix rule decided — and a row listed as changed must
        // actually differ, so this list cannot silently go stale.
        let changed = ["/v1/models", "/v1/models/clm-latest", "/v1/systemone"];
        for (_, path, expected) in &table {
            if changed.contains(path) {
                assert_ne!(
                    *expected,
                    legacy_route_families(path),
                    "{}: listed as changed but agrees with the legacy rule — stale row",
                    path
                );
            } else {
                assert_eq!(
                    *expected,
                    legacy_route_families(path),
                    "{}: must keep the family it has today",
                    path
                );
            }
        }
    }

    #[test]
    fn unregistered_paths_keep_todays_classification() {
        // Paths that are not in main.rs's route table: reachable only through
        // the optional `allow_all_routes` fallback (`/v1/rank`, the Kev/CLM
        // extra routes — P3 work), never proxied (`/health`, `/admin/*`: both
        // are served by llmherd itself), or simply unknown. P1 changes none.
        for path in [
            "/v1/rank",
            "/v1/systemone/permute",
            "/v1/systemone/separate",
            "/health",
            "/admin/models",
            "/made/up",
            "/v1",
        ] {
            assert_eq!(
                families_for_route(&Method::POST, path),
                legacy_route_families(path),
                "{}: classification must not change in P1",
                path
            );
        }
    }

    #[test]
    fn system_one_and_ollama_backends_are_not_interchangeable() {
        // The point of the new family: a decision-model backend implements no
        // `/api/*` route at all, so it must never be handed Ollama traffic...
        let sysone = backend_with(ApiSet::SYSTEMONE, &[]);
        assert!(!family_compatible(
            &sysone,
            families_for_route(&Method::POST, "/api/chat")
        ));
        assert!(!family_compatible(
            &sysone,
            families_for_route(&Method::GET, "/api/tags")
        ));
        // ...while serving its own route and the shared listing endpoint.
        assert!(family_compatible(
            &sysone,
            families_for_route(&Method::POST, "/v1/systemone")
        ));
        assert!(family_compatible(
            &sysone,
            families_for_route(&Method::GET, "/v1/models")
        ));

        // An Ollama backend must not be handed the decision-model route.
        let ollama = backend_with(BackendApiType::Ollama, &[]);
        assert!(!family_compatible(
            &ollama,
            families_for_route(&Method::POST, "/v1/systemone")
        ));
        assert!(family_compatible(
            &ollama,
            families_for_route(&Method::POST, "/api/chat")
        ));
        // An Ollama-only backend was never eligible for /v1/models and is still
        // not: only OpenAI and System One servers answer it.
        assert!(!family_compatible(
            &ollama,
            families_for_route(&Method::GET, "/v1/models")
        ));

        // Nor an OpenAI backend — that is the misroute this family exists to end.
        let openai = backend_with(BackendApiType::OpenAi, &[]);
        assert!(!family_compatible(
            &openai,
            families_for_route(&Method::POST, "/v1/systemone")
        ));
        assert!(family_compatible(
            &openai,
            families_for_route(&Method::POST, "/v1/chat/completions")
        ));

        // A learned rejection of one family must not cost a backend its duty in
        // another: `/v1/models` is answered by OpenAI and System One servers.
        let openai_rejecting_openai = backend_with(BackendApiType::OpenAi, &[ApiFamily::OpenAi]);
        assert!(!family_compatible(
            &openai_rejecting_openai,
            families_for_route(&Method::GET, "/v1/models")
        ));
        let dual_rejecting_sysone = backend_with(
            ApiSet::OPENAI.union(ApiSet::SYSTEMONE),
            &[ApiFamily::SystemOne],
        );
        assert!(family_compatible(
            &dual_rejecting_sysone,
            families_for_route(&Method::GET, "/v1/models")
        ));
    }

    #[test]
    fn family_learning_blames_the_family_the_route_named() {
        let openai = backend_with(BackendApiType::OpenAi, &[]);
        // Single-family routes blame the route's family, as before — even when
        // the backend would not have been served by it.
        assert_eq!(
            learnable_family(&openai, families_for_route(&Method::POST, "/api/chat")),
            Some(ApiFamily::Ollama)
        );
        assert_eq!(
            learnable_family(
                &openai,
                families_for_route(&Method::POST, "/v1/chat/completions")
            ),
            Some(ApiFamily::OpenAi)
        );
        // The shared listing endpoint is pinned down by the backend's own type.
        assert_eq!(
            learnable_family(&openai, families_for_route(&Method::GET, "/v1/models")),
            Some(ApiFamily::OpenAi)
        );
        assert_eq!(
            learnable_family(
                &backend_with(ApiSet::SYSTEMONE, &[]),
                families_for_route(&Method::GET, "/v1/models")
            ),
            Some(ApiFamily::SystemOne)
        );
        // A catch-all route and an unclassified backend teach nothing, as before.
        assert_eq!(
            learnable_family(&openai, families_for_route(&Method::GET, "/")),
            None
        );
        assert_eq!(
            learnable_family(
                &backend_with(BackendApiType::Unknown, &[]),
                families_for_route(&Method::GET, "/v1/models")
            ),
            None
        );
    }

    #[test]
    fn model_limits_are_normalized_and_lookup_defaults() {
        let configs = vec![crate::config::ModelConfig {
            name: "gpt-oss:120b".into(),
            identifier: None,
            max_ctx: None,
            keep_alive: None,
            max_concurrent_requests: 3,
            backends: Vec::new(),
        }];
        let limits = build_model_limits(&configs);
        // ':tag' is stripped when keying.
        assert_eq!(limits.get("gpt-oss"), Some(&3));
        // Lookup happens on the normalized (lowercased) key; unlisted models
        // fall back to 1 at lookup time in the scheduler.
        assert_eq!(limits.get("GPT-OSS"), None);
        assert_eq!(limits.get("qwen2.5-coder"), None);
    }

    #[test]
    fn model_limit_key_survives_publisher_and_quant_spellings() {
        // appconf.yaml.example pins this model with a publisher prefix while
        // clients ask for the bare name; both must land on the same key, or
        // the configured limit silently degrades to 1 and the two spellings
        // get separate in-flight budgets on one backend.
        let configs = vec![crate::config::ModelConfig {
            name: "qwen/qwen3.8-27b".into(),
            identifier: None,
            max_ctx: None,
            keep_alive: None,
            max_concurrent_requests: 3,
            backends: Vec::new(),
        }];
        let limits = build_model_limits(&configs);
        for requested in [
            "qwen3.8-27b",
            "qwen/qwen3.8-27b",
            "unsloth/qwen3.8-27b@q8_0",
            "QWEN3.8-27B:latest",
        ] {
            assert_eq!(
                limits.get(&model_concurrency_key(requested)),
                Some(&3),
                "'{requested}' must resolve to the configured limit"
            );
        }
        // A different model still gets its own (default) budget.
        assert_ne!(
            model_concurrency_key("qwen3.8-27b"),
            model_concurrency_key("qwen3.8-32b")
        );
        assert_eq!(limits.get(&model_concurrency_key("llama3")), None);
    }

    #[test]
    fn backend_capacity_enforces_global_and_per_model() {
        let mut b = backend_with(BackendApiType::Ollama, &[]);
        let cap: u32 = 3;
        assert!(backend_has_capacity(&b, Some("a"), 2, cap));

        // Two in-flight for "a" (at its limit) and one for "b": global cap hit.
        b.active_requests = 3;
        b.active_by_model.insert("a".into(), 2);
        b.active_by_model.insert("b".into(), 1);
        assert!(!backend_has_capacity(&b, Some("c"), 5, cap)); // cap reached

        // One slot frees up: "a" is at its per-model limit, others still fit.
        b.active_requests = 2;
        assert!(!backend_has_capacity(&b, Some("a"), 2, cap));
        assert!(backend_has_capacity(&b, Some("b"), 3, cap));
        // Model-less requests are bounded by the global cap only.
        assert!(backend_has_capacity(&b, None, 0, cap));
    }

    #[test]
    fn backend_capacity_defaults_to_single_slot() {
        let mut b = backend_with(BackendApiType::Ollama, &[]);
        // Historical behavior: one in-flight request per backend.
        assert!(backend_has_capacity(&b, Some("m"), 1, 1));
        b.active_requests = 1;
        assert!(!backend_has_capacity(&b, Some("m"), 5, 1)); // global cap binds first
    }

    /// The wiring proof for the `low` tier: with the only routable work
    /// waiting in the low tier while a normal-fronted tenant waits on work no
    /// backend can route, the scheduled task still dispatches — free capacity
    /// is taken, and the normal task (whose fail-fast cannot fire before its
    /// 1 s `stuck_timeout`) is still waiting when it does.
    #[tokio::test]
    async fn low_task_runs_when_the_normal_front_cannot_route() {
        let (url, calls) = spawn_recording_backend().await;
        let state = new_test_state(vec![url]);
        arm_ollama_backend(&state, None);

        let mk = |model: &str, prio: Priority, responder: mpsc::Sender<ResponsePart>| Task {
            kind: None,
            link: None,
            method: Method::POST,
            queue_ms: crate::convlog::now_unix_millis(),
            conv_key: format!("{model}·1"),
            tools: vec![],
            path: "/api/chat".into(),
            headers: HeaderMap::new(),
            body: Bytes::from(format!(r#"{{"model":"{model}","messages":[]}}"#)),
            responder,
            requested_model: Some(model.to_string()),
        asked_model: None,
            stuck_warned: false,
            cache_passes: 0,
            queued_at: std::time::Instant::now(),
            key_label: None,
            session_key: None,
            session_label: None,
            priority: prio,
            rid: 1,
            redact_text: false,
        };
        let (tx, mut rx) = mpsc::channel(32);
        let (ntx, _nrx) = mpsc::channel(32);
        {
            let mut queues = state.queues.lock_or_recover();
            queues
                .entry("loud".to_string())
                .or_default()
                .push_back(mk("missing-model", Priority::Normal, ntx));
            queues
                .entry("sched".to_string())
                .or_default()
                .push_back(mk("llama3", Priority::Low, tx));
        }

        let worker = tokio::spawn(run_worker(state.clone()));

        // Well inside the loud task's 1 s fail-fast: the low dispatch can only
        // come from the candidate order actually containing the low tier.
        let part = tokio::time::timeout(std::time::Duration::from_millis(750), rx.recv())
            .await
            .expect("the low task never dispatched while the normal front waited")
            .expect("responder closed");
        match part {
            ResponsePart::Status(status, _) => assert_eq!(status, StatusCode::OK),
            _ => panic!("expected Status(200), got another part"),
        }
        let chat = calls
            .lock_or_recover()
            .iter()
            .filter(|(p, _)| p == "/api/chat")
            .count();
        assert_eq!(chat, 1, "only the low task reached the backend");
        worker.abort();
    }

    #[tokio::test]
    async fn stuck_request_fails_fast_with_503() {
        // Backend that can never serve the requested model (nothing listens).
        let state = Arc::new(AppState::new(
            vec![("http://127.0.0.1:9".to_string(), None)],
            5,     // request timeout
            86400, // load keep alive
            1,     // stuck_timeout: fail fast after 1s
            1,     // max concurrent per backend
            "appconf.yaml".into(),
            Vec::new(),
            crate::convlog::ConvLogger::disabled(),
            65_536,
            512 * 1024 * 1024,
        ));

        let (tx, mut rx) = mpsc::channel(32);
        {
            let mut queues = state.queues.lock_or_recover();
            queues.entry("tester".to_string()).or_default().push_back(Task {
                kind: None,
                link: None,
                method: Method::POST,
                queue_ms: crate::convlog::now_unix_millis(),
                conv_key: "t·1".into(),
                tools: vec![],
                path: "/api/chat".into(),
                headers: HeaderMap::new(),
                body: Bytes::from(r#"{"model":"no-such-model-xyz","messages":[]}"#),
                responder: tx,
                requested_model: Some("no-such-model-xyz".to_string()),
        asked_model: None,
                stuck_warned: false,
                cache_passes: 0,
                queued_at: std::time::Instant::now(),
                key_label: None,
                session_key: None,
                session_label: None,
                priority: Default::default(),
            rid: 1,
            redact_text: false,
            });
        }

        // Enqueued before the worker starts: its first scan pass sees it.
        let worker = tokio::spawn(run_worker(state.clone()));

        let part = tokio::time::timeout(std::time::Duration::from_secs(6), rx.recv())
            .await
            .expect("no response within 6s")
            .expect("responder closed");
        match part {
            ResponsePart::Status(status, _) => {
                assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE)
            }
            _ => panic!("expected Status(503), got another part"),
        }

        worker.abort();
    }

    /// A backend that drops out (restart, a probe missing PROBE_TIMEOUT under
    /// load) still serves its model once it is back: the failed probe must not
    /// erase its listing, or every request for that model reads as unservable
    /// and is 503'd after `stuck_timeout` without ever being dispatched — what
    /// prod saw on 2026-12-17 while Brainiac was away for under 3 minutes.
    #[tokio::test]
    async fn request_waits_for_an_offline_backend_that_lists_its_model() {
        // Nothing listens on :9: every health round the worker runs fails.
        // The backend is already offline with its last listing, as after the
        // first failed probe; the worker's own rounds must not erase it.
        let state = new_test_state(vec!["http://127.0.0.1:9".into()]);
        {
            let mut backends = state.backends.lock_or_recover();
            backends[0].is_online = false;
            backends[0].api_type = BackendApiType::OpenAi;
            backends[0].available_models = Arc::new(set(&["qwen3.8-27b"]));
        }
        let mut rx = enqueue_qwen_request(&state);
        let worker = tokio::spawn(run_worker(state.clone()));

        // Well past stuck_timeout (1 s), and past the first (immediate) health
        // round: still queued, not 503'd.
        tokio::time::sleep(std::time::Duration::from_millis(2500)).await;
        assert!(
            matches!(rx.try_recv(), Err(mpsc::error::TryRecvError::Empty)),
            "the request was answered instead of waiting for the backend"
        );
        assert_eq!(
            state
                .queues
                .lock_or_recover()
                .get("tester")
                .map_or(0, |q| q.len()),
            1
        );
        {
            let backends = state.backends.lock_or_recover();
            assert!(!backends[0].is_online);
            assert!(backends[0].available_models.contains("qwen3.8-27b"));
            assert_eq!(backends[0].api_type, BackendApiType::OpenAi);
        }
        worker.abort();
    }

    /// Backend mock that records `(path, Authorization header)` for every
    /// request and answers 200. `/api/tags` returns an Ollama-style listing
    /// so the health probes keep `llama3` available on it.
    #[allow(clippy::type_complexity)]
    async fn spawn_recording_backend()
    -> (String, Arc<std::sync::Mutex<Vec<(String, Option<String>)>>>) {
        let calls: Arc<std::sync::Mutex<Vec<(String, Option<String>)>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind recording backend");
        let url = format!("http://{}", listener.local_addr().expect("mock local addr"));
        let c = calls.clone();
        tokio::spawn(async move {
            let app = axum::Router::new().route(
                "/{*path}",
                axum::routing::any(move |uri: axum::extract::OriginalUri, headers: HeaderMap| {
                    let c = c.clone();
                    async move {
                        let path = uri.0.path().to_string();
                        let auth = headers
                            .get("authorization")
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_string);
                        c.lock_or_recover().push((path.clone(), auth));
                        if path == "/api/tags" {
                            axum::Json(serde_json::json!({ "models": [{ "name": "llama3" }] }))
                        } else {
                            axum::Json(serde_json::json!({ "ok": true }))
                        }
                    }
                }),
            );
            let _ = axum::serve(listener, app).await;
        });
        (url, calls)
    }

    /// Enqueue one `POST /api/chat` request for `llama3` under user "tester"
    /// with the given client headers. Returns the receiver — keep it alive
    /// so the worker doesn't drop the request as client-gone.
    fn enqueue_llama_chat(
        state: &Arc<AppState>,
        headers: HeaderMap,
    ) -> mpsc::Receiver<ResponsePart> {
        let (tx, rx) = mpsc::channel(32);
        let body = Bytes::from(r#"{"model":"llama3","messages":[]}"#);
        state
            .queued_bytes
            .fetch_add(body.len() as u64, std::sync::atomic::Ordering::Relaxed);
        state
            .queues
            .lock_or_recover()
            .entry("tester".to_string())
            .or_default()
            .push_back(Task {
                kind: None,
                link: None,
                method: Method::POST,
                queue_ms: crate::convlog::now_unix_millis(),
                conv_key: "t·1".into(),
                tools: vec![],
                path: "/api/chat".into(),
                headers,
                body,
                responder: tx,
                requested_model: Some("llama3".to_string()),
        asked_model: None,
                stuck_warned: false,
                cache_passes: 0,
                queued_at: std::time::Instant::now(),
                key_label: None,
                session_key: None,
                session_label: None,
                priority: Default::default(),
            rid: 1,
            redact_text: false,
            });
        rx
    }

    /// Mark the single test backend as an online Ollama that lists `llama3`
    /// (the state its mock's probe answers produce), with the given token.
    fn arm_ollama_backend(state: &Arc<AppState>, token: Option<String>) {
        let mut backends = state.backends.lock_or_recover();
        backends[0].token = token;
        backends[0].is_online = true;
        backends[0].api_type = BackendApiType::Ollama;
        backends[0].available_models = Arc::new(set(&["llama3"]));
    }

    /// The configured backend token is attached to proxied requests that carry
    /// no client credentials of their own.
    #[tokio::test]
    async fn proxy_attaches_configured_backend_token() {
        let (url, calls) = spawn_recording_backend().await;
        let state = new_test_state(vec![url.clone()]);
        arm_ollama_backend(&state, Some("sekrit".to_string()));

        let _rx = enqueue_llama_chat(&state, HeaderMap::new());
        let worker = tokio::spawn(run_worker(state.clone()));

        let picked = wait_for_picked_backend(&state)
            .await
            .expect("no backend picked up the request within 10s");
        assert_eq!(picked, 0);
        wait_for_completion(&state, picked).await;
        worker.abort();

        let calls = calls.lock_or_recover().clone();
        let chat: Vec<_> = calls.into_iter().filter(|(p, _)| p == "/api/chat").collect();
        assert_eq!(chat.len(), 1);
        assert_eq!(chat[0].1.as_deref(), Some("Bearer sekrit"));
    }

    /// A client's own Authorization header is forwarded untouched — the
    /// configured backend token must not override it.
    #[tokio::test]
    async fn proxy_does_not_override_client_auth_header() {
        let (url, calls) = spawn_recording_backend().await;
        let state = new_test_state(vec![url.clone()]);
        arm_ollama_backend(&state, Some("sekrit".to_string()));

        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::AUTHORIZATION,
            "Bearer client-key".parse().expect("valid header value"),
        );
        let _rx = enqueue_llama_chat(&state, headers);
        let worker = tokio::spawn(run_worker(state.clone()));

        let picked = wait_for_picked_backend(&state)
            .await
            .expect("no backend picked up the request within 10s");
        assert_eq!(picked, 0);
        wait_for_completion(&state, picked).await;
        worker.abort();

        let calls = calls.lock_or_recover().clone();
        let chat: Vec<_> = calls.into_iter().filter(|(p, _)| p == "/api/chat").collect();
        assert_eq!(chat.len(), 1);
        assert_eq!(chat[0].1.as_deref(), Some("Bearer client-key"));
    }

    fn add_test_tenant(state: &Arc<AppState>, name: &str, key: &str) {
        let mut tenants = state.tenants.lock_or_recover();
        tenants.create_tenant(name, "").expect("create tenant");
        tenants.add_key(name, Some(key), "", false).expect("add key");
    }

    /// A tenant key picks the queue (over the tenant's own `X-User-ID`) and
    /// is stripped before forwarding, so the backend token applies instead.
    #[tokio::test]
    async fn tenant_key_sets_queue_identity_and_is_not_forwarded() {
        let (url, calls) = spawn_recording_backend().await;
        let state = new_test_state(vec![url]);
        arm_ollama_backend(&state, Some("sekrit".to_string()));
        add_test_tenant(&state, "alice", "alice-key-123");
        let worker = tokio::spawn(run_worker(state.clone()));

        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::AUTHORIZATION,
            "Bearer alice-key-123".parse().expect("header value"),
        );
        headers.insert("X-User-ID", "mallory".parse().expect("header value"));
        let res = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            proxy_handler(
                State(state.clone()),
                ConnectInfo("127.0.0.1:41010".parse().expect("addr")),
                Method::POST,
                headers,
                axum::extract::OriginalUri("/api/chat".parse().expect("uri")),
                Bytes::from_static(br#"{"model":"llama3","messages":[]}"#),
            ),
        )
        .await
        .expect("request not answered within 10s")
        .into_response();
        assert_eq!(res.status(), StatusCode::OK);
        let _ = axum::body::to_bytes(res.into_body(), usize::MAX).await;
        worker.abort();

        let ips = state.user_ips.lock_or_recover();
        assert!(ips.contains_key("alice"), "queued under {:?}", ips.keys());
        assert!(!ips.contains_key("mallory"));
        drop(ips);
        let calls = calls.lock_or_recover().clone();
        let chat: Vec<_> = calls.into_iter().filter(|(p, _)| p == "/api/chat").collect();
        assert_eq!(chat.len(), 1);
        assert_eq!(chat[0].1.as_deref(), Some("Bearer sekrit"));
    }

    #[tokio::test]
    async fn disabled_tenant_key_is_rejected() {
        let state = new_test_state(vec!["http://127.0.0.1:9".into()]);
        add_test_tenant(&state, "bob", "bob-key-0001");
        state
            .tenants
            .lock_or_recover()
            .update_tenant(
                "bob",
                crate::tenants::TenantPatch {
                    disabled: Some(true),
                    ..Default::default()
                },
            )
            .expect("disable");

        let mut headers = HeaderMap::new();
        headers.insert("x-api-key", "bob-key-0001".parse().expect("header value"));
        let res = proxy_handler(
            State(state.clone()),
            ConnectInfo("127.0.0.1:41011".parse().expect("addr")),
            Method::POST,
            headers,
            axum::extract::OriginalUri("/api/chat".parse().expect("uri")),
            Bytes::from_static(br#"{"model":"llama3"}"#),
        )
        .await
        .into_response();
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
        assert!(state.queues.lock_or_recover().is_empty());
    }

    /// The newest IN line of the log ring — the event one `proxy_chat` wrote.
    fn last_in_event(state: &Arc<AppState>) -> LogEvent {
        state
            .logs
            .lock_or_recover()
            .iter()
            .rev()
            .find(|e| e.dir == "IN")
            .cloned()
            .expect("no IN event in the log ring")
    }

    /// Run one `POST /api/chat` with a body whose text is identifiable if it
    /// ends up stored, through the real handler, and drain it fully.
    async fn proxy_chat(state: &Arc<AppState>, extra: &[(&'static str, &'static str)]) {
        let mut headers = HeaderMap::new();
        for (name, value) in extra {
            headers.insert(
                axum::http::header::HeaderName::from_static(name),
                value.parse().expect("header value"),
            );
        }
        let res = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            proxy_handler(
                State(state.clone()),
                ConnectInfo("127.0.0.1:41020".parse().expect("addr")),
                Method::POST,
                headers,
                axum::extract::OriginalUri("/api/chat".parse().expect("uri")),
                Bytes::from_static(
                    br#"{"model":"llama3","messages":[{"role":"user","content":"secret sauce"}]}"#,
                ),
            ),
        )
        .await
        .expect("request not answered within 10s")
        .into_response();
        assert_eq!(res.status(), StatusCode::OK);
        let _ = axum::body::to_bytes(res.into_body(), usize::MAX).await;
    }

    /// `X-Redact-Log` is a client-side per-request switch: its *presence*
    /// keeps the request's text out of the log (the IN entry keeps metadata,
    /// carries no content), the value is ignored — even an empty one — and
    /// keyless requests are honored like any other.
    #[tokio::test]
    async fn redact_log_header_stores_no_text() {
        let (url, _calls) = spawn_recording_backend().await;
        let state = new_test_state(vec![url]);
        arm_ollama_backend(&state, None);
        let worker = tokio::spawn(run_worker(state.clone()));

        proxy_chat(&state, &[("x-redact-log", "1")]).await;
        let ev = last_in_event(&state);
        assert!(ev.redacted, "redacted flag not set");
        assert!(ev.content.is_none(), "redacted IN event must carry no content");

        proxy_chat(&state, &[("x-redact-log", "")]).await;
        assert!(
            last_in_event(&state).redacted,
            "a valueless header still means redact"
        );

        proxy_chat(&state, &[("x-redact-log", "whatever")]).await;
        assert!(
            last_in_event(&state).redacted,
            "the value is never read"
        );

        worker.abort();
    }

    /// Without the header text is still stored (no regression), and the
    /// header can never switch *on* what a tenant key's `redact_log` switched
    /// off — the flag is one-way even when it asks nicely (`: 0`).
    #[tokio::test]
    async fn redact_log_header_is_one_way() {
        let (url, _calls) = spawn_recording_backend().await;
        let state = new_test_state(vec![url]);
        arm_ollama_backend(&state, None);
        {
            let mut tenants = state.tenants.lock_or_recover();
            tenants.create_tenant("alice", "").expect("create tenant");
            tenants
                .add_key("alice", Some("alice-key-123"), "", true)
                .expect("add key");
        }
        let worker = tokio::spawn(run_worker(state.clone()));

        proxy_chat(&state, &[("x-user-id", "plain")]).await;
        let ev = last_in_event(&state);
        assert!(!ev.redacted, "plain request must not be redacted");
        assert!(ev.content.is_some(), "plain request's text must be stored");

        proxy_chat(
            &state,
            &[
                ("authorization", "Bearer alice-key-123"),
                ("x-redact-log", "0"),
            ],
        )
        .await;
        assert!(
            last_in_event(&state).redacted,
            "the header cannot un-redact a key configured redact_log, nor does ': 0' mean off"
        );

        worker.abort();
    }

    /// A key no tenant owns changes nothing: `X-User-ID` still decides.
    /// (Observed through a block on that user, so no backend is needed.)
    #[tokio::test]
    async fn unknown_key_falls_back_to_user_header() {
        let state = new_test_state(vec!["http://127.0.0.1:9".into()]);
        add_test_tenant(&state, "alice", "alice-key-123");
        // Set directly: `block_user` would persist to the working directory.
        state.blocked_users.lock_or_recover().insert("carol".to_string());

        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::AUTHORIZATION,
            "Bearer not-a-client-key".parse().expect("header value"),
        );
        headers.insert("X-User-ID", "carol".parse().expect("header value"));
        let res = proxy_handler(
            State(state.clone()),
            ConnectInfo("127.0.0.1:41012".parse().expect("addr")),
            Method::POST,
            headers,
            axum::extract::OriginalUri("/api/chat".parse().expect("uri")),
            Bytes::from_static(br#"{"model":"llama3"}"#),
        )
        .await
        .into_response();
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
        let body = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .expect("body");
        assert_eq!(&body[..], b"User blocked");
    }

    /// A keyless request may not take a registered tenant's name through
    /// `X-User-ID`: it is queued apart as `unverified:<name>`.
    #[tokio::test]
    async fn unkeyed_claim_of_tenant_name_is_queued_apart() {
        let state = new_test_state(vec!["http://127.0.0.1:9".into()]);
        add_test_tenant(&state, "alice", "alice-key-123");

        let mut headers = HeaderMap::new();
        headers.insert("X-User-ID", "alice".parse().expect("header value"));
        // No backend can serve it: it waits out stuck_timeout (1 s), then 503.
        let res = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            proxy_handler(
                State(state.clone()),
                ConnectInfo("127.0.0.1:41013".parse().expect("addr")),
                Method::POST,
                headers,
                axum::extract::OriginalUri("/api/chat".parse().expect("uri")),
                Bytes::from_static(br#"{"model":"llama3"}"#),
            ),
        );
        let worker = tokio::spawn(run_worker(state.clone()));
        let _ = res.await;
        worker.abort();

        let ips = state.user_ips.lock_or_recover();
        assert!(ips.contains_key("unverified:alice"), "got {:?}", ips.keys());
        assert!(!ips.contains_key("alice"));
    }

    #[test]
    fn blocking_a_tenant_disables_it() {
        let state = new_test_state(vec!["http://127.0.0.1:9".into()]);
        add_test_tenant(&state, "alice", "alice-key-123");

        state.block_user("alice".into());
        assert!(state.tenants.lock_or_recover().is_disabled("alice"));
        assert!(state.blocked_users.lock_or_recover().is_empty());
        assert!(state.is_user_blocked("alice"));

        state.unblock_user("alice");
        assert!(!state.tenants.lock_or_recover().is_disabled("alice"));
        assert!(!state.is_user_blocked("alice"));

        // Unregistered ids still use the user block list.
        state.block_user("bob".into());
        assert!(state.blocked_users.lock_or_recover().contains("bob"));
    }

    #[test]
    fn tenant_store_converts_blocks_to_disabled() {
        let state = new_test_state(vec!["http://127.0.0.1:9".into()]);
        add_test_tenant(&state, "alice", "alice-key-123");
        add_test_tenant(&state, "bob", "bob-key-0001");
        state.blocked_users.lock_or_recover().insert("bob".into());
        state.blocked_users.lock_or_recover().insert("carol".into());

        state.apply_tenant_store();
        assert!(state.tenants.lock_or_recover().is_disabled("bob"));
        let blocked = state.blocked_users.lock_or_recover().clone();
        assert_eq!(blocked, ["carol".to_string()].into_iter().collect());
    }

    #[test]
    fn rename_moves_live_state() {
        let state = new_test_state(vec!["http://127.0.0.1:9".into()]);
        add_test_tenant(&state, "old", "rename-key-01");
        let (tx, _rx) = mpsc::channel(1);
        state.queues.lock_or_recover().entry("old".into()).or_default().push_back(Task {
            kind: None,
            link: None,
            method: Method::POST,
            queue_ms: crate::convlog::now_unix_millis(),
            conv_key: "t·1".into(),
            tools: vec![],
            path: "/api/chat".into(),
            headers: HeaderMap::new(),
            body: Bytes::from_static(b"{}"),
            responder: tx,
            requested_model: None,
        asked_model: None,
            stuck_warned: false,
            cache_passes: 0,
            queued_at: std::time::Instant::now(),
            key_label: None,
            session_key: None,
            session_label: None,
            priority: Default::default(),
        rid: 1,
        redact_text: false,
        });
        state.processed_counts.lock_or_recover().insert("old".into(), 7);

        state
            .tenants
            .lock_or_recover()
            .update_tenant(
                "old",
                crate::tenants::TenantPatch {
                    name: Some("new".into()),
                    ..Default::default()
                },
            )
            .expect("rename");
        state.rename_identity("old", "new");

        assert_eq!(state.queues.lock_or_recover()["new"].len(), 1);
        assert!(!state.queues.lock_or_recover().contains_key("old"));
        assert_eq!(state.processed_counts.lock_or_recover()["new"], 7);
    }

    fn hide_models(state: &Arc<AppState>, pattern: &str, backends: Vec<String>) {
        state
            .model_policy
            .lock_or_recover()
            .add_rule(pattern, crate::model_policy::Action::Hide, backends)
            .expect("add rule");
    }

    /// A hidden model is refused with 404 before queueing, in the error shape
    /// of the route's family, and a short name cannot reach a hidden listing.
    #[tokio::test]
    async fn hidden_model_is_refused_at_once() {
        let state = new_test_state(vec!["http://127.0.0.1:9".into()]);
        state.backends.lock_or_recover()[0].available_models = Arc::new(set(&["llama3:latest", "phi4:14b"]));
        hide_models(&state, "llama3:latest", vec![]);

        let call = |path: &'static str, body: &'static [u8]| {
            let state = state.clone();
            async move {
                proxy_handler(
                    State(state),
                    ConnectInfo("127.0.0.1:41020".parse().expect("addr")),
                    Method::POST,
                    HeaderMap::new(),
                    axum::extract::OriginalUri(path.parse().expect("uri")),
                    Bytes::from_static(body),
                )
                .await
                .into_response()
            }
        };
        let json = |res: axum::response::Response| async move {
            let b = axum::body::to_bytes(res.into_body(), usize::MAX).await.expect("body");
            serde_json::from_slice::<serde_json::Value>(&b).expect("json")
        };

        let res = call("/v1/chat/completions", br#"{"model":"llama3"}"#).await;
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
        assert_eq!(json(res).await["error"]["code"], "model_not_found");

        let res = call("/api/chat", br#"{"model":"llama3:latest"}"#).await;
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
        assert_eq!(json(res).await["error"], "model 'llama3:latest' not found");

        assert!(state.queues.lock_or_recover().is_empty(), "nothing was queued");
        let text = crate::metrics::render(&state);
        assert!(
            // No key, no X-User-ID: identified by address (`ip_identity`).
            text.contains(r#"llmherd_requests_total{tenant="ip-127.0.0.1",model="llama3",endpoint="/v1/chat/completions",outcome="hidden_model"} 1"#),
            "{text}"
        );
        assert!(!state.model_blocked("phi4:14b"));
        // Not listed anywhere and not named by a rule: the normal path decides.
        assert!(!state.model_blocked("mistral"));
    }

    /// A rule scoped to one backend leaves the model routable on the other.
    #[tokio::test]
    async fn per_backend_hide_routes_to_the_other_backend() {
        let (url0, calls0) = spawn_recording_backend().await;
        let (url1, calls1) = spawn_recording_backend().await;
        let state = new_test_state(vec![url0.clone(), url1.clone()]);
        {
            let mut backends = state.backends.lock_or_recover();
            for b in backends.iter_mut() {
                b.is_online = true;
                b.api_type = BackendApiType::Ollama;
                b.available_models = Arc::new(set(&["llama3"]));
            }
        }
        hide_models(&state, "llama3", vec![url0.clone()]);
        assert!(!state.model_blocked("llama3"));

        let _rx = enqueue_llama_chat(&state, HeaderMap::new());
        let worker = tokio::spawn(run_worker(state.clone()));
        let picked = wait_for_picked_backend(&state)
            .await
            .expect("no backend picked up the request within 10s");
        assert_eq!(picked, 1);
        wait_for_completion(&state, picked).await;
        worker.abort();

        let chats0 = calls0.lock_or_recover().iter().filter(|(p, _)| p == "/api/chat").count();
        let chats1 = calls1.lock_or_recover().iter().filter(|(p, _)| p == "/api/chat").count();
        assert_eq!((chats0, chats1), (0, 1));
    }

    /// The per-model priority tier steers the choice: the tier-1 backend gets
    /// the request while it has a slot; while it is full the tier-2 backend
    /// answers (preference, not waiting).
    #[tokio::test]
    async fn backend_priority_prefers_and_drops_tiers() {
        let (url0, calls0) = spawn_recording_backend().await;
        let (url1, calls1) = spawn_recording_backend().await;
        let state = new_test_state(vec![url0.clone(), url1.clone()]);
        {
            let mut backends = state.backends.lock_or_recover();
            for b in backends.iter_mut() {
                b.is_online = true;
                b.api_type = BackendApiType::Ollama;
                b.available_models = Arc::new(set(&["llama3"]));
            }
        }
        state
            .model_policy
            .lock_or_recover()
            .set_priority("llama3", &url0, Some(1))
            .unwrap();
        state
            .model_policy
            .lock_or_recover()
            .set_priority("llama3", &url1, Some(2))
            .unwrap();

        // Both free: the tier-1 backend answers.
        let _rx = enqueue_llama_chat(&state, HeaderMap::new());
        let worker = tokio::spawn(run_worker(state.clone()));
        let picked = wait_for_picked_backend(&state)
            .await
            .expect("no backend picked up the request within 10s");
        assert_eq!(picked, 0);
        wait_for_completion(&state, picked).await;

        // The tier-1 box is now full: the tier-2 backend answers instead of
        // the request waiting for tier 1.
        state.backends.lock_or_recover()[0].active_requests = 1;
        let _rx = enqueue_llama_chat(&state, HeaderMap::new());
        let mut chats1 = 0;
        for _ in 0..200 {
            chats1 = calls1.lock_or_recover().iter().filter(|(p, _)| p == "/api/chat").count();
            if chats1 > 0 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert_eq!(chats1, 1, "the tier-2 backend served the request");
        assert_eq!(
            calls0.lock_or_recover().iter().filter(|(p, _)| p == "/api/chat").count(),
            1,
            "the full tier-1 backend took nothing more"
        );
        worker.abort();
    }

    /// Hidden models are left out of the merged listing.
    #[tokio::test]
    async fn hidden_models_leave_the_merged_listing() {
        let (url, _calls) = spawn_recording_backend().await;
        let state = new_test_state(vec![url]);
        arm_ollama_backend(&state, None);
        let names = |res: axum::response::Response| async move {
            let b = axum::body::to_bytes(res.into_body(), usize::MAX).await.expect("body");
            let v: serde_json::Value = serde_json::from_slice(&b).expect("json");
            v["models"]
                .as_array()
                .expect("models array")
                .iter()
                .map(|m| m["name"].as_str().unwrap_or("").to_string())
                .collect::<Vec<_>>()
        };
        let res = aggregate_model_list(&state, "/api/tags").await.expect("listing");
        assert_eq!(names(res).await, vec!["llama3".to_string()]);

        hide_models(&state, "LLAMA*", vec![]);
        let res = aggregate_model_list(&state, "/api/tags").await.expect("listing");
        assert!(names(res).await.is_empty());
    }

    /// One request end to end: per-tenant/model counters, latency
    /// histograms and token usage parsed from the backend's answer.
    #[tokio::test]
    async fn metrics_record_a_served_request() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let url = format!("http://{}", listener.local_addr().expect("addr"));
        tokio::spawn(async move {
            let app = axum::Router::new()
                .route(
                    "/api/tags",
                    axum::routing::get(|| async {
                        axum::Json(serde_json::json!({ "models": [{ "name": "llama3" }] }))
                    }),
                )
                .route(
                    "/api/chat",
                    axum::routing::post(|| async {
                        axum::Json(serde_json::json!({
                            "message": { "content": "hi" },
                            "done": true,
                            "prompt_eval_count": 7,
                            "eval_count": 9,
                            "prompt_eval_duration": 250_000_000u64,
                            "eval_duration": 300_000_000u64,
                        }))
                    }),
                );
            let _ = axum::serve(listener, app).await;
        });
        let state = new_test_state(vec![url.clone()]);
        arm_ollama_backend(&state, None);
        {
            let mut tenants = state.tenants.lock_or_recover();
            tenants.create_tenant("alice", "").expect("tenant");
            tenants
                .add_key("alice", Some("alice-key-123"), "laptop", false)
                .expect("key");
        }
        let worker = tokio::spawn(run_worker(state.clone()));

        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::AUTHORIZATION,
            "Bearer alice-key-123".parse().expect("header value"),
        );
        let res = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            proxy_handler(
                State(state.clone()),
                ConnectInfo("127.0.0.1:41030".parse().expect("addr")),
                Method::POST,
                headers,
                axum::extract::OriginalUri("/api/chat".parse().expect("uri")),
                Bytes::from_static(br#"{"model":"llama3","messages":[]}"#),
            ),
        )
        .await
        .expect("answered")
        .into_response();
        assert_eq!(res.status(), StatusCode::OK);
        let _ = axum::body::to_bytes(res.into_body(), usize::MAX).await;
        wait_for_completion(&state, 0).await;
        worker.abort();

        let backend = crate::metrics::backend_label(&url);
        let text = crate::metrics::render(&state);
        for line in [
            r#"llmherd_requests_total{tenant="alice",model="llama3",endpoint="/api/chat",outcome="ok"} 1"#.to_string(),
            format!(r#"llmherd_backend_responses_total{{tenant="alice",model="llama3",backend="{backend}",code="200"}} 1"#),
            format!(r#"llmherd_tokens_total{{tenant="alice",model="llama3",backend="{backend}",kind="prompt"}} 7"#),
            format!(r#"llmherd_tokens_total{{tenant="alice",model="llama3",backend="{backend}",kind="completion"}} 9"#),
            r#"llmherd_request_bytes_total{tenant="alice",model="llama3"} 32"#.to_string(),
            r#"llmherd_queue_wait_seconds_count{tenant="alice",model="llama3"} 1"#.to_string(),
            format!(r#"llmherd_request_duration_seconds_count{{model="llama3",backend="{backend}"}} 1"#),
            format!(r#"llmherd_backend_up{{backend="{backend}",api_type="Ollama"}} 1"#),
            r#"llmherd_tenant_key_tokens_total{tenant="alice",key="laptop",kind="completion"} 9"#.to_string(),
            r#"llmherd_tenant_key_tokens_total{tenant="alice",key="laptop",kind="prompt"} 7"#.to_string(),
            format!(r#"llmherd_backend_free_slots{{backend="{backend}"}} 1"#),
            // Speed from Ollama's durations: 9 tokens in 0.3 s = 30 tok/s.
            format!(r#"llmherd_generation_seconds_total{{tenant="alice",model="llama3",backend="{backend}"}} 0.3"#),
            format!(r#"llmherd_generation_tokens_total{{tenant="alice",model="llama3",backend="{backend}"}} 9"#),
            format!(r#"llmherd_prompt_seconds_total{{tenant="alice",model="llama3",backend="{backend}"}} 0.25"#),
            format!(r#"llmherd_prompt_eval_tokens_total{{tenant="alice",model="llama3",backend="{backend}"}} 7"#),
            format!(r#"llmherd_generation_speed_tokens_per_second_bucket{{model="llama3",backend="{backend}",le="30"}} 1"#),
            format!(r#"llmherd_generation_speed_tokens_per_second_bucket{{model="llama3",backend="{backend}",le="20"}} 0"#),
            // Not streamed: TTFT is the backend's prompt time.
            format!(r#"llmherd_time_to_first_token_seconds_sum{{tenant="alice",model="llama3",backend="{backend}"}} 0.25"#),
        ] {
            assert!(text.contains(&line), "missing: {line}\n{text}");
        }
    }

    /// Waiting requests are reported by tenant and model, with the age of
    /// the oldest; an offline backend has no free slots.
    #[test]
    fn queue_and_slot_gauges() {
        let state = new_test_state(vec!["http://127.0.0.1:9".into()]);
        state.backends.lock_or_recover()[0].available_models = Arc::new(set(&["llama3"]));
        let _rx = enqueue_llama_chat(&state, HeaderMap::new());
        state.backends.lock_or_recover()[0].is_online = false;
        let text = crate::metrics::render(&state);
        assert!(
            text.contains(r#"llmherd_queue_depth{tenant="tester",model="llama3"} 1"#),
            "{text}"
        );
        assert!(text.contains(r#"llmherd_queue_oldest_seconds{tenant="tester",model="llama3"} "#));
        assert!(text.contains(r#"llmherd_backend_free_slots{backend="127.0.0.1:9"} 0"#));
    }

    /// The dashboard's Waste column reads the snapshot's per-backend pairs, in backend
    /// order, straight from the accumulated counters — no history walk.
    #[test]
    fn capture_reports_waste_per_backend_in_backend_order() {
        let state = new_test_state(vec![
            "http://127.0.0.1:9".into(),
            "http://127.0.0.1:10".into(),
        ]);
        let timing = crate::stats::Timing {
            prefill: Some((20.0, 500)),
            waste_secs: Some(5.0),
            ..Default::default()
        };
        state.stats.record(crate::stats::Finished {
            session_key: None,
            kind: None,
            link: None,
            at_ms: crate::stats::now_ms(),
            tenant: "tester".into(),
            key: "none".into(),
            model: "llama3".into(),
            backend: Some("127.0.0.1:10".into()),
            outcome: "ok",
            session: None,
            session_label: None,
            priority: "normal",
            rid: None,
            tools: vec![],
            queue_wait: Some(0.1),
            stage: Default::default(),
            timing,
        });
        let snap = crate::snapshot::capture(&state, 0);
        assert_eq!(snap.backend_waste.len(), 2);
        assert_eq!(snap.backend_waste[0], (0.0, 0.0));
        assert_eq!(snap.backend_waste[1], (20.0, 5.0));
    }

    /// A backend that reports 2 slots runs two requests for the same
    /// (unlisted) model at once; with detection off it runs one at a time.
    #[tokio::test]
    async fn detected_slots_allow_parallel_requests() {
        async fn run(detect: bool) -> usize {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
            let url = format!("http://{}", listener.local_addr().expect("addr"));
            tokio::spawn(async move {
                let app = axum::Router::new()
                    .route(
                        "/api/tags",
                        axum::routing::get(|| async {
                            axum::Json(serde_json::json!({ "models": [{ "name": "llama3" }] }))
                        }),
                    )
                    .route(
                        "/api/chat",
                        axum::routing::post(|| async {
                            tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
                            axum::Json(serde_json::json!({ "done": true }))
                        }),
                    );
                let _ = axum::serve(listener, app).await;
            });
            let state = new_test_state(vec![url]);
            arm_ollama_backend(&state, None);
            state.backends.lock_or_recover()[0].detected_slots = Some(2);
            state
                .detect_slots
                .store(detect, std::sync::atomic::Ordering::Relaxed);
            let _a = enqueue_llama_chat(&state, HeaderMap::new());
            let _b = enqueue_llama_chat(&state, HeaderMap::new());
            let worker = tokio::spawn(run_worker(state.clone()));
            let mut peak = 0;
            for _ in 0..40 {
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                peak = peak.max(state.backends.lock_or_recover()[0].active_requests);
            }
            worker.abort();
            peak
        }
        assert_eq!(run(true).await, 2, "both slots used");
        assert_eq!(run(false).await, 1, "configured cap of 1");
    }

    #[test]
    fn olla_prefixes_are_stripped() {
        assert_eq!(strip_olla_prefix("/olla/openai/v1/chat/completions"), "/v1/chat/completions");
        assert_eq!(strip_olla_prefix("/olla/proxy/api/chat"), "/api/chat");
        assert_eq!(strip_olla_prefix("/olla/openaix/v1/models"), "/olla/openaix/v1/models");
        assert_eq!(strip_olla_prefix("/v1/models"), "/v1/models");
    }

    async fn call(state: &Arc<AppState>, path: &'static str, body: &'static [u8]) -> axum::response::Response {
        proxy_handler(
            State(state.clone()),
            ConnectInfo("127.0.0.1:41040".parse().expect("addr")),
            Method::POST,
            HeaderMap::new(),
            axum::extract::OriginalUri(path.parse().expect("uri")),
            Bytes::from_static(body),
        )
        .await
        .into_response()
    }

    /// Olla paths reach the same handling as the plain route (seen through
    /// the immediate 404 for a hidden model), but unknown routes behind the
    /// prefix stay closed.
    #[tokio::test]
    async fn olla_paths_route_like_plain_ones() {
        let state = new_test_state(vec!["http://127.0.0.1:9".into()]);
        state.backends.lock_or_recover()[0].available_models = Arc::new(set(&["llama3"]));
        hide_models(&state, "llama3", vec![]);
        let res = call(&state, "/olla/openai/v1/chat/completions", br#"{"model":"llama3"}"#).await;
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
        let b = axum::body::to_bytes(res.into_body(), usize::MAX).await.expect("body");
        let v: serde_json::Value = serde_json::from_slice(&b).expect("json");
        assert_eq!(v["error"]["code"], "model_not_found", "routed as /v1/chat/completions");

        let res = call(&state, "/olla/proxy/admin/models", b"").await;
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
        assert!(state.queues.lock_or_recover().is_empty());
    }

    /// An alias is resolved before routing: the backend receives the target
    /// model name, and the rest of the body is untouched.
    #[tokio::test]
    async fn model_alias_rewrites_the_request() {
        let state = new_test_state(vec!["http://127.0.0.1:9".into()]);
        let aliases: std::collections::BTreeMap<String, crate::config::AliasTargets> =
            [("Codex-Auto-Review".to_string(), crate::config::AliasTargets::Flat("llama3".into()))]
                .into_iter()
                .collect();
        state.set_model_aliases(Some(&aliases));

        let out = state.apply_model_alias(Bytes::from_static(
            br#"{"model":"codex-auto-review","messages":[{"role":"user","content":"hi"}],"stream":true}"#,
        ));
        let v: serde_json::Value = serde_json::from_slice(&out).expect("json");
        assert_eq!(v["model"], "llama3");
        assert_eq!(v["messages"][0]["content"], "hi");
        assert_eq!(v["stream"], true);

        // Not an alias: the exact bytes pass through.
        let body = Bytes::from_static(br#"{"model":"phi4",  "x":1}"#);
        assert_eq!(state.apply_model_alias(body.clone()), body);
    }

    /// A ranked alias answers the top tier that can serve now: the tier-1
    /// target while it has a free slot, the tier-2 target while tier 1 is
    /// full, and the emptiest target when two tie. Equal numbers share.
    #[test]
    fn ranked_alias_resolves_to_servable_target() {
        let state = new_test_state(vec!["http://a:1".into(), "http://b:2".into()]);
        {
            let mut bs = state.backends.lock_or_recover();
            bs[0].is_online = true;
            bs[0].available_models = Arc::new(set(&["big"]));
            bs[1].is_online = true;
            bs[1].available_models = Arc::new(set(&["small"]));
        }
        let ranked: std::collections::BTreeMap<String, u8> =
            [("big".to_string(), 1u8), ("small".to_string(), 2u8)]
                .into_iter()
                .collect();
        let aliases: std::collections::BTreeMap<String, crate::config::AliasTargets> =
            [("code".to_string(), crate::config::AliasTargets::Ranked(ranked))]
                .into_iter()
                .collect();
        state.set_model_aliases(Some(&aliases));

        assert_eq!(state.alias_target("code").as_deref(), Some("big"));
        // The tier-1 backend fills up: the tier-2 target answers.
        state.backends.lock_or_recover()[0].active_requests = 1;
        assert_eq!(state.alias_target("code").as_deref(), Some("small"));
        state.backends.lock_or_recover()[0].active_requests = 0;
        assert_eq!(state.alias_target("code").as_deref(), Some("big"));
        // Tied targets: the emptiest serves — with tier 1 full, the other one.
        let tied: std::collections::BTreeMap<String, u8> =
            [("big".to_string(), 1u8), ("small".to_string(), 1u8)]
                .into_iter()
                .collect();
        let aliases: std::collections::BTreeMap<String, crate::config::AliasTargets> =
            [("both".to_string(), crate::config::AliasTargets::Ranked(tied))]
                .into_iter()
                .collect();
        state.set_model_aliases(Some(&aliases));
        state.backends.lock_or_recover()[0].active_requests = 1;
        assert_eq!(state.alias_target("both").as_deref(), Some("small"));
    }

    /// Nothing can serve now (every backend offline): the first-ranked target
    /// answers and the request queues as usual — it is not dropped at resolve.
    #[test]
    fn alias_falls_through_when_nothing_can_serve() {
        let state = new_test_state(vec!["http://a:1".into(), "http://b:2".into()]);
        let ranked: std::collections::BTreeMap<String, u8> =
            [("big".to_string(), 1u8), ("small".to_string(), 2u8)]
                .into_iter()
                .collect();
        let aliases: std::collections::BTreeMap<String, crate::config::AliasTargets> =
            [("code".to_string(), crate::config::AliasTargets::Ranked(ranked))]
                .into_iter()
                .collect();
        state.set_model_aliases(Some(&aliases));
        // Offline from the start (new_test_state marks backends offline).
        assert_eq!(state.alias_target("code").as_deref(), Some("big"));
    }

    /// A flat alias onto a hidden model keeps today's outcome: the resolution
    /// runs first, and the hidden check answers 404 for the resolved name.
    #[tokio::test]
    async fn flat_alias_and_hidden_target_resolution_unchanged() {
        let state = new_test_state(vec!["http://127.0.0.1:9".into()]);
        state.backends.lock_or_recover()[0].available_models = Arc::new(set(&["llama3:latest"]));
        hide_models(&state, "llama3:latest", vec![]);
        let aliases: std::collections::BTreeMap<String, crate::config::AliasTargets> =
            [("short".to_string(), crate::config::AliasTargets::Flat("llama3:latest".into()))]
                .into_iter()
                .collect();
        state.set_model_aliases(Some(&aliases));
        assert!(state.model_blocked("llama3:latest"), "the target is hidden");

        let res = proxy_handler(
            State(state.clone()),
            ConnectInfo("127.0.0.1:41020".parse().expect("addr")),
            Method::POST,
            HeaderMap::new(),
            axum::extract::OriginalUri("/v1/chat/completions".parse().expect("uri")),
            Bytes::from_static(br#"{"model":"short","messages":[]}"#),
        )
        .await
        .into_response();
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
        let body = axum::body::to_bytes(res.into_body(), usize::MAX).await.expect("body");
        let v: serde_json::Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(v["error"]["code"], "model_not_found");
    }

    /// The fallback (settings.fallback_model): off by default; an ask nothing
    /// online serves runs under the fallback and the swap is recorded; a
    /// served name is left alone.
    #[tokio::test]
    async fn fallback_model_serves_unserved_request() {
        let (url, calls) = spawn_recording_backend().await;
        let state = new_test_state(vec![url]);
        arm_ollama_backend(&state, None); // online, listing "llama3"

        // Off by default: an unserved ask stays itself.
        assert_eq!(state.fallback_target("ghost:9b"), None);
        state.set_fallback_model(Some("llama3"));
        assert_eq!(state.fallback_target("ghost:9b").as_deref(), Some("llama3"));
        assert_eq!(state.fallback_target("llama3"), None, "a served name is left alone");

        let worker = tokio::spawn(run_worker(state.clone()));
        let res = proxy_handler(
            State(state.clone()),
            ConnectInfo("127.0.0.1:41030".parse().expect("addr")),
            Method::POST,
            HeaderMap::new(),
            axum::extract::OriginalUri("/api/chat".parse().expect("uri")),
            Bytes::from_static(br#"{"model":"ghost:9b","messages":[]}"#),
        )
        .await
        .into_response();
        assert_eq!(res.status(), StatusCode::OK);
        let _ = axum::body::to_bytes(res.into_body(), usize::MAX).await;
        worker.abort();
        assert!(calls.lock_or_recover().iter().any(|(p, _)| p == "/api/chat"));
    }

    /// The fallback may name an alias: that alias's top-ranked target answers,
    /// and the fallback is applied once — a fallback never fires a second time.
    #[tokio::test]
    async fn fallback_may_name_an_alias_once() {
        let state = new_test_state(vec!["http://a:1".into()]);
        state.backends.lock_or_recover()[0].is_online = true;
        state.backends.lock_or_recover()[0].available_models = Arc::new(set(&["small"]));
        let aliases: std::collections::BTreeMap<String, crate::config::AliasTargets> = [
            (
                "code".to_string(),
                crate::config::AliasTargets::Flat("small".into()),
            ),
        ]
        .into_iter()
        .collect();
        state.set_model_aliases(Some(&aliases));
        state.set_fallback_model(Some("code"));
        assert_eq!(state.fallback_target("ghost:9b").as_deref(), Some("small"));
        // A fallback naming a model nobody lists still applies — once: the
        // request then follows the normal path under that name.
        state.set_fallback_model(Some("elsewhere"));
        assert_eq!(state.fallback_target("ghost:9b").as_deref(), Some("elsewhere"));
    }

    /// A hidden model keeps its immediate 404 with a fallback set: a hide rule
    /// is an explicit operator "no".
    #[tokio::test]
    async fn hidden_model_still_404_with_fallback() {
        let state = new_test_state(vec!["http://127.0.0.1:9".into()]);
        state.backends.lock_or_recover()[0].available_models = Arc::new(set(&["llama3:latest"]));
        hide_models(&state, "llama3:latest", vec![]);
        state.set_fallback_model(Some("llama3:latest"));
        let res = proxy_handler(
            State(state.clone()),
            ConnectInfo("127.0.0.1:41030".parse().expect("addr")),
            Method::POST,
            HeaderMap::new(),
            axum::extract::OriginalUri("/v1/chat/completions".parse().expect("uri")),
            Bytes::from_static(br#"{"model":"llama3:latest","messages":[]}"#),
        )
        .await
        .into_response();
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
    }

    /// A ranked alias drops a hidden target like a full one: the hidden tier-1
    /// model cannot serve now, so the tier-2 target answers.
    #[test]
    fn ranked_alias_drops_a_hidden_target() {
        let state = new_test_state(vec!["http://a:1".into(), "http://b:2".into()]);
        {
            let mut bs = state.backends.lock_or_recover();
            bs[0].is_online = true;
            bs[0].available_models = Arc::new(set(&["big"]));
            bs[1].is_online = true;
            bs[1].available_models = Arc::new(set(&["small"]));
        }
        let ranked: std::collections::BTreeMap<String, u8> =
            [("big".to_string(), 1u8), ("small".to_string(), 2u8)]
                .into_iter()
                .collect();
        let aliases: std::collections::BTreeMap<String, crate::config::AliasTargets> =
            [("code".to_string(), crate::config::AliasTargets::Ranked(ranked))]
                .into_iter()
                .collect();
        state.set_model_aliases(Some(&aliases));
        assert_eq!(state.alias_target("code").as_deref(), Some("big"));
        hide_models(&state, "big", vec![]);
        assert_eq!(state.alias_target("code").as_deref(), Some("small"));
    }

    /// A fallback the policy hides everywhere is refused: the request follows
    /// the normal path instead of running under a name the operator said no to.
    #[test]
    fn a_hidden_fallback_is_refused() {
        let state = new_test_state(vec!["http://a:1".into()]);
        state.backends.lock_or_recover()[0].is_online = true;
        state.backends.lock_or_recover()[0].available_models = Arc::new(set(&["llama3"]));
        state.set_fallback_model(Some("llama3"));
        assert_eq!(state.fallback_target("ghost:9b").as_deref(), Some("llama3"));
        hide_models(&state, "llama3", vec![]);
        assert_eq!(state.fallback_target("ghost:9b"), None);
    }

    /// Metrics and the request's log rows keep the name the client asked for;
    /// only the backend sees the fallback's name (the recording backend here
    /// serves anything, so the request completes under the fallback).
    #[tokio::test]
    async fn fallback_keeps_the_requested_name_in_the_log() {
        let (url, _calls) = spawn_recording_backend().await;
        let state = new_test_state(vec![url]);
        arm_ollama_backend(&state, None); // online, listing "llama3"
        state.set_fallback_model(Some("llama3"));
        let worker = tokio::spawn(run_worker(state.clone()));
        let res = proxy_handler(
            State(state.clone()),
            ConnectInfo("127.0.0.1:41031".parse().expect("addr")),
            Method::POST,
            HeaderMap::new(),
            axum::extract::OriginalUri("/api/chat".parse().expect("uri")),
            Bytes::from_static(br#"{"model":"ghost:9b","messages":[]}"#),
        )
        .await
        .into_response();
        assert_eq!(res.status(), StatusCode::OK);
        let _ = axum::body::to_bytes(res.into_body(), usize::MAX).await;
        worker.abort();
        // The OUT row names the ask, and a CTL row records the swap.
        let logs = state.logs.lock_or_recover();
        assert!(
            logs.iter()
                .any(|e| e.dir == "OUT" && e.model.as_deref() == Some("ghost:9b")),
            "log rows keep the requested name"
        );
        assert!(
            logs.iter().any(|e| e.dir == "CTL" && e.info.contains("fallback")),
            "a note beside the request records the fallback"
        );
    }

    /// An aliased request reaches the backend as valid JSON even though the
    /// rewritten body is longer than the client's `Content-Length`.
    #[tokio::test]
    async fn aliased_request_is_forwarded_with_its_new_length() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let url = format!("http://{}", listener.local_addr().expect("addr"));
        tokio::spawn(async move {
            let app = axum::Router::new()
                .route(
                    "/api/tags",
                    axum::routing::get(|| async {
                        axum::Json(serde_json::json!({ "models": [{ "name": "a-longer-model-name" }] }))
                    }),
                )
                .route(
                    "/api/chat",
                    axum::routing::post(|body: Bytes| async move {
                        match serde_json::from_slice::<serde_json::Value>(&body) {
                            Ok(v) => (StatusCode::OK, v["model"].to_string()),
                            Err(e) => (StatusCode::BAD_REQUEST, e.to_string()),
                        }
                    }),
                );
            let _ = axum::serve(listener, app).await;
        });
        let state = new_test_state(vec![url]);
        arm_ollama_backend(&state, None);
        let aliases: std::collections::BTreeMap<String, crate::config::AliasTargets> =
            [
                (
                    "short".to_string(),
                    crate::config::AliasTargets::Flat("a-longer-model-name".into()),
                ),
            ]
            .into_iter()
            .collect();
        state.set_model_aliases(Some(&aliases));
        let worker = tokio::spawn(run_worker(state.clone()));

        let body = Bytes::from_static(br#"{"model":"short","messages":[]}"#);
        let mut headers = HeaderMap::new();
        headers.insert(axum::http::header::CONTENT_LENGTH, body.len().into());
        headers.insert("x-user-id", "alias-test".parse().expect("header value"));
        let res = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            proxy_handler(
                State(state.clone()),
                ConnectInfo("127.0.0.1:41031".parse().expect("addr")),
                Method::POST,
                headers,
                axum::extract::OriginalUri("/api/chat".parse().expect("uri")),
                body,
            ),
        )
        .await
        .expect("answered")
        .into_response();
        let status = res.status();
        let text = axum::body::to_bytes(res.into_body(), usize::MAX).await.expect("body");
        worker.abort();
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&text));
        assert_eq!(&text[..], br#""a-longer-model-name""#);
    }

    /// Without a key or X-User-ID a request is `ip-<address>`; with
    /// `ip_identity` off it shares `anonymous`.
    #[tokio::test]
    async fn ip_identity_for_unidentified_requests() {
        let state = new_test_state(vec!["http://127.0.0.1:9".into()]);
        state.backends.lock_or_recover()[0].available_models = Arc::new(set(&["llama3"]));
        hide_models(&state, "llama3", vec![]);
        let _ = call(&state, "/api/chat", br#"{"model":"llama3"}"#).await;
        state
            .ip_identity
            .store(false, std::sync::atomic::Ordering::Relaxed);
        let _ = call(&state, "/api/chat", br#"{"model":"llama3"}"#).await;
        let text = crate::metrics::render(&state);
        assert!(text.contains(r#"tenant="ip-127.0.0.1",model="llama3",endpoint="/api/chat",outcome="hidden_model"} 1"#), "{text}");
        assert!(text.contains(r#"tenant="anonymous",model="llama3",endpoint="/api/chat",outcome="hidden_model"} 1"#), "{text}");
    }

    // -- Scheduler-tier integration tests ------------------------------------
    //
    // Each test stands up tiny local HTTP mocks (real TCP listeners on
    // 127.0.0.1:0) that mimic what a backend reports to the health probes,
    // and pre-sets state.backends to exactly the state those probe answers
    // produce BEFORE spawning the worker: the first probe cycle runs
    // immediately and overwrites backend state via apply_probe, so the
    // scenario the scheduler sees is the same whether or not that cycle
    // lands before the selection. Selection is observed via state.backends.

    /// Tiny backend mock: for every accepted connection it reads the
    /// request line and answers by path —
    ///  - the listing paths named in `listing` → 200 + their body
    ///  - `/v1/models` / `/api/tags` NOT named there → that backend's own 404,
    ///    verbatim (a Laya-style server has no model-listing route at all)
    ///  - GET /api/v1/models → 200 + LM Studio native list, or 404 when None
    ///  - GET /api/ps → 200 + LM Studio-style rejection (remembered as a bad
    ///    endpoint by the health loop)
    ///  - anything else (the actual proxied POST) → 200 {"ok":true}, quickly
    ///
    /// Returns (URL, abort handle of the accept loop).
    async fn spawn_mock_listing(
        listing: &[(&str, &str)],
        native_models: Option<&str>,
    ) -> (String, tokio::task::AbortHandle) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listing: Vec<(String, String)> = listing
            .iter()
            .map(|(p, b)| (p.to_string(), b.to_string()))
            .collect();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock backend");
        let url = format!("http://{}", listener.local_addr().expect("mock local addr"));
        let native = native_models.map(|s| s.to_string());
        let handle = tokio::spawn(async move {
            loop {
                let (mut sock, _) = match listener.accept().await {
                    Ok(pair) => pair,
                    Err(_) => break, // accept loop aborted
                };
                let listing = listing.clone();
                let native = native.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 8192];
                    let n = match sock.read(&mut buf).await {
                        Ok(n) if n > 0 => n,
                        _ => return,
                    };
                    let request = String::from_utf8_lossy(&buf[..n]);
                    let path = request
                        .lines()
                        .next()
                        .unwrap_or("")
                        .split_whitespace()
                        .nth(1)
                        .unwrap_or("");
                    let (status, body) = match path {
                        "/v1/models" | "/api/tags" => match listing
                            .iter()
                            .find(|(p, _)| *p == path)
                            .map(|(_, body)| body.clone())
                        {
                            Some(json) => ("200 OK", json),
                            None => ("404 Not Found", r#"{"detail":"Not Found"}"#.to_string()),
                        },
                        "/api/v1/models" => match &native {
                            Some(json) => ("200 OK", json.clone()),
                            None => ("404 Not Found", r#"{"detail":"Not Found"}"#.to_string()),
                        },
                        "/api/ps" => (
                            "200 OK",
                            r#"{"error":"Unexpected endpoint or method."}"#.to_string(),
                        ),
                        _ => ("200 OK", r#"{"ok":true}"#.to_string()),
                    };
                    let response = format!(
                        "HTTP/1.1 {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                        status,
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(response.as_bytes()).await;
                    let _ = sock.flush().await;
                });
            }
        });
        (url, handle.abort_handle())
    }

    async fn spawn_mock_backend(
        v1_models: &str,
        native_models: Option<&str>,
    ) -> (String, tokio::task::AbortHandle) {
        spawn_mock_listing(
            &[
                ("/v1/models", v1_models),
                // What a non-Ollama backend answers Ollama's listing route with
                // (the health loop remembers it as a bad endpoint).
                ("/api/tags", r#"{"error":"Unexpected endpoint or method."}"#),
            ],
            native_models,
        )
        .await
    }

    /// A Laya-style backend: it serves `/v1/systemone` and answers nothing that
    /// identifies its models, so BOTH listing routes get its own 404.
    async fn spawn_mock_backend_without_listing() -> (String, tokio::task::AbortHandle) {
        spawn_mock_listing(&[], None).await
    }

    /// LM Studio backend scenario shared by the tier tests: ovisocr2 loaded,
    /// qwen listed but not loaded (probe answers that reproduce exactly this
    /// state, loaded_state_known = true).
    const OVISOCR2_V1_MODELS: &str =
        r#"{"data":[{"id":"qwen3.8-27b"},{"id":"ovisocr2@q4_k_m"}]}"#;
    const OVISOCR2_NATIVE: &str = r#"{"models":[{"key":"ovisocr2@q4_k_m","display_name":"OvisOCR2","loaded_instances":[{"id":"ovisocr2@q4_k_m"}]}]}"#;
    /// OpenAI-style list for the second backend in each scenario.
    const QWEN_V1_MODELS: &str = r#"{"data":[{"id":"qwen3.8-27b"}]}"#;

    /// Marks `b` as an online LM Studio backend with the given available /
    /// loaded model sets and native model list — exactly the state the
    /// matching mock's probe answers produce.
    fn lmstudio_backend_state(
        b: &mut BackendStatus,
        available: &[&str],
        loaded: &[&str],
        native: Vec<LmModelInfo>,
    ) {
        b.is_online = true;
        b.api_type = BackendApiType::Both;
        b.available_models = Arc::new(set(available));
        b.loaded_models = Arc::new(set(loaded));
        b.loaded_state_known = true;
        b.lmstudio = true;
        b.native_models = Arc::new(native);
    }

    /// One LM Studio native-list entry with a loaded instance (id == key).
    fn lm_native_loaded(key: &str, display: &str) -> Vec<LmModelInfo> {
        vec![LmModelInfo {
            key: key.to_string(),
            display_name: Some(display.to_string()),
            loaded_instance_ids: vec![key.to_string()],
        }]
    }

    /// Two-backend test AppState (same shape as the one in
    /// `stuck_request_fails_fast_with_503`).
    fn new_test_state(urls: Vec<String>) -> Arc<AppState> {
        new_test_state_with_budget(urls, 512 * 1024 * 1024)
    }

    fn new_test_state_with_budget(urls: Vec<String>, max_queued_bytes: u64) -> Arc<AppState> {
        let backends = urls.into_iter().map(|u| (u, None)).collect();
        Arc::new(AppState::new(
            backends,
            5,     // request timeout
            86400, // load keep alive
            1,     // stuck_timeout: fail fast after 1s
            1,     // max concurrent per backend
            "appconf.yaml".into(),
            Vec::new(),
            crate::convlog::ConvLogger::disabled(),
            65_536,
            max_queued_bytes,
        ))
    }

    /// Enqueue one `POST /v1/chat/completions` request for `qwen3.8-27b`
    /// under user "tester" (full Task construction copied from
    /// `stuck_request_fails_fast_with_503`). Returns the receiver — keep it
    /// alive for the test's duration so the worker doesn't drop the request
    /// as client-gone.
    fn enqueue_qwen_request(state: &Arc<AppState>) -> mpsc::Receiver<ResponsePart> {
        let (tx, rx) = mpsc::channel(32);
        let body = Bytes::from(r#"{"model":"qwen3.8-27b","messages":[]}"#);
        state
            .queued_bytes
            .fetch_add(body.len() as u64, std::sync::atomic::Ordering::Relaxed);
        state
            .queues
            .lock_or_recover()
            .entry("tester".to_string())
            .or_default()
            .push_back(Task {
                kind: None,
                link: None,
                method: Method::POST,
                queue_ms: crate::convlog::now_unix_millis(),
                conv_key: "t·1".into(),
                tools: vec![],
                path: "/v1/chat/completions".into(),
                headers: HeaderMap::new(),
                body,
                responder: tx,
                requested_model: Some("qwen3.8-27b".to_string()),
        asked_model: None,
                stuck_warned: false,
                cache_passes: 0,
                queued_at: std::time::Instant::now(),
                key_label: None,
                session_key: None,
                session_label: None,
                priority: Default::default(),
            rid: 1,
            redact_text: false,
            });
        rx
    }

    /// Poll state.backends every 100 ms (10 s overall) until exactly one
    /// backend has taken the single enqueued request: in-flight
    /// (`active_requests == 1`) or completed (`processed_count == 1`). The
    /// mock answers instantly, so the in-flight window is shorter than the
    /// poll interval; the stable completion counter is the reliable signal.
    /// Returns the backend index that took the request.
    async fn wait_for_picked_backend(state: &Arc<AppState>) -> Option<usize> {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let signals: Vec<usize> = state
                    .backends
                    .lock_or_recover()
                    .iter()
                    .map(|b| b.active_requests + b.processed_count)
                    .collect();
                let total: usize = signals.iter().sum();
                if total == 1 {
                    // Only one request exists, so the signal is on one backend.
                    return signals.into_iter().position(|s| s == 1);
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        })
        .await
        .ok()
        .flatten()
    }

    /// Wait until the picked backend has completed the request
    /// (`processed_count == 1` is stable; the in-flight counter is back to 0).
    async fn wait_for_completion(state: &Arc<AppState>, idx: usize) {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let (processed, active) = {
                    let b = &state.backends.lock_or_recover()[idx];
                    (b.processed_count, b.active_requests)
                };
                if processed == 1 && active == 0 {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("picked backend never completed the request");
    }

    /// Tier 1: an eligible backend where the requested model is LOADED wins
    /// over an eligible backend that only lists it (routing there would
    /// evict the other's loaded model).
    #[tokio::test]
    async fn tier1_routes_to_backend_with_model_loaded() {
        // backend0: LM Studio with ovisocr2 loaded; backend1: LM Studio
        // with qwen loaded.
        let mock0 = spawn_mock_backend(OVISOCR2_V1_MODELS, Some(OVISOCR2_NATIVE)).await;
        let mock1 = spawn_mock_backend(
            QWEN_V1_MODELS,
            Some(
                r#"{"models":[{"key":"unsloth/qwen3.8-27b@q8_0","display_name":"Qwen3.8 27B","loaded_instances":[{"id":"unsloth/qwen3.8-27b@q8_0"}]}]}"#,
            ),
        )
        .await;

        let state = new_test_state(vec![mock0.0.clone(), mock1.0.clone()]);

        // Same state the mocks' probe answers produce: the immediate first
        // health cycle may run and apply them without changing the scenario.
        {
            let mut backends = state.backends.lock_or_recover();
            lmstudio_backend_state(
                &mut backends[0],
                &["qwen3.8-27b", "ovisocr2@q4_k_m"],
                &["ovisocr2@q4_k_m"],
                lm_native_loaded("ovisocr2@q4_k_m", "OvisOCR2"),
            );
            lmstudio_backend_state(
                &mut backends[1],
                &["qwen3.8-27b"],
                &["unsloth/qwen3.8-27b@q8_0"],
                lm_native_loaded("unsloth/qwen3.8-27b@q8_0", "Qwen3.8 27B"),
            );
        }

        let _rx = enqueue_qwen_request(&state);
        let worker = tokio::spawn(run_worker(state.clone()));

        // qwen is loaded on backend1 (tier 1); backend0 would have to evict
        // ovisocr2 — the request must go to backend1.
        let picked = wait_for_picked_backend(&state)
            .await
            .expect("no backend picked up the request within 10s");
        assert_eq!(picked, 1);
        wait_for_completion(&state, picked).await;
        {
            let backends = state.backends.lock_or_recover();
            assert_eq!(backends[1].processed_count, 1);
            assert_eq!(backends[0].processed_count, 0);
        }

        worker.abort();
        mock0.1.abort();
        mock1.1.abort();
    }

    /// Tier 1: a backend that does not report loaded state at all
    /// (vLLM-style: no /api/ps or /api/v1/models) counts as READY when it
    /// lists the requested model, and is preferred over a backend that
    /// would have to evict a loaded model.
    #[tokio::test]
    async fn tier1_treats_unknown_loaded_state_as_ready() {
        // backend0: LM Studio with ovisocr2 loaded; backend1: vLLM-style
        // (404 on the native list, so loaded state stays unknown).
        let mock0 = spawn_mock_backend(OVISOCR2_V1_MODELS, Some(OVISOCR2_NATIVE)).await;
        let mock1 = spawn_mock_backend(QWEN_V1_MODELS, None).await;

        let state = new_test_state(vec![mock0.0.clone(), mock1.0.clone()]);
        {
            let mut backends = state.backends.lock_or_recover();
            lmstudio_backend_state(
                &mut backends[0],
                &["qwen3.8-27b", "ovisocr2@q4_k_m"],
                &["ovisocr2@q4_k_m"],
                lm_native_loaded("ovisocr2@q4_k_m", "OvisOCR2"),
            );
            // vLLM-style: lists the model, reports no loaded state.
            backends[1].is_online = true;
            backends[1].api_type = BackendApiType::OpenAi;
            backends[1].available_models = Arc::new(set(&["qwen3.8-27b"]));
            backends[1].loaded_models = Arc::default();
            backends[1].loaded_state_known = false;
            backends[1].lmstudio = false;
            backends[1].native_models = Arc::default();
        }

        let _rx = enqueue_qwen_request(&state);
        let worker = tokio::spawn(run_worker(state.clone()));

        // Unknown loaded state implies ready: backend1 is tier 1 even though
        // it cannot prove qwen is resident.
        let picked = wait_for_picked_backend(&state)
            .await
            .expect("no backend picked up the request within 10s");
        assert_eq!(picked, 1);
        wait_for_completion(&state, picked).await;
        {
            let backends = state.backends.lock_or_recover();
            assert_eq!(backends[1].processed_count, 1);
            assert_eq!(backends[0].processed_count, 0);
        }

        worker.abort();
        mock0.1.abort();
        mock1.1.abort();
    }

    /// Tier 2: a backend that reports loaded state but has nothing loaded
    /// (cold — loading the requested model evicts nothing) is preferred
    /// over an eligible backend with a different model loaded.
    #[tokio::test]
    async fn tier2_prefers_cold_backend_over_loaded_other() {
        // backend0: LM Studio with ovisocr2 loaded; backend1: cold LM Studio
        // (native list is empty: state known, nothing loaded).
        let mock0 = spawn_mock_backend(OVISOCR2_V1_MODELS, Some(OVISOCR2_NATIVE)).await;
        let mock1 = spawn_mock_backend(QWEN_V1_MODELS, Some(r#"{"models":[]}"#)).await;

        let state = new_test_state(vec![mock0.0.clone(), mock1.0.clone()]);
        {
            let mut backends = state.backends.lock_or_recover();
            lmstudio_backend_state(
                &mut backends[0],
                &["qwen3.8-27b", "ovisocr2@q4_k_m"],
                &["ovisocr2@q4_k_m"],
                lm_native_loaded("ovisocr2@q4_k_m", "OvisOCR2"),
            );
            lmstudio_backend_state(&mut backends[1], &["qwen3.8-27b"], &[], Vec::new());
        }

        let _rx = enqueue_qwen_request(&state);
        let worker = tokio::spawn(run_worker(state.clone()));

        // No backend has qwen loaded; the cold backend1 is tier 2 and wins
        // over backend0, whose ovisocr2 would be evicted.
        let picked = wait_for_picked_backend(&state)
            .await
            .expect("no backend picked up the request within 10s");
        assert_eq!(picked, 1);
        wait_for_completion(&state, picked).await;
        {
            let backends = state.backends.lock_or_recover();
            assert_eq!(backends[1].processed_count, 1);
            assert_eq!(backends[0].processed_count, 0);
        }

        worker.abort();
        mock0.1.abort();
        mock1.1.abort();
    }

    /// Tier 3: when every eligible backend has a different model loaded and
    /// none is cold or ready, on-demand loading (which may evict the loaded
    /// model) is preserved as the last resort. Offline backends never enter
    /// the eligible set.
    #[tokio::test]
    async fn tier3_last_resort_on_demand_load() {
        let mock0 = spawn_mock_backend(OVISOCR2_V1_MODELS, Some(OVISOCR2_NATIVE)).await;
        // A port that was just closed: the "offline" backend never answers a
        // probe, so the immediate first health cycle keeps it offline.
        let offline_url = {
            let l = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind temp listener");
            let addr = l.local_addr().expect("temp addr");
            drop(l);
            format!("http://{}", addr)
        };

        let state = new_test_state(vec![mock0.0.clone(), offline_url]);
        {
            let mut backends = state.backends.lock_or_recover();
            lmstudio_backend_state(
                &mut backends[0],
                &["qwen3.8-27b", "ovisocr2@q4_k_m"],
                &["ovisocr2@q4_k_m"],
                lm_native_loaded("ovisocr2@q4_k_m", "OvisOCR2"),
            );
            lmstudio_backend_state(
                &mut backends[1],
                &["qwen3.8-27b", "ovisocr2@q4_k_m"],
                &["ovisocr2@q4_k_m"],
                lm_native_loaded("ovisocr2@q4_k_m", "OvisOCR2"),
            );
            backends[1].is_online = false; // not eligible
        }

        let _rx = enqueue_qwen_request(&state);
        let worker = tokio::spawn(run_worker(state.clone()));

        // Only backend0 is eligible and it has ovisocr2 loaded — qwen is
        // served there via on-demand load (last-resort tier), not dropped.
        let picked = wait_for_picked_backend(&state)
            .await
            .expect("no backend picked up the request within 10s");
        assert_eq!(picked, 0);
        wait_for_completion(&state, picked).await;
        {
            let backends = state.backends.lock_or_recover();
            assert_eq!(backends[0].processed_count, 1);
            assert_eq!(backends[1].processed_count, 0);
            assert!(!backends[1].is_online);
        }

        worker.abort();
        mock0.1.abort();
    }

    /// Accept connections and never answer them — a backend that is reachable
    /// but black-holed, the case a probe must not wait out at the inference
    /// timeout. Returns (url, abort handle of the accept loop).
    async fn spawn_black_holed_backend() -> (String, tokio::task::AbortHandle) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind black-holed backend");
        let url = format!("http://{}", listener.local_addr().expect("local addr"));
        let handle = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((sock, _)) = listener.accept().await {
                held.push(sock); // hold the connection open, answer nothing
            }
        });
        (url, handle.abort_handle())
    }

    /// Read a finished response's JSON body.
    async fn response_json(res: axum::response::Response) -> serde_json::Value {
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .expect("read response body");
        serde_json::from_slice(&bytes).expect("response is JSON")
    }

    #[test]
    fn fair_share_decays_and_charges_every_dispatch() {
        let now = std::time::Instant::now();
        let mut u = FairShare::new(now);
        assert_eq!(u.value_at(now), 0.0);

        u.charge(now);
        assert!((u.value_at(now) - 1.0).abs() < 1e-9);
        // One half-life on, that unit of load counts half.
        let half = now + FAIR_SHARE_HALF_LIFE;
        assert!((u.value_at(half) - 0.5).abs() < 1e-9);

        // `touch` marks the user as seen without adding load.
        let mut v = FairShare::new(now);
        v.charge(now);
        v.touch(half);
        assert!((v.value_at(half) - 0.5).abs() < 1e-9);
        assert_eq!(v.last_seen(), half);
    }

    #[test]
    fn slot_reserve_privileges_only_a_recent_session() {
        let k = key("thread", "m");
        let other = key("other", "m");
        let now = std::time::Instant::now();
        let entry = |at: std::time::Instant, gaps: &[u64], chain: u16| {
            let mut e = SlotReserve::new(at);
            for g in gaps {
                e.push_gap(std::time::Duration::from_millis(*g));
            }
            e.chain = chain;
            e
        };
        let reserved =
            HashMap::from([(k.clone(), entry(now - std::time::Duration::from_secs(3), &[], 0))]);
        // A session that finished a turn inside the window goes first.
        assert!(slot_reserved(Some(&k), &reserved, now));
        // Everything else is ordinary traffic.
        assert!(!slot_reserved(Some(&other), &reserved, now));
        assert!(!slot_reserved(None, &reserved, now));
        // Past the window the session lost its claim on the slot.
        assert!(!slot_reserved(
            Some(&k),
            &reserved,
            now + std::time::Duration::from_secs(5)
        ));
        // A session whose worst recent pause was 20 s stays privileged 12 s
        // after its last turn (window 30 s); the unmeasured default is 5 s.
        let slow = HashMap::from([(
            k.clone(),
            entry(now - std::time::Duration::from_secs(12), &[500, 20_000], 0),
        )]);
        assert!(slot_reserved(Some(&k), &slow, now));
        // ... and a snappy one (worst pause 0.1 s -> 2 s floor) is not.
        let fast = HashMap::from([(
            k.clone(),
            entry(now - std::time::Duration::from_secs(3), &[100], 0),
        )]);
        assert!(!slot_reserved(Some(&k), &fast, now));
        // The consecutive-win cap forces an ordinary round at the limit.
        let chained = HashMap::from([(
            k.clone(),
            entry(now - std::time::Duration::from_secs(1), &[], SLOT_RESERVE_CHAIN),
        )]);
        assert!(!slot_reserved(Some(&k), &chained, now));
    }

    #[test]
    fn reservation_bookkeeping_follows_the_observed_gaps() {
        let state = new_test_state(vec!["http://127.0.0.1:9".into()]);
        let k = key("thread", "m");
        // Scripted clock: completions land one second apart, so every
        // observed turnaround is 1 s until the scripted 20 s pause.
        let c = std::time::Instant::now();
        state
            .slot_reserve
            .lock_or_recover()
            .insert(k.clone(), SlotReserve::new(c));
        for turn in 1..=3u64 {
            note_follow_up(state.as_ref(), &k, c + std::time::Duration::from_secs(turn));
            let mut table = state.slot_reserve.lock_or_recover();
            let e = table.get_mut(&k).unwrap();
            assert_eq!(e.chain, turn as u16, "reserved win each turn");
            assert_eq!(e.gap_pct(100), Some(std::time::Duration::from_secs(1)));
            e.at = c + std::time::Duration::from_secs(turn); // the completion
        }
        // A 20 s pause exceeds the 2 s floor window: chain resets and the
        // worst gap adopts it (window would now be 30 s, clamped) ...
        note_follow_up(state.as_ref(), &k, c + std::time::Duration::from_secs(23));
        let e = state.slot_reserve.lock_or_recover()[&k].clone();
        assert_eq!(e.chain, 0, "a dispatch outside the window breaks the chain");
        assert_eq!(e.gap_pct(100), Some(std::time::Duration::from_secs(20)));
        assert_eq!(reorder_window(&e), SLOT_RESERVE_MAX);
        // ... while the hold, sized by the typical gap, stays short: p80 of
        // [1, 1, 1, 20] s is 20 s here, but one more fast turn brings it back.
        let mut e2 = e.clone();
        for _ in 0..4 {
            e2.push_gap(std::time::Duration::from_millis(800));
        }
        assert_eq!(hold_window(&e2), std::time::Duration::from_millis(1500));
        // A gap past SLOT_GAP_IGNORE is a new engagement: not recorded.
        let before = e2.gaps_len;
        state.slot_reserve.lock_or_recover().insert(k.clone(), e2);
        note_follow_up(state.as_ref(), &k, c + SLOT_GAP_IGNORE + std::time::Duration::from_secs(30));
        assert_eq!(state.slot_reserve.lock_or_recover()[&k].gaps_len, before);
    }

    #[test]
    fn windows_track_the_sessions_own_turnaround() {
        let at = std::time::Instant::now();
        let with = |gaps: &[u64]| {
            let mut e = SlotReserve::new(at);
            for g in gaps {
                e.push_gap(std::time::Duration::from_millis(*g));
            }
            e
        };
        // Nothing measured: the reference-fleet default for both.
        assert_eq!(reorder_window(&with(&[])), SLOT_RESERVE);
        assert_eq!(hold_window(&with(&[])), SLOT_RESERVE);
        // Reorder: 1.5x the worst gap, clamped 2..30 s.
        assert_eq!(reorder_window(&with(&[2_000])), std::time::Duration::from_secs(3));
        assert_eq!(reorder_window(&with(&[1])), SLOT_RESERVE_MIN);
        assert_eq!(reorder_window(&with(&[60_000])), SLOT_RESERVE_MAX);
        // Hold: 1.5x the p80 gap, clamped 1..10 s. One 3-minute build among
        // fast turns does not stretch the hold (it does stretch the reorder).
        let mostly_fast = with(&[400, 500, 600, 700, 800, 400, 500, 600, 700, 180_000]);
        assert_eq!(hold_window(&mostly_fast), std::time::Duration::from_millis(1050));
        assert_eq!(reorder_window(&mostly_fast), SLOT_RESERVE_MAX);
        assert_eq!(hold_window(&with(&[100])), SLOT_HOLD_MIN);
        assert_eq!(hold_window(&with(&[60_000])), SLOT_HOLD_MAX);
        // The ring keeps only the last SLOT_GAP_RING gaps.
        let mut e = with(&[60_000]);
        for _ in 0..SLOT_GAP_RING {
            e.push_gap(std::time::Duration::from_millis(200));
        }
        assert_eq!(e.gap_pct(100), Some(std::time::Duration::from_millis(200)));
    }

    #[test]
    fn holds_count_against_everyone_but_their_session() {
        let owner = key("owner", "m");
        let other = key("other", "m");
        let now = std::time::Instant::now();
        let mut table = HashMap::new();
        let mut e = SlotReserve::new(now);
        e.hold = Some(SlotHold {
            backend_url: "http://a".into(),
            model_key: Some("m".into()),
            until: now + std::time::Duration::from_secs(2),
        });
        table.insert(owner.clone(), e);
        let mut gone = SlotReserve::new(now);
        gone.hold = Some(SlotHold {
            backend_url: "http://a".into(),
            model_key: None,
            until: now - std::time::Duration::from_millis(1),
        });
        table.insert(key("gone", "m"), gone);
        let (live, expired) = live_holds(&mut table, now);
        assert_eq!((live.len(), expired), (1, 1), "the expired hold is dropped");
        assert!(table[&key("gone", "m")].hold.is_none());
        assert_eq!(held_for_others(&live, "http://a", Some(&other), Some("m")), (1, 1));
        assert_eq!(held_for_others(&live, "http://a", None, Some("x")), (1, 0));
        assert_eq!(held_for_others(&live, "http://a", Some(&owner), Some("m")), (0, 0));
        assert_eq!(held_for_others(&live, "http://b", Some(&other), Some("m")), (0, 0));

        // On a 4-slot backend with 3 running, a hold leaves no room for others.
        let mut b = BackendStatus::new("http://a".into(), None, Vec::new());
        b.active_requests = 3;
        b.active_by_model.insert("m".into(), 3);
        assert!(!backend_has_capacity_held(&b, Some("m"), 4, 4, 1, 1));
        assert!(backend_has_capacity_held(&b, Some("m"), 4, 4, 0, 0));
    }

    #[test]
    fn a_hold_needs_a_follow_up_and_a_prompt_worth_keeping() {
        use crate::metrics::Finish;
        let big = SLOT_HOLD_MIN_PROMPT_TOKENS;
        assert!(hold_worthwhile(Priority::Normal, big, Some(Finish::ToolCalls)));
        assert!(hold_worthwhile(Priority::Normal, big, None), "unknown finish holds");
        assert!(!hold_worthwhile(Priority::Normal, big, Some(Finish::Stop)));
        assert!(!hold_worthwhile(Priority::Normal, big - 1, Some(Finish::ToolCalls)));
        assert!(!hold_worthwhile(Priority::Low, big, Some(Finish::ToolCalls)), "low never holds");
    }

    #[test]
    fn reserve_slot_places_a_hold_until_the_follow_up_takes_it() {
        let state = new_test_state(vec!["http://127.0.0.1:9".into()]);
        let k = key("thread", "m");
        assert!(reserve_slot(state.as_ref(), &k, Some(("http://a".into(), Some("m".into())))));
        assert_eq!(holds_on(state.as_ref(), "http://a"), 1);
        assert!(next_hold_expiry(state.as_ref()).is_some());
        // The follow-up dispatches: the hold was live, and is released.
        assert!(note_follow_up(state.as_ref(), &k, std::time::Instant::now()));
        assert_eq!(holds_on(state.as_ref(), "http://a"), 0);
        // No hold requested: only the reorder bookkeeping.
        assert!(!reserve_slot(state.as_ref(), &k, None));
        // Past the consecutive-win cap the slot goes to the fair order.
        state.slot_reserve.lock_or_recover().get_mut(&k).unwrap().chain = SLOT_RESERVE_CHAIN;
        assert!(!reserve_slot(state.as_ref(), &k, Some(("http://a".into(), None))));
    }

    #[test]
    fn load_tracker_averages_busy_slots_over_the_window() {
        let t0 = std::time::Instant::now();
        let mut t = LoadTracker::new(t0);
        let min = |m: u64| t0 + std::time::Duration::from_secs(m * 60);
        // 3 slots busy for the first 10 minutes, then 1 for 20 minutes.
        t.set(t0, 3);
        t.set(min(10), 1);
        let avg = t.avg(min(30));
        assert!((avg - (3.0 * 10.0 + 1.0 * 20.0) / 30.0).abs() < 1e-6, "{avg}");
        // Ten minutes later the busy start has slid out of the window.
        let avg = t.avg(min(40));
        assert!((avg - 1.0).abs() < 1e-6, "{avg}");
        // A young tracker averages over its own life, not 30 minutes.
        let mut y = LoadTracker::new(t0);
        y.set(t0, 2);
        assert!((y.avg(min(5)) - 2.0).abs() < 1e-6);
    }

    #[test]
    fn low_admission_follows_the_session_state() {
        let k = key("bg", "m");
        let now = std::time::Instant::now();
        let mut table = HashMap::new();
        assert_eq!(low_admission(&table, &k, now), LowAdmission::Gate);
        table.insert(
            k.clone(),
            LowSession::Admitted { backend_url: "http://a".into(), last_seen: now },
        );
        assert_eq!(low_admission(&table, &k, now), LowAdmission::Admitted("http://a".into()));
        // An admission idles out.
        assert_eq!(low_admission(&table, &k, now + LOW_ADMIT_IDLE), LowAdmission::Gate);
        table.insert(k.clone(), LowSession::Evicted { at: now });
        assert_eq!(low_admission(&table, &k, now), LowAdmission::Parked);
        assert_eq!(
            low_admission(&table, &k, now + LOW_EVICT_COOLDOWN),
            LowAdmission::Gate,
            "after the cooldown the gate decides again"
        );
    }

    #[test]
    fn low_gate_needs_a_quiet_backend_now_and_over_the_half_hour() {
        let state = new_test_state(vec!["http://127.0.0.1:9".into()]);
        // Unknown backend, nothing busy: open.
        assert!(low_gate_open(state.as_ref(), "http://a", 0));
        assert!(low_gate_open(state.as_ref(), "http://a", 1));
        assert!(!low_gate_open(state.as_ref(), "http://a", LOW_MAX_ACTIVE));
        // Busy on average (3 slots for the tracker's whole life): closed even
        // with nothing running this instant.
        let t0 = std::time::Instant::now() - std::time::Duration::from_secs(600);
        let mut t = LoadTracker::new(t0);
        t.set(t0, 3);
        t.set(std::time::Instant::now(), 0);
        state.backend_load.lock_or_recover().insert("http://a".into(), t);
        assert!(!low_gate_open(state.as_ref(), "http://a", 0));
    }

    #[test]
    fn eviction_hits_admitted_low_sessions_on_the_wanted_backends_only() {
        let state = new_test_state(vec!["http://127.0.0.1:9".into()]);
        let now = std::time::Instant::now();
        {
            let mut low = state.low_sessions.lock_or_recover();
            low.insert(key("a", "m"), LowSession::Admitted { backend_url: "http://a".into(), last_seen: now });
            low.insert(key("b", "m"), LowSession::Admitted { backend_url: "http://b".into(), last_seen: now });
            low.insert(key("w", "m"), LowSession::Waiting { since: now });
        }
        assert_eq!(evict_low_sessions(state.as_ref(), &["http://a"]), 1);
        let low = state.low_sessions.lock_or_recover();
        assert!(matches!(low[&key("a", "m")], LowSession::Evicted { .. }));
        assert!(matches!(low[&key("b", "m")], LowSession::Admitted { .. }));
        assert!(matches!(low[&key("w", "m")], LowSession::Waiting { .. }));
    }

    #[test]
    fn a_low_session_request_never_ages_into_normal() {
        let now = std::time::Instant::now();
        let mut t = task_with(Priority::Low);
        t.queued_at = now - LOW_AGING;
        assert_eq!(effective_priority(&t, now), Priority::Normal, "session-less low still ages");
        t.session_key = Some(key("bg", "m"));
        assert_eq!(effective_priority(&t, now), Priority::Low, "the gate decides, not aging");
    }

    #[test]
    fn a_big_new_prompt_gives_way_for_a_bounded_number_of_passes() {
        let mut conv_cache = HashMap::new();
        let mut t = task_with(Priority::Normal);
        t.session_key = Some(key("new", "m"));
        t.body = Bytes::from(vec![b' '; (NEW_BIG_PROMPT_TOKENS * 4) as usize]);
        assert!(defer_new_big(&t, &conv_cache));
        // Small prompts and `top` never wait.
        let mut small = task_with(Priority::Normal);
        small.session_key = Some(key("new", "m"));
        assert!(!defer_new_big(&small, &conv_cache));
        let mut top = task_with(Priority::Top);
        top.body = t.body.clone();
        assert!(!defer_new_big(&top, &conv_cache));
        // A conversation with a cache record is not new.
        conv_cache.insert(
            (key("new", "m"), "http://a".to_string()),
            ConvCache {
                hit_pct: 90,
                at: std::time::Instant::now(),
                turns: 1,
                inc_tok: None,
                waste_secs: 0.0,
                waste_events: 0,
            },
        );
        assert!(!defer_new_big(&t, &conv_cache));
        conv_cache.clear();
        // The yield budget bounds the wait.
        t.cache_passes = CACHE_HOLD_PASSES;
        assert!(!defer_new_big(&t, &conv_cache));
    }

    /// Enqueue a chat request for `model` from `session` under `user`.
    fn enqueue_session(
        state: &Arc<AppState>,
        user: &str,
        session: &SessionKey,
        priority: Priority,
        rid: u64,
    ) -> mpsc::Receiver<ResponsePart> {
        let (tx, rx) = mpsc::channel(32);
        let mut t = task_with(priority);
        t.responder = tx;
        t.rid = rid;
        t.session_key = Some(session.clone());
        t.body = Bytes::from(r#"{"model":"m","messages":[]}"#);
        state.queues.lock().unwrap().entry(user.to_string()).or_default().push_back(t);
        state.notify.notify_one();
        rx
    }

    fn queued_rids(state: &Arc<AppState>) -> Vec<u64> {
        let mut r: Vec<u64> = state
            .queues
            .lock()
            .unwrap()
            .values()
            .flat_map(|q| q.iter().map(|t| t.rid))
            .collect();
        r.sort();
        r
    }

    /// The incident fix end to end: a one-slot backend whose slot is held for
    /// a session mid-cycle does not go to another session's request; the
    /// owner's follow-up takes it the moment it arrives, and the other request
    /// runs after.
    #[tokio::test]
    async fn a_held_slot_waits_for_its_session() {
        let mock = spawn_mock_backend(r#"{"data":[{"id":"m"}]}"#, None).await;
        let state = new_test_state_cap(vec![mock.0.clone()], 1);
        openai_backend_state(&mut state.backends.lock().unwrap()[0], &["m"]);
        let owner = key("owner", "m");
        let other = key("other", "m");
        assert!(reserve_slot(state.as_ref(), &owner, Some((mock.0.clone(), Some("m".into())))));

        let worker = tokio::spawn(run_worker(state.clone()));
        let _rx_other = enqueue_session(&state, "dm", &other, Priority::Normal, 2);
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        assert_eq!(queued_rids(&state), vec![2], "the held slot did not go to another session");
        assert_eq!(state.backends.lock().unwrap()[0].processed_count, 0);

        // The owner's follow-up arrives (same tenant queue, behind the other).
        let _rx_owner = enqueue_session(&state, "dm", &owner, Priority::Normal, 3);
        let served = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                if state.backends.lock().unwrap()[0].processed_count >= 2 {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await;
        assert!(served.is_ok(), "both requests were served");
        assert!(queued_rids(&state).is_empty());
        worker.abort();
        mock.1.abort();
    }

    /// An evicted low session is parked: a free backend does not run it.
    #[tokio::test]
    async fn an_evicted_low_session_stays_parked() {
        let mock = spawn_mock_backend(r#"{"data":[{"id":"m"}]}"#, None).await;
        let state = new_test_state_cap(vec![mock.0.clone()], 4);
        openai_backend_state(&mut state.backends.lock().unwrap()[0], &["m"]);
        let bg = key("bg", "m");
        state
            .low_sessions
            .lock_or_recover()
            .insert(bg.clone(), LowSession::Evicted { at: std::time::Instant::now() });
        let worker = tokio::spawn(run_worker(state.clone()));
        let _rx_low = enqueue_session(&state, "sched", &bg, Priority::Low, 7);
        // A fresh low session on the same quiet backend is admitted meanwhile.
        let fresh = key("fresh", "m");
        let _rx_fresh = enqueue_session(&state, "sched2", &fresh, Priority::Low, 8);
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        assert_eq!(queued_rids(&state), vec![7], "only the evicted session waits");
        assert!(matches!(
            state.low_sessions.lock_or_recover().get(&fresh),
            Some(LowSession::Admitted { .. })
        ));
        worker.abort();
        mock.1.abort();
    }

    #[test]
    fn cache_hit_pct_is_the_skipped_share() {
        assert_eq!(cache_hit_pct(100, Some(25)), Some(75));
        assert_eq!(cache_hit_pct(100, Some(0)), Some(100));
        assert_eq!(cache_hit_pct(100, Some(100)), Some(0));
        assert_eq!(cache_hit_pct(100, Some(150)), Some(0)); // clamped, never negative
        assert_eq!(cache_hit_pct(0, Some(0)), None);
        assert_eq!(cache_hit_pct(100, None), None); // server reported nothing
    }

    /// A `ConvCache` as if the previous turn evaluated `inc` tokens at
    /// `hit`% cache, on its `turns`-th turn here.
    fn prior(hit: u8, inc: Option<u64>, turns: u32) -> ConvCache {
        ConvCache {
            hit_pct: hit,
            at: std::time::Instant::now(),
            turns,
            inc_tok: inc,
            waste_secs: 0.0,
            waste_events: 0,
        }
    }

    #[test]
    fn cache_waste_charges_only_the_evicted_prefix() {
        // 20k prompt, the old turn left 15k evaluated+decoded behind: even a
        // perfect cache must re-feed 5k (the answer re-enters the prompt),
        // so of the 45s prefill, 15k/20k were evicted -> 33.75s wasted.
        let w = estimate_cache_waste(20_000, 45.0, Some(&prior(30, Some(15_000), 2))).unwrap();
        assert!((w - 33.75).abs() < 1e-9);
        // Nothing beyond the floor was re-evaluated (prompt grew past the old
        // turn's footprint only by new content): perfect cache, no waste.
        assert_eq!(estimate_cache_waste(20_000, 10.0, Some(&prior(30, Some(0), 2))), None);
        // A shrinking (truncated) context is not an eviction.
        assert_eq!(estimate_cache_waste(5_000, 10.0, Some(&prior(30, Some(15_000), 2))), None);
        // A first turn on this backend is never eviction (context was never here).
        assert_eq!(estimate_cache_waste(20_000, 45.0, None), None);
        assert_eq!(estimate_cache_waste(20_000, 45.0, Some(&prior(30, Some(15_000), 0))), None);        // The previous turn already hit the cache: nothing could be evicted.
        assert_eq!(estimate_cache_waste(20_000, 45.0, Some(&prior(100, Some(15_000), 2))), None);
        // This turn hit almost everything anyway.
        let w = estimate_cache_waste(20_000, 45.0, Some(&prior(30, Some(200), 2)));
        assert!(w.is_none(), "a 99% hit turn wastes nothing");
    }

    #[test]
    fn cache_waste_needs_eval_counts_and_a_real_prompt() {
        // inc None: the server reports no prompt_eval at all -> unmeasurable.
        assert_eq!(estimate_cache_waste(20_000, 45.0, Some(&prior(30, None, 2))), None);
        assert_eq!(estimate_cache_waste(0, 45.0, Some(&prior(30, Some(15_000), 2))), None);
    }

    #[test]
    fn cold_hold_only_holds_a_starved_cache_miss() {
        let k = key("thread", "m");
        let url = "http://127.0.0.1:9";
        let now = std::time::Instant::now();
        let ago = |secs: u64| now - std::time::Duration::from_secs(secs);
        let backends = |free: Option<u8>| {
            let mut b = BackendStatus::new(url.to_string(), None, Vec::new());
            b.kv_free_pct = free;
            vec![b]
        };
        let aff = HashMap::from([(
            k.clone(),
            Affinity {
                backend_url: url.to_string(),
                last_use: now,
            hard: false,
            },
        )]);
        let empty_aff: HashMap<SessionKey, Affinity> = HashMap::new();
        // The candidate (fresh miss `hit`% at `at_cold`) plus `n_fresher`
        // conversations this backend served more recently.
        let memory = |hit: u8, at_cold: std::time::Instant, n_fresher: usize| {
            let mut m = HashMap::from([(
                (k.clone(), url.to_string()),
                ConvCache {
                    hit_pct: hit,
                    at: at_cold,
                    turns: 3,
                    inc_tok: None,
                    waste_secs: 0.0,
                    waste_events: 0,
                },
            )]);
            for i in 0..n_fresher {
                m.insert(
                    (
                        key(&format!("other-{i}"), "m"),
                        url.to_string(),
                    ),
                    ConvCache {
                        hit_pct: 100,
                        at: now - std::time::Duration::from_secs(1 + i as u64 / 10),
                        turns: 5,
                        inc_tok: None,
                        waste_secs: 0.0,
                        waste_events: 0,
                    },
                );
            }
            m
        };
        let fresh = |hit: u8| memory(hit, ago(3), 2);
        let empty_mem: HashMap<(SessionKey, String), ConvCache> = HashMap::new();

        // A fresh miss with two hotter conversations served since: hold.
        assert!(cold_hold(
            Some(&k),
            0,
            &aff,
            &fresh(10),
            &backends(Some(5)),
            now
        ));
        // No session identity, no memory, no affinity: nothing to hold.
        assert!(!cold_hold(None, 0, &aff, &fresh(10), &backends(Some(5)), now));
        assert!(!cold_hold(
            Some(&k),
            0,
            &aff,
            &empty_mem,
            &backends(Some(5)),
            now
        ));
        assert!(!cold_hold(
            Some(&k),
            0,
            &empty_aff,
            &fresh(10),
            &backends(Some(5)),
            now
        ));
        // Cache-hot conversation: it is the one the hold protects.
        assert!(!cold_hold(
            Some(&k),
            0,
            &aff,
            &memory(90, ago(3), 2),
            &backends(Some(5)),
            now
        ));
        // A first- or second-turn miss proves nothing about contention: no hold.
        {
            let mut m = fresh(10);
            m.get_mut(&(k.clone(), url.to_string())).unwrap().turns = 1;
            assert!(!cold_hold(Some(&k), 0, &aff, &m, &backends(Some(5)), now));
        }
        // Inside the grace window (fewer than CACHE_GRACE newer services): the
        // cache may still hold this conversation's context; never hold it.
        assert!(!cold_hold(
            Some(&k),
            0,
            &aff,
            &memory(10, ago(3), 1),
            &backends(Some(5)),
            now
        ));
        // No KV telemetry (plain Ollama): the pathology is unobservable.
        assert!(!cold_hold(
            Some(&k),
            0,
            &aff,
            &fresh(10),
            &backends(None),
            now
        ));
        // A fully free cache reports itself as such: room for this turn anyway.
        assert!(!cold_hold(
            Some(&k),
            0,
            &aff,
            &fresh(10),
            &backends(Some(100)),
            now
        ));
        // A stale measurement describes an unknown cache: never cold.
        assert!(!cold_hold(
            Some(&k),
            0,
            &aff,
            &memory(10, ago(600), 2),
            &backends(Some(5)),
            now
        ));
        // The yield budget bounds starvation: spent, the miss is dispatched.
        assert!(!cold_hold(
            Some(&k),
            CACHE_HOLD_PASSES,
            &aff,
            &fresh(10),
            &backends(Some(5)),
            now
        ));
        // A remembered backend that is gone holds nobody.
        let mut gone = backends(Some(5));
        gone[0].url = "http://elsewhere".into();
        assert!(!cold_hold(
            Some(&k),
            0,
            &aff,
            &fresh(10),
            &gone,
            now
        ));
        // KV budget: the backend can size its cache (200k tokens, 5% free =
        // 10k) and the conversation's measured increment decides, not just
        // "the cache is not empty".
        let mut budgeted = backends(Some(5));
        budgeted[0].loaded_ctx.insert("m".to_string(), 200_000);
        let with_inc = |inc: Option<u64>| {
            let mut m = fresh(10);
            m.get_mut(&(k.clone(), url.to_string())).unwrap().inc_tok = inc;
            m
        };
        // 30k to refeed > 10k free: it would evict the resident set, hold.
        assert!(cold_hold(
            Some(&k),
            0,
            &aff,
            &with_inc(Some(30_000)),
            &budgeted,
            now
        ));
        // 5k < 10k free: it fits without eviction, no reason to hold even
        // though the cache is 95% full.
        assert!(!cold_hold(
            Some(&k),
            0,
            &aff,
            &with_inc(Some(5_000)),
            &budgeted,
            now
        ));
        // Unknown increment (server without prompt_eval): the pressure
        // fallback applies again.
        assert!(cold_hold(
            Some(&k),
            0,
            &aff,
            &with_inc(None),
            &budgeted,
            now
        ));
    }

    /// A served conversation's prefix-cache hit is recorded per
    /// (session, backend) from the server's own usage/timings, and a
    /// halogen-style `/metrics` gauge lands on the backend as `kv_free_pct` —
    /// the two signals `cold_hold` reads.
    #[tokio::test]
    async fn cache_hit_and_kv_pressure_are_recorded() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let url = format!("http://{}", listener.local_addr().expect("addr"));
        tokio::spawn(async move {
            let app = axum::Router::new()
                .route(
                    "/v1/models",
                    axum::routing::get(|| async {
                        axum::Json(serde_json::json!({ "data": [{ "id": "m" }] }))
                    }),
                )
                .route(
                    "/metrics",
                    axum::routing::get(|| async { "llamacpp:kv_cache_usage 0.95\n" }),
                )
                .route(
                    "/v1/chat/completions",
                    axum::routing::post(|| async {
                        axum::Json(serde_json::json!({
                            "choices": [{ "message": { "content": "hi" } }],
                            "usage": { "prompt_tokens": 100, "completion_tokens": 2 },
                            "timings": { "prompt_n": 10 },
                        }))
                    }),
                );
            let _ = axum::serve(listener, app).await;
        });
        let state = new_test_state(vec![url]);
        let worker = tokio::spawn(run_worker(state.clone()));

        let mut headers = HeaderMap::new();
        headers.insert("x-session-id", "thread-1".parse().expect("header value"));
        let res = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            proxy_handler(
                State(state.clone()),
                ConnectInfo("127.0.0.1:41040".parse().expect("addr")),
                Method::POST,
                headers,
                axum::extract::OriginalUri("/v1/chat/completions".parse().expect("uri")),
                Bytes::from_static(br#"{"model":"m","messages":[]}"#),
            ),
        )
        .await
        .expect("answered")
        .into_response();
        assert_eq!(res.status(), StatusCode::OK);
        let _ = axum::body::to_bytes(res.into_body(), usize::MAX).await;

        // Both signals are populated asynchronously: the usage at response
        // end, the KV gauge on a probe round.
        let (hit, free) = tokio::time::timeout(std::time::Duration::from_secs(15), async {
            loop {
                let free = state.backends.lock_or_recover()[0].kv_free_pct;
                let hit = state
                    .conv_cache
                    .lock_or_recover()
                    .iter()
                    .find(|((k, _), _)| k.conversation == "thread-1")
                    .map(|(_, c)| c.hit_pct);
                if let (Some(h), Some(f)) = (hit, free) {
                    break (h, f);
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("the cache signals were never recorded");
        assert_eq!(hit, 90, "10 of 100 prompt tokens evaluated");
        assert_eq!(free, 5, "0.95 used = 5% free");
        worker.abort();
    }

    #[test]
    fn fair_share_lets_a_past_heavy_user_back_in() {
        // The old ordering key was cumulative since startup, so a user with a
        // big history stayed behind a newcomer for thousands of requests.
        let now = std::time::Instant::now();
        let mut heavy = FairShare::new(now);
        for _ in 0..10 {
            heavy.charge(now);
        }
        let mut light = FairShare::new(now);
        light.charge(now);

        // Twenty minutes (four half-lives) later the heavy user has been
        // quiet while the light user keeps working: 10/16 vs 1/16 + 1.
        let later = now + std::time::Duration::from_secs(1200);
        light.charge(later);
        assert!(
            heavy.value_at(later) < light.value_at(later),
            "the formerly heavy user must get a turn: {} vs {}",
            heavy.value_at(later),
            light.value_at(later)
        );
    }

    #[tokio::test]
    async fn queue_depth_is_capped_per_user() {
        let state = new_test_state(vec!["http://127.0.0.1:9".into()]);
        // Fill one user's queue to the cap. No worker runs, so nothing drains.
        // The receivers are held for the test's duration: a dropped one makes
        // the task look client-gone.
        let mut keep_alive = Vec::new();
        {
            let mut queues = state.queues.lock_or_recover();
            let q = queues.entry("tester".to_string()).or_default();
            for _ in 0..MAX_QUEUED_PER_USER {
                let (tx, rx) = mpsc::channel(32);
                keep_alive.push(rx);
                q.push_back(Task {
                    kind: None,
                    link: None,
                    method: Method::POST,
                    queue_ms: crate::convlog::now_unix_millis(),
                    conv_key: "t·1".into(),
                    tools: vec![],
                    path: "/api/chat".into(),
                    headers: HeaderMap::new(),
                    body: Bytes::from_static(b"{}"),
                    responder: tx,
                    requested_model: None,
        asked_model: None,
                    stuck_warned: false,
                    cache_passes: 0,
                    queued_at: std::time::Instant::now(),
                    key_label: None,
                    session_key: None,
                    session_label: None,
                    priority: Default::default(),
                rid: 1,
                redact_text: false,
                });
            }
        }

        let mut headers = HeaderMap::new();
        headers.insert("X-User-ID", "tester".parse().expect("header value"));
        let res = proxy_handler(
            State(state.clone()),
            ConnectInfo("127.0.0.1:41001".parse().expect("addr")),
            Method::POST,
            headers,
            axum::extract::OriginalUri("/api/chat".parse().expect("uri")),
            Bytes::from_static(br#"{"model":"llama3"}"#),
        )
        .await
        .into_response();

        assert_eq!(res.status(), StatusCode::TOO_MANY_REQUESTS);
        // The queue is unchanged and the refusal is counted as a drop.
        assert_eq!(
            state.queues.lock_or_recover()["tester"].len(),
            MAX_QUEUED_PER_USER
        );
        assert_eq!(
            state.dropped_counts.lock_or_recover().get("tester").copied(),
            Some(1)
        );
        drop(keep_alive);
    }

    // -- Sticky routing (session affinity) ------------------------------------
    //
    // A conversation is remembered by the backend that served its previous turn
    // and prefers to go back there, so a long multi-turn prompt is not re-prefilled
    // somewhere that has no KV slot for it. A preference, never a pin.

    /// Turns sticky routing on with explicit settings (see `settings.apply`).
    fn sticky_on(state: &Arc<AppState>, mode: StickyMode, lag: u64) {
        state
            .sticky_mode
            .store(mode as u8, std::sync::atomic::Ordering::Relaxed);
        state
            .sticky_lag
            .store(lag, std::sync::atomic::Ordering::Relaxed);
    }

    fn key(id: &str, model: &str) -> SessionKey {
        SessionKey {
            conversation: id.to_string(),
            model: model.to_string(),
        }
    }

    #[test]
    fn session_tag_is_short_stable_and_distinct() {
        let a = key("p:abc123", "m");
        assert_eq!(a.tag(), a.tag(), "stable across calls");
        assert_eq!(a.tag().len(), 6, "six hex digits");
        assert!(a.tag().bytes().all(|b| b.is_ascii_hexdigit()));
        // The tag identifies the conversation, not the model or the whole key.
        assert_eq!(key("p:abc123", "other").tag(), a.tag());
        assert_ne!(key("p:zzz999", "m").tag(), a.tag(), "different conversation");
    }

    // -- Session priority ---------------------------------------------------
    //
    // Three levels: `normal` is the fair order, `high` jumps only inside its own
    // tenant, `top` jumps everybody and pays for it with a context switch. Two
    // sources: what the tenant claims in a header (capped by
    // `settings.tenant_priority`) and what an operator pins by tag, which always
    // wins — in both directions.

    fn prio_headers(v: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert("x-session-priority", v.parse().unwrap());
        h
    }

    /// A queued request carrying `level`, enough to exercise the queue helpers.
    fn task_with(level: Priority) -> Task {
        let (tx, _rx) = mpsc::channel(1);
        Task {
            kind: None,
            link: None,
            method: Method::POST,
            queue_ms: crate::convlog::now_unix_millis(),
            conv_key: "t·1".into(),
            tools: vec![],
            path: "/v1/chat/completions".into(),
            headers: HeaderMap::new(),
            body: Bytes::from_static(b"{}"),
            responder: tx,
            requested_model: Some("m".into()),
        asked_model: None,
            stuck_warned: false,
            cache_passes: 0,
            queued_at: std::time::Instant::now(),
            key_label: None,
            session_key: None,
            session_label: None,
            priority: level,
            rid: 1,
            redact_text: false,
        }
    }

    #[test]
    fn retry_after_estimates_wait() {
        // Design D10: the give-up `Retry-After` estimates from the queue
        // position and the predicted lease returns. A held lease that returns
        // in half a minute says half a minute — not the old `wake_after`
        // (2 s cap, always clamped to the 5 s floor).
        use crate::scheduler::registry::GrantReq;
        let state = new_test_state(vec!["http://est-e:8080".into()]);
        state.scheduler.set_enabled(true);
        let url = "http://est-e:8080";
        assert_eq!(
            state.scheduler.sync_backend(url, Some(crate::config::SchedulerMode::Lease), Some(1)),
            crate::scheduler::config::SchedulerKind::Lease
        );
        let rt = state.scheduler.get(url).unwrap();
        {
            let mut st = rt.state.lock_or_recover();
            st.engine.session_mut("h", crate::scheduler::engine::Class::Normal);
            crate::scheduler::lease::dispatch_turn(&mut st.engine, 0, "h", std::time::Instant::now());
            crate::scheduler::lease::hold_for_tools(&mut st.engine, 0, std::time::Instant::now(), 600.0, 30.0);
        }
        fn normal<'a>(s: &'a str) -> GrantReq<'a> {
            GrantReq {
                session: s,
                tenant: "",
                class: crate::scheduler::engine::Class::Normal,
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
        // The held lease blocks both run starts; they queue behind it.
        assert_eq!(state.scheduler.grant(url, &normal("n1")), Some(false));
        assert_eq!(state.scheduler.grant(url, &normal("n2")), Some(false));
        let w1 = state.scheduler.estimated_wait_s(url, "n1");
        let w2 = state.scheduler.estimated_wait_s(url, "n2");
        assert!(w1 > 20.0 && w1 <= 30.0, "first waits for the 30 s return: {w1}");
        assert!(w2 > w1, "the second waits a wave longer: {w2} vs {w1}");
        assert_eq!(crate::scheduler::harness::retry_after_s(w1), 30);
    }

    #[test]
    fn kv_guard_header_needs_tenant() {
        // Task 7.2 (D8): the queue-control headers count only for an
        // authenticated tenant — keyless claims read as absent, so a stranger
        // cannot waive the KV guard or pick its fairness group.
        assert_eq!(queue_control_claims(true, true, "agents"), (true, "agents"));
        assert_eq!(queue_control_claims(false, true, "agents"), (false, ""));
        assert_eq!(queue_control_claims(true, false, ""), (false, ""));
    }

    #[test]
    fn tenant_priority_caps_what_a_tenant_may_claim() {
        let state = new_test_state(vec!["http://127.0.0.1:11434".into()]);
        let cases = [
            (TenantPriority::Off, "high", Priority::Normal),
            (TenantPriority::Off, "top", Priority::Normal),
            (TenantPriority::Intra, "high", Priority::High),
            // `self` may not jump other tenants, so `top` is clamped, not ignored.
            (TenantPriority::Intra, "top", Priority::High),
            (TenantPriority::Global, "high", Priority::High),
            (TenantPriority::Global, "top", Priority::Top),
            // `low` is deference, not privilege: the cap never upgrades it, so
            // it passes every mode — scheduled work keeps its lane even when
            // the deployment tells tenants their claims are ignored.
            (TenantPriority::Off, "low", Priority::Low),
            (TenantPriority::Intra, "low", Priority::Low),
            (TenantPriority::Global, "low", Priority::Low),
            // `background` follows `low`'s claim rule: never clamped down.
            (TenantPriority::Off, "background", Priority::Background),
            (TenantPriority::Intra, "background", Priority::Background),
            (TenantPriority::Global, "background", Priority::Background),
            // Anything unrecognised is ordinary traffic, as is no header at all.
            (TenantPriority::Global, "please", Priority::Normal),
            (TenantPriority::Global, "", Priority::Normal),
        ];
        for (mode, claimed, want) in cases {
            state
                .tenant_priority
                .store(mode as u8, std::sync::atomic::Ordering::Relaxed);
            assert_eq!(
                resolve_priority(&state, &prio_headers(claimed), true, None),
                want,
                "mode {mode:?} asked for {claimed:?}"
            );
            // Keyless traffic never gets a say in the order everyone queues in.
            assert_eq!(
                resolve_priority(&state, &prio_headers(claimed), false, None),
                Priority::Normal,
                "unauthenticated {claimed:?}"
            );
        }
    }

    #[test]
    fn background_is_accepted_as_the_lowest_class() {
        let state = new_test_state(vec!["http://127.0.0.1:11434".into()]);
        // "background is accepted": the header maps to its own class on every
        // cap mode (deference is never clamped), and keyless traffic still
        // gets no say.
        for mode in [TenantPriority::Off, TenantPriority::Intra, TenantPriority::Global] {
            state
                .tenant_priority
                .store(mode as u8, std::sync::atomic::Ordering::Relaxed);
            assert_eq!(
                resolve_priority(&state, &prio_headers("background"), true, None),
                Priority::Background,
                "mode {mode:?} accepts the claim"
            );
        }
        assert_eq!(
            resolve_priority(&state, &prio_headers("background"), false, None),
            Priority::Normal,
            "unauthenticated background"
        );
        assert_eq!(Priority::from_name("background"), Some(Priority::Background));
        assert_eq!(Priority::Background.as_str(), "background");
        // "background defers to low on fair mode": behind low in the order.
        assert!(Priority::Background < Priority::Low);
        let mut q: VecDeque<Task> = VecDeque::new();
        q.push_back(task_with(Priority::Background));
        q.push_back(task_with(Priority::Low));
        assert_eq!(
            next_task(Some(&q)).unwrap().priority,
            Priority::Low,
            "the low task dispatches first"
        );
        // The scheduler reads it as the class-0 class.
        assert_eq!(
            crate::scheduler::engine::Class::parse(Some("background")),
            crate::scheduler::engine::Class::Background
        );
        assert_eq!(crate::scheduler::engine::Class::Background.level(), 0);
    }

    #[test]
    fn last_message_role_not_earlier_tool() {
        // A run that already passed its tool call: [..., tool, assistant,
        // user]. The old tail scan found the earlier tool role and called
        // this mid-run; the last element's role is what counts.
        let body = br#"{"model":"m","messages":[
            {"role":"user","content":"start"},
            {"role":"assistant","content":"","tool_calls":[{"id":"1"}]},
            {"role":"tool","tool_call_id":"1","content":"file contents"},
            {"role":"assistant","content":"done"},
            {"role":"user","content":"next task"}] }"#;
        assert_eq!(last_message_is_tool_result(body), Some(false));
        // The canonical tool-result shape answers the call: mid-run.
        let answer = br#"{"model":"m","messages":[
            {"role":"user","content":"start"},
            {"role":"tool","tool_call_id":"1","content":"ok"}] }"#;
        assert_eq!(last_message_is_tool_result(answer), Some(true));
        // A non-chat body says nothing: the caller falls back to state.
        assert_eq!(last_message_is_tool_result(br#"{"input":"hi"}"#), None);
        assert_eq!(last_message_is_tool_result(b"not json"), None);
    }

    #[test]
    fn oversized_tool_result_detected() {
        // A 9 KB tool result: its role key sits far outside the old 4 KB
        // tail window; the walker reads the last element whatever its size.
        let big = "x".repeat(9000);
        let body = format!(
            "{{\"model\":\"m\",\"messages\":[{{\"role\":\"user\",\"content\":\"go\"}},{{\"role\":\"tool\",\"tool_call_id\":\"1\",\"content\":\"{big}\"}}]}}"
        );
        assert_eq!(last_message_is_tool_result(body.as_bytes()), Some(true));
        // Fields after `messages` must not confuse the element walk.
        let trimmed = &body[..body.rfind("]}").unwrap() + 1];
        let tail_fields = format!("{},\"stream\":true,\"max_tokens\":512}}", trimmed);
        assert_eq!(last_message_is_tool_result(tail_fields.as_bytes()), Some(true));
    }

    #[test]
    fn warm_delta_reaches_prefill_gate() {
        // Design D9: the gate costs a warm request only what the engine
        // cannot already hold. With the gate busy on a big cold prefill, a
        // warm run start whose DELTA clears the small floor still waits
        // (`prefill_gate`); the same prompt with a cached prefix under the
        // floor walks past the gate untouched.
        use crate::scheduler::registry::GrantReq;
        let state = new_test_state(vec!["http://gate-e:8080".into()]);
        state.scheduler.set_enabled(true);
        let url = "http://gate-e:8080";
        // Three slots: the gate-blocked request keeps the one it was assigned.
        assert_eq!(
            state.scheduler.sync_backend(url, Some(crate::config::SchedulerMode::Lease), Some(3)),
            crate::scheduler::config::SchedulerKind::Lease
        );
        // The gate busy-holder: a big cold run start passes and leases.
        assert_eq!(
            state.scheduler.grant(
                url,
                &GrantReq {
                    session: "big",
                    tenant: "",
                    class: crate::scheduler::engine::Class::Normal,
                    run_start: true,
                    warm: false,
                    uncached_tokens: uncached_estimate(false, 400_000, 0),
                    max_queue_s: None,
                    run_id: "",
                    fairness_group: "",
                    no_kv_guard: false,
                    max_tokens: 0,
                }
            ),
            Some(true)
        );
        fn warm_run<'a>(session: &'a str, last_ctx: u64) -> GrantReq<'a> {
            GrantReq {
                session,
                tenant: "",
                class: crate::scheduler::engine::Class::Normal,
                run_start: true,
                warm: true,
                uncached_tokens: uncached_estimate(true, 400_000, last_ctx),
                max_queue_s: None,
                run_id: "",
                fairness_group: "",
                no_kv_guard: false,
                max_tokens: 0,
            }
        }
        // Warm, but 10k new tokens: over the 2k floor, it joins the gate queue.
        assert_eq!(
            state.scheduler.grant(url, &warm_run("w-delta", 90_000)),
            Some(false)
        );
        let stalls = state.scheduler.stalls(url);
        assert!(
            stalls
                .iter()
                .any(|(s, code, _)| s == "w-delta" && code == "prefill_gate"),
            "the delta reached the gate: {stalls:?}"
        );
        // Warm with the prefix cached: 1.5k delta under the floor — the gate
        // never sees it, and the free slot is granted.
        assert_eq!(
            state.scheduler.grant(url, &warm_run("w-cached", 98_500)),
            Some(true),
            "a cached prefix does not count against the gate twice"
        );
    }

    #[test]
    fn lease_scheduler_metrics_are_exported() {
        // Task 9.4: after a lease-mode engine ran, a scrape carries waste
        // windows, companions and slot utilisation with engine and class
        // labels; a fair backend exports nothing (not collected).
        use crate::scheduler::registry::GrantReq;
        let state = new_test_state(vec!["http://sched-e:8080".into()]);
        state.scheduler.set_enabled(true);
        assert_eq!(
            state.scheduler.sync_backend(
                "http://sched-e:8080",
                Some(crate::config::SchedulerMode::Lease),
                Some(2),
            ),
            crate::scheduler::config::SchedulerKind::Lease
        );
        let g = GrantReq {
            session: "s1",
            class: crate::scheduler::engine::Class::Normal,
            run_start: true,
            warm: true,
            uncached_tokens: 0,
            max_queue_s: None,
            run_id: "",
            fairness_group: "",
            no_kv_guard: false,
            tenant: "",
            max_tokens: 0, };
        assert_eq!(state.scheduler.grant("http://sched-e:8080", &g), Some(true));
        // Two measured turns: the second re-reads half of the seen prefix.
        state.scheduler.note_completion("http://sched-e:8080", "s1", 60_000, Some(60_000), Some(10.0), 500, Some(2.5), 4096);
        state.scheduler.note_completion("http://sched-e:8080", "s1", 60_000, Some(30_000), Some(40.0), 800, Some(4.0), 4096);
        let text = crate::metrics::render(&state);
        for want in [
            "llmherd_waste_tokens{engine=\"sched-e:8080\",class=\"normal\",kind=\"reprefill\",window=\"15m\"} 30000",
            "llmherd_waste_seconds{engine=\"sched-e:8080\",class=\"normal\",kind=\"reprefill\",window=\"15m\"}",
            "llmherd_waste_share{engine=\"sched-e:8080\",class=\"normal\",window=\"1m\"}",
            "llmherd_waste_of_busy{engine=\"sched-e:8080\",class=\"normal\",window=\"1m\"}",
            "llmherd_waste_cause_seconds_total{engine=\"sched-e:8080\",cause=\"lru\"}",
            "llmherd_throttle_cost_seconds_total{engine=\"sched-e:8080\"}",
            "llmherd_reservation_cost_seconds{engine=\"sched-e:8080\",window=\"60m\"}",
            "llmherd_scheduler_steals_total{engine=\"sched-e:8080\"}",
            "llmherd_scheduler_prediction_miss_ratio{engine=\"sched-e:8080\"}",
            "llmherd_scheduler_evictions_total{engine=\"sched-e:8080\",cause=\"evict\"}",
            "llmherd_scheduler_stalled_seconds_total{engine=\"sched-e:8080\"}",
            "llmherd_scheduler_slot_utilisation{engine=\"sched-e:8080\",state=\"active\",window=\"60m\"}",
        ] {
            assert!(text.contains(want), "missing in /metrics:\n{want}");
        }
        // The warm guess from the grant got scored by the measured hits.
        assert!(text.contains("llmherd_scheduler_warm_accuracy{engine=\"sched-e:8080\"} 1"), "{text}");
        // A fair backend has no rows at all.
        let fair = new_test_state(vec!["http://fair-e".into()]);
        fair.scheduler.set_enabled(true);
        let text = crate::metrics::render(&fair);
        assert!(!text.contains("llmherd_waste_share"), "fair exports no waste");
    }

    #[tokio::test]
    async fn lease_backend_skips_fair_gates() {
        // Design D1: a lease engine takes work even when it reads full for
        // fair capacity. The lease pass gates it — the fair capacity check
        // must not park the request behind a phantom generation.
        let (url, mock) = spawn_mock_backend(QWEN_V1_MODELS, None).await;
        let state = new_test_state_cap(vec![url.clone()], 1);
        {
            let mut backends = state.backends.lock_or_recover();
            backends[0].is_online = true;
            backends[0].api_type = BackendApiType::OpenAi;
            backends[0].available_models = Arc::new(set(&["qwen3.8-27b"]));
            backends[0].scheduler_mode = Some(crate::config::SchedulerMode::Lease);
            // Fair-wise the single slot is taken.
            backends[0].active_requests = 1;
        }
        state.scheduler.set_enabled(true);
        state
            .scheduler
            .sync_backend(&url, Some(crate::config::SchedulerMode::Lease), Some(4));
        let mut rx = enqueue_qwen_request(&state);
        let worker = tokio::spawn(run_worker(state.clone()));
        // The request reaches the client through the lease grant: the engine
        // had four free lease slots and admitted it directly.
        let part = tokio::time::timeout(std::time::Duration::from_secs(10), rx.recv())
            .await
            .expect("no response from the lease engine")
            .expect("channel closed");
        assert!(matches!(part, ResponsePart::Status(StatusCode::OK, _)), "expected an OK status part");
        let mut seen_ok = true;
        while let Ok(p) = rx.try_recv() {
            if let ResponsePart::Status(s, _) = p {
                seen_ok = s == StatusCode::OK;
            }
        }
        assert!(seen_ok);
        {
            let bs = state.backends.lock_or_recover();
            assert_eq!(bs[0].processed_count, 1, "the lease engine served it");
        }
        assert!(state.queues.lock_or_recover().values().all(|q| q.is_empty()));
        worker.abort();
        mock.abort();
    }

    #[tokio::test]
    async fn lease_queue_not_counted_in_active_requests() {
        // Design D1: a request waiting in the lease queue owns no backend —
        // `active_requests` stays untouched until the grant opens, and the
        // fair charge lands on the engine queue instead.
        let (url, mock) = spawn_mock_backend(QWEN_V1_MODELS, None).await;
        let state = new_test_state_cap(vec![url.clone()], 1);
        {
            let mut backends = state.backends.lock_or_recover();
            backends[0].is_online = true;
            backends[0].api_type = BackendApiType::OpenAi;
            backends[0].available_models = Arc::new(set(&["qwen3.8-27b"]));
            backends[0].scheduler_mode = Some(crate::config::SchedulerMode::Lease);
        }
        state.scheduler.set_enabled(true);
        state
            .scheduler
            .sync_backend(&url, Some(crate::config::SchedulerMode::Lease), Some(1));
        // The engine's only slot is leased to s0 — the queued request waits.
        use crate::scheduler::registry::GrantReq;
        let s0 = GrantReq {
            session: "s0",
            class: crate::scheduler::engine::Class::Normal,
            run_start: true,
            warm: true,
            uncached_tokens: 0,
            max_queue_s: None,
            run_id: "",
            fairness_group: "",
            no_kv_guard: false,
            tenant: "",
            max_tokens: 0, };
        assert_eq!(state.scheduler.grant(&url, &s0), Some(true));
        let _rx = enqueue_qwen_request(&state);
        let worker = tokio::spawn(run_worker(state.clone()));
        // Leave the fair queue into the lease queue.
        let drained = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                if state.queues.lock_or_recover().values().all(|q| q.is_empty()) {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        })
        .await;
        assert!(drained.is_ok(), "the request never left the fair queue");
        let bs = state.backends.lock_or_recover();
        assert_eq!(bs[0].active_requests, 0, "the queue hold owns no backend");
        drop(bs);
        assert_eq!(
            state.scheduler.pending_map().get(&url).copied(),
            Some(1),
            "it sits in the lease queue"
        );
        worker.abort();
        mock.abort();
    }

    #[tokio::test]
    async fn hard_pin_beats_fair_capacity() {
        // Design D1/D6: a hard-pinned session returns to its engine even when
        // both engines read full for fair capacity; the turn waits in the
        // lease queue instead of failing or drifting.
        let (url0, mock0) = spawn_mock_backend(QWEN_V1_MODELS, None).await;
        let url1 = "http://fair-full:1234".to_string();
        let state = new_test_state_cap(vec![url0.clone(), url1.clone()], 1);
        {
            let mut backends = state.backends.lock_or_recover();
            for b in backends.iter_mut() {
                b.is_online = true;
                b.api_type = BackendApiType::OpenAi;
                b.available_models = Arc::new(set(&["qwen3.8-27b"]));
                // Both engines are full for fair capacity.
                b.active_requests = 1;
            }
            backends[0].scheduler_mode = Some(crate::config::SchedulerMode::Lease);
        }
        state.scheduler.set_enabled(true);
        state
            .scheduler
            .sync_backend(&url0, Some(crate::config::SchedulerMode::Lease), Some(4));
        let k = key("thread", "qwen3.8-27b");
        record_affinity(&state, &k, &url0);
        pin_engine(&state, &k, &url0);
        let (tx, mut rx) = mpsc::channel(32);
        let body = Bytes::from(r#"{"model":"qwen3.8-27b","messages":[]}"#);
        state
            .queued_bytes
            .fetch_add(body.len() as u64, std::sync::atomic::Ordering::Relaxed);
        state
            .queues
            .lock_or_recover()
            .entry("tester".to_string())
            .or_default()
            .push_back(Task {
                kind: None,
                link: None,
                method: Method::POST,
                queue_ms: crate::convlog::now_unix_millis(),
                conv_key: "t·1".into(),
                tools: vec![],
                path: "/v1/chat/completions".into(),
                headers: HeaderMap::new(),
                body,
                responder: tx,
                requested_model: Some("qwen3.8-27b".into()),
        asked_model: None,
                stuck_warned: false,
                cache_passes: 0,
                queued_at: std::time::Instant::now(),
                key_label: None,
                session_key: Some(k),
                session_label: None,
                priority: Default::default(),
                rid: 1,
                redact_text: false,
            });
        let worker = tokio::spawn(run_worker(state.clone()));
        let part = tokio::time::timeout(std::time::Duration::from_secs(10), rx.recv())
            .await
            .expect("the pinned turn never answered")
            .expect("channel closed");
        assert!(matches!(part, ResponsePart::Status(StatusCode::OK, _)), "expected an OK status part");
        let bs = state.backends.lock_or_recover();
        assert_eq!(bs[0].processed_count, 1, "the pinned engine served it");
        drop(bs);
        worker.abort();
        mock0.abort();
    }

    #[test]
    fn next_task_orders_normal_before_low_inside_a_queue() {
        let mut q: VecDeque<Task> = VecDeque::new();
        q.push_back(task_with(Priority::Low));
        q.push_back(task_with(Priority::Normal));
        assert_eq!(
            next_task(Some(&q)).unwrap().priority,
            Priority::Normal,
            "a later normal task outranks an earlier low one"
        );
        // Among lows the earlier entry stands: FIFO order inside the level.
        let mut q2: VecDeque<Task> = VecDeque::new();
        q2.push_back(task_with(Priority::Low));
        q2.push_back(task_with(Priority::Low));
        assert_eq!(next_pos(&q2), Some(0), "the earliest low goes first");
    }

    #[test]
    fn an_aged_low_task_takes_a_normal_turn() {
        let now = std::time::Instant::now();
        let fresh = task_with(Priority::Low);
        assert_eq!(
            effective_priority(&fresh, now),
            Priority::Low,
            "a fresh low task defers"
        );
        let mut aged = task_with(Priority::Low);
        aged.queued_at = now - LOW_AGING;
        assert_eq!(
            effective_priority(&aged, now),
            Priority::Normal,
            "after LOW_AGING the task is scheduled as normal — no starvation"
        );
        assert_eq!(
            effective_priority(&task_with(Priority::High), now),
            Priority::High,
            "aging touches no other level"
        );
    }

    #[test]
    fn low_tasks_yield_to_normal_turns_across_tenants() {
        let active: Vec<String> = vec!["sched".into(), "user".into()];
        let mut queues: HashMap<String, VecDeque<Task>> = HashMap::new();
        queues.insert("sched".into(), std::iter::once(task_with(Priority::Low)).collect());
        queues.insert("user".into(), std::iter::once(task_with(Priority::Normal)).collect());
        let now = std::time::Instant::now();
        let (fair, low) = low_tier_split(&active, &queues, &[], now);
        assert_eq!(fair, vec![1], "the normal-fronted tenant keeps its fair turn");
        assert_eq!(
            low, vec![0],
            "the low-fronted tenant waits behind the whole rotation"
        );
        // An aged low task rejoins the fair tier: the deference is bounded.
        let mut aged = task_with(Priority::Low);
        aged.queued_at = now - LOW_AGING;
        queues.insert("sched".into(), std::iter::once(aged).collect());
        let (fair, low) = low_tier_split(&active, &queues, &[], now);
        assert_eq!(fair, vec![0, 1], "aged low queues as normal, in load order");
        assert!(low.is_empty());
        // Already-placed tenants (top) are not re-split.
        let (fair, low) = low_tier_split(&active, &queues, &[1], now);
        assert_eq!((fair.as_slice(), low.as_slice()), ([0].as_ref(), [].as_ref()));
    }

    #[test]
    fn an_operator_pin_outranks_the_tenant_claim_in_both_directions() {
        let state = new_test_state(vec!["http://127.0.0.1:11434".into()]);
        state
            .tenant_priority
            .store(TenantPriority::Global as u8, std::sync::atomic::Ordering::Relaxed);
        let k = key("thread", "m");
        let loud = prio_headers("top");
        assert_eq!(
            resolve_priority(&state, &loud, true, Some(&k)),
            Priority::Top,
            "no pin yet"
        );
        // The wire name the pin endpoint parses (POST {"level":"low"}).
        assert_eq!(Priority::from_name("low"), Some(Priority::Low));
        // Holding a conversation down at `normal` is a pin too: the claim dies.
        state.session_pins.lock_or_recover().insert(
            k.tag(),
            SessionPin {
                level: Priority::Normal,
                since: std::time::Instant::now(),
            },
        );
        assert_eq!(
            resolve_priority(&state, &loud, true, Some(&k)),
            Priority::Normal,
            "pinned down"
        );
        // A `low` pin holds even a `top` claim down to the scheduled lane.
        state.session_pins.lock_or_recover().insert(
            k.tag(),
            SessionPin {
                level: Priority::Low,
                since: std::time::Instant::now(),
            },
        );
        assert_eq!(
            resolve_priority(&state, &loud, true, Some(&k)),
            Priority::Low,
            "pinned down to the scheduled lane"
        );
        // Another conversation is untouched by this pin.
        assert_eq!(
            resolve_priority(&state, &loud, true, Some(&key("other", "m"))),
            Priority::Top
        );
    }

    #[test]
    fn a_pin_works_for_a_tag_with_nothing_live_behind_it() {
        let state = new_test_state(vec!["http://127.0.0.1:11434".into()]);
        let k = key("thread", "m");
        // Pinning must not depend on the conversation being resolvable: during
        // its very first request there is no affinity entry and the request has
        // already left the queue, and pinning then is exactly when it is wanted.
        assert_eq!(state.pin_session(&k.tag().to_uppercase(), Priority::Top), 1);
        assert_eq!(
            resolve_priority(&state, &HeaderMap::new(), false, Some(&k)),
            Priority::Top,
            "the pin applies to the conversation the tag was cut from"
        );
        // A different conversation is untouched by this pin.
        assert_eq!(
            resolve_priority(&state, &prio_headers("top"), true, Some(&key("other", "m"))),
            Priority::Top,
            "its own claim, not the pin"
        );
        // Pinning the same tag again replaces the level instead of stacking.
        assert_eq!(state.pin_session(&k.tag(), Priority::Normal), 1);
        assert_eq!(
            resolve_priority(&state, &prio_headers("top"), true, Some(&k)),
            Priority::Normal,
            "pinned down: the claim no longer lifts it"
        );
    }

    #[test]
    fn a_tenants_own_queue_runs_priority_first_then_arrival_order() {
        let q: std::collections::VecDeque<Task> = [
            Priority::Normal,
            Priority::High,
            Priority::Normal,
            Priority::Top,
        ]
        .into_iter()
        .map(task_with)
        .collect();
        assert_eq!(next_pos(&q), Some(3), "top goes first");
        let q2: std::collections::VecDeque<Task> =
            [Priority::High, Priority::Normal, Priority::High]
                .into_iter()
                .map(task_with)
                .collect();
        assert_eq!(next_pos(&q2), Some(0), "among equals the earlier one stands");
        assert_eq!(next_pos(&std::collections::VecDeque::new()), None);
        assert_eq!(next_task(Some(&q)).map(|t| t.priority), Some(Priority::Top));
    }

    #[test]
    fn a_top_session_keeps_its_backend_when_a_normal_one_would_move() {
        let state = new_test_state(vec![
            "http://127.0.0.1:11434".into(),
            "http://127.0.0.1:11435".into(),
        ]);
        state
            .sticky_ttl
            .store(1800, std::sync::atomic::Ordering::Relaxed);
        state
            .sticky_lag
            .store(0, std::sync::atomic::Ordering::Relaxed);
        let k = key("thread", "m");
        state.affinity.lock_or_recover().insert(
            k.clone(),
            Affinity {
                backend_url: "http://127.0.0.1:11434".into(),
                last_use: std::time::Instant::now(),
            hard: false,
            },
        );
        let mut backends = state.backends.lock_or_recover().clone();
        backends[0].active_requests = 1;
        let eligible = vec![0usize, 1];
        // Ordinary traffic moves on; `top` pays the overbook to stay home.
        assert_eq!(pick_sticky_backend(&state, &k, &eligible, &backends, 0, false, &|i| backends[i].active_requests), None);
        assert_eq!(pick_sticky_backend(&state, &k, &eligible, &backends, 0, true, &|i| backends[i].active_requests), Some(0));
    }

    #[test]
    fn session_labels_arrive_safe_and_short() {
        assert_eq!(
            sanitize_label(Some("Refactor  auth module")),
            Some("refactor-auth-module".into())
        );
        assert_eq!(
            sanitize_label(Some("  --hi\tthere\u{7}--  ")),
            Some("hi-there".into()),
            "control characters and edge dashes go"
        );
        assert_eq!(sanitize_label(Some("")), None);
        assert_eq!(sanitize_label(Some("   \n ")), None);
        assert_eq!(
            sanitize_label(Some(&"x".repeat(200))).map(|s| s.len()),
            Some(64),
            "capped"
        );
        // Letters outside ASCII survive: the label is display text the proxy
        // never puts in a header of its own.
        assert_eq!(
            sanitize_label(Some("Refaktor äuth")),
            Some("refaktor-äuth".into())
        );
    }

    #[test]
    fn identity_from_the_user_header_is_bounded_and_clean() {
        assert_eq!(sanitize_identity("alice"), "alice");
        assert_eq!(sanitize_identity(" Alice Chen "), "Alice-Chen");
        // ANSI escapes and other control characters never reach the log or the
        // dashboard verbatim (the sequence's introducer is gone, so what is left is
        // inert text).
        assert_eq!(
            sanitize_identity("al\u{1b}[31mice\u{7}"),
            "al-[31mice",
            "the escape bytes go and the split collapses to one dash"
        );
        assert_eq!(sanitize_identity("\u{1b}\u{7}"), "anonymous");
        // A `:` would let a keyless tenant spell itself into the reserved
        // `unverified:<name>` namespace.
        assert_eq!(sanitize_identity("unverified:alice"), "unverifiedalice");
        assert_eq!(sanitize_identity("a".repeat(300).as_str()).chars().count(), 64);
        // Letters outside ASCII survive — this is a name, not a header value.
        assert_eq!(sanitize_identity("josé"), "josé");
        for empty in ["", "   ", "\n\t", "---", ":::", "\u{7}"] {
            assert_eq!(sanitize_identity(empty), "anonymous", "{empty:?}");
        }
    }

    #[test]
    fn a_forged_unverified_claim_cannot_reach_the_namespace() {
        // Whatever the client sends, the reserved prefix is only ever produced
        // by the proxy itself.
        assert_eq!(sanitize_identity("unverified:alice"), "unverifiedalice");
        assert_eq!(sanitize_identity("unverified: alice"), "unverified-alice");
    }

    /// The identity a keyless request is queued under, through the same entry
    /// point `proxy_handler` uses.
    #[test]
    fn the_claimed_identity_is_the_sanitized_one() {
        let state = new_test_state(vec!["http://127.0.0.1:9".into()]);
        add_test_tenant(&state, "alice", "alice-key-123");
        assert_eq!(state.unkeyed_identity("alice"), "unverified:alice");
        assert_eq!(state.unkeyed_identity("unverified:alice"), "unverifiedalice");
        assert_eq!(state.unkeyed_identity("\u{1b}\u{7}"), "anonymous");
        assert_eq!(state.unkeyed_identity(""), "anonymous");
    }

    /// The conversation id used by the routing tests below, as the scheduler
    /// would derive it from the request's body.
    fn body_key(body: &str, model: &str) -> Option<SessionKey> {
        derive_session_key(
            StickyMode::Prompt,
            "/v1/chat/completions",
            &HeaderMap::new(),
            body.as_bytes(),
            Some(model),
            "tester",
        )
    }

    /// Enqueues `body` under user "tester" with the session key the proxy would
    /// have derived from it.
    fn enqueue_chat_with_key(
        state: &Arc<AppState>,
        model: &str,
        body: String,
        session_key: Option<SessionKey>,
    ) -> mpsc::Receiver<ResponsePart> {
        let (tx, rx) = mpsc::channel(32);
        let body = Bytes::from(body);
        state
            .queued_bytes
            .fetch_add(body.len() as u64, std::sync::atomic::Ordering::Relaxed);
        state
            .queues
            .lock_or_recover()
            .entry("tester".to_string())
            .or_default()
            .push_back(Task {
                kind: None,
                link: None,
                method: Method::POST,
                queue_ms: crate::convlog::now_unix_millis(),
                conv_key: "t·1".into(),
                tools: vec![],
                path: "/v1/chat/completions".into(),
                headers: HeaderMap::new(),
                body,
                responder: tx,
                requested_model: Some(model.to_string()),
        asked_model: None,
                stuck_warned: false,
                cache_passes: 0,
                queued_at: std::time::Instant::now(),
                key_label: None,
                session_key,
                session_label: None,
                priority: Default::default(),
            rid: 1,
            redact_text: false,
            });
        rx
    }

    #[test]
    fn session_key_prefers_explicit_ids_and_fingerprints_the_prompt() {
        let body = r#"{"model":"m","messages":[{"role":"user","content":"hi"}]}"#;

        // Off: no affinity at all, whatever the request looks like.
        assert!(
            derive_session_key(
                StickyMode::Off,
                "/v1/chat/completions",
                &HeaderMap::new(),
                body.as_bytes(),
                Some("m"),
                "tester",
            )
            .is_none()
        );

        // An explicit id (header or body) wins over the fingerprint in every
        // mode that looks at the body at all.
        let mut headers = HeaderMap::new();
        headers.insert("X-Session-Id", "thread-7".parse().unwrap());
        let k = derive_session_key(
            StickyMode::Prompt,
            "/v1/chat/completions",
            &headers,
            body.as_bytes(),
            Some("m"),
            "tester",
        )
        .unwrap();
        assert_eq!(k.conversation, "thread-7");
        assert_eq!(k.model, "m");
        let k = derive_session_key(
            StickyMode::Header,
            "/v1/chat/completions",
            &HeaderMap::new(),
            br#"{"model":"m","prompt_cache_key":"pc-1","prompt":"x"}"#,
            Some("m"),
            "tester",
        )
        .unwrap();
        assert_eq!(k.conversation, "pc-1");

        // `header` mode does not guess from the prompt, `prompt` mode does.
        assert!(
            derive_session_key(
                StickyMode::Header,
                "/v1/chat/completions",
                &HeaderMap::new(),
                body.as_bytes(),
                Some("m"),
                "tester",
            )
            .is_none()
        );
        let fp = derive_session_key(
            StickyMode::Prompt,
            "/v1/chat/completions",
            &HeaderMap::new(),
            body.as_bytes(),
            Some("m"),
            "tester",
        )
        .unwrap();
        assert!(fp.conversation.starts_with("p:"));

        // Identity mode pins a whole tenant id, and `identity` is not `prompt`.
        assert_eq!(
            derive_session_key(
                StickyMode::Identity,
                "/api/chat",
                &HeaderMap::new(),
                body.as_bytes(),
                Some("m"),
                "tester",
            )
            .unwrap()
            .conversation,
            "u:tester"
        );

        // Routes without a conversation to keep warm are never keyed.
        assert!(
            derive_session_key(
                StickyMode::Prompt,
                "/v1/embeddings",
                &headers,
                body.as_bytes(),
                Some("m"),
                "tester",
            )
            .is_none()
        );
    }

    #[test]
    fn prompt_fingerprint_ignores_formatting_and_leading_system_turn() {
        let mk = |body: String| body_key(&body, "m").unwrap();
        let base = mk(
            r#"{"model":"m","messages":[{"role":"user","content":"first question"},{"role":"assistant","content":"answer"}]}"#.into(),
        );
        // Same conversation, different serialization: whitespace and the order
        // the fields appear in must not change the key.
        let same = mk(
            r#"{  "messages" : [ { "content" : "first question", "role" : "user" },
                  {"role": "assistant", "content": "answer"} ], "model": "m" }"#.into(),
        );
        assert_eq!(base, same);

        // A boilerplate system turn in front is not part of the identity.
        let with_system = mk(
            r#"{"model":"m","messages":[{"role":"system","content":"You are helpful"},{"role":"user","content":"first question"},{"role":"assistant","content":"answer"}]}"#.into(),
        );
        assert_eq!(base, with_system);

        // The same thread two turns later — the reply and the new question are
        // appended, and the key must not move with them. This is the property the
        // whole feature rests on: hash anything that grows and every turn looks
        // like a new conversation.
        let turn2 = mk(
            r#"{"model":"m","messages":[{"role":"user","content":"first question"},{"role":"assistant","content":"answer"},{"role":"user","content":"and then?"}]}"#.into(),
        );
        assert_eq!(base, turn2);

        // Another conversation, another key; so is another model.
        assert_ne!(
            base,
            mk(r#"{"model":"m","messages":[{"role":"user","content":"totally different"}]}"#.into())
        );


        // Nothing to fingerprint: no key rather than a guess.
        assert!(body_key(r#"{"model":"m","stream":true}"#, "m").is_none());
        assert!(body_key("not json at all", "m").is_none());
    }

    #[test]
    fn affinity_prune_drops_stale_entries_and_backends_that_are_gone() {
        let state = new_test_state(vec!["http://127.0.0.1:11434".into()]);
        state
            .sticky_ttl
            .store(1800, std::sync::atomic::Ordering::Relaxed);
        state
            .sticky_max_entries
            .store(2, std::sync::atomic::Ordering::Relaxed);
        {
            let mut table = state.affinity.lock_or_recover();
            // Already past the TTL.
            table.insert(
                key("stale", "m"),
                Affinity {
                    backend_url: "http://127.0.0.1:11434".into(),
                    last_use: std::time::Instant::now()
                        - std::time::Duration::from_secs(1900),
                hard: false,
                },
            );
            // Points at a backend the proxy no longer has.
            table.insert(
                key("ghost", "m"),
                Affinity {
                    backend_url: "http://127.0.0.1:9".into(),
                    last_use: std::time::Instant::now(),
                hard: false,
                },
            );
            for id in ["fresh-b", "fresh-a"] {
                table.insert(
                    key(id, "m"),
                    Affinity {
                        backend_url: "http://127.0.0.1:11434".into(),
                        last_use: std::time::Instant::now(),
                    hard: false,
                    },
                );
            }
        }
        prune_affinity(&state);
        let table = state.affinity.lock_or_recover();
        assert_eq!(table.len(), 2, "past the cap the idlest entries go first");
        assert!(table.contains_key(&key("fresh-b", "m")));
        assert!(table.contains_key(&key("fresh-a", "m")));
    }

    /// The remembered backend keeps the conversation even though the other one
    /// is just as free — the whole point: reprefilling a 200k context costs far
    /// more than leaving capacity unused.
    #[tokio::test]
    async fn sticky_routing_keeps_a_conversation_on_its_backend() {
        let home = spawn_mock_backend(M_V1_MODELS, None).await; // A: remembered
        let peer = spawn_mock_backend(M_V1_MODELS, None).await; // B: equally free
        let state = new_test_state(vec![home.0.clone(), peer.0.clone()]);
        {
            let mut backends = state.backends.lock_or_recover();
            openai_backend_state(&mut backends[0], &["m"]);
            openai_backend_state(&mut backends[1], &["m"]);
        }
        sticky_on(&state, StickyMode::Prompt, 0);

        let body = r#"{"model":"m","messages":[{"role":"user","content":"long story"}]}"#.to_string();
        let k = body_key(&body, "m").unwrap();
        state.affinity.lock_or_recover().insert(
            k.clone(),
            Affinity {
                backend_url: home.0.clone(),
                last_use: std::time::Instant::now(),
            hard: false,
            },
        );

        let _rx = enqueue_chat_with_key(&state, "m", body, Some(k));
        let worker = tokio::spawn(run_worker(state.clone()));
        let picked = wait_for_picked_backend(&state)
            .await
            .expect("no backend picked up the request within 10s");
        // Round-robin from last_backend_idx = 0 would have chosen backend 1.
        assert_eq!(picked, 0);
        wait_for_completion(&state, picked).await;
        assert_eq!(state.backends.lock_or_recover()[1].processed_count, 0);

        worker.abort();
        home.1.abort();
        peer.1.abort();
    }

    /// A remembered backend that cannot take the request now (or is running
    /// more than `sticky_lag` more than the lightest eligible one) loses the
    /// conversation, and the mapping follows the move so the turn after it does
    /// not move twice. Busy backends are stated as counters here, which is what
    /// the picker reads; the end-to-end test above covers the live path.
    /// A hard engine pin (lease mode, design D6) is no preference: the
    /// conversation keeps coming back to its engine however idle the other
    /// one is — its turn queues behind its own engine's work. When the
    /// health round sees the engine offline the pin is released, the session
    /// routes normally, and the returned engine causes no move back.
    #[test]
    fn a_pinned_session_ignores_an_empty_engine_and_dies_when_offline() {
        let state = new_test_state(vec![
            "http://127.0.0.1:11434".into(),
            "http://127.0.0.1:11435".into(),
        ]);
        state
            .sticky_ttl
            .store(1800, std::sync::atomic::Ordering::Relaxed);
        state
            .sticky_lag
            .store(0, std::sync::atomic::Ordering::Relaxed);
        let k = key("thread", "m");
        pin_engine(&state, &k, "http://127.0.0.1:11434");
        let backends: Vec<BackendStatus> = state.backends.lock_or_recover().clone();
        let eligible: Vec<usize> = vec![0, 1];
        let mut busy = backends.clone();
        busy[0].active_requests = 5;
        // Pinned: the lag bar is skipped, the turn queues behind its own
        // engine even with the other one idle.
        assert_eq!(
            pick_sticky_backend(&state, &k, &eligible, &busy, 0, false, &|i| busy[i].active_requests),
            Some(0),
            "a hard pin ignores the emptier engine"
        );
        // An ordinary (fair-mode) sticky preference loses the conversation
        // at the same load — the preference rules are untouched.
        state
            .affinity
            .lock_or_recover()
            .get_mut(&k)
            .unwrap()
            .hard = false;
        assert_eq!(pick_sticky_backend(&state, &k, &eligible, &busy, 0, false, &|i| busy[i].active_requests), None);
        // Offline releases the pin entirely: normal eligibility routes the
        // next turn, and the pin never re-arms for the old engine.
        pin_engine(&state, &k, "http://127.0.0.1:11434");
        release_offline_engine_pins(&state, &["http://127.0.0.1:11434".to_string()]);
        assert_eq!(pick_sticky_backend(&state, &k, &eligible, &busy, 0, false, &|i| busy[i].active_requests), None);
        // An unrelated pin stays: only the offline engine's pins die.
        let k2 = key("other", "m");
        pin_engine(&state, &k2, "http://127.0.0.1:11435");
        release_offline_engine_pins(&state, &["http://127.0.0.1:11434".to_string()]);
        assert!(state
            .affinity
            .lock_or_recover()
            .get(&k2)
            .is_some_and(|a| a.hard));
    }

    #[test]
    fn a_busy_sticky_backend_loses_the_conversation() {
        let state = new_test_state(vec![
            "http://127.0.0.1:11434".into(),
            "http://127.0.0.1:11435".into(),
        ]);
        state
            .sticky_ttl
            .store(1800, std::sync::atomic::Ordering::Relaxed);
        let k = key("thread", "m");
        state.affinity.lock_or_recover().insert(
            k.clone(),
            Affinity {
                backend_url: "http://127.0.0.1:11434".into(),
                last_use: std::time::Instant::now(),
            hard: false,
            },
        );
        let backends: Vec<BackendStatus> = state.backends.lock_or_recover().clone();
        let eligible: Vec<usize> = vec![0, 1];

        // No slack allowed and the remembered backend is the busiest: move.
        state
            .sticky_lag
            .store(0, std::sync::atomic::Ordering::Relaxed);
        let mut busy = backends.clone();
        busy[0].active_requests = 1;
        assert_eq!(
            pick_sticky_backend(&state, &k, &eligible, &busy, 0, false, &|i| busy[i].active_requests),
            None
        );

        // One slot of slack, same load: it stays home.
        state
            .sticky_lag
            .store(1, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(
            pick_sticky_backend(&state, &k, &eligible, &busy, 0, false, &|i| busy[i].active_requests),
            Some(0)
        );

        // The remembered backend no longer serves the model: not eligible.
        state
            .sticky_lag
            .store(0, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(pick_sticky_backend(&state, &k, &[1], &backends, 0, false, &|i| backends[i].active_requests), None);

        // Remembered for longer than the TTL: forgotten.
        state
            .sticky_ttl
            .store(1, std::sync::atomic::Ordering::Relaxed);
        state
            .affinity
            .lock_or_recover()
            .get_mut(&k)
            .unwrap()
            .last_use = std::time::Instant::now() - std::time::Duration::from_secs(30);
        assert_eq!(
            pick_sticky_backend(&state, &k, &eligible, &backends, 0, false, &|i| backends[i].active_requests),
            None
        );

        // And a move is remembered: the next turn comes back to the new backend.
        record_affinity(&state, &k, "http://127.0.0.1:11435");
        state
            .sticky_ttl
            .store(1800, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(
            pick_sticky_backend(&state, &k, &eligible, &backends, 0, false, &|i| backends[i].active_requests),
            Some(1)
        );
    }

    #[tokio::test]
    async fn queued_body_bytes_are_capped() {
        let state = new_test_state_with_budget(vec!["http://127.0.0.1:9".into()], 1_000);

        let call = |body: &'static [u8]| {
            let state = state.clone();
            let mut headers = HeaderMap::new();
            headers.insert("X-User-ID", "tester".parse().expect("header value"));
            async move {
                proxy_handler(
                    State(state),
                    ConnectInfo("127.0.0.1:41002".parse().expect("addr")),
                    Method::POST,
                    headers,
                    axum::extract::OriginalUri("/api/chat".parse().expect("uri")),
                    Bytes::from_static(body),
                )
                .await
                .into_response()
            }
        };

        // Bodies already waiting take the budget close to its limit.
        state
            .queued_bytes
            .store(900, std::sync::atomic::Ordering::Relaxed);
        let res = call(&[b'x'; 200]).await;
        assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            state
                .queued_bytes
                .load(std::sync::atomic::Ordering::Relaxed),
            900,
            "a refused request must not consume budget"
        );
        assert_eq!(
            state.dropped_counts.lock_or_recover().get("tester").copied(),
            Some(1)
        );

        // With the queues empty, a body larger than the whole budget is still
        // admitted — it waits for a backend instead of being refused, so an
        // oversized request can never lock the proxy out of progress. No
        // worker runs, so an admitted request simply never completes.
        state
            .queued_bytes
            .store(0, std::sync::atomic::Ordering::Relaxed);
        let admitted =
            tokio::time::timeout(std::time::Duration::from_millis(300), call(&[b'y'; 4_000]))
                .await;
        assert!(
            admitted.is_err(),
            "an oversized body on an empty queue must be admitted, not refused"
        );
        assert_eq!(
            state
                .queued_bytes
                .load(std::sync::atomic::Ordering::Relaxed),
            4_000,
            "an admitted request must claim its body's budget"
        );
    }

    #[tokio::test]
    async fn idle_users_are_pruned_but_active_ones_kept() {
        let state = new_test_state(vec!["http://127.0.0.1:9".into()]);
        let now = std::time::Instant::now();
        let a_while_ago = now
            .checked_sub(std::time::Duration::from_secs(1))
            .expect("monotonic clock has a second of history");

        {
            let mut scores = state.fair_share.lock_or_recover();
            // Seen a while back, nothing queued → prunable.
            scores.insert(
                "stale".into(),
                FairShare {
                    score: 0.0,
                    updated: a_while_ago,
                },
            );
            // Seen just now → kept regardless.
            scores.insert("recent".into(), FairShare::new(now));
            // Seen a while back, but still has a request waiting → kept.
            scores.insert(
                "waiting".into(),
                FairShare {
                    score: 0.0,
                    updated: a_while_ago,
                },
            );
        }
        state
            .processed_counts
            .lock_or_recover()
            .insert("stale".into(), 7);
        state
            .user_ips
            .lock_or_recover()
            .insert("stale".into(), "127.0.0.1".parse().expect("ip"));
        let (tx, rx) = mpsc::channel(32);
        {
            state
                .queues
                .lock_or_recover()
                .entry("waiting".to_string())
                .or_default()
                .push_back(Task {
                    kind: None,
                    link: None,
                    method: Method::POST,
                    queue_ms: crate::convlog::now_unix_millis(),
                    conv_key: "t·1".into(),
                    tools: vec![],
                    path: "/api/chat".into(),
                    headers: HeaderMap::new(),
                    body: Bytes::from_static(b"{}"),
                    responder: tx,
                    requested_model: None,
        asked_model: None,
                    stuck_warned: false,
                    cache_passes: 0,
                    queued_at: now,
                    key_label: None,
                    session_key: None,
                    session_label: None,
                    priority: Default::default(),
                rid: 1,
                redact_text: false,
                });
        }

        prune_idle_users(&state, std::time::Duration::from_millis(500));

        let scores = state.fair_share.lock_or_recover();
        assert!(!scores.contains_key("stale"), "idle user should be dropped");
        assert!(scores.contains_key("recent"), "recently seen user stays");
        assert!(
            scores.contains_key("waiting"),
            "a user with a queued request must never be dropped"
        );
        // The stale user's other bookkeeping goes with them...
        assert!(!state.processed_counts.lock_or_recover().contains_key("stale"));
        assert!(!state.user_ips.lock_or_recover().contains_key("stale"));
        // ...and the waiting user's request is still queued.
        assert_eq!(state.queues.lock_or_recover()["waiting"].len(), 1);
        drop(rx);
    }

    #[tokio::test]
    async fn model_listing_is_merged_across_backends() {
        let (url_a, mock_a) = spawn_mock_backend(
            r#"{"object":"list","data":[{"id":"qwen3.8-27b"},{"id":"shared"}]}"#,
            None,
        )
        .await;
        let (url_b, mock_b) = spawn_mock_backend(
            r#"{"object":"list","data":[{"id":"shared"},{"id":"ovisocr2@q4_k_m"}]}"#,
            None,
        )
        .await;
        let state = new_test_state(vec![url_a, url_b]);
        {
            let mut backends = state.backends.lock_or_recover();
            for b in backends.iter_mut() {
                b.is_online = true;
                b.api_type = BackendApiType::OpenAi;
            }
        }

        let res = aggregate_model_list(&state, "/v1/models")
            .await
            .expect("both backends answer");
        let v = response_json(res).await;

        // The first answering backend's envelope is kept...
        assert_eq!(v["object"], "list");
        // ...and every backend's models are visible at once, deduped, in
        // backend order. Proxying to one backend showed only half of these.
        let ids: Vec<&str> = v["data"]
            .as_array()
            .expect("data array")
            .iter()
            .map(|m| m["id"].as_str().expect("id"))
            .collect();
        assert_eq!(ids, vec!["qwen3.8-27b", "shared", "ovisocr2@q4_k_m"]);

        mock_a.abort();
        mock_b.abort();
    }

    /// A listing route is answered once per TTL rather than once per client
    /// poll: apps poll `/v1/models` on a timer, and every poll used to mean one
    /// fresh request to every online backend.
    #[tokio::test]
    async fn model_listing_is_cached_until_something_changes() {
        use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
        let hits = Arc::new(AtomicUsize::new(0));
        let counter = hits.clone();
        let app = axum::Router::new().route(
            "/v1/models",
            axum::routing::get(move || {
                let counter = counter.clone();
                async move {
                    counter.fetch_add(1, Relaxed);
                    axum::Json(serde_json::json!({"data": [{"id": "cached-model"}]}))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind listing mock");
        let url = format!("http://{}", listener.local_addr().expect("addr"));
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let state = new_test_state(vec![url]);
        {
            let mut backends = state.backends.lock_or_recover();
            for b in backends.iter_mut() {
                b.is_online = true;
                b.api_type = BackendApiType::OpenAi;
            }
        }

        for _ in 0..3 {
            let v = response_json(
                aggregate_model_list(&state, "/v1/models")
                    .await
                    .expect("backend answers"),
            )
            .await;
            assert_eq!(v["data"][0]["id"], "cached-model");
        }
        assert_eq!(hits.load(Relaxed), 1, "three polls, one fan-out");

        // Hiding a model must show on the next request, not after the TTL.
        hide_models(&state, "cached-model", vec![]);
        let v = response_json(
            aggregate_model_list(&state, "/v1/models")
                .await
                .expect("still answered"),
        )
        .await;
        assert!(
            v["data"].as_array().expect("data array").is_empty(),
            "the cached listing survived the policy change: {v}"
        );
        assert_eq!(hits.load(Relaxed), 2, "the policy change forced a fresh probe");
    }

    /// How CLM / Kev answer `GET /v1/models` — the System One envelope, not
    /// OpenAI's `{"data":[{"id":…}]}`.
    const SYSTEMONE_V1_MODELS: &str =
        r#"{"models":[{"name":"shared"},{"name":"clm-latest","description":"decision model"}]}"#;

    #[tokio::test]
    async fn model_listing_merges_openai_and_system_one_envelopes() {
        let (url_openai, mock_openai) = spawn_mock_backend(
            r#"{"object":"list","data":[{"id":"a"},{"id":"shared"}]}"#,
            None,
        )
        .await;
        let (url_sysone, mock_sysone) = spawn_mock_backend(SYSTEMONE_V1_MODELS, None).await;
        let state = new_test_state(vec![url_openai, url_sysone]);
        {
            let mut backends = state.backends.lock_or_recover();
            backends[0].is_online = true;
            backends[0].api_type = BackendApiType::OpenAi;
            backends[1].is_online = true;
            backends[1].api_type = ApiSet::SYSTEMONE;
        }

        let v = response_json(
            aggregate_model_list(&state, "/v1/models")
                .await
                .expect("both envelopes merge into one list"),
        )
        .await;

        // The first answering backend's envelope is still the one reused...
        assert_eq!(v["object"], "list");
        // ...and both envelopes are in it, deduped by name with the first writer
        // winning. Before this, the System One backend contributed nothing at
        // all: its array is called `models`, not `data`.
        let ids: Vec<&str> = v["data"]
            .as_array()
            .expect("data array")
            .iter()
            .map(|m| m["id"].as_str().expect("id"))
            .collect();
        assert_eq!(ids, vec!["a", "shared", "clm-latest"]);
        // The foreign entry is only re-keyed (`name` → `id`); its own metadata
        // survives untouched, as every other entry's does.
        assert_eq!(v["data"][2]["description"], "decision model");
        assert!(v["data"][2].get("name").is_none());
        // The merged answer stays a single envelope, not both side by side.
        assert!(v.get("models").is_none());

        mock_openai.abort();
        mock_sysone.abort();
    }

    /// The ordering that regressed in P1: a System One backend configured FIRST
    /// answers `/v1/models` as `{"models":[{"name":…}]}`, and reusing *that*
    /// body as the answer envelope re-keyed the merged list — breaking OpenAI SDK
    /// clients on a route the README advertises as OpenAI-compatible. The answer
    /// envelope is fixed by the route, so it stays `data`/`id`.
    #[tokio::test]
    async fn v1_models_answers_in_openai_envelope_when_system_one_is_first() {
        let (url_sysone, mock_sysone) = spawn_mock_backend(SYSTEMONE_V1_MODELS, None).await;
        let (url_openai, mock_openai) = spawn_mock_backend(QWEN_V1_MODELS, None).await;
        let state = new_test_state(vec![url_sysone, url_openai]);
        {
            let mut backends = state.backends.lock_or_recover();
            backends[0].is_online = true;
            backends[0].api_type = ApiSet::SYSTEMONE;
            backends[1].is_online = true;
            backends[1].api_type = BackendApiType::OpenAi;
        }

        let v = response_json(
            aggregate_model_list(&state, "/v1/models")
                .await
                .expect("both backends answer"),
        )
        .await;

        let ids: Vec<&str> = v["data"]
            .as_array()
            .expect("data array — the first answerer must not re-key it")
            .iter()
            .map(|m| m["id"].as_str().expect("id"))
            .collect();
        assert_eq!(ids, vec!["shared", "clm-latest", "qwen3.8-27b"]);
        // One envelope, never both: the array the System One body reported its
        // listing under is dropped once it has been read into `data`.
        assert!(v.get("models").is_none());
        // The foreign entry keeps its own metadata through the re-key.
        assert_eq!(v["data"][1]["description"], "decision model");
        assert!(v["data"][1].get("name").is_none());

        mock_sysone.abort();
        mock_openai.abort();
    }

    #[tokio::test]
    async fn model_listing_skips_incompatible_and_offline_backends() {
        let (url_a, mock_a) = spawn_mock_backend(QWEN_V1_MODELS, None).await;
        let (url_b, mock_b) =
            spawn_mock_backend(r#"{"object":"list","data":[{"id":"never-listed"}]}"#, None).await;
        let state = new_test_state(vec![url_a, url_b]);
        {
            let mut backends = state.backends.lock_or_recover();
            backends[0].is_online = true;
            backends[0].api_type = BackendApiType::OpenAi;
            // Speaks a different dialect: must not be asked for /v1/models.
            backends[1].is_online = true;
            backends[1].api_type = BackendApiType::Ollama;
        }

        let v = response_json(
            aggregate_model_list(&state, "/v1/models")
                .await
                .expect("the OpenAI backend answers"),
        )
        .await;
        let ids: Vec<&str> = v["data"]
            .as_array()
            .expect("data array")
            .iter()
            .map(|m| m["id"].as_str().expect("id"))
            .collect();
        assert_eq!(ids, vec!["qwen3.8-27b"]);

        // With no compatible backend online there is nothing to merge, and the
        // caller falls back to the normal queued proxy path. Going offline is
        // what a health round reports, and a round that changes anything clears
        // the cached listing — simulated here because the test flips the flag
        // directly.
        {
            let mut backends = state.backends.lock_or_recover();
            backends[0].is_online = false;
        }
        clear_listing_cache(&state);
        assert!(aggregate_model_list(&state, "/v1/models").await.is_none());

        mock_a.abort();
        mock_b.abort();
    }

    /// Mark `b` as an online System One backend that serves `models` and cannot
    /// list them itself (what `kind: systemone` + a Laya server produce).
    fn systemone_backend_state(b: &mut BackendStatus, models: &[&str]) {
        b.is_online = true;
        b.api_type = ApiSet::SYSTEMONE;
        b.available_models = Arc::new(set(models));
    }

    /// Laya answers `GET /v1/models` with its own 404, so before this fallback
    /// the listing route had nothing to merge, returned `None`, and the request
    /// was proxied — handing the client Laya's 404. A model nobody can list is a
    /// model nobody sends, however well it routes, so the names the proxy already
    /// knows (`available_models`: declared in `appconf.yaml`, kept by the probe)
    /// are answered instead, in the envelope of the route being asked.
    #[tokio::test]
    async fn model_listing_falls_back_to_backend_state_when_nothing_answers() {
        let (url, mock) = spawn_mock_backend_without_listing().await;
        let state = new_test_state(vec![url]);
        {
            let mut backends = state.backends.lock_or_recover();
            systemone_backend_state(&mut backends[0], &["multilingual"]);
        }

        let res = aggregate_model_list(&state, "/v1/models")
            .await
            .expect("a known name is enough to answer");
        assert_eq!(res.status(), StatusCode::OK);
        let v = response_json(res).await;
        assert_eq!(v["data"], serde_json::json!([{"id": "multilingual"}]));
        // The route's envelope, not the other one — synthesising does not
        // re-key `/v1/models` into the System One shape.
        assert!(v.get("models").is_none());

        let res = aggregate_model_list(&state, "/api/tags")
            .await
            .expect("the same names answer /api/tags");
        assert_eq!(res.status(), StatusCode::OK);
        let v = response_json(res).await;
        assert_eq!(v["models"], serde_json::json!([{"name": "multilingual"}]));
        assert!(v.get("data").is_none());

        mock.abort();
    }

    /// The mixed deployment: Laya (no listing endpoint, configured first) next
    /// to a CLM that answers its own. Both must be visible, and CLM's rich entry
    /// must survive a same-named synthesised one — synthesised entries are
    /// appended after the live ones precisely so they can never shadow metadata
    /// (`description`, `release_date`, `size`, `digest`) that only the backend
    /// itself can report.
    #[tokio::test]
    async fn model_listing_keeps_live_entries_over_synthesised_ones() {
        let (url_laya, mock_laya) = spawn_mock_backend_without_listing().await;
        let (url_clm, mock_clm) = spawn_mock_backend(SYSTEMONE_V1_MODELS, None).await;
        let state = new_test_state(vec![url_laya, url_clm]);
        {
            let mut backends = state.backends.lock_or_recover();
            // `clm-latest` is a name Laya knows about too (shared deployment):
            // CLM's entry for it must win even though Laya is listed first.
            systemone_backend_state(&mut backends[0], &["clm-latest", "multilingual"]);
            systemone_backend_state(&mut backends[1], &["shared", "clm-latest"]);
        }

        let v = response_json(
            aggregate_model_list(&state, "/v1/models")
                .await
                .expect("the answering backend plus the silent one's names merge"),
        )
        .await;
        let ids: Vec<&str> = v["data"]
            .as_array()
            .expect("data array")
            .iter()
            .map(|m| m["id"].as_str().expect("id"))
            .collect();
        assert_eq!(ids, vec!["shared", "clm-latest", "multilingual"]);
        // No duplicates, and the live entry kept its own metadata.
        assert_eq!(ids.len(), ids.iter().collect::<HashSet<_>>().len());
        assert_eq!(v["data"][1]["description"], "decision model");
        // The synthesised entry carries nothing but the route's name field.
        assert_eq!(v["data"][2], serde_json::json!({"id": "multilingual"}));

        mock_laya.abort();
        mock_clm.abort();
    }

    /// Every backend failed the listing route: the answer is a synthesised 200,
    /// not `None` (which would let the request fall through to a backend's 404).
    #[tokio::test]
    async fn model_listing_synthesises_200_instead_of_falling_through() {
        let (url_a, mock_a) = spawn_mock_backend_without_listing().await;
        let (url_b, mock_b) = spawn_mock_backend_without_listing().await;
        let state = new_test_state(vec![url_a, url_b]);
        {
            let mut backends = state.backends.lock_or_recover();
            systemone_backend_state(&mut backends[0], &["multilingual"]);
            systemone_backend_state(&mut backends[1], &["clm-latest"]);
        }

        for (endpoint, key, field) in [
            ("/v1/models", "data", "id"),
            ("/api/tags", "models", "name"),
        ] {
            let res = aggregate_model_list(&state, endpoint)
                .await
                .expect("names are enough: no fall-through to a backend 404");
            assert_eq!(res.status(), StatusCode::OK, "{endpoint} must answer 200");
            let v = response_json(res).await;
            let names: Vec<&str> = v[key]
                .as_array()
                .unwrap_or_else(|| panic!("{endpoint} answers in its own {key} envelope"))
                .iter()
                .map(|m| m[field].as_str().expect(field))
                .collect();
            assert_eq!(names, vec!["multilingual", "clm-latest"]);
        }

        mock_a.abort();
        mock_b.abort();
    }

    /// The other side of the fallback, and the reason it is limited to the
    /// System One family: a backend of another family that cannot serve this
    /// route still contributes nothing, so an existing Ollama / LM Studio /
    /// OpenAI deployment keeps taking the live-body path (or the normal proxy
    /// fall-through) with byte-identical output.
    #[tokio::test]
    async fn model_listing_invents_nothing_for_an_incompatible_family() {
        let (url, mock) = spawn_mock_backend_without_listing().await;
        let state = new_test_state(vec![url]);
        {
            let mut backends = state.backends.lock_or_recover();
            backends[0].is_online = true;
            backends[0].api_type = BackendApiType::Ollama;
            backends[0].available_models = Arc::new(set(&["llama3"]));
        }

        // `/v1/models` is not an Ollama route: nothing is asked, nothing is
        // invented, and the caller falls back to the normal queued proxy path.
        assert!(aggregate_model_list(&state, "/v1/models").await.is_none());

        mock.abort();
    }

    #[tokio::test]
    async fn metadata_request_is_served_by_a_busy_backend() {
        let (url, mock) = spawn_mock_backend(QWEN_V1_MODELS, None).await;
        let state = new_test_state(vec![url]);
        {
            let mut backends = state.backends.lock_or_recover();
            backends[0].is_online = true;
            backends[0].api_type = BackendApiType::OpenAi;
            backends[0].available_models = Arc::new(set(&["qwen3.8-27b"]));
            // A generation holds the only slot (max_concurrent_per_backend = 1)
            // and a model load is running on top of it.
            backends[0].active_requests = 1;
        }
        state.control_ops.lock_or_recover().insert(
            0,
            crate::control::ControlOp {
                backend_idx: 0,
                action: crate::control::ControlAction::Load,
                requested: "qwen3.8-27b".into(),
                canonical: "qwen3.8-27b".into(),
                identifier: None,
                started: std::time::Instant::now(),
            },
        );

        // Queued first: a chat request that cannot run until the slot frees.
        let _chat_rx = enqueue_qwen_request(&state);
        // Queued behind it, same user: a metadata read.
        let (tx, mut rx) = mpsc::channel(32);
        state
            .queues
            .lock_or_recover()
            .entry("tester".to_string())
            .or_default()
            .push_back(Task {
                kind: None,
                link: None,
                method: Method::GET,
                queue_ms: crate::convlog::now_unix_millis(),
                conv_key: "t·1".into(),
                tools: vec![],
                path: "/v1/models".into(),
                headers: HeaderMap::new(),
                body: Bytes::new(),
                responder: tx,
                requested_model: None,
        asked_model: None,
                stuck_warned: false,
                cache_passes: 0,
                queued_at: std::time::Instant::now(),
                key_label: None,
                session_key: None,
                session_label: None,
                priority: Default::default(),
            rid: 1,
            redact_text: false,
            });

        let worker = tokio::spawn(run_worker(state.clone()));

        // The metadata read is answered even though the backend is at capacity
        // AND control-busy — it never waits on the generation ahead of it.
        let part = tokio::time::timeout(std::time::Duration::from_secs(10), rx.recv())
            .await
            .expect("metadata request was not served within 10s");
        match part {
            Some(ResponsePart::Status(status, _)) => assert_eq!(status, StatusCode::OK),
            other => panic!("expected a status part, got {:?}", other.is_some()),
        }

        {
            let backends = state.backends.lock_or_recover();
            // It never took the inference slot: still just the generation.
            assert_eq!(backends[0].active_requests, 1);
            // And it did not evict the chat request, which is still waiting.
            assert_eq!(state.queues.lock_or_recover()["tester"].len(), 1);
        }

        worker.abort();
        mock.abort();
    }

    #[tokio::test]
    async fn abandoned_requests_are_not_counted_as_throughput() {
        let (url, mock) = spawn_mock_backend(QWEN_V1_MODELS, None).await;
        let state = new_test_state(vec![url]);
        {
            let mut backends = state.backends.lock_or_recover();
            backends[0].is_online = true;
            backends[0].api_type = BackendApiType::OpenAi;
            backends[0].available_models = Arc::new(set(&["qwen3.8-27b"]));
        }

        // The client hangs up before the request is dispatched.
        drop(enqueue_qwen_request(&state));
        let worker = tokio::spawn(run_worker(state.clone()));

        let dropped = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                if state
                    .dropped_counts
                    .lock_or_recover()
                    .get("tester")
                    .copied()
                    .unwrap_or(0)
                    > 0
                {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await;
        assert!(dropped.is_ok(), "the abandoned request was never resolved");

        {
            let backends = state.backends.lock_or_recover();
            // It reached a backend, but no response was delivered — it is not
            // throughput. `processed_count` used to be bumped on every exit
            // path, including this one.
            assert_eq!(backends[0].processed_count, 0);
            assert_eq!(backends[0].active_requests, 0);
            // With nothing in flight the backend has no current model; it used
            // to keep displaying the last one it ever touched.
            assert!(backends[0].current_model.is_none());
        }
        // Leaving the queue returns the body's share of the memory budget.
        assert_eq!(
            state
                .queued_bytes
                .load(std::sync::atomic::Ordering::Relaxed),
            0
        );

        worker.abort();
        mock.abort();
    }

    #[tokio::test]
    async fn health_round_probes_backends_concurrently() {
        // Three black-holed backends: every endpoint burns the full probe
        // budget, so a sequential round would take three times as long.
        let mut urls = Vec::new();
        let mut aborts = Vec::new();
        for _ in 0..3 {
            let (url, abort) = spawn_black_holed_backend().await;
            urls.push(url);
            aborts.push(abort);
        }
        let state = new_test_state(urls);
        let client = reqwest::Client::builder()
            .build()
            .expect("build probe client");
        let probe_timeout = std::time::Duration::from_millis(200);

        let started = std::time::Instant::now();
        health_check_round(&state, &client, true, probe_timeout).await;
        let elapsed = started.elapsed();
        for a in aborts {
            a.abort();
        }

        // One backend's own endpoint probes stay sequential (~4 x 200 ms);
        // three backends in sequence would be ~2.4 s.
        assert!(
            elapsed < std::time::Duration::from_millis(1800),
            "health round took {:?} — backends look sequential",
            elapsed
        );
        for b in state.backends.lock_or_recover().iter() {
            assert!(!b.is_online, "black-holed backend must be marked offline");
        }
    }

    // -- Backend-pinning tests -------------------------------------------------
    //
    // A non-empty `backends:` list in the model config pins routing: requests
    // for that model may only go to the listed backends (strict — no fallback
    // to other online backends, 503 after stuck_timeout when none can serve).

    /// OpenAI-style mock model list for a single bare model id "m".
    const M_V1_MODELS: &str = r#"{"data":[{"id":"m"}]}"#;

    /// Marks `b` as an online OpenAI backend listing the given models (no
    /// loaded-state reporting) — exactly the state the matching mock's probe
    /// answers produce.
    fn openai_backend_state(b: &mut BackendStatus, available: &[&str]) {
        b.is_online = true;
        b.api_type = BackendApiType::OpenAi;
        b.available_models = Arc::new(set(available));
        b.loaded_models = Arc::default();
        b.loaded_state_known = false;
    }

    /// Enqueue one `POST /v1/chat/completions` request for `model` under user
    /// "tester" (same shape as enqueue_qwen_request). Returns the receiver —
    /// keep it alive for the test's duration.
    fn enqueue_chat_request(state: &Arc<AppState>, model: &str) -> mpsc::Receiver<ResponsePart> {
        let (tx, rx) = mpsc::channel(32);
        state
            .queues
            .lock()
            .unwrap()
            .entry("tester".to_string())
            .or_default()
            .push_back(Task {
                kind: None,
                link: None,
                method: Method::POST,
                queue_ms: crate::convlog::now_unix_millis(),
                conv_key: "t·1".into(),
                tools: vec![],
                path: "/v1/chat/completions".into(),
                headers: HeaderMap::new(),
                body: Bytes::from(format!(r#"{{"model":"{}","messages":[]}}"#, model)),
                responder: tx,
                requested_model: Some(model.to_string()),
        asked_model: None,
                stuck_warned: false,
                cache_passes: 0,
                queued_at: std::time::Instant::now(),
                key_label: None,
                session_key: None,
                session_label: None,
                priority: Default::default(),
            rid: 1,
            redact_text: false,
            });
        rx
    }

    /// Append a model entry to the test state's model config (the pin under
    /// test). `backends` empty = the entry does NOT pin.
    fn pin_model(
        state: &Arc<AppState>,
        name: &str,
        identifier: Option<&str>,
        backends: Vec<String>,
    ) {
        state
            .model_config
            .lock()
            .unwrap()
            .push(crate::config::ModelConfig {
                name: name.to_string(),
                identifier: identifier.map(|s| s.to_string()),
                max_ctx: None,
                keep_alive: None,
                max_concurrent_requests: 1,
                backends,
            });
    }

    /// Two-backend test AppState with a per-backend cap high enough that a
    /// pre-busy backend (active_requests = 1) still has capacity for the
    /// enqueued request (same shape as new_test_state).
    fn new_test_state_cap(urls: Vec<String>, cap: u32) -> Arc<AppState> {
        let backends = urls.into_iter().map(|u| (u, None)).collect();
        Arc::new(AppState::new(
            backends,
            5,     // request timeout
            86400, // load keep alive
            1,     // stuck_timeout: fail fast after 1s
            cap,   // max concurrent per backend
            "appconf.yaml".into(),
            Vec::new(),
            crate::convlog::ConvLogger::disabled(),
            65_536,
            512 * 1024 * 1024,
        ))
    }

    /// Wait until the single enqueued request has been COMPLETED by one of the
    /// backends (processed_count == 1) and return which one. Unlike
    /// wait_for_picked_backend this ignores pre-set active_requests counts.
    async fn wait_for_served_by(state: &Arc<AppState>) -> Option<usize> {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let done = state
                    .backends
                    .lock()
                    .unwrap()
                    .iter()
                    .map(|b| b.processed_count)
                    .collect::<Vec<_>>();
                if let Some(pos) = done.iter().position(|&c| c == 1) {
                    return pos;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        })
        .await
        .ok()
    }

    /// Pinning restricts eligibility: a model pinned to backend A must be
    /// served by A even when the unpinned min-active-requests selection would
    /// pick the freer backend B.
    #[tokio::test]
    async fn pin_restricts_eligibility() {
        let mock0 = spawn_mock_backend(M_V1_MODELS, None).await; // A: pinned
        let mock1 = spawn_mock_backend(M_V1_MODELS, None).await; // B: freer

        let state = new_test_state_cap(vec![mock0.0.clone(), mock1.0.clone()], 2);
        {
            let mut backends = state.backends.lock().unwrap();
            openai_backend_state(&mut backends[0], &["m"]);
            openai_backend_state(&mut backends[1], &["m"]);
            // B has fewer active requests: unpinned selection would pick B.
            backends[0].active_requests = 1;
        }
        pin_model(&state, "m", None, vec![mock0.0.clone()]);

        let _rx = enqueue_chat_request(&state, "m");
        let worker = tokio::spawn(run_worker(state.clone()));

        // The pin forces backend A despite B being freer.
        let served = wait_for_served_by(&state)
            .await
            .expect("no backend served the request within 10s");
        assert_eq!(served, 0);
        {
            let backends = state.backends.lock().unwrap();
            assert_eq!(backends[0].processed_count, 1);
            assert_eq!(backends[1].processed_count, 0);
        }

        worker.abort();
        mock0.1.abort();
        mock1.1.abort();
    }

    /// A pin matches by identifier as well as name: entry name "x/y" with
    /// identifier "m" pins requests for model "m" to backend A only.
    #[tokio::test]
    async fn pin_matches_by_identifier() {
        let mock0 = spawn_mock_backend(M_V1_MODELS, None).await; // A: pinned
        let mock1 = spawn_mock_backend(M_V1_MODELS, None).await;

        let state = new_test_state(vec![mock0.0.clone(), mock1.0.clone()]);
        {
            let mut backends = state.backends.lock().unwrap();
            openai_backend_state(&mut backends[0], &["m"]);
            openai_backend_state(&mut backends[1], &["m"]);
        }
        pin_model(&state, "x/y", Some("m"), vec![mock0.0.clone()]);

        let _rx = enqueue_chat_request(&state, "m");
        let worker = tokio::spawn(run_worker(state.clone()));

        // Unpinned round-robin (last_backend_idx = 0) would pick backend 1;
        // the identifier pin forces backend A.
        let picked = wait_for_picked_backend(&state)
            .await
            .expect("no backend picked up the request within 10s");
        assert_eq!(picked, 0);
        wait_for_completion(&state, picked).await;
        {
            let backends = state.backends.lock().unwrap();
            assert_eq!(backends[0].processed_count, 1);
            assert_eq!(backends[1].processed_count, 0);
        }

        worker.abort();
        mock0.1.abort();
        mock1.1.abort();
    }

    /// A pin URL matches by substring (case-insensitive), consistent with
    /// `control::config_targets` load targeting: a scheme-less `backends:`
    /// entry (as in appconf.yaml.example) routes as well as loads. The pin is
    /// derived from backend A's actual URL with the `http://` prefix
    /// stripped, so only A's full URL contains it.
    #[tokio::test]
    async fn pin_matches_by_substring_url() {
        let mock0 = spawn_mock_backend(M_V1_MODELS, None).await; // A: pinned
        let mock1 = spawn_mock_backend(M_V1_MODELS, None).await;

        let state = new_test_state(vec![mock0.0.clone(), mock1.0.clone()]);
        {
            let mut backends = state.backends.lock().unwrap();
            openai_backend_state(&mut backends[0], &["m"]);
            openai_backend_state(&mut backends[1], &["m"]);
        }
        // Substring pin: A's URL without the scheme (B is a different port).
        let pin_url = mock0.0.trim_start_matches("http://").to_string();
        assert!(
            !pin_url.is_empty()
                && pin_url != mock0.0
                && !mock1.0.contains(&pin_url),
            "pin must be a proper substring of A's URL only: pin={} a={} b={}",
            pin_url,
            mock0.0,
            mock1.0
        );
        pin_model(&state, "m", None, vec![pin_url]);

        let _rx = enqueue_chat_request(&state, "m");
        let worker = tokio::spawn(run_worker(state.clone()));

        let served = wait_for_served_by(&state)
            .await
            .expect("no backend served the request within 10s");
        assert_eq!(served, 0);
        {
            let backends = state.backends.lock().unwrap();
            assert_eq!(backends[0].processed_count, 1);
            assert_eq!(backends[1].processed_count, 0);
        }

        worker.abort();
        mock0.1.abort();
        mock1.1.abort();
    }

    /// A model absent from the config is unpinned: both backends stay
    /// eligible and selection follows the existing min-active-requests rule
    /// (the freer backend B wins).
    #[tokio::test]
    async fn unpinned_model_unchanged() {
        let mock0 = spawn_mock_backend(M_V1_MODELS, None).await;
        let mock1 = spawn_mock_backend(M_V1_MODELS, None).await;

        let state = new_test_state_cap(vec![mock0.0.clone(), mock1.0.clone()], 2);
        {
            let mut backends = state.backends.lock().unwrap();
            openai_backend_state(&mut backends[0], &["m"]);
            openai_backend_state(&mut backends[1], &["m"]);
            // Backend A is busier: min-active selection must pick B.
            backends[0].active_requests = 1;
        }
        // No config entry for "m" at all (state was built with an empty list).

        let _rx = enqueue_chat_request(&state, "m");
        let worker = tokio::spawn(run_worker(state.clone()));

        let served = wait_for_served_by(&state)
            .await
            .expect("no backend served the request within 10s");
        assert_eq!(served, 1);
        {
            let backends = state.backends.lock().unwrap();
            assert_eq!(backends[1].processed_count, 1);
            assert_eq!(backends[0].processed_count, 0);
        }

        worker.abort();
        mock0.1.abort();
        mock1.1.abort();
    }

    /// A config entry with an empty `backends:` list is NOT a pin: the model
    /// stays eligible on every backend (min-active selection picks the freer
    /// backend B; a spurious pin to nothing would 503 instead).
    #[tokio::test]
    async fn empty_backends_not_a_pin() {
        let mock0 = spawn_mock_backend(M_V1_MODELS, None).await;
        let mock1 = spawn_mock_backend(M_V1_MODELS, None).await;

        let state = new_test_state_cap(vec![mock0.0.clone(), mock1.0.clone()], 2);
        {
            let mut backends = state.backends.lock().unwrap();
            openai_backend_state(&mut backends[0], &["m"]);
            openai_backend_state(&mut backends[1], &["m"]);
            backends[0].active_requests = 1; // B is freer
        }
        pin_model(&state, "m", None, Vec::new()); // empty list → no pin

        let _rx = enqueue_chat_request(&state, "m");
        let worker = tokio::spawn(run_worker(state.clone()));

        let served = wait_for_served_by(&state)
            .await
            .expect("no backend served the request within 10s");
        assert_eq!(served, 1);
        {
            let backends = state.backends.lock().unwrap();
            assert_eq!(backends[1].processed_count, 1);
            assert_eq!(backends[0].processed_count, 0);
        }

        worker.abort();
        mock0.1.abort();
        mock1.1.abort();
    }

    /// Strict pinning: when the only pinned backend is offline, an online
    /// unpinned backend that lists the model must NOT serve it — the request
    /// fails with 503 and the pinned error message after the stuck timeout.
    #[tokio::test]
    async fn pin_all_pinned_offline_fails_503() {
        // A: a port that was just closed: the "offline" pinned backend never
        // answers a probe (its available list is empty, like after an
        // outage), so nothing about it is satisfiable.
        let offline_url = {
            let l = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind temp listener");
            let addr = l.local_addr().expect("temp addr");
            drop(l);
            format!("http://{}", addr)
        };
        // B: online and lists the model, but is not in the pin.
        let mock1 = spawn_mock_backend(M_V1_MODELS, None).await;

        let state = new_test_state(vec![offline_url.clone(), mock1.0.clone()]);
        {
            let mut backends = state.backends.lock().unwrap();
            openai_backend_state(&mut backends[0], &[]);
            backends[0].is_online = false; // pinned backend offline
            openai_backend_state(&mut backends[1], &["m"]);
        }
        pin_model(&state, "m", None, vec![offline_url.clone()]);

        let mut rx = enqueue_chat_request(&state, "m");
        let worker = tokio::spawn(run_worker(state.clone()));

        // stuck_timeout is 1s: the request must be dropped with 503 and the
        // pinned (user-diagnosable) error message.
        let part = tokio::time::timeout(std::time::Duration::from_secs(6), rx.recv())
            .await
            .expect("no response within 6s")
            .expect("responder closed");
        match part {
            ResponsePart::Status(status, _) => {
                assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE)
            }
            _ => panic!("expected Status(503), got another part"),
        }
        let chunk = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
            .await
            .expect("no body within 2s")
            .expect("responder closed");
        match &chunk {
            ResponsePart::Chunk(bytes) => {
                let body = String::from_utf8_lossy(bytes);
                assert!(
                    body.contains(r#"no configured backend available for model 'm'"#),
                    "unexpected 503 body: {}",
                    body
                );
            }
            _ => panic!("expected Chunk with the error body, got another part"),
        }

        // The unpinned online backend must never have served the request.
        {
            let backends = state.backends.lock().unwrap();
            assert_eq!(backends[1].processed_count, 0);
            assert_eq!(backends[1].active_requests, 0);
        }

        worker.abort();
        mock1.1.abort();
    }
}
