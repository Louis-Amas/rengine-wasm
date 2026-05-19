#!/usr/bin/env bash
# Git-based remote deploy.
#
# First invocation:
#   - Installs docker + git on the host (idempotent, Arch- and Debian-aware).
#   - Generates an ed25519 SSH key in $HOME/.ssh/id_ed25519 if missing.
#   - Prints the public key + instructions and exits, so you can paste it
#     into GitHub as a deploy key (repo Settings → Deploy keys → Add).
#
# Subsequent invocations (once GitHub auth works):
#   - Clones (or `git fetch && git reset --hard origin/$BRANCH`) into
#     $REMOTE_DIR.
#   - `docker compose -f $COMPOSE_FILE up -d --build`.
#   - Prints the Tailscale URLs for the UIs.
#
# Usage:
#   SSH_TARGET=root@rengine-finland-1 scripts/deploy_remote_build.sh
#   SSH_TARGET=root@... BRANCH=master scripts/deploy_remote_build.sh
#
# Override GIT_URL if your repo lives elsewhere; default reads from `origin`.

set -euo pipefail

SSH_TARGET="${SSH_TARGET:?set SSH_TARGET=user@host}"
REMOTE_DIR="${REMOTE_DIR:-/opt/rengine}"
# Stack to bring up on first boot — `obs+mock` is the safe default
# (observability + the seeded mock venue). Use `STACK=all` to also bring
# prod up, or `STACK=obs` if you just want Grafana + Loki for now.
STACK="${STACK:-obs+mock}"

ROOT="$(cd "$(dirname "$0")/.." && pwd)"

GIT_URL="${GIT_URL:-$(cd "$ROOT" && git remote get-url origin)}"
BRANCH="${BRANCH:-$(cd "$ROOT" && git rev-parse --abbrev-ref HEAD)}"

echo "==> ${SSH_TARGET}: prepping host"
echo "    repo:   ${GIT_URL}"
echo "    branch: ${BRANCH}"
echo "    dir:    ${REMOTE_DIR}"

ssh "$SSH_TARGET" \
  REMOTE_DIR="$REMOTE_DIR" \
  GIT_URL="$GIT_URL" \
  BRANCH="$BRANCH" \
  STACK="$STACK" \
  bash -s <<'REMOTE'
set -euo pipefail

if [[ "$(id -u)" == "0" ]]; then
  DOCKER=(docker); SUDO=""
else
  DOCKER=(sudo -E docker); SUDO="sudo"
fi

# --- 1. Install docker + git ----------------------------------------------
distro=""
[[ -r /etc/os-release ]] && { . /etc/os-release; distro="${ID:-}"; }

ensure_pkgs_arch() {
  $SUDO pacman -Sy --noconfirm --needed "$@"
}
ensure_pkgs_debian() {
  $SUDO apt-get update -y
  $SUDO apt-get install -y "$@"
}

if ! command -v docker >/dev/null 2>&1; then
  echo "    installing docker (distro=${distro:-unknown})"
  case "$distro" in
    arch|manjaro|endeavouros) ensure_pkgs_arch docker docker-compose docker-buildx git openssh ;;
    *) curl -fsSL https://get.docker.com | $SUDO sh; ensure_pkgs_debian docker-compose-plugin git openssh-client ;;
  esac
fi
if ! command -v git >/dev/null 2>&1; then
  case "$distro" in
    arch|manjaro|endeavouros) ensure_pkgs_arch git openssh ;;
    *) ensure_pkgs_debian git openssh-client ;;
  esac
fi
$SUDO systemctl enable --now docker

# --- 2. Ensure deploy key + GitHub host trust ------------------------------
KEY="$HOME/.ssh/id_ed25519"
mkdir -p "$HOME/.ssh"
chmod 700 "$HOME/.ssh"
if [[ ! -f "$KEY" ]]; then
  echo "    generating ed25519 deploy key at $KEY"
  ssh-keygen -t ed25519 -N "" -C "$(hostname)-deploy" -f "$KEY" >/dev/null
fi
# Add github.com to known_hosts so non-interactive ssh doesn't prompt.
if ! grep -q "^github.com " "$HOME/.ssh/known_hosts" 2>/dev/null; then
  ssh-keyscan -t ed25519,rsa github.com 2>/dev/null >> "$HOME/.ssh/known_hosts"
fi

# --- 3. Test GitHub access. If it fails, surface the public key + exit ----
if ! GIT_SSH_COMMAND="ssh -o BatchMode=yes -o StrictHostKeyChecking=accept-new" \
     git ls-remote "$GIT_URL" HEAD >/dev/null 2>&1; then
  cat <<EOF

----------------------------------------------------------------------
This host can't pull from ${GIT_URL} yet.
Add the public key below to the repo as a Deploy Key:

  https://github.com/<owner>/<repo>/settings/keys/new
  (Title: $(hostname),  Allow write access: leave OFF)

------------------------ BEGIN DEPLOY KEY ------------------------
$(cat "${KEY}.pub")
------------------------- END DEPLOY KEY -------------------------

Then re-run this script — it'll pick up from clone/pull.
EOF
  exit 2
fi

# --- 4. Clone or update repo ----------------------------------------------
$SUDO mkdir -p "$REMOTE_DIR"
$SUDO chown -R "$(id -u):$(id -g)" "$REMOTE_DIR"

if [[ -d "$REMOTE_DIR/.git" ]]; then
  echo "    updating ${REMOTE_DIR} to ${BRANCH}"
  cd "$REMOTE_DIR"
  git fetch origin "$BRANCH"
  git checkout "$BRANCH"
  git reset --hard "origin/$BRANCH"
else
  # Non-empty but not a git repo (e.g. left over from a previous rsync-based
  # deploy attempt). Wipe contents in place — preserves $REMOTE_DIR's mount
  # point and any docker volumes named after it.
  if [[ -d "$REMOTE_DIR" && -n "$(ls -A "$REMOTE_DIR" 2>/dev/null)" ]]; then
    echo "    ${REMOTE_DIR} is non-empty and not a git repo — clearing it"
    find "$REMOTE_DIR" -mindepth 1 -maxdepth 1 -exec rm -rf {} +
  fi
  echo "    cloning ${GIT_URL} (branch ${BRANCH}) into ${REMOTE_DIR}"
  # `git clone` refuses to write into the current dir without --bare or a
  # trailing dot, so we clone into a temp location and move it. This avoids
  # ever passing a populated dir to `git clone`.
  tmp="$(mktemp -d)"
  git clone --branch "$BRANCH" "$GIT_URL" "$tmp/repo"
  shopt -s dotglob
  mv "$tmp/repo"/* "$REMOTE_DIR/"
  shopt -u dotglob
  rm -rf "$tmp"
fi

# --- 5. Build + start the requested stacks --------------------------------
cd "$REMOTE_DIR"
export DOCKER_BUILDKIT=1
export COMPOSE_DOCKER_CLI_BUILD=1

# Shared bridge network used by obs ↔ mock ↔ prod. Idempotent.
"${DOCKER[@]}" network create rengine-net >/dev/null 2>&1 || true

deploy_one() {
  local project="$1" file="$2"
  echo "    >>> ${project}: docker compose -f ${file} up -d --build"
  "${DOCKER[@]}" compose -p "$project" -f "$file" up -d --build
}

echo "    building + starting stack='${STACK}' (~15-20 min on first build)"
# Support compound forms with `+` so a single bootstrap brings up
# multiple stacks. The expected combinations are `obs+mock` (default),
# `obs+prod`, `obs+mock+prod`, plus the bare forms.
IFS=+ read -ra STACKS <<<"$STACK"
for s in "${STACKS[@]}"; do
  case "$s" in
    obs)  deploy_one rengine-obs  deploy/compose.observability.yml ;;
    mock) deploy_one rengine-mock deploy/compose.mock.yml ;;
    prod) deploy_one rengine      deploy/compose.prod.yml ;;
    all)  deploy_one rengine-obs  deploy/compose.observability.yml
          deploy_one rengine-mock deploy/compose.mock.yml
          deploy_one rengine      deploy/compose.prod.yml ;;
    *)    echo "unknown stack '$s' (expected obs, mock, prod, all)" >&2; exit 2 ;;
  esac
done

echo "    --- container status ---"
"${DOCKER[@]}" ps --format 'table {{.Names}}\t{{.Status}}\t{{.Ports}}'

# --- 6. Print Tailscale URLs ----------------------------------------------
TSIP="$(tailscale ip -4 2>/dev/null | head -1 || true)"
TSDNS=""
if command -v tailscale >/dev/null 2>&1; then
  # `tailscale status --json` pretty-prints with whitespace after the colon,
  # so the regex has to tolerate `"DNSName": "..."`. We also pull from the
  # Self block specifically (always the first DNSName in the output) and
  # strip the trailing dot from the FQDN.
  TSDNS="$(tailscale status --json 2>/dev/null \
    | grep -oE '"DNSName"[[:space:]]*:[[:space:]]*"[^"]+"' \
    | head -1 \
    | sed -E 's/.*"([^"]+)"$/\1/; s/\.$//' || true)"
fi
HOSTREF="${TSDNS:-${TSIP:-$(hostname)}}"

print_section() {
  local name="$1"; shift
  echo "  --- ${name} ---"
  for line in "$@"; do echo "    $line"; done
}

cat <<HEAD

==> Tailscale URLs:
HEAD

for s in "${STACKS[@]}"; do
  case "$s" in
    obs|all)
      print_section "Observability (project rengine-obs)" \
        "Grafana            : http://${HOSTREF}:9019   (admin / rengine)"
      ;;
  esac
  case "$s" in
    mock|all)
      print_section "Mock stack (project rengine-mock)" \
        "Mock exchange UI   : http://${HOSTREF}:9012" \
        "Mock exchange API  : http://${HOSTREF}:9010   (WS ws://${HOSTREF}:9011)" \
        "Rengine UI (mock)  : http://${HOSTREF}:9015" \
        "Trader HTTP API    : http://${HOSTREF}:9013" \
        "Trader MCP         : http://${HOSTREF}:9014"
      ;;
  esac
  case "$s" in
    prod|all)
      print_section "Prod stack (project rengine)" \
        "Rengine UI (prod)  : http://${HOSTREF}:9025" \
        "Trader HTTP API    : http://${HOSTREF}:9023" \
        "Trader MCP         : http://${HOSTREF}:9024"
      ;;
  esac
done
REMOTE
