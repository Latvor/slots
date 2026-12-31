// Controls for the native bus v2 record binding. Every record is supplied in
// memory exactly as a host would read it; no store, bus, file, process or clock
// is opened. Namespaces, owners, profiles and instances are fixture strings.
use slots_allocator::cache::{PassCache, PassRecords};
use slots_allocator::deadline::{Clock, WeeklyRead, WeeklySnapshot, member_key};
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
        r#"{{"at":{at},"catch":null,"drawn_s":null,"event":"{event}","group":"g","pillar":{pillar},"rule":"r","{extra}":null}}"#,
        extra = concat!("s", "eat")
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

// The publisher emits flat objects. Check even the fields ignored by bind.
#[test]
fn publisher_projection_keys() {
    let acq = acquisition();
    for row in &acq.rows {
        let expected: &[&str] = match row.namespace.as_str() {
            QUOTA => &["at", "event", "profile"],
            ROTATION => &[
                "at",
                "catch",
                "drawn_s",
                "event",
                "group",
                "pillar",
                "rule",
                concat!("se", "at"),
            ],
            DEMAND => &[
                "at",
                "could_use",
                "instance",
                "phase_waiting",
                "running",
                "wake_pending",
            ],
            _ => panic!("unexpected source"),
        };
        let text = std::str::from_utf8(&row.value).unwrap();
        let fields = text.strip_prefix('{').unwrap().strip_suffix('}').unwrap();
        let mut keys: Vec<_> = fields
            .split(',')
            .map(|field| field.split_once(':').unwrap().0.trim().trim_matches('"'))
            .collect();
        keys.sort_unstable();
        assert_eq!(keys.as_slice(), expected, "{}", row.key);
    }
    bind(&binding(), &acq).unwrap();
}

#[test]
fn demand_cap_is_decoded_before_projection() {
    let base = acquisition();
    let key = demand_key("site/aa");
    for (value, expected) in [
        (None, None),
        (Some("null"), None),
        (Some("4"), Some(4)),
        (Some(r#""4""#), None),
        (Some("-1"), None),
    ] {
        let mut acq = base.clone();
        let row = acq.rows.iter_mut().find(|r| r.key == key).unwrap();
        if let Some(token) = value {
            *row = change(row, "}", &format!(r#","max_acting":{token}}}"#));
        }
        if matches!(value, Some("-1" | r#""4""#)) {
            assert_eq!(
                bind_err(&acq),
                BindError::Malformed {
                    key: key.clone(),
                    reason: "demand limit is not a count"
                }
            );
        } else {
            let input = bind(&binding(), &acq).unwrap();
            let demand = input
                .demand
                .iter()
                .find(|d| d.instance == "site/aa")
                .unwrap();
            assert_eq!(demand.max_acting, expected);
        }
    }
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
            demand_row(at - 10.0, "site/aa", 2, 5, false),
            demand_row(at - 20.0, "site/bb", 1, 3, true),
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
        demand_key(r"Site\Aa"),
        "demand/434a66c1d7e9a5fcfbfbef85cc0d7c63893b4ca98c7ee29c3dbe3e965ff601a9"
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
        .find(|d| d.instance == "site/bb")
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
    let attestation = decode_source_window(&other, "quota").unwrap();
    assert!(attestation.complete);
    assert_eq!(attestation.version, 101);
    other.value = coverage_value("rotation", AT - 4000.0, AT - 2.0, true, 4).into_bytes();
    assert!(matches!(
        decode_source_window(&other, "quota"),
        Err(BindError::OwnerMismatch { .. })
    ));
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
    assert!(matches!(
        decode_source_window(&acq.before[1], "rotation"),
        Err(BindError::ProtocolMismatch { .. })
    ));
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
    acq.rows[7].key = demand_key("site/cc");
    assert!(matches!(bind_err(&acq), BindError::KeyMismatch { .. }));
    let mut acq = acquisition();
    let mut upper = demand_row(AT - 10.0, "Site/Aa", 2, 5, false);
    upper.key = demand_key("site/aa");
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
        .push(demand_row(AT - 5.0, "site/cc", 0, 1, false));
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
    assert_eq!(p.guards.len(), 5);
    assert_eq!(
        p.guards[0],
        Guard {
            namespace: STAGE.into(),
            key: RECEIPT_KEY.into(),
            expected: Expected::Absent
        }
    );
    assert!(p.guards.contains(&Guard {
        namespace: QUOTA.into(),
        key: QUOTA_STATE_COVERAGE_KEY.into(),
        expected: Expected::Version(77)
    }));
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
        r#"{{"ack":"Flush","guards":[{{"namespace":"{STAGE}","key":[{key}],"expected":"Absent"}},"#
    )));
    assert!(tx.contains(&format!(
        r#""lease_guards":[],"mutations":[{{"mutation":{{"namespace":"{STAGE}","key":[{key}],"op":{{"Put":{{"value":["#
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

// Rotation holds naming no subject, the literal "?" and "" keep their exact
// identities through native acquisition, publication planning, receipt parsing
// and confirmed readback. An omitted subject equals a null one and row order
// is immaterial, while swapping the times of the missing and "?" subjects
// changes the receipt bytes and refuses cross-confirmation.
#[test]
fn native_hold_identity_survives_receipt_readback() {
    let b = binding();
    let c = caller_snapshot(&b, &caller()).unwrap();
    let make = |swap: bool, omit: bool, reverse: bool| {
        let mut a = acquisition();
        a.rows.retain(|row| row.namespace != ROTATION);
        let mut subjects = [None, Some("?"), Some("")];
        if swap {
            subjects.swap(0, 1);
        }
        for (i, subject) in subjects.into_iter().enumerate() {
            let mut row = rotation_row(
                AT - 300.0 + 100.0 * i as f64,
                100 * (i as u64 + 1),
                "rotation-held",
                subject,
            );
            if omit && subject.is_none() {
                let text = String::from_utf8(row.value).unwrap();
                assert!(text.contains("\"pillar\":null,"));
                row.value = text.replace("\"pillar\":null,", "").into_bytes();
            }
            a.rows.push(row);
        }
        if reverse {
            a.rows.reverse();
        }
        let snap = produce(&b, &a).unwrap();
        assert_eq!(
            snap.rotation
                .iter()
                .map(|e| e.subject.as_deref())
                .collect::<Vec<_>>(),
            subjects
        );
        let p = plan(&b, &snap, &c, None).unwrap();
        let row = committed(&p, 500);
        let parsed = Receipt::parse(&row.value).unwrap();
        assert_eq!(parsed, confirm(&p, &[500], &[row]).unwrap());
        assert_eq!(parsed.stage, snap.canonical());
        (snap, p)
    };
    let (s, p) = make(false, false, false);
    let (t, q) = make(true, false, false);

    assert_ne!(s.digest(), t.digest());
    assert_ne!(p.receipt.stage, q.receipt.stage);
    assert_eq!(p.puts, make(false, false, true).1.puts);
    assert_eq!(p.puts, make(false, true, false).1.puts);
    assert!(matches!(
        confirm(&p, &[500], &[committed(&q, 500)]),
        Err(PublishError::ReadbackMismatch(_))
    ));
    for (receipt, first, second) in [(&p.receipt, "null", "\"?\""), (&q.receipt, "\"?\"", "null")] {
        for (age, value) in [(300, first), (200, second), (100, "\"\"")] {
            let expected = format!(
                r#"{{"at":{},"kind":"rotation-held","subject":{value}}}"#,
                AT - age as f64
            );
            assert!(receipt.stage.contains(&expected));
        }
    }
}

const AT_US: u64 = 1_796_160_000_000_000;

fn clock(us: u64) -> Clock {
    Clock::new(us, us).unwrap()
}

fn weekly_rows(profile: &str, seen: u64, reset: u64, deadline: u64) -> (Record, Record) {
    let member = member_key("backend", profile).unwrap();
    let tuple = format!(r#"["backend","{profile}","seven_day"]"#);
    let hash = "a".repeat(64);
    let window = format!(
        r#"{{"v":1,"member":{tuple},"source_id":"meter","source_cursor":"2","obs_seq":2,"reset_generation":17,"observed_resets_at":{reset},"observed_at":{seen},"raw_digest":"{hash}","quality":"known","used_ppm":100}}"#
    );
    let head = format!(
        r#"{{"v":1,"member":{tuple},"override_id":"b369a6de-daff-40d6-b015-381fc0df844d","bound_resets_at":{reset},"bound_generation":17,"bound_obs_seq":1,"bound_raw_digest":"{hash}","override_deadline":{deadline},"set_at":{seen},"state":"armed","terminal_event_id":null}}"#
    );
    (
        Record::new(QUOTA, &format!("window/v1/{member}"), window, 11),
        Record::new(
            QUOTA,
            &format!("temp_deadline_override/v1/head/{member}"),
            head,
            12,
        ),
    )
}

fn weekly_read<'a>(
    profile: &'a str,
    observation: &'a Record,
    head: Option<&'a Record>,
) -> WeeklyRead<'a> {
    WeeklyRead {
        profile,
        backend: "backend",
        incarnation: profile,
        observation,
        head,
    }
}

fn change(row: &Record, from: &str, to: &str) -> Record {
    let mut r = row.clone();
    let text = std::str::from_utf8(&r.value).unwrap();
    assert!(text.contains(from));
    r.value = text.replace(from, to).into_bytes();
    r
}

#[test]
fn weekly_deadlines_use_exact_owner_identity_time_and_generation() {
    // The two adjacent microseconds round to the same binary64 value.
    let d = (1_u64 << 53) + 1;
    let (obs, head) = weekly_rows("p1", d - 10, d + 1000, d);
    let resolve = |obs: &Record, head: Option<&Record>, time| {
        WeeklySnapshot::bind(&binding(), time, &[weekly_read("p1", obs, head)])
    };
    assert_eq!(
        member_key("backend", "p1").unwrap(),
        "WyJiYWNrZW5kIiwicDEiLCJzZXZlbl9kYXkiXQ"
    );
    let before = resolve(&obs, Some(&head), clock(d - 1)).unwrap();
    let h = &before.windows()["p1"];
    assert!(h.override_active);
    assert_eq!(
        (h.effective_deadline_us, h.raw_reset_us, h.valid_until_us),
        (d, d + 1000, d)
    );
    assert_eq!(before.weekly_hours("p1"), Some(1.0 / 3_600_000_000.0));
    assert_eq!(before.slot_capacity_hours("p1"), Some(0.05));
    assert!(!before.valid_at(clock(d)));
    for t in [clock(d), clock(d + 1), Clock::new(d - 1, d).unwrap()] {
        let s = resolve(&obs, Some(&head), t).unwrap();
        assert!(!s.windows()["p1"].override_active);
        assert_eq!(s.windows()["p1"].effective_deadline_us, d + 1000);
    }
    let retired = change(
        &head,
        r#""state":"armed","terminal_event_id":null"#,
        r#""state":"retired","terminal_event_id":"event/1""#,
    );
    let next_generation = change(&obs, r#""reset_generation":17"#, r#""reset_generation":18"#);
    let corrected = change(&obs, &(d + 1000).to_string(), &(d + 1001).to_string());
    for (o, h) in [
        (&obs, None),
        (&obs, Some(&retired)),
        (&next_generation, Some(&head)),
        (&corrected, Some(&head)),
    ] {
        assert!(!resolve(o, h, clock(d - 1)).unwrap().windows()["p1"].override_active);
    }
    let unavailable = "weekly observation unavailable at this clock";
    let inconsistent = "inconsistent override evidence";
    for (bad, key, reason) in [
        (
            change(&obs, r#""known""#, r#""unknown""#),
            &obs.key,
            unavailable,
        ),
        (
            change(&obs, r#""p1""#, r#""p2""#),
            &obs.key,
            "wrong weekly protocol or member",
        ),
        (
            change(&obs, r#""obs_seq":2"#, r#""obs_seq":0"#),
            &head.key,
            inconsistent,
        ),
        (
            change(&obs, &(d + 1000).to_string(), "9223372036854775808"),
            &obs.key,
            "timestamp exceeds signed microseconds",
        ),
        (
            change(&obs, &(d + 1000).to_string(), &format!("{}.01", d + 1000)),
            &obs.key,
            "expected an unsigned integer",
        ),
    ] {
        assert_eq!(
            resolve(&bad, Some(&head), clock(d - 1)).unwrap_err(),
            BindError::Malformed {
                key: key.clone(),
                reason
            }
        );
    }
    let wrong_digest = change(
        &change(&head, r#""bound_obs_seq":1"#, r#""bound_obs_seq":2"#),
        &"a".repeat(64),
        &"b".repeat(64),
    );
    assert_eq!(
        resolve(&obs, Some(&wrong_digest), clock(d - 1)).unwrap_err(),
        BindError::Malformed {
            key: head.key.clone(),
            reason: inconsistent
        }
    );
    let mut foreign = head.clone();
    foreign.namespace = STAGE.into();
    assert_eq!(
        resolve(&obs, Some(&foreign), clock(d - 1)).unwrap_err(),
        BindError::Foreign {
            namespace: foreign.namespace.clone(),
            key: foreign.key.clone()
        }
    );
    assert_eq!(
        resolve(&obs, Some(&head), clock(d - 11)).unwrap_err(),
        BindError::Malformed {
            key: obs.key.clone(),
            reason: unavailable
        }
    );
    let (old, _) = weekly_rows("p1", AT_US - 300_000_000, AT_US + 100, AT_US + 1);
    let valid = resolve(&old, None, clock(AT_US)).unwrap();
    assert_eq!(valid.windows()["p1"].effective_deadline_us, AT_US + 100);
    assert_eq!(valid.windows()["p1"].valid_until_us, AT_US + 1);
    assert_eq!(
        resolve(&old, None, clock(AT_US + 1)).unwrap_err(),
        BindError::Malformed {
            key: old.key.clone(),
            reason: unavailable
        }
    );
}

#[test]
fn weekly_receipt_binds_members_absence_and_source_guards() {
    let now = clock(AT_US);
    let (a, head) = weekly_rows("p1", AT_US - 1, AT_US + 8_000_000, AT_US + 120);
    let (b, _) = weekly_rows("p2", AT_US - 1, AT_US + 9_000_000, AT_US + 120);
    let (c, _) = weekly_rows("p3", AT_US - 1, AT_US + 10_000_000, AT_US + 120);
    let stage = produce(&binding(), &acquisition()).unwrap();
    let caller = caller_snapshot(&binding(), &caller()).unwrap();
    let make = |head: Option<&Record>| {
        WeeklySnapshot::bind(
            &binding(),
            now,
            &[
                weekly_read("p3", &c, None),
                weekly_read("p1", &a, head),
                weekly_read("p2", &b, None),
            ],
        )
        .unwrap()
    };
    let weekly = make(Some(&head));
    let plan = plan_with_deadlines(&binding(), &stage, &caller, None, &weekly, now).unwrap();
    assert_eq!(plan.guards.len(), 11);
    for (key, expected) in [
        (a.key.clone(), Expected::Version(11)),
        (head.key.clone(), Expected::Version(12)),
        (
            format!(
                "temp_deadline_override/v1/head/{}",
                member_key("backend", "p2").unwrap()
            ),
            Expected::Absent,
        ),
        (
            QUOTA_STATE_COVERAGE_KEY.into(),
            Expected::Version(caller.version),
        ),
    ] {
        assert!(plan.guards.contains(&Guard {
            namespace: QUOTA.into(),
            key,
            expected
        }));
    }
    let baseline =
        plan_with_deadlines(&binding(), &stage, &caller, None, &make(None), now).unwrap();
    assert_ne!(baseline.receipt.digest, plan.receipt.digest);
    assert_ne!(baseline.receipt.caller_digest, plan.receipt.caller_digest);
    assert!(plan.receipt.stage.contains(r#""override_active":true"#));
    assert_eq!(
        Receipt::parse(&plan.puts[0].value).unwrap(),
        confirm(&plan, &[55], &[committed(&plan, 55)]).unwrap()
    );
    // The public planner checks clock identity before projection validity.
    assert!(weekly.valid_at(now));
    assert!(weekly.valid_at(clock(AT_US + 119)));
    assert!(!weekly.valid_at(clock(AT_US + 120)));
    assert!(matches!(
        plan_with_deadlines(
            &binding(),
            &stage,
            &caller,
            None,
            &weekly,
            clock(AT_US + 119)
        ),
        Err(PublishError::CallerClock)
    ));
    assert!(matches!(
        plan_with_deadlines(
            &binding(),
            &stage,
            &caller,
            None,
            &weekly,
            clock(AT_US + 120)
        ),
        Err(PublishError::CallerClock)
    ));
    let only_first = [weekly_read("p1", &a, Some(&head))];
    let without_second = [
        weekly_read("p1", &a, Some(&head)),
        weekly_read("p3", &c, None),
    ];
    for members in [&only_first[..], &without_second[..]] {
        let partial = WeeklySnapshot::bind(&binding(), now, members).unwrap();
        assert!(partial.valid_at(now));
        assert!(matches!(
            plan_with_deadlines(&binding(), &stage, &caller, None, &partial, now),
            Err(PublishError::WeeklyEvidence("unbound profile"))
        ));
    }
}

fn pass_records(revision: u64) -> PassRecords {
    PassRecords {
        revision,
        clock: clock(AT_US),
        valid_until_us: AT_US + 5_000_000,
        stage: acquisition(),
        caller: caller(),
        weekly: None,
    }
}

#[test]
fn cached_weekly_capacity_expires_at_the_first_source_or_deadline_boundary() {
    for (deadline, exclusive) in [
        (AT_US + 20, AT_US + 20),
        (AT_US + 90_000_000, AT_US + 58_000_001),
    ] {
        let cache = PassCache::new(binding(), "inputs").unwrap();
        let pass = cache
            .get_or_load(1, clock(AT_US), |binding| {
                let (obs, head) = weekly_rows("p1", AT_US, AT_US + 2 * 3_600_000_000, deadline);
                let weekly = WeeklySnapshot::bind(
                    binding,
                    clock(AT_US),
                    &[weekly_read("p1", &obs, Some(&head))],
                )?;
                let mut records = pass_records(1);
                records.valid_until_us = AT_US + 200_000_000;
                records.stage.pools.truncate(1);
                let pool = &mut records.stage.pools[0];
                pool.profiles = vec!["p1".into()];
                pool.capacity = weekly.slot_capacity_hours("p1").map(|hours| 1.0 / hours);
                records.weekly = Some(weekly);
                Ok(records)
            })
            .unwrap();
        let plan = pass.plan(None, clock(exclusive - 1)).unwrap();
        assert!(plan.receipt.stage.contains(r#""capacity":20"#));
        assert!(matches!(
            pass.plan(None, clock(exclusive)),
            Err(PublishError::CallerClock)
        ));
        assert!(matches!(
            cache.get_or_load(1, clock(exclusive), |_| unreachable!()),
            Err(BindError::InvalidClock)
        ));
    }
}

#[test]
fn a_hundred_concurrent_readers_share_one_decode_and_one_acquisition() {
    use std::sync::{
        Arc, Barrier,
        atomic::{AtomicUsize, Ordering},
    };
    let cache = PassCache::new(binding(), "inputs").unwrap();
    let gate = Barrier::new(100);
    let loads = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        let threads: Vec<_> = (0..100)
            .map(|_| {
                scope.spawn(|| {
                    gate.wait();
                    cache
                        .get_or_load(8, clock(AT_US + 1), |_| {
                            loads.fetch_add(1, Ordering::Relaxed);
                            Ok(pass_records(8))
                        })
                        .unwrap()
                })
            })
            .collect();
        let passes: Vec<_> = threads.into_iter().map(|t| t.join().unwrap()).collect();
        assert!(passes.iter().all(|p| Arc::ptr_eq(p, &passes[0])));
    });
    assert_eq!(loads.load(Ordering::Relaxed), 1);
    let pass = cache
        .get_or_load(8, clock(AT_US + 3), |_| unreachable!())
        .unwrap();
    let guards = pass.plan(None, clock(AT_US + 4)).unwrap().guards;
    assert_eq!(guards.len(), 6);
    assert!(guards.contains(&Guard {
        namespace: STAGE.into(),
        key: "inputs".into(),
        expected: Expected::Version(8)
    }));
    assert!(matches!(
        pass.plan(None, clock(AT_US + 5_000_000)),
        Err(PublishError::CallerClock)
    ));
    assert!(matches!(
        cache.get_or_load(8, clock(AT_US + 5_000_000), |_| unreachable!()),
        Err(BindError::InvalidClock)
    ));
    assert!(matches!(
        cache.get_or_load(9, clock(AT_US), |_| Ok(pass_records(8))),
        Err(BindError::CallerMoved)
    ));
    assert!(matches!(
        cache.get_or_load(8, clock(AT_US), |_| unreachable!()),
        Err(BindError::CallerMoved)
    ));
    let replaced = cache
        .get_or_load(9, clock(AT_US), |_| Ok(pass_records(9)))
        .unwrap();
    assert!(!Arc::ptr_eq(&pass, &replaced));
    assert_eq!(
        pass.plan(None, clock(AT_US)).unwrap_err(),
        PublishError::PassReplaced
    );
}

#[test]
fn demand_row_refuses_non_bool_wake_pending_even_when_phase_waiting_is_true() {
    let mut acq = acquisition();
    let row = acq
        .rows
        .iter_mut()
        .find(|r| r.key.starts_with("demand/"))
        .unwrap();
    let original = String::from_utf8(row.value.clone()).unwrap();
    let bad = original
        .replace(r#""phase_waiting":false"#, r#""phase_waiting":true"#)
        .replace(r#""wake_pending":null"#, r#""wake_pending":"yes""#);
    assert_ne!(bad, original);
    assert!(bad.contains(r#""phase_waiting":true"#));
    row.value = bad.into_bytes();
    assert!(matches!(
        bind(&binding(), &acq),
        Err(BindError::Malformed { .. })
    ));
}

#[test]
fn direct_plan_refuses_zero_version_snapshot_and_fences_coverage_versions() {
    let mut stage = produce(&binding(), &acquisition()).unwrap();
    let caller = caller_snapshot(&binding(), &caller()).unwrap();
    stage.versions.insert(Source::Quota, 0);
    assert_eq!(
        plan(&binding(), &stage, &caller, None).unwrap_err(),
        PublishError::MissingCoverageVersion
    );

    let stage = produce(&binding(), &acquisition()).unwrap();
    let mut zero_caller = caller.clone();
    zero_caller.version = 0;
    assert_eq!(
        plan(&binding(), &stage, &zero_caller, None).unwrap_err(),
        PublishError::MissingCoverageVersion
    );

    let direct = plan(&binding(), &stage, &caller, None).unwrap();
    assert_eq!(direct.guards.len(), 5);
    for source in Source::ALL {
        assert!(direct.guards.contains(&Guard {
            namespace: binding().namespace(source).into(),
            key: Binding::coverage_key(source),
            expected: Expected::Version(stage.versions[&source]),
        }));
    }
    assert!(direct.guards.contains(&Guard {
        namespace: binding().namespace(Source::Quota).into(),
        key: QUOTA_STATE_COVERAGE_KEY.into(),
        expected: Expected::Version(caller.version),
    }));
}

#[test]
fn retired_weekly_head_above_current_seq_and_generation_binds_inactive_with_version_guard() {
    let d = (1_u64 << 53) + 1;
    let (obs, head) = weekly_rows("p1", d - 10, d + 1000, d);
    let retired = change(
        &change(
            &change(
                &head,
                r#""state":"armed","terminal_event_id":null"#,
                r#""state":"retired","terminal_event_id":"event/1""#,
            ),
            r#""bound_obs_seq":1"#,
            r#""bound_obs_seq":99"#,
        ),
        r#""bound_generation":17"#,
        r#""bound_generation":42"#,
    );
    let restarted_obs = change(
        &change(&obs, r#""obs_seq":2"#, r#""obs_seq":1"#),
        r#""reset_generation":17"#,
        r#""reset_generation":3"#,
    );
    let snap = WeeklySnapshot::bind(
        &binding(),
        clock(d - 1),
        &[weekly_read("p1", &restarted_obs, Some(&retired))],
    )
    .unwrap();
    let h = &snap.windows()["p1"];
    assert!(!h.override_active);
    assert_eq!(h.head_version, Some(retired.version));
    assert!(snap.guards().any(|g| g
        == Guard {
            namespace: QUOTA.into(),
            key: retired.key.clone(),
            expected: Expected::Version(retired.version),
        }));
}

// Simulate the direct publisher's guarded write with independent source
// records. No weekly input or live store participates in this fixture.
struct CoverageStore {
    input: Acquisition,
    caller: CallerAcquisition,
    receipt: Option<Record>,
    seq: u64,
}

impl CoverageStore {
    fn new(advance: bool) -> Self {
        let mut store = Self {
            input: acquisition(),
            caller: caller(),
            receipt: advance.then(|| committed(&planned(AT - 60.0, None).unwrap(), 500)),
            seq: 500,
        };
        if advance {
            for index in 0..4 {
                store.republish(index);
            }
        }
        store
    }

    fn markers(&self) -> impl Iterator<Item = &Record> {
        self.input.before.iter().chain(self.caller.before.iter())
    }

    fn read_plan(&self) -> Plan {
        let b = binding();
        let stage = produce(&b, &self.input).unwrap();
        let caller = caller_snapshot(&b, &self.caller).unwrap();
        let p = plan(&b, &stage, &caller, self.receipt.as_ref()).unwrap();
        assert_eq!(p.guards.len(), 5);
        assert_eq!(self.markers().count(), 4);
        let expected = self
            .receipt
            .as_ref()
            .map_or(Expected::Absent, |r| Expected::Version(r.version));
        assert!(p.guards.contains(&Guard {
            namespace: STAGE.into(),
            key: RECEIPT_KEY.into(),
            expected
        }));
        let tx = p.transaction(None);
        for row in self.markers() {
            let guard = Guard {
                namespace: row.namespace.clone(),
                key: row.key.clone(),
                expected: Expected::Version(row.version),
            };
            assert!(p.guards.contains(&guard));
            let wire = format!(
                r#"{{"namespace":"{}","key":[{}],"expected":{{"Version":{}}}}}"#,
                row.namespace,
                key_bytes(&row.key),
                row.version
            );
            assert_eq!(tx.matches(&wire).count(), 1);
        }
        p
    }

    // Advance one key, keeping its bytes unchanged and both reads coherent.
    fn republish(&mut self, index: usize) {
        self.seq += 1;
        if index < self.input.before.len() {
            self.input.before[index].version = self.seq;
            self.input.after[index].version = self.seq;
        } else {
            assert_eq!(index, self.input.before.len());
            self.caller.before.as_mut().unwrap().version = self.seq;
            self.caller.after.as_mut().unwrap().version = self.seq;
        }
    }

    fn commit(&mut self, p: &Plan) -> Option<u64> {
        for g in &p.guards {
            let observed = self
                .markers()
                .chain(self.receipt.iter())
                .find(|row| row.namespace == g.namespace && row.key == g.key)
                .map_or(Expected::Absent, |row| Expected::Version(row.version));
            if observed != g.expected {
                return None;
            }
        }
        assert_eq!(p.puts.len(), 1);
        self.seq += 1;
        self.receipt = Some(committed(p, self.seq));
        Some(self.seq)
    }
}

#[test]
fn coverage_conflict_does_not_refresh_a_cached_pass_at_the_same_revision() {
    for advance in [false, true] {
        let prior = advance.then(|| committed(&planned(AT - 60.0, None).unwrap(), 500));
        let mut store = CoverageStore::new(false);
        store.receipt = prior.clone();
        store.seq = 501;
        // Only the simulated guard lookup sees the host revision record.
        store
            .input
            .before
            .push(Record::new(STAGE, "inputs", "{}", 501));
        let cache = PassCache::new(binding(), "inputs").unwrap();
        let now = clock(AT_US);
        let pass = cache
            .get_or_load(501, now, |_| Ok(pass_records(501)))
            .unwrap();
        let stale = pass.plan(prior.as_ref(), now).unwrap();
        store.republish(2);
        assert_eq!(store.commit(&stale), None);

        let later = clock(AT_US + 1);
        let calls = std::cell::Cell::new(0);
        let demand_version = store.input.before[2].version;
        let reload = |_: &Binding| {
            calls.set(calls.get() + 1);
            let mut records = pass_records(501);
            records.stage.before[2].version = demand_version;
            records.stage.after[2].version = demand_version;
            Ok(records)
        };
        let retry = cache.get_or_load(501, later, reload).unwrap();
        assert!(std::sync::Arc::ptr_eq(&pass, &retry));
        let again = retry.plan(prior.as_ref(), later).unwrap();
        assert_eq!(again, stale);
        assert_eq!(store.commit(&again), None);
        assert_eq!(store.receipt, prior);
        assert_eq!(store.seq, 502);
        assert_eq!(
            cache
                .get_or_load(501, clock(AT_US + 5_000_000), reload)
                .unwrap_err(),
            BindError::InvalidClock
        );
        assert_eq!(calls.get(), 0);

        // An independent host acquisition can observe the new coverage.
        let fresh = PassCache::new(binding(), "inputs").unwrap();
        let current = fresh
            .get_or_load(501, later, reload)
            .unwrap()
            .plan(prior.as_ref(), later)
            .unwrap();
        assert_eq!(calls.get(), 1);
        assert_eq!(current.transition, stale.transition);
        assert_ne!(current.guards, stale.guards);
        assert_eq!(store.commit(&current), Some(503));
        assert_eq!(
            confirm(&current, &[503], &[store.receipt.unwrap()]).unwrap(),
            current.receipt
        );
    }
}

fn publish_direct(store: &mut CoverageStore) -> Plan {
    let plan = store.read_plan();
    let version = store.commit(&plan).unwrap();
    let row = store.receipt.as_ref().unwrap();
    assert_eq!(
        confirm(&plan, &[version], std::slice::from_ref(row)).unwrap(),
        plan.receipt
    );
    plan
}

#[test]
fn caller_membership_does_not_date_a_profile_read_against_a_reopen() {
    let publish = |read_at: Option<f64>, open: bool| {
        let mut store = CoverageStore::new(false);
        store.input.rows[0] = quota_row(AT - 60.0, 100, "closed", Some("p1"));
        store.input.rows[1] = quota_row(AT - 40.0, 200, "opened", Some("p1"));
        let time = read_at.map_or(String::new(), |t| format!(r#","read_at":{t}"#));
        store.caller.rows[0].value =
            format!(r#"{{"open":{open},"profile":"p1"{time}}}"#).into_bytes();
        let caller = caller_snapshot(&binding(), &store.caller).unwrap();
        assert_eq!(caller.open_profiles().contains(&"p1"), open);
        let plan = publish_direct(&mut store);
        assert!(plan.receipt.stage.contains(r#""event":"opened""#));
        plan.puts
    };
    let before = publish(Some(AT - 50.0), true);
    assert_eq!(before, publish(Some(AT - 35.0), true));
    assert_eq!(before, publish(None, true));
    assert_ne!(before, publish(None, false));
}

#[test]
fn advancing_passes_check_caller_freshness_independently() {
    let mut first = CoverageStore::new(false);
    assert_eq!(publish_direct(&mut first).transition, Transition::Initial);
    let at = AT + 1.0;
    let next = |sample, open| {
        let mut store = CoverageStore {
            input: acquisition_at(at),
            caller: caller_at(at),
            receipt: first.receipt.clone(),
            seq: first.seq,
        };
        store.input.rows = first.input.rows.clone();
        for index in 0..3 {
            store.republish(index);
        }
        store.seq += 1;
        store.caller.rows[1] = state_row("p2", open, store.seq);
        store.caller.before.as_mut().unwrap().value =
            coverage_value("quota-state", sample, sample, true, 3).into_bytes();
        store.caller.after = store.caller.before.clone();
        store.republish(3);
        store
    };

    // A later pass can bind a younger or older view of the same closed profile.
    let limit = at - CALLER_FRESHNESS_S;
    let mut older = next(limit, true);
    let mut newer = next(at, false);
    let old = publish_direct(&mut older);
    let new = publish_direct(&mut newer);
    assert_eq!(
        old.transition,
        Transition::Advance {
            from: AT,
            version: first.seq
        }
    );
    assert_eq!(old.guards, new.guards);
    assert_eq!(old.receipt.stage, new.receipt.stage);
    assert_ne!(old.receipt.caller_digest, new.receipt.caller_digest);
    assert_eq!(
        confirm(&old, &[newer.seq], &[newer.receipt.unwrap()]).unwrap_err(),
        PublishError::ReadbackMismatch(RECEIPT_KEY.into())
    );
    for (sample, error) in [
        (limit - 1.0, BindError::CallerStale),
        (at + 1.0, BindError::CallerAhead),
    ] {
        assert_eq!(
            caller_snapshot(&binding(), &next(sample, true).caller).unwrap_err(),
            error
        );
    }
    let mut moved = next(limit, true);
    moved.republish(3);
    assert_eq!(moved.commit(&old), None);
}

#[test]
fn direct_coverage_change_before_commit_requires_reacquisition() {
    for advance in [false, true] {
        for index in 0..4 {
            let mut store = CoverageStore::new(advance);
            let prior = store.receipt.clone();
            let stale = store.read_plan();
            assert_eq!(stale.receipt.previous, prior.as_ref().map(|r| r.version));
            store.republish(index);
            let seq = store.seq;
            assert_eq!(store.commit(&stale), None);
            assert_eq!(store.seq, seq);
            assert_eq!(store.receipt, prior);

            let fresh = store.read_plan();
            assert_eq!(fresh.transition, stale.transition);
            assert_ne!(fresh.receipt, stale.receipt);
            let version = store.commit(&fresh).unwrap();
            assert_eq!(version, seq + 1);
            let row = store.receipt.unwrap();
            assert_eq!(
                confirm(&fresh, &[version], std::slice::from_ref(&row)).unwrap(),
                fresh.receipt
            );
            assert_eq!(
                confirm(&stale, &[version], &[row]).unwrap_err(),
                PublishError::ReadbackMismatch(RECEIPT_KEY.into())
            );
        }
    }
}

#[test]
fn direct_coverage_change_after_commit_preserves_exact_confirmation() {
    for advance in [false, true] {
        for index in 0..4 {
            let mut store = CoverageStore::new(advance);
            let p = store.read_plan();
            let version = store.commit(&p).unwrap();
            store.republish(index);
            assert_eq!(store.seq, version + 1);
            let mut row = store.receipt.unwrap();
            assert_eq!(
                confirm(&p, &[version], std::slice::from_ref(&row)).unwrap(),
                p.receipt
            );
            row.version = store.seq;
            assert_eq!(
                confirm(&p, &[version], &[row]).unwrap_err(),
                PublishError::ReadbackMismatch(RECEIPT_KEY.into())
            );
        }
    }
}

// Model a producer exposing a changed profile before republishing coverage.
// The digest records the difference, but only coverage fences the write.
#[test]
fn quota_state_digest_distinguishes_reads_that_share_publication_guards() {
    let b = binding();
    let stage = produce(&b, &acquisition()).unwrap();
    let mut input = caller();
    let before = caller_snapshot(&b, &input).unwrap();
    input.rows[0] = state_row("p1", false, 105);
    let changed = caller_snapshot(&b, &input).unwrap();
    assert_eq!(before.open_profiles(), ["p1", "p3"]);
    assert_eq!(changed.open_profiles(), ["p3"]);
    assert_eq!(before.version, changed.version);

    input.after.as_mut().unwrap().version = 107;
    assert_eq!(
        caller_snapshot(&b, &input).unwrap_err(),
        BindError::CallerMoved
    );
    input.before = input.after.clone();
    let refreshed = caller_snapshot(&b, &input).unwrap();

    let resident = committed(&planned(AT - 60.0, None).unwrap(), 104);
    for prior in [None, Some(&resident)] {
        let old = plan(&b, &stage, &before, prior).unwrap();
        let new = plan(&b, &stage, &changed, prior).unwrap();
        assert_eq!(old.guards, new.guards);
        assert_eq!(old.receipt.digest, new.receipt.digest);
        assert_ne!(old.receipt.caller_digest, new.receipt.caller_digest);

        // Matching guards do not make the two committed values interchangeable.
        let row = committed(&old, 106);
        assert_eq!(
            confirm(&old, &[106], std::slice::from_ref(&row)).unwrap(),
            old.receipt
        );
        assert_eq!(
            confirm(&new, &[106], &[row]).unwrap_err(),
            PublishError::ReadbackMismatch(RECEIPT_KEY.into())
        );

        let fresh = plan(&b, &stage, &refreshed, prior).unwrap();
        let mut expected = old.guards.clone();
        let marker = expected
            .iter_mut()
            .find(|g| g.namespace == QUOTA && g.key == QUOTA_STATE_COVERAGE_KEY)
            .unwrap();
        assert_eq!(marker.expected, Expected::Version(before.version));
        marker.expected = Expected::Version(107);
        assert_eq!(fresh.guards, expected);
        assert_eq!(fresh.receipt.caller_version, 107);
    }
}

// The quota owner may expose a changed profile with or without republishing
// its state coverage. This fixture drives both cases through the simulated
// commit and infers neither order for the live owner. With coverage unchanged,
// the plan read before the change still commits its superseded caller digest
// and that receipt stands for the pass. An advanced coverage version refuses
// that plan without a receipt write, and a reacquired plan publishes.
#[test]
fn direct_profile_change_is_fenced_only_by_quota_state_coverage() {
    let b = binding();
    let mismatch = PublishError::ReadbackMismatch(RECEIPT_KEY.into());
    for advance in [false, true] {
        for republished in [false, true] {
            let mut store = CoverageStore::new(advance);
            let prior = store.receipt.clone();
            let stale = store.read_plan();
            let transition = match &prior {
                None => Transition::Initial,
                Some(row) => Transition::Advance {
                    from: AT - 60.0,
                    version: row.version,
                },
            };
            assert_eq!(stale.transition, transition);
            assert_eq!(
                caller_snapshot(&b, &store.caller).unwrap().open_profiles(),
                ["p1", "p3"]
            );

            // The owner closes p1 at a fresh row version.
            store.seq += 1;
            store.caller.rows[0] = state_row("p1", false, store.seq);
            if republished {
                // A read whose coverage reads straddle the republication refuses.
                let mut straddled = store.caller.clone();
                store.republish(3);
                straddled.after = store.caller.after.clone();
                assert_eq!(
                    caller_snapshot(&b, &straddled).unwrap_err(),
                    BindError::CallerMoved
                );
            }
            let changed = caller_snapshot(&b, &store.caller).unwrap();
            assert_eq!(changed.open_profiles(), ["p3"]);
            assert_eq!(
                changed.version == stale.receipt.caller_version,
                !republished
            );
            assert_ne!(changed.digest(), stale.receipt.caller_digest);

            let fresh = store.read_plan();
            assert_eq!(fresh.transition, stale.transition);
            assert_eq!(fresh.receipt.digest, stale.receipt.digest);
            assert_eq!(fresh.receipt.caller_digest, changed.digest());
            let mut guards = stale.guards.clone();
            guards
                .iter_mut()
                .find(|g| g.namespace == QUOTA && g.key == QUOTA_STATE_COVERAGE_KEY)
                .unwrap()
                .expected = Expected::Version(changed.version);
            assert_eq!(fresh.guards, guards);
            assert_eq!(fresh.guards == stale.guards, !republished);

            let seq = store.seq;
            let (won, lost) = if republished {
                // No stale receipt write after the coverage advance.
                assert_eq!(store.commit(&stale), None);
                assert_eq!(store.seq, seq);
                assert_eq!(store.receipt, prior);
                assert_eq!(store.read_plan(), fresh);
                (&fresh, &stale)
            } else {
                (&stale, &fresh)
            };
            let version = store.commit(won).unwrap();
            assert_eq!(version, seq + 1);
            let row = store.receipt.clone().unwrap();
            assert_eq!(
                confirm(won, &[version], std::slice::from_ref(&row)).unwrap(),
                won.receipt
            );
            let mut bytes = row.clone();
            bytes.value.push(b' ');
            let mut moved = row.clone();
            moved.version += 1;
            for (p, read) in [(lost, &row), (won, &bytes), (won, &moved)] {
                assert_eq!(
                    confirm(p, &[version], std::slice::from_ref(read)).unwrap_err(),
                    mismatch
                );
            }

            if !republished {
                // The fresh plan conflicts on the receipt it read, and its pass
                // clock cannot replace the superseded receipt.
                assert_eq!(store.commit(&fresh), None);
                assert_eq!(store.seq, version);
                assert_eq!(store.receipt.as_ref(), Some(&row));
                let stage = produce(&b, &store.input).unwrap();
                assert_eq!(
                    plan(&b, &stage, &changed, Some(&row)).unwrap_err(),
                    PublishError::StaleOrRepeated {
                        resident: AT,
                        at: AT
                    }
                );
            }
        }
    }
}

// Exercise the direct planner with matching host-supplied clocks, independently
// of the native acquisition checks. Only the two pass clocks are changed.
#[test]
fn matching_stage_clocks_must_yield_readable_receipts_or_refuse() {
    let b = binding();
    let mut stage = produce(&b, &acquisition()).unwrap();
    let mut state = caller_snapshot(&b, &caller()).unwrap();
    stage.at = -1.0;
    state.at = -1.0;
    assert_eq!(
        plan(&b, &stage, &state, None).unwrap_err(),
        PublishError::MalformedReceipt("receipt has no pass clock")
    );

    let mut zero_bytes = None;
    for at in [-0.0_f64, 0.0, 1.0] {
        stage.at = at;
        state.at = at;
        let first = plan(&b, &stage, &state, None).unwrap();
        assert_eq!(first.transition, Transition::Initial);
        assert_eq!(first.puts.len(), 1);
        let row = committed(&first, 500);
        let parsed = Receipt::parse(&row.value).unwrap();
        assert_eq!(parsed.canonical().as_bytes(), row.value);
        assert_eq!(
            parsed,
            confirm(&first, &[500], std::slice::from_ref(&row)).unwrap()
        );
        if at == 0.0 {
            assert_eq!(parsed.at.to_bits(), 0.0_f64.to_bits());
            assert_eq!(
                zero_bytes.get_or_insert_with(|| row.value.clone()),
                &row.value
            );
        } else {
            assert_eq!(parsed.at, at);
        }
        let next = planned(AT, Some(&row)).unwrap();
        assert_eq!(
            next.transition,
            Transition::Advance {
                from: at,
                version: 500
            }
        );
        assert_eq!(Receipt::parse(&next.puts[0].value).unwrap(), next.receipt);
        assert_eq!(next.receipt.previous, Some(500));
    }
}

// A complete time window does not by itself supply a committed version.
#[test]
fn stable_zero_attestations_distinguish_binding_production_and_planning() {
    let b = binding();
    let state = caller_snapshot(&b, &caller()).unwrap();
    let prior = committed(&planned(AT - 60.0, None).unwrap(), 500);
    for source in Source::ALL {
        let mut records = acquisition();
        let mut input = bind(&b, &records).unwrap();
        let namespace = b.namespace(source);
        let key = Binding::coverage_key(source);
        for read in [&mut records.before, &mut records.after] {
            let row = read
                .iter_mut()
                .find(|r| r.namespace == namespace && r.key == key)
                .unwrap();
            row.version = 0;
        }
        assert_eq!(
            bind_err(&records),
            BindError::ZeroVersion {
                namespace: namespace.into(),
                key
            }
        );

        for read in [&mut input.before, &mut input.after] {
            let attestation = match source {
                Source::Quota => &mut read.quota,
                Source::Rotation => &mut read.rotation,
                Source::Demand => &mut read.demand,
            };
            attestation.as_mut().unwrap().version = 0;
        }
        let stage = stage::produce(&input).unwrap();
        assert!(stage.is_complete());
        assert_eq!(stage.coverage[&source], Coverage::Covered);
        assert_eq!(stage.versions[&source], 0);
        for resident in [None, Some(&prior)] {
            assert_eq!(
                plan(&b, &stage, &state, resident).unwrap_err(),
                PublishError::MissingCoverageVersion
            );
        }
    }
}

#[test]
fn native_receipt_predecessor_must_be_exactly_readable_before_advance() {
    const LIMIT: u64 = 1 << 53;
    let first = planned(AT, None).unwrap();
    let mut row = committed(&first, LIMIT);
    let next = planned(AT + 1.0, Some(&row)).unwrap();
    let saved = committed(&next, LIMIT + 1);
    let parsed = Receipt::parse(&saved.value).unwrap();
    assert_eq!(parsed.previous, Some(LIMIT));
    assert_eq!(
        confirm(&next, &[LIMIT + 1], std::slice::from_ref(&saved)).unwrap(),
        parsed
    );

    // A committed version becomes an encoded field only on the following write.
    row.version = LIMIT + 1;
    for prior in [&row, &saved] {
        assert!(Receipt::parse(&prior.value).is_ok());
        assert_eq!(
            planned(AT + 2.0, Some(prior)).unwrap_err(),
            PublishError::MalformedReceipt("receipt previous version is invalid")
        );
    }
}

fn native_demand_fields(
    phase: Option<&str>,
    wake: Option<&str>,
    running: Option<&str>,
    available: Option<&str>,
) -> Acquisition {
    let mut acq = acquisition();
    let row = acq
        .rows
        .iter_mut()
        .find(|r| r.key == demand_key("site/aa"))
        .unwrap();
    let mut json = format!(r#"{{"at":{},"instance":"site/aa""#, AT - 10.0);
    for (field, value) in [
        ("phase_waiting", phase),
        ("wake_pending", wake),
        ("running", running),
        ("could_use", available),
    ] {
        if let Some(raw) = value {
            json.push_str(&format!(r#","{field}":{raw}"#));
        }
    }
    json.push('}');
    row.value = json.into_bytes();
    acq
}

#[test]
fn native_demand_selects_could_use_when_either_flag_is_true() {
    let flags = [None, Some("null"), Some("false"), Some("true")];
    for phase in flags {
        for wake in flags {
            let acq = native_demand_fields(phase, wake, Some("2"), Some("5"));
            let input = bind(&binding(), &acq).unwrap();
            let row = input
                .demand
                .iter()
                .find(|r| r.instance == "site/aa")
                .unwrap();
            let waiting = [phase, wake].contains(&Some("true"));
            assert_eq!(
                (row.waiting, row.wanted()),
                (waiting, if waiting { 5 } else { 2 }),
                "phase={phase:?} wake={wake:?}"
            );
        }
    }
}

#[test]
fn native_demand_checks_both_flags_even_with_a_true_peer() {
    for bad in ["0", r#""true""#, "[]", "{}"] {
        for peer in [None, Some("null"), Some("false"), Some("true")] {
            for (phase, wake) in [(Some(bad), peer), (peer, Some(bad))] {
                let acq = native_demand_fields(phase, wake, Some("2"), Some("5"));
                assert_eq!(
                    bind_err(&acq),
                    BindError::Malformed {
                        key: demand_key("site/aa"),
                        reason: "demand flag is not boolean"
                    },
                    "phase={phase:?} wake={wake:?}"
                );
            }
        }
    }
}

#[test]
fn native_demand_requires_both_counts_and_preserves_zero() {
    for phase in [Some("false"), Some("true")] {
        for bad in [
            None,
            Some("null"),
            Some("-1"),
            Some("1.5"),
            Some(r#""0""#),
            Some("false"),
        ] {
            for (running, available) in [(bad, Some("5")), (Some("2"), bad)] {
                let acq = native_demand_fields(phase, None, running, available);
                assert_eq!(
                    bind_err(&acq),
                    BindError::Malformed {
                        key: demand_key("site/aa"),
                        reason: "demand quantity is not a count"
                    },
                    "phase={phase:?} running={running:?} could_use={available:?}"
                );
            }
        }
        for (running, available) in [(0, 5), (2, 0)] {
            let acq = native_demand_fields(
                phase,
                None,
                Some(&running.to_string()),
                Some(&available.to_string()),
            );
            let input = bind(&binding(), &acq).unwrap();
            let row = input
                .demand
                .iter()
                .find(|r| r.instance == "site/aa")
                .unwrap();
            assert_eq!((row.running, row.could_use), (running, available));
            assert_eq!(row.wanted(), if row.waiting { available } else { running });
        }
    }
}

// Every variant wants two slots. The receipt keeps both quantities and
// the combined waiting bit, but cannot identify which flag caused the wait.
#[test]
fn demand_receipt_preserves_unselected_counts_and_merges_waiting_flags() {
    let b = binding();
    let c = caller_snapshot(&b, &caller()).unwrap();
    let publish = |running: u64, could_use: u64, flags: &str| {
        let mut a = acquisition();
        let row = a.rows.iter_mut().find(|r| r.namespace == DEMAND).unwrap();
        let value = format!(
            r#"{{"at":{},"instance":"alpha","running":{running},"could_use":{could_use}{flags}}}"#,
            AT - 10.0
        );
        *row = Record::new(DEMAND, &demand_key("alpha"), value, row.version);
        let stage = produce(&b, &a).unwrap();
        assert_eq!(stage.demand["alpha"].wanted(), 2);
        let p = plan(&b, &stage, &c, None).unwrap();
        let readback = committed(&p, 500);
        let parsed = Receipt::parse(&readback.value).unwrap();
        assert_eq!(parsed, confirm(&p, &[500], &[readback]).unwrap());
        assert_eq!(parsed.stage, stage.canonical());
        p
    };

    let phase = r#","phase_waiting":true"#;
    let waiting = publish(2, 2, phase);
    let not_waiting = publish(2, 2, "");
    assert_eq!(waiting.puts, publish(2, 2, r#","wake_pending":true"#).puts);
    assert_eq!(
        not_waiting.puts,
        publish(2, 2, r#","phase_waiting":false,"wake_pending":null"#).puts
    );

    for (left, right) in [
        (&not_waiting, &waiting),
        (&not_waiting, &publish(2, 5, "")),
        (&waiting, &publish(5, 2, phase)),
    ] {
        assert_ne!(left.receipt.digest, right.receipt.digest);
        assert_eq!(
            confirm(left, &[500], &[committed(right, 500)]).unwrap_err(),
            PublishError::ReadbackMismatch(RECEIPT_KEY.into())
        );
    }
}

fn native_demand_counts(
    running: &str,
    could_use: &str,
    max_acting: &str,
    waiting: bool,
) -> Acquisition {
    let flag = if waiting { "true" } else { "false" };
    let mut acq = native_demand_fields(Some(flag), None, Some(running), Some(could_use));
    let row = acq
        .rows
        .iter_mut()
        .find(|r| r.key == demand_key("site/aa"))
        .unwrap();
    *row = change(row, "}", &format!(r#","max_acting":{max_acting}}}"#));
    acq
}

// Binary64 rounds the first six tokens onto counts they do not spell: 2, 1, 0,
// 0, 0 and 2^53. The last is an exact integer token beyond 2^53. Every quantity
// is checked, including the one the waiting state leaves unselected.
#[test]
fn native_demand_refuses_tokens_rounded_onto_counts() {
    for bad in [
        "2.0000000000000001",
        "0.99999999999999999",
        "1e-400",
        "-1e-400",
        "1e-99999999999999999999",
        "9007199254740993.0",
        "9007199254740993",
    ] {
        for waiting in [false, true] {
            for (running, could_use, max_acting, reason) in [
                (bad, "2", "2", "demand quantity is not a count"),
                ("2", bad, "2", "demand quantity is not a count"),
                ("2", "2", bad, "demand limit is not a count"),
            ] {
                let acq = native_demand_counts(running, could_use, max_acting, waiting);
                assert_eq!(
                    bind_err(&acq),
                    BindError::Malformed {
                        key: demand_key("site/aa"),
                        reason
                    },
                    "{running} {could_use} {max_acting} waiting={waiting}"
                );
            }
        }
    }
}

// Decimal and exponent spellings of an integer in 0..=2^53 bind, stage and
// publish exactly like its integer token, in every quantity and waiting state.
#[test]
fn native_demand_binds_integer_spellings_like_integer_tokens() {
    let b = binding();
    let c = caller_snapshot(&b, &caller()).unwrap();
    let publish = |acq: &Acquisition| plan(&b, &produce(&b, acq).unwrap(), &c, None).unwrap();
    for (spelling, exact) in [
        ("2.0", 2_u64),
        ("20e-1", 2),
        ("0.2E+1", 2),
        ("2.000e0", 2),
        ("0.0", 0),
        ("-0", 0),
        ("-0.0", 0),
        ("0e-400", 0),
        ("-0E+400", 0),
        ("9007199254740992.0", 1 << 53),
        ("9.007199254740992e15", 1 << 53),
        ("90071992547409920E-1", 1 << 53),
    ] {
        let token = exact.to_string();
        for waiting in [false, true] {
            let expected = publish(&native_demand_counts(&token, &token, &token, waiting));
            for field in 0..3 {
                let mut tokens = [token.as_str(); 3];
                tokens[field] = spelling;
                let acq = native_demand_counts(tokens[0], tokens[1], tokens[2], waiting);
                let input = bind(&b, &acq).unwrap();
                let row = input
                    .demand
                    .iter()
                    .find(|r| r.instance == "site/aa")
                    .unwrap();
                assert_eq!(
                    (row.running, row.could_use, row.max_acting),
                    (exact, exact, Some(exact)),
                    "{tokens:?} waiting={waiting}"
                );
                assert_eq!(
                    publish(&acq).puts,
                    expected.puts,
                    "{tokens:?} waiting={waiting}"
                );
            }
        }
    }

    // A rounded token outside the demand counts keeps its binary64 projection.
    let acq = native_demand_counts("2", "2", "2", false);
    let mut rounded_time = acq.clone();
    let row = rounded_time
        .rows
        .iter_mut()
        .find(|r| r.key == demand_key("site/aa"))
        .unwrap();
    let at = format!(r#""at":{}"#, AT - 10.0);
    *row = change(row, &at, &format!("{at}.00000000000000001"));
    assert_eq!(publish(&rounded_time).puts, publish(&acq).puts);
}

// Coverage rows bind as integers in 0..=2^53 in any exact spelling. Tokens that
// binary64 rounds onto a count refuse: a fraction, underflow of either sign and
// a decimal above 2^53.
#[test]
fn coverage_rows_require_exact_integers_before_rounding() {
    let record = coverage(Source::Demand, AT, 2, 103);
    let decode = |raw: &str| {
        let r = change(&record, r#""rows":2"#, &format!(r#""rows":{raw}"#));
        decode_source_window(&r, Source::Demand.name())
    };
    for raw in ["0", "2.0", "20e-1", "9007199254740992.0"] {
        assert_eq!(decode(raw).unwrap().version, 103);
    }
    for raw in [
        "2.0000000000000001",
        "1e-400",
        "-1e-400",
        "9007199254740993.0",
    ] {
        assert_eq!(
            decode(raw).unwrap_err(),
            BindError::Malformed {
                key: record.key.clone(),
                reason: "coverage rows is not a count"
            },
            "{raw}"
        );
    }
}

// A fraction that rounds onto the resident count refuses before the rows are
// counted, for quota, rotation, demand and quota-state coverage.
#[test]
fn coverage_rows_cannot_round_to_the_resident_count() {
    let rounded = |r: &Record, n: u64| {
        change(
            r,
            &format!(r#""rows":{n}"#),
            &format!(r#""rows":{n}.0000000000000001"#),
        )
    };
    let error = |r: &Record| BindError::Malformed {
        key: r.key.clone(),
        reason: "coverage rows is not a count",
    };
    for (source, n) in [
        (Source::Quota, 4),
        (Source::Rotation, 3),
        (Source::Demand, 2),
    ] {
        let mut a = acquisition();
        let row = a
            .before
            .iter_mut()
            .find(|r| r.key == Binding::coverage_key(source))
            .unwrap();
        *row = rounded(row, n);
        let expected = error(row);
        a.after = a.before.clone();
        assert_eq!(bind_err(&a), expected);
    }
    let mut c = caller();
    let r = rounded(c.before.as_ref().unwrap(), 3);
    c.before = Some(r.clone());
    c.after = Some(r.clone());
    assert_eq!(caller_snapshot(&binding(), &c).unwrap_err(), error(&r));
}

// With no resident demand rows, only an exact zero can attest the empty
// prefix. A small nonzero token may round to zero in floating point.
#[test]
fn empty_demand_publication_requires_an_exact_zero_row_count() {
    let b = binding();
    let c = caller_snapshot(&b, &caller()).unwrap();
    let empty = |raw: &str| {
        let mut a = acquisition();
        a.rows.retain(|r| r.namespace != DEMAND);
        let marker = a.before.iter_mut().find(|r| r.namespace == DEMAND).unwrap();
        *marker = change(marker, r#""rows":2"#, &format!(r#""rows":{raw}"#));
        a.after = a.before.clone();
        a
    };
    let publish = |raw: &str| {
        let stage = produce(&b, &empty(raw)).unwrap();
        assert_eq!(stage.coverage[&Source::Demand], Coverage::Covered);
        assert!(stage.demand.is_empty());
        let p = plan(&b, &stage, &c, None).unwrap();
        let row = committed(&p, 500);
        assert_eq!(confirm(&p, &[500], &[row]).unwrap(), p.receipt);
        p.puts
    };
    let zero = publish("0");
    assert_eq!(publish("0e-400"), zero);
    assert_eq!(publish("-0.0"), zero);
    assert_eq!(
        bind_err(&empty("10e-1")),
        BindError::RowCount {
            source: "demand".into(),
            attested: 1,
            found: 0
        }
    );
    for raw in ["1e-400", "-1e-400"] {
        assert_eq!(
            produce(&b, &empty(raw)).unwrap_err(),
            BindError::Malformed {
                key: Binding::coverage_key(Source::Demand),
                reason: "coverage rows is not a count",
            },
            "{raw}"
        );
    }
}

// Every coverage source binds decimal and exponent spellings of its count and
// refuses fractions, whether or not binary64 rounds them onto the count.
#[test]
fn coverage_rows_require_exact_counts() {
    let mut accepted = Vec::new();
    for (i, n) in [4, 3, 2, 3].into_iter().enumerate() {
        for (raw, valid) in [
            (format!("{n}.0"), true),
            (format!("{n}0e-1"), true),
            (format!("{n}.0000000000000001"), false),
            (format!("{n}.5"), false),
        ] {
            let mut a = acquisition();
            let mut c = caller();
            let record = if i == 3 {
                c.before.as_mut().unwrap()
            } else {
                &mut a.before[i]
            };
            let key = record.key.clone();
            record.value = String::from_utf8(record.value.clone())
                .unwrap()
                .replace(&format!("\"rows\":{n}"), &format!("\"rows\":{raw}"))
                .into_bytes();
            a.after = a.before.clone();
            c.after = c.before.clone();
            let result = if i == 3 {
                caller_snapshot(&binding(), &c).map(|_| ())
            } else {
                bind(&binding(), &a).map(|_| ())
            };
            if valid {
                result.unwrap()
            } else if result.is_ok() {
                accepted.push((i, raw))
            } else {
                assert_eq!(
                    result.unwrap_err(),
                    BindError::Malformed {
                        key,
                        reason: "coverage rows is not a count"
                    }
                );
            }
        }
    }
    assert!(accepted.is_empty(), "observed accepted {accepted:?}");
}

// A stable count cannot distinguish an update or a key replacement. Model
// the interval after the row change, with and without a new coverage version.
#[test]
fn direct_same_count_demand_replacement_is_fenced_by_coverage() {
    let b = binding();
    let alpha = "site/aa";
    for advance in [false, true] {
        let gamma = "site/cc";
        // The last two replacements keep wanted() at two. Only the
        // unselected quantity or the identity changes in the staged row.
        for (instance, could_use, waiting, wanted) in [
            (alpha, 5, true, 5),
            (gamma, 5, true, 5),
            (alpha, 6, false, 2),
            (gamma, 5, false, 2),
        ] {
            for republished in [false, true] {
                let mut store = CoverageStore::new(advance);
                let prior = store.receipt.clone();
                let stale = store.read_plan();
                let original = produce(&b, &store.input).unwrap();
                assert_eq!(original.demand[alpha].wanted(), 2);
                assert_eq!(stale.receipt.stage, original.canonical());

                store.seq += 1;
                let row = store
                    .input
                    .rows
                    .iter_mut()
                    .find(|r| r.key == demand_key(alpha))
                    .unwrap();
                *row = demand_row(AT - 10.0, instance, 2, could_use, waiting);
                row.version = store.seq;
                let changed = produce(&b, &store.input).unwrap();
                assert_eq!(changed.demand.len(), original.demand.len());
                assert_eq!(changed.demand.contains_key(alpha), instance == alpha);
                assert_eq!(changed.demand[instance].wanted(), wanted);
                let replacement = store.read_plan();
                assert_eq!(replacement.guards, stale.guards);
                assert_eq!(replacement.receipt.stage, changed.canonical());
                assert_ne!(replacement.receipt.digest, stale.receipt.digest);

                let (winner, other) = if republished {
                    let mut during = store.input.clone();
                    let index = store
                        .input
                        .before
                        .iter()
                        .position(|r| r.namespace == DEMAND)
                        .unwrap();
                    store.republish(index);
                    during.after = store.input.after.clone();
                    assert_eq!(
                        bind_err(&during),
                        BindError::Stage(StageError::CoverageMoved(Source::Demand))
                    );
                    let seq = store.seq;
                    for p in [&stale, &replacement] {
                        assert_eq!(store.commit(p), None);
                        assert_eq!(store.seq, seq);
                        assert_eq!(store.receipt, prior);
                    }
                    let fresh = store.read_plan();
                    assert_ne!(fresh.guards, stale.guards);
                    let current = produce(&b, &store.input).unwrap();
                    assert_eq!(current.demand, changed.demand);
                    assert_eq!(fresh.receipt.stage, current.canonical());
                    (fresh, stale)
                } else {
                    // Without republication the old plan can still win.
                    (stale, replacement)
                };
                let version = store.commit(&winner).unwrap();
                let record = store.receipt.clone().unwrap();
                assert_eq!(
                    confirm(&winner, &[version], std::slice::from_ref(&record)).unwrap(),
                    winner.receipt
                );
                assert_eq!(
                    confirm(&other, &[version], &[record]).unwrap_err(),
                    PublishError::ReadbackMismatch(RECEIPT_KEY.into())
                );
                assert_eq!(store.commit(&other), None);
                assert_eq!(store.seq, version);
            }
        }
    }
}

// Coverage counts the whole demand prefix. The receipt retains identities
// only within the horizon, so two different expired rows can give the same put.
#[test]
fn demand_receipt_distinguishes_replaced_keys_only_inside_the_horizon() {
    let b = binding();
    let edge = AT - stage::DEMAND_HORIZON_S;
    for advance in [false, true] {
        let mut store = CoverageStore::new(advance);
        let replace = |store: &mut CoverageStore, instance: &str, at: f64| {
            store.seq += 1;
            let mut row = demand_row(at, instance, 2, 5, false);
            row.version = store.seq;
            *store
                .input
                .rows
                .iter_mut()
                .find(|r| r.namespace == DEMAND)
                .unwrap() = row;
            assert_eq!(bind(&b, &store.input).unwrap().demand.len(), 2);
            store.read_plan()
        };

        let left = replace(&mut store, "left", edge);
        let right = replace(&mut store, "right", edge);
        assert_eq!(left.guards, right.guards);
        assert_ne!(left.receipt.digest, right.receipt.digest);
        let retained = produce(&b, &store.input).unwrap();
        assert_eq!(retained.demand["right"].wanted(), 2);
        assert_eq!(retained.demand.len(), 2);

        let expired = replace(&mut store, "right", edge - 1.0);
        let other = replace(&mut store, "left", edge - 1.0);
        let filtered = produce(&b, &store.input).unwrap();
        assert_eq!(filtered.demand.len(), 1);
        assert_eq!(filtered.dropped, retained.dropped + 1);
        assert_eq!(expired.guards, other.guards);
        assert_eq!(expired.puts, other.puts);

        let version = store.commit(&expired).unwrap();
        let row = store.receipt.unwrap();
        assert_eq!(
            confirm(&other, &[version], std::slice::from_ref(&row)).unwrap(),
            other.receipt
        );
        assert_eq!(
            confirm(&right, &[version], &[row]).unwrap_err(),
            PublishError::ReadbackMismatch(RECEIPT_KEY.into())
        );
    }
}

// The direct publisher guards the demand coverage record. Model an owner
// replacing one row after planning, with and without republishing coverage.
#[test]
fn direct_same_count_demand_replacement_depends_on_coverage_version() {
    let b = binding();
    let instance = "site/aa";
    for advance in [false, true] {
        for republished in [false, true] {
            let mut store = CoverageStore::new(advance);
            let stale = store.read_plan();
            let prior = store.receipt.clone();
            assert_eq!(
                produce(&b, &store.input).unwrap().demand[instance].wanted(),
                2
            );
            store.seq += 1;
            let row = store
                .input
                .rows
                .iter_mut()
                .find(|r| r.namespace == DEMAND && r.key == demand_key(instance))
                .unwrap();
            *row = demand_row(AT - 10.0, instance, 2, 5, true);
            row.version = store.seq;
            if republished {
                let index = store
                    .input
                    .before
                    .iter()
                    .position(|r| {
                        r.namespace == DEMAND && r.key == Binding::coverage_key(Source::Demand)
                    })
                    .unwrap();
                store.republish(index);
            }
            let stage = produce(&b, &store.input).unwrap();
            assert_eq!(stage.demand[instance].wanted(), 5);
            let fresh = store.read_plan();
            assert_eq!(fresh.transition, stale.transition);
            assert_ne!(fresh.receipt.digest, stale.receipt.digest);
            assert_eq!(fresh.receipt.caller_digest, stale.receipt.caller_digest);
            let mut expected = stale.guards.clone();
            if republished {
                expected
                    .iter_mut()
                    .find(|g| {
                        g.namespace == DEMAND && g.key == Binding::coverage_key(Source::Demand)
                    })
                    .unwrap()
                    .expected = Expected::Version(store.seq);
            }
            assert_eq!(fresh.guards, expected);
            let seq = store.seq;
            let (winner, other) = if republished {
                assert_eq!(store.commit(&stale), None);
                assert_eq!(store.receipt, prior);
                assert_eq!(store.seq, seq);
                (&fresh, &stale)
            } else {
                (&stale, &fresh)
            };
            let version = store.commit(winner).unwrap();
            assert_eq!(version, seq + 1);
            assert_eq!(store.commit(other), None);
            let read = store.receipt.as_ref().unwrap();
            assert_eq!(
                confirm(winner, &[version], std::slice::from_ref(read)).unwrap(),
                winner.receipt
            );
            assert_eq!(
                confirm(other, &[version], std::slice::from_ref(read)).unwrap_err(),
                PublishError::ReadbackMismatch(RECEIPT_KEY.into())
            );
            if !republished {
                let snapshot = caller_snapshot(&b, &store.caller).unwrap();
                assert_eq!(
                    plan(&b, &stage, &snapshot, Some(read)).unwrap_err(),
                    PublishError::StaleOrRepeated {
                        resident: AT,
                        at: AT
                    }
                );
            }
        }
    }
}

// Demand coverage counts every resident row, current or expired. Binding keeps a
// valid expired row with all of its counts; the stage drops it only afterwards.
#[test]
fn expired_demand_counts_toward_coverage_before_filtering() {
    let b = binding();
    let current = produce(&b, &acquisition()).unwrap();
    let at = AT - stage::DEMAND_HORIZON_S - 1.0;
    for waiting in [false, true] {
        let mut a = acquisition();
        let expired = demand_row(at, "expired", 2, 5, waiting);
        a.rows.push(change(&expired, "}", r#","max_acting":3}"#));
        let current_only = BindError::RowCount {
            source: Source::Demand.name().into(),
            attested: 2,
            found: 3,
        };
        assert_eq!(bind_err(&a), current_only, "waiting={waiting}");
        assert_eq!(produce(&b, &a).unwrap_err(), current_only);

        let marker = a.before.iter_mut().find(|r| r.namespace == DEMAND).unwrap();
        *marker = coverage(Source::Demand, AT, 3, marker.version);
        a.after = a.before.clone();
        let input = bind(&b, &a).unwrap();
        assert_eq!(input.demand.len(), 3);
        let bound = input
            .demand
            .iter()
            .find(|r| r.instance == "expired")
            .unwrap();
        assert_eq!(
            (
                bound.running,
                bound.could_use,
                bound.max_acting,
                bound.waiting
            ),
            (2, 5, Some(3), waiting)
        );
        assert_eq!(bound.wanted(), if waiting { 5 } else { 2 });
        let stage = produce(&b, &a).unwrap();
        assert_eq!(stage.demand, current.demand, "waiting={waiting}");
        assert_eq!(stage.dropped, current.dropped + 1);
    }
}

// Identity is checked before expiry. An unnormalized instance refuses even under
// the key of its normalized form, and a normalized instance needs its own key.
#[test]
fn expired_demand_still_requires_normalized_identity_and_matching_key() {
    let b = binding();
    let at = AT - stage::DEMAND_HORIZON_S - 1.0;
    for waiting in [false, true] {
        for (instance, reason) in [
            ("Alpha", "demand instance is not normalized"),
            ("other", "demand key differs from the instance digest"),
        ] {
            let mut a = acquisition();
            let row = a.rows.iter_mut().find(|r| r.namespace == DEMAND).unwrap();
            *row = demand_row(at, instance, 2, 5, waiting);
            row.key = demand_key("alpha");
            let expected = BindError::KeyMismatch {
                key: row.key.clone(),
                reason,
            };
            assert_eq!(bind_err(&a), expected, "{instance} waiting={waiting}");
            assert_eq!(produce(&b, &a).unwrap_err(), expected);
        }
    }
}

// Expiry never excuses an inexact count. Every token refused on a current row,
// a rounded fraction, underflow of either sign or a value above 2^53, refuses an
// expired row in each quantity, selected or not, in either waiting state.
#[test]
fn expired_demand_still_requires_exact_quantities_and_limit() {
    let b = binding();
    let at = AT - stage::DEMAND_HORIZON_S - 1.0;
    for raw in [
        "2.0000000000000001",
        "0.99999999999999999",
        "1e-400",
        "-1e-400",
        "1e-99999999999999999999",
        "9007199254740993.0",
        "9007199254740993",
    ] {
        for waiting in [false, true] {
            for field in ["running", "could_use", "max_acting"] {
                let mut a = acquisition();
                let row = a.rows.iter_mut().find(|r| r.namespace == DEMAND).unwrap();
                let count = |name: &str| if field == name { raw } else { "2" };
                let json = format!(
                    r#"{{"at":{at},"instance":"alpha","phase_waiting":{waiting},"running":{},"could_use":{},"max_acting":{}}}"#,
                    count("running"),
                    count("could_use"),
                    count("max_acting")
                );
                *row = Record::new(DEMAND, &demand_key("alpha"), json, row.version);
                let expected = BindError::Malformed {
                    key: row.key.clone(),
                    reason: if field == "max_acting" {
                        "demand limit is not a count"
                    } else {
                        "demand quantity is not a count"
                    },
                };
                let context = format!("{field}={raw} waiting={waiting}");
                assert_eq!(bind_err(&a), expected, "{context}");
                assert_eq!(produce(&b, &a).unwrap_err(), expected, "{context}");
            }
        }
    }
}

// The pass records with the first demand row, the current alpha row, replaced.
fn pass_with_demand(revision: u64, row: Record) -> PassRecords {
    let mut records = pass_records(revision);
    *records
        .stage
        .rows
        .iter_mut()
        .find(|r| r.namespace == DEMAND)
        .unwrap() = row;
    records
}

fn expired_demand_row(instance: &str) -> Record {
    demand_row(AT - stage::DEMAND_HORIZON_S - 1.0, instance, 2, 5, false)
}

// Cache `previous` at revision 1, advance to revision 2 with the refused `bad`
// row, then retry revision 2 with the expired `valid` row. The clock stays
// fixed inside the old pass's lifetime, so only the advancing revision retires
// it. Returns the plans of the old pass and of the corrected retry.
fn retry_after_invalid_expired_demand(
    previous: PassRecords,
    bad: Record,
    expected: BindError,
    valid: Record,
) -> (Plan, Plan) {
    let case = String::from_utf8_lossy(&bad.value).into_owned();
    let cache = PassCache::new(binding(), "inputs").unwrap();
    let now = clock(AT_US);
    let old = cache.get_or_load(1, now, |_| Ok(previous)).unwrap();
    let before = old.plan(None, now).unwrap();
    let failed = cache.get_or_load(2, now, |_| {
        // The old pass is retired before the replacement loader returns.
        assert_eq!(old.plan(None, now).unwrap_err(), PublishError::PassReplaced);
        Ok(pass_with_demand(2, bad))
    });
    assert_eq!(failed.err(), Some(expected), "{case}");
    let retired = || {
        assert_eq!(old.plan(None, now).unwrap_err(), PublishError::PassReplaced);
        assert_eq!(
            cache.get_or_load(1, now, |_| unreachable!()).unwrap_err(),
            BindError::CallerMoved
        );
    };
    retired();

    let corrected = pass_with_demand(2, valid);
    let canonical = produce(&binding(), &corrected.stage).unwrap().canonical();
    let retry = cache.get_or_load(2, now, |_| Ok(corrected)).unwrap();
    let after = retry.plan(None, now).unwrap();
    assert_eq!(retry.stage.dropped, 1, "{case}");
    assert_eq!(after.receipt.stage, canonical);
    let mut guards = before.guards.clone();
    let revision = guards
        .iter_mut()
        .find(|g| g.namespace == STAGE && g.key == "inputs")
        .unwrap();
    assert_eq!(revision.expected, Expected::Version(1));
    revision.expected = Expected::Version(2);
    assert_eq!(after.guards, guards, "{case}");
    let hit = cache.get_or_load(2, now, |_| unreachable!()).unwrap();
    assert!(std::sync::Arc::ptr_eq(&retry, &hit));
    retired();
    (before, after)
}

// Identity is checked before expiry on an advancing refresh too. An
// unnormalized or mismatched instance retires the cached pass, and the
// corrected expired row drops the current alpha row from the receipt.
#[test]
fn invalid_expired_demand_identity_retires_the_cached_pass_until_corrected_retry() {
    let valid = expired_demand_row("alpha");
    for (instance, reason) in [
        ("Alpha", "demand instance is not normalized"),
        ("other", "demand key differs from the instance digest"),
    ] {
        let expected = BindError::KeyMismatch {
            key: valid.key.clone(),
            reason,
        };
        let bad = change(&valid, "alpha", instance);
        let (before, after) =
            retry_after_invalid_expired_demand(pass_records(1), bad, expected, valid.clone());
        assert_ne!(before.puts, after.puts, "{instance}");
    }
}

// Expiry never excuses an inexact count on an advancing refresh: running
// underflow, could_use rounded while not selected, and max_acting above 2^53.
#[test]
fn invalid_expired_demand_quantity_retires_the_cached_pass_until_corrected_retry() {
    let valid = change(&expired_demand_row("alpha"), "}", r#","max_acting":3}"#);
    let quantity = "demand quantity is not a count";
    for (from, to, reason) in [
        (r#""running":2"#, r#""running":1e-400"#, quantity),
        (
            r#""could_use":5"#,
            r#""could_use":5.0000000000000001"#,
            quantity,
        ),
        (
            r#""max_acting":3"#,
            r#""max_acting":9007199254740993.0"#,
            "demand limit is not a count",
        ),
    ] {
        let expected = BindError::Malformed {
            key: valid.key.clone(),
            reason,
        };
        let bad = change(&valid, from, to);
        let (before, after) =
            retry_after_invalid_expired_demand(pass_records(1), bad, expected, valid.clone());
        assert_ne!(before.puts, after.puts, "{to}");
    }
}

// Expired rows can differ without changing the stage receipt. When only the
// filtered identity changes, the retry plans equal puts and its guards differ
// from the old pass in exactly the revision guard, which retires the old pass.
#[test]
fn failed_refresh_retires_the_old_pass_even_when_retry_puts_are_identical() {
    let valid = expired_demand_row("second");
    let bad = change(
        &valid,
        r#""could_use":5"#,
        r#""could_use":5.0000000000000001"#,
    );
    let expected = BindError::Malformed {
        key: demand_key("second"),
        reason: "demand quantity is not a count",
    };
    let previous = pass_with_demand(1, expired_demand_row("first"));
    let (before, after) = retry_after_invalid_expired_demand(previous, bad, expected, valid);
    assert_eq!(before.puts, after.puts);
}

// A plan can outlive its cached pass, and the replacement pass can publish the
// same receipt bytes, which are all that confirmation compares. Only the input
// revision guard separates the two plans at commit, so the transaction carries
// it exactly, even for adjacent revisions beyond binary64 precision.
#[test]
fn cached_plan_keeps_its_wire_revision_when_replacement_puts_are_identical() {
    let key = "input/revision";
    let now = clock(AT_US);
    let target = format!(
        r#"{{"namespace":"{STAGE}","key":[{}],"expected":"#,
        key_bytes(key)
    );
    let guard = |revision: u64| format!(r#"{target}{{"Version":{revision}}}}}"#);
    for first in [501, 1_u64 << 53] {
        let next = first + 1;
        for advance in [false, true] {
            let prior = advance.then(|| committed(&planned(AT - 60.0, None).unwrap(), 500));
            let cache = PassCache::new(binding(), key).unwrap();
            let load = |revision, instance| {
                cache
                    .get_or_load(revision, now, |_| {
                        Ok(pass_with_demand(revision, expired_demand_row(instance)))
                    })
                    .unwrap()
            };
            let old = load(first, "first");
            let stale = old.plan(prior.as_ref(), now).unwrap();
            assert_eq!(stale.receipt.previous, prior.as_ref().map(|r| r.version));
            let before = stale.transaction(None);
            let fresh = load(next, "second").plan(prior.as_ref(), now).unwrap();
            assert_eq!(
                old.plan(prior.as_ref(), now).unwrap_err(),
                PublishError::PassReplaced
            );
            assert_eq!(stale.puts, fresh.puts);
            assert_eq!(stale.transaction(None), before);
            let guards = before.split_once(r#"],"lease_guards":"#).unwrap().0;
            assert_eq!(guards.matches(&target).count(), 1);
            assert_eq!(guards.matches(&guard(first)).count(), 1);
            assert_eq!(
                fresh.transaction(None),
                before.replace(&guard(first), &guard(next))
            );

            // Add the host's revision record to the simulated guard lookup
            // only. Every source marker still matches both plans.
            let store_at = |revision| {
                let mut store = CoverageStore::new(false);
                store.receipt = prior.clone();
                store.seq = revision;
                store
                    .input
                    .before
                    .push(Record::new(STAGE, key, "{}", revision));
                store
            };
            assert_eq!(store_at(first).commit(&stale), Some(first + 1));
            let mut store = store_at(next);
            assert_eq!(store.commit(&stale), None);
            assert_eq!(store.seq, next);
            assert_eq!(store.receipt, prior);
            let version = store.commit(&fresh).unwrap();
            assert_eq!(version, next + 1);
            let row = store.receipt.unwrap();
            for p in [&fresh, &stale] {
                assert_eq!(
                    confirm(p, &[version], std::slice::from_ref(&row)).unwrap(),
                    fresh.receipt
                );
            }
        }
    }
}

// The store can advance before the cache learns of a new revision, or after
// the receipt commits but before its readback is confirmed. A failed refresh
// between the two never readmits the old plan, pass or revision.
#[test]
fn cached_revision_is_checked_at_commit_even_when_refresh_fails() {
    let key = "inputs";
    let now = clock(AT_US);
    let advance_revision = |store: &mut CoverageStore| {
        store.seq += 1;
        store.input.before.retain(|r| r.namespace != STAGE);
        store
            .input
            .before
            .push(Record::new(STAGE, key, "{}", store.seq));
        store.seq
    };
    for advance in [false, true] {
        let prior = advance.then(|| committed(&planned(AT - 60.0, None).unwrap(), 500));
        let mut store = CoverageStore::new(false);
        store.receipt = prior.clone();
        let cache = PassCache::new(binding(), key).unwrap();
        let first = advance_revision(&mut store);
        let old = cache
            .get_or_load(first, now, |_| Ok(pass_records(first)))
            .unwrap();
        let queued = old.plan(prior.as_ref(), now).unwrap();

        // Until a reader witnesses the change, the old pass can still plan.
        let next = advance_revision(&mut store);
        assert_eq!(old.plan(prior.as_ref(), now).unwrap(), queued);
        let refused = |store: &mut CoverageStore| {
            assert_eq!(store.commit(&queued), None);
            assert_eq!(store.seq, next);
            assert_eq!(store.receipt, prior);
        };
        refused(&mut store);

        let failed = cache.get_or_load(next, now, |_| {
            assert_eq!(
                old.plan(prior.as_ref(), now).unwrap_err(),
                PublishError::PassReplaced
            );
            Err(BindError::CallerAbsent)
        });
        assert_eq!(failed.unwrap_err(), BindError::CallerAbsent);
        let retired = || {
            assert_eq!(
                old.plan(prior.as_ref(), now).unwrap_err(),
                PublishError::PassReplaced
            );
            assert_eq!(
                cache
                    .get_or_load(first, now, |_| unreachable!())
                    .unwrap_err(),
                BindError::CallerMoved
            );
        };
        retired();
        refused(&mut store);

        let retry = cache
            .get_or_load(next, now, |_| Ok(pass_records(next)))
            .unwrap();
        retired();
        let fresh = retry.plan(prior.as_ref(), now).unwrap();
        assert_eq!(fresh.puts, queued.puts);
        let version = store.commit(&fresh).unwrap();
        assert_eq!(version, next + 1);

        let later = advance_revision(&mut store);
        cache
            .get_or_load(later, now, |_| Ok(pass_records(later)))
            .unwrap();
        assert_eq!(
            retry.plan(prior.as_ref(), now).unwrap_err(),
            PublishError::PassReplaced
        );
        assert_eq!(
            confirm(&fresh, &[version], &[store.receipt.unwrap()]).unwrap(),
            fresh.receipt
        );
    }
}

// A lease fences the stage receipt and never stands in for the input revision.
// With or without one, a cached transaction is the direct plan's transaction
// with one appended guard carrying the exact input revision, and a lease fills
// only the lease guard array. Each lease keeps its generation at every revision.
// A plan queued before the cache advances keeps its own revision, even beside
// an adjacent revision that binary64 cannot separate. Only transaction bytes
// are compared; nothing here relies on the host enforcing a guard.
#[test]
fn cached_transactions_carry_the_exact_input_revision_beside_any_lease() {
    let key = "input/revision";
    let now = clock(AT_US);
    let target = format!(
        r#"{{"namespace":"{STAGE}","key":[{}],"expected":"#,
        key_bytes(key)
    );
    let fence = |generation: u64, token: &str| {
        let lease = LeaseGuard {
            namespace: STAGE.into(),
            resource: RECEIPT_KEY.into(),
            holder: "fixture-holder".into(),
            generation,
            token: token.into(),
        };
        let array = format!(
            r#"{{"namespace":"fixture-stage","resource":"stage/receipt","holder":"fixture-holder","generation":{generation},"token":"{token}"}}"#
        );
        (Some(lease), array)
    };
    let fences = [(None, String::new()), fence(4, "t"), fence(17, "fixture")];
    let seam = r#"],"lease_guards":[],"#;
    for (prior, transition) in [
        (None, Transition::Initial),
        (
            Some(committed(&planned(AT - 60.0, None).unwrap(), 500)),
            Transition::Advance {
                from: AT - 60.0,
                version: 500,
            },
        ),
    ] {
        let direct = planned(AT, prior.as_ref()).unwrap().transaction(None);
        assert_eq!(direct.matches(seam).count(), 1);
        assert_eq!(direct.matches(&target).count(), 0);
        let (guards, rest) = direct.split_once(seam).unwrap();
        let check = |plan: &Plan, revision: u64| {
            assert_eq!(plan.transition, transition);
            let exact = format!(r#"{target}{{"Version":{revision}}}}}"#);
            for (lease, array) in &fences {
                let body = plan.transaction(lease.as_ref());
                assert_eq!(
                    body,
                    format!(r#"{guards},{exact}],"lease_guards":[{array}],{rest}"#)
                );
                assert_eq!(body.matches(&target).count(), 1);
                assert_eq!(body.matches(&exact).count(), 1);
            }
        };
        let cache = PassCache::new(binding(), key).unwrap();
        let mut queued = None;
        for revision in [
            501,
            502,
            1_u64 << 53,
            (1_u64 << 53) + 1,
            u64::MAX - 1,
            u64::MAX,
        ] {
            let pass = cache
                .get_or_load(revision, now, |_| Ok(pass_records(revision)))
                .unwrap();
            let plan = pass.plan(prior.as_ref(), now).unwrap();
            check(&plan, revision);

            // The plan queued at the previous revision outlives its pass and
            // still carries that revision under every lease.
            if let Some((old, stale, previous)) = queued.replace((pass, plan.clone(), revision)) {
                assert_eq!(
                    old.plan(prior.as_ref(), now).unwrap_err(),
                    PublishError::PassReplaced
                );
                check(&stale, previous);
                for (lease, _) in &fences {
                    assert_ne!(
                        stale.transaction(lease.as_ref()),
                        plan.transaction(lease.as_ref())
                    );
                }
            }
        }
    }
}

// Weekly evidence adds an observation guard and a head guard for each member
// to a cached transaction. Each guard keeps its own member's version and an
// absent head stays absent, whatever order the members are read in. Source,
// caller, receipt and input guards also occur exactly once at every revision,
// the puts never depend on the revision, and a lease fills only the lease
// guard array, with its exact generation. Only transaction bytes are compared;
// nothing here relies on the host enforcing a guard.
#[test]
fn cached_weekly_transactions_keep_each_member_guard_and_exact_lease_generation() {
    let now = clock(AT_US);
    let key = "input/revision";
    let (a, ha) = weekly_rows("p1", AT_US - 1, AT_US + 8_000_000, AT_US + 120);
    let (mut b, mut hb) = weekly_rows("p2", AT_US - 1, AT_US + 9_000_000, AT_US + 120);
    b.version = 21;
    hb.version = 22;
    assert_eq!(
        [a.version, ha.version, b.version, hb.version],
        [11, 12, 21, 22]
    );
    let markers: Vec<Record> = acquisition()
        .before
        .into_iter()
        .chain(caller().before)
        .collect();
    assert_eq!(markers.len(), 4);
    let advanced = committed(&planned(AT - 60.0, None).unwrap(), 500);
    let guard = |ns: &str, k: &str, version: Option<u64>| {
        let target = format!(
            r#"{{"namespace":"{ns}","key":[{}],"expected":"#,
            key_bytes(k)
        );
        let exact = match version {
            Some(v) => format!(r#"{target}{{"Version":{v}}}}}"#),
            None => format!(r#"{target}"Absent"}}"#),
        };
        (target, exact)
    };
    // Each member is (profile, observation, head, head present). Both orders
    // are read with every combination of present and absent heads.
    let mut cases = Vec::new();
    for first in [false, true] {
        let p1 = ("p1", &a, &ha, first);
        cases.push(vec![p1]);
        for second in [false, true] {
            let p2 = ("p2", &b, &hb, second);
            cases.push(vec![p1, p2]);
            cases.push(vec![p2, p1]);
        }
    }
    for members in &cases {
        for prior in [None, Some(&advanced)] {
            let cache = PassCache::new(binding(), key).unwrap();
            let mut baseline = None;
            for revision in [
                501,
                502,
                1_u64 << 53,
                (1_u64 << 53) + 1,
                u64::MAX - 1,
                u64::MAX,
            ] {
                let pass = cache
                    .get_or_load(revision, now, |binding| {
                        let reads: Vec<_> = members
                            .iter()
                            .map(|&(profile, row, head, present)| {
                                weekly_read(profile, row, present.then_some(head))
                            })
                            .collect();
                        let mut records = pass_records(revision);
                        records.stage.pools.truncate(1);
                        records.stage.pools[0].profiles.truncate(reads.len());
                        records.weekly = Some(WeeklySnapshot::bind(binding, now, &reads)?);
                        Ok(records)
                    })
                    .unwrap();
                let plan = pass.plan(prior, now).unwrap();
                assert_eq!(
                    &plan.puts,
                    baseline.get_or_insert_with(|| plan.puts.clone())
                );
                let plain = plan.transaction(None);
                let (guards, _) = plain.split_once(r#"],"lease_guards":[],"#).unwrap();
                assert_eq!(
                    guards.matches(r#""expected":"#).count(),
                    6 + 2 * members.len()
                );
                let mut expected = vec![
                    guard(STAGE, RECEIPT_KEY, prior.map(|r| r.version)),
                    guard(STAGE, key, Some(revision)),
                ];
                for r in &markers {
                    expected.push(guard(&r.namespace, &r.key, Some(r.version)));
                }
                for &(_, row, head, present) in members {
                    expected.push(guard(QUOTA, &row.key, Some(row.version)));
                    expected.push(guard(QUOTA, &head.key, present.then_some(head.version)));
                }
                // Removing each exact guard once must leave only separators.
                let mut rest = guards.to_owned();
                for (target, exact) in &expected {
                    assert_eq!(rest.matches(target).count(), 1);
                    assert_eq!(rest.matches(exact).count(), 1);
                    rest = rest.replacen(exact, "", 1);
                }
                assert_eq!(
                    rest,
                    format!(
                        r#"{{"ack":"Flush","guards":[{}"#,
                        ",".repeat(expected.len() - 1)
                    )
                );
                let empty = r#""lease_guards":[]"#;
                assert_eq!(plain.matches(empty).count(), 1);
                for generation in [(1_u64 << 53) + 3, u64::MAX - 2] {
                    let lease = LeaseGuard {
                        namespace: STAGE.into(),
                        resource: RECEIPT_KEY.into(),
                        holder: "fixture-holder".into(),
                        generation,
                        token: "fixture".into(),
                    };
                    let array = format!(
                        r#""lease_guards":[{{"namespace":"fixture-stage","resource":"stage/receipt","holder":"fixture-holder","generation":{generation},"token":"fixture"}}]"#
                    );
                    assert_eq!(
                        plan.transaction(Some(&lease)),
                        plain.replacen(empty, &array, 1)
                    );
                }
            }
        }
    }
}

// Absent, armed and retired heads advance one cache across revisions beyond
// binary64 precision, with the members read in reverse order. Retiring the
// override restores the raw deadline but keeps fencing the exact head version,
// and the peer's absent head stays absent. Initial and advancing receipts parse
// back exactly, and each revision's receipt and caller digests differ from
// every earlier plan. Only an active override refuses its exclusive deadline.
// Superseded handles and earlier revisions are refused.
#[test]
fn absent_armed_and_retired_weekly_heads_keep_exact_versions_across_cache_revisions() {
    let now = clock(AT_US);
    let deadline = AT_US + 120;
    let reset = AT_US + 8_000_000;
    let (a, mut armed) = weekly_rows("p1", AT_US - 1, reset, deadline);
    let (mut b, absent) = weekly_rows("p2", AT_US - 1, reset + 1, deadline);
    b.version = 21;
    let base = 1_u64 << 53;
    armed.version = base + 1;
    let mut retired = change(
        &armed,
        r#""state":"armed","terminal_event_id":null"#,
        r#""state":"retired","terminal_event_id":"event/1""#,
    );
    retired.version = base + 3;
    let key = "input/revision";
    for prior in [
        None,
        Some(committed(&planned(AT - 60.0, None).unwrap(), 500)),
    ] {
        let transition = prior
            .as_ref()
            .map_or(Transition::Initial, |r| Transition::Advance {
                from: AT - 60.0,
                version: r.version,
            });
        let cache = PassCache::new(binding(), key).unwrap();
        let mut history = Vec::new();
        for (revision, head, active) in [
            (base - 1, None, false),
            (base + 2, Some(&armed), true),
            (base + 5, Some(&retired), false),
        ] {
            let pass = cache
                .get_or_load(revision, now, |binding| {
                    let mut records = pass_records(revision);
                    records.stage.pools.truncate(1);
                    records.weekly = Some(WeeklySnapshot::bind(
                        binding,
                        now,
                        &[weekly_read("p2", &b, None), weekly_read("p1", &a, head)],
                    )?);
                    Ok(records)
                })
                .unwrap();
            let weekly = pass.weekly.as_ref().unwrap();
            let windows = weekly.windows();
            let version = head.map(|r| r.version);
            let h = &windows["p1"];
            assert_eq!((h.override_active, h.head_version), (active, version));
            assert_eq!(h.raw_reset_us, reset);
            assert_eq!(
                h.effective_deadline_us,
                if active { deadline } else { reset }
            );
            let peer = &windows["p2"];
            assert!(!peer.override_active);
            assert_eq!(peer.head_version, None);
            assert_eq!(peer.effective_deadline_us, reset + 1);
            assert!(weekly.valid_at(clock(deadline - 1)));
            assert_eq!(weekly.valid_at(clock(deadline)), !active);

            let plan = pass.plan(prior.as_ref(), now).unwrap();
            assert_eq!(plan.transition, transition);
            assert_eq!(plan.receipt.previous, prior.as_ref().map(|r| r.version));
            assert_eq!(Receipt::parse(&plan.puts[0].value).unwrap(), plan.receipt);
            assert_eq!(
                pass.plan(prior.as_ref(), clock(deadline - 1)).unwrap(),
                plan
            );
            let edge = pass.plan(prior.as_ref(), clock(deadline));
            if active {
                assert_eq!(edge.unwrap_err(), PublishError::CallerClock);
            } else {
                assert_eq!(edge.unwrap(), plan);
            }
            let stage = &plan.receipt.stage;
            let raw = version.map_or_else(|| "null".to_owned(), |n| n.to_string());
            assert!(stage.contains(&format!(r#""head_version":{raw},"#)));
            assert_eq!(
                stage.matches(r#""head_version":null,"#).count(),
                1 + usize::from(head.is_none())
            );
            assert_eq!(
                stage.matches(r#""override_active":true"#).count(),
                usize::from(active)
            );

            assert_eq!(plan.guards.len(), 10);
            let tx = plan.transaction(None);
            let (guards, _) = tx.split_once(r#"],"lease_guards":"#).unwrap();
            assert_eq!(guards.matches(r#""expected":"#).count(), 10);
            for (ns, k, v) in [
                (STAGE, RECEIPT_KEY, prior.as_ref().map(|r| r.version)),
                (STAGE, key, Some(revision)),
                (QUOTA, a.key.as_str(), Some(a.version)),
                (QUOTA, armed.key.as_str(), version),
                (QUOTA, b.key.as_str(), Some(b.version)),
                (QUOTA, absent.key.as_str(), None),
            ] {
                assert!(plan.guards.contains(&Guard {
                    namespace: ns.into(),
                    key: k.into(),
                    expected: v.map_or(Expected::Absent, Expected::Version),
                }));
                let target = format!(
                    r#"{{"namespace":"{ns}","key":[{}],"expected":"#,
                    key_bytes(k)
                );
                let wire = v.map_or_else(
                    || r#""Absent""#.to_owned(),
                    |n| format!(r#"{{"Version":{n}}}"#),
                );
                assert_eq!(guards.matches(&target).count(), 1);
                assert_eq!(tx.matches(&format!("{target}{wire}}}")).count(), 1);
            }

            history.push((revision, pass, plan));
            let (_, pass, plan) = history.last().unwrap();
            for (old, handle, queued) in &history[..history.len() - 1] {
                assert_eq!(
                    handle.plan(prior.as_ref(), now).unwrap_err(),
                    PublishError::PassReplaced
                );
                assert_eq!(
                    cache
                        .get_or_load(*old, now, |_| unreachable!())
                        .unwrap_err(),
                    BindError::CallerMoved
                );
                assert_ne!(queued.receipt.digest, plan.receipt.digest);
                assert_ne!(queued.receipt.caller_digest, plan.receipt.caller_digest);
            }
            // Refusing an earlier revision leaves the current pass in place.
            assert_eq!(pass.plan(prior.as_ref(), now).unwrap(), *plan);
        }
    }
}

// A retired head still fences its own member. Restarting either counter
// cannot cancel another member's live deadline or extend the cached pass,
// whose plan equals the direct plan with the peer's override active or absent.
#[test]
fn retired_weekly_counter_restarts_preserve_another_members_deadline() {
    let b = binding();
    let now = clock(AT_US);
    let (obs, head) = weekly_rows("p1", AT_US, AT_US + 8_000_000, AT_US + 60);
    let bound = change(&head, r#""bound_obs_seq":1"#, r#""bound_obs_seq":5"#);
    let retired = change(
        &bound,
        r#""state":"armed","terminal_event_id":null"#,
        r#""state":"retired","terminal_event_id":"event/1""#,
    );
    let deadline = AT_US + 120;
    let reset = AT_US + 9_000_000;
    let (mut other, mut active) = weekly_rows("p2", AT_US, reset, deadline);
    other.version = 21;
    active.version = 22;

    for present in [true, false] {
        let cache = PassCache::new(b.clone(), "inputs").unwrap();
        for (revision, seq, generation) in [(501, 7, 17), (502, 0, 17), (503, 7, 3)] {
            let mut current = change(&obs, r#""obs_seq":2"#, &format!(r#""obs_seq":{seq}"#));
            current = change(
                &current,
                r#""reset_generation":17"#,
                &format!(r#""reset_generation":{generation}"#),
            );
            current.version = revision - 100;
            let weekly = WeeklySnapshot::bind(
                &b,
                now,
                &[
                    weekly_read("p1", &current, Some(&retired)),
                    weekly_read("p2", &other, present.then_some(&active)),
                ],
            )
            .unwrap();
            let windows = weekly.windows();
            assert!(!windows["p1"].override_active);
            assert_eq!(windows["p1"].head_version, Some(retired.version));
            assert_eq!(windows["p1"].observation_sequence, seq);
            assert_eq!(windows["p1"].generation, generation);
            assert_eq!(windows["p1"].effective_deadline_us, AT_US + 8_000_000);
            assert_eq!(windows["p2"].override_active, present);
            assert_eq!(
                windows["p2"].effective_deadline_us,
                if present { deadline } else { reset }
            );

            let mut r = pass_records(revision);
            r.stage.pools.truncate(1);
            let stage = produce(&b, &r.stage).unwrap();
            let caller = caller_snapshot(&b, &r.caller).unwrap();
            let mut direct = plan_with_deadlines(&b, &stage, &caller, None, &weekly, now).unwrap();
            for row in [&current, &retired, &other, &active] {
                let absent = row.key == active.key && !present;
                assert!(direct.guards.contains(&Guard {
                    namespace: QUOTA.into(),
                    key: row.key.clone(),
                    expected: if absent {
                        Expected::Absent
                    } else {
                        Expected::Version(row.version)
                    }
                }));
            }
            r.weekly = Some(weekly);
            let pass = cache.get_or_load(revision, now, |_| Ok(r)).unwrap();
            direct.guards.push(Guard {
                namespace: STAGE.into(),
                key: "inputs".into(),
                expected: Expected::Version(revision),
            });
            assert_eq!(pass.plan(None, clock(deadline - 1)).unwrap(), direct);
            assert_eq!(
                pass.plan(None, clock(deadline)),
                if present {
                    Err(PublishError::CallerClock)
                } else {
                    Ok(direct)
                }
            );
        }
    }
}

// An armed head rejects a regressed sequence or generation, and different
// evidence at its bound sequence, for small bounds and for distinct bounds
// whose neighbours binary64 rounds onto them. The failed refresh has already
// retired the cached pass, which stays retired and refuses older reloads. A
// corrected retry at the same revision binds beside the peer's override,
// guards each exact version, refuses the first deadline and is reused.
#[test]
fn armed_override_rejections_retire_the_pass_until_a_corrected_same_revision_retry() {
    let b = binding();
    let now = clock(AT_US);
    let deadline = AT_US + 60;
    let peer_deadline = AT_US + 120;
    let reset = AT_US + 8_000_000;
    let (obs, head) = weekly_rows("p1", AT_US, reset, deadline);
    let (mut peer, mut peer_head) = weekly_rows("p2", AT_US, AT_US + 9_000_000, peer_deadline);
    peer.version = 21;
    peer_head.version = 22;
    let high = 1_u64 << 53;
    for (seq, generation) in [(1, 17), (high + 4, high + 8)] {
        let armed = change(
            &change(
                &head,
                r#""bound_obs_seq":1"#,
                &format!(r#""bound_obs_seq":{seq}"#),
            ),
            r#""bound_generation":17"#,
            &format!(r#""bound_generation":{generation}"#),
        );
        let observation = |s: u64, g: u64, version| {
            let mut row = change(
                &change(&obs, r#""obs_seq":2"#, &format!(r#""obs_seq":{s}"#)),
                r#""reset_generation":17"#,
                &format!(r#""reset_generation":{g}"#),
            );
            row.version = version;
            row
        };
        let records = |revision, row: &Record| -> Result<PassRecords, BindError> {
            let mut r = pass_records(revision);
            r.stage.pools.truncate(1);
            r.weekly = Some(WeeklySnapshot::bind(
                &b,
                now,
                &[
                    weekly_read("p2", &peer, Some(&peer_head)),
                    weekly_read("p1", row, Some(&armed)),
                ],
            )?);
            Ok(r)
        };
        let at_bound = observation(seq, generation, 402);
        for bad in [
            observation(seq - 1, generation, 402),
            observation(seq + 1, generation - 1, 402),
            observation(seq, generation + 1, 402),
            change(&at_bound, &"a".repeat(64), &"b".repeat(64)),
            change(&at_bound, &reset.to_string(), &(reset + 1).to_string()),
        ] {
            for (s, g, active) in [
                (seq, generation, true),
                (seq + 1, generation, true),
                (seq + 1, generation + 1, false),
            ] {
                let cache = PassCache::new(b.clone(), "inputs").unwrap();
                let old = cache
                    .get_or_load(501, now, |_| {
                        records(501, &observation(seq, generation, 401))
                    })
                    .unwrap();
                old.plan(None, now).unwrap();
                let failed = cache.get_or_load(502, now, |_| {
                    assert_eq!(old.plan(None, now).unwrap_err(), PublishError::PassReplaced);
                    records(502, &bad)
                });
                assert_eq!(
                    failed.unwrap_err(),
                    BindError::Malformed {
                        key: armed.key.clone(),
                        reason: "inconsistent override evidence"
                    }
                );
                let retired = || {
                    assert_eq!(old.plan(None, now).unwrap_err(), PublishError::PassReplaced);
                    assert_eq!(
                        cache.get_or_load(501, now, |_| unreachable!()).unwrap_err(),
                        BindError::CallerMoved
                    );
                };
                retired();
                let corrected = observation(s, g, 403);
                let pass = cache
                    .get_or_load(502, now, |_| records(502, &corrected))
                    .unwrap();
                retired();
                let windows = pass.weekly.as_ref().unwrap().windows();
                let h = &windows["p1"];
                assert_eq!(
                    (h.observation_sequence, h.generation, h.override_active),
                    (s, g, active)
                );
                assert_eq!(
                    h.effective_deadline_us,
                    if active { deadline } else { reset }
                );
                assert!(windows["p2"].override_active);
                let cutoff = if active { deadline } else { peer_deadline };
                let plan = pass.plan(None, clock(cutoff - 1)).unwrap();
                assert_eq!(
                    pass.plan(None, clock(cutoff)).unwrap_err(),
                    PublishError::CallerClock
                );
                assert_eq!(plan.guards.len(), 10);
                for row in [&corrected, &armed, &peer, &peer_head] {
                    assert!(plan.guards.contains(&Guard {
                        namespace: QUOTA.into(),
                        key: row.key.clone(),
                        expected: Expected::Version(row.version)
                    }));
                }
                assert!(plan.guards.contains(&Guard {
                    namespace: STAGE.into(),
                    key: "inputs".into(),
                    expected: Expected::Version(502)
                }));
                let hit = cache.get_or_load(502, now, |_| unreachable!()).unwrap();
                assert!(std::sync::Arc::ptr_eq(&pass, &hit));
            }
        }
    }
}

// An armed head pins the exact observation at its bound sequence. A later
// observation may change the digest without starting a new reset period.
#[test]
fn armed_override_retry_distinguishes_equal_and_successor_observations() {
    let b = binding();
    let now = clock(AT_US);
    let reset = AT_US + 8_000_000;
    let deadline = AT_US + 120;
    let (obs, head) = weekly_rows("p1", AT_US, reset, deadline);
    let seq = 1_u64 << 53;
    let obs = change(&obs, r#""obs_seq":2"#, &format!(r#""obs_seq":{seq}"#));
    let head = change(
        &head,
        r#""bound_obs_seq":1"#,
        &format!(r#""bound_obs_seq":{seq}"#),
    );
    let load = |revision, row: &Record| {
        let mut r = pass_records(revision);
        r.stage.pools.truncate(1);
        r.stage.pools[0].profiles.truncate(1);
        r.weekly = Some(WeeklySnapshot::bind(
            &b,
            now,
            &[weekly_read("p1", row, Some(&head))],
        )?);
        Ok(r)
    };
    for (mut conflict, active, expected_reset) in [
        (change(&obs, &"a".repeat(64), &"b".repeat(64)), true, reset),
        (
            change(&obs, r#""reset_generation":17"#, r#""reset_generation":18"#),
            false,
            reset,
        ),
        (
            change(&obs, &reset.to_string(), &(reset + 1).to_string()),
            false,
            reset + 1,
        ),
    ] {
        let cache = PassCache::new(b.clone(), "inputs").unwrap();
        let old = cache.get_or_load(501, now, |_| load(501, &obs)).unwrap();
        old.plan(None, now).unwrap();
        conflict.version = 401;
        let failed = cache.get_or_load(502, now, |_| load(502, &conflict));
        assert_eq!(
            failed.unwrap_err(),
            BindError::Malformed {
                key: head.key.clone(),
                reason: "inconsistent override evidence",
            }
        );
        assert_eq!(old.plan(None, now).unwrap_err(), PublishError::PassReplaced);

        assert_eq!(
            cache.get_or_load(501, now, |_| unreachable!()).unwrap_err(),
            BindError::CallerMoved
        );
        // These adjacent sequences compare equal if rounded to binary64.
        let mut next = change(&conflict, &seq.to_string(), &(seq + 1).to_string());
        next.version = 402;
        let retry = cache.get_or_load(502, now, |_| load(502, &next)).unwrap();
        let h = &retry.weekly.as_ref().unwrap().windows()["p1"];
        assert_eq!(
            (h.observation_sequence, h.raw_reset_us),
            (seq + 1, expected_reset)
        );
        assert_eq!(h.override_active, active);
        assert_eq!(
            h.effective_deadline_us,
            if active { deadline } else { expected_reset }
        );
        let plan = retry.plan(None, now).unwrap();
        assert!(plan.guards.contains(&Guard {
            namespace: STAGE.into(),
            key: "inputs".into(),
            expected: Expected::Version(502)
        }));
        for row in [&head, &next] {
            assert!(plan.guards.contains(&Guard {
                namespace: QUOTA.into(),
                key: row.key.clone(),
                expected: Expected::Version(row.version)
            }));
        }
        assert_eq!(
            retry.plan(None, clock(deadline)),
            if active {
                Err(PublishError::CallerClock)
            } else {
                Ok(plan)
            }
        );
    }
}

// An armed override must end strictly after set_at and no later than its own
// bound reset, whatever a newer observation reports. From an absent or armed
// previous head, an invalid refresh retires the cached pass during and after
// the load, and older reloads stay refused. A corrected retry at the same
// revision binds each valid deadline with exact guards, is reused until its
// deadline and expires at exact and straddling clocks. At reset equality no
// timestamp moves; the active flag and head version distinguish the retry.
#[test]
fn armed_deadline_ordering_retires_invalid_refreshes_until_a_corrected_retry() {
    let b = binding();
    let now = clock(AT_US);
    let reset = AT_US + 120;
    let (obs, original) = weekly_rows("p1", AT_US, reset, reset - 1);
    let load = |revision, head: Option<&Record>| {
        let mut r = pass_records(revision);
        r.stage.pools.truncate(1);
        r.stage.pools[0].profiles.truncate(1);
        r.weekly = Some(WeeklySnapshot::bind(
            &b,
            now,
            &[weekly_read("p1", &obs, head)],
        )?);
        Ok(r)
    };
    for (previous, previous_deadline) in [(None, reset), (Some(&original), reset - 1)] {
        for (bound, end) in [
            (reset, AT_US - 1),
            (reset, AT_US),
            (reset, reset + 1),
            // The newer observation's reset cannot extend the head's own bound.
            (reset - 2, reset - 1),
        ] {
            let (_, mut invalid) = weekly_rows("p1", AT_US, bound, end);
            invalid.version = 401;
            for deadline in [AT_US + 1, reset - 1, reset] {
                let cache = PassCache::new(b.clone(), "inputs").unwrap();
                let old = cache
                    .get_or_load(501, now, |_| load(501, previous))
                    .unwrap();
                let before = old.plan(None, now).unwrap();
                let h = &old.weekly.as_ref().unwrap().windows()["p1"];
                assert_eq!(
                    (h.override_active, h.effective_deadline_us),
                    (previous.is_some(), previous_deadline)
                );
                assert!(before.guards.contains(&Guard {
                    namespace: QUOTA.into(),
                    key: original.key.clone(),
                    expected: previous.map_or(Expected::Absent, |r| Expected::Version(r.version)),
                }));

                let failed = cache.get_or_load(502, now, |_| {
                    assert_eq!(old.plan(None, now).unwrap_err(), PublishError::PassReplaced);
                    load(502, Some(&invalid))
                });
                assert_eq!(
                    failed.unwrap_err(),
                    BindError::Malformed {
                        key: invalid.key.clone(),
                        reason: "inconsistent override evidence"
                    },
                    "bound={bound}, end={end}"
                );
                let retired = || {
                    assert_eq!(old.plan(None, now).unwrap_err(), PublishError::PassReplaced);
                    assert_eq!(
                        cache.get_or_load(501, now, |_| unreachable!()).unwrap_err(),
                        BindError::CallerMoved
                    );
                };
                retired();

                let (_, mut corrected) = weekly_rows("p1", AT_US, reset, deadline);
                corrected.version = 402;
                let retry = cache
                    .get_or_load(502, now, |_| load(502, Some(&corrected)))
                    .unwrap();
                retired();
                let h = &retry.weekly.as_ref().unwrap().windows()["p1"];
                assert!(h.override_active);
                assert_eq!(h.head_version, Some(corrected.version));
                assert_eq!(
                    (h.effective_deadline_us, h.raw_reset_us, h.valid_until_us),
                    (deadline, reset, deadline)
                );
                let last = clock(deadline - 1);
                let hit = cache.get_or_load(502, last, |_| unreachable!()).unwrap();
                assert!(std::sync::Arc::ptr_eq(&retry, &hit));
                let plan = hit.plan(None, last).unwrap();
                assert!(plan.receipt.stage.contains(r#""override_active":true"#));
                assert_ne!(plan.receipt.digest, before.receipt.digest);
                for (ns, key, version) in [
                    (QUOTA, obs.key.as_str(), obs.version),
                    (QUOTA, corrected.key.as_str(), corrected.version),
                    (STAGE, "inputs", 502),
                ] {
                    assert!(plan.guards.contains(&Guard {
                        namespace: ns.into(),
                        key: key.into(),
                        expected: Expected::Version(version)
                    }));
                }
                for edge in [Clock::new(deadline - 1, deadline).unwrap(), clock(deadline)] {
                    assert_eq!(hit.plan(None, edge).unwrap_err(), PublishError::CallerClock);
                    assert_eq!(
                        cache
                            .get_or_load(502, edge, |_| unreachable!())
                            .unwrap_err(),
                        BindError::InvalidClock
                    );
                }
            }
        }
    }
}

// At reset equality the deadline cannot distinguish a proven activation from
// one whose set time falls inside the clock's uncertainty interval. Both bind
// identical timestamps under a head version beyond binary64 precision; only
// the active flag, and so the digest, of the parsed receipts differs.
#[test]
fn reset_equality_receipt_distinguishes_activation_at_the_lower_clock_bound() {
    let lo = AT_US - 2;
    let now = Clock::new(lo, AT_US).unwrap();
    let reset = AT_US + 120;
    let obs = weekly_rows("p1", lo - 1, reset, reset).0;
    let bind = |set: u64, active: bool| {
        let mut head = weekly_rows("p1", set, reset, reset).1;
        head.version = (1_u64 << 53) + 1;
        let cache = PassCache::new(binding(), "inputs").unwrap();
        let pass = cache
            .get_or_load(501, now, |b| {
                let mut r = pass_records(501);
                r.clock = now;
                r.stage.pools.truncate(1);
                r.stage.pools[0].profiles.truncate(1);
                r.weekly = Some(WeeklySnapshot::bind(
                    b,
                    now,
                    &[weekly_read("p1", &obs, Some(&head))],
                )?);
                Ok(r)
            })
            .unwrap();
        let h = &pass.weekly.as_ref().unwrap().windows()["p1"];
        assert_eq!(h.override_active, active);
        assert_eq!(
            (h.raw_reset_us, h.effective_deadline_us, h.valid_until_us),
            (reset, reset, reset)
        );
        let plan = pass.plan(None, now).unwrap();
        assert!(plan.guards.contains(&Guard {
            namespace: QUOTA.into(),
            key: head.key.clone(),
            expected: Expected::Version(head.version),
        }));
        let version = format!(r#""head_version":{},"#, head.version);
        assert!(plan.receipt.stage.contains(&version));
        assert_eq!(Receipt::parse(&plan.puts[0].value).unwrap(), plan.receipt);
        plan.receipt
    };
    let certain = bind(lo, true);
    let uncertain = bind(lo + 1, false);
    assert!(certain.stage.contains(r#""override_active":true"#));
    assert_eq!(
        certain
            .stage
            .replace(r#""override_active":true"#, r#""override_active":false"#),
        uncertain.stage
    );
    assert_ne!(certain.digest, uncertain.digest);
}

// Two acquisition intervals share an upper bound, and so a stage time, but
// only the later lower bound proves the head was set. Direct planning and the
// first cache bind refuse the other interval in either direction until a
// corrected retry at the same revision. A cached pass keeps its original
// activation, clock and receipt while either or both endpoints advance,
// refuses either endpoint regressing whether the other is fixed or advancing,
// and expires at reset. A fresh revision at a later lower bound binds an
// active override and retires the old pass.
#[test]
fn weekly_interval_binds_exactly_and_cached_reuse_keeps_its_original_evidence() {
    let b = binding();
    let lo = AT_US - 4;
    let reset = AT_US + 120;
    let obs = weekly_rows("p1", lo - 1, reset, reset).0;
    let head = weekly_rows("p1", lo + 1, reset, reset).1;
    let interval = |from| Clock::new(from, AT_US).unwrap();
    assert_eq!(
        interval(lo).stage_seconds(),
        interval(lo + 1).stage_seconds()
    );
    let records = |revision, acquired, evidence| {
        let mut r = pass_records(revision);
        r.clock = acquired;
        r.stage.pools.truncate(1);
        r.stage.pools[0].profiles.truncate(1);
        r.weekly = Some(
            WeeklySnapshot::bind(&b, evidence, &[weekly_read("p1", &obs, Some(&head))]).unwrap(),
        );
        r
    };
    for (start, peer, active) in [(lo, lo + 1, false), (lo + 1, lo, true)] {
        let (acquired, other) = (interval(start), interval(peer));
        let r = records(501, acquired, acquired);
        let stage = produce(&b, &r.stage).unwrap();
        let caller = caller_snapshot(&b, &r.caller).unwrap();
        let weekly = r.weekly.as_ref().unwrap();
        let direct = |now| plan_with_deadlines(&b, &stage, &caller, None, weekly, now);
        assert_eq!(direct(other).unwrap_err(), PublishError::CallerClock);
        let mut expected = direct(acquired).unwrap();
        expected.guards.push(Guard {
            namespace: STAGE.into(),
            key: "inputs".into(),
            expected: Expected::Version(501),
        });
        let flag = format!(r#""override_active":{active}"#);
        assert!(expected.receipt.stage.contains(&flag));

        let cache = PassCache::new(b.clone(), "inputs").unwrap();
        assert_eq!(
            cache
                .get_or_load(501, acquired, |_| Ok(records(501, acquired, other)))
                .unwrap_err(),
            BindError::InvalidBinding("weekly data belongs to another pass")
        );
        let pass = cache.get_or_load(501, acquired, |_| Ok(r)).unwrap();
        assert_eq!(pass.plan(None, acquired).unwrap(), expected);

        for (l, h) in [
            (start - 1, AT_US),
            (start - 1, AT_US + 1),
            (start, AT_US - 1),
            (start + 1, AT_US - 1),
        ] {
            let time = Clock::new(l, h).unwrap();
            assert_eq!(
                pass.plan(None, time).unwrap_err(),
                PublishError::CallerClock
            );
            assert_eq!(
                cache
                    .get_or_load(501, time, |_| unreachable!())
                    .unwrap_err(),
                BindError::InvalidClock
            );
        }
        for time in [
            Clock::new(start, reset - 1).unwrap(),
            clock(AT_US),
            clock(reset - 1),
        ] {
            let hit = cache.get_or_load(501, time, |_| unreachable!()).unwrap();
            assert!(std::sync::Arc::ptr_eq(&hit, &pass));
            let w = hit.weekly.as_ref().unwrap();
            assert_eq!(
                (w.clock(), w.windows()["p1"].override_active),
                (acquired, active)
            );
            assert_eq!(hit.plan(None, time).unwrap(), expected);
        }
        assert_eq!(
            pass.plan(None, clock(reset)).unwrap_err(),
            PublishError::CallerClock
        );
        assert_eq!(
            cache
                .get_or_load(501, clock(reset), |_| unreachable!())
                .unwrap_err(),
            BindError::InvalidClock
        );

        let later = interval(lo + 2);
        let fresh = cache
            .get_or_load(502, later, |_| Ok(records(502, later, later)))
            .unwrap();
        assert!(fresh.weekly.as_ref().unwrap().windows()["p1"].override_active);
        let updated = fresh.plan(None, later).unwrap();
        assert!(updated.receipt.stage.contains(r#""override_active":true"#));
        assert_ne!(updated.receipt.digest, expected.receipt.digest);
        assert_eq!(
            pass.plan(None, later).unwrap_err(),
            PublishError::PassReplaced
        );
    }
}

// The same upper bound gives two acquisition intervals one stage time and,
// with every source and weekly version equal, identical guards. Only the lower
// bound in the receipt separates them. Each plan, also reused from its cache at
// a later clock, confirms its own readback and refuses the other's.
#[test]
fn weekly_receipt_readback_binds_the_lower_clock_bound_under_identical_guards() {
    let b = binding();
    let (obs, head) = weekly_rows("p1", AT_US - 10, AT_US + 500, AT_US + 120);
    let later = clock(AT_US + 1);
    let make = |lo: u64| {
        let at = Clock::new(lo, AT_US).unwrap();
        let cache = PassCache::new(b.clone(), "inputs").unwrap();
        let pass = cache
            .get_or_load(501, at, |binding| {
                let mut r = pass_records(501);
                r.clock = at;
                r.stage.pools.truncate(1);
                r.stage.pools[0].profiles.truncate(1);
                r.weekly = Some(WeeklySnapshot::bind(
                    binding,
                    at,
                    &[weekly_read("p1", &obs, Some(&head))],
                )?);
                Ok(r)
            })
            .unwrap();
        let plan = pass.plan(None, at).unwrap();
        let hit = cache.get_or_load(501, later, |_| unreachable!()).unwrap();
        assert_eq!(hit.plan(None, later).unwrap(), plan);
        let interval = format!(r#""clock_lo_us":{lo},"clock_hi_us":{AT_US},"#);
        assert!(plan.receipt.stage.contains(&interval));
        assert_eq!(
            confirm(&plan, &[502], &[committed(&plan, 502)]).unwrap(),
            plan.receipt
        );
        plan
    };
    let (wide, narrow) = (make(AT_US - 3), make(AT_US - 2));
    assert_eq!(wide.guards, narrow.guards);
    let lower = |lo: u64| format!(r#""clock_lo_us":{lo},"#);
    assert_eq!(
        wide.receipt
            .stage
            .replace(&lower(AT_US - 3), &lower(AT_US - 2)),
        narrow.receipt.stage
    );
    assert_ne!(wide.receipt.digest, narrow.receipt.digest);
    assert_ne!(wide.receipt.caller_digest, narrow.receipt.caller_digest);
    for (expected, other) in [(&wide, &narrow), (&narrow, &wide)] {
        assert_eq!(
            confirm(expected, &[502], &[committed(other, 502)]),
            Err(PublishError::ReadbackMismatch(RECEIPT_KEY.into()))
        );
    }
}

// Observation age is inclusive at 300 seconds. A pass acquired before or at
// that limit, at a point or straddling clock, expires one microsecond later in
// either read order while the peer's override is still armed. Fresh binds of
// the stale member refuse with its key until a corrected retry at the same
// revision, which plans only until the peer's deadline.
#[test]
fn earliest_weekly_observation_expires_cached_passes_until_a_corrected_retry() {
    let b = binding();
    let now = clock(AT_US);
    let last = AT_US + 40;
    let deadline = AT_US + 120;
    let reset = AT_US + 8_000_000;
    let limits = [clock(last), Clock::new(last - 1, last).unwrap()];
    // The first advances only the upper endpoint of the point limit.
    let stale = [Clock::new(last, last + 1).unwrap(), clock(last + 1)];
    for (aging, peer) in [("p1", "p2"), ("p2", "p1")] {
        let old = weekly_rows(aging, last - 300_000_000, reset, reset).0;
        let mut fresh = weekly_rows(aging, AT_US, reset, reset).0;
        fresh.version = 13;
        let (mut other, mut head) = weekly_rows(peer, AT_US, reset, deadline);
        other.version = 21;
        head.version = 22;
        let unavailable = BindError::Malformed {
            key: old.key.clone(),
            reason: "weekly observation unavailable at this clock",
        };
        for reverse in [false, true] {
            let load = |revision, time: Clock, row: &Record| {
                let mut reads = [
                    weekly_read(aging, row, None),
                    weekly_read(peer, &other, Some(&head)),
                ];
                if reverse {
                    reads.reverse();
                }
                let mut r = pass_records(revision);
                r.clock = time;
                r.stage = acquisition_at(time.stage_seconds());
                r.stage.pools.truncate(1);
                r.caller = caller_at(time.stage_seconds());
                r.weekly = Some(WeeklySnapshot::bind(&b, time, &reads)?);
                Ok(r)
            };
            let early = PassCache::new(b.clone(), "inputs").unwrap();
            let before = early
                .get_or_load(500, now, |_| load(500, now, &old))
                .unwrap();
            let expected = before.plan(None, now).unwrap();
            let mut passes = Vec::new();
            for edge in limits {
                let hit = early.get_or_load(500, edge, |_| unreachable!()).unwrap();
                assert!(std::sync::Arc::ptr_eq(&before, &hit));
                assert_eq!(hit.plan(None, edge).unwrap(), expected);
                let cache = PassCache::new(b.clone(), "inputs").unwrap();
                let pass = cache
                    .get_or_load(500, edge, |_| load(500, edge, &old))
                    .unwrap();
                assert!(pass.weekly.as_ref().unwrap().valid_at(edge));
                pass.plan(None, edge).unwrap();
                passes.push((cache, pass));
            }
            passes.push((early, before));
            for (cache, pass) in &passes {
                let w = pass.weekly.as_ref().unwrap();
                assert_eq!(w.windows()[aging].valid_until_us, last + 1);
                assert_eq!(w.windows()[aging].effective_deadline_us, reset);
                assert!(w.windows()[peer].override_active);
                assert_eq!(w.windows()[peer].valid_until_us, deadline);
                for t in stale {
                    assert!(!w.valid_at(t));
                    assert_eq!(pass.plan(None, t), Err(PublishError::CallerClock));
                    assert_eq!(
                        cache.get_or_load(500, t, |_| unreachable!()).unwrap_err(),
                        BindError::InvalidClock
                    );
                }
                for t in stale {
                    let failed = cache.get_or_load(501, t, |_| load(501, t, &old));
                    assert_eq!(failed.unwrap_err(), unavailable);
                }
                let retry = cache
                    .get_or_load(501, stale[0], |_| load(501, stale[0], &fresh))
                    .unwrap();
                let plan = retry.plan(None, clock(deadline - 1)).unwrap();
                for row in [&fresh, &other, &head] {
                    assert!(plan.guards.contains(&Guard {
                        namespace: QUOTA.into(),
                        key: row.key.clone(),
                        expected: Expected::Version(row.version)
                    }));
                }
                assert_eq!(
                    retry.plan(None, clock(deadline)),
                    Err(PublishError::CallerClock)
                );
            }
        }
    }
}

// Swapping the member ages keeps the earliest expiry and every source guard.
// The receipt still binds each member to its own freshness limit, so each plan
// confirms its own readback and refuses the other's.
#[test]
fn weekly_readback_distinguishes_which_member_expires_first() {
    let b = binding();
    let now = clock(AT_US);
    let edge = Clock::new(AT_US, AT_US + 1).unwrap();
    let oldest = AT_US - 300_000_000;
    let reset = AT_US + 500;
    let deadline = AT_US + 120;
    let head = weekly_rows("p1", oldest - 1, reset, deadline).1;
    let make = |first: u64, second: u64| {
        let a = weekly_rows("p1", oldest + first, reset, deadline).0;
        let z = weekly_rows("p2", oldest + second, reset, deadline).0;
        let reads = [
            weekly_read("p1", &a, Some(&head)),
            weekly_read("p2", &z, None),
        ];
        let cache = PassCache::new(b.clone(), "inputs").unwrap();
        let pass = cache
            .get_or_load(501, now, |binding| {
                let mut r = pass_records(501);
                r.stage.pools.truncate(1);
                r.weekly = Some(WeeklySnapshot::bind(binding, now, &reads)?);
                Ok(r)
            })
            .unwrap();
        let plan = pass.plan(None, now).unwrap();
        for (end, offset) in [(deadline, first), (reset, second)] {
            let until = AT_US + offset + 1;
            let evidence = format!(r#""effective_deadline_us":{end},"valid_until_us":{until},"#);
            assert!(plan.receipt.stage.contains(&evidence));
        }
        assert_eq!(pass.plan(None, edge), Err(PublishError::CallerClock));
        let expired = if first == 0 { &a } else { &z };
        assert_eq!(
            WeeklySnapshot::bind(&b, edge, &reads).unwrap_err(),
            BindError::Malformed {
                key: expired.key.clone(),
                reason: "weekly observation unavailable at this clock",
            }
        );
        assert_eq!(
            confirm(&plan, &[502], &[committed(&plan, 502)]).unwrap(),
            plan.receipt
        );
        plan
    };
    let (left, right) = (make(0, 1), make(1, 0));
    assert_eq!(left.guards, right.guards);
    assert_ne!(left.receipt.digest, right.receipt.digest);
    assert_ne!(left.receipt.caller_digest, right.receipt.caller_digest);
    for (own, other) in [(&left, &right), (&right, &left)] {
        assert_eq!(
            confirm(own, &[502], &[committed(other, 502)]),
            Err(PublishError::ReadbackMismatch(RECEIPT_KEY.into()))
        );
    }
}

// Two members expire together. Complementary partial retries at one revision,
// in either read or retry order, never combine into a pass. Only a complete
// fresh read recovers, until a corrected observation ages out at AT_US + 3 or
// the armed deadline at AT_US + 120 wins.
#[test]
fn simultaneous_weekly_expiry_requires_one_complete_fresh_retry() {
    let b = binding();
    let last = clock(AT_US);
    let stale = Clock::new(AT_US, AT_US + 1).unwrap();
    let oldest = AT_US - 300_000_000;
    let reset = AT_US + 500;
    let deadline = AT_US + 120;
    let (a, head) = weekly_rows("p1", oldest, reset, deadline);
    let mut z = weekly_rows("p2", oldest, reset, reset).0;
    z.version = 21;
    let mut fresh_a = weekly_rows("p1", AT_US, reset, reset).0;
    fresh_a.version = 31;
    for (seen, cutoff) in [(oldest + 2, AT_US + 3), (AT_US, deadline)] {
        let mut fresh_z = weekly_rows("p2", seen, reset, reset).0;
        fresh_z.version = 32;
        for (reverse, swap) in [(false, false), (false, true), (true, false), (true, true)] {
            let cache = PassCache::new(b.clone(), "inputs").unwrap();
            let load = |revision, time: Clock, left: &Record, right: &Record| {
                cache.get_or_load(revision, time, |binding| {
                    let mut reads = [
                        weekly_read("p1", left, Some(&head)),
                        weekly_read("p2", right, None),
                    ];
                    if reverse {
                        reads.reverse();
                    }
                    let mut r = pass_records(revision);
                    r.clock = time;
                    r.stage = acquisition_at(time.stage_seconds());
                    r.stage.pools.truncate(1);
                    r.caller = caller_at(time.stage_seconds());
                    r.weekly = Some(WeeklySnapshot::bind(binding, time, &reads)?);
                    Ok(r)
                })
            };
            let old = load(500, last, &a, &z).unwrap();
            for profile in ["p1", "p2"] {
                assert_eq!(
                    old.weekly.as_ref().unwrap().windows()[profile].valid_until_us,
                    AT_US + 1
                );
            }
            old.plan(None, last).unwrap();
            assert_eq!(old.plan(None, stale), Err(PublishError::CallerClock));
            assert_eq!(
                cache
                    .get_or_load(500, stale, |_| unreachable!())
                    .unwrap_err(),
                BindError::InvalidClock
            );
            let mut partials = [(&fresh_a, &z, &z), (&a, &fresh_z, &a)];
            if swap {
                partials.reverse();
            }
            for (left, right, missing) in partials {
                assert_eq!(
                    load(501, stale, left, right).unwrap_err(),
                    BindError::Malformed {
                        key: missing.key.clone(),
                        reason: "weekly observation unavailable at this clock"
                    }
                );
                for t in [last, stale] {
                    assert_eq!(old.plan(None, t), Err(PublishError::PassReplaced));
                    assert_eq!(
                        cache.get_or_load(500, t, |_| unreachable!()).unwrap_err(),
                        BindError::CallerMoved
                    );
                }
            }
            let retry = load(501, stale, &fresh_a, &fresh_z).unwrap();
            let end = clock(cutoff - 1);
            let hit = cache.get_or_load(501, end, |_| unreachable!()).unwrap();
            assert!(std::sync::Arc::ptr_eq(&retry, &hit));
            let plan = hit.plan(None, end).unwrap();
            for row in [&fresh_a, &fresh_z, &head] {
                assert!(plan.guards.contains(&Guard {
                    namespace: QUOTA.into(),
                    key: row.key.clone(),
                    expected: Expected::Version(row.version)
                }));
            }
            assert!(plan.guards.contains(&Guard {
                namespace: STAGE.into(),
                key: "inputs".into(),
                expected: Expected::Version(501)
            }));
            assert_eq!(
                retry.plan(None, clock(cutoff)),
                Err(PublishError::CallerClock)
            );
            assert_eq!(
                cache
                    .get_or_load(501, clock(cutoff), |_| unreachable!())
                    .unwrap_err(),
                BindError::InvalidClock
            );
        }
    }
}

// After complementary partial failures, a complete retry binds each adjacent
// version at 2^53 to its own member while a third member's armed deadline still
// bounds the pass. Exchanging the versions keeps distinct receipts, so each
// plan confirms only its own readback.
#[test]
fn weekly_retry_binds_adjacent_versions_to_their_own_members() {
    let now = clock(AT_US);
    let reset = AT_US + 500;
    let deadline = AT_US + 120;
    let (peer, head) = weekly_rows("p3", AT_US, reset, deadline);
    let observed = |profile, seen, version| {
        let mut row = weekly_rows(profile, seen, reset, reset).0;
        row.version = version;
        row
    };
    let old_a = observed("p1", AT_US - 300_000_001, 11);
    let old_b = observed("p2", AT_US - 300_000_001, 11);
    let recover = |first, second| {
        let cache = PassCache::new(binding(), "inputs").unwrap();
        let load = |a: &Record, b: &Record| {
            cache.get_or_load(501, now, |binding| {
                let mut r = pass_records(501);
                r.weekly = Some(WeeklySnapshot::bind(
                    binding,
                    now,
                    &[
                        weekly_read("p2", b, None),
                        weekly_read("p3", &peer, Some(&head)),
                        weekly_read("p1", a, None),
                    ],
                )?);
                Ok(r)
            })
        };
        for (result, stale) in [
            (load(&observed("p1", AT_US, 31), &old_b), &old_b),
            (load(&old_a, &observed("p2", AT_US, 32)), &old_a),
        ] {
            assert_eq!(
                result.unwrap_err(),
                BindError::Malformed {
                    key: stale.key.clone(),
                    reason: "weekly observation unavailable at this clock",
                }
            );
        }
        let a = observed("p1", AT_US, first);
        let b = observed("p2", AT_US, second);
        let pass = load(&a, &b).unwrap();
        let plan = pass.plan(None, clock(deadline - 1)).unwrap();
        for (profile, row) in [("p1", &a), ("p2", &b), ("p3", &peer)] {
            let member = member_key("backend", profile).unwrap();
            let pair = format!(
                r#""member":"{member}","observation_version":{},"#,
                row.version
            );
            assert!(plan.receipt.stage.contains(&pair));
        }
        for row in [&a, &b, &peer, &head] {
            assert!(plan.guards.contains(&Guard {
                namespace: QUOTA.into(),
                key: row.key.clone(),
                expected: Expected::Version(row.version)
            }));
        }
        assert_eq!(
            pass.plan(None, clock(deadline)),
            Err(PublishError::CallerClock)
        );
        assert_eq!(
            cache
                .get_or_load(501, clock(deadline), |_| unreachable!())
                .unwrap_err(),
            BindError::InvalidClock
        );
        assert_eq!(
            confirm(&plan, &[502], &[committed(&plan, 502)]).unwrap(),
            plan.receipt
        );
        plan
    };
    // These adjacent versions compare equal after a binary64 conversion.
    let v = 1_u64 << 53;
    let (left, right) = (recover(v, v + 1), recover(v + 1, v));
    assert_ne!(left.receipt.digest, right.receipt.digest);
    assert_ne!(left.receipt.caller_digest, right.receipt.caller_digest);
    for (own, other) in [(&left, &right), (&right, &left)] {
        assert_eq!(
            confirm(own, &[502], &[committed(other, 502)]),
            Err(PublishError::ReadbackMismatch(RECEIPT_KEY.into()))
        );
    }
}

// A structurally valid weekly snapshot can still omit a pool contributor or
// reference a profile absent from the caller. Neither may fill the cache, and a
// corrected load at the same revision must still run.
#[test]
fn unbound_weekly_profiles_leave_the_same_revision_open_for_retry() {
    let b = binding();
    let now = clock(AT_US);
    let row = |profile| weekly_rows(profile, AT_US, AT_US + 8_000_000, AT_US + 120).0;
    let (a, z, extra, foreign) = (row("p1"), row("p2"), row("p3"), row("p4"));
    let first = || weekly_read("p1", &a, None);
    let second = || weekly_read("p2", &z, None);
    let known = || weekly_read("p3", &extra, None);
    let unknown = || weekly_read("p4", &foreign, None);
    let records = |reads: &[WeeklyRead<'_>]| {
        let mut r = pass_records(502);
        r.stage.pools.truncate(1);
        r.weekly = Some(WeeklySnapshot::bind(&b, now, reads).unwrap());
        r
    };
    let pass = records(&[first(), second()]);
    let stage = produce(&b, &pass.stage).unwrap();
    let caller = caller_snapshot(&b, &pass.caller).unwrap();
    let direct = |r: &PassRecords| {
        plan_with_deadlines(&b, &stage, &caller, None, r.weekly.as_ref().unwrap(), now)
    };
    // Both pool profiles are required. Additional members must belong to the caller.
    for reads in [&[first()][..], &[second()], &[first(), second(), unknown()]] {
        let cache = PassCache::new(b.clone(), "inputs").unwrap();
        // Weekly data is optional: a pass without it needs no profile evidence.
        let old = cache
            .get_or_load(501, now, |_| Ok(pass_records(501)))
            .unwrap();
        old.plan(None, now).unwrap();
        let bad = records(reads);
        assert_eq!(
            direct(&bad),
            Err(PublishError::WeeklyEvidence("unbound profile"))
        );
        assert_eq!(
            cache.get_or_load(502, now, |_| Ok(bad)).unwrap_err(),
            BindError::InvalidBinding("unbound weekly profile")
        );
        assert_eq!(old.plan(None, now), Err(PublishError::PassReplaced));
        assert_eq!(
            cache.get_or_load(501, now, |_| unreachable!()).unwrap_err(),
            BindError::CallerMoved
        );

        // A caller-bound member outside the contributing pool remains valid.
        let good = records(&[first(), second(), known()]);
        let mut expected = direct(&good).unwrap();
        expected.guards.push(Guard {
            namespace: STAGE.into(),
            key: "inputs".into(),
            expected: Expected::Version(502),
        });
        let mut loaded = false;
        let retry = cache
            .get_or_load(502, now, |_| {
                loaded = true;
                Ok(good)
            })
            .unwrap();
        assert!(loaded);
        let plan = retry.plan(None, now).unwrap();
        assert_eq!(plan, expected);
        for obs in [&a, &z, &extra] {
            assert!(plan.guards.contains(&Guard {
                namespace: QUOTA.into(),
                key: obs.key.clone(),
                expected: Expected::Version(obs.version),
            }));
        }
        let hit = cache.get_or_load(502, now, |_| unreachable!()).unwrap();
        assert!(std::sync::Arc::ptr_eq(&retry, &hit));
    }
}

// The stage needs p1 and p2. The caller also knows p3, whose evidence
// still carries guards and a deadline when supplied. It cannot replace p2.
#[test]
fn cached_weekly_retry_preserves_caller_bound_extra_evidence() {
    let b = binding();
    let now = clock(AT_US);
    let reset = AT_US + 500;
    let deadline = AT_US + 120;
    let a = weekly_rows("p1", AT_US, reset, reset).0;
    let z = weekly_rows("p2", AT_US, reset, reset).0;
    let (extra, head) = weekly_rows("p3", AT_US, reset, deadline);
    let foreign = weekly_rows("p4", AT_US, reset, reset).0;
    let records = |reads: &[WeeklyRead<'_>]| {
        let mut r = pass_records(501);
        r.stage.pools.truncate(1);
        r.weekly = Some(WeeklySnapshot::bind(&b, now, reads).unwrap());
        r
    };
    let good = records(&[
        weekly_read("p1", &a, None),
        weekly_read("p2", &z, None),
        weekly_read("p3", &extra, Some(&head)),
    ]);
    let stage = produce(&b, &good.stage).unwrap();
    let caller = caller_snapshot(&b, &good.caller).unwrap();
    let direct = |r: &PassRecords| {
        plan_with_deadlines(&b, &stage, &caller, None, r.weekly.as_ref().unwrap(), now)
    };
    let cache = PassCache::new(b.clone(), "inputs").unwrap();
    for bad in [
        records(&[
            weekly_read("p1", &a, None),
            weekly_read("p3", &extra, Some(&head)),
        ]),
        records(&[
            weekly_read("p1", &a, None),
            weekly_read("p2", &z, None),
            weekly_read("p4", &foreign, None),
        ]),
    ] {
        assert_eq!(
            direct(&bad),
            Err(PublishError::WeeklyEvidence("unbound profile"))
        );
        assert!(matches!(
            cache.get_or_load(501, now, |_| Ok(bad)),
            Err(BindError::InvalidBinding(_))
        ));
    }
    let mut expected = direct(&good).unwrap();
    expected.guards.push(Guard {
        namespace: STAGE.into(),
        key: "inputs".into(),
        expected: Expected::Version(501),
    });
    let retry = cache.get_or_load(501, now, |_| Ok(good)).unwrap();
    let plan = retry.plan(None, clock(deadline - 1)).unwrap();
    assert_eq!(plan, expected);
    for row in [&extra, &head] {
        assert!(plan.guards.contains(&Guard {
            namespace: QUOTA.into(),
            key: row.key.clone(),
            expected: Expected::Version(row.version),
        }));
    }
    assert_eq!(
        retry.plan(None, clock(deadline)),
        Err(PublishError::CallerClock)
    );
}

// Both lookups refuse, but only the first acquisition was unusable.
// The second reader is late for a valid cut at the inclusive source limit.
#[test]
fn late_retry_preserves_corrected_source_evidence_at_the_freshness_limit() {
    let b = binding();
    let acquired = Clock::new(AT_US - 2, AT_US).unwrap();
    let late = Clock::new(AT_US, AT_US + 1).unwrap();
    let source = Source::Rotation;
    let until = AT_US - 60_000_000;
    let records = |end, version| {
        let mut r = pass_records(501);
        r.clock = acquired;
        let row = Record::new(
            ROTATION,
            &Binding::coverage_key(source),
            coverage_value(
                source.name(),
                AT - source.horizon() - 5.0,
                clock(end).stage_seconds(),
                true,
                3,
            ),
            version,
        );
        for cut in [&mut r.stage.before, &mut r.stage.after] {
            *cut.iter_mut().find(|x| x.namespace == ROTATION).unwrap() = row.clone();
        }
        r
    };
    let cache = PassCache::new(b.clone(), "inputs").unwrap();
    let v = (1_u64 << 53) - 1;
    let stale = records(until - 1, v);
    assert_eq!(
        produce(&b, &stale.stage).unwrap().coverage[&source],
        Coverage::Stale
    );
    assert_eq!(
        cache.get_or_load(501, acquired, |_| Ok(stale)).unwrap_err(),
        BindError::InvalidClock
    );
    let mut loaded = false;
    let retry = cache.get_or_load(501, late, |_| {
        loaded = true;
        Ok(records(until, v + 1))
    });
    assert!(loaded, "stale acquisition blocked the corrected loader");
    assert_eq!(retry.unwrap_err(), BindError::InvalidClock);
    let pass = cache
        .get_or_load(501, acquired, |_| unreachable!())
        .unwrap();
    assert_eq!(pass.stage.coverage[&source], Coverage::Covered);
    let plan = pass.plan(None, acquired).unwrap();
    let receipt = confirm(&plan, &[502], &[committed(&plan, 502)]).unwrap();
    assert_eq!(Receipt::parse(&plan.puts[0].value).unwrap(), receipt);
    assert_eq!(receipt.sources[&source], v + 1);
    assert!(plan.guards.contains(&Guard {
        namespace: ROTATION.into(),
        key: Binding::coverage_key(source),
        expected: Expected::Version(v + 1),
    }));
    assert_eq!(pass.plan(None, late), Err(PublishError::CallerClock));
}

// Only coverage versions enter the receipt's count fields. The input
// revision and committed readback version remain full-width store versions,
// and stale source evidence keeps its clock refusal ahead of the range check.
#[test]
fn unencodable_coverage_versions_leave_the_cache_revision_retryable() {
    let now = clock(AT_US);
    let limit = 1_u64 << 53;
    let b = binding();
    let expired = coverage_value(
        Source::Rotation.name(),
        AT - Source::Rotation.horizon() - 5.0,
        AT - stage::FRESHNESS_S - 1.0,
        true,
        3,
    );
    for source in [
        Some(Source::Quota),
        Some(Source::Rotation),
        Some(Source::Demand),
        None,
    ] {
        let records = |revision, version| {
            let mut r = pass_records(revision);
            if let Some(s) = source {
                for cut in [&mut r.stage.before, &mut r.stage.after] {
                    cut.iter_mut()
                        .find(|row| row.key == Binding::coverage_key(s))
                        .unwrap()
                        .version = version;
                }
            } else {
                r.caller.before.as_mut().unwrap().version = version;
                r.caller.after.as_mut().unwrap().version = version;
            }
            r
        };
        let stale = |revision, version| {
            let mut r = records(revision, version);
            for cut in [&mut r.stage.before, &mut r.stage.after] {
                cut.iter_mut()
                    .find(|row| row.key == Binding::coverage_key(Source::Rotation))
                    .unwrap()
                    .value = expired.clone().into_bytes();
            }
            r
        };
        for revision in [u64::MAX - 1, u64::MAX] {
            for advance in [false, true] {
                let cache = PassCache::new(b.clone(), "inputs").unwrap();
                let old = advance.then(|| {
                    cache
                        .get_or_load(501, now, |_| Ok(pass_records(501)))
                        .unwrap()
                });
                for version in [limit + 1, u64::MAX] {
                    let bad = records(revision, version);
                    let stage = produce(&b, &bad.stage).unwrap();
                    let caller = caller_snapshot(&b, &bad.caller).unwrap();
                    let reason = if source.is_some() {
                        "receipt source version is invalid"
                    } else {
                        "receipt caller version is invalid"
                    };
                    assert_eq!(
                        plan(&b, &stage, &caller, None).unwrap_err(),
                        PublishError::MalformedReceipt(reason)
                    );
                    let late = stale(revision, version);
                    assert_eq!(
                        produce(&b, &late.stage).unwrap().coverage[&Source::Rotation],
                        Coverage::Stale
                    );
                    assert_eq!(
                        cache.get_or_load(revision, now, |_| Ok(late)).unwrap_err(),
                        BindError::InvalidClock,
                        "{source:?} {version}"
                    );
                    let failed = cache.get_or_load(revision, now, |_| Ok(bad));
                    assert_eq!(
                        failed.err(),
                        Some(BindError::InvalidBinding(
                            "coverage version exceeds receipt range"
                        )),
                        "{source:?} {version}"
                    );
                    if let Some(pass) = &old {
                        assert_eq!(
                            pass.plan(None, now).unwrap_err(),
                            PublishError::PassReplaced
                        );
                        assert_eq!(
                            cache.get_or_load(501, now, |_| unreachable!()).unwrap_err(),
                            BindError::CallerMoved
                        );
                    }
                }
                let retry = cache
                    .get_or_load(revision, now, |_| Ok(records(revision, limit)))
                    .unwrap();
                let p = retry.plan(None, now).unwrap();
                let parsed = Receipt::parse(&p.puts[0].value).unwrap();
                assert_eq!(parsed, p.receipt);
                assert_eq!(
                    source.map_or(parsed.caller_version, |s| parsed.sources[&s]),
                    limit
                );
                let (namespace, key) = match source {
                    Some(s) => (b.namespace(s), Binding::coverage_key(s)),
                    None => (QUOTA, QUOTA_STATE_COVERAGE_KEY.to_string()),
                };
                let tx = p.transaction(None);
                for (namespace, key, version) in [
                    (namespace, key.as_str(), limit),
                    (STAGE, "inputs", revision),
                ] {
                    assert!(p.guards.contains(&Guard {
                        namespace: namespace.into(),
                        key: key.into(),
                        expected: Expected::Version(version),
                    }));
                    assert!(tx.contains(&format!(
                        r#"{{"namespace":"{namespace}","key":[{}],"expected":{{"Version":{version}}}}}"#,
                        key_bytes(key)
                    )));
                }
                // The receipt commits after the revision it guards.
                if let Some(next) = revision.checked_add(1) {
                    assert_eq!(
                        confirm(&p, &[next], &[committed(&p, next)]).unwrap(),
                        parsed
                    );
                }
                let hit = cache
                    .get_or_load(revision, now, |_| unreachable!())
                    .unwrap();
                assert!(std::sync::Arc::ptr_eq(&retry, &hit));
            }
        }
    }
}

// Coverage versions enter receipt count fields. Weekly versions, profile
// state and the cache revision retain their full width across the same retry.
#[test]
fn receipt_limit_does_not_narrow_weekly_or_profile_evidence() {
    let b = binding();
    let now = clock(AT_US);
    let limit = 1_u64 << 53;
    let revision = u64::MAX - 1;
    let (mut obs, mut head) = weekly_rows("p1", AT_US, AT_US + 500, AT_US + 120);
    obs.version = limit + 1;
    head.version = u64::MAX - 3;
    let records = |version| {
        let mut r = pass_records(revision);
        r.stage.pools.truncate(1);
        r.stage.pools[0].profiles.truncate(1);
        r.weekly =
            Some(WeeklySnapshot::bind(&b, now, &[weekly_read("p1", &obs, Some(&head))]).unwrap());
        r.caller.rows[0].version = u64::MAX - 2;
        r.caller.before.as_mut().unwrap().version = version;
        r.caller.after.as_mut().unwrap().version = version;
        r
    };
    let cache = PassCache::new(b.clone(), "inputs").unwrap();
    assert_eq!(
        cache
            .get_or_load(revision, now, |_| Ok(records(limit + 1)))
            .unwrap_err(),
        BindError::InvalidBinding("coverage version exceeds receipt range")
    );
    let pass = cache
        .get_or_load(revision, now, |_| Ok(records(limit)))
        .unwrap();
    assert_eq!(pass.caller.profiles["p1"].version, u64::MAX - 2);
    let prior = planned(AT - 60.0, None).unwrap();
    let wide = committed(&prior, limit + 1);
    assert_eq!(
        pass.plan(Some(&wide), now).unwrap_err(),
        PublishError::MalformedReceipt("receipt previous version is invalid")
    );
    let hit = cache
        .get_or_load(revision, now, |_| unreachable!())
        .unwrap();
    assert!(std::sync::Arc::ptr_eq(&pass, &hit));
    let plan = hit.plan(Some(&committed(&prior, limit)), now).unwrap();
    let parsed = Receipt::parse(&plan.puts[0].value).unwrap();
    assert_eq!(
        (parsed.previous, parsed.caller_version),
        (Some(limit), limit)
    );
    assert!(
        parsed
            .stage
            .contains(&format!(r#""observation_version":{},"#, obs.version))
    );
    assert!(
        parsed
            .stage
            .contains(&format!(r#""head_version":{},"#, head.version))
    );
    for (ns, key, version) in [
        (QUOTA, obs.key.as_str(), obs.version),
        (QUOTA, head.key.as_str(), head.version),
        (STAGE, "inputs", revision),
    ] {
        assert!(plan.guards.contains(&Guard {
            namespace: ns.into(),
            key: key.into(),
            expected: Expected::Version(version),
        }));
    }
    assert_eq!(
        confirm(&plan, &[u64::MAX], &[committed(&plan, u64::MAX)]).unwrap(),
        parsed
    );
}

// The byte limit applies to the canonical stage including weekly evidence,
// before escaping that stage into the outer receipt.
fn check_stage_size_retry(weekly: bool) {
    let b = binding();
    let now = clock(AT_US);
    let records = |padding| {
        let mut r = pass_records(502);
        r.stage.pools.truncate(1);
        r.stage.pools[0].profiles.truncate(1);
        r.stage.pools[0].name = format!("\u{e9}{}", "x".repeat(padding));
        if weekly {
            let (obs, head) = weekly_rows("p1", AT_US, AT_US + 8_000_000, AT_US + 120);
            r.weekly = Some(
                WeeklySnapshot::bind(&b, now, &[weekly_read("p1", &obs, Some(&head))]).unwrap(),
            );
        }
        r
    };
    let direct = |r: &PassRecords| {
        let stage = produce(&b, &r.stage).unwrap();
        let caller = caller_snapshot(&b, &r.caller).unwrap();
        match &r.weekly {
            Some(w) => plan_with_deadlines(&b, &stage, &caller, None, w, now),
            None => plan(&b, &stage, &caller, None),
        }
    };
    let padding = MAX_STAGE_BYTES - direct(&records(0)).unwrap().receipt.stage.len();
    let oversized = records(padding + 1);
    if weekly {
        assert!(produce(&b, &oversized.stage).unwrap().canonical().len() < MAX_STAGE_BYTES);
    }
    assert_eq!(direct(&oversized).unwrap_err(), PublishError::StageTooLarge);
    let cache = PassCache::new(b.clone(), "inputs").unwrap();
    let old = cache
        .get_or_load(501, now, |_| Ok(pass_records(501)))
        .unwrap();
    let failed = cache.get_or_load(502, now, |_| Ok(oversized));
    assert_eq!(old.plan(None, now).unwrap_err(), PublishError::PassReplaced);
    assert_eq!(
        cache.get_or_load(501, now, |_| unreachable!()).unwrap_err(),
        BindError::CallerMoved
    );
    if let Ok(pass) = &failed {
        assert_eq!(
            pass.plan(None, now).unwrap_err(),
            PublishError::StageTooLarge
        );
    }
    let mut loaded = false;
    let retry = cache.get_or_load(502, now, |_| {
        loaded = true;
        Ok(records(padding))
    });
    assert!(loaded, "oversized stage blocked the corrected loader");
    assert_eq!(
        failed.err(),
        Some(BindError::InvalidBinding("stage exceeds the receipt bound"))
    );
    let pass = retry.unwrap();
    let p = pass.plan(None, now).unwrap();
    assert_eq!(p.receipt.stage.len(), MAX_STAGE_BYTES);
    assert!(p.puts[0].value.len() > MAX_STAGE_BYTES);
    assert_eq!(p.receipt.stage.contains(r#""weekly_pacing":"#), weekly);
    let hit = cache.get_or_load(502, now, |_| unreachable!()).unwrap();
    assert!(std::sync::Arc::ptr_eq(&pass, &hit));
}

#[test]
fn oversized_stage_allows_corrected_retry_at_exact_limit() {
    check_stage_size_retry(false);
}

#[test]
fn weekly_evidence_counts_toward_cached_stage_byte_limit() {
    check_stage_size_retry(true);
}

// The size limit applies to publishable stages. A preview with an
// unrelated capacity gap must still identify the missing measurement.
#[test]
fn oversized_incomplete_preview_keeps_the_capacity_refusal() {
    let b = binding();
    let now = clock(AT_US);
    let mut r = pass_records(501);
    r.stage.pools[0].name = "x".repeat(MAX_STAGE_BYTES);
    r.stage.pools[1].capacity = None;
    let gap = Gap::CapacityUnknown(r.stage.pools[1].name.clone());
    let stage = produce(&b, &r.stage).unwrap();
    assert!(stage.canonical().len() > MAX_STAGE_BYTES);
    let caller = caller_snapshot(&b, &r.caller).unwrap();
    let refused = PublishError::Refused(stage::Refusal(vec![gap.clone()]));
    assert_eq!(plan(&b, &stage, &caller, None).unwrap_err(), refused);
    let cache = PassCache::new(b, "inputs").unwrap();
    let preview = cache.get_or_load(501, now, |_| Ok(r)).unwrap();
    assert_eq!(preview.stage.gaps, vec![gap]);
    assert_eq!(preview.plan(None, now).unwrap_err(), refused);
}

// At reset equality the inactive weekly flag takes one more byte than the
// active flag. Bound the UTF-8 stage, including weekly evidence, before the
// receipt escapes it a second time.
#[test]
fn weekly_flag_can_cross_the_stage_byte_limit_without_changing_the_pool() {
    let b = binding();
    let lo = AT_US - 1;
    let now = Clock::new(lo, AT_US).unwrap();
    let reset = AT_US + 120;
    let obs = weekly_rows("p1", lo - 1, reset, reset).0;
    let records = |set, version, padding| {
        let mut head = weekly_rows("p1", set, reset, reset).1;
        head.version = version;
        let mut r = pass_records(501);
        r.clock = now;
        r.stage.pools.truncate(1);
        let pool = &mut r.stage.pools[0];
        pool.profiles.truncate(1);
        pool.name = format!("\u{e9}\"\\{}", "x".repeat(padding));
        r.weekly =
            Some(WeeklySnapshot::bind(&b, now, &[weekly_read("p1", &obs, Some(&head))]).unwrap());
        r
    };
    let direct = |r: &PassRecords| {
        plan_with_deadlines(
            &b,
            &produce(&b, &r.stage).unwrap(),
            &caller_snapshot(&b, &r.caller).unwrap(),
            None,
            r.weekly.as_ref().unwrap(),
            now,
        )
    };
    let size = |set, version| {
        direct(&records(set, version, 0))
            .unwrap()
            .receipt
            .stage
            .len()
    };
    let padding = MAX_STAGE_BYTES - size(lo, 42);
    assert_eq!(size(AT_US, 41) + padding, MAX_STAGE_BYTES + 1);
    let bad = records(AT_US, 41, padding);
    assert!(matches!(direct(&bad), Err(PublishError::StageTooLarge)));
    let cache = PassCache::new(b.clone(), "inputs").unwrap();
    let failed = cache.get_or_load(501, now, |_| Ok(bad));
    let mut loaded = false;
    let pass = cache
        .get_or_load(501, now, |_| {
            loaded = true;
            Ok(records(lo, 42, padding))
        })
        .unwrap();
    assert!(loaded, "oversized weekly stage blocked corrected retry");
    assert!(failed.is_err());
    let plan = pass.plan(None, now).unwrap();
    assert_eq!(plan.receipt.stage.len(), MAX_STAGE_BYTES);
    assert!(plan.puts[0].value.len() > MAX_STAGE_BYTES);
    assert!(plan.receipt.stage.contains(r#""override_active":true"#));
    let receipt = Receipt::parse(&plan.puts[0].value).unwrap();
    assert_eq!(
        confirm(&plan, &[502], &[committed(&plan, 502)]).unwrap(),
        receipt
    );
}

// A pass scan can be wider than the owner's publication. The refresh verifier
// must check the raw timestamps before treating pressure as attested.
#[test]
fn complete_pass_counts_supplied_requests_through_the_pass_clock() {
    let until = AT - 2.0;
    for (time, retained) in [(until, 1), (until + 1.0, 1), (AT, 1), (AT + 1.0, 0)] {
        let mut a = acquisition();
        a.rows.retain(|row| row.namespace != QUOTA);
        a.rows
            .push(quota_row(time, 1, "rotation-request", Some("p1")));
        let attested = u64::from(time <= until);
        a.before[0] = coverage(Source::Quota, AT, attested, 101);
        a.after.clone_from(&a.before);
        let snapshot = produce(&binding(), &a).unwrap();
        snapshot.require_complete().unwrap();
        assert_eq!(snapshot.pools[0].rotation_requests, retained);
        assert_eq!(snapshot.quota_counts.rotation_requests, retained);
    }
}

#[test]
fn equal_time_journal_order_is_absent_from_the_stage() {
    let history = |events: [&str; 3]| {
        let mut a = acquisition();
        a.rows.retain(|row| row.namespace != QUOTA);
        a.before[0] = coverage(Source::Quota, AT, 3, 101);
        a.after.clone_from(&a.before);
        for (i, event) in events.into_iter().enumerate() {
            a.rows
                .push(quota_row(AT - 60.0, i as u64, event, Some("p1")));
        }
        a
    };
    let early = history(["rotation-request", "closed", "opened"]);
    let late = history(["closed", "opened", "rotation-request"]);
    assert_ne!(
        early.rows.last().unwrap().key,
        late.rows.last().unwrap().key
    );
    let first = produce(&binding(), &early).unwrap();
    let second = produce(&binding(), &late).unwrap();
    assert_eq!(first.canonical(), second.canonical());
    assert_eq!(first.pools[0].rotation_requests, 1);
}

#[test]
fn refreshed_hold_summary_uses_the_first_surviving_event() {
    let edge = AT - stage::ROTATION_HORIZON_S;
    let summary = |clock: f64, middle: f64| {
        let mut a = acquisition_at(clock);
        a.rows.retain(|row| row.namespace != ROTATION);
        for (i, time) in [edge, middle, AT - 10.0].into_iter().enumerate() {
            a.rows
                .push(rotation_row(time, i as u64, "rotation-held", Some("p1")));
        }
        let snapshot = produce(&binding(), &a).unwrap();
        snapshot.require_complete().unwrap();
        snapshot.hold_identities().named.remove("p1").unwrap()
    };
    let earlier = edge + 1.0;
    let later = edge + 90.0;
    assert_eq!(summary(AT, earlier), summary(AT, later));
    assert_eq!(summary(AT, earlier).n, 3);
    for middle in [earlier, later] {
        let remaining = summary(AT + 1.0, middle);
        assert_eq!((remaining.n, remaining.first), (2, middle));
    }
}
