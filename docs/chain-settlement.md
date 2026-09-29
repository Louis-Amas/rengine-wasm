# Chain settlement inside the engine

The engine now has a chain-only settlement book in `State.relay.liquidity.settlement`.
It tracks registered transfers independently from trading decisions and from the
legacy Solver expected-position ledger. It uses the existing ordered DuckDB
journal/recovery writer and ClickHouse outbox. No Kafka topic or separate service
is required. Old journal records remain readable.

This is a single-leg transfer implementation: same-chain transfers/swaps and
cross-chain transfers, with exact amounts and explicit wallet/asset identities.
A provider adapter identifies which movements belong to the operation. The
engine validates those movements against its chain observations. It does not
infer intent from arbitrary wallet balance changes or submit transactions.

## Feeding the engine

An in-process producer can call `VenueConfigurator::chain_settlement(command)`.
The regular engine server also exposes the same commands through
`POST /relay/settlement`, with `GET /relay/settlement` for inspection. HTTP is an
optional integration/debugging surface, not a required settlement service.
The dedicated production observer remains read-only and rejects POST requests.

1. **Register** a stable transfer ID, provider, source/destination `HoldingKey`,
   source principal and expected output. The engine checks the observed source
   balance is fresh and pinned, and subtracts existing registrations before
   accepting another one. The destination must be a known holding with matching
   amount precision. Source reservation and expected incoming appear together.
2. **Submit** records the signed source transaction hash/signature. Wait for the
   durable acknowledgment **before broadcasting**. Retrying the same command is
   safe. A different transaction for the same transfer is rejected; an ambiguous
   submission must be resolved rather than blindly rebroadcast under a new ID.
3. **Observe** links finalized debit, credit, refund or reverted-execution evidence.
   Its chain, block/hash, transaction, wallet, asset, amount and movement identity
   must match what the engine's reader already observed. Debit must match the
   source submission. A revert must match a finalized failed execution.
4. **Mark uncertain** records a timeout/ambiguous result without releasing funds.
   **Cancel** releases only a never-submitted, unobserved, non-uncertain operation.

The regular engine's successful POST response is
`{"sequence": 123, "durable": true}`. The crank validates and reserves in memory,
queues the journal, and continues. A background task waits for an ordered writer
barrier before acknowledging. Queue rejection leaves the book unchanged. An
acknowledgment timeout retains the reservation; retry the identical command.
Direct `RelayAction::LiquidityCommand` producers use the same validation rules,
but an emitted action itself is not a durable acknowledgment for an executor.

Example registration (amounts are token-unit strings, **not** 18-decimal ledger
integers; their decimal scale must match each holding):

```json
{
  "action": "register",
  "transfer": {
    "id": "rebalance-2026-09-22-001",
    "provider": "my-bridge",
    "source": "1:0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48|0x1111111111111111111111111111111111111111",
    "destination": "10:0x0b2c639c533813f4aa9d7837caf62653d097ff85|0x1111111111111111111111111111111111111111",
    "source_amount": "40.000000",
    "expected_output": "39.000000"
  }
}
```

Commands are tagged with `action`: `register`, `submit`, `observe`,
`mark_uncertain`, `cancel`. Non-register commands carry `id`; `submit` adds `tx`.
`observe` adds `evidence` containing `id`, `kind`, `chain_id`, `tx`, `block`,
`block_hash`, and `amount`. Evidence ID is the serialized `MovementId` from
`GET /relay/executions`; reverted evidence uses the execution ID and zero amount
at the source asset's scale. `invalidate` is internal and rejected by the HTTP
and configurator command path; the chain reader owns reorg detection.

## State and accounting

Phases are `reserved`, `submitted`, `in_flight`, `awaiting_debit`, `settled`,
`refunded`, and `cancelled`. Uncertainty is a separate flag. Destination evidence
can arrive first: it is retained in `awaiting_debit` until source evidence arrives.
Conflicting payloads or evidence reuse fail atomically. Duplicate commands do not
append another journal record. Reorgs invalidate affected evidence through the
same durable journal, reopen the appropriate commitments and mark uncertainty.
Reincluded evidence can then settle the transfer again.

The view distinguishes evidence phase from checkpoint accounting:

- `reserved`: source principal still reflected in the source checkpoint. A debit
  receipt alone does not release this reservation while the balance lags.
- `in_flight`: source-denominated principal after the source checkpoint includes
  the debit and before a destination/refund checkpoint includes its result.
- `expected_incoming`: destination planning commitment; never spendable and never
  added to actual asset totals. After final credit evidence it uses actual output
  until that output is reflected in the destination checkpoint.
- `output_drift`: actual final output minus expected output, in destination units.
- `refund_loss`: source principal minus final refund, in source units.
- `inventory.available`: observed balance minus registered outgoing reservations;
  `null` when stale, unpinned, negative or the ledger has an accounting error.

For source 100, destination 10, and a 40→39 transfer: reservation leaves source
available 60, in-flight zero and expected incoming 39. After the source debit
checkpoint, reservation is zero and in-flight is 40. Final delivery of 38 records
output drift −1; after the destination checkpoint, in-flight and expected incoming
are zero. Reservations are not extra assets. Do not sum source-denominated
in-flight amounts across unrelated assets or add expected incoming to holdings.

## Current boundary

Only registered operations are covered (`scope = registered_transfers_only`).
Solver/executor integration must register operations and supply provider
correlation; this change does not invent a production intent feed. Other wallet
spending is outside these reservations. Gas budgets and execution authorization
remain the executor's responsibility; observed chain balances/fees retain their
existing accounting. The transfer book does not rewrite Solver expected positions.

Evidence represents **one complete leg**, not partial payments. Debit must equal
the registered source principal. A credit/refund asserts final delivery; the
adapter must only submit it when provider completion is known. Partial payments,
multi-leg routes, transaction replacements and distributed inventory ownership
need further contracts; they are not silently treated as complete transfers.
There is no CEX integration, routing strategy or automated broadcaster here.
