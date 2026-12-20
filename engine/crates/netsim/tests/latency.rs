//! Messages take their stated time, and each agent's view holds only what
//! has reached it.

use sentinel_agents::action::AgentAction;
use sentinel_agents::venue::{Venue, VenueEvent, OTHERS_ID};
use sentinel_core::order::{order_id, Order, Side};
use sentinel_netsim::{NetConfig, NetVenue, CLIENTS};

const L: u64 = 1_000;

fn bid(agent: u32, seq: u64, price: i64, quantity: u64, at: u64) -> AgentAction {
    AgentAction::PlaceOrder(Order {
        id: order_id(agent, seq),
        agent_id: agent,
        side: Side::Bid,
        price,
        quantity,
        timestamp: at,
    })
}

fn ask(agent: u32, seq: u64, price: i64, quantity: u64, at: u64) -> AgentAction {
    AgentAction::PlaceOrder(Order {
        id: order_id(agent, seq),
        agent_id: agent,
        side: Side::Ask,
        price,
        quantity,
        timestamp: at,
    })
}

/// A venue with latency `L` for every client, its logons done.
fn venue() -> NetVenue {
    let mut v = NetVenue::new(NetConfig::with_latency([L; CLIENTS]));
    while let Some(t) = v.next_due() {
        assert!(v.poll(t).is_empty());
    }
    v
}

#[test]
fn an_order_reaches_the_exchange_after_one_latency_and_the_views_after_two() {
    let mut v = venue();
    let t = 10_000;
    v.submit(1, bid(1, 1, 100, 5, t), t);
    assert!(v.poll(t).is_empty());
    assert_eq!(v.book().best_bid(), None);
    assert_eq!(v.next_due(), Some(t + L));

    let ev = v.poll(t + L);
    assert!(matches!(
        ev.as_slice(),
        [VenueEvent::Placed {
            agent: 1,
            rests: true,
            aggressive: false,
            ..
        }]
    ));
    assert_eq!(v.book().best_bid(), Some(100));
    // Neither the sender's acknowledgement nor the feed has arrived yet.
    assert_eq!(v.view(1).best_bid(), None);
    assert_eq!(v.view(2).best_bid(), None);

    assert!(v.poll(t + 2 * L).is_empty());
    let own = v.view(1).order(order_id(1, 1)).copied();
    assert_eq!(
        own.map(|o| (o.price, o.quantity, o.agent_id)),
        Some((100, 5, 1))
    );
    assert_eq!(v.view(1).best_bid_excluding(1), None);
    // Another agent sees the level as someone else's.
    assert_eq!(v.view(2).best_bid(), Some(100));
    assert_eq!(v.view(2).best_bid_excluding(2), Some(100));
    assert_eq!(v.view(2).order(order_id(1, 1)), None);
    let others = v.view(2).levels(Side::Bid);
    assert_eq!(others.len(), 1);
    assert!(others[0].1.iter().all(|o| o.agent_id == OTHERS_ID));
    assert_eq!(v.finish().report_gaps, 0);
}

#[test]
fn a_fill_reaches_both_owners_and_the_market_maker_sees_the_trade() {
    let mut v = venue();
    let t = 10_000;
    // Agent 1 rests a bid; the market maker (5) sells into it later.
    v.submit(1, bid(1, 1, 100, 5, t), t);
    for d in [t + L, t + 2 * L] {
        drop(v.poll(d));
    }
    let t2 = 20_000;
    v.submit(5, ask(5, 1, 100, 2, t2), t2);
    let ev = v.poll(t2 + L);
    let [VenueEvent::Placed {
        agent: 5,
        fills,
        rests: false,
        aggressive: true,
        ..
    }] = ev.as_slice()
    else {
        panic!("{ev:?}");
    };
    assert_eq!(fills.len(), 2);
    assert!(fills[0].maker && fills[0].agent_id == 1 && fills[0].counterparty == 5);
    assert!(!fills[1].maker && fills[1].agent_id == 5 && fills[1].counterparty == 1);
    assert!(fills[1].order_done && !fills[0].order_done);
    assert_eq!(fills[0].timestamp, t2);

    let ev = v.poll(t2 + 2 * L);
    let own: Vec<(u32, bool)> = ev
        .iter()
        .filter_map(|e| match e {
            VenueEvent::OwnFill(f) => Some((f.agent_id, f.maker)),
            _ => None,
        })
        .collect();
    assert_eq!(own, vec![(1, true), (5, false)]);
    // The trade was the market maker's own, and it can tell.
    assert!(ev.contains(&VenueEvent::TradeSeen {
        price: 100,
        maker: 5,
        taker: OTHERS_ID,
    }));
    assert_eq!(v.view(1).order(order_id(1, 1)).map(|o| o.quantity), Some(3));
    assert_eq!(v.view(3).best_bid(), Some(100));
    assert_eq!(v.view(3).depth_within(Side::Bid, 0, None), 3);
    assert!(v.finish().clean());
}

#[test]
fn a_cancel_behind_a_fill_is_not_found() {
    let mut v = venue();
    let t = 10_000;
    v.submit(1, bid(1, 1, 100, 5, t), t);
    for d in [t + L, t + 2 * L] {
        drop(v.poll(d));
    }
    // The fill reaches the exchange before the cancel sent after it.
    let t2 = 20_000;
    v.submit(2, ask(2, 1, 100, 5, t2), t2);
    v.submit(
        1,
        AgentAction::CancelOrder {
            timestamp: t2 + 10,
            order_id: order_id(1, 1),
        },
        t2 + 10,
    );
    drop(v.poll(t2 + L));
    let ev = v.poll(t2 + 10 + L);
    assert!(matches!(
        ev.as_slice(),
        [VenueEvent::Cancelled {
            agent: 1,
            found: false,
            ..
        }]
    ));
    drop(v.poll(t2 + 10 + 2 * L));
    assert_eq!(v.view(1).order(order_id(1, 1)), None);
    assert!(v.finish().clean());
}

#[test]
fn a_refused_order_is_reported_to_its_sender() {
    let mut v = venue();
    let t = 10_000;
    v.submit(4, bid(4, 1, 0, 5, t), t);
    let ev = v.poll(t + L);
    assert!(matches!(
        ev.as_slice(),
        [VenueEvent::Rejected { agent: 4, .. }]
    ));
    let ev = v.poll(t + 2 * L);
    assert!(matches!(
        ev.as_slice(),
        [VenueEvent::OwnReject { agent: 4, order_id: id }] if *id == order_id(4, 1)
    ));
}

#[test]
fn quiet_clients_keep_their_sessions() {
    // No request for ten minutes of simulated time: heartbeats keep every
    // session open.
    let mut v = venue();
    let mut t = 0;
    while t < 600_000_000 {
        t += 500_000;
        drop(v.poll(t));
    }
    let s = v.finish();
    assert_eq!(s.logouts, 0);
    assert!(s.clean());
}
