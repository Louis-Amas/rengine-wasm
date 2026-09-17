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

## 3b. Second test: ten minutes of real Relay trades on the real chains

`relay_fleet_replay_real_trades` is a separate test in the same binary. It
boots **one anvil per chain in the capture, with the real chain id**, installs
the solver-side tokens **at their real addresses** (mock ERC-20 code, solver
balance written to storage before the engine boots), inserts the **real
`currencies` rows**, and uses a fresh Postgres and engine. Nothing from the
scripted scenario touches it: every execution, movement, exposure and fee
figure it reports comes from the replay alone.

`fixtures/relay_trades_last_10m.jsonl` (v2, `scripts/relay_capture_trades.sh`,
read-only against the Solver's production database) holds every
`processed_requests` row updated in a ten-minute window whose two chains are
EVM: 37 chains, 80 currencies, 1158 trades. Per trade: the four legs of the
quote (`user_in`, `solver_recv`, `solver_pay`, `user_out`, each with currency
id, address, decimals and exact base-unit amount), the realized solver-side
balance change of every tx (`fill_data.*Txs[].stateChanges`), the gas each
tx burnt, `relayerFee`, `feesV2.actual` (gas / fixed / price / app / gateway /
platform in the fee currency) and the request's `accumulation_buckets_events`
(`hedge`, `internal_hedge`). No hashes, calldata or user addresses.

```mermaid
flowchart LR
    subgraph real["one real trade"]
        RT["user_in → solver_recv (origin)<br/>solver_pay → user_out (destination)<br/>status · types · fees · hedges · realized"]
    end
    subgraph fleet["fleet of real chains"]
        A["anvil chain_id = origin<br/>tokens at real addresses"]
        B["anvil chain_id = destination<br/>tokens at real addresses"]
    end
    subgraph perform["what the solver simulator performs"]
        D["inTx → U→S transfer of solver_recv<br/>amount = hedge leg, else realized, else quote"]
        F["outTx → S→U transfer of solver_pay<br/>same precedence"]
        R["failure|fallback last outTx or refundLeg<br/>→ S→U refund of solver_recv on the origin"]
        X["tx status failure → reverting transaction (gas only)"]
        DB["processed_requests + processed_request_entries<br/>real chain ids, status, failReason, refundLeg"]
    end
    RT --> A & B --> D & F & R & X --> DB
```

The real-chain anvils run in anvil's default automine mode: a block per
transaction and none otherwise, so the fleet mines the confirmation blocks the
tracker needs (`FINALITY_CONFIRMATIONS = 2`) explicitly after the trades, and
one block after boot so the readers see a head. The scripted fleet above keeps
1 s blocks because its reorg and restart scenarios rely on a moving clock.
One user (anvil account 1) plays every trade; it does not matter who the real
user was. Solver and user balances of every tracked token, and their native
balances, are minted by writing storage before the engine boots, so the replay
consists of the trades and nothing else: no funding transfers. Every planned
transaction is queued in one go and mined within a few blocks on each chain.

Asserted for **every** replayed transaction, from the performed amounts and
the fee recomputed from each receipt:

| real leg | execution role | status | solver movements (net per wallet · asset) |
|---|---|---|---|
| `inTxs[i]` success | `Deposit`, order ref = request id | Success | S·solver_recv **+amount** on the origin chain |
| `outTxs[j]` fill | `Fill`, order ref = request id | Success | S·solver_pay **−amount** · S·native −fee on the destination (one net figure when solver_pay is the native) |
| `outTxs[j]` refund | `Refund`, order ref = request id | Success | S·solver_recv **−amount** · S·native −fee on the origin |
| any tx with status `failure` | `FailedAttempt` | Failed | S·native −fee only when the solver signed it; nothing else |

Then: the execution count is exactly the replayed transactions; per holding
(both solver wallets × native + every tracked token × every chain) the
tracker's net movement equals the plan's totals; `opening + Σ movements ==
observed` for every holding; the chain's balances equal the tracker's latest.

**Exposure and fees.** The test computes the solver's exposure per Relay
currency id (`eth`, `usdc`, `usdc-arc`, …) as Σ received − Σ paid in the
18-decimal fixed point accumulation buckets use, and prints it next to the
sum of the request hedges; it asserts that every accumulation hedge leg equals
the amount the fleet performed for that leg (the hedge is what accumulation
booked, so this is the fleet reproducing accumulation's own view of the
solver's exposure). It also prints the fee report: how many same-currency
bridges satisfy `relayerFee == user_in − user_out`, relayer fees collected per
currency, `feesV2` components per fee currency, trades with an app fee and
whether an `internal_hedge` exists for them, and the solver's gas in the fleet
versus the real fills per chain.

`feesV2.actual` semantics, checked against the Solver code (`common/fees-v2.ts`,
`common/platform-fee.ts`) and the whole capture window: the platform fee is a
bps-of-input charge by fee bucket (`stable` / `major` / `minor`; `bridge` is
free) from `platform_fee_rules`, split into a Relay share and an integrator
share. The Relay share is what `gatewayFee` carries; the integrator share is
added to `total`, so `total = fixed + gas + price + appFee + gatewayFee +
platformFee.integratorFee` (holds on every trade). It is skipped for fixed
spread quotes, integrator fixed-bps quotes, the `fomo` referrer, and when no
USD price is available. `platformFee` in the capture is the details object
(`platform_fee`, `platform_relay_fee`, `platform_integrator_fee`,
`platform_bucket`, `platform_rule_id`, bps).

`RELAY_FLEET_CHAINS=4663,5042` restricts the fleet and the trades to those
chains (Robinhood ↔ Arc: 139 trades, about 10 s); `RELAY_FLEET_TRADE_LIMIT=<n>`
takes the first n trades. Re-capture with `WINDOW_END=<timestamptz>
scripts/relay_capture_trades.sh` (VPN + `aws sso login --profile
861784505873_ViewOnlyAccess`).

The same harness and replay code lives in `crates/relay-fleet` as a library;
`cargo run -p relay-fleet` runs it as a long-lived service with the production
HTTP API and `/fleet/*` control routes so a UI (`ui/relay-exposure`) can
perform the trades one at a time against the real engine. See
[`relay-tracking.md`](relay-tracking.md#live-fleet-service-and-ui).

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

## Ledger reset regression

The scripted fleet now also zeroes trade exposure through the engine command
handle before restarting, verifies that the response is durable, and checks that
the same per-chain boundaries and zero exposure survive the DuckDB restart.
`configured_relay_setup_failure_fails_engine_startup` runs without Anvil/Docker
and verifies that configured Relay setup errors fail `Engine::new`.
