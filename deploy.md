# Deployment

How the mock stack ships from a dev box to a remote server (e.g.
`rengine-finland-1`), and how to operate it day-to-day.

There are two paths:

1. **Git-based source deploy** (default): `scripts/deploy_remote_build.sh`
   clones this repo onto the server and builds images there. Used today
   because the existing `Dockerfile` builds for `BUILDPLATFORM`, so a
   cross-arch push from an Apple Silicon laptop to an amd64 server
   doesn't actually work without an amd64 CI runner.
2. **Registry-based pull deploy**: `scripts/build_and_push.sh` +
   `scripts/deploy_remote.sh` + `deploy/docker-compose.deploy.yml`. Builds
   four images and pushes them to ghcr.io; the server pulls + runs. Use
   this once you have an amd64 build box / CI runner.

---

## What gets deployed

`docker-compose.mock.yml` brings up nine services:

| Service            | Host port  | What it is                                                                |
| ------------------ | ---------- | ------------------------------------------------------------------------- |
| `mock-exchange`    | 9010 / 9011| In-process spot+perp venue (HTTP + WS), seeded order books                |
| `mock-exchange-ui` | 9012       | Next.js control UI for the mock                                           |
| `trader`           | 9013 / 9014| Rengine engine (HTTP API + MCP), configured via `config/mock.toml`        |
| `rengine-ui`       | 9015       | Rengine dashboard (incl. `/markets`)                                      |
| `wasm-builder`     | 9016       | On-demand Rust → WASM compile service                                     |
| `clickhouse`       | 9017 / 9018| Analytics store the trader offloads its DuckDB queue into                 |
| `grafana`          | 9019       | Dashboards (Markets/Trades/Indicators/Latencies/Counters) + Logs          |
| `loki`             | (internal) | Log store; queried by Grafana via compose DNS                             |
| `promtail`         | (internal) | Tails every container on the host via Docker SD, ships to Loki           |

---

## Prerequisites

On your dev box:

- SSH access to the target (`ssh user@host` must work).
- A working `git` checkout with `origin` pointing at GitHub.

On the target (the script handles all of this, but for context):

- Linux. Arch (`pacman`) and Debian/Ubuntu (`apt`) families are auto-detected.
- Tailscale up and joined to the tailnet (for the URLs at the end).

The repo is private, so the **server clones via a deploy key** that the
script generates on first run. You add the printed public key to GitHub
once (Settings → Deploy keys → Add).

---

## First-time setup (per host)

```sh
SSH_TARGET=root@rengine-finland-1 scripts/deploy_remote_build.sh
```

What runs, in order:

1. **OS detect + package install.** Arch → `pacman -S docker docker-compose
   docker-buildx git openssh`. Debian/Ubuntu → `get.docker.com` then
   `apt install docker-compose-plugin git openssh-client`. Idempotent.
2. **`systemctl enable --now docker`.**
3. **Generate `~/.ssh/id_ed25519`** (skipped if it already exists). Adds
   `github.com` to `known_hosts` via `ssh-keyscan`.
4. **Probe GitHub.** Runs `git ls-remote $GIT_URL HEAD` in `BatchMode=yes`.
   If it fails, prints the public key and the URL to add it as a
   read-only deploy key, then exits with code 2 so you can paste it and
   re-run.
5. **Clone or update.** If `$REMOTE_DIR/.git` exists, `git fetch && git
   reset --hard origin/$BRANCH`. Otherwise clone via a temp dir (handles
   pre-existing non-empty `$REMOTE_DIR` from earlier rsync attempts).
6. **`docker compose -f $COMPOSE_FILE up -d --build`.** First build is
   ~15-20 min on a fresh box (Rust + Next.js); subsequent builds reuse
   the BuildKit cache mounts and finish in seconds when nothing changed.
7. **Print Tailscale URLs.** Parses `tailscale status --json` for
   `Self.DNSName` (MagicDNS), falling back to v4 IP, falling back to
   `hostname`.

Env knobs: `SSH_TARGET`, `REMOTE_DIR` (default `/opt/rengine`),
`BRANCH` (default = current local branch), `GIT_URL` (default = `git
remote get-url origin`), `COMPOSE_FILE` (default `docker-compose.mock.yml`).

---

## Day-to-day redeploy

```sh
git push                                                            # whatever branch
SSH_TARGET=root@rengine-finland-1 scripts/build_and_deploy.sh       # → master, ~20-60s on cache hit
SSH_TARGET=root@rengine-finland-1 scripts/build_and_deploy.sh feat/foo
```

`build_and_deploy.sh` is the same loop *without* setup. It fails fast
with a clear message if the host hasn't been bootstrapped yet
(`/opt/rengine/.git` missing, or docker not on `$PATH`).

Branch resolution: positional CLI arg > `$BRANCH` env > **`master`**.
The default is hardcoded so this script never silently deploys whatever
branch you happen to be on locally — you have to opt in to anything else.

What it deploys: **exactly the commit at `origin/$BRANCH`** — never
local uncommitted state. After `git reset --hard`, `docker compose up
-d --build` rebuilds only the layers whose inputs changed. Editing
compose/grafana/loki/promtail configs re-creates the relevant
containers without re-compiling Rust.

---

## Logs (Grafana + Loki + Promtail)

Promtail uses Docker service discovery — no per-service config. Each
log line carries:

- `service` (e.g. `trader`) — from `com.docker.compose.service` label
- `container` (e.g. `rengine-trader-1`)
- `compose_project` (e.g. `rengine`)
- `stream` (`stdout` / `stderr`)

Grafana → Dashboards → `rengine` → **Logs** opens the unified view.

- Top panel: log rate per service.
- Bottom panel: live log stream (5s refresh, `Descending`).
- `service` dropdown: multi-select, defaults to All.
- `filter` textbox: regex applied as `|~ "$filter"`.

Ad-hoc queries: Grafana → Explore → datasource `Loki`. LogQL examples:

```logql
{service="trader"} |~ "ERROR"
{service=~"trader|mock-exchange"} | json | line_format "{{.level}} {{.msg}}"
sum by (service) (rate({compose_project="rengine"}[1m]))
```

Retention is 14d (`table_manager.retention_period: 336h` in
`deploy/loki/config.yml`), filesystem-backed in the `loki_data` volume.

### If the Loki datasource shows as "not found"

Grafana provisions datasources only on **startup**. When `up -d` only
sees a `depends_on` change (no env/volume diff), it won't recreate
Grafana, so the new datasource file isn't loaded. Fix:

```sh
ssh "$SSH_TARGET" 'cd /opt/rengine && docker compose -f docker-compose.mock.yml restart grafana'
```

You'll see `provisioning.datasources ... inserting datasource from configuration name=Loki uid=loki` in the Grafana logs.

---

## Registry workflow (for when you have an amd64 build box)

```sh
# 1. Build + push (defaults to ghcr.io/louis-amas, linux/amd64).
docker login ghcr.io -u <user>
PLATFORM=linux/amd64 scripts/build_and_push.sh

# 2. Server pulls + runs (uses deploy/docker-compose.deploy.yml).
SSH_TARGET=root@rengine-finland-1 scripts/deploy_remote.sh
```

`build_and_push.sh` creates a `docker-container` buildx builder
(`rengine-builder`) if missing, then pushes four images:

- `ghcr.io/louis-amas/rengine` — produces `/usr/local/bin/{trader,mock-exchange}`
- `ghcr.io/louis-amas/rengine-mock-ui`
- `ghcr.io/louis-amas/rengine-ui`
- `ghcr.io/louis-amas/rengine-wasm-builder`

Override registry + tag with env: `REGISTRY=ghcr.io/foo TAG=v0.3.2 scripts/build_and_push.sh`.

`deploy_remote.sh` rsyncs `config/` and `deploy/grafana/` to the host,
drops in `deploy/docker-compose.deploy.yml` as `docker-compose.yml`,
optionally logs into ghcr.io if `GHCR_USER`+`GHCR_TOKEN` are exported,
then `docker compose pull && up -d`.

### Cross-arch caveat

The `Dockerfile` uses `FROM --platform=$BUILDPLATFORM` for the Rust
builder, but the inner `cargo build` is not cross-compile-configured —
so on Apple Silicon a `--platform=linux/amd64` build produces an
`amd64`-tagged image containing arm64 binaries. Options:

- Build on an amd64 host (Linux desktop, GitHub Actions `ubuntu-latest`).
- Run the build under QEMU emulation (1-2 hours; remove the
  `--platform=$BUILDPLATFORM` line in `Dockerfile` so the Rust step
  runs in target arch).
- Skip the registry, use `deploy_remote_build.sh` (current default).

---

## Layout

```
docker-compose.mock.yml              # canonical dev + remote-build stack
deploy/
  docker-compose.deploy.yml          # server-side stack using registry refs
  grafana/
    provisioning/
      datasources/clickhouse.yaml
      datasources/loki.yaml          # NEW
      dashboards/dashboards.yaml
    dashboards/
      counters.json
      indicators.json
      latencies.json
      logs.json                      # NEW
      markets.json
      trades.json
  loki/config.yml                    # NEW — single-binary Loki, tsdb v13, 14d retention
  promtail/config.yml                # NEW — docker_sd_configs, json-file unwrap
scripts/
  build_and_push.sh                  # buildx → registry
  deploy_remote.sh                   # registry-pull-based remote deploy
  deploy_remote_build.sh             # git-clone-based remote deploy (bootstrap)
  build_and_deploy.sh                # lean git-pull-based redeploy (defaults to master)
```

---

## Operational notes

- **Volumes the script never touches.** `clickhouse_data`, `grafana_data`,
  `wasm-cache`, `loki_data` and (in the registry compose) `trader_db`
  are named volumes — `docker compose down` keeps them; `docker compose
  down -v` wipes them. Use the latter when changing Loki schema or
  ClickHouse DDL.
- **Inspecting a single service:** `docker compose -f
  docker-compose.mock.yml logs -f trader` from `/opt/rengine`. (Or just
  pick `service="trader"` in the Logs dashboard.)
- **Tailing on the server without Grafana:** `journalctl -u docker` is
  not where container logs live; use `docker logs <container>` or the
  json-file under `/var/lib/docker/containers/<id>/<id>-json.log`.
- **Hard reset:** `cd /opt/rengine && docker compose -f
  docker-compose.mock.yml down -v && docker system prune -af` then
  re-run `scripts/deploy_remote_build.sh` (or `scripts/build_and_deploy.sh`
  — both will rebuild from scratch since the cache is gone).
