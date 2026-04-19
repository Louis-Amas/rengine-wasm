"use client";

import clsx from "clsx";
import { useMemo } from "react";
import type { BookData } from "@/lib/types";
import { fmtNum } from "@/lib/format";

interface Props {
  book: BookData | null;
  onClickPrice: (price: string) => void;
  depth?: number;
}

export function OrderBook({ book, onClickPrice, depth = 10 }: Props) {
  const { asks, bids, maxSize, mid } = useMemo(() => {
    const asks = [...(book?.levels?.[1] ?? [])].slice(0, depth);
    const bids = [...(book?.levels?.[0] ?? [])].slice(0, depth);
    const sizes = [...asks, ...bids].map((l) => Number(l.sz));
    const maxSize = sizes.length ? Math.max(...sizes) : 1;
    const topBid = Number(bids[0]?.px ?? NaN);
    const topAsk = Number(asks[0]?.px ?? NaN);
    const mid =
      Number.isFinite(topBid) && Number.isFinite(topAsk)
        ? (topBid + topAsk) / 2
        : null;
    return { asks, bids, maxSize, mid };
  }, [book, depth]);

  return (
    <div className="card">
      <div className="card-header">
        <span className="text-sm font-semibold">Order book</span>
        <span className="pill metric">
          {book?.coin ?? "—"}
          {book && ` · seq ${book.sequence_number}`}
        </span>
      </div>

      <div className="grid grid-cols-[1fr_auto_1fr] border-b border-edge/70 bg-bg-sunk/40 px-4 py-2 text-[11px] uppercase tracking-wider text-ink-muted">
        <span className="text-right">Size</span>
        <span className="px-4 text-center">Price</span>
        <span>Size</span>
      </div>

      <div className="max-h-[520px] overflow-y-auto">
        {/* asks (reversed so worst ask on top) */}
        {[...asks].reverse().map((lvl, i) => (
          <Row
            key={`ask-${i}`}
            side="ask"
            price={lvl.px}
            size={lvl.sz}
            maxSize={maxSize}
            onClick={onClickPrice}
          />
        ))}

        {mid !== null && (
          <div className="border-y border-edge/70 bg-bg-sunk/60 px-4 py-1 text-center text-xs">
            <span className="text-ink-muted">mid </span>
            <span className="metric font-semibold text-ink-high">
              {fmtNum(mid)}
            </span>
          </div>
        )}

        {bids.map((lvl, i) => (
          <Row
            key={`bid-${i}`}
            side="bid"
            price={lvl.px}
            size={lvl.sz}
            maxSize={maxSize}
            onClick={onClickPrice}
          />
        ))}

        {!book && (
          <div className="p-6 text-center text-sm text-ink-muted">
            waiting for book feed…
          </div>
        )}
      </div>
    </div>
  );
}

function Row({
  side,
  price,
  size,
  maxSize,
  onClick,
}: {
  side: "bid" | "ask";
  price: string;
  size: string;
  maxSize: number;
  onClick: (p: string) => void;
}) {
  const sizeN = Number(size);
  const pct = Math.max(0.02, Math.min(1, sizeN / maxSize));
  return (
    <button
      type="button"
      onClick={() => onClick(price)}
      className="relative grid w-full grid-cols-[1fr_auto_1fr] items-center px-4 py-1 text-xs transition-colors hover:bg-bg-sunk/50"
    >
      <div
        className={clsx(
          "absolute inset-y-0",
          side === "bid" ? "right-1/2 bg-bull/10" : "left-1/2 bg-bear/10",
        )}
        style={{ width: `${pct * 50}%` }}
      />
      <span className="metric relative z-10 text-right text-ink-muted">
        {side === "ask" ? fmtNum(size, 4) : ""}
      </span>
      <span
        className={clsx(
          "metric relative z-10 px-4 font-semibold",
          side === "bid" ? "text-bull" : "text-bear",
        )}
      >
        {fmtNum(price)}
      </span>
      <span className="metric relative z-10 text-ink-muted">
        {side === "bid" ? fmtNum(size, 4) : ""}
      </span>
    </button>
  );
}
