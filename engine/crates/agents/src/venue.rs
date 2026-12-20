//! The runner's only access to an exchange.
//!
//! A venue takes each agent's actions and reports what happened in two kinds
//! of event: what the exchange did (an order applied with its fills, a reject,
//! a cancel), at the time it did it, and what an agent learns (its own fills
//! and rejects, a trade on the market data), at the time it learns it. The
//! runner records the first kind (counts, the trust scorer, markouts) and
//! passes the second to the agents. Each agent decides on its own view of the
//! book.
//!
//! The in-process [`Exchange`] applies every action at once and reports both
//! kinds of event at once; every agent's view is the book itself. Other venues
//! (the agents as network clients of the gateway) deliver events later and
//! give each agent the book it has rebuilt from what it received.

use sentinel_core::book::OrderBook;
use sentinel_core::order::{AgentId, Order, Side};

use crate::action::AgentAction;
use crate::sim::{Exchange, Fill, MM_ID};

/// An event of a venue; times are whole microseconds of simulated time.
#[derive(Clone, Debug, PartialEq)]
pub enum VenueEvent {
    /// The exchange applied `order`. `aggressive`: it could trade with the
    /// book as it was on arrival; `fills`: every fill of every trade, the
    /// resting order's first, in matching order; `rests`: part of the order
    /// rests in the book afterwards.
    Placed {
        agent: AgentId,
        order: Order,
        aggressive: bool,
        fills: Vec<Fill>,
        rests: bool,
    },
    /// The exchange refused `order`.
    Rejected { agent: AgentId, order: Order },
    /// The exchange applied a cancel; `found` is false when the order was no
    /// longer resting.
    Cancelled {
        agent: AgentId,
        order_id: u64,
        timestamp: u64,
        found: bool,
    },
    /// `fill.agent_id` learns of one of its fills.
    OwnFill(Fill),
    /// `agent` learns that its order `order_id` was refused.
    OwnReject { agent: AgentId, order_id: u64 },
    /// The market maker learns of a trade. `maker` and `taker` are the
    /// owners as far as it can tell: its own id where the trade was one of
    /// its fills, another agent's otherwise.
    TradeSeen {
        price: i64,
        maker: AgentId,
        taker: AgentId,
    },
}

pub trait Venue {
    /// The book `agent` decides on.
    fn view(&self, agent: AgentId) -> &OrderBook;
    /// The exchange's own book.
    fn book(&self) -> &OrderBook;
    /// Sends one action of `agent` at time `now_us`.
    fn submit(&mut self, agent: AgentId, action: AgentAction, now_us: u64);
    /// Every event due at or before `now_us`, in time order.
    fn poll(&mut self, now_us: u64) -> Vec<VenueEvent>;
    /// Time of the next event not yet returned by [`poll`](Self::poll).
    fn next_due(&self) -> Option<u64>;
}

impl Venue for Exchange {
    fn view(&self, _agent: AgentId) -> &OrderBook {
        self.book()
    }

    fn book(&self) -> &OrderBook {
        Exchange::book(self)
    }

    fn submit(&mut self, agent: AgentId, action: AgentAction, _now_us: u64) {
        let events = match action {
            AgentAction::PlaceOrder(order) => {
                let book = Exchange::book(self);
                let aggressive = match order.side {
                    Side::Bid => book.best_ask().is_some_and(|p| order.price >= p),
                    Side::Ask => book.best_bid().is_some_and(|p| order.price <= p),
                };
                match self.place(order) {
                    Err(_) => vec![
                        VenueEvent::Rejected { agent, order },
                        VenueEvent::OwnReject {
                            agent,
                            order_id: order.id,
                        },
                    ],
                    Ok(fills) => {
                        let rests = Exchange::book(self).order(order.id).is_some();
                        let mut out = Vec::with_capacity(1 + fills.len() * 2);
                        out.push(VenueEvent::Placed {
                            agent,
                            order,
                            aggressive,
                            fills: fills.clone(),
                            rests,
                        });
                        for f in fills {
                            if f.maker {
                                out.push(VenueEvent::TradeSeen {
                                    price: f.price,
                                    maker: f.agent_id,
                                    taker: f.counterparty,
                                });
                            }
                            out.push(VenueEvent::OwnFill(f));
                        }
                        out
                    }
                }
            }
            AgentAction::CancelOrder {
                order_id,
                timestamp,
            } => vec![VenueEvent::Cancelled {
                agent,
                order_id,
                timestamp,
                found: self.cancel(order_id).is_ok(),
            }],
        };
        self.pending.extend(events);
    }

    fn poll(&mut self, _now_us: u64) -> Vec<VenueEvent> {
        std::mem::take(&mut self.pending)
    }

    fn next_due(&self) -> Option<u64> {
        None
    }
}

/// The owners of a trade as the market maker can tell them from its own
/// fills: `involved` when the trade was one of its fills.
pub fn seen_owners(involved: bool) -> (AgentId, AgentId) {
    if involved {
        (MM_ID, OTHERS_ID)
    } else {
        (OTHERS_ID, OTHERS_ID)
    }
}

/// An owner id no agent has: stands for every other participant.
pub const OTHERS_ID: AgentId = AgentId::MAX;

#[cfg(test)]
mod tests {
    use super::*;
    use sentinel_core::order::order_id;

    fn order(agent: AgentId, side: Side, price: i64, quantity: u64) -> AgentAction {
        AgentAction::PlaceOrder(Order {
            id: order_id(agent, 1),
            agent_id: agent,
            side,
            price,
            quantity,
            timestamp: 7,
        })
    }

    /// One event of the exchange side per action, then, for each trade,
    /// the trade once and the fills of both owners.
    #[test]
    fn the_exchange_reports_each_trade_once() {
        let mut x = Exchange::new();
        x.submit(1, order(1, Side::Ask, 100, 5), 0);
        let ev = x.poll(0);
        assert!(matches!(
            ev.as_slice(),
            [VenueEvent::Placed { agent: 1, rests: true, aggressive: false, fills, .. }] if fills.is_empty()
        ));
        x.submit(2, order(2, Side::Bid, 101, 3), 0);
        let ev = x.poll(0);
        assert_eq!(ev.len(), 4);
        assert!(matches!(
            &ev[0],
            VenueEvent::Placed { agent: 2, rests: false, aggressive: true, fills, .. } if fills.len() == 2
        ));
        assert_eq!(
            ev[1],
            VenueEvent::TradeSeen {
                price: 100,
                maker: 1,
                taker: 2
            }
        );
        assert!(matches!(&ev[2], VenueEvent::OwnFill(f) if f.agent_id == 1 && f.maker));
        assert!(
            matches!(&ev[3], VenueEvent::OwnFill(f) if f.agent_id == 2 && !f.maker && f.order_done)
        );
        assert!(x.poll(0).is_empty());
        x.submit(
            1,
            AgentAction::CancelOrder {
                timestamp: 9,
                order_id: order_id(1, 1),
            },
            0,
        );
        x.submit(
            1,
            AgentAction::CancelOrder {
                timestamp: 9,
                order_id: order_id(1, 1),
            },
            0,
        );
        let ev = x.poll(0);
        assert!(matches!(
            ev.as_slice(),
            [
                VenueEvent::Cancelled { found: true, .. },
                VenueEvent::Cancelled { found: false, .. }
            ]
        ));
        x.submit(3, order(3, Side::Bid, 0, 1), 0);
        let ev = x.poll(0);
        assert!(matches!(
            ev.as_slice(),
            [
                VenueEvent::Rejected { agent: 3, .. },
                VenueEvent::OwnReject { agent: 3, .. }
            ]
        ));
    }
}
