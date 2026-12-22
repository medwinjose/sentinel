//! Pre-trade risk checks, inside the matching core. Every check is a
//! deterministic function of the requests applied so far, so replay of the
//! write-ahead log and the replicas reach the same reports; nothing here
//! reads a clock.
//!
//! The configuration is not part of the state: every replica and every
//! recovery must be started with the same [`RiskConfig`].

use std::collections::{BTreeMap, VecDeque};

use crate::protocol::RejectReason;
use crate::snapshot::{Dec, DecResult, Enc, MAX_COUNTER};

/// Limits applied to every client. The default has every check off.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RiskConfig {
    /// Largest quantity of one order, in lots.
    pub max_order_quantity: u64,
    /// Largest price × quantity of one order.
    pub max_order_notional: u128,
    /// Largest net position in lots, counting the client's resting orders
    /// and the order being checked as if all of them filled.
    pub max_position: u64,
    /// Largest sum of price × resting quantity, with the order being
    /// checked.
    pub max_open_notional: u128,
    /// A price may differ from the reference by at most this many basis
    /// points of the reference. The reference is the last trade price, else
    /// the book's midpoint, else `initial_reference`; with none of them
    /// there is no collar.
    pub collar_bps: Option<u32>,
    pub initial_reference: Option<i64>,
    /// At most `.0` order entries (new or replace, those that pass every
    /// check) by one client within the last `.1` requests applied by the
    /// exchange. The window counts requests, not seconds: the log carries
    /// no time.
    pub rate: Option<(u32, u64)>,
    /// The client that may kill and resume any client.
    pub operator: Option<u32>,
}

impl Default for RiskConfig {
    fn default() -> Self {
        Self {
            max_order_quantity: u64::MAX,
            max_order_notional: u128::MAX,
            max_position: u64::MAX,
            max_open_notional: u128::MAX,
            collar_bps: None,
            initial_reference: None,
            rate: None,
            operator: None,
        }
    }
}

/// What the exchange keeps for one client.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ClientRisk {
    /// Net position in lots: bought minus sold.
    pub position: i64,
    pub open_bid: u64,
    pub open_ask: u64,
    pub open_notional: u128,
    pub killed: bool,
    /// Values of the request counter at which recent entries passed.
    pub entries: VecDeque<u64>,
}

impl ClientRisk {
    /// What a client with no history looks like; it is not stored.
    fn is_blank(&self) -> bool {
        *self == ClientRisk::default()
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Risk {
    pub cfg: RiskConfig,
    /// Requests applied by the exchange, the clock of the rate window.
    pub requests: u64,
    /// Price of the last trade, 0 for none.
    pub last_trade: i64,
    pub clients: BTreeMap<u32, ClientRisk>,
}

/// An order being checked. `replaced` is the old order of a replace: its
/// price and resting quantity, which stop counting.
pub(crate) struct Candidate {
    pub client: u32,
    pub is_bid: bool,
    pub price: i64,
    pub quantity: u64,
    pub replaced: Option<(i64, u64)>,
}

impl Risk {
    pub fn client_mut(&mut self, client: u32) -> &mut ClientRisk {
        self.clients.entry(client).or_default()
    }

    /// Runs the checks in their fixed order and, if all pass, counts the
    /// entry for the rate window. `mid` is the book's midpoint (twice, so
    /// it stays an integer) when both sides rest.
    pub fn check(&mut self, c: &Candidate, mid2: Option<i128>) -> Result<(), RejectReason> {
        let cfg = self.cfg;
        let requests = self.requests;
        let reference = if self.last_trade > 0 {
            Some(i128::from(self.last_trade) * 2)
        } else {
            mid2.or(cfg.initial_reference.map(|p| i128::from(p) * 2))
        };
        let blank = ClientRisk::default();
        let st = self.clients.get(&c.client).unwrap_or(&blank);
        if st.killed {
            return Err(RejectReason::KillSwitchActive);
        }
        if let Some((max, window)) = cfg.rate {
            // Entries are in the order they were made, so the ones that have
            // left the window are a prefix.
            let left = st
                .entries
                .partition_point(|&at| at.saturating_add(window) <= requests);
            if st.entries.len() - left >= max as usize {
                return Err(RejectReason::RateLimit);
            }
        }
        if c.quantity > cfg.max_order_quantity {
            return Err(RejectReason::OrderTooLarge);
        }
        let notional = (c.price as u128) * u128::from(c.quantity);
        if notional > cfg.max_order_notional {
            return Err(RejectReason::NotionalTooLarge);
        }
        if let (Some(bps), Some(r2)) = (cfg.collar_bps, reference) {
            // |p − r| · 10 000 ≤ bps · r, with r2 = 2r.
            let diff2 = (i128::from(c.price) * 2 - r2).abs();
            if diff2 * 10_000 > i128::from(bps) * r2 {
                return Err(RejectReason::PriceCollar);
            }
        }
        let (old_price, old_qty) = c.replaced.unwrap_or((0, 0));
        let (open_bid, open_ask) = if c.is_bid {
            (st.open_bid - old_qty, st.open_ask)
        } else {
            (st.open_bid, st.open_ask - old_qty)
        };
        let worst = if c.is_bid {
            i128::from(st.position) + i128::from(open_bid) + i128::from(c.quantity)
        } else {
            -(i128::from(st.position) - i128::from(open_ask) - i128::from(c.quantity))
        };
        if worst > i128::from(cfg.max_position) {
            return Err(RejectReason::PositionLimit);
        }
        let open = st.open_notional - (old_price as u128) * u128::from(old_qty);
        if open.saturating_add(notional) > cfg.max_open_notional {
            return Err(RejectReason::OpenNotionalLimit);
        }
        if let Some((_, window)) = cfg.rate {
            let s = self.client_mut(c.client);
            while s
                .entries
                .front()
                .is_some_and(|&at| at.saturating_add(window) <= requests)
            {
                s.entries.pop_front();
            }
            s.entries.push_back(requests);
        }
        Ok(())
    }

    /// The canonical encoding: the request counter, the last trade price,
    /// and every client that is not blank, in ascending id order. Open
    /// quantities are not written; they are rebuilt from the resting orders.
    pub fn encode(&self, e: &mut Enc) {
        e.u64(self.requests);
        e.i64(self.last_trade);
        let stored: Vec<(&u32, &ClientRisk)> = self
            .clients
            .iter()
            .filter(|(_, s)| {
                let mut copy = (*s).clone();
                copy.open_bid = 0;
                copy.open_ask = 0;
                copy.open_notional = 0;
                !copy.is_blank()
            })
            .collect();
        e.u64(stored.len() as u64);
        for (id, s) in stored {
            e.u32(*id);
            e.i64(s.position);
            e.u8(u8::from(s.killed));
            e.u64(s.entries.len() as u64);
            for &at in &s.entries {
                e.u64(at);
            }
        }
    }

    pub fn decode(d: &mut Dec, cfg: RiskConfig) -> DecResult<Risk> {
        let mut r = Risk {
            cfg,
            requests: d.u64()?,
            last_trade: d.i64()?,
            clients: BTreeMap::new(),
        };
        if r.requests > MAX_COUNTER {
            return Err("counter out of range");
        }
        let n = d.count(21)?;
        let mut prev = None;
        for _ in 0..n {
            let id = d.u32()?;
            if prev.is_some_and(|p| p >= id) {
                return Err("risk clients not in ascending order");
            }
            prev = Some(id);
            let position = d.i64()?;
            if position.unsigned_abs() > MAX_COUNTER {
                return Err("position out of range");
            }
            let killed = match d.u8()? {
                0 => false,
                1 => true,
                _ => return Err("bad killed flag"),
            };
            let m = d.count(8)?;
            let mut entries = VecDeque::new();
            for _ in 0..m {
                entries.push_back(d.u64()?);
            }
            r.clients.insert(
                id,
                ClientRisk {
                    position,
                    killed,
                    entries,
                    ..ClientRisk::default()
                },
            );
        }
        Ok(r)
    }
}
