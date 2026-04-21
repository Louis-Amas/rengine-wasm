"use client";

import { useEffect, useMemo, useState } from "react";
import useSWR from "swr";
import { PageNav } from "@/components/PageNav";
import { AccountSelect } from "@/components/AccountSelect";
import {
  OverrideExposureDialog,
  type OverridePrefill,
} from "@/components/OverrideExposureDialog";
import { accountKeyToString, collectAccounts } from "@/lib/accounts";
import { useRengineState } from "@/lib/useRengineState";
import { fmtNum, fmtSigned } from "@/lib/format";

interface ExposureRow {
  account: string;
  base: string;
  quote: string;
  base_exposure: string;
  quote_exposure: string;
  at: string;
  latest_emitted_at: string;
}

interface OverrideRow {
  account: string;
  symbol: string;
  amount: string;
}

const fetcher = async <T,>(url: string): Promise<T> => {
  const r = await fetch(url, { cache: "no-store" });
  if (!r.ok) {
    const body = await r.text();
    throw new Error(`${r.status}: ${body}`);
  }
  return r.json() as Promise<T>;
};

export default function ExposuresPage() {
  const { data: state } = useRengineState(5000);
  const accounts = useMemo(() => collectAccounts(state), [state]);
  const [selected, setSelected] = useState("");
  const [dialogOpen, setDialogOpen] = useState(false);
  const [prefill, setPrefill] = useState<OverridePrefill | undefined>();

  useEffect(() => {
    if (!selected && accounts.length > 0) {
      setSelected(accountKeyToString(accounts[0]));
    }
  }, [accounts, selected]);

  const exposuresKey = selected
    ? `/api/exposures?account=${encodeURIComponent(selected)}`
    : null;
  const overridesKey = selected
    ? `/api/exposures/overrides?account=${encodeURIComponent(selected)}`
    : null;

  const {
    data: exposures,
    error: expError,
    mutate: mutateExposures,
  } = useSWR<ExposureRow[]>(exposuresKey, fetcher, {
    refreshInterval: 5000,
    keepPreviousData: true,
  });

  const {
    data: overrides,
    error: ovError,
    mutate: mutateOverrides,
  } = useSWR<OverrideRow[]>(overridesKey, fetcher, {
    refreshInterval: 5000,
    keepPreviousData: true,
  });

  const liveExposuresByAccount = useMemo(() => {
    const map: Record<string, Record<string, string>> = {};
    for (const [key, amount] of Object.entries(state?.spot_exposures ?? {})) {
      const parts = key.split("|");
      if (parts.length < 4) continue;
      const [venue, marketType, accountId, ...rest] = parts;
      const acc = `${venue}|${marketType}|${accountId}`;
      const symbol = rest.join("|");
      map[acc] ||= {};
      map[acc][symbol] = amount;
    }
    return map;
  }, [state]);

  const deleteOverride = async (account: string, symbol: string) => {
    if (!confirm(`Delete override for ${symbol} on ${account}?`)) return;
    const qs = new URLSearchParams({ account, symbol }).toString();
    const r = await fetch(`/api/exposures/overrides?${qs}`, {
      method: "DELETE",
    });
    if (!r.ok) {
      alert(`delete failed: ${r.status} ${await r.text()}`);
      return;
    }
    await mutateOverrides();
  };

  const openOverrideDialog = (p?: OverridePrefill) => {
    setPrefill(p);
    setDialogOpen(true);
  };

  return (
    <>
      <PageNav />
      <header className="mb-4 flex flex-wrap items-end justify-between gap-3">
        <div>
          <h1 className="text-lg font-semibold text-ink-high">exposures</h1>
          <p className="text-xs text-ink-muted">
            trade-derived net position per base/quote · with manual overrides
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
            onClick={() => openOverrideDialog(selected ? { account: selected, symbol: "" } : undefined)}
            className="btn-primary text-xs"
          >
            override exposure
          </button>
        </div>
      </header>

      {!selected ? (
        <div className="card">
          <div className="card-body text-center text-sm text-ink-muted">
            pick an account
          </div>
        </div>
      ) : (
        <div className="grid grid-cols-1 gap-5 xl:grid-cols-[minmax(0,2fr)_minmax(0,1fr)]">
          <section className="space-y-3">
            <ExposureCard
              rows={exposures ?? []}
              liveForAccount={liveExposuresByAccount[selected] ?? {}}
              error={expError as Error | undefined}
            />
          </section>
          <section className="space-y-3">
            <OverridesCard
              rows={overrides ?? []}
              error={ovError as Error | undefined}
              onEdit={(row) =>
                openOverrideDialog({
                  account: row.account,
                  symbol: row.symbol,
                  amount: row.amount,
                })
              }
              onDelete={(row) => deleteOverride(row.account, row.symbol)}
              onAdd={() => openOverrideDialog({ account: selected, symbol: "" })}
            />
          </section>
        </div>
      )}

      <OverrideExposureDialog
        open={dialogOpen}
        onClose={() => setDialogOpen(false)}
        state={state}
        prefill={prefill}
        onSaved={async () => {
          await mutateOverrides();
          await mutateExposures();
        }}
      />
    </>
  );
}

function ExposureCard({
  rows,
  liveForAccount,
  error,
}: {
  rows: ExposureRow[];
  liveForAccount: Record<string, string>;
  error?: Error;
}) {
  return (
    <div className="card overflow-hidden">
      <div className="card-header">
        <span className="text-sm font-semibold">trade-derived exposures</span>
        <span className="pill">
          {rows.length} pair{rows.length === 1 ? "" : "s"}
        </span>
      </div>
      {error ? (
        <div className="card-body text-sm text-bear">{error.message}</div>
      ) : rows.length === 0 ? (
        <div className="card-body text-sm text-ink-muted">
          no trades have filled yet for this account
        </div>
      ) : (
        <div className="max-h-[70vh] overflow-auto">
          <table className="w-full text-left text-xs">
            <thead className="sticky top-0 z-10 bg-bg-elevated/95 text-[11px] uppercase tracking-wider text-ink-muted backdrop-blur">
              <tr>
                <th className="px-3 py-2">pair</th>
                <th className="px-3 py-2 text-right">base exp</th>
                <th className="px-3 py-2 text-right">live base</th>
                <th className="px-3 py-2 text-right">quote exp</th>
                <th className="px-3 py-2 text-right">live quote</th>
                <th className="px-3 py-2">last fill</th>
              </tr>
            </thead>
            <tbody className="divide-y divide-edge/40">
              {rows.map((r) => {
                const liveBase = liveForAccount[r.base];
                const liveQuote = liveForAccount[r.quote];
                return (
                  <tr key={`${r.base}-${r.quote}`} className="hover:bg-bg-sunk/40">
                    <td className="px-3 py-1.5 font-medium text-ink-high">
                      {r.base}/{r.quote}
                    </td>
                    <td className="metric px-3 py-1.5 text-right">
                      <Signed v={r.base_exposure} /> {r.base}
                    </td>
                    <td className="metric px-3 py-1.5 text-right text-ink-muted">
                      {liveBase !== undefined ? <Signed v={liveBase} /> : "–"}
                    </td>
                    <td className="metric px-3 py-1.5 text-right">
                      <Signed v={r.quote_exposure} /> {r.quote}
                    </td>
                    <td className="metric px-3 py-1.5 text-right text-ink-muted">
                      {liveQuote !== undefined ? <Signed v={liveQuote} /> : "–"}
                    </td>
                    <td className="whitespace-nowrap px-3 py-1.5 text-ink-muted">
                      {formatTs(r.latest_emitted_at)}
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

function OverridesCard({
  rows,
  error,
  onEdit,
  onDelete,
  onAdd,
}: {
  rows: OverrideRow[];
  error?: Error;
  onEdit: (row: OverrideRow) => void;
  onDelete: (row: OverrideRow) => void;
  onAdd: () => void;
}) {
  return (
    <div className="card overflow-hidden">
      <div className="card-header">
        <span className="text-sm font-semibold">manual overrides</span>
        <button type="button" onClick={onAdd} className="btn-ghost text-[11px]">
          + add
        </button>
      </div>
      {error ? (
        <div className="card-body text-sm text-bear">{error.message}</div>
      ) : rows.length === 0 ? (
        <div className="card-body space-y-2 text-xs text-ink-muted">
          <p>
            No manual overrides yet. Use these to register deposits or
            withdrawals that happened outside the engine so they don&apos;t
            count as trade-derived exposure.
          </p>
          <p className="text-[11px] text-ink-dim">
            Overrides take effect on the next engine restart.
          </p>
        </div>
      ) : (
        <table className="w-full text-left text-xs">
          <thead className="bg-bg-elevated/95 text-[11px] uppercase tracking-wider text-ink-muted">
            <tr>
              <th className="px-3 py-2">symbol</th>
              <th className="px-3 py-2 text-right">amount</th>
              <th className="px-3 py-2 text-right">actions</th>
            </tr>
          </thead>
          <tbody className="divide-y divide-edge/40">
            {rows.map((r) => (
              <tr key={r.symbol} className="hover:bg-bg-sunk/40">
                <td className="px-3 py-1.5 font-medium text-ink-high">
                  {r.symbol}
                </td>
                <td className="metric px-3 py-1.5 text-right">
                  <Signed v={r.amount} />
                </td>
                <td className="px-3 py-1.5 text-right">
                  <div className="flex justify-end gap-1">
                    <button
                      type="button"
                      onClick={() => onEdit(r)}
                      className="rounded-md border border-edge bg-transparent px-2 py-0.5 text-[11px] text-ink-muted hover:border-brand-500 hover:text-ink-high"
                    >
                      edit
                    </button>
                    <button
                      type="button"
                      onClick={() => onDelete(r)}
                      className="rounded-md border border-bear/40 bg-bear/10 px-2 py-0.5 text-[11px] text-bear hover:bg-bear/20"
                    >
                      delete
                    </button>
                  </div>
                </td>
              </tr>
            ))}
          </tbody>
        </table>
      )}
    </div>
  );
}

function Signed({ v }: { v: string }) {
  const n = Number(v);
  if (!Number.isFinite(n)) return <span>{v}</span>;
  return (
    <span className={n > 0 ? "text-bull" : n < 0 ? "text-bear" : undefined}>
      {fmtSigned(n, 6)}
    </span>
  );
}

function formatTs(raw: string): string {
  const d = new Date(raw);
  if (Number.isNaN(d.getTime())) return raw;
  return d.toLocaleString(undefined, {
    month: "2-digit",
    day: "2-digit",
    hour: "2-digit",
    minute: "2-digit",
  });
}
