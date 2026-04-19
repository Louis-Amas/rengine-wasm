"use client";

import { useEffect, useMemo, useState } from "react";
import clsx from "clsx";
import { parseBalanceKey, parseBookKey, parseVenueBookKey } from "@/lib/types";
import type { RengineState, Side, OrderType, TimeInForce } from "@/lib/types";

type Toast = { kind: "ok" | "err"; text: string } | null;

interface Props {
  state: RengineState | undefined;
  prefilledPrice?: string;
  instrumentOverride?: string;
  venueOverride?: string;
  onSelectionChange?: (sel: { venue: string; instrument: string }) => void;
}

export function OrderForm({
  state,
  prefilledPrice,
  venueOverride,
  instrumentOverride,
  onSelectionChange,
}: Props) {
  const accounts = useMemo(() => {
    const set = new Set<string>();
    const collect = (obj: Record<string, unknown> | undefined) => {
      for (const k of Object.keys(obj ?? {})) {
        const p = parseBalanceKey(k) ?? parseBookKey(k);
        if (!p) continue;
        set.add(`${p.venue}|${p.marketType}|${p.accountId}`);
      }
    };
    collect(state?.balances);
    collect(state?.positions);
    collect(state?.open_orders);
    return [...set].sort();
  }, [state]);

  const markets = useMemo(() => {
    const byVenue = new Map<string, Set<string>>();
    for (const k of Object.keys(state?.book ?? {})) {
      const p = parseVenueBookKey(k);
      if (!p) continue;
      if (!byVenue.has(p.venue)) byVenue.set(p.venue, new Set());
      byVenue.get(p.venue)!.add(p.instrument);
    }
    return byVenue;
  }, [state]);

  const [account, setAccount] = useState("");
  const [instrument, setInstrument] = useState("");
  const [side, setSide] = useState<Side>("Bid");
  const [orderType, setOrderType] = useState<OrderType>("Limit");
  const [price, setPrice] = useState("");
  const [size, setSize] = useState("");
  const [tif, setTif] = useState<TimeInForce>("GoodUntilCancelled");
  const [toast, setToast] = useState<Toast>(null);
  const [submitting, setSubmitting] = useState(false);

  useEffect(() => {
    if (!account && accounts.length > 0) {
      setAccount(accounts[0]);
    } else if (account && !accounts.includes(account) && accounts.length > 0) {
      setAccount(accounts[0]);
    }
  }, [accounts, account]);

  const venueFromAccount = account.split("|")[0] ?? "";
  const activeVenue = venueOverride ?? venueFromAccount;
  const instrumentsForVenue = [...(markets.get(activeVenue) ?? [])].sort();

  useEffect(() => {
    if (instrumentOverride) {
      setInstrument(instrumentOverride);
      return;
    }
    if (
      instrumentsForVenue.length > 0 &&
      !instrumentsForVenue.includes(instrument)
    ) {
      setInstrument(instrumentsForVenue[0]);
    }
  }, [instrumentsForVenue, instrument, instrumentOverride]);

  useEffect(() => {
    if (prefilledPrice) setPrice(prefilledPrice);
  }, [prefilledPrice]);

  useEffect(() => {
    onSelectionChange?.({ venue: activeVenue, instrument });
  }, [activeVenue, instrument, onSelectionChange]);

  const canSubmit =
    account && instrument && price && size && !submitting && side && orderType;

  const submit = async (e: React.FormEvent) => {
    e.preventDefault();
    if (!canSubmit) return;
    setSubmitting(true);
    setToast(null);

    const payload = {
      BulkPost: [
        account,
        [
          [
            instrument,
            {
              side,
              price,
              size,
              tif,
              order_type: orderType,
              client_order_id: null,
            },
          ],
        ],
        "Unmanaged",
      ],
    };

    try {
      const r = await fetch("/api/orders", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify(payload),
      });
      if (!r.ok) {
        const err = await r.text();
        setToast({ kind: "err", text: err || `HTTP ${r.status}` });
      } else {
        setToast({ kind: "ok", text: "order submitted" });
        setSize("");
      }
    } catch (err) {
      setToast({ kind: "err", text: String(err) });
    } finally {
      setSubmitting(false);
    }
  };

  return (
    <form onSubmit={submit} className="card">
      <div className="card-header">
        <span className="text-sm font-semibold">Place order</span>
        <span className="pill">unmanaged</span>
      </div>

      <div className="card-body space-y-3">
        <div>
          <label className="mb-1 block text-[11px] uppercase tracking-wider text-ink-muted">
            Account
          </label>
          <select
            className="field"
            value={account}
            onChange={(e) => setAccount(e.target.value)}
            disabled={accounts.length === 0}
          >
            {accounts.length === 0 && (
              <option value="">— no accounts yet —</option>
            )}
            {accounts.map((a) => (
              <option key={a} value={a}>
                {a}
              </option>
            ))}
          </select>
        </div>

        <div>
          <label className="mb-1 block text-[11px] uppercase tracking-wider text-ink-muted">
            Instrument
          </label>
          <select
            className="field"
            value={instrument}
            onChange={(e) => setInstrument(e.target.value)}
            disabled={instrumentsForVenue.length === 0}
          >
            {instrumentsForVenue.length === 0 && (
              <option value="">
                {activeVenue ? `no books for ${activeVenue}` : "select account"}
              </option>
            )}
            {instrumentsForVenue.map((i) => (
              <option key={i} value={i}>
                {i}
              </option>
            ))}
          </select>
        </div>

        <div className="grid grid-cols-2 gap-2">
          <SideToggle value={side} onChange={setSide} />
          <div>
            <label className="mb-1 block text-[11px] uppercase tracking-wider text-ink-muted">
              Type
            </label>
            <select
              className="field"
              value={orderType}
              onChange={(e) => setOrderType(e.target.value as OrderType)}
            >
              <option value="Limit">Limit</option>
              <option value="Market">Market</option>
              <option value="Pegged">Pegged</option>
            </select>
          </div>
        </div>

        <div className="grid grid-cols-2 gap-2">
          <div>
            <label className="mb-1 block text-[11px] uppercase tracking-wider text-ink-muted">
              Price
            </label>
            <input
              type="number"
              step="any"
              className="field metric"
              value={price}
              onChange={(e) => setPrice(e.target.value)}
              disabled={orderType === "Market"}
              placeholder="0.00"
            />
          </div>
          <div>
            <label className="mb-1 block text-[11px] uppercase tracking-wider text-ink-muted">
              Size
            </label>
            <input
              type="number"
              step="any"
              className="field metric"
              value={size}
              onChange={(e) => setSize(e.target.value)}
              placeholder="0.00"
            />
          </div>
        </div>

        <div>
          <label className="mb-1 block text-[11px] uppercase tracking-wider text-ink-muted">
            Time in force
          </label>
          <select
            className="field"
            value={tif}
            onChange={(e) => setTif(e.target.value as TimeInForce)}
          >
            <option value="GoodUntilCancelled">GoodUntilCancelled</option>
            <option value="PostOnly">PostOnly</option>
            <option value="ImmediateOrCancel">ImmediateOrCancel</option>
            <option value="ReduceOnly">ReduceOnly</option>
          </select>
        </div>

        <button
          type="submit"
          disabled={!canSubmit}
          className={clsx(
            "btn-primary w-full",
            side === "Bid" && "bg-bull hover:bg-bull/90",
            side === "Ask" && "bg-bear hover:bg-bear/90",
          )}
        >
          {submitting
            ? "submitting…"
            : side === "Bid"
              ? `Buy ${instrument || ""}`.trim()
              : `Sell ${instrument || ""}`.trim()}
        </button>

        {toast && (
          <div
            className={clsx(
              "rounded-md px-3 py-2 text-xs",
              toast.kind === "ok"
                ? "bg-bull/10 text-bull"
                : "bg-bear/10 text-bear",
            )}
          >
            {toast.text}
          </div>
        )}
      </div>
    </form>
  );
}

function SideToggle({
  value,
  onChange,
}: {
  value: Side;
  onChange: (s: Side) => void;
}) {
  return (
    <div>
      <label className="mb-1 block text-[11px] uppercase tracking-wider text-ink-muted">
        Side
      </label>
      <div className="grid grid-cols-2 overflow-hidden rounded-md border border-edge">
        <button
          type="button"
          onClick={() => onChange("Bid")}
          className={clsx(
            "py-2 text-sm font-semibold transition-colors",
            value === "Bid"
              ? "bg-bull/20 text-bull"
              : "text-ink-muted hover:bg-bg-elevated",
          )}
        >
          BUY
        </button>
        <button
          type="button"
          onClick={() => onChange("Ask")}
          className={clsx(
            "py-2 text-sm font-semibold transition-colors",
            value === "Ask"
              ? "bg-bear/20 text-bear"
              : "text-ink-muted hover:bg-bg-elevated",
          )}
        >
          SELL
        </button>
      </div>
    </div>
  );
}
