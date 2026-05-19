#!/usr/bin/env bash
# Restart running compose stacks on a deployed host without rebuilding.
#
# Use this when you just want fresh containers — e.g. after editing
# `/opt/rengine/config/config.toml` and you need the trader to re-read
# it. No `git pull`, no `--build`, so it's fast and won't surprise you
# with new code.
#
# Stacks:
#   obs   — deploy/compose.observability.yml          (project: rengine-obs)
#   mock  — deploy/compose.mock.yml                   (project: rengine-mock)
#   prod  — deploy/compose.prod.yml                        (project: rengine)
#   all   — obs + mock + prod                         (in that order)
#
# By default ("auto") the script restarts whichever stacks actually have
# running containers on the host; missing stacks are quietly skipped.
#
# Usage:
#   SSH_TARGET=root@rengine-finland-1 scripts/restart.sh                # auto
#   SSH_TARGET=root@rengine-finland-1 scripts/restart.sh prod           # only prod
#   SSH_TARGET=root@rengine-finland-1 scripts/restart.sh obs+prod       # subset
#   SSH_TARGET=root@rengine-finland-1 scripts/restart.sh all            # force all three

set -euo pipefail

SSH_TARGET="${SSH_TARGET:?set SSH_TARGET=user@host}"
REMOTE_DIR="${REMOTE_DIR:-/opt/rengine}"
STACK="${1:-${STACK:-auto}}"

# Validate STACK — supports compound `obs+mock`, `obs+mock+prod`, etc.
if [[ "$STACK" != "auto" ]]; then
  IFS=+ read -ra STACK_PARTS <<<"$STACK"
  for s in "${STACK_PARTS[@]}"; do
    case "$s" in
      obs|mock|prod|all) ;;
      *) echo "unknown stack '$s' in STACK='${STACK}' — parts must be obs|mock|prod|all" >&2; exit 2 ;;
    esac
  done
fi

echo "==> ${SSH_TARGET}: restarting stack=${STACK}"

ssh "$SSH_TARGET" \
  REMOTE_DIR="$REMOTE_DIR" \
  STACK="$STACK" \
  bash -s <<'REMOTE'
set -euo pipefail

if [[ "$(id -u)" == "0" ]]; then DOCKER=(docker); else DOCKER=(sudo -E docker); fi

if [[ ! -d "$REMOTE_DIR" ]]; then
  echo "    ${REMOTE_DIR} doesn't exist — has the host been bootstrapped?" >&2
  exit 1
fi
cd "$REMOTE_DIR"

restart_one() {
  local project="$1" file="$2"
  if [[ ! -f "$file" ]]; then
    echo "    --- ${project}: ${file} missing on this checkout; skip"
    return 0
  fi
  if "${DOCKER[@]}" compose -p "$project" -f "$file" ps -q | grep -q .; then
    echo "    >>> ${project}: docker compose restart"
    "${DOCKER[@]}" compose -p "$project" -f "$file" restart
    "${DOCKER[@]}" compose -p "$project" -f "$file" ps
  else
    echo "    --- ${project}: no containers running; skip"
  fi
}

# Always restart obs first when it's in the set, so app-stack containers
# come back up with loki already accepting their logs.
case "$STACK" in
  auto|all)
    restart_one rengine-obs  deploy/compose.observability.yml
    restart_one rengine-mock deploy/compose.mock.yml
    restart_one rengine      deploy/compose.prod.yml
    ;;
  *)
    IFS=+ read -ra STACK_PARTS <<<"$STACK"
    # Sort parts so obs always goes first if present.
    declare -A want=()
    for s in "${STACK_PARTS[@]}"; do want[$s]=1; done
    [[ -n "${want[obs]:-}"  ]] && restart_one rengine-obs  deploy/compose.observability.yml
    [[ -n "${want[mock]:-}" ]] && restart_one rengine-mock deploy/compose.mock.yml
    [[ -n "${want[prod]:-}" ]] && restart_one rengine      deploy/compose.prod.yml
    ;;
esac
REMOTE
