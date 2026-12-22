//! The replicated sequencer on loopback TCP: nodes on their own threads,
//! logs in temporary directories, a client that follows the leader.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use sentinel_gateway::client::Client;
use sentinel_gateway::consensus::NodeConfig;
use sentinel_gateway::consensus_net::{start_cluster, wait_for_leader, NetNode};
use sentinel_gateway::gateway::GatewayConfig;
use sentinel_gateway::protocol::{Report, Request, ServerMsg, SIDE_ASK, SIDE_BID};

/// A bound on waiting for a leader or an answer; the test checks that they
/// come, not how fast.
const LIMIT: Duration = Duration::from_secs(20);

/// Fresh directories under the system temp directory, removed when dropped.
struct Dirs(PathBuf, Vec<PathBuf>);

impl Dirs {
    fn new(n: u32) -> Self {
        let base = std::env::temp_dir().join(format!(
            "sentinel-consensus-tcp-{}-{:?}-{}",
            std::process::id(),
            std::thread::current().id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let dirs: Vec<PathBuf> = (1..=n).map(|i| base.join(format!("node{i}"))).collect();
        for d in &dirs {
            fs::create_dir_all(d).unwrap();
        }
        Dirs(base, dirs)
    }
}

impl Drop for Dirs {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn order(i: u64) -> Request {
    Request::NewOrder {
        cl_ord_id: i,
        side: if i.is_multiple_of(2) {
            SIDE_BID
        } else {
            SIDE_ASK
        },
        price: 100,
        quantity: 1,
    }
}

/// Waits for the answer (acknowledgement or reject) to order `id`.
fn answered(c: &mut Client, id: u64) {
    let deadline = Instant::now() + LIMIT;
    while Instant::now() < deadline {
        if let Some(ServerMsg::App { report, .. }) = c.recv(Duration::from_millis(50)).unwrap() {
            match report {
                Report::Ack { cl_ord_id, .. } | Report::Reject { cl_ord_id, .. }
                    if cl_ord_id == id =>
                {
                    return;
                }
                _ => {}
            }
        }
    }
    panic!("no answer to order {id}");
}

#[test]
fn a_cluster_on_loopback_tcp_fails_over_to_a_new_leader() {
    fails_over(false);
}

#[test]
fn a_cluster_with_sync_threads_fails_over_to_a_new_leader() {
    fails_over(true);
}

fn fails_over(deferred_sync: bool) {
    let dirs = Dirs::new(3);
    let mut base = NodeConfig::new(1, vec![1]);
    base.seed = 5;
    base.deferred_sync = deferred_sync;
    let mut nodes: Vec<Option<NetNode>> = start_cluster(&base, GatewayConfig::default(), &dirs.1)
        .unwrap()
        .into_iter()
        .map(Some)
        .collect();
    for n in nodes.iter().flatten() {
        assert!(n.order_addr.ip().is_loopback() && n.peer_addr.ip().is_loopback());
    }
    let view: Vec<&NetNode> = nodes.iter().flatten().collect();
    let first = wait_for_leader(&view, 0, LIMIT).expect("a first leader");
    let first_term = view[first].status().term;
    let mut client = Client::connect(view[first].order_addr, 1, 1_000).unwrap();
    for i in 1..=5 {
        client.send(order(i)).unwrap();
    }
    answered(&mut client, 5);
    // Stop the leader; another node becomes leader in a later term.
    nodes[first].take().unwrap().kill();
    let view: Vec<&NetNode> = nodes.iter().flatten().collect();
    let next = wait_for_leader(&view, first_term, LIMIT).expect("a new leader");
    let s = view[next].status();
    assert!(s.term > first_term);
    // The first leader's empty record, the five answered requests and the
    // new leader's empty record are all committed.
    assert!(s.commit >= 7, "commit {}", s.commit);
    client.reconnect_to(view[next].order_addr).unwrap();
    client.send(order(6)).unwrap();
    answered(&mut client, 6);
    for n in &view {
        assert_eq!(n.status().failure, None);
    }
}
