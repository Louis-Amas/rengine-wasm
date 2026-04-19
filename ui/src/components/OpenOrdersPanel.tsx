"use client";

import { parseBookKey, type RengineState } from "@/lib/types";
import { fmtNum } from "@/lib/format";
import clsx from "clsx";

interface Props {
  state: RengineState | undefined;
  onCancel: (args: {
    venue: string;
    marketType: string;
    accountId: string;
    instrument: string;
    orderId: string;
  }) => Promise<void>;
}

export function OpenOrdersPanel({ state, onCancel }: Props) {
  const rows: Array<{
    key: string;
    orderId: string;
    venue: string;
    marketType: string;
    accountId: string;
    instrument: string;
    side: string;
    price: string;
    size: string;
    tif: string;
    orderType: string;
  }> = [];

  for (const [bookKey, orders] of Object.entries(state?.open_orders ?? {})) {
    const parts = parseBookKey(bookKey);
    if (!parts) continue;
    for (const [orderId, info] of Object.entries(orders ?? {})) {
      rows.push({
        key: `${bookKey}|${orderId}`,
        orderId,
        venue: parts.venue,
        marketType: parts.marketType,
        accountId: parts.accountId,
        instrument: parts.instrument,
        side: info.side,
        price: info.price,
        size: info.size,
        tif: info.tif,
        orderType: info.order_type ?? "Limit",
      });
    }
  }

  return (
    <div className="card">
      <div className="card-header">
        <span className="text-sm font-semibold">Open orders</span>
        <span className="pill">{rows.length}</span>
      </div>
      <div className="max-h-80 overflow-y-auto">
        <div className="grid grid-cols-[minmax(0,1fr)_80px_1fr_1fr_1fr_120px_80px] gap-2 border-b border-edge/70 bg-bg-sunk/40 px-4 py-2 text-[11px] uppercase tracking-wider text-ink-muted">
          <span>Account · Instr.</span>
          <span>Side</span>
          <span className="text-right">Price</span>
          <span className="text-right">Size</span>
          <span>TIF</span>
          <span className="truncate">Order id</span>
          <span />
        </div>
        {rows.length === 0 ? (
          <div className="p-6 text-center text-sm text-ink-muted">
            no open orders
          </div>
        ) : (
          rows.map((r) => (
            <div
              key={r.key}
              className="grid grid-cols-[minmax(0,1fr)_80px_1fr_1fr_1fr_120px_80px] items-center gap-2 border-b border-edge/40 px-4 py-2 text-sm last:border-b-0"
            >
              <div className="min-w-0">
                <div className="truncate text-ink-high">
                  {r.venue}{" "}
                  <span className="pill ml-1">{r.marketType}</span>
                </div>
                <div className="truncate text-xs text-ink-muted">
                  {r.accountId} · {r.instrument}
                </div>
              </div>
              <span
                className={clsx(
                  "inline-flex items-center rounded px-2 py-0.5 text-xs font-semibold",
                  r.side === "Bid"
                    ? "bg-bull/10 text-bull"
                    : "bg-bear/10 text-bear",
                )}
              >
                {r.side === "Bid" ? "BUY" : "SELL"}
              </span>
              <span className="metric text-right">{fmtNum(r.price)}</span>
              <span className="metric text-right">{fmtNum(r.size)}</span>
              <span className="text-xs text-ink-muted">{r.tif}</span>
              <span className="metric truncate text-xs text-ink-muted">
                {r.orderId}
              </span>
              <button
                type="button"
                onClick={() =>
                  onCancel({
                    venue: r.venue,
                    marketType: r.marketType,
                    accountId: r.accountId,
                    instrument: r.instrument,
                    orderId: r.orderId,
                  })
                }
                className="btn-danger justify-self-end !px-2 !py-1 !text-xs"
              >
                cancel
              </button>
            </div>
          ))
        )}
      </div>
    </div>
  );
}
