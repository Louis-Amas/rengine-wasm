// Derive the list of "known" accounts (venue|market_type|account_id) from the
// live state snapshot. The backend doesn't currently expose a dedicated
// `/accounts` endpoint — every account it has seen shows up as a key prefix in
// `balances`, `positions`, `spot_exposures`, or `open_orders`, so we harvest
// those instead of adding a new endpoint.

import type { RengineState } from "./types";

export interface AccountKey {
  venue: string;
  marketType: string;
  accountId: string;
}

export function accountKeyToString(a: AccountKey): string {
  return `${a.venue}|${a.marketType}|${a.accountId}`;
}

export function collectAccounts(state: RengineState | undefined): AccountKey[] {
  if (!state) return [];
  const seen = new Map<string, AccountKey>();

  const harvest = (key: string) => {
    const parts = key.split("|");
    if (parts.length < 4) return; // balances/exposures have at least 4 parts
    const [venue, marketType, accountId] = parts;
    const id = `${venue}|${marketType}|${accountId}`;
    if (!seen.has(id)) {
      seen.set(id, { venue, marketType, accountId });
    }
  };

  for (const k of Object.keys(state.balances ?? {})) harvest(k);
  for (const k of Object.keys(state.positions ?? {})) harvest(k);
  for (const k of Object.keys(state.spot_exposures ?? {})) harvest(k);
  for (const k of Object.keys(state.open_orders ?? {})) harvest(k);

  return [...seen.values()].sort((a, b) =>
    accountKeyToString(a).localeCompare(accountKeyToString(b)),
  );
}

// Symbols already owned by this account — handy as the default set in the
// override dialog so operators don't have to hand-type ticker strings they've
// already been trading.
export function collectSymbolsForAccount(
  state: RengineState | undefined,
  account: AccountKey,
): string[] {
  if (!state) return [];
  const prefix = `${accountKeyToString(account)}|`;
  const symbols = new Set<string>();
  for (const key of Object.keys(state.balances ?? {})) {
    if (key.startsWith(prefix)) {
      const rest = key.slice(prefix.length);
      if (rest) symbols.add(rest);
    }
  }
  for (const key of Object.keys(state.spot_exposures ?? {})) {
    if (key.startsWith(prefix)) {
      const rest = key.slice(prefix.length);
      if (rest) symbols.add(rest);
    }
  }
  return [...symbols].sort();
}
