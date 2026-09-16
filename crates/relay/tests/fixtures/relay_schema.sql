-- Relay (Solver) schema subset for the Postgres source test.
--
-- Copied from packages/cross-chain-solver/src/migrations/*.sql with the later
-- ALTERs folded in:
--   * chain ids widened to BIGINT (1721929461109) on currencies,
--     swap_currencies, balances and processed_requests; balance_events and
--     app_fee_claims were created afterwards and still use INT;
--   * processed_request_status_t gained 'fallback' (1706088134890) and
--     'depositing' (1741700000000);
--   * processed_request_entries_tx_kind_t gained 'execute' (1754584180876);
--   * currencies.id became nullable (1729016072093) and gained the flag /
--     pool_depth / group_id columns (1726695135697, 1739284068378,
--     1740684060378); swap_currencies gained pool_depth (1715253313206);
--   * processed_requests gained origin_chain_id / destination_chain_id
--     (1712092675000), referrer (1744137032759) and api_key (1773850000000).
-- Only the columns and indexes relevant to the read path are kept faithful;
-- nothing here is imported from Solver code.

CREATE TYPE processed_request_status_t AS ENUM (
  'received',
  'pending',
  'success',
  'failure',
  'fallback',
  'depositing'
);

CREATE TYPE processed_request_entries_tx_kind_t AS ENUM (
  'deposit',
  'fill',
  'execute'
);

CREATE TABLE currencies (
  chain_id BIGINT NOT NULL,
  address BYTEA NOT NULL,
  symbol TEXT NOT NULL,
  name TEXT NOT NULL,
  decimals SMALLINT NOT NULL,
  id TEXT,
  metadata JSONB,
  bridgeable BOOLEAN DEFAULT FALSE,
  swappable BOOLEAN DEFAULT FALSE,
  canonical BOOLEAN DEFAULT FALSE,
  pool_depth NUMERIC(78, 0),
  group_id TEXT,
  depositable BOOLEAN DEFAULT FALSE,
  featured BOOLEAN NOT NULL DEFAULT FALSE,
  created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  CONSTRAINT currencies_pk PRIMARY KEY (chain_id, address)
);

CREATE TABLE swap_currencies (
  chain_id BIGINT NOT NULL,
  address BYTEA NOT NULL,
  symbol TEXT NOT NULL,
  name TEXT NOT NULL,
  decimals SMALLINT NOT NULL,
  group_id TEXT,
  metadata JSONB,
  pool_depth NUMERIC(78, 0),
  created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  CONSTRAINT swap_currencies_pk PRIMARY KEY (chain_id, address)
);

CREATE TABLE processed_requests (
  request_id TEXT NOT NULL,
  request_data JSONB NOT NULL,
  wallet BYTEA NOT NULL,
  status processed_request_status_t NOT NULL,
  fill_data JSONB NOT NULL,
  origin_chain_id BIGINT,
  destination_chain_id BIGINT,
  referrer TEXT,
  api_key TEXT,
  created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  CONSTRAINT processed_requests_pk PRIMARY KEY (request_id)
);

CREATE INDEX processed_requests_wallet_index
  ON processed_requests (wallet);
CREATE INDEX processed_requests_created_at_index
  ON processed_requests (created_at);
CREATE INDEX processed_requests_origin_chain_id_created_at_index
  ON processed_requests (origin_chain_id, created_at);
CREATE INDEX processed_requests_destination_chain_id_created_at_index
  ON processed_requests (destination_chain_id, created_at);

CREATE TABLE processed_request_entries (
  request_id TEXT NOT NULL,
  kind processed_request_entries_tx_kind_t NOT NULL,
  chain_id BIGINT NOT NULL,
  transaction_id TEXT NOT NULL,
  block INT NOT NULL,
  wallet TEXT NOT NULL,
  created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  CONSTRAINT processed_request_entries_pk PRIMARY KEY (request_id, transaction_id)
);

CREATE INDEX processed_request_entries_wallet_idx
  ON processed_request_entries (wallet, created_at DESC, request_id);
CREATE INDEX processed_request_entries_chain_block_idx
  ON processed_request_entries (chain_id, block);
CREATE INDEX processed_request_entries_transaction_id_idx
  ON processed_request_entries (transaction_id);

CREATE TABLE balances (
  chain_id BIGINT NOT NULL,
  wallet BYTEA NOT NULL,
  currency BYTEA NOT NULL,
  amount NUMERIC(78, 0) NOT NULL,
  created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  CONSTRAINT balances_pk PRIMARY KEY (chain_id, wallet, currency)
);

CREATE TABLE balance_events (
  id BIGSERIAL PRIMARY KEY,
  chain_id INT NOT NULL,
  wallet BYTEA NOT NULL,
  currency BYTEA NOT NULL,
  delta NUMERIC(78, 0) NOT NULL,
  balance_after NUMERIC(78, 0) NOT NULL,
  context TEXT NOT NULL,
  request_id TEXT,
  context_data JSONB,
  created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE UNIQUE INDEX balance_events_request_context_row_uniq
  ON balance_events (request_id, context, chain_id, wallet, currency)
  WHERE request_id IS NOT NULL;
CREATE INDEX balance_events_request_id_idx
  ON balance_events (request_id)
  WHERE request_id IS NOT NULL;
CREATE INDEX balance_events_wallet_idx
  ON balance_events (wallet, chain_id, currency, created_at DESC);

CREATE TABLE app_fee_claims (
  claim_id TEXT PRIMARY KEY,
  wallet TEXT NOT NULL,
  recipient TEXT NOT NULL,
  chain_id INT NOT NULL,
  currency TEXT NOT NULL,
  amount NUMERIC(78, 0) NOT NULL,
  tx_hash TEXT,
  status TEXT NOT NULL DEFAULT 'pending',
  created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX app_fee_claims_wallet_created_at_idx
  ON app_fee_claims (wallet, created_at DESC);
