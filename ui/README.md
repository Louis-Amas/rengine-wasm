# rengine UI

Next.js (App Router) + React 19 + Tailwind dashboard for the rengine trading
engine. Replaces the single-file `crates/api/static/index.html`.

## Stack

- **Runtime:** Bun
- **Framework:** Next.js 15 (React 19, App Router)
- **Styling:** Tailwind CSS
- **Data:** SWR polling against the rengine Axum API

## Dev

```bash
bun install
cp .env.example .env.local   # edit RENGINE_API_URL if not on :8080
bun run dev                  # http://localhost:3101
```

The UI talks to the rengine API through `/api/*` routes that the Node process
proxies to `RENGINE_API_URL`. This keeps CORS simple and never leaks the API
location to the browser.

## Mapping to rengine endpoints

| UI route            | Method | Upstream                      |
| ------------------- | ------ | ----------------------------- |
| `/api/state`        | GET    | `/state`                      |
| `/api/orders`       | POST   | `/orders` (BulkPost)          |
| `/api/orders`       | DELETE | `/orders` (BulkCancel)        |
| `/api/strategies/…` | POST   | `/strategies/{id}`            |
| `/api/strategies/…/toggle` | PUT | `/strategies/{id}/toggle` |
| `/api/transformers/…` | POST | `/transformers/{id}`          |
| `/api/transformers/…/toggle` | PUT | `/transformers/{id}/toggle` |

## Production build

```bash
bun run build
bun run start
```

Or use the Dockerfile referenced from the repo-level `docker-compose.yml`.
