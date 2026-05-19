# Deployment

How the rengine stack ships from a dev box to a remote server (e.g.
`rengine-finland-1`), and how to operate it day-to-day. For the
URL/port table see [`prod.md`](prod.md).

## Stack model

Three compose files, three compose projects, one shared bridge network:

| Project        | Compose file                          | Role                                                          |
| -------------- | ------------------------------------- | ------------------------------------------------------------- |
| `rengine-obs`  | `deploy/compose.observability.yml`    | Grafana + Loki + Promtail (shared by mock and prod)           |
| `rengine-mock` | `deploy/compose.mock.yml`             | Mock venue + trader on ports `9010-9018`                      |
| `rengine`      | `deploy/compose.prod.yml`             | Production trader on ports `9023-9028`                        |

The mock and prod stacks each run their own ClickHouse and join the
external `rengine-net` bridge with aliases `clickhouse-mock` /
`clickhouse-prod` — so the single observability Grafana resolves both
via its two ClickHouse datasources. Promtail discovers containers via
the host docker socket, labels logs with their `compose_project`, and
ships everything to Loki.

## Two deploy paths

1. **Source deploy (default).** `scripts/deploy_remote_build.sh` /
   `scripts/build_and_deploy.sh` clone the repo onto the server and
   `docker compose up -d --build` in place. Used today because the
   `Dockerfile` doesn't true-cross-compile, so a `linux/amd64` build on
   Apple Silicon doesn't work without an amd64 CI runner.
2. **Registry deploy.** `scripts/build_and_push.sh` builds + pushes
   images to `ghcr.io/louis-amas`. The server pulls them. Use this once
   you have an amd64 build host or CI runner. (Compose file in `deploy/`
   needs minor tweaks to reference image tags instead of `build:` —
   adapt `compose.prod.yml` when you go this route.)

---

## Prerequisites

On your dev box:

- SSH access to the target (`ssh user@host` must work).
- A working `git` checkout with `origin` pointing at GitHub.

On the target (the script handles these, but for context):

- Linux. Arch (`pacman`) and Debian/Ubuntu (`apt`) families are auto-detected.
- Tailscale up and joined to the tailnet (for the URLs at the end).

The repo is private, so the **server clones via a deploy key** that the
script generates on first run. You add the printed public key to GitHub
once (Settings → Deploy keys → Add).

---

## Running locally

Same compose files work on your laptop — the scripts are just SSH
wrappers. Each stack is its own project, all attached to the external
`rengine-net` bridge.

```sh
# 1. Create the shared network once (idempotent).
docker network create rengine-net 2>/dev/null || true

# 2a. Just the mock stack (covers most strategy work — no obs).
docker compose -p rengine-mock -f deploy/compose.mock.yml up -d --build
# UIs at: http://localhost:9012 (mock UI), http://localhost:9015 (rengine UI)

# 2b. Mock + Grafana/Loki/Promtail (recommended — get the dashboards).
docker compose -p rengine-obs  -f deploy/compose.observability.yml up -d
docker compose -p rengine-mock -f deploy/compose.mock.yml         up -d --build
# Add: http://localhost:9019 (grafana, admin / rengine)

# 2c. Mock + prod side by side (prod expects you've supplied
#     `config/config.toml` and any keys/secrets it points to).
docker compose -p rengine-obs  -f deploy/compose.observability.yml up -d
docker compose -p rengine-mock -f deploy/compose.mock.yml         up -d --build
docker compose -p rengine      -f deploy/compose.prod.yml         up -d --build
# Prod UI at http://localhost:9025; mock + obs URLs as above.
```

Stop a stack: `docker compose -p <project> -f <file> down`
(append `-v` to drop the project's volumes too).

Tail logs for one service across the host:
`docker compose -p rengine-mock -f deploy/compose.mock.yml logs -f trader`.

---

## First-time setup (per host)

```sh
SSH_TARGET=root@rengine-finland-1 scripts/deploy_remote_build.sh
# default STACK=obs+mock — brings up observability + the mock venue.
SSH_TARGET=root@rengine-finland-1 STACK=obs+mock+prod scripts/deploy_remote_build.sh
```

What runs, in order:

1. **OS detect + package install.** Arch → `pacman -S docker
   docker-compose docker-buildx git openssh`. Debian/Ubuntu →
   `get.docker.com` then `apt install docker-compose-plugin git
   openssh-client`. Idempotent.
2. **`systemctl enable --now docker`.**
3. **Generate `~/.ssh/id_ed25519`** if missing. Adds `github.com` to
   `known_hosts` via `ssh-keyscan`.
4. **Probe GitHub.** If `git ls-remote` fails, prints the public key
   plus the deploy-key URL and exits 2 so you can paste it and re-run.
5. **Clone or update.** If `$REMOTE_DIR/.git` exists, `git fetch && git
   reset --hard origin/$BRANCH`. Otherwise clone via a temp dir
   (handles pre-existing non-empty `$REMOTE_DIR`).
6. **`docker network create rengine-net`** (idempotent).
7. **For each stack in `$STACK`**, runs `docker compose -p <project>
   -f deploy/compose.<stack>.yml up -d --build`. First build is
   ~15-20 min on a fresh box (Rust + Next.js); after that the BuildKit
   cache mounts make iteration fast.
8. **Print Tailscale URLs** scoped to whichever stacks were brought up.

Env knobs: `SSH_TARGET`, `REMOTE_DIR` (default `/opt/rengine`),
`BRANCH` (default = current local branch), `GIT_URL` (default = `git
remote get-url origin`), `STACK` (default `obs+mock`; supports `obs`,
`mock`, `prod`, `all`, or any `+`-joined combo).

---

## Day-to-day redeploy

```sh
git push                                                                   # whatever branch

# Default: master, mock stack only
SSH_TARGET=root@rengine-finland-1 scripts/build_and_deploy.sh

# Other stacks
SSH_TARGET=root@rengine-finland-1 scripts/build_and_deploy.sh master obs
SSH_TARGET=root@rengine-finland-1 scripts/build_and_deploy.sh master prod
SSH_TARGET=root@rengine-finland-1 scripts/build_and_deploy.sh feat/foo all

# Env-style
SSH_TARGET=root@rengine-finland-1 STACK=prod scripts/build_and_deploy.sh
```

`build_and_deploy.sh` is the same loop *without* the bootstrap. It
fails fast with a clear message if the host hasn't been provisioned
(`/opt/rengine/.git` missing, or docker not on `$PATH`).

Resolution order: positional arg #1 > `$BRANCH` env > **`master`**;
positional arg #2 > `$STACK` env > **`mock`**. The hardcoded defaults
keep the script from silently deploying whatever branch you happen to
be on locally — you have to opt in to anything else.

What it deploys: **exactly the commit at `origin/$BRANCH`** — never
local uncommitted state. After `git reset --hard`, `docker compose up
-d --build` rebuilds only the layers whose inputs changed. Editing
compose / grafana / loki / promtail configs re-creates the relevant
containers without re-compiling Rust.

---

## Logs (Grafana + Loki + Promtail)

Promtail uses Docker service discovery — no per-service config. Each
log line carries:

- `service` (e.g. `trader`) — from `com.docker.compose.service` label
- `container` (e.g. `rengine-mock-trader-1`)
- `compose_project` (e.g. `rengine-mock`, `rengine`, `rengine-obs`)
- `stream` (`stdout` / `stderr`)

In Grafana, the **rengine** and **rengine-mock** folders each contain
a `Logs` dashboard pre-filtered for the matching `compose_project`.

- Top panel: log rate per service.
- Bottom panel: live log stream (5s refresh).
- `service` dropdown: multi-select, defaults to All.
- `filter` textbox: regex applied as `|~ "$filter"`.

Ad-hoc queries: Grafana → Explore → datasource `Loki`. LogQL examples:

```logql
{compose_project="rengine-mock", service="trader"} |~ "ERROR"
{service=~"trader|mock-exchange"} | json | line_format "{{.level}} {{.msg}}"
sum by (service) (rate({compose_project="rengine"}[1m]))
```

Retention is 14d (`table_manager.retention_period: 336h` in
`deploy/loki/config.yml`), filesystem-backed in the `loki_data` volume.

### If the Loki datasource shows as "not found"

Grafana provisions datasources only on **startup**. When `up -d` only
sees a `depends_on` change (no env/volume diff), it won't recreate
Grafana. Fix:

```sh
ssh "$SSH_TARGET" 'cd /opt/rengine && docker compose -p rengine-obs -f deploy/compose.observability.yml restart grafana'
```

---

## Layout

```
deploy.md                              # this file
prod.md                                # URL/port table + quick reference
deploy/
  Dockerfile                           # main Rust+UI multi-stage build
  compose.mock.yml                     # mock venue + trader (project: rengine-mock)
  compose.prod.yml                     # prod trader        (project: rengine)
  compose.observability.yml            # grafana/loki/promtail (project: rengine-obs)
  grafana/
    provisioning/
      datasources/clickhouse.yaml      # two CH datasources (prod + mock)
      datasources/loki.yaml
      dashboards/dashboards.yaml       # foldersFromFilesStructure: true
    dashboards/
      rengine/                         # 6 dashboards targeting CH (prod)
      rengine-mock/                    # 6 dashboards targeting CH (mock)
  loki/config.yml                      # single-binary Loki, tsdb v13, 14d retention
  promtail/config.yml                  # docker_sd_configs, json-file unwrap
scripts/
  build_and_push.sh                    # buildx → registry (for amd64 CI)
  deploy_remote.sh                     # registry-pull remote deploy
  deploy_remote_build.sh               # git-clone bootstrap deploy
  build_and_deploy.sh                  # lean git-pull redeploy (defaults to master, mock)
```

---

## Operational notes

- **Volumes the script never touches.** `clickhouse_data`,
  `grafana_data`, `wasm-cache`, `loki_data` are named volumes scoped to
  their compose project. `docker compose -p <project> down` keeps them;
  `down -v` wipes them. Use the latter when you change Loki schema or
  reseed ClickHouse.
- **Inspecting a single service:** `docker compose -p rengine-mock -f
  deploy/compose.mock.yml logs -f trader` from `/opt/rengine`. Or pick
  `service="trader"` in the Logs dashboard.
- **Tailing on the server without Grafana:** container logs live under
  `/var/lib/docker/containers/<id>/<id>-json.log`, or use `docker logs
  <container>`.
- **Hard reset for a stack:** `docker compose -p <project> -f
  deploy/compose.<stack>.yml down -v && docker system prune -af`, then
  re-run `scripts/build_and_deploy.sh master <stack>`.
- **Network state:** the shared bridge is `docker network ls | grep
  rengine-net`. The bootstrap script creates it idempotently; if you
  ever wipe it, all three stacks need a `docker compose up -d` to
  reattach.
