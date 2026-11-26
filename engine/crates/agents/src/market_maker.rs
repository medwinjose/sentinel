use crate::action::{micros, AgentAction};
use sentinel_core::book::OrderBook;
use sentinel_core::order::{order_id, AgentId, Order, Side};

// ═══════════════════════════════════════════════════════════════════════════════
// Numeric stability constants — derived from the simulator's tick/price scale.
//
// The LOB operates at integer tick prices centred around ~100,000 with typical
// spreads of ~20 ticks. The EWMA variance estimator can enter a positive
// feedback loop when the book becomes thin: large mid-price jumps inflate σ²,
// which widens the MM's spread, making the book thinner, causing even larger
// jumps. These constants act as circuit breakers to keep the A-S model in a
// physically meaningful regime.
// ═══════════════════════════════════════════════════════════════════════════════

/// Maximum single-tick mid-price return fed into the EWMA variance estimator.
/// Derivation: 500 ticks = 0.5% of 100,000 mid-price. A move larger than this
/// in a single step indicates a book-empty pathology (all resting liquidity
/// swept), not genuine volatility the MM should price in.
const MAX_TICK_RETURN: f64 = 500.0;

/// Minimum variance estimate (ticks²). A variance below 1.0 implies sub-tick
/// volatility which is meaningless at integer tick resolution.
const MIN_VARIANCE: f64 = 1.0;

/// Maximum variance estimate (ticks²). σ = 50 ticks/step (√2500) implies a
/// 50-tick (~0.05%) move per step. Beyond this the model's linear
/// approximations break down and the MM should simply stop quoting.
const MAX_VARIANCE: f64 = 2500.0;

/// Minimum effective gamma. Prevents division-by-zero in the ln(1 + γ/κ) term
/// of the optimal spread formula. At γ = 0.001 the spread contribution from
/// the log term is ~2000/κ which is already very wide.
const MIN_GAMMA: f64 = 0.001;

/// Maximum inventory-induced reservation price shift (ticks). 10,000 ticks =
/// 10% of mid-price. Beyond this the MM is effectively pricing itself out of
/// the market on one side, which is the intended protective behaviour but
/// should be capped to prevent overflow in the bid/ask price computation.
const MAX_INVENTORY_SHIFT: f64 = 10_000.0;

/// Minimum optimal spread (ticks). The MM should always quote at least 1 tick
/// wide (bid < ask).
const MIN_SPREAD: f64 = 1.0;

/// Maximum optimal spread (ticks). 10,000 ticks = 10% of mid-price. Beyond
/// this the MM is effectively not providing liquidity.
const MAX_SPREAD: f64 = 10_000.0;

/// Avellaneda-Stoikov Market Maker Baseline
///
/// Reservation price: r = s - q * gamma * sigma^2 * (T - t)
/// Optimal spread: delta = gamma * sigma^2 * (T - t) + (2/gamma) * ln(1 + gamma/kappa)
///
/// Volatility Estimator (sigma^2):
/// We use an Exponentially Weighted Moving Average (EWMA) of squared mid-price tick returns
/// to estimate the instantaneous variance sigma^2.
///
/// At each refresh time the market maker cancels both of its previous quotes and places
/// a new bid and ask of size one, all at that one event time. A quote whose price would be
/// zero or below is not placed.
pub struct AvellanedaStoikovMM {
    gamma: f64,
    kappa: f64,
    end_time: f64,

    // Inventory
    inventory: i64,

    // Volatility estimation
    ema_alpha: f64,
    last_mid: Option<f64>,
    variance_estimate: f64,

    // State
    agent_id: AgentId,
    next_seq: u64,
    last_bid_id: Option<u64>,
    last_ask_id: Option<u64>,

    // Quoting frequency
    refresh_interval: f64,
    next_action_time: f64,

    // P&L Tracking
    cash: f64,
    // Markout of each fill against the mid at the moment of the fill, in ticks x quantity
    adverse_selection_cost: f64,

    // Trust Modification
    trust_modifier_strength: f64,
    current_market_trust: f64,

    // Counters
    quotes_placed: u64,
    quotes_skipped: u64,
    bid_fills: u64,
    ask_fills: u64,
    effective_gamma_sum: f64,
    refreshes: u64,
}

impl AvellanedaStoikovMM {
    pub fn new(
        gamma: f64,
        kappa: f64,
        session_duration: f64,
        refresh_interval: f64,
        agent_id: AgentId,
    ) -> Self {
        Self {
            gamma,
            kappa,
            end_time: session_duration,
            inventory: 0,
            ema_alpha: 0.1,
            last_mid: None,
            variance_estimate: 1.0, // small default to prevent 0 spread initially
            agent_id,
            next_seq: 0,
            last_bid_id: None,
            last_ask_id: None,
            refresh_interval,
            next_action_time: 0.0,
            cash: 0.0,
            adverse_selection_cost: 0.0,
            trust_modifier_strength: 0.0,
            current_market_trust: 1.0,
            quotes_placed: 0,
            quotes_skipped: 0,
            bid_fills: 0,
            ask_fills: 0,
            effective_gamma_sum: 0.0,
            refreshes: 0,
        }
    }

    pub fn agent_id(&self) -> AgentId {
        self.agent_id
    }

    /// Risk aversion γ before the trust modification.
    pub fn gamma(&self) -> f64 {
        self.gamma
    }

    /// Order-arrival decay κ.
    pub fn kappa(&self) -> f64 {
        self.kappa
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
        current_mid: f64,
        order_done: bool,
    ) {
        // Markout against the mid at fill time; positive is a loss to the market maker.
        let markout = match side {
            Side::Bid => price as f64 - current_mid,
            Side::Ask => current_mid - price as f64,
        };
        self.adverse_selection_cost += markout * quantity as f64;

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

    pub fn on_tick(&mut self, current_mid: f64) {
        if let Some(last) = self.last_mid {
            // Clamp ret to prevent explosive variance feedback loops.
            // See MAX_TICK_RETURN derivation: 500 ticks = 0.5% of mid-price.
            let ret = (current_mid - last).clamp(-MAX_TICK_RETURN, MAX_TICK_RETURN);
            let sq_ret = ret * ret;
            // EWMA update for variance
            self.variance_estimate =
                (1.0 - self.ema_alpha) * self.variance_estimate + self.ema_alpha * sq_ret;
            // Output-side clamp keeps variance in physically meaningful range.
            self.variance_estimate = self.variance_estimate.clamp(MIN_VARIANCE, MAX_VARIANCE);
        }
        self.last_mid = Some(current_mid);
    }

    pub fn get_inventory(&self) -> i64 {
        self.inventory
    }

    pub fn get_pnl(&self, current_mid: f64) -> f64 {
        self.cash + (self.inventory as f64 * current_mid)
    }

    pub fn get_adverse_selection_cost(&self) -> f64 {
        self.adverse_selection_cost
    }

    pub fn get_variance_estimate(&self) -> f64 {
        self.variance_estimate
    }

    pub fn quotes_placed(&self) -> u64 {
        self.quotes_placed
    }

    /// Quotes not placed because their price would have been zero or below.
    pub fn quotes_skipped(&self) -> u64 {
        self.quotes_skipped
    }

    /// Number of fills of the market maker's bids and of its asks.
    pub fn fill_counts(&self) -> (u64, u64) {
        (self.bid_fills, self.ask_fills)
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
    pub fn pop_actions(&mut self, _book: &OrderBook) -> Vec<AgentAction> {
        let current_time = self.next_action_time;
        if current_time >= self.end_time {
            return Vec::new(); // Session ended
        }
        self.next_action_time += self.refresh_interval;

        let mid = match self.last_mid {
            Some(m) => m,
            None => return Vec::new(),
        };

        // Trust modification mechanism: if the market looks toxic (trust < 1.0),
        // effective_gamma increases, which widens the spread and skews the
        // reservation price more strongly against inventory.
        let effective_gamma = self.effective_gamma();
        self.effective_gamma_sum += effective_gamma;
        self.refreshes += 1;

        // Time remaining
        let t_remaining = (self.end_time - current_time).max(0.001);

        // Calculate A-S params
        let inventory_shift =
            self.inventory as f64 * effective_gamma * self.variance_estimate * t_remaining;
        let inventory_shift = inventory_shift.clamp(-MAX_INVENTORY_SHIFT, MAX_INVENTORY_SHIFT);
        let r = mid - inventory_shift;

        // optimal spread
        let ln_term = (1.0 + effective_gamma / self.kappa).ln();
        let delta = effective_gamma * self.variance_estimate * t_remaining
            + (2.0 / effective_gamma) * ln_term;
        let delta = delta.clamp(MIN_SPREAD, MAX_SPREAD);

        // Half spread on each side of the reservation price
        let bid_price = (r - delta / 2.0).round() as i64;
        let mut ask_price = (r + delta / 2.0).round() as i64;

        // Ensure bid < ask
        if bid_price >= ask_price {
            ask_price = bid_price.saturating_add(1);
        }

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
            actions.push(AgentAction::PlaceOrder(Order {
                id,
                agent_id: self.agent_id,
                side,
                price,
                quantity: 1,
                timestamp,
            }));
        }

        actions
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quoting_mm() -> AvellanedaStoikovMM {
        let mut mm = AvellanedaStoikovMM::new(0.1, 1.0, 100.0, 1.0, 5);
        mm.on_tick(100_000.0);
        mm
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

    #[test]
    fn test_reservation_price_moves_against_inventory() {
        let book = OrderBook::new();
        let quote_prices = |inventory: i64| {
            let mut mm = quoting_mm();
            mm.inventory = inventory;
            let mut bid = 0;
            for a in mm.pop_actions(&book) {
                if let AgentAction::PlaceOrder(o) = a {
                    if o.side == Side::Bid {
                        bid = o.price;
                    }
                }
            }
            bid
        };
        let flat = quote_prices(0);
        assert!(quote_prices(10) < flat, "long inventory lowers the bid");
        assert!(quote_prices(-10) > flat, "short inventory raises the bid");
    }

    #[test]
    fn test_never_quotes_non_positive_price() {
        let mut mm = AvellanedaStoikovMM::new(0.1, 1.0, 100.0, 1.0, 5);
        // Mid 50 ticks with the widest spread: the bid would be far below zero.
        mm.on_tick(50.0);
        mm.variance_estimate = MAX_VARIANCE;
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
    fn test_gamma_and_kappa_are_kept_apart() {
        let mm = AvellanedaStoikovMM::new(0.7, 3.0, 100.0, 1.0, 5);
        assert_eq!(mm.gamma(), 0.7);
        assert_eq!(mm.kappa(), 3.0);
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
        mm.on_fill(1, Side::Bid, 99_990, 3, 100_000.0, true);
        mm.on_fill(2, Side::Ask, 100_010, 1, 100_000.0, true);
        assert_eq!(mm.get_inventory(), 2);
        assert_eq!(mm.fill_counts(), (1, 1));
        assert_eq!(mm.get_adverse_selection_cost(), 3.0 * -10.0 + -10.0);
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
}
