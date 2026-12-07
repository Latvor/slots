//! Dependency-free slots native source-window contracts and pure allocation reference.
//!
//! `native` is consumed by `machine-tools/rust-slots-delivery` for typed Membus v2
//! source-window contracts; no files, processes, clocks, or runtime readers live here.
//! Root `Allocator` and `slot_holders` ordered entries represent a retired incumbent
//! caller's objects and remain unadopted in production (see Membus `repo-slots` for
//! candidate wire semantics and migration limits).

use std::collections::{BTreeMap, BTreeSet};

pub mod cache;
pub mod deadline;
pub mod grants;
mod json;
pub mod native;
pub mod reservation;
mod sha256;
pub mod stage;
mod wire;

pub type Parts = Vec<(String, f64)>;
pub type Credits = Vec<(String, f64)>;
pub type Slots = Vec<(String, u64)>;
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
    pub slots: Option<Slots>,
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

fn unique_map<T: Copy>(entries: &[(String, T)]) -> Result<BTreeMap<&str, T>, Error> {
    let mut map = BTreeMap::new();
    for (key, value) in entries {
        if map.insert(key.as_str(), *value).is_some() {
            return Err(Error::DuplicateKey);
        }
    }
    Ok(map)
}

fn norm_zero(v: f64) -> f64 {
    if v == 0.0 { 0.0 } else { v }
}

// Compensate additions before ties-to-even rounding, including decimal-part ties.
fn rounded_total(parts: &[f64]) -> Result<u64, Error> {
    let (mut high, mut low) = (0.0_f64, 0.0_f64);
    for &part in parts {
        if !part.is_finite() || part < 0.0 {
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
    part_vals: &[f64],
    part_index: &BTreeMap<&str, usize>,
    mins: &[(String, u64)],
    order: &[String],
    total: u64,
) -> Vec<u64> {
    let mut slots = vec![0; part_vals.len()];
    let active: BTreeMap<&str, u64> = mins
        .iter()
        .filter(|(key, n)| *n != 0 && part_index.contains_key(key.as_str()))
        .map(|(key, n)| (key.as_str(), *n))
        .collect();
    if active.is_empty() {
        return part_vals.iter().map(|part| part.floor() as u64).collect();
    }
    // Keep explicit order, then lexical unlisted minimums, then stable whole-part order.
    let mut seen = BTreeSet::new();
    let mut sequence: Vec<&str> = Vec::with_capacity(active.len());
    for key in order.iter().map(String::as_str) {
        if active.contains_key(key) && seen.insert(key) {
            sequence.push(key);
        }
    }
    for &key in active.keys() {
        if !seen.contains(key) {
            sequence.push(key);
        }
    }
    let mut allocated: u64 = 0;
    for key in sequence {
        let i = part_index[key];
        let granted = active[key].min(total - allocated);
        slots[i] = granted;
        allocated += granted;
    }
    let mut whole: Vec<_> = (0..part_vals.len()).collect();
    whole.sort_by(|a, b| part_vals[*b].total_cmp(&part_vals[*a]));
    for i in whole {
        let needed = (part_vals[i].floor() as u64).saturating_sub(slots[i]);
        let remaining = total - allocated;
        let add = needed.min(remaining);
        slots[i] += add;
        allocated += add;
    }
    slots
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
    pub fn whole_slots(
        &self,
        parts: Option<&[(String, f64)]>,
        credit: &[(String, f64)],
        mins: &[(String, u64)],
        order: &[String],
    ) -> Result<Allocation, Error> {
        let Some(parts) = parts.filter(|p| !p.is_empty()) else {
            return Ok(Allocation {
                slots: None,
                credit: vec![],
            });
        };
        let mut part_index = BTreeMap::new();
        let mut part_vals = Vec::with_capacity(parts.len());
        for (i, (key, part)) in parts.iter().enumerate() {
            if part_index.insert(key.as_str(), i).is_some() {
                return Err(Error::DuplicateKey);
            }
            part_vals.push(norm_zero(*part));
        }
        let credit_map = unique_map(credit)?;
        let _ = unique_map(mins)?;
        let total = rounded_total(&part_vals)?;
        let mut states = Vec::with_capacity(parts.len());
        let mut credit_vals = Vec::with_capacity(parts.len());
        for (key, _) in parts {
            let c = norm_zero(credit_map.get(key.as_str()).copied().unwrap_or(0.0));
            states.push(state(c)?);
            credit_vals.push(c);
        }
        let legacy = states.iter().all(|s| *s == State::Legacy);
        let base = baseline(&part_vals, &part_index, mins, order, total);
        let used = base
            .iter()
            .try_fold(0_u64, |n, v| n.checked_add(*v))
            .ok_or(Error::InconsistentSpare)?;
        let spare = total.checked_sub(used).ok_or(Error::InconsistentSpare)?;
        let mut selected = vec![false; parts.len()];
        let mut selected_count: u64 = 0;
        let mut protected = vec![false; parts.len()];
        let eligible: Vec<_> = part_vals
            .iter()
            .enumerate()
            .map(|(i, p)| *p > base[i] as f64)
            .collect();
        if spare > 0 && !legacy {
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
                selected[i] = true;
                selected_count += 1;
                protected[i] = true;
            }
        }
        let left = spare - selected_count;
        if left > 0 {
            let mut rank: Vec<_> = (0..parts.len())
                .filter(|&i| !selected[i] && (legacy || eligible[i]))
                .collect();
            let scores: Vec<f64> = (0..parts.len())
                .map(|i| {
                    let raw = if legacy {
                        part_vals[i] - base[i] as f64 + credit_vals[i]
                    } else {
                        let age = match states[i] {
                            State::Waiting(n) => n,
                            _ => 0,
                        };
                        (age as f64 + 1.0) * part_vals[i]
                    };
                    norm_zero(raw)
                })
                .collect();
            rank.sort_by(|a, b| {
                scores[*b]
                    .total_cmp(&scores[*a])
                    .then_with(|| parts[*a].0.cmp(&parts[*b].0))
            });
            if left > rank.len() as u64 {
                return Err(Error::InconsistentSpare);
            }
            for i in rank.into_iter().take(left as usize) {
                selected[i] = true;
            }
        }
        let mut slots = Vec::with_capacity(parts.len());
        let mut new_credit = Vec::with_capacity(parts.len());
        for (i, (key, _)) in parts.iter().enumerate() {
            slots.push((key.clone(), base[i] + u64::from(selected[i])));
            let next = if selected[i] {
                let n = if protected[i] {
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
            slots: Some(slots),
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
pub fn slot_holders(
    instances: &[String],
    parents: &BTreeMap<String, Option<String>>,
    listed: &BTreeSet<String>,
    observations: &BTreeMap<String, StopObservation>,
) -> BTreeMap<String, String> {
    let mut result = BTreeMap::new();
    let mut ancestors = BTreeMap::<&str, Option<&str>>::new();
    let mut path = Vec::new();
    for child in instances {
        if listed.contains(child)
            || observations.get(child) == Some(&StopObservation::ConfirmedStopped)
        {
            continue;
        }
        let mut current = child.as_str();
        let holder = loop {
            if listed.contains(current) {
                break Some(current);
            }
            if let Some(known) = ancestors.get(current) {
                break *known;
            }
            // A repeated node on this unfinished path is an unresolved cycle.
            ancestors.insert(current, None);
            path.push(current);
            let Some(Some(parent)) = parents.get(current) else {
                break None;
            };
            current = parent;
        };
        if let Some(holder) = holder {
            for node in path.drain(..) {
                ancestors.insert(node, Some(holder));
            }
            result.insert(child.clone(), holder.to_owned());
        } else {
            path.clear();
        }
    }
    result
}
