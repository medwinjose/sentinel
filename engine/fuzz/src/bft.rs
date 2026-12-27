//! What another replica, a client or a damaged file can hand to a replica of
//! the Byzantine-tolerant ordering.

use std::sync::OnceLock;

use sentinel_bft::client::Client;
use sentinel_bft::crypto::Keypair;
use sentinel_bft::exec::Executor;
use sentinel_bft::msg::{Msg, Vote};
use sentinel_bft::proof::{verify_proof, Verifier};
use sentinel_bft::replica::{Dest, Replica, ReplicaConfig, Send};
use sentinel_bft::store::{Kept, Memory, Store};
use sentinel_bft::wire::{decode, decode_proof};
use sentinel_gateway::protocol::Request;
use sentinel_gateway::storage::{MemStorage, Storage};

fn keys() -> &'static (Vec<Keypair>, Verifier) {
    static KEYS: OnceLock<(Vec<Keypair>, Verifier)> = OnceLock::new();
    KEYS.get_or_init(|| {
        let of = |kind, n| (0..n).map(move |i| Keypair::derived(kind, 3, i));
        let replicas: Vec<Keypair> = of("replica", 4).collect();
        let clients = (0..).zip(of("client", 2).map(|k| k.public())).collect();
        let public = replicas.iter().map(Keypair::public).collect();
        (replicas, Verifier::new(public, clients))
    })
}

/// What replica 0 remembers after a client's 40 requests, more than two
/// checkpoints.
fn experience() -> &'static Memory {
    static MEMORY: OnceLock<Memory> = OnceLock::new();
    MEMORY.get_or_init(|| {
        let (keys, verifier) = keys();
        let mut replicas: Vec<Replica> = (0..4)
            .map(|i| {
                let mut cfg = ReplicaConfig::new(i, verifier.clone());
                cfg.durable = true;
                Replica::new(cfg, keys[i as usize].clone())
            })
            .collect();
        let key = Keypair::derived("client", 3, 0);
        let mut client = Client::new(0, key, verifier.clone(), 1, 1_000, 40);
        let mut now = 0;
        while !client.done() {
            now += 1;
            let requests = client.poll(now, |n| Request::Cancel { cl_ord_id: n });
            let mut on_the_way: Vec<(Dest, Dest, Msg)> = Vec::new();
            for r in requests {
                let to_all = (0..4).map(|j| (Dest::Client(0), Dest::Replica(j)));
                on_the_way.extend(to_all.map(|(a, b)| (a, b, Msg::Request(r.clone()))));
            }
            for i in 0..4 {
                let sends = replicas[i as usize].on_tick(now);
                on_the_way.extend(sends.into_iter().map(|s| (Dest::Replica(i), s.to, s.msg)));
            }
            let mut next = 0;
            while let Some((from, to, msg)) = on_the_way.get(next).cloned() {
                next += 1;
                match (to, msg) {
                    (Dest::Client(_), Msg::Reply(r)) => {
                        client.on_reply(&r, now);
                    }
                    (Dest::Client(_), _) => {}
                    (Dest::Replica(j), msg) => {
                        let sends = replicas[j as usize].on_message(from, msg, now);
                        on_the_way.extend(sends.into_iter().map(|s| (to, s.to, s.msg)));
                    }
                }
            }
        }
        assert!(replicas[0].stable_seq() > 16 && replicas[0].last_executed() >= 40);
        replicas[0].memory().expect("a replica with a stable state")
    })
}

/// The first byte says what the rest is taken for.
pub fn wire(data: &[u8]) {
    let Some((&kind, bytes)) = data.split_first() else {
        return;
    };
    let (keys, verifier) = keys();
    match kind % 5 {
        0 => {
            let Ok(m) = decode(bytes) else {
                return;
            };
            assert_eq!(m.encode(), bytes, "a second encoding of {}", m.kind());
            // A replica takes it in, signed or not, and one that signs
            // whatever it is given takes in a signed one.
            let mut r = Replica::new(ReplicaConfig::new(0, verifier.clone()), keys[0].clone());
            // One that remembers which signatures held, of messages checked
            // before it sees them, says the same.
            let remembering = verifier.remembering(32);
            let cfg = ReplicaConfig::new(0, remembering.clone());
            let mut twin = Replica::new(cfg, keys[0].clone());
            let good = signed(m.clone(), keys);
            for (now, m) in (1..).zip([good.clone(), m, good]) {
                remembering.try_out(&m);
                let said = r.on_message(Dest::Replica(1), m.clone(), now);
                same(&said, &twin.on_message(Dest::Replica(1), m, now));
            }
            same(&r.on_tick(500), &twin.on_tick(500));
        }
        4 => {
            // The same to one that has executed and kept something, and
            // whose memory must be whole afterwards.
            let Ok(m) = decode(bytes) else {
                return;
            };
            let mut cfg = ReplicaConfig::new(0, verifier.clone());
            cfg.durable = true;
            let restored = Replica::restore(cfg, keys[0].clone(), experience().clone(), 0);
            let mut r = restored.expect("its own memory");
            let before = (r.last_executed(), r.stable_seq());
            if let Msg::Status(s) = &m {
                // Chance hardly ever makes a small number a huge one.
                let mut far = s.clone();
                far.stable_seq = !far.stable_seq;
                let _ = r.on_message(Dest::Replica(1), signed(Msg::Status(far), keys), 1);
            }
            let _ = r.on_message(Dest::Replica(1), signed(m, keys), 1);
            let _ = r.on_tick(500);
            assert!(r.last_executed() >= before.0 && r.stable_seq() >= before.1);
            // On disk are what it had and what it added, or, once it holds a
            // newer stable state, that.
            let mut disk = experience().clone();
            disk.kept.extend(r.take_kept());
            let renewed = r.memory();
            assert!(renewed.is_some() || r.stable_seq() > r.last_executed());
            for memory in renewed.into_iter().chain([disk]) {
                let cfg = ReplicaConfig::new(0, verifier.clone());
                let again = Replica::restore(cfg, keys[0].clone(), memory, 0);
                assert!(again.is_ok(), "a memory it cannot go on from");
            }
        }
        1 => {
            let Ok(p) = decode_proof(bytes) else {
                return;
            };
            let mut e = sentinel_bft::msg::Enc::default();
            p.encode(&mut e);
            assert_eq!(e.0, bytes, "a second encoding of a proof");
            let _ = verify_proof(&p, verifier);
        }
        2 => {
            if let Ok(m) = Memory::decode(bytes) {
                assert_eq!(m.encode(), bytes, "a second encoding of a memory");
                let cfg = ReplicaConfig::new(1, verifier.clone());
                let _ = Replica::restore(cfg, keys[1].clone(), m, 0);
            }
            if let Some(e) = Executor::from_state_bytes(bytes, 16) {
                assert_eq!(e.state_bytes(), bytes, "a second encoding of a state");
            }
        }
        _ => {
            let mut files = MemStorage::new();
            files.put("log-00000000000000000000.bin", bytes.to_vec());
            if let Ok((mut store, mut memory)) = Store::open(files) {
                // What it read is all there is, and what it adds comes after.
                let new = Kept::Leaving(u64::MAX);
                store.append(&[new.clone()]).expect("memory takes it");
                memory.kept.push(new);
                let left = store.into_files();
                assert_eq!(left.list().map(|l| l.len()).ok(), Some(1));
                let again = Store::open(left).map(|(_, m)| m);
                assert_eq!(again.ok(), Some(memory));
            }
        }
    }
}

/// Two replicas say the same.
fn same(a: &[Send], b: &[Send]) {
    let of = |s: &Send| (s.to, s.msg.encode());
    assert!(
        a.iter().map(of).eq(b.iter().map(of)),
        "the memory of signatures changes what a replica says"
    );
}

/// The message with the signature of the replica it names, if it exists.
fn signed(mut m: Msg, keys: &[Keypair]) -> Msg {
    let key = |id: u32| keys.get(id as usize);
    match &mut m {
        Msg::Vote(v) => {
            if let (Some(k), Some(p)) = (key(v.replica), key((v.view % 4) as u32)) {
                let h = sentinel_bft::msg::Header::new(p, v.view, v.seq, v.digest);
                let phase = v.phase;
                *v = Vote::new(k, phase, &h, v.replica);
            }
        }
        Msg::Checkpoint(c) => {
            if let Some(k) = key(c.replica) {
                *c = sentinel_bft::msg::CheckpointMsg::new(k, c.seq, c.state, c.replica);
            }
        }
        Msg::ViewChange(vc) => {
            if let Some(k) = key(vc.replica) {
                vc.sign(k);
            }
        }
        Msg::NewView(nv) => {
            if let Some(k) = key(nv.replica) {
                nv.sign(k);
            }
        }
        Msg::Status(s) => {
            if let Some(k) = key(s.replica) {
                s.sign(k);
            }
        }
        Msg::Stable(cert) => {
            for c in cert {
                if let Some(k) = key(c.replica) {
                    *c = sentinel_bft::msg::CheckpointMsg::new(k, c.seq, c.state, c.replica);
                }
            }
        }
        Msg::PrePrepare(p) => {
            let h = p.header;
            if let Some(k) = key((h.view % 4) as u32) {
                let d = sentinel_bft::msg::batch_digest(&p.batch);
                p.header = sentinel_bft::msg::Header::new(k, h.view, h.seq, d);
            }
        }
        _ => {}
    }
    m
}
