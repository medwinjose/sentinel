use sentinel_core::book::OrderBook;
use sentinel_core::order::{Order, Side};
use std::fs::File;
use std::io::Write;
use std::time::Instant;

fn main() {
    let mut book = OrderBook::new();
    let num_iters = 1_000_000;
    let mut insert_latencies = Vec::with_capacity(num_iters);
    let mut cross_latencies = Vec::with_capacity(num_iters);
    let mut cancel_latencies = Vec::with_capacity(num_iters);

    // Warmup
    for i in 1..=100_000 {
        let _ = book.add_limit_order(Order {
            id: i,
            agent_id: 0,
            side: Side::Bid,
            price: 100_000 - (i as i64 % 1000),
            quantity: 10,
            timestamp: 0,
        });
    }

    for i in 100_001..=(100_000 + num_iters as u64) {
        // Insert passive
        let order = Order {
            id: i,
            agent_id: 0,
            side: Side::Bid,
            price: 90_000 - (i as i64 % 1000),
            quantity: 10,
            timestamp: 0,
        };
        let start = Instant::now();
        let _ = book.add_limit_order(order);
        insert_latencies.push(start.elapsed().as_nanos() as u64);

        // Cancel
        let start = Instant::now();
        let _ = book.cancel_order(i);
        cancel_latencies.push(start.elapsed().as_nanos() as u64);

        // Re-insert passive
        let _ = book.add_limit_order(order);

        // Cross
        let aggressive = Order {
            id: i + 10_000_000,
            agent_id: 0,
            side: Side::Ask,
            price: 80_000, // aggressive
            quantity: 10,
            timestamp: 0,
        };
        let start = Instant::now();
        let _ = book.add_limit_order(aggressive);
        cross_latencies.push(start.elapsed().as_nanos() as u64);
    }

    insert_latencies.sort_unstable();
    cross_latencies.sort_unstable();
    cancel_latencies.sort_unstable();

    let p50 = insert_latencies[num_iters / 2];
    let p90 = insert_latencies[num_iters * 9 / 10];
    let p99 = insert_latencies[num_iters * 99 / 100];

    println!("Insert Latency (ns): p50={}, p90={}, p99={}", p50, p90, p99);

    let p50_c = cross_latencies[num_iters / 2];
    let p90_c = cross_latencies[num_iters * 9 / 10];
    let p99_c = cross_latencies[num_iters * 99 / 100];
    println!(
        "Cross Latency (ns): p50={}, p90={}, p99={}",
        p50_c, p90_c, p99_c
    );

    let p50_ca = cancel_latencies[num_iters / 2];
    let p90_ca = cancel_latencies[num_iters * 9 / 10];
    let p99_ca = cancel_latencies[num_iters * 99 / 100];
    println!(
        "Cancel Latency (ns): p50={}, p90={}, p99={}",
        p50_ca, p90_ca, p99_ca
    );

    let mut file = File::create("benches/results/tail_latency.csv").unwrap();
    writeln!(file, "operation,p50,p90,p99").unwrap();
    writeln!(file, "insert,{},{},{}", p50, p90, p99).unwrap();
    writeln!(file, "cross,{},{},{}", p50_c, p90_c, p99_c).unwrap();
    writeln!(file, "cancel,{},{},{}", p50_ca, p90_ca, p99_ca).unwrap();
}
