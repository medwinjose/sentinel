//! The replicated sequencer on loopback TCP: nodes on their own threads,
//! logs in temporary directories, a client that follows the leader.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use sentinel_gateway::client::Client;
use sentinel_gateway::consensus::NodeConfig;
use sentinel_gateway::consensus_net::{start_cluster, wait_for_leader, NetNode, MAX_CLIENTS};
use sentinel_gateway::gateway::GatewayConfig;
use sentinel_gateway::protocol::{ClientMsg, Report, Request, ServerMsg, SIDE_ASK, SIDE_BID};

/// A bound on waiting for a leader or an answer; the test checks that they
/// come, not how fast. A slow disk shared by all the clusters here can hold up
/// elections for more than 20 s.
const LIMIT: Duration = Duration::from_secs(60);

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

/// The leader above `min_term` once it has stayed for a second. A disk that pauses while the
/// first votes are written can give way to a second election.
fn settled_leader(nodes: &[&NetNode], min_term: u64) -> usize {
    let deadline = Instant::now() + LIMIT;
    loop {
        let leader = wait_for_leader(nodes, min_term, LIMIT).expect("a leader");
        let term = nodes[leader].status().term;
        std::thread::sleep(Duration::from_secs(1));
        if nodes.iter().all(|n| n.status().term == term) {
            return leader;
        }
        assert!(Instant::now() < deadline, "no leader stays");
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
    // A disk that pauses for longer than the usual timeout costs a leader its
    // office; here only the kill may.
    (base.election_min_ms, base.election_max_ms) = (2_000, 3_000);
    let mut nodes: Vec<Option<NetNode>> = start_cluster(&base, GatewayConfig::default(), &dirs.1)
        .unwrap()
        .into_iter()
        .map(Some)
        .collect();
    for n in nodes.iter().flatten() {
        assert!(n.order_addr.ip().is_loopback() && n.peer_addr.ip().is_loopback());
    }
    let view: Vec<&NetNode> = nodes.iter().flatten().collect();
    let first = settled_leader(&view, 0);
    let first_term = view[first].status().term;
    let mut client = Client::connect(view[first].order_addr, 1, 1_000).unwrap();
    for i in 1..=5 {
        client.send(order(i)).unwrap();
    }
    answered(&mut client, 5);
    // Stop the leader; another node becomes leader in a later term.
    nodes[first].take().unwrap().kill();
    let view: Vec<&NetNode> = nodes.iter().flatten().collect();
    let next = settled_leader(&view, first_term);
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

/// A client that sends cancels without reading its reports, until the node
/// closes it; how many it sent.
fn send_unread(port: u16, client_id: u32) -> std::thread::JoinHandle<usize> {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    let logon = ClientMsg::Logon {
        client_id,
        next_seq: 1,
        last_received: 0,
        heartbeat_ms: 60_000,
    };
    s.write_all(&logon.encode()).unwrap();
    std::thread::spawn(move || {
        let mut sent = 0;
        for seq in 1.. {
            let request = Request::Cancel { cl_ord_id: seq };
            if s.write_all(&ClientMsg::App { seq, request }.encode())
                .is_err()
            {
                break;
            }
            sent += 1;
        }
        sent
    })
}

#[test]
fn a_client_that_never_reads_does_not_stop_the_leader() {
    let dirs = Dirs::new(3);
    let mut base = NodeConfig::new(1, vec![1]);
    base.deferred_sync = true;
    // A slow disk must not cost the leader its office.
    (base.election_min_ms, base.election_max_ms) = (2_000, 3_000);
    let nodes = start_cluster(&base, GatewayConfig::default(), &dirs.1).unwrap();
    let refs: Vec<&NetNode> = nodes.iter().collect();
    let l = settled_leader(&refs, 0);
    let mut c = Client::connect(refs[l].order_addr, 7, 20_000).unwrap();
    let unread = send_unread(refs[l].order_addr.port(), 8);
    let started = Instant::now();
    let mut i = 0;
    // Until its connection is closed, and after.
    let mut after = 0;
    while after < 20 {
        assert!(started.elapsed() < LIMIT, "still open after {i} orders");
        i += 1;
        c.send(order(i)).unwrap();
        answered(&mut c, i);
        after += usize::from(unread.is_finished());
    }
    assert!(unread.join().unwrap() > 1_000);
}

/// A leader whose followers are gone commits nothing. A client that goes on
/// sending is stopped by its own socket, not kept in the leader's memory.
#[test]
fn a_client_is_slowed_to_the_pace_of_the_commits() {
    const MB: usize = 1 << 20;
    let dirs = Dirs::new(3);
    let mut base = NodeConfig::new(1, vec![1]);
    base.deferred_sync = true;
    // A slow disk must not cost the leader its office.
    (base.election_min_ms, base.election_max_ms) = (2_000, 3_000);
    let mut nodes = start_cluster(&base, GatewayConfig::default(), &dirs.1).unwrap();
    let refs: Vec<&NetNode> = nodes.iter().collect();
    let l = settled_leader(&refs, 0);
    let leader = nodes.remove(l);
    for n in nodes {
        n.kill();
    }
    let mut s = TcpStream::connect(leader.order_addr).unwrap();
    let logon = ClientMsg::Logon {
        client_id: 8,
        next_seq: 1,
        last_received: 0,
        heartbeat_ms: 60_000,
    };
    s.write_all(&logon.encode()).unwrap();
    s.set_write_timeout(Some(Duration::from_secs(1))).unwrap();
    // More than both sockets can hold, however large the system makes them.
    let (mut sent, mut seq) = (0, 0);
    let blocked = loop {
        let mut bytes = Vec::new();
        while bytes.len() < MB / 4 {
            seq += 1;
            let request = Request::Cancel { cl_ord_id: seq };
            bytes.extend(ClientMsg::App { seq, request }.encode());
        }
        if s.write_all(&bytes).is_err() {
            break true;
        }
        sent += bytes.len();
        if sent > 40 * MB {
            break false;
        }
    };
    assert!(blocked, "{} MB taken with nothing committed", sent / MB);
    assert_eq!(leader.status().failure, None);
}

#[test]
fn a_node_serves_a_limited_number_of_clients_and_forgets_those_that_left() {
    let dirs = Dirs::new(1);
    let nodes = start_cluster(
        &NodeConfig::new(1, vec![1]),
        GatewayConfig::default(),
        &dirs.1,
    )
    .unwrap();
    wait_for_leader(&[&nodes[0]], 0, LIMIT).expect("a leader");
    let addr = nodes[0].order_addr;
    // More clients than the limit, one after another.
    for i in 1..=MAX_CLIENTS as u64 + 10 {
        let mut c = Client::connect(addr, i as u32, 20_000).unwrap();
        c.send(order(i)).unwrap();
        answered(&mut c, i);
        drop(c);
    }
    let deadline = Instant::now() + LIMIT;
    while nodes[0].open_connections() > 0 {
        assert!(Instant::now() < deadline, "{}", nodes[0].open_connections());
        std::thread::sleep(Duration::from_millis(5));
    }
    // At once: the first ones are served, one more is closed.
    let mut held: Vec<TcpStream> = (0..=MAX_CLIENTS)
        .map(|_| TcpStream::connect(addr).unwrap())
        .collect();
    let last = held.last_mut().unwrap();
    last.set_read_timeout(Some(LIMIT)).unwrap();
    match last.read(&mut [0; 1]) {
        Ok(n) => assert_eq!(n, 0),
        Err(e) => assert!(
            !matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock),
            "left open"
        ),
    }
}
