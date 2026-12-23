//! Signatures and hashes: Ed25519 (`ed25519-dalek`, strict verification)
//! and SHA-256 (`sha2`). Nothing here implements a primitive; this module
//! only fixes how the crate calls them.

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
        PublicKey(self.0.verifying_key())
    }

    pub fn sign(&self, message: &[u8]) -> Sig {
        self.0.sign(message).to_bytes()
    }
}

/// A verifying key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PublicKey(VerifyingKey);

impl PublicKey {
    /// Strict verification: rejects non-canonical signatures and weak keys,
    /// so a signature cannot be altered into a second valid one.
    pub fn verify(&self, message: &[u8], sig: &Sig) -> bool {
        self.0
            .verify_strict(message, &Signature::from_bytes(sig))
            .is_ok()
    }

    pub fn to_bytes(&self) -> [u8; 32] {
        self.0.to_bytes()
    }

    /// None if the bytes are no key, or a weak one that would make some
    /// signatures hold for every message.
    pub fn from_bytes(bytes: [u8; 32]) -> Option<Self> {
        let key = VerifyingKey::from_bytes(&bytes).ok()?;
        (!key.is_weak()).then_some(Self(key))
    }
}
