# Relay Kafka ingestion

Relay consumes Kafka CDC directly. There is no upstream database connection,
SQL polling, notification-plus-query path, or SQL fallback. The solver source
code is unchanged. Chain RPCs still supply execution evidence and pinned
balances. DuckDB remains the local recovery store; ClickHouse remains analytics.

## Connector contract

The existing solver consumer demonstrates Debezium envelopes on
`processed_requests` and `processed_request_entries`. It does **not** establish
that every required table is published in a deployed environment. Configure the
CDC connector/publication outside the solver and seed a complete snapshot before
switching Relay over. Relay requires these topics under `topic_prefix`:

| Table | Use |
|---|---|
| `currencies` | Asset identity and decimals |
| `swap_currencies` | Additional metadata, when `load_swap_currencies = true` |
| `processed_requests` | Orders and transaction references |
| `processed_request_entries` | Independently arriving indexed legs |
| `balance_events` | Internal ledger events |
| `balances` | Current internal balances |
| `app_fee_claims` | Claims and payout references |

Use Kafka Connect JSON keys and values, with or without the `schema`/`payload`
wrapper. Keys must be stable JSON objects containing the source primary key.
Supported envelopes have `op: r|c|u|d`, `before`, `after`; deletes of balances
also need `ts_ms`. Kafka tombstones are supported, including tombstones whose
preceding delete has been compacted away. A balance tombstone needs a Kafka
record timestamp. Configure:

```json
{
  "decimal.handling.mode": "string",
  "binary.handling.mode": "base64",
  "time.precision.mode": "adaptive_time_microseconds"
}
```

Amounts must be strings of integral base units. Floating-point and binary
Decimal encodings are rejected. Binary columns are base64, JSON/JSONB columns
can be JSON strings or objects, and timestamps are RFC3339 or microseconds since
epoch. Do not unwrap/delete-transform the Debezium envelope. TOAST placeholders
are merged from the preceding cached row; an unavailable field without a prior
snapshot stops bootstrap/ingestion. See the [Debezium PostgreSQL connector
reference](https://debezium.io/documentation/reference/stable/connectors/postgresql.html).

## Configuration

```toml
[relay]
load_swap_currencies = true
internal_accounts = ["0x95dd8db1c0c066eba8c37cd1c6b4c895500b20f2"]
balance_poll_interval = "1s"       # Solana RPC only
activity_poll_interval = "60s"     # Chain discovery and finality only
activity_page_size = 500

[relay.kafka]
brokers = "$RELAY_KAFKA_BROKERS"
topic_prefix = "solver-mainnets.public"
group_id = "rengine-relay"
startup_timeout = "120s"

# Optional; values beginning with $ resolve environment variables.
[relay.kafka.properties]
"security.protocol" = "SASL_SSL"
"sasl.mechanism" = "PLAIN"
"sasl.username" = "$RELAY_KAFKA_USERNAME"
"sasl.password" = "$RELAY_KAFKA_PASSWORD"
```

Keep the required chain configuration from `config/relay_example.toml`. The old
`database_url`, order/fee poll intervals, SQL page size, lookback and recovery
overlap settings are removed and rejected, preventing a silent old-config boot.
The client builds bundled librdkafka with CMake and TLS support. SASL PLAIN/SCRAM
properties are accepted; Kerberos/GSSAPI is not enabled by this build.

## Bootstrap, durability and operations

* On first boot, read every configured partition from offset zero through the
  startup high-water marks. Metadata is built from that projection before chain
  readers start. Empty metadata, missing topics and timeouts fail engine startup.
* On restart, restore cached source rows and each partition's **next** offset
  from DuckDB, then consume the backlog. New entries remap their parent order
  even when its timestamp did not change. There is no timestamp/ID polling gap.
* Raw row changes, mapped ledger actions and next offsets share an engine batch
  and DuckDB transaction. Consumption waits for the persistence worker's receipt.
  Failed writes retry in order. A crash before that transaction causes replay;
  a crash afterwards restores both data and progress. Unfetched legs and payouts
  are requeued from the recovered ledger.
* Each engine manually assigns **every** partition. Its local store is the
  offset authority, not Kafka group commits. Engines must have independent local
  stores. A group ID identifies the client; adding instances does not shard one
  ledger. Offset lag tooling based only on consumer-group commits is inappropriate.
* Offsets outside broker retention bounds fail closed. Cluster/topic-prefix changes or
  removed partitions require a separate recovery store. Partition additions need
  a restart so all partitions are assigned. Never reset a production store just
  to bypass a retention error: restore a complete snapshot/history first.
* The initial snapshot and retention policy define available history. Kafka
  cannot reconstruct trades that were never captured or were removed before a
  fresh reader started. Retain the source history needed for the exposure ledger
  and back up DuckDB. Do not rely on compacted current rows as an audit log.
* `relay:kafka:health` is `starting`, `catching_up`, `healthy` or `failed`. Broker
  progress is checked every five seconds. A health observation expires after
  fifteen seconds. Until healthy/caught up, usable balances and exposure are
  excluded and `complete` is false; the ledger remains intact. The independent
  three-chain-block TTL is still enforced. Raw cached rows are omitted from
  summary cursors and ClickHouse analytics.
* Transient transport failures retry while totals remain unavailable.
* Malformed records, unsupported encodings and unsafe topology/retention changes
  stop ingestion with a coverage gap and leave the offending offset uncommitted.
  Correct the cause and restart; there is no silent dead-letter/skip policy.
* Asset metadata is immutable within one engine run. A metadata change stops
  ingestion and requires restart to rebuild the registry before applying more
  records. This avoids using old decimals for new financial data.
* Source deletions preserve historical orders, ledger events and claims. A
  deleted current internal balance becomes zero; metadata deletions invalidate
  the registry. Neither deletes nor Kafka errors erase the trade exposure ledger.
* Broker connectivity and zero lag do not prove the PostgreSQL CDC connector is
  healthy. Monitor connector progress/replication lag separately. CDC tables are
  not an atomic cross-topic snapshot, and Kafka does not strengthen chain finality.

## Fleet and verification

The fleet boots a real Redpanda Kafka-compatible broker with **two partitions per
source topic** and publishes Debezium envelopes, including base64 addresses,
string amounts and JSONB strings. No PostgreSQL container is needed. Override
the pinned broker image with `RELAY_TEST_KAFKA_IMAGE` if necessary.

```sh
cargo test -p relay -p rengine-types -p rengine-config --lib
cargo test -p integration-tests --test relay_fleet_e2e relay_fleet_end_to_end -- --ignored --nocapture
cargo run -p relay-fleet
```

The integration test needs Docker, Anvil, and the project's DuckDB runtime.
Unit tests cover exact decoding, TOAST merging, malformed-message non-advancement,
tombstones, deletions, durable write receipts and replay. The existing full fleet
scenario exercises Kafka orders, fees, claims, chain evidence, manual ledger reset
and engine restart. `relay_kafka_bootstrap_restart_and_failure_boundaries`
additionally checks real-broker bootstrap, offline backlog, invalid offsets and
poison records. The live fleet UI uses the same engine ingestion path.
