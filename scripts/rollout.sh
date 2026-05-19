#!/usr/bin/env bash
# One-liner rollout: pull latest master + rebuild + restart on
# rengine-finland-1. Thin wrapper around `scripts/build_and_deploy.sh`
# with the prod-host defaults baked in so you don't have to retype
# `SSH_TARGET=root@rengine-finland-1 ... master prod` every time.
#
# Usage:
#   scripts/rollout.sh                  # → master, prod stack
#   scripts/rollout.sh prod             # explicit stack
#   scripts/rollout.sh feat/foo prod    # branch + stack
#
# Override the host with SSH_TARGET=...  scripts/rollout.sh ...

set -euo pipefail

export SSH_TARGET="${SSH_TARGET:-root@rengine-finland-1}"

# Forward all positional args to build_and_deploy.sh — its arg parsing
# (BRANCH, STACK) is already exactly what we want here. Default to
# `master prod` when nothing's passed.
if [[ $# -eq 0 ]]; then
  set -- master prod
fi

exec "$(dirname "$0")/build_and_deploy.sh" "$@"
