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
use sentinel_bft::proof::{proposals_for, verify_proof, Proof, Verifier};
use sentinel_bft::replica::{Dest, Replica, ReplicaConfig, Send};
use sentinel_bft::sim::{run, Behaviour, SimConfig};
use sentinel_bft::store::Memory;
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

/// A replica that asks for a view can only name batches that 2f backups
/// prepared. Otherwise a liar could make the next view order a batch of its
/// own where another one was executed.
#[test]
fn a_view_change_holds_only_certificates_that_prove_what_they_say() {
    let w = world(4);
    let p = proposal(&w, 0, 1, vec![order(&w, 0, 1)]);
    let other = proposal(&w, 0, 1, vec![order(&w, 1, 1)]);
    let prepare =
        |r: u32, p: &Proposal| Vote::new(&w.keys[r as usize], Phase::Prepare, &p.header, r);
    let good = view_change(&w, 3, &p);
    assert_eq!(w.verifier.view_change_ok(&good), Ok(()));
    let honest: Vec<ViewChange> = [0, 2].iter().map(|&r| view_change(&w, r, &p)).collect();
    let refused = |what: &str, change: &dyn Fn(&mut ViewChange)| {
        let mut vc = good.clone();
        change(&mut vc);
        vc.sign(&w.keys[3]);
        assert!(w.verifier.view_change_ok(&vc).is_err(), "{what}");
        // A new view that rests on it convicts the primary that signed it.
        let mut vcs = honest.clone();
        vcs.push(vc);
        let nv = new_view(&w, vcs, vec![proposal(&w, 1, 1, p.batch.clone())]);
        let proof = Proof::BadNewView(Box::new(nv));
        assert_eq!(verify_proof(&proof, &w.verifier), Ok(1), "{what}");
    };
    refused("one prepare", &|vc| vc.prepared[0].prepares.truncate(1));
    refused("one backup twice", &|vc| {
        vc.prepared[0].prepares = vec![prepare(2, &p), prepare(2, &p)];
    });
    refused("the primary as a backup", &|vc| {
        vc.prepared[0].prepares = vec![prepare(0, &p), prepare(2, &p)];
    });
    refused("a prepare for another batch", &|vc| {
        vc.prepared[0].prepares = vec![prepare(1, &other), prepare(2, &p)];
    });
    refused("commits for prepares", &|vc| {
        for v in &mut vc.prepared[0].prepares {
            *v = Vote::new(
                &w.keys[v.replica as usize],
                Phase::Commit,
                &p.header,
                v.replica,
            );
        }
    });
    refused("a prepare signed by another", &|vc| {
        vc.prepared[0].prepares[0] = Vote::new(&w.keys[3], Phase::Prepare, &p.header, 1);
    });
    refused("another batch", &|vc| {
        vc.prepared[0].batch = other.batch.clone()
    });
    refused("a header its primary did not sign", &|vc| {
        let batch = other.batch.clone();
        let header = Header::new(&w.keys[3], 0, 1, batch_digest(&batch));
        let forged = Proposal { header, batch };
        vc.prepared[0] = view_change(&w, 3, &forged).prepared[0].clone();
    });
    refused("two certificates for one number", &|vc| {
        let c = vc.prepared[0].clone();
        vc.prepared.push(c);
    });
    refused("a certificate of the view asked for", &|vc| {
        let p = proposal(&w, 1, 1, vec![]);
        let prepares = vec![prepare(2, &p), prepare(3, &p)];
        vc.prepared = vec![PreparedCert {
            header: p.header,
            batch: p.batch,
            prepares,
        }];
    });
}

/// The newest checkpoint named counts: below it everything is decided, and a
/// new view that filled those numbers again could decide them otherwise.
#[test]
fn a_new_view_starts_above_the_newest_checkpoint_its_view_changes_show() {
    let w = world(4);
    let state = sha256(&[b"the state after sixteen"]);
    let mut ahead = view_change(&w, 0, &proposal(&w, 0, 17, vec![order(&w, 0, 1)]));
    ahead.stable_seq = 16;
    ahead.stable_state = state;
    ahead.stable_cert = (0..3)
        .map(|r| CheckpointMsg::new(&w.keys[r as usize], 16, state, r))
        .collect();
    ahead.sign(&w.keys[0]);
    let p = proposal(&w, 0, 1, vec![order(&w, 1, 1)]);
    let mut vcs = vec![view_change(&w, 2, &p), ahead, view_change(&w, 3, &p)];
    for _ in 0..3 {
        vcs.rotate_left(1);
        let (from, proposals) = proposals_for(&vcs);
        assert_eq!(from, 16);
        let numbers: Vec<u64> = proposals.iter().map(|p| p.0).collect();
        assert_eq!(numbers, [17]);
        let batch = proposals[0].2.clone();
        let nv = new_view(&w, vcs.clone(), vec![proposal(&w, 1, 17, batch)]);
        assert_eq!(w.verifier.new_view_ok(&nv), Ok(()));
    }
}

/// A later view can order another batch at a number only if the earlier one
/// was not executed, so the certificate of the later view counts.
#[test]
fn a_new_view_takes_the_batch_prepared_in_the_latest_view() {
    let w = world(4);
    let early = proposal(&w, 0, 1, vec![order(&w, 0, 1)]);
    let late = proposal(&w, 1, 1, vec![order(&w, 1, 1)]);
    let mut vcs = vec![
        view_change(&w, 0, &early),
        view_change(&w, 2, &late),
        view_change(&w, 3, &early),
    ];
    for _ in 0..3 {
        vcs.rotate_left(1);
        let (_, proposals) = proposals_for(&vcs);
        assert_eq!(proposals.len(), 1);
        assert_eq!(proposals[0].1, late.header.digest);
    }
}

// ------------------------------------------------------------------ one replica

/// Two new views of one primary for one view could order different batches at
/// one number. A view change that comes late is answered with the first.
#[test]
fn a_primary_signs_one_new_view_for_a_view_also_after_a_restart() {
    let w = world(4);
    let p = proposal(&w, 0, 1, vec![order(&w, 0, 1)]);
    let mut cfg = ReplicaConfig::new(1, w.verifier.clone());
    cfg.durable = true;
    let mut r = Replica::new(cfg.clone(), w.keys[1].clone());
    let mut kept = Vec::new();
    let mut signed: Vec<NewView> = Vec::new();
    let mut ask = |r: &mut Replica, from: u32, now: u64| {
        let vc = Msg::ViewChange(Box::new(view_change(&w, from, &p)));
        for s in r.on_message(Dest::Replica(from), vc, now) {
            if let Msg::NewView(nv) = s.msg {
                signed.push(*nv);
            }
        }
        signed.len()
    };
    assert_eq!(ask(&mut r, 0, 1), 0, "one asks");
    assert!(ask(&mut r, 2, 2) > 0, "two ask, and the primary joins them");
    kept.extend(r.take_kept());
    for (t, from) in [3, 0, 2, 3].into_iter().enumerate() {
        ask(&mut r, from, 3 + t as u64);
    }
    let memory = Memory { stable: None, kept };
    let mut again = Replica::restore(cfg, w.keys[1].clone(), memory, 10).unwrap();
    for (t, from) in [3, 0, 2, 3].into_iter().enumerate() {
        ask(&mut again, from, 11 + t as u64);
    }
    assert!(signed.iter().all(|nv| *nv == signed[0]), "two new views");
}

/// A backup that restarts after it accepted a batch counts its own vote for
/// it, as it did before, and can send that vote again.
#[test]
fn a_backup_still_has_its_vote_after_a_restart() {
    let w = world(4);
    let p = proposal(&w, 0, 1, vec![order(&w, 0, 1)]);
    let mut cfg = ReplicaConfig::new(3, w.verifier.clone());
    cfg.durable = true;
    let mut r = Replica::new(cfg.clone(), w.keys[3].clone());
    r.on_message(Dest::Replica(0), Msg::PrePrepare(p.clone()), 1);
    let before: Vec<Vote> = r.votes().copied().collect();
    assert_eq!(before.len(), 1);
    let memory = Memory {
        stable: None,
        kept: r.take_kept(),
    };
    let mut again = Replica::restore(cfg, w.keys[3].clone(), memory, 2).unwrap();
    assert_eq!(again.votes().copied().collect::<Vec<_>>(), before);
    let other = Vote::new(&w.keys[2], Phase::Prepare, &p.header, 2);
    let out = again.on_message(Dest::Replica(2), Msg::Vote(other), 3);
    assert_eq!(votes_sent(&out, Phase::Commit), 3, "its own and one more");
}

/// A primary can start a view below its own checkpoint, and restart from files
/// older than that checkpoint. It has signed every number of the new view all
/// the same, and gives none of them out again.
#[test]
fn a_new_view_is_kept_whole_even_below_the_primarys_checkpoint() {
    let w = world(4);
    let p = proposal(&w, 0, 1, vec![order(&w, 0, 1)]);
    let mut cfg = ReplicaConfig::new(1, w.verifier.clone());
    cfg.durable = true;
    let mut r = Replica::new(cfg.clone(), w.keys[1].clone());
    r.on_message(Dest::Client(0), Msg::Request(order(&w, 0, 1)), 1);
    let late = 2 + cfg.view_timeout_ms;
    r.on_tick(late);
    assert!(r.changing_view(), "nothing was ordered in time");
    let state = sha256(&[b"a state it does not have"]);
    let cert: Vec<CheckpointMsg> = [0, 2, 3]
        .map(|i| CheckpointMsg::new(&w.keys[i as usize], 16, state, i))
        .to_vec();
    r.on_message(Dest::Replica(0), Msg::Stable(cert), late);
    assert_eq!(r.stable_seq(), 16);
    assert!(r.memory().is_none(), "its files still start before it");
    for from in [0, 2] {
        let vc = Msg::ViewChange(Box::new(view_change(&w, from, &p)));
        r.on_message(Dest::Replica(from), vc, late);
    }
    assert!(!r.changing_view() && r.is_primary(), "it leads view 1");
    let memory = Memory {
        stable: None,
        kept: r.take_kept(),
    };
    let mut again = Replica::restore(cfg, w.keys[1].clone(), memory, late).unwrap();
    assert_eq!(again.stable_seq(), 0);
    let request = Msg::Request(order(&w, 1, 1));
    let mut out = again.on_message(Dest::Client(1), request, late + 1);
    out.extend(again.on_tick(late + 2));
    let mut given: BTreeMap<u64, Vec<Header>> = BTreeMap::new();
    for m in &out {
        if let Msg::PrePrepare(p) = &m.msg {
            given.entry(p.header.seq).or_default().push(p.header);
        }
    }
    // It sends the batch of the new view again, and the new request after it.
    let carried = Header::new(&w.keys[1], 1, 1, p.header.digest);
    assert!(given[&1].iter().all(|h| *h == carried), "{given:?}");
    let next = given[&2][0];
    assert!(given[&2].iter().all(|h| *h == next && *h != carried));
    assert_eq!(given.len(), 2, "{given:?}");
}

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

/// Replica 3 of four, given a proposal of the primary and a prepare from
/// replica 2: it prepares, then executes only with commits from three
/// distinct replicas.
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

#[test]
fn a_vote_of_an_excluded_replica_is_not_counted() {
    let w = world(4);
    let mut r = replica(&w, 3);
    let two = [[1; 32], [2; 32]].map(|d| Header::new(&w.keys[1], 1, 5, d));
    let proof = Proof::ConflictingHeaders(two[0], two[1]);
    r.on_message(Dest::Replica(2), Msg::Proof(Box::new(proof)), 1);
    assert!(r.excluded().contains_key(&1));
    let p = proposal(&w, 0, 1, vec![order(&w, 0, 1)]);
    r.on_message(Dest::Replica(0), Msg::PrePrepare(p.clone()), 2);
    for (from, sent) in [(1, 0), (2, 3)] {
        let v = Vote::new(&w.keys[from as usize], Phase::Prepare, &p.header, from);
        let out = r.on_message(Dest::Replica(from), Msg::Vote(v), 3);
        assert_eq!(votes_sent(&out, Phase::Commit), sent, "vote of {from}");
    }
}

#[test]
fn a_vote_too_far_ahead_is_not_kept() {
    let w = world(4);
    let mut r = replica(&w, 3);
    let far = ReplicaConfig::new(3, w.verifier.clone()).window + 1;
    let p = proposal(&w, 0, far, vec![order(&w, 0, 1)]);
    let v = Vote::new(&w.keys[2], Phase::Prepare, &p.header, 2);
    r.on_message(Dest::Replica(2), Msg::Vote(v), 1);
    // The window moves over it: the vote has to come again to count.
    let cert = [0, 1, 2]
        .map(|i| CheckpointMsg::new(&w.keys[i as usize], 16, [9; 32], i))
        .to_vec();
    r.on_message(Dest::Replica(0), Msg::Stable(cert), 2);
    assert_eq!(r.stable_seq(), 16);
    let out = r.on_message(Dest::Replica(0), Msg::PrePrepare(p), 3);
    assert_eq!(votes_sent(&out, Phase::Prepare), 3);
    assert_eq!(votes_sent(&out, Phase::Commit), 0);
    let out = r.on_message(Dest::Replica(2), Msg::Vote(v), 4);
    assert_eq!(votes_sent(&out, Phase::Commit), 3);
}

/// A view change that shows nothing prepared.
fn plain_view_change(w: &World, replica: u32, view: u64) -> Msg {
    let mut vc = ViewChange {
        view,
        replica,
        stable_seq: 0,
        stable_state: [0; 32],
        stable_cert: Vec::new(),
        prepared: Vec::new(),
        sig: [0; 64],
    };
    vc.sign(&w.keys[replica as usize]);
    Msg::ViewChange(Box::new(vc))
}

/// Everything here is signed correctly and proves nothing against its
/// sender, so a limit is the only defence.
#[test]
fn one_replica_cannot_fill_the_memory_of_another() {
    let w = world(4);
    let vote = |view, seq| {
        let h = Header::new(&w.keys[1], view, seq, [1; 32]);
        Msg::Vote(Vote::new(&w.keys[1], Phase::Commit, &h, 1))
    };
    // Each kind of message, and how many items it may leave at most: the
    // views 1, 5, 9 and 13 are the sender's.
    type Make<'a> = Box<dyn Fn(u64) -> Msg + 'a>;
    let kinds: [(&str, usize, Make); 5] = [
        ("votes for any number", 2 * 64, Box::new(|i| vote(1, i))),
        (
            "votes for any view",
            2 * 4,
            Box::new(|i| vote(1 + 4 * i, 1)),
        ),
        (
            "view changes",
            1,
            Box::new(|i| plain_view_change(&w, 1, 2 + i)),
        ),
        (
            "batches for any view",
            4 + 4 + 2,
            Box::new(|i| {
                Msg::PrePrepare(proposal(&w, 1 + 4 * i, 1, vec![order(&w, 0, 1 + i % 2)]))
            }),
        ),
        (
            "requests far ahead",
            3 * 64,
            Box::new(|i| Msg::PrePrepare(proposal(&w, 1, i, vec![order(&w, 0, 1_000 + i)]))),
        ),
    ];
    for (what, most, make) in kinds {
        let mut r = replica(&w, 3);
        for i in 0..600 {
            r.on_message(Dest::Replica(1), make(i), 1);
        }
        assert!(r.held() > 0, "{what}: nothing kept");
        assert!(r.held() <= most, "{what}: {} kept", r.held());
        assert!(r.excluded().is_empty(), "{what}");
    }
}

/// Requests that were checked and never executed are forgotten two
/// checkpoints later.
#[test]
fn checked_requests_are_forgotten_with_the_checkpoints() {
    let w = world(4);
    let mut r = replica(&w, 3);
    for k in 0..8u64 {
        for i in 1..=16 {
            let seq = 16 * k + i;
            let p = proposal(&w, 1, seq, vec![order(&w, 0, 1_000 + seq)]);
            r.on_message(Dest::Replica(1), Msg::PrePrepare(p), 1);
        }
        let cert = [0, 1, 2]
            .map(|i| CheckpointMsg::new(&w.keys[i as usize], 16 * (k + 1), [9; 32], i))
            .to_vec();
        r.on_message(Dest::Replica(0), Msg::Stable(cert), 2);
        assert_eq!(r.stable_seq(), 16 * (k + 1));
        assert_eq!(r.held(), 16, "after checkpoint {k}");
    }
}

/// Of each replica only the latest view change is kept. One that went on
/// to a later view must still count as having left this one, or the others
/// would wait here for ever once a faulty replica is silent.
#[test]
fn a_replica_that_went_on_still_counts_as_having_left_the_view() {
    let w = world(4);
    let mut r = replica(&w, 3);
    r.on_message(Dest::Replica(0), plain_view_change(&w, 0, 1), 1);
    r.on_message(Dest::Replica(2), plain_view_change(&w, 2, 1), 1);
    assert_eq!((r.view(), r.changing_view()), (1, true));
    r.on_message(Dest::Replica(0), plain_view_change(&w, 0, 2), 2);
    assert_eq!(r.view(), 1);
    r.on_tick(10_000);
    assert_eq!((r.view(), r.changing_view()), (2, true));
}

/// The network may deliver an earlier view change after a later one.
#[test]
fn a_late_view_change_does_not_replace_a_newer_one() {
    let w = world(4);
    let mut r = replica(&w, 3);
    for (from, view) in [(0, 2), (0, 1), (2, 2)] {
        r.on_message(Dest::Replica(from), plain_view_change(&w, from, view), 1);
    }
    assert_eq!((r.view(), r.changing_view()), (2, true));
}

/// A new view made from requests for different views would convict its
/// correct primary.
#[test]
fn a_new_view_is_made_only_from_requests_for_it() {
    let w = world(4);
    let mut r = replica(&w, 1);
    let mut given = |from, view| {
        let out = r.on_message(Dest::Replica(from), plain_view_change(&w, from, view), 1);
        out.iter()
            .filter(|s| matches!(s.msg, Msg::NewView(_)))
            .count()
    };
    assert_eq!(given(0, 1), 0);
    assert_eq!(given(2, 2), 0, "two requests for view 1 and one for view 2");
    assert_eq!(given(3, 1), 3);
    assert_eq!((r.view(), r.changing_view()), (1, false));
}

#[test]
fn only_a_replica_that_is_behind_is_sent_the_new_view() {
    let w = world(4);
    let p = proposal(&w, 0, 1, vec![order(&w, 0, 1)]);
    let vcs = [0, 2, 3].iter().map(|&i| view_change(&w, i, &p)).collect();
    let nv = new_view(&w, vcs, vec![proposal(&w, 1, 1, p.batch.clone())]);
    let mut r = replica(&w, 3);
    r.on_message(Dest::Replica(1), Msg::NewView(Box::new(nv)), 1);
    assert_eq!((r.view(), r.changing_view()), (1, false));
    let given = |out: &[Send]| {
        out.iter()
            .filter(|s| matches!(s.msg, Msg::NewView(_)))
            .count()
    };
    for (view, want) in [(1, 0), (0, 1)] {
        let mut s = Status {
            replica: 0,
            view,
            changing: false,
            last_exec: 0,
            stable_seq: 0,
            excluded: 0,
            sig: [0; 64],
        };
        s.sign(&w.keys[0]);
        let out = r.on_message(Dest::Replica(0), Msg::Status(s), 2);
        assert_eq!(given(&out), want, "status of view {view}");
    }
    // It still asks for the view that has begun.
    let late = Msg::ViewChange(Box::new(view_change(&w, 0, &p)));
    assert_eq!(given(&r.on_message(Dest::Replica(0), late, 3)), 1);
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

#[test]
fn a_state_has_one_encoding_only() {
    let w = world(4);
    let mut e = Executor::new(4);
    for client in 0..2 {
        e.apply(&order(&w, client, 1), false);
    }
    let bytes = e.state_bytes();
    assert!(Executor::from_state_bytes(&bytes, 4).is_some());
    // The reply table, a count and two entries of one size, follows the
    // gateway's state.
    let gateway = u64::from_le_bytes(bytes[..8].try_into().unwrap()) as usize;
    let (head, table) = bytes.split_at(8 + gateway + 8);
    let (first, second) = table.split_at(table.len() / 2);
    assert_eq!((first[0], second[0]), (0, 1), "the clients' numbers");
    let swapped = [head, second, first].concat();
    assert!(Executor::from_state_bytes(&swapped, 4).is_none());
    let twice = [head, first, first].concat();
    assert!(Executor::from_state_bytes(&twice, 4).is_none());
}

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
    assert!(r.first_view_change_ms.is_some());
    assert!(r.all_new_view_ms.is_some());
}
