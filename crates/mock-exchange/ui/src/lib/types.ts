export type DecimalString = string;

export type Side = "bid" | "ask";
export type MarketType = "spot" | "perp";

export interface Market {
  base: string;
  quote: string;
  market_type: MarketType;
}

export function marketToString(m: Market): string {
  return `${m.base}/${m.quote}-${m.market_type}`;
}

export function parseMarket(s: string): Market | null {
  const [baseQuote, type] = s.split("-");
  if (!baseQuote || !type) return null;
  const [base, quote] = baseQuote.split("/");
  if (!base || !quote) return null;
  return { base, quote, market_type: type as MarketType };
}

export interface BookLevel {
  px: DecimalString;
  sz: DecimalString;
}

export interface BookData {
  coin: string;
  sequence_number: number;
  time: number;
  levels: [BookLevel[], BookLevel[]]; // [bids, asks]
}

export interface LatencyConfig {
  ws_latency: string; // humantime duration, e.g. "20ms"
  http_latency: string;
}

export interface Balance {
  currency: string;
  locked: DecimalString;
  total: DecimalString;
}

export type TimeInForce = "gtc" | "postOnly";
export type OrderTypeTag = "Market" | "Limit";
export type OrderTypeObj =
  | "Market"
  | { Limit: { price: DecimalString; tif: TimeInForce } };

export interface EngineOrder {
  id: number;
  cloid: string | null;
  side: Side;
  order_type: OrderTypeObj;
  original_size: DecimalString;
  size: DecimalString;
}

export interface Order {
  coin: string;
  oid: number;
  cloid: string | null;
  side: Side;
  limitPx: DecimalString;
  sz: DecimalString;
  origSz: DecimalString;
  timestamp: number;
  tif: TimeInForce;
  status: "new" | "updated" | "filled" | "cancelled";
}

export interface Trade {
  coin: string;
  side: Side;
  px: DecimalString;
  sz: DecimalString;
  time: number;
  oid: number;
  cloid: string | null;
  fee: DecimalString;
  feeToken: string;
  tid: number;
}

export interface PositionMetrics {
  market: string;
  size: DecimalString;
  entry_price: DecimalString;
  mark_price: DecimalString;
  collateral: DecimalString;
  leverage: DecimalString;
  liquidation_price: DecimalString;
  upnl: DecimalString;
}

export interface AccountMessage<T> {
  account: string;
  message: T;
}

export interface AccountSummary {
  account_id: string;
  balances: Balance[];
}
