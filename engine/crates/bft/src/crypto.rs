//! Signatures and hashes: Ed25519 (`ed25519-dalek`, strict verification)
//! and SHA-256 (`sha2`). Nothing here implements a primitive; this module
//! only fixes how the crate calls them, and remembers signatures that held.

use std::collections::HashSet;
use std::fmt;
use std::mem;
use std::sync::{Arc, Mutex, PoisonError};

use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use sha2::{Digest as _, Sha256};

/// A SHA-256 digest.
pub type Digest = [u8; 32];
/// An Ed25519 signature.
pub type Sig = [u8; 64];

/// SHA-256 of the parts, concatenated.
pub fn sha256(parts: &[&[u8]]) -> Digest {
    let mut h = Sha256::new();
    for p in parts {
        h.update(p);
    }
    h.finalize().into()
}

/// A signing key.
#[derive(Clone)]
pub struct Keypair(SigningKey);

impl Keypair {
    pub fn from_secret(secret: [u8; 32]) -> Self {
        Self(SigningKey::from_bytes(&secret))
    }

    /// A key derived from a seed, for simulations and tests only: anyone
    /// who knows the seed knows the key.
    pub fn derived(kind: &str, seed: u64, id: u32) -> Self {
        let secret = sha256(&[
            b"sentinel-bft simulation key",
            kind.as_bytes(),
            &seed.to_le_bytes(),
            &id.to_le_bytes(),
        ]);
        Self::from_secret(secret)
    }

    pub fn public(&self) -> PublicKey {
        PublicKey {
            key: self.0.verifying_key(),
            known: None,
        }
    }

    pub fn sign(&self, message: &[u8]) -> Sig {
        self.0.sign(message).to_bytes()
    }
}

/// Signatures that passed the strict check, by the hash of key, signature and
/// message, so that none is checked twice. Only passes are kept: a signature
/// found here is one the check accepts, and one not found is checked. Shared
/// between threads. It holds the last ones, between half of `most` and
/// `most`, and forgets the older ones.
pub struct Known {
    parts: [Mutex<Generations>; PARTS],
    /// Largest number in one generation of a part.
    most: usize,
}

/// Parts with a lock each, so that threads seldom wait for one another.
const PARTS: usize = 16;

#[derive(Default)]
struct Generations {
    new: HashSet<Digest>,
    old: HashSet<Digest>,
}

impl Known {
    pub fn new(most: usize) -> Self {
        Self {
            parts: std::array::from_fn(|_| Mutex::default()),
            most: (most / PARTS / 2).max(1),
        }
    }

    fn part(&self, d: &Digest) -> &Mutex<Generations> {
        &self.parts[usize::from(d[0]) % PARTS]
    }

    fn contains(&self, d: &Digest) -> bool {
        let g = self.part(d).lock().unwrap_or_else(PoisonError::into_inner);
        g.new.contains(d) || g.old.contains(d)
    }

    fn insert(&self, d: Digest) {
        let mut g = self.part(&d).lock().unwrap_or_else(PoisonError::into_inner);
        if g.new.len() >= self.most {
            g.old = mem::take(&mut g.new);
        }
        g.new.insert(d);
    }

    /// Signatures remembered now.
    pub fn len(&self) -> usize {
        let of = |p: &Mutex<Generations>| {
            let g = p.lock().unwrap_or_else(PoisonError::into_inner);
            g.new.len() + g.old.len()
        };
        self.parts.iter().map(of).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// A verifying key.
#[derive(Clone)]
pub struct PublicKey {
    key: VerifyingKey,
    known: Option<Arc<Known>>,
}

impl PartialEq for PublicKey {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key
    }
}

impl Eq for PublicKey {}

impl fmt::Debug for PublicKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("PublicKey").field(&self.key).finish()
    }
}

impl PublicKey {
    /// The same key; signatures that hold are remembered in `known`.
    pub fn remembering(&self, known: &Arc<Known>) -> Self {
        Self {
            key: self.key,
            known: Some(known.clone()),
        }
    }

    pub fn known(&self) -> Option<&Known> {
        self.known.as_deref()
    }

    /// Strict verification: rejects non-canonical signatures and weak keys,
    /// so a signature cannot be altered into a second valid one.
    pub fn verify(&self, message: &[u8], sig: &Sig) -> bool {
        let Some(known) = &self.known else {
            return self.check(message, sig);
        };
        // Key and signature have fixed lengths, so no two cases share bytes.
        let d = sha256(&[self.key.as_bytes(), sig, message]);
        if known.contains(&d) {
            return true;
        }
        let holds = self.check(message, sig);
        if holds {
            known.insert(d);
        }
        holds
    }

    fn check(&self, message: &[u8], sig: &Sig) -> bool {
        self.key
            .verify_strict(message, &Signature::from_bytes(sig))
            .is_ok()
    }

    pub fn to_bytes(&self) -> [u8; 32] {
        self.key.to_bytes()
    }

    /// None if the bytes are no key, or a weak one that would make some
    /// signatures hold for every message.
    pub fn from_bytes(bytes: [u8; 32]) -> Option<Self> {
        let key = VerifyingKey::from_bytes(&bytes).ok()?;
        (!key.is_weak()).then_some(Self { key, known: None })
    }
}
