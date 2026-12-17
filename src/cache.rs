//! One in-process cache per binding. The host publishes a versioned input cut
//! covering external pool measurements, membership, clock and validity in its
//! stage namespace. Readers share that revision until a source changes or
//! the pass expires. No timer, polling worker or per-agent decode is needed.

use crate::deadline::{Clock, WeeklySnapshot};
use crate::native::{
    self, Acquisition, BindError, Binding, CallerAcquisition, CallerSnapshot, Expected, Guard,
    Plan, PublishError, Record,
};
use crate::stage::{self, Snapshot};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// Records read at one revision. The host sets the exclusive pass expiry to
/// its shortest policy, inventory or measurement lifetime.
pub struct PassRecords {
    pub revision: u64,
    pub clock: Clock,
    pub valid_until_us: u64,
    pub stage: Acquisition,
    pub caller: CallerAcquisition,
    /// When present, the host used these horizons to produce the pool measurements.
    pub weekly: Option<WeeklySnapshot>,
}

/// A shared historical pass. For decisions call `plan` with current time and
/// submit its source guards atomically. Holding an Arc preserves the historical
/// data even after a newer revision is loaded.
#[derive(Debug)]
pub struct CachedPass {
    binding: Binding,
    revision: u64,
    revision_key: String,
    latest: Arc<AtomicU64>,
    clock: Clock,
    valid_until_us: u64,
    source_fresh_until_s: f64,
    pub stage: Snapshot,
    pub caller: CallerSnapshot,
    pub weekly: Option<WeeklySnapshot>,
}

impl CachedPass {
    fn bind(
        binding: &Binding,
        revision_key: &str,
        records: PassRecords,
        latest: Arc<AtomicU64>,
    ) -> Result<Self, BindError> {
        let clock = records.clock;
        // No clock following acquisition can meet an exclusive expiry at or before
        // its upper bound. Refuse admission so the same revision stays retryable.
        if records.valid_until_us <= clock.upper_us() {
            return Err(BindError::InvalidClock);
        }
        if records.stage.at != clock.stage_seconds() || records.caller.at != records.stage.at {
            return Err(BindError::InvalidClock);
        }
        if let Some(w) = &records.weekly
            && (w.clock() != clock || !w.matches_pass(binding, records.stage.at))
        {
            return Err(BindError::InvalidBinding(
                "weekly data belongs to another pass",
            ));
        }
        let input = native::bind(binding, &records.stage)?;
        let caller = native::caller_snapshot(binding, &records.caller)?;
        let source_fresh_until_s = [
            input.before.quota,
            input.before.rotation,
            input.before.demand,
        ]
        .into_iter()
        .flatten()
        .map(|a| a.until + stage::FRESHNESS_S)
        .fold(caller.sampled + native::CALLER_FRESHNESS_S, f64::min);
        let stage = stage::produce(&input)?;
        // Admit only weekly evidence that planning accepts, so the revision stays retryable.
        if let Some(w) = &records.weekly
            && !native::weekly_profiles_bound(&stage, &caller, w)
        {
            return Err(BindError::InvalidBinding("unbound weekly profile"));
        }
        // Source freshness is inclusive, but no clock following acquisition can
        // recover coverage already stale at it. Refuse admission so the same
        // revision stays retryable with corrected evidence.
        if clock.stage_seconds() > source_fresh_until_s {
            return Err(BindError::InvalidClock);
        }
        // Receipt::parse reads these versions as counts. A wider store
        // version is valid for a revision guard but cannot enter the receipt.
        if stage
            .versions
            .values()
            .chain(std::iter::once(&caller.version))
            .any(|&v| crate::json::Value::UInt(v).count().is_none())
        {
            return Err(BindError::InvalidBinding(
                "coverage version exceeds receipt range",
            ));
        }
        // Size the same canonical stage as the planner, including weekly
        // evidence. Incomplete snapshots retain their existing gap diagnostics.
        if stage.is_complete() {
            let evidence = records.weekly.as_ref().map(WeeklySnapshot::canonical);
            if stage.canonical_with_weekly(evidence.as_deref()).len() > native::MAX_STAGE_BYTES {
                return Err(BindError::InvalidBinding("stage exceeds the receipt bound"));
            }
        }
        Ok(Self {
            binding: binding.clone(),
            revision: records.revision,
            revision_key: revision_key.into(),
            latest,
            clock,
            valid_until_us: records.valid_until_us,
            source_fresh_until_s,
            stage,
            caller,
            weekly: records.weekly,
        })
    }

    fn valid_at(&self, now: Clock) -> bool {
        now.follows(self.clock)
            && now.upper_us() < self.valid_until_us
            && now.stage_seconds() <= self.source_fresh_until_s
            && self.weekly.as_ref().is_none_or(|w| w.valid_at(now))
    }

    pub fn plan(&self, prior: Option<&Record>, now: Clock) -> Result<Plan, PublishError> {
        if self.latest.load(Ordering::Acquire) != self.revision {
            return Err(PublishError::PassReplaced);
        }
        if !self.valid_at(now) {
            return Err(PublishError::CallerClock);
        }
        let mut plan = if let Some(w) = &self.weekly {
            native::plan_pass(
                &self.binding,
                &self.stage,
                &self.caller,
                prior,
                Some((w, now)),
            )?
        } else {
            native::plan(&self.binding, &self.stage, &self.caller, prior)?
        };
        plan.guards.push(Guard {
            namespace: self.binding.stage_namespace().into(),
            key: self.revision_key.clone(),
            expected: Expected::Version(self.revision),
        });
        Ok(plan)
    }
}

pub struct PassCache {
    binding: Binding,
    revision_key: String,
    entry: Mutex<Option<Arc<CachedPass>>>,
    latest: Arc<AtomicU64>,
}

impl PassCache {
    /// The revision key in the stage namespace supplies the version passed to
    /// `get_or_load`. It must cover all inputs that lack their own source guard.
    pub fn new(binding: Binding, revision_key: &str) -> Result<Self, BindError> {
        if revision_key.is_empty() || revision_key == native::RECEIPT_KEY {
            return Err(BindError::InvalidBinding("invalid pass revision key"));
        }
        Ok(Self {
            binding,
            revision_key: revision_key.to_owned(),
            entry: Mutex::new(None),
            latest: Arc::new(AtomicU64::new(0)),
        })
    }

    /// Supply the currently witnessed input revision on every call. Exactly
    /// one reader loads a successful revision. After a failed refresh the same
    /// revision can retry, and older readers can never restore the old entry.
    /// The loader runs under the cache lock and must not re-enter this cache.
    pub fn get_or_load(
        &self,
        revision: u64,
        now: Clock,
        load: impl FnOnce(&Binding) -> Result<PassRecords, BindError>,
    ) -> Result<Arc<CachedPass>, BindError> {
        let mut entry = self.entry.lock().unwrap_or_else(|poisoned| {
            self.entry.clear_poison();
            poisoned.into_inner()
        });
        let latest = self.latest.load(Ordering::Relaxed);
        if revision == 0 || revision < latest {
            return Err(BindError::CallerMoved);
        }
        if revision != latest {
            self.latest.store(revision, Ordering::Release);
            *entry = None;
        }
        if entry.is_none() {
            let records = load(&self.binding)?;
            if records.revision != revision {
                return Err(BindError::CallerMoved);
            }
            *entry = Some(Arc::new(CachedPass::bind(
                &self.binding,
                &self.revision_key,
                records,
                self.latest.clone(),
            )?));
        }
        let pass = entry.as_ref().expect("pass initialized above");
        if !pass.valid_at(now) {
            return Err(BindError::InvalidClock);
        }
        Ok(Arc::clone(pass))
    }
}
