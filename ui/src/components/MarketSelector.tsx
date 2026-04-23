"use client";

import { useMemo } from "react";
import clsx from "clsx";
import { parseVenueBookKey } from "@/lib/types";
import type { RengineState } from "@/lib/types";
import {
  groupOutcomes,
  outcomeDisplayLabel,
} from "@/lib/predictionMarkets";
import type { MarketGroup, OutcomeInfo } from "@/lib/predictionMarkets";

interface Props {
  state: RengineState | undefined;
  venue: string;
  instrument: string;
  outcomes: Map<string, OutcomeInfo>;
  onChange: (sel: { venue: string; instrument: string }) => void;
}

export function MarketSelector({
  state,
  venue,
  instrument,
  outcomes,
  onChange,
}: Props) {
  const byVenue = useMemo(() => {
    const map = new Map<string, Set<string>>();
    for (const k of Object.keys(state?.book ?? {})) {
      const p = parseVenueBookKey(k);
      if (!p) continue;
      if (!map.has(p.venue)) map.set(p.venue, new Set());
      map.get(p.venue)!.add(p.instrument);
    }
    return map;
  }, [state]);

  const venues = useMemo(() => [...byVenue.keys()].sort(), [byVenue]);
  const instruments = useMemo(
    () => new Set(byVenue.get(venue) ?? []),
    [byVenue, venue],
  );

  // A venue is "prediction" when every streamed instrument has prediction
  // metadata. Mixed venues (unlikely in practice) fall back to the plain
  // instrument list so non-prediction markets don't get swallowed.
  const predictionMode = useMemo(() => {
    if (instruments.size === 0 || outcomes.size === 0) return false;
    for (const i of instruments) if (!outcomes.has(i)) return false;
    return true;
  }, [instruments, outcomes]);

  const groups = useMemo<MarketGroup[]>(() => {
    if (!predictionMode) return [];
    const list: OutcomeInfo[] = [];
    for (const i of instruments) {
      const o = outcomes.get(i);
      if (o) list.push(o);
    }
    return groupOutcomes(list);
  }, [predictionMode, instruments, outcomes]);

  const activeGroup = useMemo(
    () => groups.find((g) => g.outcomes.some((o) => o.instrument === instrument)),
    [groups, instrument],
  );

  const handleVenueChange = (nextVenue: string) => {
    const firstInstrument = [...(byVenue.get(nextVenue) ?? [])].sort()[0] ?? "";
    onChange({ venue: nextVenue, instrument: firstInstrument });
  };

  const handleGroupChange = (key: string) => {
    const group = groups.find((g) => g.key === key);
    if (!group || group.outcomes.length === 0) return;
    const preferred =
      group.outcomes.find((o) => o.side === "yes") ?? group.outcomes[0];
    onChange({ venue, instrument: preferred.instrument });
  };

  const headerLabel = activeGroup
    ? `${venue} · ${activeGroup.question}`
    : venue && instrument
      ? `${venue} · ${instrument}`
      : null;

  const plainInstruments = useMemo(
    () => [...instruments].sort(),
    [instruments],
  );

  return (
    <div className="card">
      <div className="card-header">
        <span className="text-sm font-semibold">Market</span>
        {headerLabel && (
          <span className="pill max-w-[60ch] truncate font-mono">
            {headerLabel}
          </span>
        )}
      </div>
      <div className="card-body grid grid-cols-1 gap-3 sm:grid-cols-2">
        <div>
          <label className="mb-1 block text-[11px] uppercase tracking-wider text-ink-muted">
            Venue
          </label>
          <select
            className="field"
            value={venue}
            onChange={(e) => handleVenueChange(e.target.value)}
            disabled={venues.length === 0}
          >
            {venues.length === 0 && <option value="">— no feeds —</option>}
            {venues.map((v) => (
              <option key={v} value={v}>
                {v}
              </option>
            ))}
          </select>
        </div>

        {predictionMode ? (
          <div>
            <label className="mb-1 block text-[11px] uppercase tracking-wider text-ink-muted">
              Market
            </label>
            <select
              className="field"
              value={activeGroup?.key ?? ""}
              onChange={(e) => handleGroupChange(e.target.value)}
              disabled={groups.length === 0}
            >
              {groups.length === 0 && (
                <option value="">no markets for {venue}</option>
              )}
              {groups.map((g) => (
                <option key={g.key} value={g.key}>
                  {g.question}
                </option>
              ))}
            </select>
          </div>
        ) : (
          <div>
            <label className="mb-1 block text-[11px] uppercase tracking-wider text-ink-muted">
              Instrument
            </label>
            <select
              className="field"
              value={instrument}
              onChange={(e) => onChange({ venue, instrument: e.target.value })}
              disabled={plainInstruments.length === 0}
            >
              {plainInstruments.length === 0 && (
                <option value="">
                  {venue ? `no books for ${venue}` : "select venue"}
                </option>
              )}
              {plainInstruments.map((i) => (
                <option key={i} value={i}>
                  {i}
                </option>
              ))}
            </select>
          </div>
        )}
      </div>

      {predictionMode && activeGroup && activeGroup.outcomes.length > 1 && (
        <div className="card-body border-t border-edge/60 pt-3">
          <div className="mb-1 text-[11px] uppercase tracking-wider text-ink-muted">
            Outcome
          </div>
          <div
            className="grid gap-2"
            style={{
              gridTemplateColumns: `repeat(${Math.min(activeGroup.outcomes.length, 4)}, minmax(0, 1fr))`,
            }}
          >
            {activeGroup.outcomes.map((o) => (
              <OutcomeButton
                key={o.instrument}
                outcome={o}
                active={o.instrument === instrument}
                onClick={() =>
                  onChange({ venue, instrument: o.instrument })
                }
              />
            ))}
          </div>
        </div>
      )}
    </div>
  );
}

function OutcomeButton({
  outcome,
  active,
  onClick,
}: {
  outcome: OutcomeInfo;
  active: boolean;
  onClick: () => void;
}) {
  const label = outcomeDisplayLabel(outcome);
  const isYes = outcome.side === "yes";
  const isNo = outcome.side === "no";
  return (
    <button
      type="button"
      onClick={onClick}
      className={clsx(
        "rounded-md border px-3 py-2 text-sm font-semibold uppercase tracking-wider transition-colors",
        active
          ? isYes
            ? "border-bull bg-bull/20 text-bull"
            : isNo
              ? "border-bear bg-bear/20 text-bear"
              : "border-accent bg-accent/20 text-ink-high"
          : "border-edge text-ink-muted hover:bg-bg-elevated",
      )}
    >
      {label}
    </button>
  );
}
