//! Markouts and the P&L attribution of one trader's fills.
//!
//! For a fill i with sign ε, quantity q, fill mark p, mid m in force when it filled, mid m_h
//! in force h later, final mid M and fee f, with v the contract's value function:
//!
//! ```text
//! effective spread (spread capture)  ES    = ε q (v(m)   − v(p))
//! realised spread                    RS(h) = ε q (v(m_h) − v(p))
//! adverse selection                  AS(h) = ε q (v(m)   − v(m_h)) = ES − RS   (a loss)
//! inventory revaluation              IR(h) = ε q (v(M)   − v(m_h))
//! total P&L                          ES − AS + IR − F = Σ ε q (v(M) − v(p)) − F
//! ```
//!
//! The last line is an identity of integers and holds exactly. The mid in force at time t is
//! the mid after every market event with time ≤ t ([`Tracker::set_mid`]); the mid at a fill is
//! the mid before the fill's own event. A fill whose horizon ends after the last event is
//! *censored*: the markout curve leaves it out, and the attribution takes m_h = M, so the
//! identity holds over every fill.

use std::collections::VecDeque;

use crate::{Contract, FeeRate, MetricError, Side, Value};

/// Whether a fill provided liquidity (a resting order) or took it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Liquidity {
    Maker,
    Taker,
}

impl Liquidity {
    fn lane(self) -> usize {
        match self {
            Liquidity::Maker => 0,
            Liquidity::Taker => 1,
        }
    }
}

/// One fill of the trader whose P&L is measured.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fill {
    pub time: i64,
    pub side: Side,
    /// Fill price as a mark (twice the price).
    pub mark: i64,
    /// Quantity, positive.
    pub qty: i64,
    pub liquidity: Liquidity,
    pub fee: FeeRate,
}

#[derive(Clone, Copy, Debug)]
struct Pending {
    due: i64,
    /// ε q.
    signed_qty: i64,
    mark: i64,
    value_at_fill: Value,
    mid_value_at_fill: Value,
    mid_at_fill: i64,
    lane: usize,
}

/// Sums over the matured fills of one horizon and one kind of liquidity.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CurvePoint {
    pub fills: u64,
    /// Σ q, in quantity units.
    pub qty: i64,
    /// Σ ES over these fills.
    pub effective_spread: Value,
    /// Σ RS(h).
    pub realised_spread: Value,
    /// Σ AS(h); positive is a loss.
    pub adverse_selection: Value,
    /// Σ ε q (m_h − p), in marks × quantity: the quantity-weighted move of the mid after the
    /// fill, measured from the fill price.
    pub price_move: i128,
}

impl CurvePoint {
    fn add(self, o: CurvePoint) -> CurvePoint {
        CurvePoint {
            fills: self.fills + o.fills,
            qty: self.qty + o.qty,
            effective_spread: self.effective_spread + o.effective_spread,
            realised_spread: self.realised_spread + o.realised_spread,
            adverse_selection: self.adverse_selection + o.adverse_selection,
            price_move: self.price_move + o.price_move,
        }
    }

    /// The price markout: Σ ε q (m_h − p) / Σ q in P&L price units (ticks, or dollars);
    /// 0 without matured fills. Positive is a gain to the trader.
    pub fn price_markout(&self, contract: Contract) -> f64 {
        if self.qty > 0 {
            contract.marks_to_price(self.price_move as f64 / self.qty as f64)
        } else {
            0.0
        }
    }
}

/// The markout curve at one horizon.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CurveRow {
    pub horizon: i64,
    pub maker: CurvePoint,
    pub taker: CurvePoint,
    /// Fills whose horizon ended after the last event.
    pub censored: u64,
}

impl CurveRow {
    /// Maker and taker fills together.
    pub fn all(&self) -> CurvePoint {
        self.maker.add(self.taker)
    }
}

/// The P&L of every fill split into four parts that sum to the total exactly.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Attribution {
    pub horizon: i64,
    /// Σ ES over every fill.
    pub spread_capture: Value,
    /// Σ AS(h) over every fill (censored fills at the final mid); positive is a loss.
    pub adverse_selection: Value,
    /// Σ IR(h) over every fill.
    pub inventory_revaluation: Value,
    /// Fees paid; negative for a net rebate.
    pub fees: Value,
    /// Cash plus position at the final mid, computed from the cash flows.
    pub total: Value,
    pub censored: u64,
}

impl Attribution {
    /// ES − AS + IR − F; equal to `total` by construction.
    pub fn sum(&self) -> Value {
        self.spread_capture - self.adverse_selection + self.inventory_revaluation - self.fees
    }
}

/// Everything a [`Tracker`] measured.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Summary {
    pub fills: u64,
    pub maker_fills: u64,
    pub taker_fills: u64,
    /// Σ q over every fill.
    pub qty: i64,
    /// Net position at the end, Σ ε q.
    pub position: i64,
    /// Cash: Σ −ε q v(p) − F.
    pub cash: Value,
    pub attribution: Attribution,
    /// Σ ε q (v(M) − v(m)): the revaluation of every fill from its own mid to the final mid,
    /// so that P&L before fees = spread capture + this.
    pub revaluation_from_fill_mid: Value,
    pub curve: Vec<CurveRow>,
    /// The final mid as a mark; `None` if no mid was ever given.
    pub final_mid: Option<i64>,
    /// Fills given before any mid: their own price was used as the mid.
    pub fills_without_mid: u64,
    /// Fills ignored: quantity not positive, or a price the contract cannot value.
    pub invalid_fills: u64,
    /// Mids ignored because the contract cannot value them.
    pub invalid_mids: u64,
    /// Calls whose time was earlier than an earlier call's; their time was taken as that one.
    pub out_of_order: u64,
}

/// Records one trader's fills and the market's mid and resolves each fill at every horizon.
#[derive(Clone, Debug)]
pub struct Tracker {
    contract: Contract,
    horizons: Vec<i64>,
    primary: usize,
    queues: Vec<VecDeque<Pending>>,
    curve: Vec<CurveRow>,
    mid: Option<(i64, Value)>,
    last_time: Option<i64>,
    /// Σ ε q v(p), Σ ε q v(m), Σ ε q v(m_h) at the primary horizon (matured so far).
    sum_fill_value: Value,
    sum_mid_value: Value,
    sum_horizon_value: Value,
    /// The last valid fill's mark and value (the final mark when no mid was ever given).
    last_fill: Option<(i64, Value)>,
    s: Summary,
}

impl Tracker {
    /// A tracker for `contract` with markout `horizons` (time units, not negative); the
    /// attribution uses `horizons[primary]`.
    pub fn new(
        contract: Contract,
        horizons: &[i64],
        primary: usize,
    ) -> Result<Tracker, MetricError> {
        // Checks `marks_per_unit`: value() is None only for an invalid contract at mark 1.
        if contract.value(1).is_none() {
            return Err(match contract {
                Contract::Linear { marks_per_unit } | Contract::Inverse { marks_per_unit } => {
                    MetricError::MarksPerUnit(marks_per_unit)
                }
            });
        }
        if horizons.is_empty() || primary >= horizons.len() || horizons.iter().any(|h| *h < 0) {
            return Err(MetricError::Horizons);
        }
        Ok(Tracker {
            contract,
            horizons: horizons.to_vec(),
            primary,
            queues: horizons.iter().map(|_| VecDeque::new()).collect(),
            curve: horizons
                .iter()
                .map(|h| CurveRow {
                    horizon: *h,
                    ..CurveRow::default()
                })
                .collect(),
            mid: None,
            last_time: None,
            sum_fill_value: Value::ZERO,
            sum_mid_value: Value::ZERO,
            sum_horizon_value: Value::ZERO,
            last_fill: None,
            s: Summary::default(),
        })
    }

    pub fn contract(&self) -> Contract {
        self.contract
    }

    /// Fills recorded so far.
    pub fn fills(&self) -> u64 {
        self.s.fills
    }

    /// A market event at `time` set the mid to `mid` (a mark). Fills due strictly before
    /// `time` are resolved at the mid that held until now.
    pub fn set_mid(&mut self, time: i64, mid: i64) {
        self.advance(time);
        match self.contract.value(mid) {
            Some(v) => self.mid = Some((mid, v)),
            None => self.s.invalid_mids += 1,
        }
    }

    /// Resolves every fill due strictly before `time` at the mid in force.
    pub fn advance(&mut self, time: i64) {
        let t = match self.last_time {
            Some(last) if time < last => {
                self.s.out_of_order += 1;
                last
            }
            _ => time,
        };
        self.last_time = Some(t);
        for k in 0..self.horizons.len() {
            while self.queues[k].front().is_some_and(|p| p.due < t) {
                if let Some(p) = self.queues[k].pop_front() {
                    self.resolve(k, &p);
                }
            }
        }
    }

    fn resolve(&mut self, k: usize, p: &Pending) {
        let (mid, v_mid) = self.mid.unwrap_or((p.mid_at_fill, p.mid_value_at_fill));
        let rs = (v_mid - p.value_at_fill).times(p.signed_qty);
        let es = (p.mid_value_at_fill - p.value_at_fill).times(p.signed_qty);
        let c = match p.lane {
            0 => &mut self.curve[k].maker,
            _ => &mut self.curve[k].taker,
        };
        c.fills += 1;
        c.qty += p.signed_qty.abs();
        c.effective_spread += es;
        c.realised_spread += rs;
        c.adverse_selection += es - rs;
        c.price_move += i128::from(p.signed_qty) * i128::from(mid - p.mark);
        if k == self.primary {
            self.sum_horizon_value += v_mid.times(p.signed_qty);
        }
    }

    /// Records a fill; the mid in force before it is its reference mid.
    pub fn record_fill(&mut self, f: Fill) {
        self.advance(f.time);
        let Some(value_at_fill) = self.contract.value(f.mark).filter(|_| f.qty > 0) else {
            self.s.invalid_fills += 1;
            return;
        };
        let (mid_at_fill, mid_value_at_fill) = match self.mid {
            Some(m) => m,
            None => {
                self.s.fills_without_mid += 1;
                (f.mark, value_at_fill)
            }
        };
        let signed_qty = f.side.sign() * f.qty;
        let notional = Value(value_at_fill.0.abs() * i128::from(f.qty));
        let fee = f.fee.fee(notional);
        self.sum_fill_value += value_at_fill.times(signed_qty);
        self.sum_mid_value += mid_value_at_fill.times(signed_qty);
        self.s.attribution.fees += fee;
        self.s.cash -= value_at_fill.times(signed_qty) + fee;
        self.s.position += signed_qty;
        self.last_fill = Some((f.mark, value_at_fill));
        self.s.fills += 1;
        self.s.qty += f.qty;
        match f.liquidity {
            Liquidity::Maker => self.s.maker_fills += 1,
            Liquidity::Taker => self.s.taker_fills += 1,
        }
        // `advance` made the time at least the last one.
        let time = self.last_time.unwrap_or(f.time);
        let lane = f.liquidity.lane();
        for (k, h) in self.horizons.iter().enumerate() {
            self.queues[k].push_back(Pending {
                due: time.saturating_add(*h),
                signed_qty,
                mark: f.mark,
                value_at_fill,
                mid_value_at_fill,
                mid_at_fill,
                lane,
            });
        }
    }

    /// Totals at the end of the data, whose last event happened at `end_time`. Fills due at
    /// or before `end_time` are resolved at the final mid; the rest are censored.
    pub fn finish(mut self, end_time: i64) -> Summary {
        let end = self.last_time.map_or(end_time, |l| l.max(end_time));
        for k in 0..self.horizons.len() {
            while self.queues[k].front().is_some_and(|p| p.due <= end) {
                if let Some(p) = self.queues[k].pop_front() {
                    self.resolve(k, &p);
                }
            }
        }
        // The final mark: the last mid, else the last fill's price.
        let final_mark = self.mid.or(self.last_fill);
        let v_final = final_mark.map_or(Value::ZERO, |(_, v)| v);
        // Censored fills: left out of the curve, at the final mid in the attribution.
        for k in 0..self.horizons.len() {
            self.curve[k].censored = self.queues[k].len() as u64;
        }
        let censored = std::mem::take(&mut self.queues[self.primary]);
        for p in &censored {
            self.sum_horizon_value += v_final.times(p.signed_qty);
        }
        let pos_value = v_final.times(self.s.position);
        let a = &mut self.s.attribution;
        a.horizon = self.horizons[self.primary];
        a.censored = censored.len() as u64;
        a.spread_capture = self.sum_mid_value - self.sum_fill_value;
        a.adverse_selection = self.sum_mid_value - self.sum_horizon_value;
        a.inventory_revaluation = pos_value - self.sum_horizon_value;
        a.total = self.s.cash + pos_value;
        self.s.revaluation_from_fill_mid = pos_value - self.sum_mid_value;
        self.s.final_mid = self.mid.map(|(m, _)| m);
        self.s.curve = self.curve;
        self.s
    }
}
