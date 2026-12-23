//! Replicas that lie, for the simulation and for processes: each runs the
//! correct code with its execution ([`Behaviour::fault`]) or its messages
//! ([`alter`]) changed.

use crate::crypto::Keypair;
use crate::msg::{batch_digest, CheckpointMsg, Header, Msg, Proposal, ReplicaId};
use crate::proof::Verifier;
use crate::replica::{Dest, Fault};

/// How the faulty replicas of a run behave.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Behaviour {
    /// No faulty replica (control).
    None,
    /// Sends nothing.
    Silent,
    /// As primary, sends backups with odd ids another batch for the same
    /// slot (the batch reversed, or empty for a one-request batch).
    EquivocatingPrimary,
    /// As primary, adds a request with an invalid client signature.
    ForgedRequest,
    /// Votes with a primary signature that does not verify.
    ForgedEmbedding,
    /// Applies every new order with one more lot.
    CorruptState,
    /// As new primary, adds a proposal the view changes do not determine.
    BadNewView,
    /// As primary, proposes each batch reversed, the same to every backup.
    ConsistentReorder,
    /// Signs and sends two different states for each checkpoint.
    ConflictingCheckpoints,
}

impl Behaviour {
    pub const ALL: [Behaviour; 9] = [
        Behaviour::None,
        Behaviour::Silent,
        Behaviour::EquivocatingPrimary,
        Behaviour::ForgedRequest,
        Behaviour::ForgedEmbedding,
        Behaviour::CorruptState,
        Behaviour::BadNewView,
        Behaviour::ConsistentReorder,
        Behaviour::ConflictingCheckpoints,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Behaviour::None => "none",
            Behaviour::Silent => "silent",
            Behaviour::EquivocatingPrimary => "equivocating-primary",
            Behaviour::ForgedRequest => "forged-request",
            Behaviour::ForgedEmbedding => "forged-embedding",
            Behaviour::CorruptState => "corrupt-state",
            Behaviour::BadNewView => "bad-new-view",
            Behaviour::ConsistentReorder => "consistent-reorder",
            Behaviour::ConflictingCheckpoints => "conflicting-checkpoints",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|b| b.name() == s)
    }

    /// The f faulty replicas: the first primaries for faults of a primary,
    /// the primaries of views 1..=f for a faulty new view (replica 0 is cut
    /// off early in those runs to force a view change), the last replicas
    /// otherwise.
    pub fn faulty(self, n: u32, f: u32) -> Vec<u32> {
        match self {
            Behaviour::None => Vec::new(),
            Behaviour::Silent
            | Behaviour::EquivocatingPrimary
            | Behaviour::ForgedRequest
            | Behaviour::ConsistentReorder => (0..f).collect(),
            Behaviour::BadNewView => (1..=f).collect(),
            Behaviour::ForgedEmbedding
            | Behaviour::CorruptState
            | Behaviour::ConflictingCheckpoints => (n - f..n).collect(),
        }
    }

    /// The part of the behaviour that is in the replica itself.
    pub fn fault(self) -> Option<Fault> {
        match self {
            Behaviour::CorruptState => Some(Fault::CorruptExecution),
            Behaviour::ConsistentReorder => Some(Fault::ReorderProposals),
            _ => None,
        }
    }

    /// Whether the fault leaves evidence.
    pub fn provable(self) -> bool {
        !matches!(
            self,
            Behaviour::None | Behaviour::Silent | Behaviour::ConsistentReorder
        )
    }
}

/// What replica `me`, which behaves as `b`, sends to `to` in place of
/// `msg`, each with whether it was altered.
pub fn alter(
    b: Behaviour,
    key: &Keypair,
    verifier: &Verifier,
    me: ReplicaId,
    to: Dest,
    msg: Msg,
) -> Vec<(Msg, bool)> {
    let primary_of = |view: u64| verifier.primary(view);
    match (b, msg) {
        (Behaviour::Silent, _) => Vec::new(),
        (Behaviour::EquivocatingPrimary, Msg::PrePrepare(p))
            if primary_of(p.header.view) == me && matches!(to, Dest::Replica(j) if j % 2 == 1) =>
        {
            let mut batch = p.batch.clone();
            match batch.len() {
                0 => return vec![(Msg::PrePrepare(p), false)],
                1 => batch.clear(),
                _ => batch.reverse(),
            }
            let d = batch_digest(&batch);
            if d == p.header.digest {
                return vec![(Msg::PrePrepare(p), false)];
            }
            let header = Header::new(key, p.header.view, p.header.seq, d);
            vec![(Msg::PrePrepare(Proposal { header, batch }), true)]
        }
        (Behaviour::ForgedRequest, Msg::PrePrepare(p))
            if primary_of(p.header.view) == me && !p.batch.is_empty() =>
        {
            let mut batch = p.batch.clone();
            if let Some(first) = batch.first().cloned() {
                let mut forged = first;
                forged.client_seq += 1_000_000;
                batch.push(forged);
            }
            let header = Header::new(key, p.header.view, p.header.seq, batch_digest(&batch));
            vec![(Msg::PrePrepare(Proposal { header, batch }), true)]
        }
        (Behaviour::ForgedEmbedding, Msg::Vote(mut v)) if v.replica == me => {
            v.primary_sig[0] ^= 1;
            v.resign(key);
            vec![(Msg::Vote(v), true)]
        }
        (Behaviour::BadNewView, Msg::NewView(mut nv)) if nv.replica == me => {
            // Alters the last proposal (its batch emptied, or one
            // request taken from another proposal), or adds one when
            // there is none.
            let donor = nv.proposals.iter().find_map(|p| p.batch.first().cloned());
            match nv.proposals.last_mut() {
                Some(last) => {
                    if last.batch.is_empty() {
                        last.batch.extend(donor);
                    } else {
                        last.batch.clear();
                    }
                    let d = batch_digest(&last.batch);
                    last.header = Header::new(key, nv.view, last.header.seq, d);
                }
                None => {
                    let seq = nv
                        .view_changes
                        .iter()
                        .map(|vc| vc.stable_seq)
                        .max()
                        .unwrap_or(0)
                        + 1;
                    nv.proposals.push(Proposal {
                        header: Header::new(key, nv.view, seq, batch_digest(&[])),
                        batch: Vec::new(),
                    });
                }
            }
            nv.sign(key);
            vec![(Msg::NewView(nv), true)]
        }
        (Behaviour::ConflictingCheckpoints, Msg::Checkpoint(c)) if c.replica == me => {
            let mut state = c.state;
            state[0] ^= 1;
            let other = CheckpointMsg::new(key, c.seq, state, me);
            vec![(Msg::Checkpoint(c), false), (Msg::Checkpoint(other), true)]
        }
        (_, msg) => vec![(msg, false)],
    }
}
