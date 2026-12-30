// Controls for submit-and-sleep agent-slot release against retained compute
// grants. A small in-memory scheduler model writes ticket, launch and custody
// rows in the scheduler's wire shape (the schema strings below are fixture
// configuration, not library constants), a compare-and-swap bus assigns
// versions, and every pass accounts, plans, commits and confirms the slot
// receipt exactly as a host would. Requester crashes are modelled at every
// point of the handoff: the requester stops calling, and loss recovery or
// settlement is all that can move its share.
use slots_allocator::grants::*;
use slots_allocator::native::{Expected, Guard, Put, Record};
use std::collections::BTreeMap;

const SCHED: &str = "fixture-scheduler";
const RECEIPTS: &str = "fixture-slot-receipts";
const OWNER: &str = "fixture-slot-owner";
const U: u64 = UNIT;
const AT: f64 = 1_796_160_000.0;
const EVIDENCE: &str = "5d41402abc4b2a76b9719d911017c592aaf4c4b7a5a3f1d2c9e8b7a6f5e4d3c2";
const TERMINAL: [&str; 9] = [
    "done",
    "failed",
    "cancelled",
    "expired",
    "reaped",
    "abandoned",
    "dead",
    "stopped",
    "timeout",
];

fn contract() -> Contract {
    Contract {
        capacity_key: "meta/ranked-capacity".into(),
        capacity_schema: "lineup.capacity-cut.v1".into(),
        ticket_prefix: "ticket/".into(),
        launch_prefix: "launch/".into(),
        custody_prefix: "grant-row/".into(),
        custody_schema: "example.grant-custody.v1".into(),
        agent_resource: "agent".into(),
        running_state: "running".into(),
        terminal_states: TERMINAL.iter().map(|s| s.to_string()).collect(),
    }
}

fn binding() -> GrantBinding {
    GrantBinding::new(SCHED, RECEIPTS, OWNER, contract()).unwrap()
}

// ------------------------------------------------------------------- bus

#[derive(Default)]
struct Bus {
    seq: u64,
    kv: BTreeMap<(String, String), (Vec<u8>, u64)>,
}

impl Bus {
    fn put(&mut self, ns: &str, key: &str, value: impl Into<Vec<u8>>) {
        self.seq += 1;
        self.kv
            .insert((ns.into(), key.into()), (value.into(), self.seq));
    }

    fn get(&self, ns: &str, key: &str) -> Option<Record> {
        self.kv
            .get(&(ns.into(), key.into()))
            .map(|(v, ver)| Record::new(ns, key, v.clone(), *ver))
    }

    fn scan(&self, ns: &str) -> Vec<Record> {
        self.kv
            .iter()
            .filter(|((n, _), _)| n == ns)
            .map(|((n, k), (v, ver))| Record::new(n, k, v.clone(), *ver))
            .collect()
    }

    /// Guarded commit: every guard must hold, then all puts land together.
    fn commit(&mut self, guards: &[Guard], puts: &[Put]) -> Result<Vec<u64>, &'static str> {
        for g in guards {
            let found = self.get(&g.namespace, &g.key).map(|r| r.version);
            let ok = match g.expected {
                Expected::Absent => found.is_none(),
                Expected::Version(v) => found == Some(v),
            };
            if !ok {
                return Err("guard conflict");
            }
        }
        Ok(puts
            .iter()
            .map(|p| {
                self.put(&p.namespace, &p.key, p.value.clone());
                self.seq
            })
            .collect())
    }
}

// --------------------------------------------------------- scheduler model

#[derive(Clone, Debug, PartialEq)]
struct Req {
    holder: &'static str,
    pid: u64,
    ctime: u64,
}

const AGENT_A: Req = Req {
    holder: "agent-a",
    pid: 4100,
    ctime: 1_796_159_000,
};
const AGENT_B: Req = Req {
    holder: "agent-b",
    pid: 4200,
    ctime: 1_796_159_100,
};

#[derive(Clone)]
struct Ticket {
    state: &'static str,
    uses: Vec<(&'static str, f64)>,
    opt: Option<Req>,
    release: Option<(u64, u64)>,
    browser_checkpoint: Option<u64>,
}

#[derive(Clone)]
struct Custody {
    requester: Req,
    handoff: (u64, u64, u64),
    releases: BTreeMap<u64, (u64, u64, Option<&'static str>)>,
}

#[derive(Debug, PartialEq)]
enum Outcome {
    Released,
    AlreadyReleased,
    SettledWithJob,
    RetainedUntilSettlement,
    NoHandoff,
}

#[derive(Default)]
struct Model {
    bus: Bus,
    tickets: BTreeMap<u64, Ticket>,
    launches: BTreeMap<u64, (&'static str, Option<u64>, Option<u64>)>,
    custody: BTreeMap<u64, Custody>,
}

fn vector_json(v: &[(&str, u64)]) -> String {
    let body: Vec<String> = v.iter().map(|(k, n)| format!("\"{k}\":{n}")).collect();
    format!("{{{}}}", body.join(","))
}

fn requester_json(r: &Req) -> String {
    format!(
        r#"{{"holder":"{}","pid":{},"ctime":{}}}"#,
        r.holder, r.pid, r.ctime
    )
}

fn agent_share(uses: &[(&str, f64)]) -> Vec<(&'static str, u64)> {
    let agent = uses.iter().find(|(k, _)| *k == "agent").unwrap().1;
    vec![("agent", (agent * U as f64) as u64)]
}

fn units(uses: &[(&str, f64)]) -> Vec<(String, u64)> {
    let mut v: Vec<(String, u64)> = uses
        .iter()
        .map(|(k, a)| (k.to_string(), (a * U as f64) as u64))
        .collect();
    v.sort();
    v
}

impl Model {
    fn new(agents: u64) -> Self {
        let mut m = Self::default();
        m.set_capacity(1, agents);
        m
    }

    fn set_capacity(&mut self, generation: u64, agents: u64) {
        let value = format!(
            r#"{{"schema":"lineup.capacity-cut.v1","generation":{generation},"valid_until":1796170000,"installed":{{"agent":{},"chrome:agent":{U},"cpu":{},"mem":{}}},"external":{{"agent":0,"chrome:agent":0,"cpu":0,"mem":0}},"ram_budget":32768,"reserve_after":30}}"#,
            agents * U,
            12 * U,
            32 * U
        );
        self.bus.put(SCHED, "meta/ranked-capacity", value);
    }

    fn write_ticket(&mut self, id: u64) {
        let t = &self.tickets[&id];
        let uses: Vec<String> = t.uses.iter().map(|(k, a)| format!("\"{k}\":{a}")).collect();
        let mut value = format!(
            r#"{{"id":{id},"label":"fixture build","priority":0,"enqueued_at":{AT},"plan_reservation_id":null,"state":"{}","uses":{{{}}}"#,
            t.state,
            uses.join(",")
        );
        if let Some(r) = &t.opt {
            value += &format!(
                r#","requester_share":{{"requester":{},"share":{}}}"#,
                requester_json(r),
                vector_json(&agent_share(&t.uses))
            );
        }
        if let Some(g) = t.browser_checkpoint {
            value += &format!(r#","browser_checkpoint_generation":{g}"#);
        }
        if let Some((g, f)) = t.release {
            value += &format!(
                r#","requester_release":{{"grant_generation":{g},"fence_ctime":{f},"released":{}}}"#,
                vector_json(&agent_share(&t.uses))
            );
        }
        value.push('}');
        self.bus.put(SCHED, &format!("ticket/{id}"), value);
    }

    fn write_launch(&mut self, id: u64) {
        let (state, g, f) = self.launches[&id];
        let opt = |v: Option<u64>| v.map_or("null".to_string(), |n| n.to_string());
        let value = format!(
            r#"{{"ticket_id":{id},"state":"{state}","lease_generation":{},"fence_ctime":{}}}"#,
            opt(g),
            opt(f)
        );
        self.bus.put(SCHED, &format!("launch/{id}"), value);
    }

    fn write_custody(&mut self, id: u64) {
        let c = &self.custody[&id];
        let t = &self.tickets[&id];
        let share = vector_json(&agent_share(&t.uses));
        let original: Vec<String> = units(&t.uses)
            .iter()
            .map(|(k, n)| format!("\"{k}\":{n}"))
            .collect();
        let releases: Vec<String> = c
            .releases
            .iter()
            .map(|(g, (f, at, evidence))| {
                let (cause, ev) = match evidence {
                    None => ("requester", "null".to_string()),
                    Some(d) => ("requester-loss", format!("\"{d}\"")),
                };
                format!(
                    r#""{g}":{{"grant_generation":{g},"fence_ctime":{f},"released":{share},"cause":"{cause}","evidence_sha256":{ev},"released_at_s":{at}}}"#
                )
            })
            .collect();
        let (hg, hf, hat) = c.handoff;
        let value = format!(
            r#"{{"schema":"example.grant-custody.v1","ticket_id":{id},"requester":{},"original":{{{}}},"share":{share},"handoff":{{"grant_generation":{hg},"fence_ctime":{hf},"consumer":"continuation","consumer_ref":"resume/{id}","handed_off_at_s":{hat}}},"releases":{{{}}}}}"#,
            requester_json(&c.requester),
            original.join(","),
            releases.join(",")
        );
        self.bus.put(SCHED, &format!("grant-row/{id}"), value);
    }

    fn dispatch(&mut self, id: u64, opt: Option<Req>, uses: &[(&'static str, f64)]) {
        self.tickets.insert(
            id,
            Ticket {
                state: "waiting",
                uses: uses.to_vec(),
                opt,
                release: None,
                browser_checkpoint: None,
            },
        );
        self.launches.insert(id, ("not-started", None, None));
        self.write_ticket(id);
        self.write_launch(id);
    }

    /// A new grant charges the original vector again.
    fn grant(&mut self, id: u64, generation: u64, fence: u64) {
        let t = self.tickets.get_mut(&id).unwrap();
        if let Some(prior) = t.browser_checkpoint {
            assert!(generation > prior, "ranked browser grants must advance");
        }
        t.state = "running";
        t.release = None;
        self.launches
            .insert(id, ("running", Some(generation), Some(fence)));
        self.write_ticket(id);
        self.write_launch(id);
    }

    fn current(&self, id: u64) -> (u64, u64) {
        let (_, g, f) = self.launches[&id];
        (g.unwrap(), f.unwrap())
    }

    /// Written once per job; a repeat returns the recorded handoff.
    fn hand_off(&mut self, id: u64, at: u64) -> bool {
        if self.custody.contains_key(&id) {
            return false;
        }
        assert_eq!(self.tickets[&id].state, "running");
        let (g, f) = self.current(id);
        let requester = self.tickets[&id].opt.clone().unwrap();
        self.custody.insert(
            id,
            Custody {
                requester,
                handoff: (g, f, at),
                releases: BTreeMap::new(),
            },
        );
        self.write_custody(id);
        true
    }

    /// Requester release (`evidence` None) or loss recovery (`Some`).
    fn release(&mut self, id: u64, at: u64, evidence: Option<&'static str>) -> Outcome {
        let t = &self.tickets[&id];
        if TERMINAL.contains(&t.state) {
            return Outcome::SettledWithJob;
        }
        let Some(c) = self.custody.get(&id) else {
            return if evidence.is_some() {
                Outcome::RetainedUntilSettlement
            } else {
                Outcome::NoHandoff
            };
        };
        let (g, f) = self.current(id);
        if c.releases.contains_key(&g) {
            return Outcome::AlreadyReleased;
        }
        self.custody
            .get_mut(&id)
            .unwrap()
            .releases
            .insert(g, (f, at, evidence));
        self.tickets.get_mut(&id).unwrap().release = Some((g, f));
        self.write_ticket(id);
        self.write_custody(id);
        Outcome::Released
    }

    fn settle(&mut self, id: u64, state: &'static str) {
        self.tickets.get_mut(&id).unwrap().state = state;
        self.launches.get_mut(&id).unwrap().0 = state;
        self.write_ticket(id);
        self.write_launch(id);
    }

    fn acquire(&self, at: f64) -> GrantAcquisition {
        let all = self.bus.scan(SCHED);
        GrantAcquisition {
            at,
            read_seq: self.bus.seq,
            capacity: all
                .iter()
                .find(|r| r.key == "meta/ranked-capacity")
                .cloned(),
            rows: all
                .into_iter()
                .filter(|r| r.key != "meta/ranked-capacity")
                .collect(),
        }
    }

    fn snapshot(&self, at: f64) -> GrantSnapshot {
        let snap = account(&binding(), &self.acquire(at)).unwrap();
        check_invariants(&snap.accounting);
        assert_eq!(snap, account(&binding(), &self.acquire(at)).unwrap());
        snap
    }

    /// One host pass: account, plan, commit when needed, confirm.
    fn publish(&mut self, at: f64) -> (GrantTransition, GrantReceipt) {
        let snap = self.snapshot(at);
        let prior = self.bus.get(RECEIPTS, GRANTS_RECEIPT_KEY);
        let p = plan(&binding(), &snap, prior.as_ref()).unwrap();
        assert_eq!(p, plan(&binding(), &snap, prior.as_ref()).unwrap());
        let committed = if p.is_current() {
            assert!(p.transaction(None).is_none());
            Vec::new()
        } else {
            self.bus.commit(&p.guards, &p.puts).unwrap()
        };
        let readback = vec![self.bus.get(RECEIPTS, GRANTS_RECEIPT_KEY).unwrap()];
        let receipt = confirm(&p, &committed, &readback).unwrap();
        assert_eq!(
            GrantReceipt::parse(&readback[0].value).unwrap(),
            receipt,
            "resident receipt round-trips"
        );
        (p.transition, receipt)
    }
}

fn running(phase: Phase) -> bool {
    matches!(
        phase,
        Phase::Plain | Phase::Foreground | Phase::HandedOff | Phase::Released
    )
}

fn agent(v: &Vector) -> u64 {
    v.get("agent").copied().unwrap_or_default()
}

/// The accounting identities every snapshot must satisfy.
fn check_invariants(a: &Accounting) {
    let s = &a.agents;
    let run: Vec<&Job> = a.jobs.iter().filter(|j| running(j.phase)).collect();
    let original_agent: u64 = run.iter().map(|j| agent(&j.original)).sum();
    assert_eq!(
        (s.occupied_agent_slots + s.released) * U,
        original_agent,
        "every running agent unit is either occupied or released, once"
    );
    assert_eq!(
        s.free,
        s.configured as i64 - s.external as i64 - s.occupied_agent_slots as i64
    );
    let mut measured = a.external.clone();
    for j in &run {
        for (k, n) in &j.charged {
            *measured.entry(k.clone()).or_default() += n;
        }
    }
    measured.retain(|_, n| *n > 0);
    assert_eq!(measured, a.measured);
    let released: Vec<&&Job> = run.iter().filter(|j| j.phase == Phase::Released).collect();
    assert_eq!(a.retained_compute_grants, released.len() as u64);
    assert!(s.sleeping_handed_off_agents <= a.retained_compute_grants);
    for j in &a.jobs {
        match j.phase {
            Phase::Released => {
                let r = j.release.as_ref().unwrap();
                assert_eq!((Some(r.generation), Some(r.fence)), (j.generation, j.fence));
                assert_eq!(agent(&j.charged), 0, "a released share is not charged");
                assert!(!j.charged.is_empty(), "the payload keeps its compute grant");
                assert_eq!(agent(&j.released), agent(&j.original));
            }
            Phase::Plain | Phase::Foreground | Phase::HandedOff => {
                assert_eq!(j.charged, j.original);
                assert!(j.released.is_empty() && j.release.is_none());
            }
            Phase::Waiting | Phase::Settled => {
                assert!(j.charged.is_empty() && j.released.is_empty() && j.release.is_none());
            }
        }
        // Only a live grant bounds the distinct release generations.
        // A checkpoint resets the launch but preserves custody.
        if running(j.phase) && j.handoff.is_some() {
            assert!(j.releases <= j.generation.unwrap());
        }
        if j.handoff.is_none() {
            assert_eq!(j.releases, 0);
        }
    }
}

fn build_uses() -> [(&'static str, f64); 3] {
    [("agent", 1.0), ("cpu", 4.0), ("mem", 2.0)]
}

const BUILD: u64 = 7;
const SECOND: u64 = 8;

// --------------------------------------------------------------- lifecycle

#[test]
fn handoff_release_admits_second_agent_while_payload_keeps_compute() {
    let mut m = Model::new(1);
    m.dispatch(BUILD, Some(AGENT_A), &build_uses());
    m.grant(BUILD, 1, 11);
    let (t, r) = m.publish(AT);
    assert_eq!(t, GrantTransition::Initial);
    let a = &r.accounting;
    assert_eq!(a.job(BUILD).unwrap().phase, Phase::Foreground);
    assert_eq!(a.agents.occupied_agent_slots, 1);
    assert_eq!(a.agents.free, 0);
    assert_eq!(a.agents.sleeping_handed_off_agents, 0);
    assert_eq!(a.retained_compute_grants, 0);
    let compute_before = a.measured.clone();

    // The one agent unit is occupied: a second agent cannot be admitted.
    m.dispatch(SECOND, Some(AGENT_B), &[("agent", 1.0), ("mem", 1.0)]);
    assert_eq!(m.snapshot(AT + 1.0).accounting.agents.free, 0);

    assert!(m.hand_off(BUILD, 1_796_160_010));
    let (_, r) = m.publish(AT + 10.0);
    assert_eq!(r.accounting.job(BUILD).unwrap().phase, Phase::HandedOff);
    assert_eq!(r.accounting.agents.occupied_agent_slots, 1);
    assert_eq!(
        r.changes,
        vec![
            Change {
                job: BUILD,
                from: Some((Phase::Foreground, Some(1))),
                to: Some((Phase::HandedOff, Some(1))),
            },
            Change {
                job: SECOND,
                from: None,
                to: Some((Phase::Waiting, None)),
            },
        ]
    );

    assert_eq!(m.release(BUILD, 1_796_160_020, None), Outcome::Released);
    let (t, r) = m.publish(AT + 20.0);
    assert!(matches!(t, GrantTransition::Advance { .. }));
    let a = &r.accounting;
    let build = a.job(BUILD).unwrap();
    assert_eq!(build.phase, Phase::Released);
    assert_eq!(
        build.release,
        Some(Release {
            generation: 1,
            fence: 11,
            at_s: 1_796_160_020,
            cause: Cause::Requester,
        })
    );
    assert_eq!(build.handoff.as_ref().unwrap().at_s, 1_796_160_010);
    assert_eq!(a.agents.occupied_agent_slots, 0);
    assert_eq!(a.agents.released, 1);
    assert_eq!(a.agents.free, 1);
    assert_eq!(a.agents.sleeping_handed_off_agents, 1);
    assert_eq!(a.retained_compute_grants, 1);
    assert_eq!(
        a.retained_compute,
        Vector::from([("cpu".into(), 4 * U), ("mem".into(), 2 * U)])
    );
    // Release changes measured agent occupancy only, never compute.
    let mut expected = compute_before.clone();
    expected.remove("agent");
    assert_eq!(a.measured, expected);
    assert_eq!(a.original_demand.get("agent"), Some(&U));
    assert_eq!(
        r.changes,
        vec![Change {
            job: BUILD,
            from: Some((Phase::HandedOff, Some(1))),
            to: Some((Phase::Released, Some(1))),
        }]
    );

    // The freed unit admits the second agent while the build keeps its grant.
    m.grant(SECOND, 1, 21);
    let (_, r) = m.publish(AT + 30.0);
    let a = &r.accounting;
    assert_eq!(a.job(SECOND).unwrap().phase, Phase::Foreground);
    assert_eq!(a.job(BUILD).unwrap().phase, Phase::Released);
    assert_eq!(a.agents.occupied_agent_slots, 1);
    assert_eq!(a.agents.free, 0);
    assert!(a.oversubscribed.is_empty());
    assert_eq!(a.retained_compute_grants, 1);
    assert_eq!(a.measured.get("cpu"), Some(&(4 * U)));

    // Settlement frees the payload; nothing lingers.
    m.settle(BUILD, "done");
    let (_, r) = m.publish(AT + 40.0);
    let a = &r.accounting;
    assert_eq!(a.job(BUILD).unwrap().phase, Phase::Settled);
    assert_eq!(a.retained_compute_grants, 0);
    assert_eq!(a.agents.sleeping_handed_off_agents, 0);
    assert_eq!(a.agents.released, 0);
    assert_eq!(a.measured.get("cpu"), None);
    assert_eq!(
        m.release(BUILD, 1_796_160_050, None),
        Outcome::SettledWithJob
    );
}

#[test]
fn requester_crash_before_handoff_retains_share_until_settlement() {
    let mut m = Model::new(1);
    m.dispatch(BUILD, Some(AGENT_A), &build_uses());
    m.grant(BUILD, 1, 11);
    let (_, first) = m.publish(AT);
    // The requester dies before any handoff. Loss recovery cannot release.
    let seq = m.bus.seq;
    for i in 0..3 {
        assert_eq!(
            m.release(BUILD, 1_796_160_010 + i, Some(EVIDENCE)),
            Outcome::RetainedUntilSettlement
        );
        assert_eq!(m.bus.seq, seq, "a refused recovery writes nothing");
        let (t, r) = m.publish(AT + 10.0 + i as f64);
        assert!(matches!(t, GrantTransition::Current { .. }));
        assert_eq!(r, first, "replays converge on the same receipt");
    }
    let a = &first.accounting;
    assert_eq!(a.job(BUILD).unwrap().phase, Phase::Foreground);
    assert_eq!(a.agents.occupied_agent_slots, 1);
    assert_eq!(a.agents.sleeping_handed_off_agents, 0);
    assert_eq!(a.job(BUILD).unwrap().releases, 0);

    m.settle(BUILD, "failed");
    let (_, r) = m.publish(AT + 20.0);
    let a = &r.accounting;
    assert_eq!(a.job(BUILD).unwrap().phase, Phase::Settled);
    assert_eq!(a.agents.occupied_agent_slots, 0);
    assert_eq!(a.agents.released, 0);
    assert_eq!(a.agents.free, 1);
    assert_eq!(a.job(BUILD).unwrap().releases, 0, "no release ever existed");
    assert_eq!(
        m.release(BUILD, 1_796_160_030, Some(EVIDENCE)),
        Outcome::SettledWithJob
    );
    let version = m.bus.get(RECEIPTS, GRANTS_RECEIPT_KEY).unwrap().version;
    assert_eq!(m.publish(AT + 30.0).0, GrantTransition::Current { version });
}

#[test]
fn requester_crash_after_handoff_releases_once_on_loss_evidence() {
    let mut m = Model::new(1);
    m.dispatch(BUILD, Some(AGENT_A), &build_uses());
    m.grant(BUILD, 1, 11);
    m.hand_off(BUILD, 1_796_160_005);
    m.publish(AT);
    // The requester dies after the handoff, before releasing.
    assert_eq!(
        m.release(BUILD, 1_796_160_010, Some(EVIDENCE)),
        Outcome::Released
    );
    let (_, released) = m.publish(AT + 10.0);
    let job = released.accounting.job(BUILD).unwrap().clone();
    assert_eq!(job.phase, Phase::Released);
    assert_eq!(
        job.release.as_ref().unwrap().cause,
        Cause::RequesterLoss {
            evidence_sha256: EVIDENCE.into()
        }
    );
    assert_eq!(released.accounting.agents.sleeping_handed_off_agents, 1);
    let seq = m.bus.seq;
    // Repeated recovery and a late requester release change nothing.
    for (i, evidence) in [Some(EVIDENCE), None, Some(EVIDENCE)]
        .into_iter()
        .enumerate()
    {
        assert_eq!(
            m.release(BUILD, 1_796_160_020 + i as u64, evidence),
            Outcome::AlreadyReleased
        );
        assert_eq!(m.bus.seq, seq);
        let (t, r) = m.publish(AT + 20.0 + i as f64);
        assert!(matches!(t, GrantTransition::Current { .. }));
        assert_eq!(r, released);
    }
    assert_eq!(job.releases, 1);
}

#[test]
fn requester_crash_after_release_and_host_restart_between_commit_and_confirm() {
    let mut m = Model::new(1);
    m.dispatch(BUILD, Some(AGENT_A), &build_uses());
    m.grant(BUILD, 1, 11);
    m.hand_off(BUILD, 1_796_160_005);
    m.publish(AT);
    assert_eq!(m.release(BUILD, 1_796_160_010, None), Outcome::Released);
    // The host commits the next receipt and dies before confirming it.
    let snap = m.snapshot(AT + 10.0);
    let prior = m.bus.get(RECEIPTS, GRANTS_RECEIPT_KEY);
    let p = plan(&binding(), &snap, prior.as_ref()).unwrap();
    m.bus.commit(&p.guards, &p.puts).unwrap();
    // The requester then dies too; recovery finds the release already filed.
    assert_eq!(
        m.release(BUILD, 1_796_160_015, Some(EVIDENCE)),
        Outcome::AlreadyReleased
    );
    // The restarted host replays the same pass and a later one: both current.
    let restarted = plan(
        &binding(),
        &snap,
        m.bus.get(RECEIPTS, GRANTS_RECEIPT_KEY).as_ref(),
    );
    assert!(restarted.unwrap().is_current());
    let (t, r) = m.publish(AT + 15.0);
    assert!(matches!(t, GrantTransition::Current { .. }));
    assert_eq!(r, p.receipt);
    // The stale uncommitted plan can no longer commit.
    assert_eq!(m.bus.commit(&p.guards, &p.puts), Err("guard conflict"));
}

/// Equal accounting is not receipt continuity. Only a surviving matching
/// receipt lets a restarted host write nothing; once the receipt is lost the
/// same accounting publishes a new `Initial` receipt under an `Absent` guard
/// that keeps the accounting and custody times but cannot restore the
/// replaced receipt version or the phase changes that receipt recorded.
#[test]
fn restart_after_receipt_loss_republishes_initial_without_its_history() {
    let mut m = Model::new(1);
    m.dispatch(BUILD, Some(AGENT_A), &build_uses());
    m.grant(BUILD, 1, 11);
    m.hand_off(BUILD, 1_796_160_005);
    m.publish(AT);
    assert_eq!(m.release(BUILD, 1_796_160_010, None), Outcome::Released);
    let (t, original) = m.publish(AT + 10.0);
    assert!(matches!(t, GrantTransition::Advance { .. }));
    let resident = m.bus.get(RECEIPTS, GRANTS_RECEIPT_KEY).unwrap();
    let history = vec![Change {
        job: BUILD,
        from: Some((Phase::HandedOff, Some(1))),
        to: Some((Phase::Released, Some(1))),
    }];
    assert_eq!(original.changes, history);
    assert!(original.previous.is_some());

    // While the matching receipt survives, a restarted host writes nothing.
    let seq = m.bus.seq;
    let (t, r) = m.publish(AT + 20.0);
    assert_eq!(
        t,
        GrantTransition::Current {
            version: resident.version
        }
    );
    assert_eq!(r, original);
    assert_eq!(m.bus.seq, seq);

    // The receipt is lost; every scheduler row stays as it was.
    let key = (RECEIPTS.to_string(), GRANTS_RECEIPT_KEY.to_string());
    assert!(m.bus.kv.remove(&key).is_some(), "the receipt is lost");
    let snap = m.snapshot(AT + 30.0);
    assert_eq!(snap.accounting, original.accounting, "accounting is equal");
    let lost = plan(&binding(), &snap, None).unwrap();
    assert_eq!(lost.transition, GrantTransition::Initial);
    assert!(!lost.is_current(), "a lost receipt cannot be current");
    assert!(lost.transaction(None).is_some());
    assert_eq!(
        lost.guards[0],
        Guard {
            namespace: RECEIPTS.into(),
            key: GRANTS_RECEIPT_KEY.into(),
            expected: Expected::Absent,
        }
    );
    assert!(lost.puts[0].value.len() <= MAX_RECEIPT_BYTES);

    let (t, replacement) = m.publish(AT + 30.0);
    assert_eq!(t, GrantTransition::Initial);
    assert_eq!(replacement, lost.receipt);
    // Accounting and custody times survive the replacement ...
    assert_eq!(replacement.accounting, original.accounting);
    assert_eq!(replacement.digest, original.digest);
    let job = replacement.accounting.job(BUILD).unwrap();
    assert_eq!(job.handoff.as_ref().unwrap().at_s, 1_796_160_005);
    assert_eq!(job.release.as_ref().unwrap().at_s, 1_796_160_010);
    // ... but the predecessor and its recorded phase changes do not.
    assert_eq!(replacement.previous, None);
    assert_eq!(
        replacement.changes,
        vec![Change {
            job: BUILD,
            from: None,
            to: Some((Phase::Released, Some(1))),
        }]
    );
    assert_ne!(replacement.changes, history);
    let landed = m.bus.get(RECEIPTS, GRANTS_RECEIPT_KEY).unwrap();
    assert!(landed.version > resident.version);
    assert_ne!(landed.value, resident.value);
    // A host still holding the lost receipt cannot confirm it as current.
    let remembered = plan(&binding(), &snap, Some(&resident)).unwrap();
    assert!(remembered.is_current());
    assert_eq!(
        confirm(&remembered, &[], std::slice::from_ref(&landed)).unwrap_err(),
        GrantError::ReadbackMismatch(GRANTS_RECEIPT_KEY.into())
    );

    // Later replays are current against the replacement and write nothing.
    let seq = m.bus.seq;
    let (t, r) = m.publish(AT + 40.0);
    assert_eq!(
        t,
        GrantTransition::Current {
            version: landed.version
        }
    );
    assert_eq!(r, replacement);
    assert_eq!(m.bus.seq, seq);
}

/// Running jobs in the receipt capacity fixture.
const CAPACITY_JOBS: u64 = 1000;
/// Largest five-digit read sequence; the next one serializes a byte longer.
const FITTING_SEQ: u64 = 99_999;

/// Scheduler rows of `CAPACITY_JOBS` running opted-in jobs, read at
/// `FITTING_SEQ`. Each job demands its agent unit and eight long-named compute
/// lanes, which bring the receipt near its bound. `pad` further holder bytes
/// are spread over the requesters; each adds exactly one receipt byte.
fn capacity_model(pad: usize) -> Model {
    let jobs = CAPACITY_JOBS as usize;
    let lanes: Vec<String> = (0..8)
        .map(|k| format!("fixture-lane-{k:02}-{}", "n".repeat(207)))
        .collect();
    let mut demand: Vec<(&str, u64)> = vec![("agent", 1)];
    demand.extend(lanes.iter().map(|l| (l.as_str(), 1)));
    let installed: Vec<(&str, u64)> = demand
        .iter()
        .map(|&(k, n)| (k, n * U * CAPACITY_JOBS))
        .collect();
    let external: Vec<(&str, u64)> = demand.iter().map(|&(k, _)| (k, 0)).collect();
    let capacity = format!(
        r#"{{"schema":"lineup.capacity-cut.v1","generation":1,"valid_until":1796170000,"installed":{},"external":{}}}"#,
        vector_json(&installed),
        vector_json(&external)
    );
    let mut m = Model::default();
    m.bus.put(SCHED, "meta/ranked-capacity", capacity);
    let uses = vector_json(&demand);
    let share = vector_json(&[("agent", U)]);
    for (i, id) in (1..=CAPACITY_JOBS).enumerate() {
        let extra = pad / jobs + usize::from(i < pad % jobs);
        let holder = format!("agent-{id:04}-{}", "h".repeat(extra));
        let ticket = format!(
            r#"{{"id":{id},"label":"fixture build","priority":0,"enqueued_at":{AT},"plan_reservation_id":null,"state":"running","uses":{uses},"requester_share":{{"requester":{{"holder":"{holder}","pid":{},"ctime":{}}},"share":{share}}}}}"#,
            10_000 + id,
            1_796_159_000 + id
        );
        let launch = format!(
            r#"{{"ticket_id":{id},"state":"running","lease_generation":1,"fence_ctime":{}}}"#,
            1_796_159_500 + id
        );
        m.bus.put(SCHED, &format!("ticket/{id}"), ticket);
        m.bus.put(SCHED, &format!("launch/{id}"), launch);
    }
    // Writes to other namespaces advance the shared sequence the host reads at.
    assert!(m.bus.seq < FITTING_SEQ);
    m.bus.seq = FITTING_SEQ;
    m
}

/// One host pass over the capacity fixture, verified against its running census.
fn census_snapshot(m: &Model, at: f64) -> GrantSnapshot {
    let census = RunningCensus {
        count: CAPACITY_JOBS,
        keys_digest: running_keys_digest((1..=CAPACITY_JOBS).map(|id| format!("ticket/{id}"))),
    };
    let snap = account_with_running_census(&binding(), &m.acquire(at), &census).unwrap();
    check_invariants(&snap.accounting);
    snap
}

/// The receipt bound is inclusive and shared by planning and decoding. A
/// census-verified pass over 1000 running jobs at read sequence 99_999
/// publishes exactly `MAX_RECEIPT_BYTES`. That receipt's own commit moves the
/// sequence to 100_000, one digit longer: with identical accounting a fresh
/// `Initial` receipt is one byte over the bound and both `plan` and
/// `GrantReceipt::parse` refuse it, while the surviving resident receipt keeps
/// the pass `Current` and nothing is written.
#[test]
fn receipt_bound_is_inclusive_and_resident_receipt_stays_current_past_it() {
    assert_eq!(MAX_RECEIPT_BYTES, 4 * 1024 * 1024);
    // Every holder byte is one receipt byte: pad the requesters to the bound.
    let probe = plan(&binding(), &census_snapshot(&capacity_model(0), AT), None).unwrap();
    let gap = MAX_RECEIPT_BYTES
        .checked_sub(probe.puts[0].value.len())
        .expect("the unpadded fixture fits the bound");
    // At most 200 more bytes per requester keeps every holder a valid name.
    assert!(gap < 200 * CAPACITY_JOBS as usize);
    let mut m = capacity_model(gap);

    // Read sequence 99_999: exactly MAX_RECEIPT_BYTES is planned and decoded.
    let fits = census_snapshot(&m, AT);
    assert_eq!(fits.read_seq, FITTING_SEQ);
    let jobs = &fits.accounting.jobs;
    assert_eq!(jobs.len() as u64, CAPACITY_JOBS);
    assert!(jobs.iter().all(|j| j.phase == Phase::Foreground));
    let p = plan(&binding(), &fits, None).unwrap();
    assert_eq!(p.transition, GrantTransition::Initial);
    assert_eq!(p.puts[0].value.len(), MAX_RECEIPT_BYTES);
    assert_eq!(GrantReceipt::parse(&p.puts[0].value).unwrap(), p.receipt);
    let committed = m.bus.commit(&p.guards, &p.puts).unwrap();
    let resident = m.bus.get(RECEIPTS, GRANTS_RECEIPT_KEY).unwrap();
    let accepted = confirm(&p, &committed, std::slice::from_ref(&resident)).unwrap();
    assert_eq!(accepted, p.receipt);
    assert_eq!(resident.value, p.puts[0].value);

    // The commit itself advances the read sequence to six digits; no
    // scheduler row changes.
    let longer = census_snapshot(&m, AT + 10.0);
    assert_eq!(longer.read_seq, FITTING_SEQ + 1);
    assert_eq!(resident.version, longer.read_seq);
    assert_eq!(longer.accounting, fits.accounting, "accounting is equal");

    // Without the resident receipt the same accounting is one byte over the
    // bound: plan refuses, and so does decoding the receipt it would publish.
    assert_eq!(
        plan(&binding(), &longer, None).unwrap_err(),
        GrantError::ReceiptTooLarge
    );
    let candidate = GrantReceipt {
        at: longer.at,
        read_seq: longer.read_seq,
        ..accepted.clone()
    };
    let over = candidate.canonical().into_bytes();
    assert_eq!(over.len(), MAX_RECEIPT_BYTES + 1);
    assert_eq!(
        GrantReceipt::parse(&over).unwrap_err(),
        GrantError::ReceiptTooLarge
    );

    // With it, the longer sequence plans Current and writes nothing.
    let seq = m.bus.seq;
    let current = plan(&binding(), &longer, Some(&resident)).unwrap();
    assert_eq!(
        current.transition,
        GrantTransition::Current {
            version: resident.version
        }
    );
    assert!(current.guards.is_empty() && current.puts.is_empty());
    assert!(current.transaction(None).is_none());
    assert_eq!(current.receipt, accepted);
    assert_eq!(
        confirm(&current, &[], std::slice::from_ref(&resident)).unwrap(),
        accepted
    );
    assert_eq!(m.bus.seq, seq, "zero writes");
    assert_eq!(m.bus.get(RECEIPTS, GRANTS_RECEIPT_KEY), Some(resident));
}

#[test]
fn regrant_charges_original_again_and_releases_once_per_generation() {
    let mut m = Model::new(1);
    m.dispatch(BUILD, Some(AGENT_A), &build_uses());
    m.grant(BUILD, 1, 11);
    m.hand_off(BUILD, 1_796_160_005);
    m.release(BUILD, 1_796_160_010, None);
    m.publish(AT);
    // A verified yield and a new grant: the original vector is charged again.
    m.grant(BUILD, 2, 12);
    let (_, r) = m.publish(AT + 10.0);
    let job = r.accounting.job(BUILD).unwrap();
    assert_eq!(job.phase, Phase::HandedOff);
    assert_eq!(job.charged, job.original);
    assert_eq!(job.original.get("cpu"), Some(&(4 * U)));
    assert_eq!(r.accounting.agents.occupied_agent_slots, 1);
    assert_eq!(r.accounting.agents.sleeping_handed_off_agents, 0);
    assert_eq!(
        r.changes,
        vec![Change {
            job: BUILD,
            from: Some((Phase::Released, Some(1))),
            to: Some((Phase::HandedOff, Some(2))),
        }]
    );
    assert!(!m.hand_off(BUILD, 1_796_160_020), "one handoff per job");
    assert_eq!(m.release(BUILD, 1_796_160_030, None), Outcome::Released);
    assert_eq!(
        m.release(BUILD, 1_796_160_031, None),
        Outcome::AlreadyReleased
    );
    let (_, r) = m.publish(AT + 30.0);
    let job = r.accounting.job(BUILD).unwrap();
    assert_eq!(job.phase, Phase::Released);
    assert_eq!(job.release.as_ref().unwrap().generation, 2);
    assert_eq!(job.releases, 2);
    assert_eq!(
        r.accounting.agents.released, 1,
        "only the current grant counts"
    );
}

#[test]
fn browser_checkpoint_retains_release_history_without_a_live_grant() {
    let mut m = Model::new(1);
    let mut uses = build_uses().to_vec();
    uses.push(("chrome:agent", 1.0));
    m.dispatch(BUILD, Some(AGENT_A), &uses);
    m.grant(BUILD, 1, 11);
    assert!(m.hand_off(BUILD, 1_796_160_005));
    assert_eq!(m.release(BUILD, 1_796_160_010, None), Outcome::Released);
    let (_, first) = m.publish(AT + 11.0);
    let released = first.accounting.job(BUILD).unwrap();
    assert_eq!(released.phase, Phase::Released);
    assert_eq!(released.charged["chrome:agent"], U);

    // Yield keeps the ticket's release marker and the original custody row.
    let (generation, _) = m.current(BUILD);
    let ticket = m.tickets.get_mut(&BUILD).unwrap();
    ticket.browser_checkpoint = Some(generation);
    ticket.state = "waiting";
    m.launches.insert(BUILD, ("not-started", None, None));
    m.write_ticket(BUILD);
    m.write_launch(BUILD);

    let rows = m.acquire(AT + 12.0);
    let waiting = account_with_running_census(&binding(), &rows, &census_of(&[])).unwrap();
    assert_eq!(waiting, account(&binding(), &rows).unwrap());
    assert_eq!(
        account_with_running_census(&binding(), &rows, &census_of(&[BUILD])).unwrap_err(),
        GrantError::RunningCensusMismatch {
            expected_count: 1,
            observed_count: 0
        }
    );
    let (transition, middle) = m.publish(rows.at);
    assert!(matches!(transition, GrantTransition::Advance { .. }));
    assert_eq!(middle.accounting, waiting.accounting);
    assert_eq!(
        middle.changes,
        vec![Change {
            job: BUILD,
            from: Some((Phase::Released, Some(1))),
            to: Some((Phase::Waiting, None)),
        }]
    );
    let job = middle.accounting.job(BUILD).unwrap();
    assert_eq!((job.generation, job.fence), (None, None));
    assert_eq!(job.versions.custody, released.versions.custody);
    assert_eq!(job.releases, 1);
    assert_eq!(middle.accounting.agents.occupied_agent_slots, 0);
    assert_eq!(middle.accounting.agents.released, 0);

    m.grant(BUILD, 2, 12);
    let (transition, last) = m.publish(AT + 15.0);
    assert!(matches!(transition, GrantTransition::Advance { .. }));
    assert_eq!(
        last.changes,
        vec![Change {
            job: BUILD,
            from: Some((Phase::Waiting, None)),
            to: Some((Phase::HandedOff, Some(2))),
        }]
    );
    let job = last.accounting.job(BUILD).unwrap();
    assert_eq!(job.fence, Some(12));
    assert_eq!(job.releases, 1);
    assert_eq!(job.charged, released.original);
    assert_eq!(last.accounting.agents.occupied_agent_slots, 1);
}

#[test]
fn configured_capacity_change_leaves_measured_occupancy() {
    let mut m = Model::new(2);
    m.dispatch(BUILD, Some(AGENT_A), &build_uses());
    m.grant(BUILD, 1, 11);
    m.dispatch(SECOND, None, &[("agent", 1.0), ("mem", 1.0)]);
    m.grant(SECOND, 1, 21);
    let (_, before) = m.publish(AT);
    m.set_capacity(2, 1);
    let (_, after) = m.publish(AT + 10.0);
    let (b, a) = (&before.accounting, &after.accounting);
    assert_eq!(a.capacity_generation, 2);
    assert_eq!(a.measured, b.measured);
    assert_eq!(a.agents.occupied_agent_slots, b.agents.occupied_agent_slots);
    assert_eq!(a.agents.configured, 1);
    assert_eq!(a.agents.free, -1);
    assert_eq!(a.oversubscribed, vec!["agent".to_string()]);
    assert!(after.changes.is_empty(), "no job changed phase");
    // Releasing the requester share removes the oversubscription.
    m.hand_off(BUILD, 1_796_160_020);
    m.release(BUILD, 1_796_160_021, None);
    let (_, r) = m.publish(AT + 20.0);
    assert!(r.accounting.oversubscribed.is_empty());
    assert_eq!(r.accounting.agents.free, 0);
}

#[test]
fn external_deficit_survives_expiry_without_a_running_charge() {
    let mut m = Model::default();
    m.bus.put(
        SCHED,
        &contract().capacity_key,
        r#"{"schema":"lineup.capacity-cut.v1","generation":1,"installed":{"agent":1024},"external":{"agent":2048}}"#,
    );
    m.dispatch(BUILD, None, &[("agent", 1.0)]);
    m.grant(BUILD, 1, 11);
    let (_, running) = m.publish(AT);
    assert_eq!(running.accounting.agents.free, -2);

    m.settle(BUILD, "expired");
    let (_, expired) = m.publish(AT + 1.0);
    let a = &expired.accounting;
    assert_eq!(a.agents.occupied_agent_slots, 0);
    assert_eq!(a.measured["agent"], 2 * U);
    assert_eq!(a.agents.free, -1);
    assert_eq!(a.oversubscribed, ["agent"]);
    let (transition, replay) = m.publish(AT + 2.0);
    assert!(matches!(transition, GrantTransition::Current { .. }));
    assert_eq!(replay, expired);

    m.set_capacity(2, 1);
    let (_, cleared) = m.publish(AT + 3.0);
    assert_eq!(cleared.accounting.agents.free, 1);
    assert!(cleared.accounting.oversubscribed.is_empty());
}

#[test]
fn unconfigured_compute_stays_oversubscribed_until_expiry() {
    let mut m = Model::default();
    m.bus.put(
        SCHED,
        &contract().capacity_key,
        r#"{"schema":"lineup.capacity-cut.v1","generation":1,"installed":{"agent":1024},"external":{"agent":0}}"#,
    );
    m.dispatch(BUILD, Some(AGENT_A), &[("agent", 1.0), ("cpu", 0.5)]);
    m.grant(BUILD, 1, 11);
    m.hand_off(BUILD, 1_796_160_001);
    m.release(BUILD, 1_796_160_002, None);
    let (_, running) = m.publish(AT + 3.0);
    let a = &running.accounting;
    assert_eq!(a.agents.free, 1);
    assert_eq!(a.agents.released, 1);
    assert_eq!(a.retained_compute_grants, 1);
    assert_eq!(a.measured["cpu"], U / 2);
    assert_eq!(a.oversubscribed, ["cpu"]);

    m.settle(BUILD, "expired");
    let (transition, expired) = m.publish(AT + 4.0);
    assert!(matches!(transition, GrantTransition::Advance { .. }));
    let a = &expired.accounting;
    assert_eq!(a.agents.free, 1);
    assert_eq!(a.agents.released, 0);
    assert_eq!(a.retained_compute_grants, 0);
    assert!(!a.measured.contains_key("cpu"));
    assert!(a.oversubscribed.is_empty());
}

#[test]
fn inconsistent_oversubscription_fails_even_with_a_matching_digest() {
    let mut m = Model::new(1);
    m.dispatch(BUILD, None, &[("agent", 2.0), ("cpu", 13.0), ("mem", 32.0)]);
    m.grant(BUILD, 1, 11);
    let (_, mut receipt) = m.publish(AT);
    let mut resident = m.bus.get(RECEIPTS, GRANTS_RECEIPT_KEY).unwrap();
    let mut snapshot = m.snapshot(AT + 1.0);
    assert_eq!(snapshot.accounting.oversubscribed, ["agent", "cpu"]);

    for names in [
        vec!["agent"],
        vec!["agent", "cpu", "mem"],
        vec!["agent", "cpu", "cpu"],
        vec!["cpu", "agent"],
    ] {
        snapshot.accounting.oversubscribed = names.into_iter().map(String::from).collect();
        assert!(matches!(
            plan(&binding(), &snapshot, None),
            Err(GrantError::MalformedReceipt(_))
        ));

        receipt.accounting = snapshot.accounting.clone();
        receipt.digest = receipt.accounting.digest();
        resident.value = receipt.canonical().into_bytes();
        assert!(matches!(
            plan(&binding(), &snapshot, Some(&resident)),
            Err(GrantError::MalformedReceipt(_))
        ));
    }
}

#[test]
fn inconsistent_free_slots_fail_even_with_a_matching_digest() {
    let mut m = Model::new(1);
    m.dispatch(BUILD, None, &[("agent", 2.0)]);
    m.grant(BUILD, 1, 11);
    let (_, mut receipt) = m.publish(AT);
    let mut resident = m.bus.get(RECEIPTS, GRANTS_RECEIPT_KEY).unwrap();
    let mut snapshot = m.snapshot(AT + 1.0);
    assert_eq!(snapshot.accounting.agents.free, -1);

    for free in [-2, 0, 1] {
        snapshot.accounting.agents.free = free;
        assert!(matches!(
            plan(&binding(), &snapshot, None),
            Err(GrantError::MalformedReceipt(_))
        ));

        // A resident receipt with the same incorrect balance must not replay as Current.
        receipt.accounting.agents.free = free;
        receipt.digest = receipt.accounting.digest();
        resident.value = receipt.canonical().into_bytes();
        assert!(matches!(
            plan(&binding(), &snapshot, Some(&resident)),
            Err(GrantError::MalformedReceipt(_))
        ));
    }
}

#[test]
fn sleeping_agents_are_distinct_requesters_with_no_charged_share() {
    let mut m = Model::new(4);
    for (id, fence) in [(BUILD, 11), (SECOND, 21)] {
        m.dispatch(id, Some(AGENT_A), &build_uses());
        m.grant(id, 1, fence);
        m.hand_off(id, 1_796_160_005);
        m.release(id, 1_796_160_010, None);
    }
    let a = m.snapshot(AT).accounting;
    assert_eq!(a.retained_compute_grants, 2);
    assert_eq!(a.agents.released, 2);
    assert_eq!(a.agents.sleeping_handed_off_agents, 1);
    // The requester wakes and dispatches again in the foreground.
    m.dispatch(9, Some(AGENT_A), &build_uses());
    m.grant(9, 1, 31);
    let a = m.snapshot(AT + 1.0).accounting;
    assert_eq!(a.agents.sleeping_handed_off_agents, 0);
    assert_eq!(a.retained_compute_grants, 2);
    assert_eq!(a.agents.occupied_agent_slots, 1);
}

/// Every crash point, followed by repeated recovery, settlement and further
/// recovery, keeps the identities, releases at most once and leaks nothing.
#[test]
fn every_crash_point_is_idempotent_and_leaks_nothing() {
    for crash in 0..4 {
        for retries in 1..4u64 {
            let mut m = Model::new(1);
            m.dispatch(BUILD, Some(AGENT_A), &build_uses());
            m.grant(BUILD, 1, 11);
            if crash >= 1 {
                m.hand_off(BUILD, 1_796_160_005);
            }
            if crash >= 2 {
                assert_eq!(m.release(BUILD, 1_796_160_006, None), Outcome::Released);
            }
            if crash >= 3 {
                m.settle(BUILD, "done");
            }
            let mut at = AT;
            let (_, mut last) = m.publish(at);
            let mut released = 0;
            for i in 0..retries {
                at += 1.0;
                let outcome = m.release(BUILD, 1_796_160_100 + i, Some(EVIDENCE));
                let expected = match (crash, i) {
                    (0, _) => Outcome::RetainedUntilSettlement,
                    (1, 0) => Outcome::Released,
                    (3, _) => Outcome::SettledWithJob,
                    _ => Outcome::AlreadyReleased,
                };
                assert_eq!(outcome, expected, "crash {crash} retry {i}");
                released += u64::from(outcome == Outcome::Released);
                let (t, r) = m.publish(at);
                if outcome != Outcome::Released {
                    assert!(matches!(t, GrantTransition::Current { .. }));
                    assert_eq!(r, last);
                }
                last = r;
            }
            assert!(released <= 1);
            let job = last.accounting.job(BUILD).unwrap();
            let expected_phase = match crash {
                0 => Phase::Foreground,
                1 | 2 => Phase::Released,
                _ => Phase::Settled,
            };
            assert_eq!(job.phase, expected_phase, "crash {crash}");
            assert_eq!(job.releases, u64::from(crash >= 1), "one release at most");
            m.settle(BUILD, "done");
            assert_eq!(
                m.release(BUILD, 1_796_160_200, Some(EVIDENCE)),
                Outcome::SettledWithJob
            );
            let (_, end) = m.publish(at + 10.0);
            let a = &end.accounting;
            assert_eq!(a.agents.occupied_agent_slots, 0, "no ghost slot");
            assert_eq!(a.agents.released, 0);
            assert_eq!(a.agents.sleeping_handed_off_agents, 0);
            assert_eq!(a.retained_compute_grants, 0, "no ghost grant");
            assert!(a.measured.is_empty(), "nothing stays charged");
            assert_eq!(a.agents.free, 1);
        }
    }
}

// ------------------------------------------------------------ refusals

fn set(m: &mut Model, key: &str, value: &str) {
    m.bus.put(SCHED, key, value.to_string());
}

fn released_model() -> Model {
    let mut m = Model::new(1);
    m.dispatch(BUILD, Some(AGENT_A), &build_uses());
    m.grant(BUILD, 1, 11);
    m.hand_off(BUILD, 1_796_160_005);
    m.release(BUILD, 1_796_160_010, None);
    m
}

fn refuse(m: &Model) -> GrantError {
    account(&binding(), &m.acquire(AT)).unwrap_err()
}

fn custody_text(m: &Model) -> String {
    String::from_utf8(m.bus.get(SCHED, "grant-row/7").unwrap().value).unwrap()
}

fn ticket_text(m: &Model) -> String {
    String::from_utf8(m.bus.get(SCHED, "ticket/7").unwrap().value).unwrap()
}

#[test]
fn ghost_and_split_releases_refuse() {
    // The ticket uncharges a share no custody release covers.
    let mut m = Model::new(1);
    m.dispatch(BUILD, Some(AGENT_A), &build_uses());
    m.grant(BUILD, 1, 11);
    m.hand_off(BUILD, 1_796_160_005);
    m.tickets.get_mut(&BUILD).unwrap().release = Some((1, 11));
    m.write_ticket(BUILD);
    assert_eq!(refuse(&m), GrantError::GhostRelease { job: BUILD });
    // ... or with no custody row at all.
    m.custody.clear();
    m.bus.kv.remove(&(SCHED.into(), "grant-row/7".into()));
    assert_eq!(refuse(&m), GrantError::GhostRelease { job: BUILD });

    // Custody released the current grant but the ticket still charges it.
    let mut m = released_model();
    m.tickets.get_mut(&BUILD).unwrap().release = None;
    m.write_ticket(BUILD);
    assert_eq!(refuse(&m), GrantError::SplitRelease { job: BUILD });

    // A ticket still carrying the previous generation's release.
    let mut m = released_model();
    m.launches.insert(BUILD, ("running", Some(2), Some(12)));
    m.write_launch(BUILD);
    assert_eq!(refuse(&m), GrantError::GhostRelease { job: BUILD });

    // A release on a ticket that never opted in.
    let mut m = Model::new(1);
    m.dispatch(BUILD, None, &build_uses());
    m.grant(BUILD, 1, 11);
    let text = ticket_text(&m).replace(
        r#","state""#,
        r#","requester_release":{"grant_generation":1,"fence_ctime":11,"released":{"agent":1024}},"state""#,
    );
    set(&mut m, "ticket/7", &text);
    assert_eq!(refuse(&m), GrantError::GhostRelease { job: BUILD });
}

#[test]
fn duplicate_misfiled_or_misfenced_releases_refuse() {
    let m = released_model();
    let text = custody_text(&m);
    let entry_start = text.find(r#""1":{"#).unwrap();
    let entry_end = text[entry_start..].find('}').unwrap() + entry_start;
    // `released` is an inner object; take through its closing braces.
    let entry_end = text[entry_end + 1..].find('}').unwrap() + entry_end + 2;
    let entry = &text[entry_start..entry_end];

    let mut d = released_model();
    let doubled = text.replace(entry, &format!("{entry},{entry}"));
    set(&mut d, "grant-row/7", &doubled);
    assert!(matches!(
        refuse(&d),
        GrantError::Malformed {
            reason: "object repeats a key",
            ..
        }
    ));

    let mut d = released_model();
    set(
        &mut d,
        "grant-row/7",
        &text.replace(r#""1":{"#, r#""2":{"#),
    );
    assert!(matches!(refuse(&d), GrantError::FenceMismatch { .. }));

    let mut d = released_model();
    let wrong_fence = text.replacen(
        r#""fence_ctime":11,"released""#,
        r#""fence_ctime":99,"released""#,
        1,
    );
    assert_ne!(wrong_fence, text);
    set(&mut d, "grant-row/7", &wrong_fence);
    assert!(matches!(refuse(&d), GrantError::FenceMismatch { .. }));

    // A release ahead of the current grant.
    let mut d = released_model();
    let ahead = text.replace(
        &format!("{{{entry}}}"),
        &format!(
            "{{{entry},{}}}",
            entry
                .replace(r#""1":{"#, r#""3":{"#)
                .replace(r#""grant_generation":1"#, r#""grant_generation":3"#)
        ),
    );
    assert_ne!(ahead, text);
    set(&mut d, "grant-row/7", &ahead);
    assert!(matches!(refuse(&d), GrantError::FenceMismatch { .. }));

    // A released vector other than the opted-in share.
    let mut d = released_model();
    set(
        &mut d,
        "grant-row/7",
        &text.replace(
            r#""released":{"agent":1024}"#,
            r#""released":{"agent":1024,"cpu":1024}"#,
        ),
    );
    assert_eq!(refuse(&d), GrantError::ShareMismatch { job: BUILD });

    // A handoff fenced to another attempt of the current generation.
    let mut d = released_model();
    set(
        &mut d,
        "grant-row/7",
        &text.replace(
            r#""handoff":{"grant_generation":1,"fence_ctime":11"#,
            r#""handoff":{"grant_generation":1,"fence_ctime":10"#,
        ),
    );
    assert!(matches!(refuse(&d), GrantError::FenceMismatch { .. }));
}

#[test]
fn custody_that_disagrees_with_its_ticket_refuses() {
    let m = released_model();
    let text = custody_text(&m);

    let mut d = released_model();
    set(
        &mut d,
        "grant-row/7",
        &text.replace(r#""cpu":4096"#, r#""cpu":8192"#),
    );
    assert_eq!(refuse(&d), GrantError::OriginalChanged { job: BUILD });

    let mut d = released_model();
    set(
        &mut d,
        "grant-row/7",
        &text.replace(r#""pid":4100"#, r#""pid":4101"#),
    );
    assert_eq!(refuse(&d), GrantError::RequesterMismatch { job: BUILD });

    let mut d = released_model();
    set(
        &mut d,
        "grant-row/7",
        &text.replace("example.grant-custody.v1", "other.custody.v1"),
    );
    assert!(matches!(refuse(&d), GrantError::SchemaMismatch { .. }));

    let mut d = released_model();
    set(
        &mut d,
        "grant-row/7",
        &text.replace(r#""ticket_id":7"#, r#""ticket_id":8"#),
    );
    assert!(matches!(refuse(&d), GrantError::KeyMismatch { .. }));

    // Custody whose ticket was not read is an unaccounted grant.
    let mut d = released_model();
    d.bus.kv.remove(&(SCHED.into(), "ticket/7".into()));
    assert_eq!(refuse(&d), GrantError::GhostCustody { job: BUILD });

    // Custody on a ticket that never opted in.
    let mut d = released_model();
    d.tickets.get_mut(&BUILD).unwrap().opt = None;
    d.tickets.get_mut(&BUILD).unwrap().release = None;
    d.write_ticket(BUILD);
    assert_eq!(refuse(&d), GrantError::NotOptedIn { job: BUILD });
}

#[test]
fn malformed_reads_refuse() {
    let mut d = released_model();
    d.bus.kv.remove(&(SCHED.into(), "launch/7".into()));
    assert_eq!(refuse(&d), GrantError::LaunchAbsent { job: BUILD });

    let mut d = Model::new(1);
    d.dispatch(BUILD, Some(AGENT_A), &build_uses());
    d.tickets.get_mut(&BUILD).unwrap().state = "running";
    d.write_ticket(BUILD);
    assert_eq!(refuse(&d), GrantError::Unfenced { job: BUILD });

    let mut d = released_model();
    let planned = ticket_text(&d).replace(
        r#""plan_reservation_id":null"#,
        r#""plan_reservation_id":"plan-1""#,
    );
    set(&mut d, "ticket/7", &planned);
    assert_eq!(refuse(&d), GrantError::PlannedRelease { job: BUILD });

    let d = released_model();
    let mut acq = d.acquire(AT);
    acq.capacity = None;
    assert_eq!(
        account(&binding(), &acq).unwrap_err(),
        GrantError::CapacityAbsent
    );
    let mut acq = d.acquire(AT);
    acq.rows.push(acq.rows[0].clone());
    assert!(matches!(
        account(&binding(), &acq).unwrap_err(),
        GrantError::DuplicateRecord { .. }
    ));
    let mut acq = d.acquire(AT);
    acq.rows[0].version = 0;
    assert!(matches!(
        account(&binding(), &acq).unwrap_err(),
        GrantError::ZeroVersion { .. }
    ));
    let mut acq = d.acquire(AT);
    acq.rows.push(Record::new(SCHED, "native/7", "{}", 3));
    assert!(matches!(
        account(&binding(), &acq).unwrap_err(),
        GrantError::Foreign { .. }
    ));
    let mut acq = d.acquire(AT);
    acq.rows.push(Record::new("other-ns", "ticket/9", "{}", 3));
    assert!(matches!(
        account(&binding(), &acq).unwrap_err(),
        GrantError::Foreign { .. }
    ));
    let mut acq = d.acquire(AT);
    acq.rows[0].key = "launch/07".into();
    assert!(matches!(
        account(&binding(), &acq).unwrap_err(),
        GrantError::KeyMismatch { .. }
    ));
    let mut acq = d.acquire(AT);
    acq.read_seq = 0;
    assert_eq!(
        account(&binding(), &acq).unwrap_err(),
        GrantError::InvalidReadSequence
    );
    let mut acq = d.acquire(AT);
    acq.at = f64::NAN;
    assert_eq!(
        account(&binding(), &acq).unwrap_err(),
        GrantError::InvalidClock
    );

    // An inexact or fractional agent demand never binds.
    let mut d = Model::new(1);
    d.dispatch(BUILD, None, &[("agent", 0.5), ("cpu", 1.0)]);
    assert!(matches!(refuse(&d), GrantError::Malformed { .. }));
    // A share that leaves the payload no compute is not a submit-and-sleep job.
    let mut d = Model::new(1);
    d.dispatch(BUILD, Some(AGENT_A), &[("agent", 1.0)]);
    assert!(matches!(refuse(&d), GrantError::Malformed { .. }));
}

/// A read sequence is accepted from 1 through 2^53 inclusive. The exact upper
/// bound accounts like any other sequence, and both refusals, at zero and one
/// past the bound, name that range rather than calling the sequence zero.
#[test]
fn read_sequence_upper_bound_accounts_and_refusals_name_the_range() {
    const LIMIT: u64 = 1 << 53;
    let d = released_model();
    let ordinary = account(&binding(), &d.acquire(AT)).unwrap();

    let mut acq = d.acquire(AT);
    acq.read_seq = LIMIT;
    let bound = account(&binding(), &acq).unwrap();
    assert_eq!(bound.read_seq, LIMIT);
    assert_eq!(bound.accounting, ordinary.accounting);

    for read_seq in [0, LIMIT + 1] {
        let mut acq = d.acquire(AT);
        acq.read_seq = read_seq;
        let refused = account(&binding(), &acq).unwrap_err();
        assert_eq!(refused, GrantError::InvalidReadSequence);
        let diagnostic = refused.to_string();
        assert_eq!(
            diagnostic, "read sequence is outside 1..=2^53",
            "read_seq {read_seq}"
        );
        assert!(
            !diagnostic.contains("zero"),
            "read_seq {read_seq}: {diagnostic}"
        );
    }
}

#[test]
fn binding_and_contract_validation() {
    assert!(GrantBinding::new(SCHED, SCHED, OWNER, contract()).is_err());
    assert!(GrantBinding::new(SCHED, RECEIPTS, "", contract()).is_err());
    assert!(GrantBinding::new("", RECEIPTS, OWNER, contract()).is_err());
    let mut c = contract();
    c.launch_prefix = "ticket/launch/".into();
    assert!(GrantBinding::new(SCHED, RECEIPTS, OWNER, c).is_err());
    let mut c = contract();
    c.custody_prefix = "grant-row".into();
    assert!(GrantBinding::new(SCHED, RECEIPTS, OWNER, c).is_err());
    let mut c = contract();
    c.capacity_key = "ticket/capacity".into();
    assert!(GrantBinding::new(SCHED, RECEIPTS, OWNER, c).is_err());
    let mut c = contract();
    c.terminal_states.push("running".into());
    assert!(GrantBinding::new(SCHED, RECEIPTS, OWNER, c).is_err());
}

// ------------------------------------------------------------- receipts

fn assert_invalid_changes(m: &Model, receipt: &GrantReceipt) {
    let mut resident = m.bus.get(RECEIPTS, GRANTS_RECEIPT_KEY).unwrap();
    resident.value = receipt.canonical().into_bytes();
    let snap = m.snapshot(AT + 20.0);
    assert_eq!(receipt.digest, snap.accounting.digest());
    assert!(matches!(
        GrantReceipt::parse(&resident.value),
        Err(GrantError::MalformedReceipt(_))
    ));
    assert!(matches!(
        plan(&binding(), &snap, Some(&resident)),
        Err(GrantError::MalformedReceipt(_))
    ));
}

#[test]
fn initial_receipt_must_introduce_every_job_from_absence() {
    let mut m = released_model();
    let (_, mut initial) = m.publish(AT);
    let change = initial.changes.pop().unwrap();
    assert_invalid_changes(&m, &initial);

    initial.changes.push(Change {
        from: Some((Phase::HandedOff, Some(1))),
        ..change
    });
    assert_invalid_changes(&m, &initial);
}

#[test]
fn advance_receipt_must_report_consistent_job_changes() {
    let mut m = released_model();
    m.publish(AT);
    m.settle(BUILD, "done");
    m.dispatch(SECOND, None, &build_uses());
    m.grant(SECOND, 1, 12);
    let (_, mut advanced) = m.publish(AT + 5.0);
    let settled = advanced.changes[0].clone();
    assert_eq!(settled.job, BUILD);
    assert_eq!(settled.to, Some((Phase::Settled, Some(1))));

    for to in [
        None,
        Some((Phase::Plain, Some(1))),
        Some((Phase::Settled, Some(2))),
    ] {
        advanced.changes[0].to = to;
        assert_invalid_changes(&m, &advanced);
    }
    advanced.changes[0].to = settled.to;
    advanced.changes[0].from = settled.to;
    assert_invalid_changes(&m, &advanced);

    advanced.changes[0] = settled.clone();
    advanced.changes.swap(0, 1);
    assert_invalid_changes(&m, &advanced);
    advanced.changes[0] = settled;
    assert_invalid_changes(&m, &advanced);
}

#[test]
fn receipt_transitions_refuse_foreign_stale_and_tampered_records() {
    let mut m = released_model();
    m.publish(AT);
    let resident = m.bus.get(RECEIPTS, GRANTS_RECEIPT_KEY).unwrap();
    m.grant(BUILD, 2, 12);
    let snap = m.snapshot(AT - 5.0);
    assert!(matches!(
        plan(&binding(), &snap, Some(&resident)).unwrap_err(),
        GrantError::StaleOrRepeated { .. }
    ));
    let snap = m.snapshot(AT + 5.0);

    let other = GrantBinding::new(SCHED, RECEIPTS, "another-owner", contract()).unwrap();
    assert_eq!(
        plan(&other, &snap, Some(&resident)).unwrap_err(),
        GrantError::ForeignOwner(OWNER.into())
    );
    let mut wrong = resident.clone();
    wrong.key = "stage/receipt".into();
    assert!(matches!(
        plan(&binding(), &snap, Some(&wrong)).unwrap_err(),
        GrantError::ForeignRecord { .. }
    ));
    let mut zero = resident.clone();
    zero.version = 0;
    assert!(matches!(
        plan(&binding(), &snap, Some(&zero)).unwrap_err(),
        GrantError::ZeroVersion { .. }
    ));
    let text = String::from_utf8(resident.value.clone()).unwrap();
    let mut tampered = resident.clone();
    tampered.value = text
        .replacen(
            r#""occupied_agent_slots":0"#,
            r#""occupied_agent_slots":1"#,
            1,
        )
        .into_bytes();
    assert_ne!(tampered.value, resident.value);
    assert_eq!(
        plan(&binding(), &snap, Some(&tampered)).unwrap_err(),
        GrantError::DigestMismatch
    );
    let mut spaced = resident.clone();
    spaced.value = text.replacen(r#""owner":"#, r#""owner": "#, 1).into_bytes();
    assert!(matches!(
        plan(&binding(), &snap, Some(&spaced)).unwrap_err(),
        GrantError::MalformedReceipt(_)
    ));
    let mut other_protocol = resident.clone();
    other_protocol.value = text
        .replace(GRANTS_PROTOCOL, "native-slots-stage/v1")
        .into_bytes();
    assert_eq!(
        plan(&binding(), &snap, Some(&other_protocol)).unwrap_err(),
        GrantError::ProtocolMismatch
    );

    let p = plan(&binding(), &snap, Some(&resident)).unwrap();
    assert_eq!(
        p.transition,
        GrantTransition::Advance {
            from: AT,
            version: resident.version
        }
    );
    assert_eq!(p.receipt.previous, Some(resident.version));
    assert_eq!(p.guards[0].expected, Expected::Version(resident.version));
}

#[test]
fn concurrent_publishers_converge_and_confirm_checks_readback() {
    let mut m = released_model();
    let snap = m.snapshot(AT);
    let a = plan(&binding(), &snap, None).unwrap();
    let b = plan(&binding(), &snap, None).unwrap();
    assert_eq!(a, b, "identical inputs plan identical bytes");
    let tx = a.transaction(None).unwrap();
    assert!(
        tx.starts_with(r#"{"ack":"Flush","guards":[{"namespace":"fixture-slot-receipts","key":["#)
    );
    assert!(tx.contains(r#""expected":"Absent""#));
    let committed = m.bus.commit(&a.guards, &a.puts).unwrap();
    assert_eq!(m.bus.commit(&b.guards, &b.puts), Err("guard conflict"));
    // The loser re-reads and finds its accounting already resident.
    let resident = m.bus.get(RECEIPTS, GRANTS_RECEIPT_KEY).unwrap();
    let again = plan(&binding(), &snap, Some(&resident)).unwrap();
    assert!(again.is_current());
    assert_eq!(
        confirm(&again, &[], std::slice::from_ref(&resident)).unwrap(),
        a.receipt
    );

    // Confirmation needs the exact bytes at the committed version.
    assert_eq!(
        confirm(&a, &[committed[0] + 1], std::slice::from_ref(&resident)).unwrap_err(),
        GrantError::ReadbackMismatch(GRANTS_RECEIPT_KEY.into())
    );
    assert_eq!(
        confirm(&a, &[], std::slice::from_ref(&resident)).unwrap_err(),
        GrantError::CommitMismatch
    );
    let mut moved = resident.clone();
    moved.version += 1;
    assert!(confirm(&again, &[], &[moved]).is_err());
    let mut foreign = resident.clone();
    foreign.namespace = SCHED.into();
    assert!(confirm(&again, &[], &[foreign]).is_err());
    assert_eq!(confirm(&a, &committed, &[resident]).unwrap(), a.receipt);
}

#[test]
fn receipt_records_when_handoff_and_release_happened() {
    let mut m = released_model();
    let (_, r) = m.publish(AT);
    let job = r.accounting.job(BUILD).unwrap();
    assert_eq!(
        job.handoff,
        Some(Handoff {
            generation: 1,
            fence: 11,
            at_s: 1_796_160_005
        })
    );
    assert_eq!(job.release.as_ref().unwrap().at_s, 1_796_160_010);
    assert_eq!(
        job.versions.custody,
        m.bus.get(SCHED, "grant-row/7").map(|r| r.version)
    );
    let text = r.canonical();
    for field in [
        r#""occupied_agent_slots":0"#,
        r#""sleeping_handed_off_agents":1"#,
        r#""retained_compute_grants":1"#,
        r#""phase":"released""#,
        r#""protocol":"native-slots-grants/v1""#,
    ] {
        assert!(text.contains(field), "receipt lacks {field}");
    }
    assert_eq!(r.digest, r.accounting.digest());
    // A job dropping out of the read is recorded as such.
    m.settle(BUILD, "done");
    m.bus
        .kv
        .retain(|(ns, k), _| ns != SCHED || !k.ends_with("/7"));
    let (_, r) = m.publish(AT + 10.0);
    assert_eq!(
        r.changes,
        vec![Change {
            job: BUILD,
            from: Some((Phase::Released, Some(1))),
            to: None,
        }]
    );
}

#[test]
fn receipt_transition_refuses_regressed_read_seq_even_under_later_clock() {
    let mut m = released_model();
    let (_, initial) = m.publish(AT);
    let resident = m.bus.get(RECEIPTS, GRANTS_RECEIPT_KEY).unwrap();
    let older_seq = initial.read_seq - 1;
    assert!(older_seq > 0);

    // Mutate scheduler state so accounting digest differs, then construct a snapshot
    // with a strictly later pass clock but an older read_seq.
    m.grant(BUILD, 2, 12);
    let mut regressed = m.snapshot(AT + 10.0);
    regressed.read_seq = older_seq;

    assert_eq!(
        plan(&binding(), &regressed, Some(&resident)).unwrap_err(),
        GrantError::StaleReadSequence {
            resident: initial.read_seq,
            read_seq: older_seq,
        }
    );
}

#[test]
fn filetime_sized_identity_and_fence_ctime_roundtrip_through_receipt() {
    const FILETIME_REQ: u64 = 134_411_274_049_488_112;
    const FILETIME_FENCE: u64 = 134_411_274_049_999_999;
    let req = Req {
        holder: "agent-filetime",
        pid: 4242,
        ctime: FILETIME_REQ,
    };
    let mut m = Model::new(2);
    m.dispatch(BUILD, Some(req), &build_uses());
    m.grant(BUILD, 1, FILETIME_FENCE);
    m.hand_off(BUILD, 1_796_160_005);
    assert_eq!(m.release(BUILD, 1_796_160_010, None), Outcome::Released);

    let snap = m.snapshot(AT);
    let job = &snap.accounting.jobs[0];
    assert_eq!(job.phase, Phase::Released);
    assert_eq!(job.fence, Some(FILETIME_FENCE));
    assert_eq!(job.requester.as_ref().unwrap().ctime, FILETIME_REQ);
    assert_eq!(job.handoff.as_ref().unwrap().fence, FILETIME_FENCE);
    assert_eq!(job.release.as_ref().unwrap().fence, FILETIME_FENCE);

    let (_, receipt) = m.publish(AT);
    let parsed = GrantReceipt::parse(receipt.canonical().as_bytes()).unwrap();
    assert_eq!(parsed, receipt);
    assert_eq!(parsed.accounting.jobs[0].fence, Some(FILETIME_FENCE));
    assert_eq!(
        parsed.accounting.jobs[0].requester.as_ref().unwrap().ctime,
        FILETIME_REQ
    );
}

#[test]
fn planned_release_refused_when_plan_reservation_id_is_on_launch_row_only() {
    let mut d = released_model();
    let launch_raw = String::from_utf8(d.bus.get(SCHED, "launch/7").unwrap().value).unwrap();
    assert!(ticket_text(&d).contains(r#""plan_reservation_id":null"#));
    let launch_with_plan = launch_raw.replacen(
        '{',
        r#"{"plan_reservation_id":"plan-launch-only","#,
        1,
    );
    set(&mut d, "launch/7", &launch_with_plan);
    assert_eq!(refuse(&d), GrantError::PlannedRelease { job: BUILD });
}

#[test]
fn account_with_running_census_refuses_omitted_running_ticket() {
    let mut m = Model::new(2);
    m.dispatch(BUILD, Some(AGENT_A), &build_uses());
    m.grant(BUILD, 1, 11);
    m.dispatch(8, Some(AGENT_B), &build_uses());
    m.grant(8, 1, 22);

    let full_keys = vec!["ticket/7".to_string(), "ticket/8".to_string()];
    let census = RunningCensus {
        count: 2,
        keys_digest: running_keys_digest(&full_keys),
    };
    let full = m.acquire(AT);
    assert!(account_with_running_census(&binding(), &full, &census).is_ok());

    let mut omitted = m.acquire(AT);
    omitted
        .rows
        .retain(|r| r.key != "ticket/8" && r.key != "launch/8");
    assert_eq!(
        account_with_running_census(&binding(), &omitted, &census).unwrap_err(),
        GrantError::RunningCensusMismatch {
            expected_count: 2,
            observed_count: 1,
        }
    );
}

#[test]
fn summed_units_beyond_max_units_refuse_fail_closed_before_receipt_lock() {
    let mut m = Model::new(2);
    let cap_value = format!(
        r#"{{"schema":"lineup.capacity-cut.v1","generation":2,"valid_until":1796170000,"installed":{{"agent":{},"cpu":{},"mem":{}}},"external":{{"agent":0,"cpu":0,"mem":{}}},"ram_budget":32768,"reserve_after":30}}"#,
        2 * U,
        12 * U,
        4_000_000_u64 * U,
        2_000_000_u64 * U
    );
    m.bus.put(SCHED, "meta/ranked-capacity", cap_value);
    m.dispatch(BUILD, None, &[("cpu", 1.0), ("mem", 3_000_000.0)]);
    m.grant(BUILD, 1, 11);
    assert_eq!(refuse(&m), GrantError::Overflow);
}

#[test]
fn grants_plan_fences_capacity_and_row_versions_against_concurrent_advance() {
    let mut m = released_model();
    let snap = m.snapshot(AT);
    let p = plan(&binding(), &snap, None).unwrap();
    // Receipt guard + capacity + ticket/7 + launch/7 + grant-row/7.
    assert_eq!(p.guards.len(), 5);
    assert!(p.guards.contains(&Guard {
        namespace: SCHED.into(),
        key: "meta/ranked-capacity".into(),
        expected: Expected::Version(snap.accounting.capacity_version),
    }));
    assert!(p.guards.contains(&Guard {
        namespace: SCHED.into(),
        key: "ticket/7".into(),
        expected: Expected::Version(snap.accounting.jobs[0].versions.ticket),
    }));

    // Advancing a source input row invalidates the plan before commit.
    m.set_capacity(2, 4);
    assert_eq!(m.bus.commit(&p.guards, &p.puts), Err("guard conflict"));
}

#[test]
fn disappearance_replays_at_one_version_until_accounting_changes() {
    let mut m = released_model();
    m.publish(AT);
    let prior = m.bus.get(RECEIPTS, GRANTS_RECEIPT_KEY).unwrap();
    // Model a terminal group leaving the acquisition before the next publication.
    // The receipt witnesses disappearance, not the scheduler's terminal state.
    m.settle(BUILD, "done");
    for prefix in ["ticket", "launch", "grant-row"] {
        let key = (SCHED.into(), format!("{prefix}/{BUILD}"));
        assert!(m.bus.kv.remove(&key).is_some());
    }
    let before = m.bus.seq;
    let (transition, lost) = m.publish(AT + 10.0);
    assert_eq!(
        transition,
        GrantTransition::Advance {
            from: AT,
            version: prior.version,
        }
    );
    assert_eq!(m.bus.seq, before + 1);
    assert_eq!(
        lost.changes,
        vec![Change {
            job: BUILD,
            from: Some((Phase::Released, Some(1))),
            to: None,
        }]
    );
    let resident = m.bus.get(RECEIPTS, GRANTS_RECEIPT_KEY).unwrap();
    let version = resident.version;
    let published = m.bus.seq;
    for at in [AT + 10.0, AT + 20.0] {
        let (transition, replay) = m.publish(at);
        assert_eq!(transition, GrantTransition::Current { version });
        assert_eq!(replay, lost);
        assert_eq!(m.bus.seq, published);
        assert_eq!(m.bus.get(RECEIPTS, GRANTS_RECEIPT_KEY).unwrap(), resident);
    }
    // A capacity-only advance does not report the same disappearance again.
    m.set_capacity(2, 2);
    let (next, receipt) = m.publish(AT + 30.0);
    assert_eq!(
        next,
        GrantTransition::Advance {
            from: AT + 10.0,
            version
        }
    );
    assert!(receipt.changes.is_empty());
}

/// Drop a job's scheduler rows, as a scheduler retiring a terminal group from
/// the acquisition does.
fn retire(m: &mut Model, id: u64) {
    for prefix in ["ticket", "launch", "grant-row"] {
        let key = (SCHED.into(), format!("{prefix}/{id}"));
        assert!(m.bus.kv.remove(&key).is_some());
    }
}

/// A published `Released` job settles and is retired, and the next pass
/// publishes its disappearance. With `observed` a pass publishes the
/// settlement first; without it this is the direct omission above.
fn omission(observed: bool) -> (Model, GrantReceipt) {
    let mut m = released_model();
    m.publish(AT);
    m.settle(BUILD, "done");
    if observed {
        m.publish(AT + 5.0);
    }
    retire(&mut m, BUILD);
    let (_, lost) = m.publish(AT + 10.0);
    (m, lost)
}

/// A settlement published before the omission is the phase the disappearance
/// records. That receipt is written once, replays at one version without
/// writes and is not repeated by a capacity advance. Its accounting and digest
/// equal the direct omission's while its changes differ: the digest does not
/// establish which history led to it.
#[test]
fn observed_settlement_disappears_once_with_the_direct_omission_digest() {
    let mut m = released_model();
    m.publish(AT);
    m.settle(BUILD, "done");
    let (_, settled) = m.publish(AT + 5.0);
    assert_eq!(
        settled.changes,
        vec![Change {
            job: BUILD,
            from: Some((Phase::Released, Some(1))),
            to: Some((Phase::Settled, Some(1))),
        }]
    );
    let prior = m.bus.get(RECEIPTS, GRANTS_RECEIPT_KEY).unwrap();
    retire(&mut m, BUILD);
    let before = m.bus.seq;
    let (transition, lost) = m.publish(AT + 10.0);
    assert_eq!(
        transition,
        GrantTransition::Advance {
            from: AT + 5.0,
            version: prior.version,
        }
    );
    assert_eq!(m.bus.seq, before + 1, "one receipt write");
    assert_eq!(
        lost.changes,
        vec![Change {
            job: BUILD,
            from: Some((Phase::Settled, Some(1))),
            to: None,
        }]
    );
    let resident = m.bus.get(RECEIPTS, GRANTS_RECEIPT_KEY).unwrap();
    let version = resident.version;
    let published = m.bus.seq;
    for at in [AT + 10.0, AT + 20.0, AT + 30.0] {
        let (transition, replay) = m.publish(at);
        assert_eq!(transition, GrantTransition::Current { version });
        assert_eq!(replay, lost);
        assert_eq!(m.bus.seq, published, "a current replay writes nothing");
        assert_eq!(m.bus.get(RECEIPTS, GRANTS_RECEIPT_KEY).unwrap(), resident);
    }
    m.set_capacity(2, 2);
    let before = m.bus.seq;
    let (next, receipt) = m.publish(AT + 40.0);
    assert_eq!(
        next,
        GrantTransition::Advance {
            from: AT + 10.0,
            version
        }
    );
    assert_eq!(m.bus.seq, before + 1, "one receipt write");
    assert!(receipt.changes.is_empty(), "no repeated disappearance");

    // Equal accounting after either history; different recorded changes.
    let (_, direct) = omission(false);
    assert_eq!(direct.accounting, lost.accounting);
    assert_eq!(direct.digest, lost.digest);
    assert_eq!(
        direct.changes,
        vec![Change {
            job: BUILD,
            from: Some((Phase::Released, Some(1))),
            to: None,
        }]
    );
}

/// Current confirmation needs the resident version and bytes, not only the
/// digest. The observed-settlement receipt carries the direct omission's
/// digest: at the resident version it plans `Current` with its own changes,
/// but the direct omission's `Current` plan refuses its bytes. That plan also
/// refuses its own bytes rewritten under a new version, which a fresh plan
/// replays as `Current` at that version without writing.
#[test]
fn current_confirmation_needs_the_resident_version_and_bytes() {
    let (mut m, lost) = omission(false);
    let resident = m.bus.get(RECEIPTS, GRANTS_RECEIPT_KEY).unwrap();
    let snap = m.snapshot(AT + 20.0);
    let current = plan(&binding(), &snap, Some(&resident)).unwrap();
    assert_eq!(
        current.transition,
        GrantTransition::Current {
            version: resident.version
        }
    );
    assert_eq!(current.receipt, lost);
    assert_eq!(
        confirm(&current, &[], std::slice::from_ref(&resident)).unwrap(),
        lost
    );

    // Changed bytes at the resident version, under the same digest.
    let (s, observed) = omission(true);
    assert_eq!(observed.digest, lost.digest);
    let mut changed = resident.clone();
    changed.value = s.bus.get(RECEIPTS, GRANTS_RECEIPT_KEY).unwrap().value;
    assert_ne!(changed.value, resident.value);
    assert_eq!(
        confirm(&current, &[], std::slice::from_ref(&changed)).unwrap_err(),
        GrantError::ReadbackMismatch(GRANTS_RECEIPT_KEY.into())
    );
    let other = plan(&binding(), &snap, Some(&changed)).unwrap();
    assert_eq!(other.transition, current.transition);
    assert_eq!(other.receipt, observed);
    assert_ne!(other.receipt.changes, lost.changes);
    assert_eq!(
        confirm(&other, &[], std::slice::from_ref(&changed)).unwrap(),
        observed
    );

    // Identical bytes under a new version.
    let before = m.bus.seq;
    let same = resident.value.clone();
    m.bus.put(RECEIPTS, GRANTS_RECEIPT_KEY, same);
    let rewritten = m.bus.get(RECEIPTS, GRANTS_RECEIPT_KEY).unwrap();
    assert_eq!(rewritten.value, resident.value);
    assert!(rewritten.version > resident.version);
    assert_eq!(
        confirm(&current, &[], std::slice::from_ref(&rewritten)).unwrap_err(),
        GrantError::ReadbackMismatch(GRANTS_RECEIPT_KEY.into())
    );
    let (transition, replay) = m.publish(AT + 30.0);
    assert_eq!(
        transition,
        GrantTransition::Current {
            version: rewritten.version
        }
    );
    assert_eq!(replay, lost);
    assert_eq!(m.bus.seq, before + 1, "only the rewrite was written");
}

// ------------------------------------------------------------------- job bound

/// Grant fence of a job in the job-bound fixture.
fn bound_fence(id: u64) -> u64 {
    1_796_159_500 + id
}

/// One opted-in job is dispatched, granted, handed off and released, then
/// settled the way a scheduler that only ever puts rows settles it: the ticket
/// alone is rewritten, under each terminal state in turn. The launch row keeps
/// the grant's bytes and the custody row stays, so the job's complete group
/// remains in every later acquisition.
fn settled_job(m: &mut Model, id: u64) {
    m.dispatch(id, Some(AGENT_A), &build_uses());
    m.grant(id, 1, bound_fence(id));
    assert!(m.hand_off(id, 1_796_160_005));
    assert_eq!(m.release(id, 1_796_160_010, None), Outcome::Released);
    m.tickets.get_mut(&id).unwrap().state = TERMINAL[id as usize % TERMINAL.len()];
    m.write_ticket(id);
}

/// Host-attested census of the given running jobs.
fn census_of(ids: &[u64]) -> RunningCensus {
    RunningCensus {
        count: ids.len() as u64,
        keys_digest: running_keys_digest(ids.iter().map(|id| format!("ticket/{id}"))),
    }
}

/// Both accounting entry points over one acquisition; they must agree.
fn account_both(m: &Model, census: &RunningCensus) -> Result<GrantSnapshot, GrantError> {
    let acquisition = m.acquire(AT);
    let plain = account(&binding(), &acquisition);
    let censused = account_with_running_census(&binding(), &acquisition, census);
    assert_eq!(plain, censused, "both accounting entry points agree");
    plain
}

/// Both entry points accept `MAX_JOBS` distinct jobs read with all `rows`, each
/// counted once in the given phases whatever it occupies. Every settled job is
/// read with its custody row and with its grant's launch row, which settlement
/// left unchanged.
fn accepted_at_bound(
    m: &Model,
    census: &RunningCensus,
    rows: u64,
    phases: &[(Phase, usize)],
) -> GrantSnapshot {
    assert_eq!(
        m.acquire(AT).rows.len() as u64,
        rows,
        "the read hides no row"
    );
    let snap = account_both(m, census).unwrap();
    let a = &snap.accounting;
    check_invariants(a);
    assert_eq!(a.rows, rows);
    assert_eq!(a.jobs.len(), MAX_JOBS);
    let mut counted: BTreeMap<Phase, usize> = BTreeMap::new();
    for j in &a.jobs {
        *counted.entry(j.phase).or_default() += 1;
    }
    assert_eq!(counted, phases.iter().copied().collect::<BTreeMap<_, _>>());
    assert_eq!(a.agents.occupied_agent_slots, 0);
    assert_eq!(a.agents.free, 1);
    for j in a.jobs.iter().filter(|j| j.phase == Phase::Settled) {
        assert_eq!((j.generation, j.fence), (Some(1), Some(bound_fence(j.job))));
        assert!(j.handoff.is_some() && j.versions.custody.is_some());
        assert_eq!(j.releases, 1);
        let launch = m.bus.get(SCHED, &format!("launch/{}", j.job)).unwrap();
        assert_eq!(j.versions.launch, Some(launch.version));
        assert!(
            String::from_utf8(launch.value)
                .unwrap()
                .contains(r#""state":"running""#),
            "settlement left job {} with its grant's launch row",
            j.job
        );
    }
    snap
}

/// Rewriting an existing ticket at the bound adds no job. The read returns only
/// its new version, both entry points still accept, and the accounting digest
/// changes while no job changes phase.
fn rewrite_at_bound(m: &mut Model, census: &RunningCensus, before: &GrantSnapshot, id: u64) {
    let key = format!("ticket/{id}");
    let old = m.bus.get(SCHED, &key).unwrap();
    m.write_ticket(id);
    let new = m.bus.get(SCHED, &key).unwrap();
    assert_eq!(new.value, old.value, "the same ticket bytes");
    assert!(new.version > old.version);
    let after = account_both(m, census).unwrap();
    let (b, a) = (&before.accounting, &after.accounting);
    check_invariants(a);
    assert_eq!(a.jobs.len(), MAX_JOBS);
    assert_eq!(a.rows, b.rows, "one version per key");
    assert_eq!(b.job(id).unwrap().versions.ticket, old.version);
    assert_eq!(a.job(id).unwrap().versions.ticket, new.version);
    assert_ne!(a.rows_digest, b.rows_digest);
    assert_ne!(a.digest(), b.digest());
    let standing = |x: &Accounting| -> Vec<(u64, Phase, Option<u64>)> {
        x.jobs
            .iter()
            .map(|j| (j.job, j.phase, j.generation))
            .collect()
    };
    assert_eq!(standing(a), standing(b), "no job changes phase");
    assert!(changes(Some(b), a).is_empty());
}

/// One more distinct settled job, read with its complete group, refuses
/// through both entry points.
fn refused_past_bound(m: &mut Model, census: &RunningCensus, id: u64) {
    let rows = m.acquire(AT).rows.len();
    settled_job(m, id);
    assert_eq!(m.tickets.len(), MAX_JOBS + 1);
    assert_eq!(m.acquire(AT).rows.len(), rows + 3);
    assert_eq!(
        account_both(m, census).unwrap_err(),
        GrantError::TooManyJobs
    );
}

/// A scheduler that only ever puts rows keeps each settled job's ticket, launch
/// and custody rows, so settled jobs count toward the acquisition's job bound
/// as running work does. Both accounting entry points accept `MAX_JOBS`
/// distinct jobs whatever their phase or occupancy and refuse one more settled
/// job with `TooManyJobs`. Rewriting a ticket at the bound changes the
/// accounting digest and no phase. This pins the current bound only: it does
/// not decide whether a terminal group may leave the acquisition.
#[test]
fn max_jobs_counts_distinct_jobs_whatever_their_phase_or_occupancy() {
    assert_eq!(MAX_JOBS, 4096);
    let max = MAX_JOBS as u64;

    // Every job settled: no agent slot is occupied.
    let mut m = Model::new(1);
    for id in 1..=max {
        settled_job(&mut m, id);
    }
    let census = census_of(&[]);
    let settled = accepted_at_bound(&m, &census, 3 * max, &[(Phase::Settled, MAX_JOBS)]);
    rewrite_at_bound(&mut m, &census, &settled, 1);
    refused_past_bound(&mut m, &census, max + 1);

    // Settled jobs beside one released and one waiting job.
    let (released, waiting) = (max - 1, max);
    let mut m = Model::new(1);
    for id in 1..released {
        settled_job(&mut m, id);
    }
    m.dispatch(released, Some(AGENT_B), &build_uses());
    m.grant(released, 1, bound_fence(released));
    assert!(m.hand_off(released, 1_796_160_005));
    assert_eq!(m.release(released, 1_796_160_010, None), Outcome::Released);
    m.dispatch(waiting, Some(AGENT_B), &build_uses());
    let census = census_of(&[released]);
    let mixed = accepted_at_bound(
        &m,
        &census,
        3 * (max - 2) + 3 + 2,
        &[
            (Phase::Released, 1),
            (Phase::Waiting, 1),
            (Phase::Settled, MAX_JOBS - 2),
        ],
    );
    assert_eq!(mixed.accounting.retained_compute_grants, 1);
    rewrite_at_bound(&mut m, &census, &mixed, released);
    refused_past_bound(&mut m, &census, max + 1);
}

// ------------------------------------------------------------ terminal custody

#[test]
fn terminal_tickets_still_require_matching_custody() {
    // Settlement may update the ticket alone or both ticket and launch.
    // Keep a running peer so its valid census cannot mask bad terminal custody.
    let census = census_of(&[SECOND]);
    for state in TERMINAL {
        for update_launch in [false, true] {
            let mut m = released_model();
            m.dispatch(SECOND, None, &build_uses());
            m.grant(SECOND, 1, 12);
            if update_launch {
                m.settle(BUILD, state);
            } else {
                m.tickets.get_mut(&BUILD).unwrap().state = state;
                m.write_ticket(BUILD);
            }
            let valid = account_both(&m, &census).unwrap();
            assert_eq!(valid.accounting.job(BUILD).unwrap().phase, Phase::Settled);
            assert_eq!(valid.accounting.job(SECOND).unwrap().phase, Phase::Plain);

            // Change one ticket field at a time, leaving the custody row intact.
            let ticket = m.tickets[&BUILD].clone();
            let uses = &mut m.tickets.get_mut(&BUILD).unwrap().uses;
            uses.iter_mut().find(|(name, _)| *name == "cpu").unwrap().1 += 1.0;
            m.write_ticket(BUILD);
            assert_eq!(
                account_both(&m, &census).unwrap_err(),
                GrantError::OriginalChanged { job: BUILD },
                "{state}, update_launch={update_launch}"
            );

            m.tickets.insert(BUILD, ticket);
            m.tickets.get_mut(&BUILD).unwrap().opt = Some(AGENT_B);
            m.write_ticket(BUILD);
            assert_eq!(
                account_both(&m, &census).unwrap_err(),
                GrantError::RequesterMismatch { job: BUILD },
                "{state}, update_launch={update_launch}"
            );
        }
    }
}

/// Settlement leaves the retained custody row beside its terminal ticket, and
/// both accounting entry points still check the pair. A custody release filed
/// with another share refuses with `ShareMismatch`, and custody whose ticket
/// was not read refuses with `GhostCustody`, in every terminal state, whether
/// settlement rewrote only the ticket or both ticket and launch, with no
/// running demand or beside a running peer whose census is valid.
#[test]
fn terminal_custody_refuses_another_released_share_or_an_unread_ticket() {
    let filed = format!(r#""released":{{"agent":{U}}}"#);
    let other = format!(r#""released":{{"agent":{U},"cpu":{U}}}"#);
    for peer in [false, true] {
        let census = if peer {
            census_of(&[SECOND])
        } else {
            census_of(&[])
        };
        for state in TERMINAL {
            for update_launch in [false, true] {
                let case = format!("{state}, update_launch={update_launch}, peer={peer}");
                let settled = || {
                    let mut m = released_model();
                    if peer {
                        m.dispatch(SECOND, None, &build_uses());
                        m.grant(SECOND, 1, 12);
                    }
                    if update_launch {
                        m.settle(BUILD, state);
                    } else {
                        m.tickets.get_mut(&BUILD).unwrap().state = state;
                        m.write_ticket(BUILD);
                    }
                    m
                };

                let m = settled();
                let valid = account_both(&m, &census).unwrap();
                let a = &valid.accounting;
                check_invariants(a);
                let job = a.job(BUILD).unwrap();
                assert_eq!(job.phase, Phase::Settled, "{case}");
                assert_eq!(job.releases, 1, "{case}");
                let custody = m.bus.get(SCHED, "grant-row/7").unwrap();
                assert_eq!(job.versions.custody, Some(custody.version), "{case}");
                assert_eq!(
                    a.job(SECOND).map(|j| j.phase),
                    peer.then_some(Phase::Plain),
                    "{case}"
                );
                assert_eq!(a.agents.occupied_agent_slots, u64::from(peer), "{case}");

                // The custody release names a share other than the custody row's.
                let mut m = settled();
                let text = custody_text(&m);
                let misfiled = text.replace(&filed, &other);
                assert_ne!(misfiled, text);
                set(&mut m, "grant-row/7", &misfiled);
                assert_eq!(
                    account_both(&m, &census).unwrap_err(),
                    GrantError::ShareMismatch { job: BUILD },
                    "{case}"
                );

                // Custody remains while its terminal ticket was not read.
                let mut m = settled();
                m.bus.kv.remove(&(SCHED.into(), "ticket/7".into()));
                assert_eq!(
                    account_both(&m, &census).unwrap_err(),
                    GrantError::GhostCustody { job: BUILD },
                    "{case}"
                );
            }
        }
    }
}

#[test]
fn retained_settled_custody_version_fences_receipt_publication() {
    let mut m = Model::new(1);
    settled_job(&mut m, BUILD);
    let census = census_of(&[]);
    let key = format!("grant-row/{BUILD}");
    let before = account_both(&m, &census).unwrap();
    let job = before.accounting.job(BUILD).unwrap();
    assert_eq!(job.phase, Phase::Settled);
    assert!(job.charged.is_empty());
    let old = m.bus.get(SCHED, &key).unwrap();
    assert_eq!(job.versions.custody, Some(old.version));
    let stale = plan(&binding(), &before, None).unwrap();
    assert!(stale.guards.contains(&Guard {
        namespace: SCHED.into(),
        key: key.clone(),
        expected: Expected::Version(old.version),
    }));

    // Only the version of the retained custody row changes.
    m.write_custody(BUILD);
    let new = m.bus.get(SCHED, &key).unwrap();
    assert_eq!(new.value, old.value);
    assert!(new.version > old.version);
    let seq = m.bus.seq;
    assert_eq!(
        m.bus.commit(&stale.guards, &stale.puts),
        Err("guard conflict")
    );
    assert_eq!(m.bus.seq, seq);
    assert!(m.bus.get(RECEIPTS, GRANTS_RECEIPT_KEY).is_none());

    let after = account_both(&m, &census).unwrap();
    let mut expected = job.clone();
    expected.versions.custody = Some(new.version);
    assert_eq!(after.accounting.job(BUILD), Some(&expected));
    assert_ne!(before.accounting.digest(), after.accounting.digest());
    assert!(changes(Some(&before.accounting), &after.accounting).is_empty());
    let (transition, receipt) = m.publish(AT);
    assert_eq!(transition, GrantTransition::Initial);
    assert_eq!(receipt.accounting, after.accounting);
    assert_eq!(m.bus.seq, seq + 1);
}

// ------------------------------------------------------ acquisition membership
//
// These controls describe the current read-sequence guarantee. A successful
// commit alone does not establish that all current jobs were accounted.

/// Pass time of the receipt left resident for an `Advance` publication.
const RESIDENT_AT: f64 = AT - 10.0;

/// Job 7 granted on two agent slots. With `advance`, a receipt published while
/// job 7 was still waiting stays resident, so every later plan replaces it at
/// its version; otherwise every later plan creates the first receipt.
fn membership_fixture(advance: bool) -> Model {
    let mut m = Model::new(2);
    m.dispatch(BUILD, Some(AGENT_A), &build_uses());
    if advance {
        assert_eq!(m.publish(RESIDENT_AT).0, GrantTransition::Initial);
    }
    m.grant(BUILD, 1, 11);
    m
}

/// Plans a snapshot against the model's resident receipt. `Initial` guards the
/// receipt key as absent and `Advance` guards the resident version; every
/// other guard comes from the acquisition alone.
fn membership_plan(m: &Model, snap: &GrantSnapshot, advance: bool) -> GrantPlan {
    let prior = m.bus.get(RECEIPTS, GRANTS_RECEIPT_KEY);
    assert_eq!(prior.is_some(), advance, "resident only when advancing");
    let p = plan(&binding(), snap, prior.as_ref()).unwrap();
    let (transition, expected) = match &prior {
        None => (GrantTransition::Initial, Expected::Absent),
        Some(r) => (
            GrantTransition::Advance {
                from: RESIDENT_AT,
                version: r.version,
            },
            Expected::Version(r.version),
        ),
    };
    assert_eq!(p.transition, transition);
    assert_eq!(
        p.guards[0],
        Guard {
            namespace: RECEIPTS.into(),
            key: GRANTS_RECEIPT_KEY.into(),
            expected,
        }
    );
    p
}

/// The plan commits at the next version and its readback confirms.
fn confirm_membership_plan(m: &mut Model, p: &GrantPlan) {
    let seq = m.bus.seq;
    let versions = m.bus.commit(&p.guards, &p.puts).unwrap();
    assert_eq!(versions, vec![seq + 1]);
    let row = m.bus.get(RECEIPTS, GRANTS_RECEIPT_KEY).unwrap();
    assert_eq!(confirm(p, &versions, &[row]).unwrap(), p.receipt);
}

/// The plan conflicts, writes nothing and leaves any resident receipt as it was.
fn conflict_membership_plan(m: &mut Model, p: &GrantPlan) {
    let seq = m.bus.seq;
    let resident = m.bus.get(RECEIPTS, GRANTS_RECEIPT_KEY);
    assert_eq!(m.bus.commit(&p.guards, &p.puts), Err("guard conflict"));
    assert_eq!(m.bus.seq, seq);
    assert_eq!(m.bus.get(RECEIPTS, GRANTS_RECEIPT_KEY), resident);
}

/// Two hosts read identical scheduler rows at one read sequence, and both
/// selections pass the same running census because job 8 is still waiting.
/// Only the full selection guards job 8's ticket and launch. Unchanged, both
/// plans publish. Once job 8 starts, the full plan conflicts while the reduced
/// plan still publishes its earlier snapshot: it reports one occupied agent
/// slot where fresh accounting finds two. Both hold whether the plan creates
/// the first receipt or advances a resident one.
#[test]
fn waiting_job_membership_changes_which_grants_conflict() {
    for advance in [false, true] {
        for grant_after_read in [false, true] {
            let case = format!("advance={advance}, grant_after_read={grant_after_read}");
            let mut m = membership_fixture(advance);
            m.dispatch(SECOND, Some(AGENT_B), &build_uses());
            let mut other = membership_fixture(advance);
            other.dispatch(SECOND, Some(AGENT_B), &build_uses());
            assert_eq!(m.bus.kv, other.bus.kv);
            let full = m.acquire(AT);
            let mut reduced = other.acquire(AT);
            assert_eq!(full.read_seq, reduced.read_seq);
            let ticket = format!("ticket/{SECOND}");
            let launch = format!("launch/{SECOND}");
            reduced.rows.retain(|r| r.key != ticket && r.key != launch);
            assert_eq!(full.rows.len(), reduced.rows.len() + 2);
            let census = census_of(&[BUILD]);
            let read = |a| account_with_running_census(&binding(), a, &census).unwrap();
            let all = read(&full);
            let subset = read(&reduced);
            assert_eq!(all.accounting.agents, subset.accounting.agents);
            assert_eq!(all.accounting.job(SECOND).unwrap().phase, Phase::Waiting);
            assert!(subset.accounting.job(SECOND).is_none());
            let guarded = membership_plan(&m, &all, advance);
            let partial = membership_plan(&other, &subset, advance);
            for key in [ticket, launch] {
                let g = Guard {
                    namespace: SCHED.into(),
                    expected: Expected::Version(m.bus.get(SCHED, &key).unwrap().version),
                    key,
                };
                assert!(guarded.guards.contains(&g), "{case}");
                assert!(!partial.guards.contains(&g), "{case}");
            }
            if grant_after_read {
                m.grant(SECOND, 1, 22);
                other.grant(SECOND, 1, 22);
                assert_eq!(m.bus.kv, other.bus.kv);
                conflict_membership_plan(&mut m, &guarded);
            } else {
                confirm_membership_plan(&mut m, &guarded);
            }
            confirm_membership_plan(&mut other, &partial);
            if grant_after_read {
                let now = account_both(&other, &census_of(&[BUILD, SECOND])).unwrap();
                assert_eq!(now.accounting.agents.occupied_agent_slots, 2, "{case}");
                assert_eq!(
                    partial.receipt.accounting.agents.occupied_agent_slots, 1,
                    "{case}"
                );
                assert!(partial.receipt.accounting.job(SECOND).is_none(), "{case}");
            }
        }
    }
}

/// A plan guards capacity and the rows its acquisition read, never a key it
/// did not see. A new running job, a first custody row for a represented job
/// and a first launch row for a waiting job each change fresh accounting, yet
/// the earlier plan still publishes its snapshot; a capacity change conflicts
/// and writes nothing. Both hold whether the plan creates the first receipt or
/// advances a resident one. This pins the current guarantee only: it does not
/// decide whether publication must establish commit-time membership.
#[test]
fn newly_created_rows_are_outside_the_original_grant_guards() {
    for advance in [false, true] {
        for case in ["new job", "first custody", "first launch", "capacity"] {
            let mut m = membership_fixture(advance);
            let launch = (SCHED.to_string(), format!("launch/{SECOND}"));
            if case == "first launch" {
                m.dispatch(SECOND, None, &build_uses());
                assert!(m.bus.kv.remove(&launch).is_some());
            }
            let census = census_of(&[BUILD]);
            let before = account_both(&m, &census).unwrap();
            let p = membership_plan(&m, &before, advance);
            match case {
                "new job" => {
                    m.dispatch(SECOND, None, &build_uses());
                    m.grant(SECOND, 1, 22);
                }
                "first custody" => assert!(m.hand_off(BUILD, 1_796_160_005)),
                "first launch" => m.write_launch(SECOND),
                "capacity" => {
                    m.set_capacity(2, 3);
                    conflict_membership_plan(&mut m, &p);
                    continue;
                }
                _ => unreachable!(),
            }
            let current = if case == "new job" {
                census_of(&[BUILD, SECOND])
            } else {
                census
            };
            let after = account_both(&m, &current).unwrap();
            assert_ne!(
                before.accounting.rows_digest, after.accounting.rows_digest,
                "{case}, advance={advance}"
            );
            confirm_membership_plan(&mut m, &p);
            assert_eq!(p.receipt.accounting, before.accounting);
        }
    }
}

// ------------------------------------------------------- running census origin
//
// A running census is compared with the running tickets an acquisition
// reached. It refuses a job lost after the expected keys were fixed, yet a
// census derived from the same incomplete selection agrees with it. These
// controls pin the current guarantee only: they do not decide who supplies an
// independent census or whether such an omission may be published.

/// A census derived after the same omission can agree with balanced but
/// incomplete accounting. The expected keys must survive the selection.
#[test]
fn shared_omission_can_hide_a_charged_job_at_one_read_sequence() {
    let mut m = membership_fixture(false);
    m.dispatch(SECOND, Some(AGENT_B), &build_uses());
    m.grant(SECOND, 1, 22);
    let full = m.acquire(AT);
    let expected = census_of(&[BUILD, SECOND]);
    let checked = |a, c| account_with_running_census(&binding(), a, c);
    let complete = checked(&full, &expected).unwrap();
    check_invariants(&complete.accounting);
    assert_eq!(complete.accounting.agents.occupied_agent_slots, 2);
    assert_eq!(complete.accounting.agents.free, 0);
    assert_eq!(complete.accounting.measured["cpu"], 8 * U);

    let mut subset = full.clone();
    let ticket = format!("ticket/{SECOND}");
    let launch = format!("launch/{SECOND}");
    subset
        .rows
        .retain(|row| row.key != ticket && row.key != launch);
    assert_eq!(subset.rows.len() + 2, full.rows.len());
    assert_eq!(
        checked(&subset, &expected).unwrap_err(),
        GrantError::RunningCensusMismatch {
            expected_count: 2,
            observed_count: 1
        }
    );

    // Both tickets in this fixture are running. Recounting just the selected
    // ticket rows loses the independent check even though the clock is unchanged.
    let keys: Vec<_> = subset
        .rows
        .iter()
        .filter(|row| row.key.starts_with("ticket/"))
        .map(|row| row.key.as_str())
        .collect();
    let recounted = RunningCensus {
        count: keys.len() as u64,
        keys_digest: running_keys_digest(&keys),
    };
    assert_eq!(recounted, census_of(&[BUILD]));
    let partial = checked(&subset, &recounted).unwrap();
    assert_eq!(partial, account(&binding(), &subset).unwrap());
    assert_eq!(partial.read_seq, complete.read_seq);
    assert_eq!(partial.at, complete.at);
    check_invariants(&partial.accounting);
    assert!(partial.accounting.job(SECOND).is_none());
    assert_eq!(partial.accounting.agents.occupied_agent_slots, 1);
    assert_eq!(partial.accounting.agents.free, 1);
    assert_eq!(partial.accounting.measured["cpu"], 4 * U);
}

#[test]
fn running_census_checks_count_and_key_digest_independently() {
    let m = membership_fixture(false);
    let rows = m.acquire(AT);
    let expected = census_of(&[BUILD]);
    let checked = |c: &RunningCensus| account_with_running_census(&binding(), &rows, c);
    assert_eq!(
        checked(&expected).unwrap(),
        account(&binding(), &rows).unwrap()
    );

    let wrong_key = census_of(&[SECOND]);
    assert_eq!(wrong_key.count, expected.count);
    assert_ne!(wrong_key.keys_digest, expected.keys_digest);
    assert_eq!(
        checked(&wrong_key).unwrap_err(),
        GrantError::RunningCensusMismatch {
            expected_count: 1,
            observed_count: 1
        }
    );

    let wrong_count = RunningCensus {
        count: 2,
        ..expected
    };
    assert_eq!(
        checked(&wrong_count).unwrap_err(),
        GrantError::RunningCensusMismatch {
            expected_count: 2,
            observed_count: 1
        }
    );
}

#[test]
fn running_census_includes_released_compute_even_when_slot_totals_match() {
    let mut m = released_model();
    m.dispatch(10, None, &build_uses());
    m.grant(10, 1, 22);
    let all = m.acquire(AT);
    // Independent SHA-256 of ["ticket/10","ticket/7"] in lexical key order.
    // Job 7 released its agent unit but its payload still holds compute.
    let expected = RunningCensus {
        count: 2,
        keys_digest: "02d97f902af6aad0031e3073f28b22dcc896c366d7a48b13b6f2017a0f83d462".into(),
    };
    assert_eq!(
        running_keys_digest(["ticket/7", "ticket/10", "ticket/7"]),
        expected.keys_digest
    );
    let full = account_with_running_census(&binding(), &all, &expected).unwrap();
    let a = &full.accounting;
    assert_eq!(a.job(BUILD).unwrap().phase, Phase::Released);
    assert_eq!(a.retained_compute_grants, 1);
    assert_eq!(a.agents.sleeping_handed_off_agents, 1);

    let mut partial = all.clone();
    partial
        .rows
        .retain(|r| !matches!(r.key.as_str(), "ticket/7" | "launch/7" | "grant-row/7"));
    assert_eq!(all.rows.len(), partial.rows.len() + 3);
    assert_eq!(
        account_with_running_census(&binding(), &partial, &expected).unwrap_err(),
        GrantError::RunningCensusMismatch {
            expected_count: 2,
            observed_count: 1,
        }
    );

    // If the host loses job 7 from both inputs, the two subsets agree.
    let subset = account_with_running_census(&binding(), &partial, &census_of(&[10])).unwrap();
    assert_eq!(full.read_seq, subset.read_seq);
    let b = &subset.accounting;
    assert_eq!(a.agents.occupied_agent_slots, b.agents.occupied_agent_slots);
    assert_eq!(a.agents.free, b.agents.free);
    assert_eq!(b.agents.sleeping_handed_off_agents, 0);
    assert_eq!(b.retained_compute_grants, 0);
    assert_eq!(a.measured["cpu"] - b.measured["cpu"], 4 * U);
    assert_eq!(a.measured["mem"] - b.measured["mem"], 2 * U);
}

/// A host that loses a charged job from both its rows and its census
/// publishes the understated accounting. Whether the plan creates the first
/// receipt or advances a resident one, it guards none of the lost job's rows,
/// then commits and confirms one occupied agent slot at the read sequence where
/// the complete read finds two. A later complete acquisition, checked against
/// the complete census, advances that receipt and restores the job, after
/// which the understated plan cannot land again.
#[test]
fn initial_and_advance_receipts_confirm_shared_omission_until_complete_acquisition() {
    for advance in [false, true] {
        let case = format!("advance={advance}");
        let mut m = membership_fixture(advance);
        m.dispatch(SECOND, Some(AGENT_B), &build_uses());
        m.grant(SECOND, 1, 22);
        let expected = census_of(&[BUILD, SECOND]);
        let full = m.acquire(AT);
        let complete = account_with_running_census(&binding(), &full, &expected).unwrap();
        check_invariants(&complete.accounting);
        assert_eq!(complete.accounting.agents.occupied_agent_slots, 2);

        // Job 8 leaves the rows and the census together.
        let ticket = format!("ticket/{SECOND}");
        let launch = format!("launch/{SECOND}");
        let mut reduced = full.clone();
        reduced.rows.retain(|r| r.key != ticket && r.key != launch);
        assert_eq!(full.rows.len(), reduced.rows.len() + 2);
        assert_eq!(
            account_with_running_census(&binding(), &reduced, &expected).unwrap_err(),
            GrantError::RunningCensusMismatch {
                expected_count: 2,
                observed_count: 1,
            },
            "{case}"
        );
        let understated =
            account_with_running_census(&binding(), &reduced, &census_of(&[BUILD])).unwrap();
        check_invariants(&understated.accounting);
        assert_eq!(understated.read_seq, complete.read_seq);

        let p = membership_plan(&m, &understated, advance);
        assert!(
            p.guards.iter().all(|g| g.key != ticket && g.key != launch),
            "{case}"
        );
        confirm_membership_plan(&mut m, &p);
        let resident = m.bus.get(RECEIPTS, GRANTS_RECEIPT_KEY).unwrap();
        let receipt = GrantReceipt::parse(&resident.value).unwrap();
        assert_eq!(receipt, p.receipt, "{case}");
        assert_eq!(receipt.read_seq, full.read_seq);
        assert_eq!(receipt.accounting, understated.accounting);
        assert_eq!(
            receipt.changes,
            vec![Change {
                job: BUILD,
                from: advance.then_some((Phase::Waiting, None)),
                to: Some((Phase::Foreground, Some(1))),
            }],
            "{case}"
        );
        let a = &receipt.accounting;
        assert!(a.job(SECOND).is_none(), "{case}");
        assert_eq!(a.agents.occupied_agent_slots, 1, "{case}");
        assert_eq!(a.agents.free, 1, "{case}");
        assert_eq!(a.measured["cpu"], 4 * U, "{case}");

        // A complete acquisition after that commit restores job 8.
        let fresh = m.acquire(AT + 10.0);
        assert!(fresh.read_seq > full.read_seq);
        let corrected = account_with_running_census(&binding(), &fresh, &expected).unwrap();
        assert_eq!(corrected.accounting, complete.accounting, "{case}");
        let fix = plan(&binding(), &corrected, Some(&resident)).unwrap();
        assert_eq!(
            fix.transition,
            GrantTransition::Advance {
                from: AT,
                version: resident.version,
            },
            "{case}"
        );
        assert_eq!(fix.receipt.previous, Some(resident.version));
        assert_eq!(
            fix.receipt.changes,
            vec![Change {
                job: SECOND,
                from: None,
                to: Some((Phase::Foreground, Some(1))),
            }],
            "{case}"
        );
        confirm_membership_plan(&mut m, &fix);
        let a = &fix.receipt.accounting;
        assert_eq!(a.agents.occupied_agent_slots, 2, "{case}");
        assert_eq!(a.agents.free, 0, "{case}");
        assert_eq!(a.measured["cpu"], 8 * U, "{case}");
        conflict_membership_plan(&mut m, &p);
    }
}

// External capacity is already in encoded units. Only agent quantities
// must be whole slots, so memory can reach the exact encoding boundary.
fn summed_memory_model(external: u64) -> Model {
    let mut m = Model::new(2);
    set_external_memory(&mut m, external, 2);
    m.dispatch(BUILD, None, &[("cpu", 1.0), ("mem", 3_000_000.0)]);
    m.grant(BUILD, 1, 11);
    m
}

fn set_external_memory(m: &mut Model, external: u64, generation: u64) {
    let cap = format!(
        r#"{{"schema":"lineup.capacity-cut.v1","generation":{generation},"valid_until":1796170000,"installed":{{"agent":{},"cpu":{},"mem":{}}},"external":{{"agent":0,"cpu":0,"mem":{external}}},"ram_budget":32768,"reserve_after":30}}"#,
        2 * U,
        12 * U,
        4_000_000 * U
    );
    m.bus.put(SCHED, "meta/ranked-capacity", cap);
}

#[test]
fn whole_memory_oversubscription_replays_and_the_next_whole_unit_overflows() {
    let census = census_of(&[BUILD]);
    let mut m = summed_memory_model(1_194_303 * U);
    let snapshot = account_both(&m, &census).unwrap();
    let a = &snapshot.accounting;
    assert_eq!(a.original_demand["mem"], 3_000_000 * U);
    assert_eq!(a.external["mem"], 1_194_303 * U);
    assert_eq!(a.measured["mem"], 4_294_966_272);
    assert_eq!(a.oversubscribed, ["mem"]);
    let (transition, receipt) = m.publish(AT);
    assert_eq!(transition, GrantTransition::Initial);
    assert_eq!(receipt.accounting, *a);
    let version = m.bus.get(RECEIPTS, GRANTS_RECEIPT_KEY).unwrap().version;
    let seq = m.bus.seq;
    assert_eq!(
        m.publish(AT + 1.0),
        (GrantTransition::Current { version }, receipt)
    );
    assert_eq!(m.bus.seq, seq);

    // An otherwise identical first acquisition cannot produce a writing plan.
    let over = summed_memory_model(1_194_304 * U);
    assert_eq!(
        account_both(&over, &census).unwrap_err(),
        GrantError::Overflow
    );
    assert!(over.bus.get(RECEIPTS, GRANTS_RECEIPT_KEY).is_none());
}

#[test]
fn exact_memory_limit_round_trips_and_one_more_unit_preserves_the_receipt() {
    let census = census_of(&[BUILD]);
    let max = u64::from(u32::MAX);
    let external = max - 3_000_000 * U;
    let mut m = summed_memory_model(external - 1);
    let (_, first) = m.publish(AT - 1.0);
    assert_eq!(first.accounting.measured["mem"], max - 1);
    let prior = m.bus.get(RECEIPTS, GRANTS_RECEIPT_KEY).unwrap();
    set_external_memory(&mut m, external, 3);
    let exact = account_both(&m, &census).unwrap();
    assert_eq!(exact.accounting.measured["mem"], max);
    assert_eq!(exact.accounting.oversubscribed, ["mem"]);
    let (transition, receipt) = m.publish(AT);
    assert_eq!(
        transition,
        GrantTransition::Advance {
            from: AT - 1.0,
            version: prior.version
        }
    );
    assert_eq!(receipt.accounting, exact.accounting);
    let saved = m.bus.get(RECEIPTS, GRANTS_RECEIPT_KEY).unwrap();
    let version = saved.version;
    let seq = m.bus.seq;
    assert_eq!(
        m.publish(AT + 1.0),
        (GrantTransition::Current { version }, receipt.clone())
    );
    assert_eq!(m.bus.seq, seq);

    set_external_memory(&mut m, external + 1, 4);
    assert_eq!(account_both(&m, &census).unwrap_err(), GrantError::Overflow);
    let resident = m.bus.get(RECEIPTS, GRANTS_RECEIPT_KEY).unwrap();
    assert_eq!(resident, saved);
    assert_eq!(GrantReceipt::parse(&resident.value).unwrap(), receipt);

    // Once the sum is encodable again the same predecessor still permits an advance.
    set_external_memory(&mut m, external - 1, 5);
    let (next, recovered) = m.publish(AT + 2.0);
    assert_eq!(next, GrantTransition::Advance { from: AT, version });
    assert_eq!(recovered.accounting.measured["mem"], max - 1);
}

// Vary one record version at a time with a valid, fixed read sequence.
// These synthetic API inputs do not assume a store can return a row newer
// than its read sequence.
#[test]
fn grant_source_versions_must_round_trip_before_a_put_is_planned() {
    const LIMIT: u64 = 1 << 53;
    let m = released_model();
    let b = binding();
    let census = census_of(&[BUILD]);
    for key in [
        "meta/ranked-capacity",
        "ticket/7",
        "launch/7",
        "grant-row/7",
    ] {
        for version in [LIMIT, LIMIT + 1] {
            let mut a = m.acquire(AT);
            a.read_seq = LIMIT;
            let row = a
                .capacity
                .iter_mut()
                .chain(a.rows.iter_mut())
                .find(|r| r.key == key)
                .unwrap();
            row.version = version;
            let snap = account_with_running_census(&b, &a, &census).unwrap();
            assert_eq!(account(&b, &a).unwrap(), snap);
            let job = snap.accounting.job(BUILD).unwrap();
            let observed = match key {
                "meta/ranked-capacity" => snap.accounting.capacity_version,
                "ticket/7" => job.versions.ticket,
                "launch/7" => job.versions.launch.unwrap(),
                "grant-row/7" => job.versions.custody.unwrap(),
                _ => unreachable!(),
            };
            assert_eq!(observed, version);
            let result = plan(&b, &snap, None);
            if version > LIMIT {
                assert_eq!(
                    result.unwrap_err(),
                    GrantError::MalformedReceipt("receipt accounting"),
                    "{key}"
                );
                continue;
            }
            let p = result.unwrap();
            assert_eq!(p.transition, GrantTransition::Initial);
            assert!(p.guards.contains(&Guard {
                namespace: SCHED.into(),
                key: key.into(),
                expected: Expected::Version(version)
            }));
            assert_eq!(p.puts.len(), 1);
            let parsed = GrantReceipt::parse(&p.puts[0].value).unwrap();
            assert_eq!(parsed, p.receipt);
            assert_eq!(parsed.accounting, snap.accounting);
        }
    }
}

// Keep prior receipt bytes fixed. Its store version is readback metadata
// on Current, but an Advance must encode it as the predecessor.
#[test]
fn current_can_confirm_a_resident_version_too_large_for_advance() {
    const LIMIT: u64 = 1 << 53;
    let mut m = released_model();
    let b = binding();
    let (_, initial) = m.publish(AT);
    let original = m.bus.get(RECEIPTS, GRANTS_RECEIPT_KEY).unwrap();
    let unchanged = m.snapshot(AT + 1.0);
    m.set_capacity(2, 2);
    let changed = m.snapshot(AT + 2.0);
    assert_ne!(changed.accounting.digest(), initial.digest);
    for version in [LIMIT, LIMIT + 1] {
        let mut resident = original.clone();
        resident.version = version;
        let current = plan(&b, &unchanged, Some(&resident)).unwrap();
        assert_eq!(current.transition, GrantTransition::Current { version });
        assert!(current.puts.is_empty());
        assert!(current.transaction(None).is_none());
        assert_eq!(
            confirm(&current, &[], std::slice::from_ref(&resident)).unwrap(),
            initial
        );
        let mut wrong = resident.clone();
        wrong.version = if version == LIMIT { LIMIT + 1 } else { LIMIT };
        assert_eq!(
            confirm(&current, &[], &[wrong]).unwrap_err(),
            GrantError::ReadbackMismatch(GRANTS_RECEIPT_KEY.into())
        );

        let result = plan(&b, &changed, Some(&resident));
        if version > LIMIT {
            assert_eq!(
                result.unwrap_err(),
                GrantError::MalformedReceipt("receipt previous version is invalid")
            );
            continue;
        }
        let advance = result.unwrap();
        assert_eq!(
            advance.transition,
            GrantTransition::Advance { from: AT, version }
        );
        assert_eq!(advance.puts.len(), 1);
        let parsed = GrantReceipt::parse(&advance.puts[0].value).unwrap();
        assert_eq!(parsed.previous, Some(version));
        assert_eq!(parsed, advance.receipt);
        assert_eq!(parsed.accounting, changed.accounting);
    }
}

// With one shared sequence, a valid read can publish just beyond the
// encoding limit. Reusing that read differs from taking a new one.
#[test]
fn receipt_commit_crossing_the_read_limit_preserves_the_last_valid_snapshot() {
    const LIMIT: u64 = 1 << 53;
    let mut m = released_model();
    let b = binding();
    let (_, first) = m.publish(AT);
    let prior = m.bus.get(RECEIPTS, GRANTS_RECEIPT_KEY).unwrap();
    m.bus.seq = LIMIT - 1;
    m.set_capacity(2, 2);
    let cut = m.snapshot(AT + 1.0);
    assert_eq!(cut.read_seq, LIMIT);
    assert_eq!(cut.accounting.capacity_version, LIMIT);
    let (transition, next) = m.publish(AT + 1.0);
    assert_eq!(
        transition,
        GrantTransition::Advance {
            from: first.at,
            version: prior.version
        }
    );
    let row = m.bus.get(RECEIPTS, GRANTS_RECEIPT_KEY).unwrap();
    assert_eq!(row.version, LIMIT + 1);
    assert_eq!(GrantReceipt::parse(&row.value).unwrap(), next);
    let replay = plan(&b, &cut, Some(&row)).unwrap();
    assert_eq!(
        replay.transition,
        GrantTransition::Current {
            version: row.version
        }
    );
    assert!(replay.puts.is_empty());
    assert_eq!(confirm(&replay, &[], &[row]).unwrap(), next);
    let fresh = m.acquire(AT + 2.0);
    assert_eq!(fresh.read_seq, LIMIT + 1);
    assert_eq!(
        account(&b, &fresh).unwrap_err(),
        GrantError::InvalidReadSequence
    );
    assert_eq!(
        account_with_running_census(&b, &fresh, &census_of(&[BUILD])).unwrap_err(),
        GrantError::InvalidReadSequence
    );
}

#[test]
fn advance_confirmation_distinguishes_adjacent_versions_at_the_read_limit() {
    const LIMIT: u64 = 1 << 53;
    let mut m = Model::new(1);
    m.publish(AT);
    let original = m.bus.get(RECEIPTS, GRANTS_RECEIPT_KEY).unwrap();

    // Rewriting the unchanged receipt after a capacity change places its
    // version at the last valid read sequence on the same bus.
    m.bus.seq = LIMIT - 2;
    m.set_capacity(2, 2);
    m.bus.put(RECEIPTS, GRANTS_RECEIPT_KEY, original.value);
    let prior = m.bus.get(RECEIPTS, GRANTS_RECEIPT_KEY).unwrap();
    assert_eq!(prior.version, LIMIT);
    let snap = m.snapshot(AT + 1.0);
    let p = plan(&binding(), &snap, Some(&prior)).unwrap();
    assert_eq!(
        p.transition,
        GrantTransition::Advance {
            from: AT,
            version: LIMIT
        }
    );
    assert_eq!(p.receipt.previous, Some(LIMIT));

    let committed = m.bus.commit(&p.guards, &p.puts).unwrap();
    assert_eq!(committed, [LIMIT + 1]);
    let mut row = m.bus.get(RECEIPTS, GRANTS_RECEIPT_KEY).unwrap();
    assert_eq!(
        confirm(&p, &committed, std::slice::from_ref(&row)).unwrap(),
        p.receipt
    );

    // These versions coincide as f64. Matching bytes still require the
    // exact committed version, and that version must exceed the predecessor.
    row.version = LIMIT;
    assert_eq!(
        confirm(&p, &committed, std::slice::from_ref(&row)).unwrap_err(),
        GrantError::ReadbackMismatch(GRANTS_RECEIPT_KEY.into())
    );
    assert_eq!(
        confirm(&p, &[LIMIT], &[row]).unwrap_err(),
        GrantError::CommitMismatch
    );
}

// Keep the ticket unplanned in both wire forms. Only the launch carries
// the reservation when the second half of each comparison runs.
fn unplanned_ticket_marker(m: &mut Model, omit: bool) {
    let ticket = ticket_text(m);
    let marker = r#""plan_reservation_id":null,"#;
    assert!(ticket.contains(marker));
    if omit {
        let absent = ticket.replacen(marker, "", 1);
        assert!(!absent.contains("plan_reservation_id"));
        set(m, "ticket/7", &absent);
    }
}

fn reserve_launch_only(m: &mut Model) {
    let row = m.bus.get(SCHED, "launch/7").unwrap();
    let text = String::from_utf8(row.value).unwrap();
    assert!(!text.contains("plan_reservation_id"));
    let planned = text.replacen('{', r#"{"plan_reservation_id":"plan-launch-only","#, 1);
    set(m, "launch/7", &planned);
}

#[test]
fn launch_plan_refuses_either_current_release_signal() {
    let census = census_of(&[BUILD]);
    for omit in [false, true] {
        for (ticket, custody) in [(true, true), (true, false), (false, true), (false, false)] {
            let mut m = released_model();
            if !ticket {
                m.tickets.get_mut(&BUILD).unwrap().release = None;
                m.write_ticket(BUILD);
            }
            if !custody {
                m.custody.get_mut(&BUILD).unwrap().releases.clear();
                m.write_custody(BUILD);
            }
            unplanned_ticket_marker(&mut m, omit);
            let plain = account_both(&m, &census);
            match (ticket, custody) {
                (true, true) => assert_eq!(
                    plain.unwrap().accounting.job(BUILD).unwrap().phase,
                    Phase::Released
                ),
                (true, false) => {
                    assert_eq!(plain.unwrap_err(), GrantError::GhostRelease { job: BUILD })
                }
                (false, true) => {
                    assert_eq!(plain.unwrap_err(), GrantError::SplitRelease { job: BUILD })
                }
                (false, false) => assert_eq!(
                    plain.unwrap().accounting.job(BUILD).unwrap().phase,
                    Phase::HandedOff
                ),
            }

            reserve_launch_only(&mut m);
            let planned = account_both(&m, &census);
            if ticket || custody {
                assert_eq!(
                    planned.unwrap_err(),
                    GrantError::PlannedRelease { job: BUILD },
                    "omit={omit}, ticket={ticket}, custody={custody}"
                );
            } else {
                let a = planned.unwrap().accounting;
                check_invariants(&a);
                let j = a.job(BUILD).unwrap();
                assert_eq!(j.phase, Phase::HandedOff);
                assert_eq!(j.charged, j.original);
                assert_eq!(a.agents.free, 0);
            }
        }
    }
}

#[test]
fn launch_plan_distinguishes_prior_release_from_current_custody() {
    let census = census_of(&[BUILD]);
    for omit in [false, true] {
        let mut m = released_model();
        m.grant(BUILD, 2, 22);
        unplanned_ticket_marker(&mut m, omit);
        reserve_launch_only(&mut m);
        let a = account_both(&m, &census).unwrap().accounting;
        check_invariants(&a);
        let j = a.job(BUILD).unwrap();
        assert_eq!(j.generation, Some(2));
        assert_eq!(j.handoff.as_ref().unwrap().generation, 1);
        assert_eq!(j.releases, 1);
        assert_eq!(j.phase, Phase::HandedOff);
        assert!(j.release.is_none() && j.released.is_empty());
        assert_eq!(j.charged, j.original);
        assert_eq!((a.agents.occupied_agent_slots, a.agents.free), (1, 0));

        // Move just the custody release to the current grant and fence.
        let releases = &mut m.custody.get_mut(&BUILD).unwrap().releases;
        let old = releases.remove(&1).unwrap();
        releases.insert(2, (22, old.1, old.2));
        m.write_custody(BUILD);
        assert_eq!(
            account_both(&m, &census).unwrap_err(),
            GrantError::PlannedRelease { job: BUILD }
        );

        // A release before its own handoff is invalid history.
        let c = m.custody.get_mut(&BUILD).unwrap();
        c.releases.clear();
        c.releases.insert(1, old);
        c.handoff = (2, 22, 1_796_160_005);
        m.write_custody(BUILD);
        assert!(matches!(
            account_both(&m, &census),
            Err(GrantError::FenceMismatch { job: BUILD, .. })
        ));
    }
}

// --------------------------------------------------------- read sequence fence

#[test]
fn grant_accounting_and_digest_are_independent_of_pass_clock() {
    let model = released_model();
    let first_read = model.acquire(AT);
    let mut later_read = first_read.clone();
    later_read.at = AT + 10.0;

    let first = account(&binding(), &first_read).unwrap();
    let later = account(&binding(), &later_read).unwrap();
    assert_eq!(first.read_seq, later.read_seq);
    assert!(later.at > first.at);
    assert_eq!(first.accounting, later.accounting);
    assert_eq!(first.accounting.digest(), later.accounting.digest());
}

#[test]
fn grant_planner_checks_digest_then_clock_then_read_sequence() {
    let mut model = released_model();
    let binding = binding();
    let original = model.acquire(AT);
    let (_, initial) = model.publish(AT);
    let resident = model.bus.get(RECEIPTS, GRANTS_RECEIPT_KEY).unwrap();

    // Use synthetic planner inputs to isolate fence precedence.
    let regressed_seq = initial.read_seq - 1;
    assert!(regressed_seq > 0 && regressed_seq < initial.read_seq);
    for at in [AT + 10.0, AT] {
        let mut replay = original.clone();
        replay.at = at;
        replay.read_seq = regressed_seq;
        let snapshot = account(&binding, &replay).unwrap();
        assert_eq!(snapshot.accounting.digest(), initial.digest);
        assert_eq!(snapshot.read_seq, regressed_seq);
        assert_eq!(snapshot.at, at);

        let current = plan(&binding, &snapshot, Some(&resident)).unwrap();
        assert_eq!(
            current.transition,
            GrantTransition::Current {
                version: resident.version,
            }
        );
        assert!(current.transaction(None).is_none());
        assert_eq!(current.receipt, initial);
    }

    model.grant(BUILD, 2, 12);
    for at in [AT - 10.0, AT] {
        let mut changed = model.acquire(at);
        changed.read_seq = regressed_seq;
        let snapshot = account(&binding, &changed).unwrap();
        assert_ne!(snapshot.accounting.digest(), initial.digest);
        assert_eq!(snapshot.read_seq, regressed_seq);
        assert!(snapshot.at <= initial.at);

        assert_eq!(
            plan(&binding, &snapshot, Some(&resident)).unwrap_err(),
            GrantError::StaleOrRepeated {
                resident: initial.at,
                at,
            }
        );
    }
}

#[test]
fn grant_membership_change_advances_at_the_resident_read_sequence() {
    let mut model = membership_fixture(false);
    model.dispatch(SECOND, Some(AGENT_B), &build_uses());
    let binding = binding();
    let census = census_of(&[BUILD]);
    let full_read = model.acquire(AT);
    let full = account_with_running_census(&binding, &full_read, &census).unwrap();
    let first = membership_plan(&model, &full, false);
    confirm_membership_plan(&mut model, &first);
    let resident = model.bus.get(RECEIPTS, GRANTS_RECEIPT_KEY).unwrap();
    let initial = GrantReceipt::parse(&resident.value).unwrap();
    assert_eq!(initial, first.receipt);

    let mut later_read = full_read;
    later_read.at = AT + 10.0;
    let unchanged = account_with_running_census(&binding, &later_read, &census).unwrap();
    assert_eq!(unchanged.read_seq, initial.read_seq);
    assert!(unchanged.at > initial.at);
    assert_eq!(unchanged.accounting.digest(), initial.digest);
    let current = plan(&binding, &unchanged, Some(&resident)).unwrap();
    assert_eq!(
        current.transition,
        GrantTransition::Current {
            version: resident.version,
        }
    );

    let ticket = format!("ticket/{SECOND}");
    let launch = format!("launch/{SECOND}");
    later_read
        .rows
        .retain(|row| row.key != ticket && row.key != launch);
    let changed = account_with_running_census(&binding, &later_read, &census).unwrap();
    assert_eq!(changed.read_seq, initial.read_seq);
    assert_eq!(changed.at, unchanged.at);
    assert_eq!(changed.accounting.agents, unchanged.accounting.agents);
    assert_eq!(
        unchanged.accounting.job(SECOND).unwrap().phase,
        Phase::Waiting
    );
    assert!(changed.accounting.job(SECOND).is_none());
    assert_ne!(changed.accounting.digest(), initial.digest);

    let advance = plan(&binding, &changed, Some(&resident)).unwrap();
    assert_eq!(
        advance.transition,
        GrantTransition::Advance {
            from: initial.at,
            version: resident.version,
        }
    );
    assert_eq!(advance.receipt.previous, Some(resident.version));
    assert_eq!(advance.receipt.read_seq, initial.read_seq);
    assert_eq!(advance.receipt.digest, changed.accounting.digest());

    // The same changed snapshot still reaches the strict fence below equality.
    let mut regressed = changed;
    regressed.read_seq -= 1;
    assert!(regressed.read_seq > 0);
    assert_eq!(
        plan(&binding, &regressed, Some(&resident)).unwrap_err(),
        GrantError::StaleReadSequence {
            resident: initial.read_seq,
            read_seq: regressed.read_seq,
        }
    );
}
