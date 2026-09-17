import { useMemo, useState } from 'react';
import type { ByChainRow, FleetChain, FleetExposure } from '../fleet';
import { Amount } from '../amount';
import { AssetLabel } from '../assets';
import { shortAddress } from '../format';

type Props = {
  exposure: FleetExposure;
  /** solver wallet from `/fleet/status`; only its holdings are shown per chain */
  solver: string;
  chains: FleetChain[];
  /** currency ids the trade just performed touched, for highlighting */
  touched: Set<string>;
  onZero: () => void;
  busy: boolean;
};

function signClass(v: bigint): string {
  return v > 0n ? 'pos' : v < 0n ? 'neg' : 'zero';
}

type Row = {
  id: string;
  /** Sum of the solver's trade movements since the ledger reset */
  engine: bigint;
  /** +received − paid over the performed trades — what the fold expects */
  expected: bigint;
  diff: bigint;
  /** gas the solver burned in this currency, when it is a chain's native */
  gas: bigint;
  gasChains: string[];
  holdings: number;
};

export function EngineExposure({ exposure, solver, chains, touched, onZero, busy }: Props) {
  const [byChain, setByChain] = useState(false);

  /** chain id -> currency id of its native asset, read off the `by_chain` rows */
  const nativeCurrency = useMemo(() => {
    const m = new Map<number, string>();
    for (const r of exposure.by_chain) {
      if (r.asset === `${r.chain_id}:native`) m.set(r.chain_id, r.currency_id);
    }
    return m;
  }, [exposure]);

  const rows = useMemo<Row[]>(() => {
    const ids = new Set([...Object.keys(exposure.engine), ...Object.keys(exposure.expected)]);
    const out: Row[] = [];
    for (const id of ids) {
      const engine = BigInt(exposure.engine[id]?.net_fixed18 ?? '0');
      const expected = BigInt(exposure.expected[id]?.net_fixed18 ?? '0');
      let gas = 0n;
      const gasChains: string[] = [];
      for (const [chainId, wei] of Object.entries(exposure.solver_gas_wei)) {
        if (nativeCurrency.get(Number(chainId)) !== id) continue;
        gas += BigInt(wei);
        gasChains.push(chains.find((c) => c.id === Number(chainId))?.display_name ?? chainId);
      }
      out.push({
        id,
        engine,
        expected,
        diff: engine - expected,
        gas,
        gasChains,
        holdings: exposure.engine[id]?.holdings ?? 0,
      });
    }
    out.sort((a, b) => a.id.localeCompare(b.id));
    return out;
  }, [exposure, nativeCurrency, chains]);

  const perChain = useMemo(() => {
    const m = new Map<string, ByChainRow[]>();
    if (!byChain) return m;
    const want = solver.toLowerCase();
    for (const r of exposure.by_chain) {
      if (r.wallet.toLowerCase() !== want) continue;
      const list = m.get(r.currency_id) ?? [];
      list.push(r);
      m.set(r.currency_id, list);
    }
    for (const list of m.values()) list.sort((a, b) => a.chain.localeCompare(b.chain));
    return m;
  }, [exposure, byChain, solver]);

  const max = rows.reduce((m, r) => {
    const abs = r.engine < 0n ? -r.engine : r.engine;
    return abs > m ? abs : m;
  }, 1n);

  return (
    <div className="panel sticky">
      <h2>
        Exposure — engine
        <span className="sub">
          <label style={{ cursor: 'pointer' }}>
            <input type="checkbox" checked={byChain} onChange={(e) => setByChain(e.target.checked)} /> per chain
          </label>
        </span>
      </h2>
      <button disabled={busy || !exposure.complete} onClick={onZero}>Zero exposure ledger</button>
      {exposure.reset && <div className="note">Counting trades after reset at {new Date(exposure.reset.at).toLocaleString()}.</div>}
      {!exposure.complete && <div className="note warn">Partial totals — stale or missing chains excluded: {exposure.stale_chains.join(', ')}. Ledger preserved.</div>}
      <div className="kv" style={{ marginBottom: 8 }}>
        <span className="k">performed</span>
        <span className="v num">
          {exposure.performed} / {exposure.total}
        </span>
      </div>

      {rows.length === 0 && <div className="faint">the engine holds nothing yet — press Next.</div>}

      {rows.map((r) => {
        const matches = r.diff === 0n;

        const width = Number(((r.engine < 0n ? -r.engine : r.engine) * 100n) / max);
        return (
          <div className="exposure-row" key={r.id}>
            <div className="exposure-head">
              <span className="tok" style={touched.has(r.id) ? { color: 'var(--accent)' } : undefined}>
                {r.id}
              </span>
              <span className="sym">{r.holdings} holdings</span>
              <Amount className={`amt num ${signClass(r.engine)}`} value={r.engine} signed />
            </div>
            <div className="kv" style={{ fontSize: 11 }}>
              <span className="k faint">expected (+recv −pay)</span>
              <Amount className={`v num ${matches ? 'dim' : 'warn'}`} value={r.expected} signed />
            </div>
            <div className="kv" style={{ fontSize: 11 }}>
              <span className="k faint">engine − expected</span>
              {matches ? (
                <span className="v num pos">✓ equal</span>
              ) : (
                <Amount className={`v num neg`} value={r.diff} signed />
              )}
            </div>
            {r.gas !== 0n && (
              <div className="kv" style={{ fontSize: 11 }}>
                <span className="k faint">
                  gas paid · {r.gasChains.join(', ')}
                </span>
                <Amount className="v num dim" value={r.gas} signed />
              </div>
            )}
            {!matches && (
              <div className="note neg" style={{ fontSize: 11, marginTop: 2 }}>
                the engine and the trade fold disagree.
              </div>
            )}
            <div className="bar">
              <i className={signClass(r.engine)} style={{ width: `${Math.min(100, width)}%` }} />
            </div>
            {byChain && (
              <div className="chain-rows">
                {(perChain.get(r.id) ?? []).map((c) => (
                  <div key={c.asset}>
                    <div className="chain-row">
                      <AssetLabel asset={c.asset} fallbackSymbol={c.symbol} />
                      <Amount className={`amt num ${c.delta.startsWith('-') ? 'neg' : 'pos'}`} value={c.delta} />
                    </div>
                    <div className="chain-row faint" style={{ fontSize: 10.5 }}>
                      <span className="num">
                        <Amount value={c.opening} /> → <Amount value={c.latest} />
                      </span>
                    </div>
                    <div className="chain-row" style={{ fontSize: 10.5 }}>
                      <span className={(c.status ?? '').startsWith('Reconciled') ? 'pos' : (c.status ?? '').startsWith('Discrepancy') ? 'neg' : 'warn'}>
                        {c.status}
                      </span>
                    </div>
                  </div>
                ))}
                {(perChain.get(r.id) ?? []).length === 0 && <div className="faint">— no solver holding —</div>}
              </div>
            )}
          </div>
        );
      })}

      <div className="note">
        Primary numbers sum trade inflows minus outflows since the last ledger reset
        for <span className="num">{shortAddress(solver)}</span>, per currency id. Gas and treasury transfers are excluded. `expected` is the
        service's +received −paid fold over the performed trades.
      </div>
    </div>
  );
}
