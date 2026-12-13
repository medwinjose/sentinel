//! The write-ahead log: every request the matching core applies, in order,
//! in checksummed records spread over segment files.
//!
//! A segment `wal-<first sequence number, 20 digits>.log` is a 16-byte header
//! (magic `SNTLWAL1`, the sequence number of its first record, u64) followed by
//! records. A record is a 20-byte header — payload length (u32), sequence
//! number (u64), CRC-32 of those 12 bytes (u32), CRC-32 of the payload (u32) —
//! then the payload: the client id (u32) and the request frame's content as
//! [`ClientMsg::encode`] writes it (version, type, body, with the client's own
//! sequence number). All integers are little-endian. Sequence numbers start at
//! 1 and increase by one across segments.
//!
//! Reading is strict. A torn tail — the last segment ends inside a segment
//! header, inside a record header, inside a payload whose header checksum
//! holds, or with zero bytes only from a record's start — is what a crash
//! during an append leaves, and is cut off and reported. Anything else that
//! does not check out is an error naming the file and offset.

use std::fmt;
use std::io;

use crate::protocol::{content, ClientMsg, Request, MAX_FRAME};
use crate::storage::Storage;

const SEG_MAGIC: [u8; 8] = *b"SNTLWAL1";
pub const SEG_HEADER: usize = 16;
pub const REC_HEADER: usize = 20;
/// Payload sizes: the client id plus a request frame's content.
const MIN_PAYLOAD: usize = 4 + 2;
const MAX_PAYLOAD: usize = 4 + MAX_FRAME;
/// Default size at which a new segment is started.
pub const DEFAULT_SEGMENT_BYTES: u64 = 64 << 20;

/// CRC-32 (IEEE 802.3, reflected polynomial 0xEDB88320).
pub fn crc32(bytes: &[u8]) -> u32 {
    const TABLE: [u32; 256] = {
        let mut t = [0u32; 256];
        let mut i = 0;
        while i < 256 {
            let mut c = i as u32;
            let mut k = 0;
            while k < 8 {
                c = if c & 1 != 0 {
                    0xEDB8_8320 ^ (c >> 1)
                } else {
                    c >> 1
                };
                k += 1;
            }
            t[i] = c;
            i += 1;
        }
        t
    };
    let mut c = 0xFFFF_FFFFu32;
    for &b in bytes {
        c = TABLE[((c ^ u32::from(b)) & 0xFF) as usize] ^ (c >> 8);
    }
    c ^ 0xFFFF_FFFF
}

/// When appended records are made durable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncPolicy {
    /// Sync at the end of every committed batch.
    Always,
    /// Sync once at least this many records are not yet synced.
    EveryN(u32),
    /// Never sync explicitly; the operating system writes back when it
    /// chooses. Full segments are still synced when a new one starts.
    Never,
}

/// One logged request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Record {
    pub seq: u64,
    pub client: u32,
    /// The client's own sequence number of the request.
    pub client_seq: u64,
    pub request: Request,
}

#[derive(Debug)]
pub enum WalError {
    Io(io::Error),
    /// The files do not form a valid log; nothing was applied.
    Corrupt {
        file: String,
        offset: u64,
        what: String,
    },
}

impl fmt::Display for WalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WalError::Io(e) => write!(f, "write-ahead log I/O error: {e}"),
            WalError::Corrupt { file, offset, what } => {
                write!(
                    f,
                    "write-ahead log corrupt: {file} at byte {offset}: {what}"
                )
            }
        }
    }
}

impl std::error::Error for WalError {}

impl From<io::Error> for WalError {
    fn from(e: io::Error) -> Self {
        WalError::Io(e)
    }
}

pub(crate) fn corrupt(file: &str, offset: usize, what: impl Into<String>) -> WalError {
    WalError::Corrupt {
        file: file.to_string(),
        offset: offset as u64,
        what: what.into(),
    }
}

pub fn segment_name(first_seq: u64) -> String {
    format!("wal-{first_seq:020}.log")
}

fn parse_segment_name(name: &str) -> Option<u64> {
    let digits = name.strip_prefix("wal-")?.strip_suffix(".log")?;
    if digits.len() != 20 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

fn segment_header(first_seq: u64) -> [u8; SEG_HEADER] {
    let mut h = [0u8; SEG_HEADER];
    h[..8].copy_from_slice(&SEG_MAGIC);
    h[8..].copy_from_slice(&first_seq.to_le_bytes());
    h
}

/// Encodes one record.
pub fn encode_record(rec: &Record) -> Vec<u8> {
    let frame = ClientMsg::App {
        seq: rec.client_seq,
        request: rec.request,
    }
    .encode();
    let body = content(&frame);
    let mut payload = Vec::with_capacity(4 + body.len());
    payload.extend_from_slice(&rec.client.to_le_bytes());
    payload.extend_from_slice(body);
    let mut out = Vec::with_capacity(REC_HEADER + payload.len());
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(&rec.seq.to_le_bytes());
    let hcrc = crc32(&out[..12]);
    out.extend_from_slice(&hcrc.to_le_bytes());
    out.extend_from_slice(&crc32(&payload).to_le_bytes());
    out.extend_from_slice(&payload);
    out
}

fn le_u32(b: &[u8]) -> u32 {
    let mut a = [0u8; 4];
    a.copy_from_slice(&b[..4]);
    u32::from_le_bytes(a)
}

fn le_u64(b: &[u8]) -> u64 {
    let mut a = [0u8; 8];
    a.copy_from_slice(&b[..8]);
    u64::from_le_bytes(a)
}

/// Where a segment ends in a torn write.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Torn {
    pub file: String,
    /// Length of the valid part (the file is cut here).
    pub valid_len: u64,
    /// Bytes removed.
    pub removed: u64,
}

/// How one segment reads.
struct SegmentRead {
    /// Valid length; shorter than the file only for a torn tail.
    valid_len: usize,
    torn: bool,
}

/// Reads one segment's records, calling `f` for each. `expected` is the
/// next sequence number. `last` says whether a torn tail is allowed.
fn read_segment(
    name: &str,
    first_seq: u64,
    bytes: &[u8],
    last: bool,
    expected: &mut u64,
    f: &mut dyn FnMut(Record) -> Result<(), WalError>,
) -> Result<SegmentRead, WalError> {
    let torn_at = |at: usize| -> Result<SegmentRead, WalError> {
        if last {
            Ok(SegmentRead {
                valid_len: at,
                torn: true,
            })
        } else {
            Err(corrupt(name, at, "segment ends inside a record"))
        }
    };
    if first_seq != *expected {
        return Err(corrupt(
            name,
            0,
            format!("segment starts at {first_seq}, expected {expected}"),
        ));
    }
    if bytes.len() < SEG_HEADER {
        if bytes.iter().all(|&b| b == 0) || segment_header(first_seq).starts_with(bytes) {
            return torn_at(0);
        }
        return Err(corrupt(name, 0, "bad segment header"));
    }
    if bytes[..SEG_HEADER] != segment_header(first_seq) {
        return Err(corrupt(name, 0, "bad segment header"));
    }
    let mut at = SEG_HEADER;
    while at < bytes.len() {
        let rest = &bytes[at..];
        if rest.iter().all(|&b| b == 0) {
            return torn_at(at);
        }
        if rest.len() < REC_HEADER {
            return torn_at(at);
        }
        if crc32(&rest[..12]) != le_u32(&rest[12..16]) {
            return Err(corrupt(name, at, "record header checksum mismatch"));
        }
        let len = le_u32(rest) as usize;
        let seq = le_u64(&rest[4..12]);
        if !(MIN_PAYLOAD..=MAX_PAYLOAD).contains(&len) {
            return Err(corrupt(name, at, format!("payload length {len}")));
        }
        if seq != *expected {
            return Err(corrupt(
                name,
                at,
                format!("record {seq}, expected {expected}"),
            ));
        }
        if rest.len() < REC_HEADER + len {
            return torn_at(at);
        }
        let payload = &rest[REC_HEADER..REC_HEADER + len];
        if crc32(payload) != le_u32(&rest[16..20]) {
            return Err(corrupt(name, at, "record payload checksum mismatch"));
        }
        let client = le_u32(payload);
        let request = match ClientMsg::decode(&payload[4..]) {
            Ok(ClientMsg::App { seq, request }) => (seq, request),
            _ => return Err(corrupt(name, at, "payload is not a request")),
        };
        f(Record {
            seq,
            client,
            client_seq: request.0,
            request: request.1,
        })?;
        *expected += 1;
        at += REC_HEADER + len;
    }
    Ok(SegmentRead {
        valid_len: at,
        torn: false,
    })
}

/// Decodes one whole record at the start of `bytes`: both checksums, the
/// payload length and the request are checked. Returns the record and its
/// encoded length. Used for records that travel outside a segment (to
/// replicas), where a short or damaged record is an error, not a torn tail.
pub fn decode_record(bytes: &[u8]) -> Result<(Record, usize), &'static str> {
    if bytes.len() < REC_HEADER {
        return Err("record shorter than its header");
    }
    if crc32(&bytes[..12]) != le_u32(&bytes[12..16]) {
        return Err("record header checksum mismatch");
    }
    let len = le_u32(bytes) as usize;
    if !(MIN_PAYLOAD..=MAX_PAYLOAD).contains(&len) {
        return Err("record payload length out of range");
    }
    if bytes.len() < REC_HEADER + len {
        return Err("record shorter than its payload length");
    }
    let payload = &bytes[REC_HEADER..REC_HEADER + len];
    if crc32(payload) != le_u32(&bytes[16..20]) {
        return Err("record payload checksum mismatch");
    }
    match ClientMsg::decode(&payload[4..]) {
        Ok(ClientMsg::App { seq, request }) => Ok((
            Record {
                seq: le_u64(&bytes[4..12]),
                client: le_u32(payload),
                client_seq: seq,
                request,
            },
            REC_HEADER + len,
        )),
        _ => Err("record payload is not a request"),
    }
}

/// What reading the whole log found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogScan {
    /// Segments in order: name, first sequence number, valid length.
    pub segments: Vec<(String, u64, u64)>,
    /// Sequence number the next record gets.
    pub next_seq: u64,
    pub torn: Option<Torn>,
}

/// Reads every segment in order and calls `f` for each record, from the
/// first. Fails on anything but a torn tail of the last segment; then `f`
/// may have been called for records before the failure, and the caller
/// must discard what it built.
pub fn scan<S: Storage + ?Sized>(
    storage: &S,
    f: &mut dyn FnMut(Record) -> Result<(), WalError>,
) -> Result<LogScan, WalError> {
    let mut names: Vec<(u64, String)> = storage
        .list()?
        .into_iter()
        .filter_map(|n| parse_segment_name(&n).map(|s| (s, n)))
        .collect();
    names.sort();
    let mut expected = names.first().map_or(1, |(s, _)| *s);
    if expected != 1 {
        let (_, n) = &names[0];
        return Err(corrupt(n, 0, "the log does not start at record 1"));
    }
    let mut segments = Vec::new();
    let mut torn = None;
    let count = names.len();
    for (i, (first, name)) in names.into_iter().enumerate() {
        let bytes = storage.read(&name)?;
        let last = i + 1 == count;
        let r = read_segment(&name, first, &bytes, last, &mut expected, f)?;
        if r.torn {
            torn = Some(Torn {
                file: name.clone(),
                valid_len: r.valid_len as u64,
                removed: (bytes.len() - r.valid_len) as u64,
            });
        }
        segments.push((name, first, r.valid_len as u64));
    }
    Ok(LogScan {
        segments,
        next_seq: expected,
        torn,
    })
}

/// Appends records to the log.
pub struct Wal<S: Storage> {
    storage: S,
    policy: SyncPolicy,
    segment_bytes: u64,
    /// Current segment and its length including bytes not yet written.
    current: Option<String>,
    current_len: u64,
    next_seq: u64,
    /// Encoded records not yet handed to the storage.
    pending: Vec<u8>,
    /// Records handed to the storage but not synced.
    unsynced: u64,
    /// Highest sequence number known durable.
    durable_seq: u64,
}

impl<S: Storage> Wal<S> {
    /// Opens the log after [`scan`]: cuts a torn tail and continues after
    /// the last whole record. A log with no segment starts at record 1.
    pub fn open(
        mut storage: S,
        scan: &LogScan,
        policy: SyncPolicy,
        segment_bytes: u64,
    ) -> io::Result<Self> {
        let mut current = None;
        let mut current_len = 0;
        if let Some((name, first, valid)) = scan.segments.last() {
            if scan.torn.is_some() {
                storage.truncate(name, *valid)?;
            }
            if *valid < SEG_HEADER as u64 {
                // Torn inside the header: write it again.
                storage.truncate(name, 0)?;
                storage.append(name, &segment_header(*first))?;
                storage.sync(name)?;
                current_len = SEG_HEADER as u64;
            } else {
                current_len = *valid;
            }
            current = Some(name.clone());
        }
        Ok(Self {
            storage,
            policy,
            segment_bytes: segment_bytes.max(SEG_HEADER as u64 + 1),
            current,
            current_len,
            next_seq: scan.next_seq,
            pending: Vec::new(),
            unsynced: 0,
            durable_seq: scan.next_seq - 1,
        })
    }

    pub fn next_seq(&self) -> u64 {
        self.next_seq
    }

    /// Highest sequence number made durable by this writer (or found in the
    /// log when it was opened).
    pub fn durable_seq(&self) -> u64 {
        self.durable_seq
    }

    pub fn policy(&self) -> SyncPolicy {
        self.policy
    }

    pub fn storage(&self) -> &S {
        &self.storage
    }

    pub fn storage_mut(&mut self) -> &mut S {
        &mut self.storage
    }

    pub fn into_storage(self) -> S {
        self.storage
    }

    /// Adds a record to the current batch; nothing reaches the storage until
    /// [`commit`](Self::commit). Returns the record's sequence number.
    pub fn append(&mut self, client: u32, client_seq: u64, request: Request) -> io::Result<u64> {
        let seq = self.next_seq;
        let bytes = encode_record(&Record {
            seq,
            client,
            client_seq,
            request,
        });
        let full = self.current_len >= self.segment_bytes;
        if self.current.is_none() || full {
            self.flush()?;
            if let Some(old) = self.current.clone() {
                // A full segment is made durable before the next one starts.
                self.storage.sync(&old)?;
                self.mark_synced();
            }
            let name = segment_name(seq);
            self.storage.append(&name, &segment_header(seq))?;
            self.current = Some(name);
            self.current_len = SEG_HEADER as u64;
        }
        self.current_len += bytes.len() as u64;
        self.pending.extend_from_slice(&bytes);
        self.next_seq += 1;
        self.unsynced += 1;
        Ok(seq)
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.pending.is_empty() {
            return Ok(());
        }
        if let Some(name) = &self.current {
            self.storage.append(name, &self.pending)?;
        }
        self.pending.clear();
        Ok(())
    }

    fn mark_synced(&mut self) {
        self.unsynced = 0;
        self.durable_seq = self.next_seq - 1;
    }

    /// Hands the batch to the storage in one write and syncs as the policy
    /// says. Returns true if it synced.
    pub fn commit(&mut self) -> io::Result<bool> {
        self.flush()?;
        let due = match self.policy {
            SyncPolicy::Always => self.unsynced > 0,
            SyncPolicy::EveryN(n) => self.unsynced >= u64::from(n.max(1)),
            SyncPolicy::Never => false,
        };
        if due {
            self.sync()?;
        }
        Ok(due)
    }

    /// Writes the batch and makes everything so far durable.
    pub fn sync(&mut self) -> io::Result<()> {
        self.flush()?;
        if let Some(name) = &self.current {
            self.storage.sync(name)?;
        }
        self.mark_synced();
        Ok(())
    }
}
