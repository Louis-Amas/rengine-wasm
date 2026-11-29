import { useEffect, useState } from "react";
import { outcomeFromMetadata } from "./predictionMarkets";
import type { MarketMetadata, OutcomeInfo } from "./predictionMarkets";


export function useVenueOutcomes(venue: string): Map<string, OutcomeInfo> {
  const [map, setMap] = useState<Map<string, OutcomeInfo>>(() => new Map());

  useEffect(() => {
    if (!venue) {
      setMap(new Map());
      return;
    }
    let cancelled = false;
    fetch(`/api/venues/${encodeURIComponent(venue)}/market_metadata`)
      .then(async (r) => (r.ok ? ((await r.json()) as MarketMetadata[]) : []))
      .then((rows) => {
        if (cancelled) return;
        const next = new Map<string, OutcomeInfo>();
        for (const row of rows) {
          const o = outcomeFromMetadata(row);
          if (o) next.set(o.instrument, o);
        }
        setMap(next);
      })
      .catch(() => {
        if (!cancelled) setMap(new Map());
      });
    return () => {
      cancelled = true;
    };
  }, [venue]);

  return map;
}
