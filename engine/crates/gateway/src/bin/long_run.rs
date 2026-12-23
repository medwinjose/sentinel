//! Runs one gateway for a long time and measures what it keeps: live heap,
//! the newest snapshot and the files on disk. Each tenth of the run gives a
//! line with the largest values seen in it, looked at 200 times.
//!
//! long_run --dir DIR [--requests N] [--clients C] [--confirm-every R]
//!          [--snapshot-every S] [--policy always|never|every:N]
//!
//! DIR must not exist or be empty; the log and the snapshots are written
//! there and removed at the end. The clients trade with each other through
//! logged-on sessions in this process, without sockets, and confirm their
//! reports after every R (0: never, and the gateway then keeps them all).
//! The heap is everything this process holds, the clients included. After the
//! CSV come the time and the requests per second.

use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::VecDeque;
use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use sentinel_gateway::gateway::{Gateway, GatewayConfig, Output};
use sentinel_gateway::protocol::{content, ClientMsg, Report, Request, ServerMsg};
use sentinel_gateway::snapshot::{recover, DurableConfig};
use sentinel_gateway::storage::DirStorage;
use sentinel_gateway::wal::{SyncPolicy, DEFAULT_SEGMENT_BYTES};

struct Counting;

static LIVE: AtomicU64 = AtomicU64::new(0);
static PEAK: AtomicU64 = AtomicU64::new(0);

fn took(n: usize) {
    let live = LIVE.fetch_add(n as u64, Ordering::Relaxed) + n as u64;
    PEAK.fetch_max(live, Ordering::Relaxed);
}

// SAFETY: every call is forwarded unchanged to the system allocator; the
// counters do not affect it.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        took(layout.size());
        // SAFETY: the caller upholds `GlobalAlloc::alloc`'s contract.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size() as u64, Ordering::Relaxed);
        // SAFETY: `ptr` was allocated by `System` with this layout.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        took(new_size);
        LIVE.fetch_sub(layout.size() as u64, Ordering::Relaxed);
        // SAFETY: the caller upholds `GlobalAlloc::realloc`'s contract.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

struct Args {
    dir: PathBuf,
    requests: u64,
    clients: u32,
    confirm_every: u64,
    snapshot_every: u64,
    policy: SyncPolicy,
}

fn parse() -> Result<Args, String> {
    let mut a = Args {
        dir: PathBuf::new(),
        requests: 10_000_000,
        clients: 8,
        confirm_every: 1_000,
        snapshot_every: 100_000,
        policy: SyncPolicy::Never,
    };
    let mut args = std::env::args().skip(1);
    while let Some(k) = args.next() {
        let v = args.next().ok_or(format!("{k} needs a value"))?;
        let number = || v.parse::<u64>().map_err(|e| format!("{k}: {e}"));
        match k.as_str() {
            "--dir" => a.dir = PathBuf::from(&v),
            "--requests" => a.requests = number()?.max(10),
            "--clients" => a.clients = number()?.clamp(1, 64) as u32,
            "--confirm-every" => a.confirm_every = number()?,
            "--snapshot-every" => a.snapshot_every = number()?,
            "--policy" => {
                a.policy = match v.as_str() {
                    "always" => SyncPolicy::Always,
                    "never" => SyncPolicy::Never,
                    _ => v
                        .strip_prefix("every:")
                        .and_then(|n| n.parse().ok())
                        .filter(|&n| n > 0)
                        .map(SyncPolicy::EveryN)
                        .ok_or(format!("--policy {v}"))?,
                }
            }
            _ => return Err(format!("unknown option {k}")),
        }
    }
    if a.dir.as_os_str().is_empty() {
        return Err("--dir is needed".into());
    }
    Ok(a)
}

/// Orders a client leaves open before it cancels its oldest.
const OPEN: usize = 40;

struct Trader {
    next_seq: u64,
    next_order: u64,
    received: u64,
    confirmed: u64,
    open: VecDeque<u64>,
}

/// The next of a fixed sequence of well mixed numbers (SplitMix64).
fn draw(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

impl Trader {
    fn request(&mut self, confirm_every: u64, random: &mut u64) -> Request {
        if confirm_every > 0 && self.received >= self.confirmed + confirm_every {
            self.confirmed = self.received;
            return Request::Confirm {
                through: self.received,
            };
        }
        if self.open.len() >= OPEN {
            if let Some(cl_ord_id) = self.open.pop_front() {
                return Request::Cancel { cl_ord_id };
            }
        }
        let r = draw(random);
        self.next_order += 1;
        self.open.push_back(self.next_order);
        Request::NewOrder {
            cl_ord_id: self.next_order,
            side: (r % 2) as u8,
            price: 100_000 + (r >> 8) as i64 % 21,
            quantity: 1 + (r >> 32) % 10,
        }
    }
}

/// Bytes of the files whose names start with `prefix`, and of the largest.
fn files(dir: &Path, prefix: &str) -> std::io::Result<(u64, u64)> {
    let (mut all, mut largest) = (0, 0);
    for e in fs::read_dir(dir)? {
        let e = e?;
        if e.file_name().to_string_lossy().starts_with(prefix) {
            let n = e.metadata()?.len();
            all += n;
            largest = largest.max(n);
        }
    }
    Ok((all, largest))
}

fn run(a: &Args) -> Result<(), Box<dyn Error>> {
    if a.dir.exists() && fs::read_dir(&a.dir)?.next().is_some() {
        return Err("--dir must be empty or absent".into());
    }
    let cfg = DurableConfig {
        policy: a.policy,
        segment_bytes: DEFAULT_SEGMENT_BYTES,
        snapshot_every: a.snapshot_every,
    };
    let mut gateway = GatewayConfig::default();
    if a.confirm_every == 0 {
        gateway.max_unconfirmed = usize::MAX;
    }
    let (mut gw, mut log, _): (Gateway, _, _) = recover(DirStorage::open(&a.dir)?, cfg, gateway)?;
    gw.record_applied();
    let mut traders: Vec<Trader> = (0..a.clients)
        .map(|_| Trader {
            next_seq: 1,
            next_order: 0,
            received: 0,
            confirmed: 0,
            open: VecDeque::new(),
        })
        .collect();
    for id in 0..a.clients {
        gw.on_connect(u64::from(id), 0);
        let hello = ClientMsg::Logon {
            client_id: id,
            next_seq: 1,
            last_received: 0,
            heartbeat_ms: 60_000,
        };
        gw.on_data(u64::from(id), &hello.encode(), 0);
    }
    println!("requests,heap_bytes,heap_peak_bytes,snapshot_bytes,disk_bytes");
    let (mut heap, mut newest, mut disk) = (0, 0, 0);
    let (started, mut random) = (Instant::now(), 82);
    let mut done = 0;
    let mut outputs = Vec::new();
    while done < a.requests {
        for (id, t) in traders.iter_mut().enumerate() {
            let request = t.request(a.confirm_every, &mut random);
            let seq = t.next_seq;
            t.next_seq += 1;
            let msg = ClientMsg::App { seq, request };
            outputs.extend(gw.on_data(id as u64, &msg.encode(), 0));
        }
        log.log_applied(&mut gw)?;
        // As the server does for its feed.
        let _ = gw.exchange_mut().take_market_data();
        for o in outputs.drain(..) {
            let Output::Send(to, bytes) = o else {
                return Err("a session was closed".into());
            };
            let t = &mut traders[to as usize];
            match ServerMsg::decode(content(&bytes)) {
                Ok(ServerMsg::App { seq, report }) if seq == t.received + 1 => {
                    t.received = seq;
                    if let Report::Reject { reason, .. } = report {
                        // A cancel of an order filled meanwhile is usual.
                        use sentinel_gateway::protocol::RejectReason::UnknownClientOrderId;
                        if reason != UnknownClientOrderId {
                            return Err(format!("refused: {reason:?}").into());
                        }
                    }
                }
                other => return Err(format!("client {to}: {other:?}").into()),
            }
        }
        let before = done;
        done += u64::from(a.clients);
        let passed = |parts: u64| done * parts / a.requests > before * parts / a.requests;
        if passed(2_000) {
            heap = heap.max(LIVE.load(Ordering::Relaxed));
            let snapshots = files(&a.dir, "snap-")?;
            newest = newest.max(snapshots.1);
            disk = disk.max(snapshots.0 + files(&a.dir, "wal-")?.0);
        }
        if passed(10) {
            let peak = PEAK.swap(0, Ordering::Relaxed);
            println!("{done},{heap},{peak},{newest},{disk}");
            (heap, newest, disk) = (0, 0, 0);
        }
    }
    let secs = started.elapsed().as_secs_f64();
    let state = gw.encode_state();
    drop((gw, log));
    let started = Instant::now();
    let (back, log, _): (Gateway, _, _) = recover(DirStorage::open(&a.dir)?, cfg, gateway)?;
    let recovery = started.elapsed().as_secs_f64();
    if back.encode_state() != state {
        return Err("the state recovered is not the one there was".into());
    }
    drop(log);
    println!(
        "{done} requests in {secs:.1} s, {:.0} per second; recovered in {recovery:.2} s, state {} bytes",
        done as f64 / secs,
        state.len()
    );
    for e in fs::read_dir(&a.dir)? {
        let e = e?;
        let name = e.file_name();
        let name = name.to_string_lossy();
        if name.starts_with("wal-") || name.starts_with("snap-") {
            fs::remove_file(e.path())?;
        }
    }
    let _ = fs::remove_dir(&a.dir);
    Ok(())
}

fn main() -> ExitCode {
    match parse().and_then(|a| run(&a).map_err(|e| e.to_string())) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}
