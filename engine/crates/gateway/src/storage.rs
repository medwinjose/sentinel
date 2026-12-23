//! The file operations the write-ahead log and the snapshots need, behind
//! one trait: [`DirStorage`] keeps the files in a directory, [`MemStorage`]
//! keeps them in memory and can simulate a crash, so recovery can be tested
//! at every byte offset and the disk can later be replaced by a simulation.

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};

pub trait Storage {
    /// Names of the files present, in no particular order.
    fn list(&self) -> io::Result<Vec<String>>;
    /// The whole content of a file.
    fn read(&self, name: &str) -> io::Result<Vec<u8>>;
    /// Appends to a file, creating it if it does not exist. When this
    /// returns, the bytes are with the operating system (they survive a crash
    /// of the process, not necessarily a power loss).
    fn append(&mut self, name: &str, bytes: &[u8]) -> io::Result<()>;
    /// Makes everything appended to the file so far durable.
    fn sync(&mut self, name: &str) -> io::Result<()>;
    /// Cuts a file to `len` bytes and makes the cut durable.
    fn truncate(&mut self, name: &str, len: u64) -> io::Result<()>;
    /// Replaces a file as a whole: after a crash it holds either its old
    /// content (or does not exist) or all of `bytes`, never a mixture.
    fn write_atomic(&mut self, name: &str, bytes: &[u8]) -> io::Result<()>;
    fn remove(&mut self, name: &str) -> io::Result<()>;
}

/// Files in one directory. Appends go straight to the file (no user-space
/// buffer); `sync` is `File::sync_data`. A newly created file's directory
/// entry is synced on Unix; on Windows the standard library cannot open a
/// directory to sync it.
pub struct DirStorage {
    dir: PathBuf,
    open: HashMap<String, File>,
}

impl DirStorage {
    /// Uses `dir`, creating it if needed.
    pub fn open(dir: impl Into<PathBuf>) -> io::Result<Self> {
        let dir = dir.into();
        fs::create_dir_all(&dir)?;
        Ok(Self {
            dir,
            open: HashMap::new(),
        })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Closes the file; the next use opens it again.
    pub fn close(&mut self, name: &str) {
        self.open.remove(name);
    }

    fn handle(&mut self, name: &str) -> io::Result<&mut File> {
        if !self.open.contains_key(name) {
            let path = self.dir.join(name);
            let created = !path.exists();
            let f = OpenOptions::new().create(true).append(true).open(&path)?;
            if created {
                sync_dir(&self.dir)?;
            }
            self.open.insert(name.to_string(), f);
        }
        self.open
            .get_mut(name)
            .ok_or_else(|| io::Error::other("file handle missing"))
    }
}

#[cfg(unix)]
fn sync_dir(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}

#[cfg(not(unix))]
fn sync_dir(_dir: &Path) -> io::Result<()> {
    Ok(())
}

impl Storage for DirStorage {
    fn list(&self) -> io::Result<Vec<String>> {
        let mut out = Vec::new();
        for entry in fs::read_dir(&self.dir)? {
            let entry = entry?;
            if entry.file_type()?.is_file() {
                if let Some(name) = entry.file_name().to_str() {
                    out.push(name.to_string());
                }
            }
        }
        Ok(out)
    }

    fn read(&self, name: &str) -> io::Result<Vec<u8>> {
        fs::read(self.dir.join(name))
    }

    fn append(&mut self, name: &str, bytes: &[u8]) -> io::Result<()> {
        self.handle(name)?.write_all(bytes)
    }

    fn sync(&mut self, name: &str) -> io::Result<()> {
        self.handle(name)?.sync_data()
    }

    fn truncate(&mut self, name: &str, len: u64) -> io::Result<()> {
        self.open.remove(name);
        let f = OpenOptions::new().write(true).open(self.dir.join(name))?;
        f.set_len(len)?;
        f.sync_all()
    }

    fn write_atomic(&mut self, name: &str, bytes: &[u8]) -> io::Result<()> {
        self.open.remove(name);
        let tmp = self.dir.join(format!("{name}.tmp"));
        {
            let mut f = File::create(&tmp)?;
            f.write_all(bytes)?;
            f.sync_all()?;
        }
        fs::rename(&tmp, self.dir.join(name))?;
        sync_dir(&self.dir)
    }

    fn remove(&mut self, name: &str) -> io::Result<()> {
        self.open.remove(name);
        match fs::remove_file(self.dir.join(name)) {
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
            r => r,
        }
    }
}

#[derive(Clone, Debug, Default)]
struct MemFile {
    data: Vec<u8>,
    /// Bytes made durable by `sync`, `truncate` or `write_atomic`.
    durable: usize,
}

/// Files in memory. Each file remembers how many of its bytes are durable,
/// so [`MemStorage::crash`] can build the files a crash would leave.
#[derive(Clone, Debug, Default)]
pub struct MemStorage {
    files: BTreeMap<String, MemFile>,
    /// Number of `sync` calls, for tests of the sync policy.
    syncs: u64,
}

impl MemStorage {
    pub fn new() -> Self {
        Self::default()
    }

    /// The files after a crash: each keeps its durable bytes plus the first
    /// `keep(name, unsynced)` of the bytes not yet synced (capped at
    /// `unsynced`). A file with no durable byte and nothing kept is gone.
    pub fn crash(&self, mut keep: impl FnMut(&str, usize) -> usize) -> MemStorage {
        let mut files = BTreeMap::new();
        for (name, f) in &self.files {
            let unsynced = f.data.len() - f.durable;
            let len = f.durable + keep(name, unsynced).min(unsynced);
            if len > 0 || f.durable > 0 {
                files.insert(
                    name.clone(),
                    MemFile {
                        data: f.data[..len].to_vec(),
                        durable: len,
                    },
                );
            }
        }
        MemStorage { files, syncs: 0 }
    }

    /// Sets a file's content, all of it durable (for building test cases).
    pub fn put(&mut self, name: &str, bytes: Vec<u8>) {
        let durable = bytes.len();
        self.files.insert(
            name.to_string(),
            MemFile {
                data: bytes,
                durable,
            },
        );
    }

    /// Makes the first `len` bytes of a file durable: a sync that was asked
    /// for when the file held that many bytes and finishes only now.
    pub fn sync_to(&mut self, name: &str, len: u64) {
        if let Some(f) = self.files.get_mut(name) {
            let len = usize::try_from(len).unwrap_or(usize::MAX);
            f.durable = f.durable.max(len.min(f.data.len()));
            self.syncs += 1;
        }
    }

    /// A file's content, if it exists.
    pub fn get(&self, name: &str) -> Option<&[u8]> {
        self.files.get(name).map(|f| f.data.as_slice())
    }

    /// How many bytes of the file are durable.
    pub fn durable_len(&self, name: &str) -> usize {
        self.files.get(name).map_or(0, |f| f.durable)
    }

    pub fn syncs(&self) -> u64 {
        self.syncs
    }
}

fn not_found(name: &str) -> io::Error {
    io::Error::new(ErrorKind::NotFound, format!("no file {name}"))
}

impl Storage for MemStorage {
    fn list(&self) -> io::Result<Vec<String>> {
        Ok(self.files.keys().cloned().collect())
    }

    fn read(&self, name: &str) -> io::Result<Vec<u8>> {
        self.files
            .get(name)
            .map(|f| f.data.clone())
            .ok_or_else(|| not_found(name))
    }

    fn append(&mut self, name: &str, bytes: &[u8]) -> io::Result<()> {
        self.files
            .entry(name.to_string())
            .or_default()
            .data
            .extend_from_slice(bytes);
        Ok(())
    }

    fn sync(&mut self, name: &str) -> io::Result<()> {
        let f = self.files.get_mut(name).ok_or_else(|| not_found(name))?;
        f.durable = f.data.len();
        self.syncs += 1;
        Ok(())
    }

    fn truncate(&mut self, name: &str, len: u64) -> io::Result<()> {
        let f = self.files.get_mut(name).ok_or_else(|| not_found(name))?;
        let len = usize::try_from(len).unwrap_or(usize::MAX).min(f.data.len());
        f.data.truncate(len);
        f.durable = len;
        Ok(())
    }

    fn write_atomic(&mut self, name: &str, bytes: &[u8]) -> io::Result<()> {
        self.put(name, bytes.to_vec());
        Ok(())
    }

    fn remove(&mut self, name: &str) -> io::Result<()> {
        self.files.remove(name);
        Ok(())
    }
}
