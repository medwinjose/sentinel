//! What a gateway keeps stays bounded: reports a client has confirmed are
//! forgotten, one that never confirms meets a limit, used order ids are kept
//! for a window, and a gateway that runs alone removes the log its snapshots
//! cover.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::io::{self, Read, Write};
use std::time::{Duration, Instant};

use sentinel_gateway::client::Client;
use sentinel_gateway::exchange::{Exchange, USED_IDS_KEPT};
use sentinel_gateway::gateway::{Gateway, GatewayConfig, Output};
use sentinel_gateway::protocol::{
    content, ClientMsg, LogoutReason, RejectReason, Report, Request, ServerMsg, SIDE_ASK, SIDE_BID,
};
use sentinel_gateway::replication::{
    Cluster, Event, InlineLink, Rejoin, Replica, ReplicaLink, Sequencer,
};
use sentinel_gateway::server::{start, Durability, ServerConfig};
use sentinel_gateway::snapshot::{recover, state_hash, DurableConfig, MAX_COUNTER};
use sentinel_gateway::storage::{MemStorage, Storage};
use sentinel_gateway::wal::SyncPolicy;

const LIMIT: usize = 20;

fn small() -> GatewayConfig {
    GatewayConfig {
        max_unconfirmed: LIMIT,
        ..GatewayConfig::default()
    }
}

fn order(id: u64, side: u8, price: i64, quantity: u64) -> Request {
    Request::NewOrder {
        cl_ord_id: id,
        side,
        price,
        quantity,
    }
}

fn logon(client: u32, next_seq: u64, last_received: u64) -> Vec<u8> {
    ClientMsg::Logon {
        client_id: client,
        next_seq,
        last_received,
        heartbeat_ms: 1_000,
    }
    .encode()
}

/// What the outputs say to `conn`, and whether they close it.
fn said(conn: u64, out: &[Output]) -> (Vec<ServerMsg>, bool) {
    let mut msgs = Vec::new();
    let mut closed = false;
    for o in out {
        match o {
            Output::Send(c, b) if *c == conn => msgs.push(ServerMsg::decode(content(b)).unwrap()),
            Output::Close(c) if *c == conn => closed = true,
            _ => {}
        }
    }
    (msgs, closed)
}

/// A client's session driven by hand.
struct Hand {
    conn: u64,
    next: u64,
}

impl Hand {
    fn on(g: &mut Gateway, conn: u64, client: u32, last: u64) -> (Self, Vec<ServerMsg>, bool) {
        let next = g.session(client).map_or(1, |s| s.0);
        g.on_connect(conn, 0);
        let out = g.on_data(conn, &logon(client, next, last), 0);
        let (msgs, closed) = said(conn, &out);
        (Self { conn, next }, msgs, closed)
    }

    fn send(&mut self, g: &mut Gateway, request: Request) -> (Vec<ServerMsg>, bool) {
        let seq = self.next;
        self.next += 1;
        let out = g.on_data(self.conn, &ClientMsg::App { seq, request }.encode(), 0);
        said(self.conn, &out)
    }
}

fn refused(reason: LogoutReason, first_report: u64) -> (Vec<ServerMsg>, bool) {
    let msg = ServerMsg::Logout {
        reason,
        leader_port: 0,
        first_report,
    };
    (vec![msg], true)
}

#[test]
fn confirmed_reports_are_forgotten_and_later_ones_replayed() {
    let mut g = Gateway::new(GatewayConfig::default(), Exchange::new());
    let (mut c, ..) = Hand::on(&mut g, 1, 7, 0);
    for id in 1..=10 {
        c.send(&mut g, order(id, SIDE_BID, 100, 1));
    }
    let answer = |through, request, seq| {
        let report = Report::Confirmed { through, request };
        (vec![ServerMsg::App { seq, report }], false)
    };
    assert_eq!(
        c.send(&mut g, Request::Confirm { through: 6 }),
        answer(6, 11, 11)
    );
    assert_eq!((g.session(7), g.forgotten(7)), (Some((12, 11)), 6));
    // Fewer than before changes nothing; more than there are means all.
    assert_eq!(
        c.send(&mut g, Request::Confirm { through: 2 }),
        answer(6, 12, 12)
    );
    let small = g.encode_state().len();
    assert_eq!(
        c.send(&mut g, Request::Confirm { through: 99 }),
        answer(12, 13, 13)
    );
    assert!(g.encode_state().len() < small);
    assert_eq!(
        g.exchange().book().best_bid(),
        Some(100),
        "no order touched"
    );

    // One state, one encoding, also with reports forgotten.
    let state = g.encode_state();
    let back = Gateway::decode_state(GatewayConfig::default(), &state).unwrap();
    assert_eq!(back.encode_state(), state);
    assert_eq!(back.session(7), g.session(7));

    // A logon that asks for a forgotten report is told where the reports
    // begin; from there it works, with the numbers going on.
    g.on_disconnect(1);
    for last in [0, 11] {
        let (_, msgs, closed) = Hand::on(&mut g, 2, 7, last);
        assert_eq!((msgs, closed), refused(LogoutReason::ReportsForgotten, 13));
    }
    let (mut c, msgs, closed) = Hand::on(&mut g, 3, 7, 12);
    assert!(!closed);
    let ack = ServerMsg::LogonAck {
        next_expected: 14,
        next_seq: 14,
    };
    assert_eq!(msgs[0], ack);
    assert!(matches!(msgs[1..], [ServerMsg::App { seq: 13, .. }]));
    let (msgs, _) = c.send(&mut g, order(20, SIDE_BID, 99, 1));
    assert!(matches!(msgs[..], [ServerMsg::App { seq: 14, .. }]));
    // More reports than were ever sent is still a bad logon.
    g.on_disconnect(3);
    let (_, msgs, closed) = Hand::on(&mut g, 4, 7, 15);
    assert_eq!((msgs, closed), refused(LogoutReason::BadLogon, 0));
}

#[test]
fn a_client_that_never_confirms_is_stopped_and_loses_nothing() {
    let mut g = Gateway::new(small(), Exchange::new());
    let (mut c, ..) = Hand::on(&mut g, 1, 7, 0);
    for id in 1..=LIMIT as u64 {
        let (msgs, closed) = c.send(&mut g, order(id, SIDE_BID, 100, 1));
        assert!(!closed && msgs.len() == 1, "order {id}");
    }
    let before = g.encode_state();
    let next = order(21, SIDE_BID, 101, 1);
    assert_eq!(c.send(&mut g, next), refused(LogoutReason::Unconfirmed, 0));
    assert_eq!(g.encode_state(), before, "not applied");
    // It logs on again with everything there, and confirms.
    let (mut c, msgs, _) = Hand::on(&mut g, 2, 7, 0);
    assert_eq!(msgs.len(), 1 + LIMIT);
    let through = LIMIT as u64;
    assert_eq!(c.send(&mut g, Request::Confirm { through }).0.len(), 1);
    assert_eq!(c.send(&mut g, next).0.len(), 1);
    assert_eq!(g.exchange().book().best_bid(), Some(101));
}

/// Orders at rest go on filling when their owner is silent; at twice the
/// limit its oldest reports go, on a gateway that saw the requests arrive
/// and on one that reads them from the log alike.
#[test]
fn a_silent_owner_of_resting_orders_keeps_the_newest_reports() {
    let mut live = Gateway::new(small(), Exchange::new());
    live.record_applied();
    let (mut silent, ..) = Hand::on(&mut live, 1, 7, 0);
    silent.send(&mut live, order(1, SIDE_BID, 100, 1_000));
    let (mut other, ..) = Hand::on(&mut live, 2, 8, 0);
    let mut replayed = Gateway::new(small(), Exchange::new());
    for id in 1..=100u64 {
        other.send(&mut live, order(id, SIDE_ASK, 100, 1));
        let through = 3 * id;
        other.send(&mut live, Request::Confirm { through });
        for (client, seq, request) in live.take_applied() {
            replayed.apply_logged(client, seq, request).unwrap();
        }
        assert_eq!(live.encode_state(), replayed.encode_state(), "after {id}");
        assert!(live.journal(7).len() <= 2 * LIMIT);
    }
    // One acknowledgement and 100 fills: the last 40 are there.
    assert_eq!(live.session(7), Some((2, 101)));
    assert_eq!(live.forgotten(7), 61);
    let first = live.reports_after(7, 0).next().unwrap();
    assert!(
        matches!(first, (62, Report::Fill { leaves: 939, .. })),
        "{first:?}"
    );
    live.on_disconnect(1);
    let (_, msgs, closed) = Hand::on(&mut live, 3, 7, 50);
    assert_eq!((msgs, closed), refused(LogoutReason::ReportsForgotten, 62));
    let (_, msgs, _) = Hand::on(&mut live, 4, 7, 61);
    assert_eq!(msgs.len(), 41);
}

// ------------------------------------------------------------- order ids

fn answer(x: &mut Exchange, id: u64) -> Result<(), RejectReason> {
    match x.apply(1, order(id, SIDE_BID, 100, 1))[0].1 {
        Report::Ack { .. } => Ok(()),
        Report::Reject { reason, .. } => Err(reason),
        other => panic!("{other:?}"),
    }
}

#[test]
fn an_order_id_is_never_accepted_twice_within_a_window_or_below_it() {
    let kept = USED_IDS_KEPT as u64;
    let mut x = Exchange::new();
    // Even ids, so that unused ones lie between.
    for i in 1..=kept {
        assert_eq!(answer(&mut x, 2 * i), Ok(()));
    }
    assert_eq!(answer(&mut x, 2), Err(RejectReason::DuplicateClientOrderId));
    assert_eq!(answer(&mut x, 1), Ok(()), "older than all, and it was free");
    // That pushed 1 itself out: it stays refused, and nothing else.
    assert_eq!(answer(&mut x, 1), Err(RejectReason::OrderIdTooOld));
    assert_eq!(answer(&mut x, 0), Err(RejectReason::OrderIdTooOld));
    assert_eq!(answer(&mut x, 2), Err(RejectReason::DuplicateClientOrderId));
    // The largest number there is does not overflow anything.
    assert_eq!(answer(&mut x, u64::MAX), Ok(()));
    assert_eq!(
        answer(&mut x, u64::MAX),
        Err(RejectReason::DuplicateClientOrderId)
    );
    assert_eq!(answer(&mut x, 2), Err(RejectReason::OrderIdTooOld));
    assert_eq!(
        answer(&mut x, 3),
        Ok(()),
        "never used, above the window's end"
    );
    // An order whose id is out of the window can still be cancelled.
    let gone = x.apply(1, Request::Cancel { cl_ord_id: 2 });
    assert!(matches!(
        gone[..],
        [(1, Report::CancelAck { cl_ord_id: 2, .. })]
    ));
    // Other clients have their own ids.
    let theirs = x.apply(2, order(1, SIDE_BID, 100, 1));
    assert!(matches!(theirs[..], [(2, Report::Ack { .. })]));
}

/// Damaged lists of used ids, with everything around them intact.
#[test]
fn a_state_with_wrong_used_ids_is_refused() {
    let mut g = Gateway::new(GatewayConfig::default(), Exchange::new());
    let n = USED_IDS_KEPT as u64 + 5;
    for i in 1..=n {
        g.apply_logged(1, i, order(i, SIDE_BID, 100, 1)).unwrap();
    }
    let state = g.encode_state();
    let decode = |s: &[u8]| Gateway::decode_state(GatewayConfig::default(), s).map(drop);
    assert_eq!(decode(&state), Ok(()));
    // Counters, the resting orders, the number of clients, the client.
    let lowest = 32 + 45 * n as usize + 8 + 4;
    assert_eq!(state[lowest..lowest + 8], 6u64.to_le_bytes());
    let with = |at: usize, v: u64| {
        let mut s = state.clone();
        s[at..at + 8].copy_from_slice(&v.to_le_bytes());
        decode(&s)
    };
    let order = Err("used ids not in ascending order");
    let number = Err("wrong number of used ids");
    assert_eq!(with(lowest, 7), order, "a kept id below the lowest");
    assert_eq!(with(lowest + 16, 7), order, "an id twice");
    assert_eq!(with(lowest + 8, USED_IDS_KEPT as u64 - 1), number);
    assert_eq!(with(lowest + 8, 0), number);
    assert_eq!(with(lowest + 8, USED_IDS_KEPT as u64 + 1), number);
    assert_eq!(
        with(lowest + 8, 1 << 60),
        Err("count larger than the state")
    );
    // The order with id 1 rests, and nothing says that its id is used.
    let unused = Err("resting order with an unused client order id");
    assert_eq!(with(lowest, 0), unused);
    let mut few = Gateway::new(GatewayConfig::default(), Exchange::new());
    few.apply_logged(1, 1, super_order(5)).unwrap();
    let mut s = few.encode_state();
    let id = 32 + 45 + 8 + 4 + 8 + 8;
    assert_eq!(s[id], 5);
    s[id] = 6;
    assert_eq!(decode(&s), unused);
}

/// Two lists for one client: only the last would count.
#[test]
fn a_state_that_names_a_client_twice_is_refused() {
    let mut g = Gateway::new(GatewayConfig::default(), Exchange::new());
    g.apply_logged(1, 1, super_order(5)).unwrap();
    g.apply_logged(2, 1, super_order(5)).unwrap();
    let mut s = g.encode_state();
    // Counters, two orders, the number of clients, client 1 with one id.
    let second = 32 + 45 * 2 + 8 + (4 + 8 + 8 + 8);
    assert_eq!(s[second..second + 4], 2u32.to_le_bytes());
    s[second] = 1;
    assert_eq!(
        Gateway::decode_state(GatewayConfig::default(), &s).map(drop),
        Err("clients of used ids not in ascending order")
    );
}

fn super_order(id: u64) -> Request {
    order(id, SIDE_BID, 100, 1)
}

// ------------------------------------------------- the log of one gateway

/// Keeps the files as they were after every change.
#[derive(Default)]
struct Steps {
    now: MemStorage,
    images: Vec<(String, MemStorage)>,
}

impl Steps {
    fn did(&mut self, what: String) {
        self.images.push((what, self.now.clone()));
    }
}

impl Storage for Steps {
    fn list(&self) -> io::Result<Vec<String>> {
        self.now.list()
    }
    fn read(&self, name: &str) -> io::Result<Vec<u8>> {
        self.now.read(name)
    }
    fn append(&mut self, name: &str, bytes: &[u8]) -> io::Result<()> {
        self.now.append(name, bytes)?;
        self.did(format!("append {name}"));
        Ok(())
    }
    fn sync(&mut self, name: &str) -> io::Result<()> {
        self.now.sync(name)?;
        self.did(format!("sync {name}"));
        Ok(())
    }
    fn truncate(&mut self, name: &str, len: u64) -> io::Result<()> {
        self.now.truncate(name, len)?;
        self.did(format!("truncate {name}"));
        Ok(())
    }
    fn write_atomic(&mut self, name: &str, bytes: &[u8]) -> io::Result<()> {
        self.now.write_atomic(name, bytes)?;
        self.did(format!("write {name}"));
        Ok(())
    }
    fn remove(&mut self, name: &str) -> io::Result<()> {
        self.now.remove(name)?;
        self.did(format!("remove {name}"));
        Ok(())
    }
}

/// Three clients trade and confirm; requests by number.
fn trading(n: u64) -> Vec<(u32, u64, Request)> {
    let mut seq = [0u64; 3];
    let mut out = Vec::new();
    for i in 0..n {
        let c = (i * 7 % 3) as usize;
        seq[c] += 1;
        let request = match i % 10 {
            9 => Request::Confirm { through: i / 3 },
            8 => Request::Cancel { cl_ord_id: i / 2 },
            k => order(i, (k % 2) as u8, 98 + (i * 5 % 7) as i64, 1 + i % 4),
        };
        out.push((c as u32, seq[c], request));
    }
    out
}

/// A crash at any change of the files, with anything or nothing of what was
/// not synced, recovers to the state after some whole number of records, and
/// with a sync on every batch to every record whose outputs were sent. The
/// same when the newest snapshot is damaged as well.
#[test]
fn a_crash_at_any_step_of_snapshots_and_removal_loses_nothing() {
    let msgs = trading(600);
    let mut states = vec![Gateway::new(small(), Exchange::new()).encode_state()];
    let mut reference = Gateway::new(small(), Exchange::new());
    for &(c, s, q) in &msgs {
        reference.apply_logged(c, s, q).unwrap();
        states.push(reference.encode_state());
    }
    let cfg = DurableConfig {
        policy: SyncPolicy::Always,
        segment_bytes: 1_024,
        snapshot_every: 60,
    };
    let (mut gw, mut d, _) = recover(Steps::default(), cfg, small()).unwrap();
    gw.record_applied();
    let mut sent = Vec::new();
    for batch in msgs.chunks(7) {
        for &(c, s, q) in batch {
            gw.apply_logged(c, s, q).unwrap();
        }
        let had = d.wal().next_seq() - 1;
        d.log_applied(&mut gw).unwrap();
        let steps = d.wal().storage().images.len();
        sent.resize(steps, had);
    }
    let files = d.into_storage();
    let count = |s: &MemStorage, p: &str| {
        let names = s.list().unwrap();
        names.iter().filter(|n| n.starts_with(p)).count()
    };
    let removed = |p: &str| {
        files
            .images
            .iter()
            .filter(|(w, _)| w.starts_with(p))
            .count()
    };
    assert!(removed("remove wal-") > 20 && removed("remove snap-") > 5);
    assert_eq!(count(&files.now, "snap-"), 2);
    let mut fell_back = 0;
    for ((what, files), &sent) in files.images.iter().zip(&sent) {
        for keep in [0, 1, usize::MAX] {
            let image = files.crash(|_, unsynced| unsynced.min(keep));
            let (back, _, r) = recover(image.clone(), cfg, small())
                .unwrap_or_else(|e| panic!("after {what}, {keep} kept: {e}"));
            assert_eq!(back.encode_state(), states[r.last_seq as usize], "{what}");
            assert!(r.last_seq >= sent, "{what}: {} of {sent}", r.last_seq);
            // The newest snapshot damaged: the other one and the log, or
            // with no other one the whole log.
            let Some(newest) = r.snapshot else {
                continue;
            };
            let mut damaged = image;
            let name = sentinel_gateway::snapshot::snapshot_name(newest);
            let mut bytes = damaged.read(&name).unwrap();
            let at = bytes.len() / 2;
            bytes[at] ^= 1;
            damaged.put(&name, bytes);
            let (back, _, older) = recover(damaged, cfg, small())
                .unwrap_or_else(|e| panic!("after {what}, newest damaged: {e}"));
            assert_eq!(older.last_seq, r.last_seq);
            assert!(older.snapshot < r.snapshot);
            assert_eq!(back.encode_state(), states[r.last_seq as usize]);
            fell_back += 1;
        }
    }
    assert!(fell_back > 500, "{fell_back}");
}

// -------------------------------------------------------------- replicas

/// A replica that comes back after the log it needs was removed is rebuilt
/// from another one; with no other there is an error and no partial log.
#[test]
fn a_replica_behind_the_log_is_rebuilt_from_another() {
    let msgs = trading(2_000);
    for others in [0u32, 2] {
        let cfg = DurableConfig {
            policy: SyncPolicy::Never,
            segment_bytes: 2_048,
            snapshot_every: 200,
        };
        let (gw, d, _) = recover(MemStorage::new(), cfg, small()).unwrap();
        let link =
            || -> Box<dyn ReplicaLink> { Box::new(InlineLink::new(Replica::new(small(), 100))) };
        let links = (1..=1 + others).map(|id| (id, link())).collect();
        let mut c = Cluster::new(Sequencer::new(gw, d), links);
        for (i, batch) in msgs.chunks(10).enumerate() {
            c.submit(batch).unwrap();
            c.pump();
            if i == 20 {
                c.crash(1);
            }
            if i == 150 {
                assert!(c.sequencer.log_from(1).is_err());
                c.restart(1, link(), Rejoin::Replay);
            }
        }
        while c.pump() > 0 {}
        let want = state_hash(c.sequencer.gateway());
        let rebuilt = c
            .events
            .iter()
            .any(|e| matches!(e, Event::Rebuilt { replica: 1, .. }));
        let nobody = c
            .events
            .iter()
            .any(|e| matches!(e, Event::NoSource { replica: 1 }));
        assert_eq!(
            (rebuilt, nobody),
            (others > 0, others == 0),
            "{:?}",
            c.events
        );
        assert_eq!(c.monitor.agreed(2_000), (others > 0).then_some(want));
    }
}

// ------------------------------------------------------------------- TCP

/// A client over TCP confirms what its caller has taken without being asked,
/// forgets its applied requests, and goes on after a reconnect and after
/// the server was started again.
#[test]
fn a_client_confirms_by_itself() {
    let dir = std::env::temp_dir().join(format!("sentinel-bounded-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let config = || {
        let mut cfg = ServerConfig {
            bind: "127.0.0.1:0".parse().unwrap(),
            gateway: GatewayConfig {
                max_unconfirmed: 300,
                ..GatewayConfig::default()
            },
            ..ServerConfig::default()
        };
        cfg.durability = Some(Durability {
            dir: dir.clone(),
            cfg: DurableConfig {
                policy: SyncPolicy::Never,
                segment_bytes: 16_384,
                snapshot_every: 500,
            },
        });
        cfg
    };
    let wait = |c: &mut Client, id: u64| {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            assert!(Instant::now() < deadline, "no answer to {id}");
            match c.recv(Duration::from_millis(100)).unwrap() {
                Some(ServerMsg::App { report, .. }) => match report {
                    Report::Ack { cl_ord_id, .. } if cl_ord_id == id => return,
                    Report::Ack { .. } | Report::CancelAck { .. } => {}
                    other => panic!("{other:?}"),
                },
                None => {}
                other => panic!("{other:?}"),
            }
        }
    };
    let mut server = start(config()).unwrap();
    let mut c = Client::connect(server.local_addr(), 5, 1_000).unwrap();
    c.confirm_every(100);
    for id in 1..=2_000u64 {
        c.send(order(id, SIDE_BID, 100, 1)).unwrap();
        wait(&mut c, id);
        c.send(Request::Cancel { cl_ord_id: id }).unwrap();
        assert!(c.unapplied() < 220, "{} kept", c.unapplied());
        if id % 700 == 0 {
            c.reconnect().unwrap();
        }
        if id == 1_000 {
            server.shutdown().unwrap();
            server = start(config()).unwrap();
            c.reconnect_to(server.local_addr()).unwrap();
        }
    }
    // One that must store its reports first says so itself; if it does not,
    // it is stopped at the limit, and goes on once it has.
    c.confirm().unwrap();
    c.confirm_every(0);
    let mut stopped = false;
    for id in 3_000..3_400u64 {
        if c.send(order(id, SIDE_BID, 100, 1)).is_err() {
            stopped = true;
            break;
        }
        match c.recv(Duration::from_secs(5)) {
            Ok(Some(ServerMsg::Logout { reason, .. })) => {
                assert_eq!(reason, LogoutReason::Unconfirmed);
                stopped = true;
                break;
            }
            Ok(Some(_)) => {}
            other => panic!("{other:?}"),
        }
    }
    assert!(stopped);
    // The refused request goes out again, behind the confirmation: ahead of
    // it, it would be refused again.
    let gone = c.last_received();
    c.confirm_when_reconnected();
    c.reconnect().unwrap();
    c.send(order(4_000, SIDE_BID, 100, 1)).unwrap();
    wait(&mut c, 4_000);
    assert!(c.last_received() > gone);

    // Everything returned is confirmed, no report less.
    let returned = c.last_received();
    c.confirm().unwrap();
    while c.unapplied() > 0 {
        c.recv(Duration::from_millis(100)).unwrap();
    }
    // Another process under the same id that knows nothing is told where
    // the reports kept begin.
    c.disconnect();
    let mut other = std::net::TcpStream::connect(server.local_addr()).unwrap();
    other.write_all(&logon(5, MAX_COUNTER, 0)).unwrap();
    let mut told = vec![0; 16];
    other.read_exact(&mut told).unwrap();
    let told = ServerMsg::decode(content(&told)).unwrap();
    let (want, _) = refused(LogoutReason::ReportsForgotten, returned + 1);
    assert_eq!([told], want[..]);
    let x = server.shutdown().unwrap();
    assert!(x.book().best_bid().is_some());
    let segments = std::fs::read_dir(&dir).unwrap().filter(|e| {
        let name = e.as_ref().unwrap().file_name();
        name.to_str().unwrap().starts_with("wal-")
    });
    let n = segments.count();
    assert!(n <= 8, "{n} segments left");
    std::fs::remove_dir_all(&dir).unwrap();
}
