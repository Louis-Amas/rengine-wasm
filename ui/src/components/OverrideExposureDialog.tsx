"use client";

import { useEffect, useMemo, useState } from "react";
import clsx from "clsx";
import {
  accountKeyToString,
  collectAccounts,
  collectSymbolsForAccount,
  type AccountKey,
} from "@/lib/accounts";
import type { RengineState } from "@/lib/types";
import { AccountSelect } from "./AccountSelect";

// Explains why this dialog exists — `initial_cex_balance` overrides are
// subtracted from trade-derived exposure at engine startup, so they represent
// "I moved these funds manually, don't treat them as a trade."
const HELP =
  "Records a manual deposit / withdrawal. At engine boot the amount is subtracted from the trade-derived exposure so strategies see exposure relative to whatever was already in the account.";

export interface OverridePrefill {
  account: string;
  symbol: string;
  amount?: string;
}

export function OverrideExposureDialog({
  open,
  onClose,
  state,
  prefill,
  onSaved,
}: {
  open: boolean;
  onClose: () => void;
  state: RengineState | undefined;
  prefill?: OverridePrefill;
  onSaved?: () => void;
}) {
  const accounts = useMemo(() => collectAccounts(state), [state]);
  const [account, setAccount] = useState("");
  const [symbol, setSymbol] = useState("");
  const [customSymbol, setCustomSymbol] = useState("");
  const [amount, setAmount] = useState("");
  const [submitting, setSubmitting] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [note, setNote] = useState<string | null>(null);

  // Reset form on open, honoring any prefill the caller passed (e.g. clicked
  // "edit" on an existing override row).
  useEffect(() => {
    if (!open) return;
    setError(null);
    setNote(null);
    if (prefill) {
      setAccount(prefill.account);
      setSymbol(prefill.symbol);
      setCustomSymbol("");
      setAmount(prefill.amount ?? "");
    } else {
      setAccount("");
      setSymbol("");
      setCustomSymbol("");
      setAmount("");
    }
  }, [open, prefill]);

  const accountKey: AccountKey | null = useMemo(() => {
    if (!account) return null;
    const [venue, marketType, accountId] = account.split("|");
    if (!venue || !marketType || !accountId) return null;
    return { venue, marketType, accountId };
  }, [account]);

  const symbolChoices = useMemo(
    () => (accountKey ? collectSymbolsForAccount(state, accountKey) : []),
    [state, accountKey],
  );

  const effectiveSymbol = symbol === "__custom__" ? customSymbol.trim() : symbol;

  const canSubmit =
    !submitting &&
    !!account &&
    !!effectiveSymbol &&
    amount.trim().length > 0 &&
    Number.isFinite(Number(amount));

  if (!open) return null;

  const submit = async () => {
    setError(null);
    setNote(null);
    setSubmitting(true);
    try {
      const body = {
        account,
        symbol: effectiveSymbol,
        amount: amount.trim(),
      };
      const r = await fetch("/api/exposures/overrides", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify(body),
      });
      if (!r.ok) {
        const text = await r.text();
        throw new Error(`${r.status} ${text}`);
      }
      const payload = (await r.json()) as { note?: string };
      setNote(payload.note ?? "saved");
      onSaved?.();
      // Leave the modal open briefly so the operator sees the confirmation,
      // then close. Short enough to feel snappy, long enough to read.
      setTimeout(() => onClose(), 700);
    } catch (e) {
      setError((e as Error).message);
    } finally {
      setSubmitting(false);
    }
  };

  return (
    <div
      className="fixed inset-0 z-50 flex items-center justify-center bg-black/60 p-4 backdrop-blur-sm"
      onMouseDown={(e) => {
        if (e.target === e.currentTarget) onClose();
      }}
    >
      <div className="w-full max-w-md rounded-xl border border-edge bg-bg-elevated shadow-2xl">
        <div className="flex items-center justify-between border-b border-edge px-5 py-3">
          <div>
            <div className="text-sm font-semibold text-ink-high">
              override exposure
            </div>
            <div className="text-[11px] text-ink-muted">
              manual deposit · subtracted at engine boot
            </div>
          </div>
          <button
            type="button"
            onClick={onClose}
            className="rounded-md border border-edge px-2 py-1 text-xs text-ink-muted hover:border-brand-500 hover:text-ink-high"
          >
            close
          </button>
        </div>

        <div className="space-y-4 p-5">
          <p className="text-xs text-ink-muted">{HELP}</p>

          <label className="block space-y-1">
            <span className="text-[11px] uppercase tracking-wider text-ink-muted">
              account
            </span>
            <AccountSelect
              accounts={accounts}
              value={account}
              onChange={(next) => {
                setAccount(next);
                setSymbol("");
                setCustomSymbol("");
              }}
              disabled={submitting}
            />
          </label>

          <label className="block space-y-1">
            <span className="text-[11px] uppercase tracking-wider text-ink-muted">
              token
            </span>
            <div className="flex gap-2">
              <select
                className="field flex-1"
                value={symbol}
                onChange={(e) => setSymbol(e.target.value)}
                disabled={submitting || !account}
              >
                <option value="">choose token</option>
                {symbolChoices.map((s) => (
                  <option key={s} value={s}>
                    {s}
                  </option>
                ))}
                <option value="__custom__">custom…</option>
              </select>
              {symbol === "__custom__" && (
                <input
                  className="field w-28 uppercase"
                  placeholder="BTC"
                  value={customSymbol}
                  onChange={(e) => setCustomSymbol(e.target.value)}
                  disabled={submitting}
                  autoFocus
                />
              )}
            </div>
            {account && symbolChoices.length === 0 && symbol !== "__custom__" && (
              <span className="text-[11px] text-ink-dim">
                no tokens seen yet for this account — use custom…
              </span>
            )}
          </label>

          <label className="block space-y-1">
            <span className="text-[11px] uppercase tracking-wider text-ink-muted">
              amount{" "}
              <span className="text-ink-dim">
                (signed · negative for withdrawal)
              </span>
            </span>
            <input
              className="field w-full"
              placeholder="0.3"
              value={amount}
              onChange={(e) => setAmount(e.target.value)}
              disabled={submitting}
              inputMode="decimal"
            />
          </label>

          {error && (
            <div className="rounded-md border border-bear/40 bg-bear/10 px-3 py-2 text-xs text-bear">
              {error}
            </div>
          )}
          {note && (
            <div className="rounded-md border border-bull/40 bg-bull/10 px-3 py-2 text-xs text-bull">
              {note}
            </div>
          )}
        </div>

        <div className="flex items-center justify-end gap-2 border-t border-edge px-5 py-3">
          <button
            type="button"
            onClick={onClose}
            className="btn-ghost text-xs"
            disabled={submitting}
          >
            cancel
          </button>
          <button
            type="button"
            onClick={submit}
            disabled={!canSubmit}
            className={clsx(
              "btn-primary text-xs",
              !canSubmit && "cursor-not-allowed opacity-50",
            )}
          >
            {submitting ? "saving…" : "save override"}
          </button>
        </div>
      </div>
    </div>
  );
}
