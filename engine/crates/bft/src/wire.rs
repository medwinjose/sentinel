//! Decoding of the canonical encoding of [`msg`](crate::msg): the exact
//! inverse of the encoder. Every byte string that decodes is the encoding of
//! what it decodes to, so a signature checked over the encoding covers the
//! bytes that arrived. A count is believed only as far as the bytes that
//! follow can hold that many items, so nothing larger than the input is ever
//! allocated for it.

use sentinel_gateway::protocol::{content, Report, Request, ServerMsg};

use crate::crypto::{Digest, Sig};
use crate::msg::{
    tag, CheckpointMsg, ClientRequest, Header, Msg, NewView, Phase, PreparedCert, Proposal,
    ReplicaId, Reply, Status, ViewChange, Vote,
};
use crate::proof::Proof;

/// Requests in one batch, at most.
pub const MAX_BATCH: usize = 1_024;
/// Replicas, and so votes, checkpoints and view changes in one certificate.
pub const MAX_REPLICAS: usize = 64;
/// Prepared certificates in a view change, and proposals in a new view.
pub const MAX_SLOTS: usize = 1_024;
/// Reports in one reply.
pub const MAX_REPORTS: usize = 1 << 20;

pub type Decoded<T> = Result<T, &'static str>;

/// Reads the encoding from its start.
pub struct Dec<'a>(pub &'a [u8]);

impl<'a> Dec<'a> {
    pub fn take(&mut self, n: usize) -> Decoded<&'a [u8]> {
        if n > self.0.len() {
            return Err("the message ends early");
        }
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        Ok(a)
    }

    fn array<const N: usize>(&mut self) -> Decoded<[u8; N]> {
        self.take(N)?
            .try_into()
            .map_err(|_| "the message ends early")
    }

    pub fn u8(&mut self) -> Decoded<u8> {
        Ok(self.array::<1>()?[0])
    }
    pub fn u32(&mut self) -> Decoded<u32> {
        Ok(u32::from_le_bytes(self.array()?))
    }
    pub fn u64(&mut self) -> Decoded<u64> {
        Ok(u64::from_le_bytes(self.array()?))
    }
    pub fn i64(&mut self) -> Decoded<i64> {
        Ok(i64::from_le_bytes(self.array()?))
    }
    pub fn digest(&mut self) -> Decoded<Digest> {
        self.array()
    }
    pub fn sig(&mut self) -> Decoded<Sig> {
        self.array()
    }

    fn tag(&mut self, want: &[u8]) -> Decoded<()> {
        if self.take(want.len())? == want {
            Ok(())
        } else {
            Err("a message of another kind")
        }
    }

    /// A number of items of at least `size` bytes each.
    pub fn count(&mut self, size: usize, most: usize) -> Decoded<usize> {
        let n = self.u64()?;
        let room = self.0.len() / size.max(1);
        if n > room.min(most) as u64 {
            return Err("more items than allowed");
        }
        Ok(n as usize)
    }

    /// A length-prefixed byte string.
    pub fn bytes(&mut self) -> Decoded<&'a [u8]> {
        let n = self.count(1, usize::MAX)?;
        self.take(n)
    }

    pub fn end(&self) -> Decoded<()> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err("bytes after the message")
        }
    }

    fn list<T>(
        &mut self,
        size: usize,
        most: usize,
        mut item: impl FnMut(&mut Self) -> Decoded<T>,
    ) -> Decoded<Vec<T>> {
        let n = self.count(size, most)?;
        (0..n).map(|_| item(self)).collect()
    }

    fn request(&mut self) -> Decoded<Request> {
        Ok(match self.u8()? {
            1 => Request::NewOrder {
                cl_ord_id: self.u64()?,
                side: self.u8()?,
                price: self.i64()?,
                quantity: self.u64()?,
            },
            2 => Request::Cancel {
                cl_ord_id: self.u64()?,
            },
            3 => Request::Replace {
                cl_ord_id: self.u64()?,
                new_cl_ord_id: self.u64()?,
                price: self.i64()?,
                quantity: self.u64()?,
            },
            4 => Request::Kill {
                target: self.u32()?,
            },
            5 => Request::Resume {
                target: self.u32()?,
            },
            6 => Request::Confirm {
                through: self.u64()?,
            },
            _ => return Err("unknown request"),
        })
    }

    fn report(&mut self) -> Decoded<Report> {
        let frame = self.bytes()?;
        match frame.get(2..).map(|_| ServerMsg::decode(content(frame))) {
            Some(Ok(m @ ServerMsg::App { seq: 0, report })) if m.encode() == frame => Ok(report),
            _ => Err("not a report"),
        }
    }

    /// A client's request, 77 bytes at least.
    fn client_request(&mut self) -> Decoded<ClientRequest> {
        Ok(ClientRequest {
            client: self.u32()?,
            client_seq: self.u64()?,
            request: self.request()?,
            sig: self.sig()?,
        })
    }

    pub fn batch(&mut self) -> Decoded<Vec<ClientRequest>> {
        self.list(77, MAX_BATCH, Self::client_request)
    }

    pub fn header(&mut self) -> Decoded<Header> {
        Ok(Header {
            view: self.u64()?,
            seq: self.u64()?,
            digest: self.digest()?,
            sig: self.sig()?,
        })
    }

    pub fn proposal(&mut self) -> Decoded<Proposal> {
        Ok(Proposal {
            header: self.header()?,
            batch: self.batch()?,
        })
    }

    pub fn vote(&mut self) -> Decoded<Vote> {
        self.tag(tag::VOTE)?;
        let phase = match self.u8()? {
            1 => Phase::Prepare,
            2 => Phase::Commit,
            _ => return Err("unknown phase"),
        };
        Ok(Vote {
            phase,
            view: self.u64()?,
            seq: self.u64()?,
            digest: self.digest()?,
            primary_sig: self.sig()?,
            replica: self.u32()?,
            sig: self.sig()?,
        })
    }

    pub fn votes(&mut self) -> Decoded<Vec<Vote>> {
        self.list(181, MAX_REPLICAS, Self::vote)
    }

    fn checkpoint(&mut self) -> Decoded<CheckpointMsg> {
        Ok(CheckpointMsg {
            seq: self.u64()?,
            state: self.digest()?,
            replica: self.u32()?,
            sig: self.sig()?,
        })
    }

    pub fn checkpoints(&mut self) -> Decoded<Vec<CheckpointMsg>> {
        self.list(108, MAX_REPLICAS, Self::checkpoint)
    }

    /// A header and its batch, and the prepares for it.
    pub fn prepared(&mut self) -> Decoded<PreparedCert> {
        Ok(PreparedCert {
            header: self.header()?,
            batch: self.batch()?,
            prepares: self.votes()?,
        })
    }

    fn view_change(&mut self) -> Decoded<ViewChange> {
        self.tag(tag::VIEW_CHANGE)?;
        Ok(ViewChange {
            view: self.u64()?,
            replica: self.u32()?,
            stable_seq: self.u64()?,
            stable_state: self.digest()?,
            stable_cert: self.checkpoints()?,
            prepared: self.list(128, MAX_SLOTS, Self::prepared)?,
            sig: self.sig()?,
        })
    }

    pub fn new_view(&mut self) -> Decoded<NewView> {
        self.tag(tag::NEW_VIEW)?;
        Ok(NewView {
            view: self.u64()?,
            replica: self.u32()?,
            view_changes: self.list(128, MAX_REPLICAS, Self::view_change)?,
            proposals: self.list(120, MAX_SLOTS, Self::proposal)?,
            sig: self.sig()?,
        })
    }

    fn status(&mut self) -> Decoded<Status> {
        self.tag(tag::STATUS)?;
        Ok(Status {
            replica: self.u32()?,
            view: self.u64()?,
            changing: match self.u8()? {
                0 => false,
                1 => true,
                _ => return Err("neither yes nor no"),
            },
            last_exec: self.u64()?,
            stable_seq: self.u64()?,
            excluded: self.u64()?,
            sig: self.sig()?,
        })
    }

    fn reply(&mut self) -> Decoded<Reply> {
        self.tag(tag::REPLY)?;
        Ok(Reply {
            client: self.u32()?,
            client_seq: self.u64()?,
            result: self.list(12, MAX_REPORTS, Self::report)?,
            replica: self.u32()? as ReplicaId,
            sig: self.sig()?,
        })
    }

    pub fn proof(&mut self) -> Decoded<Proof> {
        Ok(match self.u8()? {
            1 => Proof::ConflictingHeaders(self.header()?, self.header()?),
            2 => Proof::ConflictingCheckpoints(self.checkpoint()?, self.checkpoint()?),
            3 => Proof::BadEmbedding(self.vote()?),
            4 => Proof::ForgedRequest(self.proposal()?),
            5 => Proof::BadNewView(Box::new(self.new_view()?)),
            6 => Proof::CheckpointMinority {
                minority: self.checkpoint()?,
                quorum: self.checkpoints()?,
            },
            _ => return Err("unknown proof"),
        })
    }

    fn msg(&mut self) -> Decoded<Msg> {
        Ok(match self.u8()? {
            1 => Msg::Request(self.client_request()?),
            2 => Msg::PrePrepare(self.proposal()?),
            3 => Msg::Vote(self.vote()?),
            4 => Msg::Checkpoint(self.checkpoint()?),
            5 => Msg::ViewChange(Box::new(self.view_change()?)),
            6 => Msg::NewView(Box::new(self.new_view()?)),
            7 => Msg::Status(self.status()?),
            8 => Msg::FetchState { seq: self.u64()? },
            9 => Msg::State {
                seq: self.u64()?,
                bytes: self.bytes()?.to_vec(),
            },
            10 => Msg::Proof(Box::new(self.proof()?)),
            11 => Msg::Reply(self.reply()?),
            12 => Msg::Stable(self.checkpoints()?),
            _ => return Err("unknown message"),
        })
    }
}

/// Decodes one message, all of `bytes`.
pub fn decode(bytes: &[u8]) -> Decoded<Msg> {
    let mut d = Dec(bytes);
    let m = d.msg()?;
    d.end()?;
    Ok(m)
}

/// Decodes one proof, all of `bytes`.
pub fn decode_proof(bytes: &[u8]) -> Decoded<Proof> {
    let mut d = Dec(bytes);
    let p = d.proof()?;
    d.end()?;
    Ok(p)
}
