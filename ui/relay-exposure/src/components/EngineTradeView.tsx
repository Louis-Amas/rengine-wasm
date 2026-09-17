import { useMemo } from 'react';
import { Amount } from '../amount';
import { AssetLabel } from '../assets';
import type { EngineMovement, FleetChain, FleetStep, PlannedExecution } from '../fleet';
import { formatUnits, shortAddress, shortId } from '../format';

type Props = {
  /** what the last `/fleet/step` said about this request, if we performed it */
  step: FleetStep | null;
  requestId: string;
  chains: FleetChain[];
};

/** `FailedAttempt` -> `failed_attempt`, to compare with the engine's roles. */
function roleKey(planned: string): string {
  return planned.replace(/([a-z0-9])([A-Z])/g, '$1_$2').toLowerCase();
}

/** `FailedAttempt` -> `Failed attempt`, for the title line. */
function roleLabel(planned: string): string {
  const spaced = planned.replace(/([a-z0-9])([A-Z])/g, '$1 $2');
  return spaced.charAt(0).toUpperCase() + spaced.slice(1).toLowerCase();
}

function chainLabel(chains: FleetChain[], chainId: number): string {
  const name = chains.find((c) => c.id === chainId)?.display_name ?? `chain ${chainId}`;
  return name.charAt(0).toUpperCase() + name.slice(1);
}

function movementId(id: EngineMovement['id']): string {
  return typeof id === 'string' ? id : JSON.stringify(id);
}

function mismatched(x: PlannedExecution, requestId: string): boolean {
  const e = x.execution;
  return (
    !e ||
    e.status !== 'success' ||
    !e.roles.includes(roleKey(x.planned_role)) ||
    !e.order_refs.includes(requestId) ||
    e.finality?.kind !== 'final'
  );
}

function Exec({
  x,
  requestId,
  chains,
  symbols,
}: {
  x: PlannedExecution;
  requestId: string;
  chains: FleetChain[];
  symbols: Map<string, string>;
}) {
  const e = x.execution;
  const want = roleKey(x.planned_role);
  const roles = e?.roles ?? [];
  const roleOk = roles.includes(want);
  const refOk = !!e && e.order_refs.includes(requestId);
  const statusOk = e?.status === 'success';
  const finality = e?.finality?.kind ?? null;
  const gaps = e?.gaps ?? [];

  return (
    <div className="exec-card">
      <div className="exec-title">
        <span>
          {roleLabel(x.planned_role)} on {chainLabel(chains, x.chain_id)}{' '}
          <span className="faint">({x.chain_id})</span>
        </span>
        <span className="faint num" title={x.id}>
          {shortId(x.id.slice(x.id.indexOf('|') + 1), 10, 8)}
        </span>
      </div>

      <div className="exec-chips">
        <span className={`chip ${roleOk ? 'ok' : 'bad'}`}>
          role {x.planned_role} {roleOk ? '=' : '≠'} [{roles.join(', ') || 'none'}]
        </span>
        <span className={`chip ${statusOk ? 'ok' : 'bad'}`}>{e ? e.status : 'no execution in engine'}</span>
        <span className={`chip ${finality === 'final' ? 'ok' : 'bad'}`}>finality {finality ?? '—'}</span>
        <span className={`chip ${refOk ? 'ok' : 'bad'}`}>order_refs {refOk ? '✓' : '✗'}</span>
      </div>

      {!e && <div className="neg" style={{ marginBottom: 8 }}>the engine has no execution for this transaction.</div>}

      <div className="kv exec-amount">
        <span className="k" title={`${x.amount} base units`}>
          planned amount
        </span>
        <span className="v">
          {x.amount_decimal ? (
            <Amount className="num amount-big" value={x.amount_decimal} decimals={x.decimals ?? undefined} />
          ) : (
            // older services report base units only, with no scale to apply
            <span className="num amount-big" title={`${x.amount} base units`}>
              {formatUnits(BigInt(x.amount), 0)}
            </span>
          )}{' '}
          {x.asset ? (
            <AssetLabel asset={x.asset} fallbackSymbol={x.symbol} />
          ) : (
            x.symbol && <span className="asset-sym">{x.symbol}</span>
          )}{' '}
          <span className="faint">· {x.amount_source}</span>
        </span>
      </div>

      {e && (
        <>
          <div className="kv">
            <span className="k">block</span>
            <span className="v num">
              {e.block ?? '—'}
              {e.timestamp ? <span className="faint"> · {e.timestamp}</span> : null}
            </span>
          </div>
          <div className="kv">
            <span className="k">fee recorded</span>
            <span className="v num">
              {e.fee ? (
                <>
                  <Amount value={e.fee.amount} />{' '}
                  <AssetLabel asset={e.fee.asset} fallbackSymbol={symbols.get(e.fee.asset)} />{' '}
                  <span className="faint">· payer {shortAddress(e.fee.payer)}</span>
                </>
              ) : (
                <span className="neg">none</span>
              )}
            </span>
          </div>
          <div className="kv">
            <span className="k">coverage gaps</span>
            <span className={`v ${gaps.length > 0 ? 'warn' : 'faint'}`}>
              {gaps.length > 0 ? gaps.map((g) => g.kind).join(', ') : 'none'}
            </span>
          </div>
        </>
      )}

      <h3 style={{ marginTop: 12 }}>movements</h3>
      {x.movements.length > 0 ? (
        <div className="scroll-x">
          <table className="mv-table">
            <thead>
              <tr>
                <th>wallet</th>
                <th>asset</th>
                <th className="r">delta</th>
                <th>kind</th>
              </tr>
            </thead>
            <tbody>
              {x.movements.map((m) => (
                <tr key={movementId(m.id)}>
                  <td className="num" title={m.wallet}>
                    {shortAddress(m.wallet)}
                  </td>
                  <td>
                    <AssetLabel asset={m.asset} fallbackSymbol={symbols.get(m.asset)} />
                  </td>
                  <td className="r">
                    <Amount
                      className={`num amount-big ${m.delta.startsWith('-') ? 'neg' : 'pos'}`}
                      value={m.delta}
                      signed
                    />
                  </td>
                  <td className="faint" title={movementId(m.id)}>
                    {m.kind}
                    {m.pre_baseline ? ' · pre-baseline' : ''}
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      ) : (
        <div className="neg">no movements — the engine saw no balance change for this transaction.</div>
      )}
    </div>
  );
}

export function EngineTradeView({ step, requestId, chains }: Props) {
  /** asset key -> symbol, from the chains' natives and whatever the step names */
  const symbols = useMemo(() => {
    const m = new Map<string, string>();
    for (const c of chains) m.set(`${c.id}:native`, c.native_symbol);
    for (const x of step?.executions ?? []) {
      if (x.asset && x.symbol) m.set(x.asset, x.symbol);
    }
    return m;
  }, [chains, step]);

  if (!step) {
    return (
      <div className="panel">
        <h2>Engine view of this trade</h2>
        <div className="faint">
          this trade was already performed before the page loaded — step through a new one to see what
          the engine observed.
        </div>
      </div>
    );
  }

  const bad = step.executions.filter((x) => mismatched(x, requestId)).length;

  return (
    <div className="panel">
      <h2>
        Engine view of this trade
        <span className="sub">
          replay index {step.index} · {step.executions.length} execution
          {step.executions.length === 1 ? '' : 's'} ·{' '}
          {bad === 0 ? <span className="pos">all match</span> : <span className="neg">{bad} mismatching</span>}
        </span>
      </h2>
      <div className="exec-grid">
        {step.executions.map((x) => (
          <Exec key={x.id} x={x} requestId={requestId} chains={chains} symbols={symbols} />
        ))}
      </div>
      {step.executions.length === 0 && <div className="neg">the fleet planned no execution for this trade.</div>}
    </div>
  );
}
