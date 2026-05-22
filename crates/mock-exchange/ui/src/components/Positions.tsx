"use client";

import clsx from "clsx";
import type { PositionMetrics } from "@/lib/types";
import { fmtNum } from "@/lib/format";

export function Positions({ positions }: { positions: PositionMetrics[] }) {
  return (
    <div className="card">
      <div className="card-header">
        <span className="text-sm font-semibold">Positions</span>
        <span className="pill">{positions.length}</span>
      </div>

      <div className="max-h-60 overflow-y-auto">
        {positions.length === 0 ? (
          <div className="p-4 text-center text-sm text-ink-muted">
            no open positions
          </div>
        ) : (
          <div className="divide-y divide-edge/40">
            {positions.map((p) => {
              const size = Number(p.size);
              const upnl = Number(p.upnl);
              return (
                <div key={p.market} className="grid grid-cols-2 gap-2 p-3 text-xs">
                  <div className="col-span-2 flex items-center justify-between">
                    <span className="metric font-semibold text-ink-high">
                      {p.market}
                    </span>
                    <span
                      className={clsx(
                        "metric font-semibold",
                        upnl > 0
                          ? "text-bull"
                          : upnl < 0
                            ? "text-bear"
                            : "text-ink-muted",
                      )}
                    >
                      uPnL {upnl > 0 ? "+" : ""}
                      {fmtNum(p.upnl)}
                    </span>
                  </div>
                  <Field label="Size" value={fmtNum(size, 6)} emphasize={size !== 0} />
                  <Field label="Entry" value={fmtNum(p.entry_price)} />
                  <Field label="Mark" value={fmtNum(p.mark_price)} />
                  <Field label="Leverage" value={`${fmtNum(p.leverage, 2)}×`} />
                  <Field label="Liq." value={fmtNum(p.liquidation_price)} />
                </div>
              );
            })}
          </div>
        )}
      </div>
    </div>
  );
}

function Field({
  label,
  value,
  emphasize,
}: {
  label: string;
  value: string;
  emphasize?: boolean;
}) {
  return (
    <div>
      <div className="text-[10px] uppercase tracking-wider text-ink-muted">
        {label}
      </div>
      <div
        className={clsx(
          "metric",
          emphasize ? "text-ink-high" : "text-ink-muted",
        )}
      >
        {value}
      </div>
    </div>
  );
}
