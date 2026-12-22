//! Checks the job table's answers against the rules, from the outside: it
//! sees the committed requests and the reports they gave, keeps its own
//! books, and shares no code with the table.

use std::collections::{BTreeMap, BTreeSet};

use crate::table::{Hash, JobReport, JobRequest, Needs};

#[derive(Default)]
struct Job {
    copies: usize,
    needs: Needs,
    votes: BTreeMap<u32, Hash>,
    accepted: Option<Hash>,
    given_up: bool,
    lost: u8,
    tries: u8,
}

#[derive(Default)]
struct Seat {
    offer: Needs,
    registered: bool,
    excluded: bool,
    last_request: u64,
}

/// What the audit counted.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    pub leases: u64,
    pub accepted: u64,
    pub reopened: u64,
    pub expired: u64,
    pub excluded: u64,
    /// Results that came for a lease no longer held.
    pub late: u64,
    /// Results that made a job's workers disagree.
    pub disputed: u64,
}

/// Jobs are told apart by the hash of their description, so every job must
/// have its own.
#[derive(Default)]
pub struct Audit {
    at: u64,
    jobs: BTreeMap<Hash, Job>,
    names: BTreeMap<(u32, u64), Hash>,
    seats: BTreeMap<u32, Seat>,
    leases: BTreeMap<u64, (Hash, u32)>,
    sweeps: BTreeMap<u32, u64>,
    pub counts: Counts,
    /// Workers whose result for a repeated job was settled against the
    /// others'.
    pub compared: BTreeSet<u32>,
    pub problems: Vec<String>,
}

impl Audit {
    fn problem(&mut self, what: String) {
        if self.problems.len() < 20 {
            self.problems.push(format!("request {}: {what}", self.at));
        }
    }

    fn lose(&mut self, lease: u64) {
        if let Some((spec, _)) = self.leases.remove(&lease) {
            if let Some(j) = self.jobs.get_mut(&spec) {
                j.lost += 1;
            }
        }
    }

    fn leases_of(&self, worker: u32) -> Vec<u64> {
        let held = self.leases.iter().filter(|(_, (_, w))| *w == worker);
        held.map(|(l, _)| *l).collect()
    }

    /// One committed request and every report it gave.
    pub fn step(&mut self, client: u32, request: JobRequest, reports: &[(u32, JobReport)]) {
        self.at += 1;
        let at = self.at;
        let previous_sweep = self.sweeps.get(&client).copied();
        let mut voted = None;
        match request {
            JobRequest::Submit {
                job,
                spec,
                needs,
                copies,
                tries,
            } => {
                if let std::collections::btree_map::Entry::Vacant(e) =
                    self.names.entry((client, job))
                {
                    e.insert(spec);
                    let new = Job {
                        copies: usize::from(copies),
                        needs,
                        tries,
                        ..Job::default()
                    };
                    self.jobs.insert(spec, new);
                }
            }
            JobRequest::Register { offer, .. } => {
                for l in self.leases_of(client) {
                    self.lose(l);
                }
                let s = self.seats.entry(client).or_default();
                s.offer = offer;
                s.registered = !s.excluded;
            }
            JobRequest::Done { lease, result } => match self.leases.get(&lease).copied() {
                Some((spec, w)) if w == client => {
                    self.leases.remove(&lease);
                    voted = Some(spec);
                    if let Some(j) = self.jobs.get_mut(&spec) {
                        if j.votes.values().any(|h| *h != result) {
                            self.counts.disputed += 1;
                        }
                        j.votes.insert(client, result);
                    }
                }
                _ => self.counts.late += 1,
            },
            JobRequest::Failed { lease } => {
                if self.leases.get(&lease).is_some_and(|l| l.1 == client) {
                    self.lose(lease);
                }
            }
            JobRequest::Renew | JobRequest::Query => {}
            JobRequest::Sweep => {
                self.sweeps.insert(client, at);
            }
        }
        if let Some(s) = self.seats.get_mut(&client) {
            s.last_request = at;
        }
        for (to, report) in reports {
            self.report(*to, *report, client, previous_sweep, voted);
        }
        self.settled_as_they_should();
    }

    fn report(
        &mut self,
        to: u32,
        report: JobReport,
        client: u32,
        previous_sweep: Option<u64>,
        voted: Option<Hash>,
    ) {
        match report {
            JobReport::Assigned { lease, spec, .. } => {
                self.counts.leases += 1;
                self.assigned(to, lease, spec);
            }
            JobReport::Accepted { job, result, .. } => {
                self.counts.accepted += 1;
                let Some(spec) = self.names.get(&(to, job)).copied() else {
                    return self.problem(format!("job {job} of {to} accepted, never submitted"));
                };
                if voted != Some(spec) {
                    self.problem(format!("job {job} accepted without a new result"));
                }
                let Some(j) = self.jobs.get_mut(&spec) else {
                    return;
                };
                let n = j.votes.values().filter(|h| **h == result).count();
                let twice = j.accepted.replace(result).is_some() || j.given_up;
                let enough = n >= j.copies;
                let voters: Vec<u32> = j.votes.keys().copied().collect();
                if j.copies > 1 {
                    self.compared.extend(voters);
                }
                if twice {
                    self.problem(format!("job {job} of {to} settled twice"));
                }
                if !enough {
                    self.problem(format!("job {job} accepted on {n} votes"));
                }
            }
            JobReport::Reopened { job } => {
                self.counts.reopened += 1;
                let spec = self.names.get(&(to, job)).copied();
                let excluded: BTreeSet<u32> = self.excluded();
                let Some(j) = spec.and_then(|s| self.jobs.get_mut(&s)) else {
                    return self.problem("an unknown job reopened".into());
                };
                let was = j.accepted.take();
                let stands = j
                    .votes
                    .iter()
                    .any(|(w, h)| Some(*h) == was && !excluded.contains(w));
                j.votes.clear();
                j.lost = 0;
                if was.is_none() || stands {
                    self.problem(format!("job {job} reopened without a reason"));
                }
            }
            JobReport::GivenUp { job, .. } => {
                let spec = self.names.get(&(to, job)).copied();
                let Some(j) = spec.and_then(|s| self.jobs.get_mut(&s)) else {
                    return self.problem("an unknown job given up".into());
                };
                let distinct: BTreeSet<&Hash> = j.votes.values().collect();
                let fair = j.lost >= j.tries || distinct.len() >= 3;
                let twice = j.given_up || j.accepted.is_some();
                j.given_up = true;
                if !fair || twice {
                    self.problem(format!("job {job} given up without a reason"));
                }
            }
            JobReport::Dropped { lease } => {
                if let Some((spec, w)) = self.leases.remove(&lease) {
                    let open = self
                        .jobs
                        .get(&spec)
                        .is_some_and(|j| j.accepted.is_none() && !j.given_up);
                    if w != to || open {
                        self.problem(format!("lease {lease} dropped for no reason"));
                    }
                }
            }
            JobReport::Expired => {
                self.counts.expired += 1;
                let heard = self.seats.get(&to).map_or(0, |s| s.last_request);
                if previous_sweep.is_none_or(|p| heard >= p) {
                    self.problem(format!("worker {to} expired though it was heard"));
                }
                if let Some(s) = self.seats.get_mut(&to) {
                    s.registered = false;
                }
                for l in self.leases_of(to) {
                    self.lose(l);
                }
            }
            JobReport::Excluded => self.exclude(to, voted),
            JobReport::Status {
                open,
                workers,
                swept,
                ..
            } => {
                let mine = |(k, s): (&(u32, u64), &Hash)| {
                    k.0 == client
                        && self
                            .jobs
                            .get(s)
                            .is_some_and(|j| j.accepted.is_none() && !j.given_up)
                };
                let n = self.names.iter().filter(|e| mine(*e)).count() as u64;
                let seats = self.seats.values().filter(|s| s.registered).count() as u32;
                if (n, seats) != (open, workers) {
                    self.problem(format!(
                        "the status shows {open} open and {workers} workers, not {n} and {seats}"
                    ));
                }
                // A silent worker must not survive the sweep.
                let silent = self.seats.iter().find(|(_, s)| {
                    swept && s.registered && previous_sweep.is_some_and(|p| s.last_request < p)
                });
                if let Some((w, _)) = silent {
                    self.problem(format!("silent worker {w} kept its leases"));
                }
            }
            JobReport::Registered { .. }
            | JobReport::Submitted { .. }
            | JobReport::Refused { .. } => {}
        }
    }

    pub fn excluded(&self) -> BTreeSet<u32> {
        let out = self.seats.iter().filter(|(_, s)| s.excluded);
        out.map(|(w, _)| *w).collect()
    }

    fn exclude(&mut self, worker: u32, voted: Option<Hash>) {
        if self.seats.get(&worker).is_some_and(|s| s.excluded) {
            // It registered again and was told so.
            return;
        }
        self.counts.excluded += 1;
        let evidence = voted.and_then(|s| self.jobs.get(&s)).is_some_and(|j| {
            j.accepted.is_some() && j.votes.get(&worker).is_some_and(|h| Some(*h) != j.accepted)
        });
        if !evidence {
            self.problem(format!("worker {worker} excluded without evidence"));
        }
        for l in self.leases_of(worker) {
            self.leases.remove(&l);
        }
        if let Some(s) = self.seats.get_mut(&worker) {
            s.excluded = true;
            s.registered = false;
        }
        // Its votes on jobs still open no longer count.
        for j in self.jobs.values_mut().filter(|j| j.accepted.is_none()) {
            j.votes.remove(&worker);
        }
    }

    fn assigned(&mut self, worker: u32, lease: u64, spec: Hash) {
        let Some(j) = self.jobs.get(&spec) else {
            return self.problem("an unknown job was assigned".into());
        };
        let running = self.leases.values().filter(|(s, _)| *s == spec).count();
        let agreed = j
            .votes
            .values()
            .map(|h| j.votes.values().filter(|x| *x == h).count())
            .max()
            .unwrap_or(0);
        let settled = j.accepted.is_some() || j.given_up;
        let busy =
            j.votes.contains_key(&worker) || self.leases.values().any(|l| *l == (spec, worker));
        let (mut cpus, mut gpus, mut memory) = (
            u64::from(j.needs.cpus),
            u64::from(j.needs.gpus),
            u64::from(j.needs.memory_mb),
        );
        for (s, w) in self.leases.values() {
            if let Some(n) = self.jobs.get(s).filter(|_| *w == worker).map(|j| j.needs) {
                cpus += u64::from(n.cpus);
                gpus += u64::from(n.gpus);
                memory += u64::from(n.memory_mb);
            }
        }
        let too_many = running + agreed >= j.copies;
        let room = self.seats.get(&worker).is_some_and(|s| {
            s.registered
                && cpus <= u64::from(s.offer.cpus)
                && gpus <= u64::from(s.offer.gpus)
                && memory <= u64::from(s.offer.memory_mb)
        });
        if settled || busy || too_many || !room {
            self.problem(format!(
                "lease {lease} to worker {worker}: settled {settled}, has it already {busy}, \
                 more copies than asked {too_many}, room {room}"
            ));
        }
        if self.leases.insert(lease, (spec, worker)).is_some() {
            self.problem(format!("lease {lease} given twice"));
        }
    }

    /// No open job may have what it takes to be settled, and no accepted
    /// result may rest on excluded workers alone.
    fn settled_as_they_should(&mut self) {
        let excluded = self.excluded();
        let mut found = Vec::new();
        for ((owner, n), spec) in &self.names {
            let Some(j) = self.jobs.get(spec).filter(|j| !j.given_up) else {
                continue;
            };
            let count = |h: &Hash| j.votes.values().filter(|x| *x == h).count();
            match j.accepted {
                None if j.votes.values().any(|h| count(h) >= j.copies) => {
                    found.push(format!("job {n} of {owner} agreed and not accepted"));
                }
                None if j.lost >= j.tries => {
                    found.push(format!("job {n} of {owner} has no tries left and is open"));
                }
                Some(a)
                    if !j
                        .votes
                        .iter()
                        .any(|(w, h)| *h == a && !excluded.contains(w)) =>
                {
                    found.push(format!("job {n} of {owner} rests on excluded workers"));
                }
                _ => {}
            }
        }
        for f in found {
            self.problem(f);
        }
    }
}
