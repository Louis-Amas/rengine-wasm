#!/usr/bin/env bash
# Re-deploy a component by source (vs raw .cwasm) so the UI editor can
# render its code instead of labelling it "binary-only". The wasm-builder
# recompiles from these files and the trader stores the JSON source blob
# alongside the freshly-built wasm.
#
# Usage:
#   ./upload_source.sh strategy   <id>          <source_dir> [config.toml]
#   ./upload_source.sh transformer <id>         <source_dir> [config.toml]
#   ./upload_source.sh multicall  <venue> <id>  <source_dir> [config.toml]
#   ./upload_source.sh evm_logs   <venue> <id>  <source_dir> [config.toml]
#
# `source_dir` is a Cargo project (must contain `Cargo.toml` + `src/`).
# Dependencies are parsed out of `[dependencies]` minus the auto-wired
# ones (rengine-types / strategy-api / evm-types / borsh / anyhow /
# rust_decimal / rust_decimal_macros / rengine-macros). Whitelist on the
# builder side enforces the rest.
#
# Override the trader URL with `API_BASE=http://host:port`.

set -euo pipefail

API_BASE="${API_BASE:-http://localhost:3000}"

if [ $# -lt 3 ]; then
  cat <<EOF
Usage:
  $0 strategy   <id>          <source_dir> [config.toml]
  $0 transformer <id>         <source_dir> [config.toml]
  $0 multicall  <venue> <id>  <source_dir> [config.toml]
  $0 evm_logs   <venue> <id>  <source_dir> [config.toml]
EOF
  exit 1
fi

TYPE="$1"; shift

case "$TYPE" in
  strategy|transformer)
    ID="$1"
    SRC_DIR="$2"
    CONFIG_FILE="${3:-}"
    if [ "$TYPE" = "strategy" ]; then
      URL="$API_BASE/components/strategies/$(printf '%s' "$ID" | jq -sRr @uri)/source"
    else
      URL="$API_BASE/components/transformers/$(printf '%s' "$ID" | jq -sRr @uri)/source"
    fi
    ;;
  multicall|evm_logs)
    VENUE="$1"
    ID="$2"
    SRC_DIR="$3"
    CONFIG_FILE="${4:-}"
    if [ "$TYPE" = "multicall" ]; then
      URL="$API_BASE/components/evm/$(printf '%s' "$VENUE" | jq -sRr @uri)/multicalls/$(printf '%s' "$ID" | jq -sRr @uri)/source"
    else
      URL="$API_BASE/components/evm/$(printf '%s' "$VENUE" | jq -sRr @uri)/logs/$(printf '%s' "$ID" | jq -sRr @uri)/source"
    fi
    ;;
  *)
    echo "Error: unknown component type '$TYPE'"
    exit 1
    ;;
esac

if [ ! -d "$SRC_DIR" ]; then
  echo "Error: source dir '$SRC_DIR' not found."
  exit 1
fi

# Auto-wired deps the wasm-builder injects regardless of the user list.
# Anything else in `[dependencies]` is sent as a `requested_deps` token.
AUTO_DEPS=(
  rengine-types rengine-macros
  strategy-api evm-multicall-api evm-logs-api evm-types
  borsh anyhow rust_decimal rust_decimal_macros
)

CARGO_TOML="$SRC_DIR/Cargo.toml"
if [ ! -f "$CARGO_TOML" ]; then
  echo "Error: $CARGO_TOML not found."
  exit 1
fi

# Extract user-requested deps from [dependencies]: take everything between
# `[dependencies]` and the next `[`-section header, then pull the bare crate
# name from each `crate = ...` / `crate.workspace = ...` line. Filter out
# auto-wired names so the builder doesn't reject them.
deps_block=$(awk '
  /^\[dependencies\]/ {flag=1; next}
  /^\[/ && flag {flag=0}
  flag {print}
' "$CARGO_TOML")

# shellcheck disable=SC2207  # word splitting is exactly what we want here
mapfile -t raw_deps < <(echo "$deps_block" | grep -oE '^[a-zA-Z0-9_-]+' | sort -u)

declare -a deps=()
for d in "${raw_deps[@]}"; do
  skip=0
  for a in "${AUTO_DEPS[@]}"; do
    if [ "$d" = "$a" ]; then skip=1; break; fi
  done
  [ "$skip" -eq 0 ] && deps+=("$d")
done

# Inline TOML config — empty string means "use plugin Config::default".
CONFIG_TOML=""
if [ -n "$CONFIG_FILE" ]; then
  if [ ! -f "$CONFIG_FILE" ]; then
    echo "Error: config file '$CONFIG_FILE' not found."
    exit 1
  fi
  CONFIG_TOML=$(cat "$CONFIG_FILE")
fi

# Collect every source file under src/ as a {path: content} map.
files_json=$(
  cd "$SRC_DIR"
  find src -type f \( -name '*.rs' -o -name '*.toml' \) -print0 \
    | xargs -0 -I{} bash -c '
        path="$1"
        jq -n --arg p "$path" --rawfile c "$path" '\''{($p): $c}'\''
      ' _ {} \
    | jq -s 'add // {}'
)

deps_json=$(printf '%s\n' "${deps[@]+"${deps[@]}"}" | jq -R . | jq -s .)

payload=$(jq -n \
  --argjson files "$files_json" \
  --argjson deps "$deps_json" \
  --arg config "$CONFIG_TOML" \
  '{files: $files, dependencies: $deps, config_toml: $config}')

echo "Uploading $TYPE source to $URL"
echo "  deps: ${deps[*]:-<none>}"
echo "  config: $([ -n "$CONFIG_FILE" ] && echo "$CONFIG_FILE" || echo '<empty>')"
echo

curl -sS -X POST "$URL" \
  -H "Content-Type: application/json" \
  --data-binary "$payload" \
  | jq . 2>/dev/null || true
