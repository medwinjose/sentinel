//! A feed publisher and divergence-checking replicas following the
//! committed log of the simulated cluster.

use sentinel_gateway::consensus_observers::ObserverConfig;
use sentinel_gateway::consensus_sim::{run, SimConfig, SimReport};

fn small(seed: u64, nodes: u32) -> SimConfig {
    let mut c = SimConfig::new(seed, nodes);
    c.requests_per_client = 100;
    c
}

fn watched(mut c: SimConfig) -> SimConfig {
    c.observers = ObserverConfig {
        subscribers: 3,
        replicas: 3,
        hash_every: 20,
        ..ObserverConfig::default()
    };
    c
}

/// The report's fields that do not depend on the observers or the clock.
fn without_observers(r: &SimReport) -> String {
    let mut r = r.clone();
    r.observers = None;
    r.check_us = 0;
    format!("{r:?}")
}

#[test]
fn observers_change_nothing_the_cluster_does() {
    for (seed, nodes) in [(1, 3), (2, 3), (3, 5)] {
        let plain = run(small(seed, nodes));
        let seen = run(watched(small(seed, nodes)));
        assert!(plain.passed(), "{:?}", plain.violations);
        assert!(plain.observers.is_none());
        assert_eq!(without_observers(&plain), without_observers(&seen));
    }
}

#[test]
fn subscribers_and_replicas_end_with_the_committed_state() {
    for (seed, nodes) in [(1, 3), (4, 3), (5, 5)] {
        let r = run(watched(small(seed, nodes)));
        assert!(r.passed(), "seed {seed}: {:?}", r.violations);
        let o = r.observers.clone().unwrap_or_default();
        assert_eq!(o.records, r.committed);
        assert!(o.feed_sent > 0 && o.agreed > 0, "{o:?}");
        assert!(o.flagged.is_empty());
    }
}

#[test]
fn the_feed_recovers_from_loss() {
    // Faults run with loss and duplication: subscribers see gaps and
    // recover from them.
    let r = run(watched(small(6, 3)));
    assert!(r.passed(), "{:?}", r.violations);
    let o = r.observers.unwrap_or_default();
    assert!(o.feed_lost > 0 && o.feed_duplicated > 0, "{o:?}");
    assert!(o.feed_reordered > 0 && o.feed_gaps > 0, "{o:?}");
}

#[test]
fn without_faults_the_feed_loses_nothing() {
    let mut c = watched(small(9, 3));
    c.fault_share = 0.0;
    let r = run(c);
    assert!(r.passed(), "{:?}", r.violations);
    let o = r.observers.unwrap_or_default();
    // Delays still reorder messages, so gaps open and close.
    assert_eq!((o.feed_lost, o.feed_duplicated), (0, 0), "{o:?}");
    assert!(o.feed_reordered > 0, "{o:?}");
}

#[test]
fn a_replica_wrong_after_the_last_checkpoint_is_reported() {
    // No checkpoint falls after the bad record: the monitor cannot flag
    // it, and the final comparison must.
    let mut c = watched(small(10, 3));
    c.observers.hash_every = 1 << 40;
    c.observers.misapply = Some((3, 33));
    let r = run(c);
    let o = r.observers.clone().unwrap_or_default();
    assert!(o.flagged.is_empty() && o.agreed == 0, "{o:?}");
    assert!(
        r.violations
            .iter()
            .any(|v| v.starts_with("replica 3 ") && v.contains("differs")),
        "{:?}",
        r.violations
    );
}

#[test]
fn a_replica_that_misapplies_is_flagged_at_the_next_checkpoint() {
    let mut c = watched(small(7, 3));
    c.observers.misapply = Some((2, 33));
    let r = run(c);
    let o = r.observers.clone().unwrap_or_default();
    assert_eq!(o.flagged, vec![(2, 40)], "{o:?}");
    assert_eq!(o.rebuilt, 1, "{o:?}");
    // The flag is reported; the rebuilt replica ends with the right state.
    assert_eq!(
        r.violations,
        vec!["replica 2 flagged at checkpoint 40".to_string()]
    );
}

#[test]
fn a_publisher_that_skips_a_record_leaves_wrong_books() {
    let mut c = watched(small(8, 3));
    c.observers.skip_record = Some(30);
    let r = run(c);
    assert!(
        r.violations
            .iter()
            .any(|v| v.contains("subscriber") && v.contains("differs")),
        "{:?}",
        r.violations
    );
}

/// The planted faults on 20 seeds each.
#[test]
#[ignore = "long: run in a release build"]
fn planted_faults_are_found_on_twenty_seeds() {
    for seed in 8301..=8320 {
        let mut c = watched(SimConfig::new(seed, 3));
        c.observers.misapply = Some((2, 133));
        let r = run(c);
        let o = r.observers.clone().unwrap_or_default();
        assert_eq!(o.flagged, vec![(2, 140)], "seed {seed}: {o:?}");
        assert_eq!(o.rebuilt, 1, "seed {seed}: {o:?}");

        let mut c = watched(SimConfig::new(seed, 3));
        c.observers.skip_record = Some(130);
        let r = run(c);
        assert!(
            r.violations
                .iter()
                .any(|v| v.contains("subscriber") && v.contains("differs")),
            "seed {seed}: {:?}",
            r.violations
        );
    }
}
