//! Weekly pacing evidence read from a configured Membus v2 quota namespace.
//! The host supplies one consistent read of each member's observation and head,
//! and a UTC interval proved by its clock owner (including continuity after restart).
//! Only the owner sets or retires a head. A horizon is an input to the existing
//! weekly capacity calculation. It does not grant capacity or change a physical reset.

use crate::json::{Value, Writer};
use crate::wire::{self, BindError, Binding, Expected, Guard, Record};
use std::collections::{BTreeMap, BTreeSet};

const FRESH_US: u64 = 300_000_000;
const HOUR_US: f64 = 3_600_000_000.0;
const HEAD_PREFIX: &str = "temp_deadline_override/v1/head/";

/// Inclusive, trusted Unix microsecond bounds. An unavailable clock cannot bind a pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Clock {
    lo: u64,
    hi: u64,
}

impl Clock {
    pub fn new(lo: u64, hi: u64) -> Result<Self, BindError> {
        if lo > hi || hi > i64::MAX as u64 {
            return Err(BindError::InvalidClock);
        }
        Ok(Self { lo, hi })
    }

    pub fn upper_us(self) -> u64 {
        self.hi
    }

    /// Compatibility clock for the existing stage and caller inputs.
    pub fn stage_seconds(self) -> f64 {
        self.hi as f64 / 1_000_000.0
    }

    pub(crate) fn follows(self, prior: Self) -> bool {
        self.lo >= prior.lo && self.hi >= prior.hi
    }
}

/// Unpadded base64url of the canonical UTF-8 JSON member tuple.
pub fn member_key(backend: &str, incarnation: &str) -> Result<String, BindError> {
    if [backend, incarnation]
        .iter()
        .any(|s| s.is_empty() || s.len() > 256 || s.chars().any(char::is_control))
    {
        return Err(BindError::InvalidBinding("invalid weekly member identity"));
    }
    let mut w = Writer::default();
    w.open('[');
    for part in [backend, incarnation, "seven_day"] {
        w.item();
        w.str(part);
    }
    w.close(']');
    let alphabet = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut encoded = String::new();
    for chunk in w.out.as_bytes().chunks(3) {
        let mut bits = u32::from(chunk[0]) << 16;
        if let Some(&b) = chunk.get(1) {
            bits |= u32::from(b) << 8;
        }
        if let Some(&b) = chunk.get(2) {
            bits |= u32::from(b);
        }
        for shift in [18, 12, 6, 0].into_iter().take(chunk.len() + 1) {
            encoded.push(alphabet[((bits >> shift) & 63) as usize] as char);
        }
    }
    Ok(encoded)
}

/// The catalog maps a profile to this immutable member. `head: None` means a
/// successful read of the exact head key proved absence at the observation cut.
pub struct WeeklyRead<'a> {
    pub profile: &'a str,
    pub backend: &'a str,
    pub incarnation: &'a str,
    pub observation: &'a Record,
    pub head: Option<&'a Record>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WeeklyHorizon {
    pub member: String,
    pub observation_version: u64,
    pub observation_sequence: u64,
    pub generation: u64,
    pub head_version: Option<u64>,
    pub override_id: Option<String>,
    pub raw_reset_us: u64,
    pub effective_deadline_us: u64,
    pub override_active: bool,
    /// Earliest exclusive read-time boundary.
    pub valid_until_us: u64,
}

/// Immutable, profile-keyed projection for one producer pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WeeklySnapshot {
    namespace: String,
    clock: Clock,
    windows: BTreeMap<String, WeeklyHorizon>,
    valid_until_us: u64,
}

fn uint(v: &Value, field: &str, r: &Record) -> Result<u64, BindError> {
    v.get(field)
        .uint()
        .ok_or_else(|| wire::malformed(r, "expected an unsigned integer"))
}

fn timestamp(v: &Value, field: &str, r: &Record) -> Result<u64, BindError> {
    let us = uint(v, field, r)?;
    if us > i64::MAX as u64 {
        return Err(wire::malformed(
            r,
            "timestamp exceeds signed microseconds",
        ));
    }
    Ok(us)
}

fn digest<'a>(v: &'a Value, field: &str, r: &Record) -> Result<&'a str, BindError> {
    v.get(field)
        .str()
        .filter(|s| wire::is_hex64(s))
        .ok_or_else(|| wire::malformed(r, "invalid source digest"))
}

fn member_record(
    r: &Record,
    ns: &str,
    key: &str,
    read: &WeeklyRead<'_>,
) -> Result<Value, BindError> {
    if r.namespace != ns || r.key != key {
        return Err(BindError::Foreign {
            namespace: r.namespace.clone(),
            key: r.key.clone(),
        });
    }
    let value = wire::decode(r)?;
    let member = value.get("member");
    if value.get("v").uint() != Some(1)
        || !matches!(member, Value::Arr(a) if a.len() == 3 &&
        a[0].str() == Some(read.backend) && a[1].str() == Some(read.incarnation) && a[2].str() == Some("seven_day"))
    {
        return Err(wire::malformed(r, "wrong weekly protocol or member"));
    }
    Ok(value)
}

fn resolve(ns: &str, clock: Clock, read: &WeeklyRead<'_>) -> Result<WeeklyHorizon, BindError> {
    let member = member_key(read.backend, read.incarnation)?;
    let row = read.observation;
    let obs = member_record(row, ns, &format!("window/v1/{member}"), read)?;
    for field in ["source_id", "source_cursor"] {
        if obs.get(field).str().is_none_or(str::is_empty) {
            return Err(wire::malformed(row, "missing ordered observation source"));
        }
    }
    let observed = timestamp(&obs, "observed_at", row)?;
    let reset = timestamp(&obs, "observed_resets_at", row)?;
    if obs.get("quality").str() != Some("known")
        || observed > clock.lo
        || clock.hi - observed > FRESH_US
        || reset <= clock.hi
    {
        return Err(wire::malformed(
            row,
            "weekly observation unavailable at this clock",
        ));
    }
    let raw_digest = digest(&obs, "raw_digest", row)?;
    let mut horizon = WeeklyHorizon {
        member,
        observation_version: row.version,
        observation_sequence: uint(&obs, "obs_seq", row)?,
        generation: uint(&obs, "reset_generation", row)?,
        head_version: None,
        override_id: None,
        raw_reset_us: reset,
        effective_deadline_us: reset,
        override_active: false,
        valid_until_us: reset.min(observed + FRESH_US + 1),
    };
    let Some(row) = read.head else {
        return Ok(horizon);
    };
    let head = member_record(row, ns, &format!("{HEAD_PREFIX}{}", horizon.member), read)?;
    let id = head
        .get("override_id")
        .str()
        .filter(|s| {
            s.len() == 36
                && s.bytes().enumerate().all(|(i, b)| {
                    if matches!(i, 8 | 13 | 18 | 23) {
                        b == b'-'
                    } else {
                        b.is_ascii_hexdigit()
                    }
                })
        })
        .ok_or_else(|| wire::malformed(row, "invalid override ID"))?;
    let armed = match (head.get("state").str(), head.get("terminal_event_id")) {
        (Some("armed"), Value::Null) if head.has("terminal_event_id") => true,
        (Some("retired"), Value::Str(event)) if !event.is_empty() => false,
        _ => return Err(wire::malformed(row, "invalid override state")),
    };
    horizon.head_version = Some(row.version);
    horizon.override_id = Some(id.to_owned());
    if !armed {
        return Ok(horizon);
    }
    let deadline = timestamp(&head, "override_deadline", row)?;
    let set = timestamp(&head, "set_at", row)?;
    let bound_reset = timestamp(&head, "bound_resets_at", row)?;
    let bound_seq = uint(&head, "bound_obs_seq", row)?;
    let bound_gen = uint(&head, "bound_generation", row)?;
    let bound_digest = digest(&head, "bound_raw_digest", row)?;
    if set >= deadline
        || deadline > bound_reset
        || bound_seq > horizon.observation_sequence
        || bound_gen > horizon.generation
        || (bound_seq == horizon.observation_sequence
            && (bound_digest != raw_digest
                || bound_gen != horizon.generation
                || bound_reset != reset))
    {
        return Err(wire::malformed(row, "inconsistent override evidence"));
    }
    if set <= clock.lo
        && clock.hi < deadline
        && bound_reset == reset
        && bound_gen == horizon.generation
    {
        horizon.effective_deadline_us = deadline;
        horizon.valid_until_us = horizon.valid_until_us.min(deadline);
        horizon.override_active = true;
    }
    Ok(horizon)
}

impl WeeklySnapshot {
    pub fn bind(
        binding: &Binding,
        clock: Clock,
        reads: &[WeeklyRead<'_>],
    ) -> Result<Self, BindError> {
        if reads.is_empty() || reads.len() > wire::MAX_ROWS {
            return Err(BindError::InvalidBinding("weekly inputs outside row bound"));
        }
        let ns = binding.quota_namespace();
        let mut members = BTreeSet::new();
        let mut windows = BTreeMap::new();
        let mut valid_until_us = u64::MAX;
        for read in reads {
            if !wire::valid_profile(read.profile) {
                return Err(BindError::InvalidBinding("invalid weekly profile"));
            }
            let horizon = resolve(ns, clock, read)?;
            valid_until_us = valid_until_us.min(horizon.valid_until_us);
            if !members.insert(horizon.member.clone())
                || windows.insert(read.profile.to_owned(), horizon).is_some()
            {
                return Err(BindError::InvalidBinding(
                    "repeated weekly member or profile",
                ));
            }
        }
        Ok(Self {
            namespace: ns.to_owned(),
            clock,
            windows,
            valid_until_us,
        })
    }

    pub fn windows(&self) -> &BTreeMap<String, WeeklyHorizon> {
        &self.windows
    }

    pub fn clock(&self) -> Clock {
        self.clock
    }

    /// Use in the producer's weekly divisor. The native slot producer caps its
    /// divisor to [0.05, 1] hours after resolution. Other windows keep their own inputs.
    pub fn weekly_hours(&self, profile: &str) -> Option<f64> {
        let h = self.windows.get(profile)?;
        Some((h.effective_deadline_us - self.clock.hi) as f64 / HOUR_US)
    }

    /// Denominator for the native slot producer's weekly capacity calculation.
    pub fn slot_capacity_hours(&self, profile: &str) -> Option<f64> {
        self.weekly_hours(profile)
            .map(|hours| hours.clamp(0.05, 1.0))
    }

    pub fn valid_at(&self, clock: Clock) -> bool {
        clock.follows(self.clock) && clock.hi < self.valid_until_us
    }

    pub(crate) fn matches_pass(&self, binding: &Binding, at: f64) -> bool {
        self.namespace == binding.quota_namespace() && self.clock.stage_seconds() == at
    }

    pub fn guards(&self) -> impl Iterator<Item = Guard> + '_ {
        self.windows.values().flat_map(|h| {
            [
                Guard {
                    namespace: self.namespace.clone(),
                    key: format!("window/v1/{}", h.member),
                    expected: Expected::Version(h.observation_version),
                },
                Guard {
                    namespace: self.namespace.clone(),
                    key: format!("{HEAD_PREFIX}{}", h.member),
                    expected: h.head_version.map_or(Expected::Absent, Expected::Version),
                },
            ]
        })
    }

    pub(crate) fn canonical(&self) -> String {
        let mut w = Writer::default();
        self.write_canonical(&mut w);
        w.out
    }

    pub(crate) fn canonical_len(&self) -> usize {
        Writer::measure(|w| self.write_canonical(w))
    }

    fn write_canonical(&self, w: &mut Writer) {
        w.open('{');
        w.key("namespace");
        w.str(&self.namespace);
        w.key("clock_lo_us");
        w.int(self.clock.lo);
        w.key("clock_hi_us");
        w.int(self.clock.hi);
        w.key("valid_until_us");
        w.int(self.valid_until_us);
        w.key("profiles");
        w.open('{');
        for (profile, h) in &self.windows {
            w.key(profile);
            w.open('{');
            w.key("member");
            w.str(&h.member);
            for (name, value) in [
                ("observation_version", h.observation_version),
                ("obs_seq", h.observation_sequence),
                ("reset_generation", h.generation),
                ("raw_reset_us", h.raw_reset_us),
                ("effective_deadline_us", h.effective_deadline_us),
                ("valid_until_us", h.valid_until_us),
            ] {
                w.key(name);
                w.int(value);
            }
            w.key("head_version");
            match h.head_version {
                Some(v) => w.int(v),
                None => w.raw("null"),
            }
            w.key("override_id");
            w.opt_str(h.override_id.as_deref());
            w.key("override_active");
            w.bool(h.override_active);
            w.close('}');
        }
        w.close('}');
        w.close('}');
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn weekly_measurement_matches_materialized_evidence() {
        let mut snapshot = WeeklySnapshot {
            namespace: "quota-\"\\\u{e9}".into(),
            clock: Clock::new(9, 10).unwrap(),
            windows: BTreeMap::new(),
            valid_until_us: 99,
        };
        for (index, version) in [9, 10, 99, 100, (1 << 53) + 1, u64::MAX]
            .into_iter()
            .enumerate()
        {
            let profile = format!("p{index}");
            let present = index % 3 != 0;
            snapshot.windows.insert(
                profile.clone(),
                WeeklyHorizon {
                    member: member_key("backend", &profile).unwrap(),
                    observation_version: version,
                    observation_sequence: version,
                    generation: 1,
                    head_version: present.then_some(version),
                    override_id: present.then(|| "f".repeat(36)),
                    raw_reset_us: 1000,
                    effective_deadline_us: 999,
                    override_active: index % 3 == 1,
                    valid_until_us: 99,
                },
            );
            assert_eq!(snapshot.canonical_len(), snapshot.canonical().len());
        }
    }
}
