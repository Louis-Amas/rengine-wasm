# syntax=docker/dockerfile:1.7-labs
# Multi-arch, multi-stage build for `trader` and `mock-exchange`.
#
# Linking strategy: instead of compiling DuckDB's ~400 MB C++ tree at -O3
# (which routinely OOMs docker build), we link against the official
# prebuilt `libduckdb.so` pulled from the DuckDB GitHub releases. That
# drops build memory ~10x and build time ~5x, and the final image ships
# only the single shared library.
#
# Cache mounts: the cargo target dir and registry are mounted as BuildKit
# caches so iterative builds reuse incremental state. Cache-mount contents
# are NOT preserved into the next stage, so release binaries are copied to
# `/out/` inside the builder before we hand off to the runtime stage.
#
# Final image: gcr.io/distroless/cc-debian12 (~20 MB base, glibc + libssl
# for reqwest's native-tls). No shell — compose selects binaries with
# absolute paths.
#
#   DOCKER_BUILDKIT=1 docker build -t rengine:latest .
#
# Override libduckdb / wasmtime versions at build time if you bump either
# (wasmtime must match the `wasmtime` crate in `wasm-runtime/Cargo.toml`):
#   docker build --build-arg DUCKDB_VERSION=1.3.2 --build-arg WASMTIME_VERSION=v39.0.1 .
#
# Default Rust matches rust-toolchain.toml. Optional trader features may
# require a newer toolchain; RUSTUP_TOOLCHAIN keeps the file from overriding it.

ARG RUST_VERSION=1.100.1
FROM --platform=$BUILDPLATFORM rust:${RUST_VERSION}-slim-bookworm AS builder

ARG RUST_VERSION
ARG TRADER_FEATURES=""
ARG CARGO_BUILD_JOBS=4
ENV RUSTUP_TOOLCHAIN=${RUST_VERSION} \
    CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS}

RUN apt-get update \
  && apt-get install -y --no-install-recommends \
       build-essential pkg-config libssl-dev ca-certificates \
       wget unzip xz-utils git \
  && rm -rf /var/lib/apt/lists/*

# Prebuilt libduckdb (glibc) fetched once per build. Version pinned to
# match `duckdb` in Cargo.toml — bumping the Rust crate means bumping
# this arg too, otherwise libduckdb-sys' sanity check will fail.
ARG DUCKDB_VERSION=1.3.2
ARG TARGETARCH
RUN set -eux; \
    case "${TARGETARCH:-amd64}" in \
      amd64) zip="libduckdb-linux-amd64.zip" ;; \
      arm64) zip="libduckdb-linux-arm64.zip" ;; \
      *) echo "unsupported arch ${TARGETARCH}" >&2; exit 1 ;; \
    esac; \
    wget -q "https://github.com/duckdb/duckdb/releases/download/v${DUCKDB_VERSION}/${zip}" -O /tmp/duckdb.zip; \
    mkdir -p /opt/duckdb; \
    unzip -q /tmp/duckdb.zip -d /opt/duckdb; \
    rm /tmp/duckdb.zip

ENV DUCKDB_LIB_DIR=/opt/duckdb \
    DUCKDB_INCLUDE_DIR=/opt/duckdb \
    LD_LIBRARY_PATH=/opt/duckdb

# Wasmtime CLI — used to AOT-compile the transformer .wasm files into
# .cwasm for this container's target triple. Pinned to match the
# `wasmtime` crate pulled in by `wasm-runtime`; if those drift, the
# format check at `Component::deserialize` time will reject the cwasm.
ARG WASMTIME_VERSION=v39.0.1
RUN set -eux; \
    arch=$(uname -m); \
    wget -q "https://github.com/bytecodealliance/wasmtime/releases/download/${WASMTIME_VERSION}/wasmtime-${WASMTIME_VERSION}-${arch}-linux.tar.xz" \
      -O /tmp/wasmtime.tar.xz; \
    tar xJf /tmp/wasmtime.tar.xz --strip-components=1 -C /usr/local/bin/ \
      "wasmtime-${WASMTIME_VERSION}-${arch}-linux/wasmtime"; \
    rm /tmp/wasmtime.tar.xz

WORKDIR /app

# Install the wasm target in a dedicated layer. RUSTUP_TOOLCHAIN selects
# the build-arg version even when rust-toolchain.toml pins an older channel.
COPY rust-toolchain.toml .
RUN --mount=type=cache,target=/usr/local/rustup,id=rustup-home,sharing=locked \
    rustup target add wasm32-wasip2

# ui/ is not consumed by the Rust build; excluding it keeps this COPY
# layer stable across frontend-only edits. Requires BuildKit 1.7+.
COPY --exclude=ui . .

# One big RUN so every step shares the same cache mounts.
#
#   /usr/local/rustup           — toolchains + wasm target. Must be
#                                 mounted on every RUN that invokes cargo
#                                 or rustup; otherwise rustup re-downloads
#                                 the pinned toolchain every build (~60 s).
#   /app/target                 — cargo incremental build output. Release
#                                 binaries copied to /out/ before the RUN
#                                 ends because cache mounts don't persist
#                                 into the next stage.
#   /usr/local/cargo/{registry,git} — crates.io + git dep caches.
RUN --mount=type=cache,target=/usr/local/rustup,id=rustup-home,sharing=locked \
    --mount=type=cache,target=/app/target,id=rengine-target,sharing=locked \
    --mount=type=cache,target=/usr/local/cargo/registry,id=cargo-registry \
    --mount=type=cache,target=/usr/local/cargo/git,id=cargo-git \
    set -eux; \
    cargo build --release --target wasm32-wasip2 \
      -p market_features -p market_features_ema -p momentum_regime \
      -p price_tape -p ta_classic \
      -p farb -p one_ask_one_bid_with_spread -p twap -p exposure_band; \
    case "${TARGETARCH:-amd64}" in \
      amd64) triple=x86_64-unknown-linux-gnu ;; \
      arm64) triple=aarch64-unknown-linux-gnu ;; \
    esac; \
    mkdir -p transformers-wasm strategies-wasm; \
    for name in market_features market_features_ema momentum_regime price_tape ta_classic; do \
      wasmtime compile --target "${triple}" \
        --output "transformers-wasm/${name}.cwasm" \
        "target/wasm32-wasip2/release/${name}.wasm"; \
    done; \
    for name in farb one_ask_one_bid_with_spread twap exposure_band; do \
      wasmtime compile --target "${triple}" \
        --output "strategies-wasm/${name}.cwasm" \
        "target/wasm32-wasip2/release/${name}.wasm"; \
    done; \
    cargo build --release -p trader -p mock-exchange-bin --features "${TRADER_FEATURES}"; \
    mkdir -p /out; \
    cp target/release/trader target/release/mock-exchange /out/

# -----------------------------------------------------------------------------
# Runtime: distroless/cc — glibc + libssl + ca-certs, no shell, no package manager.
# -----------------------------------------------------------------------------
FROM gcr.io/distroless/cc-debian12

COPY --from=builder /opt/duckdb/libduckdb.so /usr/lib/libduckdb.so
COPY --from=builder /out/trader /usr/local/bin/trader
COPY --from=builder /out/mock-exchange /usr/local/bin/mock-exchange

# Default to trader. `docker run rengine:latest /usr/local/bin/mock-exchange`
# or compose `command:` overrides picks the other binary.
CMD ["/usr/local/bin/trader"]
