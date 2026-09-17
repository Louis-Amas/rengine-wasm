import { useState } from 'react';

type Props = {
  /** number of trades played so far (0..total) */
  played: number;
  total: number;
  playing: boolean;
  speed: number;
  onPlayPause: () => void;
  onPrev: () => void;
  onNext: () => void;
  onReset: () => void;
  onSeek: (played: number) => void;
  onSpeed: (tradesPerSecond: number) => void;
  /** live mode drives the real fleet: Prev/Reset are impossible, steps are async */
  live?: boolean;
  /** label of the request in flight, if any */
  busy?: string | null;
  elapsedMs?: number;
};

const SPEEDS = [1, 2, 5, 10, 25, 60];

const PREV_WHY = 'not possible in live mode: the chain cannot un-perform a trade. Restart relay-fleet to start over.';
const RESET_WHY =
  'tears the fleet down — engine, anvils, Postgres and ClickHouse — and boots a fresh one on the same port. Takes 20–60s.';

export function Player(p: Props) {
  const current = Math.min(p.played, p.total);
  const live = !!p.live;
  const busy = !!p.busy;
  // in live mode the scrubber is a "play to" target, so it never goes backwards
  const [target, setTarget] = useState<number | null>(null);
  const seekValue = live ? (target ?? current) : current;

  return (
    <div className="panel">
      <h2>
        Player
        <span className="sub">
          {live ? (
            <>
              <kbd>→</kbd> step on chain · <kbd>space</kbd> play/pause
            </>
          ) : (
            <>
              <kbd>←</kbd> <kbd>→</kbd> step · <kbd>space</kbd> play/pause
            </>
          )}
        </span>
      </h2>
      <div className="player-bar">
        <button
          onClick={p.onPrev}
          disabled={live || busy || p.played === 0}
          title={live ? PREV_WHY : undefined}
        >
          ‹ Prev
        </button>
        <button
          className="primary"
          onClick={p.onPlayPause}
          disabled={busy || (p.played >= p.total && !p.playing)}
        >
          {p.playing ? '❚❚ Pause' : '▶ Play'}
        </button>
        <button onClick={p.onNext} disabled={busy || p.played >= p.total}>
          Next ›
        </button>
        <button
          onClick={p.onReset}
          disabled={busy || (!live && p.played === 0 && !p.playing)}
          title={live ? RESET_WHY : undefined}
        >
          Reset
        </button>
        <label className="speed">
          speed
          <select
            value={p.speed}
            onChange={(e) => p.onSpeed(Number(e.target.value))}
            style={{
              background: 'var(--panel-2)',
              color: 'var(--text)',
              border: '1px solid var(--line)',
              borderRadius: 6,
              padding: '4px 6px',
            }}
          >
            {SPEEDS.map((s) => (
              <option key={s} value={s}>
                {s}/s
              </option>
            ))}
          </select>
        </label>
        {busy && (
          <span className="busy">
            <i className="spinner" /> {p.busy} · {((p.elapsedMs ?? 0) / 1000).toFixed(1)}s
          </span>
        )}
        <span className="progress-text">
          trade {current} of {p.total}
        </span>
      </div>
      <input
        className="scrub"
        type="range"
        min={live ? current : 0}
        max={p.total}
        value={seekValue}
        disabled={busy}
        title={live ? 'play to — performs every trade up to here on the fleet' : undefined}
        onChange={(e) => {
          const v = Number(e.target.value);
          if (live) setTarget(v);
          else p.onSeek(v);
        }}
        onMouseUp={() => {
          if (!live || target == null) return;
          const v = target;
          setTarget(null);
          if (v > current) p.onSeek(v);
        }}
        onKeyUp={() => {
          if (!live || target == null) return;
          const v = target;
          setTarget(null);
          if (v > current) p.onSeek(v);
        }}
      />
      {live && (
        <div className="note faint">
          Each step performs the trade on the booted anvils and waits for the engine to finalise it.
        </div>
      )}
    </div>
  );
}
