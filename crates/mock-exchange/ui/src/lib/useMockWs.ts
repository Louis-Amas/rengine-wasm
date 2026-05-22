"use client";

import { useEffect, useRef, useState } from "react";
import type {
  AccountMessage,
  Balance,
  BookData,
  Order,
  PositionMetrics,
  Trade,
} from "./types";

export type WsStatus = "idle" | "connecting" | "open" | "closed" | "error";

export interface WsState {
  book: BookData | null;
  orders: Order[];
  balances: Balance[];
  positions: PositionMetrics[];
  trades: Trade[];
  status: WsStatus;
  lastEventAt?: number;
}

export interface WsSubscriptions {
  coin?: string;
  accountId?: string;
  marketForFunding?: string;
}

const RECONNECT_DELAY_MS = 1500;

// Resolved at call time (inside the effect) rather than at module load so it
// can read `window.location` — the bundle is shared across every host the UI
// is served from (localhost:9012 in dev, rengine-finland-1:9012 in prod, …),
// so a baked-in `ws://localhost:9011` only works for the dev case. An explicit
// `NEXT_PUBLIC_MOCK_WS_URL` still wins if set.
export function resolveWsUrl(): string {
  const override = process.env.NEXT_PUBLIC_MOCK_WS_URL;
  if (override) return override;
  if (typeof window === "undefined") return "ws://localhost:9011";
  const port = process.env.NEXT_PUBLIC_MOCK_WS_PORT ?? "9011";
  const protocol = window.location.protocol === "https:" ? "wss:" : "ws:";
  return `${protocol}//${window.location.hostname}:${port}`;
}

// Consume messages emitted by `crates/mock-exchange/src/ws.rs`. The mock WS
// sends several distinct shapes on the same socket — we dispatch by the fields
// present in each payload instead of a type tag.
export function useMockWs(sub: WsSubscriptions): WsState {
  const [state, setState] = useState<WsState>({
    book: null,
    orders: [],
    balances: [],
    positions: [],
    trades: [],
    status: "idle",
  });

  const wsRef = useRef<WebSocket | null>(null);
  const reconnectRef = useRef<ReturnType<typeof setTimeout> | null>(null);

  useEffect(() => {
    let cancelled = false;

    // Reset the account-scoped slices on subscription change — orders/balances/
    // positions/trades from the previous account must not leak into the new
    // view. Book is coin-scoped so it's reset too; the first snapshot from the
    // new subscription will populate it.
    setState({
      book: null,
      orders: [],
      balances: [],
      positions: [],
      trades: [],
      status: "connecting",
    });

    const connect = () => {
      if (cancelled) return;
      setState((s) => ({ ...s, status: "connecting" }));
      const ws = new WebSocket(resolveWsUrl());
      wsRef.current = ws;

      ws.addEventListener("open", () => {
        setState((s) => ({ ...s, status: "open" }));
        if (sub.coin) {
          ws.send(
            JSON.stringify({
              method: "subscribe",
              subscription: { type: "l2Book", coin: sub.coin },
            }),
          );
        }
        if (sub.accountId) {
          for (const type of ["openOrders", "balances", "positions", "trades"]) {
            ws.send(
              JSON.stringify({
                method: "subscribe",
                subscription: { type, accountId: sub.accountId },
              }),
            );
          }
        }
      });

      ws.addEventListener("message", (ev) => {
        let msg: unknown;
        try {
          msg = JSON.parse(ev.data as string);
        } catch {
          return;
        }
        setState((s) => dispatch(s, msg));
      });

      ws.addEventListener("close", () => {
        setState((s) => ({ ...s, status: "closed" }));
        if (!cancelled) {
          reconnectRef.current = setTimeout(connect, RECONNECT_DELAY_MS);
        }
      });

      ws.addEventListener("error", () => {
        setState((s) => ({ ...s, status: "error" }));
      });
    };

    connect();

    return () => {
      cancelled = true;
      if (reconnectRef.current) clearTimeout(reconnectRef.current);
      wsRef.current?.close();
    };
  }, [sub.coin, sub.accountId]);

  return state;
}

function dispatch(prev: WsState, msg: unknown): WsState {
  if (typeof msg !== "object" || msg === null) return prev;
  const m = msg as Record<string, unknown>;
  const now = Date.now();

  // book snapshot / update
  if ("coin" in m && Array.isArray(m.levels)) {
    return { ...prev, book: msg as BookData, lastEventAt: now };
  }

  // account-scoped messages: { account, message }
  if ("account" in m && "message" in m) {
    const payload = m.message;
    // balances is an array
    if (Array.isArray(payload)) {
      const first = payload[0] as Record<string, unknown> | undefined;
      if (first && "currency" in first) {
        return {
          ...prev,
          balances: payload as Balance[],
          lastEventAt: now,
        };
      }
    }
    if (payload && typeof payload === "object") {
      const p = payload as Record<string, unknown>;
      // order has oid + limitPx
      if ("oid" in p && "limitPx" in p) {
        const am = msg as AccountMessage<Order>;
        return {
          ...prev,
          orders: mergeOrder(prev.orders, am.message),
          lastEventAt: now,
        };
      }
      // trade has tid + px
      if ("tid" in p && "px" in p) {
        const am = msg as AccountMessage<Trade>;
        return {
          ...prev,
          trades: [am.message, ...prev.trades].slice(0, 50),
          lastEventAt: now,
        };
      }
      // position has market + upnl
      if ("upnl" in p && "market" in p) {
        const am = msg as AccountMessage<PositionMetrics>;
        return {
          ...prev,
          positions: mergePosition(prev.positions, am.message),
          lastEventAt: now,
        };
      }
    }
  }
  return prev;
}

function mergeOrder(existing: Order[], order: Order): Order[] {
  const rest = existing.filter((o) => o.oid !== order.oid);
  if (order.status === "filled" || order.status === "cancelled") {
    return rest;
  }
  return [order, ...rest].slice(0, 100);
}

function mergePosition(
  existing: PositionMetrics[],
  p: PositionMetrics,
): PositionMetrics[] {
  const rest = existing.filter((x) => x.market !== p.market);
  return [p, ...rest];
}
