"use client";

import { useCallback, useEffect, useMemo, useState } from "react";
import Link from "next/link";
import clsx from "clsx";

type ReaderKind =
  | "hyperliquid"
  | "binance_spot"
  | "binance_perp"
  | "mock"
  | "polymarket";

type MarketType = "spot" | "perp" | "prediction";

interface VenueEntry {
  venue: string;
  kind: ReaderKind;
}

interface InstrumentEntry {
  instrument: string;
  base: string;
  quote: string;
  market_type: MarketType;
}

interface EnabledMarket {
  instrument: string;
  market_type: MarketType;
}

/// Matches the Rust `MarketMetadataDb` shape. Numeric fields arrive as
/// JSON numbers from `rust_decimal`'s default serializer.
interface MarketMetadata {
  venue: string;
  instrument: string;
  market_type: MarketType;
  base_volume_24h: number | string | null;
  quote_volume_24h: number | string | null;
  open_interest: number | string | null;
  expiry: string | null;
  resolution_source: string | null;
  extra_json: string;
  updated_at: string;
}

/// Shape returned by `/api/venues/{venue}/search` (proxies the Rust
/// `PredictionOutcome`). Used only to surface markets that aren't yet in the
/// engine's in-memory mapping — they show up as "discoverable, not enableable
/// until you raise max_markets".
interface RemoteOutcome {
  condition_id: string;
  token_id: string;
  side: string;
  instrument: string;
  quote: string;
  question: string;
  outcome_label: string;
  expiry: string | null;
  resolution_source: string | null;
  quote_volume_24h: number | string | null;
}

const MARKET_TYPE_ORDER: MarketType[] = ["perp", "spot", "prediction"];

type SortKey =
  | "instrument"
  | "quote_volume_24h"
  | "open_interest"
  | "expiry";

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
  const [instruments, setInstruments] = useState<InstrumentEntry[] | null>(null);
  const [enabled, setEnabled] = useState<Set<string> | null>(null);
  const [metadata, setMetadata] = useState<Map<string, MarketMetadata>>(
    () => new Map(),
  );
  const [marketTab, setMarketTab] = useState<MarketType | null>(null);
  const [query, setQuery] = useState("");
  const [saving, setSaving] = useState(false);
  const [saveError, setSaveError] = useState<string | null>(null);
  const [pendingOnly, setPendingOnly] = useState(false);
  const [refreshing, setRefreshing] = useState(false);
  const [sortKey, setSortKey] = useState<SortKey>("instrument");
  const [sortDir, setSortDir] = useState<"asc" | "desc">("desc");
  // Remote-search results from `/api/venues/{venue}/search` — only used on
  // polymarket's prediction tab so users can find markets that aren't in the
  // engine's startup mapping (capped by `max_markets`).
  const [remoteResults, setRemoteResults] = useState<RemoteOutcome[]>([]);
  const [remoteSearching, setRemoteSearching] = useState(false);
  const [remoteError, setRemoteError] = useState<string | null>(null);

  const fetchAll = useCallback(async () => {
    const [instrResp, enabledResp, metaResp] = await Promise.all([
      fetch(`/api/venues/${encodeURIComponent(venue)}/instruments`),
      fetch(`/api/venues/${encodeURIComponent(venue)}/enabled_markets`),
      fetch(`/api/venues/${encodeURIComponent(venue)}/market_metadata`),
    ]);
    if (!instrResp.ok) throw new Error(`instruments ${instrResp.status}`);
    if (!enabledResp.ok) throw new Error(`enabled ${enabledResp.status}`);
    const instr = (await instrResp.json()) as InstrumentEntry[];
    const en = (await enabledResp.json()) as EnabledMarket[];
    setInstruments(instr);
    setEnabled(new Set(en.map(keyOf)));
    if (metaResp.ok) {
      const rows = (await metaResp.json()) as MarketMetadata[];
      setMetadata(new Map(rows.map((r) => [r.instrument, r])));
    } else {
      setMetadata(new Map());
    }
  }, [venue]);

  const refreshMetadata = useCallback(async () => {
    setRefreshing(true);
    setSaveError(null);
    try {
      const resp = await fetch(
        `/api/venues/${encodeURIComponent(venue)}/market_metadata/refresh`,
        { method: "POST" },
      );
      if (!resp.ok) {
        const body = await resp.text();
        throw new Error(`refresh ${resp.status}: ${body}`);
      }
      await fetchAll();
    } catch (err) {
      setSaveError(String(err));
    } finally {
      setRefreshing(false);
    }
  }, [venue, fetchAll]);

  useEffect(() => {
    setInstruments(null);
    setEnabled(null);
    setSaveError(null);
    fetchAll().catch((err) => setSaveError(String(err)));
  }, [fetchAll]);

  const availableTypes = useMemo<MarketType[]>(() => {
    if (!instruments) return [];
    const set = new Set(instruments.map((i) => i.market_type));
    return MARKET_TYPE_ORDER.filter((t) => set.has(t));
  }, [instruments]);

  useEffect(() => {
    if (availableTypes.length === 0) {
      setMarketTab(null);
      return;
    }
    setMarketTab((prev) =>
      prev && availableTypes.includes(prev) ? prev : availableTypes[0]!,
    );
  }, [availableTypes]);

  // Default sort per tab: alphabetical for tickers, volume-desc for prediction
  // where alphabetical on hex condition ids is meaningless.
  useEffect(() => {
    if (marketTab === "prediction") {
      setSortKey("quote_volume_24h");
      setSortDir("desc");
    }
  }, [marketTab]);

  // Polymarket free-text search: debounce 300ms, only fires on the prediction
  // tab when the venue is polymarket (the only venue with a `/search` route
  // backed by Gamma's public-search endpoint).
  useEffect(() => {
    if (kind !== "polymarket" || marketTab !== "prediction") {
      setRemoteResults([]);
      setRemoteError(null);
      return;
    }
    const trimmed = query.trim();
    if (trimmed.length < 2) {
      setRemoteResults([]);
      setRemoteError(null);
      return;
    }
    const ctrl = new AbortController();
    const handle = setTimeout(async () => {
      setRemoteSearching(true);
      setRemoteError(null);
      try {
        const url = `/api/venues/${encodeURIComponent(venue)}/search?q=${encodeURIComponent(trimmed)}&limit=50`;
        const resp = await fetch(url, { signal: ctrl.signal });
        if (!resp.ok) throw new Error(`search ${resp.status}`);
        const rows = (await resp.json()) as RemoteOutcome[];
        setRemoteResults(rows);
      } catch (err) {
        if ((err as Error).name === "AbortError") return;
        setRemoteError(String(err));
        setRemoteResults([]);
      } finally {
        setRemoteSearching(false);
      }
    }, 300);
    return () => {
      ctrl.abort();
      clearTimeout(handle);
    };
  }, [query, venue, kind, marketTab]);

  const filtered = useMemo(() => {
    if (!instruments || !marketTab) return [];
    const q = query.trim().toLowerCase();
    const narrowed = instruments
      .filter((i) => i.market_type === marketTab)
      .filter((i) => {
        if (!q) return true;
        const meta = metadata.get(i.instrument);
        const extra = meta?.extra_json?.toLowerCase() ?? "";
        return (
          i.instrument.toLowerCase().includes(q) ||
          i.base.toLowerCase().includes(q) ||
          i.quote.toLowerCase().includes(q) ||
          extra.includes(q)
        );
      })
      .filter((i) => {
        if (!pendingOnly || !enabled) return true;
        return enabled.has(keyOf(i));
      });

    const dir = sortDir === "asc" ? 1 : -1;
    const getNum = (
      i: InstrumentEntry,
      k: "quote_volume_24h" | "open_interest",
    ) => toNumber(metadata.get(i.instrument)?.[k]) ?? null;
    const getExpiry = (i: InstrumentEntry) =>
      metadata.get(i.instrument)?.expiry ?? null;

    return [...narrowed].sort((a, b) => {
      if (sortKey === "instrument") {
        return dir * a.instrument.localeCompare(b.instrument);
      }
      if (sortKey === "expiry") {
        const ea = getExpiry(a);
        const eb = getExpiry(b);
        if (ea === null && eb === null) return 0;
        if (ea === null) return 1;
        if (eb === null) return -1;
        return dir * ea.localeCompare(eb);
      }
      const va = getNum(a, sortKey);
      const vb = getNum(b, sortKey);
      if (va === null && vb === null) return 0;
      if (va === null) return 1;
      if (vb === null) return -1;
      return dir * (va - vb);
    });
  }, [instruments, query, pendingOnly, enabled, marketTab, metadata, sortKey, sortDir]);

  const enabledCount = enabled?.size ?? 0;

  const toggle = (entry: InstrumentEntry) => {
    if (!enabled) return;
    const k = keyOf(entry);
    const next = new Set(enabled);
    if (next.has(k)) next.delete(k);
    else next.add(k);
    setEnabled(next);
  };

  const setMany = (entries: InstrumentEntry[], on: boolean) => {
    if (!enabled) return;
    const next = new Set(enabled);
    for (const e of entries) {
      const k = keyOf(e);
      if (on) next.add(k);
      else next.delete(k);
    }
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

  const onSort = (k: SortKey) =>
    toggleSort(k, setSortKey, setSortDir, sortKey, sortDir);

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
            placeholder={
              marketTab === "prediction" ? "search question…" : "search instrument…"
            }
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
            onClick={refreshMetadata}
            disabled={refreshing}
            className="rounded-md border border-edge px-2 py-1 text-[11px] text-ink-muted hover:text-ink-high disabled:opacity-50"
            title="Ask the venue reader to refresh volume/OI/expiry right now"
          >
            {refreshing ? "refreshing…" : "refresh metadata"}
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

      {availableTypes.length > 1 && (
        <div className="flex gap-1 border-b border-edge bg-bg-sunk/40 px-2 py-1">
          {availableTypes.map((t) => (
            <button
              key={t}
              onClick={() => setMarketTab(t)}
              className={clsx(
                "rounded px-3 py-1 text-[11px] font-medium transition-colors",
                marketTab === t
                  ? "bg-brand-500 text-white"
                  : "text-ink-muted hover:text-ink-high hover:bg-bg-sunk",
              )}
            >
              {t}
            </button>
          ))}
        </div>
      )}

      {marketTab === "prediction" ? (
        <PredictionGrid
          entries={filtered}
          metadata={metadata}
          enabled={enabled}
          onToggle={toggle}
          onSetMany={setMany}
          sortKey={sortKey}
          sortDir={sortDir}
          onSort={onSort}
          remoteResults={remoteResults}
          remoteSearching={remoteSearching}
          remoteError={remoteError}
          searchQuery={query}
          venue={venue}
          onAdded={() => {
            // After server-side extend_and_enable succeeds the new
            // markets land in the live mapping + enabled selection. Refetch
            // both so the local grid renders them as enabled cards and the
            // remote-only section drops them.
            fetchAll().catch((err) => setSaveError(String(err)));
          }}
        />
      ) : (
        <MarketsTable
          entries={filtered}
          metadata={metadata}
          enabled={enabled}
          marketTab={marketTab}
          onToggle={toggle}
          sortKey={sortKey}
          sortDir={sortDir}
          onSort={onSort}
        />
      )}
    </div>
  );
}

// --- prediction grid -------------------------------------------------------

interface PredictionGroup {
  conditionId: string;
  question: string;
  resolver: string | null;
  expiry: string | null;
  // aggregate across all outcomes, since gamma reports volume per-outcome
  // but they effectively mirror each other at the market level.
  volume24h: number | null;
  outcomes: Array<{
    entry: InstrumentEntry;
    meta: MarketMetadata | undefined;
    label: string;
    side: "yes" | "no" | "other";
  }>;
}

function groupPrediction(
  entries: InstrumentEntry[],
  metadata: Map<string, MarketMetadata>,
): PredictionGroup[] {
  const groups = new Map<string, PredictionGroup>();
  // Preserve the incoming order (already sorted) by keeping a parallel list of
  // keys — Map iteration order is insertion-preserving which gives us that for
  // free.
  for (const entry of entries) {
    const meta = metadata.get(entry.instrument);
    const condId =
      extraJsonField(meta?.extra_json, "condition_id") ?? entry.instrument;
    const existing = groups.get(condId);
    const label =
      extraJsonField(meta?.extra_json, "outcome_label") ??
      sideFromInstrument(entry.instrument) ??
      "—";
    const side = (extraJsonField(meta?.extra_json, "side") ??
      sideFromInstrument(entry.instrument) ??
      "other") as "yes" | "no" | "other";
    const outcome = { entry, meta, label, side };
    if (existing) {
      existing.outcomes.push(outcome);
      // Keep the max volume across outcomes; resilient to one side being
      // untraded.
      const v = toNumber(meta?.quote_volume_24h);
      if (v !== null && (existing.volume24h === null || v > existing.volume24h)) {
        existing.volume24h = v;
      }
    } else {
      groups.set(condId, {
        conditionId: condId,
        question:
          extraJsonField(meta?.extra_json, "question") ?? entry.instrument,
        resolver: meta?.resolution_source ?? null,
        expiry: meta?.expiry ?? null,
        volume24h: toNumber(meta?.quote_volume_24h),
        outcomes: [outcome],
      });
    }
  }

  // Sort outcomes so Yes precedes No precedes Other for consistent chip layout.
  for (const g of groups.values()) {
    g.outcomes.sort((a, b) => sideRank(a.side) - sideRank(b.side));
  }

  return Array.from(groups.values());
}

function sideRank(s: "yes" | "no" | "other"): number {
  return s === "yes" ? 0 : s === "no" ? 1 : 2;
}

function sideFromInstrument(instr: string): "yes" | "no" | null {
  if (instr.startsWith("yes-")) return "yes";
  if (instr.startsWith("no-")) return "no";
  return null;
}

function PredictionGrid({
  entries,
  metadata,
  enabled,
  onToggle,
  onSetMany,
  sortKey,
  sortDir,
  onSort,
  remoteResults,
  remoteSearching,
  remoteError,
  searchQuery,
  venue,
  onAdded,
}: {
  entries: InstrumentEntry[];
  metadata: Map<string, MarketMetadata>;
  enabled: Set<string>;
  onToggle: (e: InstrumentEntry) => void;
  onSetMany: (entries: InstrumentEntry[], on: boolean) => void;
  sortKey: SortKey;
  sortDir: "asc" | "desc";
  onSort: (k: SortKey) => void;
  remoteResults: RemoteOutcome[];
  remoteSearching: boolean;
  remoteError: string | null;
  searchQuery: string;
  venue: string;
  onAdded: () => void;
}) {
  const groups = useMemo(
    () => groupPrediction(entries, metadata),
    [entries, metadata],
  );

  // Remote-only groups: condition ids returned by Polymarket's search that
  // aren't already in our local mapping. Surfaced under a separate heading
  // because they can't be enabled until `max_markets` is raised on the reader.
  const remoteOnly = useMemo(
    () => groupRemoteOutcomes(remoteResults, groups),
    [remoteResults, groups],
  );

  return (
    <div className="p-4">
      <div className="mb-3 flex flex-wrap items-center gap-2 text-[11px] text-ink-muted">
        <span>sort by</span>
        <SortChip label="24h vol" active={sortKey === "quote_volume_24h"} dir={sortDir} onClick={() => onSort("quote_volume_24h")} />
        <SortChip label="expiry" active={sortKey === "expiry"} dir={sortDir} onClick={() => onSort("expiry")} />
        <span className="ml-auto">{groups.length} markets</span>
      </div>
      {groups.length === 0 && remoteOnly.length === 0 ? (
        <div className="text-center text-sm text-ink-muted">
          {remoteSearching ? "searching polymarket…" : "no markets match"}
        </div>
      ) : (
        <div className="grid max-h-[70vh] grid-cols-1 gap-3 overflow-y-auto pr-1 md:grid-cols-2 xl:grid-cols-3">
          {groups.map((g) => (
            <PredictionCard
              key={g.conditionId}
              group={g}
              enabled={enabled}
              onToggle={onToggle}
              onSetMany={onSetMany}
            />
          ))}
        </div>
      )}

      {(searchQuery.trim().length >= 2 || remoteSearching) && (
        <div className="mt-6 border-t border-edge pt-4">
          <div className="mb-2 flex items-center justify-between text-[11px] text-ink-muted">
            <span>
              {remoteSearching ? "searching polymarket…" : "more from polymarket"}
              {!remoteSearching && remoteOnly.length > 0 && (
                <span className="ml-2 text-ink-dim">
                  (not in mapping — click Add to extend the engine and enable)
                </span>
              )}
            </span>
            {remoteError && (
              <span className="text-bear">search failed: {remoteError}</span>
            )}
          </div>
          {remoteOnly.length === 0 && !remoteSearching ? (
            <div className="text-center text-xs text-ink-dim">
              no extra polymarket matches
            </div>
          ) : (
            <div className="grid grid-cols-1 gap-3 md:grid-cols-2 xl:grid-cols-3">
              {remoteOnly.map((g) => (
                <RemotePredictionCard
                  key={g.conditionId}
                  group={g}
                  venue={venue}
                  onAdded={onAdded}
                />
              ))}
            </div>
          )}
        </div>
      )}
    </div>
  );
}

interface RemoteGroup {
  conditionId: string;
  question: string;
  expiry: string | null;
  volume24h: number | null;
  outcomes: Array<{ label: string; side: "yes" | "no" | "other" }>;
}

function groupRemoteOutcomes(
  remote: RemoteOutcome[],
  localGroups: PredictionGroup[],
): RemoteGroup[] {
  const seen = new Set(localGroups.map((g) => g.conditionId.toLowerCase()));
  const groups = new Map<string, RemoteGroup>();
  for (const o of remote) {
    const key = o.condition_id.toLowerCase();
    if (seen.has(key)) continue;
    const side: "yes" | "no" | "other" =
      o.side === "Yes" ? "yes" : o.side === "No" ? "no" : "other";
    const vol = toNumber(o.quote_volume_24h);
    const existing = groups.get(key);
    if (existing) {
      existing.outcomes.push({ label: o.outcome_label, side });
      if (vol !== null && (existing.volume24h === null || vol > existing.volume24h)) {
        existing.volume24h = vol;
      }
    } else {
      groups.set(key, {
        conditionId: o.condition_id,
        question: o.question || o.instrument,
        expiry: o.expiry,
        volume24h: vol,
        outcomes: [{ label: o.outcome_label, side }],
      });
    }
  }
  for (const g of groups.values()) {
    g.outcomes.sort((a, b) => sideRank(a.side) - sideRank(b.side));
  }
  return Array.from(groups.values()).sort(
    (a, b) => (b.volume24h ?? 0) - (a.volume24h ?? 0),
  );
}

function RemotePredictionCard({
  group,
  venue,
  onAdded,
}: {
  group: RemoteGroup;
  venue: string;
  onAdded: () => void;
}) {
  const [adding, setAdding] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const add = async () => {
    setAdding(true);
    setError(null);
    try {
      const resp = await fetch(
        `/api/venues/${encodeURIComponent(venue)}/discover_and_enable`,
        {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: JSON.stringify({ condition_ids: [group.conditionId] }),
        },
      );
      if (!resp.ok) {
        const body = await resp.text();
        throw new Error(`add ${resp.status}: ${body}`);
      }
      onAdded();
    } catch (err) {
      setError(String(err));
    } finally {
      setAdding(false);
    }
  };

  return (
    <div className="flex flex-col gap-2 rounded-lg border border-dashed border-edge bg-bg-sunk/20 p-4">
      <div className="flex items-start justify-between gap-3">
        <p
          className="text-sm font-medium leading-snug text-ink-high"
          title={group.question}
        >
          {group.question}
        </p>
        <button
          onClick={add}
          disabled={adding}
          className="shrink-0 rounded-md border border-brand-500 bg-brand-500/10 px-2 py-1 text-[10px] font-semibold uppercase tracking-wider text-brand-500 hover:bg-brand-500 hover:text-white disabled:opacity-50"
          title="extend the live engine mapping with this market and enable it for trading"
        >
          {adding ? "adding…" : "add"}
        </button>
      </div>
      <div className="flex flex-wrap gap-2 text-[11px]">
        {group.outcomes.map((o, i) => (
          <span
            key={i}
            className={clsx(
              "rounded-full border px-2 py-0.5",
              o.side === "yes"
                ? "border-bull/40 text-bull"
                : o.side === "no"
                  ? "border-bear/40 text-bear"
                  : "border-edge text-ink-muted",
            )}
          >
            {o.label}
          </span>
        ))}
      </div>
      <div className="flex justify-between text-[11px] text-ink-dim">
        <span>24h vol {fmtMoney(group.volume24h)}</span>
        <span>{fmtExpiry(group.expiry)}</span>
      </div>
      {error && <div className="text-[11px] text-bear">{error}</div>}
    </div>
  );
}

function SortChip({
  label,
  active,
  dir,
  onClick,
}: {
  label: string;
  active: boolean;
  dir: "asc" | "desc";
  onClick: () => void;
}) {
  return (
    <button
      onClick={onClick}
      className={clsx(
        "rounded-full border px-2 py-0.5 text-[11px] transition-colors",
        active
          ? "border-brand-500 bg-brand-500/20 text-ink-high"
          : "border-edge text-ink-muted hover:text-ink-high",
      )}
    >
      {label}
      {active ? (dir === "asc" ? " ↑" : " ↓") : ""}
    </button>
  );
}

function PredictionCard({
  group,
  enabled,
  onToggle,
  onSetMany,
}: {
  group: PredictionGroup;
  enabled: Set<string>;
  onToggle: (e: InstrumentEntry) => void;
  onSetMany: (entries: InstrumentEntry[], on: boolean) => void;
}) {
  const enabledOutcomes = group.outcomes.filter((o) => enabled.has(keyOf(o.entry)));
  const allOn = enabledOutcomes.length === group.outcomes.length;
  const anyOn = enabledOutcomes.length > 0;
  const expiringSoon = isExpiringSoon(group.expiry);

  return (
    <div
      className={clsx(
        "flex flex-col gap-3 rounded-lg border bg-bg-sunk/30 p-4 transition-colors",
        anyOn ? "border-brand-500/50 bg-brand-500/5" : "border-edge hover:border-edge/60",
      )}
    >
      <div className="flex items-start justify-between gap-3">
        <p
          className="text-sm font-medium leading-snug text-ink-high"
          title={group.question}
        >
          {group.question}
        </p>
        <button
          onClick={() => onSetMany(group.outcomes.map((o) => o.entry), !allOn)}
          className={clsx(
            "shrink-0 rounded-md border px-2 py-1 text-[10px] font-medium uppercase tracking-wider transition-colors",
            allOn
              ? "border-brand-500 bg-brand-500 text-white"
              : "border-edge text-ink-muted hover:text-ink-high",
          )}
          title={allOn ? "disable all outcomes" : "enable all outcomes"}
        >
          {allOn ? "all on" : anyOn ? "some" : "all off"}
        </button>
      </div>

      <div className="flex flex-wrap gap-1.5">
        {group.outcomes.map((o) => {
          const on = enabled.has(keyOf(o.entry));
          return (
            <button
              key={o.entry.instrument}
              onClick={() => onToggle(o.entry)}
              className={clsx(
                "rounded-md border px-2.5 py-1 text-xs font-medium transition-colors",
                on
                  ? o.side === "yes"
                    ? "border-bull/60 bg-bull/20 text-bull"
                    : o.side === "no"
                      ? "border-bear/60 bg-bear/20 text-bear"
                      : "border-brand-500 bg-brand-500/20 text-ink-high"
                  : "border-edge bg-bg-base/40 text-ink-muted hover:text-ink-high hover:border-edge/60",
              )}
            >
              {o.label}
            </button>
          );
        })}
      </div>

      <div className="mt-auto flex flex-wrap items-center gap-x-4 gap-y-1 text-[11px] text-ink-muted">
        <span className="metric text-ink-high" title="24h quote volume">
          {fmtMoney(group.volume24h)} <span className="text-ink-muted">vol</span>
        </span>
        <span
          className={clsx(
            "whitespace-nowrap",
            expiringSoon && "text-amber-400",
          )}
          title={group.expiry ?? undefined}
        >
          {fmtExpiryRelative(group.expiry)}
        </span>
        {group.resolver && (
          <span className="pill ml-auto">{group.resolver}</span>
        )}
      </div>
    </div>
  );
}

// --- spot/perp table -------------------------------------------------------

function MarketsTable({
  entries,
  metadata,
  enabled,
  marketTab,
  onToggle,
  sortKey,
  sortDir,
  onSort,
}: {
  entries: InstrumentEntry[];
  metadata: Map<string, MarketMetadata>;
  enabled: Set<string>;
  marketTab: MarketType | null;
  onToggle: (e: InstrumentEntry) => void;
  sortKey: SortKey;
  sortDir: "asc" | "desc";
  onSort: (k: SortKey) => void;
}) {
  return (
    <div className="card-body max-h-[60vh] overflow-y-auto p-0">
      <table className="w-full text-xs">
        <thead className="sticky top-0 bg-bg-sunk text-ink-muted">
          <tr>
            <th className="p-2 text-left font-medium w-8"></th>
            <SortableTh
              label="instrument"
              sortKey="instrument"
              current={sortKey}
              dir={sortDir}
              onClick={() => onSort("instrument")}
            />
            <th className="p-2 text-left font-medium">base</th>
            <th className="p-2 text-left font-medium">quote</th>
            <th className="p-2 text-right font-medium">24h Δ</th>
            <SortableTh
              label="24h vol"
              sortKey="quote_volume_24h"
              current={sortKey}
              dir={sortDir}
              onClick={() => onSort("quote_volume_24h")}
              align="right"
            />
            {marketTab === "perp" && (
              <SortableTh
                label="OI"
                sortKey="open_interest"
                current={sortKey}
                dir={sortDir}
                onClick={() => onSort("open_interest")}
                align="right"
              />
            )}
            {marketTab === "perp" && (
              <SortableTh
                label="expiry"
                sortKey="expiry"
                current={sortKey}
                dir={sortDir}
                onClick={() => onSort("expiry")}
              />
            )}
          </tr>
        </thead>
        <tbody>
          {entries.length === 0 && (
            <tr>
              <td colSpan={20} className="p-6 text-center text-ink-muted">
                no instruments match
              </td>
            </tr>
          )}
          {entries.map((entry) => {
            const k = keyOf(entry);
            const on = enabled.has(k);
            const meta = metadata.get(entry.instrument);
            const change = extraJsonNumber(meta?.extra_json, "change_24h_pct");
            return (
              <tr
                key={k}
                onClick={() => onToggle(entry)}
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
                <td
                  className={clsx(
                    "p-2 text-right tabular-nums",
                    change === null
                      ? "text-ink-muted"
                      : change >= 0
                        ? "text-bull"
                        : "text-bear",
                  )}
                >
                  {fmtPct(change)}
                </td>
                <td className="p-2 text-right text-ink-high tabular-nums">
                  {fmtMoney(meta?.quote_volume_24h)}
                </td>
                {marketTab === "perp" && (
                  <td className="p-2 text-right text-ink-high tabular-nums">
                    {fmtMoney(meta?.open_interest)}
                  </td>
                )}
                {marketTab === "perp" && (
                  <td className="p-2 text-ink-muted whitespace-nowrap">
                    {fmtExpiry(meta?.expiry)}
                  </td>
                )}
              </tr>
            );
          })}
        </tbody>
      </table>
    </div>
  );
}

function SortableTh({
  label,
  sortKey,
  current,
  dir,
  onClick,
  align = "left",
}: {
  label: string;
  sortKey: SortKey;
  current: string;
  dir: "asc" | "desc";
  onClick: () => void;
  align?: "left" | "right";
}) {
  const active = current === sortKey;
  return (
    <th
      className={clsx(
        "p-2 font-medium cursor-pointer select-none",
        align === "right" ? "text-right" : "text-left",
      )}
      onClick={onClick}
    >
      <span className={clsx(active && "text-ink-high")}>
        {label}
        {active ? (dir === "asc" ? " ↑" : " ↓") : ""}
      </span>
    </th>
  );
}

function toggleSort<T extends string>(
  key: T,
  setKey: (k: T) => void,
  setDir: (d: "asc" | "desc") => void,
  current: T,
  dir: "asc" | "desc",
) {
  if (current === key) {
    setDir(dir === "asc" ? "desc" : "asc");
  } else {
    setKey(key);
    setDir(key === "instrument" || key === "expiry" ? "asc" : "desc");
  }
}

function toNumber(v: number | string | null | undefined): number | null {
  if (v === null || v === undefined || v === "") return null;
  const n = typeof v === "number" ? v : Number(v);
  return Number.isFinite(n) ? n : null;
}

function fmtMoney(v: number | string | null | undefined): string {
  const n = toNumber(v);
  if (n === null) return "—";
  if (n >= 1_000_000) return `$${(n / 1_000_000).toFixed(2)}M`;
  if (n >= 1_000) return `$${(n / 1_000).toFixed(1)}k`;
  return `$${n.toFixed(2)}`;
}

function fmtExpiry(iso: string | null | undefined): string {
  if (!iso) return "—";
  const d = new Date(iso);
  if (Number.isNaN(d.getTime())) return "—";
  return d.toISOString().slice(0, 10);
}

function fmtExpiryRelative(iso: string | null | undefined): string {
  if (!iso) return "no expiry";
  const d = new Date(iso);
  if (Number.isNaN(d.getTime())) return "no expiry";
  const diffMs = d.getTime() - Date.now();
  const abs = Math.abs(diffMs);
  const day = 24 * 60 * 60 * 1000;
  if (abs < day) {
    const h = Math.round(abs / (60 * 60 * 1000));
    return diffMs >= 0 ? `in ${h}h` : `${h}h ago`;
  }
  const days = Math.round(abs / day);
  if (days < 60) {
    return diffMs >= 0 ? `in ${days}d` : `${days}d ago`;
  }
  const months = Math.round(days / 30);
  return diffMs >= 0 ? `in ${months}mo` : `${months}mo ago`;
}

function isExpiringSoon(iso: string | null | undefined): boolean {
  if (!iso) return false;
  const d = new Date(iso);
  if (Number.isNaN(d.getTime())) return false;
  const diff = d.getTime() - Date.now();
  return diff > 0 && diff < 7 * 24 * 60 * 60 * 1000;
}

function extraJsonField(raw: string | undefined, field: string): string | null {
  if (!raw) return null;
  try {
    const obj = JSON.parse(raw);
    const v = obj?.[field];
    return typeof v === "string" && v.length > 0 ? v : null;
  } catch {
    return null;
  }
}

function extraJsonNumber(raw: string | undefined, field: string): number | null {
  if (!raw) return null;
  try {
    const obj = JSON.parse(raw);
    const v = obj?.[field];
    if (v === null || v === undefined) return null;
    const n = typeof v === "number" ? v : Number(v);
    return Number.isFinite(n) ? n : null;
  } catch {
    return null;
  }
}

function fmtPct(n: number | null): string {
  if (n === null) return "—";
  const sign = n > 0 ? "+" : "";
  return `${sign}${n.toFixed(2)}%`;
}

function keyOf(i: { instrument: string; market_type: string }) {
  return `${i.instrument}|${i.market_type}`;
}
