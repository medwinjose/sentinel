//! A worker's process: takes jobs from the cluster and runs them as
//! processes of their own.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use crate::spec::Spec;
use crate::store::Store;
use crate::table::{Hash, Needs};
use crate::worker::{Work, Worker};
use crate::Link;

pub struct WorkerConfig {
    pub offer: Needs,
    /// Different at every start under the same client id.
    pub nonce: u64,
    pub renew_ms: u64,
    /// The programs jobs may run: name and path. Whoever reaches the
    /// cluster's port can submit jobs, so nothing else is ever started.
    pub programs: BTreeMap<String, PathBuf>,
    /// A program that calls [`guard`] when its first argument is `exec`.
    pub guard: PathBuf,
}

/// Runs a program and ends it when standard input closes; its exit code, or
/// none if it was ended. Every job runs under one of these, whose input the
/// worker holds: a worker that is killed takes its jobs with it.
pub fn guard(program: &OsStr, args: &[OsString]) -> io::Result<Option<i32>> {
    let mut job = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .spawn()?;
    let alive = until_input_ends();
    loop {
        if let Some(status) = job.try_wait()? {
            return Ok(status.code());
        }
        if !alive.load(Ordering::SeqCst) {
            job.kill()?;
            job.wait()?;
            return Ok(None);
        }
        thread::sleep(LOOK);
    }
}

/// Turns false when standard input closes: when the process that holds the
/// other end lets go of it or is gone.
pub fn until_input_ends() -> Arc<AtomicBool> {
    let alive = Arc::new(AtomicBool::new(true));
    let shared = alive.clone();
    thread::spawn(move || {
        let mut b = [0; 64];
        while matches!(io::stdin().read(&mut b), Ok(n) if n > 0) {}
        shared.store(false, Ordering::SeqCst);
    });
    alive
}

/// Ends a job and waits until it is gone.
fn stop(mut job: Child) {
    drop(job.stdin.take());
    let _ = job.wait();
}

/// Between two looks at the running processes.
const LOOK: Duration = Duration::from_millis(5);

fn start(
    store: &Store,
    cfg: &WorkerConfig,
    (table, lease): (u64, u64),
    spec: &Hash,
    resume: u64,
) -> io::Result<Child> {
    let bad = |e: String| io::Error::new(io::ErrorKind::InvalidData, e);
    let spec = Spec::decode(&store.get(spec)?).map_err(bad)?;
    let program = cfg
        .programs
        .get(&spec.program)
        .ok_or_else(|| bad(format!("program {:?} is not allowed here", spec.program)))?;
    let dir = store.start_lease(table, lease, resume)?;
    Command::new(&cfg.guard)
        .arg("exec")
        .arg(program)
        .args(&spec.args)
        .envs(spec.env)
        .current_dir(&dir)
        .stdin(Stdio::piped())
        .stdout(File::create(dir.join("stdout"))?)
        .stderr(File::create(dir.join("stderr"))?)
        .spawn()
}

/// The result of a process that ended well.
fn result(store: &Store, (table, lease): (u64, u64)) -> io::Result<Hash> {
    let dir = store.lease(table, lease);
    let file = dir.join("result");
    let bytes = fs::read(if file.is_file() {
        file
    } else {
        dir.join("stdout")
    })?;
    store.put(&bytes)
}

/// Works until the table excludes the worker or `go_on` says no.
pub fn work(
    link: &mut Link,
    store: &Store,
    cfg: &WorkerConfig,
    mut go_on: impl FnMut() -> bool,
    mut log: impl FnMut(String),
) {
    let mut worker = Worker::new(cfg.offer, cfg.nonce, cfg.renew_ms);
    let mut children: BTreeMap<u64, (u64, Child)> = BTreeMap::new();
    let mut todo = vec![worker.start(link.now_ms())];
    let mut quit = false;
    while !quit && go_on() {
        for w in std::mem::take(&mut todo) {
            match w {
                Work::Send(r) => link.send(r),
                Work::Start {
                    table,
                    lease,
                    spec,
                    resume,
                    ..
                } => match start(store, cfg, (table, lease), &spec, resume) {
                    Ok(c) => {
                        log(format!("lease {lease} started, resuming from {resume}"));
                        children.insert(lease, (table, c));
                    }
                    Err(e) => {
                        log(format!("lease {lease} did not start: {e}"));
                        todo.extend(worker.on_finished(lease, None, link.now_ms()));
                    }
                },
                Work::Stop(lease) => {
                    log(format!("lease {lease} stopped"));
                    if let Some((_, c)) = children.remove(&lease) {
                        stop(c);
                    }
                }
                Work::Quit => {
                    log("excluded: this worker's results were wrong".into());
                    quit = true;
                }
            }
        }
        for r in link.poll(LOOK) {
            todo.extend(worker.on_report(r, link.now_ms()));
        }
        let ended: Vec<(u64, u64, bool)> = children
            .iter_mut()
            .filter_map(|(l, (t, c))| match c.try_wait() {
                Ok(Some(status)) => Some((*t, *l, status.success())),
                Ok(None) => None,
                Err(_) => Some((*t, *l, false)),
            })
            .collect();
        for (table, lease, ok) in ended {
            children.remove(&lease);
            let hash = match ok {
                true => result(store, (table, lease)),
                false => Err(io::ErrorKind::Other.into()),
            };
            if hash.is_ok() {
                log(format!("lease {lease} done"));
                let _ = store.end_lease(table, lease);
            } else {
                log(format!("lease {lease} failed"));
            }
            todo.extend(worker.on_finished(lease, hash.ok(), link.now_ms()));
        }
        if link.up() {
            todo.extend(worker.on_tick(link.now_ms()));
        }
    }
    for (_, c) in children.into_values() {
        stop(c);
    }
}
