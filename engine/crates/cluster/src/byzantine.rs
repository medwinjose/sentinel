//! The second scenario: the ordering that tolerates replicas that lie, as
//! processes. Four replicas order the requests of four clients; one of them
//! lies all the time, and a correct one is killed on the way and started
//! again from its files. Afterwards the batches that the correct replicas
//! executed are applied here once more, and everything is compared with
//! that. See `docs/cluster.md`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant};

use sentinel_bft::client::Client;
use sentinel_bft::crypto::Digest;
use sentinel_bft::exec::{Applied, Executor};
use sentinel_bft::faults::Behaviour;
use sentinel_bft::keys;
use sentinel_bft::msg::{batch_digest, encode_reports, ClientRequest, Enc};
use sentinel_bft::net::{read_audit, run_client, ClientConfig, Node, NodeConfig};
use sentinel_bft::proof::verify_proof;
use sentinel_bft::replica::ReplicaConfig;
use sentinel_bft::sim::{make_request, Rng};
use sentinel_bft::wire::decode_proof;

use crate::parts::wanted;
use crate::scenario::{free_ports, list, wait, Checks, Stage};
use crate::{local, Options};

const REPLICAS: u32 = 4;
const CLIENTS: u32 = 4;
/// Requests per client, unless `--requests` says otherwise.
const REQUESTS: u64 = 300;
/// Requests a client has out at once.
const WINDOW: u64 = 4;
/// How long the killed replica stays away.
const AWAY: Duration = Duration::from_millis(700);
/// Every how many requests a client confirms its reports.
const CONFIRM_EVERY: u64 = 50;

// ------------------------------------------------------------ the processes

/// One replica. It says where it is whenever that changes.
pub fn replica(o: &Options) -> Result<bool, String> {
    let id: u32 = o.get("id")?;
    let text = |e: std::io::Error| e.to_string();
    let keys: PathBuf = o.get("keys")?;
    let dir: PathBuf = o.get("dir")?;
    let verifier = keys::verifier(&keys).map_err(text)?;
    let liar = o
        .maybe::<String>("behaviour")?
        .map(|b| Behaviour::parse(&b).ok_or(format!("unknown behaviour {b}")))
        .transpose()?;
    let node = Node::start(
        NodeConfig {
            replica: ReplicaConfig::for_processes(id, verifier),
            key: keys::secret(&keys, "replica", id).map_err(text)?,
            addrs: o.ports("ports")?.into_iter().map(local).collect(),
            audit: Some(dir.join(format!("executed-{}.bin", std::process::id()))),
            dir,
            liar,
        },
        None,
    )
    .map_err(text)?;
    let alive = wanted();
    let mut last = String::new();
    let mut linked = false;
    while alive.load(Ordering::SeqCst) {
        if !linked && node.linked() + 1 == REPLICAS as usize {
            linked = true;
            println!("linked {}", node.linked());
        }
        let s = node.status();
        if let Some(e) = s.failure {
            return Err(e);
        }
        let out: Vec<String> = s.excluded.iter().map(u32::to_string).collect();
        let now = format!(
            "at {} {} {} {}",
            s.executed,
            s.view,
            s.stable,
            out.join(",")
        );
        if now != last {
            println!("{now}");
            last = now;
        }
        thread::sleep(Duration::from_millis(10));
    }
    let r = node.stop().map_err(text)?;
    let digest: String = r
        .executor()
        .state_digest()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    println!("final {} {digest}", r.last_executed());
    Ok(true)
}

/// One client: makes its requests and writes the results it accepted.
pub fn client(o: &Options) -> Result<bool, String> {
    let id: u32 = o.get("id")?;
    let text = |e: std::io::Error| e.to_string();
    let keys: PathBuf = o.get("keys")?;
    let requests: u64 = o.get("requests")?;
    let mut rng = Rng::new(o.get::<u64>("seed")? ^ (u64::from(id) << 32));
    let cfg = ClientConfig {
        id,
        key: keys::secret(&keys, "client", id).map_err(text)?,
        verifier: keys::verifier(&keys).map_err(text)?,
        addrs: o.ports("ports")?.into_iter().map(local).collect(),
        window: WINDOW,
        requests,
        resend_ms: 300,
        limit: Duration::from_secs(120),
    };
    let mut answered = 0;
    let client = run_client(
        cfg,
        |n| make_request(&mut rng, n, CONFIRM_EVERY),
        |_| {
            answered += 1;
            if answered % 10 == 0 {
                println!("answered {answered}");
            }
        },
    )
    .map_err(text)?;
    let out: PathBuf = o.get("out")?;
    std::fs::write(&out, results(&client)).map_err(|e| format!("{}: {e}", out.display()))?;
    println!("done {}", client.accepted().len());
    Ok(true)
}

/// Request number and result of all a client accepted.
fn results(c: &Client) -> Vec<u8> {
    let mut e = Enc::default();
    for (n, (reports, _)) in c.accepted() {
        e.u64(*n);
        encode_reports(&mut e, reports);
    }
    e.0
}

/// Checks a proof against the public keys and names the replica it convicts.
pub fn judge(o: &Options) -> Result<bool, String> {
    let keys: PathBuf = o.get("keys")?;
    let file: PathBuf = o.get("proof")?;
    let verifier = keys::verifier(&keys).map_err(|e| e.to_string())?;
    let bytes = std::fs::read(&file).map_err(|e| format!("{}: {e}", file.display()))?;
    let proof = decode_proof(&bytes)?;
    let who = verify_proof(&proof, &verifier)?;
    println!("replica {who} is faulty: {}", proof.kind());
    Ok(true)
}

// ------------------------------------------------------------- the scenario

struct Cast {
    dir: PathBuf,
    ports: String,
    behaviour: Behaviour,
    liar: Option<u32>,
    killed: u32,
    requests: u64,
    seed: u64,
}

impl Cast {
    fn home(&self, id: u32) -> PathBuf {
        self.dir.join(format!("replica{id}"))
    }

    fn keys(&self) -> PathBuf {
        self.dir.join("keys")
    }

    fn start(&self, stage: &mut Stage, id: u32) -> Result<(), String> {
        let mut args = vec![
            ("id", id.to_string()),
            ("ports", self.ports.clone()),
            ("keys", self.keys().display().to_string()),
            ("dir", self.home(id).display().to_string()),
        ];
        if self.liar == Some(id) {
            args.push(("behaviour", self.behaviour.name().to_string()));
        }
        stage.start(&format!("bft-replica{id}"), &args)
    }

    fn correct(&self) -> Vec<u32> {
        (0..REPLICAS).filter(|id| self.liar != Some(*id)).collect()
    }
}

/// The last `at` line of a replica: executed, view, stable, excluded.
fn at(stage: &Stage, id: u32) -> Option<(u64, u64, u64, BTreeSet<u32>)> {
    let words = stage.all(&format!("bft-replica{id}"), "at").last()?;
    let n = |i: usize| words.get(i)?.parse().ok();
    let out = words
        .get(3)
        .map(|w| w.split(',').flat_map(str::parse).collect());
    Some((n(0)?, n(1)?, n(2)?, out.unwrap_or_default()))
}

fn answered(stage: &Stage) -> u64 {
    (0..CLIENTS)
        .map(|c| {
            let who = format!("bft-client{c}");
            let done = stage.last(&who, "done");
            done.or(stage.last(&who, "answered")).unwrap_or(0)
        })
        .sum()
}

/// What the replica that was killed had executed when it was killed, and
/// what it said first after it was started again.
struct Return {
    before: u64,
    after: Option<u64>,
}

fn play(stage: &mut Stage, cast: &Cast) -> Result<Return, String> {
    for id in 0..REPLICAS {
        std::fs::create_dir_all(cast.home(id)).map_err(|e| e.to_string())?;
        cast.start(stage, id)?;
    }
    if let Some(l) = cast.liar {
        stage.note(&format!("replica {l} lies: {}", cast.behaviour.name()));
    }
    // Requests that come before the first primary reaches the others cost it
    // its turn, and one that lies would not get to do so.
    wait(stage, "the replicas to be connected", |s| {
        let linked = |id| s.last(&format!("bft-replica{id}"), "linked").is_some();
        (0..REPLICAS).all(linked).then_some(())
    })?;
    for c in 0..CLIENTS {
        let args = [
            ("id", c.to_string()),
            ("ports", cast.ports.clone()),
            ("keys", cast.keys().display().to_string()),
            ("requests", cast.requests.to_string()),
            ("seed", cast.seed.to_string()),
            (
                "out",
                cast.dir
                    .join(format!("client{c}.bin"))
                    .display()
                    .to_string(),
            ),
        ];
        stage.start(&format!("bft-client{c}"), &args)?;
    }
    let total = cast.requests * u64::from(CLIENTS);
    wait(stage, "a third of the answers", |s| {
        (answered(s) >= total / 3).then_some(())
    })?;
    let name = format!("bft-replica{}", cast.killed);
    let before = at(stage, cast.killed).map_or(0, |a| a.0);
    stage.kill(&name)?;
    let lines = stage.all(&name, "at").count();
    stage.note(&format!(
        "killed replica {}, which had executed {before} batches",
        cast.killed
    ));
    let since = Instant::now();
    while since.elapsed() < AWAY {
        stage.listen()?;
        thread::sleep(Duration::from_millis(5));
    }
    cast.start(stage, cast.killed)?;
    let after = wait(stage, "the killed replica to come back", |s| {
        s.all(&name, "at").nth(lines)?.first()?.parse::<u64>().ok()
    })?;
    stage.note(&format!("started it again; it went on after batch {after}"));
    wait(stage, "every answer", |s| {
        let done = (0..CLIENTS).all(|c| s.last(&format!("bft-client{c}"), "done").is_some());
        done.then_some(())
    })?;
    stage.note(&format!("{total} requests answered"));
    let provable = cast.liar.filter(|_| cast.behaviour.provable());
    wait(
        stage,
        "the correct replicas to agree on where they are",
        |s| {
            let all: Option<Vec<_>> = cast.correct().iter().map(|id| at(s, *id)).collect();
            let all = all?;
            let same = all.iter().all(|a| a.0 == all[0].0);
            let out = provable.is_none_or(|l| all.iter().all(|a| a.3.contains(&l)));
            (same && out).then_some(())
        },
    )?;
    for c in 0..CLIENTS {
        stage.finish(&format!("bft-client{c}"))?;
    }
    for id in 0..REPLICAS {
        stage.finish(&format!("bft-replica{id}"))?;
    }
    Ok(Return {
        before,
        after: Some(after),
    })
}

/// Every batch a replica executed, over all its lives.
fn executed(home: &Path) -> Result<Vec<(u64, Vec<ClientRequest>)>, String> {
    let mut all = Vec::new();
    for entry in std::fs::read_dir(home).map_err(|e| e.to_string())? {
        let path = entry.map_err(|e| e.to_string())?.path();
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        if name.starts_with("executed-") {
            all.extend(read_audit(&path).map_err(|e| format!("{}: {e}", path.display()))?);
        }
    }
    Ok(all)
}

fn hex(d: &Digest) -> String {
    d.iter().map(|b| format!("{b:02x}")).collect()
}

fn check(stage: &mut Stage, cast: &Cast, back: &Return) -> Result<bool, String> {
    let mut c = Checks::default();
    let total = cast.requests * u64::from(CLIENTS);
    c.that(
        answered(stage) == total,
        "every request has an answer that two replicas gave",
        format!("{} of {total}", answered(stage)),
    );

    // One batch at each place, whichever replica executed it.
    let mut agreed: BTreeMap<u64, (Digest, Vec<ClientRequest>)> = BTreeMap::new();
    let (mut lines, mut wrong) = (0, Vec::new());
    for id in cast.correct() {
        for (seq, batch) in executed(&cast.home(id))? {
            lines += 1;
            let d = batch_digest(&batch);
            let first = agreed.entry(seq).or_insert((d, batch));
            if first.0 != d {
                wrong.push(seq);
            }
        }
    }
    let end = agreed.keys().next_back().copied().unwrap_or(0);
    c.that(
        wrong.is_empty() && agreed.len() as u64 == end && end > 0,
        "the correct replicas executed the same batch at every place",
        format!("{end} places, {lines} executions, different at {wrong:?}"),
    );

    // The same batches applied here.
    let mut reference = Executor::new(ReplicaConfig::KEPT);
    let mut results: BTreeMap<(u32, u64), Vec<u8>> = BTreeMap::new();
    for (_, batch) in agreed.values() {
        for r in batch {
            if let Applied::Done(reports) = reference.apply(r, false) {
                let mut e = Enc::default();
                encode_reports(&mut e, &reports);
                results.insert((r.client, r.client_seq), e.0);
            }
        }
    }
    let mut same = 0;
    for client in 0..CLIENTS {
        let path = cast.dir.join(format!("client{client}.bin"));
        let got = std::fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        let mut want = Enc::default();
        for ((_, n), bytes) in results.range((client, 0)..=(client, u64::MAX)) {
            want.u64(*n);
            want.raw(bytes);
        }
        same += u32::from(got == want.0);
    }
    c.that(
        same == CLIENTS && results.len() as u64 == total,
        "every accepted result is the one these batches give",
        format!("{same} of {CLIENTS} clients, {} results", results.len()),
    );
    let want = format!("{end} {}", hex(&reference.state_digest()));
    let finals = |id: u32| {
        let who = format!("bft-replica{id}");
        stage.all(&who, "final").last().map(|w| w.join(" "))
    };
    let ended: Vec<_> = cast.correct().into_iter().map(finals).collect();
    c.that(
        ended.iter().all(|f| f.as_deref() == Some(&want)),
        "every correct replica ends in the state they give",
        format!("place and digest {}...", &want[..want.len().min(24)]),
    );
    let after = back.after.unwrap_or(0);
    c.that(
        after > 0 && end > back.before,
        "the killed replica went on from its files",
        format!(
            "{} batches before, back at {after}, {end} at the end",
            back.before
        ),
    );

    // Who was excluded, by whom, on what evidence.
    let provable = cast.liar.filter(|_| cast.behaviour.provable());
    let want: BTreeSet<u32> = provable.into_iter().collect();
    let out: Vec<_> = cast
        .correct()
        .iter()
        .map(|id| at(stage, *id).map(|a| a.3).unwrap_or_default())
        .collect();
    c.that(
        out.iter().all(|o| *o == want),
        match provable {
            Some(_) => "every correct replica excluded the one that lies, and no other",
            None => "nobody was excluded",
        },
        format!("excluded: {out:?}"),
    );
    if let Some(liar) = provable {
        let mut verdicts = BTreeSet::new();
        for id in cast.correct() {
            let args = [
                ("keys", cast.keys().display().to_string()),
                (
                    "proof",
                    cast.home(id)
                        .join(format!("proof-{liar}.bin"))
                        .display()
                        .to_string(),
                ),
            ];
            verdicts.insert(stage.ask("judge", &args)?);
        }
        let named = format!("replica {liar} is faulty: ");
        c.that(
            verdicts.iter().all(|v| v.starts_with(&named)),
            "another program, given the public keys, reads the same in each one's proof",
            verdicts.into_iter().collect::<Vec<_>>().join("; "),
        );
    }
    c.summary()
}

/// Runs the scenario and its checks; true if all of them hold.
pub fn run(o: &Options) -> Result<bool, String> {
    let name: Option<String> = o.maybe("behaviour")?;
    let behaviour = match &name {
        None => Behaviour::EquivocatingPrimary,
        Some(b) => Behaviour::parse(b).ok_or(format!("unknown behaviour {b}"))?,
    };
    let liar = behaviour.faulty(REPLICAS, 1).first().copied();
    // A new view is needed for a lie in one: its predecessor is killed.
    let killed = match (behaviour, liar) {
        (Behaviour::BadNewView, _) => 0,
        (_, Some(2)) => 1,
        _ => 2,
    };
    crate::scenario::in_folder(o, "bft", |stage, dir| {
        let cast = Cast {
            dir: dir.to_path_buf(),
            ports: list(&free_ports(REPLICAS as usize)?),
            behaviour,
            liar,
            killed,
            requests: o.maybe("requests")?.unwrap_or(REQUESTS),
            seed: o.maybe("seed")?.unwrap_or(42),
        };
        keys::create(&cast.keys(), REPLICAS, CLIENTS).map_err(|e| e.to_string())?;
        let back = play(stage, &cast)?;
        check(stage, &cast, &back)
    })
}
