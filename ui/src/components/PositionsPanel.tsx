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
      <div className="max-h-[28rem] overflow-y-auto">
        {rows.length === 0 ? (
          <div className="p-6 text-center text-sm text-ink-muted">
            no open positions
          </div>
        ) : (
          <div className="divide-y divide-edge/40">
            {rows.map(({ key, pos, parts }) => {
              const size = Number(pos.size);
              const upnl = Number(pos.unrealized_pnl);
              const isLong = size > 0;
              return (
                <div key={key} className="p-4 text-xs">
                  <div className="mb-3 flex items-center justify-between gap-2">
                    <div className="min-w-0">
                      <div className="metric truncate text-sm font-semibold text-ink-high">
                        {parts.instrument}
                      </div>
                      <div className="truncate text-[11px] text-ink-muted">
                        {parts.venue}
                        <span className="pill ml-1">{parts.marketType}</span>
                        <span className="ml-2">{parts.accountId}</span>
                      </div>
                    </div>
                    <div className="text-right">
                      <div className="text-[10px] uppercase tracking-wider text-ink-muted">
                        uPnL
                      </div>
                      <div
                        className={clsx(
                          "metric text-sm font-semibold",
                          upnl > 0
                            ? "text-bull"
                            : upnl < 0
                              ? "text-bear"
                              : "text-ink-muted",
                        )}
                      >
                        {fmtSigned(pos.unrealized_pnl)}
                      </div>
                    </div>
                  </div>
                  <div className="grid grid-cols-3 gap-x-3 gap-y-2">
                    <Field
                      label="Size"
                      value={fmtSigned(pos.size, 6)}
                      tone={isLong ? "bull" : size < 0 ? "bear" : "muted"}
                    />
                    <Field label="Entry" value={fmtNum(pos.entry_price)} />
                    <Field label="Mark" value={fmtNum(pos.mark_price)} />
                    <Field label="Leverage" value={`${fmtNum(pos.leverage, 2)}×`} />
                    <Field
                      label="Liq."
                      value={fmtNum(pos.liquidation_price)}
                      tone="bear"
                    />
                    <Field
                      label="Notional"
                      value={fmtNum(Math.abs(size) * Number(pos.mark_price))}
                    />
                  </div>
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
  tone,
}: {
  label: string;
  value: string;
  tone?: "bull" | "bear" | "muted";
}) {
  return (
    <div className="min-w-0">
      <div className="text-[10px] uppercase tracking-wider text-ink-muted">
        {label}
      </div>
      <div
        className={clsx(
          "metric truncate",
          tone === "bull"
            ? "text-bull"
            : tone === "bear"
              ? "text-bear"
              : tone === "muted"
                ? "text-ink-muted"
                : "text-ink-high",
        )}
      >
        {value}
      </div>
    </div>
  );
}
