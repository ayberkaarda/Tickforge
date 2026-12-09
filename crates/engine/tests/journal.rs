//! Journal, snapshots and recovery (M1).
//!
//! Every test compares against a plain `BaselineBook` run of the same seeded
//! command stream: after recovery the book must list exactly the resting
//! orders the reference had after the same number of commands, and an engine
//! continued from the recovered state must emit exactly the events an
//! uninterrupted run emits.
//!
//! `process_crash_recovers_the_exact_state` runs this test binary again as a
//! child process that journals a stream and exits without any shutdown (no
//! final flush of the engine, no final snapshot), then recovers from what the
//! child left on disk.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command as Process;
use std::time::{Duration, Instant};

use engine::codec::OutputHasher;
use engine::journal::{self, JournalConfig, RecoveryReport};
use engine::replay::CommandGen;
use engine::{
    spawn_engine, BaselineBook, Command, CommandTap, DenseBook, EngineConfig, Limits, NoTap,
    RestingOrder, SendError, SeqEvent,
};

const SEED: u64 = 0x6a6f_7572_6e61_6c31;
const CRASH_DIR_ENV: &str = "TICKFORGE_JOURNAL_CRASH_DIR";
const CRASH_AT_ENV: &str = "TICKFORGE_JOURNAL_CRASH_AT";

fn stream(n: usize) -> Vec<Command> {
    CommandGen::new(SEED).with_self_trade(3).take(n).collect()
}

/// A fresh, empty directory for one test, removed when the test passes.
struct TempDir(PathBuf);

impl std::ops::Deref for TempDir {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
}

fn temp_dir(name: &str) -> TempDir {
    let dir = std::env::temp_dir().join(format!("tickforge-journal-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");
    TempDir(dir)
}

fn config(dir: &Path, snapshot_every: u64) -> JournalConfig {
    JournalConfig {
        snapshot_every,
        fsync_interval: Duration::from_millis(1),
        ring_capacity: 1024,
        ..JournalConfig::new(dir)
    }
}

/// Resting orders of the reference book after `n` commands.
fn reference_state(commands: &[Command], n: usize) -> Vec<RestingOrder> {
    let mut book = BaselineBook::new();
    let mut out = Vec::new();
    for &cmd in &commands[..n] {
        out.clear();
        book.process(cmd, &mut out);
    }
    book.resting_orders()
}

/// Resting orders of the reference book after each of `from..=len` commands.
fn reference_states(commands: &[Command], from: usize) -> Vec<Vec<RestingOrder>> {
    let mut book = BaselineBook::new();
    let mut out = Vec::new();
    let mut states = Vec::new();
    for (i, &cmd) in commands.iter().enumerate() {
        if i >= from {
            states.push(book.resting_orders());
        }
        out.clear();
        book.process(cmd, &mut out);
    }
    states.push(book.resting_orders());
    states
}

/// Output hash of an uninterrupted run of `commands` (sequence numbers 1..).
fn reference_hash(commands: &[Command]) -> u64 {
    let mut book = BaselineBook::new();
    let mut hasher = OutputHasher::new();
    let mut out = Vec::new();
    for (i, &cmd) in commands.iter().enumerate() {
        out.clear();
        book.process(cmd, &mut out);
        for &event in &out {
            hasher.push(&SeqEvent {
                seq: i as u64 + 1,
                event,
            });
        }
    }
    hasher.finish()
}

/// Opens the journal in `dir`, runs `commands` through a journaled engine,
/// shuts down cleanly and returns every event the engine published.
fn run_journaled(cfg: &JournalConfig, commands: &[Command]) -> (RecoveryReport, Vec<SeqEvent>) {
    let (recovery, tap, writer) =
        journal::open::<DenseBook>(cfg, Limits::default()).expect("open journal");
    let report = recovery.report.clone();
    let (mut tx, mut rx, thread) =
        spawn_engine(EngineConfig::default(), recovery.engine, tap).expect("spawn");
    let mut events = Vec::new();
    for &cmd in commands {
        let mut cmd = cmd;
        loop {
            match tx.try_send(cmd) {
                Ok(()) => break,
                Err(SendError::Full(back)) => {
                    cmd = back;
                    rx.recv_batch(1024, |e| events.push(e));
                }
                Err(SendError::Stopped(_)) => panic!("engine stopped"),
            }
        }
    }
    tx.shutdown();
    rx.drain_until_stopped(|e| events.push(e));
    thread.join().expect("engine thread");
    writer.join().expect("journal writer");
    (report, events)
}

fn hash(events: &[SeqEvent]) -> u64 {
    let mut h = OutputHasher::new();
    for e in events {
        h.push(e);
    }
    h.finish()
}

fn snapshot_seq(path: &Path) -> u64 {
    let name = path.file_name().and_then(|n| n.to_str()).expect("name");
    name["snap-".len()..name.len() - ".tfs".len()]
        .parse()
        .expect("snapshot number")
}

fn files(dir: &Path, prefix: &str) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = fs::read_dir(dir)
        .expect("read dir")
        .map(|e| e.expect("entry").path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(prefix))
        })
        .collect();
    v.sort();
    v
}

#[test]
fn restart_in_pieces_matches_an_uninterrupted_run() {
    let dir = temp_dir("pieces");
    let commands = stream(12_000);
    let cfg = config(&dir, 1_000);
    let cuts = [0, 1, 2_500, 2_501, 7_000, 12_000];
    let mut events = Vec::new();
    for w in cuts.windows(2) {
        let (report, mut part) = run_journaled(&cfg, &commands[w[0]..w[1]]);
        assert_eq!(report.last_seq, w[0] as u64, "resumed at the wrong command");
        // A clean shutdown leaves a final snapshot: nothing to replay.
        assert_eq!(report.replayed, 0);
        assert_eq!(report.snapshot_seq, w[0] as u64);
        events.append(&mut part);
    }
    assert_eq!(hash(&events), reference_hash(&commands));

    let recovery = journal::recover::<BaselineBook>(&dir, Limits::default()).expect("recover");
    assert_eq!(recovery.report.last_seq, 12_000);
    let max_id = commands
        .iter()
        .filter_map(|c| match c {
            Command::NewOrder { id, .. } => Some(id.0),
            _ => None,
        })
        .max();
    // Above every journaled id, and above the ids each restart reserved.
    assert!(Some(recovery.report.max_order_id) >= max_id);
    assert!(recovery.report.max_order_id >= 4 * cfg.max_lost_on_crash());
    assert_eq!(
        recovery.engine.book().resting_orders(),
        reference_state(&commands, 12_000)
    );
    // Retention: two snapshots, and no segment wholly older than the oldest.
    assert_eq!(files(&dir, "snap-").len(), 2, "{:?}", files(&dir, "snap-"));
    assert!(files(&dir, "seg-").len() <= 3, "{:?}", files(&dir, "seg-"));
}

#[test]
fn replay_from_an_older_snapshot_and_a_torn_tail() {
    let dir = temp_dir("torn");
    let commands = stream(5_000);
    // One snapshot shortly after command 3000 (snapshots are taken between
    // drained batches) and the final one at 5000.
    run_journaled(&config(&dir, 3_000), &commands);
    let snaps = files(&dir, "snap-");
    assert_eq!(snaps.len(), 2, "{snaps:?}");
    assert_eq!(snapshot_seq(&snaps[1]), 5_000);
    let older = snapshot_seq(&snaps[0]);
    assert!((3_000..5_000).contains(&older), "{snaps:?}");
    fs::remove_file(&snaps[1]).expect("drop newest snapshot");

    let segments = files(&dir, "seg-");
    let last = segments.last().expect("a segment").clone();
    let full = fs::read(&last).expect("read segment");
    // Cut the segment at every few bytes: recovery must land on a complete
    // prefix of the stream, cut off the torn rest, and agree with the reference.
    let states = reference_states(&commands, older as usize);
    let mut previous = 0;
    for cut in (32..=full.len()).rev().step_by(613).chain([33, 32]) {
        fs::write(&last, &full[..cut]).expect("tear");
        let recovery =
            journal::recover::<DenseBook>(&dir, Limits::default()).expect("recover torn");
        let r = &recovery.report;
        assert_eq!(r.snapshot_seq, older);
        assert!(r.last_seq >= older && r.last_seq <= 5_000);
        assert_eq!(
            recovery.engine.book().resting_orders(),
            states[r.last_seq as usize - older as usize],
            "state after a cut at byte {cut}"
        );
        let len = fs::metadata(&last).expect("meta").len();
        assert_eq!(len + r.truncated_bytes, cut as u64);
        if previous != 0 {
            assert!(r.last_seq <= previous);
        }
        previous = r.last_seq;
    }
    assert_eq!(previous, older, "a header-only segment replays nothing");
}

#[test]
fn damage_that_is_not_a_torn_tail_is_an_error() {
    let dir = temp_dir("damage");
    let commands = stream(4_000);
    let cfg = JournalConfig {
        keep_snapshots: 10,
        ..config(&dir, 1_000)
    };
    run_journaled(&cfg, &commands);
    let segments = files(&dir, "seg-");
    let snaps = files(&dir, "snap-");
    assert!(segments.len() >= 2);

    // Wrong limits.
    let other = Limits {
        max_qty: engine::Qty(5),
        ..Limits::default()
    };
    let err = journal::recover::<DenseBook>(&dir, other).expect_err("limits mismatch");
    assert!(err.to_string().contains("limits"), "{err}");

    // A damaged newest snapshot falls back to the older one and replays.
    let newest = snaps.last().unwrap().clone();
    let good = fs::read(&newest).unwrap();
    let mut bad = good.clone();
    bad[40] ^= 0xff;
    fs::write(&newest, &bad).unwrap();
    let recovery = journal::recover::<DenseBook>(&dir, Limits::default()).expect("fallback");
    assert_eq!(recovery.report.bad_snapshots, 1);
    assert_eq!(recovery.report.last_seq, 4_000);
    assert_eq!(
        recovery.engine.book().resting_orders(),
        reference_state(&commands, 4_000)
    );
    fs::write(&newest, &good).unwrap();

    // A damaged record in a segment before the newest one is never skipped.
    let older = files(&dir, "seg-")[0].clone();
    let bytes = fs::read(&older).unwrap();
    assert!(bytes.len() > 64);
    {
        // Keep only the empty snapshot at 0 so the old segment must be replayed.
        for s in files(&dir, "snap-").iter().skip(1) {
            fs::remove_file(s).unwrap();
        }
        let mut bad = bytes.clone();
        bad[60] ^= 0xff;
        fs::write(&older, &bad).unwrap();
        let err =
            journal::recover::<DenseBook>(&dir, Limits::default()).expect_err("mid-journal damage");
        assert!(err.to_string().contains("damaged"), "{err}");
    }
}

#[test]
fn newest_segment_damage_is_only_cut_when_it_looks_like_a_torn_write() {
    let dir = temp_dir("newest");
    let commands = stream(3_000);
    run_journaled(&config(&dir, 1_000_000), &commands);
    // Only the start snapshot (0) and the final one (3000) exist; drop the
    // final one so the whole stream must be replayed from the segment.
    let snaps = files(&dir, "snap-");
    fs::remove_file(snaps.last().unwrap()).unwrap();
    let segment = files(&dir, "seg-").last().unwrap().clone();
    let good = fs::read(&segment).unwrap();

    // A flipped byte early in the newest segment, with thousands of good
    // records after it, is damage, not an interrupted write: refused, and
    // the file is left untouched.
    let mut bad = good.clone();
    bad[32 + 300] ^= 0xff;
    fs::write(&segment, &bad).unwrap();
    let err = journal::recover::<DenseBook>(&dir, Limits::default()).expect_err("refused");
    assert!(
        err.to_string().contains("not an interrupted write"),
        "{err}"
    );
    assert_eq!(
        fs::read(&segment).unwrap(),
        bad,
        "a refused recovery repaired"
    );

    // A zero-filled tail (a file extended but never written, as power loss
    // can leave it) is an interrupted write: cut off.
    let mut zeros = good.clone();
    zeros.extend(std::iter::repeat_n(0u8, 4096));
    fs::write(&segment, &zeros).unwrap();
    let r = journal::recover::<DenseBook>(&dir, Limits::default()).expect("zero tail");
    assert_eq!(r.report.last_seq, 3_000);
    assert_eq!(r.report.truncated_bytes, 4096);
    assert_eq!(fs::read(&segment).unwrap(), good);
}

#[test]
fn damaged_snapshots_are_removed_once_the_replay_passed_them() {
    let dir = temp_dir("badsnap");
    let commands = stream(2_000);
    run_journaled(&config(&dir, 1_000_000), &commands);
    let snaps = files(&dir, "snap-");
    let newest = snaps.last().unwrap().clone();
    let mut bytes = fs::read(&newest).unwrap();
    let mid = bytes.len() / 2;
    bytes[mid] ^= 1;
    fs::write(&newest, &bytes).unwrap();
    let r = journal::recover::<DenseBook>(&dir, Limits::default()).expect("fallback");
    assert_eq!(r.report.bad_snapshots, 1);
    assert_eq!(r.report.last_seq, 2_000);
    assert!(!newest.exists(), "damaged snapshot left behind");
}

#[test]
fn missing_journal_or_empty_directory_starts_fresh() {
    let dir = temp_dir("fresh");
    let r = journal::recover::<DenseBook>(&dir.join("absent"), Limits::default()).unwrap();
    assert_eq!(r.report, RecoveryReport::default());
    let r = journal::recover::<DenseBook>(&dir, Limits::default()).unwrap();
    assert_eq!(r.report.last_seq, 0);
    assert!(r.engine.book().is_empty());
}

#[test]
fn journal_tap_does_not_change_engine_output() {
    let commands = stream(3_000);
    let dir = temp_dir("tap");
    let (_, journaled) = run_journaled(&config(&dir, 500), &commands);

    let engine = engine::Engine::new(DenseBook::new());
    let (mut tx, mut rx, thread) =
        spawn_engine(EngineConfig::default(), engine, NoTap).expect("spawn");
    let mut plain = Vec::new();
    for &cmd in &commands {
        let mut cmd = cmd;
        while let Err(SendError::Full(back)) = tx.try_send(cmd) {
            cmd = back;
            rx.recv_batch(1024, |e| plain.push(e));
        }
    }
    tx.shutdown();
    rx.drain_until_stopped(|e| plain.push(e));
    thread.join().unwrap();
    assert_eq!(journaled, plain);
}

/// Child half of `process_crash_recovers_the_exact_state`; does nothing in a
/// normal test run.
#[test]
fn crash_child() {
    let Ok(dir) = std::env::var(CRASH_DIR_ENV) else {
        return;
    };
    let crash_at: usize = std::env::var(CRASH_AT_ENV).unwrap().parse().unwrap();
    let commands = stream(crash_at + 2_000);
    let (recovery, tap, writer) =
        journal::open::<DenseBook>(&config(Path::new(&dir), 1_500), Limits::default())
            .expect("open journal");
    let status = writer.status();
    let (mut tx, mut rx, _thread) =
        spawn_engine(EngineConfig::default(), recovery.engine, tap).expect("spawn");
    let mut last = 0;
    for &cmd in &commands[..crash_at] {
        let mut cmd = cmd;
        while let Err(SendError::Full(back)) = tx.try_send(cmd) {
            cmd = back;
            rx.recv_batch(1024, |e| last = e.seq);
        }
    }
    // Wait until the engine has applied every command and the journal has
    // handed them to the OS, then queue more and die mid-stream.
    let deadline = Instant::now() + Duration::from_secs(30);
    while last < crash_at as u64 || status.written_seq() < crash_at as u64 {
        rx.recv_batch(1024, |e| last = e.seq);
        assert!(Instant::now() < deadline, "child stalled");
        std::thread::yield_now();
    }
    for &cmd in &commands[crash_at..] {
        if tx.try_send(cmd).is_err() {
            break;
        }
    }
    // No shutdown, no destructors, no final snapshot.
    std::process::exit(17);
}

#[test]
fn process_crash_recovers_the_exact_state() {
    let dir = temp_dir("crash");
    let crash_at = 4_321;
    let status = Process::new(std::env::current_exe().expect("test binary"))
        .args(["crash_child", "--exact", "--test-threads=1", "--nocapture"])
        .env(CRASH_DIR_ENV, &dir.0)
        .env(CRASH_AT_ENV, crash_at.to_string())
        .status()
        .expect("run child");
    assert_eq!(status.code(), Some(17), "child did not crash as planned");
    let commands = stream(crash_at + 2_000);
    let recovery = journal::recover::<DenseBook>(&dir, Limits::default()).expect("recover");
    let r = recovery.report.clone();
    assert!(
        r.last_seq >= crash_at as u64,
        "lost written commands: {r:?}"
    );
    assert_eq!(
        recovery.engine.book().resting_orders(),
        reference_state(&commands, r.last_seq as usize)
    );

    // Continue from the recovered state: the whole run must equal one
    // uninterrupted run, events and final book alike.
    let done = r.last_seq as usize;
    let more = stream(crash_at + 6_000);
    let (report, after) = run_journaled(&config(&dir, 1_500), &more[done..]);
    assert_eq!(report.last_seq, r.last_seq);
    let mut expected_tail = OutputHasher::new();
    {
        let mut book = BaselineBook::new();
        let mut out = Vec::new();
        for (i, &cmd) in more.iter().enumerate() {
            out.clear();
            book.process(cmd, &mut out);
            if i >= done {
                for &event in &out {
                    expected_tail.push(&SeqEvent {
                        seq: i as u64 + 1,
                        event,
                    });
                }
            }
        }
    }
    assert_eq!(hash(&after), expected_tail.finish());
    let final_state = journal::recover::<BaselineBook>(&dir, Limits::default()).expect("recover");
    assert_eq!(final_state.report.last_seq, more.len() as u64);
    assert_eq!(
        final_state.engine.book().resting_orders(),
        reference_state(&more, more.len())
    );
}

/// Byte offset of every record in a segment, plus the file length.
fn record_bounds(segment: &[u8]) -> Vec<usize> {
    let mut bounds = vec![32];
    let mut pos = 32;
    while pos < segment.len() {
        let len = u32::from_le_bytes(segment[pos..pos + 4].try_into().unwrap()) as usize;
        pos += 4 + 8 + len + 8;
        bounds.push(pos);
    }
    assert_eq!(pos, segment.len(), "segment does not end on a record");
    bounds
}

#[test]
fn a_bad_complete_record_with_a_good_one_after_it_is_refused() {
    let dir = temp_dir("badrecord");
    let commands = stream(2_000);
    run_journaled(&config(&dir, 1_000_000), &commands);
    fs::remove_file(files(&dir, "snap-").last().unwrap()).unwrap();
    let segment = files(&dir, "seg-").last().unwrap().clone();
    let full = fs::read(&segment).unwrap();
    let bounds = record_bounds(&full);
    // Two adjacent records shorter together than the longest record (a
    // cancel and a limit order), so the bytes from the bad one to the end of
    // the file look short enough to be a torn write.
    let k = (0..bounds.len() - 2)
        .find(|&k| bounds[k + 2] - bounds[k] < 84)
        .expect("a short pair of records");
    let mut bad = full[..bounds[k + 2]].to_vec();
    bad[bounds[k] + 12] ^= 0x40;
    fs::write(&segment, &bad).unwrap();
    let err = journal::recover::<DenseBook>(&dir, Limits::default())
        .expect_err("a good record after a bad one is not a torn write");
    assert!(
        err.to_string().contains("not an interrupted write"),
        "{err}"
    );
    assert_eq!(
        fs::read(&segment).unwrap(),
        bad,
        "a refused recovery repaired"
    );

    // The same damage in the final record, with nothing after it, is the
    // trace of an interrupted write and is cut off.
    let mut torn = full[..bounds[k + 2]].to_vec();
    torn[bounds[k + 1] + 12] ^= 0x40;
    fs::write(&segment, &torn).unwrap();
    let r = journal::recover::<DenseBook>(&dir, Limits::default()).expect("torn final record");
    assert_eq!(
        r.report.truncated_bytes,
        (bounds[k + 2] - bounds[k + 1]) as u64
    );
}

#[test]
fn a_journal_directory_has_one_owner_at_a_time() {
    let dir = temp_dir("lock");
    let cfg = config(&dir, 1_000_000);
    let (_recovery, tap, writer) =
        journal::open::<DenseBook>(&cfg, Limits::default()).expect("first open");
    let err = journal::open::<DenseBook>(&cfg, Limits::default()).expect_err("second open");
    assert_eq!(err.kind(), std::io::ErrorKind::ResourceBusy, "{err}");
    let err = journal::recover::<DenseBook>(&dir, Limits::default()).expect_err("recover");
    assert_eq!(err.kind(), std::io::ErrorKind::ResourceBusy, "{err}");
    drop(tap);
    writer.join().expect("journal writer");
    // Released once the writer has finished.
    let (_recovery, tap, writer) =
        journal::open::<DenseBook>(&cfg, Limits::default()).expect("open after the writer");
    drop(tap);
    writer.join().expect("journal writer");
}

#[test]
fn retention_never_counts_a_damaged_snapshot() {
    let dir = temp_dir("retain");
    let commands = stream(300);
    let keep_all = JournalConfig {
        keep_snapshots: 10,
        ..config(&dir, 1_000_000)
    };
    // Three clean runs: snapshots 0, 100, 200, 300 and a segment after each.
    for part in commands.chunks(100) {
        run_journaled(&keep_all, part);
    }
    let snap = |seq: u64| dir.join(format!("snap-{seq:020}.tfs"));
    let damage = |path: &Path| {
        let mut bytes = fs::read(path).unwrap();
        bytes[60] ^= 1;
        fs::write(path, bytes).unwrap();
    };
    damage(&snap(200));
    // A restart that keeps two snapshots must keep two good ones (100 and
    // 300) and the segments the older one needs.
    run_journaled(&config(&dir, 1_000_000), &[]);
    damage(&snap(300));
    let r = journal::recover::<DenseBook>(&dir, Limits::default())
        .expect("recover from the older good snapshot");
    assert_eq!(r.report.snapshot_seq, 100);
    assert_eq!(r.report.last_seq, 300);
    assert_eq!(
        r.engine.book().resting_orders(),
        reference_state(&commands, 300)
    );
}

#[test]
fn every_start_reserves_order_ids_durably() {
    let dir = temp_dir("ids");
    let cfg = config(&dir, 1_000_000);
    let lost = cfg.max_lost_on_crash();
    // Each run journals nothing, as if it crashed before its first write;
    // each may still have handed out ids up to `lost` above the last floor.
    let mut floors = Vec::new();
    for _ in 0..3 {
        let (recovery, tap, writer) =
            journal::open::<DenseBook>(&cfg, Limits::default()).expect("open");
        floors.push(recovery.report.max_order_id);
        drop(tap);
        writer.join().expect("journal writer");
    }
    // A fresh directory reserves nothing; after that every start skips past
    // every id the previous run may have issued.
    assert_eq!(floors, [0, lost, 2 * lost]);

    // The reservation survives into the journal's own snapshots.
    let r = journal::recover::<DenseBook>(&dir, Limits::default()).expect("recover");
    assert_eq!(r.report.max_order_id, 2 * lost);
}

#[test]
fn recovery_only_removes_its_own_temp_files_and_only_when_it_succeeds() {
    let dir = temp_dir("tmp");
    run_journaled(&config(&dir, 1_000_000), &stream(100));
    let notes = dir.join("snap-notes.tmp");
    let unfinished = dir.join(format!("snap-{:020}.tfs.tmp", 100));
    fs::write(&notes, b"not a journal file").unwrap();
    fs::write(&unfinished, b"half a snapshot").unwrap();
    let other = Limits {
        max_qty: engine::Qty(5),
        ..Limits::default()
    };
    journal::recover::<DenseBook>(&dir, other).expect_err("limits mismatch");
    assert!(
        notes.exists() && unfinished.exists(),
        "a refused recovery repaired"
    );
    journal::recover::<DenseBook>(&dir, Limits::default()).expect("recover");
    assert!(notes.exists(), "deleted a file the journal does not own");
    assert!(!unfinished.exists(), "left an unfinished snapshot");
}

#[test]
fn a_failed_final_snapshot_shows_in_the_status() {
    let dir = temp_dir("finalerr");
    let (_recovery, mut tap, writer) =
        journal::open::<DenseBook>(&config(&dir, 1_000_000), Limits::default()).expect("open");
    let status = writer.status();
    tap.record(1, &stream(1)[0]);
    tap.batch_end();
    let deadline = Instant::now() + Duration::from_secs(10);
    while status.written_seq() < 1 {
        assert!(Instant::now() < deadline, "writer did not write");
        std::thread::sleep(Duration::from_millis(1));
    }
    // The final snapshot's temp file cannot be created.
    fs::create_dir(dir.join(format!("snap-{:020}.tfs.tmp", 1))).unwrap();
    drop(tap);
    writer.join().expect_err("final snapshot failed");
    assert!(status.failed());
    assert!(status.error().is_some());
}

/// A snapshot file with no orders, as the journal writes one.
fn empty_snapshot(seq: u64, limits: Limits, max_order_id: u64) -> Vec<u8> {
    let mut out = b"TFSNPv1\0".to_vec();
    out.extend_from_slice(&seq.to_le_bytes());
    out.extend_from_slice(&limits.max_qty.0.to_le_bytes());
    out.extend_from_slice(&limits.max_price.0.to_le_bytes());
    out.extend_from_slice(&max_order_id.to_le_bytes());
    out.extend_from_slice(&0u64.to_le_bytes());
    let mut check = engine::codec::Fnv1a::new();
    check.write(&out);
    out.extend_from_slice(&check.finish().to_le_bytes());
    out
}

fn snap_path(dir: &Path, seq: u64) -> PathBuf {
    dir.join(format!("snap-{seq:020}.tfs"))
}

fn flip(path: &Path, at: usize) {
    let mut bytes = fs::read(path).unwrap();
    bytes[at] ^= 1;
    fs::write(path, bytes).unwrap();
}

#[test]
fn a_corrupted_length_never_cuts_an_intact_record() {
    let dir = temp_dir("badlen");
    let commands = stream(3_000);
    run_journaled(&config(&dir, 1_000_000), &commands);
    fs::remove_file(files(&dir, "snap-").last().unwrap()).unwrap();
    let segment = files(&dir, "seg-").last().unwrap().clone();
    let full = fs::read(&segment).unwrap();
    let bounds = record_bounds(&full);
    // Two adjacent cancels (29 bytes each, payload length 9).
    let k = (0..bounds.len() - 2)
        .find(|&k| bounds[k + 1] - bounds[k] == 29 && bounds[k + 2] - bounds[k + 1] == 29)
        .expect("two adjacent cancels");
    let mut bad = full[..bounds[k + 2]].to_vec();
    // One bit turns the first length 9 into 41: the frame now seems to run
    // past the end of the file, but the second record is intact.
    assert_eq!(bad[bounds[k]], 9);
    bad[bounds[k]] ^= 0x20;
    for zeros in [0, 30] {
        let mut file = bad.clone();
        file.extend(std::iter::repeat_n(0u8, zeros));
        fs::write(&segment, &file).unwrap();
        let err = journal::recover::<DenseBook>(&dir, Limits::default())
            .expect_err("an intact record follows the damage");
        assert!(
            err.to_string().contains("not an interrupted write"),
            "{err}"
        );
        assert_eq!(
            fs::read(&segment).unwrap(),
            file,
            "a refused recovery repaired"
        );
    }
}

#[test]
fn unusable_older_snapshots_do_not_block_recovery() {
    let dir = temp_dir("oldsnap");
    let commands = stream(200);
    let keep_all = JournalConfig {
        keep_snapshots: 10,
        ..config(&dir, 1_000_000)
    };
    for part in commands.chunks(100) {
        run_journaled(&keep_all, part);
    }
    // Snapshot 0 written under other limits, and an unreadable "snapshot"
    // 50; neither is needed, snapshot 200 is good.
    let other = Limits {
        max_qty: engine::Qty(5),
        ..Limits::default()
    };
    fs::write(snap_path(&dir, 0), empty_snapshot(0, other, 0)).unwrap();
    fs::create_dir(snap_path(&dir, 50)).unwrap();
    let r = journal::recover::<DenseBook>(&dir, Limits::default()).expect("recover");
    assert_eq!((r.report.snapshot_seq, r.report.last_seq), (200, 200));
    assert_eq!(r.report.unusable_snapshots, 2);
    assert!(snap_path(&dir, 0).exists() && snap_path(&dir, 50).exists());
    // Retention never counts them as backups: with two kept, 100 stays.
    run_journaled(&config(&dir, 1_000_000), &[]);
    flip(&snap_path(&dir, 200), 60);
    let r = journal::recover::<DenseBook>(&dir, Limits::default()).expect("fallback");
    assert_eq!((r.report.snapshot_seq, r.report.last_seq), (100, 200));
}

#[test]
fn recovery_of_a_journal_it_cannot_write_changes_nothing() {
    let dir = temp_dir("readonly");
    run_journaled(&config(&dir, 1_000_000), &stream(500));
    fs::remove_file(files(&dir, "snap-").last().unwrap()).unwrap();
    let segment = files(&dir, "seg-").last().unwrap().clone();
    let mut torn = fs::read(&segment).unwrap();
    torn.truncate(torn.len() - 5);
    fs::write(&segment, &torn).unwrap();
    // A lock file the caller may not write (as in a read-only archive).
    let lock = dir.join(journal::LOCK_FILE);
    let mut perms = fs::metadata(&lock).unwrap().permissions();
    perms.set_readonly(true);
    fs::set_permissions(&lock, perms.clone()).unwrap();
    let r = journal::recover::<DenseBook>(&dir, Limits::default()).expect("read-only recovery");
    #[allow(clippy::permissions_set_readonly_false)]
    perms.set_readonly(false);
    fs::set_permissions(&lock, perms).unwrap();
    assert!(r.report.last_seq > 0 && r.report.last_seq < 500);
    assert!(r.report.truncated_bytes > 0);
    assert_eq!(
        fs::read(&segment).unwrap(),
        torn,
        "a read-only recovery wrote"
    );
}

#[test]
fn order_id_exhaustion_fails_the_start() {
    let dir = temp_dir("idmax");
    fs::write(
        snap_path(&dir, 0),
        empty_snapshot(0, Limits::default(), u64::MAX - 10),
    )
    .unwrap();
    let err = journal::open::<DenseBook>(&config(&dir, 1_000_000), Limits::default())
        .expect_err("no ids left to reserve");
    assert!(err.to_string().contains("order ids"), "{err}");
}

#[test]
fn the_reservation_survives_a_damaged_snapshot() {
    let dir = temp_dir("idsnap");
    let cfg = config(&dir, 1_000_000);
    let lost = cfg.max_lost_on_crash();
    let mut floors = Vec::new();
    for run in 0..3 {
        if run == 2 {
            // The only snapshot, holding the last reservation, is lost.
            flip(&snap_path(&dir, 0), 30);
        }
        let (recovery, tap, writer) =
            journal::open::<DenseBook>(&cfg, Limits::default()).expect("open");
        floors.push(recovery.report.max_order_id);
        drop(tap);
        writer.join().expect("journal writer");
    }
    assert_eq!(floors, [0, lost, 2 * lost]);
}

#[test]
fn the_reservation_covers_a_larger_ring_of_the_previous_run() {
    let dir = temp_dir("idring");
    let big = JournalConfig {
        ring_capacity: 1 << 16,
        ..config(&dir, 1_000_000)
    };
    let small = config(&dir, 1_000_000);
    let mut floors = Vec::new();
    for cfg in [&big, &big, &small] {
        let (recovery, tap, writer) =
            journal::open::<DenseBook>(cfg, Limits::default()).expect("open");
        floors.push(recovery.report.max_order_id);
        drop(tap);
        writer.join().expect("journal writer");
    }
    // The second run may have issued ids up to its own (larger) bound.
    let lost = big.max_lost_on_crash();
    assert_eq!(floors, [0, lost, 2 * lost]);
}

#[test]
fn retention_rechecks_the_snapshot_it_keeps_as_the_backup() {
    let dir = temp_dir("retainrun");
    let commands = stream(300);
    let keep_all = JournalConfig {
        keep_snapshots: 10,
        ..config(&dir, 1_000_000)
    };
    for part in commands[..200].chunks(100) {
        run_journaled(&keep_all, part);
    }
    // Snapshots 0, 100, 200. A run keeping two damages 200 while running,
    // then writes 300 at shutdown: it must keep 100 (and what 100 needs).
    let (recovery, tap, writer) =
        journal::open::<DenseBook>(&config(&dir, 1_000_000), Limits::default()).expect("open");
    flip(&snap_path(&dir, 200), 60);
    let (mut tx, mut rx, thread) =
        spawn_engine(EngineConfig::default(), recovery.engine, tap).expect("spawn");
    for &cmd in &commands[200..] {
        let mut cmd = cmd;
        while let Err(SendError::Full(back)) = tx.try_send(cmd) {
            cmd = back;
            rx.recv_batch(1024, |_| {});
        }
    }
    tx.shutdown();
    rx.drain_until_stopped(|_| {});
    thread.join().expect("engine thread");
    writer.join().expect("journal writer");
    flip(&snap_path(&dir, 300), 60);
    let r = journal::recover::<DenseBook>(&dir, Limits::default())
        .expect("recover from the older good snapshot");
    assert_eq!((r.report.snapshot_seq, r.report.last_seq), (100, 300));
    assert_eq!(
        r.engine.book().resting_orders(),
        reference_state(&commands, 300)
    );
}

#[test]
fn a_bad_complete_record_with_any_data_after_it_is_refused() {
    let dir = temp_dir("badshort");
    let commands = stream(3_000);
    run_journaled(&config(&dir, 1_000_000), &commands);
    fs::remove_file(files(&dir, "snap-").last().unwrap()).unwrap();
    let segment = files(&dir, "seg-").last().unwrap().clone();
    let full = fs::read(&segment).unwrap();
    let bounds = record_bounds(&full);
    let cancel = |k: usize| bounds[k + 1] - bounds[k] == 29;

    // A complete cancel failing its checksum, then the first 20 bytes of the
    // next record: shorter than one record, but data after a bad frame.
    // The second cancel, so an earlier one exists for the case below.
    let k = (0..bounds.len() - 2)
        .filter(|&k| cancel(k))
        .nth(1)
        .expect("two cancels");
    let mut file = full[..bounds[k + 1] + 20].to_vec();
    file[bounds[k] + 14] ^= 0x40;
    fs::write(&segment, &file).unwrap();
    let err = journal::recover::<DenseBook>(&dir, Limits::default())
        .expect_err("data after a bad complete record");
    assert!(
        err.to_string().contains("not an interrupted write"),
        "{err}"
    );
    assert_eq!(
        fs::read(&segment).unwrap(),
        file,
        "a refused recovery repaired"
    );

    // A cancel whose length now runs past the end of the file, over an
    // intact copy of an earlier record (a lower sequence number): evidence
    // of data, not a torn write.
    let j = (0..k).find(|&j| cancel(j)).expect("an earlier cancel");
    let mut file = full[..bounds[k + 1]].to_vec();
    file[bounds[k]] ^= 0x20;
    file.extend_from_slice(&full[bounds[j]..bounds[j + 1]]);
    fs::write(&segment, &file).unwrap();
    let err = journal::recover::<DenseBook>(&dir, Limits::default())
        .expect_err("an intact earlier record after the damage");
    assert!(
        err.to_string().contains("not an interrupted write"),
        "{err}"
    );
    assert_eq!(
        fs::read(&segment).unwrap(),
        file,
        "a refused recovery repaired"
    );
}

#[test]
fn open_never_reserves_an_id_the_allocator_cannot_use() {
    let dir = temp_dir("idlast");
    let cfg = config(&dir, 1_000_000);
    // The reservation would be u64::MAX - 1: the first id, u64::MAX, would
    // leave no next id for the allocator.
    let max = u64::MAX - 1 - cfg.max_lost_on_crash();
    fs::write(
        snap_path(&dir, 0),
        empty_snapshot(0, Limits::default(), max),
    )
    .unwrap();
    let err = journal::open::<DenseBook>(&cfg, Limits::default()).expect_err("no usable id left");
    assert!(err.to_string().contains("order ids"), "{err}");
}

#[test]
fn a_damaged_or_unreadable_reservation_file_falls_back_to_the_default_bound() {
    let dir = temp_dir("idsfile");
    let cfg = config(&dir, 1_000_000);
    let lost = cfg.max_lost_on_crash();
    let default_lost = JournalConfig::new(&*dir).max_lost_on_crash();
    assert!(default_lost > lost);
    let ids = dir.join(journal::IDS_FILE);
    let mut floors = Vec::new();
    for run in 0..3 {
        if run == 2 {
            // Over-long: damaged, whatever its first bytes say.
            let mut bytes = fs::read(&ids).unwrap();
            bytes.extend_from_slice(&[7; 100]);
            fs::write(&ids, bytes).unwrap();
        }
        let (recovery, tap, writer) =
            journal::open::<DenseBook>(&cfg, Limits::default()).expect("open");
        floors.push(recovery.report.max_order_id);
        assert_eq!(recovery.report.reservation_file_unusable, run == 2);
        drop(tap);
        writer.join().expect("journal writer");
    }
    // Without the previous run's bound, assume the default ring.
    assert_eq!(floors, [0, lost, lost + default_lost]);

    // An unreadable reservation file does not stop recovery.
    fs::remove_file(&ids).unwrap();
    fs::create_dir(&ids).unwrap();
    let r = journal::recover::<DenseBook>(&dir, Limits::default()).expect("recover");
    assert!(r.report.reservation_file_unusable);
    fs::remove_dir(&ids).unwrap();
}
