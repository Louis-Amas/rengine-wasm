#!/usr/bin/env bash
# Build + deploy one or more stacks onto a bootstrapped host.
#
# For hosts already provisioned by `scripts/deploy_remote_build.sh`
# (docker installed, deploy key authorized, repo cloned at $REMOTE_DIR).
# This script skips all setup — it just fetches, resets, ensures the
# shared `rengine-net` network exists, and runs `docker compose up -d
# --build` for each requested stack.
#
# Stacks:
#   obs   — deploy/compose.observability.yml          (project: rengine-obs)
#   mock  — deploy/compose.mock.yml                   (project: rengine-mock)
#   prod  — deploy/compose.prod.yml                        (project: rengine)
#   all   — obs + mock + prod                         (in that order)
#
# Usage:
#   SSH_TARGET=root@rengine-finland-1 scripts/build_and_deploy.sh
#   SSH_TARGET=... scripts/build_and_deploy.sh mock         # only mock
#   SSH_TARGET=... scripts/build_and_deploy.sh feat/foo all # branch + all stacks
#   SSH_TARGET=... STACK=prod scripts/build_and_deploy.sh
#
# Branch resolution: positional arg #1 (if it looks like a branch) > $BRANCH > master.
# Stack resolution:  positional arg #2 > $STACK > "mock" (current default workload).

set -euo pipefail

SSH_TARGET="${SSH_TARGET:?set SSH_TARGET=user@host}"
REMOTE_DIR="${REMOTE_DIR:-/opt/rengine}"

# Positional args: [BRANCH] [STACK]. Both optional, either order tolerated
# only by convention; we keep it positional + env fallbacks to stay simple.
ARG1="${1:-}"
ARG2="${2:-}"
BRANCH="${ARG1:-${BRANCH:-master}}"
STACK="${ARG2:-${STACK:-mock}}"

# Validate STACK — supports compound `obs+mock`, `obs+mock+prod`, etc.
IFS=+ read -ra STACK_PARTS <<<"$STACK"
for s in "${STACK_PARTS[@]}"; do
  case "$s" in
    obs|mock|prod|all) ;;
    *) echo "unknown stack '$s' in STACK='${STACK}' — parts must be obs|mock|prod|all" >&2; exit 2 ;;
  esac
done

echo "==> ${SSH_TARGET}: deploying stack=${STACK} from branch=${BRANCH}"

ssh "$SSH_TARGET" \
  REMOTE_DIR="$REMOTE_DIR" \
  BRANCH="$BRANCH" \
  STACK="$STACK" \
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
git reset --hard --quiet "origin/$BRANCH"
echo "    HEAD: $(git rev-parse --short HEAD) — $(git log -1 --pretty=%s)"

# Shared network used by obs ↔ mock ↔ prod. `create … || true` keeps the
# script idempotent — the network only ever gets created once.
"${DOCKER[@]}" network create rengine-net >/dev/null 2>&1 || true

export DOCKER_BUILDKIT=1
export COMPOSE_DOCKER_CLI_BUILD=1

deploy_one() {
  local project="$1" file="$2"
  echo "    >>> ${project}: docker compose -f ${file} up -d --build"
  "${DOCKER[@]}" compose -p "$project" -f "$file" up -d --build
  "${DOCKER[@]}" compose -p "$project" -f "$file" ps
}

# Always bring obs up first when it's part of the request, so app-stack
# logs land in Loki from the moment those containers start.
IFS=+ read -ra STACK_PARTS <<<"$STACK"
for s in "${STACK_PARTS[@]}"; do
  case "$s" in
    obs)  deploy_one rengine-obs  deploy/compose.observability.yml ;;
    mock) deploy_one rengine-mock deploy/compose.mock.yml ;;
    prod) deploy_one rengine      deploy/compose.prod.yml ;;
    all)  deploy_one rengine-obs  deploy/compose.observability.yml
          deploy_one rengine-mock deploy/compose.mock.yml
          deploy_one rengine      deploy/compose.prod.yml ;;
  esac
done
REMOTE
