"use client";

import { useState } from "react";
import type { Market } from "@/lib/types";

interface Props {
  account: string;
  market: Market;
  onBalanceChanged?: () => void;
}

const DEFAULT_SEED: Array<{ currency: string; amount: string }> = [
  { currency: "USDC", amount: "1000000" },
  { currency: "BTC", amount: "50" },
  { currency: "ETH", amount: "500" },
];

export function AdminPanel({ account, market, onBalanceChanged }: Props) {
  const [currency, setCurrency] = useState("USDC");
  const [amount, setAmount] = useState("100000");
  const [fundingRate, setFundingRate] = useState("0.0001");
  const [wsLatency, setWsLatency] = useState("0ms");
  const [httpLatency, setHttpLatency] = useState("0ms");
  const [toast, setToast] = useState<string | null>(null);

  const putBalance = async (currency: string, amount: string) => {
    return fetch(`/api/proxy/balance/${encodeURIComponent(currency)}`, {
      method: "PUT",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ account, amount }),
    });
  };

  const setBalance = async () => {
    setToast(null);
    const r = await putBalance(currency, amount);
    setToast(r.ok ? `balance updated: ${currency} = ${amount}` : `error ${r.status}`);
    if (r.ok) onBalanceChanged?.();
  };

  const seedDefaults = async () => {
    setToast("seeding default balances…");
    const results = await Promise.all(
      DEFAULT_SEED.map((b) => putBalance(b.currency, b.amount)),
    );
    const failed = results.filter((r) => !r.ok).length;
    setToast(
      failed === 0
        ? `seeded ${DEFAULT_SEED.length} balances on ${account}`
        : `seeded with ${failed} failures — check logs`,
    );
    if (failed === 0) onBalanceChanged?.();
  };

  const setFunding = async () => {
    setToast(null);
    const r = await fetch(
      `/api/proxy/funding/${market.market_type}/${market.base}/${market.quote}`,
      {
        method: "PUT",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ rate: fundingRate }),
      },
    );
    setToast(r.ok ? `funding rate ${fundingRate} applied` : `error ${r.status}`);
  };

  const setLatency = async () => {
    setToast(null);
    const r = await fetch(`/api/proxy/latency`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({
        ws_latency: wsLatency,
        http_latency: httpLatency,
      }),
    });
    setToast(r.ok ? "latency applied" : `error ${r.status}`);
  };

  const reconnect = async () => {
    setToast(null);
    const r = await fetch(`/api/proxy/reconnection`, { method: "POST" });
    setToast(r.ok ? "ws reconnection triggered" : `error ${r.status}`);
  };

  return (
    <div className="card">
      <div className="card-header">
        <span className="text-sm font-semibold">Admin controls</span>
        <span className="pill">mock only</span>
      </div>
      <div className="card-body space-y-4 text-sm">
        <Section title="Balances">
          <div className="grid grid-cols-[1fr_1fr_auto] gap-2">
            <input
              aria-label="Currency"
              className="field metric uppercase"
              value={currency}
              onChange={(e) => setCurrency(e.target.value.toUpperCase())}
            />
            <input
              aria-label="Amount"
              type="number"
              step="any"
              className="field metric"
              value={amount}
              onChange={(e) => setAmount(e.target.value)}
            />
            <button
              type="button"
              onClick={setBalance}
              className="btn-primary"
              aria-label="Set balance"
            >
              set
            </button>
          </div>
          <button
            type="button"
            onClick={seedDefaults}
            className="btn-ghost mt-2 w-full"
          >
            seed defaults (USDC / BTC / ETH)
          </button>
        </Section>

        <Section title="Funding rate">
          <div className="grid grid-cols-[1fr_auto] gap-2">
            <input
              aria-label="Funding rate"
              type="number"
              step="any"
              className="field metric"
              value={fundingRate}
              onChange={(e) => setFundingRate(e.target.value)}
            />
            <button
              type="button"
              onClick={setFunding}
              className="btn-primary"
              aria-label="Apply funding"
            >
              apply
            </button>
          </div>
          <p className="mt-1 text-[11px] text-ink-muted">
            settles against{" "}
            <span className="metric">
              {market.base}/{market.quote}-{market.market_type}
            </span>
          </p>
        </Section>

        <Section title="Simulated latency">
          <div className="grid grid-cols-[1fr_1fr_auto] gap-2">
            <div>
              <label className="text-[10px] text-ink-muted">ws</label>
              <input
                aria-label="WS latency"
                className="field metric"
                value={wsLatency}
                onChange={(e) => setWsLatency(e.target.value)}
                placeholder="e.g. 20ms"
              />
            </div>
            <div>
              <label className="text-[10px] text-ink-muted">http</label>
              <input
                aria-label="HTTP latency"
                className="field metric"
                value={httpLatency}
                onChange={(e) => setHttpLatency(e.target.value)}
                placeholder="e.g. 10ms"
              />
            </div>
            <div className="flex items-end">
              <button
                type="button"
                onClick={setLatency}
                className="btn-primary"
                aria-label="Apply latency"
              >
                apply
              </button>
            </div>
          </div>
        </Section>

        <Section title="Connection">
          <button type="button" onClick={reconnect} className="btn-ghost w-full">
            kick all websocket clients
          </button>
        </Section>

        {toast && (
          <div className="rounded-md bg-bg-sunk/70 px-3 py-2 text-xs text-ink-muted">
            {toast}
          </div>
        )}
      </div>
    </div>
  );
}

function Section({
  title,
  children,
}: {
  title: string;
  children: React.ReactNode;
}) {
  return (
    <div>
      <div className="mb-2 text-[11px] uppercase tracking-wider text-ink-muted">
        {title}
      </div>
      {children}
    </div>
  );
}
