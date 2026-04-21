# Multi-arch, multi-stage build for `trader` and `mock-exchange`.
#
# Linking strategy: instead of compiling DuckDB's ~400 MB C++ tree at -O3
# (which routinely OOMs docker build), we link against the official
# prebuilt `libduckdb.so` pulled from the DuckDB GitHub releases. That
# drops build memory ~10x and build time ~5x, and the final image ships
# only the single shared library.
#
# Final image: gcr.io/distroless/cc-debian12 (~20 MB base, glibc + libssl
# for reqwest's native-tls). No shell — compose selects binaries with
# absolute paths.
#
#   docker build -t rengine:latest .
#   docker run rengine:latest                                  # trader (default)
#   docker run rengine:latest /usr/local/bin/mock-exchange     # mock-exchange
#
# Override libduckdb / wasmtime versions at build time if you bump either
# (wasmtime must match the `wasmtime` crate in `wasm-runtime/Cargo.toml`):
#   docker build --build-arg DUCKDB_VERSION=1.3.2 --build-arg WASMTIME_VERSION=v39.0.1 .

FROM --platform=$BUILDPLATFORM rust:1-slim-bookworm AS builder

RUN apt-get update \
  && apt-get install -y --no-install-recommends \
       build-essential pkg-config libssl-dev ca-certificates \
       wget unzip xz-utils \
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
COPY . .

# `rustup target add` must run *after* COPY so it attaches the wasm target
# to the toolchain pinned by `rust-toolchain.toml` — running it earlier
# installs the target for the base image's default toolchain, which rustup
# then swaps out when it sees the pin, and the wasm build fails with
# "can't find crate for `std` … the wasm32-wasip2 target may not be installed".
RUN rustup target add wasm32-wasip2

# The workspace `duckdb` entry has no `bundled` feature, so libduckdb-sys'
# build.rs links against the prebuilt lib we fetched above (via
# DUCKDB_LIB_DIR / DUCKDB_INCLUDE_DIR) instead of recompiling DuckDB's
# whole C++ tree.
#
# The transformer .cwasm files checked into `transformers-wasm/` are
# host-compiled (usually aarch64-apple-darwin) and wasmtime refuses
# to deserialize them into a Linux runtime. Rebuild them here for the
# container's triple before `cargo build -p trader` picks them up via
# `include_bytes!` in bin/trader/src/main.rs.
RUN cargo build --release --target wasm32-wasip2 \
      -p market_features -p market_features_ema -p momentum_regime

RUN set -eux; \
    case "${TARGETARCH:-amd64}" in \
      amd64) triple=x86_64-unknown-linux-gnu ;; \
      arm64) triple=aarch64-unknown-linux-gnu ;; \
    esac; \
    for name in market_features market_features_ema momentum_regime; do \
      wasmtime compile --target "${triple}" \
        --output "transformers-wasm/${name}.cwasm" \
        "target/wasm32-wasip2/release/${name}.wasm"; \
    done

RUN cargo build --release -p trader -p mock-exchange-bin

# -----------------------------------------------------------------------------
# Runtime: distroless/cc — glibc + libssl + ca-certs, no shell, no package manager.
# -----------------------------------------------------------------------------
FROM gcr.io/distroless/cc-debian12

COPY --from=builder /opt/duckdb/libduckdb.so /usr/lib/libduckdb.so
COPY --from=builder /app/target/release/trader /usr/local/bin/trader
COPY --from=builder /app/target/release/mock-exchange /usr/local/bin/mock-exchange

# Default to trader. `docker run rengine:latest /usr/local/bin/mock-exchange`
# or compose `command:` overrides picks the other binary.
CMD ["/usr/local/bin/trader"]
