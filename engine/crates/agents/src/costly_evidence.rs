//! What a market maker can learn from trades, which cost those who make them,
//! instead of from displayed orders, which cost nothing.
//!
//! Three parts, each usable without the others:
//!
//! * [`LossWidth`] widens a quote by the market maker's own losses;
//! * [`DepthLean`] trusts displayed depth only as far as the price then moved
//!   the way it pointed;
//! * [`SpreadTable`] sets the half-spread by what quotes at each distance would
//!   have earned from the trades it saw.
//!
//! Time is counted in the market maker's refreshes, prices in ticks.
//!
//! # The bound on losses
//!
//! A fill of one lot at price p is judged H refreshes after the refresh that
//! follows it: its loss l is p − m for a bid and m − p for an ask, with m the
//! price level then. Each side has a width W ≥ 0, which moves its quote away
//! from the level:
//!
//! ```text
//! judged fill:   W ← max(0, W + η (l − τ))
//! every refresh: W ← max(0, W − φ)
//! ```
//!
//! Whatever the prices do, the losses of N judged fills of a side over R
//! refreshes add up to at most
//!
//! ```text
//! τ N + (W now − W at the start + φ R) / η
//! ```
//!
//! because cutting W off at 0 only raises it. W itself is bounded if the level
//! cannot move by more than B ticks within H + 1 refreshes. Let a quote stand
//! at most C ticks on the wrong side of the level before it is widened, and
//! W* = max(0, C + B − τ). A quote made at width W loses at most C + B − W, so
//! one made at W ≥ W* never raises the width, and any other raises it by at
//! most η W*. At most K fills of a side are open at any time (the side is not
//! quoted otherwise), so W never exceeds W* (1 + η K).
//!
//! A side whose width is above a limit is not quoted either, which changes
//! nothing above. Without it the market maker could break the condition on B
//! itself: where nobody else is left in the book its own far quote is the best
//! price, the next trade moves the level there, and the loss widens it again.
//!
//! The update is the one of online risk control (Gibbs and Candès 2021;
//! Feldman et al. 2022), here with a loss that is known only later.

use sentinel_core::order::Side;
use std::collections::VecDeque;

fn slot(side: Side) -> usize {
    match side {
        Side::Bid => 0,
        Side::Ask => 1,
    }
}

/// +1 for a bid, −1 for an ask: what the holder of its fill gains per tick the
/// price rises.
fn sign(side: Side) -> f64 {
    match side {
        Side::Bid => 1.0,
        Side::Ask => -1.0,
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LossWidthSetup {
    /// η: ticks of width per tick of loss.
    pub step: f64,
    /// τ: the loss per fill that is put up with, in ticks.
    pub target: f64,
    /// φ: ticks by which the width falls at every refresh.
    pub fade: f64,
    /// K: most fills of a side not yet judged, its resting quote counted.
    pub max_open: usize,
    /// Width above which the side is not quoted.
    pub widest: f64,
    /// H: refreshes after which a fill is judged.
    pub horizon: u64,
}

/// What [`LossWidth`] saw on one side.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SideLosses {
    pub judged: u64,
    /// Sum of the losses of the judged fills, in ticks.
    pub loss: f64,
    pub width: f64,
    pub largest_width: f64,
}

#[derive(Clone, Copy, Debug)]
struct OpenFill {
    judged_at: u64,
    price: f64,
}

/// Widens each side by the losses of its own fills. See the module's text for
/// the bound it keeps.
#[derive(Clone, Debug)]
pub struct LossWidth {
    setup: LossWidthSetup,
    open: [VecDeque<OpenFill>; 2],
    sides: [SideLosses; 2],
    levels: VecDeque<f64>,
    largest_move: f64,
}

impl LossWidth {
    pub fn new(setup: LossWidthSetup) -> Self {
        Self {
            setup,
            open: [VecDeque::new(), VecDeque::new()],
            sides: [SideLosses::default(); 2],
            levels: VecDeque::new(),
            largest_move: 0.0,
        }
    }

    /// A fill of one lot of its quote on `side`, before refresh `next`.
    pub fn on_fill(&mut self, side: Side, price: i64, next: u64) {
        self.open[slot(side)].push_back(OpenFill {
            judged_at: next + self.setup.horizon,
            price: price as f64,
        });
    }

    /// Refresh number `now`, with the price level as it is.
    pub fn refresh(&mut self, now: u64, level: f64) {
        self.levels.push_back(level);
        if self.levels.len() as u64 > self.setup.horizon + 1 {
            let before = self.levels.pop_front().unwrap_or(level);
            self.largest_move = self.largest_move.max((level - before).abs());
        }
        for side in [Side::Bid, Side::Ask] {
            let s = &mut self.sides[slot(side)];
            s.width = (s.width - self.setup.fade).max(0.0);
            let open = &mut self.open[slot(side)];
            while let Some(f) = open.front().copied().filter(|f| f.judged_at <= now) {
                open.pop_front();
                let loss = sign(side) * (f.price - level);
                s.judged += 1;
                s.loss += loss;
                s.width = (s.width + self.setup.step * (loss - self.setup.target)).max(0.0);
                s.largest_width = s.largest_width.max(s.width);
            }
        }
    }

    /// Ticks by which the quote on `side` stands further from the level.
    pub fn width(&self, side: Side) -> f64 {
        self.sides[slot(side)].width
    }

    /// Whether `side` may be quoted: not with K fills open, nor above the
    /// widest width.
    pub fn may_quote(&self, side: Side) -> bool {
        self.open[slot(side)].len() < self.setup.max_open
            && self.sides[slot(side)].width <= self.setup.widest
    }

    pub fn side(&self, side: Side) -> SideLosses {
        self.sides[slot(side)]
    }

    /// Largest move of the level over H + 1 refreshes so far: the least B for
    /// which the bound of the module's text applies.
    pub fn largest_move(&self) -> f64 {
        self.largest_move
    }

    pub fn setup(&self) -> LossWidthSetup {
        self.setup
    }

    /// The most the judged fills of a side can have lost in `refreshes`
    /// refreshes, by the first inequality of the module's text.
    pub fn allowed(&self, side: Side, refreshes: u64) -> f64 {
        let (x, s) = (self.setup, self.sides[slot(side)]);
        x.target * s.judged as f64 + (s.width + x.fade * refreshes as f64) / x.step
    }
}

/// Ticks behind each best price, 0 … `LEAN_TICKS`, whose depth [`DepthLean`] reads.
pub const LEAN_TICKS: usize = 5;
const FEATURES: usize = LEAN_TICKS + 1;

/// Quantity at each distance behind a side's best price.
pub type Depth = [u64; FEATURES];

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DepthLeanSetup {
    /// Refreshes after which the weight of an observation has fallen to 1/e.
    pub memory: f64,
    /// Weight that holds every coefficient at 0 until enough was seen.
    pub prior: f64,
    /// Largest lean, in ticks.
    pub limit: f64,
    /// Refreshes over which the price move is measured.
    pub horizon: u64,
}

/// Leans the fair value by displayed depth as far as depth foretold the price:
/// a linear regression, forgetting the past, of the change of the price level
/// over the horizon on ln(1 + bid lots) − ln(1 + ask lots) at each distance.
#[derive(Clone, Debug)]
pub struct DepthLean {
    setup: DepthLeanSetup,
    keep: f64,
    waiting: VecDeque<(u64, [f64; FEATURES], f64)>,
    xx: [[f64; FEATURES]; FEATURES],
    xy: [f64; FEATURES],
    weights: [f64; FEATURES],
}

impl DepthLean {
    pub fn new(setup: DepthLeanSetup) -> Self {
        Self {
            setup,
            keep: 1.0 - 1.0 / setup.memory.max(1.0),
            waiting: VecDeque::new(),
            xx: [[0.0; FEATURES]; FEATURES],
            xy: [0.0; FEATURES],
            weights: [0.0; FEATURES],
        }
    }

    /// Ticks per unit of each feature.
    pub fn weights(&self) -> [f64; FEATURES] {
        self.weights
    }

    /// The lean at refresh `now`, in ticks, for the depth displayed by others.
    pub fn refresh(&mut self, now: u64, level: f64, bids: Depth, asks: Depth) -> f64 {
        for (row, y) in self.xx.iter_mut().zip(self.xy.iter_mut()) {
            row.iter_mut().for_each(|v| *v *= self.keep);
            *y *= self.keep;
        }
        let mut learned = false;
        while let Some((_, x, then)) = self.waiting.front().copied().filter(|w| w.0 <= now) {
            self.waiting.pop_front();
            for (i, row) in self.xx.iter_mut().enumerate() {
                for (v, xj) in row.iter_mut().zip(x) {
                    *v += x[i] * xj;
                }
                self.xy[i] += x[i] * (level - then);
            }
            learned = true;
        }
        if learned {
            self.weights = ridge(&self.xx, &self.xy, self.setup.prior);
        }
        let x: [f64; FEATURES] =
            std::array::from_fn(|d| (bids[d] as f64).ln_1p() - (asks[d] as f64).ln_1p());
        self.waiting.push_back((now + self.setup.horizon, x, level));
        let lean: f64 = x.iter().zip(self.weights).map(|(a, b)| a * b).sum();
        lean.clamp(-self.setup.limit, self.setup.limit)
    }
}

/// Solves (a + prior I) w = b, a symmetric and positive semi-definite, by
/// elimination; the prior keeps every pivot above 0.
fn ridge(a: &[[f64; FEATURES]; FEATURES], b: &[f64; FEATURES], prior: f64) -> [f64; FEATURES] {
    let mut m = *a;
    let mut w = *b;
    for (i, row) in m.iter_mut().enumerate() {
        row[i] += prior;
    }
    for i in 0..FEATURES {
        let pivot = m[i];
        for j in i + 1..FEATURES {
            let f = m[j][i] / pivot[i];
            for (v, p) in m[j].iter_mut().zip(pivot).skip(i) {
                *v -= f * p;
            }
            w[j] -= f * w[i];
        }
    }
    for i in (0..FEATURES).rev() {
        let above: f64 = (i + 1..FEATURES).map(|j| m[i][j] * w[j]).sum();
        w[i] = (w[i] - above) / m[i][i];
    }
    w
}

/// Largest half-spread [`SpreadTable`] considers, in ticks.
pub const TABLE_TICKS: usize = 12;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SpreadTableSetup {
    /// Refreshes after which the weight of an order has fallen to 1/e.
    pub memory: f64,
    /// Weight of orders below which the half-spread stays at 1 tick.
    pub least: f64,
    /// Refreshes over which the price move after a trade is measured.
    pub horizon: u64,
}

/// Sets the half-spread by what every distance would have earned: an incoming
/// order that traded as far as d ticks from the level would have filled a
/// quote at any distance j ≤ d, which then made j less the move of the level
/// in the order's direction.
#[derive(Clone, Debug)]
pub struct SpreadTable {
    setup: SpreadTableSetup,
    keep: f64,
    waiting: VecDeque<(u64, usize, f64, f64)>,
    /// By distance reached: weight of the orders, and their moves' sum.
    orders: [f64; TABLE_TICKS],
    moves: [f64; TABLE_TICKS],
    half_spread: usize,
}

impl SpreadTable {
    pub fn new(setup: SpreadTableSetup) -> Self {
        Self {
            setup,
            keep: 1.0 - 1.0 / setup.memory.max(1.0),
            waiting: VecDeque::new(),
            orders: [0.0; TABLE_TICKS],
            moves: [0.0; TABLE_TICKS],
            half_spread: 1,
        }
    }

    /// An incoming order traded up to `price`, before refresh `next`; `level`
    /// is the price level before it. A buy trades above it, a sell below; one
    /// that did not get past the level would have filled no quote.
    pub fn on_order(&mut self, buy: bool, price: f64, level: f64, next: u64) {
        let direction = if buy { 1.0 } else { -1.0 };
        let distance = (direction * (price - level)).floor();
        if distance >= 1.0 {
            let d = (distance as usize).min(TABLE_TICKS);
            self.waiting
                .push_back((next + self.setup.horizon, d, direction, level));
        }
    }

    /// The half-spread in ticks from refresh `now` on.
    pub fn refresh(&mut self, now: u64, level: f64) -> usize {
        for v in self.orders.iter_mut().chain(self.moves.iter_mut()) {
            *v *= self.keep;
        }
        while let Some((_, d, direction, then)) =
            self.waiting.front().copied().filter(|w| w.0 <= now)
        {
            self.waiting.pop_front();
            self.orders[d - 1] += 1.0;
            self.moves[d - 1] += direction * (level - then);
        }
        self.half_spread = self.best();
        self.half_spread
    }

    /// The distance that would have earned most; the nearest one of equals.
    fn best(&self) -> usize {
        if self.orders.iter().sum::<f64>() < self.setup.least {
            return 1;
        }
        let (mut n, mut moved) = (0.0, 0.0);
        let mut best = (TABLE_TICKS, f64::NEG_INFINITY);
        for j in (1..=TABLE_TICKS).rev() {
            n += self.orders[j - 1];
            moved += self.moves[j - 1];
            let earned = j as f64 * n - moved;
            if earned >= best.1 {
                best = (j, earned);
            }
        }
        best.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    const WIDTH: LossWidthSetup = LossWidthSetup {
        step: 0.5,
        target: 0.0,
        fade: 0.25,
        max_open: 2,
        widest: 100.0,
        horizon: 3,
    };

    /// A bid filled at 100 before refresh 1 is judged at refresh 4, at 96: it
    /// lost 4, so its side widens by 2 and then falls by 0.25 a refresh. The
    /// other side does not move.
    #[test]
    fn a_loss_widens_its_own_side_when_it_is_judged() {
        let mut w = LossWidth::new(WIDTH);
        w.on_fill(Side::Bid, 100, 1);
        for now in 1..4 {
            w.refresh(now, 90.0);
            assert_eq!(w.width(Side::Bid), 0.0, "not judged before refresh 4");
        }
        w.refresh(4, 96.0);
        assert_eq!(w.width(Side::Bid), 2.0);
        assert_eq!(w.width(Side::Ask), 0.0);
        w.refresh(5, 96.0);
        assert_eq!(w.width(Side::Bid), 1.75);
        let s = w.side(Side::Bid);
        assert_eq!((s.judged, s.loss, s.largest_width), (1, 4.0, 2.0));
        assert_eq!(w.largest_move(), 6.0, "90 at refresh 1, 96 at 5");
        // A fill that lost nothing: the largest width stays the first one.
        w.on_fill(Side::Bid, 96, 6);
        w.refresh(9, 96.0);
        let s = w.side(Side::Bid);
        assert_eq!((s.judged, s.width, s.largest_width), (2, 1.5, 2.0));
    }

    /// An ask loses when the price rises; a gain narrows, never below 0; the
    /// target is put up with.
    #[test]
    fn gains_and_the_target_narrow_it() {
        let mut w = LossWidth::new(LossWidthSetup {
            target: 1.0,
            fade: 0.0,
            ..WIDTH
        });
        w.on_fill(Side::Ask, 100, 0);
        w.refresh(3, 107.0);
        assert_eq!(w.width(Side::Ask), 3.0, "0.5 x (7 - 1)");
        w.on_fill(Side::Ask, 105, 4);
        w.refresh(7, 104.0);
        assert_eq!(w.width(Side::Ask), 2.0, "a gain of 1 and the target of 1");
        w.on_fill(Side::Ask, 200, 8);
        w.refresh(11, 104.0);
        assert_eq!(w.width(Side::Ask), 0.0);
    }

    #[test]
    fn a_side_with_too_many_open_fills_is_not_quoted() {
        let mut w = LossWidth::new(WIDTH);
        assert!(w.may_quote(Side::Bid));
        w.on_fill(Side::Bid, 100, 1);
        assert!(w.may_quote(Side::Bid));
        w.on_fill(Side::Bid, 100, 1);
        assert!(!w.may_quote(Side::Bid));
        assert!(w.may_quote(Side::Ask));
        w.refresh(4, 100.0);
        assert!(w.may_quote(Side::Bid));
    }

    /// Above the widest width the side is not quoted; the width is kept and
    /// fades until it is again.
    #[test]
    fn a_side_that_would_stand_too_far_is_not_quoted() {
        let mut w = LossWidth::new(LossWidthSetup {
            widest: 9.8,
            ..WIDTH
        });
        w.on_fill(Side::Bid, 100, 1);
        w.refresh(4, 80.0);
        assert_eq!(w.width(Side::Bid), 10.0);
        assert!(!w.may_quote(Side::Bid) && w.may_quote(Side::Ask));
        w.refresh(5, 80.0);
        assert_eq!(w.width(Side::Bid), 9.75);
        assert!(w.may_quote(Side::Bid));
    }

    /// What a side quotes at worst: C ticks on the wrong side of the level,
    /// less the width, rounded to whole ticks.
    fn worst_quote(side: Side, level: f64, wrong: f64, width: f64) -> i64 {
        (level + sign(side) * (wrong - width)).round() as i64
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 2_000, ..ProptestConfig::default() })]

        /// Both inequalities of the module's text against any prices, moves up
        /// to B within the time to judgement, and an adversary who fills
        /// whenever told to; quotes stand up to C on the wrong side.
        #[test]
        fn losses_stay_within_the_bound(
            step in 0.05f64..2.0, target in 0.0f64..2.0, fade in 0.0f64..0.5,
            max_open in 1usize..6,
            widest in 0.0f64..200.0, horizon in 0u64..8, wrong in 0.0f64..5.0,
            most in 0.0f64..30.0,
            script in prop::collection::vec((0.0f64..1.0, any::<bool>(), any::<bool>()), 1..400),
            jumpy in any::<bool>(),
        ) {
            let setup = LossWidthSetup { step, target, fade, max_open, widest, horizon };
            let mut w = LossWidth::new(setup);
            // Rounding moves a quote by half a tick at most.
            let worst = wrong + 0.5 + most;
            let limit = (worst - target).max(0.0) * (1.0 + step * max_open as f64);
            for (now, &(u, hit_bid, hit_ask)) in (0u64..).zip(&script) {
                // Any level in a band as wide as B moves by at most B.
                let u = if jumpy { u.round() } else { u };
                let level = 1_000.0 + u * most;
                w.refresh(now, level);
                for (side, hit) in [(Side::Bid, hit_bid), (Side::Ask, hit_ask)] {
                    let s = w.side(side);
                    prop_assert!(s.width >= 0.0);
                    prop_assert!(s.width <= limit + 1e-9, "width {} over {limit}", s.width);
                    prop_assert!(s.loss <= w.allowed(side, now + 1) + 1e-6);
                    let bound = target * s.judged as f64
                        + (limit + fade * (now + 1) as f64) / step;
                    prop_assert!(s.loss <= bound + 1e-6);
                    prop_assert!(w.open[slot(side)].len() <= max_open);
                    if hit && w.may_quote(side) {
                        w.on_fill(side, worst_quote(side, level, wrong, s.width), now + 1);
                    }
                }
                prop_assert!(w.largest_move() <= most + 1e-9);
            }
        }
    }

    /// The width's limit is not idle: an adversary who fills K quotes at width
    /// 0 and then moves the price by B takes it to eta K W*.
    #[test]
    fn the_limit_of_the_width_is_nearly_reached() {
        let setup = LossWidthSetup {
            step: 0.5,
            target: 0.0,
            fade: 0.0,
            max_open: 4,
            widest: 100.0,
            horizon: 9,
        };
        let mut w = LossWidth::new(setup);
        for now in 0..4 {
            w.refresh(now, 1_000.0);
            assert!(w.may_quote(Side::Bid));
            w.on_fill(Side::Bid, 1_000, now + 1);
        }
        for now in 4..14 {
            w.refresh(now, 980.0);
        }
        let worst = 20.0;
        assert_eq!(w.width(Side::Bid), 0.5 * 4.0 * worst);
        assert!(w.width(Side::Bid) <= worst * (1.0 + 0.5 * 4.0));
    }

    fn lean() -> DepthLean {
        DepthLean::new(DepthLeanSetup {
            memory: 500.0,
            prior: 1.0,
            limit: 4.0,
            horizon: 2,
        })
    }

    fn at(d: usize, lots: u64) -> Depth {
        std::array::from_fn(|i| if i == d { lots } else { 0 })
    }

    /// Depth one tick behind the best price foretells a move of 2 ticks per
    /// unit of ln(1 + lots), depth at the best price nothing: it learns to
    /// read the one and not the other, and what turns wrong is unlearned.
    #[test]
    fn depth_is_trusted_as_far_as_it_foretold_the_price() {
        let mut l = lean();
        let mut level = 1_000.0;
        let mut coming = VecDeque::from([0.0, 0.0]);
        let mut rng = 7u64;
        let mut feed = |l: &mut DepthLean, now: u64, truth: f64| {
            rng = rng
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            let (up, noise) = ((rng >> 33) & 1 == 1, (rng >> 40) & 1 == 1);
            let (b, a) = if up {
                (at(1, 9), at(1, 0))
            } else {
                (at(1, 0), at(1, 9))
            };
            let extra = at(0, if noise { 50 } else { 0 });
            let bids: Depth = std::array::from_fn(|i| b[i] + extra[i]);
            level += coming.pop_front().unwrap_or(0.0);
            let out = l.refresh(now, level, bids, a);
            // The change over two refreshes: half in each.
            coming.push_back(if up { truth } else { -truth });
            coming.push_back(0.0);
            coming.pop_back();
            out
        };
        for now in 0..2_000 {
            feed(&mut l, now, 2.0);
        }
        let trusted = l.weights();
        assert!(trusted[1] > 0.5, "{trusted:?}");
        assert!(trusted[0].abs() < 0.1, "{trusted:?}");
        for now in 2_000..6_000 {
            feed(&mut l, now, -2.0);
        }
        assert!(l.weights()[1] < -0.5, "{:?}", l.weights());
    }

    /// Nothing seen: no lean. Much seen: never more than the limit.
    #[test]
    fn the_lean_starts_at_zero_and_is_limited() {
        let mut l = lean();
        assert_eq!(l.refresh(0, 10.0, at(0, 1_000), at(0, 0)), 0.0);
        for now in 1..200 {
            l.refresh(now, 10.0 + 50.0 * now as f64, at(0, 1_000), at(0, 0));
        }
        assert_eq!(l.refresh(200, 10_010.0, at(0, 1_000), at(0, 0)), 4.0);
        assert_eq!(l.refresh(201, 10_060.0, at(0, 0), at(0, 1_000)), -4.0);
    }

    #[test]
    fn ridge_solves_a_system_by_hand() {
        let mut a = [[0.0; FEATURES]; FEATURES];
        a[0][0] = 2.0;
        a[5][5] = 2.0;
        a[0][1] = 1.0;
        a[1][0] = 1.0;
        let mut b = [0.0; FEATURES];
        b[0] = 9.0;
        b[1] = 5.0;
        b[5] = 8.0;
        // With the prior (4 1; 1 2) w = (9; 5): w = (13/7, 11/7); 4 w = 8.
        let w = ridge(&a, &b, 2.0);
        assert!((w[0] - 13.0 / 7.0).abs() < 1e-12 && (w[1] - 11.0 / 7.0).abs() < 1e-12);
        assert_eq!(w[2..], [0.0, 0.0, 0.0, 2.0]);
    }

    fn table() -> SpreadTable {
        SpreadTable::new(SpreadTableSetup {
            memory: 1e9,
            least: 3.0,
            horizon: 2,
        })
    }

    /// Four buys reach 1, 1, 4 and 4 ticks and the price then stays: a quote
    /// at 1 earns 4, at 2 earns 4, at 3 earns 6, at 4 earns 8, at 5 nothing.
    /// If the price follows the far ones by 3 ticks, 1 earns -2 and 4 earns 2.
    #[test]
    fn the_half_spread_is_what_would_have_earned_most() {
        let mut t = table();
        assert_eq!(t.refresh(0, 100.0), 1, "nothing seen");
        for reach in [1.0, 1.0, 4.0, 4.0] {
            t.on_order(true, 100.0 + reach, 100.0, 1);
        }
        assert_eq!(t.refresh(2, 100.0), 1, "not yet judged");
        assert_eq!(t.refresh(3, 100.0), 4);

        let mut t = table();
        for _ in 0..2 {
            t.on_order(true, 104.0, 100.0, 1);
        }
        assert_eq!(t.refresh(3, 100.0), 1, "two orders are too few");

        let mut t = table();
        for reach in [1.0, 1.0] {
            t.on_order(true, 100.0 + reach, 100.0, 1);
        }
        for reach in [4.0, 4.0] {
            t.on_order(false, 103.0 - reach, 103.0, 1);
        }
        // To 100 when judged: the buys see no move, the sells one of 3 their way.
        assert_eq!(t.refresh(3, 100.0), 4);
        assert_eq!(t.moves[3], 6.0);
        assert_eq!(t.moves[0], 0.0);
    }

    /// Trades whose price keeps going lose money at every distance: the table
    /// keeps out of their reach. An order on the wrong side of the level
    /// counts for nothing, and one beyond the table for its last distance.
    #[test]
    fn the_table_keeps_out_of_the_way_of_trades_that_know() {
        let mut t = table();
        for _ in 0..5 {
            t.on_order(true, 102.0, 100.0, 1);
        }
        assert_eq!(t.refresh(3, 110.0), 3);
        let mut t = table();
        for _ in 0..5 {
            t.on_order(true, 99.0, 100.0, 1);
            t.on_order(false, 100.0, 100.0, 1);
        }
        assert_eq!(t.refresh(3, 100.0), 1);
        assert_eq!(t.orders.iter().sum::<f64>(), 0.0);
        for _ in 0..5 {
            t.on_order(true, 150.0, 100.0, 4);
        }
        assert_eq!(t.refresh(6, 100.0), TABLE_TICKS);
    }
}
