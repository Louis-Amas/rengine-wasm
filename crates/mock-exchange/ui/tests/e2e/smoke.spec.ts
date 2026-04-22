import { expect, test } from "@playwright/test";
import { waitBookHasDepth, waitWsOpen } from "./helpers";

test.describe("smoke", () => {
  test("page loads, WS connects, seeded book renders", async ({ page }) => {
    await page.goto("/");

    await expect(page.getByText(/mock exchange/i).first()).toBeVisible();

    // Selector card is visible and defaults to BTC/USDC-perp.
    await expect(page.getByLabel("Base")).toHaveValue("BTC");
    await expect(page.getByLabel("Quote")).toHaveValue("USDC");

    await waitWsOpen(page);
    await waitBookHasDepth(page);

    // The AdminPanel confirms we're talking to the mock.
    await expect(page.getByRole("button", { name: /seed defaults/i })).toBeVisible();
  });
});
