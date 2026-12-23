//! Admission and queue logic.
//!
//! Everything here is a deterministic function of the ledger, the queue, a
//! reading of the machine and a clock value, all passed in by the caller.
//! There is no I/O, no real time and no process handling, so the rules can be
//! tested with random event sequences.
//!
//! ```text
//! outside   = total - MemAvailable - sum(actual(j))
//! available = total - outside - sum(max(actual(j), claimed(j)))
//! start the job when:  claim <= available - margin
//! ```
//!
//! `actual(j)` is the non-reclaimable memory of a job's scope (`anon` plus
//! `shmem`), which the caller reads and passes in with each event.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};

#[cfg(test)]
mod tests;

pub type JobId = u64;

/// Milliseconds on the caller's clock. It must never go backwards.
pub type Millis = u64;

/// While anyone waits, the queue is re-checked this often, because memory
/// freed by a program outside ramq sends no event.
pub const RECHECK_MS: Millis = 1000;

#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Memory kept free after every grant.
    pub margin: u64,
    /// How many later jobs may start ahead of a job that does not fit.
    pub max_bypass: u32,
    /// How long a granted claim may go without a `started` message.
    pub start_grace_ms: Millis,
    /// With `kill_over_cap` on, a job is capped at this many times its claim.
    pub cap_factor: Option<f64>,
}

/// One reading of the machine, in bytes: `/proc/meminfo` and the actual use
/// of each job's scope. Jobs that are not listed count as using nothing;
/// entries for unknown jobs are ignored.
#[derive(Clone, Debug, Default)]
pub struct Reading {
    pub total: u64,
    pub available: u64,
    pub actual: BTreeMap<JobId, u64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Claim {
    pub mem: u64,
    /// Longest time in the queue. Zero means grant now or give up.
    pub wait_ms: Millis,
    /// Longest time the command may run. The client enforces it; the daemon
    /// keeps it to show in `status`.
    pub timeout_ms: Millis,
    pub cwd: String,
    pub action: String,
}

#[derive(Clone, Debug)]
pub enum Event {
    /// A new claim. It gets the id that [`Ledger::next_id`] returned.
    Claim(Claim),
    /// A client from before a daemon restart is back with the id it had.
    /// `elapsed_ms` is its time in the queue, or since its grant if `running`.
    /// Ignored if the id is already known.
    Resume {
        id: JobId,
        claim: Claim,
        elapsed_ms: Millis,
        running: bool,
        cap: Option<u64>,
    },
    /// The client started its command.
    Started(JobId),
    /// The job's owner is gone but its scope is not empty yet. The claim
    /// stays charged until `Gone`.
    Stopping(JobId),
    /// A waiter left, or a job's scope is empty: the claim leaves the ledger.
    Gone(JobId),
    /// Nothing happened except that time passed or memory changed.
    Tick,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Effect {
    /// The claim can never fit. `max` is the largest claim this machine accepts.
    Rejected { id: JobId, max: u64 },
    /// The claim waits. Sent once, as the answer to the claim.
    Queued {
        id: JobId,
        position: usize,
        why: Why,
        available: u64,
    },
    /// `cap` is the memory limit for the job's scope, if jobs are capped.
    Granted {
        id: JobId,
        waited_ms: Millis,
        cap: Option<u64>,
    },
    /// A returning client was put back where it was.
    Resumed { id: JobId },
    /// The claim left the queue at its `wait_ms` limit.
    TimedOut { id: JobId, waited_ms: Millis },
    /// The claim was granted but no `started` arrived in time, so it was freed.
    Revoked { id: JobId },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    /// The claim is larger than `available - margin`.
    NoMemory,
    /// The claim would fit, but a job ahead of it that is waiting for other
    /// jobs to end has been passed `max_bypass` times and goes first.
    QueueOrder,
    /// The daemon restarted and grants nothing until its clients are back.
    Recovering,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Blocker {
    /// Memory used outside ramq: the claim would not fit even with no jobs running.
    Outside,
    /// Memory claimed or used by ramq jobs.
    Jobs,
    /// A job ahead in the queue; see `behind`.
    Queue,
    /// The pause after a daemon restart.
    Restart,
}

/// Why a job is waiting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Why {
    pub reason: Reason,
    pub blocked_by: Blocker,
    pub behind: Option<JobId>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    /// Memory is reserved; the client has not reported `started` yet.
    Granted,
    Running,
    /// The command or its client is gone; leftover processes are being stopped.
    Stopping,
}

/// What `ramq status` shows. Information only: grants are decided in
/// [`Ledger::apply`], never by a client reading these figures.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    pub total: u64,
    pub outside: u64,
    pub claimed: u64,
    /// Actual use of all jobs together.
    pub used: u64,
    pub available: u64,
    pub margin: u64,
    /// `available - margin`: the largest claim that fits right now.
    pub can_start: u64,
    /// `total - margin`: anything larger is rejected at once.
    pub max_claim: u64,
    pub max_bypass: u32,
    /// Time left of the pause after a daemon restart; zero otherwise.
    pub recovering_ms: Millis,
    pub running: Vec<RunningJob>,
    pub queue: Vec<QueuedJob>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunningJob {
    pub id: JobId,
    pub mem: u64,
    /// Actual use right now: `anon` plus `shmem` of the job's scope.
    pub used: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cap: Option<u64>,
    pub state: JobState,
    /// Time since the grant.
    pub held_ms: Millis,
    pub timeout_ms: Millis,
    pub action: String,
    pub cwd: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueuedJob {
    pub id: JobId,
    pub position: usize,
    pub mem: u64,
    pub waited_ms: Millis,
    pub gives_up_in_ms: Millis,
    /// How many later jobs have started ahead of this one.
    pub passed: u32,
    pub reason: Reason,
    pub blocked_by: Blocker,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub behind: Option<JobId>,
    pub action: String,
    pub cwd: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Waiter {
    id: JobId,
    claim: Claim,
    queued_at: Millis,
    deadline: Millis,
    passed: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Granted { start_by: Millis },
    Running,
    Stopping,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Holder {
    claim: Claim,
    granted_at: Millis,
    phase: Phase,
    cap: Option<u64>,
}

/// The ledger of granted claims and the queue of waiting ones.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Ledger {
    last_id: JobId,
    queue: VecDeque<Waiter>,
    held: BTreeMap<JobId, Holder>,
    /// After a restart, nothing is granted before this time.
    hold_until: Millis,
}

impl Limits {
    /// The largest claim that can ever start on this machine.
    pub fn max_claim(&self, mem: &Reading) -> u64 {
        mem.total.saturating_sub(self.margin)
    }

    /// The memory limit for a job with this claim, if jobs are capped.
    pub fn cap(&self, claim: u64) -> Option<u64> {
        let factor = self.cap_factor?;
        Some(((claim as f64 * factor).ceil() as u64).max(claim))
    }
}

impl Reading {
    pub fn new(total: u64, available: u64) -> Reading {
        Reading {
            total,
            available,
            actual: BTreeMap::new(),
        }
    }
}

impl Ledger {
    /// The id the next [`Event::Claim`] will get, accepted or not.
    pub fn next_id(&self) -> JobId {
        self.last_id + 1
    }

    /// The last id given out, by this daemon or one before it.
    pub fn last_id(&self) -> JobId {
        self.last_id
    }

    /// After a restart: never reuse an id that an earlier daemon gave out.
    pub fn skip_ids_to(&mut self, last_id: JobId) {
        self.last_id = self.last_id.max(last_id);
    }

    /// After a restart: grant nothing before `until`, so that returning
    /// clients are all charged first.
    pub fn hold_grants_until(&mut self, until: Millis) {
        self.hold_until = until;
    }

    pub fn contains(&self, id: JobId) -> bool {
        self.held.contains_key(&id) || self.queue.iter().any(|w| w.id == id)
    }

    /// The claim of a granted job.
    pub fn claim_of(&self, id: JobId) -> Option<&Claim> {
        self.held.get(&id).map(|holder| &holder.claim)
    }

    pub fn is_empty(&self) -> bool {
        self.held.is_empty() && self.queue.is_empty()
    }

    /// Sum of all granted claims.
    pub fn claimed(&self) -> u64 {
        self.held
            .values()
            .fold(0u64, |sum, h| sum.saturating_add(h.claim.mem))
    }

    /// Non-reclaimable memory of one job's scope, as last read.
    fn actual(&self, mem: &Reading, id: JobId) -> u64 {
        mem.actual.get(&id).copied().unwrap_or(0)
    }

    fn actual_sum(&self, mem: &Reading) -> u64 {
        self.held
            .keys()
            .fold(0u64, |sum, &id| sum.saturating_add(self.actual(mem, id)))
    }

    /// Each job counts at its claim or its actual use, whichever is larger.
    fn charged(&self, mem: &Reading) -> u64 {
        self.held.iter().fold(0u64, |sum, (&id, h)| {
            sum.saturating_add(h.claim.mem.max(self.actual(mem, id)))
        })
    }

    /// Memory in use that ramq did not start.
    pub fn outside(&self, mem: &Reading) -> u64 {
        mem.total
            .saturating_sub(mem.available)
            .saturating_sub(self.actual_sum(mem))
    }

    /// Memory that ramq jobs can share: `total - outside`.
    fn budget(&self, mem: &Reading) -> u64 {
        mem.total.saturating_sub(self.outside(mem))
    }

    /// Memory not yet promised to any job. A claim starts when it is at most
    /// `available - margin`.
    pub fn available(&self, mem: &Reading) -> u64 {
        self.budget(mem).saturating_sub(self.charged(mem))
    }

    fn fits(&self, limits: &Limits, mem: &Reading, claim: u64) -> bool {
        u128::from(claim) + u128::from(limits.margin) + u128::from(self.charged(mem))
            <= u128::from(self.budget(mem))
    }

    /// Handles one event and returns what to tell the clients.
    ///
    /// Every call also brings the queue up to date for `now` and `mem`, so the
    /// caller only has to deliver events in arrival order and send `Tick` when
    /// [`Ledger::next_wakeup`] is reached.
    pub fn apply(
        &mut self,
        limits: &Limits,
        mem: &Reading,
        now: Millis,
        event: Event,
    ) -> Vec<Effect> {
        let mut out = Vec::new();
        let mut fresh = None;
        match event {
            Event::Claim(claim) => {
                self.last_id += 1;
                let id = self.last_id;
                let max = limits.max_claim(mem);
                if claim.mem > max {
                    out.push(Effect::Rejected { id, max });
                } else {
                    self.queue.push_back(Waiter {
                        id,
                        queued_at: now,
                        deadline: now.saturating_add(claim.wait_ms),
                        passed: 0,
                        claim,
                    });
                    fresh = Some(id);
                }
            }
            Event::Resume {
                id,
                claim,
                elapsed_ms,
                running,
                cap,
            } => {
                if id != 0 && !self.contains(id) {
                    self.last_id = self.last_id.max(id);
                    let since = now.saturating_sub(elapsed_ms);
                    if running {
                        self.held.insert(
                            id,
                            Holder {
                                claim,
                                granted_at: since,
                                phase: Phase::Running,
                                cap,
                            },
                        );
                    } else {
                        // Ids are given out in arrival order, so sorting by
                        // id puts the waiter back in its place.
                        let index = self.queue.partition_point(|w| w.id < id);
                        self.queue.insert(
                            index,
                            Waiter {
                                id,
                                queued_at: since,
                                deadline: since.saturating_add(claim.wait_ms),
                                passed: 0,
                                claim,
                            },
                        );
                    }
                    out.push(Effect::Resumed { id });
                }
            }
            Event::Started(id) => {
                if let Some(holder) = self.held.get_mut(&id)
                    && matches!(holder.phase, Phase::Granted { .. })
                {
                    holder.phase = Phase::Running;
                }
            }
            Event::Stopping(id) => {
                if let Some(holder) = self.held.get_mut(&id) {
                    holder.phase = Phase::Stopping;
                }
            }
            Event::Gone(id) => {
                self.queue.retain(|w| w.id != id);
                self.held.remove(&id);
            }
            Event::Tick => {}
        }

        self.settle(limits, mem, now, &mut out);

        if let Some(id) = fresh
            && let Some(index) = self.queue.iter().position(|w| w.id == id)
        {
            out.push(Effect::Queued {
                id,
                position: index + 1,
                why: self.why(limits, mem, now, index),
                available: self.available(mem),
            });
        }
        out
    }

    /// Frees grants whose client never started, starts what fits, then drops
    /// waiters whose time is up. Granting comes before the queue timeout, so a
    /// claim that fits at its deadline is granted and `--wait 0` gets one try.
    fn settle(&mut self, limits: &Limits, mem: &Reading, now: Millis, out: &mut Vec<Effect>) {
        let overdue: Vec<JobId> = self
            .held
            .iter()
            .filter(|(_, h)| matches!(h.phase, Phase::Granted { start_by } if start_by <= now))
            .map(|(&id, _)| id)
            .collect();
        for id in overdue {
            self.held.remove(&id);
            out.push(Effect::Revoked { id });
        }

        self.grant(limits, mem, now, out);

        let before = self.queue.len();
        self.queue.retain(|w| {
            if w.deadline <= now {
                out.push(Effect::TimedOut {
                    id: w.id,
                    waited_ms: now.saturating_sub(w.queued_at),
                });
                false
            } else {
                true
            }
        });
        if self.queue.len() != before {
            // A waiter that held the others back may have just left.
            self.grant(limits, mem, now, out);
        }
    }

    /// Whether a claim could start if no job were running. If it could not,
    /// memory outside ramq is what blocks it, and no job is in its way.
    fn fits_alone(&self, limits: &Limits, mem: &Reading, claim: u64) -> bool {
        u128::from(claim) + u128::from(limits.margin) <= u128::from(self.budget(mem))
    }

    /// First in, first out. A job that does not fit can be passed by later
    /// jobs that do, `max_bypass` times; after that nothing behind it starts.
    ///
    /// That protection is for a job that other jobs keep out. A job that
    /// would not fit even with nothing running gains nothing from it: jobs
    /// that start behind it are not counted against it, and it never holds
    /// the queue back. Otherwise the machine would sit idle behind a claim
    /// that only an outside program can make room for.
    fn grant(&mut self, limits: &Limits, mem: &Reading, now: Millis, out: &mut Vec<Effect>) {
        if now < self.hold_until {
            return;
        }
        let mut index = 0;
        while index < self.queue.len() {
            let waiter = &self.queue[index];
            if self.fits(limits, mem, waiter.claim.mem) {
                let Some(waiter) = self.queue.remove(index) else {
                    break;
                };
                let room = u128::from(self.budget(mem));
                for ahead in self.queue.iter_mut().take(index) {
                    let delayed = u128::from(ahead.claim.mem) + u128::from(limits.margin) <= room;
                    if delayed {
                        ahead.passed += 1;
                    }
                }
                let cap = limits.cap(waiter.claim.mem);
                out.push(Effect::Granted {
                    id: waiter.id,
                    waited_ms: now.saturating_sub(waiter.queued_at),
                    cap,
                });
                self.held.insert(
                    waiter.id,
                    Holder {
                        claim: waiter.claim,
                        granted_at: now,
                        phase: Phase::Granted {
                            start_by: now.saturating_add(limits.start_grace_ms),
                        },
                        cap,
                    },
                );
                // Start over: a job ahead may have used its last pass.
                index = 0;
            } else if waiter.passed >= limits.max_bypass
                && self.fits_alone(limits, mem, waiter.claim.mem)
            {
                break;
            } else {
                index += 1;
            }
        }
    }

    fn why(&self, limits: &Limits, mem: &Reading, now: Millis, index: usize) -> Why {
        let waiter = &self.queue[index];
        if now < self.hold_until {
            return Why {
                reason: Reason::Recovering,
                blocked_by: Blocker::Restart,
                behind: None,
            };
        }
        if !self.fits(limits, mem, waiter.claim.mem) {
            let fits_alone = self.fits_alone(limits, mem, waiter.claim.mem);
            return Why {
                reason: Reason::NoMemory,
                blocked_by: if fits_alone {
                    Blocker::Jobs
                } else {
                    Blocker::Outside
                },
                behind: None,
            };
        }
        let ahead = || self.queue.iter().take(index);
        let wall = ahead()
            .find(|a| {
                a.passed >= limits.max_bypass
                    && !self.fits(limits, mem, a.claim.mem)
                    && self.fits_alone(limits, mem, a.claim.mem)
            })
            .or_else(|| ahead().next());
        Why {
            reason: Reason::QueueOrder,
            blocked_by: Blocker::Queue,
            behind: wall.map(|a| a.id),
        }
    }

    /// When the caller must send the next `Tick`, if no other event comes first.
    pub fn next_wakeup(&self, now: Millis) -> Option<Millis> {
        let waiting = !self.queue.is_empty();
        let recheck = waiting.then(|| now.saturating_add(RECHECK_MS));
        let hold = (waiting && self.hold_until > now).then_some(self.hold_until);
        let deadlines = self.queue.iter().map(|w| w.deadline);
        let grace = self.held.values().filter_map(|h| match h.phase {
            Phase::Granted { start_by } => Some(start_by),
            Phase::Running | Phase::Stopping => None,
        });
        (recheck.into_iter())
            .chain(hold)
            .chain(deadlines)
            .chain(grace)
            .min()
    }

    pub fn snapshot(&self, limits: &Limits, mem: &Reading, now: Millis) -> Snapshot {
        let available = self.available(mem);
        Snapshot {
            total: mem.total,
            outside: self.outside(mem),
            claimed: self.claimed(),
            used: self.actual_sum(mem),
            available,
            margin: limits.margin,
            can_start: available.saturating_sub(limits.margin),
            max_claim: limits.max_claim(mem),
            max_bypass: limits.max_bypass,
            recovering_ms: self.hold_until.saturating_sub(now),
            running: self
                .held
                .iter()
                .map(|(&id, h)| RunningJob {
                    id,
                    mem: h.claim.mem,
                    used: self.actual(mem, id),
                    cap: h.cap,
                    state: match h.phase {
                        Phase::Granted { .. } => JobState::Granted,
                        Phase::Running => JobState::Running,
                        Phase::Stopping => JobState::Stopping,
                    },
                    held_ms: now.saturating_sub(h.granted_at),
                    timeout_ms: h.claim.timeout_ms,
                    action: h.claim.action.clone(),
                    cwd: h.claim.cwd.clone(),
                })
                .collect(),
            queue: self
                .queue
                .iter()
                .enumerate()
                .map(|(index, w)| {
                    let why = self.why(limits, mem, now, index);
                    QueuedJob {
                        id: w.id,
                        position: index + 1,
                        mem: w.claim.mem,
                        waited_ms: now.saturating_sub(w.queued_at),
                        gives_up_in_ms: w.deadline.saturating_sub(now),
                        passed: w.passed,
                        reason: why.reason,
                        blocked_by: why.blocked_by,
                        behind: why.behind,
                        action: w.claim.action.clone(),
                        cwd: w.claim.cwd.clone(),
                    }
                })
                .collect(),
        }
    }
}
