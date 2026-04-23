"use client";

import { useEffect, useMemo, useState } from "react";
import clsx from "clsx";
import { parseBalanceKey, parseBookKey } from "@/lib/types";
import type { RengineState, Side, OrderType, TimeInForce } from "@/lib/types";

type Toast = { kind: "ok" | "err"; text: string } | null;

interface Props {
  state: RengineState | undefined;
  venue: string;
  instrument: string;
  displayLabel?: string;
  prefilledPrice?: string;
}

export function OrderForm({
  state,
  venue,
  instrument,
  displayLabel,
  prefilledPrice,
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

  const matchingAccounts = useMemo(
    () => accounts.filter((a) => a.split("|")[0] === venue),
    [accounts, venue],
  );

  const [account, setAccount] = useState("");
  const [side, setSide] = useState<Side>("Bid");
  const [orderType, setOrderType] = useState<OrderType>("Limit");
  const [price, setPrice] = useState("");
  const [size, setSize] = useState("");
  const [tif, setTif] = useState<TimeInForce>("GoodUntilCancelled");
  const [toast, setToast] = useState<Toast>(null);
  const [submitting, setSubmitting] = useState(false);

  useEffect(() => {
    if (matchingAccounts.length === 0) {
      if (account) setAccount("");
      return;
    }
    if (!matchingAccounts.includes(account)) {
      setAccount(matchingAccounts[0]);
    }
  }, [matchingAccounts, account]);

  useEffect(() => {
    if (prefilledPrice) setPrice(prefilledPrice);
  }, [prefilledPrice]);

  const noAccount = matchingAccounts.length === 0;
  const canSubmit =
    !!account &&
    !!instrument &&
    !!price &&
    !!size &&
    !submitting &&
    !!side &&
    !!orderType;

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
    <form onSubmit={submit} className={clsx("card", noAccount && "opacity-60")}>
      <div className="card-header">
        <span className="text-sm font-semibold">Place order</span>
        <span className="pill">unmanaged</span>
      </div>

      <div className="card-body space-y-3">
        <div>
          <label className="mb-1 block text-[11px] uppercase tracking-wider text-ink-muted">
            Market
          </label>
          <div className="field flex items-center justify-between text-xs">
            <span className="truncate font-mono">
              {venue && instrument
                ? (displayLabel ?? `${venue} · ${instrument}`)
                : "— pick market above —"}
            </span>
          </div>
        </div>

        <div>
          <label className="mb-1 block text-[11px] uppercase tracking-wider text-ink-muted">
            Account
          </label>
          <select
            className="field"
            value={account}
            onChange={(e) => setAccount(e.target.value)}
            disabled={noAccount}
          >
            {noAccount && (
              <option value="">
                {venue ? `no account for ${venue}` : "— no accounts yet —"}
              </option>
            )}
            {matchingAccounts.map((a) => (
              <option key={a} value={a}>
                {a}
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
          disabled={!canSubmit || noAccount}
          className={clsx(
            "btn-primary w-full",
            !noAccount && side === "Bid" && "bg-bull hover:bg-bull/90",
            !noAccount && side === "Ask" && "bg-bear hover:bg-bear/90",
            noAccount && "cursor-not-allowed bg-ink-muted/40 hover:bg-ink-muted/40",
          )}
          title={noAccount ? `no account registered for ${venue || "this market"}` : undefined}
        >
          {noAccount
            ? `no account for ${venue || "market"}`
            : submitting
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
