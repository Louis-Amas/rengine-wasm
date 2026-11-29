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
    if (parts.length < 4) return;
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
