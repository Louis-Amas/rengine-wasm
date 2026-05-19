#!/usr/bin/env bash
# Build + deploy a single branch onto a bootstrapped host.
#
# For hosts already provisioned by `scripts/deploy_remote_build.sh` (docker
# installed, deploy key authorized, repo cloned at $REMOTE_DIR). This
# script skips all setup — it just fetches, resets, and runs the compose
# up build loop.
#
# Usage:
#   SSH_TARGET=root@rengine-finland-1 scripts/build_and_deploy.sh
#   SSH_TARGET=root@rengine-finland-1 scripts/build_and_deploy.sh feat/foo
#   SSH_TARGET=root@... BRANCH=feat/foo scripts/build_and_deploy.sh
#
# Branch resolution order: positional arg > $BRANCH env > "master".

set -euo pipefail

SSH_TARGET="${SSH_TARGET:?set SSH_TARGET=user@host}"
REMOTE_DIR="${REMOTE_DIR:-/opt/rengine}"
COMPOSE_FILE="${COMPOSE_FILE:-docker-compose.mock.yml}"

# Positional CLI arg wins over env, which wins over the default. `master`
# is the safe default — we never want this script to silently deploy
# whatever the user happens to be on locally.
BRANCH="${1:-${BRANCH:-master}}"

echo "==> ${SSH_TARGET}: building + deploying ${BRANCH}"

ssh "$SSH_TARGET" \
  REMOTE_DIR="$REMOTE_DIR" \
  BRANCH="$BRANCH" \
  COMPOSE_FILE="$COMPOSE_FILE" \
  bash -s <<'REMOTE'
set -euo pipefail

if [[ "$(id -u)" == "0" ]]; then DOCKER=(docker); else DOCKER=(sudo -E docker); fi

if [[ ! -d "$REMOTE_DIR/.git" ]]; then
  echo "    ${REMOTE_DIR} isn't a git checkout yet — run scripts/deploy_remote_build.sh first" >&2
  exit 1
fi
if ! command -v docker >/dev/null 2>&1; then
  echo "    docker isn't installed on this host — run scripts/deploy_remote_build.sh first" >&2
  exit 1
fi

cd "$REMOTE_DIR"
echo "    git fetch + reset to origin/${BRANCH}"
git fetch --quiet origin "$BRANCH"
git checkout --quiet "$BRANCH"
# Hard reset because the trader writes /db at runtime; tracked files
# shouldn't drift, but if they do we want the remote copy to win.
git reset --hard --quiet "origin/$BRANCH"
echo "    HEAD: $(git rev-parse --short HEAD) — $(git log -1 --pretty=%s)"

export DOCKER_BUILDKIT=1
export COMPOSE_DOCKER_CLI_BUILD=1

echo "    docker compose up -d --build"
"${DOCKER[@]}" compose -f "$COMPOSE_FILE" up -d --build
"${DOCKER[@]}" compose -f "$COMPOSE_FILE" ps
REMOTE
