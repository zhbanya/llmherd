# waste-metrics Specification

## Purpose

What share of engine time the scheduler lost — to avoidable re-prefills and to reservations nobody used — measured from timings and lease events, kept cheaply in fixed memory.

## Where it lives

`src/scheduler/waste.rs`; exported through `src/metrics.rs` to Prometheus and the dashboard payloads.

## Requirements

### Requirement: Re-prefill waste accounting

Per request the proxy SHALL compute waste from measured timings only: wasted tokens are the re-read of the prefix the engine had already seen for the session (`min(previous prompt, this prompt)` minus the measured cache hit, never below zero); wasted seconds are the request's measured prefill seconds times wasted tokens over the tokens actually processed (prompt minus hit), counted as whole-engine seconds. A request counts only when the session's previous request ended within `waste_horizon_s` (1800 s). The first prefill of a session and genuinely new tokens never count.

#### Scenario: Evicted prefix is waste

- **WHEN** a session whose 60k-token previous prompt hit only 30k cache re-reads the lost 30k
- **THEN** the re-read's share of the prefill seconds counts as re-prefill waste

#### Scenario: Long pause is not waste

- **WHEN** a session returns after an idle hour and re-prefills
- **THEN** none of its prefill counts as waste

#### Scenario: Fallback hit estimate

- **WHEN** the engine reports no cache hit counter
- **THEN** the hit is estimated as prompt tokens minus prefill seconds times the measured prefill rate

#### Scenario: Seen-prefix is a lower bound

- **WHEN** the harness dropped reasoning tokens from the history between turns
- **THEN** E is the previous request's full prompt length, a safe lower bound of what the engine had seen, and tokens the new prompt no longer contains are not counted as re-read

### Requirement: Reservation waste and reservation cost

Each lease SHALL count the seconds it spent `HELD` or protected `PARKED` while another request waited for a slot on that engine; if the lease ends without the holder returning (deadline, grace expiry, eviction, steal, disconnect), those seconds are reservation waste at 1/S of the engine. Reservations the holder did use SHALL be reported separately as `reservation_cost`, not as waste.

#### Scenario: Unused park is waste

- **WHEN** a parked normal lease expires unused while one request waited for a slot for 40 s on a 4-slot engine
- **THEN** 10 engine-seconds count as reservation waste

### Requirement: Windowed waste export

Each engine SHALL keep a ring of 60 one-minute buckets per waste component; the 1 min, 15 min and 1 h windows SHALL be exact sums over the ring; longer windows SHALL use a decayed numerator/time EWMA pair per window. Total `waste = min(1, (Σ re-prefill seconds + (1/S) Σ unused reservation seconds) / window)`.

#### Scenario: Exact short windows

- **WHEN** the 15-minute waste window is read
- **THEN** it is the exact sum of the last 15 one-minute buckets

### Requirement: Waste companions

The same buckets SHALL supply: `waste_of_busy` (same numerator over seconds with at least one request in flight), waste split by cause (steal, top preemption, low/background eviction, engine LRU with no scheduler action), and `throttle_cost` (slot-seconds left idle by top's turn-boundary throttling, reported as policy, not waste).

#### Scenario: Throttle is policy not waste

- **WHEN** top throttling leaves a slot idle for 30 s while its turn decodes
- **THEN** those seconds appear under `throttle_cost` and not in waste

### Requirement: Per-class scheduler metrics

`/metrics` SHALL export per lease engine, re-prefill waste and queue wait by priority class, and for the engine as a whole: stalled seconds, evictions by cause, steals, the prediction miss ratio, warm-guess accuracy, slot utilisation and `top`'s decode speed. A fair-mode backend exports none of them.

#### Scenario: A lease engine is scraped

- **WHEN** a lease engine has served requests of two classes
- **THEN** the queue-wait series carries one row per class, and a fair backend in the same scrape has no scheduler series
