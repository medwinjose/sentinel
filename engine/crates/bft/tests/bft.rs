//! Tests of the Byzantine-fault-tolerant ordering: signatures, proofs,
//! single replicas driven message by message, and short simulations of
//! every faulty behaviour.

use std::collections::BTreeMap;
use std::sync::Arc;

use sentinel_bft::crypto::{sha256, Keypair, Known};
use sentinel_bft::exec::Executor;
use sentinel_bft::msg::{
    batch_digest, CheckpointMsg, ClientRequest, Header, Msg, NewView, Phase, PreparedCert,
    Proposal, Reply, Status, ViewChange, Vote,
};
use sentinel_bft::proof::{verify_proof, Proof, Verifier};
use sentinel_bft::replica::{Dest, Replica, ReplicaConfig, Send};
use sentinel_bft::sim::{run, Behaviour, SimConfig};
use sentinel_gateway::protocol::{Request, SIDE_BID};

struct World {
    keys: Vec<Keypair>,
    clients: Vec<Keypair>,
    verifier: Verifier,
}

fn world(n: u32) -> World {
    let keys: Vec<Keypair> = (0..n).map(|i| Keypair::derived("replica", 7, i)).collect();
    let clients: Vec<Keypair> = (0..2).map(|c| Keypair::derived("client", 7, c)).collect();
    let verifier = Verifier::new(
        keys.iter().map(Keypair::public).collect(),
        clients
            .iter()
            .enumerate()
            .map(|(c, k)| (c as u32, k.public()))
            .collect::<BTreeMap<_, _>>(),
    );
    World {
        keys,
        clients,
        verifier,
    }
}

fn order(w: &World, client: u32, seq: u64) -> ClientRequest {
    ClientRequest::new(
        &w.clients[client as usize],
        client,
        seq,
        Request::NewOrder {
            cl_ord_id: seq,
            side: SIDE_BID,
            price: 100,
            quantity: 3,
        },
    )
}

fn proposal(w: &World, view: u64, seq: u64, batch: Vec<ClientRequest>) -> Proposal {
    let primary = (view % w.keys.len() as u64) as usize;
    Proposal {
        header: Header::new(&w.keys[primary], view, seq, batch_digest(&batch)),
        batch,
    }
}

fn replica(w: &World, id: u32) -> Replica {
    Replica::new(
        ReplicaConfig::new(id, w.verifier.clone()),
        w.keys[id as usize].clone(),
    )
}

fn votes_sent(out: &[Send], phase: Phase) -> usize {
    out.iter()
        .filter(|s| matches!(&s.msg, Msg::Vote(v) if v.phase == phase))
        .count()
}

// ------------------------------------------------------------------ crypto

#[test]
fn signatures_hold_and_any_change_breaks_them() {
    let w = world(4);
    let r = order(&w, 0, 1);
    assert!(w.verifier.request_ok(&r));
    let mut other = r.clone();
    other.client_seq = 2;
    assert!(!w.verifier.request_ok(&other));
    let mut wrong_client = r.clone();
    wrong_client.client = 1;
    assert!(!w.verifier.request_ok(&wrong_client));
    let h = Header::new(&w.keys[0], 0, 1, batch_digest(std::slice::from_ref(&r)));
    assert!(w.verifier.header_ok(&h));
    let h1 = Header::new(&w.keys[1], 0, 1, h.digest);
    assert!(!w.verifier.header_ok(&h1), "view 0's primary is replica 0");
    let v = Vote::new(&w.keys[2], Phase::Prepare, &h, 2);
    assert!(w.verifier.vote_ok(&v));
    let mut forged = v;
    forged.digest[0] ^= 1;
    assert!(!w.verifier.vote_ok(&forged));
    // SHA-256 of "abc" (FIPS 180-2 example).
    assert_eq!(
        sha256(&[b"abc"])[..4],
        [0xba, 0x78, 0x16, 0xbf],
        "SHA-256 test vector"
    );
}

/// What was remembered holds for one key, one message and one signature.
#[test]
fn a_remembered_signature_vouches_for_nothing_else() {
    let w = world(4);
    let known = Arc::new(Known::new(1_000));
    let (a, b) = (w.keys[0].public(), w.keys[1].public());
    let (a, b) = (a.remembering(&known), b.remembering(&known));
    let sig = w.keys[0].sign(b"one");
    let other = w.keys[0].sign(b"two");
    // What does not hold is not remembered, nor does asking twice help.
    for _ in 0..2 {
        assert!(!a.verify(b"two", &sig));
        assert!(!b.verify(b"one", &sig));
        assert!(!a.verify(b"one", &other));
    }
    assert!(known.is_empty());
    for _ in 0..3 {
        assert!(a.verify(b"one", &sig));
        assert_eq!(known.len(), 1);
        assert!(!a.verify(b"two", &sig), "another message");
        assert!(!b.verify(b"one", &sig), "another key");
        assert!(!a.verify(b"one", &other), "another signature");
    }
    assert_eq!(a, w.keys[0].public());
}

/// It keeps the last ones and forgets the older ones.
#[test]
fn the_memory_of_signatures_is_bounded() {
    let w = world(4);
    let most = 320;
    let known = Arc::new(Known::new(most));
    let key = w.keys[0].public().remembering(&known);
    let signed: Vec<_> = (0..4 * most as u64)
        .map(|i| (i.to_le_bytes(), w.keys[0].sign(&i.to_le_bytes())))
        .collect();
    for (m, sig) in &signed {
        assert!(key.verify(m, sig));
        assert!(known.len() <= most);
    }
    assert!(known.len() > most / 4, "{}", known.len());
    // The last ones are there, the older half of the memory included: asking
    // for them adds nothing.
    let before = known.len();
    for (m, sig) in &signed[signed.len() - most / 8..] {
        assert!(key.verify(m, sig));
        assert_eq!(known.len(), before);
    }
    // A forgotten one is checked again.
    assert!(key.verify(&signed[0].0, &signed[0].1));
}

/// Trying a message out fills the memory with every signature its replica
/// would check, and only with those that hold.
#[test]
fn what_was_tried_out_is_not_checked_again() {
    let w = world(4);
    let count = |m: &Msg| {
        let known = w.verifier.remembering(1_000);
        known.try_out(m);
        known.remembered()
    };
    let p = proposal(&w, 0, 1, vec![order(&w, 0, 1), order(&w, 1, 1)]);
    let vote = Vote::new(&w.keys[2], Phase::Prepare, &p.header, 2);
    assert_eq!(count(&Msg::Request(order(&w, 0, 1))), 1);
    assert_eq!(count(&Msg::PrePrepare(p.clone())), 3);
    assert_eq!(count(&Msg::Vote(vote)), 2);
    let c = |i: u32| CheckpointMsg::new(&w.keys[i as usize], 16, [1; 32], i);
    assert_eq!(count(&Msg::Checkpoint(c(1))), 1);
    assert_eq!(count(&Msg::Stable(vec![c(0), c(1), c(2)])), 3);
    let mut status = Status {
        replica: 3,
        view: 0,
        changing: false,
        last_exec: 0,
        stable_seq: 0,
        excluded: 0,
        sig: [0; 64],
    };
    assert_eq!(count(&Msg::Status(status)), 0);
    status.sign(&w.keys[3]);
    assert_eq!(count(&Msg::Status(status)), 1);
    let mut reply = Reply {
        client: 0,
        client_seq: 1,
        result: Vec::new(),
        replica: 2,
        sig: [0; 64],
    };
    reply.sign(&w.keys[2]);
    assert_eq!(count(&Msg::Reply(reply)), 1);
    let mut forged = vote;
    forged.sig[0] ^= 1;
    assert_eq!(count(&Msg::Vote(forged)), 0);
    assert_eq!(count(&Msg::FetchState { seq: 1 }), 0);
}

// ------------------------------------------------------------------ proofs

#[test]
fn conflicting_headers_convict_the_primary_and_only_for_one_slot() {
    let w = world(4);
    let a = Header::new(&w.keys[1], 1, 5, [1; 32]);
    let b = Header::new(&w.keys[1], 1, 5, [2; 32]);
    assert_eq!(
        verify_proof(&Proof::ConflictingHeaders(a, b), &w.verifier),
        Ok(1)
    );
    let same = Header::new(&w.keys[1], 1, 5, [1; 32]);
    assert!(verify_proof(&Proof::ConflictingHeaders(a, same), &w.verifier).is_err());
    let other_slot = Header::new(&w.keys[1], 1, 6, [2; 32]);
    assert!(
        verify_proof(&Proof::ConflictingHeaders(a, other_slot), &w.verifier).is_err(),
        "two headers of an honest primary for two slots are no evidence"
    );
    let other_view = Header::new(&w.keys[1], 5, 5, [2; 32]);
    assert!(verify_proof(&Proof::ConflictingHeaders(a, other_view), &w.verifier).is_err());
    let unsigned = Header { sig: [0; 64], ..b };
    assert!(verify_proof(&Proof::ConflictingHeaders(a, unsigned), &w.verifier).is_err());
}

#[test]
fn checkpoint_proofs_need_a_quorum_that_excludes_the_accused() {
    let w = world(4);
    let good = [3u8; 32];
    let bad = [4u8; 32];
    let cp = |r: u32, s: [u8; 32]| CheckpointMsg::new(&w.keys[r as usize], 16, s, r);
    let minority = cp(3, bad);
    let quorum = vec![cp(0, good), cp(1, good), cp(2, good)];
    let p = Proof::CheckpointMinority {
        minority,
        quorum: quorum.clone(),
    };
    assert_eq!(verify_proof(&p, &w.verifier), Ok(3));
    let small = Proof::CheckpointMinority {
        minority,
        quorum: quorum[..2].to_vec(),
    };
    assert!(
        verify_proof(&small, &w.verifier).is_err(),
        "f + 1 is not a quorum"
    );
    let repeated = Proof::CheckpointMinority {
        minority,
        quorum: vec![cp(0, good), cp(0, good), cp(1, good)],
    };
    assert!(verify_proof(&repeated, &w.verifier).is_err());
    let with_accused = Proof::CheckpointMinority {
        minority: cp(2, bad),
        quorum: quorum.clone(),
    };
    assert!(verify_proof(&with_accused, &w.verifier).is_err());
    assert_eq!(
        verify_proof(
            &Proof::ConflictingCheckpoints(cp(2, good), cp(2, bad)),
            &w.verifier
        ),
        Ok(2)
    );
    assert!(verify_proof(
        &Proof::ConflictingCheckpoints(cp(2, good), cp(1, bad)),
        &w.verifier
    )
    .is_err());
}

#[test]
fn forged_request_and_bad_embedding_proofs() {
    let w = world(4);
    let mut forged = order(&w, 0, 2);
    forged.client_seq = 9;
    let p = proposal(&w, 0, 1, vec![order(&w, 0, 1), forged]);
    assert_eq!(verify_proof(&Proof::ForgedRequest(p), &w.verifier), Ok(0));
    let honest = proposal(&w, 0, 1, vec![order(&w, 0, 1)]);
    assert!(verify_proof(&Proof::ForgedRequest(honest.clone()), &w.verifier).is_err());
    let mut v = Vote::new(&w.keys[2], Phase::Commit, &honest.header, 2);
    assert!(verify_proof(&Proof::BadEmbedding(v), &w.verifier).is_err());
    v.primary_sig[3] ^= 1;
    v.resign(&w.keys[2]);
    assert_eq!(verify_proof(&Proof::BadEmbedding(v), &w.verifier), Ok(2));
}

/// A view change from replica `r` for view 1, holding a certificate that
/// batch `p` (proposed in view 0 at sequence number 1) prepared.
fn view_change(w: &World, r: u32, p: &Proposal) -> ViewChange {
    let prepares = [1u32, 2]
        .iter()
        .map(|&b| Vote::new(&w.keys[b as usize], Phase::Prepare, &p.header, b))
        .collect();
    let mut vc = ViewChange {
        view: 1,
        replica: r,
        stable_seq: 0,
        stable_state: [0; 32],
        stable_cert: Vec::new(),
        prepared: vec![PreparedCert {
            header: p.header,
            batch: p.batch.clone(),
            prepares,
        }],
        sig: [0; 64],
    };
    vc.sign(&w.keys[r as usize]);
    vc
}

fn new_view(w: &World, vcs: Vec<ViewChange>, proposals: Vec<Proposal>) -> NewView {
    let mut nv = NewView {
        view: 1,
        replica: 1,
        view_changes: vcs,
        proposals,
        sig: [0; 64],
    };
    nv.sign(&w.keys[1]);
    nv
}

#[test]
fn a_new_view_must_carry_exactly_the_proposals_its_view_changes_determine() {
    let w = world(4);
    let prepared = proposal(&w, 0, 1, vec![order(&w, 0, 1)]);
    let vcs: Vec<ViewChange> = [0, 2, 3]
        .iter()
        .map(|&r| view_change(&w, r, &prepared))
        .collect();
    let carried = proposal(&w, 1, 1, prepared.batch.clone());
    let honest = new_view(&w, vcs.clone(), vec![carried.clone()]);
    assert_eq!(w.verifier.new_view_ok(&honest), Ok(()));
    let altered = proposal(&w, 1, 1, vec![]);
    let extra = proposal(&w, 1, 2, vec![]);
    for (what, proposals) in [
        ("an altered proposal", vec![altered]),
        ("an extra proposal", vec![carried.clone(), extra]),
        ("a missing proposal", vec![]),
    ] {
        let bad = new_view(&w, vcs.clone(), proposals);
        assert!(w.verifier.new_view_ok(&bad).is_err(), "{what}");
        assert_eq!(
            verify_proof(&Proof::BadNewView(Box::new(bad)), &w.verifier),
            Ok(1),
            "{what}"
        );
    }
    let too_few = new_view(&w, vcs[..2].to_vec(), vec![carried]);
    assert!(w.verifier.new_view_ok(&too_few).is_err());
    assert!(verify_proof(&Proof::BadNewView(Box::new(honest)), &w.verifier).is_err());
}

// ------------------------------------------------------------------ one replica

/// Replica 3 of four, given a proposal of the primary and a prepare from
/// replica 2: it prepares, then executes only with commits from three
/// distinct replicas.
/// As a process, a primary proposes one batch and gathers what comes until
/// that has been executed; its next batch holds all of it.
#[test]
fn a_process_orders_one_batch_at_a_time() {
    let w = world(4);
    let cfg = ReplicaConfig::for_processes(0, w.verifier.clone());
    let mut r = Replica::new(cfg, w.keys[0].clone());
    let proposed = |out: &[Send]| -> Vec<Proposal> {
        let p = out.iter().filter_map(|s| match (&s.to, &s.msg) {
            (Dest::Replica(1), Msg::PrePrepare(p)) => Some(p.clone()),
            _ => None,
        });
        p.collect()
    };
    let mut out = r.on_message(Dest::Client(0), Msg::Request(order(&w, 0, 1)), 1);
    for (client, seq) in (2..=80).map(|s| (0, s)).chain((1..=80).map(|s| (1, s))) {
        let m = Msg::Request(order(&w, client, seq));
        out.extend(r.on_message(Dest::Client(client), m, 2));
    }
    out.extend(r.on_tick(3));
    let first = proposed(&out);
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].batch.len(), 1);
    let mut out = Vec::new();
    for phase in [Phase::Prepare, Phase::Commit] {
        for i in 1..4 {
            let v = Vote::new(&w.keys[i as usize], phase, &first[0].header, i);
            out.extend(r.on_message(Dest::Replica(i), Msg::Vote(v), 4));
        }
    }
    out.extend(r.on_tick(5));
    assert_eq!(r.last_executed(), 1);
    let second = proposed(&out);
    assert_eq!(second.len(), 1);
    assert_eq!(second[0].batch.len(), 159);
}

#[test]
fn a_batch_executes_only_with_commits_of_distinct_replicas() {
    let w = world(4);
    let mut r = replica(&w, 3);
    let p = proposal(&w, 0, 1, vec![order(&w, 0, 1)]);
    let out = r.on_message(Dest::Replica(0), Msg::PrePrepare(p.clone()), 1);
    assert_eq!(
        votes_sent(&out, Phase::Prepare),
        3,
        "a prepare to each peer"
    );
    let prep = Vote::new(&w.keys[2], Phase::Prepare, &p.header, 2);
    let out = r.on_message(Dest::Replica(2), Msg::Vote(prep), 2);
    assert_eq!(votes_sent(&out, Phase::Commit), 3, "prepared: commits sent");
    let c1 = Vote::new(&w.keys[1], Phase::Commit, &p.header, 1);
    for t in 3..6 {
        r.on_message(Dest::Replica(1), Msg::Vote(c1), t);
    }
    assert_eq!(r.last_executed(), 0, "one replica's commit counted once");
    let c2 = Vote::new(&w.keys[2], Phase::Commit, &p.header, 2);
    let out = r.on_message(Dest::Replica(2), Msg::Vote(c2), 7);
    assert_eq!(r.last_executed(), 1);
    assert!(out
        .iter()
        .any(|s| s.to == Dest::Client(0) && matches!(s.msg, Msg::Reply(_))));
}

#[test]
fn a_vote_with_a_bad_signature_is_not_counted() {
    let w = world(4);
    let mut r = replica(&w, 3);
    let p = proposal(&w, 0, 1, vec![order(&w, 0, 1)]);
    r.on_message(Dest::Replica(0), Msg::PrePrepare(p.clone()), 1);
    let mut prep = Vote::new(&w.keys[1], Phase::Prepare, &p.header, 1);
    prep.sig[5] ^= 1;
    let out = r.on_message(Dest::Replica(1), Msg::Vote(prep), 2);
    assert_eq!(votes_sent(&out, Phase::Commit), 0);
    // A vote signed with another replica's key does not count either.
    let mut impostor = Vote::new(&w.keys[2], Phase::Prepare, &p.header, 2);
    impostor.replica = 1;
    impostor.resign(&w.keys[2]);
    let out = r.on_message(Dest::Replica(1), Msg::Vote(impostor), 3);
    assert_eq!(votes_sent(&out, Phase::Commit), 0);
    assert!(r.excluded().is_empty());
}

#[test]
fn a_forged_client_request_convicts_the_primary_and_is_not_prepared() {
    let w = world(4);
    let mut r = replica(&w, 2);
    let mut forged = order(&w, 1, 1);
    forged.request = Request::Cancel { cl_ord_id: 7 };
    let p = proposal(&w, 0, 1, vec![order(&w, 0, 1), forged]);
    let out = r.on_message(Dest::Replica(0), Msg::PrePrepare(p), 1);
    assert_eq!(votes_sent(&out, Phase::Prepare), 0);
    assert!(r.excluded().contains_key(&0));
    assert!(
        r.changing_view(),
        "it leaves the view of the convicted primary"
    );
    assert!(out.iter().any(|s| matches!(&s.msg, Msg::Proof(_))));
    assert!(out.iter().any(|s| matches!(&s.msg, Msg::ViewChange(_))));
}

#[test]
fn equivocation_seen_through_a_prepare_convicts_the_primary() {
    let w = world(4);
    let mut r = replica(&w, 3);
    let p = proposal(&w, 0, 1, vec![order(&w, 0, 1)]);
    r.on_message(Dest::Replica(0), Msg::PrePrepare(p), 1);
    let other = proposal(&w, 0, 1, vec![]);
    let prep = Vote::new(&w.keys[1], Phase::Prepare, &other.header, 1);
    r.on_message(Dest::Replica(1), Msg::Vote(prep), 2);
    assert!(matches!(
        r.excluded().get(&0),
        Some(Proof::ConflictingHeaders(..))
    ));
}

/// A replica that learns of a stable checkpoint above what it executed
/// fetches the state and installs it only if its digest matches, the reply
/// table included.
#[test]
fn state_transfer_checks_the_whole_state() {
    let w = world(4);
    let mut cfg = ReplicaConfig::new(3, w.verifier.clone());
    cfg.checkpoint_every = 2;
    let mut r = Replica::new(cfg, w.keys[3].clone());
    let mut reference = Executor::new(16);
    reference.apply(&order(&w, 0, 1), false);
    reference.apply(&order(&w, 0, 2), false);
    let bytes = reference.state_bytes();
    let d = sha256(&[&bytes]);
    let mut out = Vec::new();
    for i in 0..3u32 {
        let c = CheckpointMsg::new(&w.keys[i as usize], 2, d, i);
        out = r.on_message(Dest::Replica(i), Msg::Checkpoint(c), 1);
    }
    assert_eq!(r.stable_seq(), 2);
    assert!(out
        .iter()
        .any(|s| matches!(s.msg, Msg::FetchState { seq: 2 })));
    // The same matching state with one reply changed.
    let mut tampered = Executor::new(16);
    tampered.apply(&order(&w, 0, 1), false);
    let mut changed = order(&w, 0, 2);
    changed.request = Request::Cancel { cl_ord_id: 1 };
    tampered.apply(&changed, false);
    let mut altered = bytes.clone();
    let last = altered.len() - 1;
    altered[last] ^= 1;
    for bad in [altered, tampered.state_bytes()] {
        r.on_message(Dest::Replica(0), Msg::State { seq: 2, bytes: bad }, 2);
        assert_eq!(r.last_executed(), 0);
    }
    r.on_message(
        Dest::Replica(1),
        Msg::State {
            seq: 2,
            bytes: bytes.clone(),
        },
        3,
    );
    assert_eq!(r.last_executed(), 2);
    assert_eq!(r.executor().state_bytes(), bytes);
}

#[test]
fn the_state_encoding_round_trips() {
    let w = world(4);
    let mut e = Executor::new(4);
    for s in 1..=6 {
        e.apply(&order(&w, 0, s), false);
    }
    e.apply(&order(&w, 1, 1), false);
    let bytes = e.state_bytes();
    let back = Executor::from_state_bytes(&bytes, 4);
    assert!(back.is_some_and(|b| b.state_bytes() == bytes));
    assert!(Executor::from_state_bytes(&bytes[..bytes.len() - 1], 4).is_none());
}

// ------------------------------------------------------------------ simulations

fn short(seed: u64, n: u32, b: Behaviour) -> SimConfig {
    let mut cfg = SimConfig::new(seed, n, b);
    cfg.clients = 3;
    cfg.requests_per_client = 40;
    cfg
}

#[test]
fn every_behaviour_keeps_agreement_and_convicts_provable_faults() {
    for b in Behaviour::ALL {
        let r = run(short(11, 4, b));
        assert!(r.passed(), "{}: {:?}", b.name(), r.violations);
        assert_eq!(r.answered, r.requests, "{}", b.name());
        let faulty = b.faulty(4, 1);
        if b.provable() {
            assert!(
                !r.provable_faults.is_empty(),
                "{}: no provable fault reached a correct replica",
                b.name()
            );
            // A replica that signs two checkpoints can also be seen
            // against a stable quorum before both reach one replica.
            let kinds: &[&str] = match b {
                Behaviour::EquivocatingPrimary => &["conflicting headers"],
                Behaviour::ForgedRequest => &["forged request"],
                Behaviour::ForgedEmbedding => &["bad embedded signature"],
                Behaviour::CorruptState => &["checkpoint minority"],
                Behaviour::BadNewView => &["bad new view"],
                _ => &["conflicting checkpoints", "checkpoint minority"],
            };
            for (_, accused, k) in &r.exclusions {
                assert!(faulty.contains(accused), "{}", b.name());
                assert!(
                    kinds.contains(k),
                    "{}: {k} is not the proof of its fault",
                    b.name()
                );
            }
            assert_eq!(r.exclusions.len(), 3, "{}: every correct replica", b.name());
        } else {
            assert!(r.exclusions.is_empty(), "{}", b.name());
        }
    }
}

/// The replicas forget confirmed reports at the same request: their states
/// go on agreeing, through view changes and a wrong state.
#[test]
fn replicas_agree_when_clients_confirm_their_reports() {
    for b in [Behaviour::None, Behaviour::Silent, Behaviour::CorruptState] {
        let mut cfg = short(12, 4, b);
        cfg.confirm_every = 5;
        let r = run(cfg);
        assert!(r.passed(), "{}: {:?}", b.name(), r.violations);
        assert_eq!((r.answered, r.requests), (120, 120), "{}", b.name());
    }
}

#[test]
fn seven_replicas_tolerate_two_faulty_ones() {
    for b in [Behaviour::EquivocatingPrimary, Behaviour::CorruptState] {
        let r = run(short(3, 7, b));
        assert!(r.passed(), "{}: {:?}", b.name(), r.violations);
        assert_eq!(r.provable_faults.len(), 2, "{}", b.name());
        assert_eq!(r.exclusions.len(), 10, "{}: five correct x two", b.name());
    }
}

/// Remembering which signatures held changes nothing a replica says or does:
/// the same events in the same order, whatever the faulty one does, with
/// plenty of memory and with too little.
#[test]
fn remembered_signatures_change_no_run() {
    for b in Behaviour::ALL {
        let mut cfg = short(21, 4, b);
        let plain = run(cfg.clone());
        for remember in [64, 1 << 16] {
            cfg.remember = remember;
            let r = run(cfg.clone());
            assert_eq!(r.history_hash, plain.history_hash, "{}", b.name());
            assert_eq!(r.exclusions, plain.exclusions, "{}", b.name());
        }
    }
}

#[test]
fn a_run_replays_from_its_seed() {
    let a = run(short(5, 4, Behaviour::EquivocatingPrimary));
    let b = run(short(5, 4, Behaviour::EquivocatingPrimary));
    assert_eq!(a.history_hash, b.history_hash);
    let c = run(short(6, 4, Behaviour::EquivocatingPrimary));
    assert_ne!(a.history_hash, c.history_hash);
}

#[test]
fn a_silent_primary_is_replaced_by_a_view_change() {
    let r = run(short(2, 4, Behaviour::Silent).quiet(5));
    assert!(r.passed(), "{:?}", r.violations);
    assert!(r.max_view >= 1);
    assert!(r.all_new_view_ms.is_some());
}
