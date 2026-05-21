#!/usr/bin/env bash
set -euo pipefail

# Usage:
#   ./strategies.sh add        <id> <wasm_file.cwasm> [config_toml_file]
#   ./strategies.sh add-source <id> <source_dir>      [config_toml_file]
#   ./strategies.sh execute    <wasm_file.cwasm>
#   ./strategies.sh toggle     <id> <true|false>
#
# `add` uploads a pre-compiled `.cwasm` (UI shows it as "binary-only" since
# there's no source to render). `add-source` ships the Cargo project to the
# trader's wasm-builder so the editor can later display + hot-reload it.
#
# Examples:
#   ./strategies.sh add        farb ./farb.cwasm
#   ./strategies.sh add-source aave_rebalance ./strategies/aave_rebalance ./aave.toml
#   ./strategies.sh execute    ./dummy.cwasm
#   ./strategies.sh toggle     farb false
#
# Override the trader root with `API_BASE=http://host:port`. Defaults to
# the local trader on `localhost:3000`. For prod the value is typically
# `http://rengine-finland-1:9023`.

# Backward-compat: a value ending in `/strategies` (the old default) is
# trimmed so old invocations keep working without edits.
API_BASE="${API_BASE:-http://localhost:3000}"
API_BASE="${API_BASE%/strategies}"

AUTO_DEPS=(
  rengine-types rengine-macros rengine-serde-utils
  strategy-api evm-multicall-api evm-logs-api evm-types
  borsh anyhow rust_decimal rust_decimal_macros
)

usage() {
  cat <<EOF
Usage:
  $0 add        <id> <wasm_file.cwasm> [config_toml_file]
  $0 add-source <id> <source_dir>      [config_toml_file]
  $0 execute    <wasm_file.cwasm>
  $0 toggle     <id> <true|false>
EOF
}

if [ $# -lt 1 ]; then
  usage
  exit 1
fi

read_config_toml() {
  local path="$1"
  if [ -z "$path" ]; then
    echo ""
    return
  fi
  if [ ! -f "$path" ]; then
    echo "Error: config file '$path' not found." >&2
    exit 1
  fi
  cat "$path"
}

extract_requested_deps() {
  local cargo_toml="$1"
  local block
  block=$(awk '
    /^\[dependencies\]/ {flag=1; next}
    /^\[/ && flag {flag=0}
    flag {print}
  ' "$cargo_toml")

  while IFS= read -r d; do
    [ -z "$d" ] && continue
    local skip=0
    local a
    for a in "${AUTO_DEPS[@]}"; do
      if [ "$d" = "$a" ]; then
        skip=1
        break
      fi
    done
    [ "$skip" -eq 0 ] && echo "$d"
  done < <(echo "$block" | grep -oE '^[a-zA-Z0-9_-]+' | sort -u)
}

CMD="$1"
shift

case "$CMD" in
add)
  if [ $# -lt 2 ]; then
    usage
    exit 1
  fi
  STRATEGY_ID="$1"
  WASM_FILE="$2"
  CONFIG_FILE="${3:-}"

  if [ ! -f "$WASM_FILE" ]; then
    echo "Error: File '$WASM_FILE' not found."
    exit 1
  fi
  CONFIG_TOML=$(read_config_toml "$CONFIG_FILE")

  echo "Adding strategy '$STRATEGY_ID' (binary)..."
  RESPONSE=$(
    base64 -i "$WASM_FILE" |
      tr -d '\n' |
      jq -Rs --arg config "$CONFIG_TOML" '{ wasm: ., config_toml: $config }' |
      curl -s -X POST "$API_BASE/strategies/$STRATEGY_ID" \
        -H "Content-Type: application/json" \
        -d @-
  )
  ;;

add-source)
  if [ $# -lt 2 ]; then
    usage
    exit 1
  fi
  STRATEGY_ID="$1"
  SRC_DIR="$2"
  CONFIG_FILE="${3:-}"

  if [ ! -d "$SRC_DIR" ]; then
    echo "Error: source dir '$SRC_DIR' not found."
    exit 1
  fi
  CARGO_TOML="$SRC_DIR/Cargo.toml"
  if [ ! -f "$CARGO_TOML" ]; then
    echo "Error: '$CARGO_TOML' not found."
    exit 1
  fi
  CONFIG_TOML=$(read_config_toml "$CONFIG_FILE")

  declare -a DEPS=()
  while IFS= read -r d; do
    [ -n "$d" ] && DEPS+=("$d")
  done < <(extract_requested_deps "$CARGO_TOML")

  FILES_JSON=$(
    cd "$SRC_DIR"
    find src -type f \( -name '*.rs' -o -name '*.toml' \) -print0 \
      | xargs -0 -I{} bash -c '
          path="$1"
          jq -n --arg p "$path" --rawfile c "$path" '\''{($p): $c}'\''
        ' _ {} \
      | jq -s 'add // {}'
  )
  DEPS_JSON=$(printf '%s\n' "${DEPS[@]+"${DEPS[@]}"}" | jq -R . | jq -s .)

  PAYLOAD=$(jq -n \
    --argjson files "$FILES_JSON" \
    --argjson deps "$DEPS_JSON" \
    --arg config "$CONFIG_TOML" \
    '{files: $files, dependencies: $deps, config_toml: $config}')

  echo "Adding strategy '$STRATEGY_ID' (source)..."
  echo "  deps: ${DEPS[*]:-<none>}"
  echo "  config: $([ -n "$CONFIG_FILE" ] && echo "$CONFIG_FILE" || echo '<empty>')"
  RESPONSE=$(
    curl -s -X POST "$API_BASE/components/strategies/$STRATEGY_ID/source" \
      -H "Content-Type: application/json" \
      --data-binary "$PAYLOAD"
  )
  ;;

execute)
  if [ $# -lt 1 ]; then
    usage
    exit 1
  fi
  WASM_FILE="$1"

  if [ ! -f "$WASM_FILE" ]; then
    echo "Error: File '$WASM_FILE' not found."
    exit 1
  fi

  echo "Executing strategy..."
  RESPONSE=$(
    base64 -i "$WASM_FILE" |
      tr -d '\n' |
      jq -Rs '{ wasm: . }' |
      curl -s -X POST "$API_BASE/strategies/execute" \
        -H "Content-Type: application/json" \
        -d @-
  )
  ;;

toggle)
  if [ $# -lt 2 ]; then
    usage
    exit 1
  fi
  STRATEGY_ID="$1"
  ENABLED="$2"

  echo "Toggling strategy '$STRATEGY_ID' to enabled=$ENABLED..."
  RESPONSE=$(
    jq -n --argjson enabled "$ENABLED" '{ enabled: $enabled }' |
      curl -s -X PUT "$API_BASE/strategies/$STRATEGY_ID/toggle" \
        -H "Content-Type: application/json" \
        -d @-
  )
  ;;

*)
  echo "Unknown command: $CMD"
  usage
  exit 1
  ;;
esac

echo "$RESPONSE" | jq . 2>/dev/null || echo "$RESPONSE"
