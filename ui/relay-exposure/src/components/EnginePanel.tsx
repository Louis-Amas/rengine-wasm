import { holdingsCount, type RelaySummary } from '../fleet';

type Props = {
  /** `/relay/summary`, refetched after every step */
  summary: RelaySummary | null;
  error: string | null;
  base: string;
};

const ROUTES = [
  '/relay/summary',
  '/relay/holdings?chain_id=&wallet=',
  '/relay/executions?chain_id=&wallet=&limit=',
  '/relay/orders/{request_id}',
  '/relay/reconciliation?status=',
];

function Count({ label, value, bad }: { label: string; value: number; bad?: boolean }) {
  return (
    <div className="kv">
      <span className="k">{label}</span>
      <span className={`v num ${bad && value > 0 ? 'neg' : ''}`}>{value}</span>
    </div>
  );
}

export function EnginePanel({ summary, error, base }: Props) {
  return (
    <details className="panel" open={false}>
      <summary className="engine-summary">
        Engine <span className="sub faint">/relay/summary · production routes on {base}</span>
        {summary && (
          <span className="sub num">
            {summary.executions} exec · {summary.movements} mv · {summary.orders} orders ·{' '}
            <span className={summary.discrepancies > 0 ? 'neg' : 'pos'}>{summary.discrepancies} discrepancies</span>
          </span>
        )}
      </summary>
      {error && <div className="neg" style={{ marginTop: 8 }}>{error}</div>}
      {summary ? (
        <div className="grid3" style={{ marginTop: 10 }}>
          <div className="box">
            <h3>what the engine tracked</h3>
            <Count label="executions" value={summary.executions} />
            <Count label="movements" value={summary.movements} />
            <Count label="orders" value={summary.orders} />
            <Count label="holdings" value={holdingsCount(summary)} />
          </div>
          <div className="box">
            <h3>reconciliation</h3>
            <Count label="discrepancies" value={summary.discrepancies} bad />
            <Count label="unverifiable" value={summary.unverifiable} />
            <Count label="coverage gaps" value={summary.coverage_gaps} />
            {summary.tracked_wallets != null && <Count label="tracked wallets" value={summary.tracked_wallets} />}
          </div>
          <div className="box">
            <h3>cursors</h3>
            <div className="scroll" style={{ maxHeight: 140 }}>
              {(summary.cursors ?? []).map((c) => (
                <div className="kv" key={c.name} style={{ fontSize: 11 }}>
                  <span className="k num">{c.name}</span>
                  <span className="v num faint" title={c.updated_at}>
                    {c.value.length > 22 ? `${c.value.slice(0, 22)}…` : c.value}
                  </span>
                </div>
              ))}
              {(summary.cursors ?? []).length === 0 && <div className="faint">—</div>}
            </div>
          </div>
        </div>
      ) : (
        !error && <div className="faint" style={{ marginTop: 8 }}>not fetched yet.</div>
      )}
      <div className="note">
        Raw engine routes:{' '}
        {ROUTES.map((r) => (
          <code key={r} style={{ marginRight: 8 }}>
            {r}
          </code>
        ))}
      </div>
    </details>
  );
}
