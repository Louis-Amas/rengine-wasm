import { useMemo } from 'react';
import type { Totals } from '../data';

type Props = {
  /** full-fixture counts per `recv→pay` pair */
  all: Map<string, number>;
  totals: Totals;
};

export function PairsTable({ all, totals }: Props) {
  const rows = useMemo(() => {
    const out = [...all.entries()].map(([pair, total]) => {
      const [recv, pay] = pair.split('→');
      return { pair, recv, pay, total, played: totals.pairs.get(pair) ?? 0 };
    });
    out.sort((a, b) => b.played - a.played || b.total - a.total);
    return out;
  }, [all, totals]);

  return (
    <div className="panel">
      <h2>
        Pairs
        <span className="sub">solver_recv → solver_pay · {rows.length} distinct</span>
      </h2>
      <div className="scroll">
        <table>
          <thead>
            <tr>
              <th>receives</th>
              <th>pays</th>
              <th className="r">played</th>
              <th className="r">in fixture</th>
            </tr>
          </thead>
          <tbody>
            {rows.map((r) => (
              <tr key={r.pair} style={r.played === 0 ? { opacity: 0.45 } : undefined}>
                <td>{r.recv}</td>
                <td>{r.pay}</td>
                <td className="r num">{r.played}</td>
                <td className="r num dim">{r.total}</td>
              </tr>
            ))}
          </tbody>
        </table>
      </div>
    </div>
  );
}
