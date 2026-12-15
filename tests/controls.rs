use slots_allocator::*;
use std::collections::{BTreeMap, BTreeSet};

fn p(values: &[(&str, f64)]) -> Parts {
    values.iter().map(|(k, v)| (k.to_string(), *v)).collect()
}
fn m(values: &[(&str, u64)]) -> Minimums {
    values.iter().map(|(k, v)| (k.to_string(), *v)).collect()
}
fn at(a: &Allocation, key: &str) -> u64 {
    a.slots
        .as_ref()
        .unwrap()
        .iter()
        .find(|(k, _)| k == key)
        .unwrap()
        .1
}
fn total(a: &Allocation) -> u64 {
    a.slots.as_ref().unwrap().iter().map(|(_, v)| v).sum()
}
fn allocate(engine: Allocator, parts: &[(String, f64)], credit: &[(String, f64)]) -> Allocation {
    engine.whole_slots(Some(parts), credit, &[], &[]).unwrap()
}

// Test-only model of the identified incumbent equations. It is not an execution
// of Python, a second production allocator, or universal cross-language parity.
fn incumbent(
    parts: &[(String, f64)],
    credit: &[(String, f64)],
    mins: &[(String, u64)],
    order: &[String],
) -> Allocation {
    let budget = parts.iter().map(|(_, n)| n).sum::<f64>().round_ties_even() as u64;
    let mut slots: Vec<u64> = vec![0; parts.len()];
    let find = |key: &str| parts.iter().position(|(k, _)| k == key);
    let active: BTreeMap<_, _> = mins
        .iter()
        .filter(|(k, v)| *v > 0 && find(k).is_some())
        .cloned()
        .collect();
    if active.is_empty() {
        for (i, (_, n)) in parts.iter().enumerate() {
            slots[i] = n.floor() as u64;
        }
    } else {
        for key in order
            .iter()
            .filter(|k| active.contains_key(*k))
            .chain(active.keys().filter(|k| !order.contains(k)))
        {
            slots[find(key).unwrap()] = active[key].min(budget - slots.iter().sum::<u64>());
        }
        let mut indices: Vec<_> = (0..parts.len()).collect();
        indices.sort_by(|a, b| parts[*b].1.total_cmp(&parts[*a].1));
        for i in indices {
            let remaining = budget - slots.iter().sum::<u64>();
            let needed = (parts[i].1.floor() as u64).saturating_sub(slots[i]);
            slots[i] += needed.min(remaining);
        }
    }
    let old = |key: &str| {
        credit
            .iter()
            .find(|(k, _)| k == key)
            .map_or(0.0, |(_, v)| *v)
    };
    let mut rank: Vec<_> = (0..parts.len()).collect();
    rank.sort_by(|a, b| {
        let score = |i: usize| parts[i].1 - slots[i] as f64 + old(&parts[i].0);
        score(*b)
            .total_cmp(&score(*a))
            .then_with(|| parts[*a].0.cmp(&parts[*b].0))
    });
    let spare = budget - slots.iter().sum::<u64>();
    for i in rank.into_iter().take(spare as usize) {
        slots[i] += 1;
    }
    Allocation {
        credit: parts
            .iter()
            .enumerate()
            .map(|(i, (k, part))| {
                (
                    k.clone(),
                    ((old(k) + part - slots[i] as f64).clamp(-2.0, 2.0) * 1000.0).round_ties_even()
                        / 1000.0,
                )
            })
            .collect(),
        slots: Some(
            parts
                .iter()
                .enumerate()
                .map(|(i, (k, _))| (k.clone(), slots[i]))
                .collect(),
        ),
    }
}

#[test]
fn reached_infinite_incumbent_cycle_and_candidate_service() {
    let parts = p(&[("a", 4.7), ("b", 3.7), ("c", 0.2), ("m", 0.1)]);
    let mins = m(&[("m", 1)]);
    let order = vec!["m".to_string()];
    let engine = Allocator::new(10).unwrap();
    let (mut old, mut next) = (vec![], vec![]);
    let (mut candidate_c, mut longest_gap, mut gap) = (0, 0, 0);
    for pass in 1..=1000 {
        let bad = incumbent(&parts, &old, &mins, &order);
        assert_eq!(at(&bad, "c"), 0);
        if pass == 10 || pass == 12 {
            assert_eq!(
                bad.credit[..3].to_vec(),
                p(&[("a", 2.0), ("b", 1.7), ("c", 2.0)])
            );
        }
        if pass == 11 {
            assert_eq!(
                bad.credit[..3].to_vec(),
                p(&[("a", 1.7), ("b", 2.0), ("c", 2.0)])
            );
        }
        old = bad.credit;
        let good = engine
            .whole_slots(Some(&parts), &next, &mins, &order)
            .unwrap();
        assert_eq!(total(&good), 9);
        assert_eq!(at(&good, "m"), 1);
        assert!(at(&good, "a") >= 4 && at(&good, "b") >= 3);
        if at(&good, "c") != 0 {
            candidate_c += 1;
            gap = 0;
        } else {
            gap += 1;
            longest_gap = longest_gap.max(gap);
        }
        next = good.credit;
    }
    assert!(
        candidate_c > 0,
        "candidate must discriminate the reached harm"
    );
    println!(
        "authored 8.7 control: incumbent c=0/1000; candidate c={candidate_c}/1000; observed longest c gap={longest_gap}"
    );
}

#[test]
fn retained_initial_whole_minimum_order_and_credit_inputs() {
    let e = Allocator::new(10).unwrap();
    let a = allocate(e, &p(&[("x", 2.4), ("y", 0.6)]), &[]);
    assert_eq!(a.slots, Some(m(&[("x", 2), ("y", 1)])));
    let parts = p(&[("lead", 1.51), ("83", 1.13), ("89", 0.56)]);
    let credit = p(&[("lead", 0.4), ("83", 0.5), ("89", -1.0)]);
    assert_eq!(
        allocate(e, &parts, &credit).slots,
        Some(m(&[("lead", 2), ("83", 1), ("89", 0)]))
    );
    let a = e
        .whole_slots(
            Some(&parts),
            &credit,
            &m(&[("lead", 1), ("89", 1)]),
            &["lead".into(), "89".into()],
        )
        .unwrap();
    assert_eq!(a.slots, Some(m(&[("lead", 1), ("83", 1), ("89", 1)])));
    let a = e
        .whole_slots(
            Some(&p(&[("lead", 0.5), ("83", 0.4), ("89", 0.2)])),
            &[],
            &m(&[("lead", 1), ("89", 1)]),
            &["lead".into(), "89".into()],
        )
        .unwrap();
    assert_eq!(a.slots, Some(m(&[("lead", 1), ("83", 0), ("89", 0)])));
    let a = e
        .whole_slots(
            Some(&p(&[("lead", 3.2), ("83", 2.4), ("89", 0.4)])),
            &[],
            &m(&[("lead", 1), ("89", 1)]),
            &["lead".into(), "89".into()],
        )
        .unwrap();
    assert_eq!(a.slots, Some(m(&[("lead", 3), ("83", 2), ("89", 1)])));
    assert_eq!(
        e.whole_slots(None, &credit, &[], &[]).unwrap(),
        Allocation {
            slots: None,
            credit: vec![]
        }
    );
}

#[test]
fn ordered_whole_ties_and_ties_to_even_total() {
    let e = Allocator::new(1).unwrap();
    let a = e
        .whole_slots(
            Some(&p(&[("y", 2.0), ("x", 2.0), ("m", 0.0)])),
            &[],
            &m(&[("m", 1)]),
            &[],
        )
        .unwrap();
    assert_eq!(a.slots, Some(m(&[("y", 2), ("x", 1), ("m", 1)])));
    assert_eq!(total(&allocate(e, &p(&[("x", 2.5)]), &[])), 2);
    assert_eq!(total(&allocate(e, &p(&[("x", 3.5)]), &[])), 4);
    let decimals: Parts = (0..25).map(|i| (format!("p{i:02}"), 0.1)).collect();
    assert_eq!(total(&allocate(e, &decimals, &[])), 2);
}

#[test]
fn renamed_and_permuted_distinct_keys_preserve_whole_slot_passes() {
    let engine = Allocator::new(2).unwrap();
    let vectors = [
        ([3, 1, 0], [-1025.0, 1025.0, 1025.0]),
        ([3, 1, 0], [-1026.0, 1026.0, 1026.0]),
        ([2, 2, 0], [1025.0, -1025.0, 1027.0]),
    ];
    for keys in [["n4", "s8", "w3"], ["z5", "m2", "f6"]] {
        for order in [
            [0, 1, 2],
            [0, 2, 1],
            [1, 0, 2],
            [1, 2, 0],
            [2, 0, 1],
            [2, 1, 0],
        ] {
            let parts = p(&order.map(|i| (keys[i], [2.75, 1.5, 0.25][i])));
            let minimums = m(&[(keys[0], 1), (keys[1], 1)]);
            let priority = order.map(|i| keys[i].to_string());
            let mut credit = Credits::new();
            for (slots, next_credit) in vectors {
                let preview = engine
                    .whole_slots(Some(&parts), &credit, &minimums, &priority)
                    .unwrap();
                let committed = engine
                    .whole_slots(Some(&parts), &credit, &minimums, &priority)
                    .unwrap();
                assert_eq!(preview, committed);
                assert_eq!(
                    committed.slots,
                    Some(m(&order.map(|i| (keys[i], slots[i]))))
                );
                assert_eq!(
                    committed.credit,
                    p(&order.map(|i| (keys[i], next_credit[i])))
                );
                credit = committed.credit;
                credit.reverse();
            }
        }
    }
}

#[test]
fn tied_spare_follows_lexical_key_after_renaming() {
    let engine = Allocator::new(2).unwrap();
    for (keys, winner) in [(["n4", "s8"], "n4"), (["z5", "m2"], "m2")] {
        let mut parts = p(&keys.map(|key| (key, 0.5)));
        for _ in 0..2 {
            let waiting = p(&keys.map(|key| (key, 1025.0)));
            for credit in [&[][..], &waiting[..]] {
                let found = allocate(engine, &parts, credit);
                assert_eq!(at(&found, winner), 1);
                assert_eq!(total(&found), 1);
            }
            parts.reverse();
        }
    }
}

#[test]
fn tenure_discriminates_incumbent_one_pass_flip() {
    let parts = p(&[("a", 1.51), ("b", 0.49)]);
    let old1 = incumbent(&parts, &[], &[], &[]);
    let old2 = incumbent(&parts, &old1.credit, &[], &[]);
    assert_eq!((at(&old1, "a"), at(&old2, "a")), (2, 1));
    let e = Allocator::new(10).unwrap();
    let mut credit = vec![];
    for _ in 0..10 {
        let a = allocate(e, &parts, &credit);
        assert_eq!(at(&a, "a"), 2);
        credit = a.credit;
    }
    let a = allocate(e, &parts, &credit);
    assert_eq!((at(&a, "a"), at(&a, "b")), (1, 1));
}

#[test]
fn retained_short_rotation_input_requires_an_explicit_tenure_disposition() {
    let parts = p(&[
        ("lead", 0.73),
        ("a", 0.37),
        ("b", 0.37),
        ("c", 0.37),
        ("d", 0.37),
    ]);
    let run = |tenure| {
        let e = Allocator::new(tenure).unwrap();
        let mut a = allocate(e, &parts, &[]);
        let mut seen = BTreeSet::new();
        for _ in 0..10 {
            a = allocate(e, &parts, &a.credit);
            assert_eq!(total(&a), 2);
            for (key, slots) in a.slots.as_ref().unwrap() {
                if *slots > 0 {
                    seen.insert(key.clone());
                }
            }
        }
        seen
    };
    assert_eq!(run(1).len(), 5);
    assert!(
        run(10).len() < 5,
        "ten-pass tenure cannot retain the old short rotation assertion"
    );
}

#[test]
fn small_positive_part_served_and_weighted_frequency_observed() {
    let e = Allocator::new(2).unwrap();
    let parts = p(&[("a", 0.49), ("b", 0.49), ("tiny", 0.001)]);
    let (mut credit, mut counts) = (vec![], [0_u32; 3]);
    for _ in 0..5000 {
        let a = allocate(e, &parts, &credit);
        assert_eq!(total(&a), 1);
        for (i, (_, n)) in a.slots.as_ref().unwrap().iter().enumerate() {
            counts[i] += *n as u32;
        }
        credit = a.credit;
    }
    assert!(counts[2] > 0 && counts[0] > counts[2] && counts[1] > counts[2]);
    println!("small-positive authored control, 5000 passes, tenure2: {counts:?}");
}

#[test]
fn preview_repetition_numeric_roundtrip_and_rollback() {
    let e = Allocator::new(3).unwrap();
    let parts = p(&[("a", 0.7), ("b", 0.3)]);
    let committed = allocate(e, &parts, &[]).credit;
    let preserved = committed.clone();
    let a = allocate(e, &parts, &committed);
    let b = allocate(e, &parts, &committed);
    assert_eq!(a, b);
    assert_eq!(committed, preserved);
    let numbers: Credits = committed
        .iter()
        .map(|(k, v)| (k.clone(), v.to_string().parse::<f64>().unwrap()))
        .collect();
    assert_eq!(allocate(e, &parts, &numbers), a);
    let rolled = incumbent(&parts, &committed, &[], &[]);
    assert_ne!(
        rolled.slots, a.slots,
        "an unchanged incumbent preview is not the candidate preview"
    );
    assert_eq!(total(&rolled), 1);
    assert!(rolled.credit.iter().all(|(_, v)| (-2.0..=2.0).contains(v)));
    let restarted = allocate(e, &parts, &rolled.credit);
    assert_eq!(
        restarted.slots,
        incumbent(&parts, &rolled.credit, &[], &[]).slots
    );
}

#[test]
fn funded_minimum_survives_repeated_priority_key() {
    let parts = p(&[("a", 0.0), ("b", 2.0)]);
    let mins = m(&[("a", 2)]);
    for tenure in [1, 10, u32::MAX] {
        let allocation = Allocator::new(tenure)
            .unwrap()
            .whole_slots(Some(&parts), &[], &mins, &["a".into(), "a".into()])
            .unwrap();
        println!("repeated priority, tenure={tenure}: {allocation:?}");
        assert_eq!(allocation.slots, Some(m(&[("a", 2), ("b", 0)])));
        assert_eq!(total(&allocation), 2);
    }
}

#[test]
fn repeated_priority_preserves_first_order_and_unlisted_minimums() {
    let e = Allocator::new(10).unwrap();
    let constrained = e
        .whole_slots(
            Some(&p(&[("a", 0.0), ("b", 0.0), ("c", 4.0)])),
            &[],
            &m(&[("a", 3), ("b", 3)]),
            &["b".into(), "b".into(), "a".into(), "b".into()],
        )
        .unwrap();
    assert_eq!(constrained.slots, Some(m(&[("a", 1), ("b", 3), ("c", 0)])));
    assert_eq!(total(&constrained), 4);

    let unlisted = e
        .whole_slots(
            Some(&p(&[("a", 0.0), ("b", 0.0), ("c", 5.0)])),
            &[],
            &m(&[("a", 2), ("b", 2), ("inactive", 1)]),
            &["b".into(), "unknown".into(), "b".into()],
        )
        .unwrap();
    assert_eq!(unlisted.slots, Some(m(&[("a", 2), ("b", 2), ("c", 1)])));
    assert_eq!(total(&unlisted), 5);
}

#[test]
fn capacity_and_mandatory_minimum_override_tenure_without_overallocation() {
    let e = Allocator::new(10).unwrap();
    let first = allocate(e, &p(&[("a", 1.51), ("b", 0.49)]), &[]);
    let reduced = allocate(e, &p(&[("a", 0.51), ("b", 0.49)]), &first.credit);
    assert_eq!(total(&reduced), 1);
    let zero = allocate(e, &p(&[("a", 0.1), ("b", 0.1)]), &reduced.credit);
    assert_eq!(total(&zero), 0);
    let mandatory = e
        .whole_slots(
            Some(&p(&[("a", 1.51), ("b", 0.49)])),
            &first.credit,
            &m(&[("b", 2)]),
            &[],
        )
        .unwrap();
    assert_eq!(mandatory.slots, Some(m(&[("a", 0), ("b", 2)])));
    let two = allocate(e, &p(&[("a", 0.8), ("b", 0.8), ("c", 0.4)]), &[]);
    let one = allocate(e, &p(&[("a", 0.4), ("b", 0.4), ("c", 0.2)]), &two.credit);
    assert_eq!(one.slots, Some(m(&[("a", 1), ("b", 0), ("c", 0)])));
}

#[test]
fn malformed_or_exhausted_state_refuses_without_clamp_or_mutation() {
    let e = Allocator::new(10).unwrap();
    assert!(matches!(Allocator::new(0), Err(Error::ZeroTenure)));
    let parts = p(&[("a", 0.9), ("b", 0.1)]);
    for value in [
        f64::NAN,
        f64::INFINITY,
        3.0,
        -1024.0,
        1024.5,
        9_007_199_254_740_992.0,
    ] {
        assert_eq!(
            e.whole_slots(Some(&parts), &p(&[("a", value)]), &[], &[]),
            Err(Error::InvalidCredit)
        );
    }
    assert_eq!(
        e.whole_slots(Some(&p(&[("a", -0.1)])), &[], &[], &[]),
        Err(Error::InvalidPart)
    );
    assert_eq!(
        e.whole_slots(Some(&p(&[("a", 0.1), ("a", 0.2)])), &[], &[], &[]),
        Err(Error::DuplicateKey)
    );
    let credit = p(&[("a", -1025.0), ("b", 9_007_199_254_740_991.0)]);
    let original = credit.clone();
    assert_eq!(
        e.whole_slots(Some(&parts), &credit, &[], &[]),
        Err(Error::UnrepresentableAge)
    );
    assert_eq!(credit, original);
}

#[test]
fn stopped_unknown_absent_and_parent_chains_are_distinct() {
    let instances: Vec<String> = [
        "child",
        "unknown",
        "absent",
        "running",
        "listed",
        "cycle",
        "grandchild",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let parents: BTreeMap<String, Option<String>> = [
        ("child", "parent"),
        ("unknown", "parent"),
        ("absent", "parent"),
        ("running", "parent"),
        ("listed", "parent"),
        ("cycle", "other"),
        ("other", "cycle"),
        ("grandchild", "running"),
    ]
    .iter()
    .map(|(k, v)| (k.to_string(), Some(v.to_string())))
    .collect();
    let listed: BTreeSet<String> = ["parent", "listed"].iter().map(|s| s.to_string()).collect();
    let observations = BTreeMap::from([
        ("child".into(), StopObservation::ConfirmedStopped),
        ("unknown".into(), StopObservation::Unknown),
        ("absent".into(), StopObservation::Absent),
        ("running".into(), StopObservation::ConfirmedNotStopped),
        ("parent".into(), StopObservation::ConfirmedStopped),
    ]);
    let out = slot_holders(&instances, &parents, &listed, &observations);
    assert!(
        !out.contains_key("child") && !out.contains_key("listed") && !out.contains_key("cycle")
    );
    for key in ["unknown", "absent", "running", "grandchild"] {
        assert_eq!(out.get(key).map(String::as_str), Some("parent"));
    }
    let running = ["running".to_owned()];
    for roots in [BTreeMap::new(), BTreeMap::from([("running".into(), None)])] {
        assert!(slot_holders(&running, &roots, &listed, &observations).is_empty());
    }
    let empty = slot_holders(&["child".into()], &parents, &listed, &BTreeMap::new());
    assert_eq!(empty.get("child").map(String::as_str), Some("parent"));
}

#[test]
fn negative_zero_parts_and_credits_preserve_lexical_tie_breaking() {
    let e = Allocator::new(3).unwrap();
    // One spare, with equal scores. Vary sign and input position independently.
    for z in [0.0, -0.0] {
        for reversed in [false, true] {
            let mut parts = p(&[("a", z), ("b", 0.0), ("c", 0.5), ("d", 0.5)]);
            let mut credits = p(&[("a", z), ("b", 0.0), ("c", -0.5), ("d", -0.5)]);
            if reversed {
                parts.swap(0, 1);
                credits.swap(0, 1);
            }
            let result = allocate(e, &parts, &credits);
            assert_eq!(total(&result), 1);
            assert_eq!(at(&result, "a"), 1, "zero={z:?}, reversed={reversed}");
        }
    }
    // Retain the integer cases with no spare.
    let pos = e
        .whole_slots(
            Some(&p(&[("a", 0.0), ("b", 0.0), ("c", 1.0)])),
            &p(&[("a", 0.0), ("b", 0.0), ("c", -1.0)]),
            &[],
            &[],
        )
        .unwrap();
    let neg = e
        .whole_slots(
            Some(&p(&[("a", -0.0), ("b", 0.0), ("c", 1.0)])),
            &p(&[("a", -0.0), ("b", 0.0), ("c", -1.0)]),
            &[],
            &[],
        )
        .unwrap();
    assert_eq!(neg, pos);

    // Zero weights with an explicit minimum.
    let pos_min = e
        .whole_slots(
            Some(&p(&[("a", 0.0), ("b", 0.0), ("c", 2.0)])),
            &[],
            &m(&[("c", 1)]),
            &[],
        )
        .unwrap();
    let neg_min = e
        .whole_slots(
            Some(&p(&[("a", -0.0), ("b", 0.0), ("c", 2.0)])),
            &[],
            &m(&[("c", 1)]),
            &[],
        )
        .unwrap();
    assert_eq!(neg_min, pos_min);
    assert_eq!(
        e.whole_slots(Some(&p(&[("a", -0.0), ("b", 0.0)])), &[], &[], &[])
            .unwrap(),
        e.whole_slots(Some(&p(&[("a", 0.0), ("b", 0.0)])), &[], &[], &[])
            .unwrap()
    );
}

#[test]
fn large_bucket_passes_conserve_budget_and_minima() {
    let e = Allocator::new(5).unwrap();
    let n = 10_000usize;
    let parts: Parts = (0..n).map(|i| (format!("k{i:05}"), 0.25)).collect();
    let mins: Minimums = (0..1_000).map(|i| (format!("k{:05}", i * 10), 1)).collect();
    let order: Vec<String> = (0..500).map(|i| format!("k{:05}", i * 20)).collect();
    let first = e.whole_slots(Some(&parts), &[], &mins, &order).unwrap();
    assert_eq!(total(&first), (n as u64) / 4);
    let second = e
        .whole_slots(Some(&parts), &first.credit, &mins, &order)
        .unwrap();
    assert_eq!(total(&second), (n as u64) / 4);
    let slots: BTreeMap<_, _> = second.slots.unwrap().into_iter().collect();
    for (key, minimum) in mins {
        assert_eq!(slots.get(&key), Some(&minimum), "{key}");
    }
}
