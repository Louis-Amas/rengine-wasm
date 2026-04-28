"use client";

import { useEffect, useMemo, useState } from "react";
import clsx from "clsx";
import {
  parseVenueBookKey,
  type OrderBook,
  type Level,
  type RengineState,
} from "@/lib/types";
import { fmtNum, pctDiff } from "@/lib/format";

interface Props {
  state: RengineState | undefined;
  selectedVenue: string;
  selectedInstrument: string;
  displayLabel?: string;
  onClickPrice?: (side: "bid" | "ask", price: string) => void;
}

const DEPTH_OPTIONS = [10, 20, 50] as const;

export function OrderBookPanel({
  state,
  selectedVenue,
  selectedInstrument,
  displayLabel,
  onClickPrice,
}: Props) {
  const [depth, setDepth] = useState<(typeof DEPTH_OPTIONS)[number]>(10);

  const availableKeys = useMemo(
    () => Object.keys(state?.orderbooks ?? {}).sort(),
    [state?.orderbooks],
  );

  const activeKey = useMemo(() => {
    const preferred = `${selectedVenue}|${selectedInstrument}`;
    if (state?.orderbooks?.[preferred]) return preferred;
    return availableKeys[0] ?? "";
  }, [state?.orderbooks, selectedVenue, selectedInstrument, availableKeys]);

  const book = activeKey ? state?.orderbooks?.[activeKey] : undefined;
  const parts = activeKey ? parseVenueBookKey(activeKey) : null;

  // Polymarket-style book: prices in cents, "Buy"/"Sell" pills at the touch,
  // last+spread row in cents, and "Total" column shows cumulative *dollar
  // cost* (Σ price × size) instead of cumulative shares. Detected from the
  // canonical instrument key (`<slug>/usdc-prediction`) which the engine
  // assigns to every prediction market. Other venues stay on the original
  // ladder layout.
  const isPrediction = useMemo(() => {
    const inst = (parts?.instrument ?? "").toLowerCase();
    return inst.endsWith("-prediction") || inst.includes("/usdc-prediction");
  }, [parts?.instrument]);
  const rows = useMemo(
    () => buildRows(book, depth, isPrediction),
    [book, depth, isPrediction],
  );
  const ageMs = useAge(book?.received_at_ms);

  return (
    <div className="card">
      <div className="card-header flex-wrap gap-2">
        <div className="flex items-center gap-2">
          <span className="text-sm font-semibold">Order book</span>
          {parts ? (
            <span className="pill max-w-[50ch] truncate font-mono">
              {displayLabel ?? `${parts.venue} · ${parts.instrument}`}
            </span>
          ) : (
            <span className="pill">no feed</span>
          )}
          {book && (
            <span className="pill" title="publisher sequence">
              seq {book.sequence}
            </span>
          )}
          {book && ageMs !== null && (
            <span
              className={clsx(
                "pill",
                ageMs > 3000 ? "text-warn" : "text-ink-muted",
              )}
              title={`snapshot age (ms)`}
            >
              {ageMs < 1000 ? `${ageMs}ms` : `${(ageMs / 1000).toFixed(1)}s`}
            </span>
          )}
        </div>
        <div className="flex items-center gap-1">
          {DEPTH_OPTIONS.map((d) => (
            <button
              key={d}
              type="button"
              onClick={() => setDepth(d)}
              className={clsx(
                "rounded-md border px-2 py-0.5 text-[11px] transition-colors",
                depth === d
                  ? "border-brand-500 bg-brand-500/15 text-ink-high"
                  : "border-edge bg-bg-sunk/40 text-ink-muted hover:text-ink-high",
              )}
            >
              {d}
            </button>
          ))}
        </div>
      </div>

      {!book ? (
        <div className="card-body text-sm text-ink-muted">
          {availableKeys.length === 0
            ? "no L2 feed yet — enable an instrument in markets."
            : `no book for ${selectedVenue || "—"} · ${selectedInstrument || "—"}.`}
        </div>
      ) : (
        <div className="card-body space-y-3">
          <Ladder
            rows={rows}
            onClickPrice={(side, price) => onClickPrice?.(side, price)}
            predictionStyle={isPrediction}
          />
          <Footer book={book} rows={rows} predictionStyle={isPrediction} />
        </div>
      )}
    </div>
  );
}

interface Row {
  side: "bid" | "ask";
  price: string;
  size: string;
  cumulative: string;
  /** 0..1 fraction of cumulative depth relative to side max, for the depth bar. */
  fill: number;
}

function buildRows(
  book: OrderBook | undefined,
  depth: number,
  predictionStyle: boolean,
) {
  if (!book) {
    return { asks: [] as Row[], bids: [] as Row[], mid: null as number | null };
  }

  const trimmedAsks = book.asks.slice(0, depth);
  const trimmedBids = book.bids.slice(0, depth);

  const asks = accumulate(trimmedAsks, "ask", predictionStyle);
  const bids = accumulate(trimmedBids, "bid", predictionStyle);

  const topBid = Number(trimmedBids[0]?.price);
  const topAsk = Number(trimmedAsks[0]?.price);
  const mid =
    Number.isFinite(topBid) && Number.isFinite(topAsk)
      ? (topBid + topAsk) / 2
      : null;

  return {
    asks: [...asks].reverse(), // render worst ask at top, best ask at bottom (touching the spread)
    bids,
    mid,
  };
}

/// Accumulate a side's levels into rows. For prediction markets the running
/// total is the cumulative *dollar cost* (Σ price × size in USDC) — matches
/// what Polymarket shows in the "Total" column. For other venues we keep
/// cumulative shares, which is what the existing CEX ladder has always
/// displayed.
function accumulate(
  levels: Level[],
  side: "bid" | "ask",
  predictionStyle: boolean,
): Row[] {
  let running = 0;
  const raw = levels.map((lvl) => {
    const sz = Number(lvl.size);
    const px = Number(lvl.price);
    const safeSz = Number.isFinite(sz) ? sz : 0;
    const safePx = Number.isFinite(px) ? px : 0;
    running += predictionStyle ? safeSz * safePx : safeSz;
    return { lvl, cumulative: running };
  });
  const maxCum = raw.length ? raw[raw.length - 1].cumulative : 0;
  return raw.map(({ lvl, cumulative }) => ({
    side,
    price: lvl.price,
    size: lvl.size,
    cumulative: String(cumulative),
    fill: maxCum > 0 ? cumulative / maxCum : 0,
  }));
}

function Ladder({
  rows,
  onClickPrice,
  predictionStyle,
}: {
  rows: { asks: Row[]; bids: Row[]; mid: number | null };
  onClickPrice: (side: "bid" | "ask", price: string) => void;
  predictionStyle: boolean;
}) {
  const { asks, bids, mid } = rows;
  const hasData = asks.length > 0 || bids.length > 0;

  if (!hasData) {
    return <div className="text-sm text-ink-muted">book is empty.</div>;
  }

  // Polymarket-style mid row: "Last: 45¢   Spread: 1¢" (we approximate "Last"
  // with mid price since we don't carry a last-trade feed).
  const renderMidRow = () => {
    if (mid === null) return null;
    if (predictionStyle) {
      const bestBid = Number(bids[0]?.price);
      const bestAsk = Number(asks[asks.length - 1]?.price);
      const spread =
        Number.isFinite(bestBid) && Number.isFinite(bestAsk)
          ? bestAsk - bestBid
          : NaN;
      return (
        <div className="flex items-center justify-between border-y border-edge bg-bg-elevated px-3 py-1.5 text-[11px] text-ink-muted">
          <span>
            <span className="uppercase tracking-wider">Last:</span>{" "}
            <span className="metric text-ink-high">{fmtCents(mid)}</span>
          </span>
          <span>
            <span className="uppercase tracking-wider">Spread:</span>{" "}
            <span className="metric text-ink-high">
              {Number.isFinite(spread) ? fmtCents(spread) : "–"}
            </span>
          </span>
        </div>
      );
    }
    return (
      <div className="flex items-center justify-between border-y border-edge bg-bg-elevated px-3 py-1.5 text-[11px] text-ink-muted">
        <span className="uppercase tracking-wider">Mid</span>
        <span className="metric text-sm text-ink-high">{fmtNum(mid)}</span>
      </div>
    );
  };

  // Best ask / best bid touch indices, used to anchor the "Sell" / "Buy"
  // pills on the row right at the spread (matches Polymarket's UI).
  const bestAskIdx = asks.length - 1; // asks were reversed, so best is at the bottom
  const bestBidIdx = 0;

  const headerLabels = predictionStyle
    ? { price: "Price", size: "Shares", total: "Total" }
    : { price: "Price", size: "Size", total: "Total" };

  return (
    <div className="overflow-hidden rounded-lg border border-edge/70">
      <div className="grid grid-cols-[1fr_1fr_1fr] border-b border-edge/70 bg-bg-sunk/40 px-3 py-1.5 text-[10px] uppercase tracking-wider text-ink-muted">
        <span>{headerLabels.price}</span>
        <span className="text-right">{headerLabels.size}</span>
        <span className="text-right">{headerLabels.total}</span>
      </div>

      <div className="divide-y divide-edge/30 bg-bg-sunk/20">
        {asks.map((r, i) => (
          <LadderRow
            key={`a${i}`}
            row={r}
            onClick={() => onClickPrice("ask", r.price)}
            predictionStyle={predictionStyle}
            badge={predictionStyle && i === bestAskIdx ? "Sell" : null}
          />
        ))}
      </div>

      {renderMidRow()}

      <div className="divide-y divide-edge/30 bg-bg-sunk/20">
        {bids.map((r, i) => (
          <LadderRow
            key={`b${i}`}
            row={r}
            onClick={() => onClickPrice("bid", r.price)}
            predictionStyle={predictionStyle}
            badge={predictionStyle && i === bestBidIdx ? "Buy" : null}
          />
        ))}
      </div>
    </div>
  );
}

function LadderRow({
  row,
  onClick,
  predictionStyle,
  badge,
}: {
  row: Row;
  onClick: () => void;
  predictionStyle: boolean;
  badge: "Buy" | "Sell" | null;
}) {
  const isBid = row.side === "bid";
  const pct = `${(row.fill * 100).toFixed(2)}%`;
  const priceText = predictionStyle
    ? fmtCents(row.price)
    : fmtNum(row.price);
  return (
    <button
      type="button"
      onClick={onClick}
      className="relative grid w-full grid-cols-[1fr_1fr_1fr] items-center px-3 py-1 text-right font-mono text-xs tabular-nums transition-colors hover:bg-bg-elevated/40"
    >
      <span
        aria-hidden
        className={clsx(
          "absolute inset-y-0 opacity-25",
          isBid ? "right-0 bg-bull" : "right-0 bg-bear",
        )}
        style={{ width: pct }}
      />
      <span
        className={clsx(
          "relative flex items-center gap-2 text-left",
          isBid ? "text-bull" : "text-bear",
        )}
      >
        {badge && (
          <span
            className={clsx(
              "rounded px-1.5 py-0.5 text-[10px] font-semibold uppercase tracking-wider text-white",
              badge === "Buy" ? "bg-bull" : "bg-bear",
            )}
          >
            {badge}
          </span>
        )}
        {priceText}
      </span>
      <span className="relative text-ink-high">{fmtNum(row.size, 4)}</span>
      <span className="relative text-ink-muted">
        {predictionStyle ? fmtUsd(row.cumulative) : fmtNum(row.cumulative, 4)}
      </span>
    </button>
  );
}

/// USDC-denominated cumulative cost — Polymarket-style "$1,249.81". Uses
/// fixed 2 decimals so successive rows align column-wise.
function fmtUsd(v: number | string): string {
  const n = typeof v === "number" ? v : Number(v);
  if (!Number.isFinite(n)) return "$0.00";
  return `$${n.toLocaleString("en-US", {
    minimumFractionDigits: 2,
    maximumFractionDigits: 2,
  })}`;
}

/// Format a 0..1 USDC-per-share price as cents — `0.49` → `49¢`,
/// `0.015` → `1.5¢`. Matches Polymarket's UI convention: whole cents render
/// without a decimal, fractional cents (the CLOB tick is 0.1¢ for sub-10¢
/// markets) keep one decimal. Tolerates string inputs because the engine
/// passes `Decimal` strings through.
function fmtCents(v: number | string): string {
  const n = typeof v === "number" ? v : Number(v);
  if (!Number.isFinite(n)) return "–";
  const cents = n * 100;
  const rounded = Math.round(cents);
  // 0.05 epsilon is safely below the 0.1¢ tick so genuine half-cents stay
  // formatted with a decimal while integer cents render clean.
  return Math.abs(cents - rounded) < 0.05
    ? `${rounded}¢`
    : `${cents.toFixed(1)}¢`;
}

function Footer({
  book,
  rows,
  predictionStyle,
}: {
  book: OrderBook;
  rows: { asks: Row[]; bids: Row[]; mid: number | null };
  predictionStyle: boolean;
}) {
  const bestBid = Number(book.bids[0]?.price);
  const bestAsk = Number(book.asks[0]?.price);
  const spread =
    Number.isFinite(bestBid) && Number.isFinite(bestAsk)
      ? bestAsk - bestBid
      : NaN;

  const bidDepth = Number(rows.bids[rows.bids.length - 1]?.cumulative ?? 0);
  const askDepth = Number(rows.asks[0]?.cumulative ?? 0); // asks are reversed, deepest cumulative is at index 0
  const imbalance =
    bidDepth + askDepth > 0
      ? ((bidDepth - askDepth) / (bidDepth + askDepth)) * 100
      : null;

  const spreadValue = Number.isFinite(spread)
    ? predictionStyle
      ? fmtCents(spread)
      : fmtNum(spread)
    : "–";

  return (
    <div className="grid grid-cols-2 gap-2 text-xs sm:grid-cols-4">
      <Stat label="Spread" value={spreadValue} />
      <Stat label="Spread bps" value={pctDiff(bestAsk, bestBid)} />
      <Stat
        label={`Bid depth (${rows.bids.length})`}
        value={predictionStyle ? fmtUsd(bidDepth) : fmtNum(bidDepth, 4)}
        tone="bull"
      />
      <Stat
        label={`Ask depth (${rows.asks.length})`}
        value={predictionStyle ? fmtUsd(askDepth) : fmtNum(askDepth, 4)}
        tone="bear"
      />
      {imbalance !== null && (
        <div className="col-span-2 sm:col-span-4">
          <ImbalanceBar imbalance={imbalance} />
        </div>
      )}
    </div>
  );
}

function Stat({
  label,
  value,
  tone,
}: {
  label: string;
  value: string;
  tone?: "bull" | "bear";
}) {
  return (
    <div>
      <div className="text-[10px] uppercase tracking-wider text-ink-muted">
        {label}
      </div>
      <div
        className={clsx(
          "metric text-sm",
          tone === "bull"
            ? "text-bull"
            : tone === "bear"
              ? "text-bear"
              : "text-ink-high",
        )}
      >
        {value}
      </div>
    </div>
  );
}

function ImbalanceBar({ imbalance }: { imbalance: number }) {
  const bidPct = Math.max(0, Math.min(100, 50 + imbalance / 2));
  const askPct = 100 - bidPct;
  return (
    <div>
      <div className="mb-1 flex justify-between text-[10px] uppercase tracking-wider text-ink-muted">
        <span>Bid / Ask imbalance</span>
        <span className="metric text-ink-high">
          {imbalance >= 0 ? "+" : ""}
          {imbalance.toFixed(1)}%
        </span>
      </div>
      <div className="flex h-1.5 overflow-hidden rounded-full bg-bg-sunk">
        <div className="bg-bull" style={{ width: `${bidPct}%` }} />
        <div className="bg-bear" style={{ width: `${askPct}%` }} />
      </div>
    </div>
  );
}

function useAge(receivedAtMs: number | undefined): number | null {
  const [now, setNow] = useState(() => Date.now());
  useEffect(() => {
    if (receivedAtMs === undefined) return;
    const id = window.setInterval(() => setNow(Date.now()), 500);
    return () => window.clearInterval(id);
  }, [receivedAtMs]);
  if (receivedAtMs === undefined) return null;
  return Math.max(0, now - receivedAtMs);
}
