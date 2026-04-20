"use client";

import { useCallback, useEffect, useMemo, useState } from "react";
import Link from "next/link";
import clsx from "clsx";

type ReaderKind = "hyperliquid" | "binance_spot" | "binance_perp" | "mock";

interface VenueEntry {
  venue: string;
  kind: ReaderKind;
}

interface InstrumentEntry {
  instrument: string;
  base: string;
  quote: string;
  market_type: "spot" | "perp";
}

interface EnabledMarket {
  instrument: string;
  market_type: "spot" | "perp";
}

function venueAllowedMarketType(kind: ReaderKind): "spot" | "perp" | "any" {
  if (kind === "binance_spot") return "spot";
  if (kind === "binance_perp") return "perp";
  return "any"; // hyperliquid + mock expose both
}

export default function MarketsPage() {
  const [venues, setVenues] = useState<VenueEntry[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [activeVenue, setActiveVenue] = useState<string | null>(null);

  useEffect(() => {
    fetch("/api/venues")
      .then(async (r) => {
        if (!r.ok) throw new Error(`GET /venues → ${r.status}`);
        return r.json() as Promise<VenueEntry[]>;
      })
      .then((list) => {
        setVenues(list);
        setActiveVenue((prev) => prev ?? list[0]?.venue ?? null);
      })
      .catch((err) => setError(String(err)));
  }, []);

  return (
    <>
      <header className="mb-6 flex flex-wrap items-center justify-between gap-4">
        <div>
          <h1 className="text-lg font-semibold text-ink-high">markets</h1>
          <p className="text-xs text-ink-muted">
            pick which instruments the engine subscribes to per venue · changes
            persist in DuckDB and restart the venue&apos;s public reader.
          </p>
        </div>
        <Link
          href="/"
          className="rounded-md border border-edge bg-bg-elevated px-3 py-1.5 text-xs text-ink-muted hover:text-ink-high hover:border-brand-500"
        >
          ← back to dashboard
        </Link>
      </header>

      {error && (
        <div className="card mb-4">
          <div className="card-header">
            <span className="text-sm font-semibold text-bear">
              failed to load venues
            </span>
          </div>
          <div className="card-body text-xs text-ink-muted">{error}</div>
        </div>
      )}

      {venues && venues.length === 0 && (
        <div className="card">
          <div className="card-body text-sm text-ink-muted">
            no reader venues configured — add one under{" "}
            <span className="metric">[readers.*]</span> in your{" "}
            <span className="metric">config.toml</span> first.
          </div>
        </div>
      )}

      {venues && venues.length > 0 && (
        <div className="flex flex-col gap-4">
          <nav className="flex gap-1 overflow-x-auto rounded-md border border-edge bg-bg-elevated p-1">
            {venues.map((v) => (
              <button
                key={v.venue}
                onClick={() => setActiveVenue(v.venue)}
                className={clsx(
                  "whitespace-nowrap rounded px-3 py-1.5 text-xs font-medium transition-colors",
                  activeVenue === v.venue
                    ? "bg-brand-500 text-white"
                    : "text-ink-muted hover:bg-bg-sunk hover:text-ink-high",
                )}
              >
                {v.venue}
                <span className="ml-2 text-[10px] text-ink-dim">{v.kind}</span>
              </button>
            ))}
          </nav>

          {activeVenue && (
            <VenueMarkets
              key={activeVenue}
              venue={activeVenue}
              kind={venues.find((v) => v.venue === activeVenue)!.kind}
            />
          )}
        </div>
      )}
    </>
  );
}

function VenueMarkets({
  venue,
  kind,
}: {
  venue: string;
  kind: ReaderKind;
}) {
  const allowed = venueAllowedMarketType(kind);
  const [instruments, setInstruments] = useState<InstrumentEntry[] | null>(null);
  const [enabled, setEnabled] = useState<Set<string> | null>(null);
  const [query, setQuery] = useState("");
  const [saving, setSaving] = useState(false);
  const [saveError, setSaveError] = useState<string | null>(null);
  const [pendingOnly, setPendingOnly] = useState(false);

  const fetchAll = useCallback(async () => {
    const [instrResp, enabledResp] = await Promise.all([
      fetch(`/api/venues/${encodeURIComponent(venue)}/instruments`),
      fetch(`/api/venues/${encodeURIComponent(venue)}/enabled_markets`),
    ]);
    if (!instrResp.ok) throw new Error(`instruments ${instrResp.status}`);
    if (!enabledResp.ok) throw new Error(`enabled ${enabledResp.status}`);
    const instr = (await instrResp.json()) as InstrumentEntry[];
    const en = (await enabledResp.json()) as EnabledMarket[];
    setInstruments(instr);
    setEnabled(new Set(en.map(keyOf)));
  }, [venue]);

  useEffect(() => {
    setInstruments(null);
    setEnabled(null);
    setSaveError(null);
    fetchAll().catch((err) => setSaveError(String(err)));
  }, [fetchAll]);

  const filtered = useMemo(() => {
    if (!instruments) return [];
    const q = query.trim().toLowerCase();
    return instruments
      .filter((i) => allowed === "any" || i.market_type === allowed)
      .filter((i) => {
        if (!q) return true;
        return (
          i.instrument.toLowerCase().includes(q) ||
          i.base.toLowerCase().includes(q) ||
          i.quote.toLowerCase().includes(q)
        );
      })
      .filter((i) => {
        if (!pendingOnly || !enabled) return true;
        return enabled.has(keyOf(i));
      });
  }, [instruments, query, pendingOnly, enabled, allowed]);

  const enabledCount = enabled?.size ?? 0;

  const toggle = (entry: InstrumentEntry) => {
    if (!enabled) return;
    const k = keyOf(entry);
    const next = new Set(enabled);
    if (next.has(k)) next.delete(k);
    else next.add(k);
    setEnabled(next);
  };

  const save = async () => {
    if (!enabled || !instruments) return;
    setSaving(true);
    setSaveError(null);
    try {
      const known = new Map(instruments.map((i) => [keyOf(i), i]));
      const markets = Array.from(enabled)
        .map((k) => known.get(k))
        .filter((x): x is InstrumentEntry => !!x)
        .map((i) => ({ instrument: i.instrument, market_type: i.market_type }));

      const resp = await fetch(
        `/api/venues/${encodeURIComponent(venue)}/enabled_markets`,
        {
          method: "PUT",
          headers: { "content-type": "application/json" },
          body: JSON.stringify({ markets }),
        },
      );
      if (!resp.ok) {
        const body = await resp.text();
        throw new Error(`PUT ${resp.status}: ${body}`);
      }
    } catch (err) {
      setSaveError(String(err));
    } finally {
      setSaving(false);
    }
  };

  if (!instruments || !enabled) {
    return (
      <div className="card">
        <div className="card-body text-sm text-ink-muted">
          {saveError ?? "loading…"}
        </div>
      </div>
    );
  }

  return (
    <div className="card">
      <div className="card-header flex-wrap gap-3">
        <div className="flex items-center gap-2">
          <span className="text-sm font-semibold text-ink-high">{venue}</span>
          <span className="pill">{kind}</span>
          <span className="text-xs text-ink-muted">
            {enabledCount} / {instruments.length} enabled
          </span>
        </div>
        <div className="flex items-center gap-2">
          <input
            value={query}
            onChange={(e) => setQuery(e.target.value)}
            placeholder="search instrument…"
            className="w-56 rounded-md border border-edge bg-bg-sunk px-2 py-1 text-xs text-ink-high placeholder:text-ink-dim outline-none focus:border-brand-500"
          />
          <button
            onClick={() => setPendingOnly((v) => !v)}
            className={clsx(
              "rounded-md border border-edge px-2 py-1 text-[11px]",
              pendingOnly
                ? "bg-brand-500 text-white"
                : "text-ink-muted hover:text-ink-high",
            )}
          >
            only enabled
          </button>
          <button
            onClick={save}
            disabled={saving}
            className={clsx(
              "rounded-md border border-brand-500 bg-brand-500 px-3 py-1 text-xs font-medium text-white disabled:opacity-50",
            )}
          >
            {saving ? "saving…" : "save"}
          </button>
        </div>
      </div>

      {saveError && (
        <div className="card-body border-b border-edge text-xs text-bear">
          {saveError}
        </div>
      )}

      <div className="card-body max-h-[60vh] overflow-y-auto p-0">
        <table className="w-full text-xs">
          <thead className="sticky top-0 bg-bg-sunk text-ink-muted">
            <tr>
              <th className="p-2 text-left font-medium w-8"></th>
              <th className="p-2 text-left font-medium">instrument</th>
              <th className="p-2 text-left font-medium">base</th>
              <th className="p-2 text-left font-medium">quote</th>
              <th className="p-2 text-left font-medium">market type</th>
            </tr>
          </thead>
          <tbody>
            {filtered.length === 0 && (
              <tr>
                <td
                  colSpan={5}
                  className="p-6 text-center text-ink-muted"
                >
                  no instruments match
                </td>
              </tr>
            )}
            {filtered.map((entry) => {
              const k = keyOf(entry);
              const on = enabled.has(k);
              return (
                <tr
                  key={k}
                  onClick={() => toggle(entry)}
                  className={clsx(
                    "cursor-pointer border-t border-edge hover:bg-bg-sunk/60",
                    on && "bg-bg-sunk/40",
                  )}
                >
                  <td className="p-2">
                    <input
                      type="checkbox"
                      checked={on}
                      readOnly
                      className="cursor-pointer"
                    />
                  </td>
                  <td className="p-2 font-mono text-ink-high">
                    {entry.instrument}
                  </td>
                  <td className="p-2 text-ink-muted">{entry.base}</td>
                  <td className="p-2 text-ink-muted">{entry.quote}</td>
                  <td className="p-2 text-ink-muted">{entry.market_type}</td>
                </tr>
              );
            })}
          </tbody>
        </table>
      </div>
    </div>
  );
}

function keyOf(i: { instrument: string; market_type: string }) {
  return `${i.instrument}|${i.market_type}`;
}
