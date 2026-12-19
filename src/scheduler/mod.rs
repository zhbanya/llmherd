//! The lease scheduler (repo spec `LLM proxy scheduler spec.md`, rev Dec 14
//! 2026; design D1). One scheduler per engine: slots leased to a session for a
//! whole run, handed back only when the gain beats the re-prefill cost.
//!
//! Module tree:
//!
//! * [`config`] — scheduler settings parse (the plan's settings table) and
//!   `scheduler` mode resolution (`auto`/`lease`/`fair`, design D2).
//! * [`engine`] — Engine/Slot/Session/Run state, lease states, load signals
//!   (B, B_act, B_hi, L_short, L_long bank, per-run τ).
//! * `pass` — the event-driven `schedule(engine)` pass: ranking, stall-reason
//!   assignment, reject_expired.
//! * [`lease`] — lease state machine, slot finding, the steal test, borrowed
//!   leases, anti-thrash.
//! * `top` — top slot taking, turn-boundary throttling, park reservation.
//! * [`admit`] — low/background admission, KV margins, eviction, starvation
//!   boost.
//! * [`predict`] — tool-wait history, medians, Lindy growth.
//! * [`gate`] — the prefill gate (one long prefill per engine at a time).
//! * `policy` — `PriorityPolicy` trait + default, five classes, lease-seconds
//!   fairness.
//! * [`telemetry`] — `/props`, `/slots`, `/cache` polling, measured rates.
//! * [`warm`] — warm estimate, self-calibration, fallback mode.
//! * [`waste`] — re-prefill and reservation waste accounting; its Prometheus
//!   exports render from `src/metrics.rs`.
//! * `harness` — harness profiles in action: headers, queue hold, keepalive.
//!
//! `src/dispatcher.rs` routes a request here when its chosen backend resolves
//! to [`config::SchedulerKind::Lease`]; the fair path there is untouched — a
//! `fair` backend's scheduling is exactly the old behavior.

pub mod admit;
pub mod config;
pub mod engine;
pub mod gate;
pub mod harness;
pub mod registry;
pub mod lease;
pub mod policy;
pub mod predict;
pub mod pass;
pub mod telemetry;
pub mod top;
pub mod warm;
pub mod waste;
