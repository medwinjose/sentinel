//! What a replica must remember to stay honest after a restart, on files.
//!
//! A replica that forgot what it had signed could sign the opposite. So it
//! writes down, before it says so, every header it accepts, every batch it
//! prepared, every view it leaves or enters and every replica it excluded
//! ([`Kept`]); what else it says follows from these. The caller appends the
//! records of a step, waits for the disk, and only then sends the step's
//! messages.
//!
//! The files of one generation are `gen-<n>.bin`, a stable checkpoint with
//! its certificate, the state there and what was known above it, and
//! `log-<n>.bin`, the records since. A new generation is written whole
//! before the old one is removed. Recovery takes the newest generation. A
//! record cut off at the end of the log was never acted on and is dropped;
//! anything else that does not check out is an error, because going on
//! without it could contradict what the replica has signed.

use std::io;

use sentinel_gateway::storage::Storage;
use sentinel_gateway::wal::crc32;

use crate::crypto::Digest;
use crate::msg::{CheckpointMsg, Enc, Header, NewView, Proposal, Vote};
use crate::proof::Proof;
use crate::wire::{Dec, Decoded, MAX_REPLICAS, MAX_SLOTS};

/// One thing a replica may not forget.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Kept {
    /// A header accepted in its view, with the batch: the replica's prepare,
    /// or as primary its proposal, says so.
    Accepted(Proposal),
    /// The prepares of 2f backups for a header accepted before: the
    /// replica's commit says so.
    Prepared { header: Header, prepares: Vec<Vote> },
    /// The replica asked for this view and votes in no earlier one.
    Leaving(u64),
    /// It entered the view this message starts.
    Entered(Box<NewView>),
    /// It excluded the replica the proof convicts.
    Excluded(Box<Proof>),
}

/// A stable checkpoint: its number, the state's digest, the 2f + 1
/// checkpoint messages and the state itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stable {
    pub seq: u64,
    pub digest: Digest,
    pub cert: Vec<CheckpointMsg>,
    pub state: Vec<u8>,
}

/// Everything a replica has to remember at one moment.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Memory {
    /// None before the first stable checkpoint.
    pub stable: Option<Stable>,
    pub kept: Vec<Kept>,
}

impl Kept {
    fn encode(&self, e: &mut Enc) {
        match self {
            Kept::Accepted(p) => {
                e.u8(1);
                p.encode(e);
            }
            Kept::Prepared { header, prepares } => {
                e.u8(2);
                header.encode(e);
                e.count(prepares.len());
                for v in prepares {
                    v.encode(e);
                }
            }
            Kept::Leaving(view) => {
                e.u8(3);
                e.u64(*view);
            }
            Kept::Entered(nv) => {
                e.u8(4);
                nv.encode(e);
            }
            Kept::Excluded(p) => {
                e.u8(5);
                p.encode(e);
            }
        }
    }

    fn decode(d: &mut Dec) -> Decoded<Self> {
        Ok(match d.u8()? {
            1 => Kept::Accepted(d.proposal()?),
            2 => Kept::Prepared {
                header: d.header()?,
                prepares: d.votes()?,
            },
            3 => Kept::Leaving(d.u64()?),
            4 => Kept::Entered(Box::new(d.new_view()?)),
            5 => Kept::Excluded(Box::new(d.proof()?)),
            _ => return Err("unknown record"),
        })
    }
}

impl Memory {
    pub fn encode(&self) -> Vec<u8> {
        let mut e = Enc::default();
        match &self.stable {
            None => e.u8(0),
            Some(s) => {
                e.u8(1);
                e.u64(s.seq);
                e.raw(&s.digest);
                e.count(s.cert.len());
                for c in &s.cert {
                    c.encode(&mut e);
                }
                e.bytes(&s.state);
            }
        }
        e.count(self.kept.len());
        for k in &self.kept {
            k.encode(&mut e);
        }
        e.0
    }

    pub fn decode(bytes: &[u8]) -> Decoded<Self> {
        let mut d = Dec(bytes);
        let stable = match d.u8()? {
            0 => None,
            1 => Some(Stable {
                seq: d.u64()?,
                digest: d.digest()?,
                cert: d.checkpoints()?,
                state: d.bytes()?.to_vec(),
            }),
            _ => return Err("neither with nor without a checkpoint"),
        };
        // Per place a few records, and one per replica and view at most.
        let n = d.count(9, 64 * MAX_SLOTS + 2 * MAX_REPLICAS)?;
        let kept = (0..n)
            .map(|_| Kept::decode(&mut d))
            .collect::<Decoded<_>>()?;
        d.end()?;
        Ok(Self { stable, kept })
    }
}

const MAGIC: [u8; 8] = *b"SNTLBFG1";
/// Of a generation: magic, length, checksum of the content.
const GEN_HEADER: usize = 20;
/// Of a record: length, checksum of the content, checksum of these two.
const LOG_HEADER: usize = 12;

fn gen_name(n: u64) -> String {
    format!("gen-{n:020}.bin")
}

fn log_name(n: u64) -> String {
    format!("log-{n:020}.bin")
}

fn number(name: &str, prefix: &str) -> Option<u64> {
    let digits = name.strip_prefix(prefix)?.strip_suffix(".bin")?;
    (digits.len() == 20).then(|| digits.parse().ok()).flatten()
}

fn damaged(name: &str, why: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("{name}: {why}"))
}

/// The number of `N` bytes at `at`, if they are there.
fn get<const N: usize>(b: &[u8], at: usize) -> Option<[u8; N]> {
    b.get(at..at + N)?.try_into().ok()
}

fn get_u32(b: &[u8], at: usize) -> Option<u32> {
    get(b, at).map(u32::from_le_bytes)
}

/// The files of one replica.
pub struct Store<S> {
    files: S,
    generation: u64,
    log_bytes: u64,
    stable_seq: u64,
}

impl<S: Storage> Store<S> {
    /// Opens the files and reads what the replica has to remember; an empty
    /// memory if there are none.
    pub fn open(files: S) -> io::Result<(Self, Memory)> {
        let names = files.list()?;
        let newest = names.iter().filter_map(|n| number(n, "gen-")).max();
        let generation = newest.unwrap_or(0);
        let mut memory = match newest {
            None => {
                if let Some(n) = names
                    .iter()
                    .filter_map(|n| number(n, "log-"))
                    .find(|n| *n > 0)
                {
                    return Err(damaged(&log_name(n), "its generation is missing"));
                }
                Memory::default()
            }
            Some(n) => {
                let name = gen_name(n);
                let bytes = files.read(&name)?;
                let content = bytes.get(GEN_HEADER..).unwrap_or_default();
                let whole = bytes.starts_with(&MAGIC)
                    && get(&bytes, 8).map(u64::from_le_bytes) == Some(content.len() as u64)
                    && get_u32(&bytes, 16) == Some(crc32(content));
                if !whole {
                    return Err(damaged(&name, "it does not check out"));
                }
                Memory::decode(content).map_err(|e| damaged(&name, e))?
            }
        };
        let mut store = Self {
            files,
            generation,
            log_bytes: 0,
            stable_seq: memory.stable.as_ref().map_or(0, |s| s.seq),
        };
        store.read_log(&mut memory, names.contains(&log_name(generation)))?;
        store.remove_older(&names)?;
        Ok((store, memory))
    }

    /// Reads the generation's log and cuts off a record that was not
    /// written whole.
    fn read_log(&mut self, memory: &mut Memory, exists: bool) -> io::Result<()> {
        if !exists {
            return Ok(());
        }
        let name = log_name(self.generation);
        let bytes = self.files.read(&name)?;
        let mut at = 0;
        while at < bytes.len() {
            let rest = &bytes[at..];
            let whole = rest.len() >= LOG_HEADER && !rest.iter().all(|b| *b == 0);
            if !whole {
                break;
            }
            if get_u32(rest, 8) != Some(crc32(&rest[..8])) {
                return Err(damaged(&name, format!("damaged record at byte {at}")));
            }
            let len = get_u32(rest, 0).unwrap_or(0) as usize;
            let Some(content) = rest.get(LOG_HEADER..LOG_HEADER + len) else {
                break;
            };
            if get_u32(rest, 4) != Some(crc32(content)) {
                return Err(damaged(&name, format!("damaged record at byte {at}")));
            }
            let mut d = Dec(content);
            let kept = Kept::decode(&mut d).and_then(|k| d.end().map(|()| k));
            memory
                .kept
                .push(kept.map_err(|e| damaged(&name, format!("{e} at byte {at}")))?);
            at += LOG_HEADER + len;
        }
        if at < bytes.len() {
            self.files.truncate(&name, at as u64)?;
        }
        self.log_bytes = at as u64;
        Ok(())
    }

    fn remove_older(&mut self, names: &[String]) -> io::Result<()> {
        for name in names {
            let n = number(name, "gen-").or_else(|| number(name, "log-"));
            if n.is_some_and(|n| n < self.generation) {
                self.files.remove(name)?;
            }
        }
        Ok(())
    }

    /// Appends the records and waits until they are on disk. After an error
    /// the replica may say nothing more.
    pub fn append(&mut self, records: &[Kept]) -> io::Result<()> {
        if records.is_empty() {
            return Ok(());
        }
        let mut bytes = Vec::new();
        for r in records {
            let mut e = Enc::default();
            r.encode(&mut e);
            let len = u32::try_from(e.0.len()).map_err(io::Error::other)?;
            let start = bytes.len();
            bytes.extend_from_slice(&len.to_le_bytes());
            bytes.extend_from_slice(&crc32(&e.0).to_le_bytes());
            let sum = crc32(&bytes[start..]);
            bytes.extend_from_slice(&sum.to_le_bytes());
            bytes.extend_from_slice(&e.0);
        }
        let name = log_name(self.generation);
        self.files.append(&name, &bytes)?;
        self.log_bytes += bytes.len() as u64;
        self.files.sync(&name)
    }

    /// Starts a new generation from all the replica has to remember, and
    /// removes the one before.
    pub fn renew(&mut self, memory: &Memory) -> io::Result<()> {
        let content = memory.encode();
        let mut bytes = Vec::with_capacity(GEN_HEADER + content.len());
        bytes.extend_from_slice(&MAGIC);
        bytes.extend_from_slice(&(content.len() as u64).to_le_bytes());
        bytes.extend_from_slice(&crc32(&content).to_le_bytes());
        bytes.extend_from_slice(&content);
        let old = self.generation;
        self.files.write_atomic(&gen_name(old + 1), &bytes)?;
        self.generation = old + 1;
        self.log_bytes = 0;
        self.stable_seq = memory.stable.as_ref().map_or(0, |s| s.seq);
        self.files.remove(&log_name(old))?;
        self.files.remove(&gen_name(old))
    }

    /// Length of the log of the newest generation.
    pub fn log_bytes(&self) -> u64 {
        self.log_bytes
    }

    /// The checkpoint the newest generation starts from.
    pub fn stable_seq(&self) -> u64 {
        self.stable_seq
    }

    /// Puts other files in place of its own: what a crash left.
    pub fn replace_files(&mut self, files: S) {
        self.files = files;
    }

    pub fn files(&self) -> &S {
        &self.files
    }

    pub fn into_files(self) -> S {
        self.files
    }
}
