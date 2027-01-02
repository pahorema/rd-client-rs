# syntax=docker/dockerfile:1.7

# Base images are pinned by digest; Dependabot updates tags and digests together.

FROM oven/bun:1-alpine@sha256:da816670775f4c2b4e990b6b1847cf5540dcdc721a42033dd331ce7a88ba6a3b AS web
WORKDIR /src/web
COPY web/package.json web/bun.lock ./
RUN bun install --frozen-lockfile
COPY web/ ./
RUN bun run build

# Keep the Rust version in step with rust-toolchain.toml.
FROM rust:1.100.1-alpine3.24@sha256:8dff9d92dbf2ec89a5f1dca2cc9f1e8fff245268023e8697a1c219c5c175f31d AS server
# Use the image's toolchain (its RUST_VERSION) instead of installing the channel again.
ENV RUSTUP_TOOLCHAIN=${RUST_VERSION}
RUN apk add --no-cache build-base cmake perl linux-headers
WORKDIR /src
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY crates ./crates
COPY vendor ./vendor
COPY --from=web /src/web/build ./web/build
# The embedded web manifest can change independently of any Rust source.
# Always re-embed it on a layer miss, retaining compiled dependencies.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo clean --release -p rdc-server --locked \
    && cargo build --release --locked -p rdc-server \
    && install -D target/release/rd-client /out/rd-client

FROM scratch AS binary
COPY --from=server /out/rd-client /rd-client

FROM alpine:3.25@sha256:deacde40308b959536d03736c06b3d40e090189155a25fe244ec5c606cf9dc2e
RUN apk add --no-cache ca-certificates su-exec tzdata \
    && mkdir -p /data/db /data/downloads
COPY --from=server /out/rd-client /app/rd-client
COPY docker/entrypoint.sh /entrypoint.sh
ENV DATABASE_PATH=/data/db/rd-client.db \
    PORT=6500 \
    PUID=1000 \
    PGID=1000
EXPOSE 6500
HEALTHCHECK --interval=30s --timeout=10s --start-period=30s --retries=3 CMD ["/entrypoint.sh", "healthcheck"]
ENTRYPOINT ["/entrypoint.sh"]
