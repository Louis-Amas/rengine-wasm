# Solver expected inventory: deferred

Chain-only transfer settlement is now available separately inside the engine;
see [chain settlement](chain-settlement.md) for its producer interface, durability
and reservation accounting. It does not enable a canonical Solver intent feed.

The current observer tracks actual wallet holdings, transaction movements and
request-linked trade exposure (`GET /relay/exposure`). It does not ingest canonical
liquidity commands, expose `/relay/liquidity`, or display an expected-inventory
panel. `liquidity_operations_topic` is rejected. No new Kafka stream is required.

Optional `[relay.targets]` polls existing Solver PostgreSQL inventory targets using
the `[relay.metadata]` connection. `GET /relay/targets` exposes the latest snapshot,
last poll result, and freshness. Target values and poll-health state live only in
memory: this path produces no DuckDB or ClickHouse records. Polling replaces the
whole snapshot, including removing deleted targets. Errors preserve the last
snapshot for inspection but mark it unhealthy immediately; expiry is also checked
on every read. A restart reloads targets from PostgreSQL.

```toml
[relay.targets]
poll_interval = "30s"
ttl = "90s"
```

Per-chain targets follow Solver's `getBalanceConfiguration`: explicit
`chains.metadata.balanceConfiguration[currencyId].targetBalance`, then
`chains.target_balance` for native currencies. The native fallback supports the
configured EVM/SVM chains. The explicit Ethereum USDG `totalInventory.targetBalance`
is read as a global target. Missing values remain missing; per-chain targets are
not summed into invented global hedge targets. As in Solver's balance-check code, accumulable currencies use canonical precision
from `canonical-decimals.ts`; other per-chain targets use the deployment's precision
from currency rows (including targets retained for assets no longer bridgeable). Ambiguous precision within one deployment
requires an explicit `canonical_decimals` override. API target amounts are exact integer strings normalized to 18 decimals.

Targets do not populate the liquidity ledger's operation journal, seed opening
inventory, or change observed trade exposure. A target without operation history
does not establish a current ledger position or an actionable hedge deviation.

Earlier accounting types and persisted journal formats remain for compatibility;
they are not an active source of observer operations. Any future expected-inventory
work must first verify the existing Solver liquidity CDC schema, writers and
live data, rather than assuming a custom command publisher exists.

See [the current source contract](relay-kafka.md).

Targets with missing or conflicting precision appear in `unresolved` with their
original `raw_amount`, source and reason. They do not acquire a guessed normalized
amount. The poll can be `fresh` while `complete` is false; valid targets remain
available. An unresolved target that is removed or repaired disappears on the next
successful poll. Neither resolved nor unresolved targets are persisted.
