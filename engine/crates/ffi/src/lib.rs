//! A C interface to the order book and the simulation runner, for research
//! code in other languages. The Python package loads it with `ctypes`
//! (`analysis/sentinel_analysis/engine.py`).
//!
//! Conventions:
//! - Every function returns a status code (`SN_OK` and the others below),
//!   except the constructors, which return a handle or null.
//! - Objects are opaque handles: `sn_book_new` / `sn_book_free` and
//!   `sn_sim_run` / `sn_sim_free`. A handle is used from one thread at a
//!   time and freed exactly once by its owner.
//! - Sides are `0` (bid) and `1` (ask).
//! - Variable-length results are copied into a caller-owned buffer of
//!   `cap` elements; `total` receives the full length, so a first call with
//!   `cap = 0` sizes the buffer.
//! - A panic inside the library is caught at the boundary and returned as
//!   `SN_PANIC` (null for the constructors); none is expected.
//!
//! Nothing here changes what the engine computes: each call forwards to
//! `sentinel_core::book::OrderBook` or `sentinel_agents::sim::run`, so a run
//! started here equals the same run started from `sentinel-sim`.

use std::panic::{catch_unwind, AssertUnwindSafe};

use sentinel_agents::sim::{run, SimConfig, SimResult};
use sentinel_core::book::OrderBook;
use sentinel_core::order::{AgentId, BookError, Order, Side, Trade};

/// Version of this interface; raised whenever a signature or struct changes.
pub const SN_ABI_VERSION: u32 = 3;

pub const SN_OK: i32 = 0;
pub const SN_NULL_POINTER: i32 = 1;
pub const SN_INVALID_ARGUMENT: i32 = 2;
/// The requested side of the book has no orders.
pub const SN_EMPTY: i32 = 3;
pub const SN_INVALID_PRICE: i32 = 10;
pub const SN_INVALID_QUANTITY: i32 = 11;
pub const SN_DUPLICATE_ORDER_ID: i32 = 12;
pub const SN_ORDER_NOT_FOUND: i32 = 13;
pub const SN_PANIC: i32 = 99;

/// Simulation presets: `SimConfig::standard`, `SimConfig::adaptive`,
/// `SimConfig::adaptive_vs_mm`, `SimConfig::estimated` and `SimConfig::following`.
pub const SN_PRESET_STANDARD: u32 = 0;
pub const SN_PRESET_ADAPTIVE: u32 = 1;
pub const SN_PRESET_ADAPTIVE_VS_MM: u32 = 2;
pub const SN_PRESET_ESTIMATED: u32 = 3;
pub const SN_PRESET_FOLLOWING: u32 = 4;

/// Spoofer modes: the preset's own setting, no spoofer, or the spoofer
/// without its layer orders (the control of the threat model).
pub const SN_SPOOFER_PRESET: u32 = 0;
pub const SN_SPOOFER_ABSENT: u32 = 1;
pub const SN_SPOOFER_NO_LAYERING: u32 = 2;

/// Series of a run: the book-shape samples of `SimResult::book_shape`.
pub const SN_SERIES_MIDS: u32 = 0;
pub const SN_SERIES_OFI: u32 = 1;
pub const SN_SERIES_BID_DEPTH: u32 = 2;
pub const SN_SERIES_ASK_DEPTH: u32 = 3;
/// Number of two-sided samples with a spread of k ticks, k = 0 … 50 (the
/// last entry counts 50 ticks or more), as floating-point counts.
pub const SN_SERIES_SPREAD_COUNTS: u32 = 4;
/// Side-samples with a non-empty side, those with a second level within the
/// profiled distance, and the sum of that level's distance in ticks.
pub const SN_SERIES_GAP_COUNTS: u32 = 5;
/// The side of each aggressive order in event order: +1 a buy, −1 a sell.
pub const SN_SERIES_AGGRESSOR_SIGNS: u32 = 6;

/// Bits of `SnAgentParams::set`: which values replace the preset's.
pub const SN_PARAM_TOUCH_JOIN: u32 = 1;
pub const SN_PARAM_MEAN_LIFETIME: u32 = 2;
pub const SN_PARAM_NOISE_MU: u32 = 4;
pub const SN_PARAM_P_CROSS: u32 = 8;
pub const SN_PARAM_INFORMED_MU: u32 = 16;
pub const SN_PARAM_SIGMA_SQ: u32 = 32;
pub const SN_PARAM_FOLLOW_RATE: u32 = 64;
pub const SN_PARAM_FOLLOW_FRACTION: u32 = 128;
pub const SN_PARAM_PLACEMENT_EXPONENT: u32 = 256;
pub const SN_PARAM_CROSSING_RUN_EXPONENT: u32 = 512;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SnOrder {
    pub id: u64,
    pub agent_id: u32,
    pub side: u8,
    pub price: i64,
    pub quantity: u64,
    pub timestamp: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SnTrade {
    pub maker_order_id: u64,
    pub taker_order_id: u64,
    pub maker_agent_id: u32,
    pub taker_agent_id: u32,
    pub taker_side: u8,
    pub price: i64,
    pub quantity: u64,
    pub timestamp: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SnSimConfig {
    pub preset: u32,
    pub seed: u64,
    pub steps: u64,
    /// Scale s of the market maker's trust modifier, γ·(1 + s·(1 − trust)).
    pub trust_modifier_strength: f64,
    pub spoofer_mode: u32,
    /// When non-zero, `imbalance_weight` replaces the market maker's ψ.
    pub override_imbalance_weight: u8,
    pub imbalance_weight: f64,
}

/// Agent parameters that replace the preset's where their bit is set in
/// `set`: the noise trader's touch-join probability, mean order lifetime
/// (seconds), arrival baseline (per second) and crossing probability; the
/// informed trader's arrival baseline (per second); σ² of the fundamental,
/// also given to the market maker (ticks² per second); and the noise trader's
/// rate (per second) and fraction of following the fundamental, its placement
/// exponent and the exponent of its runs of crossing orders.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SnAgentParams {
    pub set: u32,
    pub touch_join: f64,
    pub mean_lifetime: f64,
    pub noise_mu: f64,
    pub p_cross: f64,
    pub informed_mu: f64,
    pub sigma_sq: f64,
    pub follow_rate: f64,
    pub follow_fraction: f64,
    pub placement_exponent: f64,
    pub crossing_run_exponent: f64,
}

/// Scalar results of a run. Money is in ticks × lots, inventory in lots,
/// time in seconds. `has_*` flags are 1 when the value exists.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SnSimSummary {
    pub events: u64,
    pub trades: u64,
    pub final_mid: f64,
    pub has_final_best_bid: u8,
    pub final_best_bid: i64,
    pub has_final_best_ask: u8,
    pub final_best_ask: i64,
    pub mean_abs_gap: f64,
    pub mid_variance_per_second: f64,
    pub final_value: i64,
    pub has_mm: u8,
    pub mm_pnl: f64,
    pub mm_inventory: i64,
    pub mm_bid_fills: u64,
    pub mm_ask_fills: u64,
    pub mm_maker_fills: u64,
    pub mm_taker_fills: u64,
    pub mm_quotes_placed: u64,
    pub mm_fills: u64,
    pub mm_matured_fills: u64,
    pub mm_effective_spread: f64,
    pub mm_realised_spread: f64,
    pub mm_adverse_selection: f64,
    pub mm_inventory_revaluation: f64,
    pub mm_inventory_mean: f64,
    pub mm_inventory_variance: f64,
    pub mm_max_abs_inventory: u64,
    pub mm_max_quote_distance: f64,
    pub mm_mean_effective_gamma: f64,
}

/// Counts and scores of one agent over a run.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SnAgentStats {
    pub agent_id: u32,
    pub events: u64,
    pub orders_placed: u64,
    pub orders_rejected: u64,
    pub cancels: u64,
    pub cancels_not_found: u64,
    pub maker_fills: u64,
    pub taker_fills: u64,
    pub filled_quantity: u64,
    pub has_trust: u8,
    pub trust: f64,
    pub has_markout: u8,
    pub markout_fills: u64,
    pub effective_spread: f64,
    pub realised_spread: f64,
    pub adverse_selection: f64,
}

/// An order book and the trades of the last order added to it.
pub struct SnBook {
    book: OrderBook,
    last_trades: Vec<SnTrade>,
}

/// The result of one simulation run.
pub struct SnSim {
    result: SimResult,
}

fn guarded(f: impl FnOnce() -> i32) -> i32 {
    catch_unwind(AssertUnwindSafe(f)).unwrap_or(SN_PANIC)
}

fn side_from(code: u8) -> Option<Side> {
    match code {
        0 => Some(Side::Bid),
        1 => Some(Side::Ask),
        _ => None,
    }
}

fn side_code(side: Side) -> u8 {
    match side {
        Side::Bid => 0,
        Side::Ask => 1,
    }
}

fn book_error(e: &BookError) -> i32 {
    match e {
        BookError::InvalidPrice => SN_INVALID_PRICE,
        BookError::InvalidQuantity => SN_INVALID_QUANTITY,
        BookError::DuplicateOrderId => SN_DUPLICATE_ORDER_ID,
        BookError::OrderNotFound => SN_ORDER_NOT_FOUND,
    }
}

fn order_out(o: &Order) -> SnOrder {
    SnOrder {
        id: o.id,
        agent_id: o.agent_id,
        side: side_code(o.side),
        price: o.price,
        quantity: o.quantity,
        timestamp: o.timestamp,
    }
}

fn trade_out(t: &Trade) -> SnTrade {
    SnTrade {
        maker_order_id: t.maker_order_id,
        taker_order_id: t.taker_order_id,
        maker_agent_id: t.maker_agent_id,
        taker_agent_id: t.taker_agent_id,
        taker_side: side_code(t.taker_side),
        price: t.price,
        quantity: t.quantity,
        timestamp: t.timestamp,
    }
}

/// Copies `src` into `out` (at most `cap` elements) and writes its length to
/// `total`.
///
/// # Safety
/// `total` must be valid for a write; `out` must be valid for `cap` writes
/// when `cap` > 0 and `src` is not empty.
unsafe fn copy_out<T: Copy>(src: &[T], out: *mut T, cap: usize, total: *mut usize) -> i32 {
    if total.is_null() {
        return SN_NULL_POINTER;
    }
    let n = src.len().min(cap);
    if n > 0 && out.is_null() {
        return SN_NULL_POINTER;
    }
    // SAFETY: `total` is non-null and valid by the caller's contract; `out`
    // holds at least `cap` ≥ `n` elements and cannot overlap `src`, which
    // the library owns.
    unsafe {
        *total = src.len();
        if n > 0 {
            std::ptr::copy_nonoverlapping(src.as_ptr(), out, n);
        }
    }
    SN_OK
}

/// Writes `value` through `out`.
///
/// # Safety
/// `out` must be null or valid for a write.
unsafe fn write_out<T>(out: *mut T, value: T) -> i32 {
    if out.is_null() {
        return SN_NULL_POINTER;
    }
    // SAFETY: non-null and valid by the caller's contract.
    unsafe { *out = value };
    SN_OK
}

#[no_mangle]
pub extern "C" fn sn_abi_version() -> u32 {
    SN_ABI_VERSION
}

/// A new, empty book. Free it with `sn_book_free`.
#[no_mangle]
pub extern "C" fn sn_book_new() -> *mut SnBook {
    catch_unwind(|| {
        Box::into_raw(Box::new(SnBook {
            book: OrderBook::new(),
            last_trades: Vec::new(),
        }))
    })
    .unwrap_or(std::ptr::null_mut())
}

/// Frees a book; null is ignored.
///
/// # Safety
/// `book` must be null or a pointer from `sn_book_new` not yet freed.
#[no_mangle]
pub unsafe extern "C" fn sn_book_free(book: *mut SnBook) {
    if !book.is_null() {
        // SAFETY: the pointer came from `Box::into_raw` and is freed once.
        drop(unsafe { Box::from_raw(book) });
    }
}

/// Adds a limit order; any part that crosses trades at once and the rest
/// rests. `n_trades` receives the number of trades, which `sn_book_trades`
/// then copies out. On an error the book is unchanged and no trades are
/// kept.
///
/// # Safety
/// `book` must be a live handle; `order` and `n_trades` valid pointers.
#[no_mangle]
pub unsafe extern "C" fn sn_book_add(
    book: *mut SnBook,
    order: *const SnOrder,
    n_trades: *mut usize,
) -> i32 {
    guarded(|| {
        if book.is_null() || order.is_null() || n_trades.is_null() {
            return SN_NULL_POINTER;
        }
        // SAFETY: non-null and valid by the caller's contract.
        let (h, o) = unsafe { (&mut *book, *order) };
        h.last_trades.clear();
        let Some(side) = side_from(o.side) else {
            return SN_INVALID_ARGUMENT;
        };
        let added = h.book.add_limit_order(Order {
            id: o.id,
            agent_id: o.agent_id,
            side,
            price: o.price,
            quantity: o.quantity,
            timestamp: o.timestamp,
        });
        match added {
            Ok(trades) => {
                h.last_trades.extend(trades.iter().map(trade_out));
                // SAFETY: checked non-null above.
                unsafe { write_out(n_trades, h.last_trades.len()) }
            }
            Err(e) => book_error(&e),
        }
    })
}

/// Copies the trades of the last `sn_book_add` call.
///
/// # Safety
/// `book` must be a live handle; `out` valid for `cap` writes; `total` valid.
#[no_mangle]
pub unsafe extern "C" fn sn_book_trades(
    book: *const SnBook,
    out: *mut SnTrade,
    cap: usize,
    total: *mut usize,
) -> i32 {
    guarded(|| {
        if book.is_null() {
            return SN_NULL_POINTER;
        }
        // SAFETY: by the caller's contract.
        unsafe { copy_out(&(*book).last_trades, out, cap, total) }
    })
}

/// Cancels a resting order.
///
/// # Safety
/// `book` must be a live handle.
#[no_mangle]
pub unsafe extern "C" fn sn_book_cancel(book: *mut SnBook, order_id: u64) -> i32 {
    guarded(|| {
        if book.is_null() {
            return SN_NULL_POINTER;
        }
        // SAFETY: by the caller's contract.
        let h = unsafe { &mut *book };
        match h.book.cancel_order(order_id) {
            Ok(()) => SN_OK,
            Err(e) => book_error(&e),
        }
    })
}

/// The best price of a side, or `SN_EMPTY`.
///
/// # Safety
/// `book` must be a live handle; `price` valid for a write.
#[no_mangle]
pub unsafe extern "C" fn sn_book_best(book: *const SnBook, side: u8, price: *mut i64) -> i32 {
    guarded(|| {
        if book.is_null() {
            return SN_NULL_POINTER;
        }
        // SAFETY: by the caller's contract.
        let b = unsafe { &(*book).book };
        let best = match side_from(side) {
            Some(Side::Bid) => b.best_bid(),
            Some(Side::Ask) => b.best_ask(),
            None => return SN_INVALID_ARGUMENT,
        };
        match best {
            // SAFETY: by the caller's contract.
            Some(p) => unsafe { write_out(price, p) },
            None => SN_EMPTY,
        }
    })
}

/// Quantity resting within `ticks` of the side's best price, optionally
/// without one agent's orders (`exclude_agent` < 0 counts every owner).
///
/// # Safety
/// `book` must be a live handle; `quantity` valid for a write.
#[no_mangle]
pub unsafe extern "C" fn sn_book_depth_within(
    book: *const SnBook,
    side: u8,
    ticks: i64,
    exclude_agent: i64,
    quantity: *mut u64,
) -> i32 {
    guarded(|| {
        if book.is_null() {
            return SN_NULL_POINTER;
        }
        let Some(side) = side_from(side) else {
            return SN_INVALID_ARGUMENT;
        };
        let exclude = if exclude_agent < 0 {
            None
        } else {
            match AgentId::try_from(exclude_agent) {
                Ok(a) => Some(a),
                Err(_) => return SN_INVALID_ARGUMENT,
            }
        };
        // SAFETY: by the caller's contract.
        let q = unsafe { (*book).book.depth_within(side, ticks, exclude) };
        // SAFETY: by the caller's contract.
        unsafe { write_out(quantity, q) }
    })
}

/// A resting order by id, or `SN_ORDER_NOT_FOUND`.
///
/// # Safety
/// `book` must be a live handle; `out` valid for a write.
#[no_mangle]
pub unsafe extern "C" fn sn_book_order(
    book: *const SnBook,
    order_id: u64,
    out: *mut SnOrder,
) -> i32 {
    guarded(|| {
        if book.is_null() {
            return SN_NULL_POINTER;
        }
        // SAFETY: by the caller's contract.
        match unsafe { (*book).book.order(order_id) } {
            // SAFETY: by the caller's contract.
            Some(o) => unsafe { write_out(out, order_out(o)) },
            None => SN_ORDER_NOT_FOUND,
        }
    })
}

/// The resting orders of one side, from the best price outwards, each price
/// level in time priority.
///
/// # Safety
/// `book` must be a live handle; `out` valid for `cap` writes; `total` valid.
#[no_mangle]
pub unsafe extern "C" fn sn_book_levels(
    book: *const SnBook,
    side: u8,
    out: *mut SnOrder,
    cap: usize,
    total: *mut usize,
) -> i32 {
    guarded(|| {
        if book.is_null() {
            return SN_NULL_POINTER;
        }
        let Some(side) = side_from(side) else {
            return SN_INVALID_ARGUMENT;
        };
        // SAFETY: by the caller's contract.
        let levels = unsafe { (*book).book.levels(side) };
        let orders: Vec<SnOrder> = levels
            .iter()
            .flat_map(|(_, orders)| orders.iter().map(order_out))
            .collect();
        // SAFETY: by the caller's contract.
        unsafe { copy_out(&orders, out, cap, total) }
    })
}

/// The run configuration a C config describes, or the status that rejects it.
pub fn config_from(c: &SnSimConfig) -> Result<SimConfig, i32> {
    let steps = usize::try_from(c.steps).map_err(|_| SN_INVALID_ARGUMENT)?;
    if steps == 0 || !c.trust_modifier_strength.is_finite() || c.trust_modifier_strength < 0.0 {
        return Err(SN_INVALID_ARGUMENT);
    }
    let mut cfg = match c.preset {
        SN_PRESET_STANDARD => SimConfig::standard(c.seed, steps),
        SN_PRESET_ADAPTIVE => SimConfig::adaptive(c.seed, steps),
        SN_PRESET_ADAPTIVE_VS_MM => SimConfig::adaptive_vs_mm(c.seed, steps),
        SN_PRESET_ESTIMATED => SimConfig::estimated(c.seed, steps),
        SN_PRESET_FOLLOWING => SimConfig::following(c.seed, steps),
        _ => return Err(SN_INVALID_ARGUMENT),
    }
    .with_trust_modifier(c.trust_modifier_strength);
    match c.spoofer_mode {
        SN_SPOOFER_PRESET => {}
        SN_SPOOFER_ABSENT => cfg.spoofer = None,
        SN_SPOOFER_NO_LAYERING => match cfg.spoofer.as_mut() {
            Some(s) => s.layering = false,
            None => return Err(SN_INVALID_ARGUMENT),
        },
        _ => return Err(SN_INVALID_ARGUMENT),
    }
    if c.override_imbalance_weight != 0 {
        if !c.imbalance_weight.is_finite() {
            return Err(SN_INVALID_ARGUMENT);
        }
        match cfg.mm.as_mut() {
            Some(mm) => mm.imbalance_weight = c.imbalance_weight,
            None => return Err(SN_INVALID_ARGUMENT),
        }
    }
    Ok(cfg)
}

/// Replaces the parameters `p` sets; `SN_INVALID_ARGUMENT` for a value out
/// of range or a parameter of an agent the run does not have.
pub fn apply_params(cfg: &mut SimConfig, p: &SnAgentParams) -> Result<(), i32> {
    let has = |bit: u32| p.set & bit != 0;
    let known = SN_PARAM_TOUCH_JOIN
        | SN_PARAM_MEAN_LIFETIME
        | SN_PARAM_NOISE_MU
        | SN_PARAM_P_CROSS
        | SN_PARAM_INFORMED_MU
        | SN_PARAM_SIGMA_SQ
        | SN_PARAM_FOLLOW_RATE
        | SN_PARAM_FOLLOW_FRACTION
        | SN_PARAM_PLACEMENT_EXPONENT
        | SN_PARAM_CROSSING_RUN_EXPONENT;
    let unit = |x: f64| x.is_finite() && (0.0..=1.0).contains(&x);
    let positive = |x: f64| x.is_finite() && x > 0.0;
    let ok = p.set & !known == 0
        && (!has(SN_PARAM_TOUCH_JOIN) || unit(p.touch_join))
        && (!has(SN_PARAM_MEAN_LIFETIME)
            || (p.mean_lifetime.is_finite() && p.mean_lifetime >= 0.0))
        && (!has(SN_PARAM_NOISE_MU) || positive(p.noise_mu))
        && (!has(SN_PARAM_P_CROSS) || unit(p.p_cross))
        && (!has(SN_PARAM_INFORMED_MU) || positive(p.informed_mu))
        && (!has(SN_PARAM_SIGMA_SQ) || (p.sigma_sq.is_finite() && p.sigma_sq >= 0.0))
        && (!has(SN_PARAM_FOLLOW_RATE) || (p.follow_rate.is_finite() && p.follow_rate >= 0.0))
        && (!has(SN_PARAM_FOLLOW_FRACTION) || unit(p.follow_fraction))
        && (!has(SN_PARAM_PLACEMENT_EXPONENT) || p.placement_exponent.is_finite())
        && (!has(SN_PARAM_CROSSING_RUN_EXPONENT)
            || (p.crossing_run_exponent.is_finite() && p.crossing_run_exponent >= 0.0));
    if !ok {
        return Err(SN_INVALID_ARGUMENT);
    }
    let noise_bits = SN_PARAM_TOUCH_JOIN
        | SN_PARAM_MEAN_LIFETIME
        | SN_PARAM_NOISE_MU
        | SN_PARAM_P_CROSS
        | SN_PARAM_FOLLOW_RATE
        | SN_PARAM_FOLLOW_FRACTION
        | SN_PARAM_PLACEMENT_EXPONENT
        | SN_PARAM_CROSSING_RUN_EXPONENT;
    if p.set & noise_bits != 0 {
        let n = cfg.noise.as_mut().ok_or(SN_INVALID_ARGUMENT)?;
        if has(SN_PARAM_TOUCH_JOIN) {
            n.touch_join = p.touch_join;
        }
        if has(SN_PARAM_MEAN_LIFETIME) {
            n.mean_lifetime = p.mean_lifetime;
        }
        if has(SN_PARAM_NOISE_MU) {
            n.hawkes.mu = p.noise_mu;
        }
        if has(SN_PARAM_P_CROSS) {
            n.p_cross_spread = p.p_cross;
        }
        if has(SN_PARAM_FOLLOW_RATE) {
            n.follow_rate = p.follow_rate;
        }
        if has(SN_PARAM_FOLLOW_FRACTION) {
            n.follow_fraction = p.follow_fraction;
        }
        if has(SN_PARAM_CROSSING_RUN_EXPONENT) {
            n.crossing_run_exponent = p.crossing_run_exponent;
        }
        if has(SN_PARAM_PLACEMENT_EXPONENT) {
            n.placement_exponent = p.placement_exponent;
        }
    }
    if has(SN_PARAM_INFORMED_MU) {
        cfg.informed.as_mut().ok_or(SN_INVALID_ARGUMENT)?.hawkes.mu = p.informed_mu;
    }
    if has(SN_PARAM_SIGMA_SQ) {
        cfg.fundamental.sigma_sq = p.sigma_sq;
        if let Some(mm) = cfg.mm.as_mut() {
            mm.sigma_sq = p.sigma_sq;
        }
    }
    Ok(())
}

/// Runs a simulation and stores its result in `*out`, to be freed with
/// `sn_sim_free`. On an error `*out` is null.
///
/// # Safety
/// `config` must be valid for a read and `out` for a write.
#[no_mangle]
pub unsafe extern "C" fn sn_sim_run(config: *const SnSimConfig, out: *mut *mut SnSim) -> i32 {
    // SAFETY: by the caller's contract; no parameters replaced.
    unsafe { sn_sim_run_with(config, std::ptr::null(), out) }
}

/// [`sn_sim_run`] with the agent parameters `params` sets (null: none).
///
/// # Safety
/// `config` must be valid for a read, `params` null or valid for a read,
/// and `out` valid for a write.
///
/// # Safety
/// `config` must be valid for a read and `out` for a write.
#[no_mangle]
pub unsafe extern "C" fn sn_sim_run_with(
    config: *const SnSimConfig,
    params: *const SnAgentParams,
    out: *mut *mut SnSim,
) -> i32 {
    guarded(|| {
        if config.is_null() || out.is_null() {
            return SN_NULL_POINTER;
        }
        // SAFETY: by the caller's contract.
        unsafe { *out = std::ptr::null_mut() };
        // SAFETY: by the caller's contract.
        let mut cfg = match config_from(unsafe { &*config }) {
            Ok(cfg) => cfg,
            Err(status) => return status,
        };
        if !params.is_null() {
            // SAFETY: non-null and valid by the caller's contract.
            if let Err(status) = apply_params(&mut cfg, unsafe { &*params }) {
                return status;
            }
        }
        let sim = Box::new(SnSim { result: run(&cfg) });
        // SAFETY: by the caller's contract.
        unsafe { *out = Box::into_raw(sim) };
        SN_OK
    })
}

/// Frees a run; null is ignored.
///
/// # Safety
/// `sim` must be null or a pointer from `sn_sim_run` not yet freed.
#[no_mangle]
pub unsafe extern "C" fn sn_sim_free(sim: *mut SnSim) {
    if !sim.is_null() {
        // SAFETY: the pointer came from `Box::into_raw` and is freed once.
        drop(unsafe { Box::from_raw(sim) });
    }
}

/// The scalar results of a run, as the C struct carries them.
pub fn summary_of(r: &SimResult) -> SnSimSummary {
    let mut s = SnSimSummary {
        events: r.stats.events,
        trades: r.stats.trades,
        final_mid: r.final_mid,
        has_final_best_bid: u8::from(r.final_best_bid.is_some()),
        final_best_bid: r.final_best_bid.unwrap_or(0),
        has_final_best_ask: u8::from(r.final_best_ask.is_some()),
        final_best_ask: r.final_best_ask.unwrap_or(0),
        mean_abs_gap: r.price_discovery.mean_abs_gap,
        mid_variance_per_second: r.price_discovery.mid_variance_per_second,
        final_value: r.price_discovery.final_value,
        ..SnSimSummary::default()
    };
    if let Some(mm) = r.mm.as_ref() {
        s.has_mm = 1;
        s.mm_pnl = mm.pnl;
        s.mm_inventory = mm.inventory;
        s.mm_bid_fills = mm.bid_fills;
        s.mm_ask_fills = mm.ask_fills;
        s.mm_maker_fills = mm.maker_fills;
        s.mm_taker_fills = mm.taker_fills;
        s.mm_quotes_placed = mm.quotes_placed;
        s.mm_fills = mm.markout.fills;
        s.mm_matured_fills = mm.markout.matured_fills;
        s.mm_effective_spread = mm.markout.effective_spread;
        s.mm_realised_spread = mm.markout.realised_spread;
        s.mm_adverse_selection = mm.markout.adverse_selection;
        s.mm_inventory_revaluation = mm.markout.inventory_revaluation;
        s.mm_inventory_mean = mm.inventory_risk.mean;
        s.mm_inventory_variance = mm.inventory_risk.variance;
        s.mm_max_abs_inventory = mm.inventory_risk.max_abs;
        s.mm_max_quote_distance = mm.max_quote_distance;
        s.mm_mean_effective_gamma = mm.mean_effective_gamma;
    }
    s
}

/// Each agent's counts, trust score and markouts, in the run's agent order.
pub fn agents_of(r: &SimResult) -> Vec<SnAgentStats> {
    r.stats
        .agents
        .iter()
        .map(|a| {
            let mut s = SnAgentStats {
                agent_id: a.agent_id,
                events: a.events,
                orders_placed: a.orders_placed,
                orders_rejected: a.orders_rejected,
                cancels: a.cancels,
                cancels_not_found: a.cancels_not_found,
                maker_fills: a.maker_fills,
                taker_fills: a.taker_fills,
                filled_quantity: a.filled_quantity,
                ..SnAgentStats::default()
            };
            if let Some(&(_, t)) = r.trust_scores.iter().find(|(id, _)| *id == a.agent_id) {
                s.has_trust = 1;
                s.trust = t;
            }
            if let Some(m) = r.agent_markout(a.agent_id) {
                s.has_markout = 1;
                s.markout_fills = m.fills;
                s.effective_spread = m.effective_spread;
                s.realised_spread = m.realised_spread;
                s.adverse_selection = m.adverse_selection;
            }
            s
        })
        .collect()
}

/// Copies the scalar results of a run.
///
/// # Safety
/// `sim` must be a live handle; `out` valid for a write.
#[no_mangle]
pub unsafe extern "C" fn sn_sim_summary(sim: *const SnSim, out: *mut SnSimSummary) -> i32 {
    guarded(|| {
        if sim.is_null() {
            return SN_NULL_POINTER;
        }
        // SAFETY: by the caller's contract.
        unsafe { write_out(out, summary_of(&(*sim).result)) }
    })
}

/// Copies each agent's counts, trust score and markouts.
///
/// # Safety
/// `sim` must be a live handle; `out` valid for `cap` writes; `total` valid.
#[no_mangle]
pub unsafe extern "C" fn sn_sim_agents(
    sim: *const SnSim,
    out: *mut SnAgentStats,
    cap: usize,
    total: *mut usize,
) -> i32 {
    guarded(|| {
        if sim.is_null() {
            return SN_NULL_POINTER;
        }
        // SAFETY: by the caller's contract.
        let agents = agents_of(unsafe { &(*sim).result });
        // SAFETY: by the caller's contract.
        unsafe { copy_out(&agents, out, cap, total) }
    })
}

/// Copies one series of the run's book-shape samples (`SN_SERIES_*`).
///
/// # Safety
/// `sim` must be a live handle; `out` valid for `cap` writes; `total` valid.
#[no_mangle]
pub unsafe extern "C" fn sn_sim_series(
    sim: *const SnSim,
    series: u32,
    out: *mut f64,
    cap: usize,
    total: *mut usize,
) -> i32 {
    guarded(|| {
        if sim.is_null() {
            return SN_NULL_POINTER;
        }
        // SAFETY: by the caller's contract.
        let shape = unsafe { &(*sim).result.book_shape };
        let counts: Vec<f64>;
        let src: &[f64] = match series {
            SN_SERIES_MIDS => &shape.mids,
            SN_SERIES_OFI => &shape.ofi,
            SN_SERIES_BID_DEPTH => &shape.bid_depth,
            SN_SERIES_ASK_DEPTH => &shape.ask_depth,
            SN_SERIES_SPREAD_COUNTS => {
                counts = shape.spread_counts.iter().map(|&n| n as f64).collect();
                &counts
            }
            SN_SERIES_GAP_COUNTS => {
                let found = shape.next_level_found as f64;
                counts = vec![
                    shape.side_samples as f64,
                    found,
                    shape.mean_next_level_gap * found,
                ];
                &counts
            }
            SN_SERIES_AGGRESSOR_SIGNS => {
                counts = shape
                    .aggressor_signs
                    .iter()
                    .map(|&s| f64::from(s))
                    .collect();
                &counts
            }
            _ => return SN_INVALID_ARGUMENT,
        };
        // SAFETY: by the caller's contract.
        unsafe { copy_out(src, out, cap, total) }
    })
}

/// Copies the lifetimes of one agent's cancelled orders, in microseconds,
/// in the order of the cancels; `SN_INVALID_ARGUMENT` if the agent is not in
/// the run.
///
/// # Safety
/// `sim` must be a live handle; `out` valid for `cap` writes; `total` valid.
#[no_mangle]
pub unsafe extern "C" fn sn_sim_cancel_lifetimes(
    sim: *const SnSim,
    agent_id: u32,
    out: *mut u64,
    cap: usize,
    total: *mut usize,
) -> i32 {
    guarded(|| {
        if sim.is_null() {
            return SN_NULL_POINTER;
        }
        // SAFETY: by the caller's contract.
        match unsafe { (*sim).result.stats.agent(agent_id) } {
            // SAFETY: by the caller's contract.
            Some(a) => unsafe { copy_out(&a.cancel_lifetimes_us, out, cap, total) },
            None => SN_INVALID_ARGUMENT,
        }
    })
}
