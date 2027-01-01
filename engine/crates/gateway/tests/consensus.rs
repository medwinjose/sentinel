//! The replicated sequencer: unit checks of the node's rules on hand-made
//! messages, and seeded simulations of whole clusters with faults
//! (`consensus_sim`). The full campaigns run with the `consensus_campaign`
//! binary in a release build.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use sentinel_gateway::consensus::{
    Action, CompactJob, Msg, Node, NodeConfig, Role, SnapshotJob, SnapshotWriter, Written,
    BASE_FILE,
};
use sentinel_gateway::consensus_sim::{run, SimConfig, SimReport};
use sentinel_gateway::exchange::Exchange;
use sentinel_gateway::gateway::{ConnId, Gateway, GatewayConfig, Output};
use sentinel_gateway::protocol::{
    content, ClientMsg, FrameBuffer, LogoutReason, Request, ServerMsg, SIDE_BID,
};
use sentinel_gateway::snapshot::state_hash;
use sentinel_gateway::storage::{MemStorage, Storage};
use sentinel_gateway::wal::{scan, Record, SyncJob, SyncPolicy, Wal};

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
                Action::Sync(job) => {
                    if let Some(n) = self.nodes.get_mut(&from) {
                        job.write(n.storage_mut()).unwrap();
                    }
                    self.jobs.push((from, job));
                }
                Action::Snapshot(_) | Action::Compact(_) => {}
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
            leader_port: 7002,
            first_report: 0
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
fn a_follower_never_asks_again_for_a_committed_record() {
    let mut n = node(1, 3);
    let append = |term, prev_index, prev_term, commit, entries| Msg::Append {
        term,
        prev_index,
        prev_term,
        commit,
        entries,
    };
    let three = (1..=3).map(|i| Record::noop(i, 1)).collect();
    n.on_message(2, append(1, 0, 0, 1, three), 1);
    // Records 2 and 3 are of the conflicting term and not committed.
    let a = n.on_message(3, append(3, 3, 2, 1, vec![]), 2);
    let asked: Vec<_> = a
        .iter()
        .filter_map(|x| match x {
            Action::Send(
                3,
                Msg::AppendReply {
                    ok: false, index, ..
                },
            ) => Some(*index),
            _ => None,
        })
        .collect();
    assert_eq!(asked, vec![2]);
}

#[test]
fn a_candidate_that_is_behind_does_not_put_off_a_followers_election() {
    let follower = || {
        let mut n = node(1, 3);
        n.on_message(2, append(1, (0, 0), vec![Record::noop(1, 1)]), 1);
        n
    };
    let mut n = follower();
    let due = (2..1_000)
        .find(|t| {
            n.on_tick(*t);
            n.role() == Role::Candidate
        })
        .unwrap();
    let mut n = follower();
    let vote = Msg::Vote {
        term: 2,
        last_index: 0,
        last_term: 0,
    };
    let a = n.on_message(3, vote, due - 1);
    assert!(!a
        .iter()
        .any(|x| matches!(x, Action::Send(_, Msg::VoteReply { granted: true, .. }))));
    assert_eq!(n.term(), 2);
    n.on_tick(due);
    assert_eq!(n.role(), Role::Candidate);
}

#[test]
fn a_leader_that_meets_another_of_its_term_stops() {
    let mut n = node(1, 3);
    n.on_tick(1_000);
    let (term, granted) = (n.term(), true);
    n.on_message(2, Msg::VoteReply { term, granted }, 1_000);
    assert_eq!(n.role(), Role::Leader);
    n.on_message(3, append(term, (0, 0), vec![]), 1_001);
    assert!(n.failure().unwrap().contains("two leaders"));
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
            leader_port: 7001,
            first_report: 0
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
    // The next interval counts from that sync.
    let second = Msg::Append {
        term: 1,
        prev_index: 1,
        prev_term: 1,
        commit: 0,
        entries: vec![Record::noop(2, 1)],
    };
    n.on_message(2, second, 12);
    n.on_tick(19);
    assert_eq!(n.durable_index(), 1, "second interval not over");
    n.on_tick(20);
    assert_eq!(n.durable_index(), 2);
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
            state: vec![1, 2, 3].into(),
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

/// The sync jobs among the actions, their bytes written.
fn jobs(actions: &[Action], n: &mut Node<MemStorage>) -> Vec<SyncJob> {
    let jobs = sync_jobs(actions);
    for j in &jobs {
        j.write(n.storage_mut()).unwrap();
    }
    jobs
}

fn sync_jobs(actions: &[Action]) -> Vec<SyncJob> {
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
    let first = jobs(&a, &mut n);
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].through, 1);
    let held = n.storage().get(&first[0].file).unwrap().len();
    assert_eq!(first[0].bytes, held as u64);
    // Records that arrive meanwhile wait for the next job.
    let more = vec![Record::noop(2, 1), Record::noop(3, 1)];
    let a = n.on_message(2, append(1, (1, 1), more), 2);
    assert_eq!(acked(&a), [0]);
    assert!(jobs(&a, &mut n).is_empty(), "one job at a time");
    assert!(
        jobs(&n.on_tick(100), &mut n).is_empty(),
        "nor from the timer"
    );
    let now = n.storage().get(&first[0].file).unwrap().len();
    assert_eq!(now, held, "nothing is written to a file being flushed");
    let a = n.on_synced(&first[0], Ok(()), 101);
    assert_eq!(acked(&a), [1], "the first job covers record 1 only");
    assert_eq!(n.durable_index(), 1);
    let second = jobs(&a, &mut n);
    assert_eq!((second.len(), second[0].through), (1, 3));
    assert!(second[0].bytes > first[0].bytes);
    let a = n.on_synced(&second[0], Ok(()), 102);
    assert_eq!(acked(&a), [3]);
    assert_eq!(n.durable_index(), 3);
    assert!(jobs(&a, &mut n).is_empty(), "nothing left to sync");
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
    let done = jobs(&a, &mut n).remove(0);
    let two = vec![Record::noop(2, 1), Record::noop(3, 1)];
    let a = n.on_synced(&done, Ok(()), 2);
    assert!(jobs(&a, &mut n).is_empty());
    let stale = jobs(&n.on_message(3, append(1, (1, 1), two), 3), &mut n).remove(0);
    assert_eq!(stale.through, 3);
    // A new leader replaces records 2 and 3 while their sync runs.
    let other = vec![Record::noop(2, 2), Record::noop(3, 2)];
    let a = n.on_message(2, append(2, (1, 1), other), 4);
    assert_eq!(acked(&a), [1]);
    assert!(!n.sync_is_current(&stale));
    let a = n.on_synced(&stale, Ok(()), 5);
    assert_eq!(n.durable_index(), 1, "the new records are not durable");
    assert!(acked(&a).is_empty());
    let next = jobs(&a, &mut n).remove(0);
    assert_eq!(acked(&n.on_synced(&next, Ok(()), 6)), [3]);
}

#[test]
fn a_failed_sync_stops_the_node_unless_nothing_waits_for_it() {
    let mut n = deferred(1, 3, SyncPolicy::Always);
    let a = n.on_message(3, append(1, (0, 0), vec![Record::noop(1, 1)]), 1);
    let job = jobs(&a, &mut n).remove(0);
    // The record is replaced; the old sync's failure no longer matters.
    let a = n.on_message(2, append(2, (0, 0), vec![Record::noop(1, 2)]), 2);
    assert!(jobs(&a, &mut n).is_empty());
    let a = n.on_synced(&job, Err("gone".into()), 3);
    assert_eq!(n.failure(), None);
    let job = jobs(&a, &mut n).remove(0);
    let a = n.on_synced(&job, Err("disk".into()), 4);
    assert!(a.is_empty());
    assert!(n.failure().unwrap().contains("disk"));
    assert_eq!(n.durable_index(), 0);
}

#[test]
fn deferred_syncs_follow_the_policy() {
    let mut n = deferred(1, 3, SyncPolicy::EveryN(4));
    let three = (1..=3).map(|i| Record::noop(i, 1)).collect();
    assert!(jobs(&n.on_message(2, append(1, (0, 0), three), 1), &mut n).is_empty());
    let a = n.on_message(2, append(1, (3, 1), vec![Record::noop(4, 1)]), 2);
    assert_eq!(jobs(&a, &mut n)[0].through, 4, "at the fourth record");
    let job = jobs(&a, &mut n).remove(0);
    n.on_synced(&job, Ok(()), 3);
    n.on_message(2, append(1, (4, 1), vec![Record::noop(5, 1)]), 4);
    assert!(jobs(&n.on_tick(11), &mut n).is_empty(), "interval not over");
    assert_eq!(jobs(&n.on_tick(12), &mut n)[0].through, 5, "by the timer");
}

#[test]
fn clusters_with_deferred_syncs_keep_every_property() {
    let (mut stalls, mut files, mut void) = (0, 0, 0);
    for seed in 1..=6 {
        for (nodes, policy) in [(3, SyncPolicy::Always), (5, SyncPolicy::EveryN(16))] {
            let mut c = small(seed, nodes);
            c.deferred_sync = true;
            c.policy = policy;
            c.clock_skew = 0.05;
            c.resend_all = 0.5;
            let r = run(c);
            assert!(r.passed(), "{}", show(&r));
            assert!(r.syncs > 100, "{} syncs", r.syncs);
            void += r.syncs_void;
            files += r.snapshot_files;
            stalls += r.sync_stalls;
        }
    }
    assert!(stalls > 0 && files > 0 && void > 0);
}

fn snapshot_jobs(actions: &[Action]) -> Vec<SnapshotJob<Request>> {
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
fn with_a_snapshot_out() -> (Node<MemStorage>, SnapshotJob<Request>) {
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
        for j in jobs(&a, &mut n) {
            n.storage_mut().sync_to(&j.file, j.bytes);
            n.on_synced(&j, Ok(()), i);
        }
    }
    assert_eq!(n.commit_index(), 8);
    assert_eq!(snapshots.len(), 1, "one at a time");
    (n, snapshots.remove(0))
}

fn write(job: &SnapshotJob<Request>, to: &mut MemStorage) -> Result<Written, String> {
    SnapshotWriter::<Exchange>::new(GatewayConfig::default()).write(job, to)
}

fn compact_job(actions: &[Action]) -> CompactJob {
    let job = actions.iter().find_map(|a| match a {
        Action::Compact(c) => Some(c.clone()),
        _ => None,
    });
    job.unwrap()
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
    let done = write(&job, n.storage_mut());
    let a = n.on_snapshot_written(&job, done, 9);
    assert!(n.base_index() >= 3, "base {}", n.base_index());
    assert_eq!(files(&n, "wal-"), segments, "left to the caller");
    compact_job(&a).run(n.storage_mut()).unwrap();
    assert!(files(&n, "wal-") < segments);
    assert_eq!(files(&n, "snap-"), 1);
    // Four more records are committed already: the next one is due.
    assert_eq!(snapshot_jobs(&a)[0].index(), 8);
    assert_eq!(n.stats().snapshots, 1);
}

/// A crash while the covered log files are being removed: every file image on
/// the way recovers to the same committed state.
#[test]
fn a_crash_while_the_log_is_compacted_loses_nothing() {
    let (mut n, job) = with_a_snapshot_out();
    let done = write(&job, n.storage_mut());
    let a = n.on_snapshot_written(&job, done, 9);
    let compact = compact_job(&a);
    let recovered = |image: MemStorage| {
        let mut c = config(1, 3);
        c.segment_bytes = 64;
        let n = Node::recover(c, GatewayConfig::default(), image, 0).unwrap();
        (n.base_index(), n.last_index(), n.commit_index())
    };
    // Not begun: the files are all there.
    let before = n.storage().clone();
    assert_eq!(recovered(before.clone()), (0, 8, 4));
    compact.run(n.storage_mut()).unwrap();
    let after = n.storage().clone();
    let base = n.base_index();
    assert_eq!(recovered(after.clone()), (base, 8, 4));
    // The base is written first, then the files go one after the other.
    let gone: Vec<String> = before.list().unwrap();
    let gone: Vec<&String> = gone.iter().filter(|f| after.get(f).is_none()).collect();
    assert!(gone.len() >= 2, "{gone:?}");
    let mut image = before;
    image.put(BASE_FILE, after.get(BASE_FILE).unwrap().to_vec());
    assert_eq!(recovered(image.clone()), (base, 8, 4));
    for f in gone {
        image.remove(f).unwrap();
        assert_eq!(recovered(image.clone()), (base, 8, 4), "without {f}");
    }
    // Without the new base the shortened log would not be taken for the
    // continuation of the snapshot, and its records would be lost.
    image.remove(BASE_FILE).unwrap();
    assert_eq!(recovered(image), (4, 4, 4));
    n.on_compact_failed("no");
    assert!(n.failure().unwrap().contains("no"));
}

/// The node writes nothing to its log itself, and a full segment ends without
/// a sync of its own: only when all it holds is durable.
#[test]
fn a_full_segment_ends_when_everything_in_it_is_durable() {
    let mut c = config(1, 3);
    c.deferred_sync = true;
    c.segment_bytes = 64;
    let mut n = Node::recover(c, GatewayConfig::default(), MemStorage::new(), 0).unwrap();
    let mut out: Option<SyncJob> = None;
    let mut segments = BTreeSet::new();
    let mut asked = 0;
    for i in 1..=40u64 {
        let prev = (i - 1, u64::from(i > 1));
        let a = n.on_message(2, append(1, prev, vec![Record::noop(i, 1)]), i);
        assert_eq!(n.storage().syncs(), asked, "no sync by the node");
        let mut given = sync_jobs(&a);
        // Every third record the disk catches up.
        if i % 3 == 0 {
            let job = out.take().or_else(|| given.pop()).unwrap();
            let len = |n: &Node<MemStorage>| n.storage().get(&job.file).map_or(0, <[u8]>::len);
            assert!((len(&n) as u64) < job.bytes, "written by the job only");
            // One write, whoever asks again.
            job.write(n.storage_mut()).unwrap();
            job.write(n.storage_mut()).unwrap();
            assert_eq!(len(&n) as u64, job.bytes);
            segments.insert(job.file.clone());
            // Whatever a crash keeps of the batch, no older segment is torn.
            for keep in 0..=(job.bytes as usize) {
                let image = n.storage().crash(|_, unsynced| keep.min(unsynced));
                let mut c = config(1, 3);
                c.segment_bytes = 64;
                let back = Node::recover(c, GatewayConfig::default(), image, 0).unwrap();
                assert!(back.last_index() >= n.durable_index(), "record {i}, {keep}");
            }
            n.storage_mut().sync_to(&job.file, job.bytes);
            asked += 1;
            given.extend(sync_jobs(&n.on_synced(&job, Ok(()), i)));
        }
        out = out.or_else(|| given.pop());
    }
    assert!(segments.len() > 5, "{segments:?}");
    assert_eq!(n.failure(), None);
}

/// Records are replaced while the job that holds them is out, written or not:
/// the log holds the new ones, and the old job can no longer touch it.
#[test]
fn a_job_from_before_a_cut_writes_nothing_after_it() {
    for written_first in [false, true] {
        let mut n = deferred(1, 3, SyncPolicy::Always);
        let two = vec![Record::noop(1, 1), Record::noop(2, 1)];
        let stale = sync_jobs(&n.on_message(3, append(1, (0, 0), two), 1)).remove(0);
        if written_first {
            stale.write(n.storage_mut()).unwrap();
        }
        let a = n.on_message(2, append(2, (1, 1), vec![Record::noop(2, 2)]), 2);
        assert!(sync_jobs(&a).is_empty(), "the old job is still out");
        let before = n.storage().clone();
        stale.write(n.storage_mut()).unwrap();
        assert_eq!(n.storage().get(&stale.file), before.get(&stale.file));
        let a = n.on_synced(&stale, Ok(()), 3);
        let next = jobs(&a, &mut n).remove(0);
        assert_eq!(acked(&n.on_synced(&next, Ok(()), 4)), [2]);
        let image = n.storage().crash(|_, unsynced| unsynced);
        let back = Node::recover(config(1, 3), GatewayConfig::default(), image, 0).unwrap();
        let terms: Vec<u64> = (1..=back.last_index())
            .map(|i| back.record(i).unwrap().term)
            .collect();
        assert_eq!(terms, [1, 2], "written first: {written_first}");
    }
}

/// A leader that always has requests waiting for their commit takes snapshots
/// of what is committed all the same, and its log is compacted.
#[test]
fn a_leader_under_a_steady_stream_takes_snapshots() {
    let mut c = config(1, 1);
    c.deferred_sync = true;
    c.snapshot_every = 50;
    c.segment_bytes = 1_024;
    let mut n = Node::recover(c, GatewayConfig::default(), MemStorage::new(), 0).unwrap();
    let mut a = n.on_tick(1_000);
    assert_eq!(n.role(), Role::Leader);
    n.on_connect(1, 1_000);
    let logon = ClientMsg::Logon {
        client_id: 7,
        next_seq: 1,
        last_received: 0,
        heartbeat_ms: 60_000,
    };
    a.extend(n.on_data(1, &logon.encode(), 1_000));
    let mut writer = SnapshotWriter::<Exchange>::new(GatewayConfig::default());
    let mut reference = (0, Gateway::new(GatewayConfig::default(), Exchange::new()));
    let mut taken = Vec::new();
    for seq in 1..=1_000u64 {
        let now = 1_000 + seq;
        // The disk finishes what was asked before the next request, which is
        // then applied and not committed.
        let todo = std::mem::take(&mut a);
        let request = order(seq);
        a.extend(n.on_data(1, &ClientMsg::App { seq, request }.encode(), now));
        assert!(n.applied_index() > n.commit_index(), "always one ahead");
        for step in todo {
            match step {
                Action::Sync(j) => {
                    j.write(n.storage_mut()).unwrap();
                    a.extend(n.on_synced(&j, Ok(()), now));
                }
                Action::Snapshot(j) => {
                    let done = writer.write(&j, n.storage_mut());
                    while reference.0 < j.index() {
                        reference.0 += 1;
                        let r = *n.record(reference.0).unwrap();
                        if let Some(q) = r.request {
                            reference.1.apply_logged(r.client, r.client_seq, q).unwrap();
                        }
                    }
                    let state = done.as_ref().unwrap().state();
                    assert_eq!(state, reference.1.encode_state(), "at {}", j.index());
                    taken.push((j.clone(), state.to_vec()));
                    a.extend(n.on_snapshot_written(&j, done, now));
                }
                Action::Compact(c) => c.run(n.storage_mut()).unwrap(),
                _ => {}
            }
        }
    }
    assert!(taken.len() >= 15, "{} snapshots", taken.len());
    assert_eq!(writer.restarts(), 0, "it goes on from its own copy");
    // The jobs in another order: each starts from the snapshot it names.
    for i in [3, 1, 2, 9, 4, 5, 0] {
        let done = writer.write(&taken[i].0, &mut MemStorage::new()).unwrap();
        assert_eq!(done.state(), taken[i].1, "job {i}");
    }
    assert_eq!(writer.restarts(), 5);
    assert!(n.base_index() > 800, "base {}", n.base_index());
    assert_eq!(files(&n, "snap-"), 2);
    assert_eq!(n.failure(), None);
}

/// One batch is out at a time, whoever asks.
#[test]
fn the_log_gives_out_one_batch_at_a_time() {
    let found = scan(&MemStorage::new(), &mut |_| Ok(())).unwrap();
    let mut wal = Wal::open(MemStorage::new(), &found, SyncPolicy::Always, 1 << 20).unwrap();
    wal.set_deferred(true);
    assert!(wal.sync_job().is_none());
    wal.append(1, 1, order(1)).unwrap();
    let first = wal.sync_job().unwrap();
    wal.append(1, 2, order(2)).unwrap();
    assert!(wal.sync_job().is_none(), "the first is still out");
    first.write(wal.storage_mut()).unwrap();
    assert!(wal.synced(&first));
    let second = wal.sync_job().unwrap();
    assert_eq!((first.through, second.through), (1, 2));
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
        state: state.into(),
    };
    n.on_message(2, install, 9);
    assert_eq!((n.commit_index(), n.base_index()), (50, 50));
    let done = write(&job, n.storage_mut());
    n.on_snapshot_written(&job, done, 10);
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
    // The first reason is kept.
    n.on_compact_failed("later");
    assert!(n.failure().unwrap().contains("disk"));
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
            leader_port: 0,
            first_report: 0
        }]
    );
    assert_eq!(net.released.len(), before + 2, "then the connection closes");
}

/// A leader keeps the records that a follower a little behind still needs,
/// but neither for one that no longer answers nor without a limit.
#[test]
fn a_log_waits_for_a_live_follower_that_is_behind() {
    let mut c = config(1, 3);
    c.deferred_sync = true;
    c.snapshot_every = 5;
    c.segment_bytes = 256;
    let silent_after = c.election_max_ms;
    let mut n = Node::recover(c, GatewayConfig::default(), MemStorage::new(), 0).unwrap();
    let mut a = n.on_tick(1_000);
    let term = n.term();
    let granted = true;
    a.extend(n.on_message(2, Msg::VoteReply { term, granted }, 1_000));
    assert_eq!(n.role(), Role::Leader);
    n.on_connect(1, 1_000);
    let logon = ClientMsg::Logon {
        client_id: 7,
        next_seq: 1,
        last_received: 0,
        heartbeat_ms: 60_000,
    };
    a.extend(n.on_data(1, &logon.encode(), 1_000));
    let mut writer = SnapshotWriter::<Exchange>::new(GatewayConfig::default());
    let (mut seq, mut writing) = (0, None);
    // Requests, one a millisecond; follower 3 has what `third` says of the
    // log's end, or does not answer.
    let mut go = |n: &mut Node<MemStorage>, count: u64, third: &dyn Fn(u64) -> Option<u64>| {
        for _ in 0..count {
            seq += 1;
            let now = 1_000 + seq;
            let request = order(seq);
            a.extend(n.on_data(1, &ClientMsg::App { seq, request }.encode(), now));
            let ok = true;
            let index = n.last_index();
            a.extend(n.on_message(2, Msg::AppendReply { term, ok, index }, now));
            if let Some(index) = third(index) {
                a.extend(n.on_message(3, Msg::AppendReply { term, ok, index }, now));
            }
            while !a.is_empty() {
                for step in std::mem::take(&mut a) {
                    match step {
                        Action::Sync(j) => {
                            j.write(n.storage_mut()).unwrap();
                            a.extend(n.on_synced(&j, Ok(()), now));
                        }
                        Action::Snapshot(j) => writing = Some((now + 12, j)),
                        Action::Compact(c) => c.run(n.storage_mut()).unwrap(),
                        _ => {}
                    }
                }
            }
            // The disk takes a while for a snapshot.
            if let Some((_, j)) = writing.take_if(|(ready, _)| now >= *ready) {
                let done = writer.write(&j, n.storage_mut());
                a.extend(n.on_snapshot_written(&j, done, now));
                assert!(n.base_index() <= j.index(), "not in the snapshot");
            }
            assert_eq!(n.failure(), None);
        }
    };
    let behind = |by: u64| move |last: u64| Some(last.saturating_sub(by));
    go(&mut n, 200, &behind(0));
    go(&mut n, 200, &behind(60));
    let kept = n.last_index() - n.base_index();
    assert!((60..90).contains(&kept), "{kept} kept for one 60 behind");
    assert_eq!(n.stats().installs_sent, 0);
    // The limit is 20 snapshots' worth, 100 records.
    go(&mut n, 200, &behind(150));
    let kept = n.last_index() - n.base_index();
    assert!((95..135).contains(&kept), "{kept} kept for one 150 behind");
    go(&mut n, 200, &behind(60));
    let base = n.base_index();
    go(&mut n, silent_after + 50, &|_| None);
    let kept = n.last_index() - n.base_index();
    assert!(n.base_index() > base && kept < 40, "{kept} kept for nobody");
    // Follower 3 answers again with records the leader no longer holds: it
    // is sent the state once, not once for every answer.
    let sent = n.stats().installs_sent;
    for now in [10_000, 10_001] {
        let (ok, index) = (true, 1);
        n.on_message(3, Msg::AppendReply { term, ok, index }, now);
    }
    assert_eq!(n.stats().installs_sent, sent + 1);
}
