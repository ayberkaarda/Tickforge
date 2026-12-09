# syntax=docker/dockerfile:1.7
# Builds the Rust workspace binaries. Select the image with --target gateway | bots.

FROM rust:1.99.1-bookworm AS builder
WORKDIR /src
COPY . .
# The target directory is a cache shared by every build. Cargo decides whether
# a workspace crate is fresh by file mtime, and COPY keeps the context's mtimes,
# so sources older than the cached build (an older checkout, an archive) would
# be skipped and a stale crate linked in. Touching the workspace sources makes
# cargo rebuild them; dependencies stay cached. This step only runs when the
# copied context changed.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    find crates -type f -exec touch {} + \
    && cargo build --release --locked -p gateway -p bots \
    && mkdir -p /out \
    && cp target/release/gateway target/release/bots /out/

FROM debian:bookworm-slim AS runtime
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 --no-create-home tickforge \
    && mkdir -p /var/lib/tickforge/journal \
    && chown -R tickforge /var/lib/tickforge
USER tickforge

FROM runtime AS gateway
COPY --from=builder /out/gateway /usr/local/bin/gateway
ENV TICKFORGE_PORT=8080
EXPOSE 8080
HEALTHCHECK --interval=5s --timeout=3s --start-period=5s --retries=10 \
    CMD curl -fsS "http://127.0.0.1:${TICKFORGE_PORT}/health" || exit 1
ENTRYPOINT ["/usr/local/bin/gateway"]

FROM runtime AS bots
COPY --from=builder /out/bots /usr/local/bin/bots
ENTRYPOINT ["/usr/local/bin/bots"]
