#!/usr/bin/env bash
set -euo pipefail

# Usage:
#   ./multicall.sh add        <venue> <id> <wasm_file.cwasm>  [config_toml_file]
#   ./multicall.sh add-source <venue> <id> <source_dir>       [config_toml_file]
#   ./multicall.sh remove     <venue> <id>
#
# `add` uploads a pre-compiled `.cwasm` (UI shows it as "binary-only" since
# there's no source to render). `add-source` ships the Cargo project to the
# trader's wasm-builder so the editor can later display + hot-reload it.
#
# Examples:
#   ./multicall.sh add        arbitrum aave_balance ./aave.cwasm ./aave.toml
#   ./multicall.sh add-source arbitrum aave_balance ./evm_multicalls/aave_balance_multicall ./aave.toml
#   ./multicall.sh remove     arbitrum aave_balance
#
# Override the trader root with `API_BASE=http://host:port`. Defaults to
# the local trader on `localhost:3000`. For prod the value is typically
# `http://rengine-finland-1:9023`.
#
# The optional config_toml_file is sent verbatim to the engine as the
# multicall's per-instance TOML. Empty file or absent arg → plugin
# `Config::default()`.

# Backward-compat: a value ending in `/evm` (the old default) is trimmed so
# old `API_BASE=http://host:port/evm` invocations keep working without edits.
API_BASE="${API_BASE:-http://localhost:3000}"
API_BASE="${API_BASE%/evm}"

# Auto-wired deps the wasm-builder injects regardless of the user list.
# Anything else in [dependencies] is sent as a requested_deps token.
#
# `rust_decimal` / `rust_decimal_macros` are intentionally NOT in this list:
# the wasm-builder only auto-includes `borsh` and `anyhow`. If you strip
# rust_decimal here it never reaches the generated Cargo.toml and any
# `use rust_decimal_macros::dec` fails to compile remotely.
AUTO_DEPS=(
  rengine-types rengine-macros rengine-serde-utils
  strategy-api evm-multicall-api evm-logs-api evm-types
  borsh anyhow
)

usage() {
  cat <<EOF
Usage:
  $0 add        <venue> <id> <wasm_file.cwasm> [config_toml_file]
  $0 add-source <venue> <id> <source_dir>      [config_toml_file]
  $0 remove     <venue> <id>
EOF
}

if [ $# -lt 1 ]; then
  usage
  exit 1
fi

# Read a TOML file (or empty string if path is empty). Aborts on missing file.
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

# Walk a Cargo project's `[dependencies]` block and emit each crate name on
# its own line, skipping anything the wasm-builder auto-wires.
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
  if [ $# -lt 3 ]; then
    usage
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
  CONFIG_TOML=$(read_config_toml "$CONFIG_FILE")

  echo "Adding multicall '$ID' for venue '$VENUE' (binary)..."
  RESPONSE=$(
    base64 -i "$WASM_FILE" |
      tr -d '\n' |
      jq -Rs --arg config "$CONFIG_TOML" '{ wasm: ., config_toml: $config }' |
      curl -s -X POST "$API_BASE/evm/$VENUE/multicall/$ID" \
        -H "Content-Type: application/json" \
        -d @-
  )
  ;;

add-source)
  if [ $# -lt 3 ]; then
    usage
    exit 1
  fi
  VENUE="$1"
  ID="$2"
  SRC_DIR="$3"
  CONFIG_FILE="${4:-}"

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

  # Collect deps from Cargo.toml minus the auto-wired ones.
  declare -a DEPS=()
  while IFS= read -r d; do
    [ -n "$d" ] && DEPS+=("$d")
  done < <(extract_requested_deps "$CARGO_TOML")

  # Pack every src/ file into a {path: content} map.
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

  echo "Adding multicall '$ID' for venue '$VENUE' (source)..."
  echo "  deps: ${DEPS[*]:-<none>}"
  echo "  config: $([ -n "$CONFIG_FILE" ] && echo "$CONFIG_FILE" || echo '<empty>')"
  RESPONSE=$(
    curl -s -X POST "$API_BASE/components/evm/$VENUE/multicalls/$ID/source" \
      -H "Content-Type: application/json" \
      --data-binary "$PAYLOAD"
  )
  ;;

remove)
  if [ $# -lt 2 ]; then
    usage
    exit 1
  fi
  VENUE="$1"
  ID="$2"

  echo "Removing multicall '$ID' from venue '$VENUE'..."
  RESPONSE=$(curl -s -X DELETE "$API_BASE/evm/$VENUE/multicall/$ID")
  ;;

*)
  echo "Unknown command: $CMD"
  usage
  exit 1
  ;;
esac

echo "$RESPONSE" | jq . 2>/dev/null || echo "$RESPONSE"
