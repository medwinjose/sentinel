//! Following the committed log from a node's tail port.
#![allow(clippy::unwrap_used)]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use sentinel_gateway::consensus::NodeConfig;
use sentinel_gateway::consensus_net::{start_node, wait_for_leader, NetNode, Observe, Ports};
use sentinel_gateway::exchange::Exchange;
use sentinel_gateway::follow::Link;
use sentinel_gateway::gateway::GatewayConfig;
use sentinel_gateway::protocol::{Report, Request, SIDE_BID};
use sentinel_gateway::storage::DirStorage;
use sentinel_gateway::tail::{Tail, MAX_FOLLOWERS};
use sentinel_gateway::wal::{scan_any, Record};

const LIMIT: Duration = Duration::from_secs(20);

struct Cluster {
    nodes: Vec<Option<NetNode>>,
    tails: Vec<SocketAddr>,
    clients: Vec<SocketAddr>,
    dirs: Vec<PathBuf>,
}

impl Cluster {
    fn start(name: &str, snapshot_every: u64) -> Self {
        let held: Vec<TcpListener> = (0..9)
            .map(|_| TcpListener::bind("127.0.0.1:0").unwrap())
            .collect();
        let ports: Vec<SocketAddr> = held.iter().map(|l| l.local_addr().unwrap()).collect();
        drop(held);
        let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("tail-{name}"));
        let _ = std::fs::remove_dir_all(&root);
        let mut c = Self {
            nodes: Vec::new(),
            tails: ports[6..].to_vec(),
            clients: ports[3..6].to_vec(),
            dirs: Vec::new(),
        };
        for i in 0..3 {
            let dir = root.join(format!("{i}"));
            std::fs::create_dir_all(&dir).unwrap();
            let mut cfg = NodeConfig::new(i as u32 + 1, vec![1, 2, 3]);
            cfg.deferred_sync = true;
            // A slow disk must not cost a leader its office.
            (cfg.election_min_ms, cfg.election_max_ms) = (2_000, 3_000);
            cfg.seed = i as u64;
            cfg.snapshot_every = snapshot_every;
            // Whole segments are dropped once a snapshot covers them.
            cfg.segment_bytes = 1_024;
            cfg.order_ports = (1..).zip(c.clients.iter().map(|a| a.port())).collect();
            let p = Ports::bind(ports[i].port(), c.clients[i].port(), 0)
                .and_then(|p| p.with_tail(c.tails[i].port()))
                .unwrap();
            let peers = (1..).zip(ports[..3].iter().copied()).collect();
            let gw = GatewayConfig::default();
            let n =
                start_node::<Exchange>(cfg, gw, &dir, p, peers, Observe::default(), Instant::now());
            c.nodes.push(Some(n.unwrap()));
            c.dirs.push(dir);
        }
        c
    }

    fn leader(&self) -> usize {
        let up: Vec<&NetNode> = self.nodes.iter().flatten().collect();
        let id = up[wait_for_leader(&up, 0, LIMIT).unwrap()].id;
        id as usize - 1
    }
}

/// Sends `n` orders one after another and waits for their reports.
fn trade(link: &mut Link<Request, Report>, first: u64, n: u64) {
    for id in first..first + n {
        link.send(Request::NewOrder {
            cl_ord_id: id,
            side: SIDE_BID,
            price: 100,
            quantity: 1,
        });
    }
    let (mut got, start) = (0, Instant::now());
    while got < n {
        got += link.poll(Duration::from_millis(5)).len() as u64;
        assert!(start.elapsed() < LIMIT, "{got} of {n} reports");
    }
}

/// Follows until `n` requests have come.
fn follow(tail: &mut Tail, into: &mut Vec<Record>, n: usize) {
    let start = Instant::now();
    while into.iter().filter(|r| r.request.is_some()).count() < n {
        into.extend(tail.poll::<Request>(Duration::from_millis(5)));
        assert!(start.elapsed() < LIMIT, "{} records", into.len());
    }
}

fn log_of(dir: &PathBuf) -> Vec<Record> {
    let mut all = Vec::new();
    scan_any(&DirStorage::open(dir).unwrap(), &mut |r| {
        all.push(r);
        Ok(())
    })
    .unwrap();
    all
}

#[test]
fn every_node_serves_the_same_log_from_any_record() {
    let mut c = Cluster::start("same", 0);
    c.leader();
    let mut link = Link::new(1, 1_000, c.clients.clone());
    trade(&mut link, 1, 40);
    let mut logs = Vec::new();
    for a in &c.tails {
        let (mut tail, mut got) = (Tail::new(vec![*a], 1), Vec::new());
        follow(&mut tail, &mut got, 40);
        assert_eq!((tail.node(), tail.losses), (Some(0), 0));
        logs.push(got);
    }
    // One that is there already gets what comes next.
    let (mut tail, mut late) = (Tail::new(vec![c.tails[0]], 30), Vec::new());
    trade(&mut link, 41, 20);
    follow(&mut tail, &mut late, 1);
    while late.last().unwrap().seq < 60 {
        late.extend(tail.poll::<Request>(Duration::from_millis(5)));
    }
    c.nodes.clear();
    // What is served is on two of the three disks, not always the server's.
    let log = c.dirs.iter().map(log_of).max_by_key(Vec::len).unwrap();
    for got in &logs {
        assert_eq!(got[..], log[..got.len()]);
    }
    assert_eq!(late[0].seq, 30);
    assert_eq!(late[..], log[29..29 + late.len()]);
}

#[test]
fn a_follower_goes_on_at_another_node_without_a_gap() {
    let mut c = Cluster::start("move", 0);
    let leader = c.leader();
    let mut nodes = c.tails.clone();
    nodes.swap(0, leader);
    let (mut tail, mut got) = (Tail::new(nodes, 1), Vec::new());
    let mut link = Link::new(1, 1_000, c.clients.clone());
    trade(&mut link, 1, 30);
    follow(&mut tail, &mut got, 20);
    c.nodes[leader].take().unwrap().kill();
    trade(&mut link, 31, 30);
    follow(&mut tail, &mut got, 60);
    assert!(tail.losses >= 1);
    assert_ne!(tail.node(), Some(0));
    let other = (leader + 1) % 3;
    c.nodes.clear();
    let log = log_of(&c.dirs[other]);
    assert_eq!(got[..], log[..got.len()]);
}

#[test]
fn what_cannot_be_served_closes_the_connection() {
    let c = Cluster::start("closed", 20);
    c.leader();
    let mut link = Link::new(1, 1_000, c.clients.clone());
    trade(&mut link, 1, 100);
    // What arrives together shares a segment, which goes with a later snapshot.
    // How many requests that takes depends on the disk.
    let first = c.dirs[0].join(format!("wal-{:020}.log", 1));
    let (start, mut next) = (Instant::now(), 101);
    while first.exists() {
        assert!(start.elapsed() < LIMIT, "the first segment stays");
        trade(&mut link, next, 10);
        next += 10;
    }
    let closed = |hello: &[u8]| {
        let mut s = TcpStream::connect(c.tails[0]).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(8))).unwrap();
        s.write_all(hello).unwrap();
        let mut rest = Vec::new();
        // An end or a reset, not a timeout.
        match s.read_to_end(&mut rest) {
            Ok(_) => rest,
            Err(e) => {
                let kind = e.kind();
                assert_eq!(
                    kind,
                    std::io::ErrorKind::ConnectionReset,
                    "{hello:?} {}",
                    rest.len()
                );
                rest
            }
        }
    };
    // Record 1 is in a snapshot; there is no record 0; nothing may follow
    // the first message.
    assert!(closed(&1u64.to_le_bytes()).is_empty());
    assert!(closed(&0u64.to_le_bytes()).is_empty());
    closed(&[&u64::MAX.to_le_bytes()[..], b"x"].concat());
    // No more followers than allowed, and a place is free again when one
    // leaves.
    let open = |n: usize| -> Vec<TcpStream> {
        let one = |_| {
            let mut s = TcpStream::connect(c.tails[1]).unwrap();
            s.write_all(&u64::MAX.to_le_bytes()).unwrap();
            s
        };
        let all = (0..n).map(one).collect();
        std::thread::sleep(Duration::from_millis(200));
        all
    };
    let is_open = |s: &mut TcpStream| {
        s.set_nonblocking(true).unwrap();
        matches!(s.read(&mut [0; 1]), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock)
    };
    let mut many = open(MAX_FOLLOWERS + 2);
    assert_eq!(
        many.iter_mut()
            .filter_map(|s| is_open(s).then_some(()))
            .count(),
        MAX_FOLLOWERS
    );
    drop(many);
    std::thread::sleep(Duration::from_millis(200));
    assert!(is_open(&mut open(1)[0]));
}
