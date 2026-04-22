import { expect, test } from "@playwright/test";
import {
  randomAccount,
  setAccount,
  uniqueBidPrice,
  waitBookHasDepth,
  waitWsOpen,
} from "./helpers";

// The UI formats decimals with thousands separators ("55,110"), but our
// inputs take raw numbers ("55110"). We search by the formatted form.
function formatPrice(n: string | number): string {
  return Number(n).toLocaleString("en-US");
}

test.describe("orders", () => {
  test("seed balance → place limit → appears in open orders → cancel", async ({
    page,
  }) => {
    const account = randomAccount("orders");
    await page.goto("/");
    await waitWsOpen(page);
    await waitBookHasDepth(page);

    // Pick a fresh account: the bin only seeds DEFAULT_ACCOUNT.
    await setAccount(page, account);
    await page.getByRole("button", { name: /seed defaults/i }).click();
    await expect(page.getByText(new RegExp(`seeded .* ${account}`))).toBeVisible({
      timeout: 5_000,
    });

    // Place a GTC limit bid far below the seeded mid (65 000) so it rests.
    const price = uniqueBidPrice();
    const size = "0.01";
    const placeForm = page.locator('form:has-text("Place order")');
    await placeForm.getByLabel("Price").fill(price);
    await placeForm.getByLabel("Size").fill(size);
    await page.getByRole("button", { name: /^buy btc$/i }).click();

    await expect(page.getByText(/^placed · id=/)).toBeVisible({
      timeout: 5_000,
    });

    // The row is uniquely identified by the formatted price cell.
    const ordersCard = page
      .locator('div:has(> div:has-text("Open orders"))')
      .first();
    const priceCell = ordersCard.getByText(formatPrice(price), { exact: true });
    await expect(priceCell).toBeVisible({ timeout: 5_000 });

    // Cancel the sibling's cancel button — go up to the row and grab the
    // button inside.
    const row = priceCell.locator("..");
    await expect(row.getByText("BUY")).toBeVisible();
    await row.getByRole("button", { name: /^cancel$/ }).click();

    await expect(priceCell).toBeHidden({ timeout: 5_000 });
  });

  test("cancel-all removes everything for the account", async ({ page }) => {
    const account = randomAccount("cancel-all");
    await page.goto("/");
    await waitWsOpen(page);
    await waitBookHasDepth(page);

    await setAccount(page, account);
    await page.getByRole("button", { name: /seed defaults/i }).click();
    await expect(page.getByText(new RegExp(`seeded .* ${account}`))).toBeVisible({
      timeout: 5_000,
    });

    // Place three resting bids.
    const prices: string[] = [];
    for (let i = 0; i < 3; i++) {
      const p = `${50_000 + i * 100}`;
      prices.push(p);
      const placeForm = page.locator('form:has-text("Place order")');
      await placeForm.getByLabel("Price").fill(p);
      await placeForm.getByLabel("Size").fill("0.005");
      await page.getByRole("button", { name: /^buy btc$/i }).click();
      await expect(page.getByText(/^placed · id=/)).toBeVisible({
        timeout: 5_000,
      });
    }

    const ordersCard = page
      .locator('div:has(> div:has-text("Open orders"))')
      .first();
    // All three prices are visible in the orders card.
    for (const p of prices) {
      await expect(
        ordersCard.getByText(formatPrice(p), { exact: true }),
      ).toBeVisible({ timeout: 5_000 });
    }

    // Auto-accept the confirm() prompt.
    page.once("dialog", (d) => d.accept());
    await ordersCard.getByRole("button", { name: /cancel all/i }).click();

    // All our prices must disappear. (Other accounts' orders from the shared
    // mock process are already filtered out by the account-scoped subscription.)
    for (const p of prices) {
      await expect(
        ordersCard.getByText(formatPrice(p), { exact: true }),
      ).toBeHidden({ timeout: 5_000 });
    }
  });
});
