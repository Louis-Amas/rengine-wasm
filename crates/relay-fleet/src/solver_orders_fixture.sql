-- Subset of the existing solver schema used by both order transports.
-- See solver migrations 1704712225120, 1712092675000, 1732728509905.
CREATE TYPE processed_request_status_t AS ENUM ('received','pending','success','failure','fallback','depositing');
CREATE TABLE processed_requests (
    request_id text PRIMARY KEY,
    status processed_request_status_t NOT NULL,
    origin_chain_id bigint,
    destination_chain_id bigint,
    request_data jsonb NOT NULL,
    fill_data jsonb NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX ON processed_requests (created_at);
CREATE TYPE processed_request_entries_tx_kind_t AS ENUM ('deposit','fill','execute');
CREATE TABLE processed_request_entries (
    request_id text NOT NULL,
    kind processed_request_entries_tx_kind_t NOT NULL,
    chain_id bigint NOT NULL,
    transaction_id text NOT NULL,
    block int NOT NULL,
    wallet text NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (request_id,transaction_id)
);
