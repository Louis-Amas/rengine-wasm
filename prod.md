# Production stack quick reference

What ships, where it listens, and how to reach it over Tailscale.

Host: `rengine-finland-1.tail904c2a.ts.net` (substitute your own).

## URL map

| Stack         | Service              | Host port | Tailscale URL                                                       | Notes                                                |
| ------------- | -------------------- | --------- | ------------------------------------------------------------------- | ---------------------------------------------------- |
| **obs**       | Grafana              | 9019      | http://rengine-finland-1.tail904c2a.ts.net:9019                     | admin / rengine (override `GRAFANA_USER/PASSWORD`)   |
| **obs**       | Loki                 | —         | (container-only)                                                    | reachable as `loki:3100` on `rengine-net`            |
| **obs**       | Promtail             | —         | (container-only)                                                    | tails every container via Docker SD                  |
| **mock**      | Mock exchange UI     | 9012      | http://rengine-finland-1.tail904c2a.ts.net:9012                     | seeded books, two demo accounts                      |
| **mock**      | Mock exchange HTTP   | 9010      | http://rengine-finland-1.tail904c2a.ts.net:9010                     | REST API (`/list_markets`, `/orderbook`, `/orders`)  |
| **mock**      | Mock exchange WS     | 9011      | ws://rengine-finland-1.tail904c2a.ts.net:9011                       | `l2Book`, `trades`, `openOrders`, `balances`         |
| **mock**      | Trader HTTP          | 9013      | http://rengine-finland-1.tail904c2a.ts.net:9013                     | rengine engine REST API                              |
| **mock**      | Trader MCP           | 9014      | http://rengine-finland-1.tail904c2a.ts.net:9014                     | model context protocol endpoint                      |
| **mock**      | Rengine UI           | 9015      | http://rengine-finland-1.tail904c2a.ts.net:9015                     | strategy dashboard                                   |
| **mock**      | wasm-builder         | 9016      | http://rengine-finland-1.tail904c2a.ts.net:9016                     | on-demand Rust→WASM compile                          |
| **mock**      | ClickHouse HTTP      | 9017      | http://rengine-finland-1.tail904c2a.ts.net:9017                     | DB `rengine`, user/password `user/password`          |
| **mock**      | ClickHouse native    | 9018      | rengine-finland-1.tail904c2a.ts.net:9018                            | native TCP protocol                                  |
| **prod**      | Trader HTTP          | 9023      | http://rengine-finland-1.tail904c2a.ts.net:9023                     | uses `config/config.toml` (you supply)               |
| **prod**      | Trader MCP           | 9024      | http://rengine-finland-1.tail904c2a.ts.net:9024                     |                                                      |
| **prod**      | Rengine UI           | 9025      | http://rengine-finland-1.tail904c2a.ts.net:9025                     |                                                      |
| **prod**      | wasm-builder         | 9026      | http://rengine-finland-1.tail904c2a.ts.net:9026                     |                                                      |
| **prod**      | ClickHouse HTTP      | 9027      | http://rengine-finland-1.tail904c2a.ts.net:9027                     |                                                      |
| **prod**      | ClickHouse native    | 9028      | rengine-finland-1.tail904c2a.ts.net:9028                            |                                                      |

Port ranges are deliberate:

- `9010-9019` — mock
- `9020-9029` — prod
- `9019` is observability (Grafana) and is allocated under the mock range
  because the obs stack is conceptually shared, not owned by either side.

## Compose projects

| Project        | Compose file                          | What it runs                                                  |
| -------------- | ------------------------------------- | ------------------------------------------------------------- |
| `rengine-obs`  | `deploy/compose.observability.yml`    | grafana, loki, promtail                                       |
| `rengine-mock` | `deploy/compose.mock.yml`             | mock-exchange + UI, trader, ui, wasm-builder, clickhouse      |
| `rengine`      | `deploy/compose.prod.yml`             | trader, ui, wasm-builder, clickhouse                          |

All three projects join the **external** `rengine-net` bridge network so
the observability Grafana can reach `clickhouse-mock` and `clickhouse-prod`
by alias. Promtail uses the host docker socket, so it labels logs
automatically with `compose_project` (the values above).

## Grafana folders

Grafana auto-loads two dashboard folders from
`deploy/grafana/dashboards/`:

- **rengine** → mounts dashboards that query the `clickhouse` (prod)
  datasource. Logs dashboard filters `compose_project="rengine"`.
- **rengine-mock** → mirror set targeting the `clickhouse-mock`
  datasource. Logs dashboard filters `compose_project="rengine-mock"`.

Same six dashboards in each folder: Markets, Trades, Indicators,
Latencies, Counters, Logs.

## Deploy commands

```sh
# Bootstrap a fresh host (installs docker, generates deploy key, clones repo)
SSH_TARGET=root@rengine-finland-1 scripts/deploy_remote_build.sh

# Day-to-day redeploy (skips bootstrap; default branch = master)
SSH_TARGET=root@rengine-finland-1 scripts/build_and_deploy.sh           # → mock stack
SSH_TARGET=root@rengine-finland-1 scripts/build_and_deploy.sh master obs
SSH_TARGET=root@rengine-finland-1 scripts/build_and_deploy.sh feat/foo prod
SSH_TARGET=root@rengine-finland-1 scripts/build_and_deploy.sh master all   # obs + mock + prod
```

The full deployment guide (bootstrap details, registry workflow, log
configuration, troubleshooting) is in [`deploy.md`](deploy.md).
