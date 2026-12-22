//! A job to try the scheduler with: hashes a seed over and over, keeps a
//! checkpoint, and prints the last hash.
//!
//! example_job SEED ROUNDS [MILLISECONDS-PER-ROUND]
//!
//! With EXAMPLE_JOB_LIES in the environment of its worker, the hash is wrong:
//! the scheduler must find that worker out.

use std::fs;
use std::process::ExitCode;
use std::thread;
use std::time::Duration;

use sentinel_jobs::store::{from_hex, hash, hex};

fn main() -> ExitCode {
    let args: Vec<u64> = std::env::args()
        .skip(1)
        .filter_map(|a| a.parse().ok())
        .collect();
    let (seed, rounds, pause) = match args[..] {
        [s, r] => (s, r, 0),
        [s, r, p] => (s, r, p),
        _ => {
            eprintln!("example_job SEED ROUNDS [MILLISECONDS-PER-ROUND]");
            return ExitCode::FAILURE;
        }
    };
    let file = "checkpoint/state";
    let kept = fs::read_to_string(file).ok().and_then(|s| {
        let (n, h) = s.trim().split_once(' ')?;
        Some((n.parse::<u64>().ok()?, from_hex(h)?))
    });
    let (mut done, mut h) = kept.unwrap_or((0, hash(&seed.to_le_bytes())));
    eprintln!("going on after round {done}");
    while done < rounds {
        h = hash(&h);
        done += 1;
        if pause > 0 {
            thread::sleep(Duration::from_millis(pause));
            // Written beside and renamed: a crash leaves the old one whole.
            let kept = fs::write("checkpoint/new", format!("{done} {}", hex(&h)))
                .and_then(|()| fs::rename("checkpoint/new", file));
            if let Err(e) = kept {
                eprintln!("no checkpoint: {e}");
            }
        }
    }
    if std::env::var_os("EXAMPLE_JOB_LIES").is_some() {
        h = hash(&h);
    }
    println!("{}", hex(&h));
    ExitCode::SUCCESS
}
