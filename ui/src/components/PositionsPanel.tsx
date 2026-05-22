"use client";

import { parseBookKey, type PerpPosition, type RengineState } from "@/lib/types";
import { fmtNum, fmtSigned } from "@/lib/format";
import clsx from "clsx";

interface Row {
  key: string;
  pos: PerpPosition;
  parts: NonNullable<ReturnType<typeof parseBookKey>>;
}

export function PositionsPanel({ state }: { state: RengineState | undefined }) {
  const rows: Row[] = Object.entries(state?.positions ?? {})
    .map(([key, pos]) => ({ key, pos, parts: parseBookKey(key) }))
    .filter((r): r is Row => r.parts !== null);

  return (
    <div className="card">
      <div className="card-header">
        <span className="text-sm font-semibold">Positions</span>
        <span className="pill">{rows.length}</span>
      </div>
      <div className="max-h-80 overflow-y-auto">
        <div className="grid grid-cols-[1fr_1fr_repeat(6,minmax(0,1fr))] gap-2 border-b border-edge/70 bg-bg-sunk/40 px-4 py-2 text-[11px] uppercase tracking-wider text-ink-muted">
          <span>Venue · Account</span>
          <span>Instrument</span>
          <span className="text-right">Size</span>
          <span className="text-right">Entry</span>
          <span className="text-right">Mark</span>
          <span className="text-right">Lev</span>
          <span className="text-right">Liq</span>
          <span className="text-right">uPnL</span>
        </div>
        {rows.length === 0 ? (
          <div className="p-6 text-center text-sm text-ink-muted">
            no open positions
          </div>
        ) : (
          rows.map(({ key, pos, parts }) => {
            const size = Number(pos.size);
            const upnl = Number(pos.unrealized_pnl);
            const isLong = size > 0;
            return (
              <div
                key={key}
                className="grid grid-cols-[1fr_1fr_repeat(6,minmax(0,1fr))] items-center gap-2 border-b border-edge/40 px-4 py-2 text-sm last:border-b-0"
              >
                <div className="min-w-0">
                  <div className="truncate text-ink-high">
                    {parts.venue}{" "}
                    <span className="pill ml-1">{parts.marketType}</span>
                  </div>
                  <div className="truncate text-xs text-ink-muted">
                    {parts.accountId}
                  </div>
                </div>
                <div className="metric truncate text-ink-high">
                  {parts.instrument}
                </div>
                <div
                  className={clsx(
                    "metric text-right",
                    isLong ? "text-bull" : size < 0 ? "text-bear" : "text-ink-muted",
                  )}
                >
                  {fmtSigned(pos.size, 6)}
                </div>
                <div className="metric text-right text-ink-muted">
                  {fmtNum(pos.entry_price)}
                </div>
                <div className="metric text-right text-ink-muted">
                  {fmtNum(pos.mark_price)}
                </div>
                <div className="metric text-right text-ink-high">
                  {fmtNum(pos.leverage, 2)}×
                </div>
                <div className="metric text-right text-bear">
                  {fmtNum(pos.liquidation_price)}
                </div>
                <div
                  className={clsx(
                    "metric text-right",
                    upnl > 0 ? "text-bull" : upnl < 0 ? "text-bear" : "text-ink-muted",
                  )}
                >
                  {fmtSigned(pos.unrealized_pnl)}
                </div>
              </div>
            );
          })
        )}
      </div>
    </div>
  );
}
