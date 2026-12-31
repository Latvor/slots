// Integration controls for the pure stage producer. Every input is supplied in
// memory; no store, bus, file, process or clock is read.
use slots_allocator::stage::*;
use slots_allocator::{Allocation, Allocator, Credits, native};
use std::collections::BTreeMap;

const AT: f64 = 1_796_160_000.0;

fn covered(source: Source) -> Attestation {
    Attestation {
        complete: true,
        since: AT - source.horizon() - 5.0,
        until: AT - 2.0,
        version: 100 + source as u64,
    }
}

fn all_covered() -> Attestations {
    Attestations {
        quota: Some(covered(Source::Quota)),
        rotation: Some(covered(Source::Rotation)),
        demand: Some(covered(Source::Demand)),
    }
}

fn q(age: f64, kind: QuotaKind, profile: Option<&str>) -> QuotaEvent {
    QuotaEvent {
        at: AT - age,
        kind,
        profile: profile.map(str::to_string),
    }
}

fn r(age: f64, kind: RotationKind, subject: Option<&str>) -> RotationEvent {
    RotationEvent {
        at: AT - age,
        kind,
        subject: subject.map(str::to_string),
    }
}

fn d(age: f64, instance: &str, running: u64, could_use: u64, waiting: bool) -> DemandRow {
    DemandRow {
        at: AT - age,
        instance: instance.to_string(),
        running,
        could_use,
        waiting,
        max_acting: Some(4),
    }
}

fn pool(name: &str, profiles: &[&str], capacity: Option<f64>, usage: Option<f64>) -> Pool {
    Pool {
        name: name.to_string(),
        profiles: profiles.iter().map(|p| p.to_string()).collect(),
        capacity,
        usage,
    }
}

fn complete_input() -> Input {
    Input {
        at: AT,
        before: all_covered(),
        after: all_covered(),
        quota: vec![
            q(30.0, QuotaKind::Choose, Some("p1")),
            q(40.0, QuotaKind::Choose, None),
            q(50.0, QuotaKind::ChooseWait, Some("p2")),
            q(60.0, QuotaKind::RotationRequest, Some("p1")),
            q(70.0, QuotaKind::Closed, Some("p2")),
            q(80.0, QuotaKind::Opened, Some("p1")),
            q(1200.0, QuotaKind::RotationRequest, Some("p1")),
        ],
        rotation: vec![
            r(100.0, RotationKind::Rotate, Some("h1")),
            r(200.0, RotationKind::RotateRefused, Some("h1")),
            r(300.0, RotationKind::RotateFailed, Some("h2")),
            r(400.0, RotationKind::RotationCommitted, Some("h1")),
            r(500.0, RotationKind::SafetyNetCatch, None),
            r(600.0, RotationKind::RotationHeld, Some("h3")),
            r(5000.0, RotationKind::RotationHeld, Some("h3")),
            r(5000.0, RotationKind::Rotate, Some("h1")),
        ],
        demand: vec![
            d(10.0, r"Site\Aa", 2, 5, false),
            d(20.0, "site/bb", 1, 3, true),
        ],
        pools: vec![
            pool("pool-b", &["p3"], Some(4.0), Some(1.5)),
            pool("pool-a", &["p2", "p1"], Some(10.0), Some(3.25)),
        ],
    }
}

fn reversed(mut input: Input) -> Input {
    input.quota.reverse();
    input.rotation.reverse();
    input.demand.reverse();
    input.pools.reverse();
    input
}

const ACTIVE: u64 = 2;
const INFLIGHT: u64 = 1;

fn supply_input(elapsed: u32, pools: [&str; 2], routes: [&str; 3]) -> Input {
    let mut input = complete_input();
    input.at += f64::from(elapsed);
    input.quota = vec![
        q(10.0, QuotaKind::Choose, Some(routes[0])),
        q(20.0, QuotaKind::ChooseWait, Some(routes[1])),
        q(30.0, QuotaKind::RotationRequest, Some(routes[2])),
    ];
    input.pools = vec![
        pool(
            pools[0],
            &routes[..2],
            Some(8.0),
            Some((ACTIVE + INFLIGHT) as f64),
        ),
        pool(pools[1], &routes[2..], Some(10.0), Some(0.0)),
    ];
    input
}

fn supply_caller(binding: &native::Binding, at: f64, routes: [&str; 3]) -> native::CallerSnapshot {
    let namespace = binding.namespace(Source::Quota);
    let coverage = native::Record::new(
        namespace,
        native::QUOTA_STATE_COVERAGE_KEY,
        format!(
            r#"{{"protocol":"native-source-window/v1","source":"quota-state","complete":true,"rows":3,"since":{at},"until":{at}}}"#
        ),
        20,
    );
    let rows = routes
        .into_iter()
        .enumerate()
        .map(|(i, route)| {
            native::Record::new(
                namespace,
                &format!("state/{route}"),
                format!(r#"{{"profile":"{route}","open":true}}"#),
                10 + i as u64,
            )
        })
        .collect();
    native::caller_snapshot(
        binding,
        &native::CallerAcquisition {
            at,
            before: Some(coverage.clone()),
            after: Some(coverage),
            rows,
        },
    )
    .unwrap()
}

fn supply_preview(
    pool: &PoolStage,
    routes: [(&str, f64); 2],
    funded: u64,
    credit: &Credits,
) -> Allocation {
    // The pool-slot-supply/1 fixture supplies funding and allocation caps as
    // caller inputs. Both measured host quantities are exact whole numbers.
    let parts = match pool.measure {
        Measure::Measured { free, .. } => {
            let occupied = ACTIVE + INFLIGHT;
            let target = funded.min(9).min(occupied + free as u64);
            let available = target.saturating_sub(occupied) as f64;
            Some(routes.map(|(key, fraction)| (key.to_string(), fraction * available)))
        }
        Measure::Unknown => None,
    };
    Allocator::new(2)
        .unwrap()
        .whole_slots(parts.as_ref().map(<[_; 2]>::as_slice), credit, &[], &[])
        .unwrap()
}

// The test caller stores credit alongside the receipt in one in-memory head.
// The archived native receipt binds the stage and carries no allocator credit.
#[derive(Clone, Debug, Default, PartialEq)]
struct CommittedPass {
    receipt: Option<native::Record>,
    credit: Credits,
}

impl CommittedPass {
    fn commit(&mut self, plan: &native::Plan, proposal: &Allocation, version: u64) -> bool {
        let [put] = plan.puts.as_slice() else {
            panic!("expected a single receipt write");
        };
        let Some(guard) = plan.guards.first() else {
            panic!("expected receipt guard first");
        };
        assert!(plan.guards.len() > 1, "expected source coverage fences alongside receipt guard");
        assert!(plan.guards[1..]
            .iter()
            .all(|g| matches!(g.expected, native::Expected::Version(v) if v > 0)));
        assert_eq!((&guard.namespace, &guard.key), (&put.namespace, &put.key));
        let expected = self.receipt.as_ref().map_or(native::Expected::Absent, |r| {
            native::Expected::Version(r.version)
        });
        if guard.expected != expected {
            return false;
        }
        let readback = native::Record::new(&put.namespace, &put.key, put.value.clone(), version);
        native::confirm(plan, &[version], std::slice::from_ref(&readback)).unwrap();
        *self = Self {
            receipt: Some(readback),
            credit: proposal.credit.clone(),
        };
        true
    }
}

#[test]
fn supply_v1_preview_commit_and_retry_replay() {
    let binding = native::Binding::new("q", "r", "d", "s", "owner").unwrap();
    for (pools, routes, swapped) in [
        (["g7", "m2"], ["w4", "c2", "j9"], false),
        (["z4", "b1"], ["f7", "x5", "k3"], true),
    ] {
        let mut order = [(routes[0], 0.75), (routes[1], 0.25)];
        if swapped {
            order.reverse();
        }
        let mut head = CommittedPass::default();
        let mut available_slots = Vec::new();
        for (elapsed, funded, slots, credits) in [
            (0, 6, [2, 1], [1025.0, -1025.0]),
            (1, 1, [0, 0], [1024.0, 1024.0]),
        ] {
            let input = supply_input(elapsed, pools, routes);
            let stage = produce(&input).unwrap();
            let mut permuted = reversed(input);
            for pool in &mut permuted.pools {
                pool.profiles.reverse();
            }
            let reordered = produce(&permuted).unwrap();
            assert!(parity(&stage, &reordered));
            let caller = supply_caller(&binding, stage.at, routes);
            let pool = stage.pools.iter().find(|p| p.name == pools[0]).unwrap();
            let prior = head.clone();
            let proposal = supply_preview(pool, order, funded, &head.credit);
            for _ in 0..3 {
                assert_eq!(supply_preview(pool, order, funded, &head.credit), proposal);
                assert_eq!(head, prior);
            }
            for (i, route) in routes[..2].iter().enumerate() {
                assert!(
                    proposal
                        .slots
                        .as_ref()
                        .unwrap()
                        .contains(&(route.to_string(), slots[i]))
                );
                assert!(proposal.credit.contains(&(route.to_string(), credits[i])));
            }

            let plan = native::plan(&binding, &stage, &caller, head.receipt.as_ref()).unwrap();
            let retry = native::plan(&binding, &reordered, &caller, head.receipt.as_ref()).unwrap();
            assert_eq!(retry, plan);
            let version = 1000 + u64::from(elapsed);
            assert!(head.commit(&plan, &proposal, version));
            assert_eq!(head.credit, proposal.credit);
            assert_ne!(head.credit, prior.credit);
            available_slots.push(
                proposal
                    .slots
                    .as_ref()
                    .unwrap()
                    .iter()
                    .map(|(_, slots)| slots)
                    .sum::<u64>(),
            );
            let committed = head.clone();

            // Simulate a lost acknowledgement. Re-evaluating from the new head
            // would age the first cut again, but both retry paths must refuse.
            let advanced = supply_preview(pool, order, funded, &head.credit);
            if elapsed == 0 {
                assert_ne!(advanced.credit, head.credit);
            }
            assert!(!head.commit(&retry, &advanced, version + 1));
            assert_eq!(
                native::plan(&binding, &stage, &caller, head.receipt.as_ref()),
                Err(native::PublishError::StaleOrRepeated {
                    resident: stage.at,
                    at: stage.at,
                }),
            );
            assert_eq!(head, committed);
        }

        let mut unknown = supply_input(2, pools, routes);
        unknown.pools[0].capacity = None;
        let mut uncovered = supply_input(2, pools, routes);
        uncovered.before.demand = None;
        uncovered.after.demand = None;
        let mut incomplete = supply_input(2, pools, routes);
        let attestation = Some(Attestation {
            complete: false,
            ..covered(Source::Demand)
        });
        incomplete.before.demand = attestation;
        incomplete.after.demand = attestation;
        let committed = head.clone();
        for (input, gap, preview_slots) in [
            (unknown, Gap::CapacityUnknown(pools[0].into()), None),
            (
                uncovered,
                Gap::Source(Source::Demand, Coverage::Absent),
                Some(3),
            ),
            (
                incomplete,
                Gap::Source(Source::Demand, Coverage::Incomplete),
                Some(3),
            ),
        ] {
            let stage = produce(&input).unwrap();
            let caller = supply_caller(&binding, stage.at, routes);
            let pool = stage.pools.iter().find(|p| p.name == pools[0]).unwrap();
            let proposal = supply_preview(pool, order, 6, &head.credit);
            let preview = proposal
                .slots
                .map(|slots| slots.iter().map(|(_, n)| n).sum::<u64>());
            assert_eq!(preview, preview_slots);
            let result = native::plan(&binding, &stage, &caller, head.receipt.as_ref());
            let dispatchable = result.as_ref().ok().and(preview).unwrap_or(0);
            assert_eq!(
                result,
                Err(native::PublishError::Refused(Refusal(vec![gap])))
            );
            assert_eq!(dispatchable, 0);
            assert_eq!(head, committed);
            if preview_slots.is_none() {
                available_slots.push(dispatchable);
            }
        }
        assert_eq!(available_slots, [3, 0, 0]);
    }
}

#[test]
fn fresh_complete_stage_carries_every_source() {
    let stage = produce(&complete_input()).unwrap();
    assert!(stage.is_complete(), "gaps: {:?}", stage.gaps);
    assert!(stage.require_complete().is_ok());
    for source in Source::ALL {
        assert_eq!(stage.coverage[&source], Coverage::Covered);
        assert_eq!(stage.versions[&source], 100 + source as u64);
    }
    assert_eq!(stage.quota.len(), 7);
    assert_eq!(stage.rotation.len(), 8);
    assert_eq!(stage.demand.len(), 2);
    assert_eq!(stage.dropped, 0);
    assert!(stage.quota.windows(2).all(|w| w[0].at <= w[1].at));
    assert!(stage.rotation.windows(2).all(|w| w[0].at <= w[1].at));

    assert_eq!(
        stage.quota_counts,
        QuotaCounts {
            choices: 2,
            waits: 2,
            rotation_requests: 2,
            opened: 1,
            closed: 1,
        }
    );
    let rc = &stage.rotation_counts;
    // The rotate 5000 s ago is in the window but outside the one-hour summary.
    assert_eq!((rc.done, rc.refused_or_failed), (1, 2));
    assert_eq!((rc.committed, rc.safety_net), (1, 1));
    // Holds span the whole rotation window.
    let hold = rc.holds["h3"];
    assert_eq!(
        (hold.n, hold.first, hold.last),
        (2, AT - 5000.0, AT - 600.0)
    );
}

#[test]
fn pools_are_ordered_measured_and_pressured_by_their_own_profiles() {
    let stage = produce(&complete_input()).unwrap();
    let names: Vec<&str> = stage.pools.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(names, ["pool-a", "pool-b"]);
    let a = &stage.pools[0];
    assert_eq!(a.profiles, ["p1", "p2"]);
    assert_eq!(
        a.measure,
        Measure::Measured {
            capacity: 10.0,
            usage: 3.25,
            free: 6.75,
            draining: false,
        }
    );
    // The request 1200 s ago is outside the pressure horizon.
    assert_eq!(a.rotation_requests, 1);
    assert_eq!(a.closed, ["p2"]);
    assert_eq!(a.opened, ["p1"]);
    let b = &stage.pools[1];
    assert_eq!(
        (b.rotation_requests, b.closed.len(), b.opened.len()),
        (0, 0, 0)
    );
}

#[test]
fn live_preview_without_demand_or_capacity_is_refused_but_still_staged() {
    // The recorded live preview: quota and the empty rotation window are
    // attested, demand has no attestation and the account pool is unknown.
    let mut input = complete_input();
    input.before.demand = None;
    input.after.demand = None;
    input.rotation.clear();
    input.demand.clear();
    input.pools = vec![
        pool("inference", &["p1", "p2"], None, None),
        pool("inference-alt", &["p3"], Some(6.0), Some(2.0)),
    ];
    let stage = produce(&input).unwrap();
    assert!(!stage.is_complete());
    assert_eq!(stage.coverage[&Source::Rotation], Coverage::Covered);
    assert_eq!(stage.coverage[&Source::Demand], Coverage::Absent);
    assert!(!stage.versions.contains_key(&Source::Demand));
    assert_eq!(stage.quota.len(), 7);
    assert_eq!(stage.pools[0].measure, Measure::Unknown);
    let refusal = stage.require_complete().unwrap_err();
    assert_eq!(
        refusal.0,
        vec![
            Gap::Source(Source::Demand, Coverage::Absent),
            Gap::CapacityUnknown("inference".into()),
        ]
    );
    assert_eq!(
        refusal.to_string(),
        "stage is incomplete: demand coverage is absent; \
         inference pool inference capacity is unknown"
    );
}

#[test]
fn an_attested_empty_window_is_complete_but_no_attestation_never_is() {
    let mut input = complete_input();
    input.quota.clear();
    input.rotation.clear();
    input.demand.clear();
    assert!(produce(&input).unwrap().is_complete());

    for source in Source::ALL {
        let mut missing = complete_input();
        for set in [&mut missing.before, &mut missing.after] {
            match source {
                Source::Quota => set.quota = None,
                Source::Rotation => set.rotation = None,
                Source::Demand => set.demand = None,
            }
        }
        let stage = produce(&missing).unwrap();
        assert_eq!(stage.gaps, vec![Gap::Source(source, Coverage::Absent)]);
    }
}

#[test]
fn every_coverage_defect_is_a_distinct_gap() {
    let cases = [
        (
            Attestation {
                complete: false,
                ..covered(Source::Quota)
            },
            Coverage::Incomplete,
        ),
        (
            Attestation {
                since: AT - 10.0,
                ..covered(Source::Quota)
            },
            Coverage::Short,
        ),
        (
            Attestation {
                until: AT - 61.0,
                ..covered(Source::Quota)
            },
            Coverage::Stale,
        ),
        (
            Attestation {
                until: AT + 1.0,
                ..covered(Source::Quota)
            },
            Coverage::Ahead,
        ),
    ];
    for (attestation, expected) in cases {
        let mut input = complete_input();
        input.before.quota = Some(attestation);
        input.after.quota = Some(attestation);
        let stage = produce(&input).unwrap();
        assert_eq!(stage.coverage[&Source::Quota], expected);
        assert_eq!(stage.gaps, vec![Gap::Source(Source::Quota, expected)]);
    }
}

#[test]
fn coverage_that_moves_under_the_pass_lock_refuses_the_stage() {
    let mut input = complete_input();
    input.after.rotation = Some(Attestation {
        version: 999,
        ..covered(Source::Rotation)
    });
    assert_eq!(
        produce(&input),
        Err(StageError::CoverageMoved(Source::Rotation))
    );

    let mut appeared = complete_input();
    appeared.before.demand = None;
    assert_eq!(
        produce(&appeared),
        Err(StageError::CoverageMoved(Source::Demand))
    );
    assert_eq!(
        StageError::CoverageMoved(Source::Demand).to_string(),
        "demand coverage moved during stage acquisition"
    );
}

#[test]
fn windows_keep_inclusive_edges_and_drop_old_and_future_rows() {
    let mut input = complete_input();
    input.quota = vec![
        q(QUOTA_HORIZON_S, QuotaKind::Choose, Some("p1")),
        q(QUOTA_HORIZON_S + 0.5, QuotaKind::Choose, Some("p1")),
        q(0.0, QuotaKind::Opened, Some("p1")),
        q(-1.0, QuotaKind::Opened, Some("p1")),
    ];
    input.rotation = vec![
        r(ROTATION_HORIZON_S, RotationKind::Rotate, None),
        r(ROTATION_HORIZON_S + 1.0, RotationKind::Rotate, None),
    ];
    input.demand = vec![
        d(DEMAND_HORIZON_S, "edge", 1, 1, false),
        d(DEMAND_HORIZON_S + 1.0, "old", 1, 1, false),
        d(-1.0, "future", 1, 1, false),
    ];
    let stage = produce(&input).unwrap();
    assert_eq!(stage.quota.len(), 2);
    assert_eq!(stage.rotation.len(), 1);
    assert_eq!(stage.demand.keys().collect::<Vec<_>>(), ["edge"]);
    assert_eq!(stage.dropped, 5);
    assert!(stage.is_complete());
}

#[test]
fn demand_is_keyed_by_normalized_instance_and_refuses_duplicates() {
    let stage = produce(&complete_input()).unwrap();
    let keys: Vec<&str> = stage.demand.keys().map(String::as_str).collect();
    assert_eq!(keys, ["site/aa", "site/bb"]);
    assert_eq!(stage.demand["site/aa"].instance, "site/aa");
    assert_eq!(stage.demand["site/aa"].wanted(), 2);
    assert_eq!(stage.demand["site/bb"].wanted(), 3);

    let mut duplicate = complete_input();
    duplicate.demand.push(d(5.0, r"SITE\BB", 0, 0, false));
    assert_eq!(
        produce(&duplicate),
        Err(StageError::DuplicateDemand("site/bb".into()))
    );

    // A stale row does not collide with a current row for the same instance.
    let mut stale = complete_input();
    stale
        .demand
        .push(d(DEMAND_HORIZON_S + 30.0, "site/bb", 0, 0, false));
    assert_eq!(produce(&stale).unwrap().demand.len(), 2);

    let mut empty = complete_input();
    empty.demand.push(d(1.0, "", 0, 0, false));
    assert_eq!(produce(&empty), Err(StageError::EmptyDemandInstance));

    let mut nan = complete_input();
    nan.demand[0].at = f64::NAN;
    assert_eq!(
        produce(&nan),
        Err(StageError::InvalidDemand("site/aa".into()))
    );
}

#[test]
fn direct_coverage_requires_a_valid_clock_and_finite_edges() {
    let source = Source::Quota;
    let a = covered(source);
    for bad in [f64::NAN, f64::NEG_INFINITY, f64::INFINITY] {
        assert_eq!(
            coverage(source, Some(Attestation { since: bad, ..a }), AT),
            Coverage::Incomplete
        );
        assert_eq!(
            coverage(source, Some(Attestation { until: bad, ..a }), AT),
            Coverage::Incomplete
        );
        assert_eq!(coverage(source, Some(a), bad), Coverage::Incomplete);
    }
    assert_eq!(coverage(source, Some(a), -1.0), Coverage::Incomplete);
    assert_eq!(coverage(source, None, f64::NAN), Coverage::Absent);
    assert_eq!(coverage(source, Some(a), AT), Coverage::Covered);
}

#[test]
fn malformed_clock_times_and_attestations_refuse() {
    for at in [f64::NAN, f64::INFINITY, -1.0] {
        let mut input = complete_input();
        input.at = at;
        assert_eq!(produce(&input), Err(StageError::InvalidClock));
    }
    let mut quota = complete_input();
    quota.quota[0].at = f64::NAN;
    assert_eq!(
        produce(&quota),
        Err(StageError::InvalidEventTime(Source::Quota))
    );
    let mut rotation = complete_input();
    rotation.rotation[0].at = f64::NEG_INFINITY;
    assert_eq!(
        produce(&rotation),
        Err(StageError::InvalidEventTime(Source::Rotation))
    );
    let mut attestation = complete_input();
    let bad = Attestation {
        since: f64::NAN,
        ..covered(Source::Quota)
    };
    attestation.before.quota = Some(bad);
    attestation.after.quota = Some(bad);
    assert_eq!(
        produce(&attestation),
        Err(StageError::InvalidAttestation(Source::Quota))
    );
}

#[test]
fn pools_refuse_invalid_quantities_and_duplicate_names() {
    for (capacity, usage) in [
        (Some(-1.0), Some(0.0)),
        (Some(f64::NAN), Some(0.0)),
        (Some(1.0), Some(f64::INFINITY)),
        (None, Some(-0.5)),
    ] {
        let mut input = complete_input();
        input.pools = vec![pool("x", &[], capacity, usage)];
        assert_eq!(
            produce(&input),
            Err(StageError::InvalidPoolQuantity("x".into()))
        );
    }
    let mut duplicate = complete_input();
    duplicate
        .pools
        .push(pool("pool-a", &[], Some(1.0), Some(0.0)));
    assert_eq!(
        produce(&duplicate),
        Err(StageError::DuplicatePool("pool-a".into()))
    );
    let mut unnamed = complete_input();
    unnamed.pools.push(pool("", &[], Some(1.0), Some(0.0)));
    assert_eq!(produce(&unnamed), Err(StageError::EmptyPoolName));

    let mut none = complete_input();
    none.pools.clear();
    assert_eq!(produce(&none).unwrap().gaps, vec![Gap::NoPools]);

    let mut usage_only = complete_input();
    usage_only.pools = vec![pool("x", &[], None, Some(1.0))];
    assert_eq!(
        produce(&usage_only).unwrap().gaps,
        vec![Gap::CapacityUnknown("x".into())]
    );
}

#[test]
fn an_overcommitted_pool_drains_with_no_free_capacity() {
    let mut input = complete_input();
    input.pools = vec![pool("x", &[], Some(2.0), Some(3.5))];
    let stage = produce(&input).unwrap();
    assert_eq!(
        stage.pools[0].measure,
        Measure::Measured {
            capacity: 2.0,
            usage: 3.5,
            free: 0.0,
            draining: true,
        }
    );
}

#[test]
fn canonical_stage_is_independent_of_input_order() {
    let a = produce(&complete_input()).unwrap();
    let b = produce(&reversed(complete_input())).unwrap();
    assert_eq!(a, b);
    assert_eq!(a.canonical(), b.canonical());
    assert_eq!(a.digest(), b.digest());
    assert!(parity(&a, &b));
}

#[test]
fn parity_detects_any_staged_difference() {
    let base = produce(&complete_input()).unwrap();
    let mut changes: Vec<Input> = Vec::new();
    let mut later = complete_input();
    later.at += 1.0;
    changes.push(later);
    let mut fewer = complete_input();
    fewer.quota.pop();
    changes.push(fewer);
    let mut demand = complete_input();
    demand.demand[0].running += 1;
    changes.push(demand);
    let mut usage = complete_input();
    usage.pools[0].usage = Some(1.75);
    changes.push(usage);
    let mut version = complete_input();
    let moved = Attestation {
        version: 1,
        ..covered(Source::Quota)
    };
    version.before.quota = Some(moved);
    version.after.quota = Some(moved);
    changes.push(version);
    for input in changes {
        let other = produce(&input).unwrap();
        assert!(!parity(&base, &other));
        assert_ne!(base.digest(), other.digest());
    }
}

#[test]
fn canonical_text_has_the_expected_shape() {
    let mut input = complete_input();
    input.quota = vec![q(1.0, QuotaKind::Choose, Some("p\"1"))];
    input.rotation.clear();
    input.demand = vec![d(2.0, "i", 1, 2, true)];
    input.pools = vec![pool("x", &["p\"1"], Some(3.0), Some(1.0))];
    let text = produce(&input).unwrap().canonical();
    let expected = concat!(
        r#"{"at":1796160000,"complete":true,"#,
        r#""coverage":{"quota":"covered","rotation":"covered","demand":"covered"},"#,
        r#""versions":{"quota":100,"rotation":101,"demand":102},"gaps":[],"#,
        r#""quota":[{"at":1796159999,"event":"choose","profile":"p\"1"}],"#,
        r#""rotation":[],"#,
        r#""demand":{"i":{"at":1796159998,"running":1,"could_use":2,"waiting":true,"max_acting":4}},"#,
        r#""pools":{"x":{"profiles":["p\"1"],"capacity_status":"measured","capacity":3,"#,
        r#""in_use":1,"free":2,"draining":false,"rotation_requests":0,"closed":[],"opened":[]}},"#,
        r#""waits":{"choices":1,"waits":0,"rotation_requests":0,"opened":0,"closed":0},"#,
        r#""rotations":{"done":0,"refused_or_failed":0,"committed":0,"safety_net":0,"holds":{}},"#,
        r#""dropped":0}"#,
    );
    assert_eq!(text, expected);
}

#[test]
fn operator_facing_text_avoids_retired_nouns() {
    let mut texts = vec![
        produce(&complete_input()).unwrap().canonical(),
        Refusal(vec![
            Gap::NoPools,
            Gap::CapacityUnknown("x".into()),
            Gap::Source(Source::Quota, Coverage::Stale),
        ])
        .to_string(),
    ];
    for error in [
        StageError::InvalidClock,
        StageError::InvalidAttestation(Source::Quota),
        StageError::CoverageMoved(Source::Rotation),
        StageError::InvalidEventTime(Source::Demand),
        StageError::InvalidDemand("i".into()),
        StageError::EmptyDemandInstance,
        StageError::DuplicateDemand("i".into()),
        StageError::EmptyPoolName,
        StageError::DuplicatePool("x".into()),
        StageError::InvalidPoolQuantity("x".into()),
    ] {
        texts.push(error.to_string());
    }
    for text in texts {
        let lower = text.to_lowercase();
        assert!(
            !lower.contains(concat!("se", "at")) && !lower.contains(concat!("work", "room")),
            "retired noun in {text}"
        );
    }
}

fn hold(n: u64, first_age: f64, last_age: f64) -> Hold {
    Hold {
        n,
        first: AT - first_age,
        last: AT - last_age,
    }
}

// Rotation holds whose subject is absent, empty, the literal "?" or a repeated
// name, spread over the whole rotation window from its inclusive edge. Each of
// those identities also appears on a retained row that is not a hold and on a
// hold outside the window (expired, or ahead of the pass clock), so counting
// either row changes some count or time.
const HOLD_IDENTITIES: [Option<&str>; 4] = [None, Some(""), Some("?"), Some("h3")];

fn hold_identity_input() -> Input {
    let expired = ROTATION_HORIZON_S + 1.0;
    let mut input = complete_input();
    input.rotation = vec![
        r(ROTATION_HORIZON_S, RotationKind::RotationHeld, None),
        r(900.0, RotationKind::RotationHeld, None),
        r(6000.0, RotationKind::RotationHeld, Some("?")),
        r(900.0, RotationKind::RotationHeld, Some("?")),
        r(2500.0, RotationKind::RotationHeld, Some("")),
        r(1500.0, RotationKind::RotationHeld, Some("")),
        r(5000.0, RotationKind::RotationHeld, Some("h3")),
        r(3000.0, RotationKind::RotationHeld, Some("h3")),
        r(600.0, RotationKind::RotationHeld, Some("h3")),
        r(6500.0, RotationKind::RotateFailed, None),
        r(100.0, RotationKind::Rotate, None),
        r(50.0, RotationKind::RotateRefused, Some("?")),
        r(20.0, RotationKind::RotationCommitted, Some("")),
        r(10.0, RotationKind::SafetyNetCatch, Some("h3")),
        r(expired, RotationKind::RotationHeld, None),
        r(expired, RotationKind::RotationHeld, Some("?")),
        r(-1.0, RotationKind::RotationHeld, Some("")),
        r(expired, RotationKind::RotationHeld, Some("h3")),
    ];
    input
}

// The legacy summary is the exact view with unattributed holds folded into "?".
fn legacy_holds(view: &HoldIdentities) -> BTreeMap<String, Hold> {
    let mut holds = view.named.clone();
    if let Some(u) = view.unattributed {
        holds
            .entry("?".to_string())
            .and_modify(|h| {
                h.n += u.n;
                h.first = h.first.min(u.first);
                h.last = h.last.max(u.last);
            })
            .or_insert(u);
    }
    holds
}

#[test]
fn hold_identities_keep_absent_empty_question_mark_and_repeated_names_apart() {
    let stage = produce(&hold_identity_input()).unwrap();
    assert!(stage.is_complete(), "gaps: {:?}", stage.gaps);
    assert_eq!((stage.rotation.len(), stage.dropped), (14, 4));
    let view = stage.hold_identities();
    // The oldest absent-subject hold sits on the window's inclusive edge.
    assert_eq!(view.unattributed, Some(hold(2, ROTATION_HORIZON_S, 900.0)));
    assert_eq!(
        view.named,
        BTreeMap::from([
            (String::new(), hold(2, 2500.0, 1500.0)),
            ("?".to_string(), hold(2, 6000.0, 900.0)),
            ("h3".to_string(), hold(3, 5000.0, 600.0)),
        ])
    );
    let reordered = produce(&reversed(hold_identity_input())).unwrap();
    assert_eq!(reordered.hold_identities(), view);

    let base = produce(&complete_input()).unwrap().hold_identities();
    assert_eq!(base.unattributed, None);
    assert_eq!(
        base.named,
        BTreeMap::from([("h3".to_string(), hold(2, 5000.0, 600.0))])
    );
    let mut quiet = complete_input();
    quiet.rotation.clear();
    assert_eq!(
        produce(&quiet).unwrap().hold_identities(),
        HoldIdentities::default()
    );
}

#[test]
fn legacy_hold_summary_still_groups_absent_with_question_mark() {
    let stage = produce(&hold_identity_input()).unwrap();
    let rc = &stage.rotation_counts;
    // Only the non-held rows within the summary hour count as outcomes.
    assert_eq!(
        (rc.done, rc.refused_or_failed, rc.committed, rc.safety_net),
        (1, 1, 1, 1)
    );
    assert_eq!(
        rc.holds,
        BTreeMap::from([
            (String::new(), hold(2, 2500.0, 1500.0)),
            ("?".to_string(), hold(4, ROTATION_HORIZON_S, 900.0)),
            ("h3".to_string(), hold(3, 5000.0, 600.0)),
        ])
    );
    for input in [complete_input(), hold_identity_input()] {
        let stage = produce(&input).unwrap();
        assert_eq!(
            stage.rotation_counts.holds,
            legacy_holds(&stage.hold_identities())
        );
    }
}

#[test]
fn hold_identity_controls_catch_merged_non_held_and_outside_rows() {
    let input = hold_identity_input();
    let stage = produce(&input).unwrap();
    let exact = stage.hold_identities();

    // Keying absence as "?" reproduces the legacy bucket and loses both entries.
    let mut merged = stage.clone();
    for e in &mut merged.rotation {
        if e.subject.as_deref() == Some("?") {
            e.subject = None;
        }
    }
    let merged = merged.hold_identities();
    assert_eq!(
        merged.unattributed.as_ref(),
        stage.rotation_counts.holds.get("?")
    );
    assert_ne!(merged, exact);

    for subject in HOLD_IDENTITIES {
        let mut counted = stage.clone();
        let row = counted
            .rotation
            .iter_mut()
            .find(|e| e.kind != RotationKind::RotationHeld && e.subject.as_deref() == subject)
            .unwrap();
        row.kind = RotationKind::RotationHeld;
        assert_ne!(counted.hold_identities(), exact, "non-held {subject:?}");

        let outside = input
            .rotation
            .iter()
            .find(|e| {
                e.kind == RotationKind::RotationHeld
                    && e.subject.as_deref() == subject
                    && !stage.rotation.contains(*e)
            })
            .unwrap();
        let mut kept = stage.clone();
        kept.rotation.push(outside.clone());
        assert_ne!(kept.hold_identities(), exact, "outside {subject:?}");
    }
}

#[test]
fn hold_identities_leave_canonical_stage_and_v1_receipt_bytes_unchanged() {
    let mut input = hold_identity_input();
    input.quota.clear();
    input.demand.clear();
    input.pools = vec![pool("x", &[], Some(1.0), Some(0.0))];
    let stage = produce(&input).unwrap();
    // The rows keep null, "" and "?" apart; the summary still keys absence as "?".
    let expected = concat!(
        r#"{"at":1796160000,"complete":true,"#,
        r#""coverage":{"quota":"covered","rotation":"covered","demand":"covered"},"#,
        r#""versions":{"quota":100,"rotation":101,"demand":102},"gaps":[],"quota":[],"#,
        r#""rotation":[{"at":1796152800,"kind":"rotation-held","subject":null},"#,
        r#"{"at":1796153500,"kind":"rotate-failed","subject":null},"#,
        r#"{"at":1796154000,"kind":"rotation-held","subject":"?"},"#,
        r#"{"at":1796155000,"kind":"rotation-held","subject":"h3"},"#,
        r#"{"at":1796157000,"kind":"rotation-held","subject":"h3"},"#,
        r#"{"at":1796157500,"kind":"rotation-held","subject":""},"#,
        r#"{"at":1796158500,"kind":"rotation-held","subject":""},"#,
        r#"{"at":1796159100,"kind":"rotation-held","subject":null},"#,
        r#"{"at":1796159100,"kind":"rotation-held","subject":"?"},"#,
        r#"{"at":1796159400,"kind":"rotation-held","subject":"h3"},"#,
        r#"{"at":1796159900,"kind":"rotate","subject":null},"#,
        r#"{"at":1796159950,"kind":"rotate-refused","subject":"?"},"#,
        r#"{"at":1796159980,"kind":"rotation-committed","subject":""},"#,
        r#"{"at":1796159990,"kind":"safety-net-catch","subject":"h3"}],"#,
        r#""demand":{},"#,
        r#""pools":{"x":{"profiles":[],"capacity_status":"measured","capacity":1,"#,
        r#""in_use":0,"free":1,"draining":false,"rotation_requests":0,"closed":[],"opened":[]}},"#,
        r#""waits":{"choices":0,"waits":0,"rotation_requests":0,"opened":0,"closed":0},"#,
        r#""rotations":{"done":1,"refused_or_failed":1,"committed":1,"safety_net":1,"holds":{"#,
        r#""":{"n":2,"first":1796157500,"last":1796158500},"#,
        r#""?":{"n":4,"first":1796152800,"last":1796159100},"#,
        r#""h3":{"n":3,"first":1796155000,"last":1796159400}}},"#,
        r#""dropped":4}"#,
    );
    assert_eq!(stage.canonical(), expected);

    let binding = native::Binding::new("q", "r", "d", "s", "owner").unwrap();
    let caller = supply_caller(&binding, stage.at, ["p1", "p2", "p3"]);
    let plan = native::plan(&binding, &stage, &caller, None).unwrap();
    let [put] = plan.puts.as_slice() else {
        panic!("expected a single receipt write");
    };
    let receipt = format!(
        concat!(
            r#"{{"protocol":"native-slots-stage/v1","owner":"owner","at":1796160000,"#,
            r#""previous":null,"sources":{{"quota":100,"rotation":101,"demand":102}},"#,
            r#""caller":{{"version":20,"digest":"{}"}},"#,
            r#""digest":"2c83b6478eb91e9166bbd77a713db3cd8723648f9da77dd58c59c87465abb795","#,
            r#""stage":"{}"}}"#,
        ),
        caller.digest(),
        expected.replace('"', "\\\""),
    );
    assert_eq!(std::str::from_utf8(&put.value).unwrap(), receipt);
    assert_eq!(native::Receipt::parse(&put.value).unwrap().stage, expected);
}
