// Shapes of rengine API responses. Fields that come from serde-serialised
// `rust_decimal::Decimal` are represented as strings — we keep them as strings
// so precision is never silently lost.

export type DecimalString = string;

export interface Level {
  price: DecimalString;
  size: DecimalString;
}

export interface TopBookUpdate {
  top_ask: Level;
  top_bid: Level;
}

export interface OrderBook {
  bids: Level[];
  asks: Level[];
  sequence: number;
  received_at_ms: number;
}

export type Side = "Bid" | "Ask";
export type OrderType = "Limit" | "Market" | "Pegged";
export type TimeInForce =
  | "GoodUntilCancelled"
  | "PostOnly"
  | "ImmediateOrCancel"
  | "ReduceOnly"
  | "Unknown";

export interface OrderInfo {
  side: Side;
  price: DecimalString;
  size: DecimalString;
  tif: TimeInForce;
  order_type?: OrderType;
  client_order_id?: string | null;
}

// All rengine map keys are pipe-delimited strings — we parse them client-side.
// Shapes below mirror `crates/types/src/identifiers.rs`.
export interface BookKeyParts {
  venue: string;
  marketType: string;
  accountId: string;
  instrument: string;
}

export interface VenueBookKeyParts {
  venue: string;
  instrument: string;
}

export interface BalanceKeyParts {
  venue: string;
  marketType: string;
  accountId: string;
  symbol: string;
}

export interface PerpPosition {
  size: DecimalString;
  entry_price: DecimalString;
  mark_price: DecimalString;
  leverage: DecimalString;
  liquidation_price: DecimalString;
  unrealized_pnl: DecimalString;
}

export interface RengineState {
  indicators?: Record<string, DecimalString>;
  balances?: Record<string, DecimalString>;
  book?: Record<string, TopBookUpdate>;
  orderbooks?: Record<string, OrderBook>;
  open_orders?: Record<string, Record<string, OrderInfo>>;
  positions?: Record<string, PerpPosition>;
  spot_exposures?: Record<string, DecimalString>;
  market_specs?: Record<string, unknown>;
  storage?: Record<string, unknown>;
}

export function parseBookKey(key: string): BookKeyParts | null {
  const parts = key.split("|");
  if (parts.length < 4) return null;
  const [venue, marketType, accountId, ...rest] = parts;
  return { venue, marketType, accountId, instrument: rest.join("|") };
}

export function parseBalanceKey(key: string): BalanceKeyParts | null {
  const parts = key.split("|");
  if (parts.length < 4) return null;
  const [venue, marketType, accountId, ...rest] = parts;
  return { venue, marketType, accountId, symbol: rest.join("|") };
}

export function parseVenueBookKey(key: string): VenueBookKeyParts | null {
  const idx = key.indexOf("|");
  if (idx < 0) return null;
  return { venue: key.slice(0, idx), instrument: key.slice(idx + 1) };
}

export function accountLabel(account: {
  venue: string;
  marketType: string;
  accountId: string;
}): string {
  return `${account.venue}|${account.marketType}|${account.accountId}`;
}
