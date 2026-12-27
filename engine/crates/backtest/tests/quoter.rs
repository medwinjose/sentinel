//! The inventory-linear quoter with hand-computed prices. Prices are half-units of the
//! 0.5 USD grid, so one tick is one unit (200 = 100.0 USD).

use sentinel_agents::costly_evidence::{LossWidthSetup, SpreadTableSetup};
use sentinel_backtest::book::LevelBook;
use sentinel_backtest::sim::{
    Action, CancelReason, OrderKind, Orders, Report, Side, Strategy, View,
};
use sentinel_backtest::strategy::{LearningSetup, QuoteParams, Quoter};
use sentinel_backtest::tardis::{TakerSide, TradeRow};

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
        self.book_at(0, top)
    }

    fn book_at(&mut self, ms: i64, top: (i64, i64, i64, i64)) -> Vec<Action> {
        let lb = LevelBook::default();
        let view = View {
            top,
            book: &lb,
            segment: 0,
        };
        self.q.on_book(ms * 1_000, &view, &mut self.out);
        let new = self.out.actions()[self.seen..].to_vec();
        self.seen = self.out.actions().len();
        new
    }

    fn report(&mut self, r: Report) {
        self.q.on_report(0, &r, &mut self.out);
        self.seen = self.out.actions().len();
    }

    fn trade(&mut self, ms: i64, side: TakerSide, price2: i64) {
        let row = TradeRow {
            local_ts: ms * 1_000,
            ts: ms * 1_000,
            id: 0,
            side,
            price2: Some(price2),
            price_e2: price2 * 50,
            amount: 100,
        };
        self.q.on_trade(ms * 1_000, &row, &mut self.out);
    }

    fn fill(&mut self, id: u64, side: Side, qty: i64) {
        self.fill_at(id, side, 200, qty);
    }

    fn fill_at(&mut self, id: u64, side: Side, price2: i64, qty: i64) {
        self.report(Report::Fill {
            id,
            side,
            price2,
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

const TOUCH: (i64, i64, i64, i64) = (200, 100, 202, 100);

fn learning(p: QuoteParams, setup: LearningSetup) -> H {
    let mut h = H::new(p);
    h.q = Quoter::new(p).learning(setup);
    h
}

/// Judged after five refreshes, half a second.
fn widening(max_open: usize) -> LearningSetup {
    LearningSetup {
        width: Some(LossWidthSetup {
            step: 0.5,
            target: 0.0,
            fade: 0.0,
            max_open,
            widest: 100.0,
            horizon: 5,
        }),
        table: None,
    }
}

/// The bid is filled at 199 between refreshes 0 and 1. It is judged at refresh
/// 6, at 0.7 s, when the mid is 181: 18 ticks lost, so the bid stands 9 further.
#[test]
fn a_side_that_lost_stands_further_away() {
    let mut q = learning(params(1.5, 0.0, 0.0, 10), widening(1));
    q.book_at(0, TOUCH);
    let a = q.book_at(100, TOUCH);
    assert!(a.is_empty());
    q.fill_at(1, Side::Buy, 199, 100);
    // No second bid while the first fill is not judged.
    assert!(q.book_at(160, TOUCH).is_empty());
    let a = q.book_at(600, (180, 100, 182, 100));
    assert_eq!(placed(&a), vec![(Side::Sell, 183)]);
    let a = q.book_at(700, (180, 100, 182, 100));
    assert_eq!(placed(&a), vec![(Side::Buy, 170)]);
}

/// The same for the ask: sold at 203, judged when the mid is 221.
#[test]
fn an_ask_that_lost_stands_further_away() {
    let mut q = learning(params(1.5, 0.0, 0.0, 10), widening(1));
    let a = q.book_at(0, TOUCH);
    q.book_at(100, TOUCH);
    q.fill_at(ids(&a, Side::Sell)[0], Side::Sell, 203, 100);
    let a = q.book_at(600, (220, 100, 222, 100));
    assert_eq!(placed(&a), vec![(Side::Buy, 219)]);
    let a = q.book_at(700, (220, 100, 222, 100));
    assert_eq!(placed(&a), vec![(Side::Sell, 232)]);
}

/// Two parts of one order are one fill: a side with room for two goes on.
#[test]
fn an_order_filled_in_parts_counts_once() {
    let mut q = learning(params(1.5, 0.0, 0.0, 10), widening(2));
    q.book_at(0, TOUCH);
    q.fill_at(1, Side::Buy, 199, 40);
    q.fill_at(1, Side::Buy, 199, 60);
    let a = q.book_at(10, TOUCH);
    assert_eq!(placed(&a), vec![(Side::Buy, 199)]);
    // Its fill is the second one open.
    q.fill_at(ids(&a, Side::Buy)[0], Side::Buy, 199, 100);
    assert!(q.book_at(20, TOUCH).is_empty());
}

/// An order buys up to 5 ticks from the mid through two prices, another sells
/// 2 away; the price stays. A quote 5 away would have earned 5, one 2 away
/// twice 2.
#[test]
fn the_half_spread_is_the_one_that_would_have_paid_most() {
    let table = Some(SpreadTableSetup {
        memory: 1e9,
        least: 1.0,
        horizon: 5,
    });
    let mut q = learning(
        params(99.0, 0.0, 0.0, 10),
        LearningSetup { width: None, table },
    );
    // One tick until it has seen something.
    let a = q.book_at(0, TOUCH);
    assert_eq!(placed(&a), vec![(Side::Buy, 200), (Side::Sell, 202)]);
    q.book_at(100, TOUCH);
    q.trade(150, TakerSide::Buy, 203);
    q.trade(150, TakerSide::Buy, 206);
    q.trade(150, TakerSide::Sell, 199);
    assert!(q.book_at(699, TOUCH).is_empty());
    let a = q.book_at(700, TOUCH);
    assert_eq!(placed(&a), vec![(Side::Buy, 196), (Side::Sell, 206)]);
}
