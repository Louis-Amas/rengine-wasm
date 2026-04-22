import { expect, type Page } from "@playwright/test";

// Each spec runs with a fresh, random account so concurrent runs and repeated
// test runs don't bleed state through the shared mock-exchange process.
export function randomAccount(label: string): string {
  const n = Math.floor(Math.random() * 1_000_000);
  return `e2e_${label}_${n}`;
}

// Uses a unique price per test run so matching/overlap never happens
// accidentally across specs (the seeded resting book is around 65 000).
export function uniqueBidPrice(): string {
  return `${55_000 + Math.floor(Math.random() * 500)}`;
}

export async function setAccount(page: Page, account: string) {
  await page.getByLabel("Account").fill(account);
}

export async function selectMarket(
  page: Page,
  opts: { base?: string; quote?: string; type?: "spot" | "perp" } = {},
) {
  if (opts.base) await page.getByLabel("Base").fill(opts.base);
  if (opts.quote) await page.getByLabel("Quote").fill(opts.quote);
  if (opts.type) {
    // There are two selects labeled "Type" (session + place order) — pick the
    // one inside the Session card.
    await page
      .locator('form:has-text("Session")')
      .getByLabel("Type")
      .selectOption(opts.type);
  }
  await page
    .locator('form:has-text("Session")')
    .getByRole("button", { name: /^apply$/ })
    .click();
}

// Waits until the ConnectionBar reports the WS socket is open.
export async function waitWsOpen(page: Page) {
  await expect(page.getByText(/^ws: open/)).toBeVisible({ timeout: 15_000 });
}

// Order book card renders a "mid" row once it receives a snapshot with at
// least one bid and one ask.
export async function waitBookHasDepth(page: Page) {
  const card = page.locator('div:has(> div:has-text("Order book"))').first();
  await expect(card.getByText(/mid/i)).toBeVisible({ timeout: 15_000 });
}
