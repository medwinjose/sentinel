//! The folder that nodes' clients share: job descriptions and results in
//! files named by their SHA-256, and a folder per lease for a job at work.
//! The replicated log holds the hashes only.

use std::fs::{self, File};
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use sha2::{Digest, Sha256};

use crate::table::Hash;

pub fn hex(h: &Hash) -> String {
    h.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn from_hex(s: &str) -> Option<Hash> {
    let mut h = [0; 32];
    if s.len() != 64 || !s.is_ascii() {
        return None;
    }
    for (i, b) in h.iter_mut().enumerate() {
        *b = u8::from_str_radix(s.get(2 * i..2 * i + 2)?, 16).ok()?;
    }
    Some(h)
}

pub fn hash(bytes: &[u8]) -> Hash {
    Sha256::digest(bytes).into()
}

#[derive(Clone, Debug)]
pub struct Store {
    files: PathBuf,
    leases: PathBuf,
}

/// Tells apart the temporary files of one process.
static NEXT: AtomicU64 = AtomicU64::new(0);

impl Store {
    pub fn open(dir: &Path) -> io::Result<Self> {
        let s = Self {
            files: dir.join("files"),
            leases: dir.join("leases"),
        };
        fs::create_dir_all(&s.files)?;
        fs::create_dir_all(&s.leases)?;
        // Processes run in other folders than this one.
        Ok(Self {
            files: std::path::absolute(&s.files)?,
            leases: std::path::absolute(&s.leases)?,
        })
    }

    pub fn path(&self, h: &Hash) -> PathBuf {
        self.files.join(hex(h))
    }

    /// Keeps `bytes` and returns their hash. The file appears whole or not
    /// at all, and is on disk when this returns.
    pub fn put(&self, bytes: &[u8]) -> io::Result<Hash> {
        let h = hash(bytes);
        if self.get(&h).is_ok() {
            return Ok(h);
        }
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let tmp = self.files.join(format!("tmp-{}-{n}", std::process::id()));
        let mut f = File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        drop(f);
        match fs::rename(&tmp, self.path(&h)) {
            Ok(()) => Ok(h),
            // Another process kept the same bytes first.
            Err(_) if self.get(&h).is_ok() => fs::remove_file(&tmp).map(|()| h),
            Err(e) => Err(e),
        }
    }

    /// The bytes with this hash; an error if the file holds others.
    pub fn get(&self, h: &Hash) -> io::Result<Vec<u8>> {
        let bytes = fs::read(self.path(h))?;
        if hash(&bytes) != *h {
            let what = format!("{} does not hold what its name says", hex(h));
            return Err(io::Error::new(ErrorKind::InvalidData, what));
        }
        Ok(bytes)
    }

    /// The folder of a lease of a job table.
    pub fn lease(&self, table: u64, lease: u64) -> PathBuf {
        self.leases.join(format!("{table:016x}-{lease}"))
    }

    /// A new folder for a lease, holding a copy of the checkpoint lease
    /// `resume` left, if it left one.
    pub fn start_lease(&self, table: u64, lease: u64, resume: u64) -> io::Result<PathBuf> {
        let dir = self.lease(table, lease);
        fs::create_dir(&dir)?;
        fs::create_dir(dir.join("checkpoint"))?;
        let from = self.lease(table, resume).join("checkpoint");
        if resume != 0 && from.is_dir() {
            copy(&from, &dir.join("checkpoint"))?;
        }
        Ok(dir)
    }

    /// Removes the folder of a lease that ended with a result.
    pub fn end_lease(&self, table: u64, lease: u64) -> io::Result<()> {
        fs::remove_dir_all(self.lease(table, lease))
    }
}

/// Copies the files and folders in `from` into the folder `to`.
fn copy(from: &Path, to: &Path) -> io::Result<()> {
    for f in fs::read_dir(from)? {
        let f = f?;
        let (kind, to) = (f.file_type()?, to.join(f.file_name()));
        if kind.is_dir() {
            fs::create_dir(&to)?;
            copy(&f.path(), &to)?;
        } else if kind.is_file() {
            fs::copy(f.path(), to)?;
        }
    }
    Ok(())
}
