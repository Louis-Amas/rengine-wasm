-- Realistic Relay rows for the Postgres source test. Every value here is
-- asserted exactly by tests/postgres.rs; keep both in sync.
--
-- Identities used throughout (hex = raw BYTEA, text where Relay stores text):
--   EVM tracked wallet   0x95dd8db1c0c066eba8c37cd1c6b4c895500b20f2
--   EVM other wallet     0xa0cf798816d4b9b9866b5330eea46a18382f251e
--   Base USDC            0x833589fcd6edb6e08f4c7c32d4f71b54bda02913 (chain 8453)
--   EVM native sentinel  20 zero bytes
--   Conflict token       0xd15ea5ed0000000000000000000000000000c0de (6 vs 18 decimals)
--   16-byte sentinel     16 zero bytes on chain 8453 (undecodable for an EVM chain)
--   Solana wallet        DRpbCBMxVnDK7maPM5tGv6MvB3v1sRMC86PZ8okm21hy
--                        = b8a7fdfff88b18cc2598529d0dad9bf9697a8a208ee968d44e618b032e046510
--   Solana USDC mint     EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v
--                        = c6fa7af3bedbad3a3d65f36aabc97431b1bbe4c2d2f6e0e47ca60203452f5d61
--   Wrapped SOL mint     So11111111111111111111111111111111111111112
--                        = 069b8857feab8184fb687f634618c035dac439dc1aeb3b5598a0f00000000001
--   SVM native sentinel  32 zero bytes (11111111111111111111111111111111)
--   Chain 1 USDC         0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48 (not configured)

INSERT INTO currencies (chain_id, address, symbol, name, decimals, id) VALUES
  (8453, '\x833589fcd6edb6e08f4c7c32d4f71b54bda02913', 'USDC', 'USD Coin', 6, 'usdc'),
  (8453, '\x0000000000000000000000000000000000000000', 'ETH', 'Ether', 18, 'eth'),
  (8453, '\xd15ea5ed0000000000000000000000000000c0de', 'CNFL', 'Conflict Token', 6, NULL),
  (8453, '\x00000000000000000000000000000000', 'HYPE', 'Sixteen Byte Sentinel', 18, NULL),
  (792703809, '\xc6fa7af3bedbad3a3d65f36aabc97431b1bbe4c2d2f6e0e47ca60203452f5d61', 'USDC', 'USD Coin', 6, 'usdc'),
  (792703809, '\x0000000000000000000000000000000000000000000000000000000000000000', 'SOL', 'Solana', 9, 'sol'),
  (1, '\xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48', 'USDC', 'USD Coin', 6, 'usdc');

INSERT INTO swap_currencies (chain_id, address, symbol, name, decimals, group_id) VALUES
  (8453, '\x833589fcd6edb6e08f4c7c32d4f71b54bda02913', 'USDC', 'USD Coin', 6, 'usdc'),
  (8453, '\xd15ea5ed0000000000000000000000000000c0de', 'CNFL', 'Conflict Token', 18, NULL),
  (792703809, '\x069b8857feab8184fb687f634618c035dac439dc1aeb3b5598a0f00000000001', 'SOL', 'Wrapped SOL', 9, 'sol');

-- Orders. updated_at ties between ...a0 and ...a1 exercise the request_id
-- tie-break of the keyset cursor; ...d4 only touches unconfigured chains;
-- the second outTxs element of ...c3 has no hash and must surface as a
-- malformed_tx_refs description, never as a guessed leg.
INSERT INTO processed_requests
  (request_id, request_data, wallet, status, fill_data, origin_chain_id, destination_chain_id, referrer, created_at, updated_at)
VALUES
  (
    '0x00000000000000000000000000000000000000000000000000000000000000a0',
    '{"originChainId":8453,"destinationChainId":1,"data":{"user":"0xA0Cf798816D4b9b9866b5330EEa46a18382f251e","txs":[]}}',
    '\x95dd8db1c0c066eba8c37cd1c6b4c895500b20f2',
    'pending',
    '{}',
    8453, 1, NULL,
    '2026-09-01T09:58:00Z', '2026-09-01T10:00:00Z'
  ),
  (
    '0x00000000000000000000000000000000000000000000000000000000000000a1',
    '{"originChainId":8453,"destinationChainId":792703809,"sponsor":"0x95Dd8DB1c0C066eBA8C37Cd1c6b4c895500b20F2","data":{"user":"0xA0Cf798816D4b9b9866b5330EEa46a18382f251e","recipient":"DRpbCBMxVnDK7maPM5tGv6MvB3v1sRMC86PZ8okm21hy","txs":[{"to":"0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913","data":"0xa9059cbb","value":"0"}]},"appFees":[{"recipient":"0x95Dd8DB1c0C066eBA8C37Cd1c6b4c895500b20F2","fee":"25"}]}',
    '\x95dd8db1c0c066eba8c37cd1c6b4c895500b20f2',
    'success',
    '{"inTxs":[{"type":"onchain","chainId":8453,"hash":"0x8f3c0d1a0c5b2fbb8a4d3f2e1c0b9a8f7e6d5c4b3a2918070605040302010f0e","status":"success","timestamp":1756720740,"fee":"21000000000000","feeUsd":"0.0912"}],"outTxs":[{"type":"onchain","chainId":792703809,"hash":"5VERv8NMvzbJMEkV8xnrLkEaWRtSz9CosKDYjCJjBRnbJLgp8uirBgmQpjKhoR4tjF3ZpRzrFmBV6UjKdiSZkQUW","status":"success","timestamp":1756720760,"fee":"5000","feeUsd":"0.0011"}],"paidAppFees":[{"recipient":"0x95Dd8DB1c0C066eBA8C37Cd1c6b4c895500b20F2","amount":"25000","amountUsd":"0.025","address":"0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913","bps":25}]}',
    8453, 792703809, 'relay.link',
    '2026-09-01T09:59:00Z', '2026-09-01T10:00:00Z'
  ),
  (
    '0x00000000000000000000000000000000000000000000000000000000000000b2',
    '{"originChainId":792703809,"destinationChainId":8453,"data":{"user":"DRpbCBMxVnDK7maPM5tGv6MvB3v1sRMC86PZ8okm21hy","recipient":"0xA0Cf798816D4b9b9866b5330EEa46a18382f251e","txs":[]}}',
    '\xb8a7fdfff88b18cc2598529d0dad9bf9697a8a208ee968d44e618b032e046510',
    'failure',
    '{"inTxs":[{"type":"onchain","chainId":792703809,"hash":"3VERv8NMvzbJMEkV8xnrLkEaWRtSz9CosKDYjCJjBRnbJLgp8uirBgmQpjKhoR4tjF3ZpRzrFmBV6UjKdiSZkQB2","status":"success","timestamp":1756721000,"fee":"5000"}],"outTxs":[{"type":"onchain","chainId":8453,"hash":"0xfa11ed00aa0000000000000000000000000000000000000000000000000000b1","status":"failure","timestamp":1756721020,"fee":"31000000000000"},{"type":"onchain","chainId":792703809,"hash":"2VERv8NMvzbJMEkV8xnrLkEaWRtSz9CosKDYjCJjBRnbJLgp8uirBgmQpjKhoR4tjF3ZpRzrFmBV6UjKdiSZkRF2","status":"success","timestamp":1756721100,"fee":"5000","metadata":{"refundLeg":"solver-to-depositor","reorg":{"action":"refund"}}}],"failedTxHash":"0xfa11ed00aa0000000000000000000000000000000000000000000000000000b1","failedTxBlockNumber":35812345,"failedCallData":"0xdeadbeef","failReason":"execution reverted: ERC20: transfer amount exceeds balance","refundChainId":792703809,"refundCurrencyData":{"chainId":792703809,"address":"11111111111111111111111111111111","symbol":"SOL","decimals":9},"manualRefundReview":{"solverRefundTxHash":"4VERv8NMvzbJMEkV8xnrLkEaWRtSz9CosKDYjCJjBRnbJLgp8uirBgmQpjKhoR4tjF3ZpRzrFmBV6UjKdiSZkMR2","reviewedBy":"ops"},"slowRefundStatus":"completed"}',
    792703809, 8453, NULL,
    '2026-09-01T10:03:00Z', '2026-09-01T10:05:00Z'
  ),
  (
    '0x00000000000000000000000000000000000000000000000000000000000000c3',
    '{"originChainId":8453,"destinationChainId":8453,"data":{"user":"0xA0Cf798816D4b9b9866b5330EEa46a18382f251e","txs":[]}}',
    '\x95dd8db1c0c066eba8c37cd1c6b4c895500b20f2',
    'fallback',
    '{"outTxs":[{"type":"onchain","chainId":8453,"hash":"0xfb0000000000000000000000000000000000000000000000000000000000c301","status":"success"},{"type":"onchain","chainId":8453,"status":"failure"}],"failedTxHash":"0xfa11ed00bb0000000000000000000000000000000000000000000000000000c3","failedTxBlockNumber":"0x2227c19","failReason":"fallback to same-chain refund","refundChainId":"8453"}',
    8453, 8453, NULL,
    '2026-09-01T10:08:00Z', '2026-09-01T10:10:00Z'
  ),
  (
    '0x00000000000000000000000000000000000000000000000000000000000000d4',
    '{"originChainId":1,"destinationChainId":10,"data":{"user":"0xA0Cf798816D4b9b9866b5330EEa46a18382f251e","txs":[]}}',
    '\xa0cf798816d4b9b9866b5330eea46a18382f251e',
    'success',
    '{"inTxs":[{"type":"onchain","chainId":1,"hash":"0xd400000000000000000000000000000000000000000000000000000000000001","status":"success"}]}',
    1, 10, NULL,
    '2026-09-01T10:01:00Z', '2026-09-01T10:02:00Z'
  ),
  (
    '0x00000000000000000000000000000000000000000000000000000000000000e5',
    '{"originChainId":8453,"destinationChainId":792703809,"isDuplicateOf":"0x00000000000000000000000000000000000000000000000000000000000000a1","data":{"user":"0xA0Cf798816D4b9b9866b5330EEa46a18382f251e","txs":[]}}',
    '\x95dd8db1c0c066eba8c37cd1c6b4c895500b20f2',
    'depositing',
    '{"inTxs":[]}',
    8453, 792703809, NULL,
    '2026-09-01T10:19:00Z', '2026-09-01T10:20:00Z'
  );

INSERT INTO processed_request_entries
  (request_id, kind, chain_id, transaction_id, block, wallet, created_at, updated_at)
VALUES
  ('0x00000000000000000000000000000000000000000000000000000000000000a1', 'deposit', 8453,
   '0x8f3c0d1a0c5b2fbb8a4d3f2e1c0b9a8f7e6d5c4b3a2918070605040302010f0e', 35810000,
   '0xa0cf798816d4b9b9866b5330eea46a18382f251e', '2026-09-01T09:59:10Z', '2026-09-01T09:59:10Z'),
  ('0x00000000000000000000000000000000000000000000000000000000000000a1', 'fill', 792703809,
   '5VERv8NMvzbJMEkV8xnrLkEaWRtSz9CosKDYjCJjBRnbJLgp8uirBgmQpjKhoR4tjF3ZpRzrFmBV6UjKdiSZkQUW', 366000000,
   'DRpbCBMxVnDK7maPM5tGv6MvB3v1sRMC86PZ8okm21hy', '2026-09-01T09:59:40Z', '2026-09-01T09:59:40Z'),
  ('0x00000000000000000000000000000000000000000000000000000000000000a1', 'execute', 8453,
   '0xe8ec0000000000000000000000000000000000000000000000000000000000a1', 35810001,
   '0x95dd8db1c0c066eba8c37cd1c6b4c895500b20f2', '2026-09-01T09:59:50Z', '2026-09-01T09:59:50Z'),
  ('0x00000000000000000000000000000000000000000000000000000000000000b2', 'deposit', 792703809,
   '3VERv8NMvzbJMEkV8xnrLkEaWRtSz9CosKDYjCJjBRnbJLgp8uirBgmQpjKhoR4tjF3ZpRzrFmBV6UjKdiSZkQB2', 366000100,
   'DRpbCBMxVnDK7maPM5tGv6MvB3v1sRMC86PZ8okm21hy', '2026-09-01T10:03:10Z', '2026-09-01T10:03:10Z');

-- Internal ledger. id 3 carries the largest NUMERIC(78,0) value (78 nines);
-- id 4 belongs to an untracked wallet; ids 1 and 5 keep the request id only
-- in context_data (pending-amount flows), id 2 in the column (pay-fees).
INSERT INTO balance_events
  (id, chain_id, wallet, currency, delta, balance_after, context, request_id, context_data, created_at)
VALUES
  (1, 8453, '\x95dd8db1c0c066eba8c37cd1c6b4c895500b20f2', '\x833589fcd6edb6e08f4c7c32d4f71b54bda02913',
   -1500000, 98500000, 'set-pending-amount', NULL,
   '{"requestId":"0x00000000000000000000000000000000000000000000000000000000000000a1"}',
   '2026-09-01T09:59:05Z'),
  (2, 8453, '\x95dd8db1c0c066eba8c37cd1c6b4c895500b20f2', '\x833589fcd6edb6e08f4c7c32d4f71b54bda02913',
   25000, 98525000, 'pay-fees',
   '0x00000000000000000000000000000000000000000000000000000000000000a1', NULL,
   '2026-09-01T09:59:45Z'),
  (3, 792703809, '\xb8a7fdfff88b18cc2598529d0dad9bf9697a8a208ee968d44e618b032e046510',
   '\x0000000000000000000000000000000000000000000000000000000000000000',
   999999999999999999999999999999999999999999999999999999999999999999999999999999,
   999999999999999999999999999999999999999999999999999999999999999999999999999999,
   'balance-topup', NULL, NULL, '2026-09-01T09:59:50Z'),
  (4, 8453, '\xa0cf798816d4b9b9866b5330eea46a18382f251e', '\x833589fcd6edb6e08f4c7c32d4f71b54bda02913',
   1, 1, 'balance-topup', NULL, NULL, '2026-09-01T09:59:55Z'),
  (5, 8453, '\x95dd8db1c0c066eba8c37cd1c6b4c895500b20f2', '\x833589fcd6edb6e08f4c7c32d4f71b54bda02913',
   1500000, 100025000, 'unset-pending-amount', NULL,
   '{"requestId":"0x00000000000000000000000000000000000000000000000000000000000000a1"}',
   '2026-09-01T10:00:00Z'),
  (6, 8453, '\x95dd8db1c0c066eba8c37cd1c6b4c895500b20f2', '\x0000000000000000000000000000000000000000',
   -42000000000000, 4999958000000000000, 'execute-transaction-request', NULL,
   '{"requestId":"0x00000000000000000000000000000000000000000000000000000000000000b2","route":"sponsor","originGasFeeInNativeCurrency":"42000000000000","originGasFeeInUSD":"0.15"}',
   '2026-09-01T10:04:00Z');
SELECT setval('balance_events_id_seq', 6);

INSERT INTO balances (chain_id, wallet, currency, amount, created_at, updated_at) VALUES
  (8453, '\x95dd8db1c0c066eba8c37cd1c6b4c895500b20f2', '\x833589fcd6edb6e08f4c7c32d4f71b54bda02913',
   100025000, '2026-09-01T00:00:00Z', '2026-09-01T10:00:00Z'),
  (8453, '\x95dd8db1c0c066eba8c37cd1c6b4c895500b20f2', '\x0000000000000000000000000000000000000000',
   999999999999999999999999999999999999999999999999999999999999999999999999999999,
   '2026-09-01T00:00:00Z', '2026-09-01T10:04:00Z'),
  (792703809, '\xb8a7fdfff88b18cc2598529d0dad9bf9697a8a208ee968d44e618b032e046510',
   '\x0000000000000000000000000000000000000000000000000000000000000000',
   123456789, '2026-09-01T00:00:00Z', '2026-09-01T09:59:50Z'),
  (8453, '\xa0cf798816d4b9b9866b5330eea46a18382f251e', '\x833589fcd6edb6e08f4c7c32d4f71b54bda02913',
   1, '2026-09-01T00:00:00Z', '2026-09-01T09:59:55Z');

INSERT INTO app_fee_claims
  (claim_id, wallet, recipient, chain_id, currency, amount, tx_hash, status, created_at, updated_at)
VALUES
  ('claim-0001', '0x95dd8db1c0c066eba8c37cd1c6b4c895500b20f2', '0x95dd8db1c0c066eba8c37cd1c6b4c895500b20f2',
   8453, '0x833589fcd6edb6e08f4c7c32d4f71b54bda02913', 25000, NULL, 'pending',
   '2026-09-01T11:00:00Z', '2026-09-01T11:00:00Z'),
  ('claim-0002', '0x95dd8db1c0c066eba8c37cd1c6b4c895500b20f2', '0xa0cf798816d4b9b9866b5330eea46a18382f251e',
   8453, '0x833589fcd6edb6e08f4c7c32d4f71b54bda02913',
   999999999999999999999999999999999999999999999999999999999999999999999999999999,
   '0xc1a1000000000000000000000000000000000000000000000000000000000002', 'confirmed',
   '2026-08-30T08:00:00Z', '2026-09-02T12:00:00Z'),
  ('claim-0003', '0xa0cf798816d4b9b9866b5330eea46a18382f251e', '0xa0cf798816d4b9b9866b5330eea46a18382f251e',
   8453, '0x833589fcd6edb6e08f4c7c32d4f71b54bda02913', 7, NULL, 'pending',
   '2026-09-01T11:30:00Z', '2026-09-01T11:30:00Z');
