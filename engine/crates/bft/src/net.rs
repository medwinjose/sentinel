//! One replica as a program: its messages over loopback TCP, its memory on
//! disk. And a client that talks to every replica.
//!
//! Whoever connects proves who it is: the other side sends 32 random bytes
//! and gets back a role, a number and a signature over them, so messages
//! that carry no signature of their own (a request for the state) are
//! answered to the replica that asked, and a client's replies go to it
//! alone. A replica sends to each other replica over a connection of its
//! own making and reads from those the others made. What cannot be sent is
//! dropped; the protocol sends again. Each member has one connection to a
//! replica; a new one ends the one before.
//!
//! One thread owns the replica. After each batch of input it writes what
//! the replica may not forget and waits for the disk, and only then hands
//! the messages to the connections' writer threads. If the disk fails, the
//! replica stops without another word.
//!
//! The threads that read the connections check the signatures first and say
//! nothing about them; those that held are remembered
//! ([`Known`](crate::crypto::Known)), so the replica's own checks, which
//! stay as they are, cost it a hash each.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use sentinel_gateway::intake::{Intake, Slot, SLOTS};
use sentinel_gateway::outbox::Outbox;
use sentinel_gateway::protocol::Request;
use sentinel_gateway::storage::DirStorage;

use crate::client::Client;
use crate::crypto::Keypair;
use crate::faults::{alter, Behaviour};
use crate::keys::random;
use crate::msg::{encode_batch, tag, ClientRequest, Enc, Msg, ReplicaId, Reply};
use crate::proof::Verifier;
use crate::replica::{self, Dest, Replica, ReplicaConfig, ReplicaStats};
use crate::store::Store;
use crate::wire::{decode, Dec};

/// The largest message between replicas: a state. A larger one is not sent.
pub const MAX_FRAME: usize = 15 * 1024 * 1024;
/// A message takes one of its connection's slots, and one more for each of
/// these bytes.
const SLOT_BYTES: usize = 256 * 1024;
/// The largest message from a client.
pub const MAX_REQUEST: usize = 1_024;
/// Connections a replica serves at once.
const MAX_CONNECTIONS: usize = 256;
/// To say who one is after connecting.
/// On a busy machine this takes a second or two; with a limit near that,
/// connections were given up and begun again without end.
const HELLO_LIMIT: Duration = Duration::from_secs(10);
const RETRY: Duration = Duration::from_millis(50);
const TICK: Duration = Duration::from_millis(10);
/// A log longer than this is replaced though no checkpoint came.
const LOG_LIMIT: u64 = 32 * 1024 * 1024;
/// Signatures that held and are remembered, about; the messages of some
/// hundred batches.
const REMEMBERED: usize = 1 << 16;
/// Messages handled before the disk is waited for, at most.
const BATCH: usize = 512;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A message as it travels: its length, then its encoding.
fn frame(m: &Msg) -> Vec<u8> {
    let body = m.encode();
    let mut out = Vec::with_capacity(4 + body.len());
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(&body);
    out
}

/// The length of the next frame, at most `most`.
fn read_length(s: &mut impl Read, most: usize) -> io::Result<usize> {
    let mut len = [0; 4];
    s.read_exact(&mut len)?;
    let len = u32::from_le_bytes(len) as usize;
    if len > most {
        return Err(io::Error::other("a frame longer than allowed"));
    }
    Ok(len)
}

/// Reads a frame's content. Memory grows with what arrives, not with what
/// the length says.
fn read_body(s: &mut impl Read, len: usize) -> io::Result<Vec<u8>> {
    let mut body = Vec::new();
    s.by_ref().take(len as u64).read_to_end(&mut body)?;
    if body.len() < len {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(body)
}

/// What is signed to say who one is to replica `to`.
fn hello_body(nonce: &[u8; 32], to: ReplicaId, who: Dest) -> Vec<u8> {
    let mut e = Enc::default();
    e.raw(tag::HELLO);
    e.raw(nonce);
    e.u32(to);
    who_code(&mut e, who);
    e.0
}

fn who_code(e: &mut Enc, who: Dest) {
    match who {
        Dest::Replica(r) => {
            e.u8(0);
            e.u32(r);
        }
        Dest::Client(c) => {
            e.u8(1);
            e.u32(c);
        }
    }
}

const HELLO: usize = 5 + 64;

/// Connects to replica `to` as `who`.
fn connect(addr: SocketAddr, to: ReplicaId, who: Dest, key: &Keypair) -> io::Result<TcpStream> {
    // Not `connect_timeout`: on Windows a socket connected that way is now and
    // then never known as connected, which shows only when it is shut down.
    // That fails, and the thread that reads it waits for ever.
    let mut s = TcpStream::connect(addr)?;
    s.set_nodelay(true)?;
    s.set_read_timeout(Some(HELLO_LIMIT))?;
    let mut nonce = [0; 32];
    s.read_exact(&mut nonce)?;
    let mut e = Enc::default();
    who_code(&mut e, who);
    e.raw(&key.sign(&hello_body(&nonce, to, who)));
    s.write_all(&e.0)?;
    s.set_read_timeout(None)?;
    Ok(s)
}

/// Finds out who connected to replica `me`.
fn welcome(s: &mut TcpStream, me: ReplicaId, v: &Verifier) -> io::Result<Dest> {
    s.set_nodelay(true)?;
    s.set_read_timeout(Some(HELLO_LIMIT))?;
    let nonce = random()?;
    s.write_all(&nonce)?;
    let mut hello = [0; HELLO];
    s.read_exact(&mut hello)?;
    s.set_read_timeout(None)?;
    let mut d = Dec(&hello);
    let mut read = || -> Result<_, &'static str> { Ok((d.u8()?, d.u32()?, d.sig()?)) };
    let (role, id, sig) = read().map_err(io::Error::other)?;
    let (who, key) = match role {
        0 if id != me => (Dest::Replica(id), v.key(id)),
        1 => (Dest::Client(id), v.clients.get(&id)),
        _ => return Err(io::Error::other("neither replica nor client")),
    };
    match key {
        Some(k) if k.verify(&hello_body(&nonce, me, who), &sig) => Ok(who),
        _ => Err(io::Error::other("not who it says it is")),
    }
}

enum Event {
    Msg {
        from: Dest,
        msg: Box<Msg>,
        /// Given back when the message has been handled.
        _slots: Vec<Slot>,
    },
    /// A client can be answered here from now on.
    Client(u32, Outbox),
}

/// How one replica is run.
pub struct NodeConfig {
    /// The replica's own settings; `durable` is set by the runner.
    pub replica: ReplicaConfig,
    pub key: Keypair,
    /// Every replica's address, in order. All must be loopback addresses.
    pub addrs: Vec<SocketAddr>,
    /// Where it keeps its memory, and the proofs of the exclusions.
    pub dir: PathBuf,
    /// A file for every batch it executes, for a check afterwards; read by
    /// [`read_audit`].
    pub audit: Option<PathBuf>,
    /// Makes it lie, for tests and demonstrations.
    pub liar: Option<Behaviour>,
}

/// What a running replica says about itself.
#[derive(Clone, Debug, Default)]
pub struct NodeStatus {
    pub view: u64,
    pub executed: u64,
    pub stable: u64,
    pub excluded: BTreeSet<ReplicaId>,
    pub stats: ReplicaStats,
    /// Waits for the disk, and generations written.
    pub syncs: u64,
    pub renewals: u64,
    pub spent: Spent,
    pub failure: Option<String>,
}

/// Where the thread that owns the replica spent its time.
#[derive(Clone, Copy, Debug, Default)]
pub struct Spent {
    /// Nothing had come.
    pub idle: Duration,
    /// In the protocol: checking, deciding, executing, signing.
    pub handling: Duration,
    /// Writing and waiting for the disk.
    pub disk: Duration,
    /// Encoding messages and handing them to the connections.
    pub sending: Duration,
}

/// A replica that is running.
pub struct Node {
    status: Arc<Mutex<NodeStatus>>,
    stop: Arc<AtomicBool>,
    links: Links,
    core: JoinHandle<Replica>,
    others: Vec<JoinHandle<()>>,
}

impl Node {
    /// Starts the replica on its address in `cfg.addrs`, or on a listener
    /// bound to it before.
    pub fn start(cfg: NodeConfig, listener: Option<TcpListener>) -> io::Result<Self> {
        let me = cfg.replica.id;
        let addr = *cfg
            .addrs
            .get(me as usize)
            .ok_or(io::Error::other("no address for this replica"))?;
        if cfg.addrs.iter().any(|a| !a.ip().is_loopback()) {
            return Err(io::Error::other("only loopback addresses are served"));
        }
        let listener = match listener {
            Some(l) => l,
            None => TcpListener::bind(addr)?,
        };
        if !listener.local_addr()?.ip().is_loopback() {
            return Err(io::Error::other("only loopback addresses are served"));
        }
        let (mut store, memory) = Store::open(DirStorage::open(&cfg.dir)?)?;
        let mut rc = cfg.replica;
        rc.durable = true;
        let audit = cfg.audit.as_ref().map(std::fs::File::create).transpose()?;
        rc.keep_history = audit.is_some();
        rc.fault = cfg.liar.and_then(Behaviour::fault);
        // All that a liar says goes one way, where it may be altered.
        rc.unsigned_replies = cfg.liar.is_none();
        rc.verifier = rc.verifier.remembering(REMEMBERED);
        let verifier = rc.verifier.clone();
        let replica = Replica::restore(rc, cfg.key.clone(), memory, 0).map_err(io::Error::other)?;
        let stop = Arc::new(AtomicBool::new(false));
        // What its files gave, before it hears of anything newer.
        let status = Arc::new(Mutex::new(NodeStatus {
            view: replica.view(),
            executed: replica.last_executed(),
            stable: replica.stable_seq(),
            ..NodeStatus::default()
        }));
        let (tx, rx) = mpsc::channel();
        let mut others = Vec::new();
        let links: Links = Arc::new((0..cfg.addrs.len()).map(|_| Mutex::new(None)).collect());
        for (j, addr) in cfg.addrs.iter().enumerate() {
            let j = j as ReplicaId;
            if j != me {
                let (links, stop, key, addr) =
                    (links.clone(), stop.clone(), cfg.key.clone(), *addr);
                others.push(spawn(format!("to-{j}"), move || {
                    keep_connected(&links, &stop, addr, me, j, &key);
                })?);
            }
        }
        let (stop_too, for_accept) = (stop.clone(), verifier.clone());
        others.push(spawn("accept".into(), move || {
            accept(&listener, &stop_too, me, &for_accept, &tx);
        })?);
        let (answers, to_sign) = mpsc::channel();
        let key = cfg.key.clone();
        others.push(spawn(format!("answers-{me}"), move || {
            answer(&to_sign, &key);
        })?);
        let mut core = Core {
            liar: cfg.liar.map(|b| (b, cfg.key)),
            answers: Some(answers),
            verifier,
            replica,
            links,
            clients: BTreeMap::new(),
            dir: cfg.dir,
            proofs: BTreeSet::new(),
            audit,
            status: status.clone(),
        };
        let links = core.links.clone();
        let stop_core = stop.clone();
        let core = thread::Builder::new()
            .name(format!("replica-{me}"))
            .spawn(move || {
                if let Err(e) = core.run(&rx, &mut store, &stop_core) {
                    lock(&core.status).failure = Some(e.to_string());
                }
                stop_core.store(true, Ordering::SeqCst);
                core.answers = None;
                cut(&core.links);
                for c in core.clients.values() {
                    c.close();
                }
                core.replica
            })?;
        Ok(Self {
            status,
            stop,
            links,
            core,
            others,
        })
    }

    pub fn status(&self) -> NodeStatus {
        lock(&self.status).clone()
    }

    /// Replicas it has a connection to at the moment.
    pub fn linked(&self) -> usize {
        self.links.iter().filter(|l| lock(l).is_some()).count()
    }

    /// Stops it; what it was at the end.
    pub fn stop(self) -> io::Result<Replica> {
        self.stop.store(true, Ordering::SeqCst);
        let replica = self
            .core
            .join()
            .map_err(|_| io::Error::other("the replica's thread failed"))?;
        cut(&self.links);
        for t in self.others {
            let _ = t.join();
        }
        match &lock(&self.status).failure {
            Some(e) => Err(io::Error::other(e.clone())),
            None => Ok(replica),
        }
    }
}

type Links = Arc<Vec<Mutex<Option<Outbox>>>>;

/// Ends every connection; whoever keeps one open sees that and stops, if it
/// was told to.
fn cut(links: &Links) {
    for l in links.iter() {
        if let Some(out) = lock(l).take() {
            out.abort();
        }
    }
}

/// Makes `out` the connection of `link`, unless it is time to stop.
fn opened(link: &Mutex<Option<Outbox>>, out: &Outbox, stop: &AtomicBool) {
    *lock(link) = Some(out.clone());
    // Whoever stops says so first and cuts the links after that, so either
    // they see this one or it sees them.
    if stop.load(Ordering::SeqCst) {
        out.abort();
    }
}

fn spawn(name: String, f: impl FnOnce() + Send + 'static) -> io::Result<JoinHandle<()>> {
    thread::Builder::new().name(name).spawn(f)
}

/// Keeps a connection to replica `to` open.
fn keep_connected(
    links: &Links,
    stop: &AtomicBool,
    addr: SocketAddr,
    me: ReplicaId,
    to: ReplicaId,
    key: &Keypair,
) {
    let link = &links[to as usize];
    while !stop.load(Ordering::SeqCst) {
        let open = connect(addr, to, Dest::Replica(me), key).and_then(|s| {
            let out = Outbox::start(s.try_clone()?, format!("write-{to}"))?;
            Ok((s, out))
        });
        let Ok((mut s, out)) = open else {
            thread::sleep(RETRY);
            continue;
        };
        opened(link, &out, stop);
        // Nothing comes back on it; reading shows when it ends.
        while matches!(s.read(&mut [0; 16]), Ok(n) if n > 0) {}
        *lock(link) = None;
        out.abort();
    }
}

/// The connections being read, and whose each is once that is known.
type Open = Arc<Mutex<BTreeMap<u64, (Option<Dest>, TcpStream)>>>;

fn accept(
    listener: &TcpListener,
    stop: &Arc<AtomicBool>,
    me: ReplicaId,
    verifier: &Verifier,
    tx: &Sender<Event>,
) {
    let _ = listener.set_nonblocking(true);
    let open: Open = Arc::default();
    let mut next = 0u64;
    while !stop.load(Ordering::SeqCst) {
        let s = match listener.accept() {
            Ok((s, _)) => s,
            Err(_) => {
                thread::sleep(Duration::from_millis(5));
                continue;
            }
        };
        next += 1;
        let ready = s.set_nonblocking(false).and_then(|()| s.try_clone());
        let Ok(handle) = ready else { continue };
        if lock(&open).len() >= MAX_CONNECTIONS {
            continue;
        }
        lock(&open).insert(next, (None, handle));
        let (open, verifier, tx, id) = (open.clone(), verifier.clone(), tx.clone(), next);
        let _ = spawn(format!("read-{next}"), move || {
            let _ = serve(s, id, me, &verifier, &open, &tx);
            lock(&open).remove(&id);
        });
    }
    for (_, s) in lock(&open).values() {
        let _ = s.shutdown(std::net::Shutdown::Both);
    }
}

/// Reads one connection to its end or its first fault.
fn serve(
    mut s: TcpStream,
    id: u64,
    me: ReplicaId,
    verifier: &Verifier,
    open: &Open,
    tx: &Sender<Event>,
) -> io::Result<()> {
    let from = welcome(&mut s, me, verifier)?;
    for (other, (whose, stream)) in lock(open).iter_mut() {
        if *other == id {
            *whose = Some(from);
        } else if *whose == Some(from) {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
    }
    let gone = |_| io::Error::other("the replica has stopped");
    let mut outbox = None;
    if let Dest::Client(c) = from {
        let out = Outbox::start(s.try_clone()?, format!("client-{c}"))?;
        tx.send(Event::Client(c, out.clone())).map_err(gone)?;
        outbox = Some(out);
    }
    let end = read_messages(&mut s, from, verifier, outbox.as_ref(), tx);
    if let Some(o) = &outbox {
        // It holds the connection too: without this neither side would see
        // the other go.
        o.close();
    }
    end
}

/// Passes on what `from` sends until the connection ends or breaks a rule.
fn read_messages(
    s: &mut TcpStream,
    from: Dest,
    verifier: &Verifier,
    outbox: Option<&Outbox>,
    tx: &Sender<Event>,
) -> io::Result<()> {
    let most = match from {
        Dest::Replica(_) => MAX_FRAME,
        Dest::Client(_) => MAX_REQUEST,
    };
    let intake = Intake::new(SLOTS);
    loop {
        if let Some(o) = outbox {
            o.wait_for_room();
        }
        let mut _slots = vec![intake.slot()];
        let len = read_length(s, most)?;
        _slots.extend((0..len / SLOT_BYTES).map(|_| intake.slot()));
        let msg = decode(&read_body(s, len)?).map_err(io::Error::other)?;
        if matches!(from, Dest::Client(_)) && !matches!(msg, Msg::Request(_)) {
            return Err(io::Error::other("a client may only send requests"));
        }
        verifier.try_out(&msg);
        let msg = Box::new(msg);
        tx.send(Event::Msg { from, msg, _slots })
            .map_err(|_| io::Error::other("the replica has stopped"))?;
    }
}

/// What the thread that answers the clients is told.
enum Answers {
    /// Sign these; they may not be sent yet.
    Sign(Vec<(Outbox, Reply)>),
    /// All it was given before is on disk: send it.
    Send,
}

/// Signs replies while the disk writes what they rest on, and sends them
/// once it has. Ends with the core; what was not to be sent yet is dropped.
fn answer(told: &Receiver<Answers>, key: &Keypair) {
    let mut ready: Vec<(Outbox, Vec<u8>)> = Vec::new();
    while let Ok(a) = told.recv() {
        match a {
            Answers::Sign(replies) => ready.extend(replies.into_iter().map(|(out, mut r)| {
                r.sign(key);
                (out, frame(&Msg::Reply(r)))
            })),
            Answers::Send => {
                for (out, bytes) in ready.drain(..) {
                    if bytes.len() <= MAX_FRAME {
                        // Refused when the client has gone.
                        let _ = out.push(bytes);
                    }
                }
            }
        }
    }
}

struct Core {
    replica: Replica,
    /// None once it has stopped.
    answers: Option<Sender<Answers>>,
    verifier: Verifier,
    liar: Option<(Behaviour, Keypair)>,
    links: Links,
    clients: BTreeMap<u32, Outbox>,
    dir: PathBuf,
    /// Exclusions whose proof is in a file.
    proofs: BTreeSet<ReplicaId>,
    audit: Option<std::fs::File>,
    status: Arc<Mutex<NodeStatus>>,
}

impl Core {
    fn run(
        &mut self,
        rx: &Receiver<Event>,
        store: &mut Store<DirStorage>,
        stop: &AtomicBool,
    ) -> io::Result<()> {
        let started = Instant::now();
        let mut next_tick = Instant::now();
        let mut saved = self.replica.stable_seq();
        let (mut syncs, mut renewals) = (0, 0);
        let mut spent = Spent::default();
        let mut at = Instant::now();
        // The time since it was last asked.
        let mut lap = move || {
            let since = at.elapsed();
            at += since;
            since
        };
        while !stop.load(Ordering::SeqCst) {
            let wait = next_tick.saturating_duration_since(Instant::now());
            let first = match rx.recv_timeout(wait) {
                Ok(e) => Some(e),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => return Ok(()),
            };
            spent.idle += lap();
            let now = started.elapsed().as_millis() as u64;
            let mut sends = Vec::new();
            for e in first.into_iter().chain(rx.try_iter().take(BATCH)) {
                match e {
                    Event::Msg { from, msg, _slots } => {
                        sends.extend(self.replica.on_message(from, *msg, now));
                    }
                    Event::Client(c, out) => {
                        if let Some(old) = self.clients.insert(c, out) {
                            old.close();
                        }
                    }
                }
            }
            if Instant::now() >= next_tick {
                next_tick = Instant::now() + TICK;
                sends.extend(self.replica.on_tick(now));
            }
            let answered = self.hand_over_replies(&mut sends);
            spent.handling += lap();
            // On disk before it is said.
            let kept = self.replica.take_kept();
            let renew = self.replica.stable_seq() > saved;
            match self.replica.memory().filter(|_| renew) {
                Some(memory) => {
                    store.renew(&memory)?;
                    saved = self.replica.stable_seq();
                    renewals += 1;
                }
                None if !kept.is_empty() => {
                    store.append(&kept)?;
                    syncs += 1;
                }
                None => {}
            }
            self.write_proofs()?;
            self.write_audit()?;
            spent.disk += lap();
            if answered {
                self.tell(Answers::Send);
            }
            for s in sends {
                self.send(s.to, s.msg);
            }
            spent.sending += lap();
            if store.log_bytes() > LOG_LIMIT {
                if let Some(memory) = self.replica.memory() {
                    store.renew(&memory)?;
                    renewals += 1;
                }
            }
            let mut st = lock(&self.status);
            st.view = self.replica.view();
            st.executed = self.replica.last_executed();
            st.stable = saved;
            st.stats = self.replica.stats();
            st.excluded.clone_from(&self.proofs);
            (st.syncs, st.renewals, st.spent) = (syncs, renewals, spent);
        }
        Ok(())
    }

    fn tell(&self, a: Answers) {
        if let Some(t) = &self.answers {
            // It ends only after this thread.
            let _ = t.send(a);
        }
    }

    /// Takes the replies out of `sends` and has them signed; whether there
    /// were any.
    fn hand_over_replies(&mut self, sends: &mut Vec<replica::Send>) -> bool {
        if self.liar.is_some() {
            return false;
        }
        let mut replies = Vec::new();
        for s in std::mem::take(sends) {
            match (s.to, s.msg) {
                (Dest::Client(c), Msg::Reply(r)) => {
                    if let Some(out) = self.clients.get(&c) {
                        replies.push((out.clone(), r));
                    }
                }
                (to, msg) => sends.push(replica::Send { to, msg }),
            }
        }
        let any = !replies.is_empty();
        if any {
            self.tell(Answers::Sign(replies));
        }
        any
    }

    fn send(&mut self, to: Dest, msg: Msg) {
        let me = self.replica.id();
        let msgs = match &self.liar {
            Some((b, key)) => alter(*b, key, &self.verifier, me, to, msg)
                .into_iter()
                .map(|(m, _)| m)
                .collect(),
            None => vec![msg],
        };
        for m in msgs {
            let bytes = frame(&m);
            if bytes.len() > MAX_FRAME {
                continue;
            }
            match to {
                Dest::Replica(j) => {
                    let link = self.links.get(j as usize).map(|l| lock(l).clone());
                    if let Some(out) = link.flatten() {
                        // Refused when too much waits: it will be sent again.
                        let _ = out.push(bytes);
                    }
                }
                Dest::Client(c) => {
                    let gone = self.clients.get(&c).is_some_and(|o| !o.push(bytes));
                    if gone {
                        self.clients.remove(&c);
                    }
                }
            }
        }
    }

    fn write_audit(&mut self) -> io::Result<()> {
        let Some(file) = &mut self.audit else {
            return Ok(());
        };
        let mut bytes = Vec::new();
        for (seq, _, batch) in self.replica.take_history() {
            let mut e = Enc::default();
            e.u64(seq);
            encode_batch(&mut e, &batch);
            bytes.extend_from_slice(&(e.0.len() as u32).to_le_bytes());
            bytes.extend_from_slice(&e.0);
        }
        file.write_all(&bytes)
    }

    /// The proof of each exclusion in a file, for `verify_proof` elsewhere.
    fn write_proofs(&mut self) -> io::Result<()> {
        if self.replica.excluded().len() == self.proofs.len() {
            return Ok(());
        }
        for (accused, proof) in self.replica.excluded() {
            if self.proofs.insert(*accused) {
                let mut e = Enc::default();
                proof.encode(&mut e);
                std::fs::write(self.dir.join(format!("proof-{accused}.bin")), e.0)?;
            }
        }
        Ok(())
    }
}

/// The batches in a file written by a replica with [`NodeConfig::audit`],
/// by place. What a kill cut off at the end is left out.
pub fn read_audit(path: &Path) -> io::Result<Vec<(u64, Vec<ClientRequest>)>> {
    let bytes = std::fs::read(path)?;
    let mut all = Vec::new();
    let mut s = &bytes[..];
    while let Ok(body) = read_length(&mut s, MAX_FRAME).and_then(|n| read_body(&mut s, n)) {
        let mut d = Dec(&body);
        let mut read = || Ok::<_, &'static str>((d.u64()?, d.batch()?));
        all.push(read().map_err(io::Error::other)?);
    }
    Ok(all)
}

/// How one client is run.
pub struct ClientConfig {
    pub id: u32,
    pub key: Keypair,
    pub verifier: Verifier,
    pub addrs: Vec<SocketAddr>,
    /// Requests out at once, and to make in all.
    pub window: u64,
    pub requests: u64,
    pub resend_ms: u64,
    /// Gives up after this long.
    pub limit: Duration,
}

/// Sends a client's requests to every replica until each has a result that
/// f + 1 of them agree on. `make` gives the request for a number;
/// `progress` hears of every result.
pub fn run_client(
    cfg: ClientConfig,
    mut make: impl FnMut(u64) -> Request,
    mut progress: impl FnMut(u64),
) -> io::Result<Client> {
    let ClientConfig { id, key, .. } = &cfg;
    let mut client = Client::new(
        *id,
        key.clone(),
        cfg.verifier.clone(),
        cfg.window,
        cfg.resend_ms,
        cfg.requests,
    );
    let stop = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel();
    let links: Links = Arc::new((0..cfg.addrs.len()).map(|_| Mutex::new(None)).collect());
    let mut threads = Vec::new();
    for (j, addr) in cfg.addrs.iter().enumerate() {
        let (links, stop, tx, key) = (links.clone(), stop.clone(), tx.clone(), key.clone());
        let (id, addr) = (*id, *addr);
        threads.push(spawn(format!("replies-{j}"), move || {
            read_replies(&links, &stop, addr, id, j, &key, &tx);
        })?);
    }
    let started = Instant::now();
    let mut outcome = Ok(());
    while !client.done() {
        if started.elapsed() > cfg.limit {
            outcome = Err(io::Error::other(format!(
                "client {}: {} of {} requests answered in time",
                cfg.id,
                client.accepted().len(),
                cfg.requests
            )));
            break;
        }
        let now = started.elapsed().as_millis() as u64;
        for r in client.poll(now, &mut make) {
            let bytes = frame(&Msg::Request(r));
            for l in links.iter() {
                let out = lock(l).clone();
                if let Some(out) = out {
                    let _ = out.push(bytes.clone());
                }
            }
        }
        if let Ok(first) = rx.recv_timeout(Duration::from_millis(5)) {
            for heard in std::iter::once(first).chain(rx.try_iter()) {
                match heard {
                    Heard::Reply(reply) => {
                        let now = started.elapsed().as_millis() as u64;
                        if let Some(n) = client.on_reply(&reply, now) {
                            progress(n);
                        }
                    }
                    // It may have missed what was sent before.
                    Heard::Open(j) => {
                        if let Some(out) = lock(&links[j]).clone() {
                            for r in client.unanswered() {
                                let _ = out.push(frame(&Msg::Request(r.clone())));
                            }
                        }
                    }
                }
            }
        }
    }
    stop.store(true, Ordering::SeqCst);
    cut(&links);
    for t in threads {
        let _ = t.join();
    }
    outcome.map(|()| client)
}

/// What a client's threads tell it.
enum Heard {
    /// A connection to this replica has opened.
    Open(usize),
    Reply(Reply),
}

/// Keeps a client's connection to replica `j` open and passes the replies on.
fn read_replies(
    links: &Links,
    stop: &AtomicBool,
    addr: SocketAddr,
    id: u32,
    j: usize,
    key: &Keypair,
    tx: &Sender<Heard>,
) {
    while !stop.load(Ordering::SeqCst) {
        let open = connect(addr, j as ReplicaId, Dest::Client(id), key).and_then(|s| {
            let out = Outbox::start(s.try_clone()?, format!("requests-{j}"))?;
            Ok((s, out))
        });
        let Ok((mut s, out)) = open else {
            thread::sleep(RETRY);
            continue;
        };
        opened(&links[j], &out, stop);
        let _ = tx.send(Heard::Open(j));
        while let Ok(body) = read_length(&mut s, MAX_FRAME).and_then(|n| read_body(&mut s, n)) {
            let Ok(Msg::Reply(r)) = decode(&body) else {
                break;
            };
            if tx.send(Heard::Reply(r)).is_err() {
                break;
            }
        }
        *lock(&links[j]) = None;
        out.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reads frames until nothing comes for 200 ms.
    fn heard(s: &mut TcpStream) -> Vec<Reply> {
        s.set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        let mut all = Vec::new();
        while let Ok(body) = read_length(s, MAX_FRAME).and_then(|n| read_body(s, n)) {
            match decode(&body) {
                Ok(Msg::Reply(r)) => all.push(r),
                other => panic!("{other:?}"),
            }
        }
        all
    }

    /// A replica on a busy machine may take seconds to ask who one is.
    #[test]
    fn a_slow_greeting_is_waited_for() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let slow = thread::spawn(move || {
            let mut s = l.accept().unwrap().0;
            thread::sleep(Duration::from_secs(3));
            s.write_all(&[1; 32]).unwrap();
            let mut hello = [0; HELLO];
            s.read_exact(&mut hello).unwrap();
        });
        let key = Keypair::from_secret([7; 32]);
        assert!(connect(addr, 0, Dest::Client(1), &key).is_ok());
        slow.join().unwrap();
    }

    /// Replies wait for the word that all they rest on is on disk, come in
    /// their order and signed, and are dropped if that word never comes.
    #[test]
    fn replies_wait_for_the_disk() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = TcpStream::connect(l.local_addr().unwrap()).unwrap();
        let out = Outbox::start(l.accept().unwrap().0, "test".into()).unwrap();
        let key = Keypair::from_secret([7; 32]);
        let public = key.public();
        let (tell, told) = mpsc::channel();
        let t = thread::spawn(move || answer(&told, &key));
        let reply = |client_seq| Reply {
            client: 1,
            client_seq,
            result: Vec::new(),
            replica: 0,
            sig: [0; 64],
        };
        let sign = |seqs: &[u64]| {
            let replies = seqs.iter().map(|s| (out.clone(), reply(*s))).collect();
            tell.send(Answers::Sign(replies)).unwrap();
        };
        sign(&[1, 2]);
        assert!(heard(&mut client).is_empty());
        sign(&[3]);
        tell.send(Answers::Send).unwrap();
        let got = heard(&mut client);
        assert!(got.iter().all(|r| r.verify(&public)));
        let seqs: Vec<u64> = got.iter().map(|r| r.client_seq).collect();
        assert_eq!(seqs, [1, 2, 3]);
        sign(&[4]);
        drop(tell);
        t.join().unwrap();
        assert!(heard(&mut client).is_empty());
    }
}
