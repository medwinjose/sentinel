//! What a replica writes down, how it starts again, and what travels.

#![allow(clippy::unwrap_used)]

use std::io;
use std::sync::{Arc, Mutex};

use sentinel_bft::crypto::{sha256, Keypair};
use sentinel_bft::exec::Executor;
use sentinel_bft::msg::{CheckpointMsg, ClientRequest, Header, Msg, Phase, Proposal, Vote};
use sentinel_bft::proof::{proposals_for, Proof, Verifier};
use sentinel_bft::replica::{Dest, Replica, ReplicaConfig};
use sentinel_bft::sim::{run, Behaviour, Crash, Crashes, SimConfig};
use sentinel_bft::store::{Kept, Memory, Stable, Store};
use sentinel_bft::wire::decode;
use sentinel_gateway::protocol::Request;
use sentinel_gateway::storage::{MemStorage, Storage};

/// Files in memory that remember what they were after every operation.
#[derive(Default)]
struct Steps {
    files: MemStorage,
    after: Arc<Mutex<Vec<MemStorage>>>,
}

impl Steps {
    fn note(&mut self) {
        self.after.lock().unwrap().push(self.files.clone());
    }
}

impl Storage for Steps {
    fn list(&self) -> io::Result<Vec<String>> {
        self.files.list()
    }
    fn read(&self, name: &str) -> io::Result<Vec<u8>> {
        self.files.read(name)
    }
    fn append(&mut self, name: &str, bytes: &[u8]) -> io::Result<()> {
        self.files.append(name, bytes)?;
        self.note();
        Ok(())
    }
    fn sync(&mut self, name: &str) -> io::Result<()> {
        self.files.sync(name)?;
        self.note();
        Ok(())
    }
    fn truncate(&mut self, name: &str, len: u64) -> io::Result<()> {
        self.files.truncate(name, len)?;
        self.note();
        Ok(())
    }
    fn write_atomic(&mut self, name: &str, bytes: &[u8]) -> io::Result<()> {
        self.files.write_atomic(name, bytes)?;
        self.note();
        Ok(())
    }
    fn remove(&mut self, name: &str) -> io::Result<()> {
        self.files.remove(name)?;
        self.note();
        Ok(())
    }
}

fn header(seq: u64) -> Header {
    Header::new(
        &Keypair::derived("replica", 1, 0),
        0,
        seq,
        sha256(&[&seq.to_le_bytes()]),
    )
}

fn accepted(seq: u64) -> Kept {
    Kept::Accepted(Proposal {
        header: header(seq),
        batch: Vec::new(),
    })
}

fn stable(seq: u64) -> Stable {
    let state = vec![seq as u8; 100];
    let digest = sha256(&[&state]);
    let sign = |r| CheckpointMsg::new(&Keypair::derived("replica", 1, r), seq, digest, r);
    Stable {
        seq,
        digest,
        cert: (0..3).map(sign).collect(),
        state,
    }
}

/// Every kind of record.
fn kinds() -> Vec<Kept> {
    let key = Keypair::derived("replica", 1, 1);
    let vote = Vote::new(&key, Phase::Prepare, &header(3), 1);
    let lie = Proof::ConflictingHeaders(header(3), header(4));
    vec![
        accepted(3),
        Kept::Prepared {
            header: header(3),
            prepares: vec![vote, vote],
        },
        Kept::Leaving(7),
        Kept::Excluded(Box::new(lie)),
    ]
}

#[test]
fn a_store_gives_back_what_it_was_given() {
    let (mut s, m) = Store::open(MemStorage::new()).unwrap();
    assert_eq!(m, Memory::default());
    s.append(&kinds()[..2]).unwrap();
    s.append(&[]).unwrap();
    s.append(&kinds()[2..]).unwrap();
    let (mut s, m) = Store::open(s.into_files()).unwrap();
    assert_eq!(m.kept, kinds());
    let m = Memory {
        stable: Some(stable(16)),
        kept: vec![accepted(17)],
    };
    s.renew(&m).unwrap();
    assert_eq!(s.log_bytes(), 0);
    s.append(&[accepted(18)]).unwrap();
    assert_eq!(s.files().list().unwrap().len(), 2, "older files stay");
    let (s, back) = Store::open(s.into_files()).unwrap();
    assert_eq!(back.stable, m.stable);
    assert_eq!(back.kept, [accepted(17), accepted(18)]);
    assert_eq!(s.stable_seq(), 16);
}

/// After each operation on the files, with none, one or all of the bytes
/// not yet synced: what was there before the call or after it, and never
/// less than what an earlier call had finished.
#[test]
fn a_crash_at_any_operation_leaves_the_old_or_the_new() {
    let after = Arc::new(Mutex::new(Vec::new()));
    let files = Steps {
        files: MemStorage::new(),
        after: after.clone(),
    };
    let (mut s, mut now) = Store::open(files).unwrap();
    let mut images = 0;
    for step in 0..12u64 {
        let mut next = now.clone();
        if step % 4 == 3 {
            next.stable = Some(stable(step));
            next.kept = vec![accepted(step + 1)];
            s.renew(&next).unwrap();
        } else {
            let new = [accepted(2 * step + 20), Kept::Leaving(step)];
            next.kept.extend(new.clone());
            s.append(&new).unwrap();
        }
        for image in after.lock().unwrap().drain(..) {
            for keep in [0, 1, 50, usize::MAX] {
                let (mut again, got) = Store::open(image.crash(|_, _| keep)).unwrap();
                // A log holds the first of a call's records or both.
                let part = got.stable == now.stable
                    && got.kept.starts_with(&now.kept)
                    && next.kept.starts_with(&got.kept);
                assert!(got == next || part, "step {step}, {keep} bytes kept");
                // It goes on from there.
                again.append(&[Kept::Leaving(99)]).unwrap();
                let (_, more) = Store::open(again.into_files()).unwrap();
                assert_eq!(more.kept.last(), Some(&Kept::Leaving(99)));
                assert_eq!(more.kept.len(), got.kept.len() + 1);
                images += 1;
            }
        }
        now = next;
    }
    assert!(images > 100, "{images} images");
}

#[test]
fn damaged_files_are_refused_not_ignored() {
    let (mut s, _) = Store::open(MemStorage::new()).unwrap();
    let m = Memory {
        stable: Some(stable(16)),
        kept: kinds(),
    };
    s.renew(&m).unwrap();
    s.append(&[accepted(17), accepted(18)]).unwrap();
    let files = s.into_files();
    for name in files.list().unwrap() {
        let whole = files.read(&name).unwrap();
        for at in 0..whole.len() {
            let mut bytes = whole.clone();
            bytes[at] ^= 1 << (at % 8);
            let mut f = files.clone();
            f.put(&name, bytes);
            assert!(
                Store::open(f).is_err(),
                "{name}: a flip at {at} went unseen"
            );
        }
    }
    // A log without its generation.
    let mut f = files.clone();
    let generation = files
        .list()
        .unwrap()
        .into_iter()
        .find(|n| n.starts_with("gen-"));
    f.remove(&generation.unwrap()).unwrap();
    assert!(Store::open(f).is_err());
}

/// A run in which a replica is stopped for so long that it comes back more
/// than four windows of batches behind.
fn long_away() -> SimConfig {
    let mut cfg = SimConfig::short(3, 4, Behaviour::None);
    cfg.requests_per_client = 300;
    cfg.crashing(Crashes {
        at_write: 60,
        what: Crash::Kept,
        all: false,
        down_ms: 2_000,
    })
}

#[test]
fn a_replica_far_behind_catches_up() {
    let cfg = long_away();
    let r = run(cfg.clone());
    assert!(r.executed > 8 * cfg.log_window, "{}", r.executed);
    // It was back before the last requests were answered.
    let when = (r.restarts, r.done_after_ms, r.end_ms);
    assert!(r.restarts == 1 && r.done_after_ms > Some(2_300), "{when:?}");
    assert!(r.passed(), "{:?}", r.violations);
    assert_eq!(r.behind, 0, "of {}", r.executed);
    assert!(r.state_transfers > 0);
}

/// Replica `id` of the simulation with this seed, started from `memory`.
fn restored(seed: u64, id: u32, memory: Memory) -> Result<Replica, &'static str> {
    let public = |kind, i| Keypair::derived(kind, seed, i).public();
    let replicas = (0..4).map(|i| public("replica", i)).collect();
    let clients = (0..2).map(|i| (i, public("client", i))).collect();
    let mut cfg = ReplicaConfig::new(id, Verifier::new(replicas, clients));
    cfg.durable = true;
    cfg.pipeline = 64;
    Replica::restore(cfg, Keypair::derived("replica", seed, id), memory, 0)
}

fn request(seed: u64) -> Msg {
    let key = Keypair::derived("client", seed, 0);
    let request = Request::Cancel { cl_ord_id: 9 };
    Msg::Request(ClientRequest::new(&key, 0, 1, request))
}

#[test]
fn a_view_left_stays_left_after_a_restart() {
    let mut r = restored(1, 2, Memory::default()).unwrap();
    r.on_message(Dest::Client(0), request(1), 0);
    r.on_tick(1_000);
    assert_eq!(r.view(), 1, "the primary of view 0 was not given up");
    // From all it knows, as at a checkpoint, and from its records alone.
    let whole = r.memory().unwrap();
    let records = Memory {
        stable: None,
        kept: r.take_kept(),
    };
    for memory in [whole, records] {
        let mut r = restored(1, 2, memory).unwrap();
        assert_eq!(r.view(), 1);
        let Msg::Request(q) = request(1) else {
            return;
        };
        let batch = vec![q];
        let digest = sentinel_bft::msg::batch_digest(&batch);
        let header = Header::new(&Keypair::derived("replica", 1, 0), 0, 1, digest);
        let p = Msg::PrePrepare(Proposal { header, batch });
        let mut said = r.on_message(Dest::Replica(0), p, 1);
        said.extend(r.on_tick(100));
        let kinds: Vec<_> = said.iter().map(|s| s.msg.kind()).collect();
        assert!(kinds.contains(&"view-change"), "{kinds:?}");
        assert!(!kinds.contains(&"prepare"), "{kinds:?}");
    }
}

/// A write can be cut off after the record of a new view, before those of
/// the proposals in it. Its primary has signed them all the same.
#[test]
fn the_numbers_in_a_new_view_are_not_given_out_again() {
    let mut seen = 0;
    for seed in 1..=6 {
        let mut cfg = SimConfig::short(seed, 4, Behaviour::EquivocatingPrimary);
        cfg.durable = true;
        let r = run(cfg);
        for bytes in r.samples.get("new-view").into_iter().flatten() {
            let Msg::NewView(nv) = decode(bytes).unwrap() else {
                continue;
            };
            let Some(last) = proposals_for(&nv.view_changes).1.last().map(|p| p.0) else {
                continue;
            };
            seen += 1;
            let kept = vec![Kept::Leaving(nv.view), Kept::Entered(nv.clone())];
            let memory = Memory { stable: None, kept };
            let mut r = restored(seed, nv.replica, memory).unwrap();
            let said = r.on_message(Dest::Client(0), request(seed), 1);
            let numbers = said.iter().filter_map(|s| match &s.msg {
                Msg::PrePrepare(p) => Some(p.header.seq),
                _ => None,
            });
            let numbers: Vec<u64> = numbers.collect();
            assert!(!numbers.is_empty(), "nothing was proposed");
            assert!(numbers.iter().all(|n| *n > last), "{numbers:?} <= {last}");
        }
    }
    assert!(seen > 0);
}

/// A checkpoint of the state no request has changed, signed by `who`.
fn signed(seq: u64, who: &[u32]) -> (Vec<CheckpointMsg>, Vec<u8>) {
    let state = Executor::new(16).state_bytes();
    let sign = |r: &u32| {
        let key = Keypair::derived("replica", 1, *r);
        CheckpointMsg::new(&key, seq, sha256(&[&state]), *r)
    };
    (who.iter().map(sign).collect(), state)
}

#[test]
fn a_certificate_is_checked_as_a_whole() {
    let after = |cert: Vec<CheckpointMsg>| {
        let mut r = restored(1, 3, Memory::default()).unwrap();
        r.on_message(Dest::Replica(0), Msg::Stable(cert), 1);
        r.stable_seq()
    };
    let (good, _) = signed(4_000, &[0, 1, 2]);
    assert_eq!(after(good.clone()), 4_000);
    assert_eq!(after(Vec::new()), 0);
    assert_eq!(after(signed(4_000, &[0, 1]).0), 0, "two signers");
    assert_eq!(after(signed(4_000, &[0, 1, 1]).0), 0, "one signs twice");
    let mut wrong = good.clone();
    wrong[2].seq = 4_016;
    assert_eq!(after(wrong), 0, "another place");
    let mut wrong = good.clone();
    wrong[2].state[0] ^= 1;
    assert_eq!(after(wrong), 0, "another state");
    let mut wrong = good;
    wrong[2].sig[0] ^= 1;
    assert_eq!(after(wrong), 0, "a bad signature");
}

#[test]
fn a_state_that_is_not_the_checkpoints_is_refused() {
    let (cert, state) = signed(16, &[0, 1, 2]);
    let mut stable = Stable {
        seq: 16,
        digest: cert[0].state,
        cert,
        state,
    };
    let start = |stable: &Stable| {
        let stable = Some(stable.clone());
        let kept = Vec::new();
        restored(1, 3, Memory { stable, kept }).map(|r| r.last_executed())
    };
    assert_eq!(start(&stable), Ok(16));
    // A state that decodes, but another one.
    let mut other = Executor::new(16);
    let Msg::Request(q) = request(1) else {
        return;
    };
    other.apply(&q, false);
    stable.state = other.state_bytes();
    assert!(start(&stable).is_err());
}

/// The messages of runs with every behaviour, proofs included, and of one
/// in which a replica needs a state.
fn samples() -> Vec<Vec<u8>> {
    let mut all = Vec::new();
    let r = run(long_away());
    assert!(r.passed(), "{:?}", r.violations);
    all.extend(r.samples.into_values().flatten());
    for b in Behaviour::ALL {
        let mut cfg = SimConfig::short(3, 4, b);
        cfg.durable = true;
        let r = run(cfg);
        assert!(r.passed(), "{b:?}: {:?}", r.violations);
        all.extend(r.samples.into_values().flatten());
    }
    all
}

#[test]
fn only_what_was_encoded_decodes() {
    let all = samples();
    let mut kinds = std::collections::BTreeSet::new();
    let mut altered = 0;
    for bytes in &all {
        let m = decode(bytes).unwrap();
        kinds.insert(m.kind());
        assert_eq!(&m.encode(), bytes);
        let mut longer = bytes.clone();
        longer.push(0);
        assert!(decode(&longer).is_err(), "{}: a byte too many", m.kind());
        // Each place in short messages, some in long ones.
        for at in (0..bytes.len()).step_by(1 + bytes.len() / 400) {
            assert!(decode(&bytes[..at]).is_err(), "{}: cut at {at}", m.kind());
            for new in [0, 1, 0xff, bytes[at] ^ 0x80] {
                let mut other = bytes.clone();
                other[at] = new;
                if let Ok(m) = decode(&other) {
                    assert_eq!(m.encode(), other, "{} has two encodings", m.kind());
                    altered += u32::from(other != *bytes);
                }
            }
        }
    }
    assert_eq!(kinds.len(), 13, "{kinds:?}");
    assert!(altered > 1_000);
}

/// A run in which replicas write to their disks sends what one without
/// disks sends.
#[test]
fn writing_changes_nothing_that_is_said() {
    let cfg = SimConfig::short(5, 4, Behaviour::EquivocatingPrimary);
    let mut durable = cfg.clone();
    durable.durable = true;
    let (a, b) = (run(cfg), run(durable));
    assert!(b.passed(), "{:?}", b.violations);
    assert!(b.writes > 50);
    assert_eq!(a.history_hash, b.history_hash);
}

/// A replica is stopped at each of its run's writes, in each way.
#[test]
fn a_replica_started_again_never_contradicts_itself() {
    let mut runs = Vec::new();
    for b in [Behaviour::None, Behaviour::EquivocatingPrimary] {
        let mut cfg = SimConfig::short(1, 4, b);
        cfg.requests_per_client = 8;
        cfg.durable = true;
        let writes = run(cfg.clone()).writes;
        // All of them after the liar was excluded.
        runs.push(cfg.clone().crashing(Crashes {
            at_write: writes,
            what: Crash::Kept,
            all: true,
            down_ms: 150,
        }));
        for at_write in 1..=writes {
            // The full set is `bft_restarts`; here each write once.
            let what = [Crash::Lost, Crash::Kept, Crash::Said][at_write as usize % 3];
            runs.push(cfg.clone().crashing(Crashes {
                at_write,
                what,
                all: at_write % 4 == 0,
                down_ms: 150,
            }));
        }
    }
    let half = runs.len().div_ceil(4);
    std::thread::scope(|s| {
        for part in runs.chunks(half) {
            s.spawn(move || {
                for cfg in part {
                    let r = run(cfg.clone());
                    assert!(r.passed(), "{:?}: {:?}", cfg.crashes, r.violations);
                    assert!(r.restarts > 0, "{:?}", cfg.crashes);
                }
            });
        }
    });
}
