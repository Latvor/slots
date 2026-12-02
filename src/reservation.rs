//! Conditional updates to one occupied-slot counter. Bounds apply to the
//! result of the operation, inclusively. A host adapter binds one resource
//! and submits one operation to its atomic counter owner. Callers own grant
//! identity and settlement. Reconcile an uncertain remote effect by request
//! identity before issuing another increment or decrement.

use crate::native::{self, Expected, Guard, Put, Record};
use std::convert::Infallible;
use std::num::NonZeroU32;
use std::sync::atomic::{AtomicU32, Ordering};

pub const FETCH_ADD_IF_LE: &str = "FETCH_ADD_IF_LE";
pub const FETCH_SUB_IF_GE: &str = "FETCH_SUB_IF_GE";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operation {
    FetchAddIfLe { amount: NonZeroU32, ceiling: u32 },
    FetchSubIfGe { amount: NonZeroU32, floor: u32 },
}

impl Operation {
    pub fn name(self) -> &'static str {
        match self {
            Self::FetchAddIfLe { .. } => FETCH_ADD_IF_LE,
            Self::FetchSubIfGe { .. } => FETCH_SUB_IF_GE,
        }
    }

    fn replacement(self, old: u32) -> Option<u32> {
        match self {
            Self::FetchAddIfLe { amount, ceiling } => {
                old.checked_add(amount.get()).filter(|v| *v <= ceiling)
            }
            Self::FetchSubIfGe { amount, floor } => {
                old.checked_sub(amount.get()).filter(|v| *v >= floor)
            }
        }
    }

    /// Conditional request for a host with the Membus atomic KV POST capability.
    /// Bind a stable X-Membus-Idempotency-Key to this logical operation.
    pub fn atomic_body(self) -> String {
        match self {
            Self::FetchAddIfLe { amount, ceiling } => format!(
                r#"{{"op":"fetch_add","amount":{amount},"max_cap":{ceiling},"ack":"Flush"}}"#
            ),
            Self::FetchSubIfGe { amount, floor } => format!(
                r#"{{"op":"fetch_sub","amount":{amount},"min_floor":{floor},"ack":"Flush"}}"#
            ),
        }
    }

    /// Plan the same operation through the published v2 guarded transaction
    /// interface. A proved missing counter starts at zero. The resident version
    /// serializes independent agents. After a version conflict, read and plan
    /// again. After an uncertain write, replay the exact original transaction
    /// with the original idempotency key before considering another operation.
    pub fn plan(
        self,
        namespace: &str,
        key: &str,
        resident: Option<&Record>,
    ) -> Result<Decision, &'static str> {
        if namespace.is_empty() || key.is_empty() {
            return Err("missing counter address");
        }
        let (previous, expected) = match resident {
            Some(r) if r.namespace == namespace && r.key == key && r.version > 0 => {
                let old = std::str::from_utf8(&r.value)
                    .ok()
                    .and_then(|s| s.parse::<u32>().ok())
                    .ok_or("counter outside slot range")?;
                (old, Expected::Version(r.version))
            }
            Some(_) => return Err("counter record at wrong location or version"),
            None => (0, Expected::Absent),
        };
        let Some(next) = self.replacement(previous) else {
            return Ok(Decision::Refused { observed: previous });
        };
        Ok(Decision::Apply(CounterUpdate {
            previous,
            guard: Guard {
                namespace: namespace.into(),
                key: key.into(),
                expected,
            },
            put: Put {
                namespace: namespace.into(),
                key: key.into(),
                value: next.to_string().into_bytes(),
            },
        }))
    }
}

#[derive(Debug)]
pub enum Decision {
    Apply(CounterUpdate),
    Refused { observed: u32 },
}

#[derive(Debug)]
pub struct CounterUpdate {
    pub previous: u32,
    guard: Guard,
    put: Put,
}

impl CounterUpdate {
    /// Pass the current receipt and all source/eligibility fences used to choose
    /// the ceiling. They are checked in the same commit as the counter update.
    pub fn transaction(&self, prerequisites: &[Guard]) -> String {
        let mut guards = vec![self.guard.clone()];
        guards.extend_from_slice(prerequisites);
        native::transaction(&guards, std::slice::from_ref(&self.put), None)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Applied { previous: u32 },
    Refused { observed: u32 },
}

/// Implement once per shared counter backend. A transport failure is distinct
/// from a refused bound. Each invocation must be linearizable for that resource.
pub trait ReservationHook {
    type Error;
    fn apply(&self, op: Operation) -> Result<Outcome, Self::Error>;

    fn reserve(&self, amount: NonZeroU32, ceiling: u32) -> Result<Outcome, Self::Error> {
        self.apply(Operation::FetchAddIfLe { amount, ceiling })
    }

    fn release(&self, amount: NonZeroU32, floor: u32) -> Result<Outcome, Self::Error> {
        self.apply(Operation::FetchSubIfGe { amount, floor })
    }
}

/// All threads sharing this counter participate in the same reservation bound.
impl ReservationHook for AtomicU32 {
    type Error = Infallible;

    fn apply(&self, op: Operation) -> Result<Outcome, Infallible> {
        let mut observed = self.load(Ordering::Acquire);
        loop {
            let Some(next) = op.replacement(observed) else {
                return Ok(Outcome::Refused { observed });
            };
            match self.compare_exchange_weak(observed, next, Ordering::AcqRel, Ordering::Acquire) {
                Ok(previous) => return Ok(Outcome::Applied { previous }),
                Err(current) => observed = current,
            }
        }
    }
}
