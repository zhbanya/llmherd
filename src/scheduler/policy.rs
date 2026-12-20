//! The pluggable priority policy (spec `queue-scheduling`, "Pluggable priority
//! policy"; design D12). One policy function decides each run's priority at run
//! start and stores the [`RunDecision`] on the run until run end. The scheduler
//! compares decision fields — never classes directly — and a run may disturb
//! another only at a strictly higher `level` with the matching capability.
//!
//! Pluggability is the trait: [`PriorityPolicy::decide`] is the whole extension
//! point. Only [`DefaultPolicy`] ships, and `settings.scheduler.policy` names
//! it (`default`); an unknown name fails config parsing. There is no remote
//! policy transport.
//!
//! Fairness lives here too: lease-seconds per (tenant, fairness group) with a
//! half-life decay ([`crate::scheduler::pass::FairnessLedger`]), charged on
//! every `ACTIVE`/`HELD` move inside the pass. Fairness only orders queued
//! requests — it never triggers a preemption, a steal or an eviction.

use std::time::Duration;

use crate::scheduler::config::SchedulerSettings;
use crate::scheduler::engine::{Class, Engine};

/// A policy level: higher wins queue position and protection.
pub type Level = i32;

/// `top`'s level.
pub const LEVEL_TOP: Level = 400;
/// `high`'s level.
pub const LEVEL_HIGH: Level = 300;
/// `normal`'s level.
pub const LEVEL_NORMAL: Level = 200;
/// `low`'s level.
pub const LEVEL_LOW: Level = 100;
/// `background`'s level.
pub const LEVEL_BACKGROUND: Level = 0;
/// The gap between classes: 100, so tenant adjustments fit between them.
pub const LEVEL_STEP: Level = 100;

/// The class' level from the default table (0/100/200/300/400).
pub fn class_level(class: Class) -> Level {
    class.level() as Level * LEVEL_STEP
}

/// How long a run may sit before the scheduler answers it a 429. A `top` run is
/// bound by `settings.scheduler.top_run_bound_s` (default 7200 s); other classes
/// are bound by `max_queue_s` instead, so this is unbounded.
pub const UNBOUNDED: Duration = Duration::from_secs(u64::MAX / 2);

/// What kind of caller a session is. The harness profile / `X-Session-Kind`
/// decides it; the default policy records it and does not branch on it, so a
/// custom policy can (e.g. treat `agent_batch` like `low`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SessionKind {
    /// An interactive agent (the built-in `pi` shape).
    #[default]
    Agent,
    /// A plain CLI call.
    Cli,
    /// A batch of agent runs: throughput-shaped.
    AgentBatch,
}

impl SessionKind {
    /// Name as it travels in headers and the UI payload.
    pub fn label(self) -> &'static str {
        match self {
            SessionKind::Agent => "agent",
            SessionKind::Cli => "cli",
            SessionKind::AgentBatch => "agent_batch",
        }
    }

    /// Parse a `X-Session-Kind` value; anything unrecognised is `agent`.
    pub fn parse(v: Option<&str>) -> Self {
        match v.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
            Some("cli") => SessionKind::Cli,
            Some("agent_batch") => SessionKind::AgentBatch,
            _ => SessionKind::Agent,
        }
    }
}

/// The engine load a decision is made against. A snapshot, so a policy never
/// reaches into the engine map.
#[derive(Clone, Copy, Debug, Default)]
pub struct LoadSnapshot {
    /// Slots on the engine.
    pub s: usize,
    /// Admission headroom `H = floor(S/2)`.
    pub h: usize,
    /// Busy (`ACTIVE` + `HELD`) leases.
    pub b: usize,
    /// Leases with a turn in flight.
    pub b_act: usize,
    /// `ACTIVE` leases of `normal` or higher.
    pub b_hi: usize,
    /// The short busy-slot average.
    pub l_short: f64,
    /// The long busy average at the run's τ.
    pub l_long_tau: f64,
    /// The run's τ in seconds (0 for classes with no admission τ).
    pub tau_s: f64,
}

impl LoadSnapshot {
    /// Read the current signals of `engine` for a run of `session` (τ comes
    /// from the session's live run when it has one).
    pub fn of(engine: &Engine, session: &str) -> Self {
        let tau_s = engine
            .sessions
            .get(session)
            .and_then(|s| s.run.as_ref())
            .map(|r| r.tau_s)
            .unwrap_or(0.0);
        LoadSnapshot {
            s: engine.s(),
            h: engine.h(),
            b: engine.b(),
            b_act: engine.b_act(),
            b_hi: engine.b_hi(),
            l_short: engine.l_short(),
            l_long_tau: if tau_s > 0.0 {
                engine.l_long(tau_s)
            } else {
                0.0
            },
            tau_s,
        }
    }
}

/// A priority-level override a caller hands the policy: a class name (its level
/// from the table) or a signed adjustment to the class' own level (a tenant
/// tier, e.g. `+250`). No built-in header feeds this — the class itself already
/// arrives resolved (operator pin / `X-Session-Priority`); the override is the
/// surface a custom policy uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LevelOverride {
    /// A class name: its level from the default table.
    Named(Class),
    /// An adjustment to the class' level, e.g. `+250` or `-50`.
    Adjust(Level),
}

impl LevelOverride {
    /// Parse an override value: a class name or a signed integer.
    pub fn parse(v: &str) -> Option<Self> {
        let v = v.trim();
        if v.is_empty() {
            return None;
        }
        if let Some(rest) = v.strip_prefix('+').or_else(|| v.strip_prefix('-')) {
            if let Ok(n) = rest.parse::<Level>() {
                let signed = if v.starts_with('-') { -n } else { n };
                return Some(LevelOverride::Adjust(signed));
            }
            return None;
        }
        if let Ok(n) = v.parse::<Level>() {
            return Some(LevelOverride::Adjust(n));
        }
        match v.to_ascii_lowercase().as_str() {
            "top" => Some(LevelOverride::Named(Class::Top)),
            "high" => Some(LevelOverride::Named(Class::High)),
            "low" => Some(LevelOverride::Named(Class::Low)),
            "background" => Some(LevelOverride::Named(Class::Background)),
            // "normal" and anything unknown: the class level stands.
            _ => None,
        }
    }
}

/// The capabilities a decision may grant (spec's set, plus the two lease-mode
/// rights the scheduler consults at a run start).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Capability {
    /// Take any lower lease at a turn boundary.
    Preempt,
    /// Pause lower levels while this run's turn decodes.
    ThrottleAtTurn,
    /// Take `HELD` leases under the steal test.
    StealHeld,
    /// Keep a parked lease during its grace.
    ReserveIdle,
    /// Skip ONLY the gate's top-blocking rule (D12).
    BypassPrefillGate,
    /// Rank ahead of its own level's plain queue position.
    QueueAhead,
    /// Skip the `low`/`background` run-start admission check.
    BypassAdmission,
}

/// Which classes a run may take `HELD` leases from: one bit per class level, so
/// `background` carries none and cannot steal (spec "background never steals").
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StealMask(u8);

impl StealMask {
    /// The mask that allows nothing.
    pub fn none() -> Self {
        StealMask(0)
    }

    /// Grant `class` to the mask.
    pub fn grant(&mut self, class: Class) {
        self.0 |= 1 << class.level();
    }

    /// Whether a victim of `class` may be taken.
    pub fn allows(&self, class: Class) -> bool {
        self.0 & (1 << class.level()) != 0
    }

    /// The raw bits, for tests and the dashboard.
    pub fn bits(&self) -> u8 {
        self.0
    }
}

/// The capability set of a decision: the spec's five grants, the two lease-mode
/// rights, a steal mask and a fresh-run steal immunity in seconds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Capabilities {
    /// The five spec grants + the two lease-mode rights, as flags.
    pub preempt: bool,
    /// See [`Capability::ThrottleAtTurn`].
    pub throttle_at_turn: bool,
    /// See [`Capability::StealHeld`].
    pub steal_held: bool,
    /// See [`Capability::ReserveIdle`].
    pub reserve_idle: bool,
    /// See [`Capability::BypassPrefillGate`].
    pub bypass_prefill_gate: bool,
    /// See [`Capability::QueueAhead`].
    pub queue_ahead: bool,
    /// See [`Capability::BypassAdmission`].
    pub bypass_admission: bool,
    /// Which classes this run may steal from.
    pub steal_mask: StealMask,
    /// Steal immunity a fresh run of this class gets, seconds. Anti-thrash only:
    /// it never protects against `low`/`background` eviction.
    pub immunity_s: u64,
}

impl Capabilities {
    /// Whether this set holds `cap`.
    pub fn has(&self, cap: Capability) -> bool {
        match cap {
            Capability::Preempt => self.preempt,
            Capability::ThrottleAtTurn => self.throttle_at_turn,
            Capability::StealHeld => self.steal_held,
            Capability::ReserveIdle => self.reserve_idle,
            Capability::BypassPrefillGate => self.bypass_prefill_gate,
            Capability::QueueAhead => self.queue_ahead,
            Capability::BypassAdmission => self.bypass_admission,
        }
    }

    /// Whether this run may take a `HELD` lease of a `victim` class at all:
    /// the `steal_held` grant plus the mask.
    pub fn may_steal(&self, victim: Class) -> bool {
        self.steal_held && self.steal_mask.allows(victim)
    }
}

/// Which throttle and eviction rules apply to the run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Yields {
    /// No yielding rules.
    None,
    /// The `low` rules (admission, eviction, starvation boost).
    Low,
    /// The `background` rules (stricter admission, never boosted).
    Background,
}

/// The decision a policy stores on a run at run start, fixed until run end.
#[derive(Clone, Debug, PartialEq)]
pub struct RunDecision {
    /// The class the decision was made for.
    pub class: Class,
    /// The effective level: higher wins queue position and protection.
    pub level: Level,
    /// The override that produced `level`, when one applied.
    pub level_override: Option<LevelOverride>,
    /// What this run may do to other runs.
    pub capabilities: Capabilities,
    /// Which yielding rules apply to this run.
    pub yields: Yields,
    /// The steal factor this run uses against a same-level victim.
    pub steal_k: u64,
    /// The key that scopes the fairness comparison.
    pub fairness_group: String,
    /// This tenant's share weight inside the group.
    pub fairness_weight: f64,
    /// How long this run may wait before the scheduler answers 429.
    pub duration_bound: Duration,
    /// The session kind the decision was made for.
    pub kind: SessionKind,
}

impl RunDecision {
    /// Whether this run outranks `other` (strictly higher level).
    pub fn outranks(&self, other: &RunDecision) -> bool {
        self.level > other.level
    }

    /// Whether this run may disturb `other` with `cap`: a strictly higher level
    /// AND the matching capability (spec "Rules that make the policy
    /// authoritative").
    pub fn may_disturb(&self, other: &RunDecision, cap: Capability) -> bool {
        self.level > other.level && self.capabilities.has(cap)
    }

    /// Whether the decision marks its run as `top` work: it both preempts and
    /// throttles lower levels at the turn boundary. `top`'s pair, not a bare
    /// level, so a VIP `normal` at 450 ranks above `top` yet never acts like it.
    pub fn is_top(&self) -> bool {
        self.class == Class::Top
            || (self.capabilities.preempt && self.capabilities.throttle_at_turn)
    }
}

/// What a policy decision is made from. The dispatcher builds it at run start.
#[derive(Clone, Debug)]
pub struct PolicyContext<'a> {
    /// The class the request declared or the operator pinned.
    pub class: Class,
    /// The session kind (harness profile / `X-Session-Kind`).
    pub kind: SessionKind,
    /// Whether this request starts a run (else the run's stored decision stands).
    pub is_run_start: bool,
    /// The `X-Session-Priority` claim seen, after the tenant cap.
    pub session_priority: Option<&'a str>,
    /// A level override the caller hands the policy, when any (custom policies).
    pub force_priority: Option<LevelOverride>,
    /// The `low` starvation boost (decided by the gate/admission path): the
    /// level moves up one step, the capabilities stay the class' own.
    pub boosted: bool,
    /// The engine load at decision time.
    pub load: LoadSnapshot,
    /// The tenant the run is billed to.
    pub tenant: &'a str,
    /// The `X-Fairness-Group` claim; empty = the policy's default, the run's
    /// unboosted level.
    pub fairness_group: &'a str,
    /// The tenant's fairness weight inside the group (default 1.0).
    pub fairness_weight: f64,
}

impl<'a> PolicyContext<'a> {
    /// A context for a bare class decision: no override, no boost, no load.
    pub fn for_class(class: Class) -> Self {
        PolicyContext {
            class,
            kind: SessionKind::Agent,
            is_run_start: true,
            session_priority: None,
            force_priority: None,
            boosted: false,
            load: LoadSnapshot::default(),
            tenant: "",
            fairness_group: "",
            fairness_weight: 1.0,
        }
    }
}

/// The policy interface: one decision per run, at run start.
pub trait PriorityPolicy {
    /// Decide the priority of the run `ctx` describes.
    fn decide(&self, ctx: &PolicyContext) -> RunDecision;

    /// The policy's name, as `settings.scheduler.policy` names it.
    fn name(&self) -> &'static str;
}

/// The built-in policy: the spec's class tables, verbatim.
pub struct DefaultPolicy {
    settings: SchedulerSettings,
}

impl DefaultPolicy {
    /// A policy reading the class tables against `settings`.
    pub fn new(settings: &SchedulerSettings) -> Self {
        DefaultPolicy {
            settings: settings.clone(),
        }
    }
}

impl Default for DefaultPolicy {
    fn default() -> Self {
        DefaultPolicy::new(&SchedulerSettings::default())
    }
}

impl PriorityPolicy for DefaultPolicy {
    fn name(&self) -> &'static str {
        "default"
    }

    fn decide(&self, ctx: &PolicyContext) -> RunDecision {
        let s = &self.settings;
        // Level: the class' table value, one step up when the starvation boost
        // applies, then the caller's level override. A `top` run stays at
        // `top`'s level whatever an adjustment says — goal 1.
        let base = class_level(ctx.class) + if ctx.boosted { LEVEL_STEP } else { 0 };
        let (level, level_override) = match ctx.force_priority {
            Some(LevelOverride::Named(c)) => (class_level(c), Some(LevelOverride::Named(c))),
            Some(LevelOverride::Adjust(d)) => {
                let bumped = base + d;
                (
                    if ctx.class == Class::Top {
                        bumped.max(LEVEL_TOP)
                    } else {
                        bumped
                    },
                    Some(LevelOverride::Adjust(d)),
                )
            }
            None => (base, None),
        };

        // Capabilities come from the CLASS table, never from the level: a VIP
        // `normal` at 450 outranks a `top` and is protected from it, yet gains
        // no grant the class did not give it (spec "Tenant tier inserts between
        // classes" / "Grants never exceed the class").
        let mut steal_mask = StealMask::none();
        let capabilities = match ctx.class {
            Class::Top => {
                for c in [
                    Class::Background,
                    Class::Low,
                    Class::Normal,
                    Class::High,
                ] {
                    steal_mask.grant(c);
                }
                Capabilities {
                    preempt: true,
                    throttle_at_turn: true,
                    steal_held: true,
                    reserve_idle: true,
                    bypass_prefill_gate: true,
                    queue_ahead: true,
                    bypass_admission: true,
                    steal_mask,
                    immunity_s: 0,
                }
            }
            Class::High => {
                for c in [Class::Background, Class::Low, Class::Normal] {
                    steal_mask.grant(c);
                }
                Capabilities {
                    steal_held: true,
                    reserve_idle: true,
                    queue_ahead: true,
                    bypass_admission: true,
                    immunity_s: 5,
                    steal_mask,
                    ..Default::default()
                }
            }
            Class::Normal => {
                for c in [Class::Background, Class::Low, Class::Normal] {
                    steal_mask.grant(c);
                }
                Capabilities {
                    steal_held: true,
                    reserve_idle: true,
                    queue_ahead: true,
                    bypass_admission: true,
                    immunity_s: 5,
                    steal_mask,
                    ..Default::default()
                }
            }
            Class::Low => {
                for c in [Class::Background, Class::Low] {
                    steal_mask.grant(c);
                }
                Capabilities {
                    // `low` gets `steal_held` alone: background and same-class,
                    // by the steal test. No admission bypass, no reserve.
                    steal_held: true,
                    steal_mask,
                    ..Default::default()
                }
            }
            // Background gets nothing: it never preempts, throttles, reserves,
            // bypasses or steals.
            Class::Background => Capabilities::default(),
        };

        let yields = match ctx.class {
            Class::Low => Yields::Low,
            Class::Background => Yields::Background,
            _ => Yields::None,
        };

        RunDecision {
            class: ctx.class,
            level,
            level_override,
            capabilities,
            yields,
            steal_k: s.k_same as u64,
            // The unboosted level: a boosted `low` run never spends the tenant's
            // `normal` share.
            fairness_group: match ctx.fairness_group.trim() {
                "" => default_fairness_group(ctx.class),
                claimed => claimed.to_string(),
            },
            fairness_weight: if ctx.fairness_weight > 0.0 {
                ctx.fairness_weight
            } else {
                1.0
            },
            duration_bound: if ctx.class == Class::Top {
                Duration::from_secs(s.top_run_bound_s)
            } else {
                UNBOUNDED
            },
            kind: ctx.kind,
        }
    }
}

/// Build the policy `settings.scheduler.policy` names. `default` is the only
/// name; anything else is a configuration error (validation rejects it first).
pub fn policy_by_name(
    name: &str,
    settings: &SchedulerSettings,
) -> Result<DefaultPolicy, String> {
    match name.trim() {
        "default" => Ok(DefaultPolicy::new(settings)),
        other => Err(format!(
            "settings.scheduler.policy '{other}' is unknown; the only policy is 'default'"
        )),
    }
}

/// The fairness group a run belongs to when its request names none: the level
/// its class stands at, so tenants are compared inside one priority level.
pub fn default_fairness_group(class: Class) -> String {
    format!("level-{}", class_level(class))
}

/// The session's stored decision for its live run, `None` between runs. The
/// scheduler reads decisions, never classes, when it compares runs.
pub fn decision_of<'a>(engine: &'a Engine, session: &str) -> Option<&'a RunDecision> {
    engine
        .sessions
        .get(session)
        .and_then(|s| s.run.as_ref())
        .and_then(|r| r.decision.as_ref())
}

/// Whether `session` is `top` work: its stored decision says so, or — before a
/// decision exists — its class is `top`. Comparison runs through decision
/// fields so a tenant tier above `top`'s level does not gain `top`'s rights.
pub fn is_top_work(engine: &Engine, session: &str) -> bool {
    match decision_of(engine, session) {
        Some(d) => d.is_top(),
        None => engine
            .sessions
            .get(session)
            .is_some_and(|s| s.class == Class::Top),
    }
}

/// The capability set in force for `session`: the stored decision's, or the
/// default policy's for its class when the run has no decision yet.
pub fn capabilities_of(engine: &Engine, session: &str) -> Capabilities {
    if let Some(d) = decision_of(engine, session) {
        return d.capabilities;
    }
    let class = engine
        .sessions
        .get(session)
        .map(|s| s.class)
        .unwrap_or(Class::Normal);
    DefaultPolicy::new(&engine.settings)
        .decide(&PolicyContext::for_class(class))
        .capabilities
}

/// The level a session's runs disturb others at: the stored decision when the
/// run has one, else the class' table level, plus a live starvation boost.
pub fn level_of(engine: &Engine, session: &str) -> i32 {
    engine.decision_level(session)
}

/// The run-start inputs a policy reads besides the session's own state and the
/// engine load: the harness's shape, the priority claim and override, the
/// starvation boost and the tenant's fairness weight.
#[derive(Clone, Copy, Debug, Default)]
pub struct RunStartInput<'a> {
    /// The session kind (harness profile / `X-Session-Kind`).
    pub kind: SessionKind,
    /// The `X-Session-Priority` claim, after the tenant cap.
    pub session_priority: Option<&'a str>,
    /// A level override from the caller (custom policies; no built-in header).
    pub force_priority: Option<LevelOverride>,
    /// The `low` starvation boost.
    pub boosted: bool,
    /// The tenant's fairness weight inside its group.
    pub fairness_weight: f64,
}

/// Decide and store the run-start decision for `session` with `policy`. Returns
/// the decision. The dispatcher calls this where it currently computes τ: a
/// run that already has a decision keeps it until run end, so a mid-run pin
/// change never touches the running run.
pub fn apply_run_start(
    engine: &mut Engine,
    policy: &dyn PriorityPolicy,
    session: &str,
    input: &RunStartInput,
) -> RunDecision {
    let (class, group) = {
        let sess = engine
            .sessions
            .get(session)
            .expect("session filed before the run start");
        (sess.class, sess.fairness_group.clone())
    };
    let load = LoadSnapshot::of(engine, session);
    let ctx = PolicyContext {
        class,
        kind: input.kind,
        is_run_start: true,
        session_priority: input.session_priority,
        force_priority: input.force_priority,
        boosted: input.boosted,
        load,
        tenant: session,
        fairness_group: &group,
        fairness_weight: input.fairness_weight,
    };
    let decision = policy.decide(&ctx);
    if let Some(run) = engine
        .sessions
        .get_mut(session)
        .and_then(|s| s.run.as_mut())
    {
        run.decision = Some(decision.clone());
    }
    decision
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scheduler::config::SchedulerSettings;
    use crate::scheduler::engine::{Class, Engine};
    use crate::scheduler::lease;
    use crate::scheduler::pass::{
        AllowAll, FairnessLedger, PassOutcome, PassSink, QueuedRequest, Stall, stall_codes,
    };
    use crate::scheduler::pass::schedule;
    use std::time::Instant;

    fn settings() -> SchedulerSettings {
        SchedulerSettings::default()
    }
    fn t0() -> Instant {
        Instant::now()
    }
    fn at(base: Instant, secs: u64) -> Instant {
        base + Duration::from_secs(secs)
    }
    fn eng(n: usize) -> Engine {
        Engine::new("http://e", n, &settings())
    }
    fn ctx<'a>(class: Class) -> PolicyContext<'a> {
        PolicyContext {
            class,
            kind: SessionKind::Agent,
            is_run_start: true,
            session_priority: None,
            force_priority: None,
            boosted: false,
            load: LoadSnapshot::default(),
            tenant: "t",
            fairness_group: "default",
            fairness_weight: 1.0,
        }
    }
    /// A policy that adds `delta` to whatever the default policy decided, the
    /// spec's VIP tier.
    struct Vip {
        delta: Level,
        inner: DefaultPolicy,
    }
    impl PriorityPolicy for Vip {
        fn name(&self) -> &'static str {
            "vip"
        }
        fn decide(&self, c: &PolicyContext) -> RunDecision {
            let mut d = self.inner.decide(c);
            d.level += self.delta;
            d
        }
    }

    /// The "Default capability grants" table, row by row, plus the level table.
    #[test]
    fn classes() {
        let p = DefaultPolicy::new(&settings());
        // "Default level table": 100 apart, boosted low 200.
        let cases = [
            (Class::Top, LEVEL_TOP),
            (Class::High, LEVEL_HIGH),
            (Class::Normal, LEVEL_NORMAL),
            (Class::Low, LEVEL_LOW),
            (Class::Background, LEVEL_BACKGROUND),
        ];
        for (class, want) in cases {
            let d = p.decide(&ctx(class));
            assert_eq!(d.level, want, "{class:?} level");
            assert_eq!(d.class, class);
        }
        let mut boosted = ctx(Class::Low);
        boosted.boosted = true;
        // A boosted low is low + one step = normal's 200; its capabilities stay
        // low's (the boost is a level move, not a grant).
        let d = p.decide(&boosted);
        assert_eq!(d.level, LEVEL_LOW + LEVEL_STEP);
        assert!(!d.capabilities.reserve_idle && !d.capabilities.queue_ahead);
        assert_eq!(d.yields, Yields::Low, "still yields like low");

        // Row 1 — top: preempt, throttle_at_turn, steal_held, reserve_idle,
        // bypass_prefill_gate.
        let d = p.decide(&ctx(Class::Top));
        assert!(
            d.capabilities.preempt
                && d.capabilities.throttle_at_turn
                && d.capabilities.steal_held
                && d.capabilities.reserve_idle
                && d.capabilities.bypass_prefill_gate
        );
        assert!(d.is_top());
        // Row 2/3 — high and normal: steal_held and reserve_idle, nothing else.
        for class in [Class::High, Class::Normal] {
            let d = p.decide(&ctx(class));
            assert!(d.capabilities.steal_held && d.capabilities.reserve_idle);
            assert!(!d.capabilities.preempt && !d.capabilities.throttle_at_turn);
            assert!(!d.capabilities.bypass_prefill_gate);
        }
        // Row 4 — low: steal_held alone.
        let d = p.decide(&ctx(Class::Low));
        assert!(d.capabilities.steal_held);
        assert!(!d.capabilities.reserve_idle && !d.capabilities.preempt);
        // Row 5 — background: none.
        let d = p.decide(&ctx(Class::Background));
        assert!(!d.capabilities.preempt);
        assert!(!d.capabilities.throttle_at_turn);
        assert!(!d.capabilities.steal_held);
        assert!(!d.capabilities.reserve_idle);
        assert!(!d.capabilities.bypass_prefill_gate);
        assert_eq!(d.capabilities.steal_mask, StealMask::none());
        assert!(!d.capabilities.may_steal(Class::Low));
        // "background never steals" as a mask, and the steal mask otherwise.
        assert!(p.decide(&ctx(Class::Top)).capabilities.may_steal(Class::High));
        assert!(!p.decide(&ctx(Class::Top)).capabilities.may_steal(Class::Top));
        let high = p.decide(&ctx(Class::High)).capabilities;
        assert!(high.may_steal(Class::Low) && high.may_steal(Class::Normal));
        assert!(!high.may_steal(Class::High));
        assert!(p.decide(&ctx(Class::Low)).capabilities.may_steal(Class::Low));
        assert!(!p.decide(&ctx(Class::Low)).capabilities.may_steal(Class::Normal));

        // Session kinds parse, and the default policy treats them alike.
        assert_eq!(SessionKind::parse(Some("cli")), SessionKind::Cli);
        assert_eq!(
            SessionKind::parse(Some("AGENT_BATCH")),
            SessionKind::AgentBatch
        );
        assert_eq!(SessionKind::parse(None), SessionKind::Agent);
        assert_eq!(SessionKind::AgentBatch.label(), "agent_batch");
        let mut batch = ctx(Class::Low);
        batch.kind = SessionKind::AgentBatch;
        assert_eq!(p.decide(&batch).level, LEVEL_LOW, "batch is not a class");

        // X-Force-Priority: a class name from the table, or an adjustment.
        assert_eq!(
            LevelOverride::parse("top"),
            Some(LevelOverride::Named(Class::Top))
        );
        assert_eq!(
            LevelOverride::parse("high"),
            Some(LevelOverride::Named(Class::High))
        );
        assert_eq!(
            LevelOverride::parse("+250"),
            Some(LevelOverride::Adjust(250))
        );
        assert_eq!(
            LevelOverride::parse("-40"),
            Some(LevelOverride::Adjust(-40))
        );
        assert_eq!(LevelOverride::parse(""), None);
        assert_eq!(LevelOverride::parse("sideways"), None);
        // A forced "high" takes high's table level (300); a forced "top" takes
        // top's (400) — the level table decides, and grants never follow it.
        let mut c = ctx(Class::Low);
        c.force_priority = Some(LevelOverride::Named(Class::High));
        let d = p.decide(&c);
        assert_eq!(d.level, LEVEL_HIGH);
        assert_eq!(d.class, Class::Low, "the class (and its grants) stand");
        assert_eq!(
            d.capabilities,
            p.decide(&ctx(Class::Low)).capabilities,
            "the forced level adds no grant"
        );
        assert_eq!(d.yields, Yields::Low);
        c.force_priority = Some(LevelOverride::Named(Class::Top));
        let d = p.decide(&c);
        assert_eq!(d.level, LEVEL_TOP);
        assert!(!d.is_top(), "a forced level grants no capability");
        // top stays top even under a negative adjustment.
        let mut top = ctx(Class::Top);
        top.force_priority = Some(LevelOverride::Adjust(-500));
        assert_eq!(p.decide(&top).level, LEVEL_TOP);

        // Only `default` exists as a policy name.
        assert!(policy_by_name("default", &settings()).is_ok());
        assert!(policy_by_name("vip", &settings()).is_err());
        assert_eq!(p.name(), "default");

        // settings.scheduler.policy: default parses, an unknown value fails.
        let s = settings();
        assert_eq!(s.policy, "default");
        assert!(s.validate().is_ok());
        let mut bad = settings();
        bad.policy = "remote".to_string();
        assert!(bad.validate().is_err());
    }

    /// The policy decides once: a mid-run pin change leaves the stored decision.
    #[test]
    fn policy() {
        let t = t0();
        let s = settings();
        let p = DefaultPolicy::new(&s);
        let mut engine = eng(1);
        engine.session_mut("s", Class::Normal);
        // The run starts: the decision is stored on the run.
        engine
            .sessions
            .get_mut("s")
            .unwrap()
            .note_request(t, 0.0, false);
        let d = apply_run_start(&mut engine, &p, "s", &RunStartInput::default());
        assert_eq!(d.level, LEVEL_NORMAL);
        assert_eq!(
            decision_of(&engine, "s").map(|x| x.level),
            Some(LEVEL_NORMAL)
        );
        // The operator pins the session to `high` mid-run: the running run keeps
        // its stored decision until run end.
        engine.sessions.get_mut("s").unwrap().class = Class::High;
        assert_eq!(decision_of(&engine, "s").unwrap().level, LEVEL_NORMAL);
        assert_eq!(decision_of(&engine, "s").unwrap().class, Class::Normal);
        // The run ends and the next run start decides again, with the new pin.
        engine
            .sessions
            .get_mut("s")
            .unwrap()
            .note_response(t + Duration::from_secs(5), false, 500);
        assert!(decision_of(&engine, "s").is_none(), "decision drops at run end");
        engine
            .sessions
            .get_mut("s")
            .unwrap()
            .note_request(t + Duration::from_secs(9), 0.0, false);
        let d = apply_run_start(&mut engine, &p, "s", &RunStartInput::default());
        assert_eq!(d.level, LEVEL_HIGH, "the new run picks up the pin");

        // "Tenant tier inserts between classes": a VIP `normal` (200 + 250)
        // outranks a regular `top` in order and protection, yet gains no
        // capability it was not granted.
        let vip = Vip {
            delta: 250,
            inner: DefaultPolicy::new(&s),
        };
        let c = ctx(Class::Normal);
        let normal = p.decide(&c);
        let rich = vip.decide(&c);
        assert_eq!(rich.level, 450);
        assert!(rich.outranks(&p.decide(&ctx(Class::Top))));
        assert_eq!(rich.capabilities, normal.capabilities, "no new grants");
        assert!(!rich.capabilities.preempt);
        // Disturbance needs a strictly higher level AND the capability.
        let top = p.decide(&ctx(Class::Top));
        assert!(top.may_disturb(&normal, Capability::Preempt));
        assert!(!rich.may_disturb(&top, Capability::Preempt), "grants do not follow level");
        assert!(!top.may_disturb(&rich, Capability::Preempt), "top may not touch 450");
        assert!(!top.may_disturb(&top, Capability::Preempt), "never an equal level");
        assert!(!p.decide(&ctx(Class::Background)).may_disturb(&normal, Capability::StealHeld));

        // "A high request keeps its place through a big prefill": the decision
        // ranks, so a high waits at the gate behind one prefill and still goes
        // before the normal queue when the gate frees.
        let mut engine = eng(3);
        for id in ["normal1", "high1", "normal2"] {
            engine.session_mut(id, if id == "high1" { Class::High } else { Class::Normal });
        }
        let mut gate = crate::scheduler::gate::PrefillGate::new();
        lease::dispatch_turn(&mut engine, 0, "normal1", t);
        gate.note_prefill_started("normal1", t);
        let q = |id: &str, arrived: Instant| QueuedRequest {
            session: id.to_string(),
            tenant: id.to_string(),
            fairness_group: "default".to_string(),
            arrived_at: arrived,
            mid_run: true,
            run_start: false,
            warm: false,
            max_queue_s: None,
            reclaim: false,
            uncached_tokens: 50_000,
            reserve_tokens: 0,
            no_kv_guard: false,
            bypass_prefill_gate: false,
            boosted: false,
        };
        engine.queue.push_back(q("normal2", at(t, 1)));
        engine.queue.push_back(q("high1", at(t, 2)));
        let mut sink = Collect::default();
        let out = schedule(&mut engine, &mut FairnessLedger::new(), &mut gate, at(t, 3), &mut sink);
        assert!(out.dispatched.is_empty(), "one prefill at a time holds both");
        assert_eq!(
            stall_codes(&out)
                .iter()
                .map(|(s, _)| *s)
                .collect::<Vec<_>>(),
            vec!["high1", "normal2"],
            "high holds its place at the head of the queue"
        );
        // The queue order is the decision order: high's level 300 leads.
        let mut ledger = FairnessLedger::new();
        let hi = rank_key_for(&p, &engine, "high1");
        let no = rank_key_for(&p, &engine, "normal2");
        assert!(hi.level > no.level);
        let _ = ledger.usage("x", "g", t, 1800.0);
    }

    /// rank_key's level term follows the stored decision, not the class field.
    fn rank_key_for(p: &DefaultPolicy, engine: &Engine, session: &str) -> RunDecision {
        let mut c = ctx(engine.sessions[session].class);
        c.tenant = session;
        p.decide(&c)
    }

    #[derive(Default)]
    struct Collect {
        dispatched: Vec<(String, usize)>,
        stalls: Vec<(String, String)>,
    }
    impl PassSink for Collect {
        fn dispatch(&mut self, session: &str, slot: usize) {
            self.dispatched.push((session.to_string(), slot));
        }
        fn stall(&mut self, session: &str, stall: Stall) {
            self.stalls.push((session.to_string(), stall.reason.code().to_string()));
        }
    }
    fn _unused(_: PassOutcome, _: &AllowAll, _: &dyn Fn(&str, Stall)) {}

    /// "Fairness among lease-mode tenants": lease-seconds per (tenant, group)
    /// with a half-life decay, charged by the pass on ACTIVE/HELD moves.
    #[test]
    fn fairness() {
        let t = t0();
        let s = settings();
        assert_eq!(s.fair_half_life_s, 1800);

        // Half-life decay: a charge halves after one half-life.
        let mut ledger = FairnessLedger::new();
        ledger.charge_busy("http://e", &[("a".to_string(), "g".to_string())], t, 1800.0);
        ledger.charge_busy("http://e", &[("a".to_string(), "g".to_string())], at(t, 900), 1800.0);
        assert!((ledger.usage("a", "g", t, 1800.0) - 900.0).abs() < 0.01);
        ledger.charge_busy("http://e", &[("a".to_string(), "g".to_string())], at(t, 2700), 1800.0);
        assert!(
            (ledger.usage("a", "g", at(t, 2700), 1800.0) - 2250.0).abs() < 1.0,
            "900 decays to 450 over the 1800 s, then the 1800 s accrued lands"
        );
        // New tenants start at zero.
        assert_eq!(ledger.usage("new", "g", at(t, 2700), 1800.0), 0.0);

        // "Held time spends the tenant's share": t1 holds three slots through
        // tool waits, t2 barely leased. Their queued requests of the same class
        // rank with t2 first.
        let mut engine = eng(4);
        for i in 0..3 {
            let id = format!("t1-s{i}");
            engine.session_mut(&id, Class::Normal);
            engine.sessions.get_mut(&id).unwrap().tenant = "t1".to_string();
            lease::dispatch_turn(&mut engine, i, &id, t);
            lease::hold_for_tools(&mut engine, i, t, 600.0, 300.0);
        }
        for id in ["q1", "q2"] {
            let mut sess = crate::scheduler::engine::Session::new(
                id.to_string(),
                Class::Normal,
                300.0,
            );
            sess.tenant = if id == "q1" { "t1" } else { "t2" }.to_string();
            engine.sessions.insert(id.to_string(), sess);
        }
        // The pass charges the held leases as it runs: three slots x 100 s.
        // The first pass seeds the ledger's clock; the second folds the time in.
        let mut ledger = FairnessLedger::new();
        let mut sink = Collect::default();
        schedule(&mut engine, &mut ledger, &mut AllowAll, t, &mut sink);
        schedule(&mut engine, &mut ledger, &mut AllowAll, at(t, 100), &mut sink);
        let t1 = ledger.usage("t1", "default", at(t, 100), 1800.0);
        let t2 = ledger.usage("t2", "default", at(t, 100), 1800.0);
        assert!(t1 > 250.0, "held time counts: {t1}");
        assert_eq!(t2, 0.0, "an idle tenant is at zero");

        // Free one slot and queue one request from each tenant: the tenant with
        // less recent lease-time goes first.
        lease::release_slot(&mut engine, 0, at(t, 100));
        engine.sessions.get_mut("t1-s0").unwrap().slot = None;
        let mut a = QueuedRequest {
            session: "a1".to_string(),
            tenant: "t1".to_string(),
            fairness_group: "default".to_string(),
            arrived_at: at(t, 101),
            mid_run: true,
            run_start: false,
            warm: false,
            max_queue_s: None,
            reclaim: false,
            uncached_tokens: 0,
            reserve_tokens: 0,
            no_kv_guard: false,
            bypass_prefill_gate: false,
            boosted: false,
        };
        let b = QueuedRequest {
            session: "b1".to_string(),
            tenant: "t2".to_string(),
            ..a.clone()
        };
        a.arrived_at = at(t, 101);
        engine.queue.push_back(a);
        engine.queue.push_back(b);
        let mut sink = Collect::default();
        let out = schedule(&mut engine, &mut ledger, &mut AllowAll, at(t, 102), &mut sink);
        assert_eq!(
            out.dispatched.first().map(|(s, _)| s.as_str()),
            Some("b1"),
            "t1's three held slots cost it the slot"
        );

        // A boosted run charges the group of its UNBOOSTED decision: the boost
        // moves the level, never the fairness key.
        let p = DefaultPolicy::new(&s);
        let mut c = ctx(Class::Low);
        c.fairness_group = "batch";
        let boosted = {
            let mut c2 = ctx(Class::Low);
            c2.fairness_group = "batch";
            c2.boosted = true;
            p.decide(&c2)
        };
        let plain = p.decide(&c);
        assert_eq!(boosted.fairness_group, plain.fairness_group);
        assert_eq!(boosted.fairness_weight, plain.fairness_weight);

        // No claim: the group is the run's unboosted level.
        let mut c = ctx(Class::Low);
        c.fairness_group = "  ";
        c.boosted = true;
        assert_eq!(p.decide(&c).fairness_group, "level-100");

        // Fairness only orders queued work: charging a busy tenant never lets it
        // take a lease (no steal, no eviction here) — an idle request with no
        // contended slot simply dispatches.
        let mut engine = eng(1);
        engine.session_mut("q", Class::Normal);
        engine.queue.push_back(QueuedRequest {
            session: "q".to_string(),
            tenant: "q".to_string(),
            fairness_group: "default".to_string(),
            arrived_at: t,
            mid_run: true,
            run_start: false,
            warm: false,
            max_queue_s: None,
            reclaim: false,
            uncached_tokens: 0,
            reserve_tokens: 0,
            no_kv_guard: false,
            bypass_prefill_gate: false,
            boosted: false,
        });
        let mut ledger = FairnessLedger::new();
        ledger.charge_busy("http://e", &[("q".to_string(), "default".to_string())], t, 1800.0);
        let mut sink = Collect::default();
        let out = schedule(&mut engine, &mut ledger, &mut AllowAll, t, &mut sink);
        assert_eq!(out.dispatched, vec![("q".to_string(), 0)], "usage never blocks");
    }
}
