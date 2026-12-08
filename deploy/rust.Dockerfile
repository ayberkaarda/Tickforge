# syntax=docker/dockerfile:1.7
# Builds the Rust workspace binaries. Select the image with --target gateway | bots.

FROM rust:1.99.1-bookworm AS builder
WORKDIR /src
COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked -p gateway -p bots \
    && mkdir -p /out \
    && cp target/release/gateway target/release/bots /out/

FROM debian:bookworm-slim AS runtime
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 --no-create-home tickforge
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
