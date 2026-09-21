# Relay order ingestion and startup metadata

Relay consumes only two existing Solver CDC topics under `topic_prefix`:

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
the read; there is no periodic database polling. Restart the engine to refresh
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
liquidity-operation commands. No internal-account monitoring, target polling,
internal-ledger HTTP route or expected-inventory dashboard. These are not sources
for the observed wallet/trade exposure in this configuration.

## Local validation

The fleet starts PostgreSQL for token metadata, Redpanda for the two order topics,
and Anvil chains. It does not simulate nonexistent currency/balance Kafka feeds.

```sh
cargo test -p relay -p rengine-config --lib
cargo test -p relay --test metadata_postgres -- --ignored --nocapture
cargo test -p integration-tests --test relay_fleet_e2e -- --ignored --nocapture
```
