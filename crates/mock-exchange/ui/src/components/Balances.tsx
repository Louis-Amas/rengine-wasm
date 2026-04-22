"use client";

import type { Balance } from "@/lib/types";
import { fmtNum } from "@/lib/format";

interface Props {
  balances: Balance[];
  account: string;
}

export function Balances({ balances, account }: Props) {
  return (
    <div className="card">
      <div className="card-header">
        <span className="text-sm font-semibold">Balances</span>
        <span className="pill metric">{account}</span>
      </div>
      <div className="max-h-60 overflow-y-auto p-2">
        {balances.length === 0 ? (
          <div className="p-4 text-center text-sm text-ink-muted">
            no balances
          </div>
        ) : (
          <div className="divide-y divide-edge/40">
            {balances
              .slice()
              .sort((a, b) => a.currency.localeCompare(b.currency))
              .map((b) => (
                <div
                  key={b.currency}
                  className="flex items-center justify-between px-3 py-2 text-sm"
                >
                  <span className="font-semibold">{b.currency}</span>
                  <div className="metric text-right">
                    <div>{fmtNum(b.total, 6)}</div>
                    {Number(b.locked) > 0 && (
                      <div className="text-[10px] text-ink-muted">
                        locked {fmtNum(b.locked, 6)}
                      </div>
                    )}
                  </div>
                </div>
              ))}
          </div>
        )}
      </div>
    </div>
  );
}
