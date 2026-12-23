//! Messages between clients and replicas, their canonical encoding and
//! their signatures.
//!
//! Every signature covers a domain tag naming the kind of statement
//! followed by the statement's canonical encoding, so a signature on one
//! kind of message can never be read as another. The encoding is used for
//! signing and hashing and is what travels ([`wire`](crate::wire) reads it).

use sentinel_gateway::protocol::{Report, Request, ServerMsg};

use crate::crypto::{sha256, Digest, Keypair, PublicKey, Sig};
use crate::proof::Proof;

pub type ReplicaId = u32;

/// What a signature begins with, by kind of statement.
pub mod tag {
    pub const REQUEST: &[u8] = b"SNTLBFT1 request";
    pub const HEADER: &[u8] = b"SNTLBFT1 pre-prepare";
    pub const VOTE: &[u8] = b"SNTLBFT1 vote";
    pub const CHECKPOINT: &[u8] = b"SNTLBFT1 checkpoint";
    pub const VIEW_CHANGE: &[u8] = b"SNTLBFT1 view-change";
    pub const NEW_VIEW: &[u8] = b"SNTLBFT1 new-view";
    pub const STATUS: &[u8] = b"SNTLBFT1 status";
    pub const REPLY: &[u8] = b"SNTLBFT1 reply";
    pub const BATCH: &[u8] = b"SNTLBFT1 batch";
    pub const HELLO: &[u8] = b"SNTLBFT1 hello";
}

/// Canonical little-endian encoding.
#[derive(Default)]
pub struct Enc(pub Vec<u8>);

impl Enc {
    pub fn u8(&mut self, v: u8) {
        self.0.push(v);
    }
    pub fn u32(&mut self, v: u32) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    pub fn u64(&mut self, v: u64) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    pub fn i64(&mut self, v: i64) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    pub fn raw(&mut self, v: &[u8]) {
        self.0.extend_from_slice(v);
    }
    /// A length-prefixed byte string.
    pub fn bytes(&mut self, v: &[u8]) {
        self.u64(v.len() as u64);
        self.raw(v);
    }
    pub fn count(&mut self, n: usize) {
        self.u64(n as u64);
    }
}

fn tagged(tag: &[u8], body: Enc) -> Vec<u8> {
    let mut v = Vec::with_capacity(tag.len() + body.0.len());
    v.extend_from_slice(tag);
    v.extend_from_slice(&body.0);
    v
}

pub fn encode_request(e: &mut Enc, r: &Request) {
    match *r {
        Request::NewOrder {
            cl_ord_id,
            side,
            price,
            quantity,
        } => {
            e.u8(1);
            e.u64(cl_ord_id);
            e.u8(side);
            e.i64(price);
            e.u64(quantity);
        }
        Request::Cancel { cl_ord_id } => {
            e.u8(2);
            e.u64(cl_ord_id);
        }
        Request::Replace {
            cl_ord_id,
            new_cl_ord_id,
            price,
            quantity,
        } => {
            e.u8(3);
            e.u64(cl_ord_id);
            e.u64(new_cl_ord_id);
            e.i64(price);
            e.u64(quantity);
        }
        Request::Kill { target } => {
            e.u8(4);
            e.u32(target);
        }
        Request::Resume { target } => {
            e.u8(5);
            e.u32(target);
        }
        Request::Confirm { through } => {
            e.u8(6);
            e.u64(through);
        }
    }
}

pub fn encode_reports(e: &mut Enc, reports: &[Report]) {
    e.count(reports.len());
    for &report in reports {
        e.bytes(&ServerMsg::App { seq: 0, report }.encode());
    }
}

/// A client's signed request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClientRequest {
    pub client: u32,
    pub client_seq: u64,
    pub request: Request,
    pub sig: Sig,
}

impl ClientRequest {
    fn body(client: u32, client_seq: u64, request: &Request) -> Vec<u8> {
        let mut e = Enc::default();
        e.u32(client);
        e.u64(client_seq);
        encode_request(&mut e, request);
        tagged(tag::REQUEST, e)
    }

    pub fn new(key: &Keypair, client: u32, client_seq: u64, request: Request) -> Self {
        let sig = key.sign(&Self::body(client, client_seq, &request));
        Self {
            client,
            client_seq,
            request,
            sig,
        }
    }

    pub fn verify(&self, key: &PublicKey) -> bool {
        key.verify(
            &Self::body(self.client, self.client_seq, &self.request),
            &self.sig,
        )
    }

    pub fn encode(&self, e: &mut Enc) {
        e.u32(self.client);
        e.u64(self.client_seq);
        encode_request(e, &self.request);
        e.raw(&self.sig);
    }

    pub fn digest(&self) -> Digest {
        let mut e = Enc::default();
        self.encode(&mut e);
        sha256(&[tag::REQUEST, &e.0])
    }
}

/// The digest of a batch of requests, in order.
pub fn batch_digest(batch: &[ClientRequest]) -> Digest {
    let mut e = Enc::default();
    e.count(batch.len());
    for r in batch {
        r.encode(&mut e);
    }
    sha256(&[tag::BATCH, &e.0])
}

pub fn encode_batch(e: &mut Enc, batch: &[ClientRequest]) {
    e.count(batch.len());
    for r in batch {
        r.encode(e);
    }
}

/// The primary's signed assignment of a batch digest to a sequence number
/// in a view.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    pub view: u64,
    pub seq: u64,
    pub digest: Digest,
    pub sig: Sig,
}

impl Header {
    pub fn body(view: u64, seq: u64, digest: &Digest) -> Vec<u8> {
        let mut e = Enc::default();
        e.u64(view);
        e.u64(seq);
        e.raw(digest);
        tagged(tag::HEADER, e)
    }

    pub fn new(key: &Keypair, view: u64, seq: u64, digest: Digest) -> Self {
        let sig = key.sign(&Self::body(view, seq, &digest));
        Self {
            view,
            seq,
            digest,
            sig,
        }
    }

    pub fn verify(&self, key: &PublicKey) -> bool {
        key.verify(&Self::body(self.view, self.seq, &self.digest), &self.sig)
    }

    pub fn encode(&self, e: &mut Enc) {
        e.u64(self.view);
        e.u64(self.seq);
        e.raw(&self.digest);
        e.raw(&self.sig);
    }
}

/// A header with its batch: a pre-prepare, or a proposal of a new view.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Proposal {
    pub header: Header,
    pub batch: Vec<ClientRequest>,
}

impl Proposal {
    pub fn encode(&self, e: &mut Enc) {
        self.header.encode(e);
        encode_batch(e, &self.batch);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Phase {
    Prepare,
    Commit,
}

/// A replica's prepare or commit. It carries the primary's signature on
/// (view, seq, digest), so a replica can only vote for a batch the primary
/// signed; a vote whose embedded signature is invalid is evidence against
/// the voter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Vote {
    pub phase: Phase,
    pub view: u64,
    pub seq: u64,
    pub digest: Digest,
    pub primary_sig: Sig,
    pub replica: ReplicaId,
    pub sig: Sig,
}

impl Vote {
    fn body(&self) -> Vec<u8> {
        let mut e = Enc::default();
        e.u8(match self.phase {
            Phase::Prepare => 1,
            Phase::Commit => 2,
        });
        e.u64(self.view);
        e.u64(self.seq);
        e.raw(&self.digest);
        e.raw(&self.primary_sig);
        e.u32(self.replica);
        tagged(tag::VOTE, e)
    }

    pub fn new(key: &Keypair, phase: Phase, header: &Header, replica: ReplicaId) -> Self {
        let mut v = Self {
            phase,
            view: header.view,
            seq: header.seq,
            digest: header.digest,
            primary_sig: header.sig,
            replica,
            sig: [0; 64],
        };
        v.sig = key.sign(&v.body());
        v
    }

    /// Re-signs after a change (used to model a faulty replica).
    pub fn resign(&mut self, key: &Keypair) {
        self.sig = key.sign(&self.body());
    }

    pub fn verify(&self, key: &PublicKey) -> bool {
        key.verify(&self.body(), &self.sig)
    }

    /// The primary's header this vote embeds.
    pub fn header(&self) -> Header {
        Header {
            view: self.view,
            seq: self.seq,
            digest: self.digest,
            sig: self.primary_sig,
        }
    }

    pub fn encode(&self, e: &mut Enc) {
        e.raw(&self.body());
        e.raw(&self.sig);
    }
}

/// A replica's signed digest of its state after executing `seq`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CheckpointMsg {
    pub seq: u64,
    pub state: Digest,
    pub replica: ReplicaId,
    pub sig: Sig,
}

impl CheckpointMsg {
    fn body(seq: u64, state: &Digest, replica: ReplicaId) -> Vec<u8> {
        let mut e = Enc::default();
        e.u64(seq);
        e.raw(state);
        e.u32(replica);
        tagged(tag::CHECKPOINT, e)
    }

    pub fn new(key: &Keypair, seq: u64, state: Digest, replica: ReplicaId) -> Self {
        Self {
            seq,
            state,
            replica,
            sig: key.sign(&Self::body(seq, &state, replica)),
        }
    }

    pub fn verify(&self, key: &PublicKey) -> bool {
        key.verify(&Self::body(self.seq, &self.state, self.replica), &self.sig)
    }

    pub fn encode(&self, e: &mut Enc) {
        e.u64(self.seq);
        e.raw(&self.state);
        e.u32(self.replica);
        e.raw(&self.sig);
    }
}

/// Evidence that a batch was prepared in a view: the primary's header, the
/// batch, and 2f prepares of distinct backups.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreparedCert {
    pub header: Header,
    pub batch: Vec<ClientRequest>,
    pub prepares: Vec<Vote>,
}

impl PreparedCert {
    pub fn encode(&self, e: &mut Enc) {
        self.header.encode(e);
        encode_batch(e, &self.batch);
        e.count(self.prepares.len());
        for v in &self.prepares {
            v.encode(e);
        }
    }
}

/// A replica's request to move to `view`, with its last stable checkpoint
/// (and the 2f + 1 checkpoint messages that prove it) and every batch it
/// prepared after it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ViewChange {
    pub view: u64,
    pub replica: ReplicaId,
    pub stable_seq: u64,
    pub stable_state: Digest,
    pub stable_cert: Vec<CheckpointMsg>,
    pub prepared: Vec<PreparedCert>,
    pub sig: Sig,
}

impl ViewChange {
    fn body(&self) -> Vec<u8> {
        let mut e = Enc::default();
        e.u64(self.view);
        e.u32(self.replica);
        e.u64(self.stable_seq);
        e.raw(&self.stable_state);
        e.count(self.stable_cert.len());
        for c in &self.stable_cert {
            c.encode(&mut e);
        }
        e.count(self.prepared.len());
        for p in &self.prepared {
            p.encode(&mut e);
        }
        tagged(tag::VIEW_CHANGE, e)
    }

    pub fn sign(&mut self, key: &Keypair) {
        self.sig = key.sign(&self.body());
    }

    pub fn verify(&self, key: &PublicKey) -> bool {
        key.verify(&self.body(), &self.sig)
    }

    pub fn encode(&self, e: &mut Enc) {
        e.raw(&self.body());
        e.raw(&self.sig);
    }
}

/// The new primary's message starting `view`: 2f + 1 view changes and the
/// proposals they determine.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewView {
    pub view: u64,
    pub replica: ReplicaId,
    pub view_changes: Vec<ViewChange>,
    pub proposals: Vec<Proposal>,
    pub sig: Sig,
}

impl NewView {
    fn body(&self) -> Vec<u8> {
        let mut e = Enc::default();
        e.u64(self.view);
        e.u32(self.replica);
        e.count(self.view_changes.len());
        for vc in &self.view_changes {
            vc.encode(&mut e);
        }
        e.count(self.proposals.len());
        for p in &self.proposals {
            p.encode(&mut e);
        }
        tagged(tag::NEW_VIEW, e)
    }

    pub fn sign(&mut self, key: &Keypair) {
        self.sig = key.sign(&self.body());
    }

    pub fn verify(&self, key: &PublicKey) -> bool {
        key.verify(&self.body(), &self.sig)
    }

    pub fn encode(&self, e: &mut Enc) {
        e.raw(&self.body());
        e.raw(&self.sig);
    }
}

/// A replica's periodic summary; peers answer with what it is missing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Status {
    pub replica: ReplicaId,
    pub view: u64,
    pub changing: bool,
    pub last_exec: u64,
    pub stable_seq: u64,
    /// Bit i: the replica has excluded replica i (replicas 0..64).
    pub excluded: u64,
    pub sig: Sig,
}

impl Status {
    fn body(&self) -> Vec<u8> {
        let mut e = Enc::default();
        e.u32(self.replica);
        e.u64(self.view);
        e.u8(u8::from(self.changing));
        e.u64(self.last_exec);
        e.u64(self.stable_seq);
        e.u64(self.excluded);
        tagged(tag::STATUS, e)
    }

    pub fn sign(&mut self, key: &Keypair) {
        self.sig = key.sign(&self.body());
    }

    pub fn verify(&self, key: &PublicKey) -> bool {
        key.verify(&self.body(), &self.sig)
    }
}

/// A replica's signed answer to a client: the reports the request added to
/// the client's own journal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reply {
    pub client: u32,
    pub client_seq: u64,
    pub result: Vec<Report>,
    pub replica: ReplicaId,
    pub sig: Sig,
}

impl Reply {
    fn body(&self) -> Vec<u8> {
        let mut e = Enc::default();
        e.u32(self.client);
        e.u64(self.client_seq);
        encode_reports(&mut e, &self.result);
        e.u32(self.replica);
        tagged(tag::REPLY, e)
    }

    pub fn sign(&mut self, key: &Keypair) {
        self.sig = key.sign(&self.body());
    }

    pub fn verify(&self, key: &PublicKey) -> bool {
        key.verify(&self.body(), &self.sig)
    }

    /// The bytes two replies must share to count as matching.
    pub fn result_bytes(&self) -> Vec<u8> {
        let mut e = Enc::default();
        encode_reports(&mut e, &self.result);
        e.0
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Msg {
    Request(ClientRequest),
    PrePrepare(Proposal),
    Vote(Vote),
    Checkpoint(CheckpointMsg),
    ViewChange(Box<ViewChange>),
    NewView(Box<NewView>),
    Status(Status),
    /// Asks for the state at a stable checkpoint.
    FetchState {
        seq: u64,
    },
    /// The state at `seq`; checked against the stable checkpoint's digest.
    State {
        seq: u64,
        bytes: Vec<u8>,
    },
    Proof(Box<Proof>),
    Reply(Reply),
    /// The whole certificate of a stable checkpoint, for a replica so far
    /// behind that it does not collect the single messages.
    Stable(Vec<CheckpointMsg>),
}

impl Msg {
    pub fn kind(&self) -> &'static str {
        match self {
            Msg::Request(_) => "request",
            Msg::PrePrepare(_) => "pre-prepare",
            Msg::Vote(v) => match v.phase {
                Phase::Prepare => "prepare",
                Phase::Commit => "commit",
            },
            Msg::Checkpoint(_) => "checkpoint",
            Msg::ViewChange(_) => "view-change",
            Msg::NewView(_) => "new-view",
            Msg::Status(_) => "status",
            Msg::FetchState { .. } => "fetch-state",
            Msg::State { .. } => "state",
            Msg::Proof(_) => "proof",
            Msg::Reply(_) => "reply",
            Msg::Stable(_) => "stable",
        }
    }

    /// The canonical encoding: a kind byte and the message.
    pub fn encode(&self) -> Vec<u8> {
        let mut e = Enc::default();
        match self {
            Msg::Request(r) => {
                e.u8(1);
                r.encode(&mut e);
            }
            Msg::PrePrepare(p) => {
                e.u8(2);
                p.encode(&mut e);
            }
            Msg::Vote(v) => {
                e.u8(3);
                v.encode(&mut e);
            }
            Msg::Checkpoint(c) => {
                e.u8(4);
                c.encode(&mut e);
            }
            Msg::ViewChange(vc) => {
                e.u8(5);
                vc.encode(&mut e);
            }
            Msg::NewView(nv) => {
                e.u8(6);
                nv.encode(&mut e);
            }
            Msg::Status(s) => {
                e.u8(7);
                e.raw(&s.body());
                e.raw(&s.sig);
            }
            Msg::FetchState { seq } => {
                e.u8(8);
                e.u64(*seq);
            }
            Msg::State { seq, bytes } => {
                e.u8(9);
                e.u64(*seq);
                e.bytes(bytes);
            }
            Msg::Proof(p) => {
                e.u8(10);
                p.encode(&mut e);
            }
            Msg::Reply(r) => {
                e.u8(11);
                e.raw(&r.body());
                e.raw(&r.sig);
            }
            Msg::Stable(cert) => {
                e.u8(12);
                e.count(cert.len());
                for c in cert {
                    c.encode(&mut e);
                }
            }
        }
        e.0
    }
}
