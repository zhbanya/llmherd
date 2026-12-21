//! Effective settings: where each value comes from, and applying a change
//! while the proxy runs.
//!
//! Precedence, highest first: CLI flags and environment variables,
//! `appconf.yaml`, built-in defaults. The web UI edits `appconf.yaml`
//! itself (see [`crate::config_store`]).

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;

use tracing::info;

use crate::config::{AppConfig, Backend, Settings};
use crate::dispatcher::{AppState, BackendStatus};
use crate::lock::LockExt;

/// Settings the web UI can change, and whether a change applies at once.
pub const EDITABLE: &[(&str, bool)] = &[
    ("timeout", true),
    ("stuck_timeout", true),
    ("max_concurrent_per_backend", true),
    ("detect_backend_slots", true),
    ("max_queued_bytes", true),
    ("max_body_bytes", false),
    ("load_keep_alive", true),
    ("model_aliases", true),
    ("fallback_model", true),
    ("ip_identity", true),
    ("label_autopin", true),
    ("sticky_routing", true),
    ("sticky_ttl", true),
    ("sticky_lag", true),
    ("sticky_max_entries", true),
    ("tenant_priority", true),
    ("allow_all_routes", true),
    ("metrics_token", true),
    ("log_content_limit", true),
    ("history_hours", true),
    ("history_max_records", true),
    // The audit knobs: flat names the UI can set, stored under
    // `settings.audit` (see [`crate::config::AuditSettings`]). The web layer
    // folds each into the section, so a save writes `audit: {…}`, never a flat
    // key nobody reads.
    ("audit_mode", true),
    ("audit_flag_threshold", true),
    ("audit_scan_redacted", true),
    ("audit_backend", true),
    ("audit_tool_model", true),
    ("audit_tool_flag_threshold", true),
    ("audit_chain_turns", true),
    ("audit_watch_floor", true),
    ("audit_guard_model", true),
    ("audit_extra_watch_hosts", true),
    // The review knobs, folded into `settings.review` the same way.
    ("review_enabled", true),
    ("review_model", true),
    ("review_backend", true),
    ("review_quiet_secs", true),
    ("review_swap_idle_secs", true),
    ("review_timeout_secs", true),
    ("review_max_transcript_chars", true),
    ("review_max_message_chars", true),
    ("review_concurrency", true),
];

/// Settings shown read-only: they are read once at startup.
pub const STARTUP_ONLY: &[&str] = &[
    "host",
    "port",
    "request_log_path",
    "request_log_max_total_bytes",
    "request_log_max_days",
    "request_log_flush_secs",
    "tenants_file",
    "models_file",
];

/// The value each setting has when nothing sets it.
pub fn defaults() -> Settings {
    Settings {
        port: Some(11435),
        host: Some("127.0.0.1".into()),
        timeout: Some(300),
        load_keep_alive: Some(86400),
        allow_all_routes: Some(false),
        stuck_timeout: Some(60),
        max_concurrent_per_backend: Some(1),
        detect_backend_slots: Some(true),
        model_aliases: Some(BTreeMap::new()),
        fallback_model: None,
        ip_identity: Some(true),
        label_autopin: Some(false),
        sticky_routing: Some(crate::config::StickyMode::Prompt),
        sticky_ttl: Some(1800),
        sticky_lag: Some(0),
        sticky_max_entries: Some(10_000),
        tenant_priority: Some(crate::config::TenantPriority::Global),
        request_log_path: Some("llmherd-requests.jsonl".into()),
        request_log_max_bytes: None,
        request_log_max_files: None,
        request_log_max_total_bytes: Some(1 << 30),
        request_log_max_days: Some(30),
        request_log_flush_secs: Some(5),
        log_content_limit: Some(1024 * 1024),
        history_hours: Some(24),
        history_max_records: Some(50_000),
        max_body_bytes: Some(64 * 1024 * 1024),
        max_queued_bytes: Some(512 * 1024 * 1024),
        tenants_file: Some(crate::tenants::DEFAULT_TENANTS_FILE.into()),
        models_file: Some(crate::model_policy::DEFAULT_MODELS_FILE.into()),
        metrics_token: None,
        web_ui: None,
        // The audit's own defaults live with the audit (see AuditSettings).
        audit: None,
        // Likewise the review's (see ReviewSettings).
        review: None,
        // And the scheduler's (see scheduler::config::SchedulerSettings).
        scheduler: None,
    }
}

/// Every source of settings, kept so the UI can show where a value comes
/// from.
#[derive(Default)]
pub struct Layers {
    /// `appconf.yaml` as last read or saved.
    pub file: AppConfig,
    /// Values given as CLI flags or environment variables.
    pub pinned: Settings,
    /// Which flag or variable pinned each of those (setting name -> label).
    pub pinned_by: BTreeMap<&'static str, String>,
    /// True when `--backend-urls` chose the backends (the list is then fixed).
    pub backends_from_cli: bool,
    /// Backends used when the file lists none (the built-in
    /// `localhost:11434`), so the first UI edit starts from them.
    pub fallback_backends: Vec<Backend>,
    /// Effective settings when the proxy started, to tell which startup-only
    /// changes are still waiting for a restart.
    pub startup: Settings,
    /// Where each store file was found (setting name -> path), for display.
    pub resolved: BTreeMap<&'static str, String>,
}

impl Layers {
    /// The file, then CLI/env on top (unset values stay `None`).
    pub fn effective(&self) -> Settings {
        self.file.settings.overlay(&self.pinned)
    }

    /// The configured backend list: `--backend-urls` when given, else the
    /// file's, else the built-in fallback.
    pub fn backend_list(&self) -> Vec<Backend> {
        if self.backends_from_cli {
            return self.fallback_backends.clone();
        }
        if !self.file.backends.is_empty() {
            self.file.backends.clone()
        } else {
            self.fallback_backends.clone()
        }
    }

    /// Where `key` gets its value: `cli`/`env` (with a label), `file` or `default`.
    pub fn source(&self, key: &str) -> (&'static str, Option<String>) {
        if let Some(label) = self.pinned_by.get(key) {
            let kind = if label.starts_with("--") {
                "cli"
            } else {
                "env"
            };
            return (kind, Some(label.clone()));
        }
        let set = |s: &Settings| field(s, key).is_some_and(|v| !v.is_null());
        if set(&self.file.settings) {
            ("file", None)
        } else {
            ("default", None)
        }
    }

    /// Startup-only settings whose effective value changed since the start.
    pub fn restart_pending(&self) -> Vec<&'static str> {
        let now = defaults().overlay(&self.effective());
        let then = defaults().overlay(&self.startup);
        EDITABLE
            .iter()
            .filter(|(_, live)| !live)
            .map(|(k, _)| *k)
            .chain(STARTUP_ONLY.iter().copied())
            .filter(|k| field(&now, k) != field(&then, k))
            .collect()
    }
}

/// One setting as JSON (`None` when the key is unknown).
pub fn field(s: &Settings, key: &str) -> Option<serde_json::Value> {
    let v = serde_json::to_value(s).ok()?;
    Some(v.get(key).cloned().unwrap_or(serde_json::Value::Null))
}

/// Apply the live settings in `eff` to the running proxy.
pub fn apply(state: &AppState, eff: &Settings) {
    let d = defaults();
    let or = |v: Option<u64>, dflt: Option<u64>| v.or(dflt).unwrap_or(0);
    state.timeout.store(or(eff.timeout, d.timeout), Relaxed);
    state
        .stuck_timeout_secs
        .store(or(eff.stuck_timeout, d.stuck_timeout), Relaxed);
    state.load_keep_alive.store(
        eff.load_keep_alive.or(d.load_keep_alive).unwrap_or(86400),
        Relaxed,
    );
    // Unset: the largest per-model concurrency, so `max_concurrent_requests: N`
    // is not silently capped at 1.
    let per_backend = eff.max_concurrent_per_backend.unwrap_or_else(|| {
        state
            .model_config
            .lock_or_recover()
            .iter()
            .map(|m| m.max_concurrent_requests)
            .max()
            .unwrap_or(1)
    });
    state.max_concurrent_per_backend.store(per_backend, Relaxed);
    state
        .detect_slots
        .store(eff.detect_backend_slots.unwrap_or(true), Relaxed);
    state
        .ip_identity
        .store(eff.ip_identity.unwrap_or(true), Relaxed);
    // Label autopin lives on the store itself, so every door that resolves a
    // key (proxy auth, proxy identity, admin gate) sees the same switch.
    state
        .tenants
        .lock_or_recover()
        .set_label_autopin(eff.label_autopin.unwrap_or(false));
    state.sticky_mode.store(
        *eff.sticky_routing.as_ref().unwrap_or(&Default::default()) as u8,
        Relaxed,
    );
    state.sticky_ttl.store(or(eff.sticky_ttl, d.sticky_ttl), Relaxed);
    state
        .sticky_lag
        .store(eff.sticky_lag.unwrap_or(0), Relaxed);
    state.sticky_max_entries.store(
        eff.sticky_max_entries
            .or(d.sticky_max_entries)
            .unwrap_or(10_000) as u64,
        Relaxed,
    );
    state.tenant_priority.store(
        *eff
            .tenant_priority
            .as_ref()
            .unwrap_or(&crate::config::TenantPriority::Global)
            as u8,
        Relaxed,
    );
    state
        .allow_all_routes
        .store(eff.allow_all_routes.unwrap_or(false), Relaxed);
    state.max_queued_bytes.store(
        crate::config::queue_budget(
            eff.max_queued_bytes
                .or(d.max_queued_bytes)
                .unwrap_or(512 * 1024 * 1024),
        ),
        Relaxed,
    );
    state.log_content_limit.store(
        eff.log_content_limit.map(|v| v.max(1024)).unwrap_or(1024 * 1024),
        Relaxed,
    );
    // Activity history caps (Overview). The journal file itself is fixed at
    // startup next to the request log; only the window and count move live.
    state.stats.set_history(
        eff.history_hours.or(d.history_hours).unwrap_or(24),
        eff.history_max_records.or(d.history_max_records).unwrap_or(50_000),
    );
    // The security audit's runtime switches. Everything about the audit that
    // could slow a request down lives behind these: mode, threshold, and whether
    // redacted traffic is judged at all.
    state
        .audit
        .apply(&eff.audit.clone().unwrap_or_default());
    // Review settings are read by its worker on every tick; a change also wakes
    // it, so a review held by "no model set" starts without waiting a tick.
    state
        .review
        .apply(eff.review.clone().unwrap_or_default());
    *state.metrics_token.lock_or_recover() = eff.metrics_token.clone().filter(|t| !t.is_empty());
    state.set_model_aliases(eff.model_aliases.as_ref());
    // The fallback answer rides the same live path as the aliases.
    state.set_fallback_model(eff.fallback_model.as_deref());
    // Capacity or aliases may have changed what can be dispatched.
    state.notify.notify_one();
}

/// Re-read `appconf.yaml` and apply it with the UI's changes on top: models,
/// every live setting and the backend list. Returns the number of models.
pub fn reload(state: &Arc<AppState>) -> Result<usize, String> {
    let n = crate::control::reload_model_config(state)?;
    let cfg = crate::config::load_config(&state.model_config_path)?;
    let (eff, list, fixed) = {
        let mut layers = state.config.lock_or_recover();
        layers.file = cfg;
        (
            layers.effective(),
            layers.backend_list(),
            layers.backends_from_cli,
        )
    };
    apply(state, &eff);
    if !fixed {
        apply_backends(state, &list);
    }
    // The scheduler picks up the new file too (design D7): the tunables are
    // pushed into every live engine, and the per-backend `scheduler:` pins
    // rode into the backend list above — the next probe re-resolves them.
    state.scheduler.set_settings(eff.scheduler.clone().unwrap_or_default());
    state.scheduler.set_enabled(true);
    Ok(n)
}

/// Where a store file named in the settings (`tenants_file`, `models_file`)
/// lives.
///
/// An absolute path is used as given. A relative one is resolved from
/// `config_dir`, the folder holding `appconf.yaml`, so the whole
/// configuration — store files and the request log alike — lives in one
/// folder no matter where the proxy was started. Older layouts kept these
/// files in the working directory (`cwd`): when the file exists there and not
/// next to the config, that copy is used, and the second value is true so the
/// caller can say so.
pub fn store_path(name: &str, config_dir: &Path, cwd: &Path) -> (PathBuf, bool) {
    let p = Path::new(name);
    if p.is_absolute() {
        return (p.to_path_buf(), false);
    }
    let preferred = config_dir.join(p);
    let legacy = cwd.join(p);
    if !preferred.exists() && legacy.exists() && preferred != legacy {
        (legacy, true)
    } else {
        (preferred, false)
    }
}

/// An environment setting under its current `LLMHERD_*` name, or else under
/// the name it had before the project was renamed from ollamaMQ
/// (`OLLAMA_MQ_*`). Returns the value and the name it was found under, so the
/// UI can say where a locked value comes from and the caller can warn that
/// the old name is deprecated. Empty values count as unset. `lookup` is
/// `std::env::var` in the daemon; tests pass a map.
pub fn env_compat(
    new: &'static str,
    old: &'static str,
    lookup: impl Fn(&str) -> Option<String>,
) -> Option<(String, &'static str)> {
    let get = |k: &str| lookup(k).filter(|v| !v.is_empty());
    get(new).map(|v| (v, new)).or_else(|| get(old).map(|v| (v, old)))
}

/// One-time rename of a state file written under the project's former name:
/// when `<dir>/<new>` does not exist and `<dir>/<old>` does, the old file
/// becomes the new one, and so do its rotated siblings (`<old>.1`, `<old>.2`,
/// …). Returns a note per file moved, for the startup log. Nothing moves when
/// the new file is already there: the old one is then left alone, not merged.
pub fn adopt_legacy_file(dir: &Path, old: &str, new: &str) -> Vec<String> {
    let mut notes = Vec::new();
    if dir.join(new).exists() || !dir.join(old).exists() {
        return notes;
    }
    let mut moves = vec![(dir.join(old), dir.join(new))];
    if let Ok(entries) = std::fs::read_dir(dir) {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if let Some(suffix) = name.strip_prefix(old).filter(|s| s.starts_with('.')) {
                moves.push((e.path(), dir.join(format!("{new}{suffix}"))));
            }
        }
    }
    for (from, to) in moves {
        if to.exists() {
            continue;
        }
        match std::fs::rename(&from, &to) {
            Ok(()) => notes.push(format!("renamed {} to {} (project renamed from ollamaMQ)", from.display(), to.display())),
            Err(e) => notes.push(format!("could not rename {} to {}: {e}", from.display(), to.display())),
        }
    }
    notes
}

/// The folder of the config file; `.` for a bare file name.
pub fn config_dir(config_file: &str) -> PathBuf {
    match Path::new(config_file).parent() {
        Some(d) if !d.as_os_str().is_empty() => d.to_path_buf(),
        _ => PathBuf::from("."),
    }
}

/// One-time upgrade from the old side stores: a leftover `settings.json`
/// (the web UI's overlay) and `admin.json` (password changed in the UI) are
/// merged into `appconf.yaml` — the overlay outranks the file, as before —
/// written back (the original kept as `appconf.yaml.bak`) and renamed to
/// `.bak`. Does nothing when the config file itself does not exist.
pub fn merge_legacy_stores(config_file: &str, mut cfg: AppConfig) -> Result<AppConfig, String> {
    if !Path::new(config_file).exists() {
        return Ok(cfg);
    }
    let dir = config_dir(config_file);
    let mut merged = false;

    if let Some(path) = legacy_store(&dir, "settings.json") {
        #[derive(serde::Deserialize)]
        struct OldOverlay {
            #[serde(default)]
            settings: Settings,
            #[serde(default)]
            backends: Option<Vec<Backend>>,
        }
        let text = std::fs::read_to_string(&path)
            .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        let old: OldOverlay = serde_json::from_str(&text)
            .map_err(|e| format!("cannot parse {}: {e}", path.display()))?;
        cfg.settings = cfg.settings.overlay(&old.settings);
        if let Some(backends) = old.backends {
            cfg.backends = backends;
        }
        retire(&path)?;
        merged = true;
        info!("Migrated {} into {config_file}", path.display());
    }
    if let Some(path) = legacy_store(&dir, "admin.json") {
        #[derive(serde::Deserialize)]
        struct OldAdmin {
            username: String,
            password_hash: String,
        }
        let text = std::fs::read_to_string(&path)
            .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        let old: OldAdmin = serde_json::from_str(&text)
            .map_err(|e| format!("cannot parse {}: {e}", path.display()))?;
        let web = cfg.settings.web_ui.get_or_insert_with(Default::default);
        web.username = Some(old.username);
        web.password_hash = Some(old.password_hash);
        retire(&path)?;
        merged = true;
        info!("Migrated {} into {config_file}", path.display());
    }

    if merged {
        // An old overlay could hold values that never passed today's checks;
        // failing loudly beats running on quietly broken settings.
        cfg.settings.validate().map_err(|e| format!("merged config is invalid: {e}"))?;
        crate::config_store::save(Path::new(config_file), &cfg)?;
    }
    Ok(cfg)
}

/// A legacy store file, resolved like every store file (config folder first,
/// then the working directory).
fn legacy_store(config_dir: &Path, name: &str) -> Option<PathBuf> {
    let (path, _) = store_path(name, config_dir, Path::new(""));
    path.exists().then_some(path)
}

fn retire(path: &Path) -> Result<(), String> {
    let mut bak = path.as_os_str().to_owned();
    bak.push(".bak");
    std::fs::rename(path, PathBuf::from(bak))
        .map_err(|e| format!("cannot rename {}: {e}", path.display()))
}

/// `http://host:port`, no trailing slash; `http://` added when missing.
pub fn normalize_url(url: &str) -> String {
    let trimmed = url.trim().trim_end_matches('/');
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        trimmed.to_string()
    } else {
        format!("http://{trimmed}")
    }
}

/// Make the running backends match `list`: new URLs are added, existing ones
/// get their name, token, kind and enabled state. Backends missing from the
/// list are turned off until the next restart drops them (requests in flight
/// refer to backends by position, so none can be removed while running).
pub fn apply_backends(state: &Arc<AppState>, list: &[Backend]) {
    let models = state.model_config.lock_or_recover().clone();
    let mut backends = state.backends.lock_or_recover();
    let wanted: HashSet<String> = list.iter().map(|b| normalize_url(&b.url)).collect();
    for entry in list {
        let url = normalize_url(&entry.url);
        let idx = match backends.iter().position(|b| b.url == url) {
            Some(i) => i,
            None => {
                let declared =
                    crate::control::declared_models_for(std::slice::from_ref(&url), &models);
                info!("Backend {} added", url);
                backends.push(BackendStatus::new(
                    url.clone(),
                    None,
                    declared.into_iter().next().unwrap_or_default(),
                ));
                backends.len() - 1
            }
        };
        let b = &mut backends[idx];
        b.name = entry
            .name
            .clone()
            .map(|n| n.trim().to_string())
            .filter(|n| !n.is_empty());
        b.token = entry.token.clone().filter(|t| !t.is_empty());
        // The scheduler pin rides the list (design D7): a reload re-resolves
        // each backend's mode from the new file on the next probe.
        b.scheduler_mode = entry.scheduler;
        b.redact_log = entry.redact_log;
        if let Some(pinned) = crate::dispatcher::ApiSet::from_kind(entry.kind.as_deref()) {
            b.forced_api = pinned;
            b.api_type = pinned;
        } else if b.forced_api != crate::dispatcher::ApiSet::EMPTY {
            // Pin removed: let the next probe classify it.
            b.forced_api = crate::dispatcher::ApiSet::EMPTY;
        }
        set_disabled(b, entry.disabled);
    }
    for b in backends.iter_mut().filter(|b| !wanted.contains(&b.url)) {
        set_disabled(b, true);
    }
    drop(backends);
    crate::dispatcher::clear_affinity(state);
    crate::dispatcher::clear_listing_cache(state);
    state.notify.notify_one();
}

fn set_disabled(b: &mut BackendStatus, disabled: bool) {
    if disabled && !b.disabled {
        info!("Backend {} disabled", b.url);
        b.is_online = false;
    } else if !disabled && b.disabled {
        info!("Backend {} enabled; probing it", b.url);
    }
    b.disabled = disabled;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `LLMHERD_*` wins; the pre-rename `OLLAMA_MQ_*` name is the fallback and
    /// is reported as the source, so the caller can warn about it.
    #[test]
    fn env_compat_prefers_the_new_name_and_falls_back_to_the_old() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| pairs.iter().find(|(n, _)| *n == k).map(|(_, v)| v.to_string())
        };
        let (new, old) = ("LLMHERD_X", "OLLAMA_MQ_X");
        assert_eq!(env_compat(new, old, env(&[("LLMHERD_X", "a"), ("OLLAMA_MQ_X", "b")])), Some(("a".into(), new)));
        assert_eq!(env_compat(new, old, env(&[("OLLAMA_MQ_X", "b")])), Some(("b".into(), old)));
        assert_eq!(env_compat(new, old, env(&[("LLMHERD_X", ""), ("OLLAMA_MQ_X", "b")])), Some(("b".into(), old)));
        assert_eq!(env_compat(new, old, env(&[])), None);
    }

    /// An old state file and its rotated siblings take the new name; a new
    /// file already in place leaves the old one untouched.
    #[test]
    fn adopt_legacy_file_renames_once() {
        let dir = std::env::temp_dir().join(format!("llmherd-adopt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("ollamamq-activity.jsonl"), "a").unwrap();
        std::fs::write(dir.join("ollamamq-activity.jsonl.1"), "b").unwrap();
        std::fs::write(dir.join("ollamamq-activity.jsonlx"), "c").unwrap();
        let notes = adopt_legacy_file(&dir, "ollamamq-activity.jsonl", "llmherd-activity.jsonl");
        assert_eq!(notes.len(), 2, "{notes:?}");
        assert_eq!(std::fs::read_to_string(dir.join("llmherd-activity.jsonl")).unwrap(), "a");
        assert_eq!(std::fs::read_to_string(dir.join("llmherd-activity.jsonl.1")).unwrap(), "b");
        assert!(dir.join("ollamamq-activity.jsonlx").exists(), "a look-alike name is not a sibling");
        assert!(!dir.join("ollamamq-activity.jsonl").exists());

        std::fs::write(dir.join("ollamamq-usage.json"), "old").unwrap();
        std::fs::write(dir.join("llmherd-usage.json"), "new").unwrap();
        assert!(adopt_legacy_file(&dir, "ollamamq-usage.json", "llmherd-usage.json").is_empty());
        assert_eq!(std::fs::read_to_string(dir.join("ollamamq-usage.json")).unwrap(), "old");
        assert!(adopt_legacy_file(&dir, "missing.json", "also-missing.json").is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A crash should cost the last few seconds of a conversation, not the last
    /// minute — and the default has to stay inside `validate()`'s floor.
    #[test]
    fn the_conversation_log_flushes_after_five_seconds_by_default() {
        assert_eq!(defaults().request_log_flush_secs, Some(5));
        defaults().validate().expect("the defaults validate");
    }

    /// The Activity retention knobs: defaults validate, `validate` rejects
    /// broken values, and `apply` carries them onto the live stats (the
    /// Overview clamp and the prune caps).
    #[test]
    fn history_retention_defaults_apply_and_validates() {
        assert_eq!(defaults().history_hours, Some(24));
        assert_eq!(defaults().history_max_records, Some(50_000));
        defaults().validate().expect("defaults validate");
        let bad = Settings {
            history_hours: Some(0),
            ..defaults()
        };
        let err = bad.validate().expect_err("zero hours must not validate");
        assert!(err.contains("history_hours"), "{err}");
        let bad = Settings {
            history_max_records: Some(50),
            ..defaults()
        };
        let err = bad.validate().expect_err("50 records must not validate");
        assert!(err.contains("history_max_records"), "{err}");

        let eff = Settings {
            history_hours: Some(48),
            history_max_records: Some(10_000),
            ..defaults()
        };
        let state = Arc::new(AppState::new(
            vec![("http://a:1".to_string(), None)],
            5,
            86400,
            60,
            1,
            "appconf.yaml".into(),
            Vec::new(),
            crate::convlog::ConvLogger::disabled(),
            65_536,
            512 * 1024 * 1024,
        ));
        apply(&state, &eff);
        assert_eq!(state.stats.history_hours(), 48);
        // The count cap bites immediately at the configured size.
        state.stats.set_history(48, 2);
        for at_ms in [1, 2, 3] {
            state.stats.record(crate::stats::Finished {
                at_ms,
                tenant: "a".into(),
                key: "none".into(),
                model: "m".into(),
                backend: None,
                outcome: "ok",
                session: None,
                session_label: None,
                priority: "normal",
                rid: None,
                tools: vec![],
                queue_wait: None,
                stage: Default::default(),
                timing: Default::default(),
                session_key: None,
                kind: None,
                link: None,
            });
        }
        assert_eq!(
            state.stats.finished_since(0).iter().map(|f| f.at_ms).collect::<Vec<_>>(),
            vec![2, 3],
            "the oldest record falls out at the configured cap"
        );
    }

    /// A backend's capture switch follows the file, in both directions.
    #[test]
    fn backends_apply_carries_the_capture_switch() {
        let state = Arc::new(AppState::new(
            vec![("http://a:1".to_string(), None)],
            5,
            86400,
            60,
            1,
            "appconf.yaml".into(),
            Vec::new(),
            crate::convlog::ConvLogger::disabled(),
            65_536,
            512 * 1024 * 1024,
        ));
        let list = [Backend {
            url: "http://a:1".into(),
            name: None,
            disabled: false,
            token: None,
            kind: None,
            redact_log: true,
            scheduler: None,
        }];
        apply_backends(&state, &list);
        assert!(state.backends.lock_or_recover()[0].redact_log);
        apply_backends(
            &state,
            &[Backend {
                redact_log: false,
                ..list[0].clone()
            }],
        );
        assert!(!state.backends.lock_or_recover()[0].redact_log);
    }

    /// The autopin switch reaches the live tenant store: off nothing enrols,
    /// on a `<tenant>:<label>` key does, and an apply with off stops further
    /// enrolments without hiding the enrolled key.
    #[test]
    fn label_autopin_applies_to_tenant_store() {
        let state = Arc::new(AppState::new(
            vec![("http://a:1".to_string(), None)],
            5,
            86400,
            60,
            1,
            "appconf.yaml".into(),
            Vec::new(),
            crate::convlog::ConvLogger::disabled(),
            65_536,
            512 * 1024 * 1024,
        ));
        state
            .tenants
            .lock_or_recover()
            .create_tenant("alice", "")
            .unwrap();

        let mut eff = defaults();
        apply(&state, &eff);
        assert_eq!(
            state.tenants.lock_or_recover().resolve("alice:laptop"),
            None
        );

        eff.label_autopin = Some(true);
        apply(&state, &eff);
        let r = state
            .tenants
            .lock_or_recover()
            .resolve("alice:laptop")
            .unwrap();
        assert_eq!(r.tenant, "alice");
        assert_eq!(r.key_label, "laptop");

        eff.label_autopin = Some(false);
        apply(&state, &eff);
        // The enrolled key is a normal key: it keeps resolving exactly.
        assert_eq!(
            state
                .tenants
                .lock_or_recover()
                .resolve("alice:laptop")
                .unwrap()
                .tenant,
            "alice"
        );
        assert_eq!(
            state.tenants.lock_or_recover().resolve("alice:tablet"),
            None
        );
    }

    #[test]
    fn precedence_is_cli_then_file() {
        let mut l = Layers::default();
        l.file.settings.timeout = Some(100);
        l.file.settings.stuck_timeout = Some(30);
        l.file.settings.port = Some(9000);
        l.pinned.port = Some(9100);
        l.pinned_by.insert("port", "--port".into());

        let e = l.effective();
        assert_eq!(e.timeout, Some(100));
        assert_eq!(e.stuck_timeout, Some(30));
        assert_eq!(e.port, Some(9100));
        assert_eq!(l.source("timeout"), ("file", None));
        assert_eq!(l.source("stuck_timeout"), ("file", None));
        assert_eq!(l.source("port"), ("cli", Some("--port".into())));
        assert_eq!(l.source("max_queued_bytes"), ("default", None));
    }

    #[test]
    fn restart_pending_lists_only_startup_settings() {
        let mut l = Layers::default();
        l.startup = l.effective();
        l.file.settings.timeout = Some(5);
        l.file.settings.max_body_bytes = Some(2048);
        assert_eq!(l.restart_pending(), vec!["max_body_bytes"]);
    }

    #[test]
    fn store_files_live_next_to_the_config() {
        let root = std::env::temp_dir().join(format!("omq-paths-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (cfg, cwd) = (root.join("config"), root.join("data"));
        std::fs::create_dir_all(&cfg).unwrap();
        std::fs::create_dir_all(&cwd).unwrap();

        // New setup: nothing anywhere yet -> next to the config.
        assert_eq!(
            store_path("tenants.json", &cfg, &cwd),
            (cfg.join("tenants.json"), false)
        );
        // Old layout: the file is only in the working directory -> keep using it.
        std::fs::write(cwd.join("tenants.json"), "{}").unwrap();
        assert_eq!(
            store_path("tenants.json", &cfg, &cwd),
            (cwd.join("tenants.json"), true)
        );
        // Moved next to the config: that copy wins.
        std::fs::write(cfg.join("tenants.json"), "{}").unwrap();
        assert_eq!(
            store_path("tenants.json", &cfg, &cwd),
            (cfg.join("tenants.json"), false)
        );
        // Absolute paths are taken as given.
        assert_eq!(
            store_path("/x/y.json", &cfg, &cwd),
            (PathBuf::from("/x/y.json"), false)
        );
        // Config in the working directory: one place, never "legacy".
        assert_eq!(
            store_path("tenants.json", &cwd, &cwd),
            (cwd.join("tenants.json"), false)
        );
        let _ = std::fs::remove_dir_all(&root);

        assert_eq!(config_dir("/config/appconf.yaml"), PathBuf::from("/config"));
        assert_eq!(config_dir("appconf.yaml"), PathBuf::from("."));
        assert_eq!(config_dir("conf/app.yaml"), PathBuf::from("conf"));
    }

    #[test]
    fn log_path_keeps_a_running_install_on_its_file() {
        // The request log follows the store-file rule: the default bare name
        // resolves next to appconf.yaml — but an install whose log already
        // lives in the working directory keeps using it, so an upgrade never
        // splits a rotation chain across folders.
        let root = std::env::temp_dir().join(format!("omq-logpath-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (cfg, cwd) = (root.join("config"), root.join("data"));
        std::fs::create_dir_all(&cfg).unwrap();
        std::fs::create_dir_all(&cwd).unwrap();
        // Fresh install: the default name lands next to the config.
        assert_eq!(
            store_path("llmherd-requests.jsonl", &cfg, &cwd),
            (cfg.join("llmherd-requests.jsonl"), false)
        );
        // Running install: the log in the old working directory keeps winning.
        std::fs::write(cwd.join("llmherd-requests.jsonl"), "{}").unwrap();
        assert_eq!(
            store_path("llmherd-requests.jsonl", &cfg, &cwd),
            (cwd.join("llmherd-requests.jsonl"), true)
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn legacy_stores_merge_into_appconf() {
        let root = std::env::temp_dir().join(format!("omq-merge-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let conf = root.join("appconf.yaml");
        std::fs::write(
            &conf,
            "settings:\n  timeout: 300\nbackends:\n  - http://a:1\n",
        )
        .unwrap();
        std::fs::write(
            root.join("settings.json"),
            r#"{"settings":{"timeout":100,"allow_all_routes":true},"backends":[{"url":"http://b:2","name":"B"}]}"#,
        )
        .unwrap();
        std::fs::write(
            root.join("admin.json"),
            r#"{"username":"boss","password_hash":"$argon2id$v=19$m=1,t=1,p=1$c2FsdA$hash","changed_at_ms":1}"#,
        )
        .unwrap();

        let cfg = merge_legacy_stores(conf.to_str().unwrap(), crate::config::load_config(conf.to_str().unwrap()).unwrap())
            .unwrap();
        // The old overlay outranked the file, so its values survive.
        assert_eq!(cfg.settings.timeout, Some(100));
        assert_eq!(cfg.settings.allow_all_routes, Some(true));
        assert_eq!(cfg.backends.len(), 1);
        assert_eq!(cfg.backends[0].url, "http://b:2");
        let web = cfg.settings.web_ui.clone().unwrap();
        assert_eq!(web.username.as_deref(), Some("boss"));
        assert!(web.password_hash.is_some());

        // The merged result is on disk, the originals retired, the original
        // file kept as the undo backup.
        let on_disk = crate::config::load_config(conf.to_str().unwrap()).unwrap();
        assert_eq!(on_disk.settings.timeout, Some(100));
        assert!(!root.join("settings.json").exists() && root.join("settings.json.bak").exists());
        assert!(!root.join("admin.json").exists() && root.join("admin.json.bak").exists());
        assert!(root.join("appconf.yaml.bak").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn urls_are_normalized() {
        assert_eq!(normalize_url("10.0.0.1:8000/"), "http://10.0.0.1:8000");
        assert_eq!(normalize_url(" https://a.b "), "https://a.b");
    }
}
