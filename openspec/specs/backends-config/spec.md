# backends-config Specification

## Purpose

`appconf.yaml` structure, backend entries and settings — extended with the scheduler mode per backend, the scheduler's tunable parameters, and harness profiles.

## Where it lives

`src/config.rs` (schema, defaults, validation), `src/settings.rs` (editable settings), `src/control.rs` (slot probe feeding mode resolution).

## Requirements

### Requirement: One YAML file with clear precedence

Instance configuration SHALL live in one YAML file with three sections — `backends`, `settings`, `models` — resolved as: command-line flags and environment variables > `appconf.yaml` > built-in defaults. `backends` and `settings` are read at startup only; explicit flags override their file counterparts.

#### Scenario: Flag beats file

- **WHEN** `--port` is given and `settings.port` is also set in the file
- **THEN** the flag value is what the proxy listens on

### Requirement: Config presence rules

A missing file at the default path (`appconf.yaml` in the working directory) SHALL be fine — defaults apply; an empty file SHALL be valid; a file explicitly named with `-c/--model-config` that does not exist SHALL be an error at startup.

#### Scenario: Explicit missing path fails loudly

- **WHEN** the proxy is started with `-c` pointing at a nonexistent file
- **THEN** startup exits with an error instead of silently using defaults

### Requirement: Backend entry forms and backend token

A backend entry SHALL be a plain URL string or an object with `url` plus optional `token` and `kind`; an object without `url` SHALL be rejected. The `token` SHALL be sent as `Authorization: Bearer <token>` on every request the proxy makes to that backend, filling in only when the proxied request carries no credentials of its own; `kind` SHALL pin the API family detection cannot make.

#### Scenario: Token only fills a gap

- **WHEN** a proxied client request already carries its own Authorization header
- **THEN** the client's credential is forwarded untouched and the backend token is not substituted

### Requirement: Model entries load additively and pin routing

`models:` entries SHALL be applied at startup and on Reload config, additively: resident models are skipped, loads run one at a time per backend waiting for it to go idle, and nothing is ever unloaded. A non-empty `backends:` selector SHALL pin routing for that model, failing `503` rather than routing elsewhere. An entry also makes the name routable on backends that cannot list it.

#### Scenario: Resident model is not loaded twice

- **WHEN** startup finds a configured model already loaded on its target
- **THEN** the load is skipped and reported, not repeated

#### Scenario: Pinned model never drifts

- **WHEN** a model with a non-empty `backends:` selector is requested while no pinned backend is eligible
- **THEN** the request fails `503` with the named error instead of routing elsewhere

### Requirement: Model aliases rewrite before routing

A request whose `model` matches `settings.model_aliases` (case-insensitive) SHALL be rewritten to the target before routing, model policy, logging and metrics — which therefore all see the real name; a non-aliased body SHALL pass through untouched, not re-encoded.

#### Scenario: Alias is invisible downstream

- **WHEN** a client requests an aliased name
- **THEN** the routed request, its metrics row and its log entry carry the target model's name

### Requirement: Settings validation at parse

Invalid setting values SHALL be rejected at parse time rather than misbehaving at runtime: `keep_alive: -1` means forever while anything below `-1` is an error; audit probability floors MUST be probabilities. Defaults SHALL apply to everything unset.

#### Scenario: Nonsense keep_alive refused at startup

- **WHEN** the config sets `keep_alive` below `-1`
- **THEN** parsing fails with an error before the proxy starts

### Requirement: Per-backend scheduler mode

Each backend entry MAY set `scheduler: auto | lease | fair` (default `auto`). `auto` SHALL resolve to `lease` when the slot probe reports slots and to `fair` otherwise; `lease` and `fair` force the mode. A `fair` backend's scheduling SHALL be exactly today's behavior. The scheduler SHALL run with the recorded default settings without a `scheduler:` settings block, and a config reload SHALL push new settings and per-backend modes into engines already running.

#### Scenario: Halogen engine schedules by lease without config

- **WHEN** a backend answers `/props` with `total_slots: 4` and sets no `scheduler`
- **THEN** it runs the lease scheduler with 4 slots

#### Scenario: Ollama backend stays fair

- **WHEN** a plain Ollama backend reports no slots and sets no `scheduler`
- **THEN** its requests queue under the existing fair-share rules unchanged

#### Scenario: Reload reaches live engines

- **WHEN** the operator edits `park_grace_s` or a backend's `scheduler:` pin and reloads the config
- **THEN** the running lease engines use the new values on their next pass, and a backend that gained slots switches mode without a restart

### Requirement: Scheduler settings with documented defaults

The scheduler's tunable parameters SHALL live in settings with the defaults recorded in the plan's settings table (steal factors and floor, per-class park graces, top handling, prefill gate, EWMA and τ ranges, KV margins, fairness, prediction, waste windows, keepalive). Invalid values SHALL fail config parsing.

#### Scenario: Park grace tuned per class

- **WHEN** appconf sets `park_grace_s: {normal: 90}`
- **THEN** normal parked leases are protected 90 s and other classes keep defaults

#### Scenario: Defaults follow the table

- **WHEN** appconf sets no scheduler settings
- **THEN** every parameter uses the default recorded in the plan's settings table (e.g. `k_same` 5, `top_park_s` 900 s, `low_boost_after_s` 4 h)

### Requirement: Harness profiles

Settings SHALL define harness profiles with `hold_mode`, `keepalive_s`, `max_hold_s`, `retries` and an optional `default_tool_timeout_s` override, matched to requests by tenant label or `User-Agent`, with a built-in `pi` profile as the fallback (streaming `early_headers`, others `late_headers`, 15 s keepalive, 270 s max hold, 3 agent-level retries with backoff from 2 s, provider-level retries off). Without a profile override, `default_tool_timeout_s` is the global setting.

#### Scenario: Custom harness profile bounds the hold

- **WHEN** a profile with `max_hold_s: 60` matches a client's User-Agent
- **THEN** that client's non-streaming requests are answered `429` before 60 s of queueing
