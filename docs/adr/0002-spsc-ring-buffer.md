# ADR 0002: SPSC ring buffer between gateway and engine

- Status: accepted
- Date: 2026-12-08

## Context

The engine runs on a single dedicated thread. Commands arrive from one producer and events leave to one consumer, so each direction is a single-producer single-consumer queue. The queue sits on the critical path: its cost adds directly to match latency, and it must not allocate, lock, or make the engine non-deterministic. Order of items must be preserved, and every command is sequenced exactly once.

## Decision

Implement our own bounded SPSC ring in `crates/ring`, with no dependencies.

- Storage is a boxed slice of `UnsafeCell<MaybeUninit<T>>` with a power-of-two capacity, so index wrapping is a mask. Head and tail are free-running wrapping `usize` counters.
- Head and tail live on separate cache lines, using our own `CachePadded` (`#[repr(align(128))]`, which covers adjacent-line prefetching) instead of pulling in `crossbeam-utils`. This prevents false sharing between producer and consumer.
- Memory ordering is minimal: the producer publishes with `Release` and the consumer observes with `Acquire` (and the reverse for freed slots). Each side reads its own index with `Relaxed`.
- Each side caches the other side's index and reloads it only when the ring looks full (producer) or empty (consumer). In steady state this avoids touching the contended line on most operations.
- `pop_batch(max, f)` drains up to `max` items and publishes the new head once per batch, with a drop guard so a panic in the callback does not lose or double-drop items. The engine loop pops up to 256 commands per batch.
- Dropping a handle sets a `producer_gone` or `consumer_gone` flag (`Release`), so the other side can stop cleanly. Unread items are dropped with the shared state.
- Idle policy: configurable with `EngineConfig::idle`. `IdleStrategy::BusySpin` spins with exponential backoff (up to 64 spins), then calls `yield_now`, and never sleeps: minimal wake-up latency, one core burnt. `IdleStrategy::SpinThenPark { spin_iters }` (the default, 1024 empty polls) does the same, then parks the thread; senders wake it (see the idle strategy note below).
- There are four `unsafe` blocks, each with a `SAFETY` comment, and the ring is covered by unit tests and a stress test (20M items in release, order and sum checked).

## Consequences

- No allocation, locks, or syscalls on the hot path, and the ring does exactly what the engine needs: `try_push`, `try_pop`, batch pop, and abandonment flags.
- We own and must maintain unsafe code; the tests and the small surface keep this manageable.
- An idle engine uses a full core by design.
- The engine thread must be the only consumer and the gateway the only producer; the type system enforces this by splitting the channel into one `Producer` and one `Consumer`.

## Alternatives

- `rtrb`: equivalent in design and a sound pick if we did not want to own the queue. We chose our own implementation because the ring is a core part of the project, it keeps the dependency count at zero, and we needed only a small API including batch pop and abandonment flags.
- `crossbeam` channel: general-purpose MPMC, so it pays for features we do not need (multiple producers, blocking, select) with more overhead and less predictable latency on the hot path.
- `std::sync::mpsc`: same objection, plus it allocates and is not designed for this latency target.

## Note: idle strategy (P5)

Measured through the gateway on a shared host, the never-sleeping engine thread was the source of the latency tail: when the scheduler takes its CPU away, every queued command waits for the time slice (p99.9 of 4 to 19 ms). Parking after a short spin lets the OS schedule the thread like any other and removes most of that tail, at the price of a wake-up after idle spells.

The wake-up must never be lost. The engine sets a `sleeping` flag, issues a `SeqCst` fence and re-checks the inbound ring and the sender-gone flag before it parks; a sender pushes (or drops its ring end), issues a `SeqCst` fence and then reads `sleeping`, unparking the engine if it is set. With both fences, at least one side sees the other's write, so either the engine finds the work or the sender wakes it; an unpark that arrives before the park is kept by the thread's park token. The `CommandSender` drops its ring producer before its waker, so dropping the sender also wakes a parked engine. The ring itself is unchanged. `tests/runtime_idle.rs` stresses the handshake (50k ping-pong round trips with the engine parking between them, plus wake-on-shutdown and wake-on-drop) with a deadline that only a lost wake-up can trip.

Busy-spin stays available for dedicated cores and is what the closed-loop throughput benchmark uses; `EventReceiver::queued` and `CommandSender::queued` expose outbound and inbound ring occupancy for metrics.
