/**
 * Client for the `relay-fleet` service (crates/relay-fleet).
 *
 * The service boots one anvil per real chain, runs the real rengine engine on
 * top of them and replays the captured production trades on demand. Everything
 * here is exact: amounts stay strings and are only ever turned into `BigInt`.
 * Nothing in this module is used in fixture mode.
 */

import type { AssetMap } from './assets';
import { buildFixture, type Fixture } from './data';
import type { RawChain, RawCurrency, RawFees, RawHeader, RawLeg, RawTrade, RawTx, RawHedge } from './types';

export const DEFAULT_FLEET_URL = 'http://127.0.0.1:5184';

/** `VITE_FLEET_URL` wins; otherwise the service's default port on localhost. */
export const FLEET_BASE = (import.meta.env.VITE_FLEET_URL ?? DEFAULT_FLEET_URL).replace(/\/+$/, '');

export type LiquidityPosition = {
  asset: string;
  chain_id: number | null;
  amount: string;
  target_amount: string | null;
  deviation: string | null;
  target_source: string | null;
  risk_group: string;
};

export type LiquidityExposure = {
  scale_decimals: number;
  operations: number;
  unreconciled_operations: number;
  positions: LiquidityPosition[];
  chain_positions: LiquidityPosition[];
  risk_groups: { risk_group: string; deviation: string | null; missing_targets: string[] }[];
  targets_fresh: boolean;
  complete: boolean;
  caveats: string[];
};

export function fetchLiquidityExposure(base: string): Promise<LiquidityExposure> {
  return request(base, '/relay/liquidity');
}

/* ------------------------------------------------------------------ status */

export type FleetChain = {
  id: number;
  venue: string;
  display_name: string;
  native_symbol: string;
  rpc: string;
  /** human strings like `USDC 0x36… (6 dec)` */
  tokens: string[];
};

/** Connection details for the ClickHouse container the fleet boots. */
export type ClickhouseInfo = {
  /** ClickHouse HTTP interface, e.g. http://127.0.0.1:55030 */
  url: string;
  user: string;
  password: string;
  database: string;
  curl_example: string;
};

export type FleetStatus = {
  chains: FleetChain[];
  /** trades in the replay list (already restricted to the booted chains) */
  trades: number;
  /** how many of them have been performed on chain already */
  performed: number;
  window_start: string;
  window_end: string;
  solver: string;
  user: string;
  amount_sources: Record<string, number>;
  /** null when the service was started with `RELAY_FLEET_CLICKHOUSE=0` */
  clickhouse?: ClickhouseInfo | null;
  /** every tracked asset by its engine id; absent on older services */
  assets?: AssetMap | null;
};

/* ------------------------------------------------------------------ trades */

type ApiLeg = {
  id: string | null;
  symbol: string | null;
  address: string | null;
  decimals: number;
  amount: string;
  amount_usd?: string | null;
};

type ApiFees = {
  currency?: { id?: string | null; symbol?: string | null; address?: string | null; chain_id?: string | number | null; decimals?: string | number | null } | null;
  gas?: string | null;
  fixed?: string | null;
  price?: string | null;
  app_fee?: string | null;
  gateway_fee?: string | null;
  platform_fee?: string | null;
  platform_relay_fee?: string | null;
  platform_integrator_fee?: string | null;
  platform_bucket?: RawFees['platform_bucket'];
  platform_rule_id?: string | null;
  platform_relay_bps?: number | null;
  platform_integrator_bps?: number | null;
  total?: string | null;
};

/**
 * What `/fleet/trades` actually returns. It is the fixture's `kind:"trade"`
 * shape minus the fields the service does not replay: no `kind`, no
 * `origin_type`/`destination_type`, no timestamps, no `amount_usd`, and the
 * fee currency carries only an `id`.
 */
export type ApiTrade = {
  request_id: string;
  status: RawTrade['status'];
  fail_reason: string | null;
  origin_chain_id: number;
  destination_chain_id: number;
  origin_type?: string;
  destination_type?: string;
  created_at?: string;
  updated_at?: string;
  user_in: ApiLeg;
  solver_recv: ApiLeg;
  solver_pay: ApiLeg;
  user_out: ApiLeg;
  relayer_fee: string | null;
  fees?: ApiFees | null;
  in_txs: RawTx[];
  out_txs: RawTx[];
  hedges: RawHedge[];
};

/* ---------------------------------------------------------------- exposure */

/** One currency bucket, as the engine (or the expected fold) sees it. */
export type CurrencyExposure = {
  net_fixed18: string;
  net: string;
  received_fixed18: string;
  paid_fixed18: string;
  holdings: number;
};

/** One (wallet, asset) holding of the engine, with its reconciliation verdict. */
export type ByChainRow = {
  chain_id: number;
  chain: string;
  wallet: string;
  asset: string;
  currency_id: string;
  symbol: string;
  decimals: number;
  opening: string;
  latest: string;
  delta: string;
  delta_fixed18: string;
  /** debug text: `Reconciled` / `Unverifiable("…")` / `Discrepancy…` */
  status: string;
  difference: string;
};

export type EngineCounts = {
  executions: number;
  movements: number;
  orders: number;
  discrepancies: number;
  unverifiable: number;
  coverage_gaps: number;
  holdings: number;
};

export type FleetExposure = {
  complete: boolean;
  stale_chains: number[];
  expires_at: string | null;
  reset: { at: string; through_blocks: Record<string, number> } | null;
  performed: number;
  total: number;
  /** Trade movements since the manual reset, per currency id */
  engine: Record<string, CurrencyExposure>;
  /** +received − paid over the performed trades */
  expected: Record<string, CurrencyExposure>;
  by_chain: ByChainRow[];
  /** chain id -> wei of native the solver burned on gas */
  solver_gas_wei: Record<string, string>;
  engine_summary: EngineCounts;
};

/* -------------------------------------------------------------------- step */

export type EngineFee = { payer: string; asset: string; amount: string } | null;

export type EngineExecution = {
  id: string;
  block?: number | null;
  block_hash?: string | null;
  timestamp?: string | null;
  status: string;
  fee: EngineFee;
  fee_included_in_movements?: boolean;
  finality?: { kind: string } | null;
  order_refs: string[];
  roles: string[];
  discovered_via?: string[];
  gaps?: { kind: string }[];
};

export type EngineMovement = {
  /** a string id in practice; kept loose because the engine may nest it */
  id: string | Record<string, unknown>;
  wallet: string;
  asset: string;
  /** signed decimal string at the asset's own scale */
  delta: string;
  kind: string;
  source?: string | null;
  counterparty?: string | null;
  block?: number | null;
  pre_baseline?: boolean;
};

/** One transaction the fleet planned, paired with what the engine made of it. */
export type PlannedExecution = {
  id: string;
  chain_id: number;
  planned_role: 'Deposit' | 'Fill' | 'Refund' | 'FailedAttempt' | string;
  /** base units of the leg's asset */
  amount: string;
  amount_source: 'Hedge' | 'Realized' | 'Quote' | string;
  /** `amount` scaled by the API; absent on services older than the scaling change */
  amount_decimal?: string | null;
  decimals?: number | null;
  symbol?: string | null;
  currency_id?: string | null;
  /** `<chainId>:native` | `<chainId>:0x<token>` */
  asset?: string | null;
  execution: EngineExecution | null;
  movements: EngineMovement[];
};

export type FleetStep = {
  index: number;
  request_id: string;
  executions: PlannedExecution[];
};

export type StepResponse = {
  performed: number;
  total: number;
  /** empty once everything in the replay list has been performed */
  steps: FleetStep[];
};

/* ----------------------------------------------------------- relay/summary */

export type RelaySummary = {
  assets?: number;
  claims?: number;
  coverage_gaps: number;
  cursors?: { name: string; value: string; updated_at: string }[];
  discrepancies: number;
  executions: number;
  /** the production route returns the rows themselves, not a count */
  holdings: unknown[] | number;
  internal_events?: number;
  movements: number;
  open_reservations?: number;
  orders: number;
  tracked_wallets?: number;
  unverifiable: number;
};

export function holdingsCount(s: RelaySummary): number {
  return Array.isArray(s.holdings) ? s.holdings.length : (s.holdings ?? 0);
}

/* ------------------------------------------------------------------ client */

export class FleetError extends Error {}

async function request<T>(
  base: string,
  path: string,
  opts: { method?: 'GET' | 'POST'; timeoutMs?: number; signal?: AbortSignal } = {},
): Promise<T> {
  const ctl = new AbortController();
  const timer = opts.timeoutMs ? setTimeout(() => ctl.abort(), opts.timeoutMs) : null;
  const onAbort = () => ctl.abort();
  opts.signal?.addEventListener('abort', onAbort);
  try {
    const res = await fetch(`${base}${path}`, { method: opts.method ?? 'GET', signal: ctl.signal });
    const text = await res.text();
    let body: unknown = null;
    if (text) {
      try {
        body = JSON.parse(text) as unknown;
      } catch {
        throw new FleetError(`${path}: ${res.status} ${res.statusText} — ${text.slice(0, 200)}`);
      }
    }
    // the service reports failures as `{ "error": "…" }`, sometimes with 200
    if (body && typeof body === 'object' && 'error' in body) {
      throw new FleetError(String((body as { error: unknown }).error));
    }
    if (!res.ok) throw new FleetError(`${path}: ${res.status} ${res.statusText}`);
    return body as T;
  } catch (e) {
    if (e instanceof FleetError) throw e;
    if (e instanceof DOMException && e.name === 'AbortError') {
      throw new FleetError(`${path}: no answer within ${opts.timeoutMs}ms`);
    }
    throw new FleetError(`${path}: ${e instanceof Error ? e.message : String(e)}`);
  } finally {
    opts.signal?.removeEventListener('abort', onAbort);
    if (timer) clearTimeout(timer);
  }
}

/** Short-timeout probe used on startup to decide live vs fixture mode. */
export function probeFleet(base = FLEET_BASE, timeoutMs = 2500): Promise<FleetStatus> {
  return request<FleetStatus>(base, '/fleet/status', { timeoutMs });
}

export function fetchFleetTrades(base = FLEET_BASE): Promise<ApiTrade[]> {
  return request<ApiTrade[]>(base, '/fleet/trades', { timeoutMs: 30_000 });
}

export function fetchFleetExposure(base = FLEET_BASE): Promise<FleetExposure> {
  return request<FleetExposure>(base, '/fleet/exposure', { timeoutMs: 30_000 });
}

export function resetExposureLedger(base = FLEET_BASE): Promise<NonNullable<FleetExposure['reset']>> {
  return request(base, '/relay/exposure/reset', { method: 'POST', timeoutMs: 30_000 });
}

export function fetchRelaySummary(base = FLEET_BASE): Promise<RelaySummary> {
  return request<RelaySummary>(base, '/relay/summary', { timeoutMs: 30_000 });
}

/** Performs the next `count` trades and waits for the engine to finalise them. */
export function stepFleet(count = 1, base = FLEET_BASE): Promise<StepResponse> {
  return request<StepResponse>(base, `/fleet/step?count=${count}`, { method: 'POST', timeoutMs: 180_000 });
}

/**
 * Tears the whole fleet down (engine, anvils, Postgres and ClickHouse) and
 * boots a fresh one on the same port. It answers `{ resetting: true }` at once
 * and only then closes the port, so the answer may well never arrive — treat a
 * transport error here as "probably started" and poll with `waitForFleet`.
 */
export function resetFleet(base = FLEET_BASE): Promise<{ resetting: boolean }> {
  return request<{ resetting: boolean }>(base, '/fleet/reset', { method: 'POST', timeoutMs: 15_000 });
}

/** Poll `/fleet/status` until the rebooted service answers again. */
export async function waitForFleet(
  base = FLEET_BASE,
  opts: { initialDelayMs?: number; intervalMs?: number; timeoutMs?: number } = {},
): Promise<FleetStatus> {
  const { initialDelayMs = 3000, intervalMs = 1000, timeoutMs = 240_000 } = opts;
  const nap = (ms: number) => new Promise<void>((r) => setTimeout(r, ms));
  // the dying process keeps answering for a moment after it accepts the reset,
  // so wait for it to close the port before believing any answer
  await nap(initialDelayMs);
  const deadline = Date.now() + timeoutMs;
  for (;;) {
    try {
      return await probeFleet(base, Math.min(900, intervalMs));
    } catch {
      // connection refused is the normal state while the containers restart
      if (Date.now() >= deadline) {
        throw new FleetError(`the fleet did not come back within ${Math.round(timeoutMs / 1000)}s`);
      }
      await nap(intervalMs);
    }
  }
}

/** Performs trades until `index` of them are done. Never goes backwards. */
export function stepFleetTo(index: number, base = FLEET_BASE): Promise<StepResponse> {
  return request<StepResponse>(base, `/fleet/step_to?index=${index}`, { method: 'POST', timeoutMs: 600_000 });
}

/* --------------------------------------------------------- normalisation */

const NATIVE = '0x0000000000000000000000000000000000000000';

function normalizeLeg(leg: ApiLeg): RawLeg {
  return {
    id: leg.id ?? null,
    symbol: leg.symbol ?? null,
    address: leg.address ?? null,
    decimals: leg.decimals,
    amount: leg.amount,
    amount_usd: leg.amount_usd ?? null,
  };
}

/**
 * `/fleet/trades` gives the fee currency as a bare `{ id }`. The rest of the
 * app needs its decimals to render the quoted breakdown, so resolve them from
 * whichever leg of the same trade carries that currency id.
 */
function normalizeFees(t: ApiTrade, legs: RawLeg[]): RawFees | null {
  if (!t.fees) return null;
  const cur = t.fees.currency ?? {};
  const id = cur.id ?? null;
  const match = id ? legs.find((l) => l.id === id) : undefined;
  const decimals = cur.decimals != null && Number.isFinite(Number(cur.decimals)) ? Number(cur.decimals) : (match?.decimals ?? 18);
  return {
    currency: {
      id,
      symbol: cur.symbol ?? match?.symbol ?? id,
      address: cur.address ?? match?.address ?? null,
      chain_id: cur.chain_id ?? null,
      decimals,
    },
    gas: t.fees.gas ?? null,
    fixed: t.fees.fixed ?? null,
    price: t.fees.price ?? null,
    app_fee: t.fees.app_fee ?? null,
    gateway_fee: t.fees.gateway_fee ?? null,
    platform_fee: t.fees.platform_fee ?? null,
    platform_relay_fee: t.fees.platform_relay_fee ?? null,
    platform_integrator_fee: t.fees.platform_integrator_fee ?? null,
    platform_bucket: t.fees.platform_bucket ?? null,
    platform_rule_id: t.fees.platform_rule_id ?? null,
    platform_relay_bps: t.fees.platform_relay_bps ?? null,
    platform_integrator_bps: t.fees.platform_integrator_bps ?? null,
    total: t.fees.total ?? null,
  };
}

function normalizeTrade(t: ApiTrade): RawTrade {
  const user_in = normalizeLeg(t.user_in);
  const solver_recv = normalizeLeg(t.solver_recv);
  const solver_pay = normalizeLeg(t.solver_pay);
  const user_out = normalizeLeg(t.user_out);
  return {
    kind: 'trade',
    request_id: t.request_id,
    status: t.status,
    fail_reason: t.fail_reason ?? null,
    origin_chain_id: t.origin_chain_id,
    destination_chain_id: t.destination_chain_id,
    origin_type: t.origin_type,
    destination_type: t.destination_type,
    created_at: t.created_at,
    updated_at: t.updated_at,
    user_in,
    solver_recv,
    solver_pay,
    user_out,
    relayer_fee: t.relayer_fee ?? null,
    fees: normalizeFees(t, [user_out, solver_pay, user_in, solver_recv]),
    in_txs: t.in_txs ?? [],
    out_txs: t.out_txs ?? [],
    hedges: t.hedges ?? [],
  };
}

/**
 * Turn `/fleet/status` + `/fleet/trades` into the same `Fixture` the JSONL
 * parser produces, so every existing panel keeps working on live data. The
 * client-side fold it carries is the *reference* in live mode — the engine's
 * own numbers come from `/fleet/exposure`.
 */
export function fleetFixture(status: FleetStatus, apiTrades: ApiTrade[]): Fixture {
  const trades = apiTrades.map(normalizeTrade);

  const chains: RawChain[] = status.chains.map((c) => ({
    kind: 'chain',
    id: c.id,
    name: c.venue,
    display_name: c.display_name,
    native_symbol: c.native_symbol,
    // every anvil the fleet boots uses an 18-decimal native, including the
    // chains whose native is a stablecoin (arc: USDC).
    native_decimals: 18,
    trades: 0,
  }));
  const perChain = new Map<number, number>();
  const by_status: Record<string, number> = {};
  const currencies: RawCurrency[] = [];
  const seenCurrency = new Set<string>();

  for (const t of trades) {
    by_status[t.status] = (by_status[t.status] ?? 0) + 1;
    perChain.set(t.origin_chain_id, (perChain.get(t.origin_chain_id) ?? 0) + 1);
    if (t.destination_chain_id !== t.origin_chain_id) {
      perChain.set(t.destination_chain_id, (perChain.get(t.destination_chain_id) ?? 0) + 1);
    }
    const sides: [RawLeg, number][] = [
      [t.user_in, t.origin_chain_id],
      [t.solver_recv, t.origin_chain_id],
      [t.solver_pay, t.destination_chain_id],
      [t.user_out, t.destination_chain_id],
    ];
    for (const [leg, chainId] of sides) {
      if (!leg.id) continue;
      const address = leg.address ?? NATIVE;
      const key = `${chainId}|${address}`;
      if (seenCurrency.has(key)) continue;
      seenCurrency.add(key);
      currencies.push({
        kind: 'currency',
        chain_id: chainId,
        address,
        symbol: leg.symbol ?? leg.id,
        name: leg.symbol ?? leg.id,
        decimals: leg.decimals,
        id: leg.id,
      });
    }
  }
  for (const c of chains) c.trades = perChain.get(c.id) ?? 0;

  const header: RawHeader = {
    kind: 'header',
    window_start: status.window_start,
    window_end: status.window_end,
    trades: trades.length,
    chains: chains.length,
    currencies: currencies.length,
    source: 'relay-fleet',
    by_status,
  };

  return buildFixture(header, chains, currencies, trades);
}
