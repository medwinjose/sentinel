//! The job table: which jobs exist, which worker holds a lease on which
//! copy, and which results were accepted. A deterministic state machine
//! behind the replicated sequencer, so every node holds the same table and a
//! new leader goes on where the old one stopped.
//!
//! - **No clock.** Time enters as requests: a driver sends a
//!   [`Sweep`](JobRequest::Sweep) at a steady pace, and a worker not heard
//!   from since that driver's previous sweep loses its leases. A worker that
//!   was only slow has its jobs run again and its late results refused.
//! - **A result is accepted once**, when as many distinct workers as the
//!   job asks for (`copies`) gave the same hash. Workers that gave another
//!   are excluded, and results that rest on an excluded worker alone are
//!   taken back and computed again.
//! - Placement: jobs in the order they were submitted, each on the worker
//!   with the most free processors that has room; never two copies of a job
//!   on one worker. A job that has no room does not hold back later ones.

use std::collections::{BTreeMap, BTreeSet};

use sentinel_gateway::gateway::GatewayConfig;
use sentinel_gateway::machine::{Machine, Wire};
use sentinel_gateway::protocol::{DecodeError, Reader, Writer};
use sentinel_gateway::snapshot::{Dec, DecResult, Enc, MAX_COUNTER};

/// A SHA-256 hash: names a job's description or its result.
pub type Hash = [u8; 32];

/// Hashes given for one job before it counts as not reproducible.
pub const MAX_DISTINCT: usize = 3;

/// What a job needs, or what a worker offers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Needs {
    pub cpus: u16,
    pub gpus: u16,
    pub memory_mb: u32,
}

impl Needs {
    fn fits(self, room: Needs) -> bool {
        self.cpus <= room.cpus && self.gpus <= room.gpus && self.memory_mb <= room.memory_mb
    }

    fn less(self, used: Needs) -> Needs {
        Needs {
            cpus: self.cpus.saturating_sub(used.cpus),
            gpus: self.gpus.saturating_sub(used.gpus),
            memory_mb: self.memory_mb.saturating_sub(used.memory_mb),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobRequest {
    /// A new job, numbered by its owner. Sent again unchanged, it does
    /// nothing.
    Submit {
        job: u64,
        spec: Hash,
        needs: Needs,
        /// Workers that must agree on the result.
        copies: u8,
        /// Leases that may fail or be lost before the job is given up.
        tries: u8,
    },
    /// A worker starts, or starts again: leases it had are lost.
    Register {
        offer: Needs,
        nonce: u64,
    },
    /// A worker is alive.
    Renew,
    Done {
        lease: u64,
        result: Hash,
    },
    Failed {
        lease: u64,
    },
    /// The sender's clock has moved on by one lease time.
    Sweep,
    /// Asks how the sender's jobs stand.
    Query,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Refusal {
    /// The number is taken by a job with another content.
    NumberTaken = 1,
    /// No processor, no copy, no try, or more than [`MAX_COPIES`] copies.
    BadJob = 2,
}

/// Most copies a job may ask for.
pub const MAX_COPIES: u8 = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum GivenUp {
    /// Every try failed or was lost.
    NoTriesLeft = 1,
    /// Workers gave [`MAX_DISTINCT`] different results.
    NotReproducible = 2,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobReport {
    // To the owner of a job.
    Submitted {
        job: u64,
    },
    Refused {
        job: u64,
        why: Refusal,
    },
    Accepted {
        job: u64,
        result: Hash,
        /// The worker whose vote decided it.
        worker: u32,
    },
    /// The accepted result came from workers now excluded; the job runs
    /// again.
    Reopened {
        job: u64,
    },
    GivenUp {
        job: u64,
        why: GivenUp,
    },
    /// Answer to a query or a sweep: the sender's jobs that are not settled,
    /// how many of them want a worker, workers registered, leases the sweep
    /// took away.
    Status {
        open: u64,
        waiting: u64,
        workers: u32,
        expired: u32,
        swept: bool,
    },
    // To a worker.
    /// `table` names this cluster's job table: lease numbers are unique
    /// within it only.
    Registered {
        nonce: u64,
        table: u64,
    },
    /// Run the job described by `spec`; `resume` is the lease whose work it
    /// goes on from (0: none).
    Assigned {
        lease: u64,
        spec: Hash,
        needs: Needs,
        resume: u64,
    },
    /// The lease is void: stop its work.
    Dropped {
        lease: u64,
    },
    /// Every lease is void; register again to get work.
    Expired,
    /// The worker's results were wrong; it gets no more work.
    Excluded,
}

const Q_SUBMIT: u8 = 0x10;
const Q_REGISTER: u8 = 0x11;
const Q_RENEW: u8 = 0x12;
const Q_DONE: u8 = 0x13;
const Q_FAILED: u8 = 0x14;
const Q_SWEEP: u8 = 0x15;
const Q_QUERY: u8 = 0x16;
const R_SUBMITTED: u8 = 0x90;
const R_REFUSED: u8 = 0x91;
const R_ACCEPTED: u8 = 0x92;
const R_REOPENED: u8 = 0x93;
const R_GIVEN_UP: u8 = 0x94;
const R_STATUS: u8 = 0x95;
const R_REGISTERED: u8 = 0x96;
const R_ASSIGNED: u8 = 0x97;
const R_DROPPED: u8 = 0x98;
const R_EXPIRED: u8 = 0x99;
const R_EXCLUDED: u8 = 0x9A;

fn put_needs(w: Writer, n: Needs) -> Writer {
    w.u16(n.cpus).u16(n.gpus).u32(n.memory_mb)
}

fn read_needs(r: &mut Reader) -> Needs {
    Needs {
        cpus: r.u16(),
        gpus: r.u16(),
        memory_mb: r.u32(),
    }
}

impl Wire for JobRequest {
    fn code(&self) -> u8 {
        match self {
            JobRequest::Submit { .. } => Q_SUBMIT,
            JobRequest::Register { .. } => Q_REGISTER,
            JobRequest::Renew => Q_RENEW,
            JobRequest::Done { .. } => Q_DONE,
            JobRequest::Failed { .. } => Q_FAILED,
            JobRequest::Sweep => Q_SWEEP,
            JobRequest::Query => Q_QUERY,
        }
    }

    fn put(&self, w: Writer) -> Writer {
        match *self {
            JobRequest::Submit {
                job,
                spec,
                needs,
                copies,
                tries,
            } => put_needs(w.u64(job).bytes(&spec), needs)
                .u8(copies)
                .u8(tries),
            JobRequest::Register { offer, nonce } => put_needs(w, offer).u64(nonce),
            JobRequest::Renew | JobRequest::Sweep | JobRequest::Query => w,
            JobRequest::Done { lease, result } => w.u64(lease).bytes(&result),
            JobRequest::Failed { lease } => w.u64(lease),
        }
    }

    fn size(code: u8) -> Option<usize> {
        Some(match code {
            Q_SUBMIT => 50,
            Q_REGISTER => 16,
            Q_RENEW | Q_SWEEP | Q_QUERY => 0,
            Q_DONE => 40,
            Q_FAILED => 8,
            _ => return None,
        })
    }

    fn read(code: u8, r: &mut Reader) -> Result<Self, DecodeError> {
        Ok(match code {
            Q_SUBMIT => JobRequest::Submit {
                job: r.u64(),
                spec: r.take(),
                needs: read_needs(r),
                copies: r.u8(),
                tries: r.u8(),
            },
            Q_REGISTER => JobRequest::Register {
                offer: read_needs(r),
                nonce: r.u64(),
            },
            Q_RENEW => JobRequest::Renew,
            Q_DONE => JobRequest::Done {
                lease: r.u64(),
                result: r.take(),
            },
            Q_FAILED => JobRequest::Failed { lease: r.u64() },
            Q_SWEEP => JobRequest::Sweep,
            Q_QUERY => JobRequest::Query,
            t => return Err(DecodeError::UnknownType(t)),
        })
    }
}

impl Wire for JobReport {
    fn code(&self) -> u8 {
        match self {
            JobReport::Submitted { .. } => R_SUBMITTED,
            JobReport::Refused { .. } => R_REFUSED,
            JobReport::Accepted { .. } => R_ACCEPTED,
            JobReport::Reopened { .. } => R_REOPENED,
            JobReport::GivenUp { .. } => R_GIVEN_UP,
            JobReport::Status { .. } => R_STATUS,
            JobReport::Registered { .. } => R_REGISTERED,
            JobReport::Assigned { .. } => R_ASSIGNED,
            JobReport::Dropped { .. } => R_DROPPED,
            JobReport::Expired => R_EXPIRED,
            JobReport::Excluded => R_EXCLUDED,
        }
    }

    fn put(&self, w: Writer) -> Writer {
        match *self {
            JobReport::Submitted { job } | JobReport::Reopened { job } => w.u64(job),
            JobReport::Refused { job, why } => w.u64(job).u8(why as u8),
            JobReport::Accepted {
                job,
                result,
                worker,
            } => w.u64(job).bytes(&result).u32(worker),
            JobReport::GivenUp { job, why } => w.u64(job).u8(why as u8),
            JobReport::Status {
                open,
                waiting,
                workers,
                expired,
                swept,
            } => w
                .u64(open)
                .u64(waiting)
                .u32(workers)
                .u32(expired)
                .u8(u8::from(swept)),
            JobReport::Registered { nonce, table } => w.u64(nonce).u64(table),
            JobReport::Assigned {
                lease,
                spec,
                needs,
                resume,
            } => put_needs(w.u64(lease).bytes(&spec), needs).u64(resume),
            JobReport::Dropped { lease } => w.u64(lease),
            JobReport::Expired | JobReport::Excluded => w,
        }
    }

    fn size(code: u8) -> Option<usize> {
        Some(match code {
            R_SUBMITTED | R_REOPENED | R_DROPPED => 8,
            R_REGISTERED => 16,
            R_REFUSED | R_GIVEN_UP => 9,
            R_ACCEPTED => 44,
            R_STATUS => 25,
            R_ASSIGNED => 56,
            R_EXPIRED | R_EXCLUDED => 0,
            _ => return None,
        })
    }

    fn read(code: u8, r: &mut Reader) -> Result<Self, DecodeError> {
        Ok(match code {
            R_SUBMITTED => JobReport::Submitted { job: r.u64() },
            R_REOPENED => JobReport::Reopened { job: r.u64() },
            R_REFUSED => JobReport::Refused {
                job: r.u64(),
                why: match r.u8() {
                    1 => Refusal::NumberTaken,
                    2 => Refusal::BadJob,
                    c => return Err(DecodeError::BadReason(u16::from(c))),
                },
            },
            R_ACCEPTED => JobReport::Accepted {
                job: r.u64(),
                result: r.take(),
                worker: r.u32(),
            },
            R_GIVEN_UP => JobReport::GivenUp {
                job: r.u64(),
                why: given_up(r.u8()).ok_or(DecodeError::BadReason(0))?,
            },
            R_STATUS => JobReport::Status {
                open: r.u64(),
                waiting: r.u64(),
                workers: r.u32(),
                expired: r.u32(),
                swept: match r.u8() {
                    0 => false,
                    1 => true,
                    c => return Err(DecodeError::BadReason(u16::from(c))),
                },
            },
            R_REGISTERED => JobReport::Registered {
                nonce: r.u64(),
                table: r.u64(),
            },
            R_ASSIGNED => JobReport::Assigned {
                lease: r.u64(),
                spec: r.take(),
                needs: read_needs(r),
                resume: r.u64(),
            },
            R_DROPPED => JobReport::Dropped { lease: r.u64() },
            R_EXPIRED => JobReport::Expired,
            R_EXCLUDED => JobReport::Excluded,
            t => return Err(DecodeError::UnknownType(t)),
        })
    }
}

fn given_up(code: u8) -> Option<GivenUp> {
    match code {
        1 => Some(GivenUp::NoTriesLeft),
        2 => Some(GivenUp::NotReproducible),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobState {
    Open,
    Accepted(Hash),
    GivenUp(GivenUp),
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Job {
    owner: u32,
    number: u64,
    spec: Hash,
    needs: Needs,
    copies: u8,
    tries: u8,
    /// Leases that failed or were lost.
    used: u8,
    state: JobState,
    /// The workers that finished it and the hash each gave, in order.
    votes: Vec<(u32, Hash)>,
    /// The last lease of a single-copy job, whose work the next goes on
    /// from.
    last_lease: u64,
}

impl Job {
    /// The hash most workers gave (the first to reach that many) and how
    /// many gave it.
    fn best(&self) -> Option<(Hash, usize)> {
        let mut best: Option<(Hash, usize)> = None;
        for (_, h) in &self.votes {
            let n = self.votes.iter().filter(|(_, x)| x == h).count();
            if best.is_none_or(|(_, b)| n > b) {
                best = Some((*h, n));
            }
        }
        best
    }

    fn distinct(&self) -> usize {
        self.votes
            .iter()
            .map(|(_, h)| h)
            .collect::<BTreeSet<_>>()
            .len()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Worker {
    offer: Needs,
    /// It may be given work: it registered and has not expired since.
    registered: bool,
    excluded: bool,
    /// The position of its last request.
    heard: u64,
    /// What is not taken by its leases. Not part of the encoding.
    free: Needs,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Lease {
    job: usize,
    worker: u32,
}

/// The table.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct JobTable {
    /// Requests applied.
    position: u64,
    /// The nonce of the first registration.
    name: Option<u64>,
    next_lease: u64,
    /// In the order they were submitted.
    jobs: Vec<Job>,
    workers: BTreeMap<u32, Worker>,
    leases: BTreeMap<u64, Lease>,
    /// The position of each client's last sweep.
    sweeps: BTreeMap<u32, u64>,
    // What follows is worked out from the above.
    numbers: BTreeMap<(u32, u64), usize>,
    /// Open jobs that want more leases than they have.
    short: BTreeSet<usize>,
}

type Reports = Vec<(u32, JobReport)>;

impl JobTable {
    /// The state of an owner's job.
    pub fn job(&self, owner: u32, number: u64) -> Option<JobState> {
        let i = self.numbers.get(&(owner, number))?;
        self.jobs.get(*i).map(|j| j.state)
    }

    /// Workers that voted on an owner's job, with their hashes.
    pub fn votes(&self, owner: u32, number: u64) -> &[(u32, Hash)] {
        self.numbers
            .get(&(owner, number))
            .and_then(|i| self.jobs.get(*i))
            .map_or(&[], |j| &j.votes)
    }

    /// The oldest lease a worker holds.
    pub fn lease_of(&self, worker: u32) -> Option<u64> {
        let mut held = self.leases.iter().filter(|(_, l)| l.worker == worker);
        held.next().map(|(id, _)| *id)
    }

    pub fn excluded(&self) -> Vec<u32> {
        let out = self.workers.iter().filter(|(_, w)| w.excluded);
        out.map(|(id, _)| *id).collect()
    }

    /// Leases a job wants beyond those it has.
    fn wanted(&self, i: usize) -> usize {
        let Some(j) = self.jobs.get(i).filter(|j| j.state == JobState::Open) else {
            return 0;
        };
        let agreed = j.best().map_or(0, |(_, n)| n);
        let running = self.leases.values().filter(|l| l.job == i).count();
        usize::from(j.copies).saturating_sub(agreed + running)
    }

    fn review(&mut self, i: usize) {
        if self.wanted(i) > 0 {
            self.short.insert(i);
        } else {
            self.short.remove(&i);
        }
    }

    /// Ends a lease and gives its room back; the job's index.
    fn end(&mut self, lease: u64) -> Option<usize> {
        let l = self.leases.remove(&lease)?;
        let needs = self.jobs.get(l.job).map(|j| j.needs).unwrap_or_default();
        if let Some(w) = self.workers.get_mut(&l.worker) {
            w.free.cpus += needs.cpus;
            w.free.gpus += needs.gpus;
            w.free.memory_mb += needs.memory_mb;
        }
        self.review(l.job);
        Some(l.job)
    }

    fn held_by(&self, worker: u32) -> Vec<u64> {
        let held = self.leases.iter().filter(|(_, l)| l.worker == worker);
        held.map(|(id, _)| *id).collect()
    }

    /// A lease ended without a result.
    fn lose(&mut self, lease: u64, out: &mut Reports) {
        let Some(i) = self.end(lease) else { return };
        let Some(j) = self.jobs.get_mut(i) else {
            return;
        };
        j.used = j.used.saturating_add(1);
        if j.used >= j.tries && j.state == JobState::Open {
            self.settle(i, JobState::GivenUp(GivenUp::NoTriesLeft), 0, out);
        }
    }

    /// Settles an open job and stops what still runs of it.
    fn settle(&mut self, i: usize, state: JobState, worker: u32, out: &mut Reports) {
        let Some(j) = self.jobs.get_mut(i) else {
            return;
        };
        j.state = state;
        let (owner, job) = (j.owner, j.number);
        match state {
            JobState::Accepted(result) => out.push((
                owner,
                JobReport::Accepted {
                    job,
                    result,
                    worker,
                },
            )),
            JobState::GivenUp(why) => out.push((owner, JobReport::GivenUp { job, why })),
            JobState::Open => {}
        }
        let running: Vec<(u64, u32)> = self
            .leases
            .iter()
            .filter(|(_, l)| l.job == i)
            .map(|(id, l)| (*id, l.worker))
            .collect();
        for (lease, holder) in running {
            self.end(lease);
            out.push((holder, JobReport::Dropped { lease }));
        }
        self.review(i);
    }

    /// The worker gave wrong results: it gets no more work, and what rests
    /// on its word alone is computed again.
    fn exclude(&mut self, id: u32, out: &mut Reports) {
        let Some(w) = self.workers.get_mut(&id) else {
            return;
        };
        if w.excluded {
            return;
        }
        w.excluded = true;
        w.registered = false;
        out.push((id, JobReport::Excluded));
        for lease in self.held_by(id) {
            self.end(lease);
        }
        for i in 0..self.jobs.len() {
            let Some(j) = self.jobs.get_mut(i) else {
                continue;
            };
            let voted = j.votes.len();
            j.votes.retain(|(w, _)| *w != id);
            if j.votes.len() == voted {
                continue;
            }
            if let JobState::Accepted(h) = j.state {
                if !j.votes.iter().any(|(_, v)| *v == h) {
                    j.state = JobState::Open;
                    j.votes.clear();
                    j.used = 0;
                    j.last_lease = 0;
                    out.push((j.owner, JobReport::Reopened { job: j.number }));
                }
            }
            self.review(i);
        }
    }

    fn done(&mut self, client: u32, lease: u64, result: Hash, out: &mut Reports) {
        // A result for a lease the worker no longer holds is refused.
        if self.leases.get(&lease).is_none_or(|l| l.worker != client) {
            return;
        }
        let Some(i) = self.end(lease) else { return };
        let Some(j) = self.jobs.get_mut(i) else {
            return;
        };
        j.votes.push((client, result));
        let agreed = j.best().filter(|(_, n)| *n >= usize::from(j.copies));
        if let Some((hash, _)) = agreed {
            let wrong: Vec<u32> = j
                .votes
                .iter()
                .filter(|(_, h)| *h != hash)
                .map(|(w, _)| *w)
                .collect();
            self.settle(i, JobState::Accepted(hash), client, out);
            for w in wrong {
                self.exclude(w, out);
            }
        } else if j.distinct() >= MAX_DISTINCT {
            self.settle(i, JobState::GivenUp(GivenUp::NotReproducible), 0, out);
        }
        self.review(i);
    }

    fn submit(&mut self, owner: u32, new: Job, out: &mut Reports) {
        let job = new.number;
        let n = new.needs;
        if n.cpus == 0 || new.tries == 0 || !(1..=MAX_COPIES).contains(&new.copies) {
            let why = Refusal::BadJob;
            out.push((owner, JobReport::Refused { job, why }));
            return;
        }
        if let Some(old) = self
            .numbers
            .get(&(owner, job))
            .and_then(|i| self.jobs.get(*i))
        {
            let same = (old.spec, old.needs, old.copies, old.tries)
                == (new.spec, new.needs, new.copies, new.tries);
            out.push((
                owner,
                if same {
                    JobReport::Submitted { job }
                } else {
                    let why = Refusal::NumberTaken;
                    JobReport::Refused { job, why }
                },
            ));
            return;
        }
        let i = self.jobs.len();
        self.jobs.push(new);
        self.numbers.insert((owner, job), i);
        self.review(i);
        out.push((owner, JobReport::Submitted { job }));
    }

    fn sweep(&mut self, client: u32, out: &mut Reports) {
        let mut expired = 0;
        if let Some(before) = self.sweeps.insert(client, self.position) {
            let silent: Vec<u32> = self
                .workers
                .iter()
                .filter(|(_, w)| w.registered && w.heard < before)
                .map(|(id, _)| *id)
                .collect();
            for id in silent {
                if let Some(w) = self.workers.get_mut(&id) {
                    w.registered = false;
                }
                out.push((id, JobReport::Expired));
                for lease in self.held_by(id) {
                    expired += 1;
                    self.lose(lease, out);
                }
            }
        }
        // Expired leases find a new worker before the answer counts them.
        self.place(out);
        self.status(client, expired, true, out);
    }

    fn status(&self, client: u32, expired: u32, swept: bool, out: &mut Reports) {
        let mine = |i: &&usize| self.jobs.get(**i).is_some_and(|j| j.owner == client);
        let open = |j: &&Job| j.owner == client && j.state == JobState::Open;
        out.push((
            client,
            JobReport::Status {
                open: self.jobs.iter().filter(open).count() as u64,
                waiting: self.short.iter().filter(mine).count() as u64,
                workers: self.workers.values().filter(|w| w.registered).count() as u32,
                expired,
                swept,
            },
        ));
    }

    /// Gives leases to the jobs that want them, as far as there is room.
    fn place(&mut self, out: &mut Reports) {
        let room = |t: &Self| t.workers.values().any(|w| w.registered && w.free.cpus > 0);
        if self.short.is_empty() || !room(self) {
            return;
        }
        let short: Vec<usize> = self.short.iter().copied().collect();
        for i in short {
            if !room(self) {
                return;
            }
            for _ in 0..self.wanted(i) {
                if !self.assign(i, out) {
                    break;
                }
            }
            self.review(i);
        }
    }

    fn assign(&mut self, i: usize, out: &mut Reports) -> bool {
        let Some(j) = self.jobs.get(i) else {
            return false;
        };
        let taken = |id: u32| {
            j.votes.iter().any(|(w, _)| *w == id)
                || self.leases.values().any(|l| l.job == i && l.worker == id)
        };
        let mut chosen: Option<(u32, u16)> = None;
        for (&id, w) in &self.workers {
            let room = w.registered && j.needs.fits(w.free);
            if room && chosen.is_none_or(|(_, c)| w.free.cpus > c) && !taken(id) {
                chosen = Some((id, w.free.cpus));
            }
        }
        let Some((id, _)) = chosen else { return false };
        self.next_lease += 1;
        let lease = self.next_lease;
        let report = JobReport::Assigned {
            lease,
            spec: j.spec,
            needs: j.needs,
            resume: j.last_lease,
        };
        let needs = j.needs;
        self.leases.insert(lease, Lease { job: i, worker: id });
        if let Some(w) = self.workers.get_mut(&id) {
            w.free = w.free.less(needs);
        }
        if let Some(j) = self.jobs.get_mut(i).filter(|j| j.copies == 1) {
            j.last_lease = lease;
        }
        out.push((id, report));
        true
    }

    /// Checks what must hold between any two requests.
    pub fn check(&self) -> Result<(), String> {
        let mut used: BTreeMap<u32, (u64, u64, u64)> = BTreeMap::new();
        let mut holders = BTreeSet::new();
        for (id, l) in &self.leases {
            let j = self.jobs.get(l.job).ok_or("lease of no job")?;
            if *id > self.next_lease || j.state != JobState::Open {
                return Err(format!("lease {id} of a settled job"));
            }
            if !holders.insert((l.job, l.worker)) || j.votes.iter().any(|(w, _)| *w == l.worker) {
                return Err(format!("two copies of a job on worker {}", l.worker));
            }
            let u = used.entry(l.worker).or_default();
            u.0 += u64::from(j.needs.cpus);
            u.1 += u64::from(j.needs.gpus);
            u.2 += u64::from(j.needs.memory_mb);
        }
        for (id, w) in &self.workers {
            let u = used.remove(id).unwrap_or_default();
            let free = (
                u64::from(w.offer.cpus).checked_sub(u.0),
                u64::from(w.offer.gpus).checked_sub(u.1),
                u64::from(w.offer.memory_mb).checked_sub(u.2),
            );
            let shown = (
                Some(u64::from(w.free.cpus)),
                Some(u64::from(w.free.gpus)),
                Some(u64::from(w.free.memory_mb)),
            );
            if free != shown {
                return Err(format!("worker {id}: free {free:?}, table {shown:?}"));
            }
            if !w.registered && u != (0, 0, 0) {
                return Err(format!("worker {id} holds leases and is not registered"));
            }
            if w.excluded && w.registered {
                return Err(format!("worker {id} is excluded and registered"));
            }
        }
        if !used.is_empty() {
            return Err("a lease of an unknown worker".into());
        }
        for (i, j) in self.jobs.iter().enumerate() {
            let what = format!("job {} of {}", j.number, j.owner);
            if self.short.contains(&i) != (self.wanted(i) > 0) {
                return Err(format!("{what}: the list of waiting jobs is wrong"));
            }
            let voters: BTreeSet<u32> = j.votes.iter().map(|(w, _)| *w).collect();
            if voters.len() != j.votes.len() {
                return Err(format!("{what}: two votes of one worker"));
            }
            if voters
                .iter()
                .any(|w| self.workers.get(w).is_none_or(|w| w.excluded))
            {
                return Err(format!("{what}: a vote of an excluded worker"));
            }
            match j.state {
                JobState::Accepted(h) if !j.votes.iter().any(|(_, v)| *v == h) => {
                    return Err(format!("{what}: accepted on nobody's word"));
                }
                JobState::Open if j.best().is_some_and(|(_, n)| n >= usize::from(j.copies)) => {
                    return Err(format!("{what}: agreed and not accepted"));
                }
                _ => {}
            }
        }
        Ok(())
    }
}

impl Machine for JobTable {
    type Request = JobRequest;
    type Report = JobReport;

    fn start(_: &GatewayConfig) -> Self {
        Self::default()
    }

    fn apply(&mut self, client: u32, request: JobRequest) -> Reports {
        let mut out = Vec::new();
        self.position += 1;
        if let Some(w) = self.workers.get_mut(&client) {
            w.heard = self.position;
        }
        match request {
            JobRequest::Submit {
                job,
                spec,
                needs,
                copies,
                tries,
            } => {
                let new = Job {
                    owner: client,
                    number: job,
                    spec,
                    needs,
                    copies,
                    tries,
                    used: 0,
                    state: JobState::Open,
                    votes: Vec::new(),
                    last_lease: 0,
                };
                self.submit(client, new, &mut out);
            }
            JobRequest::Register { offer, nonce } => {
                if self.workers.get(&client).is_some_and(|w| w.excluded) {
                    out.push((client, JobReport::Excluded));
                    return out;
                }
                let table = *self.name.get_or_insert(nonce);
                out.push((client, JobReport::Registered { nonce, table }));
                for lease in self.held_by(client) {
                    self.lose(lease, &mut out);
                }
                let w = Worker {
                    offer,
                    registered: true,
                    excluded: false,
                    heard: self.position,
                    free: offer,
                };
                self.workers.insert(client, w);
            }
            JobRequest::Renew => {}
            JobRequest::Done { lease, result } => self.done(client, lease, result, &mut out),
            JobRequest::Failed { lease } => {
                if let Some(l) = self.leases.get(&lease).filter(|l| l.worker == client) {
                    // What it left behind may be why it failed.
                    if let Some(j) = self.jobs.get_mut(l.job) {
                        j.last_lease = 0;
                    }
                    self.lose(lease, &mut out);
                }
            }
            JobRequest::Sweep => self.sweep(client, &mut out),
            JobRequest::Query => self.status(client, 0, false, &mut out),
        }
        self.place(&mut out);
        out
    }

    fn encode(&self, e: &mut Enc) {
        let needs = |e: &mut Enc, n: Needs| {
            e.u32(u32::from(n.cpus));
            e.u32(u32::from(n.gpus));
            e.u32(n.memory_mb);
        };
        e.u64(self.position);
        e.u8(u8::from(self.name.is_some()));
        e.u64(self.name.unwrap_or(0));
        e.u64(self.next_lease);
        e.u64(self.workers.len() as u64);
        for (id, w) in &self.workers {
            e.u32(*id);
            needs(e, w.offer);
            e.u8(u8::from(w.registered) | u8::from(w.excluded) << 1);
            e.u64(w.heard);
        }
        e.u64(self.jobs.len() as u64);
        for j in &self.jobs {
            e.u32(j.owner);
            e.u64(j.number);
            e.bytes(&j.spec);
            needs(e, j.needs);
            e.bytes(&[j.copies, j.tries, j.used]);
            match j.state {
                JobState::Open => e.u8(0),
                JobState::GivenUp(why) => e.u8(why as u8),
                JobState::Accepted(h) => {
                    e.u8(3);
                    e.bytes(&h);
                }
            }
            e.u64(j.last_lease);
            e.u64(j.votes.len() as u64);
            for (w, h) in &j.votes {
                e.u32(*w);
                e.bytes(h);
            }
        }
        e.u64(self.leases.len() as u64);
        for (id, l) in &self.leases {
            e.u64(*id);
            e.u64(l.job as u64);
            e.u32(l.worker);
        }
        e.u64(self.sweeps.len() as u64);
        for (c, at) in &self.sweeps {
            e.u32(*c);
            e.u64(*at);
        }
    }

    fn decode(d: &mut Dec, _: &GatewayConfig) -> DecResult<Self> {
        fn small(d: &mut Dec) -> DecResult<u16> {
            u16::try_from(d.u32()?).map_err(|_| "a count of processors out of range")
        }
        fn needs(d: &mut Dec) -> DecResult<Needs> {
            Ok(Needs {
                cpus: small(d)?,
                gpus: small(d)?,
                memory_mb: d.u32()?,
            })
        }
        fn hash(d: &mut Dec) -> DecResult<Hash> {
            let mut h = [0; 32];
            h.copy_from_slice(d.take(32)?);
            Ok(h)
        }
        let given = d.0;
        let mut t = JobTable {
            position: d.u64()?,
            name: {
                let known = d.u8()? != 0;
                let name = d.u64()?;
                known.then_some(name)
            },
            next_lease: d.u64()?,
            ..JobTable::default()
        };
        if t.position > MAX_COUNTER || t.next_lease > MAX_COUNTER {
            return Err("counter out of range");
        }
        for _ in 0..d.count(25)? {
            let id = d.u32()?;
            let offer = needs(d)?;
            let flags = d.u8()?;
            let w = Worker {
                offer,
                registered: flags & 1 != 0,
                excluded: flags & 2 != 0,
                heard: d.u64()?,
                free: offer,
            };
            t.workers.insert(id, w);
        }
        for i in 0..d.count(76)? {
            let (owner, number, spec, needs) = (d.u32()?, d.u64()?, hash(d)?, needs(d)?);
            let (copies, tries, used) = (d.u8()?, d.u8()?, d.u8()?);
            let state = match d.u8()? {
                0 => JobState::Open,
                3 => JobState::Accepted(hash(d)?),
                c => JobState::GivenUp(given_up(c).ok_or("unknown job state")?),
            };
            let last_lease = d.u64()?;
            let mut votes = Vec::new();
            for _ in 0..d.count(36)? {
                votes.push((d.u32()?, hash(d)?));
            }
            t.jobs.push(Job {
                owner,
                number,
                spec,
                needs,
                copies,
                tries,
                used,
                state,
                votes,
                last_lease,
            });
            t.numbers.insert((owner, number), i);
        }
        for _ in 0..d.count(20)? {
            let id = d.u64()?;
            let l = Lease {
                job: usize::try_from(d.u64()?).map_err(|_| "lease of no job")?,
                worker: d.u32()?,
            };
            let needs = t.jobs.get(l.job).ok_or("lease of no job")?.needs;
            let w = t.workers.get_mut(&l.worker).ok_or("lease of no worker")?;
            if !needs.fits(w.free) {
                return Err("a worker holds more than it offers");
            }
            w.free = w.free.less(needs);
            t.leases.insert(id, l);
        }
        for _ in 0..d.count(12)? {
            let c = d.u32()?;
            t.sweeps.insert(c, d.u64()?);
        }
        for i in 0..t.jobs.len() {
            t.review(i);
        }
        t.check().map_err(|_| "the job table contradicts itself")?;
        // One state, one encoding: nodes compare states by their bytes.
        let mut again = Enc::default();
        t.encode(&mut again);
        if given.get(..given.len() - d.0.len()) != Some(&again.0[..]) {
            return Err("not the encoding of a job table");
        }
        Ok(t)
    }
}
