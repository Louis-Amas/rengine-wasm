"use client";

import { parseBalanceKey, type RengineState } from "@/lib/types";
import { fmtNum } from "@/lib/format";

export function BalancesPanel({ state }: { state: RengineState | undefined }) {
  const rows = Object.entries(state?.balances ?? {})
    .map(([key, amount]) => ({
      key,
      amount,
      parts: parseBalanceKey(key),
    }))
    .filter((r) => r.parts && Number(r.amount) !== 0);

  const grouped = new Map<string, typeof rows>();
  for (const r of rows) {
    const account = `${r.parts!.venue}|${r.parts!.marketType}|${r.parts!.accountId}`;
    if (!grouped.has(account)) grouped.set(account, []);
    grouped.get(account)!.push(r);
  }

  return (
    <div className="card">
      <div className="card-header">
        <span className="text-sm font-semibold">Balances</span>
        <span className="pill">
          {grouped.size} account{grouped.size === 1 ? "" : "s"}
        </span>
      </div>
      <div className="max-h-80 overflow-y-auto p-2">
        {grouped.size === 0 ? (
          <div className="p-4 text-center text-sm text-ink-muted">
            no balances
          </div>
        ) : (
          [...grouped.entries()].map(([account, entries]) => (
            <div key={account} className="mb-2 last:mb-0">
              <div className="flex items-center justify-between px-3 py-1 text-[11px] uppercase tracking-wider text-ink-muted">
                <span className="truncate">{account}</span>
                <span>{entries.length} asset{entries.length === 1 ? "" : "s"}</span>
              </div>
              <div className="divide-y divide-edge/40 rounded-md border border-edge/60 bg-bg-sunk/40">
                {entries
                  .sort((a, b) =>
                    (a.parts!.symbol ?? "").localeCompare(b.parts!.symbol ?? ""),
                  )
                  .map((e) => (
                    <div
                      key={e.key}
                      className="flex items-center justify-between px-3 py-1.5 text-sm"
                    >
                      <span className="font-medium text-ink-high">
                        {e.parts!.symbol}
                      </span>
                      <span className="metric text-ink-muted">
                        {fmtNum(e.amount, 6)}
                      </span>
                    </div>
                  ))}
              </div>
            </div>
          ))
        )}
      </div>
    </div>
  );
}
