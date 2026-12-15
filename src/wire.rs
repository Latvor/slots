//! Shared native Membus v2 record, binding, guard, and error primitives.

use crate::json::{self, Value};
use crate::stage::{Source, StageError};
use std::fmt;

/// Protocol of every source owner's coverage record.
pub const SOURCE_WINDOW_PROTOCOL: &str = "native-source-window/v1";
/// Largest record value the binding decodes.
pub const MAX_RECORD_BYTES: usize = 1024 * 1024;
/// Most rows any one source may contribute to a bind.
pub const MAX_ROWS: usize = 4096;
/// Maximum UTF-8 byte length of a namespace in the Membus v2 protocol.
pub const MAX_NAMESPACE_BYTES: usize = 256;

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

    pub(crate) fn quota_namespace(&self) -> &str {
        &self.quota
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
    pub(crate) fn row_source(&self, record: &Record) -> Option<Source> {
        Source::ALL.into_iter().find(|s| {
            record.namespace == self.namespace(*s) && record.key.starts_with(Self::row_prefix(*s))
        })
    }

    pub(crate) fn coverage_source(&self, record: &Record) -> Option<Source> {
        Source::ALL.into_iter().find(|s| {
            record.namespace == self.namespace(*s) && record.key == Self::coverage_key(*s)
        })
    }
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

pub(crate) fn is_hex64(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub(crate) fn valid_profile(profile: &str) -> bool {
    !profile.is_empty()
        && profile.len() <= 128
        && profile
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}
