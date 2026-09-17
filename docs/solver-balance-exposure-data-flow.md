# Solver balance and exposure data flow

Read-only review of `/Users/louis/Clones/solver`, commit `e2f5bdeebe`, on 2026-09-17. No additional balance feed was connected for this review.

## Summary

We can consume solver balances through Kafka without changing solver code **if the CDC connector publishes the relevant tables**. The path supported by the code is:

**Chain/API → solver balance checker → PostgreSQL → CDC → Kafka.**

No direct balance-to-Kafka publisher was found. Production CDC configuration and topic coverage have not been verified.

Three distinct views must remain separate:

- **Inventory:** what solver wallets and exchange accounts hold.
- **Internal credits and liabilities:** amounts owed or reserved.
- **Trade exposure:** signed trade movements accumulated since a manual ledger reset.

## 1. Balance propagation

Solid arrows are implemented in solver. Dashed arrows are possible CDC subscriptions whose production configuration still needs verification.

```mermaid
flowchart TD
    RPC["Chain RPCs<br/>Main wallet + secondary wallets + solver hub"]
    CEX["Exchange APIs<br/>Coinbase / Prime / Kraken / OKX"]
    R["Redis workflow state<br/>Bridges in flight, pending requests,<br/>incoming rebalances, cached balances"]

    CHECK["Balance-check job<br/>Scheduled every 10 seconds"]
    CACHE["Redis<br/>Latest balance breakdowns"]
    DB[("PostgreSQL: balance_checks<br/>Per-chain snapshots<br/>Cross-chain summary: chain_id = 0")]

    RPC --> CHECK
    CEX --> CHECK
    R --> CHECK
    CHECK --> CACHE
    CHECK --> DB

    APP["Credits, reservations,<br/>fees and claims"]
    INTERNAL[("PostgreSQL<br/>balances + balance_events<br/>app_fee_claims")]
    APP --> INTERNAL
    INTERNAL -->|"Liabilities used in totals"| CHECK

    DB -.-> CDC["Debezium CDC"]
    INTERNAL -.-> CDC
    CDC -.-> K["Kafka"]
    K -.-> ENGINE["Our balance / exposure consumer"]
```

**`balance_checks` contains inventory snapshots. `balances` contains internal accounting credits and obligations.** Subscribing to `balances` alone does not tell us how much ETH or USDC the solver wallets hold.

The balance checker combines chain holdings with exchange balances and workflow adjustments, and computes several totals. These totals overlap: the summary row must not be added to its constituent chain rows. Equivalent-asset representations also require care to avoid double-counting.

Snapshot persistence is best effort: the balance-check helpers catch and log database write errors. Kafka CDC would only deliver snapshots that actually reached PostgreSQL.

Sources:

- [Balance-check job](/Users/louis/Clones/solver/packages/cross-chain-solver/src/jobs/rebalance/balance-check/index.ts:115)
- [Snapshot writes](/Users/louis/Clones/solver/packages/cross-chain-solver/src/models/balance-checks.ts:34)
- [Balance-check persistence helpers](/Users/louis/Clones/solver/packages/cross-chain-solver/src/jobs/rebalance/balance-check/utils.ts:691)
- [Internal balance ledger](/Users/louis/Clones/solver/packages/cross-chain-solver/src/models/balances.ts:291)

## 2. Trade and exposure propagation

```mermaid
flowchart TD
    T["User request / trade"]
    EXEC["Execution and transaction tracking"]
    ORD[("PostgreSQL<br/>processed_requests<br/>processed_request_entries")]

    T --> EXEC
    EXEC --> ORD

    T -->|"When accumulation route is selected"| Q["Redis / BullMQ<br/>Accounting hedge and rollback jobs"]
    Q --> ACC[("PostgreSQL<br/>accumulation_buckets<br/>accumulation_buckets_events")]

    FEES["Internal fees, gas accounting,<br/>manual adjustments"] --> ACC

    ACC --> SET["Settlement workflow<br/>Chain or OKX"]
    SET --> SETDB[("PostgreSQL<br/>accumulation_settlements")]
    SET -->|"Finalize amounts and record swap"| ACC

    EXEC --> HOLD["Actual wallet / exchange holdings"]
    SET --> HOLD
    REB["Bridges, rebalances,<br/>gas top-ups and treasury swaps"] --> HOLD
    REB --> REBDB[("PostgreSQL<br/>solver_rebalances<br/>solver_transactions")]
    HOLD --> BC["Next balance-check snapshot"]

    ORD -.-> CDC["CDC → Kafka"]
    ACC -.-> CDC
    SETDB -.-> CDC
    REBDB -.-> CDC
```

Solver's **accumulation book is not all trades combined**. It covers selected routes and also receives internal adjustments. Its hedge booking is an accounting action; external settlement is a separate step.

For our exposure definition—**all trades combined since a manual reset**—the trade ledger remains the primary input. Wallet balances and solver's accumulation book are separate views to compare against it. Adding them together would double-count assets.

Sources:

- [Accumulation routing](/Users/louis/Clones/solver/packages/cross-chain-solver/src/jobs/solve/accumulation.ts:100)
- [Hedge and rollback queue](/Users/louis/Clones/solver/packages/cross-chain-solver/src/jobs/hooks/accumulation/index.ts:466)
- [Atomic bucket and event updates](/Users/louis/Clones/solver/packages/cross-chain-solver/src/models/accumulation-buckets.ts:230)
- [Settlement finalization](/Users/louis/Clones/solver/packages/cross-chain-solver/src/models/accumulation-settlements.ts:657)

## 3. Inputs relevant to exposure

| Input | Where solver stores it | What it tells us |
|---|---|---|
| Trades and transaction references | `processed_requests`, `processed_request_entries` | Trade legs and lifecycle; distinguish successful fills, failures and refunds |
| Wallet and exchange inventory | `balance_checks`, Redis | What is held at a snapshot |
| Internal credits and liabilities | `balances`, `balance_events`, `app_fee_claims` | Amounts owed or reserved; explains differences from owned inventory |
| Accumulation accounting | `accumulation_buckets`, `accumulation_buckets_events` | Booked positions, reversals and adjustments |
| Outstanding settlements | `accumulation_settlements` | Risk being settled versus completed settlement |
| Treasury movements | `solver_rebalances`, `solver_transactions` | Bridges, swaps and gas top-ups that change holdings outside user trades |
| Pending requests and bridges | Redis; partly aggregated into `balance_checks` | Committed or in-transit funds; SQL snapshots do not capture every transition |
| Sponsor credit exposure | `fast_fill_balances` | Separate wallet-level credit exposure in USD |
| Currency metadata and prices | Currency tables; pricing caches in Redis | Normalize token units and chains; value positions in USD |

Pending request state is maintained in Redis hashes. Outgoing reservations are removed at broadcast to avoid double-counting a subsequent wallet debit. PostgreSQL CDC alone does not publish these Redis transitions.

Additional sources:

- [Pending request tracking](/Users/louis/Clones/solver/packages/cross-chain-solver/src/common/inflight-requests.ts:14)
- [Completed rebalance records](/Users/louis/Clones/solver/packages/cross-chain-solver/src/models/solver-rebalances.ts:56)
- [Sponsor credit balances](/Users/louis/Clones/solver/packages/cross-chain-solver/src/models/fast-fill-balances.ts:20)
- [Price inputs and fallbacks](/Users/louis/Clones/solver/packages/cross-chain-solver/src/jobs/rebalance/balance-check/usd-clamp-window.ts)

## 4. What Kafka coverage is established

The existing solver Kafka consumer subscribes to:

- `processed_requests`
- `processed_request_entries`
- `protocol_orders`
- `settlement_job_batches`

This confirms the consumer's expected CDC integration. It does **not** establish that balance or accumulation tables are published in production.

Our local Kafka implementation consumes metadata, requests, request entries, and internal balance/claim records. It does **not** currently consume `balance_checks` or the `accumulation_*` tables. Onchain balance observations still use direct RPC.

Source: [Solver Kafka subscriptions](/Users/louis/Clones/solver/packages/kafka-consumer/src/kafka/kafka-consumer.ts:76).

### New liquidity ledger scaffolding

The checkout also contains a newer `liquidity_*` schema with positions, journal entries and CDC preparation. Its ledger model explicitly describes missing producer/reconciliation work, and no production `recordOperation` callers were found in the inspected checkout. It should not yet be treated as a populated exposure source.

Sources:

- [Liquidity ledger scope](/Users/louis/Clones/solver/packages/cross-chain-solver/src/liquidity/models/ledger.ts:17)
- [Debezium signaling migration](/Users/louis/Clones/solver/packages/cross-chain-solver/src/migrations-liquidity/1785500000006_debezium-signal.sql:3)

## 5. Freshness and the three-block TTL

The requested behavior is to **exclude stale data from usable totals while preserving the trade ledger**.

The solver balance snapshot feed cannot enforce a TTL of three chain block times reliably by itself:

- Balance checks are scheduled every **10 seconds**, which already exceeds three block times on some fast chains.
- The checker can reuse cached balance readings.
- The SQL snapshot records a database timestamp, not the observed chain block height/hash or a reliable age for every underlying reading.
- Kafka arrival time indicates delivery freshness, not chain observation freshness.

A newly delivered Kafka message can therefore contain an older balance. Receiving that message must not automatically refresh a chain's usable-balance TTL.

Sources:

- [Balance-check schedule](/Users/louis/Clones/solver/packages/cross-chain-solver/src/jobs/rebalance/balance-check/index.ts:1000)
- [Cached-balance fallback](/Users/louis/Clones/solver/packages/cross-chain-solver/src/jobs/rebalance/balance-check/utils.ts:168)
- [Snapshot schema usage](/Users/louis/Clones/solver/packages/cross-chain-solver/src/models/balance-checks.ts:34)

## Recommendation

Use `balance_checks` over Kafka as a **solver inventory comparison**, subject to verifying CDC publication. Retain block-aware observations for freshness and keep the resettable trade exposure ledger separate.

Before connecting more feeds, verify the deployed connector's table coverage and agree which view each feed serves: trade exposure, physical inventory, liabilities, pending commitments, or reconciliation. No additional feed was connected during this review.
