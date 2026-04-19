import { expect, test } from "@playwright/test";
import { randomAccount, setAccount, waitWsOpen } from "./helpers";

test.describe("admin", () => {
  test("set single balance", async ({ page }) => {
    const account = randomAccount("bal");
    await page.goto("/");
    await waitWsOpen(page);
    await setAccount(page, account);

    await page.getByLabel("Currency").fill("USDT");
    await page.getByLabel("Amount").fill("12345");
    await page.getByRole("button", { name: "Set balance" }).click();

    await expect(
      page.getByText(/balance updated: USDT = 12345/i),
    ).toBeVisible({ timeout: 5_000 });

    // The Balances panel subscribes on the new account — our balance eventually
    // shows up (after the mock emits a WS balance event on next update). We
    // don't assert on the WS-driven panel here because it's event-driven, not
    // snapshot on-demand for arbitrary accounts; the toast confirms the PUT
    // succeeded which is enough for the HTTP path.
  });

  test("seed defaults emits success toast", async ({ page }) => {
    const account = randomAccount("seed");
    await page.goto("/");
    await waitWsOpen(page);
    await setAccount(page, account);

    await page.getByRole("button", { name: /seed defaults/i }).click();
    await expect(page.getByText(new RegExp(`seeded .* ${account}`))).toBeVisible({
      timeout: 5_000,
    });
  });

  test("set funding rate", async ({ page }) => {
    await page.goto("/");
    await waitWsOpen(page);

    await page.getByLabel("Funding rate").fill("0.0003");
    await page.getByRole("button", { name: "Apply funding" }).click();
    await expect(page.getByText(/funding rate 0\.0003 applied/i)).toBeVisible({
      timeout: 5_000,
    });
  });

  test("set simulated latency", async ({ page }) => {
    await page.goto("/");
    await waitWsOpen(page);

    await page.getByLabel("WS latency").fill("5ms");
    await page.getByLabel("HTTP latency").fill("10ms");
    await page.getByRole("button", { name: "Apply latency" }).click();
    await expect(page.getByText(/^latency applied$/i)).toBeVisible({
      timeout: 5_000,
    });

    // Reset to 0 so later specs don't inherit.
    await page.getByLabel("WS latency").fill("0ms");
    await page.getByLabel("HTTP latency").fill("0ms");
    await page.getByRole("button", { name: "Apply latency" }).click();
  });

  test("kick websocket clients triggers reconnect", async ({ page }) => {
    await page.goto("/");
    await waitWsOpen(page);

    await page.getByRole("button", { name: /kick all websocket clients/i }).click();
    await expect(page.getByText(/ws reconnection triggered/i)).toBeVisible({
      timeout: 5_000,
    });

    // The WS briefly closes then reopens thanks to the hook's reconnect loop.
    await expect(page.getByText(/^ws: open/)).toBeVisible({ timeout: 10_000 });
  });
});
