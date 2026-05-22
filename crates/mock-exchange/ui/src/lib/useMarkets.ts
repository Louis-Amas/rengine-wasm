"use client";

import { useEffect, useState } from "react";
import { parseMarket, type Market } from "./types";

const POLL_MS = 5000;

/// Polls `/api/proxy/markets` and returns the markets the mock currently
/// knows about (seeded books + any registered via live replication).
///
/// The mock's `Market` has a custom `Serialize` impl that emits the value
/// as the plain string `"base/quote-type"` (see
/// `crates/mock-exchange/src/types.rs`), so the endpoint returns a
/// `string[]` rather than an array of structured objects. We parse each
/// string back into a `Market` here so callers can keep the typed shape.
export function useMarkets(): Market[] {
  const [markets, setMarkets] = useState<Market[]>([]);

  useEffect(() => {
    let cancelled = false;

    const fetchOnce = async () => {
      try {
        const r = await fetch("/api/proxy/markets", { cache: "no-store" });
        if (!r.ok) return;
        const body = (await r.json()) as string[];
        const parsed = body
          .map(parseMarket)
          .filter((m): m is Market => m !== null);
        if (!cancelled) setMarkets(parsed);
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
  }, []);

  return markets;
}
