# Relay fleet end-to-end test — what exactly is tested

Tracing is deliberately disabled. The test asserts exact numeric agreement and an incomplete coverage status; it does not claim all wallet history is covered.

Diagrams of `crates/integration-tests/tests/relay_fleet_e2e`. Everything
below is what the test does and asserts, nothing more.

## 1. Fleet topology

```mermaid
flowchart LR
    subgraph A["chain A · anvil 31337 · 1s blocks"]
        MA[Multicall3<br/>0x5fbd…0aa3]
        RLA_A[RLA · 18 dec<br/>0xe7f1…0512]
        RLB_A[RLB · 6 dec<br/>0x9fe4…a6e0]
    end
    subgraph B["chain B · anvil 31338 · 1s blocks"]
        MB[Multicall3]
        RLA_B[RLA · 18 dec]
        RLB_B[RLB · 6 dec]
    end
    subgraph W["wallets (same keys on both chains)"]
        S["S = solver · account 0<br/>tracked, deployer, holds supply"]
        S2["S2 = solver 2 · account 2<br/>tracked"]
        U["U = user · account 1<br/>not tracked"]
        R["R = fee recipient · account 3<br/>not tracked"]
    end
    subgraph PG["Postgres (testcontainer)"]
        SNAP["one snapshot file:<br/>schema subset + 6 currencies rows<br/>(ETH, RLA, RLB × 2 chains)"]
        ROWS["written by the solver simulator:<br/>processed_requests · processed_request_entries<br/>balance_events · balances · app_fee_claims"]
    end
    subgraph E["real engine · [relay]"]
        RD["EvmReader A + B<br/>pinned multicall every block"]
        TRK["RelayTracker<br/>orders · ledger · activity · finality · 1s polls"]
        ST["State.relay"]
        DUCK[(DuckDB temp file)]
    end
    A & B --> RD --> ST
    PG --> TRK --> ST
    ST --> DUCK
```

Tracked holdings = 2 wallets × 3 assets × 2 chains = **12**.

## 2. The scripted scenario (amounts are exact test inputs)

```mermaid
sequenceDiagram
    autonumber
    participant U as U (user)
    participant S as S (solver)
    participant S2 as S2 (solver 2)
    participant R as R (recipient)
    participant DB as Relay Postgres

    Note over S: wait: 12 pinned openings == chain balances, all numeric balances match
    S->>U: A · 100 RLB  (fund user; no order → Unlinked)
    U->>S: A · 5 RLB    (deposit of req-1)
    S->>U: B · 4.9 RLB  (fill of req-1 AND req-3 → same hash, two orders)
    S--xU: B · RLB transfer that REVERTS (gas only → FailedAttempt of req-2)
    S->>U: A · 5 RLB    (refund of req-2, refundLeg)
    U->>S: A · 0.5 ETH  (native deposit of req-4)
    S->>S2: A · 1 RLA   (tracked → tracked: two movements, same position)
    S->>R: B · 1.5 RLB  (payout of claim 0xclaim-1)
    S->>DB: req-1 success · req-2 failure · req-3 success (shares fill hash) · req-4 success
    S->>DB: balance_events: set-pending −60 RLB@A, −40 RLB@B (requestId only in context_data)
    S->>DB: balance_events: pay-fees +1.5 RLB@B (request_id column)
    S->>DB: balance_events: unset-pending +60 @A, +40 @B
    S->>DB: balances RLB@B = 1001.5 · claim 0xclaim-1 pending → confirmed (tx = payout)
```

## 3. Expected evidence per transaction (all asserted)

| # | chain | tx | execution roles | movements asserted (wallet · asset · delta) |
|---|---|---|---|---|
| 1 | A | S→U 100 RLB | `Unlinked` | S·RLB −100.000000 · S·ETH −fee |
| 2 | A | U→S 5 RLB | `Deposit` (req-1) | S·RLB +5.000000 |
| 3 | B | S→U 4.9 RLB | `Fill`, order refs = {req-1, req-3} | S·RLB −4.900000 · S·ETH −fee |
| 4 | B | reverted RLB transfer | `FailedAttempt`, status `Failed` | S·ETH −fee **only** (no token movement) |
| 5 | A | S→U 5 RLB | `Refund` (req-2) | S·RLB −5.000000 · S·ETH −fee |
| 6 | A | U→S 0.5 ETH | `Deposit` (req-4) | S·ETH +0.5 |
| 7 | A | S→S2 1 RLA | `Unlinked` | S·RLA −1 **and** S2·RLA +1 (same position, different wallet) |
| 8 | B | S→R 1.5 RLB | `ClaimPayout` | S·RLB −1.500000 · S·ETH −fee |

`fee` = `gas_used × effective_gas_price` recomputed by the test from each
receipt. Exactly these 8 executions exist, no more.

## 4. Balance-sheet checks

```mermaid
flowchart TD
    O["opening (first pinned checkpoint)<br/>== eth_getBalance / balanceOf on chain"] --> E1
    M["Σ movements (not pre_baseline, not reorged)"] --> E1
    E1["expected = opening + Σ movements"] --> C{"== latest checkpoint?"}
    C -- "all 12 holdings" --> R1["Difference 0 · coverage remains incomplete"]
    C -- "and independently" --> R2["latest checkpoint == chain balance now"]

    X["anvil_setBalance(S, +1 ETH)<br/>invisible to every reader"] --> D["Discrepancy<br/>difference == 1.000000000000000000"]
    D --> X2["setBalance back"] --> R3["Numeric balances match again"]

    L1["reservation req-1: 2 debit rows → lifecycle Released"]
    L2["pay-fees credit == 1.500000"]
    L3["claim 0xclaim-1: Confirmed, payout_execution == tx 8"]
```

## 5. Restart and reorg

```mermaid
flowchart LR
    subgraph restart["7 · restart on the same DuckDB"]
        R0["stop engine → boot again"] --> R1["every execution keeps roles + order refs"]
        R0 --> R2["openings unchanged"]
        R0 --> R3["expected per holding unchanged · all numeric balances match"]
        R0 --> R4["set of counted movements identical"]
        R0 --> R5["new evidence allowed only as pre_baseline<br/>(token deployments found by the 256-block rewind)"]
        R5 --> R6["new S→U 1 RLB after restart:<br/>+1 execution, +2 movements, once"]
    end
    subgraph reorg["8 · reorg on chain B"]
        Q0["anvil_snapshot"] --> Q1["S→U 0.7 RLB (req-5) observed"]
        Q1 --> Q2["anvil_revert + mine 4 blocks"]
        Q2 --> Q3["execution → Reorged · ReorgDetected gap"]
        Q3 --> Q4["RLB@B Numeric balances match again<br/>latest == chain balance"]
    end
```

## 6. Not covered by this test

Solana leg (no local validator in the fleet), `trace_internal_transfers`
on (anvil supports it; not exercised yet), ClickHouse (covered separately by
`crates/db/tests/relay_event_clickhouse.rs`), the real Solver process.
