//! The scripted scenario: starts every process, kills some, and checks what
//! came out against a run without a network and against the nodes' own logs.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use sentinel_agents::sim::{run as run_here, run_on};
use sentinel_gateway::exchange::Exchange;
use sentinel_gateway::feed::book_hash;
use sentinel_gateway::gateway::{Gateway, GatewayConfig};
use sentinel_gateway::protocol::Request;
use sentinel_gateway::replication::{encode_records, Fault, FromReplica, Replica, ToReplica};
use sentinel_gateway::snapshot::state_hash;
use sentinel_gateway::storage::DirStorage;
use sentinel_gateway::wal::{scan_any, Record};
use sentinel_netsim::{NetConfig, NetVenue, CLIENTS};

use crate::parts::market;
use crate::{local, Options};

/// Events of the simulation, unless `--events` says otherwise.
const EVENTS: usize = 1_000;
const NODES: usize = 3;
const REPLICAS: usize = 3;
/// Records between two comparisons of the replicas' states.
const HASH_EVERY: u64 = 100;
/// The replica that applies a record wrongly.
const WRONG: u32 = 2;
/// The whole scenario takes at most this long.
const LIMIT: Duration = Duration::from_secs(300);
/// How long the cluster may take to settle or to elect a leader.
const SETTLE: Duration = Duration::from_secs(30);

/// A process and what it has said.
struct Part {
    child: Child,
    reader: Option<JoinHandle<()>>,
}

impl Part {
    /// Closes its input, which asks it to end, and waits until it has.
    fn finish(&mut self) -> Result<ExitStatus, String> {
        drop(self.child.stdin.take());
        let start = Instant::now();
        let status = loop {
            match self.child.try_wait().map_err(|e| e.to_string())? {
                Some(s) => break s,
                None if start.elapsed() > SETTLE => {
                    let _ = self.child.kill();
                    return Err("did not end when asked to".to_string());
                }
                None => thread::sleep(Duration::from_millis(5)),
            }
        };
        if let Some(r) = self.reader.take() {
            let _ = r.join();
        }
        Ok(status)
    }

    fn kill(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(r) = self.reader.take() {
            let _ = r.join();
        }
    }
}

impl Drop for Part {
    fn drop(&mut self) {
        self.kill();
    }
}

/// Every process running and every line they have said, by name.
pub struct Stage {
    parts: BTreeMap<String, Part>,
    said: BTreeMap<String, Vec<String>>,
    lines: Receiver<(String, String)>,
    say: Sender<(String, String)>,
    started: Instant,
}

impl Stage {
    pub fn start(&mut self, name: &str, args: &[(&str, String)]) -> Result<(), String> {
        let me = std::env::current_exe().map_err(|e| e.to_string())?;
        let command = name.trim_end_matches(|c: char| c.is_ascii_digit());
        let mut child = Command::new(me)
            .arg(command)
            .args(args.iter().flat_map(|(k, v)| [format!("--{k}"), v.clone()]))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|e| format!("{name}: {e}"))?;
        let out = child.stdout.take();
        let (say, who) = (self.say.clone(), name.to_string());
        let reader = thread::spawn(move || {
            let lines = out.into_iter().flat_map(|o| BufReader::new(o).lines());
            for line in lines.map_while(Result::ok) {
                if say.send((who.clone(), line)).is_err() {
                    return;
                }
            }
        });
        let part = Part {
            child,
            reader: Some(reader),
        };
        self.parts.insert(name.to_string(), part);
        Ok(())
    }

    pub fn note(&self, what: &str) {
        println!("{:7.2} s  {what}", self.started.elapsed().as_secs_f64());
    }

    /// Takes in what was said; an error if a process ended by itself.
    pub fn listen(&mut self) -> Result<(), String> {
        while let Ok((who, line)) = self.lines.try_recv() {
            self.said.entry(who).or_default().push(line);
        }
        if self.started.elapsed() > LIMIT {
            return Err("the scenario takes too long".to_string());
        }
        for (name, p) in &mut self.parts {
            if let Ok(Some(status)) = p.child.try_wait() {
                let ends = name == "trader" || name.starts_with("bft-client");
                if !ends || !status.success() {
                    return Err(format!("{name} ended by itself: {status}"));
                }
            }
        }
        Ok(())
    }

    /// The words after `key` in every line of `who` that starts with it.
    pub fn all<'a>(&'a self, who: &str, key: &'a str) -> impl Iterator<Item = Vec<&'a str>> + 'a {
        let lines = self.said.get(who).map(Vec::as_slice).unwrap_or_default();
        lines.iter().filter_map(move |l| {
            let rest = l.strip_prefix(key)?;
            rest.starts_with(' ')
                .then(|| rest.split_whitespace().collect())
        })
    }

    /// The first number after `key` in the last such line of `who`.
    pub fn last(&self, who: &str, key: &str) -> Option<u64> {
        self.all(who, key).last()?.first()?.parse().ok()
    }

    /// Ends a process at once, as a crash would.
    pub fn kill(&mut self, name: &str) -> Result<(), String> {
        let gone = format!("{name} is not running");
        self.parts.remove(name).ok_or(gone)?.kill();
        self.listen()
    }

    /// Runs one of this program's commands to its end; what it printed.
    pub fn ask(&self, command: &str, args: &[(&str, String)]) -> Result<String, String> {
        let me = std::env::current_exe().map_err(|e| e.to_string())?;
        let out = Command::new(me)
            .arg(command)
            .args(args.iter().flat_map(|(k, v)| [format!("--{k}"), v.clone()]))
            .output()
            .map_err(|e| format!("{command}: {e}"))?;
        let said = if out.status.success() {
            out.stdout
        } else {
            out.stderr
        };
        Ok(String::from_utf8_lossy(&said).trim().to_string())
    }

    pub fn finish(&mut self, name: &str) -> Result<(), String> {
        let status = match self.parts.get_mut(name) {
            Some(p) => p.finish().map_err(|e| format!("{name} {e}"))?,
            None => return Err(format!("{name} is not running")),
        };
        self.parts.remove(name);
        self.listen()?;
        if status.success() {
            Ok(())
        } else {
            Err(format!("{name} ended with {status}"))
        }
    }
}

/// What a node's metrics endpoint says, by series.
fn scrape(port: u16) -> Option<BTreeMap<String, f64>> {
    let mut s = TcpStream::connect_timeout(&local(port), Duration::from_millis(200)).ok()?;
    s.set_read_timeout(Some(Duration::from_secs(1))).ok()?;
    s.write_all(b"GET /metrics HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .ok()?;
    let mut text = String::new();
    s.read_to_string(&mut text).ok()?;
    let (head, body) = text.split_once("\r\n\r\n")?;
    if !head.contains(" 200 ") {
        return None;
    }
    let series = body.lines().filter(|l| !l.starts_with('#'));
    Some(
        series
            .filter_map(|l| l.rsplit_once(' '))
            .filter_map(|(k, v)| Some((k.to_string(), v.parse().ok()?)))
            .collect(),
    )
}

pub fn free_ports(n: usize) -> Result<Vec<u16>, String> {
    let held: Result<Vec<TcpListener>, _> = (0..n).map(|_| TcpListener::bind(local(0))).collect();
    let ports: Result<Vec<u16>, _> = held
        .map_err(|e| e.to_string())?
        .iter()
        .map(|l| l.local_addr().map(|a| a.port()))
        .collect();
    ports.map_err(|e| e.to_string())
}

pub fn list(ports: &[u16]) -> String {
    let all: Vec<String> = ports.iter().map(u16::to_string).collect();
    all.join(",")
}

/// The nodes as the scenario handles them.
struct Nodes {
    dir: PathBuf,
    peers: Vec<u16>,
    clients: Vec<u16>,
    tails: Vec<u16>,
    metrics: Vec<u16>,
}

impl Nodes {
    fn home(&self, id: usize) -> PathBuf {
        self.dir.join(format!("node{id}"))
    }

    fn start(&self, stage: &mut Stage, id: usize) -> Result<(), String> {
        let args = [
            ("id", id.to_string()),
            ("peers", list(&self.peers)),
            ("clients", list(&self.clients)),
            ("tails", list(&self.tails)),
            ("metrics", list(&self.metrics)),
            ("dir", self.home(id).display().to_string()),
        ];
        stage.start(&format!("node{id}"), &args)
    }

    fn metric(&self, id: usize, name: &str) -> Option<u64> {
        let v = *scrape(self.metrics[id - 1])?.get(name)?;
        Some(v as u64)
    }

    /// The node that leads the highest term.
    fn leader(&self) -> Option<usize> {
        (1..=NODES)
            .filter(|&id| self.metric(id, "sentinel_node_leader") == Some(1))
            .max_by_key(|&id| self.metric(id, "sentinel_node_term"))
    }

    /// The last record, once every node has it and knows it is committed.
    fn settled(&self) -> Option<u64> {
        let mut at = BTreeSet::new();
        for id in 1..=NODES {
            let m = scrape(self.metrics[id - 1])?;
            at.insert(*m.get("sentinel_node_last_index")? as u64);
            at.insert(*m.get("sentinel_node_commit_index")? as u64);
        }
        at.first().copied().filter(|_| at.len() == 1)
    }
}

pub fn wait<T>(
    stage: &mut Stage,
    what: &str,
    mut f: impl FnMut(&Stage) -> Option<T>,
) -> Result<T, String> {
    let start = Instant::now();
    loop {
        stage.listen()?;
        if let Some(t) = f(stage) {
            return Ok(t);
        }
        if start.elapsed() > SETTLE {
            return Err(format!("waited too long for {what}"));
        }
        thread::sleep(Duration::from_millis(10));
    }
}

/// What the scenario saw, for the checks.
struct Outcome {
    /// Nodes killed, in order, and the leader's term at each time.
    killed: Vec<(usize, u64)>,
    /// The last committed record, and what each node said it was.
    end: u64,
    commits: Vec<Option<u64>>,
    fault_at: u64,
}

fn play(stage: &mut Stage, o: &Options, nodes: &Nodes, requests: u64) -> Result<Outcome, String> {
    let ports = free_ports(1 + REPLICAS)?;
    let (feed, replica_ports) = (ports[0], &ports[1..]);
    for id in 1..=NODES {
        std::fs::create_dir_all(nodes.home(id)).map_err(|e| e.to_string())?;
        nodes.start(stage, id)?;
    }
    let first = wait(stage, "a leader", |_| nodes.leader())?;
    stage.note(&format!("node {first} leads"));
    let fault_at = requests / 5;
    for (id, port) in (1..).zip(replica_ports) {
        let mut args = vec![
            ("port", port.to_string()),
            ("hash-every", HASH_EVERY.to_string()),
        ];
        if id == WRONG {
            args.push(("fault", fault_at.to_string()));
        }
        stage.start(&format!("replica{id}"), &args)?;
    }
    let args = [
        ("tails", list(&nodes.tails)),
        ("feed", feed.to_string()),
        ("replicas", list(replica_ports)),
    ];
    stage.start("observer", &args)?;
    let args = [
        ("clients", list(&nodes.clients)),
        ("feed", feed.to_string()),
        ("seed", o.maybe("seed")?.unwrap_or(42u64).to_string()),
        (
            "events",
            o.maybe("events")?.unwrap_or(EVENTS as u64).to_string(),
        ),
        ("out", nodes.dir.join("result.txt").display().to_string()),
    ];
    stage.start("trader", &args)?;
    stage.note(&format!(
        "{requests} requests to send; replica {WRONG} will apply record {fault_at} wrongly"
    ));

    let mut killed: Vec<(usize, u64)> = Vec::new();
    let mut down: Option<usize> = None;
    let mut done = false;
    while !done || down.is_some() {
        stage.listen()?;
        done = stage.last("trader", "sent").is_some();
        let sent = if done {
            requests
        } else {
            stage.last("trader", "progress").unwrap_or(0)
        };
        match (killed.len(), down) {
            // A node down is started again after a sixth of the requests.
            (n, Some(id)) if sent >= requests * (1 + 2 * n as u64).min(5) / 6 => {
                nodes.start(stage, id)?;
                stage.note(&format!("node {id} started again after {sent} requests"));
                down = None;
            }
            (0, None) if sent >= requests / 3 && !done => {
                let id = wait(stage, "the leader", |_| nodes.leader())?;
                let term = nodes.metric(id, "sentinel_node_term").unwrap_or(0);
                take_down(stage, id, sent, "the leader")?;
                killed.push((id, term));
                down = Some(id);
            }
            (1, None) if sent >= requests * 2 / 3 && !done => {
                // Only when the first is back: two of three are needed.
                let back = killed[0].0;
                let commit = nodes.metric(back, "sentinel_node_commit_index");
                let at = stage.all("observer", "at").last();
                let follows = at.and_then(|w| w.get(1)?.parse::<usize>().ok());
                let caught_up = commit.is_some_and(|c| c >= sent);
                if let Some(id) = follows.filter(|&id| caught_up && id > 0) {
                    let term = (1..=NODES).filter_map(|i| nodes.metric(i, "sentinel_node_term"));
                    let term = term.max().unwrap_or(0);
                    take_down(stage, id, sent, "which the observer follows")?;
                    killed.push((id, term));
                    down = Some(id);
                }
            }
            _ => thread::sleep(Duration::from_millis(2)),
        }
    }
    stage.note("the agents are done");
    let end = wait(stage, "every node to have every record", |_| {
        nodes.settled()
    })?;
    wait(stage, "the observer to have every record", |s| {
        let at = s.all("observer", "at").last()?;
        (at.first()?.parse() == Ok(end) && at.get(2) == Some(&"1")).then_some(())
    })?;
    let commits = (1..=NODES)
        .map(|id| nodes.metric(id, "sentinel_node_commit_index"))
        .collect();
    stage.note(&format!("{end} records on every node; stopping"));
    stage.finish("trader")?;
    stage.finish("observer")?;
    for id in 1..=REPLICAS {
        stage.finish(&format!("replica{id}"))?;
    }
    for id in 1..=NODES {
        stage.finish(&format!("node{id}"))?;
    }
    Ok(Outcome {
        killed,
        end,
        commits,
        fault_at,
    })
}

fn take_down(stage: &mut Stage, id: usize, sent: u64, why: &str) -> Result<(), String> {
    let name = format!("node{id}");
    stage.kill(&name)?;
    stage.note(&format!("killed node {id}, {why}, after {sent} requests"));
    Ok(())
}

/// A node's log, read from its files.
fn log_of(dir: &Path) -> Result<Vec<Record>, String> {
    let storage = DirStorage::open(dir).map_err(|e| e.to_string())?;
    let mut all = Vec::new();
    scan_any(&storage, &mut |r| {
        all.push(r);
        Ok(())
    })
    .map_err(|e| format!("{}: {e}", dir.display()))?;
    Ok(all)
}

/// The state hashes a replica reports while it applies the log.
fn hashes(mut r: Replica, log: &[Record]) -> (Replica, BTreeMap<u64, u64>) {
    let mut all = BTreeMap::new();
    for chunk in log.chunks(1_000) {
        for m in r.on_message(ToReplica::Records(encode_records(chunk))) {
            if let FromReplica::Hash { seq, hash } = m {
                all.insert(seq, hash);
            }
        }
    }
    (r, all)
}

/// The checks and whether each held.
#[derive(Default)]
pub struct Checks(Vec<bool>);

impl Checks {
    pub fn that(&mut self, holds: bool, what: &str, detail: String) {
        println!("{}  {what}: {detail}", if holds { "ok  " } else { "FAIL" });
        self.0.push(holds);
    }

    pub fn summary(&self) -> Result<bool, String> {
        let held = self.0.iter().filter(|h| **h).count();
        println!("{held} of {} checks hold", self.0.len());
        Ok(held == self.0.len())
    }
}

fn check(stage: &Stage, nodes: &Nodes, o: &Options, seen: &Outcome) -> Result<bool, String> {
    let mut c = Checks::default();
    let seed = o.maybe("seed")?.unwrap_or(42);
    let events = o.maybe("events")?.unwrap_or(EVENTS);
    let logs: Vec<Vec<Record>> = (1..=NODES)
        .map(|id| log_of(&nodes.home(id)))
        .collect::<Result<_, _>>()?;
    let log = &logs[0];

    // The agents.
    let got = std::fs::read_to_string(nodes.dir.join("result.txt")).map_err(|e| e.to_string())?;
    let want = format!("{:?}", run_here(&market(seed, events)));
    c.that(
        got == want,
        "the agents' result equals a run without a network",
        format!("{} characters of it", want.len()),
    );
    let wire: Vec<_> = stage.all("trader", "wire").flatten().collect();
    let trouble: Vec<String> = ["trader", "observer"]
        .iter()
        .flat_map(|w| stage.all(w, "trouble").map(|t| t.join(" ")))
        .collect();
    c.that(
        wire == ["clean", "1", "extra", "0"] && trouble.is_empty(),
        "every report and feed message is the expected one",
        if trouble.is_empty() {
            "no difference, nothing extra".to_string()
        } else {
            trouble.join("; ")
        },
    );
    let sent = stage.last("trader", "sent").unwrap_or(0);
    let mut next: BTreeMap<u32, u64> = BTreeMap::new();
    let mut requests: Vec<&Record> = log.iter().filter(|r| r.request.is_some()).collect();
    let in_order = requests.iter().all(|r| {
        let n = next.entry(r.client).or_insert(0);
        *n += 1;
        r.client_seq == *n
    });
    // Each client confirms its reports from time to time, beside what the
    // agents ask for.
    requests.retain(|r| !matches!(r.request, Some(Request::Confirm { .. })));
    c.that(
        in_order && requests.len() as u64 == sent && sent > 0,
        "every request is in the log once",
        format!("{} of {sent}", requests.len()),
    );

    // The nodes.
    c.that(
        logs.iter().all(|l| l == log) && log.len() as u64 == seen.end,
        "the nodes' logs are equal",
        format!("{} records each", log.len()),
    );
    let lost = stage.all("trader", "connections").flatten().nth(1);
    let lost: u64 = lost.and_then(|n| n.parse().ok()).unwrap_or(0);
    let terms: BTreeSet<u64> = requests.iter().map(|r| r.term).collect();
    let first = seen.killed.first();
    let taken_over = first.is_some_and(|(_, term)| terms.iter().any(|t| t > term));
    c.that(
        seen.killed.len() == 2 && taken_over && lost >= CLIENTS as u64,
        "trading went on after a leader was killed",
        format!(
            "killed nodes {:?}, requests in terms {terms:?}, {lost} client connections lost",
            seen.killed.iter().map(|k| k.0).collect::<Vec<_>>()
        ),
    );
    let changed = stage.last("observer", "changed node").unwrap_or(0);
    c.that(
        changed >= 1,
        "the observer went on at another node",
        format!("{changed} connections lost"),
    );
    c.that(
        seen.commits.iter().all(|m| *m == Some(log.len() as u64)),
        "each node's metrics give the number of records in its log",
        format!("{:?}", seen.commits),
    );

    // The replicas.
    let new = || Replica::new(GatewayConfig::default(), HASH_EVERY);
    let (right, true_hashes) = hashes(new(), log);
    let fault = Fault::Misapply { at: seen.fault_at };
    let (_, wrong_hashes) = hashes(new().with_fault(fault), log);
    let expected = true_hashes
        .iter()
        .zip(&wrong_hashes)
        .find(|(a, b)| a != b)
        .map(|((seq, a), (_, b))| format!("{WRONG} {seq} {b} {a}"));
    let flagged: Vec<String> = stage
        .all("observer", "flagged")
        .map(|w| w.join(" "))
        .collect();
    c.that(
        expected.is_some() && flagged.first() == expected.as_ref() && flagged.len() == 1,
        "the wrong replica is found at the first comparison after its fault, and no other",
        format!("record {}, found: {flagged:?}", seen.fault_at),
    );
    let rebuilt: Vec<_> = stage.all("observer", "rebuilt").map(|w| w[0]).collect();
    c.that(
        rebuilt == [WRONG.to_string()],
        "it is rebuilt from the others",
        format!("rebuilt: {rebuilt:?}"),
    );
    let agreed: BTreeMap<u64, u64> = stage
        .all("observer", "agreed")
        .filter_map(|w| Some((w.first()?.parse().ok()?, w.get(1)?.parse().ok()?)))
        .collect();
    c.that(
        agreed == true_hashes && !agreed.is_empty(),
        "the replicas agreed on the state the log gives at every comparison",
        format!("{} of {}", agreed.len(), true_hashes.len()),
    );
    let want = format!("{} {}", log.len(), state_hash(right.gateway()));
    let finals: Vec<String> = (1..=REPLICAS)
        .filter_map(|id| stage.all(&format!("replica{id}"), "final").last())
        .map(|w| w.join(" "))
        .collect();
    c.that(
        finals.len() == REPLICAS && finals.iter().all(|f| *f == want),
        "at the end every replica has that state",
        format!("record and hash {want}"),
    );

    // The feed.
    let mut gw = Gateway::new(GatewayConfig::default(), Exchange::new());
    for r in log {
        if let Some(request) = r.request {
            gw.apply_logged(r.client, r.client_seq, request)
                .map_err(|e| e.to_string())?;
        }
    }
    let book = book_hash(gw.exchange().book()).to_string();
    let feeds: Vec<_> = stage
        .all("trader", "feed book")
        .chain(stage.all("observer", "book"))
        .flatten()
        .collect();
    c.that(
        feeds.len() == CLIENTS + 1 && feeds.iter().all(|f| *f == book),
        "every book made from the feed is the exchange's",
        format!("{} books", feeds.len()),
    );
    c.summary()
}

/// Runs the scenario and its checks; true if all of them hold.
pub fn run(o: &Options) -> Result<bool, String> {
    let (seed, events) = (
        o.maybe("seed")?.unwrap_or(42),
        o.maybe("events")?.unwrap_or(EVENTS),
    );
    in_folder(o, "cluster", |stage, dir| {
        // How many requests the agents will make, from a run without
        // processes.
        let mut venue = NetVenue::new(NetConfig::sequenced());
        run_on(&market(seed, events), &mut venue);
        let requests = venue.finish().requests_sent;
        let ports = free_ports(4 * NODES)?;
        let nodes = Nodes {
            dir: dir.to_path_buf(),
            peers: ports[..NODES].to_vec(),
            clients: ports[NODES..2 * NODES].to_vec(),
            tails: ports[2 * NODES..3 * NODES].to_vec(),
            metrics: ports[3 * NODES..].to_vec(),
        };
        let seen = play(stage, o, &nodes, requests)?;
        check(stage, &nodes, o, &seen)
    })
}

/// Runs a scenario in a folder of its own: the one named by `--dir`, which
/// is kept, or one that goes when every check held.
pub fn in_folder(
    o: &Options,
    kind: &str,
    scenario: impl FnOnce(&mut Stage, &Path) -> Result<bool, String>,
) -> Result<bool, String> {
    let own = o.maybe::<PathBuf>("dir")?;
    let dir = own.clone().unwrap_or_else(|| {
        let name = format!("sentinel-{kind}-{}", std::process::id());
        std::env::temp_dir().join(name)
    });
    if std::fs::read_dir(&dir).is_ok_and(|mut d| d.next().is_some()) {
        return Err(format!("{} is not empty", dir.display()));
    }
    let (say, lines) = mpsc::channel();
    let mut stage = Stage {
        parts: BTreeMap::new(),
        said: BTreeMap::new(),
        lines,
        say,
        started: Instant::now(),
    };
    let good = scenario(&mut stage, &dir).map_err(|why| {
        stage.parts.clear();
        for (who, lines) in &stage.said {
            eprintln!("{who}: {}", lines.last().map_or("", String::as_str));
        }
        format!("{why} (files kept in {})", dir.display())
    })?;
    if good && own.is_none() {
        // Made by this run, under its own name.
        let _ = std::fs::remove_dir_all(&dir);
    } else {
        println!("files kept in {}", dir.display());
    }
    let seconds = stage.started.elapsed().as_secs_f64();
    println!(
        "{} in {seconds:.1} s",
        if good { "passed" } else { "FAILED" }
    );
    Ok(good)
}
