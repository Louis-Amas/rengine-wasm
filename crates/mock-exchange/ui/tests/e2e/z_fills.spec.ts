import { expect, test } from "@playwright/test";
import {
  randomAccount,
  setAccount,
  waitBookHasDepth,
  waitWsOpen,
} from "./helpers";

// These tests exercise the trade + position flow. The mock's matching engine
// suppresses trade/position events for its reserved DEFAULT_ACCOUNT
// ("mock_exchange_default_account") — so every test MUST use a plain account.
//
// File is named z_*.spec.ts so it runs last — the crossing orders deplete the
// seeded book and earlier specs expect depth on both sides.

test.describe("fills → trades + positions", () => {
  test("crossing perp buy triggers a fill, trade tape, and long position", async ({
    page,
  }) => {
    const account = randomAccount("fills");
    await page.goto("/");
    await waitWsOpen(page);
    await waitBookHasDepth(page);

    await setAccount(page, account);
    await page.getByRole("button", { name: /seed defaults/i }).click();
    await expect(page.getByText(new RegExp(`seeded .* ${account}`))).toBeVisible({
      timeout: 5_000,
    });

    // BTC/USDC-perp seeded mid = 65 000. 70 000 limit buy guarantees a cross.
    const placeForm = page.locator('form:has-text("Place order")');
    await placeForm.getByLabel("Price").fill("70000");
    await placeForm.getByLabel("Size").fill("0.01");
    await page.getByRole("button", { name: /^buy btc$/i }).click();
    await expect(page.getByText(/^placed · id=/)).toBeVisible({
      timeout: 5_000,
    });

    const tradesCard = page.locator(".card", { hasText: "Your trades" });
    await expect(tradesCard.getByText(/no fills yet/i)).toBeHidden({
      timeout: 5_000,
    });
    await expect(tradesCard.getByText("BUY").first()).toBeVisible();
    await expect(tradesCard.getByText("BTC/USDC-perp").first()).toBeVisible();

    const positionsCard = page.locator(".card", { hasText: "Positions" });
    await expect(
      positionsCard.getByText("BTC/USDC-perp").first(),
    ).toBeVisible({ timeout: 5_000 });
    // Position size 0.01 shows in the card.
    await expect(positionsCard.getByText(/^0\.01$/).first()).toBeVisible();
  });

  test("sell crosses too and adds a SELL to the trade tape", async ({
    page,
  }) => {
    const account = randomAccount("sell-fill");
    await page.goto("/");
    await waitWsOpen(page);
    await waitBookHasDepth(page);

    await setAccount(page, account);
    await page.getByRole("button", { name: /seed defaults/i }).click();
    await expect(page.getByText(new RegExp(`seeded .* ${account}`))).toBeVisible({
      timeout: 5_000,
    });

    // Flip the side toggle to SELL first — the submit button's label only
    // becomes "Sell BTC" after that.
    const placeForm = page.locator('form:has-text("Place order")');
    await placeForm.getByRole("button", { name: /^sell$/i }).click();
    await placeForm.getByLabel("Price").fill("60000");
    await placeForm.getByLabel("Size").fill("0.005");
    await page.getByRole("button", { name: /^sell btc$/i }).click();
    await expect(page.getByText(/^placed · id=/)).toBeVisible({
      timeout: 5_000,
    });

    const tradesCard = page.locator(".card", { hasText: "Your trades" });
    await expect(tradesCard.getByText("SELL").first()).toBeVisible({
      timeout: 5_000,
    });
  });
});
