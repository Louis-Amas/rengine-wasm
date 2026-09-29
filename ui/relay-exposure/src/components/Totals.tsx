import { useMemo } from 'react';
import type { Fixture, Totals as T } from '../data';
import { Amount } from '../amount';
import { formatUsd } from '../format';

export function TotalsPanel({
  fixture,
  totals,
  played,
  note,
}: {
  fixture: Fixture;
  totals: T;
  played: number;
  /** shown next to the heading, e.g. to mark the fold as a reference in live mode */
  note?: string;
}) {
  const fees = useMemo(
    () =>
      [...totals.relayerFees.entries()]
        .filter(([, v]) => v !== 0n)
        .map(([id, wad]) => {
          const price = fixture.pricesUsd.get(id);
          return { id, wad, usd: price == null ? null : (Number(wad) / 1e18) * price };
        })
        .sort((a, b) => (b.usd ?? 0) - (a.usd ?? 0)),
    [totals, fixture],
  );

  const gas = useMemo(() => {
    const perSymbol = new Map<string, { wad: bigint; decimals: number; chains: string[] }>();
    for (const [chainId, amount] of totals.gasOut) {
      const c = fixture.chains.get(chainId);
      const sym = c?.native_symbol ?? `chain ${chainId}`;
      const cur = perSymbol.get(sym) ?? { wad: 0n, decimals: c?.native_decimals ?? 18, chains: [] };
      cur.wad += amount;
      cur.chains.push(c?.display_name ?? String(chainId));
      perSymbol.set(sym, cur);
    }
    return [...perSymbol.entries()].sort((a, b) => b[1].chains.length - a[1].chains.length);
  }, [totals, fixture]);

  const unknown = useMemo(
    () => [...totals.relayerFeesUnknown.entries()].filter(([, v]) => v !== 0n).map(([id, wad]) => ({ id, wad })),
    [totals],
  );

  const feeUsd = fees.reduce((s, f) => s + (f.usd ?? 0), 0);

  return (
    <div className="panel">
      <h2>
        Running totals
        <span className="sub">after {played} trades{note ? ` · ${note}` : ''}</span>
      </h2>
      <div className="grid3">
        <div className="box">
          <h3>relayer fees collected (by resolved fee currency)</h3>
          <div className="scroll">
            <table>
              <thead>
                <tr>
                  <th>token</th>
                  <th className="r">amount (18 dec)</th>
                  <th className="r">≈ USD</th>
                </tr>
              </thead>
              <tbody>
                {fees.map((f) => (
                  <tr key={f.id}>
                    <td>{f.id}</td>
                    <td className="r num pos">
                      <Amount value={f.wad} />
                    </td>
                    <td className="r num dim">{formatUsd(f.usd)}</td>
                  </tr>
                ))}
                {fees.length === 0 && (
                  <tr>
                    <td colSpan={3} className="faint">
                      —
                    </td>
                  </tr>
                )}
              </tbody>
            </table>
          </div>
          <div className="kv" style={{ marginTop: 6 }}>
            <span className="k">total ≈</span>
            <span className="v num pos">{formatUsd(feeUsd)}</span>
          </div>
          {unknown.length > 0 && (
            <div className="note">
              denomination unresolved:{' '}
              {unknown.map((u) => (
                <span key={u.id} className="warn num" style={{ marginRight: 8 }}>
                  {u.id} <Amount value={u.wad} />
                </span>
              ))}
            </div>
          )}
        </div>

        <div className="box">
          <h3>gas paid on fills (native)</h3>
          <div className="scroll">
            <table>
              <thead>
                <tr>
                  <th>native</th>
                  <th className="r">spent</th>
                  <th className="r">fills</th>
                </tr>
              </thead>
              <tbody>
                {gas.map(([sym, g]) => (
                  <tr key={sym}>
                    <td>{sym}</td>
                    <td className="r num neg">
                      <Amount value={-g.wad} decimals={g.decimals} signed />
                    </td>
                    <td className="r num dim">{g.chains.length}</td>
                  </tr>
                ))}
                {gas.length === 0 && (
                  <tr>
                    <td colSpan={3} className="faint">
                      —
                    </td>
                  </tr>
                )}
              </tbody>
            </table>
          </div>
        </div>

        <div className="box">
          <h3>flow so far</h3>
          <div className="kv">
            <span className="k">received (USD)</span>
            <span className="v num pos">{formatUsd(totals.usdRecv)}</span>
          </div>
          <div className="kv">
            <span className="k">paid (USD)</span>
            <span className="v num neg">{formatUsd(-totals.usdPay)}</span>
          </div>
          <div className="kv">
            <span className="k">gross margin (USD)</span>
            <span className={`v num ${totals.usdRecv - totals.usdPay >= 0 ? 'pos' : 'neg'}`}>
              {formatUsd(totals.usdRecv - totals.usdPay)}
            </span>
          </div>
          <div className="kv">
            <span className="k">success / fallback</span>
            <span className="v num">
              {totals.statuses.success} / <span className="warn">{totals.statuses.fallback}</span>
            </span>
          </div>
          <div className="kv">
            <span className="k">hedge ok / mismatch / none</span>
            <span className="v num">
              <span className="pos">{totals.hedge.matched}</span> /{' '}
              <span className="neg">{totals.hedge.mismatched}</span> /{' '}
              <span className="faint">{totals.hedge.none}</span>
            </span>
          </div>
        </div>
      </div>
    </div>
  );
}
