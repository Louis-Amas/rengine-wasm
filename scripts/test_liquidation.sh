#!/usr/bin/env bash
#
# Drive mock-exchange through a leveraged-long → liquidation cycle and print
# the position before/after so you can confirm the sweep works end-to-end.
#
# Prereqs:
#   - the mock stack is up (deploy/compose.mock.yml): `mock-exchange` on
#     :9010, `trader` on :9013. Adjust via env vars if your ports differ.
#   - `curl` and `jq` installed.
#
# Quick run:
#   ./scripts/test_liquidation.sh
#
# Knobs:
#   MOCK_HTTP=http://host:port      (mock-exchange HTTP, default :9010)
#   TRADER_HTTP=http://host:port    (rengine trader HTTP, default :9013)
#   COLLATERAL=200                  USDC the trader is funded with
#   POSITION_SIZE=0.05              BTC bought at market to open the long

set -euo pipefail

MOCK_HTTP="${MOCK_HTTP:-http://localhost:9010}"
TRADER_HTTP="${TRADER_HTTP:-http://localhost:9013}"
MARKET="btc/usdc-perp"
ACCOUNT="demo_perp"
MM="liq_test_mm"
COLLATERAL="${COLLATERAL:-200}"
POSITION_SIZE="${POSITION_SIZE:-0.05}"

# Sanity check tooling.
command -v curl >/dev/null || { echo "need curl" >&2; exit 1; }
command -v jq   >/dev/null || { echo "need jq"   >&2; exit 1; }

# Wait up to ~5s for the mock to answer (handles the case where `docker
# compose up -d` returned before the HTTP server bound).
wait_for_mock() {
  local i
  for i in $(seq 1 25); do
    if curl -fsS "$MOCK_HTTP/markets" >/dev/null 2>&1; then
      return 0
    fi
    sleep 0.2
  done
  echo "mock-exchange at $MOCK_HTTP is unreachable" >&2
  exit 1
}
wait_for_mock

post() {
  # POST JSON to mock-exchange; suppress body but bail on HTTP errors so a
  # bad shape is surfaced immediately.
  local payload="$1"
  curl -fsS -X POST "$MOCK_HTTP/" \
    -H 'content-type: application/json' \
    -d "$payload" >/dev/null
}

place_limit() {
  # $1 account  $2 side(Buy|Sell)  $3 price  $4 qty
  post "$(jq -nc --arg a "$1" --arg s "$2" --arg p "$3" --arg q "$4" --arg m "$MARKET" '{
    action: "place",
    data: {
      market: $m,
      order: {
        account: $a, side: $s,
        order_type: { Limit: { price: $p, tif: "gtc" } },
        quantity: $q, cloid: null
      }
    }
  }')"
}

place_market() {
  # $1 account  $2 side  $3 qty
  post "$(jq -nc --arg a "$1" --arg s "$2" --arg q "$3" --arg m "$MARKET" '{
    action: "place",
    data: {
      market: $m,
      order: {
        account: $a, side: $s,
        order_type: "Market",
        quantity: $q, cloid: null
      }
    }
  }')"
}

cancel_all() {
  # $1 account. The mock returns 404 when there are no orders to cancel —
  # that's expected for first-run accounts, so swallow stderr too.
  post "$(jq -nc --arg a "$1" '{ action: "cancelAll", data: { account: $a } }')" 2>/dev/null || true
}

set_balance() {
  # $1 account  $2 currency  $3 amount
  curl -fsS -X PUT "$MOCK_HTTP/balance/$2" \
    -H 'content-type: application/json' \
    -d "$(jq -nc --arg a "$1" --arg amt "$3" '{ account: $a, amount: $amt }')" >/dev/null
}

show_position() {
  # Scope to the target market so unrelated positions on the same account
  # don't muddle the output.
  curl -fsS "$TRADER_HTTP/state" | jq --arg acct "$ACCOUNT" --arg mkt "$MARKET" '
    .positions
    | to_entries
    | map(select(.key | contains($acct) and contains($mkt)))
    | if length == 0 then
        "FLAT — no open \($mkt) position on \($acct)"
      else map({
        key,
        size:  .value.size,
        entry: .value.entry_price,
        mark:  .value.mark_price,
        lev:   .value.leverage,
        liq:   .value.liquidation_price,
        upnl:  .value.unrealized_pnl
      })
      end
  '
}

section() { echo; echo "── $* ──"; }

section "1. reset trader collateral to $COLLATERAL USDC + fund maker"
set_balance "$ACCOUNT" "usdc" "$COLLATERAL"
set_balance "$MM"      "usdc" "1000000"
cancel_all  "$ACCOUNT"
cancel_all  "$MM"

section "2. plant tight maker quotes around mid 65,000"
place_limit "$MM" "bid"  "64999" "1"
place_limit "$MM" "ask" "65001" "1"

section "3. open leveraged long: buy $POSITION_SIZE BTC at market"
place_market "$ACCOUNT" "bid" "$POSITION_SIZE"
sleep 0.6
show_position

section "4. crash the book: pull quotes to 56,000 (well below liq)"
cancel_all "$MM"
# A 10-BTC sell at 56,000 sweeps every remaining bid above that level and
# rests the excess as the new best ask. Then a matching bid at 55,990
# pins the mid at ~55,995 — far below any healthy long's liquidation price.
place_limit "$MM" "ask" "56000" "10"
place_limit "$MM" "bid"  "55990" "10"

section "5. wait 2s for the periodic liquidation sweep (interval = 1s)"
sleep 2

section "6. position after sweep — expect FLAT"
show_position

section "done"
echo "If position is still open, the sweep didn't fire. Check:"
echo "  • mock-exchange logs (look for 'liquidation forced close')"
echo "  • mid actually dropped — \`curl $MOCK_HTTP/book/perp/btc/usdc | jq\`"
echo "  • trader is the in-process engine pulling from the mock-adapter;"
echo "    /state is sub-second behind the mock"
