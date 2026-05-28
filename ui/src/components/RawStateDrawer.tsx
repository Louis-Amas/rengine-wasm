"use client";

import { useState } from "react";
import clsx from "clsx";
import type { RengineState } from "@/lib/types";

function sortKeysDeep(value: unknown): unknown {
  if (Array.isArray(value)) return value.map(sortKeysDeep);
  if (value && typeof value === "object") {
    return Object.keys(value as Record<string, unknown>)
      .sort()
      .reduce<Record<string, unknown>>((acc, key) => {
        acc[key] = sortKeysDeep((value as Record<string, unknown>)[key]);
        return acc;
      }, {});
  }
  return value;
}

export function RawStateDrawer({ state }: { state: RengineState | undefined }) {
  const [open, setOpen] = useState(false);
  return (
    <div className="card">
      <button
        type="button"
        onClick={() => setOpen((v) => !v)}
        className="card-header w-full cursor-pointer hover:bg-bg-sunk/40"
      >
        <span className="text-sm font-semibold">Raw state</span>
        <span className="pill">{open ? "hide" : "show"}</span>
      </button>
      <div
        className={clsx(
          "transition-all",
          open ? "max-h-[60vh] overflow-auto" : "max-h-0 overflow-hidden",
        )}
      >
        <pre className="metric p-4 text-[11px] leading-relaxed text-ink-muted">
          {JSON.stringify(sortKeysDeep(state ?? {}), null, 2)}
        </pre>
      </div>
    </div>
  );
}
