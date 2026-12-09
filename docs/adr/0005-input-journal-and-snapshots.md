# ADR 0005: Input journal and book snapshots

- Status: accepted
- Date: 2026-12-09

## Context

M1 asks for durability: an append-only journal, periodic book snapshots, and a restart after a crash that lands in exactly the same state. Until now the book lived only in the engine thread's memory, so a restart lost every resting order and started the engine sequence and the gateway's order ids at 1 again.

The engine is deterministic (P2): the same commands in the same order always produce the same events, on either book implementation, and the M6 property tests check this against a reference engine. So the engine's input is a complete description of its state. Its output is larger (a command produces one or more events) and is derived.

The engine thread is the latency-critical path. Whatever durability costs must not be paid there.

## Decision

Journal the **input**, not the output, and keep all I/O off the engine thread.

- **Command tap.** `spawn_engine(config, engine, tap)` runs an existing engine with a `CommandTap`. The engine thread calls `tap.record(seq, &cmd)` just before it applies each command and `tap.batch_end()` after each batch. The default tap does nothing (`NoTap`, inlined away). The journal's tap pushes `(seq, command)` onto an SPSC ring (the `tickforge-ring` implementation the engine's own channels use) and wakes the writer only if it is parked. If the ring is full the engine waits: a command is never applied without being journaled.
- **Writer thread.** It drains the ring, appends a record per command to the open segment (`len`, `seq`, the stable `codec` encoding, an FNV-1a check), and writes after every drained batch. It fsyncs at most every `fsync_interval` (5 ms by default; group commit), and it applies the same commands to a **shadow book** of its own.
- **Snapshots.** Every `snapshot_every` commands (250 000 by default) the writer syncs, writes the shadow book's resting orders, in priority order, to a snapshot file (temp file, fsync, rename), and starts a new segment. `Book::resting_orders` / `Book::from_resting` define a snapshot independently of the book implementation: entering the orders level by level, front to back, recreates their time priority, and the M1 tests check that every implementation rebuilds every other's snapshot and then behaves identically. Two snapshots are kept; segments older than the oldest kept snapshot are deleted.
- **Recovery** (`journal::recover`) loads the newest snapshot whose check holds (an older one if it is damaged), then replays every journaled command after it through the normal engine. A torn record at the very end of the newest segment is the expected trace of a crash mid-write and is cut off. Any other damage, a gap in the sequence, a damaged snapshot the journal cannot reach past, or a journal written with different `Limits` stops recovery with an error: replaying "most" of a history would produce a different book without saying so.
- **Every start** writes a snapshot of the recovered state and opens a fresh segment, so nothing is ever appended after a torn record.
- **Gateway.** With `TICKFORGE_JOURNAL_DIR` set (Compose sets it, on a named volume) the gateway recovers before it serves. Sessions, accounts and order ownership live in the gateway and are not journaled, so recovered resting orders have no owner to report fills to, and their account ids could collide with accounts created after the restart. They are cancelled before the engine starts, through the journal, exactly as cancel-on-disconnect would cancel them. The engine sequence continues after the recovered one, and order ids continue above the highest id ever journaled (`max_order_id`, kept in every snapshot), so ids are never reused.

## Consequences

- The engine thread pays one ring push per command and a fence plus a load per batch. Encoding, writes, fsync and snapshots never pause matching.
- Durability is asynchronous: the engine publishes its events (and the gateway its execution reports) before the command is synced. A crash of the process loses nothing that reached the writer, which writes every batch to the OS as soon as it drains it. Power loss or an OS crash can lose up to about `fsync_interval` of acknowledged commands. A venue that must not acknowledge before durability would hold the reports until `JournalStatus::durable_seq` passes their sequence number; the status is there for that, but the gateway does not wait on it.
- The writer applies every command twice (once in the engine, once in the shadow book), on another core. That is the price of snapshots that never stop the engine.
- Recovery time is bounded by `snapshot_every` commands of replay plus loading one snapshot.
- The journal format is versioned by its magic bytes (`TFJRNv1`, `TFSNPv1`); a change to the command encoding needs a new version.
- A restart cancels every resting order. The book is recovered exactly, which the tests prove, but the demo terminal shows an empty book until the bots quote again.

## Alternatives

- **Journal the output events.** Larger, and replaying events needs a second code path that rebuilds a book from deltas. The input journal reuses the matching code itself.
- **Snapshot from the engine thread** (copy the book between batches). Simpler, but it pauses matching for as long as the copy takes, and the pause grows with the book.
- **fsync before publishing** (synchronous durability). A sync costs from tens of microseconds to milliseconds, against a matching latency of a few microseconds. Group commit with a status counter lets a caller choose to wait.
- **Keep recovered orders resting with no owner.** That would show the same book after a restart, but nobody could cancel those orders or receive their fills, and STP could confuse them with new accounts that reuse their ids.
- **An embedded database** (SQLite, RocksDB). A heavy dependency for an append-only log with one reader at start-up, and the write path would no longer be ours to measure.
