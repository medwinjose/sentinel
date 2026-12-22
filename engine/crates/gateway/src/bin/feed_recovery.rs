//! Measures how a market-data subscriber recovers while orders keep
//! coming: a gateway on loopback TCP, traders sending at a fixed rate for a
//! time, and subscribers that read slowly through a small queue, so that
//! messages are dropped for them all the time.
//!
//! feed_recovery [--seconds S] [--rate R] [--queue Q] [--subscribers N]
//!               [--pause MS] [--runs K]
//!
//! A gap is open from the moment a subscriber sees a message missing until
//! it holds everything up to some later message again. Prints CSV, one line
//! per run: recoveries finished while the orders kept coming, their median,
//! 99th percentile and maximum in ms, the share of polls that found the
//! subscriber in step, and the time until every subscriber was in step after
//! the last order.

use std::net::SocketAddr;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use sentinel_gateway::client::{Client, FeedSubscriber};
use sentinel_gateway::feed::FeedConfig;
use sentinel_gateway::protocol::{Request, SIDE_ASK, SIDE_BID};
use sentinel_gateway::server::{start, ServerConfig};

struct Args {
    seconds: u64,
    rate: u64,
    queue: usize,
    subscribers: u32,
    pause: u64,
    runs: u32,
}

const TRADERS: u32 = 2;

fn parse() -> Result<Args, String> {
    let mut a = Args {
        seconds: 10,
        rate: 20_000,
        queue: 64,
        subscribers: 4,
        pause: 2,
        runs: 3,
    };
    let mut it = std::env::args().skip(1);
    while let Some(flag) = it.next() {
        let v = it.next().ok_or(format!("{flag} needs a value"))?;
        let n = v.parse::<u64>().map_err(|e| format!("{flag}: {e}"))?;
        match flag.as_str() {
            "--seconds" => a.seconds = n,
            "--rate" => a.rate = n.max(1),
            "--queue" => a.queue = n as usize,
            "--subscribers" => a.subscribers = n as u32,
            "--pause" => a.pause = n,
            "--runs" => a.runs = n as u32,
            other => return Err(format!("unknown option {other}")),
        }
    }
    Ok(a)
}

/// Orders that rest at eleven prices a side and never cross, each cancelled
/// 50 orders later, so that the book stays small and every request changes
/// a level.
fn trade(addr: SocketAddr, id: u32, a: &Args) -> Result<u64, String> {
    let e = |e: std::io::Error| e.to_string();
    let mut c = Client::connect(addr, id, 1_000).map_err(e)?;
    let start = Instant::now();
    let gap = f64::from(TRADERS) / a.rate as f64;
    let mut sent = 0u64;
    let mut order = 0u64;
    while start.elapsed().as_secs() < a.seconds {
        while (sent as f64) * gap <= start.elapsed().as_secs_f64() {
            let request = if sent % 2 == 1 && order > 50 {
                Request::Cancel {
                    cl_ord_id: order - 50,
                }
            } else {
                order += 1;
                let (side, away) = if order.is_multiple_of(2) {
                    (SIDE_BID, -1)
                } else {
                    (SIDE_ASK, 1)
                };
                Request::NewOrder {
                    cl_ord_id: order,
                    side,
                    price: 1_000 + away * (1 + (order % 11) as i64),
                    quantity: 1 + order % 7,
                }
            };
            c.send(request).map_err(e)?;
            sent += 1;
        }
        while c.recv(Duration::ZERO).map_err(e)?.is_some() {}
        thread::yield_now();
    }
    Ok(sent)
}

struct Seen {
    recoveries: Vec<u64>,
    in_step: u64,
    polls: u64,
    settle_ms: u64,
}

fn subscribe(addr: SocketAddr, a: &Args, over: &AtomicBool) -> Result<Seen, String> {
    let e = |e: std::io::Error| e.to_string();
    let mut s = FeedSubscriber::connect(addr, FeedConfig::default()).map_err(e)?;
    let (mut in_step, mut polls) = (0, 0);
    while !over.load(Ordering::SeqCst) {
        s.poll(Duration::from_millis(1)).map_err(e)?;
        thread::sleep(Duration::from_millis(a.pause));
        polls += 1;
        in_step += u64::from(s.client().is_synced());
    }
    let recoveries = s.client().stats().recoveries_ms.clone();
    // The orders are over: read without pauses until in step and quiet.
    let end = Instant::now();
    let mut last = (s.client().next_expected(), Instant::now());
    while last.1.elapsed() < Duration::from_millis(300) || !s.client().is_synced() {
        s.poll(Duration::from_millis(1)).map_err(e)?;
        let next = s.client().next_expected();
        if next != last.0 || !s.client().is_synced() {
            last = (next, Instant::now());
        }
        if end.elapsed() > Duration::from_secs(30) {
            return Err("a subscriber did not come back into step".into());
        }
    }
    Ok(Seen {
        recoveries,
        in_step,
        polls,
        settle_ms: last.1.duration_since(end).as_millis() as u64,
    })
}

fn run(a: &Args, k: u32) -> Result<(), String> {
    let local = SocketAddr::from(([127, 0, 0, 1], 0));
    let srv = start(ServerConfig {
        bind: local,
        feed_bind: Some(local),
        feed_queue: a.queue,
        ..ServerConfig::default()
    })
    .map_err(|e| e.to_string())?;
    let (addr, feed) = (srv.local_addr(), srv.feed_addr().ok_or("no feed")?);
    let over = AtomicBool::new(false);
    let (sent, seen) = thread::scope(|s| {
        let subs: Vec<_> = (0..a.subscribers)
            .map(|_| s.spawn(|| subscribe(feed, a, &over)))
            .collect();
        let traders: Vec<_> = (1..=TRADERS)
            .map(|id| s.spawn(move || trade(addr, id, a)))
            .collect();
        let mut sent = Ok(0);
        for t in traders {
            let r = t
                .join()
                .unwrap_or_else(|_| Err("a trader failed".to_string()));
            sent = sent.and_then(|n: u64| r.map(|m| n + m));
        }
        over.store(true, Ordering::SeqCst);
        let seen: Result<Vec<Seen>, String> = subs
            .into_iter()
            .map(|h| {
                h.join()
                    .unwrap_or_else(|_| Err("a subscriber failed".to_string()))
            })
            .collect();
        (sent, seen)
    });
    let (sent, seen) = (sent?, seen?);
    let mut all: Vec<u64> = seen.iter().flat_map(|s| s.recoveries.clone()).collect();
    all.sort_unstable();
    let q = |p: f64| {
        all.get(((all.len().max(1) - 1) as f64 * p).round() as usize)
            .map_or("none".to_string(), |v| v.to_string())
    };
    let polls: u64 = seen.iter().map(|s| s.polls).sum();
    println!(
        "{k},{sent},{},{},{},{},{:.3},{}",
        all.len(),
        q(0.5),
        q(0.99),
        q(1.0),
        seen.iter().map(|s| s.in_step).sum::<u64>() as f64 / polls.max(1) as f64,
        seen.iter().map(|s| s.settle_ms).max().unwrap_or(0)
    );
    srv.shutdown().map_err(|e| e.to_string())?;
    Ok(())
}

fn main() -> ExitCode {
    let r = parse().and_then(|a| {
        println!("run,requests,recoveries,median_ms,p99_ms,max_ms,share_in_step,settle_ms");
        (1..=a.runs).try_for_each(|k| run(&a, k))
    });
    match r {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("feed_recovery: {e}");
            ExitCode::FAILURE
        }
    }
}
