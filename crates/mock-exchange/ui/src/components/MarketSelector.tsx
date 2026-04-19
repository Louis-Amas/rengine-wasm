"use client";

import { useState } from "react";
import type { Market, MarketType } from "@/lib/types";

interface Props {
  value: Market;
  account: string;
  onMarketChange: (m: Market) => void;
  onAccountChange: (account: string) => void;
}

export function MarketSelector({
  value,
  account,
  onMarketChange,
  onAccountChange,
}: Props) {
  const [base, setBase] = useState(value.base);
  const [quote, setQuote] = useState(value.quote);
  const [type, setType] = useState<MarketType>(value.market_type);

  const apply = (e: React.FormEvent) => {
    e.preventDefault();
    onMarketChange({ base, quote, market_type: type });
  };

  return (
    <form onSubmit={apply} className="card">
      <div className="card-header">
        <span className="text-sm font-semibold">Session</span>
        <span className="pill metric">
          {value.base}/{value.quote}-{value.market_type}
        </span>
      </div>
      <div className="card-body grid grid-cols-[1fr_1fr_110px_auto] gap-2">
        <Field label="Base">
          <input
            aria-label="Base"
            className="field metric uppercase"
            value={base}
            onChange={(e) => setBase(e.target.value.toUpperCase())}
          />
        </Field>
        <Field label="Quote">
          <input
            aria-label="Quote"
            className="field metric uppercase"
            value={quote}
            onChange={(e) => setQuote(e.target.value.toUpperCase())}
          />
        </Field>
        <Field label="Type">
          <select
            aria-label="Type"
            className="field"
            value={type}
            onChange={(e) => setType(e.target.value as MarketType)}
          >
            <option value="spot">spot</option>
            <option value="perp">perp</option>
          </select>
        </Field>
        <div className="flex items-end">
          <button type="submit" className="btn-primary w-full">
            apply
          </button>
        </div>

        <div className="col-span-4">
          <Field label="Account">
            <input
              aria-label="Account"
              className="field metric"
              value={account}
              onChange={(e) => onAccountChange(e.target.value)}
            />
          </Field>
        </div>
      </div>
    </form>
  );
}

function Field({
  label,
  children,
}: {
  label: string;
  children: React.ReactNode;
}) {
  return (
    <div>
      <label className="mb-1 block text-[11px] uppercase tracking-wider text-ink-muted">
        {label}
      </label>
      {children}
    </div>
  );
}
