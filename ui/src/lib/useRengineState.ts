"use client";

import useSWR from "swr";
import type { RengineState } from "./types";

const fetcher = async (url: string): Promise<RengineState> => {
  const r = await fetch(url, { cache: "no-store" });
  if (!r.ok) throw new Error(`rengine ${r.status}`);
  return r.json();
};

export function useRengineState(refreshMs = 2000) {
  return useSWR<RengineState>("/api/state", fetcher, {
    refreshInterval: refreshMs,
    keepPreviousData: true,
    dedupingInterval: Math.max(250, refreshMs / 2),
  });
}
