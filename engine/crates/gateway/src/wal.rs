//! The write-ahead log: every request the matching core applies, in order,
//! in checksummed records spread over segment files.
//!
//! A segment `wal-<first sequence number, 20 digits>.log` is a 16-byte header
//! (magic `SNTLWAL3`, the sequence number of its first record, u64) followed by
//! records. A record is a 20-byte header — payload length (u32), sequence
//! number (u64), CRC-32 of those 12 bytes (u32), CRC-32 of the payload (u32) —
//! then the payload: the term in which the record was created (u64), the
//! client id (u32) and the request frame's content as [`ClientMessage::encode`]
//! writes it (version, type, body, with the client's own sequence number). A
//! payload with client id 0 and no request is a no-op (a leader's first
//! record in its term). All integers are little-endian. Sequence numbers
//! increase by one across segments; a log starts at record 1 unless a
//! snapshot covers the records before its first segment.
//!
//! Reading is strict. A torn tail — the last segment ends inside a segment
//! header, inside a record header, inside a payload whose header checksum
//! holds, or with zero bytes only from a record's start — is what a crash
//! during an append leaves, and is cut off and reported. Anything else that
//! does not check out is an error naming the file and offset.

use std::fmt;
use std::io;
use std::sync::{Arc, Mutex, PoisonError};

use crate::machine::Wire;
use crate::protocol::{content, ClientMessage, Request, MAX_FRAME};
use crate::storage::Storage;

const SEG_MAGIC: [u8; 8] = *b"SNTLWAL3";
pub const SEG_HEADER: usize = 16;
pub const REC_HEADER: usize = 20;
/// Payload sizes: the term and the client id, plus a request frame's content
/// (none for a no-op).
const PAYLOAD_HEAD: usize = 8 + 4;
/// Largest sequence number of a record: there is always one after it.
pub const MAX_SEQ: u64 = u64::MAX - 1;
const MIN_PAYLOAD: usize = PAYLOAD_HEAD;
const MAX_PAYLOAD: usize = PAYLOAD_HEAD + MAX_FRAME;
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

/// A record of the exchange's log.
pub type Record = LogRecord<Request>;

/// One logged request, or a no-op.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LogRecord<Q> {
    pub seq: u64,
    /// The term of the leader that created the record (0 outside a
    /// replicated cluster).
    pub term: u64,
    pub client: u32,
    /// The client's own sequence number of the request.
    pub client_seq: u64,
    /// None: a no-op, which changes no state (client and number are 0).
    pub request: Option<Q>,
}

impl<Q> LogRecord<Q> {
    pub fn noop(seq: u64, term: u64) -> Self {
        Self {
            seq,
            term,
            client: 0,
            client_seq: 0,
            request: None,
        }
    }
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
pub fn encode_record<Q: Wire>(rec: &LogRecord<Q>) -> Vec<u8> {
    let frame = match rec.request {
        Some(request) => ClientMessage::App {
            seq: rec.client_seq,
            request,
        }
        .encode(),
        None => Vec::new(),
    };
    let body = content(&frame);
    let mut payload = Vec::with_capacity(PAYLOAD_HEAD + body.len());
    payload.extend_from_slice(&rec.term.to_le_bytes());
    let client = if rec.request.is_some() { rec.client } else { 0 };
    payload.extend_from_slice(&client.to_le_bytes());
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

/// The record a checked payload holds.
fn decode_payload<Q: Wire>(seq: u64, payload: &[u8]) -> Result<LogRecord<Q>, &'static str> {
    if seq > MAX_SEQ {
        return Err("record number out of range");
    }
    let term = le_u64(payload);
    let client = le_u32(&payload[8..]);
    let body = &payload[PAYLOAD_HEAD..];
    if body.is_empty() {
        return if client == 0 {
            Ok(LogRecord::noop(seq, term))
        } else {
            Err("payload is not a request")
        };
    }
    match ClientMessage::decode(body) {
        Ok(ClientMessage::App {
            seq: client_seq,
            request,
        }) => Ok(LogRecord {
            seq,
            term,
            client,
            client_seq,
            request: Some(request),
        }),
        _ => Err("payload is not a request"),
    }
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
fn read_segment<Q: Wire>(
    name: &str,
    first_seq: u64,
    bytes: &[u8],
    last: bool,
    expected: &mut u64,
    f: &mut dyn FnMut(LogRecord<Q>) -> Result<(), WalError>,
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
        let rec = decode_payload(seq, payload).map_err(|what| corrupt(name, at, what))?;
        f(rec)?;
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
    decode_log_record(bytes)
}

/// As [`decode_record`], for the log of any machine.
pub fn decode_log_record<Q: Wire>(bytes: &[u8]) -> Result<(LogRecord<Q>, usize), &'static str> {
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
    decode_payload(le_u64(&bytes[4..12]), payload).map(|rec| (rec, REC_HEADER + len))
}

/// What reading the whole log found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogScan {
    /// Segments in order: name, first sequence number, valid length.
    pub segments: Vec<(String, u64, u64)>,
    /// Sequence number the next record gets (1 for an empty log).
    pub next_seq: u64,
    pub torn: Option<Torn>,
}

/// Reads every segment in order and calls `f` for each record, from the
/// first. Fails on anything but a torn tail of the last segment; then `f`
/// may have been called for records before the failure, and the caller
/// must discard what it built. The log must start at record 1.
pub fn scan<S: Storage + ?Sized>(
    storage: &S,
    f: &mut dyn FnMut(Record) -> Result<(), WalError>,
) -> Result<LogScan, WalError> {
    scan_log(storage, true, f)
}

/// As [`scan`], for a log whose first segment may start after record 1
/// (records before it were compacted into a snapshot).
pub fn scan_any<S: Storage + ?Sized>(
    storage: &S,
    f: &mut dyn FnMut(Record) -> Result<(), WalError>,
) -> Result<LogScan, WalError> {
    scan_log(storage, false, f)
}

/// As [`scan`] (`from_one`) or [`scan_any`], for the log of any machine.
pub fn scan_log<S: Storage + ?Sized, Q: Wire>(
    storage: &S,
    from_one: bool,
    f: &mut dyn FnMut(LogRecord<Q>) -> Result<(), WalError>,
) -> Result<LogScan, WalError> {
    let mut names: Vec<(u64, String)> = storage
        .list()?
        .into_iter()
        .filter_map(|n| parse_segment_name(&n).map(|s| (s, n)))
        .collect();
    names.sort();
    let mut expected = names.first().map_or(1, |(s, _)| *s);
    if from_one && expected != 1 {
        let (_, n) = &names[0];
        return Err(corrupt(n, 0, "the log does not start at record 1"));
    }
    if expected == 0 {
        let (_, n) = &names[0];
        return Err(corrupt(n, 0, "a segment numbered 0"));
    }
    if let Some((_, n)) = names.last().filter(|(s, _)| *s > MAX_SEQ) {
        return Err(corrupt(n, 0, "segment number out of range"));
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

/// A batch of the log to be written and synced by the caller (deferred
/// mode): [`write`](Self::write) it, make the first `bytes` bytes of `file`
/// durable, then report it with [`Wal::synced`].
#[derive(Clone)]
pub struct SyncJob {
    pub file: String,
    pub bytes: u64,
    /// The last record those bytes hold.
    pub through: u64,
    /// The end of those bytes, not in the file yet.
    data: Arc<Vec<u8>>,
    /// Raised whenever records are removed from the end of the log: a job
    /// issued before says nothing about the records written after.
    generation: u64,
    gate: Arc<Mutex<Gate>>,
}

/// What a log and the job it has out both need to know, since either may
/// have to write the job's bytes.
#[derive(Default)]
struct Gate {
    generation: u64,
    /// The last record a job's bytes were written of.
    written: u64,
}

impl SyncJob {
    /// Appends the batch to its file, unless that was done or the log was
    /// cut since; returns whether it did. A log that is being cut waits for
    /// this, not for the sync.
    pub fn write<S: Storage>(&self, storage: &mut S) -> io::Result<bool> {
        let mut gate = self.gate.lock().unwrap_or_else(PoisonError::into_inner);
        let due = gate.generation == self.generation && gate.written < self.through;
        if due {
            storage.append(&self.file, &self.data)?;
            gate.written = self.through;
        }
        Ok(due)
    }

    /// Whether this batch goes to the same file as `earlier` with the log not
    /// cut in between, so that a handle of the file is still good.
    pub fn same_file(&self, earlier: &SyncJob) -> bool {
        self.file == earlier.file && self.generation == earlier.generation
    }
}

impl PartialEq for SyncJob {
    fn eq(&self, other: &Self) -> bool {
        (&self.file, self.bytes, self.through, self.generation)
            == (&other.file, other.bytes, other.through, other.generation)
    }
}

impl Eq for SyncJob {}

impl std::fmt::Debug for SyncJob {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "SyncJob({} to {})", self.file, self.through)
    }
}

/// Appends records to the log.
pub struct Wal<S: Storage> {
    storage: S,
    policy: SyncPolicy,
    segment_bytes: u64,
    /// Every segment, in order: its first sequence number and name. The
    /// last is the current one.
    segments: Vec<(u64, String)>,
    /// Current segment and its length including bytes not yet written.
    current: Option<String>,
    current_len: u64,
    next_seq: u64,
    /// Encoded records not yet handed to the storage.
    pending: Vec<u8>,
    /// Highest sequence number handed to the storage, or to a job.
    written: u64,
    /// The job that is out.
    in_flight: Option<SyncJob>,
    gate: Arc<Mutex<Gate>>,
    /// Records handed to the storage but not synced.
    unsynced: u64,
    /// Highest sequence number known durable.
    durable_seq: u64,
    /// `commit` does nothing; records are written and synced through
    /// [`SyncJob`]s.
    deferred: bool,
    generation: u64,
    /// Records appended and syncs made by this writer.
    appended: u64,
    syncs: u64,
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
        let segments = scan
            .segments
            .iter()
            .map(|(name, first, _)| (*first, name.clone()))
            .collect();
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
            segments,
            current,
            current_len,
            next_seq: scan.next_seq,
            pending: Vec::new(),
            written: scan.next_seq - 1,
            in_flight: None,
            gate: Arc::default(),
            unsynced: 0,
            durable_seq: scan.next_seq - 1,
            deferred: false,
            generation: 0,
            appended: 0,
            syncs: 0,
        })
    }

    /// Leaves the writes and syncs of [`commit`](Self::commit) to be done
    /// with a [`sync_job`](Self::sync_job). A segment then ends at the first
    /// batch after it is full, once all it holds is durable, so the next one
    /// starts without a sync here; it can exceed its size by a batch.
    /// Truncations are still synced here.
    pub fn set_deferred(&mut self, on: bool) {
        self.deferred = on;
    }

    /// The job that would make every record durable; none if every record
    /// is, or while another job is out. Nothing is written here.
    pub fn sync_job(&mut self) -> Option<SyncJob> {
        if self.unsynced == 0 || self.in_flight.is_some() {
            return None;
        }
        let batch = self.pending.len() as u64;
        let full = self.current_len - batch >= self.segment_bytes;
        let mut data = Vec::new();
        if batch > 0 && (self.current.is_none() || (full && self.durable_seq == self.written)) {
            data = self.start_segment(self.written + 1);
            self.current_len += batch;
        }
        data.append(&mut self.pending);
        self.written = self.next_seq - 1;
        let job = SyncJob {
            file: self.current.clone()?,
            bytes: self.current_len,
            through: self.written,
            data: Arc::new(data),
            generation: self.generation,
            gate: Arc::clone(&self.gate),
        };
        self.in_flight = Some(job.clone());
        Some(job)
    }

    /// Makes sure the bytes of a job that is out are in its file, waiting
    /// for their write if it has begun.
    fn settle(&mut self) -> io::Result<()> {
        match self.in_flight.take() {
            Some(job) => job.write(&mut self.storage).map(drop),
            None => Ok(()),
        }
    }

    /// From here on a job issued before writes nothing and proves nothing.
    fn next_generation(&mut self) {
        self.generation += 1;
        self.in_flight = None;
        let mut gate = self.gate.lock().unwrap_or_else(PoisonError::into_inner);
        gate.generation = self.generation;
        gate.written = 0;
    }

    /// Whether the job still says something new about this log: no record
    /// was removed since it was issued, and its records are not known
    /// durable by other means.
    pub fn is_current(&self, job: &SyncJob) -> bool {
        job.generation == self.generation && job.through > self.durable_seq
    }

    /// The job is done: its records are durable. Returns whether that
    /// raised the highest durable record; a job that is no longer current
    /// changes nothing.
    pub fn synced(&mut self, job: &SyncJob) -> bool {
        if !self.is_current(job) {
            return false;
        }
        self.in_flight = None;
        self.durable_seq = job.through;
        self.unsynced = self.next_seq - 1 - job.through;
        true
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

    /// Adds a request to the current batch, in term 0; nothing reaches the
    /// storage until [`commit`](Self::commit). Returns the record's sequence
    /// number.
    pub fn append<Q: Wire>(&mut self, client: u32, client_seq: u64, request: Q) -> io::Result<u64> {
        self.append_record(&LogRecord {
            seq: self.next_seq,
            term: 0,
            client,
            client_seq,
            request: Some(request),
        })
    }

    /// Adds a record to the current batch. Its sequence number must be the
    /// log's next one. Returns it.
    pub fn append_record<Q: Wire>(&mut self, rec: &LogRecord<Q>) -> io::Result<u64> {
        let seq = self.next_seq;
        if rec.seq != seq || seq > MAX_SEQ {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("record {} appended where {seq} is next", rec.seq),
            ));
        }
        let bytes = encode_record(rec);
        let full = self.current_len >= self.segment_bytes;
        if !self.deferred && (self.current.is_none() || full) {
            self.flush()?;
            if let Some(old) = self.current.clone() {
                // A full segment is made durable before the next one starts.
                self.storage.sync(&old)?;
                self.mark_synced();
            }
            let header = self.start_segment(seq);
            self.storage.append(&segment_name(seq), &header)?;
        }
        self.current_len += bytes.len() as u64;
        self.pending.extend_from_slice(&bytes);
        self.next_seq += 1;
        self.unsynced += 1;
        self.appended += 1;
        Ok(seq)
    }

    /// Starts the segment whose first record is `seq`; returns its header,
    /// to be written.
    fn start_segment(&mut self, seq: u64) -> Vec<u8> {
        let name = segment_name(seq);
        self.segments.push((seq, name.clone()));
        self.current = Some(name);
        self.current_len = SEG_HEADER as u64;
        segment_header(seq).to_vec()
    }

    fn flush(&mut self) -> io::Result<()> {
        self.settle()?;
        if self.pending.is_empty() {
            return Ok(());
        }
        if self.current.is_none() {
            let first = self.written + 1;
            let header = self.start_segment(first);
            self.storage.append(&segment_name(first), &header)?;
            self.current_len += self.pending.len() as u64;
        }
        if let Some(name) = &self.current {
            self.storage.append(name, &self.pending)?;
        }
        self.pending.clear();
        self.written = self.next_seq - 1;
        Ok(())
    }

    /// Records appended and syncs made since the log was opened (a sync of
    /// a [`SyncJob`] is the caller's and not counted).
    pub fn counts(&self) -> (u64, u64) {
        (self.appended, self.syncs)
    }

    fn mark_synced(&mut self) {
        self.syncs += 1;
        self.unsynced = 0;
        self.durable_seq = self.next_seq - 1;
    }

    /// Hands the batch to the storage in one write and syncs as the policy
    /// says. Returns true if it synced. In deferred mode the batch stays in
    /// memory until the next [`sync_job`](Self::sync_job): a write to a file
    /// can wait for a flush of the same file that is under way.
    pub fn commit(&mut self) -> io::Result<bool> {
        if self.deferred {
            return Ok(false);
        }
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

    /// Records not yet synced.
    pub fn unsynced(&self) -> u64 {
        self.unsynced
    }

    /// Sequence number of the first record the segments hold (the next
    /// record's, if they hold none).
    pub fn first_seq(&self) -> u64 {
        self.segments
            .first()
            .map_or(self.next_seq, |(first, _)| *first)
    }

    /// Removes every record after `seq` and makes the result durable. The
    /// caller must never remove a record that may be committed.
    pub fn truncate_after(&mut self, seq: u64) -> io::Result<()> {
        if seq + 1 >= self.next_seq {
            return self.sync();
        }
        self.flush()?;
        self.next_generation();
        // Segments that start after `seq` go whole.
        while let Some((first, name)) = self.segments.last().cloned() {
            if first <= seq {
                break;
            }
            self.storage.remove(&name)?;
            self.segments.pop();
        }
        self.current = None;
        self.current_len = 0;
        if let Some((_, name)) = self.segments.last().cloned() {
            let bytes = self.storage.read(&name)?;
            let mut at = SEG_HEADER;
            while at + REC_HEADER <= bytes.len() {
                if le_u64(&bytes[at + 4..]) > seq {
                    break;
                }
                at += REC_HEADER + le_u32(&bytes[at..]) as usize;
            }
            let at = at.min(bytes.len());
            self.storage.truncate(&name, at as u64)?;
            self.current = Some(name);
            self.current_len = at as u64;
        }
        self.next_seq = seq + 1;
        self.written = seq;
        self.sync()
    }

    /// The sequence number of the first record that
    /// [`remove_through`](Self::remove_through) with `seq` would keep.
    pub fn first_kept(&self, seq: u64) -> u64 {
        let mut i = 0;
        while i + 1 < self.segments.len() && self.segments[i + 1].0 <= seq + 1 {
            i += 1;
        }
        self.segments
            .get(i)
            .map_or(self.next_seq, |(first, _)| *first)
    }

    /// Removes the segments whose records all have sequence numbers up to
    /// `seq` (covered by a snapshot), never the current one.
    pub fn remove_through(&mut self, seq: u64) -> io::Result<()> {
        for name in self.drop_through(seq) {
            self.storage.remove(&name)?;
        }
        Ok(())
    }

    /// As [`remove_through`](Self::remove_through), with the files left to
    /// be removed by the caller; returns their names, oldest first.
    pub fn drop_through(&mut self, seq: u64) -> Vec<String> {
        let mut files = Vec::new();
        while self.segments.len() > 1 && self.segments[1].0 <= seq + 1 {
            files.push(self.segments.remove(0).1);
        }
        files
    }

    /// Removes every segment; the next record gets `next_seq` (for a log
    /// replaced by a snapshot).
    pub fn reset(&mut self, next_seq: u64) -> io::Result<()> {
        self.next_generation();
        self.pending.clear();
        for (_, name) in std::mem::take(&mut self.segments) {
            self.storage.remove(&name)?;
        }
        self.current = None;
        self.current_len = 0;
        self.next_seq = next_seq.max(1);
        self.written = self.next_seq - 1;
        self.unsynced = 0;
        self.durable_seq = self.next_seq - 1;
        Ok(())
    }
}
