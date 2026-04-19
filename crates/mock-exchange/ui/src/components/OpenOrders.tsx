"use client";

import clsx from "clsx";
import type { Order } from "@/lib/types";
import { fmtNum, fmtTime } from "@/lib/format";

interface Props {
  orders: Order[];
  account: string;
  onAfterCancel?: () => void;
}

export function OpenOrders({ orders, account, onAfterCancel }: Props) {
  const cancel = async (oid: number) => {
    await fetch("/api/proxy/", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({
        action: "cancel",
        data: { account, order_id: oid },
      }),
    });
    onAfterCancel?.();
  };

  const cancelAll = async () => {
    if (!confirm(`Cancel all orders for ${account}?`)) return;
    await fetch("/api/proxy/", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({
        action: "cancelAll",
        data: { account, market: null },
      }),
    });
    onAfterCancel?.();
  };

  return (
    <div className="card">
      <div className="card-header">
        <span className="text-sm font-semibold">Open orders</span>
        <div className="flex items-center gap-2">
          <span className="pill">{orders.length}</span>
          <button
            type="button"
            onClick={cancelAll}
            disabled={orders.length === 0}
            className="btn-danger !px-2 !py-1 !text-[11px]"
          >
            cancel all
          </button>
        </div>
      </div>

      <div className="max-h-72 overflow-y-auto">
        <div className="grid grid-cols-[60px_1fr_70px_90px_1fr_1fr_100px_70px] gap-2 border-b border-edge/70 bg-bg-sunk/40 px-4 py-2 text-[11px] uppercase tracking-wider text-ink-muted">
          <span>ID</span>
          <span>Coin</span>
          <span>Side</span>
          <span>TIF</span>
          <span className="text-right">Price</span>
          <span className="text-right">Size</span>
          <span>Placed</span>
          <span />
        </div>

        {orders.length === 0 ? (
          <div className="p-6 text-center text-sm text-ink-muted">
            no open orders
          </div>
        ) : (
          orders.map((o) => (
            <div
              key={o.oid}
              className="grid grid-cols-[60px_1fr_70px_90px_1fr_1fr_100px_70px] items-center gap-2 border-b border-edge/40 px-4 py-1.5 text-sm last:border-b-0"
            >
              <span className="metric text-xs text-ink-muted">{o.oid}</span>
              <span className="metric truncate">{o.coin}</span>
              <span
                className={clsx(
                  "inline-flex items-center rounded px-2 py-0.5 text-[11px] font-semibold",
                  o.side === "bid"
                    ? "bg-bull/10 text-bull"
                    : "bg-bear/10 text-bear",
                )}
              >
                {o.side === "bid" ? "BUY" : "SELL"}
              </span>
              <span className="text-xs text-ink-muted">{o.tif}</span>
              <span className="metric text-right">{fmtNum(o.limitPx)}</span>
              <span className="metric text-right">
                {fmtNum(o.sz)}
                {o.origSz && o.origSz !== o.sz && (
                  <span className="ml-1 text-[10px] text-ink-dim">
                    / {fmtNum(o.origSz)}
                  </span>
                )}
              </span>
              <span className="metric text-xs text-ink-muted">
                {fmtTime(o.timestamp)}
              </span>
              <button
                type="button"
                onClick={() => cancel(o.oid)}
                className="btn-danger !px-2 !py-1 !text-[11px]"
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
