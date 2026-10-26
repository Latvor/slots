//! Pure, unselected allocation candidate. No files, processes, clocks or runtime readers.
//!
//! Ordered entries stand for the existing caller's objects, not JSON arrays. A future
//! binding must preserve object insertion order and the numeric credit object. See
//! REPRESENTATION.md for the explicit candidate wire semantics and migration limits.

use std::collections::{BTreeMap, BTreeSet};

pub type Parts = Vec<(String, f64)>;
pub type Credits = Vec<(String, f64)>;
pub type Seats = Vec<(String, u64)>;
pub type Minimums = Vec<(String, u64)>;

const TAG: u64 = 1024;
const MAX_EXACT: u64 = (1_u64 << 53) - 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    ZeroTenure,
    DuplicateKey,
    InvalidPart,
    InvalidCredit,
    UnrepresentableTotal,
    UnrepresentableAge,
    InconsistentSpare,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Allocation {
    pub seats: Option<Seats>,
    pub credit: Credits,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Legacy,
    Waiting(u64),
    Held(u64),
}

fn state(value: f64) -> Result<State, Error> {
    if !value.is_finite() {
        return Err(Error::InvalidCredit);
    }
    if (-2.0..=2.0).contains(&value) {
        return Ok(State::Legacy);
    }
    let magnitude = value.abs();
    if magnitude.fract() != 0.0 || !(TAG as f64..=MAX_EXACT as f64).contains(&magnitude) {
        return Err(Error::InvalidCredit);
    }
    let count = magnitude as u64 - TAG;
    if value >= 0.0 {
        Ok(State::Waiting(count))
    } else if count != 0 {
        Ok(State::Held(count))
    } else {
        Err(Error::InvalidCredit)
    }
}

fn encode(count: u64, held: bool) -> Result<f64, Error> {
    let magnitude = TAG.checked_add(count).ok_or(Error::UnrepresentableAge)?;
    if magnitude > MAX_EXACT || held && count == 0 {
        return Err(Error::UnrepresentableAge);
    }
    Ok(if held {
        -(magnitude as f64)
    } else {
        magnitude as f64
    })
}

fn unique<T>(entries: &[(String, T)]) -> Result<(), Error> {
    let mut keys = BTreeSet::new();
    if entries.iter().all(|(key, _)| keys.insert(key)) {
        Ok(())
    } else {
        Err(Error::DuplicateKey)
    }
}

fn lookup<T: Copy>(entries: &[(String, T)], key: &str) -> Option<T> {
    entries.iter().find(|(k, _)| k == key).map(|(_, v)| *v)
}

// Compensate additions before ties-to-even rounding, including decimal-part ties.
fn rounded_total(parts: &[(String, f64)]) -> Result<u64, Error> {
    let (mut high, mut low) = (0.0_f64, 0.0_f64);
    for (_, part) in parts {
        if !part.is_finite() || *part < 0.0 {
            return Err(Error::InvalidPart);
        }
        let next = high + part;
        low += if high.abs() >= part.abs() {
            (high - next) + part
        } else {
            (part - next) + high
        };
        high = next;
    }
    let total = (high + low).round_ties_even();
    if !total.is_finite() || !(0.0..=MAX_EXACT as f64).contains(&total) {
        return Err(Error::UnrepresentableTotal);
    }
    Ok(total as u64)
}

fn baseline(
    parts: &[(String, f64)],
    mins: &[(String, u64)],
    order: &[String],
    total: u64,
) -> Vec<u64> {
    let mut seats = vec![0; parts.len()];
    let active: BTreeMap<&str, u64> = mins
        .iter()
        .filter(|(key, n)| *n != 0 && parts.iter().any(|(k, _)| k == key))
        .map(|(key, n)| (key.as_str(), *n))
        .collect();
    if active.is_empty() {
        return parts.iter().map(|(_, part)| part.floor() as u64).collect();
    }
    // Keep explicit order, then lexical unlisted minimums, then stable whole-part order.
    let mut seen = BTreeSet::new();
    let sequence = order
        .iter()
        .map(String::as_str)
        .filter(|key| active.contains_key(key) && seen.insert(*key))
        .chain(
            active
                .keys()
                .copied()
                .filter(|key| !order.iter().any(|k| k.as_str() == *key)),
        );
    for key in sequence {
        let i = parts
            .iter()
            .position(|(k, _)| k == key)
            .expect("active key");
        seats[i] = active[key].min(total - seats.iter().sum::<u64>());
    }
    let mut whole: Vec<_> = (0..parts.len()).collect();
    whole.sort_by(|a, b| parts[*b].1.total_cmp(&parts[*a].1));
    for i in whole {
        let needed = (parts[i].1.floor() as u64).saturating_sub(seats[i]);
        let remaining = total - seats.iter().sum::<u64>();
        seats[i] += needed.min(remaining);
    }
    seats
}

/// No operating default: the caller must explicitly select a positive tenure.
#[derive(Debug, Clone, Copy)]
pub struct Allocator {
    tenure: u32,
}

impl Allocator {
    pub fn new(tenure: u32) -> Result<Self, Error> {
        if tenure == 0 {
            Err(Error::ZeroTenure)
        } else {
            Ok(Self { tenure })
        }
    }

    /// Pure evaluation. Discarding returned credit is a noncommitting preview.
    /// Commit the returned credit only with the caller's actual successful state write.
    /// Repeated minimum-priority keys take effect only at their first occurrence.
    pub fn whole_seats(
        &self,
        parts: Option<&[(String, f64)]>,
        credit: &[(String, f64)],
        mins: &[(String, u64)],
        order: &[String],
    ) -> Result<Allocation, Error> {
        let Some(parts) = parts.filter(|p| !p.is_empty()) else {
            return Ok(Allocation {
                seats: None,
                credit: vec![],
            });
        };
        unique(parts)?;
        unique(credit)?;
        unique(mins)?;
        let total = rounded_total(parts)?;
        let mut states = Vec::with_capacity(parts.len());
        for (key, _) in parts {
            states.push(state(lookup(credit, key).unwrap_or(0.0))?);
        }
        let legacy = states.iter().all(|s| *s == State::Legacy);
        let base = baseline(parts, mins, order, total);
        let used = base
            .iter()
            .try_fold(0_u64, |n, v| n.checked_add(*v))
            .ok_or(Error::InconsistentSpare)?;
        let spare = total.checked_sub(used).ok_or(Error::InconsistentSpare)?;
        let mut selected = BTreeSet::new();
        let mut protected = BTreeSet::new();
        let eligible: Vec<_> = parts
            .iter()
            .enumerate()
            .map(|(i, (_, p))| *p > base[i] as f64)
            .collect();
        if !legacy {
            let mut held: Vec<_> = states
                .iter()
                .enumerate()
                .filter_map(|(i, s)| match s {
                    State::Held(n) if *n < u64::from(self.tenure) && eligible[i] => Some((i, *n)),
                    _ => None,
                })
                .collect();
            // Forced contraction retains older eligible tenures first, with lexical ties.
            held.sort_by(|(a, ac), (b, bc)| bc.cmp(ac).then_with(|| parts[*a].0.cmp(&parts[*b].0)));
            for (i, _) in held
                .into_iter()
                .take(spare.min(parts.len() as u64) as usize)
            {
                selected.insert(i);
                protected.insert(i);
            }
        }
        let mut rank: Vec<_> = (0..parts.len())
            .filter(|i| !selected.contains(i) && (legacy || eligible[*i]))
            .collect();
        let score = |i: usize| {
            if legacy {
                parts[i].1 - base[i] as f64 + lookup(credit, &parts[i].0).unwrap_or(0.0)
            } else {
                let age = match states[i] {
                    State::Waiting(n) => n,
                    _ => 0,
                };
                (age as f64 + 1.0) * parts[i].1
            }
        };
        rank.sort_by(|a, b| {
            score(*b)
                .total_cmp(&score(*a))
                .then_with(|| parts[*a].0.cmp(&parts[*b].0))
        });
        let left = spare - selected.len() as u64;
        if left > rank.len() as u64 {
            return Err(Error::InconsistentSpare);
        }
        selected.extend(rank.into_iter().take(left as usize));
        let mut seats = Vec::with_capacity(parts.len());
        let mut new_credit = Vec::with_capacity(parts.len());
        for (i, (key, _)) in parts.iter().enumerate() {
            seats.push((key.clone(), base[i] + u64::from(selected.contains(&i))));
            let next = if selected.contains(&i) {
                let n = if protected.contains(&i) {
                    match states[i] {
                        State::Held(n) => n + 1,
                        _ => unreachable!(),
                    }
                } else {
                    1
                };
                encode(n, true)?
            } else if eligible[i] {
                let age = match states[i] {
                    State::Waiting(n) => n,
                    _ => 0,
                };
                encode(age.checked_add(1).ok_or(Error::UnrepresentableAge)?, false)?
            } else {
                encode(0, false)?
            };
            new_credit.push((key.clone(), next));
        }
        Ok(Allocation {
            seats: Some(seats),
            credit: new_credit,
        })
    }
}

/// Consumer-side distinctions only. This type authenticates no runtime record.
/// A production binding must translate the canonical runtime owner's confirmed
/// observation; a control Stop or absent process is not ConfirmedStopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopObservation {
    ConfirmedStopped,
    ConfirmedNotStopped,
    Unknown,
    Absent,
}

/// Keys and parent links must already be normalized/resolved by the existing caller.
/// No filesystem normalization or instance/ledger/keepgoing decoding occurs here.
pub fn seat_holders(
    instances: &[String],
    parents: &BTreeMap<String, Option<String>>,
    listed: &BTreeSet<String>,
    observations: &BTreeMap<String, StopObservation>,
) -> BTreeMap<String, String> {
    let mut result = BTreeMap::new();
    for child in instances {
        if listed.contains(child)
            || observations.get(child) == Some(&StopObservation::ConfirmedStopped)
        {
            continue;
        }
        let mut seen = BTreeSet::from([child.as_str()]);
        let mut current = child.as_str();
        while let Some(Some(parent)) = parents.get(current) {
            if !seen.insert(parent.as_str()) {
                break;
            }
            if listed.contains(parent) {
                result.insert(child.clone(), parent.clone());
                break;
            }
            current = parent;
        }
    }
    result
}
