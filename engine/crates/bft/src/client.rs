//! A client of the replicated service: it signs each request, sends it to
//! every replica, resends what is not answered, and accepts a result only
//! when f + 1 replicas sent the same signed reply (at least one of them is
//! correct). No I/O: the caller sends what [`Client::poll`] returns and
//! delivers replies.

use std::collections::{BTreeMap, BTreeSet};

use sentinel_gateway::protocol::{Report, Request};

use crate::crypto::Keypair;
use crate::msg::{ClientRequest, ReplicaId, Reply};
use crate::proof::Verifier;

/// Replies to one request: by result bytes, the result and its senders.
type Tally = BTreeMap<Vec<u8>, (Vec<Report>, BTreeSet<ReplicaId>)>;

pub struct Client {
    id: u32,
    key: Keypair,
    verifier: Verifier,
    window: u64,
    resend_ms: u64,
    total: u64,
    next_seq: u64,
    /// Request, last sent, first sent.
    outstanding: BTreeMap<u64, (ClientRequest, u64, u64)>,
    votes: BTreeMap<u64, Tally>,
    /// Accepted results and their latency in ms.
    accepted: BTreeMap<u64, (Vec<Report>, u64)>,
}

impl Client {
    pub fn new(
        id: u32,
        key: Keypair,
        verifier: Verifier,
        window: u64,
        resend_ms: u64,
        total: u64,
    ) -> Self {
        Self {
            id,
            key,
            verifier,
            window: window.max(1),
            resend_ms,
            total,
            next_seq: 1,
            outstanding: BTreeMap::new(),
            votes: BTreeMap::new(),
            accepted: BTreeMap::new(),
        }
    }

    pub fn id(&self) -> u32 {
        self.id
    }

    pub fn accepted(&self) -> &BTreeMap<u64, (Vec<Report>, u64)> {
        &self.accepted
    }

    pub fn done(&self) -> bool {
        self.next_seq > self.total && self.outstanding.is_empty()
    }

    /// Requests created so far.
    pub fn sent(&self) -> u64 {
        self.next_seq - 1
    }

    /// What it has asked and has no result for.
    pub fn unanswered(&self) -> impl Iterator<Item = &ClientRequest> {
        self.outstanding.values().map(|(r, _, _)| r)
    }

    /// Requests to send to every replica now: resends of those unanswered
    /// for `resend_ms`, and new ones while the window allows. `make` gives
    /// the request for a request number.
    pub fn poll(&mut self, now: u64, mut make: impl FnMut(u64) -> Request) -> Vec<ClientRequest> {
        let mut out = Vec::new();
        for (r, last, _) in self.outstanding.values_mut() {
            if now >= *last + self.resend_ms {
                *last = now;
                out.push(r.clone());
            }
        }
        while self.next_seq <= self.total && (self.outstanding.len() as u64) < self.window {
            let seq = self.next_seq;
            self.next_seq += 1;
            let r = ClientRequest::new(&self.key, self.id, seq, make(seq));
            self.outstanding.insert(seq, (r.clone(), now, now));
            out.push(r);
        }
        out
    }

    /// Counts a reply; returns the request number if this reply completes
    /// f + 1 matching ones.
    pub fn on_reply(&mut self, r: &Reply, now: u64) -> Option<u64> {
        if r.client != self.id {
            return None;
        }
        let first = self.outstanding.get(&r.client_seq).map(|(_, _, t)| *t)?;
        if !self.verifier.key(r.replica).is_some_and(|k| r.verify(k)) {
            return None;
        }
        let need = self.verifier.f as usize + 1;
        let votes = self.votes.entry(r.client_seq).or_default();
        let entry = votes
            .entry(r.result_bytes())
            .or_insert_with(|| (r.result.clone(), BTreeSet::new()));
        entry.1.insert(r.replica);
        if entry.1.len() < need {
            return None;
        }
        let result = entry.0.clone();
        self.votes.remove(&r.client_seq);
        self.outstanding.remove(&r.client_seq);
        self.accepted
            .insert(r.client_seq, (result, now.saturating_sub(first)));
        Some(r.client_seq)
    }
}
