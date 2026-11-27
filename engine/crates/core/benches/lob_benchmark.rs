use criterion::{criterion_group, criterion_main, BatchSize, Criterion};
use rand::rngs::StdRng;
use rand::{RngExt, SeedableRng};
use sentinel_core::book::OrderBook;
use sentinel_core::order::{Order, Side};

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
        b.iter_batched(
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
            |(mut book, order)| {
                let trades = book.add_limit_order(order);
                assert!(matches!(&trades, Ok(t) if t.is_empty()), "insert must rest");
                (book, trades)
            },
            BatchSize::SmallInput,
        )
    });

    // Benchmark 2: Cancel (resting order)
    group.bench_function("cancel", |b| {
        b.iter_batched(
            || populate_book(42, num_initial_orders),
            |mut book| {
                // Cancel an order near the middle of the insertion sequence
                let cancelled = book.cancel_order(10_000);
                assert!(cancelled.is_ok(), "the order to cancel must be resting");
                (book, cancelled)
            },
            BatchSize::SmallInput,
        )
    });

    // Benchmark 3: Cross (partial fill)
    group.bench_function("cross_partial", |b| {
        b.iter_batched(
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
            |(mut book, order)| {
                let trades = book.add_limit_order(order);
                assert!(
                    matches!(&trades, Ok(t) if t.len() == 1),
                    "partial cross must fill once"
                );
                (book, trades)
            },
            BatchSize::SmallInput,
        )
    });

    // Benchmark 4: Cross (full fill walking the book)
    group.bench_function("cross_full", |b| {
        b.iter_batched(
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
            |(mut book, order)| {
                let trades = book.add_limit_order(order);
                assert!(
                    matches!(&trades, Ok(t) if t.iter().map(|x| x.quantity).sum::<u64>() == 1000),
                    "full cross must fill its whole quantity"
                );
                (book, trades)
            },
            BatchSize::SmallInput,
        )
    });

    group.finish();
}

criterion_group!(benches, bench_lob);
criterion_main!(benches);
