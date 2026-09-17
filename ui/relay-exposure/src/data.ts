import type { RawChain, RawCurrency, RawHeader, RawHedge, RawLeg, RawRecord, RawTrade } from './types';
import { toWad } from './format';

export type MapBig = Map<string, bigint>;

export function addTo(m: MapBig, key: string, v: bigint): void {
  if (v === 0n) {
    if (!m.has(key)) m.set(key, 0n);
    return;
  }
  m.set(key, (m.get(key) ?? 0n) + v);
}

export function dropZeros(m: MapBig): MapBig {
  for (const [k, v] of [...m]) if (v === 0n) m.delete(k);
  return m;
}

export type HedgeCheck = {
  /** net per-token effect of the trade's hedge rows, 18-dec */
  net: MapBig;
  /** what the quote says the accumulation should be: +solver_recv, -solver_pay */
  quote: MapBig;
  /** what the chain actually moved: in_txs.realized / out_txs.realized */
  realized: MapBig;
  matchesQuote: boolean;
  matchesRealized: boolean;
  /** true once the internal_hedge (app-fee / sponsor-fee) rows are excluded */
  matchesQuoteNetOfInternal: boolean;
  hasHedges: boolean;
};

/**
 * `relayer_fee` is an integer with no currency attached. On a same-currency
 * bridge it is exactly `user_in - user_out` in the user_out currency. When the
 * destination leg is a swap, the user_out leg can be a token the solver never
 * touches (and whose decimals do not match), and the fee is denominated in the
 * currency the solver actually paid. We resolve the denomination by trying
 * user_out, then solver_pay, then the quote's fee currency, and keeping the
 * first candidate whose implied USD value is a plausible fee for the trade.
 */
export type RelayerFee = {
  id: string;
  symbol: string;
  decimals: number;
  raw: bigint;
  wad: bigint;
  basis: 'user_out' | 'solver_pay' | 'fee_currency';
  /** exact: equals user_in - user_out. inferred: picked by plausibility. */
  confidence: 'exact' | 'inferred' | 'unknown';
  usd: number | null;
};

export type PreparedTrade = {
  index: number;
  raw: RawTrade;
  /** exposure delta per chain-agnostic currency id, 18-dec */
  exposure: MapBig;
  /** exposure delta per `${chainId}|${currencyId}`, 18-dec */
  exposureByChain: MapBig;
  /** refunded on the origin chain: +recv then -recv, so no net exposure */
  refunded: boolean;
  relayerFee: RelayerFee | null;
  /** relayer_fee is only unambiguously user_in - user_out on a same-currency bridge */
  relayerFeeSameCurrency: boolean;
  relayerFeeMatchesDiff: boolean;
  userDiffWad: bigint | null;
  gasOut: Map<number, bigint>;
  gasIn: Map<number, bigint>;
  hedge: HedgeCheck;
  pairKey: string;
  usd: { in: number; out: number; recv: number; pay: number };
};

export type Fixture = {
  header: RawHeader;
  chains: Map<number, RawChain>;
  currencies: RawCurrency[];
  /** chain-agnostic id -> the rows that carry it, for the per-chain breakdown */
  currencyById: Map<string, RawCurrency[]>;
  trades: PreparedTrade[];
  /** best-effort USD per whole unit, purely for display/bar scaling */
  pricesUsd: Map<string, number>;
  symbols: Map<string, string>;
};

const num = (s: string | null | undefined): number => (s == null ? 0 : Number(s) || 0);

function legWad(leg: RawLeg): bigint {
  return toWad(leg.amount, leg.decimals);
}

function hedgeNet(hedges: RawHedge[], skipInternal: boolean): MapBig {
  const m: MapBig = new Map();
  for (const h of hedges) {
    if (skipInternal && h.action === 'internal_hedge') continue;
    addTo(m, h.token0, BigInt(h.token0_amount));
    addTo(m, h.token1, BigInt(h.token1_amount));
  }
  return dropZeros(m);
}

function sameKeys(a: MapBig, b: MapBig): boolean {
  const keys = new Set([...a.keys(), ...b.keys()]);
  for (const k of keys) if ((a.get(k) ?? 0n) !== (b.get(k) ?? 0n)) return false;
  return true;
}

/** Try one denomination for the raw relayer_fee integer. */
function feeCandidate(
  raw: RawTrade,
  basis: RelayerFee['basis'],
  id: string | null | undefined,
  symbol: string | null | undefined,
  decimals: number | null | undefined,
  prices: Map<string, number>,
): RelayerFee | null {
  if (!id || decimals == null || !Number.isFinite(decimals) || raw.relayer_fee == null) return null;
  const value = BigInt(raw.relayer_fee);
  const price = prices.get(id);
  return {
    id,
    symbol: symbol ?? id,
    decimals,
    raw: value,
    wad: toWad(value, decimals),
    basis,
    confidence: 'inferred',
    usd: price == null ? null : (Number(value) / 10 ** decimals) * price,
  };
}

function resolveRelayerFee(raw: RawTrade, userDiffWad: bigint, prices: Map<string, number>): RelayerFee | null {
  if (raw.relayer_fee == null) return null;
  const candidates = [
    feeCandidate(raw, 'user_out', raw.user_out.id, raw.user_out.symbol, raw.user_out.decimals, prices),
    feeCandidate(raw, 'solver_pay', raw.solver_pay.id, raw.solver_pay.symbol, raw.solver_pay.decimals, prices),
    raw.fees
      ? feeCandidate(
          raw,
          'fee_currency',
          raw.fees.currency.id,
          raw.fees.currency.symbol,
          Number(raw.fees.currency.decimals),
          prices,
        )
      : null,
  ].filter((c): c is RelayerFee => c !== null);
  if (candidates.length === 0) return null;

  // Exact: the fee is literally what the user paid minus what the user got.
  const userOut = candidates.find((c) => c.basis === 'user_out');
  if (userOut && userOut.wad === userDiffWad) return { ...userOut, confidence: 'exact' };

  const tradeUsd = num(raw.user_in.amount_usd) || num(raw.solver_recv.amount_usd);
  if (tradeUsd > 0) {
    const plausible = candidates.find(
      (c) => c.usd != null && c.usd > tradeUsd * 1e-5 && c.usd < tradeUsd * 0.2,
    );
    if (plausible) return plausible;
  }
  return { ...(userOut ?? candidates[0]), confidence: 'unknown' };
}

function prepare(raw: RawTrade, index: number, prices: Map<string, number>): PreparedTrade {
  const refunded = raw.status === 'fallback';
  const recv = raw.solver_recv;
  const pay = raw.solver_pay;

  // Exposure: the solver receives `solver_recv` on the origin chain and pays
  // `solver_pay` on the destination chain. A fallback refunds the user on the
  // origin chain, so it is +recv then -recv: no net exposure, only gas.
  const exposure: MapBig = new Map();
  const exposureByChain: MapBig = new Map();
  if (!refunded) {
    if (recv.id) {
      addTo(exposure, recv.id, legWad(recv));
      addTo(exposureByChain, `${raw.origin_chain_id}|${recv.id}`, legWad(recv));
    }
    if (pay.id) {
      addTo(exposure, pay.id, -legWad(pay));
      addTo(exposureByChain, `${raw.destination_chain_id}|${pay.id}`, -legWad(pay));
    }
  }
  dropZeros(exposure);
  dropZeros(exposureByChain);

  // Quoted accumulation vs what the legs actually realized on chain.
  const quote: MapBig = new Map();
  if (!refunded) {
    if (recv.id) addTo(quote, recv.id, legWad(recv));
    if (pay.id) addTo(quote, pay.id, -legWad(pay));
  }
  dropZeros(quote);

  const realized: MapBig = new Map();
  for (const tx of raw.in_txs) {
    if (tx.realized == null || !recv.id) continue;
    addTo(realized, recv.id, toWad(tx.realized, recv.decimals));
  }
  if (!refunded) {
    for (const tx of raw.out_txs) {
      if (tx.realized == null || !pay.id) continue;
      addTo(realized, pay.id, toWad(tx.realized, pay.decimals));
    }
  }
  dropZeros(realized);

  const net = hedgeNet(raw.hedges, false);
  const netNoInternal = hedgeNet(raw.hedges, true);

  const gasOut = new Map<number, bigint>();
  for (const tx of raw.out_txs) gasOut.set(tx.chain_id, (gasOut.get(tx.chain_id) ?? 0n) + BigInt(tx.gas_fee));
  const gasIn = new Map<number, bigint>();
  for (const tx of raw.in_txs) gasIn.set(tx.chain_id, (gasIn.get(tx.chain_id) ?? 0n) + BigInt(tx.gas_fee));

  const outId = raw.user_out.id;
  const sameCurrency = !!raw.user_in.id && !!outId && raw.user_in.id === outId;
  const userDiffWad = legWad(raw.user_in) - legWad(raw.user_out);
  const relayerFee = resolveRelayerFee(raw, userDiffWad, prices);

  return {
    index,
    raw,
    exposure,
    exposureByChain,
    refunded,
    relayerFee,
    relayerFeeSameCurrency: sameCurrency,
    relayerFeeMatchesDiff: relayerFee != null && relayerFee.wad === userDiffWad,
    userDiffWad,
    gasOut,
    gasIn,
    hedge: {
      net,
      quote,
      realized,
      hasHedges: raw.hedges.length > 0,
      matchesQuote: raw.hedges.length > 0 && sameKeys(net, quote),
      matchesRealized: raw.hedges.length > 0 && sameKeys(net, realized),
      matchesQuoteNetOfInternal: raw.hedges.length > 0 && sameKeys(netNoInternal, quote),
    },
    pairKey: `${recv.id ?? '?'}→${pay.id ?? '?'}`,
    usd: {
      in: num(raw.user_in.amount_usd),
      out: num(raw.user_out.amount_usd),
      recv: num(recv.amount_usd),
      pay: num(pay.amount_usd),
    },
  };
}

export function parseFixture(text: string): Fixture {
  let header: RawHeader | null = null;
  const chains: RawChain[] = [];
  const currencies: RawCurrency[] = [];
  const rawTrades: RawTrade[] = [];

  let start = 0;
  while (start < text.length) {
    let end = text.indexOf('\n', start);
    if (end === -1) end = text.length;
    const line = text.slice(start, end).trim();
    start = end + 1;
    if (!line) continue;
    const rec = JSON.parse(line) as RawRecord;
    switch (rec.kind) {
      case 'header':
        header = rec;
        break;
      case 'chain':
        chains.push(rec);
        break;
      case 'currency':
        currencies.push(rec);
        break;
      case 'trade':
        rawTrades.push(rec);
        break;
    }
  }
  if (!header) throw new Error('fixture has no header line');
  return buildFixture(header, chains, currencies, rawTrades);
}

/**
 * Shared by the JSONL fixture and by the live `relay-fleet` feed: index the
 * chains and currencies, derive the display-only USD prices from whatever
 * `amount_usd` values the source carries, then prepare every trade.
 */
export function buildFixture(
  header: RawHeader,
  chainList: RawChain[],
  currencies: RawCurrency[],
  rawTrades: RawTrade[],
): Fixture {
  const chains = new Map<number, RawChain>();
  for (const c of chainList) chains.set(c.id, c);

  const pricesUsd = new Map<string, number>();
  const symbols = new Map<string, string>();
  for (const c of currencies) if (!symbols.has(c.id)) symbols.set(c.id, c.symbol);
  for (const rec of rawTrades) {
    for (const leg of [rec.user_in, rec.user_out, rec.solver_recv, rec.solver_pay]) {
      if (!leg.id) continue;
      if (leg.symbol && !symbols.has(leg.id)) symbols.set(leg.id, leg.symbol);
      if (!leg.amount_usd || leg.amount === '0') continue;
      // display-only price, derived from the USD the capture recorded
      const whole = Number(leg.amount) / 10 ** leg.decimals;
      const p = Number(leg.amount_usd) / whole;
      if (Number.isFinite(p) && p > 0) pricesUsd.set(leg.id, p);
    }
  }

  // The relayer-fee denomination heuristic needs the price map, which is only
  // complete once every trade has been seen.
  const trades = rawTrades.map((raw, i) => prepare(raw, i, pricesUsd));

  const currencyById = new Map<string, RawCurrency[]>();
  for (const c of currencies) {
    const list = currencyById.get(c.id);
    if (list) list.push(c);
    else currencyById.set(c.id, [c]);
  }

  return { header, chains, currencies, currencyById, trades, pricesUsd, symbols };
}

export type Totals = {
  /** 18-dec exposure per currency id */
  exposure: MapBig;
  /** 18-dec exposure per `${chainId}|${currencyId}` */
  exposureByChain: MapBig;
  /** relayer fees collected, 18-dec, by resolved fee currency id */
  relayerFees: MapBig;
  /** fees whose denomination could not be pinned down; kept out of the total */
  relayerFeesUnknown: MapBig;
  /** gas the solver paid on destination fills, native base units per chain */
  gasOut: Map<number, bigint>;
  /** gas on the origin/deposit legs, native base units per chain */
  gasIn: Map<number, bigint>;
  pairs: Map<string, number>;
  usdRecv: number;
  usdPay: number;
  usdFees: number;
  statuses: { success: number; fallback: number };
  hedge: { matched: number; mismatched: number; none: number };
};

export function emptyTotals(): Totals {
  return {
    exposure: new Map(),
    exposureByChain: new Map(),
    relayerFees: new Map(),
    relayerFeesUnknown: new Map(),
    gasOut: new Map(),
    gasIn: new Map(),
    pairs: new Map(),
    usdRecv: 0,
    usdPay: 0,
    usdFees: 0,
    statuses: { success: 0, fallback: 0 },
    hedge: { matched: 0, mismatched: 0, none: 0 },
  };
}

/** Fold the first `played` prepared trades into running totals. O(played). */
export function accumulate(trades: PreparedTrade[], played: number): Totals {
  const t = emptyTotals();
  for (let i = 0; i < played; i++) {
    const tr = trades[i];
    for (const [k, v] of tr.exposure) addTo(t.exposure, k, v);
    for (const [k, v] of tr.exposureByChain) addTo(t.exposureByChain, k, v);
    if (tr.relayerFee) {
      const bucket = tr.relayerFee.confidence === 'unknown' ? t.relayerFeesUnknown : t.relayerFees;
      addTo(bucket, tr.relayerFee.id, tr.relayerFee.wad);
    }
    for (const [c, g] of tr.gasOut) t.gasOut.set(c, (t.gasOut.get(c) ?? 0n) + g);
    for (const [c, g] of tr.gasIn) t.gasIn.set(c, (t.gasIn.get(c) ?? 0n) + g);
    t.pairs.set(tr.pairKey, (t.pairs.get(tr.pairKey) ?? 0) + 1);
    // a fallback is refunded on the origin chain, so neither leg is a real flow
    t.usdRecv += tr.refunded ? 0 : tr.usd.recv;
    t.usdPay += tr.refunded ? 0 : tr.usd.pay;
    if (tr.relayerFee && tr.relayerFee.confidence !== 'unknown' && tr.relayerFee.usd != null)
      t.usdFees += tr.relayerFee.usd;
    if (tr.refunded) t.statuses.fallback++;
    else t.statuses.success++;
    if (!tr.hedge.hasHedges) t.hedge.none++;
    else if (tr.hedge.matchesQuote || tr.hedge.matchesRealized || tr.hedge.matchesQuoteNetOfInternal)
      t.hedge.matched++;
    else t.hedge.mismatched++;
  }
  return t;
}

/** All pair keys with their full-fixture counts, for the pairs table. */
export function allPairCounts(trades: PreparedTrade[]): Map<string, number> {
  const m = new Map<string, number>();
  for (const tr of trades) m.set(tr.pairKey, (m.get(tr.pairKey) ?? 0) + 1);
  return m;
}
