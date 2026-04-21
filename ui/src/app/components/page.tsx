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
  const { data, error, isLoading } = useSWR<
    (StrategyInfo | TransformerInfo)[]
  >(endpoint, fetcher, { refreshInterval: 4000 });

  if (isLoading) return <p className="text-xs text-ink-muted">loading…</p>;
  if (error) return <p className="text-xs text-bear">failed to load</p>;
  const items = data ?? [];

  return (
    <Table
      rows={items.map((item) => ({
        id: item.id,
        href: `/components/${type}/${encodeURIComponent(item.id)}`,
        badges: [item.enabled ? "enabled" : "disabled"],
        hasSource: item.source !== null,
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
            badges: [venue],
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
  badges: string[];
  hasSource: boolean;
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
                {row.badges.map((b) => (
                  <span key={b} className="pill mr-1">
                    {b}
                  </span>
                ))}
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
