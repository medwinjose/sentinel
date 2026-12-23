//! The processes of the cluster. Each says what it does in lines on its
//! standard output, which the scenario reads.

use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};
use std::io::Read;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use sentinel_agents::sim::{run_on, SimConfig};
use sentinel_gateway::client::FeedSubscriber;
use sentinel_gateway::consensus::NodeConfig;
use sentinel_gateway::consensus_net::{start_node, Observe, Ports};
use sentinel_gateway::exchange::Exchange;
use sentinel_gateway::feed::{book_hash, FeedConfig, FeedMsg};
use sentinel_gateway::feed_server::FeedServer;
use sentinel_gateway::follow::Link;
use sentinel_gateway::gateway::{Gateway, GatewayConfig};
use sentinel_gateway::protocol::{Report, Request};
use sentinel_gateway::replica_net::{serve, TcpLink};
use sentinel_gateway::replication::{
    Event, Fault, Followed, Replica, ReplicaLink, ReplicaSet, Status,
};
use sentinel_gateway::tail::Tail;
use sentinel_gateway::wal::Record;
use sentinel_netsim::{Caused, NetVenue, Wire, CLIENTS};

use crate::{local, Options};

/// How long a part waits for another that is starting or changing hands.
const PATIENCE: Duration = Duration::from_secs(30);

/// Turns false when standard input closes: when the scenario is done with
/// this process, or is gone.
pub fn wanted() -> Arc<AtomicBool> {
    let alive = Arc::new(AtomicBool::new(true));
    let flag = alive.clone();
    thread::spawn(move || {
        let mut b = [0; 64];
        while matches!(std::io::stdin().read(&mut b), Ok(n) if n > 0) {}
        flag.store(false, Ordering::SeqCst);
    });
    alive
}

/// The configuration the agents trade in, here and in the scenario's check.
pub fn market(seed: u64, events: usize) -> SimConfig {
    SimConfig::standard(seed, events).with_trust_modifier(10.0)
}

/// One node of the replicated sequencer.
pub fn node(o: &Options) -> Result<bool, String> {
    let id: u32 = o.get("id")?;
    let i = (id as usize).checked_sub(1).ok_or("--id starts at 1")?;
    let (peers, clients) = (o.ports("peers")?, o.ports("clients")?);
    let (tails, metrics) = (o.ports("tails")?, o.ports("metrics")?);
    let ids: Vec<u32> = (1..=peers.len() as u32).collect();
    let mine = |ports: &[u16]| ports.get(i).copied().ok_or("--id is not in the cluster");
    let mut cfg = NodeConfig::new(id, ids.clone());
    cfg.deferred_sync = true;
    // A follower learns that a record is committed with the leader's next
    // message, and the observer may be following a follower.
    cfg.heartbeat_ms = 5;
    cfg.election_min_ms = 300;
    cfg.election_max_ms = 600;
    cfg.seed = u64::from(id);
    cfg.order_ports = ids.iter().copied().zip(clients.iter().copied()).collect();
    // The whole log stays, for the observer and for the checks at the end.
    cfg.snapshot_every = 0;
    let ports = Ports::bind(mine(&peers)?, mine(&clients)?, mine(&metrics)?)
        .and_then(|p| p.with_tail(tails[i]))
        .map_err(|e| format!("node {id}: {e}"))?;
    let observe = Observe {
        metrics: true,
        trace_every: 0,
    };
    let dir: PathBuf = o.get("dir")?;
    let addrs = ids.iter().copied().zip(peers.iter().map(|p| local(*p)));
    let n = start_node::<Exchange>(
        cfg,
        GatewayConfig::default(),
        &dir,
        ports,
        addrs.collect(),
        observe,
        Instant::now(),
    )
    .map_err(|e| format!("node {id}: {e}"))?;
    let alive = wanted();
    while alive.load(Ordering::SeqCst) {
        if let Some(why) = n.status().failure {
            return Err(format!("node {id} stopped: {why}"));
        }
        thread::sleep(Duration::from_millis(20));
    }
    Ok(true)
}

/// One replica of the exchange, which may have a fault.
pub fn replica(o: &Options) -> Result<bool, String> {
    let mut r = Replica::new(GatewayConfig::default(), o.get("hash-every")?);
    if let Some(at) = o.maybe("fault")? {
        r = r.with_fault(Fault::Misapply { at });
    }
    let server = serve(local(o.get("port")?), r).map_err(|e| e.to_string())?;
    let alive = wanted();
    while alive.load(Ordering::SeqCst) {
        thread::sleep(Duration::from_millis(20));
    }
    let r = server.stop().map_err(|e| e.to_string())?;
    println!("final {} {}", r.last_seq(), r.state_hash());
    Ok(true)
}

/// Follows the committed log: publishes the market-data feed made from it
/// and feeds the replicas, comparing their states.
pub fn observer(o: &Options) -> Result<bool, String> {
    let tails = o.ports("tails")?.into_iter().map(local).collect();
    let mut tail = Tail::new(tails, 1);
    let mut feed = FeedServer::start(local(o.get("feed")?)).map_err(|e| e.to_string())?;
    let mut links: BTreeMap<u32, Box<dyn ReplicaLink>> = BTreeMap::new();
    for (id, port) in (1..).zip(o.ports("replicas")?) {
        let link = patiently(|| TcpLink::connect(local(port)))?;
        links.insert(id, Box::new(link));
    }
    let mut replicas = ReplicaSet::new(Followed::default(), links);
    let mut gw = Gateway::new(GatewayConfig::default(), Exchange::new());
    let mut shown = None;
    let mut step = |wait: Duration| -> Result<bool, String> {
        let records: Vec<Record> = tail.poll(wait);
        for r in &records {
            if let Some(request) = r.request {
                gw.apply_logged(r.client, r.client_seq, request)
                    .map_err(|e| format!("record {}: {e}", r.seq))?;
            }
            let (trades, levels) = gw.exchange_mut().take_market_data();
            feed.publish(gw.exchange().book(), &trades, &levels);
        }
        feed.poll(gw.exchange().book());
        replicas.follow(&records);
        let heard = replicas.pump();
        for e in replicas.events.drain(..) {
            match e {
                Event::Agreed { seq, hash, .. } => println!("agreed {seq} {hash}"),
                Event::Flagged {
                    replica,
                    seq,
                    hash,
                    majority,
                } => println!("flagged {replica} {seq} {hash} {majority}"),
                Event::Rebuilt { replica, seq } => println!("rebuilt {replica} {seq}"),
                other => println!("trouble {other:?}"),
            }
        }
        // Where it is in the log, and at which node; the standing of the
        // replicas once it has nothing else to do.
        let idle = records.is_empty() && heard == 0;
        let live = replicas.monitor.statuses().values();
        let all_live = live.copied().all(|s| s == Status::Live);
        let now = (replicas.sequencer.0.len(), tail.node(), all_live);
        if idle && shown != Some(now) {
            shown = Some(now);
            let node = now.1.map_or(0, |n| n + 1);
            println!("at {} {node} {}", now.0, u8::from(now.2));
        }
        Ok(idle)
    };
    let alive = wanted();
    while alive.load(Ordering::SeqCst) {
        step(Duration::from_millis(1))?;
    }
    // What the replicas still have to say.
    let mut quiet = Instant::now();
    while quiet.elapsed() < Duration::from_millis(100) {
        if !step(Duration::from_millis(1))? {
            quiet = Instant::now();
        }
    }
    println!("book {}", book_hash(gw.exchange().book()));
    println!("changed node {}", tail.losses);
    Ok(true)
}

fn patiently<T>(mut f: impl FnMut() -> std::io::Result<T>) -> Result<T, String> {
    let start = Instant::now();
    loop {
        match f() {
            Ok(t) => return Ok(t),
            Err(e) if start.elapsed() > PATIENCE => return Err(e.to_string()),
            Err(_) => thread::sleep(Duration::from_millis(20)),
        }
    }
}

/// One feed subscription, giving the messages in order, each once.
struct Feed {
    sub: FeedSubscriber,
    next: u64,
    early: BTreeMap<u64, FeedMsg>,
    ready: VecDeque<FeedMsg>,
}

impl Feed {
    fn poll(&mut self) -> Result<(), String> {
        let got = self.sub.poll_messages(Duration::ZERO);
        for m in got.map_err(|e| format!("feed: {e}"))? {
            if let Some(seq) = m.seq().filter(|s| *s >= self.next) {
                self.early.insert(seq, m);
            }
        }
        while let Some(m) = self.early.remove(&self.next) {
            self.next += 1;
            self.ready.push_back(m);
        }
        Ok(())
    }
}

/// The agents' connections: a session with the cluster and a feed
/// subscription each.
struct Connections {
    links: Vec<Link<Request, Report>>,
    reports: Vec<VecDeque<Report>>,
    feeds: Vec<Feed>,
    sent: u64,
}

impl Connections {
    fn poll(&mut self) -> Result<(), String> {
        for (link, inbox) in self.links.iter_mut().zip(&mut self.reports) {
            inbox.extend(link.poll(Duration::ZERO));
        }
        self.feeds.iter_mut().try_for_each(Feed::poll)
    }

    /// Polls until `done`; false when it takes too long.
    fn wait(&mut self, done: impl Fn(&Self) -> bool) -> Result<bool, String> {
        let start = Instant::now();
        loop {
            self.poll()?;
            if done(self) {
                return Ok(true);
            }
            if start.elapsed() > PATIENCE {
                return Ok(false);
            }
            thread::sleep(Duration::from_micros(100));
        }
    }
}

struct Shared(Rc<RefCell<Connections>>);

impl Wire for Shared {
    fn exchange(&mut self, client: u32, request: Request, want: &Caused) -> Result<Caused, String> {
        let mut c = self.0.borrow_mut();
        c.links[client as usize].send(request);
        let all = |c: &Connections| {
            (0..CLIENTS).all(|i| {
                c.reports[i].len() >= want.reports[i].len()
                    && c.feeds[i].ready.len() >= want.feed[i].len()
            })
        };
        if !c.wait(all)? {
            return Err(format!("no complete answer to request {}", c.sent + 1));
        }
        c.sent += 1;
        if c.sent.is_multiple_of(20) {
            println!("progress {}", c.sent);
        }
        // Everything that came is taken, so that anything beyond what was
        // expected counts as a difference.
        Ok(Caused {
            reports: std::array::from_fn(|i| c.reports[i].drain(..).collect()),
            feed: std::array::from_fn(|i| c.feeds[i].ready.drain(..).collect()),
        })
    }
}

/// The simulation's agents, trading on the cluster.
pub fn trader(o: &Options) -> Result<bool, String> {
    let nodes: Vec<_> = o.ports("clients")?.into_iter().map(local).collect();
    let feed = local(o.get("feed")?);
    let mut c = Connections {
        links: (0..CLIENTS as u32)
            .map(|id| Link::new(id, 1_000, nodes.clone()))
            .collect(),
        reports: vec![VecDeque::new(); CLIENTS],
        feeds: Vec::new(),
        sent: 0,
    };
    for _ in 0..CLIENTS {
        c.feeds.push(Feed {
            sub: patiently(|| FeedSubscriber::connect(feed, FeedConfig::default()))?,
            next: 1,
            early: BTreeMap::new(),
            ready: VecDeque::new(),
        });
    }
    let ready = |c: &Connections| {
        c.links.iter().all(Link::up) && c.feeds.iter().all(|f| f.sub.client().is_synced())
    };
    if !c.wait(ready)? {
        return Err("not connected in time".to_string());
    }
    let shared = Rc::new(RefCell::new(c));
    let mut venue = NetVenue::on_wire(Box::new(Shared(shared.clone())));
    let result = run_on(&market(o.get("seed")?, o.get("events")?), &mut venue);
    let stats = venue.finish();
    let mut c = shared.borrow_mut();
    // Nothing may come after the last answer.
    let end = Instant::now() + Duration::from_millis(200);
    c.wait(|_| Instant::now() > end)?;
    let extra: usize = c.reports.iter().map(VecDeque::len).sum::<usize>()
        + c.feeds.iter().map(|f| f.ready.len()).sum::<usize>();
    let out: PathBuf = o.get("out")?;
    std::fs::write(&out, format!("{result:?}")).map_err(|e| format!("{}: {e}", out.display()))?;
    println!("sent {}", stats.requests_sent);
    println!(
        "wire clean {} extra {extra}",
        u8::from(stats.clean() && extra == 0)
    );
    if !stats.clean() {
        println!("trouble {stats:?}");
    }
    let lost: u64 = c.links.iter().map(|l| l.losses).sum();
    println!("connections lost {lost}");
    for f in &c.feeds {
        println!("feed book {}", f.sub.client().state_hash());
    }
    Ok(true)
}
