import type { Fixture, MapBig, PreparedTrade } from '../data';
import type { RawFees, RawLeg } from '../types';
import { Amount } from '../amount';
import { formatUsd, formatTime, shortAddress, shortId } from '../format';

type Props = { fixture: Fixture; trade: PreparedTrade | null };

function Leg({ leg, label, sign }: { leg: RawLeg; label: string; sign?: '+' | '-' }) {
  const amount = BigInt(leg.amount);
  const signed = sign === '-' ? -amount : amount;
  return (
    <div className="box">
      <h3>{label}</h3>
      <div className="kv">
        <span className="k">{leg.symbol ?? '?'}</span>
        <Amount
          className={`v num ${sign === '-' ? 'neg' : sign === '+' ? 'pos' : ''}`}
          value={signed}
          decimals={leg.decimals}
          signed={!!sign}
        />
      </div>
      <div className="kv">
        <span className="k faint">{leg.id ?? 'unknown id'}</span>
        <span className="v faint num">{formatUsd(leg.amount_usd == null ? null : Number(leg.amount_usd))}</span>
      </div>
      <div className="kv">
        <span className="k faint">{shortAddress(leg.address)}</span>
        <span className="v faint num">{leg.decimals} dec</span>
      </div>
    </div>
  );
}

function DeltaList({ m, fixture }: { m: MapBig; fixture: Fixture }) {
  const entries = [...m.entries()].filter(([, v]) => v !== 0n);
  if (entries.length === 0) return <div className="faint">— none —</div>;
  return (
    <>
      {entries.map(([id, v]) => {
        const symbol = fixture.symbols.get(id) ?? '';
        return (
          <div className="delta-row" key={id}>
            <span>
              <span className="tok" title={id}>
                {id}
              </span>
              {symbol && (
                <span className="sym" title={symbol}>
                  {symbol}
                </span>
              )}
            </span>
            <Amount className={`amt num ${v > 0n ? 'pos' : 'neg'}`} value={v} signed />
          </div>
        );
      })}
    </>
  );
}

/**
 * The components Relay's `total` is built from (fees-v2): `gateway_fee` is the
 * platform fee's Relay share, and the integrator share is charged on top —
 * `platform_fee` itself is the sum of those two, so adding it here would count
 * the relay share twice.
 */
const FEE_COMPONENTS = [
  ['gas', 'gas'],
  ['fixed', 'fixed'],
  ['price', 'price'],
  ['app_fee', 'app fee'],
  ['gateway_fee', 'gateway fee (Relay platform share)'],
  ['platform_integrator_fee', 'integrator platform share'],
] as const;

/** Σ of the components present, in the fee currency's base units. */
function sumFeeComponents(fees: RawFees): bigint {
  let sum = 0n;
  for (const [k] of FEE_COMPONENTS) {
    const raw = fees[k];
    if (raw != null) sum += BigInt(raw);
  }
  return sum;
}

/** The platform-fee sub-block: amount, bucket, bps split and the rule applied. */
function PlatformFee({ fees, decimals }: { fees: RawFees; decimals: number }) {
  const bucket = fees.platform_bucket ?? null;
  const rule = fees.platform_rule_id ?? null;
  // "bridge" is Relay's free bucket; a row with no platform block at all is
  // simply exempt (older quote, or a route the platform fee never touched)
  const notApplied = bucket === 'bridge' || (bucket == null && fees.platform_fee == null);
  const relayShare = fees.platform_relay_fee ?? null;
  // the two are the same number on every trade; shout if that ever stops holding
  const relayMatchesGateway =
    relayShare == null || fees.gateway_fee == null || BigInt(relayShare) === BigInt(fees.gateway_fee);

  return (
    <div className="fee-platform">
      <h4>platform fee</h4>
      {notApplied ? (
        <div className="faint">
          — (not applied: {bucket === 'bridge' ? 'bridge' : 'exempt'})
          {rule && (
            <>
              {' · rule '}
              <span className="num" title={rule}>
                {shortId(rule, 8, 4)}
              </span>
            </>
          )}
        </div>
      ) : (
        <>
          <div className="kv">
            <span className="k">relay + integrator</span>
            {fees.platform_fee == null ? (
              <span className="v num faint">—</span>
            ) : (
              <Amount className="v num" value={BigInt(fees.platform_fee)} decimals={decimals} />
            )}
          </div>
          <div className="kv">
            <span className="k">bucket</span>
            <span className="v">{bucket ?? <span className="faint">—</span>}</span>
          </div>
          <div className="kv">
            <span className="k">relay / integrator</span>
            <span className="v num">
              {fees.platform_relay_bps ?? '—'} / {fees.platform_integrator_bps ?? '—'} bps
            </span>
          </div>
          <div className="kv">
            <span className="k">rule</span>
            {rule ? (
              <span className="v num" title={rule}>
                {shortId(rule, 8, 4)}
              </span>
            ) : (
              <span className="v faint">—</span>
            )}
          </div>
          {!relayMatchesGateway && (
            <div className="kv">
              <span className="k neg">relay share ≠ gateway fee</span>
              <Amount className="v num neg" value={BigInt(relayShare!)} decimals={decimals} />
            </div>
          )}
        </>
      )}
    </div>
  );
}

export function TradeCard({ fixture, trade }: Props) {
  if (!trade) {
    return (
      <div className="panel">
        <h2>Current trade</h2>
        <div className="faint">No trade played yet. Press Next or Play.</div>
      </div>
    );
  }
  const t = trade.raw;
  const origin = fixture.chains.get(t.origin_chain_id);
  const dest = fixture.chains.get(t.destination_chain_id);
  const fees = t.fees;
  const feeDecimals = fees ? Number(fees.currency.decimals) : 18;
  const feeSum = fees ? sumFeeComponents(fees) : 0n;
  const feeTotal = fees?.total == null ? null : BigInt(fees.total);

  const hedgeStatus = !trade.hedge.hasHedges
    ? { cls: 'chip', text: 'no hedge rows' }
    : trade.hedge.matchesQuote
      ? { cls: 'chip ok', text: 'hedge = quote' }
      : trade.hedge.matchesRealized
        ? { cls: 'chip ok', text: 'hedge = realized' }
        : trade.hedge.matchesQuoteNetOfInternal
          ? { cls: 'chip ok', text: 'hedge = quote (+ fee legs)' }
          : { cls: 'chip bad', text: 'hedge mismatch' };

  return (
    <div className="panel">
      <h2>
        Current trade
        <span className="sub num" title={t.request_id}>
          {shortId(t.request_id)}
        </span>
      </h2>

      <div className="flow">
        <strong>{origin?.display_name ?? t.origin_chain_id}</strong>
        <span className="arrow">→</span>
        <strong>{dest?.display_name ?? t.destination_chain_id}</strong>
        <span className={`chip ${t.status}`}>{t.status}</span>
        {t.fail_reason && <span className="chip bad">{t.fail_reason}</span>}
        {t.origin_type && t.destination_type && (
          <span className="chip">
            {t.origin_type} → {t.destination_type}
          </span>
        )}
        {t.created_at && <span className="chip">{formatTime(t.created_at)}</span>}
        {trade.refunded && <span className="chip fallback">refunded on origin — no net exposure</span>}
      </div>

      <div className="grid2" style={{ marginBottom: 12 }}>
        <Leg leg={t.user_in} label="user in" />
        <Leg leg={t.user_out} label="user out" />
        <Leg leg={t.solver_recv} label="solver receives (origin)" sign="+" />
        <Leg leg={t.solver_pay} label={trade.refunded ? 'solver pay (not sent)' : 'solver pays (destination)'} sign="-" />
      </div>

      <div className="grid3">
        <div className="box">
          <h3>exposure delta (18 dec)</h3>
          <DeltaList m={trade.exposure} fixture={fixture} />
        </div>

        <div className="box">
          <h3>
            relayer fee{' '}
            {trade.relayerFee && (
              <span className={`chip ${trade.relayerFee.confidence === 'unknown' ? 'bad' : trade.relayerFee.confidence === 'exact' ? 'ok' : ''}`}>
                {trade.relayerFee.confidence} · {trade.relayerFee.basis}
              </span>
            )}
          </h3>
          {trade.relayerFee ? (
            <>
              <div className="kv">
                <span className="k">
                  {trade.relayerFee.symbol} <span className="faint">{trade.relayerFee.id}</span>
                </span>
                <Amount
                  className="v num pos"
                  value={trade.relayerFee.raw}
                  decimals={trade.relayerFee.decimals}
                />
              </div>
              <div className="kv">
                <span className="k faint">≈ USD</span>
                <span className="v num dim">{formatUsd(trade.relayerFee.usd)}</span>
              </div>
              <div className="kv">
                <span className="k faint">user_in − user_out (18 dec)</span>
                <span className={`v num ${trade.relayerFeeMatchesDiff ? 'pos' : 'dim'}`}>
                  <Amount value={trade.userDiffWad ?? 0n} signed />
                  {trade.relayerFeeMatchesDiff ? ' ✓' : ''}
                </span>
              </div>
              {!trade.relayerFeeSameCurrency && (
                <div className="kv">
                  <span className="k faint" style={{ fontSize: 11 }}>
                    cross-currency leg — denomination resolved by plausibility
                  </span>
                </div>
              )}
              <div className="kv">
                <span className="k faint">raw integer</span>
                <span className="v num faint">{trade.raw.relayer_fee}</span>
              </div>
            </>
          ) : (
            <div className="faint">— no relayer_fee captured —</div>
          )}
        </div>

        <div className="box">
          <h3>gas actually paid</h3>
          {[...trade.gasOut.entries()].map(([chainId, gas]) => {
            const c = fixture.chains.get(chainId);
            return (
              <div className="kv" key={`out-${chainId}`}>
                <span className="k">
                  fill · {c?.display_name ?? chainId}
                </span>
                <Amount
                  className="v num neg"
                  value={-gas}
                  decimals={c?.native_decimals ?? 18}
                  signed
                  suffix={c?.native_symbol}
                />
              </div>
            );
          })}
          {[...trade.gasIn.entries()].map(([chainId, gas]) => {
            const c = fixture.chains.get(chainId);
            return (
              <div className="kv" key={`in-${chainId}`}>
                <span className="k faint">deposit leg · {c?.display_name ?? chainId}</span>
                <Amount
                  className="v num faint"
                  value={gas}
                  decimals={c?.native_decimals ?? 18}
                  suffix={c?.native_symbol}
                />
              </div>
            );
          })}
        </div>
      </div>

      <div className="grid2" style={{ marginTop: 12 }}>
        <div className="box">
          <h3>quoted fee breakdown {fees ? `· ${fees.currency.symbol ?? fees.currency.id ?? '?'}` : ''}</h3>
          {fees ? (
            <>
              {FEE_COMPONENTS.map(([k, label]) => {
                const raw = fees[k];
                return (
                  <div className="kv" key={k}>
                    <span className="k">{label}</span>
                    {raw == null ? (
                      <span className="v num faint">—</span>
                    ) : (
                      <Amount className="v num" value={BigInt(raw)} decimals={feeDecimals} />
                    )}
                  </div>
                );
              })}
              <div className="kv fee-sum">
                <span className="k">Σ components</span>
                <Amount className="v num" value={feeSum} decimals={feeDecimals} />
              </div>
              <div className="kv">
                <span className="k">total (reported)</span>
                {feeTotal == null ? (
                  <span className="v faint">— (not reported)</span>
                ) : (
                  <Amount className="v num" value={feeTotal} decimals={feeDecimals} />
                )}
              </div>
              {feeTotal != null && (
                <div className="kv">
                  <span className="k faint">total − Σ components</span>
                  {feeTotal === feeSum ? (
                    <span className="v pos">✓ components add up</span>
                  ) : (
                    <Amount className="v num neg" value={feeTotal - feeSum} decimals={feeDecimals} signed />
                  )}
                </div>
              )}
              <PlatformFee fees={fees} decimals={feeDecimals} />
            </>
          ) : (
            <div className="faint">— no fee row captured —</div>
          )}
        </div>

        <div className="box">
          <h3>
            hedge vs realized vs quote <span className={hedgeStatus.cls}>{hedgeStatus.text}</span>
          </h3>
          {t.hedges.length > 0 ? (
            <div className="scroll-x">
              <table>
                <thead>
                  <tr>
                    <th>action</th>
                    <th>kind</th>
                    <th>token0</th>
                    <th className="r">amount0</th>
                    <th>token1</th>
                    <th className="r">amount1</th>
                    <th>priced</th>
                  </tr>
                </thead>
                <tbody>
                  {t.hedges.map((h, i) => (
                    <tr key={i}>
                      <td>{h.action}</td>
                      <td className="faint">{h.kind ?? '—'}</td>
                      <td>{h.token0}</td>
                      <td className={`r num ${BigInt(h.token0_amount) >= 0n ? 'pos' : 'neg'}`}>
                        <Amount value={BigInt(h.token0_amount)} signed />
                      </td>
                      <td>{h.token1}</td>
                      <td className={`r num ${BigInt(h.token1_amount) >= 0n ? 'pos' : 'neg'}`}>
                        <Amount value={BigInt(h.token1_amount)} signed />
                      </td>
                      <td className="faint">{h.priced_by ?? '—'}</td>
                    </tr>
                  ))}
                  </tbody>
              </table>
            </div>
          ) : (
            <div className="faint">— no hedge rows for this trade —</div>
          )}
          <div className="grid3" style={{ marginTop: 8 }}>
            <div>
              <h3>hedge net</h3>
              <DeltaList m={trade.hedge.net} fixture={fixture} />
            </div>
            <div>
              <h3>quote (+recv/−pay)</h3>
              <DeltaList m={trade.hedge.quote} fixture={fixture} />
            </div>
            <div>
              <h3>realized on chain</h3>
              <DeltaList m={trade.hedge.realized} fixture={fixture} />
            </div>
          </div>
        </div>
      </div>
    </div>
  );
}
