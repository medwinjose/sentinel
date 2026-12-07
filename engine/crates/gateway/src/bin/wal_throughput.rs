//! Measures the write-ahead log's append throughput and commit latency on
//! real files, for one sync policy and batch size.
//!
//! wal_throughput --dir DIR --policy always|never|every:N [--batch B] [--records N]
//!
//! DIR must not exist or be empty; the log is written there and removed at
//! the end. Prints one line: policy, batch, records, seconds, records per
//! second, commits, syncs, and commit latency percentiles in microseconds.

use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

use sentinel_gateway::protocol::Request;
use sentinel_gateway::storage::DirStorage;
use sentinel_gateway::wal::{scan, LogScan, SyncPolicy, Wal, DEFAULT_SEGMENT_BYTES};

fn parse_policy(v: &str) -> Option<SyncPolicy> {
    match v {
        "always" => Some(SyncPolicy::Always),
        "never" => Some(SyncPolicy::Never),
        _ => v
            .strip_prefix("every:")
            .and_then(|n| n.parse::<u32>().ok())
            .filter(|&n| n >= 1)
            .map(SyncPolicy::EveryN),
    }
}

fn percentile(sorted: &[u64], p: f64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let i = ((sorted.len() - 1) as f64 * p).round() as usize;
    sorted[i.min(sorted.len() - 1)]
}

fn run(dir: PathBuf, policy: SyncPolicy, batch: u64, records: u64) -> std::io::Result<String> {
    if dir.exists() && fs::read_dir(&dir)?.next().is_some() {
        return Err(std::io::Error::other("--dir must be empty or absent"));
    }
    let storage = DirStorage::open(&dir)?;
    let empty = LogScan {
        segments: Vec::new(),
        next_seq: 1,
        torn: None,
    };
    let mut wal = Wal::open(storage, &empty, policy, DEFAULT_SEGMENT_BYTES)?;
    let mut latencies = Vec::with_capacity((records / batch.max(1) + 1) as usize);
    let mut syncs = 0u64;
    let start = Instant::now();
    let mut written = 0u64;
    let mut client_seq = 0u64;
    while written < records {
        let n = batch.max(1).min(records - written);
        let t = Instant::now();
        for _ in 0..n {
            client_seq += 1;
            wal.append(
                1,
                client_seq,
                Request::NewOrder {
                    cl_ord_id: client_seq,
                    side: (client_seq % 2) as u8,
                    price: 100_000 + (client_seq % 50) as i64,
                    quantity: 1 + client_seq % 9,
                },
            )?;
        }
        if wal.commit()? {
            syncs += 1;
        }
        latencies.push(t.elapsed().as_micros() as u64);
        written += n;
    }
    wal.sync()?;
    let secs = start.elapsed().as_secs_f64();
    drop(wal);
    // Read back what was written, as a check that the log is whole.
    let check = DirStorage::open(&dir)?;
    let mut count = 0u64;
    let found = scan(&check, &mut |_| {
        count += 1;
        Ok(())
    })
    .map_err(|e| std::io::Error::other(e.to_string()))?;
    if count != records || found.torn.is_some() {
        return Err(std::io::Error::other(format!(
            "read back {count} of {records} records"
        )));
    }
    for (name, _, _) in &found.segments {
        fs::remove_file(dir.join(name))?;
    }
    let _ = fs::remove_dir(&dir);
    latencies.sort_unstable();
    Ok(format!(
        "policy {policy:?} batch {batch} records {records} seconds {secs:.3} records/s {:.0} commits {} syncs {syncs} commit_us p50 {} p90 {} p99 {} max {}",
        records as f64 / secs,
        latencies.len(),
        percentile(&latencies, 0.5),
        percentile(&latencies, 0.9),
        percentile(&latencies, 0.99),
        latencies.last().copied().unwrap_or(0)
    ))
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut dir = None;
    let mut policy = None;
    let mut batch = 1u64;
    let mut records = 20_000u64;
    let mut i = 0;
    while i < args.len() {
        let v = args.get(i + 1).map(String::as_str);
        match (args[i].as_str(), v) {
            ("--dir", Some(v)) => dir = Some(PathBuf::from(v)),
            ("--policy", Some(v)) => policy = parse_policy(v),
            ("--batch", Some(v)) => match v.parse() {
                Ok(b) => batch = b,
                Err(_) => return usage(),
            },
            ("--records", Some(v)) => match v.parse() {
                Ok(r) => records = r,
                Err(_) => return usage(),
            },
            _ => return usage(),
        }
        i += 2;
    }
    let (Some(dir), Some(policy)) = (dir, policy) else {
        return usage();
    };
    match run(dir, policy, batch, records) {
        Ok(line) => {
            println!("{line}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("wal_throughput: {e}");
            ExitCode::from(1)
        }
    }
}

fn usage() -> ExitCode {
    eprintln!(
        "usage: wal_throughput --dir DIR --policy always|never|every:N [--batch B] [--records N]"
    );
    ExitCode::from(2)
}
