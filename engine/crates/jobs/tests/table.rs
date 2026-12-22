//! The job table by hand and against random requests.

#![allow(clippy::unwrap_used, clippy::panic)]

use proptest::prelude::*;
use sentinel_gateway::gateway::GatewayConfig;
use sentinel_gateway::machine::{Machine, Wire};
use sentinel_gateway::protocol::{ClientMessage, ServerMessage};
use sentinel_gateway::snapshot::{Dec, Enc};
use sentinel_jobs::audit::Audit;
use sentinel_jobs::table::{
    GivenUp, Hash, JobReport, JobRequest, JobState, JobTable, Needs, Refusal,
};

const OWNER: u32 = 1;

fn needs(cpus: u16) -> Needs {
    Needs {
        cpus,
        gpus: 0,
        memory_mb: 100,
    }
}

fn submit(job: u64, cpus: u16, copies: u8, tries: u8) -> JobRequest {
    JobRequest::Submit {
        job,
        spec: [job as u8; 32],
        needs: needs(cpus),
        copies,
        tries,
    }
}

fn register(cpus: u16) -> JobRequest {
    JobRequest::Register {
        offer: Needs {
            cpus,
            gpus: 1,
            memory_mb: 1_000,
        },
        nonce: 7,
    }
}

/// The leases a list of reports hands out: worker, lease, spec, resume.
fn leases(out: &[(u32, JobReport)]) -> Vec<(u32, u64, u8, u64)> {
    out.iter()
        .filter_map(|(w, r)| match r {
            JobReport::Assigned {
                lease,
                spec,
                resume,
                ..
            } => Some((*w, *lease, spec[0], *resume)),
            _ => None,
        })
        .collect()
}

fn done(lease: u64, result: u8) -> JobRequest {
    JobRequest::Done {
        lease,
        result: [result; 32],
    }
}

#[test]
fn jobs_go_in_order_to_the_worker_with_most_room() {
    let mut t = JobTable::default();
    t.apply(10, register(4));
    t.apply(11, register(6));
    assert_eq!(leases(&t.apply(OWNER, submit(1, 3, 1, 3))), [(11, 1, 1, 0)]);
    // 4 free on worker 10, 3 on worker 11.
    assert_eq!(leases(&t.apply(OWNER, submit(2, 3, 1, 3))), [(10, 2, 2, 0)]);
    assert_eq!(leases(&t.apply(OWNER, submit(3, 4, 1, 3))), []);
    // It has no room; a later, smaller job goes ahead.
    assert_eq!(leases(&t.apply(OWNER, submit(4, 3, 1, 3))), [(11, 3, 4, 0)]);
    let out = t.apply(11, done(1, 5));
    assert_eq!(
        out[0],
        (
            OWNER,
            JobReport::Accepted {
                job: 1,
                result: [5; 32],
                worker: 11
            }
        )
    );
    assert_eq!(leases(&out), []);
    assert_eq!(leases(&t.apply(11, done(3, 5))), [(11, 4, 3, 0)]);
}

#[test]
fn ties_go_to_the_lowest_worker_and_every_need_counts() {
    let mut t = JobTable::default();
    t.apply(12, register(4));
    t.apply(11, register(4));
    assert_eq!(leases(&t.apply(OWNER, submit(1, 1, 1, 1))), [(11, 1, 1, 0)]);
    let big = |job, gpus, memory_mb| JobRequest::Submit {
        job,
        spec: [job as u8; 32],
        needs: Needs {
            cpus: 1,
            gpus,
            memory_mb,
        },
        copies: 1,
        tries: 1,
    };
    assert_eq!(leases(&t.apply(OWNER, big(2, 0, 1_001))), []);
    assert_eq!(leases(&t.apply(OWNER, big(3, 1, 1_000))), [(12, 2, 3, 0)]);
    // The other GPU is free, but worker 11 has 900 MB left.
    assert_eq!(leases(&t.apply(OWNER, big(4, 1, 901))), []);
    assert_eq!(leases(&t.apply(OWNER, big(5, 1, 900))), [(11, 3, 5, 0)]);
    assert_eq!(leases(&t.apply(OWNER, big(6, 1, 0))), []);
}

#[test]
fn a_submission_sent_again_does_nothing_and_a_changed_one_is_refused() {
    let mut t = JobTable::default();
    t.apply(10, register(8));
    let ok = [(OWNER, JobReport::Submitted { job: 1 })];
    assert_eq!(t.apply(OWNER, submit(1, 1, 1, 3))[..1], ok);
    assert_eq!(t.apply(OWNER, submit(1, 1, 1, 3)), ok);
    for changed in [submit(1, 2, 1, 3), submit(1, 1, 2, 3), submit(1, 1, 1, 4)] {
        let why = Refusal::NumberTaken;
        let refused = [(OWNER, JobReport::Refused { job: 1, why })];
        assert_eq!(t.apply(OWNER, changed), refused);
    }
    // Another owner has its own numbers.
    assert_eq!(leases(&t.apply(2, submit(1, 2, 1, 3))).len(), 1);
    for bad in [
        submit(9, 0, 1, 1),
        submit(9, 1, 0, 1),
        submit(9, 1, 6, 1),
        submit(9, 1, 1, 0),
    ] {
        let why = Refusal::BadJob;
        assert_eq!(
            t.apply(OWNER, bad),
            [(OWNER, JobReport::Refused { job: 9, why })]
        );
    }
}

#[test]
fn a_silent_worker_loses_its_leases_at_the_second_sweep() {
    let mut t = JobTable::default();
    t.apply(10, register(4));
    t.apply(11, register(4));
    t.apply(OWNER, submit(1, 2, 1, 3)); // to 10
    t.apply(OWNER, submit(2, 2, 1, 3)); // to 11
    let status = |r: &[(u32, JobReport)]| *r.last().unwrap();
    let first = t.apply(OWNER, JobRequest::Sweep);
    assert_eq!(first.len(), 1, "one sweep alone says nothing");
    t.apply(11, JobRequest::Renew);
    // Another client's first sweep does not shorten the lease.
    assert_eq!(t.apply(2, JobRequest::Sweep).len(), 1);
    let out = t.apply(OWNER, JobRequest::Sweep);
    assert_eq!(out[0], (10, JobReport::Expired));
    // The job goes on from the lost lease, elsewhere.
    assert_eq!(leases(&out), [(11, 3, 1, 1)]);
    assert_eq!(
        status(&out),
        (
            OWNER,
            JobReport::Status {
                open: 2,
                waiting: 0,
                workers: 1,
                expired: 1,
                swept: true
            }
        )
    );
    // The late result is refused, the worker is still out.
    assert_eq!(t.apply(10, done(1, 9)), []);
    assert_eq!(t.job(OWNER, 1), Some(JobState::Open));
    assert_eq!(leases(&t.apply(OWNER, submit(3, 4, 1, 3))), []);
    assert_eq!(leases(&t.apply(10, register(4))), [(10, 4, 3, 0)]);
    // A query is no sweep.
    for _ in 0..3 {
        assert_eq!(t.apply(OWNER, JobRequest::Query).len(), 1);
    }
}

#[test]
fn workers_must_agree_and_the_odd_one_out_is_excluded() {
    let mut t = JobTable::default();
    for w in [10, 11, 12] {
        t.apply(w, register(4));
    }
    // Worker 10 settles job 1 alone, with a wrong result nobody checks.
    assert_eq!(leases(&t.apply(OWNER, submit(1, 1, 1, 3))), [(10, 1, 1, 0)]);
    t.apply(10, done(1, 66));
    assert_eq!(t.job(OWNER, 1), Some(JobState::Accepted([66; 32])));
    let out = t.apply(OWNER, submit(2, 1, 2, 3));
    assert_eq!(leases(&out), [(10, 2, 2, 0), (11, 3, 2, 0)]);
    assert_eq!(leases(&t.apply(OWNER, submit(3, 1, 1, 3))), [(12, 4, 3, 0)]);
    assert_eq!(t.apply(10, done(2, 77)), []);
    // They disagree: a third worker decides.
    assert_eq!(leases(&t.apply(11, done(3, 5))), [(12, 5, 2, 0)]);
    let out = t.apply(12, done(5, 5));
    assert_eq!(
        out[..3],
        [
            (
                OWNER,
                JobReport::Accepted {
                    job: 2,
                    result: [5; 32],
                    worker: 12
                }
            ),
            (10, JobReport::Excluded),
            (OWNER, JobReport::Reopened { job: 1 }),
        ]
    );
    // The job it had settled alone runs again, from nothing.
    assert_eq!(leases(&out), [(11, 6, 1, 0)]);
    assert_eq!(t.excluded(), [10]);
    assert_eq!(t.apply(10, register(4)), [(10, JobReport::Excluded)]);
    t.apply(11, done(6, 1));
    assert_eq!(t.job(OWNER, 1), Some(JobState::Accepted([1; 32])));
}

#[test]
fn a_result_two_workers_gave_stands_when_one_is_excluded_later() {
    let mut t = JobTable::default();
    for w in [10, 11, 12] {
        t.apply(w, register(4));
    }
    t.apply(OWNER, submit(1, 1, 2, 3)); // 10 and 11
    t.apply(10, done(1, 5));
    t.apply(11, done(2, 5));
    t.apply(OWNER, submit(2, 1, 2, 3)); // 10 and 11
    t.apply(10, done(3, 66));
    t.apply(11, done(4, 7));
    let out = t.apply(12, done(5, 7));
    assert!(out.contains(&(10, JobReport::Excluded)));
    assert!(!out
        .iter()
        .any(|(_, r)| matches!(r, JobReport::Reopened { .. })));
}

#[test]
fn three_different_results_give_the_job_up_and_blame_nobody() {
    let mut t = JobTable::default();
    for w in [10, 11, 12] {
        t.apply(w, register(4));
    }
    t.apply(OWNER, submit(1, 1, 2, 3));
    t.apply(10, done(1, 1));
    t.apply(11, done(2, 2));
    let why = GivenUp::NotReproducible;
    assert_eq!(
        t.apply(12, done(3, 3)),
        [(OWNER, JobReport::GivenUp { job: 1, why })]
    );
    assert_eq!(t.excluded(), []);
}

#[test]
fn a_job_is_given_up_when_its_tries_are_spent() {
    let mut t = JobTable::default();
    t.apply(10, register(4));
    t.apply(OWNER, submit(1, 1, 1, 2));
    // What a failed lease left is not used again; a lost one's is.
    assert_eq!(
        leases(&t.apply(10, JobRequest::Failed { lease: 1 })),
        [(10, 2, 1, 0)]
    );
    // Someone else cannot fail it.
    assert_eq!(t.apply(11, JobRequest::Failed { lease: 2 }), []);
    let out = t.apply(10, register(4));
    let why = GivenUp::NoTriesLeft;
    assert_eq!(
        out,
        [
            (10, JobReport::Registered { nonce: 7, table: 7 }),
            (OWNER, JobReport::GivenUp { job: 1, why })
        ]
    );
    // With two copies out, the other is stopped.
    t.apply(11, register(4));
    t.apply(OWNER, submit(2, 1, 2, 1));
    let out = t.apply(10, JobRequest::Failed { lease: 3 });
    assert!(
        out.contains(&(11, JobReport::Dropped { lease: 4 })),
        "{out:?}"
    );
}

fn state(t: &JobTable) -> Vec<u8> {
    let mut e = Enc::default();
    t.encode(&mut e);
    e.0
}

fn hash() -> impl Strategy<Value = Hash> {
    (0u8..3).prop_map(|b| [b; 32])
}

fn request() -> impl Strategy<Value = (u32, JobRequest)> {
    let needs = (
        0u16..4,
        0u16..2,
        prop_oneof![Just(0u32), 0u32..900, Just(u32::MAX)],
    )
        .prop_map(|(cpus, gpus, memory_mb)| Needs {
            cpus,
            gpus,
            memory_mb,
        });
    let offer = needs.clone();
    prop_oneof![
        3 => (1u32..3, 1u64..12, needs, 0u8..4, 0u8..4).prop_map(|(c, job, needs, copies, tries)| {
            // The audit tells jobs apart by their description.
            let mut spec = [0; 32];
            spec[..8].copy_from_slice(&job.to_le_bytes());
            spec[8] = c as u8;
            (c, JobRequest::Submit { job, spec, needs, copies, tries })
        }),
        2 => (10u32..15, offer, 0u64..3)
            .prop_map(|(c, offer, nonce)| (c, JobRequest::Register { offer, nonce })),
        2 => (10u32..15).prop_map(|c| (c, JobRequest::Renew)),
        8 => (10u32..15, 1u64..60, hash())
            .prop_map(|(c, lease, result)| (c, JobRequest::Done { lease, result })),
        1 => (10u32..15, 1u64..60).prop_map(|(c, lease)| (c, JobRequest::Failed { lease })),
        1 => (1u32..3).prop_map(|c| (c, JobRequest::Sweep)),
        1 => (1u32..3).prop_map(|c| (c, JobRequest::Query)),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(400))]

    /// Any requests in any order: the table's own checks hold, the audit
    /// finds nothing, every message survives its encoding, and the state
    /// decodes to an equal one that goes on alike.
    #[test]
    fn random_requests_keep_the_rules(steps in prop::collection::vec(request(), 1..250)) {
        let cfg = GatewayConfig::default();
        let mut t = JobTable::default();
        let mut audit = Audit::default();
        for (i, (client, q)) in steps.into_iter().enumerate() {
            // Mostly the leases that exist: the lowest numbers are long gone.
            let q = match (q, t.lease_of(client)) {
                (JobRequest::Done { lease, result }, Some(l)) if lease % 5 > 0 => {
                    JobRequest::Done { lease: l, result }
                }
                (q, _) => q,
            };
            let refused = matches!(q, JobRequest::Submit { needs, copies, tries, .. }
                if needs.cpus == 0 || copies == 0 || tries == 0);
            let sent = ClientMessage::App { seq: 1, request: q };
            let bytes = sent.encode();
            prop_assert_eq!(ClientMessage::decode(&bytes[2..]), Ok(sent));
            let before = state(&t);
            if i % 7 == 0 {
                let mut d = Dec(&before);
                let again = JobTable::decode(&mut d, &cfg);
                prop_assert_eq!(again.as_ref(), Ok(&t));
                t = again.unwrap();
            }
            let out = t.apply(client, q);
            for (_, r) in &out {
                let told = ServerMessage::App { seq: 1, report: *r };
                let bytes = told.encode();
                prop_assert_eq!(bytes.len(), 12 + JobReport::size(r.code()).unwrap());
                prop_assert_eq!(ServerMessage::decode(&bytes[2..]), Ok(told));
            }
            if !refused {
                audit.step(client, q, &out);
            }
            prop_assert_eq!(t.check(), Ok(()));
            prop_assert_eq!(&audit.problems, &Vec::<String>::new());
        }
    }

    /// Damaged states are refused or decode to a table that keeps its rules;
    /// nothing panics.
    #[test]
    fn damaged_states_do_not_get_in(
        steps in prop::collection::vec(request(), 1..60),
        flips in prop::collection::vec((any::<prop::sample::Index>(), 1u8..), 1..4),
        cut in any::<prop::sample::Index>(),
    ) {
        let mut t = JobTable::default();
        for (c, q) in steps {
            t.apply(c, q);
        }
        let good = state(&t);
        let mut bad = good.clone();
        for (i, x) in flips {
            let i = i.index(bad.len());
            bad[i] ^= x;
        }
        for b in [&bad[..], &good[..cut.index(good.len())]] {
            let mut d = Dec(b);
            if let Ok(t) = JobTable::decode(&mut d, &GatewayConfig::default()) {
                prop_assert_eq!(t.check(), Ok(()));
                prop_assert_eq!(&state(&t)[..], &b[..b.len() - d.0.len()]);
            }
        }
    }
}
