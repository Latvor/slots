//! Pure stage snapshot producer for one Slots pass clock.
//!
//! The caller reads each event owner's coverage attestation, then the quota and
//! rotation event windows, demand rows and inference pool measurements, then the
//! attestations again, all under its own pass lock. [`produce`] turns those already
//! read inputs into one canonical [`Snapshot`]. It opens no store, bus, file,
//! process or clock, and names no tenant, provider or account: pool, profile,
//! subject and instance names are opaque caller strings.
//!
//! A snapshot is *complete* only when every source attests a complete, fresh
//! window that reaches back over its whole horizon and every pool has measured
//! capacity and usage. An incomplete snapshot is still produced, so a preview can
//! show what is missing, but [`Snapshot::require_complete`] refuses it. A missing
//! or incomplete source never certifies an empty window.

use crate::json::{Writer, zero};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

/// Seconds of quota events retained in a stage.
pub const QUOTA_HORIZON_S: f64 = 3600.0;
/// Seconds of rotation events retained in a stage.
pub const ROTATION_HORIZON_S: f64 = 7200.0;
/// Maximum age, in seconds, of a demand row retained in a stage.
pub const DEMAND_HORIZON_S: f64 = 180.0;
/// Maximum age, in seconds, of a coverage attestation's `until` edge.
pub const FRESHNESS_S: f64 = 60.0;
/// Seconds of quota events that count as current pool pressure.
pub const PRESSURE_S: f64 = 600.0;
/// Seconds of rotation events summarized as recent rotation outcomes.
pub const ROTATION_SUMMARY_S: f64 = 3600.0;

/// An event or demand owner whose window a stage covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Source {
    Quota,
    Rotation,
    Demand,
}

impl Source {
    pub const ALL: [Source; 3] = [Source::Quota, Source::Rotation, Source::Demand];

    pub fn name(self) -> &'static str {
        match self {
            Source::Quota => "quota",
            Source::Rotation => "rotation",
            Source::Demand => "demand",
        }
    }

    /// How far back, in seconds, the source's attested window must reach.
    pub fn horizon(self) -> f64 {
        match self {
            Source::Quota => QUOTA_HORIZON_S,
            Source::Rotation => ROTATION_HORIZON_S,
            Source::Demand => DEMAND_HORIZON_S,
        }
    }
}

/// An owner's statement that it published every row in `[since, until]`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Attestation {
    pub complete: bool,
    pub since: f64,
    pub until: f64,
    /// Store version the attestation was read at; it fences source movement.
    pub version: u64,
}

impl Attestation {
    fn has_finite_edges(self) -> bool {
        self.since.is_finite() && self.until.is_finite()
    }

    /// Inclusive for both stage classification and cache admission. Subtracting
    /// the two rounded timestamps can disagree with this deadline at equality.
    pub(crate) fn fresh_until(self) -> f64 {
        self.until + FRESHNESS_S
    }
}

/// One read of every source's attestation. `None` means the owner has none.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Attestations {
    pub quota: Option<Attestation>,
    pub rotation: Option<Attestation>,
    pub demand: Option<Attestation>,
}

impl Attestations {
    pub fn get(&self, source: Source) -> Option<Attestation> {
        match source {
            Source::Quota => self.quota,
            Source::Rotation => self.rotation,
            Source::Demand => self.demand,
        }
    }
}

/// Why a source's window does or does not cover the pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Coverage {
    Covered,
    /// The owner published no attestation.
    Absent,
    /// The window is marked incomplete or the supplied times are invalid.
    Incomplete,
    /// The window starts after `at - horizon`.
    Short,
    /// The window ends more than [`FRESHNESS_S`] before the pass clock.
    Stale,
    /// The window ends after the pass clock (clock skew or a future row).
    Ahead,
}

impl Coverage {
    pub fn name(self) -> &'static str {
        match self {
            Coverage::Covered => "covered",
            Coverage::Absent => "absent",
            Coverage::Incomplete => "incomplete",
            Coverage::Short => "short",
            Coverage::Stale => "stale",
            Coverage::Ahead => "ahead",
        }
    }
}

/// Recognized quota owner events. Any other journal event is not stage input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum QuotaKind {
    Choose,
    ChooseWait,
    RotationRequest,
    Opened,
    Closed,
}

impl QuotaKind {
    pub fn parse(event: &str) -> Option<Self> {
        Some(match event {
            "choose" => Self::Choose,
            "choose-wait" => Self::ChooseWait,
            "rotation-request" => Self::RotationRequest,
            "opened" => Self::Opened,
            "closed" => Self::Closed,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Choose => "choose",
            Self::ChooseWait => "choose-wait",
            Self::RotationRequest => "rotation-request",
            Self::Opened => "opened",
            Self::Closed => "closed",
        }
    }
}

/// Recognized rotation owner events. Any other journal event is not stage input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RotationKind {
    Rotate,
    RotateRefused,
    RotateFailed,
    RotationCommitted,
    RotationHeld,
    SafetyNetCatch,
}

impl RotationKind {
    pub fn parse(event: &str) -> Option<Self> {
        Some(match event {
            "rotate" => Self::Rotate,
            "rotate-refused" => Self::RotateRefused,
            "rotate-failed" => Self::RotateFailed,
            "rotation-committed" => Self::RotationCommitted,
            "rotation-held" => Self::RotationHeld,
            "safety-net-catch" => Self::SafetyNetCatch,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Rotate => "rotate",
            Self::RotateRefused => "rotate-refused",
            Self::RotateFailed => "rotate-failed",
            Self::RotationCommitted => "rotation-committed",
            Self::RotationHeld => "rotation-held",
            Self::SafetyNetCatch => "safety-net-catch",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct QuotaEvent {
    pub at: f64,
    pub kind: QuotaKind,
    /// Profile the event names; a choice without one is a wait.
    pub profile: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RotationEvent {
    pub at: f64,
    pub kind: RotationKind,
    /// Opaque subject (e.g. the rotated holder) the event names.
    pub subject: Option<String>,
}

/// One instance's resident demand at its own sample time.
#[derive(Debug, Clone, PartialEq)]
pub struct DemandRow {
    pub at: f64,
    pub instance: String,
    pub running: u64,
    pub could_use: u64,
    /// The instance is waiting for a phase or a wake, so it wants `could_use`.
    pub waiting: bool,
    pub max_acting: Option<u64>,
}

impl DemandRow {
    /// Slots this instance can use now.
    pub fn wanted(&self) -> u64 {
        if self.waiting {
            self.could_use
        } else {
            self.running
        }
    }
}

/// One inference pool's measurement at the pass clock.
#[derive(Debug, Clone, PartialEq)]
pub struct Pool {
    pub name: String,
    /// Profiles whose quota events count as this pool's pressure.
    pub profiles: Vec<String>,
    pub capacity: Option<f64>,
    pub usage: Option<f64>,
}

/// Everything read for one pass under the caller's pass lock.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Input {
    /// Pass clock, in epoch seconds.
    pub at: f64,
    /// Attestations read before the event windows.
    pub before: Attestations,
    /// Attestations read after the event windows.
    pub after: Attestations,
    pub quota: Vec<QuotaEvent>,
    pub rotation: Vec<RotationEvent>,
    pub demand: Vec<DemandRow>,
    pub pools: Vec<Pool>,
}

/// Input that cannot form any stage, complete or not.
#[derive(Debug, Clone, PartialEq)]
pub enum StageError {
    InvalidClock,
    InvalidAttestation(Source),
    /// An attestation changed between the two reads under the pass lock.
    CoverageMoved(Source),
    InvalidEventTime(Source),
    InvalidDemand(String),
    EmptyDemandInstance,
    DuplicateDemand(String),
    EmptyPoolName,
    DuplicatePool(String),
    InvalidPoolQuantity(String),
}

impl fmt::Display for StageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidClock => write!(f, "pass clock is not a finite nonnegative time"),
            Self::InvalidAttestation(s) => {
                write!(f, "{} coverage attestation has a nonfinite edge", s.name())
            }
            Self::CoverageMoved(s) => {
                write!(f, "{} coverage moved during stage acquisition", s.name())
            }
            Self::InvalidEventTime(s) => write!(f, "{} event has no valid timestamp", s.name()),
            Self::InvalidDemand(i) => write!(f, "demand for {i} has no valid timestamp"),
            Self::EmptyDemandInstance => write!(f, "demand row names no instance"),
            Self::DuplicateDemand(i) => write!(f, "demand for {i} appears more than once"),
            Self::EmptyPoolName => write!(f, "inference pool has no name"),
            Self::DuplicatePool(p) => write!(f, "inference pool {p} appears more than once"),
            Self::InvalidPoolQuantity(p) => {
                write!(f, "inference pool {p} has a negative or nonfinite quantity")
            }
        }
    }
}

impl std::error::Error for StageError {}

/// Something that keeps a produced stage from being complete.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Gap {
    Source(Source, Coverage),
    NoPools,
    CapacityUnknown(String),
}

impl fmt::Display for Gap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Gap::Source(s, c) => write!(f, "{} coverage is {}", s.name(), c.name()),
            Gap::NoPools => write!(f, "no inference pool was measured"),
            Gap::CapacityUnknown(p) => write!(f, "inference pool {p} capacity is unknown"),
        }
    }
}

/// Refusal to use an incomplete stage for a live pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal(pub Vec<Gap>);

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "stage is incomplete: ")?;
        for (i, gap) in self.0.iter().enumerate() {
            if i > 0 {
                write!(f, "; ")?;
            }
            write!(f, "{gap}")?;
        }
        Ok(())
    }
}

impl std::error::Error for Refusal {}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Measure {
    Measured {
        capacity: f64,
        usage: f64,
        free: f64,
        draining: bool,
    },
    Unknown,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PoolStage {
    pub name: String,
    pub profiles: Vec<String>,
    pub measure: Measure,
    /// Rotation requests from this pool's profiles within [`PRESSURE_S`].
    pub rotation_requests: u64,
    pub closed: Vec<String>,
    pub opened: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct QuotaCounts {
    pub choices: u64,
    /// Explicit waits plus choices that named no profile.
    pub waits: u64,
    pub rotation_requests: u64,
    pub opened: u64,
    pub closed: u64,
}

/// Rotation holds counted together: how many, and the earliest and latest time.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Hold {
    pub n: u64,
    pub first: f64,
    pub last: f64,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct RotationCounts {
    /// Outcomes within [`ROTATION_SUMMARY_S`].
    pub done: u64,
    pub refused_or_failed: u64,
    pub committed: u64,
    pub safety_net: u64,
    /// Holds across the whole rotation window, by subject. A hold whose event
    /// names no subject counts under `"?"`, the same key as a hold naming `"?"`
    /// itself; [`Snapshot::hold_identities`] keeps the two apart.
    pub holds: BTreeMap<String, Hold>,
}

/// Retained rotation holds by exact identity.
///
/// A hold whose event names no subject is unattributed. Every other hold is
/// keyed by the exact subject string its event carried, including `""` and
/// `"?"`. No subject string is reserved, so an unattributed hold never shares
/// an entry with a named one.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct HoldIdentities {
    /// Holds whose event named no subject.
    pub unattributed: Option<Hold>,
    /// Holds by the exact subject each event named.
    pub named: BTreeMap<String, Hold>,
}

/// One canonical, order-independent stage for a pass clock.
#[derive(Debug, Clone, PartialEq)]
pub struct Snapshot {
    pub at: f64,
    pub coverage: BTreeMap<Source, Coverage>,
    pub versions: BTreeMap<Source, u64>,
    pub quota: Vec<QuotaEvent>,
    pub rotation: Vec<RotationEvent>,
    /// Demand rows keyed by normalized instance identity.
    pub demand: BTreeMap<String, DemandRow>,
    pub pools: Vec<PoolStage>,
    pub quota_counts: QuotaCounts,
    pub rotation_counts: RotationCounts,
    /// Event and demand rows outside their windows, dropped from the stage.
    pub dropped: u64,
    pub gaps: Vec<Gap>,
}

/// Normalize an instance identity: forward slashes, lower case.
pub fn instance_key(value: &str) -> String {
    value.replace('\\', "/").to_lowercase()
}

fn valid_clock(at: f64) -> bool {
    at.is_finite() && at >= 0.0
}

/// Classify one source's attestation at the pass clock.
///
/// A missing attestation is always [`Coverage::Absent`]. For a present window,
/// an invalid clock or nonfinite edge yields [`Coverage::Incomplete`]. Use
/// [`produce`] for the corresponding [`StageError`] and the two-read check.
pub fn coverage(source: Source, attestation: Option<Attestation>, at: f64) -> Coverage {
    let Some(a) = attestation else {
        return Coverage::Absent;
    };
    if !a.complete || !valid_clock(at) || !a.has_finite_edges() {
        Coverage::Incomplete
    } else if a.since > at - source.horizon() {
        Coverage::Short
    } else if a.until > at {
        Coverage::Ahead
    } else if at > a.fresh_until() {
        Coverage::Stale
    } else {
        Coverage::Covered
    }
}

fn in_window(t: f64, at: f64, horizon: f64) -> bool {
    t >= at - horizon && t <= at
}

struct SourceWindows {
    coverage: BTreeMap<Source, Coverage>,
    versions: BTreeMap<Source, u64>,
    gaps: Vec<Gap>,
}

fn source_windows(input: &Input) -> Result<SourceWindows, StageError> {
    let at = input.at;
    if !valid_clock(at) {
        return Err(StageError::InvalidClock);
    }
    let mut coverage_by_source = BTreeMap::new();
    let mut versions = BTreeMap::new();
    let mut gaps = Vec::new();
    for source in Source::ALL {
        let (before, after) = (input.before.get(source), input.after.get(source));
        for a in [before, after].into_iter().flatten() {
            if !a.has_finite_edges() {
                return Err(StageError::InvalidAttestation(source));
            }
        }
        if before != after {
            return Err(StageError::CoverageMoved(source));
        }
        let state = coverage(source, before, at);
        if state != Coverage::Covered {
            gaps.push(Gap::Source(source, state));
        }
        coverage_by_source.insert(source, state);
        if let Some(a) = before {
            versions.insert(source, a.version);
        }
    }
    Ok(SourceWindows {
        coverage: coverage_by_source,
        versions,
        gaps,
    })
}

fn quota_window(events: &[QuotaEvent], at: f64) -> Result<Vec<QuotaEvent>, StageError> {
    let mut quota = Vec::new();
    for event in events {
        if !event.at.is_finite() {
            return Err(StageError::InvalidEventTime(Source::Quota));
        }
        if in_window(event.at, at, QUOTA_HORIZON_S) {
            quota.push(QuotaEvent {
                at: zero(event.at),
                ..event.clone()
            });
        }
    }
    quota.sort_by(|a, b| {
        a.at.total_cmp(&b.at)
            .then(a.kind.cmp(&b.kind))
            .then(a.profile.cmp(&b.profile))
    });
    Ok(quota)
}

fn rotation_window(events: &[RotationEvent], at: f64) -> Result<Vec<RotationEvent>, StageError> {
    let mut rotation = Vec::new();
    for event in events {
        if !event.at.is_finite() {
            return Err(StageError::InvalidEventTime(Source::Rotation));
        }
        if in_window(event.at, at, ROTATION_HORIZON_S) {
            rotation.push(RotationEvent {
                at: zero(event.at),
                ..event.clone()
            });
        }
    }
    rotation.sort_by(|a, b| {
        a.at.total_cmp(&b.at)
            .then(a.kind.cmp(&b.kind))
            .then(a.subject.cmp(&b.subject))
    });
    Ok(rotation)
}

fn demand_window(rows: &[DemandRow], at: f64) -> Result<BTreeMap<String, DemandRow>, StageError> {
    let mut demand = BTreeMap::new();
    for row in rows {
        let key = instance_key(&row.instance);
        if key.is_empty() {
            return Err(StageError::EmptyDemandInstance);
        }
        if !row.at.is_finite() {
            return Err(StageError::InvalidDemand(key));
        }
        if !in_window(row.at, at, DEMAND_HORIZON_S) {
            continue;
        }
        let kept = DemandRow {
            at: zero(row.at),
            instance: key.clone(),
            ..row.clone()
        };
        if demand.insert(key.clone(), kept).is_some() {
            return Err(StageError::DuplicateDemand(key));
        }
    }
    Ok(demand)
}

fn pool_stages(
    inputs: &[Pool],
    quota: &[QuotaEvent],
    at: f64,
    gaps: &mut Vec<Gap>,
) -> Result<Vec<PoolStage>, StageError> {
    let mut names = BTreeSet::new();
    let mut pools = Vec::new();
    for pool in inputs {
        if pool.name.is_empty() {
            return Err(StageError::EmptyPoolName);
        }
        if !names.insert(pool.name.as_str()) {
            return Err(StageError::DuplicatePool(pool.name.clone()));
        }
        let valid = |q: Option<f64>| q.is_none_or(|v| v.is_finite() && v >= 0.0);
        if !valid(pool.capacity) || !valid(pool.usage) {
            return Err(StageError::InvalidPoolQuantity(pool.name.clone()));
        }
        let measure = match (pool.capacity, pool.usage) {
            (Some(capacity), Some(usage)) => Measure::Measured {
                capacity: zero(capacity),
                usage: zero(usage),
                free: zero((capacity - usage).max(0.0)),
                draining: usage > capacity,
            },
            _ => {
                gaps.push(Gap::CapacityUnknown(pool.name.clone()));
                Measure::Unknown
            }
        };
        let profiles: BTreeSet<&str> = pool.profiles.iter().map(String::as_str).collect();
        let recent: Vec<&QuotaEvent> = quota
            .iter()
            .filter(|e| {
                e.at >= at - PRESSURE_S
                    && e.profile.as_deref().is_some_and(|p| profiles.contains(p))
            })
            .collect();
        let named = |kind: QuotaKind| -> Vec<String> {
            recent
                .iter()
                .filter(|e| e.kind == kind)
                .filter_map(|e| e.profile.clone())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect()
        };
        pools.push(PoolStage {
            name: pool.name.clone(),
            profiles: profiles.iter().map(|p| p.to_string()).collect(),
            measure,
            rotation_requests: recent
                .iter()
                .filter(|e| e.kind == QuotaKind::RotationRequest)
                .count() as u64,
            closed: named(QuotaKind::Closed),
            opened: named(QuotaKind::Opened),
        });
    }
    pools.sort_by(|a, b| a.name.cmp(&b.name));
    if pools.is_empty() {
        gaps.push(Gap::NoPools);
    }
    Ok(pools)
}

fn count_quota(quota: &[QuotaEvent]) -> QuotaCounts {
    let mut counts = QuotaCounts::default();
    for e in quota {
        match e.kind {
            QuotaKind::Choose => {
                counts.choices += 1;
                if e.profile.is_none() {
                    counts.waits += 1;
                }
            }
            QuotaKind::ChooseWait => counts.waits += 1,
            QuotaKind::RotationRequest => counts.rotation_requests += 1,
            QuotaKind::Opened => counts.opened += 1,
            QuotaKind::Closed => counts.closed += 1,
        }
    }
    counts
}

fn count_rotations(rotation: &[RotationEvent], at: f64) -> RotationCounts {
    let mut counts = RotationCounts::default();
    for e in rotation {
        if e.kind == RotationKind::RotationHeld {
            // The summary keys an absent subject as "?"; the canonical text and
            // every receipt carry this key. `Snapshot::hold_identities` keeps
            // absent and named subjects apart.
            let subject = e.subject.clone().unwrap_or_else(|| "?".into());
            let hold = counts.holds.entry(subject).or_insert(Hold {
                n: 0,
                first: e.at,
                last: e.at,
            });
            hold.n += 1;
            hold.first = hold.first.min(e.at);
            hold.last = hold.last.max(e.at);
        }
        if e.at < at - ROTATION_SUMMARY_S {
            continue;
        }
        match e.kind {
            RotationKind::Rotate => counts.done += 1,
            RotationKind::RotateRefused | RotationKind::RotateFailed => {
                counts.refused_or_failed += 1
            }
            RotationKind::RotationCommitted => counts.committed += 1,
            RotationKind::SafetyNetCatch => counts.safety_net += 1,
            RotationKind::RotationHeld => {}
        }
    }
    counts
}

/// Produce the stage for one pass from inputs read under one pass lock.
pub fn produce(input: &Input) -> Result<Snapshot, StageError> {
    let at = input.at;
    let SourceWindows {
        coverage,
        versions,
        mut gaps,
    } = source_windows(input)?;
    let quota = quota_window(&input.quota, at)?;
    let rotation = rotation_window(&input.rotation, at)?;
    let demand = demand_window(&input.demand, at)?;
    let pools = pool_stages(&input.pools, &quota, at, &mut gaps)?;
    let dropped = (input.quota.len() - quota.len())
        + (input.rotation.len() - rotation.len())
        + (input.demand.len() - demand.len());

    gaps.sort();
    Ok(Snapshot {
        at: zero(at),
        coverage,
        versions,
        quota_counts: count_quota(&quota),
        rotation_counts: count_rotations(&rotation, at),
        quota,
        rotation,
        demand,
        pools,
        dropped: dropped as u64,
        gaps,
    })
}

impl Snapshot {
    pub fn is_complete(&self) -> bool {
        self.gaps.is_empty()
    }

    /// The stage itself when it is complete; otherwise every gap, in order.
    pub fn require_complete(&self) -> Result<&Snapshot, Refusal> {
        if self.is_complete() {
            Ok(self)
        } else {
            Err(Refusal(self.gaps.clone()))
        }
    }

    /// Rotation holds across the whole retained rotation window, with
    /// unattributed holds kept apart from each exact subject name.
    ///
    /// The view is read from the retained rotation rows each time it is asked
    /// for. It is not part of [`Snapshot::canonical`], [`Snapshot::digest`] or
    /// any receipt, and it leaves the [`RotationCounts::holds`] summary as it is.
    pub fn hold_identities(&self) -> HoldIdentities {
        let mut identities = HoldIdentities::default();
        for e in &self.rotation {
            if e.kind != RotationKind::RotationHeld {
                continue;
            }
            let start = Hold {
                n: 0,
                first: e.at,
                last: e.at,
            };
            let hold = match &e.subject {
                None => identities.unattributed.get_or_insert(start),
                Some(name) => identities.named.entry(name.clone()).or_insert(start),
            };
            hold.n += 1;
            hold.first = hold.first.min(e.at);
            hold.last = hold.last.max(e.at);
        }
        identities
    }

    /// Deterministic JSON text of the stage. Equal `Snapshot` values render
    /// equal text regardless of input arrival order, for `Snapshot`-vs-`Snapshot`
    /// parity (`stage::parity`). Comparing against a live producer whose `free`
    /// and `draining` fields are target-relative (rather than capacity-relative)
    /// requires a host-supplied projection into `Snapshot`.
    pub fn canonical(&self) -> String {
        self.canonical_with_weekly(None)
    }

    pub(crate) fn canonical_with_weekly(&self, weekly: Option<&str>) -> String {
        let mut w = Writer::default();
        self.write_canonical(&mut w, weekly);
        w.out
    }

    pub(crate) fn canonical_len_with_weekly(&self, weekly_bytes: Option<usize>) -> usize {
        // The raw weekly fragment is inserted verbatim. Count its key and
        // separators in this traversal and its payload exactly once.
        Writer::measure(|w| self.write_canonical(w, weekly_bytes.map(|_| "")))
            + weekly_bytes.unwrap_or_default()
    }

    fn write_canonical(&self, w: &mut Writer, weekly: Option<&str>) {
        w.open('{');
        w.key("at");
        w.num(self.at);
        w.key("complete");
        w.raw(if self.is_complete() { "true" } else { "false" });
        w.key("coverage");
        w.open('{');
        for (source, state) in &self.coverage {
            w.key(source.name());
            w.str(state.name());
        }
        w.close('}');
        w.key("versions");
        w.open('{');
        for (source, version) in &self.versions {
            w.key(source.name());
            w.int(*version);
        }
        w.close('}');
        w.key("gaps");
        w.open('[');
        for gap in &self.gaps {
            w.item();
            w.quoted_display(gap);
        }
        w.close(']');
        w.key("quota");
        w.open('[');
        for e in &self.quota {
            w.item();
            w.open('{');
            w.key("at");
            w.num(e.at);
            w.key("event");
            w.str(e.kind.name());
            w.key("profile");
            w.opt_str(e.profile.as_deref());
            w.close('}');
        }
        w.close(']');
        w.key("rotation");
        w.open('[');
        for e in &self.rotation {
            w.item();
            w.open('{');
            w.key("at");
            w.num(e.at);
            w.key("kind");
            w.str(e.kind.name());
            w.key("subject");
            w.opt_str(e.subject.as_deref());
            w.close('}');
        }
        w.close(']');
        w.key("demand");
        w.open('{');
        for (key, row) in &self.demand {
            w.key(key);
            w.open('{');
            w.key("at");
            w.num(row.at);
            w.key("running");
            w.int(row.running);
            w.key("could_use");
            w.int(row.could_use);
            w.key("waiting");
            w.raw(if row.waiting { "true" } else { "false" });
            w.key("max_acting");
            match row.max_acting {
                Some(n) => w.int(n),
                None => w.raw("null"),
            }
            w.close('}');
        }
        w.close('}');
        w.key("pools");
        w.open('{');
        for pool in &self.pools {
            w.key(&pool.name);
            w.open('{');
            w.key("profiles");
            w.strs(&pool.profiles);
            match pool.measure {
                Measure::Measured {
                    capacity,
                    usage,
                    free,
                    draining,
                } => {
                    w.key("capacity_status");
                    w.str("measured");
                    w.key("capacity");
                    w.num(capacity);
                    w.key("in_use");
                    w.num(usage);
                    w.key("free");
                    w.num(free);
                    w.key("draining");
                    w.raw(if draining { "true" } else { "false" });
                }
                Measure::Unknown => {
                    w.key("capacity_status");
                    w.str("unknown");
                }
            }
            w.key("rotation_requests");
            w.int(pool.rotation_requests);
            w.key("closed");
            w.strs(&pool.closed);
            w.key("opened");
            w.strs(&pool.opened);
            w.close('}');
        }
        w.close('}');
        let q = self.quota_counts;
        w.key("waits");
        w.open('{');
        for (name, n) in [
            ("choices", q.choices),
            ("waits", q.waits),
            ("rotation_requests", q.rotation_requests),
            ("opened", q.opened),
            ("closed", q.closed),
        ] {
            w.key(name);
            w.int(n);
        }
        w.close('}');
        let r = &self.rotation_counts;
        w.key("rotations");
        w.open('{');
        for (name, n) in [
            ("done", r.done),
            ("refused_or_failed", r.refused_or_failed),
            ("committed", r.committed),
            ("safety_net", r.safety_net),
        ] {
            w.key(name);
            w.int(n);
        }
        w.key("holds");
        w.open('{');
        for (subject, hold) in &r.holds {
            w.key(subject);
            w.open('{');
            w.key("n");
            w.int(hold.n);
            w.key("first");
            w.num(hold.first);
            w.key("last");
            w.num(hold.last);
            w.close('}');
        }
        w.close('}');
        w.close('}');
        w.key("dropped");
        w.int(self.dropped);
        if let Some(evidence) = weekly {
            w.key("weekly_pacing");
            w.raw(evidence);
        }
        w.close('}');
    }

    /// FNV-1a 64-bit digest of [`Snapshot::canonical`], for cheap parity checks.
    pub fn digest(&self) -> u64 {
        self.canonical()
            .bytes()
            .fold(0xcbf2_9ce4_8422_2325, |h, b| {
                (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3)
            })
    }
}

/// Whether two stages carry the same content.
pub fn parity(a: &Snapshot, b: &Snapshot) -> bool {
    a.canonical() == b.canonical()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn covered(source: Source, at: f64) -> Attestation {
        Attestation {
            complete: true,
            since: at - source.horizon(),
            until: at,
            version: 7,
        }
    }

    #[test]
    fn coverage_boundaries_are_inclusive() {
        let at = 10_000.0;
        let a = covered(Source::Quota, at);
        assert_eq!(coverage(Source::Quota, Some(a), at), Coverage::Covered);
        let edge = Attestation {
            until: at - FRESHNESS_S,
            ..a
        };
        assert_eq!(coverage(Source::Quota, Some(edge), at), Coverage::Covered);
        let stale = Attestation {
            until: at - FRESHNESS_S - 0.001,
            ..a
        };
        assert_eq!(coverage(Source::Quota, Some(stale), at), Coverage::Stale);
        let ahead = Attestation {
            until: at + 0.001,
            ..a
        };
        assert_eq!(coverage(Source::Quota, Some(ahead), at), Coverage::Ahead);
        let short = Attestation {
            since: a.since + 0.001,
            ..a
        };
        assert_eq!(coverage(Source::Quota, Some(short), at), Coverage::Short);
        let incomplete = Attestation {
            complete: false,
            ..a
        };
        assert_eq!(
            coverage(Source::Quota, Some(incomplete), at),
            Coverage::Incomplete
        );
        assert_eq!(coverage(Source::Quota, None, at), Coverage::Absent);
    }

    #[test]
    fn kinds_round_trip_and_refuse_unknown_events() {
        for kind in [
            QuotaKind::Choose,
            QuotaKind::ChooseWait,
            QuotaKind::RotationRequest,
            QuotaKind::Opened,
            QuotaKind::Closed,
        ] {
            assert_eq!(QuotaKind::parse(kind.name()), Some(kind));
        }
        for kind in [
            RotationKind::Rotate,
            RotationKind::RotateRefused,
            RotationKind::RotateFailed,
            RotationKind::RotationCommitted,
            RotationKind::RotationHeld,
            RotationKind::SafetyNetCatch,
        ] {
            assert_eq!(RotationKind::parse(kind.name()), Some(kind));
        }
        assert_eq!(QuotaKind::parse("legacy"), None);
        assert_eq!(RotationKind::parse(""), None);
    }

    #[test]
    fn instance_keys_normalize_separators_and_case() {
        assert_eq!(instance_key(r"Site\Aa"), "site/aa");
    }

    #[test]
    fn measured_stage_length_matches_canonical_bytes_without_copying_payloads() {
        let name = "\u{e9}\"\\\n\u{1}\u{7f}\u{1f600}";
        let mut s = Snapshot {
            at: -0.0,
            coverage: BTreeMap::from([
                (Source::Quota, Coverage::Covered),
                (Source::Rotation, Coverage::Stale),
            ]),
            versions: BTreeMap::from([(Source::Quota, 7), (Source::Demand, u64::MAX)]),
            quota: vec![
                QuotaEvent {
                    at: 1.5,
                    kind: QuotaKind::Choose,
                    profile: Some(name.into()),
                },
                QuotaEvent {
                    at: 2.0,
                    kind: QuotaKind::ChooseWait,
                    profile: None,
                },
            ],
            rotation: vec![RotationEvent {
                at: 3.25,
                kind: RotationKind::RotationHeld,
                subject: None,
            }],
            demand: BTreeMap::from([(
                name.into(),
                DemandRow {
                    at: 4.0,
                    instance: name.into(),
                    running: 1,
                    could_use: 2,
                    waiting: true,
                    max_acting: None,
                },
            )]),
            pools: vec![
                PoolStage {
                    name: name.into(),
                    profiles: vec![name.into(), String::new()],
                    measure: Measure::Measured {
                        capacity: 8.0,
                        usage: 2.5,
                        free: 5.5,
                        draining: false,
                    },
                    rotation_requests: 3,
                    closed: vec![name.into()],
                    opened: Vec::new(),
                },
                PoolStage {
                    name: "\t".into(),
                    profiles: Vec::new(),
                    measure: Measure::Unknown,
                    rotation_requests: 0,
                    closed: Vec::new(),
                    opened: Vec::new(),
                },
            ],
            quota_counts: QuotaCounts {
                choices: 1,
                waits: 1,
                ..QuotaCounts::default()
            },
            rotation_counts: RotationCounts {
                holds: BTreeMap::from([(
                    name.into(),
                    Hold {
                        n: 1,
                        first: 3.25,
                        last: 3.25,
                    },
                )]),
                ..RotationCounts::default()
            },
            dropped: 5,
            gaps: vec![
                Gap::Source(Source::Rotation, Coverage::Stale),
                Gap::CapacityUnknown(name.into()),
            ],
        };
        let weekly = "{\"profile\":\"\u{e9}\\\"\\u0001\",\"override_active\":true}";
        for complete in [false, true] {
            if complete {
                s.gaps.clear();
                let row = s.demand.get_mut(name).unwrap();
                row.running = 0;
                row.could_use = 10;
                row.max_acting = Some(u64::MAX);
            }
            for evidence in [None, Some(weekly)] {
                let text = s.canonical_with_weekly(evidence);
                assert_eq!(s.is_complete(), complete);
                if complete {
                    assert!(text.contains(
                        r#""running":0,"could_use":10,"waiting":true,"max_acting":18446744073709551615"#
                    ));
                }
                assert_eq!(
                    s.canonical_len_with_weekly(evidence.map(str::len)),
                    text.len(),
                    "{text}"
                );
                let n = Writer::measure(|w| {
                    s.write_canonical(w, evidence);
                    assert_eq!(w.out.capacity(), 0);
                });
                assert_eq!(n, text.len(), "{text}");
            }
        }
    }

    // Zero, both sides of every power of ten, the exact JSON integer edge and
    // the unsigned maxima: every decimal width a stage counter can take.
    fn decimal_edges() -> Vec<u64> {
        let mut edges = vec![0, u64::from(u32::MAX), 1 << 53, u64::MAX - 1, u64::MAX];
        let mut power = Some(1_u64);
        while let Some(p) = power {
            edges.extend([p - 1, p, p + 1]);
            power = p.checked_mul(10);
        }
        edges.sort_unstable();
        edges.dedup();
        edges
    }

    /// A complete stage carrying `n` in its twenty unsigned fields, in
    /// canonical order: three versions, two demand rows (the second without
    /// `max_acting`), pool rotation requests, five quota counts, four rotation
    /// counts, one hold and the dropped rows.
    fn integer_stage(n: [u64; 20]) -> Snapshot {
        Snapshot {
            at: 0.0,
            coverage: BTreeMap::from(Source::ALL.map(|s| (s, Coverage::Covered))),
            versions: BTreeMap::from([
                (Source::Quota, n[0]),
                (Source::Rotation, n[1]),
                (Source::Demand, n[2]),
            ]),
            quota: Vec::new(),
            rotation: Vec::new(),
            demand: BTreeMap::from([
                (
                    "a".into(),
                    DemandRow {
                        at: 1.5,
                        instance: "a".into(),
                        running: n[3],
                        could_use: n[4],
                        waiting: false,
                        max_acting: Some(n[5]),
                    },
                ),
                (
                    "b".into(),
                    DemandRow {
                        at: 2.0,
                        instance: "b".into(),
                        running: n[6],
                        could_use: n[7],
                        waiting: true,
                        max_acting: None,
                    },
                ),
            ]),
            pools: vec![PoolStage {
                name: "p".into(),
                profiles: vec!["q".into()],
                measure: Measure::Measured {
                    capacity: 8.0,
                    usage: 2.5,
                    free: 5.5,
                    draining: false,
                },
                rotation_requests: n[8],
                closed: Vec::new(),
                opened: vec!["q".into()],
            }],
            quota_counts: QuotaCounts {
                choices: n[9],
                waits: n[10],
                rotation_requests: n[11],
                opened: n[12],
                closed: n[13],
            },
            rotation_counts: RotationCounts {
                done: n[14],
                refused_or_failed: n[15],
                committed: n[16],
                safety_net: n[17],
                holds: BTreeMap::from([(
                    "s".into(),
                    Hold {
                        n: n[18],
                        first: 3.0,
                        last: 4.25,
                    },
                )]),
            },
            dropped: n[19],
            gaps: Vec::new(),
        }
    }

    // The text `integer_stage` had when every unsigned field was written as a
    // decimal string, with `%` where each of the twenty values goes.
    const INTEGER_STAGE: &str = concat!(
        r#"{"at":0,"complete":true,"#,
        r#""coverage":{"quota":"covered","rotation":"covered","demand":"covered"},"#,
        r#""versions":{"quota":%,"rotation":%,"demand":%},"#,
        r#""gaps":[],"quota":[],"rotation":[],"#,
        r#""demand":{"a":{"at":1.5,"running":%,"could_use":%,"waiting":false,"max_acting":%},"#,
        r#""b":{"at":2,"running":%,"could_use":%,"waiting":true,"max_acting":null}},"#,
        r#""pools":{"p":{"profiles":["q"],"capacity_status":"measured","capacity":8,"#,
        r#""in_use":2.5,"free":5.5,"draining":false,"#,
        r#""rotation_requests":%,"closed":[],"opened":["q"]}},"#,
        r#""waits":{"choices":%,"waits":%,"rotation_requests":%,"opened":%,"closed":%},"#,
        r#""rotations":{"done":%,"refused_or_failed":%,"committed":%,"safety_net":%,"#,
        r#""holds":{"s":{"n":%,"first":3,"last":4.25}}},"#,
        r#""dropped":%"#,
    );

    fn original_integer_text(n: [u64; 20], weekly: Option<&str>) -> String {
        assert_eq!(INTEGER_STAGE.matches('%').count(), n.len());
        let mut pieces = INTEGER_STAGE.split('%');
        let mut text = String::from(pieces.next().unwrap());
        for (value, piece) in n.iter().zip(pieces) {
            text.push_str(&value.to_string());
            text.push_str(piece);
        }
        if let Some(evidence) = weekly {
            text.push_str(r#","weekly_pacing":"#);
            text.push_str(evidence);
        }
        text.push('}');
        text
    }

    #[test]
    fn unsigned_stage_fields_keep_original_bytes_lengths_and_digests() {
        let edges = decimal_edges();
        assert_eq!(edges.len(), 64);
        let weekly = r#"{"profile":"q","override_active":false}"#;
        for round in 0..edges.len() {
            // Every field takes every edge, and no two fields share a value in
            // one round, so a misplaced or same-width altered value shows.
            let n: [u64; 20] = std::array::from_fn(|i| edges[(round + i) % edges.len()]);
            let s = integer_stage(n);
            assert!(s.is_complete());
            for evidence in [None, Some(weekly)] {
                let original = original_integer_text(n, evidence);
                assert_eq!(s.canonical_with_weekly(evidence), original);
                // Sizing alone, as admission measures it, without rendering.
                assert_eq!(
                    s.canonical_len_with_weekly(evidence.map(str::len)),
                    original.len(),
                    "{original}"
                );
                assert_eq!(
                    Writer::measure(|w| s.write_canonical(w, evidence)),
                    original.len(),
                    "{original}"
                );
            }
            let original = original_integer_text(n, None);
            assert_eq!(s.canonical(), original);
            let digest = original.bytes().fold(0xcbf2_9ce4_8422_2325, |h, b| {
                (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3)
            });
            assert_eq!(s.digest(), digest);
        }
    }

    // Raw decimal fragments produce identical bytes but bypass integer sizing.
    // Observe the ordered values on both paths, including the optional cap.
    #[test]
    fn canonical_writer_uses_integer_path_for_all_unsigned_fields() {
        let edges = decimal_edges();
        for round in 0..edges.len() {
            let values = std::array::from_fn(|i| edges[(round + i) % edges.len()]);
            let stage = integer_stage(values);
            let check = |w: &mut Writer, weekly: Option<&str>| {
                w.integer_trace = Some(Vec::new());
                stage.write_canonical(w, weekly);
                assert_eq!(w.integer_trace.as_deref(), Some(values.as_slice()));
            };
            for weekly in [None, Some(r#"{"override_active":false}"#)] {
                check(&mut Writer::default(), weekly);
                Writer::measure(|w| check(w, weekly));
                if weekly.is_some() {
                    // Cache admission counts the payload separately.
                    Writer::measure(|w| check(w, Some("")));
                }
            }
        }
    }

    #[test]
    fn preview_gaps_preserve_diagnostics_and_json_escaping() {
        let mut stage = integer_stage([0; 20]);
        let pool = "a\"\\\n\r\t\u{1}\u{1f}\u{e9}\u{1f600}";
        stage.gaps = vec![
            Gap::Source(Source::Demand, Coverage::Short),
            Gap::NoPools,
            Gap::CapacityUnknown(pool.into()),
        ];
        let expected = [
            "demand coverage is short".to_owned(),
            "no inference pool was measured".to_owned(),
            format!("inference pool {pool} capacity is unknown"),
        ];
        for (gap, text) in stage.gaps.iter().zip(expected) {
            assert_eq!(gap.to_string(), text);
        }
        // Pin the wire bytes independently of the writer under test.
        let expected_json = concat!(
            r#""gaps":["demand coverage is short","no inference pool was measured","#,
            r#""inference pool a\"\\\n\r\t\u0001\u001f"#,
            "\u{e9}\u{1f600}",
            r#" capacity is unknown"],"quota":"#,
        );
        let canonical = stage.canonical();
        assert!(canonical.contains(expected_json), "{canonical}");
        assert_eq!(stage.canonical_len_with_weekly(None), canonical.len());
    }
}
