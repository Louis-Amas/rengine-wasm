#!/usr/bin/env bash
# Build + push the four images that make up `docker-compose.mock.yml` to a
# registry. The server-side `docker-compose.deploy.yml` references these
# images by tag so the remote host never builds anything — it just pulls.
#
# Usage:
#   scripts/build_and_push.sh                  # builds + pushes :latest
#   TAG=v0.3.2 scripts/build_and_push.sh       # custom tag
#   REGISTRY=ghcr.io/foo TAG=dev scripts/build_and_push.sh
#   PLATFORM=linux/amd64,linux/arm64 scripts/build_and_push.sh   # multi-arch
#   PUSH=0 scripts/build_and_push.sh           # build only, no push
#
# Requires `docker buildx` (Docker Desktop ships it). For ghcr.io push, log
# in first with: echo "$GHCR_TOKEN" | docker login ghcr.io -u <user> --password-stdin

set -euo pipefail

REGISTRY="${REGISTRY:-ghcr.io/louis-amas}"
TAG="${TAG:-latest}"
PLATFORM="${PLATFORM:-linux/amd64}"
PUSH="${PUSH:-1}"

# Resolve repo root regardless of where the script is invoked from.
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

# `--load` on buildx only works for single-platform builds; `--push` is the
# right action when targeting a registry. Pick one based on PUSH.
if [[ "$PUSH" == "1" ]]; then
  OUT_FLAG="--push"
else
  # Multi-arch local builds aren't loadable into the docker daemon; require
  # single-platform when PUSH=0 so the resulting images are actually usable.
  if [[ "$PLATFORM" == *,* ]]; then
    echo "PUSH=0 requires a single PLATFORM (got: $PLATFORM)" >&2
    exit 1
  fi
  OUT_FLAG="--load"
fi

# Ensure a buildx builder exists. The default `docker` driver can't build
# multi-arch or use `--push`, so we create a `docker-container` builder.
if ! docker buildx inspect rengine-builder >/dev/null 2>&1; then
  echo "==> creating buildx builder 'rengine-builder'"
  docker buildx create --name rengine-builder --driver docker-container --bootstrap >/dev/null
fi
docker buildx use rengine-builder

build() {
  local name="$1" context="$2" dockerfile="$3"; shift 3
  local image="${REGISTRY}/${name}:${TAG}"
  echo "==> building ${image}  (context=${context}, platform=${PLATFORM})"
  docker buildx build \
    --platform "$PLATFORM" \
    -t "$image" \
    -f "$dockerfile" \
    "$@" \
    $OUT_FLAG \
    "$context"
}

# 1. Main `rengine` image — produces /usr/local/bin/{trader,mock-exchange}.
build rengine . Dockerfile

# 2. Mock-exchange Next.js UI.
#    WS / HTTP URLs are resolved at runtime from the browser's
#    `window.location.hostname`, so no build arg is needed for the common
#    case. Override `MOCK_PUBLIC_WS_URL` / `MOCK_PUBLIC_HTTP_URL` only if
#    the WS / HTTP services live on a host different from the UI itself.
MOCK_PUBLIC_WS_URL="${MOCK_PUBLIC_WS_URL:-}"
MOCK_PUBLIC_HTTP_URL="${MOCK_PUBLIC_HTTP_URL:-}"
build rengine-mock-ui ./crates/mock-exchange/ui ./crates/mock-exchange/ui/Dockerfile \
  --build-arg "NEXT_PUBLIC_MOCK_WS_URL=${MOCK_PUBLIC_WS_URL}" \
  --build-arg "NEXT_PUBLIC_MOCK_HTTP_URL=${MOCK_PUBLIC_HTTP_URL}"

# 3. Rengine Next.js UI.
RENGINE_PUBLIC_AGENTIC_URL="${RENGINE_PUBLIC_AGENTIC_URL:-}"
build rengine-ui ./ui ./ui/Dockerfile \
  --build-arg "NEXT_PUBLIC_AGENTIC_URL=${RENGINE_PUBLIC_AGENTIC_URL}"

# 4. wasm-builder service.
build rengine-wasm-builder . services/wasm-builder/Dockerfile

echo
echo "Done. Images:"
echo "  ${REGISTRY}/rengine:${TAG}"
echo "  ${REGISTRY}/rengine-mock-ui:${TAG}"
echo "  ${REGISTRY}/rengine-ui:${TAG}"
echo "  ${REGISTRY}/rengine-wasm-builder:${TAG}"
