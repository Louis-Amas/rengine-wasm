"use client";

import Link from "next/link";
import { useRouter } from "next/navigation";
import { useEffect, useState } from "react";
import useSWR from "swr";
import { type ComponentType, componentTypeLabel } from "@/lib/components";

const fetcher = (url: string) => fetch(url).then((r) => r.json());

export default function NewComponentPage() {
  const [type, setType] = useState<ComponentType>("strategy");
  const [id, setId] = useState("");
  const [venue, setVenue] = useState("");
  const router = useRouter();

  const { data } = useSWR<{ venues: string[] }>(
    type === "multicall" || type === "evm_logs"
      ? "/api/components/evm/venues"
      : null,
    fetcher,
  );
  const venues = data?.venues ?? [];

  useEffect(() => {
    if ((type === "multicall" || type === "evm_logs") && venues.length > 0 && !venue) {
      setVenue(venues[0]);
    }
  }, [type, venues, venue]);

  const canProceed =
    id.trim().length > 0 &&
    (type === "strategy" ||
      type === "transformer" ||
      venue.trim().length > 0);

  const onOpen = () => {
    if (!canProceed) return;
    const encoded = encodeURIComponent(id.trim());
    const target =
      type === "strategy" || type === "transformer"
        ? `/components/${type}/${encoded}`
        : `/components/${type}/${encodeURIComponent(venue)}/${encoded}`;
    // Dynamic path strings aren't known to `typedRoutes`; assignment via
    // location.href sidesteps the generated type without losing behaviour.
    window.location.href = target;
  };

  return (
    <main className="mx-auto flex max-w-xl flex-col gap-5">
      <header>
        <Link href="/components" className="text-xs text-ink-muted hover:text-ink-high">
          ← components
        </Link>
        <h1 className="mt-1 text-lg font-semibold text-ink-high">
          new component
        </h1>
        <p className="text-xs text-ink-muted">
          the editor opens with a template — nothing is deployed until you hit
          deploy there.
        </p>
      </header>

      <label className="flex flex-col gap-1 text-xs text-ink-muted">
        component type
        <select
          className="rounded-md border border-edge bg-bg-elevated px-3 py-2 text-sm text-ink-high"
          value={type}
          onChange={(e) => setType(e.target.value as ComponentType)}
        >
          {(["strategy", "transformer", "multicall", "evm_logs"] as ComponentType[]).map(
            (t) => (
              <option key={t} value={t}>
                {componentTypeLabel(t)}
              </option>
            ),
          )}
        </select>
      </label>

      {(type === "multicall" || type === "evm_logs") && (
        <label className="flex flex-col gap-1 text-xs text-ink-muted">
          venue
          {venues.length > 0 ? (
            <select
              className="rounded-md border border-edge bg-bg-elevated px-3 py-2 text-sm text-ink-high"
              value={venue}
              onChange={(e) => setVenue(e.target.value)}
            >
              {venues.map((v) => (
                <option key={v} value={v}>
                  {v}
                </option>
              ))}
            </select>
          ) : (
            <p className="text-xs text-bear">
              no EVM readers are configured in this trader.
            </p>
          )}
        </label>
      )}

      <label className="flex flex-col gap-1 text-xs text-ink-muted">
        id / name
        <input
          className="rounded-md border border-edge bg-bg-elevated px-3 py-2 font-mono text-sm text-ink-high outline-none focus:border-brand-500"
          value={id}
          onChange={(e) => setId(e.target.value)}
          placeholder="my_strategy"
        />
        <span className="text-[10px] text-ink-dim">
          used as the crate name passed to cargo; keep it snake_case.
        </span>
      </label>

      <button
        type="button"
        disabled={!canProceed}
        onClick={onOpen}
        className="rounded-md bg-brand-500 px-3 py-2 text-sm font-semibold text-white hover:bg-brand-600 disabled:opacity-50"
      >
        open editor →
      </button>
    </main>
  );
}
