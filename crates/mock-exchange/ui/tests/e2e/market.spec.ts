import { expect, test } from "@playwright/test";
import { selectMarket, waitBookHasDepth, waitWsOpen } from "./helpers";

test.describe("market selector", () => {
  test("switch market re-subscribes and shows new book", async ({ page }) => {
    await page.goto("/");
    await waitWsOpen(page);
    await waitBookHasDepth(page);

    // The binary seeds ETH/USDC-perp too; switching should pick that book up.
    await selectMarket(page, { base: "ETH", quote: "USDC", type: "perp" });

    // Session pill in the header reflects the change.
    await expect(
      page.locator('form:has-text("Session")').getByText(/ETH\/USDC-perp/),
    ).toBeVisible();

    // Book re-renders. Mid of the ETH seed is 3,500; the exact mid row is
    // rendered as "3,500" by the OrderBook component.
    await waitBookHasDepth(page);
    const orderBook = page
      .locator('div:has(> div:has-text("Order book"))')
      .first();
    await expect(
      orderBook.getByText("3,500", { exact: true }).first(),
    ).toBeVisible({ timeout: 10_000 });
  });

  test("switch to spot market", async ({ page }) => {
    await page.goto("/");
    await waitWsOpen(page);
    await waitBookHasDepth(page);

    await selectMarket(page, { base: "BTC", quote: "USDC", type: "spot" });
    await expect(
      page.locator('form:has-text("Session")').getByText(/BTC\/USDC-spot/),
    ).toBeVisible();

    await waitBookHasDepth(page);
  });
});
