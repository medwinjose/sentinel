//! The simulation loop. Every test and the `sentinel-sim` binary run through
//! [`run`], so the event order, the fill attribution and the trust scorer's
//! inputs are defined in one place.
//!
//! One step is one event of one agent: the agent whose next event time is
//! earliest acts (ties go to the order noise, informed, spoofer, adaptive
//! spoofer, market maker). After each event the mid-price is updated, the
//! trust scorer and the market maker see it, and the market maker receives
//! one market-wide trust score: the scores of the agents being scored,
//! weighted by each one's number of orders placed in the last
//! `TRUST_FLOW_WINDOW` seconds. The price and the two owners of every trade
//! are passed to the market maker, whose fair value by default is the last
//! trade between two other agents, adjusted by the order imbalance.
//!
//! The market maker's fills are also recorded with the event time and the mid
//! in force before the event, for the metrics of [`crate::mm_metrics`]; every
//! other agent's fills are recorded the same way, for its horizon markout.
//!
//! A latent fundamental value V ([`crate::fundamental`]) runs alongside. Only
//! the informed trader observes it; the gap between the mid and V is sampled
//! on V's time grid.

use crate::action::{micros, AgentAction};
use crate::adaptive_spoofer::{AdaptiveSpoofer, AdaptiveSpooferConfig, QTable, Reward};
use crate::costly_evidence::{
    DepthLean, DepthLeanSetup, LossWidth, LossWidthSetup, SideLosses, SpreadTable, SpreadTableSetup,
};
use crate::depth_signal::{SignalSample, SignalTracker};
use crate::depth_trust::{DepthTrust, DepthTrustSetup, OrderTrace};
use crate::fundamental::Fundamental;
use crate::hawkes::HawkesSimulator;
use crate::informed_trader::InformedTrader;
use crate::market_maker::{AvellanedaStoikovMM, FairValue};
use crate::mm_metrics::{InventoryRisk, InventorySummary, MarkoutSummary, MarkoutTracker};
use crate::noise_trader::NoiseTrader;
use crate::spoofer::{Spoofer, SpooferConfig};
use crate::trust_scorer::TrustScorer;
use crate::venue::{Venue, VenueEvent};
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
use sentinel_core::book::OrderBook;
use sentinel_core::order::{order_id, AgentId, BookError, Order, Side};
use std::collections::{HashMap, VecDeque};

/// Owner of the two orders that seed the book; never scored.
pub const SEED_BOOK_ID: AgentId = 0;
pub const NOISE_ID: AgentId = 1;
pub const INFORMED_ID: AgentId = 2;
pub const SPOOFER_ID: AgentId = 3;
pub const ADAPTIVE_ID: AgentId = 4;
pub const MM_ID: AgentId = 5;
/// A second market maker, absent from the standard configurations.
pub const COMPETITOR_ID: AgentId = 6;
const AGENT_SLOTS: usize = 7;

/// Mid-price assumed before the book has both a bid and an ask.
pub const INITIAL_MID: f64 = 100_000.0;

/// Width at which a market maker that widens by its losses looks wary to the
/// adaptive spoofer: its trust is 1 at no width and 0 from here on, in ticks.
pub const WARY_TICKS: f64 = 5.0;

/// Seconds of order flow over which the agents' trust scores are weighted
/// into the one score the market maker receives.
pub const TRUST_FLOW_WINDOW: f64 = 10.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HawkesParams {
    pub mu: f64,
    pub alpha: f64,
    pub beta: f64,
}

impl HawkesParams {
    pub const fn new(mu: f64, alpha: f64, beta: f64) -> Self {
        Self { mu, alpha, beta }
    }

    fn build(&self) -> HawkesSimulator {
        HawkesSimulator::new(self.mu, self.alpha, self.beta)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct NoiseSetup {
    pub hawkes: HawkesParams,
    pub p_bid: f64,
    pub p_cross_spread: f64,
    /// θ: a crossing order buys with probability p_bid + θ · I / 2.
    pub imbalance_reaction: f64,
    pub min_qty: u64,
    pub max_qty: u64,
    /// Mean of the exponential lifetime after which a resting order is
    /// cancelled, in seconds; 0 never cancels.
    pub mean_lifetime: f64,
    /// D: largest distance, in ticks behind the best price on its side, at
    /// which a passive order is placed; 0 joins the best price.
    pub max_passive_distance: i64,
    /// μ in P(d) ∝ (d + 1)^−(1+μ), d = 0 … D, the distance of a passive order.
    pub placement_exponent: f64,
    /// q: probability that a passive order joins its side's best price
    /// before its distance is drawn from the placement law; 0 never draws.
    pub touch_join: f64,
    /// ρ: times per second at which its resting orders are moved towards V;
    /// 0 leaves them where they were placed. Needs a positive `mean_lifetime`.
    pub follow_rate: f64,
    /// a: share of the distance from the mid to V closed at each.
    pub follow_fraction: f64,
    /// α: its crossing orders come in runs of one side, at least n orders long
    /// with probability n^−α; 0 draws the side of each on its own.
    pub crossing_run_exponent: f64,
    /// ν: resting orders per second placed besides its own by people who
    /// observe V, on the side that observation favours; 0 draws nothing.
    pub informed_quote_rate: f64,
    /// Largest error of that observation, in ticks (uniform on −n … n).
    pub informed_quote_error: i64,
    /// Mean lifetime of those orders, in seconds; 0 is `mean_lifetime`.
    pub informed_quote_lifetime: f64,
    /// Size range of passive orders in lots; equal to the crossing orders'
    /// range when it is (`min_qty`, `max_qty`).
    pub passive_min_qty: u64,
    pub passive_max_qty: u64,
    /// Quantile tables of passive and crossing order sizes in lots
    /// ([`crate::action::table_draw`]); when set, they replace the uniform ranges.
    pub passive_size_table: Option<&'static [u64]>,
    pub crossing_size_table: Option<&'static [u64]>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct InformedSetup {
    pub hawkes: HawkesParams,
    /// Largest observation error of V, in ticks (uniform on −n … n).
    pub observation_noise: i64,
    /// Smallest mispricing of the touch against its observation of V that it
    /// trades on, in ticks; also the distance of its limit price from that observation.
    pub edge: i64,
    pub min_qty: u64,
    pub max_qty: u64,
    /// Quantile table of order sizes in lots; when set, it replaces the uniform range.
    pub size_table: Option<&'static [u64]>,
}

/// The latent fundamental value V.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FundamentalSetup {
    /// V at time 0, in ticks.
    pub initial: i64,
    /// Variance of V per second, in ticks² per second.
    pub sigma_sq: f64,
    /// Grid step Δ of V, in seconds.
    pub step_seconds: f64,
}

/// See [`crate::spoofer::Spoofer`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SpooferSetup {
    pub hawkes: HawkesParams,
    /// Probability that a cycle's layer is a bid.
    pub p_bid: f64,
    /// Ticks behind the other agents' best price at which the layer rests.
    pub layer_distance: i64,
    pub layer_min_qty: u64,
    pub layer_max_qty: u64,
    /// Number of orders a layer is split into.
    pub layer_orders: u64,
    pub trade_min_qty: u64,
    pub trade_max_qty: u64,
    /// A layer still resting this many seconds after it was placed is cancelled.
    pub max_layer_seconds: f64,
    /// False for the control that trades the same way without layers.
    pub layering: bool,
    /// Seconds it works and seconds it is then idle, over and over.
    pub pause: Option<(f64, f64)>,
}

/// See [`crate::adaptive_spoofer::AdaptiveSpoofer`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AdaptiveSetup {
    pub hawkes: HawkesParams,
    pub layer_distance: i64,
    pub layer_qty: u64,
    /// Number of orders a layer is split into.
    pub layer_orders: u64,
    pub take_qty: u64,
    pub inventory_limit: u64,
    /// What it is rewarded for.
    pub reward: Reward,
    pub epsilon: f64,
    pub learning_rate: f64,
    pub discount_factor: f64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MmSetup {
    /// Risk aversion γ before the trust modification, in 1 / (tick × lot).
    pub gamma: f64,
    /// Order-arrival decay κ of the Avellaneda-Stoikov spread, in 1 / tick.
    pub kappa: f64,
    /// Variance σ² of the price per second, in ticks² per second.
    pub sigma_sq: f64,
    /// Risk horizon H in seconds, used in place of the time left in the session.
    pub risk_horizon: f64,
    /// Horizon h in seconds of the realised spread and adverse selection.
    pub markout_horizon: f64,
    /// Largest |inventory| in lots; the side that would exceed it is not quoted.
    pub inventory_limit: u64,
    /// Seconds between quote refreshes.
    pub refresh_interval: f64,
    /// Session length T in seconds; the market maker stops quoting at T.
    pub session_seconds: f64,
    /// s in γ_eff = γ · (1 + s · (1 − trust)); 0 is the baseline.
    pub trust_modifier_strength: f64,
    /// ψ in ticks: the fair value is its price level plus ψ · I; 0 ignores depth.
    pub imbalance_weight: f64,
    /// Where the fair value's price level comes from.
    pub fair_value: FairValue,
    /// Lots per quote.
    pub quantity: u64,
    /// Ticks added to the half-spread on both sides, whatever happens.
    pub extra_width: f64,
    /// What it learns from trades ([`crate::costly_evidence`]); None of the
    /// three in the standard configurations.
    pub loss_width: Option<LossWidthSetup>,
    pub depth_lean: Option<DepthLeanSetup>,
    pub spread_table: Option<SpreadTableSetup>,
}

impl MmSetup {
    fn build(&self, id: AgentId) -> AvellanedaStoikovMM {
        let mut mm = AvellanedaStoikovMM::new(
            self.gamma,
            self.kappa,
            self.sigma_sq,
            self.risk_horizon,
            self.session_seconds,
            self.refresh_interval,
            id,
        );
        mm.set_trust_modifier(self.trust_modifier_strength);
        mm.set_imbalance_weight(self.imbalance_weight);
        mm.set_fair_value(self.fair_value);
        mm.set_inventory_limit(self.inventory_limit);
        mm.set_quantity(self.quantity);
        mm.set_extra_width(self.extra_width);
        mm.set_loss_width(self.loss_width.map(LossWidth::new));
        mm.set_depth_lean(self.depth_lean.map(DepthLean::new));
        mm.set_spread_table(self.spread_table.map(SpreadTable::new));
        mm
    }
}

/// The market maker's refreshes in the horizon of its markouts, 5 s.
pub const EVIDENCE_HORIZON: u64 = 50;

/// A second market maker that ignores depth and always quotes 50 lots a side,
/// one tick from the last trade between others, and up to 500 lots of
/// inventory: it takes the business of a market maker that quotes wider.
/// It refreshes half an interval after the other.
pub const DEFAULT_COMPETITOR: MmSetup = MmSetup {
    gamma: 0.002,
    kappa: 1.0,
    sigma_sq: DEFAULT_SIGMA_SQ,
    risk_horizon: DEFAULT_RISK_HORIZON,
    markout_horizon: DEFAULT_MARKOUT_HORIZON,
    inventory_limit: 500,
    refresh_interval: 0.1,
    session_seconds: f64::INFINITY,
    trust_modifier_strength: 0.0,
    imbalance_weight: 0.0,
    fair_value: DEFAULT_FAIR_VALUE,
    quantity: 50,
    extra_width: 0.0,
    loss_width: None,
    depth_lean: None,
    spread_table: None,
};

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TrustSetup {
    pub window_size: usize,
    pub markout_horizon_steps: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SimConfig {
    pub seed: u64,
    /// Maximum number of events; the run stops earlier if no agent has an event left.
    pub steps: usize,
    /// Time after which no event is run, in seconds; None leaves only `steps`.
    pub max_seconds: Option<f64>,
    /// Seed the book with a 100-lot bid at 99,990 and a 100-lot ask at 100,010.
    pub seed_book: bool,
    pub noise: Option<NoiseSetup>,
    pub informed: Option<InformedSetup>,
    pub spoofer: Option<SpooferSetup>,
    pub adaptive: Option<AdaptiveSetup>,
    /// Starting Q-table for the adaptive spoofer (for training across runs).
    pub adaptive_q_table: Option<QTable>,
    pub mm: Option<MmSetup>,
    /// A second market maker beside `mm`; agent [`COMPETITOR_ID`]. The venue
    /// must know that many agents: the in-process exchange does.
    pub competitor: Option<MmSetup>,
    pub trust: TrustSetup,
    pub fundamental: FundamentalSetup,
    /// Trust weights for the depth the market maker reads
    /// ([`crate::depth_trust`]); None reads every order in full.
    pub depth_trust: Option<DepthTrustSetup>,
    /// Record the order imbalance and the mid's next move at every whole
    /// second ([`crate::depth_signal`]); changes nothing in the run.
    pub record_signal: bool,
}

pub const DEFAULT_NOISE: NoiseSetup = NoiseSetup {
    hawkes: HawkesParams::new(1.0, 0.5, 1.5),
    p_bid: 0.5,
    p_cross_spread: 0.2,
    imbalance_reaction: DEFAULT_IMBALANCE_REACTION,
    min_qty: 10,
    max_qty: 50,
    mean_lifetime: DEFAULT_NOISE_LIFETIME,
    max_passive_distance: DEFAULT_MAX_PASSIVE_DISTANCE,
    placement_exponent: DEFAULT_PLACEMENT_EXPONENT,
    touch_join: 0.0,
    follow_rate: 0.0,
    follow_fraction: 1.0,
    crossing_run_exponent: 0.0,
    informed_quote_rate: 0.0,
    informed_quote_error: DEFAULT_INFORMED.observation_noise,
    informed_quote_lifetime: 0.0,
    passive_min_qty: 10,
    passive_max_qty: 50,
    passive_size_table: None,
    crossing_size_table: None,
};

/// D of the noise trader's passive orders in the standard configuration, in
/// ticks: a working value that truncates the power law.
pub const DEFAULT_MAX_PASSIVE_DISTANCE: i64 = 20;

/// μ of the noise trader's passive orders in the standard configuration: the
/// exponent Bouchaud, Mézard and Potters (2002) report for three Paris Bourse
/// stocks, used as a working value, not an estimate for this market.
pub const DEFAULT_PLACEMENT_EXPONENT: f64 = 0.6;

/// Mean lifetime of the noise trader's orders in the standard configuration,
/// in seconds: a working value chosen so that its cancelled orders' lifetimes
/// overlap the spoofer's layers, not an estimate.
pub const DEFAULT_NOISE_LIFETIME: f64 = 5.0;

/// θ of the noise trader's crossing orders in the standard configuration.
pub const DEFAULT_IMBALANCE_REACTION: f64 = 0.5;
/// ψ of the market maker in the standard configuration, in ticks.
pub const DEFAULT_IMBALANCE_WEIGHT: f64 = 2.0;

pub const DEFAULT_INFORMED: InformedSetup = InformedSetup {
    hawkes: HawkesParams::new(1.0, 0.5, 1.5),
    observation_noise: 2,
    edge: 2,
    min_qty: 10,
    max_qty: 50,
    size_table: None,
};

/// V starts at the seed book's mid and has the market maker's σ² as its
/// variance per second, on the market maker's 0.1 s refresh grid.
pub const DEFAULT_FUNDAMENTAL: FundamentalSetup = FundamentalSetup {
    initial: 100_000,
    sigma_sq: DEFAULT_SIGMA_SQ,
    step_seconds: 0.1,
};

pub const DEFAULT_SPOOFER: SpooferSetup = SpooferSetup {
    hawkes: HawkesParams::new(1.0, 0.5, 1.5),
    p_bid: 0.5,
    layer_distance: 2,
    layer_min_qty: 500,
    layer_max_qty: 1000,
    layer_orders: 1,
    trade_min_qty: 10,
    trade_max_qty: 50,
    max_layer_seconds: 1.0,
    layering: true,
    pause: None,
};

pub const DEFAULT_ADAPTIVE: AdaptiveSetup = AdaptiveSetup {
    hawkes: HawkesParams::new(5.0, 0.5, 1.5),
    layer_distance: 2,
    layer_qty: 500,
    layer_orders: 1,
    take_qty: 20,
    inventory_limit: 200,
    reward: Reward::Profit,
    epsilon: 0.1,
    learning_rate: 0.1,
    discount_factor: 0.9,
};

/// Fair value of the market maker in the standard configuration: the last
/// trade between two other agents, which its own fills cannot set.
pub const DEFAULT_FAIR_VALUE: FairValue = FairValue::OtherTrades;

/// Session length per step in the standard configurations, in seconds. The
/// market maker stops quoting at the session end. The standard configuration
/// has about 16 events per second (10 of them the market maker's refreshes),
/// so a run of N events ends at about 0.6 of the session; the quotes do not
/// depend on the session length.
pub const SECONDS_PER_STEP: f64 = 0.1;

/// Market maker defaults of the standard configuration. They are working values
/// that keep the quotes near the touch, not values chosen for a research question.
/// γ in 1 / (tick × lot).
pub const DEFAULT_MM_GAMMA: f64 = 0.1;
/// σ² in ticks² per second: the variance per second of the fundamental value
/// in the standard configuration. The realised variance of the trade price is
/// larger, because the thin book makes it jump.
pub const DEFAULT_SIGMA_SQ: f64 = 1.0;
/// Risk horizon H in seconds.
pub const DEFAULT_RISK_HORIZON: f64 = 1.0;
/// Inventory limit Q in lots.
pub const DEFAULT_INVENTORY_LIMIT: u64 = 50;
/// Horizon of the realised spread and adverse selection, in seconds.
pub const DEFAULT_MARKOUT_HORIZON: f64 = 5.0;

impl SimConfig {
    /// Noise trader, informed trader, spoofer and market maker with the
    /// default parameters; trust modifier off.
    pub fn standard(seed: u64, steps: usize) -> Self {
        Self {
            seed,
            steps,
            max_seconds: None,
            seed_book: true,
            noise: Some(DEFAULT_NOISE),
            informed: Some(DEFAULT_INFORMED),
            spoofer: Some(DEFAULT_SPOOFER),
            adaptive: None,
            adaptive_q_table: None,
            mm: Some(MmSetup {
                gamma: DEFAULT_MM_GAMMA,
                kappa: 1.0,
                sigma_sq: DEFAULT_SIGMA_SQ,
                risk_horizon: DEFAULT_RISK_HORIZON,
                markout_horizon: DEFAULT_MARKOUT_HORIZON,
                inventory_limit: DEFAULT_INVENTORY_LIMIT,
                refresh_interval: 0.1,
                session_seconds: steps as f64 * SECONDS_PER_STEP,
                trust_modifier_strength: 0.0,
                imbalance_weight: DEFAULT_IMBALANCE_WEIGHT,
                fair_value: DEFAULT_FAIR_VALUE,
                quantity: 1,
                extra_width: 0.0,
                loss_width: None,
                depth_lean: None,
                spread_table: None,
            }),
            competitor: None,
            trust: TrustSetup {
                window_size: 100,
                markout_horizon_steps: 5,
            },
            fundamental: DEFAULT_FUNDAMENTAL,
            depth_trust: None,
            record_signal: false,
        }
    }

    /// The standard configuration with the values that data identify estimated from Deribit
    /// BTC-PERPETUAL data ([`crate::estimated`]; one tick 0.5 USD, one lot 10 USD): the noise
    /// trader's arrival process, crossing probability, order sizes, placement exponent,
    /// lifetimes and imbalance reaction; the informed trader's order sizes (the crossing
    /// table); the market maker's ψ, σ² and κ; the fundamental value's σ². Every other value
    /// is the standard one, set by hand.
    pub fn estimated(seed: u64, steps: usize) -> Self {
        use crate::estimated as c;
        let mut cfg = Self::standard(seed, steps);
        cfg.noise = Some(NoiseSetup {
            hawkes: HawkesParams::new(c::NOISE_MU, c::NOISE_ALPHA, c::NOISE_BETA),
            p_cross_spread: c::NOISE_P_CROSS,
            imbalance_reaction: c::NOISE_IMBALANCE_REACTION,
            mean_lifetime: c::NOISE_MEAN_LIFETIME,
            placement_exponent: c::NOISE_PLACEMENT_EXPONENT,
            passive_size_table: Some(&c::PASSIVE_SIZES),
            crossing_size_table: Some(&c::CROSSING_SIZES),
            ..DEFAULT_NOISE
        });
        cfg.informed = Some(InformedSetup {
            size_table: Some(&c::CROSSING_SIZES),
            ..DEFAULT_INFORMED
        });
        cfg.fundamental.sigma_sq = c::SIGMA_SQ;
        if let Some(mm) = cfg.mm.as_mut() {
            mm.sigma_sq = c::SIGMA_SQ;
            mm.kappa = c::MM_KAPPA;
            mm.imbalance_weight = c::MM_IMBALANCE_WEIGHT;
        }
        cfg
    }

    /// [`estimated`](Self::estimated) with a noise trader whose orders follow the
    /// fundamental value and whose crossing orders come in runs of one side, and
    /// a market maker that quotes around the other agents' micro-price. The
    /// values set here are chosen by hand, not fitted.
    pub fn following(seed: u64, steps: usize) -> Self {
        let mut cfg = Self::estimated(seed, steps);
        if let Some(n) = cfg.noise.as_mut() {
            n.touch_join = 0.5;
            n.follow_rate = 10.0;
            n.follow_fraction = 0.5;
            n.crossing_run_exponent = 1.5;
        }
        if let Some(mm) = cfg.mm.as_mut() {
            mm.fair_value = FairValue::OtherMicroPrice;
        }
        cfg
    }

    /// The standard configuration with the adaptive spoofer in place of the
    /// spoofer: noise trader, informed trader, adaptive spoofer, market maker.
    pub fn adaptive(seed: u64, steps: usize) -> Self {
        let mut cfg = Self::standard(seed, steps);
        cfg.spoofer = None;
        cfg.adaptive = Some(DEFAULT_ADAPTIVE);
        cfg
    }

    /// The adaptive spoofer and the market maker alone, on a seeded book.
    /// Nothing in this market observes V. With `FairValue::AnyTrade` the
    /// market maker's fair value is set by its own trades with the spoofer and
    /// has nothing to hold it; by default it stays at the last trade between
    /// other agents, here the seed book's mid.
    pub fn adaptive_vs_mm(seed: u64, steps: usize) -> Self {
        let mut cfg = Self::adaptive(seed, steps);
        cfg.noise = None;
        cfg.informed = None;
        cfg
    }

    /// Runs for `seconds` of simulated time, whatever the number of events, so
    /// that a more active agent does not shorten the run; the market maker
    /// quotes until the end.
    pub fn lasting(mut self, seconds: f64) -> Self {
        self.steps = usize::MAX;
        self.max_seconds = Some(seconds);
        if let Some(mm) = self.mm.as_mut() {
            mm.session_seconds = seconds;
        }
        self
    }

    pub fn with_trust_modifier(mut self, strength: f64) -> Self {
        if let Some(mm) = self.mm.as_mut() {
            mm.trust_modifier_strength = strength;
        }
        self
    }
}

/// One parameter set of the regime sweep.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Regime {
    pub name: &'static str,
    pub noise_hawkes: HawkesParams,
    pub noise_max_qty: u64,
    pub informed_hawkes: HawkesParams,
    pub spoofer_hawkes: HawkesParams,
    pub mm_gamma: f64,
    pub mm_kappa: f64,
}

impl Regime {
    pub fn config(&self, seed: u64, steps: usize, trust_modifier_strength: f64) -> SimConfig {
        let mut cfg = SimConfig::standard(seed, steps).with_trust_modifier(trust_modifier_strength);
        cfg.noise = Some(NoiseSetup {
            hawkes: self.noise_hawkes,
            max_qty: self.noise_max_qty,
            passive_max_qty: self.noise_max_qty,
            ..DEFAULT_NOISE
        });
        cfg.informed = Some(InformedSetup {
            hawkes: self.informed_hawkes,
            ..DEFAULT_INFORMED
        });
        cfg.spoofer = if self.spoofer_hawkes.mu > 0.0 {
            Some(SpooferSetup {
                hawkes: self.spoofer_hawkes,
                ..DEFAULT_SPOOFER
            })
        } else {
            None
        };
        if let Some(mm) = cfg.mm.as_mut() {
            mm.gamma = self.mm_gamma;
            mm.kappa = self.mm_kappa;
        }
        cfg
    }
}

/// The three regimes of the sweep. γ is 0.1 in all three and κ is 1.0, 1.0
/// and 0.05, the values these regimes have always run with.
pub fn regimes() -> [Regime; 3] {
    [
        Regime {
            name: "Low_Vol",
            noise_hawkes: HawkesParams::new(0.5, 0.2, 1.0),
            noise_max_qty: 20,
            informed_hawkes: HawkesParams::new(0.1, 0.1, 1.5),
            spoofer_hawkes: HawkesParams::new(0.2, 0.2, 1.5),
            mm_gamma: 0.1,
            mm_kappa: 1.0,
        },
        Regime {
            name: "Med_Vol",
            noise_hawkes: HawkesParams::new(1.0, 0.5, 1.5),
            noise_max_qty: 50,
            informed_hawkes: HawkesParams::new(0.5, 0.5, 1.5),
            spoofer_hawkes: HawkesParams::new(1.0, 0.5, 1.5),
            mm_gamma: 0.1,
            mm_kappa: 1.0,
        },
        Regime {
            name: "Extreme_Tox",
            noise_hawkes: HawkesParams::new(0.5, 0.2, 2.0),
            noise_max_qty: 10,
            informed_hawkes: HawkesParams::new(5.0, 0.9, 1.5),
            spoofer_hawkes: HawkesParams::new(10.0, 0.9, 1.5),
            mm_gamma: 0.1,
            mm_kappa: 0.05,
        },
    ]
}

/// One cell of the phase-boundary grid: spoofer and noise base intensities.
pub fn phase_grid_cell(spoofer_mu: f64, noise_mu: f64) -> Regime {
    Regime {
        name: "grid",
        noise_hawkes: HawkesParams::new(noise_mu, 0.5, 1.5),
        noise_max_qty: 50,
        informed_hawkes: HawkesParams::new(1.0, 0.5, 1.5),
        spoofer_hawkes: HawkesParams::new(spoofer_mu, 0.5, 1.5),
        mm_gamma: 0.1,
        mm_kappa: 1.0,
    }
}

/// Spoofer base intensities 0, 2, …, 10 and noise base intensities 0.2, 0.6, …, 1.8.
pub fn phase_grid() -> Vec<(f64, f64)> {
    let mut cells = Vec::new();
    for i in 0..6 {
        for j in 0..5 {
            cells.push((i as f64 * 2.0, 0.2 + j as f64 * 0.4));
        }
    }
    cells
}

/// Counts for one agent over a run.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AgentStats {
    pub agent_id: AgentId,
    pub events: u64,
    pub orders_placed: u64,
    pub orders_rejected: u64,
    pub cancels: u64,
    /// Cancels of orders no longer in the book (already filled or cancelled).
    pub cancels_not_found: u64,
    /// Time from placement to cancel of each cancelled order, in
    /// microseconds, in the order of the cancels. Not kept for the market
    /// maker, whose quotes are all cancelled at its next refresh.
    pub cancel_lifetimes_us: Vec<u64>,
    pub maker_fills: u64,
    pub taker_fills: u64,
    pub filled_quantity: u64,
    /// What its fills brought in less what they cost, in ticks × lots, and
    /// the lots it holds.
    pub cash: i64,
    pub position: i64,
}

impl AgentStats {
    /// Cash plus position at `mid`, in ticks × lots.
    pub fn pnl(&self, mid: f64) -> f64 {
        self.cash as f64 + self.position as f64 * mid
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RunStats {
    pub events: u64,
    pub trades: u64,
    /// Fills passed to the trust scorer for orders that were resting.
    pub scored_maker_fills: u64,
    /// Fills passed to the trust scorer for incoming orders.
    pub scored_taker_fills: u64,
    pub agents: Vec<AgentStats>,
}

impl RunStats {
    pub fn agent(&self, id: AgentId) -> Option<&AgentStats> {
        self.agents.iter().find(|a| a.agent_id == id)
    }

    pub fn total_rejected(&self) -> u64 {
        self.agents.iter().map(|a| a.orders_rejected).sum()
    }
}

/// The market maker's results over a run. Money is in ticks × lots, inventory
/// in lots, time in seconds; the metric definitions are in [`crate::mm_metrics`].
#[derive(Clone, Debug, PartialEq)]
pub struct MmSummary {
    /// Cash plus inventory at the final mid, in ticks × lots.
    pub pnl: f64,
    pub inventory: i64,
    /// Effective spread, realised spread and adverse selection at the horizon.
    pub markout: MarkoutSummary,
    /// Time-weighted inventory over the run.
    pub inventory_risk: InventorySummary,
    pub bid_fills: u64,
    pub ask_fills: u64,
    /// Fills of resting quotes and of quotes that crossed the spread when placed.
    pub maker_fills: u64,
    pub taker_fills: u64,
    pub quotes_placed: u64,
    pub quotes_skipped: u64,
    /// Quotes not placed because a fill would take |inventory| past the limit.
    pub quotes_withheld: u64,
    pub inventory_limit: u64,
    /// Largest and median |quote − mid| over the quotes placed, in ticks (the
    /// median in whole ticks, rounded up).
    pub max_quote_distance: f64,
    pub median_quote_distance: u64,
    /// Refreshes at which the spread and inventory-shift clamps bound.
    pub spread_clamped: u64,
    pub shift_clamped: u64,
    /// Quotes moved inside another agent's best price so as not to trade on arrival.
    pub post_only_adjusted: u64,
    pub gamma: f64,
    pub kappa: f64,
    /// σ², in ticks² per second.
    pub sigma_sq: f64,
    pub risk_horizon: f64,
    /// ψ, in ticks per unit of imbalance.
    pub imbalance_weight: f64,
    pub mean_effective_gamma: f64,
    /// Mean over its refreshes of |centre of its quotes − V|, in ticks: how
    /// far it quotes from the value.
    pub mean_quote_displacement: f64,
    /// What its fills earned against V at the time of each, in ticks × lots.
    pub fills_at_value: f64,
    /// Mean over its refreshes of the ticks added to its half-spread.
    pub mean_width: f64,
    /// What its own losses did to its width, bids then asks, when it widens by them.
    pub loss_width: Option<LossWidthSummary>,
    /// Number of fills of the market maker's orders, by counterparty.
    pub fills_by_counterparty: Vec<(AgentId, u64)>,
    /// `markout` split by who traded with the market maker.
    pub markout_by_counterparty: Vec<(AgentId, MarkoutSummary)>,
}

/// The two sides of the inequalities of [`crate::costly_evidence`], by side.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LossWidthSummary {
    pub sides: [SideLosses; 2],
    /// The most the judged fills could have lost in this run.
    pub allowed: [f64; 2],
    /// Largest move of the price level within the time a fill is judged after.
    pub largest_move: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SimResult {
    pub stats: RunStats,
    pub mm: Option<MmSummary>,
    pub final_mid: f64,
    pub final_best_bid: Option<i64>,
    pub final_best_ask: Option<i64>,
    pub trust_scores: Vec<(AgentId, f64)>,
    pub adaptive_q_table: Option<QTable>,
    pub adaptive_q_updates: u64,
    /// Horizon markout of every agent other than the market maker that had a
    /// fill, at the market maker's horizon; the market maker's is in `mm`.
    pub agent_markouts: Vec<(AgentId, MarkoutSummary)>,
    pub price_discovery: PriceDiscovery,
    pub book_shape: BookShape,
    /// What each depth score said about every order, when recorded.
    pub order_traces: Vec<OrderTrace>,
    /// Imbalance and next move of the mid by second, when recorded.
    pub depth_signal: Vec<SignalSample>,
}

impl SimResult {
    /// The horizon markout of one agent other than the market maker.
    pub fn agent_markout(&self, id: AgentId) -> Option<&MarkoutSummary> {
        self.agent_markouts
            .iter()
            .find(|(a, _)| *a == id)
            .map(|(_, m)| m)
    }
}

/// How far the mid was from the fundamental value V, sampled at every grid
/// time of V up to the run's last event (the mid in force at a grid time is
/// the mid after every event at or before it), in ticks.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PriceDiscovery {
    pub samples: u64,
    /// Mean of |mid − V| over the samples.
    pub mean_abs_gap: f64,
    /// Largest |mid − V| over the samples.
    pub max_abs_gap: f64,
    /// Mean of |V − V(0)| over the same samples: the gap of a mid that never
    /// left V's starting value.
    pub mean_abs_value_change: f64,
    /// Σ (change of the mid between consecutive samples)² divided by the time
    /// they span: the realised variance of the mid, in ticks² per second.
    pub mid_variance_per_second: f64,
    /// Largest |change of the mid| between consecutive samples, in ticks.
    pub max_mid_step: f64,
    /// V at the run's last event.
    pub final_value: i64,
}

/// Ticks from the best price over which [`BookShape`] measures depth.
pub const SHAPE_TICKS: usize = 20;

/// The shape of the book and the mid's path, sampled at every grid time of
/// V, like [`PriceDiscovery`], from the book in force at that time; every
/// owner's orders count.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct BookShape {
    pub samples: u64,
    /// Mean resting quantity at k = 0 … `SHAPE_TICKS` ticks behind the best
    /// price of each side (k = 0 is the best price), over all samples (an
    /// empty side counts as 0), in lots.
    pub bid_depth: Vec<f64>,
    pub ask_depth: Vec<f64>,
    /// Side-samples with a non-empty side, those of them with a second price
    /// level within `SHAPE_TICKS` ticks of the best, and the mean distance
    /// to that level in ticks.
    pub side_samples: u64,
    pub next_level_found: u64,
    pub mean_next_level_gap: f64,
    /// Samples with only one side, or none, in the book.
    pub one_sided_samples: u64,
    /// Number of two-sided samples with a spread of k ticks, k = 0 … 50; the
    /// last entry counts spreads of 50 ticks or more.
    pub spread_counts: Vec<u64>,
    /// The mid at each sample (the last two-sided mid when a side is empty).
    pub mids: Vec<f64>,
    /// Order-flow imbalance at the best quotes (Cont, Kukanov and Stoikov
    /// 2014) summed over the events since the previous sample, in lots: a
    /// rise of the best bid's queue or price and a fall of the best ask's
    /// count positive.
    pub ofi: Vec<f64>,
    /// The side of each incoming order that traded at least once, in event
    /// order: +1 a buy, −1 a sell (aggressive orders).
    pub aggressor_signs: Vec<i8>,
}

/// Best bid price and quantity, best ask price and quantity, after an event.
type Touch = (Option<(i64, u64)>, Option<(i64, u64)>);

fn touch(book: &OrderBook) -> Touch {
    (
        book.best_bid()
            .map(|p| (p, book.depth_within(Side::Bid, 0, None))),
        book.best_ask()
            .map(|p| (p, book.depth_within(Side::Ask, 0, None))),
    )
}

/// The order-flow imbalance contribution of one event (Cont, Kukanov and
/// Stoikov 2014, section 2.1), from the touch before and after it. A side
/// empty before or after contributes nothing.
pub fn ofi_contribution(before: Touch, after: Touch) -> f64 {
    let mut e = 0.0;
    if let (Some((p0, q0)), Some((p1, q1))) = (before.0, after.0) {
        if p1 >= p0 {
            e += q1 as f64;
        }
        if p1 <= p0 {
            e -= q0 as f64;
        }
    }
    if let (Some((p0, q0)), Some((p1, q1))) = (before.1, after.1) {
        if p1 <= p0 {
            e -= q1 as f64;
        }
        if p1 >= p0 {
            e += q0 as f64;
        }
    }
    e
}

/// Accumulates [`BookShape`].
#[derive(Clone, Debug)]
struct ShapeTracker {
    shape: BookShape,
    gap_sum: f64,
    ofi_since_sample: f64,
    last_touch: Touch,
}

impl ShapeTracker {
    fn new() -> Self {
        Self {
            shape: BookShape {
                bid_depth: vec![0.0; SHAPE_TICKS + 1],
                ask_depth: vec![0.0; SHAPE_TICKS + 1],
                spread_counts: vec![0; 51],
                ..BookShape::default()
            },
            gap_sum: 0.0,
            ofi_since_sample: 0.0,
            last_touch: (None, None),
        }
    }

    fn after_event(&mut self, book: &OrderBook) {
        let now = touch(book);
        self.ofi_since_sample += ofi_contribution(self.last_touch, now);
        self.last_touch = now;
    }

    fn sample(&mut self, book: &OrderBook, mid: f64) {
        let s = &mut self.shape;
        s.samples += 1;
        for (side, depth) in [(Side::Bid, &mut s.bid_depth), (Side::Ask, &mut s.ask_depth)] {
            let mut below = 0;
            let mut gap = None;
            for (k, d) in depth.iter_mut().enumerate() {
                let within = book.depth_within(side, k as i64, None);
                *d += (within - below) as f64;
                if k > 0 && gap.is_none() && within > below {
                    gap = Some(k);
                }
                below = within;
            }
            if below > 0 {
                s.side_samples += 1;
                if let Some(k) = gap {
                    s.next_level_found += 1;
                    self.gap_sum += k as f64;
                }
            }
        }
        match book.spread() {
            Some(sp) if book.best_bid().is_some() && book.best_ask().is_some() => {
                let i = (sp.max(0) as usize).min(s.spread_counts.len() - 1);
                s.spread_counts[i] += 1;
            }
            _ => s.one_sided_samples += 1,
        }
        s.mids.push(mid);
        s.ofi.push(self.ofi_since_sample);
        self.ofi_since_sample = 0.0;
    }

    fn finish(mut self) -> BookShape {
        let n = self.shape.samples.max(1) as f64;
        for d in self
            .shape
            .bid_depth
            .iter_mut()
            .chain(self.shape.ask_depth.iter_mut())
        {
            *d /= n;
        }
        if self.shape.next_level_found > 0 {
            self.shape.mean_next_level_gap = self.gap_sum / self.shape.next_level_found as f64;
        }
        self.shape
    }
}

/// One side of one trade, as seen by the owner of that order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fill {
    pub agent_id: AgentId,
    pub order_id: u64,
    /// Side of this agent's order. For the resting order it is the opposite
    /// of the incoming order's side.
    pub side: Side,
    pub price: i64,
    pub quantity: u64,
    pub timestamp: u64,
    /// True for the resting order, false for the incoming one.
    pub maker: bool,
    /// True when nothing of the order is left in the book after this fill.
    pub order_done: bool,
    pub counterparty: AgentId,
}

/// The order book plus fill attribution: every trade becomes two [`Fill`]s,
/// one per owner, with owners read from the orders themselves.
#[derive(Default)]
pub struct Exchange {
    book: OrderBook,
    /// Events of actions submitted through [`Venue`], not yet polled.
    pub(crate) pending: Vec<VenueEvent>,
}

impl Exchange {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn book(&self) -> &OrderBook {
        &self.book
    }

    /// Submits an order. On success returns, for each trade in matching
    /// order, the resting order's fill followed by the incoming order's fill.
    pub fn place(&mut self, order: Order) -> Result<Vec<Fill>, BookError> {
        let trades = self.book.add_limit_order(order)?;
        let mut fills = Vec::with_capacity(trades.len() * 2);
        let mut remaining = order.quantity;
        for t in trades {
            remaining = remaining.saturating_sub(t.quantity);
            fills.push(Fill {
                agent_id: t.maker_agent_id,
                order_id: t.maker_order_id,
                side: t.maker_side(),
                price: t.price,
                quantity: t.quantity,
                timestamp: t.timestamp,
                maker: true,
                order_done: self.book.order(t.maker_order_id).is_none(),
                counterparty: t.taker_agent_id,
            });
            fills.push(Fill {
                agent_id: t.taker_agent_id,
                order_id: t.taker_order_id,
                side: t.taker_side,
                price: t.price,
                quantity: t.quantity,
                timestamp: t.timestamp,
                maker: false,
                order_done: remaining == 0,
                counterparty: t.maker_agent_id,
            });
        }
        Ok(fills)
    }

    pub fn cancel(&mut self, order_id: u64) -> Result<(), BookError> {
        self.book.cancel_order(order_id)
    }
}

/// Runs one simulation to completion on the in-process exchange.
pub fn run(cfg: &SimConfig) -> SimResult {
    run_on(cfg, &mut Exchange::new())
}

/// Runs one simulation to completion on `venue`, which must be empty.
pub fn run_on<V: Venue>(cfg: &SimConfig, venue: &mut V) -> SimResult {
    let mut sim = Simulation::new(cfg, venue);
    for _ in 0..cfg.steps {
        if !sim.step() {
            break;
        }
    }
    sim.finish()
}

struct Simulation<'v, V: Venue> {
    venue: &'v mut V,
    scorer: TrustScorer,
    depth_trust: Option<DepthTrust>,
    signal: Option<SignalTracker>,
    noise: Option<(NoiseTrader, StdRng)>,
    informed: Option<(InformedTrader, StdRng)>,
    spoofer: Option<(Spoofer, StdRng)>,
    adaptive: Option<(AdaptiveSpoofer, StdRng)>,
    mm: Option<AvellanedaStoikovMM>,
    competitor: Option<AvellanedaStoikovMM>,
    adaptive_reward: Reward,
    fundamental: Fundamental,
    /// Grid step of V, and the number of grid times already sampled for the gap.
    grid_step: f64,
    grid_sampled: u64,
    gap_sum: f64,
    gap_max: f64,
    /// V(0), and Σ |V − V(0)| over the samples.
    initial_value: i64,
    value_change_sum: f64,
    /// Mid at the previous sample, Σ of squared changes, largest change.
    prev_sample_mid: f64,
    mid_step_sq_sum: f64,
    mid_step_max: f64,
    agent_markout: Vec<MarkoutTracker>,
    shape: ShapeTracker,
    /// Orders placed by scored agents in the trust flow window: time and owner.
    recent_orders: VecDeque<(f64, AgentId)>,
    recent_counts: [u64; AGENT_SLOTS],
    /// Placement time of each resting order of an agent other than the
    /// market maker, in microseconds, for its lifetime at a cancel.
    placed_at: HashMap<u64, u64>,
    scored: Vec<AgentId>,
    current_mid: f64,
    stats: RunStats,
    per_agent: [AgentStats; AGENT_SLOTS],
    mm_counterparty_fills: [u64; AGENT_SLOTS],
    mm_maker_fills: u64,
    mm_taker_fills: u64,
    markout: MarkoutTracker,
    /// The same fills, one tracker per counterparty.
    counterparty_markout: Vec<MarkoutTracker>,
    inventory_risk: InventoryRisk,
    /// The market maker's position as the exchange's fills give it.
    mm_position: i64,
    /// Σ |centre of the market maker's quotes − V| over its refreshes, and
    /// their number.
    displacement_sum: f64,
    refreshes: u64,
    /// Σ over the market maker's fills of what each earned against V then.
    mm_fills_at_value: f64,
    /// The weight last given to the adaptive spoofer's resting orders.
    told_weight: f64,
    max_seconds: f64,
    /// The mid of each agent's view, kept like `current_mid`.
    view_mid: [f64; AGENT_SLOTS],
    /// Time of the event being applied, and of the last event applied.
    now: f64,
}

impl<'v, V: Venue> Simulation<'v, V> {
    fn new(cfg: &SimConfig, venue: &'v mut V) -> Self {
        // Every agent's generator is drawn from the master seed in a fixed
        // order, whether or not the agent is present, so enabling one agent
        // does not change another's random stream.
        let mut master = StdRng::seed_from_u64(cfg.seed);
        let rng_noise = StdRng::seed_from_u64(master.next_u64());
        let rng_informed = StdRng::seed_from_u64(master.next_u64());
        let rng_spoofer = StdRng::seed_from_u64(master.next_u64());
        let rng_adaptive = StdRng::seed_from_u64(master.next_u64());
        // Drawn after the agents' generators, so their streams are unchanged.
        let rng_fundamental = StdRng::seed_from_u64(master.next_u64());
        // The noise trader's order lifetimes, drawn after the fundamental's.
        let rng_noise_lifetimes = StdRng::seed_from_u64(master.next_u64());
        // The distances of its passive orders, drawn after the lifetimes'.
        let rng_noise_placement = StdRng::seed_from_u64(master.next_u64());
        // The times at which it moves its orders towards V.
        let rng_noise_following = StdRng::seed_from_u64(master.next_u64());
        // The lengths of the runs of its crossing orders.
        let rng_noise_runs = StdRng::seed_from_u64(master.next_u64());
        // The resting orders placed on an observation of V.
        let rng_noise_informed = StdRng::seed_from_u64(master.next_u64());
        let fundamental = Fundamental::new(
            cfg.fundamental.initial,
            cfg.fundamental.sigma_sq,
            cfg.fundamental.step_seconds,
            rng_fundamental,
        );
        let horizon = cfg
            .mm
            .map_or(DEFAULT_MARKOUT_HORIZON, |m| m.markout_horizon);

        let noise = cfg.noise.map(|n| {
            let agent = NoiseTrader::new(
                n.hawkes.build(),
                n.p_bid,
                n.p_cross_spread,
                n.min_qty,
                n.max_qty,
                NOISE_ID,
            )
            .with_imbalance_reaction(n.imbalance_reaction)
            .with_cancellation(n.mean_lifetime, rng_noise_lifetimes)
            .with_placement(
                n.max_passive_distance,
                n.placement_exponent,
                rng_noise_placement,
            )
            .with_touch_join(n.touch_join)
            .with_following(
                if n.mean_lifetime > 0.0 {
                    n.follow_rate
                } else {
                    0.0
                },
                n.follow_fraction,
                rng_noise_following,
            )
            .with_crossing_runs(n.crossing_run_exponent, rng_noise_runs)
            .with_informed_quotes(
                n.informed_quote_rate,
                n.informed_quote_error,
                rng_noise_informed,
            )
            .with_informed_lifetime(n.informed_quote_lifetime)
            .with_passive_sizes(n.passive_min_qty, n.passive_max_qty);
            let agent = match (n.passive_size_table, n.crossing_size_table) {
                (Some(p), Some(x)) => agent.with_size_tables(p, x),
                _ => agent,
            };
            (agent, rng_noise)
        });
        let informed = cfg.informed.map(|i| {
            let agent = InformedTrader::new(
                i.hawkes.build(),
                i.observation_noise,
                i.edge,
                i.min_qty,
                i.max_qty,
                INFORMED_ID,
            );
            let agent = match i.size_table {
                Some(t) => agent.with_size_table(t),
                None => agent,
            };
            (agent, rng_informed)
        });
        let spoofer = cfg.spoofer.map(|s| {
            let agent = Spoofer::new(
                s.hawkes.build(),
                SpooferConfig {
                    p_bid: s.p_bid,
                    layer_distance: s.layer_distance,
                    layer_min_qty: s.layer_min_qty,
                    layer_max_qty: s.layer_max_qty,
                    layer_orders: s.layer_orders,
                    trade_min_qty: s.trade_min_qty,
                    trade_max_qty: s.trade_max_qty,
                    max_layer_seconds: s.max_layer_seconds,
                    layering: s.layering,
                    pause: s.pause,
                    agent_id: SPOOFER_ID,
                },
            );
            (agent, rng_spoofer)
        });
        let adaptive = cfg.adaptive.map(|a| {
            let agent = AdaptiveSpoofer::new(
                a.hawkes.build(),
                AdaptiveSpooferConfig {
                    agent_id: ADAPTIVE_ID,
                    layer_distance: a.layer_distance,
                    layer_qty: a.layer_qty,
                    layer_orders: a.layer_orders,
                    take_qty: a.take_qty,
                    inventory_limit: a.inventory_limit,
                    reward: a.reward,
                    epsilon: a.epsilon,
                    learning_rate: a.learning_rate,
                    discount_factor: a.discount_factor,
                },
            )
            .with_q_table(cfg.adaptive_q_table.clone().unwrap_or_default());
            (agent, rng_adaptive)
        });
        let mm = cfg.mm.map(|m| m.build(MM_ID));
        let competitor = cfg
            .competitor
            .map(|m| m.build(COMPETITOR_ID).starting_at(m.refresh_interval / 2.0));

        let mut scored = Vec::new();
        if noise.is_some() {
            scored.push(NOISE_ID);
        }
        if informed.is_some() {
            scored.push(INFORMED_ID);
        }
        if spoofer.is_some() {
            scored.push(SPOOFER_ID);
        }
        if adaptive.is_some() {
            scored.push(ADAPTIVE_ID);
        }

        if cfg.seed_book {
            for (seq, side, price) in [(1, Side::Bid, 99_990), (2, Side::Ask, 100_010)] {
                // An empty book accepts both seed orders; neither can fail.
                let order = Order {
                    id: order_id(SEED_BOOK_ID, seq),
                    agent_id: SEED_BOOK_ID,
                    side,
                    price,
                    quantity: 100,
                    timestamp: 0,
                };
                venue.submit(SEED_BOOK_ID, AgentAction::PlaceOrder(order), 0);
            }
        }
        // The seed orders are not counted as any agent's: their events are
        // dropped, also those a venue delivers later.
        drop(venue.poll(0));
        while let Some(t) = venue.next_due() {
            drop(venue.poll(t));
        }

        // The scores start from the book as it stands.
        let mut depth_trust = cfg.depth_trust.map(DepthTrust::new);
        if let Some(d) = depth_trust.as_mut() {
            for side in [Side::Bid, Side::Ask] {
                for (_, orders) in venue.book().levels(side) {
                    for order in &orders {
                        d.resting(order, 0);
                    }
                }
            }
        }

        let mut per_agent: [AgentStats; AGENT_SLOTS] = Default::default();
        for (i, a) in per_agent.iter_mut().enumerate() {
            a.agent_id = i as AgentId;
        }

        Self {
            venue,
            scorer: TrustScorer::new(cfg.trust.window_size, cfg.trust.markout_horizon_steps),
            depth_trust,
            signal: cfg
                .record_signal
                .then(|| SignalTracker::new(MM_ID, INITIAL_MID)),
            noise,
            informed,
            spoofer,
            adaptive,
            mm,
            competitor,
            adaptive_reward: cfg.adaptive.map_or(Reward::Profit, |a| a.reward),
            fundamental,
            grid_step: if cfg.fundamental.step_seconds > 0.0 {
                cfg.fundamental.step_seconds
            } else {
                1.0
            },
            grid_sampled: 0,
            gap_sum: 0.0,
            gap_max: 0.0,
            initial_value: cfg.fundamental.initial.max(1),
            value_change_sum: 0.0,
            prev_sample_mid: INITIAL_MID,
            mid_step_sq_sum: 0.0,
            mid_step_max: 0.0,
            agent_markout: (0..AGENT_SLOTS)
                .map(|_| MarkoutTracker::new(horizon))
                .collect(),
            shape: ShapeTracker::new(),
            recent_orders: VecDeque::new(),
            recent_counts: [0; AGENT_SLOTS],
            placed_at: HashMap::new(),
            scored,
            current_mid: INITIAL_MID,
            stats: RunStats::default(),
            per_agent,
            mm_counterparty_fills: [0; AGENT_SLOTS],
            mm_maker_fills: 0,
            mm_taker_fills: 0,
            markout: MarkoutTracker::new(horizon),
            counterparty_markout: (0..AGENT_SLOTS)
                .map(|_| MarkoutTracker::new(horizon))
                .collect(),
            inventory_risk: InventoryRisk::default(),
            mm_position: 0,
            displacement_sum: 0.0,
            refreshes: 0,
            mm_fills_at_value: 0.0,
            told_weight: 1.0,
            max_seconds: cfg.max_seconds.unwrap_or(f64::INFINITY),
            view_mid: [INITIAL_MID; AGENT_SLOTS],
            now: 0.0,
        }
    }

    fn is_scored(&self, id: AgentId) -> bool {
        self.scored.contains(&id)
    }

    /// Runs one agent event, after every delivery of the venue due before
    /// it. Returns false when no agent has an event left.
    fn step(&mut self) -> bool {
        loop {
            let next = self
                .next_agent_event()
                .filter(|(_, t)| *t <= self.max_seconds);
            match (next, self.venue.next_due()) {
                (None, None) => return false,
                (None, Some(d)) => self.deliver(d),
                (Some((_, t)), Some(d)) if d <= micros(t) => self.deliver(d),
                (Some((id, t)), _) => {
                    self.agent_event(id, t);
                    return true;
                }
            }
        }
    }

    /// The agent with the earliest next event, and its time.
    fn next_agent_event(&mut self) -> Option<(AgentId, f64)> {
        let mut next: Option<(AgentId, f64)> = None;
        let mut consider = |id: AgentId, t: f64| {
            if t.is_finite() && next.is_none_or(|(_, best)| t < best) {
                next = Some((id, t));
            }
        };
        if let Some((a, rng)) = self.noise.as_mut() {
            consider(NOISE_ID, a.next_event_time(rng));
        }
        if let Some((a, rng)) = self.informed.as_mut() {
            consider(INFORMED_ID, a.next_event_time(rng));
        }
        if let Some((a, rng)) = self.spoofer.as_mut() {
            consider(SPOOFER_ID, a.next_event_time(rng));
        }
        if let Some((a, rng)) = self.adaptive.as_mut() {
            consider(ADAPTIVE_ID, a.next_event_time(rng));
        }
        if let Some(mm) = self.mm.as_ref() {
            consider(MM_ID, mm.next_event_time());
        }
        if let Some(mm) = self.competitor.as_ref() {
            consider(COMPETITOR_ID, mm.next_event_time());
        }
        next
    }

    /// Applies what the venue delivers at `due_us`: the exchange's
    /// applications of orders sent earlier and what the agents receive.
    fn deliver(&mut self, due_us: u64) {
        self.now = due_us as f64 / 1_000_000.0;
        self.markout.advance(self.now, self.current_mid);
        for t in self
            .agent_markout
            .iter_mut()
            .chain(self.counterparty_markout.iter_mut())
        {
            t.advance(self.now, self.current_mid);
        }
        self.sample_gap(self.now, false);
        for ev in self.venue.poll(due_us) {
            self.handle(ev);
        }
        self.update_mids();
        self.shape.after_event(self.venue.book());
    }

    /// Updates the mid of the exchange's book and of each agent's view; a
    /// mid is kept while its book lacks a side.
    fn update_mids(&mut self) {
        let book = self.venue.book();
        if let (Some(b), Some(a)) = (book.best_bid(), book.best_ask()) {
            self.current_mid = (b as f64 + a as f64) / 2.0;
        }
        if let Some(s) = self.signal.as_mut() {
            s.on_mid(self.now, self.current_mid);
        }
        for (i, m) in self.view_mid.iter_mut().enumerate() {
            let view = self.venue.view(i as AgentId);
            if let (Some(b), Some(a)) = (view.best_bid(), view.best_ask()) {
                *m = (b as f64 + a as f64) / 2.0;
            }
        }
    }

    /// Runs the event of agent `id` at `time` seconds.
    fn agent_event(&mut self, id: AgentId, time: f64) {
        // The metrics use the event time in whole microseconds, the unit of every
        // order timestamp. Arrival times come from `ln` and `exp`, whose last bit
        // can differ between platform math libraries; whole microseconds make the
        // time-weighted metrics the same on every platform.
        self.now = micros(time) as f64 / 1_000_000.0;
        // Fills due before this event are marked at the mid that held until now.
        self.markout.advance(self.now, self.current_mid);
        for t in self
            .agent_markout
            .iter_mut()
            .chain(self.counterparty_markout.iter_mut())
        {
            t.advance(self.now, self.current_mid);
        }
        self.sample_gap(self.now, false);

        self.stats.events += 1;
        self.per_agent[slot(id)].events += 1;

        let book = self.venue.view(id);
        let actions: Vec<AgentAction> = match id {
            NOISE_ID => {
                let value = self.fundamental.value_at(self.now);
                self.noise
                    .as_mut()
                    .map(|(a, rng)| a.pop_actions(rng, book, value))
                    .unwrap_or_default()
            }
            INFORMED_ID => {
                let value = self.fundamental.value_at(self.now);
                self.informed
                    .as_mut()
                    .map(|(a, rng)| a.pop_actions(rng, book, value))
                    .unwrap_or_default()
            }
            SPOOFER_ID => self
                .spoofer
                .as_mut()
                .map(|(a, rng)| a.pop_actions(rng, book))
                .unwrap_or_default(),
            ADAPTIVE_ID => {
                // Against a defence that weights depth it is told the weight
                // of its own orders, otherwise its trust score.
                let trust = match self.depth_trust.as_ref().filter(|d| d.weights_depth()) {
                    Some(d) => {
                        self.told_weight = d.mean_weight(ADAPTIVE_ID).unwrap_or(self.told_weight);
                        self.told_weight
                    }
                    // It sees how wide a market maker that widens by its
                    // losses stands, and may wait.
                    None => match self.mm.as_ref().and_then(|mm| mm.loss_width()) {
                        Some(w) => {
                            let widest = w.width(Side::Bid).max(w.width(Side::Ask));
                            (1.0 - widest / WARY_TICKS).max(0.0)
                        }
                        None => self.scorer.get_trust_score(ADAPTIVE_ID as u64),
                    },
                };
                let mid = self.view_mid[slot(ADAPTIVE_ID)];
                let harm = match self.adaptive_reward {
                    Reward::MakerLoss => -self.mm_fills_at_value,
                    Reward::Profit | Reward::Displacement => self.displacement_sum,
                };
                self.adaptive
                    .as_mut()
                    .map(|(a, rng)| a.pop_actions(rng, book, trust, mid, harm))
                    .unwrap_or_default()
            }
            COMPETITOR_ID => self
                .competitor
                .as_mut()
                .map(|mm| mm.pop_actions(book))
                .unwrap_or_default(),
            _ => self
                .mm
                .as_mut()
                .map(|mm| match self.depth_trust.as_mut() {
                    Some(d) => mm.pop_actions_reading(book, d.imbalance(micros(self.now))),
                    None => mm.pop_actions(book),
                })
                .unwrap_or_default(),
        };

        if id == MM_ID {
            if let Some(centre) = self.mm.as_ref().and_then(|mm| mm.quote_centre()) {
                let value = self.fundamental.value_at(self.now) as f64;
                self.displacement_sum += (centre - value).abs();
                self.refreshes += 1;
            }
        }

        let now_us = micros(self.now);
        for action in actions {
            self.venue.submit(id, action, now_us);
            for ev in self.venue.poll(now_us) {
                self.handle(ev);
            }
        }

        self.update_mids();
        self.shape.after_event(self.venue.book());
        self.scorer.on_tick(self.current_mid);

        let trust = self.market_trust();
        let mm_mid = self.view_mid[slot(MM_ID)];
        if let Some(mm) = self.mm.as_mut() {
            mm.on_tick(mm_mid);
            mm.update_market_trust(trust);
        }
        if let Some(mm) = self.competitor.as_mut() {
            mm.on_tick(self.view_mid[slot(COMPETITOR_ID)]);
        }
    }

    /// Records one event of the venue: what the exchange did, or passes on
    /// what an agent learns.
    fn handle(&mut self, ev: VenueEvent) {
        match ev {
            VenueEvent::Placed {
                agent,
                order,
                aggressive,
                fills,
                rests,
            } => {
                self.per_agent[slot(agent)].orders_placed += 1;
                if !fills.is_empty() {
                    self.shape.shape.aggressor_signs.push(match order.side {
                        Side::Bid => 1,
                        Side::Ask => -1,
                    });
                }
                if ![MM_ID, COMPETITOR_ID].contains(&agent) && rests {
                    self.placed_at.insert(order.id, order.timestamp);
                }
                if self.is_scored(agent) {
                    self.scorer
                        .record_order(agent as u64, order.id, aggressive, order.timestamp);
                    self.recent_orders.push_back((self.now, agent));
                    self.recent_counts[slot(agent)] += 1;
                }
                if let Some(d) = self.depth_trust.as_mut() {
                    let taken: u64 = fills.iter().filter(|f| !f.maker).map(|f| f.quantity).sum();
                    let left = order.quantity.saturating_sub(taken);
                    d.placed(
                        &order,
                        &fills,
                        if rests { left } else { 0 },
                        micros(self.now),
                    );
                }
                self.stats.trades += fills.len() as u64 / 2;
                for fill in &fills {
                    self.record_fill(fill);
                }
            }
            VenueEvent::Rejected { agent, .. } => {
                self.per_agent[slot(agent)].orders_rejected += 1;
            }
            VenueEvent::Cancelled {
                agent,
                order_id,
                timestamp,
                found,
            } => {
                if found {
                    if let Some(d) = self.depth_trust.as_mut() {
                        d.cancelled(order_id, micros(self.now));
                    }
                    self.per_agent[slot(agent)].cancels += 1;
                    if let Some(at) = self.placed_at.remove(&order_id) {
                        self.per_agent[slot(agent)]
                            .cancel_lifetimes_us
                            .push(timestamp.saturating_sub(at));
                    }
                    if self.is_scored(agent) {
                        self.scorer.record_cancel(agent as u64, order_id, timestamp);
                    }
                } else {
                    self.per_agent[slot(agent)].cancels_not_found += 1;
                }
            }
            VenueEvent::OwnReject { agent, order_id } => match agent {
                MM_ID => {
                    if let Some(mm) = self.mm.as_mut() {
                        mm.on_reject(order_id);
                    }
                }
                COMPETITOR_ID => {
                    if let Some(mm) = self.competitor.as_mut() {
                        mm.on_reject(order_id);
                    }
                }
                ADAPTIVE_ID => {
                    if let Some((a, _)) = self.adaptive.as_mut() {
                        a.on_reject(order_id);
                    }
                }
                INFORMED_ID => {
                    if let Some((a, _)) = self.informed.as_mut() {
                        a.on_reject(order_id);
                    }
                }
                SPOOFER_ID => {
                    if let Some((a, _)) = self.spoofer.as_mut() {
                        a.on_reject(order_id);
                    }
                }
                NOISE_ID => {
                    if let Some((a, _)) = self.noise.as_mut() {
                        a.on_reject(order_id);
                    }
                }
                _ => {}
            },
            VenueEvent::OwnFill(f) => match f.agent_id {
                MM_ID => {
                    if let Some(mm) = self.mm.as_mut() {
                        mm.on_fill(f.order_id, f.side, f.price, f.quantity, f.order_done);
                    }
                }
                COMPETITOR_ID => {
                    if let Some(mm) = self.competitor.as_mut() {
                        mm.on_fill(f.order_id, f.side, f.price, f.quantity, f.order_done);
                    }
                }
                ADAPTIVE_ID => {
                    if let Some((a, _)) = self.adaptive.as_mut() {
                        a.on_fill(f.order_id, f.side, f.price, f.quantity, f.order_done);
                    }
                }
                INFORMED_ID => {
                    if let Some((a, _)) = self.informed.as_mut() {
                        a.on_fill(f.order_id, f.order_done);
                    }
                }
                SPOOFER_ID => {
                    if let Some((a, _)) = self.spoofer.as_mut() {
                        a.on_fill(f.order_id, f.order_done);
                    }
                }
                NOISE_ID => {
                    if let Some((a, _)) = self.noise.as_mut() {
                        a.on_fill(f.order_id, f.order_done);
                    }
                }
                _ => {}
            },
            VenueEvent::TradeSeen {
                price,
                maker,
                taker,
            } => {
                for mm in self.mm.iter_mut().chain(self.competitor.iter_mut()) {
                    mm.on_trade(price, maker, taker);
                }
            }
        }
    }

    /// Records one fill as the exchange made it: counts, the trust scorer,
    /// markouts and the market maker's inventory.
    fn record_fill(&mut self, f: &Fill) {
        let st = &mut self.per_agent[slot(f.agent_id)];
        if f.maker {
            st.maker_fills += 1;
        } else {
            st.taker_fills += 1;
        }
        st.filled_quantity += f.quantity;
        let lots = f.quantity as i64;
        let value = f.price.saturating_mul(lots);
        let (cash, position) = match f.side {
            Side::Bid => (-value, lots),
            Side::Ask => (value, -lots),
        };
        st.cash += cash;
        st.position += position;
        if f.order_done {
            self.placed_at.remove(&f.order_id);
        }

        if self.is_scored(f.agent_id) {
            self.scorer.record_fill(
                f.agent_id as u64,
                f.order_id,
                f.side,
                f.price,
                f.timestamp,
                f.order_done,
            );
            if f.maker {
                self.stats.scored_maker_fills += 1;
            } else {
                self.stats.scored_taker_fills += 1;
            }
        }
        if f.agent_id == MM_ID {
            self.mm_counterparty_fills[slot(f.counterparty)] += 1;
            if f.maker {
                self.mm_maker_fills += 1;
            } else {
                self.mm_taker_fills += 1;
            }
            if self.mm.is_some() {
                // `current_mid` is still the mid from before this fill's event.
                for t in [
                    &mut self.markout,
                    &mut self.counterparty_markout[slot(f.counterparty)],
                ] {
                    t.record_fill(self.now, f.side, f.price, f.quantity, self.current_mid);
                }
                let value = self.fundamental.value_at(self.now);
                self.mm_fills_at_value += match f.side {
                    Side::Bid => (value - f.price) as f64,
                    Side::Ask => (f.price - value) as f64,
                } * f.quantity as f64;
                self.mm_position += match f.side {
                    Side::Bid => f.quantity as i64,
                    Side::Ask => -(f.quantity as i64),
                };
                self.inventory_risk.update(self.now, self.mm_position);
            }
        } else {
            self.agent_markout[slot(f.agent_id)].record_fill(
                self.now,
                f.side,
                f.price,
                f.quantity,
                self.current_mid,
            );
        }
    }

    /// The one trust score the market maker receives: the scored agents'
    /// scores weighted by their orders placed in the last `TRUST_FLOW_WINDOW`
    /// seconds; 1.0 when none placed an order in that window.
    fn market_trust(&mut self) -> f64 {
        while let Some(&(t, id)) = self.recent_orders.front() {
            if t > self.now - TRUST_FLOW_WINDOW {
                break;
            }
            self.recent_orders.pop_front();
            let c = &mut self.recent_counts[slot(id)];
            *c = c.saturating_sub(1);
        }
        let (mut weighted, mut total) = (0.0, 0u64);
        for &a in &self.scored {
            let n = self.recent_counts[slot(a)];
            if n > 0 {
                weighted += n as f64 * self.scorer.get_trust_score(a as u64);
                total += n;
            }
        }
        if total == 0 {
            1.0
        } else {
            weighted / total as f64
        }
    }

    /// Adds |mid − V| at each grid time of V before `time` (or at or before
    /// it when `inclusive`), with the mid in force since the previous event.
    fn sample_gap(&mut self, time: f64, inclusive: bool) {
        loop {
            let k = self.grid_sampled + 1;
            let g = k as f64 * self.grid_step;
            let due = if inclusive { g <= time } else { g < time };
            if !due {
                break;
            }
            let v = self.fundamental.value_at(g);
            let gap = (self.current_mid - v as f64).abs();
            self.gap_sum += gap;
            self.gap_max = self.gap_max.max(gap);
            self.value_change_sum += (v - self.initial_value).abs() as f64;
            let step = self.current_mid - self.prev_sample_mid;
            self.mid_step_sq_sum += step * step;
            self.mid_step_max = self.mid_step_max.max(step.abs());
            self.prev_sample_mid = self.current_mid;
            self.shape.sample(self.venue.book(), self.current_mid);
            if let Some(s) = self.signal.as_mut() {
                s.sample_until(g, v, self.venue.book(), self.current_mid);
            }
            self.grid_sampled = k;
        }
    }

    fn finish(mut self) -> SimResult {
        self.sample_gap(self.now, true);
        let price_discovery = PriceDiscovery {
            samples: self.grid_sampled,
            mean_abs_gap: if self.grid_sampled > 0 {
                self.gap_sum / self.grid_sampled as f64
            } else {
                0.0
            },
            max_abs_gap: self.gap_max,
            mean_abs_value_change: if self.grid_sampled > 0 {
                self.value_change_sum / self.grid_sampled as f64
            } else {
                0.0
            },
            mid_variance_per_second: if self.grid_sampled > 0 {
                self.mid_step_sq_sum / (self.grid_sampled as f64 * self.grid_step)
            } else {
                0.0
            },
            max_mid_step: self.mid_step_max,
            final_value: self.fundamental.value_at(self.now),
        };
        let agent_markouts = self
            .agent_markout
            .iter()
            .enumerate()
            .filter(|(i, t)| *i != MM_ID as usize && t.fills() > 0)
            .map(|(i, t)| (i as AgentId, t.clone().finish(self.now, self.current_mid)))
            .collect();
        let markout_by_counterparty = self
            .counterparty_markout
            .into_iter()
            .enumerate()
            .filter(|(_, t)| t.fills() > 0)
            .map(|(i, t)| (i as AgentId, t.finish(self.now, self.current_mid)))
            .collect();
        let markout = self.markout.finish(self.now, self.current_mid);
        let inventory_risk = self.inventory_risk.finish(self.now);
        let mm = self.mm.as_ref().map(|mm| {
            let (bid_fills, ask_fills) = mm.fill_counts();
            let (spread_clamped, shift_clamped) = mm.clamp_counts();
            MmSummary {
                pnl: mm.get_pnl(self.current_mid),
                inventory: mm.get_inventory(),
                markout,
                inventory_risk,
                bid_fills,
                ask_fills,
                maker_fills: self.mm_maker_fills,
                taker_fills: self.mm_taker_fills,
                quotes_placed: mm.quotes_placed(),
                quotes_skipped: mm.quotes_skipped(),
                quotes_withheld: mm.quotes_withheld(),
                inventory_limit: mm.inventory_limit(),
                max_quote_distance: mm.max_quote_distance(),
                median_quote_distance: median_bucket(mm.quote_distance_counts()),
                spread_clamped,
                shift_clamped,
                post_only_adjusted: mm.post_only_adjusted(),
                gamma: mm.gamma(),
                kappa: mm.kappa(),
                sigma_sq: mm.sigma_sq(),
                risk_horizon: mm.risk_horizon(),
                imbalance_weight: mm.imbalance_weight(),
                mean_effective_gamma: mm.mean_effective_gamma(),
                mean_quote_displacement: if self.refreshes > 0 {
                    self.displacement_sum / self.refreshes as f64
                } else {
                    0.0
                },
                fills_at_value: self.mm_fills_at_value,
                mean_width: mm.mean_width(),
                loss_width: mm.loss_width().map(|w| LossWidthSummary {
                    sides: [Side::Bid, Side::Ask].map(|s| w.side(s)),
                    allowed: [Side::Bid, Side::Ask].map(|s| w.allowed(s, mm.refreshes())),
                    largest_move: w.largest_move(),
                }),
                fills_by_counterparty: self
                    .mm_counterparty_fills
                    .iter()
                    .enumerate()
                    .filter(|(_, &n)| n > 0)
                    .map(|(i, &n)| (i as AgentId, n))
                    .collect(),
                markout_by_counterparty,
            }
        });
        let trust_scores = self
            .scored
            .iter()
            .map(|&a| (a, self.scorer.get_trust_score(a as u64)))
            .collect();
        let (adaptive_q_table, adaptive_q_updates) = match self.adaptive {
            Some((a, _)) => {
                let updates = a.q_updates();
                (Some(a.q_table), updates)
            }
            None => (None, 0),
        };
        let mut stats = self.stats;
        stats.agents = self
            .per_agent
            .into_iter()
            .filter(|a| a.events > 0 || a.maker_fills > 0)
            .collect();
        SimResult {
            stats,
            mm,
            final_mid: self.current_mid,
            final_best_bid: self.venue.book().best_bid(),
            final_best_ask: self.venue.book().best_ask(),
            trust_scores,
            adaptive_q_table,
            adaptive_q_updates,
            agent_markouts,
            price_discovery,
            book_shape: self.shape.finish(),
            depth_signal: self.signal.map(SignalTracker::finish).unwrap_or_default(),
            order_traces: self
                .depth_trust
                .map(DepthTrust::into_traces)
                .unwrap_or_default(),
        }
    }
}

/// The bucket that holds the median of the counted values (the lower median
/// for an even count); 0 when nothing was counted.
fn median_bucket(counts: &[u64]) -> u64 {
    let total: u64 = counts.iter().sum();
    let mut seen = 0;
    for (bucket, &n) in counts.iter().enumerate() {
        seen += n;
        if total > 0 && 2 * seen >= total {
            return bucket as u64;
        }
    }
    0
}

/// Index of an agent's counters; ids outside the known range share the seed-book slot.
fn slot(id: AgentId) -> usize {
    let i = id as usize;
    if i < AGENT_SLOTS {
        i
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Order-flow imbalance by hand (Cont, Kukanov and Stoikov 2014, 2.1):
    /// a bid queue that grows at the same price adds the new queue minus the
    /// old; a higher bid adds its whole queue; a lower bid subtracts the old
    /// queue; the ask side mirrors it; an empty side adds nothing.
    #[test]
    fn the_following_configuration_prices_from_the_other_agents_quotes() {
        let mm = SimConfig::following(1, 10).mm.unwrap();
        assert_eq!(mm.fair_value, FairValue::OtherMicroPrice);
        let mm = SimConfig::estimated(1, 10).mm.unwrap();
        assert_eq!(mm.fair_value, FairValue::OtherTrades);
    }

    #[test]
    fn order_flow_imbalance_by_hand() {
        let t = |b: Option<(i64, u64)>, a: Option<(i64, u64)>| (b, a);
        let same = t(Some((99, 10)), Some((101, 20)));
        assert_eq!(ofi_contribution(same, same), 0.0);
        assert_eq!(
            ofi_contribution(same, t(Some((99, 15)), Some((101, 20)))),
            5.0
        );
        assert_eq!(
            ofi_contribution(same, t(Some((100, 7)), Some((101, 20)))),
            7.0
        );
        assert_eq!(
            ofi_contribution(same, t(Some((98, 30)), Some((101, 20)))),
            -10.0
        );
        assert_eq!(
            ofi_contribution(same, t(Some((99, 10)), Some((101, 26)))),
            -6.0
        );
        assert_eq!(
            ofi_contribution(same, t(Some((99, 10)), Some((100, 4)))),
            -4.0
        );
        assert_eq!(
            ofi_contribution(same, t(Some((99, 10)), Some((102, 9)))),
            20.0
        );
        assert_eq!(ofi_contribution(same, t(None, Some((101, 20)))), 0.0);
        assert_eq!(ofi_contribution(t(None, None), same), 0.0);
    }

    /// The shape of a hand-built book: bids of 10 at 99 and 5 at 96, asks of
    /// 7 at 101; depth by distance from each best price, the gap to the next
    /// level, the spread, the mid and the OFI since the previous sample.
    #[test]
    fn book_shape_by_hand() {
        let mut book = OrderBook::new();
        for (id, side, price, quantity) in [
            (1, Side::Bid, 99, 10),
            (2, Side::Bid, 96, 5),
            (3, Side::Ask, 101, 7),
        ] {
            book.add_limit_order(Order {
                id,
                agent_id: 1,
                side,
                price,
                quantity,
                timestamp: 0,
            })
            .unwrap_or_default();
        }
        // Before: the same asks, and only 4 lots bid at 99.
        let mut before = OrderBook::new();
        for (id, side, price, quantity) in [(5, Side::Bid, 99, 4), (6, Side::Ask, 101, 7)] {
            before
                .add_limit_order(Order {
                    id,
                    agent_id: 1,
                    side,
                    price,
                    quantity,
                    timestamp: 0,
                })
                .unwrap_or_default();
        }
        let mut tracker = ShapeTracker::new();
        tracker.after_event(&before);
        tracker.after_event(&book);
        tracker.sample(&book, 100.0);
        let mut one_sided = OrderBook::new();
        one_sided
            .add_limit_order(Order {
                id: 4,
                agent_id: 1,
                side: Side::Ask,
                price: 101,
                quantity: 3,
                timestamp: 0,
            })
            .unwrap_or_default();
        tracker.after_event(&one_sided);
        tracker.sample(&one_sided, 100.0);
        let s = tracker.finish();
        assert_eq!(s.samples, 2);
        // Means over two samples: the bid side was empty in the second.
        assert_eq!(s.bid_depth[0], 5.0);
        assert_eq!(s.bid_depth[3], 2.5);
        assert_eq!(s.bid_depth.iter().sum::<f64>(), 7.5);
        assert_eq!((s.ask_depth[0], s.ask_depth[1]), (5.0, 0.0));
        // Three non-empty sides; only the first sample's bid side has a second level, 3 ticks away.
        assert_eq!((s.side_samples, s.next_level_found), (3, 1));
        assert_eq!(s.mean_next_level_gap, 3.0);
        assert_eq!(s.spread_counts[2], 1);
        assert_eq!(s.one_sided_samples, 1);
        assert_eq!(s.mids, vec![100.0, 100.0]);
        // First sample: the bid queue at 99 grew from 4 to 10, +6. Second:
        // the bid side emptied (nothing), the ask queue fell from 7 to 3 at
        // 101: −3 + 7 = 4; each sample holds only the flow since the last.
        assert_eq!(s.ofi, vec![6.0, 4.0]);
    }

    /// The position the runner keeps from the exchange's fills is the
    /// market maker's own inventory after every event.
    #[test]
    fn market_maker_position_follows_its_fills() {
        let cfg = SimConfig::standard(7, 5_000);
        let mut venue = Exchange::new();
        let mut sim = Simulation::new(&cfg, &mut venue);
        let mut moved = false;
        for _ in 0..cfg.steps {
            assert!(sim.step());
            let inventory = sim.mm.as_ref().map_or(0, |m| m.get_inventory());
            assert_eq!(sim.mm_position, inventory);
            moved |= inventory != 0;
        }
        assert!(moved);
    }

    /// The market maker's trust score weights each agent's score by its orders
    /// placed in the last `TRUST_FLOW_WINDOW` seconds; orders older than that
    /// drop out, and with none left the score is 1.
    #[test]
    fn market_trust_is_weighted_by_recent_orders() {
        let mut venue = Exchange::new();
        let mut sim = Simulation::new(&SimConfig::standard(1, 10), &mut venue);
        // Noise trader: 3 orders, all passive and cancelled at once (a low
        // score). Spoofer: 1 order, nothing else recorded (score from defaults).
        for k in 0..3 {
            sim.scorer.record_order(NOISE_ID as u64, k, false, 0);
            sim.scorer.record_cancel(NOISE_ID as u64, k, 1);
        }
        sim.scorer.record_order(SPOOFER_ID as u64, 100, false, 0);
        let noise = sim.scorer.get_trust_score(NOISE_ID as u64);
        let spoofer = sim.scorer.get_trust_score(SPOOFER_ID as u64);
        assert!((noise - spoofer).abs() > 0.1);
        for _ in 0..3 {
            sim.recent_orders.push_back((0.0, NOISE_ID));
            sim.recent_counts[slot(NOISE_ID)] += 1;
        }
        sim.recent_orders.push_back((5.0, SPOOFER_ID));
        sim.recent_counts[slot(SPOOFER_ID)] += 1;

        sim.now = 6.0;
        let expected = (3.0 * noise + spoofer) / 4.0;
        assert!((sim.market_trust() - expected).abs() < 1e-12);
        // At 10 s the noise trader's orders, placed at 0, are out of the window.
        sim.now = 10.0;
        assert!((sim.market_trust() - spoofer).abs() < 1e-12);
        sim.now = 15.0;
        assert_eq!(sim.market_trust(), 1.0);
    }
}
