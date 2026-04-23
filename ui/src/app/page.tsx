"use client";

import { useEffect, useMemo, useState } from "react";
import { Header } from "@/components/Header";
import { MarketSelector } from "@/components/MarketSelector";
import { TopBook } from "@/components/TopBook";
import { OrderBookPanel } from "@/components/OrderBookPanel";
import { PositionsPanel } from "@/components/PositionsPanel";
import { BalancesPanel } from "@/components/BalancesPanel";
import { OpenOrdersPanel } from "@/components/OpenOrdersPanel";
import { OrderForm } from "@/components/OrderForm";
import { RawStateDrawer } from "@/components/RawStateDrawer";
import { AgenticChatDrawer } from "@/components/AgenticChatDrawer";
import { TradesPanel } from "@/components/TradesPanel";
import { ExposuresPanel } from "@/components/ExposuresPanel";
import { useRengineState } from "@/lib/useRengineState";
import { parseVenueBookKey } from "@/lib/types";
import { useVenueOutcomes } from "@/lib/useVenueOutcomes";
import { outcomeDisplayLabel } from "@/lib/predictionMarkets";

export default function Page() {
  const [refreshMs, setRefreshMs] = useState(2000);
  const { data, error, isLoading } = useRengineState(refreshMs);

  const status = error ? "error" : isLoading && !data ? "loading" : "ok";

  const [selection, setSelection] = useState<{
    venue: string;
    instrument: string;
  }>({ venue: "", instrument: "" });
  const [prefilledPrice, setPrefilledPrice] = useState<string | undefined>();

  const outcomes = useVenueOutcomes(selection.venue);

  const availableMarkets = useMemo(() => {
    const list: { venue: string; instrument: string }[] = [];
    for (const k of Object.keys(data?.book ?? {})) {
      const p = parseVenueBookKey(k);
      if (p) list.push(p);
    }
    return list;
  }, [data]);

  useEffect(() => {
    if (availableMarkets.length === 0) return;
    const stillValid = availableMarkets.some(
      (m) => m.venue === selection.venue && m.instrument === selection.instrument,
    );
    if (!stillValid) {
      const first = availableMarkets[0];
      setSelection({ venue: first.venue, instrument: first.instrument });
    }
  }, [availableMarkets, selection]);

  const displayLabel = useMemo(() => {
    if (!selection.venue || !selection.instrument) return undefined;
    const outcome = outcomes.get(selection.instrument);
    if (!outcome) return undefined;
    const question = outcome.question ?? outcome.instrument;
    return `${selection.venue} · ${question} — ${outcomeDisplayLabel(outcome)}`;
  }, [outcomes, selection]);

  const updatedAt = useMemo(() => (data ? new Date() : undefined), [data]);

  const cancelOrder = async (args: {
    venue: string;
    marketType: string;
    accountId: string;
    instrument: string;
    orderId: string;
  }) => {
    if (!confirm(`Cancel ${args.orderId}?`)) return;
    const account = `${args.venue}|${args.marketType}|${args.accountId}`;
    const payload = {
      BulkCancel: [
        account,
        [[args.instrument, { ExternalOrderId: args.orderId }]],
        "Unmanaged",
      ],
    };
    await fetch("/api/orders", {
      method: "DELETE",
      headers: { "content-type": "application/json" },
      body: JSON.stringify(payload),
    });
  };

  return (
    <>
      <Header
        status={status}
        updatedAt={updatedAt}
        refreshMs={refreshMs}
        onRefreshChange={setRefreshMs}
      />

      <div className="mb-5">
        <MarketSelector
          state={data}
          venue={selection.venue}
          instrument={selection.instrument}
          outcomes={outcomes}
          onChange={setSelection}
        />
      </div>

      <main className="grid grid-cols-1 gap-5 xl:grid-cols-[minmax(0,1fr)_360px]">
        <div className="flex flex-col gap-5">
          <div className="grid grid-cols-1 gap-5 lg:grid-cols-2">
            <TopBook
              state={data}
              selectedVenue={selection.venue}
              selectedInstrument={selection.instrument}
              displayLabel={displayLabel}
              onClickPrice={(_, price) => setPrefilledPrice(price)}
            />
            <PositionsPanel state={data} />
          </div>

          <OrderBookPanel
            state={data}
            selectedVenue={selection.venue}
            selectedInstrument={selection.instrument}
            displayLabel={displayLabel}
            onClickPrice={(_, price) => setPrefilledPrice(price)}
          />

          <OpenOrdersPanel state={data} onCancel={cancelOrder} />

          <BalancesPanel state={data} />

          <ExposuresPanel state={data} />

          <TradesPanel state={data} />

          <RawStateDrawer state={data} />
        </div>

        <aside className="flex flex-col gap-5 xl:sticky xl:top-6 xl:self-start">
          <OrderForm
            state={data}
            venue={selection.venue}
            instrument={selection.instrument}
            displayLabel={displayLabel}
            prefilledPrice={prefilledPrice}
          />
          <ConnectionHint error={error} />
        </aside>
      </main>

      <AgenticChatDrawer context={selection} />
    </>
  );
}

function ConnectionHint({ error }: { error: unknown }) {
  if (!error) return null;
  return (
    <div className="card">
      <div className="card-header">
        <span className="text-sm font-semibold text-bear">
          can&apos;t reach rengine
        </span>
        <span className="pill">/api/state</span>
      </div>
      <div className="card-body space-y-2 text-xs text-ink-muted">
        <p>
          The UI proxies through <span className="metric">/api/state</span>{" "}
          which reads <span className="metric">RENGINE_API_URL</span>{" "}
          (default <span className="metric">http://localhost:8080</span>).
        </p>
        <p>
          Start the trader with{" "}
          <span className="metric">cargo run --bin trader</span> or run the
          docker-compose stack from the repo root.
        </p>
      </div>
    </div>
  );
}
