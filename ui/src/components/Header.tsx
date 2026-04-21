"use client";

import Link from "next/link";
import clsx from "clsx";

interface HeaderProps {
  status: "ok" | "error" | "loading";
  updatedAt?: Date;
  refreshMs: number;
  onRefreshChange: (ms: number) => void;
}

const REFRESH_OPTIONS: { label: string; value: number }[] = [
  { label: "500ms", value: 500 },
  { label: "1s", value: 1000 },
  { label: "2s", value: 2000 },
  { label: "5s", value: 5000 },
  { label: "paused", value: 0 },
];

export function Header({
  status,
  updatedAt,
  refreshMs,
  onRefreshChange,
}: HeaderProps) {
  return (
    <header className="mb-6 flex flex-wrap items-center justify-between gap-4">
      <div className="flex items-center gap-3">
        <div className="relative size-8">
          <div className="absolute inset-0 rounded-lg bg-gradient-to-br from-brand-500 via-brand-600 to-bull blur-sm opacity-70" />
          <div className="relative grid size-8 place-items-center rounded-lg border border-edge bg-bg-sunk font-mono text-sm font-bold">
            R
          </div>
        </div>
        <div>
          <div className="flex items-center gap-2 text-sm font-semibold text-ink-high">
            rengine
            <span className="pill">control</span>
          </div>
          <div className="text-xs text-ink-muted">
            live state · orderbook · positions · strategies
          </div>
        </div>
      </div>

      <div className="flex items-center gap-4 text-xs text-ink-muted">
        <Link
          href="/trades"
          className="rounded-md border border-edge bg-bg-elevated px-3 py-1.5 text-xs text-ink-muted hover:text-ink-high hover:border-brand-500"
        >
          trades
        </Link>
        <Link
          href="/exposures"
          className="rounded-md border border-edge bg-bg-elevated px-3 py-1.5 text-xs text-ink-muted hover:text-ink-high hover:border-brand-500"
        >
          exposures
        </Link>
        <Link
          href="/markets"
          className="rounded-md border border-edge bg-bg-elevated px-3 py-1.5 text-xs text-ink-muted hover:text-ink-high hover:border-brand-500"
        >
          markets
        </Link>
        <Link
          href="/components"
          className="rounded border border-edge bg-bg-elevated px-3 py-1.5 font-medium text-ink-high hover:border-brand-500 hover:text-brand-500"
        >
          components
        </Link>
        <div className="flex items-center gap-2">
          <span
            className={clsx(
              "inline-block size-2 rounded-full",
              status === "ok" && "bg-bull shadow-[0_0_8px] shadow-bull/70",
              status === "loading" && "bg-warn animate-pulse-soft",
              status === "error" && "bg-bear",
            )}
          />
          <span className="font-medium text-ink-high">
            {status === "ok" && "connected"}
            {status === "loading" && "connecting…"}
            {status === "error" && "disconnected"}
          </span>
          {updatedAt && status === "ok" && (
            <span className="text-ink-dim">
              · {updatedAt.toLocaleTimeString()}
            </span>
          )}
        </div>

        <div className="flex items-center gap-1 rounded-md border border-edge bg-bg-elevated p-1">
          {REFRESH_OPTIONS.map((opt) => (
            <button
              type="button"
              key={opt.value}
              onClick={() => onRefreshChange(opt.value)}
              className={clsx(
                "rounded px-2 py-1 text-[11px] font-medium transition-colors",
                refreshMs === opt.value
                  ? "bg-brand-500 text-white"
                  : "text-ink-muted hover:bg-bg-sunk hover:text-ink-high",
              )}
            >
              {opt.label}
            </button>
          ))}
        </div>
      </div>
    </header>
  );
}
