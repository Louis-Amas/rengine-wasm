"use client";

import clsx from "clsx";
import type { Trade } from "@/lib/types";
import { fmtNum, fmtTime } from "@/lib/format";

export function TradesTape({ trades }: { trades: Trade[] }) {
  return (
    <div className="card">
      <div className="card-header">
        <span className="text-sm font-semibold">Your trades</span>
        <span className="pill">{trades.length}</span>
      </div>
      <div className="max-h-60 overflow-y-auto">
        <div className="grid grid-cols-[80px_1fr_70px_1fr_1fr] gap-2 border-b border-edge/70 bg-bg-sunk/40 px-4 py-2 text-[11px] uppercase tracking-wider text-ink-muted">
          <span>Time</span>
          <span>Coin</span>
          <span>Side</span>
          <span className="text-right">Price</span>
          <span className="text-right">Size</span>
        </div>
        {trades.length === 0 ? (
          <div className="p-6 text-center text-sm text-ink-muted">
            no fills yet
          </div>
        ) : (
          trades.map((t) => (
            <div
              key={t.tid}
              className="grid grid-cols-[80px_1fr_70px_1fr_1fr] items-center gap-2 border-b border-edge/40 px-4 py-1 text-sm last:border-b-0"
            >
              <span className="metric text-xs text-ink-muted">
                {fmtTime(t.time)}
              </span>
              <span className="metric truncate">{t.coin}</span>
              <span
                className={clsx(
                  "text-[11px] font-semibold",
                  t.side === "bid" ? "text-bull" : "text-bear",
                )}
              >
                {t.side === "bid" ? "BUY" : "SELL"}
              </span>
              <span className="metric text-right">{fmtNum(t.px)}</span>
              <span className="metric text-right">{fmtNum(t.sz)}</span>
            </div>
          ))
        )}
      </div>
    </div>
  );
}
