//! Messages take their stated time, and each agent's view holds only what
//! has reached it.

use sentinel_agents::action::AgentAction;
use sentinel_agents::sim::{run_on, SimConfig};
use sentinel_agents::venue::{Venue, VenueEvent, OTHERS_ID};
use sentinel_core::order::{order_id, Order, Side};
use sentinel_netsim::{ExchangeDelay, NetConfig, NetVenue, CLIENTS};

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

/// A venue whose exchange holds its outputs for delays drawn from `table`.
fn delayed(table: &[u64], seed: u64) -> NetVenue {
    let mut v = NetVenue::new(NetConfig {
        exchange_delay: Some(ExchangeDelay {
            table_us: table.to_vec(),
            step_us: None,
            seed,
        }),
        ..NetConfig::with_latency([L; CLIENTS])
    });
    while let Some(t) = v.next_due() {
        assert!(v.poll(t).is_empty());
    }
    v
}

#[test]
fn the_exchange_delay_holds_outputs_and_not_requests() {
    const D: u64 = 7_000;
    let mut v = delayed(&[D], 1);
    let t = 10_000;
    v.submit(1, bid(1, 1, 100, 5, t), t);
    assert_eq!(v.poll(t + L).len(), 1, "applied when it arrives");
    assert_eq!(v.book().best_bid(), Some(100));
    assert!(v.poll(t + 2 * L + D - 1).is_empty());
    assert_eq!(v.view(1).best_bid(), None);
    assert_eq!(v.view(2).best_bid(), None);
    drop(v.poll(t + 2 * L + D));
    assert_eq!(v.view(1).best_bid(), Some(100), "its own acknowledgement");
    assert_eq!(v.view(2).best_bid(), Some(100), "the market data");
    assert!(v.finish().clean());
}

/// Times at which client 2 sees each of the bids that client 1 sends, one
/// every `gap` microseconds.
fn seen_at(v: &mut NetVenue, orders: u64, gap: u64) -> Vec<u64> {
    let mut seen = Vec::new();
    let mut deliver = |v: &mut NetVenue, until: u64| {
        while let Some(d) = v.next_due().filter(|d| *d <= until) {
            drop(v.poll(d));
            while v.view(2).best_bid() >= Some(100 + seen.len() as i64) {
                seen.push(d);
            }
        }
    };
    for k in 0..orders {
        let t = 1_000_000 + k * gap;
        deliver(v, t);
        v.submit(1, bid(1, k + 1, 100 + k as i64, 5, t), t);
    }
    deliver(v, u64::MAX);
    assert!(v.finish().clean());
    seen
}

#[test]
fn outputs_never_overtake_those_of_an_earlier_request() {
    // Orders 1 ms apart, delays of 0 or 20 ms.
    let mut v = delayed(&[0, 20_000], 3);
    let seen = seen_at(&mut v, 300, 1_000);
    assert_eq!(seen.len(), 300);
    assert!(seen.windows(2).all(|w| w[0] <= w[1]));
    let sent = |k: usize| 1_000_000 + 1_000 * k as u64;
    let waits: Vec<u64> = seen
        .iter()
        .enumerate()
        .map(|(k, s)| s - sent(k) - 2 * L)
        .collect();
    assert!(waits.iter().all(|w| *w <= 20_000));
    // A held output holds the next ones: some wait a time in between.
    assert!(waits.iter().any(|w| (1..20_000).contains(w)));
}

#[test]
fn delays_follow_their_table_and_their_seed() {
    let table = [100, 200, 300, 400];
    let waits = |seed| -> Vec<u64> {
        // 100 ms apart, so no output waits for an earlier one.
        seen_at(&mut delayed(&table, seed), 400, 100_000)
            .iter()
            .enumerate()
            .map(|(k, s)| s - 1_000_000 - 100_000 * k as u64 - 2 * L)
            .collect()
    };
    let a = waits(5);
    for d in table {
        let n = a.iter().filter(|w| **w == d).count();
        assert!((60..=140).contains(&n), "{d}: {n} of 400");
    }
    assert_eq!(a, waits(5));
    assert_ne!(a, waits(6));
}

#[test]
fn an_empty_table_delays_nothing() {
    let run = |delay: Option<ExchangeDelay>| {
        let cfg = SimConfig::standard(7, 1_000);
        let mut v = NetVenue::new(NetConfig {
            exchange_delay: delay,
            ..NetConfig::with_latency([L; CLIENTS])
        });
        format!("{:?}", run_on(&cfg, &mut v))
    };
    let none = run(None);
    let table = |t: &[u64]| ExchangeDelay {
        table_us: t.to_vec(),
        step_us: None,
        seed: 1,
    };
    assert_eq!(none, run(Some(table(&[]))));
    assert_eq!(none, run(Some(table(&[0]))));
    assert_ne!(none, run(Some(table(&[5_000]))));
}

#[test]
fn only_requests_to_the_book_wait_for_a_commit() {
    // Logons are answered at once, however long a request takes.
    let mut v = NetVenue::new(NetConfig {
        exchange_delay: Some(ExchangeDelay {
            table_us: vec![1_000_000],
            step_us: None,
            seed: 1,
        }),
        ..NetConfig::with_latency([L; CLIENTS])
    });
    let mut last = 0;
    while let Some(t) = v.next_due() {
        drop(v.poll(t));
        last = t;
    }
    assert_eq!(last, 2 * L);
}

#[test]
fn a_series_delays_the_requests_of_one_stretch_of_time() {
    // Of every second, the first 100 ms are a stall: whatever arrives then
    // leaves when it ends.
    let series: Vec<u64> = (0..1_000)
        .map(|ms| 100_000_u64.saturating_sub(ms * 1_000))
        .collect();
    let mut v = NetVenue::new(NetConfig {
        exchange_delay: Some(ExchangeDelay {
            table_us: series,
            step_us: Some(1_000),
            seed: 9,
        }),
        ..NetConfig::with_latency([L; CLIENTS])
    });
    // One order every 10 ms for 10 s: ten stalls of about ten orders each.
    let seen = seen_at(&mut v, 1_000, 10_000);
    let waits: Vec<u64> = seen
        .iter()
        .enumerate()
        .map(|(k, s)| s - 1_000_000 - 10_000 * k as u64 - 2 * L)
        .collect();
    let delayed = waits.iter().filter(|w| **w > 0).count();
    assert!((95..=105).contains(&delayed), "{delayed}");
    let starts = waits.windows(2).filter(|w| w[0] == 0 && w[1] > 0).count();
    assert!((9..=11).contains(&starts), "{starts} stalls");
    // Within a stall each order waits 10 ms less than the one before.
    assert!(waits
        .windows(2)
        .all(|w| w[1] == 0 || w[0] == 0 || w[0] == w[1] + 10_000));
}

#[test]
fn a_series_starts_at_a_place_its_seed_gives() {
    // A series that counts up in steps of 1 us tells where a request read it.
    let first = |seed| {
        let mut v = NetVenue::new(NetConfig {
            exchange_delay: Some(ExchangeDelay {
                table_us: (0..1_000).collect(),
                step_us: Some(10_000),
                seed,
            }),
            ..NetConfig::with_latency([L; CLIENTS])
        });
        seen_at(&mut v, 1, 1_000)[0]
    };
    assert_eq!(first(1), first(1));
    let places: std::collections::BTreeSet<u64> = (0..20).map(first).collect();
    assert!(places.len() > 15, "{places:?}");
}
