# Expected inventory and production targets

This implements exposure/accounting semantics from Solver's
`origin/feat/liquidity-ledger` at `21e9e656fcb3a0a115e7adca301fea8ae2e6f850`.
It does not execute hedges. The original comparison remains in
[exposure-vs-solver-ledger.md](exposure-vs-solver-ledger.md).

The implementation is available locally; production accounting is **not activated**.
It needs an ordered canonical operation publisher/adapter. The selected Solver
branch uses jobs and database writes, and this change does not deploy a publisher
or invent expected operations from observed transfer CDC.

## Accounting flow

```mermaid
flowchart LR
    S[Solver expected operations and lifecycle events] --> A[Required producer or adapter]
    A --> K[Single-partition canonical Kafka topic]
    K --> V[Validate complete command batch]
    C[Request status CDC] --> V
    V --> B[Expected inventory book]
    V --> D[Atomic DuckDB journal and source offsets]
    D --> R[Ordered recovery]
    R --> B
    P[Production targets: read-only PostgreSQL] --> T[Exact conversion and expiry]
    T --> B
    B --> API[GET /relay/liquidity]
    API --> UI[Expected inventory dashboard panel]
```

All amounts are signed integer strings at 18 decimals, with the ledger's
78-digit accounting bound. No floating-point conversion is used. Positions
include pending operations immediately, before chain observation. An operation
records all legs atomically; an identical UUID/payload replay is a no-op and a
conflicting payload rejects the batch before source offsets advance. Metadata
and asset-decimal registration hints do not change operation identity.

| Lifecycle | Accounting result |
| --- | --- |
| Request expected input/output | Record positive input and negative output together. |
| Request success or fallback | Mark reconciled at expected amounts, matching the branch. |
| Request failure/refund | Append negating rollback entries; retain a permanent request tombstone. |
| Refund before expected write | Tombstone prevents the late write from contributing exposure. |
| Settlement/trade execution | Append output drift correction; keep the spent leg at expected. |
| Unexecuted settlement/trade release | Negate pending legs; void a write that has not arrived yet. |
| Funding, bridge, rebalance, gas, fee, manual adjustment | Consume explicit signed operation legs. |

```mermaid
stateDiagram-v2
    [*] --> Pending: record expected legs
    Pending --> Reconciled: request success or fallback
    Pending --> Corrected: trade settles with output drift
    Pending --> Reversed: refund or unexecuted trade release
    [*] --> Tombstoned: refund arrives first
    Tombstoned --> Tombstoned: late expected write
```

Global positions sum chain positions. Deviation is `position - target`.
Risk groups sum member deviations, with WETH grouped into ETH and WSOL into
SOL. A missing member target makes the group deviation unknown. Global targets
are not synthesized by summing chain targets.

The existing `/relay/exposure` measures observed balance movement and keeps its
existing reset boundary. `/relay/liquidity` is a separate expected-inventory
book; an observed-exposure reset does not erase its operations or funding.

## Production target source found

Read-only inspection of the production `solver-mainnets` database found the
following active inventory configuration sources. That database had no
`liquidity_*` tables; this does not establish whether a separate liquidity
database exists.

| Scope | Production field | Conversion |
| --- | --- | --- |
| Chain/currency | `chains.metadata.balanceConfiguration[currencyId].targetBalance` | Canonical currency decimals to fixed 18. |
| Native fallback | `chains.target_balance` when no explicit currency target exists | Canonical currency decimals to fixed 18. |
| Explicit global USDG | Ethereum chain 1: `metadata.balanceConfiguration.usdg.totalInventory.targetBalance` | USDG canonical 6 decimals to fixed 18. |
| Optional separate liquidity database | `liquidity_positions.target_amount` and `liquidity_chain_balances.target_amount` | Already fixed 18. |

USDG's aggregate setting is corroborated by Solver's
`jobs/rebalance/balance-check/same-chain-balance-check.ts`. It is read even when
Ethereum is not among the monitored chains because its scope is global.
No hardcoded Solver default is substituted for a missing configured target.
Other missing global targets remain unknown.

Canonical decimals match Solver's `common/currencies/canonical-decimals.ts`:
for example, USDC targets use 6 decimals even if a chain's USDC representation
has 18. Unknown assets use chain-zero currency metadata or an unambiguous
currency precision; ambiguous values reject the snapshot unless explicitly
configured. Explicit zero is a real target; null/absent is not zero.

Reads use a read-only repeatable-read transaction, connection/query timeouts,
and optional refreshed AWS RDS IAM authentication. Target failures or expiry
hide target deviations while retaining known positions. The production source
discovery succeeded; subsequent connections timed out, so the final reader has
not been verified end to end against production. Its SQL and conversions were
verified against disposable PostgreSQL with realistic schemas.

## Configuration

Add these optional fields to the existing Relay configuration:

```toml
[relay.kafka]
# Existing brokers, topic_prefix and group_id configuration also required.
liquidity_operations_topic = "solver-liquidity-operations"

[relay.targets]
database_url = "$RELAY_TARGETS_DATABASE_URL"
poll_interval = "30s"
ttl = "90s"
aws_profile = "861784505873_ViewOnlyAccess"
aws_region = "us-east-1"
# root_certificate = "/path/to/rds-global-bundle.pem"
liquidity_database = false

# Only needed where canonical precision cannot be resolved:
# [relay.targets.canonical_decimals]
# custom_currency = 18
```

The production database URL can identify host, database and user without
embedding a password when IAM is enabled. Use TLS (`sslmode=require`); the
client verifies the certificate, with an optional supplied root certificate.
Set `liquidity_database = true` only for the ledger schema; no automatic
fallback combines the two target models. Chain targets are restricted to
configured Relay chain IDs, while global targets retain global scope.

The standalone reader accepts a TOML file containing the contents of
`[relay.targets]` at the file root, followed by chain IDs:

```sh
cargo run -p relay --example read_targets -- /path/to/targets.toml 42161 8453 792703809
```

## Canonical feed contract

The configured topic must have exactly one partition (partition 0), an
uncompacted complete command history, and sufficient retention to recover
from the durable offsets. Bootstrap rejects missing retained history. The
publisher must include opening funding and all relevant lifecycle events;
wallet checkpoints and target balances do not seed expected holdings.

Each Kafka value is one JSON command. `record` and `rollback-request` follow
the Solver producer contract:

```json
{
  "action": "record",
  "params": {
    "operationId": "6c0e56f6-1899-555c-970b-e6c55829fdae",
    "operationKind": "request_hedge",
    "sourceId": "req-1",
    "legs": [
      {"role": "principal", "asset": "eth", "chainId": 1, "amount": "1000000000000000000"},
      {"role": "principal", "asset": "usdc", "chainId": 10, "amount": "-3000000000000000000000"}
    ]
  }
}
```

```json
{"action":"rollback-request","requestId":"req-1"}
```

IDs use Solver's UUID v5 namespace
`1b671a64-40d5-491e-99b0-da01ff1f3341` and colon-joined parts. This example is
`request_hedge:req-1:solve`. The book generates deterministic rollback,
trade-correction and trade-release IDs using the same conventions.

The adapter can also emit the local `settle` extension (`operationId`,
`amounts` in original leg order), `release` or `void` (`operationId`).
Request status CDC provides timestamped `request-status` commands when the
canonical topic is configured. These extensions are an adapter interface,
not claims that the branch already publishes such Kafka messages.

`correctionOf`, when supplied, references this book's local entry IDs. A
publisher replaying database ledger entries must translate database IDs or
use lifecycle commands that generate local correction links. Arbitrary
external SQL IDs are not a portable correction reference. Extra operation
metadata is retained in the raw Kafka cache but not projected into the typed
accounting book.

## Recovery and validation

Commands and offsets are persisted in one DuckDB batch before Kafka
acknowledgment. Recovery replays the ordered command journal and validates
sequence continuity. Conflicting journal rewrites are rejected. Invalid
accounting recovery prevents startup; an accounting error makes the API return
503. Persistent maps and materialized position totals avoid copying or
rescanning the entire operation history on each write.

`complete` reflects known feed health, target freshness and missing targets;
known successful/fallback requests missing canonical operations also make it
false. It cannot prove that an upstream publisher supplied every opening
balance or operation, so producer completeness remains part of the contract.

Tests cover exact UUIDs and large integer arithmetic, atomic duplicate/conflict
handling, both refund arrival orders, request reconciliation, output
corrections, trade releases, risk-group deviations, stale targets, Kafka
offset recovery, durable DuckDB replay, and read-only PostgreSQL target reads.
The dashboard displays incomplete coverage and unknown deviations explicitly.

Validation on this worktree: Relay, types and database library suites pass
(209 tests); the disposable PostgreSQL integration test and dashboard build
pass. Compiling all core test targets requires the prebuilt
`strategies-wasm/test_strategy_state.cwasm`, which is absent in this checkout.
That broader test-target check therefore cannot complete here.
