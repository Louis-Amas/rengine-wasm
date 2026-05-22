"use client";

import { useState } from "react";
import {
  marketToString,
  parseMarket,
  type AccountSummary,
  type Market,
  type MarketType,
} from "@/lib/types";

interface Props {
  value: Market;
  account: string;
  accounts: AccountSummary[];
  markets: Market[];
  onMarketChange: (m: Market) => void;
  onAccountChange: (account: string) => void;
}

export function MarketSelector({
  value,
  account,
  accounts,
  markets,
  onMarketChange,
  onAccountChange,
}: Props) {
  const [customOpen, setCustomOpen] = useState(false);
  const [base, setBase] = useState(value.base);
  const [quote, setQuote] = useState(value.quote);
  const [type, setType] = useState<MarketType>(value.market_type);
  const [newAccount, setNewAccount] = useState("");

  const applyCustom = (e: React.FormEvent) => {
    e.preventDefault();
    const next: Market = {
      base: base.trim().toLowerCase(),
      quote: quote.trim().toLowerCase(),
      market_type: type,
    };
    if (!next.base || !next.quote) return;
    onMarketChange(next);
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

  const currentString = marketToString(value);
  // Stable display order: by string. The selected market is always present
  // even if `/markets` hasn't returned yet, so the dropdown never shows
  // "nothing selected" relative to the active session.
  const marketStrings = Array.from(
    new Set([currentString, ...markets.map(marketToString)]),
  ).sort();

  return (
    <form onSubmit={applyCustom} className="card">
      <div className="card-header">
        <span className="text-sm font-semibold">Session</span>
        <span className="pill metric">{currentString}</span>
      </div>
      <div className="card-body grid grid-cols-1 gap-3">
        <div>
          <label className="mb-1 block text-[11px] uppercase tracking-wider text-ink-muted">
            Market
          </label>
          <div className="grid grid-cols-[1fr_auto] gap-2">
            <select
              aria-label="Market"
              className="field metric"
              value={currentString}
              onChange={(e) => {
                const m = parseMarket(e.target.value);
                if (m) onMarketChange(m);
              }}
            >
              {marketStrings.map((s) => (
                <option key={s} value={s}>
                  {s}
                </option>
              ))}
            </select>
            <button
              type="button"
              onClick={() => setCustomOpen((v) => !v)}
              className="btn-ghost"
              aria-expanded={customOpen}
            >
              {customOpen ? "cancel" : "+ custom"}
            </button>
          </div>
          <p className="mt-1 text-[11px] text-ink-muted">
            discovered from the mock&apos;s `/markets` endpoint. add a custom
            one if you need a market the mock hasn&apos;t seeded yet.
          </p>
        </div>

        {customOpen && (
          <div className="grid grid-cols-[1fr_1fr_110px_auto] gap-2 rounded-md border border-edge bg-bg-sunk/40 p-2">
            <Field label="Base">
              <input
                aria-label="Base"
                className="field metric"
                placeholder="btc"
                value={base}
                onChange={(e) => setBase(e.target.value)}
              />
            </Field>
            <Field label="Quote">
              <input
                aria-label="Quote"
                className="field metric"
                placeholder="usdc"
                value={quote}
                onChange={(e) => setQuote(e.target.value)}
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
          </div>
        )}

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
            only accounts with a non-zero balance are listed. create a new one
            below — it will appear here once you fund it.
          </p>
        </Field>

        <div className="grid grid-cols-[1fr_auto] gap-2">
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
