import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { ExactProvider } from './amount';
import { AssetsProvider } from './assets';
import { accumulate, allPairCounts, parseFixture, type Fixture } from './data';
import {
  FLEET_BASE,
  fetchFleetExposure,
  fetchFleetTrades,
  fetchRelaySummary,
  fleetFixture,
  probeFleet,
  resetFleet,
  resetExposureLedger,
  stepFleet,
  stepFleetTo,
  waitForFleet,
  type FleetExposure,
  type FleetStatus,
  type ClickhouseInfo,
  type FleetStep,
  type RelaySummary,
  type StepResponse,
} from './fleet';
import { EngineExposure } from './components/EngineExposure';
import { EnginePanel } from './components/EnginePanel';
import { LiquidityPanel } from './components/LiquidityPanel';
import { EngineTradeView } from './components/EngineTradeView';
import { ExposurePanel } from './components/ExposurePanel';
import { PairsTable } from './components/PairsTable';
import { Player } from './components/Player';
import { TotalsPanel } from './components/Totals';
import { TradeCard } from './components/TradeCard';
import { formatTime } from './format';

type Mode = 'probing' | 'live' | 'fixture';

/** `busy` means another request was already in flight, so nothing was sent. */
type StepOutcome = 'advanced' | 'done' | 'busy' | 'error';

const sleep = (ms: number) => new Promise<void>((r) => window.setTimeout(r, ms));

/**
 * The fleet offloads every Relay event to a ClickHouse container. Browsing it
 * is ClickHouse's own job, so this is only a way in: a link to its `/play` UI
 * and the credentials to paste there.
 */
function ClickhouseLink({ info }: { info: ClickhouseInfo }) {
  const [copied, setCopied] = useState(false);
  useEffect(() => {
    if (!copied) return;
    const id = window.setTimeout(() => setCopied(false), 1200);
    return () => window.clearTimeout(id);
  }, [copied]);
  const creds = `${info.url}/play  user=${info.user} password=${info.password} database=${info.database}`;
  return (
    <span className="meta faint">
      <a className="ch-link" href={`${info.url}/play`} target="_blank" rel="noreferrer">
        ClickHouse ↗
      </a>{' '}
      <span className="num" title="paste these into the play UI">
        {info.user} / {info.password} · {info.database}
      </span>{' '}
      <button className="link-btn" onClick={() => void navigator.clipboard?.writeText(creds).then(() => setCopied(true)).catch(() => setCopied(false))}>
        {copied ? 'copied' : 'copy'}
      </button>
    </span>
  );
}

export default function App() {
  const [mode, setMode] = useState<Mode>('probing');
  const [fixture, setFixture] = useState<Fixture | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [played, setPlayed] = useState(0);
  const [playing, setPlaying] = useState(false);
  const [speed, setSpeed] = useState(5);
  /** header toggle: render every amount as its full exact fixed-scale value */
  const [exactAmounts, setExactAmounts] = useState(false);

  // live-only state
  const [status, setStatus] = useState<FleetStatus | null>(null);
  const [exposure, setExposure] = useState<FleetExposure | null>(null);
  const [summary, setSummary] = useState<RelaySummary | null>(null);
  const [summaryError, setSummaryError] = useState<string | null>(null);
  const [steps, setSteps] = useState<Map<string, FleetStep>>(new Map());
  const [liveError, setLiveError] = useState<string | null>(null);
  const [probeError, setProbeError] = useState<string | null>(null);
  const [busy, setBusy] = useState<string | null>(null);
  const [busySince, setBusySince] = useState<number | null>(null);
  const [resetting, setResetting] = useState(false);
  const [elapsed, setElapsed] = useState(0);

  const live = mode === 'live';
  const total = fixture?.trades.length ?? 0;
  /** guards against firing two fleet requests at once */
  const inFlight = useRef(false);
  const speedRef = useRef(speed);
  speedRef.current = speed;
  /* ------------------------------------------------------------ loading */

  const loadFixture = useCallback(async () => {
    setPlaying(false);
    const res = await fetch('/trades.jsonl');
    if (!res.ok) throw new Error(`${res.status} ${res.statusText} — did you run \`bun run sync\`?`);
    const text = await res.text();
    const t0 = performance.now();
    const f = parseFixture(text);
    console.info(`parsed ${f.trades.length} fixture trades in ${(performance.now() - t0).toFixed(0)}ms`);
    setFixture(f);
    setPlayed(0);
    setStatus(null);
    setExposure(null);
    setSummary(null);
    setSteps(new Map());
    setMode('fixture');
  }, []);

  /** Probe the service; on an answer switch to live mode and adopt its cursor. */
  const loadLive = useCallback(async (timeoutMs = 2500) => {
    setPlaying(false);
    const st = await probeFleet(FLEET_BASE, timeoutMs);
    const [apiTrades, exp] = await Promise.all([fetchFleetTrades(FLEET_BASE), fetchFleetExposure(FLEET_BASE)]);
    setStatus(st);
    setFixture(fleetFixture(st, apiTrades));
    setExposure(exp);
    setPlayed(exp.performed);
    setSteps(new Map());
    setLiveError(null);
    setProbeError(null);
    setMode('live');
    fetchRelaySummary(FLEET_BASE)
      .then((s) => {
        setSummary(s);
        setSummaryError(null);
      })
      .catch((e: unknown) => setSummaryError(String(e)));
  }, []);

  const started = useRef(false);
  useEffect(() => {
    if (started.current) return;
    started.current = true;
    loadLive().catch((e: unknown) => {
      setProbeError(String(e));
      loadFixture().catch((f: unknown) => setError(String(f)));
    });
  }, [loadLive, loadFixture]);

  // Refresh even while paused: balances can expire without a new trade.
  useEffect(() => {
    if (!live || resetting) return;
    let cancelled = false;
    let timer: ReturnType<typeof setTimeout>;
    const refresh = async () => {
      try {
        const exp = await fetchFleetExposure(FLEET_BASE);
        if (!cancelled && !inFlight.current) setExposure(exp);
      } catch {
        if (!cancelled) setExposure(null);
      } finally {
        if (!cancelled) timer = setTimeout(() => void refresh(), 500);
      }
    };
    void refresh();
    return () => { cancelled = true; clearTimeout(timer); };
  }, [live, resetting]);

  // Do not leave cached totals on screen after their server-supplied TTL.
  useEffect(() => {
    if (!live || !exposure?.expires_at) return;
    const timer = setTimeout(() => setExposure(null), Math.max(0, Date.parse(exposure.expires_at) - Date.now()));
    return () => clearTimeout(timer);
  }, [live, exposure]);

  const zeroExposure = useCallback(async () => {
    if (inFlight.current) return;
    inFlight.current = true;
    setPlaying(false);
    setBusy('zeroing exposure ledger');
    setLiveError(null);
    try {
      await resetExposureLedger(FLEET_BASE);
      setExposure(await fetchFleetExposure(FLEET_BASE));
    } catch (e: unknown) {
      setLiveError(String(e));
    } finally {
      inFlight.current = false;
      setBusy(null);
    }
  }, []);

  /* ------------------------------------------------------- live stepping */

  /** Run one fleet mutation, then refresh the engine's view. */
  const runStep = useCallback(
    async (label: string, call: () => Promise<StepResponse>): Promise<StepOutcome> => {
      if (inFlight.current) return 'busy';
      inFlight.current = true;
      setBusy(label);
      setBusySince(performance.now());
      setElapsed(0);
      setLiveError(null);
      try {
        const res = await call();
        setPlayed(res.performed);
        if (res.steps.length > 0) {
          setSteps((prev) => {
            const m = new Map(prev);
            for (const s of res.steps) m.set(s.request_id, s);
            return m;
          });
        }
        const exp = await fetchFleetExposure(FLEET_BASE);
        setExposure(exp);
        fetchRelaySummary(FLEET_BASE)
          .then((s) => {
            setSummary(s);
            setSummaryError(null);
          })
          .catch((e: unknown) => setSummaryError(String(e)));
        // no steps means the replay list is exhausted
        return res.steps.length > 0 ? 'advanced' : 'done';
      } catch (e: unknown) {
        setLiveError(String(e));
        return 'error';
      } finally {
        inFlight.current = false;
        setBusy(null);
        setBusySince(null);
      }
    },
    [],
  );

  /**
   * Full teardown and reboot of the fleet. `POST /fleet/reset` answers before
   * the port closes, so the answer is optional; what matters is that
   * `/fleet/status` comes back, after which `loadLive` adopts the fresh fleet
   * wholesale — new trades, new cursor (0), no stale engine step, and the new
   * `clickhouse` block (its container is new, so its url has changed).
   */
  const resetLive = useCallback(async () => {
    if (inFlight.current) return;
    if (
      !window.confirm(
        'Reset the fleet?\n\nThis tears down the engine, the anvils and the Postgres and ClickHouse ' +
          'containers and boots a fresh fleet on the same port. Everything performed so far is lost. ' +
          'It takes roughly 20-60s.',
      )
    )
      return;
    inFlight.current = true;
    setPlaying(false);
    setResetting(true);
    setBusy('resetting the fleet…');
    setBusySince(performance.now());
    setElapsed(0);
    setLiveError(null);
    try {
      // a transport error here usually just means the port closed first
      await resetFleet(FLEET_BASE).catch(() => undefined);
      await waitForFleet(FLEET_BASE);
      inFlight.current = false;
      await loadLive(8000);
    } catch (e: unknown) {
      setLiveError(String(e));
    } finally {
      inFlight.current = false;
      setResetting(false);
      setBusy(null);
      setBusySince(null);
    }
  }, [loadLive]);

  const next = useCallback(() => {
    if (live) void runStep('performing trade', () => stepFleet(1, FLEET_BASE));
    else setPlayed((p) => Math.min(total, p + 1));
  }, [live, runStep, total]);

  const seek = useCallback(
    (v: number) => {
      if (live) {
        if (v <= played) return;
        void runStep(`performing up to ${v}`, () => stepFleetTo(v, FLEET_BASE));
      } else setPlayed(v);
    },
    [live, played, runStep],
  );

  // elapsed-time ticker for the in-flight request
  useEffect(() => {
    if (busySince == null) return;
    const id = window.setInterval(() => setElapsed(performance.now() - busySince), 100);
    return () => window.clearInterval(id);
  }, [busySince]);

  // auto-advance. Fixture mode is a plain timer; live mode waits for each
  // response before asking for the next trade, so steps never overlap.
  const playedRef = useRef(played);
  playedRef.current = played;
  useEffect(() => {
    if (live || !playing || total === 0) return;
    const id = window.setInterval(() => {
      if (playedRef.current >= total) {
        setPlaying(false);
        return;
      }
      setPlayed((p) => Math.min(total, p + 1));
    }, Math.max(16, 1000 / speed));
    return () => window.clearInterval(id);
  }, [playing, speed, total, live]);

  // Live: one request at a time. The speed only paces the gap between steps
  // (it is read through a ref so changing it does not restart the loop).
  useEffect(() => {
    if (!live || !playing || total === 0) return;
    let cancelled = false;
    void (async () => {
      while (!cancelled) {
        const outcome = await runStep('performing trade', () => stepFleet(1, FLEET_BASE));
        if (cancelled) return;
        if (outcome === 'busy') {
          await sleep(100);
          continue;
        }
        if (outcome !== 'advanced') {
          setPlaying(false);
          return;
        }
        await sleep(Math.max(0, Math.round(1000 / speedRef.current)));
      }
    })();
    return () => {
      cancelled = true;
    };
  }, [playing, total, live, runStep]);

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.target instanceof HTMLInputElement || e.target instanceof HTMLSelectElement) return;
      if (e.key === 'ArrowRight') {
        if (!busy) next();
      } else if (e.key === 'ArrowLeft') {
        if (!live) setPlayed((p) => Math.max(0, p - 1));
      } else if (e.key === ' ') {
        e.preventDefault();
        if (!busy) setPlaying((p) => !p);
      }
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [live, busy, next]);

  /* ------------------------------------------------------------ derived */

  const totals = useMemo(() => accumulate(fixture?.trades ?? [], played), [fixture, played]);
  const pairCounts = useMemo(() => allPairCounts(fixture?.trades ?? []), [fixture]);
  const current = fixture && played > 0 ? fixture.trades[played - 1] : null;
  const touched = useMemo(() => new Set(current ? current.exposure.keys() : []), [current]);
  const currentStep = current ? (steps.get(current.raw.request_id) ?? null) : null;
  /** asset registry for the whole tree; empty (and harmless) in fixture mode */
  const assetRegistry = useMemo(
    () => ({ assets: status?.assets ?? {}, chains: status?.chains ?? [] }),
    [status],
  );

  const exactToggle = (
    <label className="exact-toggle" title="show every amount as its full exact fixed-scale value">
      <input type="checkbox" checked={exactAmounts} onChange={(e) => setExactAmounts(e.target.checked)} /> exact
    </label>
  );

  if (error) {
    return (
      <div className="app">
        <div className="loading neg">Failed to load /trades.jsonl: {error}</div>
      </div>
    );
  }
  if (mode === 'probing' || !fixture) {
    return (
      <div className="app">
        <div className="loading">probing {FLEET_BASE}/fleet/status …</div>
      </div>
    );
  }

  const h = fixture.header;
  return (
    <ExactProvider value={exactAmounts}>
      <AssetsProvider value={assetRegistry}>
        <div className="app">
          <header className="top">
            <h1>Relay solver exposure</h1>
            {live && status ? (
              <>
                <span className="chip ok" title={`engine at ${FLEET_BASE}`}>
                  LIVE FLEET · {status.chains.length} chain{status.chains.length === 1 ? '' : 's'} · engine
                </span>
                <span className="meta">
                  {status.chains.map((c) => `${c.display_name} (${c.id})`).join(' · ')} · <b>{h.trades}</b> trades to
                  replay
                </span>
                <span className="meta faint num" title={`user ${status.user}`}>
                  solver {status.solver}
                </span>
                {status.clickhouse && <ClickhouseLink info={status.clickhouse} />}
                <button onClick={() => void loadFixture().catch((e: unknown) => setError(String(e)))}>
                  use fixture
                </button>
              </>
            ) : (
              <>
                <span className="chip" title="no relay-fleet service answered; folding the captured trades client-side">
                  FIXTURE · client-side fold
                </span>
                <span className="meta">
                  <b>{h.trades}</b> trades · <b>{h.chains}</b> chains · <b>{h.currencies}</b> currency rows ·{' '}
                  {h.by_status.success ?? 0} success / {h.by_status.fallback ?? 0} fallback
                </span>
                <button
                  onClick={() =>
                    void loadLive(8000).catch((e: unknown) => {
                      setProbeError(String(e));
                    })
                  }
                >
                  retry live fleet
                </button>
              </>
            )}
            <span className="meta faint">
              window {formatTime(h.window_start)} → {formatTime(h.window_end)} UTC
            </span>
            {exactToggle}
          </header>

          {!live && probeError && (
            <div className="banner">
              no live fleet on <code>{FLEET_BASE}</code> — {probeError}. Start it with{' '}
              <code>RELAY_FLEET_CHAINS=4663,5042 cargo run -p relay-fleet</code>.
            </div>
          )}
          {live && resetting && (
            <div className="banner">
              <i className="spinner" /> resetting the fleet… {(elapsed / 1000).toFixed(1)}s — the engine, the
              anvils and the Postgres and ClickHouse containers are restarting on the same port. This usually
              takes 20–60s.
            </div>
          )}
          {live && liveError && <div className="banner bad">fleet request failed: {liveError}</div>}

          <div className="columns">
            {live ? (exposure && status ? (
              <EngineExposure exposure={exposure} solver={status.solver} chains={status.chains} touched={touched}
                onZero={() => void zeroExposure()} busy={busy !== null} />
            ) : <div className="panel warn">Live totals unavailable or expired. Waiting for fresh chain data.</div>) : (
              <ExposurePanel fixture={fixture} totals={totals} touched={touched} />
            )}
            <div>
              <Player
                played={played}
                total={total}
                playing={playing}
                speed={speed}
                live={live}
                busy={busy}
                elapsedMs={elapsed}
                onPlayPause={() => setPlaying((p) => !p)}
                onPrev={() => setPlayed((p) => Math.max(0, p - 1))}
                onNext={next}
                onReset={() => {
                  if (live) {
                    void resetLive();
                    return;
                  }
                  setPlaying(false);
                  setPlayed(0);
                }}
                onSeek={seek}
                onSpeed={setSpeed}
              />
              <TradeCard fixture={fixture} trade={current} />
            </div>
          </div>

          {/* full content width: the engine's executions need the room */}
          {live && current && (
            <EngineTradeView
              step={currentStep}
              requestId={current.raw.request_id}
              chains={status?.chains ?? []}
            />
          )}

          {live && <EnginePanel summary={summary} error={summaryError} base={FLEET_BASE} />}
          {live && <LiquidityPanel base={FLEET_BASE} />}
          <TotalsPanel
            fixture={fixture}
            totals={totals}
            played={played}
            note={live ? 'client-side fold of the replayed trades, for reference' : undefined}
          />
          <PairsTable all={pairCounts} totals={totals} />
        </div>
      </AssetsProvider>
    </ExactProvider>
  );
}
