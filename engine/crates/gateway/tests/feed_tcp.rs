//! The market-data feed over TCP on 127.0.0.1: subscribers rebuild the book
//! while order clients trade, through queues small enough to drop messages;
//! a subscriber that never reads does not hold up the core.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use rand::rngs::StdRng;
use rand::{RngExt, SeedableRng};
use sentinel_gateway::client::{Client, FeedSubscriber};
use sentinel_gateway::feed::{book_hash, FeedConfig, FeedMsg, FeedRequest, FeedStats};
use sentinel_gateway::protocol::{FrameBuffer, Report, Request, ServerMsg, VERSION};
use sentinel_gateway::server::{start, ServerConfig};

const T: Duration = Duration::from_secs(10);

fn requests(client: u32, n: usize) -> Vec<Request> {
    let mut rng = StdRng::seed_from_u64(4900 + u64::from(client));
    let mut next = 1u64;
    let mut out = Vec::new();
    for _ in 0..n {
        let r: f64 = rng.random();
        let known = rng.random_range(1..next.max(2));
        if r < 0.65 {
            out.push(Request::NewOrder {
                cl_ord_id: next,
                side: rng.random_range(0..2),
                price: rng.random_range(95..=105),
                quantity: rng.random_range(1..=20),
            });
            next += 1;
        } else if r < 0.85 {
            out.push(Request::Cancel { cl_ord_id: known });
        } else {
            out.push(Request::Replace {
                cl_ord_id: known,
                new_cl_ord_id: next,
                price: rng.random_range(95..=105),
                quantity: rng.random_range(1..=20),
            });
            next += 1;
        }
    }
    out.push(Request::Cancel {
        cl_ord_id: u64::MAX,
    });
    out
}

/// Sends the client's requests and waits for the reject of the last one,
/// which marks that all were applied.
#[allow(clippy::expect_used)] // a failed connection fails the test
fn trade(addr: SocketAddr, client: u32, n: usize) {
    let mut c = Client::connect(addr, client, 1000).expect("connect");
    let mut requests = requests(client, n).into_iter().peekable();
    while let Some(r) = requests.next() {
        c.send(r).expect("send");
        // Not after the last one: its reject may have arrived already.
        while requests.peek().is_some() && c.recv(Duration::from_millis(0)).expect("recv").is_some()
        {
        }
    }
    let deadline = Instant::now() + T;
    loop {
        match c.recv(Duration::from_millis(100)).expect("recv") {
            Some(ServerMsg::App {
                report:
                    Report::Reject {
                        cl_ord_id: u64::MAX,
                        ..
                    },
                ..
            }) => return,
            _ => assert!(Instant::now() < deadline, "client {client}: no end marker"),
        }
    }
}

/// Reads the feed (pausing `pause` between reads) until the orders are done
/// and it has been in sync for a while; returns its hash and statistics.
#[allow(clippy::expect_used)] // a failed connection fails the test
fn subscribe(addr: SocketAddr, pause: Duration, done: Arc<AtomicBool>) -> (u64, FeedStats) {
    let mut s = FeedSubscriber::connect(addr, FeedConfig::default()).expect("subscribe");
    let mut done_at: Option<Instant> = None;
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        s.poll(Duration::from_millis(1)).expect("poll");
        if !pause.is_zero() {
            thread::sleep(pause);
        }
        if done.load(Ordering::SeqCst) {
            let t = *done_at.get_or_insert_with(Instant::now);
            if t.elapsed() > Duration::from_millis(300) && s.client().is_synced() {
                return (s.client().state_hash(), s.client().stats().clone());
            }
        }
        assert!(Instant::now() < deadline, "subscriber did not settle");
    }
}

fn percentile(sorted: &[u64], q: f64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    sorted[((sorted.len() - 1) as f64 * q).round() as usize]
}

#[test]
fn subscribers_rebuild_the_book_over_tcp_through_small_queues() {
    let srv = start(ServerConfig {
        bind: SocketAddr::from(([127, 0, 0, 1], 0)),
        feed_bind: Some(SocketAddr::from(([127, 0, 0, 1], 0))),
        feed_queue: 2,
        ..ServerConfig::default()
    })
    .expect("start");
    let (addr, feed) = (srv.local_addr(), srv.feed_addr().expect("feed"));
    let done = Arc::new(AtomicBool::new(false));
    let pauses = [0, 0, 0, 0, 0, 0, 20, 20];
    let subs: Vec<_> = pauses
        .iter()
        .map(|&ms| {
            let done = Arc::clone(&done);
            thread::spawn(move || subscribe(feed, Duration::from_millis(ms), done))
        })
        .collect();
    thread::sleep(Duration::from_millis(100));
    let traders: Vec<_> = (1..=4u32)
        .map(|c| thread::spawn(move || trade(addr, c, 1500)))
        .collect();
    for t in traders {
        t.join().expect("trader");
    }
    done.store(true, Ordering::SeqCst);
    let results: Vec<(u64, FeedStats)> = subs
        .into_iter()
        .map(|h| h.join().expect("subscriber"))
        .collect();
    let exchange = srv.shutdown().expect("shutdown");
    let want = book_hash(exchange.book());
    let mut rec = Vec::new();
    let mut gaps = 0;
    for (i, (hash, st)) in results.iter().enumerate() {
        assert_eq!(*hash, want, "subscriber {i}");
        eprintln!(
            "subscriber {i} (pause {} ms): applied {}, gaps {}, retransmit requests {}, \
             snapshot requests {}, snapshots applied {}, duplicates {}",
            pauses[i],
            st.applied,
            st.gaps,
            st.retransmit_requests,
            st.snapshot_requests,
            st.snapshots_applied,
            st.duplicates
        );
        gaps += st.gaps;
        rec.extend(&st.recoveries_ms);
    }
    rec.sort_unstable();
    eprintln!(
        "recovery ms over all subscribers: n {} median {} p90 {} p99 {} max {}",
        rec.len(),
        percentile(&rec, 0.5),
        percentile(&rec, 0.9),
        percentile(&rec, 0.99),
        rec.last().copied().unwrap_or(0)
    );
    assert!(gaps > 0, "no message was dropped: recovery not exercised");
}

#[test]
fn a_subscriber_recovers_while_the_orders_keep_coming() {
    let srv = start(ServerConfig {
        bind: SocketAddr::from(([127, 0, 0, 1], 0)),
        feed_bind: Some(SocketAddr::from(([127, 0, 0, 1], 0))),
        feed_queue: 2,
        ..ServerConfig::default()
    })
    .expect("start");
    let (addr, feed) = (srv.local_addr(), srv.feed_addr().expect("feed"));
    let done = Arc::new(AtomicBool::new(false));
    let trader = {
        let done = Arc::clone(&done);
        thread::spawn(move || {
            let mut c = Client::connect(addr, 1, 1000).expect("connect");
            let mut id = 0;
            while !done.load(Ordering::SeqCst) {
                for r in requests(1, 200) {
                    // New ids for every round.
                    let r = match r {
                        Request::NewOrder {
                            side,
                            price,
                            quantity,
                            ..
                        } => {
                            id += 1;
                            Request::NewOrder {
                                cl_ord_id: id,
                                side,
                                price,
                                quantity,
                            }
                        }
                        _ => Request::Cancel {
                            cl_ord_id: id.saturating_sub(20),
                        },
                    };
                    c.send(r).expect("send");
                    while c.recv(Duration::ZERO).expect("recv").is_some() {}
                }
            }
        })
    };
    let mut s = FeedSubscriber::connect(feed, FeedConfig::default()).expect("subscribe");
    let deadline = Instant::now() + Duration::from_secs(30);
    // Every recovery counted here ends while the orders keep coming.
    while s.client().stats().recoveries_ms.len() < 20 {
        s.poll(Duration::from_millis(1)).expect("poll");
        thread::sleep(Duration::from_millis(1));
        let n = s.client().stats().recoveries_ms.len();
        assert!(Instant::now() < deadline, "{n} recoveries under load");
    }
    assert!(!trader.is_finished());
    done.store(true, Ordering::SeqCst);
    trader.join().expect("trader");
    srv.shutdown().expect("shutdown");
}

#[test]
fn a_subscriber_that_never_reads_does_not_hold_up_the_core() {
    let srv = start(ServerConfig {
        bind: SocketAddr::from(([127, 0, 0, 1], 0)),
        feed_bind: Some(SocketAddr::from(([127, 0, 0, 1], 0))),
        feed_queue: 16,
        ..ServerConfig::default()
    })
    .expect("start");
    let (addr, feed) = (srv.local_addr(), srv.feed_addr().expect("feed"));
    let mut mute = TcpStream::connect(feed).expect("connect");
    mute.write_all(&FeedRequest::Snapshot.encode())
        .expect("send");
    let done = Arc::new(AtomicBool::new(false));
    let subs: Vec<_> = (0..2)
        .map(|_| {
            let done = Arc::clone(&done);
            thread::spawn(move || subscribe(feed, Duration::ZERO, done))
        })
        .collect();
    thread::sleep(Duration::from_millis(100));
    let start_t = Instant::now();
    let traders: Vec<_> = (1..=4u32)
        .map(|c| thread::spawn(move || trade(addr, c, 3000)))
        .collect();
    for t in traders {
        t.join().expect("trader");
    }
    eprintln!(
        "orders done in {} ms with a subscriber that never reads",
        start_t.elapsed().as_millis()
    );
    done.store(true, Ordering::SeqCst);
    let results: Vec<(u64, FeedStats)> = subs
        .into_iter()
        .map(|h| h.join().expect("subscriber"))
        .collect();
    let exchange = srv.shutdown().expect("shutdown");
    let want = book_hash(exchange.book());
    for (hash, _) in &results {
        assert_eq!(*hash, want);
    }
    // The mute subscriber's connection is closed at shutdown.
    let mut buf = [0u8; 4096];
    mute.set_read_timeout(Some(T)).expect("timeout");
    let mut total = 0;
    loop {
        match mute.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => total += n,
        }
    }
    eprintln!("the mute subscriber had {total} bytes waiting");
}

#[test]
fn feed_addresses_must_be_loopback() {
    let err = start(ServerConfig {
        bind: SocketAddr::from(([127, 0, 0, 1], 0)),
        feed_bind: Some("0.0.0.0:0".parse().expect("address")),
        ..ServerConfig::default()
    })
    .err()
    .expect("refused");
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
}

#[test]
fn a_malformed_feed_request_closes_the_subscriber() {
    let srv = start(ServerConfig {
        bind: SocketAddr::from(([127, 0, 0, 1], 0)),
        feed_bind: Some(SocketAddr::from(([127, 0, 0, 1], 0))),
        feed_heartbeat_ms: 10,
        ..ServerConfig::default()
    })
    .expect("start");
    let mut s = TcpStream::connect(srv.feed_addr().expect("feed")).expect("connect");
    s.write_all(&[3, 0, VERSION, 0x7F, 0]).expect("send");
    s.set_read_timeout(Some(T)).expect("timeout");
    let mut buf = [0u8; 4096];
    let start_t = Instant::now();
    loop {
        match s.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => assert!(start_t.elapsed() < T, "not closed"),
        }
    }
    srv.shutdown().expect("shutdown");
}

/// Reads feed frames until `want` accepts one, or fails after `T`.
#[allow(clippy::expect_used)] // a failed read fails the test
fn read_until(s: &mut TcpStream, want: impl Fn(&FeedMsg) -> bool) {
    let mut frames = FrameBuffer::default();
    let mut buf = [0u8; 4096];
    let deadline = Instant::now() + T;
    loop {
        while let Some(c) = frames.next_frame().expect("frame") {
            if want(&FeedMsg::decode(&c).expect("message")) {
                return;
            }
        }
        assert!(Instant::now() < deadline, "message not received");
        let n = s.read(&mut buf).expect("read");
        assert!(n > 0, "closed");
        frames.push(&buf[..n]);
    }
}

#[test]
fn the_server_sends_heartbeats_with_the_last_sequence_number() {
    let srv = start(ServerConfig {
        bind: SocketAddr::from(([127, 0, 0, 1], 0)),
        feed_bind: Some(SocketAddr::from(([127, 0, 0, 1], 0))),
        feed_heartbeat_ms: 20,
        ..ServerConfig::default()
    })
    .expect("start");
    let mut s = TcpStream::connect(srv.feed_addr().expect("feed")).expect("connect");
    s.set_read_timeout(Some(T)).expect("timeout");
    read_until(&mut s, |m| matches!(m, FeedMsg::Heartbeat { last_seq: 0 }));
    let mut c = Client::connect(srv.local_addr(), 1, 1000).expect("connect");
    c.send(Request::NewOrder {
        cl_ord_id: 1,
        side: 0,
        price: 100,
        quantity: 5,
    })
    .expect("send");
    // One level message is published: the heartbeat then carries 1.
    read_until(&mut s, |m| matches!(m, FeedMsg::Heartbeat { last_seq: 1 }));
    srv.shutdown().expect("shutdown");
}
