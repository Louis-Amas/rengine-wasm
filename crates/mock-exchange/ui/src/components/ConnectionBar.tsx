"use client";

import clsx from "clsx";
import type { WsStatus } from "@/lib/useMockWs";

export function ConnectionBar({
  status,
  lastEventAt,
  httpUrl,
  wsUrl,
}: {
  status: WsStatus;
  lastEventAt?: number;
  httpUrl: string;
  wsUrl: string;
}) {
  return (
    <header className="mb-6 flex flex-wrap items-center justify-between gap-4">
      <div className="flex items-center gap-3">
        <div className="relative size-8">
          <div className="absolute inset-0 rounded-lg bg-gradient-to-br from-brand-500 to-bull blur-sm opacity-70" />
          <div className="relative grid size-8 place-items-center rounded-lg border border-edge bg-bg-sunk font-mono text-sm font-bold">
            M
          </div>
        </div>
        <div>
          <div className="flex items-center gap-2 text-sm font-semibold">
            mock exchange
            <span className="pill">control</span>
          </div>
          <div className="text-xs text-ink-muted">
            live feeds from the in-process matching engine
          </div>
        </div>
      </div>

      <div className="flex flex-wrap items-center gap-4 text-xs text-ink-muted">
        <div className="flex items-center gap-2">
          <span
            className={clsx(
              "inline-block size-2 rounded-full",
              status === "open" && "bg-bull shadow-[0_0_8px] shadow-bull/70",
              status === "connecting" && "bg-warn animate-pulse",
              (status === "closed" || status === "error" || status === "idle") && "bg-bear",
            )}
          />
          <span className="font-medium text-ink-high">ws: {status}</span>
          {lastEventAt && (
            <span className="text-ink-dim">
              · last {new Date(lastEventAt).toLocaleTimeString()}
            </span>
          )}
        </div>
        <span className="metric">HTTP {httpUrl}</span>
        <span className="metric">WS {wsUrl}</span>
      </div>
    </header>
  );
}
