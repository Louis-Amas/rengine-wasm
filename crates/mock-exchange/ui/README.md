# mock-exchange UI

A Bun + Next.js + React dashboard for the `mock-exchange` crate. Intentionally
separate from the top-level `ui/` (which is for the rengine trader) so they can
be reasoned about, versioned, and deployed independently.

## What it does

- **Live order book** (L2) via the mock WS feed, clickable to pre-fill price.
- **Your orders / balances / positions / trades** for any account the user
  types in (subscribes via `openOrders` / `balances` / `positions` / `trades`).
- **Place order** — builds the `OrderAction::Place` payload and sends it to
  `POST /`.
- **Admin controls** that hit mock-only endpoints: seed balance (`PUT /balance/{currency}`),
  set funding rate (`PUT /funding/{market_type}/{base}/{quote}`), apply a
  simulated HTTP+WS latency (`POST /latency`), kick all WS clients
  (`POST /reconnection`).

## Dev

**Cargo path:**

```bash
# in one shell, start the mock exchange on :9000 (HTTP) + :9001 (WS)
# It self-seeds balances + a two-sided book on first boot.
cargo run -p mock-exchange-bin

# in another shell
cd crates/mock-exchange/ui
bun install
cp .env.example .env.local
bun run dev                  # http://localhost:3100
```

**Docker path (one command, no setup):**

```bash
docker compose -f docker-compose.mock.yml up --build
```

Opens the UI at http://localhost:3100 with a pre-populated book and funded
account — you can place orders immediately.

Default ports:

- mock HTTP → `9000`
- mock WS → `9001`
- UI → `3100`

Override via `MOCK_HTTP_PORT` / `MOCK_WS_PORT` (bin) and
`MOCK_HTTP_URL` / `NEXT_PUBLIC_MOCK_WS_URL` (UI).

## Ports & CORS

The UI proxies all **HTTP** traffic through `/api/proxy/*` (server-side), so
CORS never becomes an issue for the request path. The **WebSocket** runs
directly from the browser to the mock, so the WS host must be reachable from
wherever the browser is running.

## E2E tests

Playwright drives the full stack — it spawns the Rust mock binary **and** a
Next.js dev server on isolated ports (19000/19001/3100) and exercises the UI
end-to-end: page load, WS connect, seeded book render, market switching,
place/cancel orders, cancel-all, admin balance/funding/latency/reconnect.

```bash
bun install
bun run test:e2e:install   # one-time: installs Chromium
bun run test:e2e           # headless
bun run test:e2e:ui        # interactive debugger
```

The config reuses existing dev servers if you already have them running
locally, so you can also iterate on a test against a long-lived stack.

## Production

```bash
bun run build
bun run start
```

Or use the repo-level `docker-compose.yml` which boots the mock exchange, the
trader, and both UIs together.
