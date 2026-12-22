//! What the owner of a set of jobs decides, without I/O: what to submit,
//! when to sweep, and when every job is settled. A driver that starts again
//! under the same client id with the same jobs goes on where it stopped: the
//! gateway replays every report, and the table ignores jobs it has.

use std::collections::BTreeMap;

use crate::table::{GivenUp, Hash, JobReport, JobRequest, Needs, Refusal};

/// A job to submit; its number is its place in the driver's list, from 1.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NewJob {
    pub spec: Hash,
    pub needs: Needs,
    pub copies: u8,
    pub tries: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Result(Hash),
    GivenUp(GivenUp),
    Refused(Refusal),
}

/// Counts of what happened, for the driver's summary.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Seen {
    pub accepted: u64,
    pub reopened: u64,
    pub leases_expired: u64,
    /// Answers in a row that showed jobs waiting while no worker had
    /// anything to do with it: none is registered, or none is large enough.
    pub stuck: u32,
}

pub struct Driver {
    jobs: Vec<NewJob>,
    /// Jobs submitted, and answered.
    submitted: usize,
    known: usize,
    outcomes: BTreeMap<u64, Outcome>,
    lease_ms: u64,
    /// When the last sweep was answered; `None` while one is on its way.
    swept_ms: Option<u64>,
    /// A query is on its way.
    asked: bool,
    /// The last answer to a query or a sweep left no job of this driver open, and
    /// nothing has changed since.
    settled: bool,
    seen: Seen,
}

/// Jobs submitted and not yet answered, at most.
const WINDOW: usize = 64;

impl Driver {
    /// A worker that is silent for one to two times `lease_ms` loses its
    /// jobs.
    pub fn new(jobs: Vec<NewJob>, lease_ms: u64, now: u64) -> Self {
        Self {
            jobs,
            submitted: 0,
            known: 0,
            outcomes: BTreeMap::new(),
            lease_ms,
            swept_ms: Some(now),
            asked: false,
            settled: false,
            seen: Seen::default(),
        }
    }

    pub fn on_report(&mut self, report: JobReport, now: u64) {
        self.settled = false;
        match report {
            JobReport::Submitted { .. } => self.known += 1,
            JobReport::Refused { job, why } => {
                self.known += 1;
                self.outcomes.insert(job, Outcome::Refused(why));
            }
            JobReport::Accepted { job, result, .. } => {
                self.seen.accepted += 1;
                self.outcomes.insert(job, Outcome::Result(result));
            }
            JobReport::Reopened { job } => {
                self.seen.reopened += 1;
                self.outcomes.remove(&job);
            }
            JobReport::GivenUp { job, why } => {
                self.outcomes.insert(job, Outcome::GivenUp(why));
            }
            JobReport::Status {
                open,
                waiting,
                workers,
                expired,
                swept,
            } => {
                if swept {
                    self.swept_ms = Some(now);
                } else {
                    self.asked = false;
                }
                self.settled = open == 0;
                self.seen.leases_expired += u64::from(expired);
                let stuck = waiting > 0 && (workers == 0 || waiting == open);
                self.seen.stuck = if stuck { self.seen.stuck + 1 } else { 0 };
            }
            _ => {}
        }
    }

    /// The requests to send now; call it regularly while the connection is
    /// up.
    pub fn on_tick(&mut self, now: u64) -> Vec<JobRequest> {
        let mut out = Vec::new();
        while self.submitted < self.jobs.len() && self.submitted < self.known + WINDOW {
            let j = self.jobs[self.submitted];
            self.submitted += 1;
            out.push(JobRequest::Submit {
                job: self.submitted as u64,
                spec: j.spec,
                needs: j.needs,
                copies: j.copies,
                tries: j.tries,
            });
        }
        // Every job has an outcome: ask whether that is final. An exclusion
        // can take results back in the step that gave the last.
        if self.outcomes.len() == self.jobs.len() && !self.settled && !self.asked {
            self.asked = true;
            out.push(JobRequest::Query);
        }
        let due = |t: u64| now.saturating_sub(t) >= self.lease_ms;
        if self.swept_ms.is_some_and(due) {
            self.swept_ms = None;
            out.push(JobRequest::Sweep);
        }
        out
    }

    /// Every job is settled and the table confirmed it.
    pub fn finished(&self) -> bool {
        self.settled && self.outcomes.len() == self.jobs.len()
    }

    /// The outcome of each job, by number.
    pub fn outcomes(&self) -> &BTreeMap<u64, Outcome> {
        &self.outcomes
    }

    pub fn seen(&self) -> Seen {
        self.seen
    }
}
