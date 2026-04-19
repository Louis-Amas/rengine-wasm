FROM rust:slim AS builder

RUN apt-get update \
  && apt-get install -y --no-install-recommends build-essential pkg-config libssl-dev ca-certificates \
  && rm -rf /var/lib/apt/lists/*

WORKDIR /app
COPY . .

# DuckDB is consumed through the `bundled` cargo feature — no system lib needed.
# Build both binaries in one shot to share a target dir.
RUN cargo build --release -p trader -p mock-exchange-bin

FROM debian:bookworm-slim

RUN apt-get update \
  && apt-get install -y --no-install-recommends libssl3 ca-certificates \
  && rm -rf /var/lib/apt/lists/*

COPY --from=builder /app/target/release/trader /usr/local/bin/trader
COPY --from=builder /app/target/release/mock-exchange /usr/local/bin/mock-exchange

# Compose services pick the binary with `command: ["trader"]` or
# `command: ["mock-exchange"]`.
ENTRYPOINT ["/bin/sh", "-c", "exec \"/usr/local/bin/$0\" \"$@\""]
CMD ["trader"]
