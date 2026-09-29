#!/usr/bin/env bash
# Capture real Relay trades from the Solver's prod Postgres (read-only) into
# the JSON Lines fixture the Relay fleet replay test uses:
#   crates/integration-tests/fixtures/relay_trades_last_10m.jsonl
#
# Scope: every `processed_requests` row updated in the last WINDOW whose two
# chains are EVM and whose solver-side currencies (what the solver receives on
# the origin, what it pays on the destination) exist in Relay's `currencies`.
# The fleet boots one anvil per chain with the real chain id, installs the
# real token contracts at their real addresses, and replays each leg with the
# exact amounts.
#
# Lines, in order:
#   {"kind":"header", ...}    window, counts
#   {"kind":"chain", ...}     one per chain: id, name, native currency
#   {"kind":"currency", ...}  the real `currencies` rows the fleet needs
#   {"kind":"trade", ...}     one per trade:
#       user_in     origin  currencyIn   what the user sends
#       solver_recv origin  currencyOut  what the solver receives (after an origin swap)
#       solver_pay  destination currencyIn   what the solver pays (before a destination swap)
#       user_out    destination currencyOut  what the user gets
#       relayer_fee, fees (feesV2.actual: gas / fixed / price / app / gateway / platform, in the fee currency)
#       in_txs / out_txs (chain, status, refundLeg, gas fee actually paid on chain)
#       hedges      accumulation_buckets_events rows of the request (hedge / internal_hedge)
#       realized    solver-side balance changes read from fill_data.*Txs[].stateChanges
#
# No hashes, calldata or user addresses. `request_id` stays for provenance.
#
# Requires: company VPN, `aws sso login --profile 861784505873_ViewOnlyAccess`,
# psql (brew libpq). Usage: scripts/relay_capture_trades.sh [WINDOW]
# (WINDOW is a Postgres interval, default '10 minutes').
set -euo pipefail

WINDOW="${1:-10 minutes}"
# WINDOW_END (optional, timestamptz text) pins the window end for reproducible re-captures.
WINDOW_END_SQL="${WINDOW_END:+'${WINDOW_END}'::timestamptz}"
WINDOW_END_SQL="${WINDOW_END_SQL:-now()}"
AWS_PROFILE="${AWS_PROFILE:-861784505873_ViewOnlyAccess}"
RDS_HOST="${RDS_HOST:-prod-solver.cjdb7ngyzq2g.us-east-1.rds.amazonaws.com}"
RDS_USER="${RDS_USER:-dbo_solver-mainnets}"
RDS_DB="${RDS_DB:-solver-mainnets}"
OUT="${OUT:-$(cd "$(dirname "$0")/.." && pwd)/crates/integration-tests/fixtures/relay_trades_last_10m.jsonl}"

export PGCONNECT_TIMEOUT="${PGCONNECT_TIMEOUT:-10}"
PGPASSWORD="$(aws --profile "$AWS_PROFILE" --region us-east-1 rds generate-db-auth-token \
  --hostname "$RDS_HOST" --port 5432 --username "$RDS_USER")"
export PGPASSWORD
URL="postgresql://${RDS_USER}@${RDS_HOST}/${RDS_DB}?sslmode=require"

SQL=$(cat <<SQL
SET default_transaction_read_only = on;
WITH bounds AS (
  SELECT ${WINDOW_END_SQL} AS window_end, ${WINDOW_END_SQL} - interval '${WINDOW}' AS window_start
), raw AS (
  SELECT r.request_id,
         r.status::text AS status,
         r.origin_chain_id,
         r.destination_chain_id,
         r.created_at,
         r.updated_at,
         r.fill_data->>'failReason' AS fail_reason,
         r.request_data->'data'->>'user' AS usr,
         r.request_data->'data'->>'recipient' AS recipient,
         r.request_data->'data'->'calldatas'->'originCalldata'->'metadata' AS om,
         r.request_data->'data'->'calldatas'->'destinationCalldata'->'metadata' AS dm,
         r.request_data->'data'->'calldatas'->'originCalldata'->'extraMetadata'->>'relayerFee' AS relayer_fee,
         r.fill_data->'feesV2'->'actual' AS fees,
         COALESCE(r.fill_data->'inTxs', '[]'::jsonb) AS in_txs,
         COALESCE(r.fill_data->'outTxs', '[]'::jsonb) AS out_txs
  FROM processed_requests r, bounds b
  WHERE r.updated_at > b.window_start AND r.updated_at <= b.window_end
), t AS (
  SELECT raw.*,
         om->'currencyIn'  AS user_in,
         om->'currencyOut' AS solver_recv,
         dm->'currencyIn'  AS solver_pay,
         dm->'currencyOut' AS user_out
  FROM raw
), f AS (
  SELECT t.*
  FROM t
  JOIN chains oc ON oc.id = t.origin_chain_id AND oc.vm_type = 'evm'
  JOIN chains dc ON dc.id = t.destination_chain_id AND dc.vm_type = 'evm'
  WHERE usr ~ '^0x[0-9a-fA-F]{40}$'
    AND lower(solver_recv->'currency'->>'address') ~ '^0x[0-9a-f]{40}$'
    AND lower(solver_pay->'currency'->>'address') ~ '^0x[0-9a-f]{40}$'
    AND solver_recv->>'amount' ~ '^[0-9]+$' AND solver_pay->>'amount' ~ '^[0-9]+$'
    AND user_in->>'amount' ~ '^[0-9]+$' AND user_out->>'amount' ~ '^[0-9]+$'
    AND (solver_recv->'currency'->>'chainId')::bigint = origin_chain_id
    AND (solver_pay->'currency'->>'chainId')::bigint = destination_chain_id
    AND EXISTS (SELECT 1 FROM currencies c WHERE c.chain_id = origin_chain_id
                AND encode(c.address, 'hex') = substr(lower(solver_recv->'currency'->>'address'), 3))
    AND EXISTS (SELECT 1 FROM currencies c WHERE c.chain_id = destination_chain_id
                AND encode(c.address, 'hex') = substr(lower(solver_pay->'currency'->>'address'), 3))
    AND EXISTS (SELECT 1 FROM currencies c WHERE c.chain_id = origin_chain_id AND c.address = decode(repeat('00', 20), 'hex'))
    AND EXISTS (SELECT 1 FROM currencies c WHERE c.chain_id = destination_chain_id AND c.address = decode(repeat('00', 20), 'hex'))
), chain_ids AS (
  SELECT origin_chain_id AS id FROM f UNION SELECT destination_chain_id FROM f
), needed_currencies AS (
  SELECT origin_chain_id AS chain_id, lower(solver_recv->'currency'->>'address') AS address FROM f
  UNION SELECT destination_chain_id, lower(solver_pay->'currency'->>'address') FROM f
  UNION SELECT (fees->'feeCurrency'->>'chainId')::bigint, lower(fees->'feeCurrency'->>'address') FROM f
    WHERE fees->'feeCurrency'->>'chainId' ~ '^[0-9]+$' AND lower(fees->'feeCurrency'->>'address') ~ '^0x[0-9a-f]{40}$'
      AND (fees->'feeCurrency'->>'chainId')::bigint IN (SELECT id FROM chain_ids)
  UNION SELECT id, '0x' || repeat('00', 20) FROM chain_ids
), currency_rows AS (
  SELECT c.chain_id, '0x' || encode(c.address, 'hex') AS address, c.symbol, c.name, c.decimals, c.id AS currency_id
  FROM currencies c
  JOIN needed_currencies n ON n.chain_id = c.chain_id AND n.address = '0x' || encode(c.address, 'hex')
), leg AS (
  -- one row per fill_data tx ref, with the solver-side realized balance change
  SELECT f.request_id, side, o,
         (x->>'chainId')::bigint AS chain_id,
         x->>'status' AS status,
         x->'metadata'->>'refundLeg' AS refund_leg,
         x->>'fee' AS gas_fee,
         CASE WHEN side = 'in' THEN
           (SELECT max((sc->'change'->>'balanceDiff')::numeric)
            FROM jsonb_array_elements(COALESCE(x->'stateChanges', '[]'::jsonb)) sc
            WHERE lower(sc->'change'->'data'->>'tokenAddress') = lower(f.solver_recv->'currency'->>'address')
              AND lower(sc->>'address') <> lower(f.usr)
              AND (sc->'change'->>'balanceDiff')::numeric > 0)
         ELSE
           (SELECT min((sc->'change'->>'balanceDiff')::numeric)
            FROM jsonb_array_elements(COALESCE(x->'stateChanges', '[]'::jsonb)) sc
            WHERE lower(sc->'change'->'data'->>'tokenAddress') = lower(f.solver_pay->'currency'->>'address')
              AND lower(sc->>'address') <> lower(f.usr)
              AND lower(sc->>'address') <> lower(COALESCE(f.recipient, ''))
              AND (sc->'change'->>'balanceDiff')::numeric < 0)
         END AS realized
  FROM f,
       LATERAL (SELECT 'in' AS side, x, o FROM jsonb_array_elements(f.in_txs) WITH ORDINALITY AS a(x, o)
                UNION ALL
                SELECT 'out', x, o FROM jsonb_array_elements(f.out_txs) WITH ORDINALITY AS a(x, o)) legs
), leg_json AS (
  SELECT request_id, side,
         jsonb_agg(jsonb_build_object(
           'chain_id', chain_id, 'status', status, 'refund_leg', refund_leg,
           'gas_fee', gas_fee, 'realized', realized::text) ORDER BY o) AS txs
  FROM leg GROUP BY request_id, side
), hedges AS (
  SELECT e.request_id,
         jsonb_agg(jsonb_build_object(
           'action', e.action, 'kind', e.metadata->>'kind',
           'token0', e.token0, 'token1', e.token1,
           'token0_amount', e.token0_amount::text, 'token1_amount', e.token1_amount::text,
           'priced_by', e.metadata->>'pricedBy') ORDER BY e.created_at) AS rows
  FROM accumulation_buckets_events e
  WHERE e.request_id IN (SELECT request_id FROM f)
  GROUP BY e.request_id
), header AS (
  SELECT 0 AS ord, NULL::timestamptz AS ts, ''::text AS rid, jsonb_build_object(
    'kind', 'header',
    'version', 2,
    'source', 'processed_requests + accumulation_buckets_events on prod-solver (read-only), captured by scripts/relay_capture_trades.sh',
    'window', '${WINDOW}',
    'window_start', b.window_start,
    'window_end', b.window_end,
    'filter', 'EVM origin and destination; solver-side currencies (origin currencyOut, destination currencyIn) and both natives present in currencies',
    'trades', (SELECT count(*) FROM f),
    'candidates', (SELECT count(*) FROM t),
    'chains', (SELECT count(*) FROM chain_ids),
    'currencies', (SELECT count(*) FROM currency_rows),
    'by_status', (SELECT jsonb_object_agg(status, n) FROM (SELECT status, count(*) AS n FROM f GROUP BY status) s)
  ) AS line
  FROM bounds b
), chain_lines AS (
  SELECT 1 AS ord, NULL::timestamptz, lpad(c.id::text, 12, '0'), jsonb_build_object(
    'kind', 'chain', 'id', c.id, 'name', c.name, 'display_name', c.display_name,
    'native_symbol', n.symbol, 'native_decimals', n.decimals,
    'trades', (SELECT count(*) FROM f WHERE f.origin_chain_id = c.id OR f.destination_chain_id = c.id))
  FROM chains c
  JOIN currencies n ON n.chain_id = c.id AND n.address = decode(repeat('00', 20), 'hex')
  WHERE c.id IN (SELECT id FROM chain_ids)
), currency_lines AS (
  SELECT 2 AS ord, NULL::timestamptz, lpad(chain_id::text, 12, '0') || address, jsonb_build_object(
    'kind', 'currency', 'chain_id', chain_id, 'address', address, 'symbol', symbol,
    'name', name, 'decimals', decimals, 'id', currency_id)
  FROM currency_rows
), trade_lines AS (
  SELECT 3 AS ord, f.updated_at, f.request_id, jsonb_build_object(
    'kind', 'trade',
    'request_id', f.request_id,
    'status', f.status,
    'fail_reason', f.fail_reason,
    'origin_chain_id', f.origin_chain_id,
    'destination_chain_id', f.destination_chain_id,
    'origin_type', om->>'type',
    'destination_type', dm->>'type',
    'created_at', f.created_at,
    'updated_at', f.updated_at,
    'user_in', jsonb_build_object('id', user_in->'currency'->>'id', 'symbol', user_in->'currency'->>'symbol',
        'address', lower(user_in->'currency'->>'address'), 'decimals', (user_in->'currency'->>'decimals')::int,
        'amount', user_in->>'amount', 'amount_usd', user_in->>'amountUsd'),
    'solver_recv', jsonb_build_object('id', solver_recv->'currency'->>'id', 'symbol', solver_recv->'currency'->>'symbol',
        'address', lower(solver_recv->'currency'->>'address'), 'decimals', (solver_recv->'currency'->>'decimals')::int,
        'amount', solver_recv->>'amount', 'amount_usd', solver_recv->>'amountUsd'),
    'solver_pay', jsonb_build_object('id', solver_pay->'currency'->>'id', 'symbol', solver_pay->'currency'->>'symbol',
        'address', lower(solver_pay->'currency'->>'address'), 'decimals', (solver_pay->'currency'->>'decimals')::int,
        'amount', solver_pay->>'amount', 'amount_usd', solver_pay->>'amountUsd'),
    'user_out', jsonb_build_object('id', user_out->'currency'->>'id', 'symbol', user_out->'currency'->>'symbol',
        'address', lower(user_out->'currency'->>'address'), 'decimals', (user_out->'currency'->>'decimals')::int,
        'amount', user_out->>'amount', 'amount_usd', user_out->>'amountUsd'),
    'relayer_fee', f.relayer_fee,
    'fees', CASE WHEN fees IS NULL THEN NULL ELSE jsonb_build_object(
        'currency', jsonb_build_object('id', fees->'feeCurrency'->>'id', 'symbol', fees->'feeCurrency'->>'symbol',
            'address', lower(fees->'feeCurrency'->>'address'), 'chain_id', fees->'feeCurrency'->>'chainId',
            'decimals', fees->'feeCurrency'->>'decimals'),
        'gas', fees->'gas'->'amount'->>'amount',
        'fixed', fees->'fixed'->'amount'->>'amount',
        'price', fees->'price'->'amount'->>'amount',
        'app_fee', fees->'appFee'->'amount'->>'amount',
        'gateway_fee', fees->'gatewayFee'->'amount'->>'amount',
        -- `platformFee` is a details object (bucket, rule, relay share, integrator share);
        -- its relay share is what `gatewayFee` carries, its integrator share is added to `total`.
        'platform_fee', fees->'platformFee'->'totalPlatformFee'->>'amount',
        'platform_relay_fee', fees->'platformFee'->'relayFee'->>'amount',
        'platform_integrator_fee', fees->'platformFee'->'integratorFee'->>'amount',
        'platform_bucket', fees->'platformFee'->>'bucket',
        'platform_rule_id', fees->'platformFee'->>'ruleId',
        'platform_relay_bps', fees->'platformFee'->'relayFeeBps',
        'platform_integrator_bps', fees->'platformFee'->'integratorFeeBps',
        -- `total` carries `amount` one level up, unlike the components:
        -- total = fixed + gas + price + appFee + gatewayFee + platformFee.integratorFee.
        'total', fees->'total'->>'amount') END,
    'in_txs', COALESCE((SELECT txs FROM leg_json l WHERE l.request_id = f.request_id AND l.side = 'in'), '[]'::jsonb),
    'out_txs', COALESCE((SELECT txs FROM leg_json l WHERE l.request_id = f.request_id AND l.side = 'out'), '[]'::jsonb),
    'hedges', COALESCE((SELECT rows FROM hedges h WHERE h.request_id = f.request_id), '[]'::jsonb)
  )
  FROM f
)
SELECT line::text FROM (
  SELECT * FROM header
  UNION ALL SELECT * FROM chain_lines
  UNION ALL SELECT * FROM currency_lines
  UNION ALL SELECT * FROM trade_lines
) u(ord, ts, rid, line)
ORDER BY ord, ts, rid;
SQL
)

tmp="$(mktemp)"
psql "$URL" -X -q -A -t -v ON_ERROR_STOP=1 -c "$SQL" > "$tmp"
grep '^{' "$tmp" > "$OUT"
rm -f "$tmp"
echo "wrote $(wc -l < "$OUT" | tr -d ' ') lines to $OUT"
head -n 1 "$OUT"; echo
