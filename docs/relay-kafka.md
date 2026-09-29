# Relay order ingestion and startup metadata

Select exactly one order source: `[relay.kafka]` for CDC, or
`[relay.postgres]` for local polling without Kafka access. Configuring both or
neither fails startup. Both feed the same order mapping and chain readers.

Kafka mode consumes only two existing Solver CDC topics under `topic_prefix`:

| Topic suffix | Use |
| --- | --- |
| `processed_requests` | Request state and transaction references |
| `processed_request_entries` | Independently arriving indexed transaction legs |

The existing Solver consumer also subscribes to `protocol_orders` and
`settlement_job_batches`; this tracker does not currently need those topics.
It does not create topics or require changes to the production connector.

## Token metadata: PostgreSQL once per startup

`currencies` and, when `load_swap_currencies = true`, `swap_currencies` are read
from the configured PostgreSQL database in one read-only, repeatable-read
transaction. Only configured chains are queried. The connection closes after
the read; metadata is not polled periodically. Restart the engine to refresh
metadata. A failed query, empty metadata or malformed row fails startup rather
than guessing decimals. Conflicting metadata keeps the affected asset unsupported.

```toml
[relay]
load_swap_currencies = true

[relay.metadata]
database_url = "$RELAY_METADATA_DATABASE_URL"
# Optional RDS IAM, with a CA bundle if necessary:
# aws_profile = "861784505873_ViewOnlyAccess"
# aws_region = "us-east-1"
# root_certificate = "/path/to/rds-global-bundle.pem"

[relay.kafka]
brokers = "$RELAY_KAFKA_BROKERS"
topic_prefix = "solver-mainnets.public"
group_id = "rengine-shadow"
startup_timeout = "120s"
```

Use `config/relay_example.toml` for the required chain/wallet configuration.
Database reads have connection and statement timeouts and a 25-second overall
limit. TLS verifies the server certificate when enabled; RDS IAM uses the
configured AWS profile. Keep production credentials outside the repository.

## PostgreSQL order mode: no Kafka or Kubernetes required

Replace the whole `[relay.kafka]` block with:

```toml
[relay.postgres]
poll_interval = "5s"       # accepted range: 1s..10s
initial_lookback = "10m"   # first startup only, maximum 7 days
page_size = 500            # accepted range: 1..5000
max_orders = 10000         # per-session limit, maximum 100000
```

The poller uses the connection and optional TLS/RDS IAM settings in
`[relay.metadata]`. It reads only existing `processed_requests` and
`processed_request_entries` tables. No new streams, tables, database writes,
balance feeds or fee feeds are needed. Currency metadata still loads once.

On a fresh DuckDB file, the database clock minus `initial_lookback` defines a
fixed creation-time boundary. Each poll reads orders created since that boundary
that touch a configured chain, plus their entries, in one read-only,
repeatable-read transaction. Pages use `(created_at, request_id)` keysets.
Rereading the window catches late commits, entry-only changes and updates to
already observed orders without trusting an advancing `updated_at` watermark.
Only changed orders are remapped. Order updates and the observation boundary
are persisted before a poll is marked healthy.

Restart reuses the saved boundary, including work committed while offline.
Changing `initial_lookback` does not reset it. Use a new DuckDB file to start a
new session or switch between Kafka and PostgreSQL; changing the database or
chain selection also requires a fresh file. Chain recovery and movement
deduplication use the same engine in both modes.

This mode observes current rows in a bounded session, not full database history.
Orders created before the boundary, deleted rows, and intermediate changes
between polls cannot be reconstructed. Full-window scans grow with the session;
the order-count cap and 25-second timeout fail closed instead of accepting a
partial snapshot. Runtime query errors retain the window and retry. Source
health expires after 15 seconds and gates usable exposure, independently of
chain freshness. Choose a small initial window for production observation.

For a local observer against production, configure a reachable Solver PostgreSQL
endpoint, SELECT credentials, chain RPCs and the actual solver wallets, with a
dedicated local DuckDB file. Production RDS is private: this removes the Kafka
and Kubernetes dependency, but still requires a working network path to RDS
(such as the existing VPN/tunnel) and RPC access. The fleet below is entirely
local and needs neither production access nor AWS credentials.

## CDC contract and recovery

The supported wire format is JSON Debezium `before`/`after`/`op` envelopes with
stable JSON object primary keys. Optional schema/payload wrappers are accepted.
JSONB may be a JSON string or object; timestamps may be RFC3339 or integer
microseconds. These order decoders do not require configuring a decimal encoding
for the removed balance/fee feeds. An unchanged TOAST field requires a previous
cached value; without one ingestion stops, rather than inventing missing data.

Each engine manually assigns all partitions and uses its own DuckDB store as
the offset authority. Raw rows, mapped order updates and next offsets commit
atomically, and consumption waits for the database write receipt. Broker group
commits are not used for recovery. Malformed records are not skipped.

A fresh store currently starts at offset zero; restart resumes persisted offsets.
Offsets outside retention fail closed. This is not a guarantee of full historic
coverage: the production solver connector is configured with `snapshot.mode:
no_data`, and old/unchanged rows may be absent. Verify retained order history and
TOAST coverage before a production run. Do not reset offsets to hide these gaps.
Cluster changes or removal of previously consumed topics require a separate
recovery store. In particular, stores from the older seven-topic configuration
must not be reused for this two-topic configuration.

Kafka progress is probed every five seconds and expires after fifteen seconds.
Chain balance freshness is checked independently. Zero broker lag does not prove
the upstream connector is healthy.

## Deliberately excluded

No ingestion of `balances`, `balance_events`, `app_fee_claims`, or custom
liquidity-operation commands. No internal-account monitoring,
internal-ledger HTTP route or expected-inventory dashboard. These are not sources
for the observed wallet/trade exposure in this configuration.

Optional `[relay.targets]` polls Solver inventory targets into memory only, using
the existing metadata PostgreSQL connection. It is independent of the order source
and requires no Kafka topics. See [target polling](relay-liquidity.md).

## Local validation

The fleet starts PostgreSQL for metadata and order fixtures, Anvil chains, and
optionally Redpanda for the two order topics. PostgreSQL fleet mode starts no
Kafka broker. The simulator writes the same order data in both modes.

Docker, Foundry's `anvil` on PATH and the repository's DuckDB build setup are
required. The two-chain replay uses 139 captured trades on local Anvil chains.

```sh
cargo test -p relay -p rengine-config --lib
cargo test -p relay --test metadata_postgres -- --ignored --nocapture
cargo test -p relay --test orders_postgres -- --ignored --nocapture
RELAY_FLEET_SOURCE=postgres RELAY_FLEET_CHAINS=4663,5042 \
  cargo test -p integration-tests --test relay_fleet_e2e relay_fleet_ -- --ignored --nocapture --test-threads=1
RELAY_FLEET_SOURCE=kafka RELAY_FLEET_CHAINS=4663,5042 \
  cargo test -p integration-tests --test relay_fleet_e2e -- --include-ignored --nocapture --test-threads=1
```

Interactive PostgreSQL fleet and dashboard (two terminals, from the repo root):

```sh
RELAY_FLEET_SOURCE=postgres RELAY_FLEET_CHAINS=4663,5042 RELAY_FLEET_CLICKHOUSE=0 \
  cargo run -p relay-fleet
```

```sh
cd ui/relay-exposure
bun install --frozen-lockfile
bun run dev --host 127.0.0.1
```

Open the URL printed by Vite. Step trades in the UI, inspect order-linked
executions, gas, holdings and observed trade exposure; reset the fleet to
replay again. This exercises the observer, not live hedge execution. Set
`RELAY_FLEET_SOURCE=kafka` to run the same dashboard via Kafka.
