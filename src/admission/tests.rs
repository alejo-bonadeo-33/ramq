//! Property tests: random claim, start, stop, disconnect, restart, clock and
//! memory events run against the ledger, checked step by step against a
//! reference model that is built only from the events put in and the effects
//! that came out.

use super::*;
use proptest::prelude::*;
use proptest::sample::Index;
use std::collections::BTreeMap;

const MIB: u64 = 1 << 20;
const GIB: u64 = 1 << 30;
const GRACE: Millis = 5000;

#[derive(Clone, Debug)]
enum Op {
    Advance(Millis),
    SetAvailable(u64),
    /// What a job's scope really uses, whatever it claimed.
    SetActual(Index, u64),
    Claim {
        mem: u64,
        wait_ms: Millis,
    },
    /// A client from before a restart: an id that is known already (must be
    /// ignored) or one a little above the last.
    Resume {
        known: Option<Index>,
        ahead: u64,
        mem: u64,
        wait_ms: Millis,
        elapsed_ms: Millis,
        running: bool,
    },
    Started(Index),
    Stopping(Index),
    Gone(Index),
    Tick,
}

#[derive(Clone, Debug)]
struct Scenario {
    limits: Limits,
    total: u64,
    available: u64,
    hold_until: Millis,
    ops: Vec<Op>,
}

fn wait_strategy() -> impl Strategy<Value = Millis> {
    prop_oneof![
        2 => Just(0),
        4 => 1..4000u64,
        3 => 4000..60_000u64,
    ]
}

/// `held_forever` allows the events after which only a `Gone` frees a claim.
fn op_strategy(total_mib: u64, held_forever: bool) -> impl Strategy<Value = Op> {
    // Mostly small claims, some large, a few that can never fit.
    let mem = || {
        prop_oneof![
            6 => 1..=(total_mib / 4).max(1),
            3 => 1..=total_mib,
            1 => total_mib..=total_mib * 2,
        ]
    };
    let running = if held_forever {
        any::<bool>().boxed()
    } else {
        Just(false).boxed()
    };
    let resume = (
        prop::option::weighted(0.2, any::<Index>()),
        1..6u64,
        mem(),
        wait_strategy(),
        0..8000u64,
        running,
    )
        .prop_map(
            |(known, ahead, m, wait_ms, elapsed_ms, running)| Op::Resume {
                known,
                ahead,
                mem: m * MIB,
                wait_ms,
                elapsed_ms,
                running,
            },
        );
    let forever = if held_forever { 2 } else { 0 };
    prop_oneof![
        3 => (0..3000u64).prop_map(Op::Advance),
        2 => (0..=total_mib).prop_map(|m| Op::SetAvailable(m * MIB)),
        2 => (any::<Index>(), 0..=total_mib).prop_map(|(i, m)| Op::SetActual(i, m * MIB)),
        6 => (mem(), wait_strategy()).prop_map(|(m, wait_ms)| Op::Claim { mem: m * MIB, wait_ms }),
        1 => resume,
        forever => any::<Index>().prop_map(Op::Started),
        forever / 2 => any::<Index>().prop_map(Op::Stopping),
        3 => any::<Index>().prop_map(Op::Gone),
        1 => Just(Op::Tick),
    ]
}

fn scenario(held_forever: bool) -> impl Strategy<Value = Scenario> {
    let cap = prop_oneof![Just(None), Just(Some(1.5)), Just(Some(2.0))];
    let hold = prop_oneof![2 => Just(0), 1 => 1..6000u64];
    (1..=32u64, 0..=2048u64, 0..=3u32, cap, hold)
        .prop_flat_map(
            move |(total_gib, margin_mib, max_bypass, cap_factor, hold_until)| {
                let total_mib = total_gib * 1024;
                (
                    Just(Limits {
                        margin: margin_mib * MIB,
                        max_bypass,
                        start_grace_ms: GRACE,
                        cap_factor,
                    }),
                    Just(total_mib * MIB),
                    0..=total_mib,
                    Just(hold_until),
                    prop::collection::vec(op_strategy(total_mib, held_forever), 0..150),
                )
            },
        )
        .prop_map(|(limits, total, available_mib, hold_until, ops)| Scenario {
            limits,
            total,
            available: available_mib * MIB,
            hold_until,
            ops,
        })
}

struct ModelWaiter {
    id: JobId,
    mem: u64,
    queued_at: Millis,
    deadline: Millis,
    passed: u32,
}

struct ModelHolder {
    mem: u64,
    state: JobState,
    start_by: Millis,
    cap: Option<u64>,
}

struct Sim {
    limits: Limits,
    mem: Reading,
    now: Millis,
    hold_until: Millis,
    ledger: Ledger,
    waiting: Vec<ModelWaiter>,
    holding: BTreeMap<JobId, ModelHolder>,
    issued: Vec<JobId>,
}

impl Sim {
    fn new(s: &Scenario) -> Self {
        let mut mem = Reading::new(s.total, s.available);
        // A reading for a job the ledger has never heard of must not count.
        mem.actual.insert(JobId::MAX, s.total);
        let mut ledger = Ledger::default();
        ledger.hold_grants_until(s.hold_until);
        Sim {
            limits: s.limits,
            mem,
            now: 0,
            hold_until: s.hold_until,
            ledger,
            waiting: Vec::new(),
            holding: BTreeMap::new(),
            issued: Vec::new(),
        }
    }

    fn held(&self) -> u128 {
        self.holding.values().map(|h| u128::from(h.mem)).sum()
    }

    fn used(&self, id: JobId) -> u64 {
        self.mem.actual.get(&id).copied().unwrap_or(0)
    }

    /// `outside = total - MemAvailable - sum(actual)`, never below zero.
    fn outside(&self) -> u64 {
        let used: u128 = self
            .holding
            .keys()
            .map(|&id| u128::from(self.used(id)))
            .sum();
        let outside = u128::from(self.mem.total - self.mem.available).saturating_sub(used);
        outside as u64
    }

    /// The admission rule from the spec, written independently of the ledger:
    /// `claim <= total - outside - sum(max(actual, claimed)) - margin`.
    fn fits(&self, mem: u64) -> bool {
        let charged: u128 = (self.holding.iter())
            .map(|(&id, h)| u128::from(h.mem.max(self.used(id))))
            .sum();
        u128::from(mem) + u128::from(self.limits.margin) + charged
            <= u128::from(self.mem.total - self.outside())
    }

    /// Whether a claim could start if no job were running. If not, it is
    /// memory outside ramq that blocks it, and no job can be in its way.
    fn fits_alone(&self, mem: u64) -> bool {
        u128::from(mem) + u128::from(self.limits.margin)
            <= u128::from(self.mem.total - self.outside())
    }

    fn known(&self, id: JobId) -> bool {
        self.holding.contains_key(&id) || self.waiting.iter().any(|w| w.id == id)
    }

    fn pick(&self, index: &Index) -> Option<JobId> {
        (!self.issued.is_empty()).then(|| self.issued[index.index(self.issued.len())])
    }

    fn claim(mem: u64, wait_ms: Millis) -> Claim {
        Claim {
            mem,
            wait_ms,
            timeout_ms: 60_000,
            cwd: "/repo".into(),
            action: "test".into(),
        }
    }

    fn run(&mut self, op: &Op) -> Result<(), TestCaseError> {
        let picked =
            |sim: &Sim, index: &Index, event: fn(JobId) -> Event| sim.pick(index).map(event);
        let event = match op {
            Op::Advance(ms) => {
                self.now += ms;
                None
            }
            Op::SetAvailable(bytes) => {
                self.mem.available = *bytes;
                None
            }
            Op::SetActual(index, bytes) => {
                if let Some(id) = self.pick(index) {
                    self.mem.actual.insert(id, *bytes);
                }
                None
            }
            Op::Claim { mem, wait_ms } => Some(Event::Claim(Sim::claim(*mem, *wait_ms))),
            Op::Resume {
                known,
                ahead,
                mem,
                wait_ms,
                elapsed_ms,
                running,
            } => {
                let id = match known.as_ref().and_then(|index| self.pick(index)) {
                    Some(id) => id,
                    None => self.issued.iter().max().copied().unwrap_or(0) + ahead,
                };
                Some(Event::Resume {
                    id,
                    claim: Sim::claim(*mem, *wait_ms),
                    elapsed_ms: *elapsed_ms,
                    running: *running,
                    cap: self.limits.cap(*mem),
                })
            }
            Op::Started(index) => picked(self, index, Event::Started),
            Op::Stopping(index) => picked(self, index, Event::Stopping),
            Op::Gone(index) => picked(self, index, Event::Gone),
            Op::Tick => Some(Event::Tick),
        };
        match event {
            Some(event) => self.step(event),
            None => Ok(()),
        }
    }

    fn step(&mut self, event: Event) -> Result<(), TestCaseError> {
        let now = self.now;
        let mut new_claim = None;
        let mut resumed = None;
        match &event {
            Event::Claim(claim) => {
                let id = self.ledger.next_id();
                let highest = self.issued.iter().max().copied().unwrap_or(0);
                prop_assert!(
                    id > highest,
                    "id {} is not above every id seen ({})",
                    id,
                    highest
                );
                self.issued.push(id);
                self.waiting.push(ModelWaiter {
                    id,
                    mem: claim.mem,
                    queued_at: now,
                    deadline: now + claim.wait_ms,
                    passed: 0,
                });
                new_claim = Some((id, claim.clone()));
            }
            Event::Resume {
                id,
                claim,
                elapsed_ms,
                running,
                cap,
            } => {
                if !self.known(*id) {
                    resumed = Some(*id);
                    self.issued.push(*id);
                    let since = now.saturating_sub(*elapsed_ms);
                    if *running {
                        self.holding.insert(
                            *id,
                            ModelHolder {
                                mem: claim.mem,
                                state: JobState::Running,
                                start_by: 0,
                                cap: *cap,
                            },
                        );
                    } else {
                        // Back in arrival order, which is id order.
                        let index = self.waiting.iter().take_while(|w| w.id < *id).count();
                        self.waiting.insert(
                            index,
                            ModelWaiter {
                                id: *id,
                                mem: claim.mem,
                                queued_at: since,
                                deadline: since + claim.wait_ms,
                                passed: 0,
                            },
                        );
                    }
                }
            }
            Event::Started(id) => {
                if let Some(h) = self.holding.get_mut(id)
                    && h.state == JobState::Granted
                {
                    h.state = JobState::Running;
                }
            }
            Event::Stopping(id) => {
                if let Some(h) = self.holding.get_mut(id) {
                    h.state = JobState::Stopping;
                }
            }
            Event::Gone(id) => {
                self.waiting.retain(|w| w.id != *id);
                self.holding.remove(id);
            }
            Event::Tick => {}
        }

        // Pure: the same ledger, reading, clock and event give the same result.
        let mut twin = self.ledger.clone();
        let effects = self
            .ledger
            .apply(&self.limits, &self.mem, now, event.clone());
        let again = twin.apply(&self.limits, &self.mem, now, event);
        prop_assert_eq!(&effects, &again);
        prop_assert_eq!(&self.ledger, &twin);

        let mut answers = 0;
        let mut welcomed = None;
        for (n, effect) in effects.iter().enumerate() {
            if let Some((id, _)) = &new_claim {
                let about = match effect {
                    Effect::Rejected { id, .. }
                    | Effect::Queued { id, .. }
                    | Effect::Granted { id, .. }
                    | Effect::Resumed { id }
                    | Effect::TimedOut { id, .. }
                    | Effect::Revoked { id } => id,
                };
                if about == id {
                    answers += 1;
                }
            }
            match effect {
                Effect::Rejected { id, max } => {
                    let (new_id, claim) = new_claim.as_ref().expect("rejection without a claim");
                    prop_assert_eq!(id, new_id);
                    let limit = self.mem.total.saturating_sub(self.limits.margin);
                    prop_assert_eq!(*max, limit);
                    prop_assert!(claim.mem > limit, "rejected a claim that can fit");
                    prop_assert_eq!(self.waiting.pop().map(|w| w.id), Some(*id));
                }
                Effect::Resumed { id } => {
                    prop_assert_eq!(n, 0, "resumed is the first effect");
                    welcomed = Some(*id);
                }
                Effect::Granted { id, waited_ms, cap } => {
                    prop_assert!(
                        now >= self.hold_until,
                        "granted job {} during the restart pause",
                        id
                    );
                    let pos = self.waiting.iter().position(|w| w.id == *id);
                    let pos = pos.expect("granted a job that was not waiting");
                    // Safety: granted claims never exceed what was available.
                    prop_assert!(
                        self.fits(self.waiting[pos].mem),
                        "over-grant: job {} of {} bytes with {} held and {} available",
                        id,
                        self.waiting[pos].mem,
                        self.held(),
                        self.mem.available
                    );
                    // Fairness: a job that other jobs are keeping out is
                    // passed at most max_bypass times. A job that would not
                    // fit even alone is not delayed by this start.
                    let delayed: Vec<bool> = (self.waiting[..pos].iter())
                        .map(|w| self.fits_alone(w.mem))
                        .collect();
                    for (ahead, delayed) in self.waiting[..pos].iter_mut().zip(delayed) {
                        if !delayed {
                            continue;
                        }
                        ahead.passed += 1;
                        prop_assert!(
                            ahead.passed <= self.limits.max_bypass,
                            "job {} was passed {} times",
                            ahead.id,
                            ahead.passed
                        );
                    }
                    let w = self.waiting.remove(pos);
                    prop_assert_eq!(*waited_ms, now - w.queued_at);
                    let expected = self
                        .limits
                        .cap_factor
                        .map(|f| (w.mem as f64 * f).ceil() as u64);
                    prop_assert_eq!(*cap, expected);
                    prop_assert!(cap.is_none_or(|cap| cap >= w.mem));
                    self.holding.insert(
                        w.id,
                        ModelHolder {
                            mem: w.mem,
                            state: JobState::Granted,
                            start_by: now + GRACE,
                            cap: *cap,
                        },
                    );
                }
                Effect::TimedOut { id, waited_ms } => {
                    let pos = self.waiting.iter().position(|w| w.id == *id);
                    let w = self
                        .waiting
                        .remove(pos.expect("timed out a job that was not waiting"));
                    prop_assert!(w.deadline <= now, "job {} timed out early", id);
                    prop_assert_eq!(*waited_ms, now - w.queued_at);
                }
                Effect::Revoked { id } => {
                    let h = self
                        .holding
                        .remove(id)
                        .expect("revoked a claim that was not held");
                    prop_assert_eq!(
                        h.state,
                        JobState::Granted,
                        "revoked a started or stopping job"
                    );
                    prop_assert!(h.start_by <= now, "revoked job {} early", id);
                }
                Effect::Queued {
                    id,
                    position,
                    why,
                    available,
                } => {
                    let (new_id, claim) = new_claim.as_ref().expect("queued without a claim");
                    prop_assert_eq!(id, new_id);
                    prop_assert_eq!(n, effects.len() - 1, "queued must be the last effect");
                    prop_assert!(claim.wait_ms > 0, "--wait 0 must never queue");
                    let pos = self.waiting.iter().position(|w| w.id == *id);
                    prop_assert_eq!(pos.map(|p| p + 1), Some(*position));
                    prop_assert_eq!(*available, self.ledger.available(&self.mem));
                    match why.reason {
                        Reason::Recovering => prop_assert!(now < self.hold_until),
                        Reason::NoMemory => {
                            prop_assert!(now >= self.hold_until);
                            prop_assert!(!self.fits(claim.mem));
                        }
                        Reason::QueueOrder => {
                            prop_assert!(now >= self.hold_until);
                            prop_assert!(self.fits(claim.mem));
                            let wall = why.behind.expect("queue order without a job ahead");
                            let wall = self
                                .waiting
                                .iter()
                                .find(|w| w.id == wall)
                                .expect("wall not waiting");
                            prop_assert!(wall.id < *id);
                            prop_assert_eq!(wall.passed, self.limits.max_bypass);
                            prop_assert!(!self.fits(wall.mem));
                            prop_assert!(
                                self.fits_alone(wall.mem),
                                "held back by a job that jobs cannot help"
                            );
                        }
                    }
                }
            }
        }
        if new_claim.is_some() {
            prop_assert_eq!(
                answers,
                1,
                "a claim gets exactly one first answer: {:?}",
                effects
            );
        }
        prop_assert_eq!(
            welcomed,
            resumed,
            "a returning client is resumed exactly when its id is free"
        );

        self.check_state()
    }

    fn check_state(&self) -> Result<(), TestCaseError> {
        let now = self.now;
        let snap = self.ledger.snapshot(&self.limits, &self.mem, now);

        // The effects describe the ledger completely: nothing is granted,
        // freed or dropped without a message.
        let queue: Vec<(JobId, u32)> = snap.queue.iter().map(|q| (q.id, q.passed)).collect();
        let waiting: Vec<(JobId, u32)> = self.waiting.iter().map(|w| (w.id, w.passed)).collect();
        prop_assert_eq!(&queue, &waiting);
        prop_assert!(
            queue.windows(2).all(|w| w[0].0 < w[1].0),
            "the queue is in arrival order"
        );
        let running: Vec<_> = snap
            .running
            .iter()
            .map(|r| (r.id, r.mem, r.state, r.cap, r.used))
            .collect();
        let holding: Vec<_> = (self.holding.iter())
            .map(|(&id, h)| (id, h.mem, h.state, h.cap, self.used(id)))
            .collect();
        prop_assert_eq!(running, holding);
        prop_assert_eq!(u128::from(self.ledger.claimed()), self.held());
        prop_assert_eq!(snap.claimed, self.ledger.claimed());
        prop_assert_eq!(snap.outside, self.outside());
        prop_assert_eq!(snap.recovering_ms, self.hold_until.saturating_sub(now));
        prop_assert_eq!(
            self.ledger.is_empty(),
            self.waiting.is_empty() && self.holding.is_empty()
        );

        // Nothing is overdue.
        for w in &self.waiting {
            prop_assert!(w.deadline > now, "job {} is past its --wait", w.id);
        }
        let unstarted = || {
            self.holding
                .values()
                .filter(|h| h.state == JobState::Granted)
        };
        for h in unstarted() {
            prop_assert!(h.start_by > now, "a granted job never started");
        }

        // No missed grant: in queue order, nothing that fits is left waiting
        // unless a job ahead of it has used up its passes and is waiting for
        // jobs to end.
        if now >= self.hold_until {
            for w in &self.waiting {
                prop_assert!(!self.fits(w.mem), "job {} fits but still waits", w.id);
                if w.passed >= self.limits.max_bypass && self.fits_alone(w.mem) {
                    break;
                }
            }
            // So the machine never sits idle with work that could start:
            // with no job running, nobody who fits is waiting.
            if self.holding.is_empty() {
                for w in &self.waiting {
                    prop_assert!(!self.fits(w.mem), "nothing runs, yet job {} waits", w.id);
                }
            }
        }

        // The caller is always told when to look again.
        match self.ledger.next_wakeup(now) {
            Some(at) => {
                prop_assert!(at > now);
                if !self.waiting.is_empty() {
                    prop_assert!(at <= now + RECHECK_MS);
                }
                let first = (self.waiting.iter().map(|w| w.deadline))
                    .chain(unstarted().map(|h| h.start_by))
                    .min();
                if let Some(first) = first {
                    prop_assert!(at <= first, "would sleep past a deadline");
                }
            }
            None => {
                prop_assert!(self.waiting.is_empty());
                prop_assert_eq!(unstarted().count(), 0);
            }
        }
        Ok(())
    }

    fn assert_empty(&self) -> Result<(), TestCaseError> {
        prop_assert_eq!(self.ledger.claimed(), 0);
        prop_assert_eq!(&self.ledger.queue, &VecDeque::new());
        prop_assert!(self.ledger.held.is_empty());
        prop_assert!(self.ledger.is_empty());
        prop_assert_eq!(self.ledger.available(&self.mem), self.mem.available);
        prop_assert_eq!(self.ledger.next_wakeup(self.now), None);
        Ok(())
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(2000))]

    /// Random claim, grant, timeout, restart and disconnect sequences keep
    /// every invariant at every step, and once each job is gone the ledger is
    /// back at zero.
    #[test]
    fn ledger_returns_to_zero_when_clients_leave(s in scenario(true)) {
        let mut sim = Sim::new(&s);
        for op in &s.ops {
            sim.run(op)?;
        }
        for id in sim.issued.clone() {
            sim.step(Event::Gone(id))?;
        }
        sim.assert_empty()?;
    }

    /// With clients that claim and then never answer again, time alone empties
    /// the ledger: waiters time out and unstarted grants are revoked.
    #[test]
    fn ledger_returns_to_zero_by_timeouts_alone(s in scenario(false)) {
        let mut sim = Sim::new(&s);
        for op in &s.ops {
            if !matches!(op, Op::Gone(_)) {
                sim.run(op)?;
            }
        }
        // Each round times out the waiters and revokes the grants of the
        // round before; a revoked grant can let one more waiter in.
        for _ in 0..=s.ops.len() {
            sim.now += GRACE;
            sim.step(Event::Tick)?;
        }
        sim.now += 60_000;
        sim.step(Event::Tick)?;
        sim.now += GRACE;
        sim.step(Event::Tick)?;
        sim.assert_empty()?;
    }

    /// Any number of claims arriving in the same instant: together the granted
    /// ones never exceed the memory that was available.
    #[test]
    fn claims_at_once_never_exceed_available(
        available_mib in 0..=32 * 1024u64,
        margin_mib in 0..=2048u64,
        max_bypass in 0..=3u32,
        claims in prop::collection::vec(1..=4096u64, 1..80),
    ) {
        let limits = Limits { margin: margin_mib * MIB, max_bypass, start_grace_ms: GRACE, cap_factor: None };
        let mem = Reading::new(32 * GIB, available_mib * MIB);
        let mut ledger = Ledger::default();
        let mut granted = 0u64;
        for mib in &claims {
            let effects = ledger.apply(&limits, &mem, 0, Event::Claim(claim(mib * MIB, 60_000)));
            for e in effects {
                if let Effect::Granted { id, .. } = e {
                    granted += ledger.held[&id].claim.mem;
                }
            }
        }
        prop_assert_eq!(granted, ledger.claimed());
        if granted > 0 {
            prop_assert!(granted + limits.margin <= mem.available);
        }
    }
}

fn claim(mem: u64, wait_ms: Millis) -> Claim {
    Sim::claim(mem, wait_ms)
}

const LIMITS: Limits = Limits {
    margin: GIB,
    max_bypass: 2,
    start_grace_ms: GRACE,
    cap_factor: Some(1.5),
};

fn granted(effects: &[Effect]) -> Vec<JobId> {
    effects
        .iter()
        .filter_map(|e| match e {
            Effect::Granted { id, .. } => Some(*id),
            _ => None,
        })
        .collect()
}

/// Claims `mem` and reports it started, so it is a running job.
fn start(ledger: &mut Ledger, reading: &Reading, now: Millis, mem: u64) -> JobId {
    let id = ledger.next_id();
    assert_eq!(
        granted(&ledger.apply(&LIMITS, reading, now, Event::Claim(claim(mem, 0)))),
        [id]
    );
    ledger.apply(&LIMITS, reading, now, Event::Started(id));
    id
}

#[test]
fn fifty_claims_at_once() {
    let mem = Reading::new(32 * GIB, 20 * GIB);
    let mut ledger = Ledger::default();
    let mut started = Vec::new();
    for _ in 0..50 {
        started.extend(granted(&ledger.apply(
            &LIMITS,
            &mem,
            0,
            Event::Claim(claim(GIB, 60_000)),
        )));
    }
    // 20 GB available, 1 GB kept as margin: nineteen 1 GB claims and no more.
    assert_eq!(started, (1..=19).collect::<Vec<_>>());
    assert_eq!(ledger.claimed(), 19 * GIB);
    assert_eq!(ledger.queue.len(), 31);
}

#[test]
fn the_example_from_the_spec() {
    // 16 GB VM, 3 GB in use outside ramq. One job claimed 4 GB and uses 2 GB;
    // another claimed 2 GB and uses 3 GB. Available is 16 - 3 - 4 - 3 = 6 GB,
    // so a claim of up to 5 GB can start.
    let mut ledger = Ledger::default();
    let mut mem = Reading::new(16 * GIB, 13 * GIB);
    let a = start(&mut ledger, &mem, 0, 4 * GIB);
    let b = start(&mut ledger, &mem, 0, 2 * GIB);
    mem.actual.insert(a, 2 * GIB);
    mem.actual.insert(b, 3 * GIB);
    mem.available = (16 - 3 - 2 - 3) * GIB;

    assert_eq!(ledger.outside(&mem), 3 * GIB);
    assert_eq!(ledger.available(&mem), 6 * GIB);
    let snap = ledger.snapshot(&LIMITS, &mem, 0);
    assert_eq!((snap.used, snap.can_start), (5 * GIB, 5 * GIB));
    let effects = ledger.apply(&LIMITS, &mem, 0, Event::Claim(claim(5 * GIB + 1, 0)));
    assert_eq!(
        effects,
        [Effect::TimedOut {
            id: 3,
            waited_ms: 0
        }]
    );
    assert_eq!(
        granted(&ledger.apply(&LIMITS, &mem, 0, Event::Claim(claim(5 * GIB, 0)))),
        [4]
    );
}

#[test]
fn a_job_over_its_claim_counts_at_its_actual_use() {
    // Kill setting off: a job claims 1 GB and uses 3 GB. Available drops by
    // the 3 GB it uses, not the 1 GB it claimed.
    let mut ledger = Ledger::default();
    let mut mem = Reading::new(16 * GIB, 12 * GIB);
    let before = ledger.available(&mem);
    let job = start(&mut ledger, &mem, 0, GIB);
    assert_eq!(
        before - ledger.available(&mem),
        GIB,
        "not yet using it: counted at the claim"
    );
    mem.actual.insert(job, 3 * GIB);
    mem.available = 9 * GIB;
    assert_eq!(before - ledger.available(&mem), 3 * GIB);
    assert_eq!(
        ledger.outside(&mem),
        4 * GIB,
        "the job's memory is not outside use"
    );
    // The job ends: its memory is free again and nothing stays charged.
    mem.available = 12 * GIB;
    ledger.apply(&LIMITS, &mem, 0, Event::Gone(job));
    assert_eq!(ledger.available(&mem), before);
}

#[test]
fn the_cap_is_a_factor_of_the_claim() {
    assert_eq!(
        LIMITS.cap(4_294_967_296),
        Some(6_442_450_944),
        "the figures from the spec"
    );
    assert_eq!(LIMITS.cap(1), Some(2));
    let off = Limits {
        cap_factor: None,
        ..LIMITS
    };
    assert_eq!(off.cap(4 * GIB), None);
    let mem = Reading::new(16 * GIB, 12 * GIB);
    let mut ledger = Ledger::default();
    let effects = ledger.apply(&LIMITS, &mem, 0, Event::Claim(claim(4 * GIB, 0)));
    assert_eq!(
        effects,
        [Effect::Granted {
            id: 1,
            waited_ms: 0,
            cap: Some(6 * GIB)
        }]
    );
    assert_eq!(
        ledger.snapshot(&LIMITS, &mem, 0).running[0].cap,
        Some(6 * GIB)
    );
    let effects = ledger.apply(&off, &mem, 0, Event::Claim(claim(4 * GIB, 0)));
    assert_eq!(
        effects,
        [Effect::Granted {
            id: 2,
            waited_ms: 0,
            cap: None
        }]
    );
}

#[test]
fn impossible_claim_is_rejected_with_the_maximum() {
    let mem = Reading::new(16 * GIB, 2 * GIB);
    let mut ledger = Ledger::default();
    let effects = ledger.apply(&LIMITS, &mem, 0, Event::Claim(claim(20 * GIB, 60_000)));
    assert_eq!(
        effects,
        [Effect::Rejected {
            id: 1,
            max: 15 * GIB
        }]
    );
    // Exactly total - margin is not impossible: it waits.
    let effects = ledger.apply(&LIMITS, &mem, 0, Event::Claim(claim(15 * GIB, 60_000)));
    assert!(matches!(
        effects[..],
        [Effect::Queued {
            id: 2,
            position: 1,
            ..
        }]
    ));
}

#[test]
fn a_large_job_is_passed_at_most_twice() {
    let mem = Reading::new(16 * GIB, 6 * GIB);
    let mut ledger = Ledger::default();
    let mut now = 0;
    // Two small jobs run; the large one (4 GB) cannot start beside them.
    let mut running = VecDeque::new();
    for _ in 0..2 {
        running.push_back(start(&mut ledger, &mem, now, GIB));
    }
    let effects = ledger.apply(&LIMITS, &mem, now, Event::Claim(claim(4 * GIB, 600_000)));
    assert!(matches!(
        effects[..],
        [Effect::Queued {
            id: 3,
            position: 1,
            why: Why {
                reason: Reason::NoMemory,
                blocked_by: Blocker::Jobs,
                ..
            },
            ..
        }]
    ));

    // A stream of small jobs: each one that starts replaces the oldest, so
    // there is always room for one more small job and never for the large one.
    let mut passed = Vec::new();
    for _ in 0..10 {
        now += 500;
        let id = ledger.next_id();
        let effects = ledger.apply(&LIMITS, &mem, now, Event::Claim(claim(GIB, 600_000)));
        if granted(&effects) == [id] {
            passed.push(id);
            ledger.apply(&LIMITS, &mem, now, Event::Started(id));
            let oldest = running.pop_front().unwrap();
            assert_eq!(ledger.apply(&LIMITS, &mem, now, Event::Gone(oldest)), []);
            running.push_back(id);
        } else {
            assert!(matches!(
                effects[..],
                [Effect::Queued {
                    why: Why {
                        reason: Reason::QueueOrder,
                        behind: Some(3),
                        ..
                    },
                    ..
                }]
            ));
        }
    }
    assert_eq!(passed, [4, 5], "only two small jobs may pass the large one");

    // Once a running job ends, the large one starts before the small jobs
    // that were held back behind it.
    let effects = ledger.apply(&LIMITS, &mem, now, Event::Gone(running[0]));
    assert_eq!(granted(&effects), [3]);
    assert_eq!(ledger.queue.len(), 8);
}

#[test]
fn wait_zero_grants_now_or_gives_up() {
    let mem = Reading::new(16 * GIB, 4 * GIB);
    let mut ledger = Ledger::default();
    assert_eq!(
        granted(&ledger.apply(&LIMITS, &mem, 0, Event::Claim(claim(3 * GIB, 0)))),
        [1]
    );
    let effects = ledger.apply(&LIMITS, &mem, 0, Event::Claim(claim(GIB, 0)));
    assert_eq!(
        effects,
        [Effect::TimedOut {
            id: 2,
            waited_ms: 0
        }]
    );
    assert!(ledger.queue.is_empty());
}

#[test]
fn grant_and_queue_timeout_at_the_same_moment() {
    let mem = Reading::new(16 * GIB, 4 * GIB);
    let mut ledger = Ledger::default();
    start(&mut ledger, &mem, 0, 3 * GIB);
    ledger.apply(&LIMITS, &mem, 0, Event::Claim(claim(2 * GIB, 1000)));
    // The memory comes back in the same instant the wait runs out: exactly
    // one of the two happens, and it is the grant.
    let effects = ledger.apply(&LIMITS, &mem, 1000, Event::Gone(1));
    assert_eq!(
        effects,
        [Effect::Granted {
            id: 2,
            waited_ms: 1000,
            cap: Some(3 * GIB)
        }]
    );
    // Without the memory, the same instant is a timeout and nothing else.
    ledger.apply(&LIMITS, &mem, 1000, Event::Started(2));
    ledger.apply(&LIMITS, &mem, 1000, Event::Claim(claim(2 * GIB, 1000)));
    assert_eq!(
        ledger.apply(&LIMITS, &mem, 2000, Event::Tick),
        [Effect::TimedOut {
            id: 3,
            waited_ms: 1000
        }]
    );
    assert_eq!(ledger.apply(&LIMITS, &mem, 2000, Event::Gone(2)), []);
}

#[test]
fn a_grant_that_is_never_started_is_freed_after_the_grace() {
    let mem = Reading::new(16 * GIB, 4 * GIB);
    let mut ledger = Ledger::default();
    ledger.apply(&LIMITS, &mem, 0, Event::Claim(claim(3 * GIB, 0)));
    assert_eq!(ledger.next_wakeup(0), Some(GRACE));
    assert_eq!(ledger.apply(&LIMITS, &mem, GRACE - 1, Event::Tick), []);
    assert_eq!(
        ledger.apply(&LIMITS, &mem, GRACE, Event::Tick),
        [Effect::Revoked { id: 1 }]
    );
    assert_eq!(ledger.claimed(), 0);

    // A started job is never revoked and asks for no wake-up.
    ledger.apply(&LIMITS, &mem, GRACE, Event::Claim(claim(3 * GIB, 0)));
    ledger.apply(&LIMITS, &mem, GRACE + 10, Event::Started(2));
    assert_eq!(ledger.next_wakeup(GRACE + 10), None);
    assert_eq!(ledger.apply(&LIMITS, &mem, 10 * GRACE, Event::Tick), []);
    assert_eq!(ledger.claimed(), 3 * GIB);
}

#[test]
fn a_stopping_job_keeps_its_claim_until_its_scope_is_empty() {
    let mem = Reading::new(16 * GIB, 6 * GIB);
    let mut ledger = Ledger::default();
    let job = start(&mut ledger, &mem, 0, 4 * GIB);
    ledger.apply(&LIMITS, &mem, 0, Event::Claim(claim(4 * GIB, 60_000)));

    // The client is gone but processes remain: nothing is handed out yet.
    assert_eq!(ledger.apply(&LIMITS, &mem, 100, Event::Stopping(job)), []);
    assert_eq!(
        ledger.snapshot(&LIMITS, &mem, 100).running[0].state,
        JobState::Stopping
    );
    assert_eq!(ledger.claimed(), 4 * GIB);
    assert_eq!(ledger.apply(&LIMITS, &mem, 4000, Event::Tick), []);
    // A late `started` does not bring it back.
    ledger.apply(&LIMITS, &mem, 4000, Event::Started(job));
    assert_eq!(
        ledger.snapshot(&LIMITS, &mem, 4000).running[0].state,
        JobState::Stopping
    );

    // The scope is empty: only now does the waiter start.
    assert_eq!(
        granted(&ledger.apply(&LIMITS, &mem, 5100, Event::Gone(job))),
        [2]
    );

    // A granted claim whose client vanished is not revoked while its scope is stopped.
    ledger.apply(&LIMITS, &mem, 5100, Event::Stopping(2));
    assert_eq!(
        ledger.apply(&LIMITS, &mem, 5100 + 2 * GRACE, Event::Tick),
        []
    );
}

#[test]
fn memory_taken_outside_ramq_makes_jobs_wait() {
    let mut ledger = Ledger::default();
    let busy = Reading::new(16 * GIB, 2 * GIB);
    let effects = ledger.apply(&LIMITS, &busy, 0, Event::Claim(claim(4 * GIB, 60_000)));
    assert!(matches!(
        effects[..],
        [Effect::Queued {
            why: Why {
                reason: Reason::NoMemory,
                blocked_by: Blocker::Outside,
                ..
            },
            ..
        }]
    ));
    assert_eq!(ledger.outside(&busy), 14 * GIB);
    // The outside program ends. No event tells the daemon; the next tick sees it.
    assert_eq!(ledger.next_wakeup(0), Some(RECHECK_MS));
    let free = Reading::new(16 * GIB, 12 * GIB);
    let effects = ledger.apply(&LIMITS, &free, RECHECK_MS, Event::Tick);
    assert_eq!(
        effects,
        [Effect::Granted {
            id: 1,
            waited_ms: RECHECK_MS,
            cap: Some(6 * GIB)
        }]
    );
}

#[test]
fn after_a_restart_no_job_is_lost_and_queue_order_is_kept() {
    // Before the restart: jobs 11 and 12 ran (2 GB each), 13, 14 and 15 waited.
    let mem = Reading::new(16 * GIB, 6 * GIB);
    let mut ledger = Ledger::default();
    let start_at = 1_000_000;
    ledger.skip_ids_to(12); // from the state file and the surviving scopes
    ledger.hold_grants_until(start_at + 3000);
    let back = |id, mem, elapsed_ms, running| Event::Resume {
        id,
        claim: claim(mem, 600_000),
        elapsed_ms,
        running,
        cap: LIMITS.cap(mem),
    };

    // Clients come back in any order. A new claim arrives in the middle.
    let mut now = start_at + 100;
    assert_eq!(
        ledger.apply(&LIMITS, &mem, now, back(15, GIB, 4000, false)),
        [Effect::Resumed { id: 15 }]
    );
    assert_eq!(
        ledger.apply(&LIMITS, &mem, now, back(12, 2 * GIB, 9000, true)),
        [Effect::Resumed { id: 12 }]
    );
    assert_eq!(
        ledger.apply(&LIMITS, &mem, now, back(13, GIB, 6000, false)),
        [Effect::Resumed { id: 13 }]
    );
    let effects = ledger.apply(&LIMITS, &mem, now, Event::Claim(claim(GIB, 600_000)));
    assert!(matches!(
        effects[..],
        [Effect::Queued {
            id: 16,
            position: 3,
            why: Why {
                reason: Reason::Recovering,
                ..
            },
            ..
        }]
    ));
    assert_eq!(
        ledger.apply(&LIMITS, &mem, now, back(14, GIB, 5000, false)),
        [Effect::Resumed { id: 14 }]
    );
    assert_eq!(
        ledger.apply(&LIMITS, &mem, now, back(11, 2 * GIB, 9500, true)),
        [Effect::Resumed { id: 11 }]
    );
    // The same client twice changes nothing.
    assert_eq!(
        ledger.apply(&LIMITS, &mem, now, back(14, GIB, 5000, false)),
        []
    );

    let snap = ledger.snapshot(&LIMITS, &mem, now);
    assert_eq!(
        snap.queue.iter().map(|q| q.id).collect::<Vec<_>>(),
        [13, 14, 15, 16]
    );
    assert_eq!(
        snap.running
            .iter()
            .map(|r| (r.id, r.state))
            .collect::<Vec<_>>(),
        [(11, JobState::Running), (12, JobState::Running),]
    );
    assert_eq!(snap.claimed, 4 * GIB);
    assert_eq!(
        snap.queue[0].waited_ms, 6000,
        "time in the queue carries over"
    );
    assert_eq!(snap.recovering_ms, 2900);

    // 1 GB is free for a claim, but nothing is granted during the pause.
    assert_eq!(snap.can_start, GIB);
    now = start_at + 2999;
    assert_eq!(ledger.apply(&LIMITS, &mem, now, Event::Tick), []);
    assert_eq!(ledger.next_wakeup(now), Some(start_at + 3000));
    // Then the queue moves again, oldest first.
    now = start_at + 3000;
    assert_eq!(
        granted(&ledger.apply(&LIMITS, &mem, now, Event::Tick)),
        [13]
    );
    assert_eq!(
        granted(&ledger.apply(&LIMITS, &mem, now, Event::Gone(11))),
        [14, 15]
    );
    assert_eq!(
        granted(&ledger.apply(&LIMITS, &mem, now, Event::Gone(12))),
        [16]
    );
}

#[test]
fn a_job_blocked_by_outside_memory_does_not_hold_the_queue() {
    // What happened on 18 December: 7.6 GB machine, 2.7 GB in use outside
    // ramq, so 3.9 GB could be claimed. A 5 GB claim could not start even
    // with no job running.
    let total = 7600 * MIB;
    let mem = Reading::new(total, total - 2700 * MIB);
    let mut ledger = Ledger::default();
    let running = start(&mut ledger, &mem, 0, 3 * GIB);
    let effects = ledger.apply(&LIMITS, &mem, 0, Event::Claim(claim(5 * GIB, 1_200_000)));
    assert!(matches!(
        effects[..],
        [Effect::Queued {
            id: 2,
            why: Why {
                reason: Reason::NoMemory,
                blocked_by: Blocker::Outside,
                ..
            },
            ..
        }]
    ));

    // Jobs come and go behind it, more than max_bypass of them. None of them
    // is in its way, so none of them counts against it.
    let mut last = running;
    for n in 0..4 {
        let now = 10_000 * (n + 1);
        ledger.apply(&LIMITS, &mem, now, Event::Gone(last));
        last = start(&mut ledger, &mem, now, 3 * GIB);
    }
    assert_eq!(ledger.snapshot(&LIMITS, &mem, 50_000).queue[0].passed, 0);

    // The last job ends while three more wait. Nothing is running and 3.9 GB
    // is free: the ones that fit start at once instead of idling behind it.
    for size in [2 * GIB, 3 * GIB, 3 * GIB] {
        let effects = ledger.apply(&LIMITS, &mem, 50_000, Event::Claim(claim(size, 1_200_000)));
        assert!(matches!(
            effects[..],
            [Effect::Queued {
                why: Why {
                    reason: Reason::NoMemory,
                    ..
                },
                ..
            }]
        ));
    }
    let mut ended = last;
    for (now, next) in [(60_000, 7), (70_000, 8), (80_000, 9)] {
        assert_eq!(
            granted(&ledger.apply(&LIMITS, &mem, now, Event::Gone(ended))),
            [next]
        );
        ledger.apply(&LIMITS, &mem, now, Event::Started(next));
        ended = next;
    }
    let snap = ledger.snapshot(&LIMITS, &mem, 80_000);
    assert_eq!(
        (snap.queue.len(), snap.queue[0].id, snap.queue[0].blocked_by),
        (1, 2, Blocker::Outside)
    );

    // The outside program ends: now only jobs stand in its way, and the
    // usual rule protects it. Two more may pass, the third is held back.
    let free = Reading::new(total, total - 300 * MIB);
    for id in [10, 11] {
        let effects = ledger.apply(&LIMITS, &free, 90_000, Event::Claim(claim(GIB, 60_000)));
        assert_eq!(granted(&effects), [id]);
        ledger.apply(&LIMITS, &free, 90_000, Event::Started(id));
    }
    assert_eq!(ledger.snapshot(&LIMITS, &free, 90_000).queue[0].passed, 2);
    let effects = ledger.apply(&LIMITS, &free, 90_000, Event::Claim(claim(GIB, 60_000)));
    assert!(matches!(
        effects[..],
        [Effect::Queued {
            id: 12,
            why: Why {
                reason: Reason::QueueOrder,
                behind: Some(2),
                ..
            },
            ..
        }]
    ));
    ledger.apply(&LIMITS, &free, 95_000, Event::Gone(9));
    let effects = ledger.apply(&LIMITS, &free, 95_000, Event::Gone(10));
    assert_eq!(granted(&effects), [2], "the large job goes first");
}
