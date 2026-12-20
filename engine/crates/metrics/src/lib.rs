//! Execution metrics shared by the simulator and the backtester: markout curves, adverse
//! selection, inventory risk and a P&L attribution that sums to the total exactly.
//!
//! **Marks.** Every price and mid is an integer *mark* in half a price unit: a price `p` is
//! the mark `2p`, and the mid of a best bid `b` and best ask `a` is the mark `b + a`. Mids are
//! therefore exact.
//!
//! **Values.** Every amount of money is a [`Value`]: an `i128` count of 2⁻⁶⁴ of the
//! contract's P&L unit. A [`Contract`] maps a mark to the value of one unit of quantity at
//! that mark, v(x): for a linear contract v(x) = x · 2⁶⁴ / k, exact; for an inverse contract
//! (quantity in the quote currency, P&L in the asset) v(x) = −round(k · 2⁶⁴ / x), rounded once
//! per mark. Here k is the number of marks per P&L price unit. A fill of quantity q with sign
//! ε (+1 buy, −1 sell) at mark p, marked at x, is worth ε q (v(x) − v(p)), so for both
//! contracts every attribution term below is a difference of such values and the terms
//! telescope exactly (see [`markout`]).
//!
//! **Time** is an `i64` in the caller's unit; horizons are in the same unit.

pub mod inventory;
pub mod markout;

pub use inventory::{Inventory, InventorySummary};
pub use markout::{Attribution, CurvePoint, Fill, Liquidity, Summary, Tracker};

use std::ops::{Add, AddAssign, Neg, Sub, SubAssign};

/// 2⁶⁴ as a float: one P&L unit in [`Value`] counts.
const ONE: f64 = 18_446_744_073_709_551_616.0;

/// An exact amount: a count of 2⁻⁶⁴ of the contract's P&L unit (ticks × lots in the
/// simulator; the quote currency for a linear contract, the asset for an inverse one).
///
/// Bound: magnitudes up to about 9.2 × 10¹⁸ P&L units.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Value(pub i128);

impl Value {
    pub const ZERO: Value = Value(0);

    /// The amount in P&L units, rounded to the nearest float.
    pub fn to_f64(self) -> f64 {
        self.0 as f64 / ONE
    }

    /// `self` times a signed quantity.
    pub fn times(self, qty: i64) -> Value {
        Value(self.0 * i128::from(qty))
    }
}

impl Add for Value {
    type Output = Value;
    fn add(self, o: Value) -> Value {
        Value(self.0 + o.0)
    }
}

impl Sub for Value {
    type Output = Value;
    fn sub(self, o: Value) -> Value {
        Value(self.0 - o.0)
    }
}

impl Neg for Value {
    type Output = Value;
    fn neg(self) -> Value {
        Value(-self.0)
    }
}

impl AddAssign for Value {
    fn add_assign(&mut self, o: Value) {
        self.0 += o.0;
    }
}

impl SubAssign for Value {
    fn sub_assign(&mut self, o: Value) {
        self.0 -= o.0;
    }
}

/// Side of a fill.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    Buy,
    Sell,
}

impl Side {
    /// ε: +1 for a buy, −1 for a sell.
    pub fn sign(self) -> i64 {
        match self {
            Side::Buy => 1,
            Side::Sell => -1,
        }
    }
}

/// How a mark becomes a value. `marks_per_unit` k is the number of marks in one P&L price
/// unit (2 when prices are simulator ticks and P&L is in ticks × lots; 4 when prices are in
/// half-dollars and P&L in dollars). It must be a power of two from 1 to 2³².
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Contract {
    /// Quantity in units of the asset, P&L in the price unit.
    Linear { marks_per_unit: u64 },
    /// Quantity in the quote currency, P&L in the asset: a buy of q at price P is worth
    /// q (1/P − 1/X) at price X.
    Inverse { marks_per_unit: u64 },
}

/// Why a [`Contract`] or [`Tracker`] could not be built.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MetricError {
    /// `marks_per_unit` is not a power of two from 1 to 2³².
    MarksPerUnit(u64),
    /// No horizon, a negative horizon, or the primary horizon index out of range.
    Horizons,
}

impl Contract {
    pub fn linear(marks_per_unit: u64) -> Result<Contract, MetricError> {
        check_marks(marks_per_unit)?;
        Ok(Contract::Linear { marks_per_unit })
    }

    pub fn inverse(marks_per_unit: u64) -> Result<Contract, MetricError> {
        check_marks(marks_per_unit)?;
        Ok(Contract::Inverse { marks_per_unit })
    }

    fn marks_per_unit(self) -> u64 {
        match self {
            Contract::Linear { marks_per_unit } | Contract::Inverse { marks_per_unit } => {
                marks_per_unit
            }
        }
    }

    /// v(x), the value of one unit of quantity held long at mark `x`; `None` for an inverse
    /// contract at a mark that is not positive, or a `marks_per_unit` that was never checked.
    pub fn value(self, mark: i64) -> Option<Value> {
        let k = self.marks_per_unit();
        if check_marks(k).is_err() {
            return None;
        }
        match self {
            // 2⁶⁴ / k is an integer because k is a power of two.
            Contract::Linear { .. } => {
                Some(Value(i128::from(mark) * ((1i128 << 64) / i128::from(k))))
            }
            Contract::Inverse { .. } => {
                if mark <= 0 {
                    return None;
                }
                let num = i128::from(k) << 64;
                let x = i128::from(mark);
                // round(num / x), half up; num and x are positive.
                Some(Value(-((num + x / 2) / x)))
            }
        }
    }

    /// The notional of `qty` at mark `p` as a positive value: q · v(p) for a linear
    /// contract, q · |v(p)| for an inverse one (the asset paid or received).
    pub fn notional(self, mark: i64, qty: i64) -> Option<Value> {
        let v = self.value(mark)?;
        Some(Value(v.0.abs() * i128::from(qty.abs())))
    }

    /// A price in marks expressed in P&L price units (for the price markout).
    pub fn marks_to_price(self, marks: f64) -> f64 {
        marks / self.marks_per_unit() as f64
    }
}

fn check_marks(k: u64) -> Result<(), MetricError> {
    if k == 0 || !k.is_power_of_two() || k > 1 << 32 {
        Err(MetricError::MarksPerUnit(k))
    } else {
        Ok(())
    }
}

/// A fee rate in millionths of a basis point; negative is a rebate.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FeeRate(pub i64);

impl FeeRate {
    /// The rate nearest to `bp` basis points, to a millionth of a basis point.
    pub fn from_bp(bp: f64) -> FeeRate {
        FeeRate((bp * 1e6).round() as i64)
    }

    /// The fee on `notional`: round(notional · rate / 10¹⁰), half away from zero.
    pub fn fee(self, notional: Value) -> Value {
        const D: i128 = 10_000_000_000;
        let rate = i128::from(self.0);
        let n = notional.0;
        let (sign, n, r) = (n.signum() * rate.signum(), n.abs(), rate.abs());
        // n · r / D without forming n · r, which can exceed i128.
        let (a, b) = (n / D, n % D);
        let whole = a * r;
        let part = (b * r + D / 2) / D;
        Value(sign * (whole + part))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linear_values_are_exact() {
        let c = Contract::linear(2).unwrap();
        // Mark 201 is the price 100.5 ticks: 100.5 · 2⁶⁴.
        assert_eq!(c.value(201), Some(Value(201i128 << 63)));
        assert_eq!(c.value(201).unwrap().to_f64(), 100.5);
        assert_eq!(c.value(-4).unwrap().to_f64(), -2.0);
    }

    #[test]
    fn inverse_values_are_reciprocals() {
        // Prices in half-dollars, P&L in BTC: k = 4 marks per dollar. Mark 400 000 is
        // 100 000 USD: one USD of quantity is 1e-5 BTC.
        let c = Contract::inverse(4).unwrap();
        let v = c.value(400_000).unwrap();
        assert!((v.to_f64() + 1e-5).abs() < 1e-18);
        // Exactly round(4 · 2⁶⁴ / 400 000) with the sign of a long position's value.
        assert_eq!(v.0, -((4i128 << 64) + 200_000) / 400_000);
        assert_eq!(c.value(0), None);
        assert_eq!(c.value(-1), None);
        // Buying 1 000 USD at 100 000 and marking at 101 000 earns 1000 (1/100000 − 1/101000).
        let gain = (c.value(404_000).unwrap() - v).times(1_000).to_f64();
        assert!((gain - 1000.0 * (1.0 / 100_000.0 - 1.0 / 101_000.0)).abs() < 1e-15);
    }

    #[test]
    fn marks_per_unit_must_be_a_power_of_two() {
        assert_eq!(Contract::linear(3), Err(MetricError::MarksPerUnit(3)));
        assert_eq!(Contract::inverse(0), Err(MetricError::MarksPerUnit(0)));
        assert_eq!(
            Contract::linear(1 << 33),
            Err(MetricError::MarksPerUnit(1 << 33))
        );
        assert!(Contract::linear(1 << 32).is_ok());
        assert_eq!(Contract::Linear { marks_per_unit: 6 }.value(1), None);
    }

    #[test]
    fn fees_round_half_away_from_zero() {
        // 2.5 bp on a notional of 1 000 units: 0.25 units.
        let n = Value(1_000i128 << 64);
        assert_eq!(FeeRate::from_bp(2.5).fee(n).to_f64(), 0.25);
        // A rebate of 1 bp: −0.1.
        let rebate = FeeRate::from_bp(-1.0).fee(n).to_f64();
        assert!((rebate + 0.1).abs() < 1e-15);
        // Rounding: notional 1 count at 0.5 bp is 0.5e-4 · 1 = 5e-5 counts → 0; at 10 000 bp
        // (100 %) exactly the notional.
        assert_eq!(FeeRate::from_bp(0.5).fee(Value(1)), Value(0));
        assert_eq!(FeeRate::from_bp(10_000.0).fee(Value(7)), Value(7));
        // Half away from zero: 3 counts at 5 000 bp (50 %) is 1.5 counts.
        assert_eq!(FeeRate(5_000_000_000).fee(Value(3)), Value(2)); // 1.5 → 2
        assert_eq!(FeeRate(-5_000_000_000).fee(Value(3)), Value(-2)); // −1.5 → −2
                                                                      // A notional near the bound does not overflow: 2¹²⁰ at 1 bp is 2¹²⁰ / 10⁴, whose
                                                                      // remainder (4 576) rounds down.
        let big = Value(1i128 << 120);
        assert_eq!(FeeRate::from_bp(1.0).fee(big).0, (1i128 << 120) / 10_000);
    }
}
