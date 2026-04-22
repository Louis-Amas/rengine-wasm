"use client";

import Link from "next/link";
import useSWR from "swr";
import { useState } from "react";
import {
  type ComponentType,
  type EvmLogInfo,
  type MultiCallInfo,
  type StrategyInfo,
  type TransformerInfo,
  apiType,
  componentTypeLabelPlural,
} from "@/lib/components";

const fetcher = (url: string) => fetch(url).then((r) => r.json());

type ToggleKind = "strategies" | "transformers";

async function toggleEnabled(kind: ToggleKind, id: string, enabled: boolean) {
  const res = await fetch(
    `/api/${kind}/${encodeURIComponent(id)}/toggle`,
    {
      method: "PUT",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ enabled }),
    },
  );
  if (!res.ok) throw new Error(`toggle failed: ${res.status}`);
}

export default function ComponentsPage() {
  const [tab, setTab] = useState<ComponentType>("strategy");

  return (
    <main className="flex flex-col gap-5">
      <header className="flex flex-wrap items-center justify-between gap-3">
        <div>
          <Link
            href="/"
            className="text-xs text-ink-muted hover:text-ink-high"
          >
            ← back to dashboard
          </Link>
          <h1 className="mt-1 text-lg font-semibold text-ink-high">
            WASM components
          </h1>
          <p className="text-xs text-ink-muted">
            build, deploy and debug strategies / transformers / multicalls /
            log processors straight from the browser. sources are persisted so
            the editor always reopens where you left off.
          </p>
        </div>
        <Link
          href="/components/new"
          className="rounded-md bg-brand-500 px-3 py-1.5 text-xs font-semibold text-white hover:bg-brand-600"
        >
          + new component
        </Link>
      </header>

      <nav className="flex gap-1 rounded-md border border-edge bg-bg-elevated p-1 text-xs">
        {(["strategy", "transformer", "multicall", "evm_logs"] as ComponentType[]).map(
          (t) => (
            <button
              key={t}
              type="button"
              onClick={() => setTab(t)}
              className={
                tab === t
                  ? "rounded bg-brand-500 px-3 py-1.5 font-semibold text-white"
                  : "rounded px-3 py-1.5 text-ink-muted hover:bg-bg-sunk hover:text-ink-high"
              }
            >
              {componentTypeLabelPlural(t)}
            </button>
          ),
        )}
      </nav>

      {tab === "strategy" && <FlatList type="strategy" />}
      {tab === "transformer" && <FlatList type="transformer" />}
      {tab === "multicall" && <EvmScopedList type="multicall" />}
      {tab === "evm_logs" && <EvmScopedList type="evm_logs" />}
    </main>
  );
}

function FlatList({ type }: { type: "strategy" | "transformer" }) {
  const endpoint = `/api/components/${apiType(type)}`;
  const { data, error, isLoading, mutate } = useSWR<
    (StrategyInfo | TransformerInfo)[]
  >(endpoint, fetcher, { refreshInterval: 4000 });

  if (isLoading) return <p className="text-xs text-ink-muted">loading…</p>;
  if (error) return <p className="text-xs text-bear">failed to load</p>;
  const items = data ?? [];
  const toggleKind: ToggleKind = type === "strategy" ? "strategies" : "transformers";

  return (
    <Table
      rows={items.map((item) => ({
        id: item.id,
        href: `/components/${type}/${encodeURIComponent(item.id)}`,
        enabled: item.enabled,
        hasSource: item.source !== null,
        onToggle: async (next: boolean) => {
          // Optimistic flip; SWR rolls back if the PUT fails.
          const optimistic = items.map((it) =>
            it.id === item.id ? { ...it, enabled: next } : it,
          );
          await mutate(
            async () => {
              await toggleEnabled(toggleKind, item.id, next);
              return optimistic;
            },
            { optimisticData: optimistic, rollbackOnError: true, revalidate: true },
          );
        },
      }))}
      emptyLabel={`no ${componentTypeLabelPlural(type).toLowerCase()} deployed yet`}
    />
  );
}

function EvmScopedList({ type }: { type: "multicall" | "evm_logs" }) {
  const { data: venuesData } = useSWR<{ venues: string[] }>(
    "/api/components/evm/venues",
    fetcher,
  );
  const venues = venuesData?.venues ?? [];

  if (venues.length === 0) {
    return (
      <p className="text-xs text-ink-muted">
        no EVM readers configured in this trader
      </p>
    );
  }

  return (
    <div className="flex flex-col gap-4">
      {venues.map((v) => (
        <EvmVenueSection key={v} venue={v} type={type} />
      ))}
    </div>
  );
}

function EvmVenueSection({
  venue,
  type,
}: {
  venue: string;
  type: "multicall" | "evm_logs";
}) {
  const path = type === "multicall" ? "multicalls" : "logs";
  const endpoint = `/api/components/evm/${encodeURIComponent(venue)}/${path}`;
  const { data, error, isLoading } = useSWR<(MultiCallInfo | EvmLogInfo)[]>(
    endpoint,
    fetcher,
    { refreshInterval: 4000 },
  );

  return (
    <section>
      <h2 className="mb-2 text-xs uppercase tracking-wide text-ink-muted">
        {venue}
      </h2>
      {isLoading ? (
        <p className="text-xs text-ink-muted">loading…</p>
      ) : error ? (
        <p className="text-xs text-bear">failed to load</p>
      ) : (
        <Table
          rows={(data ?? []).map((item) => ({
            id: item.id,
            href: `/components/${type}/${encodeURIComponent(venue)}/${encodeURIComponent(item.id)}`,
            venue,
            hasSource: item.source !== null,
          }))}
          emptyLabel={`no ${type} readers in ${venue}`}
        />
      )}
    </section>
  );
}

interface Row {
  id: string;
  href: string;
  hasSource: boolean;
  /// Present for strategies/transformers; absent for multicall/evm_logs which
  /// have no toggle endpoint.
  enabled?: boolean;
  onToggle?: (next: boolean) => Promise<void>;
  /// Badge label for evm-scoped rows; absent for strategies/transformers
  /// where the enable state already occupies the badge slot.
  venue?: string;
}

function Table({ rows, emptyLabel }: { rows: Row[]; emptyLabel: string }) {
  if (rows.length === 0)
    return <p className="text-xs text-ink-muted">{emptyLabel}</p>;
  return (
    <div className="overflow-hidden rounded-md border border-edge">
      <table className="w-full text-xs">
        <thead className="bg-bg-elevated text-left text-ink-muted">
          <tr>
            <th className="px-3 py-2">id</th>
            <th className="px-3 py-2">state</th>
            <th className="px-3 py-2">source</th>
            <th />
          </tr>
        </thead>
        <tbody>
          {rows.map((row) => (
            <tr key={row.href} className="border-t border-edge">
              <td className="px-3 py-2 font-mono text-ink-high">{row.id}</td>
              <td className="px-3 py-2">
                {row.onToggle !== undefined && row.enabled !== undefined ? (
                  <ToggleButton
                    enabled={row.enabled}
                    onToggle={row.onToggle}
                  />
                ) : row.venue ? (
                  <span className="pill">{row.venue}</span>
                ) : null}
              </td>
              <td className="px-3 py-2 text-ink-muted">
                {row.hasSource ? "available" : "binary-only"}
              </td>
              <td className="px-3 py-2 text-right">
                <a
                  href={row.href}
                  className="text-brand-500 hover:text-brand-400"
                >
                  edit →
                </a>
              </td>
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  );
}

function ToggleButton({
  enabled,
  onToggle,
}: {
  enabled: boolean;
  onToggle: (next: boolean) => Promise<void>;
}) {
  const [busy, setBusy] = useState(false);
  const [err, setErr] = useState<string | null>(null);
  return (
    <div className="flex items-center gap-2">
      <button
        type="button"
        role="switch"
        aria-checked={enabled}
        disabled={busy}
        onClick={async (e) => {
          e.preventDefault();
          e.stopPropagation();
          setBusy(true);
          setErr(null);
          try {
            await onToggle(!enabled);
          } catch (caught) {
            setErr(caught instanceof Error ? caught.message : String(caught));
          } finally {
            setBusy(false);
          }
        }}
        className={
          "relative inline-flex h-4 w-7 items-center rounded-full transition-colors disabled:opacity-50 " +
          (enabled ? "bg-brand-500" : "bg-bg-sunk")
        }
      >
        <span
          className={
            "inline-block h-3 w-3 transform rounded-full bg-white transition-transform " +
            (enabled ? "translate-x-3.5" : "translate-x-0.5")
          }
        />
      </button>
      <span className={enabled ? "text-ink-high" : "text-ink-muted"}>
        {enabled ? "enabled" : "disabled"}
      </span>
      {err && <span className="text-bear">{err}</span>}
    </div>
  );
}
