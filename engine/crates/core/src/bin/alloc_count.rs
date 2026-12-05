//! Counts heap allocations made by single order book operations on a warm
//! book, with a counting global allocator that wraps the system allocator.
//! Prints, per operation, the number of operations and the mean number of
//! allocations and allocated bytes per operation, as CSV. A deallocation is
//! not counted; a reallocation counts as one allocation of its new size.
//!
//! The book starts with 10,000 resting bids of 10 lots on 1,000 price levels
//! (98,001 to 99,000) and 10,000 asks on 1,000 levels (100,001 to 101,000).
//! Every operation is undone before the next one, so each sees the same book.

use sentinel_core::book::OrderBook;
use sentinel_core::order::{Order, Side};
use std::alloc::{GlobalAlloc, Layout, System};
use std::error::Error;
use std::sync::atomic::{AtomicU64, Ordering};

struct Counting;

static ALLOCATIONS: AtomicU64 = AtomicU64::new(0);
static BYTES: AtomicU64 = AtomicU64::new(0);

// SAFETY: every call is forwarded unchanged to the system allocator; the
// counters are only incremented.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
        // SAFETY: the caller upholds `GlobalAlloc::alloc`'s contract.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: `ptr` was allocated by `System` with this layout.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        BYTES.fetch_add(new_size as u64, Ordering::Relaxed);
        // SAFETY: the caller upholds `GlobalAlloc::realloc`'s contract.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

const ROUNDS: u64 = 10_000;

fn order(id: u64, side: Side, price: i64, quantity: u64) -> Order {
    Order {
        id,
        agent_id: 0,
        side,
        price,
        quantity,
        timestamp: 0,
    }
}

/// Allocations and bytes counted while `f` runs.
fn counted<T>(f: impl FnOnce() -> T) -> (T, u64, u64) {
    let (a0, b0) = (
        ALLOCATIONS.load(Ordering::Relaxed),
        BYTES.load(Ordering::Relaxed),
    );
    let out = f();
    let (a1, b1) = (
        ALLOCATIONS.load(Ordering::Relaxed),
        BYTES.load(Ordering::Relaxed),
    );
    (out, a1 - a0, b1 - b0)
}

#[derive(Default)]
struct Tally {
    allocations: u64,
    bytes: u64,
    n: u64,
}

impl Tally {
    fn add(&mut self, allocations: u64, bytes: u64) {
        self.allocations += allocations;
        self.bytes += bytes;
        self.n += 1;
    }

    fn row(&self, name: &str) -> String {
        let n = self.n.max(1) as f64;
        format!(
            "{name},{},{:.3},{:.1}",
            self.n,
            self.allocations as f64 / n,
            self.bytes as f64 / n
        )
    }
}

fn main() -> Result<(), Box<dyn Error>> {
    let mut book = OrderBook::new();
    for i in 0..10_000u64 {
        book.add_limit_order(order(i + 1, Side::Bid, 99_000 - (i % 1000) as i64, 10))?;
        book.add_limit_order(order(
            i + 20_001,
            Side::Ask,
            100_001 + (i % 1000) as i64,
            10,
        ))?;
    }
    let mut next_id = 1_000_000u64;
    let mut id = || {
        next_id += 1;
        next_id
    };
    let mut new_level = Tally::default();
    let mut existing = Tally::default();
    let mut cancel = Tally::default();
    let mut cancel_level = Tally::default();
    let mut cross_partial = Tally::default();
    let mut cross_level = Tally::default();

    for _ in 0..ROUNDS {
        // Insert at a price with no level (below every bid), then cancel it:
        // the cancel empties and removes the level.
        let a = id();
        let (r, n, b) = counted(|| book.add_limit_order(order(a, Side::Bid, 97_000, 10)));
        if !r?.is_empty() {
            return Err("a passive order traded".into());
        }
        new_level.add(n, b);
        let (r, n, b) = counted(|| book.cancel_order(a));
        r?;
        cancel_level.add(n, b);

        // Insert at an existing level (98,500), then cancel it: the level stays.
        let a = id();
        let (r, n, b) = counted(|| book.add_limit_order(order(a, Side::Bid, 98_500, 10)));
        if !r?.is_empty() {
            return Err("a passive order traded".into());
        }
        existing.add(n, b);
        let (r, n, b) = counted(|| book.cancel_order(a));
        r?;
        cancel.add(n, b);

        // A 1-lot ask against the best bid fills once and leaves the level;
        // restore the lot with a new 1-lot bid at the same price.
        let (r, n, b) = counted(|| book.add_limit_order(order(id(), Side::Ask, 99_000, 1)));
        if r?.len() != 1 {
            return Err("partial cross did not fill once".into());
        }
        cross_partial.add(n, b);
        book.add_limit_order(order(id(), Side::Bid, 99_000, 1))?;

        // A lone bid inside the spread, then an ask that takes it whole: one
        // trade and the level emptied.
        book.add_limit_order(order(id(), Side::Bid, 99_500, 10))?;
        let (r, n, b) = counted(|| book.add_limit_order(order(id(), Side::Ask, 99_500, 10)));
        if r?.len() != 1 {
            return Err("level-emptying cross did not fill once".into());
        }
        cross_level.add(n, b);
    }

    println!("operation,count,allocations_per_op,bytes_per_op");
    println!("{}", new_level.row("insert_new_level"));
    println!("{}", existing.row("insert_existing_level"));
    println!("{}", cancel.row("cancel"));
    println!("{}", cancel_level.row("cancel_last_in_level"));
    println!("{}", cross_partial.row("cross_partial"));
    println!("{}", cross_level.row("cross_empties_level"));
    Ok(())
}
