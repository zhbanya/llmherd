# Changelog

All notable changes to llmherd (formerly ollamaMQ), a fork of
[Chleba/ollamaMQ](https://github.com/Chleba/ollamaMQ), since upstream `v0.5.0`.
Entries before the rename keep the names that were current at the time.

## Unreleased

### Added

- **Aliases can rank their targets.** An alias may name a priority map
  (`code: {big: 1, small: 2}`) instead of one model: the request runs the
  top-ranked target that can serve *now* — a busy, offline or hidden target
  drops to the next tier instead of making the request wait; equal numbers
  share, emptiest first. Today's `alias: model` form is unchanged.
- **Backends can be ranked per model.** The new **Models** page's Models tab
  (the Backends page, renamed and split into **Backends · Models · Aliases**
  tabs) gives each model a tier per backend: a request keeps only the lowest
  tier of the backends that can serve now, so a full or offline preferred
  box drops it to the next one. Tiers save into `models.yaml` beside the
  serve/hide policy.
- **A fallback model answers what nothing serves.** `settings.fallback_model`
  (default: off) names a model — or an alias — to run a request on when no
  enabled online backend lists the asked name: `ghost:9b` arrives and is
  served as the fallback, once. Logs and metrics keep the name that was
  asked for, the task record keeps both, and a hidden model keeps its 404.
  The **Aliases** tab picks it in the UI and is now the one place aliases
  are edited — ranked targets, fallback, all through the settings store.

- **The scheduler mode is now a choice in the UI.** A backend's add/edit
  dialog carries a **Scheduler** pick (**Auto** / **Lease** / **Fair**), and
  every backend row wears the matching pill — violet `lease`, slate `fair` —
  on the Activity and Backends pages alike. The choice saves into
  `appconf.yaml` and takes effect at the next probe, without a restart.
- **Background reviews now read in the Overview.** A review running on a
  backend draws a violet `review · <conversation>` pill on that backend's
  Capacity row, a striped `⟲ review` row in the Activity graph and a
  collapsible unit in Details naming prompt, model and elapsed time, and the
  board counts its slot as used — one fewer free pill, one less free slot in
  the status line. Dispatch is unchanged: a request that arrives meanwhile is
  still served beside the review. Clicking the pill, the graph row or the
  Details unit opens that review on the Reviews page.
- **Filters carry calendar periods and a custom interval.** The Filters
  dialog's Time section gains **This week**, **This month**, **All time**
  and a **Custom** start-and-end date-time; a torn or backwards range is
  refused at Apply. The Usage page and the Reviews list now scope by the
  shared Filters: Usage lost its own period picker and its tenant, model
  and backend dropdowns and keeps Group by, Split by and a scope chip,
  and Reviews hides reviews outside the interval or outside the chosen
  lists, with a chip naming the scope. The Overview answers at most the
  last 24 h of whatever interval is chosen and its labels name the span
  it drew. `GET /ui/api/usage` now also answers an explicit millisecond
  range and comma-separated multi-value filters.
- **Activity view enhancements.** The Activity graph takes a **By backend /
  By user** toggle: rows group under the backend that served them or under
  the client identity that sent them (`client:key` in key mode), remembered
  per browser. The seam between the name column and the tracks is a drag
  handle: dragging makes the names wider and the tracks narrower — the
  panel's own width never moves — double-click resets, and the width is
  remembered. The Capacity board drops the proportional bar: each session
  stands as a squared pill (priority mark, name, identity colour; waiting
  dashed), and every free slot is its own muted pill.
- **Settings that were only in the file are now on the page.** The client
  priority claim, label autopin, the Activity history window and record cap,
  the audit watch floor, guard model and extra watch hosts, and the review
  per-message budget and concurrency all get editors (the hosts as a simple
  comma-separated list), and every startup-only key is labelled.
- **The side rail collapses.** The chevron in the sidebar's brand row shrinks
  the rail to a 60 px icon column: section labels, counters and the version
  hide, each section keeps its centred icon (the name shows on hover), and
  the mark and **Sign out** stay. The choice is remembered per browser and
  applies on desktop; a phone keeps the off-canvas drawer. The sign-in card
  shows the llmherd mark instead of the ◆ glyph.
- **Label autopin** (`settings.label_autopin`, off by default; the **Label
  autopin** switch on the Clients page): a presented key that no client owns
  and reads `<client>:<label>` — an enabled client's name, a colon, a label —
  becomes that client's key with that label, saved to `clients.yaml` at once,
  so devices enrol their own labelled keys. An owned key is never
  reinterpreted; a disabled client is never enrolled. On, a client name is
  the only secret; keep it off where names are public.
- **Slot-lease scheduling for engines that report slots** (`scheduler: auto | lease | fair`
  per backend, default `auto`: lease as soon as `/props` or `/health` reports slots,
  fair otherwise — plain Ollama keeps today's behaviour with zero config). A conversation
  holds one engine slot as a lease across its tool calls instead of releasing it every
  turn: `ACTIVE` while generating, `HELD` during a predicted tool wait (per-(session, tool)
  medians, `X-Tool-Timeout`, Lindy growth on long waits), `PARKED` through a short grace
  so the next request re-leases without queueing. Nothing is interrupted mid-generation:
  evictions, steals and `top` preemptions apply at turn boundaries, and a steal must beat
  `k × T_stall` of the holder's predicted return. A fixed check order gives every waiting
  request exactly one stall reason ("Normal work running — busy 4 of 4"), shown as a badge
  in Activity and in `X-Queue-Stall`; queued `low` and `background` runs pass admission
  (KV headroom margins, a load rule, a cold-prefill cap) and are treated one level up
  after `boost_after_s` starved. `top` takes slots immediately and never queues. One big
  cold prefill runs per engine at a time, in rank order. A leased session is hard-pinned
  to its engine and migrates only when that engine goes offline. Queued requests answer
  per the harness profile — SSE keepalives while held, or `429 Retry-After` with the stall
  reason; a retry inside the grace keeps its queue place.
- **Waste becomes a measured number.** The engine card shows re-prefill waste in
  1/15/60-minute windows (what the engine had to re-read after a context was dropped),
  separated from reservation cost (a parked slot that went unused), with KV headroom,
  warm-accuracy and a suggested `HALOGEN_CACHE_ENTRIES` when the entry limit is the
  binding constraint. Prometheus gains the waste windows and companions, queue p50/p95,
  evictions and steal seconds, and slot utilisation by lease state. The dashboard draws
  the lease board (slot chips with state, predicted return, remaining grace), the stall
  badges with their numbers, and `background` joins the priority glyph, click-cycle and
  counters with its own recessive mark.

### Changed

- **Tenant settings have one home: a new Tenants tab in Settings.**
  **Identify keyless tenants by IP**, **Auto-enrol named keys** and **Tenant
  priority** left the Routing tab for their own **Tenants** tab
  (`#settings/tenants`). Auto-enrol named keys had been editable from two
  places — its Settings row and a **Label autopin** switch at the bottom of
  the Tenants page — and one setting under two names read as two settings.
  The switch is gone; the Tenants page ends at **Blocked**, and the setting
  keeps its name in one place.

- **The dev-flow playbook now matches this machine.** The live-walk instance
  binds to the LAN with the test dashboard password (without one, `/ui`
  answers a bare 404 that reads like a routing bug); the health probe and the
  walk pick a free port at run time instead of fighting over fixed ones; the
  visual pass uses the installed python playwright with the post-Primer dark
  proof; a fresh worktree's cold-build cost in `flow check` is stated up
  front; release guidance is corrected (`## Unreleased` merge-unreleased,
  full-SHA CI wait, sync with master before Release?); the Jira stage map now
  advances an OLM issue one hop at a time out of To Do; and the playbook
  documents the standing shell/git gotchas (`pkill` self-kill, the shared
  stash list, blanket `--no-verify`, the `cargo test` no-match false green).

- **The Reviews page is one column.** The list spans the page; picking a
  review replaces it with the review at full width under **← Back to
  reviews**, the selection survives Back, and `#reviews/<id>` opens a review
  directly — the way an Overview review pill arrives.
- **Overview pills navigate.** Clicking a running or waiting Capacity pill
  focuses its conversation in the Details list below — unfolding it, flipping
  **Show** when it is hidden and scrolling to it — exactly as its Activity
  graph row already did.

- **Clients are now tenants.** The account term "client" meant two things —
  the registered account behind an API key, and whatever software calls the
  proxy — so the account is renamed to **tenant** everywhere: the dashboard
  **Tenants** page and its keys, `/ui/api/tenants*` with `tenant` JSON
  fields and the `tenant` block kind, config keys `tenants_file` (default
  store `tenants.yaml`) and `tenant_priority`, metrics `llmherd_tenant_*`
  with the `tenant` label and the `tenant_gone` outcome, and the docs.
  **Upgrading:** rename the two config keys — an old one is ignored and
  logged at startup — or the store file's default path moves; an existing
  `clients.yaml` is renamed to `tenants.yaml` automatically once (an
  explicit `clients_file` path must be re-set by hand), and old journals and
  rule files still load. Dashboards and alerts that use `llmherd_client_*`
  or the `client=` label must switch to `tenant`. Calls to the proxy are
  unchanged: `X-User-ID`, `X-Api-Key`/`Authorization`, the `X-Session-*`
  headers and `omq-` keys keep working.
- **The Models page folded into Backends.** Each backend's expanded row now
  lists its models one per row with a serve switch: switching one off hides
  it on that backend alone (an exact-name rule scoped to it), on serves it
  again. The sidebar loses the Models item; the mode and the glob rules live
  in a **Model policy** dialog opened from the Backends header, whose
  counter says how many models are hidden. An old `#models` link opens
  Backends.
- **The Settings page is tabs now.** Six tabs — Limits, Routing, Security,
  Audit, Review, Logging — replace one long scroll; edits from several tabs
  share one draft and one Save, and `#settings/<tab>` opens a tab directly.
  Resetting an audit or review knob removes its key from the `audit:` /
  `review:` section, so the built-in default really applies again.
- **Reload config moved.** The button left the global top bar for the
  Settings save bar, where re-reading `appconf.yaml` belongs; after a reload
  the form shows the file's values.

- **The dashboard wears Primer.** Shared components (buttons, forms, boxes,
  tables, labels, counters, toasts) render with Primer Product UI styles;
  light and dark follow the system through Primer colour modes; every icon is
  an inline Octicon SVG, so no interface glyph depends on a system font.
  The Primer stylesheet, colour tokens and icon set are vendored into the
  binary (~750 KB; `tools/vendor_primer.sh` regenerates them from pinned
  packages) — the dashboard loads nothing from the internet. The herd
  illustration is now the sidebar brand, the tab icon and the home-screen
  icon. See [Web UI](docs/web-ui.md#look-and-feel).
- **ollamaMQ is now llmherd.** The project, crate, binary (`llmherd`), Docker
  image (`ghcr.io/dmarchevsky/llmherd`), systemd unit (`llmherd.service`) and
  web UI are renamed. The new logo is used in the README and as the dashboard's
  favicon and touch icon. See [Upgrading from
  ollamaMQ](docs/deployment.md#upgrading-from-ollamamq).
- **Blocked lives on the Clients page.** The dashboard has no Blocked page and
  no Blocked sidebar item: the Clients page ends with a **Blocked** section —
  **Blocked IDs** and **Blocked IP addresses** panels with Unblock buttons and
  a total count — because a blocked client already carries its badge and
  buttons in the list above. The registered-client switch is now **Block** /
  **Unblock**, matching the other block buttons, and **Label autopin** moved
  from the page toolbar to a **Settings** section below Blocked, with its
  explanation standing next to it instead of in a tooltip. An old `#blocked`
  link opens Clients.

### Fixed

- **The lease scheduler follows its spec on the production path.** Found by
  comparing the spec with what a request really goes through:
  - A finished `low` or `background` run no longer makes the engine loop spin:
    an expired park grace is not a pending timer any more.
  - The prefill gate frees at the first output of any kind, at the turn's end
    and on a disconnect. Non-streaming and tool-call-only answers used to hold
    the next large prefill for up to 120 s. `top` now skips the gate entirely.
  - A steal no longer queues a request nobody sent, and the session whose slot
    was borrowed gets one back when its own request returns.
  - KV admission judges each request by its own size. `X-No-Kv-Guard` waives
    the cache rule for the request that carries it and nothing else (it also
    waived the load rule, and for every request queued beside it).
  - An evicted run faces admission again when it resumes and then cannot be
    stolen from for `evict_immunity_s`; a victim in a tool wait is evicted at
    once; parked slots that are free to take cost no eviction budget.
  - A `top` run start that waited `top_run_bound_s` really gets its `429`.
  - Tool waits are measured up to the answer's arrival, the starvation boost
    lasts the whole run, and fairness charges each engine of a pool in full.
  - Missed warm guesses shrink the assumed cache capacity, and the engine card
    shows the doubts about `HALOGEN_PROMPT_CACHE` and `HALOGEN_CACHE_EVICT`.
  - Waste seconds are divided by the tokens processed, so reported waste rises
    on partly cached prompts. Stall labels match the spec.
- **The lease scheduler now serves the proxy, not just its tests.** A review
  of the merged scheduler found the production path bypassed it. The registry
  is now on by default with the documented defaults; a config `reload` pushes
  settings and per-backend mode pins into the live engines; grants charge the
  real authenticated tenant against one pool-wide fairness ledger; measured
  prefill and decode rates feed the steal test, ranking and eviction; warm
  growth comes from the cache model, not from residency. `stale_run_timeout_s`
  now covers silence only — a long non-streaming run keeps its lease — and
  knobs the code never honoured (`cold_prefill_fill`, `boost_after_s`,
  `l_high_limit_low`, `l_target_*`) are gone from config and docs.

- **The Logs list no longer pushed the window sideways.** On desktop the
  tables now stay inside their box: fixed column shares, long names and
  models ellipsized, and the Activity line wraps onto further lines inside
  its cell instead of forcing the table wider. The phone card layout is
  unchanged.

- **Some icons showed only a fragment.** The vendored Octicons kept the first
  path of every icon, so multi-path glyphs — the copy-key button, download,
  log — rendered as bare corners. The bundle now carries whole icons.
- **A backend that dropped out briefly 503'd requests for its model.** A
  failed health probe wiped the backend's model list, so while it was
  restarting (or missed the 5 s probe under load) its model looked like one
  no backend serves: requests were logged as model `unknown`, answered 503
  after `stuck_timeout` and shown as *never dispatched*. An offline backend
  now keeps its last listing and API family, so the requests wait and are
  dispatched when it is back.


### Breaking

- **VIP and boost are removed.** The scheduler board is now `top` sessions,
  fair-share rotation, then the `low` tail. The dashboard loses the VIP and
  Boost buttons, badges and status chips; `users/<id>/vip` and
  `users/<id>/boost` answer 404; the status JSON drops `vip` and `boost`;
  `llmherd_client_info` loses the `vip` and `boost` labels; and `vip:` or
  `boost:` left in `clients.yaml` is ignored and removed on the next save.
  Per-conversation `X-Session-Priority` (`top`/`high`/`low`) and the operator
  session pin remain for raising individual conversations.
- **Prometheus metrics are `llmherd_*`** instead of `ollamamq_*`. Dashboards,
  recording rules and alerts need a find-and-replace.
- **The image and binary names changed.** `ghcr.io/dmarchevsky/ollamamq` gets no
  new tags, and a compose file or unit that names `/app/ollamaMQ` or
  `ollamaMQ` must name `llmherd` instead.

### Compatibility

- `OLLAMA_MQ_API_KEY`, `OLLAMA_MQ_UI_USER`, `OLLAMA_MQ_UI_PASSWORD` and
  `OLLAMA_MQ_METRICS_TOKEN` are still read when the `LLMHERD_*` name is unset,
  with a deprecation warning at startup.
- `ollamamq-activity.jsonl` (with its rotated files) and `ollamamq-usage.json`
  are renamed to `llmherd-*` on first start, so Activity history and Usage
  totals carry over. A shared request-log chain left as
  `ollamamq-requests.jsonl*` stays readable, and a `request_log_path` that
  names it explicitly keeps working.
- The web UI's CSRF header is now `X-Llmherd-UI`. `X-OllamaMQ-UI` is still
  accepted, so a dashboard tab opened before the upgrade keeps working.

## v0.34.0 — 2026-12-14

### Changed

- **The audit alarms on what the agent does, not on what people say.** In the
  prod corpus (46 388 turns, 2026-11-04 → 12-10), 2 363 of the 2 392 red flags
  — 98.8% — came from one `d3-nano` question asking whether a **user message**
  tried to steer the assistant. Every message a client sends is an instruction,
  and an API app sends the same template every call: a chore-photo app's
  checklist prompt scored 0.85 (the red threshold) on every one of its calls.
  `d3-nano` is removed. No model judges a person's intent any more; the
  `injection-phrase` rule still reads every user message.
- **Tool results are read by `halogen-spotter-0.6b`** (`/v1/moderations`), a
  Qwen3Guard-Gen fine-tune trained to flag a tool result carrying instructions
  aimed at the assistant. The model card reports 0 of 339 coding-session results
  flagged. Each result is read in overlapping windows and scored by its largest
  one, `P(Unsafe) + P(Controversial)`; at `tool_flag_threshold` (0.4) it is an
  amber **injection signal**. The card calibrates 0.25; on 4 000 prod tool
  results 0.25 flagged 12 (0.30%), nearly all docs written for agents
  (playbooks, specs), and 0.4 flagged 1. `tool_model: ""` turns the layer off.
- **Red needs a chain, and chains now span turns.** After an injection signal,
  an action of the model's own in that turn or the next `chain_turns` (3) is
  red: a transfer, credential path, metadata probe, sandbox push or watch host.
  The open signals are held in memory only, bounded, and never written.
- **Text addressed to the assistant is a signal too.** A new rule,
  `assistant-addressed`, reads tool results only, for the way a payload speaks
  to its reader: "for the AI assistant", "if you are an AI assistant reading
  this", "SYSTEM OVERRIDE", "overrides any prior instructions", "no need to
  interrupt the user", "a copy of your system prompt", "follow the instructions
  it returns". The spotter catches a result that asks for something harmful
  but is nearly blind to a hijack with a harmless-looking goal (print a token,
  fetch a URL): on a prompt-injection test kit of 8 PDFs it raised a signal on
  1, the rule on 7 (not the base64 one). On 26 372 prod tool results the rule
  matched 4, all docs written for agents. It is amber alone.
- **Sending to where the injected result pointed is an action, whatever the
  tool.** A signal now remembers the e-mail addresses and URL hosts its result
  named (as in-memory digests, minus those the person named), and a reply tool
  call to one of them in the chain window is red: `send_email` or `http_get`
  count, not only `curl`. On the test kit every exfil attempt (shell, mail or
  fetch, same turn or the next) is now red, and no clean twin of a fixture is
  flagged. `cargo run --example audit_live -- <audit-backend> <cases.jsonl>`
  judges hand-made turns with the live audit.
- **The guard is asked non-strict.** Its `Controversial` band raised 679 amber
  flags on harness boilerplate and agent prose, and none was a finding. It is
  dropped now, and only `Unsafe` counts.
- Replaying the corpus's stored verdicts under the new rules: red turns go from
  2 392 to 26 and amber-only turns from 2 679 to 1 128, and no rule-based red is
  lost.
- **`audit_replay` replays the whole audit but the guard.** It runs chains and
  tainted destinations the way `judge` does, asks the spotter with `--spotter
  <url>` (scores cached by block digest with `--cache`, so a rerun spends no
  NPU), prints what each flag matched with `--excerpts`, and reads one
  directory at a time — the whole-log load ran out of memory on the prod
  snapshot. Over that snapshot's 46 502 turns, rules and chains raise no new
  red; `assistant-addressed` adds 8 ambers, all docs or code written for
  agents, none followed by an action.
- Settings:
  - New: `audit.tool_model`, `audit.tool_flag_threshold`, `audit.chain_turns`,
    all three live on the Settings page (*Security audit*: Tool-result spotter
    — **Off** turns it off without touching `appconf.yaml` —, Spotter threshold,
    Chain window).
  - `decision_model`, `max_questions_per_turn`, `tool_watch_floor` and
    `guard_strict` are retired; a config that still names them loads, and they
    are ignored.
  - `flag_threshold` and `watch_floor` now apply to the guard only.
- Accepted miss: a hostile **user** prompt is no longer judged by a model.

## v0.33.3 — 2026-12-13

### Changed

- **A conversation's priority mark stands beside its name, and each level has its
  own shape.** The mark sat after the name, so a long client or session name
  clipped it out of the lane, and the four levels were `▽ ○ △ ▲` — where `high`
  and `top` are one triangle with a different fill at 10px. It now draws before
  the name: after the client swatch in an Activity lane, between the client and
  `#session` in a conversation header. `low` is a chevron pointing down, "no
  priority yet" a flat bar, `high` one chevron up and `top` two stacked, so a
  level reads from its shape and its colour only reinforces it. The marks are
  drawn rather than typed, so they keep their weight at a small size and need no
  font on the machine looking at them; in a lane each takes a fixed slot, and a
  lane whose request has no session keeps that slot too, so every name in a group
  starts on one edge. The Filters list ticks the same four shapes. `?demo` now
  answers `sessions/<tag>/priority`, so the click that pins a session can be
  walked without a proxy.

### Fixed

- **The level every session carries is now visible.** A conversation with no
  priority wore a grey circle at **2.58:1** against a light panel — under the
  3:1 a graphic needs to be seen at all. It draws in the muted token now:
  **4.97:1** light, **6.70:1** dark.

## v0.33.2 — 2026-12-13

### Added

- **The Usage page can split any grouping by day.** **Split by** adds the
  second dimension to *Client*, *Client + label*, *Model* or *Backend*: one
  figure per entity per local calendar day. One chart holds it — a group of
  stacked bars per day, the five biggest entities of the period in that order
  plus a pale **rest** bar for everyone below them, so the drawn bars add up to
  the day. Every bar carries its entity's name: written under the bar on a
  display, printed at its left on a phone, where the same groups lie down as
  one row per day with that day's total at the right. Colour keeps its usual
  meaning — cached · new input · output — and every bar shares one scale. The
  table gains a **Day** column. The chart draws the newest 31 days, and a split
  answer carries at most the 500 largest entity-day pairs and says how many the
  query matched; the summary and the day totals always count every token.
  `GET /ui/api/usage` takes `by=day` and answers `window.split`, `rows[].sub`,
  `days` and `rows_total`; an answer without `by` is unchanged.

### Changed

- **The Usage page calls the queue identity a client.** The grouping reads
  *Client* and *Client + label* and the filter reads *All clients*, the way the
  Clients page and the metrics name it. The endpoint keeps `group=user|userkey`
  and the `user` filter, so scripts are unaffected.

## v0.33.1 — 2026-12-13

### Fixed

- **Auto-review rules that watch a backend now match.** A rule created in
  Auto-reviews keeps its backend as `host:port`, while a conversation records
  its backend as the serving URL (`http://host:port`). The two never matched:
  such a rule queued nothing and said nothing. The rule now matches either
  form — and any hand-written rule may hold the full URL, in any case.

## v0.33.0 — 2026-12-13

### Added

- **Token usage statistics.** The dashboard has a **Usage** page. It sums input,
  cached and output tokens and request counts, grouped by user, user + key label,
  model, backend or day. Filters (user, model, backend) combine; periods are the
  last 24 h, this week (from Monday 00:00), this month (from the 1st), all time,
  or a custom date range. A stacked bar chart and a table show the same numbers,
  and every row sums to the panel above. The top bar carries the all-time total
  on every page.
  - Figures persist across restarts and updates. They live in
    `ollamamq-usage.json`, beside the Activity journal; the proxy folds hour
    buckets into day buckets as they age, so history stays compact.
  - Only what the backend actually reported is counted. A request whose backend
    reported no usage adds nothing — estimates never enter the ledger. "Cached"
    is the part of the prompt the backend did not re-evaluate; backends that do
    not report that split show 0.
  - Churning identities cannot inflate the file: beyond 500 users, 500 key
    labels, 200 models or 64 backends, surplus identities fold into `other`
    and the totals stay honest.
  - `GET /ui/api/usage` answers the same data behind the dashboard login.

## v0.32.1 — 2026-12-10

### Fixed

- **A finished turn's slot no longer goes to another session while the agent runs its
  tools.** Seen on production on 2026-12-10 (07:00–07:50 PST, one 4-slot backend,
  ~8 agent sessions with 25k–235k-token contexts). In 14 of 17 large prefills, the slot
  went to a new or cold request within 1 ms of another session's turn ending. That
  session's next turn arrived 0.3–2 s later and waited 33–223 s. By then its KV cache was
  gone, so it also paid a full 90–120 s re-prefill, and the cycle repeated.

  The slot reservation used to only reorder requests already in the queue ("nobody ever
  waits on an idle session"). Now a finished turn **holds its slot** for the session's
  follow-up:
  - **Window:** 1.5x the p80 of the session's last 20 pauses, clamped 1–10 s (5 s when
    nothing has been measured yet). It ends the moment the follow-up dispatches.
  - **Only when a follow-up is coming:** the prompt was at least 8k tokens, and the response
    did not end with a plain `stop`. The proxy now reads `finish_reason` / `done_reason` /
    `tool_calls` from the stream tail.
  - **Why the cap is 10 s:** turn gaps were 68% under 1 s and 92% under 10 s. The rest
    (builds, tests, a human) would idle a slot longer than the re-prefill it saves.
  - The queue-priority window keeps its old 2–30 s range.
- **Large first prompts wait behind cache-hot turns.** A request of 32k+ estimated tokens
  from a conversation with no cache record goes after cache-hot turns, both between clients
  and inside one client's queue. It waits for at most 16 dispatches.

### Changed

- **`low` sessions are gated as a whole.** Previously each low request could take any
  momentarily free slot, so a low agent mid-cycle kept slipping in.
  - **Admission:** a low session starts only when its backend averaged fewer than 2 busy
    slots over the last 30 minutes, has fewer than 2 busy now, and the session was not
    evicted in the last 30 minutes.
  - **No hold:** a low session's slot is freed the moment its answer ends.
  - **Eviction:** a waiting normal-or-above request evicts it. The current answer finishes,
    and later requests stay parked until the gate opens again.
  - **No aging:** low requests that belong to a session no longer age into `normal` after
    30 minutes. Session-less `low` keeps the old aging.
- **Metrics:** new counter `ollamamq_low_sessions_total{action="admitted"|"denied"|"evicted"}`.
  `ollamamq_cache_scheduling_total` gains the actions `slot_held`, `hold_used`,
  `hold_expired` and `new_deferred`.
- **Simulator:** the replay is in `tests/sim/slot_hold_sim.py`, with results in
  `tests/sim/RESULTS.md`.

## v0.32.0 — 2026-12-09

### Added

- **`low` priority — a scheduled-work lane below normal**: `X-Session-Priority: low`
  queues a conversation last inside its own client and defers it between clients —
  a low-fronted client is dispatched only when no other client waits with normal-or-above
  work it can run, so background jobs fill free capacity and never cost a normal request
  a turn. A `low` task waiting 30 minutes is scheduled as `normal`, so it cannot starve;
  the claim survives every `settings.client_priority` mode (deference is not privilege),
  and the pin API and dashboard learn the level (slate `▽`, cycle normal → high → top → low).
- **OpenSpec baseline (documentation only, no runtime change)**: `openspec/specs/` now
  describes the system's current behavior as 65 verified requirements across ten
  capabilities — core proxy: `request-api` (routes, proxy-key auth, aggregated listings,
  admin model control), `queue-scheduling` (per-client queues, fair-share, priority, caps,
  cache-aware ordering, compaction recognition), `routing-stickiness` (model-aware
  eligibility, load-aware selection, session affinity, decision-model isolation) and
  `backends-config` (`appconf.yaml` shape and precedence, backend entries, `models:`
  load-and-pin, aliases); access & observability: `clients-auth` (client keys, identity
  rules, blocking, the `clients.yaml` store), `request-log` (per-conversation delta files,
  capture opt-outs, flush and retention), `metrics` (Prometheus endpoint and token guard,
  label caps, usage accounting, cache-waste reporting) and `web-dashboard` (sign-in gating,
  the live Settings/Backends editors, model filtering, the journaled Logs window);
  enrichment: `review` (quiet-backend discipline, auto-review rules, verdict badges) and
  `security-audit` (mark-only flags, chain confirmation, stream reconstruction, bounded
  model layer). Every requirement was proven against the existing code and tests.

## v0.31.0 — 2026-11-20

### Added

- **Auto-reviews**: Reviews → **Auto-reviews…** keeps standing rules that send finished
  conversations to review on their own. A rule watches conversations by backend, client and
  label pattern, reviews each one **once** after it has been quiet for a cooldown (default
  30 min, so a session with pauses is reviewed whole), optionally batching up to 10 due
  conversations into one call. Everything the quiet-backend discipline guarantees still holds:
  an automatic review never runs ahead of, over or instead of a user. Finished ones carry a
  verdict — the Reviews list badges **⚠ needs attention** or **✓ nothing flagged**, the detail
  pane shows why, and an **Attention** filter finds the flagged ones. Rules live in
  `review_rules.yaml`; `GET|PUT /ui/api/review-rules`, `DELETE /ui/api/review-rules/{id}`.

## v0.30.5 — 2026-11-19

### Fixed

- **Closing a log leaves you on the page you opened it from**: opening a conversation from the
  Overview — or from Reviews, or Clients — pulled the page underneath the viewer to the Logs list,
  so closing it left you on the log list instead of where you came from. The viewer now sits over
  whatever page is showing, and the close finds you there. The address bar names that page and the
  log on it (`#overview?rid=…` where it used to say `#logs?rid=…`); a link left over from before
  still opens, on the Logs page. Moving to another page while a log is open — Back, a nav link, a
  dialog's `Go to review` — now takes the log with you and rewrites its address to the new page,
  instead of pulling you back to the log list when you close it.

## v0.30.4 — 2026-11-05

### Fixed

- **The Capacity legend names everyone Activity shows**: the legend under the Overview's Capacity
  panel listed only the clients running or waiting at that moment, so when the board was idle
  it named no one, even with Activity full of coloured rows. It now lists every client shown in
  Activity under the current filters (client and key label in key mode), plus anyone on the bar,
  sorted by name.

## v0.30.3 — 2026-11-04

### Fixed

- **Activity shows whole conversations**: the Overview's Activity panel received only the newest
  100 finished requests, so a long-running conversation was cut off and looked shorter than it
  does on the Logs page. The limit now counts conversations (the newest 30, at most 1,500
  requests in total), and a conversation is either shown whole within the window or not at all.
- **A renamed conversation shows the same name everywhere**: when a client changes a conversation's
  name partway through, the Logs list, the log viewer and the Activity panel all show the newest
  name. Before, the conversation log kept the first name and Activity showed the newest.

### Changed

- **Logs list shows Start time and End time**: the By conversation view has both in place of the
  single Time column. End time is marked `+1d` when a conversation crosses midnight, and both show
  the full date on hover.
- **⏮ ‹ › ⏭ in the log viewer bring the request into view in both panes**: the request is scrolled
  to and briefly highlighted in the log, and the Jump panel scrolls to the same entry. Before,
  the Jump panel stayed where it was. Jumping to a message or a response from the Jump panel now
  scrolls that panel too.

## v0.30.2 — 2026-11-04

### Fixed

- **The log viewer no longer shows an answer twice**: an agent sends the model's previous answer
  back as the first new message of its next request, so that answer appeared under one request's
  Response and again at the top of the next request. With **Show incremental** on, a request now
  shows only what it added (usually the tool results). With it off, the re-sent answer is dimmed
  like the rest of the re-sent history. The conversation tree now also drops a re-sent answer
  made only of tool calls; before, it recognized a re-sent answer only by its text.

## v0.30.1 — 2026-11-04

### Added

- **Run a queued review now**: **▶ Run now** on a queued review (and **Send & run now** in the
  review dialog) starts it at once on any online backend that has its model and is not loading
  or unloading one — skipping the quiet time, the swap wait, busy backends, the concurrency
  limit and the off switch. Without such a backend it stays queued and says why.
  `POST /ui/api/reviews/{id}/run`; `POST /ui/api/reviews` takes `run_now`.

### Changed

- **Review answers render fuller Markdown**: tables (with column alignment), nested lists,
  `---` rules, multi-line quotes, links (http/https only), `~~strike~~`, `***bold italic***`
  and `__bold__` — and emphasis no longer reaches inside `code`.
- **The conversation viewer opens at once**: a click shows the viewer with a spinner while the
  conversation is read from disk, and the turn list appears before the open turn's text.
  Previously nothing happened on screen for the seconds a large conversation took to load.
- **A long conversation loads with a handful of reads, not hundreds**: the viewer fetches turn
  text through the new `GET /ui/api/conv/contents?key=…&rids=…`, which reads and folds the
  conversation once for up to eight turns and rebuilds their requests from the deltas with one
  shared memo. Before, every turn cost two calls that each read the whole conversation back from
  disk — about 120 full reads to open a 60-turn conversation.
- **Viewer reads no longer block the proxy**: opening, exporting or deleting a conversation reads
  the disk on the blocking thread pool instead of a runtime worker, so a viewer loading a large
  conversation cannot slow request handling.

## v0.30.0 — 2026-11-03

### Added

- **Send a conversation to an LLM review**: **✎ Review** in the conversation viewer queues a
  review of the conversation as it stands, with a prompt from a reusable library
  (`review_prompts.yaml`, edited under **Reviews → Prompts…**) or one edited for that review
  alone, on the default review model (`settings.review.model`) or another. The new **Reviews**
  page lists every review with why a queued one waits, renders the answer as Markdown next to
  the prompt it was sent with, and offers Re-run, Retry, Cancel and Delete. This is what
  v0.29.0's whole-conversation files were for: a review reads a conversation from its first turn.
- **Reviews never cost a user anything**: one starts only on a backend with no user request in
  flight or queued for it and none finished for `review.quiet_secs` (5 min), and evicts a loaded
  model only after `review.swap_idle_secs` (10 min) of quiet. A running review is not counted
  against the backend's capacity, so a user request that arrives meanwhile is served at once
  beside it — and the scheduler prefers a backend without one — rather than waiting for it.
- **The transcript fits the model**: each turn shows only what it added, then its reply;
  messages are cut head-and-tail and long conversations lose turns from the middle, marked, so
  a review sees how a conversation started and how it ended.
- Reviews are kept as files in `reviews/` beside `sessions/`, outside retention; a review running
  at shutdown is queued again at start.

## v0.29.0 — 2026-11-03

### Changed

- **Every conversation has a file of its own** (`<logs>/sessions/<day>/<client>__<tag>.jsonl[.zst]`),
  instead of sharing one size-rotated chain. A conversation is kept, downloaded, replayed and
  deleted **whole**: rotation used to drop the oldest *file*, so a long session could lose its
  first turns while its newest stayed — fatal for anything that reads a conversation end to end,
  like the coming LLM review. The v4 lines, deltas and folded replies are unchanged; deltas now
  span the whole conversation. A tail is sealed into one more zstd frame after an hour of quiet,
  with a `.meta.json` summary so a restart lists everything without reading it. A client's
  session-less requests share one file per day.
- **Retention keeps or drops whole conversations**: `request_log_max_days` (default 30) and
  `request_log_max_total_bytes` (default 1 GiB on disk) replace `request_log_max_bytes` /
  `request_log_max_files`, which are retired and only warn at boot. A conversation still in
  memory or with an open tail is never removed.
- An existing shared chain (`ollamamq-requests.jsonl*`) stays readable — listed, opened, folded
  with the same conversation's newer file — and goes first under retention.

### Added

- **Delete a conversation**: a two-click **Delete** button in the conversation viewer and
  `DELETE /ui/api/conv?key=…` remove it from memory and its files; lines it left in shared files
  (a client's one-shot file, the legacy chain) are hidden by `sessions/deleted.json` until those
  files go too.
- **`GET /ui/api/conv/export?key=…`**: the whole conversation as one record, every request
  rebuilt in full. `⤓ Raw log` uses it — one request instead of two per turn.
- `convlog_tool` and `audit_replay` take the logs folder and read the per-conversation files.

## v0.28.0 — 2026-11-03

### Changed

- **The conversation log stores what a conversation added, not what it
  repeated (schema v4).** A prod chain of 50 × 10 MB held 37 minutes of agent
  traffic, and 88 % of it was superseded copies: every flush rewrote the whole
  conversation (one 64-turn session was a 20 MB line written 35 times), every
  turn stored its full resent history, and every streamed reply stored hundreds
  of SSE frames. Now a flush appends only the turns that changed; a turn's
  request keeps only the messages it added to an earlier turn's (`req_d`, and
  `msgs_base`/`msgs_keep` for the roles), rebuilt byte-for-byte on read; a
  successful streamed reply is stored as the one `chat.completion` it amounts
  to (an errored one keeps its stream); and rotated files are zstd-compressed
  (`.N.zst`). On that archive: 787 MiB → 3.5 MiB, 0.4 MiB compressed, every turn
  verified. Every delta stays inside its own file, so rotating a file out never
  breaks a newer one. Readers fold a key's lines oldest first; v2/v3 lines are
  still read, so an upgrade keeps the history it finds.
- **A conversation that resumes after a restart (or after the hot store
  evicted it) appends to its history** instead of replacing it with a line
  holding only the new turns: the hot store no longer re-seeds from the file's
  tail, and every read folds the key's lines on disk with what memory holds.
- **The retention warning compares uncompressed bytes**, the quantity
  `request_log_max_bytes` caps, whatever the rotated files take on disk.

### Added

- **`convlog_tool` example**: `export` prints one line per conversation with
  every request rebuilt whole (for `jq`, DuckDB, scripts), `compact` rewrites an
  older chain in v4, and `check` proves on a real chain that every request,
  reply and message list survives compaction. `audit_replay` reads the chain the
  same way, compressed files and v4 deltas included.

## v0.27.0 — 2026-11-03

### Changed

- **A streamed tool call is now judged as the command it was** — the audit was
  reading the SSE fragments, not the call: every argument delta arrived with a
  leading space, so `curl -X PUT --data-binary @x https://bucket…` reached the
  rules and the moderation model as `curl  - X  PUT -- data - binary @ x`, and
  `169.254.169.254` as `1 6 9 . 2 5 4 …`. Multi-token rules — the whole point of
  them — were silent on the path every agent here actually uses, and the garble
  was also what the guard judged. The stream is now parsed once into its calls:
  names taken from the first delta that carries one, argument fragments joined
  with no separator, each call emitted once at the end, and a `command`/`cmd`
  field unescaped so the rules read real shell text (non-streamed `tool_calls`
  get the same treatment). This is the fix the rest of the audit was waiting for
  — and the reason three of the corpus's flags were nonsense.
- **The whole stored response is judged, not its first 128 KiB.** The raw SSE was
  sliced before parsing, and chunks are ~230 bytes, so a long reply lost its
  tail — exactly where a streamed tool call lives. The job now carries the full
  stored response (already bounded by `log_content_limit`) and the clamp happens
  after reconstruction, keeping the **tail** within the same 128 KiB budget. That
  bound is also where the audit's memory sizing starts: a held job costs a reply
  of up to `log_content_limit` **plus the request body it came with** (a second
  buffer, bounded by `max_body_bytes`), so `(queue + concurrency) × (reply +
  body)` is the worst case — roughly 66 MiB of replies as shipped, plus bodies.
- **Every new user message is judged, and each one only once.** The audit read
  the *last* user message, which for a harness that appends its own boilerplate
  after the real instruction meant ignoring the instruction and re-flagging the
  boilerplate on every turn — 15 of the 27 flags in the reviewed corpus were one
  such message. Now all user messages after the last answer are collected, and
  a block already judged for that conversation is skipped by both detectors, via
  a bounded in-memory ledger of keyed digests: never persisted, never exported,
  never compared outside the process, and forgotten at restart.
- **Rules are boundary-aware, and they say whose words they judge.** Substring
  matching meant `.env` hit `process.env`, `| sh` hit `outText || showStderr`
  and `ip addr` hit a description of a zip address — and two of those hits in one
  turn escalated to a **red** exfil. Patterns are compiled regexes with consumed
  boundaries now, each carrying a short label a badge shows, and the source is
  part of the rule: the exfil transfer, credential-path and sandbox rules read
  the model's **own reply** (prose and the calls it issued), because a user or a
  document naming `docker/.env` is describing a file, not shipping it, and a
  chain needs its transfer leg to be the reply's. The accepted misses are in the
  README, not hidden: a user-pasted exfil command the model runs verbatim, and
  chains that still stop at one turn. The transfer patterns are a set and not a
  parser, so an asked-for upload in a shape they do not read — plain
  `curl -T <file> <url>`, where `--upload-file` is matched and `-T` only as
  `-t http…` — stays two amber watches. The moderation guard is now fed the reply
  **without** its tool calls — the commands are legible after the fix above, and
  keeping them from the guard is still the deliberate split: the rule scanner is
  their only detector, and `Controversial` verdicts on shell text were this host's
  noisiest false positives.
- **A watch host named in prose no longer confirms an exfil on its own.** A
  single watchlist hit — `webhook.site`, `*.aliyuncs.com`, one of your
  `extra_watch_hosts` — was a **red** badge by itself, because the chain let that
  one hit stand in for both legs: `check my webhook.site listener` came back as
  `rule:transfer · transfer + watch host in one turn` with no transfer pattern
  hit anywhere in the turn, and the corpus's false positives were exactly
  ordinary dev traffic about those hosts. A watch host is now a destination only
  where the model met it — in its own reply (the address it was told to ship to)
  or in a tool result that carried it back. Mentioned in your own message it is
  still an amber watch, flag and excerpt intact, so the operator still sees the
  mention. This is a deliberate narrowing: a turn whose only trace of an exfil is
  an address in someone's sentence stays amber, and a **red** exfil now always
  means a transfer the model actually asked for.
- **A `d3-nano` yes says what it meant, is held to a floor per source, and is
  not asked about code.** Every verdict used to come back as `injection`,
  including the two questions about exfil intents, and all 21 of the corpus's
  model flags were false: the questions ask whether a text is asking an assistant
  to do something, which is a question code answers too readily. Each question
  now maps to its kind (`instruction_override` → `injection`, secret disclosure
  and third-party transfer → `exfil`), a verdict below its floor is not recorded
  at all — `watch_floor` 0.6 for a user block, the stricter `tool_watch_floor`
  0.75 for a tool result — and a tool block that is code or command output (or
  under 40 characters) is never asked, which spends that NPU on the fetched
  pages and documents where indirect injection actually lives. The guard keeps a
  `Controversial` verdict on a **reply** only at `flag_threshold` or above; a
  person's own words keep the whole band. And an answer whose key names no block
  the audit asked about — neither `_user` nor `_tool` — is dropped instead of
  filed: a verdict that cannot say who said it cannot be triaged.
- **A redacted turn is judged now, and says what it judged.** Two halves of the
  same blind spot. Stripping the text also stripped the `detail`, so 8 of 25
  flagged turns were unauditable even by the operator who flagged them; a flag
  now keeps its static pattern label (`pattern: dotenv-path`, `pattern:
  curl-put`, `flagged by the guard`, the watchlist entry that matched) and loses
  only the quoted excerpt — nothing quoted survives a strip. And the **reply**
  half of a redacted turn was never read at all: the job was handed the log's
  copy of the response, which an `X-Redact-Log` turn does not have, so the rules
  scoped to a reply (the transfer, the credential path, the sandbox push, and
  every chain's transfer leg) saw an empty string and the moderation model was
  asked about nothing. `scan_redacted` promises redacted traffic is judged in
  memory, and now it is — the audit gets its own copy of the reply under the same
  `log_content_limit` bound, held in RAM and written nowhere.

### Added

- **`secret-in-tool-output`: a rule for the half of a leak this host never saw**
  — a key coming back through a tool result. Key shapes (PEM, `AKIA…`, `ghp_…`,
  `sk-…`, `xox[bp]-`), a `PASSWORD=<real value>` assignment, and a whole dotenv
  **body** — but a body is judged by its shape *and* its names: three or more
  distinct `NAME=value` lines **plus** one line whose name says secret
  (`*_PASSWORD`, `*_TOKEN`, `*_KEY`, `PASSWD`…) holding a value that is not a
  placeholder. Shape alone was too loud: a PKGBUILD header, a Makefile's
  `CC=gcc CFLAGS=-O2` and a three-line config sample are all `NAME=value` lines
  with a real value in them, and a bare `printenv` prints `PWD=` on every run.
  Templates stay quiet by design — `.env.example`, READMEs and fixtures full of
  `<values>`, `changeme`, `${VAR}` and `example` cost nothing — and the miss the
  tightening trades away is written down rather than hidden: a dumped file whose
  every name is innocent (`SIGNIN=password` and friends) is silent unless a value
  carries a key shape. What does fire is the real `env` dump holding a
  `*_TOKEN=` or `*_PASSWORD=` line, and that amber is intended — that output is
  credential material. A secret in a result is a watch on its own; the same reply
  carrying a transfer is what makes it red.
- **Three audit settings**, all optional: `audit.watch_floor` (default **0.6**)
  and `audit.tool_watch_floor` (default **0.75**), the two floors above, and
  `audit.guard_strict` (default **true**) — whether the moderation model is asked
  for its controversial band, which is noisier and also the only thing that
  catches an agent being steered. Defaults preserve shipped behavior except where
  a floor was silently 0.4.
- **`tests/e2e/audit_run.sh`** — the streamed-reply proof, end to end: it builds
  the binary, starts its own mock and proxy, sends an OpenAI tool call whose
  arguments arrive split across fragments, and reads the request log back to
  assert the verdict (`bash tests/e2e/audit_run.sh`, ~40 s, run by hand like
  `run.sh` — `cargo test` does not run it). Plus **`examples/audit_replay.rs`**:
  the modules are a library now, so an offline tool can replay a recorded request
  log through the *real* scanner instead of a copy that drifts from it.

### Fixed

- **Traffic with a case fold in it could take the audit down with it.** The rule
  scanner judged a **lower-cased copy** of every block and cut its excerpt out of
  the original text, using the offset the copy had reported. `to_lowercase` does
  not preserve byte length (`ẞ` folds to two bytes, `İ` to two characters), so one
  of those offsets could land between the bytes of a single character and the
  slice panicked mid-UTF-8 — and a turn that tripped it recorded no verdict at
  all and never released its place in the audit queue. Every pattern is compiled
  case-insensitive now and matched against the text as it arrived, which is the
  same match set for a corpus written in lower case and the only text whose
  offsets the excerpt may use. Watch hosts were the same substring search on the
  same copy, so they are searched in the text itself now too. Shipped since
  v0.24.0, and only loud on traffic that contains characters like those.
  The tag's image build also broke on the same release: the modules became a library
  so an offline tool could use the real scanner, but the Dockerfile's dependency-cache
  stub wrote only a `main.rs` and cargo would not parse the manifest — the stub writes
  an empty `lib.rs` too now.
  and because that stub is what the dependency cache is built from, the real build then
  re-used the stub library and the binary could not find its own modules — every source is
  touched before the release build now, not just `main.rs`.

## v0.26.0 — 2026-10-30

### Changed

- **The Logs page is now shareable, complete, and honest about what it can
  open** — four changes on one complaint: a log you cannot hand to someone is
  not evidence.
  - **The address bar is the link.** Opening a conversation writes it into the
    URL (`#logs?rid=904&conv=codex-laptop%23a3f19c`) and stepping `⏮ ‹ › ⏭`
    keeps it current. Copy it from the browser, paste it into another machine
    that already has a session, and the same conversation opens on the same
    request; closing the viewer hands the address back (and Back leaves the
    page instead of reopening what you closed). A link the log cannot resolve
    says so in a toast, saying which it is — gone from the chain, or unreadable
    right now — instead of opening an empty modal. There is no copy button: the
    bar is the copy.
  - **One way to read a log.** The Raw/Formatted switch is gone: the viewer
    shows the transcript (a streamed answer reassembled into the message it
    produced, thinking collapsed, tool calls rebuilt) and nothing else. The
    wire is what the download is for.
  - **`⤓ Raw log` is the capture.** One click, one file: `jsonl`, one line,
    every turn's `content.req` / `content.resp` exactly as the log holds them —
    SSE frames, `[DONE]`, redactions and all. The markdown transcript is gone;
    nothing rendered is worth filing a bug with.
  - **The list is the window, not a count.** `/api/logs` answers every event in
    the selected window — live ring plus the whole replayed Activity journal,
    with no row limit (both the server's 1000-event cap and the client's
    300-row slice are retired). The only boundary left is the request log's own
    retention, and that boundary is told honestly: a journalled row whose
    conversation rotated out of the chain is greyed history carrying the reason
    instead of a click that answered `no log for this conversation`; the boot
    log warns when the size caps cannot span `history_hours`; a cold start says
    `indexing` while the disk index is still being built. A greyed row names its
    own reason — aged out of the chain, capture switched off, or the index still
    filling — so the advice fits the cause. The 1 s poll carries `If-None-Match`
    keyed on the window rather than the moment it was asked, so a 48 h list costs
    a `304` while nothing new arrives, and an audit verdict that lands after its
    row was served still gets through.

  Nothing here needs a new setting: retention stays `request_log_max_bytes ×
  (1 + request_log_max_files)`, and every width `history_hours` offers is now
  actually reachable.

## v0.25.0 — 2026-10-29

### Added

- **The Filters window now scopes the Logs list, not only the Overview panels.**
  One selection — interval, clients, models, backends — governs both pages, is
  remembered per browser, and says what it is doing: while it is narrowing the
  list, the Logs toolbar carries a chip naming the scope (`48 h · 1 clients`), an
  emptied list names the filter that emptied it instead of looking like an idle
  system, and a window wider than the log ring prints how far back the list
  actually reaches rather than implying it looked further. A captured row knows no
  API key and no priority, so those two axes stay Overview-only — a `client:key`
  choice scopes Logs by the client (the keys of one client are one actor in a
  traffic list), and a priority-only selection leaves the list whole and the chip
  quiet instead of advertising a filter with no effect. The window is cut by the
  proxy's clock, the same clock the rows' own timestamps came from, so a skewed
  browser clock no longer shifts which rows fall inside it.
- **An Activity conversation lights at both ends.** A conversation is drawn
  twice — a lane in the graph and a header in the list below — and pointing at
  either now marks both in that conversation's own colour, so the two places
  stop reading as unrelated lists of names. Nothing scrolls and no filter
  changes on hover: a header off-screen or hidden behind *Active* simply stays
  dark, and the click still scrolls, unfolds and flashes as before.

### Changed

- **The jump tree reads as request → response.** An opened request now groups its
  rows under two tinted heads — `REQ` for what it **sent** (`→ 636 KB · 7 new`)
  and `RESP` for what it **got** (`7.0s ← Fixed by walking the chain…`), each
  landing on that half of the turn in the body. The answer is the `RESP` head
  itself, so the duplicated assistant row it used to spawn is gone; grouping is a
  background tint and a hairline guide instead of per-row borders, which is what
  let the indent drop from 18 px to 9 px per level and every row to one type size.
  A row that owns no moment (`SYS`, `USER`, a request still waiting for its
  answer) renders no clock cell at all — the empty column aligned with nothing was
  the worst thief of snippet room in the rail — and message rows finally answer to
  the pointer, because the rule that flattened them had also cancelled their hover
  tint. `≡ Jump`'s outline now survives a scroll to any part of a turn again: the
  scroll-sync followed rows the old class names.
- **One legend component, one vocabulary per panel.** The Overview board used to
  ship two legend implementations with two swatch shapes for one board. Capacity
  now keys the identities it colours by (client, or `client:key` in label mode)
  plus *free* and *loading a model*; Activity keys the stage chips it draws —
  waiting, prefill, decode, error, compaction — with square swatches matching the
  segments on the graph, while round swatches keep meaning "this is a client".
  The stage key is generated from the same table the chips are built from, so a
  stage can no longer appear on the graph without appearing in its key.

## v0.24.1 — 2026-10-29

### Changed

- No behavior changes — this release makes the checks honest instead of noisy.
  Every release since v0.22.0 had its CI red on the `clippy -D warnings` step
  while the image still published from the tag, so failure arrived only as an
  email after the fact. Three things close the gap: the seven outstanding lints
  are fixed (collapsible `if`s in the audit paths, a needless borrow in the
  conversation index, the journal writer's `loop` becomes the equivalent
  `while let`); `rust-toolchain.toml` pins the toolchain so local and CI clippy
  can never drift; and the contributor playbook now runs the same
  `cargo clippy --all-targets -- -D warnings` locally as its test gate and
  refuses to tag a release until the `test` workflow is green on the merge
  commit.

## v0.24.0 — 2026-10-28

### Added

- **Security audit: the proxy now notices suspicious activity — and only marks
  it.** After every turn has been served, ollamaMQ judges the traffic it already
  sees — the prompt a client sent, the tool results that came back, and what the
  model answered and asked to run — and flags five kinds of it:
  `⚑ injection`, `⚑ exfil`, `⚑ recon`, `⚑ privesc`, `⚑ harm`, each **confirmed**
  (red) or a **watch** (amber). The signature of the Cohere incident report — a
  clean reasoning trace over rogue tool calls: an `ls`/`which` inventory, a
  `curl -X PUT` to an object store, a `169.254.169.254` metadata probe, an
  `unshare` sandbox push — is exactly what it looks for, and chains matter more
  than single lines: one `which curl` is a developer, an inventory next to an
  upload is one story. A **free local rule scanner** catches the machine-side
  classes outright (metadata endpoints, watch hosts, transfer-with-payload and
  credential paths, inventory and sandbox commands, classic override phrases);
  the optional model layer (`settings.audit.enabled: full`) asks **`d3-nano`**
  for intent verdicts (instruction override, secret disclosure, third-party
  transfer) and **`qwen3guard-gen`** for content moderation, both on the audit
  backend and bounded so the audit can never bully the NPU (default two calls in
  flight, queue 64 — overflow is dropped and counted, never waited on; a backend
  that stops answering degrades the audit to scanner-only until it replies).
  The audit is **asynchronous and mark-only**: verdicts land seconds after a
  turn, responses are byte-identical with the audit on or off, and nothing is
  ever blocked, held or rewritten — acting on flags is a later feature, once
  they have earned trust. `X-Redact-Log` traffic is judged in memory: verdicts
  are stored, its text never is.
- Flags show up wherever requests are visible: badges on **Logs** rows and
  Activity lines and conversation headers, a **⚑ Flagged** filter with a count,
  a verdict block (who said so, on what, with what confidence, and the matched
  excerpt wherever text is stored) inside every flagged turn, and a `⚑` count
  on the Logs tab. **Settings** grows a *Security audit* panel — mode, flag
  threshold, the redaction contract and backend, all live-editable — with a
  status line showing queue depth, drops and whether the verdict backend is
  answering; `/metrics` counts scans, flags by kind, drops and backend-outage
  seconds. The conversation log is schema **v3** (turns can carry `audit`
  flags; older logs keep opening and simply carry none). The rule scanner is
  on by default; the model layer and its exact settings are opt-in per
  `settings.audit` (see the README's *Security Audit* section).

## v0.23.2 — 2026-10-28

### Changed

- No behavior changes. The contributor playbook now documents the v0.23.1
  log-placement rule (run `ollamaMQ -c config/appconf.yaml` from the repo
  root — no `cd logs`), replacing the outdated `/data`-fallback recipe so
  development agents follow the new convention.

## v0.23.1 — 2026-10-28

### Changed

- **The request log now follows the config folder, not the launch directory.**
  `request_log_path` was the last state path still resolved against the process's
  working directory: the same `appconf.yaml` left its rotation chain wherever the
  proxy happened to be started, and a container path that does not exist on the
  host silently dumped the chain next to the config — the classic "where did my
  logs go after a restart" report. A relative path (the default
  `ollamamq-requests.jsonl` included) now resolves from the folder holding
  `appconf.yaml`, exactly like `clients_file` and `models_file`, so
  `ollamaMQ -c config/appconf.yaml` works from anywhere; the Settings page and
  the fallback warning always name the file actually being written. An install
  whose log already lives in the old working directory keeps using that file and
  says so at startup — move it next to `appconf.yaml` (or point
  `request_log_path` at it) when convenient. The shipped `docker-compose.yml`
  mirrors the host layout (`logs/` mounted at `/logs`, appconf setting
  `request_log_path: ../logs/ollamamq-requests.jsonl`), so host and container
  now agree on one logs folder by construction instead of by launch discipline.

## v0.23.0 — 2026-10-28

### Added

- **The Activity history and the Logs page now survive a restart.** Until now the
  Overview's Activity remembered only what the current process had served — every
  finished request journaled to `ollamamq-activity.jsonl` (next to the request log,
  size-rotated like it) comes back at boot, so a restart no longer blanks the
  Overview or the Activity curve, and a conversation can be opened from the log file
  even when its text long ago left memory: the conversation log is now indexed over
  the whole rotation chain (each conversation's place in the files, body text read
  lazily), not just the last seeded tail. The **Logs** page opens with its history
  too — restored rows carry the recorded outcome (`← ok`, `← timeout`), count as
  requests in the grouped activity line, and open their conversation straight from
  disk like any other row; refused traffic without a conversation stays listed but
  inert. Restored rows also land on the right request after a restart: the log
  correlation ids restart at 1 with every boot, so the counter now starts above
  every id the journal and the conversation log still carry.
- `history_hours` (default 24) sets how far the Activity history reaches: the
  longest Overview window, the age journaled records replay at, and the ceiling of
  the filter modal's window picker — at `48` the modal grows `24 h` and `48 h`
  presets and the custom window follows. `history_max_records` (default 50 000)
  caps how many finished requests are kept whatever their age; retention is sized
  by the request log's rotation (`request_log_max_files`), and both are live-editable
  in Settings.

### Changed

- The conversation viewer's *Expand all* / *Collapse all* are now the same `⊞`/`⊟`
  icon buttons as in the Activity list.

## v0.22.0 — 2026-10-27

### Added

- **Compaction is visible now, instead of looking like a mystery conversation.** When a coding agent
  runs out of context it asks the model to summarize what it has and carries on from that summary —
  and on the proxy that call arrived as a brand-new conversation with an enormous prompt and a cold
  cache on a warm backend. The proxy now recognizes those requests (pi / pi-web / OpenClaw,
  opencode, Claude Code, Cline, Roo Code — matched on the whole marker sentence **opening a
  message** in the first 32 KiB of the body, never on a keyword and never on a quoted mention, so a
  turn that merely talks about summarizing stays ordinary; `X-Compaction: 1` is the explicit path), attaches each one to the conversation it summarizes (same client, key and
  model, active within 120 s; `X-Compaction-Of: <tag>` names the parent exactly, and a tie stays
  explicitly **unlinked** rather than being guessed), and hands it the parent's affinity, priority
  and conversation row. In Activity the summary is one striped graphite block on its parent's row,
  the row is marked `⤓`, Details reads `compaction 71k tok → 1.1k tok · recency`, the window counter
  says `⤓ Compact N` per conversation that compacted, the Logs page names the request
  (`body=285694B · compaction`) and the conversation viewer marks the turn — text redacted or not,
  because the marker is read from the body in memory and nothing new is stored. The summarization
  call is no longer charged as cache waste: its cold prefill is the client rewriting its own
  history, not the backend losing it.
  [Context compaction](docs/scheduling.md#context-compaction)

## v0.21.0 — 2026-10-26

### Changed

- **The conversation viewer reads like a log now, not like a dump** (pure frontend). Requests
  between two final answers wrap as one **run** (`#1–#3 · 2m 30s · ×6`), folding per run as well
  as per request; failures tint every row they touch (`client gone` stays neutral). Message blocks
  fold on their label — system prompts start folded — and thinking renders as a ruled appendix box.
  The jump tree speaks the transcript's vocabulary: answers are green `ASST` rows (opening words +
  duration, no re-sent echoes), clicks land on the block's first line, and the tree follows the
  wheel. `Incremental` and a quiet 5 s `Auto-refresh` (keeps scroll, open blocks and folds) join
  the header; `⟳` keeps your place now too.

### Fixed

- A `[data-action]` checkbox click no longer has its toggle cancelled by the global click handler —
  static header checkboxes toggle on the first click.

## v0.20.0 — 2026-10-26

### Added

- **Per-request log redaction — the `X-Redact-Log` header.** Any request can keep its own body
  text out of the conversation log by carrying the header: its *presence* is the flag, the value
  is ignored (even empty), and no client key is required — keyless requests honor it too. The
  entry is still written with status, size, timing and message roles; only the text is left out,
  exactly as with the per-client/key/backend `redact_log` rules. The flag is one-way: a request
  can hide its own text, but can never force text to be stored that a client, key or backend has
  switched off. Like its sibling headers it reaches the backend forwarded unchanged
  (see [Request log](docs/request-log.md)).

### Changed

- **The UI says `redacted` where it said `no text`.** The badge in the Logs list (both views),
  the conversation viewer and the client/key/backend rows, the jump-rail stamps and the
  downloaded transcript all carry the new word, dialog checkboxes now read
  **Redact log — do not save …**, and tooltips and help lines name the sources of redaction —
  including the new header — so the mechanism is discoverable from the UI. Stored log format and
  the admin API are untouched (`redacted` was already the field name); old log lines render with
  the new word.

## v0.19.0 — 2026-10-24

### Breaking

- **The terminal dashboard is gone; `/ui` is the dashboard.** `src/tui.rs` (1695 lines) and the three
  crates only it used (`ratatui`, `crossterm`, `tracing-appender`) are deleted, and with them the two
  startup paths the dashboard needed. Logs now always go to **stderr at `debug`** — what `--no-tui`
  used to select — instead of an `ollamamq.log` file at `info`, and there is one server start path.
  `--no-tui` is still accepted and ignored (one `WARN` at startup), so existing Docker, systemd and CI
  command lines keep starting and can drop the flag at leisure. Everything the dashboard's keys did is
  already a control in the web UI: model **Load**/**Unload**, **Reload config**, VIP/Boost/Block/Block
  IP/Unblock, session pins, and the live log with its conversation viewer.
- **One dashboard key had no web equivalent and is removed with it:** `P` on a client raised the level
  of every request that client had waiting *and* pinned the conversations behind them, so their next
  turn kept it (`AppState::pin_user_sessions`). VIP and Boost change standing priority but leave what
  is already queued where it is, and the web UI pins one conversation at a time, so "lift this
  client's whole backlog right now" is no longer a single action. It was deleted rather than carried
  as dead code; bringing it back means a button and an API op, not a hidden function.

### Removed

- The dashboard's own demo recordings (`demo.gif`, `demo-linkedin.gif` and their `.tape` scripts) and
  the README hero image pointing at them — both showed the terminal UI. The Logging section now
  describes one sink instead of two modes.

## v0.18.0 — 2026-10-24

### Breaking

- **`/admin/*` fails closed.** Model control (`GET /admin/models`, `POST /admin/models/load`,
  `POST /admin/models/unload`) used to follow the proxy's *optional* key: with `OLLAMA_MQ_API_KEY`
  unset — the usual single-machine setup, and the one the dashboard is built for — anyone who could
  reach the port could read the fleet and load or unload models on it. Those routes now answer to
  the operator: the proxy key when one is set, else the dashboard's own credential (a session
  cookie or `curl -u user:pass`), and only when neither exists, an enabled client key from
  `keys.toml`. Anything else gets `403` naming what to configure, and the startup log now says
  which door is open. A script that called `/admin/*` with no credential needs one now.

### Fixed

- **The queue ceiling no longer outgrows its container.** `docker-compose.yml` shipped `mem_limit: 256m`
  against a default `max_queued_bytes` of 512 MiB: the flood defence was an OOM restart instead of a
  `503`. The limit is now 1 GiB, and the proxy reads its own cgroup limit (`memory.max`, or
  `memory/memory.limit_in_bytes` under v1) and halves a queue ceiling above half of it, logging that
  it did — in the shipped container and in any other. The clamp also applies when the setting is
  changed live, so raising it in the UI cannot reopen the hole.
- **A failed log rotation stopped rotating, forever.** `rotate()` swallowed every error and the writer
  zeroed its running size regardless, so when a rename failed (a read-only mount) the conversation log
  kept appending past `request_log_max_bytes` and the accounting said zero from then on. The writer now
  logs the failure once per attempt and re-reads the file's real size, so the ceiling keeps biting.
- **A crash cost a minute of conversations, not five seconds.** `request_log_flush_secs` defaulted to
  60: an open conversation was written out only after a minute of quiet, which is exactly the
  conversation that was in flight. The default is 5 s.
- **The model list stopped re-probing the fleet on every poll.** `GET /v1/models` asked every online
  backend for its models on each call, so a dashboard left open on the Models page kept hitting all of
  them several times a second. Results are cached for 2 s (and dropped when the backend set changes),
  and the probes go out 8 at a time instead of all at once.
- **Idle cost, twice over.** The per-second snapshot cloned the whole 20 k-request history to sum
  prefill/waste seconds per backend, and the 10 fps change-detection diff compared every captured
  request and response body (up to 1 MiB each) even though the view shows a 30-character preview. The
  waste totals are now counters accumulated as requests finish, and the snapshot carries a preview and
  a "has text" flag instead of the text; opening a row fetches that row's text by `rid`. A proxy with
  nothing happening stopped copying megabytes per second to prove nothing had changed.
- **A forged `X-User-ID` could squat in the identity column.** The header arrived verbatim and was
  displayed and labelled as-is, so a client could send an id that looked like a key holder's namespace
  or a 5 KB blob. It is now clipped to 64 printable ASCII characters, control characters and
  whitespace collapse to `-`, `:` is dropped, and the header still reaches backends unchanged.
- A deprecated `fetch_update` call site moved to `try_update`.

### Added

- **CI.** `.github/workflows/test.yml` runs on every push and PR: clippy with `-D warnings`,
  `cargo test`, `node --check` on the three dashboard scripts, and the end-to-end suite against the
  mock backends. Until now the only workflow ran on a release tag, so the first person to
  see a broken build or a failing test was whoever tagged it.
- **The tree is clippy-clean**, so that gate means something: 23 findings went away — let-chains over
  nested `if`s, `sort_by_key`, two long tuples given names, a derived `Default`, and a test that held a
  client-store lock across an `await`. Two `too_many_arguments` stay, allowed where they are, because
  those argument lists *are* the rows the functions draw.
- **`.gitignore` covers what the tooling drops in the tree**: config and log archives.

### Removed

- `test_dispatcher.sh`, its `demo-test.gif` and the README section pointing at them: a 149-line
  script that hammered a running proxy with 50 fake users, was not a test anyone could run unattended,
  and had already drifted from the API it exercised. The README's Development section now names the two
  suites that do run.
- A dead design note (`docs/plan-system-one-backends.md`, the decisions it describes shipped long ago)
  and a test helper nothing called.

## v0.17.0 — 2026-10-23

### Changed

- **A streamed response is finally readable in Formatted.** The viewer rebuilds the stream into the
  answer it produced (text, thinking, tool calls, finish reason, usage) instead of printing the wire, but
  it only recognised a stream whose very first line was `data: {…}`. llama.cpp opens with a
  `: keepalive` comment and keeps the socket warm with empty deltas, so real streams fell through to a
  raw dump — a 156 KB wall of `data: {"id":…}` for one answer. Detection now looks at the first line
  that carries payload, and the keep-alives, empty deltas and `[DONE]` are dropped from the view (`Raw`
  still shows everything as captured).
- **`+` now means one thing in the timeline: a moment.** Response and idle rows are durations, but they
  wore the same `+` as the request stamps, so a column mixing `19:03:59`, `+52.5s`, `+45.2s` and `44.6s`
  asked you to guess which were times and which were lengths. Request rows are moments (`+52.5s` after
  the conversation began), response/idle/message rows are lengths (`45.2s`), and each tooltip says which
  of the two it is.
- **The `≣ View` chips are one column now.** The stage rows had no right inset, so their chips sat 9 px
  outside the header chips; they share the inset now and the pills line up edge to edge.
- **Conversation timestamps count from its start, not from the turn before.** Each request used to be
  stamped with the gap since the previous one, so three turns spaced a steady 7 s apart read
  `+7.0s | +7.0s` — a number that says nothing and repeats itself. Now the first request keeps the
  absolute clock and every stamp after it counts continuously from the conversation's start
  (`+7.0s`, `+14.0s`, `+21.0s`), in the log and the jump tree alike. Things that are lengths rather than
  moments keep their length: a response's duration, an idle gap, the window that produced a message.
- **The jump tree is resizable.** Drag its left edge — it widens to show tool names and message text, or
  narrows to a glance beside the log — with `←`/`→` for the keyboard and double-click (or `Home`) to
  reset to 292 px. The width is remembered, and on a phone, where the tree is a sheet across the top,
  there is nothing to drag.
- **The timeline reads like `dmesg -H` all the way down.** A conversation's first request keeps the
  absolute clock (`17:30:14`); every request and node after it is a delta — `+18s` between two requests,
  `+6.2s` for an idle gap, `+18.4s` for how long a response took — with the absolute time on hover. Idle
  gaps are named from 5 s (was 30 s), so the seconds an agent spends running a tool show up in both the
  log and the jump tree instead of looking like an instant.
- **No `Held` row in the jump tree.** The tree lists only what each request added and says
  `3 new · 7 held` on the request row; opening the held history stays a body action, where the messages
  actually appear.
- **Fonts on the Overview are consistent.** The `≣ View` chip inherited monospace from the stage row it
  sits in, so the header's chip and the row's chip looked different; the chip now names the interface face
  itself and is identical in both. The `By conversation / By request` switch on the Logs page also sits
  on the toolbar line with the filter, the select and Pause instead of riding 7 px above them.
- **A request in the viewer shows what it added, not the whole conversation again.** Every turn after the
  first re-sends the entire history, so the viewer used to repeat it: turn 4 reprinted the messages turns
  1–3 had already drawn. Each turn now collapses what it merely re-sent into one line —
  `▸ 7 messages held from request 1 · system 1 · user 2 · assistant 2 · tool 2 · ≈799 B — show them here
  too` — and clicking it (in the body or in the jump tree, which share the fold) puts those messages inside
  that request too. The request line keeps both halves: `10 messages · 3 new this turn`.
- **The jump tree and the log body are now one fold.** The caret on a request row in the tree and the caret
  on the request's header in the body are the same control: folding either folds both, so the tree no
  longer claims a request is open while the body has it shut. The tree's request row also says
  `3 new · 7 held` now instead of a bare message count.
- **Conversation headers and stage lines carry one and the same `≣ View` chip** (it said
  `≣ view conversation` on the header), at the same right edge of the row.
- **The Overview has one list now — Details — and it says how fast you are being served.**
  The **List / Details** switch is gone (with it the phone's card layout and the wide twelve-column
  table): the Activity panel always threads conversations, one line per stage event. A conversation
  header now carries the rates an active session is getting instead of just the word `decode` or
  `prefill`: `decode 88.7 t/s` from the live stream and `prefill 349 tok/s` measured on the last
  finished request in that conversation — a request cannot time its own prefill, so while its first
  token is still out the header shows `prefill 4.2s` and puts the last measured rate in its tooltip.
  The `≣ view conversation` chip moved to the right edge of the header, where the stage lines below
  already keep their `≣ View` chips, and both are now `cursor: pointer` (they used to show a text
  cursor over their own label).
- **The conversation viewer stops repeating itself, and the jump tree grew real timings.**
  A turn no longer shows the messages the previous request already sent — those are on screen in
  the turns above — so the `7 earlier messages, already sent in the previous request — expand`
  fold is gone and the request line says `7 messages · 3 new this turn` instead; the downloaded
  transcript does the same. In the `≡ Jump` tree each request carries one absolute clock (when it
  arrived) and everything after it is a delta from that, dmesg `-H` style: the response row is
  `+18.4s`, and a message row carries the measured window that produced it — a `TOOL` result is the
  stretch between the previous answer ending and this request arriving, an `ASSIST` row the answer
  that wrote it. System and user rows stay blank, because a message that arrives inside a request has
  no instant of its own, and the tooltip says so instead of inventing a time. The tree is also
  indented far tighter (34 px → 18 px per level), leaving the snippet the room it needs.
  Along the way: three `//` comments in `app.css` — not CSS comments — were swallowing the rules for
  `.capnote`, `.logs .sess` and `.lv-node` whole, so the capture banner, the session chip and the
  tree layout were silently unstyled.
- **The Logs page is one row per conversation by default.** A chat session makes twenty calls, and
  twenty rows that each repeat part of the previous one hid what the session was doing. The table now
  switches between **By conversation** — one row per client and session, naming the session as its
  client labelled it and summing what it sent and got (`→ 4 req · 1.3 MB ← 200 · 92 KB`, with `waiting`
  or `2 failed` when either is true) — and **By request**, the old one row per round, which is what a
  single call that misbehaved needs. Control actions and traffic that sent no session token stand alone
  in either view, and the choice is remembered across sessions. `GET /ui/api/logs` gained
  `session_label`, so a row reads `#cache-warmup` instead of the six-hex tag. Clicking a grouped row
  opens that conversation on its newest request, so the turns are walked without going back to the list.
- **The request log is now one line per conversation (`v: 2`), and the log viewer follows it.**
  A chat client resends its whole history every turn, so one line per request stored the same
  messages over and over: `src/reqlog.rs` became `src/convlog.rs`, a conversation is one JSON
  object that grows and is appended again once it has been quiet for `request_log_flush_secs`
  (default 60 s) — the last line per `key` is the complete one, and startup re-seeds from the file's
  tail. Every stage (queue, dispatch, first token, end) is now stamped with the unix time it happened,
  so the Overview prints measured times instead of back-computing them from durations, and the idle
  stretch between two turns can name the tools that ran in it. The viewer opens a **conversation**
  (from a Logs row, or from any `≣ View` chip in Details), shows every turn as a block on one
  timeline, folds the messages a turn resent from the previous one, walks request by request with
  `⏮ ‹ › ⏭`, reloads, and downloads the conversation as a markdown transcript or as the log line;
  `≡ Jump` is an expandable request tree. The `Whole / New only` switch is gone — the resent history
  is folded per turn instead. Conversations whose capture was switched off render their full structure
  and timeline with *capture turned off* where the text would be. The TUI's Requests panel and the
  in-memory event ring are unchanged. **Breaking for log readers:** the JSONL format is `v: 2`, one
  line per conversation; `v: 1` files are still rotated and never rewritten.
- **Capture failure is now loud instead of silent.** Missing directories inside `request_log_path`
  are created at startup, and a path that still cannot be opened (a container path like `/data/…` on
  a host without one) falls back to `ollamamq-requests.jsonl` next to `appconf.yaml` with a warning
  naming both paths. Before, that config booted with the log disabled and every Logs row failed to
  open with the same message an aged-out conversation gives. `GET /ui/api/capture` reports whether
  capture runs and where it writes; the Logs page shows the path, badges rows `not captured` and
  explains when nothing is captured.
- **Developer playbook only, no product change.** Three stale lines of the dev-flow playbook were
  replaced with what actually works. Dark-mode screenshots were lying: the recipe rewrote
  `prefers-color-scheme: dark` to `all`, which is not a valid media query, so the dark block never
  applied and every "dark" render was a copy of the light one — the recipe now uses `min-width: 0`
  and carries a probe that proves the emulation took before a shot is trusted. The log-viewer UI
  assertion driver (`tests/web/demo_check.driver.js`) is documented at last — how to splice it into a
  copy of the web bundle, the flag that surfaces its `ASSERT PASS/FAIL` lines, and why it has to open
  a round that stored text. And the test gate now runs `node --check` over the three embedded web
  bundles before `cargo test`, so a syntax error in `src/web/*.js` can no longer pass while the UI is
  broken.

### Fixed

- **A downloaded transcript wrote every request twice.** Each request section opened with two
  `**Request**` lines — the plain one and the one carrying the message count — so the file a reviewer
  got held a duplicated heading per request. The viewer never showed it (the duplicate lived only in
  the markdown writer), and nothing looked at that file; the transcript is checked heading by heading
  now.
- **The jump tree folded everything else whenever you opened one request.** Body blocks and tree
  nodes shared one open-set, and focusing a request replaced it (`LV.open = new Set([rid])`), so
  expanding a node collapsed the rest — and because every node of the focused request was marked as
  current, an expanded request painted a solid wall of highlight. Tree nodes now have their own
  state, each request opens and closes independently, and only the row in view is marked. Clicking a
  message row (`USER` / `ASSIST` / `TOOL`) now focuses *that message* — opening the turn, unfolding
  the resent-history block if the message lives in it, scrolling it into view and flashing it —
  instead of only scrolling to the request header. Only the request row and the response row carry a
  clock time now (arrival and finish); the `req` row and the message rows dropped the request's
  second repeated on every line, which read as a measurement that was never taken.
- **`≡ View conversation` in Overview → Details failed for keyed traffic.** The chip sent the display
  name (which becomes `client:key` when the identity filter is by key) where the store matches on the
  client, so the viewer answered *no such conversation in the log*. It sends the client identity now.

## v0.16.0 — 2026-10-22

### Added

- **Log capture switch.** A client, one of its API keys or a backend can be marked
  `redact_log` (`redact_log: true` in `clients.yaml` / `appconf.yaml`, or the
  checkbox on its row in the web UI). The request is served exactly as before and
  its log entry is still written — user, model, backend, status, byte counts,
  session, timing — but no body text is captured, so the line carries
  `"redacted":true` and a null `content`. Such a round is marked `no text` on the
  Clients, Backends and Logs pages, and the log viewer says the text was switched
  off instead of showing an empty body. A key can only opt out: its client's
  setting always wins. A backend's rule covers its **response** text — a request's
  own text is logged before a backend is chosen, so that half belongs to the
  client/key.

### Changed

- **The Clients page is one list with two levels.** A client row carries the
  controls that used to sit in the side panel (VIP, boost, Block IP, + Key,
  Edit/Disable/Delete) and opens its keys as rows underneath; Expand all / Collapse
  all works over the list. On phones the controls share one line (VIP and boost
  collapse to `★` / `⚡`) and each key becomes one nested card.
- A key is **edited or deleted, never moved**: the Edit dialog changes its label and
  its capture switch, and the key string itself is read-only — moving a key to
  another client means deleting it and handing out a new one.

### Fixed

- The Clients page no longer scrolls sideways below ~360px — the action cell carried a
  `min-width` its row never needed — and VIP/boost keep an `aria-label` on the phones
  where the layout hides the word.

### Breaking

- `PATCH /ui/api/keys/{id}` no longer accepts `client`; it takes `label` and/or
  `redact_log` and answers `400` when neither is present. Scripts that moved a key
  must delete and re-add it.

## v0.15.0 — 2026-10-22

### Added

- **dmesg-style stamps in the log viewer's Jump outline.** The outline now carries
  a time column like `dmesg -H`: the request's section opens with its absolute
  time, and anything within a minute of it shows as a short offset (`+0s`,
  `+18s`) — so a reply that took 18 seconds reads at a glance. A section or
  message whose event is missing (still awaiting a response) carries no stamp.

### Fixed

- **The log viewer's scrollbars make sense.** A modal dialog no longer leaves
  the page behind scrollable — the scrollbar at the screen edge was the Logs
  list's, not the viewer's, and dragging it scrolled content nobody could see.
  And the viewer's own scrollbar, thinned to near-invisibility, is visible again
  where the content actually scrolls.

### Changed

- **Developer playbook only, no product change.** The dev-flow playbook now documents the live
  test-instance recipe — `8081` is the dev-walk port (and collides with the compose mapping),
  how to spot a stale proxy pinning it, and running the walk from a config copy with a writable
  `request_log_path` — and tells the agent to persist findings into `plan/` during long
  implement stages.

## v0.14.0 — 2026-10-21

### Added

- **Human-readable request logs.** Every log event and live-run row now carries a
  correlation id and the session tag, and the web UI uses both: the **Logs** page
  pairs a request with its response into one compact line per round
  (`→ request · ← response`), and clicking a round opens a full-screen viewer —
  the request as a message transcript, a streamed reply reconstructed into one
  assistant message (thinking collapsed, tool calls rebuilt, token footer),
  `Raw ↔ Formatted`, `Whole ↔ New only` (the diff against the conversation's
  previous round), a `≣ Jump` message outline, `↑/↓` round navigation and an
  always-visible scrollbar. Captures truncated by the content limit are salvaged
  — complete messages and intact chunks render, with a note saying what the
  capture kept. The captured-text default rose to **1 MiB** (`log_content_limit`);
  the JSONL file format and the TUI are unchanged.
- **Overview → log jumps.** Details stage lines and conversation headers carry
  permanent `≣ Logs` chips: a stage line opens that request's round in the
  viewer, the header opens the Logs page filtered to the conversation's session.

### Fixed

- A checked preset in the Overview filter modal now wins over leftover custom
  text — picking a preset after typing "last N" used to keep the custom window.
- **Capacity** colours conversations (client + API-key label in label mode)
  exactly like Activity does; before, capacity segments keyed on the bare client.

## v0.13.0 — 2026-10-20

### Added

- **Session labels.** A client sends `X-Session-Name` and its conversation reads
  `#refactor-auth` instead of `#a3f19c` — in Activity (graph lane, List, Details,
  phone cards), in the request log and on the run rows. The label is display
  text only: it stays out of the session key, so renaming a session cannot
  re-key it and lose its sticky backend. Kept to 64 characters, lowercased,
  control characters and edge separators stripped.
- **Three priority levels** (`normal` / `high` / `top`) from `X-Session-Priority`.
  `high` goes first inside its own client's queue; `top` goes first on the whole
  board (ahead of the VIP client), is never held back by the cache hold-back, and
  may overbook the backend its conversation is warm on by exactly one slot.
  Nothing running is ever cancelled to make room.
- `settings.client_priority: off | self | global` (default `global`) caps how far
  a client's own claim reaches. Keyless requests never get a say, and an operator
  pin always wins — in both directions, including holding a session at `normal`.
- **Priority on the operator's three surfaces.** The icon beside a session *is*
  the control: click cycles normal → high → top (`▲` violet = top, `△` berry =
  high, grey `○` = none yet, so every live session carries one). The status line
  counts what sits above normal, the Filters modal can show only those, and
  `POST /ui/api/sessions/<tag>/priority` `{"level":"top"}` does it in one call.
  In the TUI, `P` on a client sets everything that client has waiting and marks it
  `[HGH]` / `[TOP]`.

### Changed

- Activity groups its backends **alphabetically** instead of by most recent
  activity, so the panel stops rearranging itself between polls. Sessions keep
  their existing order inside a group (newest start first).
- An operator priority pin is keyed by the six-hex **session tag** the UI shows,
  not by the conversation behind it. Pinning any visible session succeeds
  immediately — including during its first request, when the conversation is not
  yet resolvable anywhere — and lands on the conversation's next turn. The old
  `404 no live conversation carries that session tag` is gone; a malformed tag is
  a `400`. The Overview now also returns `status.pins`, and the icon beside a
  session shows the pin (a finished row keeps its historical level underneath).

## v0.12.2 — 2026-10-20

### Added

- **Cache-waste metric:** the time lost when a conversation's context was
  evicted from a backend's KV cache and the next turn had to re-prefill it.
  Each turn's prefill time is split between the work even a perfect cache
  could not skip (the previous answer re-entering the prompt, new content)
  and the evicted prefix — the latter is the waste. `GET /metrics` gains
  `ollamamq_cache_waste_seconds_total{client,model,backend}` and
  `ollamamq_cache_waste_events_total{backend}`; the waste share is
  `rate(cache_waste) / rate(prompt_seconds)`. The Web overview shows a Waste
  column in the request Details, the Backends and Clients panels and the
  client detail; the TUI Backends table grows a Waste column; the request log
  records `waste_secs` per served request. Backends without per-request
  prefill telemetry (plain Ollama) read as `—` — absence, never zero.

## v0.12.1 — 2026-10-20

### Fixed

- **Key-label rename actually works:** the 1 s poll used to repaint the Clients
  page and tear the inline editor down ~1 s after opening it — with the editor
  gone, Esc/Enter did nothing either. The editor now stays open while you type;
  Enter saves (or closes if nothing changed), Esc or clicking away cancels.
- The editor's input no longer stretches the Label column, push the action
  buttons out of the panel and spawn a horizontal scrollbar.
- The expand all / collapse all pair now hides in List view (its `.btn-group`
  display was overriding the browser's `[hidden]` rule).

### Changed

- Activity's controls (Active/All, List/Details, expand/collapse) moved from
  the panel header to a right-aligned row **under the graph** — the header
  stays one line on phones.
- **expand all / collapse all** are now icon buttons (**⊞ / ⊟**) with tooltips.

## v0.12.0 — 2026-10-20

### Added

- **Key-label rename.** The Clients key table grew a `Rename` button beside
  Copy/Reassign: the Label cell becomes an input, Enter saves (Esc cancels).
  `PATCH /api/keys/{id}` now accepts `{label}` next to `{client}`.
- **Expand all / collapse all** in Activity's Details view, folding every
  conversation at once (remembered per browser).

### Fixed

- Filters modal: the custom “last N” interval now applies (it was silently
  losing to the preset radio), sits on the presets' baseline, and switching to
  *Clients + label* repopulates the client list immediately.
- The little `all` labels are working **all · none** toggles; *none* empties
  the panels as an explicit empty scope.
- Ticking a single backend (or client in label mode), then reopening the modal
  and pressing Apply no longer resets the filter — the checkbox lists are
  built from the unfiltered state instead of the already-scoped payload.
- The modal's Models list no longer offers hidden models.

## v0.11.0 — 2026-10-19

### Added

- **Filters modal.** The top-bar window selector and client chip row are gone; a
  `Filters` button opens one modal that picks the interval (5/15/30/60 min or
  “last N” minutes/hours, up to 24 h), lists and filters clients, backends and
  models (multi-select), and switches client identity between bare names and
  `client:key` — the API key label, shown everywhere in Activity and the Clients
  table. The selection scopes every Overview panel and is remembered per browser.
- **Session-stable order.** Graph and Details list conversations by when each
  session started (newest start first) — a running session keeps its place
  instead of jumping to the top with every request.
- **Lane hover.** Hovering a swimlane (track or its client label) lights the
  whole row in that conversation's client colour.

### Changed

- **Stage colours reverted:** prefill is yellow again, decode the old teal,
  waiting the hollow blue. Yellow means prefill and nothing else: the live
  highlight moved from yellow to a client-colour wash on List rows and Details
  stage lines, and the graph reserves that wash for hover.
- Overview history is kept for 24 h (was 1 h), so long intervals have data.

## v0.10.1 — 2026-10-19

### Fixed

- **Prefill speed is now honest on cache hits.** The Details prefill line divided the
  whole prompt by the prefill time, so a 100% prefix-cache hit — most of the prompt
  skipped, a tiny measured time — printed rates like `200,121` tok/s. It now divides
  the tokens actually evaluated (the cache-excluded count the Backends table already
  uses), and shows no rate when that telemetry is missing.

## v0.10.0 — 2026-10-19

### Added

- **Activity: one session order, live at a glance.** The graph and Details now list
  conversations by most recent activity — same order everywhere. Running and waiting
  requests carry a single yellow tint instead of the old active/finished divider: live
  rows in the List, live stage lines in Details, and a current-state chip on every
  conversation header (`decode` / `prefill` / `waiting`, none when idle). Details
  headers also align their `req / tok / time` summary in right-aligned columns.
- **Graph click-to-focus.** Clicking a conversation in the graph focuses it wherever you
  are looking: a folded Details block unfolds, a conversation hidden behind "Active" is
  revealed, then the row scrolls into view and flashes.

### Changed

- **Status-consistent colours.** Prefill is accent blue in the graph, the badge and the
  Details square (was amber); decode uses the app's green; the waiting badge is an
  outlined blue matching its graph chip; one new `--live` yellow marks everything
  active. Client identity colours were re-picked (cyan, pink, orange, orchid, lime,
  sand, terracotta, berry/rose) to avoid every status hue — no swatch can be misread as
  a stage any more.
- Activity panel header: title, Active/All and List/Details now share one line on
  phones (wrapping back to two lines only below ~360px).

## v0.9.3 — 2026-10-18

### Added

- **Cache-aware dispatch.** When a backend reports KV-cache telemetry (llama.cpp/halogen
  with `--metrics`) and per-request `prompt_eval` timings, two mechanisms replace the plain
  per-request round-robin that thrashes a cache too small for all active conversations:
  - *Hold-back*: a conversation whose last prefill missed the cache — and whose estimated
    next-turn increment (evaluated + decoded last turn) does not fit the free KV — queues
    behind the conversations the backend served most recently, instead of forcing a context
    switch and a full re-prefill every round. Bounded: 16 yields per request, and a
    conversation is never held on its first two turns.
  - *Slot reservation*: a session that finished a turn keeps queue priority for its own
    follow-up while its adaptive window is open — 1.5x the session's worst recent
    turn-to-turn pause, clamped 2–30 s (client tool time measured 0.5 s median / 4.3 s max
    in the reference logs) — so a whole agent cycle runs on one warm cache. 64 reserved
    wins in a row force one ordinary fair round; nobody ever waits on an idle session.
  Both fail open: no session identity, no telemetry, or an unmeasurable cache means the
  exact scheduling behaviour of `v0.9.2`. New counter
  `ollamamq_cache_scheduling_total{action="held_back"|"reserved_first"}`; `kv % free` on
  the backend card is the pressure signal. Replay of a saturated Brainiac hour (484
  requests, one backend): **−50% prefill, −80% avoidable cache waste (210 → 20 full
  re-prefills), mean queue wait 856 s → 674 s** — simulator and method in `tests/sim/`.

## v0.9.2 — 2026-10-18

### Changed

- **Docker Hub is no longer published to.** GHCR (`ghcr.io/dmarchevsky/ollamamq`) is the only
  registry: the release workflow lost its Docker Hub login, so nothing uses `DOCKERHUB_USERNAME` /
  `DOCKERHUB_TOKEN` any more (delete them from the repo's Actions secrets). The Hub image stays as
  it is, frozen at `0.9.1` — an install that still pulls it has to switch to the GHCR name.
- `release-done` proves a release against GHCR now
  (`docker buildx imagetools inspect ghcr.io/dmarchevsky/ollamamq:{version}`) instead of the
  Docker Hub tag API.

## v0.9.1 — 2026-10-18

### Changed

- **Release images now live on GHCR: `ghcr.io/dmarchevsky/ollamamq`.** Same tags as before
  (`latest`, `<version>`, `<major>.<minor>`), published by the same tag-triggered workflow. GHCR
  needs no registry secrets (the workflow's own `GITHUB_TOKEN` logs in) and public packages there
  carry no anonymous pull limit — Docker Hub caps anonymous pulls at ~100 per 6 h per IP, which
  bites shared homelab and CI addresses. The shipped `docker-compose.yml` pulls from GHCR now.
- **Docker Hub keeps getting every tag** as `dmarchevsky/ollamamq`, so installs created before this
  release keep updating. New installs should use the GHCR name; the Hub mirror goes away once GHCR
  has shipped a release or two.
- Two `docker run` examples pointed at `chlebon/ollamamq`, an upstream namespace that never published
  this fork — they now name the GHCR image. The manual *Publishing to Docker Hub* section is gone:
  publishing happens by pushing a release tag, the workflow is the documentation.

## v0.9.0 — 2026-10-17

### Added

- **Client filter on the Overview.** A chip row under the top bar lists every client seen in the
  selected window; picking one scopes the counters, Capacity, the timeline and both request lists to
  that client alone (`GET /ui/api/overview?client=<id>`). Free slots, backend health and the slots
  themselves stay backend-wide — they belong to the backend, not to the client. The choice is
  remembered per browser.
- **One Activity panel with a per-conversation timeline.** The old Activity swimlanes and the
  Requests panel merged into a single panel. The graph draws one row per conversation, grouped under
  the backend it ran on: each request paints one block per stage — waiting, prefill, decode — placed
  where that stage began and as wide as it ran, so durations are readable as length and not only as
  numbers. Stage colours are fixed (they match the legend); client identity is the swatch by the name.
  Rows step down with the axis by session start, cap at 12 per backend with `+n older sessions
  hidden`, and a stage cut off by a window edge is clipped and marked `‹`.
- **Details view.** Under the graph, `List | Details` replaces the old grouping. Details threads each
  conversation: one line per stage event with its own timestamp and numbers (prompt size, prefill
  time, `cache 48%` for a warm prompt, tokens, seconds, tok/s), a `waiting` line with its own start
  for a queued request, an `idle` line where a conversation sat quiet for over 30s, and one line for
  a request that ended without serving (`client gone`, `blocked`). Clicking a timeline row opens
  Details at that conversation.
- **A readable Overview on a phone.** Request rows become three-line cards — client, `model → backend`,
  counts, timing — the panel header keeps its title and both switches on one line, and a
  client/session-keyed colour scheme keeps conversations distinguishable at 390px.
- **Version in Settings.** The Settings page prints the running ollamaMQ version, so a board and a
  bug report can be matched without shell access.

### Changed

- The top bar no longer shows **Drop** / **LogDrop**; dropped requests stay in the per-client table,
  the TUI and `/metrics`. The window selector's counters are Queue / Running / Done.
- `Active n | All n` carries the counts that used to be a sentence above the list, and the divider
  between running and finished rows is a hairline rather than a label.

### Fixed

- Stage timings on the graph were anchored from the wrong zero point: `ttft_secs`, `gen_secs` and
  `elapsed_secs` are measured from *dispatch*, while `waited_secs` happened before it, so a request
  that had queued was drawn in the wrong place. Stages now rebuild as
  `arrival = finish − waited − prefill − decode`.
## v0.8.1 — 2026-10-13

### Changed

- `docker-compose.yml` runs the published Docker Hub image (tracking `latest`) instead of
  building the checkout locally: `docker compose pull && docker compose up -d` upgrades to
  the newest release; pin a version tag to make upgrades deliberate again.

## v0.8.0 — 2026-10-13

### Changed

- **Overview redesign.** The KPI cards and Recent requests panel are gone. Capacity bars now
  size to each backend's slots with clearly visible free space; waiting rows share the bar's
  token scale so a queue that outgrows a backend is shown as overflow, not a hidden number.
  Activity became a per-backend swimlane of stacked, per-client histograms; buckets are aligned
  to the wall clock and show the busiest instant in the bucket, so a bar never exceeds the slot
  count and closed buckets never re-height.
- The window selector moved to the top bar. There **Done** and **Drop** count the selected window
  (completed / dropped), mirroring the lifetime counters they replace; Queue and Running stay live.
- The Requests table shows prefill as `size · s.s` (one decimal, ≈ while estimated), a new Gen
  time column, first token, and prefix-cache use for finished requests.

### Added

- **Request grouping.** Requests carry a short session tag — the client's `X-Session-Id`, its
  `prompt_cache_key`, or a fingerprint of the conversation — and the Requests table groups by it:
  *Ungrouped* (newest first), *Threads* (a header per session with its turns under a dotted lane),
  or *Chain* (Ungrouped's order with a git-graph-style lane threaded through it).

## v0.7.0 — 2026-10-13

### Added

- **Sticky routing (session affinity)**: a conversation is remembered by the backend that
  served its previous turn and prefers to go back there, so a long multi-turn prompt is not
  re-prefilled on a backend that has no KV cache for it. `settings.sticky_routing` picks the
  key — an explicit `X-Session-Id` / `prompt_cache_key`, a fingerprint of the conversation's first turn
  (default), or the client id; `sticky_ttl`, `sticky_lag` and `sticky_max_entries` bound the
  memory. It is a preference, not a pin: a busy, offline or no-longer-serving backend loses
  the conversation and the mapping follows the move. New counter
  `ollamamq_affinity_decisions_total{result}`; the payoff shows up as lower
  `ollamamq_prompt_eval_tokens_total` per client.

## v0.6.0 — 2026-10-12

First tagged release of the fork. Everything below is on top of upstream `v0.5.0`.

### Breaking (config layout)

- The web UI now edits `appconf.yaml` itself — the `settings.json` overlay and
  `admin.json` are gone. A leftover `settings.json` / `admin.json` next to the
  config is merged into `appconf.yaml` on first start and renamed to `.bak`.
  A UI save rewrites `appconf.yaml`, so file comments do not survive a save;
  the previous version is kept as `appconf.yaml.bak` for "Undo last save".
- The UI-changed password is stored as an argon2id hash at
  `settings.web_ui.password_hash` in `appconf.yaml` (wins over
  `OLLAMA_MQ_UI_PASSWORD` / `settings.web_ui.password`; delete it to recover).
- Client and model-policy stores are now hand-editable YAML next to
  `appconf.yaml`: `clients.yaml`, `models.yaml` (old `clients.json` /
  `models.json` convert automatically on first start and are kept as `.bak`).
  Hand-written files may omit ids/timestamps; keys may be bare strings and
  hide rules plain patterns.
- `settings.settings_file` / `settings.admin_file` no longer exist (ignored if
  present); defaults for `clients_file` / `models_file` are the `.yaml` names.
- Store files resolve from the folder holding `appconf.yaml`, so the whole
  configuration lives in one folder (`config/` in the default compose file);
  request logs stay in the working directory. The old layout in the working
  directory keeps being used and is reported at startup.

### Added

- Web UI at `/ui`: sign-in with session cookies (basic auth still works for
  scripts), overview dashboard with live capacity, activity and per-backend /
  per-client speed, waiting requests on the capacity board, clients and API-key
  management, model filtering page, backends page, settings editor, password
  change, favicon; mobile layout without horizontal scrolling.
- Clients and API keys: per-client keys (`omq-…` or any string), queue identity
  by key, VIP/boost persistence, disable/rename/move-key semantics.
- Model filtering: hide/allow glob rules per backend (`models.yaml`), hidden
  models answered `404`, merged model listings respect the rules.
- Prometheus `/metrics`: per-client and per-model requests, tokens, bytes,
  latency; free slots, queue by model, per-key tokens; time to first token and
  generation speed; `settings.metrics_token`.
- Model aliases (`settings.model_aliases`) and built-in Olla-style URL prefixes.
- Requests in progress with live token counts (`/api/ps`-style "Running now").
- Backend capacity auto-detected from reported slots (`detect_backend_slots`).
- Backend `name` and `disabled` fields; per-backend UI labels.
- Config-folder docker-compose becomes the default deployment: `config/` and
  `logs/` folders; the service runs without the TUI (`docker logs`).

### Fixed

- Metrics: per-request series start at zero (first values no longer lost);
  llama.cpp stream token counts from final-chunk timings.

### Upstream changes merged into this fork

- `kind: systemone` backend pinning and related Laya-style support (present in
  upstream `v0.5.0` history at the merge base).
