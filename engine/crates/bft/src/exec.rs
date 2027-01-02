//! The replicated state: the gateway's state (the matching core and every
//! client's session) and, per client, the replies to its most recent
//! requests, so a replica can answer a resent request after a state
//! transfer. Both replicas and the simulation's reference apply requests
//! through this type.

use std::collections::BTreeMap;

use sentinel_gateway::gateway::{Gateway, GatewayConfig};
use sentinel_gateway::protocol::{content, Report, Request, ServerMsg};

use crate::crypto::{sha256, Digest};
use crate::msg::{encode_reports, ClientRequest, Enc};

/// What applying one request did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Applied {
    /// Applied; the reports it added to the client's journal.
    Done(Vec<Report>),
    /// Already applied; the reply kept for it, if it is recent enough.
    Duplicate(Option<Vec<Report>>),
    /// Not the client's next request number: skipped, as on every replica.
    Skipped,
}

pub struct Executor {
    gw: Gateway,
    replies: BTreeMap<u32, BTreeMap<u64, Vec<Report>>>,
    /// Replies kept per client.
    keep: usize,
}

impl Executor {
    pub fn new(keep: usize) -> Self {
        Self {
            gw: Gateway::new(GatewayConfig::default(), Default::default()),
            replies: BTreeMap::new(),
            keep: keep.max(1),
        }
    }

    pub fn gateway(&self) -> &Gateway {
        &self.gw
    }

    /// The client's next request number.
    pub fn next(&self, client: u32) -> u64 {
        self.gw.session(client).map_or(1, |(next, _)| next)
    }

    pub fn reply(&self, client: u32, client_seq: u64) -> Option<&Vec<Report>> {
        self.replies.get(&client).and_then(|m| m.get(&client_seq))
    }

    /// Applies a request in its session's order. `corrupt` changes a new
    /// order's quantity first; it models a faulty replica.
    pub fn apply(&mut self, r: &ClientRequest, corrupt: bool) -> Applied {
        let next = self.next(r.client);
        if r.client_seq < next {
            return Applied::Duplicate(self.reply(r.client, r.client_seq).cloned());
        }
        if r.client_seq > next {
            return Applied::Skipped;
        }
        let mut request = r.request;
        if corrupt {
            if let Request::NewOrder { quantity, .. } = &mut request {
                *quantity += 1;
            }
        }
        let before = self.gw.session(r.client).map_or(0, |(_, last)| last);
        if self
            .gw
            .apply_logged(r.client, r.client_seq, request)
            .is_err()
        {
            return Applied::Skipped;
        }
        // Nobody follows a replica's market data.
        let _ = self.gw.exchange_mut().take_market_data();
        let new = self.gw.reports_after(r.client, before);
        let result: Vec<Report> = new.map(|(_, report)| report).collect();
        let m = self.replies.entry(r.client).or_default();
        m.insert(r.client_seq, result.clone());
        while m.len() > self.keep {
            m.pop_first();
        }
        Applied::Done(result)
    }

    /// The canonical encoding of the state: the gateway's state, then the
    /// reply table in client and request order.
    pub fn state_bytes(&self) -> Vec<u8> {
        let mut e = Enc::default();
        e.bytes(&self.gw.encode_state());
        e.count(self.replies.len());
        for (client, m) in &self.replies {
            e.u32(*client);
            e.count(m.len());
            for (seq, reports) in m {
                e.u64(*seq);
                encode_reports(&mut e, reports);
            }
        }
        e.0
    }

    pub fn state_digest(&self) -> Digest {
        sha256(&[&self.state_bytes()])
    }

    pub fn from_state_bytes(bytes: &[u8], keep: usize) -> Option<Self> {
        let mut d = Dec(bytes);
        let gw_len = usize::try_from(d.u64()?).ok()?;
        let gw = Gateway::decode_state(GatewayConfig::default(), d.take(gw_len)?).ok()?;
        let mut replies = BTreeMap::new();
        for _ in 0..d.u64()? {
            let client = d.u32()?;
            let mut m = BTreeMap::new();
            for _ in 0..d.u64()? {
                let seq = d.u64()?;
                let mut reports = Vec::new();
                for _ in 0..d.u64()? {
                    let len = usize::try_from(d.u64()?).ok()?;
                    let frame = d.take(len)?;
                    match ServerMsg::decode(content(frame)) {
                        Ok(ServerMsg::App { report, .. }) => reports.push(report),
                        _ => return None,
                    }
                }
                m.insert(seq, reports);
            }
            replies.insert(client, m);
        }
        if !d.0.is_empty() {
            return None;
        }
        let state = Self {
            gw,
            replies,
            keep: keep.max(1),
        };
        // One state has one encoding: a table out of order or with an entry
        // twice would read as the same state under another digest.
        (state.state_bytes() == bytes).then_some(state)
    }
}

struct Dec<'a>(&'a [u8]);

impl<'a> Dec<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        if self.0.len() < n {
            return None;
        }
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        Some(a)
    }
    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }
    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }
}
