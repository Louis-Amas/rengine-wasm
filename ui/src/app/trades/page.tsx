"use client";

import { useEffect, useMemo, useState } from "react";
import useSWR from "swr";
import clsx from "clsx";
import { PageNav } from "@/components/PageNav";
import { AccountSelect } from "@/components/AccountSelect";
import { accountKeyToString, collectAccounts } from "@/lib/accounts";
import { useRengineState } from "@/lib/useRengineState";
import { fmtNum } from "@/lib/format";

interface TradeRow {
  received_at: string;
  emitted_at: string;
  order_id: number;
  trade_id: number;
  account: string;
  base: string;
  quote: string;
  side: string;
  market_type: string;
  price: string;
  size: string;
  fee: string;
  fee_symbol: string;
}

const fetcher = async (url: string): Promise<TradeRow[]> => {
  const r = await fetch(url, { cache: "no-store" });
  if (!r.ok) {
    const body = await r.text();
    throw new Error(`trades ${r.status}: ${body}`);
  }
  return r.json();
};

export default function TradesPage() {
  const { data: state } = useRengineState(5000);
  const accounts = useMemo(() => collectAccounts(state), [state]);
  const [selected, setSelected] = useState("");

  // Auto-pick the first account when one becomes available — saves operators
  // one click when they land on the page and there's only ever one choice.
  useEffect(() => {
    if (!selected && accounts.length > 0) {
      setSelected(accountKeyToString(accounts[0]));
    }
  }, [accounts, selected]);

  const {
    data: trades,
    error,
    isLoading,
    mutate,
  } = useSWR<TradeRow[]>(
    selected ? `/api/trades?account=${encodeURIComponent(selected)}` : null,
    fetcher,
    { refreshInterval: 5000, keepPreviousData: true },
  );

  return (
    <>
      <PageNav />
      <header className="mb-4 flex flex-wrap items-end justify-between gap-3">
        <div>
          <h1 className="text-lg font-semibold text-ink-high">trades</h1>
          <p className="text-xs text-ink-muted">
            history of fills the engine has seen for an account
          </p>
        </div>
        <div className="flex items-end gap-2">
          <AccountSelect
            accounts={accounts}
            value={selected}
            onChange={setSelected}
            placeholder="select account"
          />
          <button
            type="button"
            onClick={() => mutate()}
            className="btn-ghost text-xs"
          >
            refresh
          </button>
        </div>
      </header>

      {error ? (
        <div className="card">
          <div className="card-body text-sm text-bear">
            {(error as Error).message}
          </div>
        </div>
      ) : !selected ? (
        <EmptyState label="pick an account to see its trades" />
      ) : (
        <TradesTable rows={trades ?? []} loading={isLoading} />
      )}
    </>
  );
}

function TradesTable({
  rows,
  loading,
}: {
  rows: TradeRow[];
  loading: boolean;
}) {
  return (
    <div className="card overflow-hidden">
      <div className="card-header">
        <span className="text-sm font-semibold">fills</span>
        <span className="pill">
          {rows.length} trade{rows.length === 1 ? "" : "s"}
        </span>
      </div>
      {rows.length === 0 ? (
        <div className="p-8 text-center text-sm text-ink-muted">
          {loading ? "loading…" : "no trades for this account"}
        </div>
      ) : (
        <div className="max-h-[70vh] overflow-auto">
          <table className="w-full text-left text-xs">
            <thead className="sticky top-0 z-10 bg-bg-elevated/95 text-[11px] uppercase tracking-wider text-ink-muted backdrop-blur">
              <tr>
                <th className="px-3 py-2">emitted</th>
                <th className="px-3 py-2">pair</th>
                <th className="px-3 py-2">mkt</th>
                <th className="px-3 py-2">side</th>
                <th className="px-3 py-2 text-right">size</th>
                <th className="px-3 py-2 text-right">price</th>
                <th className="px-3 py-2 text-right">notional</th>
                <th className="px-3 py-2 text-right">fee</th>
                <th className="px-3 py-2 text-right">order id</th>
                <th className="px-3 py-2 text-right">trade id</th>
              </tr>
            </thead>
            <tbody className="divide-y divide-edge/40">
              {rows.map((t) => {
                const size = Number(t.size);
                const price = Number(t.price);
                const notional = Number.isFinite(size) && Number.isFinite(price)
                  ? size * price
                  : NaN;
                const sideLower = t.side.toLowerCase();
                const isBid =
                  sideLower === "bid" || sideLower === "buy";
                return (
                  <tr
                    key={`${t.trade_id}-${t.order_id}`}
                    className="hover:bg-bg-sunk/40"
                  >
                    <td className="whitespace-nowrap px-3 py-1.5 text-ink-muted">
                      {formatTs(t.emitted_at)}
                    </td>
                    <td className="px-3 py-1.5 font-medium text-ink-high">
                      {t.base}/{t.quote}
                    </td>
                    <td className="px-3 py-1.5 text-ink-muted">
                      {t.market_type.toLowerCase()}
                    </td>
                    <td
                      className={clsx(
                        "px-3 py-1.5 font-medium",
                        isBid ? "text-bull" : "text-bear",
                      )}
                    >
                      {isBid ? "bid" : "ask"}
                    </td>
                    <td className="metric px-3 py-1.5 text-right">
                      {fmtNum(t.size, 6)}
                    </td>
                    <td className="metric px-3 py-1.5 text-right">
                      {fmtNum(t.price, 6)}
                    </td>
                    <td className="metric px-3 py-1.5 text-right text-ink-muted">
                      {Number.isFinite(notional) ? fmtNum(notional, 2) : "–"}
                    </td>
                    <td className="metric px-3 py-1.5 text-right text-ink-muted">
                      {fmtNum(t.fee, 6)} {t.fee_symbol}
                    </td>
                    <td className="metric px-3 py-1.5 text-right text-ink-dim">
                      {t.order_id}
                    </td>
                    <td className="metric px-3 py-1.5 text-right text-ink-dim">
                      {t.trade_id}
                    </td>
                  </tr>
                );
              })}
            </tbody>
          </table>
        </div>
      )}
    </div>
  );
}

function EmptyState({ label }: { label: string }) {
  return (
    <div className="card">
      <div className="card-body text-center text-sm text-ink-muted">
        {label}
      </div>
    </div>
  );
}

function formatTs(raw: string): string {
  const d = new Date(raw);
  if (Number.isNaN(d.getTime())) return raw;
  return d.toLocaleString(undefined, {
    year: "2-digit",
    month: "2-digit",
    day: "2-digit",
    hour: "2-digit",
    minute: "2-digit",
    second: "2-digit",
  });
}
