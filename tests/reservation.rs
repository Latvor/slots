use slots_allocator::native::{Expected, Guard, Record};
use slots_allocator::reservation::*;
use std::num::NonZeroU32;
use std::sync::{
    Barrier,
    atomic::{AtomicU32, Ordering},
};

#[test]
fn bounded_reserve_and_release_under_a_hundred_contenders() {
    let counter = AtomicU32::new(0);
    let start = Barrier::new(100);
    let reserved = Barrier::new(100);
    let one = NonZeroU32::MIN;
    std::thread::scope(|scope| {
        let threads: Vec<_> = (0..100)
            .map(|_| {
                scope.spawn(|| {
                    start.wait();
                    let add = counter.reserve(one, 37).unwrap();
                    reserved.wait();
                    let sub = counter.release(one, 0).unwrap();
                    (add, sub)
                })
            })
            .collect();
        let mut adds = Vec::new();
        let mut subs = Vec::new();
        for t in threads {
            let (add, sub) = t.join().unwrap();
            match add {
                Outcome::Applied { previous } => adds.push(previous),
                Outcome::Refused { observed } => assert_eq!(observed, 37),
            }
            match sub {
                Outcome::Applied { previous } => subs.push(previous),
                Outcome::Refused { observed } => assert_eq!(observed, 0),
            }
        }
        adds.sort_unstable();
        subs.sort_unstable();
        assert_eq!(adds, (0..37).collect::<Vec<_>>());
        assert_eq!(subs, (1..=37).collect::<Vec<_>>());
    });
    assert_eq!(counter.load(Ordering::Acquire), 0);
}

#[test]
fn both_backends_enforce_inclusive_post_update_limits() {
    let two = NonZeroU32::new(2).unwrap();
    let add = Operation::FetchAddIfLe {
        amount: two,
        ceiling: 9,
    };
    let sub = Operation::FetchSubIfGe {
        amount: two,
        floor: 5,
    };
    assert_eq!(add.name(), FETCH_ADD_IF_LE);
    assert_eq!(sub.name(), FETCH_SUB_IF_GE);
    assert_eq!(
        add.atomic_body(),
        r#"{"op":"fetch_add","amount":2,"max_cap":9,"ack":"Flush"}"#
    );
    assert_eq!(
        sub.atomic_body(),
        r#"{"op":"fetch_sub","amount":2,"min_floor":5,"ack":"Flush"}"#
    );
    let extra = Guard {
        namespace: "input".into(),
        key: "fence".into(),
        expected: Expected::Version(15),
    };
    for (op, old, expected) in [
        (add, 7, Some(9)),
        (add, 8, None),
        (sub, 7, Some(5)),
        (sub, 6, None),
        (add, u32::MAX, None),
        (sub, 0, None),
    ] {
        let counter = AtomicU32::new(old);
        let outcome = counter.apply(op).unwrap();
        let row = Record::new("caps", "active", old.to_string(), 83);
        match (op.plan("caps", "active", Some(&row)).unwrap(), expected) {
            (Decision::Apply(plan), Some(v)) => {
                assert_eq!(plan.previous, old);
                assert_eq!(outcome, Outcome::Applied { previous: old });
                assert_eq!(counter.load(Ordering::Relaxed), v);
                let body = plan.transaction(std::slice::from_ref(&extra));
                assert!(body.contains(r#""Version":83"#) && body.contains(r#""Version":15"#));
                assert!(body.contains(&format!(
                    r#""Put":{{"value":[{}]}}"#,
                    v.to_string().as_bytes()[0]
                )));
            }
            (Decision::Refused { observed }, None) => {
                assert_eq!(observed, old);
                assert_eq!(outcome, Outcome::Refused { observed: old });
                assert_eq!(counter.load(Ordering::Relaxed), old);
            }
            _ => panic!("inconsistent bound"),
        }
    }
    let Decision::Apply(p) = add.plan("caps", "active", None).unwrap() else {
        panic!()
    };
    assert!(p.transaction(&[]).contains(r#""expected":"Absent""#));
    for row in [
        Record::new("caps", "other", "1", 4),
        Record::new("other", "active", "1", 4),
        Record::new("caps", "active", "1", 0),
        Record::new("caps", "active", "-1", 4),
    ] {
        assert!(add.plan("caps", "active", Some(&row)).is_err());
    }
}
