//! With every latency 0 the agents as network clients reproduce the
//! in-process run exactly, and the wire is used cleanly.

use sentinel_agents::sim::{run, run_on, SimConfig, SimResult};
use sentinel_netsim::{NetConfig, NetStats, NetVenue};

/// The whole result as text. The adaptive spoofer's Q-table is a hash map,
/// whose order differs between two maps with equal contents, so its entries
/// are written sorted.
fn canonical(r: &SimResult) -> String {
    let mut r = r.clone();
    let mut entries: Vec<String> = r
        .adaptive_q_table
        .take()
        .map(|q| q.iter().map(|e| format!("{e:?}")).collect())
        .unwrap_or_default();
    entries.sort();
    format!("{r:?} {entries:?}")
}

/// The networked run's result and what its clients saw.
fn networked(cfg: &SimConfig, check_views: bool) -> (String, NetStats) {
    let mut net = NetConfig::sequenced();
    net.check_views = check_views;
    let mut venue = NetVenue::new(net);
    let r = run_on(cfg, &mut venue);
    (canonical(&r), venue.finish())
}

/// The whole result of the networked run equals the in-process run's, and
/// nothing went wrong on the wire; with `check_views`, every agent's view
/// answered every query as the exchange's book did after every poll.
fn assert_same(cfg: &SimConfig, check_views: bool) {
    let want = canonical(&run(cfg));
    let (got, stats) = networked(cfg, check_views);
    assert!(stats.clean(), "seed {}: {stats:?}", cfg.seed);
    assert!(stats.requests_sent > 0 && stats.reports_received > 0);
    assert!(stats.feed_messages_received > 0);
    if check_views {
        assert!(stats.view_checks > 0);
    }
    assert!(got == want, "seed {}: the networked run differs", cfg.seed);
}

/// Every configuration, 20 seeds of 5 000 events each, views checked in
/// the first 10. About 20 s in a release build, several minutes in a debug
/// build: `cargo test -p sentinel-netsim --release -- --ignored`.
const EVENTS: usize = 5_000;
const SEEDS: std::ops::Range<u64> = 7100..7120;

fn configurations(seed: u64, events: usize) -> [SimConfig; 4] {
    [
        SimConfig::standard(seed, events).with_trust_modifier(10.0),
        SimConfig::estimated(seed, events),
        SimConfig::following(seed, events),
        SimConfig::adaptive(seed, events),
    ]
}

#[test]
fn golden_configurations() {
    assert_same(
        &SimConfig::standard(42, 2000).with_trust_modifier(10.0),
        true,
    );
    assert_same(&SimConfig::adaptive(42, 2000), true);
}

/// Two seeds of every configuration, short enough for every test run.
#[test]
fn every_configuration() {
    for seed in [7100, 7101] {
        for cfg in configurations(seed, 1_000) {
            assert_same(&cfg, true);
        }
    }
}

#[test]
#[ignore = "long: run in a release build"]
fn twenty_seeds_of_every_configuration() {
    for seed in SEEDS {
        for cfg in configurations(seed, EVENTS) {
            assert_same(&cfg, seed < 7110);
        }
    }
}
