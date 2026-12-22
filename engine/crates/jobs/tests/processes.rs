//! The scheduler as processes on this machine, some of them killed.

#![allow(clippy::unwrap_used, clippy::panic)]

use std::fs;
use std::net::{SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use sentinel_jobs::spec::Spec;
use sentinel_jobs::store::{from_hex, hash, hex, Store};
use sentinel_jobs::Link;

const LIMIT: Duration = Duration::from_secs(60);
const LEASE_MS: &str = "1500";

struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let d =
            std::env::temp_dir().join(format!("sentinel-jobs-{name}-{}-{n}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        Self(d)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Killed when dropped, as `kill -9` would.
struct Process(Child);

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Cluster {
    dir: Dir,
    ports: Vec<(u16, u16)>,
}

impl Cluster {
    fn new(name: &str) -> Self {
        let held: Vec<TcpListener> = (0..6)
            .map(|_| TcpListener::bind("127.0.0.1:0").unwrap())
            .collect();
        let p: Vec<u16> = held
            .iter()
            .map(|l| l.local_addr().unwrap().port())
            .collect();
        Self {
            dir: Dir::new(name),
            ports: p.chunks(2).map(|c| (c[0], c[1])).collect(),
        }
    }

    fn start(&self, args: &[&str], lies: bool) -> Process {
        let list: Vec<String> = self.ports.iter().map(|(p, c)| format!("{p}:{c}")).collect();
        let mut c = Command::new(env!("CARGO_BIN_EXE_sentinel-jobs"));
        c.args(args).args(["--cluster", &list.join(",")]);
        c.stdout(Stdio::null()).stderr(Stdio::null());
        if lies {
            c.env("EXAMPLE_JOB_LIES", "1");
        }
        Process(c.spawn().unwrap())
    }

    fn path(&self, name: &str) -> String {
        self.dir.0.join(name).display().to_string()
    }

    fn node(&self, id: usize) -> Process {
        let dir = self.path(&format!("node{id}"));
        fs::create_dir_all(&dir).unwrap();
        self.start(&["node", "--id", &id.to_string(), "--dir", &dir], false)
    }

    fn worker(&self, id: u32, lies: bool) -> Process {
        let program = format!("example={}", env!("CARGO_BIN_EXE_example_job"));
        let (id, store) = (id.to_string(), self.path("store"));
        let args = [
            "worker",
            "--id",
            &id,
            "--store",
            &store,
            "--cpus",
            "2",
            "--allow",
            &program,
            "--lease-ms",
            LEASE_MS,
        ];
        self.start(&args, lies)
    }

    fn driver(&self, repeat: &str) -> Process {
        let (store, jobs, out) = (self.path("store"), self.path("jobs"), self.path("out"));
        let args = [
            "run",
            "--campaign",
            "1000",
            "--store",
            &store,
            "--jobs",
            &jobs,
            "--out",
            &out,
            "--repeat",
            repeat,
            "--lease-ms",
            LEASE_MS,
        ];
        self.start(&args, false)
    }

    /// Jobs with the seeds 0 to n - 1.
    fn jobs(&self, n: u64, rounds: u64, pause: u64) {
        let store = Store::open(Path::new(&self.path("store"))).unwrap();
        let mut list = String::new();
        for seed in 0..n {
            let spec = Spec {
                program: "example".into(),
                args: [seed, rounds, pause].map(|a| a.to_string()).into(),
                env: Vec::new(),
            };
            let h = store.put(spec.encode().as_bytes()).unwrap();
            list += &format!("{} 1 0 10\n", hex(&h));
        }
        fs::write(self.path("jobs"), list).unwrap();
    }

    fn leader(&self) -> usize {
        let nodes: Vec<SocketAddr> = self
            .ports
            .iter()
            .map(|p| ([127, 0, 0, 1], p.1).into())
            .collect();
        let mut link = Link::new(2_000, 1_000, nodes);
        let deadline = Instant::now() + LIMIT;
        while Instant::now() < deadline {
            link.poll(Duration::from_millis(10));
            if let Some(a) = link.leader() {
                return self.ports.iter().position(|p| p.1 == a.port()).unwrap() + 1;
            }
        }
        panic!("no leader");
    }

    /// Waits until this many results are in the store.
    fn wait_for_files(&self, n: usize) {
        let deadline = Instant::now() + LIMIT;
        while fs::read_dir(self.dir.0.join("store/files"))
            .unwrap()
            .count()
            < n
        {
            assert!(Instant::now() < deadline, "the jobs do not go on");
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn results(&self) -> Vec<String> {
        let store = Store::open(Path::new(&self.path("store"))).unwrap();
        let text = fs::read_to_string(self.path("out")).unwrap();
        text.lines()
            .enumerate()
            .map(|(i, l)| {
                let f: Vec<&str> = l.split(' ').collect();
                assert_eq!((f[0], f[1]), ((i + 1).to_string().as_str(), "ok"), "{l}");
                String::from_utf8(store.get(&from_hex(f[2]).unwrap()).unwrap()).unwrap()
            })
            .collect()
    }
}

fn finish(mut p: Process) -> i32 {
    let deadline = Instant::now() + LIMIT;
    loop {
        if let Some(s) = p.0.try_wait().unwrap() {
            return s.code().unwrap();
        }
        assert!(Instant::now() < deadline, "the driver does not end");
        thread::sleep(Duration::from_millis(10));
    }
}

/// What the job prints when nothing goes wrong, worked out here.
fn expected(n: u64, rounds: u64) -> Vec<String> {
    (0..n)
        .map(|seed| {
            let h = (0..rounds).fold(hash(&seed.to_le_bytes()), |h, _| hash(&h));
            format!("{}\n", hex(&h))
        })
        .collect()
}

#[test]
fn a_campaign_survives_the_loss_of_a_worker_the_leader_and_its_driver() {
    let c = Cluster::new("kills");
    c.jobs(40, 12, 20);
    let mut nodes: Vec<Option<Process>> = (1..=3).map(|i| Some(c.node(i))).collect();
    let mut workers: Vec<Process> = (1..=3).map(|i| c.worker(i, false)).collect();
    let driver = c.driver("0.2");
    c.wait_for_files(40 + 5);
    drop(workers.remove(0));
    c.wait_for_files(40 + 12);
    let leader = c.leader();
    nodes[leader - 1] = None;
    c.wait_for_files(40 + 20);
    drop(driver);
    assert!(!Path::new(&c.path("out")).exists());
    thread::sleep(Duration::from_millis(200));
    // The same campaign again, the worker back under its old id, the node
    // back with its old log.
    let driver = c.driver("0.2");
    workers.push(c.worker(1, false));
    nodes[leader - 1] = Some(c.node(leader));
    assert_eq!(finish(driver), 0);
    assert_eq!(c.results(), expected(40, 12));
}

#[test]
fn a_lying_worker_process_is_found_out() {
    let c = Cluster::new("liar");
    c.jobs(30, 2, 5);
    let _nodes: Vec<Process> = (1..=3).map(|i| c.node(i)).collect();
    // The liar comes first, so it is sure to have jobs.
    let mut liar = c.worker(1, true);
    let driver = c.driver("0.5");
    c.wait_for_files(30 + 1);
    let _honest: Vec<Process> = (2..=4).map(|i| c.worker(i, false)).collect();
    assert_eq!(finish(driver), 0);
    assert_eq!(c.results(), expected(30, 2));
    // It was told and stopped.
    let deadline = Instant::now() + LIMIT;
    while liar.0.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "the liar still works");
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn a_killed_worker_takes_its_jobs_with_it() {
    let c = Cluster::new("orphans");
    // Two jobs that would run for a minute and note every round.
    c.jobs(2, 6_000, 10);
    let _nodes: Vec<Process> = (1..=3).map(|i| c.node(i)).collect();
    let worker = c.worker(1, false);
    let _driver = c.driver("0");
    let leases = c.dir.0.join("store/leases");
    let rounds = || -> Vec<String> {
        let dirs = fs::read_dir(&leases).unwrap();
        dirs.filter_map(|d| fs::read_to_string(d.unwrap().path().join("checkpoint/state")).ok())
            .collect()
    };
    let deadline = Instant::now() + LIMIT;
    while rounds().len() < 2 {
        assert!(Instant::now() < deadline, "the jobs do not start");
        thread::sleep(Duration::from_millis(5));
    }
    drop(worker);
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let before = rounds();
        thread::sleep(Duration::from_millis(500));
        if rounds() == before {
            return;
        }
        assert!(Instant::now() < deadline, "the jobs run on");
    }
}

#[test]
fn a_job_that_is_not_allowed_or_fails_is_given_up() {
    let c = Cluster::new("allow");
    c.jobs(1, 1, 0);
    let store = Store::open(Path::new(&c.path("store"))).unwrap();
    let mut list = String::new();
    for (program, args) in [
        // By its path instead of the name it is allowed under.
        (env!("CARGO_BIN_EXE_example_job"), ["1", "1"]),
        // Prints nothing and ends with an error.
        ("example", ["not", "numbers"]),
    ] {
        let spec = Spec {
            program: program.into(),
            args: args.map(String::from).into(),
            env: Vec::new(),
        };
        let h = store.put(spec.encode().as_bytes()).unwrap();
        list += &format!("{} 1 0 10\n", hex(&h));
    }
    let good = fs::read_to_string(c.path("jobs")).unwrap();
    fs::write(c.path("jobs"), list + &good).unwrap();
    let _nodes: Vec<Process> = (1..=3).map(|i| c.node(i)).collect();
    let _worker = c.worker(1, false);
    assert_eq!(finish(c.driver("0")), 2);
    let out = fs::read_to_string(c.path("out")).unwrap();
    let result = hex(&hash(expected(1, 1)[0].as_bytes()));
    let lines = [
        "1 given-up NoTriesLeft",
        "2 given-up NoTriesLeft",
        &format!("3 ok {result}"),
    ];
    assert_eq!(out.lines().collect::<Vec<_>>(), lines);
}
