//! The replicated sequencer: unit checks of the node's rules on hand-made
//! messages, and seeded simulations of whole clusters with faults
//! (`consensus_sim`). The full campaigns run with the `consensus_campaign`
//! binary in a release build.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::{BTreeMap, VecDeque};

use sentinel_gateway::consensus::{Action, Msg, Node, NodeConfig, Role};
use sentinel_gateway::consensus_sim::{run, SimConfig, SimReport};
use sentinel_gateway::gateway::{ConnId, GatewayConfig, Output};
use sentinel_gateway::protocol::{
    content, ClientMsg, FrameBuffer, LogoutReason, Request, ServerMsg, SIDE_BID,
};
use sentinel_gateway::snapshot::state_hash;
use sentinel_gateway::storage::MemStorage;
use sentinel_gateway::wal::{Record, SyncPolicy};

// ---------------------------------------------------------------------------
// A cluster driven by hand: messages are queued and delivered on request.

struct Net {
    nodes: BTreeMap<u32, Node<MemStorage>>,
    queue: VecDeque<(u32, u32, Msg)>,
    /// Client outputs released, by node: (index, output).
    released: Vec<(u32, u64, Output)>,
    now: u64,
}

fn config(id: u32, n: u32) -> NodeConfig {
    let mut c = NodeConfig::new(id, (1..=n).collect());
    c.order_ports = (1..=n).map(|i| (i, 7000 + i as u16)).collect();
    c.seed = 11;
    c.snapshot_every = 0;
    c
}

fn node(id: u32, n: u32) -> Node<MemStorage> {
    Node::recover(
        config(id, n),
        GatewayConfig::default(),
        MemStorage::new(),
        0,
    )
    .unwrap()
}

impl Net {
    fn new(n: u32) -> Self {
        Self {
            nodes: (1..=n).map(|i| (i, node(i, n))).collect(),
            queue: VecDeque::new(),
            released: Vec::new(),
            now: 0,
        }
    }

    fn take(&mut self, from: u32, actions: Vec<Action>) {
        for a in actions {
            match a {
                Action::Send(to, m) => self.queue.push_back((from, to, m)),
                Action::Client { index, output } => self.released.push((from, index, output)),
            }
        }
    }

    /// Makes `id` start an election now.
    fn timeout(&mut self, id: u32) {
        self.now += 1_000;
        let a = self.nodes.get_mut(&id).unwrap().on_tick(self.now);
        self.take(id, a);
    }

    /// Delivers queued messages for which `keep(from, to, msg)` holds and
    /// drops the others, until the queue is empty.
    fn pump(&mut self, keep: impl Fn(u32, u32, &Msg) -> bool) {
        while let Some((from, to, m)) = self.queue.pop_front() {
            if !keep(from, to, &m) {
                continue;
            }
            let a = self
                .nodes
                .get_mut(&to)
                .unwrap()
                .on_message(from, m, self.now);
            self.take(to, a);
        }
    }

    /// Elects `id` with every message to or from `cut` dropped.
    fn elect_without(&mut self, id: u32, cut: u32) {
        self.timeout(id);
        self.pump(|from, to, _| from != cut && to != cut);
        assert_eq!(self.nodes[&id].role(), Role::Leader);
    }

    fn elect(&mut self, id: u32) {
        self.timeout(id);
        self.pump(|_, _, _| true);
        assert_eq!(self.nodes[&id].role(), Role::Leader);
    }

    fn data(&mut self, id: u32, conn: ConnId, msg: &ClientMsg) {
        let a = self
            .nodes
            .get_mut(&id)
            .unwrap()
            .on_data(conn, &msg.encode(), self.now);
        self.take(id, a);
    }

    /// Connects client 1 to `id` and logs it on.
    fn logon(&mut self, id: u32, conn: ConnId) {
        self.nodes.get_mut(&id).unwrap().on_connect(conn, self.now);
        let logon = ClientMsg::Logon {
            client_id: 1,
            next_seq: 1,
            last_received: 0,
            heartbeat_ms: 1_000,
        };
        self.data(id, conn, &logon);
    }

    /// Server messages released so far by `id`.
    fn messages(&self, id: u32) -> Vec<ServerMsg> {
        let mut out = Vec::new();
        for (from, _, o) in &self.released {
            if let (true, Output::Send(_, b)) = (*from == id, o) {
                let mut fb = FrameBuffer::default();
                fb.push(b);
                while let Ok(Some(f)) = fb.next_frame() {
                    out.push(ServerMsg::decode(&f).unwrap());
                }
            }
        }
        out
    }
}

fn order(cl_ord_id: u64) -> Request {
    Request::NewOrder {
        cl_ord_id,
        side: SIDE_BID,
        price: 100,
        quantity: 1,
    }
}

fn reports(msgs: &[ServerMsg]) -> usize {
    msgs.iter()
        .filter(|m| matches!(m, ServerMsg::App { .. }))
        .count()
}

#[test]
fn a_node_grants_one_vote_per_term_and_keeps_it_across_a_restart() {
    let mut n = node(1, 3);
    let vote = |last_index| Msg::Vote {
        term: 2,
        last_index,
        last_term: 0,
    };
    let granted = |a: Vec<Action>| {
        a.iter()
            .any(|x| matches!(x, Action::Send(_, Msg::VoteReply { granted: true, .. })))
    };
    assert!(granted(n.on_message(2, vote(0), 0)));
    assert!(
        granted(n.on_message(2, vote(0), 0)),
        "the same candidate again"
    );
    assert!(!granted(n.on_message(3, vote(0), 0)), "a second candidate");
    let storage = n.into_storage();
    let mut n = Node::recover(config(1, 3), GatewayConfig::default(), storage, 0).unwrap();
    assert_eq!(n.term(), 2);
    assert!(!granted(n.on_message(3, vote(5), 0)), "after a restart");
}

#[test]
fn a_vote_needs_a_log_at_least_as_up_to_date() {
    let mut n = node(1, 3);
    // Two records of term 3 from a leader.
    let entries = vec![Record::noop(1, 3), Record::noop(2, 3)];
    let append = Msg::Append {
        term: 3,
        prev_index: 0,
        prev_term: 0,
        commit: 0,
        entries,
    };
    n.on_message(2, append, 0);
    assert_eq!(n.last_index(), 2);
    let ask = |n: &mut Node<MemStorage>, from, term, last_index, last_term| {
        n.on_message(
            from,
            Msg::Vote {
                term,
                last_index,
                last_term,
            },
            0,
        )
        .iter()
        .any(|x| matches!(x, Action::Send(_, Msg::VoteReply { granted: true, .. })))
    };
    assert!(!ask(&mut n, 3, 4, 9, 2), "an older last term");
    assert!(!ask(&mut n, 3, 5, 1, 3), "a shorter log of the same term");
    assert!(ask(&mut n, 3, 6, 2, 3), "an equal log");
}

#[test]
fn a_message_of_an_older_term_is_refused() {
    let mut n = node(1, 3);
    n.on_message(
        2,
        Msg::Vote {
            term: 5,
            last_index: 0,
            last_term: 0,
        },
        0,
    );
    let stale = Msg::Append {
        term: 4,
        prev_index: 0,
        prev_term: 0,
        commit: 1,
        entries: vec![Record::noop(1, 4)],
    };
    let a = n.on_message(3, stale, 0);
    assert_eq!(n.last_index(), 0, "nothing appended");
    assert_eq!(n.leader(), None);
    assert!(a.iter().any(|x| matches!(
        x,
        Action::Send(
            3,
            Msg::AppendReply {
                term: 5,
                ok: false,
                ..
            }
        )
    )));
}

#[test]
fn a_late_copy_of_an_append_does_not_remove_later_records() {
    let mut n = node(1, 3);
    let append = |entries: Vec<Record>, commit| Msg::Append {
        term: 2,
        prev_index: 0,
        prev_term: 0,
        commit,
        entries,
    };
    let three: Vec<Record> = (1..=3).map(|i| Record::noop(i, 2)).collect();
    n.on_message(2, append(three, 3), 0);
    assert_eq!((n.last_index(), n.commit_index()), (3, 3));
    // An earlier message of the same leader, delivered late.
    let a = n.on_message(2, append(vec![Record::noop(1, 2)], 1), 0);
    assert_eq!(n.last_index(), 3, "committed records kept");
    assert_eq!(n.failure(), None);
    assert!(a.iter().any(|x| matches!(
        x,
        Action::Send(
            2,
            Msg::AppendReply {
                ok: true,
                index: 3,
                ..
            }
        )
    )));
}

#[test]
fn a_record_commits_only_with_a_majority() {
    let mut net = Net::new(5);
    net.elect(1);
    let start = net.nodes[&1].commit_index();
    net.logon(1, 1);
    net.data(
        1,
        1,
        &ClientMsg::App {
            seq: 1,
            request: order(1),
        },
    );
    let last = net.nodes[&1].last_index();
    assert!(last > start);
    // Only node 2 receives the record: 2 of 5 hold it.
    net.pump(|_, to, _| to == 2 || to == 1);
    assert_eq!(net.nodes[&1].commit_index(), start, "two of five");
    assert_eq!(reports(&net.messages(1)), 0, "no report before the commit");
    net.now += 1_000;
    let a = net.nodes.get_mut(&1).unwrap().on_tick(net.now);
    net.take(1, a);
    net.pump(|_, to, _| to <= 3);
    assert_eq!(net.nodes[&1].commit_index(), last, "three of five");
    assert_eq!(reports(&net.messages(1)), 1, "the report after the commit");
}

#[test]
fn a_leader_that_loses_its_leadership_rolls_back_and_sends_nothing_uncommitted() {
    let mut net = Net::new(3);
    net.elect(1);
    let committed = state_hash(net.nodes[&1].gateway());
    let commit = net.nodes[&1].commit_index();
    net.logon(1, 1);
    let before = net.released.len();
    net.data(
        1,
        1,
        &ClientMsg::App {
            seq: 1,
            request: order(1),
        },
    );
    // Node 1 is cut off; node 2 takes over in a higher term.
    net.queue.clear();
    net.elect_without(2, 1);
    assert_ne!(
        state_hash(net.nodes[&1].gateway()),
        committed,
        "applied at once"
    );
    // The new leader's heartbeat reaches node 1.
    net.now += 1_000;
    let a = net.nodes.get_mut(&2).unwrap().on_tick(net.now);
    net.take(2, a);
    net.pump(|_, _, _| true);
    let old = &net.nodes[&1];
    assert_eq!(old.role(), Role::Follower);
    // Its uncommitted request was replaced by the new leader's no-op.
    assert_eq!(old.commit_index(), commit + 1);
    assert_eq!(old.commit_index(), net.nodes[&2].commit_index());
    assert_eq!(
        old.record(commit + 1).map(|r| (r.term, r.request)),
        Some((2, None))
    );
    assert_eq!(state_hash(old.gateway()), committed, "rolled back");
    assert_eq!(old.held_outputs(), 0);
    let after: Vec<ServerMsg> = net.released[before..]
        .iter()
        .filter_map(|(_, _, o)| match o {
            Output::Send(_, b) => ServerMsg::decode(content(b)).ok(),
            Output::Close(_) => None,
        })
        .collect();
    assert_eq!(
        after,
        vec![ServerMsg::Logout {
            reason: LogoutReason::NotLeader,
            leader_port: 7002
        }],
        "only the redirect leaves the old leader"
    );
}

#[test]
fn a_follower_redirects_a_client_to_the_leader() {
    let mut net = Net::new(3);
    net.elect(1);
    net.logon(2, 5);
    let msgs = net.messages(2);
    assert_eq!(
        msgs,
        vec![ServerMsg::Logout {
            reason: LogoutReason::NotLeader,
            leader_port: 7001
        }]
    );
    assert!(net
        .released
        .iter()
        .any(|(n, _, o)| *n == 2 && *o == Output::Close(5)));
}

#[test]
fn a_follower_restarts_after_a_crash_at_any_point_of_snapshots_and_compaction() {
    // A follower with small segments and frequent snapshots that syncs only
    // on its timer: records arrive one by one, the commit index one behind.
    // Every crash image (unsynced bytes lost) must restart and take the
    // leader's next record.
    let mut cfg = config(1, 3);
    cfg.policy = SyncPolicy::Never;
    cfg.segment_bytes = 256;
    cfg.snapshot_every = 4;
    let gw = GatewayConfig::default();
    let mut n = Node::recover(cfg.clone(), gw, MemStorage::new(), 0).unwrap();
    let append = |prev_index: u64, commit: u64| Msg::Append {
        term: 1,
        prev_index,
        prev_term: u64::from(prev_index > 0),
        commit,
        entries: vec![Record::noop(prev_index + 1, 1)],
    };
    for i in 1..=60u64 {
        n.on_message(2, append(i - 1, i - 1), 0);
        assert_eq!(n.failure(), None);
        let image = n.storage().crash(|_, _| 0);
        let mut r = Node::recover(cfg.clone(), gw, image, 0).unwrap();
        let last = r.last_index();
        r.on_message(2, append(last, last + 1), 0);
        assert_eq!(r.failure(), None, "restart after record {i}");
        assert_eq!(r.last_index(), last + 1, "restart after record {i}");
    }
}

#[test]
fn the_timer_syncs_unsynced_records_at_most_once_per_interval() {
    // A follower that syncs every 16 records holds one unsynced record:
    // the timer syncs it, and acknowledges it, only once the interval has
    // passed since its last sync.
    let mut cfg = config(1, 3);
    cfg.policy = SyncPolicy::EveryN(16);
    cfg.sync_interval_ms = 10;
    let gw = GatewayConfig::default();
    let mut n = Node::recover(cfg, gw, MemStorage::new(), 0).unwrap();
    let acks = |actions: &[Action]| {
        actions
            .iter()
            .filter(|a| matches!(a, Action::Send(2, Msg::AppendReply { index: 1, .. })))
            .count()
    };
    let append = Msg::Append {
        term: 1,
        prev_index: 0,
        prev_term: 0,
        commit: 0,
        entries: vec![Record::noop(1, 1)],
    };
    let first = n.on_message(2, append, 3);
    assert_eq!(acks(&first), 0, "not durable yet");
    assert_eq!(n.durable_index(), 0);
    assert_eq!(acks(&n.on_tick(9)), 0, "interval not over");
    assert_eq!(n.durable_index(), 0);
    assert_eq!(acks(&n.on_tick(10)), 1, "synced and acknowledged");
    assert_eq!(n.durable_index(), 1);
}

#[test]
fn messages_round_trip_and_damage_is_rejected() {
    let msgs = [
        Msg::Vote {
            term: 3,
            last_index: 9,
            last_term: 2,
        },
        Msg::VoteReply {
            term: 3,
            granted: true,
        },
        Msg::Append {
            term: 4,
            prev_index: 6,
            prev_term: 3,
            commit: 5,
            entries: vec![
                Record::noop(7, 4),
                Record {
                    seq: 8,
                    term: 4,
                    client: 2,
                    client_seq: 3,
                    request: Some(order(5)),
                },
            ],
        },
        Msg::AppendReply {
            term: 4,
            ok: false,
            index: 7,
        },
        Msg::Install {
            term: 4,
            index: 100,
            index_term: 3,
            state: vec![1, 2, 3],
        },
        Msg::InstallReply {
            term: 4,
            index: 100,
        },
    ];
    for m in msgs {
        let b = m.encode(9);
        assert_eq!(Msg::decode(&b), Ok((9, m.clone())));
        for i in 0..b.len() {
            let mut d = b.clone();
            d[i] ^= 0x10;
            assert_ne!(Msg::decode(&d), Ok((9, m.clone())), "byte {i} of {m:?}");
        }
    }
}

fn show(r: &SimReport) -> String {
    format!(
        "seed {} nodes {}: answered {}/{}, commit {}, faults {:?}, leader terms {}, \
         faults end {} ms, leader after {:?}, pending after {:?}, end {} ms, violations {:?}",
        r.seed,
        r.nodes,
        r.answered,
        r.requests,
        r.committed,
        r.faults,
        r.leader_terms,
        r.faults_end_ms,
        r.leader_after_ms,
        r.pending_after_ms,
        r.end_ms,
        r.violations
    )
}

fn small(seed: u64, nodes: u32) -> SimConfig {
    let mut c = SimConfig::new(seed, nodes);
    c.requests_per_client = 100;
    c
}

#[test]
fn a_cluster_without_faults_answers_every_request() {
    for nodes in [1, 3, 5] {
        let mut c = small(1, nodes);
        c.fault_share = 0.0;
        let r = run(c);
        assert!(r.passed(), "{}", show(&r));
        assert_eq!(r.answered, r.requests);
    }
}

#[test]
fn clusters_with_faults_keep_every_property() {
    for seed in 1..=6 {
        for nodes in [3, 5] {
            let r = run(small(seed, nodes));
            println!("{}", show(&r));
            assert!(r.passed(), "{}", show(&r));
        }
    }
}

#[test]
fn a_run_replays_exactly_from_its_seed() {
    let a = run(small(7, 3));
    let b = run(small(7, 3));
    assert_eq!(a.history_hash, b.history_hash);
    let c = run(small(8, 3));
    assert_ne!(a.history_hash, c.history_hash);
}

#[test]
fn every_sync_policy_keeps_every_property() {
    for policy in [SyncPolicy::EveryN(16), SyncPolicy::Never] {
        let mut c = small(3, 3);
        c.policy = policy;
        let r = run(c);
        assert!(r.passed(), "{policy:?}: {}", show(&r));
    }
}
