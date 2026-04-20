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
# Override libduckdb version at build time if you bump the `duckdb` crate:
#   docker build --build-arg DUCKDB_VERSION=1.3.2 .

FROM --platform=$BUILDPLATFORM rust:1-slim-bookworm AS builder

RUN apt-get update \
  && apt-get install -y --no-install-recommends \
       build-essential pkg-config libssl-dev ca-certificates \
       wget unzip \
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

WORKDIR /app
COPY . .

# Strip the `bundled` feature from the workspace `duckdb` entry so
# libduckdb-sys' build.rs links against the prebuilt lib we just fetched
# instead of recompiling DuckDB's whole C++ tree. The workspace ships with
# `bundled` on by default to keep local `cargo build` zero-setup; this
# sed lives in the Dockerfile alone.
RUN sed -i 's/, features = \["bundled"\]//' Cargo.toml

# Build both binaries in one shot to share a target dir.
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
