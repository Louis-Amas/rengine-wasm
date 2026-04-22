"use client";

import { useEffect, useMemo, useState } from "react";
import useSWR from "swr";
import clsx from "clsx";
import { AccountSelect } from "@/components/AccountSelect";
import { accountKeyToString, collectAccounts } from "@/lib/accounts";
import type { RengineState } from "@/lib/types";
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

const PAGE_SIZES = [10, 25, 50, 100] as const;

const fetcher = async (url: string): Promise<TradeRow[]> => {
  const r = await fetch(url, { cache: "no-store" });
  if (!r.ok) {
    const body = await r.text();
    throw new Error(`trades ${r.status}: ${body}`);
  }
  return r.json();
};

export function TradesPanel({ state }: { state: RengineState | undefined }) {
  const accounts = useMemo(() => collectAccounts(state), [state]);
  const [selected, setSelected] = useState("");
  const [pageSize, setPageSize] = useState<number>(25);
  const [page, setPage] = useState(0);

  useEffect(() => {
    if (!selected && accounts.length > 0) {
      setSelected(accountKeyToString(accounts[0]));
    }
  }, [accounts, selected]);

  useEffect(() => {
    setPage(0);
  }, [selected, pageSize]);

  const { data, error, isLoading, mutate } = useSWR<TradeRow[]>(
    selected ? `/api/trades?account=${encodeURIComponent(selected)}` : null,
    fetcher,
    { refreshInterval: 5000, keepPreviousData: true },
  );

  const rows = data ?? [];
  const totalPages = Math.max(1, Math.ceil(rows.length / pageSize));
  const safePage = Math.min(page, totalPages - 1);
  const start = safePage * pageSize;
  const pageRows = rows.slice(start, start + pageSize);

  return (
    <div className="card overflow-hidden">
      <div className="card-header flex-wrap gap-2">
        <div className="flex items-center gap-2">
          <span className="text-sm font-semibold">trades</span>
          <span className="pill">
            {rows.length} fill{rows.length === 1 ? "" : "s"}
          </span>
        </div>
        <div className="flex items-center gap-2">
          <AccountSelect
            accounts={accounts}
            value={selected}
            onChange={setSelected}
            placeholder="select account"
          />
          <select
            className="field"
            value={pageSize}
            onChange={(e) => setPageSize(Number(e.target.value))}
            aria-label="rows per page"
          >
            {PAGE_SIZES.map((n) => (
              <option key={n} value={n}>
                {n}/page
              </option>
            ))}
          </select>
          <button
            type="button"
            onClick={() => mutate()}
            className="btn-ghost text-xs"
          >
            refresh
          </button>
        </div>
      </div>

      {error ? (
        <div className="card-body text-sm text-bear">
          {(error as Error).message}
        </div>
      ) : !selected ? (
        <div className="card-body text-center text-sm text-ink-muted">
          pick an account to see its trades
        </div>
      ) : rows.length === 0 ? (
        <div className="p-8 text-center text-sm text-ink-muted">
          {isLoading ? "loading…" : "no trades for this account"}
        </div>
      ) : (
        <>
          <div className="max-h-[50vh] overflow-auto">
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
                {pageRows.map((t) => {
                  const size = Number(t.size);
                  const price = Number(t.price);
                  const notional =
                    Number.isFinite(size) && Number.isFinite(price)
                      ? size * price
                      : NaN;
                  const sideLower = t.side.toLowerCase();
                  const isBid = sideLower === "bid" || sideLower === "buy";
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
          <Pager
            page={safePage}
            totalPages={totalPages}
            shown={pageRows.length}
            total={rows.length}
            onPage={setPage}
          />
        </>
      )}
    </div>
  );
}

function Pager({
  page,
  totalPages,
  shown,
  total,
  onPage,
}: {
  page: number;
  totalPages: number;
  shown: number;
  total: number;
  onPage: (p: number) => void;
}) {
  return (
    <div className="flex items-center justify-between border-t border-edge/40 bg-bg-sunk/30 px-3 py-2 text-[11px] text-ink-muted">
      <span>
        showing {shown} of {total}
      </span>
      <div className="flex items-center gap-2">
        <button
          type="button"
          onClick={() => onPage(Math.max(0, page - 1))}
          disabled={page === 0}
          className="btn-ghost px-2 py-0.5 text-[11px] disabled:opacity-40"
        >
          prev
        </button>
        <span>
          page {page + 1} / {totalPages}
        </span>
        <button
          type="button"
          onClick={() => onPage(Math.min(totalPages - 1, page + 1))}
          disabled={page >= totalPages - 1}
          className="btn-ghost px-2 py-0.5 text-[11px] disabled:opacity-40"
        >
          next
        </button>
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
