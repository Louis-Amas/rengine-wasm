#!/usr/bin/env python3
"""Version 2 intraday signal reference and candle-proxy replay. No network/orders.

Usage: python3 scripts/directional_replay.py nvda-candles.json tsla-candles.json
Each file: {"fetched_at_ms": ..., "candles": [Hyperliquid candleSnapshot rows]}.
Only completed 5m candles; signal at close, execution at NEXT candle open.
Live WASM samples midpoint books, not trade candles: this is an approximation.
Use --self-test to test trend persistence, no lookahead and time-based exits.
"""
import argparse
import collections
import json
import math
import statistics
import unittest

STEP = 300_000
MAX_HOLD = 12 * 3_600_000


def signals(rows, spread_bps=2.0):
    window = collections.deque(maxlen=49)
    previous_trend = 0
    for row in rows:
        at, mid = row["T"], float(row["c"])
        if not math.isfinite(mid) or mid <= 0:
            window.clear()
            previous_trend = 0
            yield {"ready": False, "direction": 0, "trend": 0}
            continue
        if window:
            last = window[-1][0]
            if at <= last or at // STEP == last // STEP:
                yield {"ready": False, "direction": 0, "trend": 0}
                continue
            if at // STEP != last // STEP + 1 or at - last > STEP + 60_000:
                window.clear()
                previous_trend = 0
        window.append((at, mid))
        if len(window) < 49 or not 14_340_000 <= at - window[0][0] <= 14_460_000:
            previous_trend = 0
            yield {"ready": False, "direction": 0, "trend": 0}
            continue
        prices = [p for _, p in window]
        fast, slow = statistics.mean(prices[-12:]), statistics.mean(prices[-48:])
        recent, earlier = statistics.mean(prices[-24:]), statistics.mean(prices[1:25])
        gap = (fast / slow - 1) * 10_000
        momentum = (mid / prices[-7] - 1) * 10_000
        path = sum(abs(b - a) for a, b in zip(prices, prices[1:]))
        efficiency = abs(mid - prices[0]) / path if path else 0
        rms = math.sqrt(statistics.mean(((b / a - 1) * 10_000) ** 2
                                       for a, b in zip(prices, prices[1:])))
        raw = 1 if gap >= 10 and recent > earlier and mid > slow else (
            -1 if gap <= -10 and recent < earlier and mid < slow else 0)
        trend = raw if raw == previous_trend else 0
        previous_trend = raw
        stop = max(75, 6 * rms)
        direction = trend if (spread_bps <= 5 and efficiency >= .30 and stop <= 250
                              and trend * momentum >= max(20, 2 * spread_bps + 1)) else 0
        yield {"ready": True, "momentum_bps": momentum, "trend_gap_bps": gap,
               "efficiency": efficiency, "volatility_bps": rms, "stop_bps": stop,
               "trend": trend, "direction": direction}


def replay(rows, signal, start=0, end=None, spread_bps=2.0, fee_bps=5.0):
    """Single-position per-market deterministic policy proxy, not an AI backtest."""
    end = len(rows) if end is None else end
    position, trades = None, []
    for i in range(start, end - 1):
        bar, next_bar, s = rows[i], rows[i + 1], signal[i]
        next_time = next_bar["t"]
        if position is not None:
            side = position["side"]
            quote = float(bar["c"]) * (1 - side * spread_bps / 20_000)
            move = side * (quote / position["entry"] - 1) * 10_000
            reason = ("data_gap" if next_time - bar["T"] > 60_000 or not s["ready"] else
                      "stop" if move <= -position["stop_bps"] else
                      "target" if move >= 2 * position["stop_bps"] else
                      "opposite_trend" if s["trend"] == -side else
                      "12h_limit" if next_time - position["entry_t"] >= MAX_HOLD else None)
            if reason:
                close = float(next_bar["o"]) * (1 - side * spread_bps / 20_000)
                gross = side * (close / position["entry"] - 1) * 10_000
                trades.append({**position, "exit_t": next_time, "exit": close, "reason": reason,
                               "held_hours": (next_time - position["entry_t"]) / 3_600_000,
                               "proxy_gross_bps": gross, "proxy_net_bps": gross - 2 * fee_bps})
                position = None
            # Neutral entry signal or routine review does not exit/reopen.
            continue
        if s["direction"] and 0 < next_time - bar["T"] <= 60_000:
            side = s["direction"]
            position = {"entry_t": next_time, "entry": float(next_bar["o"]) * (1 + side * spread_bps / 20_000),
                        "side": side, "stop_bps": s["stop_bps"]}
    return {"trades": trades, "open_at_end": position,
            "median_hold_hours": statistics.median(t["held_hours"] for t in trades) if trades else None,
            "max_hold_hours": max((t["held_hours"] for t in trades), default=None),
            "mean_proxy_net_bps": statistics.mean(t["proxy_net_bps"] for t in trades) if trades else None,
            "wins_after_assumed_costs": sum(t["proxy_net_bps"] > 0 for t in trades)}


def report(document, spread_bps=2.0, fee_bps=5.0):
    rows = sorted((r for r in document["candles"] if r["T"] < document["fetched_at_ms"]), key=lambda r: r["t"])
    if len(rows) < 150:
        raise ValueError("insufficient completed history for chronological warmup and evaluation")
    for i, row in enumerate(rows):
        if row["i"] != "5m" or row["T"] - row["t"] != STEP - 1:
            raise ValueError("expected five-minute candles")
        if i and row["t"] <= rows[i - 1]["t"]:
            raise ValueError("duplicate candle")
        if row["s"] != rows[0]["s"] or any(not math.isfinite(float(row[k])) or float(row[k]) <= 0 for k in ["o", "c"]):
            raise ValueError("invalid/mixed candle data")
    signal = list(signals(rows, spread_bps))
    split = len(rows) * 2 // 3
    return {"market": rows[0]["s"], "candles": len(rows), "first_ms": rows[0]["t"], "last_ms": rows[-1]["T"],
            "holdout_start_ms": rows[split]["t"], "parameters_fitted": False,
            "assumed_spread_bps": spread_bps, "assumed_fee_bps_per_side": fee_bps,
            "development": replay(rows, signal, end=split, spread_bps=spread_bps, fee_bps=fee_bps),
            "holdout": replay(rows, signal, start=split, spread_bps=spread_bps, fee_bps=fee_bps)}


class ReplayTests(unittest.TestCase):
    @staticmethod
    def rows(prices):
        return [{"t": i * STEP, "T": (i + 1) * STEP - 1, "o": p, "c": p, "i": "5m", "s": "xyz:TEST"}
                for i, p in enumerate(prices)]

    def test_trend_survives_flat_momentum_and_future_does_not_rewrite_signals(self):
        rows = self.rows([100 + i * .1 for i in range(50)] + [104.9] * 7)
        s = list(signals(rows))
        self.assertEqual((s[-1]["direction"], s[-1]["trend"]), (0, 1))
        future = list(rows)  # append a materially different future
        future += [{**rows[-1], "t": 57 * STEP, "T": 58 * STEP - 1, "c": 1}]
        self.assertEqual(s, list(signals(future))[:-1])

    def test_next_open_execution_and_neutral_review_hold_until_time_exit(self):
        rows = self.rows([100] * 148)
        s = [{"ready": True, "direction": 0, "trend": 0, "stop_bps": 75} for _ in rows]
        s[0]["direction"] = 1
        rows[1]["o"] = 100.2
        result = replay(rows, s)
        trade = result["trades"][0]
        self.assertAlmostEqual(trade["entry"], 100.2 * 1.0001)
        self.assertEqual(trade["reason"], "12h_limit")
        self.assertEqual(trade["held_hours"], 12)
        self.assertEqual(len(result["trades"]), 1)

    def test_opposite_trend_exits_early_and_does_not_reopen_same_review(self):
        rows = self.rows([100] * 5)
        s = [{"ready": True, "direction": 1, "trend": 1, "stop_bps": 75} for _ in rows]
        s[2] = {**s[2], "direction": -1, "trend": -1}
        result = replay(rows, s)
        self.assertEqual(result["trades"][0]["exit_t"], 3 * STEP)
        self.assertEqual(result["trades"][0]["reason"], "opposite_trend")
        self.assertEqual(result["open_at_end"]["entry_t"], 4 * STEP)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("files", nargs="*")
    parser.add_argument("--self-test", action="store_true")
    parser.add_argument("--spread-bps", type=float, default=2)
    parser.add_argument("--fee-bps", type=float, default=5)
    args = parser.parse_args()
    if args.self_test:
        unittest.main(argv=[__file__])
    else:
        if not args.files or not all(math.isfinite(v) and v >= 0 for v in [args.spread_bps, args.fee_bps]):
            parser.error("provide candle files and finite nonnegative spread/fee assumptions")
        results = []
        for filename in args.files:
            with open(filename) as f:
                results.append(report(json.load(f), args.spread_bps, args.fee_bps))
        print(json.dumps({"method": "Fixed-rule multi-hour policy proxy; chronological 2/3 development, final 1/3 holdout; next-open execution",
                          "limitations": "Trade-candle proxy, not live midpoint books or real AI. Assumed spread/fees, no funding, news, inference/queue latency, intrabar stop guarantees or portfolio concurrency. Open final positions excluded from closed-trade statistics. Not a profitability claim.",
                          "markets": results}, indent=2))
