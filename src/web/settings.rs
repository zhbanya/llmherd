//! `/ui/api/settings`: view and change the configuration from the web UI.
//!
//! Changes are saved straight into `appconf.yaml` (the previous version is
//! kept as `appconf.yaml.bak`; saving rewrites the file, comments and all)
//! and applied at once where the proxy allows it; see [`crate::settings`].

use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

use axum::{Json, extract::State, http::StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::{ApiError, ApiResult};
use crate::config::{AppConfig, Backend, SchedulerMode, Settings};
use crate::config_store;
use crate::dispatcher::AppState;
use crate::lock::LockExt;
use crate::metrics::backend_label;
use crate::settings::{self, EDITABLE, STARTUP_ONLY, defaults, field, normalize_url};

/// Shown instead of a secret's value.
const MASK: &str = "••••••••";
const SECRET: &[&str] = &["metrics_token"];

#[derive(Serialize)]
pub struct SettingsView {
    fields: Vec<FieldView>,
    startup: Vec<FieldView>,
    /// Startup-only settings changed since the proxy started.
    restart_pending: Vec<&'static str>,
    can_undo: bool,
    backends: Vec<BackendCfgView>,
    /// Set when `--backend-urls` fixed the list (it cannot be edited).
    backends_locked: Option<String>,
}

#[derive(Serialize)]
struct FieldView {
    key: &'static str,
    value: Value,
    /// `default`, `file` (appconf.yaml), `cli` or `env`.
    source: &'static str,
    /// The flag or variable that pins it; the UI cannot change it then.
    locked_by: Option<String>,
    /// Applies without a restart.
    live: bool,
    /// What it falls back to when the value is removed from the file.
    fallback: Value,
    /// Where that fallback comes from: `default` (or the pinning `cli`/`env`).
    fallback_source: &'static str,
}

#[derive(Serialize)]
struct BackendCfgView {
    url: String,
    label: String,
    name: Option<String>,
    token_set: bool,
    kind: Option<String>,
    disabled: bool,
    /// No response text is stored for this backend (see `Backend::redact_log`).
    redact_log: bool,
    /// The configured scheduler pin: `auto`, `lease` or `fair` (`None` = auto).
    scheduler: Option<&'static str>,
    /// No longer configured; it stays (disabled) until the next restart.
    removed: bool,
    online: bool,
    api_type: &'static str,
    slots: u32,
    slots_detected: bool,
}

fn mask(key: &str, v: Value) -> Value {
    if SECRET.contains(&key) && !v.is_null() {
        Value::String(MASK.into())
    } else {
        v
    }
}

pub fn view(state: &AppState) -> SettingsView {
    let layers = state.config.lock_or_recover();
    let full = defaults().overlay(&layers.effective());
    let below_file = defaults().overlay(&layers.pinned);
    let make = |key: &'static str, live: bool| {
        let (source, locked_by) = layers.source(key);
        FieldView {
            key,
            value: mask(key, field(&full, key).unwrap_or_default()),
            source,
            locked_by,
            live,
            fallback: mask(key, field(&below_file, key).unwrap_or_default()),
            fallback_source: "default",
        }
    };
    let fields = EDITABLE
        .iter()
        .filter(|(k, _)| !k.starts_with("audit_") && !k.starts_with("review_"))
        .map(|(k, live)| make(k, *live))
        .chain(audit_fields(&full, &layers))
        .chain(review_fields(&full, &layers))
        .collect();
    // Store files: where they were actually found, not the bare name.
    let startup = STARTUP_ONLY
        .iter()
        .map(|k| {
            let mut f = make(k, false);
            if let Some(path) = layers.resolved.get(k) {
                f.value = Value::String(path.clone());
            }
            f
        })
        .collect();
    let restart_pending = layers.restart_pending();
    let can_undo = config_store::can_undo(Path::new(&state.model_config_path));
    let list = layers.backend_list();
    let backends_locked = layers
        .backends_from_cli
        .then(|| "--backend-urls".to_string());
    drop(layers);

    let running = state.backends.lock_or_recover().clone();
    let configured: HashSet<String> = list.iter().map(|b| normalize_url(&b.url)).collect();
    let status = |url: &str| running.iter().find(|b| b.url == url);
    let mut backends: Vec<BackendCfgView> = list
        .iter()
        .map(|b| {
            let url = normalize_url(&b.url);
            let st = status(&url);
            let (slots, slots_detected) = st.map_or((0, false), |s| state.backend_capacity(s));
            BackendCfgView {
                label: backend_label(&url),
                name: b.name.clone(),
                token_set: b.token.as_deref().is_some_and(|t| !t.is_empty()),
                kind: b.kind.clone(),
                disabled: b.disabled,
                redact_log: b.redact_log,
                scheduler: mode_name(b.scheduler),
                removed: false,
                online: st.is_some_and(|s| s.is_online),
                api_type: st.map_or("???", |s| s.api_type.display()),
                slots,
                slots_detected,
                url,
            }
        })
        .collect();
    for s in running.iter().filter(|s| !configured.contains(&s.url)) {
        backends.push(BackendCfgView {
            url: s.url.clone(),
            label: backend_label(&s.url),
            name: s.name.clone(),
            token_set: s.token.is_some(),
            kind: None,
            disabled: true,
            redact_log: s.redact_log,
            scheduler: mode_name(s.scheduler_mode),
            removed: true,
            online: false,
            api_type: s.api_type.display(),
            slots: 0,
            slots_detected: false,
        });
    }
    SettingsView {
        fields,
        startup,
        restart_pending,
        can_undo,
        backends,
        backends_locked,
    }
}

/// The audit's own rows on the Settings page. They are flat names the form can
/// set (`audit_mode`, `audit_flag_threshold`, …) even though the file keeps them
/// as one `audit:` section, because a set-row wants exactly one control.
fn audit_fields(full: &Settings, layers: &settings::Layers) -> Vec<FieldView> {
    let eff = full.audit.clone().unwrap_or_default();
    let fallback = crate::config::AuditSettings::default();
    // The section came from appconf.yaml, or it did not: a per-subkey provenance
    // would mean keeping the file's raw YAML around for nothing.
    let source = if layers.file.settings.audit.is_some() {
        "file"
    } else {
        "default"
    };
    let make = |key: &'static str, value: Value, fallback: Value| FieldView {
        key,
        value,
        source,
        locked_by: None,
        live: true,
        fallback,
        fallback_source: "default",
    };
    vec![
        make("audit_mode", Value::String(eff.enabled), Value::String(fallback.enabled)),
        make(
            "audit_flag_threshold",
            serde_json::to_value(eff.flag_threshold).unwrap_or_default(),
            serde_json::to_value(fallback.flag_threshold).unwrap_or_default(),
        ),
        make(
            "audit_scan_redacted",
            Value::Bool(eff.scan_redacted),
            Value::Bool(fallback.scan_redacted),
        ),
        make("audit_backend", Value::String(eff.backend), Value::String(fallback.backend)),
        make("audit_tool_model", Value::String(eff.tool_model), Value::String(fallback.tool_model)),
        make(
            "audit_tool_flag_threshold",
            serde_json::to_value(eff.tool_flag_threshold).unwrap_or_default(),
            serde_json::to_value(fallback.tool_flag_threshold).unwrap_or_default(),
        ),
        make(
            "audit_chain_turns",
            serde_json::to_value(eff.chain_turns).unwrap_or_default(),
            serde_json::to_value(fallback.chain_turns).unwrap_or_default(),
        ),
        make(
            "audit_watch_floor",
            serde_json::to_value(eff.watch_floor).unwrap_or_default(),
            serde_json::to_value(fallback.watch_floor).unwrap_or_default(),
        ),
        make(
            "audit_guard_model",
            Value::String(eff.guard_model.clone()),
            Value::String(fallback.guard_model.clone()),
        ),
        make(
            "audit_extra_watch_hosts",
            serde_json::to_value(&eff.extra_watch_hosts).unwrap_or_default(),
            serde_json::to_value(&fallback.extra_watch_hosts).unwrap_or_default(),
        ),
    ]
}

/// Fold a flat `audit_*` key into the `audit:` object the file keeps. A value of
/// the wrong shape is passed through unchanged and rejected by `Settings`'
/// validation on the way in, so the operator gets the real message rather than a
/// silently dropped edit. `null` drops the sub-key, so the built-in default
/// applies again — the same thing the flat keys do when the UI resets one.
fn fold_audit_key(settings: &mut Map<String, Value>, key: &str, value: Value) {
    let Some(sub) = (match key {
        "audit_mode" => Some("enabled"),
        "audit_flag_threshold" => Some("flag_threshold"),
        "audit_scan_redacted" => Some("scan_redacted"),
        "audit_backend" => Some("backend"),
        "audit_tool_model" => Some("tool_model"),
        "audit_tool_flag_threshold" => Some("tool_flag_threshold"),
        "audit_chain_turns" => Some("chain_turns"),
        "audit_watch_floor" => Some("watch_floor"),
        "audit_guard_model" => Some("guard_model"),
        "audit_extra_watch_hosts" => Some("extra_watch_hosts"),
        _ => None,
    }) else {
        return;
    };
    let mut audit = match settings.get("audit") {
        Some(Value::Object(map)) => map.clone(),
        _ => Map::new(),
    };
    if value.is_null() {
        audit.remove(sub);
    } else {
        audit.insert(sub.to_string(), value);
    }
    if audit.is_empty() {
        settings.remove("audit");
    } else {
        settings.insert("audit".to_string(), Value::Object(audit));
    }
}

/// The review's rows on the Settings page: flat names over the `review:`
/// section, as with the audit's.
fn review_fields(full: &Settings, layers: &settings::Layers) -> Vec<FieldView> {
    let eff = full.review.clone().unwrap_or_default();
    let fallback = crate::config::ReviewSettings::default();
    let source = if layers.file.settings.review.is_some() {
        "file"
    } else {
        "default"
    };
    let make = |key: &'static str, value: Value, fallback: Value| FieldView {
        key,
        value,
        source,
        locked_by: None,
        live: true,
        fallback,
        fallback_source: "default",
    };
    let num = |v: u64| Value::from(v);
    vec![
        make("review_enabled", Value::Bool(eff.enabled), Value::Bool(fallback.enabled)),
        make("review_model", Value::String(eff.model), Value::String(fallback.model)),
        make("review_backend", Value::String(eff.backend), Value::String(fallback.backend)),
        make("review_quiet_secs", num(eff.quiet_secs), num(fallback.quiet_secs)),
        make("review_swap_idle_secs", num(eff.swap_idle_secs), num(fallback.swap_idle_secs)),
        make("review_timeout_secs", num(eff.timeout_secs), num(fallback.timeout_secs)),
        make(
            "review_max_transcript_chars",
            num(eff.max_transcript_chars as u64),
            num(fallback.max_transcript_chars as u64),
        ),
        make(
            "review_max_message_chars",
            num(eff.max_message_chars as u64),
            num(fallback.max_message_chars as u64),
        ),
        make(
            "review_concurrency",
            num(eff.concurrency as u64),
            num(fallback.concurrency as u64),
        ),
    ]
}

/// Fold a flat `review_*` key into the `review:` object the file keeps. `null`
/// drops the sub-key, so the built-in default applies again.
fn fold_review_key(settings: &mut Map<String, Value>, key: &str, value: Value) {
    let Some(sub) = key.strip_prefix("review_") else {
        return;
    };
    let mut review = match settings.get("review") {
        Some(Value::Object(map)) => map.clone(),
        _ => Map::new(),
    };
    if value.is_null() {
        review.remove(sub);
    } else {
        review.insert(sub.to_string(), value);
    }
    if review.is_empty() {
        settings.remove("review");
    } else {
        settings.insert("review".to_string(), Value::Object(review));
    }
}

pub async fn get_settings(State(state): State<Arc<AppState>>) -> Json<SettingsView> {
    Json(view(&state))
}

fn bad(msg: impl Into<String>) -> ApiError {
    ApiError::new(StatusCode::BAD_REQUEST, msg)
}

fn save_error(e: String) -> ApiError {
    ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e)
}

/// Validate and save a new `appconf.yaml`, then apply it. Nothing changes
/// when it is rejected.
fn commit(state: &Arc<AppState>, next: AppConfig) -> Result<(), ApiError> {
    next.settings.validate().map_err(bad)?;
    crate::config::validate_backends(&next.backends).map_err(bad)?;
    let (eff, list, fixed) = {
        let mut layers = state.config.lock_or_recover();
        config_store::save(Path::new(&state.model_config_path), &next).map_err(save_error)?;
        layers.file = next;
        (layers.effective(), layers.backend_list(), layers.backends_from_cli)
    };
    settings::apply(state, &eff);
    if !fixed {
        settings::apply_backends(state, &list);
    }
    Ok(())
}

#[derive(Deserialize)]
pub struct SettingsPatch {
    /// Setting name -> new value; `null` removes it from `appconf.yaml`, so
    /// the built-in default (or the CLI/env pin) applies again.
    set: Map<String, Value>,
}

pub async fn put_settings(
    State(state): State<Arc<AppState>>,
    Json(patch): Json<SettingsPatch>,
) -> ApiResult<SettingsView> {
    let mut cfg = state.config.lock_or_recover().file.clone();
    let mut settings = match serde_json::to_value(&cfg.settings) {
        Ok(Value::Object(m)) => m,
        _ => Map::new(),
    };
    {
        let layers = state.config.lock_or_recover();
        for (key, value) in patch.set {
            if !EDITABLE.iter().any(|(k, _)| *k == key) {
                return Err(bad(format!("'{key}' cannot be changed here")));
            }
            if let Some(by) = layers.pinned_by.get(key.as_str()) {
                return Err(ApiError::new(
                    StatusCode::CONFLICT,
                    format!("'{key}' is set by {by}, which wins over the web UI"),
                ));
            }
            match value {
                v if key.starts_with("review_") => fold_review_key(&mut settings, &key, v),
                v if key.starts_with("audit_") => fold_audit_key(&mut settings, &key, v),
                Value::Null => {
                    settings.remove(&key);
                }
                Value::String(s) if SECRET.contains(&key.as_str()) && s == MASK => {}
                v => {
                    settings.insert(key, v);
                }
            }
        }
    }
    cfg.settings = serde_json::from_value::<Settings>(Value::Object(settings))
        .map_err(|e| bad(e.to_string()))?;
    commit(&state, cfg)?;
    Ok(Json(view(&state)))
}

pub async fn undo(State(state): State<Arc<AppState>>) -> ApiResult<SettingsView> {
    let (eff, list, fixed) = {
        let mut layers = state.config.lock_or_recover();
        let current = layers.file.clone();
        layers.file = config_store::undo(Path::new(&state.model_config_path), &current)
            .map_err(bad)?;
        (
            layers.effective(),
            layers.backend_list(),
            layers.backends_from_cli,
        )
    };
    settings::apply(&state, &eff);
    if !fixed {
        settings::apply_backends(&state, &list);
    }
    Ok(Json(view(&state)))
}

/// The backend list as the UI edits it: the file's (or the fallback it will
/// be saved from).
fn editable_backends(state: &AppState) -> Result<(AppConfig, Vec<Backend>), ApiError> {
    let layers = state.config.lock_or_recover();
    if let Some(by) = layers.backends_from_cli.then_some("--backend-urls") {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            format!("the backends are set by {by}, which wins over the web UI"),
        ));
    }
    Ok((layers.file.clone(), layers.backend_list()))
}

#[derive(Deserialize)]
pub struct BackendInput {
    url: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    token: Option<String>,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    redact_log: bool,
    /// `auto` / `lease` / `fair`; absent means auto.
    #[serde(default)]
    scheduler: Option<String>,
}

fn clean(v: Option<String>) -> Option<String> {
    v.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

/// Parse a `backends[].scheduler` value from the editor. Empty or absent
/// means auto; anything unknown is a client error (the mode selects its own
/// rules — the UI must not invent a fourth).
fn parse_mode(v: Option<String>) -> Result<Option<SchedulerMode>, ApiError> {
    match clean(v) {
        None => Ok(None),
        Some(s) => match s.as_str() {
            "auto" => Ok(Some(SchedulerMode::Auto)),
            "lease" => Ok(Some(SchedulerMode::Lease)),
            "fair" => Ok(Some(SchedulerMode::Fair)),
            other => Err(bad(format!(
                "scheduler must be auto, lease or fair, not {other}"
            ))),
        },
    }
}

fn mode_name(m: Option<SchedulerMode>) -> Option<&'static str> {
    m.map(|m| match m {
        SchedulerMode::Auto => "auto",
        SchedulerMode::Lease => "lease",
        SchedulerMode::Fair => "fair",
    })
}

pub async fn add_backend(
    State(state): State<Arc<AppState>>,
    Json(input): Json<BackendInput>,
) -> ApiResult<SettingsView> {
    let (mut cfg, mut list) = editable_backends(&state)?;
    let url = normalize_url(&input.url);
    if list.iter().any(|b| normalize_url(&b.url) == url) {
        return Err(bad(format!("{url} is already a backend")));
    }
    list.push(Backend {
        url,
        name: clean(input.name),
        disabled: false,
        token: clean(input.token),
        kind: clean(input.kind),
        redact_log: input.redact_log,
        scheduler: parse_mode(input.scheduler)?,
    });
    cfg.backends = list;
    commit(&state, cfg)?;
    Ok(Json(view(&state)))
}

#[derive(Deserialize)]
pub struct BackendUpdate {
    url: String,
    /// Absent: unchanged. `null` or empty: cleared.
    #[serde(default, with = "patch")]
    name: Option<Option<String>>,
    #[serde(default, with = "patch")]
    token: Option<Option<String>>,
    #[serde(default, with = "patch")]
    kind: Option<Option<String>>,
    #[serde(default)]
    disabled: Option<bool>,
    #[serde(default)]
    redact_log: Option<bool>,
    /// Absent: unchanged. `null`: back to auto. A name: the new pin.
    #[serde(default, with = "patch")]
    scheduler: Option<Option<String>>,
}

/// Tells an absent field (`None`) from an explicit `null` (`Some(None)`).
mod patch {
    use serde::{Deserialize, Deserializer};
    pub fn deserialize<'de, D: Deserializer<'de>>(
        d: D,
    ) -> Result<Option<Option<String>>, D::Error> {
        Option::<String>::deserialize(d).map(Some)
    }
}

pub async fn update_backend(
    State(state): State<Arc<AppState>>,
    Json(u): Json<BackendUpdate>,
) -> ApiResult<SettingsView> {
    let (mut cfg, mut list) = editable_backends(&state)?;
    let url = normalize_url(&u.url);
    let b = list
        .iter_mut()
        .find(|b| normalize_url(&b.url) == url)
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, format!("no backend {url}")))?;
    if let Some(v) = u.name {
        b.name = clean(v);
    }
    if let Some(v) = u.token {
        b.token = clean(v);
    }
    if let Some(v) = u.kind {
        b.kind = clean(v);
    }
    if let Some(v) = u.disabled {
        b.disabled = v;
    }
    if let Some(v) = u.redact_log {
        b.redact_log = v;
    }
    if let Some(v) = u.scheduler {
        b.scheduler = parse_mode(v)?;
    }
    cfg.backends = list;
    commit(&state, cfg)?;
    Ok(Json(view(&state)))
}

#[derive(Deserialize)]
pub struct BackendRef {
    url: String,
}

/// Drop a backend from the list. It stops taking requests now and is gone
/// after the next restart.
pub async fn remove_backend(
    State(state): State<Arc<AppState>>,
    Json(r): Json<BackendRef>,
) -> ApiResult<SettingsView> {
    let (mut cfg, mut list) = editable_backends(&state)?;
    let url = normalize_url(&r.url);
    let before = list.len();
    list.retain(|b| normalize_url(&b.url) != url);
    if list.len() == before {
        return Err(ApiError::new(
            StatusCode::NOT_FOUND,
            format!("no backend {url}"),
        ));
    }
    cfg.backends = list;
    commit(&state, cfg)?;
    Ok(Json(view(&state)))
}

#[derive(Deserialize)]
pub struct TestInput {
    url: String,
    #[serde(default)]
    token: Option<String>,
}

#[derive(Serialize)]
pub struct TestResult {
    online: bool,
    api_type: &'static str,
    slots: Option<u32>,
    model_count: usize,
    /// The first few models, sorted.
    models: Vec<String>,
}

/// Probe a URL the way the health loop does, without adding it.
pub async fn test_backend(
    State(state): State<Arc<AppState>>,
    Json(t): Json<TestInput>,
) -> Json<TestResult> {
    let url = normalize_url(&t.url);
    // No token typed: a configured backend is tested with its saved one.
    let token = clean(t.token).or_else(|| {
        state
            .backends
            .lock_or_recover()
            .iter()
            .find(|b| b.url == url)
            .and_then(|b| b.token.clone())
    });
    let probe = crate::control::probe_backend(
        &state.client,
        &url,
        token.as_deref(),
        &HashSet::new(),
        crate::control::PROBE_TIMEOUT,
    )
    .await;
    let mut models: Vec<String> = probe.available_models.into_iter().collect();
    models.sort();
    let model_count = models.len();
    models.truncate(12);
    Json(TestResult {
        online: probe.is_online,
        api_type: probe.api_type.display(),
        slots: probe.slots,
        model_count,
        models,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_spotter_knobs_fold_into_the_audit_section_and_off_survives_a_save() {
        let mut settings = Map::new();
        fold_audit_key(&mut settings, "audit_mode", Value::String("full".into()));
        fold_audit_key(&mut settings, "audit_tool_model", Value::String(String::new()));
        fold_audit_key(&mut settings, "audit_tool_flag_threshold", serde_json::json!(0.5));
        fold_audit_key(&mut settings, "audit_chain_turns", serde_json::json!(5));
        assert!(!settings.keys().any(|k| k.starts_with("audit_")), "no flat key left behind: {settings:?}");
        let audit: crate::config::AuditSettings =
            serde_json::from_value(settings["audit"].clone()).expect("the section parses");
        assert_eq!(
            (audit.enabled.as_str(), audit.tool_model.as_str(), audit.tool_flag_threshold, audit.chain_turns),
            ("full", "", 0.5, 5)
        );
        // "Off" is an empty model name, not the default: it has to be written out,
        // or the next load would bring the spotter back.
        let saved: crate::config::AuditSettings =
            serde_yaml::from_str(&serde_yaml::to_string(&audit).unwrap()).unwrap();
        assert_eq!(saved.tool_model, "");
        for key in ["audit_tool_model", "audit_tool_flag_threshold", "audit_chain_turns"] {
            assert!(EDITABLE.iter().any(|(k, live)| *k == key && *live), "{key} is a live setting");
        }
    }

    /// A reset of a folded audit key drops the sub-key from the section, so the
    /// default applies again — not a silent no-op on the flat name.
    #[test]
    fn resetting_a_folded_audit_key_drops_it_from_the_section() {
        let mut settings = Map::new();
        fold_audit_key(&mut settings, "audit_watch_floor", serde_json::json!(0.7));
        fold_audit_key(&mut settings, "audit_watch_floor", Value::Null);
        assert!(!settings.contains_key("audit"), "an emptied section goes: {settings:?}");

        fold_audit_key(&mut settings, "audit_watch_floor", serde_json::json!(0.7));
        fold_audit_key(&mut settings, "audit_backend", Value::String("b:1".into()));
        fold_audit_key(&mut settings, "audit_watch_floor", Value::Null);
        let audit: crate::config::AuditSettings =
            serde_json::from_value(settings["audit"].clone()).expect("the section parses");
        assert_eq!(audit.watch_floor, crate::config::AuditSettings::default().watch_floor);
        assert_eq!(audit.backend, "b:1");
    }

    /// The knobs that joined the Settings page later fold into their sections
    /// too: an array reaches `extra_watch_hosts`, not a flat key nobody reads.
    #[test]
    fn the_new_audit_and_review_knobs_fold_into_their_sections() {
        let mut settings = Map::new();
        fold_audit_key(&mut settings, "audit_watch_floor", serde_json::json!(0.7));
        fold_audit_key(&mut settings, "audit_guard_model", Value::String("guard-x".into()));
        fold_audit_key(
            &mut settings,
            "audit_extra_watch_hosts",
            serde_json::json!(["a.com", "b.com"]),
        );
        assert!(!settings.keys().any(|k| k.starts_with("audit_")), "no flat key left behind: {settings:?}");
        let audit: crate::config::AuditSettings =
            serde_json::from_value(settings["audit"].clone()).expect("the section parses");
        assert_eq!(audit.watch_floor, 0.7);
        assert_eq!(audit.guard_model, "guard-x");
        assert_eq!(audit.extra_watch_hosts, vec!["a.com".to_string(), "b.com".to_string()]);

        let mut settings = Map::new();
        fold_review_key(&mut settings, "review_max_message_chars", serde_json::json!(5000));
        fold_review_key(&mut settings, "review_concurrency", serde_json::json!(3));
        assert!(!settings.keys().any(|k| k.starts_with("review_")), "no flat key left behind: {settings:?}");
        let review: crate::config::ReviewSettings =
            serde_json::from_value(settings["review"].clone()).expect("the section parses");
        assert_eq!(review.max_message_chars, 5000);
        assert_eq!(review.concurrency, 3);

        for key in [
            "audit_watch_floor",
            "audit_guard_model",
            "audit_extra_watch_hosts",
            "review_max_message_chars",
            "review_concurrency",
        ] {
            assert!(EDITABLE.iter().any(|(k, live)| *k == key && *live), "{key} is a live setting");
        }
    }
}
