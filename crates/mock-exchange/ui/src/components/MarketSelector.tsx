"use client";

import { useState } from "react";
import type { AccountSummary, Market, MarketType } from "@/lib/types";

interface Props {
  value: Market;
  account: string;
  accounts: AccountSummary[];
  onMarketChange: (m: Market) => void;
  onAccountChange: (account: string) => void;
}

export function MarketSelector({
  value,
  account,
  accounts,
  onMarketChange,
  onAccountChange,
}: Props) {
  const [base, setBase] = useState(value.base);
  const [quote, setQuote] = useState(value.quote);
  const [type, setType] = useState<MarketType>(value.market_type);
  const [newAccount, setNewAccount] = useState("");

  const apply = (e: React.FormEvent) => {
    e.preventDefault();
    onMarketChange({ base, quote, market_type: type });
  };

  const createAccount = (e: React.FormEvent) => {
    e.preventDefault();
    const trimmed = newAccount.trim();
    if (!trimmed) return;
    onAccountChange(trimmed);
    setNewAccount("");
  };

  const knownIds = accounts.map((a) => a.account_id);
  const selectedIsKnown = knownIds.includes(account);
  // Preserve the current account in the dropdown even before the accounts
  // list picks it up (right after switching, or for a freshly-created account
  // that hasn't been funded yet).
  const options = selectedIsKnown ? knownIds : [account, ...knownIds];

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
            <select
              aria-label="Account"
              className="field metric"
              value={account}
              onChange={(e) => onAccountChange(e.target.value)}
              disabled={options.length === 0}
            >
              {options.length === 0 && (
                <option value="">— no funded accounts yet —</option>
              )}
              {options.map((id) => (
                <option key={id} value={id}>
                  {id}
                </option>
              ))}
            </select>
            <p className="mt-1 text-[11px] text-ink-muted">
              only accounts with a non-zero balance are listed. create a new
              one below — it will appear here once you fund it.
            </p>
          </Field>
        </div>

        <div className="col-span-4 grid grid-cols-[1fr_auto] gap-2">
          <input
            aria-label="New account"
            className="field metric"
            placeholder="new account id (e.g. alice)"
            value={newAccount}
            onChange={(e) => setNewAccount(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === "Enter") createAccount(e);
            }}
          />
          <button
            type="button"
            onClick={createAccount}
            className="btn-ghost"
            disabled={!newAccount.trim()}
          >
            switch
          </button>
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
