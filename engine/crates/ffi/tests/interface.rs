//! The C interface against the Rust calls it forwards to: every value a run
//! returns through `sn_sim_*` equals the same field of `sim::run` on the
//! configuration built here directly (floats bit for bit), and bad input
//! returns a status code instead of crashing.

use sentinel_agents::sim::{run, SimConfig, SimResult};
use sentinel_ffi::*;

fn c_config(preset: u32, seed: u64, steps: u64, strength: f64, spoofer_mode: u32) -> SnSimConfig {
    SnSimConfig {
        preset,
        seed,
        steps,
        trust_modifier_strength: strength,
        spoofer_mode,
        override_imbalance_weight: 0,
        imbalance_weight: 0.0,
    }
}

/// The configuration the C config should describe, built without
/// `config_from`.
fn rust_config(
    preset: u32,
    seed: u64,
    steps: usize,
    strength: f64,
    spoofer_mode: u32,
) -> SimConfig {
    let mut cfg = match preset {
        SN_PRESET_STANDARD => SimConfig::standard(seed, steps),
        SN_PRESET_ADAPTIVE => SimConfig::adaptive(seed, steps),
        SN_PRESET_ESTIMATED => SimConfig::estimated(seed, steps),
        _ => SimConfig::adaptive_vs_mm(seed, steps),
    }
    .with_trust_modifier(strength);
    if spoofer_mode == SN_SPOOFER_ABSENT {
        cfg.spoofer = None;
    }
    if spoofer_mode == SN_SPOOFER_NO_LAYERING {
        if let Some(s) = cfg.spoofer.as_mut() {
            s.layering = false;
        }
    }
    cfg
}

struct Run {
    summary: SnSimSummary,
    agents: Vec<SnAgentStats>,
    mids: Vec<f64>,
    ofi: Vec<f64>,
    bid_depth: Vec<f64>,
    spread_counts: Vec<f64>,
    gap_counts: Vec<f64>,
    aggressor_signs: Vec<f64>,
    lifetimes_noise: Option<Vec<u64>>,
}

fn series(sim: *const SnSim, which: u32) -> Vec<f64> {
    let mut total = 0usize;
    assert_eq!(
        unsafe { sn_sim_series(sim, which, std::ptr::null_mut(), 0, &mut total) },
        SN_OK
    );
    let mut v = vec![0.0; total];
    assert_eq!(
        unsafe { sn_sim_series(sim, which, v.as_mut_ptr(), total, &mut total) },
        SN_OK
    );
    v
}

fn run_c(cfg: &SnSimConfig) -> Run {
    run_c_with(cfg, None)
}

fn run_c_with(cfg: &SnSimConfig, params: Option<&SnAgentParams>) -> Run {
    let mut sim: *mut SnSim = std::ptr::null_mut();
    let p = params.map_or(std::ptr::null(), |p| p as *const SnAgentParams);
    assert_eq!(unsafe { sn_sim_run_with(cfg, p, &mut sim) }, SN_OK);
    assert!(!sim.is_null());
    let mut summary = SnSimSummary::default();
    assert_eq!(unsafe { sn_sim_summary(sim, &mut summary) }, SN_OK);
    let mut total = 0usize;
    assert_eq!(
        unsafe { sn_sim_agents(sim, std::ptr::null_mut(), 0, &mut total) },
        SN_OK
    );
    let mut agents = vec![SnAgentStats::default(); total];
    assert_eq!(
        unsafe { sn_sim_agents(sim, agents.as_mut_ptr(), total, &mut total) },
        SN_OK
    );
    let mut n = 0usize;
    let lifetimes_noise =
        if unsafe { sn_sim_cancel_lifetimes(sim, 1, std::ptr::null_mut(), 0, &mut n) } == SN_OK {
            let mut v = vec![0u64; n];
            assert_eq!(
                unsafe { sn_sim_cancel_lifetimes(sim, 1, v.as_mut_ptr(), n, &mut n) },
                SN_OK
            );
            Some(v)
        } else {
            None
        };
    let out = Run {
        summary,
        agents,
        mids: series(sim, SN_SERIES_MIDS),
        ofi: series(sim, SN_SERIES_OFI),
        bid_depth: series(sim, SN_SERIES_BID_DEPTH),
        spread_counts: series(sim, SN_SERIES_SPREAD_COUNTS),
        gap_counts: series(sim, SN_SERIES_GAP_COUNTS),
        aggressor_signs: series(sim, SN_SERIES_AGGRESSOR_SIGNS),
        lifetimes_noise,
    };
    unsafe { sn_sim_free(sim) };
    out
}

fn bits(v: &[f64]) -> Vec<u64> {
    v.iter().map(|x| x.to_bits()).collect()
}

fn assert_same(c: &Run, r: &SimResult) {
    let s = &c.summary;
    assert_eq!(s.events, r.stats.events);
    assert_eq!(s.trades, r.stats.trades);
    assert_eq!(s.final_mid.to_bits(), r.final_mid.to_bits());
    assert_eq!(
        (s.has_final_best_bid == 1).then_some(s.final_best_bid),
        r.final_best_bid
    );
    assert_eq!(
        (s.has_final_best_ask == 1).then_some(s.final_best_ask),
        r.final_best_ask
    );
    assert_eq!(
        s.mean_abs_gap.to_bits(),
        r.price_discovery.mean_abs_gap.to_bits()
    );
    assert_eq!(
        s.mid_variance_per_second.to_bits(),
        r.price_discovery.mid_variance_per_second.to_bits()
    );
    assert_eq!(s.final_value, r.price_discovery.final_value);
    match r.mm.as_ref() {
        None => assert_eq!(s.has_mm, 0),
        Some(mm) => {
            assert_eq!(s.has_mm, 1);
            assert_eq!(s.mm_pnl.to_bits(), mm.pnl.to_bits());
            assert_eq!(s.mm_inventory, mm.inventory);
            assert_eq!(
                (s.mm_bid_fills, s.mm_ask_fills),
                (mm.bid_fills, mm.ask_fills)
            );
            assert_eq!(
                (s.mm_maker_fills, s.mm_taker_fills),
                (mm.maker_fills, mm.taker_fills)
            );
            assert_eq!(s.mm_quotes_placed, mm.quotes_placed);
            assert_eq!(s.mm_fills, mm.markout.fills);
            assert_eq!(s.mm_matured_fills, mm.markout.matured_fills);
            let f = |a: f64, b: f64| assert_eq!(a.to_bits(), b.to_bits());
            f(s.mm_effective_spread, mm.markout.effective_spread);
            f(s.mm_realised_spread, mm.markout.realised_spread);
            f(s.mm_adverse_selection, mm.markout.adverse_selection);
            f(s.mm_inventory_revaluation, mm.markout.inventory_revaluation);
            f(s.mm_inventory_mean, mm.inventory_risk.mean);
            f(s.mm_inventory_variance, mm.inventory_risk.variance);
            assert_eq!(s.mm_max_abs_inventory, mm.inventory_risk.max_abs);
            f(s.mm_max_quote_distance, mm.max_quote_distance);
            f(s.mm_mean_effective_gamma, mm.mean_effective_gamma);
        }
    }
    assert_eq!(c.agents.len(), r.stats.agents.len());
    for (a, b) in c.agents.iter().zip(&r.stats.agents) {
        assert_eq!(a.agent_id, b.agent_id);
        assert_eq!(
            (
                a.events,
                a.orders_placed,
                a.orders_rejected,
                a.cancels,
                a.cancels_not_found
            ),
            (
                b.events,
                b.orders_placed,
                b.orders_rejected,
                b.cancels,
                b.cancels_not_found
            )
        );
        assert_eq!(
            (a.maker_fills, a.taker_fills, a.filled_quantity),
            (b.maker_fills, b.taker_fills, b.filled_quantity)
        );
        let trust = r
            .trust_scores
            .iter()
            .find(|(id, _)| *id == b.agent_id)
            .map(|t| t.1);
        assert_eq!(
            (a.has_trust == 1).then_some(a.trust.to_bits()),
            trust.map(f64::to_bits)
        );
        let m = r.agent_markout(b.agent_id);
        assert_eq!(a.has_markout == 1, m.is_some());
        if let Some(m) = m {
            assert_eq!(a.markout_fills, m.fills);
            assert_eq!(a.adverse_selection.to_bits(), m.adverse_selection.to_bits());
            assert_eq!(a.effective_spread.to_bits(), m.effective_spread.to_bits());
            assert_eq!(a.realised_spread.to_bits(), m.realised_spread.to_bits());
        }
    }
    assert_eq!(bits(&c.mids), bits(&r.book_shape.mids));
    assert_eq!(bits(&c.ofi), bits(&r.book_shape.ofi));
    assert_eq!(bits(&c.bid_depth), bits(&r.book_shape.bid_depth));
    let counts: Vec<f64> = r
        .book_shape
        .spread_counts
        .iter()
        .map(|&n| n as f64)
        .collect();
    assert_eq!(bits(&c.spread_counts), bits(&counts));
    let s = &r.book_shape;
    let found = s.next_level_found as f64;
    assert_eq!(
        bits(&c.gap_counts),
        bits(&[s.side_samples as f64, found, s.mean_next_level_gap * found])
    );
    let signs: Vec<f64> = s.aggressor_signs.iter().map(|&x| f64::from(x)).collect();
    assert_eq!(bits(&c.aggressor_signs), bits(&signs));
    assert_eq!(
        c.lifetimes_noise,
        r.stats.agent(1).map(|a| a.cancel_lifetimes_us.clone())
    );
}

#[test]
fn runs_through_the_interface_equal_direct_runs() {
    let cases = [
        (SN_PRESET_STANDARD, SN_SPOOFER_PRESET),
        (SN_PRESET_STANDARD, SN_SPOOFER_ABSENT),
        (SN_PRESET_STANDARD, SN_SPOOFER_NO_LAYERING),
        (SN_PRESET_ADAPTIVE, SN_SPOOFER_PRESET),
        (SN_PRESET_ADAPTIVE_VS_MM, SN_SPOOFER_PRESET),
        (SN_PRESET_ESTIMATED, SN_SPOOFER_PRESET),
        (SN_PRESET_ESTIMATED, SN_SPOOFER_ABSENT),
    ];
    let mut checked = 0;
    for (preset, mode) in cases {
        for seed in [1u64, 7, 42] {
            for strength in [0.0, 10.0] {
                let c = run_c(&c_config(preset, seed, 1500, strength, mode));
                let r = run(&rust_config(preset, seed, 1500, strength, mode));
                assert_same(&c, &r);
                checked += 1;
            }
        }
    }
    assert_eq!(checked, 42);
}

#[test]
fn imbalance_weight_override_reaches_the_market_maker() {
    let mut c = c_config(SN_PRESET_STANDARD, 3, 1500, 0.0, SN_SPOOFER_PRESET);
    c.override_imbalance_weight = 1;
    c.imbalance_weight = 0.0;
    let mut cfg = SimConfig::standard(3, 1500);
    if let Some(mm) = cfg.mm.as_mut() {
        mm.imbalance_weight = 0.0;
    }
    let got = run_c(&c);
    assert_same(&got, &run(&cfg));
    // ψ = 0 and the default ψ = 2 give different runs on this seed.
    let default = run_c(&c_config(
        SN_PRESET_STANDARD,
        3,
        1500,
        0.0,
        SN_SPOOFER_PRESET,
    ));
    assert_ne!(got.summary, default.summary);
}

/// Every agent parameter the interface can set reaches the run: the run
/// equals a direct run of the configuration changed the same way, and
/// differs from the preset's run.
#[test]
fn agent_parameters_reach_the_run() {
    let c = c_config(SN_PRESET_ESTIMATED, 8, 20_000, 0.0, SN_SPOOFER_ABSENT);
    let p = SnAgentParams {
        set: 1023,
        touch_join: 0.3,
        mean_lifetime: 1.5,
        noise_mu: 20.0,
        p_cross: 0.02,
        informed_mu: 3.0,
        sigma_sq: 50.0,
        follow_rate: 2.0,
        follow_fraction: 0.4,
        placement_exponent: -1.2,
        crossing_run_exponent: 1.3,
    };
    let mut cfg = SimConfig::estimated(8, 20_000);
    cfg.spoofer = None;
    if let Some(n) = cfg.noise.as_mut() {
        n.touch_join = 0.3;
        n.mean_lifetime = 1.5;
        n.hawkes.mu = 20.0;
        n.p_cross_spread = 0.02;
        n.follow_rate = 2.0;
        n.follow_fraction = 0.4;
        n.placement_exponent = -1.2;
        n.crossing_run_exponent = 1.3;
    }
    if let Some(i) = cfg.informed.as_mut() {
        i.hawkes.mu = 3.0;
    }
    cfg.fundamental.sigma_sq = 50.0;
    if let Some(mm) = cfg.mm.as_mut() {
        mm.sigma_sq = 50.0;
    }
    let got = run_c_with(&c, Some(&p));
    assert_same(&got, &run(&cfg));
    let preset = run_c(&c);
    assert_ne!(got.summary, preset.summary);
    // Each parameter alone changes the run.
    // (the fraction has an effect only with a rate).
    for bit in [1u32, 2, 4, 8, 16, 32, 64, 256, 512] {
        let one = run_c_with(&c, Some(&SnAgentParams { set: bit, ..p }));
        assert_ne!(one.summary, preset.summary, "parameter bit {bit}");
    }
    let follow = |set| run_c_with(&c, Some(&SnAgentParams { set, ..p })).summary;
    assert_ne!(follow(64), follow(64 | 128));
    // No bit set: the preset's run.
    assert_eq!(
        run_c_with(&c, Some(&SnAgentParams { set: 0, ..p })).summary,
        preset.summary
    );
    assert!(!got.aggressor_signs.is_empty());
    assert!(got.aggressor_signs.iter().all(|&s| s == 1.0 || s == -1.0));
}

#[test]
fn bad_agent_parameters_are_rejected() {
    let c = c_config(SN_PRESET_ESTIMATED, 1, 100, 0.0, SN_SPOOFER_ABSENT);
    let base = SnAgentParams::default();
    let bad = [
        SnAgentParams {
            set: 64,
            follow_rate: -1.0,
            ..base
        },
        SnAgentParams {
            set: 128,
            follow_fraction: 1.1,
            ..base
        },
        SnAgentParams {
            set: 256,
            placement_exponent: f64::INFINITY,
            ..base
        },
        SnAgentParams {
            set: 512,
            crossing_run_exponent: -0.1,
            ..base
        },
        SnAgentParams {
            set: 1,
            touch_join: 1.5,
            ..base
        },
        SnAgentParams {
            set: 1,
            touch_join: f64::NAN,
            ..base
        },
        SnAgentParams {
            set: 2,
            mean_lifetime: -1.0,
            ..base
        },
        SnAgentParams {
            set: 4,
            noise_mu: 0.0,
            ..base
        },
        SnAgentParams {
            set: 8,
            p_cross: -0.1,
            ..base
        },
        SnAgentParams {
            set: 16,
            informed_mu: f64::INFINITY,
            ..base
        },
        SnAgentParams {
            set: 32,
            sigma_sq: -2.0,
            ..base
        },
        SnAgentParams { set: 1024, ..base },
    ];
    for p in bad {
        let mut sim: *mut SnSim = std::ptr::null_mut();
        assert_eq!(
            unsafe { sn_sim_run_with(&c, &p, &mut sim) },
            SN_INVALID_ARGUMENT,
            "{p:?}"
        );
        assert!(sim.is_null());
    }
    // A parameter of an agent the run does not have.
    let two = c_config(SN_PRESET_ADAPTIVE_VS_MM, 1, 100, 0.0, SN_SPOOFER_PRESET);
    for p in [
        SnAgentParams {
            set: 16,
            informed_mu: 1.0,
            ..base
        },
        SnAgentParams {
            set: 1,
            touch_join: 0.5,
            ..base
        },
    ] {
        let mut sim: *mut SnSim = std::ptr::null_mut();
        assert_eq!(
            unsafe { sn_sim_run_with(&two, &p, &mut sim) },
            SN_INVALID_ARGUMENT
        );
    }
}

#[test]
fn bad_configurations_are_rejected() {
    let ok = c_config(SN_PRESET_STANDARD, 1, 100, 0.0, SN_SPOOFER_PRESET);
    let bad = [
        SnSimConfig { preset: 5, ..ok },
        SnSimConfig { steps: 0, ..ok },
        SnSimConfig {
            trust_modifier_strength: f64::NAN,
            ..ok
        },
        SnSimConfig {
            trust_modifier_strength: -1.0,
            ..ok
        },
        SnSimConfig {
            trust_modifier_strength: f64::INFINITY,
            ..ok
        },
        SnSimConfig {
            spoofer_mode: 3,
            ..ok
        },
        SnSimConfig {
            preset: SN_PRESET_ADAPTIVE,
            spoofer_mode: SN_SPOOFER_NO_LAYERING,
            ..ok
        },
        SnSimConfig {
            override_imbalance_weight: 1,
            imbalance_weight: f64::NAN,
            ..ok
        },
    ];
    for cfg in bad {
        // A non-null start value, so the test sees the call reset it to null.
        let mut sim: *mut SnSim = std::ptr::dangling_mut::<SnSim>();
        assert_eq!(
            unsafe { sn_sim_run(&cfg, &mut sim) },
            SN_INVALID_ARGUMENT,
            "{cfg:?}"
        );
        assert!(sim.is_null());
    }
    let mut sim: *mut SnSim = std::ptr::null_mut();
    assert_eq!(
        unsafe { sn_sim_run(std::ptr::null(), &mut sim) },
        SN_NULL_POINTER
    );
    assert_eq!(
        unsafe { sn_sim_run(&ok, std::ptr::null_mut()) },
        SN_NULL_POINTER
    );
    let mut s = SnSimSummary::default();
    assert_eq!(
        unsafe { sn_sim_summary(std::ptr::null(), &mut s) },
        SN_NULL_POINTER
    );
    unsafe { sn_sim_free(std::ptr::null_mut()) };
}

#[test]
fn series_and_lifetimes_check_their_arguments() {
    let mut sim: *mut SnSim = std::ptr::null_mut();
    let cfg = c_config(SN_PRESET_ADAPTIVE_VS_MM, 1, 200, 0.0, SN_SPOOFER_PRESET);
    assert_eq!(unsafe { sn_sim_run(&cfg, &mut sim) }, SN_OK);
    let mut total = 0usize;
    assert_eq!(
        unsafe { sn_sim_series(sim, 9, std::ptr::null_mut(), 0, &mut total) },
        SN_INVALID_ARGUMENT
    );
    // No noise trader in this preset.
    assert_eq!(
        unsafe { sn_sim_cancel_lifetimes(sim, 1, std::ptr::null_mut(), 0, &mut total) },
        SN_INVALID_ARGUMENT
    );
    // A buffer smaller than the series receives a prefix and the full length.
    assert_eq!(
        unsafe { sn_sim_series(sim, SN_SERIES_MIDS, std::ptr::null_mut(), 0, &mut total) },
        SN_OK
    );
    assert!(total > 3);
    let mut two = [0.0f64; 2];
    let mut t2 = 0usize;
    assert_eq!(
        unsafe { sn_sim_series(sim, SN_SERIES_MIDS, two.as_mut_ptr(), 2, &mut t2) },
        SN_OK
    );
    assert_eq!(t2, total);
    assert_eq!(
        unsafe { sn_sim_series(sim, SN_SERIES_MIDS, std::ptr::null_mut(), 2, &mut t2) },
        SN_NULL_POINTER
    );
    assert_eq!(
        unsafe {
            sn_sim_series(
                sim,
                SN_SERIES_MIDS,
                two.as_mut_ptr(),
                2,
                std::ptr::null_mut(),
            )
        },
        SN_NULL_POINTER
    );
    unsafe { sn_sim_free(sim) };
}

fn order(id: u64, agent: u32, side: u8, price: i64, quantity: u64) -> SnOrder {
    SnOrder {
        id,
        agent_id: agent,
        side,
        price,
        quantity,
        timestamp: id,
    }
}

#[test]
fn book_calls_forward_to_the_book() {
    let b = sn_book_new();
    assert!(!b.is_null());
    let mut n = 0usize;
    unsafe {
        assert_eq!(sn_book_add(b, &order(1, 7, 1, 101, 5), &mut n), SN_OK);
        assert_eq!(sn_book_add(b, &order(2, 8, 1, 102, 5), &mut n), SN_OK);
        assert_eq!(sn_book_add(b, &order(3, 9, 1, 101, 5), &mut n), SN_OK);
        assert_eq!(n, 0);
        // A bid for 12 at 102 takes 5 from id 1, 5 from id 3 (time priority
        // at 101), then 2 from id 2 at 102.
        assert_eq!(sn_book_add(b, &order(4, 6, 0, 102, 12), &mut n), SN_OK);
        assert_eq!(n, 3);
        let mut trades = [SnTrade::default(); 3];
        let mut total = 0usize;
        assert_eq!(sn_book_trades(b, trades.as_mut_ptr(), 3, &mut total), SN_OK);
        let got: Vec<(u64, u32, u32, u8, i64, u64)> = trades
            .iter()
            .map(|t| {
                (
                    t.maker_order_id,
                    t.maker_agent_id,
                    t.taker_agent_id,
                    t.taker_side,
                    t.price,
                    t.quantity,
                )
            })
            .collect();
        assert_eq!(
            got,
            vec![
                (1, 7, 6, 0, 101, 5),
                (3, 9, 6, 0, 101, 5),
                (2, 8, 6, 0, 102, 2)
            ]
        );
        let mut p = 0i64;
        assert_eq!(sn_book_best(b, 1, &mut p), SN_OK);
        assert_eq!(p, 102);
        assert_eq!(sn_book_best(b, 0, &mut p), SN_EMPTY);
        let mut o = SnOrder::default();
        assert_eq!(sn_book_order(b, 2, &mut o), SN_OK);
        assert_eq!((o.quantity, o.side, o.agent_id), (3, 1, 8));
        let mut q = 0u64;
        assert_eq!(sn_book_depth_within(b, 1, 0, -1, &mut q), SN_OK);
        assert_eq!(q, 3);
        assert_eq!(sn_book_depth_within(b, 1, 0, 8, &mut q), SN_OK);
        assert_eq!(q, 0);
        assert_eq!(
            sn_book_depth_within(b, 1, 0, i64::from(u32::MAX) + 1, &mut q),
            SN_INVALID_ARGUMENT
        );
        // Errors.
        assert_eq!(
            sn_book_add(b, &order(2, 8, 1, 105, 1), &mut n),
            SN_DUPLICATE_ORDER_ID
        );
        assert_eq!(
            sn_book_add(b, &order(5, 8, 1, 0, 1), &mut n),
            SN_INVALID_PRICE
        );
        assert_eq!(
            sn_book_add(b, &order(5, 8, 1, 10, 0), &mut n),
            SN_INVALID_QUANTITY
        );
        assert_eq!(
            sn_book_add(b, &order(5, 8, 2, 10, 1), &mut n),
            SN_INVALID_ARGUMENT
        );
        assert_eq!(sn_book_trades(b, trades.as_mut_ptr(), 3, &mut total), SN_OK);
        assert_eq!(total, 0, "a rejected order leaves no trades");
        assert_eq!(sn_book_cancel(b, 2), SN_OK);
        assert_eq!(sn_book_cancel(b, 2), SN_ORDER_NOT_FOUND);
        assert_eq!(
            sn_book_levels(b, 1, std::ptr::null_mut(), 0, &mut total),
            SN_OK
        );
        assert_eq!(total, 0);
        assert_eq!(sn_book_best(b, 2, &mut p), SN_INVALID_ARGUMENT);
        assert_eq!(
            sn_book_add(std::ptr::null_mut(), &order(9, 1, 0, 1, 1), &mut n),
            SN_NULL_POINTER
        );
        assert_eq!(sn_book_add(b, std::ptr::null(), &mut n), SN_NULL_POINTER);
        assert_eq!(sn_book_cancel(std::ptr::null_mut(), 1), SN_NULL_POINTER);
        sn_book_free(b);
        sn_book_free(std::ptr::null_mut());
    }
}

#[test]
fn levels_come_out_best_price_first_in_time_priority() {
    let b = sn_book_new();
    let mut n = 0usize;
    unsafe {
        for (id, price) in [(1u64, 100i64), (2, 99), (3, 100), (4, 98), (5, 99)] {
            assert_eq!(sn_book_add(b, &order(id, 1, 0, price, id), &mut n), SN_OK);
        }
        let mut out = [SnOrder::default(); 5];
        let mut total = 0usize;
        assert_eq!(sn_book_levels(b, 0, out.as_mut_ptr(), 5, &mut total), SN_OK);
        assert_eq!(total, 5);
        let ids: Vec<u64> = out.iter().map(|o| o.id).collect();
        assert_eq!(ids, vec![1, 3, 2, 5, 4]);
        sn_book_free(b);
    }
}

#[test]
fn abi_version_is_stated() {
    assert_eq!(sn_abi_version(), SN_ABI_VERSION);
}
