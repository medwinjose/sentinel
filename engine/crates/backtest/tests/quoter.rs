//! The inventory-linear quoter with hand-computed prices. Prices are half-units of the
//! 0.5 USD grid, so one tick is one unit (200 = 100.0 USD).

use sentinel_backtest::book::LevelBook;
use sentinel_backtest::sim::{
    Action, CancelReason, OrderKind, Orders, Report, Side, Strategy, View,
};
use sentinel_backtest::strategy::{QuoteParams, Quoter};

fn params(half_spread: f64, skew: f64, beta: f64, max_lots: i64) -> QuoteParams {
    QuoteParams {
        qty: 100,
        max_lots,
        half_spread,
        skew,
        beta,
    }
}

/// A quoter with one order collector for the whole test, as in the simulator, so that order
/// ids never repeat; `book` returns only the actions sent by that call.
struct H {
    q: Quoter,
    out: Orders,
    seen: usize,
}

impl H {
    fn new(p: QuoteParams) -> H {
        H {
            q: Quoter::new(p),
            out: Orders::default(),
            seen: 0,
        }
    }

    /// Calls `on_book` with the given touch and returns the actions it sent.
    fn book(&mut self, top: (i64, i64, i64, i64)) -> Vec<Action> {
        let lb = LevelBook::default();
        let view = View {
            top,
            book: &lb,
            segment: 0,
        };
        self.q.on_book(0, &view, &mut self.out);
        let new = self.out.actions()[self.seen..].to_vec();
        self.seen = self.out.actions().len();
        new
    }

    fn report(&mut self, r: Report) {
        self.q.on_report(0, &r, &mut self.out);
        self.seen = self.out.actions().len();
    }

    fn fill(&mut self, id: u64, side: Side, qty: i64) {
        self.report(Report::Fill {
            id,
            side,
            price2: 200,
            qty,
            maker: true,
            local_ts: 0,
        });
    }
}

/// (side, price) of every placement among `actions`.
fn placed(actions: &[Action]) -> Vec<(Side, i64)> {
    actions
        .iter()
        .filter_map(|a| match *a {
            Action::Place { side, price2, .. } => Some((side, price2)),
            _ => None,
        })
        .collect()
}

fn ids(actions: &[Action], want: Side) -> Vec<u64> {
    actions
        .iter()
        .filter_map(|a| match *a {
            Action::Place { id, side, .. } if side == want => Some(id),
            _ => None,
        })
        .collect()
}

#[test]
fn flat_quotes_round_outward_from_the_mid() {
    // Mid 201, half-spread 1.5: bid ⌊199.5⌋ = 199, ask ⌈202.5⌉ = 203.
    let mut q = H::new(params(1.5, 0.0, 0.0, 10));
    let a = q.book((200, 100, 202, 100));
    assert_eq!(placed(&a), vec![(Side::Buy, 199), (Side::Sell, 203)]);
    assert!(a.iter().all(|x| match x {
        Action::Place { kind, qty, .. } =>
            *kind == OrderKind::Limit { post_only: true } && *qty == 100,
        _ => true,
    }));
}

#[test]
fn long_inventory_moves_the_bid_away_and_short_the_ask() {
    // Long 2 lots, h = 1, w = 0.75: δb = 2.5 → bid ⌊198.5⌋ = 198; δa = −0.5 → ask ⌈200.5⌉
    // = 201, kept at the best ask 202.
    let mut q = H::new(params(1.0, 0.75, 0.0, 10));
    let a = q.book((200, 100, 202, 100));
    let bid = ids(&a, Side::Buy)[0];
    q.fill(bid, Side::Buy, 100);
    q.fill(999, Side::Buy, 100);
    assert_eq!(q.q.position(), 200);
    assert_eq!(q.q.prices(200, 100, 202, 100), (198, 202));
    // Short 2 lots: δb = −0.5 → bid ⌊201.5⌋ = 201, kept at 200; δa = 2.5 → ask ⌈203.5⌉ = 204.
    let mut q = H::new(params(1.0, 0.75, 0.0, 10));
    q.fill(998, Side::Sell, 200);
    assert_eq!(q.q.prices(200, 100, 202, 100), (200, 204));
}

#[test]
fn the_weighted_mid_moves_the_fair_value() {
    // Weighted mid (200·100 + 202·300)/400 = 201.5; β = 1 gives 201.5, β = 0.5 gives 201.25.
    let one = Quoter::new(params(1.0, 0.0, 1.0, 10));
    let half = Quoter::new(params(1.0, 0.0, 0.5, 10));
    assert_eq!(one.fair(200, 300, 202, 100), 201.5);
    assert_eq!(half.fair(200, 300, 202, 100), 201.25);
    // β = 1, h = 1: bid ⌊200.5⌋ = 200, ask ⌈202.5⌉ = 203.
    assert_eq!(one.prices(200, 300, 202, 100), (200, 203));
    // A heavier ask side lowers the fair value: (200·300 + 202·100)/400 = 200.5.
    assert_eq!(one.fair(200, 100, 202, 300), 200.5);
}

#[test]
fn the_inventory_limit_counts_orders_still_in_flight() {
    // Limit 2 lots of 100. Long 100 with a live bid of 100: a new bid could take the position
    // to 300, so the requote waits until the old bid's cancel is confirmed.
    let mut q = H::new(params(1.0, 0.0, 0.0, 2));
    let a = q.book((200, 100, 202, 100));
    let first_bid = ids(&a, Side::Buy)[0];
    q.fill(999, Side::Buy, 100);
    assert_eq!(q.q.position(), 100);
    // The touch moves: the bid is cancelled but not replaced.
    let a = q.book((204, 100, 206, 100));
    assert!(a.contains(&Action::Cancel { id: first_bid }));
    assert!(ids(&a, Side::Buy).is_empty());
    // Cancel confirmed: exposure 100 + 100 = 200 ≤ 200, the bid comes back.
    q.report(Report::Cancelled {
        id: first_bid,
        reason: CancelReason::Requested,
        qty_left: 100,
    });
    let a = q.book((204, 100, 206, 100));
    assert_eq!(ids(&a, Side::Buy).len(), 1);
    // At the limit no bid at all, the ask still quoted (h = 1: ⌈201 + 1⌉ = 202).
    let mut q = H::new(params(1.0, 0.0, 0.0, 2));
    q.fill(997, Side::Buy, 200);
    let a = q.book((200, 100, 202, 100));
    assert_eq!(placed(&a), vec![(Side::Sell, 202)]);
}

#[test]
fn a_one_sided_book_cancels_both_quotes() {
    let mut q = H::new(params(1.0, 0.0, 0.0, 10));
    let a = q.book((200, 100, 202, 100));
    let placed_ids: Vec<u64> = ids(&a, Side::Buy)
        .into_iter()
        .chain(ids(&a, Side::Sell))
        .collect();
    let a = q.book((0, 0, 202, 100));
    for id in placed_ids {
        assert!(a.contains(&Action::Cancel { id }));
    }
    assert!(placed(&a).is_empty());
}

#[test]
fn an_unchanged_price_sends_nothing() {
    let mut q = H::new(params(1.0, 0.0, 0.0, 10));
    q.book((200, 100, 202, 100));
    assert!(q.book((200, 50, 202, 70)).is_empty());
}
