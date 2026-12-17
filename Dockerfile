# syntax=docker/dockerfile:1

FROM rust:1-slim-trixie AS builder

WORKDIR /src

# Build dependencies first for better layer caching.
COPY Cargo.toml Cargo.lock ./
COPY assets ./assets
COPY templates ./templates
RUN mkdir -p src \
    && echo "fn main() {}" > src/main.rs \
    && echo "" > src/lib.rs \
    && cargo build --release --locked \
    && rm -rf src

# Build the real binary.
COPY src ./src
RUN touch src/main.rs src/lib.rs && cargo build --release --locked

FROM debian:trixie-slim AS runtime

LABEL org.opencontainers.image.title="AnnasTorrentMirror" \
      org.opencontainers.image.description="Self-hosted archival torrent catalog, multi-tracker health monitor, and seeding list generator" \
      org.opencontainers.image.source="https://github.com/BlueBlock/annas-torrent-mirror" \
      org.opencontainers.image.licenses="MIT"

RUN apt-get update \
    && apt-get upgrade -y --no-install-recommends \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 --create-home app \
    && mkdir -p /data \
    && chown -R app:app /data

COPY --from=builder /src/target/release/annas-torrent-mirror /usr/local/bin/annas-torrent-mirror

USER app
WORKDIR /data

EXPOSE 8080
VOLUME ["/data"]

ENV ATM_HOST=0.0.0.0 \
    ATM_PORT=8080 \
    ATM_DIRECTORY=/data

HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
    CMD ["annas-torrent-mirror", "status", "--directory", "/data"]

ENTRYPOINT ["annas-torrent-mirror"]
CMD ["serve"]
