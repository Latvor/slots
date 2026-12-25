//! Pure accounting of submit-and-sleep agent-slot release against retained
//! compute grants, published as a guarded native bus v2 slot receipt.
//!
//! An agent that dispatches build or test work may carry its own agent unit
//! inside the dispatched job's resource vector. While it waits in the
//! foreground, that unit is occupied by the job. Once the job's outcome has a
//! durable consumer, the scheduler records a job-keyed custody row (the
//! handoff) and then releases the requester's share from the job's *current*
//! grant, identified by job key, grant generation and fence. The payload keeps
//! the rest of its original vector — its compute grant — and the freed agent
//! unit can admit another agent. The requester sleeps until its consumer wakes
//! it.
//!
//! The host reads the scheduler's capacity cut and its ticket, launch and
//! custody rows at one bus v2 read sequence and hands their exact namespace,
//! key, bytes and committed version to [`account`]. Every key layout, schema
//! and state name comes from the caller's [`Contract`]; nothing here names a
//! tenant, product or scheduler, and nothing opens a store, bus, file, process
//! or clock.
//!
//! [`account`] keeps three quantities apart:
//!
//! * `occupied_agent_slots`: agent units charged by running grants now;
//! * `sleeping_handed_off_agents`: distinct requesters whose every running
//!   opted-in job has released its share for the current grant;
//! * `retained_compute_grants`: running jobs whose requester share is released
//!   while the payload still holds the rest of its original vector.
//!
//! It refuses, fail-closed, any inconsistency among the rows read in which a
//! share could be counted twice or not at all: a ticket that uncharges a share
//! without a custody release for its current grant (ghost release), a custody
//! release of the current grant that the ticket still charges (split release),
//! a release filed under another generation, fenced to another attempt or ahead
//! of the current grant, a custody row whose ticket was not read (ghost
//! custody), and a custody original vector that differs from the ticket's. A
//! JSON object cannot repeat a generation key, so at most one release per
//! generation is representable at all. To also guard against an omitted running
//! ticket in the host's read cut, supply the host's running-set census via
//! [`account_with_running_census`].
//!
//! [`plan`] turns a snapshot into one guarded `/v2/tx` advancing the single
//! `grants/receipt` record, fenced on both the receipt version and the
//! committed versions of every capacity, ticket, launch and custody row read,
//! with the per-job phase changes since the resident receipt. Replaying an
//! unchanged snapshot — after a requester crash, a repeated release or a host
//! restart between commit and confirmation — plans [`GrantTransition::Current`]
//! and writes nothing, but only while a valid receipt of the binding's owner
//! whose digest matches the accounting still survives at the receipt key.
//! Without a resident receipt the same snapshot plans
//! [`GrantTransition::Initial`] under an absent guard and publishes a new
//! receipt, refused with [`GrantError::ReceiptTooLarge`] when its canonical
//! bytes exceed [`MAX_RECEIPT_BYTES`]. That receipt carries the same
//! accounting, custody handoff and release times included, but names no
//! predecessor and counts every job's phase change from nothing: equal
//! accounting cannot reconstruct the replaced receipt's version or the phase
//! changes it recorded.

use crate::json::{self, Value, Writer};
use crate::native::{self, CommitFault, Expected, Guard, LeaseGuard, Put, Record};
use crate::sha256;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

/// Protocol of the slot receipt this module publishes.
pub const GRANTS_PROTOCOL: &str = "native-slots-grants/v1";
/// Single key holding the current slot receipt in the receipt namespace.
pub const GRANTS_RECEIPT_KEY: &str = "grants/receipt";
/// Units per whole native quantity; one agent slot is this many agent units.
pub const UNIT: u64 = 1024;
/// Most jobs one snapshot may account.
pub const MAX_JOBS: usize = 4096;
/// Largest receipt the module plans or decodes.
pub const MAX_RECEIPT_BYTES: usize = 4 * 1024 * 1024;

const MAX_UNITS: u64 = u32::MAX as u64;
const MAX_NAME_BYTES: usize = 256;

/// Resource quantities in units of 1/[`UNIT`] of the native resource.
pub type Vector = BTreeMap<String, u64>;

/// The scheduler's record contract, supplied by the caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Contract {
    /// Exact key of the capacity cut record.
    pub capacity_key: String,
    pub capacity_schema: String,
    /// Key prefixes of ticket, launch and custody rows; each is followed by
    /// the job key in canonical decimal.
    pub ticket_prefix: String,
    pub launch_prefix: String,
    pub custody_prefix: String,
    pub custody_schema: String,
    /// Resource counting concurrent agents.
    pub agent_resource: String,
    /// Ticket state of a job holding a grant.
    pub running_state: String,
    /// Ticket states whose settlement freed the whole vector.
    pub terminal_states: Vec<String>,
}

fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= MAX_NAME_BYTES && !name.chars().any(char::is_control)
}

impl Contract {
    fn validate(&self) -> Result<(), GrantError> {
        let bad = GrantError::InvalidBinding;
        let prefixes = [
            &self.ticket_prefix,
            &self.launch_prefix,
            &self.custody_prefix,
        ];
        for text in [
            &self.capacity_key,
            &self.capacity_schema,
            &self.custody_schema,
            &self.agent_resource,
            &self.running_state,
        ]
        .into_iter()
        .chain(prefixes)
        .chain(&self.terminal_states)
        {
            if !valid_name(text) {
                return Err(bad("contract name is empty, long or controlled"));
            }
        }
        for (i, a) in prefixes.iter().enumerate() {
            if !a.ends_with('/') {
                return Err(bad("row prefix does not end in '/'"));
            }
            if self.capacity_key.starts_with(a.as_str()) {
                return Err(bad("capacity key falls under a row prefix"));
            }
            for b in &prefixes[i + 1..] {
                if a.starts_with(b.as_str()) || b.starts_with(a.as_str()) {
                    return Err(bad("row prefixes overlap"));
                }
            }
        }
        if self.terminal_states.contains(&self.running_state) {
            return Err(bad("running state is also terminal"));
        }
        Ok(())
    }
}

/// The scheduler's namespace, the receipt namespace and the receipt owner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrantBinding {
    source: String,
    receipt: String,
    owner: String,
    contract: Contract,
}

impl GrantBinding {
    pub fn new(
        source: &str,
        receipt: &str,
        owner: &str,
        contract: Contract,
    ) -> Result<Self, GrantError> {
        for ns in [source, receipt] {
            if ns.is_empty()
                || ns.len() > native::MAX_NAMESPACE_BYTES
                || ns.chars().any(char::is_control)
            {
                return Err(GrantError::InvalidBinding(
                    "namespace is empty, long or controlled",
                ));
            }
        }
        if source == receipt {
            return Err(GrantError::InvalidBinding(
                "receipt namespace belongs to the scheduler",
            ));
        }
        if !valid_name(owner) {
            return Err(GrantError::InvalidBinding(
                "receipt owner is empty, long or controlled",
            ));
        }
        contract.validate()?;
        Ok(Self {
            source: source.into(),
            receipt: receipt.into(),
            owner: owner.into(),
            contract,
        })
    }

    pub fn source_namespace(&self) -> &str {
        &self.source
    }

    pub fn receipt_namespace(&self) -> &str {
        &self.receipt
    }

    pub fn owner(&self) -> &str {
        &self.owner
    }

    pub fn contract(&self) -> &Contract {
        &self.contract
    }
}

/// Host-attested census of the running ticket keys present at the read sequence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunningCensus {
    pub count: u64,
    /// SHA-256 over the canonical JSON array of sorted running ticket keys.
    pub keys_digest: String,
}

/// Canonical SHA-256 digest of a set of running ticket keys for [`RunningCensus`].
pub fn running_keys_digest<I, S>(keys: I) -> String
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let sorted: BTreeSet<String> = keys.into_iter().map(|s| s.as_ref().to_owned()).collect();
    let mut w = Writer::default();
    w.open('[');
    for key in &sorted {
        w.item();
        w.str(key);
    }
    w.close(']');
    sha256::hex(w.out.as_bytes())
}

/// Records the host read at one bus v2 read sequence.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct GrantAcquisition {
    /// Pass clock, in epoch seconds.
    pub at: f64,
    /// Read sequence every record was read at.
    pub read_seq: u64,
    pub capacity: Option<Record>,
    /// Every running ticket with its launch row, and every custody row with
    /// its ticket (and launch row, when one exists).
    pub rows: Vec<Record>,
}

/// Identity of the agent process that dispatched a job.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Requester {
    pub holder: String,
    pub pid: u64,
    pub ctime: u64,
}

/// Where one job stands with respect to its requester's agent unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Phase {
    /// Running without a requester opt-in; the whole vector is charged.
    Plain,
    /// Running; the requester waits in the foreground and its unit is charged.
    Foreground,
    /// Running with a durable handoff; the current grant's share is still charged.
    HandedOff,
    /// Running; the current grant's share is released and the payload keeps
    /// the rest of its original vector.
    Released,
    /// Not running and not settled; nothing is charged.
    Waiting,
    /// Settled; the whole vector was freed with the job.
    Settled,
}

impl Phase {
    pub const ALL: [Phase; 6] = [
        Phase::Plain,
        Phase::Foreground,
        Phase::HandedOff,
        Phase::Released,
        Phase::Waiting,
        Phase::Settled,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Phase::Plain => "plain",
            Phase::Foreground => "foreground",
            Phase::HandedOff => "handed-off",
            Phase::Released => "released",
            Phase::Waiting => "waiting",
            Phase::Settled => "settled",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|p| p.name() == name)
    }

    fn running(self) -> bool {
        matches!(
            self,
            Phase::Plain | Phase::Foreground | Phase::HandedOff | Phase::Released
        )
    }
}

/// Who released a share.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cause {
    /// The live requester released its own share.
    Requester,
    /// The requester was observed lost; the digest names the owner's evidence.
    RequesterLoss { evidence_sha256: String },
}

/// The durable handoff recorded in a job's custody row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Handoff {
    pub generation: u64,
    pub fence: u64,
    pub at_s: u64,
}

/// The release of the job's current grant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    pub generation: u64,
    pub fence: u64,
    pub at_s: u64,
    pub cause: Cause,
}

/// Committed versions of the records one job was accounted from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Versions {
    pub ticket: u64,
    pub launch: Option<u64>,
    pub custody: Option<u64>,
}

/// One job's accounting, fenced by job key, grant generation and fence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Job {
    pub job: u64,
    pub phase: Phase,
    /// Current grant generation and fence attempt from the launch row.
    pub generation: Option<u64>,
    pub fence: Option<u64>,
    pub requester: Option<Requester>,
    /// The job's original vector; no handoff, release or retry changes it.
    pub original: Vector,
    /// What admission charges for the job now.
    pub charged: Vector,
    /// The share released from the current grant.
    pub released: Vector,
    pub handoff: Option<Handoff>,
    pub release: Option<Release>,
    /// Releases the custody row holds across all generations.
    pub releases: u64,
    pub versions: Versions,
}

/// Agent-slot accounting, kept apart from compute and configured capacity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentSlots {
    pub resource: String,
    /// Agent slots the capacity cut installs.
    pub configured: u64,
    /// Agent slots the cut reports as held outside the namespace.
    pub external: u64,
    pub occupied_agent_slots: u64,
    /// Agent slots released from current grants of running jobs.
    pub released: u64,
    /// `configured - external - occupied_agent_slots`. External use alone
    /// can leave a deficit even when no grants are running.
    pub free: i64,
    pub sleeping_handed_off_agents: u64,
}

// Both accounted and decoded counts are at most 2^53, so signed subtraction is exact.
fn free_agent_slots(configured: u64, external: u64, occupied: u64) -> i64 {
    configured as i64 - external as i64 - occupied as i64
}

fn oversubscribed_resources<'a>(
    measured: &'a Vector,
    configured: &'a Vector,
) -> impl Iterator<Item = &'a String> {
    measured.iter().filter_map(move |(name, &used)| {
        (used > configured.get(name).copied().unwrap_or_default()).then_some(name)
    })
}

/// One snapshot's accounting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Accounting {
    pub capacity_version: u64,
    pub capacity_generation: u64,
    pub configured: Vector,
    pub external: Vector,
    /// Records accounted (capacity excluded) and their fence digest.
    pub rows: u64,
    pub rows_digest: String,
    pub agents: AgentSlots,
    pub retained_compute_grants: u64,
    /// Sum of what the retained compute grants still charge.
    pub retained_compute: Vector,
    /// Sum of running jobs' original vectors.
    pub original_demand: Vector,
    /// Sum of shares released from running jobs' current grants.
    pub released: Vector,
    /// `external + original_demand - released`: what admission charges now.
    pub measured: Vector,
    /// Resources whose measured occupancy exceeds configured capacity, in key
    /// order. A resource absent from the capacity cut has zero capacity.
    pub oversubscribed: Vec<String>,
    pub jobs: Vec<Job>,
}

/// An accounting bound to its pass clock, read sequence and effective binding.
#[derive(Debug, Clone, PartialEq)]
pub struct GrantSnapshot {
    pub at: f64,
    pub read_seq: u64,
    pub accounting: Accounting,
    binding: GrantBinding,
}

impl GrantSnapshot {
    /// The effective [`GrantBinding`] under which this snapshot was accounted.
    pub fn binding(&self) -> &GrantBinding {
        &self.binding
    }
}

/// Why records cannot be accounted or a receipt cannot be published.
#[derive(Debug, Clone, PartialEq)]
pub enum GrantError {
    InvalidBinding(&'static str),
    InvalidClock,
    InvalidReadSequence,
    CapacityAbsent,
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
    TooManyJobs,
    Malformed {
        key: String,
        reason: &'static str,
    },
    SchemaMismatch {
        key: String,
    },
    KeyMismatch {
        key: String,
        reason: &'static str,
    },
    /// A custody row whose ticket was not read: its grant is unaccounted.
    GhostCustody {
        job: u64,
    },
    /// A running ticket without its launch row.
    LaunchAbsent {
        job: u64,
    },
    /// A running opted-in grant without a generation and fence.
    Unfenced {
        job: u64,
    },
    /// The ticket uncharges a share with no custody release for its current grant.
    GhostRelease {
        job: u64,
    },
    /// Custody released the current grant but the ticket still charges the share.
    SplitRelease {
        job: u64,
    },
    /// A handoff or release names another generation or fence than it may.
    FenceMismatch {
        job: u64,
        reason: &'static str,
    },
    /// Custody belongs to another requester than the ticket's opt-in.
    RequesterMismatch {
        job: u64,
    },
    /// Custody or a release holds another share than the ticket's opt-in.
    ShareMismatch {
        job: u64,
    },
    /// Custody holds another original vector than the ticket.
    OriginalChanged {
        job: u64,
    },
    /// Custody or a release exists for a ticket that never opted in.
    NotOptedIn {
        job: u64,
    },
    /// A plan reservation's share cannot be released.
    PlannedRelease {
        job: u64,
    },
    Overflow,
    /// Running jobs do not charge exactly their originals less released shares.
    Unbalanced,
    /// Running ticket rows read disagree with the host-attested running census.
    RunningCensusMismatch {
        expected_count: u64,
        observed_count: u64,
    },
    ForeignRecord {
        namespace: String,
        key: String,
    },
    ProtocolMismatch,
    MalformedReceipt(&'static str),
    DigestMismatch,
    ForeignOwner(String),
    StaleOrRepeated {
        resident: f64,
        at: f64,
    },
    StaleReadSequence {
        resident: u64,
        read_seq: u64,
    },
    ReceiptTooLarge,
    CommitMismatch,
    ReadbackMismatch(String),
}

impl fmt::Display for GrantError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidBinding(why) => write!(f, "invalid grant binding: {why}"),
            Self::InvalidClock => write!(f, "pass clock is not a finite nonnegative time"),
            Self::InvalidReadSequence => write!(f, "read sequence is outside 1..=2^53"),
            Self::CapacityAbsent => write!(f, "capacity cut was not read"),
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
            Self::TooManyJobs => write!(f, "jobs exceed the snapshot bound"),
            Self::Malformed { key, reason } => write!(f, "record {key} is malformed: {reason}"),
            Self::SchemaMismatch { key } => write!(f, "record {key} has another schema"),
            Self::KeyMismatch { key, reason } => write!(f, "record {key} is misplaced: {reason}"),
            Self::GhostCustody { job } => write!(f, "custody of job {job} has no ticket"),
            Self::LaunchAbsent { job } => write!(f, "running job {job} has no launch row"),
            Self::Unfenced { job } => write!(f, "running job {job} has no fenced grant"),
            Self::GhostRelease { job } => {
                write!(f, "job {job} uncharges a share no custody release covers")
            }
            Self::SplitRelease { job } => {
                write!(f, "job {job} still charges a share custody released")
            }
            Self::FenceMismatch { job, reason } => write!(f, "job {job}: {reason}"),
            Self::RequesterMismatch { job } => {
                write!(f, "custody of job {job} names another requester")
            }
            Self::ShareMismatch { job } => write!(f, "job {job} releases another share"),
            Self::OriginalChanged { job } => {
                write!(f, "custody of job {job} holds another original vector")
            }
            Self::NotOptedIn { job } => write!(f, "job {job} did not opt in to release"),
            Self::PlannedRelease { job } => {
                write!(f, "job {job} holds a plan reservation and cannot release")
            }
            Self::Overflow => write!(f, "resource totals overflow"),
            Self::Unbalanced => write!(f, "charged, original and released totals disagree"),
            Self::RunningCensusMismatch {
                expected_count,
                observed_count,
            } => write!(
                f,
                "running ticket set ({observed_count}) disagrees with attested census ({expected_count})"
            ),
            Self::ForeignRecord { namespace, key } => {
                write!(f, "prior record {namespace}/{key} is not the slot receipt")
            }
            Self::ProtocolMismatch => write!(f, "resident receipt is not {GRANTS_PROTOCOL}"),
            Self::MalformedReceipt(why) => write!(f, "resident receipt is malformed: {why}"),
            Self::DigestMismatch => write!(f, "resident accounting differs from its digest"),
            Self::ForeignOwner(owner) => write!(f, "slot receipt is owned by {owner:?}"),
            Self::StaleOrRepeated { resident, at } => write!(
                f,
                "accounting at {at} does not advance resident accounting at {resident}"
            ),
            Self::StaleReadSequence { resident, read_seq } => write!(
                f,
                "accounting read_seq {read_seq} regresses behind resident read_seq {resident}"
            ),
            Self::ReceiptTooLarge => write!(f, "slot receipt exceeds its bound"),
            Self::CommitMismatch => write!(f, "committed versions differ from the plan"),
            Self::ReadbackMismatch(key) => write!(f, "readback of {key} differs from the plan"),
        }
    }
}

impl std::error::Error for GrantError {}

// ---------------------------------------------------------------- decoding

fn malformed(key: &str, reason: &'static str) -> GrantError {
    GrantError::Malformed {
        key: key.into(),
        reason,
    }
}

fn decode(record: &Record) -> Result<Value, GrantError> {
    let place = || (record.namespace.clone(), record.key.clone());
    if record.version == 0 {
        let (namespace, key) = place();
        return Err(GrantError::ZeroVersion { namespace, key });
    }
    if record.value.len() > native::MAX_RECORD_BYTES {
        let (namespace, key) = place();
        return Err(GrantError::TooLarge { namespace, key });
    }
    let value = json::parse(&record.value).map_err(|reason| malformed(&record.key, reason))?;
    if value.obj().is_none() {
        return Err(malformed(&record.key, "record is not an object"));
    }
    Ok(value)
}

/// Canonical decimal job key: no sign, no leading zero, at least 1.
fn job_key(text: &str) -> Option<u64> {
    let canonical = !text.is_empty()
        && text.len() <= 16
        && text.bytes().all(|b| b.is_ascii_digit())
        && !text.starts_with('0');
    canonical.then(|| text.parse().ok()).flatten()
}

fn count(value: &Value, key: &str, field: &'static str) -> Result<u64, GrantError> {
    value
        .get(field)
        .count()
        .ok_or_else(|| malformed(key, field))
}

fn positive(value: &Value, key: &str, field: &'static str) -> Result<u64, GrantError> {
    count(value, key, field)
        .ok()
        .filter(|n| *n > 0)
        .ok_or_else(|| malformed(key, field))
}

fn positive_uint(value: &Value, key: &str, field: &'static str) -> Result<u64, GrantError> {
    value
        .get(field)
        .uint()
        .filter(|n| *n > 0)
        .ok_or_else(|| malformed(key, field))
}

fn optional(value: &Value, key: &str, field: &'static str) -> Result<Option<u64>, GrantError> {
    match value.get(field) {
        Value::Null => Ok(None),
        v => v
            .count()
            .filter(|n| *n > 0)
            .map(Some)
            .ok_or_else(|| malformed(key, field)),
    }
}

fn optional_uint(value: &Value, key: &str, field: &'static str) -> Result<Option<u64>, GrantError> {
    match value.get(field) {
        Value::Null => Ok(None),
        v => v
            .uint()
            .filter(|n| *n > 0)
            .map(Some)
            .ok_or_else(|| malformed(key, field)),
    }
}

/// A vector of units; zero entries are kept only where `zero` allows them.
fn units_vector(value: &Value, zero: bool) -> Option<Vector> {
    let mut out = Vector::new();
    for (name, n) in value.obj()? {
        let n = n.count().filter(|n| *n <= MAX_UNITS && (zero || *n > 0))?;
        if !valid_name(name) {
            return None;
        }
        out.insert(name.clone(), n);
    }
    Some(out)
}

/// A ticket's demands in native quantities, as exact units.
fn native_vector(value: &Value, agent: &str) -> Option<Vector> {
    let mut out = Vector::new();
    for (name, amount) in value.obj()? {
        let scaled = amount.num()? * UNIT as f64;
        if !valid_name(name)
            || scaled <= 0.0
            || scaled.fract() != 0.0
            || scaled > MAX_UNITS as f64
            || (name == agent && !(scaled as u64).is_multiple_of(UNIT))
        {
            return None;
        }
        out.insert(name.clone(), scaled as u64);
    }
    (!out.is_empty()).then_some(out)
}

fn subtract(from: &Vector, take: &Vector) -> Option<Vector> {
    let mut out = from.clone();
    for (name, n) in take {
        let slot = out.get_mut(name).filter(|have| **have >= *n)?;
        *slot -= n;
    }
    out.retain(|_, n| *n > 0);
    Some(out)
}

fn add_into(total: &mut Vector, add: &Vector) -> Result<(), GrantError> {
    for (name, n) in add {
        let slot = total.entry(name.clone()).or_default();
        let next = slot.checked_add(*n).ok_or(GrantError::Overflow)?;
        if next > MAX_UNITS {
            return Err(GrantError::Overflow);
        }
        *slot = next;
    }
    Ok(())
}

fn requester(value: &Value, key: &str) -> Result<Requester, GrantError> {
    let holder = value
        .get("holder")
        .str()
        .filter(|h| valid_name(h) && !h.trim().is_empty())
        .ok_or_else(|| malformed(key, "requester holder"))?;
    let pid = positive_uint(value, key, "pid")?;
    if pid > u64::from(u32::MAX) {
        return Err(malformed(key, "pid"));
    }
    Ok(Requester {
        holder: holder.into(),
        pid,
        ctime: positive_uint(value, key, "ctime")?,
    })
}

struct OptIn {
    requester: Requester,
    share: Vector,
}

struct TicketRelease {
    generation: u64,
    fence: u64,
    released: Vector,
}

struct Ticket {
    state: String,
    original: Vector,
    opt_in: Option<OptIn>,
    release: Option<TicketRelease>,
    planned: bool,
    version: u64,
}

fn ticket(record: &Record, id: u64, contract: &Contract) -> Result<Ticket, GrantError> {
    let key = record.key.as_str();
    let value = decode(record)?;
    if value.get("id").count() != Some(id) {
        return Err(GrantError::KeyMismatch {
            key: key.into(),
            reason: "ticket names another job",
        });
    }
    let state = value
        .get("state")
        .str()
        .filter(|s| valid_name(s))
        .ok_or_else(|| malformed(key, "ticket state"))?;
    let agent = contract.agent_resource.as_str();
    let original = native_vector(value.get("uses"), agent)
        .ok_or_else(|| malformed(key, "ticket uses is not an exact demand vector"))?;
    let opt_in = match value.get("requester_share") {
        Value::Null => None,
        v => {
            let share = units_vector(v.get("share"), false)
                .ok_or_else(|| malformed(key, "requester share"))?;
            // The share is the whole agent demand; the payload keeps compute.
            if !share.contains_key(agent) || share.get(agent) != original.get(agent) {
                return Err(malformed(key, "share is not the whole agent demand"));
            }
            let rest = subtract(&original, &share)
                .ok_or_else(|| malformed(key, "share exceeds the original vector"))?;
            if rest.keys().all(|name| name == agent) {
                return Err(malformed(key, "payload keeps no compute demand"));
            }
            Some(OptIn {
                requester: requester(v.get("requester"), key)?,
                share,
            })
        }
    };
    let release = match value.get("requester_release") {
        Value::Null => None,
        v => Some(TicketRelease {
            generation: positive(v, key, "grant_generation")?,
            fence: positive_uint(v, key, "fence_ctime")?,
            released: units_vector(v.get("released"), false)
                .ok_or_else(|| malformed(key, "released share"))?,
        }),
    };
    Ok(Ticket {
        state: state.into(),
        original,
        opt_in,
        release,
        planned: !matches!(value.get("plan_reservation_id"), Value::Null),
        version: record.version,
    })
}

struct Launch {
    generation: Option<u64>,
    fence: Option<u64>,
    planned: bool,
    version: u64,
}

fn launch(record: &Record, id: u64) -> Result<Launch, GrantError> {
    let key = record.key.as_str();
    let value = decode(record)?;
    if value.get("ticket_id").count() != Some(id) {
        return Err(GrantError::KeyMismatch {
            key: key.into(),
            reason: "launch names another job",
        });
    }
    Ok(Launch {
        generation: optional(&value, key, "lease_generation")?,
        fence: optional_uint(&value, key, "fence_ctime")?,
        planned: !matches!(value.get("plan_reservation_id"), Value::Null),
        version: record.version,
    })
}

struct Custody {
    requester: Requester,
    original: Vector,
    share: Vector,
    handoff: Handoff,
    releases: BTreeMap<u64, (u64, Vector, u64, Cause)>,
    version: u64,
}

fn custody(record: &Record, id: u64, contract: &Contract) -> Result<Custody, GrantError> {
    let key = record.key.as_str();
    let value = decode(record)?;
    if value.get("schema").str() != Some(contract.custody_schema.as_str()) {
        return Err(GrantError::SchemaMismatch { key: key.into() });
    }
    if value.get("ticket_id").count() != Some(id) {
        return Err(GrantError::KeyMismatch {
            key: key.into(),
            reason: "custody names another job",
        });
    }
    let handoff = value.get("handoff");
    let consumer = handoff.get("consumer_ref").str().filter(|r| !r.is_empty());
    if handoff.get("consumer").str().is_none() || consumer.is_none() {
        return Err(malformed(key, "handoff names no consumer"));
    }
    let mut releases = BTreeMap::new();
    for (filed, entry) in value
        .get("releases")
        .obj()
        .ok_or_else(|| malformed(key, "releases is not an object"))?
    {
        let generation = positive(entry, key, "grant_generation")?;
        if job_key(filed) != Some(generation) {
            return Err(GrantError::FenceMismatch {
                job: id,
                reason: "release is filed under another generation",
            });
        }
        let cause = match (entry.get("cause").str(), entry.get("evidence_sha256")) {
            (Some("requester"), Value::Null) => Cause::Requester,
            (Some("requester-loss"), Value::Str(d)) if native::is_hex64(d) => {
                Cause::RequesterLoss {
                    evidence_sha256: d.clone(),
                }
            }
            _ => return Err(malformed(key, "release cause or evidence")),
        };
        let released = units_vector(entry.get("released"), false)
            .ok_or_else(|| malformed(key, "released share"))?;
        releases.insert(
            generation,
            (
                positive_uint(entry, key, "fence_ctime")?,
                released,
                count(entry, key, "released_at_s")?,
                cause,
            ),
        );
    }
    Ok(Custody {
        requester: requester(value.get("requester"), key)?,
        original: units_vector(value.get("original"), false)
            .ok_or_else(|| malformed(key, "custody original"))?,
        share: units_vector(value.get("share"), false)
            .ok_or_else(|| malformed(key, "custody share"))?,
        handoff: Handoff {
            generation: positive(handoff, key, "grant_generation")?,
            fence: positive_uint(handoff, key, "fence_ctime")?,
            at_s: count(handoff, key, "handed_off_at_s")?,
        },
        releases,
        version: record.version,
    })
}

struct Capacity {
    generation: u64,
    installed: Vector,
    external: Vector,
    version: u64,
}

fn capacity(binding: &GrantBinding, record: Option<&Record>) -> Result<Capacity, GrantError> {
    let record = record.ok_or(GrantError::CapacityAbsent)?;
    let contract = &binding.contract;
    if record.namespace != binding.source || record.key != contract.capacity_key {
        return Err(GrantError::Foreign {
            namespace: record.namespace.clone(),
            key: record.key.clone(),
        });
    }
    let key = record.key.as_str();
    let value = decode(record)?;
    if value.get("schema").str() != Some(contract.capacity_schema.as_str()) {
        return Err(GrantError::SchemaMismatch { key: key.into() });
    }
    let installed = units_vector(value.get("installed"), false)
        .ok_or_else(|| malformed(key, "installed capacity"))?;
    let external = units_vector(value.get("external"), true)
        .ok_or_else(|| malformed(key, "external capacity"))?;
    if installed.is_empty() || installed.keys().ne(external.keys()) {
        return Err(malformed(
            key,
            "installed and external name other resources",
        ));
    }
    let agent = contract.agent_resource.as_str();
    let slots = |v: &Vector| v.get(agent).is_some_and(|n| n.is_multiple_of(UNIT));
    if !slots(&installed) || !slots(&external) {
        return Err(malformed(key, "agent capacity is not whole slots"));
    }
    Ok(Capacity {
        generation: positive(&value, key, "generation")?,
        installed,
        external,
        version: record.version,
    })
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    Ticket,
    Launch,
    Custody,
}

/// SHA-256 over the canonical `[key, version, sha256(value)]` list.
fn rows_digest(rows: &BTreeMap<&str, &Record>) -> String {
    let mut w = Writer::default();
    w.open('[');
    for (key, record) in rows {
        w.item();
        w.open('[');
        w.item();
        w.str(key);
        w.item();
        w.int(record.version);
        w.item();
        w.str(&sha256::hex(&record.value));
        w.close(']');
    }
    w.close(']');
    sha256::hex(w.out.as_bytes())
}

// -------------------------------------------------------------- accounting

/// Account one snapshot's agent-slot release against retained compute grants,
/// verifying completeness of the running ticket set against a host-attested
/// [`RunningCensus`].
pub fn account_with_running_census(
    binding: &GrantBinding,
    acquisition: &GrantAcquisition,
    census: &RunningCensus,
) -> Result<GrantSnapshot, GrantError> {
    if !native::is_hex64(&census.keys_digest) {
        return Err(GrantError::InvalidBinding(
            "running census digest is not a 64-hex SHA-256",
        ));
    }
    let snapshot = account(binding, acquisition)?;
    let prefix = binding.contract().ticket_prefix.as_str();
    let running_keys: Vec<String> = snapshot
        .accounting
        .jobs
        .iter()
        .filter(|j| j.phase.running())
        .map(|j| format!("{prefix}{}", j.job))
        .collect();
    let observed_count = running_keys.len() as u64;
    if observed_count != census.count || running_keys_digest(&running_keys) != census.keys_digest {
        return Err(GrantError::RunningCensusMismatch {
            expected_count: census.count,
            observed_count,
        });
    }
    Ok(snapshot)
}

/// Account one snapshot's agent-slot release against retained compute grants.
pub fn account(
    binding: &GrantBinding,
    acquisition: &GrantAcquisition,
) -> Result<GrantSnapshot, GrantError> {
    let at = acquisition.at;
    if !at.is_finite() || at < 0.0 {
        return Err(GrantError::InvalidClock);
    }
    if acquisition.read_seq == 0 || acquisition.read_seq > (1u64 << 53) {
        return Err(GrantError::InvalidReadSequence);
    }
    let contract = &binding.contract;
    let cap = capacity(binding, acquisition.capacity.as_ref())?;

    let mut by_key: BTreeMap<&str, &Record> = BTreeMap::new();
    let mut rows: BTreeMap<(u64, Kind), &Record> = BTreeMap::new();
    for record in &acquisition.rows {
        let foreign = || GrantError::Foreign {
            namespace: record.namespace.clone(),
            key: record.key.clone(),
        };
        if record.namespace != binding.source {
            return Err(foreign());
        }
        let (kind, rest) = [
            (Kind::Ticket, &contract.ticket_prefix),
            (Kind::Launch, &contract.launch_prefix),
            (Kind::Custody, &contract.custody_prefix),
        ]
        .into_iter()
        .find_map(|(kind, prefix)| record.key.strip_prefix(prefix.as_str()).map(|r| (kind, r)))
        .ok_or_else(foreign)?;
        let id = job_key(rest).ok_or_else(|| GrantError::KeyMismatch {
            key: record.key.clone(),
            reason: "job key is not canonical decimal",
        })?;
        if by_key.insert(&record.key, record).is_some() {
            return Err(GrantError::DuplicateRecord {
                namespace: record.namespace.clone(),
                key: record.key.clone(),
            });
        }
        rows.insert((id, kind), record);
    }

    let ids: BTreeSet<u64> = rows.keys().map(|(id, _)| *id).collect();
    if ids.len() > MAX_JOBS {
        return Err(GrantError::TooManyJobs);
    }
    let agent = contract.agent_resource.as_str();
    let mut jobs = Vec::with_capacity(ids.len());
    for id in ids {
        let Some(ticket_row) = rows.get(&(id, Kind::Ticket)) else {
            if rows.contains_key(&(id, Kind::Custody)) {
                return Err(GrantError::GhostCustody { job: id });
            }
            // A launch row alone holds no grant the ticket does not name.
            return Err(GrantError::KeyMismatch {
                key: rows[&(id, Kind::Launch)].key.clone(),
                reason: "launch row has no ticket",
            });
        };
        let t = ticket(ticket_row, id, contract)?;
        let l = rows
            .get(&(id, Kind::Launch))
            .map(|r| launch(r, id))
            .transpose()?;
        let c = rows
            .get(&(id, Kind::Custody))
            .map(|r| custody(r, id, contract))
            .transpose()?;
        jobs.push(job(id, contract, t, l, c)?);
    }

    let mut original_demand = Vector::new();
    let mut released = Vector::new();
    let mut charged = Vector::new();
    let mut retained_compute = Vector::new();
    let mut retained_compute_grants = 0;
    let mut sleeping: BTreeSet<&Requester> = BTreeSet::new();
    let mut awake: BTreeSet<&Requester> = BTreeSet::new();
    for job in jobs.iter().filter(|j| j.phase.running()) {
        add_into(&mut original_demand, &job.original)?;
        add_into(&mut released, &job.released)?;
        add_into(&mut charged, &job.charged)?;
        match (job.phase, &job.requester) {
            (Phase::Released, Some(r)) => {
                retained_compute_grants += 1;
                add_into(&mut retained_compute, &job.charged)?;
                sleeping.insert(r);
            }
            (Phase::Foreground | Phase::HandedOff, Some(r)) => {
                awake.insert(r);
            }
            _ => {}
        }
    }
    let sleeping = sleeping.difference(&awake).count() as u64;
    let mut measured = cap.external.clone();
    add_into(&mut measured, &charged)?;
    measured.retain(|_, n| *n > 0);
    // Every running job charges exactly its original minus its released share.
    if subtract(&original_demand, &released).as_ref() != Some(&charged) {
        return Err(GrantError::Unbalanced);
    }
    let units = |v: &Vector| v.get(agent).copied().unwrap_or_default();
    let configured_slots = units(&cap.installed) / UNIT;
    let external_slots = units(&cap.external) / UNIT;
    let occupied = units(&charged) / UNIT;
    let free = free_agent_slots(configured_slots, external_slots, occupied);
    let oversubscribed = oversubscribed_resources(&measured, &cap.installed)
        .cloned()
        .collect();

    Ok(GrantSnapshot {
        at: json::zero(at),
        read_seq: acquisition.read_seq,
        binding: binding.clone(),
        accounting: Accounting {
            capacity_version: cap.version,
            capacity_generation: cap.generation,
            configured: cap.installed,
            external: cap.external,
            rows: by_key.len() as u64,
            rows_digest: rows_digest(&by_key),
            agents: AgentSlots {
                resource: agent.into(),
                configured: configured_slots,
                external: external_slots,
                occupied_agent_slots: occupied,
                released: units(&released) / UNIT,
                free,
                sleeping_handed_off_agents: sleeping,
            },
            retained_compute_grants,
            retained_compute,
            original_demand,
            released,
            measured,
            oversubscribed,
            jobs,
        },
    })
}

/// Classify one job and check its ticket, launch and custody agree.
fn job(
    id: u64,
    contract: &Contract,
    t: Ticket,
    l: Option<Launch>,
    c: Option<Custody>,
) -> Result<Job, GrantError> {
    let running = t.state == contract.running_state;
    let settled = contract.terminal_states.contains(&t.state);
    if running && l.is_none() {
        return Err(GrantError::LaunchAbsent { job: id });
    }
    let (generation, fence) = l.as_ref().map_or((None, None), |l| (l.generation, l.fence));
    let versions = Versions {
        ticket: t.version,
        launch: l.as_ref().map(|l| l.version),
        custody: c.as_ref().map(|c| c.version),
    };
    let fault = |reason| GrantError::FenceMismatch { job: id, reason };

    let Some(opt) = &t.opt_in else {
        if c.is_some() {
            return Err(GrantError::NotOptedIn { job: id });
        }
        if running && t.release.is_some() {
            return Err(GrantError::GhostRelease { job: id });
        }
        return Ok(Job {
            job: id,
            phase: if running {
                Phase::Plain
            } else if settled {
                Phase::Settled
            } else {
                Phase::Waiting
            },
            generation,
            fence,
            requester: None,
            charged: if running {
                t.original.clone()
            } else {
                Vector::new()
            },
            original: t.original,
            released: Vector::new(),
            handoff: None,
            release: None,
            releases: 0,
            versions,
        });
    };

    if let Some(c) = &c {
        if c.requester != opt.requester {
            return Err(GrantError::RequesterMismatch { job: id });
        }
        if c.share != opt.share {
            return Err(GrantError::ShareMismatch { job: id });
        }
        if c.original != t.original {
            return Err(GrantError::OriginalChanged { job: id });
        }
        for (g, (_, share, _, _)) in &c.releases {
            if share != &c.share {
                return Err(GrantError::ShareMismatch { job: id });
            }
            if *g < c.handoff.generation {
                return Err(fault("release precedes the handoff generation"));
            }
        }
    }

    let mut phase = if settled {
        Phase::Settled
    } else {
        Phase::Waiting
    };
    let mut charged = Vector::new();
    let mut released = Vector::new();
    let mut release = None;
    if running {
        let (Some(g), Some(f)) = (generation, fence) else {
            return Err(GrantError::Unfenced { job: id });
        };
        let planned = t.planned || l.as_ref().is_some_and(|l| l.planned);
        if planned
            && (t.release.is_some() || c.as_ref().is_some_and(|c| c.releases.contains_key(&g)))
        {
            return Err(GrantError::PlannedRelease { job: id });
        }
        let filed = c.as_ref().and_then(|c| c.releases.get(&g));
        if let Some(c) = &c {
            if c.handoff.generation > g || c.releases.keys().any(|r| *r > g) {
                return Err(fault("custody is ahead of the current grant"));
            }
            if c.handoff.generation == g && c.handoff.fence != f {
                return Err(fault("handoff names another fence attempt"));
            }
        }
        match (filed, &t.release) {
            (None, None) => {
                phase = if c.is_some() {
                    Phase::HandedOff
                } else {
                    Phase::Foreground
                };
                charged = t.original.clone();
            }
            (None, Some(_)) => return Err(GrantError::GhostRelease { job: id }),
            (Some(_), None) => return Err(GrantError::SplitRelease { job: id }),
            (Some((rf, share, at_s, cause)), Some(tr)) => {
                if *rf != f || tr.fence != f || tr.generation != g {
                    return Err(fault("release names another fence attempt"));
                }
                if &tr.released != share {
                    return Err(GrantError::ShareMismatch { job: id });
                }
                phase = Phase::Released;
                charged =
                    subtract(&t.original, share).ok_or(GrantError::ShareMismatch { job: id })?;
                released = share.clone();
                release = Some(Release {
                    generation: g,
                    fence: f,
                    at_s: *at_s,
                    cause: cause.clone(),
                });
            }
        }
    }
    Ok(Job {
        job: id,
        phase,
        generation,
        fence,
        requester: Some(opt.requester.clone()),
        original: t.original,
        charged,
        released,
        handoff: c.as_ref().map(|c| c.handoff.clone()),
        release,
        releases: c.as_ref().map_or(0, |c| c.releases.len() as u64),
        versions,
    })
}

// ------------------------------------------------------- canonical encoding

fn write_vector(w: &mut Writer, v: &Vector) {
    w.open('{');
    for (name, n) in v {
        w.key(name);
        w.int(*n);
    }
    w.close('}');
}

fn write_opt(w: &mut Writer, v: Option<u64>) {
    match v {
        Some(n) => w.int(n),
        None => w.raw("null"),
    }
}

impl Job {
    fn write(&self, w: &mut Writer) {
        w.open('{');
        w.key("job");
        w.int(self.job);
        w.key("phase");
        w.str(self.phase.name());
        w.key("generation");
        write_opt(w, self.generation);
        w.key("fence");
        write_opt(w, self.fence);
        w.key("requester");
        match &self.requester {
            Some(r) => {
                w.open('{');
                w.key("holder");
                w.str(&r.holder);
                w.key("pid");
                w.int(r.pid);
                w.key("ctime");
                w.int(r.ctime);
                w.close('}');
            }
            None => w.raw("null"),
        }
        w.key("original");
        write_vector(w, &self.original);
        w.key("charged");
        write_vector(w, &self.charged);
        w.key("released");
        write_vector(w, &self.released);
        w.key("handoff");
        match &self.handoff {
            Some(h) => {
                w.open('{');
                w.key("generation");
                w.int(h.generation);
                w.key("fence");
                w.int(h.fence);
                w.key("at_s");
                w.int(h.at_s);
                w.close('}');
            }
            None => w.raw("null"),
        }
        w.key("release");
        match &self.release {
            Some(r) => {
                w.open('{');
                w.key("generation");
                w.int(r.generation);
                w.key("fence");
                w.int(r.fence);
                w.key("at_s");
                w.int(r.at_s);
                w.key("cause");
                match &r.cause {
                    Cause::Requester => {
                        w.str("requester");
                        w.key("evidence_sha256");
                        w.raw("null");
                    }
                    Cause::RequesterLoss { evidence_sha256 } => {
                        w.str("requester-loss");
                        w.key("evidence_sha256");
                        w.str(evidence_sha256);
                    }
                }
                w.close('}');
            }
            None => w.raw("null"),
        }
        w.key("releases");
        w.int(self.releases);
        w.key("versions");
        w.open('{');
        w.key("ticket");
        w.int(self.versions.ticket);
        w.key("launch");
        write_opt(w, self.versions.launch);
        w.key("custody");
        write_opt(w, self.versions.custody);
        w.close('}');
        w.close('}');
    }

    fn parse(v: &Value) -> Option<Self> {
        let opt = |v: &Value| match v {
            Value::Null => Some(None),
            v => v.count().map(Some),
        };
        let opt_uint = |v: &Value| match v {
            Value::Null => Some(None),
            v => v.uint().map(Some),
        };
        let requester = match v.get("requester") {
            Value::Null => None,
            r => Some(Requester {
                holder: r.get("holder").str()?.into(),
                pid: r.get("pid").uint()?,
                ctime: r.get("ctime").uint()?,
            }),
        };
        let handoff = match v.get("handoff") {
            Value::Null => None,
            h => Some(Handoff {
                generation: h.get("generation").count()?,
                fence: h.get("fence").uint()?,
                at_s: h.get("at_s").count()?,
            }),
        };
        let release = match v.get("release") {
            Value::Null => None,
            r => Some(Release {
                generation: r.get("generation").count()?,
                fence: r.get("fence").uint()?,
                at_s: r.get("at_s").count()?,
                cause: match (r.get("cause").str()?, r.get("evidence_sha256")) {
                    ("requester", Value::Null) => Cause::Requester,
                    ("requester-loss", Value::Str(d)) => Cause::RequesterLoss {
                        evidence_sha256: d.clone(),
                    },
                    _ => return None,
                },
            }),
        };
        let versions = v.get("versions");
        Some(Self {
            job: v.get("job").count()?,
            phase: Phase::parse(v.get("phase").str()?)?,
            generation: opt(v.get("generation"))?,
            fence: opt_uint(v.get("fence"))?,
            requester,
            original: units_vector(v.get("original"), true)?,
            charged: units_vector(v.get("charged"), true)?,
            released: units_vector(v.get("released"), true)?,
            handoff,
            release,
            releases: v.get("releases").count()?,
            versions: Versions {
                ticket: versions.get("ticket").count()?,
                launch: opt(versions.get("launch"))?,
                custody: opt(versions.get("custody"))?,
            },
        })
    }
}

impl Accounting {
    fn write(&self, w: &mut Writer) {
        w.open('{');
        w.key("capacity");
        w.open('{');
        w.key("version");
        w.int(self.capacity_version);
        w.key("generation");
        w.int(self.capacity_generation);
        w.key("configured");
        write_vector(w, &self.configured);
        w.key("external");
        write_vector(w, &self.external);
        w.close('}');
        w.key("rows");
        w.open('{');
        w.key("count");
        w.int(self.rows);
        w.key("digest");
        w.str(&self.rows_digest);
        w.close('}');
        let a = &self.agents;
        w.key("agent_slots");
        w.open('{');
        w.key("resource");
        w.str(&a.resource);
        w.key("configured");
        w.int(a.configured);
        w.key("external");
        w.int(a.external);
        w.key("occupied_agent_slots");
        w.int(a.occupied_agent_slots);
        w.key("released");
        w.int(a.released);
        w.key("free");
        w.raw(&a.free.to_string());
        w.key("sleeping_handed_off_agents");
        w.int(a.sleeping_handed_off_agents);
        w.close('}');
        w.key("retained_compute_grants");
        w.int(self.retained_compute_grants);
        w.key("retained_compute");
        write_vector(w, &self.retained_compute);
        w.key("original_demand");
        write_vector(w, &self.original_demand);
        w.key("released");
        write_vector(w, &self.released);
        w.key("measured");
        write_vector(w, &self.measured);
        w.key("oversubscribed");
        w.strs(&self.oversubscribed);
        w.key("jobs");
        w.open('[');
        for job in &self.jobs {
            w.item();
            job.write(w);
        }
        w.close(']');
        w.close('}');
    }

    /// Deterministic text of the accounting.
    pub fn canonical(&self) -> String {
        let mut w = Writer::default();
        self.write(&mut w);
        w.out
    }

    /// SHA-256 of [`Accounting::canonical`].
    pub fn digest(&self) -> String {
        sha256::hex(self.canonical().as_bytes())
    }

    /// The accounting of one job key, if it was read.
    pub fn job(&self, id: u64) -> Option<&Job> {
        self.jobs.iter().find(|j| j.job == id)
    }

    fn parse(v: &Value) -> Option<Self> {
        let cap = v.get("capacity");
        let rows = v.get("rows");
        let a = v.get("agent_slots");
        let free = a
            .get("free")
            .num()
            .filter(|n| n.fract() == 0.0 && n.abs() <= 9e15)?;
        let strs = |v: &Value| -> Option<Vec<String>> {
            match v {
                Value::Arr(items) => items.iter().map(|s| s.str().map(String::from)).collect(),
                _ => None,
            }
        };
        let jobs = match v.get("jobs") {
            Value::Arr(items) => items.iter().map(Job::parse).collect::<Option<Vec<_>>>()?,
            _ => return None,
        };
        Some(Self {
            capacity_version: cap.get("version").count()?,
            capacity_generation: cap.get("generation").count()?,
            configured: units_vector(cap.get("configured"), true)?,
            external: units_vector(cap.get("external"), true)?,
            rows: rows.get("count").count()?,
            rows_digest: rows.get("digest").str()?.into(),
            agents: AgentSlots {
                resource: a.get("resource").str()?.into(),
                configured: a.get("configured").count()?,
                external: a.get("external").count()?,
                occupied_agent_slots: a.get("occupied_agent_slots").count()?,
                released: a.get("released").count()?,
                free: free as i64,
                sleeping_handed_off_agents: a.get("sleeping_handed_off_agents").count()?,
            },
            retained_compute_grants: v.get("retained_compute_grants").count()?,
            retained_compute: units_vector(v.get("retained_compute"), true)?,
            original_demand: units_vector(v.get("original_demand"), true)?,
            released: units_vector(v.get("released"), true)?,
            measured: units_vector(v.get("measured"), true)?,
            oversubscribed: strs(v.get("oversubscribed"))?,
            jobs,
        })
    }
}

// ------------------------------------------------------------------ receipt

/// A job's phase and grant generation, as a receipt compares them.
pub type Standing = (Phase, Option<u64>);

/// One job's phase change since the replaced receipt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub job: u64,
    /// `None` when the job was not in the replaced receipt.
    pub from: Option<Standing>,
    /// `None` when the job is no longer read.
    pub to: Option<Standing>,
}

/// The slot receipt: the single record naming the current grant accounting.
#[derive(Debug, Clone, PartialEq)]
pub struct GrantReceipt {
    pub owner: String,
    pub at: f64,
    /// Version of the receipt this one replaces; `None` for the first.
    pub previous: Option<u64>,
    pub read_seq: u64,
    /// SHA-256 of the canonical accounting.
    pub digest: String,
    pub accounting: Accounting,
    pub changes: Vec<Change>,
}

fn write_standing(w: &mut Writer, s: &Option<Standing>) {
    match s {
        Some((phase, generation)) => {
            w.open('{');
            w.key("phase");
            w.str(phase.name());
            w.key("generation");
            write_opt(w, *generation);
            w.close('}');
        }
        None => w.raw("null"),
    }
}

fn parse_standing(v: &Value) -> Option<Option<Standing>> {
    match v {
        Value::Null => Some(None),
        v => Some(Some((
            Phase::parse(v.get("phase").str()?)?,
            match v.get("generation") {
                Value::Null => None,
                g => Some(g.count()?),
            },
        ))),
    }
}

impl GrantReceipt {
    /// Deterministic record bytes of the receipt.
    pub fn canonical(&self) -> String {
        let mut w = Writer::default();
        w.open('{');
        w.key("protocol");
        w.str(GRANTS_PROTOCOL);
        w.key("owner");
        w.str(&self.owner);
        w.key("at");
        w.num(self.at);
        w.key("previous");
        write_opt(&mut w, self.previous);
        w.key("read_seq");
        w.int(self.read_seq);
        w.key("digest");
        w.str(&self.digest);
        w.key("accounting");
        self.accounting.write(&mut w);
        w.key("changes");
        w.open('[');
        for c in &self.changes {
            w.item();
            w.open('{');
            w.key("job");
            w.int(c.job);
            w.key("from");
            write_standing(&mut w, &c.from);
            w.key("to");
            write_standing(&mut w, &c.to);
            w.close('}');
        }
        w.close(']');
        w.close('}');
        w.out
    }

    // The digest covers only accounting. An initial receipt introduces every
    // job. Without the predecessor we can check each reported destination
    // but cannot reconstruct which jobs changed on an advance.
    fn changes_match_accounting(&self) -> bool {
        let jobs = &self.accounting.jobs;
        if !jobs.is_sorted_by(|a, b| a.job < b.job)
            || !self.changes.is_sorted_by(|a, b| a.job < b.job)
        {
            return false;
        }
        if self.previous.is_none() {
            return self.changes.len() == jobs.len()
                && self.changes.iter().zip(jobs).all(|(change, job)| {
                    change.job == job.job
                        && change.from.is_none()
                        && change.to == Some((job.phase, job.generation))
                });
        }
        self.changes.iter().all(|change| {
            let current = jobs
                .binary_search_by_key(&change.job, |job| job.job)
                .ok()
                .map(|i| (jobs[i].phase, jobs[i].generation));
            change.from != change.to && change.to == current
        })
    }

    /// Decode a resident receipt, refusing any other protocol, a non-canonical
    /// form, a digest mismatch, inconsistent free slots or oversubscribed
    /// resources, or changes that contradict the job accounting.
    pub fn parse(bytes: &[u8]) -> Result<Self, GrantError> {
        if bytes.len() > MAX_RECEIPT_BYTES {
            return Err(GrantError::ReceiptTooLarge);
        }
        let bad = GrantError::MalformedReceipt;
        let value = json::parse(bytes).map_err(bad)?;
        if value.get("protocol").str() != Some(GRANTS_PROTOCOL) {
            return Err(GrantError::ProtocolMismatch);
        }
        let owner = value
            .get("owner")
            .str()
            .ok_or(bad("receipt names no owner"))?
            .to_string();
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
        let read_seq = value
            .get("read_seq")
            .count()
            .filter(|n| *n > 0)
            .ok_or(bad("receipt read sequence is invalid"))?;
        let digest = value
            .get("digest")
            .str()
            .filter(|d| native::is_hex64(d))
            .ok_or(bad("receipt digest is invalid"))?
            .to_string();
        let accounting =
            Accounting::parse(value.get("accounting")).ok_or(bad("receipt accounting"))?;
        let changes = match value.get("changes") {
            Value::Arr(items) => items
                .iter()
                .map(|c| {
                    Some(Change {
                        job: c.get("job").count()?,
                        from: parse_standing(c.get("from"))?,
                        to: parse_standing(c.get("to"))?,
                    })
                })
                .collect::<Option<Vec<_>>>()
                .ok_or(bad("receipt changes"))?,
            _ => return Err(bad("receipt changes")),
        };
        if accounting.digest() != digest {
            return Err(GrantError::DigestMismatch);
        }
        let receipt = Self {
            owner,
            at,
            previous,
            read_seq,
            digest,
            accounting,
            changes,
        };
        if receipt.canonical().as_bytes() != bytes {
            return Err(bad("receipt is not in canonical form"));
        }
        let accounting = &receipt.accounting;
        let a = &accounting.agents;
        if a.free != free_agent_slots(a.configured, a.external, a.occupied_agent_slots) {
            return Err(bad("inconsistent free agent slot count"));
        }
        if !oversubscribed_resources(&accounting.measured, &accounting.configured)
            .eq(&accounting.oversubscribed)
        {
            return Err(bad("inconsistent oversubscribed resources"));
        }
        if !receipt.changes_match_accounting() {
            return Err(bad("inconsistent job changes"));
        }
        Ok(receipt)
    }
}

/// Per-job phase changes from one accounting to the next, in job-key order.
pub fn changes(from: Option<&Accounting>, to: &Accounting) -> Vec<Change> {
    let standing = |a: &Accounting| -> BTreeMap<u64, Standing> {
        a.jobs
            .iter()
            .map(|j| (j.job, (j.phase, j.generation)))
            .collect()
    };
    let before = from.map(standing).unwrap_or_default();
    let after = standing(to);
    let ids: BTreeSet<u64> = before.keys().chain(after.keys()).copied().collect();
    ids.into_iter()
        .filter_map(|job| {
            let (from, to) = (before.get(&job).copied(), after.get(&job).copied());
            (from != to).then_some(Change { job, from, to })
        })
        .collect()
}

/// How a plan treats the slot receipt.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum GrantTransition {
    /// No receipt was resident; the receipt namespace must hold none. The new
    /// receipt names no predecessor, even when its accounting equals that of a
    /// receipt that was lost.
    Initial,
    /// The owner's receipt at `version` for clock `from` is replaced.
    Advance { from: f64, version: u64 },
    /// The resident receipt at `version` already records this accounting;
    /// nothing is written. Equal accounting alone is not enough: the receipt
    /// itself must still be resident.
    Current { version: u64 },
}

/// One guarded slot receipt publication.
#[derive(Debug, Clone, PartialEq)]
pub struct GrantPlan {
    pub transition: GrantTransition,
    /// Receipt namespace the plan guards and writes.
    pub namespace: String,
    pub guards: Vec<Guard>,
    pub puts: Vec<Put>,
    /// The receipt that is current once the plan is confirmed.
    pub receipt: GrantReceipt,
}

impl GrantPlan {
    /// True when the accounting is already resident and nothing is committed.
    pub fn is_current(&self) -> bool {
        matches!(self.transition, GrantTransition::Current { .. })
    }

    /// Exact bus v2 `POST /v2/tx` body; `None` for a current plan.
    pub fn transaction(&self, lease: Option<&LeaseGuard>) -> Option<String> {
        (!self.is_current()).then(|| native::transaction(&self.guards, &self.puts, lease))
    }
}

/// Plan the guarded publication of a snapshot's accounting.
///
/// `prior` is the host's read of the receipt key (`None` when absent). The
/// same snapshot and prior always yield identical bytes, and an accounting
/// identical to the resident one plans [`GrantTransition::Current`] whatever
/// the clock.
///
/// Only a surviving resident receipt can make a plan current. With `prior`
/// `None` an identical accounting plans [`GrantTransition::Initial`] guarded
/// [`Expected::Absent`]: the new receipt has no `previous` version, its
/// `changes` start every job from nothing, and the plan is refused with
/// [`GrantError::ReceiptTooLarge`] when the receipt's canonical bytes exceed
/// [`MAX_RECEIPT_BYTES`].
pub fn plan(
    binding: &GrantBinding,
    snapshot: &GrantSnapshot,
    prior: Option<&Record>,
) -> Result<GrantPlan, GrantError> {
    if snapshot.binding.source_namespace() != binding.source_namespace()
        || snapshot.binding.contract() != binding.contract()
    {
        return Err(GrantError::InvalidBinding(
            "snapshot was accounted under a different binding",
        ));
    }
    let ns = binding.receipt_namespace();
    let digest = snapshot.accounting.digest();
    let resident = match prior {
        None => {
            if snapshot.binding != *binding {
                return Err(GrantError::InvalidBinding(
                    "snapshot was accounted under a different binding",
                ));
            }
            None
        }
        Some(record) => {
            if record.namespace != ns || record.key != GRANTS_RECEIPT_KEY {
                return Err(GrantError::ForeignRecord {
                    namespace: record.namespace.clone(),
                    key: record.key.clone(),
                });
            }
            if record.version == 0 {
                return Err(GrantError::ZeroVersion {
                    namespace: record.namespace.clone(),
                    key: record.key.clone(),
                });
            }
            let receipt = GrantReceipt::parse(&record.value)?;
            if receipt.owner != binding.owner() {
                return Err(GrantError::ForeignOwner(receipt.owner));
            }
            if snapshot.binding != *binding {
                return Err(GrantError::InvalidBinding(
                    "snapshot was accounted under a different binding",
                ));
            }
            if receipt.digest == digest {
                return Ok(GrantPlan {
                    transition: GrantTransition::Current {
                        version: record.version,
                    },
                    namespace: ns.into(),
                    guards: Vec::new(),
                    puts: Vec::new(),
                    receipt,
                });
            }
            if receipt.at >= snapshot.at {
                return Err(GrantError::StaleOrRepeated {
                    resident: receipt.at,
                    at: snapshot.at,
                });
            }
            if snapshot.read_seq < receipt.read_seq {
                return Err(GrantError::StaleReadSequence {
                    resident: receipt.read_seq,
                    read_seq: snapshot.read_seq,
                });
            }
            Some((receipt, record.version))
        }
    };
    let (transition, expected, previous) = match &resident {
        None => (GrantTransition::Initial, Expected::Absent, None),
        Some((r, version)) => (
            GrantTransition::Advance {
                from: r.at,
                version: *version,
            },
            Expected::Version(*version),
            Some(*version),
        ),
    };
    let receipt = GrantReceipt {
        owner: binding.owner().into(),
        at: snapshot.at,
        previous,
        read_seq: snapshot.read_seq,
        digest,
        changes: changes(
            resident.as_ref().map(|(r, _)| &r.accounting),
            &snapshot.accounting,
        ),
        accounting: snapshot.accounting.clone(),
    };
    let value = receipt.canonical().into_bytes();
    if value.len() > MAX_RECEIPT_BYTES {
        return Err(GrantError::ReceiptTooLarge);
    }
    GrantReceipt::parse(&value)?;
    let source_ns = binding.source_namespace();
    let contract = binding.contract();
    let mut guards = vec![Guard {
        namespace: ns.into(),
        key: GRANTS_RECEIPT_KEY.into(),
        expected,
    }];
    if snapshot.accounting.capacity_version == 0 {
        return Err(GrantError::ZeroVersion {
            namespace: source_ns.into(),
            key: contract.capacity_key.clone(),
        });
    }
    guards.push(Guard {
        namespace: source_ns.into(),
        key: contract.capacity_key.clone(),
        expected: Expected::Version(snapshot.accounting.capacity_version),
    });
    for j in &snapshot.accounting.jobs {
        let ticket_key = format!("{}{}", contract.ticket_prefix, j.job);
        if j.versions.ticket == 0 {
            return Err(GrantError::ZeroVersion {
                namespace: source_ns.into(),
                key: ticket_key,
            });
        }
        guards.push(Guard {
            namespace: source_ns.into(),
            key: ticket_key,
            expected: Expected::Version(j.versions.ticket),
        });
        if let Some(v) = j.versions.launch {
            let launch_key = format!("{}{}", contract.launch_prefix, j.job);
            if v == 0 {
                return Err(GrantError::ZeroVersion {
                    namespace: source_ns.into(),
                    key: launch_key,
                });
            }
            guards.push(Guard {
                namespace: source_ns.into(),
                key: launch_key,
                expected: Expected::Version(v),
            });
        }
        if let Some(v) = j.versions.custody {
            let custody_key = format!("{}{}", contract.custody_prefix, j.job);
            if v == 0 {
                return Err(GrantError::ZeroVersion {
                    namespace: source_ns.into(),
                    key: custody_key,
                });
            }
            guards.push(Guard {
                namespace: source_ns.into(),
                key: custody_key,
                expected: Expected::Version(v),
            });
        }
    }
    Ok(GrantPlan {
        transition,
        namespace: ns.into(),
        guards,
        puts: vec![Put {
            namespace: ns.into(),
            key: GRANTS_RECEIPT_KEY.into(),
            value,
        }],
        receipt,
    })
}

/// Confirm a plan from the commit's versions and the host's readback of the
/// receipt key. A current plan commits nothing and confirms only while the
/// resident receipt still reads back at its version with identical bytes.
pub fn confirm(
    plan: &GrantPlan,
    committed: &[u64],
    readback: &[Record],
) -> Result<GrantReceipt, GrantError> {
    let replaced = match plan.transition {
        GrantTransition::Initial => None,
        GrantTransition::Advance { version, .. } => Some(version),
        GrantTransition::Current { version } => {
            let expected = plan.receipt.canonical().into_bytes();
            let ok = committed.is_empty()
                && readback.len() == 1
                && readback[0].namespace == plan.namespace
                && readback[0].key == GRANTS_RECEIPT_KEY
                && readback[0].version == version
                && readback[0].value == expected;
            return if ok {
                Ok(plan.receipt.clone())
            } else if committed.is_empty() {
                Err(GrantError::ReadbackMismatch(GRANTS_RECEIPT_KEY.into()))
            } else {
                Err(GrantError::CommitMismatch)
            };
        }
    };
    native::check_commit(&plan.puts, committed, readback, replaced).map_err(|f| match f {
        CommitFault::Versions => GrantError::CommitMismatch,
        CommitFault::Readback(key) => GrantError::ReadbackMismatch(key),
    })?;
    Ok(plan.receipt.clone())
}
