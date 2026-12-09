//! Event-sourced durability: an append-only input journal plus periodic book
//! snapshots, and recovery to the exact state the engine had.
//!
//! ```text
//! engine thread --JournalTap--[SPSC ring]--> journal writer thread
//!                                              |- appends (seq, command) records to the open segment
//!                                              |- fsyncs at most every `fsync_interval` (group commit)
//!                                              '- replays the commands into a shadow book and, every
//!                                                 `snapshot_every` commands, writes a snapshot and
//!                                                 starts a new segment
//! ```
//!
//! The engine is deterministic, so its input is its state: a snapshot of the
//! resting orders at sequence `S` plus every command after `S` rebuilds the
//! book exactly (see [`Book::resting_orders`]). The engine thread only pushes
//! each command onto a ring before applying it; encoding, writing, fsync and
//! snapshots all happen on the writer thread, which keeps its own shadow book
//! so a snapshot never pauses matching.
//!
//! # Files
//!
//! A journal directory holds segments `seg-<first seq>.tfj` and snapshots
//! `snap-<seq>.tfs` (sequence numbers zero-padded to 20 digits, so names sort
//! by number), the order-id reservation `order-ids.tfr` (see [`IDS_FILE`])
//! and the empty lock file `journal.lock`. All integers are little-endian.
//!
//! * Segment: header `TFJRNv1\0`, `first_seq:u64`, `max_qty:i64`,
//!   `max_price:i64`; then records `len:u32 seq:u64 command[len] check:u64`,
//!   where `command` is [`encode_command`] and `check` is FNV-1a 64 over
//!   `len`, `seq` and `command`. Sequence numbers within a segment are
//!   contiguous from `first_seq`.
//! * Snapshot: `TFSNPv1\0`, `seq:u64`, `max_qty:i64`, `max_price:i64`,
//!   `max_order_id:u64` (highest order id that may have been handed out: the
//!   highest id of any new order so far, or the ids reserved at the start of
//!   the run, whichever is higher), `count:u64`,
//!   then `count` orders `id:u64 side:u8 price:i64 qty:i64 account:u32 stp:u8` in [`Book::resting_orders`] order, then `check:u64`
//!   over every byte before it. A snapshot is written to a `.tmp` file, synced
//!   and renamed, so it is either complete or absent.
//!
//! # Durability
//!
//! The engine applies and publishes a command right after handing it to the
//! ring; it does not wait for the writer (see ADR 0005). The writer writes
//! each drained batch to the segment file at once, so a crash of the process
//! loses only the commands still in the ring or in the batch being written,
//! usually none or a few, at most the ring's capacity plus one batch. Power
//! loss or an OS crash also loses what was written but not yet synced, about
//! `fsync_interval`. Commands lost this way were already acknowledged:
//! after such a crash the engine reuses their sequence numbers.
//! [`JournalStatus`] reports how far the journal has been written and synced,
//! and whether the writer failed; a failed writer keeps draining the ring so
//! the engine never stalls, so its owner must stop taking orders.
//!
//! Directory entries (a snapshot's rename, a new segment, the reservation
//! file's rename) are synced on Unix only; elsewhere they are left to the
//! file system.
//!
//! A directory has one owner at a time: [`open`] takes an exclusive lock on
//! `journal.lock` before it recovers and the writer holds it until it
//! finishes; [`recover`] holds it while it works. A second owner, in this
//! process or another, gets `ResourceBusy` instead of overwriting the first
//! one's files. The operating system releases the lock when a process dies.
//! The lock belongs to the open file, not its name: deleting or renaming
//! `journal.lock` while a writer runs defeats it, and versions without the
//! lock do not check it.
//!
//! # Order ids
//!
//! A crash can lose acknowledged new orders, so the highest journaled id can
//! be below ids clients have seen. [`open`] therefore reserves ids above the
//! recovered high-water mark (the larger of the journal, the newest usable
//! snapshot and the reservation file): as many as the larger of this run's
//! and the previous run's [`JournalConfig::max_lost_on_crash`]. It writes the
//! raised mark to the reservation file and the start snapshot, both synced,
//! before it returns, and fails if the id space is exhausted. An allocator
//! that continues above the reported `max_order_id` never reissues an id,
//! even after crashes in a row that journal nothing, as long as either file
//! survives and the crash loses no more than that bound (a process crash;
//! power loss can also lose written but unsynced batches). A journal last
//! written by a version without the reservation file cannot know what that
//! version skipped in memory; its first restart is only as safe as before.
//!
//! # Recovery
//!
//! [`recover`] loads the newest snapshot whose checksum holds (falling back to
//! older ones), then replays every journaled command after it, in sequence.
//! A torn record at the end of the newest segment (a crash mid-write) is cut
//! off: the bytes after the last good record are shorter than one record, or
//! the frame there is followed by nothing but zeros, and no intact record of
//! the next command or later starts anywhere after it (a damaged length field
//! can make a frame seem to run over the next record). Damage anywhere else,
//! a gap in the sequence or a journal written with different [`Limits`] is
//! an error, never silently skipped. Older snapshots than the one loaded only
//! have their checksum checked: damaged ones are deleted, unreadable ones or
//! ones written under other limits are left alone and never counted as
//! backups. A journal [`recover`] may not write is recovered without repairs.

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{fence, AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle, Thread};
use std::time::{Duration, Instant};

use tickforge_ring::{channel, Consumer, Producer};

use crate::book::{Book, Limits, OrderBook, RestingOrder};
use crate::codec::{decode_command, encode_command, Fnv1a};
use crate::messages::Command;
use crate::runtime::{Backoff, CommandTap, Engine};
use crate::types::{AccountId, OrderId, Price, Qty, Side, StpMode};

/// Magic bytes and format version at the start of a segment.
pub const SEGMENT_MAGIC: [u8; 8] = *b"TFJRNv1\0";
/// Magic bytes and format version at the start of a snapshot.
pub const SNAPSHOT_MAGIC: [u8; 8] = *b"TFSNPv1\0";

const SEGMENT_HEADER_LEN: usize = 32;
/// Longest command encoding (tag 3 limit order is 31 bytes); anything longer
/// in a record length is damage.
const MAX_COMMAND_LEN: usize = 64;
const SNAPSHOT_ORDER_LEN: usize = 8 + 1 + 8 + 8 + 4 + 1;
/// Magic bytes and format version of the order-id reservation file.
pub const IDS_MAGIC: [u8; 8] = *b"TFIDSv1\0";
/// The order-id reservation file written by every start ([`open`]):
/// `TFIDSv1\0`, `reserved:u64` (the run hands out ids above it), `bound:u64`
/// (that run's [`JournalConfig::max_lost_on_crash`]), `check:u64` over the
/// bytes before.
pub const IDS_FILE: &str = "order-ids.tfr";
/// File in the journal directory that its owner holds an exclusive lock on.
pub const LOCK_FILE: &str = "journal.lock";

/// Journal settings.
#[derive(Debug, Clone)]
pub struct JournalConfig {
    /// Directory of segments and snapshots; created if missing.
    pub dir: PathBuf,
    /// Slots of the ring from the engine thread to the writer. When it is
    /// full the engine waits (back-pressure), it never drops a command.
    pub ring_capacity: usize,
    /// Longest time written commands stay unsynced (group commit). Zero syncs
    /// after every drained batch.
    pub fsync_interval: Duration,
    /// Commands between snapshots; each snapshot also starts a new segment.
    pub snapshot_every: u64,
    /// Snapshots kept (at least 1). Segments are deleted once every command
    /// in them is older than the oldest kept snapshot.
    pub keep_snapshots: usize,
}

impl JournalConfig {
    /// Most commands a crash of the process can lose: those the engine had
    /// applied but the writer had not yet written (the ring plus the batch in
    /// hand). An id allocator that skips this many ids after a restart never
    /// reuses an id a client may have seen.
    #[must_use]
    pub fn max_lost_on_crash(&self) -> u64 {
        // `channel` rounds the capacity up to a power of two.
        (self.ring_capacity.max(2).next_power_of_two() + DRAIN) as u64
    }

    /// Defaults for a journal in `dir`.
    #[must_use]
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            ring_capacity: 1 << 16,
            fsync_interval: Duration::from_millis(5),
            snapshot_every: 250_000,
            keep_snapshots: 2,
        }
    }
}

/// What [`recover`] found and did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RecoveryReport {
    /// Sequence number of the snapshot the book was loaded from, 0 if none.
    pub snapshot_seq: u64,
    /// Orders in that snapshot.
    pub snapshot_orders: usize,
    /// Highest order id that may have been handed out, 0 if none: the
    /// highest id of any new order ever journaled (live or not), or the
    /// reservation the last start recorded, whichever is higher. An order-id
    /// allocator continues above it. [`open`] raises it past every id the
    /// previous run may have issued and records that before it returns.
    pub max_order_id: u64,
    /// Damaged snapshots found (and deleted): newer ones the replay had to
    /// reach past, and older ones that could not have served as a backup.
    pub bad_snapshots: usize,
    /// Older snapshots left alone and not counted as backups: unreadable, or
    /// written under other [`Limits`]. Recovery did not need them.
    pub unusable_snapshots: usize,
    /// The directory held a journal but no usable order-id reservation file
    /// (missing, damaged or unreadable): [`open`] then assumes the previous
    /// run's loss bound was the larger of its own and the default one.
    pub reservation_file_unusable: bool,
    /// Commands replayed after the snapshot.
    pub replayed: u64,
    /// Sequence number of the last command applied: the engine continues at
    /// the next one.
    pub last_seq: u64,
    /// Bytes of a torn record cut off the end of the newest segment.
    pub truncated_bytes: u64,
}

/// A recovered engine, ready for [`spawn_engine`](crate::spawn_engine).
#[derive(Debug)]
pub struct Recovery<B = OrderBook> {
    pub engine: Engine<B>,
    pub report: RecoveryReport,
}

fn invalid(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.into())
}

fn segment_name(first_seq: u64) -> String {
    format!("seg-{first_seq:020}.tfj")
}

fn snapshot_name(seq: u64) -> String {
    format!("snap-{seq:020}.tfs")
}

fn parse_name(name: &str, prefix: &str, suffix: &str) -> Option<u64> {
    let digits = name.strip_prefix(prefix)?.strip_suffix(suffix)?;
    if digits.len() != 20 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

/// Segments and snapshots of a directory, each sorted by sequence number.
#[derive(Debug, Default)]
struct Listing {
    segments: Vec<u64>,
    snapshots: Vec<u64>,
    /// Unfinished snapshot temp files (`snap-<seq>.tfs.tmp`) from a crash.
    temps: Vec<PathBuf>,
}

fn list(dir: &Path) -> io::Result<Listing> {
    let mut listing = Listing::default();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if let Some(seq) = parse_name(name, "seg-", ".tfj") {
            listing.segments.push(seq);
        } else if let Some(seq) = parse_name(name, "snap-", ".tfs") {
            listing.snapshots.push(seq);
        } else if name
            .strip_suffix(".tmp")
            .and_then(|n| parse_name(n, "snap-", ".tfs"))
            .is_some()
        {
            // An unfinished snapshot from a crash; never renamed, never valid.
            listing.temps.push(entry.path());
        }
    }
    listing.segments.sort_unstable();
    listing.snapshots.sort_unstable();
    Ok(listing)
}

/// Takes the journal directory's exclusive lock, held until the returned
/// file is dropped (or the process exits, however it exits).
///
/// # Errors
/// `ResourceBusy` if another writer or recovery, in this process or any
/// other, holds it.
fn lock_dir(dir: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join(LOCK_FILE))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(fs::TryLockError::WouldBlock) => Err(io::Error::new(
            io::ErrorKind::ResourceBusy,
            format!(
                "journal directory {} is in use by another journal writer or recovery",
                dir.display()
            ),
        )),
        Err(fs::TryLockError::Error(e)) => Err(e),
    }
}

/// Makes a rename or a new file durable (Unix); a no-op elsewhere, where a
/// directory cannot be opened for syncing.
fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        File::open(dir)?.sync_all()
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        Ok(())
    }
}

fn put_limits(out: &mut Vec<u8>, limits: Limits) {
    out.extend_from_slice(&limits.max_qty.0.to_le_bytes());
    out.extend_from_slice(&limits.max_price.0.to_le_bytes());
}

fn side_byte(side: Side) -> u8 {
    match side {
        Side::Buy => 0,
        Side::Sell => 1,
    }
}

fn stp_byte(stp: StpMode) -> u8 {
    match stp {
        StpMode::None => 0,
        StpMode::CancelNewest => 1,
        StpMode::CancelOldest => 2,
        StpMode::CancelBoth => 3,
    }
}

/// Little-endian reader over a byte slice; `None` when it runs out.
struct Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let end = self.pos.checked_add(n)?;
        let slice = self.bytes.get(self.pos..end)?;
        self.pos = end;
        Some(slice)
    }

    fn u8(&mut self) -> Option<u8> {
        self.take(1).map(|b| b[0])
    }

    fn u32(&mut self) -> Option<u32> {
        self.take(4)
            .map(|b| u32::from_le_bytes(b.try_into().expect("4 bytes")))
    }

    fn u64(&mut self) -> Option<u64> {
        self.take(8)
            .map(|b| u64::from_le_bytes(b.try_into().expect("8 bytes")))
    }

    fn i64(&mut self) -> Option<i64> {
        self.take(8)
            .map(|b| i64::from_le_bytes(b.try_into().expect("8 bytes")))
    }

    fn limits(&mut self) -> Option<Limits> {
        Some(Limits {
            max_qty: Qty(self.i64()?),
            max_price: Price(self.i64()?),
        })
    }
}

fn check_limits(found: Limits, configured: Limits, what: &str) -> io::Result<()> {
    if found == configured {
        Ok(())
    } else {
        Err(invalid(format!(
            "{what} was written with limits {found:?}, but the engine is configured with \
             {configured:?}; replaying under other limits would not rebuild the same book"
        )))
    }
}

// ---------------------------------------------------------------------------
// Snapshots

fn encode_snapshot(
    seq: u64,
    limits: Limits,
    max_order_id: u64,
    orders: &[RestingOrder],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(48 + orders.len() * SNAPSHOT_ORDER_LEN + 8);
    out.extend_from_slice(&SNAPSHOT_MAGIC);
    out.extend_from_slice(&seq.to_le_bytes());
    put_limits(&mut out, limits);
    out.extend_from_slice(&max_order_id.to_le_bytes());
    out.extend_from_slice(&(orders.len() as u64).to_le_bytes());
    for o in orders {
        out.extend_from_slice(&o.id.0.to_le_bytes());
        out.push(side_byte(o.side));
        out.extend_from_slice(&o.price.0.to_le_bytes());
        out.extend_from_slice(&o.qty.0.to_le_bytes());
        out.extend_from_slice(&o.account.0.to_le_bytes());
        out.push(stp_byte(o.stp));
    }
    let mut check = Fnv1a::new();
    check.write(&out);
    out.extend_from_slice(&check.finish().to_le_bytes());
    out
}

/// A decoded snapshot.
#[derive(Debug, PartialEq, Eq)]
struct Snapshot {
    seq: u64,
    limits: Limits,
    max_order_id: u64,
    orders: Vec<RestingOrder>,
}

fn decode_snapshot(bytes: &[u8]) -> Option<Snapshot> {
    let body_len = bytes.len().checked_sub(8)?;
    let (body, tail) = bytes.split_at(body_len);
    let mut check = Fnv1a::new();
    check.write(body);
    if check.finish().to_le_bytes() != tail {
        return None;
    }
    let mut r = Reader::new(body);
    if r.take(8)? != SNAPSHOT_MAGIC {
        return None;
    }
    let seq = r.u64()?;
    let limits = r.limits()?;
    let max_order_id = r.u64()?;
    let count = usize::try_from(r.u64()?).ok()?;
    if count.checked_mul(SNAPSHOT_ORDER_LEN)? != body.len() - r.pos {
        return None;
    }
    let mut orders = Vec::with_capacity(count);
    for _ in 0..count {
        let id = OrderId(r.u64()?);
        let side = match r.u8()? {
            0 => Side::Buy,
            1 => Side::Sell,
            _ => return None,
        };
        let price = Price(r.i64()?);
        let qty = Qty(r.i64()?);
        let account = AccountId(r.u32()?);
        let stp = match r.u8()? {
            0 => StpMode::None,
            1 => StpMode::CancelNewest,
            2 => StpMode::CancelOldest,
            3 => StpMode::CancelBoth,
            _ => return None,
        };
        orders.push(RestingOrder {
            id,
            side,
            price,
            qty,
            account,
            stp,
        });
    }
    Some(Snapshot {
        seq,
        limits,
        max_order_id,
        orders,
    })
}

/// The last start's reservation and loss bound, `None` if there is no valid
/// reservation file.
///
/// The file is read with a bounded read; an over-long, damaged or unreadable
/// file counts as missing (the snapshots and segments still recover, and
/// [`open`] then assumes the larger default loss bound).
fn read_ids(dir: &Path) -> Option<(u64, u64)> {
    let mut bytes = Vec::with_capacity(33);
    File::open(dir.join(IDS_FILE))
        .and_then(|file| file.take(33).read_to_end(&mut bytes))
        .ok()?;
    if bytes.len() != 32 {
        return None;
    }
    let mut check = Fnv1a::new();
    check.write(&bytes[..24]);
    if check.finish().to_le_bytes() != bytes[24..] || bytes[..8] != IDS_MAGIC {
        return None;
    }
    let mut r = Reader::new(&bytes[8..24]);
    r.u64().zip(r.u64())
}

/// Writes the reservation file atomically, like a snapshot.
fn write_ids(dir: &Path, reserved: u64, bound: u64) -> io::Result<()> {
    let mut bytes = IDS_MAGIC.to_vec();
    bytes.extend_from_slice(&reserved.to_le_bytes());
    bytes.extend_from_slice(&bound.to_le_bytes());
    let mut check = Fnv1a::new();
    check.write(&bytes);
    bytes.extend_from_slice(&check.finish().to_le_bytes());
    let tmp = dir.join(format!("{IDS_FILE}.tmp"));
    {
        let mut file = File::create(&tmp)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
    }
    fs::rename(&tmp, dir.join(IDS_FILE))?;
    sync_dir(dir)
}

/// Sequence number and limits of a snapshot whose checksum holds, without
/// decoding its orders.
fn snapshot_header(bytes: &[u8]) -> Option<(u64, Limits)> {
    let body_len = bytes.len().checked_sub(8)?;
    let (body, tail) = bytes.split_at(body_len);
    let mut check = Fnv1a::new();
    check.write(body);
    if check.finish().to_le_bytes() != tail {
        return None;
    }
    let mut r = Reader::new(body);
    if r.take(8)? != SNAPSHOT_MAGIC {
        return None;
    }
    Some((r.u64()?, r.limits()?))
}

/// Writes a snapshot atomically: temp file, sync, rename, sync the directory.
fn write_snapshot(
    dir: &Path,
    seq: u64,
    limits: Limits,
    max_order_id: u64,
    orders: &[RestingOrder],
) -> io::Result<()> {
    let bytes = encode_snapshot(seq, limits, max_order_id, orders);
    let tmp = dir.join(format!("{}.tmp", snapshot_name(seq)));
    {
        let mut file = File::create(&tmp)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
    }
    fs::rename(&tmp, dir.join(snapshot_name(seq)))?;
    sync_dir(dir)
}

// ---------------------------------------------------------------------------
// Segments

fn segment_header(first_seq: u64, limits: Limits) -> Vec<u8> {
    let mut out = Vec::with_capacity(SEGMENT_HEADER_LEN);
    out.extend_from_slice(&SEGMENT_MAGIC);
    out.extend_from_slice(&first_seq.to_le_bytes());
    put_limits(&mut out, limits);
    out
}

/// Appends one journal record for command `seq`.
fn encode_record(seq: u64, cmd: &Command, out: &mut Vec<u8>) {
    let start = out.len();
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(&seq.to_le_bytes());
    encode_command(cmd, out);
    let len = u32::try_from(out.len() - start - 12).expect("command encoding is short");
    out[start..start + 4].copy_from_slice(&len.to_le_bytes());
    let mut check = Fnv1a::new();
    check.write(&out[start..]);
    out.extend_from_slice(&check.finish().to_le_bytes());
}

/// Result of scanning one segment.
struct SegmentScan {
    /// Bytes up to the end of the last good record (or the header).
    good_len: u64,
    /// The file was longer than `good_len`.
    damaged: bool,
    /// The bytes after `good_len` look like an interrupted append: a record
    /// cut short by the end of the file, or a bad record with nothing but
    /// zeros (a file extended but never written) after it. A bad record with
    /// any other data after it is damage, never a torn write.
    torn_tail: bool,
}

/// Reads segment `path`, passing each good record to `apply` in file order,
/// and stops at the first incomplete or damaged record.
fn scan_segment<F>(
    path: &Path,
    first_seq: u64,
    limits: Limits,
    mut apply: F,
) -> io::Result<SegmentScan>
where
    F: FnMut(u64, Command) -> io::Result<()>,
{
    let mut bytes = Vec::new();
    BufReader::new(File::open(path)?).read_to_end(&mut bytes)?;
    let name = path.display();
    if bytes.len() < SEGMENT_HEADER_LEN {
        return Ok(SegmentScan {
            good_len: 0,
            damaged: !bytes.is_empty(),
            torn_tail: true,
        });
    }
    let mut r = Reader::new(&bytes);
    if r.take(8) != Some(&SEGMENT_MAGIC[..]) {
        return Err(invalid(format!("{name}: not a tickforge journal segment")));
    }
    if r.u64() != Some(first_seq) {
        return Err(invalid(format!(
            "{name}: header does not match the file name"
        )));
    }
    let found = r.limits().expect("header length checked");
    check_limits(found, limits, &format!("journal segment {name}"))?;

    let mut expected = first_seq;
    let mut good = r.pos;
    let mut torn_tail = true;
    loop {
        if r.pos == bytes.len() {
            break;
        }
        let (seq, cmd) = match read_record(&mut r) {
            RecordRead::Record(seq, cmd) => (seq, cmd),
            stop => {
                torn_tail = looks_torn(&bytes, good, &stop);
                break;
            }
        };
        if seq != expected {
            return Err(invalid(format!(
                "{name}: record for command {seq} where {expected} was expected"
            )));
        }
        apply(seq, cmd)?;
        expected += 1;
        good = r.pos;
    }
    Ok(SegmentScan {
        good_len: good as u64,
        damaged: good < bytes.len(),
        torn_tail,
    })
}

/// Whether the bytes from `good` (where reading stopped with `stop`) are the
/// trace of an interrupted append rather than damage. A torn append leaves
/// a final frame cut short by the end of the file, or zeros (a file
/// extended but never written): so a frame whose length runs past the end
/// of the file, zeros, or a complete bad frame followed by nothing but
/// zeros. A complete bad frame with any non-zero byte after it is damage.
/// Even then, any intact record found anywhere after `good` (a damaged
/// length field can make a frame seem to swallow it, whatever its sequence
/// number) is evidence of data, not of a torn write.
fn looks_torn(bytes: &[u8], good: usize, stop: &RecordRead) -> bool {
    let rest = &bytes[good..];
    let tail_ok = match *stop {
        RecordRead::Incomplete => true,
        RecordRead::Bad { end: Some(end) } => bytes[end..].iter().all(|&b| b == 0),
        _ => rest.iter().all(|&b| b == 0),
    };
    if !tail_ok {
        return false;
    }
    // Bounded: no record starts past the last non-zero byte, and before it
    // there is at most one frame (an incomplete one, or a complete one
    // followed by zeros), so fewer than one record's worth of positions.
    let Some(last) = rest.iter().rposition(|&b| b != 0) else {
        return true;
    };
    !(good + 1..=good + last).any(|pos| {
        let mut r = Reader { bytes, pos };
        matches!(read_record(&mut r), RecordRead::Record(..))
    })
}

/// What [`read_record`] found.
#[derive(Debug, PartialEq, Eq)]
enum RecordRead {
    Record(u64, Command),
    /// The file ends inside the record: an append cut short.
    Incomplete,
    /// A record that cannot be one: a length out of range (`end` is `None`,
    /// the record's extent is unknown), or a complete record that fails its
    /// checksum or does not decode (`end` is where it ends).
    Bad {
        end: Option<usize>,
    },
}

/// Reads one record.
fn read_record(r: &mut Reader<'_>) -> RecordRead {
    let start = r.pos;
    let Some(len) = r.u32() else {
        return RecordRead::Incomplete;
    };
    let len = len as usize;
    if len == 0 || len > MAX_COMMAND_LEN {
        return RecordRead::Bad { end: None };
    }
    let (Some(seq), Some(payload)) = (r.u64(), r.take(len)) else {
        return RecordRead::Incomplete;
    };
    let end = r.pos;
    let Some(check) = r.u64() else {
        return RecordRead::Incomplete;
    };
    let bad = RecordRead::Bad { end: Some(r.pos) };
    let mut h = Fnv1a::new();
    h.write(&r.bytes[start..end]);
    if h.finish() != check {
        return bad;
    }
    match decode_command(payload) {
        Ok((cmd, used)) if used == len => RecordRead::Record(seq, cmd),
        _ => bad,
    }
}

// ---------------------------------------------------------------------------
// Recovery

/// Rebuilds the engine from the journal in `dir` (an empty or missing
/// directory gives a fresh engine). `limits` must be the limits the journal
/// was written with.
///
/// Once every check has passed it repairs: unfinished snapshot temp files
/// and damaged snapshots are deleted and a torn record at the end of the
/// newest segment is cut off. It holds the directory's lock while it works,
/// so it cannot run beside a journal writer.
///
/// A journal it may not write (a read-only archive: the lock file cannot be
/// created or opened for writing) is recovered without repairs: nothing on
/// disk changes, and the torn bytes it reports are only skipped. It then
/// takes a shared lock if the lock file exists, so it still refuses to read
/// beside a running writer.
///
/// # Errors
/// I/O errors, `ResourceBusy` if a journal writer or another recovery holds
/// the directory, and `InvalidData` for damage that cannot be a torn final
/// write: a bad record with more data after it, a bad record before the
/// newest segment's end, a sequence gap, a limits mismatch, or segments that
/// do not reach back to the snapshot.
pub fn recover<B: Book>(dir: &Path, limits: Limits) -> io::Result<Recovery<B>> {
    if !dir.exists() {
        return Ok(Recovery {
            engine: Engine::new(B::with_limits(limits)),
            report: RecoveryReport::default(),
        });
    }
    let (_lock, repair) = match lock_dir(dir) {
        Ok(lock) => (Some(lock), true),
        Err(e) if read_only(&e) => (lock_shared(dir)?, false),
        Err(e) => return Err(e),
    };
    recover_locked(dir, limits, repair).map(|recovered| recovered.recovery)
}

fn read_only(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem
    )
}

/// A shared lock on an existing lock file, opened for reading only; `None`
/// if there is no lock file.
fn lock_shared(dir: &Path) -> io::Result<Option<File>> {
    let file = match File::open(dir.join(LOCK_FILE)) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    match file.try_lock_shared() {
        Ok(()) => Ok(Some(file)),
        Err(fs::TryLockError::WouldBlock) => Err(io::Error::new(
            io::ErrorKind::ResourceBusy,
            format!(
                "journal directory {} is in use by a journal writer",
                dir.display()
            ),
        )),
        Err(fs::TryLockError::Error(e)) => Err(e),
    }
}

/// What [`recover_locked`] found besides the recovery itself.
struct Recovered<B> {
    recovery: Recovery<B>,
    /// The directory held any journal at all.
    had_journal: bool,
    /// Snapshots that can serve as backups (checksum and limits hold),
    /// sorted; retention counts only these.
    snapshots: Vec<u64>,
    /// The loss bound the last start recorded, if it recorded one.
    previous_bound: Option<u64>,
}

/// [`recover`] for a caller that holds the directory's lock. Changes nothing
/// on disk unless `repair`.
fn recover_locked<B: Book>(dir: &Path, limits: Limits, repair: bool) -> io::Result<Recovered<B>> {
    let mut report = RecoveryReport::default();
    let listing = list(dir)?;
    let ids = read_ids(dir);
    let had_journal = !listing.segments.is_empty()
        || !listing.snapshots.is_empty()
        || ids.is_some()
        || dir.join(IDS_FILE).exists();
    report.reservation_file_unusable = had_journal && ids.is_none();

    let mut base: Option<(u64, B)> = None;
    let mut bad = Vec::new();
    let mut usable = Vec::new();
    for &seq in listing.snapshots.iter().rev() {
        let path = dir.join(snapshot_name(seq));
        if base.is_some() {
            // Older snapshots are not needed, but retention counts them as
            // backups: a damaged one is removed, one that cannot be read or
            // was written under other limits is left alone and not counted.
            // Only the checksum is verified, no book is built.
            match fs::read(&path) {
                Err(_) => report.unusable_snapshots += 1,
                Ok(bytes) => match snapshot_header(&bytes) {
                    Some((s, found)) if s == seq && found == limits => usable.push(seq),
                    Some((s, _)) if s == seq => report.unusable_snapshots += 1,
                    _ => {
                        report.bad_snapshots += 1;
                        bad.push(seq);
                    }
                },
            }
            continue;
        }
        let bytes = fs::read(&path)?;
        match decode_snapshot(&bytes).filter(|snap| snap.seq == seq) {
            Some(snap) => {
                check_limits(snap.limits, limits, &format!("snapshot {seq}"))?;
                let book = B::from_resting(limits, &snap.orders).map_err(|e| {
                    invalid(format!(
                        "snapshot {seq} does not rebuild a valid book: {}",
                        e.0
                    ))
                })?;
                report.snapshot_seq = seq;
                report.snapshot_orders = snap.orders.len();
                report.max_order_id = snap.max_order_id;
                base = Some((seq, book));
                usable.push(seq);
            }
            _ => {
                report.bad_snapshots += 1;
                bad.push(seq);
            }
        }
    }
    let (base_seq, book) = base.unwrap_or_else(|| (0, B::with_limits(limits)));
    let mut engine = Engine::resume(book, base_seq);

    let last_index = listing.segments.len().checked_sub(1);
    // Repairs wait until every check has passed, so a refused recovery
    // leaves the directory as it found it.
    let mut torn: Option<(PathBuf, u64)> = None;
    for (i, &first) in listing.segments.iter().enumerate() {
        // A segment whose successor starts at or before the next command we
        // need holds nothing new.
        if let Some(&next) = listing.segments.get(i + 1) {
            if next <= engine.last_seq() + 1 {
                continue;
            }
        }
        if first > engine.last_seq() + 1 {
            return Err(invalid(format!(
                "journal has no record of commands {} to {} (segment {first} is the next one)",
                engine.last_seq() + 1,
                first - 1
            )));
        }
        let path = dir.join(segment_name(first));
        let scan = scan_segment(&path, first, limits, |seq, cmd| {
            if seq == engine.last_seq() + 1 {
                if let Command::NewOrder { id, .. } = cmd {
                    report.max_order_id = report.max_order_id.max(id.0);
                }
                engine.handle(cmd, |_| {});
                report.replayed += 1;
            }
            Ok(())
        })?;
        if scan.damaged {
            if Some(i) != last_index {
                return Err(invalid(format!(
                    "{}: damaged record at byte {} before the newest segment",
                    path.display(),
                    scan.good_len
                )));
            }
            if !scan.torn_tail {
                return Err(invalid(format!(
                    "{}: damaged record at byte {} followed by more data; this is not \
                     an interrupted write, refusing to drop the rest",
                    path.display(),
                    scan.good_len
                )));
            }
            torn = Some((path, scan.good_len));
        }
    }
    // A damaged snapshot still proves its commands happened: the replay must
    // reach it, or recovery would silently go back in time.
    if let Some(&newest) = listing.snapshots.last() {
        if engine.last_seq() < newest {
            return Err(invalid(format!(
                "snapshot {newest} is damaged and the journal only reaches command {}",
                engine.last_seq()
            )));
        }
    }
    if let Some((path, good_len)) = &torn {
        report.truncated_bytes = fs::metadata(path)?.len() - good_len;
    }
    report.last_seq = engine.last_seq();
    // The reservation file keeps the last reservation even if the snapshot
    // that recorded it is lost.
    if let Some((reserved, _)) = ids {
        report.max_order_id = report.max_order_id.max(reserved);
    }
    usable.reverse();
    let recovered = Recovered {
        recovery: Recovery { engine, report },
        had_journal,
        snapshots: usable,
        previous_bound: ids.map(|(_, bound)| bound),
    };
    if !repair {
        return Ok(recovered);
    }
    if let Some((path, good_len)) = torn {
        let file = OpenOptions::new().write(true).open(&path)?;
        file.set_len(good_len)?;
        file.sync_all()?;
    } else if let Some(&newest) = listing.segments.last() {
        // The writer of a crashed process may not have synced its last
        // writes; sync them before anything newer (the next start's snapshot
        // and segment) can reach the disk ahead of them.
        OpenOptions::new()
            .write(true)
            .open(dir.join(segment_name(newest)))?
            .sync_all()?;
    }
    // Damaged snapshots have served their purpose (the replay reached past
    // the newer ones; the older ones are older than the base); left in place
    // they would count against `keep_snapshots`.
    for &seq in &bad {
        fs::remove_file(dir.join(snapshot_name(seq)))?;
    }
    for temp in &listing.temps {
        fs::remove_file(temp)?;
    }
    Ok(recovered)
}

// ---------------------------------------------------------------------------
// Writer

/// Progress of a running journal, shared with whoever wants to watch it.
#[derive(Debug, Default)]
pub struct JournalStatus {
    written: AtomicU64,
    durable: AtomicU64,
    snapshot: AtomicU64,
    failed: AtomicBool,
    error: Mutex<Option<String>>,
}

impl JournalStatus {
    /// Last command handed to the operating system (survives a process crash).
    #[must_use]
    pub fn written_seq(&self) -> u64 {
        self.written.load(Ordering::Acquire)
    }

    /// Last command synced to storage (survives power loss).
    #[must_use]
    pub fn durable_seq(&self) -> u64 {
        self.durable.load(Ordering::Acquire)
    }

    /// Sequence number of the newest snapshot written, 0 if none.
    #[must_use]
    pub fn snapshot_seq(&self) -> u64 {
        self.snapshot.load(Ordering::Acquire)
    }

    /// The first write error, after which nothing more is journaled.
    #[must_use]
    pub fn error(&self) -> Option<String> {
        if !self.failed.load(Ordering::Acquire) {
            return None;
        }
        self.error
            .lock()
            .map_or_else(|p| p.into_inner().clone(), |e| e.clone())
    }

    /// True once the writer has failed (an I/O error or a panic): from then
    /// on commands are no longer journaled. One atomic load; cheap enough to
    /// check per order.
    #[must_use]
    pub fn failed(&self) -> bool {
        self.failed.load(Ordering::Acquire)
    }

    fn fail(&self, err: &io::Error) {
        let mut slot = self
            .error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if slot.is_none() {
            *slot = Some(err.to_string());
        }
        self.failed.store(true, Ordering::Release);
    }
}

/// Marks the journal failed if the writer thread unwinds.
struct PanicGuard(Arc<JournalStatus>);

impl Drop for PanicGuard {
    fn drop(&mut self) {
        if thread::panicking() {
            self.0.fail(&io::Error::other("journal writer panicked"));
        }
    }
}

/// Set by the writer just before it parks; the tap wakes it at the end of a
/// batch only then.
#[derive(Debug, Default)]
struct WriterWake {
    sleeping: AtomicBool,
    /// Set when the tap is dropped: no command will follow.
    closed: AtomicBool,
    /// Times the writer parked, for tests.
    #[cfg(test)]
    parks: AtomicU64,
    /// Timeout of the writer's latest park in milliseconds, for tests.
    #[cfg(test)]
    last_park_ms: AtomicU64,
}

/// The [`CommandTap`] that feeds the journal writer. Pass it to
/// [`spawn_engine`](crate::spawn_engine).
pub struct JournalTap {
    ring: Producer<(u64, Command)>,
    writer: Thread,
    wake: Arc<WriterWake>,
}

impl std::fmt::Debug for JournalTap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JournalTap")
            .field("ring", &self.ring)
            .finish()
    }
}

impl CommandTap for JournalTap {
    #[inline]
    fn record(&mut self, seq: u64, cmd: &Command) {
        let mut item = (seq, *cmd);
        let mut backoff = Backoff::new();
        loop {
            match self.ring.try_push(item) {
                Ok(()) => return,
                Err(back) => {
                    // The writer only goes away after a panic; its status
                    // carries the failure, so do not wedge the engine.
                    if self.ring.is_abandoned() {
                        return;
                    }
                    item = back;
                    self.writer.unpark();
                    backoff.snooze();
                }
            }
        }
    }

    #[inline]
    fn batch_end(&mut self) {
        fence(Ordering::SeqCst);
        if self.wake.sleeping.load(Ordering::SeqCst) {
            self.writer.unpark();
        }
    }
}

impl Drop for JournalTap {
    /// Tells the writer that no command will follow and wakes it, so it
    /// finishes now instead of when its next fsync falls due.
    fn drop(&mut self) {
        self.wake.closed.store(true, Ordering::SeqCst);
        self.writer.unpark();
    }
}

/// Handle to the journal writer thread.
#[derive(Debug)]
pub struct JournalWriter {
    handle: JoinHandle<io::Result<()>>,
    status: Arc<JournalStatus>,
}

impl JournalWriter {
    /// Shared progress counters.
    #[must_use]
    pub fn status(&self) -> Arc<JournalStatus> {
        Arc::clone(&self.status)
    }

    /// Waits for the writer to finish. It finishes once the tap is dropped
    /// (the engine thread exited) and every command has been written, synced
    /// and covered by a final snapshot.
    ///
    /// # Errors
    /// The first I/O error the writer hit, or a panic of the writer thread.
    pub fn join(self) -> io::Result<()> {
        self.handle
            .join()
            .map_err(|_| io::Error::other("journal writer panicked"))?
    }
}

/// Recovers the engine from `config.dir` and starts the journal writer, which
/// continues where the recovered journal ends.
///
/// Use as `spawn_engine(engine_config, recovery.engine, tap)`; the engine and
/// the tap must not be separated, or the journal will miss commands.
///
/// The writer holds the directory's exclusive lock (the file [`LOCK_FILE`])
/// from before recovery until it finishes, so a second writer or a
/// [`recover`] on the same directory, in any process, fails instead of
/// overwriting this one's files.
///
/// Order ids: unless the directory held no journal, the returned
/// `report.max_order_id` is the recovered one plus
/// [`JournalConfig::max_lost_on_crash`], the most ids the previous run can
/// have handed out without journaling them. The start snapshot records it
/// (synced) before this returns, so an allocator that continues above it
/// never reissues an id, however many runs crash in a row.
///
/// # Errors
/// Anything [`recover`] refuses (`ResourceBusy` if the directory is in use),
/// and I/O errors creating the directory, the first snapshot or the first
/// segment.
pub fn open<B: Book>(
    config: &JournalConfig,
    limits: Limits,
) -> io::Result<(Recovery<B>, JournalTap, JournalWriter)> {
    fs::create_dir_all(&config.dir)?;
    let lock = lock_dir(&config.dir)?;
    let Recovered {
        mut recovery,
        had_journal,
        snapshots,
        previous_bound,
    } = recover_locked::<B>(&config.dir, limits, true)?;
    let bound = config.max_lost_on_crash();
    if had_journal {
        // The previous run may have used a larger ring than this one; if its
        // bound is unknown, assume at least the default ring.
        let previous =
            previous_bound.unwrap_or_else(|| JournalConfig::new(&config.dir).max_lost_on_crash());
        let skip = previous.max(bound);
        let report = &mut recovery.report;
        report.max_order_id = report
            .max_order_id
            .checked_add(skip)
            // The allocator hands out an id only while the one after it is
            // representable, so the first id must be below u64::MAX.
            .filter(|&id| id < u64::MAX - 1)
            .ok_or_else(|| {
                invalid(format!(
                    "order ids are exhausted: the journal has handed out ids up to {}, \
                     and a restart must skip {skip} more",
                    report.max_order_id
                ))
            })?;
    }
    // Durable before any id above the previous reservation is handed out;
    // the start snapshot records it too.
    write_ids(&config.dir, recovery.report.max_order_id, bound)?;
    let (tap, writer) = start(
        config,
        limits,
        lock,
        snapshots,
        recovery.engine.last_seq(),
        recovery.report.max_order_id,
        &recovery.engine.book().resting_orders(),
    )?;
    Ok((recovery, tap, writer))
}

/// Starts a writer for a book whose state after command `last_seq` is
/// `orders`. Writes a snapshot of that state, then opens a new segment at
/// `last_seq + 1`. The writer keeps `lock` until it finishes; `snapshots` are
/// the existing ones retention may count as backups.
fn start(
    config: &JournalConfig,
    limits: Limits,
    lock: File,
    snapshots: Vec<u64>,
    last_seq: u64,
    max_order_id: u64,
    orders: &[RestingOrder],
) -> io::Result<(JournalTap, JournalWriter)> {
    let dir = config.dir.clone();
    let listing = list(&dir)?;
    let shadow = OrderBook::from_resting(limits, orders)
        .map_err(|e| invalid(format!("recovered book is not valid: {}", e.0)))?;
    let status = Arc::new(JournalStatus::default());
    status.written.store(last_seq, Ordering::Release);
    status.durable.store(last_seq, Ordering::Release);

    let mut writer = Writer {
        dir,
        limits,
        fsync_interval: config.fsync_interval,
        snapshot_every: config.snapshot_every.max(1),
        keep_snapshots: config.keep_snapshots.max(1),
        segments: listing.segments,
        snapshots,
        file: None,
        buf: Vec::with_capacity(1 << 16),
        shadow,
        last_seq,
        max_order_id,
        since_snapshot: 0,
        unsynced: false,
        last_sync: Instant::now(),
        status: Arc::clone(&status),
        _lock: lock,
    };
    // Every start begins at a fresh snapshot (replacing a damaged one of the
    // same number, if any) and a fresh segment, so nothing is ever appended
    // after a torn record.
    writer.snapshot()?;
    writer.open_segment()?;
    writer.retain()?;

    let (ring_tx, ring_rx) = channel::<(u64, Command)>(config.ring_capacity.max(2));
    let wake = Arc::new(WriterWake::default());
    let thread_wake = Arc::clone(&wake);
    let guard = PanicGuard(Arc::clone(&status));
    let handle = thread::Builder::new()
        .name("tickforge-journal".into())
        .spawn(move || {
            let _guard = guard;
            writer.run(ring_rx, &thread_wake)
        })?;
    let tap = JournalTap {
        ring: ring_tx,
        writer: handle.thread().clone(),
        wake,
    };
    Ok((tap, JournalWriter { handle, status }))
}

struct Writer {
    dir: PathBuf,
    limits: Limits,
    fsync_interval: Duration,
    snapshot_every: u64,
    keep_snapshots: usize,
    segments: Vec<u64>,
    snapshots: Vec<u64>,
    file: Option<File>,
    buf: Vec<u8>,
    shadow: OrderBook,
    last_seq: u64,
    max_order_id: u64,
    since_snapshot: u64,
    unsynced: bool,
    last_sync: Instant,
    status: Arc<JournalStatus>,
    /// The directory's exclusive lock, released when the writer finishes.
    _lock: File,
}

/// Commands drained from the ring per write.
const DRAIN: usize = 4096;
/// Longest park of an idle writer with no fsync due.
const IDLE_PARK: Duration = Duration::from_millis(100);

impl Writer {
    fn run(mut self, mut ring: Consumer<(u64, Command)>, wake: &WriterWake) -> io::Result<()> {
        let mut events = Vec::with_capacity(256);
        let mut failed: Option<io::Error> = None;
        loop {
            let drained = ring.pop_batch(DRAIN, |(seq, cmd)| {
                if failed.is_none() {
                    self.append(seq, cmd, &mut events);
                }
            });
            if failed.is_none() {
                if let Err(e) = self.after_drain(drained) {
                    self.status.fail(&e);
                    failed = Some(e);
                }
            }
            if drained > 0 {
                continue;
            }
            // `closed` is read before the ring, so every command pushed
            // before the tap went away is seen here.
            let closed = wake.closed.load(Ordering::SeqCst) || ring.is_abandoned();
            if closed && ring.is_empty() {
                break;
            }
            // Sleep until the next batch end or the next due fsync.
            wake.sleeping.store(true, Ordering::SeqCst);
            fence(Ordering::SeqCst);
            if ring.is_empty() && !ring.is_abandoned() && !wake.closed.load(Ordering::SeqCst) {
                #[cfg(test)]
                wake.parks.fetch_add(1, Ordering::Relaxed);
                // A failed writer never syncs again: a sync it still owes
                // must not keep it from parking.
                let timeout = if self.unsynced && failed.is_none() {
                    self.fsync_interval.saturating_sub(self.last_sync.elapsed())
                } else {
                    IDLE_PARK
                };
                #[cfg(test)]
                wake.last_park_ms
                    .store(timeout.as_millis() as u64, Ordering::SeqCst);
                thread::park_timeout(timeout);
            }
            wake.sleeping.store(false, Ordering::Relaxed);
        }
        if let Some(e) = failed {
            return Err(e);
        }
        self.finish().inspect_err(|e| self.status.fail(e))
    }

    /// Clean shutdown: everything synced, and a snapshot so the next start
    /// replays nothing.
    fn finish(&mut self) -> io::Result<()> {
        self.flush()?;
        self.sync()?;
        if self.since_snapshot > 0 {
            self.snapshot()?;
            self.retain()?;
        }
        Ok(())
    }

    fn append(&mut self, seq: u64, cmd: Command, events: &mut Vec<crate::messages::Event>) {
        debug_assert_eq!(seq, self.last_seq + 1, "journal got commands out of order");
        encode_record(seq, &cmd, &mut self.buf);
        if let Command::NewOrder { id, .. } = cmd {
            self.max_order_id = self.max_order_id.max(id.0);
        }
        events.clear();
        self.shadow.process(cmd, events);
        self.last_seq = seq;
        self.since_snapshot += 1;
    }

    fn after_drain(&mut self, drained: usize) -> io::Result<()> {
        if drained > 0 {
            self.flush()?;
        }
        if self.unsynced && self.last_sync.elapsed() >= self.fsync_interval {
            self.sync()?;
        }
        if self.since_snapshot >= self.snapshot_every {
            self.sync()?;
            self.snapshot()?;
            self.open_segment()?;
            self.retain()?;
        }
        Ok(())
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        let file = self.file.as_mut().expect("a segment is open");
        file.write_all(&self.buf)?;
        self.buf.clear();
        self.unsynced = true;
        self.status.written.store(self.last_seq, Ordering::Release);
        Ok(())
    }

    fn sync(&mut self) -> io::Result<()> {
        if self.unsynced {
            self.file.as_ref().expect("a segment is open").sync_data()?;
            self.unsynced = false;
            self.status.durable.store(self.last_seq, Ordering::Release);
        }
        self.last_sync = Instant::now();
        Ok(())
    }

    fn snapshot(&mut self) -> io::Result<()> {
        write_snapshot(
            &self.dir,
            self.last_seq,
            self.limits,
            self.max_order_id,
            &self.shadow.resting_orders(),
        )?;
        if self.snapshots.last() != Some(&self.last_seq) {
            self.snapshots.push(self.last_seq);
        }
        self.since_snapshot = 0;
        self.status.snapshot.store(self.last_seq, Ordering::Release);
        Ok(())
    }

    /// Starts segment `last_seq + 1`. Any file of that name holds no valid
    /// record (recovery would have replayed it), so it is replaced.
    fn open_segment(&mut self) -> io::Result<()> {
        let first = self.last_seq + 1;
        let mut file = File::create(self.dir.join(segment_name(first)))?;
        file.write_all(&segment_header(first, self.limits))?;
        file.sync_data()?;
        sync_dir(&self.dir)?;
        self.file = Some(file);
        if self.segments.last() != Some(&first) {
            self.segments.push(first);
        }
        Ok(())
    }

    /// Snapshot `seq` is on disk with its checksum, number and limits intact.
    fn snapshot_intact(&self, seq: u64) -> io::Result<bool> {
        match fs::read(self.dir.join(snapshot_name(seq))) {
            Ok(bytes) => Ok(snapshot_header(&bytes) == Some((seq, self.limits))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Deletes snapshots beyond `keep_snapshots` and segments every record of
    /// which is covered by the oldest kept snapshot.
    fn retain(&mut self) -> io::Result<()> {
        // Every kept snapshot but the newest (just written) is about to be
        // the backup that older files are deleted for: check it is still
        // intact on disk, and keep an older one instead if it is not.
        let mut i = self.snapshots.len().saturating_sub(self.keep_snapshots);
        while i + 1 < self.snapshots.len() {
            let seq = self.snapshots[i];
            if self.snapshot_intact(seq)? {
                i += 1;
                continue;
            }
            match fs::remove_file(self.dir.join(snapshot_name(seq))) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                _ => {}
            }
            self.snapshots.remove(i);
            i = self.snapshots.len().saturating_sub(self.keep_snapshots);
        }
        let excess = self.snapshots.len().saturating_sub(self.keep_snapshots);
        for seq in self.snapshots.drain(..excess) {
            fs::remove_file(self.dir.join(snapshot_name(seq)))?;
        }
        let Some(&oldest) = self.snapshots.first() else {
            return Ok(());
        };
        // Segment i covers [segments[i], segments[i + 1]); it is obsolete when
        // its successor starts at or before oldest + 1.
        let obsolete = self
            .segments
            .windows(2)
            .take_while(|w| w[1] <= oldest + 1)
            .count();
        for first in self.segments.drain(..obsolete) {
            fs::remove_file(self.dir.join(segment_name(first)))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::OrderKind;

    fn limit(id: u64, side: Side, price: i64, qty: i64) -> Command {
        Command::NewOrder {
            id: OrderId(id),
            side,
            kind: OrderKind::Limit {
                price: Price(price),
            },
            qty: Qty(qty),
            account: AccountId(id as u32 % 3),
            stp: StpMode::CancelOldest,
        }
    }

    fn read(r: &mut Reader<'_>) -> Option<(u64, Command)> {
        match read_record(r) {
            RecordRead::Record(seq, cmd) => Some((seq, cmd)),
            _ => None,
        }
    }

    #[test]
    fn records_round_trip_and_reject_damage() {
        let mut buf = Vec::new();
        encode_record(7, &limit(1, Side::Buy, 100, 5), &mut buf);
        encode_record(8, &Command::Cancel { id: OrderId(1) }, &mut buf);
        let mut r = Reader::new(&buf);
        assert_eq!(read(&mut r), Some((7, limit(1, Side::Buy, 100, 5))));
        assert_eq!(read(&mut r), Some((8, Command::Cancel { id: OrderId(1) })));
        assert_eq!(r.pos, buf.len());

        for cut in 0..buf.len() {
            let mut r = Reader::new(&buf[..cut]);
            let first = read(&mut r);
            let second = read(&mut r);
            assert!(second.is_none(), "cut at {cut} read a whole second record");
            assert!(first.is_none() || r.pos <= cut);
        }
        for i in 0..buf.len() {
            let mut bad = buf.clone();
            bad[i] ^= 0x40;
            let mut r = Reader::new(&bad);
            let a = read(&mut r);
            let b = read(&mut r);
            assert!(
                a.is_none() || b.is_none(),
                "flip at byte {i} went unnoticed"
            );
        }
    }

    #[test]
    fn snapshots_round_trip_and_reject_damage() {
        let orders = [
            RestingOrder {
                id: OrderId(3),
                side: Side::Buy,
                price: Price(99),
                qty: Qty(4),
                account: AccountId(2),
                stp: StpMode::CancelBoth,
            },
            RestingOrder {
                id: OrderId(9),
                side: Side::Sell,
                price: Price(101),
                qty: Qty(1),
                account: AccountId(0),
                stp: StpMode::None,
            },
        ];
        let limits = Limits::default();
        let bytes = encode_snapshot(42, limits, 77, &orders);
        assert_eq!(
            decode_snapshot(&bytes),
            Some(Snapshot {
                seq: 42,
                limits,
                max_order_id: 77,
                orders: orders.to_vec()
            })
        );
        for i in 0..bytes.len() {
            let mut bad = bytes.clone();
            bad[i] ^= 1;
            assert_eq!(
                decode_snapshot(&bad),
                None,
                "flip at byte {i} went unnoticed"
            );
        }
        assert_eq!(decode_snapshot(&bytes[..bytes.len() - 1]), None);
    }

    #[test]
    fn a_failed_writer_parks_when_idle() {
        let dir =
            std::env::temp_dir().join(format!("tickforge-journal-spin-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("read-only");
        fs::write(&path, b"").unwrap();
        // Writes to a read-only handle fail on every platform.
        let file = File::open(&path).unwrap();
        let status = Arc::new(JournalStatus::default());
        let writer = Writer {
            dir: dir.clone(),
            limits: Limits::default(),
            // An earlier batch is written and its sync falls due at once.
            fsync_interval: Duration::from_millis(1),
            snapshot_every: u64::MAX,
            keep_snapshots: 1,
            segments: Vec::new(),
            snapshots: Vec::new(),
            _lock: file.try_clone().unwrap(),
            file: Some(file),
            buf: Vec::new(),
            shadow: OrderBook::with_limits(Limits::default()),
            last_seq: 0,
            max_order_id: 0,
            since_snapshot: 0,
            unsynced: true,
            last_sync: Instant::now(),
            status: Arc::clone(&status),
        };
        let (mut tx, rx) = channel::<(u64, Command)>(16);
        let wake = Arc::new(WriterWake::default());
        let thread_wake = Arc::clone(&wake);
        let handle = thread::spawn(move || writer.run(rx, &thread_wake));
        // The next batch fails to write: the writer is failed with a sync
        // still pending that it will never do.
        tx.try_push((1, limit(1, Side::Buy, 100, 5))).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !status.failed() {
            assert!(Instant::now() < deadline, "writer did not fail");
            thread::sleep(Duration::from_millis(1));
        }
        thread::sleep(Duration::from_millis(50));
        let before = wake.parks.load(Ordering::Relaxed);
        thread::sleep(Duration::from_millis(500));
        let parks = wake.parks.load(Ordering::Relaxed) - before;
        drop(tx);
        handle.thread().unpark();
        assert!(handle.join().unwrap().is_err());
        let _ = fs::remove_dir_all(&dir);
        assert!(
            parks <= 20,
            "an idle failed writer woke {parks} times in 500 ms"
        );
    }

    #[test]
    fn dropping_the_tap_wakes_a_parked_writer() {
        let dir =
            std::env::temp_dir().join(format!("tickforge-journal-dropwake-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let config = JournalConfig {
            fsync_interval: Duration::from_secs(30),
            ring_capacity: 16,
            ..JournalConfig::new(&dir)
        };
        let (_recovery, mut tap, writer) =
            open::<OrderBook>(&config, Limits::default()).expect("open");
        let status = writer.status();
        tap.record(1, &limit(1, Side::Buy, 100, 5));
        tap.batch_end();
        // Wait until the writer has written the command and is parked until
        // its sync falls due, 30 s away.
        let wake = Arc::clone(&tap.wake);
        let deadline = Instant::now() + Duration::from_secs(10);
        while status.written_seq() < 1 || wake.last_park_ms.load(Ordering::SeqCst) < 1_000 {
            assert!(Instant::now() < deadline, "writer did not park");
            thread::sleep(Duration::from_millis(1));
        }
        let start = Instant::now();
        drop(tap);
        writer.join().expect("journal writer");
        let waited = start.elapsed();
        let _ = fs::remove_dir_all(&dir);
        assert!(
            waited < Duration::from_secs(5),
            "shutdown waited {waited:?}"
        );
        assert_eq!(status.durable_seq(), 1);
    }

    #[test]
    fn names_sort_by_sequence() {
        assert_eq!(segment_name(12), "seg-00000000000000000012.tfj");
        assert_eq!(
            parse_name(&segment_name(u64::MAX), "seg-", ".tfj"),
            Some(u64::MAX)
        );
        assert_eq!(parse_name("seg-12.tfj", "seg-", ".tfj"), None);
        assert_eq!(parse_name(&snapshot_name(5), "snap-", ".tfs"), Some(5));
    }
}
