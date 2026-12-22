//! The feed client against any messages, and against an honest publisher
//! behind a bad channel.

use arbitrary::Arbitrary;
use sentinel_core::order::Side;
use sentinel_gateway::exchange::Exchange;
use sentinel_gateway::feed::{book_hash, FeedClient, FeedConfig, FeedMsg, FeedRequest, Publisher};
use std::collections::VecDeque;

use crate::gateway::{Num, Req};

#[derive(Arbitrary, Debug, Clone, Copy)]
pub enum Wild {
    Trade {
        seq: Num,
    },
    Level {
        seq: Num,
        side: u8,
        price: i64,
        quantity: Num,
    },
    Heartbeat {
        last: Num,
    },
    Start {
        as_of: Num,
        count: u8,
    },
    StartAny {
        as_of: Num,
        count: u32,
    },
    SnapshotLevel {
        as_of: Num,
        index: u8,
        side: u8,
        price: i64,
        quantity: Num,
    },
    SnapshotAny {
        as_of: Num,
        index: u32,
    },
    Tick {
        ms: u8,
    },
}

#[derive(Arbitrary, Debug, Clone, Copy)]
pub enum Step {
    /// A request of client `client` at the exchange.
    Apply {
        client: u8,
        req: Req,
    },
    /// The next message in flight arrives, is lost, arrives twice, or is
    /// overtaken by the one after it.
    Deliver,
    Drop,
    Twice,
    Overtaken,
    Heartbeat,
    Tick {
        ms: u8,
    },
}

#[derive(Arbitrary, Debug)]
pub enum Input {
    Any(Vec<Wild>),
    Honest {
        ring: u8,
        small_buffer: bool,
        steps: Vec<Step>,
    },
}

pub fn run(input: Input) {
    match input {
        Input::Any(msgs) => any(msgs),
        Input::Honest {
            ring,
            small_buffer,
            steps,
        } => honest(ring, small_buffer, steps),
    }
}

fn small() -> FeedConfig {
    FeedConfig {
        max_buffer: 8,
        max_snapshot_levels: 16,
        ..FeedConfig::default()
    }
}

fn any(msgs: Vec<Wild>) {
    let mut c = FeedClient::new(small());
    let mut now = 0u64;
    let _ = c.start(now);
    for w in msgs {
        let msg = match w {
            Wild::Trade { seq } => FeedMsg::Trade {
                seq: seq.get(),
                price: 1,
                quantity: 1,
                aggressor: 0,
                match_id: 1,
            },
            Wild::Level {
                seq,
                side,
                price,
                quantity,
            } => FeedMsg::Level {
                seq: seq.get(),
                side,
                price,
                quantity: quantity.get(),
            },
            Wild::Heartbeat { last } => FeedMsg::Heartbeat {
                last_seq: last.get(),
            },
            Wild::Start { as_of, count } => FeedMsg::SnapshotStart {
                as_of: as_of.get(),
                count: u32::from(count % 4),
            },
            Wild::StartAny { as_of, count } => FeedMsg::SnapshotStart {
                as_of: as_of.get(),
                count,
            },
            Wild::SnapshotLevel {
                as_of,
                index,
                side,
                price,
                quantity,
            } => FeedMsg::SnapshotLevel {
                as_of: as_of.get(),
                index: u32::from(index % 4),
                side,
                price,
                quantity: quantity.get(),
            },
            Wild::SnapshotAny { as_of, index } => FeedMsg::SnapshotLevel {
                as_of: as_of.get(),
                index,
                side: 0,
                price: 1,
                quantity: 1,
            },
            Wild::Tick { ms } => {
                now += u64::from(ms);
                let _ = c.on_tick(now);
                continue;
            }
        };
        let next = c.next_expected();
        let _ = c.on_msg(msg, now);
        assert!(c.next_expected() >= next, "went back");
        let _ = c.state_hash();
        let (messages, levels) = c.held();
        assert!(
            messages <= 9 && levels <= 16,
            "holds {messages} and {levels}"
        );
    }
}

fn honest(ring: u8, small_buffer: bool, steps: Vec<Step>) {
    let mut x = Exchange::new();
    let mut p = Publisher::new(usize::from(ring % 32) + 1);
    let mut c = FeedClient::new(if small_buffer {
        FeedConfig {
            // A client cannot follow a book with more levels than this.
            max_snapshot_levels: 10_000,
            ..small()
        }
    } else {
        FeedConfig::default()
    });
    let mut now = 0u64;
    let mut wire: VecDeque<FeedMsg> = VecDeque::new();
    let ask =
        |asks: Vec<FeedRequest>, p: &Publisher, x: &Exchange, wire: &mut VecDeque<FeedMsg>| {
            for r in asks {
                wire.extend(p.on_request(r, x.book()));
            }
        };
    let first = c.start(now);
    ask(first, &p, &x, &mut wire);
    for s in steps.into_iter().take(500) {
        let mut arrive = Vec::new();
        let mut asks = Vec::new();
        match s {
            Step::Apply { client, req } => {
                let _ = x.apply(u32::from(client % 3), req.request());
                let (trades, levels) = x.take_market_data();
                let msgs = p.publish(x.book(), &trades, &levels);
                wire.extend(msgs);
            }
            Step::Deliver => arrive.extend(wire.pop_front()),
            Step::Drop => drop(wire.pop_front()),
            Step::Twice => {
                arrive.extend(wire.front().copied());
                arrive.extend(wire.pop_front());
            }
            Step::Overtaken => {
                if wire.len() > 1 {
                    wire.swap(0, 1);
                }
            }
            Step::Heartbeat => wire.push_back(p.heartbeat()),
            Step::Tick { ms } => {
                now += u64::from(ms);
                asks.extend(c.on_tick(now));
            }
        }
        for m in arrive {
            let next = c.next_expected();
            asks.extend(c.on_msg(m, now));
            assert!(c.next_expected() >= next, "went back");
        }
        ask(asks, &p, &x, &mut wire);
    }
    // A clean channel from here: the client must catch up within ten ticks.
    for _ in 0..10 {
        wire.push_back(p.heartbeat());
        while let Some(m) = wire.pop_front() {
            let asks = c.on_msg(m, now);
            ask(asks, &p, &x, &mut wire);
        }
        now += 60;
        let asks = c.on_tick(now);
        ask(asks, &p, &x, &mut wire);
    }
    assert!(c.is_synced(), "not in step over a clean channel");
    assert_eq!(c.next_expected(), p.last_seq() + 1);
    assert_eq!(c.state_hash(), book_hash(x.book()), "another book");
    for side in [Side::Bid, Side::Ask] {
        assert_eq!(c.levels(side).len(), x.book().levels(side).len());
    }
}
