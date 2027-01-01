//! One replica of the Byzantine-fault-tolerant ordering protocol: PBFT with
//! signatures (Castro and Liskov, "Practical Byzantine Fault Tolerance",
//! OSDI 1999) over n = 3f + 1 replicas, ordering batches of signed client
//! requests that each replica applies to its own copy of the gateway state.
//!
//! Normal case: the primary of view v (replica v mod n) assigns a sequence
//! number to a batch and signs (view, seq, digest); backups that accept it
//! send a prepare; with 2f prepares of distinct backups a replica has
//! prepared the batch and sends a commit; with 2f + 1 commits for one
//! (view, digest) it executes the batch in sequence order and signs a reply
//! to each client. Prepares and commits embed the primary's signature, so
//! a replica can only vote for a batch the primary signed.
//!
//! Every `checkpoint_every` sequence numbers a replica signs the SHA-256 of
//! its state; 2f + 1 matching checkpoints make it stable, which discards the
//! log below it and lets a replica that fell behind fetch the state and
//! check it against the digest.
//!
//! A replica that waits too long for a request it knows starts a view
//! change: it sends its stable checkpoint and every batch it prepared since;
//! the next primary collects 2f + 1 of these and sends a new view whose
//! proposals any replica recomputes from the view changes it carries. A
//! replica moves past a view whose new view does not come only once 2f + 1
//! replicas asked for that view, so a replica cut off from the others does
//! not run ahead alone.
//!
//! A replica that receives evidence of a fault ([`Proof`]) checks it,
//! ignores every later message of the replica it convicts, sends it to the
//! others, and leaves a view whose primary it convicted. Quorums stay 2f + 1
//! of n.
//!
//! The replica does no I/O and reads no clock: the caller delivers messages
//! and the time in milliseconds and sends what each call returns. With
//! `ReplicaConfig::durable`, each call also leaves records of what it may not
//! forget ([`Replica::take_kept`]); the caller puts them on disk before it
//! sends the messages, and a replica restored from them
//! ([`Replica::restore`]) goes on without contradicting itself. Without
//! them, a replica that crashes counts as one of the f faults.

use std::collections::{BTreeMap, BTreeSet};
use std::mem;

use crate::crypto::{sha256, Digest, Keypair};
use crate::exec::{Applied, Executor};
use crate::msg::{
    batch_digest, CheckpointMsg, ClientRequest, Header, Msg, NewView, Phase, PreparedCert,
    Proposal, ReplicaId, Reply, Status, ViewChange, Vote,
};
use crate::proof::{proposals_for, verify_proof, Proof, Verifier};
use crate::store::{Kept, Memory, Stable};

/// How many views above its own a replica keeps headers and votes of. What
/// it drops is sent again once it is in that view.
const VIEWS_AHEAD: u64 = 16;
/// How far above a client's next number its requests are kept.
const REQUESTS_AHEAD: u64 = 256;

/// A fault a replica can be given, to model a faulty replica in tests and
/// measurements.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    /// Applies every new order with one more lot than requested.
    CorruptExecution,
    /// As primary, proposes each batch in reverse order (one consistent
    /// proposal to every backup).
    ReorderProposals,
}

#[derive(Clone, Debug)]
pub struct ReplicaConfig {
    pub id: ReplicaId,
    pub verifier: Verifier,
    /// Requests per batch, at most.
    pub batch_max: usize,
    /// Batches the primary has proposed and not yet executed, at most.
    pub pipeline: u64,
    pub checkpoint_every: u64,
    /// Sequence numbers above the stable checkpoint that are accepted.
    pub window: u64,
    /// The first view-change timeout; it doubles after each view change
    /// that executes nothing, up to `max_timeout_ms`.
    pub view_timeout_ms: u64,
    pub max_timeout_ms: u64,
    /// Status messages, and the resending of what may have been lost.
    pub status_ms: u64,
    /// Replies kept per client (at least the clients' window).
    pub replies_kept: usize,
    /// Keep every executed batch and the state at every own checkpoint
    /// (for checks).
    pub keep_history: bool,
    pub fault: Option<Fault>,
    /// Leave records of what may not be forgotten.
    pub durable: bool,
    /// Leave the signature of every reply to the caller.
    pub unsigned_replies: bool,
}

impl ReplicaConfig {
    /// For replicas that run as processes: one batch at a time, and a large
    /// one if need be. What arrives while a batch is on its way makes the
    /// next one larger, and where the waits for the disk set the pace, as with
    /// several replicas on one disk, fewer and larger batches order more.
    pub fn for_processes(id: ReplicaId, verifier: Verifier) -> Self {
        Self {
            pipeline: 1,
            batch_max: 256,
            ..Self::new(id, verifier)
        }
    }

    /// Replies kept per client, unless set otherwise.
    pub const KEPT: usize = 16;

    pub fn new(id: ReplicaId, verifier: Verifier) -> Self {
        Self {
            id,
            verifier,
            batch_max: 64,
            pipeline: 4,
            checkpoint_every: 16,
            window: 64,
            view_timeout_ms: 400,
            max_timeout_ms: 6_400,
            status_ms: 50,
            replies_kept: Self::KEPT,
            keep_history: false,
            fault: None,
            durable: false,
            unsigned_replies: false,
        }
    }
}

/// Where a message goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Dest {
    Replica(ReplicaId),
    Client(u32),
}

#[derive(Clone, Debug)]
pub struct Send {
    pub to: Dest,
    pub msg: Msg,
}

/// Counters of one replica.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReplicaStats {
    pub view_changes: u64,
    pub new_views: u64,
    pub state_transfers: u64,
    pub batches: u64,
    pub requests: u64,
    /// The first time this replica entered a view after view 0.
    pub first_new_view_ms: Option<u64>,
    /// The first time it started a view change.
    pub first_view_change_ms: Option<u64>,
}

#[derive(Default)]
struct Slot {
    /// Every validated proposal for this sequence number, by digest.
    batches: BTreeMap<Digest, Proposal>,
    /// The header accepted in each view.
    accepted: BTreeMap<u64, Header>,
    prepares: BTreeMap<(u64, Digest), BTreeMap<ReplicaId, Vote>>,
    commits: BTreeMap<(u64, Digest), BTreeSet<ReplicaId>>,
    /// Prepared in the highest view so far.
    prepared: Option<PreparedCert>,
    /// This replica's own votes, kept to resend.
    own: Vec<Vote>,
}

pub struct Replica {
    cfg: ReplicaConfig,
    key: Keypair,
    now: u64,
    view: u64,
    changing: bool,
    view_started: u64,
    vc_deadline: u64,
    timeout: u64,
    exec: Executor,
    last_exec: u64,
    stable_seq: u64,
    stable_state: Digest,
    stable_cert: Vec<CheckpointMsg>,
    own_ckpts: BTreeMap<u64, (Digest, Vec<u8>)>,
    ckpt_msgs: BTreeMap<u64, BTreeMap<ReplicaId, CheckpointMsg>>,
    fetching: Option<(u64, Digest)>,
    slots: BTreeMap<u64, Slot>,
    headers: BTreeMap<(u64, u64), Header>,
    pending: BTreeMap<(u32, u64), (ClientRequest, u64)>,
    /// Requests whose signature held, since the last checkpoint and in the
    /// interval before it.
    verified: [BTreeSet<Digest>; 2],
    next_seq: u64,
    proposed: BTreeSet<(u32, u64)>,
    /// The view change for the highest view each replica asked for.
    vcs: BTreeMap<ReplicaId, ViewChange>,
    new_view: Option<NewView>,
    sent_new_view: BTreeSet<u64>,
    excluded: BTreeMap<ReplicaId, Proof>,
    last_status: u64,
    executed: Vec<(u64, Digest, Vec<ClientRequest>)>,
    checkpoint_states: Vec<(u64, Vec<u8>)>,
    stats: ReplicaStats,
    out: Vec<Send>,
    kept: Vec<Kept>,
}

impl Replica {
    pub fn new(cfg: ReplicaConfig, key: Keypair) -> Self {
        let timeout = cfg.view_timeout_ms;
        let keep = cfg.replies_kept;
        Self {
            cfg,
            key,
            now: 0,
            view: 0,
            changing: false,
            view_started: 0,
            vc_deadline: 0,
            timeout,
            exec: Executor::new(keep),
            last_exec: 0,
            stable_seq: 0,
            stable_state: [0; 32],
            stable_cert: Vec::new(),
            own_ckpts: BTreeMap::new(),
            ckpt_msgs: BTreeMap::new(),
            fetching: None,
            slots: BTreeMap::new(),
            headers: BTreeMap::new(),
            pending: BTreeMap::new(),
            verified: Default::default(),
            next_seq: 1,
            proposed: BTreeSet::new(),
            vcs: BTreeMap::new(),
            new_view: None,
            sent_new_view: BTreeSet::new(),
            excluded: BTreeMap::new(),
            last_status: 0,
            executed: Vec::new(),
            checkpoint_states: Vec::new(),
            stats: ReplicaStats::default(),
            out: Vec::new(),
            kept: Vec::new(),
        }
    }

    /// A replica that goes on from what it wrote down: the same view, the
    /// same votes. The batches executed since the stable checkpoint are
    /// executed again once the others have sent their commits again.
    pub fn restore(
        cfg: ReplicaConfig,
        key: Keypair,
        memory: Memory,
        now: u64,
    ) -> Result<Self, &'static str> {
        let mut r = Self::new(cfg, key);
        r.now = now;
        r.view_started = now;
        if let Some(s) = memory.stable {
            if sha256(&[&s.state]) != s.digest {
                return Err("the state is not the one of its checkpoint");
            }
            r.exec = Executor::from_state_bytes(&s.state, r.cfg.replies_kept)
                .ok_or("the state does not decode")?;
            r.last_exec = s.seq;
            r.stable_seq = s.seq;
            r.stable_state = s.digest;
            r.stable_cert = s.cert;
            r.next_seq = s.seq + 1;
            if r.cfg.keep_history {
                r.checkpoint_states.push((s.seq, s.state.clone()));
            }
            r.own_ckpts.insert(s.seq, (s.digest, s.state));
        }
        for k in memory.kept {
            r.remember(k)?;
        }
        if r.changing {
            let vc = r.view_change(r.view);
            r.vcs.insert(r.cfg.id, vc);
            r.vc_deadline = now + r.timeout;
        } else if r.is_primary() {
            // It goes on after the last number it gave out.
            let (view, last_exec) = (r.view, r.last_exec);
            for (seq, slot) in r.slots.range(last_exec + 1..) {
                let Some(h) = slot.accepted.get(&view) else {
                    continue;
                };
                r.next_seq = r.next_seq.max(seq + 1);
                for q in slot.batches.get(&h.digest).iter().flat_map(|p| &p.batch) {
                    r.proposed.insert((q.client, q.client_seq));
                }
            }
        }
        Ok(r)
    }

    fn remember(&mut self, k: Kept) -> Result<(), &'static str> {
        let id = self.cfg.id;
        match k {
            Kept::Accepted(p) => {
                let h = p.header;
                let known = |s: &Slot| s.accepted.contains_key(&h.view);
                if h.seq <= self.stable_seq || self.slots.get(&h.seq).is_some_and(known) {
                    return Ok(());
                }
                self.headers.insert((h.view, h.seq), h);
                let backup = id != self.primary(h.view);
                let slot = self.slots.entry(h.seq).or_default();
                slot.batches.insert(h.digest, p);
                slot.accepted.insert(h.view, h);
                if backup {
                    let v = Vote::new(&self.key, Phase::Prepare, &h, id);
                    slot.own.push(v);
                    let votes = slot.prepares.entry((h.view, h.digest)).or_default();
                    votes.insert(id, v);
                }
            }
            Kept::Prepared { header, prepares } => {
                if header.seq <= self.stable_seq {
                    return Ok(());
                }
                let slot = self.slots.entry(header.seq).or_default();
                let batch = slot
                    .batches
                    .get(&header.digest)
                    .map(|p| p.batch.clone())
                    .ok_or("a batch prepared without its proposal")?;
                slot.prepared = Some(PreparedCert {
                    header,
                    batch,
                    prepares,
                });
                let v = Vote::new(&self.key, Phase::Commit, &header, id);
                slot.own.push(v);
                let commits = slot.commits.entry((header.view, header.digest));
                commits.or_default().insert(id);
            }
            Kept::Leaving(view) => {
                self.view = view;
                self.changing = true;
            }
            Kept::Entered(nv) => {
                self.view = nv.view;
                self.changing = false;
                self.sent_new_view.insert(nv.view);
                // Its proposals belong to it: a primary that forgot them
                // could give their numbers to other batches.
                for p in &nv.proposals {
                    self.remember(Kept::Accepted(p.clone()))?;
                }
                self.new_view = Some(*nv);
            }
            Kept::Excluded(p) => {
                let accused = verify_proof(&p, &self.cfg.verifier)?;
                self.excluded.insert(accused, *p);
            }
        }
        Ok(())
    }

    /// The records left since the last call, to be on disk before the
    /// messages of the same calls are sent.
    pub fn take_kept(&mut self) -> Vec<Kept> {
        mem::take(&mut self.kept)
    }

    fn keep(&mut self, k: Kept) {
        if self.cfg.durable {
            self.kept.push(k);
        }
    }

    /// All a replica has to remember, from its stable checkpoint on; `None`
    /// while it does not have the state there. It makes older records
    /// unnecessary.
    pub fn memory(&self) -> Option<Memory> {
        let stable = if self.stable_seq == 0 {
            None
        } else {
            let (digest, state) = self.own_ckpts.get(&self.stable_seq)?;
            Some(Stable {
                seq: self.stable_seq,
                digest: *digest,
                cert: self.stable_cert.clone(),
                state: state.clone(),
            })
        };
        let mut kept = Vec::new();
        for p in self.excluded.values() {
            kept.push(Kept::Excluded(Box::new(p.clone())));
        }
        if let Some(nv) = &self.new_view {
            kept.push(Kept::Entered(Box::new(nv.clone())));
        }
        if self.changing {
            kept.push(Kept::Leaving(self.view));
        }
        for slot in self.slots.values() {
            // Of the views left behind only what was prepared matters: this
            // replica votes in none of them again.
            let prepared = slot.prepared.as_ref().map(|c| c.header.view);
            for h in slot.accepted.values() {
                if h.view != self.view && Some(h.view) != prepared {
                    continue;
                }
                let batch = slot.batches.get(&h.digest)?.batch.clone();
                kept.push(Kept::Accepted(Proposal { header: *h, batch }));
            }
            if let Some(c) = &slot.prepared {
                kept.push(Kept::Prepared {
                    header: c.header,
                    prepares: c.prepares.clone(),
                });
            }
        }
        Some(Memory { stable, kept })
    }

    // ------------------------------------------------------------ queries

    pub fn id(&self) -> ReplicaId {
        self.cfg.id
    }
    pub fn view(&self) -> u64 {
        self.view
    }
    pub fn changing_view(&self) -> bool {
        self.changing
    }
    pub fn last_executed(&self) -> u64 {
        self.last_exec
    }
    pub fn stable_seq(&self) -> u64 {
        self.stable_seq
    }
    pub fn stable_state(&self) -> Digest {
        self.stable_state
    }
    pub fn excluded(&self) -> &BTreeMap<ReplicaId, Proof> {
        &self.excluded
    }
    pub fn executor(&self) -> &Executor {
        &self.exec
    }
    pub fn stats(&self) -> ReplicaStats {
        self.stats
    }
    /// Executed batches, if `keep_history` is set.
    pub fn executed(&self) -> &[(u64, Digest, Vec<ClientRequest>)] {
        &self.executed
    }
    /// Takes the batches executed since the last call, and forgets the
    /// states kept beside them.
    pub fn take_history(&mut self) -> Vec<(u64, Digest, Vec<ClientRequest>)> {
        self.checkpoint_states.clear();
        mem::take(&mut self.executed)
    }
    /// The state at each own checkpoint (or installed by state transfer),
    /// if `keep_history` is set.
    pub fn checkpoint_states(&self) -> &[(u64, Vec<u8>)] {
        &self.checkpoint_states
    }
    /// Its own votes above the stable checkpoint.
    pub fn votes(&self) -> impl Iterator<Item = &Vote> {
        self.slots.values().flat_map(|s| &s.own)
    }
    /// How many headers, votes, batches, view changes, checkpoints and
    /// requests it holds.
    pub fn held(&self) -> usize {
        let slot = |s: &Slot| {
            s.batches.len()
                + s.accepted.len()
                + s.own.len()
                + s.prepares.values().map(BTreeMap::len).sum::<usize>()
                + s.commits.values().map(BTreeSet::len).sum::<usize>()
        };
        self.headers.len()
            + self.slots.values().map(slot).sum::<usize>()
            + self.vcs.len()
            + self.ckpt_msgs.values().map(BTreeMap::len).sum::<usize>()
            + self.pending.len()
            + self.verified.iter().map(BTreeSet::len).sum::<usize>()
    }
    pub fn is_primary(&self) -> bool {
        self.primary(self.view) == self.cfg.id
    }

    fn primary(&self, view: u64) -> ReplicaId {
        self.cfg.verifier.primary(view)
    }
    fn f(&self) -> usize {
        self.cfg.verifier.f as usize
    }
    fn quorum(&self) -> usize {
        self.cfg.verifier.quorum()
    }
    fn is_excluded(&self, r: ReplicaId) -> bool {
        self.excluded.contains_key(&r)
    }

    // ------------------------------------------------------------ outputs

    fn send(&mut self, to: Dest, msg: Msg) {
        self.out.push(Send { to, msg });
    }

    fn broadcast(&mut self, msg: Msg) {
        for r in 0..self.cfg.verifier.n {
            if r != self.cfg.id {
                self.out.push(Send {
                    to: Dest::Replica(r),
                    msg: msg.clone(),
                });
            }
        }
    }

    fn reply(
        &mut self,
        client: u32,
        client_seq: u64,
        result: Vec<sentinel_gateway::protocol::Report>,
    ) {
        let mut r = Reply {
            client,
            client_seq,
            result,
            replica: self.cfg.id,
            sig: [0; 64],
        };
        if !self.cfg.unsigned_replies {
            r.sign(&self.key);
        }
        self.send(Dest::Client(client), Msg::Reply(r));
    }

    // ------------------------------------------------------------ entry points

    /// Delivers a message. `from` is the network's sender, used only to
    /// answer a state request; every signed message names its signer.
    pub fn on_message(&mut self, from: Dest, msg: Msg, now: u64) -> Vec<Send> {
        self.now = now;
        match msg {
            Msg::Request(r) => self.on_request(r),
            Msg::PrePrepare(p) => self.on_pre_prepare(p),
            Msg::Vote(v) => self.on_vote(v),
            Msg::Checkpoint(c) => self.on_checkpoint(c),
            Msg::ViewChange(vc) => self.on_view_change(*vc),
            Msg::NewView(nv) => self.on_new_view(*nv),
            Msg::Status(s) => self.on_status(s),
            Msg::FetchState { seq } => {
                if let Dest::Replica(j) = from {
                    self.on_fetch(j, seq);
                }
            }
            Msg::State { seq, bytes } => self.on_state(seq, bytes),
            Msg::Proof(p) => self.accuse(*p),
            Msg::Stable(cert) => self.on_stable(cert),
            Msg::Reply(_) => {}
        }
        self.try_execute();
        self.try_propose();
        mem::take(&mut self.out)
    }

    pub fn on_tick(&mut self, now: u64) -> Vec<Send> {
        self.now = now;
        if self.changing {
            if now >= self.vc_deadline {
                // Who asks for a later view has left this one too.
                let asked = self.vcs.values().filter(|m| m.view >= self.view).count();
                if asked >= self.quorum() {
                    self.start_view_change(self.view + 1);
                } else {
                    // Not enough replicas asked for this view: wait for
                    // them instead of running ahead alone.
                    self.vc_deadline = now + self.timeout;
                    self.resend_view_change();
                }
            }
        } else {
            let start = self.view_started;
            let timeout = self.timeout;
            let late = self
                .pending
                .values()
                .any(|(_, t)| (*t).max(start) + timeout <= now);
            if late {
                self.start_view_change(self.view + 1);
            }
        }
        if now >= self.last_status + self.cfg.status_ms {
            self.last_status = now;
            self.periodic();
        }
        self.try_execute();
        self.try_propose();
        mem::take(&mut self.out)
    }

    // ------------------------------------------------------------ requests

    fn on_request(&mut self, r: ClientRequest) {
        let next = self.exec.next(r.client);
        if r.client_seq < next {
            if let Some(result) = self.exec.reply(r.client, r.client_seq).cloned() {
                self.reply(r.client, r.client_seq, result);
            }
            return;
        }
        if r.client_seq > next + REQUESTS_AHEAD
            || self.pending.contains_key(&(r.client, r.client_seq))
        {
            return;
        }
        if !self.request_valid(&r) {
            return;
        }
        self.pending.insert((r.client, r.client_seq), (r, self.now));
    }

    fn request_valid(&mut self, r: &ClientRequest) -> bool {
        let d = r.digest();
        if self.verified.iter().any(|v| v.contains(&d)) {
            return true;
        }
        if self.cfg.verifier.request_ok(r) {
            self.verified[0].insert(d);
            true
        } else {
            false
        }
    }

    // ------------------------------------------------------------ normal case

    /// Whether anything is kept for this place. Without a limit in both
    /// directions a faulty replica could fill the memory of the others with
    /// messages it signed correctly.
    fn in_reach(&self, view: u64, seq: u64) -> bool {
        seq > self.stable_seq
            && seq <= self.stable_seq + self.cfg.window
            && view <= self.view.saturating_add(VIEWS_AHEAD)
    }

    /// Records a primary's header; a second header of the same slot with
    /// another digest convicts the primary.
    fn record_header(&mut self, h: &Header) -> bool {
        match self.headers.get(&(h.view, h.seq)) {
            Some(old) if old.digest != h.digest => {
                let p = Proof::ConflictingHeaders(*old, *h);
                self.accuse(p);
                false
            }
            Some(_) => true,
            None => {
                if h.seq > self.stable_seq {
                    self.headers.insert((h.view, h.seq), *h);
                }
                true
            }
        }
    }

    fn on_pre_prepare(&mut self, p: Proposal) {
        let h = p.header;
        if self.is_excluded(self.primary(h.view)) || !self.cfg.verifier.header_ok(&h) {
            return;
        }
        if !self.in_reach(h.view, h.seq) || !self.record_header(&h) {
            return;
        }
        if batch_digest(&p.batch) != h.digest {
            return;
        }
        let mut forged = false;
        for r in &p.batch {
            if !self.request_valid(r) {
                forged = true;
                break;
            }
        }
        if forged {
            self.accuse(Proof::ForgedRequest(p));
            return;
        }
        self.store_proposal(p, false);
    }

    /// Keeps a validated proposal and accepts it if it is for the current
    /// view. A proposal of a new view is accepted even for a sequence
    /// number this replica executed, so the others can complete it.
    fn store_proposal(&mut self, p: Proposal, from_new_view: bool) {
        let h = p.header;
        if h.seq <= self.stable_seq || h.seq > self.stable_seq + self.cfg.window {
            return;
        }
        if h.seq <= self.last_exec && !from_new_view {
            return;
        }
        for r in &p.batch {
            let next = self.exec.next(r.client);
            if r.client_seq >= next && r.client_seq <= next + REQUESTS_AHEAD {
                let now = self.now;
                self.pending
                    .entry((r.client, r.client_seq))
                    .or_insert_with(|| (r.clone(), now));
            }
        }
        let slot = self.slots.entry(h.seq).or_default();
        slot.batches.entry(h.digest).or_insert(p);
        if h.view == self.view && !self.changing {
            self.accept(h);
        }
    }

    fn accept(&mut self, h: Header) {
        let id = self.cfg.id;
        let primary = self.primary(h.view);
        let slot = self.slots.entry(h.seq).or_default();
        if slot.accepted.contains_key(&h.view) {
            return;
        }
        slot.accepted.insert(h.view, h);
        if self.cfg.durable {
            if let Some(p) = slot.batches.get(&h.digest) {
                let batch = p.batch.clone();
                self.kept
                    .push(Kept::Accepted(Proposal { header: h, batch }));
            }
        }
        if id != primary {
            let v = Vote::new(&self.key, Phase::Prepare, &h, id);
            slot.own.push(v);
            slot.prepares
                .entry((h.view, h.digest))
                .or_default()
                .insert(id, v);
            self.broadcast(Msg::Vote(v));
        }
        self.check_prepared(h.seq);
    }

    fn on_vote(&mut self, v: Vote) {
        if v.replica >= self.cfg.verifier.n || self.is_excluded(v.replica) {
            return;
        }
        let signed = self
            .cfg
            .verifier
            .key(v.replica)
            .is_some_and(|k| v.verify(k));
        if !signed {
            return;
        }
        if !self.cfg.verifier.header_ok(&v.header()) {
            self.accuse(Proof::BadEmbedding(v));
            return;
        }
        if v.phase == Phase::Prepare && v.replica == self.primary(v.view) {
            return;
        }
        if !self.in_reach(v.view, v.seq) || !self.record_header(&v.header()) {
            return;
        }
        let slot = self.slots.entry(v.seq).or_default();
        match v.phase {
            Phase::Prepare => {
                slot.prepares
                    .entry((v.view, v.digest))
                    .or_default()
                    .insert(v.replica, v);
            }
            Phase::Commit => {
                slot.commits
                    .entry((v.view, v.digest))
                    .or_default()
                    .insert(v.replica);
            }
        }
        if v.phase == Phase::Prepare && v.view == self.view && !self.changing {
            self.check_prepared(v.seq);
        }
    }

    /// With the accepted header and 2f prepares of distinct backups the
    /// batch is prepared: keep the certificate and send a commit.
    fn check_prepared(&mut self, seq: u64) {
        let view = self.view;
        let primary = self.primary(view);
        let need = 2 * self.f();
        let id = self.cfg.id;
        let Some(slot) = self.slots.get_mut(&seq) else {
            return;
        };
        let Some(&h) = slot.accepted.get(&view) else {
            return;
        };
        let Some(batch) = slot.batches.get(&h.digest).map(|p| p.batch.clone()) else {
            return;
        };
        let votes: Vec<Vote> = slot
            .prepares
            .get(&(view, h.digest))
            .map(|m| {
                m.values()
                    .filter(|v| v.replica != primary)
                    .copied()
                    .collect()
            })
            .unwrap_or_default();
        if votes.len() < need {
            return;
        }
        if slot.prepared.as_ref().is_none_or(|c| c.header.view < view) {
            let prepares: Vec<Vote> = votes.into_iter().take(need).collect();
            if self.cfg.durable {
                self.kept.push(Kept::Prepared {
                    header: h,
                    prepares: prepares.clone(),
                });
            }
            slot.prepared = Some(PreparedCert {
                header: h,
                batch,
                prepares,
            });
        }
        let sent = slot
            .own
            .iter()
            .any(|o| o.phase == Phase::Commit && o.view == view);
        if !sent {
            let c = Vote::new(&self.key, Phase::Commit, &h, id);
            slot.own.push(c);
            slot.commits.entry((view, h.digest)).or_default().insert(id);
            self.broadcast(Msg::Vote(c));
        }
    }

    /// Executes, in sequence order, every batch with 2f + 1 commits of one
    /// view for its digest.
    fn try_execute(&mut self) {
        let quorum = self.quorum();
        loop {
            if self.fetching.is_some() || self.last_exec < self.stable_seq {
                return;
            }
            let s = self.last_exec + 1;
            let Some(slot) = self.slots.get(&s) else {
                return;
            };
            let found = slot
                .commits
                .iter()
                .filter(|(_, set)| set.len() >= quorum)
                .find_map(|((_, d), _)| slot.batches.get(d).map(|p| (*d, p.batch.clone())));
            let Some((d, batch)) = found else {
                return;
            };
            self.execute(s, d, batch);
        }
    }

    fn execute(&mut self, s: u64, d: Digest, batch: Vec<ClientRequest>) {
        let corrupt = self.cfg.fault == Some(Fault::CorruptExecution);
        for r in &batch {
            match self.exec.apply(r, corrupt) {
                Applied::Done(result) => {
                    self.stats.requests += 1;
                    self.reply(r.client, r.client_seq, result);
                }
                Applied::Duplicate(Some(result)) => self.reply(r.client, r.client_seq, result),
                Applied::Duplicate(None) => {}
                Applied::Skipped => {
                    // May be proposed again once its predecessor is.
                    self.proposed.remove(&(r.client, r.client_seq));
                }
            }
            let d = r.digest();
            for v in &mut self.verified {
                v.remove(&d);
            }
        }
        let exec = &self.exec;
        self.pending.retain(|(c, k), _| *k >= exec.next(*c));
        self.proposed.retain(|(c, k)| *k >= exec.next(*c));
        self.last_exec = s;
        self.stats.batches += 1;
        self.timeout = self.cfg.view_timeout_ms;
        if self.cfg.keep_history {
            self.executed.push((s, d, batch));
        }
        if s.is_multiple_of(self.cfg.checkpoint_every.max(1)) {
            self.take_checkpoint(s);
        }
    }

    /// As primary, proposes batches of the requests it knows, each client's
    /// in request order, while the pipeline and the window allow.
    fn try_propose(&mut self) {
        if self.changing || !self.is_primary() || self.fetching.is_some() {
            return;
        }
        loop {
            self.next_seq = self.next_seq.max(self.last_exec + 1);
            if self.next_seq > self.last_exec + self.cfg.pipeline
                || self.next_seq > self.stable_seq + self.cfg.window
            {
                return;
            }
            let mut batch = self.select_batch();
            if batch.is_empty() {
                return;
            }
            if self.cfg.fault == Some(Fault::ReorderProposals) {
                batch.reverse();
            }
            for r in &batch {
                self.proposed.insert((r.client, r.client_seq));
            }
            let h = Header::new(&self.key, self.view, self.next_seq, batch_digest(&batch));
            self.next_seq += 1;
            self.record_header(&h);
            let p = Proposal { header: h, batch };
            self.slots
                .entry(h.seq)
                .or_default()
                .batches
                .insert(h.digest, p.clone());
            self.accept(h);
            self.broadcast(Msg::PrePrepare(p));
        }
    }

    fn select_batch(&self) -> Vec<ClientRequest> {
        let mut batch = Vec::new();
        let clients: BTreeSet<u32> = self.pending.keys().map(|(c, _)| *c).collect();
        for c in clients {
            let mut k = self.exec.next(c);
            while self.proposed.contains(&(c, k)) {
                k += 1;
            }
            while let Some((r, _)) = self.pending.get(&(c, k)) {
                if batch.len() >= self.cfg.batch_max {
                    return batch;
                }
                batch.push(r.clone());
                k += 1;
            }
        }
        batch
    }

    // ------------------------------------------------------------ checkpoints

    fn take_checkpoint(&mut self, s: u64) {
        let bytes = self.exec.state_bytes();
        let d = sha256(&[&bytes]);
        if self.cfg.keep_history {
            self.checkpoint_states.push((s, bytes.clone()));
        }
        self.own_ckpts.insert(s, (d, bytes));
        let c = CheckpointMsg::new(&self.key, s, d, self.cfg.id);
        self.broadcast(Msg::Checkpoint(c));
        self.add_checkpoint(c);
    }

    fn on_checkpoint(&mut self, c: CheckpointMsg) {
        if c.replica >= self.cfg.verifier.n
            || self.is_excluded(c.replica)
            || !self.cfg.verifier.checkpoint_ok(&c)
        {
            return;
        }
        self.add_checkpoint(c);
    }

    fn add_checkpoint(&mut self, c: CheckpointMsg) {
        if c.seq == 0 || c.seq < self.stable_seq {
            return;
        }
        if c.seq == self.stable_seq {
            if c.state != self.stable_state {
                let in_cert = self
                    .stable_cert
                    .iter()
                    .find(|m| m.replica == c.replica)
                    .copied();
                let p = match in_cert {
                    Some(own) => Proof::ConflictingCheckpoints(own, c),
                    None => Proof::CheckpointMinority {
                        minority: c,
                        quorum: self.stable_cert.clone(),
                    },
                };
                self.accuse(p);
            }
            return;
        }
        if c.seq > self.stable_seq + self.collects() {
            return;
        }
        let m = self.ckpt_msgs.entry(c.seq).or_default();
        if let Some(old) = m.get(&c.replica).copied() {
            if old.state != c.state {
                self.accuse(Proof::ConflictingCheckpoints(old, c));
            }
            return;
        }
        m.insert(c.replica, c);
        self.check_stable(c.seq);
    }

    /// A certificate as a whole needs no memory to collect it, so it may be
    /// any distance ahead.
    fn on_stable(&mut self, cert: Vec<CheckpointMsg>) {
        let Some(CheckpointMsg { seq, state, .. }) = cert.first().copied() else {
            return;
        };
        if seq > self.stable_seq && self.cfg.verifier.checkpoint_cert_ok(seq, &state, &cert) {
            self.make_stable(seq, state, cert);
        }
    }

    /// How far above its stable checkpoint a replica collects the
    /// checkpoints of others.
    fn collects(&self) -> u64 {
        4 * self.cfg.window
    }

    fn check_stable(&mut self, s: u64) {
        if s <= self.stable_seq {
            return;
        }
        let quorum = self.quorum();
        let Some(m) = self.ckpt_msgs.get(&s) else {
            return;
        };
        let mut by_state: BTreeMap<Digest, Vec<CheckpointMsg>> = BTreeMap::new();
        for c in m.values() {
            by_state.entry(c.state).or_default().push(*c);
        }
        let Some((d, cert)) = by_state
            .iter()
            .find(|(_, v)| v.len() >= quorum)
            .map(|(d, v)| (*d, v.iter().take(quorum).copied().collect::<Vec<_>>()))
        else {
            return;
        };
        let minority: Vec<CheckpointMsg> = m.values().filter(|c| c.state != d).copied().collect();
        self.make_stable(s, d, cert.clone());
        for c in minority {
            self.accuse(Proof::CheckpointMinority {
                minority: c,
                quorum: cert.clone(),
            });
        }
    }

    fn make_stable(&mut self, s: u64, d: Digest, cert: Vec<CheckpointMsg>) {
        if s <= self.stable_seq {
            return;
        }
        self.stable_seq = s;
        self.stable_state = d;
        self.stable_cert = cert;
        self.slots = self.slots.split_off(&(s + 1));
        self.headers.retain(|(_, seq), _| *seq > s);
        self.verified[1] = mem::take(&mut self.verified[0]);
        self.ckpt_msgs = self.ckpt_msgs.split_off(&(s + 1));
        self.own_ckpts = self.own_ckpts.split_off(&s);
        let own_ok = self.own_ckpts.get(&s).is_some_and(|(od, _)| *od == d);
        if !own_ok {
            self.own_ckpts.remove(&s);
        }
        if self.last_exec < s {
            self.fetching = Some((s, d));
            self.request_state();
        }
        self.next_seq = self.next_seq.max(s + 1);
    }

    fn request_state(&mut self) {
        if let Some((s, _)) = self.fetching {
            self.broadcast(Msg::FetchState { seq: s });
        }
    }

    fn on_fetch(&mut self, j: ReplicaId, seq: u64) {
        if j >= self.cfg.verifier.n || self.is_excluded(j) {
            return;
        }
        if let Some((_, bytes)) = self.own_ckpts.get(&seq) {
            let msg = Msg::State {
                seq,
                bytes: bytes.clone(),
            };
            self.send(Dest::Replica(j), msg);
        }
    }

    fn on_state(&mut self, seq: u64, bytes: Vec<u8>) {
        let Some((want, d)) = self.fetching else {
            return;
        };
        if seq != want || sha256(&[&bytes]) != d {
            return;
        }
        let Some(exec) = Executor::from_state_bytes(&bytes, self.cfg.replies_kept) else {
            return;
        };
        self.exec = exec;
        self.last_exec = seq;
        self.fetching = None;
        self.stats.state_transfers += 1;
        if self.cfg.keep_history {
            self.checkpoint_states.push((seq, bytes.clone()));
        }
        self.own_ckpts.insert(seq, (d, bytes));
        let exec = &self.exec;
        self.pending.retain(|(c, k), _| *k >= exec.next(*c));
        self.proposed.retain(|(c, k)| *k >= exec.next(*c));
    }

    // ------------------------------------------------------------ view change

    fn start_view_change(&mut self, target: u64) {
        if target < self.view || (target == self.view && self.changing) {
            return;
        }
        self.view = target;
        self.changing = true;
        self.keep(Kept::Leaving(target));
        self.stats.view_changes += 1;
        if self.stats.first_view_change_ms.is_none() {
            self.stats.first_view_change_ms = Some(self.now);
        }
        self.vc_deadline = self.now + self.timeout;
        self.timeout = (self.timeout * 2).min(self.cfg.max_timeout_ms);
        let vc = self.view_change(target);
        self.vcs.insert(self.cfg.id, vc.clone());
        self.broadcast(Msg::ViewChange(Box::new(vc)));
        let primary = self.primary(target);
        if self.is_excluded(primary) {
            // Skip a view whose primary is known to be faulty.
            self.start_view_change(target + 1);
            return;
        }
        if primary == self.cfg.id {
            self.try_new_view(target);
        }
    }

    /// This replica's request for `view`, with all it prepared.
    fn view_change(&self, view: u64) -> ViewChange {
        let stable_seq = self.stable_seq;
        let mut vc = ViewChange {
            view,
            replica: self.cfg.id,
            stable_seq,
            stable_state: if stable_seq == 0 {
                [0; 32]
            } else {
                self.stable_state
            },
            stable_cert: self.stable_cert.clone(),
            prepared: self
                .slots
                .range(stable_seq + 1..)
                .filter_map(|(_, s)| s.prepared.clone())
                .collect(),
            sig: [0; 64],
        };
        vc.sign(&self.key);
        vc
    }

    fn resend_view_change(&mut self) {
        let own = self.vcs.get(&self.cfg.id).cloned();
        if let Some(vc) = own {
            self.broadcast(Msg::ViewChange(Box::new(vc)));
        }
    }

    fn on_view_change(&mut self, vc: ViewChange) {
        if vc.replica >= self.cfg.verifier.n || self.is_excluded(vc.replica) {
            return;
        }
        if vc.view < self.view || (vc.view == self.view && !self.changing) {
            // The sender is behind: give it the new view of this view.
            if !self.changing {
                if let Some(nv) = self.new_view.clone() {
                    self.send(Dest::Replica(vc.replica), Msg::NewView(Box::new(nv)));
                }
            }
            return;
        }
        let (view, replica) = (vc.view, vc.replica);
        let known = self.vcs.get(&replica).map(|old| old.view);
        if known.is_none_or(|old| old < view) {
            if self.cfg.verifier.view_change_ok(&vc).is_err() {
                return;
            }
            self.vcs.insert(replica, vc);
        }
        // f + 1 replicas ask for higher views: join the smallest of them.
        let asked: Vec<u64> = self
            .vcs
            .values()
            .filter(|m| m.replica != self.cfg.id && m.view > self.view)
            .map(|m| m.view)
            .collect();
        if asked.len() > self.f() {
            if let Some(&smallest) = asked.iter().min() {
                self.start_view_change(smallest);
            }
        }
        if self.changing && view == self.view && self.primary(view) == self.cfg.id {
            self.try_new_view(view);
        }
    }

    fn try_new_view(&mut self, v: u64) {
        if self.sent_new_view.contains(&v) {
            return;
        }
        let set = self.vcs.values().filter(|m| m.view == v);
        let chosen: Vec<ViewChange> = set.take(self.quorum()).cloned().collect();
        if chosen.len() < self.quorum() {
            return;
        }
        let (_, props) = proposals_for(&chosen);
        let proposals = props
            .into_iter()
            .map(|(s, d, batch)| Proposal {
                header: Header::new(&self.key, v, s, d),
                batch,
            })
            .collect();
        let mut nv = NewView {
            view: v,
            replica: self.cfg.id,
            view_changes: chosen,
            proposals,
            sig: [0; 64],
        };
        nv.sign(&self.key);
        self.sent_new_view.insert(v);
        self.broadcast(Msg::NewView(Box::new(nv.clone())));
        self.on_new_view(nv);
    }

    fn on_new_view(&mut self, nv: NewView) {
        if nv.view < self.view || (nv.view == self.view && !self.changing) {
            return;
        }
        let primary = self.primary(nv.view);
        if nv.replica != primary || self.is_excluded(primary) {
            return;
        }
        if !self.cfg.verifier.key(primary).is_some_and(|k| nv.verify(k)) {
            return;
        }
        if self.cfg.verifier.new_view_ok(&nv).is_err() {
            self.accuse(Proof::BadNewView(Box::new(nv)));
            return;
        }
        for p in &nv.proposals {
            if !self.record_header(&p.header) {
                return;
            }
        }
        self.view = nv.view;
        self.changing = false;
        self.keep(Kept::Entered(Box::new(nv.clone())));
        self.view_started = self.now;
        self.stats.new_views += 1;
        if nv.view > 0 && self.stats.first_new_view_ms.is_none() {
            self.stats.first_new_view_ms = Some(self.now);
        }
        self.vcs.retain(|_, m| m.view > nv.view);
        let (min_s, _) = proposals_for(&nv.view_changes);
        if min_s > self.stable_seq {
            let best = nv
                .view_changes
                .iter()
                .find(|vc| vc.stable_seq == min_s)
                .map(|vc| (vc.stable_state, vc.stable_cert.clone()));
            if let Some((d, cert)) = best {
                self.make_stable(min_s, d, cert);
            }
        }
        let mut max_s = min_s;
        self.proposed.clear();
        for p in &nv.proposals {
            max_s = max_s.max(p.header.seq);
            if p.batch.iter().all(|r| self.cfg.verifier.request_ok(r)) {
                for r in &p.batch {
                    self.proposed.insert((r.client, r.client_seq));
                }
                self.store_proposal(p.clone(), true);
            }
        }
        let exec = &self.exec;
        self.proposed.retain(|(c, k)| *k >= exec.next(*c));
        self.next_seq = max_s.max(self.last_exec).max(self.stable_seq) + 1;
        self.new_view = Some(nv);
    }

    // ------------------------------------------------------------ faults

    /// Checks a proof and, if it convicts a replica not yet excluded,
    /// excludes it, passes the proof on, and leaves a view it leads.
    fn accuse(&mut self, proof: Proof) {
        let Ok(accused) = verify_proof(&proof, &self.cfg.verifier) else {
            return;
        };
        if accused == self.cfg.id || self.is_excluded(accused) {
            return;
        }
        self.excluded.insert(accused, proof.clone());
        self.keep(Kept::Excluded(Box::new(proof.clone())));
        self.broadcast(Msg::Proof(Box::new(proof)));
        if accused == self.primary(self.view) {
            self.start_view_change(self.view + 1);
        }
    }

    // ------------------------------------------------------------ catch-up

    fn excluded_bits(&self) -> u64 {
        self.excluded
            .keys()
            .filter(|r| **r < 64)
            .fold(0, |acc, r| acc | (1u64 << r))
    }

    /// Status, and resending what a lossy network may have dropped: votes
    /// and proposals not yet executed, a pending view change, checkpoints
    /// above the stable one, a state request.
    fn periodic(&mut self) {
        let mut st = Status {
            replica: self.cfg.id,
            view: self.view,
            changing: self.changing,
            last_exec: self.last_exec,
            stable_seq: self.stable_seq,
            excluded: self.excluded_bits(),
            sig: [0; 64],
        };
        st.sign(&self.key);
        self.broadcast(Msg::Status(st));
        if self.changing {
            self.resend_view_change();
        } else {
            let view = self.view;
            let primary = self.is_primary();
            let mut resend = Vec::new();
            for (_, slot) in self.slots.range(self.last_exec + 1..) {
                if primary {
                    if let Some(h) = slot.accepted.get(&view) {
                        if let Some(p) = slot.batches.get(&h.digest) {
                            resend.push(Msg::PrePrepare(p.clone()));
                        }
                    }
                }
                for v in slot.own.iter().filter(|v| v.view == view) {
                    resend.push(Msg::Vote(*v));
                }
            }
            for m in resend {
                self.broadcast(m);
            }
        }
        let own: Vec<CheckpointMsg> = self
            .ckpt_msgs
            .values()
            .filter_map(|m| m.get(&self.cfg.id).copied())
            .collect();
        for c in own {
            self.broadcast(Msg::Checkpoint(c));
        }
        self.request_state();
    }

    fn on_status(&mut self, s: Status) {
        let j = s.replica;
        if j >= self.cfg.verifier.n || j == self.cfg.id || self.is_excluded(j) {
            return;
        }
        if !self.cfg.verifier.key(j).is_some_and(|k| s.verify(k)) {
            return;
        }
        let missing: Vec<Proof> = self
            .excluded
            .iter()
            .filter(|(r, _)| **r < 64 && s.excluded & (1u64 << **r) == 0)
            .map(|(_, p)| p.clone())
            .collect();
        for p in missing {
            self.send(Dest::Replica(j), Msg::Proof(Box::new(p)));
        }
        if !self.changing && s.view < self.view {
            if let Some(nv) = self.new_view.clone() {
                self.send(Dest::Replica(j), Msg::NewView(Box::new(nv)));
            }
        }
        if s.last_exec >= self.last_exec {
            return;
        }
        if self.stable_seq > s.stable_seq.saturating_add(self.collects()) {
            let cert = self.stable_cert.clone();
            self.send(Dest::Replica(j), Msg::Stable(cert));
        } else if s.last_exec < self.stable_seq {
            for c in self.stable_cert.clone() {
                self.send(Dest::Replica(j), Msg::Checkpoint(c));
            }
        }
        let from = s.last_exec.max(self.stable_seq) + 1;
        let to = self.last_exec.min(from + 31);
        if from > to {
            return;
        }
        let quorum = self.quorum();
        let mut resend = Vec::new();
        for (_, slot) in self.slots.range(from..=to) {
            let done = slot
                .commits
                .iter()
                .find(|(_, set)| set.len() >= quorum)
                .map(|(k, _)| *k);
            let Some((view, d)) = done else {
                continue;
            };
            if let Some(p) = slot.batches.get(&d) {
                resend.push(Msg::PrePrepare(p.clone()));
            }
            for v in slot
                .own
                .iter()
                .filter(|v| v.phase == Phase::Commit && v.view == view && v.digest == d)
            {
                resend.push(Msg::Vote(*v));
            }
        }
        for m in resend {
            self.send(Dest::Replica(j), m);
        }
    }
}
