//! The replicated sequencer: unit checks of the node's rules on hand-made
//! messages, and seeded simulations of whole clusters with faults
//! (`consensus_sim`). The full campaigns run with the `consensus_campaign`
//! binary in a release build.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::{BTreeMap, VecDeque};

use sentinel_gateway::consensus::{Action, Msg, Node, NodeConfig, Role, SnapshotJob};
use sentinel_gateway::consensus_sim::{run, SimConfig, SimReport};
use sentinel_gateway::exchange::Exchange;
use sentinel_gateway::gateway::{ConnId, Gateway, GatewayConfig, Output};
use sentinel_gateway::protocol::{
    content, ClientMsg, FrameBuffer, LogoutReason, Request, ServerMsg, SIDE_BID,
};
use sentinel_gateway::snapshot::state_hash;
use sentinel_gateway::storage::{MemStorage, Storage};
use sentinel_gateway::wal::{Record, SyncJob, SyncPolicy};

// ---------------------------------------------------------------------------
// A cluster driven by hand: messages are queued and delivered on request.

struct Net {
    nodes: BTreeMap<u32, Node<MemStorage>>,
    queue: VecDeque<(u32, u32, Msg)>,
    /// Client outputs released, by node: (index, output).
    released: Vec<(u32, u64, Output)>,
    /// Syncs the nodes asked for and that have not been carried out.
    jobs: Vec<(u32, SyncJob)>,
    now: u64,
}

fn config(id: u32, n: u32) -> NodeConfig {
    let mut c = NodeConfig::new(id, (1..=n).collect());
    c.order_ports = (1..=n).map(|i| (i, 7000 + i as u16)).collect();
    c.seed = 11;
    c.snapshot_every = 0;
    c
}

/// `config` with at most `max_entries` records per append.
fn window(id: u32, n: u32, max_entries: usize) -> NodeConfig {
    let mut c = config(id, n);
    c.max_entries = max_entries;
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
            jobs: Vec::new(),
            now: 0,
        }
    }

    fn take(&mut self, from: u32, actions: Vec<Action>) {
        for a in actions {
            match a {
                Action::Send(to, m) => self.queue.push_back((from, to, m)),
                Action::Client { index, output } => self.released.push((from, index, output)),
                Action::Sync(job) => self.jobs.push((from, job)),
                Action::Snapshot(_) => {}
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

/// Delivers queued messages between nodes in `between` and drops the
/// others, until the queue is empty; records of an append above `cap` are
/// cut from it first.
fn pump_capped(net: &mut Net, between: &[u32], cap: u64) {
    while let Some((from, to, mut m)) = net.queue.pop_front() {
        if !between.contains(&from) || !between.contains(&to) {
            continue;
        }
        if let Msg::Append { entries, .. } = &mut m {
            entries.retain(|r| r.seq <= cap);
        }
        let a = net.nodes.get_mut(&to).unwrap().on_message(from, m, net.now);
        net.take(to, a);
    }
}

fn votes_only(_: u32, _: u32, m: &Msg) -> bool {
    matches!(m, Msg::Vote { .. } | Msg::VoteReply { .. })
}

/// A record of an earlier term held by a majority can still be replaced by
/// a node that never held it, so a leader commits it only behind a record
/// of its own term.
#[test]
fn a_leader_does_not_commit_a_record_of_an_earlier_term_by_counting_copies() {
    let mut net = Net::new(3);
    net.elect(1);
    let base = net.nodes[&1].commit_index();
    net.logon(1, 1);
    net.data(
        1,
        1,
        &ClientMsg::App {
            seq: 1,
            request: order(1),
        },
    );
    let old = net.nodes[&1].last_index();
    assert!(old > base);
    // Only node 1 holds its records of term 1.
    net.queue.clear();
    // Node 3 wins term 2 with node 2's vote; its no-op reaches no one.
    net.timeout(3);
    net.pump(votes_only);
    assert_eq!(net.nodes[&3].role(), Role::Leader);
    assert_eq!(net.nodes[&1].role(), Role::Follower);
    assert_eq!(net.nodes[&1].last_index(), old, "node 1 keeps its records");
    // Node 1 wins term 3 with node 2's vote and writes its no-op.
    net.timeout(1);
    net.pump(votes_only);
    assert_eq!(net.nodes[&1].role(), Role::Leader);
    assert_eq!(net.nodes[&1].term(), 3);
    assert_eq!(net.nodes[&1].last_index(), old + 1);
    // Node 2 receives node 1's records of term 1, not the no-op: two of
    // three hold them.
    net.now += 1_000;
    let a = net.nodes.get_mut(&1).unwrap().on_tick(net.now);
    net.take(1, a);
    pump_capped(&mut net, &[1, 2], old);
    assert_eq!(net.nodes[&2].last_index(), old);
    assert_eq!(net.nodes[&2].record(old).map(|r| r.term), Some(1));
    assert_eq!(net.nodes[&1].commit_index(), base, "not committed");
    assert_eq!(reports(&net.messages(1)), 0, "no report");
    // Why: node 3 (last record of term 2) can still win term 4 with node
    // 2's vote and replace those records.
    net.timeout(3);
    net.pump(|from, to, _| from != 1 && to != 1);
    assert_eq!(net.nodes[&3].role(), Role::Leader);
    assert_eq!(net.nodes[&2].record(base + 1).map(|r| r.term), Some(2));
}

/// A follower commits only records it knows to match the leader's: records
/// beyond the end of an append may be left from an earlier term.
#[test]
fn a_follower_commits_only_records_it_has_matched_with_the_leader() {
    let mut net = Net::new(3);
    // Node 2 sends one record per append.
    let two = Node::recover(
        window(2, 3, 1),
        GatewayConfig::default(),
        MemStorage::new(),
        0,
    );
    net.nodes.insert(2, two.unwrap());
    net.elect(1);
    let base = net.nodes[&1].commit_index();
    net.logon(1, 1);
    let app = |seq| ClientMsg::App {
        seq,
        request: order(seq),
    };
    net.data(1, 1, &app(1));
    let first = net.nodes[&1].last_index();
    // Node 3 receives these records; node 1 hears nothing back, so it does
    // not learn that they committed.
    net.pump(|from, to, _| from == 1 && to == 3);
    assert_eq!(net.nodes[&3].last_index(), first);
    assert_eq!(net.nodes[&1].commit_index(), base);
    // A second request stays on node 1 alone, in term 1.
    net.data(1, 1, &app(2));
    net.queue.clear();
    assert!(net.nodes[&1].last_index() > first);
    // Node 3 wins term 2 with node 2's vote, and node 2 wins term 3 with
    // node 3's; node 1 hears nothing. Both commit their no-ops.
    for id in [3, 2] {
        net.timeout(id);
        net.pump(|from, to, _| from != 1 && to != 1);
        assert_eq!(net.nodes[&id].role(), Role::Leader);
    }
    assert_eq!(net.nodes[&2].record(first + 1).map(|r| r.term), Some(2));
    assert_eq!(net.nodes[&2].commit_index(), first + 2);
    // Node 2 brings node 1 up to date one record per append, its commit
    // index ahead of each append's end; node 1 still holds its record of
    // term 1 at an index node 2 has committed.
    net.now += 1_000;
    let a = net.nodes.get_mut(&2).unwrap().on_tick(net.now);
    net.take(2, a);
    net.pump(|_, _, _| true);
    let (old, new) = (&net.nodes[&1], &net.nodes[&2]);
    assert_eq!(old.role(), Role::Follower);
    assert_eq!(old.commit_index(), new.commit_index());
    assert_eq!(old.record(first + 1).map(|r| r.term), Some(2));
    assert_eq!(state_hash(old.gateway()), state_hash(new.gateway()));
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

// ---------------------------------------------------------------------------
// Syncs carried out by the caller

fn deferred(id: u32, n: u32, policy: SyncPolicy) -> Node<MemStorage> {
    let mut c = config(id, n);
    c.deferred_sync = true;
    c.policy = policy;
    Node::recover(c, GatewayConfig::default(), MemStorage::new(), 0).unwrap()
}

fn append(term: u64, prev: (u64, u64), entries: Vec<Record>) -> Msg {
    Msg::Append {
        term,
        prev_index: prev.0,
        prev_term: prev.1,
        commit: 0,
        entries,
    }
}

fn jobs(actions: &[Action]) -> Vec<SyncJob> {
    actions
        .iter()
        .filter_map(|a| match a {
            Action::Sync(j) => Some(j.clone()),
            _ => None,
        })
        .collect()
}

/// The indices acknowledged to node 2.
fn acked(actions: &[Action]) -> Vec<u64> {
    actions
        .iter()
        .filter_map(|a| match a {
            Action::Send(
                2,
                Msg::AppendReply {
                    ok: true, index, ..
                },
            ) => Some(*index),
            _ => None,
        })
        .collect()
}

#[test]
fn a_follower_acknowledges_records_only_when_their_sync_is_done() {
    let mut n = deferred(1, 3, SyncPolicy::Always);
    let a = n.on_message(2, append(1, (0, 0), vec![Record::noop(1, 1)]), 1);
    assert_eq!(acked(&a), [0], "nothing durable yet");
    let first = jobs(&a);
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].through, 1);
    let held = n.storage().get(&first[0].file).unwrap().len();
    assert_eq!(first[0].bytes, held as u64);
    // Records that arrive meanwhile wait for the next job.
    let more = vec![Record::noop(2, 1), Record::noop(3, 1)];
    let a = n.on_message(2, append(1, (1, 1), more), 2);
    assert_eq!(acked(&a), [0]);
    assert!(jobs(&a).is_empty(), "one job at a time");
    assert!(jobs(&n.on_tick(100)).is_empty(), "nor from the timer");
    let now = n.storage().get(&first[0].file).unwrap().len();
    assert_eq!(now, held, "nothing is written to a file being flushed");
    let a = n.on_synced(&first[0], Ok(()), 101);
    assert_eq!(acked(&a), [1], "the first job covers record 1 only");
    assert_eq!(n.durable_index(), 1);
    let second = jobs(&a);
    assert_eq!((second.len(), second[0].through), (1, 3));
    assert!(second[0].bytes > first[0].bytes);
    let a = n.on_synced(&second[0], Ok(()), 102);
    assert_eq!(acked(&a), [3]);
    assert_eq!(n.durable_index(), 3);
    assert!(jobs(&a).is_empty(), "nothing left to sync");
}

#[test]
fn a_leader_counts_its_own_record_only_when_its_sync_is_done() {
    let mut net = Net::new(3);
    for (id, n) in net.nodes.iter_mut() {
        *n = deferred(*id, 3, SyncPolicy::Always);
    }
    net.timeout(1);
    net.pump(|_, to, _| to != 3);
    assert_eq!(net.nodes[&1].role(), Role::Leader);
    let finish = |net: &mut Net, id: u32| {
        let i = net.jobs.iter().position(|(n, _)| *n == id).unwrap();
        let (_, job) = net.jobs.remove(i);
        let now = net.now;
        let a = net.nodes.get_mut(&id).unwrap().on_synced(&job, Ok(()), now);
        net.take(id, a);
        net.pump(|_, to, _| to != 3);
    };
    finish(&mut net, 2);
    assert_eq!(net.nodes[&2].durable_index(), 1);
    assert_eq!(net.nodes[&1].commit_index(), 0, "one durable copy of three");
    finish(&mut net, 1);
    assert_eq!(net.nodes[&1].commit_index(), 1, "two of three");
}

#[test]
fn a_sync_of_records_that_were_replaced_makes_nothing_durable() {
    let mut n = deferred(1, 3, SyncPolicy::Always);
    let a = n.on_message(3, append(1, (0, 0), vec![Record::noop(1, 1)]), 1);
    let done = jobs(&a).remove(0);
    let two = vec![Record::noop(2, 1), Record::noop(3, 1)];
    let a = n.on_synced(&done, Ok(()), 2);
    assert!(jobs(&a).is_empty());
    let stale = jobs(&n.on_message(3, append(1, (1, 1), two), 3)).remove(0);
    assert_eq!(stale.through, 3);
    // A new leader replaces records 2 and 3 while their sync runs.
    let other = vec![Record::noop(2, 2), Record::noop(3, 2)];
    let a = n.on_message(2, append(2, (1, 1), other), 4);
    assert_eq!(acked(&a), [1]);
    assert!(!n.sync_is_current(&stale));
    let a = n.on_synced(&stale, Ok(()), 5);
    assert_eq!(n.durable_index(), 1, "the new records are not durable");
    assert!(acked(&a).is_empty());
    let next = jobs(&a).remove(0);
    assert_eq!(acked(&n.on_synced(&next, Ok(()), 6)), [3]);
}

#[test]
fn a_failed_sync_stops_the_node_unless_nothing_waits_for_it() {
    let mut n = deferred(1, 3, SyncPolicy::Always);
    let a = n.on_message(3, append(1, (0, 0), vec![Record::noop(1, 1)]), 1);
    let job = jobs(&a).remove(0);
    // The record is replaced; the old sync's failure no longer matters.
    let a = n.on_message(2, append(2, (0, 0), vec![Record::noop(1, 2)]), 2);
    assert!(jobs(&a).is_empty());
    let a = n.on_synced(&job, Err("gone".into()), 3);
    assert_eq!(n.failure(), None);
    let job = jobs(&a).remove(0);
    let a = n.on_synced(&job, Err("disk".into()), 4);
    assert!(a.is_empty());
    assert!(n.failure().unwrap().contains("disk"));
    assert_eq!(n.durable_index(), 0);
}

#[test]
fn deferred_syncs_follow_the_policy() {
    let mut n = deferred(1, 3, SyncPolicy::EveryN(4));
    let three = (1..=3).map(|i| Record::noop(i, 1)).collect();
    assert!(jobs(&n.on_message(2, append(1, (0, 0), three), 1)).is_empty());
    let a = n.on_message(2, append(1, (3, 1), vec![Record::noop(4, 1)]), 2);
    assert_eq!(jobs(&a)[0].through, 4, "at the fourth record");
    n.on_synced(&jobs(&a)[0], Ok(()), 3);
    n.on_message(2, append(1, (4, 1), vec![Record::noop(5, 1)]), 4);
    assert!(jobs(&n.on_tick(11)).is_empty(), "interval not over");
    assert_eq!(jobs(&n.on_tick(12))[0].through, 5, "by the timer");
}

#[test]
fn clusters_with_deferred_syncs_keep_every_property() {
    let (mut stalls, mut files) = (0, 0);
    for seed in 1..=6 {
        for (nodes, policy) in [(3, SyncPolicy::Always), (5, SyncPolicy::EveryN(16))] {
            let mut c = small(seed, nodes);
            c.deferred_sync = true;
            c.policy = policy;
            c.clock_skew = 0.05;
            c.resend_all = 0.5;
            let r = run(c);
            assert!(r.passed(), "{}", show(&r));
            assert!(r.syncs > 100 && r.syncs_void > 0, "{} syncs", r.syncs);
            files += r.snapshot_files;
            stalls += r.sync_stalls;
        }
    }
    assert!(stalls > 0 && files > 0);
}

fn snapshot_jobs(actions: &[Action]) -> Vec<SnapshotJob> {
    actions
        .iter()
        .filter_map(|a| match a {
            Action::Snapshot(j) => Some(j.clone()),
            _ => None,
        })
        .collect()
}

/// A follower that has committed records 1 to 8, in small segments, with a
/// snapshot due every 4 records and handed to the caller.
fn with_a_snapshot_out() -> (Node<MemStorage>, SnapshotJob) {
    let mut c = config(1, 3);
    c.deferred_sync = true;
    c.snapshot_every = 4;
    c.segment_bytes = 64;
    let mut n = Node::recover(c, GatewayConfig::default(), MemStorage::new(), 0).unwrap();
    let mut snapshots = Vec::new();
    for i in 1..=8 {
        let m = Msg::Append {
            term: 1,
            prev_index: i - 1,
            prev_term: u64::from(i > 1),
            commit: i,
            entries: vec![Record::noop(i, 1)],
        };
        let a = n.on_message(2, m, i);
        snapshots.extend(snapshot_jobs(&a));
        for j in jobs(&a) {
            n.storage_mut().sync_to(&j.file, j.bytes);
            n.on_synced(&j, Ok(()), i);
        }
    }
    assert_eq!(n.commit_index(), 8);
    assert_eq!(snapshots.len(), 1, "one at a time");
    (n, snapshots.remove(0))
}

fn files(n: &Node<MemStorage>, prefix: &str) -> usize {
    let names = n.storage().list().unwrap();
    names.iter().filter(|f| f.starts_with(prefix)).count()
}

#[test]
fn a_log_is_compacted_only_when_the_snapshot_that_covers_it_is_written() {
    let (mut n, job) = with_a_snapshot_out();
    assert_eq!(job.index(), 4);
    let segments = files(&n, "wal-");
    assert!(segments >= 4);
    assert_eq!((n.base_index(), files(&n, "snap-")), (0, 0));
    // A crash now recovers from the whole log.
    let image = n.storage().crash(|_, _| 0);
    let mut c = config(1, 3);
    c.segment_bytes = 64;
    let back = Node::recover(c, GatewayConfig::default(), image, 0).unwrap();
    assert_eq!(back.last_index(), 8);
    job.write(n.storage_mut()).unwrap();
    let a = n.on_snapshot_written(&job, Ok(()), 9);
    assert!(n.base_index() >= 3, "base {}", n.base_index());
    assert!(files(&n, "wal-") < segments);
    assert_eq!(files(&n, "snap-"), 1);
    // Four more records are committed already: the next one is due.
    assert_eq!(snapshot_jobs(&a)[0].index(), 8);
    assert_eq!(n.stats().snapshots, 1);
}

#[test]
fn a_snapshot_written_late_does_not_replace_a_newer_one() {
    let (mut n, job) = with_a_snapshot_out();
    // The leader's snapshot at 50 arrives while the node's own is written.
    let state = Gateway::new(GatewayConfig::default(), Exchange::new()).encode_state();
    let install = Msg::Install {
        term: 1,
        index: 50,
        index_term: 1,
        state,
    };
    n.on_message(2, install, 9);
    assert_eq!((n.commit_index(), n.base_index()), (50, 50));
    job.write(n.storage_mut()).unwrap();
    n.on_snapshot_written(&job, Ok(()), 10);
    assert_eq!(n.failure(), None);
    assert_eq!((n.commit_index(), n.base_index()), (50, 50));
    let next = Msg::Append {
        term: 2,
        prev_index: 50,
        prev_term: 1,
        commit: 50,
        entries: vec![Record::noop(51, 2)],
    };
    n.on_message(3, next, 11);
    // It comes to lead and loses its leadership: the state is rebuilt from
    // the newest snapshot, which the log continues.
    n.on_tick(1_000);
    let term = n.term();
    n.on_message(
        3,
        Msg::VoteReply {
            term,
            granted: true,
        },
        1_001,
    );
    assert_eq!(n.role(), Role::Leader);
    let later = Msg::Vote {
        term: term + 1,
        last_index: 0,
        last_term: 0,
    };
    n.on_message(3, later, 1_002);
    assert_eq!(n.failure(), None);
    assert_eq!((n.role(), n.applied_index()), (Role::Follower, 50));
}

#[test]
fn a_snapshot_that_cannot_be_written_stops_the_node() {
    let (mut n, job) = with_a_snapshot_out();
    n.on_snapshot_written(&job, Err("disk".into()), 9);
    assert!(n.failure().unwrap().contains("disk"));
    assert_eq!(n.base_index(), 0);
}

#[test]
fn a_leader_refuses_a_logon_only_once_a_majority_confirms_that_it_leads() {
    let mut net = Net::new(3);
    net.elect(1);
    // Cut off, node 1 still leads as far as it knows. A client that was
    // answered by its successor knows more reports than node 1 has.
    let now = net.now;
    let logon = ClientMsg::Logon {
        client_id: 1,
        next_seq: 6,
        last_received: 5,
        heartbeat_ms: 1_000,
    };
    let before = net.released.len();
    net.nodes.get_mut(&1).unwrap().on_connect(9, now);
    let a = net
        .nodes
        .get_mut(&1)
        .unwrap()
        .on_data(9, &logon.encode(), now);
    net.take(1, a);
    assert_eq!(net.nodes[&1].role(), Role::Leader);
    assert_eq!(net.released.len(), before, "nobody confirmed it");
    // Its followers hold the record: it does lead, and the refusal stands.
    net.pump(|_, _, _| true);
    let sent: Vec<ServerMsg> = net.released[before..]
        .iter()
        .filter_map(|(_, _, o)| match o {
            Output::Send(_, b) => ServerMsg::decode(content(b)).ok(),
            Output::Close(_) => None,
        })
        .collect();
    assert_eq!(
        sent,
        vec![ServerMsg::Logout {
            reason: LogoutReason::BadLogon,
            leader_port: 0
        }]
    );
    assert_eq!(net.released.len(), before + 2, "then the connection closes");
}
