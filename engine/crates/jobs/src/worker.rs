//! What a worker decides, without I/O: which jobs to start and stop, when to
//! register and renew. The caller runs the jobs and carries the requests.

use std::collections::BTreeMap;

use crate::table::{Hash, JobReport, JobRequest, Needs};

/// What the caller must do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Work {
    Send(JobRequest),
    /// Run the job that `spec` names, from the state lease `resume` left if
    /// it is not 0. Lease numbers are those of the job table `table`.
    Start {
        table: u64,
        lease: u64,
        spec: Hash,
        needs: Needs,
        resume: u64,
    },
    /// Stop the lease's process; its result is not wanted.
    Stop(u64),
    /// The table excluded this worker: nothing more to do.
    Quit,
}

pub struct Worker {
    offer: Needs,
    /// Marks this start of the worker: assignments before the table's
    /// answer to it belong to an earlier start.
    nonce: u64,
    registered: bool,
    table: u64,
    running: BTreeMap<u64, Needs>,
    renew_ms: u64,
    sent_ms: u64,
}

impl Worker {
    /// `nonce` must differ from that of every earlier start under the same
    /// client id.
    pub fn new(offer: Needs, nonce: u64, renew_ms: u64) -> Self {
        Self {
            offer,
            nonce,
            registered: false,
            table: 0,
            running: BTreeMap::new(),
            renew_ms,
            sent_ms: 0,
        }
    }

    /// The first request.
    pub fn start(&mut self, now: u64) -> Work {
        self.sent_ms = now;
        Work::Send(JobRequest::Register {
            offer: self.offer,
            nonce: self.nonce,
        })
    }

    pub fn running(&self) -> usize {
        self.running.len()
    }

    pub fn on_report(&mut self, report: JobReport, now: u64) -> Vec<Work> {
        match report {
            JobReport::Registered { nonce, table } => {
                self.registered = nonce == self.nonce;
                self.table = table;
                Vec::new()
            }
            JobReport::Assigned {
                lease,
                spec,
                needs,
                resume,
            } if self.registered => {
                self.running.insert(lease, needs);
                vec![Work::Start {
                    table: self.table,
                    lease,
                    spec,
                    needs,
                    resume,
                }]
            }
            JobReport::Dropped { lease } => match self.running.remove(&lease) {
                Some(_) => vec![Work::Stop(lease)],
                None => Vec::new(),
            },
            JobReport::Expired if self.registered => {
                // The table gave this worker up. Its jobs may run elsewhere
                // by now; start over.
                self.registered = false;
                let mut out = self.stop_all();
                self.nonce += 1;
                out.push(self.start(now));
                out
            }
            JobReport::Excluded => {
                self.registered = false;
                let mut out = self.stop_all();
                out.push(Work::Quit);
                out
            }
            _ => Vec::new(),
        }
    }

    fn stop_all(&mut self) -> Vec<Work> {
        let running = std::mem::take(&mut self.running);
        running.into_keys().map(Work::Stop).collect()
    }

    /// A job's process ended: its result's hash, or `None` if it failed.
    pub fn on_finished(&mut self, lease: u64, result: Option<Hash>, now: u64) -> Option<Work> {
        self.running.remove(&lease)?;
        self.sent_ms = now;
        Some(Work::Send(match result {
            Some(result) => JobRequest::Done { lease, result },
            None => JobRequest::Failed { lease },
        }))
    }

    /// Call it regularly while the connection is up.
    pub fn on_tick(&mut self, now: u64) -> Option<Work> {
        if !self.registered || now.saturating_sub(self.sent_ms) < self.renew_ms {
            return None;
        }
        self.sent_ms = now;
        Some(Work::Send(JobRequest::Renew))
    }
}
