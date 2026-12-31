//! Panic-poison recovery (`I-PC-RETRY`) and clock/expiry discrimination tests
//! for `slots_allocator::cache::PassCache`.
use slots_allocator::cache::{PassCache, PassRecords};
use slots_allocator::deadline::Clock;
use slots_allocator::native::{
    Acquisition, BindError, Binding, CallerAcquisition, PublishError, QUOTA_STATE_COVERAGE_KEY,
    QUOTA_STATE_SOURCE, Record,
};
use slots_allocator::stage::{Pool, Source};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

const AT_US: u64 = 1_796_160_000_000_000;
const QUOTA: &str = "fixture-quota";
const ROTATION: &str = "fixture-rotation";
const DEMAND: &str = "fixture-demand";
const STAGE: &str = "fixture-stage";
const OWNER: &str = "fixture-stage-owner";

fn binding() -> Binding {
    Binding::new(QUOTA, ROTATION, DEMAND, STAGE, OWNER).unwrap()
}

fn clock(at_us: u64) -> Clock {
    Clock::new(at_us, at_us).unwrap()
}

fn coverage(ns: &str, source: Source, at: f64, version: u64) -> Record {
    let val = format!(
        r#"{{"complete":true,"protocol":"native-source-window/v1","rows":0,"since":{},"source":"{}","until":{}}}"#,
        at - source.horizon() - 5.0,
        source.name(),
        at - 2.0
    );
    Record::new(ns, &Binding::coverage_key(source), val, version)
}

fn pass_records(revision: u64, at_us: u64, valid_until_us: u64) -> PassRecords {
    let c = clock(at_us);
    let at = c.stage_seconds();
    let covered = vec![
        coverage(QUOTA, Source::Quota, at, 100 + revision),
        coverage(ROTATION, Source::Rotation, at, 200 + revision),
        coverage(DEMAND, Source::Demand, at, 300 + revision),
    ];
    let qs_cov = Record::new(
        QUOTA,
        QUOTA_STATE_COVERAGE_KEY,
        format!(
            r#"{{"complete":true,"protocol":"native-source-window/v1","rows":1,"since":{},"source":"{QUOTA_STATE_SOURCE}","until":{}}}"#,
            at - 60.0,
            at - 1.0
        ),
        400 + revision,
    );
    let qs_row = Record::new(QUOTA, "state/p1", r#"{"open":true,"profile":"p1"}"#, 500 + revision);
    PassRecords {
        revision,
        clock: c,
        valid_until_us,
        stage: Acquisition {
            at,
            before: covered.clone(),
            rows: Vec::new(),
            after: covered,
            pools: vec![Pool {
                name: "pool-a".into(),
                profiles: vec!["p1".into()],
                capacity: Some(4.0),
                usage: Some(1.0),
            }],
        },
        caller: CallerAcquisition {
            at,
            before: Some(qs_cov.clone()),
            rows: vec![qs_row],
            after: Some(qs_cov),
        },
        weekly: None,
    }
}

#[test]
fn loader_panic_does_not_permanently_poison_passcache_and_allows_same_revision_retry() {
    let cache = PassCache::new(binding(), "inputs").unwrap();
    let calls = AtomicUsize::new(0);

    // First attempt panics inside the host loader.
    let panicked = catch_unwind(AssertUnwindSafe(|| {
        let _ = cache.get_or_load(5, clock(AT_US + 1), |_| {
            calls.fetch_add(1, Ordering::Relaxed);
            panic!("simulated host loader panic");
        });
    }));
    assert!(panicked.is_err());
    assert_eq!(calls.load(Ordering::Relaxed), 1);

    // Retrying at the exact same revision recovers the lock and loads cleanly.
    let pass = cache
        .get_or_load(5, clock(AT_US + 2), |_| {
            calls.fetch_add(1, Ordering::Relaxed);
            Ok(pass_records(5, AT_US, AT_US + 5_000_000))
        })
        .unwrap();
    assert_eq!(calls.load(Ordering::Relaxed), 2);
    assert!(pass.plan(None, clock(AT_US + 3)).is_ok());

    // Subsequent call at the same revision reuses the cached pass without re-invoking load.
    let cached = cache
        .get_or_load(5, clock(AT_US + 4), |_| unreachable!("must hit cache"))
        .unwrap();
    assert!(Arc::ptr_eq(&pass, &cached));
}

#[test]
fn panic_during_revision_advance_preserves_clean_retry_and_retires_old_handle() {
    let cache = PassCache::new(binding(), "inputs").unwrap();
    let v1 = cache
        .get_or_load(1, clock(AT_US + 1), |_| {
            Ok(pass_records(1, AT_US, AT_US + 5_000_000))
        })
        .unwrap();

    // Advancing to revision 2 panics before bind completes.
    let panicked = catch_unwind(AssertUnwindSafe(|| {
        let _ = cache.get_or_load(2, clock(AT_US + 10), |_| {
            panic!("simulated refresh panic");
        });
    }));
    assert!(panicked.is_err());

    // Old handle sees PassReplaced; revision 2 retries cleanly and succeeds.
    assert_eq!(
        v1.plan(None, clock(AT_US + 11)).unwrap_err(),
        PublishError::PassReplaced
    );
    let v2 = cache
        .get_or_load(2, clock(AT_US + 12), |_| {
            Ok(pass_records(2, AT_US + 10, AT_US + 10_000_000))
        })
        .unwrap();
    assert!(!Arc::ptr_eq(&v1, &v2));
    assert!(v2.plan(None, clock(AT_US + 13)).is_ok());
}

#[test]
fn clock_regression_and_expiry_require_newer_validated_revision_cut() {
    let cache = PassCache::new(binding(), "inputs").unwrap();

    // First-load InvalidClock when lookup clock precedes pass clock or is already expired.
    let err = cache
        .get_or_load(1, clock(AT_US - 10_000), |_| {
            Ok(pass_records(1, AT_US, AT_US + 1_000_000))
        })
        .unwrap_err();
    assert_eq!(err, BindError::InvalidClock);

    // Valid lookup at the same revision succeeds (pass was bound and retained on revision 1).
    let p1 = cache
        .get_or_load(1, clock(AT_US + 100), |_| unreachable!())
        .unwrap();
    assert!(p1.plan(None, clock(AT_US + 200)).is_ok());

    // Regressed caller clock on plan fails with CallerClock.
    assert_eq!(
        p1.plan(None, clock(AT_US - 5_000)).unwrap_err(),
        PublishError::CallerClock
    );

    // Expiry at valid_until_us fails both lookup and plan on revision 1.
    let expired_at = AT_US + 1_000_000;
    assert_eq!(
        cache
            .get_or_load(1, clock(expired_at), |_| unreachable!())
            .unwrap_err(),
        BindError::InvalidClock
    );
    assert_eq!(
        p1.plan(None, clock(expired_at)).unwrap_err(),
        PublishError::CallerClock
    );

    // Advancing to revision 2 with a newer validated cut recovers progress.
    let p2 = cache
        .get_or_load(2, clock(expired_at + 100), |_| {
            Ok(pass_records(2, expired_at, expired_at + 5_000_000))
        })
        .unwrap();
    assert!(p2.plan(None, clock(expired_at + 200)).is_ok());
    assert_eq!(
        p1.plan(None, clock(expired_at + 200)).unwrap_err(),
        PublishError::PassReplaced
    );
}

// An exclusive expiry at or before the acquisition upper bound leaves no usable
// clock. Rejecting it before insertion keeps this revision open for corrected records.
#[test]
fn expired_at_acquisition_allows_corrected_retry_at_the_same_revision() {
    let acquired = Clock::new(AT_US - 2, AT_US).unwrap();
    let load = |revision, until| {
        let mut r = pass_records(revision, AT_US, until);
        r.clock = acquired;
        Ok(r)
    };
    for advance in [false, true] {
        for until in [AT_US - 1, AT_US] {
            let cache = PassCache::new(binding(), "inputs").unwrap();
            let old = advance.then(|| {
                cache
                    .get_or_load(1, acquired, |_| load(1, AT_US + 100))
                    .unwrap()
            });
            assert_eq!(
                cache
                    .get_or_load(2, acquired, |_| load(2, until))
                    .unwrap_err(),
                BindError::InvalidClock
            );
            if let Some(old) = old {
                assert_eq!(
                    old.plan(None, acquired).unwrap_err(),
                    PublishError::PassReplaced
                );
                assert_eq!(
                    cache
                        .get_or_load(1, acquired, |_| unreachable!())
                        .unwrap_err(),
                    BindError::CallerMoved
                );
            }
            let mut loaded = false;
            let retry = cache.get_or_load(2, acquired, |_| {
                loaded = true;
                load(2, AT_US + 1)
            });
            assert!(loaded, "corrected loader skipped at expiry {until}");
            let pass = retry.unwrap();
            pass.plan(None, acquired).unwrap();
            let hit = cache
                .get_or_load(2, clock(AT_US), |_| unreachable!())
                .unwrap();
            assert!(Arc::ptr_eq(&pass, &hit));
            let expired = clock(AT_US + 1);
            assert_eq!(
                cache
                    .get_or_load(2, expired, |_| unreachable!())
                    .unwrap_err(),
                BindError::InvalidClock
            );
            assert_eq!(
                pass.plan(None, expired).unwrap_err(),
                PublishError::CallerClock
            );
        }
    }
}

// A late first reader cannot dislodge a revision that was usable when acquired.
#[test]
fn late_first_lookup_preserves_a_valid_acquisition() {
    let cache = PassCache::new(binding(), "inputs").unwrap();
    let late = clock(AT_US + 1);
    assert_eq!(
        cache
            .get_or_load(1, late, |_| Ok(pass_records(1, AT_US, AT_US + 1)))
            .unwrap_err(),
        BindError::InvalidClock
    );
    assert_eq!(
        cache
            .get_or_load(1, clock(AT_US + 2), |_| unreachable!())
            .unwrap_err(),
        BindError::InvalidClock
    );
    let pass = cache
        .get_or_load(1, clock(AT_US), |_| unreachable!())
        .unwrap();
    pass.plan(None, clock(AT_US)).unwrap();
    assert_eq!(
        pass.plan(None, late).unwrap_err(),
        PublishError::CallerClock
    );
}

// Source coverage includes its final instant, unlike the exclusive host expiry.
// Coverage already stale at acquisition can never serve a following clock, so
// the revision must stay open for corrected evidence at the same version.
fn check_stale_source_at_acquisition(source: Source, at_us: u64) {
    let acquired = Clock::new(at_us - 2, at_us).unwrap();
    let late = clock(at_us + 1);
    let key = Binding::coverage_key(source);
    let records = |until_us, version| {
        let mut r = pass_records(2, at_us, at_us + 100);
        r.clock = acquired;
        let marker = r.stage.before.iter_mut().find(|m| m.key == key).unwrap();
        let since = r.stage.at - source.horizon() - 5.0;
        let until = clock(until_us).stage_seconds();
        let value = format!(
            r#"{{"complete":true,"protocol":"native-source-window/v1","rows":0,"since":{since},"source":"{}","until":{until}}}"#,
            source.name()
        );
        marker.value = value.into_bytes();
        marker.version = version;
        r.stage.after = r.stage.before.clone();
        Ok(r)
    };
    let limit = at_us - 60_000_000;
    for advance in [false, true] {
        let cache = PassCache::new(binding(), "inputs").unwrap();
        let old = advance.then(|| {
            cache
                .get_or_load(1, clock(at_us), |_| Ok(pass_records(1, at_us, at_us + 100)))
                .unwrap()
        });
        assert_eq!(
            cache
                .get_or_load(2, acquired, |_| records(limit - 1, 601))
                .unwrap_err(),
            BindError::InvalidClock
        );
        if let Some(old) = old {
            assert_eq!(
                old.plan(None, clock(at_us)).unwrap_err(),
                PublishError::PassReplaced
            );
            assert_eq!(
                cache
                    .get_or_load(1, clock(at_us), |_| unreachable!())
                    .unwrap_err(),
                BindError::CallerMoved
            );
        }
        let mut loaded = false;
        let retry = cache.get_or_load(2, acquired, |_| {
            loaded = true;
            records(limit, 602)
        });
        assert!(loaded, "stale {source:?} blocked the corrected loader");
        let pass = retry.unwrap();
        let plan = pass.plan(None, acquired).unwrap();
        assert_eq!(plan.receipt.sources[&source], 602);
        let hit = cache
            .get_or_load(2, clock(at_us), |_| unreachable!())
            .unwrap();
        assert!(Arc::ptr_eq(&pass, &hit));
        assert_eq!(
            cache.get_or_load(2, late, |_| unreachable!()).unwrap_err(),
            BindError::InvalidClock
        );
        assert_eq!(
            pass.plan(None, late).unwrap_err(),
            PublishError::CallerClock
        );
        let kept = cache
            .get_or_load(2, clock(at_us), |_| unreachable!())
            .unwrap();
        assert!(Arc::ptr_eq(&pass, &kept));
    }

    // A late first reader still retains coverage that was fresh when acquired.
    let cache = PassCache::new(binding(), "inputs").unwrap();
    assert_eq!(
        cache
            .get_or_load(2, late, |_| records(limit, 603))
            .unwrap_err(),
        BindError::InvalidClock
    );
    let pass = cache.get_or_load(2, acquired, |_| unreachable!()).unwrap();
    let plan = pass.plan(None, acquired).unwrap();
    assert_eq!(plan.receipt.sources[&source], 603);
    assert_eq!(
        pass.plan(None, late).unwrap_err(),
        PublishError::CallerClock
    );
}

#[test]
fn stale_quota_at_acquisition_allows_corrected_retry() {
    check_stale_source_at_acquisition(Source::Quota, AT_US);
}

#[test]
fn stale_rotation_at_acquisition_allows_corrected_retry() {
    check_stale_source_at_acquisition(Source::Rotation, AT_US);
}

#[test]
fn stale_demand_at_acquisition_allows_corrected_retry() {
    check_stale_source_at_acquisition(Source::Demand, AT_US);
}

#[test]
fn cache_and_stage_agree_when_the_freshness_deadline_crosses_a_power_of_two() {
    // The two microsecond clocks are exactly 60 seconds apart. Subtracting
    // their rounded seconds gives 60.00000000000091, which used to leave a
    // stale stage in the cache at the very instant it should be usable.
    check_stale_source_at_acquisition(Source::Quota, 8_192_000_002);
    check_stale_source_at_acquisition(Source::Rotation, 8_192_000_002);
    check_stale_source_at_acquisition(Source::Demand, 8_192_000_002);
}
