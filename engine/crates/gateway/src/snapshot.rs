//! Snapshots of the gateway's state and recovery from a snapshot plus the
//! write-ahead log.
//!
//! A snapshot `snap-<sequence number, 20 digits>.bin` holds the gateway's
//! state after that log record: magic `SNTLSNP3`, the sequence number (u64),
//! the payload length (u64), the payload's CRC-32 (u32), then the payload,
//! the canonical encoding of [`Gateway::encode_state`]. It is written to a
//! temporary file, synced and renamed, after the log has been synced, so it
//! never covers a record that is not durable.
//!
//! Recovery takes the newest snapshot that checks out (newer ones that do
//! not are skipped and reported), then applies every later record of the log
//! in order through the gateway, which rebuilds the book, the order maps and
//! each session's request number and reports.
//!
//! The two newest snapshots are kept, and the log from the older one on:
//! after each snapshot the segments behind the older one are removed. If the
//! newest snapshot does not check out, the older one and the log still give
//! the state. A log whose first records are gone is accepted only behind a
//! snapshot that covers them.

use std::io;

use crate::gateway::{Gateway, GatewayConfig};
use crate::storage::Storage;
use crate::wal::{
    corrupt, crc32, scan_any, LogScan, Record, SyncPolicy, Torn, Wal, WalError, MAX_SEQ,
};

const SNAP_MAGIC: [u8; 8] = *b"SNTLSNP3";
const SNAP_HEADER: usize = 28;
/// Snapshots kept: the newest and the one before it.
pub(crate) const SNAPSHOTS_KEPT: usize = 2;

/// Little-endian encoder for the canonical state encoding.
#[derive(Default)]
pub struct Enc(pub Vec<u8>);

impl Enc {
    pub fn u8(&mut self, v: u8) {
        self.0.push(v);
    }
    pub fn u32(&mut self, v: u32) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    pub fn u64(&mut self, v: u64) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    pub fn i64(&mut self, v: i64) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    pub fn bytes(&mut self, v: &[u8]) {
        self.0.extend_from_slice(v);
    }
}

/// Decoder that fails on short input instead of reading zeros.
pub struct Dec<'a>(pub &'a [u8]);

/// Largest counter or position a decoded state may hold. No run gets near it,
/// and what counts on from it cannot overflow.
pub const MAX_COUNTER: u64 = 1 << 62;

/// Why a state encoding could not be decoded.
pub type DecResult<T> = Result<T, &'static str>;

impl<'a> Dec<'a> {
    pub fn take(&mut self, n: usize) -> DecResult<&'a [u8]> {
        if self.0.len() < n {
            return Err("state ends early");
        }
        let (head, rest) = self.0.split_at(n);
        self.0 = rest;
        Ok(head)
    }
    fn arr<const N: usize>(&mut self) -> DecResult<[u8; N]> {
        let mut a = [0u8; N];
        a.copy_from_slice(self.take(N)?);
        Ok(a)
    }
    pub fn u8(&mut self) -> DecResult<u8> {
        Ok(self.arr::<1>()?[0])
    }
    pub fn u32(&mut self) -> DecResult<u32> {
        Ok(u32::from_le_bytes(self.arr()?))
    }
    pub fn u64(&mut self) -> DecResult<u64> {
        Ok(u64::from_le_bytes(self.arr()?))
    }
    pub fn i64(&mut self) -> DecResult<i64> {
        Ok(i64::from_le_bytes(self.arr()?))
    }
    /// A count of items, each at least `min_size` bytes, that must fit in
    /// what is left (so a corrupt count cannot ask for a huge allocation).
    pub fn count(&mut self, min_size: usize) -> DecResult<usize> {
        let n = self.u64()?;
        let fits = (self.0.len() / min_size.max(1)) as u64;
        if n > fits {
            return Err("count larger than the state");
        }
        Ok(n as usize)
    }
    pub fn done(&self) -> DecResult<()> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err("bytes after the state")
        }
    }
}

/// FNV-1a (64-bit) of the gateway's canonical state encoding.
pub fn state_hash(gw: &Gateway) -> u64 {
    state_bytes_hash(&gw.encode_state())
}

/// FNV-1a (64-bit) of an encoded state: equal to [`state_hash`] of the
/// gateway it decodes to, because the encoding is canonical.
pub fn state_bytes_hash(state: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in state {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

pub fn snapshot_name(seq: u64) -> String {
    format!("snap-{seq:020}.bin")
}

pub(crate) fn parse_snapshot_name(name: &str) -> Option<u64> {
    let digits = name.strip_prefix("snap-")?.strip_suffix(".bin")?;
    if digits.len() != 20 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

/// Encodes a snapshot file of the state after record `seq`.
pub fn encode_snapshot(seq: u64, state: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(SNAP_HEADER + state.len());
    out.extend_from_slice(&SNAP_MAGIC);
    out.extend_from_slice(&seq.to_le_bytes());
    out.extend_from_slice(&(state.len() as u64).to_le_bytes());
    out.extend_from_slice(&crc32(state).to_le_bytes());
    out.extend_from_slice(state);
    out
}

/// The state in a snapshot file, if its header and checksum hold.
pub fn decode_snapshot(name_seq: u64, bytes: &[u8]) -> Result<&[u8], &'static str> {
    if bytes.len() < SNAP_HEADER || bytes[..8] != SNAP_MAGIC {
        return Err("bad snapshot header");
    }
    let mut d = Dec(&bytes[8..SNAP_HEADER]);
    let seq = d.u64()?;
    let len = d.u64()?;
    let crc = d.u32()?;
    if seq > MAX_SEQ {
        return Err("snapshot number out of range");
    }
    if seq != name_seq {
        return Err("snapshot number differs from its file name");
    }
    let state = &bytes[SNAP_HEADER..];
    if state.len() as u64 != len {
        return Err("snapshot length mismatch");
    }
    if crc32(state) != crc {
        return Err("snapshot checksum mismatch");
    }
    Ok(state)
}

/// The sequence number a snapshot file covers and its state, if the file
/// checks out (for a snapshot that travels without its file name).
pub fn decode_snapshot_bytes(bytes: &[u8]) -> Result<(u64, &[u8]), &'static str> {
    if bytes.len() < SNAP_HEADER {
        return Err("bad snapshot header");
    }
    let seq = Dec(&bytes[8..16]).u64()?;
    decode_snapshot(seq, bytes).map(|state| (seq, state))
}

/// Settings of the durable log.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DurableConfig {
    pub policy: SyncPolicy,
    /// Size at which a new segment starts.
    pub segment_bytes: u64,
    /// Records between snapshots; 0: no automatic snapshot.
    pub snapshot_every: u64,
}

impl Default for DurableConfig {
    fn default() -> Self {
        Self {
            policy: SyncPolicy::Always,
            segment_bytes: crate::wal::DEFAULT_SEGMENT_BYTES,
            snapshot_every: 100_000,
        }
    }
}

/// What recovery found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RecoveryReport {
    /// The snapshot used and the record it covers.
    pub snapshot: Option<u64>,
    /// Newer snapshot files that did not check out, with the reason.
    pub skipped_snapshots: Vec<(String, String)>,
    /// Records applied after the snapshot.
    pub replayed: u64,
    /// Sequence number of the last record recovered (0: none).
    pub last_seq: u64,
    /// A torn tail that was cut off.
    pub torn: Option<Torn>,
}

/// The write-ahead log and snapshots of one gateway.
pub struct Durable<S: Storage> {
    wal: Wal<S>,
    cfg: DurableConfig,
    since_snapshot: u64,
}

/// Rebuilds the gateway from `storage` and opens the log for appending.
/// With no files, a new gateway and an empty log. Nothing is changed in the
/// storage unless recovery succeeds (then a torn tail is cut off).
pub fn recover<S: Storage>(
    storage: S,
    cfg: DurableConfig,
    gw_cfg: GatewayConfig,
) -> Result<(Gateway, Durable<S>, RecoveryReport), WalError> {
    let mut report = RecoveryReport::default();
    let mut snaps: Vec<(u64, String)> = storage
        .list()?
        .into_iter()
        .filter_map(|n| parse_snapshot_name(&n).map(|s| (s, n)))
        .collect();
    snaps.sort();
    let mut start: Option<(u64, Gateway)> = None;
    for (seq, name) in snaps.iter().rev() {
        let bytes = storage.read(name)?;
        let decoded =
            decode_snapshot(*seq, &bytes).and_then(|state| Gateway::decode_state(gw_cfg, state));
        match decoded {
            Ok(gw) => {
                start = Some((*seq, gw));
                break;
            }
            Err(why) => report
                .skipped_snapshots
                .push((name.clone(), why.to_string())),
        }
    }
    let (from, mut gw) = match start {
        Some((seq, gw)) => {
            report.snapshot = Some(seq);
            (seq, gw)
        }
        None => (0, Gateway::new(gw_cfg, Default::default())),
    };
    let mut replayed = 0u64;
    let missing = |first: u64| {
        corrupt(
            "log",
            0,
            format!("it starts at record {first}, and the newest usable snapshot covers {from}"),
        )
    };
    let scan: LogScan = scan_any(&storage, &mut |rec| {
        if rec.seq <= from {
            return Ok(());
        }
        if rec.seq > from + replayed + 1 {
            return Err(missing(rec.seq));
        }
        if let Some(request) = rec.request {
            gw.apply_logged(rec.client, rec.client_seq, request)
                .map_err(|why| corrupt("log", 0, format!("record {}: {why}", rec.seq)))?;
        }
        replayed += 1;
        Ok(())
    })?;
    if let Some((_, first, _)) = scan.segments.first().filter(|s| s.1 > from + 1) {
        return Err(missing(*first));
    }
    let last = scan.next_seq - 1;
    if last < from {
        let file = scan
            .segments
            .last()
            .map_or_else(|| "log".to_string(), |s| s.0.clone());
        return Err(corrupt(
            &file,
            0,
            format!("the log ends at record {last}, before the snapshot at {from}"),
        ));
    }
    report.replayed = replayed;
    report.last_seq = last;
    report.torn = scan.torn.clone();
    let wal = Wal::open(storage, &scan, cfg.policy, cfg.segment_bytes)?;
    Ok((
        gw,
        Durable {
            wal,
            cfg,
            since_snapshot: replayed,
        },
        report,
    ))
}

impl<S: Storage> Durable<S> {
    pub fn wal(&self) -> &Wal<S> {
        &self.wal
    }

    pub fn wal_mut(&mut self) -> &mut Wal<S> {
        &mut self.wal
    }

    pub fn into_storage(self) -> S {
        self.wal.into_storage()
    }

    /// Appends the requests the gateway applied since the last call as one
    /// batch and syncs as the policy says; takes a snapshot when one is due.
    /// Call it before sending the outputs of those requests. Returns the
    /// records logged, in order (for replicas).
    pub fn log_applied(&mut self, gw: &mut Gateway) -> io::Result<Vec<Record>> {
        let applied = gw.take_applied();
        if applied.is_empty() {
            return Ok(Vec::new());
        }
        let mut records = Vec::with_capacity(applied.len());
        for (client, client_seq, request) in applied {
            let seq = self.wal.append(client, client_seq, request)?;
            records.push(Record {
                seq,
                term: 0,
                client,
                client_seq,
                request: Some(request),
            });
        }
        self.wal.commit()?;
        self.since_snapshot += records.len() as u64;
        if self.cfg.snapshot_every > 0 && self.since_snapshot >= self.cfg.snapshot_every {
            self.snapshot(gw)?;
        }
        Ok(records)
    }

    /// Syncs the log, writes a snapshot of the gateway's state after the
    /// last appended record, and removes all but the two newest snapshots and
    /// the log segments behind the older of them.
    pub fn snapshot(&mut self, gw: &Gateway) -> io::Result<()> {
        self.wal.sync()?;
        let seq = self.wal.next_seq() - 1;
        let file = encode_snapshot(seq, &gw.encode_state());
        let storage = self.wal.storage_mut();
        storage.write_atomic(&snapshot_name(seq), &file)?;
        let mut snaps: Vec<(u64, String)> = storage
            .list()?
            .into_iter()
            .filter_map(|n| parse_snapshot_name(&n).map(|s| (s, n)))
            .collect();
        snaps.sort();
        let old = snaps.len().saturating_sub(SNAPSHOTS_KEPT);
        let oldest_kept = snaps.get(old).map_or(0, |s| s.0);
        let covered = snaps.len() - old == SNAPSHOTS_KEPT;
        for (_, name) in snaps.into_iter().take(old) {
            storage.remove(&name)?;
        }
        if covered {
            self.wal.remove_through(oldest_kept)?;
        }
        self.since_snapshot = 0;
        Ok(())
    }
}
