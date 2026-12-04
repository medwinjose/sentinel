//! Times single order book operations with `std::time::Instant` and prints
//! the 50th, 90th and 99th percentiles in nanoseconds as CSV, and the size of
//! the book at the end to standard error.
//!
//! The figures depend on the host, the build profile and the resolution of the
//! timer (see the `instant_granularity` binary). Run it with `--release`.

use sentinel_core::book::OrderBook;
use sentinel_core::order::{Order, Side};
use std::error::Error;
use std::time::Instant;

const WARMUP: u64 = 100_000;
const ITERATIONS: u64 = 1_000_000;
const AGGRESSIVE_ID_OFFSET: u64 = 10_000_000;

fn order(id: u64, side: Side, price: i64) -> Order {
    Order {
        id,
        agent_id: 0,
        side,
        price,
        quantity: 10,
        timestamp: 0,
    }
}

/// One CSV row: the operation and its nearest-rank percentiles.
fn row(operation: &str, mut nanos: Vec<u128>) -> String {
    nanos.sort_unstable();
    let at = |percent: usize| nanos[nanos.len() * percent / 100];
    format!(
        "{operation},{},{},{},{}",
        nanos.len(),
        at(50),
        at(90),
        at(99)
    )
}

fn main() -> Result<(), Box<dyn Error>> {
    let mut book = OrderBook::new();
    let mut insert = Vec::with_capacity(ITERATIONS as usize);
    let mut cross = Vec::with_capacity(ITERATIONS as usize);
    let mut cancel = Vec::with_capacity(ITERATIONS as usize);

    for id in 1..=WARMUP {
        book.add_limit_order(order(id, Side::Bid, 100_000 - (id % 1000) as i64))?;
    }

    for id in (WARMUP + 1)..=(WARMUP + ITERATIONS) {
        let passive = order(id, Side::Bid, 90_000 - (id % 1000) as i64);

        let start = Instant::now();
        let inserted = book.add_limit_order(passive);
        insert.push(start.elapsed().as_nanos());
        if !inserted?.is_empty() {
            return Err("a passive order traded".into());
        }

        let start = Instant::now();
        let cancelled = book.cancel_order(id);
        cancel.push(start.elapsed().as_nanos());
        cancelled?;

        // Put the order back so the book keeps its depth after the cross.
        book.add_limit_order(passive)?;

        // An ask priced through every bid fills against the best one. The
        // returned trades are dropped after the clock stops.
        let aggressive = order(id + AGGRESSIVE_ID_OFFSET, Side::Ask, 80_000);
        let start = Instant::now();
        let crossed = book.add_limit_order(aggressive);
        cross.push(start.elapsed().as_nanos());
        if crossed?.len() != 1 {
            return Err("an aggressive order did not fill exactly once".into());
        }
    }

    let bids = book.levels(Side::Bid);
    eprintln!(
        "book at the end: {} resting bids on {} levels, {} asks",
        bids.iter().map(|(_, q)| q.len()).sum::<usize>(),
        bids.len(),
        book.levels(Side::Ask).len()
    );
    println!("operation,samples,p50_ns,p90_ns,p99_ns");
    println!("{}", row("insert", insert));
    println!("{}", row("cross", cross));
    println!("{}", row("cancel", cancel));
    Ok(())
}
