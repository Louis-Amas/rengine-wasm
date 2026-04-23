"use client";

import type { RengineState } from "@/lib/types";
import { fmtNum, pctDiff } from "@/lib/format";
import clsx from "clsx";

interface Props {
  state: RengineState | undefined;
  selectedVenue: string;
  selectedInstrument: string;
  displayLabel?: string;
  onClickPrice: (side: "bid" | "ask", price: string) => void;
}

export function TopBook({
  state,
  selectedVenue,
  selectedInstrument,
  displayLabel,
  onClickPrice,
}: Props) {
  if (!state?.book) {
    return <EmptyBook />;
  }

  const key = `${selectedVenue}|${selectedInstrument}`;
  const book = state.book[key];

  if (!book) {
    return (
      <div className="card">
        <div className="card-header">
          <span className="text-sm font-semibold">Top book</span>
          <span className="pill">no feed</span>
        </div>
        <div className="card-body">
          <div className="text-sm text-ink-muted">
            No book feed for{" "}
            <span className="font-mono text-ink-high">
              {selectedVenue || "—"} · {selectedInstrument || "—"}
            </span>
            .
          </div>
        </div>
      </div>
    );
  }

  const bidP = Number(book.top_bid.price);
  const askP = Number(book.top_ask.price);
  const mid = (bidP + askP) / 2;
  const spread = askP - bidP;

  return (
    <div className="card">
      <div className="card-header">
        <span className="text-sm font-semibold">Top book</span>
        <span className="pill max-w-[50ch] truncate font-mono">
          {displayLabel ?? `${selectedVenue} · ${selectedInstrument}`}
        </span>
      </div>
      <div className="card-body space-y-3">
        <div className="grid grid-cols-2 gap-3">
          <BookSide
            side="bid"
            price={book.top_bid.price}
            size={book.top_bid.size}
            onClick={() => onClickPrice("bid", book.top_bid.price)}
          />
          <BookSide
            side="ask"
            price={book.top_ask.price}
            size={book.top_ask.size}
            onClick={() => onClickPrice("ask", book.top_ask.price)}
          />
        </div>

        <div className="grid grid-cols-3 gap-3 border-t border-edge/70 pt-3 text-xs">
          <Stat label="Mid" value={fmtNum(mid)} />
          <Stat label="Spread" value={fmtNum(spread)} />
          <Stat label="Spread bps" value={pctDiff(askP, bidP)} />
        </div>
      </div>
    </div>
  );
}

function BookSide({
  side,
  price,
  size,
  onClick,
}: {
  side: "bid" | "ask";
  price: string;
  size: string;
  onClick: () => void;
}) {
  const isBid = side === "bid";
  return (
    <button
      type="button"
      onClick={onClick}
      className={clsx(
        "group relative overflow-hidden rounded-lg border p-3 text-left transition-colors",
        isBid
          ? "border-bull/30 bg-bull/5 hover:bg-bull/10"
          : "border-bear/30 bg-bear/5 hover:bg-bear/10",
      )}
    >
      <div
        className={clsx(
          "absolute inset-y-0 w-1",
          isBid ? "left-0 bg-bull" : "right-0 bg-bear",
        )}
      />
      <div className="flex items-center justify-between text-[11px] uppercase tracking-wider text-ink-muted">
        <span>{isBid ? "Bid" : "Ask"}</span>
        <span className="opacity-0 transition-opacity group-hover:opacity-100">
          click to fill
        </span>
      </div>
      <div
        className={clsx(
          "metric mt-1 text-2xl font-semibold",
          isBid ? "text-bull" : "text-bear",
        )}
      >
        {fmtNum(price)}
      </div>
      <div className="metric mt-0.5 text-xs text-ink-muted">
        size {fmtNum(size)}
      </div>
    </button>
  );
}

function Stat({ label, value }: { label: string; value: string }) {
  return (
    <div>
      <div className="text-[11px] uppercase tracking-wider text-ink-muted">
        {label}
      </div>
      <div className="metric text-sm font-medium text-ink-high">{value}</div>
    </div>
  );
}

function EmptyBook() {
  return (
    <div className="card">
      <div className="card-header">
        <span className="text-sm font-semibold">Top book</span>
        <span className="pill">waiting</span>
      </div>
      <div className="card-body text-sm text-ink-muted">
        No books visible yet.
      </div>
    </div>
  );
}
