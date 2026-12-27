//! Replicas over loopback TCP with their memory on disk: agreement,
//! restarts, liars, and strangers at the door.

#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use sentinel_bft::client::Client;
use sentinel_bft::crypto::Keypair;
use sentinel_bft::exec::{Applied, Executor};
use sentinel_bft::faults::Behaviour;
use sentinel_bft::keys;
use sentinel_bft::msg::{batch_digest, tag, Enc, Phase};
use sentinel_bft::net::{read_audit, run_client, ClientConfig, Node, NodeConfig};
use sentinel_bft::proof::{verify_proof, Verifier};
use sentinel_bft::replica::{Replica, ReplicaConfig};
use sentinel_bft::sim::{make_request, Rng};
use sentinel_bft::store::{Kept, Store};
use sentinel_bft::wire::decode_proof;
use sentinel_gateway::storage::DirStorage;

/// A folder of its own that goes with the test.
struct Folder(PathBuf);

impl Folder {
    fn new(name: &str) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let name = format!("sentinel-bft-{name}-{}-{n}", std::process::id());
        let dir = std::env::temp_dir().join(name);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Four {
    folder: Folder,
    verifier: Verifier,
    addrs: Vec<SocketAddr>,
    liar: Option<(u32, Behaviour)>,
    lives: u32,
}

impl Four {
    fn new(name: &str, liar: Option<(u32, Behaviour)>) -> (Self, Vec<Node>) {
        let folder = Folder::new(name);
        let verifier = keys::create(&folder.0.join("keys"), 4, 2).unwrap();
        let bind = |_| TcpListener::bind("127.0.0.1:0").unwrap();
        let listeners: Vec<TcpListener> = (0..4).map(bind).collect();
        let addrs = listeners.iter().map(|l| l.local_addr().unwrap()).collect();
        let mut four = Self {
            folder,
            verifier,
            addrs,
            liar,
            lives: 0,
        };
        let nodes = (0..).zip(listeners).map(|(i, l)| four.start(i, Some(l)));
        let nodes = nodes.collect();
        (four, nodes)
    }

    fn home(&self, id: u32) -> PathBuf {
        self.folder.0.join(format!("replica{id}"))
    }

    fn start(&mut self, id: u32, listener: Option<TcpListener>) -> Node {
        self.lives += 1;
        let dir = self.home(id);
        std::fs::create_dir_all(&dir).unwrap();
        let mut replica = ReplicaConfig::for_processes(id, self.verifier.clone());
        if self
            .liar
            .is_some_and(|l| l.1 == Behaviour::EquivocatingPrimary)
        {
            // It lies only while it leads: a slow start must not end that.
            (replica.view_timeout_ms, replica.max_timeout_ms) = (5_000, 10_000);
        }
        let cfg = NodeConfig {
            replica,
            key: keys::secret(&self.folder.0.join("keys"), "replica", id).unwrap(),
            addrs: self.addrs.clone(),
            audit: Some(dir.join(format!("executed-{}.bin", self.lives))),
            dir,
            liar: self.liar.filter(|l| l.0 == id).map(|l| l.1),
        };
        Node::start(cfg, listener).unwrap()
    }

    fn client(&self, id: u32, requests: u64) -> thread::JoinHandle<Client> {
        self.client_that_waits(id, requests, 300)
    }

    /// One that asks again only after `resend_ms`.
    fn client_that_waits(
        &self,
        id: u32,
        requests: u64,
        resend_ms: u64,
    ) -> thread::JoinHandle<Client> {
        let cfg = ClientConfig {
            id,
            key: keys::secret(&self.folder.0.join("keys"), "client", id).unwrap(),
            verifier: self.verifier.clone(),
            addrs: self.addrs.clone(),
            window: 4,
            requests,
            resend_ms,
            limit: Duration::from_secs(60),
        };
        let mut rng = Rng::new(u64::from(id) + 7);
        thread::spawn(move || run_client(cfg, |n| make_request(&mut rng, n, 20), |_| ()).unwrap())
    }

    /// Checks the batches the correct replicas executed against each other,
    /// and the clients' results and the final states against them.
    fn check(&self, ended: Vec<(u32, u64, [u8; 32])>, clients: &[Client]) {
        let mut agreed = BTreeMap::new();
        for id in (0..4).filter(|id| self.liar.is_none_or(|l| l.0 != *id)) {
            for (seq, batch) in batches(&self.home(id)) {
                let d = batch_digest(&batch);
                let first = agreed.entry(seq).or_insert((d, batch));
                assert_eq!(first.0, d, "replica {id} at {seq}");
            }
        }
        let mut reference = Executor::new(ReplicaConfig::KEPT);
        let mut results = BTreeMap::new();
        let mut states = BTreeMap::from([(0, reference.state_digest())]);
        for (i, (seq, (_, batch))) in (1..).zip(&agreed) {
            assert_eq!(*seq, i, "a place nobody executed");
            for r in batch {
                if let Applied::Done(reports) = reference.apply(r, false) {
                    results.insert((r.client, r.client_seq), reports);
                }
            }
            states.insert(*seq, reference.state_digest());
        }
        for c in clients {
            for (n, (reports, _)) in c.accepted() {
                assert_eq!(Some(reports), results.get(&(c.id(), *n)));
            }
        }
        for (id, at, state) in ended {
            assert_eq!(states.get(&at), Some(&state), "replica {id} ends at {at}");
        }
    }
}

fn batches(home: &Path) -> Vec<(u64, Vec<sentinel_bft::msg::ClientRequest>)> {
    let files = std::fs::read_dir(home).unwrap().map(|e| e.unwrap().path());
    let audits = files.filter(|p| p.file_name().unwrap().to_string_lossy().starts_with("exec"));
    audits.flat_map(|p| read_audit(&p).unwrap()).collect()
}

fn wait(what: &str, mut f: impl FnMut() -> bool) {
    let start = Instant::now();
    while !f() {
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "waited for {what}"
        );
        thread::sleep(Duration::from_millis(5));
    }
}

/// Stops the nodes of correct replicas; where and in what state each ended.
fn end(nodes: Vec<(u32, Node)>) -> Vec<(u32, u64, [u8; 32])> {
    let last = |(id, n): (u32, Node)| {
        let r = n.stop().unwrap();
        (id, r.last_executed(), r.executor().state_digest())
    };
    nodes.into_iter().map(last).collect()
}

/// Every vote a stopped replica has cast can be answered for from its files.
/// What it only executed, on the commits of the others, need not be there.
fn votes_are_on_disk(r: &Replica, home: &Path) {
    let (_, memory) = Store::open(DirStorage::open(home).unwrap()).unwrap();
    assert!(r.stable_seq() == 0 || memory.stable.is_some());
    for v in r.votes() {
        let there = memory.kept.iter().any(|k| match (v.phase, k) {
            (Phase::Prepare, Kept::Accepted(p)) => {
                (p.header.seq, p.header.view, p.header.digest) == (v.seq, v.view, v.digest)
            }
            // A later certificate for the place takes over from an earlier.
            (Phase::Commit, Kept::Prepared { header: h, .. }) => {
                h.seq == v.seq && (h.view > v.view || (h.view, h.digest) == (v.view, v.digest))
            }
            _ => false,
        });
        // In a view it has left, a prepare that came to nothing binds nobody.
        let past = v.phase == Phase::Prepare && v.view < r.view();
        assert!(there || past, "replica {}: {v:?} is not on disk", r.id());
    }
}

#[test]
fn four_replicas_answer_and_all_can_start_again() {
    let (mut four, nodes) = Four::new("plain", None);
    let clients: Vec<_> = (0..2).map(|c| four.client(c, 100)).collect();
    let clients: Vec<Client> = clients.into_iter().map(|c| c.join().unwrap()).collect();
    assert!(clients.iter().all(|c| c.accepted().len() == 100));
    let mut before = Vec::new();
    for (id, n) in (0..).zip(nodes) {
        let r = n.stop().unwrap();
        votes_are_on_disk(&r, &four.home(id));
        before.push((id, r.last_executed(), r.executor().state_digest()));
    }
    let furthest = before.iter().map(|b| b.1).max().unwrap();
    four.check(before.clone(), &clients);
    // All of them again, from their files alone.
    let nodes: Vec<Node> = (0..4).map(|id| four.start(id, None)).collect();
    assert!(nodes.iter().all(|n| n.status().executed > 0));
    wait("all to be where the first was", || {
        nodes.iter().all(|n| n.status().executed >= furthest)
    });
    assert!(nodes.iter().all(|n| n.status().excluded.is_empty()));
    four.check(end((0..).zip(nodes).collect()), &clients);
}

/// What a client asked while nobody listened reaches each replica as soon as
/// their connection opens, all of it, long before it would ask again.
#[test]
fn a_client_that_came_first_is_answered() {
    let (mut four, nodes) = Four::new("early", None);
    for n in nodes {
        n.stop().unwrap();
    }
    let client = four.client_that_waits(0, 20, 600_000);
    thread::sleep(Duration::from_millis(300));
    let nodes: Vec<Node> = (0..4).map(|id| four.start(id, None)).collect();
    let client = client.join().unwrap();
    assert_eq!(client.accepted().len(), 20);
    four.check(end((0..).zip(nodes).collect()), &[client]);
}

#[test]
fn a_liar_is_excluded_while_a_correct_replica_stops_and_starts() {
    for (liar, b) in [
        (0, Behaviour::EquivocatingPrimary),
        (3, Behaviour::CorruptState),
    ] {
        let (mut four, nodes) = Four::new("liar", Some((liar, b)));
        let mut nodes: BTreeMap<u32, Node> = (0..).zip(nodes).collect();
        let clients: Vec<_> = (0..2).map(|c| four.client(c, 150)).collect();
        wait("something to happen", || nodes[&2].status().executed > 20);
        nodes.remove(&2).unwrap().stop().unwrap();
        thread::sleep(Duration::from_millis(100));
        nodes.insert(2, four.start(2, None));
        let clients: Vec<Client> = clients.into_iter().map(|c| c.join().unwrap()).collect();
        let correct = |id: &u32| *id != liar;
        wait("the liar's exclusion", || {
            let all = nodes.iter().filter(|(id, _)| correct(id));
            all.map(|(_, n)| n.status())
                .all(|s| s.excluded.contains(&liar))
        });
        nodes.remove(&liar).unwrap().stop().unwrap();
        for id in nodes.keys() {
            assert_eq!(nodes[id].status().excluded.len(), 1, "{b:?}");
            let bytes = std::fs::read(four.home(*id).join(format!("proof-{liar}.bin")));
            let proof = decode_proof(&bytes.unwrap()).unwrap();
            assert_eq!(verify_proof(&proof, &four.verifier), Ok(liar));
        }
        four.check(end(nodes.into_iter().collect()), &clients);
    }
}

type Answer<'a> = &'a dyn Fn(&[u8]) -> Vec<u8>;

/// The signed answer to a replica's question who this is.
fn hello(nonce: &[u8], to: u32, role: u8, id: u32, key: &Keypair) -> Vec<u8> {
    let mut body = tag::HELLO.to_vec();
    body.extend_from_slice(nonce);
    body.extend_from_slice(&to.to_le_bytes());
    body.push(role);
    body.extend_from_slice(&id.to_le_bytes());
    let mut e = Enc::default();
    e.u8(role);
    e.u32(id);
    e.raw(&key.sign(&body));
    e.0
}

/// Connects to replica 0 and answers as told; whether the connection is still
/// open after `patience`.
fn knock(
    addr: SocketAddr,
    answer: impl Fn(&[u8]) -> Vec<u8>,
    then: &[u8],
    patience: Duration,
) -> bool {
    let mut s = TcpStream::connect(addr).unwrap();
    let mut nonce = [0; 32];
    s.read_exact(&mut nonce).unwrap();
    s.write_all(&answer(&nonce)).unwrap();
    let _ = s.write_all(then);
    s.set_read_timeout(Some(patience)).unwrap();
    let start = Instant::now();
    let mut b = [0; 16];
    loop {
        match s.read(&mut b) {
            Ok(n) if n > 0 => {}
            Ok(_) => return false,
            Err(_) => return start.elapsed() >= patience * 3 / 4,
        }
    }
}

#[test]
fn strangers_and_malformed_input_are_turned_away() {
    let (four, nodes) = Four::new("door", None);
    let addr = four.addrs[0];
    let dir = four.folder.0.join("keys");
    let client = keys::secret(&dir, "client", 0).unwrap();
    let replica = keys::secret(&dir, "replica", 1).unwrap();
    let itself = keys::secret(&dir, "replica", 0).unwrap();
    let stranger = Keypair::derived("client", 1, 0);
    let ok = |n: &[u8]| hello(n, 0, 1, 0, &client);
    let stays = Duration::from_millis(400);
    assert!(knock(addr, ok, b"", stays), "a client may stay");
    // Returns as soon as the replica hangs up; a busy machine may take long.
    let let_in = |answer: Answer, then: &[u8]| knock(addr, answer, then, Duration::from_secs(20));
    let wrong: [(&str, Answer); 7] = [
        ("another key", &|n| hello(n, 0, 1, 0, &stranger)),
        ("an unknown client", &|n| hello(n, 0, 1, 9, &client)),
        ("an answer for another replica", &|n| {
            hello(n, 2, 1, 0, &client)
        }),
        ("an old answer", &|_| hello(&[7; 32], 0, 1, 0, &client)),
        ("a client as a replica", &|n| hello(n, 0, 0, 0, &client)),
        ("the replica itself", &|n| hello(n, 0, 0, 0, &itself)),
        ("a role that does not exist", &|n| {
            hello(n, 0, 2, 0, &client)
        }),
    ];
    for (what, answer) in wrong {
        assert!(!let_in(answer, b""), "{what} was let in");
    }
    // Frames from someone who is known.
    let status = |n: &[u8]| hello(n, 0, 0, 1, &replica);
    assert!(
        !let_in(&ok, &2_000u32.to_le_bytes()),
        "too long for a client"
    );
    assert!(
        !let_in(&ok, &[1, 0, 0, 0, 8]),
        "a client that asks for less than a whole message"
    );
    let mut fetch = vec![9, 0, 0, 0, 8];
    fetch.extend_from_slice(&1u64.to_le_bytes());
    assert!(!let_in(&ok, &fetch), "a client may not ask for a state");
    assert!(
        !let_in(&status, &u32::MAX.to_le_bytes()),
        "too long for a replica"
    );
    // They serve as before.
    let c = four.client(1, 20).join().unwrap();
    assert_eq!(c.accepted().len(), 20);
    four.check(end((0..).zip(nodes).collect()), &[c]);
}

#[test]
fn only_loopback_is_served() {
    let folder = Folder::new("loopback");
    let verifier = keys::create(&folder.0.join("keys"), 4, 1).unwrap();
    let at = |addrs: [&str; 4]| {
        let cfg = NodeConfig {
            replica: ReplicaConfig::for_processes(0, verifier.clone()),
            key: keys::secret(&folder.0.join("keys"), "replica", 0).unwrap(),
            addrs: addrs.map(|a| a.parse().unwrap()).to_vec(),
            dir: folder.0.join("replica0"),
            audit: None,
            liar: None,
        };
        Node::start(cfg, None).map(|n| n.stop().is_ok())
    };
    let (here, all, other) = ("127.0.0.1:0", "0.0.0.0:0", "192.0.2.1:9");
    assert!(at([all, here, here, here]).is_err());
    assert!(at([here, here, other, here]).is_err());
    assert!(at([here; 4]).unwrap());
}

#[test]
fn keys_are_new_each_time_and_kept_apart() {
    let folder = Folder::new("keys");
    let (a, b) = (folder.0.join("a"), folder.0.join("b"));
    let va = keys::create(&a, 4, 2).unwrap();
    keys::create(&b, 4, 2).unwrap();
    assert!(keys::create(&a, 4, 2).is_err(), "existing keys stay");
    for id in 0..4 {
        let (ka, kb) = (
            keys::secret(&a, "replica", id),
            keys::secret(&b, "replica", id),
        );
        let ka = ka.unwrap().public();
        assert_ne!(ka, kb.unwrap().public());
        assert_eq!(va.key(id), Some(&ka));
    }
    let members = std::fs::read_to_string(a.join("members.txt")).unwrap();
    let secret = std::fs::read_to_string(a.join("replica-0.key")).unwrap();
    assert!(!members.contains(secret.trim()));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(a.join("replica-0.key"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    std::fs::write(
        a.join("members.txt"),
        members.replace("replica 1 ", "replica 7 "),
    )
    .unwrap();
    assert!(keys::verifier(&a).is_err());
}
