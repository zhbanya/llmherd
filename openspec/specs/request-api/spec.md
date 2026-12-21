# request-api Specification

## Purpose

The public API surface, plus the harness-facing contract for queueing: headers that bound a wait, per-harness hold profiles, and the answers the proxy gives when a wait must end.

## Where it lives

`src/dispatcher.rs` (`proxy_handler`, queue hold), `src/scheduler/harness.rs` (profiles, headers, keepalive, give-up answers), SSE plumbing in the streaming path.

## Requirements

### Requirement: Unified API surface

The proxy SHALL answer both the Ollama (`/api/*`) and OpenAI-compatible (`/v1/*`) route families on one port, and each registered route belongs to exactly one API family. A request SHALL be routed only to a backend whose detected (or pinned) family can serve that route's family.

#### Scenario: Ollama call skips incompatible backends

- **WHEN** a `/api/chat` request is dispatched and a listed backend is detected as OpenAI-only but also lists the model
- **THEN** that backend is not eligible; the request goes only to Ollama-family backends

#### Scenario: Unregistered paths keep fallback classification

- **WHEN** a request arrives on a path that is not in the registered route table
- **THEN** it keeps the pre-existing classification behavior (only proxied as fallback when `allow_all_routes` is on)

### Requirement: Aggregated model listings

`GET /api/tags` and `GET /v1/models` SHALL be answered by the proxy itself, merged from every compatible backend at once, deduplicated by name/id, preserving each backend's per-model metadata as reported. Each route SHALL answer in its own envelope (`models`/`name` for Ollama, `data`/`id` for OpenAI) regardless of which backend answered first.

#### Scenario: One poll sees every backend

- **WHEN** two backends each list a different set of models
- **THEN** a single `/api/tags` poll returns the union, deduplicated, with the Ollama envelope

#### Scenario: Envelope belongs to the route

- **WHEN** the same merged model set is requested via `/api/tags` and via `/v1/models`
- **THEN** each response uses its own envelope shape

### Requirement: Metadata reads never queue behind work

The proxy SHALL not make metadata routes wait for a free backend slot or occupy one: `/`, `/api/tags`, `/api/ps`, `/api/version`, `/api/show`, `/v1/models` and `/v1/models/{model}` are classified as metadata reads.

#### Scenario: Listing while every slot is busy

- **WHEN** a chat UI polls `/api/tags` while all backend slots are busy with generations
- **THEN** the listing is served without waiting for or taking a slot

### Requirement: Proxy key authentication is opt-in

Auth SHALL be disabled while `LLMHERD_API_KEY` is unset or empty. When set, every request except `/health` SHALL present the proxy key (or an enabled tenant key) via `Authorization: Bearer <key>` or `X-API-Key`, and a missing or wrong key SHALL get `401` with body `{"error":"unauthorized"}`. `/health` SHALL always stay unauthenticated.

#### Scenario: Keyed request accepted, keyless refused

- **WHEN** the proxy runs with `LLMHERD_API_KEY` set and a caller hits `/api/tags` without a key, then with the key, while `/health` is also probed keyless
- **THEN** the keyless API call answers `401`, the keyed call answers `200`, and keyless `/health` answers `200`

### Requirement: Admin model control fails closed

The `/admin/*` endpoints SHALL be served by the proxy (never proxied onward) and accepted only from, in order: the proxy key when set; otherwise the dashboard credential (session cookie or basic auth); otherwise — only when neither exists — any enabled tenant key. Anything else SHALL get `403` with a body naming what to configure. Tenant keys are a last resort, not a co-existing door.

#### Scenario: Closed control explains itself

- **WHEN** a box has a dashboard password and an anonymous request hits `/admin/models`
- **THEN** it gets `403` and the body says which credential to configure

### Requirement: Model load and unload through the proxy

The proxy SHALL load and unload models on Ollama (empty-prompt `/api/generate` with `keep_alive`) and LM Studio (native load/unload endpoints) on request, keyed by numeric index, URL (exact or substring) or `"any"`; plain OpenAI and decision-model backends SHALL be rejected with a clear error. Responses SHALL be `202` accepted (background), `400` bad request, `404` unknown backend/model, or `409` conflict (operation in flight or backend busy).

#### Scenario: Ollama load keeps the model resident

- **WHEN** `POST /admin/models/load` targets an Ollama backend
- **THEN** the proxy sends a generate call with the configured keep-alive and answers `202` with the canonical model name

#### Scenario: Busy backend refuses

- **WHEN** a load is requested while that backend is serving requests or already has a control op in flight
- **THEN** the proxy answers `409`

### Requirement: Admin model name resolution

Admin model names SHALL resolve against the backend's list by exact match, then `:latest`/case-insensitive, then a unique substring; an ambiguous name SHALL be rejected — the proxy never guesses.

#### Scenario: Ambiguous substring refused

- **WHEN** an admin load names a substring that matches two of the backend's models
- **THEN** the request is rejected rather than routed to either guess

### Requirement: Olla-style path prefixes

The proxy SHALL accept Olla-style paths (`/olla/openai/v1/...`, `/olla/proxy/api/...`) and serve them as the plain routes, but only for routes it actually serves.

#### Scenario: Prefixed client works unchanged

- **WHEN** a client configured for Olla calls `/olla/openai/v1/chat/completions`
- **THEN** the prefix is stripped and the OpenAI route is served normally

### Requirement: Harness queue-control headers

A request MAY send `X-Tool-Timeout: <seconds>` (valid 1–86,400 s) — the longest timeout the harness applies to a tool answering this response — and `X-Max-Queue-Seconds: <seconds>`, bounding a `low`/`background` run start's wait only. A missing, malformed or out-of-range `X-Tool-Timeout` falls back to `default_tool_timeout_s`; other junk is ignored. On lease-mode backends `X-No-Kv-Guard` and `X-Fairness-Group` SHALL apply only to authenticated tenants.

#### Scenario: Tool timeout bounds the wait

- **WHEN** the request that produced a tool-call response sent `X-Tool-Timeout: 300`
- **THEN** the HELD lease's hard deadline is the response time plus 300 s plus `network_grace_s`

#### Scenario: Junk header falls back

- **WHEN** a request sends `X-Max-Queue-Seconds: soon` or a corrupt or out-of-range `X-Tool-Timeout`
- **THEN** the queue wait uses the default rules and the tool deadline uses `default_tool_timeout_s`

#### Scenario: Normal class ignores the skip header

- **WHEN** a `normal` request carries `X-Max-Queue-Seconds: 5`
- **THEN** it is never skipped by that header and waits under the normal rules

#### Scenario: Keyless tuning headers do nothing

- **WHEN** a keyless request sends `X-No-Kv-Guard: 1` or `X-Fairness-Group: vip` to a lease-mode backend
- **THEN** the KV rule and the fairness ledger treat the request exactly as if the headers were absent

#### Scenario: Authenticated tenant may name its group

- **WHEN** an authenticated tenant sends `X-Fairness-Group: agent-batch` with a `low` run start
- **THEN** the run's lease-seconds and its queue ranking use that group inside the tenant's share

### Requirement: Queued-request hold follows harness profiles

Each harness profile (matched by tenant label or `User-Agent`; built-in `pi`) defines `hold_mode`, `keepalive_s`, `max_hold_s`, `retries` and an optional `default_tool_timeout_s`. Under `early_headers` (streaming default) the proxy SHALL send `200` headers at once and an SSE comment every `keepalive_s` while the request waits; under `late_headers` it SHALL send nothing until dispatch.

#### Scenario: Early-header hold give-up paths

- **WHEN** an early-header hold must end without dispatch — its `X-Max-Queue-Seconds` expired, the engine was removed, or the proxy is shutting down
- **THEN** the stream ends with an error event; `max_hold_s` does not apply to early-header holds

#### Scenario: Streaming request waits quietly

- **WHEN** a pi streaming request waits 3 minutes for a slot
- **THEN** its stream began with 200 headers and carried SSE comments every 15 s, and it dispatched when its slot freed

### Requirement: Queue give-up answers with Retry-After

A `late_headers` wait over `max_hold_s`, or a `low`/`background` run start over its `X-Max-Queue-Seconds`, SHALL be answered `429` with `Retry-After` and the stall reason; boosted runs ignore the header. `Retry-After` is the estimated time to the next free slot, clamped 5–120 s. A retry from the same session (same session key, same run-start identity) within `Retry-After` plus `retry_place_grace_s` SHALL keep the queue place; later retries join at the tail.

#### Scenario: Skipped run gets 429

- **WHEN** a low run-start with `X-Max-Queue-Seconds: 60` is still queued after 60 s
- **THEN** the proxy answers `429` with `Retry-After` and the stall reason so the harness can skip that run

#### Scenario: Retry inside the window keeps its place

- **WHEN** the same session re-sends the skipped request after 20 s with `Retry-After: 30`
- **THEN** it resumes at its old queue position; a retry after `Retry-After` + 30 s joins at the tail

### Requirement: Ranked aliases resolve to a servable model

`settings.model_aliases` SHALL accept, besides today's `alias: model` form, a ranked form `alias: { model: priority, … }` where a lower number is preferred. A request naming a ranked alias SHALL be resolved before it queues to the highest-priority target that can serve now: an enabled online backend lists it and has a free slot. A target hidden on every backend cannot serve now and drops a tier like a full one. Tied targets SHALL share the load by backend idleness; when no target can serve now, the request runs under the first-ranked name.

#### Scenario: Top tier full, next answers

- **WHEN** `code` ranks big=1, small=2 and every backend listing big is full
- **THEN** the request for `code` runs as small

#### Scenario: Tied priorities share

- **WHEN** two tier-1 targets of one alias can both serve
- **THEN** requests for the alias spread over both rather than sticking to one

#### Scenario: A flat alias is unchanged

- **WHEN** `appconf.yaml` keeps `alias: model` (one target)
- **THEN** requests for that alias resolve to that model as today

### Requirement: Per-model backend priority

The model store SHALL keep a priority tier per (model, backend): a smaller number is preferred. When it picks a backend for a request, the proxy SHALL choose among the lowest-numbered tier of backends that can serve it right now; a backend with no entry ties at tier 1; backends sharing the chosen tier are picked as today. A model with no priority entries SHALL be served exactly as before.

#### Scenario: The preferred backend gets the request

- **WHEN** `llama3:latest` ranks backend A at 1 and backend B at 2, and both can serve
- **THEN** new requests go to A

#### Scenario: Full or offline drops a tier

- **WHEN** A is offline or every A slot is busy
- **THEN** the request goes to B without waiting for A

#### Scenario: Same tier shares

- **WHEN** two backends share the top tier of a model
- **THEN** both take requests, as the engine shares today

### Requirement: Fallback model for unserved requests

`settings.fallback_model` (empty = off, the default) names a model or an alias. After alias resolution, when a request names a model no enabled online backend lists, the proxy SHALL answer it under the fallback, once: a fallback naming an alias resolves that alias and never triggers another fallback. A hidden model SHALL keep its immediate `404` and SHALL not fall back.

#### Scenario: Off means off

- **WHEN** `fallback_model` is unset and a client names a model no backend lists
- **THEN** the request waits out `stuck_timeout` and fails `503` as today

#### Scenario: The spare answers

- **WHEN** `fallback_model: llama3:latest` is set and `foo:9b` names nothing
- **THEN** the request runs as `llama3:latest` and the log records the rewrite

#### Scenario: The fallback may name an alias

- **WHEN** the fallback names alias `code`
- **THEN** the request resolves through `code`'s ranking, once

#### Scenario: A hidden model still answers 404

- **WHEN** a hide rule hides the requested model everywhere and a fallback is set
- **THEN** the proxy answers `404` at once and never falls back
