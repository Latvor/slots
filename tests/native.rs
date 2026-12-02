// Controls for the native Membus v2 record binding. Every record is supplied in
// memory exactly as a host would read it; no store, bus, file, process or clock
// is opened. Namespaces, owners, profiles and instances are fixture strings.
use slots_allocator::native::*;
use slots_allocator::stage::{self, Coverage, Gap, Pool, Source, StageError};

const AT: f64 = 1_796_160_000.0;
const QUOTA: &str = "fixture-quota";
const ROTATION: &str = "fixture-rotation";
const DEMAND: &str = "fixture-demand";
const STAGE: &str = "fixture-stage";
const OWNER: &str = "fixture-stage-owner";

fn binding() -> Binding {
    Binding::new(QUOTA, ROTATION, DEMAND, STAGE, OWNER).unwrap()
}

fn coverage_value(source: &str, since: f64, until: f64, complete: bool, rows: u64) -> String {
    format!(
        r#"{{"complete":{complete},"protocol":"native-source-window/v1","rows":{rows},"since":{since},"source":"{source}","until":{until}}}"#
    )
}

fn coverage(source: Source, at: f64, rows: u64, version: u64) -> Record {
    Record::new(
        match source {
            Source::Quota => QUOTA,
            Source::Rotation => ROTATION,
            Source::Demand => DEMAND,
        },
        &Binding::coverage_key(source),
        coverage_value(
            source.name(),
            at - source.horizon() - 5.0,
            at - 2.0,
            true,
            rows,
        ),
        version,
    )
}

fn quota_row(at: f64, position: u64, event: &str, profile: Option<&str>) -> Record {
    let profile = profile.map_or("null".to_string(), |p| format!("\"{p}\""));
    let line = format!(r#"{{"at":{at},"event":"{event}","kind":"judge","profile":{profile}}}"#);
    let value = format!(r#"{{"at":{at},"event":"{event}","profile":{profile}}}"#);
    Record::new(
        QUOTA,
        &event_key(at, position, line.as_bytes()),
        value,
        10 + position,
    )
}

fn rotation_row(at: f64, position: u64, event: &str, pillar: Option<&str>) -> Record {
    let pillar = pillar.map_or("null".to_string(), |p| format!("\"{p}\""));
    let line = format!(r#"{{"kind":"{event}","pillar":{pillar},"time":{at}}}"#);
    let value = format!(
        r#"{{"at":{at},"catch":null,"drawn_s":null,"event":"{event}","group":"g","pillar":{pillar},"rule":"r"}}"#
    );
    Record::new(
        ROTATION,
        &event_key(at, position, line.as_bytes()),
        value,
        20 + position,
    )
}

fn demand_row(at: f64, instance: &str, running: u64, could_use: u64, waiting: bool) -> Record {
    let value = format!(
        r#"{{"at":{at},"could_use":{could_use},"instance":"{instance}","phase_waiting":{waiting},"running":{running},"wake_pending":null}}"#
    );
    Record::new(DEMAND, &demand_key(instance), value, 30)
}

fn pools() -> Vec<Pool> {
    vec![
        Pool {
            name: "pool-a".into(),
            profiles: vec!["p1".into(), "p2".into()],
            capacity: Some(10.0),
            usage: Some(3.25),
        },
        Pool {
            name: "pool-b".into(),
            profiles: vec!["p3".into()],
            capacity: Some(4.0),
            usage: Some(1.5),
        },
    ]
}

fn acquisition_at(at: f64) -> Acquisition {
    let covered = vec![
        coverage(Source::Quota, at, 4, 101),
        coverage(Source::Rotation, at, 3, 102),
        coverage(Source::Demand, at, 2, 103),
    ];
    Acquisition {
        at,
        before: covered.clone(),
        rows: vec![
            quota_row(at - 30.0, 100, "choose", Some("p1")),
            quota_row(at - 40.0, 200, "choose", None),
            quota_row(at - 60.0, 300, "rotation-request", Some("p1")),
            quota_row(at - 70.0, 400, "closed", Some("p2")),
            rotation_row(at - 100.0, 100, "rotate", Some("h1")),
            rotation_row(at - 200.0, 200, "rotation-held", Some("h3")),
            rotation_row(at - 300.0, 300, "rotate-failed", None),
            demand_row(at - 10.0, "d:/work/alpha", 2, 5, false),
            demand_row(at - 20.0, "d:/work/beta", 1, 3, true),
        ],
        after: covered,
        pools: pools(),
    }
}

fn acquisition() -> Acquisition {
    acquisition_at(AT)
}

fn state_row(profile: &str, open: bool, version: u64) -> Record {
    Record::new(
        QUOTA,
        &format!("state/{profile}"),
        format!(r#"{{"open":{open},"profile":"{profile}","read_at":42}}"#),
        version,
    )
}

fn caller_at(at: f64) -> CallerAcquisition {
    let cov = Record::new(
        QUOTA,
        QUOTA_STATE_COVERAGE_KEY,
        coverage_value("quota-state", at - 30.0, at - 30.0, true, 3),
        77,
    );
    CallerAcquisition {
        at,
        before: Some(cov.clone()),
        rows: vec![
            state_row("p1", true, 71),
            state_row("p2", false, 72),
            state_row("p3", true, 73),
        ],
        after: Some(cov),
    }
}

fn caller() -> CallerAcquisition {
    caller_at(AT)
}

fn bind_err(acq: &Acquisition) -> BindError {
    bind(&binding(), acq).unwrap_err()
}

// ---------------------------------------------------------------- binding

#[test]
fn record_keys_follow_the_owner_derivation() {
    assert_eq!(
        demand_key(r"D:\Work\Alpha"),
        "demand/d1bb25959dec6eec7c726c102bf56b2bb8c4be6dee74624616117d0da40ed423"
    );
    let key = event_key(1.2345, 7, b"");
    assert_eq!(
        key,
        "event/0000000000001234/00000000000000000007-\
         e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
}

#[test]
fn native_records_bind_to_the_same_stage_as_direct_input() {
    let input = bind(&binding(), &acquisition()).unwrap();
    assert_eq!(input.quota.len(), 4);
    assert_eq!(input.rotation.len(), 3);
    assert_eq!(input.demand.len(), 2);
    assert_eq!(input.before, input.after);
    assert_eq!(input.before.quota.unwrap().version, 101);
    let held = input
        .rotation
        .iter()
        .find(|e| e.kind == stage::RotationKind::RotationHeld)
        .unwrap();
    assert_eq!(held.subject.as_deref(), Some("h3"));
    let beta = input
        .demand
        .iter()
        .find(|d| d.instance == "d:/work/beta")
        .unwrap();
    assert!(beta.waiting);
    assert_eq!(beta.wanted(), 3);

    let native = produce(&binding(), &acquisition()).unwrap();
    let direct = stage::produce(&input).unwrap();
    assert!(stage::parity(&native, &direct));
    assert!(native.is_complete(), "gaps: {:?}", native.gaps);
    for (source, version) in [
        (Source::Quota, 101),
        (Source::Rotation, 102),
        (Source::Demand, 103),
    ] {
        assert_eq!(native.versions[&source], version);
        assert_eq!(native.coverage[&source], Coverage::Covered);
    }
    assert_eq!(native.quota_counts.choices, 2);
    assert_eq!(native.quota_counts.waits, 1);
    assert_eq!(native.pools[0].closed, ["p2"]);
}

#[test]
fn record_order_does_not_change_the_bound_stage() {
    let mut acq = acquisition();
    acq.rows.reverse();
    acq.before.reverse();
    acq.after.rotate_left(1);
    let a = produce(&binding(), &acquisition()).unwrap();
    let b = produce(&binding(), &acq).unwrap();
    assert_eq!(a.canonical(), b.canonical());
    assert_eq!(a.digest(), b.digest());
}

#[test]
fn absent_owner_coverage_stages_a_gap_instead_of_an_empty_window() {
    let mut acq = acquisition();
    acq.before.retain(|r| r.namespace != DEMAND);
    acq.after.retain(|r| r.namespace != DEMAND);
    acq.rows.retain(|r| r.namespace != DEMAND);
    let snapshot = produce(&binding(), &acq).unwrap();
    assert_eq!(snapshot.coverage[&Source::Demand], Coverage::Absent);
    assert!(snapshot.demand.is_empty());
    let snap_caller = caller_snapshot(&binding(), &caller()).unwrap();
    let refused = plan(&binding(), &snapshot, &snap_caller, None).unwrap_err();
    assert_eq!(
        refused,
        PublishError::Refused(stage::Refusal(vec![Gap::Source(
            Source::Demand,
            Coverage::Absent
        )]))
    );
}

#[test]
fn binding_declaration_refuses_shared_or_unowned_namespaces() {
    for (q, r, d, s, o) in [
        (QUOTA, QUOTA, DEMAND, STAGE, OWNER),
        (QUOTA, ROTATION, DEMAND, DEMAND, OWNER),
        (QUOTA, ROTATION, DEMAND, QUOTA, OWNER),
        ("", ROTATION, DEMAND, STAGE, OWNER),
        (QUOTA, ROTATION, "bad\nns", STAGE, OWNER),
        (QUOTA, ROTATION, DEMAND, STAGE, ""),
    ] {
        assert!(
            matches!(
                Binding::new(q, r, d, s, o),
                Err(BindError::InvalidBinding(_))
            ),
            "accepted {q:?} {r:?} {d:?} {s:?} {o:?}"
        );
    }
    let shared_demand = Binding::new(QUOTA, ROTATION, QUOTA, STAGE, OWNER).unwrap();
    assert_eq!(shared_demand.namespace(Source::Demand), QUOTA);
}

#[test]
fn foreign_or_duplicated_records_refuse_the_bind() {
    let mut acq = acquisition();
    acq.rows.push(Record::new("other", "event/x", "{}", 1));
    assert!(matches!(bind_err(&acq), BindError::Foreign { .. }));

    let mut acq = acquisition();
    acq.rows.push(Record::new(DEMAND, "state/p1", "{}", 1));
    assert!(matches!(bind_err(&acq), BindError::Foreign { .. }));

    // A quota coverage record stored in the rotation owner's namespace.
    let mut acq = acquisition();
    let mut misplaced = coverage(Source::Quota, AT, 4, 101);
    misplaced.namespace = ROTATION.into();
    acq.before.push(misplaced.clone());
    acq.after.push(misplaced);
    assert!(matches!(bind_err(&acq), BindError::Foreign { .. }));

    let mut acq = acquisition();
    let row = acq.rows[0].clone();
    acq.rows.push(row);
    assert!(matches!(bind_err(&acq), BindError::DuplicateRecord { .. }));

    let mut acq = acquisition();
    let cov = acq.before[0].clone();
    acq.before.push(cov);
    assert!(matches!(bind_err(&acq), BindError::DuplicateRecord { .. }));

    let mut acq = acquisition();
    acq.rows[0].version = 0;
    assert!(matches!(bind_err(&acq), BindError::ZeroVersion { .. }));

    let mut acq = acquisition();
    acq.rows[0].value = vec![b' '; MAX_RECORD_BYTES + 1];
    assert!(matches!(bind_err(&acq), BindError::TooLarge { .. }));
}

#[test]
fn coverage_owned_by_another_protocol_or_source_refuses() {
    let mut acq = acquisition();
    let mut other = coverage(Source::Quota, AT, 4, 101);
    other.value = coverage_value("rotation", AT - 4000.0, AT - 2.0, true, 4).into_bytes();
    acq.before[0] = other.clone();
    acq.after[0] = other;
    assert_eq!(
        bind_err(&acq),
        BindError::OwnerMismatch {
            key: "coverage/quota".into(),
            found: "rotation".into()
        }
    );

    let mut acq = acquisition();
    let text = String::from_utf8(acq.before[1].value.clone())
        .unwrap()
        .replace("native-source-window/v1", "native-source-window/v0");
    acq.before[1].value = text.clone().into_bytes();
    acq.after[1].value = text.into_bytes();
    assert!(matches!(bind_err(&acq), BindError::ProtocolMismatch { .. }));

    for broken in [
        "not json",
        "[]",
        r#"{"complete":"yes","protocol":"native-source-window/v1","rows":0,"since":0,"source":"quota","until":1}"#,
        r#"{"complete":true,"protocol":"native-source-window/v1","rows":1.5,"since":0,"source":"quota","until":1}"#,
        r#"{"complete":true,"protocol":"native-source-window/v1","rows":0,"since":2,"source":"quota","until":1}"#,
    ] {
        let mut acq = acquisition();
        acq.before[0].value = broken.into();
        acq.after[0].value = broken.into();
        assert!(
            matches!(bind_err(&acq), BindError::Malformed { .. }),
            "accepted {broken}"
        );
    }
}

#[test]
fn coverage_republished_between_reads_refuses() {
    let mut acq = acquisition();
    acq.after[0].version = 999;
    assert_eq!(
        bind_err(&acq),
        BindError::Stage(StageError::CoverageMoved(Source::Quota))
    );
    // Same version but different bytes is equally a moved fence.
    let mut acq = acquisition();
    acq.after[2].value = coverage_value("demand", AT - 300.0, AT - 1.0, true, 2).into_bytes();
    assert_eq!(
        bind_err(&acq),
        BindError::Stage(StageError::CoverageMoved(Source::Demand))
    );
    let mut acq = acquisition();
    acq.after.remove(1);
    assert_eq!(
        bind_err(&acq),
        BindError::Stage(StageError::CoverageMoved(Source::Rotation))
    );
}

#[test]
fn rows_rekeyed_or_renamed_from_their_owner_refuse() {
    // The key's millisecond time no longer matches the row.
    let mut acq = acquisition();
    let moved = quota_row(AT - 31.0, 100, "choose", Some("p1"));
    acq.rows[0].key = moved.key;
    assert!(matches!(bind_err(&acq), BindError::KeyMismatch { .. }));

    for key in [
        "event/123/00000000000000000001-abc",
        "event/0000000000001234",
        "event/0000000000001234/00000000000000000001",
    ] {
        let mut acq = acquisition();
        acq.rows[0].key = key.into();
        assert!(
            matches!(bind_err(&acq), BindError::KeyMismatch { .. }),
            "accepted {key}"
        );
    }

    let mut acq = acquisition();
    acq.rows[0] = quota_row(AT - 30.0, 100, "legacy-choice", Some("p1"));
    assert!(matches!(bind_err(&acq), BindError::Malformed { .. }));

    let mut acq = acquisition();
    acq.rows[4] = rotation_row(AT - 100.0, 100, "rotate-sideways", None);
    assert!(matches!(bind_err(&acq), BindError::Malformed { .. }));

    // Demand key not derived from the instance, or an unnormalized instance.
    let mut acq = acquisition();
    acq.rows[7].key = demand_key("d:/work/gamma");
    assert!(matches!(bind_err(&acq), BindError::KeyMismatch { .. }));
    let mut acq = acquisition();
    let mut upper = demand_row(AT - 10.0, "D:/Work/Alpha", 2, 5, false);
    upper.key = demand_key("d:/work/alpha");
    acq.rows[7] = upper;
    assert!(matches!(bind_err(&acq), BindError::KeyMismatch { .. }));

    let mut acq = acquisition();
    acq.rows[7].value = String::from_utf8(acq.rows[7].value.clone())
        .unwrap()
        .replace("\"running\":2", "\"running\":-2")
        .into_bytes();
    assert!(matches!(bind_err(&acq), BindError::Malformed { .. }));
}

#[test]
fn demand_prefix_must_hold_exactly_the_attested_rows() {
    let mut acq = acquisition();
    acq.rows.pop();
    assert_eq!(
        bind_err(&acq),
        BindError::RowCount {
            source: "demand".into(),
            attested: 2,
            found: 1
        }
    );
    let mut acq = acquisition();
    acq.rows
        .push(demand_row(AT - 5.0, "d:/work/gamma", 0, 1, false));
    assert!(matches!(bind_err(&acq), BindError::RowCount { .. }));
}

#[test]
fn invalid_pass_clock_refuses() {
    for at in [f64::NAN, -1.0, f64::INFINITY] {
        let mut acq = acquisition();
        acq.at = at;
        assert_eq!(bind_err(&acq), BindError::InvalidClock);
        let mut c = caller();
        c.at = at;
        assert_eq!(
            caller_snapshot(&binding(), &c).unwrap_err(),
            BindError::InvalidClock
        );
    }
}

// --------------------------------------------------------- caller snapshot

#[test]
fn quota_caller_snapshot_binds_confirmed_profile_states() {
    let snap = caller_snapshot(&binding(), &caller()).unwrap();
    assert_eq!(snap.at, AT);
    assert_eq!(snap.sampled, AT - 30.0);
    assert_eq!(snap.version, 77);
    assert_eq!(snap.open_profiles(), ["p1", "p3"]);
    assert_eq!(
        snap.profiles["p2"],
        CallerState {
            open: false,
            version: 72
        }
    );
    let mut reversed = caller();
    reversed.rows.reverse();
    let again = caller_snapshot(&binding(), &reversed).unwrap();
    assert_eq!(snap.canonical(), again.canonical());
    assert_eq!(snap.digest(), again.digest());
    assert_eq!(snap.digest().len(), 64);
    // A changed row version changes the digest the receipt pins.
    let mut bumped = caller();
    bumped.rows[0].version = 91;
    assert_ne!(
        caller_snapshot(&binding(), &bumped).unwrap().digest(),
        snap.digest()
    );
}

#[test]
fn quota_caller_snapshot_fails_closed() {
    let err = |c: &CallerAcquisition| caller_snapshot(&binding(), c).unwrap_err();

    let mut c = caller();
    c.before = None;
    c.after = None;
    assert_eq!(err(&c), BindError::CallerAbsent);

    let mut c = caller();
    c.after.as_mut().unwrap().version = 78;
    assert_eq!(err(&c), BindError::CallerMoved);

    let set_cov = |c: &mut CallerAcquisition, value: String| {
        c.before.as_mut().unwrap().value = value.clone().into_bytes();
        c.after.as_mut().unwrap().value = value.into_bytes();
    };
    let mut c = caller();
    set_cov(
        &mut c,
        coverage_value("quota-state", AT - 30.0, AT - 30.0, false, 3),
    );
    assert_eq!(err(&c), BindError::CallerIncomplete);

    let mut c = caller();
    set_cov(
        &mut c,
        coverage_value("quota-state", AT - 301.0, AT - 301.0, true, 3),
    );
    assert_eq!(err(&c), BindError::CallerStale);

    let mut c = caller();
    set_cov(
        &mut c,
        coverage_value("quota-state", AT + 1.0, AT + 1.0, true, 3),
    );
    assert_eq!(err(&c), BindError::CallerAhead);

    let mut c = caller();
    set_cov(
        &mut c,
        coverage_value("quota", AT - 30.0, AT - 30.0, true, 3),
    );
    assert!(matches!(err(&c), BindError::OwnerMismatch { .. }));

    let mut c = caller();
    c.rows.pop();
    assert_eq!(
        err(&c),
        BindError::RowCount {
            source: "quota-state".into(),
            attested: 3,
            found: 2
        }
    );

    let mut c = caller();
    set_cov(
        &mut c,
        coverage_value("quota-state", AT - 30.0, AT - 30.0, true, 0),
    );
    c.rows.clear();
    assert_eq!(err(&c), BindError::CallerEmpty);

    let mut c = caller();
    c.rows[0].value = br#"{"open":true,"profile":"p9"}"#.to_vec();
    assert!(matches!(err(&c), BindError::KeyMismatch { .. }));

    let mut c = caller();
    c.rows[0].value = br#"{"open":"yes","profile":"p1"}"#.to_vec();
    assert!(matches!(err(&c), BindError::Malformed { .. }));

    let mut c = caller();
    c.rows[0].key = "state/p 1".into();
    assert!(matches!(err(&c), BindError::KeyMismatch { .. }));

    let mut c = caller();
    c.rows[0].namespace = ROTATION.into();
    assert!(matches!(err(&c), BindError::Foreign { .. }));

    let mut c = caller();
    c.before.as_mut().unwrap().key = "coverage/quota".into();
    c.after.as_mut().unwrap().key = "coverage/quota".into();
    assert!(matches!(err(&c), BindError::Foreign { .. }));

    let mut c = caller();
    let dup = c.rows[0].clone();
    c.rows.push(dup);
    assert!(matches!(err(&c), BindError::DuplicateRecord { .. }));
}

// ------------------------------------------------------ stage publication

fn planned(at: f64, prior: Option<&Record>) -> Result<Plan, PublishError> {
    let snapshot = produce(&binding(), &acquisition_at(at)).unwrap();
    let snap_caller = caller_snapshot(&binding(), &caller_at(at)).unwrap();
    plan(&binding(), &snapshot, &snap_caller, prior)
}

fn committed(plan: &Plan, version: u64) -> Record {
    Record::new(
        &plan.puts[0].namespace,
        &plan.puts[0].key,
        plan.puts[0].value.clone(),
        version,
    )
}

fn key_bytes(key: &str) -> String {
    key.bytes()
        .map(|b| b.to_string())
        .collect::<Vec<_>>()
        .join(",")
}

#[test]
fn first_stage_publishes_an_owned_receipt_under_an_absent_guard() {
    let p = planned(AT, None).unwrap();
    assert_eq!(p.transition, Transition::Initial);
    assert_eq!(
        p.guards,
        [Guard {
            namespace: STAGE.into(),
            key: RECEIPT_KEY.into(),
            expected: Expected::Absent
        }]
    );
    assert_eq!(p.puts.len(), 1);
    assert_eq!(
        (p.puts[0].namespace.as_str(), p.puts[0].key.as_str()),
        (STAGE, RECEIPT_KEY)
    );
    let r = &p.receipt;
    assert_eq!((r.owner.as_str(), r.at, r.previous), (OWNER, AT, None));
    assert_eq!(r.sources[&Source::Quota], 101);
    assert_eq!(r.caller_version, 77);
    assert_eq!(
        r.caller_digest,
        caller_snapshot(&binding(), &caller()).unwrap().digest()
    );
    assert_eq!(
        r.stage,
        produce(&binding(), &acquisition()).unwrap().canonical()
    );
    assert_eq!(p.puts[0].value, r.canonical().into_bytes());
    assert_eq!(Receipt::parse(&p.puts[0].value).unwrap(), *r);

    let tx = p.transaction(None);
    let key = key_bytes(RECEIPT_KEY);
    assert!(tx.starts_with(&format!(
        r#"{{"ack":"Flush","guards":[{{"namespace":"{STAGE}","key":[{key}],"expected":"Absent"}}],"lease_guards":[],"mutations":[{{"mutation":{{"namespace":"{STAGE}","key":[{key}],"op":{{"Put":{{"value":["#
    )));
    assert!(tx.ends_with("]}}}}]}"));
    let lease = LeaseGuard {
        namespace: STAGE.into(),
        resource: RECEIPT_KEY.into(),
        holder: "fixture-holder".into(),
        generation: 4,
        token: "t".into(),
    };
    assert!(p.transaction(Some(&lease)).contains(
        r#""lease_guards":[{"namespace":"fixture-stage","resource":"stage/receipt","holder":"fixture-holder","generation":4,"token":"t"}]"#
    ));

    let receipt = confirm(&p, &[5], &[committed(&p, 5)]).unwrap();
    assert_eq!(receipt, p.receipt);
}

#[test]
fn next_stage_advances_the_receipt_it_read() {
    let first = planned(AT, None).unwrap();
    let resident = committed(&first, 5);
    let next = planned(AT + 60.0, Some(&resident)).unwrap();
    assert_eq!(
        next.transition,
        Transition::Advance {
            from: AT,
            version: 5
        }
    );
    assert_eq!(next.guards[0].expected, Expected::Version(5));
    assert_eq!(next.receipt.previous, Some(5));
    assert!(
        next.transaction(None)
            .contains(r#""expected":{"Version":5}"#)
    );
    assert_eq!(
        confirm(&next, &[6], &[committed(&next, 6)]).unwrap().at,
        AT + 60.0
    );
    // A commit that did not move past the replaced version is refused.
    assert_eq!(
        confirm(&next, &[5], &[committed(&next, 5)]).unwrap_err(),
        PublishError::CommitMismatch
    );
}

#[test]
fn identical_inputs_plan_identical_receipt_bytes() {
    let a = planned(AT, None).unwrap();
    let b = planned(AT, None).unwrap();
    assert_eq!(a, b);
    assert_eq!(a.transaction(None), b.transaction(None));
}

#[test]
fn stage_transitions_refuse_foreign_stale_or_tampered_receipts() {
    let first = planned(AT, None).unwrap();
    let resident = committed(&first, 5);

    // Repeated or regressing clocks.
    assert_eq!(
        planned(AT, Some(&resident)).unwrap_err(),
        PublishError::StaleOrRepeated {
            resident: AT,
            at: AT
        }
    );
    let later = committed(&planned(AT + 60.0, None).unwrap(), 9);
    assert!(matches!(
        planned(AT, Some(&later)).unwrap_err(),
        PublishError::StaleOrRepeated { .. }
    ));

    // Another owner's receipt.
    let mut foreign = first.receipt.clone();
    foreign.owner = "fixture-other-owner".into();
    let foreign = Record::new(STAGE, RECEIPT_KEY, foreign.canonical(), 5);
    assert_eq!(
        planned(AT + 60.0, Some(&foreign)).unwrap_err(),
        PublishError::ForeignOwner("fixture-other-owner".into())
    );

    // The prior record is not the receipt key.
    let mut misplaced = resident.clone();
    misplaced.key = "stage/other".into();
    assert!(matches!(
        planned(AT + 60.0, Some(&misplaced)).unwrap_err(),
        PublishError::ForeignRecord { .. }
    ));
    let mut misplaced = resident.clone();
    misplaced.namespace = QUOTA.into();
    assert!(matches!(
        planned(AT + 60.0, Some(&misplaced)).unwrap_err(),
        PublishError::ForeignRecord { .. }
    ));

    let mut zero = resident.clone();
    zero.version = 0;
    assert_eq!(
        planned(AT + 60.0, Some(&zero)).unwrap_err(),
        PublishError::ZeroVersion
    );

    // Embedded stage no longer matches its digest.
    let mut tampered = first.receipt.clone();
    tampered.stage.push(' ');
    let tampered = Record::new(STAGE, RECEIPT_KEY, tampered.canonical(), 5);
    assert_eq!(
        planned(AT + 60.0, Some(&tampered)).unwrap_err(),
        PublishError::DigestMismatch
    );

    let other_protocol = String::from_utf8(resident.value.clone())
        .unwrap()
        .replace("native-slots-stage/v1", "native-slots-stage/v0");
    let other_protocol = Record::new(STAGE, RECEIPT_KEY, other_protocol, 5);
    assert_eq!(
        planned(AT + 60.0, Some(&other_protocol)).unwrap_err(),
        PublishError::ProtocolMismatch
    );

    // Non-canonical bytes (reformatted by another writer) are refused.
    let spaced = String::from_utf8(resident.value.clone())
        .unwrap()
        .replacen("{", "{ ", 1);
    let spaced = Record::new(STAGE, RECEIPT_KEY, spaced, 5);
    assert!(matches!(
        planned(AT + 60.0, Some(&spaced)).unwrap_err(),
        PublishError::MalformedReceipt(_)
    ));
    let garbage = Record::new(STAGE, RECEIPT_KEY, "{}", 5);
    assert_eq!(
        planned(AT + 60.0, Some(&garbage)).unwrap_err(),
        PublishError::ProtocolMismatch
    );
}

#[test]
fn caller_snapshot_from_another_pass_refuses_publication() {
    let snapshot = produce(&binding(), &acquisition()).unwrap();
    let other = caller_snapshot(&binding(), &caller_at(AT - 10.0)).unwrap();
    assert_eq!(
        plan(&binding(), &snapshot, &other, None).unwrap_err(),
        PublishError::CallerClock
    );
}

#[test]
fn confirmation_requires_the_exact_committed_readback() {
    let p = planned(AT, None).unwrap();
    let good = committed(&p, 5);
    assert_eq!(
        confirm(&p, &[], std::slice::from_ref(&good)).unwrap_err(),
        PublishError::CommitMismatch
    );
    assert_eq!(
        confirm(&p, &[0], std::slice::from_ref(&good)).unwrap_err(),
        PublishError::CommitMismatch
    );
    assert_eq!(
        confirm(&p, &[5, 6], std::slice::from_ref(&good)).unwrap_err(),
        PublishError::CommitMismatch
    );
    assert!(matches!(
        confirm(&p, &[5], &[]).unwrap_err(),
        PublishError::ReadbackMismatch(_)
    ));
    let mut other_bytes = good.clone();
    other_bytes.value.push(b' ');
    assert!(matches!(
        confirm(&p, &[5], &[other_bytes]).unwrap_err(),
        PublishError::ReadbackMismatch(_)
    ));
    assert!(matches!(
        confirm(&p, &[5], &[committed(&p, 6)]).unwrap_err(),
        PublishError::ReadbackMismatch(_)
    ));
    let mut elsewhere = good.clone();
    elsewhere.namespace = QUOTA.into();
    assert!(matches!(
        confirm(&p, &[5], &[elsewhere]).unwrap_err(),
        PublishError::ReadbackMismatch(_)
    ));
    assert!(matches!(
        confirm(&p, &[5], &[good.clone(), good]).unwrap_err(),
        PublishError::ReadbackMismatch(_)
    ));
}
