#!/usr/bin/env bash
# Bootstrap a remote host and bring up the mock stack via Docker Compose.
#
# Assumes:
#   - You can `ssh "$SSH_TARGET"` as a user with sudo (or as root).
#   - Images have already been built + pushed via `scripts/build_and_push.sh`
#     to ${REGISTRY}/...:${TAG}.
#   - The host can pull from that registry. For ghcr.io private images,
#     export GHCR_USER + GHCR_TOKEN locally and they will be forwarded.
#
# Usage:
#   SSH_TARGET=root@rengine-finland-1 scripts/deploy_remote.sh
#   SSH_TARGET=root@rengine-finland-1 TAG=v0.3.2 scripts/deploy_remote.sh
#
# What it does on the remote host:
#   1. Installs Docker Engine + the compose plugin (idempotent).
#   2. Logs in to ghcr.io if GHCR_USER + GHCR_TOKEN are provided.
#   3. Rsyncs `config/` and `deploy/grafana/` and the deploy compose file
#      into /opt/rengine.
#   4. `docker compose pull && docker compose up -d`.
#   5. Prints the Tailscale URLs for the mock UI and trader UI.

set -euo pipefail

SSH_TARGET="${SSH_TARGET:?set SSH_TARGET=user@host}"
REGISTRY="${REGISTRY:-ghcr.io/louis-amas}"
TAG="${TAG:-latest}"
REMOTE_DIR="${REMOTE_DIR:-/opt/rengine}"

ROOT="$(cd "$(dirname "$0")/.." && pwd)"

# Single source of truth for the remote bootstrap script. Heredoc is sent
# over stdin so the remote shell evaluates it with the env we forward.
remote_bootstrap() {
  ssh "$SSH_TARGET" \
    REGISTRY="$REGISTRY" \
    TAG="$TAG" \
    REMOTE_DIR="$REMOTE_DIR" \
    GHCR_USER="${GHCR_USER:-}" \
    GHCR_TOKEN="${GHCR_TOKEN:-}" \
    bash -s <<'REMOTE'
set -euo pipefail

SUDO=""
if [[ "$(id -u)" != "0" ]]; then
  SUDO="sudo"
fi

# 1. Install docker engine + compose plugin if missing.
if ! command -v docker >/dev/null 2>&1; then
  echo "==> installing docker"
  # Convenience installer; fine for a single-host trading box.
  curl -fsSL https://get.docker.com | $SUDO sh
fi
if ! docker compose version >/dev/null 2>&1; then
  echo "==> installing docker compose plugin"
  $SUDO apt-get update -y
  $SUDO apt-get install -y docker-compose-plugin
fi
$SUDO systemctl enable --now docker

# 2. Optional ghcr.io login.
if [[ -n "${GHCR_USER:-}" && -n "${GHCR_TOKEN:-}" ]]; then
  echo "==> docker login ghcr.io"
  echo "$GHCR_TOKEN" | $SUDO docker login ghcr.io -u "$GHCR_USER" --password-stdin
fi

$SUDO mkdir -p "$REMOTE_DIR"
$SUDO chown "$(id -u):$(id -g)" "$REMOTE_DIR"

# 3. Print tailscale host info for the final URLs.
if command -v tailscale >/dev/null 2>&1; then
  echo "==> tailscale status:"
  tailscale status --self=true --peers=false 2>/dev/null || true
  echo "==> tailscale IPv4: $(tailscale ip -4 2>/dev/null | head -1)"
fi
REMOTE
}

echo "==> bootstrapping ${SSH_TARGET}"
remote_bootstrap

echo "==> syncing config + compose file to ${SSH_TARGET}:${REMOTE_DIR}"
# Trailing slash on sources matters for rsync — it copies *contents* into
# the named subdir on the remote rather than nesting.
rsync -az --delete \
  "$ROOT/config/" "$SSH_TARGET:$REMOTE_DIR/config/"
rsync -az --delete \
  "$ROOT/deploy/grafana/" "$SSH_TARGET:$REMOTE_DIR/deploy/grafana/"
rsync -az \
  "$ROOT/deploy/docker-compose.deploy.yml" "$SSH_TARGET:$REMOTE_DIR/docker-compose.yml"

echo "==> pulling images + starting stack"
ssh "$SSH_TARGET" \
  REGISTRY="$REGISTRY" TAG="$TAG" REMOTE_DIR="$REMOTE_DIR" \
  bash -s <<'REMOTE'
set -euo pipefail
SUDO=""; [[ "$(id -u)" != "0" ]] && SUDO="sudo"
cd "$REMOTE_DIR"

export REGISTRY TAG
$SUDO -E docker compose pull
$SUDO -E docker compose up -d
$SUDO docker compose ps

echo
echo "==> Tailscale URLs:"
HOST="$(hostname)"
TSIP="$(tailscale ip -4 2>/dev/null | head -1 || true)"
TSDNS=""
if command -v tailscale >/dev/null 2>&1; then
  # MagicDNS name (e.g. rengine-finland-1.tailnet-xxxx.ts.net) when available.
  TSDNS="$(tailscale status --json 2>/dev/null \
    | grep -o '"DNSName":"[^"]*"' | head -1 \
    | sed 's/.*"DNSName":"\([^"]*\)".*/\1/' \
    | sed 's/\.$//' || true)"
fi
HOSTREF="${TSDNS:-${TSIP:-$HOST}}"
cat <<EOF
  Mock exchange UI : http://${HOSTREF}:9012
  Mock exchange API: http://${HOSTREF}:9010   (WS ws://${HOSTREF}:9011)
  Rengine UI       : http://${HOSTREF}:9015
  Trader HTTP API  : http://${HOSTREF}:9013
  Trader MCP       : http://${HOSTREF}:9014
  Grafana          : http://${HOSTREF}:9019
EOF
REMOTE

echo "==> done."
