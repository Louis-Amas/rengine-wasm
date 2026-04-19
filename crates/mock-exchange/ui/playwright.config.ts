import { defineConfig, devices } from "@playwright/test";
import path from "node:path";

// Tests use dedicated, non-standard ports so they never conflict with a
// running docker-compose.mock.yml stack on the same machine.
const MOCK_HTTP_PORT = 19000;
const MOCK_WS_PORT = 19001;
const UI_PORT = 13100;

// Resolve the workspace root from `crates/mock-exchange/ui` → four levels up.
const workspaceRoot = path.resolve(__dirname, "../../..");

export default defineConfig({
  testDir: "./tests/e2e",
  fullyParallel: false, // all tests share one mock-exchange process
  workers: 1,
  forbidOnly: !!process.env.CI,
  retries: process.env.CI ? 1 : 0,
  reporter: process.env.CI ? "line" : "list",

  use: {
    baseURL: `http://localhost:${UI_PORT}`,
    trace: "retain-on-failure",
    screenshot: "only-on-failure",
  },

  projects: [
    { name: "chromium", use: { ...devices["Desktop Chrome"] } },
  ],

  // Two long-lived processes: the Rust mock binary, and Next.js dev.
  //
  // `cargo run -p mock-exchange-bin` is allowed to take a few minutes on a
  // cold cache (first compile). On subsequent runs it's near-instant.
  webServer: [
    {
      command: `cargo run -p mock-exchange-bin`,
      cwd: workspaceRoot,
      env: {
        MOCK_HTTP_PORT: String(MOCK_HTTP_PORT),
        MOCK_WS_PORT: String(MOCK_WS_PORT),
        MOCK_SEED: "true",
        RUST_LOG: "warn",
      },
      // Ping a seeded orderbook endpoint — it 200s once the HTTP listener
      // is up AND the seed has landed.
      url: `http://localhost:${MOCK_HTTP_PORT}/perp/BTC/USDC/orderbook`,
      reuseExistingServer: !process.env.CI,
      timeout: 240_000,
      stdout: "ignore",
      stderr: "pipe",
    },
    {
      // Explicit port override — don't use `bun run dev` since that hardcodes 3100.
      command: `bunx next dev -p ${UI_PORT}`,
      cwd: __dirname,
      env: {
        MOCK_HTTP_URL: `http://localhost:${MOCK_HTTP_PORT}`,
        NEXT_PUBLIC_MOCK_WS_URL: `ws://localhost:${MOCK_WS_PORT}`,
      },
      url: `http://localhost:${UI_PORT}`,
      reuseExistingServer: !process.env.CI,
      timeout: 120_000,
      stdout: "ignore",
      stderr: "pipe",
    },
  ],
});
