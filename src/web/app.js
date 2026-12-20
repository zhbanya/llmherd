// llmherd web UI — the dashboard: live proxy state plus tenant/API-key
// management. No framework, no build step: the server embeds this file.
//
// Every second the page polls `api/state` (plus logs/tenants when the open
// page needs them) and re-renders only regions whose HTML actually changed.
// Inputs live in dialogs or static toolbars, so re-renders never eat a
// half-typed value.
'use strict';

const POLL_MS = 1000;
const MODEL_LIMIT = 12;      // models shown per expanded backend before "show all"
// The Usage page's groupings, in the order its controls show them
// (`what` fills "Tokens by …", `head` titles the table's first column, `panel`
// titles the table panel). Declared here because `S` reads them through
// storedUsage() below.
// The queue identity is a `tenant` here, on the Tenants page and in the metrics
// label alike; the endpoint keeps its `user` / `userkey` grouping names.
const US_GROUP_LABEL = {
  user: { what: 'tenant', head: 'Tenant', panel: 'Tenants' },
  userkey: { what: 'tenant + label', head: 'Tenant + label', panel: 'Tenant + label' },
  model: { what: 'model', head: 'Model', panel: 'Models' },
  backend: { what: 'backend', head: 'Backend', panel: 'Backends' },
  day: { what: 'day', head: 'Day', panel: 'Days' },
};
// The calendar periods the Filters dialog offers beside the rolling presets.
// Declared here because `S` reads them through storedFilters() below.
const FCALENDAR = ['week', 'month', 'all'];

const S = {
  page: 'overview',
  state: null,
  logs: [],
  logsMeta: null,            // the /api/logs envelope around S.logs (chain reach, indexing)
  capture: null,             // { log, path, indexing, chain_back_ms } from api/capture
  logGroup: 'session',       // Logs page: one row per conversation, or per request
  tenants: [],
  expanded: new Set(),       // backend URLs with their model list open
  showAll: new Set(),        // backend URLs showing every model
  revealed: new Set(),       // key ids shown unmasked
  openTenants: new Set(),    // registered tenants whose key rows are shown
  demoTenantsSeeded: false,  // demo mode opens them all once, for static renders
  tenantFilter: 'all',       // all | registered | unregistered
  modelPolicy: null,         // { mode, rules, priorities } from api/models
  modelsTab: storedModelsTab(), // the Models page tab: backends | models | aliases
  openModels: new Set(),     // model names whose per-backend rows are shown on the Models tab
  overview: null,            // api/overview for the chosen window and filters
  filters: storedFilters(),  // the filter modal's selection (time, identity, lists)
  us: storedUsage(),         // Usage page: how rows group and split (the scope is shared Filters)
  usage: null,               // api/usage: the payload the Usage page renders
  reqShow: storedReqShow(),  // the Activity list: active rows only, or the window too
  tlGroup: storedTlGroup(),  // the Activity graph: rows grouped by backend, or by user
  tlLab: storedTlLab(),      // the Activity name column in px (null = stylesheet default)
  tlDrag: false,             // true while the name column is being dragged
  hoverKey: null,            // Activity: the conversation the pointer is on (graph ⇄ list)
  collapsed: storedCollapsed(),// conversation headers the operator folded shut
  pins: {},                // session tag -> operator-pinned priority level
  colorOf: new Map(),        // tenant id -> colour slot 1..4
  settings: null,            // api/settings
  setTab: 'limits',          // the open Settings tab (a SET_GROUPS slug)
  draft: new Map(),          // unsaved settings: name -> value (null = reset)
  formShown: false,          // settings form drawn since entering the page
  revealToken: null,         // a generated metrics token, shown until saved
  me: null,                  // api/me: user and where the password comes from
  reviews: [],               // api/reviews: every review, newest first (summaries)
  reviewsEnabled: null,      // settings.review.enabled, as the list reports it
  reviewCfg: null,           // api/review-prompts: default model, quiet time, library
  autoRules: null,           // api/review-rules: the standing auto-review rules
  reviewSel: null,           // the review shown in the detail pane
  reviewOpen: false,         // the detail replaced the list (`#reviews/<id>`)
  reviewFull: new Map(),     // review id -> its full record (answer, prompt text)
  reviewLoading: null,       // the id being fetched, so a poll does not ask twice
  online: true,
};

/** A stored epoch-ms end; anything that is not a positive number is no end. */
const msEnd = v => { const n = +v; return v !== null && v !== '' && Number.isFinite(n) && n > 0 ? Math.floor(n) : null; };

/** The filter modal's selection from the last visit (per browser); the old
 *  per-window and per-tenant storage keys fold into it. `win` is a rolling
 *  preset (`5m`…`48h`, or a typed `90m`), a calendar period (`week`, `month`,
 *  `all`) or `custom`, which carries `from`/`to` epoch ms. */
function storedFilters() {
  const d = { win: '15m', mode: 'tenant', tenants: [], backends: [], models: [], priority: [], from: null, to: null };
  try {
    const j = JSON.parse(localStorage.getItem('omq.filters') || 'null');
    if (j && typeof j === 'object') {
      const s = { ...d, ...j, tenants: [...(j.tenants || [])], backends: [...(j.backends || [])], models: [...(j.models || [])], priority: [...(j.priority || [])] };
      if (!FCALENDAR.includes(s.win) && s.win !== 'custom' && !/^\d+(m|h)$/.test(s.win || '')) s.win = '15m';
      s.from = msEnd(j.from);
      s.to = msEnd(j.to);
      // A custom window missing an end, or running backwards, asks for nothing
      // and would label the dashboard with a range nobody picked: it falls back
      // to the default window, exactly as a torn stored Usage range does.
      if (s.win === 'custom' && (!s.from || !s.to || s.to <= s.from)) { s.win = '15m'; s.from = s.to = null; }
      return s;
    }
    const w = localStorage.getItem('omq.window');
    const c = localStorage.getItem('omq.tenant');
    return { ...d, win: ['5m', '15m', '30m', '1h', '24h', '48h'].includes(w) ? w : '15m', tenants: c ? [c] : [] };
  } catch { /* storage blocked */ }
  return d;
}

/** The Models page tab from the last visit (per browser). */
function storedModelsTab() {
  try {
    const t = localStorage.getItem('omq.modelsTab');
    if (t === 'models' || t === 'aliases') return t;
  } catch { /* storage blocked */ }
  return 'backends';
}

/** The Requests toggle from the last visit (per browser). */
function storedReqShow() {
  try {
    if (localStorage.getItem('omq.reqShow') === 'all') return 'all';
  } catch { /* storage blocked */ }
  return 'active';
}

/** The Activity grouping from the last visit (per browser). */
function storedTlGroup() {
  try {
    if (localStorage.getItem('omq.tlGroup') === 'user') return 'user';
  } catch { /* storage blocked */ }
  return 'backend';
}

/** The Activity name column dragged to, in px; anything unusable is the default. */
function storedTlLab() {
  try {
    const n = +localStorage.getItem('omq.tlLab');
    return n >= 110 ? n : null;
  } catch { /* storage blocked */ }
  return null;
}

/** The Usage page's grouping choice from the last visit (per browser). The
 *  period, custom dates and entity filters it used to store live in the shared
 *  Filters now: an older stored shape simply folds to the defaults. */
function storedUsage() {
  const d = { group: 'user', split: '' };
  try {
    const j = JSON.parse(localStorage.getItem('omq.us') || 'null');
    if (j && typeof j === 'object') {
      return {
        group: Object.keys(US_GROUP_LABEL).includes(j.group) ? j.group : d.group,
        split: j.split === 'day' ? 'day' : '',   // day is the only split there is
      };
    }
  } catch { /* storage blocked */ }
  return d;
}

/** Session tags folded shut in Threads, per browser. */
function storedCollapsed() {
  try { return new Set(JSON.parse(localStorage.getItem('omq.collapsed') || '[]')); } catch { /* storage blocked */ }
  return new Set();
}

// ---------------------------------------------------------------- utilities

const $ = (sel, root = document) => root.querySelector(sel);
const $$ = (sel, root = document) => [...root.querySelectorAll(sel)];

function esc(v) {
  return String(v ?? '').replace(/[&<>"']/g, c => ({
    '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;',
  })[c]);
}

const fmtNum = n => (n ?? 0).toLocaleString('en-US');
const hostOf = url => String(url).replace(/^https?:\/\//, '');

/** The backend with this URL or `host:port` label, from the last poll. */
const bkFind = urlOrLabel => S.state?.backends.find(b => hostOf(b.url) === hostOf(urlOrLabel));

/** A backend's display name: its configured name, else `host:port`. */
const bkName = urlOrLabel => bkFind(urlOrLabel)?.name || hostOf(urlOrLabel);

/**
 * A backend for display. Named: the name, with the address beside it
 * (`addr`) or on hover. Unnamed: the address.
 */
function bkCell(urlOrLabel, addr = false) {
  const label = hostOf(urlOrLabel);
  const name = bkFind(urlOrLabel)?.name;
  if (!name) return `<span class="bk-url">${esc(label)}</span>`;
  return `<span class="bk-name" title="${esc(label)}">${esc(name)}</span>${addr ? `<span class="bk-addr">${esc(label)}</span>` : ''}`;
}

function fmtAgo(ms) {
  if (!ms) return 'never';
  const s = Math.max(0, Math.round((Date.now() - ms) / 1000));
  if (s < 5) return 'just now';
  if (s < 60) return `${s}s ago`;
  if (s < 3600) return `${Math.floor(s / 60)}m ago`;
  if (s < 86400) return `${Math.floor(s / 3600)}h ago`;
  return `${Math.floor(s / 86400)}d ago`;
}

/** Seconds as `12.3s` or `4m 05s`. */
function fmtDur(s) {
  if (s < 60) return `${s.toFixed(1)}s`;
  const m = Math.floor(s / 60);
  return `${m}m ${String(Math.floor(s % 60)).padStart(2, '0')}s`;
}

function fmtTime(ms) {
  const d = new Date(ms);
  const p = n => String(n).padStart(2, '0');
  return `${p(d.getHours())}:${p(d.getMinutes())}:${p(d.getSeconds())}`;
}

const fmtDate = ms => new Date(ms).toLocaleDateString('en-CA');

function maskKey(k) {
  if (k.length <= 12) return '•'.repeat(k.length);
  return `${k.slice(0, 4)}••••••••${k.slice(-4)}`;
}

/** Set innerHTML only when it changed, so idle polls don't touch the DOM. */
function setHTML(el, html) {
  if (!el) return;
  if (el._html !== html) {
    el.innerHTML = html;
    el._html = html;
    labelCells(el);
  }
}

/**
 * Copy each table's header text onto its cells as `data-label`. On phones
 * the CSS turns rows into stacked cards and shows these as the field names.
 */
function labelCells(root) {
  for (const table of root.querySelectorAll('table')) {
    const head = table.querySelector('tr:has(> th)');
    if (!head) continue;
    const names = [...head.children].map(th => th.textContent.trim());
    for (const tr of table.querySelectorAll('tr')) {
      if (tr === head) continue;
      // The first cell is the card's title and action cells stand alone,
      // so neither gets a label.
      [...tr.children].forEach((td, i) => {
        if (i > 0 && names[i] && !td.hasAttribute('colspan') && !td.classList.contains('actions')) {
          td.dataset.label = names[i];
        }
      });
    }
  }
}

const isPhone = () => matchMedia('(max-width: 720px)').matches;

/* The collapsed rail is a per-browser view choice, stored like the other
   ones (omq.lv, omq.reqShow). Desktop only: a phone gets the off-canvas
   drawer, whose opening nav-close already owns. */
function railCollapsed() {
  try { return localStorage.getItem('omq.navCollapsed') === '1'; } catch { return false; }
}
function setRailCollapsed(on) {
  document.body.classList.toggle('nav-collapsed', on);
  const b = $('.brand-collapse');
  const label = on ? 'Expand menu' : 'Collapse menu';
  b.innerHTML = ico(on ? 'chevron-right' : 'chevron-left');
  b.setAttribute('aria-label', label);
  b.title = label;
  try { localStorage.setItem('omq.navCollapsed', on ? '1' : '0'); } catch { /* storage blocked */ }
}

function setNav(open) {
  document.body.classList.toggle('nav-open', open);
  $('#nav-toggle').setAttribute('aria-expanded', String(open));
}

function toast(text, ok = true) {
  const t = document.createElement('div');
  t.className = 'flash flash-' + (ok ? 'success' : 'error');
  t.textContent = text;
  $('#toasts').appendChild(t);
  setTimeout(() => t.remove(), 5000);
}

async function copyText(text) {
  try {
    await navigator.clipboard.writeText(text);
  } catch {
    // Clipboard API needs a secure context; plain-http LAN access falls back.
    const ta = document.createElement('textarea');
    ta.value = text;
    document.body.appendChild(ta);
    ta.select();
    document.execCommand('copy');
    ta.remove();
  }
  toast('Copied to clipboard');
}

// ---------------------------------------------------------------------- API

const DEMO = new URLSearchParams(location.search).has('demo');

/** Where a lost session goes: sign in, then come back to this exact view.
 *  Shared because the log poll cannot go through `api()` (a 304 has no body to
 *  read) and must still take the same route the rest of the UI takes. */
function toLogin() {
  location.href = 'login?next=' + encodeURIComponent(location.pathname + location.hash);
}

/** A failed response as the error an operator reads: the server's own message
 *  when it sent one, the bare status when it did not. The status rides along so
 *  a caller can tell "that log is gone" from "the log could not be read". */
async function responseError(res, text) {
  let data = null;
  try { data = text ? JSON.parse(text) : null; } catch { data = text; }
  const e = new Error((data && data.error) || text || `${res.status} ${res.statusText}`);
  e.status = res.status;
  return e;
}

async function api(method, path, body) {
  if (DEMO) return window.DemoApi.handle(method, path, body);
  const opts = { method, headers: { 'X-Llmherd-UI': '1' } };
  if (body !== undefined) {
    opts.headers['Content-Type'] = 'application/json';
    opts.body = JSON.stringify(body);
  }
  const res = await fetch('api/' + path, opts);
  if (res.status === 401) {
    // Session expired or signed out elsewhere: sign in, then come back here.
    toLogin();
    throw new Error('sign in required');
  }
  const text = await res.text();
  if (!res.ok) throw await responseError(res, text);
  let data = null;
  try { data = text ? JSON.parse(text) : null; } catch { data = text; }
  return data;
}

/** The Logs window in its `since` form: everything the filter window covers,
 *  at whatever length that takes — the list is the window, retention is the
 *  only limit. A calendar period asks from its local midnight; a custom
 *  interval asks from its own start and trims the tail in the browser (the
 *  endpoint has no `until`). The change-tag dance rides along: a poll that
 *  changed nothing is a 304 and returns null, and the caller keeps the list it
 *  already has. (Not routed through api(): a 304 has no body, and api() reads
 *  bodies.) */
let logsTag = null, logsTagWin = null;
async function fetchLogs() {
  const f = S.filters, win = f.win || '';
  let span = null, tag = win;
  if (FCALENDAR.includes(win) || win === 'custom') {
    span = scopeSpan();
    // The custom ends are part of the window's identity: two different picks
    // that happen to be the same length are different questions.
    if (win === 'custom') tag = `custom|${span.from}|${span.to}`;
  }
  // The `win` parameter is the window identity the server hashes into the
  // change-tag. A calendar period's end slides with the poll tick but its
  // start is fixed, so it travels as the start; a custom interval's ends are
  // both fixed, so its width tells two same-length picks apart.
  const winId = span ? (win === 'custom' ? span.to - span.from : span.from) : winMs(win);
  const since = Math.floor(span ? span.from : nowish() - winMs(win));
  const q = `since=${since}&win=${winId}`;
  if (DEMO) return window.DemoApi.handle('GET', `logs?${q}`);
  const headers = { 'X-Llmherd-UI': '1' };
  // Keyed on the window, not on `since`: `since` slides forward every poll, and
  // a tag that has to be re-fetched because it was asked one second later is
  // worthless. The server's tag describes the window's content (rows in it and
  // their newest stamp), so "unchanged since you last asked for THIS window" is
  // exactly what a 304 means here. Any other window re-asks from scratch.
  if (logsTag && logsTagWin === tag) headers['If-None-Match'] = logsTag;
  const res = await fetch(`api/logs?${q}`, { headers });
  if (res.status === 401) { toLogin(); throw new Error('sign in required'); }
  if (res.status === 304) return null;              // nothing changed; keep the list
  const text = await res.text();
  if (!res.ok) throw await responseError(res, text);
  logsTag = res.headers.get('ETag');
  logsTagWin = tag;
  return JSON.parse(text);
}

/** Run a mutating call, toast the outcome, refresh right away. */
async function act(method, path, body, okText) {
  try {
    const r = await api(method, path, body);
    if (okText) toast(typeof okText === 'function' ? okText(r) : okText);
    await poll();
    return r;
  } catch (e) {
    toast(e.message, false);
    return undefined;
  }
}

/** The Overview request: window and filter scope (see the Filters modal).
 *  A rolling preset sends its own name, a calendar period sends `24 h` — the
 *  most the Overview may ever draw — and a custom interval sends its ends and
 *  reads the clamped ones back off the answer. */
function overviewPath() {
  const f = S.filters;
  // A torn custom interval, which neither storage nor the modal lets through,
  // asks for the default window instead of a range nothing can name.
  const win = FCALENDAR.includes(f.win) ? '24h'
    : f.win === 'custom' ? (msEnd(f.from) && msEnd(f.to) && f.to > f.from ? null : '15m')
      : f.win;
  let p = win === null ? `overview?from=${f.from}&to=${f.to}` : `overview?window=${encodeURIComponent(win)}`;
  if (f.mode === 'key') p += '&mode=key';
  // An FNONE selection sends the empty value — the server reads "no entries"
  // as a scope that matches nothing.
  const q = (name, sel) => !sel.length ? '' : `&${name}=${sel.map(v => v === FNONE ? '' : encodeURIComponent(v)).join(',')}`;
  p += q('tenants', f.tenants) + q('backends', f.backends) + q('models', f.models);
  return p;
}

// ------------------------------------------------------------------ polling

/** Usage request counter: two polls can overlap (the 1 s tick and a control's
 *  own ask), and the newest ask must win even when an older one answers first. */
let usageSeq = 0;

async function poll() {
  try {
    const needLogs = S.page === 'logs' || !!deepPending;
    const needTenants = S.page === 'tenants' || !S.tenants.length;
    const needModels = S.page === 'models' || !S.modelPolicy;
    const needOverview = S.page === 'overview';
    const needSettings = S.page === 'settings' || S.page === 'models' || S.page === 'tenants';
    const needReviews = S.page === 'reviews';
    const needUsage = S.page === 'usage';
    const usSeq = ++usageSeq;
    // Capture state only changes on restart (the log path is opened at boot),
    // so ask once and keep the answer.
    const [state, logs, tenants, models, overview, settings, me, capture, reviews, reviewCfg, autoRules, usage] = await Promise.all([
      api('GET', 'state'),
      needLogs && !$('#log-pause').checked ? fetchLogs() : null,
      needTenants ? api('GET', 'tenants') : null,
      needModels ? api('GET', 'models') : null,
      needOverview ? api('GET', overviewPath()) : null,
      needSettings ? api('GET', 'settings') : null,
      needSettings && !S.me ? api('GET', 'me') : null,
      needLogs && !S.capture ? api('GET', 'capture') : null,
      needReviews ? api('GET', 'reviews') : null,
      needReviews && !S.reviewCfg ? api('GET', 'review-prompts') : null,
      needReviews && !S.autoRules ? api('GET', 'review-rules') : null,
      needUsage ? api('GET', usagePath()).catch(() => null) : null,
    ]);
    S.state = state;
    if (logs) { S.logs = logs.events; S.logsMeta = logs; }
    if (tenants) S.tenants = tenants;
    if (models) S.modelPolicy = models;
    if (overview) {
      S.overview = overview;
      // Operator pins by session tag. The icon shows the pin when there is one,
      // because the level on a finished row is history — the pin is what that
      // conversation runs at next.
      S.pins = Object.fromEntries(overview.status.pins || []);
    }
    if (settings) S.settings = settings;
    if (me) S.me = me;
    if (capture) S.capture = capture;
    if (reviews) { S.reviews = reviews.reviews; S.reviewsEnabled = reviews.enabled; }
    if (reviewCfg) S.reviewCfg = reviewCfg;
    if (autoRules) S.autoRules = autoRules.rules;
    if (usage && usSeq === usageSeq) S.usage = usage;
    S.online = true;
  } catch (e) {
    S.online = false;
  }
  render();
  maybeOpenDeepLink();
}

// ------------------------------------------------------------------- render

function render() {
  $('#live').classList.toggle('down', !S.online);
  $('#live').lastChild.textContent = S.online ? 'live' : 'disconnected';
  const st = S.state;
  if (!st) return;
  const ver = st.version ? 'v' + st.version : '';
  $('#version').textContent = ver;
  // The sidebar brand is off-canvas on a phone, so Settings repeats the version.
  $('#set-version').textContent = ver ? `Running llmherd ${ver}` : '';
  renderStats(st);
  renderNav(st);
  renderFiltersBtn();
  ({
    overview: renderOverview,
    models: renderModels,
    tenants: renderTenants,
    logs: renderLogs,
    reviews: renderReviews,
    usage: renderUsage,
    settings: renderSettings,
  })[S.page]?.(st);
  // The Model policy dialog stays live while open: a switch in a backend row
  // changes the rules it lists.
  if ($('#dlg-policy').open) renderPolicy();
}

function renderStats(st) {
  const s = st.stats;
  // On the Overview, Done counts only the selected window (which the top-bar
  // selector picks); Queue and Running are live gauges either way. Drops are not
  // shown here: they are on the Tenants table and in /metrics.
  const w = S.page === 'overview' ? S.overview?.status : null;
  // With a filter on, Queue/Running come from the scoped Overview too, so the
  // header tells the same story as the page under it.
  const scoped = w && filtersActive();
  setHTML($('#stats'), `
    <span class="stat q">Queue <b>${fmtNum(scoped ? w.queued : s.queued + s.processing)}</b></span>
    <span class="stat">Running <b>${fmtNum(scoped ? w.running : s.processing)}</b></span>
    <span class="stat ok"${w ? ' title="requests that completed in the selected window"' : ''}>Done <b>${fmtNum(w ? w.done : s.done)}</b></span>
    ${w && w.compactions ? `<span class="stat cmp" title="conversations that compacted in the selected window — one per conversation, not one per summarization request">${ico('download')} Compact <b>${fmtNum(w.compactions)}</b></span>` : ''}
    <span class="stat" title="All-time tokens (input + output), kept across restarts">Tokens all-time <b>${fmtTok(st.usage_total ?? 0)}</b></span>`);
}

/** Every tenant the dashboard knows: the live roster plus registered names. */
function tenantIds(st) {
  return [...new Set([...st.users.map(u => u.id), ...S.tenants.map(c => c.name)])]
    .sort((a, b) => a.localeCompare(b));
}

// ---------------------------------------------------------------- filters

const FPRESETS = ['5m', '15m', '30m', '1h'];
/** The Overview's retention as served with the last payload (hours). */
const historyHours = () => Number(S.overview && S.overview.history_hours) || 24;
/** Preset windows, extended to the configured retention (24 h, 48 h, …). */
function fPresets() {
  const h = historyHours();
  return [...FPRESETS, ...(h >= 24 ? ['24h'] : []), ...(h >= 48 ? ['48h'] : [])];
}
const saveFilters = () => {
  try { localStorage.setItem('omq.filters', JSON.stringify(S.filters)); } catch { /* storage blocked */ }
};

/** `90m` -> `90 min`, `6h` -> `6 h`, a calendar period its name, a custom
 *  interval its ends — for headers, chips and empty-state labels. */
function winLabel(w) {
  const m = /^(\d+)(m|h)$/.exec(w);
  if (m) return `${m[1]} ${m[2] === 'm' ? 'min' : 'h'}`;
  if (w === 'week') return 'This week';
  if (w === 'month') return 'This month';
  if (w === 'all') return 'All time';
  if (w === 'custom') return spanLabel(S.filters.from, S.filters.to);
  return '15 min';
}

/** A fixed interval in words: `Aug 2 14:00 – 16:00`, the second date named once
 *  the span crosses a local midnight. Torn ends read as the default window. */
function spanLabel(from, to) {
  if (!msEnd(from) || !msEnd(to) || to <= from) return '15 min';
  const t = ms => new Date(ms).toLocaleTimeString('en-GB', { hour: '2-digit', minute: '2-digit', hour12: false });
  const d = ms => new Date(ms).toLocaleDateString('en-US', { month: 'short', day: 'numeric' });
  const crossesDay = new Date(from).toDateString() !== new Date(to).toDateString();
  return `${d(from)} ${t(from)} – ${crossesDay ? `${d(to)} ` : ''}${t(to)}`;
}

/** The active window phrased for the "when" slot of a sentence: `in the last
 *  15 min`, `this week`, `ever`, or a custom span. A custom label quotes the
 *  window the server actually answered (`from_ms`/`to_ms`), so a range clamped
 *  to retention or the 24 h cap names what it drew. */
function winWhen() {
  const f = S.filters;
  const ov = S.overview;
  const echoed = msEnd(ov?.from_ms) && msEnd(ov?.to_ms)
    ? { from: ov.from_ms, to: ov.to_ms } : null;
  if (f.win === 'custom') {
    const sp = echoed || scopeSpan();
    return `in ${spanLabel(sp.from, sp.to)}`;
  }
  if (FCALENDAR.includes(f.win)) {
    // Overview draws at most 24 h of a calendar period: when the answered
    // window is smaller than the period picked, name what was drawn.
    const nominal = scopeSpan();
    if (echoed && echoed.from > nominal.from + 60_000) return `in ${spanLabel(echoed.from, echoed.to)}`;
    return f.win === 'week' ? 'this week' : f.win === 'month' ? 'this month' : 'ever';
  }
  return `in the last ${winLabel(f.win)}`;
}

/** Any deviation from the defaults — the Filters button dots itself on it. */
const filtersActive = () => {
  const f = S.filters;
  return f.win !== '15m' || f.mode !== 'tenant'
    || f.tenants.length > 0 || f.backends.length > 0 || f.models.length > 0
    || f.priority.length > 0;
};

/** Mirrors the server's tenant-scope rule: a bare name matches every key, a
 *  `name\tkey` entry only that pair. */
const tenantSel = (c, k) => {
  const s = S.filters.tenants;
  return !s.length || s.includes(c) || (!!k && k !== 'none' && s.includes(`${c}\t${k}`));
};
const modelSel = m => !S.filters.models.length || S.filters.models.includes(m);
const backendSel = b => !S.filters.backends.length || S.filters.backends.includes(hostOf(b || ''));
/** Is this name inside the tenant scope when no key label is known (a log
 *  row, a review summary)? A bare entry matches every key of its tenant; a
 *  `name\tlabel` entry matches that tenant too — the keys of one tenant are
 *  one actor in these lists. */
const tenantNamed = c => {
  const s = S.filters.tenants;
  return !s.length || s.includes(c) || s.some(v => v.split('\t')[0] === c);
};
/** Display identity: `tenant`, or `tenant:key` in label mode — the server's
 *  own naming for lanes, tenant stats and capacity segments. */
const fmtWho = o => (S.filters.mode === 'key' && o.key && o.key !== 'none') ? `${o.tenant}:${o.key}` : o.tenant;
/** A session as a person reads it: the label the client sent, else the tag. */
const sessName = o => o.session_label || o.session || null;
const prioSel = p => !S.filters.priority.length || S.filters.priority.includes(p || 'normal');
/** The filter window in milliseconds — the Logs list applies the same window
 *  the Overview panels send to the server, so one control scopes both. */
const winMs = w => { const m = /^(\d+)(m|h)$/.exec(w || ''); return m ? +m[1] * (m[2] === 'm' ? 6e4 : 36e5) : 9e5; };
/** The chosen window resolved to one fixed `{ from, to }` in epoch ms, `to`
 *  never in the future. Rolling presets slide with the poll tick; `week` and
 *  `month` start at local Monday / first-of-month 00:00; `all` starts at 0; a
 *  custom interval keeps the picked ends (a future end clamps to now). */
function scopeSpan() {
  const f = S.filters, now = Math.floor(nowish()), d = new Date(now);
  if (FCALENDAR.includes(f.win) || f.win === 'custom') {
    if (f.win === 'week') return { from: +new Date(d.getFullYear(), d.getMonth(), d.getDate() - ((d.getDay() + 6) % 7)), to: now };
    if (f.win === 'month') return { from: +new Date(d.getFullYear(), d.getMonth(), 1), to: now };
    if (f.win === 'all') return { from: 0, to: now };
    if (msEnd(f.from) && msEnd(f.to) && f.to > f.from) return { from: f.from, to: Math.min(f.to, now) };
  }
  return { from: now - winMs(f.win), to: now };
}

/** Does this log round sit inside the Overview scope? A round's identity is the
 *  side that carries it (IN wins). A captured row knows no API-key label and no
 *  priority, so the two axes a log cannot answer for are not applied here: a
 *  `tenant\tkey` selection scopes by its tenant name (the keys of one tenant are
 *  one actor in this list), and priority simply has nothing to bite on. */
const logScoped = r => {
  const e = r.in || r.out || r.solo || {};
  const f = S.filters;
  // The endpoint answers from the window's start onward and knows no end, so a
  // custom interval trims its own tail here: a row stamped after the picked
  // end is outside the question that was asked.
  const past = f.win === 'custom' && msEnd(f.to) && e.at_ms > f.to;
  return !past && tenantNamed(e.user) && modelSel(e.model) && backendSel(e.backend);
};
/** The scope in words, narrowed to the axes a log or usage row can answer for
 *  (no key, no priority) — and empty when nothing the page honours is actually
 *  scoped, so the chip never advertises a filter that has no effect here.
 *  The Logs and Usage scope chips both draw from it. */
const scopeBits = () => {
  const f = S.filters;
  if (f.win === '15m' && !f.tenants.length && !f.models.length && !f.backends.length) return [];
  return filterBits().filter(b => b !== 'tenant+label' && !/\bpriority\b/.test(b));
};
/** The priority mark: one drawn shape per level, placed before the name it
 *  belongs to, and the thing you click to change it (`tag` given). A shape, not
 *  a font glyph: a thin Unicode arrow is one stroke whatever size the panel
 *  allows, and drawn shapes depend on no viewer's font. Chevron down queues at
 *  the back, a flat bar runs as queued, one chevron up is first inside its own
 *  tenant, two are first on the whole board — so a level is told by its shape and
 *  its colour only reinforces it. Every live session wears one, because a control
 *  that only appears once a session already has priority is not a control. Where
 *  it is a control it is a span with a click action, since a Details header is
 *  itself a button and cannot hold one. */
const priSvg = body => '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 12 12" '
  + 'width="11" height="11" aria-hidden="true">' + body + '</svg>';
const PRI_CHEV = '<path d="M6 2.4 L11 7.4 H8.6 L6 4.8 L3.4 7.4 H1 Z"/>';
const PRI = {
  low: { m: priSvg('<g transform="rotate(180 6 6)">' + PRI_CHEV + '</g>'),
    tip: 'low — scheduled work, takes free capacity only — click for background' },
  normal: { m: priSvg('<rect x="1.6" y="4.9" width="8.8" height="2.3" rx="1.15"/>'),
    tip: 'no priority — click to make it high' },
  high: { m: priSvg(PRI_CHEV),
    tip: 'high — first inside its own tenant — click for top' },
  top: { m: priSvg('<path d="M6 1.8 L11 6.8 H8.6 L6 4.2 L3.4 6.8 H1 Z"/>'
      + '<path d="M6 5.4 L11 10.4 H8.6 L6 7.8 L3.4 10.4 H1 Z"/>'),
    tip: 'top — first on the whole board — click for low' },
  // Two chevrons down, mirrored from `top` and worn in the most recessive hue:
  // below `low` — background runs start only when nothing normal-or-higher does.
  background: { m: priSvg('<g transform="rotate(180 6 6)"><path d="M6 1.8 L11 6.8 H8.6 L6 4.2 L3.4 6.8 H1 Z"/>'
      + '<path d="M6 5.4 L11 10.4 H8.6 L6 7.8 L3.4 10.4 H1 Z"/></g>'),
    tip: 'background — starts only when nothing normal-or-higher runs — click to clear' },
};
const priLevel = p => (p === 'low' || p === 'high' || p === 'top' || p === 'background') ? p : 'normal';
/** The level a conversation runs at next: the operator's pin if it has one,
 *  otherwise the level the request being shown carried. */
const priOf = o => (o.session && S.pins[o.session]) || priLevel(o.priority);
/** The read-only mark, for places with no room or no click target (graph lanes). */
const priMark = o => { const l = priOf(o); const d = PRI[l];
  return `<span class="pri ${l}" title="${l} priority${S.pins[o.session] ? ' — pinned by you' : ''}">${d.m}</span>`; };
/** The same mark as the control that cycles normal → high → top → low → background → normal. */
const priCtl = (o, tag) => {
  const l = priOf(o), d = PRI[l], pinned = !!S.pins[tag];
  return tag
    ? `<span class="pri ${l}" data-action="session-pri" data-tag="${esc(tag)}" data-pri="${l}"
        title="${d.tip}${pinned ? ' — pinned by you, applies to the next turn' : ''}"
        aria-label="${l} priority, click to change">${d.m}</span>`
    : priMark(o);
};

/**
 * Stall reasons from the lease scheduler. One badge per waiting request, from
 * its stall code, with the spec's label; the tooltip carries that request's own
 * numbers (busy slots, averages, seconds, tokens). A session evicted earlier is
 * marked as such. Fair-mode requests carry no stall and draw no badge.
 */
const STALL_LABEL = {
  engine_unavailable: 'Engine offline',
  top_throttle: 'Paused for top priority',
  load_high: 'Engine busy',
  higher_active: 'Normal work running',
  cold_prefill_too_long: 'Prefill too long for now',
  kv_headroom: 'Not enough cache room',
  no_slot: 'All slots busy',
  slot_held_for_return: 'Slot held for a tool call',
  slot_parked: 'Slot kept for a follow-up',
  eviction_budget: 'Eviction limit reached',
  victim_immune: 'Recently restored session',
  waiting_turn_end: 'Waiting for a turn to finish',
  prefill_gate_top: 'Prefill held for top priority',
  prefill_gate: 'Waiting for another prefill',
  queued_behind: 'Waiting in line',
};
/** The stall map of one poll: session tag -> {code, nums, evicted_s}. */
let stallBySession = new Map();
function indexStalls(ov) {
  const m = new Map();
  for (const b of (ov && ov.backends) || []) {
    for (const s of (b && b.stalls) || []) if (s && s.session) m.set(s.session, s);
  }
  stallBySession = m;
}
const stallOf = o => {
  if (!o) return null;
  if (o.session && stallBySession.get(o.session)) return stallBySession.get(o.session);
  // Keyless waits carry no session tag; the scheduler files them as `anon-<rid>`.
  if (o.rid != null && stallBySession.get(`anon-${o.rid}`)) return stallBySession.get(`anon-${o.rid}`);
  return null;
};
const stallLabel = s => STALL_LABEL[s.code] || String(s.code || '').replace(/_/g, ' ');
const stallTip = s => [
  (s.nums || []).map(n => `${n[0]} ${n[1]}`).join(' · '),
  s.evicted_s != null ? `KV evicted ${fmtDur(s.evicted_s)} ago — the next turn re-reads its context` : '',
].filter(Boolean).join('\n');
/** The waiting request's stall badge (empty when it carries no stall), plus the
 *  evicted-earlier marker when the session's KV was evicted before this wait. */
function stallBadge(o) {
  const s = stallOf(o);
  if (!s) return '';
  const evicted = s.evicted_s != null
    ? ` <span class="badge evicted" title="KV evicted ${esc(fmtDur(s.evicted_s))} ago — this session re-reads its context on the next turn">evicted ${esc(fmtDur(s.evicted_s))} ago</span>` : '';
  return `<span class="badge stall" title="${esc(stallTip(s) || stallLabel(s))}">${esc(stallLabel(s))}</span>${evicted}`;
}

function openFilters() {
  drawFilters();
  $('#dlg-filters').showModal();
}

/** A checkbox row, checked when the selection is empty (= everything) or holds
 *  the value. `FNONE` is the explicit *nothing ticked* selection — it matches
 *  no real value, so the whole list renders unticked and the server receives
 *  an empty scope parameter that selects nothing. */
const FNONE = '\u0000none';
const fchk = (sel, val, label) => `<label class="check"><input type="checkbox" value="${esc(val)}"${!sel.length || sel.includes(val) ? ' checked' : ''}> ${label}</label>`;
const cntText = (sel, n) => sel.length === 1 && sel[0] === FNONE ? 'none' : !sel.length ? 'all' : `${sel.length} of ${n}`;

/** Refresh a list's `all / none / k of n` counter from its checkbox state. */
function updCnt(id) {
  const all = $$('input', $('#' + id));
  const on = all.filter(i => i.checked).length;
  const el = $(`#dlg-filters [data-cnt="${id}"]`);
  if (el) el.textContent = on === all.length ? 'all' : on ? `${on} of ${all.length}` : 'none';
}

/** List header: title, live count and the working all · none links. */
const flhead = (title, id, sel, n) => `<div class="fhead"><b>${title}</b><span class="hint" data-cnt="${id}">${cntText(sel, n)}</span>
  <span class="ftog"><button type="button" class="linkbtn" data-tog="all" data-l="${id}">all</button> · <button type="button" class="linkbtn" data-tog="none" data-l="${id}">none</button></span></div>`;

function drawFilters() {
  const f = S.filters, st = S.state, ov = S.overview || {};
  const cm = /^(\d+)(m|h)$/.exec(f.win);
  const preset = fPresets().includes(f.win);
  const typed = !preset && cm;                       // a free `last N` value
  const cal = FCALENDAR.includes(f.win);
  const cus = f.win === 'custom';
  setHTML($('#f-time'), `<div class="fhead"><b>Time interval</b><span class="hint">or last N — history is kept for ${historyHours()} h</span></div>
    <div class="frow"><span class="seg" role="radiogroup" aria-label="Rolling window">
      ${fPresets().map(w => `<label><input type="radio" name="fwin" value="${w}"${preset && f.win === w ? ' checked' : ''}><span>${winLabel(w)}</span></label>`).join('')}
    </span><input class="form-control" type="text" id="f-win-n" inputmode="numeric" placeholder="last" value="${typed ? cm[1] : ''}">
    <select class="form-select" id="f-win-u"><option value="m"${typed && cm[2] === 'm' ? ' selected' : ''}>minutes</option><option value="h"${typed && cm[2] === 'h' ? ' selected' : ''}>hours</option></select></div>
    <div class="frow"><span class="seg" role="radiogroup" aria-label="Calendar period">
      ${FCALENDAR.map(w => `<label><input type="radio" name="fwin" value="${w}"${cal && f.win === w ? ' checked' : ''}><span>${winLabel(w)}</span></label>`).join('')}
    </span></div>
    <div class="frow"><span class="seg" role="radiogroup" aria-label="Custom interval"><label><input type="radio" name="fwin" value="custom"${cus ? ' checked' : ''}><span>Custom</span></label></span>
      <input class="form-control f-dt" type="datetime-local" id="f-from" aria-label="Custom interval start" value="${cus && msEnd(f.from) ? fStampVal(f.from) : ''}">
      <span class="hint">–</span>
      <input class="form-control f-dt" type="datetime-local" id="f-to" aria-label="Custom interval end" value="${cus && msEnd(f.to) ? fStampVal(f.to) : ''}"></div>`);
  setHTML($('#f-mode'), `<div class="fhead"><b>Tenant identity</b><span class="hint">label mode lists and shows tenant:key (API key label)</span></div>
    <div class="frow"><span class="seg" role="radiogroup" aria-label="Tenant identity">
      <label><input type="radio" name="fmode" value="tenant"${f.mode === 'tenant' ? ' checked' : ''}><span>Tenants</span></label>
      <label><input type="radio" name="fmode" value="key"${f.mode === 'key' ? ' checked' : ''}><span>Tenants + label</span></label></span></div>`);
  const cl = tenantChoices(st, ov);
  // Universes come from the unfiltered state, never from the scoped overview:
  // a filtered list could shrink to its own selection, and "all boxes ticked"
  // would then compact back to "everything" and silently drop the filter.
  const bk = [...new Set(st ? st.backends.map(b => hostOf(b.url)) : (ov.backends || []).map(b => b.label))];
  const md = modelChoices(st);
  setHTML($('#f-tenants'), `${flhead('Tenants', 'f-tn-list', f.tenants, cl.length)}
    <div class="flist" id="f-tn-list">${cl.map(c => fchk(f.tenants, c.id, `${swatch(c.label)}${esc(c.label)}`)).join('')}</div>`);
  setHTML($('#f-backends'), `${flhead('Backends', 'f-bk-list', f.backends, bk.length)}
    <div class="flist" id="f-bk-list">${bk.map(l => fchk(f.backends, l, bkCell(l))).join('')}</div>`);
  setHTML($('#f-models'), `${flhead('Models', 'f-md-list', f.models, md.length)}
    <div class="flist" id="f-md-list">${md.map(m => fchk(f.models, m, esc(m))).join('')}</div>`);
  const pr = ['normal', 'high', 'top', 'low', 'background'];
  setHTML($('#f-priority'), `${flhead('Priority', 'f-pr-list', f.priority, pr.length)}
    <div class="flist" id="f-pr-list">${pr.map(p => fchk(f.priority, p, `<span class="pri ${p}">${PRI[p].m}</span>${p}`)).join('')}</div>`);
}

/** Which tenants (or tenant+key pairs) the modal offers in each mode. */
function tenantChoices(st, ov) {
  if (S.filters.mode !== 'key') return tenantIds(st).map(n => ({ id: n, label: n }));
  const pairs = new Map();
  const add = (c, k) => pairs.set(k ? `${c}\t${k}` : c, k ? `${c}:${k}` : c);
  for (const c of S.tenants) { pairs.set(c.name, c.name); for (const k of c.keys || []) if (k.label) add(c.name, k.label); }
  for (const r of st?.runs || []) add(r.tenant, r.key && r.key !== 'none' ? r.key : null);
  for (const w of ov.queue || []) add(w.tenant, w.key && w.key !== 'none' ? w.key : null);
  for (const x of ov.recent || []) add(x.tenant, x.key && x.key !== 'none' ? x.key : null);
  return [...pairs].sort((a, b) => a[1].localeCompare(b[1])).map(([id, label]) => ({ id, label }));
}

/** Models the modal offers: everything the Models page considers served or
 *  partially served — hidden ones cannot be requested anyway. */
function modelChoices(st) {
  return (st ? modelCatalog(st) : [])
    .filter(m => m.status !== 'hidden')
    .map(m => m.name)
    .sort((a, b) => a.localeCompare(b));
}

/** A stored end in the value a `datetime-local` picker wants (its own
 *  naive local form). */
function fStampVal(ms) {
  const d = new Date(ms), p = n => String(n).padStart(2, '0');
  return `${d.getFullYear()}-${p(d.getMonth() + 1)}-${p(d.getDate())}T${p(d.getHours())}:${p(d.getMinutes())}`;
}

/** The same string back to epoch ms; an empty or unpickable field is no end. */
const fStampMs = v => { const t = v ? new Date(v).getTime() : NaN; return Number.isFinite(t) ? t : null; };

/** Does the open modal ask for a custom interval it cannot answer — a missing
 *  end, or an end at or before its start? Apply refuses it, so no page ever
 *  draws an empty dashboard under a confident date range. */
function customTorn() {
  if ($('#dlg-filters input[name="fwin"]:checked')?.value !== 'custom') return false;
  const from = fStampMs($('#f-from').value), to = fStampMs($('#f-to').value);
  return !from || !to || to <= from;
}

/** Read the modal back into S.filters. A list with every box ticked stores
 *  empty — "everything" travels compactly, matching the server's scope rule;
 *  a list with no box ticked stores `FNONE`, which travels as an empty scope
 *  parameter and shows nothing. A clicked choice beats whatever text is
 *  still in the custom box or the date pickers (typing in either unchecks the
 *  others, so whichever control was touched last wins). Only a picked custom
 *  interval keeps ends: every other choice clears them, so a date that lost
 *  its radio never outlives it. */
function collectFilters() {
  const f = S.filters;
  const win = $('#dlg-filters input[name="fwin"]:checked')?.value;
  const n = ($('#f-win-n').value || '').trim();
  const typed = /^\d+$/.test(n)
    ? Math.min(+n || 1, $('#f-win-u').value === 'h' ? historyHours() : historyHours() * 60) + $('#f-win-u').value
    : null;
  f.win = win || typed || '15m';
  f.from = f.win === 'custom' ? fStampMs($('#f-from').value) : null;
  f.to = f.win === 'custom' ? fStampMs($('#f-to').value) : null;
  f.mode = $('#dlg-filters input[name="fmode"]:checked').value;
  const read = id => {
    const all = $$('#' + id + ' input');
    const on = [...all].filter(i => i.checked).map(i => i.value);
    return on.length === all.length ? [] : on.length ? on : [FNONE];
  };
  f.tenants = read('f-tn-list');
  f.backends = read('f-bk-list');
  f.models = read('f-md-list');
  f.priority = read('f-pr-list');
}

/** Dots + tooltip summary on the Filters button. */
function renderFiltersBtn() {
  const on = filtersActive();
  $('#ov-filters').classList.toggle('on', on);
  $('#f-dot').hidden = !on;
  $('#ov-filters').title = on ? `Filters: ${filterBits().join(' · ')}` : 'Time, tenants, backends and models';
}

/** What the scope says in words. The button's tooltip and the Logs page's chip
 *  both read it, so the scope never reads two different ways. */
function filterBits() {
  const f = S.filters;
  const bit = (sel, word) => !sel.length ? null : sel[0] === FNONE ? `no ${word}` : `${sel.length} ${word}`;
  return [winLabel(f.win), f.mode === 'key' ? 'tenant+label' : null,
    bit(f.tenants, 'tenants'), bit(f.backends, 'backends'), bit(f.models, 'models'), bit(f.priority, 'priority')]
    .filter(Boolean);
}

function renderNav(st) {
  // Registered tenants plus the unregistered ids currently tracked.
  const unregistered = st.users.filter(u => !u.registered).length;
  $('#nav-tenants').textContent = (S.tenants.length + unregistered) || '';
  const hiddenModels = modelCatalog(st).filter(m => m.status !== 'served').length;
  const pc = $('#policy-count');
  pc.textContent = hiddenModels || '';
  pc.hidden = !hiddenModels;
  const nb = st.blocked.users.length + st.blocked.ips.length;
  const bc = $('#blocked-count');
  bc.textContent = nb || '';
  bc.hidden = !nb;
  $('#nav-reviews').textContent = st.reviews_active || '';
}

// --- Overview

/** Seconds as `350 ms`, `4.2s` or `3m 05s`; `—` when unknown. */
function fmtSecs(s) {
  if (s == null) return '<span class="dim">—</span>';
  return s < 1 ? `${Math.round(s * 1000)} ms` : fmtDur(s);
}

/** A rate with sensible precision; `—` when unknown. */
function fmtRate(v) {
  if (v == null) return '<span class="dim">—</span>';
  return v >= 100 ? fmtNum(Math.round(v)) : v.toFixed(1);
}

/** Token counts as 812, 96k, 1.2M. */
function fmtTok(n) {
  if (n < 1000) return String(n);
  if (n < 1e6) return `${n < 1e4 ? (n / 1e3).toFixed(1) : Math.round(n / 1e3)}k`;
  return `${(n / 1e6).toFixed(n < 1e7 ? 1 : 0)}M`;
}

/**
 * Colour every tenant seen in the window, 8 hues; past 8 the palette cycles.
 * Colours are kept while the tenant stays in the window (not just while it is
 * active) so finished history in the lanes and lists keeps its hue instead of
 * fading to grey the moment the request completes.
 */
const N_COLORS = 8;
function assignColors(ids) {
  for (const id of [...S.colorOf.keys()]) if (!ids.includes(id)) S.colorOf.delete(id);
  for (const id of ids) {
    if (S.colorOf.has(id)) continue;
    const used = new Set(S.colorOf.values());
    // shortcut: >8 active tenants share hues; cycle on demand if boards ever need more
    S.colorOf.set(id, [1, 2, 3, 4, 5, 6, 7, 8].find(n => !used.has(n)) ?? S.colorOf.size % N_COLORS + 1);
  }
}
const colorClass = id => S.colorOf.has(id) ? `c${S.colorOf.get(id)}` : 'cother';
const swatch = id => `<i class="sw ${colorClass(id)}" aria-hidden="true"></i>`;

/** Inline sparkline: area + line, breaking at gaps (`null`), dot on the last point. */
function spark(values) {
  const W = 120, H = 28;
  const pts = values.map((v, i) => v == null ? null : [i, v]);
  const max = Math.max(0, ...values.filter(v => v != null));
  if (!pts.some(Boolean)) return '<div class="spark empty"></div>';
  const x = i => (i / Math.max(1, values.length - 1)) * W;
  const y = v => H - 2 - (max ? (v / max) * (H - 4) : 0);
  const runs = [];
  let cur = [];
  for (const p of pts) {
    if (p) cur.push(p); else if (cur.length) { runs.push(cur); cur = []; }
  }
  if (cur.length) runs.push(cur);
  const line = runs.map(r => 'M' + r.map(([i, v]) => `${x(i).toFixed(1)},${y(v).toFixed(1)}`).join('L')).join('');
  const area = runs.filter(r => r.length > 1).map(r =>
    `M${x(r[0][0]).toFixed(1)},${H}` + r.map(([i, v]) => `L${x(i).toFixed(1)},${y(v).toFixed(1)}`).join('') + `L${x(r.at(-1)[0]).toFixed(1)},${H}Z`).join('');
  const [li, lv] = runs.at(-1).at(-1);
  return `<div class="spark"><svg viewBox="0 0 ${W} ${H}" preserveAspectRatio="none" aria-hidden="true">
    <path class="a" d="${area}"/><path class="l" d="${line}" vector-effect="non-scaling-stroke"/></svg>
    <i class="end" style="left:${(x(li) / W * 100).toFixed(1)}%;top:${(y(lv) / H * 100).toFixed(1)}%"></i></div>`;
}

function renderOverview(st) {
  const ov = S.overview;
  if (!ov) return;
  // The payload is already scoped by the filter query; /state is not, so the
  // live runs are scoped here — Capacity, Requests and their colour all read
  // this copy.
  const vis = { ...st, runs: (st.runs || []).filter(r => tenantSel(r.tenant, r.key) && modelSel(r.model) && backendSel(r.backend) && prioSel(priLevel(r.priority))) };
  // Identity colours key on the display name, so tenant+label pairs get their
  // own hue (the server already names lanes, tenant rows and segments that way).
  assignColors([...new Set([...tenantIds(st), ...ov.tenants.map(c => c.id), ...vis.runs.map(fmtWho), ...ov.queue.map(w => fmtWho(w))])]);
  const s = ov.status;
  indexStalls(ov); // stall badges join waiting rows onto their pass numbers

  // Status line: the one sentence an operator reads first.
  const offline = s.backends_total - s.backends_online;
  const level = !s.backends_online ? 'bad'
    : (offline || (s.oldest_wait_secs ?? 0) > 30 || (s.error_pct ?? 0) >= 5) ? 'warn' : 'ok';
  const word = { ok: 'Healthy', warn: 'Needs attention', bad: 'No backend online' }[level];
  const parts = [
    `${s.backends_online} of ${s.backends_total} backends online`,
    `${s.free} of ${s.capacity} slots free`,
    s.queued ? `${s.queued} waiting (oldest ${fmtDur(s.oldest_wait_secs)})` : 'nothing waiting',
    s.priority_sessions
      ? `<span class="pri-count" title="${s.priority_sessions} conversation${s.priority_sessions === 1 ? '' : 's'} running or waiting above normal priority">${s.priority_sessions} priority</span>`
      : null,
    ...s.loading.map(l => `${esc(l.verb)} ${esc(l.model)} on ${esc(bkName(l.backend))}`),
  ].filter(Boolean);
  if (s.errors) parts.push(`${s.errors} error${s.errors === 1 ? '' : 's'} ${winWhen()}`);
  setHTML($('#ov-status'), `<span class="lvl ${level}"><span class="sdot"></span>${word}</span>${parts.map(p => `<span>${p}</span>`).join('')}`);

  renderCapacity(vis, ov);
  renderTimeline(vis, ov);
  renderRequests(vis, ov);
  renderBackendStats(ov);
  renderTenantStats(vis, ov);
  // The poll rebuilds both Activity panels, so the row the pointer sits on is
  // new DOM every second — the mark is re-stamped rather than lost.
  if (S.hoverKey) tlMarkPair();
}

/**
 * The reviews running right now, as Overview rows. The payload's `reviewing`
 * array carries one entry per job the worker claimed (src/review.rs); the
 * review is not proxy traffic, so this is the only way Overview sees it. Each
 * entry becomes a Capacity pill, one Activity row and one Details unit; a
 * running review takes one dashboard slot on its backend, never a dispatch
 * slot — a user request still starts beside it.
 */
function reviewingRows(ov) {
  return (ov.reviewing || []).map(j => ({
    kind: 'rv',
    id: j.id,
    o: j,
    s: null,
    // Named the way the Reviews list names it: the conversation's label, or
    // the session tag out of its key when it never sent one.
    name: j.label || `#${String(j.conv_key).split(/[#·]/)[1] || j.conv_key}`,
    key: `rv:${j.id}`,
  }));
}

/** A review pill or row opens that review on the Reviews page. */
const openReview = id => { location.hash = `#reviews/${encodeURIComponent(id)}`; };

/**
 * One row per backend, named sessions instead of shapes. The capacity row
 * lists each running session as a squared pill — identity-coloured, led by
 * the priority mark, labelled the way the Activity rows name it; waiting
 * requests draw the same pill dashed, and every free slot stands as its own
 * empty muted pill. The row tries to hold them on one line and wraps only
 * under crowding; what the old bar segments measured, the tooltips say.
 */
function renderCapacity(st, ov) {
  const runsAt = new Map();
  for (const r of st.runs || []) (runsAt.get(r.backend) || runsAt.set(r.backend, []).get(r.backend)).push(r);
  const waitAt = new Map(), shared = [];
  for (const w of ov.queue) {
    if (w.backends.length === 1) (waitAt.get(w.backends[0]) || waitAt.set(w.backends[0], []).get(w.backends[0])).push(w);
    else shared.push(w);
  }
  const label = new Map(ov.backends.map(b => [b.idx, b.name || b.label]));
  // Running reviews, bucketed by the backend handle the claim stored on them.
  const rvsAt = new Map();
  for (const v of reviewingRows(ov)) (rvsAt.get(v.o.backend) || rvsAt.set(v.o.backend, []).get(v.o.backend)).push(v);
  // An unseen-size request is quoted as the average seen one.
  const sizes = [...(st.runs || []), ...ov.queue].map(x => x.est_prompt_tokens || 0).filter(n => n > 0);
  const avg = sizes.length ? sizes.reduce((a, b) => a + b, 0) / sizes.length : 1;
  // A pill is named exactly as the timeline names the same conversation.
  const pillName = o => (o.session_label ? `#${o.session_label}` : fmtWho(o));
  const runPill = r => `<b class="cpill ${colorClass(fmtWho(r))}" data-key="${esc(keyOf(r, 'live'))}" title="${esc(
    `${fmtWho(r)} · ${r.model}\n~${fmtTok(r.est_prompt_tokens || avg)} tokens · ${r.state === 'generating' ? 'generating' : 'waiting for first token'} · ${fmtDur(r.elapsed_secs)}${r.tokens_per_sec ? ` · ${r.tokens_per_sec.toFixed(1)} tok/s` : ''}`)}">${priMark(r)}${esc(pillName(r))}</b>`;
  const waitPill = w => {
    const st = stallOf(w);
    return `<b class="cpill q ${colorClass(fmtWho(w))}" data-key="${esc(keyOf(w, 'queue'))}" title="${esc(
      `${fmtWho(w)} · ${w.model}\n~${fmtTok(w.est_prompt_tokens || avg)} tokens · waiting ${fmtDur(w.waited_secs)} · #${w.pos} in its tenant's queue`
      + (w.backends.length > 1 ? `\ncan run on ${w.backends.map(i => label.get(i)).join(', ')}` : '')
      + (st ? `\n${stallLabel(st)}${stallTip(st) ? `: ${stallTip(st).replace(/\n/g, ' — ')}` : ''}` : ''))}">${priMark(w)}${esc(pillName(w))}</b>`;
  };
  // A running review draws its own pill: double violet border — the one hue
  // these panels leave free — and it stands where a free pill would have.
  const reviewPill = v => `<b class="cpill rv" data-rvid="${esc(v.id)}" title="${esc(
    `review · ${v.name} · ${v.o.user}\n${v.o.prompt_name}`
    + (v.o.rule_name ? ` · auto · ${v.o.rule_name}` : '')
    + ` · ${v.o.model}\nrunning ${fmtDur((ov.now_ms - v.o.started_ms) / 1000)}`
    + ' · a user request is served beside it')}">review · ${esc(v.name)}</b>`;
  // One empty square per free slot; the kv share, when known, rides on the first.
  // Running reviews eat free pills first: the slot reads occupied here, even
  // though dispatch never waits for the review.
  const freePills = (n, tip) => Array.from({ length: Math.max(0, n) },
    (_, i) => `<b class="cpill free" title="${i === 0 && tip ? tip : 'free slot'}"></b>`).join('');
  const row = (nameCell, pills, noteHtml) =>
    `<div class="cap-row"><div class="cap-name">${nameCell}</div><div class="cap-pills">${pills}</div><div class="cap-note">${noteHtml}</div></div>`;
  const rows = ov.backends.map(b => {
    const name = `<span class="sdot ${b.online ? 'on' : 'off'}"></span>${bkCell(b.label, true)}`;
    if (!b.online) return row(name, '', '<span class="st-bad">offline</span>');
    if (b.loading) return row(name, '', `<span class="st-warn">${esc(b.loading.verb)} ${esc(b.loading.model)}</span>`);
    const runs = runsAt.get(b.label) || [];
    const waits = waitAt.get(b.idx) || [];
    const rvs = rvsAt.get(b.name) || rvsAt.get(b.label) || [];
    const kv = b.kv_free_pct != null ? `<span title="KV cache ${100 - b.kv_free_pct}% used — the free pills say how much is left">kv ${b.kv_free_pct}% free</span>` : '';
    const freeTip = b.kv_free_pct != null ? `free · ${b.kv_free_pct}% of the KV cache free` : '';
    return row(name,
      runs.map(runPill).join('') + waits.map(waitPill).join('') + rvs.map(reviewPill).join('')
      + freePills(b.free - rvs.length, freeTip),
      kv);
  }).join('');
  // Requests more than one backend could take (or none lists their model).
  const sharedRow = shared.length ? row(
    '<span class="cap-shared" title="Several backends can serve these models, or none lists them">any backend</span>',
    shared.map(waitPill).join(''), '') : '';
  // Legend of the board's colours: everyone Activity shows in the window under
  // the current filters (reqRows is what Activity draws from, so the two never
  // disagree), plus whoever is on the board now — the pills draw the whole
  // queue, which the priority filter would otherwise leave unkeyed. Same
  // identity (tenant, or tenant:keylabel) the rows and pills are coloured by,
  // sorted by name so a poll never reshuffles it. The stage chips are keyed
  // under Activity, where they are drawn.
  const ids = [...new Set([
    ...reqRows(st, ov, true).rows.map(r => fmtWho(r.o)),
    ...(st.runs || []).map(fmtWho), ...ov.queue.map(fmtWho),
  ])]
    .sort((a, b) => a.localeCompare(b, undefined, { sensitivity: 'base' }))
    .map(id => `<span>${swatch(id)}${esc(id)}</span>`);
  const legend = legendRow([...ids, swItem('rv', 'review'), swItem('free', 'free')]);
  setHTML($('#ov-capacity'), ov.backends.length
    ? `<div class="caps">${rows}${sharedRow}</div>${legend}`
    : '<div class="empty">No backends configured</div>');
  // A run or wait pill clicks like the graph row of the same conversation:
  // focus its Details header. The poll rebuilds the pills, so they are rewired
  // each render, as the graph rows are.
  $$('#ov-capacity .cpill[data-key]').forEach(p => {
    p.onclick = () => focusDetail(p.dataset.key);
  });
  // A review pill has no conversation to focus — it opens the review itself.
  $$('#ov-capacity .cpill[data-rvid]').forEach(p => {
    p.onclick = () => openReview(p.dataset.rvid);
  });
}

/**
 * One row per conversation, grouped under the backend it ran on. A request
 * paints one chip per stage — waiting, prefill, decode — as wide as that
 * stage ran, so a 40s decode reads as forty seconds next to a 1s prefill. A
 * stage too short to draw is floored to a few pixels rather than disappearing;
 * the exact numbers are in the chip tooltip and the Details lines below.
 * A backend with nothing in the window takes no row.
 */
const TL_ROWS = 12;          // sessions per group before the oldest fold away
const STAGE = { w: 'waiting', p: 'prefill', g: 'decode', e: 'error', c: 'compaction', rv: 'review' };
/** One legend component, used by both Overview panels: the same markup and the
 *  same swatch shape, one vocabulary per panel — Capacity keys its identity
 *  hues and the two bar states, Activity keys the stage chips it draws. They
 *  used to be two components with two shapes for one board. */
const legendRow = items => `<div class="legend">${items.join('')}</div>`;
const swItem = (cls, label) => `<span><i class="sw ${cls}"></i>${label}</span>`;
/** The stage key, derived from the same table the chips are drawn from. */
const stageLegend = () => legendRow(Object.entries(STAGE).map(([k, label]) => swItem(k, label)));

/** What a compaction's own segment says: what it read, what it left behind. */
const compactionLine = o => `${fmtTok(o.prompt_tokens)} tok → ${fmtTok(o.completion_tokens)} tok`
  // How it was attached to this conversation, so an inferred link never reads as
  // a stated one (`link` is absent when nothing could be matched).
  + (o.link ? `<span class="more"> · ${esc(o.link)}</span>` : '<span class="more"> · unlinked</span>');

function renderTimeline(st, ov) {
  const el = $('#ov-timeline');
  // Mid-drag the panel must not rebuild: setHTML would tear out the handle
  // holding the pointer capture and freeze the drag wherever it stood.
  if (S.tlDrag && el.firstChild) return;
  const now = ov.now_ms;
  const span = ov.window_secs * 1000;
  const pctOf = ms => Math.max(0, Math.min(100, (ms - (now - span)) / span * 100));
  pctOf.start = now - span;
  const { rows } = reqRows(st, ov, true);   // the graph is a window: it shows all of it
  // Running reviews join the graph as their own rows — they are no proxy
  // traffic, so nothing else in the window would show them.
  const all = rows.concat(reviewingRows(ov));
  if (!all.length) {
    setHTML(el, `<div class="empty">Nothing ${winWhen()}</div>`);
    return;
  }
  for (const r of all) r.plan = stagePlan(r, now);
  const laneOf = new Map((ov.lanes || []).map(l => [l.idx, l]));
  // Two ways to stand the rows up: under the backend that served them, or
  // under the display identity that sent them. The identity is fmtWho, so
  // key mode splits tenant:key here the way it does everywhere else.
  const userMode = S.tlGroup === 'user';
  const groups = new Map();
  for (const r of all) {
    // A review groups like any row: under its backend, or under the user it
    // reviewed when the graph groups by user.
    const bk = userMode
      ? (r.kind === 'rv' ? { k: 'u' + r.o.user, name: r.o.user }
        : { k: 'u' + fmtWho(r.o), name: fmtWho(r.o) })
      : rowBackend(r, ov);
    if (!groups.has(bk.k)) groups.set(bk.k, { ...bk, last: 0, reqs: 0, run: 0, wait: 0, sess: new Map() });
    const g = groups.get(bk.k);
    if (r.kind !== 'rv') g.reqs++;
    g.last = Math.max(g.last, r.plan.end);
    if (r.kind === 'run') g.run++;
    if (r.kind === 'wait') g.wait++;
    if (!g.sess.has(r.key)) g.sess.set(r.key, []);
    g.sess.get(r.key).push(r);
  }
  const tick = f => `<span style="left:${(f * 100).toFixed(1)}%">−${Math.round(ov.window_secs / 60 * (1 - f))}m</span>`;
  const axis = `<div class="tl-axis">${[0, 1 / 3, 2 / 3].map(tick).join('')}<span style="left:100%">now</span></div>`;
  let hidden = 0;
  const body = [...groups.values()]
    // Groups alphabetically, so the panel does not rearrange itself every
    // time a request lands; in backend mode the pseudo-group ("no free
    // backend") stays last.
    .sort((a, b) => ((a.pseudo || 0) - (b.pseudo || 0)) || a.name.localeCompare(b.name, undefined, { sensitivity: 'base' }))
    .map(g => {
      // Same order as Details: sessions are ordered by when they **started**
      // (newest start first) — a stable position that ongoing traffic inside a
      // session never reshuffles. The cap keeps the freshest starts of the group.
      const sess = [...g.sess.entries()]
        .map(([key, rs]) => ({ key, rs, start: Math.min(...rs.map(x => x.plan.at)) }))
        .sort((a, b) => b.start - a.start);
      const shown = sess.slice(0, TL_ROWS);
      hidden += sess.length - shown.length;
      const lane = !userMode && g.idx != null ? laneOf.get(g.idx) : null;
      // Nothing but the name stands on the canvas — what the backend is doing
      // now rides on the header's tooltip, next to the time it is read against.
      const tip = [`${shown.length} session${shown.length === 1 ? '' : 's'}`, `${g.reqs} req`]
        .concat(g.run ? [`${g.run} running`] : [], g.wait ? [`${g.wait} waiting`] : [],
          lane ? [`peak ${lane.peak_run}/${lane.max}`] : [],
          g.free != null ? [`${g.free} free`] : []).join(' · ');
      // A user group is keyed by its identity swatch; a backend group by its
      // status dot, offline tag included.
      const head = userMode
        ? `<div class="tl-grp" title="${esc(tip)}">${swatch(g.name)}<span class="bk-name">${esc(g.name)}</span></div>`
        : `<div class="tl-grp" title="${esc(tip)}">`
          + `<span class="sdot ${g.online ? 'on' : 'off'}"></span><span class="bk-name">${esc(g.name)}</span>`
          + (g.online ? '' : '<span class="off-tag">offline</span>') + '</div>';
      return head
        + shown.map(s => tlRow(s.rs, pctOf, span)).join('');
    }).join('');
  const foot = hidden ? `+${hidden} older session${hidden === 1 ? '' : 's'} hidden` : '';
  // Desktop only: the name/track seam doubles as a drag handle. The width
  // lives in S.tlLab, so the 1 s poll stamps it back onto every rebuild —
  // the DOM is never the source of truth, a drag could outlive its handle.
  // A width stored on a wider window is re-clamped here, so a narrow desktop
  // window never hands the track less than half the box.
  const wide = innerWidth > 720;
  const labW = S.tlLab ? Math.max(110, Math.min(S.tlLab, el.clientWidth / 2)) : null;
  setHTML(el, `<div class="tl"${wide && labW ? ` style="--tl-lab:${labW}px"` : ''}>`
    + `${axis}${body}${wide ? '<div class="tl-resizer" role="separator" title="drag to resize · double-click to reset"><i></i></div>' : ''}`
    + `${stageLegend()}${foot ? `<div class="tl-foot">${foot}</div>` : ''}</div>`);
  wireTimeline();
}

/** One session's row: its stages laid along the track at their own times. */
function tlRow(rows, pctOf, span) {
  const head = rows[0];
  if (head.kind === 'rv') return rvTlRow(head, pctOf, span);
  // A conversation carrying summarization requests says so beside its name; a
  // summary nothing could be attached to stands on its own and says that too,
  // instead of passing for a conversation of its own.
  const cmp = rows.filter(r => r.o.kind === 'compaction');
  const loose = cmp.filter(r => !r.o.link).length;
  // A summary nothing could be attached to keeps a row of its own, and that row
  // is named for what it is instead of pretending to be a conversation.
  const orphan = cmp.length > 0 && loose === cmp.length && loose === rows.length;
  const mark = cmp.length
    ? '<span class="cmp" title="' + cmp.length + ' summarization request'
      + (cmp.length > 1 ? 's' : '')
      + (loose === cmp.length
        ? ' · nothing to attach them to'
        : ` attached to this conversation${loose ? ` · ${loose} unlinked` : ''}`)
      + '">' + ico('download') + '</span>'
    : '';
  const name = orphan
    ? 'compaction <span class="unl">· unlinked</span>'
    : esc(head.o.session_label ? `#${head.o.session_label}` : fmtWho(head.o));
  // Each stage is placed in the track by itself: left = when it began, width =
  // how long it ran. A stage that runs off either edge is clipped there and the
  // row gets a `‹` so its left edge is not read as the request's beginning.
  let cut = '';
  const segs = rows.flatMap(r => {
    if (r.plan.at < pctOf.start) cut = '<b class="cut"></b>';
    return r.plan.events.map(e => `<i class="sg ${e.k}" style="left:${pctOf(e.at).toFixed(3)}%;`
      + `width:${Math.max(0, e.dur * 1000 / span * 100).toFixed(3)}%" title="${esc(stageTip(e))}"></i>`);
  }).join('');
  return `<div class="tl-row" data-key="${esc(head.key)}" style="--c:var(--${cvar(colorClass(fmtWho(head.o)))})">`
    + `<div class="tl-lab" title="${esc(fmtWho(head.o))}${head.s ? ` · session ${esc(head.s)}` : ''} · ${esc(priOf(head.o))} priority">${swatch(fmtWho(head.o))}${head.o.session_label || head.s ? priMark(head.o) : '<span class="pri-slot" aria-hidden="true"></span>'}<b>${mark}${name}</b></div>`
    + `<div class="tl-track">${cut}${segs}<span class="now"></span></div></div>`;
}

/** A chip's own tooltip: when the stage began and what it is worth. */
const stageTip = e => `${fmtTime(e.at)} · ${STAGE[e.k]} ${stripTags(e.line)}`;

/**
 * One running review's graph row: a striped violet chip growing to now, named
 * `⟲ review · <conversation>` and keyed to the same square the legend shows.
 * Clicking it opens the review on the Reviews page.
 */
function rvTlRow(r, pctOf, span) {
  const e = r.plan.events[0];
  return `<div class="tl-row rv" data-rvid="${esc(r.id)}" style="--c:var(--vip)">`
    + `<div class="tl-lab" title="review · ${esc(r.name)} · ${esc(r.o.user)} · ${esc(r.o.prompt_name)}"><span class="sw rv"></span><span class="pri-slot" aria-hidden="true"></span><b><span class="cmp">⟲</span>review · ${esc(r.name)}</b></div>`
    + `<div class="tl-track"><i class="sg rv" style="left:${pctOf(e.at).toFixed(3)}%;`
    + `width:${Math.max(0, (r.plan.end - e.at) * 1000 / span * 100).toFixed(3)}%" title="${esc(stageTip(e))}"></i><span class="now"></span></div></div>`;
}

/**
 * The two ends of one conversation light together. Its lane in the graph and its
 * header in the list carry the same `data-key` (a click already travels between
 * them), so pointing at either marks both — the mouse says what the click does,
 * before you commit to it. Delegation rather than per-row handlers: both panels
 * are rebuilt by the 1 s poll, and the key lives in `S.hoverKey` so the mark
 * survives a rebuild under a still pointer instead of blinking out. Hover moves
 * nothing and changes no filter — a header off-screen, or hidden behind
 * "Active", simply stays dark, and the click still scrolls and flashes.
 */
function tlHover(key) {
  if (key === S.hoverKey) return;
  S.hoverKey = key;
  tlMarkPair();
}

/** Stamp the mark on every row of the conversation under the pointer (of none). */
function tlMarkPair() {
  $$('#ov-timeline .tl-row, #ov-now .det-h').forEach(el =>
    el.classList.toggle('x-hi', !!S.hoverKey && el.dataset.key === S.hoverKey));
}

/**
 * Which group a row belongs to: its backend, or a named bucket when it has
 * none. Live rows carry a backend index, finished ones a label — both resolve
 * to the same handle so a backend is one group, not two.
 */
function rowBackend(r, ov) {
  // pseudo buckets (no backend to hang the row on) sort after the real ones.
  const of = (k, idx, name, online, free, pseudo = idx != null ? 1 : 2) => ({ k, idx, name, online, free, pseudo });
  if (r.kind === 'rv') {
    // A review knows its backend by the claim's handle: name when it has one,
    // else the label — the same identity the groups go by.
    const i = ov.backends.findIndex(b => b.label === r.o.backend || b.name === r.o.backend);
    return i >= 0
      ? of('b' + i, i, ov.backends[i].name || ov.backends[i].label, ov.backends[i].online, ov.backends[i].free)
      : of('n' + r.o.backend, null, r.o.backend, true, null);
  }
  if (r.kind === 'wait') {
    const i = r.o.backends.length === 1 ? r.o.backends[0] : null;
    const b = i != null ? ov.backends[i] : null;
    return b ? of('b' + i, i, b.name || b.label, b.online, b.free)
      : of('any', null, 'no free backend', true, null, 3);
  }
  if (!r.o.backend) return of('none', null, 'never dispatched', false, null, 2);
  const i = ov.backends.findIndex(b => b.label === r.o.backend || b.name === r.o.backend);
  return i >= 0 ? of('b' + i, i, ov.backends[i].name || ov.backends[i].label, ov.backends[i].online, ov.backends[i].free)
    : of('n' + r.o.backend, null, r.o.backend, true, null);
}

/**
 * Clicking a graph row or a Capacity pill focuses that conversation in
 * whichever view is open: a folded Details block unfolds, a conversation
 * hidden behind "Active" is revealed by flipping Show to "All", then the
 * target scrolls into view and flashes. Both list rows and Details headers
 * carry its data-key.
 */
function focusDetail(key) {
  const target = () => $$('#ov-now [data-key]').find(e => e.dataset.key === key);
  let redraw = false;
  if (!target() && S.reqShow !== 'all') {
    S.reqShow = 'all';
    try { localStorage.setItem('omq.reqShow', S.reqShow); } catch { /* storage blocked */ }
    $('#ov-req-show input[value="all"]').checked = true;
    redraw = true;
  }
  if (S.collapsed.delete(key)) {
    try { localStorage.setItem('omq.collapsed', JSON.stringify([...S.collapsed])); } catch { /* storage blocked */ }
    redraw = true;
  }
  if (redraw) render();
  const el = target();
  if (!el) return;
  el.scrollIntoView({ behavior: 'smooth', block: 'center' });
  el.classList.add('flash');
  setTimeout(() => el.classList.remove('flash'), 1200);
}

function wireTimeline() {
  // The name-column splitter. Dragging writes the --tl-lab custom property
  // directly, so the whole panel (axis, labels, tracks — all keyed on that
  // var) follows without a re-render; the track is flex, so the box itself
  // never changes width. Double-click forgets the stored width.
  const tl = $('#ov-timeline .tl');
  const rz = tl && tl.querySelector('.tl-resizer');
  if (rz) {
    rz.onpointerdown = e => {
      e.preventDefault();
      const w0 = parseFloat(getComputedStyle(tl).getPropertyValue('--tl-lab')) || 156;
      const x0 = e.clientX, max = tl.clientWidth / 2;
      S.tlDrag = true;
      let moved = false;
      try { rz.setPointerCapture(e.pointerId); } catch { /* a scripted event has no active pointer */ }
      rz.onpointermove = ev => {
        moved = true;
        S.tlLab = Math.round(Math.max(110, Math.min(max, w0 + ev.clientX - x0)));
        tl.style.setProperty('--tl-lab', S.tlLab + 'px');
      };
      const up = () => {
        rz.onpointermove = rz.onpointerup = rz.onpointercancel = rz.onlostpointercapture = null;
        S.tlDrag = false;
        // A plain click is not a resize — only a real drag stores a width.
        if (moved) { try { localStorage.setItem('omq.tlLab', S.tlLab); } catch { /* storage blocked */ } }
      };
      rz.onpointerup = up;
      rz.onpointercancel = up;
      rz.onlostpointercapture = up;
    };
    rz.ondblclick = () => {
      S.tlLab = null;
      try { localStorage.removeItem('omq.tlLab'); } catch { /* storage blocked */ }
      render();
    };
  }
  $$('#ov-timeline .tl-row').forEach(row => {
    row.onclick = () => row.dataset.rvid ? openReview(row.dataset.rvid) : focusDetail(row.dataset.key);
  });
}

/**
 * The stage events of one request: when each began and what it is worth.
 * Every duration in the payload is measured from *dispatch* (`ttft_secs`,
 * `gen_secs`, and `elapsed_secs` for a live run); the queue wait happened
 * before dispatch. So a finished request is rebuilt backwards from the moment
 * it left the proxy — arrival = finish − waited − prefill − generation — and a
 * run grows forward from `now − elapsed`, which is its dispatch. `ttft_secs` is
 * dispatch to first token, i.e. the prefill itself, wherever `prefill_secs` is
 * absent. A stage too short to matter is left out rather than drawn as 0.0s.
 */
function stagePlan(row, now) {
  const o = row.o;
  // dur = how long the stage ran, so its chip can be as long as it was.
  const ev = (k, at, dur, line, live) => ({ k, at, dur, line, live: !!live });
  const done = (events, at, end) => ({
    events, at, end,
    // The tooltip opens with when the request arrived, so a cluster can be
    // checked against the Details lines without leaving the graph.
    tip: `${fmtTime(at)} · ` + events.map(e => `${STAGE[e.k]} ${stripTags(e.line)}`).join(' · '),
  });
  if (row.kind === 'rv') {
    // A review grows one live block from its claim to now: it has no stages
    // the proxy could measure, only the time it has been running.
    const j = row.o;
    const at = j.started_ms;
    return done([ev('rv', at, Math.max(0, (now - at) / 1000),
      `prompt <b>${esc(j.prompt_name)}</b>`
      + (j.auto ? ` · auto · <b>${esc(j.rule_name || '?')}</b>` : '')
      + ` · ${esc(j.model)} · ${fmtDur((now - at) / 1000)}<span class="more"> · <b>now</b></span>`, true)], at, now);
  }
  if (row.kind === 'wait') {
    const at = now - o.waited_secs * 1000;
    // The stall label rides the line so the graph's tooltip says why too;
    // the numbers live in the Details header badge's own tooltip.
    const st = stallOf(o);
    const why = st ? ` · <b>${esc(stallLabel(st))}</b>` : '';
    return done([ev('w', at, o.waited_secs, `${fmtDur(o.waited_secs)} · prompt ${fmtTok(o.est_prompt_tokens)} tok · queue #${o.pos}${why}`, true)], at, now);
  }
  if (row.kind === 'run') {
    // The proxy stamped dispatch and first token when they happened, so the
    // live line is anchored on measured instants, not on back-computed ones.
    const dispatch = o.dispatch_ms ?? now - o.elapsed_secs * 1000;
    const w = o.waited_secs || 0;
    const out = [];
    if (w >= .05) out.push(ev('w', dispatch - w * 1000, w, `${fmtDur(w)} · prompt ${fmtTok(o.est_prompt_tokens)} tok`));
    if (o.ttft_secs == null) {
      out.push(ev('p', dispatch, o.elapsed_secs, `≈${fmtTok(o.est_prompt_tokens)} tok · ${fmtDur(o.elapsed_secs)} prefilling`, true));
    } else {
      if (o.ttft_secs >= .05) out.push(ev('p', dispatch, o.ttft_secs, `${fmtTok(o.est_prompt_tokens)} tok · ${fmtSec1(o.ttft_secs)}`));
      out.push(ev('g', o.first_token_ms ?? dispatch + o.ttft_secs * 1000, Math.max(0, o.elapsed_secs - o.ttft_secs),
        `${fmtNum(o.tokens)} tok · ${fmtDur(Math.max(0, o.elapsed_secs - o.ttft_secs))} · `
        + `${o.tokens_per_sec == null ? '…' : o.tokens_per_sec.toFixed(1)} t/s<span class="more"> · <b>now</b></span>`, true));
    }
    return done(out, dispatch - w * 1000, now);
  }
  const finish = row.t;
  const w = o.waited_secs || 0;
  const gen = o.gen_secs || 0;
  const pre = o.prefill_secs ?? o.ttft_secs ?? 0;
  // A finished request carries its stage times as they were measured; the
  // durations only fill in for what the proxy could not observe.
  const sg = o.stage || {};
  const end = sg.end ?? finish;
  const dispatch = sg.dispatch ?? end - (pre + gen) * 1000;
  const at = sg.queue ?? dispatch - w * 1000;
  const firstTok = sg.first_token ?? (pre ? dispatch + pre * 1000 : null);
  // Where both ends of a stage were stamped, its length is the distance between
  // them — the durations in `o` are the fallback, not the number to print.
  const wM = sg.queue != null && sg.dispatch != null ? (sg.dispatch - sg.queue) / 1000 : w;
  const preM = sg.dispatch != null && sg.first_token != null ? (sg.first_token - sg.dispatch) / 1000 : pre;
  const genM = sg.first_token != null && sg.end != null ? (sg.end - sg.first_token) / 1000 : gen;
  if (o.error) {
    const out = [];
    if (wM >= .05) out.push(ev('w', at, wM, `${fmtDur(wM)} · prompt ${fmtTok(o.prompt_tokens)} tok`));
    out.push(ev('e', end, 0, `${outcomePhrase(o)}${o.backend ? '' : '<span class="more"> · never dispatched</span>'}`));
    return done(out, at, end);
  }
  const out = [];
  // A request that left without an error and without serving cleanly (the
  // client hung up, the queue refused it) still has to say so here — ahead of
  // the compaction branch below, or a summary the client abandoned mid-call
  // would draw as one clean striped block.
  if (o.outcome && o.outcome !== 'ok') out.push(ev('e', end, 0, outcomePhrase(o)));
  // A compaction is one striped block for the whole request, not a prefill and a
  // decode: what it read and what it left behind is the interesting number, and
  // splitting it would put a summarization prompt next to a tool call as if they
  // were the same kind of turn.
  if (o.kind === 'compaction') {
    if (wM >= .05) out.push(ev('w', at, wM, `${fmtDur(wM)} · prompt ${fmtTok(o.prompt_tokens)} tok`));
    out.push(ev('c', dispatch, Math.max(0, preM + genM), compactionLine(o)));
    return done(out, at, end);
  }
  if (wM >= .05) out.push(ev('w', at, wM, `${fmtDur(wM)} · prompt ${fmtTok(o.prompt_tokens)} tok`));
  if (preM >= .05) {
    out.push(ev('p', dispatch, preM, `${fmtTok(o.prompt_tokens)} tok · ${fmtSec1(preM)}`
      + (o.cache_pct != null ? ` · cache ${o.cache_pct}%` : '')
      // The thread's own history was just rewritten, so there is nothing of it
      // left cached — the reason this prefill is cold, and the reason it is not
      // counted as cache waste. Only said when the cache really did come back
      // cold: a short turn after a summary can still hit a warm cache, and then
      // the note would contradict the number in front of it.
      + (o.kind === 'post-compact' && (o.cache_pct ?? 0) < 20
        ? '<span class="more"> · cold after the summary</span>' : '')
      // Time this turn burned re-reading context the backend had evicted.
      + (o.waste_secs ? `<span class="st-bad"> · waste ${fmtSec1(o.waste_secs)}</span>` : '')
      // The rate divides the tokens actually evaluated (cache-excluded), like
      // the Backends table — dividing the whole prompt by the short time of a
      // cached prefill invented impossible speeds.
      + (o.prefill_secs && o.prefill_tokens ? `<span class="more"> · ${fmtRate(o.prefill_tokens / o.prefill_secs)}</span>` : '')));
  }
  if (genM > 0) {
    out.push(ev('g', firstTok ?? end - genM * 1000, genM,
      `${fmtTok(o.completion_tokens)} tok · ${fmtSec1(genM)} · ${(o.gen_tps ?? 0).toFixed(1)} t/s`));
  }
  return done(out, at, end);
}

const stripTags = s => s.replace(/<[^>]*>/g, '');

/** `outcome` as an operator reads it, with the HTTP status when there is one. */
const outcomePhrase = o => (o.status && o.status >= 500 ? `HTTP ${o.status} · ` : '')
  + String(o.outcome || 'failed').replace(/_/g, ' ');

/**
 * Details: one collapsible block per conversation, its stage events merged onto
 * one timeline and printed newest first, each line with its own timestamp and
 * numbers. A gap over 30s between two requests becomes its own `idle` line —
 * that quiet stretch is what a conversation looks like.
 */
function renderDetails(rows, rvs = []) {
  const now = S.overview ? S.overview.now_ms : Date.now();
  const out = [];
  for (const unit of threadUnits(rows)) {
    const head = unit[0];
    const c = cvar(colorClass(fmtWho(head.o)));
    const shut = S.collapsed.has(head.key);
    const asc = [...unit].sort((a, b) => a.plan.at - b.plan.at);
    const last = Math.max(...unit.map(x => x.plan.end));
    const bk = head.o.backend ? ` → ${esc(bkName(head.o.backend))}` : '';
    // The conversation's current state: a running request decides (prefill
    // until the first token, decode after), else a queued one; an idle
    // conversation carries no chip at all.
    const run = unit.find(x => x.kind === 'run'), wait = unit.find(x => x.kind === 'wait');
    // An active conversation says how it is being served, not only that it is.
    // Decode is the live stream's own rate; prefill is measured on the newest
    // finished request here, because a request cannot time its own prefill — by
    // the time the first token proves anything, it is already decoding.
    const pre = run ? prefillRate(unit) : null;
    const chip = run
      ? (run.o.state === 'generating'
        ? `${pre ? `<span class="badge warn" title="${pre.tip}">prefill ${pre.txt} tok/s</span>` : ''}`
          + `<span class="badge dec" title="tokens generated per second, this request">${run.o.tokens_per_sec != null ? `decode ${fmtRate(run.o.tokens_per_sec)} t/s` : 'decode \u2026'}</span>`
        : `<span class="badge warn" title="the first token has not arrived${pre ? ` \u2014 prefill runs at ${pre.txt} tok/s here (${pre.tip})` : ''}">prefill ${fmtDur(run.o.elapsed_secs)}</span>`)
      : wait ? (stallBadge(wait.o)
        || `<span class="badge q" title="Position in this tenant's own queue">waiting #${wait.o.pos}</span>`)
      : '';
    // How many of this conversation's requests were summarization calls — the
    // The download mark ties the striped blocks on the graph to the number
    // beside the name.
    const cmpN = unit.filter(x => x.o.kind === 'compaction').length;
    // The audit's worst flags ride the header: a folded conversation still
    // says it carries one, and the line that earned it spells its own badges.
    const unitFlags = mergeFlags(unit.flatMap(x => x.o.flags || []));
    // The summary is three right-aligned columns so the numbers line up
    // across headers; on phones the columns drop their min-widths and wrap.
    const sum = `<span class="sum"><i>${unit.length} req</i><i>${fmtTok(unit.reduce((a, x) => a + rowTokens(x), 0))} tok</i>`
      + `<i>${fmtTime(asc[0].plan.at)}→${last >= now - 1500 ? 'now' : fmtTime(last)}</i></span>`;
    out.push(`<button class="det-h" style="--c:var(--${c})" data-key="${esc(head.key)}" aria-expanded="${!shut}"
      title="${shut ? 'expand' : 'collapse'} this conversation">
      <span class="chev">${ico(shut ? 'chevron-right' : 'chevron-down')}</span><span class="who">${esc(fmtWho(head.o))}</span>
      ${head.s || head.o.session_label ? `${priCtl(head.o, head.s || head.o.session)}<span class="who">#${esc(sessName(head.o))}</span>` : ''}
      <span class="sub" title="${esc(head.o.model)}${bk}">${esc(head.o.model)}${bk}</span>${chip}
      ${cmpN ? `<span class="badge cmp" title="${cmpN} summarization request${cmpN > 1 ? 's' : ''} attached to this conversation">${ico('download')} ${cmpN}</span>` : ''}
      ${unitFlags.length ? flagBadges(unitFlags) : ''}
      ${sum}
      ${head.s ? `<span class="logs-link jump-chip" data-action="conv-open" data-session="${esc(head.s)}" data-user="${esc(head.o.tenant)}" title="open this conversation in the viewer">${ico('list-unordered')} View</span>` : ''}</button>`);
    if (shut) continue;
    const lines = [];
    for (let i = 0; i < asc.length; i++) {
      if (i > 0) {
        const gap = (asc[i].plan.at - asc[i - 1].plan.end) / 1000;
        // Just before the newer request it separates the two from. The tools
        // the newer request carries are what ran during the quiet stretch.
        if (gap > 30) {
          const tools = (asc[i].o.tools || []).join(', ');
          lines.push({ t: asc[i].plan.at - 1, html: `<div class="det-row dim"><span class="when">${fmtTime(asc[i - 1].plan.end)}</span>`
            + '<span class="st i">idle</span><span class="val">' + fmtDur(gap)
            + (tools ? ` <span class="dim">\u00b7 tool ${esc(tools)}</span>` : '') + '</span></div>' });
        }
      }
      const evs = asc[i].plan.events;
      const rFlags = mergeFlags(asc[i].o.flags || []);
      evs.forEach((e, ei) => {
        // Live stage lines (the running request's now-still-unfinished ones)
        // wear the tenant's own colour wash. The line
        // belongs to one request, so it opens the conversation on that request.
        const rid = asc[i].o.rid;
        // The audit's verdict arrives after the request is done, so it lands
        // on the request's last stage line — where its numbers already sit.
        const fl = ei === evs.length - 1 && rFlags.length ? ' ' + flagBadges(rFlags) : '';
        lines.push({ t: e.at, html: `<div class="det-row${e.live ? ' live' : ''}"${rid ? ` data-action="log-jump" data-rid="${rid}" title="open this conversation at this request"` : ''}><span class="when">${fmtTime(e.at)}</span>`
          + `<span class="st ${e.k}">${STAGE[e.k]}</span><span class="val">${e.line}${fl}</span>${rid ? '<span class="jump jump-chip">\u2263 View</span>' : ''}</div>` });
      });
    }
    lines.sort((a, b) => b.t - a.t);
    out.push(`<div class="det-body" style="--c:var(--${c})">${lines.map(l => l.html).join('')}</div>`);
  }
  // Running reviews come last in the list: their own unit each, after the
  // conversations — the worker claimed their slot outside the user queue.
  for (const r of rvs) out.push(rvDetailsUnit(r));
  return out.join('') || '<div class="empty">Nothing running or waiting</div>';
}

/**
 * One running review as a Details unit: the header names the conversation,
 * model and elapsed time; inside, one live stage line names the prompt. The
 * header folds like any other; the View chip opens the review itself, as the
 * pill and the graph row do.
 */
function rvDetailsUnit(r) {
  const j = r.o;
  const shut = S.collapsed.has(r.key);
  const e = r.plan.events[0];
  return `<button class="det-h rv" style="--c:var(--vip)" data-rvid="${esc(r.id)}" aria-expanded="${!shut}"
    title="${shut ? 'expand' : 'collapse'} this review">
    <span class="chev">${ico(shut ? 'chevron-right' : 'chevron-down')}</span><span class="who">⟲ review · ${esc(r.name)}</span>
    <span class="sub" title="${esc(j.model)} → ${esc(j.backend)}">${esc(j.model)} → ${esc(bkName(j.backend))}</span>
    <span class="badge vip" title="the review holds its backend's slot on this board only — a user request is served beside it">running</span>
    ${j.auto ? `<span class="Label Label--accent">auto · ${esc(j.rule_name || '?')}</span>` : ''}
    <span class="sum"><i>${esc(j.user)}</i><i>${fmtTime(j.started_ms)}→now</i></span>
    <span class="logs-link rv-open jump-chip" data-action="rv-goto" data-id="${esc(r.id)}" title="open this review on the Reviews page">${ico('list-unordered')} View</span></button>`
    + (shut ? '' : `<div class="det-body" style="--c:var(--vip)"><div class="det-row live rv" data-rvid="${esc(r.id)}"><span class="when">${fmtTime(e.at)}</span><span class="st rv">review</span><span class="val">${e.line}</span></div></div>`);
}

/** Seconds, always one decimal — the Requests table's time format. */
const fmtSec1 = s => s == null ? null : s.toFixed(1) + 's';

/** Put a count inside a segmented control's label (`Active 3`, `All 12`). */
function segCount(sel, i, n) {
  const span = $$(sel + ' label span')[i];
  if (span) span.innerHTML = `${span.textContent.replace(/\s*[\d.,]+\s*$/, '')} <b>${fmtNum(n)}</b>`;
}

/** `--c1`…`--c8` name of a tenant's hue slot. */
const cvar = cls => cls === 'cother' ? 'c-other' : cls;

/** Prefill speed of one finished request: prompt tokens over the time the
 *  backend spent reading them (dispatch to first token). Null when either half
 *  is missing — a response that never streamed has no first token to measure. */
function prefillOf(o) {
  const secs = o.prefill_secs ?? (o.stage?.first_token != null && o.stage?.dispatch != null
    ? (o.stage.first_token - o.stage.dispatch) / 1000 : null);
  const tok = o.prefill_tokens ?? o.prompt_tokens;
  if (!secs || !tok || secs <= 0) return null;
  return { tps: tok / secs, tok, secs };
}

/** The prefill speed a running conversation is being served at, from the newest
 *  finished request in it whose prefill was measurable. */
function prefillRate(unit) {
  const done = unit.filter(x => x.kind === 'done').sort((a, b) => (b.o.at_ms || 0) - (a.o.at_ms || 0));
  for (const d of done) {
    const p = prefillOf(d.o);
    if (p) return { txt: fmtRate(p.tps), tip: `measured on the last finished request here: ${fmtTok(p.tok)} tok in ${fmtSec1(p.secs)}` };
  }
  return null;
}

/** Generated tokens of a row, however the row is shaped. */
const rowTokens = row => row.kind === 'done' ? row.o.completion_tokens : row.kind === 'run' ? row.o.tokens : 0;

/** Running and waiting rows share one treatment wherever they are listed. */
const liveCls = row => row.kind === 'run' || row.kind === 'wait' ? ' is-live' : '';

/** Conversations ordered by when each **started** — newest start first, so a
 *  session never moves while it runs; a request without a session stands alone. */
function threadUnits(rows) {
  const groups = new Map();
  for (const r of rows) {
    if (!groups.has(r.key)) groups.set(r.key, []);
    groups.get(r.key).push(r);
  }
  return [...groups.values()].sort((a, b) => Math.min(...b.map(x => x.plan.at)) - Math.min(...a.map(x => x.plan.at)));
}

const saveCollapsed = () => {
  try { localStorage.setItem('omq.collapsed', JSON.stringify([...S.collapsed])); } catch { /* storage blocked */ }
};

/** Fold handlers for the Details conversation headers (state lives in
 *  S.collapsed, because the list is rebuilt on every poll). */
function wireFold() {
  $$('#ov-now .det-h').forEach(b => {
    b.onclick = e => {
      // The priority control and the logs link sit in this header; folding on
      // top of using either would hide the very row the click was about.
      if (e.target.closest('.pri, .logs-link')) return;
      const k = b.dataset.key || `rv:${b.dataset.rvid}`;
      if (S.collapsed.has(k)) S.collapsed.delete(k); else S.collapsed.add(k);
      saveCollapsed();
      render();
    };
  });
}




/**
 * The rows the Overview draws: live runs, the queue and — when Show is All — the
 * finished log. `key` names the conversation: the session tag when the request
 * carries one, otherwise the request itself, so a session-less tenant's requests
 * each get a line of their own. /state is not scoped by ?tenant=, so its rows are
 * scoped here.
 */
/** Names the conversation: the session tag when the request carries one,
 *  otherwise the request itself, so a session-less tenant's requests each get
 *  a line of their own. The Capacity pills carry the same key, so a pill click
 *  lands on the same Details row its graph row focuses. */
const keyOf = (o, fallback) => o.session ? `${fmtWho(o)}#${o.session}` : `${fmtWho(o)}·${o.model}·${fallback}`;

function reqRows(st, ov, all) {
  const now = ov.now_ms;
  const rows = [
    ...(st.runs || [])
      .map(r => ({ kind: 'run', t: now, s: r.session || null, o: r, key: keyOf(r, 'live') })),
    // Waiting and finished rows come from the Overview payload (filtered
    // server-side by tenant, model and backend), so the priority filter — which
    // the server knows nothing about — has to be applied here too, or filtering
    // by `top` would still list every other session waiting in front of it.
    ...ov.queue.filter(w => prioSel(priOf(w)))
      .map(w => ({ kind: 'wait', t: now - w.waited_secs * 1000, s: w.session || null, o: w, key: keyOf(w, 'queue') })),
  ];
  const activeN = rows.length;
  if (all) for (const x of ov.recent) {
    if (prioSel(priOf(x))) rows.push({ kind: 'done', t: x.at_ms, s: x.session || null, o: x, key: keyOf(x, x.at_ms) });
  }
  return { rows, activeN };
}

/**
 * The list under the timeline: one block per conversation, one line per stage
 * event. Show: Active = running + waiting; All also lists recently finished
 * (live lines carry the tenant's colour wash). Prefill is size · seconds
 * (≈ while estimated), Gen time the generation seconds (for a running request:
 * since its first token), Cache the prefix-cache share of finished prompts.
 */
function renderRequests(st, ov) {
  const now = ov.now_ms;
  const { rows, activeN } = reqRows(st, ov, S.reqShow === 'all');
  // The counts that used to be a sentence above the list sit in the toggle —
  // the All count is the whole window even while Active is selected.
  segCount('#ov-req-show', 0, activeN);
  segCount('#ov-req-show', 1, activeN + ov.recent.length);
  for (const r of rows) r.plan = stagePlan(r, now);
  const rvs = reviewingRows(ov);
  for (const r of rvs) r.plan = stagePlan(r, now);
  setHTML($('#ov-now'), renderDetails(rows, rvs));
  wireFold();
  // A running review's live line opens the review, like its pill and row.
  $$('#ov-now .det-row[data-rvid]').forEach(el => {
    el.onclick = () => openReview(el.dataset.rvid);
  });
}

function renderBackendStats(ov) {
  const pct = x => x == null ? '—' : `${Math.round(x * 100)}%`;
  // One lease chip per slot: state, holder, and the number that matters for
  // that state — predicted return and hard deadline (HELD), remaining grace
  // (PARKED), the warm resident (FREE).
  const slotChip = s => {
    if (!s || !s.state) return '';
    const cls = { ACTIVE: 'dec', HELD: 'warn', PARKED: 'q', FREE: '' }[s.state] ?? '';
    const who = s.holder ? `#${esc(String(s.holder))}`
      : (s.resident ? `<span class="dim">resident #${esc(String(s.resident))}</span>` : '');
    const nums = [];
    if (s.return_in_s != null) nums.push(s.state === 'PARKED' ? `grace ${fmtDur(s.return_in_s)} left` : `back ~${fmtDur(s.return_in_s)}`);
    if (s.deadline_in_s != null) nums.push(`deadline ${fmtDur(s.deadline_in_s)}`);
    if (s.state === 'FREE' && s.resident) nums.push('warm');
    return `<span class="slot-chip" title="slot ${esc(String(s.slot ?? ''))}${s.ctx_tokens ? ` · ${fmtTok(s.ctx_tokens)} tok` : ''}">`
      + `<span class="badge ${cls}">${esc(s.state)}</span>${who}<span class="dim mono">${nums.join(' · ')}</span></span>`;
  };
  // The lease board under a lease-mode backend's row: slot chips, waste
  // windows, KV headroom, warm accuracy and the binding entry-limit hint.
  // Absent fields (fair backends, old payloads) draw nothing.
  const leaseBoard = b => {
    const slots = Array.isArray(b.slots) ? b.slots.filter(Boolean) : [];
    const w = b.waste && typeof b.waste === 'object' ? b.waste : null;
    const warm = b.warm && typeof b.warm === 'object' ? b.warm : null;
    if (b.scheduler !== 'lease' && !slots.length && !w && !warm) return '';
    const head = b.kv_free_pct != null ? b.kv_free_pct : (w && w.kv_free_pct != null ? w.kv_free_pct : null);
    const acc = warm && warm.warm_accuracy != null ? warm.warm_accuracy : (w ? w.warm_accuracy : null);
    const nums = [
      w ? `waste 1m ${pct(w.waste_1m)} · 15m ${pct(w.waste_15m)} · 1h ${pct(w.waste_60m)}` : '',
      w && w.waste_of_busy != null ? `of busy ${pct(w.waste_of_busy)}` : '',
      head != null ? `headroom ${head}% KV free` : '',
      acc != null ? `warm accuracy ${pct(acc)}` : '',
      b.evictions_10m ? `evictions 10 m ${b.evictions_10m}` : '',
    ].filter(Boolean);
    return `<tr class="lease-board"><td colspan="9">`
      + (slots.length ? `<div class="slots">${slots.map(slotChip).join('')}</div>` : '')
      + (nums.length ? `<div class="lb-nums mono">${nums.map(n => `<span>${esc(n)}</span>`).join('')}</div>` : '')
      + (warm && warm.entry_limit_suggestion != null
        ? `<div class="lb-warm">warm: prompt-cache entries bind — try <code>HALOGEN_CACHE_ENTRIES ≈ ${esc(String(warm.entry_limit_suggestion))}</code></div>` : '')
      + (warm && Array.isArray(warm.warnings) ? warm.warnings : [])
        .map(m => `<div class="lb-warm">${esc(m)}</div>`).join('')
      + '</td></tr>';
  };
  setHTML($('#ov-backends'), ov.backends.length ? `<table class="table table-striped">
    <tr><th>Backend</th><th class="num">Slots</th><th class="num">Requests</th><th class="num">Errors</th><th class="num">First token p50 / p95</th><th class="num">Gen tok/s</th><th class="num">Prefill tok/s</th><th class="num" title="share of prefill time lost re-reading evicted context">Waste</th><th>Output tok/s</th></tr>
    ${ov.backends.map(b => `<tr>
      <td><span class="sdot ${b.online ? 'on' : 'off'}"></span>${bkCell(b.label, true)} ${typeBadge(b.api_type)}${schedChip(b)}</td>
      <td class="num">${b.online ? `${b.running}/${b.max}` : '<span class="st-bad">offline</span>'}</td>
      <td class="num">${fmtNum(b.requests)}</td>
      <td class="num ${b.errors ? 'st-bad' : 'dim'}">${fmtNum(b.errors)}</td>
      <td class="num">${fmtSecs(b.ttft_p50)} / ${fmtSecs(b.ttft_p95)}</td>
      <td class="num">${fmtRate(b.gen_p50)}</td>
      <td class="num">${fmtRate(b.prefill_tps)}</td>
      <td class="num">${wasteCell(b)}</td>
      <td class="sparkcell">${b.online ? spark(b.spark) : '<span class="dim">—</span>'}</td></tr>${leaseBoard(b)}`).join('')}
    </table>` : '<div class="empty">No backends configured</div>');
}

/** Waste cell for a windowed group (backend/tenant): share of its prefill
 *  time lost to cache eviction, absolute time beside it; `—` when no
 *  prefill was measurable there (not zero — it is absence, not a clean run). */
const wasteCell = x => x.waste_pct == null ? '<span class="dim">—</span>'
  : `<span class="${x.waste_pct >= 15 ? 'st-bad' : x.waste_pct >= 5 ? 'st-warn' : 'st-ok'} mono">${x.waste_pct}%</span>`
  + (x.waste_secs >= 60 ? ` <span class="dim mono">${Math.round(x.waste_secs / 60)}m</span>` : '');

function renderTenantStats(st, ov) {
  const now = c => [c.running ? `${c.running} running` : '', c.queued ? `<span class="st-warn">${c.queued} waiting</span>` : '']
    .filter(Boolean).join(' · ') || '<span class="dim">idle</span>';
  setHTML($('#ov-tenants'), ov.tenants.length ? `<table class="table table-striped">
    <tr><th>Tenant</th><th>Now</th><th class="num">Requests</th><th>Share of slot time</th><th class="num">Wait p95</th><th class="num">First token p50</th><th class="num">Gen tok/s</th><th class="num">Tokens in / out</th><th class="num" title="share of this tenant's prefill time lost to cache eviction">Waste</th></tr>
    ${ov.tenants.map(c => `<tr>
      <td>${swatch(c.id)}<span class="mono">${esc(c.id)}</span>${idBadges(c.id, { registered: c.registered }, st, true)}</td>
      <td>${now(c)}</td>
      <td class="num">${fmtNum(c.requests)}${c.errors ? ` <span class="st-bad" title="errors">(${c.errors} err)</span>` : ''}</td>
      <td><span class="share"><i class="${colorClass(c.id)}" style="width:${(c.share * 100).toFixed(1)}%"></i></span> ${Math.round(c.share * 100)}%</td>
      <td class="num">${fmtSecs(c.wait_p95)}</td>
      <td class="num">${fmtSecs(c.ttft_p50)}</td>
      <td class="num">${fmtRate(c.gen_p50)}</td>
      <td class="num">${fmtTok(c.prompt_tokens)} / ${fmtTok(c.completion_tokens)}</td>
      <td class="num">${wasteCell(c)}</td></tr>`).join('')}
    </table>` : `<div class="empty">No requests ${winWhen()}</div>`);
}

// --- Backends

function typeBadge(t) {
  const cls = { Ollama: 'Label Label--success', OpenAI: 'Label Label--accent', Both: 'Label Label--accent', 'System One': 'badge vip', '???': 'Label Label--attention' }[t] || 'Label';
  return `<span class="${cls}">${esc(t)}</span>`;
}

/** The scheduler-mode pill a backend row carries: the resolved mode, one
 *  shared style, so Activity and Backends say it in the same colours. */
function schedChip(b) {
  return b.scheduler
    ? ` <span class="badge sched ${esc(b.scheduler)}" title="scheduler: ${esc(b.scheduler)} (auto resolves to what the slot probe supports)">${esc(b.scheduler)}</span>` : '';
}

function opCell(b) {
  if (b.active_op) {
    return `<span class="op st-warn"><span class="spin"></span>${esc(b.active_op.verb)} ${esc(b.active_op.model)} · ${b.active_op.elapsed_secs}s</span>`;
  }
  const r = b.results?.[0];
  if (r) {
    return r.ok
      ? `<span class="st-ok">${ico('check')} ${esc(r.verb.replace(/ing$/, 'ed'))} ${esc(r.model)}</span>`
      : `<span class="st-bad" title="${esc(r.error)}">${ico('x')} ${esc(r.verb)} ${esc(r.model)} failed</span>`;
  }
  return '';
}

function renderBackends(st) {
  // Backend config editing lives here, not in Settings; the settings view
  // (fetched on this page by poll) carries name/token/kind/removed per URL.
  const locked = S.settings?.backends_locked;
  $('#bk-add-backend').hidden = !!locked;
  const note = locked ? `<p class="note flush-note">The backends are set by <code>${esc(locked)}</code>, which wins over the web UI, so they cannot be changed here.</p>` : '';
  if (!st.backends.length) {
    setHTML($('#backends'), note + '<div class="empty">No backends configured</div>');
    return;
  }
  const cfg = new Map((S.settings?.backends || []).map(b => [b.url, b]));
  const editable = !!S.settings && !locked;
  const cols = editable ? 7 : 6;
  const rows = st.backends.map(b => {
    const c = cfg.get(b.url);
    const open = S.expanded.has(b.url);
    const pct = b.max ? Math.min(100, (b.active / b.max) * 100) : 0;
    const noText = c?.redact_log
        ? ' ' + redactBadge('No response text is stored for this backend — log entries keep status, size and timing')
        : '';
    const loaded = new Set(b.models_loaded);
    const hiddenHere = new Set(b.models_hidden);
    let html = `<tr class="bk-row ${open ? 'open' : ''}" data-action="toggle-backend" data-url="${esc(b.url)}">
      <td><span class="caret">${ico(open ? 'chevron-down' : 'chevron-right')}</span><span class="sdot ${b.online ? 'on' : 'off'}"></span>${bkCell(b.url, true)}${b.disabled ? ' <span class="Label">disabled</span>' : ''}${c?.removed ? ' <span class="Label">removed — gone after a restart</span>' : ''}${noText}</td>
      <td>${typeBadge(b.api_type)}${schedChip(b)}</td>
      <td class="num" title="${b.max_detected ? `${b.max} slots reported by the backend` : `${b.max} = settings.max_concurrent_per_backend`}">${b.active}/${b.max}<span class="meter"><i style="width:${pct}%"></i></span></td>
      <td class="num">${fmtNum(b.processed)}</td>
      <td>${b.loaded_known ? `<b>${loaded.size}</b> <span class="dim">loaded ·</span> ` : ''}${b.models_available.length} <span class="dim">available</span></td>
      <td>${opCell(b)}</td>${bkActions(b, c, editable)}</tr>`;
    if (open) {
      // Loaded first, then alphabetical — the order the queue uses.
      const models = [...b.models_available].sort((x, y) =>
        (loaded.has(y) - loaded.has(x)) || x.localeCompare(y));
      const all = S.showAll.has(b.url);
      const shown = all ? models : models.slice(0, MODEL_LIMIT);
      const busy = !!b.active_op;
      // One row per model, in the Tenants key-row band style. The switch serves
      // or hides the model on this backend alone: an exact-name rule scoped to
      // its URL. A glob rule still wins, so a row can stay hidden after "on".
      if (!shown.length) html += `<tr class="key-row">
        <td class="keycell" colspan="${cols}"><span class="dim">This backend lists no models.</span></td></tr>`;
      html += shown.map(m => {
        const isLoaded = loaded.has(m);
        const isHidden = hiddenHere.has(m);
        const ctx = b.loaded_ctx?.[m];
        return `<tr class="key-row${isHidden ? ' is-hidden' : ''}">
          <td class="keycell" colspan="${cols - 1}"><span class="mono name" title="${esc(m)}${isHidden ? ' — hidden on this backend' : ''}">${esc(m)}</span>
            ${isLoaded ? `<span class="Label Label--success">loaded${ctx ? ` · ${Math.round(ctx / 1024)}k ctx` : ''}</span>` : ''}</td>
          <td class="actions"><span class="btn-group">
            <label class="switch" title="${isHidden ? 'Hidden on this backend — serve it again' : 'Served on this backend — hide it here'}">
              <input type="checkbox" data-serve data-idx="${b.idx}" data-url="${esc(b.url)}" data-model="${esc(m)}" ${isHidden ? '' : 'checked'}><span></span></label>
            ${b.can_control ? (isLoaded
              ? `<button class="btn btn-sm" data-action="model" data-op="unload" data-idx="${b.idx}" data-model="${esc(m)}" ${busy ? 'disabled' : ''}>Unload</button>`
              : `<button class="btn btn-sm" data-action="model" data-op="load" data-idx="${b.idx}" data-model="${esc(m)}" ${busy ? 'disabled' : ''}>Load</button>`) : ''}
          </span></td></tr>`;
      }).join('');
      if (models.length > MODEL_LIMIT) html += `<tr class="key-row">
        <td class="keycell" colspan="${cols - 1}"><button class="linkbtn" data-action="show-all" data-url="${esc(b.url)}">${all ? 'Show fewer' : `Show all ${models.length} models`}</button></td>
        <td class="actions"></td></tr>`;
    }
    return html;
  }).join('');
  setHTML($('#backends'), `${note}<table class="table table-striped">
    <tr><th>Backend</th><th>Type</th><th class="num">Active</th><th class="num">Done</th><th>Models</th><th>Control</th>${editable ? '<th></th>' : ''}</tr>
    ${rows}</table>`);
}

/** The Models page's three tabs share one section: this picks the tab and
 *  shows only its box. The tab radio strip lives in the static header; the
 *  choice persists per browser and rides the hash (`#models/aliases`). */
function renderModels(st) {
  const tab = S.modelsTab;
  $$('#models-tabs input').forEach(r => { r.checked = r.value === tab; });
  $('#backends').style.display = tab === 'backends' ? '' : 'none';
  $('#models-list').style.display = tab === 'models' ? '' : 'none';
  $('#aliases-wrap').style.display = tab === 'aliases' ? '' : 'none';
  // Aliases own their own editor; the backend tools belong to the other tabs.
  const aliases = tab === 'aliases';
  $('#models-policy-btn').style.display = aliases ? 'none' : '';
  $('#bk-add-backend').style.display = aliases ? 'none' : '';
  $('#bk-add-backend').hidden = aliases ? false : !!S.settings?.backends_locked;
  if (aliases) $('#policy-count').hidden = true;
  if (tab === 'backends') renderBackends(st);
  else if (tab === 'models') renderModelsTab(st);
  else renderAliasesTab(st);
}

/** A model is shown when at least one backend lists it and it is not hidden on
 *  every backend that lists it (`models_hidden` already reflects the policy). */
function servedModelRows(st) {
  const rows = new Map();   // listed model name -> backends that list it
  for (const b of st.backends) {
    const hidden = new Set(b.models_hidden || []);
    for (const m of b.models_available) {
      if (!hidden.has(m)) {
        if (!rows.has(m)) rows.set(m, []);
        rows.get(m).push(b);
      }
    }
  }
  return [...rows].sort((a, b) => a[0].localeCompare(b[0]));
}

/** The tier stored for one (model, backend), or null when unranked. */
function storedTier(model, url) {
  const p = S.modelPolicy?.priorities;
  const t = p && p[model] && p[model][url];
  return Number.isInteger(t) && t >= 1 ? t : null;
}

/** The global switch is off when a global hide rule names this model exactly
 *  (that is what `models/toggle` off writes; a glob hide still leaves it on). */
function modelHiddenEverywhere(model) {
  const p = S.modelPolicy;
  if (!p) return false;
  const eq = r => r.action === 'hide' && !r.backends.length
    && r.pattern.toLowerCase() === model.toLowerCase();
  if ((p.rules || []).some(eq)) return true;
  return p.mode === 'allow' && !(p.rules || []).some(r =>
    r.action === 'allow' && !r.backends.length
    && (r.pattern === '*' || r.pattern.toLowerCase() === model.toLowerCase()));
}

/** A Models-tab chip for one backend of one model, as the row and a tier write
 *  draw it: name, stored tier, offline mark. */
function modelChipHtml(b, model) {
  const t = storedTier(model, b.url);
  return `<span class="Label${b.online ? '' : ' dim'}" data-tchip data-model="${esc(model)}" data-url="${esc(b.url)}" title="${esc(b.url)}${b.online ? '' : ' — offline'}">${esc(bkName(b.url))}${t ? ` · #${t}` : ''}${b.online ? '' : ' · offline'}</span>`;
}

/** Repaint one chip after a tier write. The opened row keeps its inputs — a
 *  table redraw would drop what the operator is still typing in another row. */
function repaintChip(model, url) {
  const b = bkFind(url);
  const chip = b && $$('#models-list [data-tchip]')
    .find(c => c.dataset.model === model && c.dataset.url === url);
  if (!chip) return;
  const t = storedTier(model, url);
  chip.textContent = `${bkName(url)}${t ? ` · #${t}` : ''}${b.online ? '' : ' · offline'}`;
}

function renderModelsTab(st) {
  const box = $('#models-list');
  const rows = servedModelRows(st);
  if (!rows.length) {
    setHTML(box, '<div class="empty">No served models</div>');
    return;
  }
  const body = rows.map(([model, bs]) => {
    const open = S.openModels.has(model);
    const chips = bs.map(b => {
      const loaded = b.models_loaded.includes(model);
      const ctx = b.loaded_ctx?.[model];
      return modelChipHtml(b, model)
        + (loaded ? `<span class="Label Label--success">loaded${b.loaded_known && ctx ? ` · ${Math.round(ctx / 1024)}k ctx` : ''}</span>` : '');
    }).join('');
    const on = !modelHiddenEverywhere(model);
    let html = `<tr class="bk-row ${open ? 'open' : ''}" data-action="toggle-model" data-model="${esc(model)}">
      <td><span class="caret">${ico(open ? 'chevron-down' : 'chevron-right')}</span><span class="mono">${esc(model)}</span></td>
      <td><span class="mcell">${chips}</span></td>
      <td class="col-sw"><label class="switch" title="${on ? 'Served everywhere — hide it on every backend' : 'Hidden everywhere — serve it again'}">
        <input type="checkbox" data-gserve data-model="${esc(model)}" ${on ? 'checked' : ''}><span></span></label></td></tr>`;
    if (open) {
      html += bs.map(b => {
        const t = storedTier(model, b.url);
        const loaded = b.models_loaded.includes(model);
        return `<tr class="key-row">
          <td class="keycell msub"><span class="bk-addr">${esc(bkName(b.url))}</span>${loaded ? '<span class="Label Label--success">loaded</span>' : b.online ? '<span class="dim">not loaded</span>' : '<span class="dim">offline</span>'}</td>
          <td>Priority <input class="form-control prio" type="number" min="1" max="9" value="${t ?? ''}" data-tier data-model="${esc(model)}" data-url="${esc(b.url)}"> <span class="field-hint msub-hint">empty = unranked · equal numbers share</span></td>
          <td class="col-sw"><label class="switch" title="${b.online ? '' : 'Offline — '}Served on this backend — hide it here">
            <input type="checkbox" data-serve data-idx="${b.idx}" data-url="${esc(b.url)}" data-model="${esc(model)}" checked><span></span></label></td></tr>`;
      }).join('');
    }
    return html;
  }).join('');
  setHTML(box, `<table class="table table-striped">${body}</table>`);
}

/** An alias entry as the editor and the chips see it: targets sorted by tier,
 *  plus whether the stored value is still the flat `alias: model` form. */
function aliasTargets(v) {
  if (typeof v === 'string') return { flat: true, rows: [{ model: v, tier: 1 }] };
  const rows = Object.entries(v || {}).map(([model, tier]) => ({ model, tier: +tier || 1 }));
  rows.sort((a, b) => a.tier - b.tier || a.model.localeCompare(b.model));
  return { flat: false, rows };
}

function renderAliasesTab(st) {
  const aliases = S.settings?.fields.find(f => f.key === 'model_aliases')?.value || {};
  const names = Object.keys(aliases).sort((a, b) => a.localeCompare(b));
  const ff = S.settings?.fields.find(f => f.key === 'fallback_model');
  const current = typeof ff?.value === 'string' ? ff.value : '';
  const served = servedModelRows(st).map(([m]) => m);
  const options = ['<option value="">Off</option>']
    .concat([...new Set([...served, ...names])].sort((a, b) => a.localeCompare(b))
      .map(m => `<option ${m === current ? 'selected' : ''}>${esc(m)}</option>`));
  if (current && !served.includes(current) && !names.includes(current)) {
    options.push(`<option selected>${esc(current)}</option>`);   // a name no longer served is still shown
  }
  const fallback = `<div class="Box bx-pad"><div class="fallback">
    <b>Fallback model</b>
    <select class="form-select" id="fallback-select">${options.join('')}</select>
    <span class="field-hint mfallback-hint">Serve this when a request names a model nothing serves. A model or an alias. Empty: off.</span>
  </div></div>`;
  const table = `<div class="Box">
    <div class="Box-header"><h2 style="margin:0">Aliases</h2><button class="btn btn-primary btn-sm" data-action="add-alias">+ Add alias</button></div>
    <div class="tscroll">${names.length ? `<table class="table table-striped">
      ${names.map(n => {
        const { flat, rows } = aliasTargets(aliases[n]);
        const chips = rows.map(r => `<span class="Label">${esc(r.model)} · #${r.tier}</span>`).join('');
        return `<tr><td class="mono">${esc(n)}</td>
          <td><span class="mcell">${chips}</span>${flat ? ' <span class="dim">from <code>model_aliases</code></span>' : ''}</td>
          <td class="col-act"><span class="btn-group">
            <button class="btn btn-sm" data-action="alias-edit" data-alias="${esc(n)}">Edit</button>
            <button class="btn btn-sm btn-danger" data-action="alias-remove" data-alias="${esc(n)}">Remove</button></span></td></tr>`;
      }).join('')}</table>` : '<div class="empty">No aliases yet.<br>An alias names a model, or a ranked set: the top-ranked target that can serve now answers.</div>'}</div></div>`;
  setHTML($('#aliases-wrap'), fallback + table);
}

/** Config controls for a row: Load model… / Edit / Disable·Enable / Remove,
 *  or Add back for a removed one. "Load model…" acts on the backend, the way
 *  a tenant row's '+ Key' acts on the tenant. */
function bkActions(b, c, editable) {
  if (!editable) return '';
  if (c?.removed) return `<td class="actions"><button class="btn btn-sm" data-action="backend-restore" data-url="${esc(b.url)}" data-name="${esc(c.name ?? '')}">Add back</button></td>`;
  return `<td class="actions"><span class="btn-group">
    ${b.can_control ? `<button class="btn btn-sm" data-action="load-other" data-idx="${b.idx}" ${b.active_op ? 'disabled' : ''}>Load model…</button>` : ''}
    <button class="btn btn-sm" data-action="backend-edit" data-url="${esc(b.url)}">Edit</button>
    <button class="btn btn-sm" data-action="backend-toggle" data-url="${esc(b.url)}">${b.disabled ? 'Enable' : 'Disable'}</button>
    <button class="btn btn-sm btn-danger" data-action="backend-remove" data-url="${esc(b.url)}">Remove</button></span></td>`;
}

// --- Tenants: registered tenants and unregistered queue ids in one list

/** Names a tenant can be registered under (mirrors the server's rule). */
const NAME_RE = /^[A-Za-z0-9._-]{1,64}$/;

/** Badges after an id: kind, priority, and block state. */
function idBadges(id, { registered, disabled, blocked }, st, compact = false) {
  let h = '';
  if (registered) h += ` <span class="Label Label--accent" title="Registered tenant: authenticates with its API keys">${ico('key')}${compact ? '' : ' registered'}</span>`;
  else if (id.startsWith('unverified:')) h += ' <span class="Label Label--attention" title="A keyless request claimed a registered name">unverified</span>';
  if (disabled) h += ' <span class="Label Label--danger">disabled</span>';
  else if (blocked) h += ' <span class="Label Label--danger">blocked</span>';
  return h;
}

/** Queue depth for the narrow list column; the running count is a tooltip. */
function queueShort(u) {
  const n = u ? u.queued + u.processing : 0;
  return n ? `<b class="st-warn" title="${u.processing} running">${n}</b>` : '<span class="dim">0</span>';
}

function lastUsed(c) {
  return Math.max(0, ...c.keys.map(k => k.last_used_ms || 0));
}

/**
 * Every tenant: registered ones (listed even when idle) and the
 * unregistered ids that currently have live state, busiest first.
 */
function identities() {
  const st = S.state;
  const live = new Map(st.users.map(u => [u.id, u]));
  const rows = S.tenants.map(c => ({ id: c.name, reg: c, u: live.get(c.name) }));
  const known = new Set(S.tenants.map(c => c.name));
  for (const u of st.users) if (!known.has(u.id)) rows.push({ id: u.id, reg: null, u });
  const out = r => (r.u ? r.u.queued + r.u.processing : 0);
  rows.sort((a, b) => out(b) - out(a)
    || (b.u?.done ?? 0) - (a.u?.done ?? 0)
    || Number(!!b.reg) - Number(!!a.reg)
    || a.id.localeCompare(b.id));
  return rows;
}

function rowFlags(r) {
  return { registered: !!r.reg, disabled: !!r.reg?.disabled, blocked: !!r.u?.blocked };
}

function renderTenants(st) {
  const all = identities();
  const rows = all.filter(r => S.tenantFilter === 'all'
    || (S.tenantFilter === 'registered') === !!r.reg);
  // Demo mode is screenshotted without a click: show both levels from the start.
  if (DEMO && !S.demoTenantsSeeded) {
    S.demoTenantsSeeded = true;
    for (const r of rows) if (r.reg) S.openTenants.add(r.id);
  }
  const anyOpen = rows.some(r => S.openTenants.has(r.id));
  $('#tenant-expand').textContent = anyOpen ? 'Collapse all' : 'Expand all';
  // The autopin switch lives in the page's Settings section: the setting is
  // about tenant keys, and this is where keys are handed out. The field travels with the settings payload.
  const f = setField('label_autopin');
  const ap = $('#tenant-autopin');
  ap.checked = f ? !!f.value : false;
  ap.disabled = !f || !!f.locked_by;
  $('#autopin-wrap').title = f?.locked_by
    ? `label_autopin is set by ${f.locked_by}, which wins over the web UI`
    : 'A key no tenant owns that reads <tenant>:<label> — an enabled tenant’s name, a colon, a label — enrols itself as that tenant’s key with that label. On, anyone who knows a tenant name can get a key; off, only keys given out here are known.';
  setHTML($('#tenant-list'), rows.length ? `<table class="table table-striped">
    <tr><th>Tenant / key</th><th class="num">Queue</th><th class="num">Done</th><th class="num">Drop</th><th>Last used</th><th class="num"></th></tr>
    ${rows.map(r => tenantRow(r, st) + keyRows(r)).join('')}
    </table>`
    : `<div class="empty">${S.tenantFilter === 'unregistered'
      ? 'No unregistered ids are active.'
      : 'No tenants yet.<br>Create one to hand out API keys.'}</div>`);
  renderBlocked(st);  // the section under this list — quiet ids and IPs no row can hold
}

/** Level 1: one row per id, carrying what the old detail panel offered. */
function tenantRow(r, st) {
  const c = r.reg, u = r.u, id = esc(r.id);
  const ipBlocked = !!u?.ip && st.blocked.ips.includes(u.ip);
  const open = S.openTenants.has(r.id);
  // Windowed waste lives in the overview payload (the Overview poll caches it);
  // without a cached overview there is nothing to say about it.
  const w = (S.overview?.tenants || []).find(x => x.id === r.id);
  const parts = c
    ? [c.note, `${c.keys.length} key${c.keys.length === 1 ? '' : 's'}`,
      u?.ip ? `last IP ${esc(u.ip)}` : '',
      w?.waste_pct != null ? `${w.waste_pct}% prefill lost to eviction` : '']
    : r.id.startsWith('unverified:')
      ? [`a request without a key claimed this registered name, so it queues apart from ${esc(r.id.slice('unverified:'.length))}`]
      : [u?.ip ? `last IP ${esc(u.ip)}` : '', 'identified by X-User-ID only, so any request can use this id'];
  const sub = parts.filter(Boolean).join(' · ');
  const ipBtn = !u?.ip ? '' : ipBlocked
    ? `<button class="btn btn-sm" data-action="unblock" data-kind="ip" data-value="${esc(u.ip)}">Unblock IP</button>`
    : `<button class="btn btn-sm btn-danger" data-action="user" data-op="block-ip" data-id="${id}" title="Block ${esc(u.ip)}">Block IP</button>`;
  const actions = c
    ? `
       <button class="btn btn-sm" data-action="add-key" data-name="${id}">+ Key</button>
       <button class="btn btn-sm" data-action="edit-tenant" data-name="${id}">Edit</button>
       <button class="btn btn-sm ${c.disabled ? '' : 'btn-danger'}" data-action="toggle-tenant" data-name="${id}" title="${c.disabled ? 'Let this tenant through again' : 'Stop this tenant: its keys get 403 and its queue is dropped'}">${c.disabled ? 'Unblock' : 'Block'}</button>
       ${ipBtn}
       <button class="btn btn-sm btn-danger" data-action="delete-tenant" data-name="${id}">Delete</button>`
    : `
       <button class="btn btn-sm btn-primary" data-action="register" data-id="${id}" ${NAME_RE.test(r.id) ? '' : 'disabled title="Not a valid tenant name"'}>Register</button>
       ${u?.blocked && !ipBlocked
         ? `<button class="btn btn-sm" data-action="user" data-op="unblock" data-id="${id}">Unblock</button>`
         : `<button class="btn btn-sm btn-danger" data-action="user" data-op="block" data-id="${id}" title="Block this id">Block</button>`}
       ${ipBtn}`;
  return `<tr class="clickable ${open ? 'open' : ''}" data-action="toggle-keys" data-name="${id}">
      <td><span class="caret">${c ? ico(open ? 'chevron-down' : 'chevron-right') : ''}</span>
        <span class="tenant-name"><span class="mono">${id}</span>${idBadges(r.id, rowFlags(r), st, true)}
        ${c?.redact_log ? REDACT_BADGE : ''}</span>
        <div class="tenant-sub trunc">${sub}</div></td>
      <td class="num">${queueShort(u)}</td>
      <td class="num">${fmtNum(u?.done ?? 0)}</td>
      <td class="num">${fmtNum(u?.dropped ?? 0)}</td>
      <td class="dim nowrap">${c ? fmtAgo(lastUsed(c)) : '<span class="dim">—</span>'}</td>
      <td class="actions"><span class="btn-group">${actions}</span></td></tr>`;
}

/** Says why a record has no body text: switched off, not missing. */
const redactBadge = title => `<span class="Label Label--attention" title="${title}">redacted</span>`;
const REDACT_BADGE = redactBadge("Text not stored — the client's X-Redact-Log header or its tenant, key or backend setting; the log entry keeps user, model, backend, status, size, session and timing");

/** Level 2: the tenant's keys, while its own row is open. */
function keyRows(r) {
  if (!r.reg || !S.openTenants.has(r.id)) return '';
  const ks = r.reg.keys;
  if (!ks.length) return `<tr class="key-row"><td colspan="6" class="keycell">
    No keys — this tenant cannot authenticate yet.
    <button class="btn btn-sm" data-action="add-key" data-name="${esc(r.id)}">+ Key</button></td></tr>`;
  return ks.map(k => {
    const shown = S.revealed.has(k.id);
    const kid = esc(k.id);
    const word = k.label ? esc(k.label) : '<span class="dim">no label</span>';
    return `<tr class="key-row">
      <td class="keycell" colspan="5"><span class="keyval">${esc(shown ? k.key : maskKey(k.key))}</span>
        <button class="btn btn-sm btn-icon" data-action="reveal" data-id="${kid}" title="${shown ? 'Hide' : 'Show'} the key" aria-label="${shown ? 'Hide' : 'Show'} the key">${ico(shown ? 'eye' : 'eye-closed')}</button>
        <button class="btn btn-sm btn-icon" data-action="copy-key" data-id="${kid}" title="Copy the key" aria-label="Copy the key">${ico('copy')}</button>
        <b>${word}</b>${k.redact_log ? ' ' + REDACT_BADGE : ''}
        <div class="tenant-sub">created ${fmtDate(k.created_at_ms)} · last used ${fmtAgo(k.last_used_ms)}</div></td>
      <td class="actions"><span class="btn-group">
        <button class="btn btn-sm" data-action="edit-key" data-id="${kid}">Edit</button>
        <button class="btn btn-sm btn-danger" data-action="revoke-key" data-id="${kid}">Delete</button>
      </span></td></tr>`;
  }).join('');
}

function findKey(id) {
  for (const c of S.tenants) {
    const k = c.keys.find(x => x.id === id);
    if (k) return { tenant: c, key: k };
  }
  return null;
}

// --- Blocked: the quiet entries of the blocklist, shown under the tenant list

function renderBlocked(st) {
  const tbl = (items, kind, label, empty) => items.length ? `<table class="table table-striped">
    ${[...items].sort().map(v => `<tr><td class="mono">${esc(v)}</td>
      <td class="actions"><button class="btn btn-sm" data-action="unblock" data-kind="${kind}" data-value="${esc(v)}">${label}</button></td></tr>`).join('')}
    </table>` : `<div class="empty">${empty}</div>`;
  setHTML($('#blocked-users'), tbl(st.blocked.users, 'user', 'Unblock', 'No blocked IDs'));
  setHTML($('#blocked-ips'), tbl(st.blocked.ips, 'ip', 'Unblock', 'No blocked IP addresses'));
}

// --- Model policy: which models the proxy serves

/** Case-insensitive glob (`*`, `?`) — the server's rule, used for previews. */
function globRe(p) {
  return new RegExp('^' + p.replace(/[.+^${}()|[\]\\]/g, '\\$&').replace(/\*/g, '.*').replace(/\?/g, '.') + '$', 'i');
}

/** Every model any backend lists, grouped case-insensitively, with where it is hidden. */
function modelCatalog(st) {
  const by = new Map();
  for (const b of st.backends) {
    const hidden = new Set(b.models_hidden);
    for (const m of b.models_available) {
      const k = m.toLowerCase();
      if (!by.has(k)) by.set(k, { name: m, per: [] });
      by.get(k).per.push({ b, ok: !hidden.has(m) });
    }
  }
  return [...by.values()]
    .map(m => {
      const n = m.per.filter(p => p.ok).length;
      return { ...m, status: n === m.per.length ? 'served' : n === 0 ? 'hidden' : 'partial' };
    })
    .sort((a, b) => a.name.localeCompare(b.name));
}

/** The Model policy dialog: the mode segment and the hide/allow rule editor.
 *  It lives on the Backends page, where the models it speaks about are listed. */
function renderPolicy() {
  const pol = S.modelPolicy;
  if (!pol) return;
  $$('#model-mode input').forEach(i => { i.checked = i.value === pol.mode; });

  const scope = r => r.backends.length
    ? r.backends.map(u => `<span class="chip" title="${esc(hostOf(u))}">${esc(bkName(u))}</span>`).join('')
    : '<span class="dim">all backends</span>';
  const list = rules => `<ul class="rules">${rules.map(r => `<li>
      <div class="rule-top"><span class="keyval">${esc(r.pattern)}</span>
        <button class="btn btn-sm btn-danger" data-action="del-rule" data-id="${esc(r.id)}">Remove</button></div>
      <div class="rule-meta"><span class="chips">${scope(r)}</span>
        <span class="dim">· ${r.matches} match${r.matches === 1 ? '' : 'es'}</span>
        ${r.from_toggle ? '<span class="dim" title="Created by a model\'s switch">· from switch</span>' : ''}</div>
    </li>`).join('')}</ul>`;
  const hide = pol.rules.filter(r => r.action === 'hide');
  const allow = pol.rules.filter(r => r.action === 'allow');
  const allowActive = pol.mode === 'allow';
  setHTML($('#policy-rules'), `
    <div class="section-h"><h2>Hide rules</h2><span class="dim">${hide.length}</span></div>
    ${hide.length ? list(hide) : '<div class="empty">No hide rules.</div>'}
    ${allowActive || allow.length ? `
      <div class="section-h rules-h"><h2>Allow rules</h2><span class="dim">${allowActive ? allow.length : 'inactive in this mode'}</span></div>
      <div class="${allowActive ? '' : 'rules-inactive'}">${allow.length ? list(allow)
        : '<div class="empty">No allow rules — nothing is served. Switch models on, or add an allow rule.</div>'}</div>` : ''}
    <p class="field-hint" style="margin-top:14px !important">Hide rules always win. ${allowActive
      ? 'Only models an allow rule matches are served.'
      : 'Allow rules apply only in "Serve only allowed".'}
      Patterns also catch models a backend adds later; a model's switch in a backend's list adds or removes an exact-name rule for that backend.</p>`);
}

async function addRuleDialog() {
  const dlg = $('#dlg-rule');
  const form = $('form', dlg);
  form.reset();
  form.action.value = S.modelPolicy?.mode === 'allow' ? 'allow' : 'hide';
  form.scope.innerHTML = '<option value="">All backends</option>' +
    S.state.backends.map(b => `<option value="${esc(b.url)}">${esc(bkName(b.url))}</option>`).join('');
  const catalog = modelCatalog(S.state);
  form.oninput = () => {
    const p = form.pattern.value.trim();
    const scope = form.scope.value;
    const re = p ? globRe(p) : null;
    const hits = re ? catalog.filter(m => m.per.some(x => (!scope || x.b.url === scope) && re.test(m.name))) : [];
    $('[data-preview]', dlg).innerHTML = p
      ? `<b>${hits.length}</b> model${hits.length === 1 ? '' : 's'} match now${hits.length ? ': ' + hits.slice(0, 6).map(m => `<code>${esc(m.name)}</code>`).join(', ') + (hits.length > 6 ? ' …' : '') : ''}`
      : 'Type a pattern to see which models it matches.';
  };
  form.oninput();
  const fd = await ask(dlg);
  if (!fd) return;
  await act('POST', 'models/rules', {
    pattern: fd.get('pattern').trim(),
    action: fd.get('action'),
    backends: fd.get('scope') ? [fd.get('scope')] : [],
  }, 'Rule added');
}

async function setModelMode(mode) {
  const pol = S.modelPolicy;
  if (mode === 'allow' && !pol.rules.some(r => r.action === 'allow')) {
    const ok = await confirmDlg('Serve only allowed models?',
      'There are no allow rules yet, so <b>no model will be served</b> until you switch models on or add an allow rule. Hide rules keep applying.',
      'Switch mode');
    if (!ok) { render(); return; }
  }
  await act('PUT', 'models/mode', { mode },
    mode === 'allow' ? 'Now serving only allowed models' : 'Now serving all models except hidden');
}

// --- Usage: token totals by grouping, filters and period

/** Rows the chart draws before the rest fold into one `rest` bar; the table
 *  below stays the complete list. */
const US_BAR_ROWS = 10;
/** Which filter a row of this grouping sets when clicked (`day` sets none). */
const US_ROW_DIM = { user: 'user', userkey: 'user', model: 'model', backend: 'backend' };

/** `2025-12-01` as `Dec 1` for the bar labels and the range title; anything
 *  else comes back as it was. Parsed by hand so a date never shifts by a
 *  time zone. */
function usDayLabel(d) {
  const m = /^(\d{4})-(\d{2})-(\d{2})$/.exec(d || '');
  if (!m) return d || '';
  return new Date(+m[1], +m[2] - 1, +m[3]).toLocaleDateString('en-US', { month: 'short', day: 'numeric' });
}

/** The one request the Usage page needs: the shared Filters scope. A calendar
 *  period (or `24 h`) asks the ledger under its own name; a rolling preset or
 *  a custom interval resolves client-side to explicit millisecond ends — the
 *  ledger buckets by hour, and the summary title names the interval asked
 *  for. A torn custom state never reaches here: storage and the modal both
 *  fall back to the default window. */
function usagePath() {
  const u = S.us, f = S.filters;
  // Only `all` keeps a period name; every other window travels as explicit
  // millisecond ends, so week and month break at the browser's local Monday
  // and first of the month — the bounds the operator picked on.
  const span = f.win === 'all' ? null : scopeSpan();
  let p = span === null ? `usage?period=all&group=${u.group}`
    : `usage?period=custom&group=${u.group}&from=${span.from}&to=${span.to}`;
  // Day grouping split by day is the same answer twice, so the page never asks.
  if (u.split && u.group !== 'day') p += `&by=${u.split}`;
  // The same list shape the Overview sends: a `name\tkey-label` entry travels
  // encoded, and the server matches it against the row's user + key.
  const q = (name, sel) => !sel.length ? '' : `&${name}=${sel.map(v => v === FNONE ? '' : encodeURIComponent(v)).join(',')}`;
  return p + q('user', f.tenants) + q('model', f.models) + q('backend', f.backends);
}

const saveUsage = () => { try { localStorage.setItem('omq.us', JSON.stringify(S.us)); } catch { /* storage blocked */ } };

/** The summary panel's title: the live shared scope in words. */
const usTitle = () => filterBits().join(' · ');

/** The one explanation under the controls: where the shared periods start,
 *  and where a long tail of ids goes. */
function usHint() {
  const month = new Date().toLocaleDateString('en-US', { month: 'short' });
  return `Token totals survive restarts and updates. The period and the tenant, model and backend scope come from the top-bar <b>Filters</b>:`
    + ` <b>This month</b> counts from ${month} 1, 00:00; <b>This week</b> from Monday 00:00; figures are exact to the hour bucket.`
    + ` Churning tenant names beyond the caps fold into <b>other</b>. <b>Split by day</b>`
    + ` breaks the same figures down per local calendar day.`;
}

const usZero = { input: 0, cached: 0, output: 0, total: 0, requests: 0 };

/** One line of figures in the top-bar style: `cached` is a part of `In`, never
 *  extra, and says so on hover. */
const usSummary = t => `<div class="stats us-stats">
    <span class="stat">In <b>${fmtTok(t.input)}</b></span>
    <span class="stat" title="prompt tokens served from the KV cache — part of In">of which cached <b>${fmtTok(t.cached)}</b></span>
    <span class="stat">Out <b>${fmtTok(t.output)}</b></span>
    <span class="stat">Total <b>${fmtTok(t.total)}</b></span>
    <span class="stat">Requests <b>${fmtNum(t.requests)}</b></span>
  </div>`;

/** A row's click target: `data-us-dim` / `data-us-val` say which filter a click
 *  writes. A `tenant:key` row filters its tenant, the part before the colon. */
const usRowAttrs = (group, label) => {
  const dim = US_ROW_DIM[group];
  if (!dim) return '';
  return ` data-us-dim="${dim}" data-us-val="${esc(group === 'userkey' ? String(label).split(':')[0] : label)}"`;
};

/**
 * Stacked bars, drawn by hand (no chart library): one bar per row, split into
 * cached · new input · output. Every width is a share of the largest row, so
 * the bars compare with each other and not only within one row. Rows past the
 * first ten fold into a `rest` bar; hover names the three parts.
 */
/** The two charts share one legend: colour means the same thing in both. */
const US_LEGEND = `<div class="us-legend">
      <span><i class="us-cached"></i>cached (of In)</span>
      <span><i class="us-in"></i>new input</span>
      <span><i class="us-out"></i>output</span></div>`;

function usChart(rows) {
  const group = S.us.group;
  if (!rows.length) return '<div class="empty">No tokens in this period.</div>';
  const top = rows.slice(0, US_BAR_ROWS);
  const rest = rows.slice(US_BAR_ROWS).reduce((a, r) => ({
    input: a.input + r.input, cached: a.cached + r.cached, output: a.output + r.output, total: a.total + r.total,
  }), { ...usZero });
  const shown = rest.total ? top.concat([{ label: 'rest', ...rest, rest: true }]) : top;
  const peak = Math.max(...shown.map(r => r.total));   // the figure the panel leads with, printed in bold
  const max = Math.max(1, peak);
  const seg = (cls, v, name) => (v > 0 ? `<i class="${cls}" style="width:${(v / max * 100).toFixed(2)}%" title="${name} ${fmtTok(v)}"></i>` : '');
  const bar = r => {
    const fresh = Math.max(0, r.input - r.cached);
    const click = r.rest ? '' : usRowAttrs(group, r.label);
    const name = group === 'day' ? usDayLabel(r.label) : r.label;
    return `<div class="us-bar-row${click ? ' clickable' : ''}"${click} title="${esc(`${fmtTok(r.cached)} cached · ${fmtTok(fresh)} new input · ${fmtTok(r.output)} output`)}">
      <span class="mono us-name">${esc(name)}</span>
      <span class="us-bar">${seg('us-cached', r.cached, 'cached')}${seg('us-in', fresh, 'new input')}${seg('us-out', r.output, 'output')}</span>
      <span class="us-total">${r.total === peak ? `<b>${fmtTok(r.total)}</b>` : fmtTok(r.total)}</span></div>`;
  };
  return `${US_LEGEND}
    ${shown.map(bar).join('')}`;
}

/** A split chart draws at most this many entities per day, and this many days;
 *  past them the table below is the complete answer. */
const US_SPLIT_BARS = 5;
const US_SPLIT_DAYS = 31;
/** How many characters of a name fit in a bar's vertical label slot. */
const US_LABEL_CHARS = 9;
const usClip = s => (String(s).length > US_LABEL_CHARS ? `${String(s).slice(0, US_LABEL_CHARS - 1)}…` : String(s));

/**
 * The split chart: a group of bars per day, one bar per entity — the five
 * biggest of the period in rank order, then a pale `rest` bar for everyone
 * below them, so the drawn bars still add up to the day. Each bar is stacked
 * cached · new input · output like the plain chart's, every bar on one scale,
 * and every bar carries its entity's name: written under it on desktop, at its
 * left on a phone, where the same groups lie down as rows and each row prints
 * its day's total. One markup, one pass over the data — only the CSS changes
 * the direction.
 */
function usSplitChart(u) {
  const group = S.us.group;
  const days = (u.days || []).slice(-US_SPLIT_DAYS);
  const rows = u.rows || [];
  if (!days.length) return '<div class="empty">No tokens in this period.</div>';
  // Rank the entities by what they spent over the period; that order is the
  // bar order in every group, which is what makes the labels readable.
  const spent = new Map();
  for (const r of rows) spent.set(r.label, (spent.get(r.label) || 0) + r.total);
  const top = new Set([...spent]
    .sort((a, b) => b[1] - a[1] || (a[0] < b[0] ? -1 : 1))
    .slice(0, US_SPLIT_BARS)
    .map(x => x[0]));
  const byDay = new Map();          // day -> (entity -> row)
  for (const r of rows) {
    if (!byDay.has(r.sub)) byDay.set(r.sub, new Map());
    byDay.get(r.sub).set(r.label, r);
  }
  // Everyone below the five biggest becomes one pale bar.
  const fold = (a, r) => ({
    label: 'rest', rest: true,
    input: a.input + r.input, cached: a.cached + r.cached,
    output: a.output + r.output, total: a.total + r.total, requests: a.requests + r.requests,
  });
  const groups = days.map(d => {
    const per = byDay.get(d.label) || new Map();
    const parts = [...top].map(l => per.get(l)).filter(Boolean);
    const rest = [...per.values()].filter(r => !top.has(r.label));
    const pale = rest.reduce(fold, { ...usZero, label: 'rest', rest: true });
    // When the answer is the biggest pairs only, the day's own total says how
    // much the row list left out; it rides on the rest bar, so the drawn bars
    // still add up to the day.
    const drawn = parts.reduce((a, p) => a + p.total, 0) + pale.total;
    const leftOut = Math.max(0, (d.total || 0) - drawn);
    if (rest.length || leftOut) {
      pale.total += leftOut;
      parts.push(pale);
    }
    return { day: d, parts };
  });
  // One scale for the whole chart, taken from the bars actually drawn: the
  // tallest of them is the axis top, so no bar can outrun the plot.
  const peak = Math.max(1, ...groups.flatMap(g => g.parts.map(p => p.total)));
  const seg = (cls, v, name) => (v > 0
    ? `<i class="${cls}" style="--v:${Math.round(v)}" title="${name} ${fmtTok(v)}"></i>` : '');
  const bar = (p, day) => {
    const fresh = Math.max(0, p.input - p.cached);
    const click = p.rest ? '' : usRowAttrs(group, p.label);
    return `<span class="us-barrow"><i class="us-collab" title="${esc(p.label)}">${esc(p.label)}</i
      ><span class="us-sbar${p.rest ? ' rest' : ''}${click ? ' clickable' : ''}"${click}
        style="--t:${(p.total / peak).toFixed(4)}"
        title="${esc(`${p.label} · ${day} · ${fmtTok(p.total)} total`)}">${seg('us-cached', p.cached, 'cached')}${seg('us-in', fresh, 'new input')}${seg('us-out', p.output, 'output')}</span></span>`;
  };
  const blocks = groups.map(({ day, parts }) => `<div class="us-day">
        <span class="us-daylab">${esc(usDayLabel(day.label))}</span>
        <div class="us-bars">${parts.map(p => bar(p, usDayLabel(day.label))).join('')}</div>
        <span class="us-daytot">${fmtTok(day.total)}</span></div>`).join('');
  // Under the columns each bar is named below itself, the day below that; the
  // phone rows already name every bar in its row, so this axis is for columns.
  const labs = groups.map(({ parts }) => `<div class="us-grplab">${parts.map(p =>
    `<i title="${esc(p.label)}">${esc(usClip(p.label))}</i>`).join('')}</div>`).join('');
  const dayLabs = `<div class="us-daylab-row">${groups.map(({ day }) =>
    `<span>${esc(usDayLabel(day.label))}</span>`).join('')}</div>`;
  return `${US_LEGEND}
    <div class="us-split">
      <div class="us-y"><span>${fmtTok(peak)}</span><span>${fmtTok(Math.round(peak / 2))}</span><span>0</span></div>
      <div class="us-plot-scroll"><div class="us-plot">
        <div class="us-cols">${blocks}</div>
        <div class="us-labs">${labs}</div>
        ${dayLabs}
      </div></div>
    </div>
    <p class="us-note">One labelled bar per ${US_GROUP_LABEL[group].what} per day: the ${US_SPLIT_BARS} biggest
      of the period, plus a pale <b>rest</b> bar for everyone below them, so each day still adds up. Every bar
      shares one scale; hover names the entity, the day and the three parts, and a bar filters that entity.</p>`;
}

/** The table: the same numbers as the chart, for every row, in the order the
 *  server sorted them (biggest first, day rows by date, split rows by day). */
function usTable(rows) {
  const group = S.us.group;
  const split = S.us.split === 'day' && group !== 'day';
  if (!rows.length) return '<div class="empty">No tokens in this period.</div>';
  const head = US_GROUP_LABEL[group];
  const body = rows.map(r => `<tr${usRowAttrs(group, r.label)} class="${US_ROW_DIM[group] ? 'clickable' : ''}">
      <td><span class="mono">${esc(r.label)}</span>${group === 'user' && r.label === 'none' ? ' <span class="dim">(keyless)</span>' : ''}</td>
      ${split ? `<td><span class="mono">${esc(usDayLabel(r.sub))}</span></td>` : ''}
      <td class="num">${fmtTok(r.input)}</td>
      <td class="num dim">${fmtTok(r.cached)}</td>
      <td class="num">${fmtTok(r.output)}</td>
      <td class="num">${fmtTok(r.total)}</td>
      <td class="num">${fmtNum(r.requests)}</td></tr>`).join('');
  return `<table class="table table-striped"><tr><th>${esc(head.head)}</th>${split ? '<th>Day</th>' : ''}<th class="num">In</th>
      <th class="num" title="served from KV cache, part of In">Cached</th><th class="num">Out</th>
      <th class="num">Total</th><th class="num">Requests</th></tr>${body}</table>`;
}

/** One honest line when the split list is the biggest rows, not all of them. */
const usTrunc = u => (u.rows_total > u.rows.length
  ? `<p class="us-note">biggest ${fmtNum(u.rows.length)} of ${fmtNum(u.rows_total)} rows — everything else counts in the figures above.</p>`
  : '');

/** Which shared list a clicked usage dimension writes into. */
const US_PICK_LIST = { user: 'tenants', model: 'models', backend: 'backends' };

/** A row or a bar clicked: the matching shared list narrows to that one
 *  value, so the whole dashboard follows what the chart just showed. */
function usPick(el) {
  const list = US_PICK_LIST[el?.dataset.usDim];
  if (!list) return;
  S.filters[list] = el.dataset.usVal ? [el.dataset.usVal] : [];
  saveFilters();
  poll();
}

/** The Usage page: controls mirror the operator's choice, the panels mirror the
 *  last payload — one change, one request, and the numbers follow. */
function renderUsage() {
  const u = S.usage;
  const group = S.us.group;
  const split = S.us.split === 'day' && group !== 'day';
  const head = US_GROUP_LABEL[group];
  // Mirror the stored choice onto the static controls; assigning `checked` /
  // `value` only when it differs keeps a focused control alone.
  $$('#us-group input').forEach(r => { if (r.checked !== (r.value === group)) r.checked = r.value === group; });
  // Splitting the day grouping by day adds nothing, so the control is not shown.
  $('#us-split').hidden = group === 'day';
  $('#us-split-lab').hidden = group === 'day';
  $$('#us-split input').forEach(r => { if (r.checked !== (r.value === S.us.split)) r.checked = r.value === S.us.split; });
  // The scope chip mirrors the Logs page: the live scope in words, and it
  // opens the dialog the scope comes from.
  const bits = scopeBits();
  setHTML($('#us-chips'), bits.length
    ? `<span class="chip on us-chip" title="Filters — click to change">${esc(bits.join(' · '))}</span>`
    : '');
  setHTML($('#us-hint'), usHint());
  setHTML($('#us-sum-h'), esc(usTitle()));
  // A split chart draws the newest days only, so its title names what it drew.
  const drawn = split ? (u?.days || []).slice(-US_SPLIT_DAYS) : [];
  const win = drawn.length > 1 && (u?.days || []).length > US_SPLIT_DAYS
    ? ` — ${usDayLabel(drawn[0].label)} – ${usDayLabel(drawn[drawn.length - 1].label)}` : '';
  setHTML($('#us-chart-h'), esc(split ? `Tokens per ${head.what} per day${win}` : `Tokens by ${head.what}`));
  setHTML($('#us-table-h'), esc(split ? `${head.panel} × day` : head.panel));
  setHTML($('#us-summary'), usSummary(u?.totals || usZero)
    // Ranges reaching folded days count those days whole — the ledger holds
    // no finer rows for them. Say so instead of pretending minute precision.
    + (u?.day_partial
      ? `<p class="us-note">rows older than the hourly ledger exist only as whole days: the boundary days of this range are counted whole.</p>`
      : ''));
  const wait = '<div class="empty">Loading…</div>';
  setHTML($('#us-chart'), u ? (split ? usSplitChart(u) : usChart(u.rows)) : wait);
  setHTML($('#us-table'), u ? usTable(u.rows) + usTrunc(u) : wait);
}

// --- Logs

function infoClass(info) {
  if (/^2\d\d/.test(info) || /^ok\b/.test(info)) return 'st-ok';
  if (/^[45]\d\d/.test(info) || /drop|fail|error|timeout/i.test(info)) return 'st-bad';
  if (/queued|wait/i.test(info)) return 'st-warn';
  return '';
}

/** Bytes as 512 B, 12.3 KB, 4.1 MB. */
function fmtBytes(n) {
  if (n < 1024) return `${n} B`;
  const units = ['KB', 'MB', 'GB'];
  let v = n / 1024, i = 0;
  while (v >= 1024 && i < units.length - 1) { v /= 1024; i++; }
  return `${v < 10 ? v.toFixed(1) : Math.round(v)} ${units[i]}`;
}

/** Log info with its byte counts (`resp=12345B`, `body=0B`, `(123 B waiting)`) made readable. */
const fmtInfo = info => info
  .replace(/\b(resp|body)=(\d+)B\b/g, (_, k, n) => `${k === 'resp' ? 'response' : 'body'} ${fmtBytes(+n)}`)
  .replace(/\((\d+) B waiting\)/, (_, n) => `(${fmtBytes(+n)} waiting)`);

/** One round: the IN and OUT log events that share a rid, or a standalone
 *  event (CTL, refused-before-dispatch OUT). Newest first, as `logs` is. */
function logRounds(logs) {
  const byRid = new Map();
  const rounds = [];
  for (const l of logs) {
    const slot = l.rid && byRid.get(l.rid);
    if (slot && !slot[l.dir === 'IN' ? 'in' : 'out'] && l.dir !== 'CTL') {
      slot[l.dir === 'IN' ? 'in' : 'out'] = l;
      continue;
    }
    const r = { in: l.dir === 'IN' ? l : null, out: l.dir === 'OUT' ? l : null, ctl: l.dir === 'CTL' ? l : null, solo: null };
    if (r.ctl || !l.rid) { r.solo = l; r.in = r.out = null; }
    if (l.rid && !r.ctl) byRid.set(l.rid, r);
    rounds.push(r);
  }
  return rounds;
}

/** The compact IN segment text: `POST /v1/chat/completions · 677 KB`. */
function inSeg(info) {
  const m = /^(\S+) (\S+) body=(\d+)B$/.exec(info);
  return m ? `${m[1]} ${m[2]} · ${fmtBytes(+m[3])}` : info;
}

/** The compact OUT segment text: `200 · 12.3 KB` (else the info note). */
function outSeg(info) {
  const m = /^\S+ \S+ -> (\d{3}) resp=(\d+)B$/.exec(info);
  return m ? `${m[1]} · ${fmtBytes(+m[2])}` : info;
}

function roundSegs(r) {
  if (r.ctl) return `<span class="rl ctl"><span class="ar">◆</span>${esc(fmtInfo(r.ctl.info))}</span>`;
  const segs = [];
  if (r.solo) return `<span class="rl ${r.solo.dir === 'IN' ? 'in' : 'out'}"><span class="ar">${r.solo.dir === 'IN' ? '→' : '←'}</span>${esc((r.solo.dir === 'IN' ? inSeg : outSeg)(r.solo.info))}</span>`;
  if (r.in) segs.push(`<span class="rl in"><span class="ar">→</span>${esc(inSeg(r.in.info))}</span>`);
  if (r.out) {
    // Red only on a failed status — never on a byte count that happens to
    // start with 4xx/5xx digits.
    const st = /-> (\d{3})/.exec(r.out.info);
    const bad = st ? +st[1] >= 400 : /\b[45]\d\d\b|drop|fail|error|timeout|refus/i.test(r.out.info);
    segs.push(`<span class="rl out${bad ? ' err' : ''}"><span class="ar">←</span>${esc(outSeg(r.out.info))}</span>`);
  }
  if (r.in && !r.out) segs.push('<span class="rl out wait"><span class="ar">←</span>awaiting response</span>');
  // One chip for the round: the text was switched off, not lost.
  if (r.in?.redacted || r.out?.redacted || r.solo?.redacted)
    segs.push(REDACT_BADGE);
  return segs.join(' ');
}

// --- Security-audit flags (see src/audit.rs) ------------------------------
// A flag is {kind, src, by, prob?, category?, detail?, excerpt?, bad}. Badges
// are worst-first: a confirmed kind (red) always precedes its watch twin
// (amber), and within a severity kinds keep a fixed order so a row's point
// survives the truncation a phone applies.
const FLAG_ORDER = ['injection', 'exfil', 'privesc', 'recon', 'harm'];
const flagRank = f => (f.bad ? 0 : 10) + FLAG_ORDER.indexOf(f.kind ?? 'harm');
const flagTitle = f => [
  `${f.src} · ${f.kind}`,
  `${f.by}${f.category ? `: ${f.category}` : ''}${f.detail ? ` — ${f.detail}` : ''}`,
  f.prob != null ? `confidence ${Math.round(f.prob * 100)}%` : 'rule hit',
  f.bad ? 'confirmed' : 'watch',
].filter(Boolean).join(' · ');
const flagBadges = flags => (flags || []).map(f =>
  `<span class="Label ${f.bad ? 'Label--danger' : 'Label--attention'}" title="${esc(flagTitle(f))}">${ico('flag')} ${esc(f.kind)}</span>`).join(' ');
/** Dedupe by (kind, severity) and sort worst-first — the view of many turns'
 *  flags a conversation row or an Activity header needs. */
const mergeFlags = list => {
  const seen = new Set();
  const out = [];
  for (const f of list || []) {
    const k = `${f.kind}!${f.bad ? 1 : 0}`;
    if (!seen.has(k)) { seen.add(k); out.push(f); }
  }
  out.sort((a, b) => flagRank(a) - flagRank(b));
  return out;
};
const roundFlags = r => mergeFlags([
  ...(r.in?.flags || []), ...(r.out?.flags || []), ...(r.solo?.flags || [])]);
// Flagged-only view of the log (segment in the Logs toolbar).
let logFlagOnly = false;

function logTable(rounds) {
  if (!rounds.length) return '<div class="empty">No matching log events</div>';
  const off = captureOff();
  const ev = r => r.in || r.out || r.solo;
  return `<table class="table table-striped logs">
    <tr><th>Time</th><th>Tenant</th><th>Model</th><th>Backend</th><th>Round</th></tr>
    ${rounds.map(r => { const e = ev(r); const rid = r.in?.rid ?? r.out?.rid;
      // A journal-restored row opens through the conversation log, and the
      // server's has_content says whether the log can still resolve it: only a
      // row whose own request id the log can find is clickable, so a request
      // whose conversation rotated out of the chain is inert history, never a
      // click that 404s. A journalled row with no rid is information either way
      // (seq addresses the live ring, which this window no longer holds).
      const dead = !!e.hist && !e.has_content;
      const open = dead ? '' : rid ? `data-action="log-round" data-rid="${rid}"`
        : `data-action="log-detail" data-seq="${e.seq}"`;
      const inert = dead || (e.hist && !rid);
      return `<tr class="${inert ? '' : 'clickable'}" ${open}${dead ? ` title="${deadWhy()}"` : ''}>
      <td class="time">${fmtTime(e.at_ms)}</td>
      <td class="mono">${esc(e.user)}</td>
      <td class="trunc ${e.model ? '' : 'none'}">${esc(e.model ?? '—')}</td>
      <td class="dim ${e.backend ? '' : 'none'}">${e.backend ? bkCell(e.backend) : '—'}</td>
      <td class="round"><div class="rline">${roundSegs(r)}${roundFlags(r).length ? ' ' + flagBadges(roundFlags(r)) : ''}${off && rid ? NOCAP_BADGE : ''}</div></td></tr>`; }).join('')}
    </table>`;
}

// The other view of the same ring: one row per conversation. A chat session
// makes twenty calls, and twenty rows that each repeat part of the previous one
// hide that; a control action and traffic with no session belong to no
// conversation, so they stand alone in both views.
const storedLogGroup = () => {
  try { return localStorage.getItem('omq.logGroup') === 'request' ? 'request' : 'session'; } catch { return 'session'; }
};

const listSome = set => {
  const v = [...set];
  return v.length ? esc(v[0]) + (v.length > 1 ? ` +${v.length - 1}` : '') : null;
};

/** Rounds grouped into conversations: same tenant + session tag is one row. */
function logConvs(rounds) {
  const items = [];
  const byKey = new Map();
  const num = (re, s) => { const m = re.exec(s || ''); return m ? +m[1] : 0; };
  for (const r of rounds) {
    const e = r.in || r.out || r.solo;
    if (r.ctl || !e.session) { items.push({ kind: 'solo', at: e.at_ms, r }); continue; }
    const key = `${e.user}#${e.session}`;
    let g = byKey.get(key);
    if (!g) {
      g = { kind: 'conv', key, user: e.user, session: e.session, label: e.session_label || null,
        models: new Set(), backends: new Set(), reqs: 0, inBytes: 0, outBytes: 0, errors: 0,
        first: e.at_ms, at: e.at_ms, rid: e.rid ?? null, lastStatus: null, lastOutcome: null,
        statusAt: 0, redacted: false, waiting: false, cmp: 0, flagList: [],
        // Whether the row may be clicked at all: a live row always opens (its
        // text may be missing, the conversation is there), a journalled one only
        // when the log can still resolve it.
        open: !e.hist || !!e.has_content };
      byKey.set(key, g);
      items.push(g);
    }
    if (!e.hist || e.has_content) g.open = true;
    g.first = Math.min(g.first, e.at_ms);
    // The newest event names the row: a renamed conversation reads as it is
    // now, the way the Activity panel names it.
    if (e.at_ms >= g.at) {
      g.at = e.at_ms;
      if (e.rid != null) g.rid = e.rid;
      if (e.session_label) g.label = e.session_label;
    }
    if (e.model) g.models.add(e.model);
    if (e.backend) g.backends.add(e.backend);
    if (e.redacted) g.redacted = true;
    if (e.flags) g.flagList.push(...e.flags);
    if (r.in) { g.reqs++; g.inBytes += num(/body=(\d+)B/, r.in.info); if (/· compaction/.test(r.in.info || '')) g.cmp++; }
    else if (r.out?.hist || r.solo?.hist) {
      // A restored round is a whole request. It carries no HTTP code — the
      // journalled outcome (ok, timeout, backend_error…) stands in, so the
      // arrow never reads `…`; a failed outcome tints the row.
      // Refused-before-dispatch records ride `solo` (they never got an rid).
      g.reqs++;
      const h = r.out || r.solo;
      if (h.at_ms >= g.statusAt) {
        g.lastOutcome = h.info; g.statusAt = h.at_ms;
        if (/error|timeout|drop|fail|refus|gone/i.test(h.info)) g.errors++;
      }
    }
    if (r.out) {
      g.outBytes += num(/resp=(\d+)B/, r.out.info);
      const st = num(/-> (\d{3})/, r.out.info);
      if (st && r.out.at_ms >= g.statusAt) { g.lastStatus = st; g.statusAt = r.out.at_ms; if (st >= 400) g.errors++; }
    }
    if (r.in && !r.out) g.waiting = true;
  }
  for (const it of items) if (it.kind === 'conv') it.flags = mergeFlags(it.flagList);
  items.sort((a, b) => b.at - a.at);
  return items;
}

/** The Activity cell: what the session sent and got, plus what it is doing. */
function convSegs(g) {
  // A restored round carries no byte size — a zero on a history row would
  // read as an empty request, so the byte segments drop when there is none.
  const inPart = `${g.reqs} req` + (g.inBytes ? ` \u00b7 ${fmtBytes(g.inBytes)}` : '');
  const outPart = (g.lastStatus ?? g.lastOutcome ?? '…') + (g.outBytes ? ` \u00b7 ${fmtBytes(g.outBytes)}` : '');
  return `<span class="rl in"><span class="ar">\u2192</span>${inPart}</span>`
    + ` <span class="rl out${g.errors ? ' err' : ''}"><span class="ar">\u2190</span>${outPart}</span>`
    + (g.flags && g.flags.length ? ` ${flagBadges(g.flags)}` : '')
    + (g.waiting ? ' <span class="badge q">waiting</span>' : '')
    + (g.cmp ? ` <span class="badge cmp" title="${g.cmp} summarization request${g.cmp > 1 ? 's' : ''} in this conversation">${ico('download')} ${g.cmp}</span>` : '')
    + (g.errors ? ` <span class="Label Label--danger">${g.errors} failed</span>` : '')
    + (g.redacted ? ' ' + REDACT_BADGE : '')
    + (captureOff() ? ' ' + NOCAP_BADGE : '');
}

/** A session as the client named it (`#cache-warmup`), else the tag the store
 *  keys on — the label is what makes one row per conversation recognisable. */
const sessTag = g => `<span class="sess" title="session tag ${esc(g.session)} — this is what the log keys on">#${esc(g.label || g.session)}</span>`;

/** ` +1d` when `to` falls on a later calendar day than `from` — a time of day
 *  alone would read as earlier than the start across midnight. */
const dayShift = (from, to) => {
  const day = ms => { const d = new Date(ms); d.setHours(0, 0, 0, 0); return d.getTime(); };
  const n = Math.round((day(to) - day(from)) / 86400000);
  return n > 0 ? `<span class="dim"> +${n}d</span>` : '';
};

function convTable(rounds) {
  const items = logConvs(rounds);
  if (!items.length) return '<div class="empty">No matching log events</div>';
  const rows = items.map(it => {
    if (it.kind === 'solo') {
      const e = it.r.in || it.r.out || it.r.solo;
      return `<tr class="clickable" data-action="log-detail" data-seq="${e.seq}">
        <td class="time">${fmtTime(e.at_ms)}</td>
        <td class="time">${it.r.in && !it.r.out ? '\u2014' : fmtTime(e.at_ms)}</td>
        <td><span class="mono">${esc(e.user)}</span> <span class="dim">\u00b7 no session</span></td>
        <td class="trunc none">\u2014</td><td class="dim none">\u2014</td>
        <td class="round"><div class="rline">${roundSegs(it.r)}${roundFlags(it.r).length ? ' ' + flagBadges(roundFlags(it.r)) : ''}</div></td></tr>`;
    }
    const g = it, model = listSome(g.models), bk = listSome(g.backends);
    const span = `${esc(g.user)} \u00b7 ${fmtTime(g.first)} \u2192 ${fmtTime(g.at)} \u00b7 ${g.reqs} requests`;
    return `<tr class="${g.open ? 'clickable' : ''}" ${g.open
        ? `data-action="conv-open" data-session="${esc(g.session)}" data-user="${esc(g.user)}"${g.rid != null ? ` data-rid="${g.rid}"` : ''} title="${esc(span)}"`
        : `title="${deadWhy()}"`}>
      <td class="time" title="${fmtDate(g.first)} ${fmtTime(g.first)}">${fmtTime(g.first)}</td>
      <td class="time" title="${fmtDate(g.at)} ${fmtTime(g.at)}">${g.waiting && g.at === g.first ? '\u2014' : fmtTime(g.at) + dayShift(g.first, g.at)}</td>
      <td><span class="mono">${esc(g.user)}</span>${sessTag(g)}</td>
      <td class="trunc ${model ? '' : 'none'}">${model ?? '—'}</td>
      <td class="dim ${bk ? '' : 'none'}">${bk ?? '—'}</td>
      <td class="round"><div class="rline">${convSegs(g)}</div></td></tr>`;
  }).join('');
  return `<table class="table table-striped logs conv">
    <tr><th>Start time</th><th>End time</th><th>Conversation</th><th>Model</th><th>Backend</th><th>Activity</th></tr>${rows}</table>`;
}

// When the log file could not be opened at boot nothing is captured, so a row
// has no conversation to open. The list still shows the requests (they come
// from the live ring buffer), and saying so beats a bare “no such conversation”.
const NOCAP_BADGE = '<span class="badge warn" title="body capture is off — no conversation is stored for this request">not captured</span>';
const captureOff = () => S.capture && S.capture.log === false;

/** Why a history row will not open. Three causes, three different fixes: a row
 *  greyed while capture is off, or while the index is still filling after a
 *  start, has NOT aged out, and telling the operator to raise retention in
 *  either case sends them turning a knob that was never the problem. */
function deadWhy() {
  if (captureOff()) return 'request capture is off — there is no conversation log to open';
  if (S.logsMeta && S.logsMeta.indexing)
    return 'the log is still being indexed since the last start — try again in a moment';
  return 'this conversation has aged out of the log files — the row is all that is left';
}

function renderLogs() {
  const q = $('#log-filter').value.trim().toLowerCase();
  const dir = $('#log-dir').value;
  // The flag count is over everything the filter would otherwise show: it is
  // the nav badge and the segment's number, and it must not vanish when the
  // Flagged segment itself is what filters the rows.
  const all = logRounds(S.logs);
  const flagged = all.reduce((n, r) => n + (roundFlags(r).length ? 1 : 0), 0);
  segCount('#log-flag', 1, flagged);
  $('#nav-logs').textContent = flagged || '';
  const rounds = all.filter(r =>
    // The same scope the top-bar Filters button owns: tenant, model, backend.
    // The time window is NOT re-filtered here — it was the `since` of this
    // list's own request, so the server's window is the single truth. (The
    // old client-side cut over a count-capped list is what let one chatty
    // conversation look like the whole window.)
    logScoped(r) &&
    (dir === '' || (dir === 'awaiting' ? r.in && !r.out : r.ctl)) &&
    (!q || [r.in?.user, r.in?.model, r.in?.backend, r.in?.session, r.in?.session_label, r.out?.user, r.out?.model,
      r.out?.backend, r.out?.session, r.out?.session_label,
      r.in?.info, r.out?.info, r.solo?.user, r.solo?.model, r.solo?.backend, r.solo?.session, r.solo?.info]
      .some(v => v && String(v).toLowerCase().includes(q))) &&
    (!logFlagOnly || roundFlags(r).length));
  // The scope prints where it bites: an Overview panel visibly shrinks, a log
  // list just stops showing rows, so say what is holding them back.
  const chip = $('#log-scope');
  const bits = scopeBits();
  chip.hidden = !bits.length;
  chip.textContent = bits.join(' · ');
  // Priority alone leaves this list untouched, so it neither fills the chip nor
  // explains an empty one: only the axes that bite get said out loud.
  const warn = captureOff()
    ? `<div class="capnote">Body capture is <b>off</b> — these requests are listed from memory, but their conversations are not written to disk, so a row has nothing to open. Set a writable <b>Request log path</b> in Settings and restart to capture them${S.capture.path ? ` (current path: <code>${esc(S.capture.path)}</code>)` : ''}.</div>`
    : '';
  const empty = bits.length && !rounds.length && all.length
    ? `<div class="empty">No row matches the filters (${esc(bits.join(' · '))}) — open Filters to widen them.</div>`
    : (S.logGroup === 'request' ? logTable(rounds) : convTable(rounds));
  // The only reach note a complete list may carry: the window asks for more
  // than the log chain can still answer. What is listed is everything on disk;
  // retention is the only limit, and this says so.
  // An event-count note must never appear again — the list is the window.
  const meta = S.logsMeta;
  const chainShort = meta && all.length && meta.chain_start_ms != null
    && meta.chain_start_ms > scopeSpan().from
    ? `<div class="capnote">The window asks for ${winLabel(S.filters.win)}; the log reaches back to `
      + `${fmtTime(meta.chain_start_ms)} — that is everything still on disk. Anything the log can no longer `
      + `open is dimmed and says why. `
      + `Retention is the only limit: raise <code>request_log_max_total_bytes</code> (or `
      + `<code>request_log_max_days</code>) to keep more.</div>`
    : '';
  const indexingNote = meta && meta.indexing
    ? '<p class="hint">indexing the log…</p>' : '';
  // The one case where the window is NOT all there: the hard safety bound on a
  // single answer stopped short. It should never be reached (retention runs out
  // long before 200 000 events in one window), so when it does, it says so
  // instead of letting rows vanish quietly.
  const cutShort = meta && meta.truncated
    ? '<div class="capnote">This window holds more events than one answer carries — the oldest are '
      + 'left out. Narrow the window or keep fewer hours.</div>'
    : '';
  setHTML($('#logs'), warn + chainShort + cutShort + indexingNote + empty);
}

// --- Conversation viewer
//
// Full-screen dialog over one conversation. Every turn is a block on one
// timeline carrying the timestamps the proxy measured (queue, dispatch, first
// token, end), the quiet stretch between two turns is named by the tools that
// ran in it, and download, reload and request navigation
// (⏮ ‹ › ⏭) work over the whole conversation instead of one request round.
// The index arrives without body text — a conversation resends its whole
// history every turn, so sending text with it would refetch hundreds of
// kilobytes per navigation step — and text is fetched per expanded turn.

const storedLv = () => {
  try {
    const v = JSON.parse(localStorage.getItem('omq.lv') || '{}');
    // A stored `fmt` key from the Raw/Formatted toggle is ignored, not fatal.
    return { rail: !!v.rail, inc: v.inc !== false, railW: lvRailClamp(v.railW), auto: !!v.auto };
  } catch { /* storage blocked */ }
  return { rail: false, inc: true, railW: LV_RAIL_DEF, auto: false };
};
const saveLv = () => { try { localStorage.setItem('omq.lv', JSON.stringify(S.lv)); } catch { /* storage blocked */ } };
/* The jump tree is a side column you may want wide (tool names, message text) or
   narrow (a glance beside the log), so its width is yours and remembered. The
   dialog is full-viewport, so the ceiling keeps a strip of log readable. */
const LV_RAIL_DEF = 292, LV_RAIL_MIN = 200;
const lvRailMax = () => Math.max(LV_RAIL_MIN + 80, Math.round(window.innerWidth * 0.62));
const lvRailClamp = w => {
  const n = Math.round(+w);
  return Number.isFinite(n) && n >= LV_RAIL_MIN && n <= 900 ? Math.min(n, lvRailMax()) : 0;
};
// What is stored is what a previous session wrote: a value that is not a sane
// width falls back to the default instead of poisoning the CSS variable.
const lvRailW = () => lvRailClamp(S.lv && S.lv.railW) || LV_RAIL_DEF;
function lvApplyRail() {
  const shell = $('#dlg-log .lv-shell');
  if (shell) shell.style.setProperty('--lv-w', lvRailW() + 'px');
  const grip = $('#lv-grip');
  if (grip) {
    grip.hidden = !(S.lv.rail && !isPhone());
    grip.setAttribute('aria-valuenow', String(lvRailW()));
    grip.setAttribute('aria-valuetext', `${lvRailW()} pixels wide`);
  }
}
function lvSetRail(w) {
  const next = lvRailClamp(w);
  if (!next || next === lvRailW()) return false;
  S.lv.railW = next;
  lvApplyRail();
  return true;
}
S.lv = storedLv();

/** Viewer state. `open` is the one fold for a request: the tree caret and the
 *  turn header fold the same block, in either direction. `closedRuns` holds the
 *  run ordinals folded shut; whether a request shows only its increment or the
 *  whole re-sent prompt is the one global `S.lv.inc` switch, not per-request. */
const LV = { conv: null, rid: null, open: new Set(), closedRuns: new Set(), focusMsg: null, content: new Map(),
  loading: new Map(), msgFold: new Map() };
let lvToken = 0;

const tryJson = s => { try { return JSON.parse(s); } catch { return undefined; } };

const lvTurns = () => (LV.conv && LV.conv.turns) || [];
const lvIdxOf = rid => lvTurns().findIndex(t => t.rid === rid);
/** How many messages a turn's request carried (0 when the capture was cut
 *  before them — then the viewer cannot tell which messages are new). */
const lvMsgCount = t => (t && t.msgs ? t.msgs.length : 0);

/** How many of turn i's messages an earlier request already sent — the prefix a
 *  turn does not repeat in its body. 0 when there is nothing comparable: the
 *  first turn, or a request whose message count did not grow. */
function lvHidden(i) {
  const turns = lvTurns();
  const prev = i > 0 ? lvMsgCount(turns[i - 1]) : 0;
  return prev > 0 && prev < lvMsgCount(turns[i]) ? prev : 0;
}

/** --- The log's address ---------------------------------------------------
 *
 * While a log is open the address bar names it, so sharing a log is copying the
 * URL — there is no copy button and no clipboard code. `#<page>?rid=<focus>&conv=<key>`
 * for a request's conversation, `#<page>?seq=<seq>` for a control event, where
 * `<page>` is the page showing underneath: a log opened from the Overview is
 * addressed as `#overview?rid=…`, and the page stays the Overview while it is on
 * screen — naming the log is a replaceState, never a jump, so the viewer no
 * longer pulls the page out from under itself. A link pasted into a fresh tab
 * lands on the page it names. A step rewrites the address with replaceState, so
 * Back leaves the viewer instead of walking every request, and closing restores
 * the plain page address — a bar copied after the close cannot name a log that
 * is no longer on screen. A pasted link is read in priority order rid -> conv ->
 * seq, each form falling through when the server cannot resolve it (a
 * conversation whose key aged out may still hold the request the link names,
 * and the other way round). */
let deepPending = null, deepSeen = null, deepBusy = false;
const deepArgs = () => {
  const h = location.hash.slice(1);
  const m = /^[^?]+\?(.*)$/.exec(h);
  if (!m) return null;
  const q = new URLSearchParams(m[1]);
  const out = {};
  for (const k of ['rid', 'conv', 'seq']) if (q.get(k)) out[k] = q.get(k);
  return Object.keys(out).length ? out : null;
};
/** Write the open log into the address bar. replaceState, so stepping through a
 *  conversation never stacks a history entry per request. Only while the viewer
 *  is actually on screen: a scroll-spy or a late prefetch landing after the
 *  close must not resurrect the link the close just cleared. */
const lvHashWrite = () => {
  if (!LV.conv || !$('#dlg-log').open) return;
  const ctl = String(LV.conv.key || '').startsWith('ctl:');
  const key = LV.conv.key && !ctl ? `&conv=${encodeURIComponent(LV.conv.key)}` : '';
  const h = `#${S.page}?${ctl ? 'seq' : 'rid'}=${LV.rid ?? ''}${key}`;
  deepSeen = h;              // our own write is not a link to follow
  history.replaceState(null, '', h);
};
const lvHashClear = () => {
  deepSeen = null;
  deepPending = null;
  // Any page can carry an open log's address now, so an address with a query is
  // the viewer's own write and is taken back on the close.
  // Replace, never assign: an assigned page address is a history ENTRY, and Back
  // would land on the deep link we just cleared and reopen the viewer the
  // operator closed. Same reason the open itself uses replaceState.
  if (location.hash.includes('?')) history.replaceState(null, '', `#${S.page}`);
};
/** Open what the address names: rid -> conv -> seq, each form falling through
 *  when the server cannot resolve it. openConv reports its own success. If
 *  nothing opens, the LAST error is rethrown: a log that is not there and a log
 *  the server could not read are different news, and the caller must not report
 *  the first when it hit the second. */
async function openDeep(p) {
  let last = null;
  const tries = [
    p.rid && (() => openConv({ rid: +p.rid }, { silent: true })),
    p.conv && (() => openConv({ key: p.conv }, { silent: true })),
    p.seq && (() => openSeq(+p.seq, { silent: true })),
  ].filter(Boolean);
  for (const t of tries) {
    try { if (await t()) return true; }
    catch (e) { last = e; }
  }
  if (last) throw last;
  return false;
}
/** Called at the end of every poll: an address that names a log opens once, and
 *  once per address — a link already on screen is not reopened by the next poll. */
async function maybeOpenDeepLink() {
  const p = deepPending;
  if (!p || deepBusy) return;
  deepPending = null;
  const h = location.hash;
  if (h === deepSeen) return;
  deepBusy = true;
  try {
    if (await openDeep(p)) deepSeen = h;
    else toast('that log is not in the chain any more — it aged out of the log files', false);
  } catch (e) {
    // The address named something the log could not resolve (404: gone, kept by
    // a shorter chain than the window) — say that. Anything else is the log
    // being unreadable, and pretending it aged out would send the operator
    // hunting for a retention knob that was never the problem.
    const gone = e && (e.status === 404
      || /aged out|not in the chain|no (such )?conversation|no log for/i.test(String(e && e.message)));
    toast(gone ? 'that log is not in the chain any more — it aged out of the log files'
      : `that log would not open: ${(e && e.message) || 'unknown error'}`, false);
  } finally { deepBusy = false; }
}

/** Open the viewer on a conversation: by request id (a row) or by the tenant
 *  and conversation tag (a conversation header). Either way the server picks
 *  the conversation, because it owns the keys. */
async function openConv({ rid, session, user, key } = {}, { silent = false } = {}) {
  const q = new URLSearchParams();
  if (rid) q.set('rid', rid);
  if (key) q.set('key', key);
  if (session) q.set('session', session);
  if (user) q.set('user', user);
  // A large conversation takes a while to read back from disk: open the viewer
  // at once with a spinner, so the click visibly did something. A viewer that
  // already shows a conversation keeps it until the new one arrives.
  const dlg = $('#dlg-log');
  const fresh = !dlg.open;
  if (fresh) {
    lvToken++;              // a draw still in flight must not land on the spinner
    lvPrefetchKey = null;   // nor a prefetch of the last conversation
    $('#dlg-log [data-title]').textContent = 'Loading…';
    $('#dlg-log [data-sub]').textContent = '';
    setHTML($('#dlg-log [data-content]'), '<div class="lv-loading"><span class="spin"></span>Loading conversation…</div>');
    dlg.showModal();
  }
  let conv;
  try {
    conv = await api('GET', 'conv?' + q.toString());
  } catch (e) {
    if (fresh) dlg.close();
    // `silent` is the deep link falling through rid -> conv -> seq: a miss
    // there is a next try, not an error to announce.
    if (!silent) toast(e.message, false);
    if (silent) throw e;
    return;
  }
  // Closed while it loaded: the operator changed their mind.
  if (fresh && !dlg.open) return false;
  const resuming = LV.conv && LV.conv.key === conv.key;
  LV.conv = conv;
  LV.rid = rid || (resuming && LV.rid) || conv.turns.at(-1)?.rid || null;
  LV.open = new Set(LV.rid != null ? [LV.rid] : []);
  LV.closedRuns = new Set();
  LV.focusMsg = null;
  LV.content = new Map();
  LV.loading = new Map();
  LV.msgFold = new Map();
  $('#dlg-log [data-title]').textContent =
    `${conv.model || 'traffic'} · ${conv.user}${conv.backend ? ` → ${bkName(conv.backend)}` : ''}`;
  $('#dlg-log [data-sub]').textContent = lvSubline(conv);
  $('#lv-inc').checked = S.lv.inc;
  $('#lv-auto').checked = S.lv.auto;
  if (!resuming) lvReviewCount(conv.key);
  if (!dlg.open) dlg.showModal();
  await lvDraw({ scroll: true });
  lvPrefetch();
  lvAutoStart();
  lvHashWrite();
  return true;
}

/** The viewer header's second line: conversation id, its name when it has
 *  one, request count and span — rebuilt on refresh so a growing conversation
 *  says so without a reload. */
function lvSubline(conv) {
  const sub = [`#${conv.session || conv.key}`];
  if (conv.session_label) sub.push(`#${conv.session_label}`);
  sub.push(`${conv.turns.length} ${conv.turns.length === 1 ? 'request' : 'requests'}`);
  if (conv.turns.length) sub.push(`${fmtTime(conv.start_ms)} → ${fmtTime(conv.end_ms)}`);
  if (conv.redacted) sub.push('redacted');
  return sub.join(' · ');
}

/** The collapsed lines want a word from every turn's text (and the run lines
 *  want every finish), so all turn texts are fetched in the background after
 *  the first paint — newest first, LV_BATCH turns per call, two calls in
 *  flight, repaints throttled. A redacted turn has no text to fetch. */
const LV_BATCH = 8;
let lvPrefetchKey = null;
async function lvPrefetch() {
  if (!LV.conv) return;
  const key = lvPrefetchKey = LV.conv.key;
  const todo = lvTurns().filter(t => !t.redacted && !LV.content.has(t.rid)).reverse();
  if (!todo.length) return;
  let timer = 0;
  const paint = () => {
    if (lvPrefetchKey !== key) return;
    clearTimeout(timer);
    timer = setTimeout(() => { if (lvPrefetchKey === key) lvDraw({ scroll: false }); }, 250);
  };
  const chunks = [];
  for (let i = 0; i < todo.length; i += LV_BATCH) chunks.push(todo.slice(i, i + LV_BATCH).map(t => t.rid));
  const worker = async () => {
    while (chunks.length) {
      if (lvPrefetchKey !== key) return;
      await lvLoadMany(chunks.shift());
      paint();
    }
  };
  await Promise.all([worker(), worker()]);
}

/** A log event with no proxied request behind it (a control action): the same
 *  dialog with a single turn, its text taken from the event ring. */
async function openSeq(seq, { silent = false } = {}) {
  let ev;
  // Silent mode is the deep-link path: a seq that no longer resolves must not
  // toast its own raw message and count as opened — the caller owns the verdict.
  try { ev = await api('GET', `logs/${seq}`); }
  catch (e) { if (silent) throw e; return toast(e.message, false); }
  LV.conv = {
    key: 'ctl:' + seq, user: ev.user || '\u2014', model: 'control', session: null,
    start_ms: ev.at_ms, end_ms: ev.at_ms,
    turns: [{ rid: seq, at_ms: ev.at_ms, path: ev.info || 'event', tl: { end: ev.at_ms }, redacted: !!ev.redacted }],
  };
  LV.rid = seq;
  lvReviewCount(LV.conv.key);
  LV.open = new Set([seq]);
  LV.closedRuns = new Set();
  LV.focusMsg = null;
  LV.content = new Map([[seq, { req: null, resp: ev.content ?? null, reqObj: null }]]);
  LV.loading = new Map();
  $('#dlg-log [data-title]').textContent = `control \u00b7 ${ev.user}`;
  $('#dlg-log [data-sub]').textContent = `${fmtTime(ev.at_ms)} \u00b7 ${ev.info}`;
  const dlg = $('#dlg-log');
  if (!dlg.open) dlg.showModal();
  await lvDraw({ scroll: true });
  lvHashWrite();
  return true;
}

/** Captured text of turns, fetched once and kept for the session. Many go in
 *  one call — `conv/contents` reads the conversation once for all of them,
 *  where a call per turn would read it again every time. A fetch in flight is
 *  shared, so redraws while it loads do not ask again. */
function lvLoadMany(rids) {
  const content = LV.content, loading = LV.loading, key = LV.conv?.key;
  const todo = rids.filter(r => !content.has(r) && !loading.has(r));
  if (todo.length && key) {
    const batch = api('GET', `conv/contents?key=${encodeURIComponent(key)}&rids=${todo.join(',')}`)
      .then(r => new Map(r.turns.map(t => [t.rid, t])))
      .catch(() => new Map());
    for (const rid of todo) {
      loading.set(rid, batch.then(m => {
        const t = m.get(rid);
        const c = { req: t?.req ?? null, resp: t?.resp ?? null };
        c.reqObj = c.req ? tryJson(c.req) || salvageChat(c.req) : null;
        content.set(rid, c);
        loading.delete(rid);
        return c;
      }));
    }
  }
  const none = { req: null, resp: null, reqObj: null };
  return Promise.all(rids.map(r => content.get(r) ?? loading.get(r) ?? none));
}

const lvLoad = rid => lvLoadMany([rid]).then(cs => cs[0]);

/** The turn's own measured timeline, in the same words Details uses. */
function lvStages(t) {
  const tl = t.tl || {};
  const out = [];
  if (tl.queue != null && tl.dispatch != null) out.push(`queued ${fmtDur((tl.dispatch - tl.queue) / 1000)}`);
  else if (tl.queue != null) out.push(`queued ${fmtDur(((tl.end || nowish()) - tl.queue) / 1000)}`);
  if (tl.dispatch != null) {
    const to = tl.first_token ?? tl.end;
    if (to != null) out.push(`prefill ${fmtSec1((to - tl.dispatch) / 1000)}`);
    if (tl.first_token == null && tl.end == null) out.push('prefilling');
  }
  if (tl.first_token != null && tl.end != null) {
    out.push(`gen ${fmtSec1((tl.end - tl.first_token) / 1000)}`);
    if (t.completion_tokens != null && tl.end > tl.first_token)
      out.push(`${(t.completion_tokens / ((tl.end - tl.first_token) / 1000)).toFixed(1)} t/s`);
  }
  if (t.prompt_tokens != null) out.push(`prompt ${fmtTok(t.prompt_tokens)} tok`);
  if (t.waste_secs) out.push(`<span class="st-bad">waste ${fmtSec1(t.waste_secs)}</span>`);
  if (tl.end == null) out.push('<b>running</b>');
  return out.filter(Boolean).join(' · ');
}
const nowish = () => (S.overview && S.overview.now_ms) || Date.now();

/** A gap this long between one answer ending and the next request arriving is
 *  worth a line of its own: that is a tool (or a human) working, not network
 *  turnaround. The gap is a length, so it is written without the `+` a moment
 *  carries, and named by what ran in it — the turn's own tool results are
 *  exactly what the agent did while the proxy was idle. */
const LV_IDLE_MS = 5_000;

function lvGap(t, prev) {
  const end = prev && prev.tl && prev.tl.end;
  if (!end || t.at_ms - end < LV_IDLE_MS) return '';
  const tools = (t.msgs || []).filter(m => m.name).map(m => m.name);
  const what = tools.length ? `tool ${tools.join(', ')}` : 'agent side';
  return `<div class="lv-gap"><span class="dot">${ico('dot')}</span>idle ${fmtDur((t.at_ms - end) / 1000)} · ${esc(what)} (${fmtTime(end)} → ${fmtTime(t.at_ms)})</div>`;
}

/**
 * The first request of a conversation owns the absolute clock; every one after
 * it counts continuously from the conversation's own start, the way `dmesg -H`
 * counts from the boot it describes — a turn is a point on one line, so turn 3
 * never repeats turn 2's number. Anything that is a length rather than a moment
 * (a response's duration, an idle gap, the window that produced a message)
 * stays a length. The absolute pair of any delta stays one hover away.
 */
function lvSpan(t, first) {
  const end = t.tl?.end;
  if (first == null)
    return { txt: `${fmtTime(t.at_ms)}${end != null ? ` → ${fmtTime(end)}` : ''}`, tip: '' };
  const on = ms => `+${fmtDur((ms - first) / 1000)}`;
  return {
    txt: on(t.at_ms) + (end != null ? ` → ${on(end)}` : ''),
    tip: `arrived ${fmtTime(t.at_ms)}${end != null ? ` · finished ${fmtTime(end)}` : ''}`
      + ` · ${fmtDur((t.at_ms - first) / 1000)} into this conversation`,
  };
}

const lvSec = ({ cls, title, info, tip, id }, html) =>
  `<section class="lv-sec"${id ? ` id="${id}"` : ''}><h3 class="lv-sec-h ${cls}"${tip ? ` title="${esc(tip)}"` : ''}><span class="ar">${cls === 'req' ? '→' : '←'}</span>${esc(title)}${info ? ` · ${esc(info)}` : ''}</h3>${html}</section>`;

// --- Derived turn facts and runs ------------------------------------------
//
// The collapsed line and the run boundaries need what the turn index does not
// carry: what the response finished with, a word of the increment, and whether
// its tool calls came back bad. All of it lives in the captured bodies, so it
// is derived once per turn as its text arrives (prefetched after the first
// paint) and cached on the content entry; without text the tool count still
// comes from the message metadata.

const lvWords = (s, n = 7) => {
  const words = String(s || '').replace(/\s+/g, ' ').trim().split(' ').filter(Boolean);
  return words.length ? words.slice(0, n).join(' ') + (words.length > n ? '…' : '') : '';
};

function lvFacts(i) {
  const t = lvTurns()[i];
  if (!t) return { finish: null, words: '', pvU: '', pvT: '', tCalls: 0, tBad: false };
  const c = LV.content.get(t.rid);
  if (c && c.facts) return c.facts;
  const hid = lvHidden(i);
  const f = { finish: null, words: '', pvU: '', pvT: '', tCalls: 0, tBad: false };
  // A turn that did not grow the message list has no measurable increment
  // (a retry, a no-growth step): guessing from the whole body would invent a
  // preview and a badge. Only the first turn's increment is all of it.
  const grew = i === 0 || hid > 0;
  const fromMeta = () => {
    if (grew) f.tCalls = (t.msgs || []).slice(hid).reduce((n, m) => n + (m.calls ? m.calls.length : 0), 0);
  };
  if (!c) { fromMeta(); return f; }
  if (c.resp != null) {
    const st = streamState(c.resp) || lvPlainResp(c.resp);
    f.finish = (st && st.finish) || null;
    // The response's own opening words: a one-request conversation has no
    // re-sent assistant history, so without this the rail never shows what
    // the model actually answered — only how the stream ended.
    f.words = lvWords((st && st.text) || '');
  }
  const msgs = c.reqObj && c.reqObj.messages;
  if (msgs && grew) {
    for (const m of msgs.slice(hid)) {
      if (m.role === 'user' && !f.pvU) f.pvU = lvWords(msgText(m.content, m.images));
      if (m.role === 'assistant' && !f.pvT) f.pvT = lvWords(m.reasoning_content || m.reasoning || msgText(m.content));
      f.tCalls += (m.tool_calls || []).length;
      if (m.role === 'tool' && /exit code: -?[1-9]\d*/i.test(msgText(m.content))) f.tBad = true;
    }
  } else if (!msgs) fromMeta();
  return (c.facts = f);
}

/** The opening signature of a turn's answer text — enough to recognize the
 *  very same reply when the next request re-sends it as a message. */
function lvAnswerSig(t) {
  const c = t && LV.content.get(t.rid);
  if (!c || c.resp == null) return '';
  if (c.ansSig != null) return c.ansSig;
  const st = streamState(c.resp) || lvPlainResp(c.resp);
  c.ansTools = ((st && st.tools) || []).map(x => x.name).filter(Boolean).join(',');
  return (c.ansSig = lvWords((st && st.text) || ''));
}

/** The index of the message in request i that re-sends turn i-1's answer — the
 *  assistant message right after the re-sent prefix — or -1. That answer is
 *  already drawn as turn i-1's Response, so it is not something request i
 *  added. When both bodies are at hand they must agree: on the tools called
 *  when either called any (a client may fold its reasoning into the text it
 *  re-sends), else on the opening words. Without them the position decides —
 *  an agent appends the answer first, then the results. */
function lvEcho(i) {
  const turns = lvTurns();
  const k = lvHidden(i), t = turns[i], prev = turns[i - 1];
  if (!k || !prev || (prev.status == null && !prev.resp)) return -1;
  const msgs = LV.content.get(t.rid)?.reqObj?.messages;
  const m = msgs ? msgs[k] : (t.msgs || [])[k];
  if (!m || m.role !== 'assistant') return -1;
  const pc = LV.content.get(prev.rid);
  if (msgs && pc && pc.resp != null) {
    const words = lvAnswerSig(prev), tools = pc.ansTools || '';
    const mTools = (m.tool_calls || []).map(tc => tc.function?.name ?? tc.name).filter(Boolean).join(',');
    if (tools || mTools ? tools !== mTools
      : words && lvWords(msgText(m.content)) && words !== lvWords(msgText(m.content))) return -1;
  }
  return k;
}

/** Runs in index ranges: the requests from the previous final answer up to the
 *  next `finish: stop`. A turn whose finish is unknown cannot close a run — it
 *  merges forward — and a conversation with nothing to split renders flat,
 *  exactly as before runs existed. */
function lvRuns() {
  // The incremental view is about one request's moment: the run grouping is
  // the whole session's story and waits for the whole-prompt view. The answer
  // to the request stays visible — hide it and a single-request conversation
  // shows no assistant words anywhere.
  if (S.lv.inc) return [];
  const turns = lvTurns(); const runs = []; let s = 0;
  for (let i = 0; i < turns.length; i++)
    if (lvFacts(i).finish === 'stop') { runs.push({ a: s, b: i }); s = i + 1; }
  if (s < turns.length) runs.push({ a: s, b: turns.length - 1 });
  // A run of one request groups nothing and reads as a second numbering
  // system competing with #N — those requests stand on their own, and only
  // spans of two or more get a group line.
  const kept = runs.filter(r => r.b > r.a);
  return kept.length ? kept : [];
}
const lvRunOf = (runs, i) => runs.findIndex(r => i >= r.a && i <= r.b);

function lvRunInfo(runs, k) {
  const turns = lvTurns(); const { a, b } = runs[k];
  const first = turns[a], last = turns[b];
  const end = last.tl?.end ?? LV.conv?.end_ms ?? last.at_ms;
  const info = { a: a + 1, b: b + 1, n: b - a + 1,
    dur: end > first.at_ms ? fmtDur((end - first.at_ms) / 1000) : null, pv: null, calls: 0 };
  let think = null;
  for (let i = a; i <= b; i++) {
    const f = lvFacts(i); info.calls += f.tCalls;
    if (!info.pv && f.pvU) info.pv = { cls: 'u', txt: f.pvU };
    if (!think && f.pvT) think = { cls: 't', txt: f.pvT };
  }
  if (!info.pv) info.pv = think;
  return info;
}

/** Capture switched off is a decision, not a gap: say so and show what was kept. */
const lvOff = () => '<div class="lv-off">text redacted — the client\'s <code>X-Redact-Log</code> header or its tenant, key or backend setting kept this text out of the log. Its timeline, sizes and message roles are still recorded.</div>';

/** What a turn re-sent that an earlier request already delivered, as one line:
 *  how many, where they first appeared, and what they were (roles, size). The
 *  conversation is one view, so by default they show only on the turn that first
 *  sent them; the Show-incremental switch decides everywhere whether a later
 *  turn names them (bright strip only on the increment) or shows them dimmed. */
function lvCarry(i) {
  const turns = lvTurns();
  const hidden = lvHidden(i);
  if (!hidden) return null;
  const held = ((turns[i] || {}).msgs || []).slice(0, hidden);
  const counts = {};
  let chars = 0;
  for (const m of held) { counts[m.role] = (counts[m.role] || 0) + 1; chars += m.chars || 0; }
  const roles = ['system', 'user', 'assistant', 'tool'].concat(Object.keys(counts))
    .filter((r, k, all) => counts[r] && all.indexOf(r) === k).map(r => `${r} ${counts[r]}`).join(' · ');
  // The request that first carried them: the first one whose body reached that
  // many messages.
  let from = i;
  for (let k = 0; k <= i; k++) if (lvMsgCount(turns[k]) >= hidden) { from = k; break; }
  return { hidden, from, roles, bytes: chars ? `≈${fmtBytes(chars)}` : null };
}

const lvCarryTip = c => c
  ? `${c.hidden} ${c.hidden === 1 ? 'message' : 'messages'} held from request ${c.from + 1}`
    + [c.roles, c.bytes].filter(Boolean).map(x => ` · ${x}`).join('')
  : '';

function lvMsgsHtml(obj, i, rid) {
  const msgs = (obj && obj.messages) || [];
  const toolNames = new Map();
  for (const m of msgs) for (const tc of m.tool_calls || []) if (tc.id) toolNames.set(tc.id, tc.function?.name ?? tc.name);
  // A turn carrying exactly as many messages as the previous one added nothing
  // comparable — show them all rather than hide the whole block.
  const carry = lvCarry(i);
  // Incremental mode renders the re-sent prefix not at all; full mode renders
  // it dimmed. The strip says which rows the request actually added.
  const from = carry && S.lv.inc ? carry.hidden : 0;
  // The previous answer re-sent as a message is that turn's Response, already
  // on screen above: incremental mode skips it, full mode dims it as held.
  const echo = lvEcho(i);
  const mid = (k) => (rid != null ? `lv-m-${rid}-${k}` : undefined);
  const cls = k => !carry ? '' : (k < carry.hidden || k === echo ? ' m-held' : ' m-new');
  const body = msgs.map((m, k) => k < from || (S.lv.inc && k === echo) ? ''
    : msgBlock(m, toolNames, mid(k), cls(k))).join('');
  return body || (from ? '' : '<div class="empty">No messages in this request.</div>');
}

function lvReqHtml(t, c, i) {
  if (c.req == null) return (t.redacted ? lvOff() : '<div class="lv-note">No request text was stored for this request.</div>') + lvMsgChips(t);
  const cut = c.req.includes('[truncated:')
    ? '<div class="lv-note">Captured text was truncated by the content limit.</div>' : '';
  if (!c.reqObj) return cut + rawView(c.req); // not JSON — the bytes are the transcript
  // No meta line: the section header carries method, path and size, and its
  // tooltip carries the parameters and the new/held split.
  return cut + lvMsgsHtml(c.reqObj, i, t.rid);
}

function lvRespHtml(t, c) {
  if (c.resp == null)
    return (t.redacted ? lvOff() : `<div class="lv-note">${t.tl?.end != null ? 'No response text was stored for this request.' : 'No response recorded yet — still queued, running, or disconnected.'}</div>`)
      + lvRespChips(t);
  return formatContent(c.resp, t.rid);
}

/** Without text the turn still lists what it held: one chip per message. */
function lvMsgChips(t) {
  const chips = (t.msgs || []).map(m =>
    `<div class="msg-slot ${ROLE_CLS[m.role] || 'user'}"><span class="role">${ROLE_LABEL[m.role] || 'MSG'}</span>`
    + `<span>${esc(m.name || (m.calls || []).join(', ') || '—')}</span><span>${fmtBytes(m.chars)}</span></div>`).join('');
  return chips;
}

function lvRespChips(t) {
  const bits = [];
  if (t.completion_tokens != null) bits.push(`${fmtTok(t.completion_tokens)} tok`);
  if (t.tl?.first_token != null && t.tl?.end != null)
    bits.push(`${fmtSec1((t.tl.end - t.tl.first_token) / 1000)} of generation`);
  // The header already carries the status; repeat it only where the chip is
  // the whole trace that remains.
  if (t.status != null && !t.redacted) bits.push(`HTTP ${t.status}`);
  if (!bits.length) return '';
  // "ASST" would be a guess on a request that never carried a chat body.
  if (!/\/chat\//.test(t.path || '')) return `<div class="lv-note">${esc(bits.join(' · '))}</div>`;
  return `<div class="msg-slot asst"><span class="role">${ROLE_LABEL.assistant}</span><span>${esc(bits.join(' · '))}</span></div>`;
}

async function lvTurnInner(t) {
  const i = lvIdxOf(t.rid);
  const c = await lvLoad(t.rid);
  const reqSize = t.req?.bytes != null ? fmtBytes(t.req.bytes) : null;
  const respSize = t.resp?.bytes != null ? fmtBytes(t.resp.bytes) : null;
  const carry = lvCarry(i);
  const reqTip = [c.reqObj ? reqMeta(c.reqObj) : null,
    carry ? `${(c.reqObj?.messages || []).length - carry.hidden - (lvEcho(i) < 0 ? 0 : 1)} new · ${lvCarryTip(carry)}`
      + (lvEcho(i) < 0 ? '' : ` · the previous answer re-sent`) : null
  ].filter(Boolean).join(' · ');
  return lvSec({ cls: 'req', title: 'Request', info: [t.method, t.path, reqSize].filter(Boolean).join(' '),
    tip: reqTip || null, id: `lv-q-${t.rid}` }, lvReqHtml(t, c, i))
    + lvSec({ cls: 'out', title: 'Response', info: [t.status ?? '—', respSize].filter(Boolean).join(' '),
      id: `lv-a-${t.rid}` }, lvRespHtml(t, c));
}

/** Render the whole conversation. `scroll` lands on the focused request. */
async function lvDraw({ scroll = false } = {}) {
  const tk = ++lvToken;
  const turns = lvTurns();
  const runs = lvRuns();
  for (const k of [...LV.closedRuns]) if (k >= runs.length) LV.closedRuns.delete(k);
  const parts = [];
  let prevRun = null, openRun = false;
  for (let i = 0; i < turns.length; i++) {
    const t = turns[i];
    const rk = lvRunOf(runs, i); // -1: a request that belongs to no group
    const gap = lvGap(t, turns[i - 1]);
    if (rk !== prevRun) { // a group starts or ends here
      parts.push(openRun ? gap + '</div>' : gap);
      openRun = rk !== -1;
      if (openRun) parts.push(lvRunHead(runs, rk), `<div class="run" data-run="${rk}">`);
      prevRun = rk;
    } else parts.push(gap);
    if (rk !== -1 && LV.closedRuns.has(rk)) continue; // folded run: its header says it all
    let sec = lvTurnHead(t, i);
    if (LV.open.has(t.rid)) {
      // Text not fetched yet: draw the turn now with a spinner where the text
      // goes, and draw again when it lands (lvToken drops a superseded draw).
      if (t.redacted || LV.content.has(t.rid)) sec += lvAuditBlock(t) + await lvTurnInner(t);
      else {
        sec += lvAuditBlock(t) + '<div class="lv-loading sm"><span class="spin"></span>Loading request and response…</div>';
        const key = LV.conv.key;
        lvLoad(t.rid).then(() => { if (LV.conv?.key === key && $('#dlg-log').open) lvDraw(); });
      }
    }
    parts.push(sec + '</section>');
  }
  if (openRun) parts.push('</div>');
  if (!turns.length) parts.push('<div class="empty">This conversation has no requests.</div>');
  const html = parts.join('');
  if (tk !== lvToken) return; // a newer click beat us
  setHTML($('#dlg-log [data-content]'), html);
  lvDrawRail();
  $('#lv-jump').classList.toggle('active', S.lv.rail);
  const i = lvIdxOf(LV.rid);
  $('#lv-first').disabled = $('#lv-prev').disabled = i <= 0;
  $('#lv-last').disabled = $('#lv-next').disabled = i < 0 || i >= turns.length - 1;
  if (scroll) lvScroll();
}

/** A problem worth the red tint: a failure the operator should notice. A
 *  client that walked away is not one — that row just carries no status. */
const lvProb = t => (t.status != null && t.status >= 400)
  || t.outcome === 'timeout' || t.outcome === 'backend_error';

/** The verdict block a flagged turn shows when open: one line per flag —
 *  where it was seen, what kind it is, who said so with what confidence,
 *  and the excerpt (absent whenever the turn's text is not stored). A clean
 *  turn shows nothing: the block's absence is the healthy state. */
function lvAuditBlock(t) {
  const fl = t.audit || [];
  if (!fl.length) return '';
  return `<div class="audit${fl.every(f => !f.bad) ? ' watch' : ''}">
    <h4>${ico('flag')} Security audit — ${fl.length} flag${fl.length > 1 ? 's' : ''}</h4>
    ${fl.map(f => `<div class="a-row"><b>${esc(f.src)}</b><span>· ${esc(f.kind)} — ${esc(f.by)}${f.category ? `: ${esc(f.category)}` : ''}${f.detail ? ` — ${esc(f.detail)}` : ''}</span>`
      + (f.prob != null ? `<span class="p">${f.prob.toFixed(2)}</span>` : '<span class="p">rule</span>')
      + (f.excerpt ? `<q>“${esc(f.excerpt)}”</q>` : '') + '</div>').join('')}
  </div>`;
}

/** One collapsed run: the range it covers, how long it ran, its first words,
 *  and how many tools it fired. A run is named by that range — `#1–#3`, the
 *  requests between two final answers — never by a second counter. */
function lvRunHead(runs, k) {
  const ri = lvRunInfo(runs, k);
  const shut = LV.closedRuns.has(k);
  return `<h3 class="run-h" data-action="lv-run" data-run="${k}" role="button" tabindex="0"
    title="a run: the requests between two final answers — #${ri.a}–#${ri.b}${ri.dur ? ` · ${ri.dur}` : ''}; click to ${shut ? 'open' : 'fold'} it">
    <span class="chev">${ico(shut ? 'chevron-right' : 'chevron-down')}</span><span>#${ri.a}–#${ri.b}${ri.dur ? ` · ${ri.dur}` : ''}</span>
    <span class="pv">${shut && ri.pv ? `<span class="${ri.pv.cls}">${esc(ri.pv.txt)}</span>` : ''}</span>
    ${ri.calls ? `<span class="tb" title="${ri.calls} tool calls across this run">×${ri.calls}</span>` : ''}</h3>`;
}

/** The request line: `#N`, its measured moments, a word of its increment
 *  (blue user, green thinking), a tool badge (red when a call came back on a
 *  non-zero exit), and the sizes kept quiet on the right. A healthy status
 *  shows nothing; a problem tints the whole line through `.prob`. */
function lvTurnHead(t, i) {
  const f = lvFacts(i);
  const sp = lvSpan(t, i === 0 ? null : lvTurns()[0].at_ms);
  // The preview is the tease for a line you cannot see: once the request is
  // open, its own message lines spell out the same words right below, and a
  // header repeating the first of them just reads as a duplicate entry.
  const pv = !LV.open.has(t.rid) && (f.pvU || f.pvT)
    ? `<span class="pv"><span class="${f.pvU ? 'u' : 't'}">${esc(f.pvU || f.pvT)}</span></span>`
    : '<span class="pv"></span>';
  const tb = f.tCalls
    ? `<span class="tb${f.tBad ? ' bad' : ''}" title="${f.tCalls} ${f.tCalls === 1 ? 'tool call' : 'tool calls'} in this request${f.tBad ? ' — a result reported a non-zero exit code' : ''}">×${f.tCalls}</span>`
    : '';
  const szBits = [t.req?.bytes != null ? [`→ ${fmtBytes(t.req.bytes)}`, `request ${fmtBytes(t.req.bytes)}`] : null,
    t.resp?.bytes != null ? [`← ${fmtBytes(t.resp.bytes)}`, `response ${fmtBytes(t.resp.bytes)}`] : null].filter(Boolean);
  const szTxt = szBits.map(b => b[0]).join(' ');
  const tail = t.status == null ? '<span class="tail"><span class="dim">running</span></span>'
    : szTxt ? `<span class="tail sz" title="${szBits.map(b => b[1]).join(' · ')}">${szTxt}</span>`
      : '<span class="tail"></span>';
  return `<section class="turn${t.rid === LV.rid ? ' active' : ''}${lvProb(t) ? ' prob' : ''}" id="lv-t-${t.rid}" data-rid="${t.rid}">
    <h3 class="turn-h" data-action="lv-toggle" data-rid="${t.rid}" title="expand or collapse this request${t.status != null ? ` · ${t.status}${t.outcome && t.outcome !== 'ok' ? ` ${t.outcome}` : ''}` : ''}">
      <span class="chev">${ico(LV.open.has(t.rid) ? 'chevron-down' : 'chevron-right')}</span>
      <span class="n">#${i + 1}</span>
      <span class="ts"${sp.tip ? ` title="${esc(sp.tip)}"` : ''}>${sp.txt}</span>
      <span>${lvStages(t)}</span>
      ${pv}${tb}
      ${t.redacted ? '<span class="badge warn" title="text not stored for this request — the client\'s X-Redact-Log header or its tenant, key or backend setting">redacted</span>' : ''}
      ${t.kind === 'compaction' ? `<span class="badge cmp" title="${t.link ? `summarization request, attached to this conversation by ${esc(t.link)}` : 'summarization request — no conversation was found to attach it to'}">${ico('download')} compaction</span>` : ''}
      ${t.kind === 'post-compact' ? `<span class="badge cmp" title="the first request after a summarization call: its prefill is cold because the history was rewritten">${ico('history')} post-compaction</span>` : ''}
      ${(t.audit || []).length ? flagBadges(t.audit) : ''}
      ${tail}</h3>`;
}

function lvScroll() {
  const el = document.getElementById('lv-t-' + LV.rid);
  if (el) el.scrollIntoView({ block: 'start' });
}

/** Light one rail row and bring it into the rail's own view (centred). Only
 *  the rail scrolls — `scrollIntoView` would drag the dialog along with it.
 *  Jumps call this themselves: their scroll holds `lvTrackLock`, so the
 *  tracker would otherwise leave the rail wherever it was (at #1, while the
 *  log shows #168). */
function lvRevealRail(sel) {
  const rail = $('#lv-rail');
  if (!S.lv.rail || !rail || rail.hidden) return;
  const node = rail.querySelector(sel);
  if (!node) return;
  rail.querySelectorAll('.lv-node.on').forEach(n => { if (n !== node) n.classList.remove('on'); });
  node.classList.add('on');
  const rr = node.getBoundingClientRect(), pr = rail.getBoundingClientRect();
  if (rr.top < pr.top || rr.bottom > pr.bottom)
    rail.scrollTop += rr.top - pr.top - (pr.height - rr.height) / 2;
}
const lvRailTurn = rid => `.lv-node.turn[data-rid="${rid}"]`;

/** Focus one request: expand it (leaving the others as they were), scroll the
 *  log to it and flash it, and bring its row into view in the Jump rail —
 *  what ⏮ ‹ › ⏭ and a rail click do. */
async function lvFocus(rid) {
  if (rid == null || lvIdxOf(rid) < 0) return;
  lvTrackLock = Date.now() + 700; // its own scroll lands the highlight it drew
  LV.rid = rid;
  LV.focusMsg = null;
  LV.open.add(rid);
  LV.closedRuns.delete(lvRunOf(lvRuns(), lvIdxOf(rid)));
  // The turn's text first: drawn without it, the block grows under the
  // scroll once it arrives and the target slides out of place.
  await lvLoad(rid);
  await lvDraw({ scroll: true });
  if (LV.rid !== rid) return; // a newer jump took over while this one loaded
  const head = document.querySelector(`#lv-t-${rid} > .turn-h`);
  if (head) {
    head.classList.add('flash');
    setTimeout(() => head.classList.remove('flash'), 1300);
  }
  lvRevealRail(lvRailTurn(rid));
  lvHashWrite();
}

/** A deep target inside a turn (the rail's RESP row): focus the turn, then
 *  land on that section and flash it — a plain jump lands on the turn header,
 *  which for a tall turn reads as "the top of the page". */
async function lvFocusSec(rid, side) {
  if (rid == null || lvIdxOf(rid) < 0) return;
  lvTrackLock = Date.now() + 700;
  LV.rid = rid;
  LV.focusMsg = null;
  LV.open.add(rid);
  LV.closedRuns.delete(lvRunOf(lvRuns(), lvIdxOf(rid)));
  await lvLoad(rid); // the section to land on is part of the turn's text
  await lvDraw({ scroll: false });
  const el = document.getElementById(`lv-${side}-${rid}`);
  if (!el) { lvScroll(); lvDrawRail(); lvRevealRail(lvRailTurn(rid)); return; }
  el.scrollIntoView({ block: 'start' });
  el.classList.add('flash');
  setTimeout(() => el.classList.remove('flash'), 1300);
  lvDrawRail();
  lvRevealRail(`.lv-node.resph[data-rid="${rid}"]`);
}

/** The rail is where you are, not just what you click: whatever block sits at
 *  the top of the log lights its row, and the rail scrolls it into view — so a
 *  hand on the wheel never loses its place in a long session. Jump handlers
 *  light the target themselves, so their own scroll settles under a short
 *  lock instead of fighting the highlight it just placed. */
let lvTrackLock = 0;
function lvTrackRail() {
  if (!S.lv.rail || !LV || Date.now() < lvTrackLock) return;
  const body = document.querySelector('#dlg-log .lv-body');
  const rail = $('#lv-rail');
  if (!body || !rail || rail.hidden) return;
  const top = body.getBoundingClientRect().top;
  // Scrolled to the end means reading the last block — the tail rows are
  // short and can never reach the top edge, so the crossed rule alone would
  // strand the mark one (or several) messages before the end.
  const atEnd = body.scrollHeight - (body.scrollTop + body.clientHeight) <= 24;
  let node = null, last = null;
  // Document order is visual order; the lit row is the last block whose top
  // has crossed the container's top edge — at the end, the last block there
  // is at all.
  for (const el of document.querySelectorAll('#dlg-log .run-h, #dlg-log section.turn, #dlg-log .msg[id], #dlg-log .lv-sec[id^="lv-a-"]')) {
    let sel = null;
    if (el.classList.contains('run-h')) sel = `.lv-node.run[data-run="${el.dataset.run}"]`;
    else if (el.matches('section.turn')) sel = `.lv-node.turn[data-rid="${el.dataset.rid}"]`;
    else if (el.classList.contains('msg')) {
      const m = /^lv-m-(\d+)-(\d+)$/.exec(el.id);
      if (m) sel = `.lv-node.sub[data-rid="${m[1]}"][data-idx="${m[2]}"]`;
    } else sel = `.lv-node.resph[data-rid="${el.id.slice(5)}"]`;
    const found = sel && rail.querySelector(sel);
    if (!found) continue;
    last = found;
    if (el.getBoundingClientRect().top - top <= 8) node = found;
  }
  if (atEnd && last) node = last;
  const nodes = rail.querySelectorAll('.lv-node.on');
  if (!node) { nodes.forEach(n => n.classList.remove('on')); return; }
  nodes.forEach(n => { if (n !== node) n.classList.remove('on'); });
  if (node && !node.classList.contains('on')) {
    node.classList.add('on');
    const rr = node.getBoundingClientRect(), pr = rail.getBoundingClientRect();
    if (rr.top < pr.top) rail.scrollTop += rr.top - pr.top - 4;
    else if (rr.bottom > pr.bottom) rail.scrollTop += rr.bottom - pr.bottom + 4;
  }
}

/** A tree message node (the `USER` / `ASSIST` / `TOOL` line under a request):
 *  focus that message, not just its request — open the turn, unfold the history
 *  block if the message lives in it, scroll it into view and flash it. */
async function lvFocusMsg(rid, idx) {
  const turns = lvTurns();
  const i = turns.findIndex(t => t.rid === rid);
  if (i < 0) return;
  lvTrackLock = Date.now() + 700;
  // A message this request only resent is drawn in the turn that first sent it,
  // so that is the one to open and flash — unless this turn has its re-sent
  // history unfolded, in which case the copy on screen is the one to land on.
  let k = i, tgt = { rid: turns[i].rid, idx };
  while (k > 0 && S.lv.inc) {
    const hid = lvHidden(k);
    if (!(hid && tgt.idx < hid)) break;
    k--;
    tgt = { rid: turns[k].rid, idx: Math.min(tgt.idx, Math.max(lvMsgCount(turns[k]) - 1, 0)) };
  }
  const needed = !LV.open.has(tgt.rid) || !LV.content.has(tgt.rid);
  // a jump to a message opens a folded block — the row was clicked for its text
  LV.msgFold.set(`lv-m-${tgt.rid}-${tgt.idx}`, false);
  LV.rid = tgt.rid;
  LV.open.add(tgt.rid);
  LV.focusMsg = [tgt.rid, tgt.idx];
  if (needed) { await lvLoad(tgt.rid); await lvDraw({ scroll: false }); }
  const el = document.getElementById(`lv-m-${tgt.rid}-${tgt.idx}`);
  if (!el) { lvScroll(); lvDrawRail(); lvRevealRail(lvRailTurn(tgt.rid)); return; }
  for (const d of [el.closest('details'), ...el.querySelectorAll('details')]) if (d) d.open = true;
  el.scrollIntoView({ block: 'start' });
  el.classList.add('flash');
  setTimeout(() => el.classList.remove('flash'), 1300);
  lvDrawRail();
  lvRevealRail(`.lv-node.sub[data-rid="${tgt.rid}"][data-idx="${tgt.idx}"]`);
}

async function lvStep(delta) {
  const i = lvIdxOf(LV.rid) + delta;
  if (i >= 0 && i < lvTurns().length) await lvFocus(lvTurns()[i].rid);
}

async function lvToggle(rid) {
  // Each request opens and closes on its own: opening one never folds the others.
  // One set drives both views, so folding from the tree folds the block and
  // folding the block folds the tree. Opening also opens its run.
  if (lvIdxOf(rid) < 0) return;
  if (LV.open.has(rid)) LV.open.delete(rid);
  else {
    LV.open.add(rid);
    LV.closedRuns.delete(lvRunOf(lvRuns(), lvIdxOf(rid)));
  }
  LV.rid = rid;
  LV.focusMsg = null;
  await lvDraw({ scroll: false });
}

async function lvReload({ quiet = false } = {}) {
  if (!LV.conv) return;
  const key = LV.conv.key;
  let conv;
  try { conv = await api('GET', 'conv?key=' + encodeURIComponent(key)); }
  catch (e) { if (!quiet) toast(e.message, false); return; }
  // Turn text is refetched too: a finished response may have arrived since.
  const keep = r => conv.turns.some(t => t.rid === r);
  const open = [...LV.open], shut = [...LV.closedRuns];
  // A refresh keeps the view: same open turns, same block folds, same scroll
  // position — a poll that yanks you to the focused request is a poll off.
  const b = document.querySelector('#dlg-log .lv-body');
  const top = b ? b.scrollTop : 0;
  LV.conv = conv;
  LV.content = new Map();
  LV.loading = new Map();
  LV.open = new Set(open.filter(keep));
  LV.closedRuns = new Set(shut);
  $('#dlg-log [data-sub]').textContent = lvSubline(conv);
  // The open turns' text first, so a refresh redraws in place, not via a spinner.
  await lvLoadMany(conv.turns.filter(t => LV.open.has(t.rid) && !t.redacted).map(t => t.rid));
  await lvDraw({ scroll: false });
  if (b) b.scrollTop = top;
  lvPrefetch();
  LV.reloads = (LV.reloads || 0) + 1;
  if (!quiet) toast('reloaded', true);
}

// Auto-refresh: a quiet lvReload on a timer, stopped the moment the viewer
// closes so nothing polls behind a shut dialog.
const LV_AUTO_MS = 5000;
let lvAutoTimer = null;
function lvAutoStart() {
  lvAutoStop();
  if (!S.lv.auto) return;
  lvAutoTimer = setInterval(() => lvReload({ quiet: true }), LV_AUTO_MS);
}
function lvAutoStop() {
  if (lvAutoTimer) { clearInterval(lvAutoTimer); lvAutoTimer = null; }
}

/** Hand the browser a file: the raw log — one JSONL line, the whole
 *  conversation as the server keeps it, every request rebuilt in full and
 *  every reply as stored, fetched in one request. What `log_content_limit` did
 *  not capture was never stored, and the truncated-capture note says so. */
async function lvDownload() {
  if (!LV.conv) return;
  toast('preparing raw log…', true);
  const stamp = new Date().toISOString().slice(0, 16).replace(/[-:T]/g, '').slice(0, 11);
  const base = `llmherd-${(LV.conv.user || 'tenant').replace(/[^\w.-]/g, '_')}-${(LV.conv.session || 'one-shot')}-${stamp}`;
  let conv;
  if (LV.conv.key) conv = await api('GET', 'conv/export?key=' + encodeURIComponent(LV.conv.key));
  else {
    // A control event has no conversation behind it: save what the viewer holds.
    const turns = lvTurns();
    for (const t of turns) await lvLoad(t.rid);
    conv = { ...LV.conv, turns: turns.map(t => ({ ...t, content: { req: LV.content.get(t.rid)?.req ?? null, resp: LV.content.get(t.rid)?.resp ?? null } })) };
  }
  lvSave(JSON.stringify(conv) + '\n', base + '.jsonl', 'application/x-ndjson');
}

/** Delete the open conversation from the log — two clicks: the first arms
 *  the button for a few seconds, the second deletes. The Logs rows stay (they
 *  come from the Activity journal) and turn inert, like any aged-out row. */
async function lvDelete() {
  const btn = $('#lv-del');
  const key = LV.conv?.key;
  if (!key) { toast('this entry is not a stored conversation', false); return; }
  if (LV.delArm !== key) {
    LV.delArm = key;
    btn.textContent = 'Confirm';
    btn.classList.add('armed');
    clearTimeout(LV.delTimer);
    LV.delTimer = setTimeout(lvDeleteDisarm, 4000);
    return;
  }
  lvDeleteDisarm();
  await api('DELETE', 'conv?key=' + encodeURIComponent(key));
  $('#dlg-log').close();
  toast('conversation deleted from the log', true);
  render();
}

function lvDeleteDisarm() {
  LV.delArm = null;
  clearTimeout(LV.delTimer);
  const btn = $('#lv-del');
  btn.textContent = 'Delete';
  btn.classList.remove('armed');
}

/** A non-stream response has no SSE to rebuild, but reads out the same way. */
function lvPlainResp(text) {
  const o = tryJson(text);
  const m = o?.choices?.[0]?.message || (o?.choices?.[0]?.text != null ? { content: o.choices[0].text } : null);
  if (!m) return null;
  return {
    text: m.content || '', think: m.reasoning_content || m.reasoning || '',
    tools: (m.tool_calls || []).map(tc => ({ name: tc.function?.name ?? tc.name, args: tc.function?.arguments })),
    usage: o.usage ? { p: o.usage.prompt_tokens, c: o.usage.completion_tokens } : null,
    finish: o.choices?.[0]?.finish_reason,
  };
}

function lvSave(text, name, type) {
  const a = document.createElement('a');
  a.href = URL.createObjectURL(new Blob([text], { type }));
  a.download = name;
  a.click();
  setTimeout(() => URL.revokeObjectURL(a.href), 5000);
  toast(`saved ${name}`, true);
}

// --- Jump tree ---
//
// The rail mirrors the conversation as a tree: a request folds to one line, and
// opened it groups its rows under a REQ head (the messages it sent) and a RESP
// head (the answer it got). Each node carries the moment or the length it was
// measured at, so the outline reads as the timeline it is.

function lvNode({ level, rid, idx, when, tip, tag, snip, pv, tb, caret, cls = '', action = 'lv-jump', on = false, run }) {
  // A turn, a run and an idle gap always carry their moment, so they open with
  // the clock column the whole tree aligns on. A REQ/RESP head or a message row
  // owns no leading clock column: the length it may have rides after its label,
  // and a row without one renders no clock cell (an empty column of it is pure
  // stolen snippet width).
  const inline = /(^|\s)(head|sub)(\s|$)/.test(cls);
  const clock = `<span class="when">${when ?? ''}</span>`;
  const label = `<span class="tag">${esc(tag)}</span>`;
  return `<div class="lv-node ${cls} l${level}${on ? ' on' : ''}" data-action="${action}" data-rid="${rid ?? ''}"${idx != null ? ` data-idx="${idx}"` : ''}${run != null ? ` data-run="${run}"` : ''}
    ${tip ? `title="${esc(tip)}"` : ''}>
    <span class="car"${caret ? ` data-action="${action === 'lv-run' ? 'lv-run' : 'lv-tree'}"` : ''} data-rid="${rid}">${caret ?? ''}</span>
    ${inline ? label + clock : clock + label}
    <span class="snip">${pv || esc(snip ?? '')}</span>${tb ?? ''}</div>`;
}

/** A message has no clock instant of its own: it arrives inside one request, and
 *  the capture never timed it separately. What IS measured is the window that
 *  produced it — a tool result is the stretch since the previous answer ended,
 *  an assistant message is that answer's own generation. The tree names those
 *  windows the way dmesg -H names a delta, and leaves the rows that truly have
 *  no time of their own (system, user) blank, with the reason in the tooltip.
 *  A message an earlier request already sent resolves back to the turn that
 *  first carried it, so one message never claims two different windows. */
function lvMsgWhen(i, idx) {
  const turns = lvTurns();
  let k = i;
  while (k > 0) {
    const hid = lvHidden(k);
    if (!(hid && idx < hid)) break;
    k--;
  }
  if (idx < lvHidden(k)) return null;          // older than the log: no window to name
  const t = turns[k], before = turns[k - 1];
  const role = (t.msgs?.[idx] || {}).role;
  if (before && role === 'tool' && before.tl?.end != null)
    return { when: fmtDur((t.at_ms - before.tl.end) / 1000),
      tip: `tool result sent with request ${k + 1} — produced between ${fmtTime(before.tl.end)} and ${fmtTime(t.at_ms)}` };
  // A streamed answer is timed from its first token; a single-shot one has no
  // first token, so its whole model-side window (dispatch to end) is what the
  // message took to be produced.
  if (before && role === 'assistant' && (before.tl?.first_token ?? before.tl?.dispatch) != null && before.tl?.end != null) {
    const from = before.tl.first_token ?? before.tl.dispatch;
    return { when: fmtDur((before.tl.end - from) / 1000),
      tip: `the answer to request ${k} — generated ${fmtTime(from)} → ${fmtTime(before.tl.end)}` };
  }
  return { when: '', tip: `sent inside request ${k + 1} at ${fmtTime(t.at_ms)} — a message has no instant of its own` };
}

const lvFinish = t => `${t.status ?? '…'}${t.outcome && t.outcome !== 'ok' ? ` ${t.outcome}` : ''}`;

function lvDrawRail() {
  const rail = $('#lv-rail');
  $('#dlg-log .lv-shell').classList.toggle('railed', S.lv.rail);
  rail.hidden = !S.lv.rail;
  lvApplyRail();
  if (!S.lv.rail) return;
  const turns = lvTurns();
  const runs = lvRuns();
  const items = [`<div class="lv-rail-h">
    <span class="btn-group">
      <button class="btn btn-sm btn-icon" data-action="lv-expand" title="Expand all" aria-label="Expand all">${ico('unfold')}</button>
      <button class="btn btn-sm btn-icon" data-action="lv-collapse" title="Collapse all" aria-label="Collapse all">${ico('fold')}</button>
    </span></div>`];
  let prevRun = -1;
  turns.forEach((t, i) => {
    const prev = turns[i - 1];
    const rk = lvRunOf(runs, i);
    // Indent by membership: a request inside a group sits one level under its
    // range line; a lone request sits at the top, with its messages under it.
    const subLevel = rk !== -1 ? 3 : 2;
    const turnLevel = rk !== -1 ? 2 : 1;
    const gapNode = prev && prev.tl?.end != null && t.at_ms - prev.tl.end >= LV_IDLE_MS
      ? lvNode({ level: turnLevel, rid: t.rid, when: fmtDur((t.at_ms - prev.tl.end) / 1000), tag: 'idle',
        tip: `how long it sat quiet: ${fmtDur((t.at_ms - prev.tl.end) / 1000)} (${fmtTime(prev.tl.end)} → ${fmtTime(t.at_ms)})`,
        snip: ((t.msgs || []).filter(m => m.name).map(m => m.name).join(', ') || 'agent side'), cls: 'gapnode', caret: '' })
      : '';
    items.push(gapNode);
    if (runs.length && rk !== prevRun) {
      if (rk !== -1) {
        const ri = lvRunInfo(runs, rk);
        const shut = LV.closedRuns.has(rk);
        items.push(lvNode({ level: 1, rid: '', run: rk, tag: `#${ri.a}–#${ri.b}`,
          when: rk === 0 ? fmtTime(turns[0].at_ms) : `+${fmtDur((turns[ri.a - 1].at_ms - turns[0].at_ms) / 1000)}`,
          pv: `${ri.dur ? esc(ri.dur) : ''}${shut && ri.pv ? ` · <span class="${ri.pv.cls}">${esc(ri.pv.txt)}</span>` : ''}`,
          tb: ri.calls ? `<span class="tb" title="${ri.calls} tool calls across this run">×${ri.calls}</span>` : '',
          tip: `a run: the requests between two final answers — ${ri.a}–${ri.b}${ri.dur ? ` · ${ri.dur}` : ''}; click to ${shut ? 'open' : 'fold'} it`,
          caret: ico(shut ? 'chevron-right' : 'chevron-down'), cls: 'run', action: 'lv-run' }));
      }
      prevRun = rk;
    }
    if (rk !== -1 && LV.closedRuns.has(rk)) return; // folded run: the row above is all of it
    const f = lvFacts(i);
    items.push(lvNode({
      level: turnLevel, rid: t.rid, tag: `#${i + 1}`,
      when: i === 0 ? fmtTime(t.at_ms) : `+${fmtDur((t.at_ms - turns[0].at_ms) / 1000)}`,
      pv: !LV.open.has(t.rid) && (f.pvU || f.pvT) ? `<span class="${f.pvU ? 'u' : 't'}">${esc(f.pvU || f.pvT)}</span>` : '',
      snip: `→ ${t.req?.bytes != null ? fmtBytes(t.req.bytes) : '…'} · ← ${lvFinish(t)}`,
      tb: f.tCalls ? `<span class="tb${f.tBad ? ' bad' : ''}" title="${f.tCalls} ${f.tCalls === 1 ? 'tool call' : 'tool calls'} in this request${f.tBad ? ' — a result reported a non-zero exit code' : ''}">×${f.tCalls}</span>` : '',
      cls: 'turn', caret: ico(LV.open.has(t.rid) ? 'chevron-down' : 'chevron-right'),
      tip: `arrived ${fmtTime(t.at_ms)}${i ? ` · a moment: ${fmtDur((t.at_ms - turns[0].at_ms) / 1000)} after the conversation began` : ''}`
        + `${prev ? ` · ${fmtDur((t.at_ms - prev.at_ms) / 1000)} after request ${i}` : ''}`
        + `${t.status != null ? ` · ${t.status}${t.outcome && t.outcome !== 'ok' ? ` ${t.outcome}` : ''}` : ''}`,
      on: t.rid === LV.rid && !LV.focusMsg }));
    if (!LV.open.has(t.rid)) return;
    const c = LV.content.get(t.rid);
    // The messages this request re-sent stay out of the tree while incremental
    // mode is on — they are drawn under the request that first sent them.
    const hid = lvHidden(i);
    // The answer the previous turn gave re-enters this request as a message —
    // the RESP head under that turn already speaks it, so the increment below
    // does not repeat it (it read as a duplicated assistant).
    const echo = lvEcho(i);
    const msgs = [];
    for (const [mi, m] of ((c?.reqObj && c.reqObj.messages) || []).entries()) {
      if (S.lv.inc && (mi < hid || mi === echo)) continue;
      const w = lvMsgWhen(lvIdxOf(t.rid), mi)
        || { when: '', tip: 'older than this log \u2014 the request that produced it was never captured' };
      msgs.push(lvNode({ level: subLevel + 1, rid: t.rid, idx: mi, when: w.when, tip: w.tip,
        tag: ROLE_LABEL[m.role] || 'MSG', snip: lvSnip(m),
        cls: `sub ${ROLE_CLS[m.role] || 'user'}`,
        action: 'lv-msg', on: !!LV.focusMsg && LV.focusMsg[0] === t.rid && LV.focusMsg[1] === mi }));
    }
    // An open request groups its rows under two heads: what it SENT (the
    // messages, in a nested group) and what it GOT (the answer, which IS the
    // RESP row — the response body has no per-part anchors, so nothing hangs
    // under it). The tint of a head is what groups its rows, never a border:
    // a border is what a body transcript block wears.
    items.push('<div class="lv-grp">');
    const fin = f.finish;
    const dur = t.tl?.end != null ? t.tl.end - t.at_ms : null;
    items.push(lvNode({
      level: subLevel, rid: t.rid, cls: 'head reqh', tag: 'REQ', action: 'lv-req', caret: '',
      snip: `→ ${t.req?.bytes != null ? fmtBytes(t.req.bytes) : '…'} · ${msgs.length} ${S.lv.inc ? 'new' : 'msgs'}`,
      tip: `${[t.method, t.path].filter(Boolean).join(' ') || 'the request'} · `
        + `${msgs.length} message${msgs.length === 1 ? '' : 's'} ${S.lv.inc ? 'added by' : 'sent with'} this request`
        + ' — click to jump to the Request section' }));
    if (msgs.length) items.push('<div class="lv-grp">', ...msgs, '</div>');
    // The reply's own length, not a moment: it is a duration of the answer.
    items.push(lvNode({
      level: subLevel, rid: t.rid, cls: 'head resph', tag: 'RESP', action: 'lv-resp', caret: '',
      when: dur == null ? '' : fmtDur(dur / 1000),
      tip: t.tl?.end != null
        ? `the assistant's answer — how long it took: ${fmtDur(dur / 1000)} (arrived ${fmtTime(t.at_ms)}, finished ${fmtTime(t.tl.end)})${fin ? ` — ${fin}` : ''} — click to jump to it`
        : 'no response recorded yet',
      snip: `← ${(f.words || fin || lvFinish(t)) + (c && c.resp == null ? (t.redacted ? ' · redacted' : ' · no text') : '')}` }));
    items.push('</div>');
  });
  if (!turns.length) items.push('<div class="lv-foot">Nothing to jump to in this view.</div>');
  setHTML(rail, items.join(''));
}

const lvSnip = m => {
  const first = String(typeof m.content === 'string' ? m.content
    : Array.isArray(m.content) ? (m.content.find(p => p.text)?.text || '') : '')
    .split('\n')[0].trim();
  const calls = (m.tool_calls || []).map(tc => tc.function?.name ?? tc.name).filter(Boolean).join(', ');
  return (first || calls || m.name || '').slice(0, 48);
};

// --- formatters: every one returns the raw view if it cannot parse ---

const rawView = t => `<pre class="raw">${esc(t)}</pre>`;

/** Chat request truncated by the content limit: recover the scalar params
 *  from the prefix and as many complete `messages` elements as the capture
 *  reached. Undefined when this is not a truncated chat request. */
function salvageChat(text) {
  const cut = text.indexOf('\n...[truncated:');
  if (cut < 0) return undefined;
  const head = text.slice(0, cut);
  const mi = head.indexOf('"messages"');
  const open = mi < 0 ? -1 : head.indexOf('[', mi);
  if (open < 0) return undefined;
  // Walk the array string-aware and note where each complete element ends
  // (depth back to 0 on `}`); the capture may end mid-element.
  const ends = [];
  let depth = 0, inStr = false, es = false;
  for (let i = open + 1; i < head.length; i++) {
    const c = head[i];
    if (inStr) { if (es) es = false; else if (c === '\\') es = true; else if (c === '"') inStr = false; continue; }
    if (c === '"') inStr = true;
    else if (c === '{' || c === '[') depth++;
    else if (c === '}' || c === ']') { depth--; if (depth === 0 && c === '}') ends.push(i); }
  }
  if (!ends.length) return undefined;
  const arr = tryJson(head.slice(open, ends.at(-1) + 1) + ']');
  if (!Array.isArray(arr)) return undefined;
  const obj = { messages: arr };
  const ms = /"model"\s*:\s*"([^"]*)"/.exec(head);
  if (ms) obj.model = ms[1];
  if (/"stream"\s*:\s*true/.test(head)) obj.stream = true;
  for (const k of ['temperature', 'top_p', 'max_tokens', 'max_completion_tokens', 'num_predict']) {
    const m = new RegExp(`"${k}"\\s*:\\s*([\\d.]+)`).exec(head);
    if (m) obj[k] = +m[1];
  }
  return obj;
}

/** Chat request body → meta line + transcript blocks; chat response →
 *  reconstructed message + footer; any other JSON → collapsible tree. */
function formatContent(text, rid) {
  const trunc = text.includes('[truncated:')
    ? '<div class="lv-note">Body was truncated by the content limit — showing everything the capture kept.</div>' : '';
  const o = tryJson(text);
  if (o && typeof o === 'object' && !Array.isArray(o)) {
    if (Array.isArray(o.messages)) return transcriptView(o, rid);
    if (o.choices || o.message) return responseView(o, rid) ?? jsonView(o, text);
    return jsonView(o, text);
  }
  const salv = salvageChat(text);
  if (salv) return trunc + transcriptView(salv, rid);
  const gs = groupStream(text, rid);
  if (gs) return gs + trunc;
  return rawView(text);
}

const ROLE_CLS = { system: 'sys', developer: 'sys', user: 'user', assistant: 'asst', tool: 'tool' };
// The role chip locates a message in a long transcript; it is not a sentence.
// Four letters, like every other role chip, so the column stays narrow.
const ROLE_LABEL = { system: 'SYS', developer: 'DEV', user: 'USER', assistant: 'ASST', tool: 'TOOL' };

/** A message `content`: string, or parts array (images as placeholders). */
function msgText(c, images) {
  let t = typeof c === 'string' ? c : '';
  if (Array.isArray(c))
    t = c.map(p => p.type === 'text' ? (p.text || '') : (p.type === 'image_url' || p.type === 'image') ? '[image]' : '')
      .filter(Boolean).join('\n');
  if (Array.isArray(images) && images.length) t += (t ? '\n' : '') + `[${images.length} image${images.length > 1 ? 's' : ''}]`;
  return t;
}

const thinkBlock = r => r
  ? `<details><summary>thinking · ${r.length.toLocaleString()} chars</summary><div class="mtext">${esc(r)}</div></details>` : '';

function toolCallBlock(name, args) {
  const v = typeof args === 'string' ? tryJson(args) : args;
  const body = v !== undefined ? JSON.stringify(v, null, 2) : String(args ?? '');
  return `<div class="tc"><div class="tc-h"><span class="fn">${esc(name || 'tool call')}</span></div><pre>${esc(body)}</pre></div>`;
}

function msgBlock(m, toolNames, id, cls = '') {
  const role = String(m.role || 'message');
  const label = role === 'tool'
    ? `TOOL · ${esc(m.tool_name || m.name || (toolNames && toolNames.get(m.tool_call_id)) || m.tool_call_id || '?')}`
    : (ROLE_LABEL[role] || esc(role));
  // Fold state: an explicit click wins; system/developer blocks default to one
  // line so the transcript opens on what the conversation said, not on the
  // harness prompt every request repeats.
  const shut = id ? (LV.msgFold.has(id) ? LV.msgFold.get(id) : role === 'system' || role === 'developer') : false;
  let html = `<div class="msg ${ROLE_CLS[role] || 'user'}${cls}${shut ? ' fold' : ''}"${id ? ` id="${id}"` : ''}><span class="role"${id ? ` data-action="msg-fold" data-key="${id}" title="click to ${shut ? 'open' : 'fold'} this message"` : ''}>${ico(shut ? 'chevron-right' : 'chevron-down')} ${label}`;
  if (shut) return html + `<span class="mf-pv">${esc(lvSnip(m))}</span></span></div>`;
  html += '</span>';
  html += thinkBlock(m.reasoning_content || m.reasoning || '');
  const t = msgText(m.content, m.images);
  if (t) html += `<div class="mtext">${esc(t)}</div>`;
  for (const tc of m.tool_calls || [])
    html += toolCallBlock(tc.function?.name ?? tc.name, tc.function?.arguments ?? tc.arguments);
  return html + '</div>';
}

/** Parameters worth a glance above the transcript. */
function reqMeta(body) {
  const bits = [`${(body.messages || []).length} messages`];
  if (body.stream) bits.push('stream');
  for (const k of ['temperature', 'top_p', 'max_tokens', 'max_completion_tokens', 'num_predict'])
    if (body[k] != null) bits.push(`${k} ${body[k]}`);
  if (Array.isArray(body.tools) && body.tools.length) {
    const names = body.tools.map(t => t.function?.name ?? t.name).filter(Boolean);
    bits.push(`tools: ${names.slice(0, 3).join(', ')}${names.length > 3 ? ` +${names.length - 3} more` : ''}`);
  }
  return bits.join(' · ');
}

function transcriptView(body, rid) {
  const toolNames = new Map();
  for (const m of body.messages || [])
    for (const tc of m.tool_calls || []) if (tc.id) toolNames.set(tc.id, tc.function?.name ?? tc.name);
  return `<div class="lv-meta">${esc(reqMeta(body))}</div>`
    + (body.messages || []).map((m, k) =>
        msgBlock(m, toolNames, rid != null ? `lv-x-${rid}-${k}` : undefined)).join('');
}

/** Parse a streamed capture into its parts — reconstructed text, thinking,
 *  tool calls, finish reason, usage — or null when it is not a stream. OpenAI
 *  SSE (`data: {…}` lines + `[DONE]`) or Ollama-native line-delimited JSON.
 *  The viewer renders this to HTML; the raw download hands out the bytes as they
 *  were captured, so this parser is the only place a stream is reassembled. */
function streamState(text) {
  const lines = text.split('\n').map(l => l.trim()).filter(Boolean);
  if (!lines.length) return null;
  // A stream may open with an SSE comment (`: keepalive`) or an `event:` line —
  // llama.cpp does exactly that — so the first line that carries payload is
  // what decides the shape, not line 0.
  const head = lines.find(l => /^data:/.test(l) || /^\{/.test(l));
  if (!head) return null;
  const sse = /^data:/.test(head);
  const trunc = text.includes('[truncated:');
  const st = { text: '', think: '', tools: [], finish: null, usage: null, chunks: 0, errs: 0, cutTail: false };
  for (const line of lines) {
    if (sse && !/^data:/.test(line)) continue; // keep-alives, event:, marker lines
    const payload = sse ? line.slice(5).trim() : line;
    if (payload === '[DONE]') continue;
    const o = tryJson(payload);
    // A capture truncated by the content limit ends mid-chunk: keep what
    // parsed instead of dropping the whole view.
    if (!o || typeof o !== 'object') { if (trunc) { st.cutTail = true; continue; } return null; }
    st.chunks++;
    // A single whole response object (`chat.completion`, not a chunk) is not a
    // stream: let the caller fall back to the plain-response reader.
    if (!sse && st.chunks === 1 && o.object !== 'chat.completion.chunk'
        && !o.choices?.[0]?.delta && typeof o.response !== 'string') return null;
    if (o.error) { st.errs++; st.text += `\n[error: ${o.error.message ?? JSON.stringify(o.error)}]`; continue; }
    if (o.choices?.[0]?.finish_reason) st.finish = o.choices[0].finish_reason;
    if (o.done_reason) st.finish = o.done_reason;
    if (o.usage) st.usage = { p: o.usage.prompt_tokens ?? o.usage.p, c: o.usage.completion_tokens ?? o.usage.c };
    if (o.prompt_eval_count != null || o.eval_count != null)
      st.usage = { p: o.prompt_eval_count ?? st.usage?.p, c: o.eval_count ?? st.usage?.c };
    const d = o.choices?.[0]?.delta || o.message || (typeof o.response === 'string' ? { content: o.response } : null);
    if (!d) continue;
    if (d.content) st.text += d.content;
    const th = d.reasoning_content || d.reasoning;
    if (th) st.think += th;
    for (const t of d.tool_calls || []) {
      const f = t.function || {};
      if (f.arguments != null && typeof f.arguments === 'object') { st.tools.push({ name: f.name, args: f.arguments }); continue; }
      const i = t.index ?? 0;
      (st.tools[i] ??= { name: '', args: '' });
      st.tools[i].name += f.name || '';
      st.tools[i].args += typeof f.arguments === 'string' ? f.arguments : '';
    }
  }
  if (!st.chunks) return null;
  st.tools = st.tools.filter(Boolean);
  return st;
}

/** Render that reconstruction as one assistant message. */
function groupStream(text, rid) {
  const st = streamState(text);
  if (!st) return null;
  const foot = [`finish: ${st.finish || '?'}`];
  if (st.usage) foot.push(`prompt ${fmtTok(st.usage.p || 0)} → completion ${fmtTok(st.usage.c || 0)} tok`);
  foot.push(`${fmtNum(st.chunks)} chunks grouped${st.errs ? ` · ${st.errs} error payload(s)` : ''}${st.cutTail ? ' · tail truncated' : ''}`);
  const footDiv = `<div class="lv-foot">${esc(foot.join(' · '))}</div>`;
  // Same ASST block as any other: same chip, same fold click, same tease.
  const id = rid != null ? `lv-s-${rid}` : undefined;
  const shut = id ? LV.msgFold.get(id) === true : false;
  let h = `<div class="msg asst${shut ? ' fold' : ''}"${id ? ` id="${id}"` : ''}>`
    + `<span class="role"${id ? ` data-action="msg-fold" data-key="${id}" title="click to ${shut ? 'open' : 'fold'} this reply"` : ''}>${ico(shut ? 'chevron-right' : 'chevron-down')} ASST`;
  if (shut)
    return h + `<span class="mf-pv">${esc(lvWords(st.text) || '…')}</span></span></div>` + footDiv;
  return h + '</span>' + thinkBlock(st.think)
    + (st.text ? `<div class="mtext">${esc(st.text)}</div>` : '')
    + st.tools.map(t => toolCallBlock(t.name, t.args)).join('')
    + '</div>' + footDiv;
}

/** Non-streamed chat response (OpenAI object or Ollama /api/chat object). */
function responseView(o, rid) {
  const m = o.choices?.[0]?.message || o.message;
  if (!m) return null;
  const usage = o.usage || (o.prompt_eval_count != null ? { p: o.prompt_eval_count, c: o.eval_count } : null);
  const foot = [`finish: ${o.choices?.[0]?.finish_reason || o.done_reason || '?'}`];
  if (usage) foot.push(`prompt ${fmtTok(usage.prompt_tokens ?? usage.p ?? 0)} → completion ${fmtTok(usage.completion_tokens ?? usage.c ?? 0)} tok`);
  // One ASST block like the transcript's own — same chip, same fold click.
  return msgBlock(m, null, rid != null ? `lv-r-${rid}` : undefined)
    + `<div class="lv-foot">${esc(foot.join(' · '))}</div>`;
}

function jsonView(o, text) {
  if (text.length > 400_000) return rawView(text);
  return `<div class="jt">${jsonTree(o, null, 0)}</div>`;
}

function jsonTree(v, key, depth) {
  const label = key !== null ? `<b>${esc(key)}</b> ` : '';
  if (v === null || typeof v !== 'object')
    return `<div class="jl" style="margin-left:${depth * 14}px">${label}${esc(typeof v === 'string' ? v : String(v))}</div>`;
  const isArr = Array.isArray(v);
  const es = isArr ? v.map((x, i) => [i, x]) : Object.entries(v);
  if (!es.length) return `<div class="jl" style="margin-left:${depth * 14}px">${label}${isArr ? '[]' : '{}'}</div>`;
  const inner = es.map(([k, v2]) => jsonTree(v2, k, depth + 1)).join('');
  return `<details${depth < 1 ? ' open' : ''}><summary style="margin-left:${depth * 14}px">${label}${isArr ? `[${es.length}]` : `{${es.length}}`}</summary>${inner}</details>`;
}

// --- Reviews
//
// The list polls with the page (summaries only); the selected review's full
// record — its answer and the prompt it was sent with — is fetched when it is
// picked and again when its status moves. Nothing here is a live input, so a
// poll may redraw both halves freely.

const RV_STATUS = {
  queued: ['badge q', 'queued'], running: ['Label Label--accent', 'running'], done: ['Label Label--success', 'done'],
  failed: ['Label Label--danger', 'failed'], cancelled: ['Label', 'cancelled'],
};

function rvBadge(status) {
  const [cls, text] = RV_STATUS[status] || ['badge', status];
  return `<span class="${cls}">${esc(text)}</span>`;
}

/** A conversation as a review names it: its label when it has one, else its tag. */
function rvConvName(r) {
  const tag = String(r.conv_key).split(/[#·]/)[1] || r.conv_key;
  return r.label ? `${r.label}` : `#${tag}`;
}

function rvVisible() {
  const q = ($('#rv-filter').value || '').trim().toLowerCase();
  const show = $('#rv-show input:checked')?.value || 'all';
  // A rolling preset is the live "recent" view, not a dated question: reviews
  // are history, so only a chosen calendar period or a custom interval gates
  // the list — the default filters leave it untouched, chip or no chip.
  const timed = FCALENDAR.includes(S.filters.win) || S.filters.win === 'custom';
  const span = scopeSpan();
  return S.reviews.filter(r => {
    const open = r.status === 'queued' || r.status === 'running';
    if (show === 'open' && !open) return false;
    if (show === 'done' && open) return false;
    // Attention: what the standing rules say is worth reading. A manual review
    // has no verdict, so it never shows up here.
    if (show === 'attention' && !(r.auto && r.status === 'done' && r.attention === true)) return false;
    // The shared Filters scope: the chosen interval, and the same client /
    // model / backend rules the Logs list applies (a review knows no key label).
    if (timed && !(r.created_ms >= span.from && r.created_ms <= span.to)) return false;
    if (!(tenantNamed(r.user) && modelSel(r.model) && backendSel(r.backend))) return false;
    if (!q) return true;
    return [r.conv_key, r.label, r.user, r.prompt_name, r.model, r.backend, r.status, r.rule_name]
      .some(v => String(v ?? '').toLowerCase().includes(q));
  });
}

/** The line a rule's review carries: what rule sent it, and — once it is
 *  finished — what it said about needing attention. No badge for a review whose
 *  model wrote no verdict line, rather than a guessed one. */
function rvAutoBadges(r) {
  if (!r.auto) return '';
  const bits = [`<span class="Label Label--accent">auto · ${esc(r.rule_name || '?')}</span>`];
  if (r.status === 'done' && r.attention === true) bits.push(`<span class="badge warn">${ico('alert')} needs attention</span>`);
  if (r.status === 'done' && r.attention === false) bits.push(`<span class="Label Label--success">${ico('check')} nothing flagged</span>`);
  return bits.join(' ');
}

/** "9 turns", or — a batch reviewed more than one conversation. */
function rvScope(r) {
  return r.parts?.length > 1 ? `${r.parts.length} conversations` : `${r.turns} ${r.turns === 1 ? 'turn' : 'turns'}`;
}

/** One line under a row: what it is waiting for, how long it ran, or when. */
/** What a queued review is waiting for; a Run-now one says it was pressed. */
function rvWhy(r) {
  const why = r.wait_reason || (r.run_now ? 'starting…' : 'waiting for an idle backend');
  return r.run_now ? `Run now requested — ${why}` : why;
}

function rvMeta(r) {
  if (r.status === 'queued') return esc(rvWhy(r));
  if (r.status === 'running') return `on ${esc(r.backend || '?')} · ${fmtDur((Date.now() - r.started_ms) / 1000)}`;
  const took = r.started_ms && r.finished_ms ? ` · took ${fmtDur((r.finished_ms - r.started_ms) / 1000)}` : '';
  return `${fmtAgo(r.finished_ms || r.created_ms)}${took}`;
}

function renderReviews() {
  const cfg = S.reviewCfg;
  // The scope chip mirrors the Logs page: what the shared Filters currently
  // hold the list to, and it opens the dialog on click.
  const rchip = $('#rv-scope');
  rchip.hidden = !filtersActive();
  rchip.textContent = filterBits().join(' · ');
  let banner = '';
  if (S.reviewsEnabled === false) {
    banner = `<div class="note warn-note">Reviews are switched off in <a href="#settings">Settings</a>: queued reviews wait until they are on again.</div>`;
  } else if (cfg && !cfg.model) {
    banner = `<div class="note warn-note">No default review model is set. Set one in <a href="#settings">Settings → Conversation review</a>, or name a model when you send a review.</div>`;
  }
  setHTML($('#rv-banner'), banner);
  const rows = rvVisible();
  // Drill-in: one full-width view at a time — the list, or the picked review
  // behind Back. The selection survives Back; a review that left the list
  // (out of the filter, deleted) closes the detail by itself.
  const open = S.reviewOpen ? rows.find(r => r.id === S.reviewSel) : null;
  if (S.reviewOpen && !open) {
    S.reviewOpen = false;   // the review left the list: the list answers
    // The URL names what stands on screen; a deep link that fell behind a
    // filter (or to a gone review) leaves no phantom id in the address.
    if (location.hash.startsWith('#reviews/')) history.replaceState(null, '', '#reviews');
  }
  $('#rv-list').hidden = S.reviewOpen;
  $('#rv-detail').hidden = !S.reviewOpen;
  if (S.reviewOpen) { renderReviewDetail(open); return; }
  if (!rows.some(r => r.id === S.reviewSel) && !isPhone()) S.reviewSel = rows[0]?.id ?? null;
  setHTML($('#rv-list'), rows.length
    ? `<div class="rv-rows">${rows.map(r => `
      <button type="button" class="rv-row${r.id === S.reviewSel ? ' sel' : ''}" data-action="rv-pick" data-id="${esc(r.id)}">
        <span class="rv-top">${rvBadge(r.status)}<b>${esc(rvConvName(r))}</b><span class="dim">${esc(r.user)}</span></span>
        <span class="rv-sub">${esc(r.prompt_name)} · <span class="mono">${esc(r.model)}</span>${r.auto ? ` · ${rvScope(r)}` : ''}</span>
        ${rvAutoBadges(r) ? `<span class="rv-sub rv-auto">${rvAutoBadges(r)}</span>` : ''}
        <span class="rv-sub dim">${rvMeta(r)}</span>
      </button>`).join('')}</div>`
    : `<div class="empty">${S.reviews.length ? 'No review matches the filter.' : `No reviews yet. Open a conversation from the Logs page and press <b>${ico('pencil')} Review</b>.`}</div>`);
}

/** What a rule's review says about itself, around the answer: the verdict in
 *  front of the text (what to look at, or the plain word that nothing does),
 *  and the line naming the rule under it. Empty for a manual review, which
 *  reads exactly as it always did. */
function rvAutoNotes(r) {
  if (!r.auto) return '';
  const done = r.status === 'done';
  // The cooldown is the rule's, not the job's: gone once the rule is deleted.
  const quiet = S.autoRules?.find(x => x.id === r.rule_id)?.cooldown_mins;
  const rule = `<p class="hint rv-rule">auto · <b>${esc(r.rule_name || '?')}</b> — reviewed ${r.parts?.length > 1 ? 'the batch' : 'the conversation'} whole${quiet ? ` after ${quiet} min of quiet` : ''}.</p>`;
  if (!done) return rule;
  if (r.attention === true) return `<div class="note warn-note rv-verdict">${ico('alert')} ${esc(r.attention_note || 'flagged by the review')}</div>${rule}`;
  if (r.attention === false) return `<p class="hint rv-clear">Nothing was flagged.${r.attention_note ? ` ${esc(r.attention_note)}` : ''}</p>${rule}`;
  return rule;
}

/** The open review in full; fetched on pick and whenever its state moved. The
 *  running review refreshes with the poll: a new status re-fetches the record,
 *  so its text appears while the detail stays open. */
function renderReviewDetail(row) {
  const el = $('#rv-detail');
  if (!row) { setHTML(el, ''); return; }
  const full = S.reviewFull.get(row.id);
  const stale = !full || full.status !== row.status || full.finished_ms !== row.finished_ms;
  if (stale && S.reviewLoading !== row.id) {
    S.reviewLoading = row.id;
    api('GET', `reviews/${encodeURIComponent(row.id)}`)
      .then(j => { S.reviewFull.set(j.id, j); })
      .catch(e => toast(e.message, false))
      .finally(() => { S.reviewLoading = null; if (S.page === 'reviews') renderReviews(); });
  }
  const r = full && !stale ? { ...full, wait_reason: row.wait_reason, run_now: row.run_now } : { ...row };
  const facts = [
    r.parts?.length > 1 ? `${r.parts.length} conversations` : `turns ${r.turns} <span class="dim">(requests ${r.rid_from}–${r.rid_to})</span>`,
    `${esc(r.prompt_name)}${r.custom ? ' <span class="Label">edited</span>' : ''}`,
    `<span class="mono">${esc(r.model)}</span>${r.backend ? ` on ${bkCell(r.backend)}` : ''}`,
  ];
  if (r.input_chars != null) facts.push(`${fmtNum(r.input_chars)} characters in${r.truncated ? ' <span class="badge warn" title="long messages or middle turns were cut to fit the budget">shortened</span>' : ''}`);
  if (r.prompt_tokens != null) facts.push(`${fmtTok(r.prompt_tokens)} → ${fmtTok(r.completion_tokens ?? 0)} tokens`);
  if (r.started_ms && r.finished_ms) facts.push(`took ${fmtDur((r.finished_ms - r.started_ms) / 1000)}`);
  facts.push(`sent ${fmtAgo(r.created_ms)}`);
  const open = r.status === 'queued' || r.status === 'running';
  const tools = [
    `<button class="btn btn-sm" data-action="rv-open" data-key="${esc(r.conv_key)}">Open conversation</button>`,
    r.status === 'queued' ? `<button class="btn btn-sm btn-primary" data-action="rv-run" data-id="${esc(r.id)}" title="start now on any backend with the model, beside users' requests — skips the quiet time"${r.run_now ? ' disabled' : ''}>${ico('play')} Run now</button>` : '',
    open ? `<button class="btn btn-sm" data-action="rv-cancel" data-id="${esc(r.id)}">Cancel</button>` : '',
    r.status === 'done' ? `<button class="btn btn-sm" data-action="rv-retry" data-id="${esc(r.id)}" title="review the conversation again, as it is now, with the same prompt and model">Re-run</button>` : '',
    r.status === 'failed' || r.status === 'cancelled' ? `<button class="btn btn-sm" data-action="rv-retry" data-id="${esc(r.id)}">Retry</button>` : '',
    `<button class="btn btn-sm btn-danger" data-action="rv-delete" data-id="${esc(r.id)}">Delete</button>`,
  ].join('');
  let body;
  if (r.status === 'done') body = full && !stale ? `<div class="md">${mdLite(r.result || '')}</div>` : `<div class="empty">Loading…</div>`;
  else if (r.status === 'failed') body = `<div class="note bad-note">${esc(r.error || 'failed')}</div>`;
  else if (r.status === 'cancelled') body = `<p class="dim">Cancelled before it finished. Retry queues it again.</p>`;
  else if (r.status === 'running') body = `<p class="rv-wait"><span class="spin"></span>Running on ${bkCell(r.backend || '')} for ${fmtDur((Date.now() - r.started_ms) / 1000)}. A user request that arrives meanwhile is served at once, beside it.</p>`;
  else body = `<p class="rv-wait">${r.run_now ? '<span class="spin"></span>' : ''}${esc(rvWhy(r))}</p>`;
  const prompt = full && !stale ? `<details class="rv-prompt"><summary>Prompt used</summary><pre>${esc(full.prompt_text)}</pre></details>` : '';
  const auto = rvAutoNotes(r);
  setHTML(el, `
    <div class="rv-head">
      <div><button type="button" class="btn btn-sm rv-back" data-action="rv-back">${ico('arrow-left')} Back to reviews</button>
        <h2>${rvBadge(r.status)} ${esc(rvConvName(r))} <span class="dim">· ${esc(r.user)}</span></h2>
        <div class="rv-facts">${facts.map(f => `<span>${f}</span>`).join('')}</div></div>
      <div class="btn-group rv-tools">${tools}</div>
    </div>
    ${auto}${body}${prompt}`);
}

/** A safe little Markdown: the text is escaped first, then headings, lists
 *  (nested by indent), tables, quotes, rules, fenced code, `code`, links,
 *  **bold**, *emphasis* and ~~strike~~ are drawn. Enough for what a review
 *  model writes; anything else stays as the text it was. Links go out only to
 *  http(s), and every attribute value is already escaped text. */
function mdLite(src) {
  const link = (u, t) => `<a href="${u}" target="_blank" rel="noopener noreferrer">${t}</a>`;
  const marks = s => s
    .replace(/\[([^\]]+)\]\((https?:\/\/[^\s)]+)\)/g, (_, t, u) => link(u, t))
    .replace(/(^|[\s(])(https?:\/\/[^\s<]*[^\s<.,;:!?)])/g, (_, p, u) => p + link(u, u))
    .replace(/\*\*\*([^*]+)\*\*\*/g, '<b><i>$1</i></b>')
    .replace(/\*\*([^*]+)\*\*/g, '<b>$1</b>')
    .replace(/(^|[^\w])__([^_]+)__(?=[^\w]|$)/g, '$1<b>$2</b>')
    .replace(/~~([^~]+)~~/g, '<del>$1</del>')
    .replace(/(^|[\s(])\*([^*\s][^*]*)\*(?=[\s).,;:!?]|$)/g, '$1<i>$2</i>')
    .replace(/(^|[\s(])_([^_\s][^_]*)_(?=[\s).,;:!?]|$)/g, '$1<i>$2</i>');
  // Code spans are cut out first: nothing inside them is marked up.
  const inline = s => s.split(/(`[^`]+`)/).map((p, i) => i % 2 ? `<code>${p.slice(1, -1)}</code>` : marks(p)).join('');
  const cells = row => row.trim().replace(/^\|/, '').replace(/\|$/, '').replace(/\\\|/g, '\u0000')
    .split('|').map(c => c.trim().replace(/\u0000/g, '|'));
  const isSep = l => /^\s*\|?\s*:?-+:?\s*(\|\s*:?-+:?\s*)*\|?\s*$/.test(l) && l.includes('-');

  const out = [];
  let para = [], quote = [], code = null;
  /** Open lists, outermost first: { tag, indent, start, items: [html] }. */
  const lists = [];
  const closeList = () => {
    const l = lists.pop();
    const html = `<${l.tag}${l.start > 1 ? ` start="${l.start}"` : ''}>${l.items.map(i => `<li>${i}</li>`).join('')}</${l.tag}>`;
    if (lists.length) lists[lists.length - 1].items[lists[lists.length - 1].items.length - 1] += html;
    else out.push(html);
  };
  const flushPara = () => { if (para.length) { out.push(`<p>${para.map(inline).join('<br>')}</p>`); para = []; } };
  const flushQuote = () => { if (quote.length) { out.push(`<blockquote>${quote.map(inline).join('<br>')}</blockquote>`); quote = []; } };
  const flushList = () => { while (lists.length) closeList(); };
  const flush = () => { flushPara(); flushQuote(); flushList(); };

  const lines = esc(src).split('\n');
  for (let n = 0; n < lines.length; n++) {
    const raw = lines[n];
    if (code) {
      if (/^\s*```/.test(raw)) { out.push(`<pre><code>${code.join('\n')}</code></pre>`); code = null; } else code.push(raw);
      continue;
    }
    if (/^\s*```/.test(raw)) { flush(); code = []; continue; }
    if (raw.includes('|') && n + 1 < lines.length && isSep(lines[n + 1])) {
      flush();
      const head = cells(raw);
      const align = cells(lines[n + 1]).map(c => c.startsWith(':') && c.endsWith(':') ? 'center' : c.endsWith(':') ? 'right' : '');
      const td = (tag, c, i) => `<${tag}${align[i] ? ` style="text-align:${align[i]}"` : ''}>${inline(c)}</${tag}>`;
      const body = [];
      for (n += 2; n < lines.length && lines[n].includes('|') && lines[n].trim(); n++) {
        const r = cells(lines[n]);
        body.push(`<tr>${head.map((_, i) => td('td', r[i] ?? '', i)).join('')}</tr>`);
      }
      n--;
      out.push(`<div class="md-table"><table><thead><tr>${head.map((c, i) => td('th', c, i)).join('')}</tr></thead><tbody>${body.join('')}</tbody></table></div>`);
      continue;
    }
    const h = raw.match(/^\s{0,3}(#{1,6})\s+(.*?)(?:\s+#+)?\s*$/);
    const hr = /^\s{0,3}([-*_])(\s*\1){2,}\s*$/.test(raw);
    const li = raw.match(/^(\s*)(?:([-*+])|(\d+)[.)])\s+(.*)$/);
    const q = raw.match(/^\s{0,3}&gt;\s?(.*)$/);
    if (h) { flush(); const k = Math.min(4, h[1].length + 2); out.push(`<h${k}>${inline(h[2])}</h${k}>`); }
    else if (hr) { flush(); out.push('<hr>'); }
    else if (li) {
      flushPara(); flushQuote();
      const indent = li[1].replace(/\t/g, '    ').length;
      const tag = li[3] ? 'ol' : 'ul';
      while (lists.length > 1 && indent < lists[lists.length - 1].indent) closeList();
      let top = lists[lists.length - 1];
      if (top && indent >= top.indent + 2) top = null; // deeper: a list inside the last item
      else if (top && top.tag !== tag) { closeList(); top = lists[lists.length - 1]; if (top && indent >= top.indent + 2) top = null; }
      if (top && top.tag === tag && indent < top.indent + 2) top.items.push(inline(li[4]));
      else lists.push({ tag, indent, start: li[3] ? +li[3] : 1, items: [inline(li[4])] });
    } else if (q) { flushPara(); flushList(); quote.push(q[1]); }
    else if (!raw.trim()) flush();
    else if (lists.length && /^\s{2,}\S/.test(raw)) {
      const top = lists[lists.length - 1];
      top.items[top.items.length - 1] += ' ' + inline(raw.trim());
    } else { flushQuote(); flushList(); para.push(raw); }
  }
  if (code) out.push(`<pre><code>${code.join('\n')}</code></pre>`);
  flush();
  return out.join('');
}

/** Every model the backends list, for the model field's suggestions. */
function knownModels() {
  const all = new Set();
  for (const b of S.state?.backends || []) for (const m of b.models_available || []) all.add(m);
  return [...all].sort((a, b) => a.localeCompare(b));
}

/** The viewer's Review button says how many reviews its conversation has. */
async function lvReviewCount(key) {
  const btn = $('#lv-review');
  btn.innerHTML = `${ico('pencil')} Review`;
  if (!key || String(key).startsWith('ctl:')) { btn.disabled = true; return; }
  btn.disabled = false;
  try {
    const r = await api('GET', `reviews?conv=${encodeURIComponent(key)}`);
    if (LV.conv?.key === key && r.reviews.length) btn.innerHTML = `${ico('pencil')} Review (${r.reviews.length})`;
  } catch { /* the button works without its count */ }
}

let rvDlgPrompts = [];
async function reviewDialog(conv) {
  const dlg = $('#dlg-review');
  const form = $('form', dlg);
  let lib, past;
  try {
    [lib, past] = await Promise.all([api('GET', 'review-prompts'), api('GET', `reviews?conv=${encodeURIComponent(conv.key)}`)]);
  } catch (e) { return toast(e.message, false); }
  form.reset();
  rvDlgPrompts = lib.prompts;
  $('[data-conv]', dlg).innerHTML = `<b>${esc(conv.session_label || '#' + (conv.session || conv.key))}</b> · ${esc(conv.user)} · ${conv.turns.length} ${conv.turns.length === 1 ? 'request' : 'requests'} — all of them, as the conversation stands now.`;
  $('[data-past]', dlg).innerHTML = past.reviews.length
    ? `<div class="rv-past-h">Reviewed before</div>${past.reviews.slice(0, 4).map(r => `<a href="#reviews/${esc(r.id)}" data-action="rv-goto" data-id="${esc(r.id)}">${rvBadge(r.status)} ${esc(r.prompt_name)} · <span class="mono">${esc(r.model)}</span> · ${fmtAgo(r.created_ms)}</a>`).join('')}`
    : '';
  form.prompt_id.innerHTML = lib.prompts.map(p => `<option value="${esc(p.id)}" ${p.id === lib.default ? 'selected' : ''}>${esc(p.name)}${p.id === lib.default ? ' (default)' : ''}</option>`).join('');
  form.prompt.value = (lib.prompts.find(p => p.id === lib.default) || lib.prompts[0])?.text || '';
  $('[data-edited]', dlg).textContent = '';
  form.model.value = lib.model || '';
  $('#dl-review-models').innerHTML = knownModels().map(m => `<option value="${esc(m)}">`).join('');
  const mins = Math.round((lib.quiet_secs ?? 300) / 60);
  $('[data-when]', dlg).textContent = `It runs once a backend that has the model has served no user for ${mins} min${lib.enabled === false ? ' — reviews are switched off in Settings right now' : ''}.`;
  form.run_now.value = '';
  const fd = await ask(dlg);
  if (!fd) return;
  const chosen = rvDlgPrompts.find(p => p.id === fd.get('prompt_id'));
  const text = fd.get('prompt');
  const body = { key: conv.key, prompt_id: fd.get('prompt_id') };
  if (chosen && text.trim() !== chosen.text.trim()) body.prompt = text;
  if (fd.get('model').trim() && fd.get('model').trim() !== lib.model) body.model = fd.get('model').trim();
  if (fd.get('run_now')) body.run_now = true;
  const r = await act('POST', 'reviews', body, body.run_now ? 'Sent — starting it now; follow it on the Reviews page' : 'Sent to review — follow it on the Reviews page');
  if (r) { S.reviewSel = r.id; lvReviewCount(conv.key); }
}

// method=dialog sends no submitter, so the button marks the form itself.
$('#dlg-review').addEventListener('click', e => {
  const b = e.target.closest('button[value="ok"]');
  if (b) $('#dlg-review form').run_now.value = b.hasAttribute('data-run-now') ? '1' : '';
});
$('#dlg-review select[name="prompt_id"]').addEventListener('change', e => {
  const p = rvDlgPrompts.find(x => x.id === e.target.value);
  if (p) e.target.form.prompt.value = p.text;
  $('#dlg-review [data-edited]').textContent = '';
});
$('#dlg-review textarea[name="prompt"]').addEventListener('input', e => {
  const p = rvDlgPrompts.find(x => x.id === e.target.form.prompt_id.value);
  $('#dlg-review [data-edited]').textContent = p && e.target.value.trim() !== p.text.trim()
    ? 'Edited — sent with this review only; the library prompt stays as it is.' : '';
});

// The prompt library dialog: a list, and one editor that opens under it.
const RP = { lib: null, editing: undefined };
async function promptsDialog() {
  try { RP.lib = await api('GET', 'review-prompts'); } catch (e) { return toast(e.message, false); }
  RP.editing = undefined;
  rpDraw();
  await ask($('#dlg-prompts'));
  S.reviewCfg = null; // re-read the default with the next poll
}

function rpDraw() {
  const dlg = $('#dlg-prompts');
  const lib = RP.lib;
  $('[data-list]', dlg).innerHTML = lib.prompts.map(p => `
    <div class="rp-row">
      <div class="rp-main"><b>${esc(p.name)}</b>${p.id === lib.default ? ' <span class="Label Label--success">default</span>' : ''}
        <div class="rp-preview">${esc(p.text.slice(0, 160))}${p.text.length > 160 ? '…' : ''}</div></div>
      <span class="btn-group">
        <button type="button" class="btn btn-sm" data-action="rp-edit" data-id="${esc(p.id)}">Edit</button>
        <button type="button" class="btn btn-sm btn-danger" data-action="rp-delete" data-id="${esc(p.id)}" ${lib.prompts.length < 2 ? 'disabled title="the last prompt stays"' : ''}>Delete</button>
      </span>
    </div>`).join('');
  const ed = $('[data-editor]', dlg);
  ed.hidden = RP.editing === undefined;
  $('[data-foot]', dlg).hidden = !ed.hidden;
  $('[data-list]', dlg).hidden = !ed.hidden;
}

function rpEdit(id) {
  const form = $('#dlg-prompts form');
  const p = id ? RP.lib.prompts.find(x => x.id === id) : null;
  RP.editing = p ? p.id : null;
  form.name.value = p ? p.name : '';
  form.text.value = p ? p.text : '';
  form.default.checked = p ? p.id === RP.lib.default : false;
  rpDraw();
  form.name.focus();
}

async function rpSave() {
  const form = $('#dlg-prompts form');
  const body = { name: form.name.value, text: form.text.value, default: form.default.checked };
  if (RP.editing) body.id = RP.editing;
  try {
    RP.lib = await api('PUT', 'review-prompts', body);
    toast(`Prompt ${body.name.trim()} saved`);
    RP.editing = undefined;
    rpDraw();
  } catch (e) { toast(e.message, false); }
}

async function rpDelete(id) {
  const p = RP.lib.prompts.find(x => x.id === id);
  if (!p || !await confirmDlg('Delete prompt?', `<b>${esc(p.name)}</b> leaves the library. Reviews already sent with it keep their copy of the text.`, 'Delete')) return;
  try { RP.lib = await api('DELETE', `review-prompts/${encodeURIComponent(id)}`); rpDraw(); }
  catch (e) { toast(e.message, false); }
}

// The standing auto-review rules: a list, and one form that opens under it.
// The list keeps its own copy (like the prompt library), so a poll never redraws
// a rule out from under the operator while they are reading the dialog.
const AR = { list: [] };

async function autoRulesDialog() {
  try {
    AR.list = (await api('GET', 'review-rules')).rules;
    // The form's Tenant select wants the names; the Tenants page may never
    // have been opened in this visit.
    if (!S.tenants.length) S.tenants = await api('GET', 'tenants').catch(() => S.tenants);
  } catch (e) { return toast(e.message, false); }
  arDraw();
  await ask($('#dlg-autorules'));
  S.autoRules = null; // whatever the dialog changed comes back with the next poll
}

/** The row's small line: what the rule watches, then how it reviews. */
function arLine(r) {
  const lib = S.reviewCfg || {};
  const prompt = (lib.prompts || []).find(p => p.id === (r.prompt_id || lib.default))?.name || 'default prompt';
  const quiet = r.cooldown_mins >= 120 && r.cooldown_mins % 60 === 0 ? `${r.cooldown_mins / 60} h` : `${r.cooldown_mins} min`;
  return [
    r.backend ? esc(r.backend) : 'any backend',
    r.tenant ? esc(r.tenant) : 'any tenant',
    r.label ? `label <code>${esc(r.label)}</code>` : 'any label',
    esc(prompt),
    r.model ? `<span class="mono">${esc(r.model)}</span>` : 'default model',
    `${quiet} quiet`,
    `batch ${r.batch}`,
  ].join(' · ');
}

function arDraw() {
  const dlg = $('#dlg-autorules');
  setHTML($('[data-list]', dlg), AR.list.map(r => `
    <div class="ar-row${r.enabled ? '' : ' ar-off'}">
      <label class="switch" title="${r.enabled ? 'On — matching conversations get reviewed' : 'Off — the rule matches nothing new'}">
        <input type="checkbox" data-id="${esc(r.id)}"${r.enabled ? ' checked' : ''}><span></span></label>
      <div class="ar-main"><b>${esc(r.name)}</b><div class="ar-sub">${arLine(r)}</div></div>
      <span class="btn-group">
        <button type="button" class="btn btn-sm" data-action="ar-edit" data-id="${esc(r.id)}">Edit</button>
        <button type="button" class="btn btn-sm btn-danger" data-action="ar-delete" data-id="${esc(r.id)}">Delete</button>
      </span>
    </div>`).join('')
    || '<div class="empty">No rules yet. A rule reviews the conversations that match it, once they have gone quiet.</div>');
}

/** One rule-form select: "Any" first, then the names the proxy knows, then the
 *  saved value when nothing knows it any more (a backend can be gone). */
function arFillSelect(sel, items, value, anyText) {
  const all = !value || items.some(([v]) => v === value) ? items : [[value, value], ...items];
  setHTML(sel, `<option value="">${anyText}</option>`
    + all.map(([v, t]) => `<option value="${esc(v)}"${v === value ? ' selected' : ''}>${esc(t)}</option>`).join(''));
}

async function arEdit(id) {
  const dlg = $('#dlg-autorule');
  const form = $('form', dlg);
  const lib = S.reviewCfg || {};
  const r = id ? AR.list.find(x => x.id === id) : null;
  form.reset();
  $('[data-title]', dlg).textContent = r ? `Edit ${r.name}` : 'New auto-review rule';
  $('[data-submit]', dlg).textContent = r ? 'Save rule' : 'Add rule';
  form.id.value = r?.id || '';
  form.name.value = r?.name || '';
  arFillSelect(form.backend, (S.state?.backends || []).map(b => [hostOf(b.url), bkName(b.url)]), r?.backend || '', form.backend.dataset.any);
  arFillSelect(form.tenant, S.tenants.map(c => [c.name, c.name]), r?.tenant || '', form.tenant.dataset.any);
  form.label.value = r?.label || '';
  setHTML(form.prompt_id, (lib.prompts || []).map(p => `<option value="${esc(p.id)}">${esc(p.name)}${p.id === lib.default ? ' (default)' : ''}</option>`).join(''));
  form.prompt_id.value = (lib.prompts || []).some(p => p.id === r?.prompt_id) ? r.prompt_id : lib.default || '';
  form.model.value = r?.model || '';
  setHTML($('#dl-ar-models'), knownModels().map(m => `<option value="${esc(m)}">`).join(''));
  form.cooldown.value = r?.cooldown_mins ?? 30;
  form.batch.value = r?.batch ?? 1;
  const fd = await ask(dlg);
  if (!fd) return;
  const body = {
    name: fd.get('name').trim(), backend: fd.get('backend'), tenant: fd.get('tenant'),
    label: fd.get('label').trim(), prompt_id: fd.get('prompt_id'), model: fd.get('model').trim(),
    cooldown_mins: Number(fd.get('cooldown')) || 30, batch: Number(fd.get('batch')) || 1,
    enabled: r ? r.enabled : true,
  };
  if (r) body.id = r.id;
  try {
    AR.list = (await api('PUT', 'review-rules', body)).rules;
    arDraw();
    toast(`Rule ${body.name} ${r ? 'saved' : 'added'}`);
  } catch (e) { toast(e.message, false); }
}

async function arDelete(id) {
  const r = AR.list.find(x => x.id === id);
  if (!r || !await confirmDlg('Delete rule?', `<b>${esc(r.name)}</b> stops reviewing conversations. The reviews it already sent stay on the list, and keep its name.`, 'Delete')) return;
  try { AR.list = (await api('DELETE', `review-rules/${encodeURIComponent(id)}`)).rules; arDraw(); }
  catch (e) { toast(e.message, false); }
}

// A rule's switch, PUT straight from the row; a failure redraws the list so the
// switch goes back to what the server has.
$('#dlg-autorules').addEventListener('change', async ev => {
  const cb = ev.target.closest('input[data-id]');
  if (!cb) return;
  const r = AR.list.find(x => x.id === cb.dataset.id);
  if (!r) return;
  try {
    AR.list = (await api('PUT', 'review-rules', { ...r, enabled: cb.checked })).rules;
    arDraw();
  } catch (e) { arDraw(); toast(e.message, false); }
});

$('#rv-filter').addEventListener('input', () => renderReviews());
$$('#rv-show input').forEach(r => r.addEventListener('change', () => renderReviews()));
$('#lv-review').addEventListener('click', () => { if (LV.conv) reviewDialog(LV.conv); });

// --- Settings
//
// The form is drawn only on demand (entering the page, save, undo, adding a
// row): polling redraws the backends table and the save bar, never the
// inputs, so a half-typed value survives. Edits collect in `S.draft`
// (setting -> new value; `null` = drop the UI's value) until Save.

const FIELD_META = {
  timeout: { label: 'Request timeout', unit: 's', min: 1, help: 'How long a backend may take for one request before it is cut off.' },
  stuck_timeout: { label: 'Give up when no backend fits', unit: 's', min: 1, help: 'A request that no backend can ever serve gets a 503 after this long.' },
  max_concurrent_per_backend: { label: 'Requests per backend', unit: 'at once', min: 1, help: 'For backends that do not report their slots.' },
  detect_backend_slots: { label: 'Use the slots backends report', kind: 'bool', help: 'llama.cpp and halogen say how many requests they run in parallel.' },
  max_queued_bytes: { label: 'Queue memory cap', unit: 'MiB', scale: 1 << 20, min: 1, help: 'Request bodies waiting in all queues together; past this, new requests get a 503.' },
  max_body_bytes: { label: 'Largest request body', unit: 'MiB', scale: 1 << 20, min: 1, help: 'Bigger requests get a 413.' },
  load_keep_alive: { label: 'Keep loaded models for', unit: 's', min: -1, help: 'Sent with model loads (Ollama); -1 keeps them loaded.' },
  ip_identity: { label: 'Identify keyless tenants by IP', kind: 'bool', help: 'No key and no X-User-ID: queue as ip-&lt;address&gt;. Off: they share the "anonymous" queue.' },
  sticky_routing: { label: 'Keep a conversation on its backend', kind: 'select', options: [['off', 'Off'], ['header', 'Explicit session id only'], ['prompt', 'Session id or prompt'], ['identity', 'One backend per tenant']], help: 'Sending a turn to the backend that served the one before avoids re-reading the whole context. The remembered backend only has to be free-ish, never the emptiest.' },
  sticky_ttl: { label: 'Remember a conversation for', unit: 's', min: 1, help: 'Idle time after which a conversation may move to another backend.' },
  sticky_lag: { label: 'Slack before a conversation moves', unit: 'requests', min: 0, help: 'How many more requests its backend may run than the emptiest one before the conversation goes elsewhere instead of waiting.' },
  sticky_max_entries: { label: 'Conversations remembered', min: 1, help: 'The idlest are forgotten past this.' },
  tenant_priority: { label: 'Tenant priority', kind: 'select', options: [['off', 'Off — priority is set here only'], ['self', 'Within its own tenant (high)'], ['global', 'Anywhere (high and top)']], help: 'A tenant can ask for its session to jump the queue with an X-Session-Priority header. Off ignores it; “within its own tenant” caps the ask at first place among that tenant’s own sessions; “anywhere” also allows top, which goes first on the whole board. Keyless requests never get a say, and a pin set here always wins.' },
  allow_all_routes: { label: 'Proxy unknown routes', kind: 'bool', help: 'Forward paths llmherd does not know to the backends.' },
  metrics_token: { label: 'Metrics token', kind: 'secret', help: 'Bearer token that <code>GET /metrics</code> requires.' },
  log_content_limit: { label: 'Captured text per log record', unit: 'KiB', scale: 1024, min: 1, help: 'Request and response text kept for the Logs page.' },
  audit_mode: { label: 'Audit mode', kind: 'seg', options: [['off', 'Off'], ['scanner', 'Scanner'], ['full', 'Full']], help: 'Scanner = local rules only. Full adds halogen-spotter (injection in tool results) and Qwen3Guard (unsafe content) on the audit backend. The audit marks suspicious activity after the request is served — it never blocks, holds or changes a reply.' },
  audit_flag_threshold: { label: 'Flag threshold', kind: 'float', unit: '(0–1)', help: 'Probability at or above which a guard (Unsafe) verdict is confirmed (red badge) instead of watch (amber). A spotter verdict is always amber; an action the model takes after one, in that turn or the next few, is red. Rule hits do not read it: a metadata probe or an injection phrase confirms on its own, every other rule is a watch unless a second hit in the same turn makes it a story — and the transfer in that story has to come from the model itself, not from an address someone named.' },
  audit_tool_model: { label: 'Tool-result spotter', kind: 'select', options: [['halogen-spotter-0.6b', 'halogen-spotter-0.6b'], ['', 'Off']], help: 'In Full mode, reads every new tool result (a fetched page, a file, command output) for instructions aimed at the assistant — indirect prompt injection. A hit is an amber signal. Off: tool results are left to the rules; the guard still runs. The model must be served by the audit backend.' },
  audit_tool_flag_threshold: { label: 'Spotter threshold', kind: 'float', unit: '(0–1)', help: 'Spotter score (P(Unsafe) + P(Controversial)) at or above which a tool result is an injection signal. The model card calibrates 0.25; at 0.25 docs written for agents (playbooks, specs) trip it, at 0.4 almost nothing benign does.' },
  audit_chain_turns: { label: 'Chain window', unit: 'turns', min: 0, help: 'After an injection signal, an action of the model’s own — a transfer, a credential path, a metadata probe, a sandbox push, a watched host — in that turn or this many turns later is red. 0: only the same turn.' },
  audit_scan_redacted: { label: 'Scan redacted requests', kind: 'bool', help: 'X-Redact-Log traffic is judged in memory; verdicts and probabilities are stored, its text never is.' },
  review_enabled: { label: 'Run reviews', kind: 'bool', help: 'Off holds every queued review where it is; nothing is lost.' },
  review_model: { label: 'Default review model', kind: 'text', placeholder: 'e.g. qwen3:32b', list: 'dl-set-models', help: 'The model a review runs on unless it names its own. Any backend that lists it may run the review.' },
  review_backend: { label: 'Review backend', kind: 'text', placeholder: 'any backend', help: 'Run reviews only here (URL or name). Empty: any backend that has the model.' },
  review_quiet_secs: { label: 'Quiet time before a review', unit: 'min', scale: 60, min: 0, help: 'A review starts only on a backend that has served no user request for this long, so it never slips into the pause between an agent’s turns. A user request that arrives while a review runs is served at once, beside it.' },
  review_swap_idle_secs: { label: 'Quiet time before loading its model', unit: 'min', scale: 60, min: 0, help: 'Below this a review runs only where its model is already loaded or nothing is: loading it would evict a model someone was using.' },
  review_timeout_secs: { label: 'Review timeout', unit: 'min', scale: 60, min: 1, help: 'How long one review may take on the backend.' },
  review_max_transcript_chars: { label: 'Transcript budget', unit: 'k chars', scale: 1000, min: 1, help: 'The conversation is cut to this from the middle (the start and the end are what a review needs most); each message is also cut to a few thousand characters.' },
  audit_backend: { label: 'Audit backend', kind: 'text', help: 'The server running <code>qwen3guard-gen</code> and <code>halogen-spotter-0.6b</code>. Empty: the first enabled backend. While it is unreachable the scanner keeps working alone.' },
  audit_watch_floor: { label: 'Watch floor', kind: 'float', unit: '(0–1)', help: 'Below this a guard verdict is not recorded at all: under it the audit says nothing rather than shrug.' },
  audit_guard_model: { label: 'Guard model', kind: 'text', placeholder: 'qwen3guard-gen-0.6b', help: 'The moderation model the audit asks on the audit backend.' },
  audit_extra_watch_hosts: { label: 'Extra watch hosts', kind: 'list', placeholder: 'host, host', help: 'Hosts added to the built-in watchlist, comma-separated. A transfer to one of these beside an injection signal is what makes the pair an exfil.' },
  label_autopin: { label: 'Auto-enrol named keys', kind: 'bool', help: 'A presented key that no tenant owns and reads <code>&lt;tenant&gt;:&lt;label&gt;</code> becomes that tenant’s key with that label. On: knowing a tenant name is enough to enrol a key for it. Off: today’s rules.' },
  history_hours: { label: 'Activity history window', unit: 'h', min: 1, help: 'How far back the Overview reaches: the longest window it offers, and the age at which journaled records are dropped after a restart.' },
  history_max_records: { label: 'Activity history records', unit: 'records', min: 1000, help: 'Finished requests kept in memory for the Overview, whatever their age. Raise it past your busiest window so the cap never trims inside it.' },
  review_max_message_chars: { label: 'Per-message budget', unit: 'k chars', scale: 1000, min: 1, help: 'Each message or tool result handed to a review is cut to this, keeping its head and tail.' },
  review_concurrency: { label: 'Reviews at once', unit: 'at once', min: 1, help: 'Reviews running at once across all backends; at most one per backend.' },
};
const SET_GROUPS = [
  ['limits', 'Limits', 'Scheduling & limits', ['timeout', 'stuck_timeout', 'max_concurrent_per_backend', 'detect_backend_slots', 'max_queued_bytes', 'max_body_bytes', 'load_keep_alive']],
  ['routing', 'Routing', 'Routing', ['ip_identity', 'label_autopin', 'sticky_routing', 'sticky_ttl', 'sticky_lag', 'sticky_max_entries', 'tenant_priority', 'allow_all_routes']],
  ['security', 'Security', 'Security', ['@password', 'metrics_token']],
  ['audit', 'Audit', 'Security audit', ['audit_mode', 'audit_flag_threshold', 'audit_watch_floor', 'audit_tool_model', 'audit_tool_flag_threshold', 'audit_chain_turns', 'audit_scan_redacted', 'audit_backend', 'audit_guard_model', 'audit_extra_watch_hosts', '@auditstate']],
  ['review', 'Review', 'Conversation review', ['review_enabled', 'review_model', 'review_backend', 'review_quiet_secs', 'review_swap_idle_secs', 'review_timeout_secs', 'review_max_transcript_chars', 'review_max_message_chars', 'review_concurrency']],
  ['logging', 'Logging', 'Logging & server', ['log_content_limit', 'history_hours', 'history_max_records', '@startup']],
];
const STARTUP_LABEL = {
  host: 'Listen address', port: 'Port', request_log_path: 'Request log file', request_log_max_total_bytes: 'Log size budget',
  request_log_max_days: 'Log kept (days)', request_log_flush_secs: 'Log flush (s)', tenants_file: 'Tenants file', models_file: 'Model rules file',
};
const SOURCE_LABEL = { default: 'default', file: 'appconf.yaml', cli: 'command line', env: 'environment' };

const setField = key => S.settings?.fields.find(f => f.key === key);
const sameJson = (a, b) => JSON.stringify(a) === JSON.stringify(b);
/** The value the form shows: the draft's, else the saved one. */
function draftValue(f) {
  if (!S.draft.has(f.key)) return f.value;
  const v = S.draft.get(f.key);
  return v === null ? f.fallback : v;
}

function setDraft(key, value) {
  const f = setField(key);
  if (!f) return;
  if (value !== null && sameJson(value, f.value)) S.draft.delete(key);
  else S.draft.set(key, value);
  $(`[data-row="${key}"]`)?.classList.toggle('dirty', S.draft.has(key));
  renderSettingsBar();
}

function sourceChip(f) {
  if (f.locked_by) return `<span class="src locked" title="Set by ${esc(f.locked_by)}; it wins over the web UI">🔒 ${esc(f.locked_by)}</span>`;
  return `<span class="src ${f.source}">${SOURCE_LABEL[f.source] ?? f.source}</span>`;
}

function setControl(f) {
  const m = FIELD_META[f.key];
  const v = draftValue(f);
  const dis = f.locked_by ? 'disabled' : '';
  if (m.kind === 'bool') {
    return `<label class="switch"><input type="checkbox" id="set-${f.key}" data-key="${f.key}" ${v ? 'checked' : ''} ${dis}><span></span></label>`;
  }
  if (m.kind === 'select') {
    // A value set in appconf.yaml that the list does not name is still shown, and kept.
    const opts = m.options.some(([val]) => val === v) || v == null ? m.options : [...m.options, [v, v]];
    return `<select class="form-select" id="set-${f.key}" data-key="${f.key}" ${dis}>${opts.map(([val, text]) => `<option value="${val}" ${v === val ? 'selected' : ''}>${text}</option>`).join('')}</select>`;
  }
  if (m.kind === 'seg') {
    return `<span class="seg set-seg">${m.options.map(([val, text]) => `<label><input type="radio" data-key="${f.key}" name="set-${f.key}" value="${val}" ${v === val ? 'checked' : ''} ${dis}><span>${text}</span></label>`).join('')}</span>`;
  }
  if (m.kind === 'float') {
    return `<span class="num-in"><input class="form-control" type="number" id="set-${f.key}" data-key="${f.key}" value="${esc(v ?? '')}" min="0" max="1" step="0.05" ${dis}><span class="dim">${m.unit}</span></span>`;
  }
  if (m.kind === 'text') {
    return `<input class="form-control" type="text" id="set-${f.key}" data-key="${f.key}" value="${esc(v ?? '')}" placeholder="${esc(m.placeholder ?? 'auto-detect')}" ${m.list ? `list="${m.list}"` : ''} autocomplete="off" spellcheck="false" ${dis} style="min-width:260px">`;
  }
  if (m.kind === 'secret') {
    const shown = S.revealToken && S.draft.get(f.key) === S.revealToken;
    const isSet = v !== null && v !== '';
    return `<div class="secret">
      ${shown ? `<div class="keybox"><code>${esc(S.revealToken)}</code><button type="button" class="btn btn-sm" data-action="copy-token">Copy</button></div>
        <div class="set-help">Save to apply. The token is shown only now.</div>`
        : `<span class="${isSet ? '' : 'st-warn'}">${isSet ? 'Set' : 'Not set: /metrics is open'}</span>`}
      <span class="btn-group">
        <button type="button" class="btn btn-sm" data-action="token-generate" ${dis}>Generate</button>
        ${isSet ? `<button type="button" class="btn btn-sm" data-action="token-clear" ${dis}>Remove</button>` : ''}
      </span></div>`;
  }
  if (m.kind === 'list') {
    const txt = Array.isArray(v) ? v.join(', ') : '';
    return `<input class="form-control" type="text" id="set-${f.key}" data-key="${f.key}" value="${esc(txt)}" placeholder="${esc(m.placeholder ?? '')}" autocomplete="off" spellcheck="false" ${dis} style="min-width:260px">`;
  }
  const shown = v == null ? '' : (m.scale ? +(v / m.scale).toFixed(2) : v);
  return `<span class="num-in"><input class="form-control" type="number" id="set-${f.key}" data-key="${f.key}" value="${esc(shown)}" min="${m.min ?? ''}" step="any" ${dis}><span class="dim">${m.unit}</span></span>`;
}

function setRow(f) {
  const m = FIELD_META[f.key];
  const resettable = !f.locked_by && (f.source === 'file' || S.draft.has(f.key));
  const back = f.source === 'file' && !S.draft.has(f.key) ? 'Use the default value' : 'Undo change';
  return `<div class="set-row ${S.draft.has(f.key) ? 'dirty' : ''}" data-row="${f.key}">
    <div class="set-l"><label for="set-${f.key}">${m.label}</label><div class="set-help">${m.help}</div></div>
    <div class="set-c">${setControl(f)}</div>
    <div class="set-s">${sourceChip(f)}${f.live ? '' : ' <span class="badge warn" title="Takes effect after a restart">restart</span>'}
      ${resettable ? `<button type="button" class="linkbtn" data-action="set-reset" data-key="${f.key}">${back}</button>` : ''}</div>
  </div>`;
}

function fmtStartup(key, v) {
  if (v == null) return '<span class="dim">—</span>';
  if (key === 'request_log_max_total_bytes') return fmtBytes(v);
  if (key === 'request_log_max_days' && v === 0) return 'no age limit';
  return `<code>${esc(v)}</code>`;
}

function passwordRow() {
  const me = S.me || {};
  const src = me.password_source || '';
  const from = me.password_changed_at_ms
    ? `changed here${me.password_changed_at_ms ? ` on ${fmtDate(me.password_changed_at_ms)}` : ''}`
    : `from ${src === 'appconf.yaml' ? 'appconf.yaml' : `the environment (${esc(src)})`}`;
  return `<div class="set-row" data-row="password">
    <div class="set-l"><label>Admin password</label><div class="set-help">Signed in as <b>${esc(me.user || '')}</b>. Password ${from}. The user name comes from <code>settings.web_ui.username</code> or <code>LLMHERD_UI_USER</code>.</div></div>
    <div class="set-c"><button type="button" class="btn" data-action="change-password">Change password</button></div>
    <div class="set-s"></div></div>`;
}

function startupRows() {
  const pending = new Set(S.settings.restart_pending);
  return `<div class="set-row startup"><div class="set-l"><label>Read at startup</label>
      <div class="set-help">Set in appconf.yaml or on the command line; shown here for reference.</div></div>
    <dl class="kv startup-kv">${S.settings.startup.map(f => `<dt>${STARTUP_LABEL[f.key] ?? f.key}</dt>
      <dd>${fmtStartup(f.key, f.value)} ${sourceChip(f)}${pending.has(f.key) ? ' <span class="badge warn">restart to apply</span>' : ''}</dd>`).join('')}</dl></div>`;
}

/** The whole form; called on demand only (see above). */
/** The audit's status line on the Settings page: one quiet row, filled from
 *  GET /audit — the numbers that show the audit falling behind or losing its
 *  backend, which is the whole reason the line exists. */
function auditStateRow() {
  return `<div class="set-row" data-row="auditstate">
    <div class="set-l"><label>Audit status</label><div class="set-help">Live state of the audit worker: what it is judging, how far behind, what it dropped.</div></div>
    <div class="set-c" id="audit-state"><span class="dim">probing…</span></div>
    <div class="set-s"></div></div>`;
}
function fillAuditState() {
  const el = $('#audit-state');
  if (!el || !S.auditState) return;
  const a = S.auditState;
  el.innerHTML = `<span class="${a.backend_online ? 'st-ok' : 'st-bad'}">${ico('dot-fill', 'octi-dot')} ${esc(a.mode)}</span> <span class="dim">backend</span> ${esc(a.backend)} · queue ${a.queue}/${a.queue_max}`
    + (a.dropped ? ` · <span class="st-warn">${fmtNum(a.dropped)} dropped</span>` : ' · dropped 0');
}

function renderSettingsForm() {
  if (!S.settings) return;
  S.formShown = true;
  const g = SET_GROUPS.find(([slug]) => slug === S.setTab) || SET_GROUPS[0];
  const models = new Set((S.state?.backends || []).flatMap(b => b.models_available));
  $('#dl-set-models').innerHTML = [...models].sort().map(m => `<option value="${esc(m)}">`).join('');
  $('#set-form').innerHTML = `<div class="Box bx-pad set-panel">
    <div class="Box-header"><h2>${g[2]}</h2></div>
    ${g[3].map(k => k === '@password' ? passwordRow() : k === '@startup' ? startupRows() : k === '@auditstate' ? auditStateRow() : setRow(setField(k))).join('')}
  </div>`;
  renderSettingsBar();
  fillAuditState();
}

function renderSettingsBar() {
  const n = S.draft.size;
  setHTML($('#set-tools'), `
    <span class="seg set-tabs">${SET_GROUPS.map(([slug, label]) => `<label><input type="radio" name="set-tab" data-tab="${slug}" ${S.setTab === slug ? 'checked' : ''}><span>${label}</span></label>`).join('')}</span>
    <button class="btn reload" data-action="reload-config" title="Re-read appconf.yaml and apply it">Reload config</button>
    ${S.settings?.can_undo ? '<button class="btn" data-action="settings-undo" title="Restore the settings before the last save">Undo last save</button>' : ''}
    ${n ? '<button class="btn" data-action="settings-discard">Discard</button>' : ''}
    <button class="btn btn-primary" data-action="settings-save" ${n ? '' : 'disabled'}>${n ? `Save ${n} change${n === 1 ? '' : 's'}` : 'Saved'}</button>`);
  $('#nav-settings').textContent = n ? '•' : '';
}

function renderSettings() {
  const set = S.settings;
  if (!set) return;
  if (!S.formShown) renderSettingsForm();
  renderSettingsBar();
  api('GET', 'audit').then(a => { S.auditState = a; fillAuditState(); }).catch(() => {});
  const names = Object.fromEntries([...set.fields, ...set.startup].map(f => [f.key, FIELD_META[f.key]?.label ?? STARTUP_LABEL[f.key] ?? f.key]));
  setHTML($('#set-banner'), set.restart_pending.length
    ? `<div class="note warn-note"><b>Restart needed.</b> ${set.restart_pending.map(k => esc(names[k])).join(', ')} take${set.restart_pending.length === 1 ? 's' : ''} effect after llmherd restarts.</div>` : '');
}

/** Apply a settings response and redraw the form from it. */
function settingsChanged(r) {
  if (!r) return;
  S.settings = r;
  renderSettingsForm();
  renderSettings();
}

async function saveSettings() {
  const set = Object.fromEntries(S.draft);
  try {
    const r = await api('PUT', 'settings', { set });
    S.draft.clear();
    S.revealToken = null;
    const restart = r.restart_pending.some(k => k in set);
    toast(restart ? 'Settings saved. Some take effect after a restart.' : 'Settings saved and applied');
    settingsChanged(r);
  } catch (e) {
    toast(e.message, false);
  }
}

function onSettingsInput(e) {
  const el = e.target;
  const key = el.dataset.key;
  const f = key && setField(key);
  if (!f) return;
  const m = FIELD_META[key];
  if (m.kind === 'bool') { setDraft(key, el.checked); return; }
  if (m.kind === 'select' || m.kind === 'seg') { setDraft(key, el.value); return; }
  if (m.kind === 'float') { const n = Number(el.value); if (Number.isFinite(n)) setDraft(key, n); return; }
  if (m.kind === 'text') { if (el.value !== '') setDraft(key, el.value); return; }
  if (m.kind === 'list') { setDraft(key, el.value.split(',').map(s => s.trim()).filter(Boolean)); return; }
  if (el.value === '') { S.draft.delete(key); el.closest('.set-row')?.classList.remove('dirty'); renderSettingsBar(); return; }
  const n = Number(el.value);
  if (Number.isFinite(n)) setDraft(key, Math.round(n * (m.scale || 1)));
}

async function backendDialog(existing) {
  const dlg = $('#dlg-backend');
  const form = $('form', dlg);
  form.reset();
  $('[data-test]', dlg).textContent = '';
  $('[data-title]', dlg).textContent = existing ? `Edit ${existing.name || existing.label}` : 'Add backend';
  $('[data-submit]', dlg).textContent = existing ? 'Save' : 'Add backend';
  $('[data-only="edit"]', dlg).style.display = existing ? '' : 'none';
  $('[data-only="token-set"]', dlg).style.display = existing?.token_set ? '' : 'none';
  // The URL identifies the backend and cannot change; in an edit it reads as
  // plain text, so it is not mistaken for a field you can fix here.
  form.url.readOnly = !!existing;
  form.url.classList.toggle('as-text', !!existing);
  form.token.placeholder = existing?.token_set ? 'unchanged — type to replace' : 'optional';
  if (existing) {
    form.url.value = existing.url;
    form.name.value = existing.name || '';
    form.kind.value = existing.kind === 'systemone' ? 'systemone' : '';
    form.scheduler.value = existing.scheduler || '';
    form.redact_log.checked = !!existing.redact_log;
  }
  const fd = await ask(dlg);
  if (!fd) return;
  const body = { url: fd.get('url').trim(), name: fd.get('name').trim() || null, kind: fd.get('kind') || null };
  body.scheduler = fd.get('scheduler') || null;
  body.redact_log = !!fd.get('redact_log');
  const token = fd.get('token');
  if (token) body.token = token;
  else if (fd.get('clear_token')) body.token = null;
  settingsChanged(await act(existing ? 'PUT' : 'POST', 'settings/backends', body,
    existing ? 'Backend saved' : `Backend ${body.name || body.url} added; probing it`));
}

/** One editor row in the alias dialog: a model select and its priority. */
function aliasRowHtml(models, model, tier) {
  return `<div class="arow">
    <select class="form-select" name="model">${models.map(m => `<option ${m === model ? 'selected' : ''}>${esc(m)}</option>`).join('')}</select>
    <input class="form-control" name="tier" type="number" min="1" max="9" value="${esc(tier)}">
    <button type="button" class="linkbtn" data-action="alias-del-row" aria-label="remove">×</button></div>`;
}

/** The alias editor: a name plus ranked targets. Save always writes the ranked
 *  map form into settings.model_aliases (the full merged map, so the other
 *  aliases are untouched); a flat alias loads as one target at tier 1. */
async function aliasDialog(existing) {
  const dlg = $('#dlg-alias');
  const form = $('form', dlg);
  form.reset();
  $('[data-title]', dlg).textContent = existing ? `Edit ${existing}` : 'Add alias';
  // A copy: a failed write must not leave the editor's map living in S.settings.
  const aliases = { ...(S.settings?.fields.find(f => f.key === 'model_aliases')?.value || {}) };
  const models = [...new Set((S.state?.backends || []).flatMap(b => b.models_available))].sort();
  if (!models.length) models.push('');
  const rows = $('[data-rows]', dlg);
  const cur = existing ? aliasTargets(aliases[existing]) : null;
  form.name.value = existing || '';
  setHTML(rows, cur && cur.rows.length
    ? cur.rows.map(r => aliasRowHtml(models, r.model, r.tier)).join('')
    : aliasRowHtml(models, models[0], 1));
  // The target rows are built after the dialog opens, and `ask()` snapshots the
  // form before that — read the live fields after the dialog closes instead.
  if (!await ask(dlg)) return;
  const name = form.name.value.trim();
  if (!name) { toast('The alias needs a name', false); return; }
  const map = {};
  for (const row of $$('.arow', rows)) {
    const m = $('select', row).value.trim();
    if (!m) continue;
    map[m] = Math.min(9, Math.max(1, Math.round(+$('input[name="tier"]', row).value || 1)));
  }
  if (!Object.keys(map).length) { toast('Add at least one model', false); return; }
  if (existing && existing !== name) delete aliases[existing];
  aliases[name] = map;
  settingsChanged(await act('PUT', 'settings', { set: { model_aliases: aliases } },
    existing ? `Alias ${name} saved` : `Alias ${name} added`));
}

async function testBackend() {
  const form = $('#dlg-backend form');
  const out = $('[data-test]', form);
  const url = form.url.value.trim();
  if (!url) { out.innerHTML = '<span class="st-bad">Enter a URL first</span>'; return; }
  out.innerHTML = '<span class="dim">Testing…</span>';
  try {
    const body = { url };
    if (form.token.value) body.token = form.token.value;
    const r = await api('POST', 'settings/backends/test', body);
    out.innerHTML = r.online
      ? `<span class="st-ok">${ico('check')} ${esc(r.api_type)}</span>${r.slots ? ` · ${r.slots} slots` : ''} · ${r.model_count} model${r.model_count === 1 ? '' : 's'}${r.models.length ? `: ${esc(r.models.slice(0, 4).join(', '))}${r.model_count > 4 ? ', …' : ''}` : ''}`
      : `<span class="st-bad">${ico('x')} No answer from that address</span>`;
  } catch (e) {
    out.innerHTML = `<span class="st-bad">${esc(e.message)}</span>`;
  }
}

async function passwordDialog() {
  const dlg = $('#dlg-password');
  $('form', dlg).reset();
  const fd = await ask(dlg);
  if (!fd) return;
  if (fd.get('new') !== fd.get('repeat')) { toast('The new passwords do not match', false); return; }
  const r = await act('POST', 'account/password', { current: fd.get('current'), new: fd.get('new'), sign_out_others: !!fd.get('others') },
    fd.get('others') ? 'Password changed. Other sessions are signed out.' : 'Password changed');
  if (r) {
    S.me = await api('GET', 'me').catch(() => S.me);
    renderSettingsForm();
  }
}

/** A random token for /metrics (hex, 32 bytes). */
function newToken() {
  const b = new Uint8Array(32);
  crypto.getRandomValues(b);
  return [...b].map(x => x.toString(16).padStart(2, '0')).join('');
}

// ------------------------------------------------------------------ dialogs

/** Open a <dialog>, resolve with its FormData on "ok", null otherwise. */
function ask(dlg) {
  return new Promise(resolve => {
    const form = $('form', dlg);
    const onClose = () => {
      dlg.removeEventListener('close', onClose);
      resolve(dlg.returnValue === 'ok' ? new FormData(form) : null);
    };
    dlg.returnValue = '';
    dlg.addEventListener('close', onClose);
    dlg.showModal();
  });
}

async function confirmDlg(title, body, okLabel = 'Confirm') {
  const dlg = $('#dlg-confirm');
  $('[data-title]', dlg).textContent = title;
  $('[data-body]', dlg).innerHTML = body;
  $('[data-submit]', dlg).textContent = okLabel;
  return (await ask(dlg)) !== null;
}

function fillTenantSelect(sel, selected, exclude) {
  sel.innerHTML = S.tenants
    .filter(c => c.name !== exclude)
    .map(c => `<option ${c.name === selected ? 'selected' : ''}>${esc(c.name)}</option>`).join('');
}

async function tenantDialog(existing) {
  const dlg = $('#dlg-tenant');
  const form = $('form', dlg);
  form.reset();
  $('[data-title]', dlg).textContent = existing ? `Edit ${existing.name}` : 'New tenant';
  $('[data-submit]', dlg).textContent = existing ? 'Save' : 'Create';
  $('[data-only="edit"]', dlg).style.display = existing ? '' : 'none';
  if (existing) {
    form.name.value = existing.name;
    form.note.value = existing.note || '';
    form.disabled.checked = existing.disabled;
    form.redact_log.checked = !!existing.redact_log;
  }
  const fd = await ask(dlg);
  if (!fd) return;
  const body = { name: fd.get('name').trim(), note: fd.get('note').trim() };
  if (existing) {
    body.disabled = !!fd.get('disabled');
    body.redact_log = !!fd.get('redact_log');
    const r = await act('PATCH', `tenants/${encodeURIComponent(existing.name)}`, body, 'Tenant saved');
    if (r) S.openTenants.add(body.name);
  } else {
    const r = await act('POST', 'tenants', body, `Tenant ${body.name} created`);
    if (r) {
      S.openTenants.add(body.name);
      await poll();
    }
  }
}

/** Edit one key: its label and its capture switch. The key string never moves. */
async function keyEditDialog(id) {
  const f = findKey(id);
  if (!f) return;
  const dlg = $('#dlg-key-edit');
  const form = $('form', dlg);
  form.reset();
  $('[data-title]', dlg).textContent = `Edit key · ${f.tenant.name}`;
  form.key.value = f.key.key;
  form.label.value = f.key.label || '';
  form.redact_log.checked = !!f.key.redact_log;
  const fd = await ask(dlg);
  if (!fd) return;
  await act('PATCH', `keys/${encodeURIComponent(id)}`,
    { label: fd.get('label').trim(), redact_log: !!fd.get('redact_log') }, 'Key saved');
}

/** Copy whatever the key dialog is showing (the full string is in the field). */
const copyShownKey = () => copyText($('#dlg-key-edit [name="key"]').value);

async function addKeyDialog(tenantName) {
  const dlg = $('#dlg-key');
  const form = $('form', dlg);
  form.reset();
  fillTenantSelect(form.tenant, tenantName);
  const syncMode = () => {
    const manual = form.mode.value === 'manual';
    $('[data-only="manual"]', dlg).style.display = manual ? '' : 'none';
    form.key.required = manual;
  };
  form.onchange = syncMode;
  syncMode();
  const fd = await ask(dlg);
  if (!fd) return;
  const tenant = fd.get('tenant');
  const body = { label: fd.get('label').trim(), redact_log: !!fd.get('redact_log') };
  if (fd.get('mode') === 'manual') body.key = fd.get('key').trim();
  const r = await act('POST', `tenants/${encodeURIComponent(tenant)}/keys`, body);
  if (r) {
    S.openTenants.add(tenant);
    S.tenants = await api('GET', 'tenants');
    render();
    const done = $('#dlg-key-created');
    $('[data-tenant]', done).textContent = tenant;
    $('[data-key]', done).textContent = r.key;
    done.showModal();
  }
}

async function loadDialog(idx) {
  const b = S.state.backends.find(x => x.idx === idx);
  if (!b) return;
  const dlg = $('#dlg-load');
  const form = $('form', dlg);
  form.reset();
  $('[data-backend]', dlg).textContent = `on ${bkName(b.url)} — pick a listed model or type any name the backend can resolve.`;
  $('#dl-models').innerHTML = b.models_available.map(m => `<option value="${esc(m)}">`).join('');
  const fd = await ask(dlg);
  if (!fd) return;
  const model = fd.get('model').trim();
  await act('POST', `backends/${idx}/load`, { model }, r => `loading ${r?.model ?? model} started`);
}

// ------------------------------------------------------------------ actions

const actions = {
  'rv-pick': el => {
    S.reviewSel = el.dataset.id;
    S.reviewOpen = true;
    // The URL names what is on screen, so Back and a reload agree.
    location.hash = `reviews/${encodeURIComponent(el.dataset.id)}`;
    renderReviews();
    scrollTo({ top: 0 });
  },
  'rv-back': () => { location.hash = 'reviews'; },   // route() closes the detail, the selection stays
  'rv-open': el => openConv({ key: el.dataset.key }),
  'rv-goto': el => {
    S.reviewSel = el.dataset.id;
    $('#dlg-review').close('cancel');
    $('#dlg-log').close();
    location.hash = `reviews/${encodeURIComponent(el.dataset.id)}`;
  },
  'rv-retry': el => act('POST', `reviews/${encodeURIComponent(el.dataset.id)}/retry`, undefined, r => {
    S.reviewSel = r.id;
    return r.id === el.dataset.id ? 'Queued again' : 'Sent again — the earlier answer stays';
  }),
  'rv-run': el => act('POST', `reviews/${encodeURIComponent(el.dataset.id)}/run`, undefined, 'Starting the review now'),
  'rv-cancel': el => act('POST', `reviews/${encodeURIComponent(el.dataset.id)}/cancel`, undefined, 'Review cancelled'),
  'rv-delete': async el => {
    if (!await confirmDlg('Delete review?', 'The review and its answer are removed. The conversation itself stays in the log.', 'Delete')) return;
    S.reviewFull.delete(el.dataset.id);
    await act('DELETE', `reviews/${encodeURIComponent(el.dataset.id)}`, undefined, 'Review deleted');
  },
  'rv-prompts': () => promptsDialog(),
  'rv-autorules': () => autoRulesDialog(),
  'ar-new': () => arEdit(null),
  'ar-edit': el => arEdit(el.dataset.id),
  'ar-delete': el => arDelete(el.dataset.id),
  'rp-new': () => rpEdit(null),
  'rp-edit': el => rpEdit(el.dataset.id),
  'rp-cancel': () => { RP.editing = undefined; rpDraw(); },
  'rp-save': () => rpSave(),
  'rp-delete': el => rpDelete(el.dataset.id),
  'session-pri': async el => {
    const next = { normal: 'high', high: 'top', top: 'low', low: 'background', background: 'normal' }[el.dataset.pri] || 'high';
    // act() re-polls, so the new badge shows up on its own.
    await act('POST', `sessions/${encodeURIComponent(el.dataset.tag)}/priority`,
      { level: next }, `Session priority set to ${next}`);
  },
  'filters': () => openFilters(),
  'add-backend': () => backendDialog(null),
  'backend-edit': el => backendDialog(S.settings.backends.find(b => b.url === el.dataset.url)),
  'backend-toggle': async el => {
    const b = S.settings.backends.find(x => x.url === el.dataset.url);
    if (!b.disabled && !await confirmDlg(`Disable ${esc(b.name || b.label)}?`,
      'It stops taking requests now; requests already running there finish. It stays in the list and can be enabled again.', 'Disable')) return;
    settingsChanged(await act('PUT', 'settings/backends', { url: b.url, disabled: !b.disabled },
      b.disabled ? 'Backend enabled; probing it' : 'Backend disabled'));
  },
  'backend-remove': async el => {
    const b = S.settings.backends.find(x => x.url === el.dataset.url);
    if (!await confirmDlg(`Remove ${esc(b.name || b.label)}?`,
      'It stops taking requests now and leaves the list after the next restart. Requests already running there finish.', 'Remove')) return;
    settingsChanged(await act('POST', 'settings/backends/remove', { url: b.url }, 'Backend removed'));
  },
  'backend-restore': el => act('POST', 'settings/backends', { url: el.dataset.url, name: el.dataset.name || null }, 'Backend added back').then(settingsChanged),
  'test-backend': () => testBackend(),
  'change-password': () => passwordDialog(),
  'settings-save': () => saveSettings(),
  'settings-discard': () => { S.draft.clear(); S.revealToken = null; renderSettingsForm(); },
  'settings-undo': async () => {
    if (!await confirmDlg('Undo the last save?', 'The settings go back to how they were before the last save, and apply at once.', 'Undo')) return;
    settingsChanged(await act('POST', 'settings/undo', {}, 'Last save undone'));
  },
  'set-reset': el => {
    const f = setField(el.dataset.key);
    if (S.draft.has(f.key)) S.draft.delete(f.key);
    else S.draft.set(f.key, null);
    renderSettingsForm();
  },
  'token-generate': () => { S.revealToken = newToken(); setDraft('metrics_token', S.revealToken); renderSettingsForm(); },
  'token-clear': () => { S.revealToken = null; setDraft('metrics_token', ''); renderSettingsForm(); },
  'copy-token': () => copyText(S.revealToken),
  'reload-config': async () => {
    const r = await act('POST', 'config/reload', {}, r => `model config reloaded: ${r.models} model(s), applying`);
    if (!r) return;
    try { settingsChanged(await api('GET', 'settings')); }
    catch {
      // A round-trip miss: mark the form stale so the next poll redraws it
      // from whatever the poll then reads back.
      S.formShown = false;
    }
  },

  'toggle-backend': el => {
    const u = el.dataset.url;
    S.expanded.has(u) ? S.expanded.delete(u) : S.expanded.add(u);
    render();
  },
  'show-all': el => {
    const u = el.dataset.url;
    S.showAll.has(u) ? S.showAll.delete(u) : S.showAll.add(u);
    render();
  },
  'toggle-model': el => {
    const m = el.dataset.model;
    S.openModels.has(m) ? S.openModels.delete(m) : S.openModels.add(m);
    render();
  },
  // Aliases tab: one editor for both forms, Remove deletes the key and writes
  // the rest of the map back through the settings store.
  'add-alias': () => aliasDialog(null),
  'alias-edit': el => aliasDialog(el.dataset.alias),
  'alias-remove': async el => {
    const name = el.dataset.alias;
    if (!await confirmDlg(`Remove alias ${esc(name)}?`, 'Requests naming it are served by a model of that name, or fail when none matches.', 'Remove')) return;
    const aliases = { ...(S.settings?.fields.find(f => f.key === 'model_aliases')?.value || {}) };
    delete aliases[name];
    settingsChanged(await act('PUT', 'settings', { set: { model_aliases: aliases } }, `Alias ${name} removed`));
  },
  'model': el => {
    const { op, idx, model } = el.dataset;
    return act('POST', `backends/${idx}/${op}`, { model }, r => `${op}ing ${r?.model ?? model} started`);
  },
  'load-other': el => loadDialog(Number(el.dataset.idx)),

  'user': async el => {
    const { op, id } = el.dataset;
    const labels = { block: `Blocked ${id}`, 'block-ip': `Blocked IP of ${id}`, unblock: `Unblocked ${id}` };
    if (op === 'block' || op === 'block-ip') {
      const what = op === 'block' ? `<b>${esc(id)}</b>` : `the last IP of <b>${esc(id)}</b>`;
      if (!await confirmDlg('Block?', `New requests from ${what} get 403, and its requests still waiting in the queue are dropped.`, 'Block')) return;
    }
    return act('POST', `users/${encodeURIComponent(id)}/${op}`, {}, labels[op]);
  },
  'unblock': el => act('POST', 'blocked/unblock', { kind: el.dataset.kind, value: el.dataset.value },
    `${el.dataset.kind === 'tenant' ? 'Enabled' : 'Unblocked'} ${el.dataset.value}`),

  'new-tenant': () => tenantDialog(null),
  // Turn an unregistered id into a tenant of the same name, then offer to
  // give it a key straight away.
  'register': async el => {
    const name = el.dataset.id;
    const r = await act('POST', 'tenants', { name, note: '' }, `${name} registered — add a key so it can authenticate`);
    if (r) {
      S.openTenants.add(name);
      S.tenants = await api('GET', 'tenants');
      render();
      addKeyDialog(name);
    }
  },
  'toggle-keys': el => {
    // A keyless id has no keys to show: its row says why in its own sub-line.
    const name = el.dataset.name;
    S.openTenants.has(name) ? S.openTenants.delete(name) : S.openTenants.add(name);
    render();
  },
  'expand-tenants': () => {
    const all = identities().filter(r => r.reg);
    if (all.every(r => S.openTenants.has(r.id))) S.openTenants.clear();
    else for (const r of all) S.openTenants.add(r.id);
    render();
  },
  // The Model policy dialog: mode + rules, opened from the page header.
  'policy': () => { renderPolicy(); $('#dlg-policy').showModal(); },
  'del-rule': el => act('DELETE', `models/rules/${encodeURIComponent(el.dataset.id)}`, undefined, 'Rule removed'),
  'logout': async () => {
    if (DEMO) return toast('Demo mode: nothing to sign out of');
    try { await api('POST', 'logout', {}); } catch { /* signed out anyway */ }
    location.href = 'login';
  },
  'nav-open': () => setNav(true),
  'nav-collapse': () => setRailCollapsed(!document.body.classList.contains('nav-collapsed')),
  'nav-close': () => setNav(false),
  'edit-tenant': el => tenantDialog(S.tenants.find(c => c.name === el.dataset.name)),
  'toggle-tenant': el => {
    const c = S.tenants.find(x => x.name === el.dataset.name);
    return act('PATCH', `tenants/${encodeURIComponent(c.name)}`, { disabled: !c.disabled },
      c.disabled ? `${c.name} unblocked` : `${c.name} blocked — its keys get 403 and its queue is dropped`);
  },
  'delete-tenant': async el => {
    const name = el.dataset.name;
    if (!await confirmDlg(`Delete ${esc(name)}?`, `The tenant and all its keys are removed. Requests with those keys fall back to <code>X-User-ID</code>.`, 'Delete')) return;
    return act('DELETE', `tenants/${encodeURIComponent(name)}`, undefined, `Tenant ${name} deleted`);
  },
  'add-key': el => addKeyDialog(el.dataset.name),
  'reveal': el => {
    const id = el.dataset.id;
    S.revealed.has(id) ? S.revealed.delete(id) : S.revealed.add(id);
    render();
  },
  'copy-key': el => copyText(findKey(el.dataset.id).key.key),
  'copy-created': () => copyText($('#dlg-key-created [data-key]').textContent),
  'copy-shown': () => copyShownKey(),
  'edit-key': el => keyEditDialog(el.dataset.id),
  'revoke-key': async el => {
    const f = findKey(el.dataset.id);
    if (!await confirmDlg('Delete key?', `<code>${esc(maskKey(f.key.key))}</code> (${esc(f.key.label || 'no label')}) stops identifying <b>${esc(f.tenant.name)}</b> immediately. A key cannot be moved to another tenant — delete it and hand out a new one.`, 'Delete')) return;
    return act('DELETE', `keys/${encodeURIComponent(f.key.id)}`, undefined, 'Key deleted');
  },
  'fold-all': () => { S.collapsed.clear(); saveCollapsed(); render(); },
  'fold-none': () => { for (const b of $$('#ov-now .det-h')) S.collapsed.add(b.dataset.key || `rv:${b.dataset.rvid}`); saveCollapsed(); render(); },

  'log-detail': el => openSeq(+el.dataset.seq),
  'log-round': el => openConv({ rid: +el.dataset.rid }),
  'log-close': () => $('#dlg-log').close(),
  // A log row -> the conversation that request belongs to, opened on it.
  'log-jump': el => { const rid = +el.dataset.rid; if (rid) openConv({ rid }).catch(e => toast(e.message, false)); },
  // A conversation row in the grouped list, or an Overview header chip: open the
  // whole conversation, focused on the newest request when the row names one.
  'conv-open': el => openConv({ rid: +el.dataset.rid || null, session: el.dataset.session, user: el.dataset.user })
    .catch(e => toast(e.message, false)),
  // A turn header or a tree request row: focus that request.
  'lv-toggle': el => lvToggle(+el.dataset.rid),
  'lv-jump': el => lvFocus(+el.dataset.rid),
  // The tree's caret is the turn header's caret: one fold, and it moves the
  // same way whichever side you click it on.
  'lv-tree': el => lvToggle(+el.dataset.rid),
  // A run header (body or tree) folds the whole run to its one line.
  'lv-run': el => {
    const k = +el.dataset.run;
    if (LV.closedRuns.has(k)) LV.closedRuns.delete(k);
    else LV.closedRuns.add(k);
    return lvDraw({ scroll: false });
  },
  // The tree's two heads: land on the Request / Response section, not the top.
  'lv-req': el => lvFocusSec(+el.dataset.rid, 'q'),
  'lv-resp': el => lvFocusSec(+el.dataset.rid, 'a'),
  // One switch decides increment-vs-full-prompt for every request at once.
  'lv-inc': async el => {
    S.lv.inc = el.checked;
    saveLv();
    await lvDraw({ scroll: false });
  },
  'lv-auto': el => {
    S.lv.auto = el.checked;
    saveLv();
    if (el.checked) lvAutoStart(); else lvAutoStop();
  },
  // A message block folds on its label — the system prompt defaults to one
  // line, every block is the user's to open or shut.
  'msg-fold': el => {
    const shutNow = el.closest('.msg').classList.contains('fold');
    LV.msgFold.set(el.dataset.key, !shutNow);
    lvDraw();
  },
  // A message row inside a request: jump to that message in the body.
  'lv-msg': el => lvFocusMsg(+el.dataset.rid, +el.dataset.idx),
  'lv-expand': async () => {
    LV.open = new Set(lvTurns().map(t => t.rid));
    LV.closedRuns.clear();
    await lvDraw();
  },
  'lv-collapse': async () => {
    // All means all — the request you arrived on folds with the rest; a row
    // that refuses to close is what made Collapse all read as broken.
    LV.open = new Set();
    LV.closedRuns = new Set(lvRuns().map((_, k) => k));
    await lvDraw();
  },
};

document.addEventListener('click', e => {
  const el = e.target.closest('[data-action]');
  if (!el || el.disabled) return;
  const fn = actions[el.dataset.action];
  if (!fn) return;
  // A checkbox's new state IS its click activation — cancelling it leaves the
  // box stuck on the old value (a redraw used to paper over that while the
  // Show-incremental switch lived inside the rail).
  if (!(el instanceof HTMLInputElement && el.type === 'checkbox')) e.preventDefault();
  fn(el);
});

// Following a nav link closes the drawer, even for the page already shown
// (which fires no hashchange).
$$('.nav nav a').forEach(a => a.addEventListener('click', () => setNav(false)));

document.addEventListener('keydown', e => {
  if (e.key === 'Escape' && document.body.classList.contains('nav-open')) setNav(false);
});

// Click on a dialog's backdrop closes it.
$$('dialog').forEach(d => d.addEventListener('click', e => { if (e.target === d) d.close('cancel'); }));
// A closed viewer stops polling and returns to the page it was opened from
// (the restore itself is lvHashClear, which is where the address is unwritten).
$('#dlg-log').addEventListener('close', () => {
  // The close lands as a queued task: if a log is open again by then, the operator
  // reopened in the same beat, and this close is not theirs to undo — neither its
  // quiet polling nor its address.
  if ($('#dlg-log').open) return;
  lvAutoStop();
  lvHashClear();
});

['#log-filter', '#log-dir'].forEach(s => $(s).addEventListener('input', () => renderLogs()));
$$('#log-flag input').forEach(r => r.addEventListener('change', () => {
  logFlagOnly = $('#log-flag input:checked').value === 'flagged';
  renderLogs();
}));
// Grouped or per-request: which view of the same ring, remembered like the
// other view choices.
S.logGroup = storedLogGroup();
$$('#log-group input[name="log-group"]').forEach(r => {
  r.checked = S.logGroup === r.value;
  r.addEventListener('change', () => {
    S.logGroup = r.value;
    try { localStorage.setItem('omq.logGroup', r.value); } catch { /* storage blocked */ }
    renderLogs();
  });
});
// Round-viewer controls: choices persist like the other view preferences.
$('#lv-jump').addEventListener('click', () => { S.lv.rail = !S.lv.rail; saveLv(); lvDrawRail(); $('#lv-jump').classList.toggle('active', S.lv.rail); });
/* One reading position: as the log is scrolled, the rail row of the block at
   its top lights up and the rail scrolls it into view, so the hand on the
   wheel always sees where it is. Scroll does not bubble, but a capture-phase
   listener on the dialog sees it and re-checks which element it came from. */
let lvTrackPending = false;
$('#dlg-log').addEventListener('scroll', e => {
  if (!e.target.classList?.contains('lv-body')) return;
  if (lvTrackPending) return;
  lvTrackPending = true;
  setTimeout(() => { lvTrackPending = false; lvTrackRail(); }, 50);
}, true);
// Drag the tree wider or narrower; the width is remembered, double-click (or
// Home) puts it back, arrow keys nudge it for anyone not using a mouse.
(() => {
  const grip = $('#lv-grip');
  const edge = () => $('#dlg-log .lv-shell').getBoundingClientRect().right;
  let dragging = false;
  grip.addEventListener('pointerdown', e => {
    dragging = true;
    document.body.classList.add('lv-resizing');
    try { grip.setPointerCapture(e.pointerId); } catch { /* synthetic events */ }
    e.preventDefault();
  });
  grip.addEventListener('pointermove', e => { if (dragging) lvSetRail(edge() - e.clientX); });
  const end = () => {
    if (!dragging) return;
    dragging = false;
    document.body.classList.remove('lv-resizing');
    saveLv();
  };
  grip.addEventListener('pointerup', end);
  grip.addEventListener('pointercancel', end);
  grip.addEventListener('dblclick', () => { lvSetRail(LV_RAIL_DEF); saveLv(); });
  grip.addEventListener('keydown', e => {
    const step = e.shiftKey ? 64 : 24;
    if (e.key === 'ArrowLeft') lvSetRail(lvRailW() + step);
    else if (e.key === 'ArrowRight') lvSetRail(lvRailW() - step);
    else if (e.key === 'Home') lvSetRail(LV_RAIL_DEF);
    else return;
    e.preventDefault();
    saveLv();
  });
})();
$('#lv-first').addEventListener('click', () => lvFocus(lvTurns()[0]?.rid));
$('#lv-prev').addEventListener('click', () => lvStep(-1));
$('#lv-next').addEventListener('click', () => lvStep(1));
$('#lv-last').addEventListener('click', () => lvFocus(lvTurns().at(-1)?.rid));
$('#lv-reload').addEventListener('click', () => lvReload().catch(e => toast(e.message, false)));
$('#lv-dl').addEventListener('click', () => lvDownload().catch(e => toast(e.message, false)));
$('#lv-del').addEventListener('click', () => lvDelete().catch(e => toast(e.message, false)));
$('#dlg-log').addEventListener('close', lvDeleteDisarm);
$('#tenant-filter').addEventListener('change', e => { S.tenantFilter = e.target.value; render(); });
// The Tenants page's autopin switch writes the one setting through the same
// path the Settings form uses; the answer carries the fresh field back.
$('#tenant-autopin').addEventListener('change', async e => {
  const on = e.target.checked;
  try {
    settingsChanged(await api('PUT', 'settings', { set: { label_autopin: on } }));
    toast(on ? 'Label autopin on: a "<tenant>:<label>" key enrols itself' : 'Label autopin off');
  } catch (err) {
    e.target.checked = !on;
    toast(err.message, false);
  }
  render();
});
$('#model-mode').addEventListener('change', e => setModelMode(e.target.value));
$(`#ov-req-show input[value="${S.reqShow}"]`).checked = true;
$(`#ov-tl-group input[value="${S.tlGroup}"]`).checked = true;
['input', 'change'].forEach(t => $('#set-form').addEventListener(t, onSettingsInput));
$('#set-tools').addEventListener('change', e => {
  const t = e.target.closest('input[data-tab]');
  if (!t || t.dataset.tab === S.setTab) return;
  S.setTab = t.dataset.tab;
  renderSettingsForm();   // the draft map spans tabs; nothing to preserve per tab
});
// Leaving with unsaved settings: the browser asks first.
window.addEventListener('beforeunload', e => { if (S.draft.size) e.preventDefault(); });
$('#ov-req-show').addEventListener('change', e => {
  S.reqShow = e.target.value;
  try { localStorage.setItem('omq.reqShow', S.reqShow); } catch { /* storage blocked */ }
  render();
});
// The Activity graph grouping is the same kind of per-browser view choice.
$('#ov-tl-group').addEventListener('change', e => {
  if (!e.target.matches('input')) return;
  S.tlGroup = e.target.value;
  try { localStorage.setItem('omq.tlGroup', S.tlGroup); } catch { /* storage blocked */ }
  render();
});
// The Usage page's controls are view state like the other choices, and each
// change is one request for the numbers it asks for. The period and the
// entity scope are not here — they come from the shared Filters dialog.
$$('#us-group input').forEach(r => {
  r.checked = S.us.group === r.value;
  r.addEventListener('change', () => {
    S.us.group = r.value;
    saveUsage();
    render();
    poll();
  });
});
$$('#us-split input').forEach(r => {
  r.checked = S.us.split === r.value;
  r.addEventListener('change', () => {
    S.us.split = r.value;
    saveUsage();
    render();
    poll();
  });
});
// Rows and bars narrow the shared scope to what was clicked; the scope chip
// opens the dialog the scope comes from — as the Logs and Reviews chips do.
$('#us-chart').addEventListener('click', e => usPick(e.target.closest('[data-us-dim]')));
$('#us-table').addEventListener('click', e => usPick(e.target.closest('[data-us-dim]')));
$('#us-chips').addEventListener('click', openFilters);
$('#log-scope').addEventListener('click', openFilters);
$('#rv-scope').addEventListener('click', openFilters);
// The Filters modal writes the scope on Apply (Esc/Cancel discard the edits).
$('#dlg-filters').addEventListener('close', e => {
  if (e.target.returnValue === 'ok') {
    collectFilters();
    saveFilters();
    S.overview = null;
    poll();
  }
});
// Apply is the form's `value=ok` submit. A custom interval with a missing end,
// or one that runs backwards, is refused here: preventing the submit leaves the
// dialog open with its pickers as they were, and the toast says what to fix.
$('#dlg-filters form').addEventListener('submit', e => {
  if (e.submitter?.value !== 'ok' || !customTorn()) return;
  e.preventDefault();
  toast('Pick a start before the end.', false);
});
// Modal interactions: every time choice excludes the others — the presets, the
// free last-N box, the calendar segment and the custom pickers are one group —
// switching identity repopulates the Tenants list at once, and the all/none
// links tick whole lists.
{
  const dlg = $('#dlg-filters');
  const clearWins = () => $$('input[name="fwin"]', dlg).forEach(r => { r.checked = false; });
  const clearDates = () => { $('#f-from', dlg).value = ''; $('#f-to', dlg).value = ''; };
  dlg.addEventListener('input', e => {
    const t = e.target;
    if (t.id === 'f-win-n') { clearWins(); clearDates(); }
    else if (t.id === 'f-from' || t.id === 'f-to') {
      // Touching a picker is picking Custom, so the row owns the choice.
      clearWins();
      $('input[name="fwin"][value="custom"]', dlg).checked = true;
      $('#f-win-n', dlg).value = '';
    }
  });
  dlg.addEventListener('change', e => {
    const t = e.target;
    if (t.name === 'fwin') { $('#f-win-n', dlg).value = ''; if (t.value !== 'custom') clearDates(); }
    else if (t.id === 'f-win-u') { clearWins(); clearDates(); }
    else if (t.name === 'fmode') { collectFilters(); drawFilters(); }
    else if (t.type === 'checkbox' && t.closest('.flist')) updCnt(t.closest('.flist').id);
  });
  dlg.addEventListener('click', e => {
    const b = e.target.closest('[data-tog]');
    if (!b) return;
    $$('input', $('#' + b.dataset.l)).forEach(i => { i.checked = b.dataset.tog === 'all'; });
    updCnt(b.dataset.l);
  });
}
$('#f-reset').addEventListener('click', () => {
  S.filters = { win: '15m', mode: 'tenant', tenants: [], backends: [], models: [], priority: [], from: null, to: null };
  drawFilters();
});
// Cards on a phone, table on a desktop: repaint when the viewport crosses over.
matchMedia('(max-width: 720px)').addEventListener('change', () => render());
// Enter inside a dialog submits through the dialog's own primary button:
// the browser's implicit submit would reach the first submit button in the
// form, and forms list Cancel first. A field that validates blocks the click
// exactly as it would block a real press.
document.addEventListener('keydown', e => {
  if (e.key !== 'Enter' || e.isComposing) return;
  const t = e.target;
  if (!t.closest || t.matches('textarea, button, a, select, input[type=checkbox], input[type=radio]')) return;
  const form = t.closest('form');
  if (!form || !form.closest('dialog[open]')) return;
  const btn = form.querySelector('[data-submit]')
    || [...form.querySelectorAll('.dlg-actions .btn-primary, .dlg-actions .danger')].pop();
  if (!btn) return;
  e.preventDefault();
  btn.click();
});
// A model row's switch: serve or hide that model on its own backend. Off writes
// an exact-name hide rule scoped to the backend; on removes exactly that rule,
// so a glob rule still keeps the row hidden. A write that fails — or a click a
// glob outvotes — changes no state, so render() would draw the same markup and
// setHTML would skip it: drop the cache and redraw, and the switch returns to
// what the policy says.
$('#backends').addEventListener('change', async e => {
  const cb = e.target.closest('input[data-serve]');
  if (!cb) return;
  const { url, model } = cb.dataset;
  const redraw = () => { $('#backends')._html = null; render(); };
  if (!cb.checked) {
    const r = await act('POST', 'models/rules', { pattern: model, action: 'hide', backends: [url] },
      `${model} hidden on ${bkName(url)}`);
    if (!r) redraw();
    return;
  }
  const same = r => r.action === 'hide' && r.pattern.toLowerCase() === model.toLowerCase()
    && r.backends.length === 1 && r.backends[0] === url;
  const rule = (S.modelPolicy?.rules || []).find(same);
  if (rule) {
    const r = await act('DELETE', `models/rules/${encodeURIComponent(rule.id)}`, undefined, `${model} served on ${bkName(url)}`);
    if (!r) redraw();
  } else redraw();   // nothing to remove (a glob hides the row): redraw from state
});
// The Models tab's tab strip: the choice persists per browser, like the other
// view choices; the hash carries it for a shared link (route() reads it back).
$('#models-tabs').addEventListener('change', e => {
  const r = e.target.closest('input');
  if (!r) return;
  S.modelsTab = r.value;
  try { localStorage.setItem('omq.modelsTab', r.value); } catch { /* storage blocked */ }
  if (location.hash.slice(1).split('/')[0] === 'models') location.hash = `models/${r.value}`;
  render();
});
// A Models-tab row's global switch: serve or hide the model on every backend
// (`models/toggle`); the optimistic box returns to what the policy says when
// the write fails or a glob rule outvotes it.
$('#models-list').addEventListener('change', async e => {
  const gs = e.target.closest('input[data-gserve]');
  if (gs) {
    const model = gs.dataset.model;
    const on = gs.checked;
    const redraw = () => { $('#models-list')._html = null; render(); };
    const r = await act('POST', 'models/toggle', { model, served: on },
      on ? `${model} served everywhere again` : `${model} hidden on every backend`);
    if (!r) { gs.checked = !on; redraw(); }
    return;
  }
  // A sub-row switch hides the model on that backend alone — the exact-name
  // scoped rule idiom of the Backends tab's list.
  const cb = e.target.closest('input[data-serve]');
  if (cb) {
    const { url, model } = cb.dataset;
    const redraw = () => { $('#models-list')._html = null; render(); };
    if (!cb.checked) {
      const r = await act('POST', 'models/rules', { pattern: model, action: 'hide', backends: [url] },
        `${model} hidden on ${bkName(url)}`);
      if (!r) redraw();
      return;
    }
    const same = r => r.action === 'hide' && r.pattern.toLowerCase() === model.toLowerCase()
      && r.backends.length === 1 && r.backends[0] === url;
    const rule = (S.modelPolicy?.rules || []).find(same);
    if (rule) {
      const r = await act('DELETE', `models/rules/${encodeURIComponent(rule.id)}`, undefined, `${model} served on ${bkName(url)}`);
      if (!r) redraw();
    } else redraw();
    return;
  }
  // A tier input: the next request sees the new priority; empty clears it.
  const ti = e.target.closest('input[data-tier]');
  if (ti) {
    const { model, url } = ti.dataset;
    let v = ti.value.trim();
    if (v === '') v = null;
    else v = Math.min(9, Math.max(1, Math.round(+v) || 1));
    const before = storedTier(model, url);
    await act('PUT', 'models/priority', { model, backend: url, priority: v },
      v === null ? `${model} unranked on ${bkName(url)}` : `${model} is tier ${v} on ${bkName(url)}`);
    // Back to what the store says (a failed write included), then the chip
    // beside it follows; the row's other inputs are left alone.
    const now = storedTier(model, url);
    ti.value = now ?? '';
    if (now !== before) repaintChip(model, url);
  }
});
// The Fallback select writes the one setting through the same settings path
// the Settings page uses; the answer carries the fresh fields back.
$('#aliases-wrap').addEventListener('change', async e => {
  const sel = e.target.closest('#fallback-select');
  if (!sel) return;
  // The stored value, not the select's — on a failed write the select already
  // shows the new pick, and rolling back to that would roll back nothing.
  const was = S.settings?.fields.find(f => f.key === 'fallback_model')?.value || '';
  try {
    settingsChanged(await api('PUT', 'settings', { set: { fallback_model: sel.value } }));
    toast(sel.value ? `Fallback: ${sel.value}` : 'Fallback off');
  } catch (err) {
    sel.value = was;
    toast(err.message, false);
    return;
  }
  await poll();
});
// The alias dialog: '+ Add model' clones the last row's shape; × removes one,
// always leaving a row to fill in.
$('#dlg-alias').addEventListener('click', e => {
  const dlg = $('#dlg-alias');
  if (e.target.closest('[data-action="alias-add-row"]')) {
    const rows = $('[data-rows]', dlg);
    const last = $('.arow', rows);
    const el = document.createElement('div');
    el.innerHTML = aliasRowHtml(
      $$('select option', last).map(o => o.value).filter(Boolean),
      $('select', last).value, $('input[name="tier"]', last).value || 1);
    rows.appendChild(el.firstElementChild);
    return;
  }
  const del = e.target.closest('[data-action="alias-del-row"]');
  if (del) {
    const rows = $('[data-rows]', dlg);
    if ($$('.arow', rows).length > 1) del.closest('.arow').remove();
  }
});
// '+ Add rule' in the policy dialog stacks the rule form on top of it.
$('#policy-add').addEventListener('click', () => addRuleDialog());

// ------------------------------------------------------------------- routing

function route() {
  const was = S.page;
  let page = (location.hash.slice(1) || 'overview').split('?')[0];
  // `#settings/<slug>` deep-links a Settings tab; an unknown slug falls back
  // to the first tab. A bare `#settings` keeps the tab last open.
  if (page.startsWith('settings/')) {
    const slug = page.slice(9);
    S.setTab = SET_GROUPS.some(g => g[0] === slug) ? slug : SET_GROUPS[0][0];
    S.formShown = false;  // a deep link draws that tab, even from Settings itself
  }
  // `#models/<tab>` deep-links a Models page tab, and the choice survives the
  // visit in storage like the other view choices.
  if (page.startsWith('models/')) {
    const slug = page.slice(7);
    if (slug === 'backends' || slug === 'models' || slug === 'aliases') {
      S.modelsTab = slug;
      try { localStorage.setItem('omq.modelsTab', slug); } catch { /* storage blocked */ }
    }
  }
  // `#reviews/<id>` opens straight into that review's detail — how an Overview
  // review pill or row arrives. A bare `#reviews` is the list, Back included.
  if (page.startsWith('reviews/')) {
    S.reviewSel = decodeURIComponent(page.slice(8));
    S.reviewOpen = true;
  } else if (page === 'reviews') {
    S.reviewOpen = false;
  }
  page = page.split('/')[0];
  if (page === 'clients' || page === 'users') page = 'tenants';  // #clients and Users both open the Tenants page
  if (page === 'backends') {
    // The Backends page became the Models page; old bookmarks land on its Backends tab.
    S.modelsTab = 'backends';
    try { localStorage.setItem('omq.modelsTab', 'backends'); } catch { /* storage blocked */ }
    page = 'models';
  }
  if (page === 'blocked') page = 'tenants';  // Blocked merged into Tenants as a section
  // A pasted or edited `#<page>?…` address is a log to open, once the page's own
  // data has arrived (maybeOpenDeepLink runs at the end of every poll).
  deepPending = deepArgs();
  S.page = $(`#page-${page}`) ? page : 'overview';
  // A conversation left under the pointer keeps no mark behind: the next Overview
  // draw would otherwise light it with nothing under the mouse.
  if (was !== S.page) S.hoverKey = null;
  // Coming back to Settings draws the form again (from the draft, if any).
  if (S.page === 'settings' && was !== 'settings') S.formShown = false;
  // The default model and quiet time may have changed in Settings meanwhile.
  if (S.page === 'reviews' && was !== 'reviews') S.reviewCfg = null;
  $$('.page').forEach(p => p.classList.toggle('active', p.id === `page-${S.page}`));
  // A page change under an open log is the operator moving on — Back, a nav link,
  // a dialog's own "go to ..." — and the log goes with them: its address is
  // rewritten to name the page now underneath, so the address bar never names a
  // page that is not on screen. An address that itself names a log is not a move,
  // it is a request to open that log, so it is left for maybeOpenDeepLink.
  if (was !== S.page && !deepPending && $('#dlg-log').open) lvHashWrite();
  $$('.nav nav a').forEach(a => a.classList.toggle('active', a.dataset.page === S.page));
  // The Filters scope covers the Overview panels, the Logs list, the Usage
  // totals and the Reviews list. Off those pages the button is invisible but
  // stays laid out — a display:none button would shrink the top bar and the
  // page would jump height on every nav.
  $('#ov-filters').classList.toggle('f-off', !['overview', 'logs', 'usage', 'reviews'].includes(S.page));
  // The link's own text, without its icon and counter spans.
  $('#top-title').textContent = [...$(`.nav nav a[data-page="${S.page}"]`).childNodes]
    .filter(n => n.nodeType === Node.TEXT_NODE).map(n => n.textContent).join('').trim();
  setNav(false);
  poll();
}
window.addEventListener('hashchange', route);

function start() {
  // Octicons: turn the `data-i` placeholders of index.html into SVGs once,
  // before the first render replaces the dynamic areas.
  window.hydrateIcons();
  if (railCollapsed() && !isPhone()) setRailCollapsed(true);
  if (!DEMO) {
    api('GET', 'me').then(d => { $('#whoami').textContent = d.user ? `Signed in as ${d.user}` : ''; }).catch(() => {});
  }
  wireTimelineHover();
  route();
  setInterval(poll, POLL_MS);
}

/**
 * The pointer carries the mark between a lane and its header (see tlHover).
 * Delegated on the two panels, not on their rows: the poll replaces the rows
 * every second, so a per-row handler would be bound and thrown away each tick.
 */
function wireTimelineHover() {
  ['#ov-timeline', '#ov-now'].forEach(sel => {
    const panel = $(sel);
    panel.addEventListener('pointerover', e => {
      const row = e.target.closest('#ov-timeline .tl-row, #ov-now .det-h');
      tlHover(row ? row.dataset.key : null);
    });
    panel.addEventListener('pointerleave', () => tlHover(null));
  });
}

if (DEMO) {
  const s = document.createElement('script');
  s.src = 'demo.js';
  s.onload = start;
  document.head.appendChild(s);
} else {
  start();
}
