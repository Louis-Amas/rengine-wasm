"use client";

import { useEffect, useMemo, useRef, useState } from "react";
import { ConnectionBar } from "@/components/ConnectionBar";
import { OrderBook } from "@/components/OrderBook";
import { PlaceOrder } from "@/components/PlaceOrder";
import { OpenOrders } from "@/components/OpenOrders";
import { Balances } from "@/components/Balances";
import { Positions } from "@/components/Positions";
import { TradesTape } from "@/components/TradesTape";
import { MarketSelector } from "@/components/MarketSelector";
import { AdminPanel } from "@/components/AdminPanel";
import { marketToString, type Market } from "@/lib/types";
import { resolveWsUrl, useMockWs } from "@/lib/useMockWs";
import { useAccounts } from "@/lib/useAccounts";
import { useMarkets } from "@/lib/useMarkets";

// Intentionally NOT the mock's internal DEFAULT_ACCOUNT ("mock_exchange_default_account").
// That reserved ID seeds the book on startup and has its trade/position events
// filtered out (see crates/mock-exchange/src/exchange.rs). Using a plain
// account name here means trades and position updates flow through to the UI.
const DEFAULT_ACCOUNT = "demo";

// Header display only — actual HTTP requests go through the Next.js
// `/api/proxy/*` route and are resolved server-side via MOCK_HTTP_URL.
function resolveHttpUrl(): string {
  const override = process.env.NEXT_PUBLIC_MOCK_HTTP_URL;
  if (override) return override;
  if (typeof window === "undefined") return "http://localhost:9010";
  const port = process.env.NEXT_PUBLIC_MOCK_HTTP_PORT ?? "9010";
  return `${window.location.protocol}//${window.location.hostname}:${port}`;
}

export default function Page() {
  // Lowercase to match how the mock seeds markets (e.g. `btc/usdc-perp`).
  // The mock matches market strings exactly — uppercase here would mean the
  // initial WS subscription targets a market the engine doesn't have.
  const [market, setMarket] = useState<Market>({
    base: "btc",
    quote: "usdc",
    market_type: "perp",
  });
  const [account, setAccount] = useState(DEFAULT_ACCOUNT);
  const [prefilledPrice, setPrefilledPrice] = useState<string | undefined>();
  const [accountsRefreshKey, setAccountsRefreshKey] = useState(0);

  const coin = useMemo(() => marketToString(market), [market]);

  const accounts = useAccounts(accountsRefreshKey);
  const markets = useMarkets();
  const ws = useMockWs({ coin, accountId: account });

  // Display URLs in the header — resolved client-side so they reflect the
  // host the user actually opened the UI on (e.g. rengine-finland-1).
  const [httpUrl, setHttpUrl] = useState("");
  const [wsUrl, setWsUrl] = useState("");
  useEffect(() => {
    setHttpUrl(resolveHttpUrl());
    setWsUrl(resolveWsUrl());
  }, []);

  const filteredOrders = useMemo(
    () => ws.orders.filter((o) => o.coin === coin),
    [ws.orders, coin],
  );

  // Auto-seed balances for the initial account once per browser session, so
  // the user lands on a page where trades/positions "just work" on a crossing
  // order. We skip this if the account is the mock's reserved DEFAULT_ACCOUNT
  // — the bin seeds that one itself.
  const autoSeeded = useRef(false);
  useEffect(() => {
    if (autoSeeded.current) return;
    if (account === "mock_exchange_default_account") return;
    autoSeeded.current = true;

    // Lowercase to match the mock's canonical currency casing — uppercase
    // here would create separate balance buckets the seeded books can't
    // settle against.
    const seed: Array<[string, string]> = [
      ["usdc", "1000000"],
      ["btc", "10"],
      ["eth", "100"],
    ];
    Promise.all(
      seed.map(([currency, amount]) =>
        fetch(`/api/proxy/balance/${encodeURIComponent(currency)}`, {
          method: "PUT",
          headers: { "content-type": "application/json" },
          body: JSON.stringify({ account, amount }),
        }),
      ),
    )
      .then(() => setAccountsRefreshKey((k) => k + 1))
      .catch(() => {
        // Silent — Admin panel's seed defaults button gives a louder path.
      });
  }, [account]);

  return (
    <>
      <ConnectionBar
        status={ws.status}
        lastEventAt={ws.lastEventAt}
        httpUrl={httpUrl}
        wsUrl={wsUrl}
      />

      <MarketSelector
        value={market}
        account={account}
        accounts={accounts}
        markets={markets}
        onMarketChange={setMarket}
        onAccountChange={setAccount}
      />

      <main className="mt-5 grid grid-cols-1 gap-5 xl:grid-cols-[minmax(0,420px)_minmax(0,1fr)_minmax(0,340px)]">
        <div className="flex flex-col gap-5">
          <OrderBook
            book={ws.book}
            onClickPrice={(p) => setPrefilledPrice(p)}
          />
        </div>

        <div className="flex flex-col gap-5">
          <OpenOrders orders={filteredOrders} account={account} />
          <TradesTape trades={ws.trades} />
          <div className="grid grid-cols-1 gap-5 md:grid-cols-2">
            <Balances balances={ws.balances} account={account} />
            <Positions positions={ws.positions} />
          </div>
        </div>

        <aside className="flex flex-col gap-5 xl:sticky xl:top-6 xl:self-start">
          <PlaceOrder
            market={market}
            account={account}
            prefilledPrice={prefilledPrice}
          />
          <AdminPanel
            account={account}
            market={market}
            onBalanceChanged={() => setAccountsRefreshKey((k) => k + 1)}
          />
        </aside>
      </main>
    </>
  );
}
