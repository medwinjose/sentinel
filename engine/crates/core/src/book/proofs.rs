//! Bounded proofs of the order book's invariants with the Kani model checker.
//! Compiled only by `cargo kani`; see docs/formal-verification.md.
//!
//! They cover the slab (each level's queue) and matching within one price
//! level. The price levels (`BTreeMap`) and the id index (`HashMap`) are
//! standard library maps that the model checker cannot explore at these
//! bounds; the differential test and the replay of the TLA+ specification's
//! behaviours cover the book as a whole.

use super::*;
use crate::order::{Order, Side};

fn any_order(id: u64) -> Order {
    let price: i64 = kani::any();
    let quantity: u64 = kani::any();
    let bid: bool = kani::any();
    let agent: u32 = kani::any();
    kani::assume((1..=3).contains(&price));
    kani::assume((1..=3).contains(&quantity));
    kani::assume(agent < 2);
    Order {
        id,
        agent_id: agent,
        side: if bid { Side::Bid } else { Side::Ask },
        price,
        quantity,
        timestamp: id,
    }
}

/// Ids of `level`'s queue walked forward, and checks that every backward
/// link mirrors a forward one.
fn walk(slab: &Slab, level: &Level) -> Vec<u64> {
    let mut ids = Vec::new();
    let mut prev = NIL;
    let mut slot = level.head;
    let mut steps = 0;
    while slot != NIL {
        assert!(steps < 4, "a cycle in the level's queue");
        assert_eq!(slab.nodes[slot].prev, prev);
        ids.push(slab.nodes[slot].order.id);
        prev = slot;
        slot = slab.nodes[slot].next;
        steps += 1;
    }
    assert_eq!(level.tail, prev);
    ids
}

/// 1. Any sequence of three pushes and removes keeps one level's queue a
///    well-formed doubly linked list in arrival order, and reuses slots.
#[kani::proof]
#[kani::unwind(5)]
fn slab_queue_stays_well_formed() {
    let mut slab = Slab::default();
    let mut level = Level::EMPTY;
    let mut model: Vec<(u64, usize)> = Vec::new(); // (id, slot) in arrival order
    for id in 1..=3u64 {
        let push: bool = kani::any();
        if push || model.is_empty() {
            let slot = slab.push_back(&mut level, any_order(id));
            model.push((id, slot));
        } else {
            let k: usize = kani::any();
            kani::assume(k < model.len());
            let (_, slot) = model.remove(k);
            slab.remove(&mut level, slot);
        }
        // Element by element: comparing two Vecs at once needs a memcmp
        // loop longer than the unwind bound.
        let ids = walk(&slab, &level);
        assert_eq!(ids.len(), model.len());
        for k in 0..ids.len() {
            assert_eq!(ids[k], model[k].0);
        }
        assert_eq!(level.is_empty(), model.is_empty());
    }
    assert!(slab.nodes.len() <= 3);
}

/// 2. A slot freed by remove is the next one push_back uses.
#[kani::proof]
#[kani::unwind(4)]
fn slab_reuses_the_freed_slot() {
    let mut slab = Slab::default();
    let mut level = Level::EMPTY;
    let a = slab.push_back(&mut level, any_order(1));
    let b = slab.push_back(&mut level, any_order(2));
    let which: bool = kani::any();
    let freed = if which { a } else { b };
    slab.remove(&mut level, freed);
    let c = slab.push_back(&mut level, any_order(3));
    assert_eq!(c, freed);
    assert_eq!(slab.nodes.len(), 2);
}

/// Matching within one price level: an incoming order of any quantity
/// against a queue of three resting orders of any quantities and owners.
/// It fills them in arrival order at the level's price, trades exactly
/// min(incoming, resting) lots, removes exactly the orders it fills
/// completely, leaves a partly filled order at the head with the rest of its
/// quantity, and keeps the queue well formed.
#[kani::proof]
#[kani::unwind(5)]
fn level_fills_in_priority_and_conserves_quantity() {
    const PRICE: i64 = 2;
    let mut slab = Slab::default();
    let mut level = Level::EMPTY;
    let mut resting = [0u64; 3];
    for (k, q) in resting.iter_mut().enumerate() {
        let mut o = any_order(k as u64 + 1);
        o.side = Side::Ask;
        o.price = PRICE;
        *q = o.quantity;
        slab.push_back(&mut level, o);
    }
    let owners = [
        slab.nodes[0].order.agent_id,
        slab.nodes[1].order.agent_id,
        slab.nodes[2].order.agent_id,
    ];
    let incoming: u64 = kani::any();
    kani::assume((1..=9).contains(&incoming));
    let mut order = any_order(9);
    order.side = Side::Bid;
    order.price = PRICE;
    order.quantity = incoming;

    let mut filled = [0u64; 3];
    let mut n_filled = 0;
    let mut trades = Vec::with_capacity(3);
    fill_level(
        &mut slab,
        |id| {
            filled[n_filled] = id;
            n_filled += 1;
        },
        &mut level,
        PRICE,
        &mut order,
        &mut trades,
    );

    let total = resting[0] + resting[1] + resting[2];
    let expected = if incoming < total { incoming } else { total };
    let mut traded = 0;
    let mut left = incoming;
    for (k, t) in trades.iter().enumerate() {
        // Arrival order, at the level's price, attributed to both owners.
        assert_eq!(t.maker_order_id, k as u64 + 1);
        assert_eq!(t.price, PRICE);
        assert_eq!(t.maker_agent_id, owners[k]);
        assert_eq!(t.taker_order_id, 9);
        assert_eq!(t.taker_agent_id, order.agent_id);
        assert_eq!(t.taker_side, Side::Bid);
        // Each fill is as large as both sides allow.
        let want = if left < resting[k] { left } else { resting[k] };
        assert_eq!(t.quantity, want);
        assert!(t.quantity >= 1);
        left -= t.quantity;
        traded += t.quantity;
    }
    assert_eq!(traded, expected);
    assert_eq!(order.quantity, incoming - expected);

    // Exactly the completely filled orders were removed, in order, and the
    // rest of the queue is intact, a partly filled order first.
    let mut k = 0;
    let mut used = 0;
    while k < 3 && used + resting[k] <= expected {
        used += resting[k];
        k += 1;
    }
    assert_eq!(n_filled, k);
    for (j, &id) in filled.iter().take(n_filled).enumerate() {
        assert_eq!(id, j as u64 + 1);
    }
    let ids = walk(&slab, &level);
    assert_eq!(ids.len(), 3 - k);
    for (j, &id) in ids.iter().enumerate() {
        assert_eq!(id, (k + j) as u64 + 1);
    }
    if k < 3 {
        let head = slab.nodes[level.head].order;
        assert_eq!(head.quantity, resting[k] - (expected - used));
    }
}
