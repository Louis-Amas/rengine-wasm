#!/usr/bin/env bash
set -euo pipefail

# Build a transformer (via `make`) and POST its precompiled cwasm + TOML
# config to a running rengine trader.
#
# Usage:
#   ./deploy_transformer.sh <transformer_id> <config.toml> [api_base] [arch]
#
# Defaults:
#   api_base   http://localhost:3000/transformers
#   arch       x86         (one of: x86 | arm — matches the `make x86` / `make arm` targets)
#
# Examples:
#   # Deploy market_features to prod (rengine-finland-1, port 9023)
#   ./deploy_transformer.sh market_features ./market_features.prod.toml \
#       http://rengine-finland-1.tail904c2a.ts.net:9023/transformers
#
#   # Deploy to a local arm Mac trader for testing
#   ./deploy_transformer.sh market_features ./mf.toml \
#       http://localhost:3000/transformers arm

if [ $# -lt 2 ]; then
  echo "Usage: $0 <transformer_id> <config.toml> [api_base] [arch: x86|arm]"
  exit 1
fi

ID="$1"
CONFIG_TOML="$2"
API_BASE="${3:-http://localhost:3000/transformers}"
ARCH="${4:-x86}"

case "$ARCH" in
  x86) MAKE_TARGET=x86 ;;
  arm) MAKE_TARGET=arm ;;
  *)
    echo "Error: arch must be 'x86' or 'arm' (got '$ARCH')"
    exit 1
    ;;
esac

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
CRATE_DIR="$ROOT_DIR/transformers/$ID"
CWASM_FILE="$ROOT_DIR/transformers-wasm/$ID.cwasm"

if [ ! -f "$CRATE_DIR/Cargo.toml" ]; then
  echo "Error: no transformer crate at $CRATE_DIR"
  exit 1
fi
if [ ! -f "$CONFIG_TOML" ]; then
  echo "Error: config file '$CONFIG_TOML' not found"
  exit 1
fi

echo "==> make $MAKE_TARGET (builds all transformers + cwasm for $MAKE_TARGET)"
(cd "$ROOT_DIR" && make "$MAKE_TARGET")

if [ ! -f "$CWASM_FILE" ]; then
  echo "Error: expected cwasm at $CWASM_FILE but it does not exist"
  exit 1
fi

# Collect every file under the crate's `src/` so the deploy persists the
# real source alongside the wasm — that way `list_transformers` and
# `get_transformer_source` on the trader / MCP return the actual Rust
# code rather than nothing. Path keys are stored *relative to the crate
# root* (e.g. `src/lib.rs`) to match what the source-build endpoint
# stores.
SRC_DIR="$CRATE_DIR/src"
if [ ! -d "$SRC_DIR" ]; then
  echo "Error: no src/ directory at $SRC_DIR"
  exit 1
fi

# Build a JSON object `{ "src/foo.rs": "...", ... }` from every file in src/.
SRC_FILES_JSON=$(
  find "$SRC_DIR" -type f \( -name '*.rs' -o -name '*.toml' \) -print0 \
    | xargs -0 -I{} sh -c '
        abs="$1"
        # Strip the absolute SRC_DIR prefix, then prepend "src/" so keys
        # look like `src/lib.rs`, `src/state.rs` — portable across linux
        # and macOS (no realpath --relative-to).
        rel="src${abs#'"$SRC_DIR"'}"
        jq -n --arg k "$rel" --rawfile v "$abs" "{ (\$k): \$v }"
      ' _ {} \
    | jq -s 'add // {}'
)
DEPS_JSON='["borsh","rust_decimal","rust_decimal_macros","serde"]'

echo "==> POST $API_BASE/$ID  (cwasm + config_toml + source)"
TMP_B64=$(mktemp)
TMP_BODY=$(mktemp)
trap 'rm -f "$TMP_B64" "$TMP_BODY"' EXIT

base64 -i "$CWASM_FILE" | tr -d '\n' > "$TMP_B64"
jq -n \
   --rawfile wasm "$TMP_B64" \
   --rawfile config_toml "$CONFIG_TOML" \
   --argjson files "$SRC_FILES_JSON" \
   --argjson deps "$DEPS_JSON" \
   '{ wasm: $wasm,
      config_toml: $config_toml,
      source: { files: $files, dependencies: $deps } }' \
   > "$TMP_BODY"

RESPONSE=$(curl -s -X POST "$API_BASE/$ID" \
  -H "Content-Type: application/json" \
  --data-binary "@$TMP_BODY")

echo "$RESPONSE" | jq . 2>/dev/null || echo "$RESPONSE"
