#!/usr/bin/env bash
set -euo pipefail

# Usage:
#   ./multicall.sh add <venue> <id> <wasm_file.cwasm> [config_toml_file]
#   ./multicall.sh remove <venue> <id>
#
# Example:
#   ./multicall.sh add hyperliquid eth_balances ./eth_balances.cwasm
#   ./multicall.sh add arbitrum aave_balance ./aave_balance_multicall.cwasm ./aave.toml
#   ./multicall.sh remove hyperliquid eth_balances
#
# The optional config_toml_file is sent verbatim to the engine as the
# multicall's `Config::default()` override. Empty file or absent arg →
# the plugin's defaults are used.

# API_BASE="http://10.0.0.2:3000/evm"
# Override with `API_BASE=http://host:port/evm scripts/multicall.sh ...`
# when targeting a remote trader (e.g. rengine-finland-1:9023/evm).
API_BASE="${API_BASE:-http://localhost:3000/evm}"

if [ $# -lt 1 ]; then
  echo "Usage:"
  echo "  $0 add <venue> <id> <wasm_file.cwasm>"
  echo "  $0 remove <venue> <id>"
  exit 1
fi

CMD="$1"
shift

case "$CMD" in
add)
  if [ $# -lt 3 ]; then
    echo "Usage: $0 add <venue> <id> <wasm_file.cwasm>"
    exit 1
  fi

  VENUE="$1"
  ID="$2"
  WASM_FILE="$3"
  CONFIG_FILE="${4:-}"

  if [ ! -f "$WASM_FILE" ]; then
    echo "Error: File '$WASM_FILE' not found."
    exit 1
  fi

  CONFIG_TOML=""
  if [ -n "$CONFIG_FILE" ]; then
    if [ ! -f "$CONFIG_FILE" ]; then
      echo "Error: Config file '$CONFIG_FILE' not found."
      exit 1
    fi
    CONFIG_TOML=$(cat "$CONFIG_FILE")
  fi

  echo "Adding multicall '$ID' for venue '$VENUE'..."
  RESPONSE=$(
    base64 -i "$WASM_FILE" |
      tr -d '\n' |
      jq -Rs --arg config "$CONFIG_TOML" '{ wasm: ., config_toml: $config }' |
      curl -s -X POST "$API_BASE/$VENUE/multicall/$ID" \
        -H "Content-Type: application/json" \
        -d @-
  )
  ;;

remove)
  if [ $# -lt 2 ]; then
    echo "Usage: $0 remove <venue> <id>"
    exit 1
  fi

  VENUE="$1"
  ID="$2"

  echo "Removing multicall '$ID' from venue '$VENUE'..."
  RESPONSE=$(
    curl -s -X DELETE "$API_BASE/$VENUE/multicall/$ID"
  )
  ;;

*)
  echo "Unknown command: $CMD"
  echo "Commands: add | remove"
  exit 1
  ;;
esac

# Print JSON response (fallback to raw if malformed)
echo "$RESPONSE" | jq . 2>/dev/null || echo "$RESPONSE"
