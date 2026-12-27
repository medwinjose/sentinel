use crate::action::{micros, AgentAction, IMBALANCE_TICKS};
use crate::costly_evidence::{Depth, DepthLean, LossWidth, SpreadTable};
use sentinel_core::book::OrderBook;
use sentinel_core::order::{order_id, AgentId, Order, Side};

// Units: prices in ticks, quantities in lots, time in simulation seconds.
// σ² is in ticks² per second and H in seconds, so γσ²H is in ticks per lot of
// inventory. γ is in 1 / (tick × lot) and κ in 1 / tick.

/// Smallest effective γ, which keeps the (2 / γ) · ln(1 + γ / κ) term finite.
const MIN_GAMMA: f64 = 0.001;

/// Largest inventory shift of the reservation price, in ticks. A guard only:
/// each refresh at which it binds is counted.
const MAX_INVENTORY_SHIFT: f64 = 10_000.0;

/// Smallest and largest total spread, in ticks. Guards only; counted when they bind.
const MIN_SPREAD: f64 = 1.0;
const MAX_SPREAD: f64 = 10_000.0;

/// Weight of the newest trade in the [`FairValue::OtherTradesAverage`] average.
pub const TRADE_AVERAGE_WEIGHT: f64 = 0.25;

/// Where the fair value's price level comes from, before the ψ · I shift.
/// Every choice but `AnyTrade` leaves out what the market maker itself did,
/// so its own fills cannot move its fair value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FairValue {
    /// The last trade between any two agents, the market maker's own included.
    AnyTrade,
    /// The last trade in which the market maker is neither side.
    OtherTrades,
    /// The micro-price of the other agents' best bid and ask, each weighted by
    /// the other side's quantity at it.
    OtherMicroPrice,
    /// An average of the prices of the trades in which the market maker is
    /// neither side, with weight `TRADE_AVERAGE_WEIGHT` on each new trade.
    OtherTradesAverage,
}

/// Quote distances from the mid are counted in whole ticks, rounded up, up to
/// this many buckets; larger distances share the last bucket.
pub const QUOTE_DISTANCE_BUCKETS: usize = 101;

/// Avellaneda-Stoikov market maker with a constant risk horizon.
///
/// ```text
/// reservation price  r = m − q · γ · σ² · H
/// total spread       δ = γ · σ² · H + (2 / γ) · ln(1 + γ / κ)
/// quotes             bid = r − δ / 2,  ask = r + δ / 2, rounded to ticks
/// ```
///
/// m is the fair value, q the inventory in lots, σ² the variance of the price
/// per second, a fixed parameter as in the original model, and H the risk
/// horizon in seconds. The original model uses the time left in the session,
/// T − t, where this one uses a constant H, so the quotes do not depend on how
/// far into the run they are placed.
///
/// The fair value m is a price level chosen by [`FairValue`] (by default the
/// last trade in which the market maker is neither side; before the first such
/// trade, the first mid it saw, before it quoted) plus ψ · I, where I is the
/// order imbalance of the other agents' orders within `IMBALANCE_TICKS` of the
/// touch and ψ (`imbalance_weight`, in ticks, 0 by default) sets how far
/// displayed depth moves its quotes: a linear imbalance adjustment in the
/// spirit of the micro-price. The level is not read from the book's mid,
/// because the noise traders join whatever the best price is, the market
/// maker's own quotes included, so the book reflects the market maker back;
/// and by default it is not read from the market maker's own trades either,
/// which with no other trader present would let its fills walk its price.
///
/// Quotes are post-only: a quote that would trade on arrival with another
/// agent's resting order is moved one tick inside that order's price. With an
/// inventory limit Q, the market maker does not quote the side whose fill
/// would take |q| above Q, as in the model of Guéant, Lehalle and
/// Fernandez-Tapia (2013).
///
/// At each refresh the market maker cancels both of its previous quotes and places
/// a new bid and ask of size one (or [`set_quantity`](Self::set_quantity)), all at that one
/// event time. A quote whose price would be zero or below is not placed. It stops quoting at
/// the session end.
///
/// It can also learn from trades ([`crate::costly_evidence`]): widen each quote by its own
/// losses, lean on depth as far as depth foretold the price, and choose its half-spread by
/// what each distance would have earned.
pub struct AvellanedaStoikovMM {
    gamma: f64,
    kappa: f64,
    sigma_sq: f64,
    risk_horizon: f64,
    inventory_limit: u64,
    end_time: f64,

    inventory: i64,
    last_mid: Option<f64>,
    fair_value_source: FairValue,
    /// The first mid seen, before the market maker had quoted.
    first_mid: Option<f64>,
    last_trade: Option<f64>,
    last_other_trade: Option<f64>,
    other_trade_average: Option<f64>,
    last_micro_price: Option<f64>,
    /// See [`quote_centre`](Self::quote_centre).
    quote_centre: Option<f64>,

    agent_id: AgentId,
    next_seq: u64,
    last_bid_id: Option<u64>,
    last_ask_id: Option<u64>,

    refresh_interval: f64,
    next_action_time: f64,

    /// Cash in ticks × lots.
    cash: f64,

    /// Lots per quote.
    quantity: u64,
    /// Ticks added to the half-spread on both sides, whatever happens.
    extra_width: f64,
    loss_width: Option<LossWidth>,
    depth_lean: Option<DepthLean>,
    spread_table: Option<SpreadTable>,
    /// Number of the next refresh.
    next_refresh: u64,
    /// The trades of the event in progress: whether a buy came in, the
    /// furthest price it reached and the price level before it.
    incoming: Option<(bool, f64, f64)>,

    trust_modifier_strength: f64,
    current_market_trust: f64,
    /// ψ, ticks of fair-value shift per unit of order imbalance.
    imbalance_weight: f64,

    // Counters
    quotes_placed: u64,
    quotes_skipped: u64,
    quotes_withheld: u64,
    post_only_adjusted: u64,
    bid_fills: u64,
    ask_fills: u64,
    effective_gamma_sum: f64,
    refreshes: u64,
    spread_clamped: u64,
    shift_clamped: u64,
    max_quote_distance: f64,
    quote_distances: [u64; QUOTE_DISTANCE_BUCKETS],
    /// Σ over its refreshes of the ticks added to each side, both sides' mean.
    width_sum: f64,
}

impl AvellanedaStoikovMM {
    /// `sigma_sq` is in ticks² per second; `risk_horizon` H, `session_duration`
    /// and `refresh_interval` are in seconds. No inventory limit until
    /// [`set_inventory_limit`](Self::set_inventory_limit).
    pub fn new(
        gamma: f64,
        kappa: f64,
        sigma_sq: f64,
        risk_horizon: f64,
        session_duration: f64,
        refresh_interval: f64,
        agent_id: AgentId,
    ) -> Self {
        Self {
            gamma,
            kappa,
            sigma_sq,
            risk_horizon,
            inventory_limit: u64::MAX,
            end_time: session_duration,
            inventory: 0,
            last_mid: None,
            fair_value_source: FairValue::OtherTrades,
            first_mid: None,
            last_trade: None,
            last_other_trade: None,
            other_trade_average: None,
            last_micro_price: None,
            quote_centre: None,
            agent_id,
            next_seq: 0,
            last_bid_id: None,
            last_ask_id: None,
            refresh_interval,
            next_action_time: 0.0,
            cash: 0.0,
            quantity: 1,
            extra_width: 0.0,
            loss_width: None,
            depth_lean: None,
            spread_table: None,
            next_refresh: 0,
            incoming: None,
            trust_modifier_strength: 0.0,
            current_market_trust: 1.0,
            imbalance_weight: 0.0,
            quotes_placed: 0,
            quotes_skipped: 0,
            quotes_withheld: 0,
            post_only_adjusted: 0,
            bid_fills: 0,
            ask_fills: 0,
            effective_gamma_sum: 0.0,
            refreshes: 0,
            spread_clamped: 0,
            shift_clamped: 0,
            max_quote_distance: 0.0,
            quote_distances: [0; QUOTE_DISTANCE_BUCKETS],
            width_sum: 0.0,
        }
    }

    /// Its first refresh is at `seconds` instead of 0.
    pub fn starting_at(mut self, seconds: f64) -> Self {
        self.next_action_time = seconds;
        self
    }

    /// Lots per quote.
    pub fn set_quantity(&mut self, lots: u64) {
        self.quantity = lots.max(1);
    }

    /// Ticks added to the half-spread on both sides.
    pub fn set_extra_width(&mut self, ticks: f64) {
        self.extra_width = ticks;
    }

    /// Widens each quote by the losses of its own fills. The bound that comes
    /// with it is for quotes of one lot.
    pub fn set_loss_width(&mut self, rule: Option<LossWidth>) {
        self.loss_width = rule;
    }

    pub fn loss_width(&self) -> Option<&LossWidth> {
        self.loss_width.as_ref()
    }

    /// Leans on displayed depth by what it foretold, in place of ψ · I.
    pub fn set_depth_lean(&mut self, lean: Option<DepthLean>) {
        self.depth_lean = lean;
    }

    /// Chooses the half-spread by what each distance would have earned, in
    /// place of the Avellaneda-Stoikov one.
    pub fn set_spread_table(&mut self, table: Option<SpreadTable>) {
        self.spread_table = table;
    }

    /// Refreshes at which it had a fair value.
    pub fn refreshes(&self) -> u64 {
        self.refreshes
    }

    /// Mean over its refreshes of the ticks added to its half-spread, by
    /// itself or by its losses.
    pub fn mean_width(&self) -> f64 {
        self.width_sum / self.refreshes.max(1) as f64
    }

    pub fn agent_id(&self) -> AgentId {
        self.agent_id
    }

    /// Risk aversion γ before the trust modification, in 1 / (tick × lot).
    pub fn gamma(&self) -> f64 {
        self.gamma
    }

    /// Order-arrival decay κ, in 1 / tick.
    pub fn kappa(&self) -> f64 {
        self.kappa
    }

    /// σ², in ticks² per second.
    pub fn sigma_sq(&self) -> f64 {
        self.sigma_sq
    }

    /// Risk horizon H, in seconds.
    pub fn risk_horizon(&self) -> f64 {
        self.risk_horizon
    }

    /// Largest |inventory| in lots that a fill of a new quote may reach.
    pub fn set_inventory_limit(&mut self, limit: u64) {
        self.inventory_limit = limit;
    }

    pub fn inventory_limit(&self) -> u64 {
        self.inventory_limit
    }

    pub fn set_fair_value(&mut self, source: FairValue) {
        self.fair_value_source = source;
    }

    pub fn fair_value_source(&self) -> FairValue {
        self.fair_value_source
    }

    /// ψ in ticks: the fair value is its price level plus ψ · I.
    pub fn set_imbalance_weight(&mut self, psi: f64) {
        self.imbalance_weight = psi;
    }

    pub fn imbalance_weight(&self) -> f64 {
        self.imbalance_weight
    }

    pub fn set_trust_modifier(&mut self, strength: f64) {
        self.trust_modifier_strength = strength;
    }

    pub fn update_market_trust(&mut self, trust: f64) {
        self.current_market_trust = trust;
    }

    /// γ_eff = γ · (1 + s · (1 − trust)), floored at `MIN_GAMMA`.
    pub fn effective_gamma(&self) -> f64 {
        let g = self.gamma
            * (1.0 + self.trust_modifier_strength * (1.0 - self.current_market_trust).max(0.0));
        g.max(MIN_GAMMA)
    }

    /// Record a fill of one of the market maker's own orders. `side` is the side of the
    /// market maker's order, which for a resting quote is the opposite of the incoming
    /// order's side.
    pub fn on_fill(
        &mut self,
        order_id: u64,
        side: Side,
        price: i64,
        quantity: u64,
        order_done: bool,
    ) {
        if let Some(w) = self.loss_width.as_mut() {
            w.on_fill(side, price, self.next_refresh);
        }
        let qty = quantity as i64;
        match side {
            Side::Bid => {
                self.inventory += qty;
                self.cash -= price as f64 * quantity as f64;
                self.bid_fills += 1;
            }
            Side::Ask => {
                self.inventory -= qty;
                self.cash += price as f64 * quantity as f64;
                self.ask_fills += 1;
            }
        }
        if order_done {
            self.forget(order_id);
        }
    }

    /// The book rejected one of the market maker's orders; stop tracking it.
    pub fn on_reject(&mut self, order_id: u64) {
        self.forget(order_id);
    }

    fn forget(&mut self, order_id: u64) {
        if self.last_bid_id == Some(order_id) {
            self.last_bid_id = None;
        }
        if self.last_ask_id == Some(order_id) {
            self.last_ask_id = None;
        }
    }

    /// The mid-price after an event.
    pub fn on_tick(&mut self, current_mid: f64) {
        self.end_of_order();
        self.last_mid = Some(current_mid);
        if self.first_mid.is_none() {
            self.first_mid = Some(current_mid);
        }
    }

    /// Hands the incoming order whose trades it saw to the table of distances.
    fn end_of_order(&mut self) {
        if let (Some(t), Some((buy, price, level))) =
            (self.spread_table.as_mut(), self.incoming.take())
        {
            t.on_order(buy, price, level, self.next_refresh);
        }
    }

    /// A trade at `price` between the owners of the resting and the incoming
    /// order. A trade at or above the last mid counts as a buy.
    pub fn on_trade(&mut self, price: i64, maker: AgentId, taker: AgentId) {
        let p = price as f64;
        if let (true, Some(mid), Some(level)) = (
            self.spread_table.is_some(),
            self.last_mid,
            self.fair_value(),
        ) {
            let buy = p >= mid;
            if self.incoming.is_some_and(|(b, _, _)| b != buy) {
                self.end_of_order();
            }
            // Trades of one order come in the order of their prices.
            let level = self.incoming.map_or(level, |(_, _, before)| before);
            self.incoming = Some((buy, p, level));
        }
        self.last_trade = Some(p);
        if maker != self.agent_id && taker != self.agent_id {
            self.last_other_trade = Some(p);
            let avg = self.other_trade_average.or(self.first_mid).unwrap_or(p);
            self.other_trade_average = Some(avg + TRADE_AVERAGE_WEIGHT * (p - avg));
        }
    }

    /// Re-reads the other agents' touch for [`FairValue::OtherMicroPrice`];
    /// keeps the previous value while either side has no other agent's order.
    fn update_micro_price(&mut self, book: &OrderBook) {
        let me = Some(self.agent_id);
        let (Some(b), Some(a)) = (
            book.best_bid_excluding(self.agent_id),
            book.best_ask_excluding(self.agent_id),
        ) else {
            return;
        };
        let qb = book.depth_within(Side::Bid, 0, me) as f64;
        let qa = book.depth_within(Side::Ask, 0, me) as f64;
        if qb + qa > 0.0 {
            self.last_micro_price = Some((b as f64 * qa + a as f64 * qb) / (qb + qa));
        }
    }

    /// The fair value's price level, before the ψ · I shift: see [`FairValue`].
    /// Until its source has a value, the first mid seen (for `AnyTrade`, the
    /// latest mid); `None` before any.
    pub fn fair_value(&self) -> Option<f64> {
        let level = match self.fair_value_source {
            // Before the first trade, the latest mid, as this source always did.
            FairValue::AnyTrade => return self.last_trade.or(self.last_mid),
            FairValue::OtherTrades => self.last_other_trade,
            FairValue::OtherMicroPrice => self.last_micro_price,
            FairValue::OtherTradesAverage => self.other_trade_average,
        };
        level.or(self.first_mid)
    }

    pub fn get_inventory(&self) -> i64 {
        self.inventory
    }

    /// Cash plus inventory at `current_mid`, in ticks × lots.
    pub fn get_pnl(&self, current_mid: f64) -> f64 {
        self.cash + (self.inventory as f64 * current_mid)
    }

    /// Centre of the quotes of its last refresh, before rounding and before
    /// they are kept from trading on arrival: its fair value less the inventory
    /// shift. `None` before the first.
    pub fn quote_centre(&self) -> Option<f64> {
        self.quote_centre
    }

    pub fn quotes_placed(&self) -> u64 {
        self.quotes_placed
    }

    /// Quotes not placed because their price would have been zero or below.
    pub fn quotes_skipped(&self) -> u64 {
        self.quotes_skipped
    }

    /// Quotes not placed because a fill would take |inventory| past the limit.
    pub fn quotes_withheld(&self) -> u64 {
        self.quotes_withheld
    }

    /// Quotes moved one tick inside another agent's best price so as not to
    /// trade on arrival.
    pub fn post_only_adjusted(&self) -> u64 {
        self.post_only_adjusted
    }

    /// Number of fills of the market maker's bids and of its asks.
    pub fn fill_counts(&self) -> (u64, u64) {
        (self.bid_fills, self.ask_fills)
    }

    /// Refreshes at which the spread and the inventory shift hit their clamps.
    pub fn clamp_counts(&self) -> (u64, u64) {
        (self.spread_clamped, self.shift_clamped)
    }

    /// Largest |quote price − mid| over the quotes placed, in ticks.
    pub fn max_quote_distance(&self) -> f64 {
        self.max_quote_distance
    }

    /// Number of placed quotes by distance from the mid in whole ticks, rounded up;
    /// the last bucket holds every larger distance.
    pub fn quote_distance_counts(&self) -> &[u64; QUOTE_DISTANCE_BUCKETS] {
        &self.quote_distances
    }

    /// Mean γ_eff over the refreshes at which it quoted, or γ if it never quoted.
    pub fn mean_effective_gamma(&self) -> f64 {
        if self.refreshes == 0 {
            self.gamma
        } else {
            self.effective_gamma_sum / self.refreshes as f64
        }
    }

    /// Time of the next refresh, or `f64::INFINITY` once the session has ended.
    pub fn next_event_time(&self) -> f64 {
        if self.next_action_time >= self.end_time {
            f64::INFINITY
        } else {
            self.next_action_time
        }
    }

    /// All actions of one refresh, in order: cancel the previous bid and ask, then place
    /// the new bid and ask. Every action carries the refresh time.
    pub fn pop_actions(&mut self, book: &OrderBook) -> Vec<AgentAction> {
        let imbalance = if self.imbalance_weight != 0.0 && self.depth_lean.is_none() {
            book.imbalance(IMBALANCE_TICKS, Some(self.agent_id))
        } else {
            None
        };
        self.pop_actions_reading(book, imbalance)
    }

    /// [`pop_actions`](Self::pop_actions) with the order imbalance it reads
    /// given from outside, for example from trust-weighted depth; None counts
    /// as balanced.
    pub fn pop_actions_reading(
        &mut self,
        book: &OrderBook,
        imbalance: Option<f64>,
    ) -> Vec<AgentAction> {
        let current_time = self.next_action_time;
        if current_time >= self.end_time {
            return Vec::new(); // Session ended
        }
        self.next_action_time += self.refresh_interval;
        let refresh = self.next_refresh;
        self.next_refresh += 1;

        if self.fair_value_source == FairValue::OtherMicroPrice {
            self.update_micro_price(book);
        }
        let Some(level) = self.fair_value() else {
            return Vec::new();
        };
        if let Some(w) = self.loss_width.as_mut() {
            w.refresh(refresh, level);
        }
        let lean = match self.depth_lean.as_mut() {
            Some(d) => d.refresh(
                refresh,
                level,
                depth_by_distance(book, Side::Bid, self.agent_id),
                depth_by_distance(book, Side::Ask, self.agent_id),
            ),
            None => self.imbalance_weight * imbalance.unwrap_or(0.0),
        };
        let fair = level + lean;

        // Trust modification mechanism: if the market looks toxic (trust < 1.0),
        // effective_gamma increases, which widens the spread and skews the
        // reservation price more strongly against inventory.
        let effective_gamma = self.effective_gamma();
        self.effective_gamma_sum += effective_gamma;
        self.refreshes += 1;

        // Inventory risk over the horizon, in ticks per lot.
        let risk = effective_gamma * self.sigma_sq * self.risk_horizon;

        let raw_shift = self.inventory as f64 * risk;
        let inventory_shift = raw_shift.clamp(-MAX_INVENTORY_SHIFT, MAX_INVENTORY_SHIFT);
        if inventory_shift != raw_shift {
            self.shift_clamped += 1;
        }
        let r = fair - inventory_shift;
        self.quote_centre = Some(r);

        let ln_term = (1.0 + effective_gamma / self.kappa).ln();
        let raw_delta = match self.spread_table.as_mut() {
            Some(t) => 2.0 * t.refresh(refresh, level) as f64,
            None => risk + (2.0 / effective_gamma) * ln_term,
        };
        let delta = raw_delta.clamp(MIN_SPREAD, MAX_SPREAD);
        if delta != raw_delta {
            self.spread_clamped += 1;
        }

        let [wider_bid, wider_ask] = [Side::Bid, Side::Ask]
            .map(|s| self.extra_width + self.loss_width.as_ref().map_or(0.0, |w| w.width(s)));
        self.width_sum += (wider_bid + wider_ask) / 2.0;

        // Half spread on each side of the reservation price
        let mut bid_price = (r - delta / 2.0 - wider_bid).round() as i64;
        let mut ask_price = (r + delta / 2.0 + wider_ask).round() as i64;

        // Post-only against the other agents' touch, the market maker's own
        // quotes (cancelled below) set aside.
        if let Some(a) = book.best_ask_excluding(self.agent_id) {
            if bid_price >= a {
                bid_price = a - 1;
                self.post_only_adjusted += 1;
            }
        }
        if let Some(b) = book.best_bid_excluding(self.agent_id) {
            if ask_price <= b {
                ask_price = b + 1;
                self.post_only_adjusted += 1;
            }
        }

        // Ensure bid < ask
        if bid_price >= ask_price {
            ask_price = bid_price.saturating_add(1);
        }

        // Distances are measured from the mid of the book as it stands before
        // this refresh, the mid every other agent sees.
        let displayed_mid = self.last_mid.unwrap_or(fair);

        let timestamp = micros(current_time);
        let mut actions = Vec::with_capacity(4);

        // Cancel old orders if they exist
        for id in [self.last_bid_id.take(), self.last_ask_id.take()]
            .into_iter()
            .flatten()
        {
            actions.push(AgentAction::CancelOrder {
                timestamp,
                order_id: id,
            });
        }

        for (side, price) in [(Side::Bid, bid_price), (Side::Ask, ask_price)] {
            let lots = self.quantity as i64;
            let after_fill = match side {
                Side::Bid => self.inventory.saturating_add(lots),
                Side::Ask => self.inventory.saturating_sub(lots),
            };
            let open = self.loss_width.as_ref().is_none_or(|w| w.may_quote(side));
            if after_fill.unsigned_abs() > self.inventory_limit || !open {
                self.quotes_withheld += 1;
                continue;
            }
            if price < 1 {
                self.quotes_skipped += 1;
                continue;
            }
            let id = order_id(self.agent_id, self.next_seq);
            self.next_seq += 1;
            match side {
                Side::Bid => self.last_bid_id = Some(id),
                Side::Ask => self.last_ask_id = Some(id),
            }
            self.quotes_placed += 1;
            let distance = (price as f64 - displayed_mid).abs();
            self.max_quote_distance = self.max_quote_distance.max(distance);
            let bucket = (distance.ceil() as usize).min(QUOTE_DISTANCE_BUCKETS - 1);
            self.quote_distances[bucket] += 1;
            actions.push(AgentAction::PlaceOrder(Order {
                id,
                agent_id: self.agent_id,
                side,
                price,
                quantity: self.quantity,
                timestamp,
            }));
        }

        actions
    }
}

/// The lots others show at each distance behind their best price on `side`.
fn depth_by_distance(book: &OrderBook, side: Side, me: AgentId) -> Depth {
    let mut nearer = 0;
    std::array::from_fn(|d| {
        let within = book.depth_within(side, d as i64, Some(me));
        let here = within - nearer;
        nearer = within;
        here
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// γ = 0.1, κ = 1, σ² = 1 tick²/s, H = 1 s, refresh every 1 s, mid 100,000.
    fn quoting_mm() -> AvellanedaStoikovMM {
        let mut mm = AvellanedaStoikovMM::new(0.1, 1.0, 1.0, 1.0, 100.0, 1.0, 5);
        mm.on_tick(100_000.0);
        mm
    }

    fn quotes(actions: &[AgentAction]) -> (Option<i64>, Option<i64>) {
        let mut bid = None;
        let mut ask = None;
        for a in actions {
            if let AgentAction::PlaceOrder(o) = a {
                match o.side {
                    Side::Bid => bid = Some(o.price),
                    Side::Ask => ask = Some(o.price),
                }
            }
        }
        (bid, ask)
    }

    fn resting(id: u64, agent: AgentId, side: Side, price: i64) -> Order {
        Order {
            id,
            agent_id: agent,
            side,
            price,
            quantity: 5,
            timestamp: 0,
        }
    }

    #[test]
    fn test_refresh_is_one_batch_at_one_time() {
        let mut mm = quoting_mm();
        let book = OrderBook::new();
        let first = mm.pop_actions(&book);
        assert_eq!(first.len(), 2, "two new quotes, nothing to cancel");
        let second = mm.pop_actions(&book);
        assert_eq!(
            second.len(),
            4,
            "cancel bid, cancel ask, place bid, place ask"
        );
        assert!(matches!(second[0], AgentAction::CancelOrder { .. }));
        assert!(matches!(second[1], AgentAction::CancelOrder { .. }));
        let ts = second[0].timestamp();
        assert!(second.iter().all(|a| a.timestamp() == ts));
        assert_eq!(ts, micros(1.0));
        let sides: Vec<Side> = second
            .iter()
            .filter_map(|a| match a {
                AgentAction::PlaceOrder(o) => Some(o.side),
                _ => None,
            })
            .collect();
        assert_eq!(sides, vec![Side::Bid, Side::Ask]);
    }

    /// Hand-computed: γσ²H = 0.1 · 1 · 1 = 0.1 tick per lot and
    /// (2/γ)·ln(1 + γ/κ) = 20 · ln 1.1 = 1.906204, so δ = 2.006204.
    /// Flat: r = 100,000, bid = round(99,998.997) = 99,999, ask = 100,001.
    /// Long 10 lots: r = 100,000 − 10 · 0.1 = 99,999, bid 99,998, ask 100,000.
    #[test]
    fn test_quotes_match_hand_computed_prices() {
        let book = OrderBook::new();
        let mut flat = quoting_mm();
        assert_eq!(
            quotes(&flat.pop_actions(&book)),
            (Some(99_999), Some(100_001))
        );
        let mut long = quoting_mm();
        long.inventory = 10;
        assert_eq!(
            quotes(&long.pop_actions(&book)),
            (Some(99_998), Some(100_000))
        );
    }

    /// The inventory term is in ticks per lot, γσ²H, and does not depend on the
    /// time left in the session. σ² = 4, H = 5: 2 ticks per lot; long 10 lots
    /// shifts r by 20; δ = 2 + 1.906204; bid = round(100,000 − 20 − 1.953) = 99,978.
    #[test]
    fn test_inventory_term_uses_horizon_not_time_left() {
        let book = OrderBook::new();
        let bid_at = |horizon: f64, session: f64| {
            let mut mm = AvellanedaStoikovMM::new(0.1, 1.0, 4.0, horizon, session, 1.0, 5);
            mm.on_tick(100_000.0);
            mm.inventory = 10;
            quotes(&mm.pop_actions(&book)).0
        };
        assert_eq!(bid_at(5.0, 100.0), Some(99_978));
        assert_eq!(bid_at(5.0, 10_000.0), Some(99_978));
        assert!(bid_at(10.0, 100.0) < bid_at(5.0, 100.0));
    }

    /// The fair value is the last trade between other agents, not the book's
    /// resting prices.
    #[test]
    fn test_fair_value_is_the_last_trade() {
        let mut mm = quoting_mm();
        assert_eq!(mm.fair_value(), Some(100_000.0));
        mm.on_trade(100_050, 1, 2);
        mm.on_tick(100_000.0);
        assert_eq!(mm.fair_value(), Some(100_050.0));
        assert_eq!(
            quotes(&mm.pop_actions(&OrderBook::new())),
            (Some(100_049), Some(100_051))
        );
    }

    /// The market maker's own trades, as maker or as taker, do not move its
    /// fair value; with `AnyTrade`, the old rule, they set it.
    #[test]
    fn own_trades_do_not_move_the_fair_value() {
        let mut mm = quoting_mm();
        mm.on_trade(100_020, 1, 2);
        mm.on_trade(100_300, 5, 4);
        mm.on_trade(100_400, 4, 5);
        assert_eq!(mm.fair_value(), Some(100_020.0));
        mm.set_fair_value(FairValue::OtherTradesAverage);
        // 100,000 + 0.25 · 20 = 100,005; the market maker's trades are skipped.
        assert_eq!(mm.fair_value(), Some(100_005.0));
        mm.set_fair_value(FairValue::AnyTrade);
        assert_eq!(mm.fair_value(), Some(100_400.0));

        let mut fresh = quoting_mm();
        fresh.on_trade(100_300, 5, 4);
        fresh.on_tick(100_250.0);
        assert_eq!(fresh.fair_value(), Some(100_000.0), "the first mid");
    }

    /// The average moves a quarter of the way to each other agents' trade.
    #[test]
    fn trade_average_weights_each_new_trade() {
        let mut mm = quoting_mm();
        mm.set_fair_value(FairValue::OtherTradesAverage);
        mm.on_trade(100_040, 1, 2);
        assert_eq!(mm.fair_value(), Some(100_010.0));
        mm.on_trade(100_010, 2, 1);
        assert_eq!(mm.fair_value(), Some(100_010.0));
        mm.on_trade(100_050, 1, 3);
        assert_eq!(mm.fair_value(), Some(100_020.0));
    }

    /// Micro-price of the other agents' touch: bid 99,990 × 30 lots, ask
    /// 100,010 × 10 lots gives (99,990 · 10 + 100,010 · 30) / 40 = 100,005;
    /// the market maker's own 500-lot bid at the touch is left out.
    #[test]
    fn micro_price_reads_the_other_agents_touch() {
        let mut book = OrderBook::new();
        let mut bid = resting(1, 1, Side::Bid, 99_990);
        bid.quantity = 30;
        book.add_limit_order(bid).unwrap();
        let mut ask = resting(2, 1, Side::Ask, 100_010);
        ask.quantity = 10;
        book.add_limit_order(ask).unwrap();
        let mut own = resting(3, 5, Side::Bid, 99_995);
        own.quantity = 500;
        book.add_limit_order(own).unwrap();

        let mut mm = quoting_mm();
        mm.set_fair_value(FairValue::OtherMicroPrice);
        assert_eq!(mm.fair_value(), Some(100_000.0), "before the first refresh");
        assert_eq!(
            quotes(&mm.pop_actions(&book)),
            (Some(100_004), Some(100_006))
        );
        assert_eq!(mm.fair_value(), Some(100_005.0));
        // With no other agent's ask the last value is kept.
        let mut one_sided = OrderBook::new();
        one_sided
            .add_limit_order(resting(4, 1, Side::Bid, 99_000))
            .unwrap();
        let _ = mm.pop_actions(&one_sided);
        assert_eq!(mm.fair_value(), Some(100_005.0));
    }

    /// With ψ = 2 and the other agents' depth near the touch almost all on
    /// the bid side (I = 495 / 505), the fair value is the last trade plus
    /// about 2: quotes 100,051 and 100,053 around 100,052. Its own 500-lot ask
    /// inside the window does not enter I (counted, it would make I about 0),
    /// and ψ = 0 leaves the quotes at the last trade.
    #[test]
    fn test_imbalance_shifts_the_fair_value() {
        let mut book = OrderBook::new();
        let mut bid = resting(1, 1, Side::Bid, 100_000);
        bid.quantity = 500;
        book.add_limit_order(bid).unwrap();
        let mut own = resting(2, 5, Side::Ask, 100_088);
        own.quantity = 500;
        book.add_limit_order(own).unwrap();
        book.add_limit_order(resting(3, 1, Side::Ask, 100_090))
            .unwrap();
        // Other agents: bids 500 within 5 ticks of 100,000; asks 5 at 100,090.
        let i = book.imbalance(IMBALANCE_TICKS, Some(5)).unwrap();
        assert!((i - 495.0 / 505.0).abs() < 1e-12);
        assert!(book.imbalance(IMBALANCE_TICKS, None).unwrap().abs() < 0.01);

        let mut mm = quoting_mm();
        mm.set_imbalance_weight(2.0);
        mm.on_trade(100_050, 1, 2);
        // fair = 100,050 + 2 · 0.9802 = 100,051.96; δ ≈ 2.0; quotes round to
        // 100,051 and 100,053.
        assert_eq!(
            quotes(&mm.pop_actions(&book)),
            (Some(100_051), Some(100_053))
        );

        let mut plain = quoting_mm();
        plain.on_trade(100_050, 1, 2);
        assert_eq!(
            quotes(&plain.pop_actions(&book)),
            (Some(100_049), Some(100_051))
        );
    }

    /// A bid that would trade with another agent's ask is moved one tick inside
    /// it; the market maker's own resting ask does not count.
    #[test]
    fn test_quotes_are_post_only_against_other_agents() {
        let mut mm = quoting_mm();
        mm.on_trade(100_003, 1, 2); // bid 100,002, ask 100,004 before the adjustment
        let mut book = OrderBook::new();
        book.add_limit_order(resting(1, 1, Side::Ask, 100_000))
            .unwrap();
        book.add_limit_order(resting(2, 1, Side::Bid, 99_990))
            .unwrap();
        assert_eq!(
            quotes(&mm.pop_actions(&book)),
            (Some(99_999), Some(100_004))
        );
        assert_eq!(mm.post_only_adjusted(), 1);

        let mut own = quoting_mm();
        own.on_trade(100_003, 1, 2);
        let mut book = OrderBook::new();
        book.add_limit_order(resting(3, 5, Side::Ask, 100_000))
            .unwrap();
        assert_eq!(
            quotes(&own.pop_actions(&book)),
            (Some(100_002), Some(100_004))
        );
        assert_eq!(own.post_only_adjusted(), 0);
    }

    /// At the limit the side that would exceed it is not quoted.
    #[test]
    fn test_inventory_limit_withholds_one_side() {
        let mut mm = quoting_mm();
        mm.set_inventory_limit(10);
        mm.inventory = 10;
        assert_eq!(
            quotes(&mm.pop_actions(&OrderBook::new())),
            (None, Some(100_000))
        );
        assert_eq!(mm.quotes_withheld(), 1);
        mm.inventory = -10;
        let (bid, ask) = quotes(&mm.pop_actions(&OrderBook::new()));
        assert!(bid.is_some() && ask.is_none());
        mm.inventory = 9;
        let (bid, ask) = quotes(&mm.pop_actions(&OrderBook::new()));
        assert!(bid.is_some() && ask.is_some());
        assert_eq!(mm.quotes_withheld(), 2);
    }

    #[test]
    fn test_reservation_price_moves_against_inventory() {
        let book = OrderBook::new();
        let quote_prices = |inventory: i64| {
            let mut mm = quoting_mm();
            mm.inventory = inventory;
            quotes(&mm.pop_actions(&book)).0
        };
        let flat = quote_prices(0);
        assert!(quote_prices(10) < flat, "long inventory lowers the bid");
        assert!(quote_prices(-10) > flat, "short inventory raises the bid");

        // The centre of the quotes moves by γσ²H = 0.1 tick per lot.
        let mut mm = quoting_mm();
        assert_eq!(mm.quote_centre(), None);
        mm.inventory = 10;
        mm.pop_actions(&book);
        assert_eq!(mm.quote_centre(), Some(99_999.0));
    }

    #[test]
    fn test_clamps_are_counted() {
        let mut mm = AvellanedaStoikovMM::new(0.1, 1.0, 2_500.0, 100.0, 100.0, 1.0, 5);
        mm.on_tick(100_000.0);
        mm.inventory = 1_000;
        let _ = mm.pop_actions(&OrderBook::new());
        assert_eq!(mm.clamp_counts(), (1, 1));

        let mut calm = quoting_mm();
        let _ = calm.pop_actions(&OrderBook::new());
        assert_eq!(calm.clamp_counts(), (0, 0));
    }

    #[test]
    fn test_quote_distances_are_recorded() {
        let mut mm = quoting_mm();
        let _ = mm.pop_actions(&OrderBook::new());
        // Bid 99,999 and ask 100,001 are each 1 tick from the mid.
        assert_eq!(mm.max_quote_distance(), 1.0);
        assert_eq!(mm.quote_distance_counts()[1], 2);
        assert_eq!(mm.quote_distance_counts().iter().sum::<u64>(), 2);
    }

    #[test]
    fn test_never_quotes_non_positive_price() {
        // Mid 50 ticks with the widest spread: the bid would be far below zero.
        let mut mm = AvellanedaStoikovMM::new(0.1, 1.0, 2_500.0, 100.0, 100.0, 1.0, 5);
        mm.on_tick(50.0);
        let actions = mm.pop_actions(&OrderBook::new());
        for a in &actions {
            if let AgentAction::PlaceOrder(o) = a {
                assert!(o.price >= 1, "quoted price {}", o.price);
            }
        }
        assert_eq!(mm.quotes_skipped(), 1);
        assert_eq!(mm.last_bid_id, None);
    }

    #[test]
    fn test_reject_clears_quote_id() {
        let mut mm = quoting_mm();
        let actions = mm.pop_actions(&OrderBook::new());
        let bid_id = match actions[0] {
            AgentAction::PlaceOrder(o) => o.id,
            _ => 0,
        };
        mm.on_reject(bid_id);
        let next = mm.pop_actions(&OrderBook::new());
        let cancels = next
            .iter()
            .filter(|a| matches!(a, AgentAction::CancelOrder { .. }))
            .count();
        assert_eq!(cancels, 1, "only the ask is cancelled");
    }

    #[test]
    fn test_parameters_are_kept_apart() {
        let mm = AvellanedaStoikovMM::new(0.7, 3.0, 4.0, 2.5, 100.0, 1.0, 5);
        assert_eq!(mm.gamma(), 0.7);
        assert_eq!(mm.kappa(), 3.0);
        assert_eq!(mm.sigma_sq(), 4.0);
        assert_eq!(mm.risk_horizon(), 2.5);
    }

    #[test]
    fn test_trust_scales_gamma() {
        let mut mm = quoting_mm();
        mm.set_trust_modifier(10.0);
        mm.update_market_trust(0.8);
        assert!((mm.effective_gamma() - 0.1 * (1.0 + 10.0 * 0.2)).abs() < 1e-12);
        mm.set_trust_modifier(0.0);
        assert_eq!(mm.effective_gamma(), 0.1);
    }

    #[test]
    fn test_fill_uses_quantity_and_side() {
        let mut mm = quoting_mm();
        mm.on_fill(1, Side::Bid, 99_990, 3, true);
        mm.on_fill(2, Side::Ask, 100_010, 1, true);
        assert_eq!(mm.get_inventory(), 2);
        assert_eq!(mm.fill_counts(), (1, 1));
        // Cash −3 · 99,990 + 100,010; P&L at mid 100,000 adds 2 · 100,000.
        assert_eq!(mm.get_pnl(100_000.0), -299_970.0 + 100_010.0 + 200_000.0);
    }

    #[test]
    fn test_no_events_after_session_end() {
        let mut mm = quoting_mm();
        for _ in 0..100 {
            let _ = mm.pop_actions(&OrderBook::new());
        }
        assert_eq!(mm.next_event_time(), f64::INFINITY);
        assert!(mm.pop_actions(&OrderBook::new()).is_empty());
    }

    use crate::costly_evidence::{DepthLeanSetup, LossWidthSetup, SpreadTableSetup};

    /// The width added to both sides moves both quotes by it; the lots per
    /// quote are the ones set, and count for the inventory limit.
    #[test]
    fn an_added_width_and_a_quantity_reach_the_quotes() {
        let mut mm = quoting_mm();
        mm.set_extra_width(3.0);
        mm.set_quantity(20);
        mm.set_inventory_limit(30);
        let first = mm.pop_actions(&OrderBook::new());
        assert_eq!(quotes(&first), (Some(99_996), Some(100_004)));
        assert!(first
            .iter()
            .all(|a| matches!(a, AgentAction::PlaceOrder(o) if o.quantity == 20)));
        assert_eq!(mm.mean_width(), 3.0);
        mm.on_fill(order_id(5, 0), Side::Bid, 99_996, 20, true);
        let second = mm.pop_actions(&OrderBook::new());
        assert_eq!(quotes(&second).0, None, "40 lots would pass the limit");
        assert!(quotes(&second).1.is_some());
    }

    /// Its bid is filled at 99,999, the price falls to 99,979 and stays: when
    /// the fill is judged, the bid stands 0.5 x 20 ticks further away than the
    /// ask, and not before.
    #[test]
    fn its_own_losses_widen_the_side_that_lost() {
        let mut mm = quoting_mm();
        mm.set_loss_width(Some(LossWidth::new(LossWidthSetup {
            step: 0.5,
            target: 0.0,
            fade: 0.0,
            max_open: 5,
            widest: 10.0,
            horizon: 2,
        })));
        let book = OrderBook::new();
        let id = |a: &AgentAction| match a {
            AgentAction::PlaceOrder(o) => o.id,
            AgentAction::CancelOrder { order_id, .. } => *order_id,
        };
        let bid = id(&mm.pop_actions(&book)[0]);
        mm.on_fill(bid, Side::Bid, 99_999, 1, true);
        mm.on_trade(99_979, 1, 2);
        // Long one lot: both quotes one tenth of a tick lower.
        for _ in 0..2 {
            assert_eq!(quotes(&mm.pop_actions(&book)), (Some(99_978), Some(99_980)));
        }
        assert_eq!(quotes(&mm.pop_actions(&book)), (Some(99_968), Some(99_980)));
        let w = mm.loss_width().unwrap();
        assert_eq!(w.side(Side::Bid).loss, 20.0);
        assert_eq!(w.width(Side::Ask), 0.0);
    }

    /// A side with as many open fills as allowed is not quoted.
    #[test]
    fn a_side_with_its_fills_open_waits() {
        let mut mm = quoting_mm();
        mm.set_loss_width(Some(LossWidth::new(LossWidthSetup {
            step: 0.5,
            target: 0.0,
            fade: 0.0,
            max_open: 1,
            widest: 10.0,
            horizon: 1,
        })));
        let book = OrderBook::new();
        let _ = mm.pop_actions(&book);
        mm.on_fill(order_id(5, 0), Side::Bid, 99_999, 1, true);
        assert_eq!(quotes(&mm.pop_actions(&book)).0, None);
        assert_eq!(mm.quotes_withheld(), 1);
        assert!(quotes(&mm.pop_actions(&book)).0.is_some());
    }

    /// Three orders trade 4, 5 and 4 ticks away, one of them through three
    /// prices, which counts once. By the time they are judged the price has moved
    /// 0, 4 and 1 ticks their way: 3 ticks earn 4, 4 earn 7, 5 earn 1.
    #[test]
    fn it_quotes_where_the_trades_it_saw_would_have_paid_most() {
        let mut mm = quoting_mm();
        mm.set_spread_table(Some(SpreadTable::new(SpreadTableSetup {
            memory: 1e9,
            least: 3.0,
            horizon: 1,
        })));
        let book = OrderBook::new();
        assert_eq!(
            quotes(&mm.pop_actions(&book)),
            (Some(99_999), Some(100_001))
        );
        // Up to 4 ticks away through three prices, down 5, up 4.
        for prices in [&[100_001, 100_003, 100_004][..], &[99_999], &[100_003]] {
            for &p in prices {
                mm.on_trade(p, 1, 2);
            }
            mm.on_tick(100_000.0);
        }
        // One order the wrong way round the level counts for nothing.
        mm.on_trade(100_000, 1, 2);
        mm.on_tick(100_000.0);
        assert_eq!(
            quotes(&mm.pop_actions(&book)),
            (Some(99_999), Some(100_001))
        );
        assert_eq!(
            quotes(&mm.pop_actions(&book)),
            (Some(99_996), Some(100_004))
        );
    }

    /// An order that trades through three prices reached 4 ticks from the
    /// level before its first trade, not 1 from its last but one; and a sell
    /// after a buy within one event is an order of its own.
    #[test]
    fn the_table_sees_whole_orders() {
        let seen = |prices: &[i64]| {
            let mut mm = quoting_mm();
            mm.set_spread_table(Some(SpreadTable::new(SpreadTableSetup {
                memory: 1e9,
                least: 0.5,
                horizon: 1,
            })));
            let book = OrderBook::new();
            mm.pop_actions(&book);
            for &p in prices {
                mm.on_trade(p, 1, 2);
            }
            mm.on_tick(100_000.0);
            mm.pop_actions(&book);
            quotes(&mm.pop_actions(&book))
        };
        assert_eq!(
            seen(&[100_001, 100_003, 100_004]),
            (Some(100_000), Some(100_008))
        );
        assert_eq!(seen(&[100_004, 99_999]), (Some(99_995), Some(100_003)));
    }

    /// Depth is read by distance from the others' best price, own orders left
    /// out, and leans the quotes once it has foretold the price.
    #[test]
    fn learned_depth_moves_the_quotes() {
        let mut book = OrderBook::new();
        for (id, agent, price, side) in [
            (1, 1, 99_990, Side::Bid),
            (2, 1, 99_988, Side::Bid),
            (3, 5, 99_995, Side::Bid),
            (4, 1, 99_970, Side::Bid),
        ] {
            book.add_limit_order(resting(id, agent, side, price))
                .unwrap();
        }
        assert_eq!(depth_by_distance(&book, Side::Bid, 5), [5, 0, 5, 0, 0, 0]);
        assert_eq!(depth_by_distance(&book, Side::Ask, 5), [0; 6]);
        let mut mm = quoting_mm();
        mm.set_imbalance_weight(2.0);
        mm.set_depth_lean(Some(DepthLean::new(DepthLeanSetup {
            memory: 1e9,
            prior: 0.001,
            limit: 4.0,
            horizon: 1,
        })));
        // The unlearned lean is 0, whatever the imbalance weight says.
        assert_eq!(
            quotes(&mm.pop_actions(&book)),
            (Some(99_999), Some(100_001))
        );
        mm.on_trade(100_003, 1, 2);
        // The same depth foretold a rise of 3 ticks.
        assert_eq!(
            quotes(&mm.pop_actions(&book)),
            (Some(100_005), Some(100_007))
        );
    }
}
