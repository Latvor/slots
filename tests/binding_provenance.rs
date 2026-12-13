//! Two-binding provenance controls for `grants::account` -> `grants::plan`
//! (including digest-matched `Current`) and `native::caller_snapshot` -> `native::plan`.
use slots_allocator::grants::{self, Contract, GrantAcquisition, GrantBinding, GrantError, GrantTransition};
use slots_allocator::native::{
    self, Acquisition, Binding, CallerAcquisition, PublishError, QUOTA_STATE_COVERAGE_KEY,
    QUOTA_STATE_SOURCE, Record,
};
use slots_allocator::stage::{Pool, Source};

const AT: f64 = 1_796_160_000.0;
const RECEIPTS: &str = "fixture-slot-receipts";
const OWNER: &str = "fixture-slot-owner";

fn contract() -> Contract {
    Contract {
        capacity_key: "meta/ranked-capacity".into(),
        capacity_schema: "scheduler.capacity-cut.v1".into(),
        ticket_prefix: "ticket/".into(),
        launch_prefix: "launch/".into(),
        custody_prefix: "task-grant/".into(),
        custody_schema: "scheduler.task-grant-custody.v1".into(),
        agent_resource: "agent".into(),
        running_state: "running".into(),
        terminal_states: ["done", "failed", "cancelled"]
            .into_iter()
            .map(String::from)
            .collect(),
    }
}

fn capacity_record(ns: &str, version: u64) -> Record {
    let agent_units = 4 * grants::UNIT;
    let cpu_units = 8 * grants::UNIT;
    Record::new(
        ns,
        "meta/ranked-capacity",
        format!(
            r#"{{"schema":"scheduler.capacity-cut.v1","generation":1,"installed":{{"agent":{agent_units},"cpu":{cpu_units}}},"external":{{"agent":0,"cpu":0}}}}"#
        ),
        version,
    )
}

#[test]
fn grants_plan_refuses_mixed_binding_across_initial_advance_and_current() {
    let binding_a = GrantBinding::new("sched-a", RECEIPTS, OWNER, contract()).unwrap();
    let binding_b = GrantBinding::new("sched-b", RECEIPTS, OWNER, contract()).unwrap();

    let acq_a = GrantAcquisition {
        at: AT,
        read_seq: 10,
        capacity: Some(capacity_record("sched-a", 1)),
        rows: Vec::new(),
    };
    let snap_a = grants::account(&binding_a, &acq_a).unwrap();
    assert_eq!(snap_a.binding(), &binding_a);

    // Positive control: planning under the exact binding that accounted the snapshot succeeds.
    let initial = grants::plan(&binding_a, &snap_a, None).unwrap();
    assert_eq!(initial.transition, GrantTransition::Initial);
    assert!(initial.guards.iter().any(|g| g.namespace == "sched-a"));

    let resident = Record::new(
        RECEIPTS,
        grants::GRANTS_RECEIPT_KEY,
        initial.puts[0].value.clone(),
        2,
    );
    let current = grants::plan(&binding_a, &snap_a, Some(&resident)).unwrap();
    assert_eq!(
        current.transition,
        GrantTransition::Current { version: 2 }
    );

    // Negative control (Initial): mixing source namespace B with snapshot from A refuses fail-closed.
    assert!(matches!(
        grants::plan(&binding_b, &snap_a, None),
        Err(GrantError::InvalidBinding(_))
    ));

    // Negative control (Current fast-path): even when resident receipt matches the exact accounting
    // digest, receipt namespace, and owner, passing binding B must refuse instead of returning Current.
    assert!(matches!(
        grants::plan(&binding_b, &snap_a, Some(&resident)),
        Err(GrantError::InvalidBinding(_))
    ));

    // Negative control (Advance): later snapshot from A still refuses under binding B.
    let acq_a2 = GrantAcquisition {
        at: AT + 10.0,
        read_seq: 11,
        capacity: Some(capacity_record("sched-a", 3)),
        rows: Vec::new(),
    };
    let snap_a2 = grants::account(&binding_a, &acq_a2).unwrap();
    assert!(matches!(
        grants::plan(&binding_b, &snap_a2, Some(&resident)),
        Err(GrantError::InvalidBinding(_))
    ));

    // Negative control (contract change with same namespaces): also refused.
    let mut alt_contract = contract();
    alt_contract.capacity_key = "meta/other-capacity".into();
    let binding_alt = GrantBinding::new("sched-a", RECEIPTS, OWNER, alt_contract).unwrap();
    assert!(matches!(
        grants::plan(&binding_alt, &snap_a, None),
        Err(GrantError::InvalidBinding(_))
    ));
}

fn coverage_record(ns: &str, source: Source, version: u64) -> Record {
    let since = AT - source.horizon() - 5.0;
    let until = AT - 2.0;
    let val = format!(
        r#"{{"complete":true,"protocol":"native-source-window/v1","rows":0,"since":{since},"source":"{}","until":{until}}}"#,
        source.name()
    );
    Record::new(ns, &Binding::coverage_key(source), val, version)
}

#[test]
fn native_plan_refuses_caller_snapshot_bound_under_different_binding() {
    let binding_a = Binding::new("quota-a", "rot-a", "dem-a", "stage-a", OWNER).unwrap();
    let binding_b = Binding::new("quota-b", "rot-a", "dem-a", "stage-a", OWNER).unwrap();

    let covered = vec![
        coverage_record("quota-a", Source::Quota, 101),
        coverage_record("rot-a", Source::Rotation, 102),
        coverage_record("dem-a", Source::Demand, 103),
    ];
    let stage_acq = Acquisition {
        at: AT,
        before: covered.clone(),
        rows: Vec::new(),
        after: covered,
        pools: vec![Pool {
            name: "pool-a".into(),
            profiles: vec!["p1".into()],
            capacity: Some(4.0),
            usage: Some(1.0),
        }],
    };
    let stage = native::produce(&binding_a, &stage_acq).unwrap();

    let qs_cov = Record::new(
        "quota-a",
        QUOTA_STATE_COVERAGE_KEY,
        format!(
            r#"{{"complete":true,"protocol":"native-source-window/v1","rows":1,"since":{},"source":"{QUOTA_STATE_SOURCE}","until":{}}}"#,
            AT - 60.0,
            AT - 1.0
        ),
        201,
    );
    let qs_row = Record::new(
        "quota-a",
        "state/p1",
        r#"{"open":true,"profile":"p1"}"#,
        202,
    );
    let caller_acq = CallerAcquisition {
        at: AT,
        before: Some(qs_cov.clone()),
        rows: vec![qs_row],
        after: Some(qs_cov),
    };
    let caller = native::caller_snapshot(&binding_a, &caller_acq).unwrap();
    assert_eq!(caller.binding(), &binding_a);

    // Positive control: matching binding plans cleanly.
    assert!(native::plan(&binding_a, &stage, &caller, None).is_ok());

    // Negative control: mismatched quota namespace binding fails closed with BindingMismatch.
    assert_eq!(
        native::plan(&binding_b, &stage, &caller, None).unwrap_err(),
        PublishError::BindingMismatch
    );
}
