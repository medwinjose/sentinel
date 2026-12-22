//! Runs experiments on a cluster of processes on this machine.
//!
//! sentinel-jobs node   --id N --cluster C --dir DIR [--policy always|every16]
//! sentinel-jobs worker --id N --cluster C --store DIR --cpus N [--gpus N]
//!                      [--memory-mb N] --allow NAME=PATH ... [--lease-ms N]
//! sentinel-jobs run    --campaign N --cluster C --store DIR --jobs FILE
//!                      --out FILE [--repeat P] [--seed S] [--tries N]
//!                      [--lease-ms N]
//! sentinel-jobs local  --nodes N --workers N --dir DIR --store DIR
//!                      --campaign N --jobs FILE --out FILE --cpus N
//!                      --allow NAME=PATH ... [the options above]
//!
//! `C` lists every node's two ports on 127.0.0.1, for the other nodes and
//! for clients: `7101:7201,7102:7202,7103:7203`. Worker ids are 1 to 999,
//! campaigns 1000 and up. A file of jobs has a line per job: the SHA-256 of
//! its description in the store, processors, GPUs, memory in MB. `--repeat`
//! gives a share of the jobs, drawn with `--seed`, to two workers that must
//! agree. The output has a line per job: its number, `ok` and the hash of
//! the result, or what went wrong. A campaign started again with the same
//! arguments goes on where it stopped. `local` starts nodes and workers,
//! runs the campaign and stops them.
//!
//! With `--with-parent` a node or a worker ends when its standard input
//! closes, so that it does not outlive the process that started it.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::net::{Ipv4Addr, SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use sentinel_gateway::consensus::NodeConfig;
use sentinel_gateway::consensus_net::{start_node, Observe, Ports};
use sentinel_gateway::gateway::GatewayConfig;
use sentinel_gateway::wal::SyncPolicy;
use sentinel_jobs::driver::{Driver, NewJob, Outcome};
use sentinel_jobs::process::{guard, until_input_ends, work, WorkerConfig};
use sentinel_jobs::store::{from_hex, hex, Store};
use sentinel_jobs::table::{JobTable, Needs};
use sentinel_jobs::Link;

const FIRST_CAMPAIGN: u32 = 1_000;
const HEARTBEAT_MS: u32 = 1_000;

struct Options {
    values: BTreeMap<String, String>,
    allow: Vec<String>,
    with_parent: bool,
}

impl Options {
    fn parse(args: &[String]) -> Result<Self, String> {
        let mut o = Self {
            values: BTreeMap::new(),
            allow: Vec::new(),
            with_parent: false,
        };
        let mut args = args.iter();
        while let Some(k) = args.next() {
            let name = k.strip_prefix("--").ok_or(format!("unexpected {k}"))?;
            if name == "with-parent" {
                o.with_parent = true;
                continue;
            }
            let v = args.next().ok_or(format!("{k} needs a value"))?.clone();
            if name == "allow" {
                o.allow.push(v);
            } else if o.values.insert(name.to_string(), v).is_some() {
                return Err(format!("{k} given twice"));
            }
        }
        Ok(o)
    }

    fn text(&self, name: &str) -> Result<&str, String> {
        let v = self
            .values
            .get(name)
            .ok_or(format!("--{name} is missing"))?;
        Ok(v)
    }

    fn number<T: std::str::FromStr>(&self, name: &str) -> Result<T, String> {
        let v = self.text(name)?;
        v.parse().map_err(|_| format!("--{name}: {v}"))
    }

    fn number_or<T: std::str::FromStr>(&self, name: &str, default: T) -> Result<T, String> {
        if self.values.contains_key(name) {
            self.number(name)
        } else {
            Ok(default)
        }
    }

    fn known(&self, names: &[&str]) -> Result<(), String> {
        match self.values.keys().find(|k| !names.contains(&k.as_str())) {
            Some(k) => Err(format!("unknown option --{k}")),
            None => Ok(()),
        }
    }

    /// Each node's ports: for nodes, for clients.
    fn cluster(&self) -> Result<Vec<(u16, u16)>, String> {
        let list = self.text("cluster")?;
        list.split(',')
            .map(|n| {
                let (p, c) = n.split_once(':')?;
                Some((p.parse().ok()?, c.parse().ok()?))
            })
            .collect::<Option<_>>()
            .ok_or(format!("--cluster: {list}"))
    }

    fn clients(&self) -> Result<Vec<SocketAddr>, String> {
        let c = self.cluster()?;
        Ok(c.iter().map(|(_, c)| local(*c)).collect())
    }

    fn programs(&self) -> Result<BTreeMap<String, PathBuf>, String> {
        let one = |a: &String| {
            let (name, path) = a.split_once('=')?;
            Some((name.to_string(), PathBuf::from(path)))
        };
        let all: Option<_> = self.allow.iter().map(one).collect();
        all.ok_or("--allow NAME=PATH".into())
    }
}

fn local(port: u16) -> SocketAddr {
    (Ipv4Addr::LOCALHOST, port).into()
}

/// True while this process should go on.
fn parent(o: &Options) -> Arc<AtomicBool> {
    if o.with_parent {
        until_input_ends()
    } else {
        Arc::new(AtomicBool::new(true))
    }
}

fn node(o: &Options) -> Result<(), String> {
    o.known(&["id", "cluster", "dir", "policy"])?;
    let id: u32 = o.number("id")?;
    let cluster = o.cluster()?;
    let me = (id as usize)
        .checked_sub(1)
        .and_then(|i| cluster.get(i))
        .ok_or("--id is not in the cluster")?;
    let ids: Vec<u32> = (1..=cluster.len() as u32).collect();
    let mut cfg = NodeConfig::new(id, ids.clone());
    cfg.policy = match o.values.get("policy").map(String::as_str) {
        None | Some("always") => SyncPolicy::Always,
        Some("every16") => SyncPolicy::EveryN(16),
        Some(p) => return Err(format!("--policy: {p}")),
    };
    cfg.deferred_sync = true;
    // Jobs may keep every processor busy, and nothing here is urgent.
    cfg.election_min_ms = 500;
    cfg.election_max_ms = 1_000;
    cfg.seed = u64::from(id);
    cfg.order_ports = ids.iter().zip(&cluster).map(|(i, c)| (*i, c.1)).collect();
    let peers = ids
        .iter()
        .zip(&cluster)
        .map(|(i, c)| (*i, local(c.0)))
        .collect();
    let ports = Ports::bind(me.0, me.1, 0).map_err(|e| format!("ports {me:?}: {e}"))?;
    let dir = PathBuf::from(o.text("dir")?);
    let observe = Observe::default();
    let n = start_node::<JobTable>(
        cfg,
        GatewayConfig::default(),
        &dir,
        ports,
        peers,
        observe,
        Instant::now(),
    )
    .map_err(|e| e.to_string())?;
    let alive = parent(o);
    while alive.load(Ordering::SeqCst) {
        if let Some(f) = n.status().failure {
            return Err(format!("node {id} stopped: {f}"));
        }
        thread::sleep(Duration::from_millis(50));
    }
    Ok(())
}

fn worker(o: &Options) -> Result<(), String> {
    o.known(&[
        "id",
        "cluster",
        "store",
        "cpus",
        "gpus",
        "memory-mb",
        "lease-ms",
    ])?;
    let id: u32 = o.number("id")?;
    if !(1..FIRST_CAMPAIGN).contains(&id) {
        return Err(format!("--id of a worker is 1 to {}", FIRST_CAMPAIGN - 1));
    }
    let store = Store::open(Path::new(o.text("store")?)).map_err(|e| e.to_string())?;
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    let cfg = WorkerConfig {
        offer: Needs {
            cpus: o.number("cpus")?,
            gpus: o.number_or("gpus", 0)?,
            memory_mb: o.number_or("memory-mb", 1_000)?,
        },
        nonce: since.map_or(0, |d| d.as_nanos() as u64),
        renew_ms: o.number_or("lease-ms", 5_000u64)? / 4,
        programs: o.programs()?,
        guard: std::env::current_exe().map_err(|e| e.to_string())?,
    };
    let mut link = Link::new(id, HEARTBEAT_MS, o.clients()?);
    let alive = parent(o);
    let go_on = || alive.load(Ordering::SeqCst);
    work(&mut link, &store, &cfg, go_on, |what| {
        eprintln!("worker {id}: {what}")
    });
    Ok(())
}

/// The jobs of a file, with the share `repeat` of them asked for twice.
fn read_jobs(o: &Options, store: &Store) -> Result<Vec<NewJob>, String> {
    let file = o.text("jobs")?;
    let repeat: f64 = o.number_or("repeat", 0.0)?;
    let tries: u8 = o.number_or("tries", 5)?;
    let mut rng: u64 = o.number_or("seed", 1)?;
    let mut draw = || {
        // SplitMix64.
        rng = rng.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = rng;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        ((z ^ (z >> 31)) >> 11) as f64 / (1u64 << 53) as f64
    };
    let text = fs::read_to_string(file).map_err(|e| format!("{file}: {e}"))?;
    let mut jobs = Vec::new();
    for (i, line) in text.lines().enumerate() {
        let bad = || format!("{file} line {}: {line}", i + 1);
        let f: Vec<&str> = line.split_whitespace().collect();
        let [spec, cpus, gpus, memory] = f[..] else {
            return Err(bad());
        };
        let spec = from_hex(spec).ok_or_else(bad)?;
        store.get(&spec).map_err(|e| format!("{}: {e}", bad()))?;
        jobs.push(NewJob {
            spec,
            needs: Needs {
                cpus: cpus.parse().map_err(|_| bad())?,
                gpus: gpus.parse().map_err(|_| bad())?,
                memory_mb: memory.parse().map_err(|_| bad())?,
            },
            copies: if draw() < repeat { 2 } else { 1 },
            tries,
        });
    }
    Ok(jobs)
}

fn campaign(
    o: &Options,
    cluster: Vec<SocketAddr>,
    mut watch: impl FnMut() -> Result<(), String>,
) -> Result<bool, String> {
    let id: u32 = o.number("campaign")?;
    if id < FIRST_CAMPAIGN {
        return Err(format!("--campaign is {FIRST_CAMPAIGN} or more"));
    }
    let store = Store::open(Path::new(o.text("store")?)).map_err(|e| e.to_string())?;
    let jobs = read_jobs(o, &store)?;
    let total = jobs.len();
    let repeated = jobs.iter().filter(|j| j.copies > 1).count();
    let start = Instant::now();
    let mut link = Link::new(id, HEARTBEAT_MS, cluster);
    let mut driver = Driver::new(jobs, o.number_or("lease-ms", 5_000)?, link.now_ms());
    let mut warned = false;
    while !driver.finished() {
        watch()?;
        for r in link.poll(Duration::from_millis(20)) {
            let now = link.now_ms();
            driver.on_report(r, now);
        }
        if link.up() {
            for r in driver.on_tick(link.now_ms()) {
                link.send(r);
            }
        }
        if driver.seen().stuck >= 3 && !warned {
            warned = true;
            eprintln!("jobs are waiting and no worker has room for them");
        }
    }
    let mut out = String::new();
    let mut good = 0;
    for (n, outcome) in driver.outcomes() {
        out += &match outcome {
            Outcome::Result(h) => {
                store
                    .get(h)
                    .map_err(|e| format!("result of job {n}: {e}"))?;
                good += 1;
                format!("{n} ok {}\n", hex(h))
            }
            Outcome::GivenUp(why) => format!("{n} given-up {why:?}\n"),
            Outcome::Refused(why) => format!("{n} refused {why:?}\n"),
        };
    }
    let file = o.text("out")?;
    fs::write(file, out).map_err(|e| format!("{file}: {e}"))?;
    let seen = driver.seen();
    println!(
        "{good} of {total} jobs done in {:.2} s; {repeated} repeated, {} results taken back, \
         {} leases expired, {} connections lost",
        start.elapsed().as_secs_f64(),
        seen.reopened,
        seen.leases_expired,
        link.losses
    );
    Ok(good == total)
}

/// Processes that end with this one.
struct Children(Vec<(String, Child)>);

impl Drop for Children {
    fn drop(&mut self) {
        for (_, c) in &mut self.0 {
            // Closing its input asks it to end, with the jobs it runs.
            drop(c.stdin.take());
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        for (_, c) in &mut self.0 {
            while matches!(c.try_wait(), Ok(None)) && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(5));
            }
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

fn free_ports(n: usize) -> std::io::Result<Vec<u16>> {
    let held: Vec<TcpListener> = (0..n)
        .map(|_| TcpListener::bind(local(0)))
        .collect::<Result<_, _>>()?;
    held.iter()
        .map(|l| l.local_addr().map(|a| a.port()))
        .collect()
}

fn run_local(o: &Options) -> Result<bool, String> {
    let nodes: usize = o.number_or("nodes", 3)?;
    let workers: u32 = o.number("workers")?;
    let ports = free_ports(2 * nodes).map_err(|e| e.to_string())?;
    let cluster: Vec<String> = ports
        .chunks(2)
        .map(|p| format!("{}:{}", p[0], p[1]))
        .collect();
    let cluster = cluster.join(",");
    let me = std::env::current_exe().map_err(|e| e.to_string())?;
    let dir = PathBuf::from(o.text("dir")?);
    let mut children = Children(Vec::new());
    let mut start = |name: String, args: Vec<String>| -> Result<(), String> {
        let c = Command::new(&me)
            .args(args)
            .arg("--with-parent")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .map_err(|e| format!("{name}: {e}"))?;
        children.0.push((name, c));
        Ok(())
    };
    let with = |o: &Options, args: &mut Vec<String>, names: &[&str]| {
        for n in names {
            if let Some(v) = o.values.get(*n) {
                args.extend([format!("--{n}"), v.clone()]);
            }
        }
    };
    for id in 1..=nodes {
        let home = dir.join(format!("node{id}"));
        fs::create_dir_all(&home).map_err(|e| e.to_string())?;
        let mut args = vec!["node".into(), "--id".into(), id.to_string()];
        args.extend(["--cluster".into(), cluster.clone()]);
        args.extend(["--dir".into(), home.display().to_string()]);
        with(o, &mut args, &["policy"]);
        start(format!("node {id}"), args)?;
    }
    for id in 1..=workers {
        let mut args = vec!["worker".into(), "--id".into(), id.to_string()];
        args.extend(["--cluster".into(), cluster.clone()]);
        with(
            o,
            &mut args,
            &["store", "cpus", "gpus", "memory-mb", "lease-ms"],
        );
        for a in &o.allow {
            args.extend(["--allow".into(), a.clone()]);
        }
        start(format!("worker {id}"), args)?;
    }
    let addrs = ports.chunks(2).map(|p| local(p[1])).collect();
    // The cluster goes on without some of them, but not without all.
    let watch = || {
        let mut gone = Vec::new();
        for (name, c) in &mut children.0 {
            if let Ok(Some(status)) = c.try_wait() {
                gone.push(format!("{name}: {status}"));
            }
        }
        let lost = |kind: &str| gone.iter().filter(|g| g.starts_with(kind)).count();
        if 2 * lost("node") > nodes || lost("worker") == workers as usize {
            return Err(format!("too many processes ended: {}", gone.join(", ")));
        }
        Ok(())
    };
    campaign(o, addrs, watch)
}

/// `exec PROGRAM ARGS...`, which a worker calls for every job.
fn exec(mut args: impl Iterator<Item = OsString>) -> ExitCode {
    let program = args.next().unwrap_or_default();
    match guard(&program, &args.collect::<Vec<_>>()) {
        Ok(Some(0)) => ExitCode::SUCCESS,
        Ok(_) => ExitCode::FAILURE,
        Err(e) => {
            eprintln!("{}: {e}", program.display());
            ExitCode::FAILURE
        }
    }
}

fn main() -> ExitCode {
    let mut raw = std::env::args_os().skip(1);
    if raw.next().is_some_and(|a| a == "exec") {
        return exec(raw);
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some((command, rest)) = args.split_first() else {
        eprintln!("sentinel-jobs node | worker | run | local; see docs/scheduler.md");
        return ExitCode::FAILURE;
    };
    let run = |o: &Options| {
        o.known(&[
            "campaign", "cluster", "store", "jobs", "out", "repeat", "seed", "tries", "lease-ms",
        ])?;
        campaign(o, o.clients()?, || Ok(()))
    };
    let done = Options::parse(rest).and_then(|o| match command.as_str() {
        "node" => node(&o).map(|()| true),
        "worker" => worker(&o).map(|()| true),
        "run" => run(&o),
        "local" => run_local(&o),
        c => Err(format!("unknown command {c}")),
    });
    match done {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(2),
        Err(e) => {
            eprintln!("sentinel-jobs {command}: {e}");
            ExitCode::FAILURE
        }
    }
}
