"use client";

import clsx from "clsx";
import { useEffect, useState } from "react";
import { marketToString, type Market, type Side, type TimeInForce } from "@/lib/types";

interface Props {
  market: Market;
  account: string;
  prefilledPrice?: string;
  onPlaced?: (id: number) => void;
}

type Kind = "limit" | "market";

export function PlaceOrder({ market, account, prefilledPrice, onPlaced }: Props) {
  const [side, setSide] = useState<Side>("bid");
  const [kind, setKind] = useState<Kind>("limit");
  const [tif, setTif] = useState<TimeInForce>("gtc");
  const [price, setPrice] = useState("");
  const [size, setSize] = useState("");
  const [toast, setToast] = useState<string | null>(null);
  const [submitting, setSubmitting] = useState(false);

  useEffect(() => {
    if (prefilledPrice) setPrice(prefilledPrice);
  }, [prefilledPrice]);

  const submit = async (e: React.FormEvent) => {
    e.preventDefault();
    if (!size || (kind === "limit" && !price)) return;

    setSubmitting(true);
    setToast(null);

    const order_type =
      kind === "market" ? "Market" : { Limit: { price, tif } };

    // `Market` serializes as "BASE/QUOTE-type" (see mock-exchange types.rs).
    const action = {
      action: "place",
      data: {
        market: marketToString(market),
        order: {
          account,
          side,
          order_type,
          quantity: size,
          cloid: null,
        },
      },
    };

    try {
      const r = await fetch("/api/proxy/", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify(action),
      });
      if (!r.ok) {
        setToast(`error: ${await r.text()}`);
      } else {
        const body = await r.json().catch(() => ({}));
        setToast(`placed · id=${body.id ?? "?"}`);
        setSize("");
        if (typeof body.id === "number") onPlaced?.(body.id);
      }
    } catch (err) {
      setToast(String(err));
    } finally {
      setSubmitting(false);
    }
  };

  return (
    <form onSubmit={submit} className="card">
      <div className="card-header">
        <span className="text-sm font-semibold">Place order</span>
        <span className="pill metric">
          {market.base}/{market.quote}-{market.market_type}
        </span>
      </div>

      <div className="card-body space-y-3">
        <div>
          <label className="mb-1 block text-[11px] uppercase tracking-wider text-ink-muted">
            Side
          </label>
          <div className="grid grid-cols-2 overflow-hidden rounded-md border border-edge">
            <button
              type="button"
              onClick={() => setSide("bid")}
              className={clsx(
                "py-2 text-sm font-semibold",
                side === "bid"
                  ? "bg-bull/20 text-bull"
                  : "text-ink-muted hover:bg-bg-elevated",
              )}
            >
              BUY
            </button>
            <button
              type="button"
              onClick={() => setSide("ask")}
              className={clsx(
                "py-2 text-sm font-semibold",
                side === "ask"
                  ? "bg-bear/20 text-bear"
                  : "text-ink-muted hover:bg-bg-elevated",
              )}
            >
              SELL
            </button>
          </div>
        </div>

        <div className="grid grid-cols-2 gap-2">
          <div>
            <label className="mb-1 block text-[11px] uppercase tracking-wider text-ink-muted">
              Type
            </label>
            <select
              aria-label="Type"
              className="field"
              value={kind}
              onChange={(e) => setKind(e.target.value as Kind)}
            >
              <option value="limit">Limit</option>
              <option value="market">Market</option>
            </select>
          </div>
          <div>
            <label className="mb-1 block text-[11px] uppercase tracking-wider text-ink-muted">
              TIF
            </label>
            <select
              aria-label="TIF"
              className="field"
              value={tif}
              disabled={kind === "market"}
              onChange={(e) => setTif(e.target.value as TimeInForce)}
            >
              <option value="gtc">Gtc</option>
              <option value="postOnly">PostOnly</option>
            </select>
          </div>
        </div>

        <div className="grid grid-cols-2 gap-2">
          <div>
            <label className="mb-1 block text-[11px] uppercase tracking-wider text-ink-muted">
              Price
            </label>
            <input
              aria-label="Price"
              type="number"
              step="any"
              disabled={kind === "market"}
              value={price}
              onChange={(e) => setPrice(e.target.value)}
              placeholder="0.00"
              className="field metric"
            />
          </div>
          <div>
            <label className="mb-1 block text-[11px] uppercase tracking-wider text-ink-muted">
              Size
            </label>
            <input
              aria-label="Size"
              type="number"
              step="any"
              value={size}
              onChange={(e) => setSize(e.target.value)}
              placeholder="0.00"
              className="field metric"
            />
          </div>
        </div>

        <button
          type="submit"
          disabled={submitting || !size || (kind === "limit" && !price)}
          className={clsx(
            "btn-primary w-full",
            side === "bid" && "bg-bull hover:bg-bull/90",
            side === "ask" && "bg-bear text-white hover:bg-bear/90",
          )}
        >
          {submitting
            ? "submitting…"
            : side === "bid"
              ? `Buy ${market.base}`
              : `Sell ${market.base}`}
        </button>

        {toast && (
          <div className="rounded-md bg-bg-sunk/80 px-3 py-2 text-xs text-ink-muted">
            {toast}
          </div>
        )}
      </div>
    </form>
  );
}
