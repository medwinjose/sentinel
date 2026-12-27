//! A seeded, single-threaded simulation of the replicas and their clients:
//! simulated time in milliseconds, a network that loses, duplicates, delays
//! and reorders messages and cuts one replica off for a while, and faulty
//! replicas that run the correct code with their messages or execution
//! altered. Every run replays exactly from its seed.
//!
//! At the end of a run it checks that no two correct replicas executed
//! different batches at one sequence number; that every correct replica's
//! state at each of its checkpoints, and at the end, equals the state of a
//! reference that applies the agreed batches; that every result a client
//! accepted equals the reference's; that every request was answered; that
//! every exclusion carries a proof that convicts the replica it names and
//! that no correct replica was convicted; and that every faulty replica
//! whose fault reached a correct replica in a provable form is excluded by
//! every correct replica.

use std::collections::{BTreeMap, BTreeSet};

use sentinel_gateway::protocol::{Report, Request, SIDE_ASK, SIDE_BID};
use sentinel_gateway::storage::MemStorage;

use crate::client::Client;
use crate::crypto::{Digest, Keypair};
use crate::exec::{Applied, Executor};
use crate::faults::alter;
pub use crate::faults::Behaviour;
use crate::msg::{ClientRequest, Msg, Phase};
use crate::proof::{verify_proof, Verifier};
use crate::replica::{Dest, Replica, ReplicaConfig, Send};
use crate::store::{Kept, Store};
use crate::wire::decode;

/// What a stop at a write leaves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Crash {
    /// The write is lost and nothing was said.
    Lost,
    /// The write is on the disk and nothing was said.
    Kept,
    /// The write is on the disk and the step's messages are on their way.
    Said,
}

/// Stops correct replicas and starts them again from their files. The
/// replicas then keep their memory on (simulated) disks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Crashes {
    /// At which of the run's writes by correct replicas, counted from 1.
    pub at_write: u64,
    pub what: Crash,
    /// Every correct replica at once, not only the one that writes.
    pub all: bool,
    pub down_ms: u64,
}

#[derive(Clone, Debug)]
pub struct SimConfig {
    pub seed: u64,
    pub n: u32,
    pub behaviour: Behaviour,
    pub clients: u32,
    pub requests_per_client: u64,
    /// Every how many of its requests a client confirms its reports (0:
    /// never).
    pub confirm_every: u64,
    /// Requests a client has outstanding, at most.
    pub window: u64,
    pub resend_ms: u64,
    /// Delay of each message, uniform in this range.
    pub delay_ms: (u64, u64),
    /// Loss and duplication while network faults last.
    pub loss: f64,
    pub duplicate: f64,
    /// Cut one correct replica off once while network faults last.
    pub isolate: bool,
    /// Network faults last until this share of the requests is answered,
    /// or this time passes.
    pub fault_share: f64,
    pub fault_max_ms: u64,
    pub tick_ms: u64,
    /// Every request must be answered this long after the network faults
    /// stop.
    pub settle_ms: u64,
    /// Time the run continues after the last answer, so proofs spread.
    pub drain_ms: u64,
    pub max_events: u64,
    pub batch_max: usize,
    pub pipeline: u64,
    pub checkpoint_every: u64,
    pub log_window: u64,
    pub view_timeout_ms: u64,
    pub status_ms: u64,
    /// Replicas write down what they may not forget.
    pub durable: bool,
    pub crashes: Option<Crashes>,
    /// Signatures that held which each replica remembers, about; 0 for none.
    /// It changes no answer, only how long a run takes.
    pub remember: usize,
}

impl SimConfig {
    pub fn new(seed: u64, n: u32, behaviour: Behaviour) -> Self {
        Self {
            seed,
            n,
            behaviour,
            clients: 4,
            requests_per_client: 150,
            confirm_every: 0,
            window: 4,
            resend_ms: 300,
            delay_ms: (1, 20),
            loss: 0.02,
            duplicate: 0.02,
            isolate: true,
            fault_share: 0.5,
            fault_max_ms: 20_000,
            tick_ms: 10,
            settle_ms: 60_000,
            drain_ms: 3_000,
            max_events: 20_000_000,
            batch_max: 64,
            pipeline: 4,
            checkpoint_every: 16,
            log_window: 64,
            view_timeout_ms: 400,
            status_ms: 50,
            durable: false,
            crashes: None,
            remember: 0,
        }
    }

    /// A short run of two clients with frequent checkpoints, on a network
    /// without faults of its own.
    pub fn short(seed: u64, n: u32, behaviour: Behaviour) -> Self {
        let mut cfg = Self::new(seed, n, behaviour).quiet(5);
        cfg.delay_ms = (1, 10);
        cfg.clients = 2;
        cfg.requests_per_client = 20;
        cfg.checkpoint_every = 4;
        cfg.log_window = 16;
        cfg.batch_max = 4;
        cfg.drain_ms = 1_000;
        cfg
    }

    /// Correct replicas stop as `crashes` says.
    pub fn crashing(mut self, crashes: Crashes) -> Self {
        self.durable = true;
        self.crashes = Some(crashes);
        self
    }

    /// No network faults, a fixed delay: for measurements.
    pub fn quiet(mut self, delay_ms: u64) -> Self {
        self.delay_ms = (delay_ms, delay_ms);
        self.loss = 0.0;
        self.duplicate = 0.0;
        self.isolate = false;
        self.fault_share = 0.0;
        self.fault_max_ms = 0;
        self
    }
}

#[derive(Clone, Debug, Default)]
pub struct SimReport {
    pub seed: u64,
    pub n: u32,
    pub behaviour: &'static str,
    /// FNV-1a over every event in order: equal for two runs of one seed.
    pub history_hash: u64,
    pub requests: u64,
    pub answered: u64,
    /// Highest sequence number a correct replica executed.
    pub executed: u64,
    /// How far behind it the last correct replica ends.
    pub behind: u64,
    pub max_view: u64,
    pub view_changes: u64,
    pub state_transfers: u64,
    /// (observer, accused, kind of proof) for every exclusion by a correct
    /// replica.
    pub exclusions: Vec<(u32, u32, &'static str)>,
    /// Faulty replicas whose fault reached a correct replica in provable
    /// form.
    pub provable_faults: BTreeSet<u32>,
    pub faults_end_ms: u64,
    pub end_ms: u64,
    /// After the network faults stop, until every request is answered.
    pub done_after_ms: Option<u64>,
    pub first_view_change_ms: Option<u64>,
    /// When the last correct replica first entered a view after view 0.
    pub all_new_view_ms: Option<u64>,
    pub events: u64,
    /// Messages and bytes between replicas, and between clients and
    /// replicas (both directions).
    pub messages: u64,
    pub bytes: u64,
    pub client_messages: u64,
    pub client_bytes: u64,
    pub lost: u64,
    pub duplicated: u64,
    pub cut_off: u64,
    /// Time from a request's first sending to its accepted result.
    pub latency_ms: Vec<u64>,
    /// Times a correct replica put something on its disk, and restarts.
    pub writes: u64,
    pub restarts: u64,
    /// Up to three messages of each kind, encoded.
    pub samples: BTreeMap<&'static str, Vec<Vec<u8>>>,
    pub violations: Vec<String>,
}

impl SimReport {
    pub fn passed(&self) -> bool {
        self.violations.is_empty()
    }
}

/// SplitMix64.
#[derive(Clone, Debug)]
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Self(seed)
    }
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    fn range(&mut self, lo: u64, hi: u64) -> u64 {
        lo + self.next() % (hi.saturating_sub(lo) + 1)
    }
    fn chance(&mut self, p: f64) -> bool {
        p > 0.0 && ((self.next() >> 11) as f64 / (1u64 << 53) as f64) < p
    }
}

/// Request number `seq` of a client: orders around one price, every
/// fifth a cancel, and a confirmation every `confirm_every`.
pub fn make_request(rng: &mut Rng, seq: u64, confirm_every: u64) -> Request {
    if confirm_every > 0 && seq.is_multiple_of(confirm_every) {
        // Each request has an answer, so there are this many reports.
        Request::Confirm { through: seq - 1 }
    } else if seq > 3 && rng.chance(0.2) {
        Request::Cancel {
            cl_ord_id: rng.range(1, seq - 1),
        }
    } else {
        Request::NewOrder {
            cl_ord_id: seq,
            side: if rng.next().is_multiple_of(2) {
                SIDE_BID
            } else {
                SIDE_ASK
            },
            price: 97 + rng.range(0, 6) as i64,
            quantity: rng.range(1, 5),
        }
    }
}

enum Ev {
    Tick,
    /// A stopped replica starts again.
    Start(u32),
    Deliver(Box<Delivery>),
}

struct Delivery {
    from: Dest,
    to: Dest,
    msg: Msg,
    /// The faulty replica whose altered message this is.
    faulty: Option<u32>,
}

/// What a correct replica has signed, to see that it never contradicts
/// itself, whatever it forgot.
#[derive(Default)]
struct Said {
    headers: BTreeMap<(u32, u64, u64), Digest>,
    votes: BTreeMap<(u32, u8, u64, u64), Digest>,
    checkpoints: BTreeMap<(u32, u64), Digest>,
    /// The highest view each has asked for.
    left: BTreeMap<u32, u64>,
    /// Views in which a replica signed a commit, by place.
    commits: BTreeMap<(u32, u64), (u64, Digest)>,
}

struct Sim {
    cfg: SimConfig,
    verifier: Verifier,
    rng: Rng,
    now: u64,
    order: u64,
    events: BTreeMap<(u64, u64), Ev>,
    replicas: Vec<Replica>,
    keys: Vec<Keypair>,
    clients: Vec<Client>,
    client_rngs: Vec<Rng>,
    faulty: BTreeSet<u32>,
    faulting: bool,
    /// (replica, from, until)
    isolation: Option<(u32, u64, u64)>,
    report: SimReport,
    equiv_variant: BTreeSet<u32>,
    equiv_original: BTreeSet<u32>,
    ckpt_seen: BTreeMap<(u32, u32, u64), BTreeSet<Digest>>,
    corrupt_candidates: Vec<(u32, u64, Digest)>,
    disks: Vec<Option<Store<MemStorage>>>,
    down: BTreeSet<u32>,
    said: Said,
    /// Batches executed by replicas that were stopped later.
    history: Vec<(u32, Executed)>,
}

/// What one replica executed: place, digest and batch.
type Executed = Vec<(u64, Digest, Vec<ClientRequest>)>;

fn fnv(h: &mut u64, bytes: &[u8]) {
    for &b in bytes {
        *h ^= u64::from(b);
        *h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
}

fn dest_code(d: Dest) -> u64 {
    match d {
        Dest::Replica(r) => u64::from(r),
        Dest::Client(c) => 1_000_000 + u64::from(c),
    }
}

fn replica_config(cfg: &SimConfig, verifier: &Verifier, i: u32, faulty: bool) -> ReplicaConfig {
    let verifier = match cfg.remember {
        0 => verifier.clone(),
        most => verifier.remembering(most),
    };
    let mut rc = ReplicaConfig::new(i, verifier);
    rc.batch_max = cfg.batch_max;
    rc.pipeline = cfg.pipeline;
    rc.checkpoint_every = cfg.checkpoint_every;
    rc.window = cfg.log_window;
    rc.view_timeout_ms = cfg.view_timeout_ms;
    rc.status_ms = cfg.status_ms;
    rc.replies_kept = (cfg.window as usize * 4).max(16);
    rc.keep_history = true;
    rc.durable = cfg.durable && !faulty;
    if faulty {
        rc.fault = cfg.behaviour.fault();
    }
    rc
}

impl Sim {
    fn new(cfg: SimConfig) -> Self {
        let n = cfg.n;
        let keys: Vec<Keypair> = (0..n)
            .map(|i| Keypair::derived("replica", cfg.seed, i))
            .collect();
        let client_keys: Vec<Keypair> = (0..cfg.clients)
            .map(|c| Keypair::derived("client", cfg.seed, c))
            .collect();
        let verifier = Verifier::new(
            keys.iter().map(Keypair::public).collect(),
            client_keys
                .iter()
                .enumerate()
                .map(|(c, k)| (c as u32, k.public()))
                .collect(),
        );
        let faulty: BTreeSet<u32> = cfg.behaviour.faulty(n, verifier.f).into_iter().collect();
        let replicas = (0..n)
            .map(|i| {
                let faulty = faulty.contains(&i);
                Replica::new(
                    replica_config(&cfg, &verifier, i, faulty),
                    keys[i as usize].clone(),
                )
            })
            .collect();
        let disk = |i| {
            let own = cfg.durable && !faulty.contains(&i);
            own.then(|| Store::open(MemStorage::new()).ok().map(|(s, _)| s))
                .flatten()
        };
        let disks = (0..n).map(disk).collect();
        let clients = client_keys
            .into_iter()
            .enumerate()
            .map(|(c, k)| {
                Client::new(
                    c as u32,
                    k,
                    verifier.clone(),
                    cfg.window,
                    cfg.resend_ms,
                    cfg.requests_per_client,
                )
            })
            .collect();
        let mut rng = Rng(cfg.seed ^ 0x5EED_BF70);
        let client_rngs = (0..cfg.clients).map(|_| Rng(rng.next())).collect();
        let correct: Vec<u32> = (0..n).filter(|i| !faulty.contains(i)).collect();
        let isolation = if cfg.behaviour == Behaviour::BadNewView {
            Some((0, 100, 1_500))
        } else if cfg.isolate && !correct.is_empty() {
            let r = correct[rng.range(0, correct.len() as u64 - 1) as usize];
            let from = rng.range(200, 2_000);
            Some((r, from, from + rng.range(300, 1_500)))
        } else {
            None
        };
        let report = SimReport {
            seed: cfg.seed,
            n,
            behaviour: cfg.behaviour.name(),
            history_hash: 0xcbf2_9ce4_8422_2325,
            requests: u64::from(cfg.clients) * cfg.requests_per_client,
            ..SimReport::default()
        };
        let faulting = cfg.fault_max_ms > 0;
        Self {
            cfg,
            verifier,
            rng,
            now: 0,
            order: 0,
            events: BTreeMap::new(),
            replicas,
            keys,
            clients,
            client_rngs,
            faulty,
            faulting,
            isolation,
            report,
            equiv_variant: BTreeSet::new(),
            equiv_original: BTreeSet::new(),
            ckpt_seen: BTreeMap::new(),
            corrupt_candidates: Vec::new(),
            disks,
            down: BTreeSet::new(),
            said: Said::default(),
            history: Vec::new(),
        }
    }

    fn at(&mut self, t: u64, ev: Ev) {
        self.order += 1;
        self.events.insert((t, self.order), ev);
    }

    fn violation(&mut self, v: String) {
        if self.report.violations.len() < 50 {
            self.report.violations.push(v);
        }
    }

    // -------------------------------------------------------------- network

    fn net(&mut self, from: Dest, to: Dest, msg: Msg, faulty: Option<u32>) {
        if let Some((iso, t0, t1)) = self.isolation {
            let cut = from == Dest::Replica(iso) || to == Dest::Replica(iso);
            if cut && self.now >= t0 && self.now < t1 {
                self.report.cut_off += 1;
                return;
            }
        }
        if self.faulting && self.rng.chance(self.cfg.loss) {
            self.report.lost += 1;
            return;
        }
        let copies = if self.faulting && self.rng.chance(self.cfg.duplicate) {
            self.report.duplicated += 1;
            2
        } else {
            1
        };
        let bytes = msg.encode();
        if self.cfg.durable {
            let back = decode(&bytes).map(|m| m.encode());
            if back.as_ref() != Ok(&bytes) {
                self.violation(format!("a {} does not survive the wire", msg.kind()));
            }
            let samples = self.report.samples.entry(msg.kind()).or_default();
            if samples.len() < 3 {
                samples.push(bytes.clone());
            }
        }
        let len = bytes.len() as u64;
        let between_replicas = matches!((from, to), (Dest::Replica(_), Dest::Replica(_)));
        if between_replicas {
            self.report.messages += copies;
            self.report.bytes += copies * len;
        } else {
            self.report.client_messages += copies;
            self.report.client_bytes += copies * len;
        }
        for _ in 0..copies {
            let delay = self.rng.range(self.cfg.delay_ms.0, self.cfg.delay_ms.1);
            let ev = Ev::Deliver(Box::new(Delivery {
                from,
                to,
                msg: msg.clone(),
                faulty,
            }));
            self.at(self.now + delay, ev);
        }
    }

    /// Sends what replica `r` said in one step: altered if it is faulty,
    /// otherwise after what it may not forget is on its disk.
    fn dispatch(&mut self, r: u32, sends: Vec<Send>) {
        if !self.write(r) {
            return;
        }
        for s in sends {
            let msgs = if self.faulty.contains(&r) {
                let b = self.cfg.behaviour;
                let Some(key) = self.keys.get(r as usize) else {
                    return;
                };
                alter(b, key, &self.verifier, r, s.to, s.msg)
            } else {
                if self.cfg.durable {
                    self.listen(r, &s.msg);
                }
                vec![(s.msg, false)]
            };
            for (m, altered) in msgs {
                self.net(Dest::Replica(r), s.to, m, altered.then_some(r));
            }
        }
    }

    // -------------------------------------------------------------- disks

    /// Writes what a replica's last step left to write; false if the replica
    /// was stopped at it before it could say anything.
    fn write(&mut self, r: u32) -> bool {
        let i = r as usize;
        let (Some(rep), Some(Some(disk))) = (self.replicas.get_mut(i), self.disks.get_mut(i))
        else {
            return true;
        };
        let kept: Vec<Kept> = rep.take_kept();
        let renew = rep.stable_seq() > disk.stable_seq();
        let memory = rep.memory().filter(|_| renew);
        if kept.is_empty() && memory.is_none() {
            return true;
        }
        self.report.writes += 1;
        let crash = self
            .cfg
            .crashes
            .filter(|c| c.at_write == self.report.writes);
        let before = disk.files().clone();
        let done = match memory {
            Some(m) => disk.renew(&m),
            None => disk.append(&kept),
        };
        if let Err(e) = done {
            self.violation(format!("replica {r} cannot write: {e}"));
        }
        let Some(crash) = crash else {
            return true;
        };
        if crash.what == Crash::Lost {
            if let Some(Some(disk)) = self.disks.get_mut(i) {
                disk.replace_files(before);
            }
        }
        let who: Vec<u32> = if crash.all {
            (0..self.cfg.n)
                .filter(|r| !self.faulty.contains(r))
                .collect()
        } else {
            vec![r]
        };
        for r in who {
            self.down.insert(r);
            self.at(self.now + crash.down_ms, Ev::Start(r));
        }
        crash.what == Crash::Said
    }

    /// Starts a stopped replica from its files alone.
    fn start(&mut self, r: u32) {
        let i = r as usize;
        self.down.remove(&r);
        let Some(files) = self.disks.get_mut(i).and_then(Option::take) else {
            return;
        };
        let cfg = replica_config(&self.cfg, &self.verifier, r, false);
        let started = Store::open(files.into_files())
            .map_err(|e| e.to_string())
            .and_then(|(disk, memory)| {
                let key = self.keys[i].clone();
                let rep = Replica::restore(cfg, key, memory, self.now)?;
                Ok((disk, rep))
            });
        match started {
            Ok((disk, rep)) => {
                let old = std::mem::replace(&mut self.replicas[i], rep);
                self.history.push((r, old.executed().to_vec()));
                self.disks[i] = Some(disk);
                self.report.restarts += 1;
            }
            Err(e) => self.violation(format!("replica {r} does not start again: {e}")),
        }
    }

    /// Checks what a correct replica signs against all it signed before.
    fn listen(&mut self, r: u32, msg: &Msg) {
        let said = &mut self.said;
        let same = |old: Digest, new: &Digest| old == *new;
        let ok = match msg {
            Msg::PrePrepare(p) => {
                let h = p.header;
                let own = self.verifier.primary(h.view) == r;
                !own || same(
                    *said.headers.entry((r, h.view, h.seq)).or_insert(h.digest),
                    &h.digest,
                )
            }
            Msg::NewView(nv) => {
                nv.replica != r || {
                    let mut ok = true;
                    for p in &nv.proposals {
                        let h = p.header;
                        let first = *said.headers.entry((r, h.view, h.seq)).or_insert(h.digest);
                        ok &= same(first, &h.digest);
                    }
                    ok
                }
            }
            Msg::Vote(v) if v.replica == r => {
                let phase = u8::from(v.phase == Phase::Commit);
                let new = !said.votes.contains_key(&(r, phase, v.view, v.seq));
                let first = *said
                    .votes
                    .entry((r, phase, v.view, v.seq))
                    .or_insert(v.digest);
                if phase == 1 {
                    let last = said.commits.entry((r, v.seq)).or_insert((v.view, v.digest));
                    if v.view >= last.0 {
                        *last = (v.view, v.digest);
                    }
                }
                // Old votes are sent again to replicas that are behind.
                let late = new && said.left.get(&r).is_some_and(|left| v.view < *left);
                same(first, &v.digest) && !late
            }
            Msg::Checkpoint(c) if c.replica == r => same(
                *said.checkpoints.entry((r, c.seq)).or_insert(c.state),
                &c.state,
            ),
            Msg::ViewChange(vc) if vc.replica == r => {
                let left = said.left.entry(r).or_insert(vc.view);
                *left = vc.view.max(*left);
                // Each commit it signed above its checkpoint is in it.
                let commits = said.commits.range((r, vc.stable_seq + 1)..=(r, u64::MAX));
                let shown = |seq: u64, view: u64, d: Digest| {
                    vc.prepared.iter().any(|c| {
                        let h = c.header;
                        h.seq == seq && (h.view > view || (h.view == view && h.digest == d))
                    })
                };
                commits
                    .into_iter()
                    .all(|((_, seq), (view, d))| shown(*seq, *view, *d))
            }
            _ => true,
        };
        if !ok {
            self.violation(format!(
                "replica {r} contradicts what it signed: {}",
                msg.kind()
            ));
        }
    }

    /// Notes what a correct replica receives from a faulty one, to know
    /// whether a provable fault reached it.
    fn observe(&mut self, from: Dest, r: u32, msg: &Msg, faulty: Option<u32>) {
        let Dest::Replica(b) = from else {
            return;
        };
        if !self.faulty.contains(&b) {
            return;
        }
        let behaviour = self.cfg.behaviour;
        match (behaviour, msg) {
            (Behaviour::EquivocatingPrimary, Msg::PrePrepare(p))
                if self.verifier.primary(p.header.view) == b =>
            {
                if faulty.is_some() {
                    self.equiv_variant.insert(b);
                } else if !p.batch.is_empty() {
                    self.equiv_original.insert(b);
                }
                if self.equiv_variant.contains(&b) && self.equiv_original.contains(&b) {
                    self.report.provable_faults.insert(b);
                }
            }
            (Behaviour::ForgedRequest, Msg::PrePrepare(_))
            | (Behaviour::ForgedEmbedding, Msg::Vote(_))
            | (Behaviour::BadNewView, Msg::NewView(_)) => {
                if faulty.is_some() {
                    self.report.provable_faults.insert(b);
                }
            }
            (Behaviour::ConflictingCheckpoints, Msg::Checkpoint(c)) => {
                let Some(rep) = self.replicas.get(r as usize) else {
                    return;
                };
                if c.seq > rep.stable_seq() {
                    let seen = self.ckpt_seen.entry((r, b, c.seq)).or_default();
                    seen.insert(c.state);
                    if seen.len() >= 2 {
                        self.report.provable_faults.insert(b);
                    }
                } else if c.seq == rep.stable_seq() && c.state != rep.stable_state() {
                    self.report.provable_faults.insert(b);
                }
            }
            (Behaviour::CorruptState, Msg::Checkpoint(c)) => {
                let Some(rep) = self.replicas.get(r as usize) else {
                    return;
                };
                if c.seq >= rep.stable_seq() {
                    self.corrupt_candidates.push((b, c.seq, c.state));
                }
            }
            _ => {}
        }
    }

    // -------------------------------------------------------------- clients

    fn tick(&mut self) {
        for r in 0..self.cfg.n {
            let now = self.now;
            let sends = match self.replicas.get_mut(r as usize) {
                Some(rep) if !self.down.contains(&r) => rep.on_tick(now),
                _ => continue,
            };
            self.dispatch(r, sends);
        }
        for c in 0..self.clients.len() {
            let now = self.now;
            let (Some(client), Some(rng)) = (self.clients.get_mut(c), self.client_rngs.get_mut(c))
            else {
                continue;
            };
            let every = self.cfg.confirm_every;
            let reqs = client.poll(now, |seq| make_request(rng, seq, every));
            for req in reqs {
                for r in 0..self.cfg.n {
                    self.net(
                        Dest::Client(c as u32),
                        Dest::Replica(r),
                        Msg::Request(req.clone()),
                        None,
                    );
                }
            }
        }
    }

    fn answered(&self) -> u64 {
        self.clients.iter().map(|c| c.accepted().len() as u64).sum()
    }

    fn all_done(&self) -> bool {
        self.clients.iter().all(Client::done)
    }

    fn deliver(&mut self, from: Dest, to: Dest, msg: Msg, faulty: Option<u32>) {
        match to {
            Dest::Replica(r) if self.down.contains(&r) => {}
            Dest::Replica(r) => {
                if !self.faulty.contains(&r) {
                    self.observe(from, r, &msg, faulty);
                }
                let now = self.now;
                let sends = match self.replicas.get_mut(r as usize) {
                    Some(rep) => rep.on_message(from, msg, now),
                    None => return,
                };
                self.dispatch(r, sends);
            }
            Dest::Client(c) => {
                if let Msg::Reply(reply) = msg {
                    let now = self.now;
                    if let Some(client) = self.clients.get_mut(c as usize) {
                        if let Some(seq) = client.on_reply(&reply, now) {
                            if let Some((_, lat)) = client.accepted().get(&seq) {
                                self.report.latency_ms.push(*lat);
                            }
                        }
                    }
                }
            }
        }
    }

    // -------------------------------------------------------------- run

    fn run(mut self) -> SimReport {
        self.at(0, Ev::Tick);
        let total = self.report.requests;
        let mut done_at: Option<u64> = None;
        while let Some(((t, _), ev)) = self.events.pop_first() {
            self.now = t;
            self.report.events += 1;
            if self.report.events > self.cfg.max_events {
                self.violation(format!("more than {} events", self.cfg.max_events));
                break;
            }
            let mut h = self.report.history_hash;
            fnv(&mut h, &t.to_le_bytes());
            match ev {
                Ev::Tick => {
                    fnv(&mut h, b"tick");
                    self.report.history_hash = h;
                    if self.faulting
                        && (self.answered() as f64 >= self.cfg.fault_share * total as f64
                            || t >= self.cfg.fault_max_ms)
                    {
                        self.faulting = false;
                        self.report.faults_end_ms = t;
                    }
                    self.tick();
                    self.at(t + self.cfg.tick_ms, Ev::Tick);
                }
                Ev::Start(r) => self.start(r),
                Ev::Deliver(d) => {
                    let Delivery {
                        from,
                        to,
                        msg,
                        faulty,
                    } = *d;
                    fnv(&mut h, &dest_code(from).to_le_bytes());
                    fnv(&mut h, &dest_code(to).to_le_bytes());
                    fnv(&mut h, msg.kind().as_bytes());
                    self.report.history_hash = h;
                    self.deliver(from, to, msg, faulty);
                }
            }
            if done_at.is_none() && self.all_done() {
                done_at = Some(t);
                self.report.done_after_ms = Some(t.saturating_sub(self.report.faults_end_ms));
            }
            if let Some(d) = done_at {
                if t >= d + self.cfg.drain_ms {
                    break;
                }
            } else if !self.faulting && t > self.report.faults_end_ms + self.cfg.settle_ms {
                let a = self.answered();
                self.violation(format!(
                    "not every request answered {} ms after the network faults ({a} of {total})",
                    self.cfg.settle_ms
                ));
                break;
            }
        }
        self.report.end_ms = self.now;
        self.report.answered = self.answered();
        self.check();
        self.report
    }

    // -------------------------------------------------------------- checks

    fn check(&mut self) {
        let correct: Vec<usize> = (0..self.cfg.n)
            .filter(|i| !self.faulty.contains(i))
            .map(|i| i as usize)
            .collect();
        let k = self.cfg.checkpoint_every.max(1);

        // Agreement.
        let mut agreed: BTreeMap<u64, (Digest, Vec<ClientRequest>)> = BTreeMap::new();
        let mut problems = Vec::new();
        for &i in &correct {
            let Some(rep) = self.replicas.get(i) else {
                continue;
            };
            let earlier = self.history.iter().filter(|(r, _)| *r as usize == i);
            let earlier = earlier.flat_map(|(_, all)| all);
            for (s, d, batch) in earlier.chain(rep.executed()) {
                match agreed.get(s) {
                    Some((d0, _)) if d0 != d => {
                        problems.push(format!("replicas disagree at sequence number {s}"));
                    }
                    Some(_) => {}
                    None => {
                        agreed.insert(*s, (*d, batch.clone()));
                    }
                }
            }
        }

        let last = agreed.keys().next_back().copied().unwrap_or(0);
        for &i in &correct {
            let at = self.replicas.get(i).map_or(0, Replica::last_executed);
            self.report.behind = self.report.behind.max(last - at);
        }

        // Reference: apply the agreed batches.
        let mut wanted: BTreeSet<u64> = BTreeSet::new();
        for &i in &correct {
            if let Some(rep) = self.replicas.get(i) {
                wanted.insert(rep.last_executed());
                for (s, _) in rep.checkpoint_states() {
                    wanted.insert(*s);
                }
            }
        }
        let last = agreed.keys().next_back().copied().unwrap_or(0);
        let mut reference = Executor::new((self.cfg.window as usize * 4).max(16));
        let mut results: BTreeMap<(u32, u64), Vec<Report>> = BTreeMap::new();
        let mut ref_bytes: BTreeMap<u64, Vec<u8>> = BTreeMap::new();
        let mut ref_digest: BTreeMap<u64, Digest> = BTreeMap::new();
        if wanted.contains(&0) {
            ref_bytes.insert(0, reference.state_bytes());
        }
        for s in 1..=last {
            let Some((_, batch)) = agreed.get(&s) else {
                problems.push(format!("no correct replica executed sequence number {s}"));
                break;
            };
            for r in batch {
                if let Applied::Done(result) = reference.apply(r, false) {
                    if !self.verifier.request_ok(r) {
                        problems.push(format!(
                            "an applied request is not validly signed (client {}, {})",
                            r.client, r.client_seq
                        ));
                    }
                    results.insert((r.client, r.client_seq), result);
                }
            }
            if s.is_multiple_of(k) {
                ref_digest.insert(s, reference.state_digest());
            }
            if wanted.contains(&s) {
                ref_bytes.insert(s, reference.state_bytes());
            }
        }
        for &i in &correct {
            let Some(rep) = self.replicas.get(i) else {
                continue;
            };
            for (s, bytes) in rep.checkpoint_states() {
                if ref_bytes.get(s) != Some(bytes) {
                    problems.push(format!(
                        "replica {i}: state at checkpoint {s} differs from the reference"
                    ));
                }
            }
            let end = rep.executor().state_bytes();
            if ref_bytes.get(&rep.last_executed()) != Some(&end) {
                problems.push(format!(
                    "replica {i}: final state at {} differs from the reference",
                    rep.last_executed()
                ));
            }
        }

        // Clients.
        for c in &self.clients {
            for (seq, (result, _)) in c.accepted() {
                match results.get(&(c.id(), *seq)) {
                    Some(r) if r == result => {}
                    Some(_) => problems.push(format!(
                        "client {} accepted a result for {seq} that differs from the reference",
                        c.id()
                    )),
                    None => problems.push(format!(
                        "client {} accepted a result for {seq}, which was never applied",
                        c.id()
                    )),
                }
            }
        }

        // Exclusions.
        for &i in &correct {
            let Some(rep) = self.replicas.get(i) else {
                continue;
            };
            for (accused, proof) in rep.excluded() {
                self.report
                    .exclusions
                    .push((i as u32, *accused, proof.kind()));
                match verify_proof(proof, &self.verifier) {
                    Ok(who) if who == *accused => {}
                    _ => problems.push(format!(
                        "replica {i} excluded {accused} on a proof that does not convict it"
                    )),
                }
                if !self.faulty.contains(accused) {
                    problems.push(format!("correct replica {accused} excluded by replica {i}"));
                }
            }
        }
        for (b, seq, state) in self.corrupt_candidates.clone() {
            if ref_digest.get(&seq).is_some_and(|d| *d != state) {
                self.report.provable_faults.insert(b);
            }
        }
        for b in self.report.provable_faults.clone() {
            for &i in &correct {
                let has = self
                    .replicas
                    .get(i)
                    .is_some_and(|rep| rep.excluded().contains_key(&b));
                if !has {
                    problems.push(format!(
                        "replica {i} did not exclude faulty replica {b} after a provable fault"
                    ));
                }
            }
        }

        // Summary.
        for &i in &correct {
            if let Some(rep) = self.replicas.get(i) {
                let st = rep.stats();
                self.report.executed = self.report.executed.max(rep.last_executed());
                self.report.max_view = self.report.max_view.max(rep.view());
                self.report.view_changes += st.view_changes;
                self.report.state_transfers += st.state_transfers;
                if let Some(t) = st.first_view_change_ms {
                    self.report.first_view_change_ms =
                        Some(self.report.first_view_change_ms.map_or(t, |x| x.min(t)));
                }
            }
        }
        let firsts: Vec<Option<u64>> = correct
            .iter()
            .filter_map(|&i| self.replicas.get(i))
            .map(|r| r.stats().first_new_view_ms)
            .collect();
        if firsts.iter().all(Option::is_some) {
            self.report.all_new_view_ms = firsts.into_iter().flatten().max();
        }
        for p in problems {
            self.violation(p);
        }
    }
}

/// Runs one simulation.
pub fn run(cfg: SimConfig) -> SimReport {
    Sim::new(cfg).run()
}
