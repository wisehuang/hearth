# Multi-stage build: cargo-chef caches the dependency layer, so code-only
# changes rebuild in seconds instead of recompiling every crate.
# Rust version must match rust-toolchain.toml.
FROM lukemathwalker/cargo-chef:latest-rust-1.100.1-slim-trixie AS chef
WORKDIR /app

FROM chef AS planner
COPY . .
RUN cargo chef prepare --recipe-path recipe.json

FROM chef AS builder
COPY --from=planner /app/recipe.json recipe.json
RUN cargo chef cook --release --recipe-path recipe.json
COPY . .
# No database at build time: sqlx macros read the committed .sqlx/ cache.
ENV SQLX_OFFLINE=true
RUN cargo build --release --bin hearth

FROM debian:trixie-slim AS runtime
# ca-certificates: TLS to api.line.me. Time zones are bundled into the
# binary (jiff tzdb-bundle-always), so no tzdata package is needed.
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 hearth
COPY --from=builder /app/target/release/hearth /usr/local/bin/hearth
USER hearth
# Railway injects PORT; migrations run on startup.
CMD ["hearth"]
