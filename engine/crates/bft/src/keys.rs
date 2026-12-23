//! The members of one run: a key pair for every replica and client, made
//! from the operating system's random source and kept in files. The public
//! keys are in `members.txt`; each secret key is in a file of its own that
//! only the member's process needs. A secret is never printed, logged or
//! put into an error.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use crate::crypto::{Keypair, PublicKey};
use crate::proof::Verifier;
use crate::wire::MAX_REPLICAS;

const MEMBERS: &str = "members.txt";

fn bad(why: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, why.into())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(s: &str) -> Option<[u8; 32]> {
    let s = s.as_bytes();
    if s.len() != 64 {
        return None;
    }
    let digit = |c: u8| (c as char).to_digit(16).map(|d| d as u8);
    let mut out = [0; 32];
    for (o, pair) in out.iter_mut().zip(s.chunks(2)) {
        *o = digit(pair[0])? << 4 | digit(pair[1])?;
    }
    Some(out)
}

/// 32 bytes from the operating system's random source.
pub fn random() -> io::Result<[u8; 32]> {
    let mut b = [0; 32];
    getrandom::fill(&mut b).map_err(io::Error::other)?;
    Ok(b)
}

/// The file of a member's secret key; `role` is `replica` or `client`.
fn secret_file(dir: &Path, role: &str, id: u32) -> PathBuf {
    dir.join(format!("{role}-{id}.key"))
}

/// Makes the keys of `replicas` replicas and `clients` clients in `dir`,
/// which must not hold any yet.
pub fn create(dir: &Path, replicas: u32, clients: u32) -> io::Result<Verifier> {
    fs::create_dir_all(dir)?;
    let mut members = String::new();
    for (role, n) in [("replica", replicas), ("client", clients)] {
        for id in 0..n {
            let secret = random()?;
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut f = options.open(secret_file(dir, role, id))?;
            f.write_all(hex(&secret).as_bytes())?;
            let public = Keypair::from_secret(secret).public();
            members.push_str(&format!("{role} {id} {}\n", hex(&public.to_bytes())));
        }
    }
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dir.join(MEMBERS))?;
    f.write_all(members.as_bytes())?;
    verifier(dir)
}

/// The public keys in `dir`.
pub fn verifier(dir: &Path) -> io::Result<Verifier> {
    let text = fs::read_to_string(dir.join(MEMBERS))?;
    let mut replicas = Vec::new();
    let mut clients = BTreeMap::new();
    for (i, line) in text.lines().enumerate() {
        let bad = |why: &str| bad(format!("{MEMBERS} line {}: {why}", i + 1));
        let words: Vec<&str> = line.split(' ').collect();
        let [role, id, key] = words[..] else {
            return Err(bad("not a role, a number and a key"));
        };
        let id: u32 = id.parse().map_err(|_| bad("not a number"))?;
        let key = unhex(key)
            .and_then(PublicKey::from_bytes)
            .ok_or(bad("not a public key"))?;
        match role {
            "replica" if id as usize == replicas.len() => replicas.push(key),
            "client" if !clients.contains_key(&id) => {
                clients.insert(id, key);
            }
            _ => return Err(bad("out of order")),
        }
    }
    if replicas.len() < 4 || replicas.len() > MAX_REPLICAS {
        return Err(bad(format!("{} replicas", replicas.len())));
    }
    Ok(Verifier::new(replicas, clients))
}

/// A member's key pair.
pub fn secret(dir: &Path, role: &str, id: u32) -> io::Result<Keypair> {
    let path = secret_file(dir, role, id);
    let text = fs::read_to_string(&path)?;
    let secret = unhex(text.trim()).ok_or(bad(format!("{} holds no key", path.display())))?;
    Ok(Keypair::from_secret(secret))
}
