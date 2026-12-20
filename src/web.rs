//! Web UI at `/ui`: the dashboard — live queue, backend and request state, plus
//! tenant and API-key management. Off unless a password is configured.
//!
//! Browsers sign in on `/ui/login` and get a session cookie (see
//! [`crate::session`]); scripts may instead send the same user and password
//! as HTTP basic auth. The page is static (embedded from `src/web/`) and
//! talks to the JSON API under `/ui/api/`. Every mutating call must carry
//! `X-Llmherd-UI: 1`: a custom header forces a CORS preflight, so another
//! site cannot ride the browser's credentials to change anything (the
//! cookie is also `SameSite=Strict`).

use axum::{
    Json, Router,
    extract::{Path, Query, Request, State},
    http::{HeaderValue, Method, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use tracing::{info, warn};

use crate::auth::{basic_credentials, constant_time_eq};
use crate::tenants::{TenantPatch, StoreError};
use crate::control::{self, ControlAction, LoadOptions};
use crate::dispatcher::AppState;

mod overview;
mod reviews;
mod settings;
use crate::lock::LockExt;
use crate::model_policy::{Action, Mode, Rule};
use crate::snapshot;

const INDEX_HTML: &str = include_str!("web/index.html");
const APP_JS: &str = include_str!("web/app.js");
const APP_CSS: &str = include_str!("web/app.css");
const DEMO_JS: &str = include_str!("web/demo.js");
const LOGIN_HTML: &str = include_str!("web/login.html");
const LOGIN_JS: &str = include_str!("web/login.js");
const PRIMER_CSS: &str = include_str!("web/vendor/primer.css");
const ICONS_JS: &str = include_str!("web/vendor/icons.js");
const FAVICON_PNG: &[u8] = include_bytes!("web/favicon.png");
const APPLE_TOUCH_ICON: &[u8] = include_bytes!("web/apple-touch-icon.png");
const LOGO_PNG: &[u8] = include_bytes!("web/logo.png");

/// Reachable without signing in: the login page and what it needs.
const PUBLIC_PATHS: &[&str] = &[
    "/ui",
    "/ui/login",
    "/ui/login.js",
    "/ui/app.css",
    "/ui/primer.css",
    "/ui/icons.js",
    "/ui/favicon.png",
    "/ui/apple-touch-icon.png",
    "/ui/logo.png",
    "/ui/api/login",
    "/ui/api/logout",
];

/// Upper bound on the conversations one listing call returns. The Logs
/// window itself no longer caps on this (log-viewer-share): a `since` call
/// returns everything the window holds, bounded only by retention.
const MAX_LOG_LIMIT: usize = 1000;
/// Hard safety bound on the rows `/api/logs` will assemble and serialise.
/// Not a window and not a count the operator is meant to reach — retention
/// is supposed to bite first; `truncated` reports honestly when this did.
const MAX_LOG_ROWS: usize = 200_000;

/// Header every mutating API call must carry (see the module docs).
const CSRF_HEADER: &str = "x-llmherd-ui";
/// The header's name before the rename from ollamaMQ, still accepted so a
/// dashboard tab opened on an older build keeps working across the upgrade.
const CSRF_HEADER_LEGACY: &str = "x-ollamamq-ui";

const CSP: &str = "default-src 'self'; style-src 'self' 'unsafe-inline'; \
                   img-src 'self' data:; frame-ancestors 'none'";

#[derive(Clone)]
enum Secret {
    /// From `LLMHERD_UI_PASSWORD` or `settings.web_ui.password`.
    Plain(String),
    /// argon2id hash from `settings.web_ui.password_hash` (written by the UI).
    Hash(String),
}

/// The web UI's credentials (one admin user).
#[derive(Clone)]
pub struct WebAuth {
    pub username: String,
    secret: Secret,
    /// Where the password comes from: `appconf.yaml` or `LLMHERD_UI_PASSWORD`.
    pub source: String,
    changed_at_ms: Option<u64>,
}

impl WebAuth {
    /// The strongest secret available: a hash (from `appconf.yaml`) wins,
    /// else the env or file plaintext password; `None` (web UI off) when
    /// neither exists. A malformed hash stops the proxy rather than
    /// silently falling back to the weaker password.
    pub fn resolve(
        username: Option<String>,
        hash: Option<(String, &str)>,
        password: Option<(String, &str)>,
    ) -> Option<Self> {
        let username = username.unwrap_or_else(|| "admin".to_string());
        if let Some((h, source)) = hash {
            if !crate::admin::valid_hash(&h) {
                eprintln!("Error: settings.web_ui.password_hash is not a valid password hash");
                std::process::exit(1);
            }
            return Some(Self {
                username,
                secret: Secret::Hash(h),
                source: source.to_string(),
                changed_at_ms: None,
            });
        }
        password.map(|(p, source)| Self {
            username,
            secret: Secret::Plain(p),
            source: source.to_string(),
            changed_at_ms: None,
        })
    }

    #[cfg(test)]
    pub fn plain(username: &str, password: &str) -> Self {
        Self {
            username: username.into(),
            secret: Secret::Plain(password.into()),
            source: "test".into(),
            changed_at_ms: None,
        }
    }

    fn check(&self, user: &str, pass: &str) -> bool {
        // Evaluate both so the response time does not reveal which one failed.
        let user_ok = constant_time_eq(user, &self.username);
        let pass_ok = match &self.secret {
            Secret::Plain(p) => constant_time_eq(pass, p),
            Secret::Hash(h) => crate::admin::verify(h, pass),
        };
        user_ok & pass_ok
    }
}

/// The dashboard's credentials and its session table behind one `Arc`, so the
/// admin gate and the UI agree on what "signed in" means (see [`auth_state`]).
/// The type is public because the functions handing it out are; its fields are
/// its own.
pub struct AuthState {
    /// Replaced when the password is changed in the UI.
    creds: std::sync::Mutex<WebAuth>,
    sessions: crate::session::Sessions,
    limiter: crate::session::LoginLimiter,
}

impl AuthState {
    /// Whether the request speaks for the operator: a live dashboard session
    /// cookie, or the UI's username and password as Basic auth (so `curl -u`
    /// uses the same credentials as the browser). The admin gate asks this.
    fn signed_in(&self, headers: &axum::http::HeaderMap) -> bool {
        let cookie = headers
            .get(header::COOKIE)
            .and_then(|v| v.to_str().ok())
            .and_then(|c| crate::session::cookie_value(c, crate::session::COOKIE));
        if cookie.is_some_and(|t| self.sessions.user(t).is_some()) {
            return true;
        }
        let creds = self.creds.lock_or_recover().clone();
        basic_credentials(headers).is_some_and(|(u, p)| creds.check(&u, &p))
    }
}

/// The dashboard's credentials and its live sessions as one shared handle: the
/// router owns it, and the admin gate (see `admin.rs`) reads the same pair, so
/// "signed in" means the same thing on both sides — including after a password
/// change, which replaces the credentials inside this same handle.
pub fn auth_state(auth: WebAuth) -> Arc<AuthState> {
    Arc::new(AuthState {
        creds: std::sync::Mutex::new(auth),
        sessions: Default::default(),
        limiter: Default::default(),
    })
}

/// Whether `auth` lets this request act as the operator.
pub(crate) fn signed_in(auth: &AuthState, headers: &axum::http::HeaderMap) -> bool {
    auth.signed_in(headers)
}

/// Test hook: sign in as the dashboard would and hand back the cookie's token,
/// so a test outside this module can prove the session door works.
#[cfg(test)]
pub(crate) fn test_session(auth: &AuthState) -> String {
    let user = auth.creds.lock_or_recover().username.clone();
    auth.sessions.create(&user)
}

/// Routes for `/ui` and `/ui/api/*`; all but the login page need a session
/// (or basic-auth credentials).
/// Only the tests build a whole router from credentials; the binary goes
/// through `auth_state` so the admin gate can share the handle.
#[cfg(test)]
pub fn router(auth: WebAuth) -> Router<Arc<AppState>> {
    router_with_state(auth_state(auth))
}

pub fn router_with_state(auth: Arc<AuthState>) -> Router<Arc<AppState>> {
    let api = Router::new()
        .route("/login", post(login))
        .route("/logout", post(logout))
        .route("/me", get(me))
        .route("/state", get(get_state))
        .route("/overview", get(overview::get_overview))
        .route("/usage", get(usage_api))
        .route("/logs", get(list_logs))
        .route("/logs/{seq}", get(get_log))
        .route("/capture", get(capture_state))
        .route("/audit", get(audit_status))
        .route("/convs", get(list_convs))
        .route("/conv", get(get_conv).delete(delete_conv))
        .route("/conv/content", get(get_conv_content))
        .route("/conv/contents", get(get_conv_contents))
        .route("/conv/export", get(export_conv))
        .route("/reviews", get(reviews::list).post(reviews::submit))
        .route("/reviews/{id}", get(reviews::get).delete(reviews::delete))
        .route("/reviews/{id}/{op}", post(reviews::action))
        .route("/review-prompts", get(reviews::prompts).put(reviews::put_prompt))
        .route("/review-prompts/{id}", axum::routing::delete(reviews::delete_prompt))
        .route("/review-rules", get(reviews::rules).put(reviews::put_rule))
        .route("/review-rules/{id}", axum::routing::delete(reviews::delete_rule))
        .route("/users/{id}/{op}", post(user_action))
        .route("/sessions/{tag}/priority", post(session_priority))
        .route("/blocked/unblock", post(unblock))
        .route("/backends/{idx}/{op}", post(model_control))
        .route("/config/reload", post(reload_config))
        .route("/account/password", post(change_password))
        .route("/settings", get(settings::get_settings).put(settings::put_settings))
        .route("/settings/undo", post(settings::undo))
        .route("/settings/backends", post(settings::add_backend).put(settings::update_backend))
        .route("/settings/backends/remove", post(settings::remove_backend))
        .route("/settings/backends/test", post(settings::test_backend))
        .route("/tenants", get(list_tenants).post(create_tenant))
        .route(
            "/tenants/{name}",
            axum::routing::patch(update_tenant).delete(delete_tenant),
        )
        .route("/tenants/{name}/keys", post(add_key))
        .route("/models", get(get_models))
        .route("/models/mode", axum::routing::put(set_model_mode))
        .route("/models/rules", post(add_model_rule))
        .route(
            "/models/rules/{id}",
            axum::routing::delete(delete_model_rule),
        )
        .route("/models/toggle", post(toggle_model))
        .route("/models/priority", axum::routing::put(set_model_priority))
        .route(
            "/keys/{id}",
            axum::routing::patch(patch_key).delete(delete_key),
        )
        .fallback(|| async { ApiError::new(StatusCode::NOT_FOUND, "no such API endpoint") })
        .layer(middleware::from_fn(csrf_guard));

    Router::new()
        .route("/ui", get(|| async { Redirect::permanent("/ui/") }))
        .route(
            "/ui/",
            get(|| async { asset(INDEX_HTML, "text/html; charset=utf-8") }),
        )
        .route(
            "/ui/app.js",
            get(|| async { asset(APP_JS, "text/javascript; charset=utf-8") }),
        )
        .route(
            "/ui/app.css",
            get(|| async { asset(APP_CSS, "text/css; charset=utf-8") }),
        )
        .route(
            "/ui/primer.css",
            get(|| async { asset(PRIMER_CSS, "text/css; charset=utf-8") }),
        )
        .route(
            "/ui/icons.js",
            get(|| async { asset(ICONS_JS, "text/javascript; charset=utf-8") }),
        )
        .route(
            "/ui/demo.js",
            get(|| async { asset(DEMO_JS, "text/javascript; charset=utf-8") }),
        )
        .route(
            "/ui/login",
            get(|| async { asset(LOGIN_HTML, "text/html; charset=utf-8") }),
        )
        .route(
            "/ui/favicon.png",
            get(|| async { icon(FAVICON_PNG, "image/png") }),
        )
        .route(
            "/ui/apple-touch-icon.png",
            get(|| async { icon(APPLE_TOUCH_ICON, "image/png") }),
        )
        .route(
            "/ui/logo.png",
            get(|| async { icon(LOGO_PNG, "image/png") }),
        )
        .route(
            "/ui/login.js",
            get(|| async { asset(LOGIN_JS, "text/javascript; charset=utf-8") }),
        )
        .nest("/ui/api", api)
        .layer(axum::extract::DefaultBodyLimit::max(64 * 1024))
        .layer(middleware::from_fn_with_state(auth.clone(), require_auth))
        .layer(axum::Extension(auth))
        .layer(middleware::from_fn(security_headers))
}

/// Icons rarely change: let browsers keep them for a day.
fn icon(body: &'static [u8], content_type: &'static str) -> Response {
    (
        [
            (header::CONTENT_TYPE, content_type),
            (header::CACHE_CONTROL, "public, max-age=86400"),
        ],
        body,
    )
        .into_response()
}

fn asset(body: &'static str, content_type: &'static str) -> Response {
    (
        [
            (header::CONTENT_TYPE, content_type),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        body,
    )
        .into_response()
}

// ------------------------------------------------------------------ guards

/// The signed-in user: a live session cookie, or basic-auth credentials
/// (for scripts).
fn authenticated(auth: &AuthState, headers: &axum::http::HeaderMap) -> Option<String> {
    let cookie = headers
        .get(header::COOKIE)
        .and_then(|v| v.to_str().ok())
        .and_then(|c| crate::session::cookie_value(c, crate::session::COOKIE));
    if let Some(user) = cookie.and_then(|t| auth.sessions.user(t)) {
        return Some(user);
    }
    let creds = auth.creds.lock_or_recover().clone();
    basic_credentials(headers)
        .filter(|(u, p)| creds.check(u, p))
        .map(|(u, _)| u)
}

async fn require_auth(
    State(auth): State<Arc<AuthState>>,
    request: Request,
    next: Next,
) -> Response {
    let path = request.uri().path();
    if PUBLIC_PATHS.contains(&path) || authenticated(&auth, request.headers()).is_some() {
        return next.run(request).await;
    }
    // API callers get a plain 401 (no `WWW-Authenticate`, so browsers never
    // pop their own credentials dialog); pages go to the sign-in form and
    // come back afterwards.
    if path.starts_with("/ui/api/") {
        return ApiError::new(StatusCode::UNAUTHORIZED, "sign in required").into_response();
    }
    let back: String = url_escape(path);
    Redirect::to(&format!("/ui/login?next={back}")).into_response()
}

/// Percent-encode a path for a query value (what `encodeURIComponent` does).
fn url_escape(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

async fn security_headers(request: Request, next: Next) -> Response {
    let mut res = next.run(request).await;
    let h = res.headers_mut();
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(CSP),
    );
    h.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    h.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    res
}

async fn csrf_guard(request: Request, next: Next) -> Response {
    let safe = matches!(*request.method(), Method::GET | Method::HEAD);
    let marked = [CSRF_HEADER, CSRF_HEADER_LEGACY]
        .iter()
        .any(|h| request.headers().get(*h).is_some_and(|v| v == "1"));
    if !safe && !marked {
        return ApiError::new(StatusCode::FORBIDDEN, "missing X-Llmherd-UI header")
            .into_response();
    }
    let mut res = next.run(request).await;
    res.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

// ------------------------------------------------------------------ errors

struct ApiError(StatusCode, String);

impl ApiError {
    fn new(status: StatusCode, msg: impl Into<String>) -> Self {
        Self(status, msg.into())
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.1 }))).into_response()
    }
}

impl From<StoreError> for ApiError {
    fn from(e: StoreError) -> Self {
        let status = match e {
            StoreError::Invalid(_) => StatusCode::BAD_REQUEST,
            StoreError::NotFound(_) => StatusCode::NOT_FOUND,
            StoreError::Conflict(_) => StatusCode::CONFLICT,
            StoreError::Io(_) => StatusCode::INTERNAL_SERVER_ERROR,
        };
        Self(status, e.to_string())
    }
}

type ApiResult<T> = Result<Json<T>, ApiError>;

fn ok() -> ApiResult<serde_json::Value> {
    Ok(Json(json!({})))
}

// ------------------------------------------------------------------- state

#[derive(Serialize)]
struct StateView {
    version: &'static str,
    stats: Stats,
    backends: Vec<BackendView>,
    users: Vec<UserView>,
    blocked: BlockedView,
    /// Requests being served right now, oldest first.
    runs: Vec<RunView>,
    /// Conversation reviews queued or running (the Reviews nav count).
    reviews_active: usize,
    /// Sum of every token the usage ledger has counted — the top-bar figure
    /// (see [`crate::usage`]).
    usage_total: u64,
}

#[derive(Serialize)]
struct RunView {
    tenant: String,
    /// API key label, or `none`.
    key: String,
    model: String,
    backend: String,
    /// `prefill` until the first token arrives, then `generating`.
    state: &'static str,
    /// Time it waited in the queue before dispatch.
    waited_secs: f64,
    elapsed_secs: f64,
    /// Time to first byte; `None` while the backend has not answered yet.
    ttfb_secs: Option<f64>,
    /// Time to the first generated token; `None` while prefilling (or for a
    /// response that is not streamed).
    ttft_secs: Option<f64>,
    /// Generated tokens so far (estimated from the stream).
    tokens: u64,
    /// Generation speed since the first token.
    tokens_per_sec: Option<f64>,
    /// Prompt tokens estimated from the request body (bytes ÷ 4) at dispatch.
    est_prompt_tokens: u64,
    /// Conversation tag for the session views; `None` when there is none.
    session: Option<String>,
    /// Human label the client sent for that conversation; display only.
    session_label: Option<String>,
    /// Scheduling level this request is being served at.
    priority: &'static str,
    /// Log correlation id, so the row can jump to the request's log round.
    rid: u64,
    /// Absolute dispatch time (unix ms), measured at dispatch.
    dispatch_ms: u64,
    /// Absolute first-token time (unix ms); `None` while prefilling.
    first_token_ms: Option<u64>,
}

#[derive(Serialize)]
struct Stats {
    queued: usize,
    processing: usize,
    done: usize,
    dropped: usize,
    log_dropped: u64,
}

#[derive(Serialize)]
struct BackendView {
    idx: usize,
    url: String,
    /// Display name; the UI shows `host:port` when unset.
    name: Option<String>,
    /// Turned off in the settings (never probed or routed to).
    disabled: bool,
    online: bool,
    api_type: &'static str,
    /// The scheduler the backend resolves to now (`lease` / `fair`) — the
    /// same name the overview payload and the pill's CSS class use.
    scheduler: &'static str,
    active: usize,
    max: u32,
    /// `max` is the slot count the backend reports (else the configured cap).
    max_detected: bool,
    /// A conversation review is running here (not counted in `active`).
    reviewing: bool,
    processed: usize,
    current_model: Option<String>,
    models_available: Vec<String>,
    models_loaded: Vec<String>,
    /// Listed models the model policy keeps this backend from serving.
    models_hidden: Vec<String>,
    /// False when the backend cannot report what is resident (then every
    /// available model counts as ready).
    loaded_known: bool,
    loaded_ctx: BTreeMap<String, u64>,
    can_control: bool,
    active_op: Option<OpView>,
    results: Vec<ResultView>,
}

#[derive(Serialize)]
struct OpView {
    verb: String,
    model: String,
    elapsed_secs: u64,
}

#[derive(Serialize)]
struct ResultView {
    ok: bool,
    verb: String,
    model: String,
    error: Option<String>,
}

#[derive(Serialize)]
struct UserView {
    id: String,
    ip: Option<String>,
    queued: usize,
    processing: usize,
    done: usize,
    dropped: usize,
    /// The id is a registered tenant's name (only its keys can use it).
    registered: bool,
    blocked: bool,
}

#[derive(Serialize)]
struct BlockedView {
    /// Blocked ids that are not registered tenants.
    users: Vec<String>,
    ips: Vec<String>,
    /// Disabled registered tenants (blocking a tenant disables it).
    tenants: Vec<String>,
}

fn sorted(set: &HashSet<String>) -> Vec<String> {
    let mut v: Vec<String> = set.iter().cloned().collect();
    v.sort();
    v
}

async fn get_state(State(state): State<Arc<AppState>>) -> Json<StateView> {
    let snap = snapshot::capture(&state, 0);
    let policy = state.model_policy();

    let backends = snap
        .backends
        .iter()
        .enumerate()
        .map(|(idx, b)| BackendView {
            idx,
            url: b.url.clone(),
            name: b.name.clone(),
            disabled: b.disabled,
            online: b.is_online,
            api_type: b.api_type.display(),
            scheduler: state
                .scheduler
                .kind_of(b.scheduler_mode, b.detected_slots)
                .name(),
            active: b.active_requests,
            max: state.backend_capacity(b).0,
            max_detected: state.backend_capacity(b).1,
            reviewing: b.review_running,
            processed: b.processed_count,
            current_model: b.current_model.clone(),
            models_available: sorted(&b.available_models),
            models_loaded: sorted(&b.loaded_models),
            models_hidden: {
                let mut v: Vec<String> = b
                    .available_models
                    .iter()
                    .filter(|m| !policy.served(m, &b.url))
                    .cloned()
                    .collect();
                v.sort();
                v
            },
            loaded_known: b.loaded_state_known,
            loaded_ctx: b.loaded_ctx.iter().map(|(k, v)| (k.clone(), *v)).collect(),
            can_control: control::supports_control(b),
            active_op: snap
                .active_ops
                .iter()
                .find(|op| op.backend_idx == idx)
                .map(|op| OpView {
                    verb: op.verb.clone(),
                    model: op.model.clone(),
                    elapsed_secs: op.elapsed_secs,
                }),
            results: snap
                .recent_results
                .iter()
                .filter(|r| r.backend_idx == idx)
                .map(|r| ResultView {
                    ok: r.ok,
                    verb: r.verb.clone(),
                    model: r.model.clone(),
                    error: r.error.clone(),
                })
                .collect(),
        })
        .collect();

    let users = snap
        .users
        .iter()
        .map(|u| UserView {
            id: u.id.clone(),
            ip: u.ip.map(|ip| ip.to_string()),
            queued: u.queued,
            processing: u.processing,
            done: u.processed,
            dropped: u.dropped,
            registered: u.registered,
            blocked: snap.blocked_users.contains(&u.id)
                || u.ip.is_some_and(|ip| snap.blocked_ips.contains(&ip)),
        })
        .collect();

    let mut ips: Vec<String> = snap.blocked_ips.iter().map(|ip| ip.to_string()).collect();
    ips.sort();

    Json(StateView {
        reviews_active: state.review.active(),
        usage_total: state.usage.total_tokens(),
        version: env!("CARGO_PKG_VERSION"),
        stats: Stats {
            queued: snap.users.iter().map(|u| u.queued).sum(),
            processing: snap.users.iter().map(|u| u.processing).sum(),
            done: snap.users.iter().map(|u| u.processed).sum(),
            dropped: snap.users.iter().map(|u| u.dropped).sum(),
            log_dropped: snap.reqlog_dropped,
        },
        backends,
        users,
        runs: state
            .runs
            .list()
            .into_iter()
            .map(|r| {
                let ttfb = r.first_byte.map(|f| (f - r.started).as_secs_f64());
                let ttft = r.first_token.map(|f| (f - r.started).as_secs_f64());
                let gen_secs = r.first_token.map(|f| f.elapsed().as_secs_f64());
                RunView {
                    state: if r.first_token.is_some() { "generating" } else { "prefill" },
                    waited_secs: r.waited_secs,
                    elapsed_secs: r.started.elapsed().as_secs_f64(),
                    ttfb_secs: ttfb,
                    ttft_secs: ttft,
                    tokens_per_sec: gen_secs
                        .filter(|s| *s >= 1.0 && r.tokens > 0)
                        .map(|s| r.tokens as f64 / s),
                    tokens: r.tokens,
                    est_prompt_tokens: r.est_prompt_tokens,
                    session: r.session,
                    session_label: r.session_label,
                    priority: r.priority,
                    rid: r.rid,
                    dispatch_ms: r.dispatch_ms,
                    first_token_ms: r.first_token_ms,
                    tenant: r.tenant,
                    key: r.key,
                    model: r.model,
                    backend: r.backend,
                }
            })
            .collect(),
        blocked: BlockedView {
            users: sorted(
                &snap
                    .blocked_users
                    .difference(&snap.disabled_tenants)
                    .cloned()
                    .collect(),
            ),
            ips,
            tenants: sorted(&snap.disabled_tenants),
        },
    })
}

// -------------------------------------------------------------------- logs

#[derive(Serialize)]
struct LogView {
    seq: u64,
    at_ms: u64,
    dir: &'static str,
    user: String,
    model: Option<String>,
    backend: Option<String>,
    info: String,
    has_content: bool,
    /// True when the body text was left out on purpose (capture is off for this
    /// tenant, key or backend) rather than because there was nothing to store.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    redacted: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<String>,
    /// Correlation id of the request this event belongs to; IN and OUT of one
    /// request share it — the UI pairs log lines with it.
    #[serde(skip_serializing_if = "Option::is_none")]
    rid: Option<u64>,
    /// Conversation tag of the request; lets the UI filter a conversation's
    /// rounds and find the previous round for the "new only" view.
    #[serde(skip_serializing_if = "Option::is_none")]
    session: Option<String>,
    /// The label the client sent for that session, when the conversation log
    /// knows it. The grouped Logs list reads `#cache-warmup` instead of the
    /// six-hex tag, which is what makes one row per conversation recognisable.
    #[serde(skip_serializing_if = "Option::is_none")]
    session_label: Option<String>,
    /// True on rows synthesized from the Activity journal rather than the
    /// live ring: older than anything the ring held, restored at boot. The UI
    /// opens such a row through the conversation log, never `logs/{seq}`.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    hist: bool,
    /// Security-audit flags this request earned, worst first (empty = clean).
    /// They land seconds after the request finished, so a row can gain them
    /// while the page sits open — that is the point of the audit, not a bug.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    flags: Vec<crate::audit::Flag>,
}

fn ring_at_ms(ev: &crate::dispatcher::LogEvent) -> u64 {
    ev.at
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn log_view(
    seq: u64,
    ev: &crate::dispatcher::LogEvent,
    with_content: bool,
    session_label: Option<String>,
    flags: Vec<crate::audit::Flag>,
) -> LogView {
    LogView {
        seq,
        at_ms: ring_at_ms(ev),
        dir: ev.dir,
        user: ev.user.clone(),
        model: ev.model.clone(),
        backend: ev.backend.clone(),
        info: ev.info.clone(),
        has_content: ev.content.as_deref().is_some_and(|c| !c.is_empty()),
        redacted: ev.redacted,
        rid: ev.rid,
        session: ev.session.clone(),
        session_label,
        hist: false,
        flags,
        content: if with_content {
            ev.content.as_deref().map(|c| c.to_string())
        } else {
            None
        },
    }
}

/// Session tag -> the label its client sent, from what the log has recorded.
/// Nothing here reads the ring: an uncaptured or label-less session simply has
/// no entry, and the UI shows the tag.
fn session_labels(state: &AppState) -> HashMap<String, String> {
    state
        .convlog
        .summaries(MAX_LOG_LIMIT)
        .into_iter()
        .filter_map(|c| Some((c.session?, c.session_label?)))
        .collect()
}

#[derive(Deserialize)]
struct LogQuery {
    limit: Option<usize>,
    /// Window start (unix ms). With `since` the answer is the whole window —
    /// every event at or after it, live ring and journalled history alike —
    /// and `limit` is ignored. This is the shape the Logs page polls with;
    /// the old count shape (`limit` alone) keeps working for old callers and
    /// defaults to 300 events when neither parameter is given.
    since: Option<u64>,
    /// How wide the caller's window is (ms), sent alongside `since`. `since`
    /// slides forward with every poll, so it cannot identify the ANSWER — two
    /// polls one second apart ask the same question in every way that matters.
    /// The change-tag hashes this instead, which is what makes the 304 path
    /// reachable from a live 1 s poll at all.
    win: Option<u64>,
}

/// One `/api/logs` answer: the window itself, plus an honest account of its
/// reach. The list used to be a bare array capped at 300 events, which one
/// chatty conversation could collapse to itself; now the window is the
/// contract, retention is the only limit, and a row that cannot open says
/// so before it is ever clicked.
#[derive(Serialize)]
struct LogsPage {
    events: Vec<LogView>,
    /// Oldest `at_ms` in `events` (null for an empty window).
    oldest_ms: Option<u64>,
    /// Oldest moment the conversation log can still resolve. Rows older than
    /// this render as inert history — clicking them can open nothing. Null
    /// when unknown (capture off, or nothing indexed yet).
    chain_start_ms: Option<u64>,
    /// True only when the hard safety bound (MAX_LOG_ROWS) refused to serve
    /// the whole window. It has no count-cap meaning any more.
    truncated: bool,
    /// The boot scan of the rotation chain is still filling the disk index:
    /// the retained history is arriving, the list is not settled yet.
    indexing: bool,
}

/// One ring event as a `LogView`, with its session label and audit flags.
fn ring_log_view(
    state: &AppState,
    labels: &HashMap<String, String>,
    seq: u64,
    ev: &crate::dispatcher::LogEvent,
) -> LogView {
    let label = ev.session.as_ref().and_then(|s| labels.get(s).cloned());
    let flags = ev
        .rid
        .and_then(|rid| state.audit.flags_for(rid))
        .unwrap_or_default();
    log_view(seq, ev, false, label, flags)
}

/// Hash of the numbers that change exactly when a Logs window changes:
/// newest seq (ring growth and eviction alike), rows in the window on both
/// sides, the journal's newest stamp, the chain reach, the indexing bit and
/// the live audit-verdict count (so a flag landing after its row was served
/// still changes the tag). Cheap by construction — this is what a 1 s poll
/// answers a 304 from.
fn logs_tag(parts: [u64; 9]) -> String {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    for p in parts {
        p.hash(&mut h);
    }
    format!("\"{:016x}\"", h.finish())
}

/// Newest first, without content (fetch one event for that). The live ring
/// comes first; under it the Activity journal fills everything the ring has
/// forgotten — including everything from before this process started, so the
/// panel opens with its history instead of a blank page. Replayed records the
/// ring still holds are the same requests (deduped by rid); rids are unique
/// across restarts because the counter is seeded from the retained files.
/// With `since` the whole window comes back (no count cap below the safety
/// bound), and an `If-None-Match` carrying the previous change-tag answers a
/// 304 with no body, so the 1 s poll costs nothing while nothing is new.
async fn list_logs(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Query(q): Query<LogQuery>,
) -> Response {
    let since = q.since;
    let limit = q.limit.unwrap_or(300).min(MAX_LOG_ROWS);
    let chain_start_ms = state.convlog.chain_start_ms();
    let indexing = state.convlog.indexing();
    // The cheap change-tag first, without building a single view.
    let (hist_count, hist_newest) = state.stats.window_tag(since.unwrap_or(0));
    let ring_tag = {
        let logs = state.logs.lock_or_recover();
        let base = state.logs_evicted.load(Ordering::Relaxed);
        let in_window = match since {
            Some(ms) => logs.iter().filter(|e| ring_at_ms(e) >= ms).count(),
            None => logs.len().min(limit),
        };
        (base + logs.len() as u64, in_window as u64)
    };
    let tag = logs_tag([
        // The window's IDENTITY, not its moving start: asked one second later
        // the question is the same question, so hashing `since` alone would
        // make a 304 impossible on a live poll. Callers that send no `win`
        // (old count-shaped ones) keep the previous behaviour.
        match (q.win, since) {
            (Some(w), _) => w,
            (None, Some(s)) => s,
            (None, None) => u64::MAX,
        },
        limit as u64,
        ring_tag.0,
        ring_tag.1,
        hist_count as u64,
        hist_newest,
        chain_start_ms.unwrap_or(0),
        indexing as u64,
        state.audit.live_flags(),
    ]);
    if headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim().trim_start_matches("W/") == tag)
    {
        return (StatusCode::NOT_MODIFIED, [(header::ETAG, tag)]).into_response();
    }
    let labels = session_labels(&state);
    let (mut views, oldest_ring, seen_rids, next_seq) = {
        let logs = state.logs.lock_or_recover();
        let base = state.logs_evicted.load(Ordering::Relaxed);
        let views: Vec<LogView> = match since {
            // The whole window: every ring event at or after `since`. The
            // ring is a memory bound only — its size has never been a window.
            Some(ms) => logs
                .iter()
                .enumerate()
                .rev()
                .filter(|(_, ev)| ring_at_ms(ev) >= ms)
                .map(|(i, ev)| ring_log_view(&state, &labels, base + i as u64, ev))
                .collect(),
            None => logs
                .iter()
                .enumerate()
                .rev()
                .take(limit)
                .map(|(i, ev)| ring_log_view(&state, &labels, base + i as u64, ev))
                .collect(),
        };
        (
            views,
            logs.front().map(ring_at_ms).unwrap_or(u64::MAX),
            logs.iter()
                .filter_map(|e| e.rid)
                .collect::<std::collections::HashSet<u64>>(),
            base + logs.len() as u64,
        )
    };
    // The journal's half of the window, newest first under the ring. With
    // `since` this is the whole walk — no `finished_tail` slicing, no event
    // count, the MAX_LOG_ROWS safety bound may still bite and then says so.
    let mut replay: Vec<crate::stats::Finished> = match since {
        Some(ms) => {
            let mut all: Vec<_> = state
                .stats
                .finished_since(ms)
                .into_iter()
                .filter(|f| f.at_ms < oldest_ring && !f.rid.is_some_and(|r| seen_rids.contains(&r)))
                .collect();
            all.reverse(); // the walk is oldest first; the list reads newest first
            all
        }
        None if views.len() < limit => {
            let need = limit - views.len();
            // Margin: ring-resident replays are filtered out below, and there
            // can be at most one per rid the ring holds.
            state
                .stats
                .finished_tail(need + seen_rids.len())
                .into_iter()
                .filter(|f| f.at_ms < oldest_ring && !f.rid.is_some_and(|r| seen_rids.contains(&r)))
                .take(need)
                .collect()
        }
        None => Vec::new(),
    };
    let truncated = replay.len() > MAX_LOG_ROWS;
    replay.truncate(MAX_LOG_ROWS);
    // Which rows can open: ONE bulk set of the rids the conversation log can
    // resolve. A journalled row whose rid is not in it names a conversation
    // that rotated out of the chain — it renders as inert history, never as
    // a click that 404s.
    let openable = if replay.is_empty() {
        HashSet::new()
    } else {
        state.convlog.resolvable_rids()
    };
    views.extend(replay.into_iter().enumerate().map(|(i, f)| {
        let label = f
            .session_label
            .clone()
            .or_else(|| f.session.as_ref().and_then(|s| labels.get(s).cloned()));
        LogView {
            seq: next_seq + i as u64,
            at_ms: f.at_ms,
            dir: "OUT",
            user: f.tenant,
            model: if f.model == "none" { None } else { Some(f.model) },
            backend: f.backend,
            info: f.outcome.to_string(),
            // The row opens through the conversation log, so it has content
            // exactly when the log can resolve its rid.
            has_content: f.rid.is_some_and(|r| openable.contains(&r)),
            redacted: false,
            content: None,
            rid: f.rid,
            session: f.session,
            session_label: label,
            hist: true,
            flags: f
                .rid
                .and_then(|rid| state.audit.flags_for(rid))
                .unwrap_or_default(),
        }
    }));
    let oldest_ms = views.iter().map(|v| v.at_ms).min();
    let mut resp = Json(LogsPage {
        events: views,
        oldest_ms,
        chain_start_ms,
        truncated,
        indexing,
    })
    .into_response();
    if let Ok(v) = header::HeaderValue::from_str(&tag) {
        resp.headers_mut().insert(header::ETAG, v);
    }
    resp
}

async fn get_log(State(state): State<Arc<AppState>>, Path(seq): Path<u64>) -> ApiResult<LogView> {
    let labels = session_labels(&state);
    let logs = state.logs.lock_or_recover();
    let base = state.logs_evicted.load(Ordering::Relaxed);
    seq.checked_sub(base)
        .and_then(|i| logs.get(i as usize))
        .map(|ev| {
            let label = ev
                .session
                .as_ref()
                .and_then(|s| labels.get(s).cloned());
            let flags = ev
                .rid
                .and_then(|rid| state.audit.flags_for(rid))
                .unwrap_or_default();
            Json(log_view(seq, ev, true, label, flags))
        })
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "log event has expired"))
}

// --------------------------------------------------------- conversations
//
// The log viewer's data: one conversation (all of its turns, with real
// timestamps) rather than one request round. The index carries no body text —
// a conversation resends its whole history every turn, so sending the text with
// the index would refetch hundreds of kilobytes on every navigation step; text
// is fetched per turn on demand.

#[derive(Deserialize)]
struct ConvQuery {
    limit: Option<usize>,
    /// Conversation key verbatim (`tenant#session`).
    key: Option<String>,
    session: Option<String>,
    user: Option<String>,
    rid: Option<u64>,
    /// `in` (request) or `out` (response); anything else means the request.
    dir: Option<String>,
}

fn find_of(q: &ConvQuery) -> crate::convlog::Find<'_> {
    crate::convlog::Find {
        key: q.key.as_deref(),
        session: q.session.as_deref(),
        user: q.user.as_deref(),
        rid: q.rid,
    }
}

async fn list_convs(
    State(state): State<Arc<AppState>>,
    Query(q): Query<ConvQuery>,
) -> Json<Vec<crate::convlog::ConvSummary>> {
    Json(state.convlog.summaries(q.limit.unwrap_or(200).min(MAX_LOG_LIMIT)))
}

/// Whether body capture is actually running, and where it writes. The log path
/// is opened at boot, so a path that cannot be opened (a missing `/data` on a
/// host that expects it) leaves the whole capture silently off — the Logs page
/// needs to say that rather than fail every row open with the same error an
/// evicted conversation produces.
async fn capture_state(State(state): State<Arc<AppState>>) -> Json<serde_json::Value> {
    Json(json!({
        "log": state.convlog.enabled(),
        "path": state.convlog.path(),
        // The boot scan may still be filling the disk index, and the chain
        // may reach back less far than the window the Logs page offers: the
        // UI says "indexing the log…" or names retention rather than
        // letting rows open with a 404.
        "indexing": state.convlog.indexing(),
        "chain_back_ms": state.convlog.chain_start_ms(),
    }))
}

/// How the security audit stands: mode, backend and its state, queue and drops.
/// The Settings page shows one quiet line built from this; the numbers are the
/// ones the operator needs to see the audit fall behind or lose its backend.
async fn audit_status(State(state): State<Arc<AppState>>) -> Json<serde_json::Value> {
    Json(state.audit.status(&state))
}

/// Run a conversation-log read on the blocking pool. Opening a conversation
/// reads and decompresses its files and rebuilds requests from their deltas —
/// seconds for a long one — and on a runtime worker that would stall the
/// proxy's own request handling while a viewer loads.
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Result<T, ApiError> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, format!("reading the log failed: {e}")))
}

async fn get_conv(
    State(state): State<Arc<AppState>>,
    Query(q): Query<ConvQuery>,
) -> ApiResult<crate::convlog::Conv> {
    let missing = if !state.convlog.enabled() {
        "body capture is off — set a writable Request log path in Settings and restart to store conversations"
    } else if state.convlog.indexing() {
        "the conversation log is still indexing the retained files — try again in a moment"
    } else {
        "no such conversation: retention removed it — raise request_log_max_total_bytes \
         (or request_log_max_days) to keep more"
    };
    blocking(move || state.convlog.index(&find_of(&q)))
        .await?
        .map(Json)
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, missing))
}

/// The whole conversation as one record — every request rebuilt in full,
/// every reply as stored: what `⤓ Raw log` saves and what a review is handed.
async fn export_conv(
    State(state): State<Arc<AppState>>,
    Query(q): Query<ConvQuery>,
) -> ApiResult<crate::convlog::Conv> {
    let key = q
        .key
        .ok_or_else(|| ApiError::new(StatusCode::BAD_REQUEST, "key is required"))?;
    blocking(move || state.convlog.load_session(&key))
        .await?
        .map(Json)
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "no such conversation in the log"))
}

/// Delete one conversation from the log, everywhere it is kept. The
/// `X-Llmherd-UI` header is required like on every other change.
async fn delete_conv(
    State(state): State<Arc<AppState>>,
    Query(q): Query<ConvQuery>,
) -> ApiResult<serde_json::Value> {
    let key = q
        .key
        .ok_or_else(|| ApiError::new(StatusCode::BAD_REQUEST, "key is required"))?;
    let (st, k) = (state.clone(), key.clone());
    if !blocking(move || st.convlog.delete(&k)).await? {
        return Err(ApiError::new(StatusCode::NOT_FOUND, "no such conversation in the log"));
    }
    info!("web: conversation {key} deleted from the log");
    Ok(Json(json!({ "deleted": key })))
}

async fn get_conv_content(
    State(state): State<Arc<AppState>>,
    Query(q): Query<ConvQuery>,
) -> ApiResult<serde_json::Value> {
    let dir = match q.dir.as_deref() {
        Some("out") => crate::convlog::Dir::Resp,
        _ => crate::convlog::Dir::Req,
    };
    let content = blocking(move || state.convlog.content(&find_of(&q), dir))
        .await?
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "no captured text for this request"))?;
    Ok(Json(json!({ "content": content })))
}

#[derive(Deserialize)]
struct ContentsQuery {
    /// Conversation key verbatim (`tenant#session`).
    key: String,
    /// Comma-separated request ids; absent or empty: every turn.
    rids: Option<String>,
}

/// `GET /conv/contents?key=…&rids=12,15`: the captured text of many turns in
/// one call — the conversation is read once for all of them. Turns without
/// stored text come back with `null`s; ids that are not in the conversation
/// are left out.
async fn get_conv_contents(
    State(state): State<Arc<AppState>>,
    Query(q): Query<ContentsQuery>,
) -> ApiResult<serde_json::Value> {
    let rids = match q.rids.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        None => None,
        Some(list) => Some(
            list.split(',')
                .map(|r| r.trim().parse::<u64>())
                .collect::<Result<Vec<_>, _>>()
                .map_err(|_| ApiError::new(StatusCode::BAD_REQUEST, "rids must be comma-separated request ids"))?,
        ),
    };
    let turns = blocking(move || state.convlog.contents(&q.key, rids.as_deref()))
        .await?
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "no such conversation in the log"))?;
    Ok(Json(json!({ "turns": turns })))
}

// ------------------------------------------------------- users & blocking

/// Operator pin of a session's priority, by the six-hex tag the UI shows:
/// `{"level": "low" | "normal" | "high" | "top" | "background"}`. A pin outranks
/// whatever the client claims, including pinning a session down at `normal`. See
/// [`AppState::pin_session`].
async fn session_priority(
    State(state): State<Arc<AppState>>,
    Path(tag): Path<String>,
    axum::Json(body): axum::Json<serde_json::Value>,
) -> ApiResult<serde_json::Value> {
    let level = body
        .get("level")
        .and_then(|v| v.as_str())
        .and_then(crate::dispatcher::Priority::from_name)
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::BAD_REQUEST,
                "level must be low, normal, high, top or background",
            )
        })?;
    // A pin is keyed by the tag, so it can always be set: the conversation may
    // be mid-first-request, where nothing about it is resolvable yet.
    if tag.len() != 6 || !tag.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "session tag must be six hex digits",
        ));
    }
    state.pin_session(&tag, level);
    ok()
}

async fn user_action(
    State(state): State<Arc<AppState>>,
    Path((id, op)): Path<(String, String)>,
) -> ApiResult<serde_json::Value> {
    let ip = state.user_ips.lock_or_recover().get(&id).copied();
    match op.as_str() {
        "block" => state.block_user(id),
        "block-ip" => {
            let ip = ip.ok_or_else(|| {
                ApiError::new(
                    StatusCode::BAD_REQUEST,
                    "no IP address recorded for this user",
                )
            })?;
            state.block_ip(ip);
        }
        // Unblock on a user row: lift both blocks.
        "unblock" => {
            state.unblock_user(&id);
            if let Some(ip) = ip {
                state.unblock_ip(ip);
            }
        }
        _ => return Err(ApiError::new(StatusCode::NOT_FOUND, "unknown user action")),
    }
    ok()
}

#[derive(Deserialize)]
struct UnblockBody {
    kind: String,
    value: String,
}

async fn unblock(
    State(state): State<Arc<AppState>>,
    Json(body): Json<UnblockBody>,
) -> ApiResult<serde_json::Value> {
    match body.kind.as_str() {
        // A tenant's block is its disabled flag; `unblock_user` lifts both.
        "user" | "tenant" => state.unblock_user(&body.value),
        "ip" => {
            let ip = body
                .value
                .parse()
                .map_err(|_| ApiError::new(StatusCode::BAD_REQUEST, "invalid IP address"))?;
            state.unblock_ip(ip);
        }
        _ => {
            return Err(ApiError::new(
                StatusCode::BAD_REQUEST,
                "kind must be 'user', 'tenant' or 'ip'",
            ));
        }
    }
    ok()
}

// ------------------------------------------------------- backends & config

#[derive(Deserialize)]
struct ModelBody {
    model: String,
}

async fn model_control(
    State(state): State<Arc<AppState>>,
    Path((idx, op)): Path<(usize, String)>,
    Json(body): Json<ModelBody>,
) -> ApiResult<serde_json::Value> {
    let action = match op.as_str() {
        "load" => ControlAction::Load,
        "unload" => ControlAction::Unload,
        _ => {
            return Err(ApiError::new(
                StatusCode::NOT_FOUND,
                "unknown backend action",
            ));
        }
    };
    control::start_model_control(&state, idx, action, body.model, LoadOptions::default())
        .map(|model| Json(json!({ "model": model })))
        .map_err(|e| ApiError::new(StatusCode::CONFLICT, e))
}

async fn reload_config(State(state): State<Arc<AppState>>) -> ApiResult<serde_json::Value> {
    crate::settings::reload(&state)
        .map(|n| Json(json!({ "models": n })))
        .map_err(|e| {
            ApiError::new(
                StatusCode::BAD_REQUEST,
                format!("config reload failed: {e}"),
            )
        })
}

// ------------------------------------------------------- tenants & keys

async fn list_tenants(State(state): State<Arc<AppState>>) -> Json<Vec<crate::tenants::TenantView>> {
    Json(state.tenants.lock_or_recover().list())
}

#[derive(Deserialize)]
struct NewTenant {
    name: String,
    #[serde(default)]
    note: String,
}

async fn create_tenant(
    State(state): State<Arc<AppState>>,
    Json(body): Json<NewTenant>,
) -> ApiResult<serde_json::Value> {
    state
        .tenants
        .lock_or_recover()
        .create_tenant(&body.name, &body.note)?;
    state.tenant_registered(body.name.trim());
    info!("web: tenant '{}' created", body.name.trim());
    ok()
}

async fn update_tenant(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
    Json(patch): Json<TenantPatch>,
) -> ApiResult<serde_json::Value> {
    let disabled = patch.disabled;
    let renamed = patch
        .name
        .as_deref()
        .map(str::trim)
        .filter(|n| *n != name)
        .map(str::to_string);
    state
        .tenants
        .lock_or_recover()
        .update_tenant(&name, patch)?;
    if let Some(new) = &renamed {
        state.rename_identity(&name, new);
        info!("web: tenant '{}' renamed to '{}'", name, new);
    }
    match disabled {
        Some(true) => warn!("web: tenant '{}' disabled", name),
        Some(false) => info!("web: tenant '{}' enabled", name),
        None => info!("web: tenant '{}' updated", name),
    }
    ok()
}

async fn delete_tenant(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
) -> ApiResult<serde_json::Value> {
    state.tenants.lock_or_recover().delete_tenant(&name)?;
    warn!("web: tenant '{}' deleted", name);
    ok()
}

#[derive(Deserialize)]
struct NewKey {
    /// Absent = generate one.
    key: Option<String>,
    #[serde(default)]
    label: String,
    #[serde(default)]
    redact_log: bool,
}

async fn add_key(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
    Json(body): Json<NewKey>,
) -> ApiResult<crate::tenants::ApiKey> {
    let key = state
        .tenants
        .lock_or_recover()
        .add_key(&name, body.key.as_deref(), &body.label, body.redact_log)?;
    // The key itself is never logged.
    info!("web: key {} added to tenant '{}'", key.id, name);
    Ok(Json(key))
}

#[derive(Deserialize)]
struct KeyPatch {
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    redact_log: Option<bool>,
}

/// `PATCH /keys/{id}` — rename its label and/or switch its body-text capture,
/// or both; at least one field must be present. A key never changes owner: that
/// is a delete plus a new key.
async fn patch_key(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(body): Json<KeyPatch>,
) -> ApiResult<serde_json::Value> {
    if body.label.is_none() && body.redact_log.is_none() {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "nothing to change: pass 'label' and/or 'redact_log'",
        ));
    }
    state
        .tenants
        .lock_or_recover()
        .update_key(&id, body.label.as_deref(), body.redact_log)?;
    info!("web: key {id} updated (label and/or capture switch)");
    ok()
}

async fn delete_key(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> ApiResult<serde_json::Value> {
    state.tenants.lock_or_recover().delete_key(&id)?;
    warn!("web: key {} revoked", id);
    ok()
}

// ------------------------------------------------------------- sign-in

#[derive(Deserialize)]
struct LoginBody {
    username: String,
    password: String,
}

fn session_cookie(token: &str, max_age: u64, secure: bool) -> String {
    format!(
        "{}={token}; Path=/ui; HttpOnly; SameSite=Strict; Max-Age={max_age}{}",
        crate::session::COOKIE,
        if secure { "; Secure" } else { "" }
    )
}

/// Served over HTTPS (directly or behind a TLS-terminating proxy): only
/// then may the cookie be marked `Secure`.
fn is_https(headers: &axum::http::HeaderMap) -> bool {
    headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("https"))
}

async fn login(
    axum::Extension(auth): axum::Extension<Arc<AuthState>>,
    headers: axum::http::HeaderMap,
    Json(body): Json<LoginBody>,
) -> Response {
    if let Some(secs) = auth.limiter.locked_for() {
        warn!("web: sign-in refused, too many failed attempts");
        return ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            format!("too many failed sign-ins; try again in {secs}s"),
        )
        .into_response();
    }
    let creds = auth.creds.lock_or_recover().clone();
    if !creds.check(&body.username, &body.password) {
        auth.limiter.fail();
        warn!("web: failed sign-in for user '{}'", body.username);
        return ApiError::new(StatusCode::UNAUTHORIZED, "wrong user name or password")
            .into_response();
    }
    auth.limiter.succeed();
    let token = auth.sessions.create(&body.username);
    info!("web: '{}' signed in", body.username);
    let cookie = session_cookie(
        &token,
        crate::session::SESSION_TTL.as_secs(),
        is_https(&headers),
    );
    (
        [(header::SET_COOKIE, cookie)],
        Json(json!({ "user": body.username })),
    )
        .into_response()
}

async fn logout(
    axum::Extension(auth): axum::Extension<Arc<AuthState>>,
    headers: axum::http::HeaderMap,
) -> Response {
    if let Some(token) = headers
        .get(header::COOKIE)
        .and_then(|v| v.to_str().ok())
        .and_then(|c| crate::session::cookie_value(c, crate::session::COOKIE))
    {
        auth.sessions.remove(token);
    }
    (
        [(
            header::SET_COOKIE,
            session_cookie("", 0, is_https(&headers)),
        )],
        Json(json!({})),
    )
        .into_response()
}

async fn me(
    axum::Extension(auth): axum::Extension<Arc<AuthState>>,
    headers: axum::http::HeaderMap,
) -> Json<serde_json::Value> {
    let creds = auth.creds.lock_or_recover().clone();
    Json(json!({
        "user": authenticated(&auth, &headers),
        "password_source": creds.source,
        "password_changed_at_ms": creds.changed_at_ms,
    }))
}

#[derive(Deserialize)]
struct PasswordBody {
    current: String,
    new: String,
    #[serde(default = "yes")]
    sign_out_others: bool,
}

fn yes() -> bool {
    true
}

/// Change the web UI password. The new hash is written to
/// `settings.web_ui.password_hash` in `appconf.yaml` and takes effect at
/// once; other sessions end unless asked not to.
async fn change_password(
    axum::Extension(auth): axum::Extension<Arc<AuthState>>,
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Json(body): Json<PasswordBody>,
) -> ApiResult<serde_json::Value> {
    if let Some(secs) = auth.limiter.locked_for() {
        return Err(ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            format!("too many failed attempts; try again in {secs}s"),
        ));
    }
    let creds = auth.creds.lock_or_recover().clone();
    if !creds.check(&creds.username, &body.current) {
        auth.limiter.fail();
        warn!("web: password change refused, wrong current password");
        return Err(ApiError::new(StatusCode::FORBIDDEN, "the current password is wrong"));
    }
    auth.limiter.succeed();
    if body.new.chars().count() < crate::admin::MIN_PASSWORD_CHARS {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            format!("use at least {} characters", crate::admin::MIN_PASSWORD_CHARS),
        ));
    }
    if body.new == body.current {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "the new password is the current one"));
    }
    let password_hash = crate::admin::hash(&body.new)
        .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    let changed_at_ms = crate::stats::now_ms();
    {
        let mut layers = state.config.lock_or_recover();
        let mut cfg = layers.file.clone();
        let web = cfg.settings.web_ui.get_or_insert_with(Default::default);
        web.username = Some(creds.username.clone());
        web.password_hash = Some(password_hash.clone());
        crate::config_store::save(std::path::Path::new(&state.model_config_path), &cfg)
            .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e))?;
        layers.file = cfg;
    }
    *auth.creds.lock_or_recover() = WebAuth {
        username: creds.username.clone(),
        secret: Secret::Hash(password_hash),
        source: state.model_config_path.clone(),
        changed_at_ms: Some(changed_at_ms),
    };
    if body.sign_out_others {
        let mine = headers
            .get(header::COOKIE)
            .and_then(|v| v.to_str().ok())
            .and_then(|c| crate::session::cookie_value(c, crate::session::COOKIE));
        auth.sessions.retain_only(mine);
    }
    info!("web: admin password changed");
    state.log_event(crate::dispatcher::LogEvent {
        at: std::time::SystemTime::now(),
        dir: "CTL",
        user: creds.username.clone(),
        model: None,
        backend: None,
        info: "web UI password changed".into(),
        content: None,
        rid: None,
        session: None,
        redacted: false,
    });
    Ok(Json(json!({ "changed_at_ms": changed_at_ms })))
}

// ------------------------------------------------------------ model policy

#[derive(Serialize)]
struct RuleView {
    #[serde(flatten)]
    rule: Rule,
    /// Distinct listed models the rule hits right now (within its scope).
    matches: usize,
}

#[derive(Serialize)]
struct ModelPolicyView {
    mode: Mode,
    rules: Vec<RuleView>,
    /// The scheduling preference per model (model → backend → tier).
    priorities: std::collections::BTreeMap<String, std::collections::BTreeMap<String, u8>>,
}

async fn get_models(State(state): State<Arc<AppState>>) -> Json<ModelPolicyView> {
    let policy = state.model_policy();
    let listed: Vec<(String, Vec<String>)> = state
        .backends
        .lock_or_recover()
        .iter()
        .map(|b| (b.url.clone(), b.available_models.iter().cloned().collect()))
        .collect();
    let rules = policy
        .rules
        .iter()
        .map(|r| {
            let mut hit: HashSet<String> = HashSet::new();
            for (url, models) in &listed {
                if !r.backends.is_empty() && !r.backends.contains(url) {
                    continue;
                }
                for m in models {
                    if crate::model_policy::glob_match(&r.pattern, m) {
                        hit.insert(m.to_lowercase());
                    }
                }
            }
            RuleView {
                rule: r.clone(),
                matches: hit.len(),
            }
        })
        .collect();
    Json(ModelPolicyView {
        mode: policy.mode,
        rules,
        priorities: policy.priorities.clone(),
    })
}

#[derive(Deserialize)]
struct ModeBody {
    mode: Mode,
}

async fn set_model_mode(
    State(state): State<Arc<AppState>>,
    Json(body): Json<ModeBody>,
) -> ApiResult<serde_json::Value> {
    state.model_policy.lock_or_recover().set_mode(body.mode)?;
    warn!("web: model policy mode set to {:?}", body.mode);
    ok()
}

#[derive(Deserialize)]
struct NewRule {
    pattern: String,
    action: Action,
    #[serde(default)]
    backends: Vec<String>,
}

async fn add_model_rule(
    State(state): State<Arc<AppState>>,
    Json(body): Json<NewRule>,
) -> ApiResult<Rule> {
    // Scope must name configured backends: a typo would make a rule that
    // silently never applies.
    {
        let backends = state.backends.lock_or_recover();
        if let Some(bad) = body
            .backends
            .iter()
            .find(|u| !backends.iter().any(|b| &b.url == *u))
        {
            return Err(ApiError::new(
                StatusCode::BAD_REQUEST,
                format!("unknown backend '{bad}'"),
            ));
        }
    }
    let rule =
        state
            .model_policy
            .lock_or_recover()
            .add_rule(&body.pattern, body.action, body.backends)?;
    info!(
        "web: model rule {} added: {:?} '{}'",
        rule.id, rule.action, rule.pattern
    );
    Ok(Json(rule))
}

async fn delete_model_rule(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> ApiResult<serde_json::Value> {
    state.model_policy.lock_or_recover().delete_rule(&id)?;
    info!("web: model rule {} removed", id);
    ok()
}

#[derive(Deserialize)]
struct ToggleBody {
    model: String,
    served: bool,
}

async fn toggle_model(
    State(state): State<Arc<AppState>>,
    Json(body): Json<ToggleBody>,
) -> ApiResult<serde_json::Value> {
    state
        .model_policy
        .lock_or_recover()
        .set_served(&body.model, body.served)?;
    info!(
        "web: model '{}' {}",
        body.model,
        if body.served { "served" } else { "hidden" }
    );
    ok()
}

#[derive(Deserialize)]
struct PriorityBody {
    model: String,
    backend: String,
    /// `null` clears the entry: the backend returns to the default tier.
    priority: Option<u8>,
}

async fn set_model_priority(
    State(state): State<Arc<AppState>>,
    Json(body): Json<PriorityBody>,
) -> ApiResult<serde_json::Value> {
    state
        .model_policy
        .lock_or_recover()
        .set_priority(&body.model, &body.backend, body.priority)?;
    info!(
        "web: model '{}' priority on {}: {}",
        body.model,
        body.backend,
        body.priority.map_or("cleared".to_string(), |p| p.to_string())
    );
    ok()
}

// ------------------------------------------------------------------ usage

/// Query for `GET /ui/api/usage`: period + grouping + optional day split +
/// filters. `user`/`model`/`backend` take comma-separated lists (a user
/// entry is a bare client name or `name\tkey-label`); a `custom` period takes
/// local dates or epoch-millisecond `from`/`to` ends.
#[derive(Deserialize)]
struct UsageQuery {
    period: Option<String>,
    from: Option<String>,
    to: Option<String>,
    group: Option<String>,
    by: Option<String>,
    user: Option<String>,
    model: Option<String>,
    backend: Option<String>,
}

#[derive(Serialize)]
struct UsageWindowView {
    /// The period as asked (`24h`, `week`, `month`, `all`, `custom`).
    kind: String,
    from_ms: u64,
    to_ms: u64,
    /// The split as served (`day`), absent when there was none — so the page
    /// mirrors what the endpoint actually answered.
    #[serde(skip_serializing_if = "Option::is_none")]
    split: Option<String>,
}

/// One total: the summary, or one row. `total` is input + output; `cached`
/// is a part of input, never extra.
#[derive(Serialize)]
struct UsageTotalView {
    input: u64,
    cached: u64,
    output: u64,
    total: u64,
    requests: u64,
}

#[derive(Serialize)]
struct UsageRowView {
    label: String,
    /// The row's local day (`YYYY-MM-DD`) when the query split by day; absent
    /// when it did not, so an unsplit answer keeps the shape it always had.
    #[serde(skip_serializing_if = "String::is_empty")]
    sub: String,
    input: u64,
    cached: u64,
    output: u64,
    total: u64,
    requests: u64,
}

fn usage_row_view(r: crate::usage::Row) -> UsageRowView {
    UsageRowView {
        label: r.label,
        sub: r.sub,
        input: r.counts.input,
        cached: r.counts.cached,
        output: r.counts.output,
        total: r.counts.total(),
        requests: r.counts.requests,
    }
}

/// The distinct filter values the ledger holds (for the page's selects).
#[derive(Serialize)]
struct UsageOptionsView {
    users: Vec<String>,
    models: Vec<String>,
    backends: Vec<String>,
}

#[derive(Serialize)]
struct UsageView {
    window: UsageWindowView,
    totals: UsageTotalView,
    rows: Vec<UsageRowView>,
    /// True when day buckets joined an answer whose ends cut a day in
    /// pieces: the boundary days counted whole, and the UI says so.
    day_partial: bool,
    /// Per-day totals for the period, oldest first — answered only to a split
    /// query, and complete whatever `rows` holds.
    #[serde(skip_serializing_if = "Option::is_none")]
    days: Option<Vec<UsageRowView>>,
    /// How many entity-day rows the period holds, when a split answered: more
    /// than `rows` holds means the list shows the biggest ones only.
    #[serde(skip_serializing_if = "Option::is_none")]
    rows_total: Option<usize>,
    options: UsageOptionsView,
}

fn usage_total_view(c: &crate::usage::Counts) -> UsageTotalView {
    UsageTotalView {
        input: c.input,
        cached: c.cached,
        output: c.output,
        total: c.total(),
        requests: c.requests,
    }
}

/// The Usage page's one endpoint: totals for one (period, group, split, filters).
/// Unknown period/group/split or a custom range without both dates is a `400`.
async fn usage_api(
    State(state): State<Arc<AppState>>,
    Query(q): Query<UsageQuery>,
) -> Result<Json<UsageView>, ApiError> {
    use crate::usage::{Filters, Group, Period, PeriodKind, Split};
    let bad = |m: String| ApiError::new(StatusCode::BAD_REQUEST, m);
    let period_name = q.period.as_deref().unwrap_or("month");
    let kind = match period_name {
        "custom" => {
            let from = q
                .from
                .clone()
                .filter(|s| !s.is_empty())
                .ok_or_else(|| bad("period=custom needs a `from` date".into()))?;
            let to = q
                .to
                .clone()
                .filter(|s| !s.is_empty())
                .ok_or_else(|| bad("period=custom needs a `to` date".into()))?;
            PeriodKind::Custom(from, to)
        }
        other => PeriodKind::parse(other)
            .ok_or_else(|| bad(format!("unknown period {other:?}")))?,
    };
    let period = Period::of(&kind, crate::stats::now_ms()).map_err(bad)?;
    let group = Group::parse(q.group.as_deref().unwrap_or("user"))
        .ok_or_else(|| bad("unknown group".into()))?;
    let split = Split::parse(q.by.as_deref().unwrap_or(""))
        .ok_or_else(|| bad(format!("unknown split {:?}", q.by.as_deref().unwrap_or(""))))?;
    let list = |v: Option<String>| {
        // An empty parameter is the explicit *nothing ticked* scope (as in
        // overview): it yields an empty set, which matches no row.
        v.map(|s| {
            s.split(',')
                .filter(|x| !x.is_empty())
                .map(str::to_string)
                .collect::<std::collections::HashSet<String>>()
        })
    };
    let filters = Filters {
        user: list(q.user),
        model: list(q.model),
        backend: list(q.backend),
    };
    let t = state.usage.totals(group, split, &filters, &period);
    // The day grouping has nothing to split, so `totals()` answers it plain.
    // The window names a split only when the answer carries one.
    let split_name = match (split, group) {
        (Split::Day, Group::Day) | (Split::None, _) => None,
        (Split::Day, _) => Some("day".to_string()),
    };
    Ok(Json(UsageView {
        window: UsageWindowView {
            kind: period_name.to_string(),
            from_ms: period.hour_from_ms,
            to_ms: period.hour_to_ms,
            split: split_name.clone(),
        },
        totals: usage_total_view(&t.counts),
        rows: t.rows.into_iter().map(usage_row_view).collect(),
        day_partial: t.day_partial,
        days: split_name.as_ref().map(|_| t.days.into_iter().map(usage_row_view).collect()),
        rows_total: split_name.as_ref().map(|_| t.rows_total),
        options: UsageOptionsView {
            users: t.users,
            models: t.models,
            backends: t.backends,
        },
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dispatcher::LogEvent;

    fn test_state() -> Arc<AppState> {
        test_state_with(test_convlog())
    }

    fn test_state_with(convlog: crate::convlog::ConvLogger) -> Arc<AppState> {
        // A per-test temp-dir config path: the password-change test saves
        // appconf.yaml (and its .bak) there, never into the checkout. The
        // random suffix keeps parallel tests from clobbering one another.
        let conf = std::env::temp_dir().join(format!(
            "omq-web-conf-{}-{}.yaml",
            std::process::id(),
            crate::tenants::random_hex(6)
        ));
        Arc::new(AppState::new(
            vec![("http://127.0.0.1:9".to_string(), None)],
            5,
            86400,
            1,
            1,
            conf.to_string_lossy().into_owned(),
            Vec::new(),
            convlog,
            65_536,
            512 * 1024 * 1024,
        ))
    }

    /// A real conversation log in a temp file: the conversation endpoints are
    /// worth testing against the store the dispatcher would fill, not a stub.
    fn test_convlog() -> crate::convlog::ConvLogger {
        // Its own folder: every logger keeps its sessions next to its path.
        let path = std::env::temp_dir()
            .join(format!("omq-web-conv-{}-{}", std::process::id(), crate::tenants::random_hex(6)))
            .join("requests.jsonl");
        crate::convlog::ConvLogger::start(
            path.to_string_lossy().into_owned(),
            crate::convlog::Retention::default(),
            std::time::Duration::from_secs(3600),
        )
        .unwrap()
        .0
    }

    /// One finished conversation with fresh timestamps — what the auto-review
    /// sweep watches (the shared fixture is from 1970 on purpose).
    fn record_fresh(state: &AppState, key: &str, user: &str) {
        use crate::convlog::{Begin, MsgMeta, Note, Resp};
        let key = key.to_string();
        let now = crate::tenants::now_ms();
        state.convlog.note(Note::Begin(Box::new(Begin {
            kind: None,
            link: None,
            key: key.clone(),
            rid: 21,
            user: user.into(),
            session_label: None,
            model: Some("qwen".into()),
            method: "POST".into(),
            path: "/v1/chat/completions".into(),
            bytes: Some(10),
            priority: "normal".into(),
            at_ms: now - 60_000,
            queue_ms: Some(now - 59_000),
            redacted: false,
            msgs: vec![MsgMeta { role: "user".into(), chars: 4, name: None, calls: vec![] }],
        })));
        state.convlog.note(Note::ReqText {
            key: key.clone(),
            rid: 21,
            bytes: Some(10),
            text: std::sync::Arc::new("{\"messages\":[{\"role\":\"user\",\"content\":\"hi\"}]}".into()),
        });
        state.convlog.note(Note::Resp(Box::new(Resp {
            key: key.clone(),
            rid: 21,
            end_ms: now,
            first_token: Some(now - 500),
            status: Some(200),
            resp_bytes: Some(5),
            backend: Some("gpu:11434".into()),
            outcome: "ok".into(),
            prompt_tokens: Some(3),
            completion_tokens: Some(2),
            waste_secs: None,
            redacted: false,
        })));
        state.convlog.note(Note::RespText {
            key,
            rid: 21,
            bytes: Some(5),
            text: std::sync::Arc::new("hello back".into()),
        });
    }

    fn rule(name: &str, f: impl FnOnce(&mut crate::review::store::AutoRule)) -> crate::review::store::AutoRule {
        let mut r = crate::review::store::AutoRule {
            id: String::new(),
            name: name.into(),
            enabled: true,
            backend: String::new(),
            tenant: String::new(),
            label: String::new(),
            prompt_id: String::new(),
            model: String::new(),
            cooldown_mins: 5,
            batch: 1,
        };
        f(&mut r);
        r
    }

    /// Two turns of one agent conversation, as the request path would record it.
    fn record_two_turns(state: &AppState) {
        use crate::convlog::{Begin, MsgMeta, Note, Resp};
        let key = "alice#a3f19c".to_string();
        state.convlog.note(Note::Begin(Box::new(Begin {
            kind: None,
            link: None,
            key: key.clone(),
            rid: 7,
            user: "alice".into(),
            session_label: Some("refactor-auth".into()),
            model: Some("qwen".into()),
            method: "POST".into(),
            path: "/v1/chat/completions".into(),
            bytes: Some(10),
            priority: "normal".into(),
            at_ms: 1000,
            queue_ms: Some(1001),
            redacted: false,
            msgs: vec![MsgMeta { role: "user".into(), chars: 4, name: None, calls: vec![] }],
        })));
        state.convlog.note(Note::Stage {
            key: key.clone(),
            rid: 7,
            queue: Some(1001),
            dispatch: Some(1050),
            first_token: None,
        });
        state.convlog.note(Note::ReqText {
            key: key.clone(),
            rid: 7,
            bytes: Some(10),
            text: std::sync::Arc::new("{\"messages\":[{\"role\":\"user\",\"content\":\"hi\"}]}".into()),
        });
        state.convlog.note(Note::Resp(Box::new(Resp {
            key: key.clone(),
            rid: 7,
            end_ms: 2000,
            first_token: Some(1500),
            status: Some(200),
            resp_bytes: Some(5),
            backend: Some("gpu:11434".into()),
            outcome: "ok".into(),
            prompt_tokens: Some(3),
            completion_tokens: Some(2),
            waste_secs: None,
            redacted: false,
        })));
        state.convlog.note(Note::RespText {
            key: key.clone(),
            rid: 7,
            bytes: Some(5),
            text: std::sync::Arc::new("hello back".into()),
        });
        state.convlog.note(Note::Begin(Box::new(Begin {
            kind: None,
            link: None,
            key: key.clone(),
            rid: 8,
            user: "alice".into(),
            session_label: None,
            model: Some("qwen".into()),
            method: "POST".into(),
            path: "/v1/chat/completions".into(),
            bytes: Some(20),
            priority: "high".into(),
            at_ms: 5000,
            queue_ms: Some(5001),
            redacted: false,
            msgs: vec![MsgMeta {
                role: "tool".into(),
                chars: 6,
                name: Some("read_file".into()),
                calls: vec![],
            }],
        })));
        state.convlog.note(Note::ReqText {
            key: key.clone(),
            rid: 8,
            bytes: Some(20),
            text: std::sync::Arc::new("{\"messages\":[\"older\",\"tool result\"]}".into()),
        });
        state.convlog.note(Note::Resp(Box::new(Resp {
            key,
            rid: 8,
            end_ms: 6000,
            first_token: None,
            status: Some(200),
            resp_bytes: Some(5),
            backend: Some("gpu:11434".into()),
            outcome: "ok".into(),
            prompt_tokens: None,
            completion_tokens: None,
            waste_secs: None,
            redacted: false,
        })));
    }

    /// A log path that could not be opened at boot (the usual cause: a container
    /// path that does not exist on this host) has to be visible as such. Before
    /// this, every log row the operator clicked failed with the same message an
    /// evicted conversation produces, which reads as a broken viewer.
    #[tokio::test]
    async fn usage_api_shape_and_auth() {
        let state = test_state();
        state.usage.record(
            crate::stats::now_ms(),
            "alice",
            "laptop",
            "qwen",
            "b:1",
            crate::usage::Counts {
                input: 100,
                cached: 40,
                output: 30,
                requests: 1,
            },
        );
        let base = serve(state).await;
        let c = http();

        // Anonymous callers never reach the ledger.
        let anon = c.get(format!("{base}/ui/api/usage")).send().await.unwrap();
        assert_eq!(anon.status(), 401);

        let get = |q: &'static str| {
            let c = c.clone();
            let base = base.clone();
            async move {
                let r = c
                    .get(format!("{base}/ui/api/usage?{q}"))
                    .basic_auth("admin", Some("pw"))
                    .send()
                    .await
                    .unwrap();
                let status = r.status();
                let body: serde_json::Value = r.json().await.unwrap();
                (status, body)
            }
        };

        let (status, j) = get("period=all&group=user").await;
        assert_eq!(status, 200);
        assert_eq!(j["window"]["kind"], "all");
        assert_eq!(j["totals"]["input"], 100);
        assert_eq!(j["totals"]["total"], 130, "total is input + output");
        let rows = j["rows"].as_array().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["label"], "alice");
        assert_eq!(rows[0]["total"], 130);
        assert!(j["options"]["users"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!("alice")));
        assert!(j["window"]["to_ms"].as_u64().unwrap() > 0);

        // The top-bar all-time figure rides the state payload.
        let st: serde_json::Value = c
            .get(format!("{base}/ui/api/state"))
            .basic_auth("admin", Some("pw"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(st["usage_total"], 130);

        // Grouping and filters answer from the same store.
        let (status, j) = get("period=all&group=userkey").await;
        assert_eq!(status, 200);
        assert_eq!(j["rows"][0]["label"], "alice:laptop");
        let (_, j) = get("period=all&group=model&backend=b:1").await;
        assert_eq!(j["totals"]["input"], 100);
        let (_, j) = get("period=all&group=user&user=bob").await;
        assert!(j["rows"].as_array().unwrap().is_empty(), "no rows outside the filter");
        assert_eq!(j["totals"]["input"], 0);

        // A quiet period is zeros, not an error: an era nothing happened in.
        let (status, j) = get("period=custom&from=2000-01-01&to=2000-01-02").await;
        assert_eq!(status, 200);
        assert_eq!(j["totals"]["input"], 0);

        // Bad asks refuse with 400 and a reason.
        for q in [
            "period=nope",
            "group=nope",
            "by=nope",
            "period=custom",
            "period=custom&from=2999-01-02&to=2999-01-01",
            "period=custom&from=yesterday&to=2999-01-01",
        ] {
            let (status, body) = get(q).await;
            assert_eq!(status, 400, "{q} must be refused: {body}");
            assert!(body["error"].is_string());
        }
    }

    /// `by=day` answers one row per entity per day, plus the per-day totals and
    /// the split it served. An unsplit query keeps the shape it always had.
    #[tokio::test]
    async fn usage_api_answers_the_day_split() {
        let state = test_state();
        let now = crate::stats::now_ms();
        let old = now - 60 * 86_400_000;
        for (at, user, input) in [(now, "alice", 100u64), (now, "bob", 40), (old, "alice", 700)] {
            state.usage.record(
                at,
                user,
                "none",
                "qwen",
                "b:1",
                crate::usage::Counts {
                    input,
                    cached: input / 2,
                    output: input / 10,
                    requests: 1,
                },
            );
        }
        let base = serve(state).await;
        let c = http();
        let get = |q: &'static str| {
            let c = c.clone();
            let base = base.clone();
            async move {
                let r = c
                    .get(format!("{base}/ui/api/usage?{q}"))
                    .basic_auth("admin", Some("pw"))
                    .send()
                    .await
                    .unwrap();
                let status = r.status();
                let body: serde_json::Value = r.json().await.unwrap();
                (status, body)
            }
        };

        let (status, j) = get("period=all&group=user&by=day").await;
        assert_eq!(status, 200);
        assert_eq!(j["window"]["split"], "day");
        assert_eq!(j["totals"]["input"], 840);
        let rows = j["rows"].as_array().unwrap();
        assert_eq!(rows.len(), 3, "alice on two days plus bob on one");
        assert_eq!(rows[0]["label"], "alice");
        assert_eq!(rows[0]["total"], 770, "the older day first, as a timeline");
        assert!(rows[0]["sub"].is_string(), "every split row names its day");
        assert_eq!(rows[2]["label"], "bob");
        assert_eq!(rows[2]["sub"], rows[1]["sub"], "one day per row keeps its order");

        let days = j["days"].as_array().unwrap();
        assert_eq!(days.len(), 2);
        assert!(days[0].get("sub").is_none(), "a day row needs no second dimension");
        let day_sum: u64 = days.iter().map(|d| d["total"].as_u64().unwrap()).sum();
        let row_sum: u64 = rows.iter().map(|d| d["total"].as_u64().unwrap()).sum();
        assert_eq!(day_sum, row_sum, "the days and the rows are the same money");
        assert_eq!(
            day_sum,
            j["totals"]["total"].as_u64().unwrap(),
            "and both sum to the summary"
        );
        assert_eq!(j["rows_total"], 3);

        // Day grouping split by day is the same answer twice: the page hides the
        // control, and a hand-made query is told no split was served.
        let (status, j) = get("period=all&group=day&by=day").await;
        assert_eq!(status, 200);
        assert!(
            j["window"].get("split").is_none(),
            "the answer carries no second dimension to name"
        );
        assert!(j.get("days").is_none(), "a plain answer has no day list");
        assert!(j.get("rows_total").is_none(), "nor a bound to report");
        assert!(
            j["rows"].as_array().unwrap().iter().all(|r| r.get("sub").is_none()),
            "and no row names a day it did not ask for"
        );

        // A split under a filter answers the filtered money only.
        let (_, j) = get("period=all&group=user&by=day&user=bob").await;
        assert_eq!(j["totals"]["input"], 40);
        assert_eq!(j["rows"].as_array().unwrap().len(), 1);
        assert_eq!(j["days"].as_array().unwrap().len(), 1);

        // No split, no second dimension anywhere in the answer.
        let (_, j) = get("period=all&group=user").await;
        assert!(j["window"].get("split").is_none());
        assert!(j["rows"][0].get("sub").is_none());
        assert!(j.get("days").is_none());
        assert!(j.get("rows_total").is_none());
    }

    /// A `custom` period answers epoch-millisecond `from`/`to` ends, and the
    /// filter params take comma lists — the shared-Filters shape. Old callers
    /// (date strings, single values) are covered by the tests above.
    #[tokio::test]
    async fn usage_answers_millisecond_range_and_list_filters() {
        let state = test_state();
        let now = crate::stats::now_ms();
        let old = now - 60 * 86_400_000; // long since folded into its day
        for (at, user, key, model, input) in [
            // The old row goes first: a later record folds hour buckets out
            // of the window, so it truly lives in its day bucket by the time
            // the queries below run.
            (old, "alice", "none", "qwen", 500),
            (now, "alice", "gen", "qwen", 100u64),
            (now, "bob", "none", "qwen", 40),
            (now, "carol", "none", "llama", 70),
        ] {
            state.usage.record(
                at,
                user,
                key,
                model,
                "b:1",
                crate::usage::Counts { input, cached: 0, output: 10, requests: 1 },
            );
        }
        let base = serve(state).await;
        let c = http();
        let get = |q: String| {
            let c = c.clone();
            let base = base.clone();
            async move {
                let r = c
                    .get(format!("{base}/ui/api/usage?{q}"))
                    .basic_auth("admin", Some("pw"))
                    .send()
                    .await
                    .unwrap();
                let status = r.status();
                let body: serde_json::Value = r.json().await.unwrap();
                (status, body)
            }
        };

        // Two clients plus one model, over an explicit ms span that also
        // reaches the folded old day: only those rows sum, each once.
        let from = old - 3_600_000;
        let to = now + 60_000;
        let (status, j) =
            get(format!("period=custom&from={from}&to={to}&group=user&user=alice,bob&model=qwen")).await;
        assert_eq!(status, 200, "{j}");
        assert_eq!(j["window"]["from_ms"], from, "the ms ends are echoed back");
        assert_eq!(j["window"]["to_ms"], to);
        assert_eq!(j["totals"]["input"], 100 + 40 + 500, "alice and bob on qwen, old day included");
        // The span reaches the folded old day and its own ends cut that day
        // in pieces, so the answer is honest about counting it whole.
        assert_eq!(j["day_partial"], true, "a cut day boundary is flagged");
        let labels: Vec<&str> = j["rows"].as_array().unwrap().iter().map(|r| r["label"].as_str().unwrap()).collect();
        assert!(labels.contains(&"alice") && labels.contains(&"bob"));
        assert!(!labels.contains(&"carol"), "the unlisted client and model stay out");

        // A `name\tkey-label` entry travels percent-encoded and narrows to
        // that one key.
        let (_, j) = get(format!("period=custom&from={from}&to={to}&group=userkey&user=alice%09gen")).await;
        assert_eq!(j["totals"]["input"], 100);
        assert_eq!(j["rows"].as_array().unwrap().len(), 1);
        assert_eq!(j["rows"][0]["label"], "alice:gen");

        // A backwards millisecond range refuses with 400, like a date range.
        let (status, _) = get(format!("period=custom&from={to}&to={from}")).await;
        assert_eq!(status, 400);

        // A period whose day bounds are whole days is never flagged.
        let (_, j) = get("period=all".to_string()).await;
        assert_eq!(j["day_partial"], false, "whole-day bounds count whole anyway");

        // An empty list parameter is the explicit *nothing ticked* scope,
        // exactly as the Overview reads it: it selects no row.
        let (_, j) = get(format!("period=custom&from={from}&to={to}&user=")).await;
        assert_eq!(j["totals"]["input"], 0, "an empty user list matches nothing");
    }

    #[tokio::test]
    async fn capture_off_is_named_instead_of_blaming_the_conversation() {
        let state = test_state_with(crate::convlog::ConvLogger::disabled());
        let base = serve(state).await;
        let c = http();

        let cap: serde_json::Value = c
            .get(format!("{base}/ui/api/capture"))
            .basic_auth("admin", Some("pw"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(cap["log"], false);
        assert!(cap["path"].is_null(), "no path when nothing was opened");

        let r = c
            .get(format!("{base}/ui/api/conv?rid=1"))
            .basic_auth("admin", Some("pw"))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 404);
        let body: serde_json::Value = r.json().await.unwrap();
        assert!(
            body["error"]
                .as_str()
                .unwrap_or_default()
                .contains("capture is off"),
            "an unopenable row blames capture, not the conversation: {body}"
        );
    }

    #[tokio::test]
    async fn conversation_api_serves_one_conversation_and_per_turn_text() {
        let state = test_state();
        record_two_turns(&state);
        let base = serve(state).await;
        let c = http();

        let list: Vec<serde_json::Value> = c
            .get(format!("{base}/ui/api/convs"))
            .basic_auth("admin", Some("pw"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0]["key"], "alice#a3f19c");
        assert_eq!(list[0]["turns"], 2);
        assert_eq!(list[0]["session_label"], "refactor-auth");
        assert_eq!(list[0]["priority"], "high", "the highest level the conversation saw");
        assert_eq!(list[0]["live"], false);

        let conv: serde_json::Value = c
            .get(format!("{base}/ui/api/conv?session=a3f19c&user=alice"))
            .basic_auth("admin", Some("pw"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(conv["v"], crate::convlog::SCHEMA_V);
        assert_eq!(conv["turns"].as_array().unwrap().len(), 2);
        // Turn order is oldest first, and every stage carries its measured time.
        assert_eq!(conv["turns"][0]["rid"], 7);
        assert_eq!(conv["turns"][0]["tl"]["queue"], 1001);
        assert_eq!(conv["turns"][0]["tl"]["dispatch"], 1050);
        assert_eq!(conv["turns"][0]["tl"]["first_token"], 1500);
        assert_eq!(conv["turns"][0]["tl"]["end"], 2000);
        assert_eq!(conv["turns"][1]["tl"]["queue"], 5001);
        assert_eq!(conv["turns"][1]["msgs"][0]["name"], "read_file");
        // The index carries sizes, never text — the viewer fetches per turn.
        assert!(conv["turns"][0].get("content").is_none());
        assert_eq!(conv["turns"][0]["req"]["chars"], 45);

        // Reload re-reads by the key the viewer already holds: `#` is part of the
        // key, so it must survive the query string (it does not — it separates a
        // fragment — hence percent-encoded, as the client encodes it).
        let by_key: serde_json::Value = c
            .get(format!("{base}/ui/api/conv?key=alice%23a3f19c"))
            .basic_auth("admin", Some("pw"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(by_key["key"], "alice#a3f19c");
        assert_eq!(by_key["turns"].as_array().unwrap().len(), 2);
        assert_eq!(
            c.get(format!("{base}/ui/api/conv?key=alice%23nope"))
                .basic_auth("admin", Some("pw"))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::NOT_FOUND
        );

        // Per-turn text, by rid, both directions.
        let out: serde_json::Value = c
            .get(format!("{base}/ui/api/conv/content?rid=7&dir=out"))
            .basic_auth("admin", Some("pw"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(out["content"], "hello back");
        let req: serde_json::Value = c
            .get(format!("{base}/ui/api/conv/content?session=a3f19c&dir=in"))
            .basic_auth("admin", Some("pw"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(req["content"].as_str().unwrap().starts_with("{\"messages\""));

        // Many turns' text in one call, in turn order; a turn without text is nulls.
        let get = |q: &str| c.get(format!("{base}/ui/api/conv/contents?{q}")).basic_auth("admin", Some("pw")).send();
        let all: serde_json::Value = get("key=alice%23a3f19c").await.unwrap().json().await.unwrap();
        let turns = all["turns"].as_array().unwrap();
        assert_eq!(turns.len(), 2);
        assert_eq!((turns[0]["rid"].as_u64(), turns[0]["resp"].as_str()), (Some(7), Some("hello back")));
        assert!(turns[0]["req"].as_str().unwrap().starts_with("{\"messages\""));
        assert!(turns[1]["resp"].is_null());
        let one: serde_json::Value = get("key=alice%23a3f19c&rids=8").await.unwrap().json().await.unwrap();
        assert_eq!(one["turns"].as_array().unwrap().len(), 1);
        assert_eq!(one["turns"][0]["rid"], 8);
        assert_eq!(get("key=alice%23a3f19c&rids=x").await.unwrap().status(), StatusCode::BAD_REQUEST);
        assert_eq!(get("key=alice%23nope").await.unwrap().status(), StatusCode::NOT_FOUND);

        // Unknown conversation and a turn without text are 404, not empty 200s.
        assert_eq!(
            c.get(format!("{base}/ui/api/conv?session=deadbe"))
                .basic_auth("admin", Some("pw"))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            c.get(format!("{base}/ui/api/conv/content?rid=8&dir=out"))
                .basic_auth("admin", Some("pw"))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::NOT_FOUND
        );
    }

    /// The Logs page's file-backed tail: journal records below the live ring
    /// so a restart opens with history, the requests the ring still holds are
    /// not listed twice, and restored rows announce themselves as history.
    #[tokio::test]
    async fn logs_page_serves_journal_history_under_the_ring() {
        let state = test_state();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        state.log_event(LogEvent {
            at: std::time::UNIX_EPOCH + std::time::Duration::from_millis(now),
            dir: "IN",
            user: "alice".into(),
            model: Some("qwen".into()),
            backend: None,
            info: "POST /v1/chat/completions body=20B".into(),
            content: None,
            rid: Some(3),
            session: Some("a3f19c".into()),
            redacted: false,
        });
        let rec = |at_ms: u64, rid: Option<u64>, outcome: &'static str| crate::stats::Finished {
            at_ms,
            tenant: "dm".into(),
            key: "main".into(),
            model: "qwen".into(),
            backend: Some("gpu1".into()),
            outcome,
            session: Some("c342d9".into()),
            session_label: Some("nightly".into()),
            priority: "normal",
            rid,
            tools: vec![],
            queue_wait: Some(1.0),
            stage: Default::default(),
            timing: Default::default(),
            session_key: None,
            kind: None,
            link: None,
        };
        state.stats.record(rec(now - 60_000, Some(41), "ok")); // restored history
        state.stats.record(rec(now, Some(3), "ok")); // the live round, not yet evicted
        let base = serve(state).await;
        let page: serde_json::Value = http()
            .get(format!("{base}/ui/api/logs?limit=50"))
            .basic_auth("admin", Some("pw"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let list = page["events"].as_array().unwrap();
        assert_eq!(list.len(), 2, "the live event and one restored row: {list:?}");
        assert_eq!(list[0]["dir"], "IN");
        assert!(list[0]["hist"].is_null(), "ring rows are not marked history");
        assert_eq!(list[1]["hist"], true);
        assert_eq!(list[1]["rid"], 41, "restored rows keep their rid (unique across boots)");
        assert_eq!(list[1]["session"], "c342d9");
        assert_eq!(list[1]["session_label"], "nightly");
        assert_eq!(list[1]["info"], "ok", "the outcome is the compact segment");
        assert_eq!(
            list[1]["has_content"], false,
            "the journal remembers rid 41, but no conversation in the chain can open it: \
             the row is inert history, not a click that 404s"
        );
    }

    /// The window is the window: `/api/logs?since=` returns EVERY journalled
    /// row in it — the old 300-event default and 1000-cap collapsed a 48 h
    /// window to its newest few conversations, which is the bug this
    /// endpoint's shape was built to kill.
    #[tokio::test]
    async fn logs_since_returns_the_whole_window_not_a_count() {
        let state = test_state();
        let now = crate::stats::now_ms();
        let rec = |at_ms: u64, rid: u64| crate::stats::Finished {
            at_ms,
            tenant: "dm".into(),
            key: "main".into(),
            model: "qwen".into(),
            backend: Some("gpu1".into()),
            outcome: "ok",
            session: Some(format!("s{rid}")),
            session_label: None,
            priority: "normal",
            rid: Some(rid),
            tools: vec![],
            queue_wait: Some(1.0),
            stage: Default::default(),
            timing: Default::default(),
            session_key: None,
            kind: None,
            link: None,
        };
        // 1200 finished requests in one 20-minute burst: both the default
        // answer (300) and the retired MAX_LOG_LIMIT (1000) would truncate it.
        for i in 0..1_200u64 {
            state.stats.record(rec(now - 20 * 60_000 + i * 500, 100 + i));
        }
        let base = serve(state).await;
        let c = http();
        let page: serde_json::Value = c
            .get(format!("{base}/ui/api/logs?since={}", now - 48 * 3_600_000))
            .basic_auth("admin", Some("pw"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let events = page["events"].as_array().unwrap();
        assert_eq!(events.len(), 1_200, "the 48 h window holds every journalled row");
        assert_eq!(page["truncated"], false, "a served window is not a truncated one");
        assert_eq!(page["oldest_ms"].as_u64().unwrap(), now - 20 * 60_000);
        // A narrow since really cuts: asking for the last minute alone
        // returns none of them.
        let narrow: serde_json::Value = c
            .get(format!("{base}/ui/api/logs?since={}", now - 60_000))
            .basic_auth("admin", Some("pw"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(narrow["events"].as_array().unwrap().is_empty());
    }

    /// The 1 s Logs poll has to be free while nothing happens: the endpoint
    /// hands out a change-tag and answers it with a bodyless 304 until the
    /// window actually changes.
    #[tokio::test]
    async fn logs_etag_answers_304_while_the_window_is_unchanged() {
        let state = test_state();
        let ev = |info: &'static str| LogEvent {
            at: std::time::SystemTime::now(),
            dir: "IN",
            user: "u".into(),
            model: None,
            backend: None,
            info: info.into(),
            content: None,
            rid: None,
            session: None,
            redacted: false,
        };
        state.log_event(ev("e1"));
        let base = serve(state.clone()).await;
        let c = http();
        let res = c
            .get(format!("{base}/ui/api/logs?since=0"))
            .basic_auth("admin", Some("pw"))
            .send()
            .await
            .unwrap();
        let tag = res
            .headers()
            .get(header::ETAG)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        assert!(tag.len() > 8, "a change-tag is handed out: {tag}");
        let res = c
            .get(format!("{base}/ui/api/logs?since=0"))
            .basic_auth("admin", Some("pw"))
            .header(header::IF_NONE_MATCH, &tag)
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(res.text().await.unwrap(), "", "304 carries no body");
        // A new event changes the tag: the cached list is stale again.
        state.log_event(ev("e2"));
        let res = c
            .get(format!("{base}/ui/api/logs?since=0"))
            .basic_auth("admin", Some("pw"))
            .header(header::IF_NONE_MATCH, &tag)
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_ne!(
            res.headers().get(header::ETAG).unwrap().to_str().unwrap(),
            tag,
            "a changed window carries a new tag"
        );
    }

    /// The poll that matters: the Logs page asks for its window every second,
    /// and each ask starts a second later than the last. Sliding `since` must
    /// not count as a change — if it did, the 304 path existed only in tests
    /// and a 48 h window was re-sent whole once a second in production.
    #[tokio::test]
    async fn logs_etag_survives_the_window_sliding_forward() {
        let state = test_state();
        let ev = LogEvent {
            at: std::time::SystemTime::now(),
            dir: "IN",
            user: "u".into(),
            model: None,
            backend: None,
            info: "e1".into(),
            content: None,
            rid: None,
            session: None,
            redacted: false,
        };
        state.log_event(ev);
        let base = serve(state.clone()).await;
        let c = http();
        let first = c
            .get(format!("{base}/ui/api/logs?since=1000&win=86400000"))
            .basic_auth("admin", Some("pw"))
            .send()
            .await
            .unwrap();
        let tag = first
            .headers()
            .get(header::ETAG)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        drop(first);
        // One second later, same width, nothing new: the answer is "nothing".
        let again = c
            .get(format!("{base}/ui/api/logs?since=1001&win=86400000"))
            .basic_auth("admin", Some("pw"))
            .header(header::IF_NONE_MATCH, &tag)
            .send()
            .await
            .unwrap();
        assert_eq!(
            again.status(),
            StatusCode::NOT_MODIFIED,
            "a poll one second later must not re-fetch the window"
        );
        // A different width is a different question, unchanged data or not.
        let wider = c
            .get(format!("{base}/ui/api/logs?since=1&win=90000000"))
            .basic_auth("admin", Some("pw"))
            .header(header::IF_NONE_MATCH, &tag)
            .send()
            .await
            .unwrap();
        assert_eq!(wider.status(), StatusCode::OK, "48 h is not 25 h");
    }


    /// The audit slot of the change-tag is the only route a flagged request has
    /// to an operator whose window has otherwise stopped moving: the verdict
    /// arrives after the row was served, from a background job, and if it does
    /// not change the answer, the flag is invisible until something else moves.
    #[tokio::test]
    async fn logs_etag_notices_a_verdict_that_landed_after_the_row() {
        let state = test_state();
        let ev = LogEvent {
            at: std::time::SystemTime::now(),
            dir: "IN",
            user: "u".into(),
            model: None,
            backend: None,
            info: "e1".into(),
            content: None,
            rid: Some(7),
            session: None,
            redacted: false,
        };
        state.log_event(ev);
        let base = serve(state.clone()).await;
        let c = http();
        let first = c
            .get(format!("{base}/ui/api/logs?since=0"))
            .basic_auth("admin", Some("pw"))
            .send()
            .await
            .unwrap();
        let tag = first
            .headers()
            .get(header::ETAG)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        drop(first);
        state.audit.remember(
            7,
            &[crate::audit::Flag {
                kind: crate::audit::Kind::Injection,
                src: crate::audit::Src::User,
                by: "rule:test".into(),
                prob: None,
                category: None,
                detail: None,
                excerpt: None,
                bad: true,
            }],
        );
        let after = c
            .get(format!("{base}/ui/api/logs?since=0"))
            .basic_auth("admin", Some("pw"))
            .header(header::IF_NONE_MATCH, &tag)
            .send()
            .await
            .unwrap();
        assert_eq!(
            after.status(),
            StatusCode::OK,
            "a verdict that lands late must not hide behind a 304"
        );
    }

    /// A journalled row the conversation chain cannot open renders as inert
    /// history (has_content false), and the 404 left for the race names
    /// retention and the knob that fixes it — the operator's complaint was
    /// rows the list showed and the viewer refused to open.
    #[tokio::test]
    async fn journalled_rows_only_offer_the_log_they_can_open() {
        let state = test_state();
        record_two_turns(&state); // rids 7 and 8 sit in the conversation log
        let now = crate::stats::now_ms();
        let rec = |at_ms: u64, rid: Option<u64>| crate::stats::Finished {
            at_ms,
            tenant: "alice".into(),
            key: "main".into(),
            model: "qwen".into(),
            backend: Some("gpu1".into()),
            outcome: "ok",
            session: Some("a3f19c".into()),
            session_label: None,
            priority: "normal",
            rid,
            tools: vec![],
            queue_wait: Some(1.0),
            stage: Default::default(),
            timing: Default::default(),
            session_key: None,
            kind: None,
            link: None,
        };
        state.stats.record(rec(now - 60_000, Some(7))); // the chain resolves it
        state.stats.record(rec(now - 59_000, Some(41))); // its conversation is gone
        let base = serve(state.clone()).await;
        let c = http();
        let page: serde_json::Value = c
            .get(format!("{base}/ui/api/logs?since=0"))
            .basic_auth("admin", Some("pw"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let events = page["events"].as_array().unwrap();
        let by_rid = |rid: u64| {
            events
                .iter()
                .find(|e| e["rid"] == serde_json::json!(rid))
                .unwrap_or_else(|| panic!("rid {rid} in {events:?}"))
        };
        assert_eq!(by_rid(7)["has_content"], true, "a resolvable row is a clickable row");
        assert_eq!(by_rid(41)["has_content"], false, "an aged-out row is inert history");
        assert!(page["chain_start_ms"].is_number(), "the answer states the chain reach");
        assert!(page["indexing"].is_boolean());
        // The bare "no such conversation" 404 is gone: let the (empty-file)
        // boot scan settle so the indexing answer cannot precede, then ask
        // for a conversation that is really not there.
        for _ in 0..100 {
            if !state.convlog.indexing() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(!state.convlog.indexing(), "the boot scan finished");
        let r = c
            .get(format!("{base}/ui/api/conv?rid=999"))
            .basic_auth("admin", Some("pw"))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
        let err: serde_json::Value = r.json().await.unwrap();
        let msg = err["error"].as_str().unwrap_or_default();
        assert!(msg.contains("request_log_max_total_bytes"), "the 404 names the knob: {msg}");
    }

    /// A restart keeps its promises: after the writer has flushed and a
    /// FRESH logger (the stand-in for a fresh process) opens the same file,
    /// `conv?rid=` and `conv?key=` still resolve — cold, from the retained
    /// files only. A link copied before the restart still opens its log.
    #[tokio::test]
    async fn conv_endpoints_resolve_history_in_a_fresh_process() {
        let dir = std::env::temp_dir()
            .join(format!("omq-web-cold-{}-{}", std::process::id(), crate::tenants::random_hex(6)));
        let path = dir.join("requests.jsonl").to_string_lossy().into_owned();
        // A line has reached a conversation file under `sessions/`.
        let flushed = || {
            std::fs::read_dir(dir.join("sessions"))
                .into_iter()
                .flatten()
                .flatten()
                .filter_map(|d| std::fs::read_dir(d.path()).ok())
                .flatten()
                .flatten()
                .any(|f| f.metadata().is_ok_and(|m| m.len() > 0))
        };
        {
            // Boot 1: record a conversation, let the writer flush it (a short
            // idle interval so the line reaches the file), then let go.
            let logger = crate::convlog::ConvLogger::start(
                path.clone(),
                crate::convlog::Retention::default(),
                std::time::Duration::from_millis(20),
            )
            .unwrap()
            .0;
            let state = test_state_with(logger);
            record_two_turns(&state);
            for _ in 0..50 {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                if flushed() {
                    break;
                }
            }
            assert!(flushed(), "the line flushed");
        }
        // Boot 2: a fresh logger over the same file — the only knowledge left
        // is what the retained files hold.
        let logger =
            crate::convlog::ConvLogger::start(
                path.clone(),
                crate::convlog::Retention::default(),
                std::time::Duration::from_secs(3600),
            )
                .unwrap()
                .0;
        let state = test_state_with(logger);
        let base = serve(state).await;
        let c = http();
        for q in ["conv?rid=7", "conv?key=alice%23a3f19c"] {
            let res = c
                .get(format!("{base}/ui/api/{q}"))
                .basic_auth("admin", Some("pw"))
                .send()
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::OK, "{q} resolves cold");
            let conv: serde_json::Value = res.json().await.unwrap();
            assert_eq!(conv["key"], "alice#a3f19c", "{q}");
            assert_eq!(conv["turns"].as_array().unwrap().len(), 2, "{q}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The export hands out the whole conversation in one record, and the
    /// delete takes it out of the log — only with the UI header, like every
    /// other change — after which both answer 404.
    #[tokio::test]
    async fn conv_export_and_delete() {
        let state = test_state_with(test_convlog());
        record_two_turns(&state);
        let base = serve(state).await;
        let c = http();
        let url = |p: &str| format!("{base}/ui/api/{p}?key=alice%23a3f19c");
        let res = c.get(url("conv/export")).basic_auth("admin", Some("pw")).send().await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let conv: serde_json::Value = res.json().await.unwrap();
        let turns = conv["turns"].as_array().unwrap();
        assert_eq!(turns.len(), 2);
        assert!(turns.iter().any(|t| t["content"]["req"].is_string()), "requests come whole: {conv}");
        let res = c.delete(url("conv")).basic_auth("admin", Some("pw")).send().await.unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN, "a delete needs the UI header");
        let res = c
            .delete(url("conv"))
            .basic_auth("admin", Some("pw"))
            .header("X-Llmherd-UI", "1")
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        for p in ["conv", "conv/export"] {
            let res = c.get(url(p)).basic_auth("admin", Some("pw")).send().await.unwrap();
            assert_eq!(res.status(), StatusCode::NOT_FOUND, "{p} after delete");
        }
        let res = c
            .delete(url("conv"))
            .basic_auth("admin", Some("pw"))
            .header("X-Llmherd-UI", "1")
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::NOT_FOUND, "deleting twice is a 404");
    }

    #[tokio::test]
    async fn reviews_are_sent_followed_cancelled_and_deleted() {
        let state = test_state_with(test_convlog());
        record_two_turns(&state);
        let base = serve(state.clone()).await;
        let c = http();
        let api = |p: &str| format!("{base}/ui/api/{p}");
        let send = |req: reqwest::RequestBuilder| req.basic_auth("admin", Some("pw")).header("X-Llmherd-UI", "1");

        // No model anywhere: refused with the reason, nothing queued.
        let res = send(c.post(api("reviews")).json(&json!({ "key": "alice#a3f19c" }))).send().await.unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        state.review.apply(crate::config::ReviewSettings { model: "qwen3:32b".into(), ..Default::default() });

        let res = send(c.post(api("reviews")).json(&json!({ "key": "nobody#000000" }))).send().await.unwrap();
        assert_eq!(res.status(), StatusCode::NOT_FOUND);

        // The default prompt and model; the whole conversation as it is now.
        let res = send(c.post(api("reviews")).json(&json!({ "key": "alice#a3f19c" }))).send().await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let job: serde_json::Value = res.json().await.unwrap();
        assert_eq!(job["status"], "queued");
        assert_eq!(job["model"], "qwen3:32b");
        assert_eq!(job["prompt_id"], "default");
        assert_eq!((job["rid_from"].as_u64(), job["rid_to"].as_u64()), (Some(7), Some(8)));
        let id = job["id"].as_str().unwrap().to_string();

        // An override is kept verbatim and named as edited; a model override wins.
        let res = send(c.post(api("reviews")).json(&json!({
            "key": "alice#a3f19c", "prompt": "Only count the tool calls.", "model": "llama3:8b"
        })))
        .send()
        .await
        .unwrap();
        let custom: serde_json::Value = res.json().await.unwrap();
        assert_eq!(custom["custom"], true);
        assert_eq!(custom["model"], "llama3:8b");
        let full: serde_json::Value = c
            .get(api(&format!("reviews/{}", custom["id"].as_str().unwrap())))
            .basic_auth("admin", Some("pw"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(full["prompt_text"], "Only count the tool calls.");

        let list: serde_json::Value = c
            .get(api("reviews?conv=alice%23a3f19c"))
            .basic_auth("admin", Some("pw"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let rows = list["reviews"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows[0].get("prompt_text").is_none(), "the list leaves the long texts out");

        let res = send(c.post(api(&format!("reviews/{id}/retry")))).send().await.unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST, "a queued review cannot be re-run");
        let res = send(c.post(api(&format!("reviews/{id}/cancel")))).send().await.unwrap();
        let cancelled: serde_json::Value = res.json().await.unwrap();
        assert_eq!(cancelled["status"], "cancelled");
        let res = send(c.post(api(&format!("reviews/{id}/retry")))).send().await.unwrap();
        let again: serde_json::Value = res.json().await.unwrap();
        assert_eq!((again["status"].as_str(), again["id"].as_str()), (Some("queued"), Some(id.as_str())));

        let res = c.delete(api(&format!("reviews/{id}"))).basic_auth("admin", Some("pw")).send().await.unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN, "a delete needs the UI header");
        let res = send(c.delete(api(&format!("reviews/{id}")))).send().await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let res = c.get(api(&format!("reviews/{id}"))).basic_auth("admin", Some("pw")).send().await.unwrap();
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
    }

    /// The worker end to end against a mock backend: it waits out the quiet
    /// window, runs without taking a user slot, keeps the answer, and waits
    /// again after a user shows up.
    /// The rule API is the rule store's front door: create, validate, change,
    /// delete — and the sweep turns a matching finished conversation into one
    /// automatic review, once, after its cooldown.
    #[tokio::test]
    async fn auto_review_rules_are_managed_and_the_sweep_uses_them() {
        let state = test_state_with(test_convlog());
        record_fresh(&state, "alice#fresh", "alice");
        state
            .review
            .apply(crate::config::ReviewSettings { model: "qwen3:32b".into(), ..Default::default() });
        let base = serve(state.clone()).await;
        let c = http();
        let api = |p: &str| format!("{base}/ui/api/{p}");
        let send = |req: reqwest::RequestBuilder| req.basic_auth("admin", Some("pw")).header("X-Llmherd-UI", "1");

        let res = send(c.get(api("review-rules"))).send().await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(res.json::<serde_json::Value>().await.unwrap()["rules"].as_array().unwrap().len(), 0);
        let res = c.get(api("review-rules")).send().await.unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED, "rules are admin-facing like the rest");

        let res = send(
            c.put(api("review-rules")).json(&json!({
                "name": "Alice nightly", "tenant": "alice", "prompt_id": "default", "cooldown_mins": 5
            })),
        )
        .send()
        .await
        .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let id = res.json::<serde_json::Value>().await.unwrap()["saved"].as_str().unwrap().to_string();
        assert_eq!(id, "alice-nightly");

        let res = send(c.put(api("review-rules")).json(&json!({ "name": "too wide", "batch": 11 }))).send().await.unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        let res = send(c.put(api("review-rules")).json(&json!({ "name": "gone prompt", "prompt_id": "nope" }))).send().await.unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST, "a rule must point at a prompt that exists");

        // The conversation was just recorded, so the sweep leaves it in its
        // cooldown; moving the clock past the cooldown sends exactly one
        // automatic review, and the next sweep claims the conversation no more.
        crate::review::auto::sweep_now(&state, crate::tenants::now_ms());
        assert!(state.review.list(None).is_empty(), "no review before the cooldown has passed");
        crate::review::auto::sweep_now(&state, crate::tenants::now_ms() + 6 * 60 * 1000);
        let jobs = state.review.list(None);
        assert_eq!(jobs.len(), 1, "only the fresh conversation is inside the lookback");
        assert_eq!(jobs[0]["auto"], true);
        assert_eq!(jobs[0]["rule_id"], id.as_str());
        assert_eq!(jobs[0]["conv_key"], "alice#fresh");
        assert_eq!(jobs[0]["model"], "qwen3:32b", "the rule without a model uses the Settings default");
        crate::review::auto::sweep_now(&state, crate::tenants::now_ms() + 7 * 60 * 1000);
        assert_eq!(state.review.list(None).len(), 1, "a rule reviews a conversation once");

        let res = send(c.delete(api(&format!("review-rules/{id}")))).send().await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert!(res.json::<serde_json::Value>().await.unwrap()["rules"].as_array().unwrap().is_empty());
    }

    /// A batch rule reviews the conversations due for it together, in one
    /// job — the window closes the batch when it never fills up.
    #[tokio::test]
    async fn a_batch_rule_sends_one_review_over_several_conversations() {
        let state = test_state_with(test_convlog());
        record_fresh(&state, "alice#b1", "alice");
        record_fresh(&state, "alice#b2", "alice");
        state
            .review
            .apply(crate::config::ReviewSettings { model: "m".into(), ..Default::default() });
        state.review.upsert_rule(rule("digest", |r| { r.tenant = "alice".into(); r.batch = 3; })).unwrap();
        let now = crate::tenants::now_ms();
        crate::review::auto::sweep_now(&state, now + 6 * 60 * 1000);
        assert!(state.review.list(None).is_empty(), "the batch still waits for its third company");
        crate::review::auto::sweep_now(&state, now + 11 * 60 * 1000);
        let jobs = state.review.list(None);
        assert_eq!(jobs.len(), 1, "the window sends both together");
        let keys: Vec<&str> = jobs[0]["parts"].as_array().unwrap().iter().map(|p| p["key"].as_str().unwrap()).collect();
        assert!(keys.contains(&"alice#b1") && keys.contains(&"alice#b2"), "both conversations are inside the one job");
        assert_eq!(jobs[0]["turns"], 2, "the job counts the turns of every part");
        assert_eq!(jobs[0]["auto"], true);
    }

    /// A rule created after a busy day digests its backlog a capped bite per
    /// sweep — the queue is never buried in one minute.
    #[tokio::test]
    async fn a_new_rule_digests_its_backlog_in_capped_sweeps() {
        let state = test_state_with(test_convlog());
        for i in 0..12 {
            record_fresh(&state, &format!("flood#f{i}"), "flood");
        }
        state
            .review
            .apply(crate::config::ReviewSettings { model: "m".into(), ..Default::default() });
        state.review.upsert_rule(rule("flood", |r| { r.tenant = "flood".into(); })).unwrap();
        let now = crate::tenants::now_ms();
        crate::review::auto::sweep_now(&state, now + 6 * 60 * 1000);
        assert_eq!(state.review.list(None).len(), crate::review::auto::MAX_SENDS_PER_SWEEP);
        crate::review::auto::sweep_now(&state, now + 7 * 60 * 1000);
        assert_eq!(state.review.list(None).len(), 12, "the next sweep sends the rest");
        crate::review::auto::sweep_now(&state, now + 8 * 60 * 1000);
        assert_eq!(state.review.list(None).len(), 12, "and a conversation is never reviewed twice");
    }

    /// Re-running an automatic review sends a new job that still carries the
    /// rule, even after the rule itself is gone — the stored prompt takes over.
    #[tokio::test]
    async fn re_running_an_auto_review_keeps_the_rule() {
        let state = test_state_with(test_convlog());
        record_two_turns(&state);
        state
            .review
            .apply(crate::config::ReviewSettings { model: "m".into(), ..Default::default() });
        let dir = std::env::temp_dir().join(format!("omq-retry-{}", crate::tenants::random_hex(6)));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("777-1.json"),
            json!({
                "id": "777-1", "conv_key": "alice#a3f19c", "user": "alice",
                "rid_from": 7, "rid_to": 8, "turns": 2,
                "prompt_name": "Default review", "prompt_text": "t", "custom": false,
                "model": "m", "status": "done", "created_ms": 1,
                "auto": true, "rule_id": "ghost-rule", "rule_name": "Ghost",
                "attention": true, "attention_note": "x"
            })
            .to_string(),
        )
        .unwrap();
        state.review.attach(Some(dir.clone()), None, None);
        let base = serve(state.clone()).await;
        let c = http();
        let res = c
            .post(format!("{base}/ui/api/reviews/777-1/retry"))
            .basic_auth("admin", Some("pw"))
            .header("X-Llmherd-UI", "1")
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let job: serde_json::Value = res.json().await.unwrap();
        assert_eq!(job["auto"], true);
        assert_eq!(job["rule_id"], "ghost-rule", "the re-run is still an automatic review of its rule");
        assert_eq!(job["conv_key"], "alice#a3f19c");
        assert_eq!(job["prompt_text"], "t", "with the prompt the review stored");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_review_runs_only_on_a_quiet_backend_and_never_takes_a_user_slot() {
        let seen: Arc<std::sync::Mutex<Vec<serde_json::Value>>> = Arc::default();
        let mock = {
            let seen = seen.clone();
            Router::new().route(
                "/api/chat",
                post(move |Json(body): Json<serde_json::Value>| {
                    let seen = seen.clone();
                    async move {
                        seen.lock().unwrap().push(body);
                        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
                        Json(json!({
                            "message": { "role": "assistant", "content": "## Verdict\nsuccess" },
                            "prompt_eval_count": 120, "eval_count": 4, "done": true
                        }))
                    }
                }),
            )
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mock_url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock).await;
        });
        let state = Arc::new(AppState::new(
            vec![(mock_url, None)],
            5,
            86400,
            1,
            1,
            std::env::temp_dir().join("omq-review-worker.yaml").to_string_lossy().into_owned(),
            Vec::new(),
            test_convlog(),
            65_536,
            512 * 1024 * 1024,
        ));
        record_two_turns(&state);
        {
            let mut b = state.backends.lock_or_recover();
            b[0].available_models = Arc::new(["qwen3:32b".to_string()].into_iter().collect());
            b[0].last_user_ms = crate::tenants::now_ms(); // a user was just here
        }
        let cfg = crate::config::ReviewSettings { model: "qwen3:32b".into(), quiet_secs: 1, ..Default::default() };
        state.review.apply(cfg.clone());
        crate::review::start(&state);
        let req = |key| crate::review::Request { key, prompt_id: None, prompt: None, model: None, run_now: false };
        let job = state.review.submit(&state, req("alice#a3f19c")).unwrap();

        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let j = state.review.get(&job.id).unwrap();
        assert_eq!(j.status, crate::review::Status::Queued);
        assert!(j.wait_reason.as_deref().unwrap_or("").contains("quiet"), "{:?}", j.wait_reason);

        // Quiet now: a nudge starts it.
        tokio::time::sleep(std::time::Duration::from_millis(1000)).await;
        state.review.apply(cfg.clone());
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        assert_eq!(state.review.get(&job.id).unwrap().status, crate::review::Status::Running);
        {
            let b = state.backends.lock_or_recover();
            assert!(b[0].review_running);
            assert_eq!(b[0].active_requests, 0, "a review never takes a user's slot");
        }

        let mut done = None;
        for _ in 0..40 {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            let j = state.review.get(&job.id).unwrap();
            if j.status == crate::review::Status::Done {
                done = Some(j);
                break;
            }
        }
        let done = done.expect("the review finishes");
        assert_eq!(done.result.as_deref(), Some("## Verdict\nsuccess"));
        assert_eq!((done.prompt_tokens, done.completion_tokens), (Some(120), Some(4)));
        assert!(!state.backends.lock_or_recover()[0].review_running);
        let body = seen.lock().unwrap()[0].clone();
        assert_eq!(body["stream"], false);
        assert_eq!(body["messages"][0]["role"], "system");
        let user = body["messages"][1]["content"].as_str().unwrap();
        assert!(user.contains("=== Turn 1") && user.contains("hello back"), "{user}");

        // A user request touches the backend: the next review waits again.
        state.backends.lock_or_recover()[0].last_user_ms = crate::tenants::now_ms();
        let next = state.review.submit(&state, req("alice#a3f19c")).unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert_eq!(state.review.get(&next.id).unwrap().status, crate::review::Status::Queued);
        assert_eq!(seen.lock().unwrap().len(), 1);

        // Run now: it starts at once, though the backend is not quiet.
        state.review.run_now(&next.id).unwrap();
        let mut ran = false;
        for _ in 0..40 {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            if state.review.get(&next.id).unwrap().status != crate::review::Status::Queued {
                ran = true;
                break;
            }
        }
        assert!(ran, "run now starts a review on a backend that is not quiet");
        assert!(state.review.run_now(&next.id).is_err(), "only a queued review can be started");
    }

    #[tokio::test]
    async fn the_prompt_library_is_edited_and_keeps_one_prompt() {
        let state = test_state_with(test_convlog());
        let base = serve(state).await;
        let c = http();
        let api = |p: &str| format!("{base}/ui/api/{p}");
        let send = |req: reqwest::RequestBuilder| req.basic_auth("admin", Some("pw")).header("X-Llmherd-UI", "1");

        let lib: serde_json::Value =
            c.get(api("review-prompts")).basic_auth("admin", Some("pw")).send().await.unwrap().json().await.unwrap();
        assert_eq!(lib["default"], "default");
        assert_eq!(lib["prompts"].as_array().unwrap().len(), 1);

        let res = send(c.put(api("review-prompts")).json(&json!({ "name": "", "text": "x" }))).send().await.unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        let res = send(c.put(api("review-prompts")).json(&json!({
            "name": "Tool use", "text": "Judge the tool calls.", "default": true
        })))
        .send()
        .await
        .unwrap();
        let lib: serde_json::Value = res.json().await.unwrap();
        assert_eq!((lib["saved"].as_str(), lib["default"].as_str()), (Some("tool-use"), Some("tool-use")));

        let res = send(c.put(api("review-prompts")).json(&json!({
            "id": "tool-use", "name": "Tool use", "text": "Judge every tool call."
        })))
        .send()
        .await
        .unwrap();
        let lib: serde_json::Value = res.json().await.unwrap();
        assert_eq!(lib["prompts"][1]["text"], "Judge every tool call.");

        let res = send(c.delete(api("review-prompts/default"))).send().await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let res = send(c.delete(api("review-prompts/tool-use"))).send().await.unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST, "the last prompt stays");
    }

    async fn serve(state: Arc<AppState>) -> String {
        let app = router(WebAuth::plain("admin", "pw")).with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        base
    }

    fn http() -> reqwest::Client {
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap()
    }

    #[tokio::test]
    async fn sign_in_flow() {
        let base = serve(test_state()).await;
        let c = http();
        let post_json = |path: &str, body: serde_json::Value, cookie: Option<&str>| {
            let mut r = c
                .post(format!("{base}/ui/api/{path}"))
                .header("X-Llmherd-UI", "1")
                .json(&body);
            if let Some(ck) = cookie {
                r = r.header(header::COOKIE, ck);
            }
            r.send()
        };

        // Pages redirect to the sign-in form; API calls get a bare 401 (no
        // `WWW-Authenticate`, so browsers show no credentials dialog).
        let res = c.get(format!("{base}/ui/")).send().await.unwrap();
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        assert_eq!(res.headers()[header::LOCATION], "/ui/login?next=%2Fui%2F");
        let res = c.get(format!("{base}/ui/api/state")).send().await.unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
        assert!(res.headers().get(header::WWW_AUTHENTICATE).is_none());

        // The sign-in page and its assets are public, with security headers.
        let res = c.get(format!("{base}/ui/login")).send().await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert!(res.headers().get(header::CONTENT_SECURITY_POLICY).is_some());
        assert!(res.text().await.unwrap().contains("Sign in"));
        for asset in
            ["login.js", "app.css", "primer.css", "icons.js", "favicon.png", "apple-touch-icon.png",
             "logo.png"]
        {
            let res = c.get(format!("{base}/ui/{asset}")).send().await.unwrap();
            assert_eq!(res.status(), StatusCode::OK, "{asset}");
        }

        // Wrong password, then the right one: a session cookie.
        let res = post_json(
            "login",
            json!({"username": "admin", "password": "nope"}),
            None,
        )
        .await
        .unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
        let res = post_json(
            "login",
            json!({"username": "admin", "password": "pw"}),
            None,
        )
        .await
        .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let set = res.headers()[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .to_string();
        assert!(
            set.contains("HttpOnly") && set.contains("SameSite=Strict") && set.contains("Path=/ui")
        );
        assert!(!set.contains("Secure"), "plain http: no Secure flag");
        let cookie = set.split(';').next().unwrap().to_string();

        let res = c
            .get(format!("{base}/ui/"))
            .header(header::COOKIE, &cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let me: serde_json::Value = c
            .get(format!("{base}/ui/api/me"))
            .header(header::COOKIE, &cookie)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(me["user"], "admin");

        // Login also needs the UI header (no cross-site sign-in).
        let res = c
            .post(format!("{base}/ui/api/login"))
            .json(&json!({"username": "admin", "password": "pw"}))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
        // The pre-rename header name still counts (a tab opened before the upgrade).
        let res = c
            .post(format!("{base}/ui/api/login"))
            .header("X-OllamaMQ-UI", "1")
            .json(&json!({"username": "admin", "password": "pw"}))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);

        // Signing out ends the session.
        let res = post_json("logout", json!({}), Some(&cookie)).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let res = c
            .get(format!("{base}/ui/api/state"))
            .header(header::COOKIE, &cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);

        // Scripts can still use basic auth with the same credentials.
        let res = c
            .get(format!("{base}/ui/api/state"))
            .basic_auth("admin", Some("pw"))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let v: serde_json::Value = res.json().await.unwrap();
        assert_eq!(v["backends"][0]["url"], "http://127.0.0.1:9");
    }

    #[tokio::test]
    async fn sign_in_is_rate_limited() {
        let base = serve(test_state()).await;
        let c = http();
        let try_login = |pw: &'static str| {
            c.post(format!("{base}/ui/api/login"))
                .header("X-Llmherd-UI", "1")
                .json(&json!({"username": "admin", "password": pw}))
                .send()
        };
        for _ in 0..10 {
            assert_eq!(
                try_login("bad").await.unwrap().status(),
                StatusCode::UNAUTHORIZED
            );
        }
        // Locked: even the right password is refused for now.
        assert_eq!(
            try_login("pw").await.unwrap().status(),
            StatusCode::TOO_MANY_REQUESTS
        );
    }

    #[tokio::test]
    async fn mutations_need_the_ui_header_and_manage_tenants() {
        let state = test_state();
        let base = serve(state.clone()).await;
        let c = http();
        let post = |path: &str, body: serde_json::Value, csrf: bool| {
            let mut req = c
                .post(format!("{base}/ui/api/{path}"))
                .basic_auth("admin", Some("pw"))
                .json(&body);
            if csrf {
                req = req.header("X-Llmherd-UI", "1");
            }
            req.send()
        };

        let res = post("tenants", json!({"name": "alice"}), false)
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
        assert_eq!(state.tenants.lock_or_recover().len(), 0);

        let res = post("tenants", json!({"name": "alice", "note": "n"}), true)
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let res = post("tenants", json!({"name": "alice"}), true)
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::CONFLICT);
        let res = post("tenants", json!({"name": "bad name"}), true)
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);

        let generated: serde_json::Value =
            post("tenants/alice/keys", json!({"label": "gen"}), true)
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
        assert!(generated["key"].as_str().unwrap().starts_with("omq-"));
        let res = post("tenants/alice/keys", json!({"key": "my-own-key-1"}), true)
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let res = post("tenants/nobody/keys", json!({}), true).await.unwrap();
        assert_eq!(res.status(), StatusCode::NOT_FOUND);

        // Rename the generated key's label through the PATCH route.
        let kid = generated["id"].as_str().unwrap();
        let res = c
            .patch(format!("{base}/ui/api/keys/{kid}"))
            .basic_auth("admin", Some("pw"))
            .header("X-Llmherd-UI", "1")
            .json(&json!({"label": "work laptop"}))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let labels: Vec<String> = state
            .tenants
            .lock_or_recover()
            .list()
            .iter()
            .flat_map(|cl| cl.keys.iter().map(|k| k.key.label.clone()))
            .collect();
        assert!(labels.contains(&"work laptop".to_string()));
        // The capture switch rides the same PATCH route: off for this key means
        // its requests log entries without body text.
        let gkey = generated["key"].as_str().unwrap();
        assert!(!state.tenants.lock_or_recover().resolve(gkey).unwrap().redact_log);
        let res = c
            .patch(format!("{base}/ui/api/keys/{kid}"))
            .basic_auth("admin", Some("pw"))
            .header("X-Llmherd-UI", "1")
            .json(&json!({ "redact_log": true }))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert!(state.tenants.lock_or_recover().resolve(gkey).unwrap().redact_log);
        // A key no longer changes owner: that is a delete plus a new key.
        let res = c
            .patch(format!("{base}/ui/api/keys/{kid}"))
            .basic_auth("admin", Some("pw"))
            .header("X-Llmherd-UI", "1")
            .json(&json!({ "tenant": "bob" }))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        let res = c
            .patch(format!("{base}/ui/api/keys/{kid}"))
            .basic_auth("admin", Some("pw"))
            .header("X-Llmherd-UI", "1")
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            state
                .tenants
                .lock_or_recover()
                .resolve("my-own-key-1")
                .unwrap()
                .tenant,
            "alice"
        );

        // The capture switch is a tenant setting the UI can flip.
        let res = c
            .patch(format!("{base}/ui/api/tenants/alice"))
            .basic_auth("admin", Some("pw"))
            .header("X-Llmherd-UI", "1")
            .json(&json!({ "redact_log": true }))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        {
            let mut st = state.tenants.lock_or_recover();
            assert!(st.list().iter().any(|cl| cl.name == "alice" && cl.redact_log));
            assert!(
                st.resolve("my-own-key-1").unwrap().redact_log,
                "a tenant with capture off covers its keys"
            );
        }
        // And back off again.
        let res = c
            .patch(format!("{base}/ui/api/tenants/alice"))
            .basic_auth("admin", Some("pw"))
            .header("X-Llmherd-UI", "1")
            .json(&json!({ "redact_log": false }))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert!(!state
            .tenants
            .lock_or_recover()
            .resolve("my-own-key-1")
            .unwrap()
            .redact_log);

        // Revoke the generated key.
        let id = generated["id"].as_str().unwrap();
        let res = c
            .delete(format!("{base}/ui/api/keys/{id}"))
            .basic_auth("admin", Some("pw"))
            .header("X-Llmherd-UI", "1")
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let list: serde_json::Value = c
            .get(format!("{base}/ui/api/tenants"))
            .basic_auth("admin", Some("pw"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(list[0]["keys"].as_array().unwrap().len(), 1);
        assert_eq!(list[0]["keys"][0]["key"], "my-own-key-1");

        // VIP and boost are gone: the old toggle ops answer 404.
        let res = post("users/alice/vip", json!({}), true).await.unwrap();
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
        let res = post("users/alice/boost", json!({}), true).await.unwrap();
        assert_eq!(res.status(), StatusCode::NOT_FOUND);

        // Blocking a registered tenant disables it; it lists as a disabled
        // tenant, not a blocked id.
        let res = post("users/alice/block", json!({}), true).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let st: serde_json::Value = c
            .get(format!("{base}/ui/api/state"))
            .basic_auth("admin", Some("pw"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(st["blocked"]["tenants"], json!(["alice"]));
        assert_eq!(st["blocked"]["users"], json!([]));
        let res = post(
            "blocked/unblock",
            json!({"kind": "tenant", "value": "alice"}),
            true,
        )
        .await
        .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert!(!state.tenants.lock_or_recover().is_disabled("alice"));

        // Renaming a registered tenant still answers OK.
        let res = c
            .patch(format!("{base}/ui/api/tenants/alice"))
            .basic_auth("admin", Some("pw"))
            .header("X-Llmherd-UI", "1")
            .json(&json!({"name": "alice2"}))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);

        // Deleting a tenant returns its name to an ordinary id: it is no
        // longer a registered tenant.
        let res = c
            .delete(format!("{base}/ui/api/tenants/alice2"))
            .basic_auth("admin", Some("pw"))
            .header("X-Llmherd-UI", "1")
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert!(!state.tenants.lock_or_recover().is_registered("alice2"));
    }

    #[tokio::test]
    async fn model_rules_api() {
        let state = test_state();
        state.backends.lock_or_recover()[0].available_models = Arc::new(
            ["gemma3:27b", "llava:13b", "nomic-embed-text:latest"]
                .iter()
                .map(|s| s.to_string())
                .collect(),
        );
        let base = serve(state.clone()).await;
        let c = http();
        let send = |m: reqwest::Method, path: &str, body: serde_json::Value| {
            c.request(m, format!("{base}/ui/api/{path}"))
                .basic_auth("admin", Some("pw"))
                .header("X-Llmherd-UI", "1")
                .json(&body)
                .send()
        };
        let get = |path: &str| {
            c.get(format!("{base}/ui/api/{path}"))
                .basic_auth("admin", Some("pw"))
                .send()
        };

        let res = send(
            reqwest::Method::POST,
            "models/rules",
            json!({"pattern": "*embed*", "action": "hide"}),
        )
        .await
        .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let res = send(
            reqwest::Method::POST,
            "models/rules",
            json!({"pattern": "x", "action": "hide", "backends": ["http://nope:1"]}),
        )
        .await
        .unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);

        let pol: serde_json::Value = get("models").await.unwrap().json().await.unwrap();
        assert_eq!(pol["mode"], "deny");
        assert_eq!(pol["rules"][0]["matches"], 1);

        let res = send(
            reqwest::Method::POST,
            "models/toggle",
            json!({"model": "llava:13b", "served": false}),
        )
        .await
        .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let st: serde_json::Value = get("state").await.unwrap().json().await.unwrap();
        assert_eq!(
            st["backends"][0]["models_hidden"],
            json!(["llava:13b", "nomic-embed-text:latest"])
        );

        // Allow mode with no allow rules: only the toggled-on model is served.
        let res = send(
            reqwest::Method::PUT,
            "models/mode",
            json!({"mode": "allow"}),
        )
        .await
        .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        send(
            reqwest::Method::POST,
            "models/toggle",
            json!({"model": "gemma3:27b", "served": true}),
        )
        .await
        .unwrap();
        let p = state.model_policy();
        assert!(p.served("gemma3:27b", "http://127.0.0.1:9"));
        assert!(!p.served("llava:13b", "http://127.0.0.1:9"));
        // A pattern hide rule cannot be switched off from one model.
        let res = send(
            reqwest::Method::POST,
            "models/toggle",
            json!({"model": "nomic-embed-text:latest", "served": true}),
        )
        .await
        .unwrap();
        assert_eq!(res.status(), StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn models_priority_endpoint_round_trip() {
        let state = test_state();
        let url = state.backends.lock_or_recover()[0].url.clone();
        let base = serve(state.clone()).await;
        let c = http();
        let send = |body: serde_json::Value| {
            c.request(reqwest::Method::PUT, format!("{base}/ui/api/models/priority"))
                .basic_auth("admin", Some("pw"))
                .header("X-Llmherd-UI", "1")
                .json(&body)
                .send()
        };

        let res = send(json!({ "model": "llama3", "backend": url, "priority": 2 }))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let pol: serde_json::Value = c
            .get(format!("{base}/ui/api/models"))
            .basic_auth("admin", Some("pw"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(pol["priorities"]["llama3"][&url], 2);

        // Clearing the only entry removes the row.
        let res = send(json!({ "model": "llama3", "backend": url, "priority": null }))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let pol: serde_json::Value = c
            .get(format!("{base}/ui/api/models"))
            .basic_auth("admin", Some("pw"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(pol["priorities"].get("llama3").is_none());

        // An empty backend is refused.
        let res = send(json!({ "model": "llama3", "backend": "", "priority": 1 }))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn log_sequence_numbers_survive_eviction() {
        let state = test_state();
        let ev = |info: String| LogEvent {
            at: std::time::SystemTime::now(),
            dir: "IN",
            user: "u".into(),
            model: None,
            backend: None,
            info,
            content: Some(Arc::new("body".into())),
            rid: None,
            session: None,
            redacted: false,
        };
        // Overflow the ring so the oldest events are evicted.
        for i in 0..350 {
            state.log_event(ev(format!("e{i}")));
        }
        let base = serve(state).await;
        let c = http();
        let get = |path: String| {
            c.get(format!("{base}/ui/api/{path}"))
                .basic_auth("admin", Some("pw"))
                .send()
        };

        let page: serde_json::Value = get("logs?limit=5".into())
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let list = page["events"].as_array().unwrap();
        assert_eq!(list.len(), 5);
        assert_eq!(list[0]["info"], "e349");
        assert_eq!(list[0]["seq"], 349);
        assert!(list[0].get("content").is_none());

        let one: serde_json::Value = get("logs/349".into()).await.unwrap().json().await.unwrap();
        assert_eq!(one["info"], "e349");
        assert_eq!(one["content"], "body");
        assert_eq!(
            get("logs/3".into()).await.unwrap().status(),
            StatusCode::NOT_FOUND
        );
    }

    #[tokio::test]
    async fn log_records_carry_rid_and_session() {
        // The web UI pairs IN/OUT into rounds and finds a conversation's
        // previous round from these two fields on every record.
        let state = test_state();
        state.log_event(LogEvent {
            at: std::time::SystemTime::now(),
            dir: "IN",
            user: "u".into(),
            model: Some("m".into()),
            backend: None,
            info: "POST /v1/chat/completions body=10B".into(),
            content: Some(Arc::new("{\"messages\":[]}".into())),
            rid: Some(7),
            session: Some("a3f19c".into()),
            redacted: false,
        });
        state.log_event(LogEvent {
            at: std::time::SystemTime::now(),
            dir: "CTL",
            user: "admin".into(),
            model: None,
            backend: None,
            info: "ctl".into(),
            content: None,
            rid: None,
            session: None,
            redacted: false,
        });
        let base = serve(state).await;
        let page: serde_json::Value = http()
            .get(format!("{base}/ui/api/logs"))
            .basic_auth("admin", Some("pw"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let list = page["events"].as_array().unwrap();
        assert_eq!(list[1]["rid"], 7);
        assert_eq!(list[1]["session"], "a3f19c");
        // Absent when unset — old-shaped records keep their exact shape.
        assert!(list[0].get("rid").is_none());
        assert!(list[0].get("session").is_none());
    }

    /// Signed-in calls with basic auth, as scripts make them.
    fn api(c: &reqwest::Client, method: reqwest::Method, base: &str, path: &str) -> reqwest::RequestBuilder {
        c.request(method, format!("{base}/ui/api/{path}"))
            .basic_auth("admin", Some("pw"))
            .header("X-Llmherd-UI", "1")
    }

    #[tokio::test]
    async fn settings_change_live_and_report_their_source() {
        let state = test_state();
        let base = serve(state.clone()).await;
        let c = http();
        let put = |body: serde_json::Value| api(&c, reqwest::Method::PUT, &base, "settings").json(&body).send();

        let res = put(json!({"set": {"timeout": 42, "model_aliases": {"short": "llama3"}}})).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let view: serde_json::Value = res.json().await.unwrap();
        let timeout = view["fields"].as_array().unwrap().iter().find(|f| f["key"] == "timeout").unwrap().clone();
        // The UI persists into appconf.yaml (single-store design), so the
        // changed value reports its source as "file".
        assert_eq!((timeout["value"].clone(), timeout["source"].clone()), (json!(42), json!("file")));
        assert_eq!(state.timeout.load(Ordering::Relaxed), 42);
        assert!(state.model_aliases.lock_or_recover().contains_key("short"));

        // Startup-only settings wait for a restart.
        let view: serde_json::Value = put(json!({"set": {"max_body_bytes": 4096}})).await.unwrap().json().await.unwrap();
        assert_eq!(view["restart_pending"], json!(["max_body_bytes"]));

        // Unknown names, wrong types and unsafe values are refused.
        for bad in [json!({"port": 1}), json!({"timeout": "soon"}), json!({"timeout": 0})] {
            let res = put(json!({ "set": bad })).await.unwrap();
            assert_eq!(res.status(), StatusCode::BAD_REQUEST, "{bad}");
        }
        assert_eq!(state.timeout.load(Ordering::Relaxed), 42);

        // `null` falls back to the file/default value.
        put(json!({"set": {"timeout": null}})).await.unwrap();
        assert_eq!(state.timeout.load(Ordering::Relaxed), 300);

        // A value pinned on the command line cannot be changed here.
        state.config.lock_or_recover().pinned_by.insert("timeout", "--timeout".into());
        let res = put(json!({"set": {"timeout": 7}})).await.unwrap();
        assert_eq!(res.status(), StatusCode::CONFLICT);

        // The metrics token is never shown, only that it is set.
        let view: serde_json::Value = put(json!({"set": {"metrics_token": "abc123"}})).await.unwrap().json().await.unwrap();
        let tok = view["fields"].as_array().unwrap().iter().find(|f| f["key"] == "metrics_token").unwrap().clone();
        assert_ne!(tok["value"], json!("abc123"));
        assert_eq!(state.metrics_token.lock_or_recover().as_deref(), Some("abc123"));
    }

    #[tokio::test]
    async fn backends_are_added_named_disabled_and_removed() {
        let state = test_state();
        // As at startup with no backends configured: the running one.
        state.config.lock_or_recover().fallback_backends = vec![crate::config::Backend {
            url: "http://127.0.0.1:9".into(),
            name: None,
            disabled: false,
            token: None,
            kind: None,
            redact_log: false,
            scheduler: None,
        }];
        let base = serve(state.clone()).await;
        let c = http();
        let call = |m: reqwest::Method, path: &str, body: serde_json::Value| api(&c, m, &base, path).json(&body).send();
        let post = reqwest::Method::POST;
        let put = reqwest::Method::PUT;

        let res = call(post.clone(), "settings/backends", json!({"url": "10.0.0.9:8000/", "name": " gpu-a "})).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        {
            let b = state.backends.lock_or_recover();
            let added = b.iter().find(|b| b.url == "http://10.0.0.9:8000").expect("added");
            assert_eq!(added.name.as_deref(), Some("gpu-a"));
        }
        assert!(!state.backends.lock_or_recover()[0].disabled, "first edit keeps the running backend");
        // Same URL again, or a second backend with the same name: refused.
        let res = call(post.clone(), "settings/backends", json!({"url": "http://10.0.0.9:8000"})).await.unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        let res = call(put.clone(), "settings/backends", json!({"url": "http://127.0.0.1:9", "name": "GPU-A"})).await.unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);

        // Disable: offline and never probed.
        call(put.clone(), "settings/backends", json!({"url": "http://10.0.0.9:8000", "disabled": true, "name": null})).await.unwrap();
        {
            let b = state.backends.lock_or_recover();
            let x = b.iter().find(|b| b.url == "http://10.0.0.9:8000").unwrap();
            assert!(x.disabled && !x.is_online);
            assert_eq!(x.name, None);
        }

        // Remove: gone from the list, kept (disabled) until a restart.
        let view: serde_json::Value = call(post, "settings/backends/remove", json!({"url": "http://10.0.0.9:8000"}))
            .await.unwrap().json().await.unwrap();
        let row = view["backends"].as_array().unwrap().iter().find(|b| b["url"] == "http://10.0.0.9:8000").unwrap().clone();
        assert_eq!((row["removed"].clone(), row["disabled"].clone()), (json!(true), json!(true)));
    }

    #[tokio::test]
    async fn backend_editor_selects_the_scheduler_mode() {
        let state = test_state();
        state.config.lock_or_recover().fallback_backends = vec![crate::config::Backend {
            url: "http://127.0.0.1:9".into(),
            name: None,
            disabled: false,
            token: None,
            kind: None,
            redact_log: false,
            scheduler: None,
        }];
        let base = serve(state.clone()).await;
        let c = http();
        let call = |m: reqwest::Method, path: &str, body: serde_json::Value| api(&c, m, &base, path).json(&body).send();
        let post = reqwest::Method::POST;
        let put = reqwest::Method::PUT;
        let saved_mode = |url: &str| {
            state.config.lock_or_recover().file.backends.iter()
                .find(|b| b.url == url).map(|b| b.scheduler)
        };

        // Add with a pin: saved, echoed for the editor, and carried into the
        // running list, where the next probe resolves it.
        let view: serde_json::Value = call(post.clone(), "settings/backends",
            json!({"url": "http://10.0.0.9:8000", "scheduler": "lease"})).await.unwrap().json().await.unwrap();
        let row = view["backends"].as_array().unwrap().iter()
            .find(|b| b["url"] == "http://10.0.0.9:8000").unwrap().clone();
        assert_eq!(row["scheduler"], json!("lease"));
        assert_eq!(saved_mode("http://10.0.0.9:8000"), Some(Some(crate::config::SchedulerMode::Lease)));
        assert_eq!(state.backends.lock_or_recover().iter()
            .find(|b| b.url == "http://10.0.0.9:8000").unwrap().scheduler_mode,
            Some(crate::config::SchedulerMode::Lease));
        // The Backends page reads the pill from /state: the row resolves to lease.
        // (With the registry off every backend is fair — the pill tells the truth.)
        state.scheduler.set_enabled(true);
        let st: serde_json::Value = api(&c, reqwest::Method::GET, &base, "state")
            .send().await.unwrap().json().await.unwrap();
        let row = st["backends"].as_array().unwrap().iter()
            .find(|b| b["url"] == "http://10.0.0.9:8000").unwrap().clone();
        assert_eq!(row["scheduler"], json!("lease"));

        // Edit: switch the pin to fair.
        call(put.clone(), "settings/backends",
            json!({"url": "http://10.0.0.9:8000", "scheduler": "fair"})).await.unwrap();
        assert_eq!(saved_mode("http://10.0.0.9:8000"), Some(Some(crate::config::SchedulerMode::Fair)));

        // `null`: back to auto — saved empty, the probe decides again.
        call(put.clone(), "settings/backends",
            json!({"url": "http://10.0.0.9:8000", "scheduler": null})).await.unwrap();
        assert_eq!(saved_mode("http://10.0.0.9:8000"), Some(None));

        // Unknown value: refused, the stored pin stands.
        let res = call(put, "settings/backends",
            json!({"url": "http://10.0.0.9:8000", "scheduler": "bogus"})).await.unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        assert_eq!(saved_mode("http://10.0.0.9:8000"), Some(None));
        // The same refusal guards the add path: nothing is stored.
        let res = call(post, "settings/backends",
            json!({"url": "http://10.0.0.11:8000", "scheduler": "bogus"})).await.unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        assert_eq!(saved_mode("http://10.0.0.11:8000"), None);
    }

    #[tokio::test]
    async fn password_change_takes_effect_and_ends_other_sessions() {
        let base = serve(test_state()).await;
        let c = http();
        let login = || async {
            let res = c.post(format!("{base}/ui/api/login")).header("X-Llmherd-UI", "1")
                .json(&json!({"username": "admin", "password": "pw"})).send().await.unwrap();
            res.headers()[header::SET_COOKIE].to_str().unwrap().split(';').next().unwrap().to_string()
        };
        let (mine, other) = (login().await, login().await);
        let change = |current: &str, new: &str| {
            c.post(format!("{base}/ui/api/account/password"))
                .header("X-Llmherd-UI", "1")
                .header(header::COOKIE, &mine)
                .json(&json!({"current": current, "new": new}))
                .send()
        };
        assert_eq!(change("wrong", "a-much-longer-password").await.unwrap().status(), StatusCode::FORBIDDEN);
        assert_eq!(change("pw", "short").await.unwrap().status(), StatusCode::BAD_REQUEST);
        assert_eq!(change("pw", "a-much-longer-password").await.unwrap().status(), StatusCode::OK);

        let state_with = |user: &str, pw: &str| c.get(format!("{base}/ui/api/state")).basic_auth(user, Some(pw)).send();
        assert_eq!(state_with("admin", "pw").await.unwrap().status(), StatusCode::UNAUTHORIZED);
        assert_eq!(state_with("admin", "a-much-longer-password").await.unwrap().status(), StatusCode::OK);
        let with_cookie = |ck: &str| c.get(format!("{base}/ui/api/state")).header(header::COOKIE, ck).send();
        assert_eq!(with_cookie(&mine).await.unwrap().status(), StatusCode::OK);
        assert_eq!(with_cookie(&other).await.unwrap().status(), StatusCode::UNAUTHORIZED);
        let me: serde_json::Value = c.get(format!("{base}/ui/api/me")).header(header::COOKIE, &mine)
            .send().await.unwrap().json().await.unwrap();
        assert!(me["password_source"].as_str().unwrap().ends_with(".yaml"));
        assert!(me["password_changed_at_ms"].as_u64().is_some());
    }

    #[test]
    fn hash_secret_beats_plaintext() {
        let h = crate::admin::hash("hashed-secret").unwrap();
        // A hash wins over any plaintext password, whichever set the name.
        let a = WebAuth::resolve(
            None,
            Some((h.clone(), "appconf.yaml")),
            Some(("plain-secret".to_string(), "LLMHERD_UI_PASSWORD")),
        )
        .unwrap();
        assert_eq!(a.username, "admin");
        assert!(a.check("admin", "hashed-secret"));
        assert!(!a.check("admin", "plain-secret"));
        // No hash: the env plaintext applies with its user name.
        let b = WebAuth::resolve(
            Some("operator".into()),
            None,
            Some(("plain-secret".to_string(), "LLMHERD_UI_PASSWORD")),
        )
        .unwrap();
        assert!(b.check("operator", "plain-secret") && !b.check("admin", "plain-secret"));
        // Nothing at all: web UI off.
        assert!(WebAuth::resolve(None, None, None).is_none());
    }
}
