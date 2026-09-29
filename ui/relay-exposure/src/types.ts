/** Raw shapes of the JSON Lines fixture (crates/integration-tests/fixtures/relay_trades_last_10m.jsonl). */

export type RawHeader = {
  kind: 'header';
  window_start: string;
  window_end: string;
  window?: string;
  trades: number;
  chains: number;
  currencies: number;
  candidates?: number;
  source?: string;
  filter?: string;
  by_status: Record<string, number>;
};

export type RawChain = {
  kind: 'chain';
  id: number;
  name: string;
  display_name: string;
  native_symbol: string;
  native_decimals: number;
  trades: number;
};

export type RawCurrency = {
  kind: 'currency';
  chain_id: number;
  address: string;
  symbol: string;
  name: string;
  decimals: number;
  id: string;
};

/**
 * One side of a trade. `amount` is an exact base-unit integer string.
 * `amount_usd` is absent from the live `relay-fleet` feed, which prices nothing.
 */
export type RawLeg = {
  id: string | null;
  symbol: string | null;
  address: string | null;
  decimals: number;
  amount: string;
  amount_usd?: string | null;
};

export type RawFeeCurrency = {
  id: string | null;
  symbol: string | null;
  address: string | null;
  chain_id: string | number | null;
  decimals: string | number;
};

export type RawFees = {
  currency: RawFeeCurrency;
  gas: string | null;
  fixed: string | null;
  price: string | null;
  app_fee: string | null;
  /** the platform fee's Relay share — identical to `platform_relay_fee` */
  gateway_fee: string | null;
  /** platform relay share + integrator share */
  platform_fee: string | null;
  platform_relay_fee?: string | null;
  platform_integrator_fee?: string | null;
  platform_bucket?: 'stable' | 'major' | 'minor' | 'bridge' | null;
  platform_rule_id?: string | null;
  platform_relay_bps?: number | null;
  platform_integrator_bps?: number | null;
  /** gas + fixed + price + app_fee + gateway_fee + platform_integrator_fee */
  total: string | null;
};

export type RawTx = {
  chain_id: number;
  status: string;
  refund_leg: boolean | null;
  /** native units of `chain_id`, gas actually paid for this leg */
  gas_fee: string;
  /** solver-side on-chain balance change of the leg: + for in_txs, - for out_txs */
  realized: string | null;
};

export type RawHedge = {
  action: 'hedge' | 'internal_hedge' | 'swap';
  kind?: string | null;
  token0: string;
  token1: string;
  /** 18-decimal fixed point regardless of token decimals */
  token0_amount: string;
  token1_amount: string;
  priced_by?: string | null;
};

export type RawTrade = {
  kind: 'trade';
  request_id: string;
  status: 'success' | 'fallback';
  fail_reason: string | null;
  origin_chain_id: number;
  destination_chain_id: number;
  /** the four below are fixture-only; the live fleet feed does not replay them */
  origin_type?: string;
  destination_type?: string;
  created_at?: string;
  updated_at?: string;
  user_in: RawLeg;
  solver_recv: RawLeg;
  solver_pay: RawLeg;
  user_out: RawLeg;
  relayer_fee: string | null;
  fees: RawFees | null;
  in_txs: RawTx[];
  out_txs: RawTx[];
  hedges: RawHedge[];
};

export type RawRecord = RawHeader | RawChain | RawCurrency | RawTrade;
