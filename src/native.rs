//! Pure binding of operating quota caller snapshots and Slots stage transitions
//! to native Membus v2 record contracts.
//!
//! The host reads Membus v2 records under its own pass lock and hands their exact
//! namespace, key, value bytes and committed version to this module. Nothing here
//! opens a store, bus, file, process or clock, and no tenant, provider or account
//! is named: namespaces, the stage owner and every profile or instance are opaque
//! caller strings.
//!
//! * [`bind`] decodes the source owners' `native-source-window/v1` coverage
//!   records and their `event/` and `demand/` rows into a [`stage::Input`]. Every
//!   record must sit at the exact key its declared owner publishes; a foreign,
//!   duplicated, re-keyed, malformed or miscounted record refuses the whole bind.
//! * [`caller_snapshot`] binds the quota owner's published `state/<profile>`
//!   projections (fenced by `coverage/quota-state`) to one pass clock.
//! * [`plan`] turns a complete stage and caller snapshot into one guarded Membus
//!   v2 transaction that advances the single stage receipt owned by the declared
//!   owner, and [`confirm`] checks the committed versions and exact readback.
//!
//! Every refusal is fail-closed: an absent, incomplete, stale or mismatched source
//! never certifies an empty window or a closed profile.

use crate::deadline::{Clock, WeeklySnapshot};
use crate::json::{self, Value, Writer};
use crate::sha256;
use crate::stage::{
    self, Attestation, Attestations, DemandRow, Input, Pool, QuotaEvent, QuotaKind, Refusal,
    RotationEvent, RotationKind, Snapshot, Source, StageError,
};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

/// Protocol of every source owner's coverage record.
pub const SOURCE_WINDOW_PROTOCOL: &str = "native-source-window/v1";
/// Protocol of the stage receipt this module publishes.
pub const STAGE_PROTOCOL: &str = "native-slots-stage/v1";
/// Source name the quota owner uses for its confirmed state projections.
pub const QUOTA_STATE_SOURCE: &str = "quota-state";
/// Key of the quota owner's state coverage record.
pub const QUOTA_STATE_COVERAGE_KEY: &str = "coverage/quota-state";
/// Single key holding the current stage receipt in the stage namespace.
pub const RECEIPT_KEY: &str = "stage/receipt";
/// Maximum age, in seconds, of the quota owner's confirmed state at a pass.
pub const CALLER_FRESHNESS_S: f64 = 300.0;
/// Largest record value the binding decodes.
pub const MAX_RECORD_BYTES: usize = 1024 * 1024;
/// Most rows any one source may contribute to a bind.
pub const MAX_ROWS: usize = 4096;
/// Largest canonical stage text a receipt may embed.
pub const MAX_STAGE_BYTES: usize = 1024 * 1024;
/// Longest namespace Membus v2 publishers here accept.
pub const MAX_NAMESPACE_BYTES: usize = 1000;

/// One Membus v2 record exactly as the host read it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub namespace: String,
    pub key: String,
    pub value: Vec<u8>,
    /// Committed record version; Membus never commits version 0.
    pub version: u64,
}

impl Record {
    pub fn new(namespace: &str, key: &str, value: impl Into<Vec<u8>>, version: u64) -> Self {
        Self {
            namespace: namespace.into(),
            key: key.into(),
            value: value.into(),
            version,
        }
    }
}

/// The caller's declared namespaces and the stage receipt owner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Binding {
    quota: String,
    rotation: String,
    demand: String,
    stage: String,
    owner: String,
}

impl Binding {
    /// Quota and rotation rows share the `event/` prefix, so they need distinct
    /// namespaces; the stage namespace must belong to no source owner.
    pub fn new(
        quota: &str,
        rotation: &str,
        demand: &str,
        stage: &str,
        owner: &str,
    ) -> Result<Self, BindError> {
        for ns in [quota, rotation, demand, stage] {
            if ns.is_empty() || ns.len() > MAX_NAMESPACE_BYTES || ns.chars().any(char::is_control) {
                return Err(BindError::InvalidBinding(
                    "namespace is empty, long or controlled",
                ));
            }
        }
        if quota == rotation {
            return Err(BindError::InvalidBinding(
                "quota and rotation events need distinct namespaces",
            ));
        }
        if [quota, rotation, demand].contains(&stage) {
            return Err(BindError::InvalidBinding(
                "stage namespace belongs to a source owner",
            ));
        }
        if owner.is_empty() || owner.len() > 256 || owner.chars().any(char::is_control) {
            return Err(BindError::InvalidBinding(
                "stage owner is empty, long or controlled",
            ));
        }
        Ok(Self {
            quota: quota.into(),
            rotation: rotation.into(),
            demand: demand.into(),
            stage: stage.into(),
            owner: owner.into(),
        })
    }

    pub fn namespace(&self, source: Source) -> &str {
        match source {
            Source::Quota => &self.quota,
            Source::Rotation => &self.rotation,
            Source::Demand => &self.demand,
        }
    }

    pub fn stage_namespace(&self) -> &str {
        &self.stage
    }

    pub fn owner(&self) -> &str {
        &self.owner
    }

    /// Exact key of a source owner's coverage record.
    pub fn coverage_key(source: Source) -> String {
        format!("coverage/{}", source.name())
    }

    /// Row prefix a source owner publishes under.
    pub fn row_prefix(source: Source) -> &'static str {
        match source {
            Source::Demand => "demand/",
            Source::Quota | Source::Rotation => "event/",
        }
    }

    /// The source owning a row key in a namespace, if the contract binds one.
    fn row_source(&self, record: &Record) -> Option<Source> {
        Source::ALL.into_iter().find(|s| {
            record.namespace == self.namespace(*s) && record.key.starts_with(Self::row_prefix(*s))
        })
    }

    fn coverage_source(&self, record: &Record) -> Option<Source> {
        Source::ALL.into_iter().find(|s| {
            record.namespace == self.namespace(*s) && record.key == Self::coverage_key(*s)
        })
    }
}

/// Records read for one pass under the caller's pass lock.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Acquisition {
    /// Pass clock, in epoch seconds.
    pub at: f64,
    /// Coverage records read before the rows; an absent owner is simply omitted.
    pub before: Vec<Record>,
    /// `event/` window scans of the quota and rotation owners and the full
    /// `demand/` prefix of the demand owner.
    pub rows: Vec<Record>,
    /// Coverage records read again after the rows.
    pub after: Vec<Record>,
    /// Inference pool measurements; these are not Membus records.
    pub pools: Vec<Pool>,
}

/// Records of the quota owner's confirmed state projections for one pass.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct CallerAcquisition {
    /// Pass clock, in epoch seconds; it must equal the stage's clock.
    pub at: f64,
    pub before: Option<Record>,
    /// The full `state/` prefix of the quota namespace.
    pub rows: Vec<Record>,
    pub after: Option<Record>,
}

/// Why records cannot bind to the native contract.
#[derive(Debug, Clone, PartialEq)]
pub enum BindError {
    InvalidBinding(&'static str),
    InvalidClock,
    /// A record outside every key the bound owners publish.
    Foreign {
        namespace: String,
        key: String,
    },
    DuplicateRecord {
        namespace: String,
        key: String,
    },
    ZeroVersion {
        namespace: String,
        key: String,
    },
    TooLarge {
        namespace: String,
        key: String,
    },
    TooManyRows(String),
    Malformed {
        key: String,
        reason: &'static str,
    },
    /// The coverage record does not carry the native source-window protocol.
    ProtocolMismatch {
        key: String,
    },
    /// The coverage record names a different source owner than its key.
    OwnerMismatch {
        key: String,
        found: String,
    },
    /// A row key differs from the key its owner derives from the row.
    KeyMismatch {
        key: String,
        reason: &'static str,
    },
    /// The owner attested a different number of resident rows than were read.
    RowCount {
        source: String,
        attested: u64,
        found: u64,
    },
    CallerAbsent,
    CallerIncomplete,
    CallerStale,
    CallerAhead,
    CallerMoved,
    CallerEmpty,
    Stage(StageError),
}

impl fmt::Display for BindError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidBinding(why) => write!(f, "invalid native binding: {why}"),
            Self::InvalidClock => write!(f, "pass clock is not a finite nonnegative time"),
            Self::Foreign { namespace, key } => {
                write!(f, "record {namespace}/{key} is outside the bound contract")
            }
            Self::DuplicateRecord { namespace, key } => {
                write!(f, "record {namespace}/{key} was read more than once")
            }
            Self::ZeroVersion { namespace, key } => {
                write!(f, "record {namespace}/{key} has no committed version")
            }
            Self::TooLarge { namespace, key } => {
                write!(f, "record {namespace}/{key} exceeds the record bound")
            }
            Self::TooManyRows(source) => write!(f, "{source} rows exceed the row bound"),
            Self::Malformed { key, reason } => write!(f, "record {key} is malformed: {reason}"),
            Self::ProtocolMismatch { key } => {
                write!(f, "coverage {key} is not {SOURCE_WINDOW_PROTOCOL}")
            }
            Self::OwnerMismatch { key, found } => {
                write!(f, "coverage {key} belongs to source {found:?}")
            }
            Self::KeyMismatch { key, reason } => write!(f, "row {key} is misplaced: {reason}"),
            Self::RowCount {
                source,
                attested,
                found,
            } => write!(f, "{source} attests {attested} rows but {found} were read"),
            Self::CallerAbsent => write!(f, "quota caller state has no coverage"),
            Self::CallerIncomplete => write!(f, "quota caller state coverage is incomplete"),
            Self::CallerStale => write!(f, "quota caller state is stale"),
            Self::CallerAhead => write!(f, "quota caller state is ahead of the pass clock"),
            Self::CallerMoved => write!(f, "quota caller state moved during acquisition"),
            Self::CallerEmpty => write!(f, "quota caller state names no profile"),
            Self::Stage(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for BindError {}

impl From<StageError> for BindError {
    fn from(e: StageError) -> Self {
        Self::Stage(e)
    }
}

fn check_record(record: &Record) -> Result<(), BindError> {
    let place = || (record.namespace.clone(), record.key.clone());
    if record.version == 0 {
        let (namespace, key) = place();
        return Err(BindError::ZeroVersion { namespace, key });
    }
    if record.value.len() > MAX_RECORD_BYTES {
        let (namespace, key) = place();
        return Err(BindError::TooLarge { namespace, key });
    }
    Ok(())
}

pub(crate) fn decode(record: &Record) -> Result<Value, BindError> {
    check_record(record)?;
    let value = json::parse(&record.value).map_err(|reason| BindError::Malformed {
        key: record.key.clone(),
        reason,
    })?;
    if value.obj().is_none() {
        return Err(BindError::Malformed {
            key: record.key.clone(),
            reason: "record is not an object",
        });
    }
    Ok(value)
}

pub(crate) fn malformed(record: &Record, reason: &'static str) -> BindError {
    BindError::Malformed {
        key: record.key.clone(),
        reason,
    }
}

/// A decoded `native-source-window/v1` coverage record.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Window {
    attestation: Attestation,
    rows: u64,
}

/// Decode coverage for the expected source, retaining the committed version.
/// The caller supplies the record read from that source's coverage key.
pub fn decode_source_window(record: &Record, source: &str) -> Result<Attestation, BindError> {
    window(record, source).map(|window| window.attestation)
}

fn window(record: &Record, source: &str) -> Result<Window, BindError> {
    let value = decode(record)?;
    if value.get("protocol").str() != Some(SOURCE_WINDOW_PROTOCOL) {
        return Err(BindError::ProtocolMismatch {
            key: record.key.clone(),
        });
    }
    match value.get("source").str() {
        Some(found) if found == source => {}
        found => {
            return Err(BindError::OwnerMismatch {
                key: record.key.clone(),
                found: found.unwrap_or("").into(),
            });
        }
    }
    let complete = value
        .get("complete")
        .bool()
        .ok_or_else(|| malformed(record, "coverage completeness is not boolean"))?;
    let since = value
        .get("since")
        .num()
        .ok_or_else(|| malformed(record, "coverage since is not a number"))?;
    let until = value
        .get("until")
        .num()
        .ok_or_else(|| malformed(record, "coverage until is not a number"))?;
    if since > until {
        return Err(malformed(record, "coverage window is inverted"));
    }
    let rows = value
        .get("rows")
        .count()
        .ok_or_else(|| malformed(record, "coverage rows is not a count"))?;
    Ok(Window {
        attestation: Attestation {
            complete,
            since,
            until,
            version: record.version,
        },
        rows,
    })
}

/// Coverage records of one read, by source, refusing foreign or repeated ones.
fn coverage_read(
    binding: &Binding,
    records: &[Record],
) -> Result<BTreeMap<Source, (Window, Record)>, BindError> {
    let mut out = BTreeMap::new();
    for record in records {
        let Some(source) = binding.coverage_source(record) else {
            return Err(BindError::Foreign {
                namespace: record.namespace.clone(),
                key: record.key.clone(),
            });
        };
        let w = window(record, source.name())?;
        if out.insert(source, (w, record.clone())).is_some() {
            return Err(BindError::DuplicateRecord {
                namespace: record.namespace.clone(),
                key: record.key.clone(),
            });
        }
    }
    Ok(out)
}

/// Milliseconds key component the owners derive from an event time.
fn millis(at: f64) -> u64 {
    (at * 1000.0).floor() as u64
}

/// Key the demand owner publishes a normalized instance's row under.
pub fn demand_key(instance: &str) -> String {
    format!(
        "demand/{}",
        sha256::hex(stage::instance_key(instance).as_bytes())
    )
}

/// Key an event owner publishes a journal line under: the row's millisecond
/// time, the line's byte position in the journal and the line's SHA-256.
pub fn event_key(at: f64, position: u64, line: &[u8]) -> String {
    format!(
        "event/{:016}/{position:020}-{}",
        millis(at),
        sha256::hex(line)
    )
}

pub(crate) fn is_hex64(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// `event/{ms:016}/{position:020}-{sha256}` with `ms` derived from the row time.
fn check_event_key(record: &Record, at: f64) -> Result<(), BindError> {
    let mismatch = |reason| BindError::KeyMismatch {
        key: record.key.clone(),
        reason,
    };
    let rest = record
        .key
        .strip_prefix("event/")
        .ok_or_else(|| mismatch("not an event key"))?;
    let (ms, rest) = rest
        .split_once('/')
        .ok_or_else(|| mismatch("event key has no position"))?;
    let (position, digest) = rest
        .split_once('-')
        .ok_or_else(|| mismatch("event key has no row digest"))?;
    let digits = |s: &str, n: usize| s.len() == n && s.bytes().all(|b| b.is_ascii_digit());
    if !digits(ms, 16) || !digits(position, 20) || !is_hex64(digest) {
        return Err(mismatch("event key is not in canonical form"));
    }
    if ms.parse::<u64>().ok() != Some(millis(at)) {
        return Err(mismatch("event key time differs from the row time"));
    }
    Ok(())
}

fn time(record: &Record, value: &Value) -> Result<f64, BindError> {
    let at = value
        .get("at")
        .num()
        .ok_or_else(|| malformed(record, "row has no numeric time"))?;
    if at < 0.0 {
        return Err(malformed(record, "row time is negative"));
    }
    Ok(at)
}

fn opt_string(record: &Record, value: &Value, field: &str) -> Result<Option<String>, BindError> {
    match value.get(field) {
        Value::Null => Ok(None),
        Value::Str(s) => Ok(Some(s.clone())),
        _ => Err(malformed(record, "optional name is not a string")),
    }
}

fn flag(record: &Record, value: &Value, field: &str) -> Result<bool, BindError> {
    match value.get(field) {
        Value::Null => Ok(false),
        Value::Bool(b) => Ok(*b),
        _ => Err(malformed(record, "demand flag is not boolean")),
    }
}

fn quota_event(record: &Record) -> Result<QuotaEvent, BindError> {
    let value = decode(record)?;
    let at = time(record, &value)?;
    check_event_key(record, at)?;
    let kind = value
        .get("event")
        .str()
        .and_then(QuotaKind::parse)
        .ok_or_else(|| malformed(record, "quota row names no recognized event"))?;
    Ok(QuotaEvent {
        at,
        kind,
        profile: opt_string(record, &value, "profile")?,
    })
}

fn rotation_event(record: &Record) -> Result<RotationEvent, BindError> {
    let value = decode(record)?;
    let at = time(record, &value)?;
    check_event_key(record, at)?;
    let kind = value
        .get("event")
        .str()
        .and_then(RotationKind::parse)
        .ok_or_else(|| malformed(record, "rotation row names no recognized event"))?;
    // The rotation owner names the rotated holder as its pillar.
    Ok(RotationEvent {
        at,
        kind,
        subject: opt_string(record, &value, "pillar")?,
    })
}

fn demand_row(record: &Record) -> Result<DemandRow, BindError> {
    let value = decode(record)?;
    let at = time(record, &value)?;
    let instance = value
        .get("instance")
        .str()
        .ok_or_else(|| malformed(record, "demand row names no instance"))?;
    if instance.is_empty() || stage::instance_key(instance) != instance {
        return Err(BindError::KeyMismatch {
            key: record.key.clone(),
            reason: "demand instance is not normalized",
        });
    }
    if record.key != demand_key(instance) {
        return Err(BindError::KeyMismatch {
            key: record.key.clone(),
            reason: "demand key differs from the instance digest",
        });
    }
    let count = |field| {
        value
            .get(field)
            .count()
            .ok_or_else(|| malformed(record, "demand quantity is not a count"))
    };
    let max_acting = match value.get("max_acting") {
        Value::Null => None,
        v => Some(
            v.count()
                .ok_or_else(|| malformed(record, "demand limit is not a count"))?,
        ),
    };
    Ok(DemandRow {
        at,
        instance: instance.into(),
        running: count("running")?,
        could_use: count("could_use")?,
        waiting: flag(record, &value, "phase_waiting")? || flag(record, &value, "wake_pending")?,
        max_acting,
    })
}

/// Bind one pass's Membus v2 records to a stage [`Input`].
pub fn bind(binding: &Binding, acquisition: &Acquisition) -> Result<Input, BindError> {
    let at = acquisition.at;
    if !at.is_finite() || at < 0.0 {
        return Err(BindError::InvalidClock);
    }
    let before = coverage_read(binding, &acquisition.before)?;
    let after = coverage_read(binding, &acquisition.after)?;
    let mut attest = (Attestations::default(), Attestations::default());
    for source in Source::ALL {
        let (b, a) = (before.get(&source), after.get(&source));
        // A republication between the reads changes bytes or version.
        if b.map(|(_, r)| r) != a.map(|(_, r)| r) {
            return Err(StageError::CoverageMoved(source).into());
        }
        for (set, read) in [(&mut attest.0, b), (&mut attest.1, a)] {
            let attestation = read.map(|(w, _)| w.attestation);
            match source {
                Source::Quota => set.quota = attestation,
                Source::Rotation => set.rotation = attestation,
                Source::Demand => set.demand = attestation,
            }
        }
    }

    let mut seen = BTreeSet::new();
    let mut input = Input {
        at,
        before: attest.0,
        after: attest.1,
        pools: acquisition.pools.clone(),
        ..Input::default()
    };
    for record in &acquisition.rows {
        if !seen.insert((record.namespace.as_str(), record.key.as_str())) {
            return Err(BindError::DuplicateRecord {
                namespace: record.namespace.clone(),
                key: record.key.clone(),
            });
        }
        match binding.row_source(record) {
            Some(Source::Quota) => input.quota.push(quota_event(record)?),
            Some(Source::Rotation) => input.rotation.push(rotation_event(record)?),
            Some(Source::Demand) => input.demand.push(demand_row(record)?),
            None => {
                return Err(BindError::Foreign {
                    namespace: record.namespace.clone(),
                    key: record.key.clone(),
                });
            }
        }
    }
    for (source, n) in [
        (Source::Quota, input.quota.len()),
        (Source::Rotation, input.rotation.len()),
        (Source::Demand, input.demand.len()),
    ] {
        if n > MAX_ROWS {
            return Err(BindError::TooManyRows(source.name().into()));
        }
    }
    // The demand owner replaces its whole prefix with each window, so the
    // resident prefix must hold exactly the rows its coverage attests.
    if let Some((w, _)) = before.get(&Source::Demand) {
        let found = input.demand.len() as u64;
        if w.rows != found {
            return Err(BindError::RowCount {
                source: Source::Demand.name().into(),
                attested: w.rows,
                found,
            });
        }
    }
    Ok(input)
}

/// Bind and produce the stage for one pass.
pub fn produce(binding: &Binding, acquisition: &Acquisition) -> Result<Snapshot, BindError> {
    Ok(stage::produce(&bind(binding, acquisition)?)?)
}

/// One profile's confirmed state as the quota owner published it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CallerState {
    pub open: bool,
    pub version: u64,
}

/// The quota owner's confirmed profile states, bound to one pass clock.
#[derive(Debug, Clone, PartialEq)]
pub struct CallerSnapshot {
    /// Pass clock the snapshot was bound at.
    pub at: f64,
    /// Owner's sample clock (its coverage `until`).
    pub sampled: f64,
    /// Version of the owner's coverage record.
    pub version: u64,
    pub profiles: BTreeMap<String, CallerState>,
}

impl CallerSnapshot {
    pub fn open_profiles(&self) -> Vec<&str> {
        self.profiles
            .iter()
            .filter(|(_, s)| s.open)
            .map(|(p, _)| p.as_str())
            .collect()
    }

    /// Deterministic text of the snapshot.
    pub fn canonical(&self) -> String {
        let mut w = Writer::default();
        w.open('{');
        w.key("at");
        w.num(self.at);
        w.key("sampled");
        w.num(self.sampled);
        w.key("version");
        w.int(self.version);
        w.key("profiles");
        w.open('{');
        for (profile, state) in &self.profiles {
            w.key(profile);
            w.open('{');
            w.key("open");
            w.bool(state.open);
            w.key("version");
            w.int(state.version);
            w.close('}');
        }
        w.close('}');
        w.close('}');
        w.out
    }

    /// SHA-256 of [`CallerSnapshot::canonical`].
    pub fn digest(&self) -> String {
        sha256::hex(self.canonical().as_bytes())
    }
}

pub(crate) fn valid_profile(profile: &str) -> bool {
    !profile.is_empty()
        && profile.len() <= 128
        && profile
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Bind the quota owner's confirmed `state/<profile>` projections at a pass.
pub fn caller_snapshot(
    binding: &Binding,
    acquisition: &CallerAcquisition,
) -> Result<CallerSnapshot, BindError> {
    let at = acquisition.at;
    if !at.is_finite() || at < 0.0 {
        return Err(BindError::InvalidClock);
    }
    let ns = binding.namespace(Source::Quota);
    for record in acquisition.before.iter().chain(&acquisition.after) {
        if record.namespace != ns || record.key != QUOTA_STATE_COVERAGE_KEY {
            return Err(BindError::Foreign {
                namespace: record.namespace.clone(),
                key: record.key.clone(),
            });
        }
    }
    if acquisition.before != acquisition.after {
        return Err(BindError::CallerMoved);
    }
    let Some(record) = &acquisition.before else {
        return Err(BindError::CallerAbsent);
    };
    let w = window(record, QUOTA_STATE_SOURCE)?;
    if !w.attestation.complete {
        return Err(BindError::CallerIncomplete);
    }
    let sampled = w.attestation.until;
    if sampled > at {
        return Err(BindError::CallerAhead);
    }
    if at - sampled > CALLER_FRESHNESS_S {
        return Err(BindError::CallerStale);
    }
    let mut profiles = BTreeMap::new();
    for row in &acquisition.rows {
        let profile = (row.namespace == ns)
            .then(|| row.key.strip_prefix("state/"))
            .flatten()
            .ok_or_else(|| BindError::Foreign {
                namespace: row.namespace.clone(),
                key: row.key.clone(),
            })?;
        if !valid_profile(profile) {
            return Err(BindError::KeyMismatch {
                key: row.key.clone(),
                reason: "state key names no valid profile",
            });
        }
        let value = decode(row)?;
        if value.get("profile").str() != Some(profile) {
            return Err(BindError::KeyMismatch {
                key: row.key.clone(),
                reason: "state row names a different profile",
            });
        }
        let open = value
            .get("open")
            .bool()
            .ok_or_else(|| malformed(row, "state open status is not boolean"))?;
        let state = CallerState {
            open,
            version: row.version,
        };
        if profiles.insert(profile.to_string(), state).is_some() {
            return Err(BindError::DuplicateRecord {
                namespace: row.namespace.clone(),
                key: row.key.clone(),
            });
        }
        if profiles.len() > MAX_ROWS {
            return Err(BindError::TooManyRows(QUOTA_STATE_SOURCE.into()));
        }
    }
    if profiles.len() as u64 != w.rows {
        return Err(BindError::RowCount {
            source: QUOTA_STATE_SOURCE.into(),
            attested: w.rows,
            found: profiles.len() as u64,
        });
    }
    if profiles.is_empty() {
        return Err(BindError::CallerEmpty);
    }
    Ok(CallerSnapshot {
        at: json::zero(at),
        sampled: json::zero(sampled),
        version: record.version,
        profiles,
    })
}

/// The stage receipt: the single record that names who owns the current stage.
#[derive(Debug, Clone, PartialEq)]
pub struct Receipt {
    pub owner: String,
    pub at: f64,
    /// Version of the receipt this one replaces; `None` for the first stage.
    pub previous: Option<u64>,
    /// Source coverage versions the stage was bound at.
    pub sources: BTreeMap<Source, u64>,
    pub caller_version: u64,
    pub caller_digest: String,
    /// SHA-256 of the embedded canonical stage text.
    pub digest: String,
    pub stage: String,
}

impl Receipt {
    /// Deterministic record bytes of the receipt.
    pub fn canonical(&self) -> String {
        let mut w = Writer::default();
        w.open('{');
        w.key("protocol");
        w.str(STAGE_PROTOCOL);
        w.key("owner");
        w.str(&self.owner);
        w.key("at");
        w.num(self.at);
        w.key("previous");
        match self.previous {
            Some(v) => w.int(v),
            None => w.raw("null"),
        }
        w.key("sources");
        w.open('{');
        for (source, version) in &self.sources {
            w.key(source.name());
            w.int(*version);
        }
        w.close('}');
        w.key("caller");
        w.open('{');
        w.key("version");
        w.int(self.caller_version);
        w.key("digest");
        w.str(&self.caller_digest);
        w.close('}');
        w.key("digest");
        w.str(&self.digest);
        w.key("stage");
        w.str(&self.stage);
        w.close('}');
        w.out
    }

    /// Decode a resident receipt, refusing any other protocol or a stage whose
    /// bytes no longer match the recorded digest.
    pub fn parse(bytes: &[u8]) -> Result<Self, PublishError> {
        let bad = PublishError::MalformedReceipt;
        let value = json::parse(bytes).map_err(bad)?;
        if value.get("protocol").str() != Some(STAGE_PROTOCOL) {
            return Err(PublishError::ProtocolMismatch);
        }
        let text = |field: &str, why| value.get(field).str().map(str::to_string).ok_or(bad(why));
        let owner = text("owner", "receipt names no owner")?;
        let at = value
            .get("at")
            .num()
            .filter(|t| *t >= 0.0)
            .ok_or(bad("receipt has no pass clock"))?;
        let previous = match value.get("previous") {
            Value::Null if value.has("previous") => None,
            v => Some(
                v.count()
                    .filter(|n| *n > 0)
                    .ok_or(bad("receipt previous version is invalid"))?,
            ),
        };
        let mut sources = BTreeMap::new();
        for (name, version) in value
            .get("sources")
            .obj()
            .ok_or(bad("receipt has no source versions"))?
        {
            let source = Source::ALL
                .into_iter()
                .find(|s| s.name() == name)
                .ok_or(bad("receipt names an unknown source"))?;
            sources.insert(
                source,
                version
                    .count()
                    .filter(|n| *n > 0)
                    .ok_or(bad("receipt source version is invalid"))?,
            );
        }
        let caller = value.get("caller");
        let caller_version = caller
            .get("version")
            .count()
            .filter(|n| *n > 0)
            .ok_or(bad("receipt caller version is invalid"))?;
        let caller_digest = caller
            .get("digest")
            .str()
            .filter(|d| is_hex64(d))
            .ok_or(bad("receipt caller digest is invalid"))?
            .to_string();
        let digest = text("digest", "receipt has no stage digest")?;
        let stage = text("stage", "receipt has no stage")?;
        if sha256::hex(stage.as_bytes()) != digest {
            return Err(PublishError::DigestMismatch);
        }
        let receipt = Self {
            owner,
            at,
            previous,
            sources,
            caller_version,
            caller_digest,
            digest,
            stage,
        };
        if receipt.canonical().as_bytes() != bytes {
            return Err(bad("receipt is not in canonical form"));
        }
        Ok(receipt)
    }
}

/// Membus v2 compare-and-swap precondition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Expected {
    Absent,
    Version(u64),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Guard {
    pub namespace: String,
    pub key: String,
    pub expected: Expected,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Put {
    pub namespace: String,
    pub key: String,
    pub value: Vec<u8>,
}

/// A Membus v2 lease the host holds over the stage receipt for this pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeaseGuard {
    pub namespace: String,
    pub resource: String,
    pub holder: String,
    pub generation: u64,
    pub token: String,
}

/// How the planned publication advances the stage receipt.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Transition {
    /// No receipt was resident; the stage namespace must hold none.
    Initial,
    /// The owner's receipt at `version` for clock `from` is replaced.
    Advance { from: f64, version: u64 },
}

/// One guarded stage publication.
#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    pub transition: Transition,
    pub guards: Vec<Guard>,
    pub puts: Vec<Put>,
    pub receipt: Receipt,
}

/// Why a stage cannot be published or confirmed.
#[derive(Debug, Clone, PartialEq)]
pub enum PublishError {
    /// The stage is incomplete; a live pass refuses it with every gap.
    Refused(Refusal),
    /// The caller snapshot was bound at a different pass clock.
    CallerClock,
    PassReplaced,
    MissingCoverageVersion,
    WeeklyEvidence(&'static str),
    StageTooLarge,
    /// The supplied prior record is not the bound receipt key.
    ForeignRecord {
        namespace: String,
        key: String,
    },
    ZeroVersion,
    ProtocolMismatch,
    MalformedReceipt(&'static str),
    DigestMismatch,
    /// The resident receipt belongs to a different owner.
    ForeignOwner(String),
    /// The resident receipt is at or after this stage's clock.
    StaleOrRepeated {
        resident: f64,
        at: f64,
    },
    /// Committed versions do not match the planned mutations.
    CommitMismatch,
    /// The record read back after commit differs from the plan.
    ReadbackMismatch(String),
}

impl fmt::Display for PublishError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused(r) => write!(f, "{r}"),
            Self::CallerClock => write!(f, "caller snapshot is bound to another pass clock"),
            Self::PassReplaced => write!(f, "cached pass has been replaced"),
            Self::MissingCoverageVersion => write!(f, "pass has no committed coverage version"),
            Self::WeeklyEvidence(reason) => write!(f, "weekly pacing evidence: {reason}"),
            Self::StageTooLarge => write!(f, "stage exceeds the receipt bound"),
            Self::ForeignRecord { namespace, key } => {
                write!(f, "prior record {namespace}/{key} is not the stage receipt")
            }
            Self::ZeroVersion => write!(f, "prior receipt has no committed version"),
            Self::ProtocolMismatch => write!(f, "resident receipt is not {STAGE_PROTOCOL}"),
            Self::MalformedReceipt(why) => write!(f, "resident receipt is malformed: {why}"),
            Self::DigestMismatch => write!(f, "resident receipt stage differs from its digest"),
            Self::ForeignOwner(owner) => write!(f, "stage receipt is owned by {owner:?}"),
            Self::StaleOrRepeated { resident, at } => {
                write!(
                    f,
                    "stage at {at} does not advance resident stage at {resident}"
                )
            }
            Self::CommitMismatch => write!(f, "committed versions differ from the plan"),
            Self::ReadbackMismatch(key) => write!(f, "readback of {key} differs from the plan"),
        }
    }
}

impl std::error::Error for PublishError {}

/// Plan the guarded publication of a complete stage bound to a caller snapshot.
///
/// `prior` is the host's read of the stage receipt key (`None` when absent).
/// The same stage, caller snapshot and prior always yield identical bytes.
pub fn plan(
    binding: &Binding,
    stage: &Snapshot,
    caller: &CallerSnapshot,
    prior: Option<&Record>,
) -> Result<Plan, PublishError> {
    plan_pass(binding, stage, caller, prior, None)
}

/// Publish a stage whose host computed pool capacities with the supplied weekly
/// horizons. The producer supplies every contributing profile in the pool map.
/// The host checks time at use and submits the returned source guards together.
/// For a later publication clock, use [`crate::cache::CachedPass::plan`], which
/// retains the original source freshness and input revision fences.
pub fn plan_with_deadlines(
    binding: &Binding,
    stage: &Snapshot,
    caller: &CallerSnapshot,
    prior: Option<&Record>,
    weekly: &WeeklySnapshot,
    now: Clock,
) -> Result<Plan, PublishError> {
    if weekly.clock() != now {
        return Err(PublishError::CallerClock);
    }
    plan_pass(binding, stage, caller, prior, Some((weekly, now)))
}

pub(crate) fn plan_pass(
    binding: &Binding,
    stage: &Snapshot,
    caller: &CallerSnapshot,
    prior: Option<&Record>,
    weekly: Option<(&WeeklySnapshot, Clock)>,
) -> Result<Plan, PublishError> {
    stage.require_complete().map_err(PublishError::Refused)?;
    if caller.at != stage.at {
        return Err(PublishError::CallerClock);
    }
    let mut source_guards = Vec::new();
    let (text, caller_digest) = if let Some((weekly, now)) = weekly {
        if !weekly.matches_pass(binding, stage.at) || !weekly.valid_at(now) {
            return Err(PublishError::WeeklyEvidence(
                "wrong pass or expired projection",
            ));
        }
        let windows = weekly.windows();
        if stage
            .pools
            .iter()
            .flat_map(|p| &p.profiles)
            .any(|p| !windows.contains_key(p))
            || windows.keys().any(|p| !caller.profiles.contains_key(p))
        {
            return Err(PublishError::WeeklyEvidence("unbound profile"));
        }
        source_guards = coverage_guards(binding, stage, caller)?;
        source_guards.extend(weekly.guards());
        let evidence = weekly.canonical();
        (
            stage.canonical_with_weekly(Some(&evidence)),
            sha256::hex(format!("[{},{}]", caller.canonical(), evidence).as_bytes()),
        )
    } else {
        (stage.canonical(), caller.digest())
    };
    if text.len() > MAX_STAGE_BYTES {
        return Err(PublishError::StageTooLarge);
    }
    let ns = binding.stage_namespace();
    let transition = match prior {
        None => Transition::Initial,
        Some(record) => {
            if record.namespace != ns || record.key != RECEIPT_KEY {
                return Err(PublishError::ForeignRecord {
                    namespace: record.namespace.clone(),
                    key: record.key.clone(),
                });
            }
            if record.version == 0 {
                return Err(PublishError::ZeroVersion);
            }
            let resident = Receipt::parse(&record.value)?;
            if resident.owner != binding.owner() {
                return Err(PublishError::ForeignOwner(resident.owner));
            }
            if resident.at >= stage.at {
                return Err(PublishError::StaleOrRepeated {
                    resident: resident.at,
                    at: stage.at,
                });
            }
            Transition::Advance {
                from: resident.at,
                version: record.version,
            }
        }
    };
    let (previous, expected) = match transition {
        Transition::Initial => (None, Expected::Absent),
        Transition::Advance { version, .. } => (Some(version), Expected::Version(version)),
    };
    let receipt = Receipt {
        owner: binding.owner().into(),
        at: stage.at,
        previous,
        sources: stage.versions.clone(),
        caller_version: caller.version,
        caller_digest,
        digest: sha256::hex(text.as_bytes()),
        stage: text,
    };
    let mut guards = vec![Guard {
        namespace: ns.into(),
        key: RECEIPT_KEY.into(),
        expected,
    }];
    guards.extend(source_guards);
    Ok(Plan {
        transition,
        guards,
        puts: vec![Put {
            namespace: ns.into(),
            key: RECEIPT_KEY.into(),
            value: receipt.canonical().into_bytes(),
        }],
        receipt,
    })
}

pub(crate) fn coverage_guards(
    binding: &Binding,
    stage: &Snapshot,
    caller: &CallerSnapshot,
) -> Result<Vec<Guard>, PublishError> {
    let mut guards = Vec::new();
    for source in Source::ALL {
        let version = stage
            .versions
            .get(&source)
            .copied()
            .filter(|v| *v > 0)
            .ok_or(PublishError::MissingCoverageVersion)?;
        guards.push(Guard {
            namespace: binding.namespace(source).into(),
            key: Binding::coverage_key(source),
            expected: Expected::Version(version),
        });
    }
    if caller.version == 0 {
        return Err(PublishError::MissingCoverageVersion);
    }
    guards.push(Guard {
        namespace: binding.namespace(Source::Quota).into(),
        key: QUOTA_STATE_COVERAGE_KEY.into(),
        expected: Expected::Version(caller.version),
    });
    Ok(guards)
}

impl Plan {
    /// Exact Membus v2 `POST /v2/tx` body: flushed, version guarded and, when
    /// supplied, fenced by the host's lease over the stage receipt.
    pub fn transaction(&self, lease: Option<&LeaseGuard>) -> String {
        transaction(&self.guards, &self.puts, lease)
    }
}

/// Serde wire form of a flushed, guarded Membus v2 `POST /v2/tx` body.
pub(crate) fn transaction(guards: &[Guard], puts: &[Put], lease: Option<&LeaseGuard>) -> String {
    let mut w = Writer::default();
    w.open('{');
    w.key("ack");
    w.str("Flush");
    w.key("guards");
    w.open('[');
    for g in guards {
        w.item();
        w.open('{');
        w.key("namespace");
        w.str(&g.namespace);
        w.key("key");
        w.bytes(g.key.as_bytes());
        w.key("expected");
        match g.expected {
            Expected::Absent => w.str("Absent"),
            Expected::Version(v) => {
                w.open('{');
                w.key("Version");
                w.int(v);
                w.close('}');
            }
        }
        w.close('}');
    }
    w.close(']');
    w.key("lease_guards");
    w.open('[');
    if let Some(l) = lease {
        w.item();
        w.open('{');
        w.key("namespace");
        w.str(&l.namespace);
        w.key("resource");
        w.str(&l.resource);
        w.key("holder");
        w.str(&l.holder);
        w.key("generation");
        w.int(l.generation);
        w.key("token");
        w.str(&l.token);
        w.close('}');
    }
    w.close(']');
    w.key("mutations");
    w.open('[');
    for p in puts {
        w.item();
        w.open('{');
        w.key("mutation");
        w.open('{');
        w.key("namespace");
        w.str(&p.namespace);
        w.key("key");
        w.bytes(p.key.as_bytes());
        w.key("op");
        w.open('{');
        w.key("Put");
        w.open('{');
        w.key("value");
        w.bytes(&p.value);
        w.close('}');
        w.close('}');
        w.close('}');
        w.close('}');
    }
    w.close(']');
    w.close('}');
    w.out
}

/// Why committed versions or a readback do not match planned puts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CommitFault {
    Versions,
    Readback(String),
}

/// Check that every planned put committed at a fresh version above `replaced`
/// and reads back with exactly the planned bytes at that version.
pub(crate) fn check_commit(
    puts: &[Put],
    committed: &[u64],
    readback: &[Record],
    replaced: Option<u64>,
) -> Result<(), CommitFault> {
    if committed.len() != puts.len() || committed.contains(&0) {
        return Err(CommitFault::Versions);
    }
    if readback.len() != puts.len() {
        return Err(CommitFault::Readback("planned key set".into()));
    }
    for (put, version) in puts.iter().zip(committed) {
        let found = readback
            .iter()
            .find(|r| r.namespace == put.namespace && r.key == put.key);
        match found {
            Some(r) if r.value == put.value && r.version == *version => {}
            _ => return Err(CommitFault::Readback(put.key.clone())),
        }
    }
    if let Some(version) = replaced
        && committed.iter().any(|v| *v <= version)
    {
        return Err(CommitFault::Versions);
    }
    Ok(())
}

/// Confirm a committed plan from the commit's versions and the host's readback
/// of every planned key. Anything other than the exact planned bytes at the
/// committed versions refuses.
pub fn confirm(
    plan: &Plan,
    committed: &[u64],
    readback: &[Record],
) -> Result<Receipt, PublishError> {
    let replaced = match plan.transition {
        Transition::Initial => None,
        Transition::Advance { version, .. } => Some(version),
    };
    check_commit(&plan.puts, committed, readback, replaced).map_err(|fault| match fault {
        CommitFault::Versions => PublishError::CommitMismatch,
        CommitFault::Readback(key) => PublishError::ReadbackMismatch(key),
    })?;
    Ok(plan.receipt.clone())
}
