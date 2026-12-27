//! Evidence of faults, and the checks of view changes and new views that
//! every replica and every proof verifier share.
//!
//! A proof names one replica and is checked from public keys alone, except
//! [`Proof::CheckpointMinority`], which holds only under the protocol's
//! fault bound (at most f faulty replicas, deterministic execution): 2f + 1
//! replicas signed one state, so at least f + 1 correct replicas hold it,
//! and a replica that signed another state for the same sequence number
//! cannot be correct.

use std::collections::{BTreeMap, BTreeSet};

use std::sync::Arc;

use crate::crypto::{Digest, Known, PublicKey};
use crate::msg::{
    batch_digest, CheckpointMsg, ClientRequest, Enc, Header, Msg, NewView, Phase, Proposal,
    ReplicaId, ViewChange, Vote,
};

/// The public keys and sizes every check needs.
#[derive(Clone, Debug)]
pub struct Verifier {
    pub n: u32,
    pub f: u32,
    pub replicas: Vec<PublicKey>,
    pub clients: BTreeMap<u32, PublicKey>,
}

impl Verifier {
    pub fn new(replicas: Vec<PublicKey>, clients: BTreeMap<u32, PublicKey>) -> Self {
        let n = replicas.len() as u32;
        Self {
            n,
            f: n.saturating_sub(1) / 3,
            replicas,
            clients,
        }
    }

    /// The same keys, which share a memory of about `most` signatures that
    /// held, so that none of these is checked again.
    pub fn remembering(&self, most: usize) -> Self {
        let known = Arc::new(Known::new(most));
        let mut v = self.clone();
        for k in v.replicas.iter_mut().chain(v.clients.values_mut()) {
            *k = k.remembering(&known);
        }
        v
    }

    /// Signatures remembered now.
    pub fn remembered(&self) -> usize {
        let of = |k: &PublicKey| k.known().map_or(0, |k| k.len());
        self.replicas.first().map_or(0, of)
    }

    /// Checks the signatures of a message for nothing but their being
    /// remembered: on a thread of its own this saves the replica the time,
    /// and says nothing about the message.
    pub fn try_out(&self, m: &Msg) {
        let signed = |r: ReplicaId, holds: &dyn Fn(&PublicKey) -> bool| {
            let _ = self.key(r).is_some_and(holds);
        };
        match m {
            Msg::Request(r) => {
                let _ = self.request_ok(r);
            }
            Msg::PrePrepare(p) => {
                let _ = self.header_ok(&p.header) && p.batch.iter().all(|r| self.request_ok(r));
            }
            Msg::Vote(v) => {
                let _ = self.vote_ok(v);
            }
            Msg::Checkpoint(c) => {
                let _ = self.checkpoint_ok(c);
            }
            Msg::Stable(cert) => {
                let _ = cert.iter().all(|c| self.checkpoint_ok(c));
            }
            Msg::Status(s) => signed(s.replica, &|k| s.verify(k)),
            Msg::Reply(r) => signed(r.replica, &|k| r.verify(k)),
            // Rare; and a fault in one of these is the sender's, so whoever
            // sends it should not cost two threads their time.
            Msg::ViewChange(_)
            | Msg::NewView(_)
            | Msg::Proof(_)
            | Msg::FetchState { .. }
            | Msg::State { .. } => {}
        }
    }

    pub fn primary(&self, view: u64) -> ReplicaId {
        (view % u64::from(self.n.max(1))) as ReplicaId
    }

    pub fn key(&self, replica: ReplicaId) -> Option<&PublicKey> {
        self.replicas.get(replica as usize)
    }

    /// 2f + 1.
    pub fn quorum(&self) -> usize {
        2 * self.f as usize + 1
    }

    pub fn header_ok(&self, h: &Header) -> bool {
        self.key(self.primary(h.view)).is_some_and(|k| h.verify(k))
    }

    pub fn request_ok(&self, r: &ClientRequest) -> bool {
        self.clients.get(&r.client).is_some_and(|k| r.verify(k))
    }

    /// A vote signed by its replica whose embedded primary signature holds.
    pub fn vote_ok(&self, v: &Vote) -> bool {
        self.key(v.replica).is_some_and(|k| v.verify(k)) && self.header_ok(&v.header())
    }

    pub fn checkpoint_ok(&self, c: &CheckpointMsg) -> bool {
        self.key(c.replica).is_some_and(|k| c.verify(k))
    }

    /// 2f + 1 checkpoint messages of distinct replicas for (seq, state).
    pub fn checkpoint_cert_ok(&self, seq: u64, state: &Digest, cert: &[CheckpointMsg]) -> bool {
        let mut signers = BTreeSet::new();
        for c in cert {
            if c.seq != seq || &c.state != state || !self.checkpoint_ok(c) {
                return false;
            }
            signers.insert(c.replica);
        }
        signers.len() >= self.quorum()
    }

    /// The primary's header and batch, and 2f prepares of distinct backups
    /// for the same view, sequence number and digest.
    pub fn prepared_ok(&self, p: &crate::msg::PreparedCert) -> bool {
        let h = &p.header;
        if !self.header_ok(h) || batch_digest(&p.batch) != h.digest {
            return false;
        }
        let primary = self.primary(h.view);
        let mut signers = BTreeSet::new();
        for v in &p.prepares {
            if v.phase != Phase::Prepare
                || v.view != h.view
                || v.seq != h.seq
                || v.digest != h.digest
                || v.replica == primary
                || !self.vote_ok(v)
            {
                return false;
            }
            signers.insert(v.replica);
        }
        signers.len() >= 2 * self.f as usize
    }

    /// A view change signed by its replica, with a valid stable
    /// certificate and valid prepared certificates, each for a distinct
    /// sequence number above the stable one and a view below the new one.
    pub fn view_change_ok(&self, vc: &ViewChange) -> Result<(), &'static str> {
        if !self.key(vc.replica).is_some_and(|k| vc.verify(k)) {
            return Err("view change: bad signature");
        }
        if vc.stable_seq > 0 {
            if !self.checkpoint_cert_ok(vc.stable_seq, &vc.stable_state, &vc.stable_cert) {
                return Err("view change: bad stable certificate");
            }
        } else if vc.stable_state != [0; 32] || !vc.stable_cert.is_empty() {
            return Err("view change: stable state without a checkpoint");
        }
        let mut seqs = BTreeSet::new();
        for p in &vc.prepared {
            if p.header.seq <= vc.stable_seq
                || p.header.view >= vc.view
                || !seqs.insert(p.header.seq)
            {
                return Err("view change: prepared certificate out of range or repeated");
            }
            if !self.prepared_ok(p) {
                return Err("view change: bad prepared certificate");
            }
        }
        Ok(())
    }

    /// Checks a new view's quorum of view changes and recomputes its
    /// proposals; does not check the new view's own signature.
    pub fn new_view_ok(&self, nv: &NewView) -> Result<(), &'static str> {
        let mut signers = BTreeSet::new();
        for vc in &nv.view_changes {
            if vc.view != nv.view {
                return Err("new view: view change for another view");
            }
            self.view_change_ok(vc)?;
            if !signers.insert(vc.replica) {
                return Err("new view: two view changes of one replica");
            }
        }
        if signers.len() < self.quorum() {
            return Err("new view: fewer than 2f + 1 view changes");
        }
        let (_, expected) = proposals_for(&nv.view_changes);
        if expected.len() != nv.proposals.len() {
            return Err("new view: wrong number of proposals");
        }
        for (want, got) in expected.iter().zip(&nv.proposals) {
            let h = &got.header;
            if h.view != nv.view
                || h.seq != want.0
                || h.digest != want.1
                || batch_digest(&got.batch) != h.digest
                || !self.header_ok(h)
            {
                return Err("new view: a proposal differs from what the view changes determine");
            }
        }
        Ok(())
    }
}

/// What a set of view changes determines: the highest stable checkpoint
/// among them, and for every sequence number above it up to the highest
/// prepared one, the batch prepared in the highest view (an empty batch
/// where none was prepared). Ties between equal views cannot occur among
/// valid certificates; they are broken by the smaller digest so the result
/// never depends on the order of the input.
pub fn proposals_for(vcs: &[ViewChange]) -> (u64, Vec<(u64, Digest, Vec<ClientRequest>)>) {
    let min_s = vcs.iter().map(|vc| vc.stable_seq).max().unwrap_or(0);
    let mut best: BTreeMap<u64, (u64, Digest, &Vec<ClientRequest>)> = BTreeMap::new();
    for vc in vcs {
        for p in &vc.prepared {
            let h = &p.header;
            if h.seq <= min_s {
                continue;
            }
            let better = match best.get(&h.seq) {
                None => true,
                Some(&(view, digest, _)) => h.view > view || (h.view == view && h.digest < digest),
            };
            if better {
                best.insert(h.seq, (h.view, h.digest, &p.batch));
            }
        }
    }
    let max_s = best.keys().next_back().copied().unwrap_or(min_s);
    let empty = batch_digest(&[]);
    let mut out = Vec::new();
    for s in min_s + 1..=max_s {
        match best.get(&s) {
            Some(&(_, digest, batch)) => out.push((s, digest, batch.clone())),
            None => out.push((s, empty, Vec::new())),
        }
    }
    (min_s, out)
}

/// Evidence that one replica is faulty.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Proof {
    /// Two headers of one primary for one (view, seq) with different
    /// digests.
    ConflictingHeaders(Header, Header),
    /// Two checkpoints of one replica for one sequence number with
    /// different states.
    ConflictingCheckpoints(CheckpointMsg, CheckpointMsg),
    /// A vote whose embedded primary signature does not hold, signed by the
    /// voter.
    BadEmbedding(Vote),
    /// A primary-signed proposal holding a request that is not validly
    /// signed by a known client.
    ForgedRequest(Proposal),
    /// A signed new view whose view changes are not a valid quorum, or
    /// whose proposals differ from what they determine.
    BadNewView(Box<NewView>),
    /// A replica's checkpoint that differs from 2f + 1 other replicas'
    /// checkpoints for the same sequence number (holds under the fault
    /// bound).
    CheckpointMinority {
        minority: CheckpointMsg,
        quorum: Vec<CheckpointMsg>,
    },
}

impl Proof {
    pub fn kind(&self) -> &'static str {
        match self {
            Proof::ConflictingHeaders(..) => "conflicting headers",
            Proof::ConflictingCheckpoints(..) => "conflicting checkpoints",
            Proof::BadEmbedding(_) => "bad embedded signature",
            Proof::ForgedRequest(_) => "forged request",
            Proof::BadNewView(_) => "bad new view",
            Proof::CheckpointMinority { .. } => "checkpoint minority",
        }
    }

    pub fn encode(&self, e: &mut Enc) {
        match self {
            Proof::ConflictingHeaders(a, b) => {
                e.u8(1);
                a.encode(e);
                b.encode(e);
            }
            Proof::ConflictingCheckpoints(a, b) => {
                e.u8(2);
                a.encode(e);
                b.encode(e);
            }
            Proof::BadEmbedding(v) => {
                e.u8(3);
                v.encode(e);
            }
            Proof::ForgedRequest(p) => {
                e.u8(4);
                p.encode(e);
            }
            Proof::BadNewView(nv) => {
                e.u8(5);
                nv.encode(e);
            }
            Proof::CheckpointMinority { minority, quorum } => {
                e.u8(6);
                minority.encode(e);
                e.count(quorum.len());
                for c in quorum {
                    c.encode(e);
                }
            }
        }
    }
}

/// Checks a proof and returns the replica it convicts.
pub fn verify_proof(proof: &Proof, v: &Verifier) -> Result<ReplicaId, &'static str> {
    match proof {
        Proof::ConflictingHeaders(a, b) => {
            if a.view != b.view || a.seq != b.seq {
                return Err("headers for different slots");
            }
            if a.digest == b.digest {
                return Err("headers agree");
            }
            if !v.header_ok(a) || !v.header_ok(b) {
                return Err("a header is not signed by the view's primary");
            }
            Ok(v.primary(a.view))
        }
        Proof::ConflictingCheckpoints(a, b) => {
            if a.replica != b.replica || a.seq != b.seq {
                return Err("checkpoints of different replicas or sequence numbers");
            }
            if a.state == b.state {
                return Err("checkpoints agree");
            }
            if !v.checkpoint_ok(a) || !v.checkpoint_ok(b) {
                return Err("a checkpoint signature does not hold");
            }
            Ok(a.replica)
        }
        Proof::BadEmbedding(vote) => {
            if !v.key(vote.replica).is_some_and(|k| vote.verify(k)) {
                return Err("the vote is not signed by its replica");
            }
            if v.header_ok(&vote.header()) {
                return Err("the embedded signature holds");
            }
            Ok(vote.replica)
        }
        Proof::ForgedRequest(p) => {
            if !v.header_ok(&p.header) {
                return Err("the header is not signed by the view's primary");
            }
            if batch_digest(&p.batch) != p.header.digest {
                return Err("the batch does not match the header");
            }
            if p.batch.iter().all(|r| v.request_ok(r)) {
                return Err("every request is validly signed");
            }
            Ok(v.primary(p.header.view))
        }
        Proof::BadNewView(nv) => {
            let primary = v.primary(nv.view);
            if nv.replica != primary || !v.key(primary).is_some_and(|k| nv.verify(k)) {
                return Err("the new view is not signed by the view's primary");
            }
            if v.new_view_ok(nv).is_ok() {
                return Err("the new view is valid");
            }
            Ok(primary)
        }
        Proof::CheckpointMinority { minority, quorum } => {
            if !v.checkpoint_ok(minority) {
                return Err("the minority checkpoint signature does not hold");
            }
            let Some(first) = quorum.first() else {
                return Err("empty quorum");
            };
            if first.seq != minority.seq || first.state == minority.state {
                return Err("the quorum is for another slot or agrees");
            }
            if quorum.iter().any(|c| c.replica == minority.replica) {
                return Err("the accused is part of the quorum");
            }
            if !v.checkpoint_cert_ok(first.seq, &first.state, quorum) {
                return Err("the quorum is not 2f + 1 valid checkpoints");
            }
            Ok(minority.replica)
        }
    }
}
