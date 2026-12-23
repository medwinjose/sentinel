//! The worker's and the driver's decisions, the session, the store and the
//! descriptions, each alone; and a short fault campaign.

#![allow(clippy::unwrap_used, clippy::panic)]

use std::fs;
use std::io::Write;
use std::net::{SocketAddr, TcpListener};
use std::time::Duration;

use proptest::prelude::*;
use sentinel_gateway::follow::Event;
use sentinel_gateway::protocol::{ClientMessage, LogoutReason, ServerMessage};
use sentinel_jobs::driver::{Driver, NewJob, Outcome};
use sentinel_jobs::sim::{run, SimConfig};
use sentinel_jobs::spec::Spec;
use sentinel_jobs::store::{from_hex, hex, Store};
use sentinel_jobs::table::{GivenUp, JobReport, JobRequest, Needs};
use sentinel_jobs::worker::{Work, Worker};
use sentinel_jobs::{Link, Session};

const OFFER: Needs = Needs {
    cpus: 4,
    gpus: 0,
    memory_mb: 100,
};

fn assigned(lease: u64) -> JobReport {
    JobReport::Assigned {
        lease,
        spec: [1; 32],
        needs: OFFER,
        resume: 3,
    }
}

fn started(table: u64, lease: u64) -> Vec<Work> {
    vec![Work::Start {
        table,
        lease,
        spec: [1; 32],
        needs: OFFER,
        resume: 3,
    }]
}

#[test]
fn a_worker_ignores_what_was_meant_for_an_earlier_start() {
    let mut w = Worker::new(OFFER, 50, 100);
    let register = |nonce| {
        Work::Send(JobRequest::Register {
            offer: OFFER,
            nonce,
        })
    };
    assert_eq!(w.start(0), register(50));
    // Replayed from before its start.
    let old = JobReport::Registered { nonce: 7, table: 9 };
    assert_eq!(w.on_report(old, 0), []);
    assert_eq!(w.on_report(assigned(1), 0), []);
    assert_eq!(w.on_report(JobReport::Expired, 0), []);
    assert_eq!(w.on_tick(1_000), None, "not registered, nothing to renew");
    let mine = JobReport::Registered {
        nonce: 50,
        table: 9,
    };
    assert_eq!(w.on_report(mine, 10), []);
    assert_eq!(w.on_report(assigned(4), 10), started(9, 4));
    assert_eq!(w.on_report(assigned(5), 10), started(9, 5));
    assert_eq!(w.on_tick(99), None);
    assert_eq!(w.on_tick(100), Some(Work::Send(JobRequest::Renew)));
    assert_eq!(w.on_tick(199), None);
    // A result counts as a sign of life.
    let result = [2; 32];
    assert_eq!(
        w.on_finished(4, Some(result), 150),
        Some(Work::Send(JobRequest::Done { lease: 4, result }))
    );
    assert_eq!(w.on_finished(4, None, 150), None);
    assert_eq!(w.on_tick(249), None);
    assert_eq!(w.on_report(JobReport::Dropped { lease: 4 }, 0), []);
    // Expired: everything stops and it starts over under a new nonce.
    assert_eq!(
        w.on_report(JobReport::Expired, 300),
        [Work::Stop(5), register(51)]
    );
    assert_eq!(w.on_finished(5, None, 301), None);
    assert_eq!(w.on_report(assigned(6), 302), []);
    let mine = JobReport::Registered {
        nonce: 51,
        table: 9,
    };
    w.on_report(mine, 303);
    assert_eq!(w.on_report(assigned(7), 304), started(9, 7));
    assert_eq!(
        w.on_report(JobReport::Dropped { lease: 7 }, 305),
        [Work::Stop(7)]
    );
    w.on_report(assigned(8), 306);
    assert_eq!(
        w.on_report(JobReport::Excluded, 307),
        [Work::Stop(8), Work::Quit]
    );
    assert_eq!(w.running(), 0);
}

fn status(open: u64, waiting: u64, workers: u32, swept: bool) -> JobReport {
    JobReport::Status {
        open,
        waiting,
        workers,
        expired: 0,
        swept,
    }
}

#[test]
fn a_driver_is_finished_only_when_the_table_says_so() {
    let job = NewJob {
        spec: [1; 32],
        needs: OFFER,
        copies: 1,
        tries: 3,
    };
    let mut d = Driver::new(vec![job; 100], 1_000, 0);
    let first = d.on_tick(0);
    assert_eq!(first.len(), 64, "no more than the window");
    assert!(d.on_tick(1).is_empty());
    for j in 1..=64 {
        d.on_report(JobReport::Submitted { job: j }, 1);
    }
    assert_eq!(d.on_tick(2).len(), 36);
    let accepted = |job| JobReport::Accepted {
        job,
        result: [3; 32],
        worker: 1,
    };
    for j in 1..=99 {
        d.on_report(accepted(j), 5);
    }
    assert!(d.on_tick(999).is_empty());
    assert_eq!(d.on_tick(1_000), [JobRequest::Sweep]);
    assert!(d.on_tick(5_000).is_empty(), "one sweep at a time");
    d.on_report(status(1, 1, 0, true), 5_000);
    assert_eq!(d.seen().stuck, 1);
    let why = GivenUp::NoTriesLeft;
    d.on_report(JobReport::GivenUp { job: 100, why }, 5_001);
    assert!(!d.finished());
    assert_eq!(d.on_tick(5_002), [JobRequest::Query]);
    assert!(d.on_tick(5_003).is_empty());
    // Taken back in the same step as the last result.
    d.on_report(JobReport::Reopened { job: 7 }, 5_004);
    d.on_report(status(1, 0, 2, false), 5_005);
    assert!(!d.finished() && !d.outcomes().contains_key(&7));
    assert!(d.on_tick(5_999).is_empty());
    assert_eq!(d.on_tick(6_000), [JobRequest::Sweep], "a query is no sweep");
    d.on_report(accepted(7), 6_001);
    assert_eq!(d.on_tick(6_002), [JobRequest::Query]);
    // The sweep was applied before the result, the query after it.
    d.on_report(status(0, 0, 2, false), 6_003);
    assert!(d.finished());
    assert_eq!(d.outcomes()[&100], Outcome::GivenUp(why));
    assert_eq!(d.seen().reopened, 1);
}

#[test]
fn an_old_all_clear_does_not_finish_a_driver() {
    let job = NewJob {
        spec: [1; 32],
        needs: OFFER,
        copies: 1,
        tries: 3,
    };
    let mut d = Driver::new(vec![job], 1_000, 0);
    d.on_tick(0);
    // Counted before the job was in the table.
    d.on_report(status(0, 0, 1, true), 1);
    d.on_report(JobReport::Submitted { job: 1 }, 2);
    let result = [3; 32];
    d.on_report(
        JobReport::Accepted {
            job: 1,
            result,
            worker: 1,
        },
        3,
    );
    assert!(!d.finished());
    assert_eq!(d.on_tick(4), [JobRequest::Query]);
}

#[test]
fn a_client_goes_straight_to_the_leader_a_node_names() {
    let nodes: Vec<TcpListener> = (0..3)
        .map(|_| TcpListener::bind("127.0.0.1:0").unwrap())
        .collect();
    let addrs: Vec<SocketAddr> = nodes.iter().map(|n| n.local_addr().unwrap()).collect();
    for n in &nodes {
        n.set_nonblocking(true).unwrap();
    }
    let mut link = Link::new(5, 1_000, addrs.clone());
    let wait = Duration::from_millis(1);
    let mut reached = |i: usize| {
        for _ in 0..5_000 {
            link.poll(wait);
            if let Ok((s, _)) = nodes[i].accept() {
                return s;
            }
        }
        panic!("no connection to node {i}");
    };
    let mut first = reached(0);
    let reason = LogoutReason::NotLeader;
    let leader_port = addrs[2].port();
    first
        .write_all(
            &FromServer::Logout {
                reason,
                leader_port,
                first_report: 0,
            }
            .encode(),
        )
        .unwrap();
    let _leader = reached(2);
    assert!(nodes[1].accept().is_err(), "node 1 was asked as well");
}

type FromClient = ClientMessage<JobRequest>;
type FromServer = ServerMessage<JobReport>;

fn read(mut bytes: &[u8]) -> Vec<FromClient> {
    let mut out = Vec::new();
    while !bytes.is_empty() {
        let n = 2 + usize::from(u16::from_le_bytes([bytes[0], bytes[1]]));
        out.push(FromClient::decode(&bytes[2..n]).unwrap());
        bytes = &bytes[n..];
    }
    out
}

fn app(seq: u64) -> FromClient {
    FromClient::App {
        seq,
        request: JobRequest::Renew,
    }
}

#[test]
fn a_session_learns_its_numbers_and_resends_what_was_not_applied() {
    let mut s = Session::new(5, 1_000);
    assert_eq!(s.send(JobRequest::Sweep, 0), [], "kept until the logon");
    let FromClient::Logon {
        client_id: 5,
        next_seq,
        last_received: 0,
        heartbeat_ms: 1_000,
    } = read(&s.open(0))[0]
    else {
        panic!("no logon")
    };
    assert!(next_seq > 1 << 60, "any number the server may expect");
    let ack = |next_expected| {
        let next_seq = 1;
        FromServer::LogonAck {
            next_expected,
            next_seq,
        }
        .encode()
    };
    let (events, out) = s.on_data(&ack(8), 1);
    assert_eq!(events, [Event::Up]);
    let request = JobRequest::Sweep;
    assert_eq!(read(&out), [FromClient::App { seq: 8, request }]);
    assert_eq!(read(&s.send(JobRequest::Renew, 2)), [app(9)]);
    // Reports it has already are dropped.
    let report = JobReport::Expired;
    let tell = |seq| FromServer::App { seq, report }.encode();
    let two = [tell(1), tell(1), tell(2)].concat();
    assert_eq!(s.on_data(&two[..20], 3).0.len(), 1);
    assert_eq!(s.on_data(&two[20..], 3).0.len(), 1);
    assert_eq!(s.on_data(&tell(4), 3).0, [], "report 3 is missing");
    // The leader changes; the new one has applied request 8 only.
    let gone = FromServer::Logout {
        reason: LogoutReason::NotLeader,
        leader_port: 7_202,
        first_report: 0,
    };
    assert_eq!(s.on_data(&gone.encode(), 4).0, [Event::Down(Some(7_202))]);
    assert_eq!(s.send(JobRequest::Renew, 5), []);
    let logon = read(&s.open(6))[0];
    assert!(
        matches!(
            logon,
            FromClient::Logon {
                next_seq: 11,
                last_received: 2,
                ..
            }
        ),
        "{logon:?}"
    );
    assert_eq!(read(&s.on_data(&ack(9), 7).1), [app(9), app(10)]);
    // Heartbeats, and a server that went silent.
    assert_eq!(s.on_tick(506), Some(Vec::new()));
    assert_eq!(read(&s.on_tick(507).unwrap()), [FromClient::Heartbeat]);
    assert!(s.on_tick(2_007).is_some());
    assert_eq!(s.on_tick(2_008), None);
    assert!(!s.up());
}

/// The exchange's client that follows the leader: it confirms what earlier
/// calls returned, and when the server stops it for confirming too little,
/// the confirmation goes ahead of the refused request, which would be
/// refused again before it.
#[test]
fn a_session_confirms_ahead_of_what_was_refused() {
    use sentinel_gateway::protocol::{ClientMsg, Report, Request, ServerMsg};
    let read = |bytes: &[u8]| -> Vec<ClientMsg> {
        let mut fb = sentinel_gateway::protocol::FrameBuffer::default();
        fb.push(bytes);
        std::iter::from_fn(|| fb.next_frame().unwrap())
            .map(|f| ClientMsg::decode(&f).unwrap())
            .collect()
    };
    let app = |seq, request| ClientMsg::App { seq, request };
    let ack = |seq| ServerMsg::App {
        seq,
        report: Report::Ack {
            cl_ord_id: seq,
            order_id: seq,
        },
    };
    let welcome = |next_expected, next_seq| ServerMsg::LogonAck {
        next_expected,
        next_seq,
    };
    let cancel = |cl_ord_id| Request::Cancel { cl_ord_id };
    let mut s = sentinel_gateway::follow::Session::<Request, Report>::new(5, 1_000);
    s.confirm_every = 3;
    s.open(0);
    s.on_data(&welcome(1, 1).encode(), 0);
    for i in 1..=5 {
        s.send(cancel(i), 0);
    }
    let three: Vec<u8> = (1..=3).flat_map(|n| ack(n).encode()).collect();
    let (_, out) = s.on_data(&three, 1);
    assert_eq!(read(&out), [], "they are returned only now");
    let (_, out) = s.on_data(&ServerMsg::Heartbeat.encode(), 2);
    let confirm = |through| Request::Confirm { through };
    assert_eq!(read(&out), [app(6, confirm(3))]);
    // Requests 1 to 3 were applied; 4 is refused, and 5 and 6 after it.
    let stop = ServerMsg::Logout {
        reason: LogoutReason::Unconfirmed,
        leader_port: 0,
        first_report: 0,
    };
    s.on_data(&stop.encode(), 3);
    s.closed();
    s.open(4);
    let (_, out) = s.on_data(&welcome(4, 4).encode(), 5);
    let want = [
        app(4, confirm(3)),
        app(5, cancel(4)),
        app(6, cancel(5)),
        app(7, confirm(3)),
    ];
    assert_eq!(read(&out), want);
    assert_eq!(read(&s.send(cancel(9), 6)), [app(8, cancel(9))]);
    // The answer says that everything up to request 4 is applied: after a
    // lost connection only the rest goes out again.
    let confirmed = ServerMsg::App {
        seq: 4,
        report: Report::Confirmed {
            through: 3,
            request: 4,
        },
    };
    let (events, _) = s.on_data(&confirmed.encode(), 7);
    assert!(events.is_empty(), "{events:?}");
    s.closed();
    s.open(8);
    let (_, out) = s.on_data(&welcome(1, 5).encode(), 9);
    assert_eq!(read(&out)[0], app(5, cancel(4)));
    // A server that has forgotten more than this client has seen says so.
    let gone = ServerMsg::Logout {
        reason: LogoutReason::ReportsForgotten,
        leader_port: 0,
        first_report: 11,
    };
    s.on_data(&gone.encode(), 10);
    assert_eq!(s.missed, 6);
    let hello = read(&s.open(11));
    assert!(matches!(
        hello[..],
        [ClientMsg::Logon {
            last_received: 10,
            ..
        }]
    ));
}

#[test]
fn the_store_gives_back_what_it_was_given_and_nothing_else() {
    let dir = std::env::temp_dir().join(format!("sentinel-store-{}", std::process::id()));
    let s = Store::open(&dir).unwrap();
    let h = s.put(b"one").unwrap();
    assert_eq!(s.put(b"one").unwrap(), h);
    assert_eq!(s.get(&h).unwrap(), b"one");
    assert_eq!(from_hex(&hex(&h)), Some(h));
    assert_eq!(from_hex(&hex(&h)[1..]), None);
    fs::write(s.path(&h), b"two").unwrap();
    assert!(s.get(&h).is_err(), "damaged");
    s.put(b"one").unwrap();
    assert_eq!(s.get(&h).unwrap(), b"one", "mended");
    // A lease goes on from the checkpoint of another of the same table.
    let a = s.start_lease(1, 1, 0).unwrap();
    fs::write(a.join("checkpoint/x"), "kept").unwrap();
    fs::create_dir(a.join("checkpoint/in")).unwrap();
    fs::write(a.join("checkpoint/in/y"), "too").unwrap();
    fs::write(a.join("stdout"), "not kept").unwrap();
    let b = s.start_lease(1, 2, 1).unwrap();
    assert_eq!(fs::read_to_string(b.join("checkpoint/x")).unwrap(), "kept");
    assert_eq!(
        fs::read_to_string(b.join("checkpoint/in/y")).unwrap(),
        "too"
    );
    assert!(!b.join("stdout").exists());
    let c = s.start_lease(2, 3, 1).unwrap();
    assert_eq!(fs::read_dir(c.join("checkpoint")).unwrap().count(), 0);
    assert!(s.start_lease(1, 2, 1).is_err(), "a lease starts once");
    s.end_lease(1, 2).unwrap();
    assert!(!b.exists() && a.exists());
    fs::remove_dir_all(&dir).unwrap();
}

proptest! {
    #[test]
    fn descriptions_survive_their_encoding(
        program in "[a-z\\\\\n]{1,8}",
        args in prop::collection::vec("[ -~\n\\\\é]{0,12}", 0..5),
        env in prop::collection::vec(("[A-Z]{1,5}", "[ -~\n]{0,8}"), 0..3),
    ) {
        let s = Spec { program, args, env };
        prop_assert_eq!(Spec::decode(s.encode().as_bytes()), Ok(s));
    }
}

#[test]
fn bad_descriptions_are_errors() {
    for bad in [
        "",
        "arg x\n",
        "run a\nrun b\n",
        "run a\nenv x\n",
        "run a\\q\n",
        "run",
        "run a\nfly b\n",
    ] {
        assert!(Spec::decode(bad.as_bytes()).is_err(), "{bad:?}");
    }
    assert!(Spec::decode(&[0xFF]).is_err());
}

#[test]
fn short_fault_campaigns_keep_every_rule_and_repeat_exactly() {
    for seed in 1..=4 {
        let mut cfg = SimConfig::new(seed, if seed % 2 == 0 { 3 } else { 5 });
        cfg.liars = u32::from(seed > 2);
        let r = run(cfg);
        assert_eq!(r.violations, Vec::<String>::new(), "seed {seed}");
        assert_eq!(run(cfg), r);
        assert!(r.faults.leader_crashes + r.faults.partitions > 0);
    }
}

#[test]
fn without_repeats_a_liar_is_believed() {
    let mut cfg = SimConfig::new(9, 3);
    cfg.faults = false;
    cfg.liars = 1;
    cfg.repeated = 0.0;
    let r = run(cfg);
    assert!(r.wrong > 0 && r.liars_excluded == 0);
    cfg.repeated = 0.3;
    let r = run(cfg);
    assert_eq!((r.wrong, r.liars_compared, r.liars_excluded), (0, 1, 1));
}
