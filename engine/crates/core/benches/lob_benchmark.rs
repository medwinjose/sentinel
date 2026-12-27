use criterion::{criterion_group, criterion_main, BatchSize, Criterion, Throughput};
use rand::rngs::StdRng;
use rand::{RngExt, SeedableRng};
use sentinel_core::book::OrderBook;
use sentinel_core::order::{Order, Side};

/// One book at a time, timed right after it was built. The batch sizes that
/// follow the number of iterations would build one book for a design that is
/// slow to build and several for a fast one; then all but the last have left
/// the processor's caches, which costs more than the operation itself. The
/// book is passed by reference: moving it is not part of the operation.
const ONE_BOOK: BatchSize = BatchSize::PerIteration;

fn populate_book(seed: u64, num_orders: usize) -> OrderBook {
    let mut book = OrderBook::new();
    let mut rng = StdRng::seed_from_u64(seed);

    for i in 0..num_orders {
        // Spread is between 99_900 and 100_100
        let is_bid = rng.random_bool(0.5);
        let side = if is_bid { Side::Bid } else { Side::Ask };

        let price = if is_bid {
            rng.random_range(90_000..=99_900)
        } else {
            rng.random_range(100_100..=110_000)
        };

        let placed = book.add_limit_order(Order {
            id: i as u64,
            agent_id: 0,
            side,
            price,
            quantity: rng.random_range(1..=100),
            timestamp: i as u64,
        });
        assert!(placed.is_ok(), "populating order {i} was rejected");
    }
    book
}

fn bench_lob(c: &mut Criterion) {
    let mut group = c.benchmark_group("LOB Operations");
    let num_initial_orders = 20_000;

    // Benchmark 1: Insert (resting limit order)
    group.bench_function("insert", |b| {
        b.iter_batched_ref(
            || {
                let book = populate_book(42, num_initial_orders);
                let order = Order {
                    id: 999_999,
                    agent_id: 0,
                    side: Side::Bid,
                    price: 99_900, // Top of book bid
                    quantity: 10,
                    timestamp: 999_999,
                };
                (book, order)
            },
            |(book, order)| {
                let trades = book.add_limit_order(*order);
                assert!(matches!(&trades, Ok(t) if t.is_empty()), "insert must rest");
                trades
            },
            ONE_BOOK,
        )
    });

    // Benchmark 2: Cancel (resting order)
    group.bench_function("cancel", |b| {
        b.iter_batched_ref(
            || populate_book(42, num_initial_orders),
            |book| {
                // Cancel an order near the middle of the insertion sequence
                let cancelled = book.cancel_order(10_000);
                assert!(cancelled.is_ok(), "the order to cancel must be resting");
                cancelled
            },
            ONE_BOOK,
        )
    });

    // Benchmark 3: Cross (partial fill)
    group.bench_function("cross_partial", |b| {
        b.iter_batched_ref(
            || {
                let book = populate_book(42, num_initial_orders);
                let order = Order {
                    id: 999_999,
                    agent_id: 0,
                    side: Side::Bid,
                    price: 100_100, // Crosses the best ask
                    quantity: 1,    // Partial fill (best ask typically has >1)
                    timestamp: 999_999,
                };
                (book, order)
            },
            |(book, order)| {
                let trades = book.add_limit_order(*order);
                assert!(
                    matches!(&trades, Ok(t) if t.len() == 1),
                    "partial cross must fill once"
                );
                trades
            },
            ONE_BOOK,
        )
    });

    // Benchmark 4: Cross (full fill walking the book)
    group.bench_function("cross_full", |b| {
        b.iter_batched_ref(
            || {
                let book = populate_book(42, num_initial_orders);
                let order = Order {
                    id: 999_999,
                    agent_id: 0,
                    side: Side::Bid,
                    price: 105_000, // Deep crossing price
                    quantity: 1000, // Large quantity to walk multiple levels
                    timestamp: 999_999,
                };
                (book, order)
            },
            |(book, order)| {
                let trades = book.add_limit_order(*order);
                assert!(
                    matches!(&trades, Ok(t) if t.iter().map(|x| x.quantity).sum::<u64>() == 1000),
                    "full cross must fill its whole quantity"
                );
                trades
            },
            ONE_BOOK,
        )
    });

    group.finish();
}

/// One operation of the mixed workload.
#[derive(Clone, Copy)]
enum Op {
    Place(Order),
    Cancel(u64),
}

const MID: i64 = 100_000;

/// A seeded workload replayed on a book that already holds `resting` orders:
/// 55 % orders priced 1 to 20 ticks from a fixed mid on their own side,
/// 35 % cancels of an order that is resting at that moment, and 10 % orders
/// priced 20 ticks through the mid, which trade through one or more levels
/// and rest any remainder.
/// The ops are chosen by playing them once on a scratch book, so every cancel
/// in the replay finds its order. Returns the starting orders, the ops and
/// the number of trades the replay must produce.
fn mixed_workload(seed: u64, resting: usize, ops: usize) -> (Vec<Order>, Vec<Op>, usize) {
    let mut rng = StdRng::seed_from_u64(seed);
    let mut book = OrderBook::new();
    let mut live: Vec<u64> = Vec::new();
    let mut next_id = 0u64;
    let mut new_order = |rng: &mut StdRng, aggressive: bool| {
        let side = if rng.random_bool(0.5) {
            Side::Bid
        } else {
            Side::Ask
        };
        let offset = if aggressive {
            -20
        } else {
            rng.random_range(1..=20)
        };
        let price = match side {
            Side::Bid => MID - offset,
            Side::Ask => MID + offset,
        };
        let quantity = if aggressive {
            rng.random_range(1..=50)
        } else {
            rng.random_range(1..=10)
        };
        next_id += 1;
        Order {
            id: next_id,
            agent_id: 0,
            side,
            price,
            quantity,
            timestamp: next_id,
        }
    };
    let mut start = Vec::with_capacity(resting);
    for _ in 0..resting {
        let o = new_order(&mut rng, false);
        let placed = book.add_limit_order(o);
        assert!(placed.is_ok(), "a starting order was rejected");
        live.push(o.id);
        start.push(o);
    }
    let mut list = Vec::with_capacity(ops);
    let mut trades = 0;
    while list.len() < ops {
        let roll = rng.random_range(0..100);
        if roll < 35 {
            // Pick a live order; drop ids that have since filled.
            while !live.is_empty() {
                let i = rng.random_range(0..live.len());
                let id = live.swap_remove(i);
                if book.cancel_order(id).is_ok() {
                    list.push(Op::Cancel(id));
                    break;
                }
            }
        } else {
            let o = new_order(&mut rng, roll >= 90);
            let placed = book.add_limit_order(o);
            assert!(placed.is_ok(), "a workload order was rejected");
            trades += placed.map_or(0, |t| t.len());
            if book.order(o.id).is_some() {
                live.push(o.id);
            }
            list.push(Op::Place(o));
        }
    }
    (start, list, trades)
}

fn bench_mixed_workload(c: &mut Criterion) {
    let (start, ops, expected_trades) = mixed_workload(7, 10_000, 100_000);
    let cancels = ops.iter().filter(|op| matches!(op, Op::Cancel(_))).count();
    let crossing = ops
        .iter()
        .filter(|op| matches!(op, Op::Place(o) if (o.price - MID).abs() == 20 && (o.side == Side::Bid) == (o.price > MID)))
        .count();
    eprintln!(
        "mixed workload: {} starting orders, {} ops: {} orders ({} priced through the mid), {} cancels, {} trades",
        start.len(),
        ops.len(),
        ops.len() - cancels,
        crossing,
        cancels,
        expected_trades
    );
    let mut group = c.benchmark_group("LOB throughput");
    group.throughput(Throughput::Elements(ops.len() as u64));
    group.sample_size(20);
    group.bench_function("mixed_100k_ops", |b| {
        b.iter_batched(
            || {
                let mut book = OrderBook::new();
                for o in &start {
                    let placed = book.add_limit_order(*o);
                    assert!(placed.is_ok(), "a starting order was rejected");
                }
                book
            },
            |mut book| {
                let mut trades = 0;
                for op in &ops {
                    match *op {
                        Op::Place(o) => {
                            trades += book.add_limit_order(o).map_or(0, |t| t.len());
                        }
                        Op::Cancel(id) => {
                            let cancelled = book.cancel_order(id);
                            assert!(cancelled.is_ok(), "a workload cancel missed");
                        }
                    }
                }
                assert_eq!(trades, expected_trades, "the replay traded differently");
                book
            },
            BatchSize::LargeInput,
        )
    });
    group.finish();
}

criterion_group!(benches, bench_lob, bench_mixed_workload);
criterion_main!(benches);
