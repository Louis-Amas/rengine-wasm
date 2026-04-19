"use client";

import { parseBookKey, type RengineState } from "@/lib/types";
import { fmtSigned } from "@/lib/format";
import clsx from "clsx";

export function PositionsPanel({ state }: { state: RengineState | undefined }) {
  const rows = Object.entries(state?.positions ?? {})
    .map(([key, size]) => ({ key, size, parts: parseBookKey(key) }))
    .filter((r) => r.parts !== null);

  return (
    <div className="card">
      <div className="card-header">
        <span className="text-sm font-semibold">Positions</span>
        <span className="pill">{rows.length}</span>
      </div>
      <div className="max-h-80 overflow-y-auto">
        <div className="grid grid-cols-[1fr_1fr_auto] gap-2 border-b border-edge/70 bg-bg-sunk/40 px-4 py-2 text-[11px] uppercase tracking-wider text-ink-muted">
          <span>Venue · Account</span>
          <span>Instrument</span>
          <span className="text-right">Size</span>
        </div>
        {rows.length === 0 ? (
          <div className="p-6 text-center text-sm text-ink-muted">
            no open positions
          </div>
        ) : (
          rows.map(({ key, size, parts }) => {
            const n = Number(size);
            const isLong = n > 0;
            return (
              <div
                key={key}
                className="grid grid-cols-[1fr_1fr_auto] items-center gap-2 border-b border-edge/40 px-4 py-2 text-sm last:border-b-0"
              >
                <div className="min-w-0">
                  <div className="truncate text-ink-high">
                    {parts!.venue}{" "}
                    <span className="pill ml-1">{parts!.marketType}</span>
                  </div>
                  <div className="truncate text-xs text-ink-muted">
                    {parts!.accountId}
                  </div>
                </div>
                <div className="metric truncate text-ink-high">
                  {parts!.instrument}
                </div>
                <div
                  className={clsx(
                    "metric text-right",
                    isLong ? "text-bull" : n < 0 ? "text-bear" : "text-ink-muted",
                  )}
                >
                  {fmtSigned(size, 6)}
                </div>
              </div>
            );
          })
        )}
      </div>
    </div>
  );
}
