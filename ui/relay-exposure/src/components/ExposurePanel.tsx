import { useMemo, useState } from 'react';
import type { Fixture, MapBig, Totals } from '../data';
import { Amount } from '../amount';
import { formatUsd } from '../format';

type Props = {
  fixture: Fixture;
  totals: Totals;
  /** currency ids touched by the trade just played, for highlighting */
  touched: Set<string>;
};

/** Display-only: 18-dec exposure -> approximate USD using captured prices. */
function usdOf(wad: bigint, price: number | undefined): number | null {
  if (price == null) return null;
  return (Number(wad) / 1e18) * price;
}

function signClass(v: bigint): string {
  return v > 0n ? 'pos' : v < 0n ? 'neg' : 'zero';
}

function chainLabel(fixture: Props["fixture"], chainId: number): string {
  return fixture.chains.get(chainId)?.display_name ?? `chain `;
}

export function ExposurePanel({ fixture, totals, touched }: Props) {
  const [byChain, setByChain] = useState(false);

  const rows = useMemo(() => {
    const out = [...totals.exposure.entries()]
      .filter(([, v]) => v !== 0n)
      .map(([id, wad]) => {
        const price = fixture.pricesUsd.get(id);
        const usd = usdOf(wad, price);
        return { id, wad, usd, symbol: fixture.symbols.get(id) ?? id, rank: usd == null ? Number(wad) / 1e18 : usd };
      });
    out.sort((a, b) => a.id.localeCompare(b.id));
    return out;
  }, [totals, fixture]);

  const max = rows.reduce((m, r) => Math.max(m, Math.abs(r.rank)), 0) || 1;

  const perChain = useMemo(() => {
    const m = new Map<string, { chainId: number; wad: bigint }[]>();
    if (!byChain) return m;
    for (const [key, wad] of totals.exposureByChain as MapBig) {
      if (wad === 0n) continue;
      const sep = key.indexOf('|');
      const chainId = Number(key.slice(0, sep));
      const id = key.slice(sep + 1);
      const list = m.get(id) ?? [];
      list.push({ chainId, wad });
      m.set(id, list);
    }
    for (const list of m.values())
      list.sort((a, b) => chainLabel(fixture, a.chainId).localeCompare(chainLabel(fixture, b.chainId)));
    return m;
  }, [totals, byChain, fixture]);

  const netUsd = rows.reduce((s, r) => s + (r.usd ?? 0), 0);

  return (
    <div className="panel sticky">
      <h2>
        Exposure by token
        <span className="sub">
          <label style={{ cursor: 'pointer' }}>
            <input type="checkbox" checked={byChain} onChange={(e) => setByChain(e.target.checked)} /> per chain
          </label>
        </span>
      </h2>
      <div className="kv" style={{ marginBottom: 8 }}>
        <span className="k">net (approx USD)</span>
        <span className={`v num ${netUsd >= 0 ? 'pos' : 'neg'}`}>{formatUsd(netUsd)}</span>
      </div>
      {rows.length === 0 && <div className="faint">nothing played yet — press Play.</div>}
      {rows.map((r) => (
        <div className="exposure-row" key={r.id}>
          <div className="exposure-head">
            <span className="tok" style={touched.has(r.id) ? { color: 'var(--accent)' } : undefined}>
              {r.id}
            </span>
            <span className="sym">{r.symbol}</span>
            <Amount className={`amt num ${signClass(r.wad)}`} value={r.wad} signed />
          </div>
          <div className="exposure-usd num">{r.usd == null ? '—' : formatUsd(r.usd)}</div>
          <div className="bar">
            <i
              className={signClass(r.wad)}
              style={{ width: `${Math.min(100, (Math.abs(r.rank) / max) * 100)}%` }}
            />
          </div>
          {byChain && (
            <div className="chain-rows">
              {(perChain.get(r.id) ?? []).map((c) => (
                <div className="chain-row" key={c.chainId}>
                  <span>{fixture.chains.get(c.chainId)?.display_name ?? `chain ${c.chainId}`}</span>
                  <Amount className={`amt num ${signClass(c.wad)}`} value={c.wad} signed />
                </div>
              ))}
            </div>
          )}
        </div>
      ))}
      <div className="note">
        Amounts are exact BigInt sums normalized to 18 decimals. USD is only the captured{' '}
        <code>amount_usd</code> price applied for scale.
      </div>
    </div>
  );
}
