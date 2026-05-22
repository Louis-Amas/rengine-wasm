"use client";

import { useEffect, useState } from "react";
import type { Market } from "./types";

const POLL_MS = 5000;

/// Polls `/api/proxy/markets` and returns the markets the mock currently
/// knows about (seeded books + any registered via live replication).
/// Markets only appear after the first book seed, so we re-poll periodically
/// to pick up dynamically-registered ones.
export function useMarkets(): Market[] {
  const [markets, setMarkets] = useState<Market[]>([]);

  useEffect(() => {
    let cancelled = false;

    const fetchOnce = async () => {
      try {
        const r = await fetch("/api/proxy/markets", { cache: "no-store" });
        if (!r.ok) return;
        const body = (await r.json()) as Market[];
        if (!cancelled) setMarkets(body);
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
