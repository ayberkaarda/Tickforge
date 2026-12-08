# Status

- Current phase: P3 gateway and market data, implemented, PR not opened yet
- Open PR: none
- Last CI: none for P3 yet (local fmt, clippy `-D warnings`, `cargo test --workspace`, release determinism hash unchanged, compose smoke green)
- Done in P3: `gateway` crate is now a library + binary. Bridge thread owns the engine's `CommandSender`/`EventReceiver` behind one bounded queue (back-pressure as `overloaded` rejects), assigns order ids, tracks ownership and routes execution reports; L2 mirror with a contiguous feed sequence, snapshot + delta feed with gap recovery, per-subscription conflation; REST (`/orders`, `/orders/{id}`, `/book`, `/stats`) and WebSocket (`/ws` JSON, `/ws/bin` postcard) endpoints; HDR latency histogram; rate limits, message size limits and connection/subscription caps; REST sessions with bearer tokens, cancel-on-disconnect, per-IP rate and connection limits, per-owner order cap, write timeouts and ping/pong idle timeout, rate-limited depth-capped snapshots; graceful shutdown drains the bridge before closing sockets with 1001; bind address via `TICKFORGE_BIND` (default 127.0.0.1). Hardening covered by attack tests. Protocol in `docs/PROTOCOL.md`
- Next step: P4, bots and web terminal
