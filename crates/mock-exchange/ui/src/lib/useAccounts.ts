"use client";

import { useEffect, useState } from "react";
import type { AccountSummary } from "./types";

const POLL_MS = 2000;

/// Polls `/api/proxy/accounts` on an interval and returns the accounts the
/// mock currently has a non-zero balance for. `refreshKey` lets callers force
/// an immediate refetch — e.g. after seeding a fresh account from the admin
/// panel, the selector should see it without waiting for the next tick.
export function useAccounts(refreshKey: number = 0): AccountSummary[] {
  const [accounts, setAccounts] = useState<AccountSummary[]>([]);

  useEffect(() => {
    let cancelled = false;

    const fetchOnce = async () => {
      try {
        const r = await fetch("/api/proxy/accounts", { cache: "no-store" });
        if (!r.ok) return;
        const body = (await r.json()) as AccountSummary[];
        if (!cancelled) setAccounts(body);
      } catch {
        // Silent — the connection bar surfaces upstream failures.
      }
    };

    fetchOnce();
    const id = setInterval(fetchOnce, POLL_MS);
    return () => {
      cancelled = true;
      clearInterval(id);
    };
  }, [refreshKey]);

  return accounts;
}
