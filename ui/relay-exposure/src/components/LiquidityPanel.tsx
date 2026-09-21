import { useEffect, useState } from 'react';
import { Amount } from '../amount';
import { fetchLiquidityExposure, type LiquidityExposure, type LiquidityPosition } from '../fleet';

export function LiquidityPanel({ base }: { base: string }) {
  const [view, setView] = useState<LiquidityExposure | null>(null);
  const [error, setError] = useState<string | null>(null);
  useEffect(() => {
    let cancelled = false;
    let timer: ReturnType<typeof setTimeout>;
    const refresh = async () => {
      try {
        const next = await fetchLiquidityExposure(base);
        if (!cancelled) { setView(next); setError(null); }
      } catch {
        if (!cancelled) setError('Accounting feed unavailable. Showing last known positions; targets and deviations are unavailable.');
      } finally {
        if (!cancelled) timer = setTimeout(() => void refresh(), 1000);
      }
    };
    void refresh();
    return () => { cancelled = true; clearTimeout(timer); };
  }, [base]);

  const money = (value: string | null) => value === null ? <span className="faint">unknown</span> : <Amount value={BigInt(value)} signed />;
  const rows = (positions: LiquidityPosition[]) => positions.map((p) => (
    <div className="exposure-row" key={`${p.asset}:${p.chain_id ?? 'global'}`}>
      <div className="exposure-head"><span className="tok">{p.asset}</span><span className="sym">{p.chain_id === null ? 'global' : `chain ${p.chain_id}`}</span>{money(p.amount)}</div>
      <div className="kv"><span className="k">target</span><span className="v num">{money(error ? null : p.target_amount)}</span></div>
      <div className="kv"><span className="k">position − target</span><span className="v num">{money(error ? null : p.deviation)}</span></div>
      {!error && p.target_source && <div className="faint">{p.target_source}</div>}
    </div>
  ));
  return <div className="panel">
    <h2>Expected inventory <span className="sub">{!error && view?.complete ? 'current' : 'incomplete'}</span></h2>
    <div className="note">Recorded operations include pending trades. Zeroing observed trade exposure does not change this book.</div>
    {error && <div className="note warn">{error}</div>}
    {!view && !error && <div className="faint">Loading accounting…</div>}
    {view && <>
      {view.caveats.map((text) => <div className="note warn" key={text}>{text}</div>)}
      <div className="kv"><span className="k">operations / unreconciled</span><span className="v num">{view.operations} / {view.unreconciled_operations}</span></div>
      {rows(view.positions)}
      {view.risk_groups.map((g) => <div className="kv" key={g.risk_group}><span className="k">{g.risk_group} risk-group deviation</span><span className="v num">{money(error ? null : g.deviation)}</span></div>)}
      {view.chain_positions.length > 0 && <details><summary>Per-chain positions and inventory targets</summary>{rows(view.chain_positions)}</details>}
    </>}
  </div>;
}
