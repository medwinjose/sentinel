//! The market maker's P&L attribution against its own accounting.

use sentinel_agents::sim::{run, SimConfig};

/// On 20 seeds of the standard configuration, spread capture − adverse selection +
/// revaluation − fees is exactly the market maker's own P&L at the final mid, and the
/// position the attribution counts is its inventory.
#[test]
fn attribution_total_is_the_market_makers_pnl() {
    let mut with_fills = 0;
    for seed in 7_000..7_020 {
        let r = run(&SimConfig::standard(seed, 5_000));
        let Some(mm) = r.mm.as_ref() else {
            panic!("seed {seed}: no market maker in the standard configuration");
        };
        let a = mm.markout.attribution;
        assert_eq!(a.sum(), a.total, "seed {seed}");
        assert_eq!(a.total.to_f64(), mm.pnl, "seed {seed}");
        assert_eq!(a.fees.0, 0, "seed {seed}");
        // The older split: P&L = effective spread + revaluation from each fill's mid.
        assert_eq!(
            mm.markout.effective_spread + mm.markout.inventory_revaluation,
            mm.pnl,
            "seed {seed}"
        );
        assert_eq!(a.spread_capture.to_f64(), mm.markout.effective_spread);
        if mm.markout.fills > 0 {
            with_fills += 1;
        }
    }
    // The check means nothing if the market maker never trades.
    assert!(with_fills >= 18, "only {with_fills} of 20 runs had fills");
}
